import { SELF } from "cloudflare:test";
import { expect, it, vi } from "vitest";
import { route } from "../src/worker";

type Msg = Record<string, any>;

// A socket plus queues of parsed messages, so tests can await the next one.
// Rosters go to their own queue, so the signaling tests read as before.
function inbox() {
  const queue: Msg[] = [];
  const waiters: ((m: Msg) => void)[] = [];
  return {
    push: (m: Msg) => (waiters.length ? waiters.shift()!(m) : queue.push(m)),
    next: () => (queue.length ? Promise.resolve(queue.shift()!) : new Promise<Msg>((r) => waiters.push(r))),
  };
}

async function open(path: string) {
  const res = await SELF.fetch(`https://relay.test${path}`, { headers: { Upgrade: "websocket" } });
  const ws = res.webSocket!;
  const msgs = inbox();
  const rosters = inbox();
  let closed: ((code: number) => void) | undefined;
  const closedP = new Promise<number>((r) => (closed = r));
  ws.addEventListener("message", (e) => {
    const m = JSON.parse(e.data as string);
    (m.t === "roster" ? rosters : msgs).push(m);
  });
  ws.addEventListener("close", (e) => closed!(e.code));
  ws.accept();
  return {
    ws,
    closed: closedP,
    send: (m: Msg) => ws.send(JSON.stringify(m)),
    next: msgs.next,
    roster: rosters.next,
  };
}

let n = 0;
const room = () => `room-${++n}-${Date.now()}`;
const KEY = "00112233445566778899aabbccddeeff";
const AUTH = "0123456789abcdef";

it("only sends relay credentials after the host accepts a browser", async () => {
  const r = room();
  const browser = await open(`/${r}/peer`);
  const stun = {
    t: "ice",
    servers: [
      { urls: "stun:stun.cloudflare.com:3478" },
      { urls: "stun:stun.l.google.com:19302" },
    ],
  };
  expect(await browser.next()).toEqual(stun);
  expect(await browser.next()).toEqual({ t: "error", code: "no-host" });
  const h = await open(`/${r}/host?key=${KEY}`);
  expect(await h.next()).toEqual(stun);
  expect(await browser.next()).toEqual({ t: "host" });
  const plugin = await open(`/${r}/peer`);
  expect(await plugin.next()).toEqual(stun);
  browser.send({ t: "hello", kind: "web", auth: AUTH });
  const { id } = await h.next();
  h.send({ t: "deny", to: id });
  expect(await browser.next()).toEqual({ t: "error", code: "denied" });
  h.send({ t: "offer", to: id, sdp: "browser offer" });
  expect(await browser.next()).toEqual({
    t: "offer", sdp: "browser offer", servers: [...stun.servers, { urls: "turn:relay.test:3478" }],
  });
  plugin.send({ t: "hello", kind: "plugin", auth: AUTH });
  const pluginId = (await h.next()).id;
  h.send({ t: "offer", to: pluginId, sdp: "plugin offer" });
  expect(await plugin.next()).toEqual({ t: "offer", sdp: "plugin offer" });
  for (const socket of [h, plugin, browser]) socket.ws.close(1000);
});

it("serves the listen page at /<room> and rejects bad paths", async () => {
  const page = await SELF.fetch("https://relay.test/big-filthy-papaya");
  expect(page.status).toBe(200);
  expect(await page.text()).toContain("<audio");
  expect((await SELF.fetch("https://relay.test/Bad_Room")).status).toBe(404);
  expect((await SELF.fetch("https://relay.test/x/peer")).status).toBe(426);
});

it("claims the host, refuses another key while connected, lets it in after", async () => {
  const r = room();
  const a = await open(`/${r}/host?key=${KEY}`);
  expect((await a.next()).t).toBe("ice");
  const b = await open(`/${r}/host?key=ffffffffffffffff`);
  expect(await b.next()).toEqual({ t: "error", code: "taken" });
  a.ws.close(1000);
  await a.closed;
  const c = await open(`/${r}/host?key=ffffffffffffffff`);
  expect((await c.next()).t).toBe("ice");
});

it("peer without a host gets no-host, then host, then hello is forwarded with an id", async () => {
  const r = room();
  const p = await open(`/${r}/peer`);
  expect((await p.next()).servers[0].urls).toBe("stun:stun.cloudflare.com:3478");
  expect(await p.next()).toEqual({ t: "error", code: "no-host" });
  const h = await open(`/${r}/host?key=${KEY}`);
  await h.next(); // ice
  expect(await p.next()).toEqual({ t: "host" });
  p.send({ t: "hello", kind: "web", auth: AUTH });
  const hello = await h.next();
  expect(hello).toMatchObject({ t: "hello", kind: "web", auth: AUTH });
  expect(typeof hello.id).toBe("number");
});

it("routes offer to the peer and answer back to the host", async () => {
  const r = room();
  const h = await open(`/${r}/host?key=${KEY}`);
  await h.next();
  const p1 = await open(`/${r}/peer`);
  const p2 = await open(`/${r}/peer`);
  await p1.next();
  await p2.next();
  p1.send({ t: "hello", kind: "plugin", auth: AUTH });
  p2.send({ t: "hello", kind: "web", auth: AUTH });
  const id1 = (await h.next()).id;
  const id2 = (await h.next()).id;
  expect(id1).not.toBe(id2);
  h.send({ t: "offer", to: id2, sdp: "v=0 offer", trickle: true });
  expect(await p2.next()).toEqual({
    t: "offer", sdp: "v=0 offer", trickle: true,
    servers: [
      { urls: "stun:stun.cloudflare.com:3478" },
      { urls: "stun:stun.l.google.com:19302" },
      { urls: "turn:relay.test:3478" },
    ],
  });
  p2.send({ t: "answer", sdp: "v=0 answer" });
  expect(await h.next()).toEqual({ t: "answer", id: id2, sdp: "v=0 answer" });
  p2.send({ t: "candidate", candidate: "candidate:1 1 udp 1 203.0.113.1 1234 typ srflx", ufrag: "offerGeneration" });
  expect(await h.next()).toEqual({
    t: "candidate", id: id2, candidate: "candidate:1 1 udp 1 203.0.113.1 1234 typ srflx", ufrag: "offerGeneration",
  });
  const candidate = { t: "candidate", candidate: "candidate:2 1 udp 1 203.0.113.2 2345 typ srflx", ufrag: "offerGeneration" };
  h.send({ ...candidate, to: id2 });
  expect(await p2.next()).toEqual(candidate);
  p1.send(candidate); // A plugin that hasn't been accepted cannot trickle.
  h.send({ t: "offer", to: id1, sdp: "plugin offer" });
  expect(await p1.next()).toMatchObject({ t: "offer", sdp: "plugin offer" });
  p1.send(candidate);
  expect(await h.next()).toEqual({ ...candidate, id: id1 });
  // Concurrent candidate discoveries should not disconnect the room host.
  for (let i = 0; i < 24; i++) h.send({ ...candidate, to: id1 });
  for (let i = 0; i < 24; i++) expect(await p1.next()).toEqual(candidate);
});

it("forwards deny as denied", async () => {
  const r = room();
  const h = await open(`/${r}/host?key=${KEY}`);
  await h.next();
  const p = await open(`/${r}/peer`);
  await p.next();
  p.send({ t: "hello", kind: "web", auth: AUTH });
  const { id } = await h.next();
  h.send({ t: "deny", to: id });
  expect(await p.next()).toEqual({ t: "error", code: "denied" });
});

it("tells the host when a peer leaves, and peers when the host leaves", async () => {
  const r = room();
  const h = await open(`/${r}/host?key=${KEY}`);
  await h.next();
  const p = await open(`/${r}/peer`);
  const q = await open(`/${r}/peer`);
  await p.next();
  await q.next();
  p.send({ t: "hello", kind: "web", auth: AUTH });
  const { id } = await h.next();
  p.ws.close(1000);
  expect(await h.next()).toEqual({ t: "leave", id, code: 1000 });
  h.ws.close(1000);
  expect(await q.next()).toEqual({ t: "error", code: "no-host" });
});

it("keeps a browser that trickles many candidates at once", async () => {
  const r = room();
  const h = await open(`/${r}/host?key=${KEY}`);
  await h.next();
  const p = await open(`/${r}/peer`);
  await p.next();
  p.send({ t: "hello", kind: "web", auth: AUTH });
  const { id } = await h.next();
  h.send({ t: "offer", to: id, sdp: "host offer" });
  await p.next();
  for (let i = 0; i < 40; i++) {
    p.send({ t: "candidate", candidate: `candidate:${i} 1 udp 1 192.0.2.1 ${i + 1} typ host`, ufrag: "abcd" });
  }
  for (let i = 0; i < 40; i++) expect((await h.next()).t).toBe("candidate");
});

it("describes a route without its address", () => {
  const line = (ip: string, rest = "typ host") => `candidate:1 1 UDP 5 ${ip} 5000 ${rest}`;
  expect(route(line("203.0.113.9", "typ srflx raddr 192.168.1.7 rport 6000")))
    .toEqual({ type: "srflx", proto: "udp", net: "v4", port: 5000, rport: 6000 });
  expect(["10.0.0.2", "100.72.1.1", "2001:db8::1", "fe80::1", "a-b.local"].map((ip) => route(line(ip))?.net))
    .toEqual(["v4-local", "v4-cgnat", "v6", "v6-local", "mdns"]);
  expect(route("nonsense")).toBeUndefined();
});

it("takes client reports and refuses anything else", async () => {
  const post = (body: string) => SELF.fetch("https://relay.test/some-room/diag", { method: "POST", body });
  expect((await post(JSON.stringify({ step: "fail", nested: {} }))).status).toBe(204);
  expect((await post("[]")).status).toBe(400);
  expect((await post("not json")).status).toBe(400);
  expect((await post("x".repeat(5000))).status).toBe(413);
  expect((await SELF.fetch("https://relay.test/some-room/diag")).status).toBe(405);
});

it("drops oversized, malformed, and unadmitted messages, closes a flooding socket", async () => {
  const r = room();
  const h = await open(`/${r}/host?key=${KEY}`);
  await h.next();
  const p = await open(`/${r}/peer`);
  await p.next();
  // Unadmitted peer answers are dropped before host offer.
  p.send({ t: "answer", sdp: "unadmitted" });
  p.send({ t: "hello", kind: "web", auth: AUTH });
  const { id } = await h.next();
  h.send({ t: "offer", to: id, sdp: "host offer" });
  await p.next();
  p.send({ t: "answer", sdp: "x".repeat(17 * 1024) });
  p.ws.send("not json");
  p.send({ t: "answer", sdp: "ok" });
  expect((await h.next()).sdp).toBe("ok");
  for (let i = 0; i < 250; i++) p.ws.send("{}");
  expect(await p.closed).toBe(1008);
});

it("sends everyone the roster when the host arrives, a peer is admitted or leaves", async () => {
  const r = room();
  const h = await open(`/${r}/host?key=${KEY}`);
  await h.next();
  expect(await h.roster()).toEqual({ t: "roster", you: null, peers: [{ id: 0, kind: "host" }] });
  const p = await open(`/${r}/peer`);
  const q = await open(`/${r}/peer`);
  await p.next();
  await q.next();
  p.send({ t: "hello", kind: "web", auth: AUTH, name: "Maya" });
  q.send({ t: "hello", kind: "plugin", auth: AUTH });
  const idP = (await h.next()).id;
  const idQ = (await h.next()).id;
  h.send({ t: "offer", to: idP, sdp: "v=0" });
  const one = [{ id: 0, kind: "host" }, { id: idP, kind: "web", name: "Maya" }];
  expect(await h.roster()).toEqual({ t: "roster", you: null, peers: one });
  expect(await p.roster()).toEqual({ t: "roster", you: idP, peers: one });
  expect(await q.roster()).toEqual({ t: "roster", you: idQ, peers: one });
  p.send({ t: "name", name: " Alex " });
  one[1].name = "Alex";
  expect((await h.roster()).peers).toEqual(one);
  expect((await p.roster()).peers).toEqual(one);
  expect((await q.roster()).peers).toEqual(one);
  h.send({ t: "deny", to: idQ }); // not admitted: no roster change
  h.send({ t: "offer", to: idQ, sdp: "v=0" });
  const two = [...one, { id: idQ, kind: "plugin" }];
  expect((await p.roster()).peers).toEqual(two);
  expect((await q.roster()).peers).toEqual(two);
  p.ws.close(1000);
  expect((await q.roster()).peers).toEqual([{ id: 0, kind: "host" }, { id: idQ, kind: "plugin" }]);
  h.ws.close(1000);
  expect((await q.roster()).peers).toEqual([]);
});


it("elects one coordinator for simultaneous automatic room connections, even with a copied project key", async () => {
  const r = room();
  const sockets = await Promise.all([
    open(`/${r}/host?key=${KEY}&auto=1`),
    open(`/${r}/host?key=${KEY}&auto=1`),
  ]);
  const roles = await Promise.all(sockets.map((socket) => socket.next()));
  expect(roles.map((m) => m.role).sort()).toEqual(["host", "peer"]);
  const h = sockets[roles.findIndex((m) => m.role === "host")];
  const p = sockets[roles.findIndex((m) => m.role === "peer")];
  p.send({ t: "hello", kind: "plugin", auth: AUTH });
  const hello = await h.next();
  expect(hello).toMatchObject({ t: "hello", kind: "plugin", auth: AUTH });
  h.send({ t: "offer", to: hello.id, sdp: "two-way offer" });
  expect(await p.next()).toMatchObject({ t: "offer", sdp: "two-way offer" });
  p.send({ t: "answer", sdp: "two-way answer" });
  expect(await h.next()).toMatchObject({ t: "answer", sdp: "two-way answer" });
  h.ws.close(1000);
  expect(await p.next()).toEqual({ t: "error", code: "no-host" });
  p.ws.close(1000);
  const replacement = await open(`/${r}/host?key=${KEY}&auto=1`);
  expect(await replacement.next()).toMatchObject({ t: "ice", role: "host" });
});

it("forwards a browser's per-source mix request and the host's validated slot map", async () => {
  const r = room();
  const h = await open(`/${r}/host?key=${KEY}`);
  await h.next();
  const p = await open(`/${r}/peer`);
  await p.next();
  p.send({ t: "hello", kind: "web", auth: AUTH, mix: "sources" });
  const hello = await h.next();
  expect(hello).toMatchObject({ t: "hello", kind: "web", mix: "sources" });
  // Not admitted yet: the slot map is dropped.
  h.send({ t: "sources", to: hello.id, slots: [{ slot: 1, peer: 0 }] });
  h.send({ t: "offer", to: hello.id, sdp: "offer" });
  expect(await p.next()).toMatchObject({ t: "offer" });
  h.send({ t: "sources", to: hello.id, slots: [{ slot: 9, peer: 0 }] });
  h.send({ t: "sources", to: hello.id, slots: [{ slot: 1, peer: 0, extra: "x" }, { slot: 2, peer: 3 }] });
  expect(await p.next()).toEqual({ t: "sources", slots: [{ slot: 1, peer: 0 }, { slot: 2, peer: 3 }] });
});

it("logs host version/os metadata on peer events and sanitizes link telemetry without forwarding", async () => {
  const logged: Msg[] = [];
  const spy = vi.spyOn(console, "log").mockImplementation((line: unknown) => {
    if (typeof line === "string" && line.startsWith("{")) {
      try { logged.push(JSON.parse(line)); } catch { /* ignore */ }
    }
  });
  try {
    const r = room();
    const h = await open(`/${r}/host?key=${KEY}&v=0.8.2&os=linux`);
    await h.next();
    const p = await open(`/${r}/peer?v=0.8.2&os=windows`);
    await p.next();
    p.send({ t: "hello", kind: "plugin", auth: AUTH });
    const hello = await h.next();
    h.send({ t: "offer", to: hello.id, sdp: "v=0" });
    await p.next();
    h.send({
      t: "link",
      ev: "spoofed",
      room: "spoofed",
      role: "peer",
      who: "spoofed",
      ver: "0.8.2",
      capKbps: 192,
      webKbps: 192,
      bad_key: "drop",
      nested: { secret: "drop" },
      peers: [
        {
          id: String(hello.id),
          kind: "plugin",
          live: true,
          estKbps: 510,
          opusKbps: 192,
          red: true,
          txPkts: 100,
          rxPkts: 95,
          peakPct: 40,
          bufMs: 12,
          underruns: 0,
          rttMs: 42,
          egressLossPct: 0.5,
          remoteLost: 2,
          lostFrames: 1,
          lossEvents: 1,
          lateDrops: 0,
          decodeErrs: 0,
          iceDrops: 1,
          txErrs: 0,
          bad_nested: { x: 1 },
        },
      ],
    });
    // A second immediate host link within the 1 s cooldown is dropped without closing the socket.
    h.send({ t: "link", capKbps: 64 });
    // Peer link spoofing reserved keys and peers array must not overwrite server fields or log peers.
    p.send({
      t: "link",
      ev: "admit",
      room: "fake",
      role: "host",
      id: 0,
      kind: "web",
      who: null,
      hostInfo: null,
      ver: "0.8.2",
      capKbps: 510,
      live: true,
      opusKbps: 192,
      rxPkts: 42,
      underruns: 1,
      rttMs: 55,
      egressLossPct: 0.2,
      ingressLossPct: 0.1,
      remoteLost: 3,
      lostFrames: 2,
      lossEvents: 1,
      lateDrops: 4,
      decodeErrs: 0,
      iceDrops: 1,
      txErrs: 0,
      udpSendErrs: 0,
      peers: [{ id: "spoof" }],
    });
    p.send({ t: "link", capKbps: 64, rxPkts: 99 });
    // Flush both link messages by sending an answer and awaiting it on the host.
    p.send({ t: "answer", sdp: "v=0" });
    expect(await h.next()).toEqual({ t: "answer", id: hello.id, sdp: "v=0" });
    // Neither socket should ever receive a forwarded link message.
    h.send({ t: "candidate", to: hello.id, candidate: "candidate:1 1 udp 1 198.51.100.1 1234 typ srflx", ufrag: "ufrag1" });
    expect((await p.next()).t).toBe("candidate");

    const peerJoin = logged.find((e) => e.ev === "join" && e.role === "peer" && e.id === hello.id);
    expect(peerJoin).toMatchObject({ ver: "0.8.2", os: "windows", hostInfo: { ver: "0.8.2", os: "linux" } });
    const admit = logged.find((e) => e.ev === "admit" && e.id === hello.id);
    expect(admit).toMatchObject({ who: { ver: "0.8.2", os: "windows" }, hostInfo: { ver: "0.8.2", os: "linux" } });
    const hostLinks = logged.filter((e) => e.ev === "link" && e.role === "host");
    expect(hostLinks).toHaveLength(1);
    const hostLink = hostLinks[0];
    expect(hostLink).toMatchObject({
      ev: "link",
      role: "host",
      who: { ver: "0.8.2", os: "linux" },
      capKbps: 192,
      webKbps: 192,
      peers: [
        {
          id: String(hello.id),
          kind: "plugin",
          live: true,
          opusKbps: 192,
          rttMs: 42,
          egressLossPct: 0.5,
          remoteLost: 2,
          lostFrames: 1,
          lossEvents: 1,
          iceDrops: 1,
          txErrs: 0,
        },
      ],
    });
    expect(hostLink.room).not.toBe("spoofed");
    expect(hostLink).not.toHaveProperty("bad_key");
    expect(hostLink).not.toHaveProperty("nested");
    expect(hostLink.peers[0]).not.toHaveProperty("bad_nested");
    const peerLinks = logged.filter((e) => e.ev === "link" && e.role === "peer");
    expect(peerLinks).toHaveLength(1);
    const peerLink = peerLinks[0];
    expect(peerLink).toMatchObject({
      ev: "link",
      role: "peer",
      id: hello.id,
      kind: "plugin",
      who: { ver: "0.8.2", os: "windows" },
      hostInfo: { ver: "0.8.2", os: "linux" },
      capKbps: 510,
      rxPkts: 42,
      underruns: 1,
      rttMs: 55,
      egressLossPct: 0.2,
      ingressLossPct: 0.1,
      remoteLost: 3,
      lostFrames: 2,
      lossEvents: 1,
      lateDrops: 4,
      iceDrops: 1,
      udpSendErrs: 0,
    });
    expect(peerLink.room).not.toBe("fake");
    expect(peerLink).not.toHaveProperty("peers");
    p.ws.close(1000);
    await p.closed;
    await h.next(); // leave
    const peerLeave = logged.find((e) => e.ev === "leave" && e.role === "peer" && e.id === hello.id);
    expect(peerLeave).toMatchObject({ who: { ver: "0.8.2", os: "windows" }, hostInfo: { ver: "0.8.2", os: "linux" } });
    // A reconnecting live plugin peer (?kind=plugin) can still emit link telemetry without resending hello.
    const p2 = await open(`/${r}/peer?kind=plugin&v=0.8.3&os=linux`);
    await p2.next();
    p2.send({ t: "link", capKbps: 510, dtxGaps: 3, rxPkts: 12 });
    p2.ws.close(1000);
    await p2.closed;
    await h.next(); // leave for p2
    expect(logged.some((e) => e.ev === "link" && e.role === "peer" && e.kind === "plugin" && e.dtxGaps === 3)).toBe(true);
    h.ws.close(1000);
    await h.closed;
  } finally {
    spy.mockRestore();
  }
});

it("forwards web listener name in hello to host without logging the name", async () => {
  const logged: Array<Record<string, unknown>> = [];
  const spy = vi.spyOn(console, "log").mockImplementation((line) => {
    try { logged.push(JSON.parse(String(line))); } catch {}
  });
  try {
    const r = room();
    const h = await open(`/${r}/host?key=${KEY}`);
    await h.next();
    const p = await open(`/${r}/peer`);
    await p.next();
    p.send({ t: "hello", kind: "web", auth: AUTH, name: "  Lepepe67  " });
    const hello = await h.next();
    expect(hello).toMatchObject({ t: "hello", kind: "web", auth: AUTH, name: "Lepepe67" });
    const helloLog = logged.find((e) => e.ev === "hello" && e.id === hello.id);
    expect(helloLog).toBeDefined();
    expect(JSON.stringify(helloLog)).not.toContain("Lepepe67");
    p.ws.close(1000);
    await p.closed;
    h.ws.close(1000);
    await h.closed;
  } finally {
    spy.mockRestore();
  }
});
