//! ksni `Tray` implementation: renders the view, funnels every click
//! into `TrayCommand`s over an mpsc — the async processor owns the zenoh
//! rpcs. Every string it shows is a `gettext` message (docs/i18n.md).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ksni::menu::{MenuItem, RadioGroup, RadioItem, StandardItem, SubMenu};
use ksni::{ToolTip, Tray};
use tisvlay_icons::Variant;
use tisvlay_protocol::payload;
use tokio::sync::mpsc;
use tracing::{debug, info};
use uuid::Uuid;

use crate::badge::{Badge, Icons};
use crate::i18n::gettext;
use crate::state::{TvView, View};

/// Resolve `names` to the icon name that exists in the active desktop's
/// theme, so the tray host loads (and, for `-symbolic`, recolors) a glyph
/// it actually ships. Falls back to the first requested name so a host
/// whose theme our detection can't read still gets the canonical name.
/// Keeping resolution to a name — not a rendered pixmap — is what lets
/// symbolic glyphs recolor to the panel foreground on light and dark.
fn themed(names: &[&str], prefer: Variant) -> String {
    tisvlay_icons::resolve_name(names, prefer)
        .or_else(|| names.first().map(ToString::to_string))
        .unwrap_or_default()
}

/// What the scroll wheel adjusts (set by the last volume/backlight
/// interaction).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollTarget {
    Volume,
    Backlight,
}

impl ScrollTarget {
    /// Whether `tv`'s backend advertises this scroll capability.
    fn supported_by(self, tv: &TvView) -> bool {
        match self {
            Self::Volume => tv.has_volume,
            Self::Backlight => tv.has_backlight,
        }
    }
}

/// A TV the wheel can drive right now: powered on, reachable, and
/// advertising `target`.
fn is_live_target(tv: &TvView, target: ScrollTarget) -> bool {
    tv.connected && tv.is_on && target.supported_by(tv)
}

#[derive(Debug)]
pub enum TrayCommand {
    PowerOn(Uuid),
    PowerOff(Uuid),
    ScreenOn(Uuid),
    ScreenOff(Uuid),
    SwitchInput(Uuid, String),
    SetSystemProfile(Uuid, Option<Uuid>),
    SetUserProfile(Uuid, Option<Uuid>),
    /// Scroll-wheel or menu step: positive = up. The processor coalesces
    /// bursts for the same TV + target into one rpc.
    ScrollBy(Uuid, ScrollTarget, i32),
    ToggleMute(Uuid),
    SetManaged(Uuid, bool),
    /// Activate the GUI: spawn a new window if none, raise the
    /// existing one otherwise. Routes through the GUI's
    /// `org.freedesktop.Application` interface so the same path
    /// serves launcher entries (KRunner, app menu) and the tray.
    OpenGui,
    #[cfg(debug_assertions)]
    Quit,
}

impl TrayCommand {
    /// The TV a command is for, or `None` for one that is the tray's own.
    pub fn tv(&self) -> Option<Uuid> {
        match self {
            Self::PowerOn(tv)
            | Self::PowerOff(tv)
            | Self::ScreenOn(tv)
            | Self::ScreenOff(tv)
            | Self::SwitchInput(tv, _)
            | Self::SetSystemProfile(tv, _)
            | Self::SetUserProfile(tv, _)
            | Self::ScrollBy(tv, _, _)
            | Self::ToggleMute(tv)
            | Self::SetManaged(tv, _) => Some(*tv),
            Self::OpenGui => None,
            #[cfg(debug_assertions)]
            Self::Quit => None,
        }
    }
}

/// Raw wheel delta per notch on a standard click-wheel.
const SCROLL_NOTCH: i32 = 120;

#[derive(Debug)]
pub struct TvTray {
    pub view: View,
    pub cmd_tx: mpsc::UnboundedSender<TrayCommand>,
    /// The capability the wheel drives, once the user has picked one from
    /// a device menu. `None` until then — the effective target is derived
    /// (backlight when any live TV offers it, else volume).
    pub scroll_target: Option<ScrollTarget>,
    /// The TV picked for the wheel, from a device menu or by middle-click.
    /// The wheel drives it while it is live and has the target, and the
    /// first TV that does otherwise.
    pub scroll_tv: Option<Uuid>,
    /// The icon with each mark drawn into it, once
    /// [`compose_icons`](Self::compose_icons) has made them.
    icons: Icons,
    /// Whether a view has been taken with the daemon's presence known:
    /// until one has, neither the icon nor the title, the tooltip or
    /// the menu says it is away.
    pub heard: bool,
    /// Coalescer for asking for the window, from the menu's Settings or
    /// a click on the icon — set when an `OpenGui` is enqueued, cleared
    /// by the processor once the Activate call returns. Drops further
    /// clicks while one is in flight so a click burst can't queue
    /// multiple Activates that each respawn a fresh GUI via D-Bus
    /// session auto-activation.
    pub open_gui_pending: Arc<AtomicBool>,
}

impl TvTray {
    pub fn new(
        cmd_tx: mpsc::UnboundedSender<TrayCommand>,
        open_gui_pending: Arc<AtomicBool>,
    ) -> Self {
        Self {
            view: View::default(),
            cmd_tx,
            scroll_target: None,
            scroll_tv: None,
            icons: Icons::default(),
            heard: false,
            open_gui_pending,
        }
    }

    /// Make the icon with each mark in it from the desktop's theme, into
    /// `dir`, and the display alone. A state whose icon couldn't be made
    /// is shown by the display alone. Until this is called, or where
    /// that couldn't be made either, the icon is the theme's own display.
    pub fn compose_icons(&mut self, dir: &std::path::Path) {
        self.icons = Icons::make(dir);
    }

    /// The icons as made, for the notifications, which take theirs from
    /// the same set.
    pub(crate) fn icons(&self) -> &Icons {
        &self.icons
    }

    /// Whether the daemon is known not to be there: a view has been
    /// taken, and found none.
    fn daemon_away(&self) -> bool {
        self.heard && !self.view.daemon_alive
    }

    /// Whether the daemon is known not to be there, or to be another
    /// release.
    fn no_daemon(&self) -> bool {
        self.heard && (!self.view.daemon_alive || self.view.daemon_mismatch.is_some())
    }

    /// What the icon's mark says: that there's no daemon, or the worst
    /// of any TV's automation. `None` for nothing to say: no TV is managed.
    fn badge(&self) -> Option<Badge> {
        if self.no_daemon() {
            return Some(Badge::NoDaemon);
        }
        if !self.view.daemon_alive {
            return None;
        }
        self.view
            .tvs
            .values()
            .map(|tv| tv.automation)
            .max()
            .and_then(Badge::of)
    }

    /// The capability the wheel drives: the user's explicit menu pick if
    /// any, else the startup default — backlight when a live TV offers it,
    /// otherwise volume. `None` only when nothing live is scrollable. An
    /// explicit pick is honored literally even when no live TV supports it
    /// (the wheel simply no-ops until a capable TV returns).
    fn effective_target(&self) -> Option<ScrollTarget> {
        if let Some(target) = self.scroll_target {
            return Some(target);
        }
        [ScrollTarget::Backlight, ScrollTarget::Volume]
            .into_iter()
            .find(|target| self.any_live_supports(*target))
    }

    /// Whether any powered-on, reachable TV advertises `target`.
    fn any_live_supports(&self, target: ScrollTarget) -> bool {
        self.view.tvs.values().any(|tv| is_live_target(tv, target))
    }

    /// The TV the wheel drives: the last-interacted TV when it's live and
    /// still advertises the effective target, else the first TV that is.
    fn effective_scroll_tv(&self) -> Option<Uuid> {
        let target = self.effective_target()?;
        self.scroll_tv
            .filter(|id| {
                self.view
                    .tvs
                    .get(id)
                    .is_some_and(|tv| is_live_target(tv, target))
            })
            .or_else(|| {
                self.view
                    .tvs
                    .iter()
                    .find(|(_, tv)| is_live_target(tv, target))
                    .map(|(id, _)| *id)
            })
    }
}

impl Tray for TvTray {
    fn id(&self) -> String {
        "tisvlay".into()
    }

    /// The desktop has no StatusNotifier host — vanilla GNOME with no
    /// AppIndicator extension, or a host that hasn't come up yet. Keep
    /// running headless: the menu view and desktop notifications stay
    /// live and the GUI still reaches the tray over the user socket; only
    /// the icon is hidden until a host appears. `true` keeps the service.
    fn watcher_offline(&self, reason: ksni::OfflineReason) -> bool {
        info!(
            ?reason,
            "no StatusNotifier host; tray icon hidden (on GNOME, install and enable \
             gnome-shell-extension-appindicator) — menu and notifications still active"
        );
        true
    }

    /// A StatusNotifier host appeared (extension enabled, or a desktop like
    /// KDE that ships one) — the icon registers and becomes visible.
    fn watcher_online(&self) {
        info!("StatusNotifier host available; tray icon registered");
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::Hardware
    }

    /// The name alone until a view has been taken, and with no TVs: the
    /// daemon is said to be offline once a view has found it so.
    fn title(&self) -> String {
        let connected = self.view.tvs.values().filter(|tv| tv.connected).count();
        let total = self.view.tvs.len();
        if self.daemon_away() {
            gettext("TisVlay [daemon offline]")
        } else if !self.view.daemon_alive {
            "TisVlay".into()
        } else if self.view.daemon_mismatch.is_some() {
            gettext("TisVlay [version mismatch]")
        } else if total == 0 {
            "TisVlay".into()
        } else {
            // Translators: how many of the TVs are connected, as in "TisVlay [1/2]"
            gettext("TisVlay [{0}/{1}]")
                .replace("{0}", &connected.to_string())
                .replace("{1}", &total.to_string())
        }
    }

    /// The display with the mark for what there is to say, where that
    /// icon was made. With nothing to say, or for a state whose icon
    /// wasn't made, the display alone as it was made beside them, which
    /// looks as the display in the others does. The theme's own display
    /// only where that wasn't made either.
    fn icon_name(&self) -> String {
        let made = self
            .badge()
            .and_then(|badge| self.icons.name(badge))
            .or_else(|| self.icons.plain());
        made.map_or_else(
            || themed(&["video-display"], Variant::Color),
            ToString::to_string,
        )
    }

    fn icon_theme_path(&self) -> String {
        self.icons.dir().to_string_lossy().into_owned()
    }

    /// Active while there is a mark to show, so that a desktop that tucks
    /// passive items out of sight keeps it in view: a TV is managed, or
    /// the daemon is away.
    fn status(&self) -> ksni::Status {
        if self.badge().is_some() {
            ksni::Status::Active
        } else {
            ksni::Status::Passive
        }
    }

    fn tool_tip(&self) -> ToolTip {
        let scroll_tv = self.effective_scroll_tv();
        let scroll_target = self.effective_target();
        let description = if self.daemon_away() {
            gettext("Daemon unavailable")
        } else if !self.view.daemon_alive {
            // No view taken yet: nothing to say of the daemon or its TVs.
            String::new()
        } else if let Some(theirs) = &self.view.daemon_mismatch {
            mismatch_text(theirs)
        } else {
            self.view
                .tvs
                .iter()
                .map(|(id, tv)| {
                    let active = |t| scroll_tv == Some(*id) && scroll_target == Some(t);
                    let marker = |t| if active(t) { "►" } else { " " };
                    // The name goes in last: it is the user's own text,
                    // and may hold anything.
                    let name = match automation_words(tv) {
                        // Translators: a TV's name, then how its automation stands, as in "Den (Unreachable)"
                        Some(words) => gettext("{0} ({1})")
                            .replace("{1}", &words)
                            .replace("{0}", &tv.name),
                        None => tv.name.clone(),
                    };
                    // Off as the menu has it: a TV reachable in standby
                    // is connected, and no more on than one that isn't.
                    if !(tv.connected && tv.is_on) {
                        let state = match tv.waiting_for {
                            Some(payload::LinkWait::Device) => gettext("waiting for its adapter"),
                            Some(payload::LinkWait::Network) => gettext("waiting for the network"),
                            // Unreachable with nothing known missing: an
                            // outage, or a dial nothing answered.
                            None if tv.automation == payload::Automation::Unreachable => {
                                gettext("not answering")
                            }
                            // Translators: a TV that is powered off
                            None => gettext("off"),
                        };
                        return format!("{name}\n  {state}");
                    }
                    let volume = tv.volume.map(|v| {
                        let level = if tv.muted == Some(true) {
                            gettext("volume {0} (muted)")
                        } else {
                            gettext("volume {0}")
                        };
                        format!(
                            "\n{} {}",
                            marker(ScrollTarget::Volume),
                            level.replace("{0}", &v.to_string())
                        )
                    });
                    let backlight = tv.backlight.filter(|_| tv.has_backlight).map(|b| {
                        format!(
                            "\n{} {}",
                            marker(ScrollTarget::Backlight),
                            gettext("backlight {0}").replace("{0}", &b.to_string())
                        )
                    });
                    format!(
                        "{}{}{}",
                        // Translators: a TV's name at the head of its volume and backlight lines
                        gettext("{0}:").replace("{0}", &name),
                        volume.unwrap_or_default(),
                        backlight.unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        ToolTip {
            title: "TisVlay".into(),
            description,
            icon_name: themed(&["video-display"], Variant::Color),
            ..Default::default()
        }
    }

    fn scroll(&mut self, delta: i32, orientation: ksni::Orientation) {
        if orientation != ksni::Orientation::Vertical || delta == 0 {
            return;
        }
        let Some(target) = self.effective_target() else {
            return;
        };
        if let Some(id) = self.effective_scroll_tv() {
            // Normalize raw delta to notch-equivalent steps; sub-notch
            // trackpad events floor to one step so every event registers.
            let steps = (delta.abs() / SCROLL_NOTCH).max(1) * delta.signum();
            let _ = self.cmd_tx.send(TrayCommand::ScrollBy(id, target, steps));
        }
    }

    /// A left click on the icon opens the settings window, as the menu's
    /// Settings does; the menu is the right click's. Which click asks for
    /// this is the host's to say, and Plasma's asks on the left one. A
    /// host that tells a click from a double click, as GNOME's
    /// AppIndicator extension does, asks on the double click, and opens
    /// the menu on a single one once its wait for a second is over.
    fn activate(&mut self, _x: i32, _y: i32) {
        self.open_settings();
    }

    fn secondary_activate(&mut self, _x: i32, _y: i32) {
        // Middle-click moves the wheel from the TV it drives to the next
        // live TV that can drive the effective target, around to the
        // first after the last. TVs lacking that capability are skipped,
        // so the wheel keeps pointing at something it can actually
        // adjust. The TV it drives is the one the tooltip marks, whether
        // the user picked it or the wheel fell to it, so every click
        // moves the mark while there is another TV to move it to.
        let Some(target) = self.effective_target() else {
            return;
        };
        let Some(driven) = self.effective_scroll_tv() else {
            return;
        };
        let after = (
            std::ops::Bound::Excluded(driven),
            std::ops::Bound::Unbounded,
        );
        let next = self
            .view
            .tvs
            .range(after)
            .chain(self.view.tvs.iter())
            .find(|(_, tv)| is_live_target(tv, target))
            .map(|(id, _)| *id);
        if let Some(next) = next {
            debug!(tv = %next, target = ?target, "scroll target switched");
            self.scroll_tv = Some(next);
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items: Vec<MenuItem<Self>> = Vec::new();
        // Until a view has been taken the menu says nothing of the daemon
        // or its TVs, and is the tray's own items alone.
        if self.daemon_away() {
            items.push(disabled(&gettext("Daemon unavailable")));
        } else if self.view.daemon_alive {
            if let Some(theirs) = &self.view.daemon_mismatch {
                items.push(disabled(&mismatch_text(theirs)));
            } else if self.view.tvs.is_empty() {
                items.push(disabled(&gettext("No TVs configured")));
            } else {
                for (id, tv) in &self.view.tvs {
                    items.push(self.tv_submenu(*id, tv));
                }
            }
        }
        // A read-only banner while a stream arms any TV — the
        // while-streaming overrides are suppressing the usual wake actions.
        // No quick-toggle; the indicator only reflects the fact.
        if self.view.daemon_alive && self.view.tvs.values().any(|tv| tv.stream_armed) {
            items.push(MenuItem::Separator);
            items.push(status_line(
                &gettext("Stream active"),
                &["network-connect", "network-wired"],
            ));
        }
        if !items.is_empty() {
            items.push(MenuItem::Separator);
        }
        items.push(
            StandardItem {
                label: gettext("Settings"),
                icon_name: themed(
                    &["settings-configure", "configure", "preferences-system"],
                    Variant::Symbolic,
                ),
                activate: Box::new(|tray: &mut Self| tray.open_settings()),
                ..Default::default()
            }
            .into(),
        );
        // Quit is dev-only: in production the tray is a systemd user
        // service, stopped via `systemctl --user`, not from the menu.
        #[cfg(debug_assertions)]
        {
            items.push(MenuItem::Separator);
            items.push(command_item(
                &self.cmd_tx,
                &gettext("Quit"),
                &["application-exit"],
                || TrayCommand::Quit,
            ));
        }
        items
    }
}

impl TvTray {
    /// Ask for the settings window, for the menu's Settings and a click
    /// on the icon alike. A click while an asking is in flight is dropped
    /// here, so the mpsc never holds more than one pending Activate (a
    /// burst landing while the GUI is closing would otherwise respawn a
    /// window per click). See `open_gui_pending`.
    fn open_settings(&self) {
        if self.open_gui_pending.swap(true, Ordering::Relaxed) {
            debug!("window click dropped — previous OpenGui still in flight");
            return;
        }
        if self.cmd_tx.send(TrayCommand::OpenGui).is_err() {
            // Channel closed (tray shutting down); clear so the locked
            // state can't leak.
            self.open_gui_pending.store(false, Ordering::Relaxed);
        }
    }

    fn tv_submenu(&self, id: Uuid, tv: &TvView) -> MenuItem<Self> {
        // Key on powered-on, not merely connected: a CEC TV reachable in
        // standby is connected-but-off and must offer wake, not power-off.
        let mut submenu = if tv.connected && tv.is_on {
            self.live_tv_menu(id, tv)
        } else {
            self.down_tv_menu(id, tv)
        };
        // The TV's automation leads its menu where there is something to
        // say, with the glyph the icon's mark is drawn from.
        if let (Some(words), Some(badge)) = (automation_words(tv), Badge::of(tv.automation)) {
            submenu.insert(0, MenuItem::Separator);
            submenu.insert(0, status_line(&words, badge.glyph()));
        }
        // The row's icon is the automation's glyph alone, dimmed for a TV
        // that is off, and the display's outline for a TV nothing acts
        // on. Where the tray's own weren't made it is the theme's device
        // glyph: colored when reachable (the Breeze tv* names fall back to
        // the plain video-display glyph on themes that lack them), flat
        // and symbolic when off.
        let off = !(tv.connected && tv.is_on);
        let icon_name = self.icons.row(tv.automation, off).map_or_else(
            || {
                let (names, variant): (&[&str], Variant) = match (tv.connected, tv.eligible) {
                    (true, true) => (&["tvconnected", "video-display"], Variant::Color),
                    (true, false) => (&["tvtrusted", "video-display"], Variant::Color),
                    (false, _) => (&["tvdisconnected", "video-display"], Variant::Symbolic),
                };
                themed(names, variant)
            },
            ToString::to_string,
        );
        SubMenu {
            label: tv.name.clone(),
            icon_name,
            submenu,
            ..Default::default()
        }
        .into()
    }

    fn live_tv_menu(&self, id: Uuid, tv: &TvView) -> Vec<MenuItem<Self>> {
        let tx = &self.cmd_tx;
        let mut items = Vec::new();
        items.push(command_item(
            tx,
            &gettext("Power Off"),
            &["system-shutdown"],
            move || TrayCommand::PowerOff(id),
        ));
        items.push(self.profile_submenu(id, tv));
        items.push(managed_toggle(tx, id, tv));

        if !tv.inputs.is_empty() {
            items.push(MenuItem::Separator);
            items.push(self.input_submenu(id, tv));
        }

        if tv.has_backlight || tv.has_screen {
            items.push(MenuItem::Separator);
        }
        if tv.has_backlight {
            if let Some(level) = tv.backlight {
                items.push(status_line(
                    &gettext("Backlight: {0}").replace("{0}", &level.to_string()),
                    &["high-brightness", "display-brightness"],
                ));
            }
            items.push(backlight_item(
                tx,
                &gettext("Backlight Up (+10)"),
                &["high-brightness", "display-brightness"],
                id,
                move || TrayCommand::ScrollBy(id, ScrollTarget::Backlight, 10),
            ));
            items.push(backlight_item(
                tx,
                &gettext("Backlight Down (-10)"),
                &["low-brightness", "display-brightness"],
                id,
                move || TrayCommand::ScrollBy(id, ScrollTarget::Backlight, -10),
            ));
        }
        if tv.has_screen {
            if tv.is_screen_on {
                items.push(command_item(
                    tx,
                    &gettext("Screen Off"),
                    &["view-hidden", "view-conceal"],
                    move || TrayCommand::ScreenOff(id),
                ));
            } else {
                items.push(command_item(
                    tx,
                    &gettext("Screen On"),
                    &["view-visible", "view-reveal"],
                    move || TrayCommand::ScreenOn(id),
                ));
            }
        }

        if tv.has_volume || tv.has_mute {
            items.push(MenuItem::Separator);
        }
        if tv.has_volume {
            if let Some(volume) = tv.volume {
                let level = if tv.muted == Some(true) {
                    gettext("Volume: {0} (muted)")
                } else {
                    gettext("Volume: {0}")
                };
                items.push(status_line(
                    &level.replace("{0}", &volume.to_string()),
                    &["audio-volume-medium"],
                ));
            }
            items.push(volume_item(
                tx,
                &gettext("Volume Up (+10)"),
                &["audio-volume-high"],
                id,
                move || TrayCommand::ScrollBy(id, ScrollTarget::Volume, 10),
            ));
            items.push(volume_item(
                tx,
                &gettext("Volume Down (-10)"),
                &["audio-volume-medium"],
                id,
                move || TrayCommand::ScrollBy(id, ScrollTarget::Volume, -10),
            ));
        }
        if tv.has_mute {
            let muted = tv.muted == Some(true);
            items.push(volume_item(
                tx,
                &if muted {
                    gettext("Unmute")
                } else {
                    gettext("Mute")
                },
                if muted {
                    &["audio-volume-high"]
                } else {
                    &["audio-volume-muted"]
                },
                id,
                move || TrayCommand::ToggleMute(id),
            ));
        }
        items
    }

    fn down_tv_menu(&self, id: Uuid, tv: &TvView) -> Vec<MenuItem<Self>> {
        let tx = &self.cmd_tx;
        let mut items = vec![command_item(
            tx,
            &gettext("Power On (Wake)"),
            &["system-run"],
            move || TrayCommand::PowerOn(id),
        )];
        items.push(self.profile_submenu(id, tv));
        items.push(managed_toggle(tx, id, tv));
        items
    }

    fn input_submenu(&self, id: Uuid, tv: &TvView) -> MenuItem<Self> {
        let selected = tv
            .inputs
            .iter()
            .position(|(input, _)| Some(input.as_str()) == tv.current_input.as_deref())
            .unwrap_or(0);
        let inputs: Vec<String> = tv.inputs.iter().map(|(input, _)| input.clone()).collect();
        let tx = self.cmd_tx.clone();
        SubMenu {
            // Translators: the TV's input, such as HDMI 1; the menu that picks it
            label: gettext("Input"),
            icon_name: themed(
                &["input-tvremote", "tv", "video-display"],
                Variant::Symbolic,
            ),
            submenu: vec![
                RadioGroup {
                    selected,
                    select: Box::new(move |_tray: &mut Self, index| {
                        if let Some(input) = inputs.get(index) {
                            let _ = tx.send(TrayCommand::SwitchInput(id, input.clone()));
                        }
                    }),
                    options: tv
                        .inputs
                        .iter()
                        .map(|(_, label)| RadioItem {
                            label: label.clone(),
                            ..Default::default()
                        })
                        .collect(),
                }
                .into(),
            ],
            ..Default::default()
        }
        .into()
    }

    /// A "Profiles" parent with nested "User: {current}" and
    /// "System: {current}" pickers over the catalog; an unassigned TV
    /// renders as the reserved default entity selected.
    fn profile_submenu(&self, id: Uuid, tv: &TvView) -> MenuItem<Self> {
        let submenu = vec![
            profile_picker(
                &self.cmd_tx,
                // Translators: the user's profile assigned to a TV, by its name
                |profile| gettext("User: {0}").replace("{0}", profile),
                &["im-user", "avatar-default"],
                &self.view.user_profiles,
                tv.user_profile,
                tisvlay_core::DEFAULT_USER_PROFILE_UUID,
                move |profile| TrayCommand::SetUserProfile(id, profile),
            ),
            profile_picker(
                &self.cmd_tx,
                // Translators: the system's profile assigned to a TV, by its name
                |profile| gettext("System: {0}").replace("{0}", profile),
                &["system-users"],
                &self.view.system_profiles,
                tv.system_profile,
                tisvlay_core::DEFAULT_SYSTEM_PROFILE_UUID,
                move |profile| TrayCommand::SetSystemProfile(id, profile),
            ),
        ];
        SubMenu {
            label: gettext("Profiles"),
            icon_name: themed(&["system-user-list", "system-users"], Variant::Symbolic),
            submenu,
            ..Default::default()
        }
        .into()
    }
}

/// One picker, labeled by `label` with the current profile's name: a
/// radio over the catalog (the reserved default is a real, editable
/// entity; an unassigned TV renders as the default selected). The
/// default is known by its id and shown by its translated name, as the
/// window shows it; every other name is the user's own.
fn profile_picker(
    tx: &mpsc::UnboundedSender<TrayCommand>,
    label: impl Fn(&str) -> String,
    icon: &[&str],
    catalog: &std::collections::BTreeMap<Uuid, String>,
    assigned: Option<Uuid>,
    default_id: Uuid,
    command: impl Fn(Option<Uuid>) -> TrayCommand + Send + Sync + 'static,
) -> MenuItem<TvTray> {
    let ids: Vec<Uuid> = catalog.keys().copied().collect();
    let effective = assigned.unwrap_or(default_id);
    let selected = ids.iter().position(|id| *id == effective).unwrap_or(0);
    let shown = |id: &Uuid, name: &str| {
        if *id == default_id {
            default_profile_name()
        } else {
            name.to_owned()
        }
    };
    let current = catalog
        .get(&effective)
        .map_or_else(default_profile_name, |name| shown(&effective, name));
    let options: Vec<RadioItem> = catalog
        .iter()
        .map(|(id, name)| RadioItem {
            label: shown(id, name),
            ..Default::default()
        })
        .collect();
    let tx = tx.clone();
    SubMenu {
        label: label(&current),
        icon_name: themed(icon, Variant::Symbolic),
        submenu: vec![
            RadioGroup {
                selected,
                select: Box::new(move |_tray: &mut TvTray, index| {
                    let _ = tx.send(command(ids.get(index).copied()));
                }),
                options,
            }
            .into(),
        ],
        ..Default::default()
    }
    .into()
}

/// The reserved default profile's name.
fn default_profile_name() -> String {
    // Translators: the name of the profile a TV has until another is assigned
    gettext("default")
}

/// The "Manage"/"Unmanage" toggle with the play/pause icon pair.
fn managed_toggle(
    tx: &mpsc::UnboundedSender<TrayCommand>,
    id: Uuid,
    tv: &TvView,
) -> MenuItem<TvTray> {
    let managed = tv.managed;
    command_item(
        tx,
        &if managed {
            // Translators: stop the profiles acting on this TV
            gettext("Unmanage")
        } else {
            // Translators: let the profiles act on this TV
            gettext("Manage")
        },
        if managed {
            &["media-playback-pause"]
        } else {
            &["media-playback-start"]
        },
        move || TrayCommand::SetManaged(id, !managed),
    )
}

/// Menu item that sends a command and points the scroll wheel at this
/// TV's volume.
fn volume_item(
    tx: &mpsc::UnboundedSender<TrayCommand>,
    label: &str,
    icon: &[&str],
    id: Uuid,
    command: impl Fn() -> TrayCommand + Send + Sync + 'static,
) -> MenuItem<TvTray> {
    let tx = tx.clone();
    StandardItem {
        label: label.into(),
        icon_name: themed(icon, Variant::Symbolic),
        activate: Box::new(move |tray: &mut TvTray| {
            tray.scroll_target = Some(ScrollTarget::Volume);
            tray.scroll_tv = Some(id);
            let _ = tx.send(command());
        }),
        ..Default::default()
    }
    .into()
}

/// Menu item that sends a command and points the scroll wheel at this
/// TV's backlight.
fn backlight_item(
    tx: &mpsc::UnboundedSender<TrayCommand>,
    label: &str,
    icon: &[&str],
    id: Uuid,
    command: impl Fn() -> TrayCommand + Send + Sync + 'static,
) -> MenuItem<TvTray> {
    let tx = tx.clone();
    StandardItem {
        label: label.into(),
        icon_name: themed(icon, Variant::Symbolic),
        activate: Box::new(move |tray: &mut TvTray| {
            tray.scroll_target = Some(ScrollTarget::Backlight);
            tray.scroll_tv = Some(id);
            let _ = tx.send(command());
        }),
        ..Default::default()
    }
    .into()
}

/// Disabled informational row with an icon (current volume/backlight).
fn status_line(label: &str, icon: &[&str]) -> MenuItem<TvTray> {
    StandardItem {
        label: label.into(),
        icon_name: themed(icon, Variant::Symbolic),
        enabled: false,
        ..Default::default()
    }
    .into()
}

/// A TV's automation in words, where it isn't simply automated: its name
/// first, as the window says it, and then the reason where there is one.
/// For the TV's line in the tooltip and the head of its menu.
fn automation_words(tv: &TvView) -> Option<String> {
    Some(match tv.automation {
        payload::Automation::Unresponsive => {
            gettext("Unresponsive: the last action didn't take effect")
        }
        // Translators: a TV whose automation can't reach it
        payload::Automation::Unreachable => gettext("Unreachable"),
        payload::Automation::Paused if tv.stream_armed => gettext("Paused: a stream is live"),
        payload::Automation::Paused => gettext("Paused: on another input"),
        // Translators: a TV the profiles don't act on
        payload::Automation::Unmanaged => gettext("Unmanaged"),
        payload::Automation::Automated => return None,
    })
}

/// What the menu and tooltip say about a daemon on release `theirs` this
/// tray can't talk to. The GUI's banner names both releases too.
pub fn mismatch_text(theirs: &str) -> String {
    // Translators: {0} and {1} are release numbers, such as 0.7.0
    gettext("Version mismatch: daemon {0}, tray {1}. Log out and back in.")
        .replace("{1}", tisvlay_protocol::VERSION)
        .replace("{0}", theirs)
}

fn disabled(label: &str) -> MenuItem<TvTray> {
    StandardItem {
        label: label.into(),
        enabled: false,
        ..Default::default()
    }
    .into()
}

fn command_item(
    tx: &mpsc::UnboundedSender<TrayCommand>,
    label: &str,
    icon: &[&str],
    command: impl Fn() -> TrayCommand + Send + Sync + 'static,
) -> MenuItem<TvTray> {
    StandardItem {
        label: label.into(),
        icon_name: themed(icon, Variant::Symbolic),
        activate: activate(tx, command),
        ..Default::default()
    }
    .into()
}

fn activate(
    tx: &mpsc::UnboundedSender<TrayCommand>,
    command: impl Fn() -> TrayCommand + Send + Sync + 'static,
) -> Box<dyn Fn(&mut TvTray) + Send + Sync> {
    let tx = tx.clone();
    Box::new(move |_tray| {
        let _ = tx.send(command());
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A connected TV with the given power state and scroll capabilities.
    fn tv(name: &str, on: bool, has_volume: bool, has_backlight: bool) -> TvView {
        TvView {
            name: name.into(),
            connected: true,
            is_on: on,
            has_volume,
            has_backlight,
            ..Default::default()
        }
    }

    fn tray_with(tvs: &[(Uuid, TvView)]) -> TvTray {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut tray = TvTray::new(tx, Arc::new(AtomicBool::new(false)));
        for (id, view) in tvs {
            tray.view.tvs.insert(*id, view.clone());
        }
        tray
    }

    fn find_standard_item<'a>(
        items: &'a mut [MenuItem<TvTray>],
        label: &str,
    ) -> Option<&'a mut StandardItem<TvTray>> {
        for item in items {
            match item {
                MenuItem::Standard(item) if item.label == label => return Some(item),
                MenuItem::SubMenu(submenu) => {
                    if let Some(item) = find_standard_item(&mut submenu.submenu, label) {
                        return Some(item);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn activate_item(tray: &mut TvTray, menu: &mut [MenuItem<TvTray>], label: &str) {
        let item = find_standard_item(menu, label).expect("menu item exists");
        (item.activate)(tray);
    }

    #[test]
    fn default_target_prefers_backlight_then_volume() {
        let id = Uuid::from_u128(1);

        // A backlight-capable TV wins the default.
        let tray = tray_with(&[(id, tv("C3", true, true, true))]);
        assert_eq!(tray.effective_target(), Some(ScrollTarget::Backlight));

        // Volume-only fleet falls back to volume.
        let tray = tray_with(&[(id, tv("Soundbar", true, true, false))]);
        assert_eq!(tray.effective_target(), Some(ScrollTarget::Volume));

        // Nothing scrollable (a CEC TV) -> no target.
        let tray = tray_with(&[(id, tv("CEC", true, false, false))]);
        assert_eq!(tray.effective_target(), None);

        // Empty fleet -> no target.
        assert_eq!(tray_with(&[]).effective_target(), None);
    }

    #[test]
    fn powered_off_tv_is_not_a_default_source() {
        let id = Uuid::from_u128(1);
        let tray = tray_with(&[(id, tv("C3", false, true, true))]);
        assert_eq!(tray.effective_target(), None);
    }

    #[test]
    fn explicit_pick_sticks_even_when_no_live_tv_supports_it() {
        // User chose backlight, but only a volume-only TV is live: the pick
        // is honored literally, so the wheel has nothing to drive (no-op)
        // rather than silently retargeting to volume.
        let id = Uuid::from_u128(1);
        let mut tray = tray_with(&[(id, tv("Soundbar", true, true, false))]);
        tray.scroll_target = Some(ScrollTarget::Backlight);
        assert_eq!(tray.effective_target(), Some(ScrollTarget::Backlight));
        assert_eq!(tray.effective_scroll_tv(), None);
    }

    #[test]
    fn middle_click_cycles_only_capable_tvs() {
        let (a, b, c) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        // a and c have backlight; b (volume-only) must be skipped.
        let mut tray = tray_with(&[
            (a, tv("A", true, true, true)),
            (b, tv("B", true, true, false)),
            (c, tv("C", true, true, true)),
        ]);
        // Derived default is backlight, so the cycle visits a and c only.
        // With no TV picked the wheel drives a, so the first click
        // already moves on from it.
        assert_eq!(tray.effective_scroll_tv(), Some(a));
        tray.secondary_activate(0, 0);
        assert_eq!(tray.scroll_tv, Some(c));
        tray.secondary_activate(0, 0);
        assert_eq!(tray.scroll_tv, Some(a));
        tray.secondary_activate(0, 0);
        assert_eq!(tray.scroll_tv, Some(c));
    }

    /// The click moves on from the TV the wheel drives, which isn't the
    /// TV last picked once that one is off and the wheel has fallen to
    /// another.
    #[test]
    fn middle_click_moves_on_from_the_tv_the_wheel_fell_to() {
        let (a, b, c) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        let mut tray = tray_with(&[
            (a, tv("A", true, true, true)),
            (b, tv("B", true, true, true)),
            (c, tv("C", true, true, true)),
        ]);
        tray.scroll_tv = Some(b);
        tray.view.tvs.get_mut(&b).unwrap().is_on = false;
        assert_eq!(tray.effective_scroll_tv(), Some(a));
        tray.secondary_activate(0, 0);
        assert_eq!(tray.scroll_tv, Some(c));
        assert_eq!(tray.effective_scroll_tv(), Some(c));
    }

    /// With one TV to drive, the click has nowhere to move to and the
    /// wheel stays on it.
    #[test]
    fn middle_click_with_one_capable_tv_stays_on_it() {
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let mut tray = tray_with(&[
            (a, tv("A", true, true, false)),
            (b, tv("B", true, true, true)),
        ]);
        tray.secondary_activate(0, 0);
        assert_eq!(tray.scroll_tv, Some(b));
        tray.secondary_activate(0, 0);
        assert_eq!(tray.scroll_tv, Some(b));
    }

    #[test]
    fn middle_click_is_a_noop_when_nothing_is_scrollable() {
        let id = Uuid::from_u128(1);
        let mut tray = tray_with(&[(id, tv("CEC", true, false, false))]);
        tray.secondary_activate(0, 0);
        assert_eq!(tray.scroll_tv, None);
    }

    #[test]
    fn menu_distinguishes_connected_standby_from_live_and_honors_capabilities() {
        let id = Uuid::from_u128(1);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut tray = TvTray::new(tx, Arc::new(AtomicBool::new(false)));
        tray.view.daemon_alive = true;
        tray.view.tvs.insert(id, tv("CEC", false, false, false));

        let menu = tray.menu();
        let MenuItem::SubMenu(tv_menu) = &menu[0] else {
            panic!("configured TV is rendered as a submenu");
        };
        assert!(tv_menu.submenu.iter().any(|item| {
            matches!(item, MenuItem::Standard(item) if item.label == "Power On (Wake)")
        }));
        assert!(
            !tv_menu.submenu.iter().any(|item| {
                matches!(item, MenuItem::Standard(item) if item.label == "Power Off")
            })
        );
        assert!(!tv_menu.submenu.iter().any(|item| {
            matches!(item, MenuItem::Standard(item) if item.label.starts_with("Volume"))
        }));
        let wake = tv_menu
            .submenu
            .iter()
            .find_map(|item| match item {
                MenuItem::Standard(item) if item.label == "Power On (Wake)" => Some(item),
                _ => None,
            })
            .expect("wake item exists");
        (wake.activate)(&mut tray);
        assert!(matches!(rx.try_recv(), Ok(TrayCommand::PowerOn(tv)) if tv == id));

        tray.view.tvs.insert(id, tv("CEC", true, false, false));
        let live_menu = tray.menu();
        let MenuItem::SubMenu(tv_menu) = &live_menu[0] else {
            panic!("configured TV is rendered as a submenu");
        };
        assert!(
            tv_menu.submenu.iter().any(|item| {
                matches!(item, MenuItem::Standard(item) if item.label == "Power Off")
            })
        );
        assert!(!tv_menu.submenu.iter().any(|item| {
            matches!(item, MenuItem::Standard(item) if item.label.starts_with("Volume"))
        }));
        assert!(!tv_menu.submenu.iter().any(|item| {
            matches!(item, MenuItem::Standard(item) if item.label.starts_with("Screen"))
        }));
    }

    #[test]
    fn settings_activation_coalesces_clicks_and_releases_closed_channel() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let pending = Arc::new(AtomicBool::new(false));
        let mut tray = TvTray::new(tx, Arc::clone(&pending));
        tray.heard = true;
        let menu = tray.menu();
        assert!(matches!(
            menu.first(),
            Some(MenuItem::Standard(item)) if item.label == "Daemon unavailable" && !item.enabled
        ));
        let settings = menu
            .iter()
            .find_map(|item| match item {
                MenuItem::Standard(item) if item.label == "Settings" => Some(item),
                _ => None,
            })
            .expect("Settings is always present");

        (settings.activate)(&mut tray);
        assert!(pending.load(Ordering::Relaxed));
        assert!(matches!(rx.try_recv(), Ok(TrayCommand::OpenGui)));
        (settings.activate)(&mut tray);
        assert!(
            rx.try_recv().is_err(),
            "a pending activation drops extra clicks"
        );

        let (closed_tx, closed_rx) = mpsc::unbounded_channel();
        drop(closed_rx);
        let closed_pending = Arc::new(AtomicBool::new(false));
        let mut closed_tray = TvTray::new(closed_tx, Arc::clone(&closed_pending));
        let closed_menu = closed_tray.menu();
        let closed_settings = closed_menu
            .iter()
            .find_map(|item| match item {
                MenuItem::Standard(item) if item.label == "Settings" => Some(item),
                _ => None,
            })
            .expect("Settings is always present");
        (closed_settings.activate)(&mut closed_tray);
        assert!(!closed_pending.load(Ordering::Relaxed));
    }

    /// A left click on the icon asks for the window as the menu's
    /// Settings does, and shares its coalescing: while one asking is in
    /// flight, a click on either is dropped.
    #[test]
    fn a_left_click_on_the_icon_asks_for_the_window_as_settings_does() {
        // The click reaches the tray: the toolkit serves a host the call
        // for it only where the left click isn't given to the menu.
        const { assert!(!<TvTray as Tray>::MENU_ON_ACTIVATE) };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let pending = Arc::new(AtomicBool::new(false));
        let mut tray = TvTray::new(tx, Arc::clone(&pending));
        let mut menu = tray.menu();

        Tray::activate(&mut tray, 0, 0);
        assert!(pending.load(Ordering::Relaxed));
        assert!(matches!(rx.try_recv(), Ok(TrayCommand::OpenGui)));
        activate_item(&mut tray, &mut menu, "Settings");
        assert!(
            rx.try_recv().is_err(),
            "Settings is dropped while the click's asking is in flight"
        );

        // The processor clears the flag once the window has answered.
        pending.store(false, Ordering::Relaxed);
        activate_item(&mut tray, &mut menu, "Settings");
        assert!(matches!(rx.try_recv(), Ok(TrayCommand::OpenGui)));
        Tray::activate(&mut tray, 0, 0);
        assert!(
            rx.try_recv().is_err(),
            "a click is dropped while Settings' asking is in flight"
        );
    }

    #[test]
    fn root_menu_handles_empty_catalog_and_live_stream_status() {
        let mut tray = tray_with(&[]);
        tray.view.daemon_alive = true;
        let menu = tray.menu();
        assert!(matches!(
            menu.first(),
            Some(MenuItem::Standard(item)) if item.label == "No TVs configured" && !item.enabled
        ));

        let tv_id = Uuid::from_u128(1);
        let mut stream_tv = tv("Office", true, false, false);
        stream_tv.stream_armed = true;
        tray.view.tvs.insert(tv_id, stream_tv);
        let menu = tray.menu();
        assert!(menu.iter().any(|item| {
            matches!(item, MenuItem::Standard(item) if item.label == "Stream active" && !item.enabled)
        }));

        tray.view.daemon_alive = false;
        let menu = tray.menu();
        assert!(!menu.iter().any(|item| {
            matches!(item, MenuItem::Standard(item) if item.label == "Stream active")
        }));
    }

    #[test]
    fn missing_status_notifier_host_keeps_the_tray_service_running() {
        let tray = tray_with(&[]);
        assert!(tray.watcher_offline(ksni::OfflineReason::No));
    }

    #[test]
    fn vertical_scroll_normalizes_delta_and_ignores_irrelevant_events() {
        let id = Uuid::from_u128(1);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut tray = TvTray::new(tx, Arc::new(AtomicBool::new(false)));
        tray.view.daemon_alive = true;
        tray.view.tvs.insert(id, tv("C3", true, true, true));

        tray.scroll(120, ksni::Orientation::Vertical);
        assert!(matches!(
            rx.try_recv(),
            Ok(TrayCommand::ScrollBy(tv, ScrollTarget::Backlight, 1)) if tv == id
        ));

        tray.scroll(-240, ksni::Orientation::Vertical);
        assert!(matches!(
            rx.try_recv(),
            Ok(TrayCommand::ScrollBy(tv, ScrollTarget::Backlight, -2)) if tv == id
        ));

        tray.scroll(12, ksni::Orientation::Vertical);
        assert!(matches!(
            rx.try_recv(),
            Ok(TrayCommand::ScrollBy(tv, ScrollTarget::Backlight, 1)) if tv == id
        ));

        tray.scroll(120, ksni::Orientation::Horizontal);
        tray.scroll(0, ksni::Orientation::Vertical);
        assert!(rx.try_recv().is_err());
    }

    /// A daemon on a release this tray can't talk to hides its TVs behind
    /// one disabled item naming both releases, in the menu and tooltip.
    #[test]
    fn a_mismatched_daemon_shows_the_releases_instead_of_tvs() {
        let mut tray = tray_with(&[]);
        tray.view.daemon_alive = true;
        tray.view.daemon_mismatch = Some("99.0.0".into());
        let text = mismatch_text("99.0.0");
        assert!(text.contains("daemon 99.0.0") && text.contains(tisvlay_protocol::VERSION));
        assert_eq!(tray.title(), "TisVlay [version mismatch]");
        assert_eq!(tray.tool_tip().description, text);
        let mut menu = tray.menu();
        let item = find_standard_item(&mut menu, &text).expect("the mismatch item");
        assert!(!item.enabled);
    }

    /// Until a view has been taken nothing is known of the daemon, and
    /// the title, the tooltip and the menu say nothing of it, as the icon
    /// doesn't. A daemon that is down is said to be once a view has found
    /// it so.
    #[test]
    fn the_daemon_is_said_to_be_away_only_once_a_view_has_been_taken() {
        let mut tray = tray_with(&[]);
        assert_eq!(tray.title(), "TisVlay");
        assert_eq!(tray.status(), ksni::Status::Passive);
        assert_eq!(tray.tool_tip().description, "");
        assert!(matches!(
            tray.menu().first(),
            Some(MenuItem::Standard(item)) if item.label == "Settings" && item.enabled
        ));

        tray.heard = true;
        assert_eq!(tray.title(), "TisVlay [daemon offline]");
        assert_eq!(tray.status(), ksni::Status::Active);
        assert_eq!(tray.tool_tip().description, "Daemon unavailable");
        let menu = tray.menu();
        assert!(matches!(
            menu.first(),
            Some(MenuItem::Standard(item)) if item.label == "Daemon unavailable" && !item.enabled
        ));
        assert!(matches!(menu.get(1), Some(MenuItem::Separator)));
    }

    #[test]
    fn status_title_and_tooltip_follow_the_view() {
        let (connected_id, down_id) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let mut connected = tv("Office", true, true, true);
        connected.volume = Some(42);
        connected.muted = Some(true);
        connected.backlight = Some(50);
        connected.automation = payload::Automation::Automated;
        let down = TvView {
            name: "Bedroom".into(),
            connected: false,
            automation: payload::Automation::Automated,
            ..Default::default()
        };
        let mut tray = tray_with(&[(connected_id, connected), (down_id, down)]);
        tray.view.daemon_alive = true;
        tray.scroll_target = Some(ScrollTarget::Backlight);
        tray.scroll_tv = Some(connected_id);

        assert_eq!(tray.title(), "TisVlay [1/2]");
        assert_eq!(tray.status(), ksni::Status::Active);
        assert_eq!(
            tray.tool_tip().description,
            "Office:\n  volume 42 (muted)\n► backlight 50\nBedroom\n  off"
        );

        // A TV reachable in standby is off like one that isn't reachable,
        // whatever levels it last reported.
        let mut standby = tv("Lounge", false, true, true);
        standby.volume = Some(20);
        standby.backlight = Some(50);
        standby.automation = payload::Automation::Automated;
        let mut tray = tray_with(&[(Uuid::from_u128(4), standby)]);
        tray.view.daemon_alive = true;
        assert_eq!(tray.tool_tip().description, "Lounge\n  off");

        // A TV known to be missing its adapter says so instead of "off".
        let waiting = TvView {
            name: "Den".into(),
            waiting_for: Some(payload::LinkWait::Device),
            automation: payload::Automation::Unreachable,
            ..Default::default()
        };
        let mut tray = tray_with(&[(Uuid::from_u128(3), waiting)]);
        tray.view.daemon_alive = true;
        assert_eq!(
            tray.tool_tip().description,
            "Den (Unreachable)\n  waiting for its adapter"
        );
    }

    /// A TV with a given automation, and a stream arming it or not.
    fn automation_tv(name: &str, automation: payload::Automation, stream_armed: bool) -> TvView {
        TvView {
            name: name.into(),
            connected: true,
            automation,
            stream_armed,
            ..Default::default()
        }
    }

    /// The icon's mark is the worst of any TV's automation: none while nothing
    /// is managed, and the daemon's absence above them all once a view has
    /// been taken.
    #[test]
    fn the_mark_is_the_worst_automation_of_any_tv() {
        use payload::Automation;
        let ids = [1, 2, 3].map(Uuid::from_u128);
        let with = |standings: &[Automation]| {
            let tvs: Vec<_> = standings
                .iter()
                .zip(ids)
                .map(|(automation, id)| (id, automation_tv("TV", *automation, false)))
                .collect();
            let mut tray = tray_with(&tvs);
            tray.view.daemon_alive = true;
            tray.heard = true;
            tray
        };
        for (standings, badge) in [
            (&[][..], None),
            (&[Automation::Unmanaged][..], None),
            (
                &[Automation::Unmanaged, Automation::Automated][..],
                Some(Badge::Automated),
            ),
            (
                &[Automation::Automated, Automation::Paused][..],
                Some(Badge::Paused),
            ),
            (
                &[
                    Automation::Paused,
                    Automation::Unreachable,
                    Automation::Automated,
                ][..],
                Some(Badge::Unreachable),
            ),
            (
                &[Automation::Unreachable, Automation::Unresponsive][..],
                Some(Badge::Unresponsive),
            ),
        ] {
            let tray = with(standings);
            assert_eq!(tray.badge(), badge, "{standings:?}");
            let status = if badge.is_some() {
                ksni::Status::Active
            } else {
                ksni::Status::Passive
            };
            assert_eq!(tray.status(), status, "{standings:?}");
        }

        // No daemon outranks them all, but only once a view has
        // been taken: before that nothing is known of it.
        let mut away = with(&[Automation::Unresponsive]);
        away.view.daemon_alive = false;
        assert_eq!(away.badge(), Some(Badge::NoDaemon));
        away.heard = false;
        assert_eq!(away.badge(), None);
        let mut other = with(&[Automation::Automated]);
        other.view.daemon_mismatch = Some("99.0.0".into());
        assert_eq!(other.badge(), Some(Badge::NoDaemon));
    }

    /// The icon is the tray's own file with the mark in it where the theme
    /// had what that takes, and the theme's display otherwise.
    #[test]
    fn the_icon_is_the_composed_file_where_one_was_made() {
        let mut tray = tray_with(&[(
            Uuid::from_u128(1),
            automation_tv("Den", payload::Automation::Paused, true),
        )]);
        tray.view.daemon_alive = true;
        assert_eq!(tray.icon_theme_path(), "");
        let themes = tray.icon_name();
        assert!(!themes.starts_with("tisvlay-"));

        let dir = tempfile::tempdir().unwrap();
        tray.compose_icons(dir.path());
        if dir.path().join("tisvlay-paused.svg").exists() {
            assert_eq!(tray.icon_name(), "tisvlay-paused");
            assert_eq!(tray.icon_theme_path(), dir.path().to_string_lossy());
        } else if dir.path().join("tisvlay-display.svg").exists() {
            assert_eq!(tray.icon_name(), "tisvlay-display");
            assert_eq!(tray.icon_theme_path(), dir.path().to_string_lossy());
        } else {
            assert_eq!(tray.icon_name(), themes);
        }
    }

    /// A state whose icon couldn't be made is shown by the display the
    /// tray made alone, as no state is, and not by the theme's own: the
    /// icon keeps its looks as that state comes and goes.
    #[test]
    fn a_state_whose_icon_wasnt_made_is_the_display_alone() {
        const DISPLAY: &[u8] = br##"<svg viewBox="0 0 32 32" xmlns="http://www.w3.org/2000/svg"><rect width="32" height="16" fill="#888"/></svg>"##;
        const GLYPH: &[u8] = br##"<svg viewBox="0 0 16 16" xmlns="http://www.w3.org/2000/svg"><path d="m2 2v12h4v-12z" fill="#fcfcfc"/></svg>"##;
        let dir = tempfile::tempdir().unwrap();
        let (display, glyph) = (dir.path().join("display.svg"), dir.path().join("glyph.svg"));
        std::fs::write(&display, DISPLAY).unwrap();
        std::fs::write(&glyph, GLYPH).unwrap();
        // The theme has the glyph for an automated TV and none for a
        // paused one.
        let icons = Icons::from(
            &dir.path().join("made"),
            Some(&display),
            None,
            |names, _| (names == Badge::Automated.glyph()).then(|| glyph.clone()),
        );

        let id = Uuid::from_u128(1);
        let mut tray = tray_with(&[(
            id,
            automation_tv("Den", payload::Automation::Automated, false),
        )]);
        tray.view.daemon_alive = true;
        tray.icons = icons;
        assert_eq!(tray.icon_name(), "tisvlay-automated");

        tray.view.tvs.get_mut(&id).unwrap().automation = payload::Automation::Paused;
        assert_eq!(tray.badge(), Some(Badge::Paused));
        assert_eq!(tray.icon_name(), "tisvlay-display");

        tray.view.tvs.get_mut(&id).unwrap().automation = payload::Automation::Unmanaged;
        assert_eq!(tray.badge(), None);
        assert_eq!(tray.icon_name(), "tisvlay-display");
    }

    /// A TV's row takes its automation's glyph alone, the dimmed one when
    /// the TV is off, where the tray's own icons were made.
    #[test]
    fn a_tvs_row_is_its_standings_glyph() {
        let id = Uuid::from_u128(1);
        let mut paused = automation_tv("Den", payload::Automation::Paused, true);
        paused.is_on = true;
        let mut tray = tray_with(&[(id, paused.clone())]);
        let row = |tray: &TvTray, tv: &TvView| {
            let MenuItem::SubMenu(row) = tray.tv_submenu(id, tv) else {
                panic!("a TV's entry is a submenu");
            };
            row.icon_name
        };
        assert!(!row(&tray, &paused).starts_with("tisvlay-"));

        let dir = tempfile::tempdir().unwrap();
        tray.compose_icons(dir.path());
        if dir.path().join("tisvlay-row-paused.svg").exists() {
            assert_eq!(row(&tray, &paused), "tisvlay-row-paused");
            paused.is_on = false;
            assert_eq!(row(&tray, &paused), "tisvlay-row-paused-off");
        }
    }

    /// A TV's automation leads its menu and follows its name in the tooltip,
    /// in words, where it isn't simply automated.
    #[test]
    fn a_tvs_automation_is_said_in_words() {
        use payload::Automation;
        for (automation, stream, words) in [
            (
                Automation::Unresponsive,
                false,
                "Unresponsive: the last action didn't take effect",
            ),
            (Automation::Unreachable, false, "Unreachable"),
            (Automation::Paused, true, "Paused: a stream is live"),
            (Automation::Paused, false, "Paused: on another input"),
        ] {
            let id = Uuid::from_u128(1);
            let mut tray = tray_with(&[(id, automation_tv("Den", automation, stream))]);
            tray.view.daemon_alive = true;
            let MenuItem::SubMenu(mut den) = tray.tv_submenu(id, &tray.view.tvs[&id]) else {
                panic!("a TV's entry is a submenu");
            };
            let line = find_standard_item(&mut den.submenu, words).expect("the automation's line");
            assert!(!line.enabled, "{words}");
            assert!(
                tray.tool_tip()
                    .description
                    .starts_with(&format!("Den ({words})")),
                "{}",
                tray.tool_tip().description
            );
        }
        let id = Uuid::from_u128(1);
        let mut on = automation_tv("Den", Automation::Automated, false);
        on.is_on = true;
        let mut tray = tray_with(&[(id, on)]);
        tray.view.daemon_alive = true;
        assert!(tray.tool_tip().description.starts_with("Den:"));
    }

    #[test]
    fn profile_picker_selects_defaults_and_emits_the_matching_assignment() {
        let tv_id = Uuid::from_u128(1);
        let user_default = tisvlay_core::DEFAULT_USER_PROFILE_UUID;
        let system_default = tisvlay_core::DEFAULT_SYSTEM_PROFILE_UUID;
        let user_custom = Uuid::from_u128(u128::MAX - 1);
        let system_custom = Uuid::from_u128(u128::MAX);
        let mut view = tv("CEC", false, false, false);
        view.user_profile = None;
        view.system_profile = Some(system_custom);

        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut tray = TvTray::new(tx, Arc::new(AtomicBool::new(false)));
        tray.view.daemon_alive = true;
        tray.view.tvs.insert(tv_id, view);
        tray.view
            .user_profiles
            .insert(user_default, "default".into());
        tray.view
            .user_profiles
            .insert(user_custom, "Personal".into());
        tray.view
            .system_profiles
            .insert(system_default, "default".into());
        tray.view
            .system_profiles
            .insert(system_custom, "Work".into());
        let mut menu = tray.menu();

        let MenuItem::SubMenu(tv_menu) = &mut menu[0] else {
            panic!("TV menu entry is a submenu");
        };
        let profiles_index = tv_menu
            .submenu
            .iter()
            .position(
                |item| matches!(item, MenuItem::SubMenu(submenu) if submenu.label == "Profiles"),
            )
            .expect("TV menu has a Profiles submenu");
        let MenuItem::SubMenu(profiles) = &mut tv_menu.submenu[profiles_index] else {
            panic!("Profiles entry is a submenu");
        };
        let MenuItem::SubMenu(user_picker) = &mut profiles.submenu[0] else {
            panic!("User entry is a profile picker");
        };
        assert_eq!(user_picker.label, "User: default");
        let MenuItem::RadioGroup(user_radio) = &mut user_picker.submenu[0] else {
            panic!("User picker is a radio group");
        };
        assert_eq!(user_radio.selected, 0);
        assert_eq!(user_radio.options[1].label, "Personal");
        (user_radio.select)(&mut tray, 1);
        assert!(matches!(
            rx.try_recv(),
            Ok(TrayCommand::SetUserProfile(tv, Some(profile)))
                if tv == tv_id && profile == user_custom
        ));

        let MenuItem::SubMenu(system_picker) = &mut profiles.submenu[1] else {
            panic!("System entry is a profile picker");
        };
        assert_eq!(system_picker.label, "System: Work");
        let MenuItem::RadioGroup(system_radio) = &mut system_picker.submenu[0] else {
            panic!("System picker is a radio group");
        };
        assert_eq!(system_radio.selected, 1);
        assert_eq!(system_radio.options[0].label, "default");
        (system_radio.select)(&mut tray, 0);
        assert!(matches!(
            rx.try_recv(),
            Ok(TrayCommand::SetSystemProfile(tv, Some(profile)))
                if tv == tv_id && profile == system_default
        ));
    }

    #[test]
    fn input_submenu_selects_by_current_id_and_emits_input_id() {
        let tv_id = Uuid::from_u128(1);
        let mut view = tv("Office", true, false, false);
        view.current_input = Some("HDMI_2".into());
        view.inputs = vec![
            ("HDMI_1".into(), "Console".into()),
            ("HDMI_2".into(), "Workstation".into()),
        ];
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut tray = TvTray::new(tx, Arc::new(AtomicBool::new(false)));
        tray.view.daemon_alive = true;
        tray.view.tvs.insert(tv_id, view);
        let mut menu = tray.menu();

        let MenuItem::SubMenu(tv_menu) = &mut menu[0] else {
            panic!("TV entry is a submenu");
        };
        let input_index = tv_menu
            .submenu
            .iter()
            .position(|item| matches!(item, MenuItem::SubMenu(submenu) if submenu.label == "Input"))
            .expect("capable TV has an Input submenu");
        let MenuItem::SubMenu(input) = &mut tv_menu.submenu[input_index] else {
            panic!("Input entry is a submenu");
        };
        let MenuItem::RadioGroup(inputs) = &mut input.submenu[0] else {
            panic!("Input submenu contains radio choices");
        };
        assert_eq!(inputs.selected, 1);
        assert_eq!(inputs.options[0].label, "Console");
        (inputs.select)(&mut tray, 0);
        assert!(matches!(
            rx.try_recv(),
            Ok(TrayCommand::SwitchInput(tv, input))
                if tv == tv_id && input == "HDMI_1"
        ));
    }

    #[test]
    fn managed_menu_action_toggles_the_current_value() {
        let tv_id = Uuid::from_u128(1);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut tray = TvTray::new(tx, Arc::new(AtomicBool::new(false)));
        tray.view.daemon_alive = true;
        let mut view = tv("Office", false, false, false);
        view.managed = true;
        tray.view.tvs.insert(tv_id, view);

        let mut menu = tray.menu();
        let MenuItem::SubMenu(tv_menu) = &mut menu[0] else {
            panic!("TV entry is a submenu");
        };
        let unmanage = tv_menu
            .submenu
            .iter_mut()
            .find_map(|item| match item {
                MenuItem::Standard(item) if item.label == "Unmanage" => Some(item),
                _ => None,
            })
            .expect("managed TV offers Unmanage");
        (unmanage.activate)(&mut tray);
        assert!(matches!(
            rx.try_recv(),
            Ok(TrayCommand::SetManaged(tv, false)) if tv == tv_id
        ));

        let mut view = tv("Office", false, false, false);
        view.managed = false;
        tray.view.tvs.insert(tv_id, view);
        let mut menu = tray.menu();
        let MenuItem::SubMenu(tv_menu) = &mut menu[0] else {
            panic!("TV entry is a submenu");
        };
        let manage = tv_menu
            .submenu
            .iter_mut()
            .find_map(|item| match item {
                MenuItem::Standard(item) if item.label == "Manage" => Some(item),
                _ => None,
            })
            .expect("unmanaged TV offers Manage");
        (manage.activate)(&mut tray);
        assert!(matches!(
            rx.try_recv(),
            Ok(TrayCommand::SetManaged(tv, true)) if tv == tv_id
        ));
    }

    #[test]
    fn live_menu_routes_power_screen_mute_volume_and_backlight_actions() {
        let tv_id = Uuid::from_u128(1);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut tray = TvTray::new(tx, Arc::new(AtomicBool::new(false)));
        tray.view.daemon_alive = true;
        let mut view = tv("Office", true, true, true);
        view.has_screen = true;
        view.has_mute = true;
        view.is_screen_on = true;
        view.volume = Some(40);
        view.muted = Some(false);
        view.backlight = Some(60);
        tray.view.tvs.insert(tv_id, view);
        let mut menu = tray.menu();

        activate_item(&mut tray, &mut menu, "Power Off");
        assert!(matches!(rx.try_recv(), Ok(TrayCommand::PowerOff(tv)) if tv == tv_id));

        activate_item(&mut tray, &mut menu, "Screen Off");
        assert!(matches!(rx.try_recv(), Ok(TrayCommand::ScreenOff(tv)) if tv == tv_id));

        activate_item(&mut tray, &mut menu, "Mute");
        assert!(matches!(rx.try_recv(), Ok(TrayCommand::ToggleMute(tv)) if tv == tv_id));

        activate_item(&mut tray, &mut menu, "Volume Up (+10)");
        assert_eq!(tray.scroll_target, Some(ScrollTarget::Volume));
        assert_eq!(tray.scroll_tv, Some(tv_id));
        assert!(matches!(
            rx.try_recv(),
            Ok(TrayCommand::ScrollBy(tv, ScrollTarget::Volume, 10)) if tv == tv_id
        ));

        activate_item(&mut tray, &mut menu, "Backlight Down (-10)");
        assert_eq!(tray.scroll_target, Some(ScrollTarget::Backlight));
        assert_eq!(tray.scroll_tv, Some(tv_id));
        assert!(matches!(
            rx.try_recv(),
            Ok(TrayCommand::ScrollBy(tv, ScrollTarget::Backlight, -10)) if tv == tv_id
        ));
    }
}
