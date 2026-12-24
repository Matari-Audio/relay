#![forbid(unsafe_code)]
//! `relay-design`: RELAY's design system on MORF 2's Adobe Spectrum 2 dark foundation.
//! [`tokens`] holds the theme seed and bounds; this file composes kit primitives into the parts
//! only RELAY has. The editor (`plugin/src/ui.rs`) composes these and kit components; it draws
//! nothing itself (`tools/check-design-system.py`).

pub mod tokens;

pub use tokens::{ASPECT_RATIO, DESIGN_SIZE, MAX_SIZE, MIN_SIZE, SIZE, icon};

use morf::prelude::{A11y, Align, El, Len};
use morf_kit::plane::{Role, Skin};
use morf_kit::{Tokens, container};

/// Top workspace bar: Matari wordmark + mode switch on the left,
/// utility actions on the right, separated from the stage by `plugin_shell(...).seams()`.
#[must_use]
pub fn top_bar(
    t: &Tokens,
    start: impl IntoIterator<Item = El>,
    end: impl IntoIterator<Item = El>,
) -> El {
    container::bar(t, start, end).pad((t.space.l, t.space.s))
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

/// Main two-column stage under the top bar: flexible left pane beside the fixed meter column,
/// with right clearance for the bottom-right window resize grip.
#[must_use]
pub fn stage(t: &Tokens, left: El, meters: El) -> El {
    container::strip_nowrap(t, [left.basis(0.0).grow(1.0).clip(), meters])
        .pad((t.space.s, t.space.xl, t.space.s, t.space.l))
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

/// Flush horizontal strip of meter toggle cells matching [`meters_w`].
#[must_use]
pub fn meter_toggles_row(t: &Tokens, children: impl IntoIterator<Item = El>) -> El {
    container::cells(t, children)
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
    use morf_kit::{Tone, contrast_ratio};

    use super::*;

    /// Axiom: Spectrum 2 tokens fill every face role, use crisp 0px corners, and pass WCAG AA.
    #[test]
    fn spectrum2_tokens_fill_faces_and_contrast() {
        let t = tokens::load();
        let f = &t.fonts;
        assert!(
            [&f.body, &f.mono, &f.head, &f.brand, &f.icons]
                .iter()
                .all(|f| f.is_some())
        );
        assert_eq!(t.radius.control, 0.0);
        assert_eq!(t.radius.panel, 0.0);
        assert_eq!(t.radius.pill, 0.0);
        assert!(contrast_ratio(t.tone(Tone::Ink), t.tone(Tone::Canvas)) >= 4.5);
        assert!(contrast_ratio(t.tone(Tone::Accent), t.tone(Tone::Canvas)) >= 3.0);
    }
}
