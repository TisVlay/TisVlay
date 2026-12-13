//! Browser-style back/forward navigation for the sidebar panes.
//!
//! Every pane change funnels through one Rust-owned history stack so
//! Alt+Left/Right (a top-level `FocusScope` in `main.slint`) and the
//! mouse back/forward buttons (a winit event hook in `lib.rs`) can
//! replay it. Each entry remembers the pane *and* the master/detail
//! selection active there, so going back restores the exact TV or
//! profile you were viewing — including after a cross-pane click-through
//! (the Profiles "Used by" chip → a TV; a TV's profile pencil → a
//! profile).
//!
//! [`wire_history`] returns the [`NavHandles`] the rest of the app needs:
//! `lib.rs`'s two click-throughs record history through `go_*`, and the
//! winit mouse-button hook replays it through `back` / `forward`. The
//! `apply` closure here is the only writer of `AppWindow.active-pane`.
//!
//! A TV config edit shows on the TVs pane only, in its TV's detail, so
//! a move to another pane ends it first, and so does a history step to
//! another TV's entry: every move asks `EditPane.holds-nav` before it
//! touches the history. A clean draft is dropped and the move goes on.
//! One with changes holds the move back, the TVs pane asks whether to
//! discard them, and `EditPane.resume-nav` carries the held move out.
//! A move declined leaves the history as it was, cursor included.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use slint::{ComponentHandle, Model, SharedString};
use tisvlay::{DaemonClient, SessionClient};
use tokio::sync::RwLock;
use tracing::warn;

use crate::profiles::{self, EditorKind, ProfileEditor};
use crate::{AppWindow, EditPane, Nav, Pane, ProfileKind, ProfileRow, Profiles, Select};

/// The master/detail selection captured alongside a pane.
#[derive(Clone, PartialEq)]
enum NavSel {
    /// Settings / About — nothing to restore.
    None,
    /// TVs pane — selected TV by uuid (empty = nothing selected).
    Tv(SharedString),
    /// Profiles pane — selected (kind, uuid).
    Profile(ProfileKind, SharedString),
}

struct NavEntry {
    pane: Pane,
    sel: NavSel,
    /// Where focus was when this page was left: the anchor of the stop
    /// that triggered the move (`Nav.focus-seq`, and its `accessible-id`,
    /// which survives the pane's re-creation; a profile pencil, a
    /// "used by" link), and its column (`Nav.column`: sidebar, list or
    /// detail) for when that stop is gone, so coming back puts focus
    /// where it was rather than leaving a remote with nothing focused.
    anchor: i32,
    anchor_id: SharedString,
    column: i32,
    /// Reached through a click-through rather than the sidebar: Escape
    /// on the sidebar goes back from such a page.
    click_through: bool,
}

/// The focus position a history entry stores for its return: where
/// focus was as the move off its page was asked.
struct Return {
    anchor: i32,
    anchor_id: SharedString,
    column: i32,
}

impl Return {
    /// The stop with this anchor, id and column. A page left through the
    /// sidebar keeps no stop: the item focused by then is the
    /// destination's (it navigates from its focus-in), and focusing it on
    /// the way back would navigate forward again. The column fallback
    /// focuses the active item instead.
    fn new(anchor: i32, anchor_id: SharedString, column: i32) -> Self {
        if column == 0 {
            return Self {
                anchor: -1,
                anchor_id: SharedString::default(),
                column: 0,
            };
        }
        Self {
            anchor,
            anchor_id,
            column,
        }
    }

    /// The stop that has focus, or the opener of the dialog it's in: the
    /// dialog's own controls are hidden by the time a step comes back.
    fn at_focus(app: &AppWindow) -> Self {
        let nav = app.global::<Nav>();
        if nav.get_focus_seq() == nav.get_dialog_focus_seq() {
            return Self::new(
                nav.get_dialog_opener_anchor(),
                nav.get_dialog_opener_id(),
                nav.get_dialog_opener_column(),
            );
        }
        Self::new(nav.get_focus_seq(), nav.get_focus_id(), nav.get_column())
    }
}

struct NavHistory {
    entries: Vec<NavEntry>,
    cursor: usize,
}

impl NavHistory {
    fn navigate(
        &mut self,
        app: &AppWindow,
        pane: Pane,
        sel: NavSel,
        click_through: bool,
        from: Return,
    ) -> bool {
        let cur = self.cursor;
        let cur_pane = self.entries[cur].pane;
        self.entries[cur].sel = read_current_sel(app, cur_pane);
        self.entries[cur].leave_from(from);
        if self.entries[cur].pane == pane && self.entries[cur].sel == sel {
            return false;
        }
        self.entries.truncate(cur + 1);
        self.entries.push(NavEntry {
            pane,
            sel,
            anchor: -1,
            anchor_id: SharedString::default(),
            column: 0,
            click_through,
        });
        self.cursor = self.entries.len() - 1;
        true
    }

    /// The entry one step away, if the history reaches that far.
    fn neighbor(&self, forward: bool) -> Option<usize> {
        if forward {
            (self.cursor + 1 < self.entries.len()).then_some(self.cursor + 1)
        } else {
            self.cursor.checked_sub(1)
        }
    }

    /// The pane and selection a step would show.
    fn peek(&self, forward: bool) -> Option<(Pane, &NavSel)> {
        self.neighbor(forward)
            .map(|next| (self.entries[next].pane, &self.entries[next].sel))
    }

    /// Move one step through the history: the destination's pane,
    /// selection and the focus position to return to there.
    fn step(
        &mut self,
        app: &AppWindow,
        forward: bool,
        from: Return,
    ) -> Option<(Pane, NavSel, Return)> {
        let cur = self.cursor;
        let next = self.neighbor(forward)?;
        let cur_pane = self.entries[cur].pane;
        self.entries[cur].sel = read_current_sel(app, cur_pane);
        self.entries[cur].leave_from(from);
        self.cursor = next;
        let entry = &self.entries[next];
        Some((
            entry.pane,
            entry.sel.clone(),
            Return {
                anchor: entry.anchor,
                anchor_id: entry.anchor_id.clone(),
                column: entry.column,
            },
        ))
    }

    /// Whether Escape on the sidebar has a click-through to go back from.
    fn click_through_back(&self) -> bool {
        self.cursor > 0 && self.entries[self.cursor].click_through
    }
}

impl NavEntry {
    /// Record where focus was as the move off this page was asked.
    fn leave_from(&mut self, from: Return) {
        self.anchor = from.anchor;
        self.anchor_id = from.anchor_id;
        self.column = from.column;
    }
}

/// After a history step, put focus back where it was on that page:
/// the stop that triggered the move, through its anchor, or its column
/// when that stop is gone (the shell's anchor fallback). A tick later:
/// the pane was just re-created, and a stop created in the same pass
/// as the request wouldn't see it.
fn restore_return(app: &AppWindow, ret: &Return) {
    let weak = app.as_weak();
    let (anchor, anchor_id, column) = (ret.anchor, ret.anchor_id.clone(), ret.column);
    slint::Timer::single_shot(std::time::Duration::ZERO, move || {
        if let Some(app) = weak.upgrade() {
            app.global::<Nav>()
                .invoke_request_anchor(anchor, anchor_id, column);
        }
    });
}

/// Tell the shell whether Escape on the sidebar goes back.
fn publish_back(app: &AppWindow, history: &NavHistory) {
    app.global::<Nav>()
        .set_click_through_back(history.click_through_back());
}

// `Rc<dyn Fn>` aliases for the navigation closures — readable call sites
// with clippy's `type_complexity` lint satisfied in one place.
type ApplyFn = Rc<dyn Fn(&AppWindow, Pane, &NavSel)>;
type GoFn = Rc<dyn Fn(&AppWindow, Pane, NavSel, bool, Return)>;
type StepFn = Rc<dyn Fn(&AppWindow, bool, Return)>;
/// Shows a TV, by uuid.
pub type GoTvFn = Rc<dyn Fn(&AppWindow, SharedString)>;
/// Shows a profile, by kind and uuid.
pub type GoProfileFn = Rc<dyn Fn(&AppWindow, ProfileKind, SharedString)>;
/// Steps the history.
pub type NavActionFn = Rc<dyn Fn(&AppWindow)>;
/// Reads where the history stands.
pub type NavPositionFn = Rc<dyn Fn() -> NavPosition>;

/// Where the history stands: the entry shown, and how many it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavPosition {
    /// The index of the entry shown.
    pub cursor: usize,
    /// How many entries the history holds, the ones ahead included.
    pub entries: usize,
}

/// A move the open config edit's changes hold back until the discard
/// question is answered.
enum Held {
    Go {
        pane: Pane,
        sel: NavSel,
        click_through: bool,
    },
    Step {
        forward: bool,
    },
}

/// Whether a move to `pane` must wait for the open config edit. The edit
/// shows on the TVs pane, so a move there leaves it to the selection; a
/// move anywhere else drops a clean draft and is held back by one with
/// changes, which raises the discard question.
fn edit_holds(app: &AppWindow, pane: Pane) -> bool {
    pane != Pane::Tvs && app.global::<EditPane>().invoke_holds_nav()
}

/// Whether a history step to `pane` showing `sel` must wait for the open
/// config edit: a step to another pane, as [`edit_holds`] has it, and one
/// to a TVs-pane entry that selects another TV than the edited one, or
/// none. The step moves the cursor with the selection, so it is asked
/// here, before either moves, where a selection moved on the pane itself
/// is taken back by the shell's watch.
fn edit_holds_step(app: &AppWindow, pane: Pane, sel: &NavSel) -> bool {
    let edit = app.global::<EditPane>();
    let leaves = match sel {
        NavSel::Tv(uuid) if pane == Pane::Tvs => *uuid != edit.get_tv_uuid(),
        _ => pane != Pane::Tvs,
    };
    leaves && edit.invoke_holds_nav()
}

/// Navigation entry points used by `lib.rs`: the cross-pane
/// click-throughs record history through `go_*`, and the winit
/// mouse-button hook replays it through `back` / `forward`.
pub struct NavHandles {
    /// Show a TV on the TVs pane, as a click-through.
    pub go_tv: GoTvFn,
    /// Show a profile on the Profiles pane, as a click-through.
    pub go_profile: GoProfileFn,
    /// One step back through the history, as the mouse's back button
    /// takes it: nothing while `nav-enabled` is off.
    pub back: NavActionFn,
    /// One step forward through the history, as the mouse's forward
    /// button takes it: nothing while `nav-enabled` is off.
    pub forward: NavActionFn,
    /// Where the history stands.
    pub position: NavPositionFn,
}

impl std::fmt::Debug for NavHandles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NavHandles").finish_non_exhaustive()
    }
}

/// [`wire_history`], selecting a profile the way the master list does:
/// its row and header, then the editor's fetch from the services.
pub(crate) fn wire(
    app: &AppWindow,
    daemon: Arc<DaemonClient>,
    session: Arc<RwLock<Option<SessionClient>>>,
    editor: ProfileEditor,
) -> NavHandles {
    wire_history(app, move |app, kind, uuid| {
        select_profile_in_ui(app, &daemon, &session, &editor, kind, uuid);
    })
}

/// Wire the `navigate` / `nav-back` / `nav-forward` Slint callbacks to a
/// fresh history seeded at the current pane, and `EditPane.resume-nav`
/// to the move an edit held back, and hand back the entry points the
/// rest of the app drives navigation through. `select_profile` shows a
/// profile once the Profiles pane is up.
pub fn wire_history(
    app: &AppWindow,
    select_profile: impl Fn(&AppWindow, ProfileKind, SharedString) + 'static,
) -> NavHandles {
    let history = Rc::new(RefCell::new(NavHistory {
        entries: vec![NavEntry {
            pane: app.get_active_pane(),
            sel: NavSel::None,
            anchor: -1,
            anchor_id: SharedString::default(),
            column: 0,
            click_through: false,
        }],
        cursor: 0,
    }));

    // Set the pane and restore its selection. The sole writer of
    // `active-pane`; never touches history (callers own that). A
    // dropdown's open list is closed first: the mouse's buttons step the
    // history while one is open, and the page left takes the dropdown
    // with it (another pane, or the same one with another detail
    // shown), which would leave the list up with no dropdown to pick for.
    let apply: ApplyFn = Rc::new(move |app: &AppWindow, pane: Pane, sel: &NavSel| {
        app.global::<Select>().invoke_close();
        app.set_active_pane(pane);
        match sel {
            NavSel::Tv(uuid) => app.set_selected_tv_index(resolve_tv_index(app, uuid)),
            NavSel::Profile(kind, uuid) if !uuid.is_empty() => {
                select_profile(app, *kind, uuid.clone());
            }
            _ => {}
        }
    });

    let held: Rc<RefCell<Option<Held>>> = Rc::new(RefCell::new(None));

    // Record a new destination and apply it, unless an edit holds it.
    // The page is left from `from`, where focus was as the move was
    // asked.
    let go: GoFn = {
        let history = history.clone();
        let apply = apply.clone();
        let held = held.clone();
        Rc::new(
            move |app: &AppWindow, pane: Pane, sel: NavSel, click_through: bool, from: Return| {
                if edit_holds(app, pane) {
                    *held.borrow_mut() = Some(Held::Go {
                        pane,
                        sel,
                        click_through,
                    });
                    return;
                }
                let mut history = history.borrow_mut();
                if !history.navigate(app, pane, sel.clone(), click_through, from) {
                    return;
                }
                apply(app, pane, &sel);
                publish_back(app, &history);
                // A click-through opens a detail on the new pane with
                // focus still on the stop that clicked, which the pane
                // switch destroys: land on the detail, a tick later,
                // once the new pane exists to answer (no anchor to
                // match, so the shell's fallback asks for the column).
                if click_through {
                    app.global::<Nav>()
                        .invoke_request_anchor(-1, SharedString::default(), 2);
                }
            },
        )
    };

    // Move one step back (`forward == false`) or forward through the
    // history, capturing the page being left so its selection is current.
    // An edit holds the step like any other move.
    let step: StepFn = {
        let history = history.clone();
        let apply = apply.clone();
        let held = held.clone();
        Rc::new(move |app: &AppWindow, forward: bool, from: Return| {
            let holds = history
                .borrow()
                .peek(forward)
                .is_some_and(|(pane, sel)| edit_holds_step(app, pane, sel));
            if holds {
                *held.borrow_mut() = Some(Held::Step { forward });
                return;
            }
            let mut history = history.borrow_mut();
            if let Some((pane, sel, ret)) = history.step(app, forward, from) {
                // A dialog standing on the page left closes with the step.
                app.global::<Nav>().invoke_history_stepped();
                apply(app, pane, &sel);
                restore_return(app, &ret);
                publish_back(app, &history);
            }
        })
    };

    {
        let go = go.clone();
        let weak = app.as_weak();
        app.on_navigate(move |pane| {
            if let Some(app) = weak.upgrade() {
                let sel = read_current_sel(&app, pane);
                go(&app, pane, sel, false, Return::at_focus(&app));
            }
        });
    }
    {
        let step = step.clone();
        let weak = app.as_weak();
        app.on_nav_back(move || {
            if let Some(app) = weak.upgrade() {
                step(&app, false, Return::at_focus(&app));
            }
        });
    }
    {
        let step = step.clone();
        let weak = app.as_weak();
        app.on_nav_forward(move || {
            if let Some(app) = weak.upgrade() {
                step(&app, true, Return::at_focus(&app));
            }
        });
    }

    // The draft was discarded: carry out the move it held back. The
    // page is left from the stop the question was asked from, its
    // opener, rather than from the dialog's button that answered it,
    // which is hidden by then and would take the focus on the way back.
    // The discard confirm, closing, puts the focus in its opener's
    // column on the pane this shows.
    {
        let go = go.clone();
        let step = step.clone();
        let weak = app.as_weak();
        app.global::<EditPane>()
            .on_resume_nav(move |anchor, anchor_id, column| {
                let Some(app) = weak.upgrade() else {
                    return;
                };
                let from = Return::new(anchor, anchor_id, column);
                let held = held.borrow_mut().take();
                match held {
                    Some(Held::Go {
                        pane,
                        sel,
                        click_through,
                    }) => go(&app, pane, sel, click_through, from),
                    Some(Held::Step { forward }) => step(&app, forward, from),
                    None => {}
                }
            });
    }

    let go_tv: GoTvFn = {
        let go = go.clone();
        Rc::new(move |app, uuid| {
            go(
                app,
                Pane::Tvs,
                NavSel::Tv(uuid),
                true,
                Return::at_focus(app),
            );
        })
    };
    let go_profile: GoProfileFn = {
        let go = go.clone();
        Rc::new(move |app, kind, uuid| {
            go(
                app,
                Pane::Profiles,
                NavSel::Profile(kind, uuid),
                true,
                Return::at_focus(app),
            );
        })
    };
    let back: NavActionFn = {
        let step = step.clone();
        Rc::new(move |app| {
            if app.get_nav_enabled() {
                step(app, false, Return::at_focus(app));
            }
        })
    };
    let forward: NavActionFn = {
        let step = step.clone();
        Rc::new(move |app| {
            if app.get_nav_enabled() {
                step(app, true, Return::at_focus(app));
            }
        })
    };
    let position: NavPositionFn = Rc::new(move || {
        let history = history.borrow();
        NavPosition {
            cursor: history.cursor,
            entries: history.entries.len(),
        }
    });

    NavHandles {
        go_tv,
        go_profile,
        back,
        forward,
        position,
    }
}

/// Index of `uuid` in the live TV model, or -1 when empty / not found
/// (e.g. the TV was removed since the entry was recorded).
pub(crate) fn resolve_tv_index(app: &AppWindow, uuid: &SharedString) -> i32 {
    if uuid.is_empty() {
        return -1;
    }
    let tvs = app.get_tvs();
    for i in 0..tvs.row_count() {
        if tvs.row_data(i).is_some_and(|row| row.uuid == *uuid) {
            return i as i32;
        }
    }
    -1
}

/// Read the selection currently live in the UI for `pane`.
fn read_current_sel(app: &AppWindow, pane: Pane) -> NavSel {
    match pane {
        Pane::Tvs => {
            let idx = app.get_selected_tv_index();
            let uuid = if idx >= 0 {
                app.get_tvs()
                    .row_data(idx as usize)
                    .map(|r| r.uuid)
                    .unwrap_or_default()
            } else {
                SharedString::default()
            };
            NavSel::Tv(uuid)
        }
        Pane::Profiles => {
            let p = app.global::<Profiles>();
            NavSel::Profile(p.get_selected_kind(), p.get_selected_uuid())
        }
        _ => NavSel::None,
    }
}

/// Select a profile in the UI: highlight its master-list row + header,
/// then fetch + populate the editor — the same path the master-list
/// click and the TVs-pane profile pencil use. Selection only; `apply`
/// owns the pane flip.
fn select_profile_in_ui(
    app: &AppWindow,
    daemon: &Arc<DaemonClient>,
    session: &Arc<RwLock<Option<SessionClient>>>,
    editor: &ProfileEditor,
    kind: ProfileKind,
    uuid_str: SharedString,
) {
    let Some(editor_kind) = EditorKind::from_slint(kind) else {
        return;
    };
    let Ok(uuid) = uuid::Uuid::parse_str(&uuid_str) else {
        warn!(uuid = %uuid_str, "nav: malformed profile UUID, ignoring");
        return;
    };
    let profiles_g = app.global::<Profiles>();
    let model = match editor_kind {
        EditorKind::System => profiles_g.get_system(),
        EditorKind::User => profiles_g.get_user(),
    };
    let mut matched_row: Option<ProfileRow> = None;
    for i in 0..model.row_count() {
        if let Some(row) = model.row_data(i)
            && row.uuid == uuid_str
        {
            matched_row = Some(row);
            break;
        }
    }
    profiles_g.set_selected_kind(kind);
    profiles_g.set_selected_uuid(uuid_str);
    if let Some(row) = matched_row {
        profiles_g.set_selected_row(row);
    }

    let daemon = daemon.clone();
    let session = session.clone();
    let editor = editor.clone();
    let weak = app.as_weak();
    tokio::spawn(async move {
        profiles::select(editor, daemon, session, weak, editor_kind, uuid).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TvViewModel;
    use slint::{ModelRc, VecModel};

    fn app_with_selected_tv() -> AppWindow {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().expect("AppWindow::new");
        app.set_tvs(ModelRc::new(VecModel::from(vec![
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
        ])));
        app.set_active_pane(Pane::Tvs);
        app.set_selected_tv_index(1);
        app
    }

    fn history_for(app: &AppWindow) -> NavHistory {
        NavHistory {
            entries: vec![NavEntry {
                pane: app.get_active_pane(),
                sel: NavSel::None,
                anchor: -1,
                anchor_id: SharedString::default(),
                column: 0,
                click_through: false,
            }],
            cursor: 0,
        }
    }

    /// A step through the history closes a dropdown's open list. The
    /// mouse's Back button steps it whatever has the keys, and the page
    /// left takes the dropdown with it: the list would stay over the next
    /// page, its picks going nowhere.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_step_through_the_history_closes_a_dropdowns_open_list() {
        let app = app_with_selected_tv();
        let directory = tisvlay_test::socket_tempdir();
        let daemon = DaemonClient::connect(&directory.path().join("daemon.sock"), "main")
            .await
            .unwrap();
        let _nav = wire(
            &app,
            Arc::new(daemon),
            Arc::new(RwLock::new(None)),
            profiles::new_editor(),
        );
        // Somewhere to go back to.
        app.invoke_navigate(Pane::About);
        app.invoke_navigate(Pane::Tvs);
        let select = app.global::<Select>();
        select.set_open(true);
        app.invoke_nav_back();
        assert_eq!(app.get_active_pane(), Pane::About);
        assert!(!select.get_open());
    }

    #[test]
    fn escape_goes_back_only_from_a_click_through_and_returns_to_its_anchor() {
        let app = app_with_selected_tv();
        let mut history = history_for(&app);
        assert!(
            !history.click_through_back(),
            "nothing to go back to at the start"
        );

        // A sidebar switch isn't a click-through; a profile pencil is.
        assert!(history.navigate(
            &app,
            Pane::About,
            NavSel::None,
            false,
            Return::at_focus(&app)
        ));
        assert!(!history.click_through_back());
        app.set_active_pane(Pane::About);
        app.global::<Nav>()
            .invoke_stop_focused(2, 0, SharedString::from("the-pencil"));
        let anchor = app.global::<Nav>().get_focus_seq();
        assert!(history.navigate(
            &app,
            Pane::Profiles,
            NavSel::Profile(ProfileKind::System, SharedString::from("profile-1")),
            true,
            Return::at_focus(&app),
        ));
        assert!(history.click_through_back());

        // Back lands on the anchor of the stop that clicked through.
        let (pane, _, ret) = history.step(&app, false, Return::at_focus(&app)).unwrap();
        assert!(pane == Pane::About);
        assert_eq!(ret.anchor, anchor);
        assert_eq!(ret.anchor_id, "the-pencil");
        assert_eq!(ret.column, 2);
        assert!(!history.click_through_back());
    }

    #[test]
    fn resolve_tv_index_handles_found_missing_and_empty_ids() {
        let app = app_with_selected_tv();

        assert_eq!(resolve_tv_index(&app, &SharedString::from("tv-2")), 1);
        assert_eq!(resolve_tv_index(&app, &SharedString::from("missing")), -1);
        assert_eq!(resolve_tv_index(&app, &SharedString::default()), -1);
    }

    #[test]
    fn back_and_forward_restore_the_live_tv_selection() {
        let app = app_with_selected_tv();
        let mut history = history_for(&app);

        assert!(history.navigate(
            &app,
            Pane::About,
            NavSel::None,
            false,
            Return::at_focus(&app)
        ));
        app.set_active_pane(Pane::About);
        assert!(history.step(&app, false, Return::at_focus(&app)).is_some());

        let (pane, selection, _) = history
            .step(&app, true, Return::at_focus(&app))
            .unwrap_or_else(|| panic!("forward history should remain after stepping back"));
        assert!(pane == Pane::About);
        assert!(matches!(selection, NavSel::None));

        app.set_active_pane(Pane::Tvs);
        app.set_selected_tv_index(1);
        let (pane, selection, _) = history
            .step(&app, false, Return::at_focus(&app))
            .unwrap_or_else(|| panic!("back history should remain after stepping forward"));
        assert!(pane == Pane::Tvs);
        assert!(matches!(selection, NavSel::Tv(uuid) if uuid == "tv-2"));
    }

    #[test]
    fn repeated_destination_is_ignored_and_new_navigation_truncates_forward_history() {
        let app = app_with_selected_tv();
        let mut history = history_for(&app);

        assert!(!history.step(&app, false, Return::at_focus(&app)).is_some());
        assert!(history.navigate(
            &app,
            Pane::About,
            NavSel::None,
            false,
            Return::at_focus(&app)
        ));
        app.set_active_pane(Pane::About);
        assert!(!history.navigate(
            &app,
            Pane::About,
            NavSel::None,
            false,
            Return::at_focus(&app)
        ));
        assert_eq!(history.entries.len(), 2);

        assert!(history.step(&app, false, Return::at_focus(&app)).is_some());
        app.set_active_pane(Pane::Tvs);
        assert!(history.navigate(
            &app,
            Pane::Profiles,
            NavSel::Profile(ProfileKind::System, SharedString::from("profile-1")),
            false,
            Return::at_focus(&app),
        ));
        assert_eq!(history.entries.len(), 2);
        assert!(history.step(&app, true, Return::at_focus(&app)).is_none());
    }

    #[test]
    fn a_page_left_through_the_sidebar_returns_to_its_active_item() {
        let app = app_with_selected_tv();
        let mut history = history_for(&app);
        // The Profiles item has focus, and has reported itself, by the
        // time its focus-in navigates.
        app.global::<Nav>()
            .invoke_stop_focused(0, 0, SharedString::from("sidebar-profiles"));
        assert!(history.navigate(
            &app,
            Pane::Profiles,
            NavSel::None,
            false,
            Return::at_focus(&app)
        ));

        // Back names no stop: focusing the Profiles item would navigate
        // forward again. The column fallback focuses the active item.
        let (pane, _, ret) = history.step(&app, false, Return::at_focus(&app)).unwrap();
        assert!(pane == Pane::Tvs);
        assert_eq!(ret.anchor, -1);
        assert_eq!(ret.anchor_id, "");
        assert_eq!(ret.column, 0);
    }
}
