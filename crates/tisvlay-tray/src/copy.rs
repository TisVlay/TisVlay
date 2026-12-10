//! The notifications' words, apart from the tasks that send them: each is
//! a whole message for its case, so a test reads them all without a
//! running stack, and a new phase has to say what it shows.

use tisvlay_protocol::payload::{Automation, PairingPhase, PowerPhase};

use crate::badge::{Badge, Notice};
use crate::i18n::gettext;

/// A TV's link coming up or going down.
pub(crate) fn connection(name: &str, connected: bool) -> String {
    let message = if connected {
        gettext("{0} connected")
    } else {
        gettext("{0} disconnected")
    };
    message.replace("{0}", name)
}

/// A TV whose automation came to want a look: the summary and the body,
/// with its icon as a badge and the theme's icon where that wasn't made.
/// `None` for the states nothing is said of.
pub(crate) fn automation(
    state: Automation,
    name: &str,
) -> Option<(String, String, Badge, &'static str)> {
    let (summary, body, badge, icon) = match state {
        Automation::Unreachable => (
            gettext("{0} is unreachable"),
            gettext("It isn't answering, so its profiles can't act on it."),
            Badge::Unreachable,
            "network-offline",
        ),
        Automation::Unresponsive => (
            gettext("{0} is unresponsive"),
            gettext("The last action a profile took on it didn't take effect."),
            Badge::Unresponsive,
            "dialog-warning",
        ),
        Automation::Unmanaged | Automation::Automated | Automation::Paused => return None,
    };
    Some((summary.replace("{0}", name), body, badge, icon))
}

/// The daemon coming back or going away.
pub(crate) fn daemon(alive: bool) -> String {
    if alive {
        gettext("TisVlay daemon is back online")
    } else {
        gettext("TisVlay daemon went offline")
    }
}

/// A daemon of a release this tray can't talk to.
pub(crate) fn updated() -> String {
    gettext("TisVlay was updated")
}

/// What a notification calls a TV the view doesn't know.
pub(crate) fn unnamed_tv() -> String {
    // Translators: stands in for a TV's name where it isn't known, as in "TV paired"
    gettext("TV")
}

/// A pairing phase's summary, with its icon and the theme's icon where
/// that wasn't made. Only the phases that end a pairing say anything:
/// its progress is the wizard's to show.
pub(crate) fn pairing(phase: PairingPhase, name: &str) -> Option<(String, Notice, &'static str)> {
    let (message, notice, icon) = match phase {
        PairingPhase::Complete => (gettext("{0} paired"), Notice::Paired, "security-high"),
        PairingPhase::Failed => (
            gettext("Pairing {0} failed"),
            Notice::PairingFailed,
            "dialog-error",
        ),
        PairingPhase::AwaitingTv | PairingPhase::AwaitingInput => return None,
    };
    Some((message.replace("{0}", name), notice, icon))
}

/// A wake's summary for the phases that are news: sent, awake, failed.
pub(crate) fn wake(phase: PowerPhase, name: &str) -> Option<(String, Notice, &'static str)> {
    let (message, notice, icon) = match phase {
        PowerPhase::WolSent => (gettext("Waking {0}…"), Notice::Waking, "system-run"),
        PowerPhase::Connected => (gettext("{0} is awake"), Notice::Awake, "video-display"),
        PowerPhase::Failed => (
            gettext("Waking {0} failed"),
            Notice::WakeFailed,
            "dialog-error",
        ),
        PowerPhase::Connecting | PowerPhase::AwaitingNetwork | PowerPhase::AwaitingDevice => {
            return None;
        }
    };
    Some((message.replace("{0}", name), notice, icon))
}

/// The settings pane's test notification: summary and body.
pub(crate) fn test() -> (String, String) {
    (
        gettext("Test notification"),
        gettext("TisVlay tray notifications are working."),
    )
}
