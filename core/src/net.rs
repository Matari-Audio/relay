//! The network thread. Share: accept tagged HELLOs, stream the tx ring to
//! every live peer, and offer the same audio over WebRTC to peers that say
//! hello through signaling. Join: find the host (typed address, else mDNS),
//! HELLO it once a second and write its audio into the rx ring by frame
//! index; with no LAN host after 1.5 s, answer its WebRTC offer instead.

use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rtrb::{Consumer, Producer};
use serde_json::{Value, json};

use crate::diag;
use crate::mdns::{Mdns, hex};
use crate::playout::StreamPlayout;
use crate::rtc::{Guest, Host, Resample, resampler};
use crate::signal::{Msg, Signal};
use crate::{CHANNELS, Net, PORT, Role, SITE, Shared, Talker, tag, wire};

/// A peer that has not said HELLO for this long is dropped.
const PEER_TIMEOUT: Duration = Duration::from_secs(3);
const HELLO_EVERY: Duration = Duration::from_secs(1);
const MAX_PEERS: usize = 16;
/// Join: how long mDNS gets before we go to the internet.
const LAN_FIRST: Duration = Duration::from_millis(1_500);
/// Maximum wait while audio flows when no audio-thread wake arrives (also polls
/// incoming UDP sockets promptly without busy-spinning at 2 kHz when idle).
const TICK: Duration = Duration::from_millis(1);
/// Poll period while nobody listens: low idle CPU.
const IDLE: Duration = Duration::from_millis(10);
/// Share (LAN only): the longest a part-filled LAN PCM datagram waits for more
/// samples so tiny host blocks pack into full UDP datagrams. Never delays WebRTC.
const COALESCE: Duration = Duration::from_millis(2);
/// Periodic link-quality telemetry cadence over the existing signaling socket.
const LINK_LOG_EVERY: Duration = Duration::from_secs(15);
/// Minimum interval between transition-triggered link reports.
const LINK_LOG_MIN: Duration = Duration::from_secs(2);
const CLIENT_VER: &str = env!("CARGO_PKG_VERSION");
const CLIENT_OS: &str = std::env::consts::OS;

/// Owns the network thread; dropping it stops and joins the thread.
pub struct Link {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Link {
    /// `tx`: audio the plugin shares. `rx`: audio the plugin plays.
    pub fn spawn(shared: Arc<Shared>, tx: Consumer<f32>, rx: Producer<f32>) -> Self {
        let s = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("relay-link".into())
            .spawn(move || run(&s, tx, rx))
            .ok();
        Self { shared, thread }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.shared.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

fn run(shared: &Shared, mut tx: Consumer<f32>, mut rx: Producer<f32>) {
    shared.set_link_thread(thread::current());
    let mut session: Option<Session> = None;
    let mut key = (Role::Off, u32::MAX);
    while !shared.stop.load(Relaxed) {
        let now = (shared.role(), shared.config.load(Relaxed));
        if now != key {
            key = now;
            session = Session::open(shared, now.0);
        }
        match session.as_mut() {
            Some(s) => s.step(shared, &mut tx, &mut rx),
            None => {
                // Nothing to send to: keep the ring from filling.
                let n = tx.slots();
                if let Ok(chunk) = tx.read_chunk(n) {
                    chunk.commit_all();
                }
                if key.0 != Role::Off {
                    // Open failed (no free port, bad host): retry soon.
                    key.1 = u32::MAX;
                    thread::park_timeout(Duration::from_millis(250));
                } else {
                    thread::park_timeout(Duration::from_millis(20));
                }
                continue;
            }
        }
        let live = shared.peers.load(Relaxed) > 0;
        // Event-driven wake from audio process() via Shared::wake_link(),
        // bounded by TICK/IDLE so incoming network packets are still serviced.
        thread::park_timeout(if live { TICK } else { IDLE });
    }
}

/// The address other machines reach us on: the one the OS would route a
/// packet out of. `connect` on UDP sends nothing.
pub(crate) fn lan_ip() -> Option<std::net::IpAddr> {
    let probe = UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    probe.connect(("192.0.2.1", 9)).ok()?;
    Some(probe.local_addr().ok()?.ip())
}

struct Session {
    inst: u64,
    room_slug: String,
    sock: UdpSocket,
    role: Role,
    automatic: bool,
    discover: bool,
    next_role: Option<Role>,
    /// Deferred automatic role transition while a WebRTC session is still live
    /// (`Share` when `ice(role=host)` arrives, `Room` on `no-host`, `Join` when
    /// `ice(role=peer)` arrives on a live Share).
    pending_role: Option<Role>,
    tag: [u8; 8],
    /// Share: listeners and when each last said HELLO.
    peers: Vec<LanPeer>,
    /// Join: the host.
    host: Option<SocketAddr>,
    last_hello: Option<Instant>,
    last_audio: Option<Instant>,
    /// Outgoing packet clock.
    frame: u64,
    /// Join: next host frame expected.
    received: u64,
    synced: bool,
    receive_rate: u32,
    down: Option<((u32, u32), Resample)>,
    converted: Vec<f32>,
    buf: Vec<u8>,
    samples: Vec<f32>,
    lan_mix: Vec<f32>,
    /// Share: since when a part-filled datagram has been waiting.
    waiting: Option<Instant>,
    /// Share: advertises the room. Join: browses for it.
    mdns: Option<Mdns>,
    /// Join: the host came from mDNS, so drop it when it goes quiet.
    found: bool,
    lan_probe: Option<Instant>,
    signal: Option<Signal>,
    /// Share: internet peers.
    rtc: Option<Host>,
    /// Join: the internet path.
    guest: Option<Guest>,
    up: bool,
    hello_sent: bool,
    /// Signaling trouble, shown while no audio flows.
    trouble: Option<Net>,
    opened: Instant,
    /// Automatic peer transitions skip the 1.5 s mDNS wait (mDNS still runs in
    /// parallel and promotes LAN seamlessly when discovered).
    skip_lan_wait: bool,
    last_link_log: Option<Instant>,
    /// Last reported `(active_peers, lan_active)` signature for transition logging.
    last_link_sig: (usize, bool),
    /// Join: latest room roster from signaling `(id, slot, name, is_plugin)` excluding self.
    guest_roster: Vec<(String, usize, String, bool)>,
}

struct LanPeer {
    addr: SocketAddr,
    seen: Instant,
    playout: StreamPlayout,
    down: Option<((u32, u32), Resample)>,
}

impl Session {
    fn open(shared: &Shared, role: Role) -> Option<Self> {
        let mut s = Self::build(shared, role, true)?;
        let room = crate::slug(&Shared::text(&shared.room));
        let path = match role {
            Role::Share | Role::Room => {
                let mut key = shared.host_key.lock().unwrap_or_else(|e| e.into_inner());
                if key.is_empty() {
                    // Not via set_text: that would rebuild this session.
                    *key = crate::random_key();
                }
                let auto = if s.automatic { "&auto=1" } else { "" };
                format!("/{room}/host?key={key}{auto}&v={CLIENT_VER}&os={CLIENT_OS}")
            }
            _ if s.guest.is_some() => {
                format!("/{room}/peer?kind=plugin&v={CLIENT_VER}&os={CLIENT_OS}")
            }
            _ => return Some(s),
        };
        if !room.is_empty() {
            s.signal = Some(Signal::connect(SITE, &path, s.inst));
        }
        diag::log(
            s.inst,
            "session_open",
            json!({
                "role": format!("{:?}", s.role),
                "auto": s.automatic,
                "room": s.room_slug,
                "ver": CLIENT_VER,
                "os": CLIENT_OS,
            }),
        );
        Some(s)
    }

    /// `discover`: advertise/browse mDNS and map a router port. Off in tests.
    fn build(shared: &Shared, role: Role, discover: bool) -> Option<Self> {
        let automatic = role == Role::Room;
        let role = if automatic { Role::Share } else { role };
        shared.hosting.store(role == Role::Share, Relaxed);
        shared.peers.store(0, Relaxed);
        shared.talkers.lock().unwrap().clear();
        shared.port.store(0, Relaxed);
        shared.set_net(if role == Role::Off {
            Net::Idle
        } else {
            Net::Waiting
        });
        shared.wake_ui();
        let (sock, host) = match role {
            Role::Off | Role::Room => return None,
            // Several instances on one machine each take the next port.
            Role::Share => (
                (PORT..PORT + 16).find_map(|p| UdpSocket::bind(("0.0.0.0", p)).ok())?,
                None,
            ),
            Role::Join => {
                let peer = Shared::text(&shared.peer);
                let peer = peer.trim();
                let addr = if peer.is_empty() {
                    None
                } else if peer.contains(':') {
                    Some(peer.to_socket_addrs().ok()?.next()?)
                } else {
                    Some((peer, PORT).to_socket_addrs().ok()?.next()?)
                };
                (UdpSocket::bind(("0.0.0.0", 0)).ok()?, addr)
            }
        };
        sock.set_nonblocking(true).ok()?;
        if role == Role::Share {
            let port = sock.local_addr().ok()?.port();
            shared.port.store(u32::from(port), Relaxed);
            let ip = lan_ip().map_or_else(|| "this machine".to_owned(), |ip| ip.to_string());
            let address = if port == PORT {
                ip
            } else {
                format!("{ip}:{port}")
            };
            *shared.address.lock().unwrap_or_else(|e| e.into_inner()) = address;
            shared.wake_ui();
        }
        let room = crate::slug(&Shared::text(&shared.room));
        let tag = tag(&room, &Shared::text(&shared.password));
        let port = sock.local_addr().ok()?.port();
        let inst = diag::next_instance();
        let (mdns, mut rtc, mut guest) = match (role, host) {
            (Role::Share, _) => (
                (discover && !automatic)
                    .then(|| Mdns::advertise(&room, tag, port))
                    .flatten(),
                // Automatic rooms defer Host::new(discover) until signaling elects
                // us host, avoiding needless UPnP/PCP portmap churn when becoming peer.
                (!automatic).then(|| Host::new(discover)).flatten(),
                None,
            ),
            (_, None) => (
                discover.then(|| Mdns::browse(&room, tag)).flatten(),
                None,
                Guest::new(discover),
            ),
            _ => (None, None, None),
        };
        if let Some(h) = rtc.as_mut() {
            h.set_inst(inst);
        }
        if let Some(g) = guest.as_mut() {
            g.set_inst(inst);
        }
        Some(Self {
            inst,
            room_slug: room,
            sock,
            role,
            automatic,
            discover,
            next_role: None,
            pending_role: None,
            tag,
            peers: Vec::new(),
            host,
            last_hello: None,
            last_audio: None,
            frame: 0,
            received: 0,
            synced: false,
            receive_rate: 0,
            down: None,
            converted: Vec::new(),
            buf: vec![0; 2048],
            samples: vec![0.0; wire::MAX_FRAMES * CHANNELS],
            lan_mix: Vec::new(),
            waiting: None,
            mdns,
            found: false,
            lan_probe: None,
            signal: None,
            rtc,
            guest,
            up: false,
            hello_sent: false,
            trouble: None,
            opened: Instant::now(),
            skip_lan_wait: false,
            last_link_log: None,
            last_link_sig: (0, false),
            guest_roster: Vec::new(),
        })
    }

    /// A discovery is only a candidate until its first valid audio packet.
    fn lan_selected(&self) -> bool {
        self.host.is_some() && (!self.found || self.last_audio.is_some())
    }

    fn step(&mut self, shared: &Shared, tx: &mut Consumer<f32>, rx: &mut Producer<f32>) {
        let now = Instant::now();
        let mut recv = [0u8; 2048];
        while let Ok((n, from)) = self.sock.recv_from(&mut recv) {
            let Some(p) = wire::decode(&recv[..n]) else {
                continue;
            };
            if p.tag != self.tag {
                continue;
            }
            match (self.role, p.kind) {
                (Role::Share, wire::HELLO) => {
                    if let Some(peer) = self.peers.iter_mut().find(|p| p.addr == from) {
                        peer.seen = now;
                    } else if self.peers.len() + self.rtc.as_ref().map_or(0, Host::len) < MAX_PEERS
                    {
                        let raw_rate = shared.rate.load(Relaxed).max(8_000);
                        let rate = raw_rate as usize;
                        // 5 ms initial LAN floor (240 frames @ 48 kHz), up to 100 ms cap.
                        let min_lan = (rate / 200).max(180);
                        let max_lan = (rate / 10).max(min_lan * 2);
                        let mut playout = StreamPlayout::new(min_lan, max_lan);
                        playout.set_sample_rate(raw_rate);
                        let host_block = shared.block.load(Relaxed) as usize;
                        if host_block > 0 {
                            playout.set_block_frames(host_block);
                        }
                        self.peers.push(LanPeer {
                            addr: from,
                            seen: now,
                            playout,
                            down: None,
                        });
                    }
                }
                (Role::Share, wire::BYE) => self.peers.retain(|p| p.addr != from),
                (Role::Share, wire::AUDIO) if (8_000..=384_000).contains(&p.rate) => {
                    if let Some(peer) = self.peers.iter_mut().find(|p| p.addr == from) {
                        let rate = shared.rate.load(Relaxed);
                        let input: Vec<f32> = wire::samples(p.samples).map(finite_sample).collect();
                        self.converted.clear();
                        match resampler(&mut peer.down, p.rate, rate) {
                            Some(r) => r.run(&input, &mut self.converted),
                            None => self.converted.extend_from_slice(&input),
                        }
                        peer.playout.push_at(&self.converted, now);
                    }
                }
                (Role::Join, wire::AUDIO)
                    if Some(from) == self.host && (8_000..=384_000).contains(&p.rate) =>
                {
                    self.last_audio = Some(now);
                    if let Some(g) = self.guest.as_mut() {
                        g.close();
                    }
                    self.receive(shared, p.rate, p.frame, p.samples, rx);
                }
                _ => {}
            }
        }
        self.signaling(now);
        if let Some(role) = self.next_role.take() {
            diag::log(
                self.inst,
                "role_switch",
                json!({"from": format!("{:?}", self.role), "to": format!("{role:?}")}),
            );
            if role == Role::Room {
                if let Some(next) = Self::open(shared, role) {
                    *self = next;
                }
            } else if let Some(mut next) = Self::build(shared, role, self.discover) {
                next.inst = self.inst;
                next.automatic = true;
                next.signal = self.signal.take();
                next.up = true;
                if role == Role::Share && next.rtc.is_none() {
                    next.rtc = Host::new(self.discover);
                }
                if let Some(h) = next.rtc.as_mut() {
                    h.set_inst(next.inst);
                }
                if let Some(g) = next.guest.as_mut() {
                    g.set_inst(next.inst);
                }
                // Skip the 1.5 s mDNS delay on automatic peer election without
                // unchecked Instant subtraction; mDNS still runs in parallel.
                next.skip_lan_wait = true;
                *self = next;
            }
            return;
        }
        if self.automatic && self.up && self.role == Role::Share && self.rtc.is_none() {
            let mut host = Host::new(self.discover);
            if let Some(h) = host.as_mut() {
                h.set_inst(self.inst);
            }
            self.rtc = host;
        }
        if self.automatic
            && self.discover
            && self.up
            && self.role == Role::Share
            && self.mdns.is_none()
        {
            let room = crate::slug(&Shared::text(&shared.room));
            self.mdns = Mdns::advertise(
                &room,
                self.tag,
                self.sock.local_addr().map_or(PORT, |a| a.port()),
            );
        }
        match self.role {
            Role::Share => {
                self.peers.retain(|p| now - p.seen < PEER_TIMEOUT);
                let mut talkers = shared.talkers.lock().unwrap();
                let before: Vec<(String, usize, String, bool)> = talkers
                    .iter()
                    .map(|t| (t.id.clone(), t.slot, t.name.clone(), t.plugin))
                    .collect();
                talkers.retain(|t| {
                    !t.id.starts_with("lan:")
                        || self.peers.iter().any(|p| t.id == format!("lan:{}", p.addr))
                });
                for (slot, peer) in self.peers.iter().enumerate() {
                    let id = format!("lan:{}", peer.addr);
                    if !talkers.iter().any(|t| t.id == id) {
                        talkers.push(Talker {
                            id,
                            slot: slot + 1,
                            name: format!("Plugin {}", peer.addr),
                            plugin: true,
                            stereo: false,
                            active: false,
                            peak: [0.0; CHANNELS],
                            gain_db: 0.0,
                            muted: false,
                        });
                    }
                }
                let host_block = shared.block.load(Relaxed) as usize;
                let host_rate = shared.rate.load(Relaxed);
                for peer in &mut self.peers {
                    if host_rate > 0 {
                        peer.playout.set_sample_rate(host_rate);
                    }
                    if host_block > 0 {
                        peer.playout.set_block_frames(host_block);
                    }
                }
                let internet = self.rtc.as_mut().map_or(0, |h| {
                    h.set_host_block(host_block, host_rate);
                    h.poll(now);
                    for (id, candidate, ufrag) in h.trickle() {
                        if let Some(signal) = &self.signal {
                            let to: Value = serde_json::from_str(&id).unwrap_or(Value::Null);
                            signal.send(&json!({"t":"candidate", "to":to, "candidate":candidate, "ufrag":ufrag}));
                        }
                    }
                    h.sync_talkers(&mut talkers);
                    let cap = shared.bitrate_cap.load(Relaxed);
                    h.set_cap(if cap == 0 { crate::MAX_BPS } else { cap });
                    shared.put(&shared.bitrate, h.bitrate());
                    h.live()
                });
                if self.rtc.is_none() {
                    talkers.retain(|t| t.id.starts_with("lan:"));
                }
                let changed = talkers.len() != before.len()
                    || talkers.iter().zip(&before).any(|(t, b)| {
                        t.id != b.0 || t.slot != b.1 || t.name != b.2 || t.plugin != b.3
                    });
                drop(talkers);
                if changed {
                    shared.wake_ui();
                }
                if self.automatic
                    && self.pending_role == Some(Role::Join)
                    && self.rtc.as_ref().is_none_or(|h| h.len() == 0)
                {
                    self.pending_role = None;
                    self.next_role = Some(Role::Join);
                }
                shared.put(&shared.peers, (self.peers.len() + internet) as u32);
                shared.set_net(if !self.peers.is_empty() {
                    Net::Lan
                } else if internet > 0 {
                    Net::Internet
                } else {
                    self.trouble.unwrap_or(Net::Waiting)
                });
                shared
                    .talking
                    .store(self.rtc.as_ref().map_or(0, Host::talking) as u32, Relaxed);
                self.send(shared, tx, rx, now);
                let active = internet > 0
                    || self.rtc.as_ref().is_some_and(|h| h.len() > 0)
                    || !self.peers.is_empty();
                self.report_link(
                    shared,
                    now,
                    (internet, !self.peers.is_empty()),
                    active,
                    false,
                );
            }
            Role::Join => {
                if self.host.is_none()
                    && let Some(addr) = self.mdns.as_ref().and_then(Mdns::found)
                {
                    // The LAN wins: lossless, and no double audio.
                    self.host = Some(addr);
                    self.found = true;
                    self.last_audio = None;
                    self.lan_probe = Some(now);
                }
                if self.found
                    && self
                        .last_audio
                        .or(self.lan_probe)
                        .is_some_and(|t| now - t > PEER_TIMEOUT)
                {
                    // Found host went quiet: back to looking, internet included.
                    (self.host, self.found, self.hello_sent) = (None, false, false);
                }
                if self.last_hello.is_none_or(|t| now - t >= HELLO_EVERY) {
                    self.last_hello = Some(now);
                    self.control(wire::HELLO);
                }
                let fresh =
                    |t: Option<Instant>| t.is_some_and(|t| now - t < Duration::from_millis(500));
                let lan = self.host.is_some() && fresh(self.last_audio);
                let mut internet = false;
                if let (false, Some(g)) = (self.lan_selected(), self.guest.as_mut()) {
                    let cap = shared.bitrate_cap.load(Relaxed);
                    shared.put(
                        &shared.bitrate,
                        g.set_cap(if cap == 0 { crate::MAX_BPS } else { cap }),
                    );
                    if g.poll(now, shared.rate.load(Relaxed), rx) {
                        self.hello_sent = false;
                        if let Some(role) = self.pending_role.take()
                            && self.automatic
                        {
                            self.next_role = Some(match role {
                                Role::Share if self.up => Role::Share,
                                _ => Role::Room,
                            });
                        }
                    }
                    for (candidate, ufrag) in g.trickle() {
                        if let Some(signal) = &self.signal {
                            signal.send(
                                &json!({"t":"candidate", "candidate":candidate, "ufrag":ufrag}),
                            );
                        }
                    }
                    internet = g.live();
                }
                shared.put(&shared.peers, u32::from(lan || internet));
                if shared.net() != Net::RateMismatch || !lan {
                    shared.set_net(if lan {
                        Net::Lan
                    } else if internet {
                        Net::Internet
                    } else {
                        self.trouble.unwrap_or(Net::Waiting)
                    });
                }
                self.send(shared, tx, rx, now);
                let active = internet || lan;
                {
                    let live_guest = self.guest.as_ref().is_some_and(Guest::has_session);
                    if self.trouble == Some(Net::Denied) || (!self.up && !live_guest) {
                        self.guest_roster.clear();
                    }
                    let mut talkers = shared.talkers.lock().unwrap();
                    let before: Vec<(String, usize, String, bool)> = talkers
                        .iter()
                        .map(|t| (t.id.clone(), t.slot, t.name.clone(), t.plugin))
                        .collect();
                    talkers.retain(|t| self.guest_roster.iter().any(|(id, _, _, _)| id == &t.id));
                    for (id, slot, name, plugin) in &self.guest_roster {
                        match talkers.iter_mut().find(|t| &t.id == id) {
                            Some(t) => {
                                t.slot = *slot;
                                t.name.clone_from(name);
                                t.plugin = *plugin;
                            }
                            None => {
                                talkers.push(Talker {
                                    id: id.clone(),
                                    slot: *slot,
                                    name: name.clone(),
                                    plugin: *plugin,
                                    stereo: false,
                                    active: false,
                                    peak: [0.0; CHANNELS],
                                    gain_db: 0.0,
                                    muted: false,
                                });
                            }
                        }
                    }
                    let changed = talkers.len() != before.len()
                        || talkers.iter().zip(&before).any(|(t, b)| {
                            t.id != b.0 || t.slot != b.1 || t.name != b.2 || t.plugin != b.3
                        });
                    drop(talkers);
                    if changed {
                        shared.wake_ui();
                    }
                }
                self.report_link(shared, now, (usize::from(internet), lan), active, lan);
            }
            Role::Off | Role::Room => {}
        }
    }

    /// Report host or guest link quality locally and over the existing signaling
    /// socket on live/LAN transitions (throttled) and every `LINK_LOG_EVERY` while
    /// active. Idle sessions send nothing so the signaling Durable Object hibernates.
    fn report_link(
        &mut self,
        shared: &Shared,
        now: Instant,
        sig: (usize, bool),
        active: bool,
        lan: bool,
    ) {
        let changed = sig != self.last_link_sig;
        let due = if changed {
            self.last_link_log
                .is_none_or(|t| now.saturating_duration_since(t) >= LINK_LOG_MIN)
        } else if active {
            let since = self.last_link_log.unwrap_or(self.opened);
            now.saturating_duration_since(since) >= LINK_LOG_EVERY
        } else {
            false
        };
        if !due {
            return;
        }
        let rate = shared.rate.load(Relaxed);
        let underruns = shared.underruns.load(Relaxed);
        let msg = match self.role {
            Role::Share => self
                .rtc
                .as_mut()
                .map(|h| h.link_stats(rate, self.peers.len(), underruns)),
            Role::Join => self
                .guest
                .as_mut()
                .map(|g| g.link_stats(rate, shared.latency.load(Relaxed), underruns, lan)),
            Role::Off | Role::Room => None,
        };
        if let Some(msg) = msg {
            self.last_link_log = Some(now);
            self.last_link_sig = sig;
            diag::log(self.inst, "link", msg.clone());
            if self.up
                && let Some(signal) = self.signal.as_ref()
            {
                signal.send(&msg);
            }
        }
    }

    /// Handle what signaling says; Join also says hello when it is time.
    fn signaling(&mut self, now: Instant) {
        let lan_selected = self.lan_selected();
        let Some(signal) = self.signal.as_ref() else {
            return;
        };
        let auth = hex(self.tag);
        for msg in signal.inbox.try_iter() {
            let v: Value = match msg {
                Msg::Up => {
                    if self.trouble == Some(Net::Offline) {
                        self.trouble = None;
                    }
                    continue;
                }
                Msg::Down => {
                    self.up = false;
                    self.trouble = Some(self.trouble.unwrap_or(Net::Offline));
                    if !self.guest.as_ref().is_some_and(Guest::has_session) {
                        self.guest_roster.clear();
                    }
                    continue;
                }
                Msg::Text(t) => serde_json::from_str(&t).unwrap_or_default(),
            };
            let s = |k: &str| v[k].as_str().unwrap_or_default();
            // Peer ids are numbers; we only compare them.
            let id = v["id"].to_string();
            match (s("t"), self.rtc.as_mut(), self.guest.as_mut()) {
                // Each connect starts with `ice`: whatever went wrong before
                // is over, and a joiner says hello unless it already has a live
                // WebRTC session (a transient signaling drop must not tear down
                // playing P2P audio).
                // ponytail: TURN servers in it are unused; str0m has no TURN client.
                ("ice", ..) => {
                    let has_live = match self.role {
                        Role::Share => self.rtc.as_ref().is_some_and(|h| h.live() > 0),
                        Role::Join => self.guest.as_ref().is_some_and(Guest::has_session),
                        Role::Off | Role::Room => false,
                    };
                    self.trouble = None;
                    self.up = true;
                    if !has_live {
                        self.pending_role = None;
                        self.hello_sent = false;
                        if self.automatic && s("role") == "peer" && self.role == Role::Share {
                            self.next_role = Some(Role::Join);
                        } else if self.automatic && s("role") == "host" && self.role == Role::Join {
                            self.next_role = Some(Role::Share);
                        } else if self.automatic && self.role == Role::Share && self.rtc.is_none() {
                            let mut host = Host::new(self.discover);
                            if let Some(h) = host.as_mut() {
                                h.set_inst(self.inst);
                            }
                            self.rtc = host;
                        }
                    } else {
                        if self.automatic && s("role") == "host" && self.role == Role::Join {
                            self.pending_role = Some(Role::Share);
                        } else if self.automatic && s("role") == "peer" && self.role == Role::Share
                        {
                            self.pending_role = Some(Role::Join);
                        } else {
                            self.pending_role = None;
                        }
                        diag::log(
                            self.inst,
                            "signal_event",
                            json!({
                                "kind": "ice_kept_live",
                                "role": format!("{:?}", self.role),
                                "pendingRole": self.pending_role.map(|r| format!("{r:?}")),
                            }),
                        );
                    }
                }
                ("error", ..) => match s("code") {
                    "taken" => {
                        self.trouble = Some(Net::Taken);
                        diag::log(self.inst, "signal_event", json!({"kind": "taken"}));
                    }
                    "denied" => {
                        self.trouble = Some(Net::Denied);
                        diag::log(self.inst, "signal_event", json!({"kind": "denied"}));
                    }
                    // Hold the hello until `host`: one sent now would reach
                    // a host that arrives meanwhile, and so would the one
                    // after `host`, and two offers cross. If WebRTC audio is
                    // still live (transient host WS blip), defer promotion.
                    "no-host" => {
                        self.up = false;
                        let live_guest = self.guest.as_ref().is_some_and(Guest::has_session);
                        diag::log(
                            self.inst,
                            "signal_event",
                            json!({"kind": "no-host", "keptLive": live_guest}),
                        );
                        if self.automatic && self.role == Role::Join {
                            if live_guest {
                                self.pending_role = Some(Role::Room);
                            } else {
                                self.next_role = Some(Role::Room);
                            }
                        }
                    }
                    // full: wait for a reconnect's `ice`.
                    code => {
                        diag::log(
                            self.inst,
                            "signal_event",
                            json!({"kind": "error", "code": code}),
                        );
                    }
                },
                ("hello", Some(h), _) if h.awaiting(&id) => {}
                ("roster", Some(h), _) => {
                    let slots = v["peers"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .enumerate()
                        .filter_map(|(slot, peer)| {
                            peer["id"].as_u64().map(|id| {
                                (
                                    id.to_string(),
                                    slot,
                                    peer["name"].as_str().unwrap_or_default().to_string(),
                                )
                            })
                        })
                        .collect::<Vec<_>>();
                    h.roster(&slots);
                }
                ("roster", None, _)
                    if self.role == Role::Join && self.trouble != Some(Net::Denied) =>
                {
                    let you = v["you"].as_u64();
                    self.guest_roster = v["peers"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .enumerate()
                        .filter_map(|(slot, peer)| {
                            let id = peer["id"].as_u64()?;
                            if you == Some(id) {
                                return None;
                            }
                            let kind = peer["kind"].as_str().unwrap_or("web");
                            let raw_name = peer["name"].as_str().unwrap_or_default();
                            let slot = slot.max(1);
                            let (name, plugin) = match kind {
                                "host" => ("Host".to_owned(), true),
                                "plugin" => (
                                    if raw_name.is_empty() {
                                        format!("Plugin {slot}")
                                    } else {
                                        raw_name.to_owned()
                                    },
                                    true,
                                ),
                                _ => (raw_name.to_owned(), false),
                            };
                            Some((id.to_string(), slot, name, plugin))
                        })
                        .collect();
                }
                ("hello", Some(h), _) => {
                    let full = self.peers.len() + h.len() >= MAX_PEERS;
                    let offer = (s("auth") == auth && !full)
                        .then(|| h.offer_named(&id, s("kind") == "web", s("name"), now))
                        .flatten();
                    signal.send(&match offer {
                        Some(sdp) => {
                            json!({"t": "offer", "to": v["id"], "sdp": sdp, "trickle": true})
                        }
                        None => json!({"t": "deny", "to": v["id"]}),
                    });
                }
                ("answer", Some(h), _) => h.answer(&id, s("sdp")),
                ("candidate", Some(h), _) => h.candidate(&id, s("candidate"), s("ufrag")),
                ("candidate", _, Some(g)) => g.candidate(s("candidate"), s("ufrag")),
                ("leave", Some(h), _) => {
                    let code = v["code"].as_u64();
                    if matches!(code, Some(1006 | 4002)) && h.has_session(&id) {
                        diag::log(
                            self.inst,
                            "signal_event",
                            json!({"kind": "leave_kept_live", "id": id, "code": code}),
                        );
                    } else {
                        diag::log(
                            self.inst,
                            "peer_drop",
                            json!({"id": id, "reason": "signal_leave", "code": code}),
                        );
                        h.leave(&id);
                    }
                }
                ("host", ..) => {
                    self.up = true;
                    self.pending_role = None;
                    if !self.guest.as_ref().is_some_and(Guest::has_session) {
                        self.hello_sent = false;
                    } else {
                        diag::log(self.inst, "signal_event", json!({"kind": "host_kept_live"}));
                    }
                }
                ("offer", _, Some(g)) if !lan_selected => {
                    if let Some(sdp) = g.offer(s("sdp"), now) {
                        signal.send(&json!({"t": "answer", "sdp": sdp}));
                    }
                }
                _ => {}
            }
        }
        let lan_had_its_chance =
            self.skip_lan_wait || now.saturating_duration_since(self.opened) >= LAN_FIRST;
        if self.role == Role::Join
            && self.up
            && !self.hello_sent
            && self.next_role.is_none()
            && !lan_selected
            && lan_had_its_chance
        {
            self.hello_sent = true;
            signal.send(&json!({"t": "hello", "kind": "plugin", "auth": auth}));
        }
    }

    fn control(&mut self, kind: u8) {
        if let Some(host) = self.host {
            wire::encode(&mut self.buf, kind, self.tag, 0, 0, &[]);
            let _ = self.sock.send_to(&self.buf, host);
        }
    }

    /// Drain the plugin's input; Share broadcasts, Join sends upstream.
    fn send(
        &mut self,
        shared: &Shared,
        tx: &mut Consumer<f32>,
        rx: &mut Producer<f32>,
        now: Instant,
    ) {
        let rate = shared.rate.load(Relaxed);
        let lan_selected = self.lan_selected();
        if self.role == Role::Share
            && self.peers.is_empty()
            && self.rtc.as_ref().is_none_or(|h| h.live() == 0)
        {
            // Discard unheard audio in one chunk, without copying or mixing it.
            let n = tx.slots();
            if let Ok(chunk) = tx.read_chunk(n) {
                chunk.commit_all();
                self.frame += (n / CHANNELS) as u64;
            }
            self.waiting = None;
            if let Some(h) = self.rtc.as_mut() {
                h.audio(&[], &[], rate, now); // clear the previous listener's PCM
            }
            return;
        }
        let lan_active = (self.role == Role::Share && !self.peers.is_empty())
            || (self.role == Role::Join && lan_selected);
        loop {
            let n = (tx.slots() / CHANNELS).min(wire::MAX_FRAMES);
            if n == 0 {
                self.waiting = None;
                return;
            }
            // Only coalesce tiny host blocks for raw LAN UDP datagrams; never
            // stall WebRTC audio (Opus/SRC handle exact framing immediately).
            if lan_active
                && n < wire::MAX_FRAMES
                && now - *self.waiting.get_or_insert(now) < COALESCE
            {
                return;
            }
            self.waiting = None;
            let Ok(chunk) = tx.read_chunk(n * CHANNELS) else {
                return;
            };
            let (a, b) = chunk.as_slices();
            self.samples[..a.len()].copy_from_slice(a);
            self.samples[a.len()..a.len() + b.len()].copy_from_slice(b);
            chunk.commit_all();
            if self.role == Role::Share {
                self.lan_mix.resize(n * CHANNELS, 0.0);
                self.lan_mix.fill(0.0);
                let mut talkers = shared.talkers.lock().unwrap();
                for peer in &mut self.peers {
                    let Some(t) = talkers
                        .iter_mut()
                        .find(|t| t.id == format!("lan:{}", peer.addr))
                    else {
                        continue;
                    };
                    let gain = if t.muted {
                        0.0
                    } else {
                        10.0_f32.powf(t.gain_db.clamp(-24.0, 12.0) / 20.0)
                    };
                    peer.playout
                        .mix_into(&mut self.lan_mix, gain, &mut t.peak, &mut t.stereo);
                    t.active = peer.playout.active();
                }
                // Return sources' meters: wake the editor while they show something.
                let hot = talkers.iter().any(|t| t.peak.iter().any(|p| *p > 0.001));
                drop(talkers);
                if hot {
                    shared.wake_ui();
                }
                if let Some(h) = self.rtc.as_mut() {
                    h.talk_back(n, rate, rx, &self.lan_mix);
                    h.audio(&self.samples[..n * CHANNELS], &self.lan_mix, rate, now);
                } else if !self.peers.is_empty()
                    && let Ok(chunk) = rx.write_chunk_uninit(self.lan_mix.len())
                {
                    chunk.fill_from_iter(self.lan_mix.iter().copied());
                }
            } else if !lan_selected && let Some(g) = self.guest.as_mut() {
                g.audio(&self.samples[..n * CHANNELS], rate, now);
            }
            if self.role == Role::Share && !self.peers.is_empty()
                || self.role == Role::Join && lan_selected
            {
                wire::encode(
                    &mut self.buf,
                    wire::AUDIO,
                    self.tag,
                    rate,
                    self.frame,
                    &self.samples[..n * CHANNELS],
                );
                if let Some(host) = self.host {
                    let _ = self.sock.send_to(&self.buf, host);
                } else {
                    for peer in &self.peers {
                        let _ = self.sock.send_to(&self.buf, peer.addr);
                    }
                }
            }
            self.frame += n as u64;
        }
    }

    /// Join: place a packet at its frame index. Late packets are dropped,
    /// small gaps become silence, a big jump (host restarted) resyncs.
    fn receive(
        &mut self,
        shared: &Shared,
        rate: u32,
        frame: u64,
        bytes: &[u8],
        rx: &mut Producer<f32>,
    ) {
        if !(8_000..=384_000).contains(&rate) {
            return;
        }
        if self.receive_rate != rate {
            self.receive_rate = rate;
            self.synced = false;
        }
        let n = (bytes.len() / (4 * CHANNELS)) as u64;
        let max_gap = u64::from(rate / 10);
        if !self.synced
            || frame > self.received + max_gap
            || frame + u64::from(rate) < self.received
        {
            self.synced = true;
            self.received = frame;
        }
        if frame + n <= self.received {
            return;
        }
        let gap = frame.saturating_sub(self.received) as usize * CHANNELS;
        let skip = self.received.saturating_sub(frame) as usize * CHANNELS;
        let input: Vec<f32> = std::iter::repeat_n(0.0, gap)
            .chain(wire::samples(bytes).skip(skip).map(finite_sample))
            .collect();
        self.converted.clear();
        match resampler(&mut self.down, rate, shared.rate.load(Relaxed)) {
            Some(r) => r.run(&input, &mut self.converted),
            None => self.converted.extend_from_slice(&input),
        }
        // A full ring means playout is stalled; it trims itself when it resumes.
        if let Ok(chunk) = rx.write_chunk_uninit(self.converted.len()) {
            chunk.fill_from_iter(self.converted.iter().copied());
        }
        self.received = frame + n;
    }
}

fn finite_sample(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-8.0, 8.0)
    } else {
        0.0
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.role == Role::Join {
            self.control(wire::BYE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(
        role: Role,
        room: &str,
        peer: &str,
    ) -> (Arc<Shared>, Link, Producer<f32>, Consumer<f32>) {
        let shared = Shared::new();
        shared.rate.store(48_000, Relaxed);
        shared.set_text(&shared.room, room);
        shared.set_text(&shared.peer, peer);
        shared.set_role(role);
        let ((tx_in, tx_out), (rx_in, rx_out)) = crate::rings();
        let link = Link::spawn(Arc::clone(&shared), tx_out, rx_in);
        (shared, link, tx_in, rx_out)
    }

    fn wait(mut done: impl FnMut() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            if done() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn automatic_room_uses_the_elected_role_and_re_elects_after_host_leaves() {
        let shared = Shared::new();
        shared.rate.store(48_000, Relaxed);
        let mut session = Session::build(&shared, Role::Room, false).unwrap();
        let (out, from_plugin) = std::sync::mpsc::channel();
        let (to_plugin, inbox) = std::sync::mpsc::channel();
        session.signal = Some(Signal { out, inbox });
        let ((_, mut tx), (mut rx, _)) = crate::rings();
        to_plugin
            .send(Msg::Text(json!({"t": "ice", "role": "peer"}).to_string()))
            .unwrap();
        session.step(&shared, &mut tx, &mut rx);
        assert_eq!(session.role, Role::Join);
        assert!(session.automatic);
        assert!(!shared.hosting.load(Relaxed));
        session.step(&shared, &mut tx, &mut rx);
        let hello: Value = serde_json::from_str(&from_plugin.try_recv().unwrap()).unwrap();
        assert_eq!(
            hello["t"], "hello",
            "room automatically starts two-way negotiation"
        );
        // The existing automatic socket can reconnect and be elected host.
        to_plugin
            .send(Msg::Text(json!({"t": "ice", "role": "host"}).to_string()))
            .unwrap();
        session.step(&shared, &mut tx, &mut rx);
        assert_eq!(session.role, Role::Share);
        assert!(shared.hosting.load(Relaxed));
        assert!(session.signal.is_some(), "role change preserves signaling");
        to_plugin
            .send(Msg::Text(json!({"t": "ice", "role": "peer"}).to_string()))
            .unwrap();
        session.step(&shared, &mut tx, &mut rx);
        to_plugin
            .send(Msg::Text(
                json!({"t": "error", "code": "no-host"}).to_string(),
            ))
            .unwrap();
        session.signaling(Instant::now());
        assert_eq!(
            session.next_role,
            Some(Role::Room),
            "departed host triggers a fresh election"
        );
    }

    #[test]
    fn lan_mixed_rates_send_and_receive_in_both_directions() {
        for (host_rate, join_rate) in [(96_000, 48_000), (44_100, 96_000), (48_000, 192_000)] {
            let hs = Shared::new();
            hs.rate.store(host_rate, Relaxed);
            let mut host = Session::build(&hs, Role::Share, false).unwrap();
            let js = Shared::new();
            js.rate.store(join_rate, Relaxed);
            js.set_text(
                &js.peer,
                &host
                    .sock
                    .local_addr()
                    .unwrap()
                    .to_string()
                    .replace("0.0.0.0", "127.0.0.1"),
            );
            let mut join = Session::build(&js, Role::Join, false).unwrap();
            let ((mut send, mut htx), (mut hrx, mut host_hear)) = crate::rings();
            let ((mut back, mut jtx), (mut jrx, mut join_hear)) = crate::rings();
            let (mut hf, mut jf) = (0, 0);
            let (mut hout, mut jout) = (Vec::new(), Vec::new());
            for _ in 0..100 {
                // Equal wall-clock intervals, with enough frames for UDP coalescing.
                for (rate, frame, tx) in [
                    (host_rate, &mut hf, &mut send),
                    (join_rate, &mut jf, &mut back),
                ] {
                    let n = rate as usize / 50;
                    tx.write_chunk_uninit(n * CHANNELS).unwrap().fill_from_iter(
                        (*frame..*frame + n).flat_map(|i| {
                            let x = (i as f32 * 500.0 * std::f32::consts::TAU / rate as f32).sin()
                                * 0.5;
                            [x, -x]
                        }),
                    );
                    *frame += n;
                }
                host.step(&hs, &mut htx, &mut hrx);
                join.step(&js, &mut jtx, &mut jrx);
                for (rx, out) in [(&mut host_hear, &mut hout), (&mut join_hear, &mut jout)] {
                    let chunk = rx.read_chunk(rx.slots()).unwrap();
                    let (a, b) = chunk.as_slices();
                    out.extend(a.iter().chain(b).copied());
                    chunk.commit_all();
                }
            }
            assert_eq!((hs.net(), js.net()), (Net::Lan, Net::Lan));
            for (rate, out) in [(host_rate, hout), (join_rate, jout)] {
                assert!(out.len() > rate as usize, "audio arrived at {rate}");
                let tail = &out[out.len() - rate as usize / 5..];
                let (mut sin, mut cos) = (0.0, 0.0);
                for (i, pair) in tail.as_chunks::<CHANNELS>().0.iter().enumerate() {
                    assert!(
                        (pair[0] + pair[1]).abs() < 1e-5,
                        "stereo preserved at {rate}"
                    );
                    let phase = i as f64 * 500.0 * std::f64::consts::TAU / f64::from(rate);
                    sin += f64::from(pair[0]) * phase.sin();
                    cos += f64::from(pair[0]) * phase.cos();
                }
                let amplitude = 2.0 * sin.hypot(cos) / (tail.len() / CHANNELS) as f64;
                assert!(
                    (0.48..0.52).contains(&amplitude),
                    "{host_rate}/{join_rate}, output {rate}: amplitude {amplitude}"
                );
            }
        }
    }

    #[test]
    fn discovered_lan_host_is_not_live_until_audio_arrives() {
        let shared = Shared::new();
        shared.rate.store(48_000, Relaxed);
        let mut join = Session::build(&shared, Role::Join, false).unwrap();
        join.host = Some("127.0.0.1:9".parse().unwrap());
        join.found = true;
        join.lan_probe = Some(Instant::now());
        let (out, from_join) = std::sync::mpsc::channel();
        let (to_join, inbox) = std::sync::mpsc::channel();
        join.signal = Some(Signal { out, inbox });
        join.up = true;
        join.opened -= LAN_FIRST;
        let ((_, mut tx), (mut rx, _)) = crate::rings();
        join.step(&shared, &mut tx, &mut rx);
        let hello: Value = serde_json::from_str(&from_join.try_recv().unwrap()).unwrap();
        assert_eq!(
            hello["t"], "hello",
            "LAN probe must not block internet negotiation"
        );
        let mut host = Host::new(false).unwrap();
        let sdp = host.offer("join", false, Instant::now()).unwrap();
        to_join
            .send(Msg::Text(json!({"t": "offer", "sdp": sdp}).to_string()))
            .unwrap();
        join.step(&shared, &mut tx, &mut rx);
        let answer: Value = serde_json::from_str(&from_join.try_recv().unwrap()).unwrap();
        assert_eq!(
            answer["t"], "answer",
            "internet offer accepted during LAN probe"
        );
        assert_eq!(shared.peers.load(Relaxed), 0);
        assert_eq!(shared.net(), Net::Waiting);
        join.lan_probe = Some(Instant::now() - PEER_TIMEOUT - Duration::from_millis(1));
        join.step(&shared, &mut tx, &mut rx);
        assert!(
            join.host.is_none(),
            "unreachable discovery releases the internet path"
        );
        assert!(!join.hello_sent, "internet negotiation can retry");
    }

    #[test]
    fn share_without_listeners_discards_audio_until_a_peer_arrives() {
        let shared = Shared::new();
        shared.rate.store(48_000, Relaxed);
        let mut host = Session::build(&shared, Role::Share, false).unwrap();
        let ((mut send, mut tx), (mut rx, heard)) = crate::rings();
        let now = Instant::now();
        // An unanswered offer still has no listener to encode for.
        host.rtc
            .as_mut()
            .unwrap()
            .offer("pending", true, now)
            .unwrap();
        let n = wire::MAX_FRAMES * CHANNELS * 4;
        send.write_chunk_uninit(n)
            .unwrap()
            .fill_from_iter(std::iter::repeat_n(0.5, n));
        host.send(&shared, &mut tx, &mut rx, now);
        assert_eq!(tx.slots(), 0);
        assert_eq!(heard.slots(), 0);
        assert!(host.lan_mix.is_empty());
        assert_eq!(host.frame, (n / CHANNELS) as u64);

        let peer = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        peer.set_nonblocking(true).unwrap();
        host.peers.push(LanPeer {
            addr: peer.local_addr().unwrap(),
            seen: now,
            playout: StreamPlayout::new(240, 4_800),
            down: None,
        });
        send.write_chunk_uninit(wire::MAX_FRAMES * CHANNELS)
            .unwrap()
            .fill_from_iter(std::iter::repeat(0.25));
        host.send(&shared, &mut tx, &mut rx, now);
        let mut buf = [0; 2048];
        let (n, _) = peer.recv_from(&mut buf).unwrap();
        let packet = wire::decode(&buf[..n]).unwrap();
        assert_eq!(packet.kind, wire::AUDIO);
        assert!(wire::samples(packet.samples).all(|s| s == 0.25));
    }

    /// Share → Join over loopback: the joiner gets the exact samples, a
    /// stranger with the wrong room gets nothing.
    #[test]
    fn share_to_join_on_loopback() {
        let (host, _h, mut send, mut host_hear) = link(Role::Share, "room-a", "");
        assert!(wait(|| host.port.load(Relaxed) != 0));
        let port = host.port.load(Relaxed);
        let (_, _j, mut return_audio, mut hear) =
            link(Role::Join, "room-a", &format!("127.0.0.1:{port}"));
        let (_, _x, _, stranger) = link(Role::Join, "room-b", &format!("127.0.0.1:{port}"));
        assert!(
            wait(|| host.peers.load(Relaxed) == 1),
            "joiner registered, stranger not"
        );

        let sent: Vec<f32> = (0..4_800).map(|i| (i as f32 * 0.01).sin()).collect();
        let chunk = send.write_chunk_uninit(sent.len()).unwrap();
        chunk.fill_from_iter(sent.iter().copied());
        assert!(wait(|| hear.slots() >= sent.len()));
        let got = hear.read_chunk(sent.len()).unwrap();
        let (a, b) = got.as_slices();
        assert_eq!([a, b].concat(), sent);
        assert_eq!(stranger.slots(), 0);
        let chunk = return_audio.write_chunk_uninit(sent.len()).unwrap();
        chunk.fill_from_iter(std::iter::repeat(0.25));
        assert!(
            wait(|| {
                if let Ok(chunk) = send.write_chunk_uninit(360) {
                    chunk.fill_from_iter(std::iter::repeat_n(0.0, 360));
                }
                if let Ok(chunk) = host_hear.read_chunk(host_hear.slots()) {
                    let (a, b) = chunk.as_slices();
                    let heard = a.iter().chain(b).any(|s| (*s - 0.25).abs() < 1e-6);
                    chunk.commit_all();
                    return heard;
                }
                false
            }),
            "LAN return reached Share"
        );
    }

    /// Share → Join over WebRTC, both at 44.1 kHz (so both resamplers run),
    /// signaling relayed in-process the way the Durable Object would. The
    /// joiner hears the host's sine at its level.
    #[test]
    fn share_to_join_over_webrtc() {
        use crate::signal::Msg;
        use std::sync::mpsc;

        let side = |role| {
            let shared = Shared::new();
            shared.rate.store(44_100, Relaxed);
            shared.set_text(&shared.room, "rtc-room");
            shared.set_role(role);
            let mut s = Session::build(&shared, role, false).unwrap();
            let (out, from) = mpsc::channel();
            let (to, inbox) = mpsc::channel();
            s.signal = Some(Signal { out, inbox });
            to.send(Msg::Text(r#"{"t":"ice","servers":[]}"#.into()))
                .unwrap();
            (shared, s, from, to)
        };
        let (hs, mut host, from_host, to_host) = side(Role::Share);
        let (js, mut join, from_join, to_join) = side(Role::Join);
        hs.bitrate_cap.store(192_000, Relaxed);
        js.bitrate_cap.store(192_000, Relaxed);
        join.opened -= LAN_FIRST;
        let ((mut send, mut htx), (mut hrx, mut host_hear)) = crate::rings();
        let ((mut return_audio, mut jtx), (mut jrx, mut hear)) = crate::rings();

        let start = Instant::now();
        let (mut pushed, mut returned, mut heard, mut returned_heard) =
            (0usize, 0usize, Vec::<f32>::new(), Vec::<f32>::new());
        let (mut offers, mut quality_step) = (0, 0);
        let (mut host_links, mut join_links) = (Vec::new(), Vec::new());
        let ceilings = [64_000, 128_000, 192_000, 510_000];
        // Debug builds run the codec well below real time; give them room.
        while start.elapsed() < Duration::from_secs(20)
            && (heard.len() < 55_125
                || returned_heard.len() < 55_125
                || quality_step < ceilings.len())
        {
            host.step(&hs, &mut htx, &mut hrx);
            join.step(&js, &mut jtx, &mut jrx);
            if quality_step < ceilings.len()
                && heard.len() >= 11_025 * (quality_step + 1)
                && returned_heard.len() >= 11_025 * (quality_step + 1)
            {
                let cap = ceilings[quality_step];
                hs.bitrate_cap.store(cap, Relaxed);
                js.bitrate_cap.store(cap, Relaxed);
                host.step(&hs, &mut htx, &mut hrx);
                join.step(&js, &mut jtx, &mut jrx);
                assert!(hs.bitrate.load(Relaxed) <= cap);
                assert!(
                    (32_000..=cap).contains(&js.bitrate.load(Relaxed)),
                    "guest BWE bitrate {} outside 32k..={cap}",
                    js.bitrate.load(Relaxed)
                );
                assert_eq!((hs.net(), js.net()), (Net::Internet, Net::Internet));
                quality_step += 1;
            }
            for m in from_join.try_iter() {
                let mut v: Value = serde_json::from_str(&m).unwrap();
                if v["t"] == "link" {
                    join_links.push(v);
                    continue;
                }
                v["id"] = json!(7);
                to_host.send(Msg::Text(v.to_string())).unwrap();
            }
            for m in from_host.try_iter() {
                let v: Value = serde_json::from_str(&m).unwrap();
                if v["t"] == "link" {
                    host_links.push(v);
                    continue;
                }
                if v["t"] == "candidate" {
                    to_join.send(Msg::Text(v.to_string())).unwrap();
                    continue;
                }
                assert_eq!(v["t"], "offer", "host denied the joiner: {v}");
                offers += 1;
                assert_eq!(v["to"], 7);
                assert!(
                    v["sdp"]
                        .as_str()
                        .unwrap()
                        .contains("maxaveragebitrate=510000")
                );
                let fwd = json!({"t": "offer", "sdp": v["sdp"]});
                to_join.send(Msg::Text(fwd.to_string())).unwrap();
            }
            // Real time: half a second of silence (the gate closes), then
            // a 1 kHz sine at 0.5 that must come through.
            let due = (start.elapsed().as_secs_f64() * 44_100.0) as usize;
            if due > pushed {
                let n = (due - pushed).min(send.slots() / 2);
                let chunk = send.write_chunk_uninit(n * 2).unwrap();
                chunk.fill_from_iter((pushed..pushed + n).flat_map(|i| {
                    let x = (i as f32 * 1_000.0 * std::f32::consts::TAU / 44_100.0).sin() * 0.5;
                    let x = if i < 22_050 { 0.0 } else { x };
                    [x, x]
                }));
                pushed += n;
            }
            if due > returned {
                let n = (due - returned).min(return_audio.slots() / 2);
                if n > 0 {
                    let chunk = return_audio.write_chunk_uninit(n * 2).unwrap();
                    chunk.fill_from_iter((returned..returned + n).flat_map(|i| {
                        let x = (i as f32 * 500.0 * std::f32::consts::TAU / 44_100.0).sin() * 0.5;
                        [x, x]
                    }));
                    returned += n;
                }
            }
            if let Ok(chunk) = host_hear.read_chunk(host_hear.slots()) {
                let (a, b) = chunk.as_slices();
                returned_heard.extend(a.iter().chain(b).step_by(2));
                chunk.commit_all();
            }
            if let Ok(chunk) = hear.read_chunk(hear.slots()) {
                let (a, b) = chunk.as_slices();
                heard.extend(a.iter().chain(b).step_by(2));
                chunk.commit_all();
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!((hs.net(), hs.peers.load(Relaxed)), (Net::Internet, 1));
        assert_eq!(js.net(), Net::Internet);
        assert_eq!(quality_step, ceilings.len(), "all live ceilings applied");
        assert_eq!(
            offers, 1,
            "quality changes must not renegotiate the connection"
        );
        assert!(heard.len() >= 55_125, "heard {} frames", heard.len());
        let tail = &heard[heard.len() - 11_025..];
        let rms = (tail.iter().map(|x| x * x).sum::<f32>() / tail.len() as f32).sqrt();
        assert!((0.3..0.4).contains(&rms), "rms {rms}, want 0.354");
        assert!(
            returned_heard.len() >= 55_125,
            "WebRTC return continues through every quality change"
        );
        let tail = &returned_heard[returned_heard.len() - 11_025..];
        let rms = (tail.iter().map(|x| x * x).sum::<f32>() / tail.len() as f32).sqrt();
        assert!((0.25..0.4).contains(&rms), "return rms {rms}, want 0.354");
        assert!(
            host_links.iter().any(|l| l["live"] == 1
                && l["ver"] == CLIENT_VER
                && l["peers"].as_array().is_some_and(|p| p.len() == 1)),
            "host emitted live link telemetry: {host_links:?}"
        );
        assert!(
            join_links
                .iter()
                .any(|l| l["live"] == true && l["ver"] == CLIENT_VER),
            "joiner emitted live link telemetry: {join_links:?}"
        );
    }

    #[test]
    fn idle_sessions_do_not_emit_periodic_link_telemetry() {
        for role in [Role::Share, Role::Join] {
            let shared = Shared::new();
            shared.rate.store(48_000, Relaxed);
            let mut session = Session::build(&shared, role, false).unwrap();
            let (out, from) = std::sync::mpsc::channel();
            let (_to, inbox) = std::sync::mpsc::channel();
            session.signal = Some(Signal { out, inbox });
            session.up = true;
            session.hello_sent = true;
            session.opened -= LINK_LOG_EVERY + Duration::from_secs(5);
            let ((_, mut tx), (mut rx, _)) = crate::rings();
            session.step(&shared, &mut tx, &mut rx);
            assert!(
                from.try_recv().is_err(),
                "idle {role:?} must stay silent so the room Durable Object hibernates"
            );
        }
    }

    #[test]
    fn signaling_blip_does_not_drop_live_host_peer_or_live_guest() {
        let now = Instant::now();
        // 1. Host: abnormal close (1006/4002) keeps live peer; clean close (1000) drops it.
        let hs = Shared::new();
        hs.rate.store(48_000, Relaxed);
        let mut host = Session::build(&hs, Role::Share, false).unwrap();
        let (hout, _hfrom) = std::sync::mpsc::channel();
        let (hto, hinbox) = std::sync::mpsc::channel();
        host.signal = Some(Signal {
            out: hout,
            inbox: hinbox,
        });
        host.up = true;
        let sdp = host.rtc.as_mut().unwrap().offer("42", false, now).unwrap();
        // Pair with a real Guest so both sides actually reach WebRTC connected state.
        let js = Shared::new();
        js.rate.store(48_000, Relaxed);
        let mut join = Session::build(&js, Role::Join, false).unwrap();
        join.automatic = true;
        let (jout, jfrom) = std::sync::mpsc::channel();
        let (jto, jinbox) = std::sync::mpsc::channel();
        join.signal = Some(Signal {
            out: jout,
            inbox: jinbox,
        });
        join.up = true;
        join.hello_sent = true;
        join.skip_lan_wait = true;
        let answer = join.guest.as_mut().unwrap().offer(&sdp, now).unwrap();
        host.rtc.as_mut().unwrap().answer("42", &answer);
        let ((_, mut htx), (mut hrx, _)) = crate::rings();
        let ((_, mut jtx), (mut jrx, _)) = crate::rings();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && !(host.rtc.as_ref().unwrap().has_session("42")
                && join.guest.as_ref().unwrap().has_session())
        {
            host.step(&hs, &mut htx, &mut hrx);
            join.step(&js, &mut jtx, &mut jrx);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(host.rtc.as_ref().unwrap().has_session("42"));
        assert!(join.guest.as_ref().unwrap().has_session());

        // Host receives abnormal leave (1006 and 4002) -> keeps live peer.
        hto.send(Msg::Text(
            json!({"t": "leave", "id": 42, "code": 1006}).to_string(),
        ))
        .unwrap();
        hto.send(Msg::Text(
            json!({"t": "leave", "id": 42, "code": 4002}).to_string(),
        ))
        .unwrap();
        host.signaling(Instant::now());
        assert!(
            host.rtc.as_ref().unwrap().has_session("42"),
            "abnormal signaling close must not drop a live peer"
        );

        // Drain handshake-phase messages (link transition, trickle candidates) before testing blip.
        while jfrom.try_recv().is_ok() {}

        // Guest experiences signaling drop + reconnect (ice, no-host, host) -> stays live, no re-hello.
        jto.send(Msg::Down).unwrap();
        jto.send(Msg::Up).unwrap();
        jto.send(Msg::Text(json!({"t": "ice", "role": "host"}).to_string()))
            .unwrap();
        jto.send(Msg::Text(
            json!({"t": "error", "code": "no-host"}).to_string(),
        ))
        .unwrap();
        join.signaling(Instant::now());
        assert!(
            join.next_role.is_none(),
            "live guest must defer automatic promotion on transient no-host"
        );
        assert_eq!(join.pending_role, Some(Role::Room));
        assert!(join.hello_sent, "must not re-hello while WebRTC is live");
        jto.send(Msg::Text(json!({"t": "host"}).to_string()))
            .unwrap();
        join.signaling(Instant::now());
        assert_eq!(join.pending_role, None);
        assert!(join.hello_sent);
        assert!(
            jfrom.try_recv().is_err(),
            "signaling blip must not trigger a replacement hello"
        );

        // If the server elects this live automatic Join as host (`ice(role=host)`),
        // it stays live until WebRTC actually fails, then promotes cleanly to Role::Share.
        jto.send(Msg::Text(json!({"t": "ice", "role": "host"}).to_string()))
            .unwrap();
        join.signaling(Instant::now());
        assert_eq!(join.pending_role, Some(Role::Share));
        assert!(join.next_role.is_none());
        // Host receives clean leave (1000) -> drops peer immediately.
        hto.send(Msg::Text(
            json!({"t": "leave", "id": 42, "code": 1000}).to_string(),
        ))
        .unwrap();
        host.signaling(Instant::now());
        assert!(
            !host.rtc.as_ref().unwrap().has_session("42"),
            "clean close (1000) must drop the peer immediately"
        );
        // Simulate ICE timeout on the Join side (host died) -> deferred promotion to Role::Share executes.
        join.guest.as_mut().unwrap().force_disconnect_for_test();
        join.step(&js, &mut jtx, &mut jrx);
        assert_eq!(join.next_role, Some(Role::Share));
        join.step(&js, &mut jtx, &mut jrx);
        assert_eq!(
            join.role,
            Role::Share,
            "deferred ice(role=host) must promote Join to Share once WebRTC dies"
        );
    }

    /// Share → Join through the deployed signaling worker. Run with
    /// `cargo test -p relay-core live -- --ignored` after a deploy.
    #[test]
    #[ignore = "needs the network and the deployed worker"]
    fn live_share_to_join() {
        let room = format!("live-{}", crate::random_key());
        let side = |role, path: String| {
            let shared = Shared::new();
            shared.rate.store(48_000, Relaxed);
            shared.set_text(&shared.room, &room);
            shared.set_role(role);
            let mut s = Session::build(&shared, role, false).unwrap();
            s.signal = Some(Signal::connect(SITE, &path, s.inst));
            (shared, s)
        };
        let key = crate::random_key();
        let (hs, mut host) = side(Role::Share, format!("/{room}/host?key={key}"));
        let (js, mut join) = side(Role::Join, format!("/{room}/peer"));
        join.opened -= LAN_FIRST;
        let ((mut send, mut htx), (mut hrx, _)) = crate::rings();
        let ((_, mut jtx), (mut jrx, mut hear)) = crate::rings();
        let start = Instant::now();
        let mut heard = 0;
        while start.elapsed() < Duration::from_secs(30) && heard < 48_000 {
            host.step(&hs, &mut htx, &mut hrx);
            join.step(&js, &mut jtx, &mut jrx);
            if let Ok(chunk) = send.write_chunk_uninit(send.slots().min(96)) {
                chunk.fill_from_iter(std::iter::repeat(0.25));
            }
            if let Ok(chunk) = hear.read_chunk(hear.slots()) {
                heard += chunk.len() / 2;
                chunk.commit_all();
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!((hs.net(), js.net()), (Net::Internet, Net::Internet));
        assert!(heard >= 48_000, "heard {heard} frames");
    }

    /// A browser on the deployed listen page talks back. Needs a browser
    /// driven at `https://{SITE}/$RELAY_TALK_ROOM` with a mic; see
    /// `apps/relay-web/scripts/talk-e2e.mjs`.
    #[test]
    #[ignore = "needs the network, the deployed worker and a browser"]
    fn live_browser_talks_back() {
        let room = std::env::var("RELAY_TALK_ROOM").expect("RELAY_TALK_ROOM");
        let shared = Shared::new();
        shared.rate.store(44_100, Relaxed);
        shared.set_text(&shared.room, &room);
        shared.set_role(Role::Share);
        let mut host = Session::build(&shared, Role::Share, false).unwrap();
        let key = crate::random_key();
        host.signal = Some(Signal::connect(
            SITE,
            &format!("/{room}/host?key={key}"),
            host.inst,
        ));
        let ((mut send, mut tx), (mut rx, mut talk)) = crate::rings();
        let start = Instant::now();
        let (mut pushed, mut heard, mut energy, mut talking) = (0, 0usize, 0.0f64, 0);
        while start.elapsed() < Duration::from_secs(60) && heard < 44_100 {
            host.step(&shared, &mut tx, &mut rx);
            talking = talking.max(shared.talking.load(Relaxed));
            // The host's clock: real-time silence, which also clocks talkback.
            let due = (start.elapsed().as_secs_f64() * 44_100.0) as usize * 2;
            let n = due.saturating_sub(pushed).min(send.slots());
            if let Ok(chunk) = send.write_chunk_uninit(n) {
                chunk.fill_from_iter(std::iter::repeat(0.0));
                pushed += n;
            }
            if let Ok(chunk) = talk.read_chunk(talk.slots()) {
                let (a, b) = chunk.as_slices();
                heard += (a.len() + b.len()) / 2;
                energy += a.iter().chain(b).map(|x| f64::from(x * x)).sum::<f64>();
                chunk.commit_all();
            }
            thread::sleep(Duration::from_millis(1));
        }
        let rms = (energy / (heard.max(1) * 2) as f64).sqrt();
        let kbps = shared.bitrate.load(Relaxed) / 1000;
        eprintln!("talking {talking}, heard {heard} frames, rms {rms:.4}, opus {kbps} kbps");
        assert!(talking >= 1 && heard >= 44_100 && rms > 0.005);
    }

    #[test]
    fn guest_session_populates_talkers_from_roster_and_wakes_ui_on_rename() {
        let shared = Shared::new();
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        *shared.ui_wake.lock().unwrap() = Some(Box::new(move || {
            wakes_cb.fetch_add(1, Relaxed);
        }));
        shared.set_text(&shared.room, "roster-test");
        let ((_, mut tx), (mut rx, _)) = crate::rings();

        let mut join = Session::build(&shared, Role::Join, false).unwrap();
        let (jout, _jfrom) = std::sync::mpsc::channel();
        let (to_join, jinbox) = std::sync::mpsc::channel();
        join.signal = Some(Signal {
            out: jout,
            inbox: jinbox,
        });

        to_join.send(Msg::Up).unwrap();
        to_join
            .send(Msg::Text(
                json!({ "t": "ice", "role": "peer", "servers": [] }).to_string(),
            ))
            .unwrap();
        to_join
            .send(Msg::Text(
                json!({
                    "t": "roster",
                    "you": 2,
                    "peers": [
                        {"id": 0, "kind": "host"},
                        {"id": 1, "kind": "web", "name": "Andrew"},
                        {"id": 2, "kind": "plugin"},
                    ]
                })
                .to_string(),
            ))
            .unwrap();
        let before_wakes = wakes.load(Relaxed);
        join.step(&shared, &mut tx, &mut rx);
        {
            let talkers = shared.talkers.lock().unwrap();
            assert_eq!(talkers.len(), 2, "excludes self (id=2)");
            assert_eq!(talkers[0].name, "Host");
            assert!(talkers[0].plugin);
            assert_eq!(talkers[1].name, "Andrew");
            assert!(!talkers[1].plugin);
        }
        assert!(
            wakes.load(Relaxed) > before_wakes,
            "roster arrival must wake UI"
        );

        // Rename existing member without changing count -> must STILL wake UI!
        let before_rename = wakes.load(Relaxed);
        to_join
            .send(Msg::Text(
                json!({
                    "t": "roster",
                    "you": 2,
                    "peers": [
                        {"id": 0, "kind": "host"},
                        {"id": 1, "kind": "web", "name": "Lepepe67"},
                        {"id": 2, "kind": "plugin"},
                    ]
                })
                .to_string(),
            ))
            .unwrap();
        join.step(&shared, &mut tx, &mut rx);
        {
            let talkers = shared.talkers.lock().unwrap();
            assert_eq!(talkers[1].name, "Lepepe67");
        }
        assert!(
            wakes.load(Relaxed) > before_rename,
            "rename must wake 0-Hz idle UI even when talker count is unchanged"
        );

        // Signaling down with no live WebRTC session clears stale guest talkers and wakes UI.
        let before_down = wakes.load(Relaxed);
        to_join.send(Msg::Down).unwrap();
        join.step(&shared, &mut tx, &mut rx);
        assert!(
            shared.talkers.lock().unwrap().is_empty(),
            "offline guest with no live session must not keep stale talkers"
        );
        assert!(
            wakes.load(Relaxed) > before_down,
            "clearing talkers must wake UI"
        );
    }

    #[test]
    fn session_host_512_and_1024_block_real_webrtc_talkback_zero_startup_underruns() {
        for block in [512usize, 1024] {
            let now = Instant::now();
            let hs = Shared::new();
            hs.rate.store(48_000, Relaxed);
            hs.block.store(block as u32, Relaxed);
            hs.bitrate_cap.store(256_000, Relaxed);
            let mut host = Session::build(&hs, Role::Share, false).unwrap();

            let js = Shared::new();
            js.rate.store(48_000, Relaxed);
            js.block.store(block as u32, Relaxed);
            js.bitrate_cap.store(256_000, Relaxed);
            let mut join = Session::build(&js, Role::Join, false).unwrap();

            let sdp = host.rtc.as_mut().unwrap().offer("1", false, now).unwrap();
            let answer = join.guest.as_mut().unwrap().offer(&sdp, now).unwrap();
            host.rtc.as_mut().unwrap().answer("1", &answer);

            let ((mut h_tx_in, mut htx), (mut hrx, h_rx_out)) = crate::rings();
            let ((mut j_tx_in, mut jtx), (mut jrx, _j_rx_out)) = crate::rings();
            let mut playout = crate::Playout::new(h_rx_out);

            // Establish real DTLS/SRTP WebRTC session on loopback UDP.
            let deadline = Instant::now() + Duration::from_secs(5);
            while (host.rtc.as_ref().unwrap().live() == 0 || !join.guest.as_ref().unwrap().live())
                && Instant::now() < deadline
            {
                host.step(&hs, &mut htx, &mut hrx);
                join.step(&js, &mut jtx, &mut jrx);
                thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(host.rtc.as_ref().unwrap().live(), 1);
            assert!(join.guest.as_ref().unwrap().live());

            // Pump 1.0 s of real 440 Hz stereo audio at the exact DAW block cadence
            // (512 or 1024 samples) and render host return audio through Playout(host_clocked=true).
            let start = Instant::now();
            let mut host_blocks = 0usize;
            let mut guest_frames = 0usize;
            let mut active_blocks = 0usize;
            let mut tail_energy = 0.0_f64;
            let mut tail_frames = 0usize;
            let mut left = vec![0.0_f32; block];
            let mut right = vec![0.0_f32; block];

            while start.elapsed() < Duration::from_secs(1) {
                let due_frames = (start.elapsed().as_secs_f64() * 48_000.0) as usize;
                // Guest sends continuous 440 Hz stereo tone in 5 ms (240-frame) bursts.
                while guest_frames + 240 <= due_frames {
                    if let Ok(chunk) = j_tx_in.write_chunk_uninit(240 * CHANNELS) {
                        let base = guest_frames;
                        chunk.fill_from_iter((0..240).flat_map(|i| {
                            let s = ((base + i) as f32 * 440.0 * std::f32::consts::TAU / 48_000.0)
                                .sin()
                                * 0.5;
                            [s, s]
                        }));
                        guest_frames += 240;
                    } else {
                        break;
                    }
                }
                // Host DAW runs at exact `block` (512 or 1024) intervals.
                while (host_blocks + 1) * block <= due_frames {
                    if let Ok(chunk) = h_tx_in.write_chunk_uninit(block * CHANNELS) {
                        chunk.fill_from_iter(std::iter::repeat(0.0));
                    }
                    host.step(&hs, &mut htx, &mut hrx);
                    left.fill(0.0);
                    right.fill(0.0);
                    if playout.render_with_mode(&mut left, &mut right, true) {
                        active_blocks += 1;
                        if active_blocks > 3 {
                            for &s in &left {
                                tail_energy += f64::from(s * s);
                            }
                            tail_frames += block;
                        }
                    }
                    host_blocks += 1;
                }
                host.step(&hs, &mut htx, &mut hrx);
                join.step(&js, &mut jtx, &mut jrx);
                thread::sleep(Duration::from_millis(1));
            }

            let rms = (tail_energy / tail_frames.max(1) as f64).sqrt();
            assert!(
                active_blocks >= 10 && rms > 0.20,
                "block={block}: expected live return audio, active_blocks={active_blocks} rms={rms:.4}"
            );
            assert_eq!(
                playout.underruns, 0,
                "block={block}: host return Playout had startup/steady underruns"
            );
            let host_rtc = host.rtc.as_mut().unwrap();
            let stats = host_rtc.link_stats(48_000, 0, playout.underruns);
            assert_eq!(
                stats["peers"][0]["underruns"].as_u64(),
                Some(0),
                "block={block}: peer StreamPlayout had startup/steady underruns: {stats}"
            );
            let min_expected_target = block.next_multiple_of(64) + 64;
            let actual_target = host_rtc.peer_playout_target(0).unwrap();
            assert!(
                actual_target >= min_expected_target,
                "block={block}: peer StreamPlayout target {actual_target} < expected host-block floor {min_expected_target}"
            );
        }
    }
}
