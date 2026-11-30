//! The mark for how a TV's automation stands: one theme glyph and one
//! color for each of its five states. The tray draws them into its icon
//! and its menu's rows, and the window beside a TV's name, from this one
//! table, so the two can't come to show different marks.

use std::path::PathBuf;

use crate::{Variant, compose};

/// How a TV's automation stands, as a mark is drawn for it. The states
/// are the daemon's (`tisvlay_protocol::payload::Automation`), named
/// here by their wire tokens so this crate needn't know the protocol.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mark {
    /// The automation is at work: a green play.
    Automated,
    /// A stream arms the TV, or it is on another input: a blue pause.
    Paused,
    /// The TV can't be reached: an amber disconnected plug.
    Unreachable,
    /// A profile's last action didn't take effect: a red warning sign.
    Unresponsive,
    /// The profiles don't act on the TV: the display's outline, in gray.
    Unmanaged,
}

impl Mark {
    /// The mark for a wire token; an unknown one is a TV nothing is
    /// known to act on.
    pub fn of(token: &str) -> Self {
        match token {
            "automated" => Self::Automated,
            "paused" => Self::Paused,
            "unreachable" => Self::Unreachable,
            "unresponsive" => Self::Unresponsive,
            _ => Self::Unmanaged,
        }
    }

    /// The theme's glyph for it, by the names a theme may have.
    pub const fn names(self) -> &'static [&'static str] {
        match self {
            Self::Automated => &["media-playback-start"],
            Self::Paused => &["media-playback-pause"],
            Self::Unreachable => &["network-disconnect", "network-offline", "dialog-cancel"],
            Self::Unresponsive => &["dialog-warning", "emblem-important"],
            Self::Unmanaged => &["video-display", "video-television"],
        }
    }

    /// Which form of the glyph is asked for first. The warning is the
    /// theme's colored sign, a shape with a white symbol in it, which its
    /// symbolic form of the same name needn't be: Breeze has none, and
    /// the next name's is another drawing.
    pub const fn form(self) -> Variant {
        match self {
            Self::Unresponsive => Variant::Color,
            Self::Automated | Self::Paused | Self::Unreachable | Self::Unmanaged => {
                Variant::Symbolic
            }
        }
    }

    /// The color the glyph is drawn in.
    pub const fn color(self) -> &'static str {
        match self {
            Self::Automated => "#2eb85c",
            Self::Paused => "#3daee9",
            Self::Unreachable => "#fdbc4b",
            Self::Unresponsive => "#da4453",
            Self::Unmanaged => "#9aa3ab",
        }
    }

    /// The theme's file for the glyph. The outline of a TV nothing acts
    /// on is a symbolic drawing or none: a colored display recolored
    /// whole would be a gray slab.
    pub fn file(self) -> Option<PathBuf> {
        crate::resolve(self.names(), self.form()).filter(|path| {
            self != Self::Unmanaged
                || path
                    .file_stem()
                    .is_some_and(|stem| stem.to_string_lossy().ends_with("-symbolic"))
        })
    }

    /// The glyph alone in its color, as one SVG file's text, let through
    /// only in part if `dimmed`: `None` where the theme hasn't the glyph
    /// or its file isn't a drawing.
    pub fn svg(self, dimmed: bool) -> Option<String> {
        let glyph = std::fs::read(self.file()?).ok()?;
        compose::glyph_alone(&glyph, self.color(), dimmed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every state has a mark of its own, and what isn't a state's token
    /// is a TV nothing acts on.
    #[test]
    fn a_token_names_its_mark() {
        for (token, mark) in [
            ("automated", Mark::Automated),
            ("paused", Mark::Paused),
            ("unreachable", Mark::Unreachable),
            ("unresponsive", Mark::Unresponsive),
            ("unmanaged", Mark::Unmanaged),
            ("", Mark::Unmanaged),
            ("something else", Mark::Unmanaged),
        ] {
            assert_eq!(Mark::of(token), mark, "{token:?}");
        }
    }

    /// From the desktop's own theme, whatever this machine has: a mark
    /// that is made is an SVG drawing in the mark's color.
    #[test]
    fn a_mark_made_from_the_theme_is_in_its_color() {
        for mark in [
            Mark::Automated,
            Mark::Paused,
            Mark::Unreachable,
            Mark::Unresponsive,
            Mark::Unmanaged,
        ] {
            if let Some(svg) = mark.svg(false) {
                assert!(svg.starts_with("<svg "), "{mark:?}");
                assert!(svg.contains(mark.color()), "{mark:?}: {svg}");
            }
        }
    }
}
