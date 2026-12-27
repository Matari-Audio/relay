import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = readFileSync(process.env.LISTEN_SOURCE ?? new URL("../public/listen.js", import.meta.url), "utf8")
  .replace(/^import .*;$/m, "");
const offer = { t: "offer", sdp: "v=0\r\na=ice-ufrag:host\r\na=sendrecv\r\n", trickle: true };
const flush = () => new Promise((resolve) => setImmediate(resolve));

function browser({ brave = false, webRtc = true, constructorThrows = false, rejectOffer = false, rejectPlayback = false, embedded = false, pathname = "/test-room", stats = null } = {}) {
  const elements = new Map(), sockets = [], peers = [], timers = new Map(), intervals = [], micRequests = [];
  const reports = [];
  let now = 0, nextTimer = 0;
  const element = (id) => {
    if (!elements.has(id)) {
      const attributes = new Map();
      elements.set(id, {
      value: id === "vol" ? "0" : "", min: -60, options: [], textContent: "", hidden: false,
      style: { setProperty() {} }, classList: { toggle() {}, remove() {} },
      setAttribute(key, value) { attributes.set(key, value); },
      getAttribute(key) { return attributes.get(key); },
      focus() { this.focused = true; }, replaceChildren() {}, appendChild() { return element(`${id}+`); }, append() {},
      querySelector: (sel) => element(`${id}>${sel}`), querySelectorAll: () => [], contains: () => false,
      content: { firstElementChild: { cloneNode: () => element("strip") } },
      play: () => rejectPlayback ? Promise.reject(Error("playback blocked")) : Promise.resolve(),
      });
    }
    return elements.get(id);
  };
  class Socket {
    static OPEN = 1;
    constructor() { this.readyState = 1; this.sent = []; sockets.push(this); }
    send(message) { this.sent.push(message === "ping" ? "ping" : JSON.parse(message)); }
    close(code, reason) { this.closeCode = code; this.closeReason = reason; this.readyState = 3; this.onclose?.({ code, reason }); }
    message(message) { this.onmessage({ data: JSON.stringify(message) }); }
    rawMessage(data) { this.onmessage({ data }); }
  }
  class Peer {
    constructor() {
      if (constructorThrows) throw Error("peer connection blocked");
      this.connectionState = "new"; this.iceGatheringState = "complete"; peers.push(this);
    }
    async setRemoteDescription(desc) {
      if (rejectOffer === "deferred") return new Promise((resolve, reject) => { this.rejectOffer = reject; });
      if (rejectOffer) throw Error("offer rejected");
      this.remoteDescription = desc;
    }
    getTransceivers() { return [{ sender: { getParameters: () => ({}), replaceTrack: async () => {} } }]; }
    async createAnswer() { return { type: "answer", sdp: "v=0\r\n" }; }
    async setLocalDescription(description) { this.localDescription = description; }
    async getStats() { return new Map((stats ? stats() : []).map((s, i) => [s.id ?? `s${i}`, s])); }
    close() { this.connectionState = "closed"; }
    state(state) { this.connectionState = state; this.onconnectionstatechange(); }
    track(receiver = { playoutDelayHint: null, jitterBufferTarget: null }) {
      this.lastReceiver = receiver;
      this.ontrack({ track: {}, streams: [{}], receiver });
      return receiver;
    }
  }
  const micConstraints = [], masterGains = [];
  let rafCalls = 0, cancelRafCalls = 0;
  const node = (isMaster = false) => ({
    connect() { return node(); },
    disconnect() {},
    gain: { setTargetAtTime(v) { if (isMaster) masterGains.push(v); } },
  });
  class Audio {
    constructor() { this.currentTime = 0; this.destination = {}; this._gains = 0; }
    resume() { return Promise.resolve(); }
    createMediaStreamSource() { return node(); }
    createGain() { return node(++this._gains === 2); }
    createChannelSplitter() { return node(); }
    createAnalyser() { return node(); }
  }
  const topWindow = {}, storage = {};
  const context = vm.createContext({
    document: { getElementById: element, createElement: () => element("created"), documentElement: { classList: { remove() {} } }, addEventListener() {} },
    window: { RTCPeerConnection: webRtc ? Peer : undefined, top: topWindow, self: embedded ? {} : topWindow }, localStorage: storage, location: { pathname, protocol: "https:", host: "relay.test" },
    performance: { now: () => now }, WebSocket: Socket, AudioContext: Audio,
    fetch: async (url, { body }) => { reports.push({ url, ...JSON.parse(body) }); },
    navigator: { ...(brave ? { brave: {} } : {}), mediaDevices: {
      getUserMedia: (opts) => { micConstraints.push(opts); return new Promise((resolve, reject) => micRequests.push({ resolve, reject })); },
      enumerateDevices: async () => [],
    } },
    RTCPeerConnection: webRtc ? Peer : undefined, slug: (s) => s, auth: async () => "credential",
    setTimeout: (fn, ms) => { const id = ++nextTimer; timers.set(id, { at: now + ms, fn }); return id; },
    clearTimeout: (id) => timers.delete(id),
    setInterval: (fn, ms) => { intervals.push({ fn, ms }); return intervals.length; },
    requestAnimationFrame: () => ++rafCalls,
    cancelAnimationFrame: () => { cancelRafCalls++; },
  });
  vm.runInContext(source, context);
  return {
    reports, elements, sockets, micRequests, micConstraints, masterGains, storage,
    get rafCalls() { return rafCalls; },
    get cancelRafCalls() { return cancelRafCalls; },
    get peers() { return peers.filter((peer) => peer.connectionState !== "closed"); },
    click: () => element("form").onsubmit({ preventDefault() {} }),
    status: () => element("status").textContent,
    tick(ms) { for (const i of intervals) if (i.ms === ms) i.fn(); },
    advance(ms) {
      const end = now + ms;
      for (;;) {
        const due = [...timers].filter(([, t]) => t.at <= end).sort((a, b) => a[1].at - b[1].at)[0];
        if (!due) break;
        now = due[1].at; timers.delete(due[0]); due[1].fn();
      }
      now = end;
    },
  };
}

test("embedding the home player preserves the host page's keyboard focus", () => {
  const embedded = browser({ embedded: true, pathname: "/" });
  assert.equal(embedded.elements.get("room").focused, undefined);
  assert.equal(embedded.elements.get("label").textContent, "Join");
  const standalone = browser({ pathname: "/" });
  assert.equal(standalone.elements.get("room").focused, true);
});

test("disabled WebRTC explains the failure before joining and allows another attempt", () => {
  const page = browser({ webRtc: false });
  page.click();
  assert.match(page.status(), /WebRTC unavailable/i);
  assert.equal(page.sockets.length, 0);
  assert.match(page.elements.get("detail").textContent, /browser/i);
  page.click();
  assert.match(page.status(), /WebRTC unavailable/i);
});

test("blocked peer connection construction is reported before signaling", () => {
  const page = browser({ constructorThrows: true });
  page.click();
  assert.match(page.status(), /WebRTC unavailable/i);
  assert.equal(page.sockets.length, 0);
});

test("connection and host response timeouts stop the spinner and allow retry", async () => {
  const page = browser();
  page.click();
  page.advance(15_001);
  assert.match(page.status(), /timed out/i);
  page.click();
  assert.equal(page.sockets.length, 2);
  page.sockets[1].message({ t: "ice", servers: [] });
  await flush();
  page.advance(20_001);
  assert.match(page.status(), /host did not respond/i);
});

test("a failed connection reports why, and Brave users are told which setting to change", async () => {
  for (const brave of [true, false]) {
    const page = browser({ brave });
    page.click();
    page.sockets[0].message({ t: "ice", servers: [] });
    await flush();
    page.sockets[0].message(offer);
    await flush();
    page.peers[0].state("failed");
    const last = page.reports.at(-1);
    assert.equal(last.url, "https://relay.test/test-room/diag");
    assert.equal(last.step, "fail");
    assert.equal(last.reason, "Connection failed");
    assert.equal(last.state, "failed", "reported before the peer is torn down");
    assert.equal(last.brave, brave);
    assert.equal(/brave:\/\//.test(page.elements.get("detail").textContent), brave);
  }
  const off = browser({ webRtc: false });
  off.click();
  assert.equal(off.reports.at(-1).reason, "WebRTC unavailable", "reported although no socket ever opened");
});

test("no host remains a distinct waiting state and a host can join later", async () => {
  const page = browser();
  page.click();
  const socket = page.sockets[0];
  socket.message({ t: "ice", servers: [] });
  await flush();
  socket.message({ code: "no-host" });
  page.advance(60_000);
  assert.match(page.status(), /waiting for host/i);
  socket.message({ t: "host" });
  await flush();
  assert.equal(socket.sent.filter((m) => m.t === "hello").length, 2);
  socket.message(offer);
  await flush();
  page.peers[0].state("connected");
  page.peers[0].track();
  await flush();
  assert.match(page.status(), /live/i);
});

test("failed negotiation reports an error and a subsequent attempt can connect", async () => {
  const page = browser({ rejectOffer: true });
  page.click();
  page.sockets[0].message({ t: "ice", servers: [] });
  await flush();
  page.sockets[0].message(offer);
  await flush();
  assert.match(page.status(), /connection failed/i);
  page.click();
  assert.equal(page.sockets.length, 2);
  assert.match(page.status(), /connecting/i);
});

test("peer connection timeout and playback rejection produce separate errors", async () => {
  const waiting = browser();
  waiting.click();
  waiting.sockets[0].message({ t: "ice", servers: [] });
  await flush();
  waiting.sockets[0].message(offer);
  await flush();
  waiting.advance(30_001);
  assert.match(waiting.status(), /timed out/i);
  const audio = browser({ rejectPlayback: true });
  audio.click();
  audio.sockets[0].message({ t: "ice", servers: [] });
  await flush();
  audio.sockets[0].message(offer);
  await flush();
  audio.peers[0].state("connected");
  audio.peers[0].track();
  await flush();
  assert.match(audio.status(), /audio blocked/i);
});


test("late failures from a stopped attempt do not disturb the retry", async () => {
  const page = browser({ rejectOffer: "deferred" });
  page.click();
  const oldSocket = page.sockets[0];
  oldSocket.message({ t: "ice", servers: [] });
  await flush();
  oldSocket.message(offer);
  const oldPeer = page.peers[0];
  page.click();
  page.click();
  oldPeer.rejectOffer(Error("late rejection"));
  oldSocket.message({ code: "denied" });
  oldPeer.state("failed");
  await flush();
  assert.match(page.status(), /connecting/i);
  assert.equal(page.sockets.length, 2);
});


test("late microphone grants from stopped or superseded attempts are released", async () => {
  const page = browser();
  const stream = () => {
    const track = { stopped: false, stop() { this.stopped = true; }, getSettings: () => ({}) };
    return { track, getTracks: () => [track], getAudioTracks: () => [track] };
  };
  page.click();
  page.elements.get("mic").onclick();
  page.click();
  page.click();
  page.elements.get("mic").onclick();
  assert.equal(page.micRequests.length, 2);
  const stale = stream(), current = stream();
  page.micRequests[0].resolve(stale);
  await flush();
  assert.equal(stale.track.stopped, true, "a stopped attempt releases its microphone");
  assert.equal(page.elements.get("mic").getAttribute("aria-pressed"), "false");
  page.micRequests[1].resolve(current);
  await flush();
  assert.equal(current.track.stopped, false, "the current attempt keeps its microphone");
  page.click();
  assert.equal(current.track.stopped, true, "stopping releases the current microphone");
});

test("the latest overlapping microphone request wins", async () => {
  const page = browser();
  const stream = () => {
    const track = { stopped: false, stop() { this.stopped = true; }, getSettings: () => ({}) };
    return { track, getTracks: () => [track], getAudioTracks: () => [track] };
  };
  page.click();
  page.elements.get("mic").onclick();
  page.elements.get("mic").onclick();
  assert.equal(page.micRequests.length, 2);
  const stale = stream(), current = stream();
  page.micRequests[1].resolve(current);
  await flush();
  page.micRequests[0].resolve(stale);
  await flush();
  assert.equal(stale.track.stopped, true);
  assert.equal(current.track.stopped, false);
  assert.equal(page.elements.get("mic").getAttribute("aria-pressed"), "true");
  page.click();
  assert.equal(current.track.stopped, true);
});

test("asks for per-person sources and keeps each person's mute per room", async () => {
  const page = browser();
  page.click();
  const socket = page.sockets[0];
  socket.message({ t: "ice", servers: [] });
  await flush();
  assert.equal(socket.sent.find((m) => m.t === "hello").mix, "sources");
  socket.message(offer);
  await flush();
  socket.message({ t: "roster", you: 4, peers: [{ id: 0, kind: "host" }, { id: 4, kind: "web", name: "Me" }] });
  socket.message({ t: "sources", slots: [{ slot: 1, peer: 0 }] });
  page.elements.get("strip>.mute").onclick();
  assert.equal(JSON.parse(page.storage["mix:test-room"]).Host.mute, true);
  assert.equal(page.elements.get("count").textContent, "2 in room");
});

test("sets 30 ms jitter buffer units (0.03 s playoutDelayHint, 30 ms jitterBufferTarget)", async () => {
  const page = browser();
  page.click();
  const socket = page.sockets[0];
  socket.message({ t: "ice", servers: [] });
  await flush();
  socket.message(offer);
  await flush();
  const receiver = page.peers[0].track();
  assert.equal(receiver.playoutDelayHint, 0.03);
  assert.equal(receiver.jitterBufferTarget, 30);
});

test("studio mode lowers jitter target to 15 ms and disables AEC/NS/AGC for stereo music", async () => {
  const page = browser();
  page.elements.get("studio").onclick();
  assert.equal(page.storage.studioMode, "1");
  page.click();
  const socket = page.sockets[0];
  socket.message({ t: "ice", servers: [] });
  await flush();
  socket.message(offer);
  await flush();
  const receiver = page.peers[0].track();
  assert.equal(receiver.playoutDelayHint, 0.015);
  assert.equal(receiver.jitterBufferTarget, 15);
  page.elements.get("mic").onclick();
  assert.equal(page.micConstraints[0].audio.channelCount, 2);
  assert.equal(page.micConstraints[0].audio.echoCancellation, false);
  assert.equal(page.micConstraints[0].audio.noiseSuppression, false);
  assert.equal(page.micConstraints[0].audio.autoGainControl, false);
});

test("browser websocket keeps reconnecting past 3 drops without permanent surrender", async () => {
  const page = browser();
  page.click();
  for (let i = 0; i < 5; i++) {
    const before = page.sockets.length;
    page.sockets.at(-1).close();
    // Advance in small steps until the jittered backoff reconnects without
    // overshooting the fresh socket's 15 s connect deadline.
    for (let t = 0; t < 20 && page.sockets.length === before; t++) page.advance(1_000);
    assert.equal(page.sockets.length, before + 1, `reconnect #${i + 1} opened`);
  }
  assert.equal(page.sockets.length, 6, "keeps reconnecting indefinitely");
  assert.match(page.status(), /reconnecting|connecting/i);
});

test("direct <audio> output preserves AEC3 at <=0 dB and falls back to Web Audio when boosted >0 dB", async () => {
  const page = browser();
  page.click();
  const socket = page.sockets[0];
  socket.message({ t: "ice", servers: [] });
  await flush();
  socket.message(offer);
  await flush();
  page.peers[0].track();
  // Default 0 dB Voice mode: unmuted native <audio> element, Web Audio master = 0.
  assert.equal(page.elements.get("out").muted, false);
  assert.equal(page.masterGains.at(-1), 0);
  // Boost strip to +6 dB: switches to Web Audio so neither output goes silent!
  const stripInput = page.elements.get("strip>input");
  stripInput.value = "6";
  stripInput.oninput();
  assert.equal(page.elements.get("out").muted, true);
  assert.equal(page.masterGains.at(-1), 1);
  // Studio mode also routes through Web Audio.
  stripInput.value = "0";
  stripInput.oninput();
  assert.equal(page.elements.get("out").muted, false);
  page.elements.get("studio").onclick();
  assert.equal(page.elements.get("out").muted, true);
  assert.equal(page.masterGains.at(-1), 1);
});

test("meter animation loop stays 0 Hz while idle and cancels on stop", () => {
  const page = browser();
  assert.equal(page.rafCalls, 0, "idle page never schedules rAF");
  page.click();
  assert.equal(page.rafCalls, 1, "active session starts rAF");
  page.click();
  assert.equal(page.cancelRafCalls, 1, "stopping cancels rAF");
});

test("diagnostics guard against SSRC switches and include volume and stream count", async () => {
  let step = 0;
  const snapshots = [
    [
      { id: "audio-1", ssrc: 111, type: "inbound-rtp", kind: "audio", timestamp: 2000, bytesReceived: 50_000, packetsReceived: 214, totalSamplesReceived: 96_000, concealedSamples: 480, silentConcealedSamples: 0, totalAudioEnergy: 0.66 },
      { id: "probe-2", ssrc: 222, type: "inbound-rtp", kind: "audio", timestamp: 2000, bytesReceived: 600, packetsReceived: 5, totalSamplesReceived: 0, concealedSamples: 0, silentConcealedSamples: 0, totalAudioEnergy: 0 },
    ],
    // Simulate Firefox dropping the old audio SSRC and exposing only the smaller stream.
    [
      { id: "probe-2", ssrc: 222, type: "inbound-rtp", kind: "audio", timestamp: 14_000, bytesReceived: 800, packetsReceived: 7, totalSamplesReceived: 960, concealedSamples: 0, silentConcealedSamples: 0, totalAudioEnergy: 0 },
    ],
    // Subsequent snapshot on the same SSRC resumes computing positive kbps.
    [
      { id: "probe-2", ssrc: 222, type: "inbound-rtp", kind: "audio", timestamp: 26_000, bytesReceived: 288_800, packetsReceived: 1207, totalSamplesReceived: 576_960, concealedSamples: 0, silentConcealedSamples: 0, totalAudioEnergy: 1.5 },
    ],
  ];
  const page = browser({ stats: () => snapshots[Math.min(step, snapshots.length - 1)] });
  page.click();
  const socket = page.sockets[0];
  socket.message({ t: "ice", servers: [] });
  await flush();
  socket.message(offer);
  await flush();
  page.peers[0].track();
  page.peers[0].state("connected");
  page.tick(4_000);
  await flush();
  const first = page.reports.filter((r) => r.step === "playing").at(-1);
  assert.equal(first.streams, 2);
  assert.equal(first.tracks, 1);
  assert.equal(first.volDb, 0);
  assert.equal(first.muted, false);
  assert.equal(first.audioVol, 1);
  step = 1;
  page.tick(4_000);
  page.tick(4_000);
  page.tick(4_000);
  await flush();
  const second = page.reports.filter((r) => r.step === "playing").at(-1);
  assert.equal(second.kbps, null, "SSRC switch resets baseline instead of emitting negative kbps");
  assert.ok(second.patched >= 0 && second.silent >= 0 && second.energy >= 0, "no negative deltas on SSRC switch");
  assert.equal(second.streams, 1);
  step = 2;
  page.tick(4_000);
  page.tick(4_000);
  page.tick(4_000);
  await flush();
  const third = page.reports.filter((r) => r.step === "playing").at(-1);
  assert.equal(third.kbps, 192, "positive kbps resumes once steady on the new SSRC");
  assert.equal(third.energy, 1.5);
});

test("background-tab timer throttling does not self-close a healthy WebSocket", async () => {
  const page = browser();
  page.click();
  const socket = page.sockets[0];
  socket.message({ t: "ice", servers: [] });
  await flush();
  socket.message(offer);
  await flush();
  page.peers[0].track();
  page.peers[0].state("connected");
  await flush();

  // Simulate 65 s background tab throttle without any messages before the interval fires.
  page.advance(65_000);
  page.tick(30_000);
  assert.equal(socket.readyState, 1, "must send ping first instead of closing on elapsed time");
  assert.equal(socket.sent.at(-1), "ping");

  // Server responds with pong within 15 s -> stays open past 15 s.
  page.advance(5_000);
  socket.rawMessage("pong");
  page.advance(20_000);
  assert.equal(socket.readyState, 1, "pong cancels the 15 s timeout");

  // Real half-open socket (no pong for >15 s after ping) closes with app code 4002.
  page.tick(30_000);
  page.advance(15_001);
  assert.equal(socket.readyState, 3);
  assert.equal(socket.closeCode, 4002);
  assert.equal(page.reports.some((r) => r.step === "pong-timeout"), true);
});

test("transient signaling socket drop and reconnect preserve live WebRTC audio", async () => {
  const page = browser();
  page.click();
  const s1 = page.sockets[0];
  s1.message({ t: "ice", servers: [] });
  await flush();
  s1.message(offer);
  await flush();
  const p1 = page.peers[0];
  p1.track();
  p1.state("connected");
  await flush();
  assert.match(page.status(), /live/i);

  // Signaling socket drops abnormally (1006): live peer stays open and Live status holds.
  s1.close(1006, "");
  assert.equal(p1.connectionState, "connected", "WS drop must not tear down live WebRTC");
  assert.match(page.status(), /live/i);
  assert.equal(page.reports.at(-1).keptLive, true);

  // Background WS reconnects and receives ice + no-host + host -> never kills live pc or triggers 15 s timeout.
  page.advance(2_000);
  assert.equal(page.sockets.length, 2);
  const s2 = page.sockets[1];
  s2.message({ t: "ice", servers: [] });
  s2.message({ code: "no-host" });
  s2.message({ t: "host" });
  await flush();
  page.advance(20_000);
  assert.equal(p1.connectionState, "connected", "live peer survives WS reconnect without 15 s timeout");
  assert.equal(s2.sent.filter((m) => m.t === "hello").length, 0, "no replacement hello while live");
  assert.match(page.status(), /live/i);

  // If ICE later disconnects, browser waits 8 s, tears down the dead peer, and requests a new offer over the *current* ws (s2).
  p1.state("disconnected");
  page.advance(5_000);
  assert.equal(s2.sent.filter((m) => m.t === "hello").length, 0, "does not renegotiate before 8 s");
  page.advance(3_001);
  await flush();
  assert.equal(p1.connectionState, "closed", "8 s expiry closes stale peer before re-offering");
  assert.equal(s2.sent.filter((m) => m.t === "hello").length, 1, "re-offers over current ws after 8 s");

  // If the host genuinely left before 8 s expiry, no-host transitions cleanly to Waiting for host and a new host re-offers.
  s2.message({ code: "no-host" });
  assert.match(page.status(), /waiting for host/i);
  s2.message({ t: "host" });
  await flush();
  assert.equal(s2.sent.filter((m) => m.t === "hello").length, 2, "host arrival re-offers after dead peer closed");

  // Re-establish a live connection, drop WS, then let ICE disconnect expire at 8 s while WS is closed -> reconnects and sends hello on ice.
  s2.message(offer);
  await flush();
  const p2 = page.peers[0];
  p2.track();
  p2.state("connected");
  await flush();
  s2.close(1006, "");
  p2.state("disconnected");
  page.advance(8_001);
  assert.equal(p2.connectionState, "closed", "8 s expiry closes dead peer even when ws is closed");
  const s3 = page.sockets.at(-1);
  assert.notEqual(s3, s2, "opened a fresh socket to recover");
  s3.message({ t: "ice", servers: [] });
  await flush();
  assert.equal(s3.sent.filter((m) => m.t === "hello").length, 1, "ice after 8 s close sends hello instead of stranding dead peer");

  // If a previously live connection transitions to failed, it auto-reconnects instead of stopping.
  s3.message(offer);
  await flush();
  const p3 = page.peers[0];
  p3.track();
  p3.state("connected");
  await flush();
  p3.state("failed");
  await flush();
  assert.equal(page.reports.some((r) => r.step === "ice-failed-retry"), true);
  assert.match(page.status(), /connecting/i);
  assert.equal(s3.sent.filter((m) => m.t === "hello").length, 2);

  // Clean Stop sends WebSocket code 1000.
  page.click();
  assert.equal(s3.closeCode, 1000);
});
