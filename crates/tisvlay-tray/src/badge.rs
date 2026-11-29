//! The tray's icon with a state drawn into it: the desktop theme's own
//! display, and at its lower right a glyph of the theme's in the state's
//! color, joined into one SVG file that the tray names as its icon.
//!
//! The tray protocol has an overlay for this, and Plasma 6.8 was seen to
//! draw nothing of one sent by name over a theme's icon, and to blur the
//! icon under one sent as pixels (KDE bug 520235). A file of the tray's
//! own is drawn by the desktop from its vector, as sharp as any icon.
//!
//! The display alone is written the same way, for when there is no state to
//! say. Named in the theme, it is the file a desktop picks for its
//! panel's size, and Breeze's small one is a line drawing where the one
//! the states are drawn into is in color.
//!
//! Nothing is rendered here. Each theme file is read by usvg, which
//! takes what a theme may ship (compressed files, colors said by a
//! stylesheet, by `currentColor` or outright) and writes it back as
//! plain shapes, each with its color on it. The glyph's are then set to
//! the state's, and what usvg wrote of the two is joined as text, each
//! under a group with its own scale.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};

use tisvlay_icons::Variant;
use tracing::debug;

use tisvlay::Automation;

/// The theme's names for an icon, the first it has being the one used.
type Icon = &'static [&'static str];

/// The display every mark is drawn into.
const DISPLAY_NAMES: Icon = &["video-display"];
/// Its outline, for the row of a TV nothing acts on.
const OUTLINE_NAMES: Icon = &["video-display", "video-television"];

/// What the tray's icon says with a mark at its lower right: the worst
/// of any TV's automation, or that there's no daemon to ask. A TV nothing
/// acts on has no mark, the display alone saying it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Badge {
    /// The daemon isn't running, or is another release: a red square
    /// with a cross.
    NoDaemon,
    /// A profile's last action on a TV didn't take effect: a red warning
    /// triangle.
    Unresponsive,
    /// An eligible TV can't be reached: an amber disconnected plug.
    Unreachable,
    /// A stream arms a TV, or it is on another input: a blue pause.
    Paused,
    /// The automation is at work: a green play.
    Automated,
}

impl Badge {
    pub(crate) const ALL: [Self; 5] = [
        Self::NoDaemon,
        Self::Unresponsive,
        Self::Unreachable,
        Self::Paused,
        Self::Automated,
    ];

    /// The badge for the worst of the TVs' automation.
    pub(crate) const fn of(automation: Automation) -> Option<Self> {
        match automation {
            Automation::Unresponsive => Some(Self::Unresponsive),
            Automation::Unreachable => Some(Self::Unreachable),
            Automation::Paused => Some(Self::Paused),
            Automation::Automated => Some(Self::Automated),
            Automation::Unmanaged => None,
        }
    }

    /// The icon's name with this badge, as the tray names it.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::NoDaemon => "tisvlay-no-daemon",
            Self::Unresponsive => "tisvlay-unresponsive",
            Self::Unreachable => "tisvlay-unreachable",
            Self::Paused => "tisvlay-paused",
            Self::Automated => "tisvlay-automated",
        }
    }

    /// The theme's glyph for it, by the names a theme may have.
    pub(crate) const fn glyph(self) -> Icon {
        match self {
            Self::NoDaemon => &["dialog-error", "process-stop", "window-close"],
            Self::Unresponsive => &["dialog-warning", "emblem-important"],
            Self::Unreachable => &["network-disconnect", "network-offline", "dialog-cancel"],
            Self::Paused => &["media-playback-pause"],
            Self::Automated => &["media-playback-start"],
        }
    }

    /// Which form of the glyph is asked for first. The two signs are the
    /// theme's colored ones, a shape with a white symbol in it, which its
    /// symbolic form of the same name needn't be: Breeze has none, and the
    /// next name's is another drawing.
    const fn form(self) -> Variant {
        match self {
            Self::NoDaemon | Self::Unresponsive => Variant::Color,
            Self::Unreachable | Self::Paused | Self::Automated => Variant::Symbolic,
        }
    }

    /// The color the glyph is drawn in.
    pub(crate) const fn color(self) -> &'static str {
        match self {
            Self::NoDaemon | Self::Unresponsive => "#da4453",
            Self::Unreachable => "#fdbc4b",
            Self::Paused => "#3daee9",
            Self::Automated => "#2eb85c",
        }
    }

    const fn overlay(self) -> Overlay {
        Overlay {
            name: self.name(),
            glyph: self.glyph(),
            form: self.form(),
            color: self.color(),
        }
    }

    /// The name of this badge's glyph alone, for a TV's row in the menu:
    /// the glyph at the icon's full size in the badge's color, with no
    /// display under it, and dimmed for a TV that is `off`. The menu is
    /// the tray's own, so its rows needn't say whose they are. `None` for
    /// what no TV's row says.
    pub(crate) const fn row(self, off: bool) -> Option<&'static str> {
        Some(match (self, off) {
            (Self::NoDaemon, _) => return None,
            (Self::Unresponsive, false) => "tisvlay-row-unresponsive",
            (Self::Unresponsive, true) => "tisvlay-row-unresponsive-off",
            (Self::Unreachable, false) => "tisvlay-row-unreachable",
            (Self::Unreachable, true) => "tisvlay-row-unreachable-off",
            (Self::Paused, false) => "tisvlay-row-paused",
            (Self::Paused, true) => "tisvlay-row-paused-off",
            (Self::Automated, false) => "tisvlay-row-automated",
            (Self::Automated, true) => "tisvlay-row-automated-off",
        })
    }
}

/// What a notification says with a mark over the display, where it isn't
/// one of the tray icon's own: the glyph says what it is about, a plug
/// for the connection, a link for pairing, a power sign for a wake, and
/// the color how it went. A TV disconnecting takes [`Badge::Unreachable`]'s
/// icon and the daemon going away [`Badge::NoDaemon`]'s.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Notice {
    Connected,
    Paired,
    PairingFailed,
    Waking,
    Awake,
    WakeFailed,
    DaemonBack,
    Updated,
}

/// Went well, didn't, is under way, and wants something of the user.
const GOOD: &str = "#2eb85c";
const BAD: &str = "#da4453";
const UNDER_WAY: &str = "#3daee9";
const ASKS: &str = "#fdbc4b";

impl Notice {
    pub(crate) const ALL: [Self; 8] = [
        Self::Connected,
        Self::Paired,
        Self::PairingFailed,
        Self::Waking,
        Self::Awake,
        Self::WakeFailed,
        Self::DaemonBack,
        Self::Updated,
    ];

    const fn overlay(self) -> Overlay {
        const LINK: Icon = &["link", "insert-link"];
        const POWER: Icon = &["system-shutdown"];
        let (name, glyph, color): (_, Icon, _) = match self {
            Self::Connected => ("tisvlay-connected", &["network-connect"], GOOD),
            Self::Paired => ("tisvlay-paired", LINK, GOOD),
            Self::PairingFailed => ("tisvlay-pairing-failed", LINK, BAD),
            Self::Waking => ("tisvlay-waking", POWER, UNDER_WAY),
            Self::Awake => ("tisvlay-awake", POWER, GOOD),
            Self::WakeFailed => ("tisvlay-wake-failed", POWER, BAD),
            Self::DaemonBack => ("tisvlay-daemon-back", &["dialog-information"], GOOD),
            Self::Updated => ("tisvlay-updated", &["system-reboot", "view-refresh"], ASKS),
        };
        Overlay {
            name,
            glyph,
            // The information sign is a colored one, as the error's is.
            form: match self {
                Self::DaemonBack => Variant::Color,
                _ => Variant::Symbolic,
            },
            color,
        }
    }
}

/// A glyph of the theme's and the color it is drawn in over the display,
/// under the name the icon is kept by.
#[derive(Clone, Copy, Debug)]
struct Overlay {
    name: &'static str,
    glyph: Icon,
    form: Variant,
    color: &'static str,
}

/// Every icon that is the display with an overlay.
fn overlays() -> impl Iterator<Item = Overlay> {
    Badge::ALL
        .into_iter()
        .map(Badge::overlay)
        .chain(Notice::ALL.into_iter().map(Notice::overlay))
}

/// The side of the composed icon, in its own units.
const SIDE: f32 = 64.0;
/// The side of an overlay: the icon's lower right quarter, the same for
/// every one.
const OVERLAY_SIDE: f32 = 32.0;
/// How much of a row's glyph shows for a TV that is off.
const OFF_OPACITY: f32 = 0.4;
/// The row of a TV nothing acts on: the display's outline, in gray.
const ROW_UNMANAGED: &str = "tisvlay-row-unmanaged";
const UNMANAGED_COLOR: &str = "#9aa3ab";
/// The width of the dark edge that keeps a badge apart from the display
/// under it, and its color.
const EDGE: f32 = 2.4;
const EDGE_COLOR: &str = "#1b1e20";

/// The name of the display alone, composed as the others are.
const PLAIN: &str = "tisvlay-display";

/// A theme's file as usvg wrote it back: what is inside its root
/// element, and the side of the square its drawing fills.
struct Drawing {
    body: String,
    side: f32,
}

/// Reads an icon file as a drawing, the ids in it starting `prefix`, so
/// that two drawings joined into one file don't share any. `None` for
/// what usvg can't read, a bitmap among them, and for a drawing with
/// nothing in it.
fn drawing(file: &[u8], prefix: &str) -> Option<Drawing> {
    let tree = usvg::Tree::from_data(file, &usvg::Options::default()).ok()?;
    let side = tree.size().width().max(tree.size().height());
    let written = tree.to_string(&usvg::WriteOptions {
        id_prefix: Some(prefix.to_string()),
        ..usvg::WriteOptions::default()
    });
    // What usvg writes is one root element around the shapes.
    let open = written.find("<svg")?;
    let tag_end = open.checked_add(written.get(open..)?.find('>')?)?;
    let body = written.get(tag_end.checked_add(1)?..written.rfind("</svg>")?)?;
    (side.is_finite() && side > 0.0 && !body.trim().is_empty()).then(|| Drawing {
        body: body.to_string(),
        side,
    })
}

/// The value of attribute `name` in a tag usvg wrote, and where it is.
fn value<'a>(tag: &'a str, name: &str) -> Option<(std::ops::Range<usize>, &'a str)> {
    let opening = format!(" {name}=\"");
    let start = tag.find(&opening)?.checked_add(opening.len())?;
    let end = start.checked_add(tag.get(start..)?.find('"')?)?;
    Some((start..end, tag.get(start..end)?))
}

/// A tag with every fill and stroke it has in `color`. What it leaves
/// unfilled stays so: a theme's glyph may carry a box of no fill around
/// it, which would come out a solid square. With `edge`, a shape that is
/// filled and has no stroke gets one that wide, for the dark edge under
/// a badge. With `spare_white`, a shape filled white is left as it is.
fn recolored_tag(tag: &str, color: &str, edge: Option<f32>, spare_white: bool) -> String {
    if spare_white && value(tag, "fill").is_some_and(|(_, fill)| fill == WHITE) {
        return tag.to_string();
    }
    let mut tag = tag.to_string();
    let filled = value(&tag, "fill").is_some_and(|(_, fill)| fill != "none");
    if let (true, Some((place, _))) = (filled, value(&tag, "fill")) {
        tag.replace_range(place, color);
    }
    match (value(&tag, "stroke"), edge) {
        (Some((_, "none")), Some(width)) if filled => {
            tag = tag.replacen(
                " stroke=\"none\"",
                &format!(" stroke=\"{color}\" stroke-width=\"{width}\" stroke-linejoin=\"round\""),
                1,
            );
        }
        (Some((_, "none")) | None, _) => {}
        (Some((place, _)), _) => tag.replace_range(place, color),
    }
    tag
}

/// A drawing usvg wrote, with every fill and stroke in `color`, whatever
/// way the theme colored it: usvg has written each as a plain value on
/// its shape by then. What is inside a mask is left as it is, a mask's
/// colors being what it lets through and not what is seen. With
/// `spare_white`, so is a shape filled white: the symbol in a sign.
fn recolored(body: &str, color: &str, edge: Option<f32>, spare_white: bool) -> String {
    let mut out = String::with_capacity(body.len().saturating_add(128));
    let mut rest = body;
    let mut masks = 0usize;
    while let Some(open) = rest.find('<') {
        let (before, tag_on) = rest.split_at(open);
        out.push_str(before);
        let Some(close) = tag_on.find('>') else {
            out.push_str(tag_on);
            return out;
        };
        let (tag, after) = tag_on.split_at(close.saturating_add(1));
        if tag.starts_with("</mask") {
            masks = masks.saturating_sub(1);
        }
        if masks == 0 && !tag.starts_with("</") {
            out.push_str(&recolored_tag(tag, color, edge, spare_white));
        } else {
            out.push_str(tag);
        }
        if tag.starts_with("<mask") && !tag.ends_with("/>") {
            masks = masks.saturating_add(1);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// White as usvg writes it.
const WHITE: &str = "#ffffff";

/// Whether a drawing is a sign: a filled shape with a white symbol in it,
/// as a theme draws its error and its warning. Recolored whole it would
/// come out a solid shape, so its white is kept. A glyph that is white
/// throughout is no sign, and takes the badge's color like any other.
fn is_a_sign(body: &str) -> bool {
    let (mut white, mut other) = (false, false);
    for (at, opening) in body.match_indices(" fill=\"") {
        let fill = body
            .get(at.saturating_add(opening.len())..)
            .and_then(|rest| rest.get(..rest.find('"')?));
        match fill {
            Some("none") | None => {}
            Some(WHITE) => white = true,
            Some(_) => other = true,
        }
    }
    white && other
}

/// The display alone at the composed icons' size, as one SVG file: `None`
/// if the file isn't a drawing.
fn alone(display: &[u8]) -> Option<String> {
    let display = drawing(display, "display-")?;
    Some(format!(
        concat!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" "#,
            r#"viewBox="0 0 {side} {side}" width="{side}" height="{side}">"#,
            r#"<g transform="scale({scale})">{display}</g></svg>"#
        ),
        side = SIDE,
        scale = SIDE / display.side,
        display = display.body,
    ))
}

/// A glyph alone at the icon's full size in `color`, as one SVG file,
/// let through only in part if `dimmed`: `None` if the file isn't a
/// drawing.
fn glyph_alone(glyph: &[u8], color: &str, dimmed: bool) -> Option<String> {
    let glyph = drawing(glyph, "glyph-")?;
    let body = recolored(&glyph.body, color, None, is_a_sign(&glyph.body));
    Some(format!(
        concat!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" "#,
            r#"viewBox="0 0 {side} {side}" width="{side}" height="{side}">"#,
            r#"<g transform="scale({scale})" opacity="{opacity}">{body}</g></svg>"#
        ),
        side = SIDE,
        scale = SIDE / glyph.side,
        opacity = if dimmed { OFF_OPACITY } else { 1.0 },
        body = body,
    ))
}

/// The display with a glyph in `color` at its lower right, as one SVG
/// file: `None` if either file isn't a drawing to join.
pub(crate) fn compose(display: &[u8], glyph: &[u8], color: &str) -> Option<String> {
    let display = drawing(display, "display-")?;
    // The glyph twice, each with ids of its own: in the overlay's color,
    // and under that once more, wider and dark, as its edge.
    let tinted = drawing(glyph, "glyph-")?;
    let under = drawing(glyph, "edge-")?;
    let scale = OVERLAY_SIDE / tinted.side;
    let sign = is_a_sign(&tinted.body);
    let tinted = Drawing {
        body: recolored(&tinted.body, color, None, sign),
        side: tinted.side,
    };
    // The edge is the whole glyph in the dark, its symbol too.
    let edged = Drawing {
        body: recolored(&under.body, EDGE_COLOR, Some(EDGE / scale), false),
        side: under.side,
    };
    let at = SIDE - OVERLAY_SIDE;
    let mut svg = String::new();
    // Writing to a String can't fail.
    let _ = write!(
        svg,
        concat!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" "#,
            r#"viewBox="0 0 {side} {side}" width="{side}" height="{side}">"#,
            r#"<g transform="scale({display_scale})">{display}</g>"#,
            r#"<g transform="translate({at},{at}) scale({scale})">{edge}{glyph}</g>"#,
            "</svg>"
        ),
        side = SIDE,
        display_scale = SIDE / display.side,
        display = display.body,
        at = at,
        scale = scale,
        edge = edged.body,
        glyph = tinted.body,
    );
    Some(svg)
}

/// The composed icons, in a directory the tray names as its icon theme
/// path.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub(crate) struct Icons {
    dir: PathBuf,
    /// The names of the icons that were made.
    made: BTreeSet<&'static str>,
}

impl Icons {
    /// Composes an icon for each badge from the desktop theme's files
    /// into `dir`, which is made if it isn't there, for this user alone.
    /// A badge whose glyph the theme hasn't, or whose file can't be
    /// joined or written, is left out, and the tray shows the plain display
    /// for it.
    ///
    /// A theme with the display in symbolic form alone gets none: a desktop
    /// draws that in its panel's own color, light on a dark panel, and
    /// joined into a file here it would keep the one color its theme
    /// wrote it in, dark on that panel beside a bright badge.
    pub(crate) fn make(dir: &Path) -> Self {
        let display = tisvlay_icons::resolve(DISPLAY_NAMES, Variant::Color).filter(|path| {
            let symbolic = path
                .file_stem()
                .is_some_and(|stem| stem.to_string_lossy().ends_with("-symbolic"));
            if symbolic {
                debug!(
                    display = %path.display(),
                    "the theme has the display in symbolic form alone, so the tray's icon is the plain display in every state"
                );
            }
            !symbolic
        });
        // The outline for an unmanaged TV's row is a symbolic drawing or
        // none: a colored display recolored whole would be a gray slab.
        let outline = tisvlay_icons::resolve(OUTLINE_NAMES, Variant::Symbolic).filter(|path| {
            path.file_stem()
                .is_some_and(|stem| stem.to_string_lossy().ends_with("-symbolic"))
        });
        Self::from(
            dir,
            display.as_deref(),
            outline.as_deref(),
            tisvlay_icons::resolve,
        )
    }

    /// As [`make`](Self::make), from the display's file and each glyph's.
    fn from(
        dir: &Path,
        display: Option<&Path>,
        outline: Option<&Path>,
        glyph: impl Fn(Icon, Variant) -> Option<PathBuf>,
    ) -> Self {
        // Whole, since a desktop reads the path from where it is itself.
        let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
        let mut icons = Self {
            dir,
            made: BTreeSet::new(),
        };
        // A file that isn't a drawing is no display either: nothing is
        // made, the rows' glyphs included, so the tray's icons are all
        // the theme's own or all its own.
        let display = display
            .and_then(|path| std::fs::read(path).ok())
            .filter(|display| drawing(display, "").is_some());
        let Some(display) = display else {
            debug!(
                "the theme has no display to draw a state into, so the tray's icons are the theme's own"
            );
            return icons;
        };
        // The user's alone, as the daemon makes the directory above it,
        // which this may be the first to make.
        let made = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&icons.dir);
        if let Err(error) = made {
            debug!(dir = %icons.dir.display(), %error, "the tray's icons have nowhere to be kept");
            return icons;
        }
        // Written beside its name and moved onto it, so that a desktop
        // never reads half a file.
        let write = |name: &str, svg: Option<String>| {
            let file = icons.dir.join(format!("{name}.svg"));
            let draft = icons.dir.join(format!("{name}.svg.new"));
            svg.is_some_and(|svg| {
                std::fs::write(&draft, svg).is_ok() && std::fs::rename(&draft, &file).is_ok()
            })
        };
        // The display alone too, from the same file: named in the theme, a
        // desktop picks the file for its panel's size, which in Breeze
        // is a line drawing where the one the states are drawn into is
        // in color, and the icon would change its looks with the
        // automation.
        let mut made = BTreeSet::new();
        let mut keep = |name: &'static str, svg: Option<String>| {
            if write(name, svg) {
                made.insert(name);
            } else {
                debug!(
                    icon = name,
                    "this icon couldn't be made, and is the theme's own"
                );
            }
        };
        keep(PLAIN, alone(&display));
        let read = |names: Icon, form: Variant| {
            glyph(names, form).and_then(|path| std::fs::read(path).ok())
        };
        for overlay in overlays() {
            let composed = read(overlay.glyph, overlay.form)
                .and_then(|glyph| compose(&display, &glyph, overlay.color));
            keep(overlay.name, composed);
        }
        // A TV's row in the menu: its automation's glyph alone, as it is
        // and dimmed.
        for badge in Badge::ALL {
            let glyph = read(badge.glyph(), badge.form());
            for off in [false, true] {
                if let Some(name) = badge.row(off) {
                    let alone = glyph
                        .as_deref()
                        .and_then(|glyph| glyph_alone(glyph, badge.color(), off));
                    keep(name, alone);
                }
            }
        }
        let outline = outline
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|outline| glyph_alone(&outline, UNMANAGED_COLOR, false));
        keep(ROW_UNMANAGED, outline);
        icons.made = made;
        icons
    }

    /// Where the icons are, for the tray's icon theme path: empty if
    /// none was made.
    pub(crate) fn dir(&self) -> &Path {
        if self.made.is_empty() {
            Path::new("")
        } else {
            &self.dir
        }
    }

    /// `name`, if an icon was made under it.
    fn made(&self, name: &'static str) -> Option<&'static str> {
        self.made.contains(name).then_some(name)
    }

    /// The name of the display alone, if it was made.
    pub(crate) fn plain(&self) -> Option<&'static str> {
        self.made(PLAIN)
    }

    /// The icon's name with `badge`, if it was made.
    pub(crate) fn name(&self, badge: Badge) -> Option<&'static str> {
        self.made(badge.name())
    }

    /// The name of the icon for the row of a TV in `automation`, on or
    /// `off`, if it was made.
    pub(crate) fn row(&self, automation: Automation, off: bool) -> Option<&'static str> {
        match Badge::of(automation) {
            Some(badge) => self.made(badge.row(off)?),
            None => self.made(ROW_UNMANAGED),
        }
    }

    /// The file of the icon made under `name`. A notification names its
    /// icon by its file: it is shown by the desktop's notification
    /// service, which the tray's icon theme path doesn't reach.
    fn file(&self, name: Option<&'static str>) -> Option<PathBuf> {
        name.map(|name| self.dir.join(format!("{name}.svg")))
    }

    /// The file of the display with `badge`, if it was made.
    pub(crate) fn badge_file(&self, badge: Badge) -> Option<PathBuf> {
        self.file(self.name(badge))
    }

    /// The file of the display with `notice`'s overlay, if it was made.
    pub(crate) fn notice_file(&self, notice: Notice) -> Option<PathBuf> {
        self.file(self.made(notice.overlay().name))
    }

    /// A notification's icon: `file` where it was made, and the theme's
    /// icon `named` otherwise.
    fn icon(file: Option<PathBuf>, named: &str) -> String {
        file.map_or_else(
            || named.to_string(),
            |file| file.to_string_lossy().into_owned(),
        )
    }

    /// The icon of a notification that says what `badge` says.
    pub(crate) fn badge_icon(&self, badge: Badge, named: &str) -> String {
        Self::icon(self.badge_file(badge), named)
    }

    /// The icon of a notification of `notice`.
    pub(crate) fn notice_icon(&self, notice: Notice, named: &str) -> String {
        Self::icon(self.notice_file(notice), named)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISPLAY: &[u8] = br##"<svg viewBox="0 0 32 32" xmlns="http://www.w3.org/2000/svg"><rect width="32" height="16" fill="#888"/></svg>"##;
    /// A glyph colored as Breeze colors one: by a stylesheet's class.
    const GLYPH: &[u8] = br##"<?xml version="1.0" encoding="UTF-8"?>
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">
    <style type="text/css" id="current-color-scheme">.ColorScheme-Text { color: #fcfcfc; } </style>
    <path d="m2 2v12h4v-12z" class="ColorScheme-Text" fill="currentColor"/>
</svg>"##;
    /// One colored as Adwaita colors one, outright, and one with a
    /// color in a shape's own style, as Breeze has too.
    const OUTRIGHT: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="16px" height="16px" viewBox="0 0 16 16"><path fill="#2e3436" d="M2 2v12l12-6z"/></svg>"##;
    const STYLED: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><style>.Bad { color: #da4453; }</style><path style="fill:currentColor" class="Bad" d="M2 2v12l12-6z"/></svg>"##;

    /// The fills and strokes a file names, apart from `none`.
    fn colors(svg: &str) -> Vec<&str> {
        let mut found: Vec<&str> = ["fill=\"", "stroke=\""]
            .into_iter()
            .flat_map(|attribute| {
                svg.match_indices(attribute).filter_map(move |(at, _)| {
                    let value = svg.get(at + attribute.len()..)?;
                    value.get(..value.find('"')?)
                })
            })
            .filter(|color| *color != "none")
            .collect();
        found.sort_unstable();
        found.dedup();
        found
    }

    /// The display fills the icon in its own colors, and the glyph is at
    /// its lower right in the badge's color over a dark edge, however
    /// the theme colored it. What is written is an SVG file again.
    #[test]
    fn the_display_and_the_glyph_are_joined_into_one_file() {
        for glyph in [GLYPH, OUTRIGHT, STYLED] {
            for badge in Badge::ALL {
                let svg = compose(DISPLAY, glyph, badge.color()).unwrap();
                assert!(svg.starts_with("<svg "));
                assert!(svg.ends_with("</g></svg>"));
                assert_eq!(svg.matches("<svg").count(), 1);
                assert!(!svg.contains("<style"));
                assert!(svg.contains(r#"viewBox="0 0 64 64""#));
                // The display at twice its size, and the glyph in the
                // icon's lower right quarter, whichever it is.
                assert!(svg.contains(r#"<g transform="scale(2)">"#));
                assert!(svg.contains(r#"<g transform="translate(32,32) scale(2)">"#));
                // The display's gray, the edge's dark and the badge's color,
                // and none of what the theme had the glyph in.
                assert_eq!(
                    colors(&svg),
                    {
                        let mut expected = vec!["#888888", EDGE_COLOR, badge.color()];
                        expected.sort_unstable();
                        expected
                    },
                    "{svg}"
                );
                assert!(svg.contains(&format!(r#"stroke="{EDGE_COLOR}""#)));
                // Read back, it is a drawing of the icon's size.
                let read = usvg::Tree::from_data(svg.as_bytes(), &usvg::Options::default());
                assert!(read.is_ok_and(|tree| tree.size().width() == SIDE));
            }
        }
    }

    /// A glyph's unfilled box stays unfilled, its strokes take the
    /// badge's color, what is in a mask is left alone, and ids two files
    /// share are told apart in the one they are joined into.
    #[test]
    fn a_glyph_is_recolored_shape_by_shape_and_ids_are_kept_apart() {
        const BOXED: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><rect width="16" height="16" fill="none"/><path fill="#2e3436" d="M2 2v12l12-6z"/><path fill="none" stroke="#2e3436" stroke-width="2" d="M1 15h14"/></svg>"##;
        let svg = compose(DISPLAY, BOXED, Badge::Automated.color()).unwrap();
        // The display's gray, the edge's dark and the badge's green: the
        // theme's own color is gone from fills and strokes alike.
        let mut expected = vec!["#888888", EDGE_COLOR, Badge::Automated.color()];
        expected.sort_unstable();
        assert_eq!(colors(&svg), expected, "{svg}");
        // The box and the line are unfilled still, in each of the
        // glyph's two copies, and one shape of each copy is filled.
        assert_eq!(svg.matches(r#"fill="none""#).count(), 4, "{svg}");
        let green = format!(r#"fill="{}""#, Badge::Automated.color());
        assert_eq!(svg.matches(green.as_str()).count(), 1, "{svg}");

        let masked = recolored(
            r##"<mask id="m"><path fill="#ffffff" d="M0 0"/></mask><path fill="#222222" stroke="none" d="M1 1"/>"##,
            "#00ff00",
            None,
            false,
        );
        assert_eq!(
            masked,
            r##"<mask id="m"><path fill="#ffffff" d="M0 0"/></mask><path fill="#00ff00" stroke="none" d="M1 1"/>"##
        );
        let edged = recolored(
            r##"<path fill="#222222" stroke="none" d="M1 1"/>"##,
            "#000000",
            Some(1.5),
            false,
        );
        assert_eq!(
            edged,
            r##"<path fill="#000000" stroke="#000000" stroke-width="1.5" stroke-linejoin="round" d="M1 1"/>"##
        );

        // A display and a glyph that each name a gradient `a`.
        const SHADED: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><linearGradient id="a"><stop offset="0" stop-color="#111"/><stop offset="1" stop-color="#eee"/></linearGradient><path fill="url(#a)" d="M0 0h16v16H0z"/></svg>"##;
        let svg = compose(SHADED, SHADED, Badge::Paused.color()).unwrap();
        let mut ids: Vec<&str> = svg
            .match_indices(" id=\"")
            .filter_map(|(at, opening)| {
                let id = svg.get(at + opening.len()..)?;
                id.get(..id.find('"')?)
            })
            .collect();
        assert!(ids.iter().any(|id| id.starts_with("display-")), "{ids:?}");
        let all = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), all, "an id is used twice: {svg}");
        assert!(svg.contains("url(#display-"), "{svg}");
    }

    /// A sign keeps its white symbol in the badge's color, and a glyph
    /// that is white throughout takes the color whole.
    #[test]
    fn a_sign_keeps_its_symbol_white() {
        const SIGN: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 22 22"><rect x="3" y="3" width="16" height="16" fill="#da4453"/><path fill="#fff" d="M6 5l10 12z"/></svg>"##;
        let svg = compose(DISPLAY, SIGN, Badge::NoDaemon.color()).unwrap();
        let mut expected = vec!["#888888", EDGE_COLOR, Badge::NoDaemon.color(), WHITE];
        expected.sort_unstable();
        assert_eq!(colors(&svg), expected, "{svg}");
        assert_eq!(svg.matches(r##"fill="#ffffff""##).count(), 1, "{svg}");

        const ALL_WHITE: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 22 22"><path fill="#fff" d="M3 3v16l16-8z"/></svg>"##;
        let svg = compose(DISPLAY, ALL_WHITE, Badge::Automated.color()).unwrap();
        assert!(!svg.contains(WHITE), "{svg}");
    }

    /// What isn't an SVG drawing, or has nothing drawn in it, joins
    /// nothing.
    #[test]
    fn a_drawing_is_read_from_an_svg_file_or_not_at_all() {
        assert!(drawing(DISPLAY, "").is_some_and(|read| read.side == 32.0));
        let sized = br#"<svg height="22px" width="22px" xmlns="http://www.w3.org/2000/svg"><path d="M0 0h4v4z"/></svg>"#;
        assert!(drawing(sized, "").is_some_and(|read| read.side == 22.0));
        for not in [
            &b""[..],
            b"\x89PNG\r\n\x1a\n",
            b"<svg/>",
            br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"></svg>"#,
            br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path"#,
        ] {
            assert!(drawing(not, "").is_none(), "{not:?}");
            assert!(compose(not, GLYPH, Badge::Automated.color()).is_none());
            assert!(compose(DISPLAY, not, Badge::Automated.color()).is_none());
        }
    }

    /// An icon is made for each badge whose glyph there is, in the
    /// directory, and only those are named.
    #[test]
    fn an_icon_is_made_for_each_badge_whose_glyph_there_is() {
        let dir = tempfile::tempdir().unwrap();
        let display = dir.path().join("display.svg");
        let glyph = dir.path().join("glyph.svg");
        let bitmap = dir.path().join("bitmap.png");
        std::fs::write(&display, DISPLAY).unwrap();
        std::fs::write(&glyph, GLYPH).unwrap();
        std::fs::write(&bitmap, b"\x89PNG").unwrap();
        let out = dir.path().join("made/icons");

        // The theme has the play and the pause, a bitmap for the warning,
        // and nothing else: no outline either.
        let theme = |names: Icon, _form: Variant| {
            if names == Badge::Automated.glyph() || names == Badge::Paused.glyph() {
                Some(glyph.clone())
            } else if names == Badge::Unresponsive.glyph() {
                Some(bitmap.clone())
            } else {
                None
            }
        };
        let icons = Icons::from(&out, Some(&display), None, theme);
        assert_eq!(icons.dir(), out);
        assert_eq!(icons.name(Badge::Automated), Some("tisvlay-automated"));
        assert_eq!(icons.name(Badge::Paused), Some("tisvlay-paused"));
        assert_eq!(icons.name(Badge::Unresponsive), None);
        assert_eq!(icons.name(Badge::Unreachable), None);
        let paused = std::fs::read_to_string(out.join("tisvlay-paused.svg")).unwrap();
        assert_eq!(
            paused,
            compose(DISPLAY, GLYPH, Badge::Paused.color()).unwrap()
        );
        assert!(!out.join("tisvlay-unresponsive.svg").exists());
        // The display alone is made beside them, at the same size.
        assert_eq!(icons.plain(), Some("tisvlay-display"));
        let plain = std::fs::read_to_string(out.join("tisvlay-display.svg")).unwrap();
        assert_eq!(plain, alone(DISPLAY).unwrap());
        assert!(plain.contains(r#"viewBox="0 0 64 64""#));
        assert!(plain.contains(r#"<g transform="scale(2)">"#));
        assert!(paused.starts_with(plain.trim_end_matches("</svg>")));
        assert_eq!(
            icons.badge_file(Badge::Paused),
            Some(out.join("tisvlay-paused.svg"))
        );
        assert_eq!(icons.badge_file(Badge::Unreachable), None);

        // A row's glyph is made alone, as it is and dimmed, for each
        // one whose glyph there is; an unmanaged TV's needs the
        // outline, which this theme hasn't.
        assert_eq!(
            icons.row(Automation::Paused, false),
            Some("tisvlay-row-paused")
        );
        assert_eq!(
            icons.row(Automation::Paused, true),
            Some("tisvlay-row-paused-off")
        );
        assert_eq!(icons.row(Automation::Unresponsive, false), None);
        assert_eq!(icons.row(Automation::Unmanaged, false), None);
        let row = std::fs::read_to_string(out.join("tisvlay-row-paused.svg")).unwrap();
        let off = std::fs::read_to_string(out.join("tisvlay-row-paused-off.svg")).unwrap();
        // Full size, in the badge's color alone, with no display under it.
        assert!(
            row.contains(r#"<g transform="scale(4)" opacity="1">"#),
            "{row}"
        );
        assert_eq!(colors(&row), vec![Badge::Paused.color()], "{row}");
        assert!(off.contains(r#"opacity="0.4""#), "{off}");

        // A notification's icon needs its own glyph, which this theme
        // hasn't; with one, it is the display with it in its color.
        assert_eq!(icons.notice_file(Notice::Paired), None);
        let with_links = Icons::from(&out, Some(&display), Some(&glyph), |_, _| {
            Some(glyph.clone())
        });
        assert_eq!(
            with_links.notice_file(Notice::Paired),
            Some(out.join("tisvlay-paired.svg"))
        );
        let paired = std::fs::read_to_string(out.join("tisvlay-paired.svg")).unwrap();
        assert_eq!(paired, compose(DISPLAY, GLYPH, GOOD).unwrap());
        assert_eq!(
            with_links.row(Automation::Unmanaged, true),
            Some("tisvlay-row-unmanaged")
        );

        // Without a display to join to, or a directory to write in, none is
        // made, and no path is named.
        for none in [
            Icons::from(&out, None, None, |_, _| Some(glyph.clone())),
            Icons::from(&out, Some(&bitmap), None, |_, _| Some(glyph.clone())),
            Icons::from(
                &display.join("under-a-file"),
                Some(&display),
                None,
                |_, _| Some(glyph.clone()),
            ),
            Icons::default(),
        ] {
            assert_eq!(none.dir(), Path::new(""));
            assert!(Badge::ALL.iter().all(|badge| none.name(*badge).is_none()));
            assert_eq!(none.plain(), None);
            assert_eq!(none.row(Automation::Paused, false), None);
            assert_eq!(none.notice_file(Notice::Paired), None);
        }
    }

    /// From the desktop's own theme, whatever this machine has: each
    /// icon named is a file that was written.
    #[test]
    fn the_icons_made_from_the_theme_are_the_ones_named() {
        let dir = tempfile::tempdir().unwrap();
        let icons = Icons::make(dir.path());
        for badge in Badge::ALL {
            let file = dir.path().join(format!("{}.svg", badge.name()));
            assert_eq!(icons.name(badge).is_some(), file.exists(), "{badge:?}");
        }
    }
}
