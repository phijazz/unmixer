//! Linux / FreeBSD backend: the mixer is a JACK client (JACK itself, or PipeWire through
//! its JACK interface). Every input channel has two input ports and every output channel
//! two output ports; sources and output devices are connections to other clients' ports,
//! made from the menus here or from any patchbay.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use jack::{AsyncClient, AudioIn, AudioOut, Client, ClientOptions, ClientStatus, Control, Port, PortFlags, ProcessScope};

use crate::params::{StripParams, ANY_SOLO, BUFFER_FRAMES};
use crate::{config_path, db_to_gain};
use crate::{Action, BusCfg, Config, Meter, SourceCfg, StripCfg, MAX_BUSES};

pub(crate) const VIRTUAL_PREFIX: &str = "MacMixer: ";
const AUDIO: &str = "32 bit float mono audio";

/// Application capture is a macOS feature; here applications are ordinary JACK clients.
pub(crate) struct AppInfo {
    pub(crate) bundle_id: String,
    pub(crate) name: String,
    pub(crate) playing: bool,
}

pub(crate) fn list_apps() -> Vec<AppInfo> {
    Vec::new()
}

/// Never built here; kept so that the interface code is the same on every system.
pub(crate) struct Aggregate {
    pub(crate) name: String,
    pub(crate) hw_name: String,
}

struct In {
    id: u64,
    params: Arc<StripParams>,
    l: Port<AudioIn>,
    r: Port<AudioIn>,
}

struct Out {
    params: Arc<StripParams>,
    l: Port<AudioOut>,
    r: Port<AudioOut>,
}

enum Cmd {
    AddIn(In),
    RemoveIn(u64),
    AddOut(Out),
    RemoveOut(usize),
}

/// Ports handed back by the audio thread, to be unregistered outside of it.
enum Gone {
    In(In),
    Out(Out),
}

/// The audio thread: owns the ports, mixes inputs into outputs.
struct Mixer {
    ins: Vec<In>,
    outs: Vec<Out>,
    cmds: Receiver<Cmd>,
    gone: Sender<Gone>,
}

impl jack::ProcessHandler for Mixer {
    fn process(&mut self, _: &Client, ps: &ProcessScope) -> Control {
        while let Ok(cmd) = self.cmds.try_recv() {
            match cmd {
                Cmd::AddIn(i) => self.ins.push(i),
                Cmd::AddOut(o) => self.outs.push(o),
                Cmd::RemoveIn(id) => {
                    if let Some(k) = self.ins.iter().position(|i| i.id == id) {
                        let _ = self.gone.send(Gone::In(self.ins.remove(k)));
                    }
                }
                Cmd::RemoveOut(j) => {
                    if j < self.outs.len() {
                        let _ = self.gone.send(Gone::Out(self.outs.remove(j)));
                    }
                }
            }
        }
        let Self { ins, outs, .. } = self;
        for o in outs.iter_mut() {
            o.l.as_mut_slice(ps).fill(0.0);
            o.r.as_mut_slice(ps).fill(0.0);
        }
        let any_solo = ANY_SOLO.load(Relaxed);
        for i in ins.iter() {
            let p = &i.params;
            let gain = p.gain.get();
            let pan = p.pan.get();
            let gl = gain * (1.0 - pan).min(1.0);
            let gr = gain * (1.0 + pan).min(1.0);
            let (l, r) = (i.l.as_slice(ps), i.r.as_slice(ps));
            p.peak_l.raise(l.iter().fold(0.0f32, |m, v| m.max(v.abs())) * gl);
            p.peak_r.raise(r.iter().fold(0.0f32, |m, v| m.max(v.abs())) * gr);
            if p.mute.load(Relaxed) || (any_solo && !p.solo.load(Relaxed)) {
                continue;
            }
            let sends = p.sends.load(Relaxed);
            for (j, o) in outs.iter_mut().enumerate() {
                if sends >> j & 1 == 0 {
                    continue;
                }
                for (d, s) in o.l.as_mut_slice(ps).iter_mut().zip(l) {
                    *d += s * gl;
                }
                for (d, s) in o.r.as_mut_slice(ps).iter_mut().zip(r) {
                    *d += s * gr;
                }
            }
        }
        for o in outs.iter_mut() {
            let p = &o.params;
            let g = if p.mute.load(Relaxed) { 0.0 } else { p.gain.get() };
            let mut peak = [0.0f32; 2];
            for (k, buf) in [o.l.as_mut_slice(ps), o.r.as_mut_slice(ps)].into_iter().enumerate() {
                for v in buf.iter_mut() {
                    *v *= g;
                    peak[k] = peak[k].max(v.abs());
                }
            }
            p.peak_l.raise(peak[0]);
            p.peak_r.raise(peak[1]);
        }
        Control::Continue
    }
}

struct Notifications {
    stopped: Arc<AtomicBool>,
}

impl jack::NotificationHandler for Notifications {
    unsafe fn shutdown(&mut self, _: ClientStatus, _: &str) {
        self.stopped.store(true, Relaxed);
    }
}

pub(crate) struct Strip {
    pub(crate) id: u64,
    pub(crate) cfg: StripCfg,
    pub(crate) params: Arc<StripParams>,
    pub(crate) status: String,
    pub(crate) meter: Meter,
    /// Short names of the two ports, and the channel name they were made from.
    ports: [String; 2],
    named: String,
    /// The source is wired; left alone after that so that patchbay changes are kept.
    connected: bool,
}

pub(crate) struct BusUi {
    pub(crate) cfg: BusCfg,
    pub(crate) params: Arc<StripParams>,
    pub(crate) dev_name: String,
    pub(crate) err: String,
    pub(crate) verr: String,
    pub(crate) agg: Option<Aggregate>,
    pub(crate) meter: Meter,
    ports: [String; 2],
    named: String,
    connected: bool,
}

pub(crate) struct App {
    pub(crate) strips: Vec<Strip>,
    pub(crate) buses: Vec<BusUi>,
    /// Clients that have output ports, with their number of ports.
    pub(crate) in_devs: Vec<(String, u16)>,
    /// Short names of those ports, per client.
    pub(crate) in_ports: Vec<Vec<String>>,
    /// Clients that have input ports.
    pub(crate) out_devs: Vec<String>,
    pub(crate) apps: Vec<AppInfo>,
    pub(crate) peak_auto: bool,
    pub(crate) peak_secs: f32,
    /// macOS-only settings, carried through the configuration file unchanged.
    pub(crate) driver: Option<u32>,
    pub(crate) vdev_rate: u32,
    pub(crate) couple: bool,
    buffer: u32,
    pub(crate) shot: Option<String>,
    pub(crate) shot_state: Arc<std::sync::atomic::AtomicU8>,
    pub(crate) started: Instant,
    client: AsyncClient<Notifications, Mixer>,
    cmds: Sender<Cmd>,
    gone: Receiver<Gone>,
    stopped: Arc<AtomicBool>,
    /// Output ports of the other clients, grouped by client, in the server's order.
    sources: Vec<(String, Vec<String>)>,
    /// Input ports of the other clients.
    sinks: Vec<(String, Vec<String>)>,
    last_scan: Instant,
    last_save: Instant,
    saved: String,
    next_id: u64,
}

/// A port name made from a channel name (no ':' and not too long).
fn port_base(name: &str, fallback: &str) -> String {
    let clean: String = name.chars().map(|c| if c == ':' || c.is_control() { '-' } else { c }).take(48).collect();
    if clean.trim().is_empty() { fallback.to_string() } else { clean.trim().to_string() }
}

fn group(ports: Vec<String>, own: &str) -> Vec<(String, Vec<String>)> {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for p in ports {
        let Some((client, _)) = p.split_once(':') else { continue };
        if client == own {
            continue;
        }
        match groups.iter_mut().find(|(c, _)| c == client) {
            Some((_, list)) => list.push(p),
            None => groups.push((client.to_string(), vec![p])),
        }
    }
    groups
}

impl App {
    pub(crate) fn new() -> Self {
        let mut cfg: Config = std::fs::read_to_string(config_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if cfg.buses.is_empty() {
            cfg.buses.push(BusCfg { name: "Main".into(), device: None, db: 0.0, mute: false, hw_off: false, vslot: None });
        }
        cfg.buses.truncate(MAX_BUSES);

        let client = match Client::new("MacMixer", ClientOptions::NO_START_SERVER) {
            Ok((client, _)) => client,
            Err(e) => {
                eprintln!("macmixer: cannot connect to JACK or PipeWire ({e}).");
                eprintln!("Start the JACK server, or install PipeWire's JACK support (pipewire-jack).");
                std::process::exit(1);
            }
        };
        BUFFER_FRAMES.store(client.buffer_size(), Relaxed);
        let (cmds, cmds_rx) = channel();
        let (gone_tx, gone) = channel();
        let stopped = Arc::new(AtomicBool::new(false));
        // Room for every channel up front: the audio thread never allocates.
        let mixer = Mixer { ins: Vec::with_capacity(256), outs: Vec::with_capacity(MAX_BUSES), cmds: cmds_rx, gone: gone_tx };
        let client = match client.activate_async(Notifications { stopped: stopped.clone() }, mixer) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("macmixer: cannot start the audio client ({e}).");
                std::process::exit(1);
            }
        };

        let mut app = Self {
            strips: vec![],
            buses: vec![],
            in_devs: vec![],
            in_ports: vec![],
            out_devs: vec![],
            apps: vec![],
            peak_auto: cfg.peak_auto,
            peak_secs: cfg.peak_secs.clamp(0.5, 60.0),
            driver: None,
            vdev_rate: cfg.vdev_rate,
            couple: cfg.couple,
            buffer: cfg.buffer,
            shot: std::env::var("MACMIXER_SCREENSHOT").ok(),
            shot_state: Arc::default(),
            started: Instant::now(),
            client,
            cmds,
            gone,
            stopped,
            sources: vec![],
            sinks: vec![],
            last_scan: Instant::now(),
            last_save: Instant::now(),
            saved: String::new(),
            next_id: 1,
        };
        app.scan_ports();
        for b in cfg.buses {
            app.add_bus(b);
        }
        for mut s in cfg.strips {
            if s.sends.is_empty() {
                s.sends.push(true);
            }
            app.add_strip(s);
        }
        app.saved = app.serialize();
        app
    }

    fn serialize(&self) -> String {
        let cfg = Config {
            buffer: self.buffer,
            peak_auto: self.peak_auto,
            peak_secs: self.peak_secs,
            vdev_rate: self.vdev_rate,
            couple: self.couple,
            buses: self.buses.iter().map(|b| b.cfg.clone()).collect(),
            strips: self.strips.iter().map(|s| s.cfg.clone()).collect(),
        };
        serde_json::to_string_pretty(&cfg).unwrap_or_default()
    }

    fn save_if_changed(&mut self) {
        let s = self.serialize();
        if s != self.saved {
            let path = config_path();
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if std::fs::write(&path, &s).is_ok() {
                self.saved = s;
            }
        }
    }

    fn c(&self) -> &Client {
        self.client.as_client()
    }

    fn full(&self, short: &str) -> String {
        format!("{}:{short}", self.c().name())
    }

    fn scan_ports(&mut self) {
        let own = self.c().name().to_string();
        self.sources = group(self.c().ports(None, Some(AUDIO), PortFlags::IS_OUTPUT), &own);
        self.sinks = group(self.c().ports(None, Some(AUDIO), PortFlags::IS_INPUT), &own);
        self.in_devs = self.sources.iter().map(|(c, p)| (c.clone(), p.len() as u16)).collect();
        let short = |p: &String| p.split_once(':').map_or(p.clone(), |(_, s)| s.to_string());
        self.in_ports = self.sources.iter().map(|(_, p)| p.iter().map(short).collect()).collect();
        self.out_devs = self.sinks.iter().map(|(c, _)| c.clone()).collect();
    }

    /// Registers the L/R pair of a channel; a taken name gets the channel id appended.
    fn register<PS: jack::PortSpec + Default>(&self, base: &str, id: u64) -> Option<(Port<PS>, Port<PS>, [String; 2])> {
        for base in [base.to_string(), format!("{base} #{id}")] {
            let names = [format!("{base} L"), format!("{base} R")];
            let Ok(l) = self.c().register_port(&names[0], PS::default()) else { continue };
            match self.c().register_port(&names[1], PS::default()) {
                Ok(r) => return Some((l, r, names)),
                Err(_) => {
                    let _ = self.c().unregister_port(l);
                }
            }
        }
        None
    }

    fn disconnect_all(&self, short: &str) {
        if let Some(p) = self.c().port_by_name(&self.full(short)) {
            let _ = self.c().disconnect(&p);
        }
    }

    fn add_strip(&mut self, cfg: StripCfg) {
        let id = self.next_id;
        self.next_id += 1;
        let params = StripParams::new();
        let mut strip = Strip {
            id,
            params: params.clone(),
            status: String::new(),
            meter: Meter::default(),
            ports: Default::default(),
            named: cfg.name.clone(),
            connected: false,
            cfg,
        };
        match self.register::<AudioIn>(&port_base(&strip.cfg.name, "Input"), id) {
            Some((l, r, names)) => {
                strip.ports = names;
                let _ = self.cmds.send(Cmd::AddIn(In { id, params, l, r }));
            }
            None => strip.status = "cannot create the ports".into(),
        }
        self.strips.push(strip);
        self.connect(self.strips.len() - 1);
    }

    fn remove_strip(&mut self, i: usize) {
        let s = self.strips.remove(i);
        let _ = self.cmds.send(Cmd::RemoveIn(s.id));
    }

    /// Wires the source of an input channel to its two ports.
    fn connect(&mut self, i: usize) {
        let n_outputs = self.buses.len();
        let s = &mut self.strips[i];
        s.cfg.sends.resize(n_outputs, false);
        if s.ports[0].is_empty() {
            return;
        }
        let ports = s.ports.clone();
        let source = s.cfg.source.clone();
        for p in &ports {
            self.disconnect_all(p);
        }
        let result = match &source {
            SourceCfg::None => Ok(()),
            SourceCfg::App { .. } => Err("not available with JACK".to_string()),
            SourceCfg::Device { name, left, right } => match self.sources.iter().find(|(c, _)| c == name) {
                None => Err("source not found".to_string()),
                Some((_, list)) => {
                    let pick = |k: u16| list.get(k as usize).ok_or("port not found".to_string());
                    // A mono source feeds both sides.
                    pick(*left).and_then(|l| Ok((l, pick(right.unwrap_or(*left))?))).and_then(|(l, r)| {
                        self.c().connect_ports_by_name(l, &self.full(&ports[0])).map_err(|e| e.to_string())?;
                        self.c().connect_ports_by_name(r, &self.full(&ports[1])).map_err(|e| e.to_string())
                    })
                }
            },
        };
        let s = &mut self.strips[i];
        s.connected = result.is_ok();
        s.status = result.err().unwrap_or_default();
    }

    fn add_bus(&mut self, cfg: BusCfg) {
        if self.buses.len() >= MAX_BUSES {
            return;
        }
        let id = self.next_id;
        self.next_id += 1;
        let params = StripParams::new();
        let mut bus = BusUi {
            params: params.clone(),
            dev_name: String::new(),
            err: String::new(),
            verr: String::new(),
            agg: None,
            meter: Meter::default(),
            ports: Default::default(),
            named: cfg.name.clone(),
            connected: false,
            cfg,
        };
        match self.register::<AudioOut>(&port_base(&bus.cfg.name, "Output"), id) {
            Some((l, r, names)) => {
                bus.ports = names;
                let _ = self.cmds.send(Cmd::AddOut(Out { params, l, r }));
            }
            // Keep the audio thread's list in step with ours even without ports.
            None => bus.err = "cannot create the ports".into(),
        }
        let ok = !bus.ports[0].is_empty();
        if ok {
            self.buses.push(bus);
            let j = self.buses.len() - 1;
            self.connect_bus(j);
            for s in &mut self.strips {
                s.cfg.sends.resize(j + 1, false);
            }
        }
    }

    fn remove_bus(&mut self, j: usize) {
        self.buses.remove(j);
        let _ = self.cmds.send(Cmd::RemoveOut(j));
        for s in &mut self.strips {
            if j < s.cfg.sends.len() {
                s.cfg.sends.remove(j);
            }
        }
    }

    /// Wires an output channel to its device: the system playback ports, or a client.
    fn connect_bus(&mut self, j: usize) {
        let b = &self.buses[j];
        let ports = b.ports.clone();
        for p in &ports {
            self.disconnect_all(p);
        }
        let targets: Result<Option<(String, Vec<String>)>, String> = if b.cfg.hw_off {
            Ok(None)
        } else if let Some(name) = &b.cfg.device {
            match self.sinks.iter().find(|(c, _)| c == name) {
                Some((c, list)) => Ok(Some((c.clone(), list.clone()))),
                None => Err("device not found".to_string()),
            }
        } else {
            let own = self.c().name().to_string();
            let physical = self.c().ports(None, Some(AUDIO), PortFlags::IS_INPUT | PortFlags::IS_PHYSICAL);
            group(physical, &own).into_iter().next().map(Some).ok_or("no playback device".to_string())
        };
        let result = targets.and_then(|t| {
            let Some((client, list)) = t else { return Ok(String::new()) };
            let l = list.first().ok_or("device not found".to_string())?;
            let r = list.get(1).unwrap_or(l);
            self.c().connect_ports_by_name(&self.full(&ports[0]), l).map_err(|e| e.to_string())?;
            self.c().connect_ports_by_name(&self.full(&ports[1]), r).map_err(|e| e.to_string())?;
            Ok(client)
        });
        let b = &mut self.buses[j];
        b.connected = result.is_ok();
        match result {
            Ok(name) => {
                b.dev_name = name;
                b.err.clear();
            }
            Err(e) => {
                b.dev_name = b.cfg.device.clone().unwrap_or_default();
                b.err = e;
            }
        }
    }

    /// Follows a renamed channel with its port names.
    fn rename_ports(&self, ports: &mut [String; 2], name: &str, fallback: &str) {
        let base = port_base(name, fallback);
        for (k, side) in ["L", "R"].into_iter().enumerate() {
            let new = format!("{base} {side}");
            if let Some(mut p) = self.c().port_by_name(&self.full(&ports[k])) {
                if p.set_name(&new).is_ok() {
                    ports[k] = new;
                }
            }
        }
    }

    pub(crate) fn apply(&mut self, action: Action) {
        match action {
            Action::AddStrip => {
                let n = self.strips.len() + 1;
                let mut sends = vec![false; self.buses.len()];
                if let Some(first) = sends.first_mut() {
                    *first = true;
                }
                self.add_strip(StripCfg {
                    name: format!("Input {n}"),
                    source: SourceCfg::None,
                    db: 0.0,
                    pan: 0.0,
                    mute: false,
                    solo: false,
                    sends,
                    mute_direct: true,
                });
            }
            Action::AddBus => {
                let n = self.buses.len() + 1;
                self.add_bus(BusCfg { name: format!("Output {n}"), device: None, db: 0.0, mute: false, hw_off: false, vslot: None });
            }
            Action::RemoveStrip(i) => self.remove_strip(i),
            Action::Reconnect(i) => self.connect(i),
            Action::SetSource(i, src) => {
                let s = &mut self.strips[i];
                if s.cfg.name.starts_with("Input") || s.cfg.name.is_empty() {
                    if let SourceCfg::Device { name, .. } = &src {
                        s.cfg.name = name.clone();
                    }
                }
                s.cfg.source = src;
                self.scan_ports();
                self.connect(i);
            }
            Action::RemoveBus(j) => self.remove_bus(j),
            Action::ReopenBus(j) => {
                self.scan_ports();
                self.connect_bus(j);
            }
            // The buffer size belongs to the server, and there is no virtual device:
            // every output channel already is a pair of ports that others can read.
            Action::ToggleVirtual(_) | Action::VirtualRate(_) | Action::Latency(_) => {}
        }
    }

    /// Periodic work: parameters to the audio thread, meters, rescans, autosave.
    pub(crate) fn tick(&mut self) {
        let mut any_solo = false;
        let auto = self.peak_auto.then(|| Duration::from_secs_f32(self.peak_secs));
        for s in &mut self.strips {
            let mask = s.cfg.sends.iter().enumerate().fold(0u32, |m, (j, on)| m | ((*on as u32) << j));
            s.params.sends.store(mask, Relaxed);
            s.params.gain.set(db_to_gain(s.cfg.db));
            s.params.pan.set(s.cfg.pan);
            s.params.mute.store(s.cfg.mute, Relaxed);
            s.params.solo.store(s.cfg.solo, Relaxed);
            any_solo |= s.cfg.solo;
            s.meter.update([s.params.peak_l.take(), s.params.peak_r.take()], auto);
        }
        ANY_SOLO.store(any_solo, Relaxed);
        for b in &mut self.buses {
            b.params.gain.set(db_to_gain(b.cfg.db));
            b.params.mute.store(b.cfg.mute, Relaxed);
            b.meter.update([b.params.peak_l.take(), b.params.peak_r.take()], auto);
        }
        // Ports the audio thread has let go of.
        while let Ok(g) = self.gone.try_recv() {
            match g {
                Gone::In(i) => {
                    let _ = self.c().unregister_port(i.l);
                    let _ = self.c().unregister_port(i.r);
                }
                Gone::Out(o) => {
                    let _ = self.c().unregister_port(o.l);
                    let _ = self.c().unregister_port(o.r);
                }
            }
        }

        if self.last_scan.elapsed() > Duration::from_secs(2) {
            self.last_scan = Instant::now();
            if self.stopped.load(Relaxed) {
                for b in &mut self.buses {
                    b.err = "audio server stopped".into();
                }
                return;
            }
            BUFFER_FRAMES.store(self.c().buffer_size(), Relaxed);
            self.scan_ports();
            for i in 0..self.strips.len() {
                let s = &self.strips[i];
                if s.cfg.name != s.named {
                    let (mut ports, name) = (s.ports.clone(), s.cfg.name.clone());
                    self.rename_ports(&mut ports, &name, "Input");
                    let s = &mut self.strips[i];
                    s.ports = ports;
                    s.named = name;
                }
                let s = &self.strips[i];
                if let SourceCfg::Device { name, .. } = &s.cfg.source {
                    let present = self.sources.iter().any(|(c, _)| c == name);
                    if s.connected && !present {
                        // The source went away: wire it again when it comes back.
                        let s = &mut self.strips[i];
                        s.connected = false;
                        s.status = "source not found".into();
                    } else if !s.connected && present {
                        self.connect(i);
                    }
                }
            }
            for j in 0..self.buses.len() {
                let b = &self.buses[j];
                if b.cfg.name != b.named {
                    let (mut ports, name) = (b.ports.clone(), b.cfg.name.clone());
                    self.rename_ports(&mut ports, &name, "Output");
                    let b = &mut self.buses[j];
                    b.ports = ports;
                    b.named = name;
                }
                let b = &self.buses[j];
                if !b.cfg.hw_off {
                    let present = match &b.cfg.device {
                        Some(name) => self.sinks.iter().any(|(c, _)| c == name),
                        None => true,
                    };
                    if b.connected && !present {
                        let b = &mut self.buses[j];
                        b.connected = false;
                        b.err = "device not found".into();
                    } else if !b.connected && present {
                        self.connect_bus(j);
                    }
                }
            }
        }
        if self.last_save.elapsed() > Duration::from_secs(1) {
            self.last_save = Instant::now();
            self.save_if_changed();
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.save_if_changed();
    }
}
