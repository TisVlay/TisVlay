//! Following one service's lifetime: the same way for every mirror.
//!
//! A service's lifetime is its liveliness token's presence. While the
//! token is present, the mirror holds one subscription per key expression
//! it mirrors, each replaying the service's caches as history; when the
//! token goes, the subscriptions go first, then the mirror's state.
//!
//! The subscriptions can't be kept across a lifetime: zenoh-ext's
//! advanced subscriber keeps each publisher's last delivered sequence
//! number and drops replayed samples at or below it, so a mirror that
//! cleared would never get an unchanged value back. A token that returns,
//! a restarted service's or the same one's after its links dropped (the
//! PC woke with this process frozen past the link lease), gets fresh
//! subscriptions that hydrate from the caches again.
//!
//! Within a lifetime, recovery retransmits a sample lost on the way from
//! the publisher's cache, once the publisher's heartbeat shows the gap.
//!
//! A lifetime starts hydrating: the history arrives after the
//! subscriptions are declared, and zenoh-ext doesn't say when it's all
//! in. The service's `info` reply lists the keys it publishes from a
//! cache, so the mirror is hydrated once it holds a sample for each one
//! its subscriptions match, or at a deadline, since keys can change
//! between the reply and the history.
//!
//! Before the first lifetime, a mirror can't tell a service that is away
//! from one it hasn't found yet: its link dials in the background, the
//! liveliness history has no end, and a liveliness query over a link
//! still coming up ends at once with no reply, as it does with no link
//! at all. What can tell is a session that has its link before it asks,
//! the way a one-shot command opens one: it fails to open when nothing
//! is reachable at the socket, and its liveliness query ends when the
//! hub has declared every token it holds. [`LifetimeMirror::look_up`]
//! asks that once, and the service's presence is known from its answer
//! that no token is there, or from the first lifetime's subscriptions.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tisvlay_protocol::caller::{Caller, RpcError};
use tisvlay_protocol::endpoint::{manager, user_profile, user_tray};
use tisvlay_protocol::{bootstrap, keys};
use tokio::sync::{Notify, broadcast, mpsc, watch};
use tokio::task::{AbortHandle, JoinHandle};
use tracing::warn;
use zenoh::Session;
use zenoh::handlers::FifoChannelHandler;
use zenoh::key_expr::KeyExpr;
use zenoh::pubsub::Subscriber;
use zenoh::sample::{Sample, SampleKind};
use zenoh_ext::{AdvancedSubscriber, AdvancedSubscriberBuilderExt, HistoryConfig, RecoveryConfig};

use crate::handshake::Handshake;
use crate::{EVENT_CAPACITY, Error, Result, Service, ServiceInfo, StateEvent, check_release};

/// The first wait before a failed subscription is retried, doubling up
/// to [`SUBSCRIBE_RETRY_MAX`].
const SUBSCRIBE_RETRY_FIRST: Duration = Duration::from_millis(100);
const SUBSCRIBE_RETRY_MAX: Duration = Duration::from_secs(5);

/// How long a lifetime hydrates at most, from its token appearing: past
/// it, the mirror counts as hydrated with whatever arrived.
const HYDRATE_DEADLINE: Duration = Duration::from_secs(5);

/// One service's mirrored state: what [`LifetimeMirror`] keeps current.
pub(crate) trait Mirror: Default + std::fmt::Debug + Send + 'static {
    /// The service whose keys this mirrors.
    const SERVICE: Service;

    /// The key expressions to subscribe for `site`.
    fn keys(site: &str) -> Vec<String>;

    /// Apply one sample; the returned event (if any) is what a watcher
    /// should broadcast.
    fn apply(&mut self, site: &str, sample: &Sample) -> Option<StateEvent>;

    /// Drop everything, the service having gone; one event per row that
    /// was showing.
    fn clear(&mut self, site: &str) -> Vec<StateEvent>;
}

#[derive(Debug, Default)]
struct Tracked<M> {
    mirror: M,
    /// Whether the service's token is present and every subscription is
    /// declared.
    alive: bool,
    /// Whether this lifetime's history has arrived.
    hydrated: bool,
    /// The keys a sample has arrived on this lifetime.
    seen: HashSet<String>,
}

/// A mirror that follows its service's lifetime: see the module docs.
#[derive(Debug)]
pub(crate) struct LifetimeMirror<M> {
    tracked: Arc<Mutex<Tracked<M>>>,
    events: broadcast::Sender<StateEvent>,
    handshake: Arc<Handshake>,
    /// Woken whenever a sample arrives, for the hydration wait.
    arrived: Arc<Notify>,
    /// Whether the service's presence is known: see the module docs. Set
    /// once, never cleared.
    known: Arc<watch::Sender<bool>>,
    /// The client copies' hold on the follow task, which ends it once the
    /// last copy drops and so releases the session it holds. The task's
    /// own copies have none, or it would keep itself alive.
    owner: Option<Arc<FollowOwner>>,
}

/// Aborts the follow task when dropped, and a lookup still asking.
#[derive(Debug)]
struct FollowOwner(Mutex<Vec<AbortHandle>>);

impl Drop for FollowOwner {
    fn drop(&mut self) {
        for task in self
            .0
            .lock()
            .expect("nothing panics while the task list is held")
            .iter()
        {
            task.abort();
        }
    }
}

impl<M> Clone for LifetimeMirror<M> {
    fn clone(&self) -> Self {
        Self {
            tracked: Arc::clone(&self.tracked),
            events: self.events.clone(),
            handshake: Arc::clone(&self.handshake),
            arrived: Arc::clone(&self.arrived),
            known: Arc::clone(&self.known),
            owner: self.owner.clone(),
        }
    }
}

/// One lifetime's tasks: the setup that subscribes (retrying until it
/// can), then checks the service's release and waits for its history,
/// and a task per subscription.
struct Lifetime {
    setup: JoinHandle<()>,
    pumps: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl Lifetime {
    /// Stop every task and wait for each, so no sample is still being
    /// applied once this returns.
    async fn end(mut self) {
        self.setup.abort();
        let _ = (&mut self.setup).await;
        let pumps = std::mem::take(
            &mut *self
                .pumps
                .lock()
                .expect("nothing panics while the pump list is held"),
        );
        for pump in pumps {
            pump.abort();
            let _ = pump.await;
        }
    }
}

/// A lifetime dropped without [`Lifetime::end`] (its follow task aborted)
/// still stops its tasks, so their subscriptions and session go too.
impl Drop for Lifetime {
    fn drop(&mut self) {
        self.setup.abort();
        for pump in self
            .pumps
            .lock()
            .expect("nothing panics while the pump list is held")
            .iter()
        {
            pump.abort();
        }
    }
}

impl<M: Mirror> LifetimeMirror<M> {
    /// Follow `M`'s service on `session`: its liveliness from history on,
    /// then a lifetime per token.
    pub(crate) async fn start(session: &Session, site: &str, caller: &Arc<Caller>) -> Result<Self> {
        let liveliness = session
            .liveliness()
            .declare_subscriber(alive_key(M::SERVICE, site))
            .history(true)
            .await
            .map_err(|e| Error::transport("subscribe to the service's liveliness", e))?;
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let mut this = Self {
            tracked: Arc::new(Mutex::new(Tracked::default())),
            events,
            handshake: Arc::new(Handshake::new(M::SERVICE)),
            arrived: Arc::new(Notify::new()),
            known: Arc::new(watch::Sender::new(false)),
            owner: None,
        };
        let follow = tokio::spawn(this.clone().follow(
            liveliness,
            session.clone(),
            site.to_string(),
            Arc::clone(caller),
        ));
        this.owner = Some(Arc::new(FollowOwner(Mutex::new(vec![
            follow.abort_handle(),
        ]))));
        Ok(this)
    }

    /// Ask once, at the socket this mirror's session is on, whether the
    /// service is there: an answer that it isn't makes its presence
    /// known. One that it is leaves that to the first lifetime, which
    /// says so once the mirror reads as available.
    pub(crate) fn look_up(&self, socket: &Path, site: &str) {
        let Some(owner) = &self.owner else {
            return;
        };
        let socket = socket.to_path_buf();
        let key = alive_key(M::SERVICE, site);
        let known = Arc::clone(&self.known);
        let lookup = tokio::spawn(async move {
            if token_at(&socket, key).await == Some(false) {
                known.send_replace(true);
            }
        });
        owner
            .0
            .lock()
            .expect("nothing panics while the task list is held")
            .push(lookup.abort_handle());
    }

    /// Whether the service's presence is known: its token was found and
    /// its keys subscribed, or a lookup answered that it isn't there.
    pub(crate) fn is_known(&self) -> bool {
        *self.known.borrow()
    }

    /// Wait until the service's presence is known.
    pub(crate) async fn known(&self) {
        // The sender lives as long as this mirror, so the wait ends only
        // with the answer.
        let _ = self.known.subscribe().wait_for(|known| *known).await;
    }

    /// Read the mirror.
    pub(crate) fn read<R>(&self, read: impl FnOnce(&M) -> R) -> R {
        read(&self.lock().mirror)
    }

    /// Whether the service's token is present and its keys subscribed.
    pub(crate) fn is_available(&self) -> bool {
        self.lock().alive
    }

    /// Whether this lifetime's history has arrived; `false` while the
    /// service is down.
    pub(crate) fn is_hydrated(&self) -> bool {
        self.lock().hydrated
    }

    /// Where the mirror's events, and the release check's, go out.
    pub(crate) fn events(&self) -> &broadcast::Sender<StateEvent> {
        &self.events
    }

    /// The service's release check, cleared with each lifetime.
    pub(crate) fn handshake(&self) -> &Arc<Handshake> {
        &self.handshake
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Tracked<M>> {
        self.tracked
            .lock()
            .expect("nothing panics while the mirror lock is held")
    }

    async fn follow(
        self,
        liveliness: Subscriber<FifoChannelHandler<Sample>>,
        session: Session,
        site: String,
        caller: Arc<Caller>,
    ) {
        let mut lifetime: Option<Lifetime> = None;
        while let Ok(sample) = liveliness.recv_async().await {
            if sample.kind() == SampleKind::Put {
                if lifetime.is_none() {
                    lifetime = Some(self.begin(&session, &site, &caller));
                }
                continue;
            }
            if let Some(lifetime) = lifetime.take() {
                lifetime.end().await;
            }
            let removed = {
                let mut tracked = self.lock();
                tracked.alive = false;
                tracked.hydrated = false;
                tracked.seen.clear();
                tracked.mirror.clear(&site)
            };
            for event in removed {
                let _ = self.events.send(event);
            }
            // Its release goes before the announcement, so a reader
            // acting on that sees none; the next lifetime gets a fresh
            // check.
            self.handshake.reset();
            let _ = self.events.send(disappeared(M::SERVICE));
        }
    }

    /// Subscribe, then report the service available: a client that waits
    /// for it finds the subscriptions in place, their history replaying
    /// as it arrives. Then check its release, and wait for the history
    /// to arrive.
    fn begin(&self, session: &Session, site: &str, caller: &Arc<Caller>) -> Lifetime {
        let deadline = tokio::time::Instant::now() + HYDRATE_DEADLINE;
        let pumps = Arc::new(Mutex::new(Vec::new()));
        let setup = tokio::spawn({
            let this = self.clone();
            let session = session.clone();
            let site = site.to_string();
            let caller = Arc::clone(caller);
            let pumps = Arc::clone(&pumps);
            async move {
                for (subscriber, arriving) in subscribe::<M>(&session, &site).await {
                    let pump = tokio::spawn(this.clone().pump(subscriber, arriving, site.clone()));
                    pumps
                        .lock()
                        .expect("nothing panics while the pump list is held")
                        .push(pump);
                }
                // Before announcing, so the release check's settling can't
                // be missed.
                let events = this.events.subscribe();
                this.lock().alive = true;
                this.known.send_replace(true);
                let _ = this.events.send(appeared(M::SERVICE));
                // Both on this task, so the check ends with the lifetime.
                let check = check_release(
                    &this.handshake,
                    &this.events,
                    &caller,
                    M::SERVICE,
                    |caller| service_info(caller, M::SERVICE),
                );
                tokio::join!(check, this.hydrate(&site, events, deadline));
            }
        });
        Lifetime { setup, pumps }
    }

    /// Wait for the release check's `info` reply, then for a sample on each
    /// cached key it lists that this mirror subscribes; at the deadline,
    /// stop waiting. A mismatched service lists nothing this client can
    /// read, so it's hydrated at once.
    async fn hydrate(
        &self,
        site: &str,
        mut events: broadcast::Receiver<StateEvent>,
        deadline: tokio::time::Instant,
    ) {
        let info = loop {
            if let Some(info) = self.handshake.info() {
                break Some(info);
            }
            tokio::select! {
                // Any event, a lag included, is a cue to look again.
                _ = events.recv() => {}
                () = tokio::time::sleep_until(deadline) => break None,
            }
        };
        let expected: Vec<String> = match info {
            Some(info) if self.handshake.known_mismatch().is_none() => {
                let subscribed: Vec<KeyExpr<'static>> = M::keys(site)
                    .into_iter()
                    .filter_map(|key| KeyExpr::try_from(key).ok())
                    .collect();
                info.keys
                    .into_iter()
                    .filter(|key| {
                        KeyExpr::try_from(key.as_str())
                            .is_ok_and(|key| subscribed.iter().any(|expr| expr.intersects(&key)))
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        loop {
            let arrived = self.arrived.notified();
            if expected.iter().all(|key| self.lock().seen.contains(key)) {
                break;
            }
            tokio::select! {
                () = arrived => {}
                () = tokio::time::sleep_until(deadline) => break,
            }
        }
        self.lock().hydrated = true;
        let _ = self.events.send(StateEvent::Hydrated(M::SERVICE));
    }

    async fn pump(
        self,
        subscriber: AdvancedSubscriber<()>,
        mut arriving: mpsc::UnboundedReceiver<Sample>,
        site: String,
    ) {
        // Held for as long as its samples are read: dropping it undeclares.
        let _subscriber = subscriber;
        while let Some(sample) = arriving.recv().await {
            let event = {
                let mut tracked = self.lock();
                tracked.seen.insert(sample.key_expr().to_string());
                tracked.mirror.apply(&site, &sample)
            };
            self.arrived.notify_one();
            if let Some(event) = event {
                let _ = self.events.send(event);
            }
        }
    }
}

/// A subscription and what it delivers.
type Subscription = (AdvancedSubscriber<()>, mpsc::UnboundedReceiver<Sample>);

/// Subscribe to every key `M` mirrors, from history on and with recovery,
/// retrying until all are declared.
///
/// What a subscription delivers is queued without bound. Its history
/// arrives while it is still being declared, before there is anything to
/// read it from, and zenoh's own queue holds 256 samples and stops the
/// session's reader when full: a service with more state under one key
/// than that would stop the declaration for good, and the client would
/// never find the service alive. What a service publishes is its state,
/// which is what bounds the queue.
async fn subscribe<M: Mirror>(session: &Session, site: &str) -> Vec<Subscription> {
    let mut backoff = SUBSCRIBE_RETRY_FIRST;
    loop {
        let mut subscribers = Vec::new();
        let mut failed = None;
        for key in M::keys(site) {
            let (samples, arriving) = mpsc::unbounded_channel();
            let declared = session
                .declare_subscriber(key)
                .callback(move |sample| {
                    // Nobody is reading once the pump has gone.
                    let _ = samples.send(sample);
                })
                .history(HistoryConfig::default().detect_late_publishers())
                .recovery(RecoveryConfig::default().heartbeat())
                .await;
            match declared {
                Ok(subscriber) => subscribers.push((subscriber, arriving)),
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        let Some(error) = failed else {
            return subscribers;
        };
        warn!(service = %M::SERVICE, %error, ?backoff, "couldn't subscribe to the service's keys; retrying");
        drop(subscribers);
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(SUBSCRIBE_RETRY_MAX);
    }
}

/// Whether the token `key` is declared at `socket`, asked over a session
/// that has its link before it asks. `None` for no answer: the session's
/// config was refused, or zenoh gave up on the query.
async fn token_at(socket: &Path, key: String) -> Option<bool> {
    let config = bootstrap::client_config(socket).ok()?;
    // Nothing reachable at the socket is no service there.
    let Ok(asking) = zenoh::open(config).await else {
        return Some(false);
    };
    let found = async {
        let replies = asking.liveliness().get(key).await.ok()?;
        let mut found = false;
        // The replies end when the hub has declared every token it holds.
        while let Ok(reply) = replies.recv_async().await {
            match reply.result() {
                Ok(_) => found = true,
                Err(_) => return None,
            }
        }
        Some(found)
    }
    .await;
    let _ = asking.close().await;
    found
}

fn alive_key(service: Service, site: &str) -> String {
    match service {
        Service::Daemon => keys::daemon_alive(site),
        Service::Session => keys::user_alive_session(site),
        Service::Tray => keys::user_alive_tray(site),
    }
}

fn appeared(service: Service) -> StateEvent {
    match service {
        Service::Daemon => StateEvent::DaemonAppeared,
        Service::Session => StateEvent::SessionAppeared,
        Service::Tray => StateEvent::TrayAppeared,
    }
}

fn disappeared(service: Service) -> StateEvent {
    match service {
        Service::Daemon => StateEvent::DaemonDisappeared,
        Service::Session => StateEvent::SessionDisappeared,
        Service::Tray => StateEvent::TrayDisappeared,
    }
}

async fn service_info(
    caller: Arc<Caller>,
    service: Service,
) -> std::result::Result<ServiceInfo, RpcError> {
    match service {
        Service::Daemon => caller.call::<manager::Info>(&(), &()).await,
        Service::Session => caller.call::<user_profile::Info>(&(), &()).await,
        Service::Tray => caller.call::<user_tray::Info>(&(), &()).await,
    }
}
