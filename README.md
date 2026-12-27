<img src="docs/images/relay-hero.svg" alt="Matari Audio. RELAY. Share DAW audio on the web." width="100%">

An insert that sends and receives the track it sits on, peer to peer. Enter
the same room name or number in both plugins: they connect automatically.
Both send their DAW input and hear the other plugin. Browser listeners hear their mix. Each source has its own
gain and mute control in the sharing plugin; turn off **THRU** for an FX return.

| To | How | Audio |
|---|---|---|
| Another RELAY on your LAN | UDP, found by room name over mDNS | 32-bit float PCM, no codec |
| Another RELAY over the internet | WebRTC | Opus, 256 kbps default ceiling (320 kbps plugin-to-plugin, 510 kbps guest uplink), self-sizing jitter buffer |
| Anyone's browser | `relay.matari-audio.com/<room>` | Opus, 256 kbps default ceiling, nothing to install |

No account. The only server is a Cloudflare Durable Object that introduces
the two ends; audio never passes through it. LAN PCM is currently unencrypted;
see the [protocol and security notes](docs/protocol.md).

Open source under [MPL-2.0](LICENSE).

## Layout

```text
core/            relay-core: shared state, LAN link, WebRTC, mDNS, port mapping, playout
plugin/          relay-plugin: MOOSE CLAP/VST3/AU insert, MORF editor
apps/relay-web/  signaling worker (Durable Object) and the browser listen page
apps/web/        matari-audio.com/relay product page (Astro)
```

## Build and test

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo install --git https://github.com/Matari-Audio/moose cargo-moose --locked
cargo moose install --clap --vst3        # from plugin/; add --au2 on macOS
bun install && bun run test && bun run build
```

`cargo test -p relay-plugin` also renders the editor to
`$TMPDIR/relay-editor-{share,join,about}.png`, so you can look at it without a DAW.

The public [Release workflow](https://github.com/Matari-Audio/relay/actions/workflows/release.yml)
builds Linux and Windows CLAP/VST3 archives and a signed, notarized universal
macOS CLAP/VST3/AU installer. It runs automatically for plugin/core changes on
`main`, or manually for a branch. Those builds are downloadable workflow artifacts;
only a matching `v<version>` tag publishes a stable release and updates the site.

## Deploying signaling

`apps/relay-web` deploys with `wrangler deploy`. TURN is **disabled by default**:
only direct P2P connections and free STUN discovery are offered. Existing
secrets or `EXTRA_ICE` do not enable relaying.

To deliberately enable TURN, set `vars.TURN_ENABLED` to the string `"true"`
in `apps/relay-web/wrangler.jsonc` and deploy. Configure `TURN_KEY_ID` and
`TURN_KEY_TOKEN` secrets for Cloudflare Realtime TURN, or `EXTRA_ICE` (JSON)
for a self-hosted relay. Relayed traffic may incur charges. Set the flag back
to `"false"` and deploy to disable it; credentials already issued can remain
valid until their 24 h expiration.

IPv4 and IPv6 interfaces are probed with STUN while router port mapping runs
in parallel. Newly discovered addresses are forwarded to current peers, so
they can help the first connection too. Brief interruptions can recover before
a replacement connection is requested.
Native signaling tries alternate IPv4/IPv6 addresses after 250 ms, so an
unreachable route does not delay a working address by its full timeout.

| Network | Direct connection support |
|---|---|
| Same LAN | Lossless UDP with automatic discovery |
| Typical home internet | IPv4 STUN, optional router mapping and IPv6 candidates |
| Mobile data / CGNAT | Direct ICE can work with a reachable peer; restrictive NATs can still block it |
| Networks blocking UDP | Direct audio cannot work; no paid relay is enabled automatically |

TURN remains optional for browser listeners and is not implemented in the
native plugins. Neither IPv6 nor TURN guarantees access through every firewall.

New plugin instances default to a 256 kbps internet quality ceiling (64, 128,
256 or 510 kbps). Saved quality settings keep their positions; the default step
serves browser listeners up to 256 kbps, plugin peers up to 320 kbps, and
guest-to-host uplinks up to 510 kbps. Each listener gets its own encoder so a
slow connection only adapts down for that listener. Click the bitrate readout in
Share or Join to cycle the ceiling during playback, without reconnecting. Share
controls the stream it sends to listeners; Join controls its outgoing return
audio. LAN audio stays lossless. At 256 kbps, encoded music uses about 115.2 MB
per listener-hour before network headers (50% less than 510 kbps), and adaptive
RED sheds backup copies on clean links to save ~45% upload bandwidth. Direct P2P
audio uses the host's upload and listener's download, with no Cloudflare media
bandwidth charge.

For connection troubleshooting, run `await relayDiagnostics()` in the listen
page's browser console. It reports setup milestones, selected candidate types,
RTT, audio jitter, average jitter-buffer delay and packet loss locally. RTT is
a round trip and jitter-buffer delay is one component of playback latency;
neither measures total one-way audio latency. Diagnostics are not uploaded.

## License

Mozilla Public License 2.0; see [LICENSE](LICENSE).
