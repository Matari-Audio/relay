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
use moose_morf::kit::{append_plugin_utm, open_url};
use moose_morf::{Params, PluginEditor};
use morf::prelude::{Align, El, HostBounds, Justify, Len, ResizePolicy, Ui, col, row, spacer};
use morf_kit::{
    Bind, Face, Ranged, Tokens, Tone, Type, activated, dot, flip, ink_text, label, panel,
    vertical_label,
};
use morf_kit_controls::{FaderStyle, Variant, button, fader, icon_button, segmented, stepped};
use morf_kit_data::{Ballistics, db_scale, meter, peak_readout, stereo, stereo_w};
use morf_kit_entry::{EntryOpts, entry, field};
use relay_core::{Net, Peak, Shared};
use relay_design::Design;
use relay_design::icon::{
    CHECK, COPY, DICE, EYE, EYE_OFF, HASH, LINK, LOCK, MIC, MIC_OFF, SPEAKER, SPEAKER_OFF, THRU,
    WIFI,
};
pub(crate) use relay_design::{DESIGN_SIZE, MAX_SIZE, MIN_SIZE, SIZE};

use crate::{P, RelayParams};

pub(crate) const HOST_BOUNDS: HostBounds = HostBounds::new(DESIGN_SIZE, MIN_SIZE)
    .with_max(MAX_SIZE)
    .with_policy(ResizePolicy::Proportional);

/// Meter floor, dB.
const FLOOR: f32 = -60.0;
/// Return-source gain range, dB, as the faders' params declare it.
const GAIN: (f32, f32) = (-24.0, 12.0);
/// How long a typed room or password waits before it is saved.
const SETTLE: Duration = Duration::from_millis(300);
/// Room names and passwords are short; the cap also bounds what a bad paste can store.
const FIELD_MAX_CHARS: usize = 64;
/// dB marks down the scale between the meters.
const MARKS: [i32; 5] = [0, -6, -12, -24, -48];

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
    copied: Option<Instant>,
    /// The status is live: the mark ripples.
    live: bool,
    mic_scroll: usize,
}

/// The editor's view: host state it reads plus what only it remembers.
pub(crate) struct Relay {
    params: Arc<RelayParams>,
    shared: Arc<Shared>,
    p: Params<P>,
    design: Design,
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
    #[cfg(test)]
    changelog_override: Option<String>,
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
            design: Design::load(),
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
            #[cfg(test)]
            changelog_override: None,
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
            || self.local.copied.is_some()
            || rails.any(Ballistics::animating)
    }

    fn cancel(&mut self, _ui: &mut Ui) {
        self.p.cancel();
    }

    fn host_bounds(&self) -> Option<HostBounds> {
        Some(HOST_BOUNDS)
    }
}

/// `yes` when `c`, else `no`.
fn either<T>(c: bool, yes: T, no: T) -> T {
    if c { yes } else { no }
}

/// A one-line entry without its own chrome, to sit in a [`field`]; a `secret` one shows dots.
/// Returns it, whether it changed and whether Enter was pressed.
fn bare(ui: &mut Ui, t: &Tokens, id: &str, value: &mut String, secret: bool) -> (El, bool, bool) {
    // State saved before the cap existed can hold pasted binary junk; clean it once on load.
    let clean = |c: &char| !c.is_control() && *c != '\u{FFFD}';
    if value.chars().count() > FIELD_MAX_CHARS || !value.chars().all(|c| clean(&c)) {
        *value = value.chars().filter(clean).take(FIELD_MAX_CHARS).collect();
    }
    let opts = EntryOpts {
        secret,
        max_len: Some(FIELD_MAX_CHARS),
        face: either(secret, Face::Body, Face::Mono),
        ty: Type::Caption,
        bare: true,
        ..EntryOpts::default()
    };
    let r = entry(ui, t, id, value, &opts);
    (r.el, r.changed, r.submitted)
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

fn build(ui: &mut Ui, v: &mut Relay) -> El {
    let pixel = !*v.params.standard_ui.read().unwrap();
    let design = v.design.clone();
    let t = design.get(pixel);
    if let Some(font) = relay_design::default_font(t) {
        ui.set_default_font(font);
    }
    let shared = Arc::clone(&v.shared);
    let now = Instant::now();

    // Room: saved once typing settles, on Enter, or when the dice roll one.
    if v.room_edit.is_none() {
        v.room = Shared::text(&shared.room);
    }
    let (input, changed, enter) = bare(ui, t, "room", &mut v.room, false);
    let typed = settled(&mut v.room_edit, changed, enter, now);
    let dice = icon_button(ui, t, "roll", DICE, "New room name");
    if dice.clicked() {
        (v.room, v.room_edit) = (relay_core::room_name(), None);
    }
    let save = typed || dice.clicked();
    if save {
        shared.set_text(&shared.room, &v.room);
    }
    let enter_room = save && !relay_core::slug(&v.room).is_empty();
    let mut rows = vec![field(t, HASH, input, dice.el())];

    // Password, the same; the eye shows it.
    if v.password_edit.is_none() {
        v.password = Shared::text(&shared.password);
    }
    v.local.show_password ^= activated(ui, "pass-eye");
    let show = v.local.show_password;
    let (input, changed, enter) = bare(ui, t, "pass", &mut v.password, !show);
    if settled(&mut v.password_edit, changed, enter, now) {
        shared.set_text(&shared.password, &v.password);
    }
    let (eye, name) = either(show, (EYE_OFF, "Hide password"), (EYE, "Show password"));
    rows.push(field(
        t,
        LOCK,
        input,
        icon_button(ui, t, "pass-eye", eye, name).el(),
    ));

    // Off / Connect. Entering a room connects.
    let mode = v.p.norm(P::Mode);
    let mut sel = usize::from(enter_room || mode > 0.0);
    let mode_switch = segmented(ui, t, "mode", &mut sel, &["Off", "Connect"]);
    let next_mode = if sel == usize::from(mode > 0.0) {
        mode
    } else {
        sel as f64 / 2.0
    };
    if next_mode != mode {
        v.p.set(P::Mode, next_mode);
    }
    let connected = next_mode > 0.0;
    let picked = match (connected, shared.hosting.load(Relaxed)) {
        (false, _) => 0,
        (true, true) => 1,
        (true, false) => 2,
    };

    let peers = shared.peers.load(Relaxed);
    // Internet bitrate over its live ceiling. Join controls return audio.
    let quality = if picked == 0 {
        spacer()
    } else {
        let rate = either(
            shared.net() == Net::Internet,
            format!("{}/", shared.bitrate.load(Relaxed) / 1000),
            String::new(),
        );
        let labels = [510, 192, 128, 64].map(|cap| format!("{rate}{cap}k"));
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        stepped(ui, t, &mut v.p.bind(P::Quality), &labels)
            .face(Face::Mono)
            .ty(Type::Micro)
            .inline()
            .el()
    };

    let tail = if picked == 1 {
        let slug = relay_core::slug(&v.room);
        let url = format!("https://{}/{slug}", relay_core::SITE);
        if v.local
            .copied
            .is_some_and(|at| now.duration_since(at) >= Duration::from_millis(1500))
        {
            v.local.copied = None;
        }
        if activated(ui, "copy") {
            ui.set_clipboard(url.clone());
            v.local.copied = Some(now);
        }
        let copy = icon_button(
            ui,
            t,
            "copy",
            either(v.local.copied.is_some(), CHECK, COPY),
            "Copy link",
        );
        let link = button(ui, t, "link", "Open the listen page")
            .variant(Variant::Ghost)
            .tone(Tone::Accent)
            .inline();
        if link.clicked() {
            let attributed = append_plugin_utm(
                &url,
                "relay",
                "listen_page",
                env!("CARGO_PKG_VERSION"),
                "free",
            );
            open_url(&attributed);
        }
        let ink = link.ink();
        let text = if pixel {
            ink_text(t, "OPEN LISTEN PAGE", Type::Micro, Face::Head, ink)
        } else {
            row([
                ink_text(
                    t,
                    format!("{}/", relay_core::SITE),
                    Type::Caption,
                    Face::Body,
                    t.tone(Tone::Dim),
                ),
                ink_text(t, slug, Type::Caption, Face::Body, ink),
            ])
        };
        let link_body = row([text, spacer()]).align(Align::Center).grow(1.0);
        rows.push(field(t, LINK, link.content(link_body).el(), copy.el()));

        // The LAN address rides in the status line, hidden until asked.
        v.local.show_address ^= activated(ui, "lan");
        let mask = either(pixel, '•', '·');
        let hide = |c: char| either(c.is_ascii_hexdigit() && !v.local.show_address, mask, c);
        let address: String = Shared::text(&shared.address).chars().map(hide).collect();
        let lan = button(ui, t, "lan", "LAN address")
            .icon(WIFI)
            .label(address)
            .face(Face::Mono)
            .ty(Type::Micro)
            .variant(Variant::Ghost)
            .tone(Tone::Ink)
            .inline();
        row([quality, lan.el()]).gap(t.space.s).align(Align::Center)
    } else if picked == 2 {
        let latency = if peers > 0 {
            let rate = f64::from(shared.rate.load(Relaxed).max(1));
            let ms = f64::from(shared.latency.load(Relaxed)) * 1000.0 / rate;
            label(t, format!("{ms:.1} ms"))
                .ty(Type::Micro)
                .face(Face::Mono)
                .tone(Tone::Dim)
                .el()
        } else {
            spacer()
        };
        row([quality, latency]).gap(t.space.s).align(Align::Center)
    } else {
        spacer()
    };

    let (lit, status) = match (picked, shared.net()) {
        (0, _) | (_, Net::Idle) => (Tone::Dim, "Off".to_owned()),
        (1, Net::Taken) => (Tone::Danger, "Room taken, reroll".into()),
        (_, Net::Denied) => (Tone::Danger, "Wrong password".into()),
        (_, Net::RateMismatch) => (Tone::Warning, "Sample rates differ".into()),
        (1, Net::Offline) if peers == 0 => (Tone::Warning, "LAN only".into()),
        (1, _) if peers == 0 => (Tone::Ink, "Waiting for members".into()),
        (1, _) => (Tone::Accent, format!("{peers} connected")),
        (_, Net::Lan) => (Tone::Accent, "Live · LAN".into()),
        (_, Net::Internet) => (Tone::Accent, "Live · Internet".into()),
        (_, Net::Offline) => (Tone::Warning, "Searching LAN".into()),
        _ => (Tone::Ink, "Searching".into()),
    };

    // The mark and wordmark open the about panel.
    if activated(ui, "about") {
        (v.local.about, v.local.mic_panel) = (!v.local.about, false);
    }
    v.local.live = lit == Tone::Accent;
    let sources = shared.talkers.lock().unwrap().len();
    let talk = if picked == 1 {
        if activated(ui, "mics") {
            (v.local.mic_panel, v.local.about) = (!v.local.mic_panel, false);
        }
        let lit = sources > 0 || v.local.mic_panel;
        let count = either(sources > 0, sources.to_string(), String::new());
        let mics = button(ui, t, "mics", "Audio source levels")
            .icon(SPEAKER)
            .label(count)
            .ty(Type::Caption);
        mics.variant(either(lit, Variant::Soft, Variant::Ghost))
            .tone(Tone::Accent)
            .inline()
            .el()
    } else {
        spacer().w(0.0).grow(0.0)
    };
    let mark = relay_design::mark(t, v.born.elapsed().as_secs_f32(), v.local.live, pixel);
    let wordmark = ink_text(t, "RELAY", Type::Title, Face::Brand, t.tone(Tone::Ink));
    let brand = row([mark, wordmark]).gap(t.space.xs).align(Align::Center);
    let brand = button(ui, t, "about", "RELAY changelog and settings")
        .content(brand)
        .variant(Variant::Ghost)
        .inline()
        .el();

    let body = if v.local.about {
        #[cfg(test)]
        let changelog = v
            .changelog_override
            .as_deref()
            .unwrap_or(include_str!("../../CHANGELOG.md"));
        #[cfg(not(test))]
        let changelog = include_str!("../../CHANGELOG.md");
        about(ui, t, &v.params.standard_ui, changelog)
    } else if picked == 1 && v.local.mic_panel {
        microphones(ui, t, v)
    } else {
        let status = row([
            dot(t, lit).id("status-dot"),
            label(t, status).el().id("status-text"),
            spacer(),
            tail,
        ]);
        let status = status
            .gap(t.space.s)
            .align(Align::Center)
            .min_h(t.size.line)
            .id("status-row");
        col([col(rows).gap(t.space.xxs).align(Align::Stretch), status])
            .gap(t.space.s)
            .align(Align::Stretch)
            .justify(Justify::SpaceBetween)
            .basis(0.0)
            .grow(1.0)
    };
    let top = row([brand, spacer(), talk, mode_switch.el()])
        .gap(t.space.s)
        .align(Align::Center)
        .h(t.size.control);
    let left = col([top, body])
        .gap(t.space.s)
        .align(Align::Stretch)
        .min_w(0.0);
    let meters = meters(ui, t, v);
    if picked != 1 {
        v.local.copied = None;
    }
    row([left.basis(0.0).grow(1.0).clip(), meters])
        .gap(t.space.m)
        .pad(t.space.s)
        .align(Align::Stretch)
        .fill(t.tone(Tone::Canvas))
        .w(Len::Fill)
        .h(Len::Fill)
}

/// One narrow channel per return source, mixed on the network thread.
fn microphones(ui: &mut Ui, t: &Tokens, v: &mut Relay) -> El {
    let shared = Arc::clone(&v.shared);
    let mut talkers = shared.talkers.lock().unwrap();
    let now = Instant::now();
    let dt = now.duration_since(v.last).as_secs_f32().min(0.1);
    v.mic_rails
        .retain(|id, _| talkers.iter().any(|t| &t.id == id));
    let (gap, strip_w) = (t.space.xxs, relay_design::strip_w(t));
    let panel_w = ui.rect("microphones").map_or(f32::INFINITY, |r| r.w);
    let visible = ((panel_w + gap) / (strip_w + gap)).floor().max(1.0) as usize;
    let wheel = ui.wheel_over("microphones");
    let delta = either(wheel.y.abs() > wheel.x.abs(), wheel.y, wheel.x);
    let scroll = &mut v.local.mic_scroll;
    if delta > 0.0 {
        *scroll = scroll.saturating_add(1);
    } else if delta < 0.0 {
        *scroll = scroll.saturating_sub(1);
    }
    *scroll = (*scroll).min(talkers.len().saturating_sub(visible));

    let mut strips = Vec::new();
    for tk in talkers.iter_mut().skip(v.local.mic_scroll).take(visible) {
        let name = either(
            tk.name.is_empty(),
            format!("Listener {}", tk.slot),
            tk.name.clone(),
        );
        let mute_id = format!("mute-{}", tk.id);
        tk.muted ^= activated(ui, &mute_id);
        let muted = tk.muted;
        let rails = v
            .mic_rails
            .entry(tk.id.clone())
            .or_insert([Ballistics::new(FLOOR); 2]);
        for (rail, peak) in rails.iter_mut().zip(std::mem::take(&mut tk.peak)) {
            rail.feed(peak, now, dt);
        }
        let under = either(
            tk.stereo,
            stereo(t, rails[0], rails[1], muted),
            meter(t, rails[0]).muted(muted).el().w(stereo_w(t)),
        );

        // A press jumps to the pointer and a drag moves from there; a double-click restores 0 dB.
        let mut gain = tk.gain_db;
        let mut value = Ranged::new(format!("mic-{}", tk.id), &mut gain, GAIN.0..=GAIN.1)
            .name(format!("{name} source gain, dB"))
            .default(0.0)
            .unit(" dB");
        let level = fader(ui, t, &mut value, under, true);
        tk.gain_db = gain;
        let thumb = match (muted, gain > 0.0) {
            (true, _) => Tone::Dim,
            (false, true) => Tone::Danger,
            (false, false) => Tone::Ink,
        };
        let unity = f64::from(-GAIN.0 / (GAIN.1 - GAIN.0));
        let style = FaderStyle {
            thumb,
            outline: Tone::Canvas,
            marks: vec![(unity, either(muted, Tone::Dim, Tone::Warning))],
            square: true,
            dim_above: true,
        };
        let level = level.style(style).w(stereo_w(t)).el();

        let icon = match (tk.plugin, muted) {
            (false, false) => MIC,
            (false, true) => MIC_OFF,
            (true, false) => SPEAKER,
            (true, true) => SPEAKER_OFF,
        };
        let (variant, tone, verb) = either(
            muted,
            (Variant::Solid, Tone::Danger, "Unmute"),
            (Variant::Outline, Tone::Accent, "Mute"),
        );
        let mute = icon_button(ui, t, &mute_id, icon, format!("{verb} {name}"))
            .variant(variant)
            .tone(tone)
            .inline()
            .el();
        let label_rail = col([
            mute,
            vertical_label(t, &name, Face::Mono, either(muted, Tone::Dim, Tone::Ink)),
        ]);
        let label_rail = label_rail.align(Align::Stretch).gap(gap).w(t.size.line);
        strips.push(
            row([label_rail, level])
                .gap(gap)
                .pad(gap)
                .align(Align::Stretch)
                .fill(t.tone(Tone::Field))
                .stroke(t.tone(Tone::Hairline), t.stroke.hairline),
        );
    }
    let body = if strips.is_empty() {
        label(t, "Audio sources appear when peers connect.")
            .tone(Tone::Dim)
            .el()
            .grow(1.0)
    } else {
        row(strips).gap(gap).align(Align::Stretch).grow(1.0)
    };
    body.basis(0.0).id("microphones")
}

/// IN and OUT pairs with a fader riding each, the scale between them,
/// peak readouts on top and mute controls below.
fn meters(ui: &mut Ui, t: &Tokens, v: &mut Relay) -> El {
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
    if activated(ui, "peaks") {
        v.max = [0.0; 2];
    }
    let (pair, scale) = (stereo_w(t), relay_design::scale_w(t));
    let muted = [v.p.on(P::MuteInput), v.p.on(P::MuteOutput)];
    let [max_in, max_out] = [("IN", 0), ("OUT", 1)].map(|(name, i)| {
        let peak = v.max[i];
        let tone = match (muted[i], peak >= 1.0) {
            (true, _) => Tone::Dim,
            (false, true) => Tone::Danger,
            (false, false) => Tone::Ink,
        };
        peak_readout(t, name, peak, tone).w(pair)
    });
    let readouts = row([max_in, spacer().w(scale).grow(0.0), max_out]);
    let readouts = button(ui, t, "peaks", "Reset peaks")
        .content(readouts)
        .variant(Variant::Ghost)
        .inline()
        .el();

    let [il, ir, ol, or] = v.rails;
    let unity = f64::from(-GAIN.0 / (GAIN.1 - GAIN.0));
    let style = |muted: bool| FaderStyle {
        thumb: either(muted, Tone::Dim, Tone::Ink),
        outline: Tone::Canvas,
        marks: vec![(unity, either(muted, Tone::Dim, Tone::Hairline))],
        square: true,
        dim_above: true,
    };
    let input = fader(
        ui,
        t,
        &mut v.p.bind(P::Input),
        stereo(t, il, ir, muted[0]),
        false,
    )
    .style(style(muted[0]))
    .w(pair)
    .el();
    let output = fader(
        ui,
        t,
        &mut v.p.bind(P::Output),
        stereo(t, ol, or, muted[1]),
        false,
    )
    .style(style(muted[1]))
    .w(pair)
    .el();
    let faders = row([input, db_scale(t, &MARKS, FLOOR).w(scale), output]).align(Align::Stretch);

    let input_mute = meter_icon_toggle(
        ui,
        t,
        &mut v.p.bind(P::MuteInput),
        SPEAKER_OFF,
        SPEAKER,
        Tone::Danger,
        true,
        "Mute input",
        pair,
    );
    let thru = meter_icon_toggle(
        ui,
        t,
        &mut v.p.bind(P::Passthrough),
        THRU,
        THRU,
        Tone::Accent,
        false,
        "Pass local input to output (THRU)",
        scale,
    );
    let output_mute = meter_icon_toggle(
        ui,
        t,
        &mut v.p.bind(P::MuteOutput),
        SPEAKER_OFF,
        SPEAKER,
        Tone::Danger,
        true,
        "Mute output",
        pair,
    );
    col([
        readouts,
        faders.basis(0.0).grow(1.0),
        row([input_mute, thru, output_mute]),
    ])
    .gap(t.space.xxs)
    .align(Align::Stretch)
    .w(relay_design::meters_w(t))
    .h(Len::Pct(100.0))
    .id("meters")
}

/// Compact icon toggle under a meter rail: color-coded when active, dimmed when off.
#[allow(clippy::too_many_arguments)]
fn meter_icon_toggle(
    ui: &mut Ui,
    t: &Tokens,
    v: &mut impl morf_kit::Value,
    on_glyph: char,
    off_glyph: char,
    active_tone: Tone,
    latch_fill: bool,
    name: &str,
    width: f32,
) -> El {
    let id = v.hit_id();
    let on = flip(ui, v);
    let glyph = either(on, on_glyph, off_glyph);
    let (variant, tone, border) = match (on, latch_fill) {
        (true, true) => (Variant::Solid, active_tone, active_tone),
        (true, false) => (Variant::Outline, active_tone, Tone::Hairline),
        (false, _) => (Variant::Outline, Tone::Dim, Tone::Hairline),
    };
    let el = button(ui, t, id, name)
        .icon(glyph)
        .variant(variant)
        .tone(tone)
        .inline()
        .role("switch")
        .el()
        .w(width)
        .stroke(t.tone(border), t.stroke.hairline);
    if variant == Variant::Solid {
        el
    } else {
        el.fill(t.tone(Tone::Field))
    }
}

/// Changelog and the editor's saved appearance preference.
fn about(ui: &mut Ui, t: &Tokens, standard_ui: &RwLock<bool>, changelog: &str) -> El {
    const FULL: &str = "https://github.com/Matari-Audio/relay/blob/main/CHANGELOG.md";
    let lines: Vec<String> = morf_kit_shell::about::parse_changelog(changelog)
        .into_iter()
        .next()
        .map(|r| r.lines)
        .unwrap_or_default();
    let notes = lines.iter().enumerate().map(|(i, l)| {
        label(t, format!("·  {l}"))
            .ty(Type::Caption)
            .tone(Tone::Dim)
            .el()
            .wrap_text()
            .w(Len::Pct(100.0))
            .min_w(0.0)
            .id(format!("note-{i}"))
    });
    let full = button(ui, t, "changelog", "Open the full changelog")
        .label("Full changelog")
        .variant(Variant::Ghost)
        .tone(Tone::Accent)
        .ty(Type::Caption)
        .inline()
        .role("link");
    if full.clicked() {
        open_url(FULL);
    }
    let mut style = usize::from(*standard_ui.read().unwrap());
    let appearance =
        segmented(ui, t, "style", &mut style, &["Pixel", "Standard"]).idle(Tone::Canvas, Tone::Ink);
    if appearance.changed() {
        *standard_ui.write().unwrap() = style == 1;
    }
    let version = label(t, format!("Version {}", env!("CARGO_PKG_VERSION"))).el();
    let choices = row([
        label(t, "Appearance")
            .ty(Type::Caption)
            .tone(Tone::Dim)
            .el(),
        spacer(),
        appearance.el(),
    ]);
    // Scrolls smoothly by pixels when wrapped notes outgrow the viewport; the link stays below.
    // Right padding clears the overlay scrollbar gutter so wrapped lines never collide with it.
    let notes = col(notes)
        .gap(t.space.hair)
        .pad((0.0, t.space.m, 0.0, 0.0))
        .align(Align::Stretch)
        .scroll_y()
        .id("notes")
        .min_w(0.0)
        .min_h(0.0)
        .basis(0.0)
        .grow(1.0);
    panel(
        t,
        Tone::Field,
        [
            version,
            choices.gap(t.space.xxs).align(Align::Center),
            notes,
            full.el(),
        ],
    )
    .min_w(0.0)
    .min_h(0.0)
    .basis(0.0)
    .grow(1.0)
}

/// The moose editor: one editor thread per open window. MOOSE 7.1's host
/// `set_editor_waker`, the audio meter bridge, and the link thread all wake it.
pub fn editor(params: Arc<RelayParams>) -> Box<dyn Editor> {
    let initial_size = params.saved_editor_size();
    let save_params = Arc::clone(&params);
    let (shared, bridge) = (Arc::clone(&params.link.0), params.link.2.clone());
    let wake_slot: Arc<std::sync::Mutex<Option<moose_morf::WakeHandle>>> = Arc::default();
    let ctx_slot: Arc<std::sync::Mutex<Option<PluginContext>>> = Arc::default();
    let view_wake = Arc::clone(&wake_slot);
    let view_ctx = Arc::clone(&ctx_slot);
    let view = move |ctx: PluginContext| {
        let slot = Arc::clone(&view_wake);
        ctx.set_editor_waker(Some(Arc::new(move || {
            if let Some(w) = slot.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                w.wake();
            }
        })));
        *view_ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx.clone());
        Relay::new(Arc::clone(&params), Some(ctx))
    };
    Box::new(
        PluginEditor::from_bounds("RELAY", HOST_BOUNDS, view)
            .with_initial_size(initial_size.0, initial_size.1)
            .on_close_size(move |(w, h)| {
                let (w, h) = crate::fit_editor_size(w, h);
                *save_params.editor_size.write().unwrap() = format!("{w}x{h}");
            })
            .on_wake(move |wake| {
                *wake_slot.lock().unwrap_or_else(|e| e.into_inner()) = wake.clone();
                match &wake {
                    Some(wake) => bridge.attach_wake(wake.clone()),
                    None => {
                        bridge.cancel_active_edits();
                        if let Some(ctx) = ctx_slot.lock().unwrap_or_else(|e| e.into_inner()).take()
                        {
                            ctx.set_editor_waker(None);
                        }
                    }
                }
                let hook = wake.map(|w| Box::new(move || w.wake()) as Box<dyn Fn() + Send + Sync>);
                *shared.ui_wake.lock().unwrap_or_else(|e| e.into_inner()) = hook;
            }),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;
    use moose_morf::testing::{Harness, assert_editor_contract, assert_wakes, near};
    use moose_morf::{MorfEditor, Param, ParentWindow};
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
            let parts = "about room pass mode:0 mode:1 status-row meters peaks Input Output";
            h.assert_inside(&parts.split(' ').collect::<Vec<_>>());
            for p in [P::Input, P::Output] {
                let (fader, handle) = (h.rect(&p.id()), h.rect(&format!("{}::thumb", p.id())));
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

    /// Axiom: a press on the fader handle starts the fader's edit; the
    /// handle is decoration and never takes the hit.
    #[test]
    fn press_on_handle_drives_the_fader() {
        let mut h = open(SIZE);
        for p in [P::Input, P::Output] {
            let r = h.rect(&format!("{}::thumb", p.id()));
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

    /// Axiom: the eye toggles the password between dots and text, renaming itself to match, and
    /// the password itself never changes.
    #[test]
    fn eye_reveals_password() {
        let mut h = open(SIZE);
        h.view.shared.set_text(&h.view.shared.password, "hunter2");
        h.frame(Input::default());
        assert!(!h.view.local.show_password, "hidden at first");
        h.click("pass-eye");
        h.frame(Input::default());
        assert!(h.view.local.show_password, "shown after the eye");
        h.click("pass-eye");
        h.frame(Input::default());
        assert!(!h.view.local.show_password, "hidden again");
        assert_eq!(h.view.password, "hunter2");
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

    /// Renders both styles via `MorfEditor` (exercising `View::zoom`) and checks the background.
    #[test]
    fn snapshot_renders() {
        let cases = [
            ("pixel-14x", false, false, SIZE),
            ("pixel-muted-14x", false, true, SIZE),
            (
                "pixel-2x",
                false,
                false,
                (DESIGN_SIZE.0 * 2, DESIGN_SIZE.1 * 2),
            ),
            ("standard-14x", true, false, SIZE),
        ];
        for (tag, standard, muted, size) in cases {
            let p = params();
            p.link.0.set_text(&p.link.0.room, "quiet-dusty-papaya");
            p.link.0.set_text(&p.link.0.password, "hunter2");
            p.link.0.hosting.store(true, Relaxed);
            p.link.0.set_net(Net::Internet);
            p.link.0.peers.store(2, Relaxed);
            p.link.0.bitrate.store(312_000, Relaxed);
            *p.link.0.address.lock().unwrap() = "192.168.1.42:17493".into();
            *p.standard_ui.write().unwrap() = standard;
            if muted {
                p.set_normalized(P::MuteInput.into(), 1.0);
                p.set_normalized(P::Passthrough.into(), 0.0);
            }
            p.link.0.peaks.push([0.7, 0.55, 0.35, 1.02]);
            let mut ed = MorfEditor::open(
                ParentWindow::Headless,
                size.0,
                size.1,
                1.0,
                "RELAY",
                Relay::new(p, None),
            )
            .expect("open headless editor");
            assert!(ed.tick(1.0 / 60.0).expect("render"));
            let px = ed.window().headless_pixels().expect("pixels");
            if let Ok(dir) = std::env::var("RELAY_SNAP_DIR") {
                let path = std::path::PathBuf::from(dir).join(format!("relay-{tag}.png"));
                moose_test::save_png(&path, px, size.0, size.1);
            }
            assert!(
                near(
                    &px[..4],
                    &relay_design::tokens::palette().canvas.to_srgb_rgba8(),
                    2
                ),
                "{tag}: corner is BG: {:?}",
                &px[..4]
            );
            ed.close();
        }
    }

    /// Axiom: dragging the window scales the whole UI proportionally via declarative `HostBounds`,
    /// locks aspect ratio on the moose `Editor`, restores persisted `editor_size`, and keeps
    /// pointer hit-testing exact at zoomed HiDPI.
    #[test]
    fn drag_to_scale_zooms_proportionally_and_preserves_hit_testing() {
        let p = params();
        let ed_box = editor(Arc::clone(&p));
        assert_eq!(ed_box.size(), SIZE);
        assert_eq!(ed_box.aspect_ratio(), HOST_BOUNDS.effective_aspect_ratio());
        assert_eq!(ed_box.min_size(), MIN_SIZE);
        assert_eq!(ed_box.max_size(), MAX_SIZE);

        *p.editor_size.write().unwrap() = "880x312".into();
        let restored_ed = editor(Arc::clone(&p));
        assert_eq!(restored_ed.size(), (880, 312));
        *p.editor_size.write().unwrap() = String::new();

        let view = Relay::new(Arc::clone(&p), None);
        assert_eq!(view.host_bounds(), Some(HOST_BOUNDS));

        let mut ed = MorfEditor::open(ParentWindow::Headless, SIZE.0, SIZE.1, 1.0, "RELAY", view)
            .expect("open");
        assert!(ed.tick(1.0 / 60.0).expect("init"));
        for (logical, want_zoom) in [
            ((440, 156), 1.0),
            ((880, 312), 2.0),
            ((1760, 624), 4.0),
            // Off-aspect host window picks the limiting axis so nothing clips.
            ((1100, 312), 2.0),
        ] {
            ed.resize(logical.0, logical.1, 1.5);
            assert!(ed.tick(1.0 / 60.0).expect("render resized"));
            assert!(
                (ed.driver().zoom() - want_zoom).abs() < 1e-3,
                "zoom at {logical:?}: got {}, want {want_zoom}",
                ed.driver().zoom()
            );
        }
        ed.resize(880, 312, 1.5);
        assert!(ed.tick(1.0 / 60.0).expect("render at 2x zoom"));
        assert!((ed.driver().zoom() - 2.0).abs() < 1e-3);

        // Click the MuteInput and Passthrough icon toggles at their zoomed physical coordinates
        // (layout * zoom * dpi) and verify both emit full host Begin/Set/End gestures.
        let scale = (ed.driver().zoom() * 1.5) as f32;
        let mods = moose_morf::NativeMods::default();
        for (param, want_val) in [(P::MuteInput, 1.0_f32), (P::Passthrough, 0.0_f32)] {
            let r = ed.driver().ui().rect(param.id()).expect("toggle laid out");
            let (px, py) = ((r.x + r.w / 2.0) * scale, (r.y + r.h / 2.0) * scale);
            ed.window_mut()
                .push_event(moose_morf::NativeEvent::PointerMove(px, py, mods));
            ed.window_mut()
                .push_event(moose_morf::NativeEvent::PointerDown(1, px, py, mods));
            assert!(ed.tick(1.0 / 60.0).expect("down tick"));
            ed.window_mut()
                .push_event(moose_morf::NativeEvent::PointerUp(1, px, py, mods));
            assert!(ed.tick(1.0 / 60.0).expect("up tick"));
            let mut edits = Vec::new();
            ed.driver().view().bridge().drain_edits(&mut edits);
            assert_eq!(
                edits,
                vec![
                    moose_morf::ParamEdit::Begin(param),
                    moose_morf::ParamEdit::Set(param, want_val),
                    moose_morf::ParamEdit::End(param),
                ],
                "clicking zoomed {param:?} toggle at ({px}, {py}) must emit host edit gesture"
            );
        }
        ed.close();
    }

    #[test]
    fn resize_to_2x_then_shrink_back_to_min_size_succeeds() {
        let p = params();
        let mut ed = MorfEditor::open(
            ParentWindow::Headless,
            SIZE.0,
            SIZE.1,
            1.0,
            "RELAY",
            Relay::new(Arc::clone(&p), None),
        )
        .expect("open headless editor");
        ed.set_declared_min_size(MIN_SIZE);
        ed.set_max_size(Some(MAX_SIZE));
        assert!(ed.tick(1.0 / 60.0).expect("initial tick"));

        // Grow to 2x design size (880x312 -> zoom = 2.0) and verify bounded_min_size stays at MIN_SIZE.
        let size_2x = (DESIGN_SIZE.0 * 2, DESIGN_SIZE.1 * 2);
        ed.resize(size_2x.0, size_2x.1, 1.0);
        assert!(ed.tick(1.0 / 60.0).expect("2x tick"));
        assert!((ed.driver().zoom() - 2.0).abs() < 1e-3);
        assert_eq!(ed.bounded_min_size(), MIN_SIZE);

        // Shrink all the way back to MIN_SIZE (440x156 -> zoom = 1.0) without floor ratchet.
        ed.resize(MIN_SIZE.0, MIN_SIZE.1, 1.0);
        assert!(ed.tick(1.0 / 60.0).expect("shrink to MIN_SIZE tick"));
        assert_eq!(ed.logical_size(), MIN_SIZE);
        assert!((ed.driver().zoom() - 1.0).abs() < 1e-3);
        assert_eq!(ed.bounded_min_size(), MIN_SIZE);
        ed.close();

        // Also verify Moose `Editor::set_size` through `editor(p)`: 2x -> MIN_SIZE round-trip.
        let mut host_ed = editor(Arc::clone(&p));
        assert!(host_ed.set_size(size_2x.0, size_2x.1));
        assert_eq!(host_ed.size(), size_2x);
        assert_eq!(host_ed.min_size(), MIN_SIZE);
        assert!(host_ed.set_size(MIN_SIZE.0, MIN_SIZE.1));
        assert_eq!(host_ed.size(), MIN_SIZE);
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

            assert_editor_contract(
                &mut ed,
                logical,
                scale,
                relay_design::tokens::palette().canvas.to_srgb_rgba8(),
            );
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

    /// Regression: long changelog entries wrap inside the About panel without horizontal
    /// truncation, scroll smoothly by pixels clamped to `max(0, content_h - viewport_h)`, and
    /// never delete notes into empty space when all notes fit inside the viewport.
    #[test]
    fn about_changelog_wraps_and_scroll_clamps_without_dropping_notes() {
        use morf::prelude::PointerInput;

        let wheel_over = |h: &mut Harness<Relay>, id: &str, dy: f32| {
            let r = h.rect(id);
            let pos = Vec2::new(r.x + r.w / 2.0, r.y + r.h / 2.0);
            h.frame(Input {
                pointer: PointerInput {
                    pos: Some(pos),
                    ..PointerInput::default()
                },
                wheel: Vec2::new(0.0, dy),
                ..Input::default()
            });
            // One extra frame so post-wheel layout reflects the updated scroll offset.
            h.frame(Input {
                pointer: PointerInput {
                    pos: Some(pos),
                    ..PointerInput::default()
                },
                ..Input::default()
            });
        };

        // Case 1: Real CHANGELOG.md with long (>150-char) entries in both looks and sizes.
        for standard in [false, true] {
            for size in [MIN_SIZE, SIZE] {
                let p = params();
                *p.standard_ui.write().unwrap() = standard;
                let mut h = Harness::new(Relay::new(p, None), size);
                h.click("about");
                h.frame(Input::default());

                let notes = h.rect("notes");
                let n0 = h.rect("note-0");
                let n1 = h.rect("note-1");
                assert!(
                    notes.w > 100.0 && notes.h > 0.0,
                    "notes viewport has area (standard={standard}, size={size:?}): {notes:?}"
                );
                // Wrapped text must fit horizontally inside `notes` without clipping off the right.
                for (name, r) in [("note-0", n0), ("note-1", n1)] {
                    assert!(
                        r.x >= notes.x - 0.5 && r.x + r.w <= notes.x + notes.w + 0.5,
                        "{name} must wrap inside notes width (standard={standard}, size={size:?}): {r:?} vs {notes:?}"
                    );
                }
                // The first 0.6.3 bullet is >300 chars, so it must wrap across multiple lines.
                assert!(
                    n0.h > 20.0,
                    "long note-0 must wrap onto multiple lines (standard={standard}, size={size:?}): {n0:?}"
                );
                assert!(
                    n0.y + n0.h <= n1.y + 0.5,
                    "wrapped notes must stack without overlap: n0={n0:?} n1={n1:?}"
                );

                // Smooth pixel scrolling clamped to max(0, content_h - viewport_h); note-0 stays in tree.
                let content_h = (n1.y + n1.h) - n0.y;
                let max_scroll = (content_h - notes.h).max(0.0);
                if size == MIN_SIZE {
                    assert!(
                        max_scroll > 0.0,
                        "wrapped 0.6.3 notes overflow MIN_SIZE viewport (standard={standard}): content_h={content_h}, viewport_h={}",
                        notes.h
                    );
                }

                if max_scroll > 0.0 {
                    let step = 20.0_f32.min(max_scroll);
                    wheel_over(&mut h, "notes", step);
                    let sy_step = h.ui.scroll_y("notes");
                    assert!(
                        (sy_step - step).abs() < 1.0,
                        "wheel down scrolls smoothly by pixels (standard={standard}, size={size:?}): got {sy_step}, want {step}"
                    );
                    assert!(
                        h.ui.rect("note-0").is_some(),
                        "note-0 remains in tree while scrolled (never deleted via .skip)"
                    );

                    // Overscrolling past the bottom clamps at max_scroll (no empty void).
                    wheel_over(&mut h, "notes", 5000.0);
                    let sy_end = h.ui.scroll_y("notes");
                    assert!(
                        (sy_end - max_scroll).abs() < 1.0,
                        "scroll clamps at content_h - viewport_h: got {sy_end}, want {max_scroll}"
                    );
                    let n1_end = h.rect("note-1");
                    assert!(
                        (n1_end.y + n1_end.h - (notes.y + notes.h)).abs() < 1.5,
                        "last note bottom aligns with viewport bottom at max scroll: n1={n1_end:?} notes={notes:?}"
                    );

                    // Scrolling back up clamps at 0.0.
                    wheel_over(&mut h, "notes", -5000.0);
                    assert!(
                        h.ui.scroll_y("notes").abs() < 1e-3,
                        "scroll clamps back to 0.0: got {}",
                        h.ui.scroll_y("notes")
                    );
                } else {
                    // When all wrapped notes fit inside the viewport, wheel scroll is a strict no-op.
                    for dy in [40.0, -40.0, 200.0, -200.0] {
                        wheel_over(&mut h, "notes", dy);
                        assert_eq!(
                            h.ui.scroll_y("notes"),
                            0.0,
                            "scroll must be a no-op when wrapped notes fit (standard={standard}, size={size:?}, dy={dy})"
                        );
                        assert_eq!(h.rect("note-0"), n0);
                        assert_eq!(h.rect("note-1"), n1);
                    }
                }
            }
        }

        // Case 2: Short notes that fit completely inside even MIN_SIZE — wheel scroll must be a
        // no-op and never delete note-0 into empty space.
        const FITTING_CHANGELOG: &str = "# Changelog\n\n## 0.6.3\n\n- Short fix.\n- Short tweak.\n";
        for standard in [false, true] {
            for size in [MIN_SIZE, SIZE] {
                let p = params();
                *p.standard_ui.write().unwrap() = standard;
                let mut view = Relay::new(p, None);
                view.changelog_override = Some(FITTING_CHANGELOG.to_owned());
                let mut h = Harness::new(view, size);
                h.click("about");
                h.frame(Input::default());

                let notes = h.rect("notes");
                let n0_before = h.rect("note-0");
                let n1_before = h.rect("note-1");
                assert!(
                    n1_before.y + n1_before.h <= notes.y + notes.h + 0.5,
                    "short notes fit inside notes viewport (standard={standard}, size={size:?}): n1={n1_before:?} notes={notes:?}"
                );

                // Try scrolling in both directions (covering both wheel signs).
                for dy in [40.0, -40.0, 200.0, -200.0] {
                    wheel_over(&mut h, "notes", dy);
                    assert_eq!(
                        h.ui.scroll_y("notes"),
                        0.0,
                        "scroll must be a no-op when all notes fit (standard={standard}, size={size:?}, dy={dy})"
                    );
                    assert_eq!(
                        h.rect("note-0"),
                        n0_before,
                        "note-0 must not disappear or shift when content fits (standard={standard}, size={size:?}, dy={dy})"
                    );
                    assert_eq!(
                        h.rect("note-1"),
                        n1_before,
                        "note-1 must stay in place when content fits (standard={standard}, size={size:?}, dy={dy})"
                    );
                }
            }
        }
    }

    /// Headless MORF rendering regression: compares full redraw (`FrameDamage::Full`) against
    /// retained/tiled redraw (`FrameDamage::Tiles`) while toggling the About panel and stepping
    /// changelog scroll, asserting pixel-exact equivalence (catching stale or ghosted text strips)
    /// on both the CPU `SoftwareRenderer` tile path and the native GPU presenter when available.
    #[test]
    fn about_toggle_and_scroll_full_vs_tiled_redraw_pixel_exact() {
        use morf::prelude::{Button, Buttons, PointerInput};
        use morf::renderer::{Pixmap, SoftwareRenderer};

        let assert_rgba_exact = |label: &str, retained: &[u8], full: &[u8], w: u32| {
            assert_eq!(retained.len(), full.len(), "{label}: buffer lengths match");
            if retained != full {
                let (ret_px, _) = retained.as_chunks::<4>();
                let (full_px, _) = full.as_chunks::<4>();
                let (idx, (a, b)) = ret_px
                    .iter()
                    .zip(full_px)
                    .enumerate()
                    .find(|(_, (a, b))| a != b)
                    .expect("buffers differ");
                let (x, y) = (idx as u32 % w, idx as u32 / w);
                let diff_count = ret_px.iter().zip(full_px).filter(|(a, b)| a != b).count();
                panic!(
                    "{label}: retained/tiled redraw diverged from full redraw at ({x}, {y}): \
                     retained={a:?} full={b:?} ({diff_count} differing pixels)"
                );
            }
        };

        // 1. CPU SoftwareRenderer retained/tiled path vs fresh full redraw (runs everywhere).
        let (w, h) = MIN_SIZE;
        let full_area = f32::from(w as u16) * f32::from(h as u16);
        let mut ui = Ui::default();
        let mut view = Relay::new(params(), None);
        let mut retained_renderer = SoftwareRenderer::new(w, h);
        let mut retained_pm = Pixmap::new(w, h);
        let mut full_pm = Pixmap::new(w, h);
        let mut partial_tile_steps = 0usize;

        let step = |label: &str,
                    ui: &mut Ui,
                    view: &mut Relay,
                    input: Input,
                    retained_renderer: &mut SoftwareRenderer,
                    retained_pm: &mut Pixmap,
                    full_pm: &mut Pixmap,
                    partial_tile_steps: &mut usize| {
            ui.begin_frame(
                input,
                morf::prelude::Size::new(w as f32, h as f32),
                1.0 / 60.0,
            );
            let root = view.build(ui);
            let frame = ui.end_frame(root);
            retained_renderer.render_scene_scaled(frame.scene, 1.0, retained_pm);
            let dmg_area: f32 = retained_renderer
                .last_damage_rects()
                .iter()
                .map(|r| r.w * r.h)
                .sum();
            if !retained_renderer.last_damage_rects().is_empty() && dmg_area < full_area * 0.99 {
                *partial_tile_steps += 1;
            }
            SoftwareRenderer::new(w, h).render_scene_scaled(frame.scene, 1.0, full_pm);
            assert_rgba_exact(label, retained_pm.data(), full_pm.data(), w);
        };

        let click_id = |label: &str,
                        id: &str,
                        ui: &mut Ui,
                        view: &mut Relay,
                        retained_renderer: &mut SoftwareRenderer,
                        retained_pm: &mut Pixmap,
                        full_pm: &mut Pixmap,
                        partial_tile_steps: &mut usize| {
            let r = ui.rect(id).unwrap_or_else(|| panic!("{id} laid out"));
            let at = Vec2::new(r.x + r.w / 2.0, r.y + r.h / 2.0);
            for (suffix, down, pressed, released) in [
                ("hover", false, None, None),
                ("down", true, Some(Button::Primary), None),
                ("up", false, None, Some(Button::Primary)),
            ] {
                step(
                    &format!("{label}:{suffix}"),
                    ui,
                    view,
                    PointerInput {
                        pos: Some(at),
                        down: Buttons {
                            primary: down,
                            ..Buttons::default()
                        },
                        pressed,
                        released,
                        ..PointerInput::default()
                    }
                    .into(),
                    retained_renderer,
                    retained_pm,
                    full_pm,
                    partial_tile_steps,
                );
            }
            step(
                &format!("{label}:post"),
                ui,
                view,
                Input::default(),
                retained_renderer,
                retained_pm,
                full_pm,
                partial_tile_steps,
            );
        };

        step(
            "init",
            &mut ui,
            &mut view,
            Input::default(),
            &mut retained_renderer,
            &mut retained_pm,
            &mut full_pm,
            &mut partial_tile_steps,
        );
        click_id(
            "open-about",
            "about",
            &mut ui,
            &mut view,
            &mut retained_renderer,
            &mut retained_pm,
            &mut full_pm,
            &mut partial_tile_steps,
        );
        assert!(view.local.about, "About panel opened");

        if let Ok(dir) = std::env::var("RELAY_SNAP_DIR") {
            let path = std::path::PathBuf::from(dir).join("relay-about-pixel-1x.png");
            moose_test::save_png(&path, retained_pm.data(), w, h);
        }

        let notes_rect = ui.rect("notes").expect("notes laid out");
        let notes_center = Vec2::new(
            notes_rect.x + notes_rect.w / 2.0,
            notes_rect.y + notes_rect.h / 2.0,
        );
        for (i, dy) in [24.0_f32, 32.0, 500.0, -32.0, -500.0]
            .into_iter()
            .enumerate()
        {
            step(
                &format!("scroll-step-{i}"),
                &mut ui,
                &mut view,
                Input {
                    pointer: PointerInput {
                        pos: Some(notes_center),
                        ..PointerInput::default()
                    },
                    wheel: Vec2::new(0.0, dy),
                    ..Input::default()
                },
                &mut retained_renderer,
                &mut retained_pm,
                &mut full_pm,
                &mut partial_tile_steps,
            );
            step(
                &format!("scroll-settle-{i}"),
                &mut ui,
                &mut view,
                Input {
                    pointer: PointerInput {
                        pos: Some(notes_center),
                        ..PointerInput::default()
                    },
                    ..Input::default()
                },
                &mut retained_renderer,
                &mut retained_pm,
                &mut full_pm,
                &mut partial_tile_steps,
            );
        }

        // Toggle Standard look while About is open, scroll, then close and reopen About.
        click_id(
            "style-standard",
            "style:1",
            &mut ui,
            &mut view,
            &mut retained_renderer,
            &mut retained_pm,
            &mut full_pm,
            &mut partial_tile_steps,
        );
        if let Ok(dir) = std::env::var("RELAY_SNAP_DIR") {
            let path = std::path::PathBuf::from(dir).join("relay-about-standard-1x.png");
            moose_test::save_png(&path, retained_pm.data(), w, h);
        }
        step(
            "standard-scroll-down",
            &mut ui,
            &mut view,
            Input {
                pointer: PointerInput {
                    pos: Some(notes_center),
                    ..PointerInput::default()
                },
                wheel: Vec2::new(0.0, 32.0),
                ..Input::default()
            },
            &mut retained_renderer,
            &mut retained_pm,
            &mut full_pm,
            &mut partial_tile_steps,
        );
        click_id(
            "close-about",
            "about",
            &mut ui,
            &mut view,
            &mut retained_renderer,
            &mut retained_pm,
            &mut full_pm,
            &mut partial_tile_steps,
        );
        assert!(!view.local.about, "About panel closed");
        click_id(
            "reopen-about",
            "about",
            &mut ui,
            &mut view,
            &mut retained_renderer,
            &mut retained_pm,
            &mut full_pm,
            &mut partial_tile_steps,
        );
        assert!(view.local.about, "About panel reopened");
        assert!(
            partial_tile_steps > 0,
            "retained renderer must exercise partial-tile damage during About toggle/scroll"
        );

        // 2. Headless MorfEditor GPU path: FrameDamage::Tiles (retained) vs FrameDamage::Full.
        let deterministic_params = || {
            let p = params();
            p.link.0.set_text(&p.link.0.room, "quiet-dusty-papaya");
            p.link.0.set_text(&p.link.0.password, "hunter2");
            p
        };
        let mut ed_tiled = MorfEditor::open(
            ParentWindow::Headless,
            SIZE.0,
            SIZE.1,
            1.0,
            "RELAY-tiled",
            Relay::new(deterministic_params(), None),
        )
        .expect("open tiled editor");
        let mut ed_full = MorfEditor::open(
            ParentWindow::Headless,
            SIZE.0,
            SIZE.1,
            1.0,
            "RELAY-full",
            Relay::new(deterministic_params(), None),
        )
        .expect("open full editor");

        if ed_tiled.gpu_backend() == moose_morf::GpuActiveBackend::Vulkan {
            let full_px_area = u64::from(SIZE.0) * u64::from(SIZE.1);
            ed_tiled.set_present_config(Some(moose_morf::PresentConfig::default()));
            ed_full.set_present_config(Some(moose_morf::PresentConfig::default()));
            assert!(ed_tiled.tick(1.0 / 60.0).expect("tiled init"));
            assert!(ed_full.tick(1.0 / 60.0).expect("full init"));

            let mut gpu_tiled_steps = 0usize;
            let mut sync_and_compare =
                |label: &str,
                 events: &[moose_morf::NativeEvent],
                 ed_tiled: &mut MorfEditor<Relay>,
                 ed_full: &mut MorfEditor<Relay>| {
                    for ev in events {
                        ed_tiled.window_mut().push_event(ev.clone());
                        ed_full.window_mut().push_event(ev.clone());
                    }
                    // Force FrameDamage::Full on ed_full while keeping ed_tiled retained (Tiles).
                    ed_full.set_present_config(Some(moose_morf::PresentConfig::default()));
                    let _ = ed_tiled.tick(1.0 / 60.0).expect("tiled tick");
                    assert!(ed_full.tick(1.0 / 60.0).expect("full tick"));

                    let r_tiled = ed_tiled.last_gpu_receipt().expect("tiled gpu receipt");
                    let r_full = ed_full.last_gpu_receipt().expect("full gpu receipt");
                    assert_eq!(
                        r_full.damage_px, full_px_area,
                        "{label}: oracle editor must submit FrameDamage::Full"
                    );
                    if r_tiled.damage_px > 0 && r_tiled.damage_px < full_px_area {
                        gpu_tiled_steps += 1;
                    }

                    #[cfg(target_os = "linux")]
                    {
                        let tiled_fb = ed_tiled
                            .gpu_presenter_mut()
                            .vulkan_device_mut()
                            .expect("tiled vulkan device")
                            .read_target_linear()
                            .expect("tiled readback");
                        let full_fb = ed_full
                            .gpu_presenter_mut()
                            .vulkan_device_mut()
                            .expect("full vulkan device")
                            .read_target_linear()
                            .expect("full readback");
                        assert_eq!(tiled_fb.len(), full_fb.len(), "{label}: GPU fb len");
                        if tiled_fb != full_fb {
                            let (idx, (a, b)) = tiled_fb
                                .iter()
                                .zip(&full_fb)
                                .enumerate()
                                .find(|(_, (a, b))| a != b)
                                .expect("GPU framebuffers differ");
                            let (x, y) = (idx as u32 % SIZE.0, idx as u32 / SIZE.0);
                            let diff_count = tiled_fb
                                .iter()
                                .zip(&full_fb)
                                .filter(|(a, b)| a != b)
                                .count();
                            panic!(
                                "{label}: GPU FrameDamage::Tiles diverged from FrameDamage::Full at \
                             ({x}, {y}): tiled={a:?} full={b:?} ({diff_count} differing pixels)"
                            );
                        }
                    }
                };

            let mods = moose_morf::NativeMods::default();
            let scale = ed_tiled.driver().ui_scale() as f32;
            let about_r = ed_tiled.driver().ui().rect("about").expect("about rect");
            let (ax, ay) = (
                (about_r.x + about_r.w / 2.0) * scale,
                (about_r.y + about_r.h / 2.0) * scale,
            );
            // Open About panel.
            sync_and_compare(
                "gpu-open-about-down",
                &[
                    moose_morf::NativeEvent::PointerMove(ax, ay, mods),
                    moose_morf::NativeEvent::PointerDown(1, ax, ay, mods),
                ],
                &mut ed_tiled,
                &mut ed_full,
            );
            sync_and_compare(
                "gpu-open-about-up",
                &[moose_morf::NativeEvent::PointerUp(1, ax, ay, mods)],
                &mut ed_tiled,
                &mut ed_full,
            );
            assert!(ed_tiled.driver().view().local.about);

            // Hover notes and step scroll down and back up.
            let notes_r = ed_tiled.driver().ui().rect("notes").expect("notes rect");
            let (nx, ny) = (
                (notes_r.x + notes_r.w / 2.0) * scale,
                (notes_r.y + notes_r.h / 2.0) * scale,
            );
            sync_and_compare(
                "gpu-notes-hover",
                &[moose_morf::NativeEvent::PointerMove(nx, ny, mods)],
                &mut ed_tiled,
                &mut ed_full,
            );
            for (step_name, wheel_y) in
                [("gpu-scroll-down-1", -1.0_f32), ("gpu-scroll-down-2", -1.0)]
            {
                sync_and_compare(
                    step_name,
                    &[moose_morf::NativeEvent::Wheel(0.0, wheel_y, mods)],
                    &mut ed_tiled,
                    &mut ed_full,
                );
            }
            assert!(
                ed_tiled.driver().ui().scroll_y("notes") > 0.0,
                "GPU wheel down must scroll wrapped changelog notes"
            );
            for (step_name, wheel_y) in [("gpu-scroll-up-1", 1.0_f32), ("gpu-scroll-up-2", 1.0)] {
                sync_and_compare(
                    step_name,
                    &[moose_morf::NativeEvent::Wheel(0.0, wheel_y, mods)],
                    &mut ed_tiled,
                    &mut ed_full,
                );
            }
            assert!(
                ed_tiled.driver().ui().scroll_y("notes").abs() < 1e-3,
                "GPU wheel up must return changelog scroll to 0"
            );

            // Close About panel back to main view.
            sync_and_compare(
                "gpu-close-about-down",
                &[
                    moose_morf::NativeEvent::PointerMove(ax, ay, mods),
                    moose_morf::NativeEvent::PointerDown(1, ax, ay, mods),
                ],
                &mut ed_tiled,
                &mut ed_full,
            );
            sync_and_compare(
                "gpu-close-about-up",
                &[moose_morf::NativeEvent::PointerUp(1, ax, ay, mods)],
                &mut ed_tiled,
                &mut ed_full,
            );
            assert!(!ed_tiled.driver().view().local.about);
            assert!(
                gpu_tiled_steps > 0,
                "GPU test must exercise FrameDamage::Tiles on incremental About/scroll frames"
            );
        }

        ed_tiled.close();
        ed_full.close();
    }
}
