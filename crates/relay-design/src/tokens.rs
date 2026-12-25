//! RELAY's tokens: the kit's default look, Adobe Spectrum 2 dark.
//! The only file in RELAY that holds raw values.

use morf::theme::ColorTokens;
use morf_kit::{ThemeSpec, Tokens};
use morf_kit_data::s2_icons::{S2Icon, s2_icon_font};

/// Adobe Spectrum 2 icon glyphs from `morf-kit-data::s2_icons`.
pub mod icon {
    use morf_kit_data::s2_icons::S2Icon;

    pub const COPY: S2Icon = S2Icon::Copy;
    pub const REFRESH: S2Icon = S2Icon::Refresh;
    pub const SETTINGS: S2Icon = S2Icon::Settings;
    pub const EYE: S2Icon = S2Icon::Eye;
    pub const EYE_OFF: S2Icon = S2Icon::EyeOff;
    pub const CHECK: S2Icon = S2Icon::Check;
    pub const HASH: S2Icon = S2Icon::Grid;
    pub const LINK: S2Icon = S2Icon::Link;
    pub const LOCK: S2Icon = S2Icon::Lock;
    pub const WIFI: S2Icon = S2Icon::AudioWave;
    pub const MIC: S2Icon = S2Icon::Microphone;
    pub const MIC_OFF: S2Icon = S2Icon::MicrophoneOff;
    pub const SPEAKER: S2Icon = S2Icon::VolumeHigh;
    pub const SPEAKER_OFF: S2Icon = S2Icon::VolumeOff;
    pub const THRU: S2Icon = S2Icon::ChevronRight;
}

/// Classic 1.0x design canvas, reduced aspect ratio, opening size (1.4x), and drag-to-scale bounds.
pub const DESIGN_SIZE: (u32, u32) = (440, 156);
pub const ASPECT_RATIO: (u32, u32) = (110, 39);
pub const SIZE: (u32, u32) = (616, 218);
pub const MIN_SIZE: (u32, u32) = (440, 156);
pub const MAX_SIZE: (u32, u32) = (1760, 624);

/// The colours that RELAY ships with.
#[must_use]
pub fn spec() -> ThemeSpec {
    morf_kit_data::studio_fonts::spectrum2_dark_spec()
}

/// The kit's default look, with tabular figures and the Spectrum 2 icons.
#[must_use]
pub fn load() -> Tokens {
    let mut t = morf_kit_data::studio_fonts::spectrum2_dark();
    t.fonts.mono = Some(morf_kit_data::studio_fonts::mono_regular());
    t.fonts.icons = Some(s2_icon_font());
    t
}

/// The resolved Spectrum 2 [`ColorTokens`] for [`load`].
#[must_use]
pub fn color_tokens() -> ColorTokens {
    load().color_tokens()
}

/// Returns the [`S2Icon`] codepoint for text-field leading/trailing slots that accept `char`.
#[must_use]
pub const fn glyph(icon: S2Icon) -> char {
    icon.codepoint()
}
