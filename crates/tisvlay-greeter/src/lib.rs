//! tisvlay-greeter — the login screen's idle client.
//!
//! Runs inside the greeter session and watches the greeter compositor's
//! `ext-idle-notify-v1`. Idle/resume edges become `{idle}` puts on
//! `tisvlay/<site>/greeter/idle`; the daemon maps them to each eligible
//! TV's system-profile `on_idle_timeout` / `on_idle_resume`. This is the
//! only component running before login, so it's what protects an OLED
//! panel at an unattended login screen.
//!
//! The timeout to register follows the daemon's cached `greeter/timeout`
//! key (`0` = disabled: no watch until it turns non-zero). The idle key
//! itself is a cached publish, so a daemon restarting under a live greeter
//! can re-hydrate the current idle state.

pub mod service;

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use tisvlay_protocol::keys;
use tisvlay_protocol::payload::{GreeterIdle, GreeterTimeout};
use tisvlay_runtime::idle_mutter::IdleWatch;
use tisvlay_runtime::wayland::{
    IdleNotification, IdleTransition, WatchHandle, WaylandIdleError, start_idle_watch_on_socket,
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use zenoh_ext::{
    AdvancedPublisherBuilderExt, AdvancedSubscriberBuilderExt, CacheConfig, HistoryConfig,
    MissDetectionConfig,
};

/// Decide what (if anything) to publish for a transition, given the last
/// idle state successfully sent. Skips redundant repeats — dispatch is
/// idempotent daemon-side, but the de-dup keeps the wire quiet.
fn next_notify(transition: IdleTransition, last_sent: Option<bool>) -> Option<bool> {
    let idle = matches!(transition, IdleTransition::Idled);
    if last_sent == Some(idle) {
        None
    } else {
        Some(idle)
    }
}

/// Connect the greeter compositor's idle notifications to the daemon.
///
/// On startup it publishes `{idle: false}` to assert the login screen is
/// present (lit), so a screen-off latched by the prior user session
/// doesn't strand it dark — regardless of the idle timer. It then follows
/// the daemon's greeter timeout, which moves with the TVs' inputs: a
/// non-zero value registers the idle watch, a change re-registers it, and
/// `0` drops it. Each edge is forwarded until the watch ends. With the
/// login screen in use that is the greeter session ending, a clean exit.
/// With it idle, the TVs this greeter blanked would have nothing left to
/// light them, so that is a failed one: the unit restarts the greeter, and
/// the new one's startup `{idle: false}` lights them.
pub async fn run(socket: &Path, site: &str) -> Result<()> {
    run_with_watch(socket, site, |timeout, sender| async move {
        connect_idle_watch(timeout, &sender).await
    })
    .await
}

async fn run_with_watch<Attach, Attached, Guard>(
    socket: &Path,
    site: &str,
    mut attach: Attach,
) -> Result<()>
where
    Attach: FnMut(u32, mpsc::UnboundedSender<(u32, IdleTransition)>) -> Attached,
    Attached: Future<Output = Result<Guard>>,
{
    // Pre-flight the daemon socket: a greeter whose group the daemon grants
    // no socket ACL — a daemon run without --greeter-access, or a greeter
    // group outside its known set — can never reach the 0660 socket.
    // Bow out cleanly so `Restart=on-failure` doesn't loop for the whole
    // login screen. A daemon still coming up isn't a denial: it grants its
    // runtime directory before it binds and the socket as it binds, so
    // until then there is no socket to find. That and the other connect
    // errors fall through to zenoh, whose failure keeps the
    // supervised-restart retry.
    if let Err(e) = UnixStream::connect(socket)
        && e.kind() == std::io::ErrorKind::PermissionDenied
    {
        info!(
            socket = %socket.display(),
            "daemon socket not accessible to this greeter session; idle \
             protection disabled (run the daemon with --greeter-access, or \
             --greeter-group <this greeter's group>)"
        );
        return Ok(());
    }

    let session = zenoh::open(
        tisvlay_protocol::bootstrap::client_config(socket).context("greeter session config")?,
    )
    .await
    .map_err(|e| anyhow!("connect to daemon socket {}: {e}", socket.display()))?;

    let publisher = session
        .declare_publisher(keys::greeter_idle(site))
        .encoding(zenoh::bytes::Encoding::APPLICATION_JSON)
        .cache(CacheConfig::default().max_samples(1))
        .sample_miss_detection(
            MissDetectionConfig::default().sporadic_heartbeat(Duration::from_millis(500)),
        )
        .publisher_detection()
        .await
        .map_err(|e| anyhow!("declare greeter idle publisher: {e}"))?;
    let publish = |idle: bool| {
        let publisher = &publisher;
        async move {
            let payload = serde_json::to_vec(&GreeterIdle { idle })
                .expect("a struct of one bool always encodes as JSON");
            if let Err(e) = publisher.put(payload).await {
                warn!(idle, %e, "greeter idle publish failed");
                false
            } else {
                true
            }
        }
    };

    // Assert presence first — a prior session may have latched the panel
    // off; the resume mapping lights the login screen for whoever is at it.
    let mut last_sent: Option<bool> = None;
    if publish(false).await {
        last_sent = Some(false);
    }

    let timeouts = session
        .declare_subscriber(keys::greeter_timeout(site))
        .history(HistoryConfig::default().detect_late_publishers())
        .await
        .map_err(|e| anyhow!("subscribe to the greeter timeout: {e}"))?;
    // The timeout the daemon asks for, and the one the watch was registered
    // with (`0`: no watch). Until the daemon publishes, nothing is watched.
    let (mut wanted, mut applied) = (0_u64, 0_u64);
    // Dropping the guard stops the watch; its channel ends with it.
    let mut watch: Option<(Guard, mpsc::UnboundedReceiver<(u32, IdleTransition)>)> = None;
    loop {
        // A fresh watch starts out not idle and reports `Resumed` only after
        // idling a full timeout of its own, so swapping the watch while the
        // login screen is idle would leave the panel dark when someone comes
        // back. The swap waits for the resume instead.
        if wanted != applied && last_sent != Some(true) {
            watch = None;
            applied = wanted;
            if applied == 0 {
                info!("greeter idle timeout is 0 (disabled); not watching");
            } else {
                let timeout_ms = u32::try_from(applied.saturating_mul(1000)).unwrap_or(u32::MAX);
                info!(timeout_secs = applied, "starting greeter idle watch");
                let (tx, rx) = mpsc::unbounded_channel();
                watch = Some((attach(timeout_ms, tx).await?, rx));
            }
        }
        tokio::select! {
            sample = timeouts.recv_async() => {
                let Ok(sample) = sample else {
                    // The session closed under us: no timeout will arrive
                    // and no put will leave. A lost daemon doesn't end here
                    // (the client link redials by itself), so this session
                    // is gone for good. Whatever was last sent, the way to
                    // assert presence again is a fresh greeter.
                    anyhow::bail!("greeter session closed");
                };
                wanted = timeout_seconds(&sample.payload().to_bytes());
            }
            transition = next_transition(&mut watch) => {
                let Some((_tag, transition)) = transition else {
                    // Idle was this greeter's last word, and its watch is
                    // gone: nobody is left to say the resume. The watch can
                    // end by itself (the transport gives up on a failed
                    // call, the compositor's socket errors), and a fresh one
                    // starts out not idle, so the way back to a lit panel
                    // is a fresh greeter. At a login from an idle screen
                    // systemd is stopping this unit anyway.
                    if last_sent == Some(true) {
                        anyhow::bail!("greeter idle watch ended while the login screen was idle");
                    }
                    // The compositor socket closed — normally the greeter
                    // session ending at login, where systemd is already
                    // stopping this unit.
                    warn!("greeter idle watch ended (compositor disconnected); exiting");
                    return Ok(());
                };
                let Some(idle) = next_notify(transition, last_sent) else {
                    continue;
                };
                if publish(idle).await {
                    last_sent = Some(idle);
                }
            }
        }
    }
}

/// The next transition from the attached watch; never, without one.
async fn next_transition<Guard>(
    watch: &mut Option<(Guard, mpsc::UnboundedReceiver<(u32, IdleTransition)>)>,
) -> Option<(u32, IdleTransition)> {
    match watch {
        Some((_, rx)) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// The seconds in a `greeter/timeout` payload; anything unreadable is `0`
/// (disabled).
fn timeout_seconds(payload: &[u8]) -> u64 {
    serde_json::from_slice::<GreeterTimeout>(payload).map_or(0, |timeout| timeout.seconds)
}

/// Attach the greeter idle watch. Tries the compositor's wayland socket
/// first (discovered under `XDG_RUNTIME_DIR` — greeter units carry no
/// `WAYLAND_DISPLAY`), retrying while the socket appears; if the socket is
/// up but `ext-idle-notify` is unadvertised (Mutter), falls back to
/// `Mutter.IdleMonitor` on the greeter's session bus.
async fn connect_idle_watch(
    timeout_ms: u32,
    tx: &mpsc::UnboundedSender<(u32, IdleTransition)>,
) -> Result<IdleWatch> {
    connect_idle_watch_with(
        || try_wayland(timeout_ms, tx.clone()).map(IdleWatch::Wayland),
        || async {
            tisvlay_runtime::idle_mutter::start_idle_watch(
                vec![IdleNotification { tag: 0, timeout_ms }],
                tx.clone(),
            )
            .await
            .map(IdleWatch::Mutter)
            .map_err(Into::into)
        },
    )
    .await
}

async fn connect_idle_watch_with<Guard, Wayland, Mutter, Attached>(
    mut wayland: Wayland,
    mutter: Mutter,
) -> Result<Guard>
where
    Wayland: FnMut() -> Result<Guard, TryError>,
    Mutter: FnOnce() -> Attached,
    Attached: Future<Output = Result<Guard>>,
{
    const MAX_ATTEMPTS: u32 = 15;
    // Why the wayland path was abandoned, carried into the final error so a
    // both-transports-failed report names the real wayland reason (a slow
    // wlroots socket) instead of looking like a pure Mutter failure.
    let mut wayland_err = anyhow!("wayland idle watch not attempted");
    for attempt in 1..=MAX_ATTEMPTS {
        match wayland() {
            Ok(handle) => return Ok(handle),
            // Connected, but this compositor doesn't advertise the
            // protocol (Mutter) — no amount of retrying helps; go D-Bus.
            Err(TryError::Unsupported(e)) => {
                debug!(error = %e, "greeter compositor lacks ext-idle-notify; trying Mutter");
                wayland_err = e;
                break;
            }
            // Socket not there yet — the compositor is still coming up.
            Err(TryError::NotReady(e)) => {
                debug!(attempt, error = %e, "greeter compositor not ready; retrying");
                wayland_err = e;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }

    // GNOME greeter (or a wayland path that never came up): the D-Bus
    // Mutter idle monitor on the greeter session's bus.
    match mutter().await {
        Ok(handle) => Ok(handle),
        Err(e) => {
            warn!(
                xdg_runtime_dir = ?std::env::var("XDG_RUNTIME_DIR").ok(),
                wayland_display = ?std::env::var("WAYLAND_DISPLAY").ok(),
                sockets = ?wayland_sockets(),
                "could not attach a greeter idle watch (wayland or Mutter)"
            );
            Err(anyhow!("Mutter idle monitor: {e}")
                .context(format!("wayland idle unavailable: {wayland_err:#}"))
                .context("attach greeter idle watch"))
        }
    }
}

/// Why a wayland attach attempt failed: `NotReady` is retry-worthy (the
/// compositor socket has not appeared yet); `Unsupported` means it is up
/// but lacks `ext-idle-notify`, so the caller should switch to Mutter.
enum TryError {
    NotReady(anyhow::Error),
    Unsupported(anyhow::Error),
}

fn try_wayland(
    timeout_ms: u32,
    tx: mpsc::UnboundedSender<(u32, IdleTransition)>,
) -> Result<WatchHandle, TryError> {
    try_wayland_at(greeter_socket_path(), timeout_ms, tx)
}

fn try_wayland_at(
    path: Option<PathBuf>,
    timeout_ms: u32,
    tx: mpsc::UnboundedSender<(u32, IdleTransition)>,
) -> Result<WatchHandle, TryError> {
    let path =
        path.ok_or_else(|| TryError::NotReady(anyhow!("no wayland socket under XDG_RUNTIME_DIR")))?;
    let stream = UnixStream::connect(&path)
        .with_context(|| format!("connect wayland socket {}", path.display()))
        .map_err(TryError::NotReady)?;
    start_idle_watch_on_socket(stream, vec![IdleNotification { tag: 0, timeout_ms }], tx).map_err(
        |e| match e {
            WaylandIdleError::ProtocolNotSupported(_) => TryError::Unsupported(anyhow!("{e}")),
            other => TryError::NotReady(anyhow!("{other}")),
        },
    )
}

/// Resolve the compositor socket path: `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY`
/// when set, else the first `wayland-<n>` socket in `$XDG_RUNTIME_DIR`.
fn greeter_socket_path() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    let display = std::env::var_os("WAYLAND_DISPLAY").map(PathBuf::from);
    socket_path_in(&dir, display.as_deref())
}

fn socket_path_in(dir: &Path, display: Option<&Path>) -> Option<PathBuf> {
    if let Some(display) = display {
        return Some(if display.is_absolute() {
            display.to_path_buf()
        } else {
            dir.join(display)
        });
    }
    wayland_sockets_in(dir)
        .into_iter()
        .next()
        .map(|name| dir.join(name))
}

/// Sorted `wayland-<n>` socket names in `$XDG_RUNTIME_DIR` (`.lock`
/// companions excluded). Also used for failure diagnostics.
fn wayland_sockets() -> Vec<String> {
    let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return Vec::new();
    };
    wayland_sockets_in(Path::new(&dir))
}

fn wayland_sockets_in(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| {
            name.strip_prefix("wayland-")
                .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        })
        .collect();
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test(start_paused = true)]
    async fn retries_not_ready_but_unsupported_goes_straight_to_fallback() {
        let attempts = std::cell::Cell::new(0);
        let result = connect_idle_watch_with(
            || {
                attempts.set(attempts.get() + 1);
                if attempts.get() < 3 {
                    Err(TryError::NotReady(anyhow!("not ready")))
                } else {
                    Ok(7u32)
                }
            },
            || async { Err(anyhow!("fallback must not run")) },
        )
        .await
        .unwrap();
        assert_eq!(result, 7);
        assert_eq!(attempts.get(), 3);
        attempts.set(0);
        let result = connect_idle_watch_with(
            || {
                attempts.set(attempts.get() + 1);
                Err(TryError::Unsupported(anyhow!("no idle protocol")))
            },
            || async { Ok(9u32) },
        )
        .await
        .unwrap();
        assert_eq!(result, 9);
        assert_eq!(attempts.get(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn exhausted_retry_reports_both_transport_failures() {
        let attempts = std::cell::Cell::new(0);
        let error = connect_idle_watch_with(
            || {
                attempts.set(attempts.get() + 1);
                Err(TryError::NotReady(anyhow!("socket absent")))
            },
            || async { Err::<(), _>(anyhow!("monitor absent")) },
        )
        .await
        .unwrap_err();
        assert_eq!(attempts.get(), 15);
        let report = format!("{error:#}");
        assert!(report.contains("socket absent"));
        assert!(report.contains("monitor absent"));
        assert!(report.contains("attach greeter idle watch"));
    }

    #[test]
    fn discovers_sorted_sockets_and_resolves_explicit_display_paths() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(socket_path_in(directory.path(), None), None);
        for name in [
            "wayland-2",
            "wayland-0",
            "wayland-0.lock",
            "wayland-x",
            "wayland-",
        ] {
            std::fs::write(directory.path().join(name), "").unwrap();
        }
        assert_eq!(
            wayland_sockets_in(directory.path()),
            ["wayland-0", "wayland-2"]
        );
        assert_eq!(
            socket_path_in(directory.path(), None),
            Some(directory.path().join("wayland-0"))
        );
        assert_eq!(
            socket_path_in(directory.path(), Some(Path::new("chosen"))),
            Some(directory.path().join("chosen"))
        );
        assert_eq!(
            socket_path_in(directory.path(), Some(Path::new("/absolute/socket"))),
            Some("/absolute/socket".into())
        );
        assert!(wayland_sockets_in(&directory.path().join("missing")).is_empty());
        let (sender, _receiver) = mpsc::unbounded_channel();
        assert!(matches!(
            try_wayland_at(None, 1, sender.clone()),
            Err(TryError::NotReady(_))
        ));
        assert!(matches!(
            try_wayland_at(Some(directory.path().join("missing")), 1, sender),
            Err(TryError::NotReady(_))
        ));
    }

    struct Wire {
        _directory: tempfile::TempDir,
        socket: PathBuf,
        router: zenoh::Session,
    }

    impl Wire {
        async fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("greeter.sock");
            let router = zenoh::open(tisvlay_protocol::bootstrap::router_config(&socket).unwrap())
                .await
                .unwrap();
            Self {
                _directory: directory,
                socket,
                router,
            }
        }

        /// The daemon's cached `greeter/timeout` publisher.
        async fn timeout(&self) -> zenoh_ext::AdvancedPublisher<'static> {
            self.router
                .declare_publisher(keys::greeter_timeout("test"))
                .cache(CacheConfig::default().max_samples(1))
                .await
                .unwrap()
        }

        /// Run the greeter against this hub.
        fn spawn(&self) -> (tokio::task::JoinHandle<Result<()>>, Attachments) {
            spawn_greeter(&self.socket)
        }
    }

    /// Run the greeter with a fake idle transport; each attach reports its
    /// timeout and the sender a compositor would feed.
    fn spawn_greeter(socket: &Path) -> (tokio::task::JoinHandle<Result<()>>, Attachments) {
        let (attached, attachments) = mpsc::unbounded_channel();
        let socket = socket.to_path_buf();
        let task = tokio::spawn(async move {
            run_with_watch(&socket, "test", move |timeout, sender| {
                attached.send((timeout, sender)).unwrap();
                async { Ok(()) }
            })
            .await
        });
        (task, attachments)
    }

    type Attachments = mpsc::UnboundedReceiver<(u32, mpsc::UnboundedSender<(u32, IdleTransition)>)>;

    async fn next_attach(
        attachments: &mut Attachments,
    ) -> (u32, mpsc::UnboundedSender<(u32, IdleTransition)>) {
        tokio::time::timeout(Duration::from_secs(10), attachments.recv())
            .await
            .unwrap()
            .unwrap()
    }

    async fn next_idle(
        subscriber: &zenoh::pubsub::Subscriber<
            zenoh::handlers::FifoChannelHandler<zenoh::sample::Sample>,
        >,
    ) -> serde_json::Value {
        let sample = tokio::time::timeout(Duration::from_secs(5), subscriber.recv_async())
            .await
            .unwrap()
            .unwrap();
        serde_json::from_slice(&sample.payload().to_bytes()).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn publishes_presence_edges_and_cached_idle_without_a_desktop() {
        let wire = Wire::new().await;
        let timeout = wire.timeout().await;
        timeout.put(r#"{"seconds":2}"#).await.unwrap();
        let subscriber = wire
            .router
            .declare_subscriber(keys::greeter_idle("test"))
            .await
            .unwrap();
        let (task, mut attachments) = wire.spawn();
        let (timeout_ms, sender) = next_attach(&mut attachments).await;
        assert_eq!(timeout_ms, 2000);
        let sample = tokio::time::timeout(Duration::from_secs(5), subscriber.recv_async())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&sample.payload().to_bytes()).unwrap(),
            json!({"idle": false})
        );
        sender.send((0, IdleTransition::Resumed)).unwrap();
        sender.send((0, IdleTransition::Idled)).unwrap();
        sender.send((0, IdleTransition::Idled)).unwrap();
        let sample = tokio::time::timeout(Duration::from_secs(5), subscriber.recv_async())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&sample.payload().to_bytes()).unwrap(),
            json!({"idle": true})
        );
        let late = wire
            .router
            .declare_subscriber(keys::greeter_idle("test"))
            .history(HistoryConfig::default().detect_late_publishers())
            .await
            .unwrap();
        let sample = tokio::time::timeout(Duration::from_secs(5), late.recv_async())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&sample.payload().to_bytes()).unwrap(),
            json!({"idle": true})
        );
        sender.send((0, IdleTransition::Resumed)).unwrap();
        sender.send((0, IdleTransition::Resumed)).unwrap();
        let sample = tokio::time::timeout(Duration::from_secs(5), subscriber.recv_async())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&sample.payload().to_bytes()).unwrap(),
            json!({"idle": false})
        );
        drop(sender);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), subscriber.recv_async())
                .await
                .is_err()
        );
    }

    /// A watch that ends after reporting idle leaves the TVs dark with no
    /// one to report the resume: the greeter fails, for its unit to restart
    /// it, instead of exiting cleanly as it does from a screen in use.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_watch_that_ends_while_idle_is_a_failed_exit() {
        let wire = Wire::new().await;
        let timeout = wire.timeout().await;
        timeout.put(r#"{"seconds":2}"#).await.unwrap();
        let subscriber = wire
            .router
            .declare_subscriber(keys::greeter_idle("test"))
            .await
            .unwrap();
        let (task, mut attachments) = wire.spawn();
        let (_, sender) = next_attach(&mut attachments).await;
        assert_eq!(next_idle(&subscriber).await, json!({"idle": false}));
        sender.send((0, IdleTransition::Idled)).unwrap();
        assert_eq!(next_idle(&subscriber).await, json!({"idle": true}));
        drop(sender);
        let error = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("while the login screen was idle")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_disabled_timeout_waits_for_one() {
        let wire = Wire::new().await;
        let timeout = wire.timeout().await;
        timeout.put(r#"{"seconds":0}"#).await.unwrap();
        let subscriber = wire
            .router
            .declare_subscriber(keys::greeter_idle("test"))
            .await
            .unwrap();
        let (task, mut attachments) = wire.spawn();
        // Presence is asserted whatever the timeout.
        assert_eq!(next_idle(&subscriber).await, json!({"idle": false}));
        // The TV switches to the PC's input: the timeout turns non-zero, and
        // the greeter, still running, starts watching.
        timeout.put(r#"{"seconds":5}"#).await.unwrap();
        let (timeout_ms, _sender) = next_attach(&mut attachments).await;
        assert_eq!(timeout_ms, 5000);
        assert!(!task.is_finished());
        task.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_timeout_change_waits_for_an_idle_screen_to_resume() {
        let wire = Wire::new().await;
        let timeout = wire.timeout().await;
        timeout.put(r#"{"seconds":2}"#).await.unwrap();
        let subscriber = wire
            .router
            .declare_subscriber(keys::greeter_idle("test"))
            .await
            .unwrap();
        let (task, mut attachments) = wire.spawn();
        let (_, first) = next_attach(&mut attachments).await;
        assert_eq!(next_idle(&subscriber).await, json!({"idle": false}));
        first.send((0, IdleTransition::Idled)).unwrap();
        assert_eq!(next_idle(&subscriber).await, json!({"idle": true}));
        // A change while idle keeps the watch that can still resume.
        timeout.put(r#"{"seconds":7}"#).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(500), attachments.recv())
                .await
                .is_err(),
            "no re-registration while the screen is idle"
        );
        first.send((0, IdleTransition::Resumed)).unwrap();
        assert_eq!(next_idle(&subscriber).await, json!({"idle": false}));
        let (timeout_ms, _second) = next_attach(&mut attachments).await;
        assert_eq!(timeout_ms, 7000, "re-registered once the screen resumed");
        task.abort();
    }

    /// The TV the daemon rig pairs.
    const HALL: &str = "mock://greeter-hall";

    /// A real daemon serving the mock backend on a temp socket, with a
    /// store, so a second daemon on the same socket knows the first one's
    /// TV and greeter timeout.
    struct DaemonRig {
        _directory: tempfile::TempDir,
        socket: PathBuf,
        store: PathBuf,
    }

    type TvStates =
        zenoh_ext::AdvancedSubscriber<zenoh::handlers::FifoChannelHandler<zenoh::sample::Sample>>;

    impl DaemonRig {
        fn new() -> Self {
            let directory = tisvlay_test::socket_tempdir();
            Self {
                socket: directory.path().join("d.sock"),
                store: directory.path().join("daemon.toml"),
                _directory: directory,
            }
        }

        /// Start a daemon. With `power`, the TV reports that state from
        /// its first connection, as one a previous daemon left that way.
        async fn boot(
            &self,
            power: Option<tisvlay_core::PowerState>,
        ) -> (tisvlay_daemon::Stack, tisvlay_mock::MockHandle) {
            let (connector, discovery, handle) = tisvlay_mock::new_test_parts();
            if let Some(power) = power {
                handle.set_initial_power_state_override(HALL, power);
            }
            let stack = tisvlay_daemon::serve(
                &self.socket,
                "test",
                vec![
                    tisvlay_daemon::VendorReg::new("mock", "Mock", std::sync::Arc::new(connector))
                        .with_discovery(std::sync::Arc::new(discovery)),
                ],
                Some(&self.store),
            )
            .await
            .unwrap();
            (stack, handle)
        }

        /// Pair the TV and give the default system profile a greeter
        /// timeout, then wait for both to reach the store.
        async fn pair(&self) -> uuid::Uuid {
            use tisvlay_protocol::endpoint::{manager, profile};
            let client = self.client().await;
            let caller = tisvlay_protocol::caller::Caller::new(client, "test");
            let tv = caller
                .call::<manager::AddTv>(
                    &(),
                    &serde_json::from_value(json!({
                        "name": "Hall",
                        "vendor": "mock",
                        "managed": true,
                        "config": { "address": HALL },
                    }))
                    .unwrap(),
                )
                .await
                .unwrap()
                .id;
            caller
                .call::<profile::Update>(
                    &(),
                    &serde_json::from_value(json!({
                        "id": tisvlay_core::DEFAULT_SYSTEM_PROFILE_UUID,
                        "body": { "name": "default", "idle_timeout_seconds": 300 },
                    }))
                    .unwrap(),
                )
                .await
                .unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while !std::fs::read_to_string(&self.store).is_ok_and(|stored| {
                stored.contains(&tv.to_string()) && stored.contains("idle_timeout_seconds = 300")
            }) {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the store never held the TV and the timeout"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            tv
        }

        async fn client(&self) -> zenoh::Session {
            zenoh::open(tisvlay_protocol::bootstrap::client_config(&self.socket).unwrap())
                .await
                .unwrap()
        }

        /// The TVs' state keys, history first, with the session they
        /// live on.
        async fn states(&self) -> (zenoh::Session, TvStates) {
            let client = self.client().await;
            let states = client
                .declare_subscriber(keys::tv_all("test"))
                .history(HistoryConfig::default().detect_late_publishers())
                .await
                .unwrap();
            (client, states)
        }
    }

    /// Stop a daemon the way its process ending does to its clients: the
    /// liveliness token goes and the socket closes.
    async fn stop(stack: tisvlay_daemon::Stack) {
        stack.daemon.close().await.unwrap();
    }

    /// Wait for the TV to report `power`.
    async fn wait_power(states: &TvStates, tv: uuid::Uuid, power: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let sample = tokio::time::timeout_at(deadline, states.recv_async())
                .await
                .unwrap_or_else(|_| panic!("the TV never reported {power}"))
                .unwrap();
            let value: serde_json::Value =
                serde_json::from_slice(&sample.payload().to_bytes()).unwrap_or_default();
            if keys::parse_tv_path("test", sample.key_expr().as_str())
                .is_some_and(|(id, path)| id == tv && path == "state/power")
                && value["state"] == power
            {
                return;
            }
        }
    }

    /// An idle login screen on a daemon that has blanked the TV for it: the
    /// TV, the daemon, the greeter's task and the watch that feeds it.
    async fn idle_login_screen(
        rig: &DaemonRig,
    ) -> (
        uuid::Uuid,
        tisvlay_daemon::Stack,
        tokio::task::JoinHandle<Result<()>>,
        Attachments,
        mpsc::UnboundedSender<(u32, IdleTransition)>,
    ) {
        let (daemon, _) = rig.boot(None).await;
        let tv = rig.pair().await;
        let (_viewer, states) = rig.states().await;
        let (task, mut attachments) = spawn_greeter(&rig.socket);
        let (timeout_ms, watch) = next_attach(&mut attachments).await;
        assert_eq!(timeout_ms, 300_000);
        wait_power(&states, tv, "active").await;
        watch.send((0, IdleTransition::Idled)).unwrap();
        wait_power(&states, tv, "screenoff").await;
        (tv, daemon, task, attachments, watch)
    }

    /// A daemon restarting under an idle login screen. The greeter keeps
    /// running on the same session and the same watch: its link returns by
    /// itself, the new daemon reads `idle: true` from the publisher's cache
    /// and sends the TV, still dark from before, its screen-off again, and
    /// the resume that follows lights it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_daemon_restart_under_an_idle_greeter_blanks_again_and_the_resume_lights() {
        let rig = DaemonRig::new();
        let (tv, first, task, mut attachments, watch) = idle_login_screen(&rig).await;
        stop(first).await;

        let (second, mock) = rig.boot(Some(tisvlay_core::PowerState::ScreenOff)).await;
        let (_viewer, states) = rig.states().await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while mock.screen_off_call_count(HALL) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the restarted daemon never acted on the greeter's cached idle"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(mock.screen_on_call_count(HALL), 0);

        watch.send((0, IdleTransition::Resumed)).unwrap();
        wait_power(&states, tv, "active").await;
        assert_eq!(mock.screen_off_call_count(HALL), 1);
        assert!(!task.is_finished(), "the greeter outlives the restart");
        assert!(
            attachments.try_recv().is_err(),
            "the watch that can report the resume is kept"
        );
        task.abort();
        stop(second).await;
    }

    /// A daemon that goes away under an idle login screen leaves the
    /// greeter running: neither of its loop's arms fires. A resume said to
    /// no daemon is kept in the publisher's cache, and the daemon that
    /// starts later, finding the TV dark, reads it there and lights the TV
    /// without ever being told the screen was idle.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_resume_said_while_the_daemon_is_away_lights_the_tv_when_one_returns() {
        let rig = DaemonRig::new();
        let (tv, first, mut task, _attachments, watch) = idle_login_screen(&rig).await;
        stop(first).await;
        assert!(
            tokio::time::timeout(Duration::from_secs(1), &mut task)
                .await
                .is_err(),
            "the greeter keeps running with no daemon"
        );
        watch.send((0, IdleTransition::Resumed)).unwrap();

        let (second, mock) = rig.boot(Some(tisvlay_core::PowerState::ScreenOff)).await;
        let (_viewer, states) = rig.states().await;
        wait_power(&states, tv, "active").await;
        assert_eq!(mock.screen_off_call_count(HALL), 0);
        assert!(!task.is_finished());
        task.abort();
        stop(second).await;
    }

    #[test]
    fn first_transition_always_sends() {
        assert_eq!(next_notify(IdleTransition::Idled, None), Some(true));
        assert_eq!(next_notify(IdleTransition::Resumed, None), Some(false));
    }

    #[test]
    fn an_unreadable_timeout_is_disabled() {
        for body in [
            "not-json",
            r#"{"seconds":"invalid"}"#,
            r#"{"seconds":-1}"#,
            "{}",
        ] {
            assert_eq!(timeout_seconds(body.as_bytes()), 0, "{body}");
        }
        assert_eq!(timeout_seconds(br#"{"seconds":30}"#), 30);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn large_timeout_is_clamped_and_attach_failure_is_returned() {
        let wire = Wire::new().await;
        let publisher = wire.timeout().await;
        publisher
            .put(serde_json::to_vec(&json!({"seconds":u64::MAX})).unwrap())
            .await
            .unwrap();
        let error = run_with_watch(&wire.socket, "test", |timeout, _sender| async move {
            assert_eq!(timeout, u32::MAX);
            Err::<(), _>(anyhow!("attach failed"))
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("attach failed"));
    }

    #[test]
    fn repeated_same_state_is_skipped() {
        assert_eq!(next_notify(IdleTransition::Idled, Some(true)), None);
        assert_eq!(next_notify(IdleTransition::Resumed, Some(false)), None);
    }

    #[test]
    fn opposite_state_sends() {
        assert_eq!(
            next_notify(IdleTransition::Resumed, Some(true)),
            Some(false)
        );
        assert_eq!(next_notify(IdleTransition::Idled, Some(false)), Some(true));
    }
}
