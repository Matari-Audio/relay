---
name: RELAY
theme: Adobe Spectrum 2 dark (ThemeSpec gray-50 rgb(27,27,27), blue-900 rgb(86,129,255))
radius: 0px (crisp Spectrum 2 corners)
fonts:
  ui: Matari Sans Form (morf-kit-data::studio_fonts)
  numbers: Geist Mono (morf-kit-data::studio_fonts)
  icons: Adobe Spectrum 2 Icons (morf-kit-data::s2_icons)
---

# Design System: RELAY (Spectrum 2 Dark)

RELAY's plugin editor uses the unified Matari Audio Spectrum 2 dark design
language on MORF 2:
one `ThemeSpec -> tokens_from_style(&Style::STUDIO)` pipeline (`gray-50` ground,
`blue-900` accent, `0px` corners), studio typography (`Matari Sans Form` +
`Geist Mono`), neutral segmented selection, and solid tonal (`Variant::Soft`)
icon buttons rendered with `s2_glyph`.

## Type and surfaces

- **Typography.** Matari Sans Form carries labels, controls, and headings in
  sentence case. The player loads the site’s variable font and the native editor
  uses bundled studio faces. Google Sans Flex supplies missing glyphs and
  supports open builds. Geist Mono carries meters, bitrates and latency.
- **Surfaces & corners.** Four-layer neutral tonal ladder (`Well -> Canvas ->
  Surface -> Raised -> Overlay`) with `0px` crisp corners and a flush hairline
  seam separating the top bar from the workspace stage.
- **Attention hierarchy.** Segmented controls (`Off | Live`, modal tabs) use
  calm neutral selection (`.neutral()`). Action and toggle buttons use solid
  tonal surfaces (`Variant::Soft` + `Tone::Ink`) at rest and `Variant::Solid`
  (`Tone::Accent` / `Tone::Danger`) when active — never hollow `Variant::Ghost`
  buttons with floating outlined icons.

## Editor

- **Top bar (`plugin_shell(...).top(bar).seams()`):** `MA | RELAY` wordmark
  (`matari::title`, opens About), `Off | Connect / Live` neutral switch, and the
  always-present microphone / room sources toggle on the left; Settings gear on
  the right.
- **Stage (`440×220` design canvas, opened at `616×308` = `1.4×`, drag-to-scale
  with locked `2:1` aspect ratio up to `1760×880` = `4×`):** room, password,
  listen link, and live status on the left; IN and OUT L/R meters with square
  gain handles and solid tonal mute/thru buttons on the right.
- **Shell modals:** About, Settings, and Diagnostics open in a native OS
  floating popup window when supported, falling back automatically to the
  centered in-window overlay.
- **Audio sources panel:** Always reachable from the top-bar microphone button.
  When hosting, it shows horizontal scrollable return-source strips with full
  user names, live L/R meters, gain faders (-24…+12 dB), and tonal mute buttons;
  when joined as a guest, it shows the room roster and participants.

## Browser listen page

- The browser listen page (`apps/relay-web`) remains self-contained and sizes
  to its content width.
