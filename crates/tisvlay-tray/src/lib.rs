//! tisvlay-tray: the ksni system tray. The menu renders
//! from the SDK clients' mirrors of the daemon (plus the session
//! service's user keys when its socket exists); every click is an rpc.

mod badge;
mod news;
pub mod notify;
pub mod service;
pub mod state;
pub mod tray;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use ksni::TrayMethods;
use tisvlay::NotificationCategory;
use tisvlay_protocol::payload::{self, PairingPhase, StatePayload as _};
use tisvlay_protocol::{bootstrap, keys};
use tisvlay_runtime::client::{Coalescer, ReconcilerMap};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use uuid::Uuid;
use zenoh::Session;

use badge::{Badge, Icons, Notice};
use tray::{ScrollTarget, TrayCommand, TvTray};

#[derive(Clone)]
enum TrayHandle {
    Desktop(ksni::Handle<TvTray>),
    #[cfg(test)]
    Headless(Arc<tokio::sync::Mutex<TvTray>>),
}

impl TrayHandle {
    /// The tray's icons as made, for a task that sends notifications.
    async fn icons(&self) -> Icons {
        self.update(|tray| tray.icons().clone())
            .await
            .unwrap_or_default()
    }

    async fn update<R>(&self, update: impl FnOnce(&mut TvTray) -> R) -> Option<R> {
        match self {
            Self::Desktop(handle) => handle.update(update).await,
            #[cfg(test)]
            Self::Headless(tray) => Some(update(&mut *tray.lock().await)),
        }
    }
}

/// Optimistic per-TV intent for the scroll targets — the reconciler
/// pattern: scroll math bases on what the user last asked
/// for rather than the daemon cache bouncing during a TV-side ramp, and
/// the observed echo releases the gate.
#[derive(Clone)]
struct Reconcilers {
    volume: Arc<ReconcilerMap<Uuid, u8>>,
    backlight: Arc<ReconcilerMap<Uuid, u8>>,
}

impl Reconcilers {
    fn new() -> Self {
        Self {
            volume: Arc::new(ReconcilerMap::new()),
            backlight: Arc::new(ReconcilerMap::new()),
        }
    }
}

impl std::fmt::Debug for Reconcilers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reconcilers").finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct TrayOptions {
    pub system_socket: PathBuf,
    /// The session service's socket. Unreachable = no user profiles in
    /// the menu until it answers.
    pub user_socket: PathBuf,
    pub site: String,
    /// The tray's own file — notification settings (tray.toml).
    pub config: PathBuf,
}

/// Wire the tray: zenoh sessions, ksni item, the SDK clients, command
/// processor. Runs until ctrl-c.
pub async fn run(options: TrayOptions) -> Result<()> {
    let system = zenoh::open(
        bootstrap::client_config_resilient(&options.system_socket)
            .context("system session config")?,
    )
    .await
    .map_err(|e| {
        anyhow!(
            "connect to system socket {}: {e}",
            options.system_socket.display()
        )
    })?;
    // Background-retry link: the session service may start (or restart)
    // any time; user keys hydrate whenever it appears.
    let user = match bootstrap::client_config_resilient(&options.user_socket) {
        Ok(config) => match zenoh::open(config).await {
            Ok(session) => Some(session),
            Err(e) => {
                warn!(%e, "user socket session failed; user profiles hidden");
                None
            }
        },
        Err(e) => {
            warn!(%e, "user socket config failed");
            None
        }
    };

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let open_gui_pending = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Notifications: category-gated toasts behind one emit worker; the
    // switches persist to tray.toml and are served on the user socket.
    let settings = notify::load_settings(&options.config).unwrap_or_else(|e| {
        warn!(
            error = %format_args!("{e:#}"),
            file = %options.config.display(),
            "the tray's settings file was refused; starting from the defaults"
        );
        notify::NotificationSettings::default()
    });
    let notifier = notify::Notifier::new(settings);
    // The settings service SERVES (queryable + token + cached pub), and
    // leaf peers are consume-only in this topology — so it runs on a
    // supervised client-mode link to the user hub: fail-fast opens in a
    // retry loop, re-serving after every hub restart. It's independent of
    // the tray icon, so it starts first: the GUI reaches the tray over the
    // user socket even where the desktop has no StatusNotifier host.
    tokio::spawn({
        let user_socket = options.user_socket.clone();
        let site = options.site.clone();
        let config = options.config.clone();
        let notifier = notifier.clone();
        async move {
            loop {
                match bootstrap::client_config(&user_socket) {
                    Ok(link_config) => match zenoh::open(link_config).await {
                        Ok(link) => {
                            if let Err(e) = notify::serve_settings(
                                link,
                                site.clone(),
                                config.clone(),
                                notifier.clone(),
                            )
                            .await
                            {
                                warn!(%e, "tray settings service exited");
                            }
                        }
                        Err(e) => debug!(%e, "user hub not up yet; settings service waiting"),
                    },
                    Err(e) => {
                        warn!(%e, "user socket config failed; settings service disabled");
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    });

    // Tray icon. `assume_sni_available(true)` keeps a missing StatusNotifier
    // host — vanilla GNOME with no AppIndicator extension — from failing the
    // spawn: the handle stays live so the menu and notifications keep
    // working, and the icon registers if a host appears later (extension
    // enabled, or a desktop like KDE that ships one). Only a genuine D-Bus
    // failure errors here; we log and stay up on the settings service above
    // rather than let `Restart=on-failure` crash-loop the process.
    let mut tray = TvTray::new(cmd_tx, Arc::clone(&open_gui_pending));
    // Beside the user socket, in the user's own runtime directory: a
    // desktop reads the icons from there by the path the tray names.
    if let Some(beside) = options.user_socket.parent() {
        tray.compose_icons(&beside.join("tray-icons"));
    }
    let handle = match tray.assume_sni_available(true).spawn().await {
        Ok(handle) => TrayHandle::Desktop(handle),
        Err(e) => {
            warn!(%e, "tray icon unavailable; running headless (settings service only)");
            tokio::signal::ctrl_c().await.context("wait for shutdown")?;
            return Ok(());
        }
    };
    spawn_pairing_toasts(&system, &options.site, handle.clone(), notifier.clone()).await?;
    spawn_power_cycle_toasts(&system, &options.site, handle.clone(), notifier.clone()).await?;

    let reconcilers = Reconcilers::new();
    // The SDK's clients over the tray's own links, one per socket: they
    // follow the daemon's and the session service's lifetimes.
    let daemon = tisvlay::DaemonClient::with_session(system.clone(), &options.site)
        .await
        .map_err(|e| anyhow!("mirror the daemon: {e}"))?;
    // So the first view that counts can be one that finds no daemon.
    daemon.look_up(&options.system_socket);
    let session = match &user {
        Some(user) => {
            match tisvlay::SessionClient::with_session(user.clone(), &options.site).await {
                Ok(session) => Some(session),
                Err(e) => {
                    warn!(%e, "couldn't mirror the session service; user profiles hidden");
                    None
                }
            }
        }
        None => None,
    };
    tokio::spawn(follow_services(
        daemon.clone(),
        session.clone(),
        handle.clone(),
        reconcilers.clone(),
        notifier.clone(),
        tisvlay::StateWatcherConfig::default(),
    ));
    // Menu clicks and scroll writes go through the same clients: their
    // rpcs wait out route propagation instead of dropping the action, and
    // refuse a daemon of another release. One coalescer per scroll target:
    // rapid ticks fold into one rpc per TV, based on reconciled intent,
    // with at most one write in flight.
    let volume_scroll = scroll_coalescer(
        daemon.clone(),
        handle.clone(),
        reconcilers.clone(),
        ScrollTarget::Volume,
    );
    let backlight_scroll = scroll_coalescer(
        daemon.clone(),
        handle.clone(),
        reconcilers.clone(),
        ScrollTarget::Backlight,
    );
    tokio::spawn(process_commands(
        daemon,
        session,
        cmd_rx,
        handle.clone(),
        volume_scroll,
        backlight_scroll,
        move || open_gui(Arc::clone(&open_gui_pending)),
    ));

    tokio::signal::ctrl_c().await.context("wait for shutdown")?;
    info!("shutting down");
    Ok(())
}

/// Render the menu from the SDK clients' mirrors, rebuilt on each of their
/// events: the clients follow the daemon's and the session service's
/// lifetimes (subscribing per token lifetime, clearing on loss), so the
/// menu does too. Each rebuild feeds the TVs' levels to the scroll
/// reconcilers, and toasts connection changes, a TV's automation coming
/// to want a look, and the daemon going offline or coming back.
/// `watching` is how the events are watched for: its fallback poll is a
/// rebuild like any other, with nothing heard.
async fn follow_services(
    daemon: tisvlay::DaemonClient,
    session: Option<tisvlay::SessionClient>,
    handle: TrayHandle,
    reconcilers: Reconcilers,
    notifier: notify::Notifier,
    watching: tisvlay::StateWatcherConfig,
) {
    let mut watcher = tisvlay::StateWatcher::new(&daemon, session.as_ref(), None, watching);
    // The daemon's presence at the last rebuild, from the rebuild that
    // first found it there. Until then nothing is known of it, however
    // many rebuilds found it absent: the first appearance of a daemon the
    // tray started without is no transition (and an offline toast at
    // every tray start would be noise), and its going after that is one.
    let mut last_alive: Option<bool> = None;
    // The tray says the daemon is away only once the client knows its
    // presence: a client that has just started reads no daemon before it
    // has looked. The answer that none is there comes with no event to
    // rebuild the view on, so it is said from here.
    tokio::spawn({
        let (daemon, handle) = (daemon.clone(), handle.clone());
        async move {
            daemon.presence_known().await;
            if !daemon.is_available() {
                handle.update(|tray| tray.heard = true).await;
            }
        }
    });
    let mut last_mismatch: Option<String> = None;
    let icons = handle.icons().await;
    let mut automation = news::AutomationNews::default();
    loop {
        // Before the view is taken: known first, the view then agrees.
        let known = daemon.is_presence_known();
        let view = snapshot(&daemon, session.as_ref()).await;
        let automation_news = automation.observe(&view);
        for (id, tv) in &view.tvs {
            // Echoed levels release the scroll-intent gates; an unchanged
            // one is a no-op.
            if let Some(level) = tv.volume {
                let _ = reconcilers.volume.observe(id, level);
            }
            if let Some(level) = tv.backlight {
                let _ = reconcilers.backlight.observe(id, level);
            }
        }
        let alive = view.daemon_alive;
        let mismatch = view.daemon_mismatch.clone();
        let changes = handle
            .update(move |tray| {
                let changes = view.connection_changes(&tray.view);
                tray.view = view;
                tray.heard |= known;
                changes
            })
            .await
            .unwrap_or_default();
        for (name, connected) in changes {
            // A TV gone is the parted plug the tray's icon has for one
            // that can't be reached.
            let (summary, icon) = if connected {
                (
                    format!("{name} connected"),
                    icons.notice_icon(Notice::Connected, "video-display"),
                )
            } else {
                (
                    format!("{name} disconnected"),
                    icons.badge_icon(Badge::Unreachable, "video-display-symbolic"),
                )
            };
            notifier.notify(NotificationCategory::TvConnection, &summary, "", &icon);
        }
        for item in automation_news {
            match item {
                news::News::Tell { tv, name, state } => {
                    if let Some((summary, body, badge, fallback)) = automation_notice(state) {
                        notifier.notify_in_slot(
                            NotificationCategory::TvAutomation,
                            tv,
                            &summary.replace("{0}", &name),
                            body,
                            &icons.badge_icon(badge, fallback),
                        );
                    }
                }
                news::News::Withdraw(tv) => notifier.withdraw(tv),
            }
        }
        if let Some(was) = last_alive
            && was != alive
        {
            let (summary, icon) = if alive {
                (
                    "TisVlay daemon is back online",
                    icons.notice_icon(Notice::DaemonBack, "video-display"),
                )
            } else {
                (
                    "TisVlay daemon went offline",
                    icons.badge_icon(Badge::NoDaemon, "dialog-warning"),
                )
            };
            notifier.notify(NotificationCategory::DaemonOffline, summary, "", &icon);
        }
        // Once per daemon release this tray can't talk to: the menu keeps
        // saying so until the user logs in again.
        if mismatch.is_some() && mismatch != last_mismatch {
            notifier.notify(
                NotificationCategory::DaemonOffline,
                "TisVlay was updated",
                &tray::mismatch_text(mismatch.as_deref().unwrap_or_default()),
                &icons.notice_icon(Notice::Updated, "dialog-warning"),
            );
        }
        if mismatch.is_some() {
            last_mismatch = mismatch;
        }
        if alive || last_alive.is_some() {
            last_alive = Some(alive);
        }
        if watcher.next().await.is_none() {
            return;
        }
    }
}

/// What a notification says of a TV whose automation came to want a look:
/// its summary, with `{0}` for the TV's name, its body, and its icon as a
/// badge with the theme's icon to fall back on. `None` for the states
/// nothing is said of.
fn automation_notice(
    state: payload::Automation,
) -> Option<(&'static str, &'static str, Badge, &'static str)> {
    match state {
        payload::Automation::Unreachable => Some((
            "{0} is unreachable",
            "It isn't answering, so its profiles can't act on it.",
            Badge::Unreachable,
            "network-offline",
        )),
        payload::Automation::Unresponsive => Some((
            "{0} is unresponsive",
            "The last action a profile took on it didn't take effect.",
            Badge::Unresponsive,
            "dialog-warning",
        )),
        payload::Automation::Unmanaged
        | payload::Automation::Automated
        | payload::Automation::Paused => None,
    }
}

/// The menu's view of what the clients mirror right now.
async fn snapshot(
    daemon: &tisvlay::DaemonClient,
    session: Option<&tisvlay::SessionClient>,
) -> state::View {
    let tvs = daemon.list_tvs().unwrap_or_default();
    let system_profiles = daemon.list_system_profile_bodies();
    let mut user_profiles = std::collections::HashMap::new();
    let mut assignments = std::collections::HashMap::new();
    if let Some(session) = session {
        user_profiles = session.list_user_profile_bodies();
        for tv in &tvs {
            if let Some(profile) = session.get_tv_user_profile(tv.uuid) {
                assignments.insert(tv.uuid, profile);
            }
        }
    }
    let mut view = state::View::new(&tvs, &system_profiles, &user_profiles, |tv| {
        assignments.get(&tv).copied()
    });
    view.daemon_alive = daemon.is_available();
    view.daemon_hydrated = daemon.is_hydrated();
    view.daemon_mismatch = daemon
        .service_info()
        .map(|info| info.version)
        .filter(|theirs| !tisvlay_protocol::compatible(tisvlay_protocol::VERSION, theirs));
    view
}

/// Execute menu commands as rpcs. A TV's clicks go to that TV's queue
/// (`click_queues`) without awaiting: they run in the order clicked,
/// each once the one before has its answer, and a TV slow to answer
/// holds no click on another. Scroll bursts hand off to the per-target
/// coalescers the same way, so a slow set-volume can't block other
/// commands behind it. Opening the window (`open_gui`) runs as a task
/// of its own for the same reason: it is done when the window's process
/// answers, which a cold start takes its time over. A command that is
/// for no TV runs here, in the order it came among its like.
async fn process_commands<Opening>(
    daemon: tisvlay::DaemonClient,
    session: Option<tisvlay::SessionClient>,
    mut rx: mpsc::UnboundedReceiver<TrayCommand>,
    handle: TrayHandle,
    volume_scroll: Coalescer<Uuid, i32>,
    backlight_scroll: Coalescer<Uuid, i32>,
    open_gui: impl Fn() -> Opening,
) where
    Opening: Future<Output = ()> + Send + 'static,
{
    let clicks = click_queues(daemon.clone(), session.clone(), handle.clone());
    while let Some(command) = rx.recv().await {
        if matches!(command, TrayCommand::OpenGui) {
            tokio::spawn(open_gui());
            continue;
        }
        if let TrayCommand::ScrollBy(id, target, steps) = command {
            if steps != 0 {
                match target {
                    ScrollTarget::Volume => volume_scroll.fire(id, steps),
                    ScrollTarget::Backlight => backlight_scroll.fire(id, steps),
                }
            }
            continue;
        }
        match command.tv() {
            Some(tv) => clicks.fire(tv, vec![command]),
            None => execute(&daemon, session.as_ref(), command, &handle).await,
        }
    }
}

/// A queue of clicks per TV: the coalescer's worker for a TV runs its
/// clicks one at a time, and the merge keeps those that came in
/// meanwhile, in the order clicked, where a scroll's would fold them
/// into one. Each TV's queue runs beside the others'.
fn click_queues(
    daemon: tisvlay::DaemonClient,
    session: Option<tisvlay::SessionClient>,
    handle: TrayHandle,
) -> Coalescer<Uuid, Vec<TrayCommand>> {
    Coalescer::new(
        |mut queued: Vec<TrayCommand>, clicked: Vec<TrayCommand>| {
            queued.extend(clicked);
            queued
        },
        move |_tv: Uuid, clicks: Vec<TrayCommand>| {
            let daemon = daemon.clone();
            let session = session.clone();
            let handle = handle.clone();
            async move {
                for command in clicks {
                    execute(&daemon, session.as_ref(), command, &handle).await;
                }
            }
        },
    )
}

/// Build the sum-merge coalescer for one scroll target. The apply reads
/// the reconciled intent (the view's value only as first fallback), clamps,
/// and dispatches the new intent *before* awaiting the rpc so the gate
/// is in place before any subscription pushes arrive. A write that fails
/// has no echo coming to open that gate, so its intent is let go: the
/// next scroll starts from the level the TV reports.
fn scroll_coalescer(
    daemon: tisvlay::DaemonClient,
    handle: TrayHandle,
    reconcilers: Reconcilers,
    target: ScrollTarget,
) -> Coalescer<Uuid, i32> {
    Coalescer::new(
        |old: i32, new: i32| old + new,
        move |id: Uuid, steps: i32| {
            let daemon = daemon.clone();
            let handle = handle.clone();
            let reconcilers = reconcilers.clone();
            async move {
                let fallback = handle
                    .update(|tray| {
                        let tv = tray.view.tvs.get(&id)?;
                        match target {
                            ScrollTarget::Volume => tv.volume,
                            ScrollTarget::Backlight => tv.backlight,
                        }
                    })
                    .await
                    .flatten();
                let Some(fallback) = fallback else {
                    return;
                };
                let map = match target {
                    ScrollTarget::Volume => &reconcilers.volume,
                    ScrollTarget::Backlight => &reconcilers.backlight,
                };
                let current = map.current(&id, fallback);
                let level = (i32::from(current) + steps).clamp(0, 100) as u8;
                if level == current {
                    return;
                }
                map.dispatch(&id, level);
                let (action, outcome) = match target {
                    ScrollTarget::Volume => ("set volume", daemon.set_volume(id, level).await),
                    ScrollTarget::Backlight => {
                        ("set backlight", daemon.set_backlight(id, level).await)
                    }
                };
                if outcome.is_err() {
                    map.release(&id);
                }
                logged(action, outcome);
            }
        },
    )
}

async fn execute(
    daemon: &tisvlay::DaemonClient,
    session: Option<&tisvlay::SessionClient>,
    command: TrayCommand,
    handle: &TrayHandle,
) {
    debug!(?command, "tray command");
    match command {
        TrayCommand::PowerOn(id) => logged("power on", daemon.power_on(id).await),
        TrayCommand::PowerOff(id) => logged("power off", daemon.power_off(id).await),
        TrayCommand::ScreenOn(id) => logged("screen on", daemon.screen_on(id).await),
        TrayCommand::ScreenOff(id) => logged("screen off", daemon.screen_off(id).await),
        TrayCommand::SwitchInput(id, input) => {
            logged("switch input", daemon.switch_input(id, &input).await);
        }
        TrayCommand::SetSystemProfile(id, profile) => logged(
            "set system profile",
            daemon.set_tv_system_profile(id, profile).await,
        ),
        TrayCommand::SetUserProfile(tv, profile) => {
            let Some(session) = session else {
                warn!("no session service; user profile change dropped");
                return;
            };
            logged(
                "set user profile",
                session.set_tv_user_profile(tv, profile).await,
            );
        }
        TrayCommand::ToggleMute(id) => {
            let muted = handle
                .update(|tray| tray.view.tvs.get(&id).and_then(|tv| tv.muted))
                .await
                .flatten()
                .unwrap_or(false);
            logged("set muted", daemon.set_muted(id, !muted).await);
        }
        TrayCommand::SetManaged(id, managed) => {
            logged("set managed", daemon.set_tv_managed(id, managed).await);
        }
        // Handled by the coalescers in process_commands.
        TrayCommand::ScrollBy(..) => {}
        // Handled in process_commands (a task of its own).
        TrayCommand::OpenGui => {}
        #[cfg(debug_assertions)]
        #[expect(
            clippy::exit,
            reason = "debug-only Quit ends the tray process immediately"
        )]
        TrayCommand::Quit => std::process::exit(0),
    }
}

/// Open the window for a click on Settings. The menu's callback set
/// `pending` before it sent the command, and drops further clicks while
/// it is set: cleared once the Activate has returned, so that the next
/// click is taken, and so that one activation is in flight at most.
async fn open_gui(pending: Arc<std::sync::atomic::AtomicBool>) {
    if let Err(e) = activate_gui().await {
        warn!(error = %e, "open GUI failed");
    }
    pending.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// Invoke `org.freedesktop.Application.Activate` on the running GUI
/// (or auto-spawn one via D-Bus session activation when the `.service`
/// file is installed). `platform_data` stays empty — the tray is
/// surfaceless, so it has no useful `xdg-activation-v1` token to pass;
/// the GUI handles the raise/attention UX itself.
async fn activate_gui() -> Result<()> {
    use std::collections::HashMap;
    use zbus::zvariant::Value as ZValue;

    let conn = zbus::Connection::session()
        .await
        .context("connect to session bus")?;
    let proxy = zbus::Proxy::new(
        &conn,
        "org.tisvlay.Gui",
        "/org/tisvlay/Gui",
        "org.freedesktop.Application",
    )
    .await
    .context("build org.freedesktop.Application proxy")?;
    let platform_data: HashMap<String, ZValue<'_>> = HashMap::new();
    let _: () = proxy
        .call("Activate", &(platform_data,))
        .await
        .context("call org.freedesktop.Application.Activate")?;
    Ok(())
}

/// Log a menu action's failure: it lands in the log, not the UI — the
/// view shows the truth either way.
fn logged(action: &str, outcome: tisvlay::Result<()>) {
    if let Err(error) = outcome {
        warn!(action, %error, "tray action failed");
    }
}

/// Default session-service socket, shared shape with `tisvlay-session`:
/// `None` with no runtime directory.
pub fn default_user_socket() -> Option<PathBuf> {
    bootstrap::default_session_socket_path()
}

/// Terminal pairing phases become toasts — non-terminal progress is the
/// wizard's job to surface, not the tray's.
async fn spawn_pairing_toasts(
    system: &Session,
    site: &str,
    handle: TrayHandle,
    notifier: notify::Notifier,
) -> Result<()> {
    // Plain subscriber: the deep pairing cache would replay finished
    // sessions as fresh toasts on every tray start.
    let sub = system
        .declare_subscriber(keys::pairing_progress_wild(site))
        .await
        .map_err(|e| anyhow!("subscribe pairing progress: {e}"))?;
    let site = site.to_string();
    let icons = handle.icons().await;
    tokio::spawn(async move {
        while let Ok(sample) = sub.recv_async().await {
            let Some(tv) = keys::parse_pairing_progress(&site, sample.key_expr().as_str()) else {
                continue;
            };
            let Ok(progress) =
                serde_json::from_slice::<payload::PairingProgress>(&sample.payload().to_bytes())
            else {
                continue;
            };
            // Nothing to say while the daemon runs a release this tray
            // can't talk to: the menu says that instead.
            let name = handle
                .update(|tray| {
                    tray.view.daemon_mismatch.is_none().then(|| {
                        tray.view
                            .tvs
                            .get(&tv)
                            .map_or_else(|| "TV".into(), |view| view.name.clone())
                    })
                })
                .await
                .flatten();
            let Some(name) = name else {
                continue;
            };
            match progress.phase {
                PairingPhase::Complete => notifier.notify(
                    NotificationCategory::TvPairing,
                    &format!("{name} paired"),
                    &progress.message,
                    &icons.notice_icon(Notice::Paired, "security-high"),
                ),
                PairingPhase::Failed => notifier.notify(
                    NotificationCategory::TvPairing,
                    &format!("Pairing {name} failed"),
                    &progress.message,
                    &icons.notice_icon(Notice::PairingFailed, "dialog-error"),
                ),
                PairingPhase::AwaitingTv | PairingPhase::AwaitingInput => {}
            }
        }
    });
    Ok(())
}

/// Wake feedback: `wol_sent` → waking toast, then connected/failed.
async fn spawn_power_cycle_toasts(
    system: &Session,
    site: &str,
    handle: TrayHandle,
    notifier: notify::Notifier,
) -> Result<()> {
    let sub = system
        .declare_subscriber(keys::tv_path_wild(site, payload::PowerProgress::PATH))
        .await
        .map_err(|e| anyhow!("subscribe power progress: {e}"))?;
    let site = site.to_string();
    let icons = handle.icons().await;
    tokio::spawn(async move {
        while let Ok(sample) = sub.recv_async().await {
            let Some((tv, _)) = keys::parse_tv_path(&site, sample.key_expr().as_str()) else {
                continue;
            };
            let Ok(progress) =
                serde_json::from_slice::<payload::PowerProgress>(&sample.payload().to_bytes())
            else {
                continue;
            };
            // Nothing to say while the daemon runs a release this tray
            // can't talk to: the menu says that instead.
            let name = handle
                .update(|tray| {
                    tray.view.daemon_mismatch.is_none().then(|| {
                        tray.view
                            .tvs
                            .get(&tv)
                            .map_or_else(|| "TV".into(), |view| view.name.clone())
                    })
                })
                .await
                .flatten();
            let Some(name) = name else {
                continue;
            };
            match progress.phase {
                payload::PowerPhase::WolSent => notifier.notify(
                    NotificationCategory::TvWake,
                    &format!("Waking {name}…"),
                    "",
                    &icons.notice_icon(Notice::Waking, "system-run"),
                ),
                payload::PowerPhase::Connected => notifier.notify(
                    NotificationCategory::TvWake,
                    &format!("{name} is awake"),
                    "",
                    &icons.notice_icon(Notice::Awake, "video-display"),
                ),
                payload::PowerPhase::Failed => notifier.notify(
                    NotificationCategory::TvWake,
                    &format!("Waking {name} failed"),
                    "",
                    &icons.notice_icon(Notice::WakeFailed, "dialog-error"),
                ),
                payload::PowerPhase::Connecting
                | payload::PowerPhase::AwaitingNetwork
                | payload::PowerPhase::AwaitingDevice => {}
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod orchestration_tests {
    use super::*;

    async fn wait_for_tray(handle: &TrayHandle, ready: impl Fn(&TvTray) -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut tick = tokio::time::interval(Duration::from_millis(10));
            loop {
                if handle.update(|tray| ready(tray)).await.unwrap() {
                    return;
                }
                tick.tick().await;
            }
        })
        .await
        .expect("the tray's view did not converge");
    }

    /// A daemon with the mock backend on `socket`, and a client that has
    /// heard it is there.
    async fn daemon_and_client(
        socket: &std::path::Path,
    ) -> (tisvlay_daemon::Stack, tisvlay::DaemonClient) {
        let (connector, discovery, _mock) = tisvlay_mock::new_test_parts();
        let stack = tisvlay_daemon::serve(
            socket,
            "test",
            vec![
                tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
                    .with_discovery(Arc::new(discovery)),
            ],
            None,
        )
        .await
        .unwrap();
        let daemon = tisvlay::DaemonClient::connect(socket, "test")
            .await
            .unwrap();
        let mut watcher = tisvlay::StateWatcher::new(&daemon, None, None, Default::default());
        tokio::time::timeout(Duration::from_secs(10), async {
            while !daemon.is_available() {
                watcher.next().await.unwrap();
            }
        })
        .await
        .unwrap();
        (stack, daemon)
    }

    /// A headless tray following `daemon` alone.
    fn follow_daemon(daemon: &tisvlay::DaemonClient) -> TrayHandle {
        let (commands, _receiver) = mpsc::unbounded_channel();
        let handle = TrayHandle::Headless(Arc::new(tokio::sync::Mutex::new(TvTray::new(
            commands,
            Arc::default(),
        ))));
        let (notifier, _notifications) = notify::Notifier::capturing(Default::default());
        tokio::spawn(follow_services(
            daemon.clone(),
            None,
            handle.clone(),
            Reconcilers::new(),
            notifier,
            Default::default(),
        ));
        handle
    }

    /// A tray started with the daemon already up never says it is
    /// offline: its client reads no daemon until its link is up and its
    /// keys subscribed, and no view counts before the daemon's presence
    /// is known.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tray_started_after_the_daemon_never_says_it_is_offline() {
        let directory = tisvlay_test::socket_tempdir();
        let socket = directory.path().join("tray.sock");
        let (connector, discovery, _mock) = tisvlay_mock::new_test_parts();
        let _stack = tisvlay_daemon::serve(
            &socket,
            "test",
            vec![
                tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
                    .with_discovery(Arc::new(discovery)),
            ],
            None,
        )
        .await
        .unwrap();
        // Each tray's client dials a link of its own, so each run races
        // the first views against the daemon being found anew.
        for _ in 0..10 {
            let daemon = tisvlay::DaemonClient::connect(&socket, "test")
                .await
                .unwrap();
            let handle = follow_daemon(&daemon);
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let (title, heard, alive) = handle
                        .update(|tray| {
                            (ksni::Tray::title(tray), tray.heard, tray.view.daemon_alive)
                        })
                        .await
                        .unwrap();
                    assert!(!title.contains("offline"), "the tray said {title:?}");
                    assert!(!heard || alive, "a view counted without the daemon");
                    if heard {
                        return;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the tray never counted a view");
        }
    }

    /// With no daemon, the tray says it is offline once its client's
    /// lookup has answered so.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tray_with_no_daemon_says_so_once_the_lookup_has_answered() {
        let directory = tisvlay_test::socket_tempdir();
        let socket = directory.path().join("tray.sock");
        let daemon = tisvlay::DaemonClient::connect(&socket, "test")
            .await
            .unwrap();
        let handle = follow_daemon(&daemon);
        wait_for_tray(&handle, |tray| {
            ksni::Tray::title(tray) == "TisVlay [daemon offline]"
        })
        .await;
        assert!(daemon.is_presence_known());
    }

    /// A scroll whose write fails lets go of the level it asked for. Kept
    /// pending, that level would be the base of the next scroll, wherever
    /// the TV's own level went meanwhile.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_scroll_whose_write_fails_lets_go_of_its_intent() {
        // What the reconcilers answer for a key they don't hold.
        const FORGOTTEN: u8 = u8::MAX;
        let directory = tisvlay_test::socket_tempdir();
        let (_stack, daemon) = daemon_and_client(&directory.path().join("tray.sock")).await;
        // A TV in the menu's view that the daemon doesn't have, as one
        // removed while the wheel turns: a write to it is refused.
        let tv = Uuid::from_u128(1);
        let (commands, _receiver) = mpsc::unbounded_channel();
        let mut tray = TvTray::new(commands, Arc::default());
        tray.view.tvs.insert(
            tv,
            state::TvView {
                volume: Some(20),
                ..Default::default()
            },
        );
        let handle = TrayHandle::Headless(Arc::new(tokio::sync::Mutex::new(tray)));
        let reconcilers = Reconcilers::new();
        let _ = reconcilers.volume.observe(&tv, 20);
        let scroll = scroll_coalescer(daemon, handle, reconcilers.clone(), ScrollTarget::Volume);
        scroll.fire(tv, 10);
        // The key is held from the seeding on, at the level seeded and
        // then at the one asked for, so it reads as forgotten only once
        // the refusal is in.
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut tick = tokio::time::interval(Duration::from_millis(10));
            while reconcilers.volume.current(&tv, FORGOTTEN) != FORGOTTEN {
                tick.tick().await;
            }
        })
        .await
        .expect("the level asked for outlived the write that failed");
        // The TV's level, lowered since, is taken as the base again.
        assert_eq!(reconcilers.volume.observe(&tv, 8), 8);
    }

    /// A window that takes its time opening holds nothing behind it: a
    /// click made after the one on Settings reaches the TV while the
    /// window still hasn't answered.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_command_behind_an_opening_window_doesnt_wait_for_it() {
        let directory = tisvlay_test::socket_tempdir();
        let (_stack, daemon) = daemon_and_client(&directory.path().join("tray.sock")).await;
        let tv = daemon
            .pair_tv(
                "Tray TV",
                "mock",
                serde_json::from_value(
                    serde_json::json!({"address":"mock://tray", "pairing":"accept"}),
                )
                .unwrap(),
                false,
            )
            .await
            .unwrap()
            .id;
        let mirrored = |ready: fn(&tisvlay::TvInfo) -> bool| {
            let daemon = daemon.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(10), async {
                    let mut tick = tokio::time::interval(Duration::from_millis(10));
                    loop {
                        let tvs = daemon.list_tvs().unwrap_or_default();
                        if tvs.iter().any(|info| info.uuid == tv && ready(info)) {
                            return;
                        }
                        tick.tick().await;
                    }
                })
                .await
            }
        };
        mirrored(|info| info.connected)
            .await
            .expect("the TV never connected");

        let (commands, receiver) = mpsc::unbounded_channel();
        let handle = TrayHandle::Headless(Arc::new(tokio::sync::Mutex::new(TvTray::new(
            commands.clone(),
            Arc::default(),
        ))));
        let reconcilers = Reconcilers::new();
        tokio::spawn(process_commands(
            daemon.clone(),
            None,
            receiver,
            handle.clone(),
            scroll_coalescer(
                daemon.clone(),
                handle.clone(),
                reconcilers.clone(),
                ScrollTarget::Volume,
            ),
            scroll_coalescer(
                daemon.clone(),
                handle.clone(),
                reconcilers,
                ScrollTarget::Backlight,
            ),
            // A window that never answers.
            std::future::pending::<()>,
        ));
        commands.send(TrayCommand::OpenGui).unwrap();
        commands.send(TrayCommand::ToggleMute(tv)).unwrap();
        mirrored(|info| info.muted == Some(true))
            .await
            .expect("the click behind the opening window never reached the TV");
    }

    /// A click on one TV doesn't wait behind clicks on others whose TVs
    /// are slow to answer. In one queue for them all, each of the slow
    /// power-offs here would hold the mute behind it for as long as its
    /// rpc waits, and together for longer than the mute is waited for.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_click_on_one_tv_doesnt_wait_for_a_slow_command_on_another() {
        let directory = tisvlay_test::socket_tempdir();
        let (_stack, daemon) = daemon_and_client(&directory.path().join("tray.sock")).await;
        let pair = |name: &'static str, config: serde_json::Value| {
            let daemon = daemon.clone();
            async move {
                daemon
                    .pair_tv(name, "mock", serde_json::from_value(config).unwrap(), false)
                    .await
                    .unwrap()
                    .id
            }
        };
        // A power-off these TVs don't finish while the test runs.
        let mut slow = Vec::new();
        for name in ["slow-1", "slow-2", "slow-3"] {
            let config = serde_json::json!({
                "address": format!("mock://{name}"),
                "pairing": "accept",
                "power_off_delay_ms": 600_000,
            });
            slow.push(pair(name, config).await);
        }
        let quick = pair(
            "quick",
            serde_json::json!({"address": "mock://quick", "pairing": "accept"}),
        )
        .await;
        let mirrored = |ready: fn(&tisvlay::TvInfo) -> bool, tvs: Vec<Uuid>| {
            let daemon = daemon.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(10), async {
                    let mut tick = tokio::time::interval(Duration::from_millis(10));
                    loop {
                        let mirror = daemon.list_tvs().unwrap_or_default();
                        if tvs
                            .iter()
                            .all(|tv| mirror.iter().any(|info| info.uuid == *tv && ready(info)))
                        {
                            return;
                        }
                        tick.tick().await;
                    }
                })
                .await
            }
        };
        let all = slow.iter().copied().chain([quick]).collect();
        mirrored(|info| info.connected && info.power_state.is_awake(), all)
            .await
            .expect("the TVs never connected");

        let (commands, receiver) = mpsc::unbounded_channel();
        let handle = TrayHandle::Headless(Arc::new(tokio::sync::Mutex::new(TvTray::new(
            commands.clone(),
            Arc::default(),
        ))));
        let reconcilers = Reconcilers::new();
        tokio::spawn(process_commands(
            daemon.clone(),
            None,
            receiver,
            handle.clone(),
            scroll_coalescer(
                daemon.clone(),
                handle.clone(),
                reconcilers.clone(),
                ScrollTarget::Volume,
            ),
            scroll_coalescer(
                daemon.clone(),
                handle.clone(),
                reconcilers,
                ScrollTarget::Backlight,
            ),
            // No window is asked for here, and none is to be opened.
            || std::future::ready(()),
        ));
        for tv in &slow {
            commands.send(TrayCommand::PowerOff(*tv)).unwrap();
        }
        commands.send(TrayCommand::ToggleMute(quick)).unwrap();
        mirrored(|info| info.muted == Some(true), vec![quick])
            .await
            .expect("the click behind the slow TVs' never reached its own");
        // None of the power-offs clicked before it has finished.
        let mirror = daemon.list_tvs().unwrap();
        for tv in slow {
            let info = mirror.iter().find(|info| info.uuid == tv).unwrap();
            assert!(info.power_state.is_awake(), "{} went off", info.name);
        }
    }

    /// A TV's clicks reach it in the order clicked: each waits for the
    /// answer to the one before, so the last of them is what the TV is
    /// left at.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tvs_clicks_reach_it_in_the_order_clicked() {
        let directory = tisvlay_test::socket_tempdir();
        let (_stack, daemon) = daemon_and_client(&directory.path().join("tray.sock")).await;
        let tv = daemon
            .pair_tv(
                "Tray TV",
                "mock",
                serde_json::from_value(
                    serde_json::json!({"address":"mock://tray", "pairing":"accept"}),
                )
                .unwrap(),
                false,
            )
            .await
            .unwrap()
            .id;
        let mirrored = |ready: fn(&tisvlay::TvInfo) -> bool| {
            let daemon = daemon.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(10), async {
                    let mut tick = tokio::time::interval(Duration::from_millis(10));
                    loop {
                        let tvs = daemon.list_tvs().unwrap_or_default();
                        if tvs.iter().any(|info| info.uuid == tv && ready(info)) {
                            return;
                        }
                        tick.tick().await;
                    }
                })
                .await
            }
        };
        mirrored(|info| info.connected && info.is_screen_on)
            .await
            .expect("the TV never connected");

        let (commands, receiver) = mpsc::unbounded_channel();
        let handle = TrayHandle::Headless(Arc::new(tokio::sync::Mutex::new(TvTray::new(
            commands.clone(),
            Arc::default(),
        ))));
        let reconcilers = Reconcilers::new();
        tokio::spawn(process_commands(
            daemon.clone(),
            None,
            receiver,
            handle.clone(),
            scroll_coalescer(
                daemon.clone(),
                handle.clone(),
                reconcilers.clone(),
                ScrollTarget::Volume,
            ),
            scroll_coalescer(
                daemon.clone(),
                handle.clone(),
                reconcilers,
                ScrollTarget::Backlight,
            ),
            // No window is asked for here, and none is to be opened.
            || std::future::ready(()),
        ));
        // Sent in one go, so that they queue behind the first. The last
        // click of each kind undoes the ones before it, and no other
        // order of these leaves the TV as this one does.
        for _ in 0..3 {
            commands
                .send(TrayCommand::SwitchInput(tv, "HDMI_2".into()))
                .unwrap();
            commands.send(TrayCommand::ScreenOff(tv)).unwrap();
        }
        commands
            .send(TrayCommand::SwitchInput(tv, "HDMI_3".into()))
            .unwrap();
        commands.send(TrayCommand::ScreenOn(tv)).unwrap();
        commands.send(TrayCommand::ToggleMute(tv)).unwrap();
        mirrored(|info| {
            info.muted == Some(true)
                && info.is_screen_on
                && info.current_input.as_deref() == Some("HDMI_3")
        })
        .await
        .expect("the TV wasn't left as its last clicks asked");
    }

    /// Wait for a toast `wanted` accepts, passing over the others.
    async fn wait_for_emit(
        emits: &mut mpsc::UnboundedReceiver<notify::Emit>,
        wanted: impl Fn(&notify::Emit) -> bool,
    ) -> notify::Emit {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let emit = emits.recv().await.expect("notification capture closed");
                if wanted(&emit) {
                    return emit;
                }
            }
        })
        .await
        .expect("the notification never came")
    }

    fn shows(emit: &notify::Emit, summary: &str) -> bool {
        matches!(emit, notify::Emit::Show(toast) if toast.summary == summary)
    }

    /// A TV whose link drops unannounced, with nothing answering its
    /// redial, is told of once, in a slot of its own, and the
    /// notification is taken back when a dial lands.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tv_that_becomes_unreachable_is_told_of_and_taken_back() {
        let directory = tisvlay_test::socket_tempdir();
        let socket = directory.path().join("tray.sock");
        let (connector, discovery, mock) = tisvlay_mock::new_test_parts();
        let stack = tisvlay_daemon::serve(
            &socket,
            "test",
            vec![
                tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
                    .with_discovery(Arc::new(discovery)),
            ],
            None,
        )
        .await
        .unwrap();
        let daemon = tisvlay::DaemonClient::connect(&socket, "test")
            .await
            .unwrap();
        let (commands, _receiver) = mpsc::unbounded_channel();
        let handle = TrayHandle::Headless(Arc::new(tokio::sync::Mutex::new(TvTray::new(
            commands,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        ))));
        let (notifier, mut notifications) = notify::Notifier::capturing(Default::default());
        tokio::spawn(follow_services(
            daemon.clone(),
            None,
            handle.clone(),
            Reconcilers::new(),
            notifier,
            Default::default(),
        ));
        wait_for_tray(&handle, |tray| {
            tray.view.daemon_alive && tray.view.daemon_hydrated
        })
        .await;
        let tv = daemon
            .pair_tv(
                "News TV",
                "mock",
                serde_json::from_value(
                    serde_json::json!({"address":"mock://news", "pairing":"accept"}),
                )
                .unwrap(),
                true,
            )
            .await
            .unwrap()
            .id;
        wait_for_tray(&handle, |tray| {
            tray.view.tvs.get(&tv).is_some_and(|view| {
                view.connected && view.automation == payload::Automation::Automated
            })
        })
        .await;

        mock.set_unreachable("mock://news", true);
        mock.cut_link("mock://news");
        let told = wait_for_emit(&mut notifications, |emit| {
            shows(emit, "News TV is unreachable")
        })
        .await;
        assert!(
            matches!(&told, notify::Emit::Show(toast) if toast.slot == Some(tv)),
            "{told:?}"
        );

        // `reconnect` dials without waiting out the redial's backoff.
        mock.set_unreachable("mock://news", false);
        daemon.reconnect(tv).await.unwrap();
        wait_for_emit(&mut notifications, |emit| {
            assert!(!shows(emit, "News TV is unreachable"), "told twice");
            *emit == notify::Emit::Withdraw(tv)
        })
        .await;
        stack.run_until(std::future::ready(())).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_view_and_commands_round_trip_without_a_desktop() {
        let directory = tisvlay_test::socket_tempdir();
        let socket = directory.path().join("tray.sock");
        let (connector, discovery, _mock) = tisvlay_mock::new_test_parts();
        let stack = tisvlay_daemon::serve(
            &socket,
            "test",
            vec![
                tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
                    .with_discovery(Arc::new(discovery)),
            ],
            None,
        )
        .await
        .unwrap();
        // The toasts' live subscribers ride a link of their own.
        let system = zenoh::open(bootstrap::client_config(&socket).unwrap())
            .await
            .unwrap();
        let daemon = tisvlay::DaemonClient::connect(&socket, "test")
            .await
            .unwrap();
        let mut watcher = tisvlay::StateWatcher::new(&daemon, None, None, Default::default());
        tokio::time::timeout(Duration::from_secs(10), async {
            while !daemon.is_available() {
                watcher.next().await.unwrap();
            }
        })
        .await
        .unwrap();
        let (commands, receiver) = mpsc::unbounded_channel();
        let command_sender = commands.clone();
        let handle = TrayHandle::Headless(Arc::new(tokio::sync::Mutex::new(TvTray::new(
            commands,
            Arc::default(),
        ))));
        let (notifier, mut notifications) = notify::Notifier::capturing(Default::default());
        let reconcilers = Reconcilers::new();
        // The session service starts later on this socket; its client
        // follows it whenever it appears.
        let user_socket = directory.path().join("user.sock");
        let session = tisvlay::SessionClient::connect(&user_socket, "test")
            .await
            .unwrap();
        tokio::spawn(follow_services(
            daemon.clone(),
            Some(session.clone()),
            handle.clone(),
            reconcilers.clone(),
            notifier.clone(),
            Default::default(),
        ));
        spawn_pairing_toasts(&system, "test", handle.clone(), notifier.clone())
            .await
            .unwrap();
        spawn_power_cycle_toasts(&system, "test", handle.clone(), notifier)
            .await
            .unwrap();
        let tv = daemon
            .pair_tv(
                "Tray TV",
                "mock",
                serde_json::from_value(
                    serde_json::json!({"address":"mock://tray", "pairing":"accept"}),
                )
                .unwrap(),
                false,
            )
            .await
            .unwrap()
            .id;
        wait_for_tray(&handle, |tray| {
            tray.view.daemon_alive && tray.view.tvs.get(&tv).is_some_and(|view| view.connected)
        })
        .await;
        execute(&daemon, None, TrayCommand::ToggleMute(tv), &handle).await;
        wait_for_tray(&handle, |tray| tray.view.tvs[&tv].muted == Some(true)).await;
        execute(&daemon, None, TrayCommand::ToggleMute(tv), &handle).await;
        wait_for_tray(&handle, |tray| tray.view.tvs[&tv].muted == Some(false)).await;
        wait_for_emit(
            &mut notifications,
            |emit| matches!(emit, notify::Emit::Show(toast) if toast.summary.ends_with(" paired")),
        )
        .await;
        execute(&daemon, None, TrayCommand::ScreenOff(tv), &handle).await;
        wait_for_tray(&handle, |tray| !tray.view.tvs[&tv].is_screen_on).await;
        execute(&daemon, None, TrayCommand::ScreenOn(tv), &handle).await;
        wait_for_tray(&handle, |tray| tray.view.tvs[&tv].is_screen_on).await;
        execute(
            &daemon,
            None,
            TrayCommand::SwitchInput(tv, "HDMI_2".into()),
            &handle,
        )
        .await;
        wait_for_tray(&handle, |tray| {
            tray.view.tvs[&tv].current_input.as_deref() == Some("HDMI_2")
        })
        .await;
        execute(&daemon, None, TrayCommand::SetManaged(tv, true), &handle).await;
        wait_for_tray(&handle, |tray| tray.view.tvs[&tv].managed).await;
        execute(&daemon, None, TrayCommand::SetManaged(tv, false), &handle).await;
        wait_for_tray(&handle, |tray| !tray.view.tvs[&tv].managed).await;
        let profile = daemon.create_system_profile("Tray work").await.unwrap();
        execute(
            &daemon,
            None,
            TrayCommand::SetSystemProfile(tv, Some(profile)),
            &handle,
        )
        .await;
        wait_for_tray(&handle, |tray| {
            tray.view.tvs[&tv].system_profile == Some(profile)
                && tray.view.system_profiles.contains_key(&profile)
        })
        .await;
        execute(&daemon, None, TrayCommand::PowerOff(tv), &handle).await;
        wait_for_tray(&handle, |tray| !tray.view.tvs[&tv].is_on).await;
        execute(&daemon, None, TrayCommand::PowerOn(tv), &handle).await;
        wait_for_tray(&handle, |tray| {
            tray.view.tvs[&tv].connected && tray.view.tvs[&tv].is_on
        })
        .await;
        execute(
            &daemon,
            None,
            TrayCommand::SetUserProfile(tv, None),
            &handle,
        )
        .await;

        let session_stack = tisvlay_session::serve(tisvlay_session::SessionOptions {
            system_socket: socket.clone(),
            user_socket: user_socket.clone(),
            site: "test".into(),
            store: None,
            sunshine: tisvlay_session::sunshine::StaticProbe::absent(),
        })
        .await
        .unwrap();
        let mut session_events =
            tisvlay::StateWatcher::new(&daemon, Some(&session), None, Default::default());
        tokio::time::timeout(Duration::from_secs(10), async {
            while !session.is_available() {
                session_events.next().await.unwrap();
            }
        })
        .await
        .unwrap();
        let user_profile = session.create_user_profile("Tray personal").await.unwrap();
        execute(
            &daemon,
            Some(&session),
            TrayCommand::SetUserProfile(tv, Some(user_profile)),
            &handle,
        )
        .await;
        wait_for_tray(&handle, |tray| {
            tray.view.tvs[&tv].user_profile == Some(user_profile)
                && tray.view.user_profiles.contains_key(&user_profile)
        })
        .await;
        let volume = scroll_coalescer(
            daemon.clone(),
            handle.clone(),
            reconcilers.clone(),
            ScrollTarget::Volume,
        );
        let backlight = scroll_coalescer(
            daemon.clone(),
            handle.clone(),
            reconcilers,
            ScrollTarget::Backlight,
        );
        let processor = tokio::spawn(process_commands(
            daemon.clone(),
            Some(session.clone()),
            receiver,
            handle.clone(),
            volume,
            backlight,
            // No window is asked for here, and none is to be opened.
            || std::future::ready(()),
        ));
        for (target, steps) in [(ScrollTarget::Volume, 500), (ScrollTarget::Backlight, 500)] {
            command_sender
                .send(TrayCommand::ScrollBy(tv, target, steps))
                .unwrap();
        }
        wait_for_tray(&handle, |tray| {
            tray.view.tvs[&tv].volume == Some(100) && tray.view.tvs[&tv].backlight == Some(100)
        })
        .await;
        for (target, steps) in [
            (ScrollTarget::Volume, -500),
            (ScrollTarget::Backlight, -500),
        ] {
            command_sender
                .send(TrayCommand::ScrollBy(tv, target, steps))
                .unwrap();
        }
        wait_for_tray(&handle, |tray| {
            tray.view.tvs[&tv].volume == Some(0) && tray.view.tvs[&tv].backlight == Some(0)
        })
        .await;
        command_sender.send(TrayCommand::ToggleMute(tv)).unwrap();
        wait_for_tray(&handle, |tray| tray.view.tvs[&tv].muted == Some(true)).await;
        processor.abort();
        assert!(processor.await.unwrap_err().is_cancelled());
        drop(session_stack);
        stack.run_until(std::future::ready(())).await.unwrap();
        wait_for_tray(&handle, |tray| !tray.view.daemon_alive).await;
        wait_for_emit(&mut notifications, |emit| {
            shows(emit, "TisVlay daemon went offline")
        })
        .await;
        let (connector, discovery, _mock) = tisvlay_mock::new_test_parts();
        let restarted = tisvlay_daemon::serve(
            &socket,
            "test",
            vec![
                tisvlay_daemon::VendorReg::new("mock", "Mock restarted", Arc::new(connector))
                    .with_discovery(Arc::new(discovery)),
            ],
            None,
        )
        .await
        .unwrap();
        wait_for_tray(&handle, |tray| {
            tray.view.daemon_alive && tray.view.tvs.is_empty()
        })
        .await;
        wait_for_emit(&mut notifications, |emit| {
            shows(emit, "TisVlay daemon is back online")
        })
        .await;
        restarted.run_until(std::future::ready(())).await.unwrap();
        system.close().await.unwrap();
    }

    async fn mock_daemon(socket: &std::path::Path) -> tisvlay_daemon::Stack {
        let (connector, discovery, _mock) = tisvlay_mock::new_test_parts();
        tisvlay_daemon::serve(
            socket,
            "test",
            vec![
                tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
                    .with_discovery(Arc::new(discovery)),
            ],
            None,
        )
        .await
        .unwrap()
    }

    /// A tray that starts before the daemon says nothing of the daemon's
    /// first appearance, however often it rebuilt its view while there
    /// was none: at the watcher's fallback poll here, set short. Once it
    /// has seen the daemon, its going and its return are said.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_daemons_first_appearance_is_no_news_however_late_and_its_return_is() {
        let directory = tisvlay_test::socket_tempdir();
        let socket = directory.path().join("tray.sock");
        let daemon = tisvlay::DaemonClient::connect(&socket, "test")
            .await
            .unwrap();
        let (commands, _receiver) = mpsc::unbounded_channel();
        let handle = TrayHandle::Headless(Arc::new(tokio::sync::Mutex::new(TvTray::new(
            commands,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        ))));
        let (notifier, mut notifications) = notify::Notifier::capturing(Default::default());
        let poll = Duration::from_millis(20);
        let mut watching = tisvlay::StateWatcherConfig::default();
        watching.fallback_poll_interval = poll;
        tokio::spawn(follow_services(
            daemon,
            None,
            handle.clone(),
            Reconcilers::new(),
            notifier,
            watching,
        ));
        // Long enough for the poll to have the view rebuilt again and
        // again with no daemon there.
        wait_for_tray(&handle, |tray| tray.heard).await;
        tokio::time::sleep(poll * 10).await;

        let stack = mock_daemon(&socket).await;
        wait_for_tray(&handle, |tray| tray.view.daemon_alive).await;
        stack.run_until(std::future::ready(())).await.unwrap();
        wait_for_tray(&handle, |tray| !tray.view.daemon_alive).await;
        let restarted = mock_daemon(&socket).await;
        wait_for_tray(&handle, |tray| tray.view.daemon_alive).await;

        let said = tokio::time::timeout(Duration::from_secs(10), async {
            let mut said = Vec::new();
            while said.len() < 2 {
                if let notify::Emit::Show(toast) = notifications.recv().await.unwrap() {
                    said.push(toast.summary);
                }
            }
            said
        })
        .await
        .unwrap();
        assert_eq!(
            said,
            [
                "TisVlay daemon went offline",
                "TisVlay daemon is back online"
            ]
        );
        restarted.run_until(std::future::ready(())).await.unwrap();
    }
}
