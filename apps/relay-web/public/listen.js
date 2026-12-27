// RELAY listen page. Signaling per docs/protocol.md; audio is strictly P2P WebRTC ($0 media cost).
import { auth, slug } from "/tag.js";

const $ = (id) => document.getElementById(id);
// ?demo: a simulated full room for design review. Never opens a socket.
const demo = /[?&]demo(&|=|$)/.test(location.search ?? "");
// Previews on workers.dev serve only this page; signaling stays on the live worker.
const signal = /\.workers\.dev$/.test(location.hostname ?? "") ? "relay.matari-audio.com" : location.host;
let room = slug(decodeURIComponent(location.pathname.slice(1)));
const out = $("out");
$("room").value = room;
try { $("name").value = localStorage.listenerName ?? ""; } catch {}
$("name").onchange = () => {
  const name = $("name").value.trim().slice(0, 24);
  $("name").value = name;
  try { localStorage.listenerName = name; } catch {}
  if (ws?.readyState === WebSocket.OPEN) ws.send(JSON.stringify({ t: "name", name }));
};
window.onpopstate = () => location.reload();

let ws, pc, ctx, servers = [], tries = 0, retry, deadline, on = false;
let timing, peerGeneration = 0, offerRequest = 0;
let studioMode = false;
try { studioMode = localStorage.studioMode === "1"; } catch {}
const elapsed = (at) => at == null || !timing ? null : Math.round(at - timing.start);
out.onplaying = () => { if (timing && pc?.connectionState === "connected") timing.audio ??= performance.now(); };

// Connection reports: each step of a join, and why it failed, go to the
// operator's logs. Route types and counts only: no addresses, names,
// passwords or audio. `sid` ties one page load's reports together.
const sid = Array.from({ length: 12 }, () => Math.floor(Math.random() * 36).toString(36)).join("");
const isBrave = () => !!globalThis.navigator?.brave;
function report(step, extra = {}) {
  if (demo || !room) return;
  try {
    fetch(`${location.protocol}//${signal}/${room}/diag`, {
      method: "POST", mode: "no-cors", keepalive: true,
      body: JSON.stringify({
        step, sid, brave: isBrave(), ms: elapsed(performance.now()), tries,
        state: pc?.connectionState, ice: pc?.iceConnectionState, gathering: pc?.iceGatheringState,
        signaling: pc?.signalingState, socket: ws?.readyState, ...pc?.relaySeen, ...extra,
      }),
    }).catch(() => {});
  } catch { /* reporting never breaks listening */ }
}

// Which routes were tried, and whether any check was answered.
async function reportRoutes(step, conn) {
  try {
    const stats = [...(await conn.getStats()).values()];
    if (conn !== pc) return;
    const pairs = stats.filter((s) => s.type === "candidate-pair");
    const sum = (key) => pairs.reduce((n, p) => n + (p[key] ?? 0), 0);
    const type = (kind) => [...new Set(stats.filter((s) => s.type === kind)
      .map((c) => `${c.candidateType}/${c.protocol}`))].join(" ");
    const d = await window.relayDiagnostics();
    // Change since the last report: how much of the sound was real.
    // Guard against SSRC switches or stat resets (e.g. Firefox switching probe/audio streams).
    const inbound = stats.filter((s) => s.type === "inbound-rtp" && s.kind === "audio");
    const now = heard(stats) ?? {};
    const prev = conn.relayHeard;
    const same = !!prev?.id && prev.id === now.id
      && prev.ssrc === now.ssrc
      && (now.packetsReceived ?? 0) >= (prev.packetsReceived ?? 0)
      && (now.bytesReceived ?? 0) >= (prev.bytesReceived ?? 0)
      && (now.totalSamplesReceived ?? 0) >= (prev.totalSamplesReceived ?? 0);
    const was = same ? prev : {};
    const since = (k) => Math.max(0, (now[k] ?? 0) - (was[k] ?? 0));
    const percent = (n) => Math.round(1000 * Math.max(0, n) / Math.max(1, since("totalSamplesReceived"))) / 10;
    conn.relayHeard = now;
    if (conn !== pc) return;
    const firstAudio = tracks.values().next().value?.audio;
    report(step, {
      local: type("local-candidate"), remote: type("remote-candidate"), pairs: pairs.length,
      sent: sum("requestsSent"), answered: sum("responsesReceived"), asked: sum("requestsReceived"),
      dtls: stats.find((s) => s.type === "transport")?.dtlsState,
      usedLocal: d.localCandidate, usedRemote: d.remoteCandidate, rttMs: d.rttMs,
      kbps: was.timestamp && now.timestamp > was.timestamp
        ? Math.round(8 * since("bytesReceived") / (now.timestamp - was.timestamp)) : null,
      patched: percent(since("concealedSamples") - since("silentConcealedSamples")),
      stretched: percent(since("insertedSamplesForDeceleration") + since("removedSamplesForAcceleration")),
      silent: percent(since("silentConcealedSamples")), energy: since("totalAudioEnergy"),
      bufferMs: d.jitterBufferMs, late: now.packetsDiscarded,
      output: ctx?.state, outputHz: ctx?.sampleRate, direct: directOutput, studio: studioMode, mic: !!mic,
      volDb: +vol.value, muted: muteAll, audioVol: firstAudio ? Math.round(firstAudio.volume * 100) / 100 : null,
      streams: inbound.length, tracks: tracks.size,
      packets: d.packetsReceived, lost: d.packetsLost, jitterMs: d.jitterMs,
    });
  } catch { /* the peer closed meanwhile */ }
}

// The host's bandwidth probes arrive as a second, empty audio stream.
const heard = (stats) => stats.filter((s) => s.type === "inbound-rtp" && s.kind === "audio")
  .sort((a, b) => (b.bytesReceived ?? 0) - (a.bytesReceived ?? 0))[0];
window.relayDiagnostics = async () => {
  const conn = pc, report = await conn?.getStats();
  const stats = report ? [...report.values()] : [];
  const transport = stats.find((s) => s.type === "transport");
  const pair = report?.get(transport?.selectedCandidatePairId)
    ?? stats.find((s) => s.type === "candidate-pair" && s.nominated && s.state === "succeeded");
  const audio = heard(stats);
  const ms = (seconds) => seconds == null ? null : Math.round(seconds * 1000);
  return {
    state: conn?.connectionState ?? "idle",
    studioMode,
    setupMs: timing ? Object.fromEntries(["socket", "offer", "answer", "ice", "connected", "audio"]
      .map((phase) => [phase, elapsed(timing[phase])])) : null,
    rttMs: ms(pair?.currentRoundTripTime),
    localCandidate: report?.get(pair?.localCandidateId)?.candidateType ?? null,
    remoteCandidate: report?.get(pair?.remoteCandidateId)?.candidateType ?? null,
    jitterMs: ms(audio?.jitter),
    jitterBufferMs: audio?.jitterBufferEmittedCount > 0
      ? ms(audio.jitterBufferDelay / audio.jitterBufferEmittedCount) : null,
    packetsReceived: audio?.packetsReceived ?? 0,
    packetsLost: audio?.packetsLost ?? 0,
  };
};
// Every 4 s while connecting; once playing, on the next tick and every 12 s.
setInterval(() => {
  if (!on || !pc) return;
  if (pc.connectionState !== "connected") { pc.relayTicks = 0; reportRoutes("trying", pc); }
  else if ((pc.relayTicks = (pc.relayTicks ?? 0) + 1) % 3 === 1) reportRoutes("playing", pc);
}, 4000);
// Talk: the mic stream while on, its level meter, and whether this room's
// plugin can hear browsers (older RELAYs offer a send-only track).
let mic, micLevel, canTalk = true, micRequest = 0, demoMic = false;

// ---- Studio / Voice mode --------------------------------------------------
function jitterTargetMs() {
  return studioMode ? 15 : 30;
}

function applyReceiverJitter(receiver) {
  const ms = jitterTargetMs();
  if ("playoutDelayHint" in receiver) receiver.playoutDelayHint = ms / 1000;
  if ("jitterBufferTarget" in receiver) receiver.jitterBufferTarget = ms;
}

function renderStudioToggle() {
  const btn = $("studio"), state = $("studio-state");
  if (!btn) return;
  btn.setAttribute("aria-pressed", String(studioMode));
  if (state) state.textContent = studioMode ? "Studio" : "Voice";
}

if ($("studio")) {
  $("studio").onclick = () => {
    studioMode = !studioMode;
    try { localStorage.studioMode = studioMode ? "1" : "0"; } catch {}
    renderStudioToggle();
    for (const r of pc?.getReceivers?.() ?? []) applyReceiverJitter(r);
    applyMicBitrate(pc?.getTransceivers?.()[0]?.sender);
    if (mic) openMic($("device").value || undefined).catch(() => {});
    updateAudioRouting();
  };
  renderStudioToggle();
}

// ---- Your mix -------------------------------------------------------------
// Every fader and meter shares one dB scale; the bottom stop is off.
const DB_MIN = -60, DB_MAX = 12;
const frac = (db) => Math.min(1, Math.max(0, (db - DB_MIN) / (DB_MAX - DB_MIN)));
const lin = (db) => (db <= DB_MIN ? 0 : 10 ** (db / 20));
const fmt = (db) => (db <= DB_MIN ? "−∞" : `${db > 0 ? "+" : ""}${db.toFixed(1)}`.replace("-", "−"));
const toDb = (peak) => 20 * Math.log10(peak || 1e-9);

// Audio: each track → analyser (pre-fader) and its gain → bus → master → speakers.
// In 1:1 desktop Voice/Speakers mode with a single track, unmute the native <audio>
// element and disconnect Web Audio output so Chromium's AEC3 cancels speaker echo
// cleanly and avoids Web Audio render-quantum latency.
let bus, master, masterLevel, directOutput = false;
const tracks = new Map();
// What the host told us: slot → peer id. Unset = old host, play m-line 0 as "Room".
let slotPeer;
const peers = new Map();
let you = null;
// Local mute/solo/gain per person, remembered per room.
let prefs = {};
const loadPrefs = () => { try { prefs = JSON.parse(localStorage[`mix:${room}`] ?? "{}"); } catch { prefs = {}; } };
const savePrefs = () => { try { localStorage[`mix:${room}`] = JSON.stringify(prefs); } catch {} };
loadPrefs();

const isIOS = () => typeof navigator !== "undefined" && /iPad|iPhone|iPod/.test(navigator.userAgent ?? "");

function graph() {
  if (bus) return;
  bus = ctx.createGain();
  master = ctx.createGain();
  bus.connect(master).connect(ctx.destination);
  masterLevel = stereo(bus);
  mixGains();
}

// Left and right analysers for a node. Mono sources are upmixed so both lanes move.
function stereo(node) {
  const up = ctx.createGain(), split = ctx.createChannelSplitter(2);
  up.channelCount = 2;
  up.channelCountMode = "explicit";
  up.channelInterpretation = "speakers";
  node.connect(up).connect(split);
  return [0, 1].map((ch) => {
    const a = ctx.createAnalyser();
    a.fftSize = 1024;
    split.connect(a, ch);
    return a;
  });
}

// A fader: range input over the meter track. Double-click: 0 dB. PageUp/Down: 6 dB.
function fader(input, output, change) {
  const show = () => {
    const db = +input.value;
    input.parentElement?.style.setProperty("--g", frac(db));
    output.textContent = fmt(db);
    output.classList?.toggle("hot", db > 0);
  };
  input.oninput = () => { show(); change(+input.value); };
  input.ondblclick = () => { input.value = 0; input.oninput(); };
  input.onkeydown = (e) => {
    const step = { PageUp: 6, PageDown: -6 }[e.key];
    if (!step) return;
    e.preventDefault();
    input.value = Math.min(DB_MAX, Math.max(DB_MIN, +input.value + step));
    input.oninput();
  };
  show();
}

const vol = $("vol");
let muteAll = false;
try { if (localStorage.volume) vol.value = localStorage.volume; } catch {}
fader(vol, $("gain"), () => {
  try { localStorage.volume = vol.value; } catch {}
  mixGains();
});
$("mute-all").onclick = () => {
  muteAll = !muteAll;
  $("mute-all").setAttribute("aria-pressed", String(muteAll));
  const icon = $("mute-all").querySelector(".ms");
  if (icon) icon.textContent = muteAll ? "volume_off" : "volume_up";
  $("master").classList.toggle("off", muteAll);
  mixGains();
};

const SHAPES = { host: "pentagon", plugin: "cookie-9", web: "clover-4", room: "soft-burst" };
const shape = (kind) => `var(--m3-${SHAPES[kind] ?? "circle"})`;

function person(id) {
  const p = peers.get(id) ?? { id, kind: id === 0 ? "host" : "plugin" };
  const label = p.kind === "host" ? "Host" : p.name || (p.kind === "web" ? `Listener ${id}` : `Plugin ${id}`);
  const sub = p.kind === "host" ? "DAW" : p.kind === "web" ? "Mic" : "Plugin";
  return { ...p, label, sub };
}

// Strips on screen: key → { el, pref, level state }.
const strips = new Map();
function strip(key, who) {
  let s = strips.get(key);
  if (!s) {
    const el = $("strip-tpl").content.firstElementChild.cloneNode(true);
    s = { el, lanes: lanes(el), turn: 0, turned: 0 };
    const input = el.querySelector("input");
    fader(input, el.querySelector("output"), (db) => { s.pref.db = db; savePrefs(); mixGains(); });
    for (const kind of ["mute", "solo"]) {
      el.querySelector(`.${kind}`).onclick = () => { s.pref[kind] = !s.pref[kind]; savePrefs(); mixGains(); };
    }
    strips.set(key, s);
  }
  if (s.label !== who.label) {
    s.label = who.label;
    s.pref = prefs[who.label] ??= { db: 0, mute: false, solo: false };
    const { el } = s, input = el.querySelector("input");
    el.className = `strip ${who.kind}`;
    el.querySelector(".who b").textContent = who.label;
    el.querySelector(".who small").textContent = who.sub;
    const av = el.querySelector(".av");
    av.style.setProperty("--sh", shape(who.kind));
    const icon = who.kind === "room" ? "group" : who.kind !== "web" ? "piano" : who.name ? "" : "mic";
    if (icon) av.innerHTML = `<span class="ms f">${icon}</span>`;
    else av.textContent = who.name.slice(0, 1).toUpperCase();
    input.setAttribute("aria-label", `${who.label} volume`);
    el.querySelector(".mute").setAttribute("aria-label", `Mute ${who.label}`);
    el.querySelector(".solo").setAttribute("aria-label", `Solo ${who.label}`);
    input.value = s.pref.db;
    input.oninput();
  }
  return s;
}

// Rebuild strips and listener chips from the roster and the slot map.
function render() {
  const shown = !on ? [] : slotPeer
    ? [...slotPeer].sort((a, b) => a[0] - b[0]).map(([slot, id]) => [slot, person(id)])
    : [["room", { kind: "room", label: "Room", sub: "Host mix" }]];
  for (const key of strips.keys()) if (!shown.some(([k]) => k === key)) strips.delete(key);
  const els = shown.map(([key, who]) => strip(key, who).el);
  $("strips").replaceChildren($("master"), ...els);
  const sending = new Set(slotPeer?.values() ?? [0]);
  const listening = [...peers.values()].filter((p) => !sending.has(p.id)).map((p) => {
    const li = document.createElement("li"), who = person(p.id);
    if (p.id === you) li.className = "me";
    const avatar = li.appendChild(document.createElement("i"));
    avatar.textContent = (who.name || who.label).slice(0, 1).toUpperCase();
    avatar.style.setProperty("--sh", shape(who.kind));
    li.append(p.id === you ? `${who.label} (you)` : who.label);
    return li;
  });
  $("who").replaceChildren(...listening);
  $("who").hidden = !listening.length;
  $("chips").hidden = $("count").hidden = !on;
  $("count").textContent = `${peers.size} in room`;
  $("locked").hidden = !$("pw").value;
  mixGains();
}

function updateAudioRouting() {
  // Direct native <audio> output preserves Chromium AEC3 echo cancellation on
  // 1:1 desktop speakerphone calls when a single track is active at <= 0 dB gain.
  let canDirect = tracks.size === 1 && !studioMode && !isIOS() && +vol.value <= 0;
  if (canDirect) {
    const [onlyKey] = tracks.keys();
    const s = strips.get(onlyKey);
    const trackGain = s?.off ? 0 : lin(s?.pref.db ?? 0);
    if (trackGain > 1) canDirect = false;
  }
  directOutput = canDirect;
  const masterGain = muteAll ? 0 : lin(+vol.value);
  for (const [key, t] of tracks) {
    const s = strips.get(key);
    const trackGain = s?.off ? 0 : lin(s?.pref.db ?? 0);
    if (directOutput) {
      t.audio.muted = false;
      t.audio.volume = Math.max(0, Math.min(1, trackGain * masterGain));
    } else {
      t.audio.muted = true;
    }
  }
  if (master) {
    master.gain.setTargetAtTime(directOutput || muteAll ? 0 : lin(+vol.value), ctx.currentTime, 0.02);
  }
}

// Solo is local: while anything is soloed, everything else is silent for you.
function mixGains() {
  const all = [...strips.values()], soloing = all.some((s) => s.pref.solo);
  for (const [key, s] of strips) {
    s.off = s.pref.mute || (soloing && !s.pref.solo);
    s.el.classList.toggle("off", s.off);
    s.el.querySelector(".mute").setAttribute("aria-pressed", String(s.pref.mute));
    s.el.querySelector(".solo").setAttribute("aria-pressed", String(s.pref.solo));
    tracks.get(key)?.gain.gain.setTargetAtTime(s.off ? 0 : lin(s.pref.db), ctx.currentTime, 0.02);
  }
  updateAudioRouting();
}

// Play through Web Audio for multi-track mixing / >0 dB boost / iOS, and through
// native <audio> for 1:1 desktop Voice mode so Chrome AEC3 cancels speaker echo.
function attach(key, stream) {
  graph();
  const old = tracks.get(key);
  old?.src.disconnect();
  const audio = old?.audio ?? (key === "room" ? out : document.createElement("audio"));
  audio.muted = true;
  audio.srcObject = stream;
  const src = ctx.createMediaStreamSource(stream), level = stereo(src), gain = ctx.createGain();
  src.connect(gain).connect(bus);
  tracks.set(key, { audio, src, level, gain });
  render();
  return audio;
}

function detach() {
  for (const t of tracks.values()) {
    t.src.disconnect();
    t.audio.srcObject = null;
  }
  tracks.clear();
  slotPeer = undefined;
}

function detail(text = "") {
  $("detail").textContent = text;
  $("detail").hidden = !text;
  $("rtc-help").hidden = true;
}

function status(text, lamp = "") {
  $("status").textContent = text;
  $("lamp").className = lamp;
  $("card").classList.toggle("live", lamp === "ok");
}

// Who is in: the host first, then everyone else in join order.
function roster(m) {
  you = m.you ?? null;
  peers.clear();
  for (const p of m.peers) peers.set(p.id, p);
  render();
}

function setOn(v) {
  on = v;
  $("listen").setAttribute("aria-pressed", String(v));
  $("label").textContent = v ? "Live" : (room || demo ? "Listen" : "Join");
  if (v || demo) startMeterLoop(); else stopMeterLoop();
}

function closePeer() {
  peerGeneration++;
  offerRequest++;
  const conn = pc;
  pc = undefined;
  clearTimeout(conn?.relayRetry);
  conn?.close();
  detach();
}

function fail(title, message) {
  report("fail", { reason: title });
  const blocked = pc?.iceGatheringState === "complete" && !pc.relaySeen?.udp;
  if (pc && pc.connectionState !== "connected" && (blocked || isBrave())) {
    message = isBrave()
      ? "Brave may be blocking the connection. Open brave://settings/privacy, set WebRTC IP handling policy to Default, then press Listen to retry."
      : "Your browser is blocking direct connections. Check its WebRTC privacy settings and extensions, then press Listen to retry.";
  }
  stop();
  status(title, "bad");
  detail(message);
}

function waitFor(ms, title, message) {
  clearTimeout(deadline);
  deadline = setTimeout(() => fail(title, message), ms);
}

async function hello(sock, request) {
  const credentials = await auth(room, $("pw").value);
  if (on && sock === ws && request === offerRequest && sock.readyState === WebSocket.OPEN) {
    sock.send(JSON.stringify({ t: "hello", kind: "web", auth: credentials, name: $("name").value.trim(), mix: "sources" }));
  }
}

function requestOffer(sock) {
  const request = ++offerRequest;
  status("Connecting");
  waitFor(20_000, "Host did not respond", "Check the host's connection, then press Listen to retry.");
  hello(sock, request).catch(() => {
    if (on && sock === ws && request === offerRequest) fail("Could not join", "Check your connection and press Listen to retry.");
  });
}

function hasLivePeer() {
  return !!(pc?.relayWasLive && (pc.connectionState === "connected" || pc.connectionState === "disconnected"));
}

function clearPongTimer(sock) {
  if (!sock?.relayPongTimer) return;
  clearTimeout(sock.relayPongTimer);
  sock.relayPongTimer = null;
}

function connect() {
  clearTimeout(retry);
  timing = { start: performance.now() };
  const prev = ws;
  ws = undefined;
  if (prev) {
    clearPongTimer(prev);
    try { prev.close(1000, "reconnect"); } catch {}
  }
  let sock;
  try {
    sock = new WebSocket(`${location.protocol === "https:" ? "wss" : "ws"}://${signal}/${room}/peer?sid=${sid}`);
  } catch {
    if (hasLivePeer()) {
      tries++;
      const wait = Math.min(15_000, 1000 * 2 ** Math.min(tries - 1, 4)) * (0.5 + Math.random() / 2);
      retry = setTimeout(connect, wait);
      return;
    }
    return fail("Could not connect", "Check your connection and press Listen to retry.");
  }
  ws = sock;
  if (!hasLivePeer()) {
    waitFor(15_000, "Connection timed out", "Check your connection and press Listen to retry.");
  }
  sock.onopen = () => { if (sock === ws) { timing.socket = performance.now(); report("socket"); } };
  sock.onmessage = ({ data }) => {
    if (sock !== ws) return;
    clearPongTimer(sock);
    if (!on || data === "pong") return;
    let m;
    try { m = JSON.parse(data); } catch {
      return fail("Connection error", "The server sent an invalid response. Press Listen to retry.");
    }
    if (m.t === "ice") {
      servers = m.servers;
      if (hasLivePeer()) {
        tries = 0;
        clearTimeout(deadline);
      } else {
        requestOffer(sock);
      }
    }
    else if (m.t === "host") {
      if (hasLivePeer()) clearTimeout(deadline);
      else requestOffer(sock);
    }
    else if (m.t === "offer") {
      waitFor(30_000, "Connection timed out", "Check browser privacy settings, VPN, firewall, or network, then press Listen to retry.");
      const result = answer(m.sdp, m.servers, m.trickle === true);
      const generation = peerGeneration;
      result.catch(() => {
        if (on && sock === ws && generation === peerGeneration) fail("Connection failed", "Check browser privacy settings or try another browser, then press Listen to retry.");
      });
    }
    else if (m.t === "candidate") {
      const generation = peerGeneration;
      candidate(m).catch(() => {
        if (on && sock === ws && generation === peerGeneration) fail("Connection failed", "Check your network and press Listen to retry.");
      });
    }
    else if (m.t === "roster") roster(m);
    else if (m.t === "sources") {
      slotPeer = new Map(m.slots.map(({ slot, peer }) => [slot, peer]));
      render();
    }
    else if (m.code === "no-host") {
      clearTimeout(deadline);
      if (!hasLivePeer()) {
        closePeer();
        status("Waiting for host", "warn");
      }
    }
    else if (m.code === "denied") {
      fail("Wrong password", "Check the password and press Listen to retry.");
      settings(true);
      $("pw").focus();
    }
    else if (m.code === "full") fail("Room is full", "Try again when a place is available.");
  };
  sock.onclose = (e) => {
    clearPongTimer(sock);
    if (!on || sock !== ws) return;
    const live = hasLivePeer();
    report("socket-closed", { code: e?.code, reason: e?.reason, keptLive: live });
    clearTimeout(deadline);
    if (!live) {
      closePeer();
      status("Reconnecting", "warn");
    }
    // Keep retrying with capped exponential backoff (1s -> 15s jittered) instead
    // of permanently surrendering after 3 drops during long sessions.
    tries++;
    const wait = Math.min(15_000, 1000 * 2 ** Math.min(tries - 1, 4)) * (0.5 + Math.random() / 2);
    retry = setTimeout(connect, wait);
  };
}

function applyMicBitrate(sender) {
  const params = sender?.getParameters?.();
  if (params?.encodings?.length) {
    params.encodings[0].maxBitrate = studioMode ? 256_000 : 96_000;
    sender.setParameters(params).catch(() => {});
  }
}

async function answer(sdp, acceptedServers, trickle = false) {
  closePeer();
  if (timing) {
    timing.offer = performance.now();
    delete timing.answer;
    delete timing.connected;
    delete timing.audio;
  }
  report("offer");
  const sock = ws;
  const conn = (pc = new RTCPeerConnection({
    iceServers: acceptedServers ?? servers,
    bundlePolicy: "max-bundle",
    rtcpMuxPolicy: "require",
  }));
  // Local routes found so far; no `udp` at all means the browser blocks it.
  const seen = (conn.relaySeen = { udp: 0, tcp: 0, host: 0, srflx: 0, relay: 0, stunErrors: 0 });
  conn.onicecandidateerror = (e) => {
    seen.stunErrors++;
    seen.stunError = `${e.errorCode} ${e.errorText ?? ""} ${e.url ?? ""}`;
  };
  const send = (msg) => {
    if (conn === pc && sock === ws && sock?.readyState === WebSocket.OPEN) sock.send(JSON.stringify(msg));
  };
  const ufrag = /^a=ice-ufrag:(.+)$/m.exec(sdp)?.[1].trim();
  conn.relayUfrag = ufrag;
  const hasRelay = (acceptedServers ?? servers).some((s) => [s.urls].flat().some((url) => /^turns?:/.test(url)));
  let answerSent = false, gathered;
  const candidates = [];
  const usable = new Promise((done) => { gathered = done; });
  conn.onicecandidate = ({ candidate }) => {
    if (conn !== pc) return;
    if (candidate?.candidate) {
      const proto = candidate.candidate.split(" ")[2]?.toLowerCase();
      if (proto in seen) seen[proto]++;
      if (candidate.type in seen) seen[candidate.type]++;
    }
    if (!candidate || (!hasRelay && candidate.type === "srflx")) gathered();
    if (trickle && candidate) {
      const msg = { t: "candidate", candidate: candidate.candidate, ufrag };
      if (answerSent) send(msg); else candidates.push(msg);
    }
  };
  conn.onicegatheringstatechange = () => {
    if (conn !== pc || conn.iceGatheringState !== "complete") return;
    if (timing) timing.ice = performance.now();
    report("gathered");
    gathered();
  };
  conn.ontrack = ({ track, streams, receiver }) => {
    if (conn !== pc) return;
    applyReceiverJitter(receiver);
    const stream = streams[0] ?? new MediaStream([track]);
    // relay-slot-<n>: one person (sources hosts); anything else: the host's mix.
    const slot = /^relay-slot-(\d+)$/.exec(stream.id ?? "")?.[1];
    try {
      const audio = attach(slot ? +slot : "room", stream);
      Promise.all([audio.play(), ctx.resume()]).then(() => {
        if (!on || conn !== pc) return;
        conn.relayAudioReady = true;
        if (conn.connectionState === "connected") {
          clearTimeout(deadline);
          status("Live", "ok");
        }
      }).catch(() => {
        if (on && conn === pc) {
          fail("Audio blocked", "Allow audio playback in your browser, then press Listen to retry.");
        }
      });
    } catch {
      if (on && conn === pc) {
        fail("Audio unavailable", "Check your browser audio settings or try another browser, then press Listen to retry.");
      }
    }
  };
  conn.onconnectionstatechange = () => {
    if (conn !== pc) return;
    clearTimeout(conn.relayRetry);
    const s = conn.connectionState;
    report("state");
    if (s === "connected") {
      tries = 0;
      conn.relayWasLive = true;
      if (timing) timing.connected = performance.now();
      if (conn.relayAudioReady) {
        clearTimeout(deadline);
        status("Live", "ok");
      } else {
        status("Starting audio", "warn");
        waitFor(15_000, "Audio did not start", "Check your browser audio settings, then press Listen to retry.");
      }
    }
    else if (s === "failed") {
      if (conn.relayWasLive) {
        report("ice-failed-retry");
        closePeer();
        status("Reconnecting", "warn");
        if (ws?.readyState === WebSocket.OPEN) requestOffer(ws); else connect();
      } else {
        fail("Connection failed", "Check browser privacy settings, VPN, firewall, or network, then press Listen to retry.");
      }
    }
    else if (s === "disconnected") {
      status("Reconnecting", "warn");
      conn.relayRetry = setTimeout(() => {
        if (!on || conn !== pc || conn.connectionState !== "disconnected") return;
        closePeer();
        if (ws?.readyState === WebSocket.OPEN) requestOffer(ws); else connect();
      }, 8_000);
    }
  };
  // Hosts up to 0.8.2 garble Opus voice modes. Without in-band FEC and at 96 kbps
  // the browser stays in the music mode they decode well; RED still covers loss.
  const music = sdp.replace(/useinbandfec=1/g, "useinbandfec=0");
  await (conn.relayRemote = conn.setRemoteDescription({ type: "offer", sdp: music }));
  if (conn !== pc || sock !== ws) return;
  const t = conn.getTransceivers()[0];
  canTalk = /a=sendrecv/.test(sdp);
  if (t && canTalk) {
    t.direction = "sendrecv"; // sends nothing until a mic track is set
    if (mic) t.sender.replaceTrack(mic.getAudioTracks()[0]);
  }
  if (!canTalk && mic) talk(false);
  micButton();
  const local = await conn.createAnswer();
  if (conn !== pc || sock !== ws) return;
  local.sdp = stereoAnswer(local.sdp);
  await conn.setLocalDescription(local);
  // New hosts can start ICE immediately; discoveries follow over the same socket.
  // Legacy hosts get a gathered answer as soon as a public route is available.
  if (!trickle && conn.iceGatheringState !== "complete") {
    const timeout = setTimeout(gathered, 5000);
    await usable;
    clearTimeout(timeout);
  }
  if (conn !== pc || sock !== ws) return;
  send({ t: "answer", sdp: conn.localDescription.sdp });
  if (timing) timing.answer = performance.now();
  answerSent = true;
  for (const candidate of candidates) send(candidate);
  applyMicBitrate(t?.sender);
}

// opus/48000/2 declares codec capability; Chromium still defaults its receive
// pipeline to mono unless the local answer explicitly requests stereo.
// In Studio mode, also advertise sprop-stereo, 510 kbps cap, 10 ms ptime, and strip usedtx.
function stereoAnswer(sdp) {
  const opus = [...sdp.matchAll(/^a=rtpmap:(\d+) opus\/48000\/2\r?$/gmi)].map((m) => m[1]);
  for (const pt of opus) {
    const line = new RegExp(`^a=fmtp:${pt} ([^\\r\\n]*)`, "m");
    const extra = studioMode
      ? ["stereo=1", "sprop-stereo=1", "maxaveragebitrate=510000", "minptime=10", "ptime=10"]
      : ["stereo=1"];
    if (line.test(sdp)) {
      sdp = sdp.replace(line, (_, params) => {
        const drop = studioMode
          ? /^(stereo|sprop-stereo|usedtx|ptime|minptime|maxaveragebitrate)=/
          : /^stereo=/;
        const kept = params.split(";").map((p) => p.trim()).filter((p) => p && !drop.test(p));
        return `a=fmtp:${pt} ${[...kept, ...extra].join(";")}`;
      });
    } else {
      sdp = sdp.replace(new RegExp(`(^a=rtpmap:${pt} [^\\r\\n]*)(\\r?\\n|$)`, "m"),
        `$1\r\na=fmtp:${pt} ${extra.join(";")}$2`);
    }
  }
  return sdp;
}

async function candidate({ candidate, ufrag }) {
  const conn = pc;
  if (!conn || conn.relayUfrag !== ufrag) return;
  await conn.relayRemote;
  if (conn !== pc) return;
  await conn.addIceCandidate({ candidate, sdpMid: conn.getTransceivers()[0]?.mid ?? "0" }).catch(() => {});
}

// ---- Meters (0 Hz when idle!) ---------------------------------------------
const buf = new Float32Array(1024);
function peakOf(analyser) {
  if (!analyser) return 0;
  analyser.getFloatTimeDomainData(buf);
  let p = 0;
  for (const x of buf) p = Math.max(p, Math.abs(x));
  return p;
}
// Demo levels: phrases with gaps, different per strip.
const simulate = (key, t) => {
  const k = typeof key === "number" ? key : 0, phrase = Math.sin(t / 900 + k * 2.1);
  return phrase < -0.2 ? 0 : (0.12 + 0.2 * Math.sin(t / (180 + k * 37)) ** 2 + Math.random() * 0.2) * (k === 4 ? 0.6 : 1);
};
// One meter lane: its element plus peak and hold state.
const lanes = (el) => [...el.querySelectorAll(".ch")].map((ch) => ({ ch, peak: 0, hold: DB_MIN, held: 0 }));
function meter(lane, peak, now, dt) {
  lane.peak = Math.max(peak, lane.peak * 0.93);
  const db = toDb(lane.peak);
  if (db >= lane.hold || now - lane.held > 1500) {
    lane.hold = Math.max(db, lane.hold - 20 * dt, DB_MIN);
    if (db >= lane.hold) lane.held = now;
  }
  const lv = frac(db);
  lane.ch.style.setProperty("--lv", lv.toFixed(3));
  lane.ch.style.setProperty("--hold", frac(lane.hold).toFixed(3));
  return lv;
}
let masterLanes, last = 0, rot = 0, rafId = 0;
function draw(now) {
  rafId = 0;
  if (!on && !demo) return;
  rafId = requestAnimationFrame(draw);
  const dt = Math.min(0.1, (now - last) / 1000);
  last = now;
  const sum = [0, 0];
  for (const [key, s] of strips) {
    const levels = tracks.get(key)?.level;
    const lv = Math.max(...s.lanes.map((lane, i) => {
      const peak = demo ? simulate(key, now) * (i ? 0.9 + Math.random() * 0.1 : 1) : peakOf(levels?.[i]);
      if (demo && !s.off) sum[i] += peak * lin(s.pref.db);
      return meter(lane, peak, now, dt);
    }));
    const av = s.el.querySelector(".av");
    av.style.setProperty("--lv", s.off ? 0 : lv.toFixed(3));
    if (!s.off && lv > 0.8 && now - s.turned > 700) {
      s.turned = now;
      av.style.setProperty("--turn", ++s.turn);
    }
  }
  masterLanes ??= lanes($("master"));
  const lv = Math.max(...masterLanes.map((lane, i) =>
    meter(lane, demo ? Math.min(1, sum[i]) : peakOf(masterLevel?.[i]), now, dt)));
  const heard = muteAll ? 0 : lv;
  rot += heard * 1.4;
  $("lamp").style.setProperty("--lv", heard.toFixed(3));
  $("lamp").style.setProperty("--rot", rot.toFixed(1));
  if (micLevel || demoMic) {
    const level = demo ? Math.random() * 0.6 : Math.min(1, Math.max(0, toDb(peakOf(micLevel)) / 60 + 1));
    $("mic").style.setProperty("--lvl", level.toFixed(3));
  }
}
function startMeterLoop() {
  if (!rafId && typeof requestAnimationFrame === "function") rafId = requestAnimationFrame(draw);
}
function stopMeterLoop() {
  if (rafId && typeof cancelAnimationFrame === "function") cancelAnimationFrame(rafId);
  rafId = 0;
}

function stop() {
  setOn(false);
  clearTimeout(retry);
  clearTimeout(deadline);
  const sock = ws;
  ws = undefined;
  clearPongTimer(sock);
  sock?.close(1000, "stop");
  closePeer();
  talk(false);
  roster({ peers: [] });
  status("");
  detail();
}

$("form").onsubmit = (e) => {
  e.preventDefault();
  const want = slug($("room").value);
  if (want !== room) {
    if (!want) return $("room").focus();
    if (on) stop();
    room = want;
    $("room").value = room;
    history.pushState(null, "", `/${room}`);
    document.documentElement.classList.remove("home");
    settings(false);
    loadPrefs();
  }
  if (demo) return demoRoom(!on);
  if (on) return stop();
  if (!room) return $("room").focus();
  detail();
  if (typeof window.RTCPeerConnection !== "function") {
    fail("WebRTC unavailable", "Enable WebRTC in your browser settings or try another browser, then press Listen to retry.");
    $("rtc-help").hidden = false;
    return;
  }
  try {
    new RTCPeerConnection().close();
  } catch {
    fail("WebRTC unavailable", "Your browser could not start WebRTC. Check your browser settings or try another browser, then press Listen to retry.");
    $("rtc-help").hidden = false;
    return;
  }
  // Inside the click: unlock audio before any await.
  try {
    ctx ??= new AudioContext({ latencyHint: "interactive" });
    ctx.resume().catch(() => {});
    out.play().catch(() => {});
  } catch {
    return fail("Audio unavailable", "Check your browser audio settings or try another browser, then press Listen to retry.");
  }
  tries = 0;
  setOn(true);
  status("Connecting");
  connect();
};

// Talk. The browser asks for the mic (and lets you pick one) on the first
// press; after that the menu below switches inputs.
function micButton(state = "") {
  const b = $("mic"), live = !!mic;
  for (const name of ["asking", "denied"]) b.classList.toggle(name, state === name);
  b.disabled = on && !canTalk;
  b.setAttribute("aria-pressed", String(live));
  b.style.setProperty("--lvl", 0);
  b.title = !canTalk && on ? "This room's RELAY can't hear browsers yet. It needs an update."
    : state === "denied" ? "Mic blocked. Allow it in the address bar, then press again."
    : live ? "Talking: the room hears your mic. Press to stop."
    : "Talk: send your mic to the room";
  b.setAttribute("aria-label", b.title);
  $("input").hidden = !live || $("device").options.length < 2;
}

async function openMic(deviceId) {
  const request = ++micRequest;
  ctx ??= new AudioContext({ latencyHint: "interactive" });
  let stream;
  try {
    stream = await navigator.mediaDevices.getUserMedia({
      audio: studioMode
        ? {
            deviceId: deviceId ? { exact: deviceId } : undefined,
            channelCount: 2,
            sampleRate: 48_000,
            echoCancellation: false,
            noiseSuppression: false,
            autoGainControl: false,
          }
        : {
            deviceId: deviceId ? { exact: deviceId } : undefined,
            channelCount: 1,
            echoCancellation: true,
            noiseSuppression: true,
            autoGainControl: true,
          },
    });
  } catch (error) {
    if (on && request === micRequest) throw error;
    return;
  }
  if (!on || request !== micRequest) {
    stream.getTracks().forEach((t) => t.stop());
    return;
  }
  mic?.getTracks().forEach((t) => t.stop());
  mic = stream;
  const track = stream.getAudioTracks()[0];
  const sender = pc?.getTransceivers()[0]?.sender;
  await sender?.replaceTrack(track).catch(() => {});
  applyMicBitrate(sender);
  if (!on || request !== micRequest) {
    if (sender && sender === pc?.getTransceivers()[0]?.sender) {
      sender.replaceTrack(mic?.getAudioTracks()[0] ?? null).catch(() => {});
    }
    return;
  }
  micLevel = ctx.createAnalyser();
  micLevel.fftSize = 1024;
  ctx.createMediaStreamSource(stream).connect(micLevel);
  // Labels only show once permission is granted.
  const inputs = (await navigator.mediaDevices.enumerateDevices()).filter((d) => d.kind === "audioinput");
  if (!on || request !== micRequest) return;
  $("device").replaceChildren(...inputs.map((d, i) => new Option(d.label || `Microphone ${i + 1}`, d.deviceId)));
  $("device").value = track.getSettings().deviceId ?? "";
  micButton();
}

function talk(want) {
  if (!want) {
    micRequest++;
    mic?.getTracks().forEach((t) => t.stop());
    mic = micLevel = undefined;
    pc?.getTransceivers()[0]?.sender.replaceTrack(null).catch(() => {});
    return micButton();
  }
  micButton("asking");
  const pending = openMic($("device").value || undefined), request = micRequest;
  pending.catch((e) => {
    if (on && request === micRequest) micButton(e.name === "NotAllowedError" ? "denied" : "");
  });
}

$("mic").onclick = () => {
  if (demo) {
    demoMic = !demoMic;
    $("mic").setAttribute("aria-pressed", String(demoMic));
    return $("mic").style.setProperty("--lvl", 0);
  }
  if (mic) return talk(false);
  if (!on) $("form").requestSubmit(); // talking implies listening
  if (on) talk(true);
};
$("device").onchange = () => mic && openMic($("device").value).catch(() => {});

$("eye").onclick = () => {
  const show = $("pw").type === "password";
  $("pw").type = show ? "text" : "password";
  $("eye").setAttribute("aria-pressed", String(show));
  $("eye").setAttribute("aria-label", show ? "Hide password" : "Show password");
  $("slash").textContent = show ? "visibility_off" : "visibility";
};
$("pw").oninput = () => { $("locked").hidden = !$("pw").value; };

// Password, name and microphone: open on the home page and after a wrong password.
function settings(open) {
  $("settings").hidden = !open;
  $("tune").setAttribute("aria-expanded", String(open));
}
$("tune").onclick = () => settings($("settings").hidden);

// Invite: the link (split button's leading half, and the toolbar), plus a menu.
const link = () => `${location.origin}/${slug($("room").value)}`;
async function copy(text, button) {
  await navigator.clipboard.writeText(text).catch(() => {});
  const icon = button.querySelector(".ms"), was = icon.textContent;
  icon.textContent = "check";
  setTimeout(() => { icon.textContent = was; }, 1500);
}
function menu(open) {
  $("menu").hidden = !open;
  $("more").setAttribute("aria-expanded", String(open));
  if (open) {
    $("copy-pw").hidden = !$("pw").value;
    $("share").hidden = typeof navigator.share !== "function";
    $("menu").querySelector("button:not([hidden])")?.focus();
  }
}
$("copy").onclick = () => copy(link(), $("copy"));
$("more").onclick = (e) => { e.stopPropagation(); menu($("menu").hidden); };
$("copy-pw").onclick = () => { copy($("pw").value, $("copy-pw")); menu(false); };
$("share").onclick = () => { navigator.share({ title: `RELAY: ${room}`, url: link() }).catch(() => {}); menu(false); };
document.addEventListener("click", (e) => { if (!$("menu").hidden && !$("menu").contains(e.target)) menu(false); });
document.addEventListener("keydown", (e) => { if (e.key === "Escape" && !$("menu").hidden) { menu(false); $("more").focus(); } });

setInterval(() => {
  const sock = ws;
  if (sock?.readyState !== 1) return;
  if (!sock.relayPongTimer) {
    sock.relayPongTimer = setTimeout(() => {
      if (sock === ws && sock.readyState === 1) {
        report("pong-timeout");
        sock.close(4002, "pong-timeout");
      }
    }, 15_000);
  }
  sock.send("ping");
}, 30_000);
// Incoming bitrate (all tracks) and route: the host adapts bitrate to the slowest listener's line.
let rxBytes = 0;
setInterval(async () => {
  if (demo || !on) return;
  const report = await pc?.getStats().catch(() => undefined);
  let bytes = 0, route = "";
  report?.forEach((r) => {
    if (r.type === "inbound-rtp" && r.kind === "audio") bytes += r.bytesReceived;
    if (r.type === "transport") {
      const pair = report.get(r.selectedCandidatePairId);
      const loc = report.get(pair?.localCandidateId)?.candidateType;
      const rem = report.get(pair?.remoteCandidateId)?.candidateType;
      route = loc === "relay" || rem === "relay" ? "relay" : (rem ?? loc ?? "");
    }
  });
  const kbps = Math.round(((bytes - rxBytes) * 8) / 1000);
  rxBytes = bytes;
  $("kbps").textContent = pc && kbps > 0 ? `${kbps} kbps` : "";
  $("kbps").hidden = !$("kbps").textContent;
  if (pc) $("route").textContent = route === "relay" ? "Relayed" : "Direct";
}, 1000);

// ?demo: a host, two plugins and a talking listener, with simulated levels.
function demoRoom(want) {
  setOn(want);
  if (!want) { slotPeer = undefined; roster({ peers: [] }); return status(""); }
  room ||= "demo-session";
  $("room").value = room;
  document.documentElement.classList.remove("home");
  loadPrefs();
  status("Live", "ok");
  $("kbps").textContent = "256 kbps";
  $("kbps").hidden = false;
  $("route").textContent = "Direct";
  slotPeer = new Map([[1, 0], [2, 2], [3, 3], [4, 5]]);
  roster({ you: 6, peers: [{ id: 0, kind: "host" }, { id: 2, kind: "plugin" }, { id: 3, kind: "plugin" },
    { id: 5, kind: "web", name: "Maya" }, { id: 6, kind: "web", name: $("name").value || "Sam" }, { id: 7, kind: "web", name: "Theo" }] });
}

if (!room && !demo) {
  $("label").textContent = "Join";
  settings(true);
  if (window.self === window.top) $("room").focus();
}
micButton();
if (demo) demoRoom(true);
