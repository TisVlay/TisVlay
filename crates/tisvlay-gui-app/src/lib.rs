//! tisvlay-gui — Slint-based settings + management window.
//!
//! Reads state from the daemon over the system zenoh socket and from
//! `tisvlay-session` over the user socket, and drives both: per-TV
//! controls (volume, backlight, mute, screen, input, profiles, managed,
//! remove), pairing, the profile editors, reload, and staged power-on
//! feedback through the per-TV `progress/power` key.

mod about;
mod accent;
mod couch;
mod dbus;
mod diagnostic;
mod edit_pane;
mod file_manager;
mod fonts;
mod icon_theme;
pub mod keys;
pub mod nav;
mod power_cycle;
mod profiles;
mod schema_form;
#[cfg(feature = "screenshots")]
pub mod screenshots;
mod state;
mod state_watch;
mod toast;
mod token;
mod wizard;

use about::{
    GUI_VERSION, Presence, REPO_URL, SupportedVendorsCache, build_diagnostic_blob,
    make_about_components, open_notices_html,
};
use accent::watch_accent_color;
use edit_pane::{
    compute_edit_valid, extract_invalid_vendor_config, is_not_pairing, mark_edit_field_invalid,
};
use icon_theme::{load_color_icon, load_mark, load_symbolic_icon};
use power_cycle::run_power_on_with_progress;
use profiles::{
    EditorKind, ProfileEditor, dispatch_rename, dispatch_reset_all, dispatch_reset_field,
    dispatch_select_after_create, dispatch_value_edit, dispatch_value_edit_number, new_editor,
    session_client,
};
use tisvlay_icons::mark::Mark;
use toast::show_toast;
use wizard::{
    PairForm, WizardCtx, WizardDiscoveryCancel, WizardEntries, WizardEntry, WizardGen,
    WizardManualLookupCancel, cancel_wizard_discovery, cancel_wizard_manual_lookup,
    fetch_and_publish_schema, fill_picked_tv_name, publish_wizard_entries, reset_wizard,
    run_wizard_discovery, run_wizard_pair, run_wizard_re_pair,
};

use schema_form::{
    AutofilledRow, ClearedOptionals, build_config_from_schema, compute_schema_valid,
    prefill_schema_from_config, revalidate_row,
};

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
// Rust-side counterpart to Slint's `@tr()` macro. Uses the same
// gettext catalog (`init_translations!` sets up the lookup paths
// process-wide); call sites that push user-facing strings into
// Slint properties (e.g. wizard pair-flow messages) wrap their
// literals with `gettext("…")` so the slint-tr-extractor and
// xgettext both find the same source-of-truth in the .pot file.
use gettextrs::gettext;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tisvlay::{
    DaemonClient, NotificationCategory, NotificationSettingsPatch, SessionClient, TrayClient,
};
use tisvlay_core::DEFAULT_SYSTEM_PROFILE_UUID;
use tisvlay_runtime::client::{Coalescer, ReconcilerMap};
use tokio::sync::{Notify, RwLock, mpsc};
use tracing::{debug, info, warn};

use crate::state::StateSnapshot;

// The generated UI (components, globals, structs) compiles in the
// `tisvlay-gui` crate; re-exported so it reads as part of this one.
pub use tisvlay_gui_ui::*;

/// Marshal a UI-touching closure onto the Slint event loop. Clones
/// the weak ref internally so callers can pass it by reference; if
/// the `AppWindow` has been dropped by the time the closure runs,
/// it is silently skipped.
pub(crate) fn on_ui<F>(weak: &slint::Weak<AppWindow>, f: F)
where
    F: FnOnce(AppWindow) + Send + 'static,
{
    let weak = weak.clone();
    slint::invoke_from_event_loop(move || {
        if let Some(app) = weak.upgrade() {
            f(app);
        }
    })
    .ok();
}

/// Look up a vendor's display name in the `supported-vendors` model
/// shipped from the daemon's `manager/vendors` catalog. Falls
/// back to `id` if no row matches — keeps the GUI rendering through a
/// transient empty model on startup.
pub(crate) fn vendor_display_for(model: &ModelRc<VendorOption>, id: &str) -> SharedString {
    if id.is_empty() {
        return SharedString::default();
    }
    for i in 0..model.row_count() {
        if let Some(row) = model.row_data(i)
            && row.id.as_str() == id
        {
            return row.name;
        }
    }
    SharedString::from(id)
}

/// Push a user-initiated daemon-callback failure into the TVs
/// pane's inline-error slot (see `Errors.tvs` global). The widget
/// is sticky until dismissed, mirroring KDE's Kirigami inline-message
/// convention. Background failures (state-watcher reconnects, etc.)
/// are *not* routed here — they live in journald instead, since
/// surfacing every transient flap would drown the user.
/// The reserved-default system profile as the profile pickers list it
/// (localized "default" plus its indicator glyph), so a picker seeded
/// with it resolves `current-value` to that row.
fn default_system_profile_display() -> SharedString {
    SharedString::from(state::display_profile_name(
        DEFAULT_SYSTEM_PROFILE_UUID,
        "default",
        DEFAULT_SYSTEM_PROFILE_UUID,
    ))
}

fn push_tvs_error(app_weak: &slint::Weak<AppWindow>, title: String, message: String) {
    on_ui(app_weak, move |app| {
        let errors = app.global::<Errors>();
        errors.set_tvs(ErrorState {
            kind: SharedString::default(),
            tone: SharedString::from("error"),
            title: SharedString::from(title),
            message: SharedString::from(message),
            action_label: SharedString::default(),
        });
    });
}

/// The app-level banner for a user the daemon's socket turns away when
/// the window starts. [`clear_access_warning`] takes it down.
fn access_warning() -> ErrorState {
    ErrorState {
        kind: SharedString::from("no-access"),
        tone: SharedString::from("warn"),
        title: SharedString::from(gettext("TV control access needed")),
        message: SharedString::from(gettext(
            "You're not in the group that controls the TVs, so the app can't reach them. Grant access, then log out and back in.",
        )),
        action_label: SharedString::from(gettext("Enable TV control")),
    }
}

/// Take the startup [`access_warning`] down, for a daemon that answers:
/// its liveliness arrived over the socket, so the user reaches it. The
/// startup probe can't tell that with no socket to try (a daemon not yet
/// up) and judges by group membership, which a user the daemon admits by
/// seat doesn't have. What the enroll action shows (its progress, its
/// result, its failure) stays.
pub(crate) fn clear_access_warning(app: &AppWindow) {
    let errors = app.global::<Errors>();
    let access = errors.get_access();
    if access.kind == "no-access" && access.tone == "warn" {
        errors.set_access(ErrorState::default());
    }
}

/// One service's part of a sidebar Reload.
struct ReloadOutcome {
    /// The service's state file by name (`tray.toml`), or the service's
    /// name when it didn't report a path.
    file: String,
    /// `None` when the GUI holds no client for the service.
    result: Option<tisvlay::Result<tisvlay::ReloadReport>>,
}

/// A state file's name from its service's reported path, else `fallback`.
fn file_label(path: tisvlay::Result<String>, fallback: String) -> String {
    path.ok()
        .and_then(|path| {
            std::path::Path::new(&path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or(fallback)
}

/// How a sidebar Reload reports.
#[derive(Debug, PartialEq, Eq)]
enum ReloadSummary {
    /// Nothing failed: a toast naming what changed.
    Toast(String),
    /// Something failed: the app-level banner.
    Banner { title: String, message: String },
}

/// Report a sidebar Reload at window level (see [`reload_summary`]). A
/// Reload with no failure clears an earlier failure's banner.
pub(crate) fn report_reload(app_weak: &slint::Weak<AppWindow>, outcomes: Vec<ReloadOutcome>) {
    for outcome in &outcomes {
        if let Some(Err(e)) = &outcome.result {
            warn!(error = %e, file = %outcome.file, "reload_config failed");
        }
    }
    let banner = match reload_summary(outcomes) {
        ReloadSummary::Toast(message) => {
            show_toast(app_weak.clone(), &message);
            ErrorState::default()
        }
        ReloadSummary::Banner { title, message } => ErrorState {
            kind: SharedString::default(),
            tone: SharedString::from("error"),
            title: SharedString::from(title),
            message: SharedString::from(message),
            action_label: SharedString::default(),
        },
    };
    on_ui(app_weak, move |app| {
        app.global::<Errors>().set_reload(banner);
    });
}

/// The toast naming the files that held an edit, or, when any failed,
/// the banner with each failure's report. A file the service couldn't
/// parse reads like a compiler error (see `tisvlay_runtime::fs::read_toml`),
/// so the reports stand on their own; the title names the files. A
/// service that isn't running has nothing to reload: skipped, not failed.
fn reload_summary(outcomes: Vec<ReloadOutcome>) -> ReloadSummary {
    let mut changed = Vec::new();
    let mut failed = Vec::new();
    for ReloadOutcome { file, result } in outcomes {
        match result {
            Some(Ok(report)) if report.changed => changed.push(file),
            Some(Err(tisvlay::Error::Rpc { message, .. })) => failed.push((file, message)),
            // Not running: nothing to reload, as the CLI reports it.
            Some(Err(tisvlay::Error::Unavailable { .. })) => {}
            Some(Err(e)) => failed.push((file, error_text(&e))),
            Some(Ok(_)) | None => {}
        }
    }
    if failed.is_empty() {
        return ReloadSummary::Toast(if changed.is_empty() {
            gettext("No changes on disk")
        } else {
            gettext("Reloaded: {0}").replace("{0}", &changed.join(", "))
        });
    }
    let files: Vec<&str> = failed.iter().map(|(file, _)| file.as_str()).collect();
    let title = gettext("Reload failed: {0}").replace("{0}", &files.join(", "));
    let message = failed
        .into_iter()
        .map(|(_, report)| report)
        .collect::<Vec<_>>()
        .join("\n\n");
    ReloadSummary::Banner { title, message }
}

/// Run an SDK call for the TV or profile `id` from the Slint model. The
/// model holds ids as strings, so they're parsed here, at the GUI's edge;
/// the SDK's error joins the GUI's `anyhow` chain.
pub(crate) async fn with_id<T, Fut>(id: &str, call: impl FnOnce(uuid::Uuid) -> Fut) -> Result<T>
where
    Fut: Future<Output = tisvlay::Result<T>>,
{
    let id = id
        .parse()
        .with_context(|| format!("invalid id '{id}' in the window's model"))?;
    Ok(call(id).await?)
}

/// An error with its cause chain (`outer: cause: …`), for the window's
/// error slots — the SDK keeps causes in `source()`, not in `Display`.
pub(crate) fn error_text(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// Spawn a fire-and-forget per-TV rpc. On failure, warn-log the
/// TV id + error under `log_label` and surface the error in the
/// TVs pane's inline-error slot under `title`. Only for callbacks
/// with exactly this error-report shape — sites that log extra
/// context (input id, toggle state) keep their own spawn.
fn spawn_tv_rpc(
    app_weak: &slint::Weak<AppWindow>,
    tv_id: String,
    log_label: &'static str,
    title: String,
    fut: impl Future<Output = Result<()>> + Send + 'static,
) {
    let app_weak = app_weak.clone();
    tokio::spawn(async move {
        if let Err(e) = fut.await {
            let msg = error_text(&*e);
            warn!(tv_id = %tv_id, error = %msg, "{log_label}");
            push_tvs_error(&app_weak, title, msg);
        }
    });
}

/// Scan the TVs model for the row with the given UUID.
fn find_tv_by_uuid(tvs: &ModelRc<TvViewModel>, uuid: &str) -> Option<TvViewModel> {
    (0..tvs.row_count()).find_map(|i| tvs.row_data(i).filter(|row| row.uuid.as_str() == uuid))
}

/// Read the currently-selected `(EditorKind, uuid)` from the Slint
/// `Profiles` global. Returns `None` when the selection is empty,
/// the kind sentinel is `None`, or the UUID can't be parsed —
/// callers treat all three as "no-op".
fn current_selection(app_weak: &slint::Weak<AppWindow>) -> Option<(EditorKind, uuid::Uuid)> {
    let app = app_weak.upgrade()?;
    let profiles = app.global::<Profiles>();
    let kind = EditorKind::from_slint(profiles.get_selected_kind())?;
    let uuid_str = profiles.get_selected_uuid();
    if uuid_str.is_empty() {
        return None;
    }
    uuid::Uuid::parse_str(&uuid_str).ok().map(|u| (kind, u))
}

/// A profile edit waiting its turn in an [`edit_queue`].
type EditJob = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;

/// A queue that runs the edits sent to it one at a time, in the order
/// they were sent. An edit writes its profile's whole body, built on the
/// body the edit before it cached: run at once, two edits build on the
/// same body and the later write drops the earlier one's field, and a
/// run of steps on one field reaches the service in any order. Must be
/// called inside the tokio runtime, which runs the queue's worker.
fn edit_queue() -> mpsc::UnboundedSender<EditJob> {
    let (edits, mut queued) = mpsc::unbounded_channel::<EditJob>();
    tokio::spawn(async move {
        while let Some(edit) = queued.recv().await {
            edit.await;
        }
    });
    edits
}

/// What a profile edit runs against: the editor cache, both clients, and
/// a queue of edits for each service, so an edit waiting on one service
/// holds up none for the other.
#[derive(Clone)]
struct ProfileEditCtx {
    editor: ProfileEditor,
    daemon: Arc<DaemonClient>,
    session: Arc<RwLock<Option<SessionClient>>>,
    system_edits: mpsc::UnboundedSender<EditJob>,
    user_edits: mpsc::UnboundedSender<EditJob>,
}

impl ProfileEditCtx {
    /// Queue `run` on the profile selected when the edit fired, to run
    /// off the UI thread once the edits queued before it for the same
    /// service are done. A failure is logged as `edit` and toasted
    /// through `failed`, a translated "…: {0}" format the error text
    /// fills.
    fn queue<Fut>(
        &self,
        app_weak: &slint::Weak<AppWindow>,
        edit: &'static str,
        failed: String,
        run: impl FnOnce(Self, EditorKind, uuid::Uuid) -> Fut,
    ) where
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        let Some((kind, uuid)) = current_selection(app_weak) else {
            return;
        };
        let task = run(self.clone(), kind, uuid);
        let app_weak = app_weak.clone();
        let edits = match kind {
            EditorKind::System => &self.system_edits,
            EditorKind::User => &self.user_edits,
        };
        let queued = edits.send(Box::pin(async move {
            if let Err(e) = task.await {
                warn!(edit, error = %e, "profile edit failed");
                show_toast(app_weak, &failed.replace("{0}", &error_text(&*e)));
            }
        }));
        if queued.is_err() {
            warn!(edit, "profile edit dropped: its queue has stopped");
        }
    }
}

/// Per-(tv_id, property) reconciler maps for ramping TV-state values.
/// User input dispatches through `volume.dispatch` / `backlight.dispatch`
/// before the daemon write; the refresh path observes every fetched
/// value through the same maps and pushes the gated `current()` into
/// the Slint model. Mid-ramp values that don't match the last
/// dispatch are dropped, so the slider thumb stays at user intent
/// during a TV transition. Symmetric with the tray's `Reconcilers`.
#[derive(Clone, Default, Debug)]
pub(crate) struct Reconcilers {
    pub(crate) volume: ReconcilerMap<String, u8>,
    pub(crate) backlight: ReconcilerMap<String, u8>,
    /// Woken when a level is let go after its write failed, for the
    /// watch loop to render: no event follows a write that changed
    /// nothing, and the row may hold the level that was never set.
    pub(crate) released: Arc<Notify>,
}

impl Reconcilers {
    /// Let go of the level a slider asked for in `levels`, once its
    /// write has failed. The level's gate opens only on a report of that
    /// level, and a write that failed has none coming: left shut, it
    /// would drop every level the TV reports afterward and keep the row
    /// at the one that was never set. The render asked for here puts the
    /// TV's own level back in the row, and the count sends the thumb
    /// back to a row the write never changed.
    fn level_write_failed(
        &self,
        levels: &ReconcilerMap<String, u8>,
        tv: &String,
        app_weak: &slint::Weak<AppWindow>,
    ) {
        levels.release(tv);
        self.released.notify_one();
        on_ui(app_weak, |app| {
            let daemon = app.global::<Daemon>();
            daemon.set_level_write_failures(daemon.get_level_write_failures().wrapping_add(1));
        });
    }

    /// Route every TV's volume + backlight in a freshly-fetched
    /// snapshot through the reconcilers' `observe` calls, mutating
    /// the snapshot in place so `push_snapshot` sees gated values.
    /// Called from worker threads BEFORE the
    /// `invoke_from_event_loop` push.
    pub(crate) fn reconcile(&self, snapshot: &mut StateSnapshot) {
        for tv in &mut snapshot.tvs {
            let uuid = tv.uuid.to_string();
            tv.volume = i32::from(self.volume.observe(&uuid, tv.volume.clamp(0, 100) as u8));
            tv.backlight = i32::from(
                self.backlight
                    .observe(&uuid, tv.backlight.clamp(0, 100) as u8),
            );
        }
    }
}

#[derive(Parser, Debug)]
#[command(name = "tisvlay-gui", version, about)]
struct Args {
    /// System daemon socket (default: $XDG_RUNTIME_DIR/tisvlay/zenoh.sock,
    /// falling back to the packaged /run/tisvlay/zenoh.sock, the only
    /// default when XDG_RUNTIME_DIR is unset).
    #[arg(long)]
    socket: Option<std::path::PathBuf>,

    /// Session-service user socket (default: $XDG_RUNTIME_DIR/tisvlay/
    /// session.sock; none when XDG_RUNTIME_DIR is unset). Missing socket
    /// hides user profiles.
    #[arg(long)]
    user_socket: Option<std::path::PathBuf>,

    /// Site chunk used in all key expressions.
    #[arg(long, default_value = "main")]
    site: String,
}

/// Sockets + site resolved from the CLI args once at startup — the
/// reconnect paths (state_watch) re-dial with the same endpoints.
#[derive(Debug)]
pub(crate) struct Endpoints {
    pub(crate) system_socket: std::path::PathBuf,
    /// `None` with no flag and no runtime directory: the window then
    /// runs without its session and tray clients.
    pub(crate) user_socket: Option<std::path::PathBuf>,
    pub(crate) site: String,
}

pub(crate) static ENDPOINTS: std::sync::OnceLock<Endpoints> = std::sync::OnceLock::new();

pub(crate) fn endpoints() -> &'static Endpoints {
    ENDPOINTS.get().expect("endpoints set in run()")
}

/// Process entry point. The `tisvlay-gui` binary's `main()` is a
/// thin shim that calls this; the GUI's own integration tests reach
/// the types and submodules behind this library crate directly.
pub fn run() -> Result<()> {
    tisvlay_runtime::logging::init(
        "tisvlay-gui",
        &["tisvlay_gui=info", "zbus=warn", "slint=warn"],
        &[],
    )?;

    // Localization: one `tisvlay-gui` gettext catalog serves Slint's
    // `@tr()` and our Rust-side `gettextrs::gettext()` calls, which read
    // the process's default domain. Only English ships: every `@tr("…")`
    // and `gettext("…")` returns the literal without a matching catalog.
    init_translations();
    if let Err(e) = gettextrs::textdomain(GETTEXT_DOMAIN) {
        warn!(%e, "couldn't select the gettext domain; strings stay untranslated");
    }

    let args = Args::parse();
    let _ = ENDPOINTS.set(Endpoints {
        system_socket: args
            .socket
            .clone()
            .unwrap_or_else(tisvlay_protocol::bootstrap::default_connect_socket_path),
        user_socket: args
            .user_socket
            .clone()
            .or_else(tisvlay_protocol::bootstrap::default_session_socket_path),
        site: args.site,
    });
    info!("tisvlay-gui starting");

    // Slint's event loop owns the main thread once `run()` is called.
    // A multi-thread tokio runtime backs all the async work; spawned tasks
    // live on its worker threads. We hold an `_enter` guard on the main
    // thread so any `tokio::spawn` invoked from a Slint callback finds
    // a runtime via `Handle::current()`.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("Failed to build tokio runtime")?;
    let _enter = rt.enter();

    // Register the D-Bus interfaces and claim the app ID
    // on the user bus atomically *before* the Slint window is
    // created. The atomic order (interfaces first, then name) is
    // critical for KDE's KIO launcher path: KIO sends an Activate
    // call to the well-known name during cold-spawn auto-
    // activation; if the interfaces aren't registered when we
    // claim the name, zbus drops the queued call and the
    // launcher times out at 25 s — "Did not receive a reply" /
    // "Remote peer disconnected". See try_claim_and_serve's
    // docstring for the full rationale.
    //
    // A second tisvlay-gui process discovers the name is taken,
    // proxies `org.freedesktop.Application.Activate` to us, and
    // exits — no duplicate window flash.
    let gui_config_path = couch::default_config_path();
    let (claim, activation) =
        rt.block_on(dbus::try_claim_and_serve(Some(gui_config_path.clone())))?;
    let gui_dbus = match claim {
        dbus::ClaimResult::Primary(connection) => connection,
        dbus::ClaimResult::Proxied => {
            info!("tisvlay-gui shutting down (handed off to existing instance)");
            return Ok(());
        }
    };

    // Couch mode: the GUI's own preference file, read before the window
    // exists since it decides how the window opens, and only by the
    // instance that keeps the window (reading sets an unreadable file
    // aside).
    let couch_prefs = couch::load(&gui_config_path);
    let couch_override = std::env::var(couch::ENV_OVERRIDE).ok();
    let session_signals = couch::SessionSignals::from_env();
    let couch_active = couch::active(
        couch_prefs.mode,
        couch_override.as_deref(),
        &session_signals,
    );
    info!(
        couch = couch_active,
        mode = couch_prefs.mode.as_str(),
        "couch mode decided"
    );

    // Initialize Slint's backend explicitly so `set_xdg_app_id`
    // below has a backend to register the app-id against — its
    // lazy-init factory returns `PlatformError::NoPlatform`,
    // which surfaces as an error if any caller hits the lazy
    // path. Also installs a window-attributes hook so the cold-
    // spawn `activation-token` captured by the Activate handler
    // is plumbed into `WindowAttributes::with_activation_token`
    // at AppWindow::new() time; winit then issues the xdg-
    // activation-v1 activate request on first surface map,
    // completing the launcher's startup-notification handshake.
    // See docs/kde/gui-application-activation.md for the full
    // cold-spawn vs re-activation dispatch design.
    let cold_spawn_token = activation.cold_spawn_token.clone();
    slint::BackendSelector::new()
        .with_winit_window_attributes_hook(move |attrs| {
            use slint::winit_030::winit::platform::startup_notify::WindowAttributesExtStartupNotify;
            use slint::winit_030::winit::window::ActivationToken;
            let token = cold_spawn_token.lock().ok().and_then(|mut g| g.take());
            if let Some(token) = token {
                info!(
                    token_len = token.len(),
                    "Applying cold-spawn activation-token to window attributes"
                );
                attrs.with_activation_token(ActivationToken::from_raw(token))
            } else {
                attrs
            }
        })
        .select()
        .context("Failed to initialize Slint backend")?;
    // `.select()` above auto-starts Slint's in-process MCP server when
    // the binary is built with `--features slint/mcp` and `SLINT_MCP_PORT`
    // is set (dev-only; inert otherwise). See `.claude/slint.md`.

    // Set the Wayland app_id / X11 WM_CLASS to match the .desktop
    // entry's `StartupWMClass`, the app ID. This lets KWin /
    // GNOME Shell associate the live window with the launcher
    // entry — correct taskbar icon, task-grouping, and (combined
    // with `SingleMainWindow=true` in the .desktop) the taskbar /
    // app menu / KRunner can raise the existing window when the
    // user re-launches without going through our D-Bus Activate
    // handler. Must be called before the AppWindow is shown: winit
    // reads the app id when it builds the first window.
    slint::set_xdg_app_id(dbus::GUI_BUS_NAME).context("Failed to set Wayland app_id")?;

    let app = AppWindow::new()?;

    // Wire the live AppWindow into the activation handle so the
    // D-Bus Activate handler (running on a zbus worker task) can
    // post a `winit::Window::request_user_attention` via
    // `slint::invoke_from_event_loop` for re-activation pulses.
    // OnceLock::set fails if already populated — should never
    // happen since `run()` is only invoked once per process, but
    // we don't unwrap to stay defensive.
    let _ = activation.window.set(app.as_weak());

    load_icons(&app);

    // Clipboard plumbing for the LabeledRow CopyBtn. Slint exposes
    // `Platform::set_clipboard_text` for backends but no app-facing
    // helper, so we route the Slint-side `Clipboard.copy(value)`
    // callback through `wl-clipboard-rs`. Wayland-only by design.
    // Failures (X11/SSH session, sandbox without wl-data-control)
    // log a warning — the button appears to do nothing rather than
    // panicking, same UX as before.
    let clipboard = app.global::<Clipboard>();
    {
        let app_weak = app.as_weak();
        clipboard.on_copy(move |value, label| {
            use wl_clipboard_rs::copy::{MimeType, Options, Source};
            let source = Source::Bytes(value.as_bytes().to_vec().into_boxed_slice());
            if let Err(e) = Options::new().copy(source, MimeType::Text) {
                warn!(error = %e, "clipboard write failed");
                return;
            }
            // Empty label → the older generic copy toast; non-empty
            // → the noun-specific form. Two distinct gettext keys so
            // translators see full sentences for both shapes.
            let message = if label.is_empty() {
                gettext("Copied to clipboard.")
            } else {
                gettext("Copied {0}.").replace("{0}", &label)
            };
            show_toast(app_weak.clone(), &message);
        });
    }

    // About-pane wiring: GUI version (compile-time) + the three
    // top-row callbacks (View source / Report issue / Copy diagnostic).
    // The COMPONENTS array is pushed lazily once the daemon/session
    // versions are known — see `push_about_components` below.
    app.set_gui_version(GUI_VERSION.into());
    // No client has looked for its service yet.
    app.set_about_components(ModelRc::new(VecModel::from(make_about_components(
        &endpoints().site,
        (Presence::Unknown, None),
        (Presence::Unknown, None),
        (Presence::Unknown, None),
        None,
    ))));
    app.on_view_notices_clicked(|| {
        if let Err(e) = open_notices_html() {
            warn!(error = %e, "open notices HTML failed");
        }
    });
    app.on_view_source_clicked(|| {
        if let Err(e) = webbrowser::open(REPO_URL) {
            warn!(error = %e, url = REPO_URL, "open browser failed");
        }
    });
    app.on_view_release_clicked(|| {
        let url = format!("{REPO_URL}/releases/tag/v{GUI_VERSION}");
        if let Err(e) = webbrowser::open(&url) {
            warn!(error = %e, %url, "open browser failed");
        }
    });
    app.on_report_issue_clicked(|| {
        let url = format!("{REPO_URL}/issues");
        if let Err(e) = webbrowser::open(&url) {
            warn!(error = %e, %url, "open browser failed");
        }
    });
    let supported_vendors_cache: SupportedVendorsCache =
        Arc::new(std::sync::RwLock::new(Vec::new()));
    {
        let app_weak = app.as_weak();
        // The zenoh stack has sockets, not buses: the diagnostic blob's
        // runtime.bus reads "system" for the packaged daemon socket and
        // "user" for a per-user dev one, the triage split it exists for.
        let user_bus = endpoints().system_socket
            != std::path::Path::new(tisvlay_protocol::bootstrap::SYSTEM_SOCKET_PATH);
        let vendors = supported_vendors_cache.clone();
        app.on_copy_diagnostic_clicked(move || {
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            let blob = build_diagnostic_blob(&app, user_bus, &vendors);
            // Route through the shared Clipboard.copy chokepoint so
            // the success toast fires via the same path every other
            // CopyBtn uses.
            app.global::<Clipboard>().invoke_copy(
                SharedString::from(blob),
                SharedString::from(gettext("diagnostic info")),
            );
        });
    }
    // `on_open_config_folder` is wired below, after the user-bus
    // connection has been built — it needs a live zbus::Connection
    // for `org.freedesktop.FileManager1.ShowItems`.

    // Build clients eagerly (synchronously, via block_on) so callbacks
    // can capture them at registration time. This briefly blocks the
    // main thread before `app.run()`, which is fine — these are local
    // bus connection setups, not external I/O.
    let (daemon, session, tray) = rt.block_on(async move {
        let endpoints = endpoints();
        info!(socket = %endpoints.system_socket.display(), site = %endpoints.site, "Connecting to daemon");
        let daemon = DaemonClient::connect(&endpoints.system_socket, &endpoints.site)
            .await
            .context("Failed to create daemon client")?;
        let daemon = Arc::new(daemon);

        // Built whether or not the services are up: the link dials in
        // the background and liveliness events drive availability, so no
        // start order is assumed (root parity via
        // NameOwnerChanged-equivalent). A connect fails only when the
        // client itself can't be set up, and with no user socket there is
        // nothing to connect to. Either way the window runs without the
        // client to the end, looking as it does with the service stopped:
        // the log is what tells them apart.
        let (session, tray) = match &endpoints.user_socket {
            Some(user_socket) => (
                SessionClient::connect(user_socket, &endpoints.site)
                    .await
                    .inspect_err(|error| {
                        warn!(
                            error = %error_text(error),
                            socket = %user_socket.display(),
                            "no session client for this run"
                        );
                    })
                    .ok(),
                TrayClient::connect(user_socket, &endpoints.site)
                    .await
                    .inspect_err(|error| {
                        warn!(
                            error = %error_text(error),
                            socket = %user_socket.display(),
                            "no tray client for this run"
                        );
                    })
                    .ok(),
            ),
            None => {
                warn!(
                    "no user socket: XDG_RUNTIME_DIR isn't set and --user-socket wasn't passed; \
                     no session or tray client for this run"
                );
                (None, None)
            }
        };
        let session: Arc<RwLock<Option<SessionClient>>> = Arc::new(RwLock::new(session));
        let tray: Arc<RwLock<Option<TrayClient>>> = Arc::new(RwLock::new(tray));

        anyhow::Ok((daemon, session, tray))
    })?;

    // Wire the per-row "reveal config in file manager" callback now
    // that we have a live user-bus connection. `gui_dbus` is the
    // GUI's own service registration; reusing its `Connection` for
    // method calls is supported by zbus (the connection multiplexes
    // server + client roles). Failure to launch the file manager
    // logs a warning and is otherwise silent.
    {
        let conn = gui_dbus.clone();
        app.on_open_config_folder(move |path| {
            if path.is_empty() {
                return;
            }
            let conn = conn.clone();
            let path = std::path::PathBuf::from(path.as_str());
            tokio::spawn(async move {
                if let Err(e) = file_manager::reveal(&conn, &path).await {
                    warn!(error = %e, path = %path.display(), "open config folder failed");
                }
            });
        });
    }

    // Per-(tv_id, property) reconcilers shared across the user-input
    // dispatch path (Slint callback → coalescer.apply → reconciler
    // .dispatch → daemon write) and the daemon-refresh path
    // (state watcher → fetch → reconciler.observe → Slint model).
    let reconcilers = Reconcilers::default();

    // Source-of-truth for the wizard's discovery list. Slint sees
    // a derived `[WizardDiscoveredTv]` model; Rust reads
    // `vendor_data` and other map-typed columns from this.
    let wizard_entries: WizardEntries = Arc::new(parking_lot::Mutex::new(Vec::new()));

    // Generation counter for in-flight pair / re-pair tasks. Bumped
    // by `reset_wizard`; captured by each spawned pair-flow task at
    // start. Callbacks no-op when the live counter no longer matches
    // the captured one — stops a late `PairingProgress` event from
    // a cancelled session from bleeding into a freshly-reopened
    // wizard. See `wizard::WizardGen`.
    let wizard_gen: WizardGen = Arc::new(std::sync::atomic::AtomicU64::new(0));

    // Cancel handle for the wizard's streaming discovery task. The
    // request_pair handler installs a fresh oneshot::Sender here
    // before spawning `run_wizard_discovery`; cancel paths
    // (`reset_wizard`, step 1→2 transition) take it and signal so
    // the daemon-side session stops promptly.
    let wizard_cancel: WizardDiscoveryCancel = Arc::new(parking_lot::Mutex::new(None));

    // Cancel handle for the wizard's manual-entry MAC enrichment
    // task. Same shape as `wizard_cancel` but distinct so the
    // streaming-discovery and one-shot-probe lifecycles can't
    // collide. The manual-add handler installs a sender right
    // before spawning the enrichment task; `reset_wizard` cancels.
    let wizard_manual_lookup_cancel: WizardManualLookupCancel =
        Arc::new(parking_lot::Mutex::new(None));

    // Profiles-pane editor state. Owns the three-layer body cache +
    // per-kind generation counters for stale-callback protection.
    // Shared between the state-watcher (refresh on
    // `*ProfileChanged` / `*Added` / `*Removed`) and the Slint
    // callback handlers (`select`, plus the dispatch helpers wired
    // in a follow-up commit).
    let editor: ProfileEditor = new_editor();

    // Single choke point for pane navigation (sidebar, click-throughs,
    // Alt+Left/Right, mouse back/forward). Wired before the callbacks so
    // the click-throughs can record into its history.
    let nav = nav::wire(&app, daemon.clone(), session.clone(), editor.clone());

    // Wire callbacks before the event loop starts so they're ready when
    // the user interacts with controls.
    register_callbacks(
        &app,
        daemon.clone(),
        session.clone(),
        tray.clone(),
        reconcilers.clone(),
        wizard_entries,
        wizard_gen,
        wizard_cancel,
        wizard_manual_lookup_cancel,
        editor.clone(),
        &nav,
    );

    // Background reconciler: re-renders the view from the clients' mirrors
    // after every burst of state events.
    let app_weak = app.as_weak();
    tokio::spawn(state_watch::watch(
        daemon,
        session,
        tray,
        reconcilers,
        app_weak,
        supported_vendors_cache,
        editor,
    ));

    // Background watcher for the user's DE-chosen accent color via
    // xdg-desktop-portal. Failures (no portal, no preference) leave
    // `Theme.accent` at its hardcoded default — this just upgrades
    // the experience when it can.
    tokio::spawn(watch_accent_color(app.as_weak()));
    fonts::resolve_monospace(app.as_weak());

    keys::bind_key_router(&app);
    // Escape on the sidebar with nothing to go back to, in couch mode:
    // the window closes and the process ends, as Bigscreen's apps do.
    app.global::<Nav>().on_close(|| {
        if let Err(e) = slint::quit_event_loop() {
            warn!(error = %e, "close requested with no event loop");
        }
    });

    // Couch mode's window side. The `Couch` global carries the decision
    // and the preference to the panes; the Settings pane's edits come
    // back through its callbacks and are saved and applied at once.
    // The scale is relative: every compositor scale event is multiplied
    // by the preference and re-dispatched, and the window's first size
    // puts it on for the scale the window was created with, which
    // bypasses the hook. The raw value is kept for later changes, and
    // read from the live window once there is one.
    let compositor_scale = std::rc::Rc::new(std::cell::Cell::new(1.0f32));
    // The file is hand-editable: its scale is held to the Settings
    // control's bounds.
    let couch_prefs = {
        let couch = app.global::<Couch>();
        couch_prefs.sanitized(couch.get_scale_min_percent(), couch.get_scale_max_percent())
    };
    debug!(scale = couch_prefs.scale, "couch scale");
    let prefs = std::rc::Rc::new(std::cell::Cell::new(couch_prefs));
    // One writer, so a held arrow's run of scale changes lands in order
    // and the exit below can wait for the last one.
    let writer = std::rc::Rc::new(couch::PrefsWriter::spawn(gui_config_path, couch_prefs));
    {
        let couch = app.global::<Couch>();
        couch.set_active(couch_active);
        couch.set_mode(couch_prefs.mode.as_str().into());
        couch.set_scale_percent((couch_prefs.scale * 100.0).round() as i32);

        let app_weak = app.as_weak();
        let prefs_for_mode = prefs.clone();
        let writer_for_mode = writer.clone();
        let scale_for_mode = compositor_scale.clone();
        let signals = session_signals;
        let env_override = couch_override;
        couch.on_mode_changed(move |text: SharedString| {
            let Some(mode) = couch::CouchMode::parse(text.as_str()) else {
                return;
            };
            let mut current = prefs_for_mode.get();
            current.mode = mode;
            prefs_for_mode.set(current);
            writer_for_mode.send(current);
            if let Some(app) = app_weak.upgrade() {
                let active = couch::active(mode, env_override.as_deref(), &signals);
                let couch = app.global::<Couch>();
                couch.set_mode(mode.as_str().into());
                couch.set_active(active);
                apply_scale(
                    &app,
                    compositor_scale_now(&app, &scale_for_mode),
                    active.then_some(current.scale),
                );
            }
        });

        let app_weak = app.as_weak();
        let scale_for_pref = compositor_scale.clone();
        let writer_for_pref = writer.clone();
        couch.on_scale_changed(move |percent| {
            let mut current = prefs.get();
            current.scale = percent as f32 / 100.0;
            prefs.set(current);
            writer_for_pref.send(current);
            if let Some(app) = app_weak.upgrade() {
                let couch = app.global::<Couch>();
                couch.set_scale_percent(percent);
                apply_scale(
                    &app,
                    compositor_scale_now(&app, &scale_for_pref),
                    couch.get_active().then_some(current.scale),
                );
            }
        });
    }

    // Mouse back/forward buttons → history navigation, handled at the
    // winit layer so the side buttons work anywhere in the window
    // without a full-window TouchArea swallowing clicks. The handles
    // gate on `nav-enabled`, so the buttons stay inert behind the
    // pairing wizard, matching the Alt+Left/Right FocusScope. The same
    // hook sees the compositor's scale events for couch mode's relative
    // scale.
    {
        use slint::winit_030::winit::event::{ElementState, MouseButton, WindowEvent};
        use slint::winit_030::{EventResult, WinitWindowAccessor};

        let app_weak = app.as_weak();
        let back = nav.back.clone();
        let forward = nav.forward.clone();
        app.window()
            .on_winit_window_event(move |_window, event| match event {
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button,
                    ..
                } => {
                    if let Some(app) = app_weak.upgrade() {
                        match button {
                            MouseButton::Back => back(&app),
                            MouseButton::Forward => forward(&app),
                            _ => {}
                        }
                    }
                    EventResult::Propagate
                }
                WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                    compositor_scale.set(*scale_factor as f32);
                    match app_weak.upgrade() {
                        Some(app) if app.global::<Couch>().get_active() => {
                            let couch = app.global::<Couch>();
                            let factor = couch.get_scale_percent() as f32 / 100.0;
                            apply_scale(&app, compositor_scale.get(), Some(factor));
                            EventResult::PreventDefault
                        }
                        _ => EventResult::Propagate,
                    }
                }
                // Slint creates the window when the loop starts and
                // sets its scale straight from winit, past this hook, so
                // the first size is where couch mode's scale goes on
                // top; a compositor that then sends a scale event of its
                // own (Wayland) takes the arm above as well. Idempotent:
                // a later resize finds the scale in place.
                WindowEvent::Resized(_) => {
                    if let Some(app) = app_weak.upgrade()
                        && app.global::<Couch>().get_active()
                    {
                        // The hook's `window` is Slint's, whose scale is
                        // the one already applied: the compositor's own
                        // comes from the winit window underneath.
                        let compositor = compositor_scale_now(&app, &compositor_scale);
                        let factor = app.global::<Couch>().get_scale_percent() as f32 / 100.0;
                        let wanted = couch::window_scale(compositor, Some(factor));
                        if couch::scale_is_stale(app.window().scale_factor(), wanted) {
                            apply_scale(&app, compositor, Some(factor));
                        }
                    }
                    EventResult::Propagate
                }
                // A key the backend would drop (a gamepad's Share, L2 or
                // Square; a CEC remote's Exit or Info): dispatch the key it
                // means instead.
                WindowEvent::KeyboardInput { event, .. }
                    if !event.repeat && keys::remap_dropped_key(&event.logical_key).is_some() =>
                {
                    if let Some(app) = app_weak.upgrade()
                        && let Some(key) = keys::remap_dropped_key(&event.logical_key)
                    {
                        let text: SharedString = key.into();
                        if event.state == ElementState::Pressed {
                            watch_focus_after(&app);
                            app.window()
                                .dispatch_event(slint::platform::WindowEvent::KeyPressed { text });
                        } else {
                            app.window()
                                .dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
                        }
                    }
                    EventResult::PreventDefault
                }
                // A navigation key with nothing focused reaches no
                // handler; check after the dispatch and restore focus.
                WindowEvent::KeyboardInput { event, .. }
                    if event.state == ElementState::Pressed
                        && !event.repeat
                        && is_navigation_key(&event.logical_key) =>
                {
                    if let Some(app) = app_weak.upgrade() {
                        watch_focus_after(&app);
                    }
                    EventResult::Propagate
                }
                _ => EventResult::Propagate,
            });
    }

    // Open maximized in couch mode, with focus on the active sidebar
    // item so the ring shows from the first frame. The scale goes on
    // once the window exists (the hook's `Resized` arm): there is none
    // before the loop runs, and a scale set now would be replaced by
    // the compositor's at creation.
    if couch_active {
        app.window().set_maximized(true);
    }
    app.show()?;
    if couch_active {
        app.invoke_focus_active_sidebar_item();
    }

    // Slint event loop blocks the main thread; tokio workers keep
    // driving tasks. `rt` drops at end of `main`, aborting any
    // remaining tasks.
    app.run()?;

    // The window has closed: give the name back before the flush below,
    // so a launch meanwhile starts a window of its own instead of being
    // handed to one that is gone.
    rt.block_on(dbus::release_name(&gui_dbus));

    // A preference changed just before the window closed may still be
    // on its way to the disk: wait for the writer to reach the last
    // change, briefly.
    if !rt.block_on(writer.flush(std::time::Duration::from_secs(2))) {
        warn!("couch preference write didn't finish before exit");
    }

    info!("tisvlay-gui shutting down");
    Ok(())
}

/// Resolve the window's icons against the desktop's icon theme and set
/// them on the window: the sidebar's, the action glyphs', the marks for a
/// TV's automation and the clipboard's. Apart from the window's start so
/// that what draws the window without starting it (the screenshots' tool,
/// the tests) loads the same.
pub fn load_icons(app: &AppWindow) {
    // Resolve sidebar icons against the user's freedesktop icon
    // theme. Mirrors the tray's approach: by-name lookup with theme
    // cascade + hicolor fallback, so the sidebar feels native on
    // Breeze / Adwaita / Yaru / etc. without us shipping our own
    // glyphs. The sidebar is all symbolic (see icon_theme); only the
    // About-pane app logo stays colored for identity. Missing names
    // render as empty (Slint draws nothing for an empty image source);
    // the label still shows.
    app.set_tvs_icon(load_symbolic_icon(&[
        "video-television",
        "video-display",
        "tv",
    ]));
    app.set_profiles_icon(load_symbolic_icon(&[
        "system-user-list",
        "preferences-desktop-user",
        "system-users",
    ]));
    app.set_settings_icon(load_symbolic_icon(&[
        "configure",
        "settings-configure",
        "preferences-system",
    ]));
    app.set_about_icon(load_symbolic_icon(&["help-about", "dialog-information"]));
    // App-identity logo for the About pane header. Matches the
    // `.desktop` entry's `Icon=video-display` and the tray's
    // connected-state icon, so the launcher entry / tray / About
    // header all read as the same app visually.
    app.set_app_logo(load_color_icon(&["video-display"]));

    // Action-glyph icons resolved from the user's freedesktop theme
    // and pushed onto the `Icons` global for any pane to reach.
    let icons = app.global::<Icons>();
    icons.set_shutdown(load_symbolic_icon(&["system-shutdown"]));
    icons.set_edit(load_symbolic_icon(&["document-edit", "edit"]));
    // `dialog-ok-apply` is the Breeze/Adwaita name for the
    // checkmark used as a "commit" affordance; `dialog-ok` is the
    // older fallback. `window-close` is the most reliable X glyph
    // across themes (`dialog-cancel` exists but is sometimes a
    // colored stop-sign which reads as destructive).
    icons.set_save(load_symbolic_icon(&["dialog-ok-apply", "dialog-ok"]));
    icons.set_cancel(load_symbolic_icon(&["window-close", "dialog-cancel"]));
    // Folder-open glyph for the About-pane "reveal config in file
    // manager" buttons. `document-open-folder` is the Breeze name;
    // `folder-open` is the Adwaita / hicolor fallback.
    icons.set_folder_open(load_symbolic_icon(&["document-open-folder", "folder-open"]));
    // Reload glyph for the sidebar's "Reload daemon config" button.
    // `view-refresh` is the canonical freedesktop name (per the icon
    // naming spec) and is present in every shipped theme. Same icon
    // the Tray uses for its reload-config affordance.
    icons.set_reload(load_symbolic_icon(&["view-refresh"]));
    // `edit-copy` is the canonical freedesktop name for the
    // duplicate / copy glyph; `Clipboard.copy-icon` carries the
    // same image but is wired to the clipboard-write callback. The
    // `Icons.copy` slot here is for "duplicate this thing"
    // affordances that don't touch the clipboard.
    icons.set_copy(load_symbolic_icon(&["edit-copy"]));
    // Delete: the action-verb `edit-delete` glyph.
    icons.set_delete(load_symbolic_icon(&["edit-delete"]));
    // Profile-identity tiles. `im-user` / `system-users` are the
    // freedesktop names the tray uses for its user / system profile
    // submenus; `avatar-default` covers Adwaita / Yaru, which drop
    // `im-user`. Pairing the GUI tile with the same glyph keeps the
    // cross-surface affordance consistent.
    icons.set_im_user(load_symbolic_icon(&["im-user", "avatar-default"]));
    icons.set_system_users(load_symbolic_icon(&["system-users"]));
    // Contextual-help "i" glyph for the help toggletip. Lead with the
    // name KDE's own help button uses; `dialog-information` is a
    // busier, different glyph kept only as a last-resort fallback.
    icons.set_info(load_symbolic_icon(&[
        "help-contextual",
        "documentinfo",
        "dialog-information",
    ]));
    // External-link glyph for URL-launching UriBtns (About pane).
    icons.set_open_link(load_symbolic_icon(&[
        "open-link",
        "external-link",
        "emblem-symbolic-link",
        "internet-web-browser",
        "applications-internet",
    ]));
    // TV-remote glyph for the profile editor's restore-input toggle.
    // `input-tvremote` is the Breeze name; `tv` / `video-display` cover
    // Adwaita / Yaru, which ship neither tvremote name.
    icons.set_restore_input(load_symbolic_icon(&[
        "input-tvremote",
        "tv",
        "video-display",
    ]));
    // Network connect/disconnect glyphs for the profile editor's
    // stream gate toggle: the connected glyph marks the ungated
    // (fires-while-armed) state, the disconnected glyph the gated
    // (suppressed) state. `network-connect` / `network-disconnect` are
    // the Breeze names; the `network-wired` pair covers Adwaita / Yaru.
    icons.set_stream_gate_on(load_symbolic_icon(&["network-connect", "network-wired"]));
    // How a TV's automation stands: the marks the tray draws, from the
    // table the tray draws them from, each already in its color.
    icons.set_automation_automated(load_mark(Mark::Automated));
    icons.set_automation_paused(load_mark(Mark::Paused));
    icons.set_automation_unreachable(load_mark(Mark::Unreachable));
    icons.set_automation_unresponsive(load_mark(Mark::Unresponsive));
    icons.set_automation_unmanaged(load_mark(Mark::Unmanaged));
    icons.set_stream_gate_off(load_symbolic_icon(&[
        "network-disconnect",
        "network-wired-disconnected",
    ]));
    // Back from a detail to its list, where a pane shows one column.
    // `go-previous` is the freedesktop name; `draw-arrow-back` is
    // Breeze's own arrow.
    icons.set_back(load_symbolic_icon(&["go-previous", "draw-arrow-back"]));
    app.global::<Clipboard>()
        .set_copy_icon(load_symbolic_icon(&["edit-copy"]));
}

/// Note the shell's key count now and, once the key about to be
/// dispatched has run, restore focus if the shell never saw it.
fn watch_focus_after(app: &AppWindow) {
    let seen = keys::key_seen(app);
    let weak = app.as_weak();
    slint::Timer::single_shot(std::time::Duration::ZERO, move || {
        if let Some(app) = weak.upgrade()
            && keys::recover_if_unhandled(&app, seen)
        {
            info!("focus was lost; restored to its column");
        }
    });
}

/// The keys a remote navigates with, whose arrival with no focus means
/// focus was lost.
fn is_navigation_key(key: &slint::winit_030::winit::keyboard::Key) -> bool {
    use slint::winit_030::winit::keyboard::{Key, NamedKey};
    matches!(
        key,
        Key::Named(
            NamedKey::ArrowUp
                | NamedKey::ArrowDown
                | NamedKey::ArrowLeft
                | NamedKey::ArrowRight
                | NamedKey::Tab
                | NamedKey::Enter
                | NamedKey::Escape
        )
    )
}

/// The compositor's own scale for the window: what winit reports once
/// the window exists (Slint creates it when the event loop starts),
/// else the last scale event seen.
fn compositor_scale_now(app: &AppWindow, last: &std::cell::Cell<f32>) -> f32 {
    use slint::winit_030::WinitWindowAccessor;
    if let Some(scale) = app.window().with_winit_window(|w| w.scale_factor() as f32) {
        last.set(scale);
    }
    last.get()
}

/// Set the window's scale to the compositor's times couch mode's
/// factor, or back to the compositor's own when the factor is `None`.
fn apply_scale(app: &AppWindow, compositor: f32, factor: Option<f32>) {
    let scale_factor = couch::window_scale(compositor, factor);
    app.window()
        .dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor });
}

#[expect(
    clippy::too_many_arguments,
    reason = "an entry point taking each handle and channel it owns; a struct would only rename the list"
)]
fn register_callbacks(
    app: &AppWindow,
    daemon: Arc<DaemonClient>,
    session: Arc<RwLock<Option<SessionClient>>>,
    tray: Arc<RwLock<Option<TrayClient>>>,
    reconcilers: Reconcilers,
    wizard_entries: WizardEntries,
    wizard_gen: WizardGen,
    wizard_cancel: WizardDiscoveryCancel,
    wizard_manual_lookup_cancel: WizardManualLookupCancel,
    editor: ProfileEditor,
    nav: &nav::NavHandles,
) {
    // Slint global handles. Bound once for the registration phase;
    // closures captured by `move` re-acquire from the upgraded
    // `AppWindow` (the global proxy borrows from the window and
    // can't outlive the function scope).
    let daemon_global = app.global::<Daemon>();
    let wizard = app.global::<PairingWizard>();
    let edit_pane = app.global::<EditPane>();
    let errors_global = app.global::<Errors>();
    // App-level access banner. When the user can't reach the daemon
    // socket the resilient link never connects (the socket is 0660,
    // `tisvlay` group + daemon-applied ACLs), so the window would
    // otherwise sit empty with no explanation. `has_access` is a cheap
    // nonblocking connect probe — a seat-granted console user reads as
    // having access, so the banner never nags a working setup. With no
    // socket to probe it judges by group membership, so the render takes
    // the warning down once the daemon answers. The enroll blocks on the
    // polkit prompt, so it runs off the UI thread and posts its outcome
    // back.
    {
        use tisvlay_runtime::access;
        let socket = endpoints().system_socket.clone();
        if !access::has_access(&socket) {
            errors_global.set_access(access_warning());
        }
        let app_weak = app.as_weak();
        errors_global.on_access_action(move || {
            // Progress copy while the polkit dialog is up.
            if let Some(app) = app_weak.upgrade() {
                app.global::<Errors>().set_access(ErrorState {
                    kind: SharedString::from("no-access"),
                    tone: SharedString::from("info"),
                    title: SharedString::from(gettext("Requesting access…")),
                    message: SharedString::from(gettext(
                        "Authenticate as an administrator in the dialog.",
                    )),
                    action_label: SharedString::default(),
                });
            }
            let app_weak = app_weak.clone();
            let socket = socket.clone();
            std::thread::spawn(move || {
                let outcome = access::enable_access(&socket);
                on_ui(&app_weak, move |app| {
                    let errors = app.global::<Errors>();
                    match outcome {
                        Ok(_) => errors.set_access(ErrorState {
                            kind: SharedString::default(),
                            tone: SharedString::from("success"),
                            title: SharedString::from(gettext("Access granted")),
                            message: SharedString::from(gettext(
                                "Log out and back in to finish — a reboot is the most reliable, since the session manager can keep the old groups across a logout.",
                            )),
                            action_label: SharedString::default(),
                        }),
                        Err(e) => errors.set_access(ErrorState {
                            kind: SharedString::from("no-access"),
                            tone: SharedString::from("error"),
                            title: SharedString::from(gettext("Couldn't enable access")),
                            message: SharedString::from(
                                gettext("Access wasn't granted: {0}")
                                    .replace("{0}", &error_text(&*e)),
                            ),
                            action_label: SharedString::from(gettext("Try again")),
                        }),
                    }
                });
            });
        });
    }

    // Profiles-pane callback surface. `select` primes the per-kind
    // editor model from the daemon/session-side body cache; the
    // value-edited / reset-field / reset-all / rename-selected
    // callbacks route through the per-kind dispatch helpers in
    // `profiles.rs`. `confirm-*` runs the catalog-mutating call,
    // then auto-selects the new UUID after eager-fetching its
    // body. `open-tv` / `open-profile-by-uuid` flip
    // `AppWindow.active-pane` to drive cross-pane navigation.
    let profiles_global = app.global::<Profiles>();
    {
        let d = daemon.clone();
        let s = session.clone();
        let ed = editor.clone();
        let app_weak = app.as_weak();
        profiles_global.on_select(move |kind, uuid_str| {
            let Some(editor_kind) = EditorKind::from_slint(kind) else {
                return;
            };
            let Ok(uuid) = uuid::Uuid::parse_str(&uuid_str) else {
                warn!(uuid = %uuid_str, "Profiles.select: malformed UUID, ignoring");
                return;
            };
            let d = d.clone();
            let s = s.clone();
            let ed = ed.clone();
            let app_weak = app_weak.clone();
            tokio::spawn(async move {
                profiles::select(ed, d, s, app_weak, editor_kind, uuid).await;
            });
        });
    }

    // confirm-create: create the new profile, eager-fetch its body,
    // then auto-select. The catalog-list refresh is handled by the
    // `*ProfileAdded` signal handler upstream of this; we only own
    // the auto-select side. Failures route to a toast — transient,
    // user can retry from the same dialog.
    {
        let d = daemon.clone();
        let s = session.clone();
        let ed = editor.clone();
        let app_weak = app.as_weak();
        profiles_global.on_confirm_create(move |kind, name| {
            let Some(editor_kind) = EditorKind::from_slint(kind) else {
                return;
            };
            let d = d.clone();
            let s = s.clone();
            let ed = ed.clone();
            let app_weak = app_weak.clone();
            let name = name.to_string();
            tokio::spawn(async move {
                let result: Result<uuid::Uuid> = async {
                    Ok(match editor_kind {
                        EditorKind::System => d.create_system_profile(&name).await?,
                        EditorKind::User => {
                            session_client(&*s.read().await)?
                                .create_user_profile(&name)
                                .await?
                        }
                    })
                }
                .await;
                match result {
                    Ok(uuid) => {
                        dispatch_select_after_create(ed, d, s, app_weak, editor_kind, uuid).await;
                    }
                    Err(e) => {
                        warn!(name = %name, error = %e, "create_profile failed");
                        show_toast(
                            app_weak,
                            &gettext("Create profile failed: {0}").replace("{0}", &error_text(&*e)),
                        );
                    }
                }
            });
        });
    }

    // confirm-duplicate: clone source_uuid's body under the new name,
    // eager-fetch the resulting body, auto-select.
    {
        let d = daemon.clone();
        let s = session.clone();
        let ed = editor.clone();
        let app_weak = app.as_weak();
        profiles_global.on_confirm_duplicate(move |kind, source_uuid, new_name| {
            let Some(editor_kind) = EditorKind::from_slint(kind) else {
                return;
            };
            let Ok(source) = uuid::Uuid::parse_str(&source_uuid) else {
                warn!(uuid = %source_uuid, "confirm_duplicate: malformed source UUID, ignoring");
                return;
            };
            let d = d.clone();
            let s = s.clone();
            let ed = ed.clone();
            let app_weak = app_weak.clone();
            let new_name = new_name.to_string();
            tokio::spawn(async move {
                let result: Result<uuid::Uuid> = async {
                    Ok(match editor_kind {
                        EditorKind::System => d.duplicate_system_profile(source, &new_name).await?,
                        EditorKind::User => {
                            session_client(&*s.read().await)?
                                .duplicate_user_profile(source, &new_name)
                                .await?
                        }
                    })
                }
                .await;
                match result {
                    Ok(uuid) => {
                        dispatch_select_after_create(
                            ed,
                            d,
                            s,
                            app_weak,
                            editor_kind,
                            uuid,
                        )
                        .await;
                    }
                    Err(e) => {
                        warn!(source = %source, name = %new_name, error = %e, "duplicate_profile failed");
                        show_toast(
                            app_weak,
                            &gettext("Duplicate profile failed: {0}")
                                .replace("{0}", &error_text(&*e)),
                        );
                    }
                }
            });
        });
    }

    // confirm-delete: delete the profile. Preemptively drop the body
    // from the cache + clear the selection if it matched, so the post-
    // delete render doesn't briefly show a stale row. The
    // `*ProfileRemoved` signal handler is idempotent and also clears
    // the entry; the eager clear here just avoids the flicker.
    {
        let d = daemon.clone();
        let s = session.clone();
        let ed = editor.clone();
        let app_weak = app.as_weak();
        profiles_global.on_confirm_delete(move |kind, uuid_str| {
            let Some(editor_kind) = EditorKind::from_slint(kind) else {
                return;
            };
            let Ok(uuid) = uuid::Uuid::parse_str(&uuid_str) else {
                warn!(uuid = %uuid_str, "confirm_delete: malformed UUID, ignoring");
                return;
            };
            let d = d.clone();
            let s = s.clone();
            let ed = ed.clone();
            let app_weak = app_weak.clone();
            tokio::spawn(async move {
                let result: Result<()> = async {
                    match editor_kind {
                        EditorKind::System => d.delete_system_profile(uuid).await?,
                        EditorKind::User => {
                            session_client(&*s.read().await)?
                                .delete_user_profile(uuid)
                                .await?;
                        }
                    }
                    Ok(())
                }
                .await;
                match result {
                    Ok(()) => {
                        // Preemptive cache clear so the selected-row
                        // disappears before the next state push.
                        match editor_kind {
                            EditorKind::System => {
                                profiles::handle_system_removed(&ed, app_weak.clone(), uuid);
                            }
                            EditorKind::User => {
                                profiles::handle_user_removed(&ed, app_weak.clone(), uuid);
                            }
                        }
                    }
                    Err(e) => {
                        warn!(uuid = %uuid, error = %e, "delete_profile failed");
                        show_toast(
                            app_weak,
                            &gettext("Delete profile failed: {0}").replace("{0}", &error_text(&*e)),
                        );
                    }
                }
            });
        });
    }

    // open-tv: jump to the TVs pane and select the named TV. Unknown
    // TV (a race against a removal mid-click) is a no-op; otherwise the
    // history record + selection run through the shared nav path.
    {
        let app_weak = app.as_weak();
        let go_tv = nav.go_tv.clone();
        profiles_global.on_open_tv(move |tv_uuid| {
            if tv_uuid.is_empty() {
                return;
            }
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            let known = {
                let tvs = app.get_tvs();
                (0..tvs.row_count()).any(|i| tvs.row_data(i).is_some_and(|row| row.uuid == tv_uuid))
            };
            if !known {
                warn!(tv_uuid = %tv_uuid, "open_tv: TV not in current list");
                return;
            }
            go_tv(&app, tv_uuid);
        });
    }

    // open-profile-by-uuid: jump to the Profiles pane and select the
    // named profile. The TVs pane's PROFILES-row pencil routes here.
    // Validate up front; the row lookup + editor fetch run in the shared
    // nav path (apply → select_profile_in_ui).
    {
        let app_weak = app.as_weak();
        let go_profile = nav.go_profile.clone();
        profiles_global.on_open_profile_by_uuid(move |kind, uuid_str| {
            if EditorKind::from_slint(kind).is_none() {
                return;
            }
            if uuid::Uuid::parse_str(&uuid_str).is_err() {
                warn!(uuid = %uuid_str, "open_profile_by_uuid: malformed UUID, ignoring");
                return;
            }
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            go_profile(&app, kind, uuid_str);
        });
    }

    // The profile edits act on the selection the UI shows when they fire,
    // off the UI thread and one at a time for each service. A failure
    // toasts; every edit is retryable by picking the value again.
    let edits = ProfileEditCtx {
        editor,
        daemon: daemon.clone(),
        session: session.clone(),
        system_edits: edit_queue(),
        user_edits: edit_queue(),
    };
    {
        let (edits, app_weak) = (edits.clone(), app.as_weak());
        profiles_global.on_value_edited(move |field, value| {
            let (field, value) = (field.to_string(), value.to_string());
            edits.queue(
                &app_weak,
                "value_edited",
                gettext("Save change failed: {0}"),
                move |c, kind, uuid| async move {
                    dispatch_value_edit(
                        &c.editor, &c.daemon, &c.session, kind, uuid, &field, &value,
                    )
                    .await
                },
            );
        });
    }
    {
        let (edits, app_weak) = (edits.clone(), app.as_weak());
        profiles_global.on_restore_edited(move |field, checked| {
            let field = field.to_string();
            edits.queue(
                &app_weak,
                "restore_edited",
                gettext("Save change failed: {0}"),
                move |c, kind, uuid| async move {
                    profiles::dispatch_restore_edit(
                        &c.editor, &c.daemon, &c.session, kind, uuid, &field, checked,
                    )
                    .await
                },
            );
        });
    }
    {
        let (edits, app_weak) = (edits.clone(), app.as_weak());
        profiles_global.on_stream_gated(move |field, fires_while_streaming| {
            let field = field.to_string();
            edits.queue(
                &app_weak,
                "stream_gated",
                gettext("Save change failed: {0}"),
                move |c, kind, uuid| async move {
                    profiles::dispatch_stream_gate_edit(
                        &c.editor,
                        &c.daemon,
                        &c.session,
                        kind,
                        uuid,
                        &field,
                        fires_while_streaming,
                    )
                    .await
                },
            );
        });
    }
    {
        let (edits, app_weak) = (edits.clone(), app.as_weak());
        profiles_global.on_value_edited_number(move |field, value| {
            let field = field.to_string();
            edits.queue(
                &app_weak,
                "value_edited_number",
                gettext("Save change failed: {0}"),
                move |c, kind, uuid| async move {
                    dispatch_value_edit_number(
                        &c.editor, &c.daemon, &c.session, kind, uuid, &field, value,
                    )
                    .await
                },
            );
        });
    }
    {
        let (edits, app_weak) = (edits.clone(), app.as_weak());
        profiles_global.on_value_edited_bool(move |field, value| {
            let field = field.to_string();
            edits.queue(
                &app_weak,
                "value_edited_bool",
                gettext("Save change failed: {0}"),
                move |c, kind, uuid| async move {
                    profiles::dispatch_value_edit_bool(
                        &c.editor, &c.daemon, &c.session, kind, uuid, &field, value,
                    )
                    .await
                },
            );
        });
    }
    {
        let (edits, app_weak) = (edits.clone(), app.as_weak());
        profiles_global.on_reset_field(move |field| {
            let field = field.to_string();
            edits.queue(
                &app_weak,
                "reset_field",
                gettext("Reset field failed: {0}"),
                move |c, kind, uuid| async move {
                    dispatch_reset_field(&c.editor, &c.daemon, &c.session, kind, uuid, &field).await
                },
            );
        });
    }
    {
        let (edits, app_weak) = (edits.clone(), app.as_weak());
        profiles_global.on_reset_all(move || {
            edits.queue(
                &app_weak,
                "reset_all",
                gettext("Reset all failed: {0}"),
                move |c, kind, uuid| async move {
                    dispatch_reset_all(&c.editor, &c.daemon, &c.session, kind, uuid).await
                },
            );
        });
    }
    {
        let app_weak = app.as_weak();
        profiles_global.on_rename_selected(move |new_name| {
            let new_name = new_name.to_string();
            edits.queue(
                &app_weak,
                "rename_selected",
                gettext("Rename failed: {0}"),
                move |c, kind, uuid| async move {
                    dispatch_rename(&c.editor, &c.daemon, &c.session, kind, uuid, &new_name).await
                },
            );
        });
    }

    // Slider drags coalesce per TV via `Coalescer`: each `changed(v)`
    // tick fires into the per-TV worker, which drains-keep-latest
    // before each daemon round-trip. Bounds in-flight calls to one
    // per (tv_id, property) regardless of drag rate. Each apply
    // dispatches through the reconciler BEFORE the daemon write so
    // mid-ramp echoes arriving during the round-trip are correctly
    // gated, and lets the level go again when the write fails.
    let volume_coalescer: Coalescer<String, u8> = Coalescer::new(|_, new| new, {
        let d = daemon.clone();
        let recs = reconcilers.clone();
        let app_weak = app.as_weak();
        move |id: String, v: u8| {
            let d = d.clone();
            let recs = recs.clone();
            let app_weak = app_weak.clone();
            async move {
                recs.volume.dispatch(&id, v);
                if let Err(e) = with_id(&id, |tv| d.set_volume(tv, v)).await {
                    recs.level_write_failed(&recs.volume, &id, &app_weak);
                    let msg = error_text(&*e);
                    warn!(tv_id = %id, error = %msg, "set_volume failed");
                    push_tvs_error(&app_weak, gettext("Couldn't change volume"), msg);
                }
            }
        }
    });
    let backlight_coalescer: Coalescer<String, u8> = Coalescer::new(|_, new| new, {
        let d = daemon.clone();
        let recs = reconcilers;
        let app_weak = app.as_weak();
        move |id: String, v: u8| {
            let d = d.clone();
            let recs = recs.clone();
            let app_weak = app_weak.clone();
            async move {
                recs.backlight.dispatch(&id, v);
                if let Err(e) = with_id(&id, |tv| d.set_backlight(tv, v)).await {
                    recs.level_write_failed(&recs.backlight, &id, &app_weak);
                    let msg = error_text(&*e);
                    warn!(tv_id = %id, error = %msg, "set_backlight failed");
                    push_tvs_error(&app_weak, gettext("Couldn't change backlight"), msg);
                }
            }
        }
    });

    let coalescer = volume_coalescer;
    register_volume_callback(&daemon_global, move |tv_id, value| {
        coalescer.fire(tv_id, value);
    });

    let d = daemon.clone();
    let app_weak = app.as_weak();
    register_mute_callback(&daemon_global, move |tv_id, muted| {
        let d = d.clone();
        spawn_tv_rpc(
            &app_weak,
            tv_id.clone(),
            "set_mute failed",
            gettext("Couldn't change mute"),
            async move { with_id(&tv_id, |tv| d.set_muted(tv, muted)).await },
        );
    });

    let coalescer = backlight_coalescer;
    register_backlight_callback(&daemon_global, move |tv_id, value| {
        coalescer.fire(tv_id, value);
    });

    let d = daemon.clone();
    let app_weak = app.as_weak();
    register_screen_callback(&daemon_global, move |tv_id, on| {
        let d = d.clone();
        let app_weak = app_weak.clone();
        tokio::spawn(async move {
            let result = if on {
                with_id(&tv_id, |tv| d.screen_on(tv)).await
            } else {
                with_id(&tv_id, |tv| d.screen_off(tv)).await
            };
            if let Err(e) = result {
                let msg = error_text(&*e);
                warn!(tv_id = %tv_id, on, error = %msg, "set_is_screen_on failed");
                push_tvs_error(
                    &app_weak,
                    if on {
                        gettext("Couldn't turn screen on")
                    } else {
                        gettext("Couldn't turn screen off")
                    },
                    msg,
                );
            }
        });
    });

    let d = daemon.clone();
    let app_weak = app.as_weak();
    register_input_callback(&daemon_global, move |tv_id, input_id| {
        let d = d.clone();
        let app_weak = app_weak.clone();
        tokio::spawn(async move {
            if let Err(e) = with_id(&tv_id, |tv| d.switch_input(tv, &input_id)).await {
                let msg = error_text(&*e);
                warn!(tv_id = %tv_id, input = %input_id, error = %msg, "switch_input failed");
                push_tvs_error(&app_weak, gettext("Couldn't switch input"), msg);
            }
        });
    });

    // Power-on subscribes to `progress/power` for the duration of
    // the call so the GUI can show staged feedback. External wakes
    // (CLI, tray, other GUI) don't surface their progress here —
    // they'll reflect via the regular link-state refresh.
    let d = daemon.clone();
    let app_weak = app.as_weak();
    daemon_global.on_power_on(move |tv_id| {
        let d = d.clone();
        let app_weak = app_weak.clone();
        let tv_id = tv_id.to_string();
        tokio::spawn(async move {
            if let Err(e) = run_power_on_with_progress(d, app_weak.clone(), tv_id.clone()).await {
                let msg = error_text(&*e);
                warn!(tv_id = %tv_id, error = %msg, "power_on failed");
                push_tvs_error(&app_weak, gettext("Power on failed"), msg);
            }
        });
    });

    let d = daemon.clone();
    let app_weak = app.as_weak();
    daemon_global.on_power_off(move |tv_id| {
        let d = d.clone();
        let tv_id = tv_id.to_string();
        spawn_tv_rpc(
            &app_weak,
            tv_id.clone(),
            "power_off failed",
            gettext("Power off failed"),
            async move { with_id(&tv_id, |tv| d.power_off(tv)).await },
        );
    });

    let d = daemon.clone();
    let app_weak = app.as_weak();
    daemon_global.on_set_managed(move |tv_id, managed| {
        let d = d.clone();
        let app_weak = app_weak.clone();
        let tv_id = tv_id.to_string();
        tokio::spawn(async move {
            if let Err(e) = with_id(&tv_id, |tv| d.set_tv_managed(tv, managed)).await {
                let msg = error_text(&*e);
                warn!(tv_id = %tv_id, managed, error = %msg, "set_managed failed");
                push_tvs_error(&app_weak, gettext("Couldn't update managed"), msg);
            }
        });
    });

    let d = daemon.clone();
    let app_weak = app.as_weak();
    daemon_global.on_set_system_profile(move |tv_id, profile| {
        // The ComboBox sends the picked entry's UUID, from the list
        // beside its names: two profiles may share a name. A profile
        // removed since the list was drawn is the daemon's refusal.
        let d = d.clone();
        let app_weak = app_weak.clone();
        let tv_id = tv_id.to_string();
        let Ok(uuid) = profile.parse::<uuid::Uuid>() else {
            warn!(tv_id = %tv_id, profile = %profile, "set_system_profile: not a profile id");
            return;
        };
        tokio::spawn(async move {
            if let Err(e) = with_id(&tv_id, |tv| d.set_tv_system_profile(tv, Some(uuid))).await {
                let msg = error_text(&*e);
                warn!(tv_id = %tv_id, uuid = %uuid, error = %msg, "set_system_profile failed");
                push_tvs_error(&app_weak, gettext("Couldn't change system profile"), msg);
            }
        });
    });

    let s = session.clone();
    let app_weak = app.as_weak();
    daemon_global.on_set_user_profile(move |tv_id, profile| {
        // As `on_set_system_profile`, but the user-profile catalog lives
        // with the session service.
        let s = s.clone();
        let app_weak = app_weak.clone();
        let tv_id = tv_id.to_string();
        let Ok(uuid) = profile.parse::<uuid::Uuid>() else {
            warn!(tv_id = %tv_id, profile = %profile, "set_user_profile: not a profile id");
            return;
        };
        tokio::spawn(async move {
            let session_ref = s.read().await;
            let Some(client) = session_ref.as_ref() else {
                warn!(tv_id = %tv_id, "set_user_profile: session service unavailable");
                push_tvs_error(
                    &app_weak,
                    gettext("Session service unavailable"),
                    gettext(
                        "User-profile assignments require the per-user tisvlay-session service.",
                    ),
                );
                return;
            };
            if let Err(e) = with_id(&tv_id, |tv| client.set_tv_user_profile(tv, Some(uuid))).await {
                let msg = error_text(&*e);
                warn!(tv_id = %tv_id, uuid = %uuid, error = %msg, "set_user_profile failed");
                push_tvs_error(&app_weak, gettext("Couldn't change user profile"), msg);
            }
        });
    });

    let d = daemon.clone();
    let app_weak = app.as_weak();
    daemon_global.on_set_primary_input(move |tv_id, input| {
        let d = d.clone();
        let app_weak = app_weak.clone();
        let tv_id = tv_id.to_string();
        let input = input.to_string();
        tokio::spawn(async move {
            let primary = (!input.is_empty()).then_some(input.as_str());
            if let Err(e) = with_id(&tv_id, |tv| d.set_tv_primary_input(tv, primary)).await {
                let msg = error_text(&*e);
                warn!(tv_id = %tv_id, input = %input, error = %msg, "set_primary_input failed");
                push_tvs_error(&app_weak, gettext("Couldn't change primary input"), msg);
            }
        });
    });

    let d = daemon.clone();
    let app_weak = app.as_weak();
    daemon_global.on_set_display_connector(move |tv_id, connector| {
        let d = d.clone();
        let app_weak = app_weak.clone();
        let tv_id = tv_id.to_string();
        let connector = connector.to_string();
        tokio::spawn(async move {
            let set = (!connector.is_empty()).then_some(connector.as_str());
            if let Err(e) = with_id(&tv_id, |tv| d.set_tv_display_connector(tv, set)).await {
                let msg = error_text(&*e);
                warn!(tv_id = %tv_id, connector = %connector, error = %msg, "set_display_connector failed");
                push_tvs_error(&app_weak, gettext("Couldn't change display connector"), msg);
            }
            refresh_displays(&d, &app_weak).await;
        });
    });

    let d = daemon.clone();
    let app_weak = app.as_weak();
    daemon_global.on_refresh_displays(move || {
        let d = d.clone();
        let app_weak = app_weak.clone();
        tokio::spawn(async move { refresh_displays(&d, &app_weak).await });
    });

    let d = daemon.clone();
    let app_weak = app.as_weak();
    daemon_global.on_remove_tv(move |tv_id| {
        let d = d.clone();
        let tv_id = tv_id.to_string();
        spawn_tv_rpc(
            &app_weak,
            tv_id.clone(),
            "remove_tv failed",
            gettext("Couldn't remove TV"),
            async move { with_id(&tv_id, |tv| d.remove_tv(tv)).await },
        );
    });

    let d = daemon.clone();
    let s = session;
    let tr = tray.clone();
    let app_weak = app.as_weak();
    daemon_global.on_reload_config(move || {
        let d = d.clone();
        let s = s.clone();
        let tr = tr.clone();
        let app_weak = app_weak.clone();
        tokio::spawn(async move {
            // The button lives in the sidebar, so its outcome reports at
            // window level, whichever pane is open: a toast naming the
            // files that changed, or the app-level banner for a file that
            // couldn't apply. A service that isn't running is skipped.
            // Each file is named by the path its service reports.
            let mut outcomes = vec![ReloadOutcome {
                file: file_label(d.config_path().await, gettext("daemon")),
                result: Some(d.reload_config().await),
            }];
            let session_ref = s.read().await;
            if let Some(client) = session_ref.as_ref() {
                outcomes.push(ReloadOutcome {
                    file: file_label(client.config_path().await, gettext("session")),
                    result: Some(client.reload_config().await),
                });
            }
            drop(session_ref);
            // Tell the tray to re-read `tray.toml` too. It republishes
            // changed switches, and the watch loop's render carries them
            // from the mirror to the settings pane.
            let tray_ref = tr.read().await;
            if let Some(client) = tray_ref.as_ref() {
                outcomes.push(ReloadOutcome {
                    file: file_label(client.config_path().await, gettext("tray")),
                    result: Some(client.reload_config().await),
                });
            }
            drop(tray_ref);
            report_reload(&app_weak, outcomes);
        });
    });

    // -------------------------------------------------------------------------
    // Pairing wizard
    // -------------------------------------------------------------------------

    // Shared-handle bundle for the wizard callback family — each
    // callback clones this once instead of its individual handles.
    let wizard_ctx = WizardCtx {
        daemon: daemon.clone(),
        entries: wizard_entries,
        generation: wizard_gen,
        discovery_cancel: wizard_cancel,
        manual_cancel: wizard_manual_lookup_cancel,
        schema_fetches: wizard::SchemaFetches::default(),
    };

    // Open wizard + start discovery.
    let ctx = wizard_ctx.clone();
    let app_weak = app.as_weak();
    daemon_global.on_request_pair(move || {
        let ctx = ctx.clone();
        let app_weak = app_weak.clone();
        // Reset wizard state on the Slint side first so the user sees
        // the wizard immediately, then kick off discovery. `reset_wizard`
        // also cancels any in-flight discovery task from a prior
        // session via the discovery-cancel sidecar.
        if let Some(app) = app_weak.upgrade() {
            let wizard = app.global::<PairingWizard>();
            reset_wizard(
                &app,
                &ctx.generation,
                &ctx.discovery_cancel,
                &ctx.manual_cancel,
            );
            wizard.set_active(true);
            wizard.set_step(1);
            wizard.set_discovery_streaming(true);
        }
        // Clear the Rust-owned source-of-truth too — the Slint model
        // gets cleared by `reset_wizard`, but the sidecar lives
        // outside Slint and must be reset in lockstep.
        ctx.entries.lock().clear();
        // Install a fresh cancel handle before spawning so the cancel
        // path (or the next request_pair) can stop us.
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        *ctx.discovery_cancel.lock() = Some(cancel_tx);
        tokio::spawn(async move {
            run_wizard_discovery(ctx.daemon, ctx.entries, ctx.generation, cancel_rx, app_weak)
                .await;
        });
    });

    // Re-pair an existing TV: open the wizard directly at StepPair
    // with vendor / address / name prefilled from the existing TV's
    // state, then kick off the `re-pair` rpc. Mirrors the post-
    // StepConfigure entry into the pair flow that `on_step_next`
    // step-2 → step-3 transition uses for a fresh pair.
    let ctx = wizard_ctx.clone();
    let app_weak = app.as_weak();
    daemon_global.on_request_re_pair(move |tv_id| {
        let ctx = ctx.clone();
        let app_weak = app_weak.clone();
        let tv_id_str = tv_id.to_string();
        let Some(app) = app_weak.upgrade() else {
            return;
        };

        // Look up the existing TV's metadata so the wizard's
        // StepPair UI renders with familiar vendor / address /
        // name labels. The GUI's `tvs` model is the authoritative
        // source — it was populated from the daemon's cached per-TV
        // keys at startup and stays
        // in sync via the state watcher.
        let Some(tv) = find_tv_by_uuid(&app.get_tvs(), &tv_id_str) else {
            warn!(tv_id = %tv_id_str, "wizard: request_re_pair for unknown TV id, ignoring");
            return;
        };
        let Ok(tv_id) = tv_id_str.parse::<uuid::Uuid>() else {
            warn!(tv_id = %tv_id_str, "wizard: request_re_pair with an invalid TV id, ignoring");
            return;
        };

        // Reset wizard state, prefill from the existing TV, jump
        // to StepPair. `reset_wizard` clears the schema-form rows
        // and pair phase/message; we then seed the display
        // properties so the live pair UI shows the right labels.
        // The gen bump also invalidates any in-flight pair task
        // from a prior session.
        reset_wizard(
            &app,
            &ctx.generation,
            &ctx.discovery_cancel,
            &ctx.manual_cancel,
        );
        let wizard = app.global::<PairingWizard>();
        let vendor_id = tv.vendor.clone();
        let vendor_name = vendor_display_for(&wizard.get_supported_vendors(), &vendor_id);
        wizard.set_selected_vendor(vendor_id);
        wizard.set_selected_vendor_name(vendor_name);
        wizard.set_selected_address(tv.primary_descriptor.clone());
        wizard.set_selected_hw_model(tv.hw_model);
        wizard.set_tv_name(tv.name);
        wizard.set_pair_tv_id(SharedString::from(tv_id_str.as_str()));
        wizard.set_re_pair(true);
        wizard.set_step(3);
        wizard.set_active(true);

        tokio::spawn(async move {
            run_wizard_re_pair(ctx.daemon, app_weak, ctx.generation, tv_id).await;
        });
    });

    // Wizard cancel: route the in-flight pair's tv_id (if any) to
    // the `cancel-pair` rpc so the daemon-side handshake actually
    // aborts rather than continuing until natural completion/
    // timeout. Then reset the wizard's UI state. Works for both
    // re-pair (tv_id is set at invoke time) and fresh pair (tv_id
    // is set by `run_wizard_pair` from the pair_tv RPC return).
    // Empty `pair-tv-id` means no in-flight pair to cancel —
    // common when cancelling from steps 1 or 2 of the wizard.
    let ctx = wizard_ctx.clone();
    let app_weak = app.as_weak();
    wizard.on_cancel(move || {
        info!("wizard: cancel fired");
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let wizard = app.global::<PairingWizard>();
        let tv_id = wizard.get_pair_tv_id().to_string();
        // Reset the UI immediately so the user sees the wizard
        // close without waiting on the daemon round-trip. The gen
        // bump inside `reset_wizard` makes any in-flight pair
        // task's late callbacks no-op.
        reset_wizard(
            &app,
            &ctx.generation,
            &ctx.discovery_cancel,
            &ctx.manual_cancel,
        );
        let Ok(tv) = tv_id.parse::<uuid::Uuid>() else {
            return;
        };
        let d = ctx.daemon.clone();
        tokio::spawn(async move {
            if let Err(e) = d.cancel_pair(tv).await {
                // `pairing-not-found` is the expected refusal if the
                // pair completed between the click and the call: log
                // it at debug rather than warn.
                if is_not_pairing(&e) {
                    debug!(tv_id = %tv_id, "wizard cancel: pair already completed");
                } else {
                    warn!(tv_id = %tv_id, error = %e, "wizard cancel: cancel_pair failed");
                }
            }
        });
    });

    // Step transitions. Driven entirely from Slint property reads.
    let ctx = wizard_ctx.clone();
    let app_weak = app.as_weak();
    wizard.on_step_next(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let wizard = app.global::<PairingWizard>();
        let step = wizard.get_step();
        info!(step, "wizard: step-next fired");
        match step {
            1 => {
                // Discover → Configure: copy the selected entry's
                // metadata into the AppWindow-level fields and kick
                // off a schema fetch. The schema-driven form for
                // step 2 lands when the daemon RPC returns; until
                // then the form renders empty (typically <100 ms).
                let i = wizard.get_selected_index();
                if i < 0 {
                    return;
                }
                let entry = ctx.entries.lock().get(i as usize).cloned();
                let Some(entry) = entry else {
                    return;
                };

                let default = if entry.name.is_empty() {
                    &entry.address
                } else {
                    &entry.name
                };
                fill_picked_tv_name(&wizard, default);
                let vendor_id = SharedString::from(entry.vendor.as_str());
                let vendor_name = vendor_display_for(&wizard.get_supported_vendors(), &vendor_id);
                wizard.set_selected_vendor(vendor_id);
                wizard.set_selected_vendor_name(vendor_name);
                wizard.set_selected_address(SharedString::from(entry.address.as_str()));
                wizard.set_selected_hw_model(SharedString::from(entry.hw_model.as_str()));
                if wizard.get_system_profile().is_empty() {
                    wizard.set_system_profile(default_system_profile_display());
                }
                // User picked a TV — stop the streaming discovery
                // session AND any in-flight manual-entry MAC lookup
                // (the user took the discovered TV, so the manual entry
                // must not land in step 2 over it), and the spinner the
                // lookup would have stopped. The wizard stays open (no
                // reset_wizard); we only cancel the two in-flight tasks.
                cancel_wizard_discovery(&ctx.discovery_cancel);
                cancel_wizard_manual_lookup(&ctx.manual_cancel);
                wizard.set_manual_lookup_streaming(false);

                // Clear stale schema rows from a prior session so the
                // form starts blank if the fetch is slow.
                wizard.set_schema_fields(ModelRc::new(VecModel::<PairingFieldRow>::default()));
                wizard.set_schema_valid(false);
                wizard.set_step(2);

                let d = ctx.daemon.clone();
                let app_weak = app.as_weak();
                let vendor = entry.vendor.clone();
                let current = ctx.schema_fetches.claim(&ctx.generation);
                tokio::spawn(async move {
                    // SSDP-discovered path — no manual-entry helper
                    // override needed (autofill came from the live
                    // SSDP response's vendor_data).
                    fetch_and_publish_schema(d, app_weak, vendor, entry, false, current).await;
                });
            }
            2 => {
                // Configure → Pair: kick off pair_tv. Collected
                // pairing-form values come from the dynamic
                // `schema-fields` model; the daemon validates each
                // field server-side in the `pair` rpc handler.
                let name = wizard.get_tv_name().to_string();
                if name.is_empty() {
                    return;
                }
                let vendor = wizard.get_selected_vendor().to_string();
                let config =
                    build_config_from_schema(&wizard.get_schema_fields(), ClearedOptionals::Omit);
                let managed = wizard.get_managed();
                let profile = wizard.get_system_profile_id().parse::<uuid::Uuid>().ok();

                wizard.set_step(3);
                wizard.set_pair_phase(SharedString::default());
                wizard.set_pair_message(SharedString::default());

                let d = ctx.daemon.clone();
                let wg = ctx.generation.clone();
                let captured_gen = wg.load(std::sync::atomic::Ordering::SeqCst);
                let app_weak = app.as_weak();
                let form = PairForm {
                    name,
                    vendor,
                    config,
                    managed,
                    system_profile: profile,
                };
                tokio::spawn(run_wizard_pair(d, app_weak, wg, captured_gen, form));
            }
            // Pair → Done. Only allowed once pairing completed.
            3 if wizard.get_pair_phase() == tisvlay::PairingPhase::Complete.as_str() => {
                wizard.set_step(4);
            }
            _ => {}
        }
    });

    let app_weak = app.as_weak();
    wizard.on_step_back(move || {
        if let Some(app) = app_weak.upgrade() {
            let wizard = app.global::<PairingWizard>();
            let step = wizard.get_step();
            if step > 1 {
                wizard.set_step(step - 1);
            }
        }
    });

    // Pair-failed → discovery: clear pair state and rewind to step 1.
    let app_weak = app.as_weak();
    wizard.on_back_to_discovery(move || {
        if let Some(app) = app_weak.upgrade() {
            let wizard = app.global::<PairingWizard>();
            wizard.set_pair_phase(SharedString::default());
            wizard.set_pair_message(SharedString::default());
            wizard.set_step(1);
        }
    });

    // Pair-failed → retry: re-pair the same TV, or restart pair_tv with
    // the same parameters.
    let ctx = wizard_ctx.clone();
    let app_weak = app.as_weak();
    wizard.on_retry_pair(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let wizard = app.global::<PairingWizard>();
        if wizard.get_re_pair() {
            let Ok(tv) = wizard.get_pair_tv_id().parse::<uuid::Uuid>() else {
                warn!("wizard: re-pair retry without a TV id, ignoring");
                return;
            };
            wizard.set_pair_phase(SharedString::default());
            wizard.set_pair_message(SharedString::default());
            let ctx = ctx.clone();
            let app_weak = app.as_weak();
            tokio::spawn(async move {
                run_wizard_re_pair(ctx.daemon, app_weak, ctx.generation, tv).await;
            });
            return;
        }
        let name = wizard.get_tv_name().to_string();
        if name.is_empty() {
            return;
        }
        let vendor = wizard.get_selected_vendor().to_string();
        let config = build_config_from_schema(&wizard.get_schema_fields(), ClearedOptionals::Omit);
        let managed = wizard.get_managed();
        let profile = wizard.get_system_profile_id().parse::<uuid::Uuid>().ok();

        wizard.set_pair_phase(SharedString::default());
        wizard.set_pair_message(SharedString::default());

        let d = ctx.daemon.clone();
        let wg = ctx.generation.clone();
        let captured_gen = wg.load(std::sync::atomic::Ordering::SeqCst);
        let app_weak = app.as_weak();
        let form = PairForm {
            name,
            vendor,
            config,
            managed,
            system_profile: profile,
        };
        tokio::spawn(run_wizard_pair(d, app_weak, wg, captured_gen, form));
    });

    // Done step: adopt the MAC the TV reported. An ordinary config write —
    // the daemon redials on a vendor-field change, so the link blips once.
    let ctx = wizard_ctx.clone();
    let app_weak = app.as_weak();
    wizard.on_use_reported_mac(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let wizard = app.global::<PairingWizard>();
        let tv_id = wizard.get_pair_tv_id().to_string();
        let reported = wizard.get_mac_reported().to_string();
        if tv_id.is_empty() || reported.is_empty() {
            return;
        }
        wizard.set_mac_error(SharedString::default());
        let mut patch = serde_json::Map::new();
        patch.insert(
            tisvlay_core::MAC_CONFIG_KEY.into(),
            serde_json::Value::String(reported),
        );
        let d = ctx.daemon.clone();
        let app_weak = app.as_weak();
        tokio::spawn(async move {
            let result = with_id(&tv_id, |tv| d.update_tv_config(tv, patch)).await;
            on_ui(&app_weak, move |app| {
                let wizard = app.global::<PairingWizard>();
                match result {
                    Ok(()) => wizard.set_mac_notice("saved".into()),
                    Err(e) => wizard.set_mac_error(SharedString::from(
                        gettext("Couldn't update the MAC: {0}").replace("{0}", &error_text(&*e)),
                    )),
                }
            });
        });
    });

    let app_weak = app.as_weak();
    wizard.on_keep_configured_mac(move || {
        if let Some(app) = app_weak.upgrade() {
            app.global::<PairingWizard>()
                .set_mac_notice(SharedString::default());
        }
    });

    let ctx = wizard_ctx.clone();
    let app_weak = app.as_weak();
    wizard.on_finish(move || {
        if let Some(app) = app_weak.upgrade() {
            reset_wizard(
                &app,
                &ctx.generation,
                &ctx.discovery_cancel,
                &ctx.manual_cancel,
            );
        }
    });

    // Selection changed: copy the selected discovered TV's vendor /
    // address / hw_model to the AppWindow-level selected-* properties
    // so step 2 / step 3 / step 4 read consistent values without
    // round-tripping through model row indexing.
    let app_weak = app.as_weak();
    wizard.on_selected_changed(move |i| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let wizard = app.global::<PairingWizard>();
        wizard.set_selected_index(i);
        if i < 0 {
            wizard.set_selected_vendor(SharedString::default());
            wizard.set_selected_vendor_name(SharedString::default());
            wizard.set_selected_address(SharedString::default());
            wizard.set_selected_hw_model(SharedString::default());
            return;
        }
        let model = wizard.get_discovered();
        if let Some(tv) = model.row_data(i as usize) {
            let vendor_name = vendor_display_for(&wizard.get_supported_vendors(), &tv.vendor);
            wizard.set_selected_vendor(tv.vendor);
            wizard.set_selected_vendor_name(vendor_name);
            wizard.set_selected_address(tv.address);
            wizard.set_selected_hw_model(tv.hw_model);
        }
    });

    // The name's `<=>` binding already syncs it.
    wizard.on_name_edited(|_| {});

    // Manual-entry: the vendor ComboBox writes its `current-index`
    // straight into `manual-vendor-index` via two-way binding (no
    // callback in the path). The IP LineEdit still needs an explicit
    // edited callback to flush its string into `manual-ip`.
    let app_weak = app.as_weak();
    wizard.on_manual_ip_edited(move |v| {
        if let Some(app) = app_weak.upgrade() {
            let wizard = app.global::<PairingWizard>();
            wizard.set_manual_ip(v);
        }
    });

    // Field-edit writeback for the dynamic step-2 form. Slint can't
    // mutate struct fields inside a `[T]` model directly, so each
    // row's `FieldRenderer.value-edited(v)` round-trips through Rust
    // which re-validates the new value, writes the row back, and
    // recomputes `schema-valid` for the Pair button gate.
    let app_weak = app.as_weak();
    wizard.on_field_value_edited(move |i, v| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let wizard = app.global::<PairingWizard>();
        let model = wizard.get_schema_fields();
        if revalidate_row(&model, i as usize, v) {
            wizard.set_schema_valid(compute_schema_valid(&model));
        }
    });

    // ---------------------------------------------------------------------
    // EditPane lifecycle — TVs-pane INFO-group edit-mode toggle.
    // ---------------------------------------------------------------------
    //
    // `start(uuid)` fetches the TV's pairing schema + current config in
    // parallel, builds an [`AutofilledRow`] list with the existing
    // values prefilled, and pushes the result onto the global so the
    // matching `TvDetail` flips into edit mode. A load that fails opens
    // no form, so it reports in the TVs pane's error slot. `save()`
    // collects the draft into a JSON patch and routes through the
    // `update-config` rpc; server-side per-field validation errors are
    // routed back to the originating row so the user sees them inline.
    // `cancel()` discards the draft.
    let app_weak = app.as_weak();
    let d = daemon.clone();
    // Counts starts, so only the latest load lands: starting TV B's edit
    // before TV A's load returns would otherwise leave A's fields under
    // B's name, and Save would rename A.
    let loads = Arc::new(std::sync::atomic::AtomicU64::new(0));
    edit_pane.on_start(move |uuid| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        // Resolve vendor + name from the in-memory TV list — avoids a
        // second `list_tvs` round-trip on the daemon when the GUI
        // already has the value.
        let Some((vendor, name)) = app
            .get_tvs()
            .iter()
            .find_map(|tv| (tv.uuid == uuid).then(|| (tv.vendor.to_string(), tv.name.to_string())))
        else {
            warn!(tv_uuid = %uuid, "EditPane.start: TV not in current list");
            return;
        };

        // Reset the edit pane to a clean draft state, then populate
        // tv_uuid LAST inside the async task so the form doesn't flash
        // a half-loaded view.
        let edit_pane = app.global::<EditPane>();
        edit_pane.set_error(SharedString::default());
        edit_pane.set_saving(false);
        edit_pane.set_dirty(false);

        let app_weak = app.as_weak();
        let d = d.clone();
        let uuid_owned = uuid.to_string();
        let loads = Arc::clone(&loads);
        let load = loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let current = move || loads.load(std::sync::atomic::Ordering::SeqCst) == load;
        tokio::spawn(async move {
            // Pairing schema is the `UserInput` projection of
            // `config_schema()` — exactly the editable subset we want.
            let schema = match d.get_pairing_schema(&vendor).await {
                Ok(s) => s,
                Err(e) => {
                    warn!(vendor = %vendor, error = %e, "EditPane.start: pairing schema fetch failed");
                    if current() {
                        push_tvs_error(
                            &app_weak,
                            gettext("Couldn't open the TV's config"),
                            error_text(&e),
                        );
                    }
                    return;
                }
            };

            let view = match with_id(&uuid_owned, |tv| d.get_tv_config(tv)).await {
                Ok(view) => view,
                Err(e) => {
                    warn!(tv_uuid = %uuid_owned, error = %e, "EditPane.start: get-config failed");
                    if current() {
                        push_tvs_error(
                            &app_weak,
                            gettext("Couldn't open the TV's config"),
                            error_text(&*e),
                        );
                    }
                    return;
                }
            };

            let raw_rows = prefill_schema_from_config(&schema, &view.config);
            on_ui(&app_weak, move |app| {
                if !current() {
                    return;
                }
                let edit_pane = app.global::<EditPane>();
                edit_pane.set_name(SharedString::from(name.as_str()));
                let rows: Vec<PairingFieldRow> = raw_rows
                    .into_iter()
                    .map(AutofilledRow::into_slint)
                    .collect();
                let model: ModelRc<PairingFieldRow> = ModelRc::new(VecModel::from(rows));
                let valid = compute_schema_valid(&model);
                edit_pane.set_fields(model);
                edit_pane.set_valid(valid);
                edit_pane.set_tv_uuid(SharedString::from(uuid_owned.as_str()));
            });
        });
    });

    let app_weak = app.as_weak();
    edit_pane.on_cancel(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let edit_pane = app.global::<EditPane>();
        edit_pane.set_tv_uuid(SharedString::default());
        edit_pane.set_name(SharedString::default());
        edit_pane.set_fields(ModelRc::new(VecModel::<PairingFieldRow>::default()));
        edit_pane.set_error(SharedString::default());
        edit_pane.set_saving(false);
        edit_pane.set_valid(false);
        edit_pane.set_dirty(false);
    });

    let app_weak = app.as_weak();
    edit_pane.on_name_edited(move |new_name| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let edit_pane = app.global::<EditPane>();
        edit_pane.set_name(new_name);
        edit_pane.set_dirty(true);
        edit_pane.set_valid(compute_edit_valid(&edit_pane));
    });

    let app_weak = app.as_weak();
    edit_pane.on_field_edited(move |i, v| {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let edit_pane = app.global::<EditPane>();
        if !revalidate_row(&edit_pane.get_fields(), i as usize, v) {
            return;
        }
        edit_pane.set_dirty(true);
        edit_pane.set_valid(compute_edit_valid(&edit_pane));
    });

    let app_weak = app.as_weak();
    let d = daemon;
    edit_pane.on_save(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let edit_pane = app.global::<EditPane>();
        let tv_uuid = edit_pane.get_tv_uuid().to_string();
        if tv_uuid.is_empty() {
            return;
        }
        let name = edit_pane.get_name().to_string();
        // Null mode: a cleared optional field becomes an explicit null in
        // the patch, which the merge turns into "remove the stored key" —
        // clearing a field resets it to the schema default.
        let mut patch = build_config_from_schema(&edit_pane.get_fields(), ClearedOptionals::Null);
        patch.insert("name".to_string(), serde_json::Value::String(name));
        let Ok(tv) = tv_uuid.parse::<uuid::Uuid>() else {
            warn!(tv_uuid = %tv_uuid, "EditPane.save: invalid TV id in the model");
            return;
        };

        edit_pane.set_saving(true);
        edit_pane.set_error(SharedString::default());

        let app_weak = app.as_weak();
        let d = d.clone();
        tokio::spawn(async move {
            let result = d.update_tv_config(tv, patch).await;
            on_ui(&app_weak, move |app| {
                let edit_pane = app.global::<EditPane>();
                edit_pane.set_saving(false);
                match result {
                    Ok(()) => {
                        // Success: clear edit state so the view flips
                        // back to read-only. The TV's republished
                        // state keys will push the new values into the
                        // visible labels.
                        edit_pane.set_tv_uuid(SharedString::default());
                        edit_pane.set_name(SharedString::default());
                        edit_pane.set_fields(ModelRc::new(VecModel::<PairingFieldRow>::default()));
                        edit_pane.set_error(SharedString::default());
                        edit_pane.set_dirty(false);
                    }
                    Err(e) => {
                        // Per-field validation errors get routed back
                        // to the originating row so the user can fix
                        // them in place. Non-field errors fall through
                        // to the generic banner, as does a field no row
                        // shows.
                        let routed =
                            extract_invalid_vendor_config(&e).is_some_and(|(field, reason)| {
                                let model = edit_pane.get_fields();
                                mark_edit_field_invalid(&edit_pane, &model, &field, &reason)
                            });
                        if !routed {
                            edit_pane.set_error(SharedString::from(error_text(&e)));
                        }
                    }
                }
            });
        });
    });

    // Manual-add: synthesize an entry from the user's typed vendor +
    // IP, optionally enrich it with the daemon's `enrich`
    // rpc (auto-detects the MAC via kernel ARP cache + active probe),
    // append it to the Rust source-of-truth + Slint model, select it,
    // and advance to Configure where the schema-driven form takes
    // over. From step 2 on the flow is identical to the SSDP path —
    // except the schema fetch is told `manual_entry: true` so the
    // helper-override logic can substitute the MAC field's helper
    // text when enrichment came up empty.
    let ctx = wizard_ctx;
    let app_weak = app.as_weak();
    wizard.on_manual_add(move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let wizard = app.global::<PairingWizard>();
        let supported = wizard.get_supported_vendors();
        let idx = wizard.get_manual_vendor_index();
        let Some(option) = (if idx >= 0 {
            supported.row_data(idx as usize)
        } else {
            None
        }) else {
            warn!(
                idx,
                rows = supported.row_count(),
                "wizard: manual add with no vendors registered or out-of-range index, ignoring"
            );
            return;
        };
        let vendor = option.id.to_string();
        let vendor_display = option.name.to_string();
        let ip = wizard.get_manual_ip().to_string();
        if ip.is_empty() {
            return;
        }
        info!(vendor = %vendor, ip = %ip, "wizard: manual add");

        // Drive the spinner + Continue-disabled gate from this
        // boolean. Cleared in the spawned task's on_ui closure right
        // before we transition to step 2, or by whoever cancels the
        // lookup.
        wizard.set_manual_lookup_streaming(true);
        // Leaving step 1 — stop the streaming discovery session so
        // the daemon stops scanning while the user configures.
        cancel_wizard_discovery(&ctx.discovery_cancel);
        // Install a fresh cancel handle so a cancel mid-lookup (the
        // wizard reset, or Next on a discovered TV) ends the enrichment
        // task before it shows its entry. Replaces any prior sender,
        // which drops it and cancels the prior task (same pattern as
        // run_wizard_discovery).
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        *ctx.manual_cancel.lock() = Some(cancel_tx);

        let d = ctx.daemon.clone();
        let we = ctx.entries.clone();
        let (schema_fetches, wizard_gen) = (ctx.schema_fetches.clone(), ctx.generation.clone());
        let app_weak_task = app.as_weak();
        // MAC enrichment is an ARP lookup on the entered address — only
        // meaningful when the vendor's primary descriptor is an IP.
        // Non-network vendors (CEC device paths) skip straight to the
        // schema step.
        let primary_is_ip = option.primary_is_ip;
        tokio::spawn(async move {
            let mut cancel_rx = cancel_rx;
            // The daemon bounds its own lookup and the rpc has its
            // deadline; a miss either way, like a clean miss, leaves the
            // field blank with the "MAC not detected" helper.
            let vendor_data = if !primary_is_ip {
                HashMap::new()
            } else {
                tokio::select! {
                    // Cancelled, or replaced by a later manual add: the
                    // wizard has moved on and this entry isn't wanted.
                    _ = &mut cancel_rx => return,
                    res = d.enrich_manual_entry(&vendor, &ip) => res
                        .ok()
                        .flatten()
                        .map(|mac| HashMap::from([(tisvlay_core::MAC_CONFIG_KEY.to_string(), mac)]))
                        .unwrap_or_default(),
                }
            };

            let entry = WizardEntry {
                id: String::new(),
                name: String::new(),
                vendor: vendor.clone(),
                address: ip.clone(),
                hw_model: String::new(),
                vendor_data,
            };
            on_ui(&app_weak_task, move |app| {
                // A cancel can also land once the lookup has answered,
                // before this runs.
                let mut cancel_rx = cancel_rx;
                if !matches!(
                    cancel_rx.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                ) {
                    return;
                }
                let wizard = app.global::<PairingWizard>();
                wizard.set_manual_lookup_streaming(false);

                // Append to both the Rust-owned source-of-truth and
                // the Slint model so the new row participates in
                // selection / step transitions like a discovered one.
                let new_index = {
                    let mut entries = we.lock();
                    entries.push(entry.clone());
                    let idx = (entries.len() - 1) as i32;
                    publish_wizard_entries(&wizard, &entries);
                    idx
                };
                wizard.set_selected_index(new_index);
                wizard.set_selected_vendor(SharedString::from(vendor.as_str()));
                wizard.set_selected_vendor_name(SharedString::from(vendor_display.as_str()));
                wizard.set_selected_address(SharedString::from(ip.as_str()));
                wizard.set_selected_hw_model(SharedString::default());
                fill_picked_tv_name(&wizard, &ip);
                if wizard.get_system_profile().is_empty() {
                    wizard.set_system_profile(default_system_profile_display());
                }
                wizard.set_schema_fields(ModelRc::new(VecModel::<PairingFieldRow>::default()));
                wizard.set_schema_valid(false);
                wizard.set_step(2);

                // The schema fetch starts once the wizard shows this
                // entry, so the form starts blank and fills in once the
                // daemon returns. `manual_entry: true` triggers the MAC
                // helper override when enrichment came up empty.
                let current = schema_fetches.claim(&wizard_gen);
                tokio::spawn(fetch_and_publish_schema(
                    d,
                    app.as_weak(),
                    vendor,
                    entry,
                    true,
                    current,
                ));
            });
        });
    });

    // -----------------------------------------------------------------
    // Tray global — notification settings + test notification.
    //
    // Each per-switch toggle gets wrapped into a one-field
    // `NotificationSettingsPatch` so the user can change one category
    // without re-stating the others (the update rpc applies only
    // `Some(_)` fields). The wire-side category name
    // is the snake_case string from the Slint global.
    //
    // Tray-offline → warn + no-op. The settings pane already
    // disables the switches when `Tray.available == false`; this
    // guard is the defense for a race where the switch was clicked
    // just before the tray disappeared.
    // -----------------------------------------------------------------
    let tray_global = app.global::<Tray>();
    let t = tray.clone();
    tray_global.on_set_notification(move |category, enabled| {
        // Fire-and-forget the rpc write. The tray republishes its
        // settings key, which `StateWatcher` turns into a
        // `TrayNotificationSettingsChanged` refresh that pushes the
        // canonical body back into `Tray.notifications`. That refresh
        // reads the tray's live value, so the settings pane reflects
        // the new state even after a pane rebuild — no optimistic
        // local write needed.
        let t = t.clone();
        let category = category.to_string();
        tokio::spawn(async move {
            let guard = t.read().await;
            let Some(client) = guard.as_ref() else {
                warn!(category = %category, "set-notification: tray service unavailable");
                return;
            };
            let body = build_notification_update(&category, enabled);
            if let Err(e) = client.update_notification_settings(body).await {
                warn!(category = %category, enabled, error = %e, "notification settings update failed");
            }
        });
    });

    let t = tray;
    tray_global.on_send_test_notification(move || {
        let t = t.clone();
        tokio::spawn(async move {
            let guard = t.read().await;
            let Some(client) = guard.as_ref() else {
                warn!("send-test-notification: tray service unavailable");
                return;
            };
            if let Err(e) = client.send_test_notification().await {
                warn!(error = %e, "test notification failed");
            }
        });
    });
}

/// Wrap a single (category, enabled) pair into a
/// `NotificationSettingsPatch`. Unknown category names produce an
/// empty patch (a no-op update),
/// not a panic — the wire identifiers are settings-pane–controlled,
/// so an unrecognized string here would indicate a missed Slint /
/// Rust sync we'd want to log rather than crash on.
/// The Connector select's choices from the daemon's display list: the
/// connectors a pick sets, in their stable spelling, and their labels,
/// each led by the automatic choice. A label is the daemon's short name
/// for the connector and, for a connected display, the display's own
/// name, since the connector names alone don't say what is plugged in
/// where.
fn display_choices(displays: &[tisvlay::Display]) -> (Vec<SharedString>, Vec<SharedString>) {
    let mut names = vec![SharedString::default()];
    let mut labels = vec![SharedString::from(gettext("Automatic"))];
    for display in displays {
        let shown = match (display.connected, &display.name) {
            (true, Some(name)) => name.clone(),
            (true, None) => gettext("connected"),
            (false, _) => gettext("disconnected"),
        };
        names.push(SharedString::from(display.connector.as_str()));
        labels.push(SharedString::from(format!("{} · {shown}", display.label)));
    }
    (names, labels)
}

/// Fetch the daemon's display list into the `Daemon` global, on the
/// caller's task: the row renders from the mirrored setting meanwhile.
/// A failed fetch keeps the last list.
async fn refresh_displays(daemon: &DaemonClient, app_weak: &slint::Weak<AppWindow>) {
    let displays = match daemon.displays().await {
        Ok(displays) => displays,
        Err(e) => {
            warn!(error = %error_text(&e), "couldn't list the displays");
            return;
        }
    };
    let (names, labels) = display_choices(&displays);
    on_ui(app_weak, move |app| {
        let global = app.global::<Daemon>();
        global.set_display_names(ModelRc::new(VecModel::from(names)));
        global.set_display_labels(ModelRc::new(VecModel::from(labels)));
    });
}

fn build_notification_update(category: &str, enabled: bool) -> NotificationSettingsPatch {
    let mut patch = NotificationSettingsPatch::default();
    match NotificationCategory::from_key(category) {
        Some(cat) => cat.set(&mut patch, enabled),
        None => warn!(category = %category, "Unknown notification category from Slint"),
    }
    patch
}

fn register_volume_callback(daemon: &Daemon, dispatch: impl Fn(String, u8) + 'static) {
    daemon.on_set_volume(move |tv_id, value| {
        dispatch(tv_id.to_string(), value.clamp(0, 100) as u8);
    });
}

fn register_mute_callback(daemon: &Daemon, dispatch: impl Fn(String, bool) + 'static) {
    daemon.on_set_mute(move |tv_id, muted| dispatch(tv_id.to_string(), muted));
}

fn register_backlight_callback(daemon: &Daemon, dispatch: impl Fn(String, u8) + 'static) {
    daemon.on_set_backlight(move |tv_id, value| {
        dispatch(tv_id.to_string(), value.clamp(0, 100) as u8);
    });
}

fn register_screen_callback(daemon: &Daemon, dispatch: impl Fn(String, bool) + 'static) {
    daemon.on_set_screen(move |tv_id, on| dispatch(tv_id.to_string(), on));
}

fn register_input_callback(daemon: &Daemon, dispatch: impl Fn(String, String) + 'static) {
    daemon.on_switch_input(move |tv_id, input_id| {
        dispatch(tv_id.to_string(), input_id.to_string());
    });
}

#[cfg(test)]
mod notification_key_tests {
    use super::{NotificationCategory, build_notification_update};
    use tisvlay::NotificationSettingsPatch;

    /// The settings pane's `Daemon.set-notification("<key>", …)` string
    /// literals are a stringly-typed contract with
    /// [`NotificationCategory::from_key`]: a typo on either side makes a
    /// switch a silent no-op (the GUI handler warn-logs and applies an
    /// all-`None` body). Guard the boundary by parsing the literals out
    /// of the Slint source at test time and asserting they map onto
    /// exactly the category set — every category has a row, every row
    /// names a real category.
    #[test]
    fn slint_notification_keys_match_core() {
        const SLINT: &str = include_str!("../../tisvlay-gui/ui/components/settings_pane.slint");
        const MARKER: &str = "set-notification(\"";

        let mut covered = Vec::new();
        for (idx, _) in SLINT.match_indices(MARKER) {
            let rest = &SLINT[idx + MARKER.len()..];
            let key = rest.split('"').next().expect("opening quote has a close");
            let cat = NotificationCategory::from_key(key)
                .unwrap_or_else(|| panic!("Slint key {key:?} has no NotificationCategory"));
            covered.push(cat);
        }

        // Every category appears exactly once; no extras, none missing.
        for cat in NotificationCategory::ALL {
            let count = covered.iter().filter(|&&c| c == cat).count();
            assert_eq!(
                count, 1,
                "category {cat:?} should have exactly one Slint row"
            );
        }
        assert_eq!(
            covered.len(),
            NotificationCategory::ALL.len(),
            "settings pane has a notification row with no matching category"
        );
    }

    #[test]
    fn notification_update_sets_only_the_named_category() {
        for category in NotificationCategory::ALL {
            let mut expected = NotificationSettingsPatch::default();
            category.set(&mut expected, false);
            assert_eq!(build_notification_update(category.key(), false), expected);
        }
        assert_eq!(
            build_notification_update("unknown", true),
            NotificationSettingsPatch::default()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;

    #[track_caller]
    fn wait_for_ui(app: &AppWindow, ready: impl Fn(&AppWindow) -> bool + 'static) {
        let completed = std::rc::Rc::new(std::cell::Cell::new(false));
        let completed_in_timer = completed.clone();
        let weak = app.as_weak();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let quit = std::cell::Cell::new(false);
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_millis(5),
            move || {
                // Quit once: a second quit, queued by a tick that fires
                // before the loop has stopped, would end the next wait's
                // loop as it starts.
                if quit.get() {
                    return;
                }
                if ready(&weak.upgrade().unwrap()) {
                    completed_in_timer.set(true);
                    quit.set(true);
                    slint::quit_event_loop().unwrap();
                } else if std::time::Instant::now() >= deadline {
                    quit.set(true);
                    slint::quit_event_loop().unwrap();
                }
            },
        );
        slint::run_event_loop().unwrap();
        assert!(
            completed.get(),
            "UI condition did not become true within ten seconds; daemon available: {}, TVs: {:?}",
            app.get_daemon_available(),
            app.get_tvs()
                .iter()
                .map(|row| (row.uuid, row.name, row.connected))
                .collect::<Vec<_>>()
        );
    }

    fn expect_toast(app: &AppWindow, invoke: impl FnOnce(), expected: &'static str) {
        app.global::<Toast>().set_message(SharedString::default());
        invoke();
        wait_for_ui(app, move |app| {
            app.global::<Toast>().get_message().contains(expected)
        });
    }

    fn expect_tv_error(app: &AppWindow, invoke: impl FnOnce(), expected: &'static str) {
        app.global::<Errors>().set_tvs(ErrorState::default());
        invoke();
        wait_for_ui(app, move |app| {
            app.global::<Errors>().get_tvs().title == expected
        });
        assert!(!app.global::<Errors>().get_tvs().message.is_empty());
    }

    async fn wait_for_tvs(daemon: &DaemonClient, ready: impl Fn(&[tisvlay::TvInfo]) -> bool) {
        let mut watcher = tisvlay::StateWatcher::new(daemon, None, None, Default::default());
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if ready(&daemon.list_tvs().unwrap()) {
                    break;
                }
                watcher.next().await.expect("state watcher remains open");
            }
        })
        .await
        .expect("daemon state condition did not become true within ten seconds");
    }

    async fn wait_for_system_profile(
        daemon: &Arc<DaemonClient>,
        editor: &ProfileEditor,
        app: &AppWindow,
        id: uuid::Uuid,
        ready: impl Fn(&serde_json::Value) -> bool,
    ) {
        let mut watcher = tisvlay::StateWatcher::new(daemon, None, None, Default::default());
        let mut observed = serde_json::Value::Null;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let bodies = daemon.list_system_profile_bodies();
                if let Some(body) = bodies.get(&id) {
                    observed = serde_json::to_value(body).unwrap();
                    if ready(&observed) {
                        break;
                    }
                }
                watcher
                    .next()
                    .await
                    .expect("profile state watcher remains open");
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!("system profile did not reach expected state; observed {observed}")
        });
        profiles::handle_system_changed(editor.clone(), daemon.clone(), app.as_weak(), id).await;
    }

    async fn wait_for_user_profile(
        daemon: &DaemonClient,
        session: &Arc<RwLock<Option<SessionClient>>>,
        editor: &ProfileEditor,
        app: &AppWindow,
        id: uuid::Uuid,
        ready: impl Fn(&serde_json::Value) -> bool,
    ) {
        let client = session.read().await.as_ref().unwrap().clone();
        let mut watcher =
            tisvlay::StateWatcher::new(daemon, Some(&client), None, Default::default());
        let mut observed = serde_json::Value::Null;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let bodies = client.list_user_profile_bodies();
                if let Some(body) = bodies.get(&id) {
                    observed = serde_json::to_value(body).unwrap();
                    if ready(&observed) {
                        break;
                    }
                }
                watcher
                    .next()
                    .await
                    .expect("user profile watcher remains open");
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!("user profile did not reach expected state; observed {observed}")
        });
        profiles::handle_user_changed(editor.clone(), session.clone(), app.as_weak(), id).await;
    }

    /// Wait until system profile `id` leaves the daemon mirror: a delete
    /// rpc can reply before the deletion's sample arrives.
    async fn wait_for_system_profile_removed(daemon: &DaemonClient, id: uuid::Uuid) {
        let mut watcher = tisvlay::StateWatcher::new(daemon, None, None, Default::default());
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while daemon.list_system_profile_bodies().contains_key(&id) {
                watcher
                    .next()
                    .await
                    .expect("profile state watcher remains open");
            }
        })
        .await
        .expect("system profile still mirrored after ten seconds");
    }

    /// User-side mirror of [`wait_for_system_profile_removed`].
    async fn wait_for_user_profile_removed(
        daemon: &DaemonClient,
        client: &SessionClient,
        id: uuid::Uuid,
    ) {
        let mut watcher =
            tisvlay::StateWatcher::new(daemon, Some(client), None, Default::default());
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while client.list_user_profile_bodies().contains_key(&id) {
                watcher
                    .next()
                    .await
                    .expect("user profile watcher remains open");
            }
        })
        .await
        .expect("user profile still mirrored after ten seconds");
    }

    async fn watcher_refreshes_services_and_models() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("watch.sock");
        let user_socket = directory.path().join("watch-user.sock");
        let daemon = Arc::new(DaemonClient::connect(&socket, "main").await.unwrap());
        let session_client = SessionClient::connect(&user_socket, "main").await.unwrap();
        let tray_client = TrayClient::connect(&user_socket, "main").await.unwrap();
        let session = Arc::new(RwLock::new(Some(session_client.clone())));
        let tray = Arc::new(RwLock::new(Some(tray_client.clone())));
        let editor = new_editor();
        let vendors = Arc::new(std::sync::RwLock::new(Vec::new()));
        let app = AppWindow::new().unwrap();
        app.set_daemon_available(true);
        app.global::<Profiles>().set_session_available(true);
        app.global::<Tray>().set_available(true);
        let watcher = tokio::spawn(state_watch::watch(
            daemon.clone(),
            session.clone(),
            tray.clone(),
            Reconcilers::default(),
            app.as_weak(),
            vendors.clone(),
            editor.clone(),
        ));
        wait_for_ui(&app, |app| {
            !app.get_daemon_available()
                && !app.global::<Profiles>().get_session_available()
                && !app.global::<Tray>().get_available()
        });
        let (connector, discovery, _mock) = tisvlay_mock::new_test_parts();
        let stack = tisvlay_daemon::serve(
            &socket,
            "main",
            vec![
                tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
                    .with_discovery(Arc::new(discovery)),
            ],
            None,
        )
        .await
        .unwrap();
        wait_for_ui(&app, |app| {
            app.get_daemon_available()
                && app
                    .global::<PairingWizard>()
                    .get_supported_vendors()
                    .row_count()
                    == 1
        });
        assert_eq!(
            app.global::<PairingWizard>()
                .get_supported_vendors()
                .row_data(0)
                .unwrap()
                .name,
            "Mock"
        );
        assert!(!vendors.read().unwrap().is_empty());
        let tv = daemon
            .pair_tv(
                "Watcher TV",
                "mock",
                serde_json::from_value(
                    serde_json::json!({"address": "mock://watcher", "pairing": "accept"}),
                )
                .unwrap(),
                false,
            )
            .await
            .unwrap()
            .id;
        wait_for_ui(&app, |app| {
            app.get_tvs()
                .iter()
                .any(|row| row.name == "Watcher TV" && row.connected)
        });
        assert_eq!(app.get_tvs_connected_count(), 1);
        daemon.set_volume(tv, 73).await.unwrap();
        wait_for_ui(&app, |app| app.get_tvs().iter().any(|row| row.volume == 73));
        let profile = daemon.create_system_profile("Watcher work").await.unwrap();
        wait_for_ui(&app, move |app| {
            app.global::<Profiles>()
                .get_system()
                .iter()
                .any(|row| row.uuid == profile.to_string())
        });
        app.global::<Profiles>()
            .set_selected_kind(ProfileKind::System);
        app.global::<Profiles>()
            .set_selected_uuid(profile.to_string().into());
        profiles::select(
            editor.clone(),
            daemon.clone(),
            session.clone(),
            app.as_weak(),
            EditorKind::System,
            profile,
        )
        .await;
        wait_for_ui(&app, move |app| {
            app.global::<Profiles>().get_selected_uuid() == profile.to_string()
        });
        let mut body = daemon.get_system_profile(profile).unwrap();
        body.name = "Watcher work renamed".into();
        body.on_startup = Some(tisvlay_core::EventAction::Plain(
            tisvlay_core::SessionAction::ScreenOff,
        ));
        daemon.update_system_profile(profile, body).await.unwrap();
        wait_for_ui(&app, |app| {
            let profiles = app.global::<Profiles>();
            profiles.get_selected_row().name == "Watcher work renamed"
                && profiles
                    .get_editor_fields()
                    .iter()
                    .any(|row| row.field_name == "on_startup" && row.current_value == "screen_off")
        });
        daemon.delete_system_profile(profile).await.unwrap();
        wait_for_ui(&app, move |app| {
            let profiles = app.global::<Profiles>();
            profiles.get_selected_uuid().is_empty()
                && !profiles
                    .get_system()
                    .iter()
                    .any(|row| row.uuid == profile.to_string())
        });
        let session_stack = tisvlay_session::serve(tisvlay_session::SessionOptions {
            system_socket: socket.clone(),
            user_socket: user_socket.clone(),
            site: "main".into(),
            store: None,
            sunshine: tisvlay_session::sunshine::StaticProbe::absent(),
        })
        .await
        .unwrap();
        wait_for_ui(&app, |app| app.global::<Profiles>().get_session_available());
        let user_profile = session_client
            .create_user_profile("Watcher personal")
            .await
            .unwrap();
        wait_for_ui(&app, move |app| {
            app.global::<Profiles>()
                .get_user()
                .iter()
                .any(|row| row.uuid == user_profile.to_string())
        });
        app.global::<Profiles>()
            .set_selected_kind(ProfileKind::User);
        app.global::<Profiles>()
            .set_selected_uuid(user_profile.to_string().into());
        profiles::select(
            editor.clone(),
            daemon.clone(),
            session.clone(),
            app.as_weak(),
            EditorKind::User,
            user_profile,
        )
        .await;
        let mut user_body = session_client.get_user_profile(user_profile).unwrap();
        user_body.name = "Watcher personal renamed".into();
        user_body.locked_idle_timeout_seconds = Some(123);
        session_client
            .update_user_profile(user_profile, user_body)
            .await
            .unwrap();
        wait_for_ui(&app, |app| {
            let profiles = app.global::<Profiles>();
            profiles.get_selected_row().name == "Watcher personal renamed"
                && profiles.get_editor_fields().iter().any(|row| {
                    row.field_name == "locked_idle_timeout_seconds" && row.number_value == 123
                })
        });
        session_client
            .delete_user_profile(user_profile)
            .await
            .unwrap();
        wait_for_ui(&app, move |app| {
            let profiles = app.global::<Profiles>();
            profiles.get_selected_uuid().is_empty()
                && !profiles
                    .get_user()
                    .iter()
                    .any(|row| row.uuid == user_profile.to_string())
        });

        let tray_path = directory.path().join("watch-tray.toml");
        let link = zenoh::open(tisvlay_protocol::bootstrap::client_config(&user_socket).unwrap())
            .await
            .unwrap();
        let (notifier, _notifications) = tisvlay_tray::notify::Notifier::capturing(
            tisvlay_tray::notify::load_settings(&tray_path).unwrap(),
        );
        let tray_service = tokio::spawn(tisvlay_tray::notify::serve_settings(
            link,
            "main".into(),
            tray_path.clone(),
            notifier,
        ));
        wait_for_ui(&app, |app| app.global::<Tray>().get_available());
        tray_client
            .update_notification_settings(NotificationSettingsPatch {
                tv_wake: Some(false),
                ..Default::default()
            })
            .await
            .unwrap();
        wait_for_ui(&app, |app| {
            !app.global::<Tray>().get_notifications().tv_wake
        });
        assert!(app.global::<Tray>().get_notifications().tv_pairing);
        tray_service.abort();
        assert!(tray_service.await.unwrap_err().is_cancelled());
        wait_for_ui(&app, |app| !app.global::<Tray>().get_available());
        let link = zenoh::open(tisvlay_protocol::bootstrap::client_config(&user_socket).unwrap())
            .await
            .unwrap();
        let (notifier, _notifications) = tisvlay_tray::notify::Notifier::capturing(
            tisvlay_tray::notify::load_settings(&tray_path).unwrap(),
        );
        let tray_restarted = tokio::spawn(tisvlay_tray::notify::serve_settings(
            link,
            "main".into(),
            tray_path,
            notifier,
        ));
        wait_for_ui(&app, |app| {
            app.global::<Tray>().get_available()
                && !app.global::<Tray>().get_notifications().tv_wake
        });
        tray_client
            .update_notification_settings(NotificationSettingsPatch {
                tv_pairing: Some(false),
                ..Default::default()
            })
            .await
            .unwrap();
        wait_for_ui(&app, |app| {
            !app.global::<Tray>().get_notifications().tv_pairing
        });
        tray_restarted.abort();
        assert!(tray_restarted.await.unwrap_err().is_cancelled());
        wait_for_ui(&app, |app| !app.global::<Tray>().get_available());
        drop(session_stack);
        wait_for_ui(&app, |app| {
            !app.global::<Profiles>().get_session_available()
        });
        daemon.remove_tv(tv).await.unwrap();
        wait_for_ui(&app, |app| {
            app.get_tvs().row_count() == 0 && app.get_tvs_connected_count() == 0
        });
        daemon
            .pair_tv(
                "Before restart",
                "mock",
                serde_json::from_value(
                    serde_json::json!({"address": "mock://before", "pairing": "accept"}),
                )
                .unwrap(),
                false,
            )
            .await
            .unwrap();
        wait_for_ui(&app, |app| {
            app.get_tvs()
                .iter()
                .any(|row| row.name == "Before restart" && row.connected)
        });
        stack.run_until(std::future::ready(())).await.unwrap();
        wait_for_ui(&app, |app| {
            !app.get_daemon_available()
                && app.get_tvs().row_count() == 0
                && app.get_tvs_connected_count() == 0
        });
        let (connector, discovery, _mock) = tisvlay_mock::new_test_parts();
        let restarted = tisvlay_daemon::serve(
            &socket,
            "main",
            vec![
                tisvlay_daemon::VendorReg::new("mock", "Mock restarted", Arc::new(connector))
                    .with_discovery(Arc::new(discovery)),
            ],
            None,
        )
        .await
        .unwrap();
        wait_for_ui(&app, |app| {
            app.get_daemon_available()
                && app.get_tvs().row_count() == 0
                && app
                    .global::<PairingWizard>()
                    .get_supported_vendors()
                    .iter()
                    .any(|row| row.name == "Mock restarted")
        });
        let after = daemon
            .pair_tv(
                "After restart",
                "mock",
                serde_json::from_value(
                    serde_json::json!({"address": "mock://after", "pairing": "accept"}),
                )
                .unwrap(),
                false,
            )
            .await
            .unwrap()
            .id;
        wait_for_ui(&app, move |app| {
            app.get_tvs().row_count() == 1
                && app.get_tvs().iter().any(|row| {
                    row.uuid == after.to_string() && row.name == "After restart" && row.connected
                })
        });
        watcher.abort();
        assert!(watcher.await.unwrap_err().is_cancelled());
        restarted.run_until(std::future::ready(())).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn registered_callbacks_round_trip_gui_workflows() {
        i_slint_backend_testing::init_integration_test_with_system_time();
        edit_pane::tests::worker_ui_updates_apply_on_the_event_loop();
        dbus::tests::warm_activation_uses_the_window_not_the_cold_token_slot();
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let (connector, discovery, _mock) = tisvlay_mock::new_test_parts();
        let _stack = tisvlay_daemon::serve(
            &socket,
            "main",
            vec![
                tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
                    .with_discovery(Arc::new(discovery)),
            ],
            None,
        )
        .await
        .unwrap();
        ENDPOINTS.get_or_init(|| Endpoints {
            system_socket: socket.clone(),
            user_socket: Some(directory.path().join("session.sock")),
            site: "main".into(),
        });
        let daemon = Arc::new(DaemonClient::connect(&socket, "main").await.unwrap());
        let mut watcher = tisvlay::StateWatcher::new(&daemon, None, None, Default::default());
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !daemon.is_available() {
                watcher.next().await.unwrap();
            }
        })
        .await
        .unwrap();
        let session = Arc::new(RwLock::new(None));
        let tray_clients = Arc::new(RwLock::new(None));
        let editor = new_editor();
        let app = AppWindow::new().unwrap();
        let generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let entries: WizardEntries = Arc::new(Mutex::new(Vec::new()));
        let nav = nav::wire(&app, daemon.clone(), session.clone(), editor.clone());
        register_callbacks(
            &app,
            daemon.clone(),
            session.clone(),
            tray_clients.clone(),
            Reconcilers::default(),
            entries.clone(),
            generation.clone(),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            editor.clone(),
            &nav,
        );
        let wizard = app.global::<PairingWizard>();
        wizard.set_active(true);
        wizard.set_step(1);
        wizard.invoke_step_next();
        assert_eq!(wizard.get_step(), 1);
        wizard.set_selected_index(99);
        wizard.invoke_step_next();
        assert_eq!(wizard.get_step(), 1);

        wizard.set_discovered(ModelRc::new(VecModel::from(vec![WizardDiscoveredTv {
            vendor: "mock".into(),
            address: "mock://office".into(),
            hw_model: "Test TV".into(),
            ..Default::default()
        }])));
        wizard.invoke_selected_changed(0);
        assert_eq!(wizard.get_selected_vendor(), "mock");
        assert_eq!(wizard.get_selected_vendor_name(), "mock");
        assert_eq!(wizard.get_selected_address(), "mock://office");
        assert_eq!(wizard.get_selected_hw_model(), "Test TV");
        wizard.invoke_selected_changed(-1);
        assert!(wizard.get_selected_vendor().is_empty());
        assert!(wizard.get_selected_vendor_name().is_empty());
        assert!(wizard.get_selected_address().is_empty());
        assert!(wizard.get_selected_hw_model().is_empty());
        wizard.invoke_manual_ip_edited("192.0.2.10".into());
        assert_eq!(wizard.get_manual_ip(), "192.0.2.10");

        wizard.set_schema_fields(ModelRc::new(VecModel::from(vec![PairingFieldRow {
            name: "address".into(),
            field_type: "string".into(),
            required: true,
            autofilled: true,
            ..Default::default()
        }])));
        wizard.invoke_field_value_edited(0, "".into());
        assert!(!wizard.get_schema_valid());
        wizard.invoke_field_value_edited(0, "mock://office".into());
        assert!(wizard.get_schema_valid());
        let row = wizard.get_schema_fields().row_data(0).unwrap();
        assert_eq!(row.value, "mock://office");
        assert_eq!(row.state, "valid");
        assert!(!row.autofilled);
        wizard.invoke_field_value_edited(99, "ignored".into());
        assert_eq!(wizard.get_schema_fields().row_data(0).unwrap(), row);

        wizard.set_step(2);
        wizard.set_tv_name(SharedString::default());
        wizard.invoke_step_next();
        assert_eq!(wizard.get_step(), 2);
        wizard.set_step(3);
        wizard.set_pair_phase("awaiting_tv".into());
        wizard.invoke_step_next();
        assert_eq!(wizard.get_step(), 3);
        wizard.set_pair_phase("complete".into());
        wizard.invoke_step_next();
        assert_eq!(wizard.get_step(), 4);
        wizard.invoke_step_back();
        assert_eq!(wizard.get_step(), 3);
        wizard.invoke_back_to_discovery();
        assert_eq!(wizard.get_step(), 1);
        assert!(wizard.get_pair_phase().is_empty());
        wizard.invoke_step_back();
        assert_eq!(wizard.get_step(), 1);
        wizard.set_mac_notice("differs".into());
        wizard.invoke_keep_configured_mac();
        assert!(wizard.get_mac_notice().is_empty());
        wizard.invoke_cancel();
        assert!(!wizard.get_active());
        assert_eq!(generation.load(std::sync::atomic::Ordering::SeqCst), 1);
        wizard.set_active(true);
        wizard.invoke_finish();
        assert!(!wizard.get_active());
        assert_eq!(generation.load(std::sync::atomic::Ordering::SeqCst), 2);

        app.invoke_navigate(Pane::About);
        assert_eq!(app.get_active_pane(), Pane::About);
        app.invoke_navigate(Pane::Tvs);
        app.invoke_nav_back();
        assert_eq!(app.get_active_pane(), Pane::About);
        app.invoke_nav_forward();
        assert_eq!(app.get_active_pane(), Pane::Tvs);

        entries.lock().push(WizardEntry {
            id: "office".into(),
            name: "Office".into(),
            vendor: "mock".into(),
            address: "mock://office".into(),
            vendor_data: HashMap::from([
                ("address".into(), "mock://office".into()),
                ("pairing".into(), "accept".into()),
            ]),
            ..Default::default()
        });
        wizard.set_active(true);
        wizard.set_selected_index(0);
        wizard.invoke_step_next();
        assert_eq!(wizard.get_step(), 2);
        wait_for_ui(&app, |app| app.global::<PairingWizard>().get_schema_valid());
        assert_eq!(wizard.get_tv_name(), "Office");
        assert_eq!(wizard.get_selected_vendor(), "mock");
        wizard.set_managed(false);
        wizard.invoke_step_next();
        assert_eq!(wizard.get_step(), 3);
        wait_for_ui(&app, |app| {
            app.global::<PairingWizard>().get_pair_phase() == "complete"
        });
        let tv: uuid::Uuid = wizard.get_pair_tv_id().parse().unwrap();
        wizard.invoke_step_next();
        assert_eq!(wizard.get_step(), 4);
        wizard.invoke_finish();
        assert!(!wizard.get_active());
        wait_for_tvs(&daemon, |tvs| {
            tvs.iter().any(|info| info.uuid == tv && info.connected)
        })
        .await;
        app.set_tvs(ModelRc::new(VecModel::from(vec![TvViewModel {
            uuid: tv.to_string().into(),
            name: "Office".into(),
            vendor: "mock".into(),
            ..Default::default()
        }])));
        // An edit opens on the TV shown.
        app.set_selected_tv_index(0);
        let edit = app.global::<EditPane>();
        edit.invoke_start(tv.to_string().into());
        wait_for_ui(&app, |app| {
            !app.global::<EditPane>().get_tv_uuid().is_empty()
        });
        assert_eq!(edit.get_name(), "Office");
        assert!(edit.get_fields().row_count() > 0);
        edit.invoke_name_edited("Renamed office".into());
        assert!(edit.get_valid());
        edit.invoke_save();
        assert!(edit.get_saving());
        wait_for_ui(&app, |app| {
            app.global::<EditPane>().get_tv_uuid().is_empty()
        });
        assert!(!edit.get_saving());
        assert!(edit.get_error().is_empty());
        wait_for_tvs(&daemon, |tvs| {
            tvs.iter()
                .any(|info| info.uuid == tv && info.name == "Renamed office")
        })
        .await;

        let controls = app.global::<Daemon>();
        // The inputs are a key of their own, which the waits above
        // didn't cover.
        wait_for_tvs(&daemon, |tvs| {
            tvs.iter()
                .any(|info| info.uuid == tv && info.inputs.len() > 1)
        })
        .await;
        let input = daemon
            .list_tvs()
            .unwrap()
            .into_iter()
            .find(|info| info.uuid == tv)
            .expect("the wait above saw this TV")
            .inputs[1]
            .0
            .clone();
        controls.invoke_set_volume(tv.to_string().into(), 64);
        controls.invoke_set_backlight(tv.to_string().into(), 24);
        controls.invoke_set_mute(tv.to_string().into(), true);
        controls.invoke_switch_input(tv.to_string().into(), input.clone().into());
        wait_for_tvs(&daemon, |tvs| {
            tvs.iter().any(|info| {
                info.uuid == tv
                    && info.volume == Some(64)
                    && info.backlight == Some(24)
                    && info.muted == Some(true)
                    && info.current_input.as_ref() == Some(&input)
            })
        })
        .await;
        controls.invoke_set_screen(tv.to_string().into(), false);
        wait_for_tvs(&daemon, |tvs| {
            tvs.iter().any(|info| info.uuid == tv && !info.is_screen_on)
        })
        .await;
        controls.invoke_set_screen(tv.to_string().into(), true);
        wait_for_tvs(&daemon, |tvs| {
            tvs.iter().any(|info| info.uuid == tv && info.is_screen_on)
        })
        .await;
        controls.invoke_set_primary_input(tv.to_string().into(), input.clone().into());
        wait_for_tvs(&daemon, |tvs| {
            tvs.iter()
                .any(|info| info.uuid == tv && info.primary_input == input)
        })
        .await;
        controls.invoke_set_display_connector(
            tv.to_string().into(),
            "pci-0000:01:00.0/HDMI-A-1".into(),
        );
        wait_for_tvs(&daemon, |tvs| {
            tvs.iter().any(|info| {
                info.uuid == tv && info.display_connector == "pci-0000:01:00.0/HDMI-A-1"
            })
        })
        .await;
        controls.invoke_set_display_connector(tv.to_string().into(), "".into());
        wait_for_tvs(&daemon, |tvs| {
            tvs.iter()
                .any(|info| info.uuid == tv && info.display_connector.is_empty())
        })
        .await;
        // The rig's daemon watches no displays: the automatic choice alone.
        controls.invoke_refresh_displays();
        wait_for_ui(&app, |app| {
            let global = app.global::<Daemon>();
            global.get_display_names().row_count() == 1
                && global.get_display_labels().row_data(0).as_deref() == Some("Automatic")
        });

        // A power-on to an off TV rides a wake: the row follows its phases
        // to the terminal one, holds it, then clears.
        let phase = move |app: &AppWindow| {
            find_tv_by_uuid(&app.get_tvs(), &tv.to_string())
                .map(|row| row.power_cycle_phase.to_string())
                .unwrap_or_default()
        };
        controls.invoke_power_off(tv.to_string().into());
        wait_for_tvs(&daemon, |tvs| {
            tvs.iter().any(|info| info.uuid == tv && !info.connected)
        })
        .await;
        controls.invoke_power_on(tv.to_string().into());
        wait_for_ui(&app, move |app| phase(app) == "connected");
        wait_for_ui(&app, move |app| phase(app).is_empty());
        // One to a TV that's on has no wake behind it, and mustn't replay
        // the last wake's phase.
        controls.invoke_power_on(tv.to_string().into());
        let shown = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = shown.clone();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(1);
        wait_for_ui(&app, move |app| {
            seen.set(seen.get() || !phase(app).is_empty());
            std::time::Instant::now() >= until
        });
        assert!(!shown.get(), "a power-on with no wake showed a phase");

        let profiles = app.global::<Profiles>();
        profiles.invoke_confirm_create(ProfileKind::System, "Work".into());
        wait_for_ui(&app, |app| {
            !app.global::<Profiles>().get_selected_uuid().is_empty()
        });
        let original = profiles.get_selected_uuid();
        let original_id: uuid::Uuid = original.parse().unwrap();
        wait_for_system_profile(&daemon, &editor, &app, original_id, |body| {
            body["name"] == "Work"
        })
        .await;
        profiles.invoke_confirm_duplicate(
            ProfileKind::System,
            original.clone(),
            "Work copy".into(),
        );
        let original_for_wait = original.clone();
        wait_for_ui(&app, move |app| {
            app.global::<Profiles>().get_selected_uuid() != original_for_wait
        });
        let duplicate = profiles.get_selected_uuid();
        let duplicate_id: uuid::Uuid = duplicate.parse().unwrap();
        wait_for_system_profile(&daemon, &editor, &app, duplicate_id, |body| {
            body["name"] == "Work copy"
        })
        .await;
        profiles.invoke_value_edited("on_startup".into(), "screen_off".into());
        wait_for_system_profile(&daemon, &editor, &app, duplicate_id, |body| {
            body["on_startup"] == "screen_off"
        })
        .await;
        profiles.invoke_restore_edited("on_startup".into(), true);
        wait_for_system_profile(&daemon, &editor, &app, duplicate_id, |body| {
            body["on_startup"]["restore_input"] == true
        })
        .await;
        profiles.invoke_stream_gated("on_startup".into(), true);
        wait_for_system_profile(&daemon, &editor, &app, duplicate_id, |body| {
            body["on_startup"]["restore_input"] == true
                && body["on_startup"]["while_streaming"] == true
        })
        .await;
        profiles.invoke_reset_field("on_startup".into());
        wait_for_system_profile(&daemon, &editor, &app, duplicate_id, |body| {
            body["on_startup"].is_null()
        })
        .await;
        profiles.invoke_value_edited_number("idle_timeout_seconds".into(), 90);
        wait_for_system_profile(&daemon, &editor, &app, duplicate_id, |body| {
            body["idle_timeout_seconds"] == 90
        })
        .await;
        profiles.invoke_rename_selected("Work renamed".into());
        wait_for_system_profile(&daemon, &editor, &app, duplicate_id, |body| {
            body["name"] == "Work renamed"
        })
        .await;
        profiles.invoke_reset_all();
        wait_for_system_profile(&daemon, &editor, &app, duplicate_id, |body| {
            body["name"] == "Work renamed" && body["idle_timeout_seconds"].is_null()
        })
        .await;
        assert_eq!(
            daemon.list_system_profile_bodies()[&original_id].name,
            "Work"
        );
        controls.invoke_set_system_profile(tv.to_string().into(), original_id.to_string().into());
        wait_for_tvs(&daemon, |tvs| {
            tvs.iter()
                .any(|info| info.uuid == tv && info.system_profile == Some(original_id))
        })
        .await;
        profiles.invoke_confirm_delete(ProfileKind::System, duplicate);
        wait_for_ui(&app, |app| {
            app.global::<Profiles>().get_selected_uuid().is_empty()
        });
        wait_for_system_profile_removed(&daemon, duplicate_id).await;

        profiles.invoke_open_tv(tv.to_string().into());
        assert_eq!(app.get_active_pane(), Pane::Tvs);
        assert_eq!(app.get_selected_tv_index(), 0);
        controls.invoke_set_user_profile(
            tv.to_string().into(),
            uuid::Uuid::new_v4().to_string().into(),
        );
        wait_for_ui(&app, |app| {
            app.global::<Errors>().get_tvs().title == "Session service unavailable"
        });
        controls.invoke_set_system_profile(
            tv.to_string().into(),
            uuid::Uuid::new_v4().to_string().into(),
        );
        wait_for_ui(&app, |app| {
            app.global::<Errors>().get_tvs().title == "Couldn't change system profile"
        });
        controls.invoke_set_mute("not-a-uuid".into(), true);
        wait_for_ui(&app, |app| {
            app.global::<Errors>().get_tvs().title == "Couldn't change mute"
        });
        assert!(
            app.global::<Errors>()
                .get_tvs()
                .message
                .contains("invalid id")
        );

        edit.invoke_start(tv.to_string().into());
        wait_for_ui(&app, |app| {
            !app.global::<EditPane>().get_tv_uuid().is_empty()
        });
        let address_index = edit
            .get_fields()
            .iter()
            .position(|row| row.name == "address")
            .unwrap() as i32;
        edit.invoke_field_edited(address_index, SharedString::default());
        assert!(!edit.get_valid());
        edit.invoke_field_edited(address_index, "mock://office".into());
        assert!(edit.get_valid());
        edit.set_tv_uuid(uuid::Uuid::new_v4().to_string().into());
        edit.invoke_save();
        wait_for_ui(&app, |app| {
            let edit = app.global::<EditPane>();
            !edit.get_saving() && !edit.get_error().is_empty()
        });
        assert!(edit.get_error().contains("not-found"));
        edit.invoke_name_edited(SharedString::default());
        assert!(!edit.get_valid());
        edit.invoke_cancel();
        assert!(edit.get_tv_uuid().is_empty());
        assert!(edit.get_name().is_empty());
        assert_eq!(edit.get_fields().row_count(), 0);
        assert!(!edit.get_valid());

        let user_socket = directory.path().join("session.sock");
        let _session_stack = tisvlay_session::serve(tisvlay_session::SessionOptions {
            system_socket: socket,
            user_socket: user_socket.clone(),
            site: "main".into(),
            store: None,
            sunshine: tisvlay_session::sunshine::StaticProbe::absent(),
        })
        .await
        .unwrap();
        let client = SessionClient::connect(&user_socket, "main").await.unwrap();
        let mut watcher =
            tisvlay::StateWatcher::new(&daemon, Some(&client), None, Default::default());
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !client.is_available() {
                watcher.next().await.unwrap();
            }
        })
        .await
        .unwrap();
        *session.write().await = Some(client.clone());
        profiles.invoke_confirm_create(ProfileKind::User, "Personal".into());
        wait_for_ui(&app, |app| {
            !app.global::<Profiles>().get_selected_uuid().is_empty()
        });
        let user_profile = profiles.get_selected_uuid();
        let user_id: uuid::Uuid = user_profile.parse().unwrap();
        wait_for_user_profile(&daemon, &session, &editor, &app, user_id, |body| {
            body["name"] == "Personal"
        })
        .await;
        profiles.invoke_value_edited_bool("screencast_arms".into(), true);
        wait_for_user_profile(&daemon, &session, &editor, &app, user_id, |body| {
            body["screencast_arms"] == true
        })
        .await;
        profiles.invoke_value_edited_number("locked_idle_timeout_seconds".into(), 120);
        wait_for_user_profile(&daemon, &session, &editor, &app, user_id, |body| {
            body["locked_idle_timeout_seconds"] == 120
        })
        .await;
        profiles.invoke_value_edited("on_session_lock".into(), "screen_off".into());
        wait_for_user_profile(&daemon, &session, &editor, &app, user_id, |body| {
            body["on_session_lock"] == "screen_off"
        })
        .await;
        profiles.invoke_rename_selected("Personal renamed".into());
        wait_for_user_profile(&daemon, &session, &editor, &app, user_id, |body| {
            body["name"] == "Personal renamed"
        })
        .await;
        profiles.invoke_reset_field("on_session_lock".into());
        wait_for_user_profile(&daemon, &session, &editor, &app, user_id, |body| {
            body["on_session_lock"].is_null()
        })
        .await;
        profiles.invoke_reset_all();
        wait_for_user_profile(&daemon, &session, &editor, &app, user_id, |body| {
            body["name"] == "Personal renamed"
                && body["locked_idle_timeout_seconds"].is_null()
                && body["screencast_arms"].is_null()
        })
        .await;
        controls.invoke_set_user_profile(tv.to_string().into(), user_id.to_string().into());
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while client.get_tv_user_profile(tv) != Some(user_id) {
                watcher.next().await.unwrap();
            }
        })
        .await
        .unwrap();
        profiles.invoke_confirm_duplicate(
            ProfileKind::User,
            user_profile.clone(),
            "Personal copy".into(),
        );
        wait_for_ui(&app, move |app| {
            app.global::<Profiles>().get_selected_uuid() != user_profile
        });
        let user_copy = profiles.get_selected_uuid();
        let user_copy_id: uuid::Uuid = user_copy.parse().unwrap();
        wait_for_user_profile(&daemon, &session, &editor, &app, user_copy_id, |body| {
            body["name"] == "Personal copy"
        })
        .await;
        profiles.invoke_confirm_delete(ProfileKind::User, user_copy);
        wait_for_ui(&app, |app| {
            app.global::<Profiles>().get_selected_uuid().is_empty()
        });
        wait_for_user_profile_removed(&daemon, &client, user_copy_id).await;

        controls.invoke_request_pair();
        assert!(wizard.get_active());
        assert!(wizard.get_discovery_streaming());
        wizard.invoke_cancel();
        assert!(!wizard.get_active());
        assert!(!wizard.get_discovery_streaming());
        wizard.set_supported_vendors(ModelRc::new(VecModel::from(vec![VendorOption {
            id: "mock".into(),
            name: "Mock".into(),
            ..Default::default()
        }])));
        controls.invoke_request_pair();
        wizard.invoke_manual_add();
        assert_eq!(wizard.get_step(), 1);
        wizard.invoke_manual_ip_edited("mock://retry".into());
        wizard.invoke_manual_add();
        wait_for_ui(&app, |app| {
            let wizard = app.global::<PairingWizard>();
            wizard.get_step() == 2 && wizard.get_schema_valid()
        });
        assert!(!wizard.get_manual_lookup_streaming());
        assert_eq!(wizard.get_selected_vendor_name(), "Mock");
        assert_eq!(wizard.get_selected_address(), "mock://retry");
        let pairing_index = wizard
            .get_schema_fields()
            .iter()
            .position(|row| row.name == "pairing")
            .unwrap() as i32;
        wizard.set_tv_name("Retry TV".into());
        wizard.set_managed(false);
        wizard.invoke_field_value_edited(pairing_index, "reject".into());
        wizard.invoke_step_next();
        wait_for_ui(&app, |app| {
            app.global::<PairingWizard>().get_pair_phase() == "failed"
        });
        assert!(!wizard.get_pair_message().is_empty());
        wizard.invoke_field_value_edited(pairing_index, "accept".into());
        wizard.invoke_retry_pair();
        wait_for_ui(&app, |app| {
            app.global::<PairingWizard>().get_pair_phase() == "complete"
        });
        let retry_tv: uuid::Uuid = wizard.get_pair_tv_id().parse().unwrap();
        wizard.invoke_finish();
        let mut rows: Vec<_> = app.get_tvs().iter().collect();
        rows.push(TvViewModel {
            uuid: retry_tv.to_string().into(),
            name: "Retry TV".into(),
            vendor: "mock".into(),
            primary_descriptor: "mock://retry".into(),
            ..Default::default()
        });
        app.set_tvs(ModelRc::new(VecModel::from(rows)));
        controls.invoke_request_re_pair(retry_tv.to_string().into());
        assert_eq!(wizard.get_step(), 3);
        assert_eq!(wizard.get_tv_name(), "Retry TV");
        assert_eq!(wizard.get_selected_vendor_name(), "Mock");
        assert!(wizard.get_re_pair());
        wait_for_ui(&app, |app| {
            app.global::<PairingWizard>().get_pair_phase() == "complete"
        });
        // A re-pair has no configure step to go back to, and its Retry
        // re-pairs the same TV rather than pairing a new one.
        assert!(!wizard.get_back_enabled());
        wizard.invoke_retry_pair();
        assert_eq!(wizard.get_pair_phase(), "");
        wait_for_ui(&app, |app| {
            app.global::<PairingWizard>().get_pair_phase() == "complete"
        });
        assert_eq!(wizard.get_pair_tv_id(), retry_tv.to_string().as_str());
        wizard.set_mac_notice("differs".into());
        wizard.set_pair_tv_id(uuid::Uuid::new_v4().to_string().into());
        wizard.set_mac_reported("84:90:0A:63:A9:94".into());
        wizard.invoke_use_reported_mac();
        wait_for_ui(&app, |app| {
            !app.global::<PairingWizard>().get_mac_error().is_empty()
        });
        assert_eq!(wizard.get_mac_notice(), "differs");
        wizard.set_pair_tv_id(retry_tv.to_string().into());
        wizard.invoke_use_reported_mac();
        wait_for_ui(&app, |app| {
            app.global::<PairingWizard>().get_mac_notice() == "saved"
        });
        assert!(wizard.get_mac_error().is_empty());
        assert_eq!(
            daemon.get_tv_config(retry_tv).await.unwrap().config["mac"],
            "84:90:0A:63:A9:94"
        );
        wizard.invoke_finish();
        assert!(!wizard.get_active());

        let tray_path = directory.path().join("tray.toml");
        let tray_link =
            zenoh::open(tisvlay_protocol::bootstrap::client_config(&user_socket).unwrap())
                .await
                .unwrap();
        let (notifier, mut notifications) = tisvlay_tray::notify::Notifier::capturing(
            tisvlay_tray::notify::load_settings(&tray_path).unwrap(),
        );
        let tray_service = tokio::spawn(tisvlay_tray::notify::serve_settings(
            tray_link,
            "main".into(),
            tray_path,
            notifier,
        ));
        let tray_client = TrayClient::connect(&user_socket, "main").await.unwrap();
        let mut tray_events = tisvlay::StateWatcher::new(
            &daemon,
            Some(&client),
            Some(&tray_client),
            Default::default(),
        );
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !tray_client.is_available() {
                tray_events.next().await.unwrap();
            }
        })
        .await
        .unwrap();
        *tray_clients.write().await = Some(tray_client.clone());
        let tray_ui = app.global::<Tray>();
        tray_ui.invoke_set_notification("tv_wake".into(), false);
        tray_ui.invoke_set_notification("tv_pairing".into(), false);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let settings = tray_client.notification_settings_status().await.unwrap();
                if !settings.tv_wake && !settings.tv_pairing {
                    assert!(settings.tv_connection);
                    break;
                }
                tray_events.next().await.unwrap();
            }
        })
        .await
        .unwrap();
        tray_ui.invoke_send_test_notification();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(10), notifications.recv())
                .await
                .unwrap()
                .is_some()
        );
        controls.invoke_reload_config();
        wait_for_ui(&app, |app| {
            app.global::<Errors>().get_reload().tone == "error"
        });
        assert!(!app.global::<Errors>().get_reload().message.is_empty());

        profiles.set_selected_kind(ProfileKind::System);
        profiles.set_selected_uuid(original.clone());
        expect_toast(
            &app,
            || profiles.invoke_value_edited("missing".into(), "screen_off".into()),
            "Save change failed",
        );
        expect_toast(
            &app,
            || profiles.invoke_value_edited_number("on_startup".into(), 10),
            "Save change failed",
        );
        expect_toast(
            &app,
            || profiles.invoke_value_edited_bool("on_startup".into(), true),
            "Save change failed",
        );
        expect_toast(
            &app,
            || profiles.invoke_restore_edited("missing".into(), true),
            "Save change failed",
        );
        expect_toast(
            &app,
            || profiles.invoke_stream_gated("missing".into(), true),
            "Save change failed",
        );
        expect_toast(
            &app,
            || profiles.invoke_reset_field("missing".into()),
            "Reset field failed",
        );
        let missing = SharedString::from(uuid::Uuid::new_v4().to_string());
        profiles.set_selected_uuid(missing.clone());
        expect_toast(
            &app,
            || profiles.invoke_rename_selected("Missing".into()),
            "Rename failed",
        );
        expect_toast(&app, || profiles.invoke_reset_all(), "Reset all failed");
        expect_toast(
            &app,
            || {
                profiles.invoke_confirm_duplicate(
                    ProfileKind::System,
                    missing.clone(),
                    "Missing copy".into(),
                );
            },
            "Duplicate profile failed",
        );
        expect_toast(
            &app,
            || profiles.invoke_confirm_delete(ProfileKind::System, missing.clone()),
            "Delete profile failed",
        );
        *session.write().await = None;
        expect_toast(
            &app,
            || profiles.invoke_confirm_create(ProfileKind::User, "Unavailable".into()),
            "Create profile failed",
        );
        expect_toast(
            &app,
            || {
                profiles.invoke_confirm_duplicate(
                    ProfileKind::User,
                    missing.clone(),
                    "Unavailable".into(),
                );
            },
            "Duplicate profile failed",
        );
        expect_toast(
            &app,
            || profiles.invoke_confirm_delete(ProfileKind::User, missing.clone()),
            "Delete profile failed",
        );
        *session.write().await = Some(client.clone());

        expect_tv_error(
            &app,
            || controls.invoke_set_volume(missing.clone(), 20),
            "Couldn't change volume",
        );
        expect_tv_error(
            &app,
            || controls.invoke_set_backlight(missing.clone(), 20),
            "Couldn't change backlight",
        );
        expect_tv_error(
            &app,
            || controls.invoke_set_screen(missing.clone(), false),
            "Couldn't turn screen off",
        );
        expect_tv_error(
            &app,
            || controls.invoke_set_screen(missing.clone(), true),
            "Couldn't turn screen on",
        );
        expect_tv_error(
            &app,
            || controls.invoke_switch_input(missing.clone(), "HDMI_1".into()),
            "Couldn't switch input",
        );
        expect_tv_error(
            &app,
            || controls.invoke_set_managed(missing.clone(), true),
            "Couldn't update managed",
        );
        expect_tv_error(
            &app,
            || controls.invoke_set_primary_input(missing.clone(), "HDMI_1".into()),
            "Couldn't change primary input",
        );
        expect_tv_error(
            &app,
            || controls.invoke_set_display_connector(missing.clone(), "card0/HDMI-A-1".into()),
            "Couldn't change display connector",
        );
        expect_tv_error(
            &app,
            || controls.invoke_power_on(missing.clone()),
            "Power on failed",
        );
        expect_tv_error(
            &app,
            || controls.invoke_power_off(missing.clone()),
            "Power off failed",
        );
        expect_tv_error(
            &app,
            || controls.invoke_remove_tv(missing.clone()),
            "Couldn't remove TV",
        );
        expect_tv_error(
            &app,
            || {
                controls.invoke_set_system_profile(
                    missing.clone(),
                    DEFAULT_SYSTEM_PROFILE_UUID.to_string().into(),
                );
            },
            "Couldn't change system profile",
        );
        expect_tv_error(
            &app,
            || {
                controls.invoke_set_user_profile(
                    tv.to_string().into(),
                    uuid::Uuid::new_v4().to_string().into(),
                );
            },
            "Couldn't change user profile",
        );
        tray_service.abort();
        watcher_refreshes_services_and_models().await;
    }

    /// A daemon and a session on temp sockets, each holding a profile with
    /// one field set, and a window over their clients.
    struct ProfileBench {
        daemon: Arc<DaemonClient>,
        client: SessionClient,
        session: Arc<RwLock<Option<SessionClient>>>,
        editor: ProfileEditor,
        app: AppWindow,
        system_source: uuid::Uuid,
        user_source: uuid::Uuid,
        socket: std::path::PathBuf,
        user_socket: std::path::PathBuf,
        directory: tempfile::TempDir,
        _stacks: (tisvlay_daemon::Stack, tisvlay_session::SessionStack),
    }

    async fn profile_bench() -> ProfileBench {
        i_slint_backend_testing::init_integration_test_with_system_time();
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let user_socket = directory.path().join("session.sock");
        let (connector, discovery, _mock) = tisvlay_mock::new_test_parts();
        let stack = tisvlay_daemon::serve(
            &socket,
            "main",
            vec![
                tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
                    .with_discovery(Arc::new(discovery)),
            ],
            None,
        )
        .await
        .unwrap();
        let session_stack = tisvlay_session::serve(tisvlay_session::SessionOptions {
            system_socket: socket.clone(),
            user_socket: user_socket.clone(),
            site: "main".into(),
            store: None,
            sunshine: tisvlay_session::sunshine::StaticProbe::absent(),
        })
        .await
        .unwrap();
        ENDPOINTS.get_or_init(|| Endpoints {
            system_socket: socket.clone(),
            user_socket: Some(user_socket.clone()),
            site: "main".into(),
        });
        let daemon = Arc::new(DaemonClient::connect(&socket, "main").await.unwrap());
        let client = SessionClient::connect(&user_socket, "main").await.unwrap();
        let mut watcher =
            tisvlay::StateWatcher::new(&daemon, Some(&client), None, Default::default());
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !(daemon.is_available() && client.is_available()) {
                watcher.next().await.unwrap();
            }
        })
        .await
        .unwrap();
        let system_source = daemon.create_system_profile("Source").await.unwrap();
        daemon
            .update_system_profile(
                system_source,
                tisvlay::SystemProfileBody {
                    name: "Source".into(),
                    idle_timeout_seconds: Some(90),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let user_source = client.create_user_profile("Source").await.unwrap();
        client
            .update_user_profile(
                user_source,
                tisvlay::UserProfileBody {
                    name: "Source".into(),
                    locked_idle_timeout_seconds: Some(120),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        ProfileBench {
            daemon,
            session: Arc::new(RwLock::new(Some(client.clone()))),
            client,
            editor: new_editor(),
            app: AppWindow::new().unwrap(),
            system_source,
            user_source,
            socket,
            user_socket,
            directory,
            _stacks: (stack, session_stack),
        }
    }

    /// Whether the editor shows the field the bench's source profile of
    /// `kind` sets, as set.
    fn shows_copied_field(app: &AppWindow, kind: ProfileKind) -> bool {
        let (field, value) = match kind {
            ProfileKind::System => ("idle_timeout_seconds", 90),
            _ => ("locked_idle_timeout_seconds", 120),
        };
        app.global::<Profiles>()
            .get_editor_fields()
            .iter()
            .find(|row| row.field_name == field)
            .is_some_and(|row| row.is_locally_set && row.number_value == value)
    }

    /// A copy opens showing the values it copied, through the window's own
    /// callbacks and watch loop.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_duplicated_profile_opens_with_its_copied_values() {
        let bench = profile_bench().await;
        let app = &bench.app;
        let tray = Arc::new(RwLock::new(None));
        let nav = nav::wire(
            app,
            bench.daemon.clone(),
            bench.session.clone(),
            bench.editor.clone(),
        );
        register_callbacks(
            app,
            bench.daemon.clone(),
            bench.session.clone(),
            tray.clone(),
            Reconcilers::default(),
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            bench.editor.clone(),
            &nav,
        );
        let _watch = tokio::spawn(state_watch::watch(
            bench.daemon.clone(),
            bench.session.clone(),
            tray,
            Reconcilers::default(),
            app.as_weak(),
            Arc::new(std::sync::RwLock::new(Vec::new())),
            bench.editor.clone(),
        ));

        let profiles = app.global::<Profiles>();
        for (kind, source) in [
            (ProfileKind::System, bench.system_source),
            (ProfileKind::User, bench.user_source),
        ] {
            for round in 0..10 {
                let before = profiles.get_selected_uuid();
                // Emptied, so only this copy's rows can satisfy the wait.
                profiles.set_editor_fields(ModelRc::default());
                profiles.invoke_confirm_duplicate(
                    kind,
                    source.to_string().into(),
                    format!("Copy {round}").into(),
                );
                wait_for_ui(app, move |app| {
                    app.global::<Profiles>().get_selected_uuid() != before
                        && shows_copied_field(app, kind)
                });
            }
        }
    }

    /// The order a create or duplicate takes when the rpc's reply outruns
    /// the new profile's sample: the profile is selected with its body
    /// unknown, then its added event lands.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_selected_profile_redraws_when_its_added_event_lands() {
        let bench = profile_bench().await;
        let mut watcher = tisvlay::StateWatcher::new(
            &bench.daemon,
            Some(&bench.client),
            None,
            Default::default(),
        );

        let system_copy = bench
            .daemon
            .duplicate_system_profile(bench.system_source, "Copy")
            .await
            .unwrap();
        let user_copy = bench
            .client
            .duplicate_user_profile(bench.user_source, "Copy")
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while bench.daemon.get_system_profile(system_copy).is_none()
                || bench.client.get_user_profile(user_copy).is_none()
            {
                watcher.next().await.unwrap();
            }
        })
        .await
        .unwrap();

        bench.editor.lock().selection = profiles::Selection {
            kind: Some(EditorKind::System),
            uuid: Some(system_copy),
        };
        profiles::handle_system_added(
            bench.editor.clone(),
            bench.daemon.clone(),
            bench.session.clone(),
            bench.app.as_weak(),
            system_copy,
        )
        .await;
        wait_for_ui(&bench.app, |app| {
            shows_copied_field(app, ProfileKind::System)
        });

        bench.editor.lock().selection = profiles::Selection {
            kind: Some(EditorKind::User),
            uuid: Some(user_copy),
        };
        profiles::handle_user_added(
            bench.editor.clone(),
            bench.daemon.clone(),
            bench.session.clone(),
            bench.app.as_weak(),
            user_copy,
        )
        .await;
        wait_for_ui(&bench.app, |app| shows_copied_field(app, ProfileKind::User));
    }

    /// Edits fired together all land, in the order they fired. Every
    /// edit writes its profile's whole body: one built beside another,
    /// on the same body, takes the other's field back out, and a run of
    /// steps on one field can end on any of them.
    #[tokio::test(flavor = "multi_thread")]
    async fn profile_edits_fired_together_all_land_in_order() {
        let bench = profile_bench().await;
        let app = &bench.app;
        let nav = nav::wire(
            app,
            bench.daemon.clone(),
            bench.session.clone(),
            bench.editor.clone(),
        );
        register_callbacks(
            app,
            bench.daemon.clone(),
            bench.session.clone(),
            Arc::new(RwLock::new(None)),
            Reconcilers::default(),
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            bench.editor.clone(),
            &nav,
        );
        let profiles = app.global::<Profiles>();
        let select = async |kind: EditorKind, slint_kind: ProfileKind, id: uuid::Uuid| {
            profiles.set_selected_kind(slint_kind);
            profiles.set_selected_uuid(id.to_string().into());
            profiles::select(
                bench.editor.clone(),
                bench.daemon.clone(),
                bench.session.clone(),
                app.as_weak(),
                kind,
                id,
            )
            .await;
        };
        // A spin box's steps, then two more fields, with no wait between.
        let edit = |timeout: &str, events: [(&str, &str); 2]| {
            for step in 1..=8 {
                profiles.invoke_value_edited_number(timeout.into(), step * 60);
            }
            for (event, action) in events {
                profiles.invoke_value_edited(event.into(), action.into());
            }
        };

        select(EditorKind::System, ProfileKind::System, bench.system_source).await;
        edit(
            "idle_timeout_seconds",
            [("on_startup", "screen_off"), ("on_shutdown", "power_off")],
        );
        wait_for_system_profile(
            &bench.daemon,
            &bench.editor,
            app,
            bench.system_source,
            |body| {
                body["idle_timeout_seconds"] == 480
                    && body["on_startup"] == "screen_off"
                    && body["on_shutdown"] == "power_off"
            },
        )
        .await;

        select(EditorKind::User, ProfileKind::User, bench.user_source).await;
        edit(
            "locked_idle_timeout_seconds",
            [
                ("on_session_lock", "screen_off"),
                ("on_session_unlock", "screen_on"),
            ],
        );
        wait_for_user_profile(
            &bench.daemon,
            &bench.session,
            &bench.editor,
            app,
            bench.user_source,
            |body| {
                body["locked_idle_timeout_seconds"] == 480
                    && body["on_session_lock"] == "screen_off"
                    && body["on_session_unlock"] == "screen_on"
            },
        )
        .await;
    }

    /// An edit's reply can outrun its sample, so the window can hear an
    /// earlier edit's echo after a later edit was cached, while its
    /// mirror still holds the earlier body. That echo leaves the later
    /// edit standing: the next edit builds on it. The echo is handled
    /// through a second client whose link is stalled once it holds the
    /// first edit, which keeps its mirror there.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_earlier_edits_late_echo_leaves_the_later_edit_standing() {
        let bench = profile_bench().await;
        let app = &bench.app;
        let dir = bench.directory.path();
        let daemon_relay =
            tisvlay_test::Relay::start(&dir.join("daemon-relay.sock"), &bench.socket);
        let session_relay =
            tisvlay_test::Relay::start(&dir.join("session-relay.sock"), &bench.user_socket);
        let lagging_daemon = Arc::new(
            DaemonClient::connect(daemon_relay.front(), "main")
                .await
                .unwrap(),
        );
        let lagging_client = SessionClient::connect(session_relay.front(), "main")
            .await
            .unwrap();
        let lagging_session = Arc::new(RwLock::new(Some(lagging_client.clone())));
        let mut lagging = tisvlay::StateWatcher::new(
            &lagging_daemon,
            Some(&lagging_client),
            None,
            Default::default(),
        );
        let (system, user) = (bench.system_source, bench.user_source);
        for (kind, id) in [(EditorKind::System, system), (EditorKind::User, user)] {
            profiles::select(
                bench.editor.clone(),
                bench.daemon.clone(),
                bench.session.clone(),
                app.as_weak(),
                kind,
                id,
            )
            .await;
        }
        let edit = async |kind: EditorKind, field: &str, value: &str| {
            let id = match kind {
                EditorKind::System => system,
                EditorKind::User => user,
            };
            dispatch_value_edit(
                &bench.editor,
                &bench.daemon,
                &bench.session,
                kind,
                id,
                field,
                value,
            )
            .await
            .unwrap();
        };

        // The first edits, and the lagging mirrors holding them.
        edit(EditorKind::System, "on_startup", "screen_off").await;
        edit(EditorKind::User, "on_session_lock", "screen_off").await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let system_body = serde_json::to_value(lagging_daemon.get_system_profile(system));
                let user_body = serde_json::to_value(lagging_client.get_user_profile(user));
                if system_body.unwrap()["on_startup"] == "screen_off"
                    && user_body.unwrap()["on_session_lock"] == "screen_off"
                {
                    break;
                }
                lagging.next().await.unwrap();
            }
        })
        .await
        .unwrap();
        daemon_relay.stall();
        session_relay.stall();

        // The later edits, then the earlier edits' echoes, then one more.
        edit(EditorKind::System, "on_shutdown", "power_off").await;
        edit(EditorKind::User, "on_session_unlock", "screen_on").await;
        profiles::handle_system_changed(
            bench.editor.clone(),
            lagging_daemon.clone(),
            app.as_weak(),
            system,
        )
        .await;
        profiles::handle_user_changed(
            bench.editor.clone(),
            lagging_session.clone(),
            app.as_weak(),
            user,
        )
        .await;
        edit(EditorKind::System, "on_sleep", "power_off").await;
        edit(EditorKind::User, "on_idle_timeout", "screen_off").await;

        wait_for_system_profile(&bench.daemon, &bench.editor, app, system, |body| {
            body["on_sleep"] == "power_off"
        })
        .await;
        wait_for_user_profile(
            &bench.daemon,
            &bench.session,
            &bench.editor,
            app,
            user,
            |body| body["on_idle_timeout"] == "screen_off",
        )
        .await;
        let stored_system =
            serde_json::to_value(bench.daemon.get_system_profile(system).unwrap()).unwrap();
        let stored_user =
            serde_json::to_value(bench.client.get_user_profile(user).unwrap()).unwrap();
        assert_eq!(stored_system["on_startup"], "screen_off", "{stored_system}");
        assert_eq!(stored_system["on_shutdown"], "power_off", "{stored_system}");
        assert_eq!(
            stored_user["on_session_lock"], "screen_off",
            "{stored_user}"
        );
        assert_eq!(
            stored_user["on_session_unlock"], "screen_on",
            "{stored_user}"
        );
    }

    /// Until its service's profiles arrive, the editor holds the built-in
    /// floor as a default profile's body, and an edit writes a whole body.
    /// The floor carries no name, and each service takes a body for its
    /// default only under the default's name, so an edit made on the
    /// floor is refused with nothing applied, rather than stored over the
    /// profile.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_edit_made_on_a_default_profiles_floor_is_refused() {
        let bench = profile_bench().await;
        // Clients of no service: their mirrors never hold the defaults.
        let away = bench.directory.path().join("away.sock");
        let daemon = DaemonClient::connect(&away, "main").await.unwrap();
        let session = SessionClient::connect(&away, "main").await.unwrap();
        profiles::seed_layers(&daemon, Some(&session), &bench.editor).await;

        for (kind, id) in [
            (EditorKind::System, DEFAULT_SYSTEM_PROFILE_UUID),
            (EditorKind::User, tisvlay_core::DEFAULT_USER_PROFILE_UUID),
        ] {
            let refused = dispatch_value_edit(
                &bench.editor,
                &bench.daemon,
                &bench.session,
                kind,
                id,
                "on_idle_resume",
                "power_off",
            )
            .await
            .expect_err("an edit made on the floor is refused");
            assert_eq!(
                refused
                    .downcast_ref::<tisvlay::Error>()
                    .and_then(tisvlay::Error::rpc_code),
                Some(tisvlay::ErrorCode::BadRequest),
                "{refused:#}"
            );
        }
    }

    /// A wheel turned over the user profile's editor, on the way to a lock
    /// event's stream toggle, leaves the idle timeout under the pointer as
    /// it was: the body the window writes for the toggle carries the
    /// timeouts the profile holds.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_wheel_over_the_editor_leaves_the_idle_timeouts_alone() {
        let bench = profile_bench().await;
        let app = &bench.app;
        let nav = nav::wire(
            app,
            bench.daemon.clone(),
            bench.session.clone(),
            bench.editor.clone(),
        );
        register_callbacks(
            app,
            bench.daemon.clone(),
            bench.session.clone(),
            Arc::new(RwLock::new(None)),
            Reconcilers::default(),
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            bench.editor.clone(),
            &nav,
        );
        let id = bench.user_source;
        bench
            .client
            .update_user_profile(
                id,
                tisvlay::UserProfileBody {
                    name: "Source".into(),
                    locked_idle_timeout_seconds: Some(5),
                    unlocked_idle_timeout_seconds: Some(300),
                    on_lock_wake: Some(tisvlay_core::SessionAction::ScreenOn.into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        wait_for_user_profile(
            &bench.daemon,
            &bench.session,
            &bench.editor,
            app,
            id,
            |body| body["locked_idle_timeout_seconds"] == 5,
        )
        .await;

        let profiles = app.global::<Profiles>();
        app.set_active_pane(Pane::Profiles);
        profiles.set_selected_kind(ProfileKind::User);
        profiles.set_selected_uuid(id.to_string().into());
        profiles.set_selected_row(ProfileRow {
            uuid: id.to_string().into(),
            name: "Source".into(),
            display_name: "Source".into(),
            ..ProfileRow::default()
        });
        profiles::select(
            bench.editor.clone(),
            bench.daemon.clone(),
            bench.session.clone(),
            app.as_weak(),
            EditorKind::User,
            id,
        )
        .await;
        app.window().set_size(slint::LogicalSize::new(900.0, 600.0));
        let spin_box = |app: &AppWindow| {
            i_slint_backend_testing::ElementQuery::from_root(app)
                .match_descendants()
                .match_predicate(|e| {
                    e.accessible_id().as_deref()
                        == Some("profiles-field-locked_idle_timeout_seconds")
                })
                .find_first()
        };
        wait_for_ui(app, move |app| {
            spin_box(app).is_some_and(|spin| spin.accessible_value().as_deref() == Some("5"))
        });

        // One wheel notch down, the pointer over the spin box, as when
        // scrolling the editor down to the lock events' toggles.
        let spin = spin_box(app).expect("the locked idle timeout's spin box renders");
        let (at, size) = (spin.absolute_position(), spin.size());
        app.window()
            .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                position: slint::LogicalPosition::new(at.x + 20.0, at.y + size.height / 2.0),
                delta_x: 0.0,
                delta_y: -60.0,
            });
        profiles.invoke_stream_gated("on_lock_wake".into(), true);
        wait_for_user_profile(
            &bench.daemon,
            &bench.session,
            &bench.editor,
            app,
            id,
            |body| body["on_lock_wake"]["while_streaming"] == true,
        )
        .await;
        let body = bench.client.list_user_profile_bodies()[&id].clone();
        assert_eq!(
            (
                body.locked_idle_timeout_seconds,
                body.unlocked_idle_timeout_seconds
            ),
            (Some(5), Some(300)),
            "the body written for the toggle: {body:?}"
        );
    }

    /// A window over a daemon with the mock backend, its callbacks
    /// registered on the handles the window's start gives them.
    struct WindowBench {
        daemon: Arc<DaemonClient>,
        session: Arc<RwLock<Option<SessionClient>>>,
        tray: Arc<RwLock<Option<TrayClient>>>,
        editor: ProfileEditor,
        reconcilers: Reconcilers,
        entries: WizardEntries,
        app: AppWindow,
        mock: tisvlay_mock::MockHandle,
        _nav: nav::NavHandles,
        _stack: tisvlay_daemon::Stack,
        _directory: tempfile::TempDir,
    }

    async fn window_bench() -> WindowBench {
        i_slint_backend_testing::init_integration_test_with_system_time();
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let (connector, discovery, mock) = tisvlay_mock::new_test_parts();
        let stack = tisvlay_daemon::serve(
            &socket,
            "main",
            vec![
                tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
                    .with_discovery(Arc::new(discovery)),
            ],
            None,
        )
        .await
        .unwrap();
        ENDPOINTS.get_or_init(|| Endpoints {
            system_socket: socket.clone(),
            user_socket: Some(directory.path().join("session.sock")),
            site: "main".into(),
        });
        let daemon = Arc::new(DaemonClient::connect(&socket, "main").await.unwrap());
        let mut watcher = tisvlay::StateWatcher::new(&daemon, None, None, Default::default());
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !daemon.is_available() {
                watcher.next().await.unwrap();
            }
        })
        .await
        .unwrap();
        let session = Arc::new(RwLock::new(None));
        let tray = Arc::new(RwLock::new(None));
        let editor = new_editor();
        let app = AppWindow::new().unwrap();
        let nav = nav::wire(&app, daemon.clone(), session.clone(), editor.clone());
        let reconcilers = Reconcilers::default();
        let entries: WizardEntries = Arc::new(Mutex::new(Vec::new()));
        register_callbacks(
            &app,
            daemon.clone(),
            session.clone(),
            tray.clone(),
            reconcilers.clone(),
            entries.clone(),
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            editor.clone(),
            &nav,
        );
        WindowBench {
            daemon,
            session,
            tray,
            editor,
            reconcilers,
            entries,
            app,
            mock,
            _nav: nav,
            _stack: stack,
            _directory: directory,
        }
    }

    /// Run the event loop until what is queued on it now has run.
    fn drain_ui(app: &AppWindow) {
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = ran.clone();
        on_ui(&app.as_weak(), move |_| {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        wait_for_ui(app, move |_| ran.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// A [`WindowBench`] with its watch loop running and one connected
    /// mock TV at `address`, selected on the TVs pane.
    struct TvBench {
        window: WindowBench,
        tv: uuid::Uuid,
    }

    /// Start the window's watch loop, which renders the clients' mirrors.
    fn spawn_watch(window: &WindowBench) {
        tokio::spawn(state_watch::watch(
            window.daemon.clone(),
            window.session.clone(),
            window.tray.clone(),
            window.reconcilers.clone(),
            window.app.as_weak(),
            Arc::new(std::sync::RwLock::new(Vec::new())),
            window.editor.clone(),
        ));
    }

    async fn tv_bench(address: &str) -> TvBench {
        let window = window_bench().await;
        spawn_watch(&window);
        let tv = window
            .daemon
            .pair_tv(
                "Den",
                "mock",
                serde_json::from_value(
                    serde_json::json!({"address": address, "pairing": "accept"}),
                )
                .unwrap(),
                false,
            )
            .await
            .unwrap()
            .id;
        let app = &window.app;
        wait_for_ui(app, |app| app.get_tvs().iter().any(|row| row.connected));
        app.set_active_pane(Pane::Tvs);
        app.set_selected_tv_index(0);
        // Room for the whole detail: a window of no size builds none of
        // it.
        app.window()
            .set_size(slint::LogicalSize::new(1280.0, 3000.0));
        TvBench { window, tv }
    }

    /// Where the thumb of the selected TV's volume slider sits.
    fn volume_thumb(app: &AppWindow) -> Option<i32> {
        let slider = volume_slider(app)?;
        slider
            .accessible_value()?
            .parse::<f32>()
            .ok()
            .map(|at| at.round() as i32)
    }

    fn volume_slider(app: &AppWindow) -> Option<i_slint_backend_testing::ElementHandle> {
        i_slint_backend_testing::ElementQuery::from_root(app)
            .match_descendants()
            .match_accessible_role(i_slint_backend_testing::AccessibleRole::Slider)
            .match_predicate(|e| e.accessible_label().as_deref() == Some("Volume"))
            .find_first()
    }

    /// A slider write the daemon refuses gives the level back to the TV:
    /// the thumb and the row return to the level the TV reports, where a
    /// level still held would be written back by every render.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_slider_write_gives_the_level_back_to_the_tv() {
        let bench = tv_bench("mock://slider").await;
        let (app, tv) = (&bench.window.app, bench.tv.to_string());
        bench.window.daemon.set_volume(bench.tv, 30).await.unwrap();
        // The link drops: the daemon refuses every level from here on.
        bench.window.mock.set_unreachable("mock://slider", true);
        bench.window.mock.cut_link("mock://slider");
        wait_for_ui(app, |app| {
            app.get_tvs()
                .iter()
                .any(|row| !row.connected && row.volume == 30)
                && volume_thumb(app) == Some(30)
        });
        let edit_row = |edit: fn(&mut TvViewModel)| {
            let tvs = app.get_tvs();
            let mut row = tvs.row_data(0).unwrap();
            edit(&mut row);
            tvs.set_row_data(0, row);
        };

        // The row as it stood under a drag that began before the drop:
        // connected, so the slider takes the drag. No render runs between
        // this write and its failure, so the row never leaves 30 and has
        // no change for the thumb to follow back.
        edit_row(|row| row.connected = true);
        expect_tv_error(
            app,
            || {
                volume_slider(app)
                    .expect("the selected TV's volume slider")
                    .set_accessible_value("80");
            },
            "Couldn't change volume",
        );
        wait_for_ui(app, |app| {
            volume_thumb(app) == Some(30) && app.get_tvs().iter().any(|row| row.volume == 30)
        });

        // The row as a render between a write and its failure leaves it,
        // at the level asked for. Nothing changes on the wire when the
        // write fails, so the failure itself has to bring the render that
        // puts the TV's level back.
        edit_row(|row| row.volume = 80);
        expect_tv_error(
            app,
            || app.global::<Daemon>().invoke_set_volume(tv.into(), 80),
            "Couldn't change volume",
        );
        wait_for_ui(app, |app| {
            volume_thumb(app) == Some(30) && app.get_tvs().iter().any(|row| row.volume == 30)
        });
    }

    /// Removing the TV whose config is being edited ends the edit with
    /// it. The edit's Cancel and Save went with the TV's detail, and an
    /// edit left open keeps Escape to itself.
    #[tokio::test(flavor = "multi_thread")]
    async fn removing_the_tv_being_edited_ends_its_edit() {
        let bench = tv_bench("mock://edited").await;
        let app = &bench.window.app;
        let edit = app.global::<EditPane>();
        edit.invoke_start(bench.tv.to_string().into());
        wait_for_ui(app, |app| {
            !app.global::<EditPane>().get_tv_uuid().is_empty()
        });
        edit.invoke_name_edited("Half typed".into());

        app.global::<Daemon>()
            .invoke_remove_tv(bench.tv.to_string().into());
        wait_for_ui(app, |app| {
            app.get_tvs().row_count() == 0 && app.global::<EditPane>().get_tv_uuid().is_empty()
        });
        assert!(!edit.get_dirty());
    }

    /// An edit whose load fails says so in the TVs pane's error slot. No
    /// form opens to hold the reason, so the pencil would otherwise seem
    /// to do nothing. Once for each half of the load: a vendor the daemon
    /// has no form for, then a TV it has no config for.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_edit_that_cannot_load_says_so() {
        let bench = window_bench().await;
        let app = &bench.app;
        let edit = app.global::<EditPane>();
        // A row only the window has: no watch loop runs to drop it.
        let tv = uuid::Uuid::new_v4().to_string();
        for (vendor, refused) in [("no-such-vendor", "no-such-vendor"), ("mock", tv.as_str())] {
            app.set_tvs(ModelRc::new(VecModel::from(vec![TvViewModel {
                uuid: tv.as_str().into(),
                vendor: vendor.into(),
                ..Default::default()
            }])));
            expect_tv_error(
                app,
                || edit.invoke_start(tv.as_str().into()),
                "Couldn't open the TV's config",
            );
            let reason = app.global::<Errors>().get_tvs().message;
            assert!(reason.contains(refused), "the daemon's reason: {reason}");
            assert!(edit.get_tv_uuid().is_empty(), "no form opened");
            assert!(edit.get_error().is_empty());
        }
    }

    /// The startup access warning comes down once the daemon answers. A
    /// window started before the daemon, by a user the daemon admits by
    /// seat alone, would otherwise go on offering an enrollment over a
    /// list of working TVs. What the enroll action reports stays up.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_access_warning_goes_once_the_daemon_answers() {
        let bench = window_bench().await;
        let app = &bench.app;
        let errors = app.global::<Errors>();
        errors.set_access(access_warning());
        spawn_watch(&bench);
        wait_for_ui(app, |app| {
            app.get_daemon_available() && app.global::<Errors>().get_access().title.is_empty()
        });

        errors.set_access(ErrorState {
            kind: "no-access".into(),
            tone: "error".into(),
            title: "Couldn't enable access".into(),
            ..Default::default()
        });
        // A TV to show brings a render with the daemon up.
        bench
            .daemon
            .pair_tv(
                "Den",
                "mock",
                serde_json::from_value(
                    serde_json::json!({"address": "mock://den", "pairing": "accept"}),
                )
                .unwrap(),
                false,
            )
            .await
            .unwrap();
        wait_for_ui(app, |app| app.get_tvs().row_count() == 1);
        assert_eq!(errors.get_access().title, "Couldn't enable access");
    }

    /// Whether the window reads as a daemon that isn't running: the TVs
    /// pane's "Daemon offline", and the hollow red dot in the footer.
    fn says_the_daemon_is_offline(app: &AppWindow) -> bool {
        (!app.get_daemon_available() && !app.get_daemon_loading())
            || app.get_daemon_health() == ServiceHealth::Offline
    }

    /// Start a watch loop over `daemon` alone on a window of its own.
    fn watch_alone(daemon: &Arc<DaemonClient>) -> (AppWindow, tokio::task::JoinHandle<()>) {
        let app = AppWindow::new().unwrap();
        let watch = tokio::spawn(state_watch::watch(
            daemon.clone(),
            Arc::new(RwLock::new(None)),
            Arc::new(RwLock::new(None)),
            Reconcilers::default(),
            app.as_weak(),
            Arc::new(std::sync::RwLock::new(Vec::new())),
            new_editor(),
        ));
        (app, watch)
    }

    /// A window started with the daemon already up never says it is
    /// offline: its client reads no daemon until its link is up and its
    /// keys subscribed, and until the daemon's presence is known the
    /// window is loading.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_window_started_after_the_daemon_never_says_it_is_offline() {
        i_slint_backend_testing::init_integration_test_with_system_time();
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let (connector, discovery, _mock) = tisvlay_mock::new_test_parts();
        let _stack = tisvlay_daemon::serve(
            &socket,
            "main",
            vec![
                tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
                    .with_discovery(Arc::new(discovery)),
            ],
            None,
        )
        .await
        .unwrap();
        ENDPOINTS.get_or_init(|| Endpoints {
            system_socket: socket.clone(),
            user_socket: None,
            site: "main".into(),
        });
        // Each window's client dials a link of its own, so each run races
        // the first renders against the daemon being found anew.
        for _ in 0..10 {
            let daemon = Arc::new(DaemonClient::connect(&socket, "main").await.unwrap());
            let (app, watch) = watch_alone(&daemon);
            assert!(app.get_daemon_loading() && !says_the_daemon_is_offline(&app));
            wait_for_ui(&app, |app| {
                assert!(!says_the_daemon_is_offline(app));
                assert!(
                    app.get_about_components()
                        .iter()
                        .all(|row| row.name != "tisvlay-daemon" || row.chip != "offline")
                );
                app.get_daemon_available() && !app.get_daemon_loading()
            });
            watch.abort();
        }
    }

    /// With no daemon, the window is loading until its client's lookup
    /// has answered so, and says the daemon is offline from then. No
    /// event comes with that answer: the render is woken for it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_window_with_no_daemon_says_so_once_the_lookup_has_answered() {
        i_slint_backend_testing::init_integration_test_with_system_time();
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        ENDPOINTS.get_or_init(|| Endpoints {
            system_socket: socket.clone(),
            user_socket: None,
            site: "main".into(),
        });
        let daemon = Arc::new(DaemonClient::connect(&socket, "main").await.unwrap());
        let (app, _watch) = watch_alone(&daemon);
        assert!(app.get_daemon_loading() && !says_the_daemon_is_offline(&app));
        assert_eq!(app.get_daemon_health(), ServiceHealth::Unknown);
        wait_for_ui(&app, move |app| {
            // Read before the view: known stays known.
            let known = daemon.is_presence_known();
            let offline = says_the_daemon_is_offline(app);
            assert!(known || !offline, "offline before the lookup answered");
            offline
        });
        assert!(!app.get_daemon_available() && !app.get_daemon_loading());
        assert_eq!(app.get_daemon_health(), ServiceHealth::Offline);
        assert!(!app.global::<Profiles>().get_system_loading());
        let daemon_row = app
            .get_about_components()
            .iter()
            .find(|row| row.name == "tisvlay-daemon")
            .unwrap();
        assert_eq!(daemon_row.chip, "offline");
    }

    /// Whether the window reads as a session service or a tray that
    /// isn't running: "Session service unavailable" over the user
    /// profiles, the settings pane's "Tray service is not running", a
    /// hollow red dot in the footer, or an "offline" chip on About.
    fn says_a_user_service_is_not_running(app: &AppWindow) -> bool {
        let profiles = app.global::<Profiles>();
        let tray = app.global::<Tray>();
        (!profiles.get_session_available() && !profiles.get_user_loading())
            || (!tray.get_available() && !tray.get_loading())
            || app.get_session_health() == ServiceHealth::Offline
            || app.get_tray_health() == ServiceHealth::Offline
            || app.get_about_components().iter().any(|row| {
                (row.name == "tisvlay-session" || row.name == "tisvlay-tray")
                    && row.chip == "offline"
            })
    }

    /// Start a watch loop on a window of its own over fresh clients of
    /// the session service and the tray at `user_socket`.
    async fn watch_user_services(
        daemon: &Arc<DaemonClient>,
        user_socket: &std::path::Path,
    ) -> (
        AppWindow,
        SessionClient,
        TrayClient,
        tokio::task::JoinHandle<()>,
    ) {
        let session = SessionClient::connect(user_socket, "main").await.unwrap();
        let tray = TrayClient::connect(user_socket, "main").await.unwrap();
        let app = AppWindow::new().unwrap();
        let watch = tokio::spawn(state_watch::watch(
            daemon.clone(),
            Arc::new(RwLock::new(Some(session.clone()))),
            Arc::new(RwLock::new(Some(tray.clone()))),
            Reconcilers::default(),
            app.as_weak(),
            Arc::new(std::sync::RwLock::new(Vec::new())),
            new_editor(),
        ));
        (app, session, tray, watch)
    }

    /// A window started with the session service and the tray already
    /// up never says either isn't running: until a client knows its
    /// service's presence, the window shows that service as loading.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_window_started_after_the_user_services_never_says_they_are_not_running() {
        i_slint_backend_testing::init_integration_test_with_system_time();
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let user_socket = directory.path().join("user.sock");
        ENDPOINTS.get_or_init(|| Endpoints {
            system_socket: socket.clone(),
            user_socket: Some(user_socket.clone()),
            site: "main".into(),
        });
        let _session_stack = tisvlay_session::serve(tisvlay_session::SessionOptions {
            system_socket: socket.clone(),
            user_socket: user_socket.clone(),
            site: "main".into(),
            store: None,
            sunshine: tisvlay_session::sunshine::StaticProbe::absent(),
        })
        .await
        .unwrap();
        let link = zenoh::open(tisvlay_protocol::bootstrap::client_config(&user_socket).unwrap())
            .await
            .unwrap();
        let (notifier, _notifications) = tisvlay_tray::notify::Notifier::capturing(
            tisvlay_tray::notify::load_settings(&directory.path().join("tray.toml")).unwrap(),
        );
        let _tray_service = tokio::spawn(tisvlay_tray::notify::serve_settings(
            link,
            "main".into(),
            directory.path().join("tray.toml"),
            notifier,
        ));
        // The tray's token reaches the session service's hub on its own
        // time: the windows start once a client has found it there.
        let found = TrayClient::connect(&user_socket, "main").await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !found.is_available() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the tray's settings service came up");
        let daemon = Arc::new(DaemonClient::connect(&socket, "main").await.unwrap());
        // Each window's clients dial links of their own, so each run
        // races the first renders against the services being found anew.
        for _ in 0..10 {
            let (app, _session, _tray, watch) = watch_user_services(&daemon, &user_socket).await;
            assert!(!says_a_user_service_is_not_running(&app));
            assert_eq!(app.get_session_health(), ServiceHealth::Unknown);
            assert_eq!(app.get_tray_health(), ServiceHealth::Unknown);
            wait_for_ui(&app, |app| {
                assert!(!says_a_user_service_is_not_running(app));
                app.global::<Profiles>().get_session_available()
                    && !app.global::<Profiles>().get_user_loading()
                    && app.global::<Tray>().get_available()
                    && !app.global::<Tray>().get_loading()
            });
            watch.abort();
        }
    }

    /// With no session service and no tray, the window shows both as
    /// loading until each client's lookup has answered so, and says each
    /// isn't running from then. No event comes with those answers: the
    /// render is woken for them.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_window_with_no_user_services_says_so_once_the_lookups_have_answered() {
        i_slint_backend_testing::init_integration_test_with_system_time();
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let user_socket = directory.path().join("user.sock");
        ENDPOINTS.get_or_init(|| Endpoints {
            system_socket: socket.clone(),
            user_socket: Some(user_socket.clone()),
            site: "main".into(),
        });
        let daemon = Arc::new(DaemonClient::connect(&socket, "main").await.unwrap());
        let (app, session, tray, _watch) = watch_user_services(&daemon, &user_socket).await;
        assert!(!says_a_user_service_is_not_running(&app));
        assert!(app.global::<Profiles>().get_user_loading());
        assert!(app.global::<Tray>().get_loading());
        wait_for_ui(&app, move |app| {
            // Read before the view: known stays known.
            let (session_known, tray_known) =
                (session.is_presence_known(), tray.is_presence_known());
            let profiles = app.global::<Profiles>();
            let session_away = !profiles.get_session_available() && !profiles.get_user_loading();
            let tray_away =
                !app.global::<Tray>().get_available() && !app.global::<Tray>().get_loading();
            assert!(
                session_known || !session_away,
                "no session service before its lookup answered"
            );
            assert!(
                tray_known || !tray_away,
                "no tray before its lookup answered"
            );
            assert_eq!(
                session_away,
                app.get_session_health() == ServiceHealth::Offline
            );
            assert_eq!(tray_away, app.get_tray_health() == ServiceHealth::Offline);
            session_away && tray_away
        });
        for name in ["tisvlay-session", "tisvlay-tray"] {
            let row = app
                .get_about_components()
                .iter()
                .find(|row| row.name == name)
                .unwrap();
            assert_eq!(row.chip, "offline");
        }
    }

    /// Next on a discovered TV while a manual entry's lookup is still out
    /// cancels the lookup, and a cancelled lookup leaves the wizard
    /// alone: it neither adds its entry nor points the configure step at
    /// it. Once with a MAC lookup to cancel, and once for a vendor with
    /// none, whose entry is on its way to the window when Next lands.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_manual_lookup_leaves_the_wizard_alone() {
        let bench = window_bench().await;
        let app = &bench.app;
        let wizard = app.global::<PairingWizard>();
        for primary_is_ip in [true, false] {
            wizard.set_supported_vendors(ModelRc::new(VecModel::from(vec![VendorOption {
                id: "mock".into(),
                name: "Mock".into(),
                primary_is_ip,
                ..Default::default()
            }])));
            *bench.entries.lock() = vec![WizardEntry {
                id: "office".into(),
                name: "Office".into(),
                vendor: "mock".into(),
                address: "mock://office".into(),
                vendor_data: HashMap::from([
                    ("address".into(), "mock://office".into()),
                    ("pairing".into(), "accept".into()),
                ]),
                ..Default::default()
            }];
            wizard.set_active(true);
            wizard.set_step(1);
            wizard.set_selected_index(0);
            wizard.invoke_manual_ip_edited("mock://typed".into());
            wizard.invoke_manual_add();
            assert!(wizard.get_manual_lookup_streaming());
            wizard.invoke_step_next();
            assert_eq!(wizard.get_step(), 2);
            assert!(!wizard.get_manual_lookup_streaming());

            // The discovered TV's form arrives; a round trip and a turn
            // of the event loop later, whatever the cancelled lookup
            // meant to show would be on screen.
            wait_for_ui(app, |app| app.global::<PairingWizard>().get_schema_valid());
            bench.daemon.get_pairing_schema("mock").await.unwrap();
            drain_ui(app);
            assert_eq!(wizard.get_selected_address(), "mock://office");
            assert_eq!(wizard.get_step(), 2);
            assert_eq!(bench.entries.lock().len(), 1, "no manual entry was added");
            wizard.invoke_cancel();
        }
    }

    /// The configure step's form takes only the reply of the fetch that
    /// last claimed it. Back and a second pick leave two fetches out, and
    /// the first one's reply, landing last, changes nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_schema_reply_for_a_tv_no_longer_shown_is_dropped() {
        let bench = window_bench().await;
        let app = &bench.app;
        let fetches = wizard::SchemaFetches::default();
        let wizard_gen = WizardGen::default();
        let first = fetches.claim(&wizard_gen);
        let second = fetches.claim(&wizard_gen);
        for (address, current) in [("mock://second", second), ("mock://first", first)] {
            let entry = WizardEntry {
                vendor: "mock".into(),
                address: address.into(),
                vendor_data: HashMap::from([
                    ("address".into(), address.into()),
                    ("pairing".into(), "accept".into()),
                ]),
                ..Default::default()
            };
            fetch_and_publish_schema(
                bench.daemon.clone(),
                app.as_weak(),
                "mock".into(),
                entry,
                false,
                current,
            )
            .await;
        }
        drain_ui(app);
        let shown = app
            .global::<PairingWizard>()
            .get_schema_fields()
            .iter()
            .find(|row| row.name == "address")
            .expect("the mock's form has an address field");
        assert_eq!(shown.value, "mock://second");
    }

    fn outcome(
        file: &str,
        result: Option<tisvlay::Result<tisvlay::ReloadReport>>,
    ) -> ReloadOutcome {
        ReloadOutcome {
            file: file.into(),
            result,
        }
    }

    fn reloaded(changed: bool) -> Option<tisvlay::Result<tisvlay::ReloadReport>> {
        Some(Ok(tisvlay::ReloadReport { changed }))
    }

    fn refused(report: &str) -> Option<tisvlay::Result<tisvlay::ReloadReport>> {
        Some(Err(tisvlay::Error::Rpc {
            code: tisvlay::ErrorCode::StoreUnreadable,
            message: report.into(),
        }))
    }

    #[test]
    fn a_reload_names_the_files_that_changed() {
        let summary = reload_summary(vec![
            outcome("daemon.toml", reloaded(true)),
            outcome("session.toml", reloaded(false)),
            outcome("tray.toml", reloaded(true)),
        ]);
        assert_eq!(
            summary,
            ReloadSummary::Toast("Reloaded: daemon.toml, tray.toml".into())
        );
    }

    #[test]
    fn a_reload_with_nothing_to_apply_says_so() {
        let summary = reload_summary(vec![
            outcome("daemon.toml", reloaded(false)),
            outcome("session", None),
        ]);
        assert_eq!(summary, ReloadSummary::Toast("No changes on disk".into()));
    }

    #[test]
    fn a_failed_reload_shows_only_the_failure() {
        let summary = reload_summary(vec![
            outcome("daemon.toml", reloaded(true)),
            outcome("tray.toml", refused("error: bad\n --> /x/tray.toml:6:11")),
        ]);
        assert_eq!(
            summary,
            ReloadSummary::Banner {
                title: "Reload failed: tray.toml".into(),
                message: "error: bad\n --> /x/tray.toml:6:11".into(),
            },
            "no error code suffix, and the applied daemon.toml goes unmentioned"
        );
    }

    #[test]
    fn a_service_that_isnt_running_is_skipped() {
        let summary = reload_summary(vec![
            outcome("daemon.toml", reloaded(true)),
            outcome(
                "tray",
                Some(Err(tisvlay::Error::Unavailable {
                    service: tisvlay::Service::Tray,
                })),
            ),
        ]);
        assert_eq!(
            summary,
            ReloadSummary::Toast("Reloaded: daemon.toml".into())
        );
    }

    #[test]
    fn several_failures_are_each_reported() {
        let summary = reload_summary(vec![
            outcome("daemon.toml", refused("error: one")),
            outcome("tray.toml", refused("error: two")),
        ]);
        assert_eq!(
            summary,
            ReloadSummary::Banner {
                title: "Reload failed: daemon.toml, tray.toml".into(),
                message: "error: one\n\nerror: two".into(),
            }
        );
    }

    #[test]
    fn a_file_is_named_by_its_reported_path() {
        assert_eq!(
            file_label(Ok("/var/lib/tisvlay/daemon.toml".into()), "daemon".into()),
            "daemon.toml"
        );
        assert_eq!(
            file_label(
                Err(tisvlay::Error::Transport {
                    what: "x",
                    source: None
                }),
                "daemon".into()
            ),
            "daemon"
        );
    }

    #[test]
    fn display_choices_lead_with_automatic_and_label_each_connector() {
        let display = |connector: &str, label: &str, connected, name: Option<&str>| {
            serde_json::from_value::<tisvlay::Display>(serde_json::json!({
                "connector": connector,
                "label": label,
                "connected": connected,
                "name": name,
            }))
            .unwrap()
        };
        // Two cards each have an HDMI-A-1, which the daemon labels by
        // their directory names.
        let (names, labels) = display_choices(&[
            display("pci-0000:00:02.0/HDMI-A-1", "card0-HDMI-A-1", false, None),
            display("pci-0000:01:00.0/DP-1", "DP-1", true, None),
            display(
                "pci-0000:01:00.0/HDMI-A-1",
                "card1-HDMI-A-1",
                true,
                Some("LG TV SSCR2"),
            ),
        ]);
        assert_eq!(
            names,
            [
                "",
                "pci-0000:00:02.0/HDMI-A-1",
                "pci-0000:01:00.0/DP-1",
                "pci-0000:01:00.0/HDMI-A-1"
            ]
        );
        assert_eq!(
            labels,
            [
                "Automatic",
                "card0-HDMI-A-1 · disconnected",
                "DP-1 · connected",
                "card1-HDMI-A-1 · LG TV SSCR2",
            ]
        );
    }

    #[test]
    fn find_tv_by_uuid_returns_only_the_matching_row() {
        let tvs = ModelRc::new(VecModel::from(vec![
            TvViewModel {
                uuid: SharedString::from("tv-1"),
                name: SharedString::from("Office"),
                ..Default::default()
            },
            TvViewModel {
                uuid: SharedString::from("tv-2"),
                name: SharedString::from("Bedroom"),
                ..Default::default()
            },
        ]));

        assert_eq!(
            find_tv_by_uuid(&tvs, "tv-2").map(|tv| tv.name),
            Some(SharedString::from("Bedroom"))
        );
        assert!(find_tv_by_uuid(&tvs, "missing").is_none());
    }

    #[test]
    fn current_selection_ignores_empty_invalid_and_none_selections() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().expect("AppWindow::new");
        let profiles = app.global::<Profiles>();
        let weak = app.as_weak();

        assert!(current_selection(&weak).is_none());

        profiles.set_selected_kind(ProfileKind::System);
        assert!(
            current_selection(&weak).is_none(),
            "empty UUID is not selected"
        );

        profiles.set_selected_uuid(SharedString::from("not-a-uuid"));
        assert!(
            current_selection(&weak).is_none(),
            "invalid UUID is ignored"
        );

        let expected = uuid::Uuid::new_v4();
        profiles.set_selected_uuid(SharedString::from(expected.to_string()));
        assert_eq!(
            current_selection(&weak),
            Some((EditorKind::System, expected))
        );

        profiles.set_selected_kind(ProfileKind::None);
        assert!(
            current_selection(&weak).is_none(),
            "None kind is not selected"
        );
    }

    #[test]
    fn error_text_renders_the_cause_chain() {
        let error = tisvlay::Error::Transport {
            what: "connect to the daemon socket",
            source: Some(Box::new(std::io::Error::other("permission denied"))),
        };
        assert_eq!(
            error_text(&error),
            "connect to the daemon socket: permission denied"
        );
    }

    #[test]
    fn volume_callback_clamps_levels_and_preserves_tv_id() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().expect("AppWindow::new");
        let calls: Arc<Mutex<Vec<(String, u8)>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&calls);

        register_volume_callback(&app.global::<Daemon>(), move |tv_id, value| {
            recorded.lock().push((tv_id, value));
        });

        let daemon = app.global::<Daemon>();
        daemon.invoke_set_volume(SharedString::from("tv-low"), -5);
        daemon.invoke_set_volume(SharedString::from("tv-mid"), 40);
        daemon.invoke_set_volume(SharedString::from("tv-high"), 120);

        assert_eq!(
            *calls.lock(),
            vec![
                ("tv-low".into(), 0),
                ("tv-mid".into(), 40),
                ("tv-high".into(), 100),
            ]
        );
    }

    #[test]
    fn mute_and_screen_callbacks_preserve_tv_id_and_boolean_intent() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().expect("AppWindow::new");
        let calls: Arc<Mutex<Vec<(String, String, bool)>>> = Arc::new(Mutex::new(Vec::new()));

        let muted_calls = Arc::clone(&calls);
        register_mute_callback(&app.global::<Daemon>(), move |tv_id, muted| {
            muted_calls.lock().push(("mute".into(), tv_id, muted));
        });
        let screen_calls = Arc::clone(&calls);
        register_screen_callback(&app.global::<Daemon>(), move |tv_id, on| {
            screen_calls.lock().push(("screen".into(), tv_id, on));
        });

        let daemon = app.global::<Daemon>();
        daemon.invoke_set_mute(SharedString::from("tv-mute"), true);
        daemon.invoke_set_screen(SharedString::from("tv-screen"), false);

        assert_eq!(
            *calls.lock(),
            vec![
                ("mute".into(), "tv-mute".into(), true),
                ("screen".into(), "tv-screen".into(), false),
            ]
        );
    }

    #[test]
    fn backlight_and_input_callbacks_preserve_clamped_values_and_ids() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().expect("AppWindow::new");
        let calls: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(Vec::new()));

        let backlight_calls = Arc::clone(&calls);
        register_backlight_callback(&app.global::<Daemon>(), move |tv_id, level| {
            backlight_calls
                .lock()
                .push(("backlight".into(), tv_id, level.to_string()));
        });
        let input_calls = Arc::clone(&calls);
        register_input_callback(&app.global::<Daemon>(), move |tv_id, input| {
            input_calls.lock().push(("input".into(), tv_id, input));
        });

        let daemon = app.global::<Daemon>();
        daemon.invoke_set_backlight(SharedString::from("tv-backlight"), 140);
        daemon.invoke_switch_input(SharedString::from("tv-input"), SharedString::from("HDMI_2"));

        assert_eq!(
            *calls.lock(),
            vec![
                ("backlight".into(), "tv-backlight".into(), "100".into()),
                ("input".into(), "tv-input".into(), "HDMI_2".into()),
            ]
        );
    }

    #[tokio::test]
    async fn with_id_forwards_a_parsed_uuid_to_the_sdk_call() {
        let expected = uuid::Uuid::new_v4();
        let id_text = expected.to_string();
        let actual = with_id(&id_text, |id| async move { Ok::<_, tisvlay::Error>(id) })
            .await
            .expect("a valid model id parses");

        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn with_id_rejects_a_malformed_id_before_calling_the_sdk() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let called = Arc::new(AtomicBool::new(false));
        let call_was_made = Arc::clone(&called);
        let error = with_id("not-a-uuid", move |_| {
            call_was_made.store(true, Ordering::SeqCst);
            async { Ok::<_, tisvlay::Error>(()) }
        })
        .await
        .expect_err("malformed model ids are rejected");

        assert_eq!(
            error.to_string(),
            "invalid id 'not-a-uuid' in the window's model"
        );
        assert!(!called.load(Ordering::SeqCst));
    }
}
