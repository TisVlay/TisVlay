//! One SVG made from the desktop theme's own: a glyph in a color, alone
//! or drawn over another icon's lower right, for a consumer that wants
//! the theme's drawing in a color the theme didn't give it. The tray
//! composes its icon, its menu rows' and its notifications' this way,
//! and the window loads the same glyphs, so the two show one mark.
//!
//! Nothing is rendered here. Each theme file is read by usvg, which
//! takes what a theme may ship (compressed files, colors said by a
//! stylesheet, by `currentColor` or outright) and writes it back as
//! plain shapes, each with its color on it. The glyph's are then set to
//! the color asked for, and what usvg wrote is joined as text, each
//! drawing under a group with its own scale.

use std::fmt::Write as _;

/// The side of the composed icon, in its own units.
pub const SIDE: f32 = 64.0;
/// The side of an overlay: the icon's lower right quarter, the same for
/// every one.
pub const OVERLAY_SIDE: f32 = 32.0;
/// How much of a row's glyph shows for a TV that is off.
pub const OFF_OPACITY: f32 = 0.4;
/// The width of the dark edge that keeps a badge apart from the display
/// under it, and its color.
pub const EDGE: f32 = 2.4;
pub const EDGE_COLOR: &str = "#1b1e20";

/// A theme's file as usvg wrote it back: what is inside its root
/// element, and the side of the square its drawing fills.
#[derive(Debug)]
pub struct Drawing {
    pub body: String,
    pub side: f32,
}

/// Reads an icon file as a drawing, the ids in it starting `prefix`, so
/// that two drawings joined into one file don't share any. `None` for
/// what usvg can't read, a bitmap among them, and for a drawing with
/// nothing in it.
pub fn drawing(file: &[u8], prefix: &str) -> Option<Drawing> {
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
pub fn recolored(body: &str, color: &str, edge: Option<f32>, spare_white: bool) -> String {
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
pub const WHITE: &str = "#ffffff";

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
pub fn alone(display: &[u8]) -> Option<String> {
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
pub fn glyph_alone(glyph: &[u8], color: &str, dimmed: bool) -> Option<String> {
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
pub fn compose(display: &[u8], glyph: &[u8], color: &str) -> Option<String> {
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
