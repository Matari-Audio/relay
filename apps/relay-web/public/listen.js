// RELAY listen page. Signaling per docs/protocol.md; audio is P2P WebRTC.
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
const elapsed = (at) => at == null || !timing ? null : Math.round(at - timing.start);
out.onplaying = () => { if (timing && pc?.connectionState === "connected") timing.audio ??= performance.now(); };

// Local diagnostics only: no recurring telemetry or media is sent to Cloudflare.
window.relayDiagnostics = async () => {
  const conn = pc, report = await conn?.getStats();
  const stats = report ? [...report.values()] : [];
  const transport = stats.find((s) => s.type === "transport");
  const pair = report?.get(transport?.selectedCandidatePairId)
    ?? stats.find((s) => s.type === "candidate-pair" && s.nominated && s.state === "succeeded");
  const audio = stats.find((s) => s.type === "inbound-rtp" && s.kind === "audio");
  const ms = (seconds) => seconds == null ? null : Math.round(seconds * 1000);
  return {
    state: conn?.connectionState ?? "idle",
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
// Talk: the mic stream while on, its level meter, and whether this room's
// plugin can hear browsers (older RELAYs offer a send-only track).
let mic, micLevel, canTalk = true, micRequest = 0, demoMic = false;

// ---- Your mix -------------------------------------------------------------
// Every fader and meter shares one dB scale; the bottom stop is off.
const DB_MIN = -60, DB_MAX = 12;
const frac = (db) => Math.min(1, Math.max(0, (db - DB_MIN) / (DB_MAX - DB_MIN)));
const lin = (db) => (db <= DB_MIN ? 0 : 10 ** (db / 20));
const fmt = (db) => (db <= DB_MIN ? "−∞" : `${db > 0 ? "+" : ""}${db.toFixed(1)}`.replace("-", "−"));
const toDb = (peak) => 20 * Math.log10(peak || 1e-9);

// Audio: each track → analyser (pre-fader) and its gain → bus → master → speakers.
// tracks: "room" (m-line 0, the host's mix) or a slot number (one person each).
let bus, master, masterLevel;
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
  $("master").classList.toggle("off", muteAll);
  mixGains();
};

// Shape says what a source is: the host's DAW is the house the session lives in, plugins are
// nine-lobed like a knob, listeners are four-leaf, the host mix is a burst. Muted is a plain circle.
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
  master?.gain.setTargetAtTime(muteAll ? 0 : lin(+vol.value), ctx.currentTime, 0.02);
}

// Play through Web Audio so faders work everywhere (iOS ignores <audio>.volume).
// Each remote stream keeps a muted element: Chrome only feeds a remote stream
// to Web Audio while an element holds it.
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
  $("label").textContent = v ? "Stop" : "Listen";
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

function connect() {
  clearTimeout(retry);
  timing = { start: performance.now() };
  let sock;
  try {
    sock = new WebSocket(`${location.protocol === "https:" ? "wss" : "ws"}://${signal}/${room}/peer`);
  } catch {
    return fail("Could not connect", "Check your connection and press Listen to retry.");
  }
  ws = sock;
  waitFor(15_000, "Connection timed out", "Check your connection and press Listen to retry.");
  sock.relayPong = Date.now();
  sock.onopen = () => { if (sock === ws) { sock.relayPong = Date.now(); timing.socket = performance.now(); } };
  sock.onmessage = ({ data }) => {
    if (sock !== ws) return;
    sock.relayPong = Date.now();
    if (!on || data === "pong") return;
    let m;
    try { m = JSON.parse(data); } catch {
      return fail("Connection error", "The server sent an invalid response. Press Listen to retry.");
    }
    if (m.t === "ice") { servers = m.servers; requestOffer(sock); }
    else if (m.t === "host") requestOffer(sock);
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
      closePeer();
      status("Waiting for host", "warn");
    }
    else if (m.code === "denied") {
      fail("Wrong password", "Check the password and press Listen to retry.");
      settings(true);
      $("pw").focus();
    }
    else if (m.code === "full") fail("Room is full", "Try again when a place is available.");
  };
  sock.onclose = () => {
    if (!on || sock !== ws) return;
    clearTimeout(deadline);
    closePeer();
    if (tries++ >= 3) return fail("Could not connect", "Check your connection and press Listen to retry.");
    const wait = Math.min(30_000, 1000 * 2 ** (tries - 1)) * (0.5 + Math.random() / 2);
    status("Reconnecting", "warn");
    retry = setTimeout(connect, wait);
  };
}

async function answer(sdp, acceptedServers, trickle = false) {
  closePeer();
  if (timing) {
    timing.offer = performance.now();
    delete timing.answer;
    delete timing.connected;
    delete timing.audio;
  }
  const sock = ws;
  const conn = (pc = new RTCPeerConnection({ iceServers: acceptedServers ?? servers }));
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
    if (!candidate || (!hasRelay && candidate.type === "srflx")) gathered();
    if (trickle && candidate) {
      const msg = { t: "candidate", candidate: candidate.candidate, ufrag };
      if (answerSent) send(msg); else candidates.push(msg);
    }
  };
  conn.onicegatheringstatechange = () => {
    if (conn !== pc || conn.iceGatheringState !== "complete") return;
    if (timing) timing.ice = performance.now();
    gathered();
  };
  conn.ontrack = ({ track, streams, receiver }) => {
    if (conn !== pc || sock !== ws) return;
    // Low-latency jitter floor (30 ms) avoids NetEQ thrashing on routine WiFi jitter.
    // playoutDelayHint is in seconds; RTCRtpReceiver.jitterBufferTarget is in milliseconds.
    if ("playoutDelayHint" in receiver) receiver.playoutDelayHint = 0.03;
    if ("jitterBufferTarget" in receiver) receiver.jitterBufferTarget = 30;
    const stream = streams[0] ?? new MediaStream([track]);
    // relay-slot-<n>: one person (sources hosts); anything else: the host's mix.
    const slot = /^relay-slot-(\d+)$/.exec(stream.id ?? "")?.[1];
    try {
      const audio = attach(slot ? +slot : "room", stream);
      Promise.all([audio.play(), ctx.resume()]).then(() => {
        if (!on || conn !== pc || sock !== ws) return;
        conn.relayAudioReady = true;
        if (conn.connectionState === "connected") {
          clearTimeout(deadline);
          status("Live", "ok");
        }
      }).catch(() => {
        if (on && conn === pc && sock === ws) {
          fail("Audio blocked", "Allow audio playback in your browser, then press Listen to retry.");
        }
      });
    } catch {
      if (on && conn === pc && sock === ws) {
        fail("Audio unavailable", "Check your browser audio settings or try another browser, then press Listen to retry.");
      }
    }
  };
  conn.onconnectionstatechange = () => {
    if (conn !== pc) return;
    clearTimeout(conn.relayRetry);
    const s = conn.connectionState;
    if (s === "connected") {
      tries = 0;
      if (timing) timing.connected = performance.now();
      if (conn.relayAudioReady) {
        clearTimeout(deadline);
        status("Live", "ok");
      } else {
        status("Starting audio", "warn");
        waitFor(15_000, "Audio did not start", "Check your browser audio settings, then press Listen to retry.");
      }
    }
    else if (s === "failed") fail("Connection failed", "Check browser privacy settings, VPN, firewall, or network, then press Listen to retry.");
    else if (s === "disconnected") {
      status("Reconnecting", "warn");
      conn.relayRetry = setTimeout(() => {
        if (!on || conn !== pc || conn.connectionState !== "disconnected") return;
        if (sock.readyState === WebSocket.OPEN) requestOffer(sock); else connect();
      }, 3000);
    }
  };
  await (conn.relayRemote = conn.setRemoteDescription({ type: "offer", sdp }));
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
  // Voice needs far less than music: cap the mic at 32 kbps.
  const sender = t?.sender, params = sender?.getParameters();
  if (params?.encodings?.length) {
    params.encodings[0].maxBitrate = 32_000;
    sender.setParameters(params).catch(() => {});
  }
}

// opus/48000/2 declares codec capability; Chromium still defaults its
// receive pipeline to mono unless the local answer explicitly requests stereo.
function stereoAnswer(sdp) {
  const opus = [...sdp.matchAll(/^a=rtpmap:(\d+) opus\/48000\/2\r?$/gmi)].map((m) => m[1]);
  for (const pt of opus) {
    const line = new RegExp(`^a=fmtp:${pt} ([^\\r\\n]*)`, "m");
    if (line.test(sdp)) {
      sdp = sdp.replace(line, (_, params) => {
        const kept = params.split(";").map((p) => p.trim()).filter((p) => !/^stereo=/.test(p));
        return `a=fmtp:${pt} ${[...kept, "stereo=1"].join(";")}`;
      });
    } else {
      sdp = sdp.replace(new RegExp(`(^a=rtpmap:${pt} [^\\r\\n]*)(\\r?\\n|$)`, "m"),
        `$1\r\na=fmtp:${pt} stereo=1$2`);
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

// Meters: pre-fader peak per strip, so the level above a lowered fader shows
// dimmed. Fast attack, ~0.5 s release; peak hold 1.5 s, then falls 20 dB/s.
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
let masterLanes, last = 0, rot = 0;
function draw(now) {
  requestAnimationFrame(draw);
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
    // A burst of sound turns the avatar's shape an eighth.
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
requestAnimationFrame(draw);

function stop() {
  setOn(false);
  clearTimeout(retry);
  clearTimeout(deadline);
  const sock = ws;
  ws = undefined;
  sock?.close();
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
      audio: { deviceId: deviceId ? { exact: deviceId } : undefined, channelCount: 1,
        echoCancellation: true, noiseSuppression: true, autoGainControl: true },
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
  if (ws?.readyState !== 1) return;
  if (ws.relayPong && Date.now() - ws.relayPong > 45_000) {
    ws.close();
    return;
  }
  ws.send("ping");
}, 30_000);
// Incoming bitrate (all tracks) and route: the host adapts bitrate to the slowest listener's line.
let rxBytes = 0;
setInterval(async () => {
  if (demo) return;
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
