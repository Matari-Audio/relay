# RELAY protocol

Three paths. The operator runs signaling only; audio never touches it.

| Path | Transport | Audio |
|---|---|---|
| Plugin ↔ plugin, same LAN | UDP, port 17492+ | f32 PCM, lossless |
| Plugin ↔ plugin, internet | WebRTC (str0m) | Opus 48 kHz stereo, 256 kbps default **High** tier (320 kbps host→plugin, 510 kbps guest→host; up to 510 kbps), 5 ms CELT frames + adaptive RFC 2198 RED |
| Plugins → browser | WebRTC | host and joined-plugin mix (10 ms CELT, 256 kbps default + adaptive RFC 2198 RED) |

## Automatic plugin rooms

Plugins expose Off / Connect. New instances connect by default, and committing
a room edit enters that room. Both saved active mode values use automatic
connection, preserving existing DAW state indices.

An automatic plugin opens `/<room>/host?key=<hex>&auto=1`. The worker serializes
admission: if no coordinator exists the plugin becomes host; otherwise it
becomes a peer on that same socket, including when both projects have the same
saved key. The initial `ice` includes `role: "host" | "peer"`. The plugin selects
its internal transport role from that response and both ends send and receive.
A peer reconnects for a fresh election when its host leaves. Existing explicit
host/peer endpoints and browser listeners retain their protocol.

Automatic role negotiation requires the updated signaling worker and plugin
together.

## LAN

A Share instance binds UDP 17492–17507 and advertises
`_relay._udp.local.` over mDNS. The instance name is the room slug, with TXT
`tag=<16 hex>` (see `relay_core::tag`). A joiner browses for its room's
instance, sends `HELLO` once a second and exchanges `AUDIO` datagrams.
The wire format is `relay_core::wire`. If mDNS finds nothing in 1.5 s, the
joiner falls back to the internet path, and keeps browsing. Discovery alone
is not a live connection: a discovered LAN host must send valid audio before
Join reports LAN audio. An unreachable discovery times out after three seconds.
LAN packets carry the sender's rate; each receiver converts to its own DAW
rate when they differ. Equal-rate LAN audio bypasses conversion.

## Signaling

A Cloudflare Worker with one Durable Object per room, at `relay.matari-audio.com`.
The object uses the WebSocket Hibernation API and forwards JSON between the
host and its peers. It never sees audio or the password.

- `GET /<room>` serves the listen page.
- `GET /<room>/host?key=<hex>` (WebSocket) is the plugin that shares. The first
  host's `sha256(key)` is stored. Another key is refused with
  `{"t":"error","code":"taken"}` while that host is connected. When the room
  has no host, a new key replaces the stored one. The same key connecting
  again replaces the old host socket. A key that is not 16–128 hex characters
  gets HTTP 400.
- `GET /<room>/peer` (WebSocket) is a browser listener or a joining plugin.
  With no host connected the peer gets `{"t":"error","code":"no-host"}` and
  stays connected. When a host arrives, the object sends `{"t":"host"}` to its
  peers, and they send `hello` again.
- `POST /<room>/diag` takes a connection report from the listen page: a flat
  JSON object of at most 4 KB with the join step, WebRTC states, route types and
  counts, audio volume/mute/stream counts, and the failure reason. The worker adds
  country, network name and user agent, and writes it to its logs. `sid`, also sent
  as `/peer?sid=`, ties one page load together. Plugins also pass optional `?v=`
  (version) and `?os=` query parameters on `/host` and `/peer`, which the worker
  keeps on the socket's Hibernation attachment (`who` / `hostInfo`) so join, admit,
  leave and link logs identify both the host and each peer without storing IP
  addresses, passwords or listener names. The worker logs offers, answers and
  candidates from both ends as route types and ports. RELAY's own log lines carry
  no addresses, passwords or listener names.
- Room is `relay_core::slug`: `[a-z0-9-]{1,48}`.
- Ping: the object sets `setWebSocketAutoResponse("ping" → "pong")`.
  Clients send the text `ping` every 30 s.

Messages. `id` is a random u32 (a JSON number) the object assigns to each
peer socket. A peer sends `hello` after it receives `ice`, and again on `host`
or when its connection fails.

| Direction | Message |
|---|---|
| object → any, on connect | `{"t":"ice","servers":[RTCIceServer…]}` |
| peer → object → host | `{"t":"hello","kind":"web"\|"plugin","auth":"<16 hex>","name":"optional browser name"}`, forwarded as `{"t":"hello","id","kind","auth"}` |
| browser → object | `{"t":"name","name":"new browser name"}` updates the roster while connected |
| host → object → peer | `{"t":"offer","to":id,"sdp","trickle"?:true}`, forwarded as `{"t":"offer","sdp","servers"?:[RTCIceServer…],"trickle"?:true}`; browser offers include ICE servers |
| host → object → peer | `{"t":"deny","to":id}`, forwarded as `{"t":"error","code":"denied"}` |
| peer → object → host | `{"t":"answer","sdp"}`, forwarded as `{"t":"answer","id","sdp"}` |
| accepted peer → object → host | `{"t":"candidate","candidate":"candidate:…","ufrag":"<offer ICE username>"}`, forwarded with `id` |
| host → object → accepted peer | `{"t":"candidate","to":id,"candidate":"candidate:…","ufrag":"<offer ICE username>"}`, forwarded without `to` |
| object → host | `{"t":"leave","id"}` when a peer socket closes |
| object → peers | `{"t":"error","code":"no-host"}` when the host socket closes |
| object → peer | `{"t":"error","code":"full"}`, then close: the 33rd peer |
| object → everyone | `{"t":"roster","you":id\|null,"peers":[{"id","kind","name"?}…]}` when the room changes or a name changes |
| plugin → object | `{"t":"link",…}` periodic link-quality telemetry (host cap/bitrate/gate/per-peer BWE/RED/underruns/packets, or guest cap/bitrate/BWE/RED/gate/packets/latency); logged by the object and never forwarded |

- `roster` lists who is in the room: the host as `{"id":0,"kind":"host"}`,
  then every peer the host has sent an offer, with the `kind` from its hello
  (`web` or `plugin`). Browser names are optional, stripped of control characters
  and capped at 24 characters by the object. A deny or a closed socket takes a peer out; when the
  host leaves, the list empties. It is sent to the host and every peer socket
  when the host connects or leaves and when a peer goes in or out. `you` is
  the receiver's own id (`null` for the host). Clients ignore message types
  they do not know, so older plugins and pages are unaffected.
- On `leave`, the room object includes the WebSocket close `code` when present
  (`{t:"leave", id, code}`). Hosts tear down a peer immediately on clean closes
  (`1000`, `1001`, `1005`, `1008`, `4000`, or omitted) or before WebRTC connects,
  while keeping an established peer alive across abnormal signaling drops
  (`1006`, `4002`) so ICE decides whether the media path actually died.
- Likewise, browser listeners and joining plugins keep an established WebRTC
  audio connection playing across transient signaling WebSocket drops and
  reconnects rather than tearing down audio on `onclose`, `no-host`, or `ice`.
- Browser and plugin clients send `"ping"` over the signaling socket (Cloudflare's
  Hibernation API auto-responds `"pong"` without waking the object). Browsers
  arm a 15 s pong timer only *after* sending `"ping"` so background-tab timer
  throttling never triggers false disconnects, closing stale sockets with code
  `4002` (`"pong-timeout"`) and clean user stops with `1000`.
- Active plugins also write rotating local JSONL diagnostics (2 MiB × 2, off the
  audio thread, with no passwords, host keys, or raw IP addresses) to
  `$XDG_STATE_HOME/matari/relay/relay.jsonl` (Linux),
  `~/Library/Logs/Matari/RELAY/relay.jsonl` (macOS), or
  `%LOCALAPPDATA%\Matari\RELAY\relay.jsonl` (Windows), overridable with
  `RELAY_LOG_PATH`. Inspect locally with `tools/relay-diag.py`.
- `auth` is `hex(relay_core::tag(room, password))`, which the host compares
  with its own.
- Hosts include known candidates in offers. With `trickle:true`, browsers send
  answers immediately, then forward candidates as they are discovered. The host
  checks `ufrag` against its current offer, rejecting stale connection candidates.
  Hosts and joining plugins forward late STUN/router candidates too. Receivers
  check the offer generation before adding them; browsers also wait for the remote
  description to be installed. Unknown messages are ignored by older clients.
  Older plugins receive an answer once STUN yields a public candidate or gathering
  finishes, with a 5 s ceiling. If TURN was deliberately enabled, legacy answers
  wait for full gathering so relay candidates are included. Plugin joiners include
  their known candidates in their answer and then forward later discoveries.
- Initial `ice` messages contain only free, unlimited dual STUN servers
  (`stun:stun.cloudflare.com:3478` and `stun:stun.l.google.com:19302`).
  Once the host accepts a browser by sending an offer, the object includes
  `servers` in that offer. TURN is disabled by default (`TURN_ENABLED="false"`,
  guaranteeing $0 media egress cost regardless of traffic): only the exact string
  `TURN_ENABLED="true"` opts in to Cloudflare credentials and `EXTRA_ICE`.
  With the flag missing or disabled, only free STUN is returned, even if
  credentials were previously cached. Cloudflare credentials additionally
  require `TURN_KEY_ID` and `TURN_KEY_TOKEN`. They are 10-minute credentials, cached for 5 minutes per
  isolate, with port-53 URLs dropped. Optional `EXTRA_ICE` (JSON) adds a
  self-hosted TURN. Waiting peers, denied peers and plugins do not fetch or
  receive TURN credentials. str0m plugins gather their own candidates and
  have no TURN client. Updated browsers also accept older workers' initial
  ICE lists; older browser pages need a reload to use TURN with this worker.

Limits in the object:
- At most 16 peers per room.
- Messages over 16 KB are dropped.
- More than 100 messages a second from a peer socket closes it. Hosts get 300
  to allow simultaneous offers and candidate discoveries across a room.

## WebRTC media

The host offers one `sendrecv` audio m-line: Opus/48000/2 with RFC 2198 RED
(`audio/red`, distance `[1]`), `stereo=1; sprop-stereo=1;
maxaveragebitrate=510000; useinbandfec=1`, Opus `RESTRICTED_LOWDELAY` — 5 ms
frames (`minptime=5`) plugin-to-plugin and 10 ms frames (`minptime=10`) to
browsers. Both Host and Guest plugins gather:
- host candidates, IPv4 and IPv6;
- server-reflexive candidates from dual free STUN on IPv4 and IPv6 sockets (with unique RFC 5389 transaction IDs);
- a NAT-PMP/PCP or UPnP mapped candidate when the router grants one.

STUN sends up to three probes, 500 ms apart, on each socket with a matching
server address family. Router mapping begins concurrently. Discoveries are
added to each existing ICE agent and forwarded over signaling once.

Audio reordering waits for at most two packets or 12 ms before moving past a
missing packet; isolated single-packet drops are recovered losslessly on the
very next packet via RFC 2198 RED without stalling playout. Contiguous audio
is delivered immediately. Both the audio-thread playout and per-source host
return playout use PI-controlled `Slip` clock-drift compensation, proactive
fill/jitter headroom sizing (propagating the host DAW's real audio block size
so 512- and 1024-sample hosts prime without startup underruns), and smooth
3 ms cosine underrun fades, while recognizing sender silence gating without
inflating latency.

Plugin decoders accept mono and stereo Opus. Missing single-frame packets
covering up to 60 ms use the native decoder's concealment when the next packet
arrives, without adding a recovery wait. Longer gaps, including intentional silence, add no concealment
backlog. Each live peer on the Host owns its own `OpusEncoder`, so one slow
listener never throttles healthier peers. Default **High** quality (`256 kbps`
cap) runs browsers at 256 kbps, plugin peers at 320 kbps, and Guest→Host
uplinks at 510 kbps (eliminating double-encode degradation on browser mixes
while still respecting lower explicit 128/64 kbps ceilings). Both Host and Guest
run TWCC/REMB bandwidth estimation with RED-aware wire-rate budgeting:
RFC 2198 RED is capped at 256 kbps on 10 ms browser frames (510 kbps on 5 ms
plugin frames) so combined packets always stay within `str0m`'s 1,120 B RTP
MTU ceiling, sheds automatically after three consecutive 2 s RTCP windows at
0% loss (~45% upload savings on clean links), re-enables within one 2 s stats
window with 10 s hold hysteresis when RTCP reports `>= 0.5%` loss or lost
packets, and sheds below 32 kbps per-frame Opus on constrained links. Sustained
silence (300 ms)
is gated while keeping the encoder and RTP clock running for immediate
resumption. An ICE disconnection gets five seconds on plugins (on top of
`str0m`'s STUN consent retries) and eight seconds in browsers to recover before
reconnecting; a previously live browser session that reaches `failed`
automatically retries instead of stopping.

The browser answer explicitly requests Opus stereo (`stereo=1`). Browser
listeners can toggle between **Voice** mode (96 kbps, no in-band FEC so Opus
stays in its music mode, AEC/NS/AGC, 30 ms jitter target, direct `<audio>` playback on 1:1 desktop to preserve Chromium
AEC3) and **Studio** mode (headphones: stereo 256 kbps, raw capture without
AEC/NS/AGC/DTX, 15 ms jitter target).

A host at 44.1 kHz resamples to 48 kHz before encoding. A joining plugin
does the same for its DAW input and decodes the host stream to its own rate.
The host hears each joined plugin and browser microphone through an
independent gain and mute control. Talkback conversion keeps a FIFO between
the resampler and the DAW clock: complete SRC chunks are retained, with one
chunk of headroom, then consumed at the exact local frame count. Silence also
clocks the converter so filter tails and timing survive quiet passages.
Browser listeners hear the host plus
joined plugins, excluding browser microphones. Joined plugins hear the host
only; with more than two plugins, joined plugins do not hear one another.
Each plugin can mute its outgoing input or local output, and disable local
passthrough for an FX return without muting its upstream send.

## Security review

WebRTC media uses DTLS-SRTP encryption, including when TURN relays it.
The signaling service handles room names, peer metadata, SDP, and the
64-bit room/password tag; it does not receive media. The host checks the
tag before offering a track. Room passwords should be strong: the tag is
visible in signaling and mDNS, so a guessed password can be checked offline.

**LAN audio is not private or authenticated.** Its UDP PCM is cleartext and
the tag is broadcast in mDNS, so a device on the local network can listen,
inject, or replay packets. Received samples are bounded and non-finite
samples are discarded, but this does not secure the transport. Do not use
RELAY on an untrusted LAN: Join currently selects LAN automatically, without
a switch to force WebRTC. Encrypting and authenticating LAN packets requires
a new wire version and a secret that is never advertised; this is still
outstanding. This is a code review, not an independent security audit.
