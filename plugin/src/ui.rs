//! RELAY's editor on MORF 2's unified DSL: `ThemeSpec -> ColorTokens`, flat header bar +
//! `plugin_shell`, `text_field` (`Commit::Settled`), `choice`, borderless tonal containers,
//! IN/OUT meters with gain faders, return-source strips, and the unified shell overlay.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use moose_core::editor::{Editor, PluginContext};
use moose_morf::kit::{append_plugin_utm, open_url, sync_diagnostics_setting};
use moose_morf::{EditorWindows, Params, PluginEditor, WakeSlot};
use morf::prelude::{Align, El, HostBounds, Id, Justify, Key, Mods, Ui, row, spacer, stack};
use morf::theme::ColorTokens;
use morf_kit::{
    Bind, Face, Ranged, Tokens, Tone, Type, activated, container, dot, flip, ink_text, label,
    vertical_label,
};
use morf_kit_controls::{
    FaderStyle, ParamHintFlags, ParamMenu, ParamMenuCaps, ParamMeta, Variant, button, choice,
    fader, info_strip, report_hover, s2_glyph, stepped,
};
use morf_kit_data::studio_fonts::use_studio_fonts;
use morf_kit_data::{Ballistics, S2Icon, db_scale, meter, peak_readout, stereo, stereo_w};
use morf_kit_entry::{Commit, field, text_field};
use morf_kit_shell::{
    AboutModal, ActivityItem, ActivitySeverity, Colors, CopyFlash, DiagnosticsModal, Pages,
    ReportTarget, SettingsSpec, ShellHost, ShellModal, ShellPage, ShellWindows, matari,
    plugin_shell,
};
use relay_core::{Net, Peak, Shared};
use relay_design::icon::{
    CHECK, COPY, EYE, EYE_OFF, HASH, LINK, LOCK, MIC, MIC_OFF, REFRESH, SETTINGS, SPEAKER,
    SPEAKER_OFF, THRU, WIFI,
};
use relay_design::tokens;
pub(crate) use relay_design::{ASPECT_RATIO, DESIGN_SIZE, MAX_SIZE, MIN_SIZE, SIZE};

use crate::{P, RelayParams};

pub(crate) const HOST_BOUNDS: HostBounds = HostBounds::new(DESIGN_SIZE, MIN_SIZE)
    .with_max(MAX_SIZE)
    .with_aspect_ratio(ASPECT_RATIO.0, ASPECT_RATIO.1)
    .with_fit_scale(4.0);

const REPO_URL: &str = "https://github.com/Matari-Audio/relay";
const FLOOR: f32 = -60.0;
const GAIN: (f32, f32) = (-24.0, 12.0);
const FIELD_MAX_CHARS: usize = 64;
const MARKS: [i32; 4] = [0, -12, -24, -48];
const UNITY: f64 = -GAIN.0 as f64 / (GAIN.1 - GAIN.0) as f64;
const PARAM_MENU: &str = "relay::param_menu";
#[cfg(test)]
const PARAM_MENU_POPUP: &str = "relay::param_menu:menu";
const INFO_STRIP: &str = "relay::info_strip";
const IDLE_STATUS: &str = "Hover any control for details · Right-click for menu";

fn fader_style(thumb: Tone, mark: Tone) -> FaderStyle {
    FaderStyle {
        thumb,
        outline: Tone::Canvas,
        marks: vec![(UNITY, mark)],
        square: true,
        dim_above: true,
    }
}

fn link_state(s: &Shared, standard: bool) -> String {
    let mut out = format!(
        "{standard} {} {:?} {}",
        s.hosting.load(Relaxed),
        s.net(),
        Shared::text(&s.address)
    );
    for n in [&s.config, &s.peers, &s.rate, &s.latency, &s.bitrate] {
        out += &format!(" {}", n.load(Relaxed));
    }
    for t in s.talkers.lock().unwrap().iter() {
        out += &format!(
            "\n{} {} {} {:?} {}",
            t.id,
            t.slot,
            t.name,
            [t.plugin, t.stereo, t.muted],
            t.gain_db
        );
    }
    out
}

/// What RELAY shows in Settings, About and Diagnostics.
struct Dialog {
    shared: Arc<Shared>,
    theme: Colors,
    tokens: Tokens,
    colors: ColorTokens,
}

impl Dialog {
    /// The look of every window, with the colours the user chose.
    fn look(&mut self, ui: &mut Ui) -> Tokens {
        if self.theme.apply(&mut self.tokens) {
            self.colors = self.tokens.color_tokens();
        }
        ui.set_color_tokens(&self.colors);
        use_studio_fonts(ui);
        self.tokens.clone()
    }
}

impl Pages for Dialog {
    fn tokens(&mut self, ui: &mut Ui) -> Tokens {
        self.look(ui)
    }

    fn page<'a>(&'a mut self, ui: &mut Ui, t: &Tokens, modal: ShellModal) -> ShellPage<'a> {
        match modal {
            ShellModal::Settings => SettingsSpec::compact("settings")
                .colors(ui, t, &mut self.theme)
                .links()
                .into(),
            ShellModal::Diagnostics => {
                DiagnosticsModal::new("Diagnostics", None, link_facts(&self.shared))
                    .sys_info(format!(
                        "RELAY {} | {}-{} | diagnostics={}",
                        env!("CARGO_PKG_VERSION"),
                        std::env::consts::ARCH,
                        std::env::consts::OS,
                        if sync_diagnostics_setting(None) {
                            "on"
                        } else {
                            "off"
                        },
                    ))
                    .report_target(ReportTarget::GitHubIssue {
                        repo_url: REPO_URL.into(),
                        label: Some("Report issue".into()),
                    })
                    .into()
            }
            _ => about().into(),
        }
    }
}

fn about() -> AboutModal {
    let about = matari::about(
        "RELAY",
        env!("CARGO_PKG_VERSION"),
        "Share the track you are on with another DAW or a browser.",
    )
    .link("GitHub", REPO_URL)
    .formats(if cfg!(target_os = "macos") {
        "CLAP · VST3 · AU"
    } else {
        "CLAP · VST3"
    })
    .changelog(include_str!("../../CHANGELOG.md"));
    match option_env!("MOOSE_BUILD_GIT_SHA") {
        Some(rev) => about.revision(rev),
        None => about,
    }
}

/// The state of the link and its numbers.
fn link_facts(s: &Shared) -> Vec<ActivityItem> {
    let net = s.net();
    let role = if s.hosting.load(Relaxed) {
        "Host"
    } else {
        "Member"
    };
    let severity = match net {
        Net::Taken | Net::Denied => ActivitySeverity::Error,
        Net::Offline | Net::RateMismatch => ActivitySeverity::Warning,
        _ => ActivitySeverity::Info,
    };
    let peers = s.peers.load(Relaxed);
    vec![
        ActivityItem::new(
            "Link",
            severity,
            format!("{role} · {net:?} · {peers} peer(s)"),
        ),
        ActivityItem::new(
            "Audio",
            ActivitySeverity::Info,
            format!(
                "{} Hz · {} kbps · {} frames of latency",
                s.rate.load(Relaxed),
                s.bitrate.load(Relaxed) / 1000,
                s.latency.load(Relaxed)
            ),
        ),
    ]
}

fn param_supports_copy_paste(param: P) -> bool {
    matches!(param, P::Input | P::Output)
}

#[derive(Default)]
struct Local {
    mic_panel: bool,
    show_password: bool,
    show_address: bool,
    copied: CopyFlash,
    live: bool,
}

pub(crate) struct Relay {
    params: Arc<RelayParams>,
    shared: Arc<Shared>,
    p: Params<P>,
    last: Instant,
    room: String,
    password: String,
    synced_room: String,
    synced_password: String,
    rails: [Ballistics; 4],
    last_bridge_meters: [u32; 4],
    peaks: [f32; 4],
    mic_rails: HashMap<String, [Ballistics; 2]>,
    link: Option<String>,
    epoch: u64,
    max: [f32; 2],
    local: Local,
    menu: ParamMenu<P>,
    shell: ShellWindows<Dialog>,
}

impl Relay {
    #[cfg(test)]
    pub(crate) fn new(params: Arc<RelayParams>, ctx: Option<PluginContext>) -> Self {
        Self::new_with_windows(
            params,
            ctx,
            EditorWindows::headless(moose_morf::WindowCaps::default()),
        )
    }

    pub(crate) fn new_with_windows(
        params: Arc<RelayParams>,
        ctx: Option<PluginContext>,
        wins: EditorWindows,
    ) -> Self {
        let shared = Arc::clone(&params.link.0);
        let (room, password) = (Shared::text(&shared.room), Shared::text(&shared.password));
        let tokens = tokens::load();
        let now = Instant::now();
        let dialog = Dialog {
            shared: Arc::clone(&shared),
            theme: Colors::new(tokens::spec()),
            colors: tokens.color_tokens(),
            tokens,
        };
        let shell = ShellWindows::new("RELAY", wins, ShellHost::PLUGIN, dialog);
        // The size of the window is the scale.
        shell.shell().settings.common.ui_scale_choices.clear();
        Self {
            synced_room: room.clone(),
            synced_password: password.clone(),
            room,
            password,
            p: Params::new(params.clone(), params.link.2.clone(), ctx),
            params,
            shared,
            last: now,
            rails: [Ballistics::new(FLOOR); 4],
            last_bridge_meters: [0; 4],
            peaks: [0.0; 4],
            mic_rails: HashMap::new(),
            link: None,
            epoch: u64::MAX,
            max: [0.0; 2],
            local: Local::default(),
            menu: ParamMenu::new(),
            shell,
        }
    }

    fn toggle_shell(&mut self, modal: ShellModal) {
        self.local.mic_panel = false;
        self.menu.close();
        self.shell.shell().toggle(modal);
    }

    fn render_param_menu(&mut self, ui: &mut Ui, t: &Tokens) -> Option<El> {
        if self.shell.covers() {
            self.menu.close();
        }
        let Some(param) = self.menu.target() else {
            let mut dummy = self.p.bind(P::Output);
            let _ = self
                .menu
                .render_for(ui, t, PARAM_MENU, &mut dummy, ParamMenuCaps::default());
            return None;
        };
        let caps = ParamMenuCaps::default().copy_paste(param_supports_copy_paste(param));
        let mut bound = self.p.bind(param);
        let (el, _picked) = self.menu.render_for(ui, t, PARAM_MENU, &mut bound, caps);
        el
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
        let acted = self.shell.changed();
        let dirty = self.p.bridge().take_dirty();
        let link = link_state(&self.shared, *self.params.standard_ui.read().unwrap());
        let epoch = self.params.output.parameter_edit_epoch();
        let changed = dirty || acted || self.link.as_ref() != Some(&link) || epoch != self.epoch;
        (self.link, self.epoch) = (Some(link), epoch);
        self.shared.peaks.take_into(&mut self.peaks);
        changed || self.peaks.iter().any(|&p| p != 0.0)
    }

    fn wants_frame(&self) -> bool {
        let mut rails = self.rails.iter().chain(self.mic_rails.values().flatten());
        self.local.live || self.local.copied.active() || rails.any(Ballistics::animating)
    }

    fn cancel(&mut self, _ui: &mut Ui) {
        self.menu.close();
        self.p.cancel();
    }
    fn host_bounds(&self) -> Option<HostBounds> {
        Some(HOST_BOUNDS)
    }
    fn claims_key(&self, key: &Key, mods: Mods) -> bool {
        if self.menu.is_open() {
            return matches!(
                key,
                Key::Escape | Key::Up | Key::Down | Key::Left | Key::Right | Key::Enter | Key::Tab
            );
        }
        if mods.shift && !mods.alt && !mods.command() && *key == Key::F(10) {
            return true;
        }
        self.shell.covers() && *key == Key::Escape
    }
}

fn sync_and_clean(slot: &Mutex<String>, buf: &mut String, seen: &mut String) {
    let cur = Shared::text(slot);
    if cur != *seen {
        (*buf, *seen) = (cur.clone(), cur);
    }
    let keep = |c: &char| !c.is_control() && *c != '\u{FFFD}';
    if buf.chars().count() > FIELD_MAX_CHARS || !buf.chars().all(|c| keep(&c)) {
        *buf = buf.chars().filter(keep).take(FIELD_MAX_CHARS).collect();
    }
}

fn build(ui: &mut Ui, v: &mut Relay) -> El {
    let t = &v.shell.pages().look(ui);
    let shared = Arc::clone(&v.shared);

    sync_and_clean(&shared.room, &mut v.room, &mut v.synced_room);
    let room = text_field("room", &mut v.room)
        .placeholder("Room name")
        .icon(tokens::glyph(HASH))
        .font(Face::Mono, Type::Caption)
        .max_len(FIELD_MAX_CHARS)
        .commit(Commit::Settled)
        .action(tokens::glyph(REFRESH), "New room name", |s| {
            *s = relay_core::room_name()
        })
        .show(ui, t);
    if room.submitted {
        shared.set_text(&shared.room, &v.room);
        v.synced_room.clone_from(&v.room);
    }
    let enter_room = room.submitted && !relay_core::slug(&v.room).is_empty();
    let mut rows = vec![room.el];

    sync_and_clean(&shared.password, &mut v.password, &mut v.synced_password);
    let was_shown = v.local.show_password;
    let show = &mut v.local.show_password;
    let (eye, eye_name) = if was_shown {
        (EYE_OFF, "Hide password")
    } else {
        (EYE, "Show password")
    };
    let pass_face = if !was_shown && !v.password.is_empty() {
        Face::Mono
    } else {
        Face::Body
    };
    let mut pass = text_field("pass", &mut v.password)
        .placeholder("Password (optional)")
        .icon(tokens::glyph(LOCK))
        .font(pass_face, Type::Caption)
        .max_len(FIELD_MAX_CHARS)
        .commit(Commit::Settled)
        .action(tokens::glyph(eye), eye_name, |_| *show = !*show);
    if !was_shown {
        pass = pass.secret();
    }
    let pass = pass.show(ui, t);
    if pass.submitted {
        shared.set_text(&shared.password, &v.password);
        v.synced_password.clone_from(&v.password);
    }
    rows.push(pass.el);

    let mut on = v.p.norm(P::Mode) > 0.0;
    let net = shared.net();
    let peers = shared.peers.load(Relaxed);
    let hosting = shared.hosting.load(Relaxed);
    let picked = match (on, hosting) {
        (false, _) => 0,
        (true, true) => 1,
        (true, false) => 2,
    };
    let (lit, status) = match (picked, net) {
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
    let live = lit == Tone::Accent;
    let on_label = match (on, live) {
        (false, _) => "Connect",
        (true, false) => "On",
        (true, true) => "Live",
    };
    let mode_switch = choice("mode", &mut on)
        .options([(false, "Off"), (true, on_label)])
        .neutral()
        .show(ui, t);
    if mode_switch.changed || (enter_room && !on) {
        on |= enter_room;
        v.p.set(P::Mode, if on { 0.5 } else { 0.0 });
    }
    let mode_desc = v.p.hints(P::Mode).description;
    v.menu.poll(
        ui,
        [(P::Mode, Id::from("mode:0")), (P::Mode, Id::from("mode:1"))],
    );
    for mode_id in [Id::from("mode:0"), Id::from("mode:1")] {
        report_hover(
            ui,
            mode_id,
            ParamMeta::new("Mode", mode_desc, ParamHintFlags::MENU),
            |out| out.push_str(if on { on_label } else { "Off" }),
            None,
        );
    }
    let picked = match (on, hosting) {
        (false, _) => 0,
        (true, true) => 1,
        (true, false) => 2,
    };

    let quality = if picked == 0 {
        spacer()
    } else {
        let rate = if net == Net::Internet {
            format!("{}/", shared.bitrate.load(Relaxed) / 1000)
        } else {
            String::new()
        };
        let labels = [510, 256, 128, 64].map(|cap| format!("{rate}{cap}k"));
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let quality_id = v.p.id(P::Quality);
        let quality_desc = v.p.hints(P::Quality).description;
        v.menu.poll_one(ui, P::Quality, quality_id);
        let el = stepped(ui, t, &mut v.p.bind(P::Quality), &refs)
            .face(Face::Mono)
            .ty(Type::Micro)
            .inline()
            .el();
        report_hover(
            ui,
            quality_id,
            ParamMeta::new("Internet quality", quality_desc, ParamHintFlags::MENU),
            |out| out.push_str(&v.p.text(P::Quality)),
            None,
        );
        el
    };

    let tail = match picked {
        1 => {
            let slug = relay_core::slug(&v.room);
            let url = format!("https://{}/{slug}", relay_core::SITE);
            if activated(ui, "copy") {
                ui.set_clipboard(url.clone());
                v.local.copied.mark();
            }
            let copied = v.local.copied.poll_active(ui);
            let copy_icon = if copied { CHECK } else { COPY };
            let copy = button(ui, t, "copy", "Copy link")
                .variant(if copied {
                    Variant::Solid
                } else {
                    Variant::Soft
                })
                .tone(if copied { Tone::Accent } else { Tone::Ink })
                .picture(t.size.control, |t, ink| {
                    s2_glyph(t, copy_icon, ink, t.size.icon)
                });
            let link = button(ui, t, "link", "Open the listen page")
                .variant(Variant::Ghost)
                .tone(Tone::Accent)
                .inline();
            if link.clicked() {
                open_url(&append_plugin_utm(
                    &url,
                    "relay",
                    "listen_page",
                    env!("CARGO_PKG_VERSION"),
                    "free",
                ));
            }
            let ink = link.ink();
            let text = row([
                ink_text(
                    t,
                    format!("{}/", relay_core::SITE),
                    Type::Caption,
                    Face::Body,
                    t.tone(Tone::Dim),
                ),
                ink_text(t, slug, Type::Caption, Face::Body, ink),
            ]);
            rows.push(field(
                t,
                tokens::glyph(LINK),
                link.content(row([text, spacer()]).align(Align::Center).grow(1.0))
                    .el(),
                copy.el(),
            ));
            v.local.show_address ^= activated(ui, "lan");
            let mask = '•';
            let address: String = Shared::text(&shared.address)
                .chars()
                .map(|c| {
                    if c.is_ascii_hexdigit() && !v.local.show_address {
                        mask
                    } else {
                        c
                    }
                })
                .collect();
            let lan_btn = button(ui, t, "lan", "LAN address")
                .variant(Variant::Soft)
                .tone(Tone::Ink);
            let lan_ink = lan_btn.ink();
            let lan = lan_btn.content(container::strip_nowrap(
                t,
                [
                    s2_glyph(t, WIFI, lan_ink, t.size.icon),
                    ink_text(t, address, Type::Micro, Face::Mono, lan_ink),
                ],
            ));
            container::strip_nowrap(t, [quality, lan.el()])
        }
        2 => {
            let latency = if peers > 0 {
                let ms = f64::from(shared.latency.load(Relaxed)) * 1000.0
                    / f64::from(shared.rate.load(Relaxed).max(1));
                label(t, format!("{ms:.1} ms"))
                    .ty(Type::Micro)
                    .face(Face::Mono)
                    .tone(Tone::Dim)
                    .el()
            } else {
                spacer()
            };
            container::strip_nowrap(t, [quality, latency])
        }
        _ => spacer(),
    };

    v.local.live = live;

    let sources = shared.talkers.lock().unwrap().len();
    if activated(ui, "mics") {
        v.local.mic_panel = !v.local.mic_panel;
        if v.local.mic_panel {
            v.shell.shell().close();
        }
    }
    let talk_btn = button(ui, t, "mics", "Audio source levels")
        .variant(if v.local.mic_panel {
            Variant::Solid
        } else {
            Variant::Soft
        })
        .tone(if v.local.mic_panel {
            Tone::Accent
        } else {
            Tone::Ink
        });
    let talk = if sources > 0 {
        let ink = talk_btn.ink();
        talk_btn
            .content(container::strip_nowrap(
                t,
                [
                    s2_glyph(t, MIC, ink, t.size.icon),
                    ink_text(t, sources.to_string(), Type::Caption, Face::Mono, ink),
                ],
            ))
            .el()
    } else {
        talk_btn
            .picture(t.size.control, |t, ink| s2_glyph(t, MIC, ink, t.size.icon))
            .el()
    }
    .tip("Audio source levels");

    let (title, about_clicked) = matari::title(ui, t, "shell::brand", "RELAY");
    if about_clicked {
        v.toggle_shell(ShellModal::About);
    }

    let settings_open = v.shell.active() == ShellModal::Settings;
    let settings_btn = button(ui, t, "shell::settings", "Settings")
        .variant(if settings_open {
            Variant::Solid
        } else {
            Variant::Soft
        })
        .tone(Tone::Ink)
        .picture(t.size.control, |t, ink| {
            s2_glyph(t, SETTINGS, ink, t.size.icon)
        });
    if settings_btn.clicked() {
        v.toggle_shell(ShellModal::Settings);
    }
    let top_bar = container::bar(
        t,
        [title, mode_switch.el, talk],
        [settings_btn.el().tip("Settings")],
    )
    .pad((t.space.l, t.space.s));

    let body = if v.local.mic_panel {
        microphones(ui, t, v, picked)
    } else {
        let status_row = container::strip_nowrap(
            t,
            [
                dot(t, lit).id("status-dot"),
                label(t, status).el().id("status-text"),
                spacer(),
                tail,
            ],
        )
        .min_h(t.size.line)
        .id("status-row");
        container::group(t, [relay_design::compact_col(t, rows), status_row])
            .justify(Justify::SpaceBetween)
            .basis(0.0)
            .grow(1.0)
    };
    let left = body.min_w(0.0);
    let meters = meters(ui, t, v);
    if picked != 1 {
        v.local.copied.clear();
    }
    let footer = info_strip(ui, t, IDLE_STATUS).id(INFO_STRIP);
    let stage = relay_design::stage(t, left, meters);
    let menu = v.render_param_menu(ui, t);
    let modal = v.shell.show(ui, t);
    let overlay = match (modal, menu) {
        (Some(m), Some(p)) => Some(stack([m, p]).full()),
        (Some(m), None) => Some(m),
        (None, Some(p)) => Some(p),
        (None, None) => None,
    };
    plugin_shell("shell", stage)
        .top(top_bar)
        .footer(footer)
        .seams()
        .overlay(overlay)
        .el(ui, t)
}

fn microphones(ui: &mut Ui, t: &Tokens, v: &mut Relay, picked: usize) -> El {
    let shared = Arc::clone(&v.shared);
    let mut talkers = shared.talkers.lock().unwrap();
    let now = Instant::now();
    let dt = now.duration_since(v.last).as_secs_f32().min(0.1);
    v.mic_rails
        .retain(|id, _| talkers.iter().any(|tk| &tk.id == id));

    let hosting = picked == 1;
    let strips: Vec<El> = talkers
        .iter_mut()
        .enumerate()
        .map(|(idx, tk)| {
            let slot = tk.slot.max(1);
            let name = if tk.name.is_empty() {
                if tk.plugin {
                    format!("Plugin {slot}")
                } else {
                    format!("Listener {slot}")
                }
            } else {
                tk.name.clone()
            };
            let strip_id = format!("strip-{idx}");
            if !hosting {
                let icon = if tk.plugin { SPEAKER } else { MIC };
                let badge =
                    s2_glyph(t, icon, t.tone(Tone::Ink), t.size.icon).align_self(Align::Center);
                let rail = relay_design::compact_col(
                    t,
                    [badge, vertical_label(t, &name, Face::Mono, Tone::Ink)],
                )
                .w(t.size.line);
                return relay_design::strip_frame(t, [rail])
                    .id(strip_id.as_str())
                    .tip(name);
            }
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
            let under = if tk.stereo {
                stereo(t, rails[0], rails[1], muted)
            } else {
                meter(t, rails[0]).muted(muted).el().w(stereo_w(t))
            };
            let mut gain = tk.gain_db;
            let hot = gain > 0.0;
            let mic_id = format!("mic-{}", tk.id);
            let mut value = Ranged::new(&mic_id, &mut gain, GAIN.0..=GAIN.1)
                .name(format!("{name} source gain, dB"))
                .default(0.0)
                .unit(" dB");
            let thumb = match (muted, hot) {
                (true, _) => Tone::Dim,
                (false, true) => Tone::Danger,
                (false, false) => Tone::Ink,
            };
            let level = fader(ui, t, &mut value, under, true)
                .style(fader_style(
                    thumb,
                    if muted { Tone::Dim } else { Tone::Warning },
                ))
                .w(stereo_w(t))
                .el();
            report_hover(
                ui,
                mic_id.as_str(),
                ParamMeta::new(
                    "Source gain",
                    "Per-peer return gain in the local monitor mix",
                    ParamHintFlags::FINE | ParamHintFlags::RESET,
                ),
                |out| {
                    use std::fmt::Write as _;
                    let _ = write!(out, "{gain:+.1} dB");
                },
                None,
            );
            tk.gain_db = gain;
            let icon = match (tk.plugin, muted) {
                (false, false) => MIC,
                (false, true) => MIC_OFF,
                (true, false) => SPEAKER,
                (true, true) => SPEAKER_OFF,
            };
            let (variant, tone, verb) = if muted {
                (Variant::Solid, Tone::Danger, "Unmute")
            } else {
                (Variant::Soft, Tone::Ink, "Mute")
            };
            let mute = button(ui, t, &mute_id, format!("{verb} {name}"))
                .variant(variant)
                .tone(tone)
                .picture(t.size.line, |t, ink| s2_glyph(t, icon, ink, t.size.icon))
                .el();
            let rail = relay_design::compact_col(
                t,
                [
                    mute,
                    vertical_label(
                        t,
                        &name,
                        Face::Mono,
                        if muted { Tone::Dim } else { Tone::Ink },
                    ),
                ],
            )
            .w(t.size.line);
            relay_design::strip_frame(t, [rail, level])
                .id(strip_id.as_str())
                .tip(name)
        })
        .collect();
    if strips.is_empty() {
        let msg = match picked {
            0 => "Connect to a room to see microphones and members.",
            2 => "Waiting for room members.",
            _ => "Audio sources appear when peers connect.",
        };
        label(t, msg).tone(Tone::Dim).el().grow(1.0)
    } else if !hosting {
        let note = label(t, "Room members · host controls mix")
            .ty(Type::Micro)
            .tone(Tone::Dim)
            .el();
        container::group(
            t,
            [
                note,
                relay_design::strip_frame(t, strips)
                    .scroll_x()
                    .basis(0.0)
                    .grow(1.0)
                    .id("microphones-list"),
            ],
        )
        .grow(1.0)
    } else {
        relay_design::strip_frame(t, strips).scroll_x().grow(1.0)
    }
    .basis(0.0)
    .id("microphones")
}

fn meters(ui: &mut Ui, t: &Tokens, v: &mut Relay) -> El {
    let now = Instant::now();
    let dt = now.duration_since(v.last).as_secs_f32().min(0.1);
    v.last = now;
    v.shared.peaks.take_into(&mut v.peaks);
    let tap = std::mem::take(&mut v.peaks);
    let takes = [Peak::InL, Peak::InR, Peak::OutL, Peak::OutR].map(|p| {
        let (idx, raw) = (p as usize, v.p.bridge().read_meter(p as usize));
        let seen = std::mem::replace(&mut v.last_bridge_meters[idx], raw.to_bits());
        tap[idx].max(if seen != raw.to_bits() { raw } else { 0.0 })
    });
    v.rails
        .iter_mut()
        .zip(takes)
        .for_each(|(r, p)| r.feed(p, now, dt));
    v.max = [
        v.max[0].max(takes[0]).max(takes[1]),
        v.max[1].max(takes[2]).max(takes[3]),
    ];
    if activated(ui, "peaks") {
        v.max = [0.0; 2];
    }
    let (pair, scale) = (stereo_w(t), relay_design::scale_w(t));
    let muted = [v.p.on(P::MuteInput), v.p.on(P::MuteOutput)];
    let [max_in, max_out] = [("IN", 0), ("OUT", 1)].map(|(name, i)| {
        let tone = match (muted[i], v.max[i] >= 1.0) {
            (true, _) => Tone::Dim,
            (false, true) => Tone::Danger,
            (false, false) => Tone::Ink,
        };
        peak_readout(t, name, v.max[i], tone).w(pair)
    });
    let readouts = button(ui, t, "peaks", "Reset peaks")
        .content(row([max_in, spacer().w(scale).grow(0.0), max_out]))
        .variant(Variant::Ghost)
        .inline()
        .el();
    let [il, ir, ol, or] = v.rails;
    let in_fader = {
        let id = v.p.id(P::Input);
        let name = v.p.name(P::Input);
        let desc = v.p.hints(P::Input).description;
        v.menu.poll_one(ui, P::Input, id);
        let el = fader(
            ui,
            t,
            &mut v.p.bind(P::Input),
            stereo(t, il, ir, muted[0]),
            false,
        )
        .style(fader_style(
            if muted[0] { Tone::Dim } else { Tone::Ink },
            if muted[0] { Tone::Dim } else { Tone::Hairline },
        ))
        .w(pair)
        .el();
        report_hover(
            ui,
            id,
            ParamMeta::new(name, desc, ParamHintFlags::STANDARD),
            |out| out.push_str(&v.p.text(P::Input)),
            None,
        );
        el
    };
    let out_fader = {
        let id = v.p.id(P::Output);
        let name = v.p.name(P::Output);
        let desc = v.p.hints(P::Output).description;
        v.menu.poll_one(ui, P::Output, id);
        let el = fader(
            ui,
            t,
            &mut v.p.bind(P::Output),
            stereo(t, ol, or, muted[1]),
            false,
        )
        .style(fader_style(
            if muted[1] { Tone::Dim } else { Tone::Ink },
            if muted[1] { Tone::Dim } else { Tone::Hairline },
        ))
        .w(pair)
        .el();
        report_hover(
            ui,
            id,
            ParamMeta::new(name, desc, ParamHintFlags::STANDARD),
            |out| out.push_str(&v.p.text(P::Output)),
            None,
        );
        el
    };
    let faders =
        row([in_fader, db_scale(t, &MARKS, FLOOR).w(scale), out_fader]).align(Align::Stretch);
    let toggles = relay_design::meter_toggles_row(
        t,
        [
            meter_toggle(
                ui,
                t,
                v,
                P::MuteInput,
                SPEAKER_OFF,
                SPEAKER,
                Tone::Danger,
                "Mute input",
                pair,
            ),
            meter_toggle(
                ui,
                t,
                v,
                P::Passthrough,
                THRU,
                THRU,
                Tone::Accent,
                "Pass local input to output (THRU)",
                scale,
            ),
            meter_toggle(
                ui,
                t,
                v,
                P::MuteOutput,
                SPEAKER_OFF,
                SPEAKER,
                Tone::Danger,
                "Mute output",
                pair,
            ),
        ],
    );
    relay_design::meters_frame(t, [readouts, faders.basis(0.0).grow(1.0), toggles])
}

#[allow(clippy::too_many_arguments)]
fn meter_toggle(
    ui: &mut Ui,
    t: &Tokens,
    v: &mut Relay,
    param: P,
    on_g: S2Icon,
    off_g: S2Icon,
    active: Tone,
    tip_name: &str,
    w: f32,
) -> El {
    let id = v.p.id(param);
    let param_name = v.p.name(param);
    let desc = v.p.hints(param).description;
    v.menu.poll_one(ui, param, id);
    let on = flip(ui, &mut v.p.bind(param));
    let (variant, tone) = if on {
        (Variant::Solid, active)
    } else {
        (Variant::Soft, Tone::Ink)
    };
    let icon = if on { on_g } else { off_g };
    let el = button(ui, t, id, tip_name)
        .variant(variant)
        .tone(tone)
        .picture(t.size.control, |t, ink| s2_glyph(t, icon, ink, t.size.icon))
        .role("switch")
        .el()
        .w(w)
        .h(t.size.control)
        .tip(tip_name);
    report_hover(
        ui,
        id,
        ParamMeta::new(param_name, desc, ParamHintFlags::MENU),
        |out| out.push_str(if on { "On" } else { "Off" }),
        None,
    );
    el
}

fn default_prefs_path() -> Option<PathBuf> {
    moose_core::prefs::user_config_dir()
        .map(|d| d.join("Matari Audio").join("RELAY").join("prefs.txt"))
}

fn prefs_has_editor_size(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let (mut w, mut h) = (None, None);
    for (k, v) in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
    {
        let Ok(n) = v.trim().parse::<f64>() else {
            continue;
        };
        if !n.is_finite() {
            continue;
        }
        match k.trim() {
            "editor_width" => w = Some(n),
            "editor_height" => h = Some(n),
            _ => {}
        }
    }
    w.is_some_and(|n| n > 0.0) && h.is_some_and(|n| n > 0.0)
}

pub fn editor(params: Arc<RelayParams>) -> Box<dyn Editor> {
    Box::new(build_editor(params, None))
}

fn build_editor(params: Arc<RelayParams>, prefs_path: Option<PathBuf>) -> PluginEditor {
    let (project_size, save_params) = (params.saved_editor_size_override(), Arc::clone(&params));
    let (shared, bridge) = (Arc::clone(&params.link.0), params.link.2.clone());
    let wake = WakeSlot::new();
    let ed = PluginEditor::from_bounds_with_windows(
        "RELAY",
        HOST_BOUNDS,
        move |ctx: PluginContext, wins: EditorWindows| {
            let relay = Relay::new_with_windows(Arc::clone(&params), Some(ctx), wins);
            relay.shell.pages().theme = matari::colors("RELAY", "dark", tokens::spec());
            relay
        },
    )
    .with_wake_slot(wake);
    let (ed, has_prefs) = match prefs_path {
        Some(p) => (
            ed.with_persisted_size_at(p.clone()),
            prefs_has_editor_size(&p),
        ),
        None => (
            ed.with_persisted_size("Matari Audio", "RELAY"),
            default_prefs_path().is_some_and(|p| prefs_has_editor_size(&p)),
        ),
    };
    let ed = ed
        .on_close_size(move |(w, h)| {
            *save_params
                .editor_size
                .write()
                .unwrap_or_else(|e| e.into_inner()) = format!("{w}x{h}")
        })
        .on_wake(move |wake| {
            match &wake {
                Some(w) => bridge.attach_wake(w.clone()),
                None => bridge.cancel_active_edits(),
            }
            *shared.ui_wake.lock().unwrap_or_else(|e| e.into_inner()) =
                wake.map(|w| Box::new(move || w.wake()) as Box<dyn Fn() + Send + Sync>);
        });
    if let Some((w, h)) = project_size {
        ed.with_initial_size(w, h)
    } else if !has_prefs {
        ed.with_initial_size(SIZE.0, SIZE.1)
    } else {
        ed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moose_morf::testing::{Harness, assert_editor_contract, assert_wakes, near};
    use moose_morf::{MorfEditor, NativeButton, NativeEvent, NativeMods, Param, ParentWindow};
    use moose_params::Params as _;
    use morf::host::View as _;
    use morf::prelude::{Button, Buttons, Input, Key, PointerInput, Size, Vec2};
    use morf::renderer::{Pixmap, SoftwareRenderer};
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    fn params() -> Arc<RelayParams> {
        Arc::new(RelayParams::default())
    }
    fn open(size: (u32, u32)) -> Harness<Relay> {
        Harness::new(Relay::new(params(), None), size)
    }
    fn seeded() -> Arc<RelayParams> {
        let p = params();
        p.link.0.set_text(&p.link.0.room, "quiet-dusty-papaya");
        p.link.0.set_text(&p.link.0.password, "hunter2");
        p
    }
    fn age(v: &mut Relay) {
        v.last -= Duration::from_secs(5);
        v.rails
            .iter_mut()
            .for_each(|r| r.held -= Duration::from_secs(5));
    }
    fn assert_px<T: PartialEq + std::fmt::Debug>(label: &str, got: &[T], want: &[T], w: u32) {
        assert_eq!(got.len(), want.len(), "{label}: len");
        if let Some((i, (a, b))) = got.iter().zip(want).enumerate().find(|(_, (a, b))| a != b) {
            let n = got.iter().zip(want).filter(|(a, b)| a != b).count();
            panic!(
                "{label}: ({}, {}): {a:?} != {b:?} ({n} px)",
                i as u32 % w,
                i as u32 / w
            );
        }
    }
    fn ptr_in(at: Vec2, down: bool, pressed: Option<Button>, released: Option<Button>) -> Input {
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
        .into()
    }
    fn center_px(ed: &MorfEditor<Relay>, id: &str, scale: f32) -> (f32, f32) {
        let r = ed
            .driver()
            .ui()
            .rect(id)
            .unwrap_or_else(|| panic!("{id} laid out"));
        ((r.x + r.w / 2.0) * scale, (r.y + r.h / 2.0) * scale)
    }
    fn render_pm(ui: &mut Ui, view: &mut Relay, (w, h): (u32, u32), scale: f32) -> Pixmap {
        ui.begin_frame(Input::default(), Size::new(w as f32, h as f32), 1.0 / 60.0);
        let root = view.build(ui);
        let frame = ui.end_frame(root);
        let (pw, ph) = ((w as f32 * scale) as u32, (h as f32 * scale) as u32);
        let mut pm = Pixmap::new(pw, ph);
        SoftwareRenderer::new(pw, ph).render_scene_scaled(frame.scene, scale, &mut pm);
        pm
    }

    #[test]
    fn layout_fits_from_minimum_to_large() {
        for size in [MIN_SIZE, SIZE, (SIZE.0 * 2, SIZE.1 * 2)] {
            let h = open(size);
            h.assert_inside(&[
                "shell::brand",
                "shell::settings",
                "room",
                "pass",
                "mode:0",
                "mode:1",
                "status-row",
                "meters",
                "peaks",
                "Input",
                "Output",
            ]);
            assert!(
                (h.rect("shell::brand").x - h.rect("status-dot").x).abs() < 1.0,
                "brand sits flush on left pane with no bar inset at {size:?}: brand={:?} status-dot={:?}",
                h.rect("shell::brand"),
                h.rect("status-dot")
            );
            let (settings, meters) = (h.rect("shell::settings"), h.rect("meters"));
            assert!(
                settings.x + settings.w >= meters.x + meters.w - 4.0
                    && settings.x + settings.w <= size.0 as f32,
                "settings sits at the top-right edge of the full-width top bar at {size:?}: settings={settings:?} meters={meters:?}"
            );
            for p in [P::Input, P::Output] {
                let (f, th) = (h.rect(&p.id()), h.rect(&format!("{}::thumb", p.id())));
                assert!(
                    (th.w - f.w).abs() < 0.5 && th.h > 0.0,
                    "{p:?} thumb at {size:?}"
                );
                assert!(((th.y - f.y) / (f.h - th.h) - GAIN.1 / (GAIN.1 - GAIN.0)).abs() < 0.02);
            }
            assert!(h.rect("status-row").x + h.rect("status-row").w <= h.rect("meters").x);
        }
    }

    #[test]
    fn settles_to_idle_and_meters_wake_it() {
        let mut h = open(SIZE);
        assert!(!h.view.wants_frame());
        h.view.changed();
        assert!(!h.view.changed());
        h.view.shared.peaks.push([0.0, 0.0, 0.5, 0.0]);
        assert!(h.view.changed());
        h.frame(Input::default());
        assert!(h.view.wants_frame());
        age(&mut h.view);
        for _ in 0..40 {
            h.view.last -= Duration::from_millis(100);
            h.frame(Input::default());
        }
        assert!(!h.view.wants_frame());
    }

    #[test]
    fn settled_editor_wakes_once_for_link_and_style_changes() {
        let (p, mut v) = (params(), None);
        let shared = Arc::clone(&p.link.0);
        let view = v.insert(Relay::new(Arc::clone(&p), None));
        let mut once = |f: &dyn Fn()| {
            f();
            assert!(view.changed());
            assert!(!view.changed());
        };
        once(&|| ());
        for n in [
            &shared.config,
            &shared.peers,
            &shared.rate,
            &shared.latency,
            &shared.bitrate,
        ] {
            once(&|| _ = n.fetch_add(1, Relaxed));
        }
        once(&|| shared.set_net(Net::Waiting));
        once(&|| *shared.address.lock().unwrap() = "127.0.0.1:17493".into());
        once(&|| *p.standard_ui.write().unwrap() = true);
    }

    #[test]
    fn press_on_handle_drives_the_fader() {
        let mut h = open(SIZE);
        for p in [P::Input, P::Output] {
            let r = h.rect(&format!("{}::thumb", p.id()));
            let at = Vec2::new(r.x + r.w / 2.0, r.y + r.h / 2.0);
            h.press_at(at);
            assert!(h.ui.active(p.id()));
            h.release_at(at);
        }
    }

    #[test]
    fn long_paste_is_capped() {
        let mut h = open(SIZE);
        h.view.shared.set_text(&h.view.shared.room, "");
        h.click("room");
        h.paste(&"x".repeat(FIELD_MAX_CHARS * 4));
        assert_eq!(h.view.room.chars().count(), FIELD_MAX_CHARS);
    }

    #[test]
    fn eye_reveals_password() {
        let mut h = open(SIZE);
        h.view.shared.set_text(&h.view.shared.password, "hunter2");
        h.frame(Input::default());
        assert!(!h.view.local.show_password);
        h.click("pass::action");
        h.frame(Input::default());
        assert!(h.view.local.show_password);
        h.click("pass::action");
        h.frame(Input::default());
        assert!(!h.view.local.show_password && h.view.password == "hunter2");
    }

    #[test]
    fn typing_and_enter_save_the_room() {
        let mut h = open(SIZE);
        h.view.shared.set_text(&h.view.shared.room, "");
        h.click("room");
        h.type_text("jam");
        assert_eq!(h.view.room, "jam");
        h.key(Key::Enter);
        assert_eq!(
            (
                Shared::text(&h.view.shared.room),
                h.view.synced_room.as_str()
            ),
            ("jam".into(), "jam")
        );
    }

    #[test]
    fn empty_fields_show_placeholders_and_settings_button_opens_popup() {
        for standard in [false, true] {
            let p = params();
            p.link.0.set_text(&p.link.0.room, "");
            p.link.0.set_text(&p.link.0.password, "");
            p.set_normalized(P::Mode.into(), 0.0);
            *p.standard_ui.write().unwrap() = standard;
            let mut h = Harness::new(Relay::new(Arc::clone(&p), None), SIZE);
            let mut ui = Ui::default();
            let pm_empty = render_pm(&mut ui, &mut h.view, SIZE, 1.0);
            if let Ok(dir) = std::env::var("RELAY_SNAP_DIR") {
                let look = if standard { "standard" } else { "pixel" };
                moose_test::save_png(
                    &PathBuf::from(dir).join(format!("relay-empty-{look}-14x.png")),
                    pm_empty.data(),
                    SIZE.0,
                    SIZE.1,
                );
            }
            let bg = tokens::load().tone(Tone::Field).to_srgb_rgba8();
            for (id, want_name) in [("room", "Room name"), ("pass", "Password (optional)")] {
                let r = ui.rect(id).unwrap();
                let mut ink_px = 0usize;
                for y in (r.y as u32)..((r.y + r.h) as u32) {
                    for x in (r.x as u32)..((r.x + r.w) as u32) {
                        let i = (y as usize * SIZE.0 as usize + x as usize) * 4;
                        let px = &pm_empty.data()[i..i + 4];
                        if (0..3).any(|c| px[c].abs_diff(bg[c]) > 18) {
                            ink_px += 1;
                        }
                    }
                }
                assert!(
                    ink_px > 20,
                    "{id} ({want_name}, standard={standard}) should paint dimmed placeholder text, got {ink_px} px"
                );
            }

            h.frame(Input::default());
            h.click("shell::settings");
            h.frame(Input::default());
            assert_eq!(h.view.shell.active(), ShellModal::Settings);
            let card = h.rect("settings");
            assert!(
                card.w < SIZE.0 as f32 && card.h < SIZE.1 as f32 && card.x > 10.0 && card.y > 10.0,
                "settings modal should float centered over editor at SIZE: {card:?}"
            );
            let pm_settings = render_pm(&mut ui, &mut h.view, SIZE, 1.0);
            if let Ok(dir) = std::env::var("RELAY_SNAP_DIR") {
                let look = if standard { "standard" } else { "pixel" };
                moose_test::save_png(
                    &PathBuf::from(dir).join(format!("relay-settings-{look}-14x.png")),
                    pm_settings.data(),
                    SIZE.0,
                    SIZE.1,
                );
            }
            h.key(Key::Escape);
            h.frame(Input::default());
            assert_eq!(h.view.shell.active(), ShellModal::None);
        }
    }

    #[test]
    fn snapshot_renders() {
        for (tag, standard, muted, size) in [
            ("pixel-14x", false, false, SIZE),
            ("pixel-muted-14x", false, true, SIZE),
            (
                "pixel-2x",
                false,
                false,
                (DESIGN_SIZE.0 * 2, DESIGN_SIZE.1 * 2),
            ),
            ("standard-14x", true, false, SIZE),
        ] {
            let p = seeded();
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
            .unwrap();
            assert!(ed.tick(1.0 / 60.0).unwrap());
            let px = ed.window().headless_pixels().unwrap();
            if let Ok(dir) = std::env::var("RELAY_SNAP_DIR") {
                moose_test::save_png(
                    &PathBuf::from(dir).join(format!("relay-{tag}.png")),
                    px,
                    size.0,
                    size.1,
                );
            }
            assert!(
                near(
                    &px[..4],
                    &tokens::load().tone(Tone::Surface).to_srgb_rgba8(),
                    2
                ),
                "{tag}: {:?}",
                &px[..4]
            );
            ed.close();
        }
    }

    #[test]
    fn drag_to_scale_zooms_proportionally_and_preserves_hit_testing() {
        let p = params();
        let prefs = std::env::temp_dir().join(format!(
            "relay-drag-{}-{}.txt",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let eb = build_editor(Arc::clone(&p), Some(prefs.clone()));
        assert_eq!(
            (eb.size(), eb.aspect_ratio(), eb.min_size(), eb.max_size()),
            (SIZE, HOST_BOUNDS.aspect_ratio, MIN_SIZE, MAX_SIZE)
        );
        *p.editor_size.write().unwrap() = "880x440".into();
        assert_eq!(build_editor(Arc::clone(&p), Some(prefs)).size(), (880, 440));
        *p.editor_size.write().unwrap() = String::new();
        let view = Relay::new(Arc::clone(&p), None);
        assert_eq!(view.host_bounds(), Some(HOST_BOUNDS));
        let mut ed =
            MorfEditor::open(ParentWindow::Headless, SIZE.0, SIZE.1, 1.0, "RELAY", view).unwrap();
        assert!(ed.tick(1.0 / 60.0).unwrap());
        for (sz, z) in [
            ((440, 220), 1.0),
            ((880, 440), 2.0),
            ((1760, 880), 4.0),
            ((1100, 440), 2.0),
        ] {
            ed.resize(sz.0, sz.1, 1.5);
            assert!(ed.tick(1.0 / 60.0).unwrap() && (ed.driver().zoom() - z).abs() < 1e-3);
        }
        ed.resize(880, 440, 1.5);
        assert!(ed.tick(1.0 / 60.0).unwrap());
        let (scale, m) = ((ed.driver().zoom() * 1.5) as f32, NativeMods::default());
        for (param, val) in [(P::MuteInput, 1.0_f32), (P::Passthrough, 0.0_f32)] {
            let (px, py) = center_px(&ed, &param.id(), scale);
            for ev in [
                NativeEvent::PointerMove(px, py, m),
                NativeEvent::PointerDown(NativeButton::Primary, px, py, m),
            ] {
                ed.window_mut().push_event(ev);
            }
            assert!(ed.tick(1.0 / 60.0).unwrap());
            ed.window_mut()
                .push_event(NativeEvent::PointerUp(NativeButton::Primary, px, py, m));
            assert!(ed.tick(1.0 / 60.0).unwrap());
            let mut edits = Vec::new();
            ed.driver().view().bridge().drain_edits(&mut edits);
            assert_eq!(
                edits,
                vec![
                    moose_morf::ParamEdit::Begin(param),
                    moose_morf::ParamEdit::Set(param, val),
                    moose_morf::ParamEdit::End(param)
                ]
            );
        }
        ed.close();
    }

    #[test]
    fn resize_to_2x_then_shrink_back_to_min_size_succeeds() {
        let (p, sz2) = (params(), (DESIGN_SIZE.0 * 2, DESIGN_SIZE.1 * 2));
        let mut ed = MorfEditor::open(
            ParentWindow::Headless,
            SIZE.0,
            SIZE.1,
            1.0,
            "RELAY",
            Relay::new(Arc::clone(&p), None),
        )
        .unwrap();
        ed.set_declared_min_size(MIN_SIZE);
        ed.set_max_size(Some(MAX_SIZE));
        assert!(ed.tick(1.0 / 60.0).unwrap());
        for (sz, z) in [(sz2, 2.0), (MIN_SIZE, 1.0)] {
            ed.resize(sz.0, sz.1, 1.0);
            assert!(ed.tick(1.0 / 60.0).unwrap());
            assert_eq!((ed.logical_size(), ed.bounded_min_size()), (sz, MIN_SIZE));
            assert!((ed.driver().zoom() - z).abs() < 1e-3);
        }
        ed.close();
        let mut he = editor(Arc::clone(&p));
        assert!(he.set_size(sz2.0, sz2.1) && (he.size(), he.min_size()) == (sz2, MIN_SIZE));
        assert!(he.set_size(MIN_SIZE.0, MIN_SIZE.1) && he.size() == MIN_SIZE);
    }

    #[test]
    fn morf_editor_headless_hidpi_idle_wake_and_gpu_submit() {
        for (logical, scale) in [(SIZE, 1.0_f64), (MIN_SIZE, 2.0_f64), (SIZE, 2.0_f64)] {
            let p = seeded();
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
            .unwrap();
            ed.attach_typed_bridge(&bridge);
            let wake = ed.wake_handle();
            *p.link.0.ui_wake.lock().unwrap() = Some(Box::new(move || wake.wake()));
            assert_editor_contract(
                &mut ed,
                logical,
                scale,
                tokens::load().tone(Tone::Surface).to_srgb_rgba8(),
            );
            assert_eq!(ed.check_size_constraint(100, 50), MIN_SIZE);
            assert_wakes(&mut ed, "bridge param", || {
                bridge.set_from_host(P::Output, 0.25)
            });
            p.set_normalized(P::Input.into(), 0.75);
            assert!(ed.tick(1.0 / 60.0).unwrap() && !ed.tick(1.0 / 60.0).unwrap());
            bridge.push_meter(Peak::OutL as usize, 0.75);
            assert!(
                ed.window_mut().wait_events_timeout(Some(0))
                    && ed.tick(1.0 / 60.0).unwrap()
                    && ed.driver().wants_frame()
            );
            age(ed.driver_mut().view_mut());
            for _ in 0..40 {
                ed.driver_mut().view_mut().last -= Duration::from_millis(100);
                let _ = ed.tick(1.0 / 60.0).unwrap();
            }
            assert!(!ed.driver().wants_frame() && !ed.tick(1.0 / 60.0).unwrap());
            assert_wakes(&mut ed, "link state", || p.link.0.set_net(Net::Waiting));
            ed.run(&AtomicBool::new(true)).unwrap();
            *p.link.0.ui_wake.lock().unwrap() = None;
            ed.close();
        }
    }

    #[test]
    fn about_toggle_and_scroll_full_vs_tiled_redraw_pixel_exact() {
        struct Bench {
            w: u32,
            h: u32,
            ui: Ui,
            view: Relay,
            ret: SoftwareRenderer,
            rpm: Pixmap,
            fpm: Pixmap,
            partial: usize,
        }
        impl Bench {
            fn step(&mut self, label: &str, input: Input) {
                self.ui
                    .begin_frame(input, Size::new(self.w as f32, self.h as f32), 1.0 / 60.0);
                let root = self.view.build(&mut self.ui);
                let frame = self.ui.end_frame(root);
                self.ret
                    .render_scene_scaled(frame.scene, 1.0, &mut self.rpm);
                let area: f32 = self.ret.last_damage_rects().iter().map(|r| r.w * r.h).sum();
                if !self.ret.last_damage_rects().is_empty()
                    && area < f32::from(self.w as u16) * f32::from(self.h as u16) * 0.99
                {
                    self.partial += 1;
                }
                SoftwareRenderer::new(self.w, self.h).render_scene_scaled(
                    frame.scene,
                    1.0,
                    &mut self.fpm,
                );
                assert_px(
                    label,
                    self.rpm.data().as_chunks::<4>().0,
                    self.fpm.data().as_chunks::<4>().0,
                    self.w,
                );
            }
            fn snap(&self, name: &str) {
                if let Ok(d) = std::env::var("RELAY_SNAP_DIR") {
                    moose_test::save_png(
                        &PathBuf::from(d).join(name),
                        self.rpm.data(),
                        self.w,
                        self.h,
                    );
                }
            }
            fn click(&mut self, label: &str, id: &str) {
                let r = self.ui.rect(id).unwrap_or_else(|| panic!("{id}"));
                let at = Vec2::new(r.x + r.w / 2.0, r.y + r.h / 2.0);
                for (s, d, pr, re) in [
                    ("h", false, None, None),
                    ("d", true, Some(Button::Primary), None),
                    ("u", false, None, Some(Button::Primary)),
                ] {
                    self.step(&format!("{label}:{s}"), ptr_in(at, d, pr, re));
                }
                self.step(&format!("{label}:p"), Input::default());
            }
        }
        let (w, h) = MIN_SIZE;
        let mut b = Bench {
            w,
            h,
            ui: Ui::default(),
            view: Relay::new(params(), None),
            ret: SoftwareRenderer::new(w, h),
            rpm: Pixmap::new(w, h),
            fpm: Pixmap::new(w, h),
            partial: 0,
        };
        b.step("init", Input::default());
        b.click("open-about", "shell::brand");
        assert_eq!(b.view.shell.active(), ShellModal::About);
        b.snap("relay-about-pixel-1x.png");
        let nr = b.ui.rect("about.changelog").unwrap();
        let nc = Some(Vec2::new(nr.x + nr.w / 2.0, nr.y + nr.h / 2.0));
        for (i, dy) in [24.0_f32, 32.0, 500.0, -32.0, -500.0]
            .into_iter()
            .enumerate()
        {
            let ptr = PointerInput {
                pos: nc,
                ..PointerInput::default()
            };
            b.step(
                &format!("s-{i}"),
                Input {
                    pointer: ptr,
                    wheel: Vec2::new(0.0, dy),
                    ..Input::default()
                },
            );
            b.step(
                &format!("e-{i}"),
                Input {
                    pointer: ptr,
                    ..Input::default()
                },
            );
        }
        b.click("close", "about.close");
        assert_eq!(b.view.shell.active(), ShellModal::None);
        b.click("reopen", "shell::brand");
        assert_eq!(b.view.shell.active(), ShellModal::About);
        assert!(b.partial > 0, "expected partial-tile damage");

        let mut et = MorfEditor::open(
            ParentWindow::Headless,
            SIZE.0,
            SIZE.1,
            1.0,
            "RELAY-t",
            Relay::new(seeded(), None),
        )
        .unwrap();
        let mut ef = MorfEditor::open(
            ParentWindow::Headless,
            SIZE.0,
            SIZE.1,
            1.0,
            "RELAY-f",
            Relay::new(seeded(), None),
        )
        .unwrap();
        if et.gpu_backend() == moose_morf::GpuActiveBackend::Vulkan {
            let full_px = u64::from(SIZE.0) * u64::from(SIZE.1);
            for e in [&mut et, &mut ef] {
                e.set_present_config(Some(moose_morf::PresentConfig::default()));
                assert!(e.tick(1.0 / 60.0).unwrap());
            }
            let (mut tiled, m, scale) =
                (0usize, NativeMods::default(), et.driver().ui_scale() as f32);
            let mut sync = |lbl: &str,
                            evs: &[NativeEvent],
                            t: &mut MorfEditor<Relay>,
                            f: &mut MorfEditor<Relay>| {
                for ev in evs {
                    t.window_mut().push_event(ev.clone());
                    f.window_mut().push_event(ev.clone());
                }
                f.set_present_config(Some(moose_morf::PresentConfig::default()));
                let _ = t.tick(1.0 / 60.0).unwrap();
                assert!(
                    f.tick(1.0 / 60.0).unwrap()
                        && f.last_gpu_receipt().unwrap().damage_px == full_px
                );
                let td = t.last_gpu_receipt().unwrap().damage_px;
                if td > 0 && td < full_px {
                    tiled += 1;
                }
                #[cfg(target_os = "linux")]
                assert_px(
                    lbl,
                    &t.gpu_presenter_mut()
                        .vulkan_device_mut()
                        .unwrap()
                        .read_target_linear()
                        .unwrap(),
                    &f.gpu_presenter_mut()
                        .vulkan_device_mut()
                        .unwrap()
                        .read_target_linear()
                        .unwrap(),
                    SIZE.0,
                );
            };
            let (ax, ay) = center_px(&et, "shell::brand", scale);
            sync(
                "gpu-open-d",
                &[
                    NativeEvent::PointerMove(ax, ay, m),
                    NativeEvent::PointerDown(NativeButton::Primary, ax, ay, m),
                ],
                &mut et,
                &mut ef,
            );
            sync(
                "gpu-open-u",
                &[NativeEvent::PointerUp(NativeButton::Primary, ax, ay, m)],
                &mut et,
                &mut ef,
            );
            let (nx, ny) = center_px(&et, "about.changelog", scale);
            sync(
                "gpu-hover",
                &[NativeEvent::PointerMove(nx, ny, m)],
                &mut et,
                &mut ef,
            );
            for (n, dy) in [("gpu-s1", -1.0_f32), ("gpu-s2", -1.0)] {
                sync(n, &[NativeEvent::Wheel(0.0, dy, m)], &mut et, &mut ef);
            }
            assert!(et.driver().ui().scroll_y("about.changelog") > 0.0);
            for (n, dy) in [("gpu-u1", 1.0_f32), ("gpu-u2", 1.0)] {
                sync(n, &[NativeEvent::Wheel(0.0, dy, m)], &mut et, &mut ef);
            }
            assert!(et.driver().ui().scroll_y("about.changelog").abs() < 1e-3);
            let (cx, cy) = center_px(&et, "about.close", scale);
            sync(
                "gpu-cls-d",
                &[
                    NativeEvent::PointerMove(cx, cy, m),
                    NativeEvent::PointerDown(NativeButton::Primary, cx, cy, m),
                ],
                &mut et,
                &mut ef,
            );
            sync(
                "gpu-cls-u",
                &[NativeEvent::PointerUp(NativeButton::Primary, cx, cy, m)],
                &mut et,
                &mut ef,
            );
            assert!(et.driver().view().shell.active() == ShellModal::None && tiled > 0);
        }
        et.close();
        ef.close();
    }

    #[test]
    fn a_saved_size_opens_the_window_at_that_size() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let prefs = std::env::temp_dir().join(format!(
            "relay-prefs-{}-{}.txt",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _c = Cleanup(prefs.clone());
        let _ = std::fs::remove_file(&prefs);
        for (txt, proj, want) in [
            (None, None, SIZE),
            (
                Some("editor_width = 880\neditor_height = 440\n"),
                None,
                (880, 440),
            ),
            (
                Some("editor_width = 440\neditor_height = 220\n"),
                None,
                MIN_SIZE,
            ),
            (
                Some("editor_width = 440\neditor_height = 220\n"),
                Some("880x440"),
                (880, 440),
            ),
            (Some("editor_width = 0\neditor_height = -120\n"), None, SIZE),
            (
                Some(
                    "# editor_width = 880\neditor_width = 880\neditor_height = 440\neditor_width = 0\n",
                ),
                None,
                SIZE,
            ),
        ] {
            if let Some(s) = txt {
                std::fs::write(&prefs, s).unwrap();
            }
            let pp = params();
            if let Some(s) = proj {
                *pp.editor_size.write().unwrap() = s.into();
            }
            assert_eq!(
                build_editor(pp, Some(prefs.clone())).size(),
                want,
                "{txt:?} {proj:?}"
            );
        }
    }

    #[test]
    fn meter_icon_toggle_preserves_keyboard_focus_ring_when_toggled_and_untoggled() {
        use morf_kit::Value as _;
        let (scale, pw) = (2.0_f32, SIZE.0 * 2);
        let px_near = |a: [u8; 4], b: [u8; 4], tol: u8| (0..3).all(|c| a[c].abs_diff(b[c]) <= tol);
        let sample = |pm: &Pixmap, x: f32, y: f32| -> [u8; 4] {
            let i = (y.round() as usize * pw as usize + x.round() as usize) * 4;
            pm.data()[i..i + 4].try_into().unwrap()
        };
        for standard in [false, true] {
            for param in [P::MuteInput, P::Passthrough, P::MuteOutput] {
                for toggled in [false, true] {
                    let p = params();
                    *p.standard_ui.write().unwrap() = standard;
                    p.set_normalized(param.into(), f64::from(u8::from(toggled)));
                    let (mut view, mut ui) = (Relay::new(p, None), Ui::default());
                    let (id, t) = (view.p.bind(param).hit_id(), &tokens::load());
                    let want = t.tone(t.chrome.focus_ring).to_srgb_rgba8();
                    let idle = render_pm(&mut ui, &mut view, SIZE, scale);
                    let r = ui.rect(id).unwrap();
                    let inset = !toggled;
                    let dy = if inset { 0.75 } else { -0.75 };
                    let (sx, sy) = ((r.x + (r.w * 0.2).max(4.5)) * scale, (r.y + dy) * scale);
                    let before = sample(&idle, sx, sy);
                    ui.focus(id);
                    let focused = render_pm(&mut ui, &mut view, SIZE, scale);
                    let after = sample(&focused, sx, sy);
                    assert!(ui.focus_visible(id) && ui.rect(id) == Some(r));
                    assert!(
                        !px_near(before, after, 12) && px_near(after, want, 24),
                        "{param:?} ({standard}, {toggled}): {before:?} -> {after:?} want {want:?}"
                    );
                }
            }
        }
    }

    fn info_strip_text(h: &Harness<Relay>) -> String {
        let strip = h.rect(INFO_STRIP);
        h.ui.scene()
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                morf::renderer::PaintCmd::Text { rect, text, .. } => {
                    let cx = rect.x + rect.w * 0.5;
                    let cy = rect.y + rect.h * 0.5;
                    let inside = cx >= strip.x - 1.0
                        && cx <= strip.x + strip.w + 1.0
                        && cy >= strip.y - 1.0
                        && cy <= strip.y + strip.h + 1.0;
                    inside.then_some(text.as_str())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn rect_center(r: morf::Rect) -> Vec2 {
        Vec2::new(r.x + r.w * 0.5, r.y + r.h * 0.5)
    }

    fn hover_at(h: &mut Harness<Relay>, pos: Vec2) {
        h.frame(
            PointerInput {
                pos: Some(pos),
                ..PointerInput::default()
            }
            .into(),
        );
    }

    fn right_click(h: &mut Harness<Relay>, pos: Vec2) {
        h.frame(
            PointerInput {
                pos: Some(pos),
                down: Buttons::SECONDARY,
                pressed: Some(Button::Secondary),
                ..PointerInput::default()
            }
            .into(),
        );
        h.frame(
            PointerInput {
                pos: Some(pos),
                released: Some(Button::Secondary),
                ..PointerInput::default()
            }
            .into(),
        );
    }

    fn land(h: &mut Harness<Relay>) -> Vec<moose_morf::ParamEdit<P>> {
        let mut edits = Vec::new();
        h.view.bridge().drain_edits(&mut edits);
        for edit in &edits {
            if let moose_morf::ParamEdit::Set(param, v) = *edit {
                h.view.params.set_normalized(param.into(), f64::from(v));
            }
        }
        edits
    }

    fn send_keys(
        h: &mut Harness<Relay>,
        keys: &[Key],
        mods: Mods,
    ) -> Vec<moose_morf::ParamEdit<P>> {
        use morf::prelude::KeyPress;
        h.frame(Input {
            keys: keys
                .iter()
                .copied()
                .map(|key| KeyPress { key, mods })
                .collect(),
            ..Input::default()
        });
        let mut edits = land(h);
        h.frame(Input::default());
        edits.extend(land(h));
        edits
    }

    #[test]
    fn info_strip_updates_on_frame_zero_hover_and_returns_to_idle() {
        let mut h = open(SIZE);
        h.frame(Input::default());

        let strip = h.rect(INFO_STRIP);
        assert!(
            (16.0..=32.0).contains(&strip.h),
            "info_strip should be a single compact footer line, got {}px",
            strip.h
        );
        let idle = info_strip_text(&h);
        assert!(
            idle.contains("Hover any control"),
            "unhovered info_strip must render idle text, got: {idle:?}"
        );

        let in_pos = rect_center(h.rect(&P::Input.id()));
        hover_at(&mut h, in_pos);
        let in_info = info_strip_text(&h);
        assert!(
            in_info.contains("Input") && in_info.contains("0.0 dB"),
            "hovering Input fader must populate info_strip on Frame 0, got: {in_info:?}"
        );

        let out_pos = rect_center(h.rect(&P::Output.id()));
        hover_at(&mut h, out_pos);
        let out_info = info_strip_text(&h);
        assert!(
            out_info.contains("Output") && out_info.contains("0.0 dB"),
            "hovering Output fader must populate info_strip on Frame 0, got: {out_info:?}"
        );

        let mute_pos = rect_center(h.rect(&P::MuteInput.id()));
        hover_at(&mut h, mute_pos);
        let mute_info = info_strip_text(&h);
        assert!(
            mute_info.contains("Mute input") && mute_info.contains("Off"),
            "hovering Mute input toggle must populate info_strip on Frame 0, got: {mute_info:?}"
        );

        let mode_pos = rect_center(h.rect("mode:1"));
        hover_at(&mut h, mode_pos);
        let mode_info = info_strip_text(&h);
        assert!(
            mode_info.contains("Mode"),
            "hovering Mode choice must populate info_strip on Frame 0, got: {mode_info:?}"
        );

        h.frame(Input::default());
        let after_idle = info_strip_text(&h);
        assert!(
            after_idle.contains("Hover any control"),
            "unhovered info_strip must return to idle text, got: {after_idle:?}"
        );
    }

    #[test]
    fn param_menu_copy_paste_reset_shift_f10_escape_and_modal_isolation() {
        let p = params();
        p.set_normalized(P::Output.into(), 0.25);
        let mut h = Harness::new(Relay::new(Arc::clone(&p), None), SIZE);
        h.frame(Input::default());

        let out_pos = rect_center(h.rect(&P::Output.id()));
        let in_pos = rect_center(h.rect(&P::Input.id()));
        let out_norm = h.view.p.norm(P::Output);

        // 1. Right-click Output (off default -> Reset enabled): Down 1 = Reset, Down 2 = Copy Value.
        right_click(&mut h, out_pos);
        assert!(
            h.ui.rect(PARAM_MENU_POPUP).is_some(),
            "right-clicking Output fader must open shared param_menu"
        );
        assert!(h.view.claims_key(&Key::Escape, Mods::default()));
        assert!(h.view.claims_key(&Key::Down, Mods::default()));
        send_keys(&mut h, &[Key::Down, Key::Down, Key::Enter], Mods::default());
        let clip = morf_kit_controls::copied_param(&mut h.ui);
        assert!(
            clip.is_some_and(|(n, _)| (n - out_norm).abs() < 1e-4),
            "Copy Value must populate shared ParamClipboard, got {clip:?}"
        );

        // 2. Right-click Input (at default -> Reset disabled): Down 1 = Copy, Down 2 = Paste.
        let _ = land(&mut h);
        right_click(&mut h, in_pos);
        assert!(h.ui.rect(PARAM_MENU_POPUP).is_some());
        let paste_edits = send_keys(&mut h, &[Key::Down, Key::Down, Key::Enter], Mods::default());
        assert!(
            paste_edits.contains(&moose_morf::ParamEdit::Begin(P::Input))
                && paste_edits.contains(&moose_morf::ParamEdit::End(P::Input)),
            "Paste Value must emit atomic Begin/Set/End host bracket: {paste_edits:?}"
        );
        assert!(
            (h.view.p.norm(P::Input) - out_norm).abs() < 1e-4,
            "Paste Value must copy Output norm onto Input"
        );

        // 3. Right-click Output (still off default) -> Down 1 = Reset to Default -> 0.0 dB.
        let default_norm = h.view.p.default_norm(P::Output);
        right_click(&mut h, out_pos);
        assert!(h.ui.rect(PARAM_MENU_POPUP).is_some());
        send_keys(&mut h, &[Key::Down, Key::Enter], Mods::default());
        assert!(
            (h.view.p.norm(P::Output) - default_norm).abs() < 1e-4,
            "Reset to Default must restore Output to 0.0 dB"
        );

        // 4. Focus Input + Shift+F10 opens param_menu; Escape dismisses it cleanly.
        assert!(h.view.claims_key(
            &Key::F(10),
            Mods {
                shift: true,
                ..Mods::default()
            }
        ));
        h.ui.focus(h.view.p.id(P::Input));
        h.frame(Input::default());
        send_keys(
            &mut h,
            &[Key::F(10)],
            Mods {
                shift: true,
                ..Mods::default()
            },
        );
        assert!(
            h.ui.rect(PARAM_MENU_POPUP).is_some(),
            "Shift+F10 on focused Input fader must open shared param_menu"
        );
        send_keys(&mut h, &[Key::Escape], Mods::default());
        assert!(
            h.ui.rect(PARAM_MENU_POPUP).is_none(),
            "Escape must dismiss param_menu"
        );

        // 5. Opening shell settings modal isolates and closes param_menu.
        right_click(&mut h, out_pos);
        assert!(h.ui.rect(PARAM_MENU_POPUP).is_some());
        h.view.toggle_shell(ShellModal::Settings);
        h.frame(Input::default());
        assert_eq!(h.view.shell.active(), ShellModal::Settings);
        assert!(
            h.ui.rect(PARAM_MENU_POPUP).is_none(),
            "opening shell modal must close param_menu"
        );
    }

    #[test]
    fn min_size_and_default_fit_with_info_strip() {
        for size in [MIN_SIZE, SIZE] {
            for hosting in [false, true] {
                let p = seeded();
                p.link.0.hosting.store(hosting, Relaxed);
                if hosting {
                    p.link.0.set_net(Net::Internet);
                    p.link.0.peers.store(2, Relaxed);
                }
                let h = Harness::new(Relay::new(p, None), size);
                h.assert_inside(&[
                    "shell::brand",
                    "shell::settings",
                    "room",
                    "pass",
                    "status-row",
                    "meters",
                    "Input",
                    "Output",
                    "shell::footer-seam",
                    INFO_STRIP,
                ]);
                if hosting {
                    h.assert_inside(&["link", "copy"]);
                }
                let strip = h.rect(INFO_STRIP);
                let status = h.rect("status-row");
                let meters = h.rect("meters");
                let out_fader = h.rect("Output");
                assert!(
                    (16.0..=32.0).contains(&strip.h),
                    "hosting={hosting} @ {size:?}: info_strip height {}",
                    strip.h
                );
                assert!(
                    out_fader.h >= 24.0,
                    "hosting={hosting} @ {size:?}: fader height too cramped: {out_fader:?}"
                );
                assert!(
                    status.y + status.h <= strip.y + 0.5,
                    "hosting={hosting} @ {size:?}: status-row {status:?} overlaps info_strip {strip:?}"
                );
                assert!(
                    meters.y + meters.h <= strip.y + 0.5,
                    "hosting={hosting} @ {size:?}: meters {meters:?} overlaps info_strip {strip:?}"
                );
            }
        }
    }

    #[test]
    fn mic_button_is_always_present_and_microphones_panel_fits_named_sources() {
        use relay_core::Talker;
        // 1. Mic button is visible in Off, Host, and Guest states.
        for (mode, hosting) in [(0.0_f64, false), (0.5, true), (0.5, false)] {
            let p = seeded();
            p.set_normalized(P::Mode.into(), mode);
            p.link.0.hosting.store(hosting, Relaxed);
            let mut h = Harness::new(Relay::new(Arc::clone(&p), None), MIN_SIZE);
            let mics_btn = h.rect("mics");
            assert!(
                mics_btn.w > 0.0 && mics_btn.h > 0.0,
                "mics button missing/empty for mode={mode} hosting={hosting}: {mics_btn:?}"
            );
            h.click("mics");
            let panel = h.rect("microphones");
            assert!(
                panel.h >= 110.0,
                "microphones panel too short for readable names at MIN_SIZE: {panel:?}"
            );
        }

        // 2. Host + Guest named sources render cleanly without overlapping info_strip.
        for (tag, hosting) in [("mics-host-14x", true), ("mics-guest-14x", false)] {
            let p = seeded();
            p.set_normalized(P::Mode.into(), 0.5);
            p.link.0.hosting.store(hosting, Relaxed);
            p.link.0.set_net(Net::Internet);
            p.link.0.peers.store(4, Relaxed);
            *p.link.0.talkers.lock().unwrap() = vec![
                Talker {
                    id: "0".into(),
                    slot: 1,
                    name: "Andrew".into(),
                    plugin: true,
                    stereo: true,
                    active: true,
                    peak: [0.65, 0.55],
                    gain_db: 0.0,
                    muted: false,
                },
                Talker {
                    id: "1".into(),
                    slot: 2,
                    name: "Lepepe67".into(),
                    plugin: false,
                    stereo: false,
                    active: true,
                    peak: [0.45, 0.45],
                    gain_db: -3.0,
                    muted: false,
                },
                Talker {
                    id: "2".into(),
                    slot: 3,
                    name: "Camila".into(),
                    plugin: false,
                    stereo: false,
                    active: false,
                    peak: [0.0, 0.0],
                    gain_db: 0.0,
                    muted: true,
                },
                Talker {
                    id: "3".into(),
                    slot: 4,
                    name: String::new(),
                    plugin: false,
                    stereo: false,
                    active: true,
                    peak: [0.3, 0.3],
                    gain_db: 2.5,
                    muted: false,
                },
            ];
            let mut h = Harness::new(Relay::new(Arc::clone(&p), None), SIZE);
            h.click("mics");
            let panel = h.rect("microphones");
            let strip = h.rect(INFO_STRIP);
            assert!(
                panel.y + panel.h <= strip.y + 0.5,
                "{tag}: panel {panel:?} overlaps info_strip {strip:?}"
            );
            // Verify strip tooltips are registered via explicit bounded IDs.
            let first_strip = h.rect("strip-0");
            assert!(
                first_strip.w > 0.0 && first_strip.h > 0.0,
                "{tag}: first strip must have registered hit rect for tooltip: {first_strip:?}"
            );
            if !hosting {
                let list = h.rect("microphones-list");
                assert!(
                    list.w > 0.0 && list.h > 0.0,
                    "{tag}: guest scroll list must have explicit id for MORF scroll_x: {list:?}"
                );
            }
            if let Ok(dir) = std::env::var("RELAY_SNAP_DIR") {
                let mut ui = Ui::new(morf::Look::default());
                let pm = render_pm(&mut ui, &mut h.view, SIZE, 1.0);
                moose_test::save_png(
                    &PathBuf::from(dir).join(format!("relay-{tag}.png")),
                    pm.data(),
                    SIZE.0,
                    SIZE.1,
                );
            }
        }
    }

    moose_morf::ui_contract!(|| {
        let params = Arc::new(RelayParams::default());
        (build_editor(Arc::clone(&params), None), params)
    });
}
