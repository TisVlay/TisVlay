//! Keyboard navigation of the shell: the Tab order a remote or a
//! keyboard walks. Keys go through `support::press` on the testing
//! backend; focus is observed through the focused control's effect on
//! Return (docs/testing.md, "Driving keys").

use std::cell::RefCell;
use std::rc::Rc;

use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tisvlay_gui::keys::{bind_key_router, key_seen, recover_if_unhandled};
use tisvlay_gui::nav::{NavHandles, NavPosition, wire_history};
use tisvlay_gui::{
    AppWindow, Couch, Daemon, EditPane, Help, Nav, PairingWizard, Pane, ProfileFieldEntry,
    ProfileKind, ProfileRow, ProfileTvRef, Profiles, Tray, TvViewModel, WizardDiscoveredTv,
};

use crate::support::{
    elapse, find_by_accessible_id, press, press_alt, press_shift_tab, press_text, scroll_at, settle,
};

/// The shell's first Tab stop: the active pane's sidebar item (the
/// others are stepped with Up and Down, not Tab). Reload follows it
/// only while the daemon is reachable.
const SIDEBAR_STOPS: usize = 1;

fn tabs(app: &AppWindow, count: usize) {
    for _ in 0..count {
        press(app, Key::Tab);
    }
}

/// Boot with the Settings pane active and the tray reachable, so its
/// notification switches are enabled (a disabled std widget leaves the
/// Tab order) and Return on one fires `Tray.set-notification`.
fn boot_settings() -> AppWindow {
    let app = AppWindow::new().expect("AppWindow::new");
    app.global::<Tray>().set_available(true);
    app.set_active_pane(Pane::Settings);
    app
}

/// Record every `Tray.set-notification(kind, on)` the pane fires.
fn record_toggles(app: &AppWindow) -> Rc<RefCell<Vec<(String, bool)>>> {
    let toggles = Rc::new(RefCell::new(Vec::new()));
    let sink = toggles.clone();
    app.global::<Tray>().on_set_notification(move |kind, on| {
        sink.borrow_mut().push((kind.to_string(), on));
    });
    toggles
}

#[test]
fn tab_from_a_fresh_window_lands_on_the_first_settings_switch() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_settings();
    let toggles = record_toggles(&app);

    // Past the sidebar (Reload is disabled without a daemon), the
    // pane's first switch is the next stop; `nav-scope` left the order.
    tabs(&app, SIDEBAR_STOPS + 1);
    assert!(toggles.borrow().is_empty(), "Tab alone toggles nothing");
    assert_eq!(visible_rings(&app), 1, "the focused switch draws the ring");

    press(&app, Key::Return);
    assert_eq!(
        toggles.borrow().as_slice(),
        [("tv_connection".to_string(), true)],
        "Return on the focused first switch fires its toggle"
    );
}

#[test]
fn shift_tab_from_the_first_stop_wraps_to_the_last_not_the_window_scope() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_settings();
    let toggles = record_toggles(&app);

    press(&app, Key::Tab);
    // Backwards from the first stop (the active pane's sidebar item).
    // Before `nav-scope` left the Tab order this landed on the
    // window-filling scope, an invisible stop where Return does nothing;
    // now it wraps to the window's last stop, couch mode's scale.
    press_shift_tab(&app);
    assert!(
        ring_on(&app, "settings-couch-scale"),
        "Shift+Tab wrapped to the last stop"
    );
    assert!(
        toggles.borrow().is_empty(),
        "no switch toggled along the way"
    );
}

/// Boot with one connected TV selected and its CONFIG card in edit
/// mode. The testing window keeps its small default size, so the form
/// sits below the detail's fold.
fn boot_tv_in_edit_mode() -> AppWindow {
    let app = AppWindow::new().expect("AppWindow::new");
    let tv = TvViewModel {
        uuid: SharedString::from("tv-1"),
        name: SharedString::from("Test TV"),
        connected: true,
        ..Default::default()
    };
    app.set_tvs(ModelRc::new(VecModel::from(vec![tv])));
    app.set_selected_tv_index(0);
    app.set_active_pane(Pane::Tvs);
    let edit = app.global::<EditPane>();
    edit.set_name(SharedString::from("Test TV"));
    edit.set_tv_uuid(SharedString::from("tv-1"));
    app
}

/// Tab until typing lands in the edit form's name field: the Tab count
/// that got there, or `None` after 40. Slint selects a field's text on
/// tab-in, so the marker replaces it.
fn tab_to_name_field(app: &AppWindow) -> Option<usize> {
    let edit = app.global::<EditPane>();
    for stop in 1..=40 {
        press(app, Key::Tab);
        press_text(app, SharedString::from("x"));
        if edit.get_name() == "x" {
            return Some(stop);
        }
        assert_eq!(
            edit.get_name(),
            "Test TV",
            "a stop that isn't the field took the marker"
        );
    }
    None
}

#[test]
fn tab_reaches_a_text_field_below_the_fold() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tv_in_edit_mode();

    // The field's input is under a clip and scrolled out of view; the
    // traversal reaches it anyway, and selects its text on the way in.
    let stop = tab_to_name_field(&app).expect("40 Tabs reach the CONFIG edit form's name field");
    assert!(
        stop > 1,
        "the form sits behind the detail's other stops, got Tab {stop}"
    );
}

#[test]
fn shift_tab_leaves_a_text_field_without_bouncing_back() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tv_in_edit_mode();
    let edit = app.global::<EditPane>();
    tab_to_name_field(&app).expect("40 Tabs reach the CONFIG edit form's name field");

    // Backwards out of the field: couch mode's scope is off on a
    // desktop, so focus moves to the previous stop and typing no longer
    // reaches the field.
    press_shift_tab(&app);
    press_text(&app, SharedString::from("y"));
    assert_eq!(edit.get_name(), "x", "Shift+Tab left the field");

    // And forward again lands back in it.
    press(&app, Key::Tab);
    press_text(&app, SharedString::from("z"));
    assert_eq!(
        edit.get_name(),
        "z",
        "Tab re-entered the field (its text was selected on tab-in)"
    );
}

/// The input is the field's desktop stop and reports the field's row
/// and id to `Nav` itself, from its deferred focus handler.
#[test]
fn tab_into_a_text_field_reports_its_row_and_id() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tv_in_edit_mode();
    tab_to_name_field(&app).expect("40 Tabs reach the CONFIG edit form's name field");
    settle();
    let nav = app.global::<Nav>();
    assert_eq!(nav.get_column(), 2, "the field is a detail stop");
    assert_eq!(nav.get_focus_id(), "tv-edit-name", "the field's id");
    assert!(nav.get_focus_row() > 0, "the field's row");
}

/// Focus rings drawn at full opacity: the focused control's, and only
/// while focus came from a key.
fn visible_rings(app: &AppWindow) -> usize {
    ElementHandle::find_by_element_id(app, "Focusable::ring")
        .filter(|ring| ring.computed_opacity() > 0.5)
        .count()
}

#[test]
fn the_ring_follows_keyboard_focus_and_a_click_hides_it() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_active_pane(Pane::About);
    let copies = Rc::new(RefCell::new(0));
    let sink = copies.clone();
    app.on_copy_diagnostic_clicked(move || *sink.borrow_mut() += 1);

    assert_eq!(visible_rings(&app), 0, "no ring before any key");
    // Past the sidebar, the About pane's stops: the brand link, the
    // version chip, then Diagnostics.
    tabs(&app, SIDEBAR_STOPS + 3);
    assert_eq!(
        visible_rings(&app),
        1,
        "exactly the focused control draws its ring"
    );
    press(&app, Key::Return);
    assert_eq!(
        *copies.borrow(),
        1,
        "Return activates the focused Diagnostics button"
    );
    press_text(&app, SharedString::from(" "));
    assert_eq!(*copies.borrow(), 2, "Space activates it too");

    // A pointer press hides the ring until the next navigation key.
    let diagnostics = find_by_accessible_id(&app, "about-diagnostics-button")
        .expect("the Diagnostics button renders");
    diagnostics.mock_single_click(PointerEventButton::Left);
    settle();
    assert_eq!(*copies.borrow(), 3, "the click activates it");
    assert_eq!(visible_rings(&app), 0, "a pointer press hides the ring");
    press(&app, Key::Tab);
    assert_eq!(
        visible_rings(&app),
        1,
        "the next navigation key shows the ring again"
    );
}

/// Boot the TVs pane with the daemon reachable (so Reload and the pair
/// button are stops) and one connected TV per uuid.
fn boot_tvs(uuids: &[&str]) -> AppWindow {
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_daemon_available(true);
    let rows: Vec<TvViewModel> = uuids
        .iter()
        .map(|uuid| TvViewModel {
            uuid: SharedString::from(*uuid),
            name: SharedString::from(format!("TV {uuid}")),
            connected: true,
            ..Default::default()
        })
        .collect();
    app.set_tvs(ModelRc::new(VecModel::from(rows)));
    app.set_active_pane(Pane::Tvs);
    app
}

fn counter() -> Rc<RefCell<usize>> {
    Rc::new(RefCell::new(0))
}

/// Record every pane navigation and apply it, as Rust does.
fn record_navigation(app: &AppWindow) -> Rc<RefCell<Vec<Pane>>> {
    let navigated = Rc::new(RefCell::new(Vec::new()));
    let sink = navigated.clone();
    let weak = app.as_weak();
    app.on_navigate(move |pane| {
        sink.borrow_mut().push(pane);
        if let Some(app) = weak.upgrade() {
            app.set_active_pane(pane);
        }
    });
    navigated
}

#[test]
fn the_pane_follows_focus_along_the_sidebar_and_return_enters_it() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&[]);
    bind_key_router(&app);
    app.global::<Tray>().set_available(true);
    let navigated = record_navigation(&app);

    // Tab reaches the active item; Down steps the rail, switching the
    // pane as it goes, and stops at the rail's end (About, then Reload).
    press(&app, Key::Tab);
    press(&app, Key::DownArrow);
    press(&app, Key::DownArrow);
    assert_eq!(
        navigated.borrow().as_slice(),
        [Pane::Profiles, Pane::Settings]
    );
    assert!(ring_on(&app, "sidebar-settings"));
    press(&app, Key::DownArrow);
    press(&app, Key::DownArrow);
    press(&app, Key::DownArrow);
    assert_eq!(
        navigated.borrow().as_slice(),
        [Pane::Profiles, Pane::Settings, Pane::About],
        "the rail ends at Reload, no wrap"
    );
    assert!(ring_on(&app, "sidebar-reload"));
    // Up comes back; Return on an item enters its pane.
    press(&app, Key::UpArrow);
    press(&app, Key::UpArrow);
    assert!(ring_on(&app, "sidebar-settings"));
    press(&app, Key::Return);
    assert!(
        ring_on(&app, "settings-notify-tv-connection"),
        "Return entered the Settings pane at its first stop"
    );
    assert_eq!(
        navigated.borrow().len(),
        4,
        "Return on the active item navigates nowhere new"
    );
}

#[test]
fn tab_skips_the_inactive_sidebar_items() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&[]);
    let navigated = record_navigation(&app);

    // The active item, Reload, the pair button: Tab never lands on an
    // inactive item, so a desktop user tabbing through switches nothing.
    tabs(&app, 3);
    assert!(ring_on(&app, "tvs-pair-button"));
    assert!(navigated.borrow().is_empty());
    press_shift_tab(&app);
    press_shift_tab(&app);
    assert!(
        ring_on(&app, "sidebar-tvs"),
        "Shift+Tab comes back to the active item"
    );
}

#[test]
fn return_on_reload_and_on_the_pair_button_fire_their_actions() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&[]);
    let daemon = app.global::<Daemon>();
    let reloads = counter();
    let sink = reloads.clone();
    daemon.on_reload_config(move || *sink.borrow_mut() += 1);
    let pairs = counter();
    let sink = pairs.clone();
    daemon.on_request_pair(move || *sink.borrow_mut() += 1);

    tabs(&app, SIDEBAR_STOPS + 1);
    press(&app, Key::Return);
    assert_eq!(*reloads.borrow(), 1, "Return on Reload reloads");
    press(&app, Key::Tab);
    press(&app, Key::Return);
    assert_eq!(
        *pairs.borrow(),
        1,
        "Return on the pair button starts pairing"
    );
}

#[test]
fn a_tv_row_selects_on_focus_and_return_enters_the_detail() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1", "tv-2"]);
    bind_key_router(&app);
    let powered = Rc::new(RefCell::new(Vec::new()));
    let sink = powered.clone();
    app.global::<Daemon>()
        .on_power_on(move |uuid| sink.borrow_mut().push(uuid.to_string()));

    // Sidebar, Reload, the pair button, then the first row, which is
    // the list's Tab stop while nothing is selected; focusing it
    // selects it.
    tabs(&app, SIDEBAR_STOPS + 3);
    assert_eq!(
        app.get_selected_tv_index(),
        0,
        "focus selected the first row"
    );
    // Down steps the list: the second row, selected in turn; Down at
    // the end stays, Up comes back to the pair button past the first.
    press(&app, Key::DownArrow);
    assert_eq!(
        app.get_selected_tv_index(),
        1,
        "Down selected the second row"
    );
    press(&app, Key::DownArrow);
    assert!(
        ring_on(&app, "tvs-row-tv-2"),
        "Down at the list's end stays"
    );
    press(&app, Key::UpArrow);
    press(&app, Key::UpArrow);
    assert!(
        ring_on(&app, "tvs-pair-button"),
        "Up past the first row reaches the pair button"
    );
    press(&app, Key::UpArrow);
    assert!(
        ring_on(&app, "tvs-pair-button"),
        "Up at the list's start stays"
    );
    press(&app, Key::DownArrow);
    press(&app, Key::DownArrow);
    assert_eq!(app.get_selected_tv_index(), 1);

    // Return moves focus into the detail, onto its Power button.
    press(&app, Key::Return);
    press(&app, Key::Return);
    assert_eq!(powered.borrow().as_slice(), ["tv-2"]);
}

#[test]
fn return_on_a_profile_row_selects_it_and_enters_the_detail() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_active_pane(Pane::Profiles);
    let profiles = app.global::<Profiles>();
    profiles.set_system(ModelRc::new(VecModel::from(vec![ProfileRow {
        uuid: SharedString::from("p-1"),
        name: SharedString::from("default"),
        display_name: SharedString::from("default"),
        ..ProfileRow::default()
    }])));
    let selected = Rc::new(RefCell::new(Vec::new()));
    let sink = selected.clone();
    profiles.on_select(move |kind, uuid| sink.borrow_mut().push((kind, uuid.to_string())));
    let text_inputs = |app: &AppWindow| {
        ElementQuery::from_root(app)
            .match_descendants()
            .match_predicate(|e| e.accessible_role() == Some(AccessibleRole::TextInput))
            .find_all()
            .len()
    };

    // Sidebar, the system "+" (the user one is disabled without a
    // session), the row: focusing it selects the profile.
    tabs(&app, SIDEBAR_STOPS + 2);
    assert_eq!(
        selected.borrow().as_slice(),
        [(ProfileKind::System, "p-1".to_string())],
        "focus selects the row's profile"
    );

    // Return moves focus into the detail, onto Duplicate, without
    // selecting again: Return there opens the name dialog, whose text
    // field is the pane's only text input.
    assert_eq!(text_inputs(&app), 0, "no text input before the dialog");
    press(&app, Key::Return);
    assert_eq!(
        selected.borrow().len(),
        1,
        "entering the detail selects nothing anew"
    );
    press(&app, Key::Return);
    assert!(text_inputs(&app) > 0, "the duplicate dialog opened");
}

#[test]
fn up_and_down_step_the_profile_list_across_its_sections() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_active_pane(Pane::Profiles);
    bind_key_router(&app);
    let profiles = app.global::<Profiles>();
    profiles.set_session_available(true);
    let row = |uuid: &str| ProfileRow {
        uuid: SharedString::from(uuid),
        name: SharedString::from(uuid),
        display_name: SharedString::from(uuid),
        ..ProfileRow::default()
    };
    profiles.set_system(ModelRc::new(VecModel::from(vec![row("s-1"), row("s-2")])));
    profiles.set_user(ModelRc::new(VecModel::from(vec![row("u-1")])));
    let selected = Rc::new(RefCell::new(Vec::new()));
    let sink = selected.clone();
    let weak = app.as_weak();
    profiles.on_select(move |kind, uuid| {
        sink.borrow_mut().push(uuid.to_string());
        if let Some(app) = weak.upgrade() {
            // The Slint side already set the selection; Rust's part is
            // the editor, not needed here.
            let _ = app.global::<Profiles>();
        }
        let _ = kind;
    });

    // The system "+", then Down through both sections: system rows,
    // the user "+", the user row, and the end.
    tabs(&app, SIDEBAR_STOPS + 1);
    assert!(ring_on(&app, "profiles-add-system"));
    press(&app, Key::DownArrow);
    press(&app, Key::DownArrow);
    assert_eq!(selected.borrow().as_slice(), ["s-1", "s-2"]);
    press(&app, Key::DownArrow);
    assert!(
        ring_on(&app, "profiles-add-user"),
        "past the last system row lies the user \"+\""
    );
    press(&app, Key::DownArrow);
    assert_eq!(selected.borrow().as_slice(), ["s-1", "s-2", "u-1"]);
    press(&app, Key::DownArrow);
    assert!(
        ring_on(&app, "profiles-row-u-1"),
        "Down at the list's end stays"
    );
    // And back up the same way.
    press(&app, Key::UpArrow);
    assert!(ring_on(&app, "profiles-add-user"));
    press(&app, Key::UpArrow);
    assert!(
        ring_on(&app, "profiles-row-s-2"),
        "Up from the user \"+\" is the last system row"
    );
    assert_eq!(
        selected.borrow().len(),
        4,
        "stepping back onto a row selects it again"
    );
}

#[test]
fn return_on_a_discovered_tv_selects_it_and_focuses_next() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_active_pane(Pane::Tvs);
    let wizard = app.global::<PairingWizard>();
    wizard.set_active(true);
    wizard.set_step(1);
    wizard.set_discovered(ModelRc::new(VecModel::from(vec![WizardDiscoveredTv {
        id: SharedString::from("d-1"),
        name: SharedString::from("Living room"),
        address: SharedString::from("192.168.1.5"),
        ..Default::default()
    }])));
    // Rust answers a pick by setting the index; mirror that here.
    let weak = app.as_weak();
    wizard.on_selected_changed(move |i| {
        if let Some(app) = weak.upgrade() {
            app.global::<PairingWizard>().set_selected_index(i);
        }
    });
    let nexts = counter();
    let sink = nexts.clone();
    wizard.on_step_next(move || *sink.borrow_mut() += 1);

    // Sidebar (no daemon: Reload is disabled), then the discovered row:
    // focusing it picks its TV.
    tabs(&app, SIDEBAR_STOPS + 1);
    assert_eq!(wizard.get_selected_index(), 0, "focus picks the row's TV");

    // Return moves focus to the footer's Next.
    press(&app, Key::Return);
    press(&app, Key::Return);
    assert_eq!(*nexts.borrow(), 1, "Return on Next steps the wizard");
}

#[test]
fn down_past_the_last_discovered_tv_reaches_the_address_field() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_active_pane(Pane::Tvs);
    bind_key_router(&app);
    let wizard = app.global::<PairingWizard>();
    wizard.set_active(true);
    wizard.set_step(1);
    wizard.set_discovered(ModelRc::new(VecModel::from(vec![WizardDiscoveredTv {
        id: SharedString::from("d-1"),
        name: SharedString::from("Living room"),
        address: SharedString::from("192.168.1.5"),
        ..Default::default()
    }])));
    let weak = app.as_weak();
    wizard.on_selected_changed(move |i| {
        if let Some(app) = weak.upgrade() {
            app.global::<PairingWizard>().set_selected_index(i);
        }
    });
    let typed = Rc::new(RefCell::new(Vec::new()));
    let sink = typed.clone();
    wizard.on_manual_ip_edited(move |v| sink.borrow_mut().push(v.to_string()));

    // The row, then Down: no row follows, so the step falls through to
    // the Tab order, which continues into the manual-entry address
    // field (a text field: typing lands there).
    tabs(&app, SIDEBAR_STOPS + 1);
    assert!(ring_on(&app, "wizard-row-d-1"));
    press(&app, Key::DownArrow);
    press_text(&app, SharedString::from("1"));
    assert_eq!(
        typed.borrow().as_slice(),
        ["1"],
        "Down left the list for the address field"
    );
}

#[test]
fn down_and_up_step_through_the_tab_order() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_settings();
    bind_key_router(&app);
    let toggles = record_toggles(&app);

    // Down from nothing lands on the active sidebar item; Right enters
    // the pane at its first switch, and Down then walks its stops as
    // Tab does: the next switch.
    press(&app, Key::DownArrow);
    press(&app, Key::RightArrow);
    assert!(ring_on(&app, "settings-notify-tv-connection"));
    press(&app, Key::DownArrow);
    press(&app, Key::Return);
    assert_eq!(
        toggles.borrow().as_slice(),
        [("tv_pairing".to_string(), true)],
        "Return on the switch Down reached"
    );

    // Up goes back a stop, and Down past the switches reaches the
    // button that sends a test notification.
    press(&app, Key::UpArrow);
    assert!(ring_on(&app, "settings-notify-tv-connection"));
    for _ in 0..5 {
        press(&app, Key::DownArrow);
    }
    assert!(
        ring_on(&app, "settings-notify-test"),
        "the test button is the notifications' last stop"
    );
}

#[test]
fn an_open_select_keeps_up_and_down() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_settings();
    bind_key_router(&app);
    let modes = Rc::new(RefCell::new(Vec::new()));
    let sink = modes.clone();
    app.global::<Couch>()
        .on_mode_changed(move |mode| sink.borrow_mut().push(mode.to_string()));

    // The couch-mode select: Return opens it, Down moves its highlight
    // rather than focus, Return picks the second entry, "On". It is
    // past the five switches and the test button.
    tabs(&app, SIDEBAR_STOPS + 7);
    press(&app, Key::Return);
    press(&app, Key::DownArrow);
    press(&app, Key::Return);
    assert_eq!(modes.borrow().as_slice(), ["on"]);
}

/// The enum picks a test saw: field name and value.
type Picks = Rc<RefCell<Vec<(String, String)>>>;

/// The profile editor showing one enum field, `mode`, with `count`
/// options named `o1` on, its value the `current`-th, and the picks it
/// commits.
fn boot_long_select(count: usize, current: usize) -> (AppWindow, Picks) {
    let app = boot_profile_selected();
    let options: Vec<SharedString> = (1..=count)
        .map(|i| SharedString::from(format!("o{i}")))
        .collect();
    let entry = ProfileFieldEntry {
        field_name: SharedString::from("mode"),
        label: SharedString::from("mode"),
        kind: SharedString::from("enum"),
        options: ModelRc::new(VecModel::from(options)),
        current_value: SharedString::from(format!("o{current}")),
        is_locally_set: true,
        ..ProfileFieldEntry::default()
    };
    app.global::<Profiles>()
        .set_editor_fields(ModelRc::new(VecModel::from(vec![entry])));
    make_tall(&app);
    bind_key_router(&app);
    let picks = Rc::new(RefCell::new(Vec::new()));
    let sink = picks.clone();
    app.global::<Profiles>()
        .on_value_edited(move |name, v| sink.borrow_mut().push((name.to_string(), v.to_string())));
    (app, picks)
}

/// The open flyout's rectangle: top, bottom, and the center.
fn flyout_rect(app: &AppWindow) -> (f32, f32, (f32, f32)) {
    let flyout = ElementHandle::find_by_element_id(app, "SelectOverlay::flyout")
        .next()
        .expect("the open flyout");
    let (pos, size) = (flyout.absolute_position(), flyout.size());
    (
        pos.y,
        pos.y + size.height,
        (pos.x + size.width / 2.0, pos.y + size.height / 2.0),
    )
}

/// Whether an option row labeled `label` lies inside the open flyout.
/// The select's own button shows the current value with the same label,
/// outside the flyout, so any match inside counts.
fn option_in_flyout(app: &AppWindow, label: &str) -> bool {
    let (top, bottom, _) = flyout_rect(app);
    ElementHandle::find_by_accessible_label(app, label).any(|text| {
        let (pos, size) = (text.absolute_position(), text.size());
        pos.y >= top && pos.y + size.height <= bottom
    })
}

#[test]
fn a_select_opens_on_its_value_and_keeps_the_cursor_in_view() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, picks) = boot_long_select(12, 8);
    assert!(tab_to(&app, "profiles-field-mode"));
    press(&app, Key::Return);
    assert!(
        option_in_flyout(&app, "o8"),
        "the list opens scrolled to its value, past the visible rows"
    );
    assert!(
        !option_in_flyout(&app, "o1"),
        "the first option is above the fold"
    );
    for _ in 0..4 {
        press(&app, Key::DownArrow);
    }
    assert!(option_in_flyout(&app, "o12"), "the cursor stays in view");
    press(&app, Key::Return);
    assert_eq!(
        picks.borrow().as_slice(),
        [("mode".to_string(), "o12".to_string())]
    );
}

#[test]
fn a_wheel_scroll_in_the_flyout_doesnt_lose_the_cursor() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, _picks) = boot_long_select(12, 1);
    assert!(tab_to(&app, "profiles-field-mode"));
    press(&app, Key::Return);
    let (_, _, (x, y)) = flyout_rect(&app);
    scroll_at(&app, x, y, -200.0);
    // The wheel scroll animates; let it land.
    elapse(300);
    assert!(
        !option_in_flyout(&app, "o1"),
        "the wheel scrolled the first option away"
    );
    // The pointer rests on a row now, which made it the cursor; Up past
    // the top puts the cursor on the first row, above the scrolled view,
    // and the row brings itself back in.
    for _ in 0..12 {
        press(&app, Key::UpArrow);
    }
    let visible: Vec<String> = (1..=12)
        .map(|i| format!("o{i}"))
        .filter(|label| option_in_flyout(&app, label))
        .collect();
    assert!(
        option_in_flyout(&app, "o1"),
        "the cursor row came back into view; visible: {visible:?}"
    );
}

#[test]
fn left_and_right_jump_between_the_columns() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    let navigated = record_navigation(&app);
    let powered = counter();
    let sink = powered.clone();
    app.global::<Daemon>()
        .on_power_on(move |_| *sink.borrow_mut() += 1);

    // To the row, into the detail (its Power button).
    tabs(&app, SIDEBAR_STOPS + 3);
    press(&app, Key::Return);
    // Left: detail → the selected row. Right on a row: into the detail.
    press(&app, Key::LeftArrow);
    press(&app, Key::RightArrow);
    press(&app, Key::Return);
    assert_eq!(
        *powered.borrow(),
        1,
        "Right from the row re-entered the detail"
    );
    // Left twice: detail → row → the sidebar's TVs item.
    press(&app, Key::LeftArrow);
    press(&app, Key::LeftArrow);
    assert!(ring_on(&app, "sidebar-tvs"), "Left reached the sidebar");
    assert!(
        navigated.borrow().is_empty(),
        "the active item switches nothing"
    );
    // Right from the sidebar: the pane's selected row.
    press(&app, Key::RightArrow);
    press(&app, Key::Return);
    press(&app, Key::Return);
    assert_eq!(
        *powered.borrow(),
        2,
        "Right from the sidebar reached the row"
    );
}

#[test]
fn couch_mode_tab_cycles_the_panes_and_down_steps_the_rail() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    bind_key_router(&app);
    app.global::<Couch>().set_active(true);
    let navigated = record_navigation(&app);

    press(&app, Key::Tab);
    press(&app, Key::Tab);
    press_shift_tab(&app);
    assert_eq!(
        navigated.borrow().as_slice(),
        [Pane::Profiles, Pane::Settings, Pane::Profiles]
    );
    // Down on the rail steps to the next item, Settings, and the pane
    // follows; the Tab the shell synthesizes elsewhere isn't a cycle.
    press(&app, Key::DownArrow);
    assert_eq!(
        navigated.borrow().as_slice(),
        [
            Pane::Profiles,
            Pane::Settings,
            Pane::Profiles,
            Pane::Settings
        ]
    );
    assert!(ring_on(&app, "sidebar-settings"));
    press(&app, Key::RightArrow);
    press(&app, Key::DownArrow);
    assert_eq!(
        navigated.borrow().len(),
        4,
        "Down inside the pane cycles nothing"
    );
    assert!(
        ring_on(&app, "settings-couch-scale"),
        "Down stepped to the pane's next stop"
    );
}

#[test]
fn a_text_field_loses_up_and_down_but_keeps_left_and_right() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tv_in_edit_mode();
    bind_key_router(&app);
    let edit = app.global::<EditPane>();
    tab_to_name_field(&app).expect("40 Tabs reach the CONFIG edit form's name field");

    // Left moves the caret, so the next character lands before "x".
    press(&app, Key::LeftArrow);
    press_text(&app, SharedString::from("y"));
    assert_eq!(edit.get_name(), "yx", "Left stayed in the field");
    // Down leaves the field for the next stop.
    press(&app, Key::DownArrow);
    press_text(&app, SharedString::from("z"));
    assert_eq!(edit.get_name(), "yx", "Down left the field");
}

#[test]
fn a_slider_keeps_left_and_right() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    bind_key_router(&app);
    app.set_tvs(ModelRc::new(VecModel::from(vec![TvViewModel {
        uuid: SharedString::from("tv-1"),
        name: SharedString::from("TV"),
        connected: true,
        has_backlight: true,
        ..Default::default()
    }])));
    app.set_selected_tv_index(0);
    app.set_active_pane(Pane::Tvs);
    let backlights = Rc::new(RefCell::new(Vec::new()));
    let sink = backlights.clone();
    app.global::<Daemon>()
        .on_set_backlight(move |_, value| sink.borrow_mut().push(value));

    // Walk the detail's stops pressing Right at each: only the slider
    // uses it (a select ignores it, a column jump from the detail's
    // right edge has nowhere to go).
    for _ in 0..30 {
        press(&app, Key::Tab);
        press(&app, Key::RightArrow);
        if !backlights.borrow().is_empty() {
            break;
        }
    }
    assert_eq!(
        backlights.borrow().as_slice(),
        [1],
        "Right stepped the slider by one"
    );
}

/// Whether the control found by `id` draws its ring (every widget names
/// its `FocusRing` `ring`), so a test can tell where focus is without
/// pressing anything.
fn ring_on(app: &AppWindow, id: &str) -> bool {
    find_by_accessible_id(app, id)
        .and_then(|control| {
            control
                .query_descendants()
                .match_predicate(|e| e.id().as_deref().is_some_and(|id| id.ends_with("::ring")))
                .find_first()
        })
        .is_some_and(|ring| ring.computed_opacity() > 0.5)
}

/// Tab until the control with `id` is focused, or give up after 40.
fn tab_to(app: &AppWindow, id: &str) -> bool {
    for _ in 0..40 {
        press(app, Key::Tab);
        if ring_on(app, id) {
            return true;
        }
    }
    false
}

#[test]
fn focus_is_restored_after_its_control_vanished() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tv_in_edit_mode();
    bind_key_router(&app);
    let powered = counter();
    let sink = powered.clone();
    app.global::<Daemon>()
        .on_power_on(move |_| *sink.borrow_mut() += 1);
    tab_to_name_field(&app).expect("40 Tabs reach the CONFIG edit form's name field");

    // The edit ends from outside (a save completing): the form and
    // the focused field are destroyed, and Slint runs no handler for
    // the next key.
    app.global::<EditPane>().set_tv_uuid(SharedString::from(""));
    let seen = key_seen(&app);
    press(&app, Key::DownArrow);
    assert!(
        recover_if_unhandled(&app, seen),
        "the shell never saw the key, so focus is restored"
    );

    // Restored to the detail column: its first stop, the Power button.
    press(&app, Key::Return);
    assert_eq!(*powered.borrow(), 1);
    let seen = key_seen(&app);
    press(&app, Key::DownArrow);
    assert!(
        !recover_if_unhandled(&app, seen),
        "with focus live the shell sees every key"
    );
}

#[test]
fn cancelling_an_edit_lands_on_the_edit_button() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tv_in_edit_mode();
    bind_key_router(&app);
    let edit = app.global::<EditPane>();
    // Rust ends the edit on cancel; mirror that.
    let weak = app.as_weak();
    edit.on_cancel(move || {
        if let Some(app) = weak.upgrade() {
            app.global::<EditPane>().set_tv_uuid(SharedString::from(""));
        }
    });
    let started = counter();
    let sink = started.clone();
    edit.on_start(move |_| *sink.borrow_mut() += 1);

    assert!(
        tab_to(&app, "tv-detail-tv-1-cancel-button"),
        "Tab reaches Cancel"
    );
    press(&app, Key::Return);
    assert!(
        ring_on(&app, "tv-detail-tv-1-edit-button"),
        "the Edit button that replaced Cancel took focus"
    );
    press(&app, Key::Return);
    assert_eq!(*started.borrow(), 1, "Return on it starts a new edit");
}

#[test]
fn closing_the_wizard_lands_on_the_list() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    let wizard = app.global::<PairingWizard>();
    wizard.set_active(true);
    settle();
    // Nothing is focused when the wizard closes; the list takes over.
    // The headless tree instantiates the list on the first query, and
    // the list serves the request a frame after it exists.
    wizard.set_active(false);
    settle();
    let _ = find_by_accessible_id(&app, "tvs-row-tv-1");
    settle();
    // No key has shown the ring yet, so observe the focus by its
    // effect: Return on the focused row opens the detail, where Return
    // again fires the Power button.
    let powered = counter();
    let sink = powered.clone();
    app.global::<Daemon>()
        .on_power_on(move |_| *sink.borrow_mut() += 1);
    press(&app, Key::Return);
    press(&app, Key::Return);
    assert_eq!(*powered.borrow(), 1, "the wizard's exit focused the row");
}

/// Size the window tall enough that a detail's whole scroll content is
/// in view: the element query prunes what's scrolled out of it.
fn make_tall(app: &AppWindow) {
    app.window()
        .set_size(slint::LogicalSize::new(900.0, 1600.0));
    settle();
}

#[test]
fn a_confirm_dialog_holds_focus_and_closes_back_onto_its_opener() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    app.set_selected_tv_index(0);
    make_tall(&app);
    let daemon = app.global::<Daemon>();
    let removed = counter();
    let sink = removed.clone();
    daemon.on_remove_tv(move |_| *sink.borrow_mut() += 1);

    assert!(
        tab_to(&app, "tv-detail-tv-1-remove-button"),
        "Tab reaches the detail's Remove button"
    );
    press(&app, Key::Return);
    assert!(
        ring_on(&app, "dialog-cancel"),
        "the dialog opened with focus on Cancel"
    );
    // Tab, Shift+Tab, Left/Right and Down (a synthesized Tab) all stay
    // inside the dialog.
    press(&app, Key::Tab);
    assert!(ring_on(&app, "dialog-confirm"), "Tab moves to Confirm");
    press(&app, Key::Tab);
    assert!(ring_on(&app, "dialog-cancel"), "and wraps back to Cancel");
    press_shift_tab(&app);
    assert!(
        ring_on(&app, "dialog-confirm"),
        "Shift+Tab wraps the other way"
    );
    press(&app, Key::LeftArrow);
    assert!(ring_on(&app, "dialog-cancel"), "Left is Cancel");
    press(&app, Key::DownArrow);
    assert!(
        ring_on(&app, "dialog-confirm"),
        "Down steps within the dialog"
    );
    press(&app, Key::RightArrow);
    assert!(ring_on(&app, "dialog-confirm"), "Right is Confirm");

    press(&app, Key::Escape);
    assert_eq!(*removed.borrow(), 0, "Escape cancels");
    assert!(
        ring_on(&app, "tv-detail-tv-1-remove-button"),
        "focus went back to the opener"
    );
    // Confirming from the keyboard works too.
    press(&app, Key::Return);
    press(&app, Key::Tab);
    press(&app, Key::Return);
    assert_eq!(*removed.borrow(), 1, "Return on Confirm removes");
}

/// A dropdown with more options than its list shows opens scrolled to
/// its current value, and stays there under the pointer: hovering a row
/// moves the cursor to it, not the list under the pointer.
#[test]
fn hovering_a_long_dropdown_list_doesnt_scroll_it() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_daemon_available(true);
    let names: Vec<SharedString> = (0..10)
        .map(|i| SharedString::from(format!("Profile {i}")))
        .collect();
    app.set_tvs(ModelRc::new(VecModel::from(vec![TvViewModel {
        uuid: SharedString::from("tv-1"),
        name: SharedString::from("Test TV"),
        connected: true,
        system_profile: names[8].clone(),
        ..Default::default()
    }])));
    app.set_system_profiles(ModelRc::new(VecModel::from(names)));
    app.set_selected_tv_index(0);
    app.set_active_pane(Pane::Tvs);
    bind_key_router(&app);
    make_tall(&app);
    assert!(tab_to(&app, "tv-detail-tv-1-system-profile"));
    press(&app, Key::Return);

    // Six rows show, the current value the last of them: the first is
    // the fourth option, and the third lies above the list's top edge.
    let list_top = ElementHandle::find_by_element_id(&app, "SelectOverlay::flyout")
        .next()
        .expect("Return opened the list")
        .absolute_position()
        .y;
    let row = |label: &str| {
        ElementHandle::find_by_accessible_label(&app, label)
            .next()
            .unwrap_or_else(|| panic!("the list has a row for {label}"))
    };
    let opened_at = row("Profile 3").absolute_position().y;
    assert!(
        opened_at >= list_top && row("Profile 2").absolute_position().y < list_top,
        "the list opened with the fourth option its first row in view"
    );
    let (at, size) = (
        row("Profile 3").absolute_position(),
        row("Profile 3").size(),
    );
    app.window()
        .dispatch_event(slint::platform::WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(
                at.x + size.width / 2.0,
                at.y + size.height / 2.0,
            ),
        });
    settle();
    assert_eq!(
        row("Profile 3").absolute_position().y,
        opened_at,
        "the row under the pointer stayed where it was"
    );
}

#[test]
fn a_dialog_with_a_disabled_confirm_cycles_past_it() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_active_pane(Pane::Profiles);
    bind_key_router(&app);
    let profiles = app.global::<Profiles>();
    let created = Rc::new(RefCell::new(Vec::new()));
    let sink = created.clone();
    profiles.on_confirm_create(move |kind, name| sink.borrow_mut().push((kind, name.to_string())));

    // Sidebar, then the system "+": its dialog opens editing the
    // (empty) name field.
    tabs(&app, SIDEBAR_STOPS + 1);
    press(&app, Key::Return);
    press(&app, Key::Tab);
    assert!(
        ring_on(&app, "dialog-cancel"),
        "Tab from the field reaches Cancel"
    );
    // Create is disabled while the name is empty, so Tab skips it and
    // lands back in the field: typing goes there.
    press(&app, Key::Tab);
    assert!(
        !ring_on(&app, "dialog-confirm"),
        "a disabled Create isn't a stop"
    );
    press_text(&app, SharedString::from("a"));
    press_text(&app, SharedString::from("b"));
    // Now Tab reaches Create past Cancel, and Return on it creates.
    press(&app, Key::Tab);
    press(&app, Key::Tab);
    assert!(
        ring_on(&app, "dialog-confirm"),
        "Create is a stop once enabled"
    );
    press(&app, Key::Return);
    assert_eq!(
        created.borrow().as_slice(),
        [(ProfileKind::System, "ab".to_string())],
        "the typed name was created"
    );
    assert!(
        ring_on(&app, "profiles-add-system"),
        "focus went back to the \"+\" that opened the dialog"
    );
}

#[test]
fn escape_closes_a_name_dialog_and_return_in_its_field_confirms() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_active_pane(Pane::Profiles);
    bind_key_router(&app);
    let profiles = app.global::<Profiles>();
    let created = Rc::new(RefCell::new(Vec::new()));
    let sink = created.clone();
    profiles.on_confirm_create(move |_, name| sink.borrow_mut().push(name.to_string()));

    tabs(&app, SIDEBAR_STOPS + 1);
    press(&app, Key::Return);
    press_text(&app, SharedString::from("x"));
    press(&app, Key::Escape);
    assert!(created.borrow().is_empty(), "Escape cancels the dialog");
    assert!(
        ring_on(&app, "profiles-add-system"),
        "and lands on the \"+\""
    );
    // Reopened, the field starts empty and Return in it confirms.
    press(&app, Key::Return);
    press_text(&app, SharedString::from("y"));
    press(&app, Key::Return);
    assert_eq!(created.borrow().as_slice(), ["y"]);
}

#[test]
fn a_detail_created_by_the_pick_reports_its_column_and_anchors_its_opener() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_active_pane(Pane::Profiles);
    bind_key_router(&app);
    let profiles = app.global::<Profiles>();
    let row = ProfileRow {
        uuid: SharedString::from("p-1"),
        name: SharedString::from("Gaming"),
        display_name: SharedString::from("Gaming"),
        ..ProfileRow::default()
    };
    profiles.set_system(ModelRc::new(VecModel::from(vec![row.clone()])));
    // Rust answers a pick by selecting; mirror that, so the detail is
    // created by the very Return that focuses it.
    let weak = app.as_weak();
    profiles.on_select(move |kind, uuid| {
        if let Some(app) = weak.upgrade() {
            let profiles = app.global::<Profiles>();
            profiles.set_selected_kind(kind);
            profiles.set_selected_uuid(uuid);
            profiles.set_selected_row(row.clone());
        }
    });

    assert!(tab_to(&app, "profiles-row-p-1"), "Tab reaches the row");
    press(&app, Key::Return);
    assert!(
        ring_on(&app, "profiles-duplicate-button"),
        "Return created the detail with focus on Duplicate"
    );
    // Left from the fresh detail walks its toolbar row first (the "i"
    // before Duplicate), then goes to the list row: the detail's column
    // and row were reported although no focus-in handler ran for it.
    press(&app, Key::LeftArrow);
    assert!(
        !ring_on(&app, "profiles-duplicate-button"),
        "Left reached the toolbar's \"i\""
    );
    press(&app, Key::LeftArrow);
    assert!(
        ring_on(&app, "profiles-row-p-1"),
        "Left again reached the row"
    );
    press(&app, Key::RightArrow);
    assert!(ring_on(&app, "profiles-duplicate-button"));
    // The duplicate dialog closes back onto Duplicate, not the row.
    press(&app, Key::Return);
    press(&app, Key::Tab);
    assert!(ring_on(&app, "dialog-cancel"), "the dialog opened");
    press(&app, Key::Escape);
    assert!(
        ring_on(&app, "profiles-duplicate-button"),
        "Escape landed on the Duplicate button that opened the dialog"
    );
}

/// Boot the Profiles pane with one deletable system profile selected,
/// as Rust leaves it after a pick.
fn boot_profile_selected() -> AppWindow {
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_active_pane(Pane::Profiles);
    let profiles = app.global::<Profiles>();
    let row = ProfileRow {
        uuid: SharedString::from("p-1"),
        name: SharedString::from("Gaming"),
        display_name: SharedString::from("Gaming"),
        ..ProfileRow::default()
    };
    profiles.set_system(ModelRc::new(VecModel::from(vec![row.clone()])));
    profiles.set_selected_kind(ProfileKind::System);
    profiles.set_selected_uuid(SharedString::from("p-1"));
    profiles.set_selected_row(row);
    app
}

#[test]
fn deleting_the_profile_under_focus_lands_on_the_list() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_profile_selected();
    bind_key_router(&app);
    let profiles = app.global::<Profiles>();
    // Rust removes the profile and clears the selection; mirror that.
    let weak = app.as_weak();
    profiles.on_confirm_delete(move |_, _| {
        if let Some(app) = weak.upgrade() {
            let profiles = app.global::<Profiles>();
            profiles.set_system(ModelRc::new(VecModel::<ProfileRow>::default()));
            profiles.set_selected_kind(ProfileKind::None);
            profiles.set_selected_uuid(SharedString::default());
            profiles.set_selected_row(ProfileRow::default());
        }
    });

    assert!(tab_to(&app, "profiles-delete-button"), "Tab reaches Delete");
    press(&app, Key::Return);
    press(&app, Key::Tab);
    assert!(
        ring_on(&app, "dialog-confirm"),
        "Tab reached the dialog's Delete"
    );
    press(&app, Key::Return);
    settle();
    // The opener and its detail are gone with the profile: the list's
    // "+" (its only stop left) takes focus, and Return opens its dialog.
    assert!(
        ring_on(&app, "profiles-add-system"),
        "focus moved to the list when the detail went away"
    );
}

#[test]
fn removing_the_tv_under_focus_lands_on_the_list() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    app.set_selected_tv_index(0);
    make_tall(&app);
    let weak = app.as_weak();
    app.global::<Daemon>().on_remove_tv(move |_| {
        if let Some(app) = weak.upgrade() {
            app.set_selected_tv_index(-1);
            app.set_tvs(ModelRc::new(VecModel::<TvViewModel>::default()));
        }
    });

    assert!(tab_to(&app, "tv-detail-tv-1-remove-button"));
    press(&app, Key::Return);
    press(&app, Key::Tab);
    press(&app, Key::Return);
    settle();
    assert!(
        ring_on(&app, "tvs-pair-button"),
        "focus moved to the list's pair button when the detail went away"
    );
}

#[test]
fn a_rename_focuses_its_field_and_ends_back_on_the_rename_button() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_profile_selected();
    bind_key_router(&app);
    let renamed = Rc::new(RefCell::new(Vec::new()));
    let sink = renamed.clone();
    app.global::<Profiles>()
        .on_rename_selected(move |name| sink.borrow_mut().push(name.to_string()));

    assert!(
        tab_to(&app, "profile-rename-button"),
        "Tab reaches the detail header's Rename"
    );
    // The field appears editing with the name selected: typing
    // replaces it, Return commits.
    press(&app, Key::Return);
    press_text(&app, SharedString::from("x"));
    press(&app, Key::Return);
    assert_eq!(renamed.borrow().as_slice(), ["x"]);
    assert!(
        ring_on(&app, "profile-rename-button"),
        "the Rename button that replaced the field took focus"
    );
    // Escape in the field cancels and lands there too.
    press(&app, Key::Return);
    press_text(&app, SharedString::from("y"));
    press(&app, Key::Escape);
    assert_eq!(renamed.borrow().len(), 1, "Escape discards the typed name");
    assert!(ring_on(&app, "profile-rename-button"));
}

#[test]
fn selecting_another_profile_cancels_an_open_rename() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_profile_selected();
    bind_key_router(&app);
    let profiles = app.global::<Profiles>();
    let gaming = profiles.get_selected_row();
    let movies = ProfileRow {
        uuid: SharedString::from("p-2"),
        name: SharedString::from("Movies"),
        display_name: SharedString::from("Movies"),
        ..ProfileRow::default()
    };
    profiles.set_system(ModelRc::new(VecModel::from(vec![
        gaming.clone(),
        movies.clone(),
    ])));
    let renamed = Rc::new(RefCell::new(Vec::new()));
    let sink = renamed.clone();
    profiles.on_rename_selected(move |name| sink.borrow_mut().push(name.to_string()));
    let field_shows = || find_by_accessible_id(&app, "profile-rename-field").is_some();

    assert!(tab_to(&app, "profile-rename-button"));
    press(&app, Key::Return);
    press_text(&app, SharedString::from("x"));
    assert!(field_shows());

    // Another client renames the profile: the same profile under a new
    // name, and the rename stays open.
    profiles.set_selected_row(ProfileRow {
        name: SharedString::from("Games"),
        display_name: SharedString::from("Games"),
        ..gaming
    });
    settle();
    assert!(field_shows(), "the profile's own new name keeps the field");

    // The list selects another profile. The header stays, and a commit
    // would give the typed name to the profile selected now.
    profiles.set_selected_uuid(SharedString::from("p-2"));
    profiles.set_selected_row(movies);
    settle();
    assert!(!field_shows(), "the rename went with its profile");
    press(&app, Key::Return);
    assert!(
        renamed.borrow().is_empty(),
        "nothing renames the profile selected now"
    );
}

#[test]
fn entering_a_tv_edit_by_key_focuses_its_name_field() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    app.set_selected_tv_index(0);
    make_tall(&app);
    let edit = app.global::<EditPane>();
    // Rust loads the draft and enters edit mode on start; mirror that.
    let weak = app.as_weak();
    edit.on_start(move |uuid| {
        if let Some(app) = weak.upgrade() {
            let edit = app.global::<EditPane>();
            edit.set_name(SharedString::from("TV tv-1"));
            edit.set_tv_uuid(uuid);
        }
    });

    assert!(
        tab_to(&app, "tv-detail-tv-1-edit-button"),
        "Tab reaches Edit"
    );
    press(&app, Key::Return);
    press_text(&app, SharedString::from("x"));
    assert_eq!(
        edit.get_name(),
        "x",
        "the form's name field took focus with its text selected"
    );
}

#[test]
fn in_couch_mode_a_text_field_edits_on_return_and_escape_ends_it() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tv_in_edit_mode();
    bind_key_router(&app);
    app.global::<Couch>().set_active(true);
    let edit = app.global::<EditPane>();
    let powered = counter();
    let sink = powered.clone();
    app.global::<Daemon>()
        .on_power_on(move |_| *sink.borrow_mut() += 1);

    // Down (Tab cycles panes in couch mode) until typing lands in the
    // field; at every stop before, including the idle field itself,
    // typing changes nothing.
    let mut reached = false;
    for _ in 0..40 {
        press(&app, Key::DownArrow);
        press_text(&app, SharedString::from("x"));
        assert_eq!(edit.get_name(), "Test TV", "no stop takes text on its own");
        press(&app, Key::Return);
        press_text(&app, SharedString::from("x"));
        if edit.get_name() == "x" {
            reached = true;
            break;
        }
    }
    assert!(reached, "Return on the idle field started editing");

    // Escape ends editing, with focus still on the field: typing is
    // ignored again, and Left leaves for the list instead of moving
    // the caret.
    press(&app, Key::Escape);
    press_text(&app, SharedString::from("y"));
    assert_eq!(edit.get_name(), "x", "Escape left editing");
    press(&app, Key::LeftArrow);
    press(&app, Key::Return);
    press(&app, Key::Return);
    assert_eq!(
        *powered.borrow(),
        1,
        "Left from the idle field reached the row"
    );
}

/// Couch mode's number field follows the desktop's rule: reached by the
/// arrows it's a ring, Return enters it, Up and Down step it, typing
/// edits it, Return commits and Escape reverts, and either leaves it with
/// focus on it, the arrows navigating again.
#[test]
fn in_couch_mode_a_spin_box_steps_and_types_only_after_return() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_settings();
    bind_key_router(&app);
    app.global::<Couch>().set_active(true);
    let scales = Rc::new(RefCell::new(Vec::new()));
    let sink = scales.clone();
    app.global::<Couch>()
        .on_scale_changed(move |v| sink.borrow_mut().push(v));

    // Down to the active sidebar item, Right into the pane (its first
    // switch), Down past the notifications and the couch select to the
    // couch-scale spin box.
    press(&app, Key::DownArrow);
    press(&app, Key::RightArrow);
    for _ in 0..7 {
        press(&app, Key::DownArrow);
    }
    assert!(
        ring_on(&app, "settings-couch-scale"),
        "the spin box is focused"
    );
    // A ring: typed digits are ignored, Right walks the row (alone in
    // its row, it stays put), and Up walks to the row above.
    press_text(&app, SharedString::from("9"));
    press(&app, Key::RightArrow);
    assert!(
        scales.borrow().is_empty(),
        "Right changes nothing while idle"
    );
    assert!(ring_on(&app, "settings-couch-scale"), "and focus stayed");
    press(&app, Key::UpArrow);
    assert!(ring_on(&app, "settings-couch-mode"), "Up walked a row");
    press(&app, Key::DownArrow);
    assert!(ring_on(&app, "settings-couch-scale"));
    // Return enters: Up steps, staying on the field, typing replaces the
    // value, Return commits.
    press(&app, Key::Return);
    press(&app, Key::UpArrow);
    assert_eq!(scales.borrow().as_slice(), [150], "Up stepped once entered");
    assert!(ring_on(&app, "settings-couch-scale"), "and stayed put");
    press_text(&app, SharedString::from("2"));
    press_text(&app, SharedString::from("0"));
    press_text(&app, SharedString::from("0"));
    press(&app, Key::Return);
    assert_eq!(scales.borrow().as_slice(), [150, 200]);
    // Return, a digit, Escape: reverted, nothing committed.
    press(&app, Key::Return);
    press_text(&app, SharedString::from("7"));
    press(&app, Key::Escape);
    press_text(&app, SharedString::from("7"));
    assert_eq!(
        scales.borrow().as_slice(),
        [150, 200],
        "Escape reverted the typed value"
    );
    // Left: Up walks rows again.
    assert!(ring_on(&app, "settings-couch-scale"));
    press(&app, Key::UpArrow);
    assert!(ring_on(&app, "settings-couch-mode"));
    assert_eq!(scales.borrow().len(), 2, "{:?}", scales.borrow());
}

/// Boot the Profiles pane with a selected system profile whose editor
/// shows the given enum fields, each locally set (so each row has a
/// reset icon after its select).
fn boot_profile_editor(fields: &[&str]) -> AppWindow {
    let app = boot_profile_selected();
    let entries: Vec<ProfileFieldEntry> = fields
        .iter()
        .map(|name| ProfileFieldEntry {
            field_name: SharedString::from(*name),
            label: SharedString::from(*name),
            kind: SharedString::from("enum"),
            options: ModelRc::new(VecModel::from(vec![
                SharedString::from("none"),
                SharedString::from("power_on"),
            ])),
            current_value: SharedString::from("none"),
            is_locally_set: true,
            ..ProfileFieldEntry::default()
        })
        .collect();
    app.global::<Profiles>()
        .set_editor_fields(ModelRc::new(VecModel::from(entries)));
    make_tall(&app);
    app
}

#[test]
fn up_and_down_jump_rows_in_the_profile_editor_and_right_walks_a_row() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_profile_editor(&["on_startup", "on_shutdown"]);
    bind_key_router(&app);

    assert!(
        tab_to(&app, "profiles-field-on_startup"),
        "Tab reaches the first select"
    );
    // Down lands on the next row's control, past this row's reset icon.
    press(&app, Key::DownArrow);
    assert!(
        ring_on(&app, "profiles-field-on_shutdown"),
        "Down jumped to the next row's select"
    );
    // Right walks the row out to its reset icon and stops there; Left
    // comes back.
    press(&app, Key::RightArrow);
    assert!(
        ring_on(&app, "profiles-field-on_shutdown-reset"),
        "Right reached the reset icon"
    );
    press(&app, Key::RightArrow);
    assert!(
        ring_on(&app, "profiles-field-on_shutdown-reset"),
        "Right at the row's end stays"
    );
    press(&app, Key::LeftArrow);
    assert!(
        ring_on(&app, "profiles-field-on_shutdown"),
        "Left came back to the select"
    );
    // Down on the detail's last row stays (the Tab order would wrap to
    // the rail); Up from an icon lands on the previous row's control.
    press(&app, Key::DownArrow);
    assert!(
        ring_on(&app, "profiles-field-on_shutdown"),
        "Down at the detail's end stays"
    );
    press(&app, Key::RightArrow);
    press(&app, Key::UpArrow);
    assert!(
        ring_on(&app, "profiles-field-on_startup"),
        "Up landed on the previous row's select"
    );
    // Left on a row's control leaves for the list.
    press(&app, Key::LeftArrow);
    assert!(
        ring_on(&app, "profiles-row-p-1"),
        "Left from a control went to the list"
    );
}

#[test]
fn up_and_down_jump_rows_in_the_tv_detail() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    app.set_system_profiles(ModelRc::new(VecModel::from(vec![SharedString::from(
        "default",
    )])));
    app.set_selected_tv_index(0);
    make_tall(&app);

    // Into the detail (Power), then Down: the Automation row, whose one
    // stop is its "i", Managed, then the System select, past Managed's
    // "i".
    tabs(&app, SIDEBAR_STOPS + 3);
    press(&app, Key::Return);
    press(&app, Key::DownArrow);
    assert!(
        ring_on(&app, "tv-detail-tv-1-help-automation"),
        "Down reached the Automation row"
    );
    press(&app, Key::DownArrow);
    assert!(
        ring_on(&app, "tv-detail-tv-1-managed"),
        "Down reached Managed"
    );
    press(&app, Key::DownArrow);
    assert!(
        ring_on(&app, "tv-detail-tv-1-system-profile"),
        "Down skipped the \"i\" to the next row"
    );
    // Right walks to the row's pencil; Up from there lands on Managed.
    press(&app, Key::RightArrow);
    assert!(
        ring_on(&app, "tv-detail-tv-1-system-profile-edit"),
        "Right reached the pencil"
    );
    press(&app, Key::UpArrow);
    assert!(
        ring_on(&app, "tv-detail-tv-1-managed"),
        "Up landed on the previous row's control"
    );
}

#[test]
fn the_about_header_is_two_rows() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_active_pane(Pane::About);
    bind_key_router(&app);

    tabs(&app, SIDEBAR_STOPS + 1);
    assert!(ring_on(&app, "about-brand-link"));
    press(&app, Key::DownArrow);
    assert!(
        ring_on(&app, "about-diagnostics-button"),
        "Down skipped the version chip"
    );
    press(&app, Key::RightArrow);
    assert!(ring_on(&app, "about-issue-button"));
    press(&app, Key::UpArrow);
    assert!(
        ring_on(&app, "about-brand-link"),
        "Up came back to the brand"
    );
    press(&app, Key::RightArrow);
    assert!(
        ring_on(&app, "about-version-chip"),
        "Right from the brand is the version chip"
    );
}

#[test]
fn a_slider_has_height_and_takes_a_pointer_click() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_tvs(ModelRc::new(VecModel::from(vec![TvViewModel {
        uuid: SharedString::from("tv-1"),
        name: SharedString::from("TV"),
        connected: true,
        has_backlight: true,
        backlight: 10,
        ..Default::default()
    }])));
    app.set_selected_tv_index(0);
    app.set_active_pane(Pane::Tvs);
    make_tall(&app);
    let backlights = Rc::new(RefCell::new(Vec::new()));
    let sink = backlights.clone();
    app.global::<Daemon>()
        .on_set_backlight(move |_, value| sink.borrow_mut().push(value));

    // A slider sized to nothing draws its track but takes no pointer:
    // the keys still reach it, so only a click tells.
    let slider = ElementHandle::find_by_accessible_label(&app, "Backlight")
        .find(|e| e.accessible_role() == Some(AccessibleRole::Slider))
        .expect("the Backlight slider renders");
    assert!(
        slider.size().height >= 20.0,
        "the slider has its height, not {}",
        slider.size().height
    );
    // And it sits level with its row's label.
    let label = ElementHandle::find_by_accessible_label(&app, "Backlight")
        .find(|e| e.accessible_role() == Some(AccessibleRole::Text))
        .expect("the Backlight label renders");
    let middle = |e: &ElementHandle| e.absolute_position().y + e.size().height / 2.0;
    assert!(
        (middle(&slider) - middle(&label)).abs() < 1.0,
        "the slider's middle ({}) is level with the label's ({})",
        middle(&slider),
        middle(&label)
    );
    slider.mock_single_click(PointerEventButton::Left);
    settle();
    let written = backlights.borrow();
    assert!(
        written.last().is_some_and(|v| (40..=60).contains(v)),
        "a click at the middle moved the value there: {written:?}"
    );
}

#[test]
fn in_couch_mode_a_slider_adjusts_only_once_entered() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    bind_key_router(&app);
    app.global::<Couch>().set_active(true);
    app.set_tvs(ModelRc::new(VecModel::from(vec![TvViewModel {
        uuid: SharedString::from("tv-1"),
        name: SharedString::from("TV"),
        connected: true,
        has_backlight: true,
        backlight: 10,
        ..Default::default()
    }])));
    app.set_selected_tv_index(0);
    app.set_active_pane(Pane::Tvs);
    make_tall(&app);
    let backlights = Rc::new(RefCell::new(Vec::new()));
    let sink = backlights.clone();
    app.global::<Daemon>()
        .on_set_backlight(move |_, value| sink.borrow_mut().push(value));

    // Down the rows to the Backlight slider: Power, Automation, Managed,
    // System, User, the three FROM THE TV rows, Backlight.
    press(&app, Key::DownArrow);
    press(&app, Key::RightArrow);
    press(&app, Key::Return);
    for _ in 0..8 {
        press(&app, Key::DownArrow);
    }
    // Idle: Right walks the row (to the "i"), writing nothing; Left
    // comes back. Return enters: Right adjusts. Escape leaves: Right
    // walks again.
    press(&app, Key::RightArrow);
    assert!(
        backlights.borrow().is_empty(),
        "Right while idle adjusts nothing"
    );
    press(&app, Key::LeftArrow);
    press(&app, Key::Return);
    press(&app, Key::RightArrow);
    assert_eq!(
        backlights.borrow().as_slice(),
        [11],
        "Right once entered adjusts"
    );
    press(&app, Key::Escape);
    press(&app, Key::RightArrow);
    assert_eq!(
        backlights.borrow().as_slice(),
        [11],
        "Right after Escape adjusts nothing"
    );
}

#[test]
fn escape_walks_from_an_icon_to_the_row_to_the_sidebar_and_stops_on_a_desktop() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    app.set_system_profiles(ModelRc::new(VecModel::from(vec![SharedString::from(
        "default",
    )])));
    app.set_selected_tv_index(0);
    make_tall(&app);
    let navigated = record_navigation(&app);
    let closes = counter();
    let sink = closes.clone();
    app.global::<Nav>()
        .on_close(move || *sink.borrow_mut() += 1);

    // Into the detail, down past Automation and Managed to the System
    // row, out to its pencil.
    tabs(&app, SIDEBAR_STOPS + 3);
    press(&app, Key::Return);
    press(&app, Key::DownArrow);
    press(&app, Key::DownArrow);
    press(&app, Key::DownArrow);
    press(&app, Key::RightArrow);
    assert!(ring_on(&app, "tv-detail-tv-1-system-profile-edit"));
    // One level out per Escape: the list row (straight from the icon),
    // the sidebar, and on a desktop nothing more.
    press(&app, Key::Escape);
    assert!(
        ring_on(&app, "tvs-row-tv-1"),
        "Escape from an icon went to the list row"
    );
    press(&app, Key::Escape);
    assert!(
        ring_on(&app, "sidebar-tvs"),
        "Escape from the list went to the sidebar"
    );
    press(&app, Key::Escape);
    assert!(
        ring_on(&app, "sidebar-tvs"),
        "a desktop's Escape on the sidebar stays"
    );
    assert_eq!(*closes.borrow(), 0);
    assert!(navigated.borrow().is_empty());
}

#[test]
fn escape_on_the_sidebar_goes_back_through_a_click_through_or_closes_in_couch_mode() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&[]);
    bind_key_router(&app);
    app.global::<Couch>().set_active(true);
    let closes = counter();
    let sink = closes.clone();
    app.global::<Nav>()
        .on_close(move || *sink.borrow_mut() += 1);
    let backs = counter();
    let sink = backs.clone();
    app.on_nav_back(move || *sink.borrow_mut() += 1);

    // With a click-through to go back from (Rust's history says so),
    // Escape goes back; with none, it closes the window.
    press(&app, Key::Tab);
    app.global::<Nav>().set_click_through_back(true);
    press(&app, Key::Escape);
    assert_eq!(
        (*backs.borrow(), *closes.borrow()),
        (1, 0),
        "Escape went back"
    );
    app.global::<Nav>().set_click_through_back(false);
    press(&app, Key::Escape);
    assert_eq!((*backs.borrow(), *closes.borrow()), (1, 1), "Escape closed");
}

#[test]
fn escape_in_a_tv_edit_cancels_it_or_asks_to_discard_changes() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tv_in_edit_mode();
    bind_key_router(&app);
    let edit = app.global::<EditPane>();
    let cancels = counter();
    let sink = cancels.clone();
    let weak = app.as_weak();
    edit.on_cancel(move || {
        *sink.borrow_mut() += 1;
        if let Some(app) = weak.upgrade() {
            app.global::<EditPane>().set_tv_uuid(SharedString::from(""));
        }
    });
    tab_to_name_field(&app).expect("40 Tabs reach the CONFIG edit form's name field");

    // Changes: Escape asks first, and Escape on the dialog comes back
    // to the field (its text selected, as a tab-in leaves it).
    edit.set_dirty(true);
    press(&app, Key::Escape);
    assert!(
        ring_on(&app, "dialog-cancel"),
        "Escape opened the discard confirm"
    );
    assert_eq!(*cancels.borrow(), 0);
    press(&app, Key::Escape);
    press_text(&app, SharedString::from("y"));
    assert_eq!(
        edit.get_name(),
        "y",
        "the dialog's Escape returned to the field"
    );
    // No changes: Escape cancels at once, and Edit takes focus.
    edit.set_dirty(false);
    press(&app, Key::Escape);
    assert_eq!(*cancels.borrow(), 1, "Escape cancelled the clean edit");
    assert!(
        ring_on(&app, "tv-detail-tv-1-edit-button"),
        "the Edit button took focus"
    );
}

#[test]
fn escape_dismisses_a_help_bubble_before_moving_focus() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    app.set_selected_tv_index(0);
    let powered = counter();
    let sink = powered.clone();
    app.global::<Daemon>()
        .on_power_on(move |_| *sink.borrow_mut() += 1);

    // Into the detail (Power), with a help bubble pinned open as a
    // Menu press would leave it; Escape closes the bubble and
    // leaves focus where it was.
    tabs(&app, SIDEBAR_STOPS + 3);
    press(&app, Key::Return);
    let help = app.global::<Help>();
    help.set_text(SharedString::from("What Power does."));
    help.set_pinned(true);
    assert!(help.get_shown());
    press(&app, Key::Escape);
    assert!(!help.get_shown(), "Escape dismissed the bubble");
    press(&app, Key::Return);
    assert_eq!(*powered.borrow(), 1, "focus stayed on Power");
}

#[test]
fn an_anchor_finds_its_stop_again_by_id_after_the_pane_was_recreated() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    app.set_system_profiles(ModelRc::new(VecModel::from(vec![SharedString::from(
        "default",
    )])));
    app.set_selected_tv_index(0);
    make_tall(&app);

    // On the System row's pencil, as a click-through leaves it; the
    // pane switch destroys the pane, and coming back re-creates it.
    // Down from Power: the Automation row, Managed, then System.
    tabs(&app, SIDEBAR_STOPS + 3);
    press(&app, Key::Return);
    press(&app, Key::DownArrow);
    press(&app, Key::DownArrow);
    press(&app, Key::DownArrow);
    press(&app, Key::RightArrow);
    let nav = app.global::<Nav>();
    assert_eq!(nav.get_focus_id(), "tv-detail-tv-1-system-profile-edit");
    let (seq, id) = (nav.get_focus_seq(), nav.get_focus_id());
    app.set_active_pane(Pane::Profiles);
    settle();
    app.set_active_pane(Pane::Tvs);
    settle();
    // What history back asks for: the count names a dead instance, the
    // id finds the new one.
    nav.invoke_request_anchor(seq, id, 2);
    settle();
    settle();
    assert!(
        ring_on(&app, "tv-detail-tv-1-system-profile-edit"),
        "the re-created pencil took the anchor by id"
    );
}

/// Leave the pane and come back, as a click-through and history back
/// do, then ask for the stop that had focus the way history back does.
/// The count names an instance the pane switch destroyed, so only a
/// stop that reported an id is found again.
fn anchor_survives_its_panes_recreation(app: &AppWindow, pane: Pane, other: Pane, id: &str) {
    let nav = app.global::<Nav>();
    assert_eq!(nav.get_focus_id(), id, "the stop reports its id");
    let seq = nav.get_focus_seq();
    app.set_active_pane(other);
    settle();
    app.set_active_pane(pane);
    settle();
    nav.invoke_request_anchor(seq, SharedString::from(id), 2);
    settle();
    settle();
    assert!(ring_on(app, id), "{id} took the anchor by id");
}

/// The other click-throughs carry an id as the System pencil does: the
/// User row's pencil, and a profile's "used by" link.
#[test]
fn every_click_through_stop_is_found_again_by_id() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    app.set_user_profiles(ModelRc::new(VecModel::from(vec![SharedString::from(
        "default",
    )])));
    app.set_selected_tv_index(0);
    make_tall(&app);
    assert!(
        tab_to(&app, "tv-detail-tv-1-user-profile-edit"),
        "Tab reaches the User row's pencil"
    );
    anchor_survives_its_panes_recreation(
        &app,
        Pane::Tvs,
        Pane::Profiles,
        "tv-detail-tv-1-user-profile-edit",
    );

    // A profile used by one TV, selected, with focus on the link.
    let profiles = app.global::<Profiles>();
    let row = ProfileRow {
        uuid: SharedString::from("p-1"),
        name: SharedString::from("Gaming"),
        display_name: SharedString::from("Gaming"),
        referenced_by: ModelRc::new(VecModel::from(vec![ProfileTvRef {
            uuid: SharedString::from("tv-1"),
            name: SharedString::from("Test TV"),
            eligible: true,
            automation: SharedString::from("automated"),
        }])),
        ..ProfileRow::default()
    };
    profiles.set_system(ModelRc::new(VecModel::from(vec![row.clone()])));
    profiles.set_selected_kind(ProfileKind::System);
    profiles.set_selected_uuid(SharedString::from("p-1"));
    profiles.set_selected_row(row);
    app.set_active_pane(Pane::Profiles);
    settle();
    assert!(
        tab_to(&app, "profiles-usedby-tv-1"),
        "Tab reaches the \"used by\" link"
    );
    anchor_survives_its_panes_recreation(&app, Pane::Profiles, Pane::Tvs, "profiles-usedby-tv-1");
}

#[test]
fn a_pane_scrolls_to_keep_a_margin_around_the_focused_stop() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tv_in_edit_mode();
    bind_key_router(&app);
    let window_height = app.window().size().height as f32 / app.window().scale_factor();

    // The edit form's name field sits below the fold at the default
    // window size; focusing it scrolls it into view with room to
    // spare below (its neighbor row shows), not flush with the edge.
    tab_to_name_field(&app).expect("40 Tabs reach the CONFIG edit form's name field");
    let field = find_by_accessible_id(&app, "tv-edit-name").expect("the name field renders");
    let bottom = field.absolute_position().y + field.size().height;
    assert!(
        bottom <= window_height - 40.0,
        "the field's bottom at {bottom} sits within 40px of the window's {window_height}"
    );
    assert!(
        field.absolute_position().y >= 40.0,
        "and it isn't flush with the top either"
    );
}

/// Walking one TV's detail by keys scrolls that detail alone. Every TV
/// has a detail at the same place, one of them shown: another's is at
/// its top when it is next shown.
#[test]
fn walking_a_detail_by_keys_scrolls_no_other_tvs() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1", "tv-2"]);
    bind_key_router(&app);
    // Short enough that a detail scrolls.
    app.window().set_size(slint::LogicalSize::new(900.0, 420.0));
    // Where a TV's Power row is once that TV is the one shown, if the
    // row is in view at all.
    let power_of = |index: i32| {
        app.set_selected_tv_index(index);
        settle();
        find_by_accessible_id(&app, &format!("tv-detail-tv-{}-power", index + 1))
            .map(|power| power.absolute_position().y)
    };
    let (first_at, second_at) = (power_of(0), power_of(1));
    assert!(first_at.is_some() && second_at.is_some());
    app.set_selected_tv_index(0);
    settle();
    assert!(tab_to(&app, "tv-detail-tv-1-power"));
    for _ in 0..12 {
        press(&app, Key::DownArrow);
    }
    assert_ne!(
        power_of(0),
        first_at,
        "the walk scrolled the detail it was in"
    );
    assert_eq!(power_of(1), second_at);
}

/// Boot the TVs pane with one TV selected and a system profile, tall,
/// and walk into the detail's Managed row.
fn boot_on_managed_row() -> AppWindow {
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    app.set_system_profiles(ModelRc::new(VecModel::from(vec![SharedString::from(
        "default",
    )])));
    app.set_selected_tv_index(0);
    make_tall(&app);
    // Down from Power, past the Automation row, whose one stop is its
    // help.
    tabs(&app, SIDEBAR_STOPS + 3);
    press(&app, Key::Return);
    press(&app, Key::DownArrow);
    press(&app, Key::DownArrow);
    assert!(ring_on(&app, "tv-detail-tv-1-managed"));
    app
}

#[test]
fn return_on_an_i_pins_its_help_until_focus_leaves_the_row() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_on_managed_row();
    let help = app.global::<Help>();

    // Right to the row's "i", a ringed stop; Return pins its help.
    press(&app, Key::RightArrow);
    assert!(
        ring_on(&app, "tv-detail-tv-1-help-managed"),
        "the \"i\" is a ringed stop"
    );
    press(&app, Key::Return);
    assert!(
        help.get_shown() && help.get_pinned(),
        "Return pinned the help"
    );
    // Left, back to the switch on the same row: still shown. Down, to
    // the next row: closed.
    press(&app, Key::LeftArrow);
    assert!(help.get_shown(), "help stays while focus is on its row");
    press(&app, Key::DownArrow);
    assert!(!help.get_shown(), "leaving the row closed it");
    // Return twice on the "i": pinned, then closed again; Escape closes too.
    press(&app, Key::UpArrow);
    press(&app, Key::RightArrow);
    press(&app, Key::Return);
    press(&app, Key::Return);
    assert!(!help.get_shown(), "a second Return closes");
    press(&app, Key::Return);
    press(&app, Key::Escape);
    assert!(!help.get_shown(), "Escape closes");
    assert!(
        ring_on(&app, "tv-detail-tv-1-help-managed"),
        "and leaves focus on the \"i\""
    );
}

#[test]
fn menu_toggles_the_focused_rows_help_without_moving_focus() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_on_managed_row();
    let help = app.global::<Help>();

    press(&app, Key::Menu);
    assert!(
        help.get_shown() && help.get_pinned(),
        "Menu pinned the row's help"
    );
    assert!(
        ring_on(&app, "tv-detail-tv-1-managed"),
        "focus stayed on the switch"
    );
    press(&app, Key::Menu);
    assert!(!help.get_shown(), "Menu again closed it");
    // A row without help, like the Power row, above the Automation row:
    // nothing opens.
    press(&app, Key::UpArrow);
    press(&app, Key::UpArrow);
    press(&app, Key::Menu);
    assert!(!help.get_shown());
}

#[test]
fn menu_on_a_profile_field_row_opens_its_sections_help() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_profile_editor(&["on_startup"]);
    bind_key_router(&app);
    let help = app.global::<Help>();

    assert!(tab_to(&app, "profiles-field-on_startup"));
    press(&app, Key::Menu);
    assert!(
        help.get_shown(),
        "the FIELDS section's help opened for its row"
    );
    press(&app, Key::UpArrow);
    assert!(!help.get_shown(), "and closed when focus left the row");
}

#[test]
fn menu_in_a_text_field_opens_no_context_menu_and_keeps_typing() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tv_in_edit_mode();
    bind_key_router(&app);
    let edit = app.global::<EditPane>();
    tab_to_name_field(&app).expect("40 Tabs reach the CONFIG edit form's name field");

    // The name row has no help: Menu does nothing visible, and the
    // field keeps its focus and takes the next character.
    let seen = key_seen(&app);
    press(&app, Key::Menu);
    assert_eq!(key_seen(&app), seen + 1, "the shell saw the Menu key");
    assert!(!app.global::<Help>().get_shown());
    press_text(&app, SharedString::from("y"));
    assert_eq!(edit.get_name(), "xy", "typing continued in the field");
}

#[test]
fn an_icon_button_shows_its_tip_after_focus_lingers() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_on_managed_row();
    let help = app.global::<Help>();

    // Down to the System row, Right to its pencil: no tip at once, the
    // tip after the hover delay, gone when focus moves on.
    press(&app, Key::DownArrow);
    press(&app, Key::RightArrow);
    assert!(ring_on(&app, "tv-detail-tv-1-system-profile-edit"));
    assert!(!help.get_shown(), "no tip the moment focus lands");
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(800));
    settle();
    assert!(help.get_shown(), "the tip shows once focus lingers");
    assert_eq!(help.get_text(), "Edit system profile");
    press(&app, Key::LeftArrow);
    assert!(!help.get_shown(), "focus moving on hides it");
}

#[test]
fn a_clicked_profile_hands_focus_to_duplicate_without_its_tip() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_active_pane(Pane::Profiles);
    let profiles = app.global::<Profiles>();
    let help = app.global::<Help>();
    let row = ProfileRow {
        uuid: SharedString::from("p-1"),
        name: SharedString::from("Gaming"),
        display_name: SharedString::from("Gaming"),
        ..ProfileRow::default()
    };
    profiles.set_system(ModelRc::new(VecModel::from(vec![row.clone()])));
    let weak = app.as_weak();
    profiles.on_select(move |kind, uuid| {
        if let Some(app) = weak.upgrade() {
            let profiles = app.global::<Profiles>();
            profiles.set_selected_kind(kind);
            profiles.set_selected_uuid(uuid);
            profiles.set_selected_row(row.clone());
        }
    });

    // A click hands focus to the detail's Duplicate, but focus a mouse
    // user can't see opens no tip, however long it lingers.
    find_by_accessible_id(&app, "profiles-row-p-1")
        .expect("the profile row renders")
        .mock_single_click(PointerEventButton::Left);
    settle();
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(800));
    settle();
    assert!(!help.get_shown(), "no tip for focus the click placed");
    // Once focus shows, the focused Duplicate's tip follows.
    app.global::<Nav>().set_focus_visible(true);
    settle();
    assert!(ring_on(&app, "profiles-duplicate-button"));
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(800));
    settle();
    assert!(help.get_shown(), "the tip shows with the ring");
    assert_eq!(help.get_text(), "Duplicate profile");
}

#[test]
fn escape_in_the_wizard_mirrors_its_footer() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_active_pane(Pane::Tvs);
    bind_key_router(&app);
    let wizard = app.global::<PairingWizard>();
    wizard.set_active(true);
    wizard.set_step(1);
    let cancels = counter();
    let sink = cancels.clone();
    wizard.on_cancel(move || *sink.borrow_mut() += 1);
    let backs = counter();
    let sink = backs.clone();
    wizard.on_step_back(move || *sink.borrow_mut() += 1);

    // Discovery has no Back: Escape cancels. Configure has: Escape
    // goes back. The last step has neither.
    press(&app, Key::Tab);
    press(&app, Key::Escape);
    assert_eq!((*cancels.borrow(), *backs.borrow()), (1, 0));
    wizard.set_step(2);
    press(&app, Key::Escape);
    assert_eq!((*cancels.borrow(), *backs.borrow()), (1, 1));
    wizard.set_step(4);
    press(&app, Key::Escape);
    assert_eq!(
        (*cancels.borrow(), *backs.borrow()),
        (1, 1),
        "the last step takes no Escape"
    );
}

#[test]
fn return_on_the_about_brand_opens_the_website() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_active_pane(Pane::About);
    let opened = counter();
    let sink = opened.clone();
    app.on_view_source_clicked(move || *sink.borrow_mut() += 1);

    tabs(&app, SIDEBAR_STOPS + 1);
    press(&app, Key::Return);
    assert_eq!(*opened.borrow(), 1);
}

/// Two TVs with an edit open on the first, which is selected, and a
/// `cancel` that ends the edit as Rust's does. Returns the count of
/// cancels.
fn boot_two_tvs_editing_the_first(dirty: bool) -> (AppWindow, Rc<RefCell<usize>>) {
    let app = boot_tvs(&["tv-1", "tv-2"]);
    bind_key_router(&app);
    let cancels = edit_the_first_tv(&app, dirty);
    (app, cancels)
}

/// Open an edit on the first TV, selected, with a `cancel` that ends the
/// edit as Rust's does. Returns the count of cancels.
fn edit_the_first_tv(app: &AppWindow, dirty: bool) -> Rc<RefCell<usize>> {
    app.set_selected_tv_index(0);
    let edit = app.global::<EditPane>();
    let cancels = counter();
    let sink = cancels.clone();
    let weak = app.as_weak();
    edit.on_cancel(move || {
        *sink.borrow_mut() += 1;
        if let Some(app) = weak.upgrade() {
            let edit = app.global::<EditPane>();
            edit.set_tv_uuid(SharedString::default());
            edit.set_dirty(false);
        }
    });
    edit.set_name(SharedString::from("TV tv-1"));
    edit.set_tv_uuid(SharedString::from("tv-1"));
    edit.set_dirty(dirty);
    settle();
    cancels
}

/// A way the selection moves, by name.
type SelectionMove = (&'static str, fn(&AppWindow));

/// Each way the selection leaves the edited TV.
fn selection_moves() -> Vec<SelectionMove> {
    vec![
        ("Down on the list", |app| {
            assert!(tab_to(app, "tvs-row-tv-1"), "Tab reaches the edited row");
            press(app, Key::DownArrow);
        }),
        ("a click on the other row", |app| {
            find_by_accessible_id(app, "tvs-row-tv-2")
                .expect("the other TV's row renders")
                .mock_single_click(PointerEventButton::Left);
            settle();
        }),
        ("the index set from Rust", |app| {
            app.set_selected_tv_index(1);
            settle();
        }),
        ("the selection cleared from Rust", |app| {
            app.set_selected_tv_index(-1);
            settle();
        }),
    ]
}

#[test]
fn selecting_another_tv_cancels_a_clean_edit() {
    i_slint_backend_testing::init_no_event_loop();
    for (how, select) in selection_moves() {
        let (app, cancels) = boot_two_tvs_editing_the_first(false);
        select(&app);
        assert_eq!(*cancels.borrow(), 1, "{how} cancels the clean edit");
        assert!(
            app.global::<EditPane>().get_tv_uuid().is_empty(),
            "{how}: no edit is left open behind the selection"
        );
        assert_ne!(app.get_selected_tv_index(), 0, "{how}: the selection moved");
        assert!(
            !app.global::<EditPane>().get_leaving(),
            "{how}: nothing to ask about"
        );
    }
}

#[test]
fn selecting_another_tv_with_changes_asks_and_declining_keeps_the_edit() {
    i_slint_backend_testing::init_no_event_loop();
    for (how, select) in selection_moves() {
        let (app, cancels) = boot_two_tvs_editing_the_first(true);
        let edit = app.global::<EditPane>();
        select(&app);
        assert!(edit.get_leaving(), "{how} asks before discarding");
        assert_eq!(*cancels.borrow(), 0, "{how}: nothing is discarded yet");
        assert_eq!(
            app.get_selected_tv_index(),
            0,
            "{how}: the selection is back on the edited TV"
        );

        // Declining keeps the edit, on its TV, with focus on that TV's
        // row: not on the row that asked, which would select it again.
        app.global::<Nav>().set_focus_visible(true);
        settle();
        assert!(ring_on(&app, "dialog-cancel"), "{how}: Cancel has focus");
        // A landing asked for meanwhile (a click-through's, the list's)
        // leaves the focus with the question.
        for column in [2, 1] {
            app.global::<Nav>().invoke_request_column(column);
            settle();
            assert!(
                ring_on(&app, "dialog-cancel"),
                "{how}: a request for column {column} leaves the confirm its focus"
            );
        }
        press(&app, Key::Escape);
        assert!(!edit.get_leaving(), "{how}: the question is answered");
        assert_eq!(*cancels.borrow(), 0, "{how}: declining discards nothing");
        assert_eq!(edit.get_tv_uuid(), "tv-1", "{how}: the edit stays open");
        assert!(edit.get_dirty(), "{how}: with its changes");
        assert_eq!(app.get_selected_tv_index(), 0, "{how}: on its TV");
        assert!(
            ring_on(&app, "tvs-row-tv-1"),
            "{how}: focus is on the edited TV's row"
        );
    }
}

#[test]
fn discarding_an_edits_changes_selects_the_tv_asked_for() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, cancels) = boot_two_tvs_editing_the_first(true);
    let edit = app.global::<EditPane>();
    assert!(tab_to(&app, "tvs-row-tv-1"), "Tab reaches the edited row");
    press(&app, Key::DownArrow);
    assert!(ring_on(&app, "dialog-cancel"), "Down asks first");
    press(&app, Key::RightArrow);
    press(&app, Key::Return);
    assert_eq!(*cancels.borrow(), 1, "Discard cancels the edit");
    assert!(edit.get_tv_uuid().is_empty());
    assert_eq!(
        app.get_selected_tv_index(),
        1,
        "and selects the TV asked for"
    );
    assert!(ring_on(&app, "tvs-row-tv-2"), "with focus on its row");
    // Nothing is left to ask about: the list steps freely again.
    press(&app, Key::UpArrow);
    assert_eq!(app.get_selected_tv_index(), 0);
    assert!(ring_on(&app, "tvs-row-tv-1"));
    assert_eq!(*cancels.borrow(), 1);
}

/// [`boot_two_tvs_editing_the_first`] under the shell's own navigation:
/// its history, with Settings one step behind the TVs pane, and the
/// profile click-through a TV's pencil takes.
fn boot_editing_with_navigation(dirty: bool) -> (AppWindow, Rc<RefCell<usize>>) {
    let app = boot_tvs(&["tv-1", "tv-2"]);
    bind_key_router(&app);
    let nav = wire_history(&app, |_, _, _| {});
    let weak = app.as_weak();
    app.global::<Profiles>()
        .on_open_profile_by_uuid(move |kind, uuid| {
            if let Some(app) = weak.upgrade() {
                (nav.go_profile)(&app, kind, uuid);
            }
        });
    app.invoke_navigate(Pane::Settings);
    app.invoke_navigate(Pane::Tvs);
    settle();
    let cancels = edit_the_first_tv(&app, dirty);
    (app, cancels)
}

/// A way out of the TVs pane, by name, with the pane it asks for.
type PaneMove = (&'static str, fn(&AppWindow), Pane);

/// Each way the pane changes under an edit.
fn pane_moves() -> Vec<PaneMove> {
    vec![
        (
            "a click on a sidebar item",
            |app| {
                find_by_accessible_id(app, "sidebar-profiles")
                    .expect("the sidebar's Profiles item renders")
                    .mock_single_click(PointerEventButton::Left);
                settle();
            },
            Pane::Profiles,
        ),
        (
            "Down along the sidebar",
            |app| {
                assert!(tab_to(app, "sidebar-tvs"), "Tab reaches the active item");
                press(app, Key::DownArrow);
            },
            Pane::Profiles,
        ),
        (
            "couch mode's Tab",
            |app| {
                app.global::<Couch>().set_active(true);
                press(app, Key::Tab);
            },
            Pane::Profiles,
        ),
        (
            "a profile's pencil",
            |app| {
                app.global::<Profiles>()
                    .invoke_open_profile_by_uuid(ProfileKind::System, "profile-1".into());
                settle();
            },
            Pane::Profiles,
        ),
        (
            "a history step",
            |app| {
                app.invoke_nav_back();
                settle();
            },
            Pane::Settings,
        ),
        (
            "the pane set from Rust",
            |app| {
                app.set_active_pane(Pane::About);
                settle();
            },
            Pane::About,
        ),
    ]
}

#[test]
fn leaving_the_tvs_pane_cancels_a_clean_edit() {
    i_slint_backend_testing::init_no_event_loop();
    for (how, leave, asked) in pane_moves() {
        let (app, cancels) = boot_editing_with_navigation(false);
        leave(&app);
        assert_eq!(*cancels.borrow(), 1, "{how} cancels the clean edit");
        assert!(
            app.global::<EditPane>().get_tv_uuid().is_empty(),
            "{how}: no edit is left open behind the pane"
        );
        assert!(app.get_active_pane() == asked, "{how}: the pane changed");
        assert!(
            !app.global::<EditPane>().get_leaving(),
            "{how}: nothing to ask about"
        );
    }
}

#[test]
fn leaving_the_tvs_pane_with_changes_asks_and_declining_keeps_the_edit() {
    i_slint_backend_testing::init_no_event_loop();
    for (how, leave, _) in pane_moves() {
        let (app, cancels) = boot_editing_with_navigation(true);
        let edit = app.global::<EditPane>();
        leave(&app);
        assert!(edit.get_leaving(), "{how} asks before discarding");
        assert_eq!(*cancels.borrow(), 0, "{how}: nothing is discarded yet");
        assert!(
            app.get_active_pane() == Pane::Tvs,
            "{how}: the TVs pane still shows"
        );
        assert_eq!(app.get_selected_tv_index(), 0, "{how}: on the edited TV");
        app.global::<Nav>().set_focus_visible(true);
        settle();
        assert!(ring_on(&app, "dialog-cancel"), "{how}: Cancel has focus");

        // Declining keeps the edit, with focus on the edited TV's row:
        // not on the sidebar item that asked, which would ask again.
        press(&app, Key::Escape);
        assert!(!edit.get_leaving(), "{how}: the question is answered");
        assert_eq!(*cancels.borrow(), 0, "{how}: declining discards nothing");
        assert_eq!(edit.get_tv_uuid(), "tv-1", "{how}: the edit stays open");
        assert!(edit.get_dirty(), "{how}: with its changes");
        assert!(app.get_active_pane() == Pane::Tvs, "{how}: on its pane");
        assert!(
            ring_on(&app, "tvs-row-tv-1"),
            "{how}: focus is on the edited TV's row"
        );

        // The move held back left the history where it was: one step
        // back is still Settings.
        edit.set_dirty(false);
        app.invoke_nav_back();
        settle();
        assert!(
            app.get_active_pane() == Pane::Settings,
            "{how}: the history didn't move with the question"
        );
        assert_eq!(*cancels.borrow(), 1, "{how}: the clean edit ends there");
    }
}

#[test]
fn discarding_an_edits_changes_goes_to_the_pane_asked_for() {
    i_slint_backend_testing::init_no_event_loop();
    for (how, leave, asked) in pane_moves() {
        let (app, cancels) = boot_editing_with_navigation(true);
        let edit = app.global::<EditPane>();
        leave(&app);
        app.global::<Nav>().set_focus_visible(true);
        settle();
        assert!(ring_on(&app, "dialog-cancel"), "{how} asks first");
        press(&app, Key::RightArrow);
        press(&app, Key::Return);
        assert_eq!(*cancels.borrow(), 1, "{how}: Discard cancels the edit");
        assert!(edit.get_tv_uuid().is_empty(), "{how}: the edit is closed");
        assert!(!edit.get_leaving(), "{how}: the question is answered");
        assert!(
            app.get_active_pane() == asked,
            "{how}: the pane asked for shows"
        );
        // A click-through lands in its detail, which this bare Profiles
        // pane doesn't have; every other move lands on the sidebar item
        // of the pane it reached.
        if how != "a profile's pencil" {
            let item = match asked {
                Pane::Profiles => "sidebar-profiles",
                Pane::Settings => "sidebar-settings",
                _ => "sidebar-about",
            };
            assert!(ring_on(&app, item), "{how}: focus is on {item}");
        }
    }
}

/// Which entries sit one step either side of the edited TV's.
#[derive(Clone, Copy, PartialEq)]
enum Neighbors {
    /// Settings behind and Profiles ahead.
    Panes,
    /// The other TV's entry on the TVs pane, both ways.
    OtherTv,
}

/// Two TVs with an edit open on the first, in the middle of the shell's
/// own history: a step back and a step forward each have an entry to
/// show. Returns the history's handles and the count of cancels.
fn boot_editing_mid_history(
    neighbors: Neighbors,
    dirty: bool,
) -> (AppWindow, NavHandles, Rc<RefCell<usize>>) {
    let app = boot_tvs(&["tv-1", "tv-2"]);
    bind_key_router(&app);
    let nav = wire_history(&app, |_, _, _| {});
    match neighbors {
        Neighbors::Panes => {
            app.set_selected_tv_index(0);
            app.invoke_navigate(Pane::Settings);
            app.invoke_navigate(Pane::Tvs);
            app.invoke_navigate(Pane::Profiles);
        }
        Neighbors::OtherTv => {
            app.set_selected_tv_index(1);
            (nav.go_tv)(&app, "tv-1".into());
            (nav.go_tv)(&app, "tv-2".into());
        }
    }
    settle();
    app.invoke_nav_back();
    settle();
    assert!(app.get_active_pane() == Pane::Tvs);
    assert_eq!(app.get_selected_tv_index(), 0);
    let cancels = edit_the_first_tv(&app, dirty);
    (app, nav, cancels)
}

/// A way a history step is asked for, by name: the window, the
/// history's handles and whether the step goes forward.
type HistoryStep = (&'static str, fn(&AppWindow, &NavHandles, bool));

/// Each way a user steps the history.
fn history_steps() -> Vec<HistoryStep> {
    vec![
        ("Alt and an arrow", |app, _, forward| {
            assert!(tab_to(app, "tvs-row-tv-1"), "Tab reaches the edited row");
            press_alt(
                app,
                if forward {
                    Key::RightArrow
                } else {
                    Key::LeftArrow
                },
            );
        }),
        ("a mouse button", mouse_step),
    ]
}

/// One click of the mouse's back or forward button, as the window takes
/// it: the winit hook (`lib.rs`'s `on_winit_window_event`) steps the
/// history on the press and lets the event go on, so Slint dispatches the
/// press after the step and runs the change handlers the step set off as
/// it does; the release comes on a later turn of the loop. The pointer
/// rests in the pane's top right corner, where no control is, under a
/// dialog's scrim while one stands. Each event is followed by a
/// [`settle`], the second running the shell's anchor fallback the step's
/// landing may have set off, so focus is where the step leaves it.
fn mouse_step(app: &AppWindow, nav: &NavHandles, forward: bool) {
    let window = app.window();
    let size = window.size().to_logical(window.scale_factor());
    let position = slint::LogicalPosition::new(size.width - 1.0, 1.0);
    let button = if forward {
        PointerEventButton::Forward
    } else {
        PointerEventButton::Back
    };
    if forward {
        (nav.forward)(app);
    } else {
        (nav.back)(app);
    }
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    settle();
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
    settle();
}

/// Every history step under an edit: each way of asking, each
/// direction, each kind of entry it would show.
fn each_history_step(mut check: impl FnMut(&str, Neighbors, bool, &HistoryStep)) {
    for step in history_steps() {
        for neighbors in [Neighbors::Panes, Neighbors::OtherTv] {
            for forward in [false, true] {
                let how = format!(
                    "{} {} to {}",
                    step.0,
                    if forward { "forward" } else { "back" },
                    match neighbors {
                        Neighbors::Panes => "another pane",
                        Neighbors::OtherTv => "another TV's entry",
                    }
                );
                check(&how, neighbors, forward, &step);
            }
        }
    }
}

/// The position one step from `from`.
fn stepped(from: NavPosition, forward: bool) -> NavPosition {
    NavPosition {
        cursor: if forward {
            from.cursor + 1
        } else {
            from.cursor - 1
        },
        entries: from.entries,
    }
}

/// Whether the window shows what a step from the edited TV's entry
/// leads to.
fn shows_the_step(app: &AppWindow, neighbors: Neighbors, forward: bool) -> bool {
    match (neighbors, forward) {
        (Neighbors::Panes, false) => app.get_active_pane() == Pane::Settings,
        (Neighbors::Panes, true) => app.get_active_pane() == Pane::Profiles,
        (Neighbors::OtherTv, _) => {
            app.get_active_pane() == Pane::Tvs && app.get_selected_tv_index() == 1
        }
    }
}

#[test]
fn a_history_step_cancels_a_clean_edit_and_goes() {
    i_slint_backend_testing::init_no_event_loop();
    each_history_step(|how, neighbors, forward, step| {
        let (app, nav, cancels) = boot_editing_mid_history(neighbors, false);
        let before = (nav.position)();
        (step.1)(&app, &nav, forward);
        assert_eq!(*cancels.borrow(), 1, "{how} cancels the clean edit");
        assert!(
            app.global::<EditPane>().get_tv_uuid().is_empty(),
            "{how}: no edit is left open behind the step"
        );
        assert!(
            !app.global::<EditPane>().get_leaving(),
            "{how}: nothing to ask about"
        );
        assert!(
            shows_the_step(&app, neighbors, forward),
            "{how}: the entry shows"
        );
        assert_eq!(
            (nav.position)(),
            stepped(before, forward),
            "{how}: the history moved one step"
        );
    });
}

#[test]
fn a_history_step_with_changes_asks_and_declining_keeps_the_history() {
    i_slint_backend_testing::init_no_event_loop();
    each_history_step(|how, neighbors, forward, step| {
        let (app, nav, cancels) = boot_editing_mid_history(neighbors, true);
        let edit = app.global::<EditPane>();
        let before = (nav.position)();
        (step.1)(&app, &nav, forward);
        assert!(edit.get_leaving(), "{how} asks before discarding");
        assert_eq!(*cancels.borrow(), 0, "{how}: nothing is discarded yet");
        assert!(
            app.get_active_pane() == Pane::Tvs,
            "{how}: the TVs pane still shows"
        );
        assert_eq!(app.get_selected_tv_index(), 0, "{how}: on the edited TV");
        assert_eq!(
            (nav.position)(),
            before,
            "{how}: the history waits for the answer"
        );
        app.global::<Nav>().set_focus_visible(true);
        settle();
        assert!(ring_on(&app, "dialog-cancel"), "{how}: Cancel has focus");

        press(&app, Key::Escape);
        assert!(!edit.get_leaving(), "{how}: the question is answered");
        assert_eq!(*cancels.borrow(), 0, "{how}: declining discards nothing");
        assert_eq!(edit.get_tv_uuid(), "tv-1", "{how}: the edit stays open");
        assert!(edit.get_dirty(), "{how}: with its changes");
        assert!(app.get_active_pane() == Pane::Tvs, "{how}: on its pane");
        assert_eq!(app.get_selected_tv_index(), 0, "{how}: on its TV");
        assert_eq!(
            (nav.position)(),
            before,
            "{how}: the history is where it was"
        );
        assert!(
            ring_on(&app, "tvs-row-tv-1"),
            "{how}: focus is on the edited TV's row"
        );

        // Asked again of a draft with nothing to lose, the step goes.
        edit.set_dirty(false);
        (step.1)(&app, &nav, forward);
        assert_eq!(*cancels.borrow(), 1, "{how}: the clean edit ends there");
        assert!(
            shows_the_step(&app, neighbors, forward),
            "{how}: the step leads where it did"
        );
        assert_eq!((nav.position)(), stepped(before, forward));
    });
}

#[test]
fn discarding_an_edits_changes_takes_the_history_step_asked_for() {
    i_slint_backend_testing::init_no_event_loop();
    each_history_step(|how, neighbors, forward, step| {
        let (app, nav, cancels) = boot_editing_mid_history(neighbors, true);
        let edit = app.global::<EditPane>();
        let before = (nav.position)();
        (step.1)(&app, &nav, forward);
        app.global::<Nav>().set_focus_visible(true);
        settle();
        assert!(ring_on(&app, "dialog-cancel"), "{how} asks first");
        press(&app, Key::RightArrow);
        press(&app, Key::Return);
        assert_eq!(*cancels.borrow(), 1, "{how}: Discard cancels the edit");
        assert!(edit.get_tv_uuid().is_empty(), "{how}: the edit is closed");
        assert!(!edit.get_leaving(), "{how}: the question is answered");
        assert!(
            shows_the_step(&app, neighbors, forward),
            "{how}: the entry asked for shows"
        );
        assert_eq!(
            (nav.position)(),
            stepped(before, forward),
            "{how}: the history moved the one step"
        );
    });
}

/// Discard for a history step leaves the TVs pane from where the step
/// was asked, not from the dialog's Discard, which is hidden by then:
/// stepping back to the pane lands on the edited TV's row, and the next
/// key walks on from there.
#[test]
fn coming_back_to_a_page_left_by_a_discarded_step_lands_where_the_step_was_asked() {
    i_slint_backend_testing::init_no_event_loop();
    for by_keys in [true, false] {
        let (app, nav, _) = boot_editing_mid_history(Neighbors::Panes, true);
        let step = |forward: bool| {
            if by_keys {
                press_alt(
                    &app,
                    if forward {
                        Key::RightArrow
                    } else {
                        Key::LeftArrow
                    },
                );
            } else {
                mouse_step(&app, &nav, forward);
            }
        };
        assert!(tab_to(&app, "tvs-row-tv-1"), "Tab reaches the edited row");
        step(false);
        assert!(ring_on(&app, "dialog-cancel"), "the step asks first");
        press(&app, Key::RightArrow);
        press(&app, Key::Return);
        settle();
        assert!(
            app.get_active_pane() == Pane::Settings,
            "Discard took the step"
        );

        step(true);
        settle();
        assert!(app.get_active_pane() == Pane::Tvs);
        assert_eq!(
            app.global::<Nav>().get_focus_id(),
            "tvs-row-tv-1",
            "keys {by_keys}: back on the row the step was asked from"
        );
        let seen = key_seen(&app);
        press(&app, Key::DownArrow);
        assert!(
            !recover_if_unhandled(&app, seen),
            "keys {by_keys}: the next key had a stop to take it"
        );
        assert!(
            ring_on(&app, "tvs-row-tv-2"),
            "keys {by_keys}: Down walked the list"
        );
    }
}

/// The discard question raised by a history step, with a sidebar item
/// clicked while it stands (the dialog's scrim covers the pane, not the
/// sidebar): the click asks for that item's pane in the step's place,
/// and the dialog keeps the keys, so none acts behind it.
#[test]
fn a_sidebar_click_while_the_discard_question_stands_leaves_it_the_keys() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, _, cancels) = boot_editing_mid_history(Neighbors::Panes, true);
    let pairs = counter();
    let sink = pairs.clone();
    app.global::<Daemon>()
        .on_request_pair(move || *sink.borrow_mut() += 1);
    assert!(tab_to(&app, "tvs-row-tv-1"), "Tab reaches the edited row");
    press_alt(&app, Key::LeftArrow);
    find_by_accessible_id(&app, "sidebar-settings")
        .expect("the sidebar's Settings item renders")
        .mock_single_click(PointerEventButton::Left);
    settle();
    let edit = app.global::<EditPane>();
    assert!(edit.get_leaving(), "the question still stands");
    assert!(app.get_active_pane() == Pane::Tvs);
    app.global::<Nav>().set_focus_visible(true);
    settle();
    assert!(
        ring_on(&app, "dialog-cancel"),
        "the dialog took the keys back"
    );
    for key in [
        Key::Tab,
        Key::Tab,
        Key::DownArrow,
        Key::UpArrow,
        Key::LeftArrow,
    ] {
        press(&app, key);
        assert!(
            app.global::<Nav>().get_focus_id().starts_with("dialog-"),
            "the keys stay in the dialog"
        );
    }
    press(&app, Key::Return);
    assert!(!edit.get_leaving(), "Return on Cancel answers the question");
    assert_eq!(*cancels.borrow(), 0, "declining discards nothing");
    assert_eq!(*pairs.borrow(), 0, "nothing behind the dialog acted");
    assert!(app.get_active_pane() == Pane::Tvs);
    assert!(ring_on(&app, "tvs-row-tv-1"), "back on the edited TV's row");
}

/// Discard for a sidebar item clicked while the question stood goes to
/// its pane and lands on the item, as for a move asked from the sidebar
/// in the first place, whatever raised the question.
#[test]
fn discard_for_a_sidebar_click_while_the_question_stood_lands_on_the_item() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, _, cancels) = boot_editing_mid_history(Neighbors::Panes, true);
    let click = |id: &str| {
        find_by_accessible_id(&app, id)
            .expect("the control clicked renders")
            .mock_single_click(PointerEventButton::Left);
        settle();
    };
    assert!(tab_to(&app, "tvs-row-tv-1"), "Tab reaches the edited row");
    press_alt(&app, Key::LeftArrow);
    click("sidebar-about");
    click("dialog-confirm");
    settle();
    assert_eq!(*cancels.borrow(), 1, "Discard cancels the edit");
    assert!(
        app.get_active_pane() == Pane::About,
        "the pane clicked shows"
    );
    assert_eq!(
        app.global::<Nav>().get_focus_id(),
        "sidebar-about",
        "focus is on its item"
    );
}

/// Each way a user steps the history with focus in a dialog: Alt and an
/// arrow, which the dialog leaves to the shell, and the mouse's buttons.
fn history_steps_in_a_dialog() -> Vec<HistoryStep> {
    vec![
        ("Alt and an arrow", |app, _, forward| {
            press_alt(
                app,
                if forward {
                    Key::RightArrow
                } else {
                    Key::LeftArrow
                },
            );
        }),
        ("a mouse button", mouse_step),
    ]
}

/// A history step asked while the discard question stands, by key as by
/// mouse button, takes the held move's place: the question stays, focus
/// stays on the button it was on, and Return then answers as it would
/// have before, Discard taking the step asked last.
#[test]
fn a_history_step_asked_in_the_discard_question_takes_the_held_ones_place() {
    i_slint_backend_testing::init_no_event_loop();
    for step in history_steps_in_a_dialog() {
        for on_discard in [false, true] {
            for forward in [false, true] {
                let how = format!(
                    "{} {} on {}",
                    step.0,
                    if forward { "forward" } else { "back" },
                    if on_discard { "Discard" } else { "Cancel" }
                );
                let (app, nav, cancels) = boot_editing_mid_history(Neighbors::Panes, true);
                let edit = app.global::<EditPane>();
                let before = (nav.position)();
                // The question is raised by the step the other way.
                mouse_step(&app, &nav, !forward);
                app.global::<Nav>().set_focus_visible(true);
                settle();
                assert!(ring_on(&app, "dialog-cancel"), "{how}: the step asks first");
                let button = if on_discard {
                    press(&app, Key::RightArrow);
                    "dialog-confirm"
                } else {
                    "dialog-cancel"
                };
                assert!(ring_on(&app, button), "{how}: focus is on {button}");

                (step.1)(&app, &nav, forward);
                assert!(ring_on(&app, button), "{how}: focus stayed on {button}");
                assert!(edit.get_leaving(), "{how}: the question still stands");
                assert_eq!(*cancels.borrow(), 0, "{how}: nothing is discarded yet");
                assert!(app.get_active_pane() == Pane::Tvs, "{how}: on the TVs pane");
                assert_eq!((nav.position)(), before, "{how}: the history waits");

                press(&app, Key::Return);
                assert!(!edit.get_leaving(), "{how}: Return answers the question");
                if on_discard {
                    assert_eq!(*cancels.borrow(), 1, "{how}: Discard cancels the edit");
                    assert!(
                        shows_the_step(&app, Neighbors::Panes, forward),
                        "{how}: the step asked last is the one taken"
                    );
                    assert_eq!((nav.position)(), stepped(before, forward));
                } else {
                    assert_eq!(*cancels.borrow(), 0, "{how}: Cancel discards nothing");
                    assert_eq!(edit.get_tv_uuid(), "tv-1", "{how}: the edit stays open");
                    assert!(app.get_active_pane() == Pane::Tvs, "{how}: on its pane");
                    assert_eq!((nav.position)(), before, "{how}: the history stayed");
                }
            }
        }
    }
}

/// A history step asked while Remove TV stands goes, by key as by mouse
/// button, and the dialog goes with its pane: nothing is removed, by the
/// step or by a Return after it.
#[test]
fn a_history_step_asked_in_remove_tv_leaves_the_pane_with_the_dialog() {
    i_slint_backend_testing::init_no_event_loop();
    for step in history_steps_in_a_dialog() {
        for forward in [false, true] {
            let how = format!("{} {}", step.0, if forward { "forward" } else { "back" });
            let app = boot_tvs(&["tv-1"]);
            bind_key_router(&app);
            let nav = wire_history(&app, |_, _, _| {});
            app.set_selected_tv_index(0);
            app.invoke_navigate(Pane::Settings);
            app.invoke_navigate(Pane::Tvs);
            app.invoke_navigate(Pane::Profiles);
            settle();
            app.invoke_nav_back();
            settle();
            make_tall(&app);
            let removed = counter();
            let sink = removed.clone();
            app.global::<Daemon>()
                .on_remove_tv(move |_| *sink.borrow_mut() += 1);
            let before = (nav.position)();
            assert!(tab_to(&app, "tv-detail-tv-1-remove-button"));
            press(&app, Key::Return);
            assert!(ring_on(&app, "dialog-cancel"), "{how}: Remove TV opened");

            (step.1)(&app, &nav, forward);
            assert!(
                app.get_active_pane()
                    == if forward {
                        Pane::Profiles
                    } else {
                        Pane::Settings
                    },
                "{how}: the step went"
            );
            assert_eq!((nav.position)(), stepped(before, forward));
            press(&app, Key::Return);
            assert_eq!(*removed.borrow(), 0, "{how}: nothing is removed");
        }
    }
}

/// The same from a name dialog's Cancel, a name typed so Create is
/// enabled: the step goes, and nothing is created.
#[test]
fn a_history_step_asked_on_a_name_dialogs_buttons_leaves_the_pane_with_the_dialog() {
    i_slint_backend_testing::init_no_event_loop();
    for step in history_steps_in_a_dialog() {
        for forward in [false, true] {
            let how = format!("{} {}", step.0, if forward { "forward" } else { "back" });
            let app = AppWindow::new().expect("AppWindow::new");
            app.set_active_pane(Pane::Profiles);
            bind_key_router(&app);
            let nav = wire_history(&app, |_, _, _| {});
            app.invoke_navigate(Pane::Settings);
            app.invoke_navigate(Pane::Profiles);
            app.invoke_navigate(Pane::About);
            settle();
            app.invoke_nav_back();
            settle();
            let created = counter();
            let sink = created.clone();
            app.global::<Profiles>()
                .on_confirm_create(move |_, _| *sink.borrow_mut() += 1);
            let before = (nav.position)();
            tabs(&app, SIDEBAR_STOPS + 1);
            press(&app, Key::Return);
            press_text(&app, SharedString::from("x"));
            press(&app, Key::Tab);
            assert!(
                ring_on(&app, "dialog-cancel"),
                "{how}: on the dialog's Cancel"
            );

            (step.1)(&app, &nav, forward);
            assert!(
                app.get_active_pane() == if forward { Pane::About } else { Pane::Settings },
                "{how}: the step went"
            );
            assert_eq!((nav.position)(), stepped(before, forward));
            press(&app, Key::Return);
            assert_eq!(*created.borrow(), 0, "{how}: nothing is created");
        }
    }
}

/// Whether focus is on a dialog's control.
fn focus_in_a_dialog(app: &AppWindow) -> bool {
    app.global::<Nav>().get_focus_id().starts_with("dialog-")
}

/// Where a step lands with no dialog up, from the stop with `opener`'s
/// id, and where the step back lands, which is that stop: what a step
/// taken in a dialog opened from that stop must land on.
fn landings_without_a_dialog(
    app: &AppWindow,
    nav: &NavHandles,
    step: &HistoryStep,
    forward: bool,
    opener: &str,
) -> (SharedString, SharedString) {
    assert!(tab_to(app, opener), "Tab reaches {opener}");
    (step.1)(app, nav, forward);
    settle();
    let there = app.global::<Nav>().get_focus_id();
    (step.1)(app, nav, !forward);
    settle();
    let back = app.global::<Nav>().get_focus_id();
    assert_eq!(
        back,
        opener,
        "{}: the way back lands on the stop the page was left from",
        step.0
    );
    assert!(tab_to(app, opener), "Tab reaches {opener} again");
    (there, back)
}

/// Two TVs, the history's entries on the TVs pane: the second TV's, the
/// first's and the second's again, with the first TV's entry shown.
fn boot_between_tv_entries() -> (AppWindow, NavHandles) {
    let app = boot_tvs(&["tv-1", "tv-2"]);
    bind_key_router(&app);
    let nav = wire_history(&app, |_, _, _| {});
    make_tall(&app);
    app.set_selected_tv_index(1);
    (nav.go_tv)(&app, "tv-1".into());
    (nav.go_tv)(&app, "tv-2".into());
    settle();
    app.invoke_nav_back();
    settle();
    assert_eq!(app.get_selected_tv_index(), 0);
    (app, nav)
}

/// A history step to another TV's entry closes Remove TV standing over
/// the first, by key as by mouse button, with focus on either button:
/// nothing is removed, by the step, by the way back or by a Return
/// after it, and focus lands where the same step lands with no dialog,
/// never in the dialog.
#[test]
fn a_history_step_to_another_tvs_entry_closes_remove_tv() {
    i_slint_backend_testing::init_no_event_loop();
    let opener = "tv-detail-tv-1-remove-button";
    for step in history_steps_in_a_dialog() {
        for forward in [false, true] {
            for on_confirm in [false, true] {
                let how = format!(
                    "{} {} on {}",
                    step.0,
                    if forward { "forward" } else { "back" },
                    if on_confirm { "Remove" } else { "Cancel" }
                );
                let (app, nav) = boot_between_tv_entries();
                let (there, back) = landings_without_a_dialog(&app, &nav, &step, forward, opener);
                let removed = counter();
                let sink = removed.clone();
                app.global::<Daemon>()
                    .on_remove_tv(move |_| *sink.borrow_mut() += 1);
                let before = (nav.position)();
                press(&app, Key::Return);
                assert!(ring_on(&app, "dialog-cancel"), "{how}: Remove TV opened");
                if on_confirm {
                    press(&app, Key::RightArrow);
                    assert!(ring_on(&app, "dialog-confirm"), "{how}: on Remove");
                }

                (step.1)(&app, &nav, forward);
                settle();
                assert_eq!((nav.position)(), stepped(before, forward));
                assert_eq!(app.get_selected_tv_index(), 1, "{how}: TV 2 shows");
                assert!(!focus_in_a_dialog(&app), "{how}: the dialog is gone");
                assert_eq!(
                    app.global::<Nav>().get_focus_id(),
                    there,
                    "{how}: focus lands as the step does with no dialog"
                );
                assert_eq!(*removed.borrow(), 0, "{how}: nothing is removed");

                (step.1)(&app, &nav, !forward);
                settle();
                assert_eq!((nav.position)(), before);
                assert!(!focus_in_a_dialog(&app), "{how}: none on the way back");
                assert_eq!(
                    app.global::<Nav>().get_focus_id(),
                    back,
                    "{how}: the way back lands as with no dialog"
                );
                press(&app, Key::Return);
                assert_eq!(*removed.borrow(), 0, "{how}: nothing is removed");
            }
        }
    }
}

/// What the profile dialogs did, by callback.
#[derive(Default)]
struct ProfileActions {
    resets: usize,
    deletes: usize,
    creates: usize,
    duplicates: usize,
}

impl ProfileActions {
    fn none(&self) -> bool {
        self.resets + self.deletes + self.creates + self.duplicates == 0
    }
}

/// Three system profiles, the history's entries on the Profiles pane:
/// p-2's, p-1's and p-3's, with p-1's shown. Every action a profile
/// dialog takes is counted.
fn boot_between_profile_entries() -> (AppWindow, NavHandles, Rc<RefCell<ProfileActions>>) {
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_active_pane(Pane::Profiles);
    bind_key_router(&app);
    let rows: Vec<ProfileRow> = ["p-1", "p-2", "p-3"]
        .iter()
        .map(|uuid| ProfileRow {
            uuid: SharedString::from(*uuid),
            name: SharedString::from(format!("Profile {uuid}")),
            display_name: SharedString::from(format!("Profile {uuid}")),
            ..ProfileRow::default()
        })
        .collect();
    let profiles = app.global::<Profiles>();
    profiles.set_system(ModelRc::new(VecModel::from(rows)));
    profiles.set_editor_can_reset_all(true);
    let select = |app: &AppWindow, kind: ProfileKind, uuid: SharedString| {
        let profiles = app.global::<Profiles>();
        let row = profiles
            .get_system()
            .iter()
            .find(|row| row.uuid == uuid)
            .expect("the profile selected is listed");
        profiles.set_selected_kind(kind);
        profiles.set_selected_row(row);
        profiles.set_selected_uuid(uuid);
    };
    select(&app, ProfileKind::System, "p-2".into());
    let nav = wire_history(&app, select);
    make_tall(&app);
    (nav.go_profile)(&app, ProfileKind::System, "p-1".into());
    (nav.go_profile)(&app, ProfileKind::System, "p-3".into());
    settle();
    app.invoke_nav_back();
    settle();
    assert_eq!(profiles.get_selected_uuid(), "p-1");

    let actions = Rc::new(RefCell::new(ProfileActions::default()));
    let sink = actions.clone();
    profiles.on_reset_all(move || sink.borrow_mut().resets += 1);
    let sink = actions.clone();
    profiles.on_confirm_delete(move |_, _| sink.borrow_mut().deletes += 1);
    let sink = actions.clone();
    profiles.on_confirm_create(move |_, _| sink.borrow_mut().creates += 1);
    let sink = actions.clone();
    profiles.on_confirm_duplicate(move |_, _, _| sink.borrow_mut().duplicates += 1);
    (app, nav, actions)
}

/// A history step to another profile's entry closes every profile dialog
/// standing over the first, by key as by mouse button, with focus on its
/// confirm: nothing typed in a name dialog is applied and no action is
/// taken, by the step, by the way back or by a Return after either, and
/// focus lands where the same step lands with no dialog, never in the
/// dialog.
#[test]
fn a_history_step_to_another_profiles_entry_closes_its_dialog() {
    i_slint_backend_testing::init_no_event_loop();
    // Each dialog: the button that opens it, and whether it asks a name.
    let dialogs = [
        ("profiles-reset-all-button", false),
        ("profiles-delete-button", false),
        ("profiles-add-system", true),
        ("profiles-duplicate-button", true),
    ];
    for step in history_steps_in_a_dialog() {
        for forward in [false, true] {
            for (opener, names) in dialogs {
                let how = format!(
                    "{} {} from {opener}",
                    step.0,
                    if forward { "forward" } else { "back" }
                );
                let (app, nav, actions) = boot_between_profile_entries();
                let (there, back) = landings_without_a_dialog(&app, &nav, &step, forward, opener);
                let before = (nav.position)();
                press(&app, Key::Return);
                if names {
                    press_text(&app, SharedString::from("x"));
                    press(&app, Key::Tab);
                    press(&app, Key::Tab);
                } else {
                    press(&app, Key::RightArrow);
                }
                assert!(ring_on(&app, "dialog-confirm"), "{how}: on the confirm");

                (step.1)(&app, &nav, forward);
                settle();
                let shown = if forward { "p-3" } else { "p-2" };
                assert_eq!(
                    app.global::<Profiles>().get_selected_uuid(),
                    shown,
                    "{how}: the step went"
                );
                assert_eq!((nav.position)(), stepped(before, forward));
                assert!(!focus_in_a_dialog(&app), "{how}: the dialog is gone");
                assert_eq!(
                    app.global::<Nav>().get_focus_id(),
                    there,
                    "{how}: focus lands as the step does with no dialog"
                );
                press(&app, Key::Return);
                assert!(actions.borrow().none(), "{how}: nothing was done");
                if focus_in_a_dialog(&app) {
                    // The Return opened the dialog of the stop it landed on.
                    press(&app, Key::Escape);
                }

                (step.1)(&app, &nav, !forward);
                settle();
                assert_eq!((nav.position)(), before);
                assert!(!focus_in_a_dialog(&app), "{how}: none on the way back");
                assert_eq!(
                    app.global::<Nav>().get_focus_id(),
                    back,
                    "{how}: the way back lands as with no dialog"
                );
                press(&app, Key::Return);
                assert!(actions.borrow().none(), "{how}: nothing was done");
            }
        }
    }
}

/// A click on the sidebar while a dialog stands on the pane the item
/// shows, a confirm and a name dialog alike: the dialog takes the keys
/// back, and the item clicked is the opener it closes back onto.
#[test]
fn a_standing_dialog_takes_the_keys_back_from_a_sidebar_click() {
    i_slint_backend_testing::init_no_event_loop();
    let click = |app: &AppWindow, id: &str| {
        find_by_accessible_id(app, id)
            .expect("the sidebar item renders")
            .mock_single_click(PointerEventButton::Left);
        app.global::<Nav>().set_focus_visible(true);
        settle();
    };

    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    app.set_selected_tv_index(0);
    make_tall(&app);
    let removed = counter();
    let sink = removed.clone();
    app.global::<Daemon>()
        .on_remove_tv(move |_| *sink.borrow_mut() += 1);
    assert!(tab_to(&app, "tv-detail-tv-1-remove-button"));
    press(&app, Key::Return);
    click(&app, "sidebar-tvs");
    assert!(
        ring_on(&app, "dialog-cancel"),
        "Remove TV took the keys back"
    );
    press(&app, Key::Escape);
    assert_eq!(*removed.borrow(), 0, "Escape cancels");
    assert!(ring_on(&app, "sidebar-tvs"), "onto the item clicked");

    let app = AppWindow::new().expect("AppWindow::new");
    app.set_active_pane(Pane::Profiles);
    bind_key_router(&app);
    let created = Rc::new(RefCell::new(Vec::new()));
    let sink = created.clone();
    app.global::<Profiles>()
        .on_confirm_create(move |_, name| sink.borrow_mut().push(name.to_string()));
    tabs(&app, SIDEBAR_STOPS + 1);
    press(&app, Key::Return);
    click(&app, "sidebar-profiles");
    press_text(&app, SharedString::from("x"));
    press(&app, Key::Return);
    assert_eq!(
        created.borrow().as_slice(),
        ["x"],
        "the name dialog took the keys back, its field editing"
    );
    assert!(ring_on(&app, "sidebar-profiles"), "onto the item clicked");
}

/// The pairing wizard keeps the history's steps to itself, by key and
/// by mouse button.
#[test]
fn the_history_stays_put_behind_the_wizard() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    let nav = wire_history(&app, |_, _, _| {});
    app.invoke_navigate(Pane::Settings);
    app.invoke_navigate(Pane::Tvs);
    settle();
    app.global::<PairingWizard>().set_active(true);
    settle();
    let before = (nav.position)();
    press_alt(&app, Key::LeftArrow);
    mouse_step(&app, &nav, false);
    assert!(app.get_active_pane() == Pane::Tvs);
    assert_eq!((nav.position)(), before);
}

/// An edit's form loads in the background: one that arrives after the
/// pane has changed opens nothing.
#[test]
fn an_edit_that_opens_after_the_pane_changed_is_cancelled() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, cancels) = boot_editing_with_navigation(false);
    let edit = app.global::<EditPane>();
    edit.set_tv_uuid(SharedString::default());
    app.invoke_navigate(Pane::Profiles);
    settle();
    assert_eq!(*cancels.borrow(), 0);
    edit.set_tv_uuid(SharedString::from("tv-1"));
    settle();
    assert_eq!(*cancels.borrow(), 1);
    assert!(edit.get_tv_uuid().is_empty());
    assert!(app.get_active_pane() == Pane::Profiles);
}

/// The pairing wizard is no edit: left open, it stays open behind
/// another pane.
#[test]
fn leaving_the_tvs_pane_leaves_the_wizard_open() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    wire_history(&app, |_, _, _| {});
    app.global::<PairingWizard>().set_active(true);
    settle();
    app.invoke_navigate(Pane::Profiles);
    settle();
    assert!(app.get_active_pane() == Pane::Profiles);
    assert!(app.global::<PairingWizard>().get_active());
    assert!(!app.global::<EditPane>().get_leaving());
}

/// An edit's form loads in the background: one that arrives for a TV the
/// selection has left opens nothing.
#[test]
fn an_edit_that_opens_on_a_tv_no_longer_selected_is_cancelled() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, cancels) = boot_two_tvs_editing_the_first(false);
    let edit = app.global::<EditPane>();
    edit.set_tv_uuid(SharedString::default());
    app.set_selected_tv_index(1);
    settle();
    assert_eq!(*cancels.borrow(), 0);
    edit.set_tv_uuid(SharedString::from("tv-1"));
    settle();
    assert_eq!(*cancels.borrow(), 1);
    assert!(edit.get_tv_uuid().is_empty());
}

#[test]
fn right_into_an_empty_tvs_pane_with_no_daemon_keeps_the_sidebar() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&[]);
    app.set_daemon_available(false);
    bind_key_router(&app);
    press(&app, Key::Tab);
    assert!(ring_on(&app, "sidebar-tvs"));
    // Nothing in the pane can take focus: the "+" is disabled and the
    // list is empty. Focus must not walk on into a hidden dialog.
    press(&app, Key::RightArrow);
    assert!(ring_on(&app, "sidebar-tvs"), "the sidebar keeps focus");
    assert_eq!(visible_rings(&app), 1);
    press(&app, Key::Escape);
    assert!(
        ring_on(&app, "sidebar-tvs"),
        "and the shell still sees keys"
    );
}

#[test]
fn the_wizards_later_steps_land_a_column_request_on_the_footer() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    make_tall(&app);
    let wizard = app.global::<PairingWizard>();
    wizard.set_active(true);
    wizard.set_step(3);
    wizard.set_pair_phase(SharedString::from("awaiting_tv"));
    settle();
    let nav = app.global::<Nav>();
    nav.set_focus_visible(true);
    // What a dialog closing onto a destroyed opener (Re-pair) and a key
    // arriving with nothing focused both end in.
    nav.invoke_request_column(2);
    settle();
    assert!(
        ring_on(&app, "wizard-cancel-button"),
        "mid-handshake, Cancel is the enabled footer button"
    );
    wizard.set_pair_phase(SharedString::from("complete"));
    settle();
    nav.invoke_request_column(2);
    settle();
    assert!(
        ring_on(&app, "wizard-next-button"),
        "Next takes the landing once enabled"
    );
}

/// The wizard stays open while another pane shows, and is made again
/// with the TVs pane. Opened by key it takes focus; arriving back on
/// the TVs item, along the rail or by couch mode's Tab, leaves focus on
/// the item.
#[test]
fn the_open_wizard_takes_focus_from_its_opener_but_not_from_the_sidebar() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    let _navigated = record_navigation(&app);
    let wizard = app.global::<PairingWizard>();
    wizard.set_discovered(ModelRc::new(VecModel::from(vec![WizardDiscoveredTv {
        id: SharedString::from("d-1"),
        name: SharedString::from("Living room"),
        address: SharedString::from("192.168.1.5"),
        ..Default::default()
    }])));
    // Rust opens the wizard when the "+" asks to pair; mirror that.
    let weak = app.as_weak();
    app.global::<Daemon>().on_request_pair(move || {
        if let Some(app) = weak.upgrade() {
            let wizard = app.global::<PairingWizard>();
            wizard.set_step(1);
            wizard.set_active(true);
        }
    });
    let lands_on = |id: &str| {
        settle();
        settle();
        ring_on(&app, id) && visible_rings(&app) == 1
    };

    assert!(tab_to(&app, "tvs-pair-button"));
    press(&app, Key::Return);
    assert!(
        lands_on("wizard-row-d-1"),
        "opened by key, the wizard took focus"
    );

    // Along the rail to Profiles and back.
    press(&app, Key::LeftArrow);
    assert!(ring_on(&app, "sidebar-tvs"));
    press(&app, Key::DownArrow);
    assert!(app.get_active_pane() == Pane::Profiles);
    press(&app, Key::UpArrow);
    assert!(app.get_active_pane() == Pane::Tvs);
    assert!(
        lands_on("sidebar-tvs"),
        "back on the TVs item, focus stayed on it"
    );

    // And by couch mode's Tab, from inside another pane.
    app.global::<Couch>().set_active(true);
    press_shift_tab(&app);
    assert!(app.get_active_pane() == Pane::About);
    press(&app, Key::RightArrow);
    assert_eq!(app.global::<Nav>().get_column(), 2, "inside About");
    press(&app, Key::Tab);
    assert!(app.get_active_pane() == Pane::Tvs);
    assert!(
        lands_on("sidebar-tvs"),
        "cycled back to TVs, focus stayed on its item"
    );
}

#[test]
fn a_column_request_served_elsewhere_doesnt_pull_the_tv_list_later() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    let _navigated = record_navigation(&app);
    press(&app, Key::Tab);
    press(&app, Key::DownArrow);
    assert!(app.get_active_pane() == Pane::Profiles);
    press(&app, Key::RightArrow);
    press(&app, Key::LeftArrow);
    press(&app, Key::UpArrow);
    assert!(app.get_active_pane() == Pane::Tvs);
    assert!(ring_on(&app, "sidebar-tvs"));
    // The re-created list must not take a request another pane served.
    settle();
    settle();
    assert!(ring_on(&app, "sidebar-tvs"), "focus stays on the item");
    assert_eq!(visible_rings(&app), 1);
}

/// The row under the selection comes to hold another TV, with the
/// selection's index left as it was. (A refresh moves the selection
/// with its TV instead; `state_watch`'s focus tests cover that.)
#[test]
fn another_tv_under_the_selection_lands_on_the_list() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-a", "tv-b"]);
    bind_key_router(&app);
    app.set_selected_tv_index(0);
    make_tall(&app);
    assert!(tab_to(&app, "tv-detail-tv-a-remove-button"));
    // The TV under focus goes away: the selection index now names the
    // other TV, and the focused detail is gone.
    app.get_tvs()
        .as_any()
        .downcast_ref::<VecModel<TvViewModel>>()
        .expect("the test's own VecModel")
        .remove(0);
    settle();
    settle();
    assert!(
        ring_on(&app, "tvs-row-tv-b"),
        "the list takes focus, on the TV now selected"
    );
}

#[test]
fn up_from_a_stop_in_no_row_stays_in_the_detail() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    app.set_selected_tv_index(0);
    make_tall(&app);
    // Power is the detail's first stop and sits in no row.
    assert!(tab_to(&app, "tv-detail-tv-1-power"));
    press(&app, Key::UpArrow);
    assert!(
        ring_on(&app, "tv-detail-tv-1-power"),
        "Up at the top of the detail stays; Left is the way to the list"
    );
}

#[test]
fn an_arrow_after_a_click_on_empty_background_resumes_in_the_last_column() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    make_tall(&app);
    press(&app, Key::Tab);
    assert!(ring_on(&app, "sidebar-tvs"));
    // A click on the sidebar's empty background focuses the shell's
    // own scope.
    // Placed from the TVs item's geometry, below the four items and
    // above Reload, so a layout change can't land it on a control.
    let item = find_by_accessible_id(&app, "sidebar-tvs").expect("the TVs item renders");
    let origin = item.absolute_position();
    let size = item.size();
    let position =
        slint::LogicalPosition::new(origin.x + size.width / 2.0, origin.y + size.height * 7.0);
    app.window()
        .dispatch_event(slint::platform::WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
    app.window()
        .dispatch_event(slint::platform::WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
    settle();
    assert_eq!(visible_rings(&app), 0, "the click took focus off the item");
    press(&app, Key::RightArrow);
    assert!(
        ring_on(&app, "sidebar-tvs"),
        "Right resumes at the last column, the sidebar, not in the list"
    );
}

#[test]
fn a_select_keeps_an_anchor_for_a_dialog_to_come_back_to() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    app.set_system_profiles(ModelRc::new(VecModel::from(vec![SharedString::from(
        "default",
    )])));
    app.set_selected_tv_index(0);
    make_tall(&app);
    assert!(tab_to(&app, "tv-detail-tv-1-system-profile"));
    let nav = app.global::<Nav>();
    let anchor = nav.get_focus_seq();
    assert_eq!(
        nav.get_focus_id(),
        "tv-detail-tv-1-system-profile",
        "the select reports its id"
    );
    press(&app, Key::Tab);
    assert!(!ring_on(&app, "tv-detail-tv-1-system-profile"));
    // What a dialog does as it closes.
    nav.invoke_request_anchor(anchor, SharedString::default(), 2);
    settle();
    assert!(
        ring_on(&app, "tv-detail-tv-1-system-profile"),
        "the select took its anchor back"
    );
}

#[test]
fn right_at_the_end_of_a_row_keeps_its_pinned_help() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_on_managed_row();
    let help = app.global::<Help>();
    press(&app, Key::RightArrow);
    press(&app, Key::Return);
    assert!(help.get_shown() && help.get_pinned());
    // The "i" is the row's last stop: Right probes the next row and
    // comes back, and the bubble must not notice.
    press(&app, Key::RightArrow);
    assert!(
        ring_on(&app, "tv-detail-tv-1-help-managed"),
        "focus stayed on the \"i\""
    );
    assert!(help.get_shown(), "the probe hop didn't close the help");
    // Leaving the row for real still closes it.
    press(&app, Key::DownArrow);
    assert!(!help.get_shown());
}

/// A number field of the profile editor, inheriting its value: no reset
/// icon, so its spin box is the row's only stop.
fn number_field(name: &str, value: i32) -> ProfileFieldEntry {
    ProfileFieldEntry {
        field_name: SharedString::from(name),
        label: SharedString::from(name),
        kind: SharedString::from("number"),
        number_value: value,
        min_value: 0,
        max_value: 600,
        step: 5,
        is_locally_set: false,
        ..ProfileFieldEntry::default()
    }
}

/// The number edits a test saw: field name and value.
type NumberEdits = Rc<RefCell<Vec<(String, i32)>>>;

/// The profile editor showing two adjacent number rows, as the user
/// profile's idle timeouts are, and the number edits it commits.
fn boot_two_number_rows() -> (AppWindow, NumberEdits) {
    let app = boot_profile_selected();
    app.global::<Profiles>()
        .set_editor_fields(ModelRc::new(VecModel::from(vec![
            number_field("locked_idle_timeout_seconds", 30),
            number_field("unlocked_idle_timeout_seconds", 60),
        ])));
    make_tall(&app);
    bind_key_router(&app);
    let edits = Rc::new(RefCell::new(Vec::new()));
    let sink = edits.clone();
    app.global::<Profiles>()
        .on_value_edited_number(move |name, v| sink.borrow_mut().push((name.to_string(), v)));
    (app, edits)
}

#[test]
fn in_couch_mode_down_from_one_value_control_to_the_next_keeps_it_idle() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, edits) = boot_two_number_rows();
    app.global::<Couch>().set_active(true);
    let nav = app.global::<Nav>();

    // Couch mode's Tab cycles the panes, so the arrows get there: the
    // sidebar item, the selected row, the detail's Duplicate button,
    // then the first field row's control.
    press(&app, Key::DownArrow);
    press(&app, Key::RightArrow);
    press(&app, Key::RightArrow);
    press(&app, Key::DownArrow);
    assert!(ring_on(&app, "profiles-field-locked_idle_timeout_seconds"));
    assert!(nav.get_value_idle(), "a focused spin box starts idle");
    press(&app, Key::DownArrow);
    assert!(ring_on(
        &app,
        "profiles-field-unlocked_idle_timeout_seconds"
    ));
    assert!(
        nav.get_value_idle(),
        "the next spin box is idle too, whichever focus handler ran last"
    );
    press(&app, Key::RightArrow);
    assert!(
        edits.borrow().is_empty(),
        "Right walked the row (alone in it) rather than stepping the value"
    );
    assert!(ring_on(
        &app,
        "profiles-field-unlocked_idle_timeout_seconds"
    ));
}

#[test]
fn walking_through_a_number_row_writes_nothing_but_a_typed_edit_still_commits() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, edits) = boot_two_number_rows();

    assert!(tab_to(&app, "profiles-field-locked_idle_timeout_seconds"));
    press(&app, Key::DownArrow);
    press(&app, Key::UpArrow);
    assert!(
        edits.borrow().is_empty(),
        "passing through a spin box commits nothing"
    );
    // A typed edit does commit on the way out by focus.
    press(&app, Key::Return);
    press_text(&app, SharedString::from("9"));
    press(&app, Key::Tab);
    assert!(ring_on(
        &app,
        "profiles-field-unlocked_idle_timeout_seconds"
    ));
    assert_eq!(
        edits.borrow().as_slice(),
        [("locked_idle_timeout_seconds".to_string(), 9)]
    );
}

/// A number row shows an inherited value until the user changes it, and
/// writing that value back would set it as the row's own: Return in a
/// field nobody typed into writes nothing, and neither does a step at a
/// bound, which has nowhere to go, by key or by wheel.
#[test]
fn an_untouched_number_field_writes_nothing_on_return_or_at_a_bound() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, edits) = boot_two_number_rows();
    // The first row at its minimum.
    app.global::<Profiles>()
        .set_editor_fields(ModelRc::new(VecModel::from(vec![
            number_field("locked_idle_timeout_seconds", 0),
            number_field("unlocked_idle_timeout_seconds", 60),
        ])));
    settle();
    let locked = "profiles-field-locked_idle_timeout_seconds";

    assert!(tab_to(&app, locked));
    press(&app, Key::Return);
    press(&app, Key::Return);
    assert!(
        edits.borrow().is_empty(),
        "entering and leaving an untouched field commits nothing"
    );
    press(&app, Key::Return);
    press(&app, Key::DownArrow);
    wheel_over(&app, locked, -60.0);
    assert!(
        edits.borrow().is_empty(),
        "a step below the minimum commits nothing"
    );
    assert!(
        ring_on(&app, locked),
        "and Down at the bound stayed in the field"
    );
    // A step that changes the value still commits.
    press(&app, Key::UpArrow);
    assert_eq!(
        edits.borrow().as_slice(),
        [("locked_idle_timeout_seconds".to_string(), 5)]
    );
}

/// A wheel turned over the profile editor scrolls it, wherever the
/// pointer rests: a number row that sits under the pointer keeps its
/// value. The user profile's rows as the editor lays them out, the locked
/// idle timeout one step above its minimum, in a window short enough that
/// the editor scrolls.
#[test]
fn a_wheel_over_a_number_row_scrolls_the_editor_and_writes_nothing() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, edits) = boot_two_number_rows();
    let action = |name: &str| ProfileFieldEntry {
        field_name: SharedString::from(name),
        label: SharedString::from(name),
        kind: SharedString::from("enum"),
        options: ModelRc::new(VecModel::from(vec![
            SharedString::from("none"),
            SharedString::from("screen_on"),
        ])),
        current_value: SharedString::from("screen_on"),
        is_locally_set: true,
        ..ProfileFieldEntry::default()
    };
    let mut locked = number_field("locked_idle_timeout_seconds", 5);
    locked.is_locally_set = true;
    let mut unlocked = number_field("unlocked_idle_timeout_seconds", 300);
    unlocked.is_locally_set = true;
    app.global::<Profiles>()
        .set_editor_fields(ModelRc::new(VecModel::from(vec![
            action("on_session_lock"),
            action("on_session_unlock"),
            action("on_lock_wake"),
            action("on_idle_timeout"),
            locked,
            unlocked,
            action("on_idle_resume"),
            action("on_stream_start"),
            action("on_stream_end"),
            action("on_local_return"),
        ])));
    app.window().set_size(slint::LogicalSize::new(900.0, 600.0));
    settle();

    let spin = find_by_accessible_id(&app, "profiles-field-locked_idle_timeout_seconds")
        .expect("the locked idle timeout's spin box renders");
    let (at, size) = (spin.absolute_position(), spin.size());
    assert!(
        at.y + size.height < 600.0,
        "the spin box is in view, at {at:?}"
    );
    // One notch down, the pointer over the spin box's text.
    scroll_at(&app, at.x + 20.0, at.y + size.height / 2.0, -60.0);
    elapse(300);
    assert!(
        edits.borrow().is_empty(),
        "the wheel wrote {:?}",
        edits.borrow()
    );
    let moved = find_by_accessible_id(&app, "profiles-field-locked_idle_timeout_seconds")
        .expect("the spin box still renders")
        .absolute_position()
        .y;
    assert!(moved < at.y, "the editor scrolled: {} to {moved}", at.y);
}

/// One wheel notch over the spin box with `id`, the pointer on its text.
fn wheel_over(app: &AppWindow, id: &str, delta_y: f32) {
    let spin = find_by_accessible_id(app, id).expect("the spin box renders");
    let (at, size) = (spin.absolute_position(), spin.size());
    scroll_at(app, at.x + 20.0, at.y + size.height / 2.0, delta_y);
}

/// A click and release at a window position, in logical pixels, with
/// the left button. Then [`settle`].
fn click_at(app: &AppWindow, x: f32, y: f32) {
    let position = slint::LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    app.window()
        .dispatch_event(slint::platform::WindowEvent::PointerPressed { position, button });
    app.window()
        .dispatch_event(slint::platform::WindowEvent::PointerReleased { position, button });
    settle();
}

/// A click on the text of the spin box with `id`.
fn click_text(app: &AppWindow, id: &str) {
    let spin = find_by_accessible_id(app, id).expect("the spin box renders");
    let (at, size) = (spin.absolute_position(), spin.size());
    click_at(app, at.x + 20.0, at.y + size.height / 2.0);
}

/// A number field reached by keys is only a ring: typing goes nowhere,
/// the arrows navigate and the wheel passes on, and nothing is written.
#[test]
fn a_number_field_reached_by_keys_is_only_a_ring() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, edits) = boot_two_number_rows();
    let nav = app.global::<Nav>();
    let locked = "profiles-field-locked_idle_timeout_seconds";

    assert!(tab_to(&app, locked));
    assert!(nav.get_value_idle(), "a field reached by Tab isn't entered");
    assert!(!nav.get_number_entered());
    press_text(&app, SharedString::from("9"));
    wheel_over(&app, locked, 60.0);
    // Alone in its row, Right has nowhere to go and stays put.
    press(&app, Key::RightArrow);
    assert!(ring_on(&app, locked), "Right stayed on the row");
    press(&app, Key::DownArrow);
    assert!(ring_on(
        &app,
        "profiles-field-unlocked_idle_timeout_seconds"
    ));
    press(&app, Key::UpArrow);
    assert!(ring_on(&app, locked));
    press(&app, Key::LeftArrow);
    assert!(
        ring_on(&app, "profiles-row-p-1"),
        "Left went back to the list"
    );
    assert!(
        edits.borrow().is_empty(),
        "nothing was written: {:?}",
        edits.borrow()
    );
}

/// Return enters a number field: Up and Down step its value, Up
/// increasing, and stay on the field. Each step is written as it's
/// made, so leaving (here with Escape) writes nothing more, and the
/// arrows navigate again.
#[test]
fn return_enters_a_number_field_and_up_and_down_step_it() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, edits) = boot_two_number_rows();
    let nav = app.global::<Nav>();
    let locked = "profiles-field-locked_idle_timeout_seconds";

    assert!(tab_to(&app, locked));
    press(&app, Key::Return);
    assert!(nav.get_number_entered(), "Return entered the field");
    assert!(!nav.get_value_idle());
    press(&app, Key::UpArrow);
    press(&app, Key::UpArrow);
    press(&app, Key::DownArrow);
    let name = "locked_idle_timeout_seconds".to_string();
    assert_eq!(
        edits.borrow().as_slice(),
        [(name.clone(), 35), (name.clone(), 40), (name, 35)]
    );
    assert!(ring_on(&app, locked), "the steps stayed on the field");
    press(&app, Key::Escape);
    assert!(!nav.get_number_entered(), "Escape left the field");
    assert!(ring_on(&app, locked), "keeping focus on it");
    press(&app, Key::DownArrow);
    assert!(ring_on(
        &app,
        "profiles-field-unlocked_idle_timeout_seconds"
    ));
    assert_eq!(edits.borrow().len(), 3, "{:?}", edits.borrow());
}

/// In an entered number field Left and Right move the caret, as in any
/// text, and write nothing: the digit typed after them lands where they
/// put it.
#[test]
fn left_and_right_in_an_entered_number_field_move_the_caret() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, edits) = boot_two_number_rows();
    let locked = "profiles-field-locked_idle_timeout_seconds";

    assert!(tab_to(&app, locked));
    press(&app, Key::Return);
    // "30": the end, two back to the start, one on: between the digits.
    press(&app, Key::End);
    press(&app, Key::LeftArrow);
    press(&app, Key::LeftArrow);
    press(&app, Key::RightArrow);
    assert!(
        edits.borrow().is_empty(),
        "Left and Right wrote {:?}",
        edits.borrow()
    );
    assert!(ring_on(&app, locked), "and stayed in the field");
    press_text(&app, SharedString::from("5"));
    press(&app, Key::Return);
    assert_eq!(
        edits.borrow().as_slice(),
        [("locked_idle_timeout_seconds".to_string(), 350)]
    );
}

/// Escape leaves an entered number field, putting back what was typed
/// and writing nothing, with focus kept on the field; the next Escape
/// goes on along the chain, to the list.
#[test]
fn escape_leaves_a_number_field_and_reverts_what_was_typed() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, edits) = boot_two_number_rows();
    let nav = app.global::<Nav>();
    let locked = "profiles-field-locked_idle_timeout_seconds";

    assert!(tab_to(&app, locked));
    press(&app, Key::Return);
    press_text(&app, SharedString::from("7"));
    press(&app, Key::Escape);
    assert!(!nav.get_number_entered(), "Escape left the field");
    assert!(ring_on(&app, locked), "keeping focus on it");
    let spin = find_by_accessible_id(&app, locked).expect("the spin box renders");
    assert_eq!(spin.accessible_value().as_deref(), Some("30"));
    press(&app, Key::Escape);
    assert!(ring_on(&app, "profiles-row-p-1"), "the next Escape");
    assert!(
        edits.borrow().is_empty(),
        "nothing was written: {:?}",
        edits.borrow()
    );
}

/// A click into a number field's text enters it at once: typing edits
/// it, and Return commits and leaves. A click on a stepper of another
/// field steps that one and leaves focus where it was, so the wheel over
/// the stepped field still passes on.
#[test]
fn a_click_enters_a_number_field_and_a_stepper_click_steps_in_place() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, edits) = boot_two_number_rows();
    let nav = app.global::<Nav>();
    let locked = "profiles-field-locked_idle_timeout_seconds";
    let unlocked = "profiles-field-unlocked_idle_timeout_seconds";

    click_text(&app, locked);
    assert!(nav.get_number_entered(), "the click entered the field");
    assert!(!ring_on(&app, locked), "with no ring, the pointer's");
    press_text(&app, SharedString::from("4"));
    press_text(&app, SharedString::from("5"));
    press(&app, Key::Return);
    assert!(!nav.get_number_entered(), "Return left the field");
    let name = |field: &str| field.trim_start_matches("profiles-field-").to_string();
    assert_eq!(edits.borrow().as_slice(), [(name(locked), 45)]);

    find_by_accessible_id(&app, unlocked)
        .expect("the spin box renders")
        .query_descendants()
        .match_predicate(|e| e.accessible_label().as_deref() == Some("Increase"))
        .find_first()
        .expect("the spin box has an Increase stepper")
        .mock_single_click(PointerEventButton::Left);
    settle();
    assert!(nav.get_value_idle(), "focus stayed on the first field");
    assert!(!nav.get_number_entered(), "and entered nothing");
    wheel_over(&app, unlocked, 60.0);
    assert_eq!(
        edits.borrow().as_slice(),
        [(name(locked), 45), (name(unlocked), 65)]
    );
}

/// On a desktop as in couch mode, the wheel steps a number field only
/// while it's entered: over a field reached by Tab it passes on, and
/// over one entered it steps the value, up or down. A field beside it
/// that isn't entered still passes the wheel on, and once Escape has
/// left the field, so does it.
#[test]
fn a_wheel_steps_a_number_field_only_while_entered() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, edits) = boot_two_number_rows();
    let locked = "profiles-field-locked_idle_timeout_seconds";

    assert!(tab_to(&app, locked));
    wheel_over(&app, locked, 60.0);
    assert!(
        edits.borrow().is_empty(),
        "the wheel wrote to a ringed field: {:?}",
        edits.borrow()
    );
    press(&app, Key::Return);
    wheel_over(&app, locked, 60.0);
    wheel_over(&app, locked, 60.0);
    wheel_over(&app, locked, -60.0);
    wheel_over(&app, "profiles-field-unlocked_idle_timeout_seconds", 60.0);
    let name = "locked_idle_timeout_seconds".to_string();
    assert_eq!(
        edits.borrow().as_slice(),
        [(name.clone(), 35), (name.clone(), 40), (name, 35)]
    );
    press(&app, Key::Escape);
    wheel_over(&app, locked, 60.0);
    assert_eq!(edits.borrow().len(), 3, "{:?}", edits.borrow());
}

/// In couch mode a spin box walked onto is idle, its row's stop: the
/// wheel over it steps nothing until Return enters it, as on a desktop,
/// and nothing again once Escape has left it.
#[test]
fn in_couch_mode_a_wheel_steps_a_number_field_only_while_entered() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, edits) = boot_two_number_rows();
    app.global::<Couch>().set_active(true);
    let locked = "profiles-field-locked_idle_timeout_seconds";

    // The sidebar item, the selected row, the detail's Duplicate button,
    // then the first field row's control.
    press(&app, Key::DownArrow);
    press(&app, Key::RightArrow);
    press(&app, Key::RightArrow);
    press(&app, Key::DownArrow);
    assert!(ring_on(&app, locked));
    wheel_over(&app, locked, 60.0);
    assert!(
        edits.borrow().is_empty(),
        "the wheel wrote to an idle field: {:?}",
        edits.borrow()
    );
    press(&app, Key::Return);
    wheel_over(&app, locked, 60.0);
    assert_eq!(
        edits.borrow().as_slice(),
        [("locked_idle_timeout_seconds".to_string(), 35)]
    );
    press(&app, Key::Escape);
    wheel_over(&app, locked, 60.0);
    assert_eq!(edits.borrow().len(), 1, "{:?}", edits.borrow());
}

/// Couch mode enters a number field with Return and leaves it with
/// Return: with nothing typed in between, nothing is written.
#[test]
fn in_couch_mode_entering_and_leaving_a_number_field_writes_nothing() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, edits) = boot_two_number_rows();
    app.global::<Couch>().set_active(true);

    // The sidebar item, the selected row, the detail's Duplicate button,
    // then the first field row's control.
    press(&app, Key::DownArrow);
    press(&app, Key::RightArrow);
    press(&app, Key::RightArrow);
    press(&app, Key::DownArrow);
    assert!(ring_on(&app, "profiles-field-locked_idle_timeout_seconds"));
    press(&app, Key::Return);
    assert!(
        !app.global::<Nav>().get_value_idle(),
        "Return entered the field"
    );
    press(&app, Key::Return);
    assert!(app.global::<Nav>().get_value_idle(), "and Return left it");
    assert!(
        edits.borrow().is_empty(),
        "leaving an untouched field commits nothing"
    );
}

/// Couch mode's entered number field moves the caret on Left and Right,
/// as a desktop's does, writing nothing until Return; and a click into
/// another field's text enters that one at once.
#[test]
fn in_couch_mode_left_and_right_move_the_caret_and_a_click_enters() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, edits) = boot_two_number_rows();
    app.global::<Couch>().set_active(true);
    let nav = app.global::<Nav>();
    let locked = "profiles-field-locked_idle_timeout_seconds";

    // The sidebar item, the selected row, the detail's Duplicate button,
    // then the first field row's control.
    press(&app, Key::DownArrow);
    press(&app, Key::RightArrow);
    press(&app, Key::RightArrow);
    press(&app, Key::DownArrow);
    assert!(ring_on(&app, locked));
    press(&app, Key::Return);
    press(&app, Key::End);
    press(&app, Key::LeftArrow);
    press(&app, Key::LeftArrow);
    press(&app, Key::RightArrow);
    assert!(
        edits.borrow().is_empty(),
        "Left and Right wrote {:?}",
        edits.borrow()
    );
    press_text(&app, SharedString::from("5"));
    press(&app, Key::Return);
    let name = |field: &str| field.trim_start_matches("profiles-field-").to_string();
    assert_eq!(edits.borrow().as_slice(), [(name(locked), 350)]);

    let unlocked = "profiles-field-unlocked_idle_timeout_seconds";
    click_text(&app, unlocked);
    assert!(nav.get_number_entered(), "the click entered the field");
    press(&app, Key::UpArrow);
    assert_eq!(
        edits.borrow().as_slice(),
        [(name(locked), 350), (name(unlocked), 65)]
    );
}

/// A dialog opened from an entered number field (a click on Reset all
/// while typing) ends the entered state: what was typed is committed on
/// the way out, and the dialog keeps Up and Down, which step nothing.
/// Focus put back on the field afterwards (its reset glyph's landing)
/// brings it back as a ring, not entered: Down walks on.
#[test]
fn a_dialog_ends_an_entered_number_field_and_focus_comes_back_as_a_ring() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, edits) = boot_two_number_rows();
    let mut locked_entry = number_field("locked_idle_timeout_seconds", 30);
    locked_entry.is_locally_set = true;
    let profiles = app.global::<Profiles>();
    profiles.set_editor_fields(ModelRc::new(VecModel::from(vec![
        locked_entry,
        number_field("unlocked_idle_timeout_seconds", 60),
    ])));
    profiles.set_editor_can_reset_all(true);
    settle();
    let nav = app.global::<Nav>();
    let locked = "profiles-field-locked_idle_timeout_seconds";

    assert!(tab_to(&app, locked));
    press(&app, Key::Return);
    press_text(&app, SharedString::from("7"));
    find_by_accessible_id(&app, "profiles-reset-all-button")
        .expect("the Reset all button renders")
        .mock_single_click(PointerEventButton::Left);
    nav.set_focus_visible(true);
    settle();
    assert!(ring_on(&app, "dialog-cancel"), "the dialog has the keys");
    assert!(!nav.get_number_entered(), "the field isn't entered");
    assert_eq!(
        edits.borrow().as_slice(),
        [("locked_idle_timeout_seconds".to_string(), 7)],
        "what was typed was committed as focus left"
    );
    press(&app, Key::UpArrow);
    press(&app, Key::DownArrow);
    assert!(nav.get_focus_id().starts_with("dialog-"));
    assert_eq!(edits.borrow().len(), 1, "{:?}", edits.borrow());
    press(&app, Key::Escape);
    assert!(
        ring_on(&app, "profiles-reset-all-button"),
        "the dialog closed onto its opener"
    );

    assert!(tab_to(
        &app,
        "profiles-field-locked_idle_timeout_seconds-reset"
    ));
    press(&app, Key::Return);
    assert!(ring_on(&app, locked), "the reset landed on the field");
    assert!(nav.get_value_idle(), "as a ring");
    assert!(!nav.get_number_entered());
    press(&app, Key::DownArrow);
    assert!(ring_on(
        &app,
        "profiles-field-unlocked_idle_timeout_seconds"
    ));
    assert_eq!(edits.borrow().len(), 1, "{:?}", edits.borrow());
}

#[test]
fn a_column_request_for_the_sidebar_isnt_answered_by_a_tv_list_with_no_selection() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    // Nothing selected: the list answers a request for the detail (there
    // is none to go to), but one for the sidebar is the shell's, as
    // history back makes when the page was left through the sidebar.
    let nav = app.global::<Nav>();
    nav.set_focus_visible(true);
    nav.invoke_request_column(0);
    settle();
    assert!(ring_on(&app, "sidebar-tvs"), "the sidebar item took it");
    assert_eq!(visible_rings(&app), 1, "and not the first row as well");
    nav.invoke_request_column(2);
    settle();
    assert!(
        ring_on(&app, "tvs-row-tv-1"),
        "a detail request lands on the row instead"
    );
}

/// The sidebar's rows for the managed TVs are on the rail between About
/// and Reload, an unmanaged TV's having none, and Return on one opens
/// TVs with its TV selected.
#[test]
fn the_sidebars_tv_rows_are_on_the_rail_and_open_their_tv() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_daemon_available(true);
    let tv = |uuid: &str, managed: bool, automation: &str| TvViewModel {
        uuid: SharedString::from(uuid),
        name: SharedString::from(format!("TV {uuid}")),
        connected: true,
        managed,
        automation: SharedString::from(automation),
        ..Default::default()
    };
    app.set_tvs(ModelRc::new(VecModel::from(vec![
        tv("tv-1", true, "automated"),
        tv("tv-2", false, "unmanaged"),
        tv("tv-3", true, "paused"),
    ])));
    app.set_tvs_first_managed(0);
    app.set_active_pane(Pane::Settings);
    bind_key_router(&app);
    let navigated = record_navigation(&app);

    // The rows are one Tab stop among them, after the active pane's
    // item: the first managed TV's while none has focus.
    press(&app, Key::Tab);
    assert!(ring_on(&app, "sidebar-settings"));
    press(&app, Key::Tab);
    assert!(
        ring_on(&app, "sidebar-tv-tv-1"),
        "Tab reaches the rows by their one stop"
    );
    press(&app, Key::Tab);
    assert!(
        !ring_on(&app, "sidebar-tv-tv-3"),
        "and leaves them by the next, not by another row"
    );
    // Back onto the row, and up the rail from it to About.
    press_shift_tab(&app);
    assert!(ring_on(&app, "sidebar-tv-tv-1"));
    press(&app, Key::UpArrow);
    assert!(ring_on(&app, "sidebar-about"));

    // Down the rail from About: the first TV's row, past the unmanaged
    // TV to the third's, then Reload.
    press(&app, Key::DownArrow);
    assert!(
        ring_on(&app, "sidebar-tv-tv-1"),
        "past About, the first row"
    );
    press(&app, Key::DownArrow);
    assert!(
        ring_on(&app, "sidebar-tv-tv-3"),
        "an unmanaged TV has no row to stop on"
    );
    press(&app, Key::DownArrow);
    assert!(ring_on(&app, "sidebar-reload"));
    // And back up the same way.
    press(&app, Key::UpArrow);
    assert!(ring_on(&app, "sidebar-tv-tv-3"));
    press(&app, Key::UpArrow);
    assert!(ring_on(&app, "sidebar-tv-tv-1"));
    press(&app, Key::UpArrow);
    assert!(ring_on(&app, "sidebar-about"));

    // Return on a row opens TVs on its TV.
    press(&app, Key::DownArrow);
    press(&app, Key::DownArrow);
    assert!(ring_on(&app, "sidebar-tv-tv-3"));
    press(&app, Key::Return);
    assert_eq!(navigated.borrow().last(), Some(&Pane::Tvs));
    assert_eq!(app.get_selected_tv_index(), 2);
}

/// A sidebar TV row that goes away with focus on it (its TV removed,
/// the list emptied with the daemon gone) leaves the rail as it is
/// without it: the rows that come back have their Tab stop, and the
/// arrows step from the item focus was put on.
#[test]
fn a_sidebar_tv_row_gone_under_focus_leaves_the_rail_whole() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_daemon_available(true);
    let tv = |uuid: &str, managed: bool| TvViewModel {
        uuid: SharedString::from(uuid),
        name: SharedString::from(format!("TV {uuid}")),
        connected: true,
        managed,
        automation: SharedString::from(if managed { "automated" } else { "unmanaged" }),
        ..Default::default()
    };
    app.set_tvs(ModelRc::new(VecModel::from(vec![tv("tv-1", true)])));
    app.set_tvs_first_managed(0);
    app.set_active_pane(Pane::Settings);
    bind_key_router(&app);
    let _navigated = record_navigation(&app);
    let set_rows = |rows: Vec<TvViewModel>, first_managed: i32| {
        let tvs = app.get_tvs();
        let model = tvs
            .as_any()
            .downcast_ref::<VecModel<TvViewModel>>()
            .expect("the test's own VecModel");
        while model.row_count() > 0 {
            model.remove(model.row_count() - 1);
        }
        for row in rows {
            model.push(row);
        }
        app.set_tvs_first_managed(first_managed);
        settle();
    };

    press(&app, Key::Tab);
    press(&app, Key::Tab);
    assert!(ring_on(&app, "sidebar-tv-tv-1"));

    // The TVs go, the focused row with them: the next key finds nothing
    // focused, and the shell puts focus back on the active item.
    set_rows(Vec::new(), -1);
    let seen = key_seen(&app);
    press(&app, Key::DownArrow);
    assert!(recover_if_unhandled(&app, seen));
    assert!(ring_on(&app, "sidebar-settings"));
    // They come back with the first managed TV in another place: its
    // row is the rows' Tab stop, not the place the lost row had.
    set_rows(vec![tv("tv-2", false), tv("tv-3", true)], 1);
    press(&app, Key::Tab);
    assert!(
        ring_on(&app, "sidebar-tv-tv-3"),
        "Tab reaches the first managed TV's row"
    );

    // Gone again, and this time focus is placed without the recovery,
    // as a dialog closing over the sidebar places it.
    set_rows(Vec::new(), -1);
    app.global::<Nav>().invoke_request_column(0);
    settle();
    assert!(ring_on(&app, "sidebar-settings"));
    press(&app, Key::UpArrow);
    assert!(
        ring_on(&app, "sidebar-profiles"),
        "Up steps to the item above, not from the row that is gone"
    );
}

#[test]
fn the_rail_stops_at_both_ends_and_the_couch_cycle_wraps() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    let _navigated = record_navigation(&app);

    press(&app, Key::Tab);
    press(&app, Key::UpArrow);
    assert!(
        ring_on(&app, "sidebar-tvs"),
        "Up at the top of the rail stays"
    );
    for _ in 0..3 {
        press(&app, Key::DownArrow);
    }
    assert!(ring_on(&app, "sidebar-about"));
    press(&app, Key::DownArrow);
    assert!(
        ring_on(&app, "sidebar-reload"),
        "past the last pane lies Reload"
    );
    press(&app, Key::DownArrow);
    assert!(ring_on(&app, "sidebar-reload"), "and the rail ends there");
    press(&app, Key::UpArrow);
    assert!(ring_on(&app, "sidebar-about"));

    // Couch mode's Tab cycle wraps at both ends; the rail doesn't.
    app.global::<Couch>().set_active(true);
    press(&app, Key::Tab);
    assert!(
        app.get_active_pane() == Pane::Tvs,
        "Tab past About wraps to TVs"
    );
    press_shift_tab(&app);
    assert!(
        app.get_active_pane() == Pane::About,
        "Shift+Tab before TVs wraps to About"
    );
}

#[test]
fn removing_the_last_tv_with_others_left_lands_on_the_list() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-a", "tv-b"]);
    bind_key_router(&app);
    app.set_selected_tv_index(1);
    make_tall(&app);
    assert!(tab_to(&app, "tv-detail-tv-b-remove-button"));
    // The selected TV, the last one, goes away; the selection index now
    // names no row, as production leaves it.
    app.get_tvs()
        .as_any()
        .downcast_ref::<VecModel<TvViewModel>>()
        .expect("the test's own VecModel")
        .remove(1);
    settle();
    settle();
    assert!(
        ring_on(&app, "tvs-row-tv-a"),
        "the list takes focus on the row that is left"
    );
}

/// How many dropdown lists are up: one while a select is open.
fn open_select_lists(app: &AppWindow) -> usize {
    ElementHandle::find_by_element_id(app, "SelectOverlay::flyout").count()
}

/// A dropdown's list is drawn over the window, outside its button, and
/// the button closes it. When the button goes away under an open list
/// (its TV removed), the list goes with the landing that moves focus.
#[test]
fn a_dropdown_whose_tv_is_removed_closes_its_open_list() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-a", "tv-b"]);
    bind_key_router(&app);
    app.set_system_profiles(ModelRc::new(VecModel::from(vec![
        SharedString::from("default"),
        SharedString::from("Work"),
    ])));
    app.set_selected_tv_index(1);
    make_tall(&app);
    assert!(tab_to(&app, "tv-detail-tv-b-system-profile"));
    press(&app, Key::Return);
    assert_eq!(open_select_lists(&app), 1, "Return opened the list");

    // The selected TV, the last one, goes away with its detail.
    app.get_tvs()
        .as_any()
        .downcast_ref::<VecModel<TvViewModel>>()
        .expect("the test's own VecModel")
        .remove(1);
    settle();
    settle();
    assert!(ring_on(&app, "tvs-row-tv-a"), "the TV list took focus");
    assert_eq!(open_select_lists(&app), 0, "and the dropdown's closed");
}

/// The list is updated in place, so removing a TV before the selected
/// one hands the selected detail instance the next TV: it opens at its
/// top, not where the removed TV's detail was scrolled to.
#[test]
fn a_detail_reused_for_another_tv_opens_at_its_top() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-a", "tv-b", "tv-c"]);
    app.set_selected_tv_index(1);
    settle();
    let top = find_by_accessible_id(&app, "tv-detail-tv-b-power")
        .expect("tv-b's detail shows its Power button")
        .absolute_position()
        .y;
    // Wheel down over the detail's body: the Power button scrolls out.
    scroll_at(&app, 500.0, 300.0, -600.0);
    elapse(300);
    assert!(
        find_by_accessible_id(&app, "tv-detail-tv-b-power")
            .is_none_or(|power| power.absolute_position().y < top),
        "the detail scrolled"
    );
    // The daemon removes tv-a: the surviving rows shift down in place
    // and the last row goes, as sync_vec_model_merging leaves it.
    let tvs = app.get_tvs();
    let model = tvs
        .as_any()
        .downcast_ref::<VecModel<TvViewModel>>()
        .expect("the test's own VecModel");
    let b = model.row_data(1).expect("tv-b");
    let c = model.row_data(2).expect("tv-c");
    model.set_row_data(0, b);
    model.set_row_data(1, c);
    model.remove(2);
    settle();
    settle();
    let power = find_by_accessible_id(&app, "tv-detail-tv-c-power")
        .expect("tv-c's detail shows, with its Power button in view");
    assert_eq!(
        power.absolute_position().y,
        top,
        "the body is back at its top"
    );
}

/// A profile used by more TVs than fit beside the badges lists them
/// all, wrapped, within the window.
#[test]
fn a_profile_used_by_four_tvs_names_them_all() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_profile_selected();
    let profiles = app.global::<Profiles>();
    let names = ["Living Room TV", "Bedroom TV", "Office TV", "Den TV"];
    let refs: Vec<ProfileTvRef> = names
        .iter()
        .enumerate()
        .map(|(i, name)| ProfileTvRef {
            uuid: SharedString::from(format!("tv-{i}")),
            name: SharedString::from(*name),
            eligible: false,
            automation: SharedString::from("paused"),
        })
        .collect();
    let mut row = profiles.get_selected_row();
    row.referenced_by = ModelRc::new(VecModel::from(refs));
    profiles.set_system(ModelRc::new(VecModel::from(vec![row.clone()])));
    profiles.set_selected_row(row);
    settle();
    let width = app.window().size().width as f32 / app.window().scale_factor();
    for name in names {
        let link = ElementHandle::find_by_accessible_label(&app, name)
            .next()
            .unwrap_or_else(|| panic!("{name} is listed and in view"));
        let right = link.absolute_position().x + link.size().width;
        assert!(
            right <= width,
            "{name} ends inside the window: {right} of {width}"
        );
    }
}

#[test]
fn a_column_request_for_the_sidebar_isnt_answered_by_a_single_column_pane() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_settings();
    bind_key_router(&app);
    let nav = app.global::<Nav>();
    nav.set_focus_visible(true);
    nav.invoke_request_column(0);
    settle();
    assert!(
        ring_on(&app, "sidebar-settings"),
        "the sidebar item took it"
    );
    assert_eq!(
        visible_rings(&app),
        1,
        "and the pane's first control didn't"
    );
}

#[test]
fn a_number_field_shows_a_value_that_arrived_while_it_had_focus_once_left() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, edits) = boot_two_number_rows();
    assert!(tab_to(&app, "profiles-field-locked_idle_timeout_seconds"));
    // Type a value and leave: committed, and the field shows it.
    press(&app, Key::Return);
    press_text(&app, SharedString::from("4"));
    press_text(&app, SharedString::from("5"));
    press(&app, Key::Tab);
    assert_eq!(edits.borrow().len(), 1);
    // The service echoes the value into the model (the headless tree
    // updates its rows on a query, the change handler on a settle).
    let fields = app.global::<Profiles>().get_editor_fields();
    let echo = |value: i32| {
        let mut entry = fields.row_data(0).expect("the first row");
        entry.number_value = value;
        fields.set_row_data(0, entry);
        let _ = find_by_accessible_id(&app, "profiles-field-locked_idle_timeout_seconds");
        settle();
    };
    echo(45);
    // Back on the field, a reset's echo changes the value under it.
    press(&app, Key::UpArrow);
    echo(30);
    press(&app, Key::DownArrow);
    // The spin box's accessible value is what its field shows; the
    // input inside it has no role of its own.
    let spin_box = find_by_accessible_id(&app, "profiles-field-locked_idle_timeout_seconds")
        .expect("the spin box renders");
    assert_eq!(
        spin_box.accessible_value().as_deref(),
        Some("30"),
        "the field shows the value that arrived, not what was typed before"
    );
    assert_eq!(edits.borrow().len(), 1, "and leaving committed nothing new");
}

#[test]
fn reactivation_focuses_the_sidebar_only_when_nothing_of_ours_has_focus() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    app.global::<Couch>().set_active(true);
    // A row has focus: re-activation leaves it there.
    press(&app, Key::Tab);
    press(&app, Key::RightArrow);
    assert!(ring_on(&app, "tvs-row-tv-1"));
    app.invoke_focus_on_reactivation();
    settle();
    assert!(ring_on(&app, "tvs-row-tv-1"), "focus stayed where it was");
    // The shell's own scope has focus (a fresh window, a background
    // click), and the window went inactive while the second launch was
    // handed over: re-activation places focus on the active item.
    app.global::<Nav>().set_focus_visible(false);
    make_tall(&app);
    let item = find_by_accessible_id(&app, "sidebar-tvs").expect("the TVs item renders");
    let origin = item.absolute_position();
    let size = item.size();
    let position =
        slint::LogicalPosition::new(origin.x + size.width / 2.0, origin.y + size.height * 7.0);
    app.window()
        .dispatch_event(slint::platform::WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
    app.window()
        .dispatch_event(slint::platform::WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
    settle();
    app.window()
        .dispatch_event(slint::platform::WindowEvent::WindowActiveChanged(false));
    settle();
    app.invoke_focus_on_reactivation();
    app.window()
        .dispatch_event(slint::platform::WindowEvent::WindowActiveChanged(true));
    settle();
    assert!(ring_on(&app, "sidebar-tvs"), "the active item took focus");
}

/// The connector names and labels the Connector tests list, the
/// automatic choice first.
const CONNECTORS: [(&str, &str); 3] = [
    ("", "Automatic"),
    ("pci-0000:01:00.0/HDMI-A-1", "HDMI-A-1 · LG TV SSCR2"),
    ("pci-0000:01:00.0/HDMI-A-2", "HDMI-A-2 · LG TV SSCR2"),
];

/// Every `Daemon.set-display-connector(tv, name)` a test saw.
type ConnectorSets = Rc<RefCell<Vec<(String, String)>>>;

/// The detail of one TV with `set` as its connector setting and
/// `matched` as the match in effect, over [`CONNECTORS`], focus on the
/// Connector select, and the sets it makes.
fn boot_on_connector_select(set: &str, matched: &str) -> (AppWindow, ConnectorSets) {
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    app.set_tvs(ModelRc::new(VecModel::from(vec![TvViewModel {
        uuid: SharedString::from("tv-1"),
        name: SharedString::from("TV tv-1"),
        connected: true,
        display_connector: SharedString::from(set),
        desktop_connector: SharedString::from(matched),
        ..Default::default()
    }])));
    let daemon = app.global::<Daemon>();
    let column = |pick: fn(&(&'static str, &'static str)) -> &'static str| {
        ModelRc::new(VecModel::from(
            CONNECTORS
                .iter()
                .map(|row| SharedString::from(pick(row)))
                .collect::<Vec<_>>(),
        ))
    };
    daemon.set_display_names(column(|row| row.0));
    daemon.set_display_labels(column(|row| row.1));
    let sets = Rc::new(RefCell::new(Vec::new()));
    let sink = sets.clone();
    daemon.on_set_display_connector(move |tv, name| {
        sink.borrow_mut().push((tv.to_string(), name.to_string()));
    });
    app.set_selected_tv_index(0);
    make_tall(&app);
    assert!(tab_to(&app, "tv-detail-tv-1-display-connector"));
    (app, sets)
}

/// Of the connector labels, those of the open list's rows that carry the
/// current-choice mark, top to bottom.
fn marked_options(app: &AppWindow) -> Vec<&'static str> {
    marked_among(app, &CONNECTORS.map(|row| row.1))
}

/// Of `labels`, those of the open list's rows that carry the
/// current-choice mark, top to bottom.
fn marked_among(app: &AppWindow, labels: &[&'static str]) -> Vec<&'static str> {
    let marks: Vec<f32> = ElementHandle::find_by_element_id(app, "SelectRow::mark")
        .map(|mark| mark.absolute_position().y + mark.size().height / 2.0)
        .collect();
    let (top, bottom, _) = flyout_rect(app);
    labels
        .iter()
        .copied()
        .filter(|label| {
            ElementHandle::find_by_accessible_label(app, label).any(|text| {
                let (y, height) = (text.absolute_position().y, text.size().height);
                y >= top
                    && y + height <= bottom
                    && marks.iter().any(|mark| (y..y + height).contains(mark))
            })
        })
        .collect()
}

#[test]
fn the_connector_list_marks_automatic_while_nothing_is_set() {
    i_slint_backend_testing::init_no_event_loop();
    // The button names the match in effect, which is no option's label.
    let (app, sets) = boot_on_connector_select("", "pci-0000:01:00.0/HDMI-A-1");
    press(&app, Key::Return);
    assert_eq!(marked_options(&app), ["Automatic"]);
    press(&app, Key::Return);
    assert_eq!(
        sets.borrow().as_slice(),
        [("tv-1".to_string(), String::new())],
        "the cursor started on the marked row"
    );
}

#[test]
fn the_connector_list_opens_on_a_set_connector_and_return_keeps_it() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, sets) =
        boot_on_connector_select("pci-0000:01:00.0/HDMI-A-2", "pci-0000:01:00.0/HDMI-A-2");
    press(&app, Key::Return);
    assert_eq!(marked_options(&app), ["HDMI-A-2 · LG TV SSCR2"]);
    press(&app, Key::Return);
    assert_eq!(
        sets.borrow().as_slice(),
        [("tv-1".to_string(), "pci-0000:01:00.0/HDMI-A-2".to_string())],
        "Return on the open list confirms the connector already set"
    );
}

#[test]
fn the_connector_list_marks_nothing_for_a_connector_not_found() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, sets) = boot_on_connector_select("pci-0000:01:00.0/HDMI-A-3", "");
    press(&app, Key::Return);
    assert!(
        option_in_flyout(&app, "Automatic"),
        "the list is open on its options"
    );
    assert_eq!(marked_options(&app), [] as [&str; 0]);
    // No row has the cursor, so Return closes the list without a pick.
    press(&app, Key::Return);
    assert!(sets.borrow().is_empty(), "the setting is left alone");
    assert!(
        ElementHandle::find_by_element_id(&app, "SelectOverlay::flyout")
            .next()
            .is_none(),
        "Return closed the list"
    );
    // Down from no cursor takes the first row.
    press(&app, Key::Return);
    press(&app, Key::DownArrow);
    press(&app, Key::DownArrow);
    press(&app, Key::Return);
    assert_eq!(
        sets.borrow().as_slice(),
        [("tv-1".to_string(), "pci-0000:01:00.0/HDMI-A-1".to_string())]
    );
}

const CONNECTOR_SELECT: &str = "tv-detail-tv-1-display-connector";
const CONNECTOR_RESET: &str = "tv-detail-tv-1-display-connector-reset";
const CONNECTOR_HELP: &str = "tv-detail-tv-1-help-display-connector";

/// The reset glyph is a stop of the Connector row between the select and
/// the "i" while the TV has a match to forget. Return on it clears the
/// connector, which the daemon takes as forgetting its match too, and
/// focus goes to the select first, since the glyph is on its way out.
/// With the match gone the row reads plain Automatic and has no glyph,
/// and a match made afresh brings the glyph back.
#[test]
fn the_connector_reset_forgets_a_remembered_match() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, sets) = boot_on_connector_select("", "pci-0000:01:00.0/HDMI-A-1");
    let reset = find_by_accessible_id(&app, CONNECTOR_RESET).expect("the glyph renders");
    assert_eq!(
        reset.accessible_label().as_deref(),
        Some("Forget the connector and match again")
    );
    press(&app, Key::RightArrow);
    assert!(ring_on(&app, CONNECTOR_RESET), "Right reached the glyph");
    press(&app, Key::RightArrow);
    assert!(
        ring_on(&app, CONNECTOR_HELP),
        "the \"i\" stays the last stop"
    );
    press(&app, Key::LeftArrow);
    assert!(
        ring_on(&app, CONNECTOR_RESET),
        "Left came back to the glyph"
    );

    press(&app, Key::Return);
    assert_eq!(
        sets.borrow().as_slice(),
        [("tv-1".to_string(), String::new())]
    );
    assert!(ring_on(&app, CONNECTOR_SELECT), "focus is on the select");

    // The daemon's answer: no match until the probe has made one.
    let show = |matched: &str| {
        // In place, as a reconcile writes a TV that changed.
        app.get_tvs().set_row_data(
            0,
            TvViewModel {
                uuid: SharedString::from("tv-1"),
                name: SharedString::from("TV tv-1"),
                connected: true,
                desktop_connector: SharedString::from(matched),
                connector_name: SharedString::from(matched.rsplit('/').next().unwrap_or_default()),
                ..Default::default()
            },
        );
        settle();
    };
    show("");
    assert!(find_by_accessible_id(&app, CONNECTOR_RESET).is_none());
    assert!(
        ElementHandle::find_by_accessible_label(&app, "Automatic")
            .next()
            .is_some(),
        "the row names no connector between the forgetting and the new match"
    );
    assert!(ring_on(&app, CONNECTOR_SELECT), "the select kept focus");
    press(&app, Key::RightArrow);
    assert!(ring_on(&app, CONNECTOR_HELP), "Right skips the empty slot");
    press(&app, Key::LeftArrow);
    assert!(ring_on(&app, CONNECTOR_SELECT));

    show("pci-0000:01:00.0/HDMI-A-2");
    assert!(
        ElementHandle::find_by_accessible_label(&app, "Automatic (HDMI-A-2)")
            .next()
            .is_some()
    );
    assert!(
        ring_on(&app, CONNECTOR_SELECT),
        "a new match moves no focus"
    );
    press(&app, Key::RightArrow);
    assert!(ring_on(&app, CONNECTOR_RESET), "the glyph is back");
}

/// A connector that is set has the glyph whether or not the PC has that
/// connector, and a click on it clears the setting.
#[test]
fn the_connector_reset_clears_a_set_connector() {
    i_slint_backend_testing::init_no_event_loop();
    for matched in ["pci-0000:01:00.0/HDMI-A-3", ""] {
        let (app, sets) = boot_on_connector_select("pci-0000:01:00.0/HDMI-A-3", matched);
        let reset = find_by_accessible_id(&app, CONNECTOR_RESET).expect("the glyph renders");
        reset.invoke_accessible_default_action();
        settle();
        assert_eq!(
            sets.borrow().as_slice(),
            [("tv-1".to_string(), String::new())],
            "match in effect: {matched:?}"
        );
    }
}

/// With no connector set and none matched there is nothing to forget:
/// the row has no glyph, and its slot is no stop.
#[test]
fn the_connector_row_has_no_reset_with_nothing_to_forget() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, sets) = boot_on_connector_select("", "");
    assert!(find_by_accessible_id(&app, CONNECTOR_RESET).is_none());
    press(&app, Key::RightArrow);
    assert!(ring_on(&app, CONNECTOR_HELP));
    assert!(sets.borrow().is_empty());
}

const INPUTS: [&str; 2] = ["HDMI_1", "HDMI_2"];

/// Every `(tv, input)` a test's input select sent.
type InputPicks = Rc<RefCell<Vec<(String, String)>>>;

/// The detail of one TV with [`INPUTS`], `current` as the input it shows
/// and `primary` as its primary input ("" for none), focus on the select
/// of the row keyed `row`, and what the Current and the Primary select
/// send.
fn boot_on_input_select(
    current: &str,
    primary: &str,
    row: &str,
) -> (AppWindow, InputPicks, InputPicks) {
    boot_on_select_of(&INPUTS, current, primary, row)
}

/// [`boot_on_input_select`], for a TV with `inputs`.
fn boot_on_select_of(
    inputs: &[&str],
    current: &str,
    primary: &str,
    row: &str,
) -> (AppWindow, InputPicks, InputPicks) {
    let app = boot_tvs(&["tv-1"]);
    bind_key_router(&app);
    app.set_tvs(ModelRc::new(VecModel::from(vec![TvViewModel {
        uuid: SharedString::from("tv-1"),
        name: SharedString::from("TV tv-1"),
        connected: true,
        has_input: true,
        available_input_ids: ModelRc::new(VecModel::from(
            inputs
                .iter()
                .copied()
                .map(SharedString::from)
                .collect::<Vec<_>>(),
        )),
        current_input: SharedString::from(current),
        primary_input: SharedString::from(primary),
        ..Default::default()
    }])));
    let daemon = app.global::<Daemon>();
    let (switched, set) = (InputPicks::default(), InputPicks::default());
    let sink = switched.clone();
    daemon.on_switch_input(move |tv, input| {
        sink.borrow_mut().push((tv.to_string(), input.to_string()));
    });
    let sink = set.clone();
    daemon.on_set_primary_input(move |tv, input| {
        sink.borrow_mut().push((tv.to_string(), input.to_string()));
    });
    app.set_selected_tv_index(0);
    make_tall(&app);
    assert!(tab_to(&app, &format!("tv-detail-tv-1-{row}")));
    (app, switched, set)
}

/// The dash an unset input shows is no option: the list opens with
/// nothing marked and no cursor, so Return closes it and changes nothing.
#[test]
fn an_input_list_marks_nothing_while_no_input_is_set() {
    i_slint_backend_testing::init_no_event_loop();
    for row in ["current-input", "primary-input"] {
        let (app, switched, set) = boot_on_input_select("", "", row);
        press(&app, Key::Return);
        assert!(option_in_flyout(&app, "HDMI_1"), "{row}: the list is open");
        assert_eq!(marked_among(&app, &INPUTS), [] as [&str; 0], "{row}");
        press(&app, Key::Return);
        assert!(
            switched.borrow().is_empty() && set.borrow().is_empty(),
            "{row}: Return picked no input"
        );
        assert!(
            ElementHandle::find_by_element_id(&app, "SelectOverlay::flyout")
                .next()
                .is_none(),
            "{row}: Return closed the list"
        );
        // Down from no cursor takes the first row.
        press(&app, Key::Return);
        press(&app, Key::DownArrow);
        press(&app, Key::Return);
        let pick = [("tv-1".to_string(), "HDMI_1".to_string())];
        let (sent, silent) = if row == "current-input" {
            (&switched, &set)
        } else {
            (&set, &switched)
        };
        assert_eq!(sent.borrow().as_slice(), pick, "{row}");
        assert!(silent.borrow().is_empty(), "{row}");
    }
}

#[test]
fn an_input_list_opens_on_the_input_in_effect() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, switched, _) = boot_on_input_select("HDMI_2", "HDMI_1", "current-input");
    press(&app, Key::Return);
    assert_eq!(marked_among(&app, &INPUTS), ["HDMI_2"]);
    press(&app, Key::Return);
    assert_eq!(
        switched.borrow().as_slice(),
        [("tv-1".to_string(), "HDMI_2".to_string())],
        "the cursor started on the current input"
    );

    let (app, _, set) = boot_on_input_select("HDMI_1", "HDMI_2", "primary-input");
    press(&app, Key::Return);
    assert_eq!(marked_among(&app, &INPUTS), ["HDMI_2"]);
    press(&app, Key::Return);
    assert_eq!(
        set.borrow().as_slice(),
        [("tv-1".to_string(), "HDMI_2".to_string())],
        "the cursor started on the primary input"
    );
}

const MANY_INPUTS: [&str; 10] = [
    "IN_1", "IN_2", "IN_3", "IN_4", "IN_5", "IN_6", "IN_7", "IN_8", "IN_9", "IN_10",
];

/// A list longer than its flyout, whose key is no option, opens at its
/// top with nothing marked, wherever the list before it opened; the keys
/// go on from its first row.
#[test]
fn a_long_list_with_no_current_option_opens_at_its_top() {
    i_slint_backend_testing::init_no_event_loop();
    let (app, switched, set) = boot_on_select_of(&MANY_INPUTS, "IN_9", "", "current-input");
    // The Current list opens scrolled down to its value.
    press(&app, Key::Return);
    assert!(
        option_in_flyout(&app, "IN_9") && !option_in_flyout(&app, "IN_1"),
        "the list of a set input opens past its first rows"
    );
    press(&app, Key::Escape);

    assert!(tab_to(&app, "tv-detail-tv-1-primary-input"));
    press(&app, Key::Return);
    assert!(
        option_in_flyout(&app, "IN_1") && !option_in_flyout(&app, "IN_9"),
        "the list of an unset input opens on its first rows"
    );
    assert_eq!(marked_among(&app, &MANY_INPUTS), [] as [&str; 0]);
    // Up from no cursor takes the first row, as Down does.
    press(&app, Key::UpArrow);
    press(&app, Key::Return);
    assert_eq!(
        set.borrow().as_slice(),
        [("tv-1".to_string(), "IN_1".to_string())]
    );

    // The cursor walks the whole list from there, keeping itself in view.
    press(&app, Key::Return);
    for _ in 0..MANY_INPUTS.len() {
        press(&app, Key::DownArrow);
    }
    assert!(
        option_in_flyout(&app, "IN_10"),
        "the last row came into view"
    );
    press(&app, Key::Return);
    assert_eq!(
        set.borrow().last(),
        Some(&("tv-1".to_string(), "IN_10".to_string()))
    );
    assert!(
        switched.borrow().is_empty(),
        "the Current list sent nothing"
    );
}
