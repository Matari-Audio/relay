# Changelog

## Unreleased

## 0.9.3 (2026-12-28)

- fix: macOS Logic Pro: fixed unresponsive dialog buttons (License, Settings, About, Diagnostics) under out-of-process Audio Unit hosting and persisted resized window dimensions once resizing settles so newly added instances inherit the current size.

## 0.9.2 (2026-12-28)

- improvement: Built-in Diagnostics panel now automatically shows live host, audio performance, graphics/display status, recent events, one-click Copy Diagnostics, and Open Logs.
- fix: Improved macOS 15 display and rendering recovery, preventing blank or frozen plugin windows and improving AUv2/AUv3 resizing and display pacing.
- fix: Improved Windows multi-monitor DPI, popup, and window backdrop stability, and Linux display scaling and GPU resize reliability.
- improvement: Tightened the About modal layout with properly sized link underlines and restored the plain cog Settings icon.
- fix: Improved opt-in crash, freeze, and startup visibility diagnostics.

## 0.9.1 (2026-12-27)

- improvement: Output and input meters now match the active theme accent colors while preserving amber and red hot/clip warnings.
- improvement: Updated the Settings button to a cog icon, added breathing room beside the Settings scrollbar, and tightened the About window with accent-highlighted clickable links.
- improvement: Improve stability, audio quality, and upload efficiency with per-listener Opus encoders, loss-adaptive packet redundancy, proactive jitter and large-buffer playout sizing, and higher 256/320/510 kbps default bitrates.
- fix: Always show the top-bar microphone button, display room members and names reliably for both hosts and guests, make the plugin taller for readable names and faders, and allow scrolling through all connected sources.
- fix: Prevent unnecessary disconnects during background tabs and brief network blips, and add local connection diagnostics.
- fix: Voices from the browser player no longer turn garbled for a moment in your DAW.
- improvement: Log host identity, plugin version, and plugin-to-host link quality diagnostics; guard browser stats against audio stream resets and report browser volume/mute state.
- improvement: Refined the docked status footer, top bar layout, and right-click parameter menu.
- fix: Smoother live window resizing without jitter or layout lag across macOS, Windows, and Linux hosts (VST3, CLAP, and AU), improved multi-monitor DPI scaling on Windows and embedded display scaling on Linux, fixed invisible standalone windows on Wayland, and more reliable graphics fallback and crash reporting.
- improvement: More reliable keyboard shortcuts, special-key handling, international AltGr typing, audio-unit value entry, and macOS dictation/IME text input inside DAW hosts, plus smoother trackpad scrolling, accurate macOS sRGB color, and paused rendering when the plugin window is hidden.

## 0.8.1 (2026-12-26)

- improvement: Rebuilt the web player interface to match the RELAY plugin, with the MA | RELAY header, segmented Off/Live switch, stereo OUT meter with dB scale, and matching per-person mixer strips.

## 0.8.0 (2026-12-26)

- feat: Cut plugin-to-plugin audio frames to 5 ms and added RFC 2198 redundant packets so single lost Wi-Fi packets recover without dropouts. Redundancy drops out on congested links below 32 kbps and turns back on at 48 kbps.
- feat: Added a Studio audio (headphones) toggle in the web player for 256 kbps stereo raw mic capture with a 15 ms jitter buffer. Voice mode plays directly through `<audio>` so browser echo cancellation keeps working.
- feat: Pick your own background and accent colors in Settings, with a Reset button. The plugin remembers them across sessions.
- improvement: Right-click (or Shift+F10) any control to copy, paste, or reset its value. Input and Output faders snap to -12, -6, 0, and +6 dB detents, and a bottom status strip describes whatever control you hover.
- improvement: About, Settings, and Diagnostics now match our other plugins, with reduce-motion and hide-tooltips options in Settings.
- improvement: Window resizing steps cleanly so text and controls stay sharp instead of shifting by a pixel while dragging.
- fix: Removed host return double-buffering and fixed bitrate budgeting so 192, 256, and 510 kbps ceilings reach full bandwidth in both directions. Silence pauses no longer inflate latency, and underruns use a 3 ms cosine fade instead of clicking.
- fix: Enabled automatic router port mapping (UPnP/PCP/NAT-PMP) on joining plugins as well as hosts, added a second STUN server for browser rooms, and kept background reconnection running after network drops.
- fix: Faster window open on Windows, and multi-GPU machines pick the graphics card connected to the display.
- optimization: Cut 44.1 kHz resampling delay by about 3.5x, switched the network thread from sleep polling to event-driven wakeups, and stopped web player meter rendering while idle.

## 0.7.0 (2026-12-24)

<!-- Categories: feat: | fix: | improvement: | optimization: (keep internal framework/DSP details in CHANGELOG.internal.md) -->
- feat: **Unified dark studio interface (plugin + web player)** — Refreshed both the RELAY plugin and the browser listen page (`relay.matari-audio.com`) with our unified dark studio palette, crisp 0px geometry, full-width header bar, calm neutral mode switch, and solid tonal controls.
- improvement: **Clearer controls & audio-source access** — Moved the audio-sources microphone button right beside the Off/Live switch, replaced hollow icon buttons with solid tonal controls across the header, meters, and dialogs, and simplified the meter dB scale (`0 / -12 / -24 / -48`).

## 0.6.4

<!-- Categories: feat: | fix: | improvement: | optimization: -->
- feat: **Native floating Settings, About & Diagnostics windows** — Settings, About, and Diagnostics now open in clean floating OS windows with automatic in-window fallback on hosts or environments where secondary windows are unavailable.
- improvement: **Studio typography & streamlined header** — Adopted Google Sans Flex, Geist Mono, and Geist Pixel across labels, meters, and readouts; flattened the compact header; added a crisp refresh icon; and softened dimmed field placeholders for faster scanning.
- improvement: **Unified shell, diagnostics opt-out & About fixes** — Added an opt-in diagnostics control in Settings, fixed About changelog wrapping and scroll clamping, and resolved focus-ring artifacts across controls.

## 0.6.3 (2026-12-16)

<!-- Categories: feat: | fix: | improvement: | optimization: -->
- fix: **Smooth proportional shrink-back & HiDPI window scaling** — Fixed shrinking the plugin window back down to its 440×156 minimum size after zooming up, fixed Windows CLAP and HiDPI DAW hosts leaving an unscaled border during window drags, preserved initial dimensions on Retina/HiDPI displays, and prevented XWayland double-scaling on Linux.
- improvement: **Accurate crash & startup-freeze diagnostics** — Eliminated false startup-freeze reports after normal rendering, embedded exact build commit IDs, and deduplicated GPU fallback telemetry to one report per session.

## 0.6.2 (2026-12-15)

<!-- Categories: feat: | fix: | improvement: | optimization: -->
- fix: **Windows 10 & 11 GPU rendering, DPI scaling, and keyboard focus** — Fixed embedded window presentation on Windows 10/11 DAW hosts, restored reliable VST3/Win32 keyboard focus, and fixed Windows 10 opaque backdrop and dark titlebar handling.
- optimization: **Display-synced frame pacing across Windows, macOS, and Linux** — Switched editor refresh to monitor-synced VBlank pacing on Windows, ProMotion-aware DisplayLink pacing on macOS, and Wayland frame callbacks on Linux for smoother meters and lower CPU usage.
- improvement: **Sharper UI typography** — Added cross-platform pixel-grid font hinting for crisper small labels and fader readouts on standard and HiDPI displays.
- improvement: **Expanded graphics & stability diagnostics** — Crash, freeze, and software-fallback diagnostics now capture GPU adapter, graphics API, driver, and display details across all platforms.

## 0.6.1 (2026-12-14)

<!-- RELAY external changelog categories: feat: | fix: | improvement: | optimization: -->
- fix: **Native Direct3D 11 Windows GPU rendering & DAW stability** — Switched Windows GPU rendering to Direct3D 11 with host-thread editor timers and improved DPI/resize handling, fixing editor freezes and crashes in Bitwig Studio and other Windows DAWs.
- improvement: **Improved crash & freeze diagnostics** — Added lightweight host-safe lifecycle and crash diagnostics to catch UI freezes and unexpected errors across DAW hosts.

## 0.6.0 (2026-12-10)

<!-- RELAY external changelog categories: feat: | fix: | improvement: | optimization: -->
- feat: **New GPU-accelerated UI** — Rebuilt the plugin interface on our updated UI framework with crisp HiDPI text and meters, zero-CPU idle rendering, and locked-aspect drag-to-scale from 440×156 up to 1760×624 (4×) with persisted window size across reopens.
- feat: **Classic Signal Pixel look (plugin + web player)** — Unified RELAY's Signal Pixel look across both the native plugin and the browser listen page (`relay.matari-audio.com`), with square fader handles, dimmed headroom meters, color-coded Mute and Thru controls, and dim-on-mute feedback.
- feat: **Standard UI & privacy masking** — Added password and LAN-address masking toggles in Standard mode alongside one-click room link copy with confirmation.
- improvement: **IN/OUT unity marks & browser jitter buffer** — Added 0 dB unity marks on IN and OUT faders, smoothed browser playback to a 30 ms jitter buffer, and unified double-click, keyboard focus, and modifier-key handling.
- improvement: **Faster plugin startup** — The editor now initializes lazily on first open instead of during plugin load.
- fix: **NAT traversal, WebRTC reliability & room limits** — Improved peer discovery with dual STUN probing and keepalive refresh, added half-open connection timeout recovery on both plugin and browser player, UPnP port-mapping fallback, aligned 16-peer room limits, and accurate relay-route detection.
- optimization: **Lower server & CPU overhead** — Reduced signaling server overhead and skipped unused Opus encoding when only browser listeners are connected.

## 0.5.3 (2026-12-01)

<!-- RELAY changelog categories: feat: | fix: | improvement: | optimization: -->
- optimization: The editor builds its UI and parses its fonts when first opened, not when the host creates the plugin. Meters read block peaks through the shared moose audio tap.

## 0.5.2

- The browser listener reports unavailable WebRTC, connection failures and audio playback problems with steps to retry.
- The plugin editor keeps its controls and status aligned when switching between Off and Connect and displays room text without clipping.

## 0.5.1

- New instances use a 192 kbps internet ceiling. Joining plugins now apply the selected ceiling to their return audio too.
- Share and Join expose the quality ceiling in the editor; changes apply during playback without reconnecting. Join's ceiling controls its outgoing return audio.
- Sharing with no listeners skips audio encoding. Both plugin directions stop sending audio packets during sustained silence.
- TURN stays disabled unless the operator explicitly enables it. Normal connections use direct P2P audio and free STUN discovery.
- Browser answers start immediately with compatible hosts. Late STUN and router addresses now reach connections already being established, in both directions.
- STUN probes IPv4 and IPv6 interfaces; router mapping starts alongside discovery. Brief network interruptions get a recovery window, and failed plugin joins retry automatically.
- Native signaling races alternate IPv4/IPv6 addresses after 250 ms instead of waiting five seconds for each unreachable route.
- Mono browser microphones decode correctly. Short losses in single-frame Opus streams use concealment without adding a wait; long silence does not create an audio backlog.
- A missing packet no longer holds later audio behind the WebRTC library's 15-packet/one-second recovery defaults; reordering is limited to four packets or 40 ms.
- Browser diagnostics report local setup times, RTT, jitter and packet loss. Public GitHub Actions builds updated installers automatically after plugin changes land on main.

## 0.5.0

- Two RELAY plugins in one room now send and receive audio over LAN or WebRTC. Browser listeners hear both plugins together.
- Browser listeners can name themselves. The sharing plugin shows each browser microphone and plugin return in a compact strip with its own gain, mute and level meter.
- Separate input and output MUTE controls dim their meters when active. THRU controls whether local DAW input passes to the plugin output.
- The plugin opens at a more readable size and waits for a pause or Enter before reconnecting after room or password edits.

## 0.4.2

- The browser listen page shows the optional room password before joining and sends it with the first join request.
- The RELAY product page now matches the plugin's Signal look, with clearer downloads, comparison and help sections.

## 0.4.1

- Browser listeners have separate talkback gain sliders in the plugin's mic view, with live indicators and a 0 dB reset.
- The plugin and browser use Matari's Signal look: lime, Silkscreen headings, Departure Mono readouts and the animated dot and chevrons. The plugin's changelog and settings panel offers a saved Standard appearance too.
- The listen page keeps a compact content-sized card when mic mode and the room roster are visible in Firefox.

## 0.4.0

- Built on MOOSE 7 (Matari's truce fork) instead of truce 6.3. Sessions and presets from 0.2.0 load unchanged.
- An Audio Unit (AU v2) for macOS, in the same installer as the CLAP and VST3.
- The meters and link status keep moving while the editor is left alone.
- The editor scales with the window when you resize it.
- The about panel's notes no longer overlap, and scroll when they don't fit.
- Typing in the room and password fields works on Windows.
- Includes MOOSE's archive and audio input routing fixes.

## 0.2.0

- Rewritten from scratch: one small core, one plugin, one worker.
- Internet rooms over WebRTC with Opus up to 510 kbps, adapting to the slowest listener under a ceiling you pick; lossless on a LAN.
- Anyone can listen in a browser at relay.matari-audio.com/<room>, with their own volume.
- Browser listeners can talk back with their mic; the plugin plays it and shows who is talking.
- Nothing is sent over the internet during silence.
- The buffer sizes itself to the network and resyncs in silence.
- IN and OUT meters, each with its own fader.
- The editor keeps its scale when reopened.
- Windows, macOS (signed and notarized, Universal) and Linux.
