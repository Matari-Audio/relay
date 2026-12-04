//! RELAY's tokens: Matari's Signal palette, the bundled faces for the Standard and Pixel styles,
//! the type scale, spacing, corners and control sizes, the window sizes and the brand mark's
//! geometry. The only file in RELAY that holds raw values.

use morf::prelude::{Color, Font};
use morf_kit::{
    Faces, Motion, Palette, Radii, Shape, Sizes, Space, Strokes, Tokens, Tone, TypeScale,
};

const SEMIBOLD: &[u8] = include_bytes!("../../../plugin/assets/barlow-600.ttf");
const BOLD: &[u8] = include_bytes!("../../../plugin/assets/barlow-700.ttf");
const MONO: &[u8] = include_bytes!("../../../plugin/assets/martian-mono.ttf");
const PIXEL: &[u8] = include_bytes!("../../../plugin/assets/silkscreen.ttf");
const DEPARTURE: &[u8] = include_bytes!("../../../plugin/assets/departure-mono.ttf");
/// Phosphor Bold, cut to the glyphs below.
const ICONS: &[u8] = include_bytes!("../../../plugin/assets/phosphor-bold-relay.ttf");

/// Phosphor glyphs in the cut icon font.
pub mod icon {
    pub const COPY: char = '\u{E1CA}';
    pub const DICE: char = '\u{E1EE}';
    pub const EYE: char = '\u{E220}';
    pub const EYE_OFF: char = '\u{E224}';
    pub const CHECK: char = '\u{E182}';
    pub const HASH: char = '\u{E2A2}';
    pub const LINK: char = '\u{E2E6}';
    pub const LOCK: char = '\u{E308}';
    pub const WIFI: char = '\u{E4EA}';
    pub const MIC: char = '\u{E326}';
    pub const MIC_OFF: char = '\u{E328}';
    pub const SPEAKER: char = '\u{E44A}';
    pub const SPEAKER_OFF: char = '\u{E45A}';
}

/// Opening size and the smallest the host may shrink it to.
pub const SIZE: (u32, u32) = (616, 218);
pub const MIN_SIZE: (u32, u32) = (380, 150);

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

/// RELAY's two looks, built once: Standard (Barlow and Martian Mono, rounded) and Pixel
/// (Silkscreen and Departure Mono, square), the default.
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
        let (semibold, bold, mono) = (
            load("Barlow SemiBold", SEMIBOLD),
            load("Barlow Bold", BOLD),
            load("Martian Mono", MONO),
        );
        let (silkscreen, departure, icons) = (
            load("Silkscreen", PIXEL),
            load("Departure Mono", DEPARTURE),
            load("Phosphor", ICONS),
        );
        let look = |fonts: Faces, pixel: bool| {
            let text = if pixel {
                TypeScale {
                    micro: 7.0,
                    caption: 9.0,
                    label: 9.0,
                    body: 12.0,
                    title: 12.0,
                }
            } else {
                TypeScale {
                    micro: 7.5,
                    caption: 9.0,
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
            let stroke = Strokes {
                hairline: 1.0,
                regular: 1.5,
                bold: 2.3,
            };
            Tokens {
                color: palette(),
                text,
                space: Space::on(8.0),
                radius,
                stroke,
                motion: Motion {
                    hover_s: 0.12,
                    ease: morf::motion::Ease::OutCubic,
                },
                size: Sizes {
                    line: 14.0,
                    control: 24.0,
                    knob: 48.0,
                    rail: 13.5,
                    thumb: 3.0,
                    dot: 6.0,
                    icon: 12.0,
                },
                fonts,
                chrome: morf_kit::Chrome::for_family(morf_kit::Family::Smooth, radius, stroke),
            }
        };
        let standard = Faces {
            body: semibold.clone(),
            mono,
            head: semibold,
            brand: bold,
            icons: icons.clone(),
            music: None,
        };
        let pixel = Faces {
            body: departure.clone(),
            mono: departure,
            head: silkscreen.clone(),
            brand: silkscreen,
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
