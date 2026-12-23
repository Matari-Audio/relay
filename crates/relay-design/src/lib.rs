#![forbid(unsafe_code)]
//! `relay-design`: RELAY's whole design system. [`tokens`] holds every value (palette, faces,
//! type, space, sizes, the mark's geometry); this file composes kit primitives into the parts
//! only RELAY has. The editor (`plugin/src/ui.rs`) composes these and kit components; it draws
//! nothing itself (tools/check-design-system.py).

pub mod tokens;

pub use tokens::{ASPECT_RATIO, DESIGN_SIZE, Design, MAX_SIZE, MIN_SIZE, SIZE, icon};

use morf::prelude::{A11y, Align, El, Font, Len, spacer};
use morf_kit::plane::{Role, Skin};
use morf_kit::{Face, Tokens, Tone, Type, art, container, ink_text};

/// The RELAY mark at `time` seconds, a line high; `live` ripples it. The Pixel look snaps it to
/// whole pixels.
#[must_use]
pub fn mark(t: &Tokens, time: f32, live: bool, pixel: bool) -> El {
    art(
        t,
        tokens::mark_shapes(time, live),
        (tokens::MARK_VIEW, tokens::MARK_VIEW),
        (t.size.line, t.size.line),
        pixel,
    )
}

/// The RELAY brand lockup (animated mark + wordmark) for the header bar.
#[must_use]
pub fn brand(t: &Tokens, time: f32, live: bool, pixel: bool) -> El {
    container::strip_nowrap(
        t,
        [
            mark(t, time, live, pixel),
            ink_text(t, "RELAY", Type::Title, Face::Brand, t.tone(Tone::Ink)),
        ],
    )
}

/// Flat header bar sitting directly on the canvas with no panel fill or inset side padding.
#[must_use]
pub fn header_bar(t: &Tokens, start: El, end: impl IntoIterator<Item = El>) -> El {
    let trailing = container::strip_nowrap(t, end);
    container::strip_nowrap(t, [start, spacer(), trailing]).min_h(t.size.control)
}

/// Compact column using `container::group` rhythm.
#[must_use]
pub fn compact_col(t: &Tokens, children: impl IntoIterator<Item = El>) -> El {
    container::group(t, children)
}

/// Tight strip of return-source controls (`strip_w` cadence), borderless recessed plane.
#[must_use]
pub fn strip_frame(t: &Tokens, children: impl IntoIterator<Item = El>) -> El {
    let inner = container::strip_nowrap(t, children)
        .pad(t.space.xxs)
        .align(Align::Stretch);
    Skin::new(Role::Inset).apply(t, inner)
}

/// Main two-column stage: flexible left pane beside the fixed meter column, with right clearance
/// for the bottom-right window resize grip.
#[must_use]
pub fn stage(t: &Tokens, left: El, meters: El) -> El {
    container::strip_nowrap(t, [left.basis(0.0).grow(1.0).clip(), meters])
        .pad((t.space.s, t.space.xl, t.space.s, t.space.s))
        .align(Align::Stretch)
}

/// Right-side meter stack frame matching [`meters_w`].
#[must_use]
pub fn meters_frame(t: &Tokens, children: impl IntoIterator<Item = El>) -> El {
    compact_col(t, children)
        .w(meters_w(t))
        .h(Len::Pct(100.0))
        .id("meters")
}

/// Scrollable changelog list with right gutter clearance for wrapped notes.
#[must_use]
pub fn notes_list(t: &Tokens, children: impl IntoIterator<Item = El>) -> El {
    container::group(t, children)
        .pad((0.0, t.space.m, 0.0, 0.0))
        .scroll_y()
        .id("notes")
        .min_w(0.0)
        .min_h(0.0)
        .basis(0.0)
        .grow(1.0)
}

/// Compact floating modal frame for the embedded fallback overlay (single tab-and-close header row,
/// overlay plane with no outer border or redundant title bar).
#[must_use]
pub fn modal_frame(t: &Tokens, id: &str, title: &str, body: El, max_w: f32, max_h: f32) -> El {
    container::popover(t, [body])
        .w(Len::Pct(100.0))
        .h(Len::Pct(100.0))
        .max_w(max_w)
        .max_h(max_h)
        .min_w(0.0)
        .min_h(0.0)
        .a11y(A11y::new(title, "dialog"))
        .id(id)
}

/// Root surface for a native OS floating popup dialog (overlay plane, no scrim or outer box).
#[must_use]
pub fn dialog_frame(t: &Tokens, body: El) -> El {
    let inner = container::group(t, [body])
        .pad(t.space.m)
        .w(Len::Pct(100.0))
        .h(Len::Pct(100.0))
        .min_w(0.0)
        .min_h(0.0)
        .align(Align::Stretch)
        .id("shell.dialog");
    Skin::new(Role::Modal).apply(t, inner)
}

/// The `Ui` default font: the body face at the body size.
#[must_use]
pub fn default_font(t: &Tokens) -> Option<Font> {
    t.fonts.body.clone().map(|f| f.with_size(t.text.body))
}

/// The width of the meter column: IN and OUT pairs with the scale between them.
#[must_use]
pub fn meters_w(t: &Tokens) -> f32 {
    morf_kit_data::stereo_w(t) * 2.0 + scale_w(t)
}

/// The width of the dB scale between the IN and OUT meters.
#[must_use]
pub fn scale_w(t: &Tokens) -> f32 {
    t.size.control
}

/// The width of one return-source strip: its name rail, its meter, the gap and padding.
#[must_use]
pub fn strip_w(t: &Tokens) -> f32 {
    t.size.line + morf_kit_data::stereo_w(t) + t.space.hair * 2.0 + t.space.xxs * 4.0
}

#[cfg(test)]
mod tests {
    use morf_kit::Shape;

    use super::*;

    /// Axiom: the mark is a dot and two chevrons; while live they move with time and fade with
    /// their kick, at rest they hold still and opaque.
    #[test]
    fn mark_keeps_dot_and_two_moving_chevrons() {
        let (still, moving) = (
            tokens::mark_shapes(0.0, true),
            tokens::mark_shapes(0.3, true),
        );
        assert_eq!(still.len(), 3);
        assert!(
            matches!(still[0], Shape::Dot { .. })
                && still[1..].iter().all(|s| matches!(s, Shape::Line { .. }))
        );
        assert_ne!(still, moving, "live chevrons move");
        assert_eq!(
            tokens::mark_shapes(0.0, false),
            tokens::mark_shapes(0.3, false),
            "at rest it holds still"
        );
    }

    /// Axiom: both looks fill every face role, share the palette, and differ in faces and corners.
    #[test]
    fn looks_share_palette_and_differ_in_faces_and_corners() {
        let d = Design::load();
        let (std, px) = (d.get(false), d.get(true));
        for t in [std, px] {
            let f = &t.fonts;
            assert!(
                [&f.body, &f.mono, &f.head, &f.brand, &f.icons]
                    .iter()
                    .all(|f| f.is_some())
            );
        }
        assert_eq!(std.color, px.color);
        assert_eq!(std.size, px.size);
        assert!(std.size.line >= std.size.icon);
        assert_ne!(
            std.fonts.head.as_ref().map(|f| f.family.clone()),
            px.fonts.head.as_ref().map(|f| f.family.clone())
        );
        assert!(px.radius.control < std.radius.control);
    }
}
