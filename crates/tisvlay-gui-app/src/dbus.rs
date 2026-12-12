//! D-Bus surface for the GUI binary.
//!
//! Two interfaces are served at `/io/github/tisvlay/TisVlay` on the user bus
//! under the well-known name `io.github.tisvlay.TisVlay`, the app ID:
//!
//! - `io.github.tisvlay.TisVlay1` — version + config_path introspection.
//!   Mirrors the version/path fields of the daemon's and session
//!   service's `info` rpcs so external tooling can probe peers
//!   uniformly.
//! - `org.freedesktop.Application` — single-instance activation per
//!   the freedesktop Desktop Entry D-Bus spec. Launchers (KRunner,
//!   the Plasma app menu, GNOME Shell, the tray's "Settings"
//!   button) call `Activate(platform_data)` to either auto-spawn
//!   the GUI (via the session `.service` file) or raise the
//!   existing window. We implement the three required methods —
//!   Activate, Open, ActivateAction — even though only Activate
//!   carries semantic weight today; Open and ActivateAction fall
//!   through to Activate so launchers that prefer them still work.
//!
//! The bus name is claimed *before* the Slint window is created.
//! On conflict — another GUI instance is running — the new process
//! proxies an Activate call to the existing owner and exits without
//! flashing a half-built window.

use anyhow::{Context, Result};
use slint::ComponentHandle;
use slint::winit_030::WinitWindowAccessor;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tisvlay_runtime::client::{APP_ID, APP_OBJECT_PATH};
use tracing::{info, warn};
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::interface;
use zbus::names::WellKnownName;
use zbus::zvariant::{OwnedValue, Value};

use crate::AppWindow;

pub(crate) const GUI_BUS_NAME: &str = APP_ID;
const GUI_OBJECT_PATH: &str = APP_OBJECT_PATH;
const APPLICATION_INTERFACE: &str = "org.freedesktop.Application";

/// Result of attempting to claim the GUI's well-known bus name.
///
/// The caller dispatches on this: [`Primary`](Self::Primary)
/// proceeds with normal startup (interfaces are already
/// registered by [`try_claim_and_serve`]); [`Proxied`](Self::Proxied)
/// means another instance already owns the name and was handed
/// the activation request — the caller should return from `run()`.
pub(crate) enum ClaimResult {
    /// This process won the bus name. Hold onto the connection for
    /// the lifetime of the GUI: the name claim and the object server
    /// go when its last handle does, and [`release_name`] gives the
    /// name back sooner.
    Primary(zbus::Connection),
    /// Another instance owns the name; an `Activate` call has
    /// already been proxied to it. Exit cleanly.
    Proxied,
}

/// Connect to the user bus, register the `TisVlay1` and
/// `org.freedesktop.Application` interfaces, *then* claim
/// `io.github.tisvlay.TisVlay` with `DO_NOT_QUEUE` semantics.
///
/// **Order matters.** KDE's KIO launcher (`DBusActivationRunner`
/// in `kio/src/gui/dbusactivationrunner.cpp`) calls
/// `org.freedesktop.Application.Activate` on our bus name as part
/// of cold-spawn. `dbus-daemon` queues that call waiting for the
/// well-known name to be claimed. If we claim the name first and
/// register the interfaces later, the queued call is delivered
/// during the gap — and `zbus` drops it (per its own warning,
/// "Method calls arriving before interfaces are registered may
/// be lost"). The launcher times out at 25 s waiting for a reply,
/// surfacing as "Did not receive a reply" / "Remote peer
/// disconnected" notifications. Registering interfaces first
/// ensures the queued call hits a ready handler the moment the
/// name is claimed.
///
/// The returned [`Activation`] handle is the cross-thread wiring
/// between the D-Bus interface methods (which run on zbus worker
/// tasks) and the Slint main thread:
///
/// - `cold_spawn_token` carries the first inbound Activate's
///   `activation-token` to the `BackendSelector::with_winit_window_
///   attributes_hook` closure (read at `AppWindow::new()`).
/// - `window` is populated by the caller after `AppWindow::new()`
///   returns; subsequent re-activation handlers read it to call
///   `winit::Window::request_user_attention` for the taskbar
///   pulse.
///
/// In the `Proxied` path (another instance owns the name), the
/// registered interfaces sit on a connection we're about to drop
/// — unused but cheap. The activation handle is still returned
/// but never used.
pub(crate) async fn try_claim_and_serve(
    config_path: Option<PathBuf>,
) -> Result<(ClaimResult, Activation)> {
    let connection = zbus::Connection::session()
        .await
        .context("Failed to connect to user D-Bus")?;

    claim_on_connection(connection, config_path).await
}

async fn claim_on_connection(
    connection: zbus::Connection,
    config_path: Option<PathBuf>,
) -> Result<(ClaimResult, Activation)> {
    let gui_service = GuiService::new(config_path);
    let (app_service, activation) = ApplicationService::new();

    connection
        .object_server()
        .at(GUI_OBJECT_PATH, gui_service)
        .await
        .context("Failed to serve TisVlay1 interface")?;
    connection
        .object_server()
        .at(GUI_OBJECT_PATH, app_service)
        .await
        .context("Failed to serve org.freedesktop.Application interface")?;

    let name = WellKnownName::try_from(GUI_BUS_NAME).expect("static bus name is well-formed");
    let reply = match connection
        .request_name_with_flags(name, RequestNameFlags::DoNotQueue.into())
        .await
    {
        Ok(reply) => reply,
        Err(zbus::Error::NameTaken) => RequestNameReply::Exists,
        Err(error) => return Err(error).context("Failed to request io.github.tisvlay.TisVlay"),
    };

    match reply {
        RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => {
            info!(
                bus_name = GUI_BUS_NAME,
                path = GUI_OBJECT_PATH,
                "GUI D-Bus interfaces registered and bus name claimed"
            );
            Ok((ClaimResult::Primary(connection), activation))
        }
        RequestNameReply::Exists | RequestNameReply::InQueue => {
            info!(
                bus_name = GUI_BUS_NAME,
                "Another tisvlay-gui instance is running; proxying Activate and exiting"
            );
            proxy_activate(&connection).await?;
            Ok((ClaimResult::Proxied, activation))
        }
    }
}

/// Give the GUI's bus name back once its window has closed, so the next
/// launch starts a window of its own. Asked of the bus, since dropping a
/// handle gives nothing back while others are held: the window's
/// callbacks keep clones, and the connection keeps its name and its
/// object server until the last of them goes.
pub(crate) async fn release_name(connection: &zbus::Connection) {
    if let Err(error) = connection.release_name(GUI_BUS_NAME).await {
        warn!(%error, bus_name = GUI_BUS_NAME, "couldn't release the GUI's bus name");
    }
}

/// Hand off to the existing GUI owner: build a proxy and call
/// `Activate(a{sv})` with empty `platform_data`. The receiving
/// instance dispatches through [`ApplicationService::raise`],
/// which pulses the taskbar via `request_user_attention` — no
/// token from us needed, since the existing instance owns the
/// surface that issues the xdg-activation request.
async fn proxy_activate(connection: &zbus::Connection) -> Result<()> {
    let proxy = zbus::Proxy::new(
        connection,
        GUI_BUS_NAME,
        GUI_OBJECT_PATH,
        APPLICATION_INTERFACE,
    )
    .await
    .context("Failed to build Application proxy")?;

    let platform_data: HashMap<String, Value<'_>> = HashMap::new();
    let _: () = proxy
        .call("Activate", &(platform_data,))
        .await
        .context("Failed to call Activate on existing GUI instance")?;
    Ok(())
}

// ----------------------------------------------------------------
// io.github.tisvlay.TisVlay1 — peer introspection. Mirrors the version/path
// fields of the other peers' `info` rpcs; external tooling probes
// them uniformly across all four peers (daemon, session, tray, GUI).
// ----------------------------------------------------------------

pub(crate) struct GuiService {
    config_path: Option<PathBuf>,
}

impl GuiService {
    pub(crate) fn new(config_path: Option<PathBuf>) -> Self {
        Self { config_path }
    }
}

#[interface(name = "io.github.tisvlay.TisVlay1")]
impl GuiService {
    /// Compile-time version of the running GUI binary.
    #[zbus(property(emits_changed_signal = "const"))]
    fn version(&self) -> &'static str {
        env!("CARGO_PKG_VERSION")
    }

    /// Resolved on-disk path of the GUI's config file. Empty
    /// string until the GUI gains persistent settings (window
    /// state, theme overrides, etc.).
    #[zbus(property(emits_changed_signal = "const"))]
    fn config_path(&self) -> String {
        self.config_path
            .as_ref()
            .and_then(|p| p.to_str())
            .unwrap_or_default()
            .to_string()
    }
}

// ----------------------------------------------------------------
// org.freedesktop.Application — Desktop Entry D-Bus activation.
// ----------------------------------------------------------------
//
// Spec: https://specifications.freedesktop.org/desktop-entry/latest/dbus.html
//
// Activate / Open / ActivateAction all extract the optional
// `platform_data["activation-token"]` and dispatch through
// `ApplicationService::raise`, which routes on whether the
// AppWindow exists yet (cold-spawn vs re-activation). Full design
// rationale lives in docs/kde/gui-application-activation.md.

/// Cross-thread state shared between the zbus interface handlers
/// (worker threads) and the Slint main thread. Cloneable — both
/// sides hold their own [`Arc`]-cloned handles.
#[derive(Clone)]
pub(crate) struct Activation {
    /// First-Activate `activation-token`, captured by the handler
    /// before the AppWindow exists. Read once by the
    /// `BackendSelector::with_winit_window_attributes_hook`
    /// closure at `AppWindow::new()` time, applied to the
    /// surface via `WindowAttributesExtStartupNotify::
    /// with_activation_token`. Cleared by the hook on `take()`.
    pub(crate) cold_spawn_token: Arc<Mutex<Option<String>>>,
    /// `AppWindow` weak reference, set by the caller once
    /// `AppWindow::new()` returns. Read by `raise()` on re-
    /// activations to post a `request_user_attention` via
    /// `slint::invoke_from_event_loop`. Empty until set —
    /// re-activations arriving before this point fall into
    /// the cold-spawn branch (token stashed for the hook).
    pub(crate) window: Arc<OnceLock<slint::Weak<AppWindow>>>,
}

impl Activation {
    fn new() -> Self {
        Self {
            cold_spawn_token: Arc::new(Mutex::new(None)),
            window: Arc::new(OnceLock::new()),
        }
    }
}

pub(crate) struct ApplicationService {
    activation: Activation,
}

impl ApplicationService {
    pub(crate) fn new() -> (Self, Activation) {
        let activation = Activation::new();
        (
            Self {
                activation: activation.clone(),
            },
            activation,
        )
    }
}

#[interface(name = "org.freedesktop.Application")]
impl ApplicationService {
    fn activate(&self, platform_data: HashMap<String, OwnedValue>) {
        let token = extract_activation_token(&platform_data);
        info!(
            method = "Activate",
            token_present = token.is_some(),
            "Application call received"
        );
        self.raise(token);
    }

    /// We register no MIME types and don't handle URIs today;
    /// treat as a plain activation so launchers that prefer
    /// `Open` still bring the window forward.
    fn open(&self, _uris: Vec<String>, platform_data: HashMap<String, OwnedValue>) {
        let token = extract_activation_token(&platform_data);
        info!(
            method = "Open",
            token_present = token.is_some(),
            "Application call received"
        );
        self.raise(token);
    }

    /// The `.desktop` entry declares no `Actions` yet; required by
    /// the spec to implement the method.
    fn activate_action(
        &self,
        action_name: String,
        _parameter: Vec<OwnedValue>,
        platform_data: HashMap<String, OwnedValue>,
    ) {
        let token = extract_activation_token(&platform_data);
        info!(
            method = "ActivateAction",
            action = %action_name,
            token_present = token.is_some(),
            "Application call received"
        );
        self.raise(token);
    }
}

impl ApplicationService {
    fn raise(&self, activation_token: Option<String>) {
        // Dispatch on AppWindow existence. Full design rationale,
        // KWin FSP mapping, and the `gdbus` smoke-test caveat are
        // in docs/kde/gui-application-activation.md.
        //
        // - **Re-activation path** (window exists): post to the
        //   Slint event loop and call
        //   `request_user_attention(Informational)` via
        //   `WinitWindowAccessor::with_winit_window`. The
        //   `activation_token` from `platform_data` is ignored —
        //   winit issues its own `Attention`-flagged xdg-
        //   activation-v1 token bound to our surface.
        //
        // - **Cold-spawn path** (window not yet constructed):
        //   stash the inbound `activation-token` in
        //   `Activation::cold_spawn_token`. The
        //   `BackendSelector::with_winit_window_attributes_hook`
        //   in `lib.rs` reads it at `AppWindow::new()` time and
        //   applies it via `with_activation_token`. Multiple
        //   cold-spawn Activates overwrite the slot; most recent
        //   wins at hook time.
        if let Some(weak) = self.activation.window.get() {
            let weak = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = weak.upgrade() {
                    use slint::winit_030::winit::window::UserAttentionType;
                    app.window().with_winit_window(|w| {
                        w.request_user_attention(Some(UserAttentionType::Informational));
                    });
                    // A remote user re-opening the window sees where
                    // they are: focus the active pane's sidebar item,
                    // unless something already has focus.
                    if app.global::<crate::Couch>().get_active() {
                        app.invoke_focus_on_reactivation();
                    }
                }
            });
            return;
        }
        if let Some(token) = activation_token
            && let Ok(mut guard) = self.activation.cold_spawn_token.lock()
        {
            *guard = Some(token);
        }
    }
}

fn extract_activation_token(platform_data: &HashMap<String, OwnedValue>) -> Option<String> {
    let value = platform_data.get("activation-token")?.clone();
    String::try_from(value).ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn warm_activation_uses_the_window_not_the_cold_token_slot() {
        let app = AppWindow::new().unwrap();
        let (service, activation) = ApplicationService::new();
        assert!(activation.window.set(app.as_weak()).is_ok());
        service.raise(Some("ignored-for-warm-activation".into()));
        slint::quit_event_loop().unwrap();
        slint::run_event_loop().unwrap();
        assert!(activation.cold_spawn_token.lock().unwrap().is_none());
        drop(app);
        service.raise(Some("window-is-gone".into()));
        slint::quit_event_loop().unwrap();
        slint::run_event_loop().unwrap();
        assert!(activation.cold_spawn_token.lock().unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn private_bus_claim_properties_activation_and_handoff() {
        let bus = tisvlay_test::dbus::PrivateBus::isolated();
        let (claim, activation) =
            claim_on_connection(bus.connect().await.unwrap(), Some("/tmp/gui.toml".into()))
                .await
                .unwrap();
        let ClaimResult::Primary(primary) = claim else {
            panic!("first connection owns the GUI name")
        };
        let peer = bus.connect().await.unwrap();
        let info = zbus::Proxy::new(
            &peer,
            GUI_BUS_NAME,
            GUI_OBJECT_PATH,
            "io.github.tisvlay.TisVlay1",
        )
        .await
        .unwrap();
        assert_eq!(
            info.get_property::<String>("Version").await.unwrap(),
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(
            info.get_property::<String>("ConfigPath").await.unwrap(),
            "/tmp/gui.toml"
        );
        let app = zbus::Proxy::new(&peer, GUI_BUS_NAME, GUI_OBJECT_PATH, APPLICATION_INTERFACE)
            .await
            .unwrap();
        let data = HashMap::from([("activation-token", Value::from("activate-token"))]);
        let _: () = app.call("Activate", &(data,)).await.unwrap();
        assert_eq!(
            activation.cold_spawn_token.lock().unwrap().as_deref(),
            Some("activate-token")
        );
        let data = HashMap::from([("activation-token", Value::from("open-token"))]);
        let _: () = app
            .call("Open", &(vec!["file:///tmp/example"], data))
            .await
            .unwrap();
        assert_eq!(
            activation.cold_spawn_token.lock().unwrap().as_deref(),
            Some("open-token")
        );
        let data = HashMap::from([("activation-token", Value::from("action-token"))]);
        let _: () = app
            .call(
                "ActivateAction",
                &("settings", Vec::<Value<'_>>::new(), data),
            )
            .await
            .unwrap();
        assert_eq!(
            activation.cold_spawn_token.lock().unwrap().as_deref(),
            Some("action-token")
        );
        let (second, _) = claim_on_connection(bus.connect().await.unwrap(), None)
            .await
            .unwrap();
        assert!(matches!(second, ClaimResult::Proxied));
        assert_eq!(
            activation.cold_spawn_token.lock().unwrap().as_deref(),
            Some("action-token")
        );
        primary.close().await.unwrap();
        let (third, _) = claim_on_connection(bus.connect().await.unwrap(), None)
            .await
            .unwrap();
        let ClaimResult::Primary(replacement) = third else {
            panic!("name can be reclaimed after shutdown")
        };
        let replacement_info = zbus::Proxy::new(
            &peer,
            GUI_BUS_NAME,
            GUI_OBJECT_PATH,
            "io.github.tisvlay.TisVlay1",
        )
        .await
        .unwrap();
        assert_eq!(
            replacement_info
                .get_property::<String>("ConfigPath")
                .await
                .unwrap(),
            ""
        );
        replacement.close().await.unwrap();
    }

    /// A connection that has closed can't claim the name, and says which.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_closed_connection_fails_the_claim_naming_the_name() {
        let bus = tisvlay_test::dbus::PrivateBus::isolated();
        let connection = bus.connect().await.unwrap();
        let closed = connection.clone();
        connection.close().await.unwrap();
        let error = claim_on_connection(closed, None)
            .await
            .err()
            .expect("a closed connection can't claim the name");
        assert!(format!("{error:#}").contains(GUI_BUS_NAME), "{error:#}");
    }

    /// A released name is free for the next launch while handles to the
    /// connection are still held, as the window's callbacks hold them.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_released_name_is_free_while_the_connection_is_still_held() {
        let bus = tisvlay_test::dbus::PrivateBus::isolated();
        let (claim, _activation) = claim_on_connection(bus.connect().await.unwrap(), None)
            .await
            .unwrap();
        let ClaimResult::Primary(primary) = claim else {
            panic!("first connection owns the GUI name")
        };
        let held = primary.clone();
        release_name(&primary).await;
        drop(primary);
        let (next, _activation) = claim_on_connection(bus.connect().await.unwrap(), None)
            .await
            .unwrap();
        assert!(
            matches!(next, ClaimResult::Primary(_)),
            "the next launch owns the name"
        );
        drop(held);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn activation_without_a_primary_reports_the_proxy_error() {
        let bus = tisvlay_test::dbus::PrivateBus::isolated();
        let connection = bus.connect().await.unwrap();
        let error = proxy_activate(&connection).await.unwrap_err();
        assert!(error.to_string().contains("Failed to call Activate"));
    }

    #[test]
    fn activation_tokens_require_a_string_and_absent_tokens_preserve_the_slot() {
        let (service, activation) = ApplicationService::new();
        service.raise(Some("kept".into()));
        service.activate(HashMap::new());
        service.activate(HashMap::from([(
            "activation-token".into(),
            OwnedValue::from(42u32),
        )]));
        assert_eq!(
            activation.cold_spawn_token.lock().unwrap().as_deref(),
            Some("kept")
        );
    }
}
