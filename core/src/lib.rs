//! RELAY core: the state the plugin, editor and network thread share, the
//! LAN wire format, the network thread ([`Link`]) and the playout buffer.
//!
//! Threads: the host audio thread only touches the two `rtrb` rings, the
//! peak tap and atomics. Sockets, strings and allocation live on the network thread.

mod diag;
mod mdns;
mod net;
mod playout;
mod portmap;
mod rtc;
mod signal;

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::Thread;

pub use diag::log_path;
pub use net::Link;
pub use playout::Playout;
pub use rtc::MAX_BPS;
pub use rtrb;

/// Share listens here; Join dials it when no port is given.
pub const PORT: u16 = 17_492;
/// The wire is always stereo; mono tracks are duplicated.
pub const CHANNELS: usize = 2;
/// Ring capacity in samples: a quarter second of stereo at 192 kHz.
pub const RING: usize = 48_000 * CHANNELS;
/// Signaling and the browser listen page: `https://{SITE}/{room}`.
pub const SITE: &str = "relay.matari-audio.com";

/// A source returning audio to the sharing plugin.
#[derive(Clone, Debug)]
pub struct Talker {
    pub id: String,
    pub slot: usize,
    pub name: String,
    pub plugin: bool,
    pub stereo: bool,
    pub active: bool,
    /// Unamplified L/R microphone peaks since the editor last read them.
    pub peak: [f32; CHANNELS],
    pub gain_db: f32,
    pub muted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Role {
    Off = 0,
    Share = 1,
    Join = 2,
    /// Enter a room; signaling elects the coordinator automatically.
    Room = 3,
}

impl Role {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Share,
            2 => Self::Join,
            3 => Self::Room,
            _ => Self::Off,
        }
    }
}

/// What the link is doing, for the editor's status line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Net {
    Idle = 0,
    /// Share: up, nobody listening yet. Join: looking for the room.
    Waiting = 1,
    /// Audio flowing over the LAN, uncompressed.
    Lan = 2,
    /// Audio flowing over the internet (WebRTC, Opus).
    Internet = 3,
    /// Cannot reach the signaling server; LAN still works.
    Offline = 4,
    /// Share: another plugin already hosts this room.
    Taken = 5,
    /// Join: the host refused our password.
    Denied = 6,
    /// Join: the sender's sample rate differs from ours.
    RateMismatch = 7,
}

impl Net {
    pub fn from_u8(v: u8) -> Self {
        [
            Self::Idle,
            Self::Waiting,
            Self::Lan,
            Self::Internet,
            Self::Offline,
            Self::Taken,
            Self::Denied,
            Self::RateMismatch,
        ]
        .get(usize::from(v))
        .copied()
        .unwrap_or(Self::Idle)
    }
}

/// The editor's meters: input (what is shared or played) and output
/// (what the plugin plays out). Indexes a [`Peaks`] frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Peak {
    InL = 0,
    InR = 1,
    OutL = 2,
    OutR = 3,
}

/// One block's peaks per frame, indexed by [`Peak`]. Wait-free for the
/// audio thread; when the editor falls 1024 blocks behind, newer blocks drop.
pub struct Peaks(moose_core::AudioTap<[f32; 4]>);

impl Default for Peaks {
    fn default() -> Self {
        Self(moose_core::AudioTap::new(1024, 1))
    }
}

impl Peaks {
    /// Audio thread: one block's peaks.
    pub fn push(&self, peaks: [f32; 4]) {
        self.0.push_frames(&[peaks]);
    }

    /// Editor: raise `held` to every block's peaks since the last call.
    pub fn take_into(&self, held: &mut [f32; 4]) {
        self.0.drain_with(|blocks| {
            for block in blocks {
                for (h, p) in held.iter_mut().zip(block) {
                    *h = h.max(*p);
                }
            }
        });
    }
}

/// Everything the plugin, the editor and the network thread share.
#[derive(Default)]
pub struct Shared {
    role: AtomicU8,
    /// Local host sample rate.
    pub rate: AtomicU32,
    /// Frames in the last host block.
    pub block: AtomicU32,
    /// Room name. With the password it makes the tag every packet carries.
    pub room: Mutex<String>,
    pub password: Mutex<String>,
    /// Proves to signaling that this instance owns its room. Random per
    /// project, saved with it.
    pub host_key: Mutex<String>,
    /// Join: a LAN `host[:port]` to dial directly. Empty: find the room by
    /// mDNS, then over the internet.
    pub peer: Mutex<String>,
    /// Bumped whenever room or password change, so the link rebuilds.
    pub config: AtomicU32,
    /// Share: listeners, LAN and internet. Join: 1 while audio arrives.
    pub peers: AtomicU32,
    /// Whether this instance currently coordinates the room.
    pub hosting: AtomicBool,
    /// Share: browser listeners whose mic is playing.
    pub talking: AtomicU32,
    /// Share: browser microphones and their individual monitor gains.
    pub talkers: Mutex<Vec<Talker>>,
    /// The internet bitrate ceiling the user picked, bits/s. 0: the
    /// most, [`MAX_BPS`].
    pub bitrate_cap: AtomicU32,
    /// What Opus encodes at now, bits/s; Share adapts to the listeners.
    pub bitrate: AtomicU32,
    /// Share: the bound LAN port. 0 when not bound.
    pub port: AtomicU32,
    /// Share: this machine's LAN address, `192.168.1.20` or `…:17493`.
    pub address: Mutex<String>,
    /// A [`Net`], written by the link.
    pub net: AtomicU8,
    /// Join: frames the playout buffer holds, written by the audio thread.
    pub latency: AtomicU32,
    /// Cumulative audio-thread playout underruns (mirrored lock-free from `Playout`).
    pub underruns: AtomicU64,
    /// Block peaks: the audio thread pushes, the editor takes.
    pub peaks: Peaks,
    /// Set while an editor is open: wakes it. Never lock blocking on the audio thread.
    pub ui_wake: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Link thread handle for lock-free, allocation-free audio-thread wakeups.
    link_thread: OnceLock<Thread>,
    stop: AtomicBool,
}

impl Shared {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    pub fn role(&self) -> Role {
        Role::from_u8(self.role.load(Relaxed))
    }

    pub fn set_role(&self, role: Role) {
        self.role.store(role as u8, Relaxed);
    }

    /// Replace one of the text settings and tell the link.
    pub fn set_text(&self, field: &Mutex<String>, value: &str) {
        let changed = {
            let mut guard = field.lock().unwrap_or_else(|e| e.into_inner());
            if *guard != value {
                value.clone_into(&mut guard);
                self.config.fetch_add(1, Relaxed);
                true
            } else {
                false
            }
        };
        if changed {
            self.wake_ui();
        }
    }

    pub fn net(&self) -> Net {
        Net::from_u8(self.net.load(Relaxed))
    }

    pub fn set_net(&self, net: Net) {
        if self.net.swap(net as u8, Relaxed) != net as u8 {
            self.wake_ui();
        }
    }

    /// Store `value` in a counter the editor shows; wake it on a change.
    pub fn put(&self, field: &AtomicU32, value: u32) {
        if field.swap(value, Relaxed) != value {
            self.wake_ui();
        }
    }

    /// Wake an open editor to redraw link state. Not for the audio thread:
    /// it waits for the lock.
    pub fn wake_ui(&self) {
        if let Some(wake) = self
            .ui_wake
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            wake();
        }
    }

    pub fn text(field: &Mutex<String>) -> String {
        field.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn set_link_thread(&self, thread: Thread) {
        let _ = self.link_thread.set(thread);
    }

    /// Wake the network thread immediately when new audio arrives.
    /// Allocation-free and non-blocking (safe on the audio thread; `Thread::unpark`
    /// may invoke `futex_wake` on Linux when the link thread is parked).
    pub fn wake_link(&self) {
        if let Some(t) = self.link_thread.get() {
            t.unpark();
        }
    }
}

/// The 8-byte room tag: packets without it are ignored. Not encryption --
/// it keeps strangers and other rooms out, and a password makes it unguessable.
pub fn tag(room: &str, password: &str) -> [u8; 8] {
    use sha2::{Digest, Sha256};
    let digest = Sha256::new()
        .chain_update(slug(room))
        .chain_update([0])
        .chain_update(password)
        .finalize();
    let mut tag = [0; 8];
    tag.copy_from_slice(&digest[..8]);
    tag
}

/// The LAN wire. One UDP datagram:
/// `"RL" kind:u8 channels:u8 tag:[u8;8] rate:u32 frame:u64 samples:[f32]`,
/// little-endian, samples interleaved.
pub mod wire {
    pub const HELLO: u8 = 0;
    pub const AUDIO: u8 = 1;
    pub const BYE: u8 = 2;
    pub const HEADER: usize = 24;
    /// Frames per datagram: 180 stereo f32 frames + header = 1464 bytes, under
    /// a 1500 MTU so nothing fragments.
    pub const MAX_FRAMES: usize = 180;

    pub struct Packet<'a> {
        pub kind: u8,
        pub tag: [u8; 8],
        pub rate: u32,
        pub frame: u64,
        pub samples: &'a [u8],
    }

    pub fn encode(
        out: &mut Vec<u8>,
        kind: u8,
        tag: [u8; 8],
        rate: u32,
        frame: u64,
        samples: &[f32],
    ) {
        out.clear();
        out.extend_from_slice(b"RL");
        out.extend_from_slice(&[kind, super::CHANNELS as u8]);
        out.extend_from_slice(&tag);
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&frame.to_le_bytes());
        for s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
    }

    pub fn decode(buf: &[u8]) -> Option<Packet<'_>> {
        if buf.len() < HEADER || &buf[..2] != b"RL" || usize::from(buf[3]) != super::CHANNELS {
            return None;
        }
        let samples = &buf[HEADER..];
        if !samples.len().is_multiple_of(4 * super::CHANNELS) {
            return None;
        }
        Some(Packet {
            kind: buf[2],
            tag: buf[4..12].try_into().ok()?,
            rate: u32::from_le_bytes(buf[12..16].try_into().ok()?),
            frame: u64::from_le_bytes(buf[16..24].try_into().ok()?),
            samples,
        })
    }

    pub fn samples(bytes: &[u8]) -> impl Iterator<Item = f32> + '_ {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
}

/// A room name as signaling and URLs accept it: lowercase `a-z0-9-`,
/// at most 48 characters.
pub fn slug(room: &str) -> String {
    let room = room.trim();
    let room = room
        .strip_prefix("https://")
        .or_else(|| room.strip_prefix("http://"))
        .unwrap_or(room);
    let prefix = format!("{SITE}/");
    let room = room.strip_prefix(&prefix).unwrap_or(room);
    let room = room.split(['?', '#']).next().unwrap_or(room);
    let mut out = String::new();
    for c in room.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.truncate(48);
    out.trim_end_matches('-').to_owned()
}

/// A random hex key, 32 characters.
pub fn random_key() -> String {
    use std::hash::{BuildHasher, RandomState};
    (0..2)
        .map(|i| format!("{:016x}", RandomState::new().hash_one(i)))
        .collect()
}

/// A fresh three-word room name, `quiet-dusty-papaya`. Unique enough per
/// instance; the password is what keeps a room private.
pub fn room_name() -> String {
    use std::hash::{BuildHasher, RandomState};
    const ADJ: &[&str] = &[
        "big", "quiet", "late", "warm", "cold", "loud", "soft", "bright", "dark", "wild", "rusty",
        "dusty", "sweet", "heavy", "sharp", "slow", "fast", "deep", "tiny", "pale", "calm", "odd",
        "bold", "polar", "lunar", "still", "vivid", "gold",
    ];
    const NOUN: &[&str] = &[
        "papaya", "mango", "cedar", "river", "stone", "fox", "wolf", "moth", "ember", "comet",
        "attic", "kettle", "drum", "piano", "fader", "meter", "booth", "lamp", "tape", "reel",
        "stem", "plate", "spring", "canyon", "meadow", "velvet", "copper", "quartz",
    ];
    let z = RandomState::new().hash_one(std::process::id()) as usize;
    let (a, b) = (z % ADJ.len(), (z / ADJ.len()) % (ADJ.len() - 1));
    let b = if b >= a { b + 1 } else { b };
    format!("{}-{}-{}", ADJ[a], ADJ[b], NOUN[(z >> 32) % NOUN.len()])
}

pub type Ring = (rtrb::Producer<f32>, rtrb::Consumer<f32>);

/// The two rings between the audio thread and the link, sized [`RING`]:
/// (shared audio, played audio).
pub fn rings() -> (Ring, Ring) {
    (rtrb::RingBuffer::new(RING), rtrb::RingBuffer::new(RING))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_links_match_typed_room_names() {
        for room in [
            "https://relay.matari-audio.com/studio-room",
            "http://relay.matari-audio.com/studio-room/",
            "relay.matari-audio.com/studio-room?from=invite#listen",
        ] {
            assert_eq!(slug(room), "studio-room");
            assert_eq!(tag(room, "pw"), tag("studio-room", "pw"));
        }
    }

    #[test]
    fn wire_round_trip_and_rejects_garbage() {
        let mut buf = Vec::new();
        let t = tag("big-filthy-papaya", "");
        wire::encode(&mut buf, wire::AUDIO, t, 48_000, 7, &[0.5, -0.25]);
        let p = wire::decode(&buf).unwrap();
        assert_eq!(
            (p.kind, p.tag, p.rate, p.frame),
            (wire::AUDIO, t, 48_000, 7)
        );
        assert_eq!(wire::samples(p.samples).collect::<Vec<_>>(), [0.5, -0.25]);
        assert!(wire::decode(&buf[..10]).is_none());
        assert!(wire::decode(&buf[..buf.len() - 1]).is_none());
        assert!(wire::decode(b"XXXXXXXXXXXXXXXXXXXXXXXXXXXX").is_none());
        assert_ne!(tag("room", ""), tag("room", "pw"));
        assert_eq!(tag(" Room ", "pw"), tag("room", "pw"));
        assert_eq!(slug(" Big Room!/x-"), "big-room-x");
        assert_ne!(random_key(), random_key());
    }
}
