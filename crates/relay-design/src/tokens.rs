//! RELAY's tokens: Matari's Signal palette, the bundled faces for the Standard and Pixel styles,
//! the type scale, spacing, corners and control sizes, the window sizes and the brand mark's
//! geometry. The only file in RELAY that holds raw values.

use morf::prelude::{Color, Font};
use morf::theme::{ColorTokens, ThemeSpec, derive};
use morf_kit::{Faces, Palette, Radii, Shape, Sizes, Strokes, Tokens, Tone, TypeScale};
use morf_kit_data::s2_icons::s2_icon_font;

const GSF_BODY: &[u8] = include_bytes!("../../../plugin/assets/google-sans-flex-body.ttf");
const GSF_HEAD: &[u8] = include_bytes!("../../../plugin/assets/google-sans-flex-head.ttf");
const GEIST_MONO: &[u8] = include_bytes!("../../../plugin/assets/geist-mono-regular.ttf");
const GEIST_MONO_SEMI: &[u8] = include_bytes!("../../../plugin/assets/geist-mono-semibold.ttf");
const GEIST_PIXEL: &[u8] = include_bytes!("../../../plugin/assets/geist-pixel-square.ttf");

/// Adobe Spectrum 2 icon glyphs from `morf-kit-data::s2_icons`.
pub mod icon {
    use morf_kit_data::s2_icons::S2Icon;

    pub const COPY: char = S2Icon::Copy.codepoint();
    pub const REFRESH: char = S2Icon::Refresh.codepoint();
    pub const SETTINGS: char = S2Icon::Settings.codepoint();
    pub const EYE: char = S2Icon::Eye.codepoint();
    pub const EYE_OFF: char = S2Icon::EyeOff.codepoint();
    pub const CHECK: char = S2Icon::Check.codepoint();
    pub const HASH: char = S2Icon::Grid.codepoint();
    pub const LINK: char = S2Icon::Link.codepoint();
    pub const LOCK: char = S2Icon::Lock.codepoint();
    pub const WIFI: char = S2Icon::AudioWave.codepoint();
    pub const MIC: char = S2Icon::Microphone.codepoint();
    pub const MIC_OFF: char = S2Icon::MicrophoneOff.codepoint();
    pub const SPEAKER: char = S2Icon::VolumeHigh.codepoint();
    pub const SPEAKER_OFF: char = S2Icon::VolumeOff.codepoint();
    pub const THRU: char = S2Icon::ChevronRight.codepoint();
}

/// Classic 1.0x design canvas, reduced aspect ratio, opening size (1.4x), and drag-to-scale bounds.
pub const DESIGN_SIZE: (u32, u32) = (440, 156);
pub const ASPECT_RATIO: (u32, u32) = (110, 39);
pub const SIZE: (u32, u32) = (616, 218);
pub const MIN_SIZE: (u32, u32) = (440, 156);
pub const MAX_SIZE: (u32, u32) = (1760, 624);

// Matari's Signal palette, Oklch. The listen page uses the matching sRGB.
const BG: Color = Color::oklch(0.1735, 0.002, 286.2); // #101011
const FIELD: Color = Color::oklch(0.2273, 0.0038, 286.1); // #1c1c1e
const HOT: Color = Color::oklch(0.278, 0.0055, 286.0); // #28282b
const WELL: Color = Color::oklch(0.1452, 0.0021, 286.1); // #0a0a0b
const TEXT: Color = Color::oklch(0.961, 0.0, 0.0); // #f2f2f2
const DIM: Color = Color::oklch(0.7202, 0.0072, 286.2); // #a4a4a9
const LIME: Color = Color::oklch(0.9273, 0.2266, 124.65); // #c6ff1f
const YELLOW: Color = Color::oklch(0.877, 0.176, 92.7); // #ffd21a
const RED: Color = Color::oklch(0.647, 0.239, 22.0); // #ff2d46

/// The Signal palette by role.
#[must_use]
pub const fn palette() -> Palette {
    Palette {
        canvas: BG,
        surface: FIELD,
        raised: HOT,
        field: FIELD,
        well: WELL,
        ink: TEXT,
        dim: DIM,
        accent: LIME,
        on_accent: BG,
        success: LIME,
        warning: YELLOW,
        danger: RED,
        hairline: Color::oklcha(0.7202, 0.0072, 286.2, 0.38),
    }
}

/// RELAY's two looks, built once: Standard (Google Sans Flex and Geist Mono, rounded) and Pixel
/// (Geist Pixel Square and Geist Mono, square), the default.
#[derive(Debug, Clone)]
pub struct Design {
    standard: Tokens,
    pixel: Tokens,
}

impl Design {
    /// Parses the bundled faces and builds both looks.
    #[must_use]
    pub fn load() -> Self {
        let load =
            |name: &str, bytes| Some(Font::from_bytes(name, bytes).expect("bundled font parses"));
        let (gsf_body, gsf_head, mono_semi) = (
            load("Google Sans Flex", GSF_BODY),
            load("Google Sans Flex Head", GSF_HEAD),
            load("Geist Mono SemiBold", GEIST_MONO_SEMI),
        );
        let (geist_pixel, geist_mono, icons) = (
            load("Geist Pixel Square", GEIST_PIXEL),
            load("Geist Mono", GEIST_MONO),
            Some(s2_icon_font()),
        );
        let base = Tokens::studio();
        let size = Sizes {
            line: 14.0,
            control: 24.0,
            rail: 14.0,
            thumb: 3.0,
            icon: 14.0,
            ..Sizes::derive(&base.text, &base.space)
        };
        let stroke = Strokes {
            bold: 2.3,
            ..base.stroke
        };
        let look = |fonts: Faces, pixel: bool| {
            let text = if pixel {
                TypeScale {
                    micro: 7.5,
                    caption: 9.0,
                    label: 9.5,
                    body: 12.0,
                    title: 13.0,
                }
            } else {
                TypeScale {
                    micro: 7.5,
                    caption: 9.5,
                    label: 10.5,
                    body: 12.0,
                    title: 14.0,
                }
            };
            let corner = if pixel { 1.0 } else { 4.0 };
            let radius = Radii {
                control: corner,
                panel: corner,
                pill: corner,
            };
            Tokens {
                color: palette(),
                text,
                space: base.space,
                radius,
                stroke,
                motion: base.motion,
                size,
                fonts,
                chrome: morf_kit::Chrome::for_family(morf_kit::Family::Studio, radius, stroke),
            }
        };
        let standard = Faces {
            body: gsf_body,
            mono: mono_semi,
            head: gsf_head.clone(),
            brand: gsf_head,
            icons: icons.clone(),
            music: None,
        };
        let pixel = Faces {
            body: geist_pixel.clone(),
            mono: geist_mono,
            head: geist_pixel.clone(),
            brand: geist_pixel,
            icons,
            music: None,
        };
        Self {
            standard: look(standard, false),
            pixel: look(pixel, true),
        }
    }

    /// The Pixel look when `pixel`, else Standard.
    #[must_use]
    pub const fn get(&self, pixel: bool) -> &Tokens {
        if pixel { &self.pixel } else { &self.standard }
    }

    /// Derives the 5-plane [`ColorTokens`] from the Signal palette via [`ThemeSpec`].
    #[must_use]
    pub fn color_tokens(&self) -> ColorTokens {
        let p = palette();
        derive(&ThemeSpec::from_ground(p.canvas, p.surface, p.accent))
    }
}

/// The mark's view square, in its own units.
pub const MARK_VIEW: f32 = 18.0;

/// The RELAY mark at `time` seconds: a dot sending two chevrons. While `live` the chevrons
/// ripple out of the dot on a damped spring, one after the other.
#[must_use]
pub fn mark_shapes(time: f32, live: bool) -> Vec<Shape> {
    let ink = if live { Tone::Accent } else { Tone::Ink }.into();
    let kick = |delay: f32| {
        let s = (time % 1.8 - delay).max(0.0);
        if live {
            (-5.0 * s).exp() * (11.0 * s).sin()
        } else {
            0.0
        }
    };
    let mut shapes = vec![Shape::Dot {
        at: (4.3, 9.0),
        r: 1.7 * (1.0 + 0.3 * kick(0.0)),
        ink,
        alpha: 1.0,
    }];
    for (i, x) in [7.6_f32, 11.9].into_iter().enumerate() {
        let k = kick(0.08 + 0.1 * i as f32);
        let x = x + 1.6 * k;
        shapes.push(Shape::Line {
            pts: vec![(x, 4.6), (x + 2.5, 9.0), (x, 13.4)],
            width: 2.3,
            closed: false,
            ink,
            alpha: 1.0 - 0.35 * k.abs(),
        });
    }
    shapes
}
