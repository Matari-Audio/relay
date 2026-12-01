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
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use moose_core::editor::{Editor, PluginContext};
use moose_morf::kit::{Ballistics, Named, at, db, glyph, open_url, outline, rail, solid, stroke};
use moose_morf::{Param, Params, PluginEditor};
use morf::geometry::Point;
use morf::prelude::{
    Align, Color, Draw, Edit, El, Font, Justify, Len, Path, Rect, Size, TextInputState, Ui, block,
    canvas, canvas_sized, col, row, spacer, stack, text, text_input,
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
/// Return-source gain range, dB, as the faders' params declare it.
const GAIN: (f32, f32) = (-24.0, 12.0);
/// Width of an L/R meter pair and of the scale between pairs.
const PAIR: f32 = 28.0;
const SCALE: f32 = 24.0;
const NAME_RAIL: f32 = 19.0;
/// How long a typed room or password waits before it is saved.
const SETTLE: Duration = Duration::from_millis(300);
/// Room names and passwords are short; the cap also bounds what a bad paste can store.
const FIELD_MAX_CHARS: usize = 64;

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

/// The editor's faces. The pixel style (the default) swaps each for its pixel twin.
struct Fonts {
    bold: Font,
    mono: Font,
    semibold: Font,
    silkscreen: Font,
    departure: Font,
    icons: Font,
    /// Pixel style this frame (else Standard).
    pixel: bool,
}

impl Fonts {
    fn load() -> Self {
        let load = |name: &str, bytes| Font::from_bytes(name, bytes).expect("bundled font parses");
        Self {
            bold: load("Barlow Bold", BOLD),
            mono: load("Martian Mono", MONO),
            semibold: load("Barlow SemiBold", SEMIBOLD),
            silkscreen: load("Silkscreen", PIXEL),
            departure: load("Departure Mono", DEPARTURE),
            icons: load("Phosphor", ICONS),
            pixel: true,
        }
    }

    /// `standard` or its pixel-style twin.
    fn pick<T>(&self, standard: T, pixel: T) -> T {
        either(self.pixel, pixel, standard)
    }

    fn mono(&self) -> Font {
        self.pick(&self.mono, &self.departure).clone()
    }

    fn head(&self) -> Font {
        self.pick(&self.semibold, &self.silkscreen).clone()
    }

    fn corner(&self) -> f32 {
        self.pick(R, 1.0)
    }
}

/// What the link thread and the saved style report, as last drawn: one
/// line per field that changes what the editor shows.
fn link_state(shared: &Shared, standard: bool) -> String {
    let (net, address) = (shared.net(), Shared::text(&shared.address));
    let mut state = format!(
        "{standard} {} {net:?} {address}",
        shared.hosting.load(Relaxed)
    );
    for n in [
        &shared.config,
        &shared.peers,
        &shared.rate,
        &shared.latency,
        &shared.bitrate,
    ] {
        state += &format!(" {}", n.load(Relaxed));
    }
    for t in shared.talkers.lock().unwrap().iter() {
        let flags = [t.plugin, t.stereo, t.muted];
        state += &format!("\n{} {} {} {flags:?} {}", t.id, t.slot, t.name, t.gain_db);
    }
    state
}

/// What only the editor remembers.
#[derive(Default)]
struct Local {
    about: bool,
    mic_panel: bool,
    show_password: bool,
    show_address: bool,
    copied: bool,
    /// The status is live: the mark ripples.
    live: bool,
    mic_scroll: usize,
    note_scroll: usize,
}

/// The editor's view: host state it reads plus what only it remembers.
pub(crate) struct Relay {
    params: Arc<RelayParams>,
    shared: Arc<Shared>,
    p: Params<P>,
    fonts: Fonts,
    /// When the editor opened: the clock for the mark's motion.
    born: Instant,
    last: Instant,
    room: String,
    password: String,
    room_edit: Option<Instant>,
    password_edit: Option<Instant>,
    /// IN L, IN R, OUT L, OUT R.
    rails: [Ballistics; 4],
    /// Last `TypedBridge` meter bits observed so a one-shot bridge push decays cleanly to 0 Hz.
    last_bridge_meters: [u32; 4],
    /// Block peaks taken from the audio thread, not yet drawn.
    peaks: [f32; 4],
    mic_rails: HashMap<String, [Ballistics; 2]>,
    link: Option<String>,
    epoch: u64,
    /// Highest IN and OUT since the last reset, linear.
    max: [f32; 2],
    local: Local,
}

impl Relay {
    pub(crate) fn new(params: Arc<RelayParams>, ctx: Option<PluginContext>) -> Self {
        let shared = Arc::clone(&params.link.0);
        let now = Instant::now();
        Self {
            room: Shared::text(&shared.room),
            password: Shared::text(&shared.password),
            p: Params::new(params.clone(), params.link.2.clone(), ctx),
            params,
            shared,
            fonts: Fonts::load(),
            born: now,
            last: now,
            room_edit: None,
            password_edit: None,
            rails: [Ballistics::new(FLOOR); 4],
            last_bridge_meters: [0; 4],
            peaks: [0.0; 4],
            mic_rails: HashMap::new(),
            link: None,
            epoch: u64::MAX,
            max: [0.0; 2],
            local: Local::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn bridge(&self) -> &moose_morf::TypedBridge<P> {
        self.p.bridge()
    }
}

impl morf::host::View for Relay {
    fn build(&mut self, ui: &mut Ui) -> El {
        build(ui, self)
    }

    fn changed(&mut self) -> bool {
        let dirty = self.p.bridge().take_dirty();
        let link = link_state(&self.shared, *self.params.standard_ui.read().unwrap());
        let epoch = self.params.output.parameter_edit_epoch();
        let changed = dirty || self.link.as_ref() != Some(&link) || epoch != self.epoch;
        (self.link, self.epoch) = (Some(link), epoch);
        self.shared.peaks.take_into(&mut self.peaks);
        changed || self.peaks.iter().any(|&p| p != 0.0)
    }

    fn wants_frame(&self) -> bool {
        let mut rails = self.rails.iter().chain(self.mic_rails.values().flatten());
        self.local.live
            || self.room_edit.is_some()
            || self.password_edit.is_some()
            || rails.any(Ballistics::animating)
    }

    fn cancel(&mut self, _ui: &mut Ui) {
        self.p.cancel();
    }

    fn min_size(&self) -> Size {
        Size::new(MIN_SIZE.0 as f32, MIN_SIZE.1 as f32)
    }
}

/// `yes` when `c`, else `no`.
fn either<T>(c: bool, yes: T, no: T) -> T {
    if c { yes } else { no }
}

/// An icon centred in a `side` square.
fn icon(fonts: &Fonts, c: char, ink: Color, side: f32) -> El {
    glyph(&fonts.icons, c, 12.0, ink).size(side, side)
}

/// An icon button at a field's right end.
fn action(ui: &Ui, fonts: &Fonts, id: &'static str, c: char, name: &str) -> El {
    icon(fonts, c, either(ui.hovered(id), TEXT, DIM), H).named(id, name, "button")
}

/// A field: leading icon, the body, then its action, all in one box.
fn field(fonts: &Fonts, c: char, body: El, action: El) -> El {
    row([icon(fonts, c, DIM, H), body.grow(1.0), action])
        .align(Align::Center)
        .h(H)
        .radius(fonts.corner())
        .fill(FIELD)
}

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
    let clean = |c: &char| !c.is_control() && *c != '\u{FFFD}';
    if value.chars().count() > FIELD_MAX_CHARS || !value.chars().all(|c| clean(&c)) {
        *value = value.chars().filter(clean).take(FIELD_MAX_CHARS).collect();
    }
    let r = text_input(ui, id, value, "");
    let submitted = ui.local::<TextInputState>(id).submitted;
    let input = r.el.secret(secret).max_len(FIELD_MAX_CHARS).el();
    let input = input.fill(FIELD).stroke(FIELD, 0.0).radius(0.0).h(H - 4.0);
    let input = input.font(fonts.mono()).text_size(11.0);
    (input, r.changed, submitted)
}

/// A typed field is saved once typing settles for [`SETTLE`], or on Enter.
fn settled(edit: &mut Option<Instant>, changed: bool, enter: bool, now: Instant) -> bool {
    if changed {
        *edit = Some(now);
    }
    let done = edit.is_some_and(|t| enter || now.duration_since(t) >= SETTLE);
    if done {
        *edit = None;
    }
    done
}

fn mono(fonts: &Fonts, s: impl Into<String>, size: f32, ink: Color) -> El {
    text(s).font(fonts.mono()).text_size(size).fill(ink)
}

/// One pill of a segmented choice, labelled with its id; `selected` lights
/// it. `idle` is its unlit (fill, ink).
fn choice(ui: &Ui, fonts: &Fonts, id: &str, w: f32, selected: bool, idle: (Color, Color)) -> El {
    let (bg, fg) = match (selected, ui.hovered(id)) {
        (true, _) => (LIME, ON_LIME),
        (false, true) => (HOT, TEXT),
        (false, false) => idle,
    };
    let label = text(id).font(fonts.head());
    row([label.text_size(fonts.pick(10.5, 9.0)).fill(fg)])
        .center()
        .size(w, 18.0)
        .radius(fonts.corner())
        .fill(bg)
}

fn build(ui: &mut Ui, v: &mut Relay) -> El {
    let pixel = !*v.params.standard_ui.read().unwrap();
    v.fonts.pixel = pixel;
    let body = v.fonts.pick(&v.fonts.semibold, &v.fonts.departure);
    ui.set_default_font(body.clone().with_size(12.0));
    let shared = Arc::clone(&v.shared);
    let now = Instant::now();

    // Room: saved once typing settles, on Enter, or when the dice roll one.
    if v.room_edit.is_none() {
        v.room = Shared::text(&shared.room);
    }
    let (input, changed, enter) = bare(ui, &v.fonts, "room", &mut v.room, false);
    let typed = settled(&mut v.room_edit, changed, enter, now);
    if ui.clicked("roll") {
        (v.room, v.room_edit) = (relay_core::room_name(), None);
    }
    let save = typed || ui.clicked("roll");
    if save {
        shared.set_text(&shared.room, &v.room);
    }
    let enter_room = save && !relay_core::slug(&v.room).is_empty();
    let dice = action(ui, &v.fonts, "roll", DICE, "New room name");
    let mut rows = vec![field(&v.fonts, HASH, input, dice)];

    // Password, the same; the eye shows it.
    if v.password_edit.is_none() {
        v.password = Shared::text(&shared.password);
    }
    v.local.show_password ^= ui.clicked("pass-eye");
    let show = v.local.show_password;
    let (input, changed, enter) = bare(ui, &v.fonts, "pass", &mut v.password, !show);
    if settled(&mut v.password_edit, changed, enter, now) {
        shared.set_text(&shared.password, &v.password);
    }
    let (eye, name) = either(show, (EYE_OFF, "Hide password"), (EYE, "Show password"));
    let eye = action(ui, &v.fonts, "pass-eye", eye, name);
    rows.push(field(&v.fonts, LOCK, input, eye));

    // Off / Connect. Entering a room connects.
    let mode = v.p.norm(P::Mode);
    let mut next_mode = if enter_room { 0.5 } else { mode };
    for (i, name) in ["Off", "Connect"].into_iter().enumerate() {
        if ui.clicked(name) {
            next_mode = i as f64 / 2.0;
        }
    }
    if next_mode != mode {
        v.p.set(P::Mode, next_mode);
    }
    let connected = next_mode > 0.0;
    let picked = match (connected, shared.hosting.load(Relaxed)) {
        (false, _) => 0,
        (true, true) => 1,
        (true, false) => 2,
    };
    let segments = [("Off", 42.0), ("Connect", 56.0)].map(|(name, w)| {
        let lit = (name == "Connect") == connected;
        choice(ui, &v.fonts, name, w, lit, (FIELD, DIM)).named(name, name, "button")
    });
    let mode_switch = row(segments).gap(2.0).pad(2.0);
    let mode_switch = mode_switch.radius(v.fonts.corner()).fill(FIELD);

    let peers = shared.peers.load(Relaxed);
    // Internet bitrate over its live ceiling. Join controls return audio.
    let quality = if picked == 0 {
        spacer()
    } else {
        let cap = [510, 192, 128, 64][v.p.cycle(ui, P::Quality).min(3)];
        let rate = format!("{}/", shared.bitrate.load(Relaxed) / 1000);
        let label = format!(
            "{}{cap}k",
            either(shared.net() == Net::Internet, rate, String::new())
        );
        let name = either(picked == 2, "Return audio", "Internet");
        let ink = either(ui.hovered(P::Quality.id()), TEXT, DIM);
        let name = format!("{name} quality ceiling");
        mono(&v.fonts, label, 9.0, ink).named(P::Quality.id(), name, "button")
    };

    let tail = if picked == 1 {
        let slug = relay_core::slug(&v.room);
        let url = format!("https://{}/{slug}", relay_core::SITE);
        if ui.clicked("copy") {
            ui.set_clipboard(url.clone());
            v.local.copied = true;
        }
        let copy = action(
            ui,
            &v.fonts,
            "copy",
            either(v.local.copied, CHECK, COPY),
            "Copy link",
        );
        if ui.clicked("link") {
            open_url(&url);
        }
        let hot = either(ui.hovered("link"), LIME, TEXT);
        let link = if pixel {
            let label = text("OPEN LISTEN PAGE").font(v.fonts.silkscreen.clone());
            row([label.text_size(9.0).fill(hot)])
        } else {
            let site = text(format!("{}/", relay_core::SITE)).text_size(11.0);
            row([site.fill(DIM), text(slug).text_size(11.0).fill(hot)])
        };
        let link = link.align(Align::Center);
        let link = link.named("link", "Open the listen page", "button");
        rows.push(field(&v.fonts, LINK, link, copy));

        // The LAN address rides in the status line, hidden until asked.
        v.local.show_address ^= ui.clicked("lan");
        let hide = |c: char| either(c.is_ascii_hexdigit() && !v.local.show_address, '•', c);
        let address: String = Shared::text(&shared.address).chars().map(hide).collect();
        let address = mono(&v.fonts, address, 9.0, either(ui.hovered("lan"), TEXT, DIM));
        let lan = row([icon(&v.fonts, WIFI, DIM, STATUS_H), address]).align(Align::Center);
        let lan = lan.named("lan", "LAN address", "button");
        row([quality, lan]).gap(8.0).align(Align::Center)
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
        (v.local.about, v.local.mic_panel) = (!v.local.about, false);
    }
    v.local.live = lit == LIME;
    let sources = shared.talkers.lock().unwrap().len();
    let talk = if picked == 1 {
        if ui.clicked("mics") {
            (v.local.mic_panel, v.local.about) = (!v.local.mic_panel, false);
        }
        let speaker = icon(
            &v.fonts,
            SPEAKER,
            either(sources > 0 || v.local.mic_panel, LIME, DIM),
            STATUS_H,
        );
        let count = text(either(sources > 0, sources.to_string(), String::new()));
        let el = row([speaker, count.text_size(10.0).fill(TEXT)]).gap(2.0);
        el.align(Align::Center)
            .h(H)
            .named("mics", "Audio source levels", "button")
    } else {
        spacer().w(0.0).grow(0.0)
    };
    let wordmark = text("RELAY").font(v.fonts.pick(&v.fonts.bold, &v.fonts.silkscreen).clone());
    let wordmark = wordmark.text_size(v.fonts.pick(14.0, 12.0)).fill(TEXT);
    let mark = canvas(mark(v.born.elapsed().as_secs_f32(), v.local.live, pixel)).size(18.0, 18.0);
    let brand = row([mark, wordmark]).gap(5.0).align(Align::Center);
    let brand = brand.named("about", "RELAY changelog and settings", "button");

    let body = if v.local.about {
        let standard_ui = &v.params.standard_ui;
        about(ui, standard_ui, &v.fonts, &mut v.local.note_scroll)
    } else if picked == 1 && v.local.mic_panel {
        microphones(ui, v)
    } else {
        let status = row([
            block(6.0, 6.0).radius(3.0).fill(lit).id("status-dot"),
            text(status).text_size(10.5).fill(TEXT).id("status-text"),
            spacer(),
            tail,
        ]);
        let status = status.gap(6.0).align(Align::Center);
        let status = status.min_h(STATUS_H).id("status-row");
        col([col(rows).gap(4.0).align(Align::Stretch), status])
            .gap(6.0)
            .align(Align::Stretch)
            .justify(Justify::SpaceBetween)
            .basis(0.0)
            .grow(1.0)
    };
    let top = row([brand, spacer(), talk, mode_switch]).gap(6.0);
    let top = top.align(Align::Center).h(H);
    let left = col([top, body]).gap(6.0).align(Align::Stretch).min_w(0.0);
    let meters = meters(ui, v);
    v.local.copied &= picked == 1;
    row([left.basis(0.0).grow(1.0).clip(), meters])
        .gap(12.0)
        .pad(10.0)
        .align(Align::Stretch)
        .fill(BG)
        .w(Len::Fill)
        .h(Len::Fill)
}

/// A fader's grip, `ink` on a dark outline.
fn handle(ink: Color) -> El {
    row([block(0.0, 3.0).grow(1.0).radius(1.5).fill(ink)])
        .pad(1.0)
        .align(Align::Stretch)
        .radius(2.5)
        .fill(BG)
}

/// One meter rail; a muted one goes grey.
fn level(b: Ballistics, muted: bool) -> El {
    let ramp = RAMP.map(|(at, c)| (at, if muted { DIM } else { c }));
    rail(b, &ramp, WELL, if muted { DIM } else { TEXT })
}

/// An L/R rail pair, `PAIR` wide.
fn pair(l: Ballistics, r: Ballistics, muted: bool) -> El {
    row([level(l, muted), level(r, muted)])
        .gap(1.0)
        .align(Align::Stretch)
        .w(PAIR)
        .h(Len::Pct(100.0))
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
    let wheel = ui.wheel_over("microphones");
    let delta = if wheel.y.abs() > wheel.x.abs() {
        wheel.y
    } else {
        wheel.x
    };
    let scroll = &mut v.local.mic_scroll;
    *scroll = if delta > 0.0 {
        scroll.saturating_add(1)
    } else {
        *scroll
    };
    *scroll = if delta < 0.0 {
        scroll.saturating_sub(1)
    } else {
        *scroll
    };
    *scroll = (*scroll).min(talkers.len().saturating_sub(visible));

    let mut strips = Vec::new();
    for t in talkers.iter_mut().skip(v.local.mic_scroll).take(visible) {
        let id = format!("mic-{}", t.id);
        let label = either(
            t.name.is_empty(),
            format!("Listener {}", t.slot),
            t.name.clone(),
        );
        let extent = ui.rect(id.as_str()).map_or(40.0, |r| r.h).max(1.0);
        let span = GAIN.1 - GAIN.0;
        let mut gain = t.gain_db;
        // A press jumps to the pointer; a drag moves from there.
        if ui.edit(id.as_str()) == Some(Edit::Begin)
            && let Some(p) = ui.local_pos(id.as_str())
        {
            gain = GAIN.0 + (1.0 - p.y / extent).clamp(0.0, 1.0) * span;
        }
        gain = (gain - ui.drag_delta_px(id.as_str()).y / extent * span).clamp(GAIN.0, GAIN.1);
        if ui.double_clicked(id.as_str()) {
            gain = 0.0;
        }
        t.gain_db = gain;

        let mute_id = format!("mute-{}", t.id);
        t.muted ^= ui.clicked(mute_id.as_str());
        let fresh = [Ballistics::new(FLOOR); 2];
        let meter = v.mic_rails.entry(t.id.clone()).or_insert(fresh);
        for (rail, peak) in meter.iter_mut().zip(std::mem::take(&mut t.peak)) {
            rail.feed(peak, now, dt);
        }
        let grip = handle(match (t.muted, gain > 0.0) {
            (true, _) => DIM,
            (false, true) => RED,
            (false, false) => TEXT,
        });
        let (l, r) = (meter[0], meter[1]);
        let rails = either(t.stereo, pair(l, r, t.muted), level(l, t.muted).w(PAIR));
        let zero = at(
            1.0 / 3.0,
            block(PAIR, 1.0).fill(either(t.muted, DIM, YELLOW)),
        );
        let grip = at(1.0 - (gain - GAIN.0) / span, grip);
        let meter = stack([rails, zero, grip]).w(PAIR).h(Len::Pct(100.0));
        let meter = meter.named(id, format!("{label} source gain, dB"), "slider");

        let icon = match (t.plugin, t.muted) {
            (false, false) => MIC,
            (false, true) => MIC_OFF,
            (true, false) => SPEAKER,
            (true, true) => SPEAKER_OFF,
        };
        let (ink, well, verb) = either(t.muted, (RED, HOT, "Unmute"), (LIME, WELL, "Mute"));
        let mute = self::icon(&v.fonts, icon, ink, NAME_RAIL).fill(well);
        let mute = mute.named(mute_id, format!("{verb} {label}"), "button");
        let name = vertical_name(&v.fonts, &label, either(t.muted, DIM, TEXT));
        let label_rail = col([mute, name]).align(Align::Stretch);
        let label_rail = label_rail.gap(4.0).w(NAME_RAIL);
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
        let hint = text("Audio sources appear when peers connect.");
        hint.text_size(10.5).fill(DIM).grow(1.0)
    } else {
        row(strips).gap(4.0).align(Align::Stretch).grow(1.0)
    };
    body.basis(0.0).id("microphones")
}

/// A source's name read bottom to top, shrunk then cut to fit its rail.
fn vertical_name(fonts: &Fonts, label: &str, ink: Color) -> El {
    let (font, label) = (fonts.departure.clone(), label.to_owned());
    canvas_sized(move |r: Rect| {
        let (mut shown, mut size) = (label.clone(), 9.0);
        loop {
            let cut = shown.len() < label.len();
            let text = either(cut, format!("{shown}…"), shown.clone());
            if let Some((path, b)) = outline(&font, &text, size)
                && b.w <= r.h - 8.0
                && b.h <= r.w - 4.0
            {
                // Turned a quarter anticlockwise: (x, y) -> (y, -x).
                let (tx, ty) = (r.x + (r.w - b.h) / 2.0 - b.y, r.y + r.h - 4.0 + b.x);
                let path = path.map_points(|p| Point::new(p.y + tx, -p.x + ty));
                return vec![Draw::fill(path, solid(ink))];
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
        let raw = v.p.bridge().read_meter(idx);
        // A one-shot bridge push counts once, so it decays to 0 Hz.
        let seen = std::mem::replace(&mut v.last_bridge_meters[idx], raw.to_bits());
        tap[idx].max(either(seen != raw.to_bits(), raw, 0.0))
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
    let muted = [v.p.on(P::MuteInput), v.p.on(P::MuteOutput)];
    let [max_in, max_out] = [("IN", 0), ("OUT", 1)].map(|(label, i)| {
        let peak = v.max[i];
        let ink = match (muted[i], peak >= 1.0) {
            (true, _) => DIM,
            (false, true) => RED,
            (false, false) => TEXT,
        };
        let value = mono(&v.fonts, format!("{:.1}", db(peak)), 9.0, ink);
        let value = either(peak < 1e-5, minus_infinity(&v.fonts, ink), value);
        let label = text(label).text_size(8.0).fill(DIM);
        col([label, value]).align(Align::Center).w(PAIR)
    });
    let readouts = row([max_in, spacer().w(SCALE).grow(0.0), max_out]);
    let readouts = readouts.named("peaks", "Reset peaks", "button");

    let [il, ir, ol, or] = v.rails;
    let input = fader(ui, v, P::Input, pair(il, ir, muted[0]), muted[0]);
    let output = fader(ui, v, P::Output, pair(ol, or, muted[1]), muted[1]);
    let marks = [(0, 6.0), (-6, 6.0), (-12, 12.0), (-24, 24.0), (-48, 12.0)];
    let scale = col(marks.map(|(d, span)| {
        let mark = text(d.to_string()).text_size(7.5).fill(DIM);
        col([mark]).align(Align::Center).basis(0.0).grow(span)
    }));
    let scale = scale.align(Align::Stretch).w(SCALE);

    let input_mute = toggle(ui, v, P::MuteInput, "MUTE", PAIR, RED);
    let thru = toggle(ui, v, P::Passthrough, "THRU", SCALE, LIME);
    let output_mute = toggle(ui, v, P::MuteOutput, "MUTE", PAIR, RED);
    let faders = row([input, scale, output]).align(Align::Stretch);
    col([
        readouts,
        faders.basis(0.0).grow(1.0),
        row([input_mute, thru, output_mute]),
    ])
    .gap(4.0)
    .align(Align::Stretch)
    .w(PAIR * 2.0 + SCALE)
    .h(Len::Pct(100.0))
    .id("meters")
}

/// A bool param's switch. Mutes light red as a fill; THRU lights its label.
fn toggle(ui: &mut Ui, v: &mut Relay, p: P, label: &str, w: f32, lit: Color) -> El {
    let on = v.p.toggle(ui, p);
    let filled = on && lit == RED;
    let ink = match (on, filled) {
        (_, true) => BG,
        (true, false) => lit,
        (false, _) => DIM,
    };
    row([text(label).text_size(7.0).fill(ink)])
        .center()
        .size(w, 16.0)
        .fill(either(filled, RED, FIELD))
        .stroke(either(filled, RED, DIM.with_alpha(0.38)), 1.0)
        .named(p.id(), v.p.name(p), "switch")
}

/// A gain fader over a meter pair: drag anywhere on it, double-click for
/// its default. One host gesture spans the press to the release.
fn fader(ui: &mut Ui, v: &mut Relay, p: P, meter: El, muted: bool) -> El {
    let value = v.p.drag(ui, p);
    let grip = handle(either(muted, DIM, TEXT)).id(format!("{p:?}-handle"));
    let fader = stack([meter, at(1.0 - value as f32, grip.pass_through())]).w(PAIR);
    fader.named(p.id(), v.p.name(p), "slider")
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
    let lemniscate = Draw::stroke(Path::polyline(&curve), solid(ink), stroke(1.1));
    let lemniscate = canvas(vec![lemniscate]).size(10.0, 11.0);
    row([mono(fonts, "\u{2212}", 9.0, ink), lemniscate]).align(Align::Center)
}

/// The RELAY mark, a dot sending two chevrons. While live the chevrons
/// ripple out of the dot on a damped spring, one after the other.
fn mark(t: f32, live: bool, pixel: bool) -> Vec<Draw> {
    let ink = either(live, LIME, TEXT);
    let snap = |v: f32| either(pixel, v.round(), v);
    let kick = |delay: f32| {
        let s = (t % 1.8 - delay).max(0.0);
        either(live, (-5.0 * s).exp() * (11.0 * s).sin(), 0.0)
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
        let chevron = Draw::stroke(Path::polyline(&chevron), solid(fade), stroke(2.3));
        shapes.push(chevron);
    }
    shapes
}

/// Changelog and the editor's saved appearance preference.
fn about(ui: &mut Ui, standard_ui: &RwLock<bool>, fonts: &Fonts, scroll: &mut usize) -> El {
    const CHANGELOG: &str = include_str!("../../CHANGELOG.md");
    const FULL: &str = "https://github.com/Matari-Audio/relay/blob/main/CHANGELOG.md";
    let latest = CHANGELOG.split("\n## ").nth(1).unwrap_or_default();
    let lines: Vec<&str> = latest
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
    let notes = lines.iter().enumerate().skip(*scroll).map(|(i, l)| {
        let note = text(format!("·  {l}")).text_size(10.0).fill(DIM);
        note.id(format!("note-{i}"))
    });
    if ui.clicked("changelog") {
        open_url(FULL);
    }
    let standard = *standard_ui.read().unwrap();
    let appearance = [("Pixel", 52.0, false), ("Standard", 70.0, true)].map(|(name, w, style)| {
        if ui.clicked(name) {
            *standard_ui.write().unwrap() = style;
        }
        let pill = choice(ui, fonts, name, w, style == standard, (BG, TEXT));
        pill.named(name, format!("{name} appearance"), "button")
    });
    let [pixel_choice, standard_choice] = appearance;
    let link_ink = either(ui.hovered("changelog"), LIME, TEXT);
    let version = text(format!("Version {}", env!("CARGO_PKG_VERSION"))).text_size(11.0);
    let choices = row([
        text("Appearance").text_size(10.0).fill(DIM),
        spacer(),
        pixel_choice,
        standard_choice,
    ]);
    // Scrolls when the notes outgrow the window; the link stays below.
    let notes = col(notes).gap(2.0).align(Align::Start).id("notes");
    let full = text("Full changelog").text_size(10.0).fill(link_ink);
    col([
        version.fill(TEXT),
        choices.gap(3.0).align(Align::Center),
        notes.basis(0.0).grow(1.0).clip(),
        full.named("changelog", "Open the full changelog", "link"),
    ])
    .gap(6.0)
    .align(Align::Stretch)
    .pad(8.0)
    .radius(fonts.corner())
    .fill(FIELD)
    .basis(0.0)
    .grow(1.0)
}

/// The moose editor: one editor thread per open window. The bridge and the
/// link thread wake it.
pub fn editor(params: Arc<RelayParams>) -> Box<dyn Editor> {
    let (shared, bridge) = (Arc::clone(&params.link.0), params.link.2.clone());
    let view = move |ctx| Relay::new(Arc::clone(&params), Some(ctx));
    let editor = PluginEditor::new("RELAY", SIZE, MIN_SIZE, view).on_wake(move |wake| {
        match &wake {
            Some(wake) => bridge.attach_wake(wake.clone()),
            None => bridge.cancel_active_edits(),
        }
        let hook = wake.map(|w| Box::new(move || w.wake()) as Box<dyn Fn() + Send + Sync>);
        *shared.ui_wake.lock().unwrap_or_else(|e| e.into_inner()) = hook;
    });
    Box::new(editor)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;
    use moose_morf::testing::{Harness, assert_editor_contract, assert_wakes, near};
    use moose_morf::{MorfEditor, ParentWindow};
    use moose_params::Params as _;
    use morf::host::View as _;
    use morf::prelude::{Input, Key, Vec2};

    fn params() -> Arc<RelayParams> {
        Arc::new(RelayParams::default())
    }

    fn open(size: (u32, u32)) -> Harness<Relay> {
        Harness::new(Relay::new(params(), None), size)
    }

    /// Ages every meter past its hold, as if five seconds went by.
    fn age(v: &mut Relay) {
        v.last -= Duration::from_secs(5);
        for rail in &mut v.rails {
            rail.held -= Duration::from_secs(5);
        }
    }

    /// Axiom: at every size the host may give (the minimum up to the
    /// default and twice it), every named part lies inside the window and
    /// the status line and meters do not overlap.
    #[test]
    fn layout_fits_from_minimum_to_large() {
        for size in [MIN_SIZE, SIZE, (SIZE.0 * 2, SIZE.1 * 2)] {
            let h = open(size);
            let parts = "about room pass Off Connect status-row meters peaks Input Output";
            h.assert_inside(&parts.split(' ').collect::<Vec<_>>());
            for p in [P::Input, P::Output] {
                let (fader, handle) = (h.rect(&p.id()), h.rect(&format!("{p:?}-handle")));
                let spans = (handle.w - fader.w).abs() < 0.5 && handle.h > 0.0;
                assert!(spans, "{p:?} handle spans its fader at {size:?}");
                // 0 dB sits a third of the way down a -24..+12 dB fader.
                let at = (handle.y - fader.y) / (fader.h - handle.h);
                let want = GAIN.1 / (GAIN.1 - GAIN.0);
                assert!(
                    (at - want).abs() < 0.02,
                    "{p:?} handle at 0 dB at {size:?}: {at}"
                );
            }
            let (status, meters) = (h.rect("status-row"), h.rect("meters"));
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
        let mut h = open(SIZE);
        assert!(!h.view.wants_frame(), "fresh editor idles");
        h.view.changed();
        assert!(
            !h.view.changed(),
            "a second look at unchanged state reports no change"
        );
        h.view.shared.peaks.push([0.0, 0.0, 0.5, 0.0]);
        assert!(h.view.changed(), "a peak is a change");
        h.frame(Input::default());
        assert!(h.view.wants_frame(), "the rail falls");
        age(&mut h.view);
        for _ in 0..40 {
            h.view.last -= Duration::from_millis(100);
            h.frame(Input::default());
        }
        assert!(
            !h.view.wants_frame(),
            "the rail reaches the floor and the editor idles"
        );
    }

    #[test]
    fn settled_editor_wakes_once_for_link_and_style_changes() {
        let p = params();
        let shared = Arc::clone(&p.link.0);
        let mut v = Relay::new(Arc::clone(&p), None);
        let mut once = |change: &dyn Fn()| {
            change();
            assert!(v.changed());
            assert!(!v.changed());
        };
        once(&|| ());
        for field in [
            &shared.config,
            &shared.peers,
            &shared.rate,
            &shared.latency,
            &shared.bitrate,
        ] {
            once(&|| _ = field.fetch_add(1, Relaxed));
        }
        once(&|| shared.set_net(Net::Waiting));
        once(&|| *shared.address.lock().unwrap() = "127.0.0.1:17493".into());
        once(&|| *p.standard_ui.write().unwrap() = true);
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
        let mut h = open(SIZE);
        for p in [P::Input, P::Output] {
            let r = h.rect(&format!("{p:?}-handle"));
            let at = Vec2::new(r.x + r.w / 2.0, r.y + r.h / 2.0);
            h.press_at(at);
            assert!(
                h.ui.active(p.id()),
                "{p:?} is active after a press on its handle"
            );
            h.release_at(at);
        }
    }

    /// Axiom: a paste longer than the cap stores at most the cap.
    #[test]
    fn long_paste_is_capped() {
        let mut h = open(SIZE);
        h.view.shared.set_text(&h.view.shared.room, "");
        h.click("room");
        h.paste(&"x".repeat(FIELD_MAX_CHARS * 4));
        assert_eq!(h.view.room.chars().count(), FIELD_MAX_CHARS);
    }

    /// Axiom: the eye toggles the password between dots and text.
    #[test]
    fn eye_reveals_password() {
        let mut h = open(SIZE);
        h.view.shared.set_text(&h.view.shared.password, "hunter2");
        h.frame(Input::default());
        let secret = |h: &mut Harness<Relay>| h.ui.local::<TextInputState>("pass").secret;
        assert!(secret(&mut h), "hidden at first");
        h.click("pass-eye");
        h.frame(Input::default());
        assert!(!secret(&mut h), "shown after the eye");
    }

    /// Axiom: typed text reaches the room field and is saved once Enter is
    /// pressed.
    #[test]
    fn typing_and_enter_save_the_room() {
        let mut h = open(SIZE);
        h.view.shared.set_text(&h.view.shared.room, "");
        h.click("room");
        h.type_text("jam");
        assert_eq!(h.view.room, "jam");
        h.key(Key::Enter);
        assert_eq!(Shared::text(&h.view.shared.room), "jam");
        assert!(h.view.room_edit.is_none());
    }

    /// Renders both styles and checks the background matches the palette.
    #[test]
    fn snapshot_renders() {
        for standard in [false, true] {
            let p = params();
            *p.standard_ui.write().unwrap() = standard;
            let mut h = Harness::new(Relay::new(p, None), SIZE);
            h.view.shared.peaks.push([0.7, 0.0, 0.0, 0.2]);
            let px = h.frame(Input::default());
            assert!(
                near(&px[..4], &BG.to_srgb_rgba8(), 2),
                "corner is BG: {:?}",
                &px[..4]
            );
        }
    }

    /// End-to-end headless + live Vulkan `MorfEditor` for RELAY at 1x and
    /// 2x: the editor contract (fills the physical framebuffer, submits real
    /// GPU frames, holds 0 Hz idle), then one wake and back to idle for each
    /// of: a `TypedBridge` param, a host param edit epoch, a meter peak
    /// (frames until the rail falls), and a link state change.
    #[test]
    fn morf_editor_headless_hidpi_idle_wake_and_gpu_submit() {
        for (logical, scale) in [(SIZE, 1.0_f64), (MIN_SIZE, 2.0_f64), (SIZE, 2.0_f64)] {
            let p = params();
            p.link.0.set_text(&p.link.0.room, "quiet-dusty-papaya");
            p.link.0.set_text(&p.link.0.password, "hunter2");
            let view = Relay::new(Arc::clone(&p), None);
            let bridge = view.bridge().clone();
            let (w, h) = logical;
            let mut ed = MorfEditor::open(ParentWindow::Headless, w, h, scale, "RELAY", view)
                .expect("MorfEditor::open succeeds");
            ed.attach_typed_bridge(&bridge);
            let wake = ed.wake_handle();
            *p.link.0.ui_wake.lock().unwrap() = Some(Box::new(move || wake.wake()));
            let at = format!("logical={logical:?} scale={scale}");

            assert_editor_contract(&mut ed, logical, scale, BG.to_srgb_rgba8());
            assert_eq!(ed.check_size_constraint(100, 50), MIN_SIZE);
            assert_wakes(&mut ed, "a TypedBridge param", || {
                bridge.set_from_host(P::Output, 0.25);
            });
            p.set_normalized(P::Input.into(), 0.75);
            assert!(
                ed.tick(1.0 / 60.0).unwrap(),
                "{at}: a host param edit renders"
            );
            assert!(!ed.tick(1.0 / 60.0).unwrap(), "{at}: then the editor idles");

            bridge.push_meter(Peak::OutL as usize, 0.75);
            assert!(
                ed.window_mut().wait_events_timeout(Some(0)),
                "{at}: a meter wakes"
            );
            assert!(ed.tick(1.0 / 60.0).unwrap(), "{at}: a meter peak renders");
            assert!(
                ed.driver().wants_frame(),
                "{at}: a falling meter keeps requesting frames"
            );
            age(ed.driver_mut().view_mut());
            for _ in 0..40 {
                ed.driver_mut().view_mut().last -= Duration::from_millis(100);
                let _ = ed.tick(1.0 / 60.0).expect("decay tick");
            }
            assert!(
                !ed.driver().wants_frame(),
                "{at}: settled meters stop requesting frames"
            );
            assert!(
                !ed.tick(1.0 / 60.0).unwrap(),
                "{at}: and the editor idles at 0 Hz"
            );

            assert_wakes(&mut ed, "a link state change", || {
                p.link.0.set_net(Net::Waiting)
            });
            ed.run(&AtomicBool::new(true))
                .expect("run exits cleanly when stop is set");
            *p.link.0.ui_wake.lock().unwrap() = None;
            ed.close();
        }
    }
}
