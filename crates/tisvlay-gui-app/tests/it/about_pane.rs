//! Layer-B smoke tests for the About pane rendering surface.
//!
//! Uses `i_slint_backend_testing::init_no_event_loop()` so multiple
//! `#[test]` functions can share this binary. No event loop, no
//! pixels — just element-tree queries against the rendered Slint
//! component graph.
//!
//! Imports the `AppWindow` and row types from the `tisvlay_gui`
//! library target.

use i_slint_backend_testing::ElementHandle;
use slint::{ModelRc, SharedString, VecModel};
use tisvlay_gui::{AboutComponentRow, AppWindow, Pane, ServiceHealth};

use crate::support::{count_by_id, find_by_accessible_id};

/// Pre-canned multi-row state mirroring `about::make_about_components`'s
/// production output. Inlined rather than calling the library's
/// helper because the helper takes a `PeerInfo` (a real D-Bus probe
/// result); tests want full control over the synthetic shape.
fn make_synthetic_components() -> Vec<AboutComponentRow> {
    let row =
        |name: &str, friendly: &str, bus: &str, online: bool, version: &str| AboutComponentRow {
            name: SharedString::from(name),
            friendly_name: SharedString::from(friendly),
            bus_address: SharedString::from(bus),
            description: SharedString::from(""),
            version: SharedString::from(version),
            health: if online {
                ServiceHealth::Ok
            } else {
                ServiceHealth::Offline
            },
            online,
            chip: SharedString::from(if online {
                format!("v{version}")
            } else {
                "offline".to_string()
            }),
            tip: SharedString::from(""),
            config_path: SharedString::from(""),
        };
    vec![
        row(
            "tisvlay-daemon",
            "Daemon",
            "(tisvlay/main/alive/daemon)",
            true,
            "0.1.0",
        ),
        row(
            "tisvlay-session",
            "Session",
            "(tisvlay/main/user/alive/session)",
            true,
            "0.1.0",
        ),
        row(
            "tisvlay-tray",
            "Tray",
            "(tisvlay/main/user/alive/tray)",
            false,
            "",
        ),
        row(
            "tisvlay-gui",
            "GUI",
            "(io.github.tisvlay.TisVlay)",
            true,
            "0.1.0",
        ),
        row("tisvlay", "CLI", "", true, "0.1.0"),
    ]
}

/// Construct an `AppWindow` with the About pane active and a
/// synthetic COMPONENTS model pushed in. Callers do their queries
/// against the resulting handle.
fn boot_app_with_about_active() -> AppWindow {
    let app = AppWindow::new().expect("AppWindow::new");
    app.set_about_components(ModelRc::new(VecModel::from(make_synthetic_components())));
    app.set_gui_version(SharedString::from("0.1.0"));
    app.set_active_pane(Pane::About);
    app
}

#[test]
fn about_diagnostics_button_is_findable_by_accessible_id() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_app_with_about_active();

    let elem = find_by_accessible_id(&app, "about-diagnostics-button")
        .expect("Diagnostics button should be findable by accessible-id");
    assert_eq!(
        elem.accessible_label().as_deref(),
        Some("Diagnostics"),
        "Diagnostics button should announce its label for screen readers"
    );
}

#[test]
fn about_pane_top_action_buttons_are_findable() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_app_with_about_active();

    for id in [
        "about-version-chip",
        "about-diagnostics-button",
        "about-issue-button",
        "about-notices-button",
    ] {
        assert!(
            find_by_accessible_id(&app, id).is_some(),
            "About-pane element `{id}` should render when the pane is active"
        );
    }
}

#[test]
fn per_component_config_buttons_render_for_peers_with_bus_address() {
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_app_with_about_active();

    // Synthetic state has a wire identity set on daemon / session / tray /
    // gui (all four daemons), but config_path empty. The IconBtn
    // renders for every row with a bus_address; `enabled: false`
    // when config_path is empty. Test focuses on render presence,
    // not enabled state.
    for component in [
        "tisvlay-daemon",
        "tisvlay-session",
        "tisvlay-tray",
        "tisvlay-gui",
    ] {
        let id = format!("about-component-{component}-config-button");
        assert!(
            find_by_accessible_id(&app, &id).is_some(),
            "Config button `{id}` should render for the peer-with-bus-address row"
        );
    }

    // CLI row has empty bus_address, so its Config button is gated
    // out per `if entry.bus_address != ""` in about_pane.slint.
    assert_eq!(
        count_by_id(&app, "about-component-tisvlay-config-button"),
        0,
        "CLI row has no bus_address, so no Config button should render"
    );
}

#[test]
fn sidebar_nav_items_are_findable_by_accessible_id() {
    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");

    for id in [
        "sidebar-tvs",
        "sidebar-profiles",
        "sidebar-settings",
        "sidebar-about",
        "sidebar-reload",
    ] {
        assert!(
            find_by_accessible_id(&app, id).is_some(),
            "sidebar element `{id}` should render"
        );
    }
}

#[test]
fn diagnostics_button_announces_label_via_accessibility_surface() {
    // Cross-check: the screen-reader label (find_by_accessible_label)
    // resolves to the same widget as the test selector
    // (find_by_accessible_id).
    i_slint_backend_testing::init_no_event_loop();
    let app = boot_app_with_about_active();

    let by_label_first = ElementHandle::find_by_accessible_label(&app, "Diagnostics")
        .next()
        .expect("the Diagnostics label should resolve to at least one element");
    let by_id_first = find_by_accessible_id(&app, "about-diagnostics-button")
        .expect("the Diagnostics button should resolve by accessible-id");
    assert_eq!(
        by_label_first.absolute_position(),
        by_id_first.absolute_position(),
        "the label-found and id-found elements should be the same widget"
    );
}

/// A click on a chip that has only a tip gives it no focus, and so it
/// reports none: the keys go on from the stop that has it, in its
/// column.
#[test]
fn a_click_on_a_chip_that_only_has_a_tip_leaves_the_keys_where_they_were() {
    use slint::ComponentHandle;
    use slint::platform::{PointerEventButton, WindowEvent};
    use tisvlay_gui::Nav;

    use crate::support::settle;

    i_slint_backend_testing::init_no_event_loop();
    let app = AppWindow::new().expect("AppWindow::new");
    let mut components = make_synthetic_components();
    components[0].chip = SharedString::from("v9.9.9");
    components[0].tip = SharedString::from("The daemon's release");
    app.set_about_components(ModelRc::new(VecModel::from(components)));
    app.set_gui_version(SharedString::from("0.1.0"));
    app.set_active_pane(Pane::About);
    // Tall enough that the components' rows are in view.
    app.window()
        .set_size(slint::LogicalSize::new(1000.0, 1600.0));
    app.show().expect("the testing backend shows a window");
    app.invoke_focus_active_sidebar_item();
    settle();
    let nav = app.global::<Nav>();
    let (focused, column) = (nav.get_focus_id(), nav.get_column());
    assert_eq!(column, 0, "the keys are on the sidebar");

    let chip = ElementHandle::find_by_accessible_label(&app, "v9.9.9")
        .next()
        .expect("the daemon's row has a chip");
    let (at, size) = (chip.absolute_position(), chip.size());
    let position = slint::LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0);
    let button = PointerEventButton::Left;
    app.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    app.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    settle();
    assert_eq!(nav.get_focus_id(), focused);
    assert_eq!(nav.get_column(), 0);
}
