#![forbid(unsafe_code)]
//! `relay-design`: RELAY's whole design system. [`tokens`] holds every value (palette, faces,
//! type, space, sizes, the mark's geometry); this file composes kit primitives into the parts
//! only RELAY has. The editor (`plugin/src/ui.rs`) composes these and kit components; it draws
//! nothing itself (tools/check-design-system.py).

pub mod tokens;

pub use tokens::{ASPECT_RATIO, DESIGN_SIZE, Design, MAX_SIZE, MIN_SIZE, SIZE, icon};

use morf::prelude::{El, Font};
use morf_kit::{Tokens, art};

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
