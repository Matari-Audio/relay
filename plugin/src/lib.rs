//! RELAY: an insert that shares the track it sits on, or plays someone
//! else's. The audio thread only moves samples through two `rtrb` rings;
//! the link thread in `relay-core` does the networking.
#![forbid(unsafe_code)]

mod ui;

use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, RwLock, Weak};

use moose::prelude::*;
use moose_core::custom_state::{PersistField, StateCursor};
use moose_morf::TypedBridge;
use relay_core::{Link, Playout, Role, Shared};

pub(crate) use RelayParamsParamId as P;

/// −60 dB, the meters' linear floor: signals at or below it never wake an idle editor.
const METER_FLOOR: f32 = 0.001;

#[derive(ParamEnum, Debug)]
pub enum Mode {
    #[name = "Off"]
    Off,
    #[name = "Share"]
    Share,
    #[name = "Join"]
    Join,
}

/// The ceiling for internet audio. Opus adapts below it to the slowest
/// listener's connection.
#[derive(ParamEnum, Debug)]
pub enum Quality {
    #[name = "510 kbps"]
    Max,
    #[name = "192 kbps"]
    High,
    #[name = "128 kbps"]
    Medium,
    #[name = "64 kbps"]
    Low,
}

impl Quality {
    pub fn bps(&self) -> u32 {
        match self {
            Self::Max => relay_core::MAX_BPS,
            Self::High => 192_000,
            Self::Medium => 128_000,
            Self::Low => 64_000,
        }
    }
}

#[derive(Params)]
pub struct RelayParams {
    #[param(
        name = "Mode",
        default = 1,
        desc = "Connects this track to the room or leaves it off"
    )]
    pub mode: EnumParam<Mode>,
    /// Level of this plugin's output: what you hear.
    #[param(
        name = "Output",
        range = "linear(-24, 12)",
        unit = "dB",
        default = 0.0,
        desc = "Output level trim for what you hear from this track",
        detents = [-12.0, -6.0, 0.0, 6.0],
        snap = "db"
    )]
    pub output: FloatParam,
    /// Level of the room's audio: what is shared (Share) or played (Join).
    #[param(
        name = "Input",
        range = "linear(-24, 12)",
        unit = "dB",
        default = 0.0,
        desc = "Level of the audio sent to or received from the room",
        detents = [-12.0, -6.0, 0.0, 6.0],
        snap = "db"
    )]
    pub input: FloatParam,
    #[param(
        name = "Internet quality",
        default = 1,
        desc = "Maximum Opus bitrate for internet streaming; adapts down to the slowest listener"
    )]
    pub quality: EnumParam<Quality>,
    #[param(
        name = "Mute input",
        default = false,
        desc = "Mutes audio sent to the room without affecting local monitoring"
    )]
    pub mute_input: BoolParam,
    #[param(
        name = "Mute output",
        default = false,
        desc = "Mutes this plugin's local audio output"
    )]
    pub mute_output: BoolParam,
    #[param(
        name = "Local passthrough",
        default = true,
        desc = "Passes dry local track audio through alongside incoming room audio"
    )]
    pub passthrough: BoolParam,
    /// False: Matari's pixel style. True: the smooth Standard style.
    #[persist = "standard_ui"]
    pub standard_ui: RwLock<bool>,
    /// Last closed editor size as `"WxH"`, empty for default [`ui::SIZE`].
    #[persist = "editor_size"]
    pub editor_size: RwLock<String>,
    #[persist = "session"]
    pub link: Session,
}

/// Projects any logical size onto RELAY's locked aspect ratio using the same
/// canonical `moose_core::editor::fit_size` rule as VST3/CLAP/AU host wrappers.
#[must_use]
pub(crate) fn fit_editor_size(w: u32, h: u32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return ui::SIZE;
    }
    moose_core::editor::fit_size(
        w,
        h,
        ui::MIN_SIZE,
        ui::MAX_SIZE,
        ui::HOST_BOUNDS.aspect_ratio,
    )
}

impl RelayParams {
    /// Returns a project-saved editor size if present and valid, fitted to
    /// RELAY's aspect ratio and clamped to `[MIN_SIZE, MAX_SIZE]`.
    #[must_use]
    pub(crate) fn saved_editor_size_override(&self) -> Option<(u32, u32)> {
        let s = self.editor_size.read().unwrap_or_else(|e| e.into_inner());
        s.split_once('x')
            .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
            .filter(|&(w, h)| w > 0 && h > 0)
            .map(|(w, h)| fit_editor_size(w, h))
    }

    /// Restores the saved editor logical size, fitted to RELAY's aspect ratio
    /// and clamped to `[MIN_SIZE, MAX_SIZE]`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn saved_editor_size(&self) -> (u32, u32) {
        self.saved_editor_size_override().unwrap_or(ui::SIZE)
    }
}

/// The editor's and link's handle on [`Shared`]; saves room, password,
/// direct host and the room's host key with the project.
///
/// Also owns the instance's link thread, which outlives activations: the
/// thread's stop flag is never cleared, so it is spawned once per instance.
pub struct Session(pub Arc<Shared>, Arc<Mutex<Wire>>, pub(crate) TypedBridge<P>);

impl Default for Session {
    fn default() -> Self {
        let shared = Shared::new();
        shared.set_text(&shared.room, &relay_core::room_name());
        shared.set_text(&shared.host_key, &relay_core::random_key());
        Self(shared, Arc::default(), TypedBridge::new(4))
    }
}

/// The link thread and, between activations, the processor parked by
/// `deactivate` with the audio ends of the link's rings.
#[derive(Default)]
struct Wire {
    /// Stops and joins the link thread on drop.
    link: Option<Link>,
    parked: Option<RelayProcessor>,
}

impl Session {
    fn wire(&self) -> std::sync::MutexGuard<'_, Wire> {
        self.1.lock().expect("relay wire lock poisoned")
    }

    /// Starts the link thread; later calls do nothing. Main thread only.
    fn start(&self) {
        let mut wire = self.wire();
        if wire.link.is_none() {
            let ((tx, tx_out), (rx_in, rx)) = relay_core::rings();
            wire.link = Some(Link::spawn(Arc::clone(&self.0), tx_out, rx_in));
            wire.parked = Some(RelayProcessor::new(
                Arc::clone(&self.0),
                self.2.clone(),
                tx,
                rx,
                Arc::downgrade(&self.1),
            ));
        }
    }

    /// The processor last parked by `deactivate`, so its ring ends and
    /// gains carry across activations. Main thread only.
    fn checkout(&self) -> RelayProcessor {
        self.start();
        self.wire().parked.take().unwrap_or_else(|| {
            // Only after a processor was dropped without `deactivate`
            // (hot reload): play unlinked rather than fail activation.
            let ((tx, _), (_, rx)) = relay_core::rings();
            RelayProcessor::new(Arc::clone(&self.0), self.2.clone(), tx, rx, Weak::new())
        })
    }
}

#[derive(State, Clone, Debug, Default, PartialEq, Eq)]
struct Saved {
    room: String,
    password: String,
    peer: String,
    host_key: String,
}

impl PersistField for Session {
    fn persist_write(&self, buf: &mut Vec<u8>) {
        let s = &self.0;
        RwLock::new(Saved {
            room: Shared::text(&s.room),
            password: Shared::text(&s.password),
            peer: Shared::text(&s.peer),
            host_key: Shared::text(&s.host_key),
        })
        .persist_write(buf);
    }

    fn persist_read(&self, cursor: &mut StateCursor) {
        let saved = RwLock::new(Saved::default());
        saved.persist_read(cursor);
        let saved = saved.into_inner().unwrap_or_default();
        let s = &self.0;
        if !saved.room.is_empty() {
            s.set_text(&s.room, &saved.room);
        }
        s.set_text(&s.password, &saved.password);
        s.set_text(&s.peer, &saved.peer);
        if !saved.host_key.is_empty() {
            s.set_text(&s.host_key, &saved.host_key);
        }
    }
}

pub struct Relay;

pub struct RelayProcessor {
    shared: Arc<Shared>,
    bridge: TypedBridge<P>,
    tx: relay_core::rtrb::Producer<f32>,
    playout: Playout,
    left: Vec<f32>,
    right: Vec<f32>,
    /// The input and output gains the last block ended on, linear.
    gain: [f32; 2],
    dry: f32,
    /// The activation rate, clamped to what the link encodes.
    rate: u32,
    /// Last `parameter_edit_epoch` pushed to `bridge` so AU (whose `AuHost`
    /// inherits a no-op `set_editor_waker`) still wakes quiet editors.
    ui_epoch: u64,
    /// Where `deactivate` parks this processor for the next activation.
    home: Weak<Mutex<Wire>>,
}

impl RelayProcessor {
    fn new(
        shared: Arc<Shared>,
        bridge: TypedBridge<P>,
        tx: relay_core::rtrb::Producer<f32>,
        rx: relay_core::rtrb::Consumer<f32>,
        home: Weak<Mutex<Wire>>,
    ) -> Self {
        Self {
            shared,
            bridge,
            tx,
            playout: Playout::new(rx),
            left: Vec::new(),
            right: Vec::new(),
            gain: [1.0; 2],
            dry: 1.0,
            rate: 48_000,
            ui_epoch: 0,
            home,
        }
    }
}

impl Plugin for Relay {
    type Shared = RelayParams;
    type MainThread = ();
    type Processor = RelayProcessor;

    /// Starts the link at instantiation (CLAP, VST3); other formats start
    /// it on the first `activate`.
    fn main_thread(shared: &Arc<RelayParams>) {
        shared.link.start();
    }

    fn activate(
        shared: &RelayParams,
        config: &AudioConfig,
        _cx: &InitContext,
    ) -> Result<RelayProcessor, PreparationError> {
        let mut state = shared.link.checkout();
        state.left.resize(config.max_block_size, 0.0);
        state.right.resize(config.max_block_size, 0.0);
        state.rate = config.sample_rate.round().clamp(8_000.0, 384_000.0) as u32;
        <Self as Plugin>::reset(&mut state, shared);
        Ok(state)
    }

    fn deactivate(processor: RelayProcessor) {
        if let Some(home) = processor.home.upgrade() {
            home.lock().expect("relay wire lock poisoned").parked = Some(processor);
        }
    }

    /// May run on the audio thread: no allocation.
    fn reset(state: &mut RelayProcessor, _params: &RelayParams) {
        state.shared.rate.store(state.rate, Relaxed);
        state.left.fill(0.0);
        state.right.fill(0.0);
    }

    fn process(
        state: &mut RelayProcessor,
        params: &RelayParams,
        buffer: &mut AudioBuffer,
        _events: &EventList,
        _context: &mut ProcessContext,
    ) -> ProcessStatus {
        let role = match params.mode.value() {
            Mode::Off => Role::Off,
            Mode::Share | Mode::Join => Role::Room,
        };
        state.shared.set_role(role);
        state
            .shared
            .bitrate_cap
            .store(params.quality.value().bps(), Relaxed);
        let n = buffer.num_samples().min(state.left.len());
        state.shared.block.store(n as u32, Relaxed);
        let outs = buffer.num_output_channels().min(2);
        for ch in 0..outs {
            let (input, output) = buffer.io(ch);
            if !std::ptr::eq(input.as_ptr(), output.as_ptr()) {
                output[..n].copy_from_slice(&input[..n]);
            }
        }
        let (l, r) = (&mut state.left[..n], &mut state.right[..n]);
        l.copy_from_slice(&buffer.input(0)[..n]);
        r.copy_from_slice(&buffer.input(buffer.num_input_channels().min(2) - 1)[..n]);
        let gain = [
            if params.mute_input.value() {
                0.0
            } else {
                db_to_linear(params.input.value())
            },
            if params.mute_output.value() {
                0.0
            } else {
                db_to_linear(params.output.value())
            },
        ];
        if role != Role::Off {
            ramp(l, state.gain[0], gain[0]);
            ramp(r, state.gain[0], gain[0]);
            if let Ok(chunk) = state.tx.write_chunk_uninit(n * 2) {
                chunk.fill_from_iter(l.iter().zip(r.iter()).flat_map(|(a, b)| [*a, *b]));
                state.shared.wake_link();
            }
        }
        let shared = &state.shared;
        let (in_l, in_r) = (peak(l), peak(r));
        let dry = f32::from(role == Role::Off || params.passthrough.value());
        for ch in 0..outs {
            ramp(&mut buffer.output(ch)[..n], state.dry, dry);
        }
        if role != Role::Off {
            l.fill(0.0);
            r.fill(0.0);
            state
                .playout
                .render_with_mode(l, r, shared.hosting.load(Relaxed));
            shared.latency.store(state.playout.target() as u32, Relaxed);
            shared.underruns.store(state.playout.underruns, Relaxed);
            add(buffer, l, r, outs);
        }
        let mut out = [0.0; 2];
        for (ch, rail) in out.iter_mut().enumerate().take(outs) {
            let o = &mut buffer.output(ch)[..n];
            ramp(o, state.gain[1], gain[1]);
            *rail = peak(o);
        }
        // A mono output shows on both rails.
        let (out_l, out_r) = (out[0], out[outs.saturating_sub(1)]);
        shared.peaks.push([in_l, in_r, out_l, out_r]);
        // Lock-free wake for an open MORF 2 editor via TypedBridge: zero allocs,
        // zero blocking locks, and 0 Hz idle when params and meters are quiet.
        // CLAP/VST3 also wake when stopped via `PluginContext::set_editor_waker`;
        // this epoch check keeps AU (whose `AuHost` has a no-op waker) live too.
        let epoch = params.output.parameter_edit_epoch();
        if epoch != state.ui_epoch {
            for p in [
                P::Mode,
                P::Output,
                P::Input,
                P::Quality,
                P::MuteInput,
                P::MuteOutput,
                P::Passthrough,
            ] {
                let norm = params.get_normalized(p.into()).unwrap_or(0.0);
                state.bridge.set_from_host(p, norm as f32);
            }
            state.ui_epoch = epoch;
        }
        for (idx, level) in [in_l, in_r, out_l, out_r].into_iter().enumerate() {
            state
                .bridge
                .push_meter(idx, if level > METER_FLOOR { level } else { 0.0 });
        }
        state.gain = gain;
        state.dry = dry;
        ProcessStatus::Normal
    }

    fn editor(params: Arc<RelayParams>) -> Box<dyn Editor> {
        ui::editor(params)
    }
}

/// Mix a stereo pair into the first `outs` output channels.
fn add(buffer: &mut AudioBuffer, l: &[f32], r: &[f32], outs: usize) {
    for (ch, src) in [l, r].into_iter().enumerate().take(outs) {
        for (o, s) in buffer.output(ch).iter_mut().zip(src) {
            *o += s;
        }
    }
}

fn peak(x: &[f32]) -> f32 {
    x.iter().fold(0.0, |m, s| m.max(s.abs()))
}

/// Scale by a gain gliding from `from` to `to` over the block, so moving
/// a fader never clicks.
fn ramp(x: &mut [f32], from: f32, to: f32) {
    let step = (to - from) / x.len().max(1) as f32;
    for (i, s) in x.iter_mut().enumerate() {
        *s *= from + step * (i + 1) as f32;
    }
}

moose::plugin! {
    plugin: Relay,
    params: RelayParams,
}

#[cfg(test)]
mod state {
    use super::*;
    use moose_core::export::PluginExport;
    use moose_core::state::{restore_plugin, snapshot_plugin};
    use moose_params::Params;

    /// Saved by RELAY 0.2.0 on truce 6.3: Share, Output 0.25, Input 0.75,
    /// 64 kbps, and the session below.
    const TRUCE_STATE: &[u8] = include_bytes!("../tests/fixtures/relay-0.2.0-truce.state");

    fn texts(p: &PluginShell) -> [String; 4] {
        let s = &p.params().link.0;
        [&s.room, &s.password, &s.peer, &s.host_key].map(Shared::text)
    }

    fn values(p: &PluginShell) -> [f64; 4] {
        [P::Mode, P::Output, P::Input, P::Quality]
            .map(|id| p.params().get_normalized(id.into()).unwrap())
    }

    #[test]
    fn default_room_connects_automatically_at_192_kbps() {
        let p = PluginShell::create();
        assert_eq!(p.params().quality.value().bps(), 192_000);
        assert!(matches!(p.params().mode.value(), Mode::Share));
    }

    #[test]
    fn truce_session_loads() {
        let mut p = PluginShell::create();
        restore_plugin(&mut p, TRUCE_STATE).unwrap();
        assert_eq!(values(&p), [0.5, 0.25, 0.75, 1.0]);
        assert_eq!(
            texts(&p),
            [
                "quiet-dusty-papaya",
                "hunter2",
                "192.168.1.20",
                "fixture-host-key"
            ]
            .map(String::from)
        );
    }

    #[test]
    fn round_trips() {
        let mut a = PluginShell::create();
        restore_plugin(&mut a, TRUCE_STATE).unwrap();
        let mut b = PluginShell::create();
        restore_plugin(&mut b, &snapshot_plugin(&a)).unwrap();
        assert_eq!(values(&b), values(&a));
        assert_eq!(texts(&b), texts(&a));
        assert!(!*b.params().standard_ui.read().unwrap());
        *b.params().standard_ui.write().unwrap() = true;
        *b.params().editor_size.write().unwrap() = "880x312".into();
        let mut c = PluginShell::create();
        restore_plugin(&mut c, &snapshot_plugin(&b)).unwrap();
        assert!(*c.params().standard_ui.read().unwrap());
        assert_eq!(c.params().saved_editor_size(), (880, 312));
        assert_eq!(values(&c), values(&a));
        assert_eq!(texts(&c), texts(&a));
    }

    #[test]
    fn empty_state_is_rejected() {
        let mut p = PluginShell::create();
        let before = texts(&p);
        assert!(restore_plugin(&mut p, &[]).is_err());
        assert_eq!(texts(&p), before);
    }

    #[test]
    fn param_hints_cover_all_params_with_interior_detents() {
        let params = RelayParams::default();
        let infos = params.param_infos();
        assert_eq!(infos.len(), 7);
        for info in infos {
            let hints = params.param_hints(info.id);
            assert!(
                !hints.description.is_empty(),
                "param {} must declare a description",
                info.name
            );
            if info.range.step_count().is_none() {
                assert!(
                    !hints.detents.is_empty(),
                    "continuous param {} must declare detents",
                    info.name
                );
                let (min, max) = (info.range.denormalize(0.0), info.range.denormalize(1.0));
                for &d in hints.detents {
                    assert!(
                        d > min && d < max,
                        "detent {d} on {} must be strictly inside ({min}, {max})",
                        info.name
                    );
                }
                assert_eq!(
                    hints.snap,
                    moose_params::ParamSnap::Db,
                    "gain param {} must use db snap",
                    info.name
                );
            }
        }
    }
}

moose::enable_rt_paranoid!();

#[cfg(all(test, feature = "rt-paranoid"))]
mod reset_realtime_tests {
    use std::time::Duration;

    use super::*;
    use moose_morf::{MorfEditor, ParentWindow};
    use moose_test::{InputSource, assert_realtime_clean, driver};
    use relay_core::Peak;

    #[test]
    fn reset_is_realtime_after_prepare() {
        moose_test::assert_reset_realtime::<moose::Lifecycle<super::Relay>, f32>(
            &super::RelayParams::default(),
            &moose::prelude::AudioConfig::new(48_000.0, 512),
        );
    }

    #[test]
    fn process_and_bridge_wake_are_realtime_clean() {
        // 1. Full plugin process() under rt-paranoid with param automation and non-zero audio.
        assert_realtime_clean(|| {
            let _ = driver!(PluginShell)
                .duration(Duration::from_millis(40))
                .input(InputSource::Constant(0.25))
                .script(|s| {
                    s.set_param(P::Output, 0.25);
                    s.wait_ms(15);
                    s.set_param(P::Input, 0.75);
                    s.wait_ms(15);
                })
                .run();
        });

        // 2. TypedBridge param + meter wake with a live MorfEditor WakeHandle attached: zero alloc/free.
        let params = Arc::new(RelayParams::default());
        let view = ui::Relay::new(Arc::clone(&params), None);
        let bridge = view.bridge().clone();
        let mut ed = MorfEditor::open(
            ParentWindow::Headless,
            ui::SIZE.0,
            ui::SIZE.1,
            1.0,
            "RELAY",
            view,
        )
        .expect("open headless editor");
        ed.attach_typed_bridge(&bridge);
        let _ = ed.window_mut().wait_events_timeout(Some(0));

        assert_realtime_clean(|| {
            let _rt = moose_core::rt::RtSection::enter();
            bridge.set_from_host(P::Output, 0.5);
            bridge.push_meter(Peak::OutL as usize, 0.5);
        });
        assert!(
            ed.window_mut().wait_events_timeout(Some(0)),
            "audio-side TypedBridge updates must wake editor with zero allocations"
        );
        ed.close();
    }

    #[test]
    fn fit_editor_size_enforces_aspect_ratio_and_bounds() {
        assert_eq!(fit_editor_size(0, 0), ui::SIZE);
        assert_eq!(fit_editor_size(200, 100), ui::MIN_SIZE);
        assert_eq!(fit_editor_size(4000, 2000), ui::MAX_SIZE);
        assert_eq!(fit_editor_size(880, 312), (880, 312));

        // Off-ratio host resize fits inside the requested rectangle at 110:39.
        let fitted = fit_editor_size(1000, 312);
        assert_eq!(fitted, (880, 312));

        let params = RelayParams::default();
        *params.editor_size.write().unwrap() = "1000x312".into();
        assert_eq!(params.saved_editor_size(), (880, 312));
    }
}
