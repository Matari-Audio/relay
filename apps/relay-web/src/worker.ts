// RELAY signaling: one Durable Object per room forwards JSON between the host
// plugin and its peers. See docs/protocol.md. Audio never passes through here ($0 media cost).
import { DurableObject } from "cloudflare:workers";

export interface Env {
  ROOM: DurableObjectNamespace<Room>;
  ASSETS: Fetcher;
  TURN_ENABLED?: string;
  TURN_KEY_ID?: string;
  TURN_KEY_TOKEN?: string;
  EXTRA_ICE?: string;
}

const MAX_PEERS = 16;
const MAX_BYTES = 16 * 1024;
const MAX_DIAG = 4 * 1024;
// A browser with several adapters (VPN, virtual machines) trickles dozens of
// candidates at once; closing it for that would loop it through reconnects.
const MAX_PER_SECOND = 100;
// Dual free, unlimited STUN servers maximize $0 direct P2P NAT traversal (IPv4 + IPv6).
const STUN_SERVERS: RTCIceServer[] = [
  { urls: "stun:stun.cloudflare.com:3478" },
  { urls: "stun:stun.l.google.com:19302" },
];

type Msg = Record<string, unknown>;
type RTCIceServer = { urls: string | string[]; username?: string; credential?: string };
type Who = {
  country?: string;
  region?: string;
  asn?: number;
  isp?: string;
  colo?: string;
  ver?: string;
  os?: string;
};
// Host keyHash and compact origin/version live in the Hibernation attachment (0 SQLite writes/storage).
// A peer is `in` once the host has sent it an offer; `kind` comes from its hello.
type Tag =
  | { role: "host"; keyHash: string; who?: Who }
  | { role: "peer"; id: number; kind?: string; name?: string; in?: boolean; who?: Who };

const validSid = (value: unknown) =>
  typeof value === "string" && /^[a-z0-9]{8,16}$/.test(value) ? { sid: value } : {};
const validVer = (value: unknown) =>
  typeof value === "string" && /^[0-9a-zA-Z._-]{1,24}$/.test(value) ? { ver: value } : {};
const validOs = (value: unknown) =>
  typeof value === "string" && /^[a-z0-9_-]{1,16}$/.test(value) ? { os: value } : {};

// The network a connection comes from, for the logs. Never the address.
const origin = (req: Request) => {
  const cf = (req.cf ?? {}) as Msg;
  return { country: cf.country, region: cf.region, asn: cf.asn, isp: cf.asOrganization, colo: cf.colo,
    ua: req.headers.get("User-Agent")?.slice(0, 200) };
};

const whoFrom = (req: Request, url: URL): Who | undefined => {
  const cf = (req.cf ?? {}) as Msg;
  const w: Who = {
    ...(typeof cf.country === "string" ? { country: cf.country } : {}),
    ...(typeof cf.region === "string" ? { region: cf.region } : {}),
    ...(typeof cf.asn === "number" ? { asn: cf.asn } : {}),
    ...(typeof cf.asOrganization === "string" ? { isp: cf.asOrganization.slice(0, 80) } : {}),
    ...(typeof cf.colo === "string" ? { colo: cf.colo } : {}),
    ...validVer(url.searchParams.get("v")),
    ...validOs(url.searchParams.get("os")),
  };
  return Object.keys(w).length ? w : undefined;
};

const RESERVED_LINK_KEYS = new Set(["t", "ev", "room", "role", "id", "kind", "who", "hostInfo", "peers"]);
const flatScalars = (obj: unknown, maxKeys: number, reserved?: Set<string>): Msg => {
  if (!obj || typeof obj !== "object" || Array.isArray(obj)) return {};
  return Object.fromEntries(Object.entries(obj).slice(0, maxKeys).flatMap(([k, v]) =>
    (!reserved || !reserved.has(k)) && /^[a-zA-Z]{1,24}$/.test(k) && (v === null || ["string", "number", "boolean"].includes(typeof v))
      ? [[k, typeof v === "string" ? v.slice(0, 120) : v]] : []));
};

// Sanitize a plugin's periodic link-quality report: flat metrics + bounded peer summaries (host only).
const sanitizeLink = (msg: Msg, allowPeers: boolean): Msg => {
  const out = flatScalars(msg, 48, RESERVED_LINK_KEYS);
  if (allowPeers && Array.isArray(msg.peers)) {
    out.peers = msg.peers.slice(0, MAX_PEERS).map((p) => flatScalars(p, 28));
  }
  return out;
};

// One ICE candidate without its address. Two `srflx` ports for one `rport`
// mean the NAT gives each destination its own port, so STUN alone cannot work.
export function route(line: string): Msg | undefined {
  const f = line.replace(/^a=/, "").trim().split(/\s+/);
  if (!f[0]?.startsWith("candidate:") || f.length < 8) return;
  const after = (key: string) => { const i = f.indexOf(key, 8); return i < 0 ? undefined : f[i + 1]; };
  const ip = f[4];
  const [a, b] = ip.split(".").map(Number);
  const net = ip.endsWith(".local") ? "mdns" : ip.includes(":") ? (/^f[cde]/i.test(ip) ? "v6-local" : "v6")
    : a === 100 && b >= 64 && b < 128 ? "v4-cgnat"
    : a === 10 || a === 127 || (a === 172 && b >= 16 && b < 32) || (a === 192 && b === 168) || (a === 169 && b === 254)
      ? "v4-local" : "v4";
  return { type: f[7], proto: f[2].toLowerCase(), net, port: Number(f[5]),
    ...(after("rport") ? { rport: Number(after("rport")) } : {}) };
}
const routes = (sdp: string) => sdp.split(/\r?\n/).flatMap((l) => l.startsWith("a=candidate:") ? route(l) ?? [] : []);

// What a listener's browser saw. Flat numbers, booleans and short strings only.
async function diagnose(req: Request, room: string): Promise<Response> {
  if (Number(req.headers.get("Content-Length") ?? MAX_DIAG + 1) > MAX_DIAG) return new Response(null, { status: 413 });
  let body: unknown;
  try { body = JSON.parse(await req.text()); } catch { /* rejected below */ }
  if (!body || typeof body !== "object" || Array.isArray(body)) return new Response(null, { status: 400 });
  const seen = Object.fromEntries(Object.entries(body).slice(0, 60).flatMap(([k, v]) =>
    /^[a-zA-Z]{1,24}$/.test(k) && (v === null || ["string", "number", "boolean"].includes(typeof v))
      ? [[k, typeof v === "string" ? v.slice(0, 300) : v]] : []));
  console.log(JSON.stringify({ ev: "client", name: room, ...origin(req), seen }));
  return new Response(null, { status: 204 });
}

const cleanName = (value: unknown) => typeof value === "string"
  ? value.replace(/[\x00-\x1f\x7f]/g, "").trim().slice(0, 24) : "";

const validUfrag = (u: unknown): u is string =>
  typeof u === "string" && /^[a-zA-Z0-9+/]{4,256}$/.test(u);

export default {
  async fetch(req: Request, env: Env): Promise<Response> {
    const url = new URL(req.url);
    const m = url.pathname.match(/^\/([a-z0-9-]{1,48})(?:\/(host|peer|diag))?\/?$/);
    if (!m) return new Response("not found", { status: 404 });
    if (!m[2]) return env.ASSETS.fetch(new Request(new URL("/", url), req));
    if (m[2] === "diag") {
      return req.method === "POST" ? diagnose(req, m[1]) : new Response("post only", { status: 405 });
    }
    if (req.headers.get("Upgrade") !== "websocket") {
      return new Response("websocket only", { status: 426 });
    }
    return env.ROOM.getByName(m[1]).fetch(req);
  },
} satisfies ExportedHandler<Env>;

// Short-lived (10 min) TURN credentials; coalesce concurrent mints per isolate.
// Disabled by default (TURN_ENABLED="false") so media costs stay strictly $0.
let turn: { at: number; servers: RTCIceServer[] } | undefined;
let turnInFlight: Promise<void> | undefined;

export async function iceServers(env: Env): Promise<RTCIceServer[]> {
  // Relay access is strictly opt-in, even if secrets, extra servers or cached credentials exist.
  if (env.TURN_ENABLED !== "true") return [...STUN_SERVERS];
  let servers = [...STUN_SERVERS];
  if (env.TURN_KEY_ID && env.TURN_KEY_TOKEN) {
    if (!turn || Date.now() - turn.at > 300_000) {
      turnInFlight ??= (async () => {
        const r = await fetch(
          `https://rtc.live.cloudflare.com/v1/turn/keys/${env.TURN_KEY_ID}/credentials/generate-ice-servers`,
          {
            method: "POST",
            headers: { Authorization: `Bearer ${env.TURN_KEY_TOKEN}`, "Content-Type": "application/json" },
            body: JSON.stringify({ ttl: 600 }),
          },
        ).catch(() => undefined);
        if (r?.ok) {
          const { iceServers } = (await r.json()) as { iceServers: RTCIceServer[] };
          // Browsers refuse port 53, and trying it only costs gathering time.
          const no53 = (u: string) => !/:53(\?|$)/.test(u);
          turn = {
            at: Date.now(),
            servers: iceServers.map((s) => ({ ...s, urls: [s.urls].flat().filter(no53) })),
          };
        } else {
          console.warn("TURN mint failed", r?.status, await r?.text());
        }
      })().finally(() => { turnInFlight = undefined; });
      await turnInFlight;
    }
    if (turn) servers = turn.servers;
  }
  if (env.EXTRA_ICE) {
    try {
      servers = servers.concat(JSON.parse(env.EXTRA_ICE));
    } catch {
      // A malformed EXTRA_ICE is ignored rather than breaking every room.
    }
  }
  return servers;
}

async function sha256(text: string): Promise<string> {
  const d = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
  return [...new Uint8Array(d)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

const send = (ws: WebSocket | undefined, msg: Msg) => {
  try {
    ws?.send(JSON.stringify(msg));
  } catch {
    // The socket is already closing; its close handler cleans up.
  }
};

export class Room extends DurableObject<Env> {
  private log(ev: string, data: Msg = {}) {
    console.log(JSON.stringify({ ...data, ev, room: this.ctx.id.toString().slice(0, 12) }));
  }

  // Refuse via Hibernation API so the Durable Object is never disqualified from hibernating.
  private refuse(code: string): Response {
    this.log("refuse", { code });
    const [client, server] = Object.values(new WebSocketPair());
    this.ctx.acceptWebSocket(server, ["refused"]);
    send(server, { t: "error", code });
    server.close(4000, code);
    return new Response(null, { status: 101, webSocket: client });
  }

  // Per-socket rate window and link-telemetry cooldown. Lost on hibernation, which only happens when idle.
  #rate = new WeakMap<WebSocket, { second: number; count: number }>();
  #linkAt = new WeakMap<WebSocket, number>();

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
  }

  host(except?: WebSocket) {
    return this.ctx.getWebSockets("host").find((ws) => ws !== except && ws.readyState === WebSocket.OPEN);
  }

  private hostInfo(except?: WebSocket): Who | undefined {
    const h = this.host(except)?.deserializeAttachment() as Tag | null;
    return h?.role === "host" ? h.who : undefined;
  }

  peers(except?: WebSocket) {
    return this.ctx.getWebSockets("peer").filter((ws) => ws !== except && ws.readyState === WebSocket.OPEN);
  }

  async fetch(req: Request): Promise<Response> {
    // Elect and register one coordinator before another connection can enter.
    return this.ctx.blockConcurrencyWhile(() => this.acceptConnection(req));
  }

  private async acceptConnection(req: Request): Promise<Response> {
    const url = new URL(req.url);
    const automatic = url.searchParams.get("auto") === "1";
    const isHost = url.pathname.replace(/\/$/, "").endsWith("/host")
      && (!automatic || !this.host());
    let tags: string[];
    let tag: Tag;
    const who = whoFrom(req, url);
    if (isHost) {
      const key = url.searchParams.get("key") ?? "";
      if (!/^[0-9a-fA-F]{16,128}$/.test(key)) return new Response("bad key", { status: 400 });
      const hash = await sha256(key.toLowerCase());
      const current = this.host();
      const currentTag = current?.deserializeAttachment() as Tag | null;
      if (current && currentTag?.role === "host" && currentTag.keyHash !== hash) {
        return this.refuse("taken");
      }
      current?.close(4001, "replaced");
      tags = ["host"];
      tag = { role: "host", keyHash: hash, ...(who ? { who } : {}) };
    } else {
      if (this.peers().length >= MAX_PEERS) return this.refuse("full");
      let id = 0;
      do {
        id = crypto.getRandomValues(new Uint32Array(1))[0];
      } while (id === 0 || this.ctx.getWebSockets(`id:${id}`).length > 0);
      const hintKind = automatic || url.searchParams.get("kind") === "plugin" ? "plugin" : undefined;
      tags = ["peer", `id:${id}`];
      tag = { role: "peer", id, ...(hintKind ? { kind: hintKind } : {}), ...(who ? { who } : {}) };
    }
    const [client, server] = Object.values(new WebSocketPair());
    this.ctx.acceptWebSocket(server, tags);
    server.serializeAttachment(tag);
    const hInfo = isHost ? undefined : this.hostInfo();
    this.log("join", {
      role: isHost ? "host" : "peer",
      name: url.pathname.split("/")[1],
      ...(tag.role === "peer" ? { id: tag.id } : {}),
      ...validSid(url.searchParams.get("sid")),
      ...validVer(url.searchParams.get("v")),
      ...validOs(url.searchParams.get("os")),
      ...origin(req),
      ...(hInfo ? { hostInfo: hInfo } : {}),
      auto: automatic,
      host: !!this.host(),
      peers: this.peers().length,
    });
    // Initial ICE uses free dual STUN only ($0 media cost).
    send(server, { t: "ice", servers: [...STUN_SERVERS], ...(automatic ? { role: isHost ? "host" : "peer" } : {}) });
    if (isHost) for (const p of this.peers()) send(p, { t: "host" });
    else if (!this.host()) send(server, { t: "error", code: "no-host" });
    if (isHost) this.roster();
    return new Response(null, { status: 101, webSocket: client });
  }

  async webSocketMessage(ws: WebSocket, data: string | ArrayBuffer) {
    const tag = ws.deserializeAttachment() as Tag | null;
    if (!tag) return;
    const second = Math.floor(Date.now() / 1000);
    const rate = this.#rate.get(ws);
    if (rate?.second === second) {
      // A host negotiates with up to 16 peers + trickle bursts at once; peer limits stay tight.
      if (++rate.count > (tag.role === "host" ? MAX_PER_SECOND * 3 : MAX_PER_SECOND)) {
        this.log("flood", { role: tag.role, ...(tag.role === "peer" ? { id: tag.id } : {}) });
        return ws.close(1008, "rate");
      }
    } else this.#rate.set(ws, { second, count: 1 });

    if (typeof data !== "string" || data.length > MAX_BYTES) {
      return this.log("dropped", { role: tag.role, bytes: typeof data === "string" ? data.length : data.byteLength });
    }
    let msg: Msg;
    try {
      msg = JSON.parse(data);
    } catch {
      return;
    }
    if (!msg || typeof msg !== "object") return;

    if (msg.t === "link") {
      if (tag.role === "peer" && tag.kind !== "plugin") return;
      const now = Date.now();
      const prev = this.#linkAt.get(ws);
      if (prev !== undefined && now - prev < 1_000) return;
      this.#linkAt.set(ws, now);
      const hInfo = tag.role === "peer" ? this.hostInfo() : undefined;
      this.log("link", {
        ...sanitizeLink(msg, tag.role === "host"),
        role: tag.role,
        ...(tag.role === "peer" ? { id: tag.id, ...(tag.kind ? { kind: tag.kind } : {}) } : {}),
        ...(tag.who ? { who: tag.who } : {}),
        ...(hInfo ? { hostInfo: hInfo } : {}),
      });
      return;
    }

    if (tag.role === "host") {
      const to = this.ctx.getWebSockets(`id:${msg.to}`)[0];
      if (msg.t === "offer" && typeof msg.sdp === "string") {
        if (!to || to.readyState !== WebSocket.OPEN) return;
        const peer = to.deserializeAttachment() as Tag | null;
        const servers = peer?.role === "peer" && peer.kind === "web"
          ? await iceServers(this.env) : undefined;
        // The host or listener may have left while TURN credentials were fetched.
        if (this.host() !== ws || to.readyState !== WebSocket.OPEN) return;
        send(to, { t: "offer", sdp: msg.sdp, ...(servers ? { servers } : {}),
          ...(msg.trickle === true ? { trickle: true } : {}) });
        this.log("offer", { id: msg.to, trickle: msg.trickle === true, turn: !!servers && servers.length > STUN_SERVERS.length, routes: routes(msg.sdp) });
        this.admit(to, true);
      } else if (msg.t === "deny") {
        this.log("deny", { id: msg.to });
        send(to, { t: "error", code: "denied" });
        this.admit(to, false);
      } else if (msg.t === "candidate" && this.host() === ws
        && to?.readyState === WebSocket.OPEN
        && (to.deserializeAttachment() as { in?: boolean }).in
        && typeof msg.candidate === "string" && msg.candidate.length <= 2048
        && validUfrag(msg.ufrag)) {
        send(to, { t: "candidate", candidate: msg.candidate, ufrag: msg.ufrag });
        this.log("candidate", { from: "host", id: msg.to, ...route(msg.candidate) });
      } else if (msg.t === "sources" && this.host() === ws && to?.readyState === WebSocket.OPEN
        && (to.deserializeAttachment() as { in?: boolean }).in
        && Array.isArray(msg.slots) && msg.slots.length <= 8
        && msg.slots.every((s: any) => Number.isInteger(s?.slot) && s.slot >= 1 && s.slot <= 8
          && Number.isInteger(s.peer) && s.peer >= 0)) {
        send(to, { t: "sources", slots: msg.slots.map((s: any) => ({ slot: s.slot, peer: s.peer })) });
      }
      return;
    }
    const host = this.host();
    if (msg.t === "hello") {
      const { kind, auth } = msg;
      if ((kind !== "web" && kind !== "plugin") || typeof auth !== "string" || !/^[0-9a-f]{16}$/.test(auth)) return;
      const name = kind === "web" ? cleanName(msg.name) : "";
      ws.serializeAttachment({ ...tag, kind, name });
      if (tag.in && name !== tag.name) this.roster();
      // `mix: "sources"`: this browser can play one track per person.
      const mix = kind === "web" && msg.mix === "sources" ? { mix: "sources" } : {};
      this.log("hello", { id: tag.id, kind, ...(mix.mix ? { mix: mix.mix } : {}), host: !!host });
      if (host) send(host, { t: "hello", id: tag.id, kind, auth, ...(name ? { name } : {}), ...mix });
      else send(ws, { t: "error", code: "no-host" });
    } else if (msg.t === "name" && tag.kind === "web") {
      const name = cleanName(msg.name);
      if (name !== tag.name) {
        ws.serializeAttachment({ ...tag, name });
        if (tag.in) this.roster();
      }
    } else if (msg.t === "answer" && tag.in && typeof msg.sdp === "string") {
      send(host, { t: "answer", id: tag.id, sdp: msg.sdp });
      this.log("answer", { id: tag.id, routes: routes(msg.sdp) });
    } else if (msg.t === "candidate" && tag.in
      && typeof msg.candidate === "string" && msg.candidate.length <= 2048
      && validUfrag(msg.ufrag)) {
      send(host, { t: "candidate", id: tag.id, candidate: msg.candidate, ufrag: msg.ufrag });
      this.log("candidate", { from: "peer", id: tag.id, ...route(msg.candidate) });
    }
  }

  async webSocketClose(ws: WebSocket, code: number, reason: string) {
    this.gone(ws, code);
    try {
      ws.close(code === 1005 ? 1000 : code, reason);
    } catch {
      // Already closed.
    }
  }

  async webSocketError(ws: WebSocket) {
    this.gone(ws, 1006);
  }

  gone(ws: WebSocket, code?: number) {
    const tag = ws.deserializeAttachment() as Tag | null;
    try {
      ws.serializeAttachment(null); // close and error can both fire; report once
    } catch {
      // Too late to mark; a duplicate leave is harmless.
    }
    if (tag?.role === "peer") {
      const hInfo = this.hostInfo();
      this.log("leave", {
        role: "peer",
        id: tag.id,
        ...(tag.kind ? { kind: tag.kind } : {}),
        ...(tag.who ? { who: tag.who } : {}),
        ...(hInfo ? { hostInfo: hInfo } : {}),
        admitted: !!tag.in,
        ...(code !== undefined ? { code } : {}),
        host: !!this.host(),
        peers: this.peers(ws).length,
      });
      send(this.host(), { t: "leave", id: tag.id, ...(code !== undefined ? { code } : {}) });
      if (tag.in) this.roster();
    } else if (tag?.role === "host" && !this.host(ws)) {
      this.log("leave", {
        role: "host",
        ...(tag.who ? { who: tag.who } : {}),
        ...(code !== undefined ? { code } : {}),
        peers: this.peers().length,
      });
      for (const p of this.peers()) {
        send(p, { t: "error", code: "no-host" });
        this.admit(p, false, false);
      }
      this.roster();
    }
  }

  admit(ws: WebSocket | undefined, yes: boolean, announce = true) {
    const tag = ws?.deserializeAttachment() as Tag | null;
    if (tag?.role !== "peer" || !!tag.in === yes) return;
    ws!.serializeAttachment({ ...tag, in: yes });
    if (yes) {
      const hInfo = this.hostInfo();
      this.log("admit", {
        id: tag.id,
        ...(tag.kind ? { kind: tag.kind } : {}),
        ...(tag.who ? { who: tag.who } : {}),
        ...(hInfo ? { hostInfo: hInfo } : {}),
        host: !!this.host(),
        peers: this.peers().length,
      });
    }
    if (announce) this.roster();
  }

  // Everyone gets who is in: the host (id 0) and every admitted peer, plus
  // `you`, their own id (null for the host).
  roster() {
    const host = this.host();
    const tags = this.peers().map((ws) => [ws, ws.deserializeAttachment() as Tag | null] as const);
    const peers = [
      ...(host ? [{ id: 0, kind: "host" }] : []),
      ...tags.flatMap(([, t]) => (t?.role === "peer" && t.in
        ? [{ id: t.id, kind: t.kind ?? "web", ...(t.name ? { name: t.name } : {}) }] : [])),
    ];
    send(host, { t: "roster", you: null, peers });
    for (const [ws, t] of tags) send(ws, { t: "roster", you: t?.role === "peer" ? t.id : null, peers });
  }
}
