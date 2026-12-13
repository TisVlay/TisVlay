//! One column (docs/gui/remote-navigation.md): where a pane's list and
//! its detail don't fit side by side, the pane shows one of the two, in
//! couch mode and on a desktop alike. Where the switch falls, that
//! nothing is drawn outside the window on either side of it, and the
//! keys, a pointer and a resize between the two, in couch mode's least
//! window and in a desktop window tiled narrower than its own least; the
//! wizard, a dialog and a click-through met from one column; and the
//! panes with no list, every step of the wizard, the dialogs and a toast
//! at the same narrow windows.

use std::cell::Cell;
use std::rc::Rc;

use i_slint_backend_testing::{ElementHandle, ElementQuery};
use slint::platform::{Key, PointerEventButton};
use slint::{ComponentHandle, Model as _, ModelRc, SharedString, VecModel};
use tisvlay_gui::keys::bind_key_router;
use tisvlay_gui::nav::wire_history;
use tisvlay_gui::{
    AboutComponentRow, AppWindow, Couch, Daemon, EditPane, Help, Icons, Nav, PairingFieldRow,
    PairingWizard, Pane, ProfileFieldEntry, ProfileKind, ProfileRow, ProfileTvRef, Profiles,
    ServiceHealth, Toast, Tray, TrayNotificationSettings, TvViewModel, VendorInfoRow, VendorOption,
    WizardDiscoveredTv,
};

use crate::support::{edges, find_by_accessible_id, overruns, press, press_alt, settle};

const OFFICE: &str = "00000000-0000-4000-8000-000000000001";
const OFFICE_CEC: &str = "00000000-0000-4000-8000-000000000003";
const SYSTEM_DEFAULT: &str = "00000000-0000-0000-0000-000000000000";
const WORK: &str = "5ca1ab1e-0000-4000-8000-000000000001";
const USER_DEFAULT: &str = "00000000-0000-0000-0000-000000000001";
const QUIET: &str = "5ca1ab1e-0000-4000-8000-000000000002";

/// The least window couch mode allows.
const LEAST: f32 = 480.0;
/// The least window a desktop declares.
const DESK: f32 = 720.0;
/// A desktop window narrower than it declares it can be, as KDE Plasma
/// tiles one: the width it was seen at.
const TILED: f32 = 587.0;
/// Tall enough that no detail scrolls: what a scroll view clips isn't
/// in the tree the walk reads.
const TALL: f32 = 1600.0;

/// The narrowest window of a mode: couch mode's least, or a desktop
/// window tiled narrower than its own.
fn narrowest(couch: bool) -> f32 {
    if couch { LEAST } else { TILED }
}

/// Each mode at its narrowest window, couch mode first.
const NARROW: [(bool, f32); 2] = [(true, LEAST), (false, TILED)];

fn row(uuid: &str) -> String {
    format!("tvs-row-{uuid}")
}

/// A control of a TV's detail, by what its id ends in.
fn detail(uuid: &str, control: &str) -> String {
    format!("tv-detail-{uuid}-{control}")
}

fn profile_row(uuid: &str) -> String {
    format!("profiles-row-{uuid}")
}

fn strings(items: &[&str]) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        items
            .iter()
            .map(|item| SharedString::from(*item))
            .collect::<Vec<_>>(),
    ))
}

fn info(rows: &[(&str, &str)]) -> ModelRc<VendorInfoRow> {
    ModelRc::new(VecModel::from(
        rows.iter()
            .map(|(label, value)| VendorInfoRow {
                label: (*label).into(),
                value: (*value).into(),
            })
            .collect::<Vec<_>>(),
    ))
}

/// A paired TV, connected and automated, with every row its detail can
/// show: an LG set with all its controls, or the same set over HDMI-CEC
/// with the few CEC carries.
fn tv(uuid: &str, name: &str, cec: bool) -> TvViewModel {
    TvViewModel {
        uuid: uuid.into(),
        name: name.into(),
        vendor: if cec { "cec" } else { "lg" }.into(),
        brand: "lg".into(),
        primary_descriptor: if cec { "/dev/cec0" } else { "192.168.4.170" }.into(),
        connected: true,
        power_state: "active".into(),
        is_on: true,
        supports_wake: true,
        has_screen: !cec,
        has_volume: !cec,
        has_mute: !cec,
        has_input: !cec,
        has_backlight: !cec,
        has_remote_power: true,
        has_remote_keys: true,
        wakes_pc: cec,
        is_screen_on: true,
        volume: 16,
        backlight: 17,
        current_input: "HDMI_1".into(),
        available_input_ids: if cec {
            ModelRc::default()
        } else {
            strings(&["HDMI_1", "HDMI_2", "HDMI_3", "HDMI_4"])
        },
        system_profile: "Work".into(),
        system_profile_uuid: WORK.into(),
        user_profile: "Quiet".into(),
        user_profile_uuid: QUIET.into(),
        primary_input: "HDMI_1".into(),
        managed: true,
        eligible: true,
        automation: "automated".into(),
        automation_why: "The profiles act on this TV.".into(),
        hw_manufacturer: "LG Electronics".into(),
        hw_model: "OLED42C3PUA".into(),
        hw_serial: "301MAXR1A234".into(),
        vendor_config: if cec {
            info(&[("Device", "/dev/cec0")])
        } else {
            info(&[("IP", "192.168.4.170"), ("MAC", "CA:FE:C0:FF:EE:00")])
        },
        vendor_info: info(&[("WebSocket", "wss")]),
        ..TvViewModel::default()
    }
}

fn profile(uuid: &str, name: &str, used_by: Option<(&str, &str)>) -> ProfileRow {
    let is_default = name == "default";
    ProfileRow {
        uuid: uuid.into(),
        name: name.into(),
        display_name: if is_default { "default ✓" } else { name }.into(),
        is_default,
        referenced_by: ModelRc::new(VecModel::from(
            used_by
                .map(|(uuid, name)| ProfileTvRef {
                    uuid: uuid.into(),
                    name: name.into(),
                    eligible: true,
                    automation: "automated".into(),
                })
                .into_iter()
                .collect::<Vec<_>>(),
        )),
        active: true,
        ..ProfileRow::default()
    }
}

/// A row of the profile editor, locally set so its reset glyph shows: an
/// action row has the two toggles, a number its unit.
fn field(name: &str, label: &str, kind: &str) -> ProfileFieldEntry {
    ProfileFieldEntry {
        field_name: name.into(),
        label: label.into(),
        kind: kind.into(),
        options: strings(&["none", "power_on", "screen_off"]),
        current_value: "screen_off".into(),
        max_value: 86_400,
        step: 60,
        unit: if kind == "number" { "seconds" } else { "" }.into(),
        is_locally_set: true,
        has_toggles: kind == "enum" && name.starts_with("on_"),
        restore_enabled: true,
        stream_gate_enabled: true,
        ..ProfileFieldEntry::default()
    }
}

fn fields(rows: &[(&str, &str, &str)]) -> ModelRc<ProfileFieldEntry> {
    ModelRc::new(VecModel::from(
        rows.iter()
            .map(|(name, label, kind)| field(name, label, kind))
            .collect::<Vec<_>>(),
    ))
}

/// Show a profile as the master list and Rust do: the row and the
/// header, the editor's rows being the same for every profile here.
fn select_profile(app: &AppWindow, kind: ProfileKind, uuid: &str) {
    let profiles = app.global::<Profiles>();
    let rows = if kind == ProfileKind::System {
        profiles.get_system()
    } else {
        profiles.get_user()
    };
    let row = rows
        .iter()
        .find(|row| row.uuid == uuid)
        .expect("the profile is listed");
    profiles.set_selected_kind(kind);
    profiles.set_selected_uuid(uuid.into());
    profiles.set_selected_row(row);
}

/// The window in couch mode or not, at a width, on the TVs pane with
/// nothing selected: two TVs, a profile of each kind beside the default
/// ones, the history, the keys, and the Rust side of the pairing wizard,
/// a TV's removal and a TV's profile pencil.
fn app(couch: bool, width: f32) -> AppWindow {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("the window builds on the testing backend");
    app.set_daemon_available(true);
    app.set_daemon_loading(false);
    app.set_daemon_health(ServiceHealth::Ok);
    app.set_tvs(ModelRc::new(VecModel::from(vec![
        tv(OFFICE, "Office", false),
        tv(OFFICE_CEC, "Office (CEC)", true),
    ])));
    app.set_system_profiles(strings(&["default", "Work"]));
    app.set_system_profile_ids(strings(&[SYSTEM_DEFAULT, WORK]));
    app.set_user_profiles(strings(&["default", "Quiet"]));
    app.set_user_profile_ids(strings(&[USER_DEFAULT, QUIET]));

    let profiles = app.global::<Profiles>();
    profiles.set_system(ModelRc::new(VecModel::from(vec![
        profile(SYSTEM_DEFAULT, "default", None),
        profile(WORK, "Work", Some((OFFICE, "Office"))),
    ])));
    profiles.set_user(ModelRc::new(VecModel::from(vec![
        profile(USER_DEFAULT, "default", None),
        profile(QUIET, "Quiet", Some((OFFICE, "Office"))),
    ])));
    profiles.set_session_available(true);
    profiles.set_system_loading(false);
    profiles.set_user_loading(false);
    profiles.set_editor_can_reset_all(true);
    profiles.set_editor_fields(fields(&[
        ("on_startup", "On startup", "enum"),
        ("on_shutdown", "On shutdown", "enum"),
        ("on_idle_timeout", "On idle timeout", "enum"),
        ("idle_timeout_seconds", "Idle timeout (unlocked)", "number"),
        ("automate_when", "Automate when", "enum"),
    ]));
    profiles.set_editor_from_tv_fields(fields(&[
        ("on_tv_power_off", "On TV power off", "enum"),
        ("remote_keys", "Remote keys reach the desktop", "bool"),
    ]));
    profiles.set_editor_stream_fields(fields(&[(
        "screencast_arms",
        "Screen capture arms",
        "bool",
    )]));

    let weak = app.as_weak();
    app.global::<Daemon>().on_request_pair(move || {
        if let Some(app) = weak.upgrade() {
            app.global::<PairingWizard>().set_active(true);
        }
    });
    let weak = app.as_weak();
    app.global::<PairingWizard>().on_cancel(move || {
        if let Some(app) = weak.upgrade() {
            app.global::<PairingWizard>().set_active(false);
        }
    });
    let weak = app.as_weak();
    app.global::<Daemon>().on_remove_tv(move |uuid| {
        if let Some(app) = weak.upgrade() {
            let left: Vec<TvViewModel> =
                app.get_tvs().iter().filter(|tv| tv.uuid != uuid).collect();
            app.set_tvs(ModelRc::new(VecModel::from(left)));
            app.set_selected_tv_index(0);
        }
    });

    bind_key_router(&app);
    let nav = wire_history(&app, |app, kind, uuid| {
        select_profile(app, kind, &uuid);
    });
    let (go_profile, weak) = (nav.go_profile.clone(), app.as_weak());
    profiles.on_open_profile_by_uuid(move |kind, uuid| {
        if let Some(app) = weak.upgrade() {
            go_profile(&app, kind, uuid);
        }
    });

    app.set_active_pane(Pane::Tvs);
    app.global::<Couch>().set_active(couch);
    resize(&app, width);
    app.show().expect("the testing backend shows a window");
    settle();
    app
}

fn resize(app: &AppWindow, width: f32) {
    app.window().set_size(slint::LogicalSize::new(width, TALL));
    settle();
}

fn shown(app: &AppWindow, id: &str) -> bool {
    find_by_accessible_id(app, id).is_some()
}

fn click(app: &AppWindow, id: &str) {
    find_by_accessible_id(app, id)
        .expect("the control clicked is showing")
        .mock_single_click(PointerEventButton::Left);
    settle();
}

/// Down along the detail's rows until `id` has focus, or at most `rows`
/// presses.
fn down_to(app: &AppWindow, id: &str, rows: usize) {
    let nav = app.global::<Nav>();
    for _ in 0..rows {
        if nav.get_focus_id() == id {
            break;
        }
        press(app, Key::DownArrow);
    }
    assert_eq!(nav.get_focus_id(), id);
}

/// The least window width at which the pane shows its list and its
/// detail side by side, with focus in the list: a probe of the pane's
/// own measure, which the window's tree doesn't carry.
fn threshold(app: &AppWindow, detail_probe: &str) -> f32 {
    let (mut one, mut two) = (LEAST, 1200.0_f32);
    resize(app, two);
    assert!(
        shown(app, detail_probe),
        "a wide window shows the detail beside the list"
    );
    while two - one > 1.0 {
        let middle = ((one + two) / 2.0).floor();
        resize(app, middle);
        if shown(app, detail_probe) {
            two = middle;
        } else {
            one = middle;
        }
    }
    two
}

/// In couch mode and on a desktop, at the mode's narrowest window, at
/// the widest window that shows one column and at the narrowest that
/// shows two, nothing of the TVs pane and the Profiles pane is drawn
/// outside the window, the list and the detail alike: an LG TV's and a
/// CEC TV's, a system profile's and a user profile's. The switch is the
/// window's width alone, at the same width in both modes, and a
/// desktop's declared least has room for both columns.
#[test]
fn nothing_is_drawn_outside_a_narrow_window_on_either_side_of_the_switch() {
    let app = app(true, LEAST);
    let nav = app.global::<Nav>();
    let mut wrong = Vec::new();
    let mut check = |app: &AppWindow, what: &str, width: f32| {
        for spans in overruns(app, width) {
            wrong.push(format!("{what} at {width}: {spans}"));
        }
    };

    let mut switches = Vec::new();
    for couch in [true, false] {
        app.global::<Couch>().set_active(couch);
        let narrowest = narrowest(couch);

        // The TVs, from their list. The list is focused, so the switch is
        // found with the list shown in one column.
        app.set_active_pane(Pane::Tvs);
        app.set_selected_tv_index(0);
        settle();
        app.invoke_focus_active_sidebar_item();
        press(&app, Key::RightArrow);
        let tvs_at = threshold(&app, &detail(OFFICE, "power"));
        for (index, (uuid, name)) in [(OFFICE, "Office"), (OFFICE_CEC, "Office (CEC)")]
            .into_iter()
            .enumerate()
        {
            for width in [narrowest, tvs_at - 1.0, tvs_at] {
                resize(&app, width);
                nav.invoke_request_column(1);
                app.set_selected_tv_index(i32::try_from(index).expect("a short list"));
                settle();
                check(&app, &format!("couch {couch}, {name}'s list"), width);
                nav.invoke_request_column(2);
                settle();
                assert!(shown(&app, &detail(uuid, "power")), "{name} at {width}");
                check(&app, &format!("couch {couch}, {name}'s detail"), width);
            }
        }

        // The profiles.
        app.set_active_pane(Pane::Profiles);
        settle();
        app.invoke_focus_active_sidebar_item();
        press(&app, Key::RightArrow);
        let profiles_at = threshold(&app, "profiles-duplicate-button");
        for (kind, uuid, name) in [
            (ProfileKind::System, WORK, "Work"),
            (ProfileKind::User, QUIET, "Quiet"),
        ] {
            for width in [narrowest, profiles_at - 1.0, profiles_at] {
                resize(&app, width);
                nav.invoke_request_column(1);
                select_profile(&app, kind, uuid);
                settle();
                check(&app, &format!("couch {couch}, {name}'s list"), width);
                nav.invoke_request_column(2);
                settle();
                assert!(shown(&app, "profiles-fields-help"), "{name} at {width}");
                check(&app, &format!("couch {couch}, {name}'s detail"), width);
            }
        }
        switches.push((tvs_at, profiles_at));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");

    let [(tvs_at, profiles_at), desktop] = switches[..] else {
        unreachable!("a switch measured in each mode")
    };
    assert_eq!(
        desktop,
        (tvs_at, profiles_at),
        "couch mode's, then a desktop's"
    );
    assert!(
        tvs_at > TILED && tvs_at <= DESK && profiles_at > TILED && profiles_at <= DESK,
        "the TVs switch at {tvs_at}, the profiles at {profiles_at}"
    );
}

/// A desktop window at the least width it declares, or wider, shows
/// each pane's list and detail side by side, for every TV and profile;
/// one tiled narrower than that (Plasma tiles one so, whatever it
/// declares) shows each pane in one column, as couch mode's narrow
/// window does, with nothing past its edge: the list alone, and a row's
/// detail alone once it is opened.
#[test]
fn a_desktop_window_shows_one_column_only_where_tiled_narrower_than_its_least() {
    let app = app(false, DESK);
    let nav = app.global::<Nav>();
    for width in [DESK, 1000.0] {
        resize(&app, width);
        app.set_active_pane(Pane::Tvs);
        settle();
        for (index, (uuid, name)) in [(OFFICE, "Office"), (OFFICE_CEC, "Office (CEC)")]
            .into_iter()
            .enumerate()
        {
            app.set_selected_tv_index(i32::try_from(index).expect("a short list"));
            settle();
            assert!(
                shown(&app, &row(uuid)) && shown(&app, &detail(uuid, "power")),
                "{name} at {width}"
            );
        }
        app.set_active_pane(Pane::Profiles);
        settle();
        for (kind, uuid, name) in [
            (ProfileKind::System, SYSTEM_DEFAULT, "the system default"),
            (ProfileKind::System, WORK, "Work"),
            (ProfileKind::User, USER_DEFAULT, "the user default"),
            (ProfileKind::User, QUIET, "Quiet"),
        ] {
            select_profile(&app, kind, uuid);
            settle();
            assert!(
                shown(&app, &profile_row(uuid)) && shown(&app, "profiles-duplicate-button"),
                "{name} at {width}"
            );
        }
    }

    resize(&app, TILED);
    app.set_active_pane(Pane::Tvs);
    app.set_selected_tv_index(-1);
    settle();
    app.invoke_focus_active_sidebar_item();
    press(&app, Key::RightArrow);
    assert_eq!(nav.get_focus_id(), row(OFFICE));
    assert!(!shown(&app, &detail(OFFICE, "power")));
    assert_eq!(overruns(&app, TILED), Vec::<String>::new());
    press(&app, Key::Return);
    assert_eq!(nav.get_focus_id(), detail(OFFICE, "power"));
    assert!(!shown(&app, &row(OFFICE)) && shown(&app, &detail(OFFICE, "back")));
    assert_eq!(overruns(&app, TILED), Vec::<String>::new());

    app.invoke_navigate(Pane::Profiles);
    settle();
    app.invoke_focus_active_sidebar_item();
    press(&app, Key::RightArrow);
    assert_eq!(nav.get_focus_id(), profile_row(QUIET));
    assert!(!shown(&app, "profiles-duplicate-button"));
    assert_eq!(overruns(&app, TILED), Vec::<String>::new());
    press(&app, Key::Return);
    assert_eq!(nav.get_focus_id(), "profiles-duplicate-button");
    assert!(!shown(&app, &profile_row(QUIET)) && shown(&app, "profiles-back"));
    assert_eq!(overruns(&app, TILED), Vec::<String>::new());
}

/// In one column a TV chosen from the list shows its detail in the
/// list's place, by Return or Right; Escape, Left at the row's start and
/// the way back in the header bring the list back with the same row
/// focused, and Escape closes a help bubble before it leaves.
fn a_tv_s_detail_takes_the_list_s_place_by_keys(couch: bool) {
    let app = app(couch, narrowest(couch));
    let nav = app.global::<Nav>();
    app.invoke_focus_active_sidebar_item();
    press(&app, Key::RightArrow);
    assert_eq!(nav.get_column(), 1);
    assert_eq!(nav.get_focus_id(), row(OFFICE));
    // The list alone: no detail beside it.
    assert!(!shown(&app, &detail(OFFICE, "power")));
    press(&app, Key::DownArrow);
    assert_eq!(nav.get_focus_id(), row(OFFICE_CEC));
    assert!(!shown(&app, &detail(OFFICE_CEC, "power")));

    let power = detail(OFFICE_CEC, "power");
    let back = detail(OFFICE_CEC, "back");
    for open in [Key::Return, Key::RightArrow] {
        press(&app, open);
        assert_eq!(nav.get_column(), 2, "{open:?}");
        assert_eq!(nav.get_focus_id(), power);
        assert!(
            !shown(&app, &row(OFFICE_CEC)),
            "{open:?}: the list is hidden"
        );
        assert!(shown(&app, &back));
        // Left at the start of the row, and Escape: the list, on the
        // same row.
        let leave = if open == Key::Return {
            Key::Escape
        } else {
            Key::LeftArrow
        };
        press(&app, leave);
        assert_eq!(nav.get_column(), 1, "{leave:?}");
        assert_eq!(nav.get_focus_id(), row(OFFICE_CEC));
        assert_eq!(app.get_selected_tv_index(), 1);
        assert!(!shown(&app, &power));
    }

    // The way back in the header: the first stop of its row, above the
    // STATUS card's, where the tile is in two columns.
    press(&app, Key::Return);
    press(&app, Key::UpArrow);
    assert_eq!(nav.get_focus_id(), back);
    press(&app, Key::Return);
    assert_eq!(nav.get_focus_id(), row(OFFICE_CEC));
    assert!(shown(&app, &row(OFFICE_CEC)) && !shown(&app, &back));

    // A help bubble pinned in the detail goes first, then the detail.
    press(&app, Key::Return);
    down_to(&app, &detail(OFFICE_CEC, "help-automation"), 4);
    press(&app, Key::Return);
    assert!(app.global::<Help>().get_shown());
    press(&app, Key::Escape);
    assert!(!app.global::<Help>().get_shown());
    assert_eq!(nav.get_column(), 2);
    press(&app, Key::Escape);
    assert_eq!(nav.get_focus_id(), row(OFFICE_CEC));
    // And on to the sidebar.
    press(&app, Key::Escape);
    assert_eq!(nav.get_column(), 0);
    assert!(shown(&app, &row(OFFICE_CEC)));
}

#[test]
fn a_tv_s_detail_takes_the_list_s_place_by_keys_in_couch_mode() {
    a_tv_s_detail_takes_the_list_s_place_by_keys(true);
}

#[test]
fn a_tv_s_detail_takes_the_list_s_place_by_keys_on_a_tiled_desktop() {
    a_tv_s_detail_takes_the_list_s_place_by_keys(false);
}

/// A pointer has neither Escape nor Left: a click on a row opens its
/// detail, and the button in the tile's place brings the list back.
fn a_click_opens_a_detail_and_its_back_button_closes_it(couch: bool) {
    let app = app(couch, narrowest(couch));
    let nav = app.global::<Nav>();
    let power = detail(OFFICE, "power");
    click(&app, &row(OFFICE));
    assert_eq!(nav.get_column(), 2);
    assert!(shown(&app, &power) && !shown(&app, &row(OFFICE)));
    click(&app, &detail(OFFICE, "back"));
    assert_eq!(nav.get_column(), 1);
    assert_eq!(nav.get_focus_id(), row(OFFICE));
    assert!(!shown(&app, &power));

    // Two columns have the tile there, and no way back to take.
    resize(&app, DESK);
    assert!(shown(&app, &power) && !shown(&app, &detail(OFFICE, "back")));
}

#[test]
fn a_click_opens_a_detail_and_its_back_button_closes_it_in_couch_mode() {
    a_click_opens_a_detail_and_its_back_button_closes_it(true);
}

#[test]
fn a_click_opens_a_detail_and_its_back_button_closes_it_on_a_tiled_desktop() {
    a_click_opens_a_detail_and_its_back_button_closes_it(false);
}

/// Resizing across the switch keeps the selection, and the side focus
/// is on is the side shown.
fn crossing_the_switch_keeps_the_selection_and_shows_the_side_focus_is_on(couch: bool) {
    let app = app(couch, narrowest(couch));
    let nav = app.global::<Nav>();
    app.invoke_focus_active_sidebar_item();
    press(&app, Key::RightArrow);
    let at = threshold(&app, &detail(OFFICE, "power"));
    let power = detail(OFFICE_CEC, "power");
    // Focus in the detail, in two columns, then one.
    resize(&app, at);
    press(&app, Key::DownArrow);
    press(&app, Key::RightArrow);
    assert_eq!(nav.get_focus_id(), power);
    resize(&app, at - 1.0);
    assert_eq!(nav.get_focus_id(), power);
    assert!(shown(&app, &power) && !shown(&app, &row(OFFICE_CEC)));
    // Back to the list in one column, then two.
    press(&app, Key::Escape);
    assert_eq!(nav.get_focus_id(), row(OFFICE_CEC));
    resize(&app, at);
    assert_eq!(nav.get_focus_id(), row(OFFICE_CEC));
    assert!(shown(&app, &power) && shown(&app, &row(OFFICE_CEC)));
    // Focus in the list, as the window narrows again: the list.
    resize(&app, at - 1.0);
    assert!(shown(&app, &row(OFFICE_CEC)) && !shown(&app, &power));
    assert_eq!(app.get_selected_tv_index(), 1);
    // The keys go on from where focus was.
    press(&app, Key::Return);
    assert_eq!(nav.get_focus_id(), power);
    // On the sidebar the pane shows its list.
    resize(&app, at);
    app.invoke_focus_active_sidebar_item();
    resize(&app, at - 1.0);
    assert!(shown(&app, &row(OFFICE_CEC)) && !shown(&app, &power));
}

#[test]
fn crossing_the_switch_keeps_the_selection_and_shows_the_side_focus_is_on_in_couch_mode() {
    crossing_the_switch_keeps_the_selection_and_shows_the_side_focus_is_on(true);
}

#[test]
fn crossing_the_switch_keeps_the_selection_and_shows_the_side_focus_is_on_on_a_tiled_desktop() {
    crossing_the_switch_keeps_the_selection_and_shows_the_side_focus_is_on(false);
}

/// The Profiles pane is the TVs pane's shape: a profile opened from the
/// list takes its place, and comes back on Escape; a TV's profile opened
/// from its detail lands in that profile's detail, and history back
/// lands on the pencil that opened it, in the TV's.
fn a_profile_s_detail_takes_the_list_s_place_and_a_click_through_lands_in_one(couch: bool) {
    let app = app(couch, narrowest(couch));
    let nav = app.global::<Nav>();
    app.invoke_navigate(Pane::Profiles);
    settle();
    app.invoke_focus_active_sidebar_item();
    press(&app, Key::RightArrow);
    assert_eq!(nav.get_focus_id(), profile_row(SYSTEM_DEFAULT));
    press(&app, Key::DownArrow);
    assert_eq!(nav.get_focus_id(), profile_row(WORK));
    assert!(!shown(&app, "profiles-duplicate-button"));
    press(&app, Key::Return);
    assert_eq!(nav.get_focus_id(), "profiles-duplicate-button");
    assert!(shown(&app, "profiles-fields-help") && !shown(&app, "profiles-add-system"));
    // Up the header's rows, the TVs that use it, then its title's.
    press(&app, Key::UpArrow);
    assert_eq!(nav.get_focus_id(), format!("profiles-usedby-{OFFICE}"));
    press(&app, Key::UpArrow);
    assert_eq!(nav.get_focus_id(), "profiles-back");
    // The title's row goes on from the way back.
    press(&app, Key::RightArrow);
    assert_eq!(nav.get_focus_id(), "profile-rename-button");
    press(&app, Key::LeftArrow);
    assert_eq!(nav.get_focus_id(), "profiles-back");
    press(&app, Key::Escape);
    assert_eq!(nav.get_focus_id(), profile_row(WORK));
    assert!(shown(&app, "profiles-add-system") && !shown(&app, "profiles-duplicate-button"));

    // From a TV's detail to its profile's, and back.
    nav.invoke_request_column(0);
    settle();
    press(&app, Key::UpArrow);
    assert_eq!(app.get_active_pane(), Pane::Tvs);
    press(&app, Key::RightArrow);
    press(&app, Key::Return);
    let pencil = detail(OFFICE, "system-profile-edit");
    down_to(&app, &detail(OFFICE, "system-profile"), 8);
    press(&app, Key::RightArrow);
    assert_eq!(nav.get_focus_id(), pencil);
    press(&app, Key::Return);
    for _ in 0..4 {
        settle();
    }
    assert_eq!(app.get_active_pane(), Pane::Profiles);
    assert_eq!(nav.get_column(), 2);
    assert!(shown(&app, "profiles-fields-help") && !shown(&app, &profile_row(WORK)));
    // Back from the profiles' list rather than the detail: the landing
    // names the TV's detail, which shows with the pencil, whichever side
    // was shown when the page was left.
    press(&app, Key::Escape);
    assert_eq!(nav.get_focus_id(), profile_row(WORK));
    press_alt(&app, Key::LeftArrow);
    for _ in 0..4 {
        settle();
    }
    assert_eq!(app.get_active_pane(), Pane::Tvs);
    assert_eq!(nav.get_focus_id(), pencil);
    assert!(shown(&app, &pencil) && !shown(&app, &row(OFFICE)));
}

#[test]
fn a_profile_s_detail_takes_the_list_s_place_and_a_click_through_lands_in_one_in_couch_mode() {
    a_profile_s_detail_takes_the_list_s_place_and_a_click_through_lands_in_one(true);
}

#[test]
fn a_profile_s_detail_takes_the_list_s_place_and_a_click_through_lands_in_one_on_a_tiled_desktop() {
    a_profile_s_detail_takes_the_list_s_place_and_a_click_through_lands_in_one(false);
}

/// The pairing wizard opened from the list in one column takes the whole
/// pane as it does in two, and closing it brings back the list alone,
/// with a row focused; a dialog opened from the detail in one column
/// closes back onto its opener there, and after a TV's removal focus
/// lands in the column it names, the side shown with it.
fn the_wizard_and_a_dialog_close_back_onto_one_column(couch: bool) {
    let width = narrowest(couch);
    let app = app(couch, width);
    let nav = app.global::<Nav>();
    let wizard = app.global::<PairingWizard>();
    app.invoke_focus_active_sidebar_item();
    press(&app, Key::RightArrow);
    press(&app, Key::UpArrow);
    assert_eq!(nav.get_focus_id(), "tvs-pair-button");
    press(&app, Key::Return);
    settle();
    assert!(wizard.get_active());
    assert!(!shown(&app, "tvs-pair-button") && shown(&app, "wizard-next-button"));
    press(&app, Key::Escape);
    settle();
    assert!(!wizard.get_active());
    assert_eq!(nav.get_focus_id(), row(OFFICE));
    assert!(shown(&app, &row(OFFICE)) && !shown(&app, &detail(OFFICE, "power")));
    assert_eq!(overruns(&app, width), Vec::<String>::new());

    // Remove TV, asked from the detail: Cancel lands on the button again,
    // in the detail still shown in the list's place.
    let remove = detail(OFFICE, "remove-button");
    press(&app, Key::Return);
    down_to(&app, &remove, 30);
    press(&app, Key::Return);
    assert!(shown(&app, "dialog-cancel"));
    press(&app, Key::Escape);
    settle();
    assert_eq!(nav.get_focus_id(), remove);
    assert_eq!(nav.get_column(), 2);
    assert!(!shown(&app, &row(OFFICE)));
    // Confirmed, the TV goes, and focus lands as it does in two columns,
    // in the opener's column: the next TV's detail, shown alone.
    press(&app, Key::Return);
    press(&app, Key::Tab);
    assert!(shown(&app, "dialog-confirm"));
    press(&app, Key::Return);
    settle();
    assert_eq!(nav.get_focus_id(), detail(OFFICE_CEC, "power"));
    assert!(!shown(&app, &row(OFFICE_CEC)) && shown(&app, &detail(OFFICE_CEC, "back")));
}

#[test]
fn the_wizard_and_a_dialog_close_back_onto_one_column_in_couch_mode() {
    the_wizard_and_a_dialog_close_back_onto_one_column(true);
}

#[test]
fn the_wizard_and_a_dialog_close_back_onto_one_column_on_a_tiled_desktop() {
    the_wizard_and_a_dialog_close_back_onto_one_column(false);
}

/// Where the detail alone is short of room, a profile's rows give their
/// labels' room up, the labels wrapping, and keep the controls of every
/// kind at one x, as they are in two columns.
#[test]
fn a_profile_s_rows_narrow_their_labels_and_keep_their_controls_in_line() {
    let app = app(true, LEAST);
    app.invoke_navigate(Pane::Profiles);
    settle();
    select_profile(&app, ProfileKind::User, QUIET);
    for width in [LEAST, DESK] {
        resize(&app, width);
        app.global::<Nav>().invoke_request_column(2);
        settle();
        assert_eq!(overruns(&app, width), Vec::<String>::new(), "at {width}");
        let lefts: Vec<f32> = [
            "on_startup",
            "idle_timeout_seconds",
            "remote_keys",
            "screencast_arms",
        ]
        .iter()
        .map(|name| {
            let id = format!("profiles-field-{name}");
            let control = find_by_accessible_id(&app, &id)
                .unwrap_or_else(|| unreachable!("no `{id}` is showing at {width}"));
            edges(&control).0
        })
        .collect();
        assert!(
            lefts.iter().all(|left| (left - lefts[0]).abs() < 0.5),
            "at {width} the controls start at {lefts:?}"
        );
    }
}

/// The way back's arrow is the desktop theme's, as the window's other
/// glyphs are: drawn where the theme has one, and nothing where it has
/// none, the button's tip and label still saying what it does.
#[test]
fn the_way_back_is_drawn_with_the_theme_s_arrow() {
    let app = app(true, LEAST);
    tisvlay_gui::load_icons(&app);
    let themed = tisvlay_icons::resolve(
        &["go-previous", "draw-arrow-back"],
        tisvlay_icons::Variant::Symbolic,
    )
    .is_some();
    let drawn = app.global::<Icons>().get_back().size();
    assert_eq!(drawn.width > 0 && drawn.height > 0, themed, "{drawn:?}");
}

/// The panes with no list fit a narrow window as they fit a wide one:
/// couch mode's least, a desktop window tiled narrower than its own
/// least, and the least a desktop declares. About's header column and
/// notices link go below what they stand beside, a component's address
/// gives up its room first, and nothing of About or Settings is drawn
/// past the window's edge, nor a label past its button.
#[test]
fn the_panes_with_no_list_fit_a_narrow_window() {
    let app = app(true, LEAST);
    let component = |name: &str, friendly: &str, address: &str, config: &str| AboutComponentRow {
        name: name.into(),
        friendly_name: friendly.into(),
        bus_address: address.into(),
        description: format!("The {friendly}, running.").into(),
        version: "0.8.0".into(),
        health: ServiceHealth::Ok,
        online: true,
        chip: "v0.8.0".into(),
        tip: SharedString::default(),
        config_path: config.into(),
    };
    app.set_gui_version("0.8.0".into());
    app.set_about_components(ModelRc::new(VecModel::from(vec![
        component(
            "tisvlay-daemon",
            "Daemon",
            "(tisvlay/main/alive/daemon)",
            "/etc/tisvlay/daemon.toml",
        ),
        component(
            "tisvlay-session",
            "Session",
            "(tisvlay/main/user/alive/session)",
            "/home/someone/.config/tisvlay/session.toml",
        ),
        component(
            "tisvlay-tray",
            "Tray",
            "(tisvlay/main/user/alive/tray)",
            "/home/someone/.config/tisvlay/tray.toml",
        ),
        component(
            "tisvlay-gui",
            "GUI",
            "(io.github.tisvlay.TisVlay)",
            "/home/someone/.config/tisvlay/gui.toml",
        ),
        component("tisvlay", "CLI", "", ""),
    ])));
    let tray = app.global::<Tray>();
    tray.set_available(true);
    tray.set_loading(false);
    tray.set_notifications(TrayNotificationSettings {
        tv_connection: true,
        tv_pairing: true,
        tv_wake: true,
        daemon_offline: true,
        tv_automation: true,
    });
    for pane in [Pane::About, Pane::Settings] {
        app.set_active_pane(pane);
        for (couch, width) in [(true, LEAST), (false, TILED), (false, DESK)] {
            app.global::<Couch>().set_active(couch);
            resize(&app, width);
            assert_eq!(
                overruns(&app, width),
                Vec::<String>::new(),
                "{pane:?}, couch {couch} at {width}"
            );
        }
    }
}

/// Where About's header column goes below the brand, the version chip is
/// drawn on a line of its own under it, and is a row of its own between
/// the brand and Diagnostics. Beside the brand, it shares the brand's
/// row (`navigation::the_about_header_is_two_rows`).
#[test]
fn about_s_version_chip_drawn_under_the_brand_is_a_row_of_its_own() {
    let app = app(true, LEAST);
    let nav = app.global::<Nav>();
    app.set_gui_version("0.8.0".into());
    app.set_active_pane(Pane::About);
    for (couch, width) in NARROW {
        app.global::<Couch>().set_active(couch);
        resize(&app, width);
        app.invoke_focus_active_sidebar_item();
        press(&app, Key::RightArrow);
        assert_eq!(nav.get_focus_id(), "about-brand-link");
        let brand = find_by_accessible_id(&app, "about-brand-link").expect("the brand shows");
        let chip = find_by_accessible_id(&app, "about-version-chip").expect("the chip shows");
        assert!(
            chip.absolute_position().y >= brand.absolute_position().y + brand.size().height,
            "couch {couch} at {width}: the chip is drawn under the brand"
        );
        for (key, id) in [
            (Key::DownArrow, "about-version-chip"),
            (Key::DownArrow, "about-diagnostics-button"),
            (Key::UpArrow, "about-version-chip"),
            (Key::UpArrow, "about-brand-link"),
        ] {
            press(&app, key);
            assert_eq!(nav.get_focus_id(), id, "couch {couch} at {width}");
        }
    }
}

fn found(id: &str, name: &str, address: &str, source: &str, warning: bool) -> WizardDiscoveredTv {
    WizardDiscoveredTv {
        id: id.into(),
        name: name.into(),
        vendor: if source == "CEC" { "cec" } else { "lg" }.into(),
        brand: "lg".into(),
        address: address.into(),
        hw_model: "OLED42C3PUA".into(),
        source_label: source.into(),
        access_warning: warning,
    }
}

fn vendor(id: &str, name: &str, label: &str, placeholder: &str) -> VendorOption {
    let is_ip = label == "IP";
    VendorOption {
        id: id.into(),
        name: name.into(),
        supports_ipv4: is_ip,
        supports_ipv6: is_ip,
        primary_label: label.into(),
        primary_placeholder: placeholder.into(),
        primary_is_ip: is_ip,
    }
}

fn pairing_field(name: &str, label: &str, helper: &str, value: &str) -> PairingFieldRow {
    PairingFieldRow {
        name: name.into(),
        label: label.into(),
        helper: helper.into(),
        field_type: name.into(),
        required: name == "ip",
        value: value.into(),
        state: "valid".into(),
        autofilled: true,
        ..PairingFieldRow::default()
    }
}

/// The wizard as the services fill it on its first step: three TVs
/// found and still listening, one of them out of the daemon's reach and
/// one at a long IPv6 address, three backends to add one by hand, and
/// the form an LG TV fills in, none picked yet.
fn fill_wizard(app: &AppWindow) {
    let wizard = app.global::<PairingWizard>();
    wizard.set_discovered(ModelRc::new(VecModel::from(vec![
        found("cec-0", "OLED42C3PU", "/dev/cec0", "CEC", true),
        found(
            "lg-1",
            "[LG] webOS TV OLED55G3PUA",
            "192.168.1.115",
            "SSDP",
            false,
        ),
        found(
            "lg-2",
            "[LG] webOS TV OLED42C3PUA",
            "fd00:1234:5678:9abc:def0:1234:5678:9abc",
            "SSDP",
            false,
        ),
    ])));
    wizard.set_supported_vendors(ModelRc::new(VecModel::from(vec![
        vendor("cec", "HDMI CEC", "CEC device", "/dev/cec0"),
        vendor("lg", "LG WebOS", "IP", "192.168.1.50"),
        vendor("mock", "Mock (testing)", "Address", "mock://living_room"),
    ])));
    wizard.set_supported_vendor_names(strings(&["HDMI CEC", "LG WebOS", "Mock (testing)"]));
    wizard.set_manual_vendor_index(1);
    wizard.set_selected_index(-1);
    wizard.set_step(1);
    wizard.set_discovery_streaming(true);
    wizard.set_tv_name("[LG] webOS TV OLED55G3PUA".into());
    wizard.set_selected_vendor("lg".into());
    wizard.set_selected_vendor_name("LG WebOS".into());
    wizard.set_selected_address("192.168.1.115".into());
    wizard.set_selected_hw_model("OLED55G3PUA".into());
    wizard.set_schema_fields(ModelRc::new(VecModel::from(vec![
        pairing_field(
            "ip",
            "IP",
            "LAN address of the TV's WebOS interface.",
            "192.168.1.115",
        ),
        pairing_field(
            "mac",
            "MAC",
            "Wake-on-LAN address, for powering the TV on.",
            "CA:FE:C0:FF:EE:00",
        ),
    ])));
    wizard.set_schema_valid(true);
}

/// What a state of the wizard sets on top of `fill_wizard`'s.
type ShowState = fn(&PairingWizard);

/// Every state of every step of the wizard the services can show: what
/// discovery found, found nothing or failed at, an address typed in and
/// being looked up, the form loaded or not, the handshake's phases, a
/// failure while pairing and while re-pairing, and the result, with the
/// MAC the TV reported differing from the one entered, and saved.
const WIZARD_STATES: [(&str, ShowState); 16] = [
    ("TVs found", |_| {}),
    ("one picked", |w| w.set_selected_index(1)),
    ("nothing found", |w| {
        w.set_discovered(ModelRc::default());
        w.set_discovery_streaming(false);
    }),
    ("discovery failed", |w| {
        w.set_discovered(ModelRc::default());
        w.set_discovery_streaming(false);
        w.set_discovery_error("discovery failed: the daemon's SSDP socket couldn't bind".into());
    }),
    ("an address looked up", |w| {
        w.set_manual_ip("fd00:1234:5678:9abc:def0:1234:5678:9abc".into());
        w.set_manual_lookup_streaming(true);
    }),
    ("the form", |w| w.set_step(2)),
    ("no form", |w| {
        w.set_step(2);
        w.set_schema_fields(ModelRc::default());
        w.set_schema_valid(false);
        w.set_schema_error("the daemon didn't answer the vendor schema request".into());
        w.set_selected_address("fd00:1234:5678:9abc:def0:1234:5678:9abc".into());
    }),
    ("connecting", |w| w.set_step(3)),
    ("the prompt", |w| {
        w.set_step(3);
        w.set_pair_phase("awaiting_tv".into());
    }),
    ("input on the TV", |w| {
        w.set_step(3);
        w.set_pair_phase("awaiting_input".into());
    }),
    ("failed", |w| {
        w.set_step(3);
        w.set_pair_phase("failed".into());
        w.set_pair_message(
            "The TisVlay daemon doesn't have permission to use /dev/cec0. Add its user to the \
             group that owns the device, or install the udev rule granting access."
                .into(),
        );
    }),
    ("failed re-pairing", |w| {
        w.set_re_pair(true);
        w.set_step(3);
        w.set_pair_phase("failed".into());
    }),
    ("paired", |w| {
        w.set_step(3);
        w.set_pair_phase("complete".into());
    }),
    ("done", |w| w.set_step(4)),
    ("a MAC that differs", |w| {
        w.set_step(4);
        w.set_selected_address("fd00:1234:5678:9abc:def0:1234:5678:9abc".into());
        w.set_mac_notice("differs".into());
        w.set_mac_reported("CA:FE:C0:FF:EE:01".into());
        w.set_mac_configured("CA:FE:C0:FF:EE:00".into());
        w.set_mac_error("MAC lookup failed".into());
    }),
    ("the MAC saved", |w| {
        w.set_step(4);
        w.set_mac_notice("saved".into());
        w.set_mac_reported("CA:FE:C0:FF:EE:01".into());
    }),
];

/// Back to the first step as `fill_wizard` left it.
fn reset_wizard(app: &AppWindow) {
    let wizard = app.global::<PairingWizard>();
    wizard.set_discovery_error(SharedString::default());
    wizard.set_schema_error(SharedString::default());
    wizard.set_manual_ip(SharedString::default());
    wizard.set_pair_phase(SharedString::default());
    wizard.set_pair_message(SharedString::default());
    wizard.set_mac_notice(SharedString::default());
    wizard.set_mac_error(SharedString::default());
    wizard.set_manual_lookup_streaming(false);
    wizard.set_re_pair(false);
    fill_wizard(app);
}

/// The texts the wizard's stepper shows, in order.
fn stepper_labels(app: &AppWindow) -> Vec<String> {
    let stepper = ElementQuery::from_root(app)
        .match_descendants()
        .match_type_name("Stepper")
        .find_first()
        .expect("the wizard shows its stepper");
    stepper
        .query_descendants()
        .match_type_name("Text")
        .find_all()
        .iter()
        .filter_map(ElementHandle::accessible_label)
        .map(|label| label.to_string())
        .filter(|label| label.parse::<u8>().is_err())
        .collect()
}

/// Every state of every step of the pairing wizard fits couch mode's
/// least window and a desktop window tiled narrower than its least:
/// nothing past the window's edge, no label past its button.
#[test]
fn every_step_of_the_wizard_fits_a_narrow_window() {
    let app = app(true, LEAST);
    let wizard = app.global::<PairingWizard>();
    wizard.set_active(true);
    let mut wrong = Vec::new();
    for (couch, width) in NARROW {
        app.global::<Couch>().set_active(couch);
        resize(&app, width);
        for (state, show) in WIZARD_STATES {
            reset_wizard(&app);
            show(&wizard);
            settle();
            assert!(shown(&app, "wizard-next-button"), "{state}");
            for spans in overruns(&app, width) {
                wrong.push(format!("{state}, couch {couch} at {width}: {spans}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The stepper names every step where the four names fit beside their
/// numbers, as on a desktop's least window, and where they don't, as in
/// couch mode's least, only the current step's.
#[test]
fn the_stepper_names_the_current_step_where_it_can_t_name_all_four() {
    let app = app(true, LEAST);
    let wizard = app.global::<PairingWizard>();
    fill_wizard(&app);
    wizard.set_active(true);
    let all = ["Discover", "Configure", "Pair", "Done"];
    for (step, name) in (1..).zip(all) {
        wizard.set_step(step);
        resize(&app, DESK);
        assert_eq!(stepper_labels(&app), all, "at {DESK}, on {name}");
        resize(&app, LEAST);
        assert_eq!(stepper_labels(&app), [name], "at {LEAST}");
    }
}

/// Where a dialog's card is drawn, if past the pane's edges: the left
/// one, which the sidebar meets, or the window's right.
fn cards_past_the_pane(app: &AppWindow, width: f32) -> Vec<String> {
    let pane = ElementQuery::from_root(app)
        .match_descendants()
        .match_predicate(|e| {
            e.type_name()
                .is_some_and(|kind| kind == "TvsPane" || kind == "ProfilesPane")
        })
        .find_first()
        .expect("the window shows a pane");
    let from = pane.absolute_position().x;
    ElementQuery::from_root(app)
        .match_descendants()
        .match_predicate(|e| e.id().is_some_and(|id| id.ends_with("Dialog::card")))
        .find_all()
        .iter()
        .map(|card| (card.id().unwrap_or_default(), edges(card)))
        .filter(|(_, (left, right))| *left < from - 0.5 || *right > width + 0.5)
        .map(|(card, (left, right))| {
            format!("{card} spans {left} to {right}, past {from} to {width}")
        })
        .collect()
}

/// The TVs pane's dialogs, Remove TV, Re-pair and Discard changes, and
/// the Profiles pane's name dialog fit couch mode's least window and a
/// desktop window tiled narrower than its least: the card within the
/// pane, its message wrapping, nothing past the window's edge.
#[test]
fn the_dialogs_fit_a_narrow_window() {
    let app = app(true, LEAST);
    let nav = app.global::<Nav>();
    let mut wrong = Vec::new();
    let mut check = |app: &AppWindow, what: &str, width: f32| {
        assert!(shown(app, "dialog-cancel"), "{what} at {width}");
        for spans in overruns(app, width)
            .into_iter()
            .chain(cards_past_the_pane(app, width))
        {
            wrong.push(format!("{what} at {width}: {spans}"));
        }
    };
    for (couch, width) in NARROW {
        app.global::<Couch>().set_active(couch);
        resize(&app, width);
        app.set_active_pane(Pane::Tvs);
        app.set_selected_tv_index(0);
        settle();
        app.invoke_focus_active_sidebar_item();
        press(&app, Key::RightArrow);
        press(&app, Key::Return);
        for (what, button) in [
            ("Re-pair", "re-pair-button"),
            ("Remove TV", "remove-button"),
        ] {
            let opener = detail(OFFICE, button);
            down_to(&app, &opener, 30);
            press(&app, Key::Return);
            check(&app, what, width);
            press(&app, Key::Escape);
            assert!(
                nav.get_focus_id() == opener,
                "{what}'s button has focus again"
            );
        }
        app.global::<EditPane>().set_leaving(true);
        settle();
        check(&app, "Discard changes", width);
        press(&app, Key::Escape);

        app.set_active_pane(Pane::Profiles);
        settle();
        nav.invoke_request_column(1);
        settle();
        click(&app, "profiles-add-system");
        check(&app, "New profile", width);
        press(&app, Key::Escape);
        app.set_active_pane(Pane::Tvs);
        settle();
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A toast wider than the window wraps within it, its margins kept;
/// one that fits keeps to its own line and its own width.
#[test]
fn a_toast_wraps_within_a_narrow_window() {
    let app = app(true, LEAST);
    let toast = app.global::<Toast>();
    let drawn = |app: &AppWindow| {
        let view = ElementQuery::from_root(app)
            .match_descendants()
            .match_type_name("ToastView")
            .find_first()
            .expect("a toast with a message shows");
        let text = view
            .query_descendants()
            .match_type_name("Text")
            .find_first()
            .expect("the toast shows its message");
        (view, text)
    };
    let long = "Create profile failed: the session service didn't answer: no queryable \
                matched the profile's key on its socket";
    for (couch, width) in [(true, LEAST), (false, TILED), (false, DESK)] {
        app.global::<Couch>().set_active(couch);
        resize(&app, width);
        toast.set_message("Copied to clipboard.".into());
        settle();
        let (view, text) = drawn(&app);
        let line = text.size().height;
        assert!(view.size().width < width / 2.0, "a short toast at {width}");

        toast.set_message(long.into());
        settle();
        let (view, text) = drawn(&app);
        let (left, right) = edges(&view);
        assert!(
            left > 0.0 && right < width,
            "the toast at {width} spans {left} to {right}"
        );
        let (from, to) = edges(&text);
        assert!(
            from >= left && to <= right,
            "its text at {width} spans {from} to {to}"
        );
        assert!(text.size().height > line, "the message wraps at {width}");
        let bottom = |e: &ElementHandle| e.absolute_position().y + e.size().height;
        assert!(
            bottom(&text) <= bottom(&view),
            "its last line inside it at {width}"
        );
    }
}

/// Is the control with `id` drawn whole within the window?
fn within(app: &AppWindow, id: &str, width: f32) -> bool {
    find_by_accessible_id(app, id).is_some_and(|control| {
        let (left, right) = edges(&control);
        left >= 0.0 && right <= width
    })
}

/// The pairing wizard by keys in couch mode's least window, opened from
/// the TVs' "+": its discovered rows, the manual entry's three stops,
/// stepped by the lines they are drawn on, the footer, the configure
/// step, a failed handshake's two buttons and the last step's Close, each
/// focused where it is drawn whole, with nothing past the window's edge
/// on the way.
#[test]
fn the_wizard_is_walked_by_keys_in_a_narrow_window() {
    let app = app(true, LEAST);
    let nav = app.global::<Nav>();
    let wizard = app.global::<PairingWizard>();
    fill_wizard(&app);
    wizard.set_manual_ip("192.168.1.60".into());
    let weak = app.as_weak();
    wizard.on_selected_changed(move |i| {
        if let Some(app) = weak.upgrade() {
            app.global::<PairingWizard>().set_selected_index(i);
        }
    });
    // Next steps on; Pair fails the handshake, as a TV that refuses does.
    let weak = app.as_weak();
    wizard.on_step_next(move || {
        if let Some(app) = weak.upgrade() {
            let wizard = app.global::<PairingWizard>();
            wizard.set_step(wizard.get_step() + 1);
            if wizard.get_step() == 3 {
                wizard.set_pair_phase("failed".into());
            }
        }
    });
    let weak = app.as_weak();
    wizard.on_step_back(move || {
        if let Some(app) = weak.upgrade() {
            let wizard = app.global::<PairingWizard>();
            wizard.set_step(wizard.get_step() - 1);
        }
    });
    let retried = Rc::new(Cell::new(0));
    let sink = retried.clone();
    wizard.on_retry_pair(move || sink.set(sink.get() + 1));
    let weak = app.as_weak();
    wizard.on_finish(move || {
        if let Some(app) = weak.upgrade() {
            app.global::<PairingWizard>().set_active(false);
        }
    });
    let lands = |id: &str| {
        assert_eq!(nav.get_focus_id(), id);
        assert!(within(&app, id, LEAST), "{id} is drawn whole");
        assert_eq!(overruns(&app, LEAST), Vec::<String>::new(), "on {id}");
    };

    app.invoke_focus_active_sidebar_item();
    press(&app, Key::RightArrow);
    press(&app, Key::UpArrow);
    assert_eq!(nav.get_focus_id(), "tvs-pair-button");
    press(&app, Key::Return);
    settle();
    assert!(wizard.get_active());

    // The discovered rows, then on down to the manual entry, its vendor
    // drawn above the address and Continue, which are a row below it, and
    // down to the footer.
    for row in ["wizard-row-cec-0", "wizard-row-lg-1", "wizard-row-lg-2"] {
        lands(row);
        press(&app, Key::DownArrow);
    }
    lands("wizard-manual-vendor");
    let top = |id: &str| {
        find_by_accessible_id(&app, id)
            .expect("the manual entry shows")
            .absolute_position()
            .y
    };
    assert!(top("wizard-manual-address") > top("wizard-manual-vendor"));
    press(&app, Key::DownArrow);
    lands("wizard-manual-address");
    press(&app, Key::UpArrow);
    lands("wizard-manual-vendor");
    press(&app, Key::DownArrow);
    lands("wizard-manual-address");
    press(&app, Key::RightArrow);
    lands("wizard-manual-continue");
    press(&app, Key::LeftArrow);
    lands("wizard-manual-address");
    press(&app, Key::DownArrow);
    lands("wizard-cancel-button");
    press(&app, Key::RightArrow);
    lands("wizard-next-button");
    assert_eq!(
        wizard.get_selected_index(),
        2,
        "the last row focused is picked"
    );

    // Configure: Next is Pair, Back beside it.
    press(&app, Key::Return);
    assert_eq!(wizard.get_step(), 2);
    lands("wizard-next-button");
    press(&app, Key::LeftArrow);
    lands("wizard-back-button");
    press(&app, Key::RightArrow);
    press(&app, Key::Return);

    // The handshake failed: Next is out, a column request lands on
    // Cancel, and the failure's two buttons are the row above.
    assert_eq!(wizard.get_step(), 3);
    nav.invoke_request_column(2);
    settle();
    lands("wizard-cancel-button");
    press(&app, Key::UpArrow);
    lands("wizard-retry-button");
    press(&app, Key::RightArrow);
    lands("wizard-back-to-discovery-button");
    press(&app, Key::LeftArrow);
    press(&app, Key::Return);
    assert_eq!(retried.get(), 1, "Return on Retry retries");

    // Paired: Close finishes, and the list takes over.
    wizard.set_step(4);
    nav.invoke_request_column(2);
    settle();
    lands("wizard-next-button");
    press(&app, Key::Return);
    settle();
    assert!(!wizard.get_active());
    assert!(shown(&app, &row(OFFICE)));
}
