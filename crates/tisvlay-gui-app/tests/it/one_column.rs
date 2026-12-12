//! One column (docs/gui/remote-navigation.md): where a pane's list and
//! its detail don't fit side by side, the pane shows one of the two, in
//! couch mode and on a desktop alike. Where the switch falls, that
//! nothing is drawn outside the window on either side of it, and the
//! keys, a pointer and a resize between the two, in couch mode's least
//! window and in a desktop window tiled narrower than its own least; the
//! wizard, a dialog and a click-through met from one column; and the
//! panes with no list, at the same narrow windows.

use slint::platform::{Key, PointerEventButton};
use slint::{ComponentHandle, Model as _, ModelRc, SharedString, VecModel};
use tisvlay_gui::keys::bind_key_router;
use tisvlay_gui::nav::wire_history;
use tisvlay_gui::{
    AboutComponentRow, AppWindow, Couch, Daemon, Help, Icons, Nav, PairingWizard, Pane,
    ProfileFieldEntry, ProfileKind, ProfileRow, ProfileTvRef, Profiles, ServiceHealth, Tray,
    TrayNotificationSettings, TvViewModel, VendorInfoRow,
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
            "(org.tisvlay.Gui)",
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
