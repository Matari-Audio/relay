//! RELAY's editor, on morf-next v5: room and password fields, the connect
//! switch, status, IN/OUT meters with gain faders, return-source strips and
//! the about panel.
//!
//! Event-driven: the editor thread sleeps until OS input, or a wake from the
//! audio thread (`TypedBridge<P>`: param moved or peak above meter floor) or
//! the link thread (`Shared::ui_wake`: link state or talker changed). While
//! something animates (meters fall, the live mark ripples, a typed name waits
//! to settle) frames pace to the monitor's refresh rate; otherwise 0 Hz idle.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::{self, Relaxed};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use moose_core::editor::{Editor, PluginContext, RawWindowHandle};
use moose_morf::{MorfEditor, ParamEdit, ParentWindow, TypedBridge, WakeHandle};
use morf::font::Segment;
use morf::geometry::Point;
use morf::prelude::{
    A11y, Align, Color, ColorStop, Draw, Edit, El, Font, Gradient, Justify, Len, Paint, Path, Rect,
    Size, StrokeStyle, TextInputState, Ui, block, canvas, canvas_sized, col, row, spacer, stack,
    text, text_input,
};
use relay_core::{Net, Peak, Shared};

use crate::{P, RelayParams};

const SEMIBOLD: &[u8] = include_bytes!("../assets/barlow-600.ttf");
const BOLD: &[u8] = include_bytes!("../assets/barlow-700.ttf");
const MONO: &[u8] = include_bytes!("../assets/martian-mono.ttf");
const PIXEL: &[u8] = include_bytes!("../assets/silkscreen.ttf");
const DEPARTURE: &[u8] = include_bytes!("../assets/departure-mono.ttf");
/// Phosphor Bold, cut to the glyphs below.
const ICONS: &[u8] = include_bytes!("../assets/phosphor-bold-relay.ttf");

const COPY: char = '\u{E1CA}';
const DICE: char = '\u{E1EE}';
const EYE: char = '\u{E220}';
const EYE_OFF: char = '\u{E224}';
const CHECK: char = '\u{E182}';
const HASH: char = '\u{E2A2}';
const LINK: char = '\u{E2E6}';
const LOCK: char = '\u{E308}';
const WIFI: char = '\u{E4EA}';
const MIC: char = '\u{E326}';
const MIC_OFF: char = '\u{E328}';
const SPEAKER: char = '\u{E44A}';
const SPEAKER_OFF: char = '\u{E45A}';

/// Opening size and the smallest the host may shrink it to.
pub(crate) const SIZE: (u32, u32) = (616, 218);
pub(crate) const MIN_SIZE: (u32, u32) = (380, 150);
/// Field height and corner.
const H: f32 = 24.0;
const STATUS_H: f32 = 14.0;
const R: f32 = 4.0;
/// Meter floor, dB.
const FLOOR: f32 = -60.0;
/// Fader range, dB, as the params declare it.
const GAIN: (f32, f32) = (-24.0, 12.0);
/// Width of an L/R meter pair and of the scale between pairs.
const PAIR: f32 = 28.0;
const SCALE: f32 = 24.0;
const NAME_RAIL: f32 = 19.0;
/// How long a typed room or password waits before it is saved.
const SETTLE: Duration = Duration::from_millis(300);

// Matari's Signal palette, Oklch. The listen page uses the matching sRGB.
const BG: Color = Color::oklch(0.1735, 0.002, 286.2); // #101011
const FIELD: Color = Color::oklch(0.2273, 0.0038, 286.1); // #1c1c1e
const HOT: Color = Color::oklch(0.278, 0.0055, 286.0); // #28282b
const WELL: Color = Color::oklch(0.1452, 0.0021, 286.1); // #0a0a0b
const TEXT: Color = Color::oklch(0.961, 0.0, 0.0); // #f2f2f2
const DIM: Color = Color::oklch(0.7202, 0.0072, 286.2); // #a4a4a9
const LIME: Color = Color::oklch(0.9273, 0.2266, 124.65); // #c6ff1f
const ON_LIME: Color = BG;
const YELLOW: Color = Color::oklch(0.877, 0.176, 92.7); // #ffd21a
const RED: Color = Color::oklch(0.647, 0.239, 22.0); // #ff2d46
/// A meter's colour down its height, 0 dB at the top.
const RAMP: [(f32, Color); 4] = [(0.0, RED), (0.15, YELLOW), (0.35, LIME), (1.0, LIME)];

struct Fonts {
    bold: Font,
    mono: Font,
    semibold: Font,
    pixel_head: Font,
    departure: Font,
    icons: Font,
    /// Pixel style this frame (else Standard).
    pixel: bool,
}

impl Fonts {
    fn load() -> Self {
        let load =
            |name: &str, bytes: &[u8]| Font::from_bytes(name, bytes).expect("bundled font parses");
        Self {
            bold: load("Barlow Bold", BOLD),
            mono: load("Martian Mono", MONO),
            semibold: load("Barlow SemiBold", SEMIBOLD),
            pixel_head: load("Silkscreen", PIXEL),
            departure: load("Departure Mono", DEPARTURE),
            icons: load("Phosphor", ICONS),
            pixel: true,
        }
    }

    fn mono(&self) -> &Font {
        if self.pixel {
            &self.departure
        } else {
            &self.mono
        }
    }

    fn head(&self) -> &Font {
        if self.pixel {
            &self.pixel_head
        } else {
            &self.semibold
        }
    }

    fn corner(&self) -> f32 {
        if self.pixel { 1.0 } else { R }
    }
}

/// One meter rail's ballistics, in dB.
#[derive(Clone, Copy)]
struct Rail {
    /// What is drawn: jumps up, falls at 24 dB/s.
    shown: f32,
    /// Peak hold: sits 1.5 s, then falls at 20 dB/s.
    hold: f32,
    held: Instant,
}

impl Rail {
    fn new(now: Instant) -> Self {
        Self {
            shown: FLOOR,
            hold: FLOOR,
            held: now,
        }
    }

    fn animating(&self) -> bool {
        self.shown > FLOOR || self.hold > FLOOR
    }

    fn feed(&mut self, peak: f32, now: Instant, dt: f32) {
        let db = db(peak);
        self.shown = db.max(self.shown - 24.0 * dt).max(FLOOR);
        if db >= self.hold {
            (self.hold, self.held) = (db, now);
        } else if now.duration_since(self.held).as_secs_f32() > 1.5 {
            self.hold = (self.hold - 20.0 * dt).max(FLOOR);
        }
    }
}

#[derive(PartialEq)]
struct TalkerState {
    id: String,
    slot: usize,
    name: String,
    plugin: bool,
    stereo: bool,
    gain: u32,
    muted: bool,
}

/// What the link thread and persistent UI preferences report, as last drawn.
#[derive(PartialEq)]
struct LinkState {
    hosting: bool,
    net: Net,
    config: u32,
    peers: u32,
    rate: u32,
    latency: u32,
    bitrate: u32,
    address: String,
    talkers: Vec<TalkerState>,
    standard: bool,
}

impl LinkState {
    fn read(shared: &Shared, standard: bool) -> Self {
        let talkers = shared.talkers.lock().unwrap();
        Self {
            hosting: shared.hosting.load(Relaxed),
            net: shared.net(),
            config: shared.config.load(Relaxed),
            peers: shared.peers.load(Relaxed),
            rate: shared.rate.load(Relaxed),
            latency: shared.latency.load(Relaxed),
            bitrate: shared.bitrate.load(Relaxed),
            address: Shared::text(&shared.address),
            talkers: talkers
                .iter()
                .map(|t| TalkerState {
                    id: t.id.clone(),
                    slot: t.slot,
                    name: t.name.clone(),
                    plugin: t.plugin,
                    stereo: t.stereo,
                    gain: t.gain_db.to_bits(),
                    muted: t.muted,
                })
                .collect(),
            standard,
        }
    }
}

/// The editor's view: host state it reads plus what only it remembers.
pub(crate) struct Relay {
    params: Arc<RelayParams>,
    shared: Arc<Shared>,
    bridge: TypedBridge<P>,
    /// `None` in headless tests: edits stay in `bridge` rather than forwarding to a DAW host.
    ctx: Option<PluginContext>,
    edit_buf: Vec<ParamEdit<P>>,
    fonts: Fonts,
    about: bool,
    mic_panel: bool,
    /// When the editor opened: the clock for the mark's motion.
    born: Instant,
    show_password: bool,
    show_address: bool,
    copied: bool,
    room: String,
    password: String,
    room_edit: Option<Instant>,
    password_edit: Option<Instant>,
    /// IN L, IN R, OUT L, OUT R.
    rails: [Rail; 4],
    /// Last `TypedBridge` meter bits observed so a one-shot bridge push decays cleanly to 0 Hz.
    last_bridge_meters: [u32; 4],
    /// Block peaks taken from the audio thread, not yet drawn.
    peaks: [f32; 4],
    mic_rails: HashMap<String, [Rail; 2]>,
    mic_scroll: usize,
    note_scroll: usize,
    live: bool,
    link: Option<LinkState>,
    epoch: u64,
    /// Highest IN and OUT since the last reset, linear.
    max: [f32; 2],
    last: Instant,
}

impl Relay {
    pub(crate) fn new(params: Arc<RelayParams>, ctx: Option<PluginContext>) -> Self {
        let shared = Arc::clone(&params.link.0);
        let bridge = params.link.2.clone();
        let now = Instant::now();
        Self {
            room: Shared::text(&shared.room),
            password: Shared::text(&shared.password),
            params,
            shared,
            bridge,
            ctx,
            edit_buf: Vec::new(),
            fonts: Fonts::load(),
            peaks: [0.0; 4],
            about: false,
            mic_panel: false,
            born: now,
            show_password: false,
            show_address: false,
            copied: false,
            room_edit: None,
            password_edit: None,
            rails: [Rail::new(now); 4],
            last_bridge_meters: [0; 4],
            mic_rails: HashMap::new(),
            mic_scroll: 0,
            note_scroll: 0,
            live: false,
            link: None,
            epoch: u64::MAX,
            max: [0.0; 2],
            last: now,
        }
    }

    pub(crate) fn bridge(&self) -> &TypedBridge<P> {
        &self.bridge
    }

    /// A param's normalized value, as the host holds it.
    fn value(&self, p: P) -> f64 {
        self.params.normalized(p)
    }

    /// Forward queued `TypedBridge` automation brackets to the host context, if attached.
    fn flush_edits(&mut self) {
        if let Some(ctx) = &self.ctx {
            self.edit_buf.clear();
            self.bridge.drain_edits(&mut self.edit_buf);
            for edit in self.edit_buf.drain(..) {
                match edit {
                    ParamEdit::Begin(p) => ctx.begin_edit(p),
                    ParamEdit::Set(p, v) => ctx.set_param(p, f64::from(v)),
                    ParamEdit::End(p) => ctx.end_edit(p),
                }
            }
        }
    }

    /// One click's change: a complete gesture bracket through `TypedBridge`.
    fn set(&mut self, p: P, normalized: f64) {
        self.bridge.begin_edit(p);
        self.bridge.set_param(p, normalized as f32);
        self.bridge.end_edit(p);
        self.flush_edits();
    }

    fn animating(&self) -> bool {
        self.live
            || self.room_edit.is_some()
            || self.password_edit.is_some()
            || self.rails.iter().any(Rail::animating)
            || self.mic_rails.values().flatten().any(Rail::animating)
    }
}

impl morf::host::View for Relay {
    fn build(&mut self, ui: &mut Ui) -> El {
        build(ui, self)
    }

    fn changed(&mut self) -> bool {
        let bridge_dirty = self.bridge.take_dirty();
        let standard = *self.params.standard_ui.read().unwrap();
        let link = LinkState::read(&self.shared, standard);
        let epoch = self.params.output.parameter_edit_epoch();
        let changed = bridge_dirty || self.link.as_ref() != Some(&link) || epoch != self.epoch;
        (self.link, self.epoch) = (Some(link), epoch);
        self.shared.peaks.take_into(&mut self.peaks);
        changed || self.peaks.iter().any(|&p| p != 0.0)
    }

    fn wants_frame(&self) -> bool {
        self.animating()
    }

    fn cancel(&mut self, _ui: &mut Ui) {
        self.bridge.cancel_active_edits();
        self.flush_edits();
    }

    fn min_size(&self) -> Size {
        Size::new(MIN_SIZE.0 as f32, MIN_SIZE.1 as f32)
    }
}

fn db(linear: f32) -> f32 {
    20.0 * linear.max(1e-6).log10()
}

pub(crate) fn db_to_unit(db: f32) -> f64 {
    f64::from((db - GAIN.0) / (GAIN.1 - GAIN.0)).clamp(0.0, 1.0)
}

/// How far down a rail `db` sits, 0 at the top.
fn depth(db: f32) -> f32 {
    (db / FLOOR).clamp(0.0, 1.0)
}

fn solid(c: Color) -> Paint {
    Paint::Solid(c.to_linear_rgba().to_array())
}

fn stroke(width: f32) -> StrokeStyle {
    StrokeStyle {
        width,
        ..StrokeStyle::default()
    }
}

fn named(el: El, name: impl Into<String>, role: &str) -> El {
    el.a11y(A11y::new(name, role)).focusable()
}

/// `text`'s outline at `size` px, baseline at y = 0, and its ink box.
fn outline(font: &Font, text: &str, size: f32) -> Option<(Path, morf::geometry::Rect)> {
    let face = font.face.as_deref()?;
    let s = size / f32::from(face.units_per_em.max(1));
    let mut path = Path::new();
    for g in face.shape_text(text, size, &[]) {
        let Ok(o) = face.outline_glyph(g.glyph_id) else {
            continue;
        };
        let at = |p: morf::font::Point| Point::new(g.x_offset + p.x * s, -p.y * s);
        for c in &o.contours {
            path.move_to(at(c.start));
            for seg in &c.segments {
                match *seg {
                    Segment::Line { to } => path.line_to(at(to)),
                    Segment::Quad { ctrl, to } => path.quad_to(at(ctrl), at(to)),
                };
            }
            path.close();
        }
    }
    let b = path.bounds();
    (b.w > 0.0 && b.h > 0.0).then_some((path, b))
}

/// An icon centred on its ink, not its line box, in a `side` square.
fn glyph(fonts: &Fonts, c: char, ink: Color, side: f32) -> El {
    let font = fonts.icons.clone();
    canvas_sized(move |r: Rect| {
        let Some((path, b)) = outline(&font, &c.to_string(), 12.0) else {
            return vec![];
        };
        let (dx, dy) = (r.x + (r.w - b.w) / 2.0 - b.x, r.y + (r.h - b.h) / 2.0 - b.y);
        vec![Draw::fill(
            path.map_points(|p| Point::new(p.x + dx, p.y + dy)),
            solid(ink),
        )]
    })
    .size(side, side)
}

/// An icon button at a field's right end.
fn action(ui: &Ui, fonts: &Fonts, id: &'static str, c: char, label: &str) -> (El, bool) {
    let ink = if ui.hovered(id) { TEXT } else { DIM };
    (
        named(glyph(fonts, c, ink, H), label, "button").id(id),
        ui.clicked(id),
    )
}

/// A field: leading icon, the body, then its action, all in one box.
fn field(fonts: &Fonts, c: char, body: El, action: El) -> El {
    row([glyph(fonts, c, DIM, H), body.grow(1.0), action])
        .align(Align::Center)
        .h(H)
        .radius(fonts.corner())
        .fill(FIELD)
}

/// Room names and passwords are short; the cap also bounds what a bad paste can store.
const FIELD_MAX_CHARS: usize = 64;

/// A one-line input without its own chrome, to sit in a [`field`]; a
/// `secret` one shows dots. Returns whether it changed and whether Enter
/// was pressed.
fn bare(
    ui: &mut Ui,
    fonts: &Fonts,
    id: &str,
    value: &mut String,
    secret: bool,
) -> (El, bool, bool) {
    // State saved before the cap existed can hold pasted binary junk; clean it once on load.
    if value.chars().count() > FIELD_MAX_CHARS
        || value.chars().any(|c| c.is_control() || c == '\u{FFFD}')
    {
        *value = value
            .chars()
            .filter(|&c| !c.is_control() && c != '\u{FFFD}')
            .take(FIELD_MAX_CHARS)
            .collect();
    }
    let r = text_input(ui, id, value, "");
    let submitted = ui.local::<TextInputState>(id).submitted;
    let el =
        r.el.secret(secret)
            .max_len(FIELD_MAX_CHARS)
            .el()
            .fill(FIELD)
            .stroke(FIELD, 0.0)
            .radius(0.0)
            .h(H - 4.0)
            .font(fonts.mono().clone())
            .text_size(11.0);
    (el, r.changed, submitted)
}

fn mono(fonts: &Fonts, s: impl Into<String>, size: f32, ink: Color) -> El {
    text(s).font(fonts.mono().clone()).text_size(size).fill(ink)
}

/// `el` placed `t` of the way down a full-height column.
fn at(t: f32, el: El) -> El {
    col([spacer().grow(t), el, spacer().grow(1.0 - t)])
        .align(Align::Stretch)
        .w(Len::Pct(100.0))
        .h(Len::Pct(100.0))
}

fn build(ui: &mut Ui, v: &mut Relay) -> El {
    let pixel = !*v.params.standard_ui.read().unwrap();
    v.fonts.pixel = pixel;
    ui.set_default_font(
        if pixel {
            v.fonts.departure.clone()
        } else {
            v.fonts.semibold.clone()
        }
        .with_size(12.0),
    );
    let shared = Arc::clone(&v.shared);
    let now = Instant::now();
    let mut enter_room = false;

    // Room: saved once typing settles, or on Enter.
    if v.room_edit.is_none() {
        v.room = Shared::text(&shared.room);
    }
    let (input, changed, enter) = bare(ui, &v.fonts, "room", &mut v.room, false);
    if changed {
        v.room_edit = Some(now);
    }
    if v.room_edit
        .is_some_and(|t| enter || now.duration_since(t) >= SETTLE)
    {
        shared.set_text(&shared.room, &v.room);
        enter_room = !relay_core::slug(&v.room).is_empty();
        v.room_edit = None;
    }
    let (dice, roll) = action(ui, &v.fonts, "roll", DICE, "New room name");
    if roll {
        v.room = relay_core::room_name();
        shared.set_text(&shared.room, &v.room);
        enter_room = !relay_core::slug(&v.room).is_empty();
        v.room_edit = None;
    }
    let mut rows = vec![field(&v.fonts, HASH, input, dice)];

    // Password, the same; the eye shows it.
    if v.password_edit.is_none() {
        v.password = Shared::text(&shared.password);
    }
    v.show_password ^= ui.clicked("pass-eye");
    let show = v.show_password;
    let (input, changed, enter) = bare(ui, &v.fonts, "pass", &mut v.password, !show);
    if changed {
        v.password_edit = Some(now);
    }
    if v.password_edit
        .is_some_and(|t| enter || now.duration_since(t) >= SETTLE)
    {
        shared.set_text(&shared.password, &v.password);
        v.password_edit = None;
    }
    let eye_label = if show {
        "Hide password"
    } else {
        "Show password"
    };
    let (eye, _) = action(
        ui,
        &v.fonts,
        "pass-eye",
        if show { EYE_OFF } else { EYE },
        eye_label,
    );
    rows.push(field(&v.fonts, LOCK, input, eye));

    // Off / Connect. Entering a room connects.
    let mode = v.value(P::Mode);
    let mut next_mode = if enter_room { 0.5 } else { mode };
    for (i, name) in ["Off", "Connect"].into_iter().enumerate() {
        if ui.clicked(name) {
            next_mode = i as f64 / 2.0;
        }
    }
    if next_mode != mode {
        v.set(P::Mode, next_mode);
    }
    let connected = next_mode > 0.0;
    let picked = if !connected {
        0
    } else if shared.hosting.load(Relaxed) {
        1
    } else {
        2
    };
    let segments: Vec<El> = ["Off", "Connect"]
        .into_iter()
        .enumerate()
        .map(|(i, name)| {
            let (bg, fg) = match ((i == 1) == connected, ui.hovered(name)) {
                (true, _) => (LIME, ON_LIME),
                (false, true) => (HOT, TEXT),
                (false, false) => (FIELD, DIM),
            };
            let label = text(name)
                .font(v.fonts.head().clone())
                .text_size(if pixel { 9.0 } else { 10.5 })
                .fill(fg);
            named(row([label]).center(), name, "button")
                .size(if i == 1 { 56.0 } else { 42.0 }, 18.0)
                .radius((v.fonts.corner() - 1.0).max(0.0))
                .fill(bg)
                .id(name)
        })
        .collect();
    let mode_switch = row(segments)
        .gap(2.0)
        .pad(2.0)
        .radius(v.fonts.corner())
        .fill(FIELD);

    let peers = shared.peers.load(Relaxed);
    // Internet bitrate over its live ceiling. Join controls return audio.
    let quality = if picked == 0 {
        spacer()
    } else {
        let step = (v.value(P::Quality) * 3.0).round() as usize % 4;
        let step = if ui.clicked("quality") {
            let next = (step + 1) % 4;
            v.set(P::Quality, next as f64 / 3.0);
            next
        } else {
            step
        };
        let cap = [510, 192, 128, 64][step];
        let label = if shared.net() == Net::Internet {
            format!("{}/{cap}k", shared.bitrate.load(Relaxed) / 1000)
        } else {
            format!("{cap}k")
        };
        let name = if picked == 2 {
            "Return audio quality ceiling"
        } else {
            "Internet quality ceiling"
        };
        named(
            mono(
                &v.fonts,
                label,
                9.0,
                if ui.hovered("quality") { TEXT } else { DIM },
            ),
            name,
            "button",
        )
        .id("quality")
    };

    let tail = if picked == 1 {
        let slug = relay_core::slug(&v.room);
        let url = format!("https://{}/{slug}", relay_core::SITE);
        if ui.clicked("copy") {
            ui.set_clipboard(url.clone());
            v.copied = true;
        }
        let (copy, _) = action(
            ui,
            &v.fonts,
            "copy",
            if v.copied { CHECK } else { COPY },
            "Copy link",
        );
        if ui.clicked("link") {
            open(&url);
        }
        let hot = if ui.hovered("link") { LIME } else { TEXT };
        let link = if pixel {
            row([text("OPEN LISTEN PAGE")
                .font(v.fonts.pixel_head.clone())
                .text_size(9.0)
                .fill(hot)])
        } else {
            row([
                text(format!("{}/", relay_core::SITE))
                    .text_size(11.0)
                    .fill(DIM),
                text(slug).text_size(11.0).fill(hot),
            ])
        };
        let link = named(link.align(Align::Center), "Open the listen page", "button").id("link");
        rows.push(field(&v.fonts, LINK, link, copy));

        // The LAN address rides in the status line, hidden until asked.
        v.show_address ^= ui.clicked("lan");
        let mut address = Shared::text(&shared.address);
        if !v.show_address {
            address = address
                .chars()
                .map(|c| if c.is_ascii_hexdigit() { '•' } else { c })
                .collect();
        }
        let ink = if ui.hovered("lan") { TEXT } else { DIM };
        let lan = row([
            glyph(&v.fonts, WIFI, DIM, STATUS_H),
            mono(&v.fonts, address, 9.0, ink),
        ])
        .align(Align::Center);
        row([quality, named(lan, "LAN address", "button").id("lan")])
            .gap(8.0)
            .align(Align::Center)
    } else if picked == 2 {
        let latency = if peers > 0 {
            let rate = f64::from(shared.rate.load(Relaxed).max(1));
            let ms = f64::from(shared.latency.load(Relaxed)) * 1000.0 / rate;
            mono(&v.fonts, format!("{ms:.1} ms"), 9.0, DIM)
        } else {
            spacer()
        };
        row([quality, latency]).gap(8.0).align(Align::Center)
    } else {
        spacer()
    };

    let (lit, status) = match (picked, shared.net()) {
        (0, _) | (_, Net::Idle) => (DIM, "Off".to_owned()),
        (1, Net::Taken) => (RED, "Room taken, reroll".into()),
        (_, Net::Denied) => (RED, "Wrong password".into()),
        (_, Net::RateMismatch) => (YELLOW, "Sample rates differ".into()),
        (1, Net::Offline) if peers == 0 => (YELLOW, "LAN only".into()),
        (1, _) if peers == 0 => (TEXT, "Waiting for members".into()),
        (1, _) => (LIME, format!("{peers} connected")),
        (_, Net::Lan) => (LIME, "Live · LAN".into()),
        (_, Net::Internet) => (LIME, "Live · Internet".into()),
        (_, Net::Offline) => (YELLOW, "Searching LAN".into()),
        _ => (TEXT, "Searching".into()),
    };

    // The mark and wordmark open the about panel.
    if ui.clicked("about") {
        v.about = !v.about;
        v.mic_panel = false;
    }
    let t = v.born.elapsed().as_secs_f32();
    let live = lit == LIME;
    v.live = live;
    let sources = shared.talkers.lock().unwrap().len();
    let talk = if picked == 1 {
        if ui.clicked("mics") {
            v.mic_panel = !v.mic_panel;
            v.about = false;
        }
        let ink = if sources > 0 || v.mic_panel {
            LIME
        } else {
            DIM
        };
        let count = if sources > 0 {
            sources.to_string()
        } else {
            String::new()
        };
        let el = row([
            glyph(&v.fonts, SPEAKER, ink, STATUS_H),
            text(count).text_size(10.0).fill(TEXT),
        ])
        .gap(2.0)
        .align(Align::Center)
        .h(H);
        named(el, "Audio source levels", "button").id("mics")
    } else {
        spacer().w(0.0).grow(0.0)
    };
    let wordmark = text("RELAY")
        .font(if pixel {
            v.fonts.pixel_head.clone()
        } else {
            v.fonts.bold.clone()
        })
        .text_size(if pixel { 12.0 } else { 14.0 })
        .fill(TEXT);
    let brand = row([canvas(mark(t, live, pixel)).size(18.0, 18.0), wordmark])
        .gap(5.0)
        .align(Align::Center);
    let brand = named(brand, "RELAY changelog and settings", "button").id("about");

    let body = if v.about {
        about(ui, &v.params.standard_ui, &v.fonts, &mut v.note_scroll)
    } else if picked == 1 && v.mic_panel {
        microphones(ui, v)
    } else {
        let status = row([
            block(6.0, 6.0).radius(3.0).fill(lit).id("status-dot"),
            text(status).text_size(10.5).fill(TEXT).id("status-text"),
            spacer(),
            tail,
        ])
        .gap(6.0)
        .align(Align::Center)
        .min_h(STATUS_H)
        .id("status-row");
        col([col(rows).gap(4.0).align(Align::Stretch), status])
            .gap(6.0)
            .align(Align::Stretch)
            .justify(Justify::SpaceBetween)
            .basis(0.0)
            .grow(1.0)
    };
    let top = row([brand, spacer(), talk, mode_switch])
        .gap(6.0)
        .align(Align::Center)
        .h(H);
    let left = col([top, body])
        .gap(6.0)
        .align(Align::Stretch)
        .min_w(0.0)
        .basis(0.0)
        .grow(1.0)
        .clip();

    let meters = meters(ui, v);
    if v.copied && picked != 1 {
        v.copied = false;
    }
    row([left, meters])
        .gap(12.0)
        .pad(10.0)
        .align(Align::Stretch)
        .fill(BG)
        .w(Len::Fill)
        .h(Len::Fill)
}

/// One narrow channel per return source, mixed on the network thread.
fn microphones(ui: &mut Ui, v: &mut Relay) -> El {
    let shared = Arc::clone(&v.shared);
    let mut talkers = shared.talkers.lock().unwrap();
    let now = Instant::now();
    let dt = now.duration_since(v.last).as_secs_f32().min(0.1);
    v.mic_rails
        .retain(|id, _| talkers.iter().any(|t| &t.id == id));
    let panel_w = ui.rect("microphones").map_or(328.0, |r| r.w);
    let strip_w = PAIR + NAME_RAIL + 2.0 + 8.0;
    let visible = ((panel_w + 4.0) / (strip_w + 4.0)).floor().max(1.0) as usize;
    let max_scroll = talkers.len().saturating_sub(visible);
    let wheel = ui.wheel_over("microphones");
    let delta = if wheel.y.abs() > wheel.x.abs() {
        wheel.y
    } else {
        wheel.x
    };
    if delta > 0.0 {
        v.mic_scroll = v.mic_scroll.saturating_add(1);
    } else if delta < 0.0 {
        v.mic_scroll = v.mic_scroll.saturating_sub(1);
    }
    v.mic_scroll = v.mic_scroll.min(max_scroll);

    let mut strips = Vec::new();
    for t in talkers.iter_mut().skip(v.mic_scroll).take(visible) {
        let id = format!("mic-{}", t.id);
        let label = if t.name.is_empty() {
            format!("Listener {}", t.slot)
        } else {
            t.name.clone()
        };
        let extent = ui.rect(id.as_str()).map_or(40.0, |r| r.h).max(1.0);
        let mut gain = t.gain_db;
        // A press jumps to the pointer; a drag moves from there.
        if ui.edit(id.as_str()) == Some(Edit::Begin)
            && let Some(p) = ui.local_pos(id.as_str())
        {
            gain = GAIN.0 + (1.0 - p.y / extent).clamp(0.0, 1.0) * (GAIN.1 - GAIN.0);
        }
        gain = (gain - ui.drag_delta_px(id.as_str()).y / extent * (GAIN.1 - GAIN.0))
            .clamp(GAIN.0, GAIN.1);
        if ui.double_clicked(id.as_str()) {
            gain = 0.0;
        }
        t.gain_db = gain;

        let mute_id = format!("mute-{}", t.id);
        if ui.clicked(mute_id.as_str()) {
            t.muted = !t.muted;
        }
        let meter = v
            .mic_rails
            .entry(t.id.clone())
            .or_insert([Rail::new(now); 2]);
        for (rail, peak) in meter.iter_mut().zip(std::mem::take(&mut t.peak)) {
            rail.feed(peak, now, dt);
        }
        let handle = row([block(0.0, 3.0).grow(1.0).radius(1.5).fill(if t.muted {
            DIM
        } else if gain > 0.0 {
            RED
        } else {
            TEXT
        })])
        .pad(1.0)
        .align(Align::Stretch)
        .radius(2.5)
        .fill(BG);
        let position = 1.0 - (gain - GAIN.0) / (GAIN.1 - GAIN.0);
        let level = if t.stereo {
            row([rail(meter[0], t.muted), rail(meter[1], t.muted)])
                .gap(1.0)
                .align(Align::Stretch)
                .w(PAIR)
                .h(Len::Pct(100.0))
        } else {
            rail(meter[0], t.muted).w(PAIR)
        };
        let zero = at(
            1.0 / 3.0,
            block(PAIR, 1.0).fill(if t.muted { DIM } else { YELLOW }),
        );
        let meter = stack([level, zero, at(position, handle)])
            .w(PAIR)
            .h(Len::Pct(100.0));
        let meter = named(meter, format!("{label} source gain, dB"), "slider").id(id);

        let icon = match (t.plugin, t.muted) {
            (false, false) => MIC,
            (false, true) => MIC_OFF,
            (true, false) => SPEAKER,
            (true, true) => SPEAKER_OFF,
        };
        let mute = glyph(&v.fonts, icon, if t.muted { RED } else { LIME }, NAME_RAIL)
            .fill(if t.muted { HOT } else { WELL });
        let verb = if t.muted { "Unmute" } else { "Mute" };
        let mute = named(mute, format!("{verb} {label}"), "button").id(mute_id);
        let name = vertical_name(&v.fonts, &label, if t.muted { DIM } else { TEXT });
        let label_rail = col([mute, name])
            .gap(4.0)
            .align(Align::Stretch)
            .w(NAME_RAIL);
        strips.push(
            row([label_rail, meter])
                .gap(2.0)
                .pad(4.0)
                .align(Align::Stretch)
                .fill(FIELD)
                .stroke(DIM.with_alpha(0.38), 1.0),
        );
    }
    let body = if strips.is_empty() {
        text("Audio sources appear when peers connect.")
            .text_size(10.5)
            .fill(DIM)
            .grow(1.0)
    } else {
        row(strips).gap(4.0).align(Align::Stretch).grow(1.0)
    };
    body.basis(0.0).id("microphones")
}

/// A source's name read bottom to top, shrunk then cut to fit its rail.
fn vertical_name(fonts: &Fonts, label: &str, ink: Color) -> El {
    let (font, label) = (fonts.departure.clone(), label.to_owned());
    canvas_sized(move |r: Rect| {
        let mut shown = label.clone();
        let mut size = 9.0;
        loop {
            let text = if shown.len() == label.len() {
                shown.clone()
            } else {
                format!("{shown}…")
            };
            if let Some((path, b)) = outline(&font, &text, size)
                && b.w <= r.h - 8.0
                && b.h <= r.w - 4.0
            {
                // Turned a quarter anticlockwise: (x, y) -> (y, -x).
                let (tx, ty) = (r.x + (r.w - b.h) / 2.0 - b.y, r.y + r.h - 4.0 + b.x);
                return vec![Draw::fill(
                    path.map_points(|p| Point::new(p.y + tx, -p.x + ty)),
                    solid(ink),
                )];
            }
            if size > 7.0 {
                size -= 1.0;
            } else if shown.pop().is_none() {
                return vec![];
            }
        }
    })
    .w(NAME_RAIL)
    .grow(1.0)
    .clip()
}

/// IN and OUT pairs with a fader riding each, the scale between them,
/// peak readouts on top and mute controls below.
fn meters(ui: &mut Ui, v: &mut Relay) -> El {
    let now = Instant::now();
    let dt = now.duration_since(v.last).as_secs_f32().min(0.1);
    v.last = now;
    v.shared.peaks.take_into(&mut v.peaks);
    let tap = std::mem::take(&mut v.peaks);
    let takes = [Peak::InL, Peak::InR, Peak::OutL, Peak::OutR].map(|p| {
        let idx = p as usize;
        let raw = v.bridge.read_meter(idx);
        let bits = raw.to_bits();
        let from_bridge = if bits != v.last_bridge_meters[idx] {
            v.last_bridge_meters[idx] = bits;
            raw
        } else {
            0.0
        };
        tap[idx].max(from_bridge)
    });
    for (rail, peak) in v.rails.iter_mut().zip(takes) {
        rail.feed(peak, now, dt);
    }
    v.max[0] = v.max[0].max(takes[0]).max(takes[1]);
    v.max[1] = v.max[1].max(takes[2]).max(takes[3]);

    // Readouts: max IN and OUT. A click clears them.
    if ui.clicked("peaks") {
        v.max = [0.0; 2];
    }
    let muted = [v.value(P::MuteInput) >= 0.5, v.value(P::MuteOutput) >= 0.5];
    let [max_in, max_out] =
        [("IN", v.max[0], muted[0]), ("OUT", v.max[1], muted[1])].map(|(label, peak, off)| {
            let ink = if off {
                DIM
            } else if peak >= 1.0 {
                RED
            } else {
                TEXT
            };
            let value = if peak < 1e-5 {
                minus_infinity(&v.fonts, ink)
            } else {
                mono(&v.fonts, format!("{:.1}", db(peak)), 9.0, ink)
            };
            col([text(label).text_size(8.0).fill(DIM), value])
                .align(Align::Center)
                .w(PAIR)
        });
    let readouts = named(
        row([max_in, spacer().w(SCALE).grow(0.0), max_out]),
        "Reset peaks",
        "button",
    )
    .id("peaks");

    let [il, ir, ol, or] = v.rails;
    let pair = |a: Rail, b: Rail, off| {
        row([rail(a, off), rail(b, off)])
            .gap(1.0)
            .align(Align::Stretch)
            .w(PAIR)
            .h(Len::Pct(100.0))
    };
    let input = fader(ui, v, P::Input, "Input", pair(il, ir, muted[0]), muted[0]);
    let output = fader(ui, v, P::Output, "Output", pair(ol, or, muted[1]), muted[1]);

    let scale = col(
        [(0, 6.0), (-6, 6.0), (-12, 12.0), (-24, 24.0), (-48, 12.0)].map(|(d, span)| {
            col([text(d.to_string()).text_size(7.5).fill(DIM)])
                .align(Align::Center)
                .basis(0.0)
                .grow(span)
        }),
    )
    .align(Align::Stretch)
    .w(SCALE);

    let input_mute = toggle(ui, v, P::MuteInput, "MUTE", "Mute input", PAIR, RED);
    let thru = toggle(
        ui,
        v,
        P::Passthrough,
        "THRU",
        "Pass local input to output",
        SCALE,
        LIME,
    );
    let output_mute = toggle(ui, v, P::MuteOutput, "MUTE", "Mute output", PAIR, RED);
    col([
        readouts,
        row([input, scale, output])
            .align(Align::Stretch)
            .basis(0.0)
            .grow(1.0),
        row([input_mute, thru, output_mute]),
    ])
    .gap(4.0)
    .align(Align::Stretch)
    .w(PAIR * 2.0 + SCALE)
    .h(Len::Pct(100.0))
    .id("meters")
}

/// A bool param's switch. Mutes light red as a fill; THRU lights its label.
fn toggle(ui: &mut Ui, v: &mut Relay, p: P, label: &str, name: &str, w: f32, lit: Color) -> El {
    let id = format!("{p:?}");
    let mut on = v.value(p) >= 0.5;
    if ui.clicked(id.as_str()) {
        on = !on;
        v.set(p, f64::from(u8::from(on)));
    }
    let filled = on && lit == RED;
    let ink = match (on, filled) {
        (_, true) => BG,
        (true, false) => lit,
        (false, _) => DIM,
    };
    let el = row([text(label).text_size(7.0).fill(ink)])
        .center()
        .size(w, 16.0)
        .fill(if filled { RED } else { FIELD })
        .stroke(if filled { RED } else { DIM.with_alpha(0.38) }, 1.0);
    named(el, name, "switch").id(id)
}

/// A gain fader over a meter pair: drag anywhere on it, double-click for
/// 0 dB. One host gesture spans the press to the release via `TypedBridge`.
fn fader(ui: &mut Ui, v: &mut Relay, p: P, label: &str, meter: El, muted: bool) -> El {
    let id = format!("{p:?}");
    let key = id.as_str();
    let extent = ui.rect(key).map_or(100.0, |r| r.h).max(1.0);
    let host = v.value(p);
    let edit = ui.edit(key);
    // While held, the fader follows the hand, not the host's echo.
    let held = ui.local::<Option<f64>>(key);
    if edit == Some(Edit::Begin) {
        *held = Some(host);
    }
    let mut value = held.unwrap_or(host);
    let before = value;
    value = (value - f64::from(ui.drag_delta_px(key).y / extent)).clamp(0.0, 1.0);
    let reset = ui.double_clicked(key);
    if reset {
        value = db_to_unit(0.0);
    }
    if edit == Some(Edit::Begin) {
        v.bridge.begin_edit(p);
    }
    if value != before {
        if reset && edit != Some(Edit::Begin) && !ui.active(key) {
            v.bridge.begin_edit(p);
            v.bridge.set_param(p, value as f32);
            v.bridge.end_edit(p);
        } else {
            v.bridge.set_param(p, value as f32);
        }
    }
    if edit == Some(Edit::End) {
        v.bridge.end_edit(p);
    }
    v.flush_edits();
    *ui.local::<Option<f64>>(key) = (ui.active(key) && edit != Some(Edit::End)).then_some(value);
    let handle = row([block(0.0, 3.0)
        .grow(1.0)
        .radius(1.5)
        .fill(if muted { DIM } else { TEXT })])
    .pad(1.0)
    .align(Align::Stretch)
    .radius(2.5)
    .fill(BG)
    .id(format!("{id}-handle"))
    .pass_through();
    named(
        stack([meter, at(1.0 - value as f32, handle)]).w(PAIR),
        label,
        "slider",
    )
    .id(id)
}

/// "−∞" for a readout that has seen nothing. The fonts have no ∞, so it
/// is drawn: a lemniscate the height of a digit.
fn minus_infinity(fonts: &Fonts, ink: Color) -> El {
    let curve: Vec<Point> = (0..=24)
        .map(|i| {
            let t = i as f32 * std::f32::consts::TAU / 24.0;
            let d = 1.0 + t.sin().powi(2);
            Point::new(5.0 + 4.2 * t.cos() / d, 5.5 + 4.2 * t.sin() * t.cos() / d)
        })
        .collect();
    let loop_ = canvas(vec![Draw::stroke(
        Path::polyline(&curve),
        solid(ink),
        stroke(1.1),
    )])
    .size(10.0, 11.0);
    row([mono(fonts, "\u{2212}", 9.0, ink), loop_]).align(Align::Center)
}

/// The RELAY mark, a dot sending two chevrons. While live the chevrons
/// ripple out of the dot on a damped spring, one after the other.
fn mark(t: f32, live: bool, pixel: bool) -> Vec<Draw> {
    let ink = if live { LIME } else { TEXT };
    let snap = |v: f32| if pixel { v.round() } else { v };
    let kick = |delay: f32| {
        let s = (t % 1.8 - delay).max(0.0);
        if live {
            (-5.0 * s).exp() * (11.0 * s).sin()
        } else {
            0.0
        }
    };
    let dot = 1.7 * (1.0 + 0.3 * kick(0.0));
    let circle: Vec<Point> = (0..16)
        .map(|i| {
            let a = i as f32 * std::f32::consts::TAU / 16.0;
            Point::new(snap(4.3 + dot * a.cos()), snap(9.0 + dot * a.sin()))
        })
        .collect();
    let mut dot_path = Path::polyline(&circle);
    dot_path.close();
    let mut shapes = vec![Draw::fill(dot_path, solid(ink))];
    for (i, x) in [7.6_f32, 11.9].into_iter().enumerate() {
        let k = kick(0.08 + 0.1 * i as f32);
        let x = x + 1.6 * k;
        let chevron =
            [(x, 4.6), (x + 2.5, 9.0), (x, 13.4)].map(|(x, y)| Point::new(snap(x), snap(y)));
        let fade = ink.with_alpha(1.0 - 0.35 * k.abs());
        shapes.push(Draw::stroke(
            Path::polyline(&chevron),
            solid(fade),
            stroke(2.3),
        ));
    }
    shapes
}

/// Changelog and the editor's saved appearance preference.
fn about(ui: &mut Ui, standard_ui: &RwLock<bool>, fonts: &Fonts, scroll: &mut usize) -> El {
    const CHANGELOG: &str = include_str!("../../CHANGELOG.md");
    const FULL: &str = "https://github.com/Matari-Audio/relay/blob/main/CHANGELOG.md";
    let lines: Vec<&str> = CHANGELOG
        .split("\n## ")
        .nth(1)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix("- "))
        .collect();
    // ponytail: the notes scroll a whole note per wheel step, not by pixels.
    let wheel = ui.wheel_over("notes").y;
    if wheel < 0.0 {
        *scroll = (*scroll + 1).min(lines.len().saturating_sub(1));
    } else if wheel > 0.0 {
        *scroll = scroll.saturating_sub(1);
    }
    let notes: Vec<El> = lines
        .iter()
        .enumerate()
        .skip(*scroll)
        .map(|(i, l)| {
            text(format!("·  {l}"))
                .text_size(10.0)
                .fill(DIM)
                .id(format!("note-{i}"))
        })
        .collect();
    if ui.clicked("changelog") {
        open(FULL);
    }
    let standard = *standard_ui.read().unwrap();
    let choice = |id: &'static str, label: &str, name: &str, w: f32, selected: bool| {
        if ui.clicked(id) {
            *standard_ui.write().unwrap() = id == "standard-ui";
        }
        let bg = if selected {
            LIME
        } else if ui.hovered(id) {
            HOT
        } else {
            BG
        };
        let label = text(label)
            .font(fonts.head().clone())
            .text_size(if fonts.pixel { 9.0 } else { 10.0 })
            .fill(if selected { ON_LIME } else { TEXT });
        named(row([label]).center(), name, "button")
            .size(w, 19.0)
            .radius(fonts.corner())
            .fill(bg)
            .id(id)
    };
    let pixel_choice = choice("pixel-ui", "Pixel", "Pixel appearance", 52.0, !standard);
    let standard_choice = choice(
        "standard-ui",
        "Standard",
        "Standard appearance",
        70.0,
        standard,
    );
    let link_ink = if ui.hovered("changelog") { LIME } else { TEXT };
    col([
        text(format!("Version {}", env!("CARGO_PKG_VERSION")))
            .text_size(11.0)
            .fill(TEXT),
        row([
            text("Appearance").text_size(10.0).fill(DIM),
            spacer(),
            pixel_choice,
            standard_choice,
        ])
        .gap(3.0)
        .align(Align::Center),
        // Scrolls when the notes outgrow the window; the link stays below.
        col(notes)
            .gap(2.0)
            .align(Align::Start)
            .basis(0.0)
            .grow(1.0)
            .clip()
            .id("notes"),
        named(
            text("Full changelog").text_size(10.0).fill(link_ink),
            "Open the full changelog",
            "link",
        )
        .id("changelog"),
    ])
    .gap(6.0)
    .align(Align::Stretch)
    .pad(8.0)
    .radius(fonts.corner())
    .fill(FIELD)
    .basis(0.0)
    .grow(1.0)
}

/// Opens `url` in the default browser.
fn open(url: &str) {
    #[cfg(target_os = "windows")]
    let (cmd, args) = ("cmd", ["/C", "start", ""].as_slice());
    #[cfg(target_os = "macos")]
    let (cmd, args): (_, &[&str]) = ("open", &[]);
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let (cmd, args): (_, &[&str]) = ("xdg-open", &[]);
    let _ = std::process::Command::new(cmd).args(args).arg(url).spawn();
}

/// One rail: a single red-yellow-green ramp, dark above the level, with a
/// thin peak-hold line.
fn rail(r: Rail, muted: bool) -> El {
    let cover = depth(r.shown);
    let ramp = RAMP.map(|(at, color)| (at, if muted { DIM } else { color }));
    let edge = ramp.windows(2).find(|w| cover <= w[1].0).map_or(LIME, |w| {
        w[0].1.mix(w[1].1, (cover - w[0].0) / (w[1].0 - w[0].0))
    });
    let stops: Vec<ColorStop> = [(0.0, WELL), (cover, WELL), (cover, edge)]
        .into_iter()
        .chain(ramp.into_iter().filter(|s| s.0 > cover))
        .map(|(offset, c)| ColorStop {
            offset,
            rgba: c.to_linear_rgba().to_array(),
        })
        .collect();
    let bar = canvas_sized(move |b: Rect| {
        let mut path = Path::new();
        path.rounded_rect(
            morf::geometry::Rect {
                x: b.x,
                y: b.y,
                w: b.w,
                h: b.h,
            },
            2.0,
        );
        let gradient = Gradient::Linear {
            start: Point::new(b.x, b.y),
            end: Point::new(b.x, b.y + b.h),
            stops: stops.clone(),
        };
        vec![Draw::fill(path, Paint::Gradient(gradient))]
    })
    .w(Len::Pct(100.0))
    .h(Len::Pct(100.0));
    let mut layers = vec![bar];
    if r.hold > FLOOR {
        layers.push(at(
            depth(r.hold),
            block(Len::Pct(100.0), 1.5).fill(if muted { DIM } else { TEXT }),
        ));
    }
    stack(layers).basis(0.0).grow(1.0)
}

// ── moose editor: one thread per open window ────────────────────────────────

pub fn editor(params: Arc<RelayParams>) -> Box<dyn Editor> {
    Box::new(RelayEditor {
        params,
        size: SIZE,
        scale: 1.0,
        running: None,
    })
}

struct RelayEditor {
    params: Arc<RelayParams>,
    /// Last size the host set; the embedded native window follows its parent itself.
    size: (u32, u32),
    scale: f64,
    running: Option<Running>,
}

struct Running {
    stop: Arc<AtomicBool>,
    wake: WakeHandle,
    thread: JoinHandle<()>,
}

impl RelayEditor {
    fn shared(&self) -> &Shared {
        &self.params.link.0
    }
}

impl Editor for RelayEditor {
    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn can_resize(&self) -> bool {
        true
    }

    fn min_size(&self) -> (u32, u32) {
        MIN_SIZE
    }

    fn set_size(&mut self, width: u32, height: u32) -> bool {
        self.size = (width.max(MIN_SIZE.0), height.max(MIN_SIZE.1));
        true
    }

    fn open(&mut self, parent: RawWindowHandle, context: PluginContext) {
        self.close();
        let parent = match parent {
            // XIDs are 29-bit.
            RawWindowHandle::X11(xid) => ParentWindow::X11(xid as u32),
            RawWindowHandle::Win32(hwnd) => ParentWindow::from_win32_hwnd(hwnd),
            RawWindowHandle::AppKit(view) => ParentWindow::from_ns_view(view),
            RawWindowHandle::WaylandSurface { display, surface } => {
                ParentWindow::from_wl_display_and_surface(display, surface)
            }
            _ => return eprintln!("RELAY: unsupported parent window handle for morf-next"),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let (params, (w, h), scale, flag) = (
            Arc::clone(&self.params),
            self.size,
            self.scale,
            Arc::clone(&stop),
        );
        // The window owns its wake fd, so the thread hands it back once the window exists.
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("relay-editor".into())
            .spawn(move || {
                let view = Relay::new(params, Some(context));
                let bridge = view.bridge().clone();
                let result =
                    MorfEditor::open(parent, w, h, scale, "RELAY", view).and_then(|mut editor| {
                        editor.attach_typed_bridge(&bridge);
                        let _ = tx.send(editor.wake_handle());
                        editor.run(&flag)
                    });
                if let Err(error) = result {
                    eprintln!("RELAY editor: {error}");
                }
            });
        let thread = match thread {
            Ok(thread) => thread,
            Err(error) => return eprintln!("RELAY editor: {error}"),
        };
        // A failed open drops `tx`; the thread has already printed why.
        let Ok(wake) = rx.recv() else {
            return drop(thread.join());
        };
        let hook = wake.clone();
        *self
            .shared()
            .ui_wake
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move || hook.wake()));
        self.running = Some(Running { stop, wake, thread });
    }

    fn is_open(&self) -> bool {
        self.running
            .as_ref()
            .is_some_and(|r| !r.thread.is_finished())
    }

    fn close(&mut self) {
        if let Some(Running { stop, wake, thread }) = self.running.take() {
            *self
                .shared()
                .ui_wake
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            self.params.link.2.cancel_active_edits();
            stop.store(true, Ordering::Release);
            wake.wake();
            let _ = thread.join();
        }
    }

    fn set_scale_factor(&mut self, factor: f64) {
        self.scale = factor;
    }
}

impl Drop for RelayEditor {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moose_morf::editor::GpuActiveBackend;
    use moose_params::Params;
    use morf::host::View as _;
    use morf::prelude::{Input, Key, Pixmap, PointerInput, SoftwareRenderer};

    fn params() -> Arc<RelayParams> {
        Arc::new(RelayParams::default())
    }

    /// One frame of `v` at `size`; returns the RGBA pixels.
    fn frame(ui: &mut Ui, v: &mut Relay, size: (u32, u32), input: Input) -> Vec<u8> {
        ui.begin_frame(input, Size::new(size.0 as f32, size.1 as f32), 1.0 / 60.0);
        let root = v.build(ui);
        let frame = ui.end_frame(root);
        let mut pixmap = Pixmap::new(size.0, size.1);
        SoftwareRenderer::new(size.0, size.1).render_scene(frame.scene, &mut pixmap);
        pixmap.data().to_vec()
    }

    fn click(ui: &mut Ui, v: &mut Relay, size: (u32, u32), id: &str) {
        let r = ui.rect(id).unwrap_or_else(|| panic!("{id} is laid out"));
        let p = Some(morf::Vec2::new(r.x + r.w / 2.0, r.y + r.h / 2.0));
        let pointer = |down, pressed, released| PointerInput {
            pos: p,
            down: morf::Buttons {
                primary: down,
                ..Default::default()
            },
            pressed,
            released,
            ..PointerInput::default()
        };
        frame(ui, v, size, pointer(false, None, None).into());
        frame(
            ui,
            v,
            size,
            pointer(true, Some(morf::Button::Primary), None).into(),
        );
        frame(
            ui,
            v,
            size,
            pointer(false, None, Some(morf::Button::Primary)).into(),
        );
    }

    fn inside(outer: Rect, inner: Rect) -> bool {
        const EPS: f32 = 0.5;
        inner.x >= outer.x - EPS
            && inner.y >= outer.y - EPS
            && inner.x + inner.w <= outer.x + outer.w + EPS
            && inner.y + inner.h <= outer.y + outer.h + EPS
    }

    /// Axiom: at every size the host may give (the minimum up to the
    /// default and twice it), every named part lies inside the window and
    /// the status line and meters do not overlap.
    #[test]
    fn layout_fits_from_minimum_to_large() {
        for size in [MIN_SIZE, SIZE, (SIZE.0 * 2, SIZE.1 * 2)] {
            let (mut ui, mut v) = (Ui::default(), Relay::new(params(), None));
            frame(&mut ui, &mut v, size, Input::default());
            let window = Rect {
                x: 0.0,
                y: 0.0,
                w: size.0 as f32,
                h: size.1 as f32,
            };
            for id in [
                "about",
                "room",
                "pass",
                "Off",
                "Connect",
                "status-row",
                "meters",
                "peaks",
                "Input",
                "Output",
            ] {
                let r = ui
                    .rect(id)
                    .unwrap_or_else(|| panic!("{id} laid out at {size:?}"));
                assert!(r.w > 0.0 && r.h > 0.0, "{id} has area at {size:?}: {r:?}");
                assert!(
                    inside(window, r),
                    "{id} inside the window at {size:?}: {r:?}"
                );
            }
            for p in [P::Input, P::Output] {
                let (fader, handle) = (
                    ui.rect(format!("{p:?}").as_str()).unwrap(),
                    ui.rect(format!("{p:?}-handle").as_str()).unwrap(),
                );
                assert!(
                    (handle.w - fader.w).abs() < 0.5 && handle.h > 0.0,
                    "{p:?} handle spans its fader at {size:?}"
                );
                // 0 dB sits a third of the way down a -24..+12 dB fader.
                let at = (handle.y - fader.y) / (fader.h - handle.h);
                assert!(
                    (at - 1.0 / 3.0).abs() < 0.02,
                    "{p:?} handle at 0 dB at {size:?}: {at}"
                );
            }
            let (status, meters) = (ui.rect("status-row").unwrap(), ui.rect("meters").unwrap());
            assert!(
                status.x + status.w <= meters.x,
                "status clear of meters at {size:?}"
            );
        }
    }

    /// Axiom: a settled editor wants no frame; a falling meter does, until
    /// it reaches the floor.
    #[test]
    fn settles_to_idle_and_meters_wake_it() {
        let (mut ui, mut v) = (Ui::default(), Relay::new(params(), None));
        frame(&mut ui, &mut v, SIZE, Input::default());
        assert!(!v.wants_frame(), "fresh editor idles");
        v.changed();
        assert!(
            !v.changed(),
            "a second look at unchanged state reports no change"
        );
        v.shared.peaks.push([0.0, 0.0, 0.5, 0.0]);
        assert!(v.changed(), "a peak is a change");
        frame(&mut ui, &mut v, SIZE, Input::default());
        assert!(v.wants_frame(), "the rail falls");
        v.last -= Duration::from_secs(5);
        v.rails
            .iter_mut()
            .for_each(|r| r.held -= Duration::from_secs(5));
        for _ in 0..40 {
            v.last -= Duration::from_millis(100);
            frame(&mut ui, &mut v, SIZE, Input::default());
        }
        assert!(
            !v.wants_frame(),
            "the rail reaches the floor and the editor idles"
        );
    }

    #[test]
    fn settled_editor_wakes_once_for_link_and_style_changes() {
        let p = params();
        let shared = Arc::clone(&p.link.0);
        let mut v = Relay::new(Arc::clone(&p), None);
        assert!(v.changed());
        assert!(!v.changed());
        for field in [
            &shared.config,
            &shared.peers,
            &shared.rate,
            &shared.latency,
            &shared.bitrate,
        ] {
            field.fetch_add(1, Relaxed);
            assert!(v.changed());
            assert!(!v.changed());
        }
        shared.set_net(Net::Waiting);
        assert!(v.changed());
        assert!(!v.changed());
        *shared.address.lock().unwrap() = "127.0.0.1:17493".into();
        assert!(v.changed());
        assert!(!v.changed());
        *p.standard_ui.write().unwrap() = true;
        assert!(v.changed());
        assert!(!v.changed());
    }

    #[test]
    fn mark_keeps_dot_and_two_moving_chevrons() {
        let still = mark(0.0, true, true);
        let moving = mark(0.3, true, true);
        assert_eq!(still.len(), 3);
        assert_ne!(format!("{still:?}"), format!("{moving:?}"));
    }

    /// Axiom: a press on the fader handle starts the fader's edit; the
    /// handle is decoration and never takes the hit.
    #[test]
    fn press_on_handle_drives_the_fader() {
        let (mut ui, mut v) = (Ui::default(), Relay::new(params(), None));
        frame(&mut ui, &mut v, SIZE, Input::default());
        for p in [P::Input, P::Output] {
            let (id, h) = (
                format!("{p:?}"),
                ui.rect(format!("{p:?}-handle").as_str()).unwrap(),
            );
            let pos = Some(morf::Vec2::new(h.x + h.w / 2.0, h.y + h.h / 2.0));
            let press = PointerInput {
                pos,
                down: morf::Buttons {
                    primary: true,
                    ..Default::default()
                },
                pressed: Some(morf::Button::Primary),
                ..PointerInput::default()
            };
            frame(&mut ui, &mut v, SIZE, press.into());
            assert!(
                ui.active(id.as_str()),
                "{id} is active after a press on its handle"
            );
            let release = PointerInput {
                pos,
                released: Some(morf::Button::Primary),
                ..PointerInput::default()
            };
            frame(&mut ui, &mut v, SIZE, release.into());
        }
    }

    /// Axiom: a paste longer than the cap stores at most the cap.
    #[test]
    fn long_paste_is_capped() {
        let (mut ui, mut v) = (Ui::default(), Relay::new(params(), None));
        v.shared.set_text(&v.shared.room, "");
        frame(&mut ui, &mut v, SIZE, Input::default());
        click(&mut ui, &mut v, SIZE, "room");
        frame(
            &mut ui,
            &mut v,
            SIZE,
            Input {
                paste: Some("x".repeat(FIELD_MAX_CHARS * 4)),
                ..Input::default()
            },
        );
        assert_eq!(v.room.chars().count(), FIELD_MAX_CHARS);
    }

    /// Axiom: the eye toggles the password between dots and text.
    #[test]
    fn eye_reveals_password() {
        let (mut ui, mut v) = (Ui::default(), Relay::new(params(), None));
        v.shared.set_text(&v.shared.password, "hunter2");
        frame(&mut ui, &mut v, SIZE, Input::default());
        assert!(ui_secret(&mut ui), "hidden at first");
        click(&mut ui, &mut v, SIZE, "pass-eye");
        frame(&mut ui, &mut v, SIZE, Input::default());
        assert!(!ui_secret(&mut ui), "shown after the eye");
    }

    fn ui_secret(ui: &mut Ui) -> bool {
        ui.local::<TextInputState>("pass").secret
    }

    /// Axiom: typed text reaches the room field and is saved once Enter is
    /// pressed.
    #[test]
    fn typing_and_enter_save_the_room() {
        let (mut ui, mut v) = (Ui::default(), Relay::new(params(), None));
        v.shared.set_text(&v.shared.room, "");
        frame(&mut ui, &mut v, SIZE, Input::default());
        click(&mut ui, &mut v, SIZE, "room");
        frame(
            &mut ui,
            &mut v,
            SIZE,
            Input {
                text: "jam".into(),
                ..Input::default()
            },
        );
        assert_eq!(v.room, "jam");
        let enter = morf::KeyPress {
            key: Key::Enter,
            mods: morf::Mods::default(),
        };
        frame(
            &mut ui,
            &mut v,
            SIZE,
            Input {
                keys: vec![enter],
                ..Input::default()
            },
        );
        assert_eq!(Shared::text(&v.shared.room), "jam");
        assert!(v.room_edit.is_none());
    }

    /// Renders both styles and checks the background matches the palette.
    #[test]
    fn snapshot_renders() {
        for standard in [false, true] {
            let p = params();
            *p.standard_ui.write().unwrap() = standard;
            let (mut ui, mut v) = (Ui::default(), Relay::new(p, None));
            v.shared.peaks.push([0.7, 0.0, 0.0, 0.2]);
            frame(&mut ui, &mut v, SIZE, Input::default());
            let px = frame(&mut ui, &mut v, SIZE, Input::default());
            let bg = BG.to_srgb_rgba8();
            assert!(
                px[..3]
                    .iter()
                    .zip(&bg[..3])
                    .all(|(a, b)| a.abs_diff(*b) <= 2),
                "corner is BG: {:?}",
                &px[..4]
            );
        }
    }

    /// End-to-end headless + live Vulkan `MorfEditor` integration test for RELAY:
    /// - opens cleanly at 1x and 2x HiDPI and fills the full physical framebuffer;
    /// - holds 0 Hz idle when untouched;
    /// - wakes on meter changes (`TypedBridge::push_meter` & `Shared::peaks`) and
    ///   parameter changes (`TypedBridge::set_from_host` & `RelayParams::set_normalized`);
    /// - submits real encoded GPU frames (`last_gpu_receipt().is_some()`, `primitive_count > 0`,
    ///   and `hardware_dispatched == true` when Vulkan hardware is available).
    #[test]
    fn morf_editor_headless_hidpi_idle_wake_and_gpu_submit() {
        for (logical, scale) in [(SIZE, 1.0_f64), (MIN_SIZE, 2.0_f64), (SIZE, 2.0_f64)] {
            let p = params();
            p.link.0.set_text(&p.link.0.room, "quiet-dusty-papaya");
            p.link.0.set_text(&p.link.0.password, "hunter2");
            let view = Relay::new(Arc::clone(&p), None);
            let bridge = view.bridge().clone();
            let mut ed = MorfEditor::open(
                ParentWindow::Headless,
                logical.0,
                logical.1,
                scale,
                "RELAY",
                view,
            )
            .expect("MorfEditor::open succeeds");
            ed.attach_typed_bridge(&bridge);
            let wake = ed.wake_handle();
            *p.link.0.ui_wake.lock().unwrap() = Some(Box::new(move || wake.wake()));

            // 1. First frame renders cleanly at exact 1x / 2x physical dimensions.
            assert!(ed.tick(1.0 / 60.0).expect("initial tick renders"));
            assert_eq!(ed.check_size_constraint(100, 50), MIN_SIZE);
            let (exp_w, exp_h) = (
                (f64::from(logical.0) * scale).round() as usize,
                (f64::from(logical.1) * scale).round() as usize,
            );
            let px = ed
                .window()
                .headless_pixels()
                .expect("headless pixels present");
            assert_eq!(px.len(), exp_w * exp_h * 4);
            let bg = BG.to_srgb_rgba8();
            assert!(
                px[..3]
                    .iter()
                    .zip(&bg[..3])
                    .all(|(a, b)| a.abs_diff(*b) <= 2),
                "logical={logical:?} scale={scale}: corner pixel matches RELAY BG: {:?}",
                &px[..4]
            );
            // Verify non-background pixels appear in the right half (meters) too — catches 1x/2x scale clipping.
            let right_non_bg = (0..exp_h)
                .flat_map(|y| (exp_w / 2..exp_w).map(move |x| (x, y)))
                .filter(|&(x, y)| {
                    let i = (y * exp_w + x) * 4;
                    px[i]
                        .abs_diff(bg[0])
                        .max(px[i + 1].abs_diff(bg[1]))
                        .max(px[i + 2].abs_diff(bg[2]))
                        > 8
                })
                .count();
            assert!(
                right_non_bg > 500,
                "logical={logical:?} scale={scale}: expected rendered right-side controls/meters, got {right_non_bg} px"
            );

            // 2. Real encoded GPU frame submitted (+ hardware Vulkan dispatch on RX 6600 when available).
            let receipt = ed
                .last_gpu_receipt()
                .expect("MorfEditor must submit a real GPU frame on first tick");
            assert_eq!(receipt.viewport, [exp_w as u32, exp_h as u32]);
            assert!(
                receipt.primitive_count > 0
                    && receipt.style_count > 0
                    && receipt.uploaded_bytes > 0
                    && receipt.draw_calls >= 1,
                "logical={logical:?} scale={scale}: expected non-empty GPU submission, got {receipt:?}"
            );
            if ed.gpu_backend() == GpuActiveBackend::Vulkan {
                assert!(
                    receipt.hardware_dispatched,
                    "logical={logical:?} scale={scale}: Vulkan backend must hardware-dispatch RELAY frame: {receipt:?}"
                );
                let dev = ed
                    .gpu_presenter_mut()
                    .vulkan_device_mut()
                    .expect("vulkan device available");
                let adapter = dev.adapter().name.clone();
                // morf-hal-native's readback staging buffer is 4 MiB (4_194_304 B).
                let readback_bytes = exp_w * exp_h * 8;
                if readback_bytes <= 4 * 1024 * 1024 {
                    let gpu_f16 = dev
                        .read_target_rgba16f()
                        .expect("vulkan target readback succeeds");
                    assert_eq!(gpu_f16.len(), exp_w * exp_h * 4);
                    assert!(
                        gpu_f16.iter().any(|&v| v != 0),
                        "vulkan readback framebuffer must be non-empty"
                    );
                }
                eprintln!(
                    "RELAY MorfEditor live Vulkan ({adapter}) logical={logical:?} scale={scale}x: {exp_w}x{exp_h}, {} prims, {} styles, {} draws, {} atlas uploads",
                    receipt.primitive_count,
                    receipt.style_count,
                    receipt.draw_calls,
                    receipt.atlas_uploads
                );
            }

            // 3. True 0 Hz idle when untouched.
            let _ = ed.window_mut().wait_events_timeout(Some(0));
            assert!(
                !ed.tick(1.0 / 60.0).expect("idle tick"),
                "logical={logical:?} scale={scale}: untouched RELAY editor must hold 0 Hz idle"
            );
            assert!(
                !ed.window_mut().wait_events_timeout(Some(0)),
                "logical={logical:?} scale={scale}: idle editor must have no spurious wake pending"
            );

            // 4. Wakes on parameter change via TypedBridge AND via RelayParams::set_normalized.
            bridge.set_from_host(P::Output, 0.25);
            assert!(
                ed.window_mut().wait_events_timeout(Some(0)),
                "logical={logical:?} scale={scale}: TypedBridge param update must signal OS wake handle"
            );
            assert!(
                ed.tick(1.0 / 60.0).expect("bridge param wake tick"),
                "logical={logical:?} scale={scale}: editor must render after TypedBridge param change"
            );
            assert!(
                !ed.tick(1.0 / 60.0).expect("post-param idle tick"),
                "logical={logical:?} scale={scale}: editor returns to 0 Hz idle after param redraw"
            );

            p.set_normalized(P::Input.into(), 0.75);
            assert!(
                ed.tick(1.0 / 60.0).expect("host param epoch wake tick"),
                "logical={logical:?} scale={scale}: editor must render after host parameter_edit_epoch bump"
            );
            assert!(
                !ed.tick(1.0 / 60.0).expect("post-epoch idle tick"),
                "logical={logical:?} scale={scale}: editor returns to 0 Hz idle after host param redraw"
            );

            // 5. Wakes on meter peak via TypedBridge::push_meter and animates until meters decay to 0 Hz.
            bridge.push_meter(Peak::OutL as usize, 0.75);
            assert!(
                ed.window_mut().wait_events_timeout(Some(0)),
                "logical={logical:?} scale={scale}: TypedBridge meter push must signal OS wake handle"
            );
            assert!(
                ed.tick(1.0 / 60.0).expect("meter wake tick"),
                "logical={logical:?} scale={scale}: editor must render after meter peak"
            );
            assert!(
                ed.driver().wants_frame(),
                "logical={logical:?} scale={scale}: falling meter must keep requesting frames"
            );
            // Advance meter ballistics past hold + decay back to FLOOR -> 0 Hz idle.
            {
                let view = ed.driver_mut().view_mut();
                view.last -= Duration::from_secs(5);
                view.rails
                    .iter_mut()
                    .for_each(|r| r.held -= Duration::from_secs(5));
            }
            for _ in 0..40 {
                ed.driver_mut().view_mut().last -= Duration::from_millis(100);
                let _ = ed.tick(1.0 / 60.0).expect("decay tick");
            }
            assert!(
                !ed.driver().wants_frame(),
                "logical={logical:?} scale={scale}: settled meters must stop requesting frames"
            );
            assert!(
                !ed.tick(1.0 / 60.0).expect("post-decay 0 Hz idle tick"),
                "logical={logical:?} scale={scale}: editor must return to 0 Hz idle after meters fall to floor"
            );

            // 6. Link thread wake via Shared::set_net signals the wake handle and renders.
            p.link.0.set_net(Net::Waiting);
            assert!(
                ed.window_mut().wait_events_timeout(Some(0)),
                "logical={logical:?} scale={scale}: link state change must signal OS wake handle"
            );
            assert!(
                ed.tick(1.0 / 60.0).expect("link wake tick"),
                "logical={logical:?} scale={scale}: editor must render after link state change"
            );
            assert!(
                !ed.tick(1.0 / 60.0).expect("post-link idle tick"),
                "logical={logical:?} scale={scale}: editor returns to 0 Hz idle after link redraw"
            );

            // 7. Stop flag terminates MorfEditor::run cleanly and detaches ui_wake.
            let stop = AtomicBool::new(true);
            ed.run(&stop).expect("run exits cleanly when stop is set");
            *p.link.0.ui_wake.lock().unwrap() = None;
            ed.close();
        }
    }
}
