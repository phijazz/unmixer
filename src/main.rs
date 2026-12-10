//! UnMixer — a jack_mixer-style mixer: CoreAudio on macOS, JACK or PipeWire on Linux and FreeBSD.

#[cfg(target_os = "macos")]
mod aggregate;
#[cfg(target_os = "macos")]
mod engine;
#[cfg(not(target_os = "macos"))]
mod jack;
#[cfg(target_os = "macos")]
mod mac;
mod params;
#[cfg(target_os = "macos")]
mod tap;
mod tui;
#[cfg(target_os = "macos")]
mod vdev;

#[cfg(not(target_os = "macos"))]
use jack as backend;
#[cfg(target_os = "macos")]
use mac as backend;

use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use eframe::egui;
use backend::{App, VIRTUAL_PREFIX};
use params::BUFFER_FRAMES;
use serde::{Deserialize, Serialize};

const MIN_DB: f32 = -70.0;
const MAX_DB: f32 = 6.0;
const BUFFER_CHOICES: [u32; 7] = [32, 64, 128, 256, 512, 1024, 2048];
const MAX_BUSES: usize = 32;
const VDEV_RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];
/// Window height minus fader height: top bar, plus what a channel shows around its fader.
const STRIP_OVERHEAD: f32 = 242.0;
/// Inner width of a channel.
const STRIP_W: f32 = 78.0;

#[derive(Serialize, Deserialize, Clone, PartialEq, Default)]
enum SourceCfg {
    #[default]
    None,
    Device {
        name: String,
        left: u16,
        right: Option<u16>,
    },
    App {
        bundle_id: String,
        name: String,
    },
}

impl SourceCfg {
    fn label(&self) -> String {
        match self {
            SourceCfg::None => "Source…".into(),
            SourceCfg::Device { name, left, right: Some(r) } => format!("{name} {}-{}", left + 1, r + 1),
            SourceCfg::Device { name, left, right: None } => format!("{name} {}", left + 1),
            SourceCfg::App { name, .. } => name.clone(),
        }
    }
}

fn yes() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone)]
struct StripCfg {
    name: String,
    source: SourceCfg,
    db: f32,
    pan: f32,
    mute: bool,
    solo: bool,
    /// Envoi vers chaque bus, dans l'ordre des bus.
    #[serde(default)]
    sends: Vec<bool>,
    /// Source application : couper sa sortie directe (elle ne s'entend que via le mixeur).
    #[serde(default = "yes")]
    mute_direct: bool,
}

#[derive(Serialize, Deserialize, Clone)]
struct BusCfg {
    name: String,
    /// `None` : sortie par défaut du système.
    device: Option<String>,
    db: f32,
    mute: bool,
    /// No hardware output at all (virtual device only).
    #[serde(default)]
    hw_off: bool,
    /// Slot of this output's virtual device in the UnMixer driver, if enabled.
    #[serde(default)]
    vslot: Option<usize>,
}

fn default_vdev_rate() -> u32 {
    48_000
}

fn five() -> f32 {
    5.0
}

#[derive(Serialize, Deserialize, Clone)]
struct Config {
    #[serde(default)]
    buffer: u32,
    /// Automatically forget the numeric peak values after `peak_secs` seconds.
    #[serde(default = "yes")]
    peak_auto: bool,
    #[serde(default = "five")]
    peak_secs: f32,
    /// Sample rate given to a virtual device when it is created.
    #[serde(default = "default_vdev_rate")]
    vdev_rate: u32,
    /// Also publish each virtual device coupled with the system output (aggregate device).
    #[serde(default = "yes")]
    couple: bool,
    #[serde(default)]
    buses: Vec<BusCfg>,
    #[serde(default)]
    strips: Vec<StripCfg>,
}

impl Default for Config {
    fn default() -> Self {
        Self { buffer: 0, peak_auto: true, peak_secs: 5.0, vdev_rate: 48_000, couple: true, buses: vec![], strips: vec![] }
    }
}

/// The saved setup; the first run after the rename from "MacMixer" takes over the old one.
fn read_config() -> Option<String> {
    if let Ok(s) = std::fs::read_to_string(config_path()) {
        return Some(s);
    }
    if std::env::var_os("UNMIXER_CONFIG").is_some() {
        return None;
    }
    let home = PathBuf::from(std::env::var("HOME").ok()?);
    let old = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/MacMixer/config.json")
    } else {
        home.join(".config/macmixer/config.json")
    };
    std::fs::read_to_string(old).ok()
}

fn config_path() -> PathBuf {
    if let Some(p) = std::env::var_os("UNMIXER_CONFIG") {
        return PathBuf::from(p);
    }
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()));
    if cfg!(target_os = "macos") {
        return home.join("Library/Application Support/UnMixer/config.json");
    }
    let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config"));
    base.join("unmixer/config.json")
}

fn db_to_gain(db: f32) -> f32 {
    if db <= MIN_DB + 0.05 { 0.0 } else { 10f32.powf(db / 20.0) }
}

fn short(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        s.chars().take(max - 1).collect::<String>() + "…"
    } else {
        s.to_string()
    }
}

// Some actions only mean something on macOS.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
enum Action {
    AddStrip,
    AddBus,
    RemoveStrip(usize),
    Reconnect(usize),
    SetSource(usize, SourceCfg),
    RemoveBus(usize),
    ReopenBus(usize),
    ToggleVirtual(usize),
    VirtualRate(u32),
    Latency(u32),
}

/// Meter/fader scale: (dB, position 0..1), linear between marks. The marks are the graduation.
const SCALE: [(f32, f32); 13] = [
    (-70.0, 0.0),
    (-60.0, 0.08),
    (-50.0, 0.16),
    (-40.0, 0.25),
    (-30.0, 0.35),
    (-20.0, 0.46),
    (-15.0, 0.54),
    (-10.0, 0.63),
    (-6.0, 0.72),
    (-3.0, 0.79),
    (0.0, 0.86),
    (3.0, 0.93),
    (6.0, 1.0),
];

fn db_to_pos(db: f32) -> f32 {
    let db = db.clamp(MIN_DB, MAX_DB);
    for w in SCALE.windows(2) {
        let ((d0, p0), (d1, p1)) = (w[0], w[1]);
        if db <= d1 {
            return p0 + (db - d0) / (d1 - d0) * (p1 - p0);
        }
    }
    1.0
}

fn pos_to_db(p: f32) -> f32 {
    let p = p.clamp(0.0, 1.0);
    for w in SCALE.windows(2) {
        let ((d0, p0), (d1, p1)) = (w[0], w[1]);
        if p <= p1 {
            return d0 + (p - p0) / (p1 - p0) * (d1 - d0);
        }
    }
    MAX_DB
}

fn to_db(lin: f32) -> f32 {
    20.0 * lin.max(1e-7).log10()
}

/// Meter state: falling level, short peak-hold marker, and the numeric peak value.
#[derive(Default)]
struct Meter {
    level: [f32; 2],
    hold: [f32; 2],
    hold_at: [Option<Instant>; 2],
    max: f32,
    max_at: Option<Instant>,
    updated: Option<Instant>,
}

impl Meter {
    /// `auto_reset`: forget the numeric peak once it is older than this.
    fn update(&mut self, pk: [f32; 2], auto_reset: Option<Duration>) {
        // Same fall speed whatever the refresh rate (0.88 per 33 ms).
        let dt = self.updated.replace(Instant::now()).map_or(0.033, |t| t.elapsed().as_secs_f32());
        let fall = 0.88f32.powf((dt / 0.033).min(30.0));
        for i in 0..2 {
            self.level[i] = pk[i].max(self.level[i] * fall);
            let expired = self.hold_at[i].is_none_or(|t| t.elapsed() > Duration::from_millis(1500));
            if pk[i] >= self.hold[i] || expired {
                self.hold[i] = self.level[i];
                self.hold_at[i] = Some(Instant::now());
            }
        }
        let m = pk[0].max(pk[1]);
        let expired = match (auto_reset, self.max_at) {
            (Some(d), Some(t)) => t.elapsed() > d,
            _ => false,
        };
        if (m >= self.max && m > 0.0) || expired {
            self.max = m;
            self.max_at = Some(Instant::now());
        }
    }

    fn reset(&mut self) {
        self.max = 0.0;
        self.max_at = None;
    }
}

fn level_color(db: f32) -> egui::Color32 {
    if db > 0.0 {
        egui::Color32::from_rgb(230, 60, 50)
    } else if db > -10.0 {
        egui::Color32::from_rgb(215, 185, 55)
    } else {
        egui::Color32::from_rgb(60, 170, 80)
    }
}

/// Stereo meter with the numbered graduation drawn on top of the bars.
fn meter_ui(ui: &mut egui::Ui, m: &Meter, height: f32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(40.0, height), egui::Sense::click());
    let p = ui.painter();
    p.rect_filled(rect, egui::CornerRadius::same(2), egui::Color32::from_gray(20));
    let y_of = |db: f32| rect.bottom() - db_to_pos(db) * rect.height();
    for i in 0..2 {
        let x0 = rect.left() + 1.0 + i as f32 * 20.0;
        let db = to_db(m.level[i]);
        p.rect_filled(
            egui::Rect::from_min_max(egui::pos2(x0, y_of(db)), egui::pos2(x0 + 18.0, rect.bottom())),
            egui::CornerRadius::ZERO,
            level_color(db),
        );
        // Peak-hold marker.
        let hold_db = to_db(m.hold[i]);
        if hold_db > MIN_DB {
            let y = y_of(hold_db).max(rect.top() + 1.0);
            p.hline(egui::Rangef::new(x0, x0 + 18.0), y, egui::Stroke::new(2.0, level_color(hold_db)));
        }
    }
    // Graduation: a faint line and a number at every scale mark.
    let font = egui::FontId::proportional(9.0);
    for (db, _) in SCALE {
        let y = y_of(db);
        let strong = db == 0.0;
        let line = egui::Color32::from_white_alpha(if strong { 150 } else { 55 });
        p.hline(rect.x_range(), y, egui::Stroke::new(1.0, line));
        let text = if db > 0.0 { format!("+{db:.0}") } else { format!("{db:.0}") };
        let pos = egui::pos2(rect.center().x, y.clamp(rect.top() + 6.0, rect.bottom() - 6.0));
        p.text(pos + egui::vec2(1.0, 1.0), egui::Align2::CENTER_CENTER, &text, font.clone(), egui::Color32::BLACK);
        p.text(pos, egui::Align2::CENTER_CENTER, &text, font.clone(), egui::Color32::from_gray(235));
    }
    response
}

/// Fader drawn on exactly the same vertical scale as the meter next to it.
fn fader_ui(ui: &mut egui::Ui, db: &mut f32, m: &mut Meter, h: f32) {
    ui.horizontal(|ui| {
        // Double-clicking the meter (not the fader) puts the fader back to 0 dB.
        if meter_ui(ui, m, h).double_clicked() {
            *db = 0.0;
        }
        let (rect, r) = ui.allocate_exact_size(egui::vec2(26.0, h), egui::Sense::click_and_drag());
        let r = r.on_hover_text("Drag to set the level. Double-click the meter for 0 dB.");
        if r.dragged() || r.is_pointer_button_down_on() {
            if let Some(pos) = r.interact_pointer_pos() {
                let v = pos_to_db((rect.bottom() - pos.y) / rect.height());
                *db = (v * 10.0).round() / 10.0;
            }
        }
        let p = ui.painter();
        let cx = rect.center().x;
        p.vline(cx, rect.y_range(), egui::Stroke::new(3.0, egui::Color32::from_gray(60)));
        for (mark, _) in SCALE {
            let y = rect.bottom() - db_to_pos(mark) * rect.height();
            let half = if mark == 0.0 { 9.0 } else { 5.0 };
            p.hline(egui::Rangef::new(cx - half, cx + half), y, egui::Stroke::new(1.0, egui::Color32::from_gray(110)));
        }
        let y = rect.bottom() - db_to_pos(*db) * rect.height();
        let handle = egui::Rect::from_center_size(egui::pos2(cx, y), egui::vec2(24.0, 12.0));
        let fill = if r.dragged() { egui::Color32::from_gray(210) } else { egui::Color32::from_gray(170) };
        p.rect_filled(handle, egui::CornerRadius::same(3), fill);
        p.hline(handle.x_range(), y, egui::Stroke::new(1.5, egui::Color32::BLACK));
    });
    ui.label(if *db <= MIN_DB + 0.05 { "-∞ dB".to_string() } else { format!("{:+.1} dB", *db) });
    let max_db = to_db(m.max);
    let text = if max_db <= MIN_DB { "peak  -∞".to_string() } else { format!("peak {max_db:+.1}") };
    let color = if max_db > 0.0 { egui::Color32::from_rgb(230, 60, 50) } else { ui.visuals().text_color() };
    if ui
        .add(egui::Button::new(egui::RichText::new(text).small().color(color)).frame(false))
        .on_hover_text("Highest peak (dB). Click to reset.")
        .clicked()
    {
        m.reset();
    }
}

/// The sources one device (or JACK client) offers: stereo pairs, then single channels.
/// `ports` gives the channels' own names where the system has some.
fn channel_sources(name: &str, channels: u16, ports: Option<&Vec<String>>) -> Vec<(String, SourceCfg)> {
    let port = |c: u16| ports.and_then(|p| p.get(c as usize));
    let mut items = Vec::new();
    for c in (0..channels.saturating_sub(1)).step_by(2) {
        let label = match (port(c), port(c + 1)) {
            (Some(a), Some(b)) => format!("{a} + {b}"),
            _ => format!("Stereo {}-{}", c + 1, c + 2),
        };
        items.push((label, SourceCfg::Device { name: name.to_string(), left: c, right: Some(c + 1) }));
    }
    for c in 0..channels {
        let label = port(c).cloned().unwrap_or_else(|| format!("Mono {}", c + 1));
        items.push((label, SourceCfg::Device { name: name.to_string(), left: c, right: None }));
    }
    items
}

fn source_menu(ui: &mut egui::Ui, in_devs: &[(String, u16)], in_ports: &[Vec<String>], apps: &[backend::AppInfo]) -> Option<SourceCfg> {
    let mut pick = None;
    if ui.button("None").clicked() {
        pick = Some(SourceCfg::None);
    }
    ui.menu_button(if cfg!(target_os = "macos") { "Devices" } else { "Clients" }, |ui| {
        if in_devs.is_empty() {
            ui.label("(no input device)");
        }
        for (d, (name, ch)) in in_devs.iter().enumerate() {
            ui.menu_button(name, |ui| {
                for (label, src) in channel_sources(name, *ch, in_ports.get(d)) {
                    if ui.button(label).clicked() {
                        pick = Some(src);
                    }
                }
            });
        }
    });
    if cfg!(target_os = "macos") {
        ui.menu_button("Applications", |ui| {
            if apps.is_empty() {
                ui.label("(no audio app)");
            }
            for a in apps {
                let label = if a.playing { format!("▶ {}", a.name) } else { a.name.clone() };
                if ui.button(label).on_hover_text(&a.bundle_id).clicked() {
                    pick = Some(SourceCfg::App { bundle_id: a.bundle_id.clone(), name: a.name.clone() });
                }
            }
        });
    }
    if pick.is_some() {
        ui.close();
    }
    pick
}

/// Fixed-height area under the source/device menu (option checkbox + status line), so
/// that the faders of all channels line up whatever each channel shows there.
fn options_area(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    let size = egui::vec2(ui.available_width(), 34.0);
    ui.allocate_ui_with_layout(size, egui::Layout::top_down(egui::Align::Min), |ui| {
        ui.set_min_height(size.y);
        add(ui);
    });
}

fn warn(ui: &mut egui::Ui, text: &str) {
    if !text.is_empty() {
        ui.colored_label(egui::Color32::from_rgb(230, 160, 60), egui::RichText::new(text).small());
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.tick();
        let mut action = None;
        // Channels follow the window height (but keep their width).
        let fader_h = (ui.available_height() - STRIP_OVERHEAD).max(100.0);

        egui::Panel::top("bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                if ui.button("+ Input").clicked() {
                    action = Some(Action::AddStrip);
                }
                if ui.add_enabled(self.buses.len() < MAX_BUSES, egui::Button::new("+ Output")).clicked() {
                    action = Some(Action::AddBus);
                }
                ui.separator();
                ui.menu_button("Settings", |ui| {
                    if cfg!(target_os = "macos") {
                        ui.strong("Latency").on_hover_text(
                            "Buffer size requested from each device.\n\
                             Smaller: less delay, but more risk of crackles.",
                        );
                        let cur = BUFFER_FRAMES.load(Relaxed);
                        for f in BUFFER_CHOICES {
                            let text = format!("{f} frames (~{:.1} ms)", f as f32 / 48.0);
                            if ui.radio(f == cur, text).clicked() && f != cur {
                                action = Some(Action::Latency(f));
                            }
                        }
                        ui.separator();
                        ui.strong("Virtual device sample rate").on_hover_text(
                            "Rate given to a virtual device when it is created.\n\
                             It can still be changed afterwards by other applications\n\
                             or in Audio MIDI Setup; UnMixer follows.",
                        );
                        for r in VDEV_RATES {
                            if ui.radio(r == self.vdev_rate, format!("{:.1} kHz", r as f32 / 1000.0)).clicked() && r != self.vdev_rate {
                                action = Some(Action::VirtualRate(r));
                            }
                        }
                        ui.checkbox(&mut self.couple, "Couple with the system output").on_hover_text(
                            "Also publishes every virtual device combined with the system output\n\
                             device (an aggregate device), for applications such as DAWs that can\n\
                             only open one audio device: mixer signal in, speakers out.",
                        );
                        ui.separator();
                    }
                    ui.strong("Peak values");
                    ui.checkbox(&mut self.peak_auto, "Auto-reset");
                    ui.add_enabled(
                        self.peak_auto,
                        egui::Slider::new(&mut self.peak_secs, 0.5..=60.0).logarithmic(true).suffix(" s").text("after"),
                    );
                });
            });
        });

        // The outputs panel is as wide as its channels, up to 60% of the window.
        let outputs_width = (self.buses.len() as f32 * (STRIP_W + 14.0) + 20.0).min(ui.available_width() * 0.6);
        egui::Panel::right("buses").resizable(false).exact_size(outputs_width).show(ui, |ui| {
            let n_buses = self.buses.len();
            let driver_ok = self.driver.is_some();
            ui.add_space(6.0); // same top margin as the input channels
            egui::ScrollArea::horizontal().id_salt("bus_scroll").show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for (j, b) in self.buses.iter_mut().enumerate() {
                        ui.push_id(("bus", j), |ui| {
                            egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(4)).show(ui, |ui| {
                                ui.set_width(STRIP_W);
                                ui.spacing_mut().item_spacing.x = 4.0;
                                // Long names are cut with an ellipsis instead of wrapping.
                                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                                ui.vertical(|ui| {
                                    ui.horizontal(|ui| {
                                        ui.strong(format!("{}", j + 1));
                                        ui.add(egui::TextEdit::singleline(&mut b.cfg.name).desired_width(f32::INFINITY));
                                    });
                                    let shown = if b.cfg.hw_off {
                                        "None".to_string()
                                    } else if b.cfg.device.is_none() {
                                        "System".to_string()
                                    } else {
                                        b.dev_name.clone()
                                    };
                                    egui::ComboBox::from_id_salt("dev").width(STRIP_W).selected_text(shown).show_ui(ui, |ui| {
                                        if ui
                                            .selectable_label(b.cfg.hw_off, "None")
                                            .on_hover_text(if cfg!(target_os = "macos") { "No hardware output (virtual device only)" } else { "Not connected: wire the ports yourself" })
                                            .clicked()
                                        {
                                            b.cfg.hw_off = true;
                                            action = Some(Action::ReopenBus(j));
                                        }
                                        if ui.selectable_label(!b.cfg.hw_off && b.cfg.device.is_none(), "System output").clicked() {
                                            b.cfg.device = None;
                                            b.cfg.hw_off = false;
                                            action = Some(Action::ReopenBus(j));
                                        }
                                        for d in &self.out_devs {
                                            if ui.selectable_label(!b.cfg.hw_off && b.cfg.device.as_ref() == Some(d), d).clicked() {
                                                b.cfg.device = Some(d.clone());
                                                b.cfg.hw_off = false;
                                                action = Some(Action::ReopenBus(j));
                                            }
                                        }
                                    });
                                    options_area(ui, |ui| {
                                        if cfg!(target_os = "macos") {
                                            let mut virt = b.cfg.vslot.is_some();
                                            let r = ui
                                                .add_enabled(driver_ok || virt, egui::Checkbox::new(&mut virt, "Virtual"))
                                                .on_hover_text(format!(
                                                    "Publishes this output as an audio device named “{VIRTUAL_PREFIX}{}”,\n\
                                                     which other applications can select as their input.",
                                                    b.cfg.name
                                                ))
                                                .on_disabled_hover_text("The UnMixer audio driver is not installed. Run ./install.sh to install it.");
                                            if r.changed() {
                                                action = Some(Action::ToggleVirtual(j));
                                            }
                                        }
                                        if !b.err.is_empty() || !b.verr.is_empty() {
                                            warn(ui, if b.err.is_empty() { &b.verr } else { &b.err });
                                        } else if let Some(a) = &b.agg {
                                            ui.label(egui::RichText::new(short(&format!("+ {}", a.hw_name), 14)).small().weak())
                                                .on_hover_text(format!(
                                                    "Also published coupled with the system output, as the device\n“{}”.\n\
                                                     Use that one in applications that handle a single audio device.",
                                                    a.name
                                                ));
                                        }
                                    });
                                    fader_ui(ui, &mut b.cfg.db, &mut b.meter, fader_h);
                                    ui.add_space(22.0);
                                    ui.horizontal(|ui| {
                                        ui.toggle_value(&mut b.cfg.mute, "M").on_hover_text("Mute");
                                        if n_buses > 1 && ui.button(egui::RichText::new("×").size(16.0).strong()).on_hover_text("Remove this output channel").clicked() {
                                            action = Some(Action::RemoveBus(j));
                                        }
                                    });
                                });
                            });
                        });
                    }
                });
            });
        });

        egui::CentralPanel::default().show(ui, |ui| {
            if self.strips.is_empty() {
                ui.label("Add an input channel with “+ Input”, then pick its source.");
            }
            let bus_names: Vec<String> = self.buses.iter().map(|b| b.cfg.name.clone()).collect();
            egui::ScrollArea::horizontal().id_salt("strip_scroll").show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for (i, s) in self.strips.iter_mut().enumerate() {
                        ui.push_id(s.id, |ui| {
                            egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(4)).show(ui, |ui| {
                                ui.set_width(STRIP_W);
                                ui.spacing_mut().item_spacing.x = 4.0;
                                // Long names are cut with an ellipsis instead of wrapping.
                                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                                ui.vertical(|ui| {
                                    ui.add(egui::TextEdit::singleline(&mut s.cfg.name).desired_width(f32::INFINITY));
                                    let picked = ui
                                        .menu_button(s.cfg.source.label(), |ui| source_menu(ui, &self.in_devs, &self.in_ports, &self.apps))
                                        .inner
                                        .flatten();
                                    if let Some(src) = picked {
                                        action = Some(Action::SetSource(i, src));
                                    }
                                    options_area(ui, |ui| {
                                        if matches!(s.cfg.source, SourceCfg::App { .. })
                                            && ui
                                                .checkbox(&mut s.cfg.mute_direct, "Exclusive")
                                                .on_hover_text(
                                                    "Silences the app's own output: it is only heard through the mixer.\n\
                                                     Unchecked: the app also keeps playing on its usual output.",
                                                )
                                                .changed()
                                        {
                                            action = Some(Action::Reconnect(i));
                                        }
                                        warn(ui, &s.status);
                                    });
                                    fader_ui(ui, &mut s.cfg.db, &mut s.meter, fader_h);
                                    ui.scope(|ui| {
                                        ui.spacing_mut().slider_width = STRIP_W;
                                        let r = ui
                                            .add(egui::Slider::new(&mut s.cfg.pan, -1.0..=1.0).show_value(false))
                                            .on_hover_text("Balance (double-click: centre)");
                                        if r.double_clicked() {
                                            s.cfg.pan = 0.0;
                                        }
                                    });
                                    ui.horizontal(|ui| {
                                        ui.toggle_value(&mut s.cfg.mute, "M").on_hover_text("Mute");
                                        ui.toggle_value(&mut s.cfg.solo, "S").on_hover_text("Solo");
                                        if ui.button(egui::RichText::new("×").size(16.0).strong()).on_hover_text("Remove this input channel").clicked() {
                                            action = Some(Action::RemoveStrip(i));
                                        }
                                    });
                                    ui.horizontal_wrapped(|ui| {
                                        for (j, on) in s.cfg.sends.iter_mut().enumerate() {
                                            let name = bus_names.get(j).map(String::as_str).unwrap_or("");
                                            ui.toggle_value(on, format!("{}", j + 1))
                                                .on_hover_text(format!("Send to output {} “{name}”", j + 1));
                                        }
                                    });
                                });
                            });
                        });
                    }
                });
            });
        });

        if let Some(a) = action {
            self.apply(a);
        }
        if let Some(path) = self.shot.clone() {
            match self.shot_state.load(Relaxed) {
                0 if self.started.elapsed() > Duration::from_secs(3) => {
                    self.shot_state.store(1, Relaxed);
                    let state = self.shot_state.clone();
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(
                        move |img| {
                            write_bmp(&path, &img);
                            state.store(2, Relaxed);
                        },
                    )));
                }
                2 => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
                _ => {}
            }
        }
        ui.ctx().request_repaint_after(Duration::from_millis(33));
    }
}

/// Minimal 24-bit BMP writer (for UNMIXER_SCREENSHOT).
fn write_bmp(path: &str, img: &egui::ColorImage) {
    let [w, h] = img.size;
    let row = (w * 3).div_ceil(4) * 4;
    let mut out = Vec::with_capacity(54 + row * h);
    out.extend(b"BM");
    out.extend(((54 + row * h) as u32).to_le_bytes());
    out.extend([0u8; 4]);
    out.extend(54u32.to_le_bytes());
    out.extend(40u32.to_le_bytes());
    out.extend((w as i32).to_le_bytes());
    out.extend((h as i32).to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(24u16.to_le_bytes());
    out.extend([0u8; 24]);
    let raw = img.as_raw();
    for y in (0..h).rev() {
        let line = &raw[y * w * 4..(y + 1) * w * 4];
        for px in line.chunks_exact(4) {
            out.extend([px[2], px[1], px[0]]);
        }
        out.resize(out.len() + row - w * 3, 0);
    }
    let _ = std::fs::write(path, out);
}

fn main() -> eframe::Result {
    #[cfg(target_os = "macos")]
    if std::env::args().any(|a| a == "--uninstall") {
        // The uninstaller is shipped inside the application bundle.
        use std::os::unix::process::CommandExt;
        let script = std::env::current_exe()
            .and_then(|p| p.canonicalize())
            .ok()
            .and_then(|p| Some(p.parent()?.parent()?.join("Resources/uninstall.sh")))
            .filter(|p| p.exists());
        let Some(script) = script else {
            eprintln!("unmixer: no uninstaller here (not run from UnMixer.app); use ./uninstall.sh from the sources.");
            std::process::exit(1);
        };
        let err = std::process::Command::new("/bin/sh").arg(script).exec();
        eprintln!("unmixer: {err}");
        std::process::exit(1);
    }
    #[cfg(target_os = "macos")]
    if std::env::args().any(|a| a == "--driver-status") {
        match vdev::plugin() {
            Some(id) => {
                println!("driver loaded (plug-in object {id})");
                let names = vdev::get_names(id).unwrap_or_default();
                for (slot, name) in names.lines().enumerate().filter(|(_, n)| !n.is_empty()) {
                    println!("  slot {slot}: {name} @ {:?} Hz", vdev::get_rate(slot));
                }
            }
            None => println!("driver not loaded"),
        }
        return Ok(());
    }
    let args: Vec<String> = std::env::args().collect();
    if let Some(k) = args.iter().position(|a| a == "--tui-dump") {
        // Prints one frame of the text interface (UI tests): --tui-dump <columns> <rows>
        let size = |n: usize, default: u16| args.get(k + n).and_then(|v| v.parse().ok()).unwrap_or(default);
        print!("{}", tui::dump(App::new(), size(1, 100), size(2, 30)));
        return Ok(());
    }
    if args.iter().any(|a| a == "--tui" || a == "-t") {
        if let Err(e) = tui::run(App::new()) {
            eprintln!("unmixer: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("UnMixer")
            // Matches the desktop file on Linux and FreeBSD (window icon, grouping).
            .with_app_id("unmixer")
            // Empty icon data: keep the application bundle's own icon.
            .with_icon(egui::IconData::default()).with_inner_size([900.0, 500.0]).with_min_inner_size([420.0, 340.0]),
        ..Default::default()
    };
    eframe::run_native("UnMixer", options, Box::new(|_cc| Ok(Box::new(App::new()))))
}
