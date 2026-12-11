# Changelog

## 0.6.0 (2026-12-10)

<!-- RELAY changelog categories: feat: | fix: | improvement: | optimization: -->
- feat: **MORF 2 native GPU editor** — Rebuilt the entire plugin interface on Matari's MORF 2 native GPU renderer with crisp HiDPI text and meters, zero-CPU 0 Hz idle event loop (wakes only for audio or input), and smooth locked-aspect 110:39 drag-to-scale from 440×156 up to 1760×624 (4×) with persisted window size across reopens.
- feat: **Classic Signal Pixel look (plugin + web player)** — Unified RELAY's signature Signal Pixel aesthetic across both the native plugin and the browser listen page (`relay.matari-audio.com`), with sharp Material Symbols Outlined icons, square fader handles, dimmed/desaturated meter headroom above the handle, color-coded Mute and Thru controls, and dim-on-mute visual feedback.
- feat: **Standard UI & privacy masking** — Added visible password and LAN-address masking toggles in Standard mode alongside one-click room link copy with automatic confirmation reset.
- improvement: **IN/OUT fader unity marks & browser jitter buffer** — Added clear 0 dB unity marks on both IN and OUT faders, smoothed the browser playback floor to a 30 ms jitter buffer, and unified double-click, keyboard focus, and modifier-key handling across every control.
- improvement: **Lazy editor startup & shared audio tap** — The editor now builds its UI and parses fonts lazily on first open rather than during plugin instantiation, and meters read block peaks through the shared MOOSE wait-free audio tap.
- fix: **NAT traversal, WebRTC reliability & room limits** — Added dual STUN probing (UDP/3478 and UDP/19302) with 25 s NAT pinhole keepalive refresh, half-open WebSocket timeout detection on both native plugin and browser player, UPnP port-mapping fallback when gateway lookup fails, aligned 16-peer room cap, and accurate Relayed route detection.
- optimization: **Zero-SQLite signaling & browser-only Opus skip** — Eliminated Durable Object SQLite storage writes and non-hibernated refusal sockets on the signaling worker, and skipped unused plugin-side Opus encoding when no native peers are connected during browser-only sessions.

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
