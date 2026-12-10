//! Text-mode interface (`macmixer --tui`): the same mixer, drawn in a terminal.

use std::io;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
    MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::{Frame, Terminal};

use crate::params::BUFFER_FRAMES;
use crate::{
    db_to_pos, pos_to_db, short, to_db, Action, App, Meter, SourceCfg, BUFFER_CHOICES, MAX_BUSES, MAX_DB, MIN_DB,
    SCALE, VDEV_RATES,
};

/// Channel width, borders included.
const CW: u16 = 13;
/// Rows of a channel that are not the meter (borders included).
const OVERHEAD: u16 = 9;

enum Pick {
    Source(SourceCfg),
    /// None: no hardware output. Some(None): system output. Some(Some(name)): that device.
    Device(Option<Option<String>>),
}

enum Mode {
    Normal,
    List { title: &'static str, items: Vec<(String, Pick)>, cur: usize },
    Rename(String),
    Settings(usize),
    Confirm,
    Help,
}

struct Ui {
    /// Selected channel: inputs first, then outputs.
    sel: usize,
    /// First channel shown (horizontal scrolling).
    first: usize,
    mode: Mode,
    msg: String,
    /// Where each channel was drawn (for the mouse): (area, meter area, channel).
    hit: Vec<(Rect, Rect, usize)>,
    last_click: Option<(Instant, usize)>,
    quit: bool,
}

impl Ui {
    fn new() -> Self {
        Self { sel: 0, first: 0, mode: Mode::Normal, msg: String::new(), hit: vec![], last_click: None, quit: false }
    }
}

fn fit(s: &str, w: usize) -> String {
    if w == 0 { String::new() } else { short(s, w) }
}

fn level_color(db: f32) -> Color {
    if db > 0.0 {
        Color::Red
    } else if db > -10.0 {
        Color::Yellow
    } else {
        Color::Green
    }
}

fn db_text(db: f32) -> String {
    if db <= MIN_DB {
        "-inf".into()
    } else if db.abs() < 0.05 {
        "0.0".into()
    } else {
        format!("{db:+.1}")
    }
}

/// What a channel shows, input or output.
struct View<'a> {
    title: String,
    top: String,
    option: Line<'a>,
    db: f32,
    meter: &'a Meter,
    pan: Option<f32>,
    mute: bool,
    solo: Option<bool>,
    sends: Option<&'a [bool]>,
}

fn warn_line<'a>(text: &str, w: usize) -> Line<'a> {
    Line::styled(fit(text, w), Style::new().fg(Color::Yellow))
}

fn views(app: &App, w: usize) -> Vec<View<'_>> {
    let mut v = Vec::new();
    for s in &app.strips {
        let option = if !s.status.is_empty() {
            warn_line(&s.status, w)
        } else if matches!(s.cfg.source, SourceCfg::App { .. }) {
            Line::raw(if s.cfg.mute_direct { "[x] Excl." } else { "[ ] Excl." })
        } else {
            Line::raw("")
        };
        v.push(View {
            title: s.cfg.name.clone(),
            top: s.cfg.source.label(),
            option,
            db: s.cfg.db,
            meter: &s.meter,
            pan: Some(s.cfg.pan),
            mute: s.cfg.mute,
            solo: Some(s.cfg.solo),
            sends: Some(&s.cfg.sends),
        });
    }
    for (j, b) in app.buses.iter().enumerate() {
        let top = if b.cfg.hw_off {
            "None".to_string()
        } else if b.cfg.device.is_none() {
            "System".to_string()
        } else {
            b.dev_name.clone()
        };
        let option = if !b.err.is_empty() {
            warn_line(&b.err, w)
        } else if !b.verr.is_empty() {
            warn_line(&b.verr, w)
        } else if b.cfg.vslot.is_some() {
            Line::raw(if b.agg.is_some() { "[x] Virt.+" } else { "[x] Virt." })
        } else if cfg!(target_os = "macos") {
            Line::raw("[ ] Virt.")
        } else {
            Line::raw("")
        };
        v.push(View {
            title: format!("{}:{}", j + 1, b.cfg.name),
            top,
            option,
            db: b.cfg.db,
            meter: &b.meter,
            pan: None,
            mute: b.cfg.mute,
            solo: None,
            sends: None,
        });
    }
    v
}

fn pos_of(lin: f32) -> f32 {
    if lin <= 1e-6 { 0.0 } else { db_to_pos(to_db(lin)) }
}

/// Row (0 = top) of a scale position in a meter of `h` rows.
fn row_of(pos: f32, h: usize) -> usize {
    h - 1 - ((pos * h as f32) as usize).min(h - 1)
}

/// Graduation labels: one per row at most, the most useful marks first.
fn labels(h: usize) -> Vec<Option<String>> {
    const ORDER: [f32; 13] = [0.0, 6.0, -70.0, -20.0, -40.0, -10.0, -30.0, -50.0, -60.0, -6.0, -3.0, -15.0, 3.0];
    let mut rows = vec![None; h];
    for db in ORDER {
        let Some(&(_, pos)) = SCALE.iter().find(|(d, _)| *d == db) else { continue };
        let r = row_of(pos, h);
        if rows[r].is_none() {
            rows[r] = Some(if db > 0.0 { format!("+{db:.0}") } else { format!("{db:.0}") });
        }
    }
    rows
}

fn bar<'a>(level: f32, hold: f32, r: usize, h: usize) -> Span<'a> {
    const BLOCKS: [&str; 8] = ["▁▁", "▂▂", "▃▃", "▄▄", "▅▅", "▆▆", "▇▇", "██"];
    let lo = (h - 1 - r) as f32 / h as f32;
    let step = 1.0 / h as f32;
    let color = level_color(pos_to_db(lo + step / 2.0));
    let n = (((pos_of(level) - lo) / step).clamp(0.0, 1.0) * 8.0).round() as usize;
    if n > 0 {
        return Span::styled(BLOCKS[n - 1], Style::new().fg(color));
    }
    let hp = pos_of(hold);
    if hp > 0.0 && hp >= lo && hp < lo + step {
        Span::styled("━━", Style::new().fg(color).add_modifier(Modifier::BOLD))
    } else {
        Span::styled("  ", Style::new())
    }
}

fn draw_channel(f: &mut Frame, area: Rect, v: &View, selected: bool, is_output: bool) -> Rect {
    let w = (area.width - 2) as usize;
    let border = if selected {
        Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
    } else if is_output {
        Style::new().fg(Color::Blue)
    } else {
        Style::new().fg(Color::DarkGray)
    };
    let title = Style::new().fg(if selected { Color::Cyan } else { Color::White }).add_modifier(Modifier::BOLD);
    let block = Block::new().borders(Borders::ALL).border_style(border).title(Span::styled(fit(&v.title, w), title));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let h = inner.height.saturating_sub(OVERHEAD - 2) as usize;
    let mut lines: Vec<Line> = vec![Line::raw(fit(&v.top, w)), v.option.clone()];
    if h > 0 {
        let marks = labels(h);
        let fader_row = row_of(db_to_pos(v.db), h);
        let dim = Style::new().fg(Color::DarkGray);
        for r in 0..h {
            let fader = if r == fader_row {
                Span::styled("◆", Style::new().fg(if selected { Color::Cyan } else { Color::White }))
            } else {
                Span::styled("│", dim)
            };
            lines.push(Line::from(vec![
                Span::styled(format!("{:>3} ", marks[r].as_deref().unwrap_or("")), dim),
                bar(v.meter.level[0], v.meter.hold[0], r, h),
                Span::raw(" "),
                bar(v.meter.level[1], v.meter.hold[1], r, h),
                Span::raw(" "),
                fader,
            ]));
        }
    }
    lines.push(Line::raw(format!("{:>w$}", format!("{} dB", db_text(v.db)))));
    let peak = if v.meter.max > 0.0 { to_db(v.meter.max) } else { MIN_DB };
    let peak_style = if peak > 0.0 {
        Style::new().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else if peak > MIN_DB {
        Style::new()
    } else {
        Style::new().fg(Color::DarkGray)
    };
    lines.push(Line::styled(format!("{:>w$}", format!("peak {}", db_text(peak))), peak_style));
    lines.push(match v.pan {
        Some(pan) => {
            let n = w.saturating_sub(4).max(1);
            let at = (((pan + 1.0) / 2.0) * (n - 1) as f32).round() as usize;
            let track: String = (0..n).map(|k| if k == at { '●' } else { '─' }).collect();
            Line::raw(format!("L {track} R"))
        }
        None => Line::raw(""),
    });
    let on = |active: bool, color: Color| {
        if active { Style::new().fg(Color::Black).bg(color).add_modifier(Modifier::BOLD) } else { Style::new().fg(Color::DarkGray) }
    };
    let mut flags = vec![Span::styled(" M ", on(v.mute, Color::Red))];
    if let Some(solo) = v.solo {
        flags.push(Span::raw(" "));
        flags.push(Span::styled(" S ", on(solo, Color::Yellow)));
    }
    lines.push(Line::from(flags));
    if let Some(sends) = v.sends {
        let mut spans = vec![Span::styled(">", Style::new().fg(Color::DarkGray))];
        for (j, s) in sends.iter().enumerate().take(w.saturating_sub(1)) {
            let label = if j < 9 { format!("{}", j + 1) } else { "+".into() };
            spans.push(Span::styled(label, on(*s, Color::Green)));
        }
        lines.push(Line::from(spans));
    }
    f.render_widget(Paragraph::new(lines), inner);
    Rect { x: inner.x, y: inner.y + 2, width: inner.width, height: h as u16 }
}

fn popup(f: &mut Frame, title: &str, lines: Vec<Line>, cur: Option<usize>) {
    let area = f.area();
    let width = (lines.iter().map(|l| l.width()).max().unwrap_or(0) as u16 + 4).max(title.len() as u16 + 4).min(area.width);
    let height = (lines.len() as u16 + 2).min(area.height);
    let rect = Rect { x: (area.width - width) / 2, y: (area.height - height) / 2, width, height };
    // Keep the cursor line visible when the list is taller than the screen.
    let visible = height.saturating_sub(2) as usize;
    let skip = cur.map_or(0, |c| (c + 1).saturating_sub(visible));
    let lines: Vec<Line> = lines.into_iter().skip(skip).collect();
    f.render_widget(Clear, rect);
    let block = Block::new().borders(Borders::ALL).border_style(Style::new().fg(Color::Cyan)).title(format!(" {title} "));
    f.render_widget(Paragraph::new(lines).block(block), rect);
}

fn cursor_lines<'a>(items: impl Iterator<Item = String>, cur: usize) -> Vec<Line<'a>> {
    items
        .enumerate()
        .map(|(k, text)| {
            if k == cur {
                Line::styled(format!(" {text} "), Style::new().fg(Color::Black).bg(Color::Cyan))
            } else {
                Line::raw(format!(" {text} "))
            }
        })
        .collect()
}

/// Settings shown here: (index understood by `change_setting`, text).
fn settings_items(app: &App) -> Vec<(usize, String)> {
    let frames = BUFFER_FRAMES.load(Relaxed);
    let check = |on: bool| if on { "[x]" } else { "[ ]" };
    let mut items = vec![
        (0, format!("Latency                        < {frames} frames (~{:.1} ms) >", frames as f32 / 48.0)),
        (1, format!("Virtual device sample rate     < {:.1} kHz >", app.vdev_rate as f32 / 1000.0)),
        (2, format!("Couple with the system output  {}", check(app.couple))),
        (3, format!("Peak auto-reset                {}", check(app.peak_auto))),
        (4, format!("Peak reset after               < {:.1} s >", app.peak_secs)),
    ];
    if !cfg!(target_os = "macos") {
        // Latency belongs to the audio server, and there are no virtual devices.
        items.retain(|(k, _)| *k >= 3);
    }
    items
}

const HELP: [&str; 19] = [
    "Left/Right, Tab   select a channel (Tab: inputs <-> outputs)",
    "Up/Down           level +/- 1 dB (PageUp/PageDown: 6 dB)",
    "0                 level to 0 dB",
    "[ ]               balance left / right, p: centre",
    "m, s              mute, solo",
    "1-9               send the input to output 1-9",
    "Enter             choose the source (input) or the device (output)",
    "e                 exclusive: silence the app's own output",
    "v                 publish the output as a virtual device",
    "n                 rename the channel",
    "i, o              add an input, an output channel",
    "x, Delete         remove the channel",
    "r, R              reset the peak value (R: all channels)",
    ",                 settings",
    "q                 quit",
    "",
    "Mouse: click selects, the wheel moves the level,",
    "a double click in the meter sets the level to 0 dB.",
    "",
];

fn draw(f: &mut Frame, app: &App, ui: &mut Ui) {
    let area = f.area();
    if area.height < 3 || area.width < CW {
        return;
    }
    let n_in = app.strips.len();
    let total = n_in + app.buses.len();
    ui.sel = ui.sel.min(total.saturating_sub(1));

    let driver = if app.driver.is_some() || !cfg!(target_os = "macos") { "" } else { " · virtual driver not installed" };
    let head = format!(
        " MacMixer · {} input{} · {} output{} · {} frames{driver}",
        n_in,
        if n_in == 1 { "" } else { "s" },
        app.buses.len(),
        if app.buses.len() == 1 { "" } else { "s" },
        BUFFER_FRAMES.load(Relaxed),
    );
    f.render_widget(
        Paragraph::new(head).style(Style::new().fg(Color::Black).bg(Color::Cyan)),
        Rect { height: 1, ..area },
    );

    let body = Rect { y: area.y + 1, height: area.height - 2, ..area };
    // A gap of one column separates the inputs from the outputs.
    let x_of = |k: usize, first: usize| -> u16 {
        let gap = (k >= n_in && first < n_in && n_in > 0) as u16;
        (k - first) as u16 * CW + gap
    };
    ui.first = ui.first.min(ui.sel);
    while x_of(ui.sel, ui.first) + CW > body.width && ui.first < ui.sel {
        ui.first += 1;
    }
    ui.hit.clear();
    let all = views(app, (CW - 2) as usize);
    for (k, v) in all.iter().enumerate().skip(ui.first) {
        let x = x_of(k, ui.first);
        if x + CW > body.width {
            break;
        }
        let rect = Rect { x: body.x + x, y: body.y, width: CW, height: body.height };
        let meter = draw_channel(f, rect, v, k == ui.sel, k >= n_in);
        ui.hit.push((rect, meter, k));
    }

    let foot = Rect { y: area.y + area.height - 1, height: 1, ..area };
    let text = match &ui.mode {
        Mode::Rename(buf) => format!(" Name: {buf}█   (Enter: confirm, Esc: cancel)"),
        _ if !ui.msg.is_empty() => format!(" {}", ui.msg),
        _ if n_in == 0 => " Press i to add an input channel, then Enter to pick its source.   ? help   q quit".to_string(),
        _ => " ? help  q quit  ←→ select  ↑↓ level  Enter source/device  m mute  s solo  1-9 sends  i/o add  x remove  , settings".to_string(),
    };
    f.render_widget(Paragraph::new(text).style(Style::new().fg(Color::Gray)), foot);

    match &ui.mode {
        Mode::List { title, items, cur } => {
            popup(f, title, cursor_lines(items.iter().map(|(t, _)| t.clone()), *cur), Some(*cur));
        }
        Mode::Settings(cur) => {
            let mut lines = cursor_lines(settings_items(app).into_iter().map(|(_, text)| text), *cur);
            lines.push(Line::raw(""));
            lines.push(Line::styled(" ↑↓ select   ←→ change   Esc close ", Style::new().fg(Color::DarkGray)));
            popup(f, "Settings", lines, Some(*cur));
        }
        Mode::Confirm => {
            let name = all.get(ui.sel).map(|v| v.title.clone()).unwrap_or_default();
            popup(f, "Remove", vec![Line::raw(format!(" Remove the channel “{name}”?  y / n ")), Line::raw("")], None);
        }
        Mode::Help => popup(f, "Keys", HELP.iter().map(|l| Line::raw(format!(" {l} "))).collect(), None),
        _ => {}
    }
}

fn source_items(app: &App) -> Vec<(String, Pick)> {
    let mut items = vec![("None".to_string(), Pick::Source(SourceCfg::None))];
    for (d, (name, ch)) in app.in_devs.iter().enumerate() {
        for (label, src) in crate::channel_sources(name, *ch, app.in_ports.get(d)) {
            items.push((format!("{name} · {label}"), Pick::Source(src)));
        }
    }
    for a in &app.apps {
        let src = SourceCfg::App { bundle_id: a.bundle_id.clone(), name: a.name.clone() };
        items.push((format!("App {} {}", if a.playing { "▶" } else { "·" }, a.name), Pick::Source(src)));
    }
    items
}

fn device_items(app: &App) -> Vec<(String, Pick)> {
    let mut items = vec![
        ((if cfg!(target_os = "macos") { "None (virtual device only)" } else { "None (not connected)" }).to_string(), Pick::Device(None)),
        ("System output".to_string(), Pick::Device(Some(None))),
    ];
    for d in &app.out_devs {
        items.push((d.clone(), Pick::Device(Some(Some(d.clone())))));
    }
    items
}

fn step<T: PartialEq + Copy>(choices: &[T], cur: T, up: bool) -> T {
    let k = choices.iter().position(|c| *c == cur).unwrap_or(0);
    choices[if up { (k + 1).min(choices.len() - 1) } else { k.saturating_sub(1) }]
}

fn change_setting(app: &mut App, item: usize, up: bool) {
    match item {
        0 => {
            let cur = BUFFER_FRAMES.load(Relaxed);
            let new = step(&BUFFER_CHOICES, cur, up);
            if new != cur {
                app.apply(Action::Latency(new));
            }
        }
        1 => {
            let new = step(&VDEV_RATES, app.vdev_rate, up);
            if new != app.vdev_rate {
                app.apply(Action::VirtualRate(new));
            }
        }
        2 => app.couple = !app.couple,
        3 => app.peak_auto = !app.peak_auto,
        _ => {
            let f = if up { 1.25 } else { 0.8 };
            app.peak_secs = ((app.peak_secs * f * 2.0).round() / 2.0).clamp(0.5, 60.0);
        }
    }
}

fn set_db(app: &mut App, k: usize, f: impl Fn(f32) -> f32) {
    let n_in = app.strips.len();
    let db = if k < n_in { &mut app.strips[k].cfg.db } else { &mut app.buses[k - n_in].cfg.db };
    *db = f(*db).clamp(MIN_DB, MAX_DB);
}

fn on_key(app: &mut App, ui: &mut Ui, key: KeyEvent) {
    let n_in = app.strips.len();
    let total = n_in + app.buses.len();
    let mode = std::mem::replace(&mut ui.mode, Mode::Normal);
    match mode {
        Mode::Help => {}
        Mode::Confirm => {
            if matches!(key.code, KeyCode::Char('y' | 'Y') | KeyCode::Enter) {
                if ui.sel < n_in {
                    app.apply(Action::RemoveStrip(ui.sel));
                } else if app.buses.len() > 1 {
                    app.apply(Action::RemoveBus(ui.sel - n_in));
                }
            }
        }
        Mode::Rename(mut buf) => match key.code {
            KeyCode::Enter => {
                if ui.sel < n_in {
                    app.strips[ui.sel].cfg.name = buf;
                } else {
                    // The virtual device is renamed by the periodic scan.
                    app.buses[ui.sel - n_in].cfg.name = buf;
                }
            }
            KeyCode::Esc => {}
            KeyCode::Backspace => {
                buf.pop();
                ui.mode = Mode::Rename(buf);
            }
            KeyCode::Char(c) => {
                if buf.chars().count() < 40 {
                    buf.push(c);
                }
                ui.mode = Mode::Rename(buf);
            }
            _ => ui.mode = Mode::Rename(buf),
        },
        Mode::Settings(cur) => match key.code {
            KeyCode::Esc | KeyCode::Char('q' | ',') => {}
            KeyCode::Up | KeyCode::Char('k') => ui.mode = Mode::Settings(cur.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => ui.mode = Mode::Settings((cur + 1).min(settings_items(app).len() - 1)),
            KeyCode::Left | KeyCode::Char('h') => {
                change_setting(app, settings_items(app)[cur].0, false);
                ui.mode = Mode::Settings(cur);
            }
            KeyCode::Right | KeyCode::Char('l' | ' ') | KeyCode::Enter => {
                change_setting(app, settings_items(app)[cur].0, true);
                ui.mode = Mode::Settings(cur);
            }
            _ => ui.mode = Mode::Settings(cur),
        },
        Mode::List { title, mut items, cur } => match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {}
            KeyCode::Up | KeyCode::Char('k') => ui.mode = Mode::List { title, items, cur: cur.saturating_sub(1) },
            KeyCode::Down | KeyCode::Char('j') => {
                let cur = (cur + 1).min(items.len() - 1);
                ui.mode = Mode::List { title, items, cur };
            }
            KeyCode::PageUp => ui.mode = Mode::List { title, items, cur: cur.saturating_sub(10) },
            KeyCode::PageDown => {
                let cur = (cur + 10).min(items.len() - 1);
                ui.mode = Mode::List { title, items, cur };
            }
            KeyCode::Enter => match items.swap_remove(cur).1 {
                Pick::Source(src) if ui.sel < n_in => app.apply(Action::SetSource(ui.sel, src)),
                Pick::Device(d) if ui.sel >= n_in => {
                    let j = ui.sel - n_in;
                    let b = &mut app.buses[j];
                    b.cfg.hw_off = d.is_none();
                    if let Some(device) = d {
                        b.cfg.device = device;
                    }
                    app.apply(Action::ReopenBus(j));
                }
                _ => {}
            },
            _ => ui.mode = Mode::List { title, items, cur },
        },
        Mode::Normal => {
            ui.msg.clear();
            if total == 0 {
                return;
            }
            let big = key.modifiers.contains(KeyModifiers::SHIFT);
            match key.code {
                KeyCode::Char('q') => ui.quit = true,
                KeyCode::Char('?') => ui.mode = Mode::Help,
                KeyCode::Char(',') => ui.mode = Mode::Settings(0),
                KeyCode::Left | KeyCode::Char('h') => ui.sel = ui.sel.saturating_sub(1),
                KeyCode::Right | KeyCode::Char('l') => ui.sel = (ui.sel + 1).min(total - 1),
                KeyCode::Home => ui.sel = 0,
                KeyCode::End => ui.sel = total - 1,
                KeyCode::Tab | KeyCode::BackTab => ui.sel = if ui.sel < n_in { n_in } else { 0 },
                KeyCode::Up | KeyCode::Char('k') => set_db(app, ui.sel, |d| (d + if big { 6.0 } else { 1.0 }).round()),
                KeyCode::Down | KeyCode::Char('j') => set_db(app, ui.sel, |d| (d - if big { 6.0 } else { 1.0 }).round()),
                KeyCode::PageUp => set_db(app, ui.sel, |d| (d + 6.0).round()),
                KeyCode::PageDown => set_db(app, ui.sel, |d| (d - 6.0).round()),
                KeyCode::Char('0') => set_db(app, ui.sel, |_| 0.0),
                KeyCode::Char('i') => {
                    app.apply(Action::AddStrip);
                    ui.sel = app.strips.len() - 1;
                }
                KeyCode::Char('o') => {
                    if app.buses.len() < MAX_BUSES {
                        app.apply(Action::AddBus);
                        ui.sel = app.strips.len() + app.buses.len() - 1;
                    }
                }
                KeyCode::Char('x') | KeyCode::Delete => {
                    if ui.sel >= n_in && app.buses.len() == 1 {
                        ui.msg = "The last output channel cannot be removed.".into();
                    } else {
                        ui.mode = Mode::Confirm;
                    }
                }
                KeyCode::Char('n') => {
                    let name = if ui.sel < n_in { &app.strips[ui.sel].cfg.name } else { &app.buses[ui.sel - n_in].cfg.name };
                    ui.mode = Mode::Rename(name.clone());
                }
                KeyCode::Char('r') => {
                    if ui.sel < n_in { app.strips[ui.sel].meter.reset() } else { app.buses[ui.sel - n_in].meter.reset() }
                }
                KeyCode::Char('R') => {
                    app.strips.iter_mut().for_each(|s| s.meter.reset());
                    app.buses.iter_mut().for_each(|b| b.meter.reset());
                }
                KeyCode::Char('m') => {
                    let m = if ui.sel < n_in { &mut app.strips[ui.sel].cfg.mute } else { &mut app.buses[ui.sel - n_in].cfg.mute };
                    *m = !*m;
                }
                KeyCode::Enter => {
                    ui.mode = if ui.sel < n_in {
                        app.apps = crate::backend::list_apps();
                        Mode::List { title: "Source", items: source_items(app), cur: 0 }
                    } else {
                        Mode::List { title: "Output device", items: device_items(app), cur: 0 }
                    };
                }
                code if ui.sel < n_in => {
                    let i = ui.sel;
                    let s = &mut app.strips[i];
                    match code {
                        KeyCode::Char('s') => s.cfg.solo = !s.cfg.solo,
                        KeyCode::Char('[') => s.cfg.pan = ((s.cfg.pan - 0.1) * 10.0).round().max(-10.0) / 10.0,
                        KeyCode::Char(']') => s.cfg.pan = ((s.cfg.pan + 0.1) * 10.0).round().min(10.0) / 10.0,
                        KeyCode::Char('p') => s.cfg.pan = 0.0,
                        KeyCode::Char('e') => {
                            if matches!(s.cfg.source, SourceCfg::App { .. }) {
                                s.cfg.mute_direct = !s.cfg.mute_direct;
                                app.apply(Action::Reconnect(i));
                            } else {
                                ui.msg = "Exclusive only applies to application sources.".into();
                            }
                        }
                        KeyCode::Char(c @ '1'..='9') => {
                            let j = c as usize - '1' as usize;
                            if let Some(send) = s.cfg.sends.get_mut(j) {
                                *send = !*send;
                            }
                        }
                        _ => {}
                    }
                }
                KeyCode::Char('v') => {
                    let j = ui.sel - n_in;
                    if !cfg!(target_os = "macos") {
                        ui.msg = "Not needed here: the output's ports are already visible to every application.".into();
                    } else if app.driver.is_some() || app.buses[j].cfg.vslot.is_some() {
                        app.apply(Action::ToggleVirtual(j));
                    } else {
                        ui.msg = "The MacMixer audio driver is not installed. Run ./install.sh to install it.".into();
                    }
                }
                _ => {}
            }
        }
    }
}

fn on_mouse(app: &mut App, ui: &mut Ui, m: MouseEvent) {
    if !matches!(ui.mode, Mode::Normal) {
        return;
    }
    let inside = |r: &Rect| m.column >= r.x && m.column < r.x + r.width && m.row >= r.y && m.row < r.y + r.height;
    let Some(&(_, meter, k)) = ui.hit.iter().find(|(r, _, _)| inside(r)) else { return };
    match m.kind {
        MouseEventKind::ScrollUp => set_db(app, k, |d| (d + 1.0).round()),
        MouseEventKind::ScrollDown => set_db(app, k, |d| (d - 1.0).round()),
        MouseEventKind::Down(MouseButton::Left) => {
            ui.sel = k;
            let double = ui.last_click.is_some_and(|(t, c)| c == k && t.elapsed() < Duration::from_millis(400));
            if double && inside(&meter) {
                set_db(app, k, |_| 0.0);
                ui.last_click = None;
            } else {
                ui.last_click = Some((Instant::now(), k));
            }
        }
        _ => {}
    }
}

pub fn run(mut app: App) -> io::Result<()> {
    // Device error callbacks write to stderr, which would garble the screen.
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY);
        if null >= 0 {
            libc::dup2(null, 2);
            libc::close(null);
        }
    }
    let mut terminal = ratatui::try_init()?;
    let _ = execute!(io::stdout(), EnableMouseCapture);
    let mut ui = Ui::new();
    let result = loop {
        app.tick();
        if let Err(e) = terminal.draw(|f| draw(f, &app, &mut ui)) {
            break Err(e);
        }
        // Ten frames per second are enough for the meters; a key or the mouse
        // redraws at once.
        let deadline = Instant::now() + Duration::from_millis(100);
        let mut handled = false;
        loop {
            if handled && !event::poll(Duration::ZERO).unwrap_or(false) {
                break;
            }
            let wait = deadline.saturating_duration_since(Instant::now());
            match event::poll(wait) {
                Ok(false) => break,
                Ok(true) => match event::read() {
                    Ok(Event::Key(k)) if k.kind != KeyEventKind::Release => {
                        if k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL) {
                            ui.quit = true;
                        } else {
                            on_key(&mut app, &mut ui, k);
                        }
                    }
                    // Pointer movement alone changes nothing: no redraw.
                    Ok(Event::Mouse(m)) if matches!(m.kind, MouseEventKind::Moved | MouseEventKind::Drag(_)) => continue,
                    Ok(Event::Mouse(m)) => on_mouse(&mut app, &mut ui, m),
                    Ok(Event::Resize(..)) => {}
                    Ok(_) => continue,
                    Err(_) => ui.quit = true,
                },
                Err(_) => ui.quit = true,
            }
            handled = true;
            if ui.quit {
                break;
            }
        }
        if ui.quit {
            break Ok(());
        }
    };
    let _ = execute!(io::stdout(), DisableMouseCapture);
    ratatui::restore();
    result
}

/// One frame as plain text (`--tui-dump <columns> <rows>`), for UI tests.
pub fn dump(mut app: App, width: u16, height: u16) -> String {
    let mut ui = Ui::new();
    if let Ok(mode) = std::env::var("MACMIXER_TUI_MODE") {
        ui.mode = match mode.as_str() {
            "help" => Mode::Help,
            "settings" => Mode::Settings(0),
            "source" => Mode::List { title: "Source", items: source_items(&app), cur: 0 },
            _ => Mode::Normal,
        };
    }
    // MACMIXER_TUI_WAIT=<ms>: let the mixer run for a while first (meters, connections).
    let wait = std::env::var("MACMIXER_TUI_WAIT").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let until = Instant::now() + Duration::from_millis(wait);
    while Instant::now() < until {
        app.tick();
        std::thread::sleep(Duration::from_millis(100));
    }
    app.tick();
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    let _ = terminal.draw(|f| draw(f, &app, &mut ui));
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}
