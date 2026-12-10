//! Per-user session service: the gateway between the system daemon's
//! socket and a private per-user socket.
//!
//! Two zenoh sessions, no routing between them — that is the isolation
//! design. Session A, a connect-only peer on the system socket, holds the
//! daemon mirror, publishes the session-event taps and the cached
//! `stream/state` mirror, and calls TV rpcs. Session B, a router listening
//! on the user socket (0700 runtime dir), owns everything under
//! `tisvlay/<site>/user/**`: profile bodies, per-TV assignments, the
//! profile and stream rpc queryables, and the service's liveliness token. User-private keys
//! physically never reach the system peer.

mod detector;
mod lock;
mod logind;
mod monitor;
mod screencast;
pub mod service;
mod store;
mod stream;
pub mod sunshine;

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use tisvlay_core::{ResolvedUserProfile, SessionAction, UserLockAction, UserProfileConfig};
use tisvlay_protocol::endpoint::{user_profile, user_stream};
use tisvlay_protocol::error::WireError;
use tisvlay_protocol::payload::StatePayload;
use tisvlay_protocol::{keys, payload, rpc};
use tokio::sync::{Notify, mpsc, watch};
use tracing::{debug, info, warn};
use uuid::Uuid;
use zenoh::Session;
use zenoh::bytes::Encoding;
use zenoh::query::Query;
use zenoh_ext::{AdvancedPublisher, AdvancedPublisherBuilderExt, CacheConfig, MissDetectionConfig};

pub use lock::{
    run_locker, seed_lock_state, seed_lock_state_on, spawn as spawn_lock_watcher, spawn_locker,
    watch_lock,
};
pub use logind::spawn as spawn_logind_detector;
pub use monitor::spawn as spawn_portal_monitor;
pub use screencast::{
    SpaPluginsMissing, point_at_host_spa_plugins, spawn as spawn_screencast_detector,
};
pub use store::{Assignment, UserProfileRecord, UserStoreSnapshot, load_user_store};
pub use stream::StreamReport;
pub use sunshine::spawn as spawn_sunshine_detector;

/// Heartbeat period for sample-miss recovery on cached publishers: a
/// heartbeat goes out only in a period after a publish, so an idle key
/// costs a subscriber nothing.
const MISS_HEARTBEAT: Duration = Duration::from_millis(500);

/// How old a going-off event (`tv-power-off`, `remote-power`) may be on
/// arrival before it's dropped: one delivered late across a link gap no
/// longer describes the room.
const TV_EVENT_MAX_AGE: Duration = Duration::from_secs(5);

/// Whether an event stamped `at` is still current at `now`. A stamp ahead
/// of `now` (clock skew between the daemon and here) counts as current.
fn fresh(at: SystemTime, now: SystemTime) -> bool {
    !now.duration_since(at)
        .is_ok_and(|age| age > TV_EVENT_MAX_AGE)
}

/// When a drifted panel's grace of `grace` seconds ends, or `None` for one
/// that never does: the grace is a profile's idle timeout, any `u64`, and
/// one past the clock's range can't be added to an instant.
fn grace_end(grace: u64) -> Option<tokio::time::Instant> {
    tokio::time::Instant::now().checked_add(Duration::from_secs(grace))
}

/// A session-scoped desktop event, from whichever adapter saw it
/// (logind `LockedHint`, wayland/Mutter idle, or a test driver).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEvent {
    Lock,
    Unlock,
    /// First user activity of an idle cycle while the screen is locked —
    /// the panel comes back to show the password prompt.
    LockWake,
    IdleTimeout,
    IdleResume,
    /// A stream started for some TVs: they joined the armed set. Its
    /// actions go to them alone.
    StreamStart,
    /// A stream ended for some TVs: they left the armed set. Its actions
    /// go to them alone.
    StreamEnd,
    /// First genuine local input after a stream ended — the panel
    /// the disconnect blank left dark comes back for the returning person,
    /// on the TVs whose stream ended because its sources did.
    /// Deliberately not an arming edge: it flows through the
    /// while-streaming gate like any other event.
    LocalReturn,
}

impl SessionEvent {
    /// The tap key name under `event/session/`.
    fn tap_name(self) -> &'static str {
        match self {
            Self::Lock => "lock",
            Self::Unlock => "unlock",
            Self::LockWake => "lock_wake",
            Self::IdleTimeout => "idle",
            Self::IdleResume => "resume",
            Self::StreamStart => "stream_start",
            Self::StreamEnd => "stream_end",
            Self::LocalReturn => "local_return",
        }
    }

    /// The connect/disconnect edges. They dispatch at the arming boundary
    /// itself, so they bypass the while-streaming gate (honoring it would
    /// swallow the very action the edge exists to fire) and stay orthogonal
    /// to the idle-drift window.
    fn is_stream_edge(self) -> bool {
        matches!(self, Self::StreamStart | Self::StreamEnd)
    }

    /// Seat-local presence events (lock + idle) — the ones subject to
    /// active-session arbitration, as opposed to the seatless stream
    /// edges, which are governed by the while-streaming gate instead.
    fn is_seat_local(self) -> bool {
        matches!(
            self,
            Self::Lock | Self::Unlock | Self::LockWake | Self::IdleTimeout | Self::IdleResume
        )
    }
}

/// Handle for injecting session events — adapters and tests alike.
#[derive(Debug, Clone)]
pub struct SessionClient {
    tx: mpsc::UnboundedSender<SessionEvent>,
}

impl SessionClient {
    /// Returns false if the core loop is gone.
    pub fn send(&self, event: SessionEvent) -> bool {
        self.tx.send(event).is_ok()
    }
}

/// Handle for injecting stream-source reports — the detector-report
/// seam. Real detectors (spawned by `service::run`) and the test Rig both
/// report through it; the verb rpc served on the user socket feeds the
/// same channel from inside the core.
#[derive(Debug, Clone)]
pub struct StreamClient {
    tx: mpsc::UnboundedSender<StreamReport>,
}

impl StreamClient {
    /// Returns false if the core loop is gone.
    pub fn report(&self, report: StreamReport) -> bool {
        self.tx.send(report).is_ok()
    }
}

#[derive(Debug)]
pub struct SessionOptions {
    pub system_socket: PathBuf,
    pub user_socket: PathBuf,
    pub site: String,
    /// Persisted user profiles + assignments. `None` = ephemeral.
    pub store: Option<PathBuf>,
    /// The Sunshine observation the core's eager pull takes on a gated
    /// wake — [`sunshine::HostProbe`] in production, scripted in tests.
    pub sunshine: Arc<dyn sunshine::SunshineProbe>,
}

/// A running session service.
#[must_use = "dropping the stack shuts the session service down"]
#[derive(Debug)]
pub struct SessionStack {
    pub client: SessionClient,
    /// Detector-report seam for stream sources: the real detectors and
    /// the test Rig both report through it.
    pub stream: StreamClient,
    /// Resolved user idle timeouts as `(locked, unlocked)` seconds —
    /// each the min enabled across eligible TVs, 0 = disabled. The idle
    /// adapter re-registers its watch on every send: a changed value, or
    /// the same one again when the desk locks or unlocks.
    pub idle_timeouts: watch::Receiver<(u64, u64)>,
    /// Shared lock state: the lock watcher writes it (`LockedHint` seed +
    /// edges), the idle adapter's lock-wake policy reads it, and the core
    /// stamps it into the idle window when an idle action fires.
    pub is_locked: Arc<AtomicBool>,
    /// Shared foreground state: the lock watcher writes it (the session's
    /// `Active` seed + changes), the core's active-session arbitration gate
    /// reads it. Defaults `true` (assume active until logind says
    /// otherwise), so a non-logind host never suppresses automation.
    pub is_active: Arc<AtomicBool>,
    /// Set while a TV is owed a local return after its stream ended —
    /// handed to the idle adapter so the first local input after a stream
    /// wakes the panel the disconnect left dark.
    pub local_return_armed: Arc<AtomicBool>,
    /// Lock requests from the core, each naming the TV whose going-off event
    /// asked: the service hands them to [`spawn_locker`], which locks this
    /// user's seat session through logind.
    pub lock_requests: mpsc::UnboundedReceiver<Uuid>,
    /// The core and the store writer, for an orderly stop.
    pub tasks: SessionTasks,
}

/// The session's core task and its store writer.
#[derive(Debug)]
pub struct SessionTasks {
    shutdown: Arc<Notify>,
    core: tokio::task::JoinHandle<()>,
    store: Option<tokio::task::JoinHandle<()>>,
}

impl SessionTasks {
    /// Stop the core, then wait for the store writer to flush what it
    /// holds: the core's exit closes the writer's channel, which writes a
    /// snapshot still waiting out its debounce. Without this, a stop
    /// (logout's SIGTERM) loses an edit made just before it.
    pub async fn stop(self) {
        self.shutdown.notify_one();
        let _ = self.core.await;
        if let Some(store) = self.store {
            let _ = store.await;
        }
    }
}

/// Boot the session service: open both sessions, replay the store, and
/// run the core loop for the process lifetime.
pub async fn serve(options: SessionOptions) -> Result<SessionStack> {
    let system = zenoh::open(
        tisvlay_protocol::bootstrap::client_config_resilient(&options.system_socket)
            .context("system session config")?,
    )
    .await
    .map_err(|e| {
        anyhow!(
            "connect to system socket {}: {e}",
            options.system_socket.display()
        )
    })?;
    if let Some(parent) = options.user_socket.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create user socket dir {}", parent.display()))?;
    }
    let user = zenoh::open(
        tisvlay_protocol::bootstrap::router_config(&options.user_socket)
            .context("user session config")?,
    )
    .await
    .map_err(|e| {
        anyhow!(
            "listen on user socket {}: {e}",
            options.user_socket.display()
        )
    })?;
    let loaded = match &options.store {
        Some(path) => load_user_store(path)?,
        None => UserStoreSnapshot::default(),
    };
    // The writer's record of what's on disk is the file as loaded, before
    // the default profile is ensured below; a reload compares against it.
    let mut snapshot = loaded.clone();
    // The editable default profile exists
    // from first boot; stored edits to it survive (seed only if absent),
    // and its name stays pinned.
    if !snapshot
        .profile
        .iter()
        .any(|record| record.id == tisvlay_core::DEFAULT_USER_PROFILE_UUID)
    {
        let mut body = UserProfileConfig::full_default();
        body.name = tisvlay_core::DEFAULT_PROFILE_NAME.into();
        snapshot.profile.push(UserProfileRecord {
            id: tisvlay_core::DEFAULT_USER_PROFILE_UUID,
            body,
        });
    }
    for record in &mut snapshot.profile {
        if record.id == tisvlay_core::DEFAULT_USER_PROFILE_UUID {
            record.body.name = tisvlay_core::DEFAULT_PROFILE_NAME.into();
        }
    }
    let (persist, reloads, store_task) = match &options.store {
        Some(path) => {
            let (persist_tx, persist_rx) = mpsc::unbounded_channel();
            let (reload_tx, reload_rx) = mpsc::unbounded_channel();
            let task = tokio::spawn(store::store_task(
                path.clone(),
                loaded,
                persist_rx,
                reload_rx,
            ));
            (Some(persist_tx), Some(reload_tx), Some(task))
        }
        None => (None, None, None),
    };

    // RPC queries land in the core loop through a channel, like the
    // daemon bridge — one task owns all state, no locks.
    let (query_tx, queries) = mpsc::unbounded_channel::<Query>();
    let queryable = user
        .declare_queryable(user_profile::Incoming::wild(&options.site))
        .complete(true)
        .callback(move |query| {
            let _ = query_tx.send(query);
        })
        .await
        .map_err(|e| anyhow!("declare user rpc queryable: {e}"))?;

    // Stream rpcs on their own queryable family (verb rpc for
    // manual/hook sources); routed into the same core loop.
    let (stream_query_tx, stream_queries) = mpsc::unbounded_channel::<Query>();
    let stream_queryable = user
        .declare_queryable(user_stream::Incoming::wild(&options.site))
        .complete(true)
        .callback(move |query| {
            let _ = stream_query_tx.send(query);
        })
        .await
        .map_err(|e| anyhow!("declare stream rpc queryable: {e}"))?;

    // Liveliness after the rpc queryables: a client that observes the
    // service alive must find every rpc surface already declared.
    let alive = user
        .liveliness()
        .declare_token(keys::user_alive_session(&options.site))
        .await
        .map_err(|e| anyhow!("declare session liveliness: {e}"))?;

    // The daemon, through the SDK over this same system link: the fleet
    // (each TV's profile state, and its screen bit for the idle drift
    // re-assert) mirrored per daemon lifetime, the release check, and the
    // rpcs that carry out profile actions. Its events drive the core's
    // fleet sync.
    let daemon = tisvlay::DaemonClient::with_session(system.clone(), &options.site)
        .await
        .map_err(|e| anyhow!("mirror the daemon: {e}"))?;
    let daemon_events =
        tisvlay::StateWatcher::new(&daemon, None, None, tisvlay::StateWatcherConfig::default());

    // The TV powering off by itself, decided and published by the world.
    // Live only: no history, so a login or a restart can't replay an old
    // power-off into a lock.
    let tv_off_sub = system
        .declare_subscriber(keys::tv_power_off(&options.site))
        .await
        .map_err(|e| anyhow!("subscribe tv power-off: {e}"))?;
    // The TV's remote powering this PC off, live only for the same reason.
    let remote_power_sub = system
        .declare_subscriber(keys::remote_power(&options.site))
        .await
        .map_err(|e| anyhow!("subscribe remote power: {e}"))?;

    // The stream mirror the daemon hydrates on restart: a cache-1
    // AdvancedPublisher on the system link. Declared before the presence
    // token so the daemon reaches its `@adv` cache the moment it observes
    // the session alive. Served over a connect-only peer, but the
    // directly-dialed daemon still hydrates it — the counter-sequenced
    // cache shape constructs without an HLC, so no timestamping is needed
    // here.
    let stream_mirror = system
        .declare_publisher(keys::stream_state(&options.site))
        .encoding(Encoding::APPLICATION_JSON)
        .cache(CacheConfig::default().max_samples(1))
        .sample_miss_detection(MissDetectionConfig::default().sporadic_heartbeat(MISS_HEARTBEAT))
        .publisher_detection()
        .await
        .map_err(|e| anyhow!("declare stream mirror publisher: {e}"))?;

    // Presence on the system socket: a liveliness token the daemon (the
    // directly-dialed peer) observes even though this link is a
    // connect-only peer. Its DELETE — within a millisecond of a crash or a
    // clean exit — is the daemon's crash-robust departure signal, clearing
    // any armed state this session had mirrored. Held in `Core` so it lives
    // exactly as long as the service; the user-socket `user_alive_session`
    // token never reaches the system peer, so presence rides this one.
    let alive_system = system
        .liveliness()
        .declare_token(keys::session_alive(&options.site))
        .await
        .map_err(|e| anyhow!("declare session system liveliness: {e}"))?;

    let (event_tx, events) = mpsc::unbounded_channel();
    let (stream_tx, reports) = mpsc::unbounded_channel();
    let (lock_tx, lock_requests) = mpsc::unbounded_channel();
    let (idle_tx, idle_rx) = watch::channel((0u64, 0u64));
    let is_locked = Arc::new(AtomicBool::new(false));
    // Default true: assume the user is active until the lock watcher seeds
    // the real `Active` state, so startup and non-logind hosts never suppress.
    let is_active = Arc::new(AtomicBool::new(true));
    let local_return_armed = Arc::new(AtomicBool::new(false));

    let mut core = Core {
        system,
        user,
        sunshine: options.sunshine,
        site: options.site,
        profiles: snapshot
            .profile
            .into_iter()
            .map(|record| (record.id, record.body))
            .collect(),
        assignments: snapshot
            .assignment
            .into_iter()
            .map(|assignment| (assignment.tv, assignment.profile))
            .collect(),
        tvs: HashMap::new(),
        publishers: HashMap::new(),
        persist,
        reloads,
        state_path: options
            .store
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
        idle_tx,
        is_locked: is_locked.clone(),
        is_active: is_active.clone(),
        local_return_armed: local_return_armed.clone(),
        idle_fired: None,
        lit: HashMap::new(),
        drift_at: HashMap::new(),
        stream_sources: stream::StreamSources::default(),
        stream_armed: HashSet::new(),
        stream_started: HashSet::new(),
        stream_ended: HashSet::new(),
        stream_mirror,
        daemon,
        lock_tx,
        _alive: alive,
        _alive_system: alive_system,
    };
    let shutdown = Arc::new(Notify::new());
    let core_shutdown = Arc::clone(&shutdown);
    let core_task = tokio::spawn(async move {
        core.run(
            events,
            reports,
            queries,
            stream_queries,
            core_shutdown,
            FleetSubs {
                daemon: daemon_events,
                tv_off: tv_off_sub,
                remote_power: remote_power_sub,
            },
        )
        .await;
        drop(queryable);
        drop(stream_queryable);
    });

    Ok(SessionStack {
        client: SessionClient { tx: event_tx },
        stream: StreamClient { tx: stream_tx },
        lock_requests,
        idle_timeouts: idle_rx,
        is_locked,
        is_active,
        local_return_armed,
        tasks: SessionTasks {
            shutdown,
            core: core_task,
            store: store_task,
        },
    })
}

struct Core {
    system: Session,
    user: Session,
    /// The eager pull's Sunshine observation (see `eager_refresh_sunshine`).
    sunshine: Arc<dyn sunshine::SunshineProbe>,
    site: String,
    profiles: HashMap<Uuid, UserProfileConfig>,
    assignments: HashMap<Uuid, Uuid>,
    /// The daemon's TVs, as its mirror read at the last fleet sync.
    tvs: HashMap<Uuid, tisvlay::TvInfo>,
    publishers: HashMap<String, AdvancedPublisher<'static>>,
    persist: Option<mpsc::UnboundedSender<store::StoreMsg>>,
    /// The store writer's reload requests; `None` without a store file.
    reloads: Option<mpsc::UnboundedSender<store::ReloadRequest>>,
    /// For the `info` rpc (About pane row).
    state_path: String,
    idle_tx: watch::Sender<(u64, u64)>,
    /// Shared with the adapters; stamped into the idle window when an idle
    /// action fires, picking its grace (a core-local flag would miss the
    /// `LockedHint`-seeded auto-login lock, which arrives with no edge).
    is_locked: Arc<AtomicBool>,
    /// The session's foreground (`Active`) state, written by the lock
    /// watcher. `dispatch` gates seat-local automation on it so a
    /// backgrounded (fast-switched-away) user does not drive TVs the active
    /// user is using.
    is_active: Arc<AtomicBool>,
    /// Set while a TV is owed a local return after its stream ended.
    /// The idle adapter reads it so the first local input after a stream
    /// wakes the panel the disconnect left dark (`LocalReturn`).
    local_return_armed: Arc<AtomicBool>,
    /// An idle action fired and no activity has resumed since — the
    /// window in which a self-lighting panel counts as drift. Holds
    /// whether the desk was locked when it fired: that timer's timeout is
    /// the window's grace for as long as it stays open, so a desk that
    /// idled unlocked and locked afterwards keeps the unlocked timeout
    /// instead of taking on a locked one that may be off.
    idle_fired: Option<bool>,
    /// Per TV: lit, meaning connected, reporting its screen on and
    /// eligible. A TV nobody can see counts as dark, and so does one the
    /// automation leaves alone.
    lit: HashMap<Uuid, bool>,
    /// Armed drift re-asserts: TV → deadline (one idle-timeout of grace
    /// from the drift; a deliberate remote press gets its window).
    drift_at: HashMap<Uuid, tokio::time::Instant>,
    /// Live stream sources (the detector aggregate).
    stream_sources: stream::StreamSources,
    /// TVs the current sources arm, per their resolved profile — the
    /// while-streaming gate in `action_for` keys on membership.
    stream_armed: HashSet<Uuid>,
    /// TVs sent their stream start and not yet their end: the armed TVs
    /// that were eligible at some point since they armed. A started TV the
    /// fleet no longer lists keeps its entry while a source is live, so one
    /// that comes back still armed (the daemon restarted) isn't started
    /// again, and one that never does (it was removed) is forgotten when
    /// the sources end.
    stream_started: HashSet<Uuid>,
    /// TVs owed a local return: their stream ended because its sources
    /// did. A TV leaves when its next stream starts, and any event from an
    /// adapter empties the set, the return itself included.
    stream_ended: HashSet<Uuid>,
    /// Cache-1 mirror of the remote fact on the system link. The daemon
    /// hydrates its last sample on restart, so the fact survives a daemon
    /// bounce without any re-put from the session.
    stream_mirror: AdvancedPublisher<'static>,
    /// The daemon, for the fleet and the rpcs that carry out profile
    /// actions. Release-gated: against a daemon of another release, the
    /// fleet reads empty and nothing is sent.
    daemon: tisvlay::DaemonClient,
    /// Lock requests for the locker, which owns the D-Bus side.
    lock_tx: mpsc::UnboundedSender<Uuid>,
    _alive: zenoh::liveliness::LivelinessToken,
    /// System-socket presence token. Dropping it (Core drop, on crash or
    /// clean exit) sends the daemon its departure signal, a liveliness
    /// DELETE; held here so it lives exactly as long as the running service.
    _alive_system: zenoh::liveliness::LivelinessToken,
}

/// The core's inputs from the system socket: the daemon's events, and
/// the live going-off events.
struct FleetSubs {
    daemon: tisvlay::StateWatcher,
    tv_off: zenoh::pubsub::Subscriber<zenoh::handlers::FifoChannelHandler<zenoh::sample::Sample>>,
    remote_power:
        zenoh::pubsub::Subscriber<zenoh::handlers::FifoChannelHandler<zenoh::sample::Sample>>,
}

/// What may have moved the armed set, which decides how a TV leaving it
/// ends its stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArmedMove {
    /// A detector report: a stream that ends went away, and its TVs are
    /// owed a local return.
    Source,
    /// A profile or assignment edit, or the fleet: the end fires with no
    /// return owed.
    Policy,
    /// The eager Sunshine pull ahead of an event that supersedes the end:
    /// nothing fires.
    Superseded,
}

/// A going-off event the user profile's PC action answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoingOff {
    /// The TV powered off by itself (`on_tv_power_off`).
    TvPowerOff,
    /// The TV's remote powered this PC off (`on_remote_power`).
    RemotePower,
}

impl Core {
    async fn run(
        &mut self,
        mut events: mpsc::UnboundedReceiver<SessionEvent>,
        mut reports: mpsc::UnboundedReceiver<StreamReport>,
        mut queries: mpsc::UnboundedReceiver<Query>,
        mut stream_queries: mpsc::UnboundedReceiver<Query>,
        shutdown: Arc<Notify>,
        fleet: FleetSubs,
    ) {
        let FleetSubs {
            daemon: mut daemon_events,
            tv_off: tv_off_sub,
            remote_power: remote_power_sub,
        } = fleet;
        // Late joiners hydrate the catalog from these caches.
        for (id, body) in self.profiles.clone() {
            self.publish_profile(&id, &body).await;
        }
        for (tv, profile) in self.assignments.clone() {
            self.publish_assignment(&tv, Some(profile)).await;
        }
        self.recompute_idle();
        // Seed the remote fact (empty sources / empty armed) so late
        // joiners hydrate a defined state.
        self.publish_stream().await;
        info!(site = %self.site, "session core running");
        'run: loop {
            let next_drift = self.drift_at.values().min().copied();
            tokio::select! {
                event = events.recv() => match event {
                    None => break 'run,
                    Some(event) => {
                        // Pre-dispatch: a wake-ish gated event with a live
                        // Sunshine source refreshes it on a tight budget so
                        // the gate reads fresh state (a bounded await in this
                        // single-owner loop — see the method).
                        self.eager_refresh_sunshine(event).await;
                        self.dispatch(event).await;
                    }
                },
                report = reports.recv() => match report {
                    None => break 'run,
                    Some(report) => self.apply_stream_report(report).await,
                },
                query = queries.recv() => match query {
                    None => break 'run,
                    Some(query) => self.handle_query(query).await,
                },
                query = stream_queries.recv() => match query {
                    None => break 'run,
                    Some(query) => self.handle_stream_query(query).await,
                },
                event = daemon_events.next() => match event {
                    None => break 'run,
                    Some(event) => self.apply_daemon_event(event).await,
                },
                sample = tv_off_sub.recv_async() => match sample {
                    Err(_) => break 'run,
                    Ok(sample) => self.apply_going_off(&sample, GoingOff::TvPowerOff).await,
                },
                sample = remote_power_sub.recv_async() => match sample {
                    Err(_) => break 'run,
                    Ok(sample) => self.apply_going_off(&sample, GoingOff::RemotePower).await,
                },
                () = drift_deadline(next_drift) => self.reassert_due(),
                () = shutdown.notified() => break 'run,
            }
        }
        // Clean exit (a stop, or a channel closed on logout/restart): the
        // `_alive_system` token, dropped with `Core` immediately after,
        // sends a DELETE to the daemon's `session_alive` subscriber, which
        // clears the armed set. A crash that skips this path departs the same
        // token, so the daemon disarms on the DELETE either way — no empty
        // mirror put is needed.
    }

    /// A daemon event: re-read the fleet when it may have changed what the
    /// core uses (a TV's profile state, its screen bit or its link, the
    /// TVs themselves, or the daemon's lifetime and release).
    async fn apply_daemon_event(&mut self, event: tisvlay::StateEvent) {
        match &event {
            tisvlay::StateEvent::DaemonStateChanged(change) => {
                let path = keys::parse_tv_path(&self.site, &change.key).map(|(_, path)| path);
                if !matches!(
                    path,
                    Some(
                        payload::Meta::PATH
                            | payload::Identity::PATH
                            | payload::Power::PATH
                            | payload::Link::PATH
                    )
                ) {
                    return;
                }
            }
            tisvlay::StateEvent::VersionMismatch { ours, theirs, .. } => {
                warn!(
                    %ours,
                    %theirs,
                    "the daemon runs a release this session can't talk to: profile actions pause until the next login"
                );
            }
            _ => {}
        }
        self.sync_fleet().await;
    }

    /// Take the daemon mirror's TVs as the fleet. A mismatched daemon reads
    /// as no TVs, so nothing is dispatched to it.
    async fn sync_fleet(&mut self) {
        let fleet: HashMap<Uuid, tisvlay::TvInfo> = self
            .daemon
            .list_tvs()
            .unwrap_or_default()
            .into_iter()
            .map(|tv| (tv.uuid, tv))
            .collect();
        let mut lit_up = Vec::new();
        for (tv, info) in &fleet {
            // A panel is lit only while its TV is connected and says so: the
            // last report of a TV nobody can see is not a fact about its
            // panel. So a TV that comes back lit is a panel lighting up,
            // whatever it last said, and drifts like any other; nothing
            // about the outage is remembered. Eligibility is part of it,
            // read from the same row: the keys of one TV arrive in no fixed
            // order, and a lit TV whose meta lands last, or whose input
            // switches to the PC, lights up when it becomes eligible.
            let lit = info.connected && info.is_screen_on && info.eligible;
            let was = self.lit.insert(*tv, lit);
            if lit && was != Some(true) {
                lit_up.push(*tv);
            } else if !lit {
                // Back in compliance — cancel any pending re-assert.
                self.drift_at.remove(tv);
            }
        }
        self.lit.retain(|tv, _| fleet.contains_key(tv));
        self.drift_at.retain(|tv, _| fleet.contains_key(tv));
        self.tvs = fleet;
        for tv in lit_up {
            self.arm_drift(tv);
        }
        self.recompute_idle();
        // The fleet changed — a new TV (or a profile shift reflected in
        // its meta) can move the armed set. TV hydration can postdate a
        // detector report on a cold start (the system link's first connect
        // may fail and reconnect after a source is already live), so this
        // is the edge that arms a just-learned TV and starts its stream,
        // once the TV reads eligible.
        self.rearm_streams().await;
    }

    /// A panel lit itself while an idle action holds (a stray remote
    /// press at the lock screen): give it one idle-timeout of grace,
    /// then re-assert the idle action. Gated exactly like the original
    /// dispatch — a lit TV is an eligible one, which carries the
    /// automate_when/primary-input policy, a backgrounded session drives
    /// nothing, and a stream's gate holds — and only dark intents re-assert.
    fn arm_drift(&mut self, tv: Uuid) {
        let Some(locked_when_idled) = self.idle_fired else {
            return;
        };
        if !self.is_active.load(Ordering::SeqCst) {
            return;
        }
        let resolved = self.resolve_for(&tv);
        if !matches!(
            resolved.on_idle_timeout.action(),
            SessionAction::ScreenOff | SessionAction::PowerOff
        ) {
            return;
        }
        let grace = if locked_when_idled {
            resolved.locked_idle_timeout_seconds
        } else {
            resolved.unlocked_idle_timeout_seconds
        };
        if grace == 0 {
            return;
        }
        let Some(deadline) = grace_end(grace) else {
            return;
        };
        debug!(%tv, grace, "screen drift while idle; re-assert armed");
        self.drift_at.insert(tv, deadline);
    }

    /// Fire due drift re-asserts: still idle and still lit (so still
    /// eligible) → re-dispatch the idle action through the normal rpc rail.
    fn reassert_due(&mut self) {
        let now = tokio::time::Instant::now();
        let due: Vec<Uuid> = self
            .drift_at
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(tv, _)| *tv)
            .collect();
        for tv in due {
            self.drift_at.remove(&tv);
            if self.idle_fired.is_none()
                || !self.is_active.load(Ordering::SeqCst)
                || self.lit.get(&tv) != Some(&true)
            {
                continue;
            }
            // Through the stream gate, as the idle timeout itself goes.
            let action = self.action_for(&tv, SessionEvent::IdleTimeout);
            debug!(%tv, ?action, "re-asserting idle action after screen drift");
            self.call_tv(tv, action);
        }
    }

    /// Apply a detector report: fold it into the source set, recompute
    /// the armed projection, publish the fact once, and drive each TV's
    /// connect/disconnect edge as it joins or leaves the armed set.
    async fn apply_stream_report(&mut self, report: StreamReport) {
        if !self.stream_sources.apply(&report) {
            return;
        }
        debug!(?report, "stream source report applied");
        // Edges on the ARMED SET, not raw source presence: an unarmed
        // source (a screencast with capture-arming off, OBS or a browser
        // tab-share) must not fire the connect action. Any live-set change
        // republishes the fact, but only a TV's own move in or out of the
        // armed set drives its connect/disconnect event.
        self.recompute_stream_armed();
        self.publish_stream().await;
        self.stream_edges(ArmedMove::Source).await;
    }

    /// Recompute the armed set after something other than a source report
    /// may have moved it (a profile or assignment edit, the fleet),
    /// publish the fact if it did, and drive the per-TV edges. The edges
    /// run even when the set stands: an armed TV that has just become
    /// eligible starts its stream now.
    async fn rearm_streams(&mut self) {
        if self.recompute_stream_armed() {
            self.publish_stream().await;
        }
        self.stream_edges(ArmedMove::Policy).await;
    }

    /// Drive the stream events from the armed set, per TV. A TV starts its
    /// stream when it is armed and eligible and hasn't started
    /// (`StreamStart` to it alone), and ends it when it is no longer
    /// armed (`StreamEnd` to it alone), so every start has its end. A
    /// started TV missing from the fleet is not judged while a source is
    /// live: the armed set is computed over the fleet, which a daemon
    /// restart empties and refills, and that is no move of the TV's own.
    /// It ends when it is listed again and no longer armed, or when the
    /// sources end. An end
    /// a source report brought is the stream going away, and arms the
    /// local return for that TV; an end from a profile edit or the fleet
    /// leaves no return owed. The ends go out before the starts.
    async fn stream_edges(&mut self, cause: ArmedMove) {
        let sources_live = self.stream_sources.any();
        let ended: HashSet<Uuid> = self
            .stream_started
            .difference(&self.stream_armed)
            .filter(|tv| !sources_live || self.tvs.contains_key(tv))
            .copied()
            .collect();
        let started: HashSet<Uuid> = self
            .stream_armed
            .difference(&self.stream_started)
            .filter(|tv| self.tvs.get(tv).is_some_and(|info| info.eligible))
            .copied()
            .collect();
        if !ended.is_empty() {
            self.stream_started.retain(|tv| !ended.contains(tv));
            if cause == ArmedMove::Source {
                self.stream_ended.extend(&ended);
                self.sync_return_watch();
            }
            if cause != ArmedMove::Superseded {
                self.dispatch_to(SessionEvent::StreamEnd, Some(ended)).await;
            }
        }
        if !started.is_empty() {
            self.stream_started.extend(&started);
            self.stream_ended.retain(|tv| !started.contains(tv));
            self.sync_return_watch();
            self.dispatch_to(SessionEvent::StreamStart, Some(started))
                .await;
        }
    }

    /// The return watch the idle adapter reads: armed while some TV is
    /// owed a local return.
    fn sync_return_watch(&self) {
        self.local_return_armed
            .store(!self.stream_ended.is_empty(), Ordering::SeqCst);
    }

    /// Recompute the armed set from the live source kinds crossed with each
    /// known TV's resolved profile. A pure state update: it moves
    /// `stream_armed` and returns whether the set changed, publishing
    /// nothing — every caller publishes exactly once on a change. With no
    /// live source nothing can arm, so the empty-source case clears the set
    /// and skips resolving any profile (hydration replays this per meta
    /// sample).
    fn recompute_stream_armed(&mut self) -> bool {
        if !self.stream_sources.any() {
            if self.stream_armed.is_empty() {
                return false;
            }
            self.stream_armed.clear();
            return true;
        }
        let kinds = self.stream_sources.kinds();
        let armed: HashSet<Uuid> =
            stream::compute_armed(self.tvs.keys(), &kinds, |tv| self.resolve_for(tv))
                .into_iter()
                .collect();
        if armed != self.stream_armed {
            self.stream_armed = armed;
            true
        } else {
            false
        }
    }

    /// Publish the fact both ways: cached pub on the user socket, cached
    /// mirror on the system socket. The `StreamState` is built once
    /// and reused for both puts.
    async fn publish_stream(&mut self) {
        let state = self.stream_state();
        let key = keys::user_stream_state(&self.site);
        match serde_json::to_value(&state) {
            Ok(payload) => self.publish(&key, &payload).await,
            Err(e) => warn!(%e, "stream serialize failed"),
        }
        self.mirror_state(&state).await;
    }

    /// Publish a fact to the system-socket mirror through the cache-1
    /// AdvancedPublisher. The directly-dialed daemon hydrates its last
    /// sample on restart, so the fact survives a daemon bounce without a
    /// re-put; a live daemon receives it as an ordinary sample.
    async fn mirror_state(&self, state: &payload::StreamState) {
        let bytes = match serde_json::to_vec(state) {
            Ok(bytes) => bytes,
            Err(e) => {
                warn!(%e, "stream mirror serialize failed");
                return;
            }
        };
        if let Err(e) = self.stream_mirror.put(bytes).await {
            warn!(%e, "stream mirror put failed");
        }
    }

    /// The current fact: live sources + the armed projection (sorted).
    fn stream_state(&self) -> payload::StreamState {
        let mut armed: Vec<Uuid> = self.stream_armed.iter().copied().collect();
        armed.sort();
        payload::StreamState {
            sources: self.stream_sources.snapshot(),
            armed,
        }
    }

    /// Serve the remote verb rpc: `set { source, active }` toggles a
    /// manual source; `status` returns the current fact.
    async fn handle_stream_query(&mut self, query: Query) {
        let Some(((), incoming)) = user_stream::Incoming::receive(&self.site, query).await else {
            return;
        };
        match incoming {
            user_stream::Incoming::Set(request, responder) => {
                let source = request.source.unwrap_or_else(|| "manual".into());
                self.apply_stream_report(StreamReport::manual(source, request.active))
                    .await;
                responder.ok(&self.stream_state()).await;
            }
            user_stream::Incoming::Status((), responder) => {
                responder.ok(&self.stream_state()).await;
            }
        }
    }

    /// Eager Sunshine refresh, run before an event whose dispatch the gate
    /// is currently suppressing. The continuous poll disarms the Sunshine
    /// source only within its interval, so a user returning inside that
    /// window could hit a suppressed dispatch for up to one tick. The gate
    /// and the detector share this process, so a suppressed dispatch pulls
    /// `/serverinfo` synchronously and decides on fresh state: if the stream
    /// has ended the source clears here, un-gating the action immediately
    /// instead of waiting for the poll.
    ///
    /// Bounded: awaits up to `EAGER_TIMEOUT` in the single-owner Core loop,
    /// and only when a live Sunshine source is holding down a real dispatch
    /// (see `eager_refresh_applies`) — infrequent and tight, which is why the
    /// budget is small and the trigger narrow. A stream it ends this way
    /// ends silently (see `refresh_sunshine`), and the poll, which reports
    /// its level every tick, re-arms one that resumes.
    async fn eager_refresh_sunshine(&mut self, event: SessionEvent) {
        let has_sunshine = self
            .stream_sources
            .has_kind(payload::StreamSourceKind::Sunshine);
        let armed_actions: Vec<tisvlay_core::EventAction> = self
            .stream_armed
            .iter()
            .map(|tv| self.raw_action_for(tv, event))
            .collect();
        if !eager_refresh_applies(event, has_sunshine, armed_actions.into_iter()) {
            return;
        }
        // The poll owns the single (Sunshine, "serverinfo") key and it is
        // live here (checked above).
        self.refresh_sunshine().await;
    }

    /// Refresh the live Sunshine source on a tight budget, folding the
    /// observation against armed = true: Free/Absent clears the source,
    /// Busy/Unknown leaves it. A TV this disarms ends its stream with no
    /// `StreamEnd` and no return owed: the pull runs ahead of an event
    /// from the person at the desk, which is what the TV should answer,
    /// and an end's action sent beside that event's could land after it.
    async fn refresh_sunshine(&mut self) {
        let observation = self.sunshine.observe(sunshine::EAGER_TIMEOUT).await;
        if let (_, Some(report)) = sunshine::decide(true, observation)
            && self.stream_sources.apply(&report)
        {
            self.recompute_stream_armed();
            self.publish_stream().await;
            self.stream_edges(ArmedMove::Superseded).await;
        }
    }

    /// A going-off event from the world (`event/tv-power-off`,
    /// `event/remote-power`): decode it, drop one older than
    /// [`TV_EVENT_MAX_AGE`] (delivered late across a link gap), and act.
    async fn apply_going_off(&mut self, sample: &zenoh::sample::Sample, event: GoingOff) {
        let bytes = sample.payload().to_bytes();
        let tv = match event {
            GoingOff::TvPowerOff => {
                serde_json::from_slice::<payload::TvPowerOff>(&bytes).map(|event| event.tv)
            }
            GoingOff::RemotePower => {
                serde_json::from_slice::<payload::RemotePower>(&bytes).map(|event| event.tv)
            }
        };
        let tv = match tv {
            Ok(tv) => tv,
            Err(e) => {
                warn!(%e, ?event, "undecodable going-off event");
                return;
            }
        };
        if let Some(at) = sample.timestamp().map(|t| t.get_time().to_system_time())
            && !fresh(at, SystemTime::now())
        {
            debug!(%tv, ?event, "stale going-off event dropped");
            return;
        }
        self.going_off(tv, event).await;
    }

    /// Run the user profile's PC action for a going-off event, for a
    /// managed TV and the seat's active user only, and never while a stream
    /// arms the TV. The TV powering off by itself is also gated on the TV's
    /// input (`eligible`), like the seat-local events; the remote's power
    /// key is addressed to the PC, so it isn't.
    async fn going_off(&mut self, tv: Uuid, event: GoingOff) {
        let profile = self.resolve_for(&tv);
        let action = match event {
            GoingOff::TvPowerOff => profile.on_tv_power_off,
            GoingOff::RemotePower => profile.on_remote_power,
        };
        match action {
            UserLockAction::None => return,
            UserLockAction::Lock => {}
        }
        if !self.is_active.load(Ordering::SeqCst) {
            debug!(%tv, ?event, "not the seat's active user");
            return;
        }
        let Some(meta) = self.tvs.get(&tv) else {
            debug!(%tv, ?event, "unknown TV");
            return;
        };
        if !meta.managed {
            debug!(%tv, ?event, "not managed");
            return;
        }
        if event == GoingOff::TvPowerOff && !meta.eligible {
            debug!(%tv, ?event, "automation gated off");
            return;
        }
        // A live Sunshine source reads fresh first: a stream that just
        // ended must not hold the lock back.
        if self
            .stream_sources
            .has_kind(payload::StreamSourceKind::Sunshine)
        {
            self.refresh_sunshine().await;
        }
        if self.stream_armed.contains(&tv) {
            debug!(%tv, ?event, "a stream arms the TV");
            return;
        }
        info!(%tv, ?event, "locking the session");
        let _ = self.lock_tx.send(tv);
    }

    /// An event from an adapter: for every TV, except that the local return
    /// goes to the TVs owed one. Any other event supersedes the return.
    /// The stream edges are the core's own to raise, from the armed set;
    /// one sent in from outside names no TV and is dropped.
    async fn dispatch(&mut self, event: SessionEvent) {
        let only = match event {
            _ if event.is_stream_edge() => {
                debug!(?event, "stream edge from outside the core dropped");
                return;
            }
            SessionEvent::LocalReturn => Some(std::mem::take(&mut self.stream_ended)),
            _ => {
                self.stream_ended.clear();
                None
            }
        };
        self.sync_return_watch();
        self.dispatch_to(event, only).await;
    }

    /// Session event → per-TV user-profile action, called through the
    /// system daemon's rpcs: for every TV, or for the TVs in `only`. The
    /// tap publish comes first so observers see the cause before the
    /// effects.
    async fn dispatch_to(&mut self, event: SessionEvent, only: Option<HashSet<Uuid>>) {
        // One observability point for every session event (lock, idle,
        // stream) as it enters the core — the audit seam across transports.
        debug!(?event, "session event");
        // Idle-drift bookkeeping: an idle action opens the drift window,
        // and any activity closes it (a fresh idle cycle will re-open it
        // through its own timer).
        match event {
            SessionEvent::IdleTimeout => {
                self.idle_fired = Some(self.is_locked.load(Ordering::SeqCst));
            }
            // Stream start and end are orthogonal to the idle-drift
            // window — they neither open nor close it.
            _ if event.is_stream_edge() => {}
            // A lock isn't activity. A desk that idled and then locked on
            // its own is as idle as before, so the window stays as it is,
            // under the timeout that opened it. A lock from the keyboard
            // follows activity, which closed it already; one with no
            // input behind it (a remote lock, the TV's power key locking
            // the PC) leaves a desk nobody is at, and the locked rule,
            // counting from this lock, opens it.
            SessionEvent::Lock => {}
            // Anything else is someone at the desk.
            _ => {
                self.idle_fired = None;
                self.drift_at.clear();
            }
        }
        // Each idle rule applies to one lock state, and a rule that idled
        // under the other one said nothing: its edge is spent, and the
        // watch won't repeat it for a desk nobody touches. So the lock
        // state changing starts the rules over, and the one that now
        // applies counts its timeout from here.
        if matches!(event, SessionEvent::Lock | SessionEvent::Unlock) {
            self.idle_tx.send_modify(|_| {});
        }
        let tap = keys::session_event(&self.site, event.tap_name());
        if let Err(e) = self
            .system
            .put(tap.as_str(), b"{}".to_vec())
            .encoding(Encoding::APPLICATION_JSON)
            .await
        {
            warn!(%tap, %e, "session tap publish failed");
        }
        // Active-session arbitration: while this user's session is not the
        // seat's foreground, suppress its seat-local automation so a
        // backgrounded (fast-switched-away) user cannot drive TVs the active
        // user is using. Absolute — no off-going/on-going exception, since a
        // backgrounded off would disrupt a shared TV's active user. Stream
        // edges are a separate, seatless axis and keep their while-streaming gate.
        // The audit tap above still fires; only the automation is suppressed.
        if event.is_seat_local() && !self.is_active.load(Ordering::SeqCst) {
            debug!(?event, "automation suppressed (session not active)");
            return;
        }
        for (tv, meta) in &self.tvs {
            if only.as_ref().is_some_and(|only| !only.contains(tv)) {
                continue;
            }
            if !meta.eligible {
                debug!(%tv, ?event, "automation gated off");
                continue;
            }
            let action = self.action_for(tv, event);
            if action == SessionAction::None {
                continue;
            }
            debug!(%tv, ?event, ?action, "user profile action");
            self.call_tv(*tv, action);
        }
    }

    /// Carry out a profile action through the daemon client; failures are
    /// logged, not fatal — the daemon's own retry tier owns delivery. The
    /// resolved restore flag rides the rpc as resolved intent: the world
    /// honors it without knowing the session's event vocabulary, and
    /// manual clients (which never set it) stay input-neutral.
    fn call_tv(&self, tv: Uuid, spec: tisvlay_core::EventAction) {
        if spec.action() == SessionAction::None {
            return;
        }
        let daemon = self.daemon.clone();
        // A TV already known to be down will turn the action away; that
        // is the expected answer, not news.
        let known_down = self.tvs.get(&tv).is_some_and(|info| !info.connected);
        // Spawned so the release check, the matching gate and the rpc
        // timeout never block the core select.
        tokio::spawn(async move {
            let action = spec.action();
            match daemon.apply_action(tv, spec).await {
                Ok(()) => info!(%tv, ?action, "profile action acked"),
                Err(error) if known_down => {
                    info!(%tv, ?action, %error, "profile action failed: the TV is disconnected");
                }
                Err(error) => warn!(%tv, ?action, %error, "profile action failed"),
            }
        });
    }

    /// The resolved action for this event *before* the stream gate: the
    /// chain per field (assignment → profile → editable default
    /// profile → hard-coded floor). One field per event, no direction bias
    /// — an event carries no inherent wake/off-going meaning, only the
    /// profile it resolves through does.
    fn raw_action_for(&self, tv: &Uuid, event: SessionEvent) -> tisvlay_core::EventAction {
        let resolved = self.resolve_for(tv);
        match event {
            SessionEvent::Lock => resolved.on_session_lock,
            SessionEvent::Unlock => resolved.on_session_unlock,
            SessionEvent::LockWake => resolved.on_lock_wake,
            SessionEvent::IdleTimeout => resolved.on_idle_timeout,
            SessionEvent::IdleResume => resolved.on_idle_resume,
            SessionEvent::StreamStart => resolved.on_stream_start,
            SessionEvent::StreamEnd => resolved.on_stream_end,
            SessionEvent::LocalReturn => resolved.on_local_return,
        }
    }

    /// The dispatched action: the raw mapping with the stream gate applied.
    /// While a TV is armed, an action whose `while_streaming` gate is `false`
    /// is suppressed (dispatches nothing) — a pure gate, so an unarmed TV is
    /// never affected and the gate can never originate an action. The gate
    /// is ignored on the connect/disconnect events (those fire at the arming
    /// edge itself, where honoring the gate would swallow the action).
    fn action_for(&self, tv: &Uuid, event: SessionEvent) -> tisvlay_core::EventAction {
        let action = self.raw_action_for(tv, event);
        if !event.is_stream_edge() && self.stream_armed.contains(tv) && !action.while_streaming() {
            return SessionAction::None.into();
        }
        action
    }

    /// Merge an assignment through the editable default profile down to
    /// the hard-coded floor.
    fn resolve_for(&self, tv: &Uuid) -> ResolvedUserProfile {
        // Merge off borrowed bodies — `merge_with_base`/`resolve` take refs,
        // so an absent assignment or default profile falls back to a shared
        // empty rather than cloning whole config bodies (this runs per TV on
        // every arming recompute).
        let empty = UserProfileConfig::default();
        let assigned = self
            .assignments
            .get(tv)
            .filter(|profile| **profile != tisvlay_core::DEFAULT_USER_PROFILE_UUID)
            .and_then(|profile| self.profiles.get(profile))
            .unwrap_or(&empty);
        let default_body = self
            .profiles
            .get(&tisvlay_core::DEFAULT_USER_PROFILE_UUID)
            .unwrap_or(&empty);
        assigned.merge_with_base(default_body).resolve()
    }

    /// Shortest enabled idle timeouts (locked, unlocked) across
    /// eligible TVs' resolved profiles — the wayland adapter's
    /// registration values.
    fn recompute_idle(&self) {
        let mut timeouts = (0u64, 0u64);
        let merge = |slot: &mut u64, seconds: u64| {
            if seconds > 0 && (*slot == 0 || seconds < *slot) {
                *slot = seconds;
            }
        };
        for (tv, meta) in &self.tvs {
            if !meta.eligible {
                continue;
            }
            let resolved = self.resolve_for(tv);
            merge(&mut timeouts.0, resolved.locked_idle_timeout_seconds);
            merge(&mut timeouts.1, resolved.unlocked_idle_timeout_seconds);
        }
        self.idle_tx.send_if_modified(|current| {
            let changed = *current != timeouts;
            *current = timeouts;
            changed
        });
    }

    /// The persisted form, sorted by id: the maps iterate in no fixed
    /// order, and a stable one keeps unchanged writes skipped and a hand
    /// comment next to its entry.
    fn snapshot(&self) -> UserStoreSnapshot {
        let mut profile: Vec<UserProfileRecord> = self
            .profiles
            .iter()
            .map(|(id, body)| UserProfileRecord {
                id: *id,
                body: body.clone(),
            })
            .collect();
        profile.sort_by_key(|record| record.id);
        let mut assignment: Vec<Assignment> = self
            .assignments
            .iter()
            .map(|(tv, profile)| Assignment {
                tv: *tv,
                profile: *profile,
            })
            .collect();
        assignment.sort_by_key(|assignment| assignment.tv);
        UserStoreSnapshot {
            version: UserStoreSnapshot::default().version,
            profile,
            assignment,
        }
    }

    fn persist(&self) {
        if let Some(tx) = &self.persist {
            let _ = tx.send(store::StoreMsg::Persist(self.snapshot()));
        }
    }

    /// Apply a hand edit of the store file. The writer reads it and hands
    /// over the edit since what it last wrote; only that difference
    /// applies, so changes still awaiting their write survive, and the
    /// file wins where both changed the same profile or assignment.
    async fn reload(&mut self) -> Result<rpc::ReloadReport, WireError> {
        let Some(reloads) = &self.reloads else {
            return Err(WireError::no_store());
        };
        let (reply, edit) = tokio::sync::oneshot::channel();
        reloads
            .send(store::ReloadRequest { reply })
            .map_err(|_| WireError::internal("the store writer is gone"))?;
        let edit = edit
            .await
            .map_err(|_| WireError::internal("the store writer is gone"))??;
        let result = self.apply_edit(&edit).await;
        if let Some(tx) = &self.persist {
            let applied = result.is_ok().then(|| edit.disk.clone());
            let _ = tx.send(store::StoreMsg::Reloaded(applied));
        }
        if result.as_ref().is_ok_and(|report| report.changed) {
            info!("applied a hand edit of the user store");
            self.persist();
        }
        result
    }

    async fn apply_edit(
        &mut self,
        edit: &store::UserStoreEdit,
    ) -> Result<rpc::ReloadReport, WireError> {
        // Ids key the merge, so a file that repeats one is ambiguous.
        fn first_duplicate(ids: impl IntoIterator<Item = Uuid>) -> Option<Uuid> {
            let mut seen = HashSet::new();
            ids.into_iter().find(|&id| !seen.insert(id))
        }
        if let Some(id) = first_duplicate(edit.disk.profile.iter().map(|record| record.id)) {
            return Err(WireError::bad_request(format!(
                "the file lists profile {id} twice"
            )));
        }
        if let Some(tv) =
            first_duplicate(edit.disk.assignment.iter().map(|assignment| assignment.tv))
        {
            return Err(WireError::bad_request(format!(
                "the file assigns TV {tv} twice"
            )));
        }
        let index_profiles = |snapshot: &UserStoreSnapshot| -> HashMap<Uuid, UserProfileConfig> {
            snapshot
                .profile
                .iter()
                .map(|record| (record.id, record.body.clone()))
                .collect()
        };
        let index_assignments = |snapshot: &UserStoreSnapshot| -> HashMap<Uuid, Uuid> {
            snapshot
                .assignment
                .iter()
                .map(|assignment| (assignment.tv, assignment.profile))
                .collect()
        };
        let (base_profiles, disk_profiles) =
            (index_profiles(&edit.base), index_profiles(&edit.disk));
        let (base_assigned, disk_assigned) =
            (index_assignments(&edit.base), index_assignments(&edit.disk));
        // Per field: a client change to another field of the same profile,
        // still waiting to be written, survives. A profile the file adds
        // (or one the session no longer holds) takes the file's body.
        let changed_profiles: Vec<(Uuid, UserProfileConfig)> = disk_profiles
            .iter()
            .filter(|(id, body)| base_profiles.get(id) != Some(*body))
            .map(|(id, disk)| {
                let body = match (base_profiles.get(id), self.profiles.get(id)) {
                    (Some(base), Some(current)) => current.merge_edit(base, disk),
                    _ => disk.clone(),
                };
                (*id, body)
            })
            .collect();
        let removed_profiles: Vec<Uuid> = base_profiles
            .keys()
            .filter(|id| !disk_profiles.contains_key(id))
            .copied()
            .collect();
        let changed_assignments: Vec<(Uuid, Uuid)> = disk_assigned
            .iter()
            .filter(|(tv, profile)| base_assigned.get(tv) != Some(*profile))
            .map(|(tv, profile)| (*tv, *profile))
            .collect();
        let removed_assignments: Vec<Uuid> = base_assigned
            .keys()
            .filter(|tv| !disk_assigned.contains_key(tv))
            .copied()
            .collect();
        if changed_profiles.is_empty()
            && removed_profiles.is_empty()
            && changed_assignments.is_empty()
            && removed_assignments.is_empty()
        {
            return Ok(rpc::ReloadReport { changed: false });
        }

        // Validate everything before applying anything.
        if removed_profiles.contains(&tisvlay_core::DEFAULT_USER_PROFILE_UUID) {
            return Err(WireError::profile_reserved(
                tisvlay_core::DEFAULT_USER_PROFILE_UUID,
            ));
        }
        if let Some((_, body)) = changed_profiles
            .iter()
            .find(|(id, _)| *id == tisvlay_core::DEFAULT_USER_PROFILE_UUID)
            && body.name.trim() != tisvlay_core::DEFAULT_PROFILE_NAME
        {
            return Err(WireError::bad_request(format!(
                "default profile's name must be \"{}\"",
                tisvlay_core::DEFAULT_PROFILE_NAME
            )));
        }
        let mut profiles_after = self.profiles.clone();
        for (id, body) in &changed_profiles {
            profiles_after.insert(*id, body.clone());
        }
        for id in &removed_profiles {
            profiles_after.remove(id);
        }
        let mut assignments_after = self.assignments.clone();
        for (tv, profile) in &changed_assignments {
            assignments_after.insert(*tv, *profile);
        }
        for tv in &removed_assignments {
            assignments_after.remove(tv);
        }
        if let Some(profile) = assignments_after
            .values()
            .find(|profile| !profiles_after.contains_key(profile))
        {
            return Err(if removed_profiles.contains(profile) {
                WireError::profile_in_use(*profile)
            } else {
                WireError::profile_not_found(*profile)
            });
        }

        // Apply: profiles first, so assignments name existing ones.
        for (id, body) in &changed_profiles {
            self.profiles.insert(*id, body.clone());
            self.publish_profile(id, body).await;
        }
        for (tv, profile) in &changed_assignments {
            self.assignments.insert(*tv, *profile);
            self.publish_assignment(tv, Some(*profile)).await;
        }
        for tv in &removed_assignments {
            self.assignments.remove(tv);
            self.delete_key(&keys::user_tv_profile(&self.site, tv))
                .await;
        }
        for id in &removed_profiles {
            self.profiles.remove(id);
            self.delete_key(&keys::user_profile(&self.site, id)).await;
        }
        self.recompute_idle();
        self.rearm_streams().await;
        Ok(rpc::ReloadReport { changed: true })
    }

    async fn handle_query(&mut self, query: Query) {
        let Some(((), incoming)) = user_profile::Incoming::receive(&self.site, query).await else {
            return;
        };
        match incoming {
            user_profile::Incoming::Create(request, responder) => {
                responder.answer(self.create_profile(request).await).await;
            }
            user_profile::Incoming::Update(request, responder) => {
                responder.answer(self.update_profile(request).await).await;
            }
            user_profile::Incoming::Duplicate(request, responder) => {
                responder
                    .answer(self.duplicate_profile(request).await)
                    .await;
            }
            user_profile::Incoming::Delete(request, responder) => {
                responder
                    .answer(self.delete_profile(request.id).await)
                    .await;
            }
            user_profile::Incoming::Info((), responder) => {
                let info = rpc::ServiceInfo {
                    version: tisvlay_protocol::VERSION.into(),
                    state_path: self.state_path.clone(),
                    sleep: None,
                    keys: self.publishers.keys().cloned().collect(),
                };
                responder.ok(&info).await;
            }
            user_profile::Incoming::Defaults((), responder) => {
                // The hard-coded floor as a Body — the editable default
                // profile sits between this and child profiles.
                let mut floor = UserProfileConfig::full_default();
                floor.name = tisvlay_core::DEFAULT_PROFILE_NAME.into();
                responder.ok(&floor).await;
            }
            user_profile::Incoming::Effective(request, responder) => {
                responder.ok(&self.resolve_for(&request.id)).await;
            }
            user_profile::Incoming::Assign(request, responder) => {
                responder.answer(self.assign_profile(request).await).await;
            }
            user_profile::Incoming::Reload((), responder) => {
                responder.answer(self.reload().await).await;
            }
        }
    }

    async fn create_profile(
        &mut self,
        request: rpc::UserProfileCreate,
    ) -> Result<rpc::Created, WireError> {
        let id = request.id.unwrap_or_else(Uuid::new_v4);
        let mut body = request.body;
        if id == tisvlay_core::DEFAULT_USER_PROFILE_UUID {
            // Re-creating the reserved default is an upsert with the name
            // pinned.
            body.name = tisvlay_core::DEFAULT_PROFILE_NAME.into();
        } else if self.profiles.contains_key(&id) {
            return Err(WireError::profile_exists(id));
        }
        self.profiles.insert(id, body.clone());
        self.publish_profile(&id, &body).await;
        self.persist();
        self.recompute_idle();
        self.rearm_streams().await;
        Ok(rpc::Created { id })
    }

    async fn update_profile(
        &mut self,
        request: rpc::UserProfileUpdate,
    ) -> Result<rpc::Ack, WireError> {
        if !self.profiles.contains_key(&request.id) {
            return Err(WireError::profile_not_found(request.id));
        }
        if request.id == tisvlay_core::DEFAULT_USER_PROFILE_UUID
            && request.body.name.trim() != tisvlay_core::DEFAULT_PROFILE_NAME
        {
            return Err(WireError::bad_request(format!(
                "default profile's name must be \"{}\"",
                tisvlay_core::DEFAULT_PROFILE_NAME
            )));
        }
        self.profiles.insert(request.id, request.body.clone());
        self.publish_profile(&request.id, &request.body).await;
        self.persist();
        self.recompute_idle();
        self.rearm_streams().await;
        Ok(rpc::Ack {})
    }

    async fn duplicate_profile(
        &mut self,
        request: rpc::ProfileDuplicate,
    ) -> Result<rpc::Created, WireError> {
        let Some(mut body) = self.profiles.get(&request.id).cloned() else {
            return Err(WireError::profile_not_found(request.id));
        };
        let id = Uuid::new_v4();
        body.name = request.name;
        self.profiles.insert(id, body.clone());
        self.publish_profile(&id, &body).await;
        self.persist();
        Ok(rpc::Created { id })
    }

    async fn delete_profile(&mut self, id: Uuid) -> Result<rpc::Ack, WireError> {
        if id == tisvlay_core::DEFAULT_USER_PROFILE_UUID {
            return Err(WireError::profile_reserved(id));
        }
        if !self.profiles.contains_key(&id) {
            return Err(WireError::profile_not_found(id));
        }
        if self.assignments.values().any(|profile| *profile == id) {
            return Err(WireError::profile_in_use(id));
        }
        self.profiles.remove(&id);
        self.delete_key(&keys::user_profile(&self.site, &id)).await;
        self.persist();
        self.recompute_idle();
        self.rearm_streams().await;
        Ok(rpc::Ack {})
    }

    async fn assign_profile(&mut self, request: rpc::UserAssign) -> Result<rpc::Ack, WireError> {
        if let Some(profile) = request.profile {
            if !self.profiles.contains_key(&profile) {
                return Err(WireError::profile_not_found(profile));
            }
            self.assignments.insert(request.tv, profile);
            self.publish_assignment(&request.tv, Some(profile)).await;
        } else {
            self.assignments.remove(&request.tv);
            self.delete_key(&keys::user_tv_profile(&self.site, &request.tv))
                .await;
        }
        self.persist();
        self.recompute_idle();
        self.rearm_streams().await;
        Ok(rpc::Ack {})
    }

    async fn publish_profile(&mut self, id: &Uuid, body: &UserProfileConfig) {
        match serde_json::to_value(body) {
            Ok(payload) => {
                let key = keys::user_profile(&self.site, id);
                self.publish(&key, &payload).await;
            }
            Err(e) => warn!(%e, "user profile serialize failed"),
        }
    }

    async fn publish_assignment(&mut self, tv: &Uuid, profile: Option<Uuid>) {
        let key = keys::user_tv_profile(&self.site, tv);
        self.publish(&key, &json!(payload::UserTvProfile { profile }))
            .await;
    }

    async fn publish(&mut self, key: &str, payload: &Value) {
        let publisher = match self.publishers.entry(key.to_owned()) {
            Entry::Occupied(declared) => declared.into_mut(),
            Entry::Vacant(slot) => {
                let declared = self
                    .user
                    .declare_publisher(key.to_string())
                    .encoding(Encoding::APPLICATION_JSON)
                    .cache(CacheConfig::default().max_samples(1))
                    .sample_miss_detection(
                        MissDetectionConfig::default().sporadic_heartbeat(MISS_HEARTBEAT),
                    )
                    .publisher_detection()
                    .await;
                match declared {
                    Ok(publisher) => slot.insert(publisher),
                    Err(e) => {
                        warn!(%key, %e, "declare publisher failed, sample dropped");
                        return;
                    }
                }
            }
        };
        match serde_json::to_vec(payload) {
            Ok(bytes) => {
                if let Err(e) = publisher.put(bytes).await {
                    warn!(%key, %e, "publish failed");
                }
            }
            Err(e) => warn!(%key, %e, "payload encode failed"),
        }
    }

    /// Delete through the owning publisher, so live subscribers get the
    /// DELETE on its sequence, then drop it with its cache: late joiners
    /// see nothing.
    async fn delete_key(&mut self, key: &str) {
        match self.publishers.remove(key) {
            Some(publisher) => {
                if let Err(e) = publisher.delete().await {
                    warn!(%key, %e, "delete failed");
                }
            }
            None => {
                if let Err(e) = self.user.delete(key).await {
                    warn!(%key, %e, "session delete failed");
                }
            }
        }
    }
}

/// Whether a session-side eager `/serverinfo` pull is worthwhile before
/// this event dispatches. Policy-driven, not an event allow-list: it runs
/// when a live Sunshine source exists, the event is gate-eligible (not an
/// arming edge — those fire at the arming boundary itself), and some armed
/// TV's resolved action is a real dispatch the gate is currently holding
/// down (non-`none`, `while_streaming` false) that a freshly-cleared source
/// could release. For the stock floor that is exactly the wake-ish events
/// (unlock, lock-wake, idle-resume) and no others, but a profile that gates
/// any other event is served the same — the event carries no inherent
/// direction, only the resolved action does.
fn eager_refresh_applies(
    event: SessionEvent,
    has_sunshine: bool,
    mut armed_actions: impl Iterator<Item = tisvlay_core::EventAction>,
) -> bool {
    if event.is_stream_edge() || !has_sunshine {
        return false;
    }
    armed_actions.any(|a| a.action() != SessionAction::None && !a.while_streaming())
}

/// Pend forever with no drift armed, so the core select stays
/// event-driven between deadlines.
async fn drift_deadline(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Idle timeout for lock-wake detection, in milliseconds.
///
/// Must be short enough that the user goes "idle" in the brief pause
/// between locking the screen (e.g. Super+L) and moving the mouse to wake
/// the panel: `ext-idle-notify-v1` only emits a `Resumed` after an
/// `Idled`, so at 200 ms even a rapid lock-then-move clears the threshold.
const LOCK_WAKE_TIMEOUT_MS: u32 = 200;

/// Notification tag for the always-on lock-wake watch.
const LOCK_WAKE_TAG: u32 = 0;

/// Notification tag for the locked idle watch (registered only when the
/// resolved locked timeout is non-zero).
const LOCKED_IDLE_TAG: u32 = 1;

/// Notification tag for the unlocked (in-session) idle watch (registered
/// only when the resolved unlocked timeout is non-zero).
const UNLOCKED_IDLE_TAG: u32 = 2;

/// Retry period when the wayland watch can't register — the compositor
/// may be restarting; keep trying so idle/lock-wake survive it.
const WATCH_RETRY: Duration = Duration::from_secs(5);

/// Wayland idle adapter: three presence rules on one `ext-idle-notify`
/// connection, routed by tag and gated by lock state.
///
/// - **Lock-wake** (always registered, 200 ms): fires `LockWake` on the
///   first activity of an idle cycle while locked — the lock-screen
///   panel comes back to show the password prompt. While unlocked the
///   same probe is inert, except after a stream end: with
///   `local_return_armed` set, its first `Resumed` fires `LocalReturn`
///   to wake the panel the disconnect blank left dark.
/// - **Locked idle** (the resolved locked timeout): its `Idled` edge
///   while locked fires `IdleTimeout` — a bumped-but-never-unlocked
///   lock screen re-blanks. Its `Resumed` edge is ignored: waking while
///   locked is exclusively the lock-wake rule's job.
/// - **Unlocked idle** (the resolved unlocked timeout): the in-session
///   `Idled`/`Resumed` edges fire `IdleTimeout`/`IdleResume` while
///   unlocked.
///
/// The watch re-registers when the timeouts change and when the desk locks
/// or unlocks, so the rule a lock state brings into force counts from that
/// edge instead of having idled, unheard, under the other state.
/// Registration failures retry (the compositor may be restarting), with
/// a warning for the first since a watch attached. A fresh watch starts
/// out not idle, so a re-registration while the user is away would lose
/// the unlocked rule's `Resumed`; the always-on probe sends that
/// `IdleResume` instead.
/// Runs until the client closes.
pub async fn idle_adapter(
    timeouts: watch::Receiver<(u64, u64)>,
    client: SessionClient,
    is_locked: Arc<AtomicBool>,
    local_return_armed: Arc<AtomicBool>,
) {
    idle_adapter_on(
        start_idle_watch,
        timeouts,
        client,
        is_locked,
        local_return_armed,
    )
    .await;
}

/// [`idle_adapter`] over a given idle transport: `start` attaches a watch
/// for the notifications and returns its guard, or `None` while no
/// transport is available.
pub async fn idle_adapter_on<W, F>(
    mut start: impl FnMut(
        Vec<tisvlay_runtime::wayland::IdleNotification>,
        mpsc::UnboundedSender<(u32, tisvlay_runtime::wayland::IdleTransition)>,
    ) -> F,
    mut timeouts: watch::Receiver<(u64, u64)>,
    client: SessionClient,
    is_locked: Arc<AtomicBool>,
    local_return_armed: Arc<AtomicBool>,
) where
    F: Future<Output = Option<W>>,
{
    let mut owed = OwedResume::default();
    // Whether the missing transport was warned about since a watch last
    // attached. A desktop that has none is retried for as long as the
    // service runs, and says so once.
    let mut warned = false;
    loop {
        let (locked_secs, unlocked_secs) = *timeouts.borrow_and_update();
        let mut notifications = vec![tisvlay_runtime::wayland::IdleNotification {
            tag: LOCK_WAKE_TAG,
            timeout_ms: LOCK_WAKE_TIMEOUT_MS,
        }];
        let mut push_idle = |tag: u32, seconds: u64| {
            if seconds > 0 {
                notifications.push(tisvlay_runtime::wayland::IdleNotification {
                    tag,
                    timeout_ms: u32::try_from(seconds.saturating_mul(1000)).unwrap_or(u32::MAX),
                });
            }
        };
        push_idle(LOCKED_IDLE_TAG, locked_secs);
        push_idle(UNLOCKED_IDLE_TAG, unlocked_secs);
        let (wl_tx, mut transitions) = mpsc::unbounded_channel();
        let Some(_guard) = start(notifications, wl_tx).await else {
            if warned {
                debug!("no idle transport available; retrying");
            } else {
                warn!("no idle transport available; retrying quietly");
                warned = true;
            }
            tokio::select! {
                changed = timeouts.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                () = tokio::time::sleep(WATCH_RETRY) => {}
            }
            continue;
        };
        warned = false;
        let mut lock_wake_sent = false;
        owed.reregistered(is_locked.load(Ordering::SeqCst));
        loop {
            tokio::select! {
                transition = transitions.recv() => {
                    let Some((tag, transition)) = transition else { break };
                    let locked = is_locked.load(Ordering::SeqCst);
                    let return_armed = local_return_armed.load(Ordering::SeqCst);
                    let event =
                        idle_dispatch(tag, transition, locked, return_armed, &mut lock_wake_sent);
                    if let Some(event) = event.or(owed.observe(tag, transition, locked, event)) {
                        client.send(event);
                    }
                },
                changed = timeouts.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    break; // re-register at the new timeouts
                }
            }
        }
    }
}

use tisvlay_runtime::idle_mutter::IdleWatch;

/// Attach an idle watch over the first transport the running desktop
/// provides: the `ext-idle-notify` Wayland protocol (KWin, wlroots), else
/// GNOME's `org.gnome.Mutter.IdleMonitor`. Both feed the same
/// `(tag, transition)` channel, so the dispatch is transport-agnostic.
/// `None` means neither attached — the caller retries.
async fn start_idle_watch(
    notifications: Vec<tisvlay_runtime::wayland::IdleNotification>,
    tx: mpsc::UnboundedSender<(u32, tisvlay_runtime::wayland::IdleTransition)>,
) -> Option<IdleWatch> {
    // Wayland first: it needs no bus and is the native path on the KDE
    // targets. Any failure (protocol absent on Mutter, or no compositor)
    // falls through to the D-Bus IdleMonitor.
    match tisvlay_runtime::wayland::start_idle_watch(notifications.clone(), tx.clone()) {
        Ok(handle) => return Some(IdleWatch::Wayland(handle)),
        Err(e) => debug!(%e, "wayland idle unavailable; trying Mutter IdleMonitor"),
    }
    match tisvlay_runtime::idle_mutter::start_idle_watch(notifications, tx).await {
        Ok(handle) => Some(IdleWatch::Mutter(handle)),
        Err(e) => {
            debug!(%e, "Mutter IdleMonitor unavailable");
            None
        }
    }
}

/// Route one tagged idle transition to its session event, honoring the
/// lock state each rule is scoped to. `lock_wake_sent` is the lock-wake
/// latch, threaded through [`lock_wake_policy`].
fn idle_dispatch(
    tag: u32,
    transition: tisvlay_runtime::wayland::IdleTransition,
    is_locked: bool,
    return_armed: bool,
    lock_wake_sent: &mut bool,
) -> Option<SessionEvent> {
    use tisvlay_runtime::wayland::IdleTransition;
    match (tag, transition) {
        (LOCK_WAKE_TAG, transition) => {
            let (next_sent, fire) = lock_wake_policy(transition, is_locked, *lock_wake_sent);
            *lock_wake_sent = next_sent;
            if fire {
                debug!("user activity while locked, sending lock wake");
                return Some(SessionEvent::LockWake);
            }
            // While unlocked the same 200 ms probe is the post-stream
            // return watch: the first activity after a disconnect (armed
            // by the core) wakes the panel the disconnect left dark.
            if !is_locked && return_armed && transition == IdleTransition::Resumed {
                debug!("local activity after stream end, sending local return");
                return Some(SessionEvent::LocalReturn);
            }
            None
        }
        (LOCKED_IDLE_TAG, IdleTransition::Idled) if is_locked => Some(SessionEvent::IdleTimeout),
        (UNLOCKED_IDLE_TAG, IdleTransition::Idled) if !is_locked => Some(SessionEvent::IdleTimeout),
        (UNLOCKED_IDLE_TAG, IdleTransition::Resumed) if !is_locked => {
            Some(SessionEvent::IdleResume)
        }
        _ => None,
    }
}

/// The unlocked rule's `Resumed`, owed across a watch re-registration.
///
/// The unlocked rule fired `IdleTimeout` and the user hasn't come back:
/// the old watch would have sent `Resumed` on their return, but a fresh one
/// starts out not idle and sends it only after idling a full timeout of
/// its own. So a re-registration in that state owes the `IdleResume`, and
/// the always-on probe, which idles within its 200 ms, pays it on the first
/// activity. A lock settles it: waking a locked desk is lock-wake's job,
/// and an unlock is activity to the core.
#[derive(Debug, Default)]
struct OwedResume {
    /// The unlocked rule fired `IdleTimeout` and nothing has resumed since.
    idled: bool,
    /// A watch registered while `idled`, so its unlocked rule can't resume.
    owed: bool,
}

impl OwedResume {
    fn reregistered(&mut self, is_locked: bool) {
        self.owed = self.idled && !is_locked;
    }

    /// Track one transition and what [`idle_dispatch`] made of it; returns
    /// the owed `IdleResume` when this transition pays it.
    fn observe(
        &mut self,
        tag: u32,
        transition: tisvlay_runtime::wayland::IdleTransition,
        is_locked: bool,
        dispatched: Option<SessionEvent>,
    ) -> Option<SessionEvent> {
        use tisvlay_runtime::wayland::IdleTransition;
        if is_locked {
            *self = Self::default();
            return None;
        }
        match dispatched {
            Some(SessionEvent::IdleTimeout) => {
                // A fresh cycle of the unlocked rule, which will resume
                // on its own.
                self.idled = true;
                self.owed = false;
                None
            }
            Some(_) => {
                *self = Self::default();
                None
            }
            None if self.owed && tag == LOCK_WAKE_TAG && transition == IdleTransition::Resumed => {
                *self = Self::default();
                debug!("activity after a re-registration while idle, sending idle resume");
                Some(SessionEvent::IdleResume)
            }
            None => None,
        }
    }
}

/// Lock-screen wake decision for one idle transition.
///
/// Returns `(next_lock_wake_sent, fire)`. Fires `LockWake` on the first
/// `Resumed` (user activity) of each idle cycle while the screen is
/// locked, at most once per cycle. The next `Idled` clears the latch (a
/// fresh idle cycle begins), so a panel that re-blanks within one lock
/// session wakes again, and a rapid unlock→relock that produced no
/// "unlocked" edge still wakes on the next idle cycle. While unlocked the
/// latch is never set, so no wake fires. Because the latch is per idle
/// cycle (not per lock session), a watch re-registration mid-session
/// can't strand or duplicate a wake.
fn lock_wake_policy(
    transition: tisvlay_runtime::wayland::IdleTransition,
    is_locked: bool,
    lock_wake_sent: bool,
) -> (bool, bool) {
    match transition {
        // A fresh idle cycle clears the latch so the next resume can
        // wake, independent of any "unlocked" edge. Idle itself never
        // fires a wake.
        tisvlay_runtime::wayland::IdleTransition::Idled => (false, false),
        tisvlay_runtime::wayland::IdleTransition::Resumed => {
            let fire = is_locked && !lock_wake_sent;
            // Stay latched (meaningful only while locked) until the next
            // Idled, so a burst of resume events doesn't spam LockWake.
            let next_sent = is_locked && (lock_wake_sent || fire);
            (next_sent, fire)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        LOCK_WAKE_TAG, LOCKED_IDLE_TAG, OwedResume, TV_EVENT_MAX_AGE, UNLOCKED_IDLE_TAG,
        eager_refresh_applies, fresh, grace_end, idle_dispatch, lock_wake_policy,
    };
    use crate::SessionEvent;
    use std::time::{Duration, SystemTime};
    use tisvlay_runtime::wayland::IdleTransition;

    /// A late `tv-power-off` is dropped; a just-sent one, or one stamped
    /// slightly ahead of this clock, acts.
    #[test]
    fn tv_power_off_freshness() {
        let now = SystemTime::now();
        assert!(fresh(now, now));
        assert!(fresh(now - TV_EVENT_MAX_AGE, now));
        assert!(!fresh(
            now - TV_EVENT_MAX_AGE - Duration::from_millis(1),
            now
        ));
        assert!(fresh(now + Duration::from_secs(1), now), "clock skew");
    }

    /// A grace the clock can't reach has no end, so it arms no drift,
    /// where adding it to the clock would panic and take the core loop down.
    #[test]
    fn a_grace_past_the_clocks_range_has_no_end() {
        assert!(grace_end(60).is_some());
        assert!(grace_end(u64::MAX).is_none());
        assert!(grace_end(u64::try_from(i64::MAX).unwrap()).is_none());
    }

    #[test]
    fn eager_refresh_fires_on_a_gated_suppressible_dispatch_not_an_event_list() {
        use tisvlay_core::{EventAction, SessionAction};
        // A non-`none` action the gate holds down (a bare token is gated).
        let gated_wake = EventAction::from(SessionAction::ScreenOn);
        // A floor-exempt action that fires while armed — nothing to release.
        let ungated = EventAction::ungated(SessionAction::ScreenOff);
        // No dispatch to release either way.
        let none = EventAction::from(SessionAction::None);

        // Live Sunshine + an armed TV whose action the gate suppresses → pull.
        assert!(eager_refresh_applies(
            SessionEvent::Unlock,
            true,
            [gated_wake].into_iter()
        ));
        // The same policy on any event — no allow-list. A profile that gates
        // an off-going event as a wake is served identically to unlock; the
        // event carries no inherent direction.
        assert!(eager_refresh_applies(
            SessionEvent::Lock,
            true,
            [gated_wake].into_iter()
        ));
        // No live Sunshine source → nothing to refresh.
        assert!(!eager_refresh_applies(
            SessionEvent::Unlock,
            false,
            [gated_wake].into_iter()
        ));
        // Ungated (fires while armed) or `none` (no dispatch) → nothing held.
        assert!(!eager_refresh_applies(
            SessionEvent::Unlock,
            true,
            [ungated].into_iter()
        ));
        assert!(!eager_refresh_applies(
            SessionEvent::Unlock,
            true,
            [none].into_iter()
        ));
        // No armed TV → nothing to un-gate.
        assert!(!eager_refresh_applies(
            SessionEvent::Unlock,
            true,
            std::iter::empty::<EventAction>()
        ));
        // The arming edges never trigger it, whatever the action.
        for edge in [SessionEvent::StreamStart, SessionEvent::StreamEnd] {
            assert!(!eager_refresh_applies(edge, true, [gated_wake].into_iter()));
        }
    }

    #[test]
    fn idle_rules_gate_to_their_lock_state() {
        let mut latch = false;
        // Locked idle re-blanks only while locked; its resume edge is
        // silent — waking while locked belongs to lock-wake.
        assert_eq!(
            idle_dispatch(
                LOCKED_IDLE_TAG,
                IdleTransition::Idled,
                true,
                false,
                &mut latch
            ),
            Some(SessionEvent::IdleTimeout)
        );
        assert_eq!(
            idle_dispatch(
                LOCKED_IDLE_TAG,
                IdleTransition::Idled,
                false,
                false,
                &mut latch
            ),
            None
        );
        assert_eq!(
            idle_dispatch(
                LOCKED_IDLE_TAG,
                IdleTransition::Resumed,
                true,
                false,
                &mut latch
            ),
            None
        );
        // Unlocked idle fires both edges, but only while unlocked.
        assert_eq!(
            idle_dispatch(
                UNLOCKED_IDLE_TAG,
                IdleTransition::Idled,
                false,
                false,
                &mut latch
            ),
            Some(SessionEvent::IdleTimeout)
        );
        assert_eq!(
            idle_dispatch(
                UNLOCKED_IDLE_TAG,
                IdleTransition::Resumed,
                false,
                false,
                &mut latch
            ),
            Some(SessionEvent::IdleResume)
        );
        assert_eq!(
            idle_dispatch(
                UNLOCKED_IDLE_TAG,
                IdleTransition::Idled,
                true,
                false,
                &mut latch
            ),
            None
        );
        assert_eq!(
            idle_dispatch(
                UNLOCKED_IDLE_TAG,
                IdleTransition::Resumed,
                true,
                false,
                &mut latch
            ),
            None
        );
        assert!(!latch, "idle rules never touch the lock-wake latch");
    }

    /// Feed one transition through the adapter's two steps, as its loop
    /// does.
    fn adapter_step(
        owed: &mut OwedResume,
        latch: &mut bool,
        tag: u32,
        transition: IdleTransition,
        locked: bool,
    ) -> Option<SessionEvent> {
        let event = idle_dispatch(tag, transition, locked, false, latch);
        event.or(owed.observe(tag, transition, locked, event))
    }

    #[test]
    fn a_reregistration_while_idle_still_resumes() {
        let (mut owed, mut latch) = (OwedResume::default(), false);
        owed.reregistered(false);
        assert_eq!(
            adapter_step(
                &mut owed,
                &mut latch,
                UNLOCKED_IDLE_TAG,
                IdleTransition::Idled,
                false
            ),
            Some(SessionEvent::IdleTimeout)
        );
        // The watch re-registers (the daemon restarted). The fresh probe
        // idles within its 200 ms; the fresh unlocked rule never does.
        owed.reregistered(false);
        assert_eq!(
            adapter_step(
                &mut owed,
                &mut latch,
                LOCK_WAKE_TAG,
                IdleTransition::Idled,
                false
            ),
            None
        );
        assert_eq!(
            adapter_step(
                &mut owed,
                &mut latch,
                LOCK_WAKE_TAG,
                IdleTransition::Resumed,
                false
            ),
            Some(SessionEvent::IdleResume),
            "the user's return resumes through the probe"
        );
        assert_eq!(
            adapter_step(
                &mut owed,
                &mut latch,
                LOCK_WAKE_TAG,
                IdleTransition::Resumed,
                false
            ),
            None,
            "once"
        );
    }

    #[test]
    fn an_unbroken_watch_resumes_once() {
        let (mut owed, mut latch) = (OwedResume::default(), false);
        owed.reregistered(false);
        adapter_step(
            &mut owed,
            &mut latch,
            UNLOCKED_IDLE_TAG,
            IdleTransition::Idled,
            false,
        );
        // No re-registration: the probe's resume is inert, and the unlocked
        // rule's own resume is the one IdleResume.
        assert_eq!(
            adapter_step(
                &mut owed,
                &mut latch,
                LOCK_WAKE_TAG,
                IdleTransition::Resumed,
                false
            ),
            None
        );
        assert_eq!(
            adapter_step(
                &mut owed,
                &mut latch,
                UNLOCKED_IDLE_TAG,
                IdleTransition::Resumed,
                false
            ),
            Some(SessionEvent::IdleResume)
        );
    }

    #[test]
    fn a_lock_settles_an_owed_resume() {
        let (mut owed, mut latch) = (OwedResume::default(), false);
        adapter_step(
            &mut owed,
            &mut latch,
            UNLOCKED_IDLE_TAG,
            IdleTransition::Idled,
            false,
        );
        owed.reregistered(false);
        // The desk locks while the user is away; their return wakes the
        // lock screen, and the unlock that follows is activity to the core.
        assert_eq!(
            adapter_step(
                &mut owed,
                &mut latch,
                LOCK_WAKE_TAG,
                IdleTransition::Resumed,
                true
            ),
            Some(SessionEvent::LockWake)
        );
        assert_eq!(
            adapter_step(
                &mut owed,
                &mut latch,
                LOCK_WAKE_TAG,
                IdleTransition::Resumed,
                false
            ),
            None,
            "nothing owed after the lock"
        );
        // A re-registration while locked owes nothing either.
        adapter_step(
            &mut owed,
            &mut latch,
            UNLOCKED_IDLE_TAG,
            IdleTransition::Idled,
            false,
        );
        owed.reregistered(true);
        assert_eq!(
            adapter_step(
                &mut owed,
                &mut latch,
                LOCK_WAKE_TAG,
                IdleTransition::Resumed,
                false
            ),
            None
        );
    }

    #[test]
    fn lock_wake_tag_threads_the_latch() {
        let mut latch = false;
        assert_eq!(
            idle_dispatch(
                LOCK_WAKE_TAG,
                IdleTransition::Resumed,
                true,
                false,
                &mut latch
            ),
            Some(SessionEvent::LockWake)
        );
        assert!(latch, "first locked resume latches");
        assert_eq!(
            idle_dispatch(
                LOCK_WAKE_TAG,
                IdleTransition::Resumed,
                true,
                false,
                &mut latch
            ),
            None,
            "burst of resumes fires once per idle cycle"
        );
        assert_eq!(
            idle_dispatch(
                LOCK_WAKE_TAG,
                IdleTransition::Idled,
                true,
                false,
                &mut latch
            ),
            None
        );
        assert!(!latch, "a fresh idle cycle clears the latch");
    }

    #[test]
    fn local_return_fires_on_unlocked_resume_when_armed() {
        let mut latch = false;
        // Armed + unlocked: the first resume on the always-on probe is the
        // post-stream return pulse, waking the disconnect-blanked panel.
        assert_eq!(
            idle_dispatch(
                LOCK_WAKE_TAG,
                IdleTransition::Resumed,
                false,
                true,
                &mut latch
            ),
            Some(SessionEvent::LocalReturn)
        );
        // Idle itself is not a return.
        assert_eq!(
            idle_dispatch(
                LOCK_WAKE_TAG,
                IdleTransition::Idled,
                false,
                true,
                &mut latch
            ),
            None
        );
        // Unarmed: the unlocked probe stays inert.
        assert_eq!(
            idle_dispatch(
                LOCK_WAKE_TAG,
                IdleTransition::Resumed,
                false,
                false,
                &mut latch
            ),
            None
        );
        // Locked wins even with the return watch armed — a lock-screen
        // wake, not a return — and still latches lock-wake.
        assert_eq!(
            idle_dispatch(
                LOCK_WAKE_TAG,
                IdleTransition::Resumed,
                true,
                true,
                &mut latch
            ),
            Some(SessionEvent::LockWake)
        );
        assert!(latch, "the locked resume latches lock-wake");
    }

    #[test]
    fn fires_once_per_idle_cycle_on_resume() {
        // Idled while locked: no fire, latch cleared (new idle cycle).
        assert_eq!(
            lock_wake_policy(IdleTransition::Idled, true, false),
            (false, false)
        );
        // First Resumed while locked: fire and latch.
        assert_eq!(
            lock_wake_policy(IdleTransition::Resumed, true, false),
            (true, true)
        );
        // Second Resumed while still locked (already latched): no fire.
        assert_eq!(
            lock_wake_policy(IdleTransition::Resumed, true, true),
            (true, false)
        );
    }

    #[test]
    fn idled_clears_latch_so_each_idle_cycle_can_wake() {
        // First resume of a locked idle cycle fires and latches.
        assert_eq!(
            lock_wake_policy(IdleTransition::Resumed, true, false),
            (true, true)
        );
        // A fresh Idled while still locked clears the latch — even across
        // a rapid unlock/relock that produced no "unlocked" edge.
        assert_eq!(
            lock_wake_policy(IdleTransition::Idled, true, true),
            (false, false)
        );
        // So the next resume fires again.
        assert_eq!(
            lock_wake_policy(IdleTransition::Resumed, true, false),
            (true, true)
        );
    }

    #[test]
    fn resets_when_unlocked_and_never_fires() {
        assert_eq!(
            lock_wake_policy(IdleTransition::Resumed, false, true),
            (false, false)
        );
        assert_eq!(
            lock_wake_policy(IdleTransition::Idled, false, true),
            (false, false)
        );
    }

    /// A desktop with no idle transport is retried for as long as the
    /// service runs, and warned about once. A watch that attached and was
    /// lost starts that over: the next failure warns again, once.
    #[tokio::test(start_paused = true)]
    #[tracing_test::traced_test]
    async fn a_missing_idle_transport_warns_once() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

        let (tx, _events) = tokio::sync::mpsc::unbounded_channel();
        let (_timeouts_tx, timeouts) = tokio::sync::watch::channel((0, 0));
        let attempts = Arc::new(AtomicU32::new(0));
        let seen = attempts.clone();
        // The fourth attempt attaches a watch that ends at once (its
        // sender is dropped); every other one finds no transport.
        let start = move |_notifications, _tx| {
            let attempt = seen.fetch_add(1, Ordering::SeqCst) + 1;
            async move { (attempt == 4).then_some(()) }
        };
        let adapter = super::idle_adapter_on(
            start,
            timeouts,
            crate::SessionClient { tx },
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        // The adapter runs until its client closes, so the retries are
        // cut off after eight periods of virtual time.
        let _ = tokio::time::timeout(super::WATCH_RETRY * 8, adapter).await;

        assert!(
            attempts.load(Ordering::SeqCst) >= 8,
            "retries on both sides of the attached watch"
        );
        logs_assert(|lines: &[&str]| {
            let warnings = lines
                .iter()
                .filter(|line| line.contains("WARN") && line.contains("no idle transport"))
                .count();
            match warnings {
                2 => Ok(()),
                n => Err(format!(
                    "{n} warnings, not one before and one after the watch"
                )),
            }
        });
    }
}
