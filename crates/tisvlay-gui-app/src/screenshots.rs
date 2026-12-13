//! Makes the user guide's screenshots of the settings window: the real
//! window, filled from made-up state, drawn off screen by Slint's
//! software renderer and written as PNG files. No display, no daemon and
//! nobody at the mouse, so they can be made again whenever the window
//! changes (`just docs-screenshots`). Built only with the `screenshots`
//! feature: the shipped window has no software renderer.
//!
//! The window's clock is the tool's own: it stands still while a picture
//! is drawn and moves only by the steps `settle` takes, so whatever the
//! window animates (the scan's sweep, the pulsing dot) stands at the same
//! place in every run, and one machine makes the same bytes each time.
//! The fonts and the icon theme are the machine's, so two machines don't;
//! nothing compares them with the pictures in the repository.

use std::cell::Cell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write as _};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter, WindowEvent};
use slint::{ComponentHandle as _, Model as _, ModelRc, SharedString, VecModel};
use tisvlay::{Automation, LinkWait, SystemProfileBody, TvInfo, UserProfileBody};
use tisvlay_core::{
    Capabilities, DEFAULT_SYSTEM_PROFILE_UUID, DEFAULT_USER_PROFILE_UUID, PowerState,
};
use tisvlay_gui_ui::{
    AppWindow, PairingFieldRow, PairingWizard, Pane, ProfileKind, Profiles, ServiceHealth, Theme,
    Tray, TrayNotificationSettings, VendorOption, WizardDiscoveredTv,
};
use uuid::Uuid;

use crate::about::{PeerInfo, Presence, make_about_components};
use crate::profiles::{EditorKind, ProfileEditorState, prepare_editor_rows, show_editor_rows};
use crate::state::{SnapshotInputs, convert_snapshot};
use crate::state_watch::push_snapshot;

/// The size the window opens at, in its own pixels.
const SIZE: (f32, f32) = (720.0, 480.0);
/// How many pixels of the picture to each of the window's.
const SCALE: f32 = 2.0;
/// How many times Slint's timers and animations are stepped before a
/// capture, there being no event loop to run them: enough for a change
/// of pane to finish moving.
const SETTLE_STEPS: u32 = 20;
/// How far the window's clock moves at each such step.
const SETTLE_STEP: Duration = Duration::from_millis(20);

/// A platform with one window that is drawn only when asked, and a clock
/// that moves only when stepped.
struct OffScreen {
    window: Rc<MinimalSoftwareWindow>,
    clock: Rc<Cell<Duration>>,
}

impl Platform for OffScreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> Duration {
        self.clock.get()
    }
}

/// The scheme a desktop would report, which decides the window's theme.
#[derive(Clone, Copy)]
enum Scheme {
    Dark,
    Light,
}

/// The desktop's accent color, as red, green and blue: what the window
/// is told under Breeze Dark for a swatch of Plasma's color settings,
/// which Plasma darkens for a dark scheme before it reports it. Blue is
/// the scheme's own.
type Accent = (u8, u8, u8);
const BLUE: Accent = (0x3d, 0xae, 0xe9);
const GREEN: Accent = (0x30, 0x9b, 0x21);
const LAVENDER: Accent = (0x6c, 0x53, 0xa6);
const RED: Accent = (0xa9, 0x31, 0x44);
const YELLOW: Accent = (0xa8, 0x92, 0x2a);
const MAGENTA: Accent = (0xa8, 0x32, 0x77);

/// What a screenshot has the window show.
#[derive(Clone, Copy)]
enum View {
    /// The TVs pane, on the TV with this name.
    Tv(&'static str),
    /// The Profiles pane, on the profile of this kind and name.
    Profile(EditorKind, &'static str),
    Settings,
    About,
    /// The pairing wizard's first step, with TVs found.
    WizardDiscovery,
    /// Its second, with the found TV's fields filled in.
    WizardConfigure,
}

/// One screenshot: its file, how the desktop looks, and the view.
struct Shot {
    file: &'static str,
    scheme: Scheme,
    accent: Accent,
    view: View,
}

const SHOTS: &[Shot] = &[
    Shot {
        file: "tvs_pane.png",
        scheme: Scheme::Dark,
        accent: BLUE,
        view: View::Tv(OFFICE),
    },
    Shot {
        file: "tvs_pane_2.png",
        scheme: Scheme::Light,
        accent: BLUE,
        view: View::Tv(DEN),
    },
    Shot {
        file: "profiles_pane_system.png",
        scheme: Scheme::Dark,
        accent: GREEN,
        view: View::Profile(EditorKind::System, "Work"),
    },
    Shot {
        file: "profiles_pane_user.png",
        scheme: Scheme::Dark,
        accent: LAVENDER,
        view: View::Profile(EditorKind::User, "Quiet"),
    },
    Shot {
        file: "settings_pane.png",
        scheme: Scheme::Dark,
        accent: RED,
        view: View::Settings,
    },
    Shot {
        file: "about_pane.png",
        scheme: Scheme::Dark,
        accent: BLUE,
        view: View::About,
    },
    Shot {
        file: "wizard_discovery.png",
        scheme: Scheme::Dark,
        accent: YELLOW,
        view: View::WizardDiscovery,
    },
    Shot {
        file: "wizard_pairing.png",
        scheme: Scheme::Dark,
        accent: MAGENTA,
        view: View::WizardConfigure,
    },
];

const OFFICE: &str = "Office";
const DEN: &str = "Den";
const WORK: Uuid = Uuid::from_u128(0x5ca1_ab1e_0000_4000_8000_0000_0000_0001);
const QUIET: Uuid = Uuid::from_u128(0x5ca1_ab1e_0000_4000_8000_0000_0000_0002);

/// The inputs a made-up TV has.
fn inputs() -> Vec<(String, String)> {
    (1..=4)
        .map(|n| (format!("HDMI_{n}"), format!("HDMI {n}")))
        .collect()
}

/// A paired TV on the LG backend, connected, on and automated; what a
/// scene wants otherwise it changes. The SDK's view of a TV can't be
/// written out whole from outside it, so it is filled field by field.
fn lg(id: u128, name: &str, address: &str, model: &str) -> TvInfo {
    let mut tv = TvInfo::default();
    tv.uuid = Uuid::from_u128(id);
    tv.name = name.to_string();
    tv.vendor = "lg".to_string();
    tv.brand = "lg".to_string();
    tv.capabilities = Capabilities::all();
    tv.connected = true;
    tv.managed = true;
    tv.eligible = true;
    tv.automation = Automation::Automated;
    tv.primary_input = "HDMI_1".to_string();
    tv.hardware_id.manufacturer = Some("LG Electronics".to_string());
    tv.hardware_id.model = Some(model.to_string());
    tv.primary_descriptor = address.to_string();
    tv.vendor_config = vec![
        ("IP".to_string(), address.to_string()),
        ("MAC".to_string(), "CA:FE:C0:FF:EE:00".to_string()),
    ];
    tv.power_state = PowerState::Active;
    tv.supports_wake = true;
    tv.is_screen_on = true;
    tv.volume = Some(16);
    tv.muted = Some(false);
    tv.current_input = Some("HDMI_1".to_string());
    tv.backlight = Some(17);
    tv.inputs = inputs();
    tv
}

/// The made-up TVs: one of each way a TV's automation can stand.
fn tvs() -> Vec<TvInfo> {
    let mut office = lg(1, OFFICE, "192.168.4.170", "OLED42C3PUA");
    office.system_profile = Some(WORK);

    let mut den = lg(2, DEN, "192.168.4.171", "OLED65G4SUB");
    den.stream_armed = true;
    den.automation = Automation::Paused;

    let mut office_cec = lg(3, "Office (CEC)", "/dev/cec0", "OLED42C3PUA");
    office_cec.vendor = "cec".to_string();
    office_cec.connected = false;
    office_cec.waiting_for = Some(LinkWait::Device);
    office_cec.automation = Automation::Unreachable;
    office_cec.capabilities = Capabilities::POWER | Capabilities::SCREEN;
    office_cec.vendor_config = vec![("Device".to_string(), "/dev/cec0".to_string())];
    office_cec.power_state = PowerState::Unknown;
    office_cec.is_screen_on = false;
    office_cec.volume = None;
    office_cec.muted = None;
    office_cec.backlight = None;
    office_cec.current_input = None;
    office_cec.inputs = Vec::new();

    let mut garage = lg(4, "Garage", "192.168.4.172", "OLED48C2PUA");
    garage.managed = false;
    garage.eligible = false;
    garage.automation = Automation::Unmanaged;
    garage.power_state = PowerState::Standby;
    garage.is_screen_on = false;

    vec![office, den, office_cec, garage]
}

/// The made-up state: the TVs, and a profile of each kind beside the
/// default ones.
fn made_up() -> SnapshotInputs {
    let system = |name: &str| SystemProfileBody {
        name: name.to_string(),
        ..SystemProfileBody::full_default()
    };
    let user = |name: &str| UserProfileBody {
        name: name.to_string(),
        ..UserProfileBody::full_default()
    };
    let tvs = tvs();
    let user_profile_by_uuid = tvs
        .iter()
        .filter(|tv| tv.name == DEN)
        .map(|tv| (tv.uuid, QUIET))
        .collect();
    SnapshotInputs {
        tvs,
        system_profile_bodies: HashMap::from([
            (DEFAULT_SYSTEM_PROFILE_UUID, system("default")),
            (WORK, system("Work")),
        ]),
        user_profile_bodies: HashMap::from([
            (DEFAULT_USER_PROFILE_UUID, user("default")),
            (QUIET, user("Quiet")),
        ]),
        user_profile_by_uuid,
    }
}

/// Tell the window the desktop's scheme. A platform made outside Slint
/// has no public way to, so this goes through Slint's internals, pinned
/// to the release the window is built with.
fn set_scheme(app: &AppWindow, scheme: Scheme) {
    let scheme = match scheme {
        Scheme::Dark => i_slint_core::items::ColorScheme::Dark,
        Scheme::Light => i_slint_core::items::ColorScheme::Light,
    };
    i_slint_core::window::WindowInner::from_pub(app.window())
        .context()
        .set_color_scheme(scheme);
}

/// The place in `rows` of the one `wanted`, as a selection names it.
fn place<Row>(rows: &ModelRc<Row>, what: &str, wanted: impl Fn(&Row) -> bool) -> Result<i32>
where
    Row: Clone + 'static,
{
    let at = rows
        .iter()
        .position(|row| wanted(&row))
        .with_context(|| format!("the made-up state has no {what}"))?;
    i32::try_from(at).context("a list longer than a selection can name")
}

/// The profile editor's layers, filled from the made-up state as the
/// watch loop fills them from the services.
fn editor(state: &SnapshotInputs) -> ProfileEditorState {
    let mut editor = ProfileEditorState::default();
    for (uuid, body) in &state.system_profile_bodies {
        editor.system.cache_body(*uuid, body.clone());
    }
    for (uuid, body) in &state.user_profile_bodies {
        editor.user.cache_body(*uuid, body.clone());
    }
    editor
}

/// The pairing wizard as it stands with TVs found, and for `configure`
/// with the second of them picked.
fn show_wizard(app: &AppWindow, configure: bool) {
    let found = |id: &str, name: &str, vendor: &str, address: &str, model: &str, source: &str| {
        WizardDiscoveredTv {
            id: id.into(),
            name: name.into(),
            vendor: vendor.into(),
            brand: "lg".into(),
            address: address.into(),
            hw_model: model.into(),
            source_label: source.into(),
            access_warning: false,
        }
    };
    let wizard = app.global::<PairingWizard>();
    wizard.set_discovered(ModelRc::new(VecModel::from(vec![
        found(
            "cec-0",
            "OLED42C3PU",
            "cec",
            "/dev/cec0",
            "OLED42C3PU",
            "CEC",
        ),
        found(
            "lg-1",
            "[LG] webOS TV OLED55G3PUA",
            "lg",
            "192.168.1.115",
            "OLED55G3PUA",
            "SSDP",
        ),
        found(
            "lg-2",
            "[LG] webOS TV OLED42C3PUA",
            "lg",
            "192.168.1.116",
            "OLED42C3PUA",
            "SSDP",
        ),
    ])));
    let vendor = |id: &str, name: &str, label: &str, placeholder: &str, is_ip: bool| VendorOption {
        id: id.into(),
        name: name.into(),
        supports_ipv4: is_ip,
        supports_ipv6: is_ip,
        primary_label: label.into(),
        primary_placeholder: placeholder.into(),
        primary_is_ip: is_ip,
    };
    wizard.set_supported_vendors(ModelRc::new(VecModel::from(vec![
        vendor("cec", "HDMI CEC", "CEC device", "/dev/cec0", false),
        vendor("lg", "LG WebOS", "IP", "192.168.1.50", true),
    ])));
    wizard.set_supported_vendor_names(ModelRc::new(VecModel::from(vec![
        SharedString::from("HDMI CEC"),
        SharedString::from("LG WebOS"),
    ])));
    wizard.set_discovery_streaming(true);
    wizard.set_selected_index(1);
    wizard.set_step(if configure { 2 } else { 1 });
    if configure {
        wizard.set_tv_name("[LG] webOS TV OLED55G3PUA".into());
        wizard.set_selected_vendor("lg".into());
        wizard.set_selected_vendor_name("LG WebOS".into());
        wizard.set_selected_address("192.168.1.115".into());
        wizard.set_selected_hw_model("OLED55G3PUA".into());
        // The two fields the LG backend asks for, as discovery fills
        // them in.
        let field =
            |name: &str, label: &str, kind: &str, helper: &str, value: &str| PairingFieldRow {
                name: name.into(),
                label: label.into(),
                helper: helper.into(),
                field_type: kind.into(),
                required: name == "ip",
                placeholder: SharedString::default(),
                options: ModelRc::default(),
                value: value.into(),
                state: "valid".into(),
                error: SharedString::default(),
                autofilled: true,
            };
        wizard.set_schema_fields(ModelRc::new(VecModel::from(vec![
            field(
                "ip",
                "IP",
                "ip",
                "LAN address of the TV's WebOS interface.",
                "192.168.1.115",
            ),
            field(
                "mac",
                "MAC",
                "mac",
                "Wake-on-LAN address, for powering the TV on.",
                "CA:FE:C0:FF:EE:00",
            ),
        ])));
        wizard.set_schema_valid(true);
    }
    wizard.set_active(true);
    app.set_active_pane(Pane::Tvs);
}

/// Have the window show `view` of the made-up `state`.
fn show(app: &AppWindow, state: &SnapshotInputs, view: View) -> Result<()> {
    app.global::<PairingWizard>().set_active(false);
    match view {
        View::Tv(name) => {
            let at = place(&app.get_tvs(), name, |row| row.name == name)?;
            app.set_active_pane(Pane::Tvs);
            app.set_selected_tv_index(at);
        }
        View::Profile(kind, name) => {
            let (slint_kind, uuid) = match kind {
                EditorKind::System => (
                    ProfileKind::System,
                    *state
                        .system_profile_bodies
                        .iter()
                        .find(|(_, body)| body.name == name)
                        .with_context(|| format!("the made-up state has no {name}"))?
                        .0,
                ),
                EditorKind::User => (
                    ProfileKind::User,
                    *state
                        .user_profile_bodies
                        .iter()
                        .find(|(_, body)| body.name == name)
                        .with_context(|| format!("the made-up state has no {name}"))?
                        .0,
                ),
            };
            let profiles = app.global::<Profiles>();
            let rows = match kind {
                EditorKind::System => profiles.get_system(),
                EditorKind::User => profiles.get_user(),
            };
            let row = rows
                .iter()
                .find(|row| row.uuid == uuid.to_string())
                .with_context(|| format!("the window lists no {name}"))?;
            profiles.set_selected_kind(slint_kind);
            profiles.set_selected_uuid(row.uuid.clone());
            profiles.set_selected_row(row);
            show_editor_rows(app, prepare_editor_rows(&mut editor(state), kind, uuid));
            app.set_active_pane(Pane::Profiles);
        }
        View::Settings => app.set_active_pane(Pane::Settings),
        View::About => app.set_active_pane(Pane::About),
        View::WizardDiscovery => show_wizard(app, false),
        View::WizardConfigure => show_wizard(app, true),
    }
    Ok(())
}

/// Step the window's clock, and with it Slint's timers and animations,
/// there being no event loop to.
fn settle(window: &MinimalSoftwareWindow, clock: &Cell<Duration>) {
    for _ in 0..SETTLE_STEPS {
        clock.set(clock.get() + SETTLE_STEP);
        slint::platform::update_timers_and_animations();
        window.draw_if_needed(|_| {});
    }
}

fn capture(
    app: &AppWindow,
    window: &MinimalSoftwareWindow,
    clock: &Cell<Duration>,
    state: &SnapshotInputs,
    shot: &Shot,
    out: &Path,
) -> Result<()> {
    set_scheme(app, shot.scheme);
    let (red, green, blue) = shot.accent;
    app.global::<Theme>()
        .set_accent(slint::Color::from_rgb_u8(red, green, blue));
    show(app, state, shot.view)?;
    settle(window, clock);
    let pixels = app
        .window()
        .take_snapshot()
        .map_err(|error| anyhow::anyhow!("the window couldn't be drawn: {error}"))?;
    let path = out.join(shot.file);
    let file = File::create(&path).with_context(|| format!("couldn't make {}", path.display()))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), pixels.width(), pixels.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(pixels.as_bytes()))
        .with_context(|| format!("couldn't write {}", path.display()))?;
    writeln!(std::io::stdout(), "{}", path.display())?;
    Ok(())
}

/// Make every screenshot into `out`, which is made if it isn't there.
pub fn run(out: &Path) -> Result<()> {
    std::fs::create_dir_all(out).with_context(|| format!("couldn't make {}", out.display()))?;

    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let clock = Rc::new(Cell::new(Duration::ZERO));
    slint::platform::set_platform(Box::new(OffScreen {
        window: window.clone(),
        clock: clock.clone(),
    }))
    .map_err(|error| anyhow::anyhow!("Slint already has a platform: {error}"))?;

    let app = AppWindow::new().context("the window couldn't be built")?;
    app.window()
        .dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: SCALE,
        });
    app.window()
        .set_size(slint::LogicalSize::new(SIZE.0, SIZE.1));
    crate::load_icons(&app);

    // What the window's own start reads of itself and of the services:
    // here every part is running, and of one release.
    let release = env!("CARGO_PKG_VERSION");
    let peer = |file: &str| PeerInfo {
        version: release.to_string(),
        config_path: format!("/home/viewer/.config/tisvlay/{file}"),
    };
    let (daemon, session, tray) = (peer("daemon.toml"), peer("session.toml"), peer("tray.toml"));
    app.set_gui_version(release.into());
    app.set_about_components(ModelRc::new(VecModel::from(make_about_components(
        "main",
        (Presence::Up, Some(&daemon)),
        (Presence::Up, Some(&session)),
        (Presence::Up, Some(&tray)),
        Some(release),
    ))));
    app.set_daemon_available(true);
    app.set_daemon_loading(false);
    app.set_daemon_health(ServiceHealth::Ok);
    app.set_session_health(ServiceHealth::Ok);
    app.set_tray_health(ServiceHealth::Ok);
    let tray_global = app.global::<Tray>();
    tray_global.set_available(true);
    tray_global.set_loading(false);
    tray_global.set_notifications(TrayNotificationSettings {
        tv_connection: true,
        tv_pairing: true,
        tv_wake: true,
        daemon_offline: true,
        tv_automation: true,
    });
    app.global::<Profiles>().set_session_available(true);
    app.global::<Profiles>().set_user_loading(false);

    let state = made_up();
    push_snapshot(
        &app,
        convert_snapshot(SnapshotInputs {
            tvs: state.tvs.clone(),
            system_profile_bodies: state.system_profile_bodies.clone(),
            user_profile_bodies: state.user_profile_bodies.clone(),
            user_profile_by_uuid: state.user_profile_by_uuid.clone(),
        }),
    );
    app.show().context("the window couldn't be shown")?;
    for shot in SHOTS {
        capture(&app, &window, &clock, &state, shot, out)?;
    }
    Ok(())
}
