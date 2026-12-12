//! Helpers shared by the GUI element-tree suites: `accessible-id` finders
//! and a key driver for the testing backend (docs/testing.md, "GUI
//! testing").

use std::ops::ControlFlow;
use std::time::Duration;

use i_slint_backend_testing::{ElementHandle, ElementQuery};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, SharedString};
use tisvlay_gui::AppWindow;

/// Find the (single) widget whose `accessible-id` matches. The testing
/// backend ships `find_by_accessible_label` and `find_by_element_id` but
/// no `find_by_accessible_id`; we reach for the property via
/// `match_predicate` until upstream adds a direct finder.
///
/// Slint propagates accessibility properties to descendants, so the
/// underlying query returns one hit per matching descendant —
/// conceptually all the same widget. Take the first; callers wanting
/// to assert "exactly one widget set this ID" can use [`count_by_id`]
/// instead.
pub(crate) fn find_by_accessible_id(app: &AppWindow, id: &str) -> Option<ElementHandle> {
    query_by_id(app, id).find_first()
}

/// Like [`find_by_accessible_id`] but returns the count of distinct
/// *descendants* reporting that ID. Useful only for "is this widget
/// rendered or not" assertions; a single rendered widget yields >1.
pub(crate) fn count_by_id(app: &AppWindow, id: &str) -> usize {
    query_by_id(app, id).find_all().len()
}

fn query_by_id(app: &AppWindow, id: &str) -> ElementQuery {
    let id = id.to_string();
    ElementQuery::from_root(app)
        .match_descendants()
        .match_predicate(move |e| e.accessible_id().as_deref() == Some(id.as_str()))
}

/// The panes, one of which the window shows beside its sidebar.
const PANES: [&str; 4] = ["TvsPane", "ProfilesPane", "SettingsPane", "AboutPane"];

/// What the pane shown draws where it can't be seen or read whole: a
/// focusable or a text past the window's left or right edge, in one walk
/// of what is shown, and a control's text past the control's own edges,
/// as a label squeezed out of its button is. Each by its element and the
/// last `accessible-id` the walk passed. The pane alone, as it is what a
/// narrower window narrows: the sidebar keeps its width whatever the
/// window's.
///
/// The walk, as every query, passes over what isn't shown, so a window
/// checked with it is made tall enough that nothing scrolls.
pub(crate) fn overruns(app: &AppWindow, width: f32) -> Vec<String> {
    let pane = ElementQuery::from_root(app)
        .match_descendants()
        .match_predicate(|element| {
            element
                .type_name()
                .is_some_and(|kind| PANES.contains(&kind.as_str()))
        })
        .find_first()
        .expect("the window shows a pane");
    let mut named = String::new();
    let mut controls = Vec::new();
    let mut out = Vec::new();
    pane.visit_descendants(|element: ElementHandle| {
        if let Some(id) = element.accessible_id().filter(|id| !id.is_empty()) {
            named = id.to_string();
        }
        let kind = element.type_name().unwrap_or_default();
        let (left, right) = edges(&element);
        if matches!(kind.as_str(), "Text" | "FocusScope" | "TextInput")
            && (left < -0.5 || right > width + 0.5)
        {
            let element = element.id().unwrap_or_default();
            out.push(format!(
                "{kind} {element} after {named} spans {left} to {right}"
            ));
        }
        if element
            .bases()
            .is_some_and(|mut bases| bases.any(|base| base == "Focusable"))
        {
            controls.push((element, named.clone()));
        }
        ControlFlow::<()>::Continue(())
    });
    for (control, named) in controls {
        let (from, to) = edges(&control);
        // A `SlideText`'s label is as wide as its text, and slides
        // through the clip around it to show what doesn't fit.
        for text in control
            .query_descendants()
            .match_type_name("Text")
            .match_predicate(|text| text.id().is_none_or(|id| id != "SlideText::label"))
            .find_all()
        {
            let (left, right) = edges(&text);
            if left < from - 0.5 || right > to + 0.5 {
                let kind = control.type_name().unwrap_or_default();
                out.push(format!(
                    "a text of {kind} {named} spans {left} to {right}, past its {from} to {to}"
                ));
            }
        }
    }
    out
}

/// An element's left and right edges in the window.
pub(crate) fn edges(element: &ElementHandle) -> (f32, f32) {
    let left = element.absolute_position().x;
    (left, left + element.size().width)
}

/// Press and release one key on the app's window, then [`settle`].
///
/// Dispatch is synchronous: Slint routes the key through the focused
/// item's capture and bubble handlers and applies its own Tab traversal
/// before this returns, so a test can assert right after. Focus is read
/// through the focused control's ring (`navigation.rs`'s `ring_on`), or
/// through what the control does on Return or on typed text.
pub(crate) fn press(app: &AppWindow, key: Key) {
    press_text(app, key.into());
}

/// [`press`] for text a keyboard would type (one character, or a Slint
/// key name already converted).
pub(crate) fn press_text(app: &AppWindow, text: SharedString) {
    let window = app.window();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
    settle();
}

/// One wheel notch at a window position, in logical pixels: a negative
/// `delta_y` scrolls the content under the pointer down, as a wheel
/// turned toward the user does. Then [`settle`].
pub(crate) fn scroll_at(app: &AppWindow, x: f32, y: f32, delta_y: f32) {
    app.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(x, y),
        delta_x: 0.0,
        delta_y,
    });
    settle();
}

/// Shift+Tab, the way a keyboard or a gamepad's left shoulder sends it:
/// Shift held around a Tab. Slint turns that into backtab itself; the
/// `Backtab` key code never arrives from a real window.
pub(crate) fn press_shift_tab(app: &AppWindow) {
    let window = app.window();
    let shift: SharedString = Key::Shift.into();
    let tab: SharedString = Key::Tab.into();
    window.dispatch_event(WindowEvent::KeyPressed {
        text: shift.clone(),
    });
    window.dispatch_event(WindowEvent::KeyPressed { text: tab.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text: tab });
    window.dispatch_event(WindowEvent::KeyReleased { text: shift });
    settle();
}

/// Alt held around `key`, as a keyboard sends the history's shortcuts.
pub(crate) fn press_alt(app: &AppWindow, key: Key) {
    let window = app.window();
    let alt: SharedString = Key::Alt.into();
    let key: SharedString = key.into();
    window.dispatch_event(WindowEvent::KeyPressed { text: alt.clone() });
    window.dispatch_event(WindowEvent::KeyPressed { text: key.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text: key });
    window.dispatch_event(WindowEvent::KeyReleased { text: alt });
    settle();
}

/// Run the deferred work a key may have queued: advance the backend's
/// mock clock past a frame and fire due timers, so zero-interval timers
/// (deferred focus, synthesized keys) have run before the test asserts.
pub(crate) fn settle() {
    elapse(16);
}

/// Advance the backend's mock clock by `millis` and run what came due:
/// timers, and animations such as a wheel scroll's (180 ms in Slint's
/// Flickable), which [`settle`]'s one frame leaves mid-flight.
pub(crate) fn elapse(millis: u64) {
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(millis));
    slint::platform::update_timers_and_animations();
}
