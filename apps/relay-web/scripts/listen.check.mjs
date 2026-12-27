import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../public/listen.js", import.meta.url), "utf8")
  .replace(/^import .*;$/m, "");
const offer = "v=0\r\na=ice-ufrag:hostGeneration\r\na=sendrecv\r\n";
const candidate = { type: "srflx", candidate: "candidate:1 1 udp 1 203.0.113.1 1234 typ srflx" };

function page(servers = []) {
  const elements = new Map(), sent = [], timers = new Set(), conns = [];
  const element = (id) => {
    if (!elements.has(id)) elements.set(id, {
      value: "", min: -60, options: [], style: { setProperty() {} },
      setAttribute() {}, classList: { toggle() {} }, replaceChildren() {}, querySelector: (sel) => element(`${id}>${sel}`), querySelectorAll: () => [],
    });
    return elements.get(id);
  };
  class Peer {
    constructor() { conns.push(this); this.iceGatheringState = "new"; }
    async setRemoteDescription() {}
    async addIceCandidate(c) { (this.remoteCandidates ??= []).push(c); }
    getTransceivers() { return [{ sender: { getParameters: () => ({}) } }]; }
    async createAnswer() { return { type: "answer", sdp: "v=0\r\na=rtpmap:111 opus/48000/2\r\na=fmtp:111 minptime=10;useinbandfec=1\r\n" }; }
    async setLocalDescription(description) {
      this.localDescription = description;
      this.iceGatheringState = "gathering";
      this.onicecandidate({ candidate }); // can arrive before answer was sent
    }
    close() { this.connectionState = "closed"; }
    async getStats() { return new Map(); }
  }
  const socket = { readyState: 1, send: (message) => sent.push(JSON.parse(message)) };
  const context = vm.createContext({
    document: { getElementById: element, addEventListener() {} }, window: {}, localStorage: {},
    location: { pathname: "/test-room" }, performance: { now: () => 100 },
    RTCPeerConnection: Peer, WebSocket: { OPEN: 1 }, slug: (s) => s, auth: async () => "0123456789abcdef",
    setTimeout: (fn) => { timers.add(fn); return fn; }, clearTimeout: (fn) => timers.delete(fn),
    setInterval() {}, requestAnimationFrame() {}, socket, serversForTest: servers,
  });
  vm.runInContext(source, context);
  vm.runInContext("ws = socket; timing = { start: 0 }; servers = serversForTest;", context);
  return { sent, timers, conns, context, answer: (trickle) =>
    vm.runInContext(`answer(${JSON.stringify(offer)}, undefined, ${trickle})`, context) };
}

test("early answers preserve candidate order, legacy relay gathering and stale-connection guards", async () => {
  const modern = page();
  await modern.answer(true);
  assert.deepEqual(modern.sent.map((m) => m.t), ["answer", "candidate"]);
  assert.equal(modern.sent[1].ufrag, "hostGeneration");
  assert.match(modern.sent[0].sdp, /a=fmtp:111 .*stereo=1/, "stereo answer reaches signaling");
  assert.equal(modern.timers.size, 0, "trickle never waits for full gathering");
  const old = modern.conns[0];
  await modern.answer(true);
  const count = modern.sent.length;
  old.onicecandidate({ candidate });
  assert.equal(modern.sent.length, count, "closed peer cannot leak stale candidates");
  modern.conns[1].onicecandidate({ candidate });
  assert.equal(modern.sent.at(-1).t, "candidate", "late candidates are forwarded");
  await vm.runInContext(`candidate(${JSON.stringify({ candidate: candidate.candidate, ufrag: "oldOffer" })})`, modern.context);
  assert.equal(modern.conns[1].remoteCandidates, undefined, "ignore stale host candidates");
  await vm.runInContext(`candidate(${JSON.stringify({ candidate: candidate.candidate, ufrag: "hostGeneration" })})`, modern.context);
  assert.equal(modern.conns[1].remoteCandidates[0].candidate, candidate.candidate);
  vm.runInContext("on = true", modern.context);
  const current = modern.conns[1];
  current.relayAudioReady = true;
  current.connectionState = "disconnected";
  current.onconnectionstatechange();
  assert.equal(modern.timers.size, 1);
  current.connectionState = "connected";
  current.onconnectionstatechange();
  assert.equal(modern.timers.size, 0, "recovery cancels the replacement timer");
  current.connectionState = "disconnected";
  current.onconnectionstatechange();
  [...modern.timers][0]();
  await new Promise((done) => setImmediate(done));
  assert.equal(modern.sent.at(-1).t, "hello", "persistent interruption requests a fresh offer");
  modern.conns[1].getStats = async () => new Map([
    ["transport", { type: "transport", selectedCandidatePairId: "pair" }],
    ["pair", { type: "candidate-pair", currentRoundTripTime: 0.023, localCandidateId: "local", remoteCandidateId: "remote" }],
    ["local", { candidateType: "srflx" }], ["remote", { candidateType: "host" }],
    ["probe", { type: "inbound-rtp", kind: "audio", packetsReceived: 30, bytesReceived: 0 }],
    ["audio", { type: "inbound-rtp", bytesReceived: 5000, kind: "audio", jitter: 0.004, jitterBufferDelay: 0.08,
      jitterBufferEmittedCount: 2, packetsReceived: 100, packetsLost: 2 }],
  ]);
  const diagnostics = await modern.context.window.relayDiagnostics();
  assert.equal(diagnostics.rttMs, 23);
  assert.equal(diagnostics.jitterMs, 4);
  assert.equal(diagnostics.jitterBufferMs, 40);
  assert.equal(diagnostics.localCandidate, "srflx");
  assert.equal(diagnostics.packetsReceived, 100, "reads the sound, not the host's empty probe stream");
  assert.equal(diagnostics.packetsLost, 2);

  const legacy = page();
  await legacy.answer(false);
  assert.deepEqual(legacy.sent.map((m) => m.t), ["answer"]);
  assert.equal(legacy.conns[0].iceGatheringState, "gathering", "STUN answer need not wait for complete");
  assert.equal(legacy.timers.size, 0);

  const relay = page([{ urls: "turn:relay.test:3478" }]);
  const pending = relay.answer(false);
  await new Promise((done) => setImmediate(done));
  assert.equal(relay.sent.length, 0, "legacy TURN keeps gathering relay candidates");
  relay.conns[0].iceGatheringState = "complete";
  relay.conns[0].onicegatheringstatechange();
  await pending;
  assert.equal(relay.sent[0].t, "answer");
  assert.equal(relay.timers.size, 0);
});

test("Opus answers explicitly request stereo while preserving mono microphone and other codecs", () => {
  const { context } = page();
  const sdp = "v=0\r\na=rtpmap:111 opus/48000/2\r\na=fmtp:111 minptime=10;useinbandfec=1;stereo=0\r\na=rtpmap:0 PCMU/8000\r\na=fmtp:0 other=1\r\n";
  context.inputSdp = sdp;
  const result = vm.runInContext("stereoAnswer(inputSdp)", context);
  assert.match(result, /a=fmtp:111 minptime=10;useinbandfec=1;stereo=1\r\n/);
  assert.match(result, /a=fmtp:0 other=1/);
  assert.doesNotMatch(result, /sprop-stereo=1/, "mic remains mono");
  assert.equal(vm.runInContext("stereoAnswer(stereoAnswer(inputSdp))", context), result);
  context.inputSdp = "a=rtpmap:109 opus/48000/2\r\n";
  assert.match(vm.runInContext("stereoAnswer(inputSdp)", context), /a=fmtp:109 stereo=1/);
});
