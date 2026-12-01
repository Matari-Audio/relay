---
status: in-progress
project: plugins/relay
owner: claude-opus-5-5
created: 2026-12-01
updated: 2026-12-01
proof_scope: internal
evidence_freshness_days: 180
---

# RELAY listen room: Material 3 Expressive page and per-person mix

## Why

The listen page answers four questions, in this order: am I live, how do
others join, is sound moving and how loud, who is here. Today all four sit in
equal-weight 1 px pixel boxes, the page is dark-only, and a listener hears one
fixed host mix with a single volume. The redesign gives the questions a
hierarchy using M3 Expressive components, follows the system light/dark
setting, and lets each listener mix the people in the room for themselves.

## Acceptance criteria

Page (apps/relay-web/public):

1. Google Sans Flex and a Material Symbols Rounded subset, self-hosted.
   Colour roles, corner shapes and motion come from the Matari site's
   `/m3/tokens.css` with `data-seed="relay"`, and follow the system
   light/dark setting. No hardcoded dark surface remains.
2. One boxed panel like the plugin: controls on the left (RELAY wordmark with
   a shape-morph status indicator, room and password tonal fields, a status
   line, who is listening, and a connected button group: Join/Stop, Talk,
   Settings, More); the mixer on the right. The panel is sized by its content
   (fit-content, wraps on narrow screens, no fixed widths or breakpoints) and
   the strips scroll inside it when they do not fit.
3. Mixer: one strip per audio source plus an Output (master) strip with a dB
   scale. A strip is a combined stereo meter-fader with a dB readout and a
   Mute/Solo pair.
4. Meter-fader: two meter lanes (L/R) on the fader track, coloured from the
   strip hue through amber to red near 0 dB. Level above the handle is drawn
   at reduced opacity in the same colours. Double-click resets to 0 dB;
   arrows step 0.5 dB, PageUp/PageDown 6 dB.
5. Mute, Solo and per-source gain are local to the listener and remembered
   per room in localStorage. Solo affects only what this listener hears.
6. In a room: copy the room link; the More menu offers copy password (when
   there is one) and share (when the browser can).
7. Join form (room, password, name) when not in a room, same flow as before.
8. `?demo` renders a simulated full room so the design can be reviewed
   without a plugin. Demo never opens a socket.
9. Reduced motion: no shape spin or morph loops; meters still move.
10. Existing behaviour kept: ICE/TURN flow, stereo answer, talkback, mic
    picker, diagnostics, reconnect, error copy.
11. When embedded in an iframe, the player reports its height to the parent
    page with `postMessage({relayHeight})`.

Per-person audio (protocol addition, backward compatible):

12. A browser sends `"mix":"sources"` in `hello`; the worker forwards it to
    the host. The worker validates a host `sources` message (at most 8 slots,
    slot 1–8, peer id ≥ 0, recipient admitted) and forwards it to that peer as
    `{"t":"sources","slots":[…]}`.
13. A browser that gets no `sources` message plays m-line 0 as one "Room"
    strip, so old hosts behave as before.

Host side, next PR (not part of this one): the host offers up to 8 sendonly
slot m-lines to a sources-browser, sends the slot map whenever it changes,
fans each source's Opus packets out once, and skips the mix on m-line 0 for
that browser.

## Non-goals

- Server-side mixing or any audio through Cloudflare.
- Changing what plugins hear from each other.
- More than 8 simultaneous sources per browser (the room cap stays 32 peers;
  extra sources fall back to being heard only by the host).
- The plugin editor redesign: separate spec after the web page is approved.

## Preview

`relay-link-preview` (workers.dev, static assets only) serves the new page and
signals against the production worker at `relay.matari-audio.com`, so it works
with released plugins. Until hosts ship criterion 12, real rooms show one
"Room" strip; `?demo` shows the full mixer.

## Verification Matrix

| Check | Tier | Target / OS | Exact Command | Pass Criterion | Status / Observed Evidence |
|---|---|---|---|---|---|
| Spec proof gate | Doc | any | `python3 tools/check-spec-proof.py plugins/relay/docs/specs/m3-listen-room.md` | Exit 0 | PASS (2026-12-01, linux-x86_64, 5d91c8747) |
| Listen page checks | Validator/Runtime | linux-x86_64 | `cd plugins/relay/apps/relay-web && node --test scripts/listen.check.mjs scripts/listen.behavior.check.mjs` | 13/13 pass | PASS (2026-12-01, linux-x86_64, 5d91c8747) |
| Worker room tests | Validator/Runtime | linux-x86_64 | `cd plugins/relay/apps/relay-web && bunx vitest run` | Exit 0 | PASS (2026-12-01, linux-x86_64, 5d91c8747) |
| Worker types | Compile/ABI | linux-x86_64 | `cd plugins/relay/apps/relay-web && bunx tsc --noEmit` | Exit 0 | PASS (2026-12-01, linux-x86_64, 5d91c8747) |
| Per-person tracks from a real host | Validator/Runtime | linux-x86_64 | join a room hosted by the RELAY plugin from two browsers | one strip per person; mute/solo apply only locally | PENDING (host-side `sources` not built) |

## Unverified Boundaries & Promotion Gate

- Host-side per-person tracks are not built (next PR). Until the plugin sends `sources`, the page shows one "Room" strip.
- Not yet checked in a real room with a host plugin; only `?demo` and the test fakes.
- Promote to `done` after the host sends per-slot tracks and a two-listener room is checked by hand.
