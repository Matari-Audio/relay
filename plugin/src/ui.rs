//! RELAY's editor on MORF 2's unified DSL: `ThemeSpec -> ColorTokens`, flat header bar +
//! `plugin_shell`, `text_field` (`Commit::Settled`), `choice`, borderless tonal containers,
//! IN/OUT meters with gain faders, return-source strips, and the unified shell overlay.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use moose_core::editor::{Editor, PluginContext};
use moose_morf::kit::{append_plugin_utm, open_url, sync_diagnostics_setting};
use moose_morf::{
    Backdrop, EditorWindows, Params, Placement, PluginEditor, PopupWindowHost, PopupWindowSpec,
    supports_native_popups,
};
use morf::prelude::{Align, El, HostBounds, Justify, Key, Len, Mods, Size, Ui, row, spacer};
use morf::theme::ColorTokens;
use morf_kit::{
    Bind, Face, Ranged, Tokens, Tone, Type, activated, container, dot, flip, ink_text, label,
    vertical_label,
};
use morf_kit_controls::{FaderStyle, Variant, button, choice, fader, s2_glyph, stepped};
use morf_kit_data::studio_fonts::use_studio_fonts;
use morf_kit_data::{Ballistics, S2Icon, db_scale, meter, peak_readout, stereo, stereo_w};
use morf_kit_entry::{Commit, field, text_field};
use morf_kit_overlay::clamped_modal_bounds;
use morf_kit_shell::{
    AboutState, ActivityItem, ActivitySeverity, BuildInfo, CopyFlash, DiagnosticsAction,
    DiagnosticsMetrics, DiagnosticsSpec, DiagnosticsState, PluginShellOverlay, ReportTarget,
    ShellModal, diagnostics_opt_out_row, diagnostics_panel, matari, parse_changelog, plugin_shell,
};
use relay_core::{Net, Peak, Shared};
use relay_design::icon::{
    CHECK, COPY, EYE, EYE_OFF, HASH, LINK, LOCK, MIC, MIC_OFF, REFRESH, SETTINGS, SPEAKER,
    SPEAKER_OFF, THRU, WIFI,
};
use relay_design::tokens;
pub(crate) use relay_design::{DESIGN_SIZE, MAX_SIZE, MIN_SIZE, SIZE};

use crate::{P, RelayParams};

pub(crate) const HOST_BOUNDS: HostBounds = HostBounds::new(DESIGN_SIZE, MIN_SIZE)
    .with_max(MAX_SIZE)
    .with_aspect_ratio(DESIGN_SIZE.0, DESIGN_SIZE.1)
    .with_fit_scale(4.0);

const FLOOR: f32 = -60.0;
const GAIN: (f32, f32) = (-24.0, 12.0);
const FIELD_MAX_CHARS: usize = 64;
const MARKS: [i32; 4] = [0, -12, -24, -48];
const UNITY: f64 = -GAIN.0 as f64 / (GAIN.1 - GAIN.0) as f64;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PopupKey {
    Shell,
}

const POPUP_SIZE: (u32, u32) = (480, 280);
const POPUP_MIN_SIZE: (u32, u32) = (400, 220);

fn popup_title(modal: ShellModal) -> &'static str {
    match modal {
        ShellModal::About => "RELAY — About",
        ShellModal::Settings => "RELAY — Settings",
        ShellModal::Diagnostics => "RELAY — Diagnostics",
        ShellModal::None | ShellModal::License => "RELAY",
    }
}

fn popup_spec(modal: ShellModal) -> PopupWindowSpec {
    PopupWindowSpec::new(popup_title(modal), POPUP_SIZE)
        .min_size(POPUP_MIN_SIZE)
        .resizable(true)
        .placement(Placement::Centered)
        .backdrop(Backdrop::Opaque)
        .focus(true)
}

fn is_shell_dialog(modal: ShellModal) -> bool {
    matches!(
        modal,
        ShellModal::About | ShellModal::Settings | ShellModal::Diagnostics
    )
}

struct PopupState {
    active: Option<ShellModal>,
    about_state: AboutState,
    diag_state: DiagnosticsState,
    diagnostics_enabled: bool,
    #[cfg(test)]
    changelog_override: Option<String>,
}

impl Default for PopupState {
    fn default() -> Self {
        Self {
            active: None,
            about_state: AboutState::default(),
            diag_state: DiagnosticsState::default(),
            diagnostics_enabled: sync_diagnostics_setting(None),
            #[cfg(test)]
            changelog_override: None,
        }
    }
}

struct Local {
    shell: PluginShellOverlay,
    mic_panel: bool,
    show_password: bool,
    show_address: bool,
    copied: CopyFlash,
    live: bool,
    mic_scroll: usize,
}

impl Default for Local {
    fn default() -> Self {
        Self {
            shell: PluginShellOverlay::new(),
            mic_panel: false,
            show_password: false,
            show_address: false,
            copied: CopyFlash::default(),
            live: false,
            mic_scroll: 0,
        }
    }
}

pub(crate) struct Relay {
    params: Arc<RelayParams>,
    shared: Arc<Shared>,
    p: Params<P>,
    tokens: Tokens,
    colors: ColorTokens,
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
    wins: EditorWindows,
    popups: PopupWindowHost<PopupKey>,
    popup_state: Rc<RefCell<PopupState>>,
    last_dialog_active: Option<ShellModal>,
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
        let colors = tokens.color_tokens();
        let now = Instant::now();
        let popups = PopupWindowHost::new(supports_native_popups(&wins));
        Self {
            synced_room: room.clone(),
            synced_password: password.clone(),
            room,
            password,
            p: Params::new(params.clone(), params.link.2.clone(), ctx),
            params,
            shared,
            tokens,
            colors,
            last: now,
            rails: [Ballistics::new(FLOOR); 4],
            last_bridge_meters: [0; 4],
            peaks: [0.0; 4],
            mic_rails: HashMap::new(),
            link: None,
            epoch: u64::MAX,
            max: [0.0; 2],
            local: Local::default(),
            wins,
            popups,
            popup_state: Rc::new(RefCell::new(PopupState::default())),
            last_dialog_active: None,
        }
    }

    fn native_popups_active(&self) -> bool {
        supports_native_popups(&self.wins) && self.popups.is_native_active()
    }

    fn active_dialog(&self) -> Option<ShellModal> {
        self.popup_state.borrow().active.or_else(|| {
            let active = self.local.shell.active();
            active.is_open().then_some(active)
        })
    }

    fn drain_popup_closes(&mut self) -> bool {
        if self.popups.take_closed().contains(&PopupKey::Shell) {
            self.popup_state.borrow_mut().active = None;
            self.local.shell.close();
            return true;
        }
        false
    }

    fn close_dialogs(&mut self) {
        self.popup_state.borrow_mut().active = None;
        self.local.shell.close();
    }

    fn toggle_dialog(&mut self, modal: ShellModal) {
        let _ = self.popups.poll(&self.wins);
        let _ = self.drain_popup_closes();
        if self.native_popups_active() {
            let mut st = self.popup_state.borrow_mut();
            if st.active == Some(modal) {
                st.active = None;
            } else {
                st.active = Some(modal);
                st.diagnostics_enabled = sync_diagnostics_setting(None);
                self.local.mic_panel = false;
                self.popups.raise(PopupKey::Shell);
            }
            self.local.shell.close();
        } else {
            self.popup_state.borrow_mut().active = None;
            self.local.shell.toggle(modal);
            if self.local.shell.is_open() {
                self.local.mic_panel = false;
                self.popup_state.borrow_mut().diagnostics_enabled = sync_diagnostics_setting(None);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn bridge(&self) -> &moose_morf::TypedBridge<P> {
        self.p.bridge()
    }
}

struct RelayDialogView {
    params: Arc<RelayParams>,
    shared: Arc<Shared>,
    tokens: Tokens,
    colors: ColorTokens,
    state: Rc<RefCell<PopupState>>,
    last_active: Option<ShellModal>,
    last_link: Option<String>,
}

impl RelayDialogView {
    fn wake_main(&self) {
        if let Some(wake) = self
            .shared
            .ui_wake
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            wake();
        }
    }
}

impl morf::host::View for RelayDialogView {
    fn build(&mut self, ui: &mut Ui) -> El {
        let t = &self.tokens;
        ui.set_color_tokens(&self.colors);
        use_studio_fonts(ui);
        let esc = ui.key_down(Key::Escape);
        let active = self.state.borrow().active.unwrap_or(ShellModal::None);
        let body = if is_shell_dialog(active) {
            let mut st = self.state.borrow_mut();
            let sc = build_shell_content(ui, t, active, &self.params, &self.shared, &mut st);
            if esc || !sc.keep_open {
                st.active = None;
                drop(st);
                self.wake_main();
            } else if let Some(tab) = sc.next_tab
                && tab != active
            {
                st.active = Some(tab);
                drop(st);
                self.wake_main();
            }
            sc.compose(t, true).0
        } else {
            if esc {
                self.state.borrow_mut().active = None;
                self.wake_main();
            }
            spacer()
        };
        self.last_active = self.state.borrow().active;
        relay_design::dialog_frame(t, body)
    }

    fn changed(&mut self) -> bool {
        let active = self.state.borrow().active;
        let standard = *self
            .params
            .standard_ui
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let link = link_state(&self.shared, standard);
        let changed = active != self.last_active || self.last_link.as_ref() != Some(&link);
        self.last_active = active;
        self.last_link = Some(link);
        changed
    }

    fn wants_frame(&self) -> bool {
        let st = self.state.borrow();
        st.about_state.is_copied() || st.diag_state.is_copied()
    }

    fn claims_key(&self, key: &Key, _mods: Mods) -> bool {
        matches!(key, Key::Escape)
    }

    fn min_size(&self) -> Size {
        Size::new(POPUP_MIN_SIZE.0 as f32, POPUP_MIN_SIZE.1 as f32)
    }
}

impl morf::host::View for Relay {
    fn build(&mut self, ui: &mut Ui) -> El {
        build(ui, self)
    }

    fn changed(&mut self) -> bool {
        let popup_poll = self.popups.poll(&self.wins);
        let popup_closed = self.drain_popup_closes();
        let dialog_active = self.popup_state.borrow().active;
        let dialog_changed = dialog_active != self.last_dialog_active;
        self.last_dialog_active = dialog_active;
        let dirty = self.p.bridge().take_dirty();
        let link = link_state(&self.shared, *self.params.standard_ui.read().unwrap());
        let epoch = self.params.output.parameter_edit_epoch();
        let changed = dirty
            || popup_poll
            || popup_closed
            || dialog_changed
            || self.link.as_ref() != Some(&link)
            || epoch != self.epoch;
        (self.link, self.epoch) = (Some(link), epoch);
        self.shared.peaks.take_into(&mut self.peaks);
        changed || self.peaks.iter().any(|&p| p != 0.0)
    }

    fn wants_frame(&self) -> bool {
        let mut rails = self.rails.iter().chain(self.mic_rails.values().flatten());
        let st = self.popup_state.borrow();
        self.local.live
            || self.local.copied.active()
            || st.about_state.is_copied()
            || st.diag_state.is_copied()
            || rails.any(Ballistics::animating)
    }

    fn cancel(&mut self, _ui: &mut Ui) {
        self.p.cancel();
    }
    fn host_bounds(&self) -> Option<HostBounds> {
        Some(HOST_BOUNDS)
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
    let _ = v.popups.poll(&v.wins);
    let _ = v.drain_popup_closes();
    let t = v.tokens.clone();
    let t = &t;
    ui.set_color_tokens(&v.colors);
    use_studio_fonts(ui);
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
        let labels = [510, 192, 128, 64].map(|cap| format!("{rate}{cap}k"));
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        stepped(ui, t, &mut v.p.bind(P::Quality), &refs)
            .face(Face::Mono)
            .ty(Type::Micro)
            .inline()
            .el()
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
    let talk = (picked == 1).then(|| {
        if activated(ui, "mics") {
            v.local.mic_panel = !v.local.mic_panel;
            if v.local.mic_panel {
                v.close_dialogs();
            }
        }
        let b = button(ui, t, "mics", "Audio source levels")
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
        let el = if sources > 0 {
            let ink = b.ink();
            b.content(container::strip_nowrap(
                t,
                [
                    s2_glyph(t, MIC, ink, t.size.icon),
                    ink_text(t, sources.to_string(), Type::Caption, Face::Mono, ink),
                ],
            ))
            .el()
        } else {
            b.picture(t.size.control, |t, ink| s2_glyph(t, MIC, ink, t.size.icon))
                .el()
        };
        el.tip("Audio source levels")
    });

    let (title, about_clicked) = matari::title(ui, t, "shell::brand", "RELAY");
    if about_clicked {
        v.toggle_dialog(ShellModal::About);
    }

    let settings_open = v.active_dialog() == Some(ShellModal::Settings);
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
        v.toggle_dialog(ShellModal::Settings);
    }
    let mut top_start = Vec::with_capacity(3);
    top_start.push(title);
    top_start.push(mode_switch.el);
    top_start.extend(talk);
    let top_bar = relay_design::top_bar(t, top_start, [settings_btn.el().tip("Settings")]);

    let body = if picked == 1 && v.local.mic_panel {
        microphones(ui, t, v)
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
    let want_native = v
        .popup_state
        .borrow()
        .active
        .filter(|&m| is_shell_dialog(m));
    let overlay = if let Some(modal) = want_native {
        let (params, shared, tokens, colors, state) = (
            Arc::clone(&v.params),
            Arc::clone(&shared),
            v.tokens.clone(),
            v.colors,
            Rc::clone(&v.popup_state),
        );
        let native_ok = v
            .popups
            .sync(&v.wins, &[(PopupKey::Shell, popup_spec(modal))], |_| {
                Box::new(RelayDialogView {
                    params: Arc::clone(&params),
                    shared: Arc::clone(&shared),
                    tokens: tokens.clone(),
                    colors,
                    state: Rc::clone(&state),
                    last_active: Some(modal),
                    last_link: None,
                })
            });
        if native_ok {
            v.local.shell.close();
            None
        } else {
            // Automatic fallback when native popups are unsupported or refused.
            v.popup_state.borrow_mut().active = None;
            v.local.shell.open(modal);
            build_shell_overlay(ui, t, v, &shared)
        }
    } else {
        let _ = v.popups.sync(&v.wins, &[], |_| unreachable!());
        build_shell_overlay(ui, t, v, &shared)
    };
    v.last_dialog_active = v.popup_state.borrow().active;
    plugin_shell("shell", relay_design::stage(t, left, meters))
        .top(top_bar)
        .seams()
        .overlay(overlay)
        .el(ui, t)
}

fn microphones(ui: &mut Ui, t: &Tokens, v: &mut Relay) -> El {
    let shared = Arc::clone(&v.shared);
    let mut talkers = shared.talkers.lock().unwrap();
    let now = Instant::now();
    let dt = now.duration_since(v.last).as_secs_f32().min(0.1);
    v.mic_rails
        .retain(|id, _| talkers.iter().any(|tk| &tk.id == id));
    let (gap, strip_w) = (t.space.xxs, relay_design::strip_w(t));
    let visible = ((ui.rect("microphones").map_or(f32::INFINITY, |r| r.w) + gap) / (strip_w + gap))
        .floor()
        .max(1.0) as usize;
    let wheel = ui.wheel_over("microphones");
    let delta = if wheel.y.abs() > wheel.x.abs() {
        wheel.y
    } else {
        wheel.x
    };
    let scroll = &mut v.local.mic_scroll;
    *scroll = if delta > 0.0 {
        scroll.saturating_add(1)
    } else if delta < 0.0 {
        scroll.saturating_sub(1)
    } else {
        *scroll
    }
    .min(talkers.len().saturating_sub(visible));

    let strips: Vec<El> = talkers
        .iter_mut()
        .skip(*scroll)
        .take(visible)
        .map(|tk| {
            let name = if tk.name.is_empty() {
                format!("Listener {}", tk.slot)
            } else {
                tk.name.clone()
            };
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
            let mut value = Ranged::new(format!("mic-{}", tk.id), &mut gain, GAIN.0..=GAIN.1)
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
        })
        .collect();
    if strips.is_empty() {
        label(t, "Audio sources appear when peers connect.")
            .tone(Tone::Dim)
            .el()
            .grow(1.0)
    } else {
        relay_design::strip_frame(t, strips).grow(1.0)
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
    let mut rail = |ui: &mut Ui, p, l, r, m| {
        fader(ui, t, &mut v.p.bind(p), stereo(t, l, r, m), false)
            .style(fader_style(
                if m { Tone::Dim } else { Tone::Ink },
                if m { Tone::Dim } else { Tone::Hairline },
            ))
            .w(pair)
            .el()
    };
    let faders = row([
        rail(ui, P::Input, il, ir, muted[0]),
        db_scale(t, &MARKS, FLOOR).w(scale),
        rail(ui, P::Output, ol, or, muted[1]),
    ])
    .align(Align::Stretch);
    let toggles = relay_design::meter_toggles_row(
        t,
        [
            meter_toggle(
                ui,
                t,
                &mut v.p.bind(P::MuteInput),
                SPEAKER_OFF,
                SPEAKER,
                Tone::Danger,
                "Mute input",
                pair,
            ),
            meter_toggle(
                ui,
                t,
                &mut v.p.bind(P::Passthrough),
                THRU,
                THRU,
                Tone::Accent,
                "Pass local input to output (THRU)",
                scale,
            ),
            meter_toggle(
                ui,
                t,
                &mut v.p.bind(P::MuteOutput),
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
    v: &mut impl morf_kit::Value,
    on_g: S2Icon,
    off_g: S2Icon,
    active: Tone,
    name: &str,
    w: f32,
) -> El {
    let id = v.hit_id();
    let on = flip(ui, v);
    let (variant, tone) = if on {
        (Variant::Solid, active)
    } else {
        (Variant::Soft, Tone::Ink)
    };
    let icon = if on { on_g } else { off_g };
    button(ui, t, id, name)
        .variant(variant)
        .tone(tone)
        .picture(t.size.control, |t, ink| s2_glyph(t, icon, ink, t.size.icon))
        .role("switch")
        .el()
        .w(w)
        .h(t.size.control)
        .tip(name)
}

struct ShellContent {
    tabs: El,
    close: El,
    sub_bar: Option<El>,
    body: El,
    next_tab: Option<ShellModal>,
    keep_open: bool,
}

impl ShellContent {
    fn compose(self, t: &Tokens, inline_close: bool) -> (El, Option<El>) {
        let (top, header_close) = if inline_close {
            (
                container::strip_nowrap(t, [self.tabs, spacer(), self.close]),
                None,
            )
        } else {
            (self.tabs, Some(self.close))
        };
        let mut children = Vec::with_capacity(3);
        children.push(top);
        if let Some(bar) = self.sub_bar {
            children.push(bar);
        }
        children.push(self.body);
        (
            relay_design::compact_col(t, children)
                .min_w(0.0)
                .min_h(0.0)
                .basis(0.0)
                .grow(1.0),
            header_close,
        )
    }
}

fn build_shell_content(
    ui: &mut Ui,
    t: &Tokens,
    active: ShellModal,
    params: &Arc<RelayParams>,
    shared: &Arc<Shared>,
    state: &mut PopupState,
) -> ShellContent {
    const FULL_CHANGELOG: &str = "https://github.com/Matari-Audio/relay/blob/main/CHANGELOG.md";
    const REPO_URL: &str = "https://github.com/Matari-Audio/relay";
    let close = button(ui, t, "shell.close", "Close")
        .label("Close")
        .variant(Variant::Soft)
        .tone(Tone::Ink)
        .ty(Type::Caption);
    let keep_open = !close.clicked();
    let mut tab = active;
    let tabs = choice("shell.tab", &mut tab)
        .options([
            (ShellModal::About, "About"),
            (ShellModal::Settings, "Settings"),
            (ShellModal::Diagnostics, "Diagnostics"),
        ])
        .tabs()
        .neutral()
        .show(ui, t);
    let next_tab = if tabs.changed {
        if matches!(tab, ShellModal::Settings | ShellModal::Diagnostics) {
            state.diagnostics_enabled = sync_diagnostics_setting(None);
        }
        Some(tab)
    } else {
        None
    };
    let tabs_el = tabs.el;
    let (body_el, bar_el) = match active {
        ShellModal::About => {
            let md = {
                #[cfg(test)]
                {
                    state.changelog_override.as_deref()
                }
                #[cfg(not(test))]
                {
                    None::<&str>
                }
            };
            let owned;
            let lines: &[String] = match md {
                Some(s) => {
                    owned = latest_changelog_lines(s);
                    &owned
                }
                None => default_changelog_lines(),
            };
            let (lbl, tone) = if state.about_state.is_copied() {
                ("Copied", Tone::Accent)
            } else {
                ("Copy", Tone::Ink)
            };
            let copy = button(ui, t, "about.copy", "Copy version info")
                .label(lbl)
                .variant(if state.about_state.is_copied() {
                    Variant::Solid
                } else {
                    Variant::Soft
                })
                .tone(tone)
                .ty(Type::Caption);
            if copy.clicked() {
                #[cfg(target_os = "macos")]
                const FORMATS: &str = "CLAP · VST3 · AU";
                #[cfg(not(target_os = "macos"))]
                const FORMATS: &str = "CLAP · VST3";
                let info = BuildInfo::new("RELAY", env!("CARGO_PKG_VERSION"))
                    .target(format!(
                        "{}-{}",
                        std::env::consts::ARCH,
                        std::env::consts::OS
                    ))
                    .formats(FORMATS);
                let info = match option_env!("MOOSE_BUILD_GIT_SHA") {
                    Some(rev) => info.revision(rev),
                    None => info,
                };
                ui.set_clipboard(info.format_version_info());
                state.about_state.mark_copied();
            }
            let full = button(ui, t, "changelog", "Open the full changelog")
                .label("Changelog")
                .variant(Variant::Soft)
                .tone(Tone::Ink)
                .ty(Type::Caption)
                .role("link");
            if full.clicked() {
                open_url(FULL_CHANGELOG);
            }
            let ver = label(t, format!("v{}", env!("CARGO_PKG_VERSION")))
                .ty(Type::Caption)
                .face(Face::Mono)
                .tone(Tone::Dim)
                .el();
            let bar = container::strip_nowrap(t, [ver, spacer(), copy.el(), full.el()]);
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
            (relay_design::notes_list(t, notes), Some(bar))
        }
        ShellModal::Settings => {
            let _ = params;
            let (diag_row, toggled) = diagnostics_opt_out_row(
                ui,
                t,
                "settings.common.diagnostics",
                &mut state.diagnostics_enabled,
            );
            state.diagnostics_enabled = sync_diagnostics_setting(toggled);
            (relay_design::compact_col(t, [diag_row]), None)
        }
        ShellModal::Diagnostics => {
            let (net, role) = (
                shared.net(),
                if shared.hosting.load(Relaxed) {
                    "Host"
                } else {
                    "Member"
                },
            );
            let (peers, rate, latency, kbps) = (
                shared.peers.load(Relaxed),
                shared.rate.load(Relaxed),
                shared.latency.load(Relaxed),
                shared.bitrate.load(Relaxed) / 1000,
            );
            let ds = if state.diagnostics_enabled {
                "on"
            } else {
                "off"
            };
            let sys_info = format!(
                "RELAY {} | {}-{} | role={role} net={net:?} peers={peers} rate={rate}Hz bitrate={kbps}kbps latency={latency}f | diagnostics={ds}",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::ARCH,
                std::env::consts::OS
            );
            let severity = match net {
                Net::Taken | Net::Denied => ActivitySeverity::Error,
                Net::Offline | Net::RateMismatch => ActivitySeverity::Warning,
                _ => ActivitySeverity::Info,
            };
            let activity = [ActivityItem::new(
                "link",
                severity,
                format!("{role} · {net:?} · {peers} peer(s) · {kbps} kbps · diag {ds}"),
            )];
            let (metrics, target) = (
                DiagnosticsMetrics::default(),
                ReportTarget::GitHubIssue {
                    repo_url: REPO_URL.into(),
                    label: Some("Report issue".into()),
                },
            );
            let out = diagnostics_panel(
                ui,
                t,
                &mut state.diag_state,
                &DiagnosticsSpec {
                    id: "diag",
                    sys_info: &sys_info,
                    metrics: &metrics,
                    activity: &activity,
                    report_target: &target,
                },
            );
            if let Some(DiagnosticsAction::OpenIssue { url, .. }) = out.action {
                open_url(&url);
            }
            (out.el, None)
        }
        ShellModal::None | ShellModal::License => (spacer(), None),
    };
    ShellContent {
        tabs: tabs_el,
        close: close.el(),
        sub_bar: bar_el,
        body: body_el,
        next_tab,
        keep_open,
    }
}

fn build_shell_overlay(ui: &mut Ui, t: &Tokens, v: &mut Relay, shared: &Arc<Shared>) -> Option<El> {
    let vp = ui.viewport().resolve().layout_size;
    let (max_w, max_h) = clamped_modal_bounds(
        (vp.w, vp.h),
        (vp.w, vp.h),
        (t.space.xl, t.space.xl),
        t.space.l,
    );
    let (mut next, mut shell) = (v.local.shell.active(), v.local.shell);
    let overlay = shell.render_with(ui, t, true, |ui, active| {
        let mut st = v.popup_state.borrow_mut();
        let sc = build_shell_content(ui, t, active, &v.params, shared, &mut st);
        if let Some(tab) = sc.next_tab {
            next = tab;
        }
        let keep_open = sc.keep_open;
        let (body, _close_el) = sc.compose(t, true);
        let title = match active {
            ShellModal::About => "About",
            ShellModal::Settings => "Settings",
            ShellModal::Diagnostics => "Diagnostics",
            ShellModal::None | ShellModal::License => "",
        };
        (
            relay_design::modal_frame(t, "shell.modal", title, body, max_w, max_h),
            None,
            keep_open,
        )
    });
    if shell.is_open() && next != shell.active() {
        shell.open(next);
    }
    v.local.shell = shell;
    overlay
}

fn latest_changelog_lines(md: &str) -> Vec<String> {
    parse_changelog(md)
        .into_iter()
        .next()
        .map(|r| r.lines)
        .unwrap_or_default()
}

fn default_changelog_lines() -> &'static [String] {
    static LINES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LINES.get_or_init(|| latest_changelog_lines(include_str!("../../CHANGELOG.md")))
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
    let wake_slot: Arc<Mutex<Option<moose_morf::WakeHandle>>> = Arc::default();
    let ctx_slot: Arc<Mutex<Option<PluginContext>>> = Arc::default();
    let (view_wake, view_ctx) = (Arc::clone(&wake_slot), Arc::clone(&ctx_slot));
    let ed = PluginEditor::from_bounds_with_windows(
        "RELAY",
        HOST_BOUNDS,
        move |ctx: PluginContext, wins: EditorWindows| {
            let slot = Arc::clone(&view_wake);
            ctx.set_editor_waker(Some(Arc::new(move || {
                if let Some(w) = slot.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    w.wake();
                }
            })));
            *view_ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx.clone());
            Relay::new_with_windows(Arc::clone(&params), Some(ctx), wins)
        },
    );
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
            *wake_slot.lock().unwrap_or_else(|e| e.into_inner()) = wake.clone();
            match &wake {
                Some(w) => bridge.attach_wake(w.clone()),
                None => {
                    bridge.cancel_active_edits();
                    if let Some(ctx) = ctx_slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                        ctx.set_editor_waker(None);
                    }
                }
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
    use moose_morf::{MorfEditor, NativeEvent, NativeMods, Param, ParentWindow};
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
    fn wheel_over(h: &mut Harness<Relay>, id: &str, dy: f32) {
        let r = h.rect(id);
        let ptr = PointerInput {
            pos: Some(Vec2::new(r.x + r.w / 2.0, r.y + r.h / 2.0)),
            ..PointerInput::default()
        };
        h.frame(Input {
            pointer: ptr,
            wheel: Vec2::new(0.0, dy),
            ..Input::default()
        });
        h.frame(Input {
            pointer: ptr,
            ..Input::default()
        });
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
    fn click_capture(h: &mut Harness<Relay>, id: &str) -> Option<String> {
        let r = h.rect(id);
        let (at, mut copied) = (Vec2::new(r.x + r.w / 2.0, r.y + r.h / 2.0), None);
        for (d, pr, re) in [
            (false, None, None),
            (true, Some(Button::Primary), None),
            (false, None, Some(Button::Primary)),
        ] {
            h.ui.begin_frame(
                ptr_in(at, d, pr, re),
                Size::new(h.size.0 as f32, h.size.1 as f32),
                1.0 / 60.0,
            );
            let root = h.view.build(&mut h.ui);
            copied = h.ui.end_frame(root).clipboard.or(copied);
        }
        copied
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
            assert_eq!(h.view.local.shell.active(), ShellModal::Settings);
            let card = h.rect("shell.modal");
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
            assert_eq!(h.view.local.shell.active(), ShellModal::None);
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
        *p.editor_size.write().unwrap() = "880x312".into();
        assert_eq!(build_editor(Arc::clone(&p), Some(prefs)).size(), (880, 312));
        *p.editor_size.write().unwrap() = String::new();
        let view = Relay::new(Arc::clone(&p), None);
        assert_eq!(view.host_bounds(), Some(HOST_BOUNDS));
        let mut ed =
            MorfEditor::open(ParentWindow::Headless, SIZE.0, SIZE.1, 1.0, "RELAY", view).unwrap();
        assert!(ed.tick(1.0 / 60.0).unwrap());
        for (sz, z) in [
            ((440, 156), 1.0),
            ((880, 312), 2.0),
            ((1760, 624), 4.0),
            ((1100, 312), 2.0),
        ] {
            ed.resize(sz.0, sz.1, 1.5);
            assert!(ed.tick(1.0 / 60.0).unwrap() && (ed.driver().zoom() - z).abs() < 1e-3);
        }
        ed.resize(880, 312, 1.5);
        assert!(ed.tick(1.0 / 60.0).unwrap());
        let (scale, m) = ((ed.driver().zoom() * 1.5) as f32, NativeMods::default());
        for (param, val) in [(P::MuteInput, 1.0_f32), (P::Passthrough, 0.0_f32)] {
            let (px, py) = center_px(&ed, &param.id(), scale);
            for ev in [
                NativeEvent::PointerMove(px, py, m),
                NativeEvent::PointerDown(1, px, py, m),
            ] {
                ed.window_mut().push_event(ev);
            }
            assert!(ed.tick(1.0 / 60.0).unwrap());
            ed.window_mut()
                .push_event(NativeEvent::PointerUp(1, px, py, m));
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

    /// Notes that wrap and overflow at every window size, whatever the shipped changelog says.
    fn long_notes() -> String {
        let note =
            "- improvement: A note that is long enough to wrap onto a second line. ".repeat(4);
        format!(
            "# Changelog\n\n## 1.0.0\n\n{}",
            format!("{note}\n").repeat(12)
        )
    }

    fn relay_with_long_notes(p: Arc<RelayParams>) -> Relay {
        let view = Relay::new(p, None);
        view.popup_state.borrow_mut().changelog_override = Some(long_notes());
        view
    }

    #[test]
    fn about_changelog_wraps_and_scroll_clamps_without_dropping_notes() {
        const SHORT: &str = "# Changelog\n\n## 0.6.3\n\n- Short fix.\n- Short tweak.\n";
        let long = long_notes();
        for md in [long.as_str(), SHORT] {
            for standard in [false, true] {
                for size in [MIN_SIZE, SIZE] {
                    let p = params();
                    *p.standard_ui.write().unwrap() = standard;
                    let view = Relay::new(p, None);
                    view.popup_state.borrow_mut().changelog_override = Some(md.to_owned());
                    let mut h = Harness::new(view, size);
                    h.click("shell::brand");
                    h.frame(Input::default());
                    let (notes, n0, n1) = (h.rect("notes"), h.rect("note-0"), h.rect("note-1"));
                    let last_idx = (0usize..)
                        .take_while(|i| h.ui.rect(format!("note-{i}")).is_some())
                        .last()
                        .unwrap();
                    let last_id = format!("note-{last_idx}");
                    let n_last = h.rect(last_id.as_str());
                    assert!(notes.w > 100.0 && notes.h > 0.0 && n0.y + n0.h <= n1.y + 0.5);
                    for r in [n0, n1, n_last] {
                        assert!(r.x >= notes.x - 0.5 && r.x + r.w <= notes.x + notes.w + 0.5);
                    }
                    let max_scroll = ((n_last.y + n_last.h) - n0.y - notes.h).max(0.0);
                    if md == long {
                        assert!(n0.h > 20.0 && max_scroll > 0.0);
                    } else {
                        assert_eq!(max_scroll, 0.0);
                    }
                    if max_scroll > 0.0 {
                        let step = 20.0_f32.min(max_scroll);
                        wheel_over(&mut h, "notes", step);
                        assert!(
                            (h.ui.scroll_y("notes") - step).abs() < 1.0
                                && h.ui.rect("note-0").is_some()
                        );
                        wheel_over(&mut h, "notes", 5000.0);
                        assert!(
                            (h.ui.scroll_y("notes") - max_scroll).abs() < 1.0
                                && (h.rect(&last_id).y + h.rect(&last_id).h - (notes.y + notes.h))
                                    .abs()
                                    < 1.5
                        );
                        wheel_over(&mut h, "notes", -5000.0);
                        assert!(h.ui.scroll_y("notes").abs() < 1e-3);
                    } else {
                        for dy in [40.0, -40.0, 200.0, -200.0] {
                            wheel_over(&mut h, "notes", dy);
                            assert_eq!(
                                (h.ui.scroll_y("notes"), h.rect("note-0"), h.rect("note-1")),
                                (0.0, n0, n1)
                            );
                        }
                    }
                }
            }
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
            view: relay_with_long_notes(params()),
            ret: SoftwareRenderer::new(w, h),
            rpm: Pixmap::new(w, h),
            fpm: Pixmap::new(w, h),
            partial: 0,
        };
        b.step("init", Input::default());
        b.click("open-about", "shell::brand");
        assert_eq!(b.view.local.shell.active(), ShellModal::About);
        b.snap("relay-about-pixel-1x.png");
        let nr = b.ui.rect("notes").unwrap();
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
        b.click("settings", "shell.tab:1");
        assert_eq!(b.view.local.shell.active(), ShellModal::Settings);
        b.snap("relay-settings-1x.png");
        b.click("diag", "shell.tab:2");
        assert_eq!(b.view.local.shell.active(), ShellModal::Diagnostics);
        b.snap("relay-diagnostics-1x.png");
        b.click("about", "shell.tab:0");
        b.snap("relay-about-1x.png");
        b.step(
            "std-scroll",
            Input {
                pointer: PointerInput {
                    pos: nc,
                    ..PointerInput::default()
                },
                wheel: Vec2::new(0.0, 32.0),
                ..Input::default()
            },
        );
        b.click("close", "shell.close");
        assert_eq!(b.view.local.shell.active(), ShellModal::None);
        b.click("reopen", "shell::brand");
        assert_eq!(b.view.local.shell.active(), ShellModal::About);
        assert!(b.partial > 0, "expected partial-tile damage");

        let mut et = MorfEditor::open(
            ParentWindow::Headless,
            SIZE.0,
            SIZE.1,
            1.0,
            "RELAY-t",
            relay_with_long_notes(seeded()),
        )
        .unwrap();
        let mut ef = MorfEditor::open(
            ParentWindow::Headless,
            SIZE.0,
            SIZE.1,
            1.0,
            "RELAY-f",
            relay_with_long_notes(seeded()),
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
                    NativeEvent::PointerDown(1, ax, ay, m),
                ],
                &mut et,
                &mut ef,
            );
            sync(
                "gpu-open-u",
                &[NativeEvent::PointerUp(1, ax, ay, m)],
                &mut et,
                &mut ef,
            );
            let (nx, ny) = center_px(&et, "notes", scale);
            sync(
                "gpu-hover",
                &[NativeEvent::PointerMove(nx, ny, m)],
                &mut et,
                &mut ef,
            );
            for (n, dy) in [("gpu-s1", -1.0_f32), ("gpu-s2", -1.0)] {
                sync(n, &[NativeEvent::Wheel(0.0, dy, m)], &mut et, &mut ef);
            }
            assert!(et.driver().ui().scroll_y("notes") > 0.0);
            for (n, dy) in [("gpu-u1", 1.0_f32), ("gpu-u2", 1.0)] {
                sync(n, &[NativeEvent::Wheel(0.0, dy, m)], &mut et, &mut ef);
            }
            assert!(et.driver().ui().scroll_y("notes").abs() < 1e-3);
            let (cx, cy) = center_px(&et, "shell.close", scale);
            sync(
                "gpu-cls-d",
                &[
                    NativeEvent::PointerMove(cx, cy, m),
                    NativeEvent::PointerDown(1, cx, cy, m),
                ],
                &mut et,
                &mut ef,
            );
            sync(
                "gpu-cls-u",
                &[NativeEvent::PointerUp(1, cx, cy, m)],
                &mut et,
                &mut ef,
            );
            assert!(et.driver().view().local.shell.active() == ShellModal::None && tiled > 0);
        }
        et.close();
        ef.close();
    }

    #[test]
    fn shell_overlay_settings_diagnostics_toggle_and_persistence() {
        struct Restore(bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = sync_diagnostics_setting(Some(self.0));
            }
        }
        let _r = Restore(sync_diagnostics_setting(None));
        let _ = sync_diagnostics_setting(Some(true));
        let p = params();
        let mut h = Harness::new(Relay::new(Arc::clone(&p), None), SIZE);
        assert!(
            h.view.local.shell.active() == ShellModal::None
                && h.view.popup_state.borrow().diagnostics_enabled
        );
        h.click("shell::brand");
        h.frame(Input::default());
        assert_eq!(h.view.local.shell.active(), ShellModal::About);
        assert!(
            click_capture(&mut h, "about.copy")
                .as_deref()
                .is_some_and(|s| s.contains(env!("CARGO_PKG_VERSION")))
        );
        h.frame(Input::default());
        assert!(h.view.popup_state.borrow().about_state.is_copied());
        h.click("shell.tab:1");
        h.frame(Input::default());
        assert_eq!(h.view.local.shell.active(), ShellModal::Settings);
        for want in [false, true] {
            h.click("settings.common.diagnostics");
            h.frame(Input::default());
            assert!(
                h.view.popup_state.borrow().diagnostics_enabled == want
                    && sync_diagnostics_setting(None) == want
            );
        }
        h.click("shell.tab:2");
        h.frame(Input::default());
        assert_eq!(h.view.local.shell.active(), ShellModal::Diagnostics);
        assert!(
            click_capture(&mut h, "diag.copy_sysinfo")
                .as_deref()
                .is_some_and(|s| s.contains("RELAY") && s.contains("diagnostics=on"))
        );
        h.frame(Input::default());
        assert!(h.view.popup_state.borrow().diag_state.is_copied());
        h.key(Key::Escape);
        h.frame(Input::default());
        assert_eq!(h.view.local.shell.active(), ShellModal::None);
        h.click("shell::brand");
        h.frame(Input::default());
        h.press_at(Vec2::new(2.0, 2.0));
        h.release_at(Vec2::new(2.0, 2.0));
        h.frame(Input::default());
        assert_eq!(h.view.local.shell.active(), ShellModal::None);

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
                Some("editor_width = 880\neditor_height = 312\n"),
                None,
                (880, 312),
            ),
            (
                Some("editor_width = 440\neditor_height = 156\n"),
                None,
                MIN_SIZE,
            ),
            (
                Some("editor_width = 440\neditor_height = 156\n"),
                Some("880x312"),
                (880, 312),
            ),
            (Some("editor_width = 0\neditor_height = -120\n"), None, SIZE),
            (
                Some(
                    "# editor_width = 880\neditor_width = 880\neditor_height = 312\neditor_width = 0\n",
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
    fn native_popup_host_opens_switches_closes_and_falls_back_cleanly() {
        use moose_morf::{NativeWindow, PluginWindowManager, WindowId};

        let first_open_id = |mgr: &PluginWindowManager| {
            (1..=64u32)
                .filter_map(WindowId::new)
                .find(|&id| mgr.is_open(id))
        };

        // 1. Unsupported caps (windows: false) falls back immediately to embedded modal_card.
        let p_fb = params();
        let mut h_fb = Harness::new(
            Relay::new_with_windows(
                p_fb,
                None,
                EditorWindows::headless(moose_morf::WindowCaps::default()),
            ),
            SIZE,
        );
        h_fb.click("shell::settings");
        h_fb.frame(Input::default());
        assert_eq!(h_fb.view.local.shell.active(), ShellModal::Settings);
        assert!(h_fb.view.popup_state.borrow().active.is_none());
        assert!(h_fb.ui.rect("shell.modal").is_some());
        h_fb.key(Key::Escape);
        h_fb.frame(Input::default());
        assert_eq!(h_fb.view.local.shell.active(), ShellModal::None);

        // 2. Supported caps (windows: true) uses PopupWindowHost for native OS floating window.
        let caps = moose_morf::WindowCaps {
            windows: true,
            transient: true,
            positioning: true,
            backdrop: Backdrop::Opaque,
        };
        let mut owner = NativeWindow::open(ParentWindow::Headless, SIZE.0, SIZE.1, "RELAY")
            .expect("open headless owner");
        owner.set_work_area(Some((0, 0, 1920, 1080)));
        owner.set_window_caps(caps);
        let mut mgr = PluginWindowManager::new(caps);
        let wins = EditorWindows::headless(caps);

        let p = params();
        let mut h = Harness::new(Relay::new_with_windows(p, None, wins.clone()), SIZE);
        h.click("shell::settings");
        assert!(wins.flush_into(&mut mgr, &owner));
        assert_eq!(mgr.count(), 1);
        assert_eq!(
            h.view.local.shell.active(),
            ShellModal::None,
            "native popup mode must not render embedded modal scrim"
        );
        let id = first_open_id(&mgr).expect("settings popup window open");
        assert_eq!(
            mgr.window(id).and_then(NativeWindow::headless_title),
            Some("RELAY — Settings")
        );

        // Reconcile into Open state, then switch tab via popup state -> title updates live on same id.
        h.frame(Input::default());
        h.view.popup_state.borrow_mut().active = Some(ShellModal::About);
        h.frame(Input::default());
        assert!(wins.flush_into(&mut mgr, &owner));
        assert_eq!(mgr.count(), 1);
        assert_eq!(first_open_id(&mgr), Some(id));
        assert_eq!(
            mgr.window(id).and_then(NativeWindow::headless_title),
            Some("RELAY — About")
        );

        // Switch to Diagnostics -> title updates live again.
        h.view.popup_state.borrow_mut().active = Some(ShellModal::Diagnostics);
        h.frame(Input::default());
        assert!(wins.flush_into(&mut mgr, &owner));
        assert_eq!(
            mgr.window(id).and_then(NativeWindow::headless_title),
            Some("RELAY — Diagnostics")
        );

        // OS close button (CloseRequested) clears state and does not reopen.
        mgr.window_mut(id)
            .expect("open child window")
            .push_event(NativeEvent::CloseRequested);
        let _ = mgr.tick_all(1.0 / 60.0);
        assert!(!mgr.is_open(id));
        assert!(wins.sync_from(&mut mgr));
        assert!(h.view.changed());
        h.frame(Input::default());
        assert!(h.view.popup_state.borrow().active.is_none());
        assert_eq!(h.view.active_dialog(), None);
        assert!(!wins.flush_into(&mut mgr, &owner));
        assert_eq!(mgr.count(), 0);

        // Reopening via brand opens About and clicking brand again closes it cleanly.
        h.click("shell::brand");
        assert!(wins.flush_into(&mut mgr, &owner));
        assert_eq!(mgr.count(), 1);
        let id2 = first_open_id(&mgr).expect("about popup reopened");
        assert_eq!(
            mgr.window(id2).and_then(NativeWindow::headless_title),
            Some("RELAY — About")
        );
        h.frame(Input::default());
        h.click("shell::brand");
        assert!(wins.flush_into(&mut mgr, &owner));
        assert_eq!(mgr.count(), 0);
        assert_eq!(h.view.active_dialog(), None);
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
                    let (id, t) = (view.p.bind(param).hit_id(), &view.tokens);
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
}
