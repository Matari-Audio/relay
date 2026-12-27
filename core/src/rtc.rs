//! WebRTC with str0m, sans-IO, driven from the link thread. [`Host`] offers
//! one Opus track (with RFC 2198 RED redundancy) to each peer; browser
//! listeners hear the plugin mix (10 ms frames) while plugin peers exchange
//! 5 ms CELT frames with the host. [`Guest`] sends and receives on that track
//! with full BWE and dual-sided router port mapping.

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr, SocketAddrV4, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use opus_rs::{Application, OpusDecoder, OpusEncoder};
use rtrb::Producer;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Async, FixedAsync, Resampler, SincInterpolationParameters, WindowFunction};
use serde_json::json;
use str0m::bwe::{Bitrate, BweKind};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::media::{Direction, Frequency, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive, Transmit};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};

use crate::diag;
use crate::playout::StreamPlayout;
use crate::portmap::Mapping;
use crate::{CHANNELS, Talker};

/// Plugin ↔ plugin Opus frame size: 5 ms at 48 kHz (CELT low-delay).
const FRAME_PLUGIN: usize = 240;
/// Plugin → browser Opus frame size: 10 ms at 48 kHz (universal browser support).
const FRAME_WEB: usize = 480;
/// Adaptive bitrate: the most Opus is asked for, and the least it falls to.
pub const MAX_BPS: u32 = 510_000;
const MIN_BPS: u32 = 32_000;
/// Silence gate: after 300 ms (14,400 frames at 48 kHz) of quiet audio,
/// stop transmitting until sound returns. Playout recognizes silence drain
/// and never inflates latency or counts an underrun.
const GATE_AFTER_FRAMES: u32 = 14_400;
/// Below this a sample counts as silent: -80 dBFS.
const SILENT: f32 = 1e-4;
/// Opus primary payload type matching `str0m`'s `enable_opus(true, true)`.
const PT: Pt = Pt::new_with_value(111);
/// RFC 2198 RED payload type wrapping Opus in `str0m`.
#[cfg(test)]
const PT_RED: Pt = Pt::new_with_value(63);
const STUN_SERVERS: [&str; 2] = ["stun.cloudflare.com:3478", "stun.l.google.com:19302"];
/// Keep NAT external port mappings alive before consumer/CGNAT 30-60 s UDP pinholes expire.
const STUN_REFRESH: Duration = Duration::from_secs(25);
/// Grace period after `str0m` emits `IceConnectionState::Disconnected` before
/// dropping/re-negotiating. `str0m` already waits ~8-21 s of STUN consent
/// retransmits before `Disconnected`, so 5 s gives browser STUN checks room to
/// recover transient hiccups without making plugin-to-plugin failover sluggish.
const RECONNECT_AFTER: Duration = Duration::from_secs(5);
/// Interval for `str0m` `PeerStats`, `MediaEgressStats`, `MediaIngressStats`,
/// and RTCP Receiver Reports (loss/RTT/jitter).
const STATS_EVERY: Duration = Duration::from_secs(2);
/// Active STUN transaction IDs kept for RFC 5389 per-request matching.
const MAX_STUN_TXIDS: usize = 8;
/// Transparent low-latency SRC chunk size & sinc length (64-tap BlackmanHarris:
/// -6 dB @ 19.3 kHz at 44.1 kHz, ~92 dB stopband, 0.73 ms filter delay).
const SRC_CHUNK: usize = 64;
const SRC_SINC_LEN: usize = 64;

/// Per-packet wire overhead (IPv4 20 + UDP 8 + RTP + extensions + SRTP ~45 bytes).
const WIRE_OVERHEAD_BYTES: u64 = 73;
/// RFC 2198 RED per-packet framing overhead (4-byte redundant + 1-byte primary header).
const RED_HEADER_BYTES: u64 = 5;
/// Minimum per-frame Opus bitrate while RED is active before shedding RED.
const RED_OFF_OPUS_BPS: u32 = MIN_BPS;
/// Hysteresis threshold to re-enable RED once path capacity recovers.
const RED_ON_OPUS_BPS: u32 = 48_000;
/// Highest Opus bitrate whose 10 ms browser frame still fits 2x inside `str0m`'s
/// 1,120-byte RTP payload MTU with RFC 2198 RED enabled (measured worst-case VBR
/// <= 544 B; 2 * 544 + 5 = 1,093 <= 1,120 B).
const RED_MAX_OPUS_BPS_WEB: u32 = 256_000;
/// At 5 ms plugin frames, 510 kbps is <= 318 B, so 2x RED always fits inside 1,120 B.
const RED_MAX_OPUS_BPS_PLUGIN: u32 = MAX_BPS;
/// Consecutive `STATS_EVERY` (2 s) windows to hold RED on after a real packet loss event (10 s).
const RED_LOSS_HOLD_WINDOWS: u8 = 5;
/// Consecutive confirmed 0%-loss `STATS_EVERY` (2 s) windows before shedding RED (6 s).
const RED_CALM_SHED_WINDOWS: u8 = 3;
/// Sign bit of RTCP's 24-bit signed cumulative-lost field. `str0m` decodes the
/// 24-bit field unsigned, so negative values (duplicate packets) appear as `>= 0x80_0000`.
const RTCP_LOST_SIGN_BIT: u64 = 0x80_0000;

const fn clamp_bps(bps: u32) -> u32 {
    if bps < MIN_BPS {
        MIN_BPS
    } else if bps > MAX_BPS {
        MAX_BPS
    } else {
        bps
    }
}

/// Highest Opus bitrate that fits 2x inside `str0m`'s 1,120 B RFC 2198 RED payload ceiling.
const fn red_max_opus_bps(frame_samples: usize) -> u32 {
    if frame_samples >= FRAME_WEB {
        RED_MAX_OPUS_BPS_WEB
    } else {
        RED_MAX_OPUS_BPS_PLUGIN
    }
}

/// Whether `opus_bps` at `frame_samples` fits 2x inside `str0m`'s RFC 2198 RED MTU ceiling.
const fn red_fits(opus_bps: u32, frame_samples: usize) -> bool {
    opus_bps <= red_max_opus_bps(frame_samples)
}

/// Host per-peer ceiling: default `High` (`256 kbps`) serves browser listeners at
/// `256 kbps` (fitting 10 ms RED inside `str0m`'s 1,120 B MTU) and plugin peers at
/// `320 kbps` (5 ms CELT frames fit RED up to `510 kbps`).
const fn host_peer_cap(cap: u32, web: bool) -> u32 {
    let cap = clamp_bps(cap);
    if !web && cap == 256_000 { 320_000 } else { cap }
}

/// Guest plugin → Host uplink ceiling: auto-promotes to `MAX_BPS` (`510 kbps`) at
/// default `High` (`256 kbps`) and above to prevent Guest → Host → Browser double-encode
/// SNR loss, while respecting low-bandwidth `128k` / `64k` tiers.
const fn guest_uplink_cap(cap: u32) -> u32 {
    let cap = clamp_bps(cap);
    if cap >= 256_000 { MAX_BPS } else { cap }
}

/// Per-packet transport overhead in bits/s for the active frame cadence
/// (`200 pkt/s` for 5 ms plugin frames, `100 pkt/s` for 10 ms browser frames).
const fn packet_overhead_bps(frame_samples: usize, red: bool) -> u64 {
    let pkt_per_sec = 48_000u64 / frame_samples as u64;
    let bytes = WIRE_OVERHEAD_BYTES + if red { RED_HEADER_BYTES } else { 0 };
    bytes * 8 * pkt_per_sec
}

/// Wire bitrate (bits/s) needed to carry `opus_bps` with packet overhead and optional RED.
const fn wire_bps(opus_bps: u32, frame_samples: usize, red: bool) -> u64 {
    let payload = (opus_bps as u64) * if red { 2 } else { 1 };
    payload + packet_overhead_bps(frame_samples, red)
}

/// Target BWE probe ceiling so `estimate * 0.8` covers full effective Opus bitrate
/// (clamped to the RED MTU ceiling when `red` is enabled) + packet header overhead.
fn bwe_target(cap: u32, frame_samples: usize, red: bool) -> u64 {
    let cap = clamp_bps(cap);
    let opus = if red {
        cap.min(red_max_opus_bps(frame_samples))
    } else {
        cap
    };
    (wire_bps(opus, frame_samples, red) * 5).div_ceil(4)
}

/// Decide whether BWE capacity can afford RFC 2198 RED with hysteresis.
fn bwe_allows_red(current: bool, estimate: Option<u32>, cap: u32, frame_samples: usize) -> bool {
    let Some(est) = estimate else {
        return true;
    };
    let red_cap = clamp_bps(cap).min(red_max_opus_bps(frame_samples));
    let budget = (u64::from(est) * 8) / 10;
    let red_opus = budget.saturating_sub(packet_overhead_bps(frame_samples, true)) / 2;
    let floor = if current {
        u64::from(RED_OFF_OPUS_BPS)
    } else {
        u64::from(RED_ON_OPUS_BPS.min(red_cap))
    };
    red_opus >= floor
}

/// Effective Opus bitrate (bits/s) budgeted from the peer/path BWE estimate,
/// active packet-header overhead, and whether RFC 2198 RED is enabled.
fn effective_bps(estimate: Option<u32>, cap: u32, frame_samples: usize, red: bool) -> u32 {
    let cap = clamp_bps(cap);
    let cap = if red {
        cap.min(red_max_opus_bps(frame_samples))
    } else {
        cap
    };
    let Some(est) = estimate else {
        return cap;
    };
    let budget = (u64::from(est) * 8) / 10;
    let payload = budget.saturating_sub(packet_overhead_bps(frame_samples, red));
    let opus = if red { payload / 2 } else { payload };
    (opus as u32).clamp(MIN_BPS, cap)
}

/// RTCP-loss-adaptive RFC 2198 RED state machine with hysteresis.
///
/// Sheds RED after 3 consecutive clean 2 s stats windows (6 s of 0% loss) to save
/// ~45% upload bandwidth with zero quality penalty, and re-enables within one
/// 2 s stats window on real packet loss (`>= 0.5%` or rising `remote_lost`) with
/// a 10 s hold.
struct RedState {
    desired: bool,
    loss_hold: u8,
    calm_windows: u8,
    last_seen_remote_lost: u64,
}

impl RedState {
    const fn new(peer_cap: u32, frame_samples: usize) -> Self {
        Self {
            desired: red_fits(peer_cap, frame_samples),
            loss_hold: 0,
            calm_windows: 0,
            last_seen_remote_lost: 0,
        }
    }

    fn on_cap_change(&mut self, peer_cap: u32, frame_samples: usize) {
        if self.loss_hold == 0 && !red_fits(peer_cap, frame_samples) {
            self.desired = false;
        }
    }

    fn on_stats(&mut self, egress_loss_pct: Option<f32>, remote_lost: u64) {
        let valid_lost = remote_lost < RTCP_LOST_SIGN_BIT;
        let lost_increased = valid_lost && remote_lost > self.last_seen_remote_lost;
        if valid_lost {
            self.last_seen_remote_lost = self.last_seen_remote_lost.max(remote_lost);
        }
        if egress_loss_pct.is_some_and(|pct| pct >= 0.5) || lost_increased {
            self.loss_hold = RED_LOSS_HOLD_WINDOWS;
            self.calm_windows = 0;
            self.desired = true;
            return;
        }
        match egress_loss_pct {
            Some(0.0) => {
                if self.loss_hold > 0 {
                    self.loss_hold -= 1;
                } else {
                    self.calm_windows = self.calm_windows.saturating_add(1);
                    if self.calm_windows >= RED_CALM_SHED_WINDOWS {
                        self.desired = false;
                    }
                }
            }
            Some(_) => {
                self.calm_windows = 0;
            }
            None => {}
        }
    }
}

/// `bwe`: estimate the path to the peer, so the sender can size its bitrate.
fn new_rtc(now: Instant, bwe: bool) -> Rtc {
    let mut cfg = Rtc::builder()
        .clear_codecs()
        // With RFC 2198 RED [1], any single lost packet recovers on the very
        // next 5–10 ms packet; bound reordering wait to 12 ms so Playout never starves.
        .set_reordering_size_audio(2)
        .set_reordering_timeout_audio(Some(Duration::from_millis(12)))
        .set_stats_interval(Some(STATS_EVERY))
        .set_rtcp_report_interval_audio(STATS_EVERY)
        .enable_bwe(bwe.then(|| Bitrate::bps(bwe_target(MAX_BPS, FRAME_PLUGIN, true))));
    cfg.codec_config().enable_opus(true, true);
    cfg.codec_config().set_red_distances(&[1]);
    cfg.build(now)
}

/// Cached RTCP/ICE transport stats for one peer or guest connection.
/// Updated only on `Some(v)` so empty stats windows never clobber the last RR.
#[derive(Default)]
struct LinkMetrics {
    rtt_ms: Option<u32>,
    /// Last non-empty RTCP egress loss percentage (0.0..=100.0).
    egress_loss_pct: Option<f32>,
    /// Last non-empty RTCP ingress loss percentage (0.0..=100.0).
    ingress_loss_pct: Option<f32>,
    /// Cumulative packets reported lost by remote RTCP Receiver Reports.
    remote_lost: u64,
    /// Remote-reported interarrival jitter (RTP timestamp units).
    remote_jitter: u32,
    /// Local-reported ingress jitter (RTP timestamp units).
    ingress_jitter: u32,
    /// Count of `IceConnectionState::Disconnected` transitions.
    ice_drops: u64,
    /// Count of `Writer::write` errors.
    tx_errs: u64,
}

impl LinkMetrics {
    fn record_rtt(&mut self, rtt: Option<Duration>) {
        if let Some(d) = rtt {
            self.rtt_ms = Some(d.as_millis().min(u128::from(u32::MAX)) as u32);
        }
    }

    fn record_egress_loss(&mut self, fraction: Option<f32>) {
        if let Some(f) = fraction
            && f.is_finite()
        {
            let pct = (f.clamp(0.0, 1.0) * 1000.0).round() / 10.0;
            self.egress_loss_pct = Some(pct);
        }
    }

    fn record_ingress_loss(&mut self, fraction: Option<f32>) {
        if let Some(f) = fraction
            && f.is_finite()
        {
            let pct = (f.clamp(0.0, 1.0) * 1000.0).round() / 10.0;
            self.ingress_loss_pct = Some(pct);
        }
    }

    fn on_peer_stats(&mut self, s: &str0m::stats::PeerStats) {
        self.record_rtt(s.rtt.or_else(|| {
            s.selected_candidate_pair
                .as_ref()
                .and_then(|c| c.current_round_trip_time)
        }));
        self.record_egress_loss(s.egress_loss_fraction);
        self.record_ingress_loss(s.ingress_loss_fraction);
    }

    fn on_egress_stats(&mut self, s: &str0m::stats::MediaEgressStats) {
        self.record_rtt(s.rtt);
        self.record_egress_loss(s.loss);
        if let Some(ref r) = s.remote {
            if r.packets_lost < RTCP_LOST_SIGN_BIT {
                self.remote_lost = r.packets_lost;
            }
            self.remote_jitter = r.jitter;
        }
    }

    fn on_ingress_stats(&mut self, s: &str0m::stats::MediaIngressStats) {
        self.record_rtt(s.rtt);
        self.record_ingress_loss(s.loss);
        self.ingress_jitter = s.jitter;
    }
}

fn ice_state_name(state: IceConnectionState) -> &'static str {
    match state {
        IceConnectionState::New => "new",
        IceConnectionState::Checking => "checking",
        IceConnectionState::Connected => "connected",
        IceConnectionState::Completed => "completed",
        IceConnectionState::Disconnected => "disconnected",
    }
}

/// Patch `str0m`'s `enable_opus` SDP so stereo, sprop-stereo, maxaveragebitrate,
/// and low-latency minptime are explicitly advertised without forcing `usedtx=1`
/// (which clips quiet musical tails in 1:1 lessons).
fn patch_opus_sdp(sdp: &str, plugin_peer: bool) -> String {
    let mut out = sdp.replace(
        "useinbandfec=1",
        "useinbandfec=1;stereo=1;sprop-stereo=1;maxaveragebitrate=510000",
    );
    if plugin_peer {
        out = out.replace("minptime=10", "minptime=5");
    }
    out
}

/// Fresh RFC 5389 96-bit STUN transaction ID.
fn random_txid() -> [u8; 12] {
    let key = crate::random_key();
    let mut id = [0u8; 12];
    for (dst, pair) in id.iter_mut().zip(key.as_bytes().as_chunks::<2>().0) {
        let hi = hex_nibble(pair[0]);
        let lo = hex_nibble(pair[1]);
        *dst = (hi << 4) | lo;
    }
    id
}

fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

/// This machine's usable addresses: every up interface, loopback included
/// (same-machine peers), IPv6 link-local excluded (needs a scope id).
fn local_ips() -> Vec<IpAddr> {
    let mut ips = Vec::new();
    for i in netdev::get_interfaces().into_iter().filter(|i| i.is_up()) {
        ips.extend(i.ipv4.iter().map(|n| IpAddr::V4(n.addr())));
        ips.extend(
            i.ipv6
                .iter()
                .map(|n| n.addr())
                .filter(|a| !a.is_unicast_link_local())
                .map(IpAddr::V6),
        );
    }
    ips
}

/// One UDP socket per local address, so str0m always knows the destination,
/// plus dual free STUN addresses for IPv4/IPv6 and a primary IPv4 router port mapping.
struct Ice {
    socks: Vec<UdpSocket>,
    /// Active STUN transaction IDs (RFC 5389 unique per request).
    txids: Arc<Mutex<Vec<[u8; 12]>>>,
    /// The primary IPv4 socket used for router port mapping.
    primary: Option<SocketAddr>,
    srflx: Vec<(SocketAddr, SocketAddr)>,
    stun_dests: Arc<Mutex<Vec<SocketAddr>>>,
    last_stun: Instant,
    announced_mapping: Option<SocketAddr>,
    discoveries: Vec<Candidate>,
    mapping: Arc<Mutex<Option<Mapping>>>,
    buf: Vec<u8>,
    send_errs: AtomicU64,
}

impl Ice {
    fn open(map: bool) -> Option<Self> {
        let socks: Vec<UdpSocket> = local_ips()
            .into_iter()
            .filter_map(|ip| UdpSocket::bind((ip, 0)).ok())
            .filter(|s| s.set_nonblocking(true).is_ok())
            .collect();
        let txids = Arc::new(Mutex::new(Vec::with_capacity(MAX_STUN_TXIDS)));
        let mapping = Arc::new(Mutex::new(None));
        let lan = crate::net::lan_ip();
        let primary = socks
            .iter()
            .find(|s| s.local_addr().ok().map(|a| a.ip()) == lan);
        let primary_addr = primary.and_then(|s| s.local_addr().ok());
        let stun_dests = Arc::new(Mutex::new(Vec::new()));
        let dests_slot = Arc::clone(&stun_dests);
        let txids_slot = Arc::clone(&txids);
        let probes: Vec<_> = socks
            .iter()
            .filter(|s| s.local_addr().is_ok_and(|a| !a.ip().is_loopback()))
            .filter_map(|s| s.try_clone().ok())
            .collect();
        let _ = thread::Builder::new()
            .name("relay-stun".into())
            .spawn(move || {
                let resolved: Vec<Vec<SocketAddr>> = STUN_SERVERS
                    .iter()
                    .filter_map(|host| host.to_socket_addrs().ok().map(Iterator::collect))
                    .collect();
                let destinations = select_stun_targets(&resolved);
                *dests_slot.lock().unwrap_or_else(|e| e.into_inner()) = destinations.clone();
                for _ in 0..3 {
                    let txid = record_txid(&txids_slot);
                    let req = stun_request(txid);
                    for sock in &probes {
                        if let Ok(local) = sock.local_addr() {
                            for to in destinations
                                .iter()
                                .filter(|a| a.is_ipv4() == local.is_ipv4())
                            {
                                let _ = sock.send_to(&req, to);
                            }
                        }
                    }
                    thread::sleep(Duration::from_millis(500));
                }
            });
        if map && let Some(SocketAddr::V4(base)) = primary_addr {
            let slot = Arc::downgrade(&mapping);
            let _ = thread::Builder::new()
                .name("relay-portmap".into())
                .spawn(move || {
                    // If the session is gone by now, `m` drops here and unmaps.
                    if let (Some(m), Some(slot)) = (crate::portmap::map(base), slot.upgrade()) {
                        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(m);
                    }
                });
        }
        Some(Self {
            socks,
            txids,
            primary: primary_addr,
            srflx: Vec::new(),
            stun_dests,
            last_stun: Instant::now(),
            announced_mapping: None,
            discoveries: Vec::new(),
            mapping,
            buf: vec![0; 2048],
            send_errs: AtomicU64::new(0),
        })
    }

    fn candidates(&self) -> Vec<Candidate> {
        let mut out: Vec<Candidate> = self
            .socks
            .iter()
            .filter_map(|s| Candidate::host(s.local_addr().ok()?, "udp").ok())
            .collect();
        let mapped = self
            .mapping
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|m| m.external);
        for &(base, addr) in &self.srflx {
            out.extend(Candidate::server_reflexive(addr, base, "udp").ok());
        }
        if let (Some(base), Some(addr)) = (self.primary, mapped) {
            out.extend(Candidate::server_reflexive(addr, base, "udp").ok());
        }
        out
    }

    fn discoveries(&mut self) -> Vec<Candidate> {
        let mapped = self
            .mapping
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|m| m.external);
        if let (Some(base), Some(addr)) = (self.primary, mapped)
            && self.announced_mapping != Some(addr)
        {
            self.announced_mapping = Some(addr);
            self.discoveries
                .extend(Candidate::server_reflexive(addr, base, "udp").ok());
        }
        std::mem::take(&mut self.discoveries)
    }

    /// The next datagram for str0m: `(destination, source, len)`, bytes in
    /// `self.buf`. Our own STUN answers are consumed here.
    fn recv(&mut self) -> Option<(SocketAddr, SocketAddr, usize)> {
        if self.last_stun.elapsed() >= STUN_REFRESH {
            self.last_stun = Instant::now();
            let dests = self
                .stun_dests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if !dests.is_empty() {
                let txid = record_txid(&self.txids);
                let req = stun_request(txid);
                for sock in &self.socks {
                    if let Ok(local) = sock.local_addr()
                        && !local.ip().is_loopback()
                    {
                        for to in dests.iter().filter(|a| a.is_ipv4() == local.is_ipv4()) {
                            let _ = sock.send_to(&req, to);
                        }
                    }
                }
            }
        }
        for sock in &self.socks {
            while let Ok((n, from)) = sock.recv_from(&mut self.buf) {
                let local = sock.local_addr().ok()?;
                let public = {
                    let active = self.txids.lock().unwrap_or_else(|e| e.into_inner());
                    active
                        .iter()
                        .find_map(|&txid| stun_response(&self.buf[..n], txid))
                };
                match public {
                    Some(public) => {
                        if !self.srflx.contains(&(local, public)) {
                            self.srflx.push((local, public));
                            self.discoveries
                                .extend(Candidate::server_reflexive(public, local, "udp").ok());
                        }
                    }
                    None => return Some((local, from, n)),
                }
            }
        }
        None
    }

    fn send(&self, t: &Transmit) {
        if let Some(s) = self
            .socks
            .iter()
            .find(|s| s.local_addr().ok() == Some(t.source))
            && s.send_to(&t.contents, t.destination).is_err()
        {
            self.send_errs.fetch_add(1, Relaxed);
        }
    }

    fn send_errs(&self) -> u64 {
        self.send_errs.load(Relaxed)
    }
}

fn record_txid(slot: &Mutex<Vec<[u8; 12]>>) -> [u8; 12] {
    let txid = random_txid();
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= MAX_STUN_TXIDS {
        guard.remove(0);
    }
    guard.push(txid);
    txid
}

/// Picks at most one IPv4 and at most one IPv6 address per STUN server so
/// dual-record anycast servers (e.g. Cloudflare) never starve the fallback server.
fn select_stun_targets(servers: &[Vec<SocketAddr>]) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    for addrs in servers {
        if let Some(&v4) = addrs.iter().find(|a| a.is_ipv4())
            && !out.contains(&v4)
        {
            out.push(v4);
        }
        if let Some(&v6) = addrs.iter().find(|a| a.is_ipv6())
            && !out.contains(&v6)
        {
            out.push(v6);
        }
    }
    out
}

fn stun_request(txid: [u8; 12]) -> Vec<u8> {
    let mut p = vec![0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42];
    p.extend(txid);
    p
}

/// XOR-MAPPED-ADDRESS from a binding success with our transaction id.
fn stun_response(p: &[u8], txid: [u8; 12]) -> Option<SocketAddr> {
    if p.len() < 20 || p[..2] != [1, 1] || p[4..8] != [0x21, 0x12, 0xa4, 0x42] || p[8..20] != txid {
        return None;
    }
    let end = 20 + usize::from(u16::from_be_bytes([p[2], p[3]]));
    let p = p.get(..end)?;
    let mut at = 20;
    while at + 4 <= p.len() {
        let (kind, len) = (
            u16::from_be_bytes([p[at], p[at + 1]]),
            usize::from(u16::from_be_bytes([p[at + 2], p[at + 3]])),
        );
        let v = p.get(at + 4..at + 4 + len)?;
        if kind == 0x20 && len == 8 && v[1] == 1 {
            let port = u16::from_be_bytes([v[2], v[3]]) ^ 0x2112;
            let ip = u32::from_be_bytes([v[4], v[5], v[6], v[7]]) ^ 0x2112_a442;
            return Some(SocketAddr::V4(SocketAddrV4::new(ip.into(), port)));
        }
        if kind == 0x20 && len == 20 && v[1] == 2 {
            let port = u16::from_be_bytes([v[2], v[3]]) ^ 0x2112;
            let mask = p.get(4..20)?;
            let mut ip = [0; 16];
            for i in 0..16 {
                ip[i] = v[i + 4] ^ mask[i];
            }
            return Some(SocketAddr::new(std::net::Ipv6Addr::from(ip).into(), port));
        }
        at += 4 + len.div_ceil(4) * 4;
    }
    None
}

/// Drain `rtc` to its next timeout. `None`: it failed and is done.
fn drain(rtc: &mut Rtc, ice: &Ice, mut on: impl FnMut(Event)) -> Option<Instant> {
    loop {
        match rtc.poll_output() {
            Ok(Output::Timeout(t)) => return Some(t),
            Ok(Output::Transmit(t)) => ice.send(&t),
            Ok(Output::Event(e)) => on(e),
            Err(_) => return None,
        }
    }
}

/// Interleaved stereo at one fixed rate to another, tuned for ultra-low
/// latency with transparent high-frequency response (64-tap BlackmanHarris).
pub(crate) struct Resample {
    rs: Async<f32>,
    input: Vec<f32>,
}

impl Resample {
    fn new(from: u32, to: u32) -> Option<Self> {
        let ratio = f64::from(to) / f64::from(from);
        let params = SincInterpolationParameters::new(SRC_SINC_LEN, WindowFunction::BlackmanHarris);
        let rs =
            Async::new_sinc(ratio, 1.0, &params, SRC_CHUNK, CHANNELS, FixedAsync::Input).ok()?;
        Some(Self {
            rs,
            input: Vec::new(),
        })
    }

    pub(crate) fn run(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.input.extend_from_slice(input);
        loop {
            let need = self.rs.input_frames_next();
            let max = self.rs.output_frames_max();
            if self.input.len() < need * CHANNELS {
                return;
            }
            let start = out.len();
            out.resize(start + max * CHANNELS, 0.0);
            let (Ok(i), Ok(mut o)) = (
                InterleavedSlice::new(&self.input[..need * CHANNELS], CHANNELS, need),
                InterleavedSlice::new_mut(&mut out[start..], CHANNELS, max),
            ) else {
                return;
            };
            let written = self
                .rs
                .process_into_buffer(&i, &mut o, None)
                .map_or(0, |(_, w)| w);
            out.truncate(start + written * CHANNELS);
            self.input.drain(..need * CHANNELS);
        }
    }
}

/// Reuse a converter for this rate pair; equal rates bypass conversion.
pub(crate) fn resampler(
    slot: &mut Option<((u32, u32), Resample)>,
    from: u32,
    to: u32,
) -> Option<&mut Resample> {
    if from == to || from == 0 || to == 0 {
        *slot = None;
        return None;
    }
    if slot.as_ref().is_none_or(|(k, _)| *k != (from, to)) {
        *slot = Resample::new(from, to).map(|r| ((from, to), r));
    }
    slot.as_mut().map(|(_, r)| r)
}

/// Decode short losses without waiting for retransmissions. Longer timestamp
/// gaps are silence/DTX and must not turn into seconds of queued concealment.
struct Decode {
    dec: OpusDecoder,
    channels: usize,
    pcm: Vec<f32>,
    out: Vec<f32>,
    next: Option<u64>,
    toc: u8,
    duration: usize,
    /// Unrecovered Opus frames synthesized by PLC (after RFC 2198 RED).
    lost_frames: u64,
    /// Distinct short-gap burst-loss events.
    loss_events: u64,
    /// Out-of-order or duplicate packets dropped because `time < next`.
    late_drops: u64,
    /// Opus decoder errors.
    decode_errs: u64,
    /// Long gaps (> 60 ms) treated as silence-gate / DTX resumes.
    dtx_gaps: u64,
}

impl Decode {
    fn new() -> Option<Self> {
        Some(Self {
            dec: OpusDecoder::new(48_000, CHANNELS).ok()?,
            channels: CHANNELS,
            pcm: vec![0.0; 5_760 * CHANNELS],
            out: Vec::new(),
            next: None,
            toc: 0,
            duration: 0,
            lost_frames: 0,
            loss_events: 0,
            late_drops: 0,
            decode_errs: 0,
            dtx_gaps: 0,
        })
    }

    fn append(&mut self, n: usize) {
        if self.channels == 1 {
            self.out.extend(self.pcm[..n].iter().flat_map(|&s| [s, s]));
        } else {
            self.out.extend_from_slice(&self.pcm[..n * CHANNELS]);
        }
    }

    fn run(&mut self, packet: &[u8], time: u64) -> &[f32] {
        self.out.clear();
        let Some(&toc) = packet.first() else {
            return &self.out;
        };
        if self.next.is_some_and(|next| time < next) {
            self.late_drops = self.late_drops.saturating_add(1);
            return &self.out;
        }
        let channels = if toc & 4 == 0 { 1 } else { 2 };
        if channels != self.channels {
            let Ok(dec) = OpusDecoder::new(48_000, channels) else {
                self.decode_errs = self.decode_errs.saturating_add(1);
                return &self.out;
            };
            self.dec = dec;
            self.channels = channels;
            self.next = None;
        }
        let gap = self.next.map_or(0, |next| time.saturating_sub(next)) as usize;
        // The native decoder accepts a single TOC byte as a lost frame.
        // PLC covers short burst loss; RFC 2198 RED recovers isolated drops losslessly.
        if gap > 2_880 {
            self.dtx_gaps = self.dtx_gaps.saturating_add(1);
        } else if gap > 0
            && self.duration > 0
            && self.toc & 3 == 0
            && gap.is_multiple_of(self.duration)
        {
            let frames = gap / self.duration;
            self.loss_events = self.loss_events.saturating_add(1);
            self.lost_frames = self.lost_frames.saturating_add(frames as u64);
            for _ in 0..frames {
                let Ok(n) = self.dec.decode(&[self.toc], self.duration, &mut self.pcm) else {
                    self.decode_errs = self.decode_errs.saturating_add(1);
                    break;
                };
                self.append(n);
            }
        }
        match self.dec.decode(packet, 5_760, &mut self.pcm) {
            Ok(n) => {
                self.append(n);
                self.next = Some(time + n as u64);
                self.toc = toc;
                self.duration = n;
            }
            Err(_) => {
                self.decode_errs = self.decode_errs.saturating_add(1);
            }
        }
        &self.out
    }
}

/// A peer's input, decoded at 48 kHz and clock-drift-compensated by an
/// adaptive `StreamPlayout` until the host's clock mixes it.
struct Voice {
    decode: Decode,
    playout: StreamPlayout,
    stereo: bool,
    peak: [f32; CHANNELS],
    rx_pkts: u64,
    rx_peak: f32,
}

impl Voice {
    fn new(web: bool) -> Option<Self> {
        // Plugin peers send 5 ms packets (10 ms initial floor); browsers send
        // 10–20 ms mic packets (20 ms initial floor). Both adapt up to 100 ms max.
        let min_target = if web { 960 } else { 480 };
        Some(Self {
            decode: Decode::new()?,
            playout: StreamPlayout::new(min_target, 4_800),
            stereo: false,
            peak: [0.0; CHANNELS],
            rx_pkts: 0,
            rx_peak: 0.0,
        })
    }

    fn push(&mut self, packet: &[u8], time: u64, now: Instant) {
        let pcm = self.decode.run(packet, time);
        if !pcm.is_empty() {
            self.rx_pkts = self.rx_pkts.saturating_add(1);
            let max = pcm.iter().fold(0.0_f32, |m, s| m.max(s.abs()));
            self.rx_peak = self.rx_peak.max(max);
            self.playout.push_at(pcm, now);
        }
    }

    fn active(&self) -> bool {
        self.playout.active()
    }

    /// Add what is due into `out` with PI-`Slip` drift tracking.
    fn mix_into(&mut self, out: &mut [f32], gain: f32) {
        self.playout
            .mix_into(out, gain, &mut self.peak, &mut self.stereo);
    }
}

struct Peer {
    id: String,
    web: bool,
    slot: usize,
    name: String,
    rtc: Rtc,
    mid: Mid,
    pending: Option<SdpPendingOffer>,
    next: Instant,
    live: bool,
    dead: bool,
    disconnected: Option<Instant>,
    enc: OpusEncoder,
    voice: Voice,
    gain: f32,
    /// What the path to this peer carries, bits/s, from TWCC or REMB.
    estimate: u32,
    /// RTCP-loss-adaptive RED state for this peer.
    red_state: RedState,
    /// Whether RFC 2198 RED send redundancy is currently enabled on this peer.
    red: bool,
    /// Whether BWE `desired_bitrate` currently targets RED wire budget.
    bwe_red: bool,
    /// Audio packets written to this peer.
    tx_pkts: u64,
    metrics: LinkMetrics,
}

impl Peer {
    fn frame_samples(&self) -> usize {
        if self.web { FRAME_WEB } else { FRAME_PLUGIN }
    }

    fn effective_cap(&self, cap: u32) -> u32 {
        host_peer_cap(cap, self.web)
    }

    fn want_red(&self, cap: u32) -> bool {
        let peer_cap = self.effective_cap(cap);
        let frame = self.frame_samples();
        self.red_state.desired && bwe_allows_red(self.red, Some(self.estimate), peer_cap, frame)
    }

    fn sync_red(&mut self, cap: u32, gated: bool) {
        let want = self.want_red(cap);
        let red_changed = want != self.red;
        if red_changed {
            self.red = want;
            self.rtc.direct_api().set_red_send(self.mid, want);
        }
        let probe_red = self.red || self.red_state.desired;
        if red_changed || probe_red != self.bwe_red {
            self.bwe_red = probe_red;
            if !gated {
                let target = bwe_target(self.effective_cap(cap), self.frame_samples(), probe_red);
                self.rtc.bwe().set_desired_bitrate(Bitrate::bps(target));
            }
        }
    }

    fn opus_bitrate(&self, cap: u32) -> u32 {
        let peer_cap = self.effective_cap(cap);
        let frame = self.frame_samples();
        let red = self.want_red(cap);
        effective_bps(Some(self.estimate), peer_cap, frame, red)
    }
}

/// Share: every internet peer with its own Opus encoder (5 ms CELT for plugins,
/// 10 ms CELT for browser listeners) so one slow link never degrades the room.
pub struct Host {
    inst: u64,
    ice: Ice,
    peers: Vec<Peer>,
    up: Option<((u32, u32), Resample)>,
    pcm: Vec<f32>,
    web_pcm: Vec<f32>,
    time: u64,
    web_time: u64,
    packet: Vec<u8>,
    /// Talkback: 48 kHz frames owed, times the host rate.
    owed: u64,
    mix: Vec<f32>,
    remote: Vec<f32>,
    browser_pcm: Vec<f32>,
    lan_up: Option<((u32, u32), Resample)>,
    lan_pcm: Vec<f32>,
    down: Option<((u32, u32), Resample)>,
    talk: Vec<f32>,
    talk_queue: VecDeque<f32>,
    talk_primed: bool,
    talk_rate: u32,
    /// The user's ceiling, bits/s. Each peer encodes independently up to its tier cap.
    pub cap: u32,
    /// Silent 48 kHz frames in a row; at [`GATE_AFTER_FRAMES`] sending pauses.
    silent_frames: u32,
    web_silent_frames: u32,
    /// Last signaling roster snapshot so newly-offered peers get their slot/name immediately.
    roster: Vec<(String, usize, String)>,
    /// Host DAW block size scaled to 48 kHz frames for `StreamPlayout` sizing.
    host_block_frames: usize,
}

impl Host {
    pub fn new(map: bool) -> Option<Self> {
        let ice = Ice::open(map)?;
        Some(Self {
            inst: diag::next_instance(),
            ice,
            peers: Vec::new(),
            up: None,
            pcm: Vec::new(),
            web_pcm: Vec::new(),
            time: 0,
            web_time: 0,
            packet: vec![0; 1500],
            owed: 0,
            mix: Vec::new(),
            remote: Vec::new(),
            browser_pcm: Vec::new(),
            lan_up: None,
            lan_pcm: Vec::new(),
            down: None,
            talk: Vec::new(),
            talk_queue: VecDeque::new(),
            talk_primed: false,
            talk_rate: 0,
            cap: MAX_BPS,
            silent_frames: 0,
            web_silent_frames: 0,
            roster: Vec::new(),
            host_block_frames: 0,
        })
    }

    fn is_gated(&self, web: bool) -> bool {
        if web {
            self.web_silent_frames >= GATE_AFTER_FRAMES
        } else {
            self.silent_frames >= GATE_AFTER_FRAMES
        }
    }

    /// Bind this host to the owning session's diagnostic instance ID.
    pub fn set_inst(&mut self, inst: u64) {
        self.inst = inst;
    }

    /// Propagate the host DAW's real audio block size (scaled to 48 kHz frames)
    /// to every peer's `StreamPlayout` so 512/1024-sample hosts prime cleanly.
    pub fn set_host_block(&mut self, block: usize, rate: u32) {
        let block_48k = if block > 0 && rate > 0 {
            ((block as u64 * 48_000).div_ceil(u64::from(rate))) as usize
        } else {
            0
        };
        if block_48k != self.host_block_frames {
            self.host_block_frames = block_48k;
            for p in &mut self.peers {
                p.voice.playout.set_block_frames(block_48k);
            }
        }
    }

    pub fn len(&self) -> usize {
        self.peers.len()
    }

    /// Peers with audio flowing.
    pub fn live(&self) -> usize {
        self.peers.iter().filter(|p| p.live).count()
    }

    #[cfg(test)]
    pub(crate) fn peer_playout_target(&self, idx: usize) -> Option<usize> {
        self.peers.get(idx).map(|p| p.voice.playout.target())
    }

    /// Whether `id` has an established WebRTC connection (including during
    /// transient ICE disconnect recovery).
    pub fn has_session(&self, id: &str) -> bool {
        self.peers.iter().any(|p| p.id == id && p.live)
    }

    /// An offer to `id` is out and unanswered: a second hello from it
    /// crossed the first and must not replace it.
    pub fn awaiting(&self, id: &str) -> bool {
        self.peers.iter().any(|p| p.id == id && p.pending.is_some())
    }

    /// A new peer said hello: its complete offer.
    #[cfg(test)]
    pub fn offer(&mut self, id: &str, web: bool, now: Instant) -> Option<String> {
        self.offer_named(id, web, "", now)
    }

    /// A new peer said hello with an optional display name: its complete offer.
    pub fn offer_named(&mut self, id: &str, web: bool, name: &str, now: Instant) -> Option<String> {
        self.leave(id);
        let (slot, initial_name) = self
            .roster
            .iter()
            .find(|(rid, _, _)| rid == id)
            .map(|(_, s, rname)| {
                let picked = if !name.is_empty() {
                    name
                } else {
                    rname.as_str()
                };
                ((*s).max(1), picked.to_owned())
            })
            .unwrap_or_else(|| (self.peers.len() + 1, name.to_owned()));
        let frame = if web { FRAME_WEB } else { FRAME_PLUGIN };
        let peer_cap = host_peer_cap(self.cap, web);
        let red_state = RedState::new(peer_cap, frame);
        let initial_red = red_state.desired;
        let target_bwe = bwe_target(peer_cap, frame, initial_red);
        let mut enc = OpusEncoder::new(48_000, CHANNELS, Application::RestrictedLowDelay).ok()?;
        enc.bitrate_bps =
            effective_bps(Some(target_bwe as u32), peer_cap, frame, initial_red) as i32;
        let mut rtc = new_rtc(now, true);
        rtc.bwe().set_desired_bitrate(Bitrate::bps(target_bwe));
        for c in self.ice.candidates() {
            rtc.add_local_candidate(c);
        }
        let mut api = rtc.sdp_api();
        let stream = Some("relay".to_owned());
        let mid = api.add_media(
            MediaKind::Audio,
            Direction::SendRecv,
            stream.clone(),
            stream,
            None,
        );
        let (offer, pending) = api.apply()?;
        rtc.direct_api().set_red_send(mid, initial_red);
        let next = drain(&mut rtc, &self.ice, |_| {})?;
        let sdp = patch_opus_sdp(&offer.to_sdp_string(), !web);
        let mut voice = Voice::new(web)?;
        if self.host_block_frames > 0 {
            voice.playout.set_block_frames(self.host_block_frames);
        }
        self.peers.push(Peer {
            id: id.to_owned(),
            web,
            slot,
            name: initial_name,
            rtc,
            mid,
            pending: Some(pending),
            next,
            live: false,
            dead: false,
            disconnected: None,
            enc,
            voice,
            gain: 1.0,
            estimate: target_bwe as u32,
            red_state,
            red: initial_red,
            bwe_red: initial_red,
            tx_pkts: 0,
            metrics: LinkMetrics::default(),
        });
        Some(sdp)
    }

    pub fn answer(&mut self, id: &str, sdp: &str) {
        let cap = self.cap;
        let inst = self.inst;
        let plugin_gated = self.is_gated(false);
        let web_gated = self.is_gated(true);
        let Some(p) = self.peers.iter_mut().find(|p| p.id == id) else {
            return;
        };
        let Ok(answer) = SdpAnswer::from_sdp_string(sdp) else {
            return;
        };
        let Some(pending) = p.pending.take() else {
            return;
        };
        let gated = if p.web { web_gated } else { plugin_gated };
        p.dead = p.rtc.sdp_api().accept_answer(pending, answer).is_err();
        if !p.dead {
            p.rtc.direct_api().set_red_send(p.mid, p.red);
        }
        p.next = Self::drain(p, &self.ice, cap, gated, Instant::now(), inst);
    }

    /// Browser candidates arrive after the answer. The offer's ICE username
    /// keeps late candidates from an earlier connection out of a replacement.
    pub fn candidate(&mut self, id: &str, candidate: &str, ufrag: &str) {
        let cap = self.cap;
        let inst = self.inst;
        let plugin_gated = self.is_gated(false);
        let web_gated = self.is_gated(true);
        let Some(p) = self.peers.iter_mut().find(|p| p.id == id) else {
            return;
        };
        if p.pending.is_some() || p.rtc.direct_api().local_ice_credentials().ufrag != ufrag {
            return;
        }
        if let Ok(c) = Candidate::from_sdp_string(candidate) {
            let gated = if p.web { web_gated } else { plugin_gated };
            p.rtc.add_remote_candidate(c);
            p.next = Self::drain(p, &self.ice, cap, gated, Instant::now(), inst);
        }
    }

    pub fn leave(&mut self, id: &str) {
        self.peers.retain(|p| p.id != id);
    }

    /// Announce discoveries to peers already negotiating or playing.
    pub fn trickle(&mut self) -> Vec<(String, String, String)> {
        let now = Instant::now();
        let cap = self.cap;
        let inst = self.inst;
        let plugin_gated = self.is_gated(false);
        let web_gated = self.is_gated(true);
        let mut messages = Vec::new();
        for c in self.ice.discoveries() {
            for p in &mut self.peers {
                if let Some(candidate) = p
                    .rtc
                    .add_local_candidate(c.clone())
                    .map(Candidate::to_sdp_string)
                {
                    let ufrag = p.rtc.direct_api().local_ice_credentials().ufrag;
                    let gated = if p.web { web_gated } else { plugin_gated };
                    messages.push((p.id.clone(), candidate, ufrag));
                    p.next = Self::drain(p, &self.ice, cap, gated, now, inst);
                }
            }
        }
        messages
    }

    /// Network in, timers, dead peers out.
    pub fn poll(&mut self, now: Instant) {
        let cap = self.cap;
        let inst = self.inst;
        let plugin_gated = self.is_gated(false);
        let web_gated = self.is_gated(true);
        while let Some((local, from, n)) = self.ice.recv() {
            let Ok(r) = Receive::new(Protocol::Udp, from, local, &self.ice.buf[..n]) else {
                continue;
            };
            let input = Input::Receive(now, r);
            if let Some(p) = self.peers.iter_mut().find(|p| p.rtc.accepts(&input)) {
                let gated = if p.web { web_gated } else { plugin_gated };
                p.dead |= p.rtc.handle_input(input).is_err();
                p.next = Self::drain(p, &self.ice, cap, gated, now, inst);
            }
        }
        for p in &mut self.peers {
            if now >= p.next {
                let gated = if p.web { web_gated } else { plugin_gated };
                p.dead |= p.rtc.handle_input(Input::Timeout(now)).is_err();
                p.next = Self::drain(p, &self.ice, cap, gated, now, inst);
            }
        }
        self.peers.retain(|p| {
            let timed_out = p
                .disconnected
                .is_some_and(|at| now.saturating_duration_since(at) >= RECONNECT_AFTER);
            let alive = p.rtc.is_alive();
            let keep = !p.dead && alive && !timed_out;
            if !keep {
                let reason = if p.dead {
                    "dead"
                } else if !alive {
                    "not_alive"
                } else {
                    "reconnect_timeout"
                };
                diag::log(
                    inst,
                    "peer_drop",
                    json!({
                        "id": p.id,
                        "kind": if p.web { "web" } else { "plugin" },
                        "live": p.live,
                        "reason": reason,
                        "txPkts": p.tx_pkts,
                        "rxPkts": p.voice.rx_pkts,
                        "iceDrops": p.metrics.ice_drops,
                        "txErrs": p.metrics.tx_errs,
                    }),
                );
            }
            keep
        });
    }

    fn drain(p: &mut Peer, ice: &Ice, cap: u32, gated: bool, now: Instant, inst: u64) -> Instant {
        let frame = p.frame_samples();
        let max_est = bwe_target(MAX_BPS, frame, true).max(bwe_target(MAX_BPS, frame, false));
        let id = p.id.as_str();
        let kind = if p.web { "web" } else { "plugin" };
        let (live, dead, voice, estimate, disconnected, metrics) = (
            &mut p.live,
            &mut p.dead,
            &mut p.voice,
            &mut p.estimate,
            &mut p.disconnected,
            &mut p.metrics,
        );
        let mut stats_tick = false;
        let mut window_loss_pct: Option<f32> = None;
        let mut record_window_loss = |fraction: Option<f32>| {
            if let Some(f) = fraction
                && f.is_finite()
            {
                let pct = (f.clamp(0.0, 1.0) * 1000.0).round() / 10.0;
                window_loss_pct = Some(window_loss_pct.map_or(pct, |prev| prev.max(pct)));
            }
        };
        let next = drain(&mut p.rtc, ice, |e| match e {
            Event::Connected => {
                *live = true;
                diag::log(
                    inst,
                    "ice_state",
                    json!({"id": id, "kind": kind, "state": "dtls_connected"}),
                );
            }
            Event::MediaData(m) => voice.push(&m.data, m.time.numer(), now),
            Event::EgressBitrateEstimate(
                BweKind::Twcc { estimate: b, .. } | BweKind::Remb { estimate: b, .. },
            ) => *estimate = b.as_u64().min(max_est) as u32,
            Event::IceConnectionStateChange(state) => {
                match state {
                    IceConnectionState::Disconnected => {
                        if disconnected.is_none() {
                            metrics.ice_drops = metrics.ice_drops.saturating_add(1);
                        }
                        disconnected.get_or_insert(now);
                    }
                    IceConnectionState::Connected | IceConnectionState::Completed => {
                        *disconnected = None;
                    }
                    _ => {}
                }
                diag::log(
                    inst,
                    "ice_state",
                    json!({"id": id, "kind": kind, "state": ice_state_name(state)}),
                );
            }
            Event::PeerStats(s) => {
                metrics.on_peer_stats(&s);
                stats_tick = true;
                record_window_loss(s.egress_loss_fraction);
            }
            Event::MediaEgressStats(s) => {
                metrics.on_egress_stats(&s);
                stats_tick = true;
                record_window_loss(s.loss);
            }
            Event::MediaIngressStats(s) => metrics.on_ingress_stats(&s),
            _ => {}
        });
        *dead |= next.is_none();
        if stats_tick {
            p.red_state.on_stats(window_loss_pct, p.metrics.remote_lost);
        }
        p.sync_red(cap, gated);
        next.unwrap_or(now)
    }

    /// Highest active Opus bitrate across plugin peers, bits/s.
    fn plugin_bitrate(&self) -> u32 {
        self.peers
            .iter()
            .filter(|p| p.live && !p.web)
            .map(|p| p.opus_bitrate(self.cap))
            .max()
            .unwrap_or_else(|| host_peer_cap(self.cap, false))
    }

    /// Highest active Opus bitrate across browser listeners, bits/s.
    fn web_bitrate(&self) -> u32 {
        self.peers
            .iter()
            .filter(|p| p.live && p.web)
            .map(|p| p.opus_bitrate(self.cap))
            .max()
            .unwrap_or_else(|| host_peer_cap(self.cap, true))
    }

    /// Reported Opus bitrate for the editor: highest active (non-gated) peer path,
    /// so one slow listener does not make the room readout look throttled.
    pub fn bitrate(&self) -> u32 {
        let plugin_gated = self.is_gated(false);
        let web_gated = self.is_gated(true);
        self.peers
            .iter()
            .filter(|p| p.live && !(if p.web { web_gated } else { plugin_gated }))
            .map(|p| p.opus_bitrate(self.cap))
            .max()
            .or_else(|| {
                self.peers
                    .iter()
                    .filter(|p| p.live)
                    .map(|p| p.opus_bitrate(self.cap))
                    .max()
            })
            .unwrap_or_else(|| clamp_bps(self.cap))
    }

    /// Set the user's ceiling; each peer's BWE probes up to its active wire budget
    /// (RED + packet overhead) / 0.8 so 100% of its tier cap is reachable.
    pub fn set_cap(&mut self, cap: u32) {
        if cap != self.cap {
            self.cap = cap;
            let plugin_gated = self.is_gated(false);
            let web_gated = self.is_gated(true);
            for p in &mut self.peers {
                let peer_cap = p.effective_cap(cap);
                let frame = p.frame_samples();
                let gated = if p.web { web_gated } else { plugin_gated };
                p.red_state.on_cap_change(peer_cap, frame);
                p.sync_red(cap, gated);
                if !gated {
                    let want = bwe_target(peer_cap, frame, p.bwe_red);
                    p.rtc.bwe().set_desired_bitrate(Bitrate::bps(want));
                }
            }
        }
    }

    /// Peers whose mic is playing.
    pub fn talking(&self) -> usize {
        self.peers
            .iter()
            .filter(|p| p.web && p.voice.active())
            .count()
    }

    /// The worker's roster order is what browser listeners see on their page.
    pub fn roster(&mut self, slots: &[(String, usize, String)]) {
        self.roster = slots.to_vec();
        for p in &mut self.peers {
            if let Some((_, slot, name)) = slots.iter().find(|(id, _, _)| id == &p.id) {
                p.slot = (*slot).max(1);
                p.name.clone_from(name);
            }
        }
    }

    /// Keep the editor's source list in peer order, retaining its gain edits.
    pub fn sync_talkers(&mut self, talkers: &mut Vec<Talker>) {
        talkers.retain(|t| {
            t.id.starts_with("lan:") || self.peers.iter().any(|p| p.live && p.id == t.id)
        });
        for p in self.peers.iter_mut().filter(|p| p.live) {
            let slot = p.slot.max(1);
            let t = match talkers.iter_mut().find(|t| t.id == p.id) {
                Some(t) => t,
                None => {
                    talkers.push(Talker {
                        id: p.id.clone(),
                        slot,
                        name: if p.name.is_empty() && !p.web {
                            format!("Plugin {slot}")
                        } else {
                            p.name.clone()
                        },
                        plugin: !p.web,
                        stereo: false,
                        active: false,
                        peak: [0.0; CHANNELS],
                        gain_db: 0.0,
                        muted: false,
                    });
                    talkers.last_mut().unwrap()
                }
            };
            t.slot = slot;
            t.name = if p.name.is_empty() && !p.web {
                format!("Plugin {slot}")
            } else {
                p.name.clone()
            };
            t.plugin = !p.web;
            t.stereo = p.voice.stereo;
            t.active = p.voice.active();
            for (peak, next) in t.peak.iter_mut().zip(std::mem::take(&mut p.voice.peak)) {
                *peak = peak.max(next);
            }
            p.gain = if t.muted {
                0.0
            } else if t.gain_db.is_finite() {
                10.0_f32.powf(t.gain_db.clamp(-24.0, 12.0) / 20.0)
            } else {
                1.0
            };
        }
    }

    /// Mix peer inputs on the host's clock; plugin inputs also feed browsers.
    pub fn talk_back(&mut self, frames: usize, rate: u32, rx: &mut Producer<f32>, lan: &[f32]) {
        if rate == 0 {
            return;
        }
        if self.talk_rate != rate {
            self.talk_rate = rate;
            self.talk_queue.clear();
            self.talk_primed = false;
            self.owed = 0;
        }
        self.owed += frames as u64 * 48_000;
        let n = (self.owed / u64::from(rate)) as usize;
        self.owed %= u64::from(rate);
        self.remote.resize(n * CHANNELS, 0.0);
        self.remote.fill(0.0);
        for p in self.peers.iter_mut().filter(|p| !p.web) {
            p.voice.mix_into(&mut self.remote, p.gain);
        }
        self.browser_pcm.extend_from_slice(&self.remote);
        self.mix.clear();
        self.mix.extend_from_slice(&self.remote);
        for p in self.peers.iter_mut().filter(|p| p.web) {
            p.voice.mix_into(&mut self.mix, p.gain);
        }
        self.talk.clear();
        match resampler(&mut self.down, 48_000, rate) {
            Some(r) => r.run(&self.mix, &mut self.talk),
            None => self.talk.extend_from_slice(&self.mix),
        }
        // SRC emits complete 64-frame chunks; hold one tiny chunk of headroom
        // on non-48 kHz hosts (~1.3 ms) and consume on the DAW clock.
        self.talk_queue.extend(self.talk.drain(..));
        let headroom = if rate == 48_000 {
            0
        } else {
            (SRC_CHUNK as u64 * u64::from(rate)).div_ceil(48_000) as usize
        };
        self.talk_primed |= self.talk_queue.len() >= (frames + headroom) * CHANNELS;
        self.talk.resize(frames * CHANNELS, 0.0);
        self.talk.fill(0.0);
        if self.talk_primed {
            for dst in &mut self.talk {
                *dst = self.talk_queue.pop_front().unwrap_or(0.0);
            }
        }
        for (dst, src) in self.talk.iter_mut().zip(lan) {
            *dst += src;
        }
        if let Ok(chunk) = rx.write_chunk_uninit(self.talk.len()) {
            chunk.fill_from_iter(self.talk.iter().copied());
        }
    }

    /// Shared audio at `rate`, interleaved stereo. Encoded only while
    /// someone listens: 5 ms CELT for plugin peers, 10 ms CELT for browsers.
    pub fn audio(&mut self, samples: &[f32], lan: &[f32], rate: u32, now: Instant) {
        if self.live() == 0 {
            self.pcm.clear();
            self.web_pcm.clear();
            self.browser_pcm.clear();
            self.lan_pcm.clear();
            return;
        }
        let start_pcm = self.pcm.len();
        match resampler(&mut self.up, rate, 48_000) {
            Some(r) => r.run(samples, &mut self.pcm),
            None => self.pcm.extend_from_slice(samples),
        }
        let has_web = self.peers.iter().any(|p| p.live && p.web);
        let has_plugin = self.peers.iter().any(|p| p.live && !p.web);
        if has_web {
            self.web_pcm.extend_from_slice(&self.pcm[start_pcm..]);
            match resampler(&mut self.lan_up, rate, 48_000) {
                Some(r) => r.run(lan, &mut self.lan_pcm),
                None => self.lan_pcm.extend_from_slice(lan),
            }
        } else {
            self.web_pcm.clear();
            self.browser_pcm.clear();
            self.lan_pcm.clear();
        }
        let cap = self.cap;
        let inst = self.inst;

        // 1. Plugin peers: 5 ms CELT frames (FRAME_PLUGIN = 240), encoded per peer.
        while self.pcm.len() >= FRAME_PLUGIN * CHANNELS {
            let quiet = self.pcm[..FRAME_PLUGIN * CHANNELS]
                .iter()
                .all(|s| s.abs() < SILENT);
            let at = MediaTime::new(self.time, Frequency::FORTY_EIGHT_KHZ);
            self.time += FRAME_PLUGIN as u64;
            let was = self.silent_frames >= GATE_AFTER_FRAMES;
            self.silent_frames = if quiet {
                self.silent_frames.saturating_add(FRAME_PLUGIN as u32)
            } else {
                0
            };
            let gated = self.silent_frames >= GATE_AFTER_FRAMES;
            if gated != was {
                for p in self.peers.iter_mut().filter(|p| !p.web) {
                    let want = if gated {
                        u64::from(MIN_BPS)
                    } else {
                        bwe_target(p.effective_cap(cap), FRAME_PLUGIN, p.bwe_red)
                    };
                    p.rtc.bwe().set_desired_bitrate(Bitrate::bps(want));
                }
            }
            if !gated && has_plugin {
                let chunk = &self.pcm[..FRAME_PLUGIN * CHANNELS];
                let ice = &self.ice;
                let packet = &mut self.packet;
                for p in self.peers.iter_mut().filter(|p| p.live && !p.web) {
                    p.sync_red(cap, false);
                    p.enc.bitrate_bps = p.opus_bitrate(cap) as i32;
                    let n = p.enc.encode(chunk, FRAME_PLUGIN, packet).unwrap_or(0);
                    if n == 0 {
                        continue;
                    }
                    let data: Arc<[u8]> = packet[..n].into();
                    if let Some(w) = p.rtc.writer(p.mid) {
                        if w.write(PT, now, at, data).is_ok() {
                            p.tx_pkts = p.tx_pkts.saturating_add(1);
                        } else {
                            p.metrics.tx_errs = p.metrics.tx_errs.saturating_add(1);
                            p.dead = true;
                        }
                    }
                    p.next = Self::drain(p, ice, cap, false, now, inst);
                }
            }
            self.pcm.drain(..FRAME_PLUGIN * CHANNELS);
        }

        // 2. Browser listeners: 10 ms CELT frames (FRAME_WEB = 480) of host + plugin + LAN mix,
        // mixed once and encoded independently per browser peer.
        while has_web && self.web_pcm.len() >= FRAME_WEB * CHANNELS {
            self.mix.clear();
            self.mix
                .extend_from_slice(&self.web_pcm[..FRAME_WEB * CHANNELS]);
            self.web_pcm.drain(..FRAME_WEB * CHANNELS);
            let available = self.browser_pcm.len().min(FRAME_WEB * CHANNELS);
            for (dst, src) in self.mix.iter_mut().zip(self.browser_pcm.drain(..available)) {
                *dst += src;
            }
            let lan_available = self.lan_pcm.len().min(FRAME_WEB * CHANNELS);
            for (dst, src) in self.mix.iter_mut().zip(self.lan_pcm.drain(..lan_available)) {
                *dst += src;
            }
            let quiet = self.mix.iter().all(|s| s.abs() < SILENT);
            let at = MediaTime::new(self.web_time, Frequency::FORTY_EIGHT_KHZ);
            self.web_time += FRAME_WEB as u64;
            let was = self.web_silent_frames >= GATE_AFTER_FRAMES;
            self.web_silent_frames = if quiet {
                self.web_silent_frames.saturating_add(FRAME_WEB as u32)
            } else {
                0
            };
            let gated = self.web_silent_frames >= GATE_AFTER_FRAMES;
            if gated != was {
                for p in self.peers.iter_mut().filter(|p| p.web) {
                    let want = if gated {
                        u64::from(MIN_BPS)
                    } else {
                        bwe_target(p.effective_cap(cap), FRAME_WEB, p.bwe_red)
                    };
                    p.rtc.bwe().set_desired_bitrate(Bitrate::bps(want));
                }
            }
            if gated {
                continue;
            }
            let mix = &self.mix;
            let ice = &self.ice;
            let packet = &mut self.packet;
            for p in self.peers.iter_mut().filter(|p| p.live && p.web) {
                p.sync_red(cap, false);
                p.enc.bitrate_bps = p.opus_bitrate(cap) as i32;
                let n = p.enc.encode(mix, FRAME_WEB, packet).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let data: Arc<[u8]> = packet[..n].into();
                if let Some(w) = p.rtc.writer(p.mid) {
                    if w.write(PT, now, at, data).is_ok() {
                        p.tx_pkts = p.tx_pkts.saturating_add(1);
                    } else {
                        p.metrics.tx_errs = p.metrics.tx_errs.saturating_add(1);
                        p.dead = true;
                    }
                }
                p.next = Self::drain(p, ice, cap, false, now, inst);
            }
        }
    }

    /// Snapshot of host and per-peer link quality for local and signaling diagnostics.
    pub fn link_stats(&mut self, rate: u32, lan_peers: usize, underruns: u64) -> serde_json::Value {
        let cap = self.cap.clamp(MIN_BPS, MAX_BPS);
        let plugin_gated = self.silent_frames >= GATE_AFTER_FRAMES;
        let web_gated = self.web_silent_frames >= GATE_AFTER_FRAMES;
        let plugin_kbps = self.plugin_bitrate() / 1000;
        let web_kbps = self.web_bitrate() / 1000;
        let live = self.live();
        let peers: Vec<serde_json::Value> = self
            .peers
            .iter_mut()
            .map(|p| {
                let peak = std::mem::take(&mut p.voice.rx_peak);
                let peak_pct = (peak.clamp(0.0, 1.0) * 100.0).round() as u32;
                let buf_ms = (p.voice.playout.fill() as u64 * 1000) / 48_000;
                json!({
                    "id": p.id,
                    "kind": if p.web { "web" } else { "plugin" },
                    "live": p.live,
                    "estKbps": p.estimate / 1000,
                    "opusKbps": p.opus_bitrate(cap) / 1000,
                    "red": p.red,
                    "txPkts": p.tx_pkts,
                    "rxPkts": p.voice.rx_pkts,
                    "peakPct": peak_pct,
                    "bufMs": buf_ms,
                    "underruns": p.voice.playout.underruns,
                    "rttMs": p.metrics.rtt_ms,
                    "egressLossPct": p.metrics.egress_loss_pct,
                    "remoteLost": p.metrics.remote_lost,
                    "lostFrames": p.voice.decode.lost_frames,
                    "lossEvents": p.voice.decode.loss_events,
                    "lateDrops": p.voice.decode.late_drops,
                    "decodeErrs": p.voice.decode.decode_errs,
                    "dtxGaps": p.voice.decode.dtx_gaps,
                    "iceDrops": p.metrics.ice_drops,
                    "txErrs": p.metrics.tx_errs,
                })
            })
            .collect();
        json!({
            "t": "link",
            "ver": env!("CARGO_PKG_VERSION"),
            "os": std::env::consts::OS,
            "rate": rate,
            "capKbps": cap / 1000,
            "pluginKbps": plugin_kbps,
            "webKbps": web_kbps,
            "pluginGated": plugin_gated,
            "webGated": web_gated,
            "live": live,
            "lanPeers": lan_peers,
            "underruns": underruns,
            "udpSendErrs": self.ice.send_errs(),
            "peers": peers,
        })
    }
}

/// Join over the internet: one Rtc, answering the host's offer, with full
/// upstream BWE, RFC 2198 RED, 5 ms CELT upstream frames, and dual-sided UPnP/PCP.
pub struct Guest {
    inst: u64,
    ice: Ice,
    rtc: Option<(Rtc, Instant)>,
    mid: Option<Mid>,
    enc: OpusEncoder,
    up: Option<((u32, u32), Resample)>,
    send_pcm: Vec<f32>,
    packet: Vec<u8>,
    time: u64,
    decode: Decode,
    down: Option<((u32, u32), Resample)>,
    out: Vec<f32>,
    pending_rx: Vec<(Arc<[u8]>, u64)>,
    pub last_audio: Option<Instant>,
    generation: Option<String>,
    ever_connected: bool,
    dead: bool,
    disconnected: Option<Instant>,
    silent_frames: u32,
    cap: u32,
    estimate: u32,
    red_state: RedState,
    red: bool,
    bwe_red: bool,
    tx_pkts: u64,
    rx_pkts: u64,
    rx_peak: f32,
    metrics: LinkMetrics,
}

impl Guest {
    pub fn new(map: bool) -> Option<Self> {
        let mut enc = OpusEncoder::new(48_000, CHANNELS, Application::RestrictedLowDelay).ok()?;
        enc.bitrate_bps = MAX_BPS as i32;
        let uplink_cap = guest_uplink_cap(MAX_BPS);
        let red_state = RedState::new(uplink_cap, FRAME_PLUGIN);
        let initial_red = red_state.desired;
        Some(Self {
            inst: diag::next_instance(),
            ice: Ice::open(map)?,
            rtc: None,
            mid: None,
            enc,
            up: None,
            send_pcm: Vec::new(),
            packet: vec![0; 1500],
            time: 0,
            decode: Decode::new()?,
            down: None,
            out: Vec::new(),
            pending_rx: Vec::new(),
            last_audio: None,
            generation: None,
            ever_connected: false,
            dead: false,
            disconnected: None,
            silent_frames: 0,
            cap: MAX_BPS,
            estimate: bwe_target(uplink_cap, FRAME_PLUGIN, initial_red) as u32,
            red_state,
            red: initial_red,
            bwe_red: initial_red,
            tx_pkts: 0,
            rx_pkts: 0,
            rx_peak: 0.0,
            metrics: LinkMetrics::default(),
        })
    }

    /// Bind this guest to the owning session's diagnostic instance ID.
    pub fn set_inst(&mut self, inst: u64) {
        self.inst = inst;
    }

    fn effective_cap(&self) -> u32 {
        guest_uplink_cap(self.cap)
    }

    fn want_red(&self) -> bool {
        let cap = self.effective_cap();
        let est = self.live().then_some(self.estimate);
        self.red_state.desired && bwe_allows_red(self.red, est, cap, FRAME_PLUGIN)
    }

    pub fn offer(&mut self, sdp: &str, now: Instant) -> Option<String> {
        let mid_str = sdp
            .lines()
            .find_map(|line| line.strip_prefix("a=mid:"))?
            .trim();
        let uplink_cap = self.effective_cap();
        let red_state = RedState::new(uplink_cap, FRAME_PLUGIN);
        let initial_red = red_state.desired;
        let want = bwe_target(uplink_cap, FRAME_PLUGIN, initial_red);
        let mut rtc = new_rtc(now, true);
        rtc.bwe().set_desired_bitrate(Bitrate::bps(want));
        for c in self.ice.candidates() {
            rtc.add_local_candidate(c);
        }
        let answer = rtc
            .sdp_api()
            .accept_offer(SdpOffer::from_sdp_string(sdp).ok()?)
            .ok()?;
        let mid = Mid::from(mid_str);
        rtc.direct_api().set_red_send(mid, initial_red);
        let next = drain(&mut rtc, &self.ice, |_| {})?;
        self.rtc = Some((rtc, next));
        self.mid = Some(mid);
        self.generation = sdp
            .lines()
            .find_map(|l| l.strip_prefix("a=ice-ufrag:"))
            .map(|s| s.trim().to_owned());
        self.ever_connected = false;
        self.dead = false;
        self.disconnected = None;
        self.silent_frames = 0;
        self.last_audio = None;
        self.pending_rx.clear();
        self.decode = Decode::new()?;
        self.send_pcm.clear();
        self.time = 0;
        self.estimate = want as u32;
        self.red_state = red_state;
        self.red = initial_red;
        self.bwe_red = initial_red;
        self.tx_pkts = 0;
        self.rx_pkts = 0;
        self.rx_peak = 0.0;
        self.metrics = LinkMetrics::default();
        Some(patch_opus_sdp(&answer.to_sdp_string(), true))
    }

    fn sync_red(&mut self) {
        let want = self.want_red();
        let red_changed = want != self.red;
        if red_changed {
            self.red = want;
            if let (Some((rtc, _)), Some(mid)) = (self.rtc.as_mut(), self.mid) {
                rtc.direct_api().set_red_send(mid, want);
            }
        }
        let probe_red = self.red || self.red_state.desired;
        if red_changed || probe_red != self.bwe_red {
            self.bwe_red = probe_red;
            let uplink_cap = self.effective_cap();
            let gated = self.silent_frames >= GATE_AFTER_FRAMES;
            if !gated && let Some((rtc, _)) = self.rtc.as_mut() {
                rtc.bwe().set_desired_bitrate(Bitrate::bps(bwe_target(
                    uplink_cap,
                    FRAME_PLUGIN,
                    probe_red,
                )));
            }
        }
    }

    fn drain_rtc(&mut self, now: Instant) {
        let Some((rtc, next)) = self.rtc.as_mut() else {
            return;
        };
        let max_est =
            bwe_target(MAX_BPS, FRAME_PLUGIN, true).max(bwe_target(MAX_BPS, FRAME_PLUGIN, false));
        let inst = self.inst;
        let packets = &mut self.pending_rx;
        let disconnected = &mut self.disconnected;
        let ever_connected = &mut self.ever_connected;
        let estimate = &mut self.estimate;
        let metrics = &mut self.metrics;
        let mut stats_tick = false;
        let mut window_loss_pct: Option<f32> = None;
        let mut record_window_loss = |fraction: Option<f32>| {
            if let Some(f) = fraction
                && f.is_finite()
            {
                let pct = (f.clamp(0.0, 1.0) * 1000.0).round() / 10.0;
                window_loss_pct = Some(window_loss_pct.map_or(pct, |prev| prev.max(pct)));
            }
        };
        let drained = drain(rtc, &self.ice, |e| match e {
            Event::Connected => {
                *ever_connected = true;
                diag::log(
                    inst,
                    "ice_state",
                    json!({"role": "guest", "state": "dtls_connected"}),
                );
            }
            Event::MediaData(m) => packets.push((m.data, m.time.numer())),
            Event::EgressBitrateEstimate(
                BweKind::Twcc { estimate: b, .. } | BweKind::Remb { estimate: b, .. },
            ) => *estimate = b.as_u64().min(max_est) as u32,
            Event::IceConnectionStateChange(state) => {
                match state {
                    IceConnectionState::Disconnected => {
                        if disconnected.is_none() {
                            metrics.ice_drops = metrics.ice_drops.saturating_add(1);
                        }
                        disconnected.get_or_insert(now);
                    }
                    IceConnectionState::Connected | IceConnectionState::Completed => {
                        *ever_connected = true;
                        *disconnected = None;
                    }
                    _ => {}
                }
                diag::log(
                    inst,
                    "ice_state",
                    json!({"role": "guest", "state": ice_state_name(state)}),
                );
            }
            Event::PeerStats(s) => {
                metrics.on_peer_stats(&s);
                stats_tick = true;
                record_window_loss(s.egress_loss_fraction);
            }
            Event::MediaEgressStats(s) => {
                metrics.on_egress_stats(&s);
                stats_tick = true;
                record_window_loss(s.loss);
            }
            Event::MediaIngressStats(s) => metrics.on_ingress_stats(&s),
            _ => {}
        });
        match drained {
            Some(t) => *next = t,
            None => {
                self.dead = true;
                *next = now;
            }
        }
        if stats_tick {
            self.red_state
                .on_stats(window_loss_pct, self.metrics.remote_lost);
        }
        self.sync_red();
    }

    pub fn close(&mut self) {
        self.rtc = None;
        self.mid = None;
        self.last_audio = None;
        self.ever_connected = false;
        self.dead = false;
        self.disconnected = None;
        self.pending_rx.clear();
        self.red_state = RedState::new(self.effective_cap(), FRAME_PLUGIN);
        self.red = self.red_state.desired;
        self.bwe_red = self.red;
        self.tx_pkts = 0;
        self.rx_pkts = 0;
        self.rx_peak = 0.0;
        self.metrics = LinkMetrics::default();
    }

    pub fn live(&self) -> bool {
        self.rtc.as_ref().is_some_and(|(rtc, _)| rtc.is_connected())
    }

    /// True once WebRTC has connected and has not been torn down — stays true
    /// through transient ICE `Disconnected` recovery so a signaling reconnect
    /// does not abort recovery.
    pub fn has_session(&self) -> bool {
        self.rtc.is_some() && self.ever_connected
    }

    #[cfg(test)]
    pub(crate) fn force_disconnect_for_test(&mut self) {
        self.disconnected = Some(Instant::now() - RECONNECT_AFTER);
    }

    pub fn bitrate(&self) -> u32 {
        let cap = self.effective_cap();
        let est = self.live().then_some(self.estimate);
        let red = self.want_red();
        effective_bps(est, cap, FRAME_PLUGIN, red)
    }

    pub fn set_cap(&mut self, cap: u32) -> u32 {
        let clamped = clamp_bps(cap);
        if clamped != self.cap {
            self.cap = clamped;
            let uplink_cap = self.effective_cap();
            let gated = self.silent_frames >= GATE_AFTER_FRAMES;
            self.red_state.on_cap_change(uplink_cap, FRAME_PLUGIN);
            self.sync_red();
            if !gated && let Some((rtc, _)) = self.rtc.as_mut() {
                rtc.bwe().set_desired_bitrate(Bitrate::bps(bwe_target(
                    uplink_cap,
                    FRAME_PLUGIN,
                    self.bwe_red,
                )));
            }
        }
        let bps = self.bitrate();
        self.enc.bitrate_bps = bps as i32;
        bps
    }

    pub fn candidate(&mut self, candidate: &str, ufrag: &str) {
        if self.generation.as_deref() != Some(ufrag) {
            return;
        }
        if let Some((rtc, _)) = self.rtc.as_mut()
            && let Ok(c) = Candidate::from_sdp_string(candidate)
        {
            rtc.add_remote_candidate(c);
            self.drain_rtc(Instant::now());
        }
    }

    pub fn trickle(&mut self) -> Vec<(String, String)> {
        let candidates = self.ice.discoveries();
        let Some(ufrag) = self.generation.clone() else {
            return Vec::new();
        };
        let mut messages = Vec::new();
        for c in candidates {
            if let Some(candidate) = self
                .rtc
                .as_mut()
                .and_then(|(rtc, _)| rtc.add_local_candidate(c).map(Candidate::to_sdp_string))
            {
                messages.push((candidate, ufrag.clone()));
            }
        }
        if !messages.is_empty() {
            self.drain_rtc(Instant::now());
        }
        messages
    }

    /// Join's DAW input travels upstream on the same sendrecv track (5 ms CELT + RED).
    pub fn audio(&mut self, samples: &[f32], rate: u32, now: Instant) {
        if !self.live() || self.mid.is_none() {
            self.send_pcm.clear();
            return;
        }
        self.sync_red();
        let Some(mid) = self.mid else {
            return;
        };
        match resampler(&mut self.up, rate, 48_000) {
            Some(r) => r.run(samples, &mut self.send_pcm),
            None => self.send_pcm.extend_from_slice(samples),
        }
        let uplink_cap = self.effective_cap();
        self.enc.bitrate_bps =
            effective_bps(Some(self.estimate), uplink_cap, FRAME_PLUGIN, self.red) as i32;
        while self.send_pcm.len() >= FRAME_PLUGIN * CHANNELS {
            let chunk = &self.send_pcm[..FRAME_PLUGIN * CHANNELS];
            let n = self
                .enc
                .encode(chunk, FRAME_PLUGIN, &mut self.packet)
                .unwrap_or(0);
            let quiet = chunk.iter().all(|s| s.abs() < SILENT);
            let was = self.silent_frames >= GATE_AFTER_FRAMES;
            self.silent_frames = if quiet {
                self.silent_frames.saturating_add(FRAME_PLUGIN as u32)
            } else {
                0
            };
            let gated = self.silent_frames >= GATE_AFTER_FRAMES;
            if gated != was
                && let Some((rtc, _)) = self.rtc.as_mut()
            {
                let want = if gated {
                    u64::from(MIN_BPS)
                } else {
                    bwe_target(uplink_cap, FRAME_PLUGIN, self.bwe_red)
                };
                rtc.bwe().set_desired_bitrate(Bitrate::bps(want));
            }
            self.send_pcm.drain(..FRAME_PLUGIN * CHANNELS);
            let at = MediaTime::new(self.time, Frequency::FORTY_EIGHT_KHZ);
            self.time += FRAME_PLUGIN as u64;
            if n > 0 && !gated {
                let data: Arc<[u8]> = self.packet[..n].into();
                let wrote = self
                    .rtc
                    .as_mut()
                    .and_then(|(rtc, _)| rtc.writer(mid).map(|w| w.write(PT, now, at, data)));
                match wrote {
                    Some(Ok(())) => {
                        self.tx_pkts = self.tx_pkts.saturating_add(1);
                        self.drain_rtc(now);
                    }
                    Some(Err(_)) => {
                        self.metrics.tx_errs = self.metrics.tx_errs.saturating_add(1);
                        self.dead = true;
                    }
                    None => {}
                }
            }
        }
    }

    /// Network in, decoded audio out to `rx` at `rate`.
    /// Returns true when a failed connection needs a fresh hello.
    pub fn poll(&mut self, now: Instant, rate: u32, rx: &mut Producer<f32>) -> bool {
        if self.rtc.is_none() {
            return false;
        }
        while let Some((local, from, n)) = self.ice.recv() {
            let Ok(r) = Receive::new(Protocol::Udp, from, local, &self.ice.buf[..n]) else {
                continue;
            };
            let input = Input::Receive(now, r);
            let accepted = self.rtc.as_mut().is_some_and(|(rtc, _)| {
                if rtc.accepts(&input) {
                    if rtc.handle_input(input).is_err() {
                        self.dead = true;
                    }
                    true
                } else {
                    false
                }
            });
            if accepted {
                self.drain_rtc(now);
            }
        }
        let due = self.rtc.as_ref().is_some_and(|(_, next)| now >= *next);
        if due {
            if let Some((rtc, _)) = self.rtc.as_mut()
                && rtc.handle_input(Input::Timeout(now)).is_err()
            {
                self.dead = true;
            }
            self.drain_rtc(now);
        }
        let alive = self.rtc.as_ref().is_some_and(|(rtc, _)| rtc.is_alive());
        let timed_out = self
            .disconnected
            .is_some_and(|at| now.saturating_duration_since(at) >= RECONNECT_AFTER);
        let retry = self.dead || !alive || timed_out;
        if retry {
            let reason = if self.dead {
                "dead"
            } else if !alive {
                "not_alive"
            } else {
                "reconnect_timeout"
            };
            diag::log(
                self.inst,
                "guest_retry",
                json!({
                    "reason": reason,
                    "everConnected": self.ever_connected,
                    "txPkts": self.tx_pkts,
                    "rxPkts": self.rx_pkts,
                    "iceDrops": self.metrics.ice_drops,
                    "txErrs": self.metrics.tx_errs,
                }),
            );
            self.rtc = None;
            self.last_audio = None;
            self.ever_connected = false;
            self.dead = false;
            self.disconnected = None;
        }
        let packets = std::mem::take(&mut self.pending_rx);
        for (p, time) in packets {
            let pcm = self.decode.run(&p, time);
            if pcm.is_empty() {
                continue;
            }
            self.rx_pkts = self.rx_pkts.saturating_add(1);
            let max = pcm.iter().fold(0.0_f32, |m, s| m.max(s.abs()));
            self.rx_peak = self.rx_peak.max(max);
            self.last_audio = Some(now);
            self.out.clear();
            match resampler(&mut self.down, 48_000, rate) {
                Some(r) => r.run(pcm, &mut self.out),
                None => self.out.extend_from_slice(pcm),
            }
            // A full ring means playout is stalled; it trims itself on resume.
            if let Ok(chunk) = rx.write_chunk_uninit(self.out.len()) {
                chunk.fill_from_iter(self.out.iter().copied());
            }
        }
        retry
    }

    /// Snapshot of guest link quality for local and signaling diagnostics.
    pub fn link_stats(
        &mut self,
        rate: u32,
        latency_frames: u32,
        underruns: u64,
        lan: bool,
    ) -> serde_json::Value {
        let cap = self.cap.clamp(MIN_BPS, MAX_BPS);
        let live = self.live();
        let gated = self.silent_frames >= GATE_AFTER_FRAMES;
        let peak = std::mem::take(&mut self.rx_peak);
        let peak_pct = (peak.clamp(0.0, 1.0) * 100.0).round() as u32;
        let buf_ms = if rate > 0 {
            (u64::from(latency_frames) * 1000) / u64::from(rate)
        } else {
            0
        };
        json!({
            "t": "link",
            "ver": env!("CARGO_PKG_VERSION"),
            "os": std::env::consts::OS,
            "rate": rate,
            "capKbps": cap / 1000,
            "live": live,
            "estKbps": self.estimate / 1000,
            "opusKbps": self.bitrate() / 1000,
            "red": self.red,
            "gated": gated,
            "txPkts": self.tx_pkts,
            "rxPkts": self.rx_pkts,
            "peakPct": peak_pct,
            "bufMs": buf_ms,
            "underruns": underruns,
            "rttMs": self.metrics.rtt_ms,
            "egressLossPct": self.metrics.egress_loss_pct,
            "ingressLossPct": self.metrics.ingress_loss_pct,
            "remoteLost": self.metrics.remote_lost,
            "lostFrames": self.decode.lost_frames,
            "lossEvents": self.decode.loss_events,
            "lateDrops": self.decode.late_drops,
            "decodeErrs": self.decode.decode_errs,
            "dtxGaps": self.decode.dtx_gaps,
            "iceDrops": self.metrics.ice_drops,
            "txErrs": self.metrics.tx_errs,
            "udpSendErrs": self.ice.send_errs(),
            "lan": lan,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_bitrate_reaches_full_510_and_192_kbps_ceilings() {
        let now = Instant::now();
        let mut host = Host::new(false).unwrap();
        host.offer("plugin", false, now).unwrap();
        host.peers[0].live = true;
        assert_eq!(
            host.bitrate(),
            MAX_BPS,
            "510 kbps ceiling must be reachable"
        );
        host.set_cap(192_000);
        host.peers[0].estimate = bwe_target(192_000, FRAME_PLUGIN, true) as u32;
        assert_eq!(
            host.bitrate(),
            192_000,
            "192 kbps default must not throttle to 153.6k"
        );
        // Under congestion (200 kbps path), RED sheds so single-frame Opus budgets
        // 80% of path minus 5 ms header overhead (160_000 - 116_800 = 43_200 bps).
        host.peers[0].estimate = 200_000;
        assert!(!bwe_allows_red(true, Some(200_000), 192_000, FRAME_PLUGIN));
        assert_eq!(host.bitrate(), 43_200);
        // Under severe congestion (100 kbps path), Opus clamps to MIN_BPS with RED off.
        host.peers[0].estimate = 100_000;
        assert_eq!(host.bitrate(), MIN_BPS);
        // 10 ms web path at 100 kbps sheds RED and fits strictly within 100 kbps wire rate.
        assert!(!bwe_allows_red(true, Some(100_000), 192_000, FRAME_WEB));
        let web_opus = effective_bps(Some(100_000), 192_000, FRAME_WEB, false);
        assert_eq!(web_opus, MIN_BPS);
        assert!(wire_bps(web_opus, FRAME_WEB, false) < 100_000);
    }

    #[test]
    fn silent_host_does_not_throttle_browser_mix_bitrate() {
        let now = Instant::now();
        let mut host = Host::new(false).unwrap();
        host.set_cap(192_000);
        host.offer("plugin", false, now).unwrap();
        host.offer("browser", true, now).unwrap();
        host.peers[0].live = true;
        host.peers[1].live = true;
        // Plugin peer is gated (BWE dropped to MIN_BPS) while browser is actively receiving.
        host.silent_frames = GATE_AFTER_FRAMES;
        host.peers[0].estimate = MIN_BPS;
        host.peers[1].estimate = bwe_target(192_000, FRAME_WEB, true) as u32;
        assert_eq!(host.web_bitrate(), 192_000);
        assert_eq!(host.bitrate(), 192_000);
    }

    #[test]
    fn wire_rate_budgets_red_overhead_and_sheds_red_under_congestion() {
        let mut now = Instant::now();
        let mut host = Host::new(false).unwrap();
        let mut guest = Guest::new(false).unwrap();
        let offer = host.offer("plugin", false, now).unwrap();
        let answer = guest.offer(&offer, now).unwrap();
        host.answer("plugin", &answer);
        let (_, (mut rx, _)) = crate::rings();
        let start = Instant::now();
        while (host.live() == 0 || !guest.live()) && start.elapsed() < Duration::from_secs(5) {
            now = Instant::now();
            host.poll(now);
            guest.poll(now, 48_000, &mut rx);
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(host.live(), 1);
        assert!(guest.live());

        // Deterministic broadband stereo signal so Opus spends its full target bitrate.
        let mut seed: u32 = 0x1234_5678;
        let frame_pcm: Vec<f32> = (0..FRAME_PLUGIN * CHANNELS)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                ((seed as f32 / u32::MAX as f32) * 2.0 - 1.0) * 0.25
            })
            .collect();
        let lan_zero = [0.0f32; FRAME_PLUGIN * CHANNELS];
        // IPv4 (20 B) + UDP (8 B) header bytes per datagram.
        const IP_UDP_BYTES: u64 = 28;

        let mut measure_wire_bps = |cap: u32, forced_est: u32| -> (u64, u32, bool) {
            host.set_cap(cap);
            host.peers[0].estimate = forced_est;
            // Advance str0m's pacer and count real RTP wire bytes on guest's UDP socket
            // while forwarding STUN consent only (no loopback TWCC overwriting forced_est).
            let step = |host: &mut Host, guest: &mut Guest, now: &mut Instant| -> (u64, u64) {
                let mut bytes = 0u64;
                let mut pkts = 0u64;
                host.peers[0].estimate = forced_est;
                host.audio(&frame_pcm, &lan_zero, 48_000, *now);
                for _ in 0..5 {
                    *now += Duration::from_millis(1);
                    let p = &mut host.peers[0];
                    if *now >= p.next {
                        let _ = p.rtc.handle_input(Input::Timeout(*now));
                        p.next = Host::drain(p, &host.ice, host.cap, false, *now, host.inst);
                    }
                    while let Some((local, from, n)) = guest.ice.recv() {
                        // RFC 7983 / RFC 5761: RTP packets have version=2 (128..=191) and PT outside RTCP 64..=95.
                        let b0 = guest.ice.buf[0];
                        let pt = guest.ice.buf.get(1).copied().unwrap_or(0) & 0x7f;
                        if (128..=191).contains(&b0) && !(64..=95).contains(&pt) {
                            bytes += n as u64 + IP_UDP_BYTES;
                            pkts += 1;
                        }
                        if b0 <= 3
                            && let Ok(r) =
                                Receive::new(Protocol::Udp, from, local, &guest.ice.buf[..n])
                            && let Some((rtc, next)) = guest.rtc.as_mut()
                        {
                            let input = Input::Receive(*now, r);
                            if rtc.accepts(&input) {
                                let _ = rtc.handle_input(input);
                                *next = drain(rtc, &guest.ice, |_| {}).unwrap_or(*now);
                            }
                        }
                    }
                    while let Some((local, from, n)) = host.ice.recv() {
                        if host.ice.buf[0] <= 3
                            && let Ok(r) =
                                Receive::new(Protocol::Udp, from, local, &host.ice.buf[..n])
                        {
                            let p = &mut host.peers[0];
                            let input = Input::Receive(*now, r);
                            if p.rtc.accepts(&input) {
                                let _ = p.rtc.handle_input(input);
                                p.next =
                                    Host::drain(p, &host.ice, host.cap, false, *now, host.inst);
                            }
                        }
                    }
                }
                (bytes, pkts)
            };
            // Prime 20 frames (100 ms) so RED history & encoder rate settle.
            for _ in 0..20 {
                step(&mut host, &mut guest, &mut now);
            }
            // Measure 1.0 second (200 × 5 ms frames) of real SRTP/RTP/RED wire traffic.
            let mut wire_bytes: u64 = 0;
            let mut packets: u64 = 0;
            for _ in 0..200 {
                let (b, p) = step(&mut host, &mut guest, &mut now);
                wire_bytes += b;
                packets += p;
            }
            assert!(
                packets >= 195,
                "expected ~200 media packets/s, got {packets}"
            );
            host.peers[0].estimate = forced_est;
            (wire_bytes * 8, host.bitrate(), host.peers[0].red)
        };

        // 1. Healthy 192 kbps ceiling: RED stays on, full 192 kbps reached, wire <= 85% of BWE target.
        let est_192 = bwe_target(192_000, FRAME_PLUGIN, true) as u32;
        let (wire_192, opus_192, red_192) = measure_wire_bps(192_000, est_192);
        assert!(red_192, "healthy 192 kbps path keeps RED enabled");
        assert_eq!(opus_192, 192_000);
        assert!(
            wire_192 <= (u64::from(est_192) * 85) / 100,
            "192k wire {wire_192} bps exceeded 85% of estimate {est_192}"
        );

        // 2. Healthy 510 kbps ceiling: RED stays on, full 510 kbps reached, wire <= 85% of BWE target.
        let est_510 = bwe_target(510_000, FRAME_PLUGIN, true) as u32;
        let (wire_510, opus_510, red_510) = measure_wire_bps(510_000, est_510);
        assert!(red_510, "healthy 510 kbps path keeps RED enabled");
        assert_eq!(opus_510, 510_000);
        assert!(
            wire_510 <= (u64::from(est_510) * 85) / 100,
            "510k wire {wire_510} bps exceeded 85% of estimate {est_510}"
        );

        // 3. Congested 200 kbps path: sheds RED and stays strictly within 200 kbps path capacity!
        let (wire_200, opus_200, red_200) = measure_wire_bps(192_000, 200_000);
        assert!(!red_200, "200 kbps path must shed RED");
        assert_eq!(opus_200, 43_200);
        assert!(
            wire_200 <= 200_000,
            "congested 200k path overshot capacity: {wire_200} bps"
        );

        // 4. Severe 100 kbps congestion: RED stays off, wire drops far below old 286 kbps overshoot.
        let (wire_100, opus_100, red_100) = measure_wire_bps(192_000, 100_000);
        assert!(!red_100, "100 kbps path must keep RED off");
        assert_eq!(opus_100, MIN_BPS);
        assert!(
            wire_100 < 175_000,
            "100k path wire {wire_100} bps should stay near 5 ms + 32k floor (~149k), not 286k RED"
        );

        // 5. Hysteresis: 250 kbps holds RED off (within budget), 280 kbps cleanly re-enables RED.
        let (wire_250, _, red_250) = measure_wire_bps(192_000, 250_000);
        assert!(!red_250, "250 kbps hysteresis band holds RED off");
        assert!(
            wire_250 <= 250_000,
            "250k path wire {wire_250} bps exceeded 250k"
        );
        let (wire_280, _, red_280) = measure_wire_bps(192_000, 280_000);
        assert!(red_280, "280 kbps recovery must re-enable RED");
        assert!(
            wire_280 <= 280_000,
            "280k RED recovery wire {wire_280} bps exceeded 280k"
        );
    }

    #[test]
    fn talkback_preserves_tone_across_rates_and_network_blocks() {
        for rate in [8_000, 44_100, 48_000, 88_200, 96_000, 192_000, 384_000] {
            let mut host = Host::new(false).unwrap();
            host.offer("browser", true, Instant::now()).unwrap();
            let tone_pcm: Vec<f32> = (0..48_000)
                .flat_map(|i| {
                    let x = (i as f32 * 1_000.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5;
                    [x, -x]
                })
                .collect();
            let ((_, _), (mut rx, mut heard)) = crate::rings();
            let mut output = Vec::new();
            let mut fed = 0usize;
            let t0 = Instant::now();
            for step in 0..rate / 180 {
                // Feed realistic 48 kHz frames matching wall-clock elapsed time plus 1.5 block prime.
                let target_fed = (((step as usize + 2) * 180) as u64 * 48_000 / u64::from(rate))
                    .min(48_000) as usize;
                if target_fed > fed {
                    let arrival = t0 + Duration::from_secs_f64(fed as f64 / 48_000.0);
                    host.peers[0]
                        .voice
                        .playout
                        .push_at(&tone_pcm[fed * CHANNELS..target_fed * CHANNELS], arrival);
                    fed = target_fed;
                }
                host.talk_back(180, rate, &mut rx, &[0.0; 360]);
                let chunk = heard.read_chunk(heard.slots()).unwrap();
                let (a, b) = chunk.as_slices();
                output.extend(a.iter().chain(b).copied());
                chunk.commit_all();
            }
            let tail = &output[output.len() - rate as usize / 5..];
            let mut energy = 0.0;
            let (mut sin, mut cos) = (0.0, 0.0);
            for (i, pair) in tail.as_chunks::<CHANNELS>().0.iter().enumerate() {
                assert!((pair[0] + pair[1]).abs() < 1e-4, "stereo at {rate}");
                let phase = i as f64 * 1_000.0 * std::f64::consts::TAU / f64::from(rate);
                let x = f64::from(pair[0]);
                energy += x * x;
                sin += x * phase.sin();
                cos += x * phase.cos();
            }
            let n = (tail.len() / 2) as f64;
            let rms = (energy / n).sqrt();
            let tone = 2.0 * sin.hypot(cos) / n;
            assert!((0.33..0.37).contains(&rms), "rate {rate}: rms {rms}");
            assert!((0.47..0.53).contains(&tone), "rate {rate}: tone {tone}");
            assert!(host.talk_queue.len() < 8_192, "bounded SRC queue at {rate}");
        }
    }

    #[test]
    fn browser_candidates_require_an_answer_and_current_offer_generation() {
        let now = Instant::now();
        let mut host = Host::new(false).unwrap();
        let mut guest = Guest::new(false).unwrap();
        let offer = host.offer("phone", true, now).unwrap();
        assert!(offer.contains("stereo=1;sprop-stereo=1;maxaveragebitrate=510000"));
        assert!(
            offer.contains("red/48000/2"),
            "RFC 2198 RED must be offered"
        );
        let ufrag = host.peers[0].rtc.direct_api().local_ice_credentials().ufrag;
        let c = guest.ice.candidates().remove(0);
        let sdp = c.to_sdp_string();
        let absent = |host: &mut Host| !host.peers[0].rtc.direct_api().invalidate_candidate(&c);
        host.candidate("phone", &sdp, &ufrag);
        assert!(absent(&mut host), "candidate before answer is ignored");
        let without_candidates = |sdp: &str| {
            sdp.lines()
                .filter(|line| !line.starts_with("a=candidate:"))
                .collect::<Vec<_>>()
                .join("\r\n")
                + "\r\n"
        };
        let answer = guest.offer(&without_candidates(&offer), now).unwrap();
        host.answer("phone", "invalid SDP");
        assert!(
            host.awaiting("phone"),
            "invalid SDP cannot consume the offer"
        );
        host.answer("phone", &without_candidates(&answer));
        host.candidate("phone", &sdp, "oldGeneration");
        assert!(absent(&mut host), "stale candidate is ignored");
        host.candidate("phone", "malformed candidate", &ufrag);
        assert!(absent(&mut host));
        host.candidate("phone", &sdp, &ufrag);
        assert!(!absent(&mut host), "late candidate reaches the ICE agent");
        host.candidate("phone", &sdp, &ufrag);
        let (_, (mut rx, _)) = crate::rings();
        let start = Instant::now();
        while (host.live() == 0 || !guest.live()) && start.elapsed() < Duration::from_secs(5) {
            host.poll(Instant::now());
            guest.poll(Instant::now(), 48_000, &mut rx);
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            host.live(),
            1,
            "candidate-free SDP connects through trickle ICE"
        );
        assert!(guest.live());
        assert_eq!(guest.set_cap(192_000), 192_000);
        for _ in 0..80 {
            guest.audio(&[0.0; FRAME_PLUGIN * CHANNELS], 48_000, Instant::now());
        }
        assert_eq!(guest.silent_frames, 80 * FRAME_PLUGIN as u32);
        assert_eq!(
            guest.time,
            80 * FRAME_PLUGIN as u64,
            "silence preserves the RTP clock"
        );
        guest.audio(&[0.1; FRAME_PLUGIN * CHANNELS], 48_000, Instant::now());
        assert_eq!(
            guest.silent_frames, 0,
            "audio resumes immediately after silence"
        );
        let answer = guest
            .offer(&host.offer("phone", true, now).unwrap(), now)
            .unwrap();
        host.answer("phone", &without_candidates(&answer));
        host.candidate("phone", &sdp, &ufrag);
        assert!(absent(&mut host), "previous offer cannot alter replacement");
        guest.poll(Instant::now(), 48_000, &mut rx);
        guest.disconnected = Some(Instant::now());
        assert!(
            !guest.poll(Instant::now(), 48_000, &mut rx),
            "brief outages can recover"
        );
        guest.disconnected = Some(Instant::now() - RECONNECT_AFTER);
        assert!(
            guest.poll(Instant::now(), 48_000, &mut rx),
            "persistent outages request a new offer"
        );
        assert!(
            !guest.poll(Instant::now(), 48_000, &mut rx),
            "retry is requested once"
        );
    }

    #[test]
    fn late_host_addresses_reach_native_peers_with_current_generation() {
        let now = Instant::now();
        let mut host = Host::new(false).unwrap();
        let mut guest = Guest::new(false).unwrap();
        let offer = host.offer("plugin", false, now).unwrap();
        let answer = guest.offer(&offer, now).unwrap();
        host.answer("plugin", &answer);
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let c = Candidate::host(socket.local_addr().unwrap(), "udp").unwrap();
        host.ice.socks.push(socket);
        host.ice.discoveries.push(c.clone());
        let messages = host.trickle();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].0, "plugin");
        assert!(host.trickle().is_empty(), "discoveries are announced once");
        guest.candidate(&messages[0].1, "previousOffer");
        assert!(
            !guest
                .rtc
                .as_mut()
                .unwrap()
                .0
                .direct_api()
                .invalidate_candidate(&c)
        );
        guest.candidate(&messages[0].1, &messages[0].2);
        assert!(
            guest
                .rtc
                .as_mut()
                .unwrap()
                .0
                .direct_api()
                .invalidate_candidate(&c)
        );
    }

    /// Browsers send speech in Opus hybrid mode. The packets are libopus's, of
    /// a 300 Hz tone, 10 ms each, so our decoder is held to someone else's encoder.
    #[test]
    fn hybrid_voice_packets_from_libopus_decode_cleanly() {
        let mut rest: &[u8] = include_bytes!("testdata/hybrid-10ms-300hz.opus-packets");
        let mut decode = Decode::new().unwrap();
        let (mut heard, mut time) = (Vec::new(), 0);
        while let Some((len, tail)) = rest.split_first_chunk::<2>() {
            let (packet, next) = tail.split_at(usize::from(u16::from_le_bytes(*len)));
            assert!((12..16).contains(&(packet[0] >> 3)), "fixture is hybrid");
            heard.extend(decode.run(packet, time).iter().step_by(CHANNELS).copied());
            time += 480;
            rest = next;
        }
        assert_eq!(heard.len() as u64, time);
        // Whole tone periods after the codec settles; what is not tone is noise.
        let steady = &heard[9_600..];
        let (mut sin, mut cos, mut total) = (0.0f64, 0.0f64, 0.0f64);
        for (i, &s) in steady.iter().enumerate() {
            let phase = i as f64 * std::f64::consts::TAU / 160.0;
            sin += f64::from(s) * phase.sin();
            cos += f64::from(s) * phase.cos();
            total += f64::from(s).powi(2);
        }
        let share = 2.0 * (sin * sin + cos * cos) / steady.len() as f64 / total;
        assert!(share > 0.99, "tone is {share:.3} of the energy");
    }

    #[test]
    fn mono_decode_conceals_short_loss_without_queueing_dtx_silence() {
        let mut enc = OpusEncoder::new(48_000, 1, Application::RestrictedLowDelay).unwrap();
        let input: Vec<_> = (0..FRAME_PLUGIN)
            .map(|i| (i as f32 * std::f32::consts::TAU / 48.0).sin() * 0.2)
            .collect();
        let mut packet = vec![0; 1500];
        let n = enc.encode(&input, FRAME_PLUGIN, &mut packet).unwrap();
        packet.truncate(n);
        let mut decode = Decode::new().unwrap();
        let pcm = decode.run(&packet, 0);
        assert_eq!(pcm.len(), FRAME_PLUGIN * CHANNELS);
        assert!(pcm.as_chunks::<2>().0.iter().all(|pair| pair[0] == pair[1]));
        let pcm = decode.run(&packet, 2 * FRAME_PLUGIN as u64);
        assert_eq!(
            pcm.len(),
            2 * FRAME_PLUGIN * CHANNELS,
            "conceal one missing 5 ms frame"
        );
        assert!(pcm.iter().all(|s| s.is_finite()));
        assert!(
            decode.run(&packet, 2 * FRAME_PLUGIN as u64).is_empty(),
            "drop duplicate timestamps"
        );
        assert_eq!(
            decode.run(&packet, 24_000).len(),
            FRAME_PLUGIN * CHANNELS,
            "long silence adds no concealment backlog"
        );
    }

    /// With RFC 2198 RED [1], dropping 1 encrypted RTP packet in transit
    /// recovers the missing 5 ms frame losslessly upon arrival of packet 3 —
    /// ZERO reordering stall and ZERO lost frames!
    #[test]
    fn red_recovers_single_lost_rtp_packet_losslessly_with_zero_stall() {
        let now = Instant::now();
        let mut host = Host::new(false).unwrap();
        let mut guest = Guest::new(false).unwrap();
        let answer = guest
            .offer(&host.offer("plugin", false, now).unwrap(), now)
            .unwrap();
        host.answer("plugin", &answer);
        let (_, (mut rx, _)) = crate::rings();
        while (host.live() == 0 || !guest.live()) && now.elapsed() < Duration::from_secs(5) {
            host.poll(Instant::now());
            guest.poll(Instant::now(), 48_000, &mut rx);
            thread::sleep(Duration::from_millis(1));
        }
        assert!(guest.live());
        let now = Instant::now();
        let mut packets = 0;
        let mut received = Vec::new();
        for i in 0..3 {
            let at = now + Duration::from_millis(i * 5);
            host.audio(&[0.2; FRAME_PLUGIN * CHANNELS], &[], 48_000, at);
            host.poll(at);
            while let Some((local, from, n)) = guest.ice.recv() {
                let data = &guest.ice.buf[..n];
                let pt_val = if data.len() >= 2 { data[1] & 0x7f } else { 0 };
                let is_media_rtp = data.len() >= 12
                    && data[0] & 0xc0 == 0x80
                    && (pt_val == *PT || pt_val == *PT_RED)
                    && data[8..12] != [0, 0, 0, 0];
                if is_media_rtp {
                    packets += 1;
                    if packets == 2 {
                        continue; // Simulate packet 2 lost in transit!
                    }
                }
                let rtc = &mut guest.rtc.as_mut().unwrap().0;
                let packet = Receive::new(Protocol::Udp, from, local, data).unwrap();
                rtc.handle_input(Input::Receive(at, packet)).unwrap();
                drain(rtc, &guest.ice, |e| {
                    if let Event::MediaData(m) = e {
                        received.push(m.time.numer());
                    }
                });
            }
        }
        assert_eq!(packets, 3);
        assert_eq!(
            received,
            vec![0, 240, 480],
            "RFC 2198 RED recovers dropped packet 2 immediately on packet 3 arrival"
        );
    }

    #[test]
    fn stun_binding_round_trip_and_unique_txids() {
        let txid = [3; 12];
        assert_eq!(stun_request(txid).len(), 20);
        assert_ne!(random_txid(), random_txid(), "RFC 5389 unique txid");
        // Success with XOR-MAPPED-ADDRESS 203.0.113.7:40000.
        let mut p = vec![1, 1, 0, 12, 0x21, 0x12, 0xa4, 0x42];
        p.extend(txid);
        p.extend([0, 0x20, 0, 8, 0, 1]);
        p.extend((40_000u16 ^ 0x2112).to_be_bytes());
        p.extend((u32::from_be_bytes([203, 0, 113, 7]) ^ 0x2112_a442).to_be_bytes());
        assert_eq!(
            stun_response(&p, txid),
            Some(SocketAddr::from(([203, 0, 113, 7], 40_000)))
        );
        assert_eq!(stun_response(&p, [4; 12]), None);
        p[4] = 0;
        assert_eq!(stun_response(&p, txid), None, "validate the STUN cookie");
        let addr: std::net::Ipv6Addr = "2001:db8::7".parse().unwrap();
        let mut p = vec![1, 1, 0, 24, 0x21, 0x12, 0xa4, 0x42];
        p.extend(txid);
        let mask: Vec<_> = p[4..20].to_vec();
        p.extend([0, 0x20, 0, 20, 0, 2]);
        p.extend((40_000u16 ^ 0x2112).to_be_bytes());
        p.extend(
            addr.octets()
                .iter()
                .zip(mask)
                .map(|(byte, mask)| byte ^ mask),
        );
        assert_eq!(
            stun_response(&p, txid),
            Some(SocketAddr::new(addr.into(), 40_000))
        );
        assert_eq!(
            stun_response(&p[..p.len() - 1], txid),
            None,
            "reject truncated IPv6 responses"
        );
    }

    #[test]
    fn browser_voice_gain_applies_per_source() {
        let mut loud = Voice::new(false).unwrap();
        let mut quiet = Voice::new(false).unwrap();
        let samples: Vec<f32> = (0..640).flat_map(|_| [0.4, -0.4]).collect();
        loud.playout.push(&samples);
        quiet.playout.push(&samples);
        let mut out = vec![0.0; 256 * CHANNELS];
        loud.mix_into(&mut out, 2.0);
        quiet.mix_into(&mut out, 0.5);
        // After 144-frame fade-in, tail reaches steady 0.4*(2.0+0.5) = 1.0.
        let tail_l = out[255 * CHANNELS];
        let tail_r = out[255 * CHANNELS + 1];
        assert!((tail_l - 1.0).abs() < 1e-4, "tail_l {tail_l}");
        assert!((tail_r + 1.0).abs() < 1e-4, "tail_r {tail_r}");
        assert!(loud.peak[0] > 0.39 && loud.peak[1] > 0.39);
        assert!(loud.stereo);
    }

    #[test]
    fn browser_mix_excludes_its_own_microphone() {
        let mut host = Host::new(false).unwrap();
        let now = Instant::now();
        host.offer("plugin", false, now).unwrap();
        host.offer("browser", true, now).unwrap();
        for (peer, sample) in host.peers.iter_mut().zip([0.2, 0.3]) {
            let pcm: Vec<f32> = std::iter::repeat_n(sample, 1_440 * CHANNELS).collect();
            peer.voice.playout.push(&pcm);
        }
        let ((_, _), (mut rx, mut heard)) = crate::rings();
        host.talk_back(FRAME_WEB, 48_000, &mut rx, &[0.0; FRAME_WEB * CHANNELS]);
        // Tail sample past 144-frame fade-in reflects full plugin (0.2) and total (0.5).
        let idx = (FRAME_WEB - 1) * CHANNELS;
        assert!((host.browser_pcm[idx] - 0.2).abs() < 1e-5);
        let chunk = heard.read_chunk(heard.slots()).unwrap();
        let (a, b) = chunk.as_slices();
        let all = [a, b].concat();
        assert!((all[idx] - 0.5).abs() < 1e-5);
        for peer in &mut host.peers {
            peer.live = true;
        }
        host.audio(
            &vec![0.1; FRAME_WEB * CHANNELS],
            &[0.0; FRAME_WEB * CHANNELS],
            48_000,
            now,
        );
        assert!(
            (host.mix[idx] - 0.3).abs() < 1e-5,
            "browser gets host and plugin, not its mic"
        );
    }

    #[test]
    fn talkers_follow_sources_and_keep_gain() {
        let mut host = Host::new(false).unwrap();
        let now = Instant::now();
        host.offer("plugin", false, now).unwrap();
        host.offer("browser", true, now).unwrap();
        for peer in &mut host.peers {
            peer.live = true;
            let pcm: Vec<f32> = std::iter::repeat_n(0.1, 1_440 * CHANNELS).collect();
            peer.voice.playout.push(&pcm);
            let mut tmp = vec![0.0; 256 * CHANNELS];
            peer.voice.mix_into(&mut tmp, 1.0);
        }
        let mut talkers = Vec::new();
        host.sync_talkers(&mut talkers);
        assert_eq!(talkers.len(), 2);
        assert!(talkers[0].plugin);
        assert_eq!(talkers[1].slot, 2);
        assert_eq!(host.talking(), 1);
        host.roster(&[
            ("browser".into(), 1, "Maya".into()),
            ("plugin".into(), 2, String::new()),
        ]);
        host.sync_talkers(&mut talkers);
        assert_eq!(talkers[1].slot, 1);
        assert_eq!(talkers[1].name, "Maya");
        talkers[1].gain_db = -6.0;
        host.sync_talkers(&mut talkers);
        assert!((host.peers[1].gain - 0.501_187_2).abs() < 1e-6);
        talkers[1].muted = true;
        host.sync_talkers(&mut talkers);
        assert_eq!(host.peers[1].gain, 0.0);
        assert_eq!(talkers[1].gain_db, -6.0);
        // Reset peak then feed a louder burst while muted.
        talkers[1].peak = [0.0; CHANNELS];
        host.peers[1].voice.peak = [0.0; CHANNELS];
        let loud: Vec<f32> = (0..1_200).flat_map(|_| [0.25, -0.5]).collect();
        host.peers[1].voice.playout.push(&loud);
        let mut tmp = vec![0.0; 1_200 * CHANNELS];
        host.peers[1].voice.mix_into(&mut tmp, 0.0);
        host.sync_talkers(&mut talkers);
        assert!(
            (talkers[1].peak[0] - 0.25).abs() < 1e-4 && (talkers[1].peak[1] - 0.5).abs() < 1e-4,
            "muted mics still show incoming level: {:?}",
            talkers[1].peak
        );
        host.sync_talkers(&mut talkers);
        assert!(
            (talkers[1].peak[0] - 0.25).abs() < 1e-4,
            "peak waits for the editor to read it"
        );
        talkers[1].peak = [0.0; CHANNELS];
        host.sync_talkers(&mut talkers);
        assert_eq!(talkers[1].peak, [0.0; CHANNELS]);
        host.leave("browser");
        host.sync_talkers(&mut talkers);
        assert_eq!(talkers.len(), 1);
        assert!(talkers[0].plugin);
    }

    #[test]
    fn select_stun_targets_picks_one_per_server_per_family() {
        let cf1: SocketAddr = "162.159.207.0:3478".parse().unwrap();
        let cf2: SocketAddr = "162.159.207.1:3478".parse().unwrap();
        let cf6: SocketAddr = "[2606:4700:7::a29f:cf00]:3478".parse().unwrap();
        let g1: SocketAddr = "74.125.250.129:19302".parse().unwrap();
        let g6: SocketAddr = "[2001:4860:4864:5::81]:19302".parse().unwrap();
        let targets = select_stun_targets(&[vec![cf1, cf2, cf6], vec![g1, g6]]);
        assert_eq!(targets, vec![cf1, cf6, g1, g6]);
        let v4: Vec<_> = targets.into_iter().filter(|a| a.is_ipv4()).collect();
        assert_eq!(v4, vec![cf1, g1]);
    }

    #[test]
    fn host_and_guest_link_stats_report_version_bitrate_and_peers() {
        let now = Instant::now();
        let mut host = Host::new(false).unwrap();
        host.set_cap(192_000);
        let sdp = host.offer("42", false, now).unwrap();
        host.offer("99", true, now).unwrap();
        host.peers[0].live = true;
        host.peers[0].tx_pkts = 120;
        host.peers[0].voice.rx_pkts = 80;
        host.peers[0].voice.rx_peak = 0.5;
        host.peers[0]
            .metrics
            .record_rtt(Some(Duration::from_millis(42)));
        host.peers[0].metrics.record_egress_loss(Some(0.015));
        host.peers[0].metrics.record_egress_loss(None);
        let stats = host.link_stats(48_000, 1, 3);
        assert_eq!(stats["t"], "link");
        assert_eq!(stats["ver"], env!("CARGO_PKG_VERSION"));
        assert_eq!(stats["os"], std::env::consts::OS);
        assert_eq!(stats["capKbps"], 192);
        assert_eq!(stats["lanPeers"], 1);
        assert_eq!(stats["live"], 1);
        assert_eq!(stats["underruns"], 3);
        let peers = stats["peers"].as_array().unwrap();
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0]["id"], "42");
        assert_eq!(peers[0]["kind"], "plugin");
        assert_eq!(peers[0]["txPkts"], 120);
        assert_eq!(peers[0]["rxPkts"], 80);
        assert_eq!(peers[0]["opusKbps"], 192);
        assert_eq!(peers[0]["red"], true);
        assert_eq!(peers[0]["peakPct"], 50);
        assert_eq!(peers[0]["rttMs"], 42);
        assert_eq!(peers[0]["egressLossPct"], 1.5);
        // Peak resets after reporting so silent intervals read 0.
        assert_eq!(host.link_stats(48_000, 1, 3)["peers"][0]["peakPct"], 0);

        let mut guest = Guest::new(false).unwrap();
        guest.set_cap(510_000);
        guest.offer(&sdp, now).unwrap();
        guest.tx_pkts = 10;
        guest.rx_pkts = 25;
        guest.rx_peak = 0.25;
        let g = guest.link_stats(48_000, 960, 2, false);
        assert_eq!(g["t"], "link");
        assert_eq!(g["ver"], env!("CARGO_PKG_VERSION"));
        assert_eq!(g["capKbps"], 510);
        assert_eq!(g["red"], true);
        assert_eq!(g["txPkts"], 10);
        assert_eq!(g["rxPkts"], 25);
        assert_eq!(g["peakPct"], 25);
        assert_eq!(g["bufMs"], 20);
        assert_eq!(g["underruns"], 2);
        assert_eq!(guest.link_stats(48_000, 960, 2, false)["peakPct"], 0);
    }

    #[test]
    fn decode_tracks_packet_loss_late_drops_and_dtx_gaps_separately() {
        let mut enc = OpusEncoder::new(48_000, CHANNELS, Application::RestrictedLowDelay).unwrap();
        let mut dec = Decode::new().unwrap();
        let pcm = vec![0.1_f32; FRAME_PLUGIN * CHANNELS];
        let mut pkt = vec![0u8; 512];
        let n = enc.encode(&pcm, FRAME_PLUGIN, &mut pkt).unwrap();
        let pkt = &pkt[..n];

        assert!(!dec.run(pkt, 0).is_empty());
        // Duplicate / out-of-order late packet.
        assert!(dec.run(pkt, 0).is_empty());
        assert_eq!(dec.late_drops, 1);
        // 2 missing 5 ms frames (480 samples) -> PLC loss event.
        let out = dec.run(pkt, 3 * FRAME_PLUGIN as u64);
        assert_eq!(out.len(), 3 * FRAME_PLUGIN * CHANNELS);
        assert_eq!(dec.loss_events, 1);
        assert_eq!(dec.lost_frames, 2);
        // Long silence/DTX gap (> 60 ms) does not count as packet loss.
        assert!(!dec.run(pkt, 10_000).is_empty());
        assert_eq!(dec.dtx_gaps, 1);
        assert_eq!(dec.loss_events, 1);
    }

    #[test]
    fn host_offer_named_and_cached_roster_preserve_names_and_nonzero_slots() {
        let now = Instant::now();
        let mut host = Host::new(false).unwrap();
        // Roster arrives before offer for peer "7", and peer "8" supplies name in hello.
        host.roster(&[("7".into(), 0, "Lepepe67".into())]);
        assert!(host.offer_named("7", true, "", now).is_some());
        assert!(host.offer_named("8", true, "Andrew", now).is_some());
        for p in &mut host.peers {
            p.live = true;
        }
        let mut talkers = Vec::new();
        host.sync_talkers(&mut talkers);
        assert_eq!(talkers.len(), 2);
        assert_eq!(talkers[0].name, "Lepepe67");
        assert!(talkers[0].slot >= 1, "slot must never be 0");
        assert_eq!(talkers[1].name, "Andrew");
        assert!(talkers[1].slot >= 1, "slot must never be 0");
    }

    fn is_media_rtp(data: &[u8]) -> bool {
        let pt_val = data.get(1).copied().unwrap_or(0) & 0x7f;
        data.len() >= 12
            && data[0] & 0xc0 == 0x80
            && (pt_val == *PT || pt_val == *PT_RED)
            && data[8..12] != [0, 0, 0, 0]
    }

    struct TestBrowser {
        sock: UdpSocket,
        addr: SocketAddr,
        rtc: Rtc,
        next: Instant,
        connected: bool,
        buf: Vec<u8>,
    }

    impl TestBrowser {
        fn drain_rtc(
            rtc: &mut Rtc,
            sock: &UdpSocket,
            connected: &mut bool,
            mut on_media: impl FnMut(u64, &[u8]),
        ) -> Instant {
            loop {
                match rtc.poll_output().expect("browser rtc poll") {
                    Output::Timeout(t) => return t,
                    Output::Transmit(t) => {
                        let _ = sock.send_to(&t.contents, t.destination);
                    }
                    Output::Event(Event::Connected) => *connected = true,
                    Output::Event(Event::MediaData(m)) => on_media(m.time.numer(), &m.data),
                    Output::Event(_) => {}
                }
            }
        }

        fn connect(host: &mut Host, id: &str) -> Self {
            let now = Instant::now();
            let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            sock.set_nonblocking(true).unwrap();
            let addr = sock.local_addr().unwrap();
            let offer = host.offer(id, true, now).unwrap();
            let mut rtc = new_rtc(now, false);
            rtc.add_local_candidate(Candidate::host(addr, "udp").unwrap());
            let answer = rtc
                .sdp_api()
                .accept_offer(SdpOffer::from_sdp_string(&offer).unwrap())
                .unwrap();
            let mut connected = false;
            let next = Self::drain_rtc(&mut rtc, &sock, &mut connected, |_, _| {});
            host.answer(id, &answer.to_sdp_string());
            let mut browser = Self {
                sock,
                addr,
                rtc,
                next,
                connected,
                buf: vec![0u8; 2048],
            };
            let start = Instant::now();
            while (!host.has_session(id) || !browser.connected)
                && start.elapsed() < Duration::from_secs(5)
            {
                let t = Instant::now();
                host.poll(t);
                browser.step(t, |_, _| true, |_, _| {});
                thread::sleep(Duration::from_millis(1));
            }
            assert!(host.has_session(id), "host peer {id} failed to connect");
            assert!(browser.connected, "browser {id} failed to connect");
            browser
        }

        fn step(
            &mut self,
            now: Instant,
            mut accept_wire: impl FnMut(&[u8], bool) -> bool,
            mut on_media: impl FnMut(u64, &[u8]),
        ) {
            while let Ok((n, from)) = self.sock.recv_from(&mut self.buf) {
                let data = &self.buf[..n];
                let media = is_media_rtp(data);
                if !accept_wire(data, media) {
                    continue;
                }
                if let Ok(r) = Receive::new(Protocol::Udp, from, self.addr, data) {
                    let input = Input::Receive(now, r);
                    if self.rtc.accepts(&input) {
                        self.rtc.handle_input(input).unwrap();
                        self.next = Self::drain_rtc(
                            &mut self.rtc,
                            &self.sock,
                            &mut self.connected,
                            &mut on_media,
                        );
                    }
                }
            }
            if now >= self.next {
                self.rtc.handle_input(Input::Timeout(now)).unwrap();
                self.next = Self::drain_rtc(
                    &mut self.rtc,
                    &self.sock,
                    &mut self.connected,
                    &mut on_media,
                );
            }
        }
    }

    fn stereo_broadband_frame(frames: usize, seed: &mut u32) -> Vec<f32> {
        (0..frames * CHANNELS)
            .map(|_| {
                *seed ^= *seed << 13;
                *seed ^= *seed >> 17;
                *seed ^= *seed << 5;
                ((*seed as f32 / u32::MAX as f32) * 2.0 - 1.0) * 0.25
            })
            .collect()
    }

    fn stereo_440hz_frame(start_frame: usize, frames: usize) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * CHANNELS);
        for i in 0..frames {
            let phase = (start_frame + i) as f32 * 440.0 * std::f32::consts::TAU / 48_000.0;
            out.push(phase.sin() * 0.4);
            out.push(phase.cos() * 0.4);
        }
        out
    }

    /// Real `str0m` + `opus_rs` E2E verification of the browser 10 ms RED MTU fix:
    /// - Part A (`256 kbps`, RED on): dropping every 10th real SRTP packet recovers 100%
    ///   of dropped frames with 0 missing timestamps and 0 PLC loss events.
    /// - Part B (`510 kbps`, 0% loss): RED starts OFF, wire packets carry full ~510 kbps
    ///   Opus frames (no `PT_RED`, no 2x halving), and `effective_bps` stays at `510_000`.
    #[test]
    fn browser_10ms_red_recovers_100pct_at_256k_and_510k_never_budgets_broken_red() {
        // Part A: 256 kbps browser with RED active recovers 100% of dropped packets.
        {
            let mut host = Host::new(false).unwrap();
            host.set_cap(256_000);
            let mut browser = TestBrowser::connect(&mut host, "web-256");
            assert!(
                host.peers[0].red,
                "256 kbps browser must start with RED enabled"
            );
            assert!(red_fits(256_000, FRAME_WEB));
            assert!(!red_fits(510_000, FRAME_WEB));

            let mut now = Instant::now();
            let mut decode = Decode::new().unwrap();
            let mut received_times = Vec::new();
            let mut decoded_l = Vec::new();
            let mut wire_media_pkts = 0usize;
            let mut dropped_pkts = 0usize;
            let zero_lan = [0.0f32; FRAME_WEB * CHANNELS];

            // 1.5 s (150 × 10 ms frames) of real 440 Hz stereo audio.
            for frame_idx in 0..150usize {
                let pcm = stereo_440hz_frame(frame_idx * FRAME_WEB, FRAME_WEB);
                host.audio(&pcm, &zero_lan, 48_000, now);
                host.poll(now);
                browser.step(
                    now,
                    |_data, media| {
                        if media {
                            wire_media_pkts += 1;
                            // Drop every 10th real SRTP audio packet except the final packet
                            // (distance-1 RED recovers packet k on packet k+1 arrival).
                            if wire_media_pkts.is_multiple_of(10) && frame_idx < 149 {
                                dropped_pkts += 1;
                                return false;
                            }
                        }
                        true
                    },
                    |ts, opus| {
                        received_times.push(ts);
                        let samples = decode.run(opus, ts);
                        decoded_l.extend(samples.iter().step_by(CHANNELS).copied());
                    },
                );
                now += Duration::from_millis(10);
            }
            // Flush final in-flight packet.
            for _ in 0..3 {
                host.poll(now);
                browser.step(
                    now,
                    |_, _| true,
                    |ts, opus| {
                        received_times.push(ts);
                        let samples = decode.run(opus, ts);
                        decoded_l.extend(samples.iter().step_by(CHANNELS).copied());
                    },
                );
                now += Duration::from_millis(5);
            }

            assert!(
                dropped_pkts >= 14,
                "expected >= 14 dropped SRTP packets, got {dropped_pkts}"
            );
            assert!(
                received_times.len() >= 148,
                "expected ~150 decoded frames, got {}",
                received_times.len()
            );
            for pair in received_times.windows(2) {
                assert_eq!(
                    pair[1] - pair[0],
                    FRAME_WEB as u64,
                    "missing timestamp gap between {} and {}",
                    pair[0],
                    pair[1]
                );
            }
            assert_eq!(decode.lost_frames, 0, "RED must recover 100% of drops");
            assert_eq!(decode.loss_events, 0, "zero PLC loss events expected");
            assert_eq!(decode.decode_errs, 0, "zero Opus decode errors expected");
            // Verify real 440 Hz tone energy in the steady-state decoded tail.
            let tail = &decoded_l[decoded_l.len() - 24_000..];
            let (mut sin, mut cos, mut total) = (0.0f64, 0.0f64, 0.0f64);
            for (i, &s) in tail.iter().enumerate() {
                let phase = i as f64 * 440.0 * std::f64::consts::TAU / 48_000.0;
                sin += f64::from(s) * phase.sin();
                cos += f64::from(s) * phase.cos();
                total += f64::from(s).powi(2);
            }
            let tone_share = 2.0 * (sin * sin + cos * cos) / tail.len() as f64 / total;
            assert!(
                tone_share > 0.90,
                "expected clean 440 Hz tone after RED recovery, share={tone_share:.3}"
            );
        }

        // Part B: 510 kbps browser starts with RED OFF and budgets full 510 kbps (never halved).
        {
            let mut host = Host::new(false).unwrap();
            host.set_cap(510_000);
            let mut browser = TestBrowser::connect(&mut host, "web-510");
            assert!(
                !host.peers[0].red,
                "510 kbps browser must start with RED OFF (never budget broken RED)"
            );
            let est_510 = bwe_target(510_000, FRAME_WEB, false) as u32;
            let est_510_red = bwe_target(510_000, FRAME_WEB, true) as u32;
            assert_eq!(
                effective_bps(Some(est_510), 510_000, FRAME_WEB, false),
                510_000,
                "510 kbps browser without RED must not halve Opus bitrate"
            );
            assert_eq!(
                effective_bps(Some(est_510_red), 510_000, FRAME_WEB, true),
                RED_MAX_OPUS_BPS_WEB,
                "when RED is enabled on 10 ms browser, Opus must clamp to 256 kbps"
            );

            let mut now = Instant::now();
            let mut decode = Decode::new().unwrap();
            let mut seed = 0x5100_1234u32;
            let zero_lan = [0.0f32; FRAME_WEB * CHANNELS];
            let mut red_pt_pkts = 0usize;
            let mut opus_pt_pkts = 0usize;
            let mut opus_bytes_total = 0usize;
            let mut opus_frames = 0usize;

            // Pin the path estimate to cover 510 kbps so this test isolates
            // RFC 2198 RED MTU enforcement from BWE ramp time.
            for _ in 0..100 {
                let pcm = stereo_broadband_frame(FRAME_WEB, &mut seed);
                host.peers[0].estimate = est_510;
                host.audio(&pcm, &zero_lan, 48_000, now);
                host.poll(now);
                browser.step(
                    now,
                    |data, media| {
                        if media {
                            let pt = data[1] & 0x7f;
                            if pt == *PT_RED {
                                red_pt_pkts += 1;
                            } else if pt == *PT {
                                opus_pt_pkts += 1;
                            }
                        }
                        true
                    },
                    |ts, opus| {
                        opus_bytes_total += opus.len();
                        opus_frames += 1;
                        let _ = decode.run(opus, ts);
                    },
                );
                now += Duration::from_millis(10);
            }

            assert_eq!(red_pt_pkts, 0, "510 kbps clean browser must not wrap RED");
            assert!(
                opus_pt_pkts >= 95,
                "expected ~100 bare Opus SRTP packets, got {opus_pt_pkts}"
            );
            let avg_opus_bytes = opus_bytes_total / opus_frames.max(1);
            assert!(
                avg_opus_bytes >= 500,
                "expected full ~510 kbps (~637 B) Opus frames, got avg {avg_opus_bytes} B"
            );
            assert_eq!(decode.decode_errs, 0);
        }
    }

    /// Real `Host` + `Guest` + `str0m` RTCP RR / TWCC test proving adaptive RED:
    /// - Phase A (0% loss for 8 s virtual time): RTCP reports confirm 0% loss, RED sheds OFF,
    ///   and measured SRTP wire bytes/sec drop by >= 35%.
    /// - Phase B (5% real SRTP packet drops for 4 s virtual time): RTCP reports real loss,
    ///   RED flips ON automatically, and subsequent single-packet drops recover 100%.
    #[test]
    fn adaptive_red_sheds_on_clean_link_and_re_enables_on_real_packet_loss() {
        let mut host = Host::new(false).unwrap();
        let mut guest = Guest::new(false).unwrap();
        host.set_cap(256_000);
        guest.set_cap(256_000);
        let init_now = Instant::now();
        let offer = host.offer("plugin", false, init_now).unwrap();
        let answer = guest.offer(&offer, init_now).unwrap();
        host.answer("plugin", &answer);
        let (_, (mut rx, _)) = crate::rings();
        let start = Instant::now();
        while (host.live() == 0 || !guest.live()) && start.elapsed() < Duration::from_secs(5) {
            let t = Instant::now();
            host.poll(t);
            guest.poll(t, 48_000, &mut rx);
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(host.live(), 1);
        assert!(guest.live());
        assert_eq!(host.peers[0].effective_cap(host.cap), 320_000);
        assert_eq!(guest.effective_cap(), 510_000);
        assert!(host.peers[0].red, "plugin peer starts with RED ON");
        assert!(guest.red, "guest starts with RED ON");

        let mut now = Instant::now();
        let mut seed_h = 0x1111_2222u32;
        let mut seed_g = 0x3333_4444u32;
        let zero_lan = [0.0f32; FRAME_PLUGIN * CHANNELS];
        const IP_UDP_BYTES: u64 = 28;

        // Helper: relay 1 × 5 ms frame host <-> guest with optional host->guest media drop filter.
        #[allow(clippy::too_many_arguments)]
        fn step_5ms(
            host: &mut Host,
            guest: &mut Guest,
            now: &mut Instant,
            seed_h: &mut u32,
            seed_g: &mut u32,
            zero_lan: &[f32],
            mut keep_host_to_guest: impl FnMut(&[u8], bool) -> bool,
            mut on_guest_media: impl FnMut(u64, &[u8]),
        ) -> u64 {
            let h_pcm = stereo_broadband_frame(FRAME_PLUGIN, seed_h);
            let g_pcm = stereo_broadband_frame(FRAME_PLUGIN, seed_g);
            host.audio(&h_pcm, zero_lan, 48_000, *now);
            guest.audio(&g_pcm, 48_000, *now);
            let mut host_media_wire_bytes = 0u64;
            // Deliver host -> guest UDP datagrams with optional media drop filter.
            while let Some((local, from, n)) = guest.ice.recv() {
                let data = &guest.ice.buf[..n];
                let media = is_media_rtp(data);
                if media {
                    host_media_wire_bytes += n as u64 + IP_UDP_BYTES;
                }
                if !keep_host_to_guest(data, media) {
                    continue;
                }
                if let Ok(r) = Receive::new(Protocol::Udp, from, local, data) {
                    let accepted = guest.rtc.as_mut().is_some_and(|(rtc, _)| {
                        let input = Input::Receive(*now, r);
                        if rtc.accepts(&input) {
                            let _ = rtc.handle_input(input);
                            true
                        } else {
                            false
                        }
                    });
                    if accepted {
                        guest.drain_rtc(*now);
                        for (pkt, ts) in guest.pending_rx.drain(..) {
                            on_guest_media(ts, &pkt);
                        }
                    }
                }
            }
            // Drive host timers & incoming RTCP/TWCC/media from guest.
            host.poll(*now);
            // Drive guest timers (RTCP RR + stats) and deliver any emitted RTCP to host.
            if let Some((_, next)) = guest.rtc.as_ref()
                && *now >= *next
            {
                if let Some((rtc, _)) = guest.rtc.as_mut() {
                    let _ = rtc.handle_input(Input::Timeout(*now));
                }
                guest.drain_rtc(*now);
            }
            host.poll(*now);
            *now += Duration::from_millis(5);
            host_media_wire_bytes
        }

        // Phase A: 8.0 s (1,600 × 5 ms steps) of 0% packet loss.
        let mut wire_red_on: u64 = 0;
        let mut wire_red_off: u64 = 0;
        for step in 0..1_600usize {
            let b = step_5ms(
                &mut host,
                &mut guest,
                &mut now,
                &mut seed_h,
                &mut seed_g,
                &zero_lan,
                |_, _| true,
                |_, _| {},
            );
            // Measure 1 s while RED is ON (0.2..1.2 s) and 1 s after RED sheds (7.0..8.0 s).
            if (40..240).contains(&step) {
                wire_red_on += b;
            } else if (1_400..1_600).contains(&step) {
                wire_red_off += b;
            }
        }

        assert!(
            !host.peers[0].red,
            "Host RED must shed OFF after 6 s of confirmed 0% loss (calm={}, loss={:?}, remote_lost={})",
            host.peers[0].red_state.calm_windows,
            host.peers[0].metrics.egress_loss_pct,
            host.peers[0].metrics.remote_lost
        );
        assert!(
            !guest.red,
            "Guest RED must also shed OFF after 6 s of confirmed 0% loss"
        );
        assert!(
            wire_red_on > 0 && wire_red_off * 100 <= wire_red_on * 65,
            "expected >= 35% wire savings when RED sheds: on={wire_red_on} B/s, off={wire_red_off} B/s"
        );

        // Phase B: 4.0 s (800 × 5 ms steps) with real 5% SRTP packet drops (every 20th media pkt).
        let mut phase_b_media = 0usize;
        let mut phase_b_dropped = 0usize;
        for _ in 0..800usize {
            let _ = step_5ms(
                &mut host,
                &mut guest,
                &mut now,
                &mut seed_h,
                &mut seed_g,
                &zero_lan,
                |_data, media| {
                    if media {
                        phase_b_media += 1;
                        if phase_b_media.is_multiple_of(20) {
                            phase_b_dropped += 1;
                            return false;
                        }
                    }
                    true
                },
                |_, _| {},
            );
        }
        assert!(phase_b_dropped >= 35, "injected {phase_b_dropped} drops");
        assert!(
            host.peers[0].red,
            "Host RED must re-enable automatically on real 5% packet loss (loss={:?}, remote_lost={}, est={}, desired={}, hold={})",
            host.peers[0].metrics.egress_loss_pct,
            host.peers[0].metrics.remote_lost,
            host.peers[0].estimate,
            host.peers[0].red_state.desired,
            host.peers[0].red_state.loss_hold,
        );

        // Phase C: With RED automatically re-enabled, isolated single-packet drops recover 100%.
        // First send 2 clean frames so RED history contains the previous frame cleanly.
        let mut decode = Decode::new().unwrap();
        for _ in 0..2 {
            let _ = step_5ms(
                &mut host,
                &mut guest,
                &mut now,
                &mut seed_h,
                &mut seed_g,
                &zero_lan,
                |_, _| true,
                |ts, opus| {
                    let _ = decode.run(opus, ts);
                },
            );
        }
        decode.lost_frames = 0;
        decode.loss_events = 0;
        let mut phase_c_media = 0usize;
        let mut phase_c_dropped = 0usize;
        for step in 0..100usize {
            let _ = step_5ms(
                &mut host,
                &mut guest,
                &mut now,
                &mut seed_h,
                &mut seed_g,
                &zero_lan,
                |_data, media| {
                    if media {
                        phase_c_media += 1;
                        if phase_c_media.is_multiple_of(10) && step < 98 {
                            phase_c_dropped += 1;
                            return false;
                        }
                    }
                    true
                },
                |ts, opus| {
                    let _ = decode.run(opus, ts);
                },
            );
        }
        assert!(phase_c_dropped >= 9, "dropped {phase_c_dropped} packets");
        assert_eq!(
            decode.lost_frames, 0,
            "re-enabled RED must recover 100% of subsequent isolated drops"
        );
        assert_eq!(decode.loss_events, 0);
    }

    /// 1 real `Host` (`cap = 256_000`) streaming simultaneously to 2 real `str0m` browser
    /// receivers: Peer B's BWE drops to `120_000 bps` while Peer A stays healthy (`900_000 bps`).
    /// Per-peer `OpusEncoder` isolates them so Peer A receives full ~256 kbps frames while
    /// Peer B independently receives throttled frames, and both decode clean 440 Hz stereo audio.
    #[test]
    fn per_peer_encoders_isolate_slow_listener_from_fast_listener() {
        let mut host = Host::new(false).unwrap();
        host.set_cap(256_000);
        let mut peer_a = TestBrowser::connect(&mut host, "fast-browser");
        let mut peer_b = TestBrowser::connect(&mut host, "slow-browser");
        assert_eq!(host.live(), 2);

        let mut now = Instant::now();
        let zero_lan = [0.0f32; FRAME_WEB * CHANNELS];
        let mut dec_a = Decode::new().unwrap();
        let mut dec_b = Decode::new().unwrap();
        let mut sizes_a = Vec::new();
        let mut sizes_b = Vec::new();
        let mut pcm_a = Vec::new();
        let mut pcm_b = Vec::new();

        // Pump 1.0 s (100 × 10 ms frames) of real 440 Hz stereo audio with
        // pinned path estimates to isolate per-peer encoder sizing from BWE ramp time.
        for frame_idx in 0..100usize {
            let pcm = stereo_440hz_frame(frame_idx * FRAME_WEB, FRAME_WEB);
            host.peers[0].estimate = 900_000;
            host.peers[1].estimate = 120_000;
            host.audio(&pcm, &zero_lan, 48_000, now);
            // Re-pin simulated path capacities before draining feedback.
            host.peers[0].estimate = 900_000;
            host.peers[1].estimate = 120_000;
            host.poll(now);
            peer_a.step(
                now,
                |_, _| true,
                |ts, opus| {
                    sizes_a.push(opus.len());
                    pcm_a.extend_from_slice(dec_a.run(opus, ts));
                },
            );
            peer_b.step(
                now,
                |_, _| true,
                |ts, opus| {
                    sizes_b.push(opus.len());
                    pcm_b.extend_from_slice(dec_b.run(opus, ts));
                },
            );
            now += Duration::from_millis(10);
        }

        host.peers[0].estimate = 900_000;
        host.peers[1].estimate = 120_000;
        assert_eq!(host.peers[0].opus_bitrate(host.cap), 256_000);
        assert!(host.peers[1].opus_bitrate(host.cap) <= 40_000);
        assert_eq!(
            host.bitrate(),
            256_000,
            "Host UI bitrate reflects healthy peer, not stuck at slow peer"
        );

        assert!(sizes_a.len() >= 90 && sizes_b.len() >= 90);
        let avg_a = sizes_a[5..].iter().sum::<usize>() / sizes_a[5..].len();
        let avg_b = sizes_b[5..].iter().sum::<usize>() / sizes_b[5..].len();
        assert!(
            avg_a >= 280,
            "healthy Peer A must receive full ~256 kbps Opus packets (>= 280 B), got avg {avg_a} B"
        );
        assert!(
            avg_b <= 120,
            "congested Peer B must receive throttled Opus packets (<= 120 B), got avg {avg_b} B"
        );
        assert_eq!(dec_a.decode_errs, 0);
        assert_eq!(dec_b.decode_errs, 0);

        // Both peers decode clean 440 Hz stereo audio (L = sin, R = cos).
        for (label, pcm) in [("Peer A", &pcm_a), ("Peer B", &pcm_b)] {
            let tail = &pcm[pcm.len() - 16_000 * CHANNELS..];
            for ch in 0..CHANNELS {
                let (mut sin, mut cos, mut total) = (0.0f64, 0.0f64, 0.0f64);
                let n = tail.len() / CHANNELS;
                for i in 0..n {
                    let s = f64::from(tail[i * CHANNELS + ch]);
                    let phase = i as f64 * 440.0 * std::f64::consts::TAU / 48_000.0;
                    sin += s * phase.sin();
                    cos += s * phase.cos();
                    total += s * s;
                }
                let share = 2.0 * (sin * sin + cos * cos) / n as f64 / total;
                assert!(
                    share > 0.90,
                    "{label} ch{ch} 440 Hz purity too low: {share:.3}"
                );
            }
        }
    }

    /// Real 3-node E2E audio quality test:
    /// `Guest` (`cap = 256_000` -> auto `510 kbps` uplink) -> `Host` (`cap = 256_000` ->
    /// `256 kbps` browser mix) -> real `str0m` browser receiver.
    /// Pumps a real stereo multi-tone chord (220 + 330 + 440 + 880 Hz), aligns latency
    /// by cross-correlation, and proves SNR >= 24 dB with zero dropouts.
    #[test]
    fn guest_510k_to_host_256k_browser_double_encode_preserves_high_snr() {
        let mut host = Host::new(false).unwrap();
        let mut guest = Guest::new(false).unwrap();
        host.set_cap(256_000);
        guest.set_cap(256_000);

        // Connect Guest (plugin peer) to Host.
        let init_now = Instant::now();
        let offer = host.offer("guest-plugin", false, init_now).unwrap();
        let answer = guest.offer(&offer, init_now).unwrap();
        host.answer("guest-plugin", &answer);
        let (_, (mut guest_rx, _)) = crate::rings();
        let start = Instant::now();
        while (host.live() == 0 || !guest.live()) && start.elapsed() < Duration::from_secs(5) {
            let t = Instant::now();
            host.poll(t);
            guest.poll(t, 48_000, &mut guest_rx);
            thread::sleep(Duration::from_millis(1));
        }
        assert!(guest.live());
        assert_eq!(
            guest.bitrate(),
            MAX_BPS,
            "Guest at cap=256k must auto-promote uplink to 510 kbps"
        );

        // Connect real browser receiver to the same Host.
        let mut browser = TestBrowser::connect(&mut host, "browser-listener");
        assert_eq!(host.live(), 2);

        let total_steps = 200usize; // 1.0 s at 5 ms/step (48,000 stereo frames)
        let total_frames = total_steps * FRAME_PLUGIN;
        let mut ref_pcm = Vec::with_capacity(total_frames * CHANNELS);
        for i in 0..total_frames {
            let t = i as f64 / 48_000.0;
            let l = 0.22 * (std::f64::consts::TAU * 220.0 * t).sin()
                + 0.18 * (std::f64::consts::TAU * 330.0 * t).sin()
                + 0.20 * (std::f64::consts::TAU * 440.0 * t).sin()
                + 0.15 * (std::f64::consts::TAU * 880.0 * t).sin();
            let r = 0.18 * (std::f64::consts::TAU * 220.0 * t + 0.4).sin()
                + 0.22 * (std::f64::consts::TAU * 330.0 * t + 0.8).sin()
                + 0.15 * (std::f64::consts::TAU * 440.0 * t + 1.2).sin()
                + 0.20 * (std::f64::consts::TAU * 880.0 * t + 1.6).sin();
            ref_pcm.push(l as f32);
            ref_pcm.push(r as f32);
        }

        let (_, (mut host_rx, mut host_heard)) = crate::rings();
        let zero_host = [0.0f32; FRAME_PLUGIN * CHANNELS];
        let zero_lan = [0.0f32; FRAME_PLUGIN * CHANNELS];
        let mut browser_dec = Decode::new().unwrap();
        let mut browser_pcm = Vec::new();
        let t0 = Instant::now();

        for step in 0..total_steps {
            let deadline = t0 + Duration::from_millis((step as u64 + 1) * 5);
            if let Some(rem) = deadline.checked_duration_since(Instant::now()) {
                thread::sleep(rem);
            }
            let now = Instant::now();
            let start_s = step * FRAME_PLUGIN * CHANNELS;
            let chunk = &ref_pcm[start_s..start_s + FRAME_PLUGIN * CHANNELS];
            // 1. Guest encodes at 510 kbps and sends real SRTP to Host.
            guest.audio(chunk, 48_000, now);
            // 2. Host receives Guest SRTP -> decodes into peer.voice.playout.
            host.poll(now);
            guest.poll(now, 48_000, &mut guest_rx);
            // 3. Host mixes Guest voice into browser_pcm (talk_back) and drains host ring.
            host.talk_back(FRAME_PLUGIN, 48_000, &mut host_rx, &zero_lan);
            if let Ok(c) = host_heard.read_chunk(host_heard.slots()) {
                c.commit_all();
            }
            // 4. Host encodes 10 ms browser mix at 256 kbps and sends real SRTP to Browser.
            host.audio(&zero_host, &zero_lan, 48_000, now);
            host.poll(now);
            // 5. Browser receives real SRTP and decodes Opus.
            browser.step(
                now,
                |_, _| true,
                |ts, opus| {
                    browser_pcm.extend_from_slice(browser_dec.run(opus, ts));
                },
            );
        }

        assert_eq!(browser_dec.lost_frames, 0, "zero lost frames expected");
        assert_eq!(browser_dec.loss_events, 0, "zero loss events expected");
        assert_eq!(browser_dec.decode_errs, 0, "zero decode errors expected");
        let out_frames = browser_pcm.len() / CHANNELS;
        assert!(
            out_frames >= 36_000,
            "expected >= 36,000 decoded browser frames, got {out_frames}"
        );

        // Cross-correlate steady-state window (100 ms = 4,800 frames) within the physical
        // end-to-end latency range (0..50 ms) to align codec + playout lag (including
        // sub-sample fractional offset from StreamPlayout's Slip resampler).
        let win = 4_800usize;
        let out_start = out_frames - win - 240;
        let mut best_lag = 0usize;
        let mut best_corr = f64::NEG_INFINITY;
        for lag in 0..=2_400usize.min(out_start) {
            let ref_start = out_start - lag;
            let mut corr = 0.0f64;
            for i in (0..win).step_by(4) {
                corr += f64::from(browser_pcm[(out_start + i) * CHANNELS])
                    * f64::from(ref_pcm[(ref_start + i) * CHANNELS]);
            }
            if corr > best_corr {
                best_corr = corr;
                best_lag = lag;
            }
        }
        // Fine-tune integer lag +/- 8 samples at full resolution.
        let lo = best_lag.saturating_sub(8);
        let hi = (best_lag + 8).min(out_start);
        best_corr = f64::NEG_INFINITY;
        for lag in lo..=hi {
            let ref_start = out_start - lag;
            let mut corr = 0.0f64;
            for i in 0..win {
                corr += f64::from(browser_pcm[(out_start + i) * CHANNELS])
                    * f64::from(ref_pcm[(ref_start + i) * CHANNELS]);
            }
            if corr > best_corr {
                best_corr = corr;
                best_lag = lag;
            }
        }

        // Fine-tune fractional sub-sample delay and micro-slip within StreamPlayout's
        // +/-0.2% PI clock-drift tracking band so OS sleep jitter cannot mask codec SNR.
        let chord_at = |t: f64, ch: usize| -> f64 {
            if ch == 0 {
                0.22 * (std::f64::consts::TAU * 220.0 * t).sin()
                    + 0.18 * (std::f64::consts::TAU * 330.0 * t).sin()
                    + 0.20 * (std::f64::consts::TAU * 440.0 * t).sin()
                    + 0.15 * (std::f64::consts::TAU * 880.0 * t).sin()
            } else {
                0.18 * (std::f64::consts::TAU * 220.0 * t + 0.4).sin()
                    + 0.22 * (std::f64::consts::TAU * 330.0 * t + 0.8).sin()
                    + 0.15 * (std::f64::consts::TAU * 440.0 * t + 1.2).sin()
                    + 0.20 * (std::f64::consts::TAU * 880.0 * t + 1.6).sin()
            }
        };
        let mut best_lag_f = best_lag as f64;
        let mut best_ratio = 1.0f64;
        let mut best_err = f64::INFINITY;
        for r_step in -20..=20 {
            let ratio = 1.0 + r_step as f64 * 0.0001;
            for k in -20..=20 {
                let lag_f = best_lag as f64 + k as f64 * 0.05;
                let mut err = 0.0f64;
                for i in (0..win).step_by(8) {
                    let t = (out_start as f64 + i as f64 * ratio - lag_f) / 48_000.0;
                    let e = f64::from(browser_pcm[(out_start + i) * CHANNELS]) - chord_at(t, 0);
                    err += e * e;
                }
                if err < best_err {
                    best_err = err;
                    best_lag_f = lag_f;
                    best_ratio = ratio;
                }
            }
        }

        for ch in 0..CHANNELS {
            let mut sig_pow = 0.0f64;
            let mut err_pow = 0.0f64;
            for i in 0..win {
                let t = (out_start as f64 + i as f64 * best_ratio - best_lag_f) / 48_000.0;
                let r = chord_at(t, ch);
                let g = f64::from(browser_pcm[(out_start + i) * CHANNELS + ch]);
                let e = g - r;
                sig_pow += r * r;
                err_pow += e * e;
            }
            let snr_db = 10.0 * (sig_pow / err_pow.max(1e-18)).log10();
            assert!(
                snr_db >= 24.0,
                "Guest 510k -> Host 256k browser double-encode ch{ch} SNR {snr_db:.2} dB < 24 dB (lag={best_lag_f:.2}, ratio={best_ratio:.5})"
            );
        }
    }

    /// Real `str0m` UDP functional test for the remaining Phase 1 edge cases:
    /// 1. Guest → Host uplink RED sheds on clean 0% loss, then re-enables
    ///    automatically under real 5% SRTP packet drops on the guest uplink.
    /// 2. Live `256k -> 510k -> 256k` cap transitions on a browser peer keep
    ///    shed RED off until loss and clamp Opus to 256k during a loss hold.
    /// 3. Negative 24-bit RTCP `packets_lost` (`>= 0x80_0000`, decoded unsigned
    ///    by `str0m`) never triggers false RED or disables genuine loss tracking.
    #[test]
    fn guest_uplink_loss_cap_transitions_and_rtcp_negative_lost_guard() {
        let mut host = Host::new(false).unwrap();
        host.set_cap(256_000);
        let mut guest = Guest::new(false).unwrap();
        guest.set_cap(256_000);

        let init_now = Instant::now();
        let offer = host.offer("plugin-uplink", false, init_now).unwrap();
        let answer = guest.offer(&offer, init_now).unwrap();
        host.answer("plugin-uplink", &answer);

        let ((_, _), (mut g_rx, mut g_heard)) = crate::rings();
        let start = Instant::now();
        while (host.live() == 0 || !guest.live()) && start.elapsed() < Duration::from_secs(5) {
            let t = Instant::now();
            host.poll(t);
            guest.poll(t, 48_000, &mut g_rx);
            if let Ok(chunk) = g_heard.read_chunk(g_heard.slots()) {
                chunk.commit_all();
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(host.live(), 1);
        assert!(guest.live());

        let mut now = Instant::now();
        let mut seed_h = 0x1111_2222u32;
        let mut seed_g = 0x3333_4444u32;
        let zero_lan = [0.0f32; FRAME_PLUGIN * CHANNELS];

        #[allow(clippy::too_many_arguments)]
        fn step_5ms(
            host: &mut Host,
            guest: &mut Guest,
            g_rx: &mut rtrb::Producer<f32>,
            g_heard: &mut rtrb::Consumer<f32>,
            now: &mut Instant,
            seed_h: &mut u32,
            seed_g: &mut u32,
            zero_lan: &[f32],
            mut keep_guest_to_host: impl FnMut(&[u8], bool) -> bool,
        ) {
            let h_pcm = stereo_broadband_frame(FRAME_PLUGIN, seed_h);
            let g_pcm = stereo_broadband_frame(FRAME_PLUGIN, seed_g);
            host.audio(&h_pcm, zero_lan, 48_000, *now);
            guest.audio(&g_pcm, 48_000, *now);
            // Poll guest first so all guest->host RTP/RTCP packets (both immediate
            // and timeout-driven) sit in `host.ice` before we apply the drop filter.
            guest.poll(*now, 48_000, g_rx);
            if let Ok(chunk) = g_heard.read_chunk(g_heard.slots()) {
                chunk.commit_all();
            }
            // Deliver guest -> host datagrams with optional media drop filter.
            while let Some((local, from, n)) = host.ice.recv() {
                let data = &host.ice.buf[..n];
                let media = is_media_rtp(data);
                if !keep_guest_to_host(data, media) {
                    continue;
                }
                if let Ok(r) = Receive::new(Protocol::Udp, from, local, data) {
                    let input = Input::Receive(*now, r);
                    let gated_web = host.is_gated(true);
                    let gated_plugin = host.is_gated(false);
                    for p in &mut host.peers {
                        if p.rtc.accepts(&input) {
                            p.dead |= p.rtc.handle_input(input).is_err();
                            let gated = if p.web { gated_web } else { gated_plugin };
                            p.next = Host::drain(p, &host.ice, host.cap, gated, *now, host.inst);
                            break;
                        }
                    }
                }
            }
            // Drive host timers (RTCP RR + stats) now that `host.ice` is drained.
            host.poll(*now);
            *now += Duration::from_millis(5);
        }

        // Phase A: 8.0 s clean -> Guest uplink RED sheds OFF.
        for _ in 0..1_600 {
            step_5ms(
                &mut host,
                &mut guest,
                &mut g_rx,
                &mut g_heard,
                &mut now,
                &mut seed_h,
                &mut seed_g,
                &zero_lan,
                |_, _| true,
            );
        }
        assert!(
            !guest.red,
            "Guest uplink RED must shed OFF after 6 s of 0% loss"
        );

        // Phase B: 4.0 s with real 5% SRTP packet drops on Guest -> Host uplink.
        let mut g2h_media = 0usize;
        let mut g2h_dropped = 0usize;
        for _ in 0..800 {
            step_5ms(
                &mut host,
                &mut guest,
                &mut g_rx,
                &mut g_heard,
                &mut now,
                &mut seed_h,
                &mut seed_g,
                &zero_lan,
                |_, media| {
                    if media {
                        g2h_media += 1;
                        if g2h_media.is_multiple_of(20) {
                            g2h_dropped += 1;
                            return false;
                        }
                    }
                    true
                },
            );
        }
        assert!(
            g2h_dropped >= 35,
            "injected {g2h_dropped} guest->host drops"
        );
        assert!(
            guest.red,
            "Guest uplink RED must re-enable on real 5% guest->host packet loss (loss={:?}, lost={})",
            guest.metrics.egress_loss_pct, guest.metrics.remote_lost
        );

        // Cap-transition & negative-24-bit RTCP guard checks on RedState / browser Peer.
        let mut st = RedState::new(256_000, FRAME_WEB);
        for _ in 0..RED_CALM_SHED_WINDOWS {
            st.on_stats(Some(0.0), 0);
        }
        assert!(!st.desired, "RED must shed after 3 clean windows");
        // Negative 24-bit RTCP cumulative lost (e.g. -1 == 0x00ff_ffff) must be ignored.
        st.on_stats(Some(0.0), 0x00ff_ffff);
        assert!(
            !st.desired && st.loss_hold == 0 && st.last_seen_remote_lost == 0,
            "negative 24-bit RTCP lost must not trigger RED or poison watermark"
        );
        // Cap transition 256k -> 510k -> 256k while shed keeps RED off until real loss.
        st.on_cap_change(MAX_BPS, FRAME_WEB);
        st.on_cap_change(256_000, FRAME_WEB);
        assert!(!st.desired, "cap transition while shed must keep RED off");
        // Subsequent genuine positive loss still triggers RED cleanly.
        st.on_stats(Some(0.0), 1);
        assert!(
            st.desired && st.loss_hold == RED_LOSS_HOLD_WINDOWS,
            "genuine loss after negative RTCP value must still re-enable RED"
        );
        // Switching browser cap to 510k during loss hold keeps RED active and clamps Opus to 256k.
        st.on_cap_change(MAX_BPS, FRAME_WEB);
        assert!(
            st.desired,
            "loss hold must keep RED desired across cap change"
        );
        assert_eq!(
            effective_bps(Some(2_000_000), MAX_BPS, FRAME_WEB, true),
            RED_MAX_OPUS_BPS_WEB,
            "browser Opus must clamp to 256k while RED is held active at 510k cap"
        );
    }
}
