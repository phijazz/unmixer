//! macOS backend: CoreAudio devices (cpal), application taps, the virtual audio driver
//! and its aggregate devices.

use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) use crate::engine::VIRTUAL_PREFIX;
use crate::engine::{self, Bus, BusInput, Target};
use crate::params::{StripParams, ANY_SOLO, BUFFER_FRAMES};
pub(crate) use crate::tap::{list_apps, AppInfo};
use crate::{aggregate, config_path, db_to_gain, tap, vdev};
use crate::{Action, BusCfg, Config, Meter, SourceCfg, StripCfg, BUFFER_CHOICES, MAX_BUSES, VDEV_RATES};

/// The driver's plug-in object, unless MACMIXER_NO_DRIVER is set (used for UI tests).
pub(crate) fn find_driver() -> Option<u32> {
    if std::env::var_os("MACMIXER_NO_DRIVER").is_some() { None } else { vdev::plugin() }
}

pub(crate) enum Handle {
    Device(#[allow(dead_code)] cpal::Stream),
    Tap(tap::TapSource),
}

pub(crate) struct Strip {
    pub(crate) id: u64,
    pub(crate) cfg: StripCfg,
    pub(crate) params: Arc<StripParams>,
    pub(crate) handle: Option<Handle>,
    pub(crate) status: String,
    pub(crate) meter: Meter,
}

pub(crate) struct BusUi {
    pub(crate) cfg: BusCfg,
    pub(crate) rt: Arc<Bus>,
    pub(crate) stream: Option<cpal::Stream>,
    pub(crate) dev_name: String,
    pub(crate) err: String,
    /// Second sink feeding this output's virtual device.
    pub(crate) vrt: Option<Arc<Bus>>,
    pub(crate) vstream: Option<cpal::Stream>,
    pub(crate) verr: String,
    /// Aggregate "system output + virtual device", for single-device applications.
    pub(crate) agg: Option<Aggregate>,
    /// Sample rates the two streams were opened at.
    pub(crate) rate: u32,
    pub(crate) vrate: u32,
    /// The preferred rate has been given to the virtual device (done once; after that
    /// MacMixer follows whatever rate the device is set to).
    pub(crate) vrate_set: bool,
    pub(crate) meter: Meter,
}

pub(crate) struct Aggregate {
    pub(crate) id: u32,
    /// (hardware device UID, virtual device name) it was built from.
    pub(crate) key: (String, String),
    pub(crate) name: String,
    pub(crate) hw_name: String,
}

pub(crate) fn virtual_name(cfg: &BusCfg) -> String {
    let name = cfg.name.replace(['\n', '\r'], " ");
    let name = if name.trim().is_empty() { "Output" } else { name.trim() };
    format!("{VIRTUAL_PREFIX}{name}")
}

pub(crate) struct App {
    pub(crate) strips: Vec<Strip>,
    pub(crate) buses: Vec<BusUi>,
    pub(crate) in_devs: Vec<(String, u16)>,
    /// Channel names per input device (none on macOS: channels are numbered).
    pub(crate) in_ports: Vec<Vec<String>>,
    pub(crate) out_devs: Vec<String>,
    pub(crate) apps: Vec<tap::AppInfo>,
    pub(crate) peak_auto: bool,
    pub(crate) peak_secs: f32,
    /// The virtual audio driver's plug-in object, when the driver is installed.
    pub(crate) driver: Option<u32>,
    pub(crate) vdev_rate: u32,
    pub(crate) couple: bool,
    /// MACMIXER_SCREENSHOT=<file.bmp>: save a picture of the window, then quit (UI tests).
    pub(crate) shot: Option<String>,
    pub(crate) shot_state: Arc<std::sync::atomic::AtomicU8>,
    pub(crate) started: Instant,
    pub(crate) last_scan: Instant,
    pub(crate) last_save: Instant,
    pub(crate) saved: String,
    pub(crate) next_id: u64,
}

impl App {
    pub(crate) fn new() -> Self {
        let mut cfg: Config = std::fs::read_to_string(config_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if BUFFER_CHOICES.contains(&cfg.buffer) {
            BUFFER_FRAMES.store(cfg.buffer, Relaxed);
        }
        if cfg.buses.is_empty() {
            cfg.buses.push(BusCfg { name: "Main".into(), device: None, db: 0.0, mute: false, hw_off: false, vslot: None });
        }
        cfg.buses.truncate(MAX_BUSES);
        let mut app = Self {
            strips: vec![],
            buses: vec![],
            in_devs: engine::input_devices(),
            in_ports: vec![],
            out_devs: engine::output_devices(),
            apps: tap::list_apps(),
            peak_auto: cfg.peak_auto,
            peak_secs: cfg.peak_secs.clamp(0.5, 60.0),
            driver: find_driver(),
            vdev_rate: if VDEV_RATES.contains(&cfg.vdev_rate) { cfg.vdev_rate } else { 48_000 },
            couple: cfg.couple,
            shot: std::env::var("MACMIXER_SCREENSHOT").ok(),
            shot_state: Arc::default(),
            started: Instant::now(),
            last_scan: Instant::now(),
            last_save: Instant::now(),
            saved: String::new(),
            next_id: 1,
        };
        if app.driver.is_some() {
            aggregate::destroy_stale();
        }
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

    pub(crate) fn serialize(&self) -> String {
        let cfg = Config {
            buffer: BUFFER_FRAMES.load(Relaxed),
            peak_auto: self.peak_auto,
            peak_secs: self.peak_secs,
            vdev_rate: self.vdev_rate,
            couple: self.couple,
            buses: self.buses.iter().map(|b| b.cfg.clone()).collect(),
            strips: self.strips.iter().map(|s| s.cfg.clone()).collect(),
        };
        serde_json::to_string_pretty(&cfg).unwrap_or_default()
    }

    pub(crate) fn save_if_changed(&mut self) {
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

    pub(crate) fn open_bus_output(&mut self, j: usize) {
        let b = &mut self.buses[j];
        b.stream = None;
        b.err.clear();
        if b.cfg.hw_off {
            b.dev_name.clear();
            return;
        }
        let target = match &b.cfg.device {
            Some(name) => Target::Name(name),
            None => Target::Default,
        };
        match engine::open_output(&target, b.rt.clone()) {
            Ok((stream, name, rate)) => {
                b.stream = Some(stream);
                b.dev_name = name;
                b.rate = rate;
            }
            Err(e) => {
                b.dev_name = b.cfg.device.clone().unwrap_or_default();
                b.err = e;
            }
        }
    }

    /// Starts playing an output channel into its virtual device.
    pub(crate) fn open_virtual(&mut self, j: usize) {
        let b = &mut self.buses[j];
        b.vstream = None;
        b.verr.clear();
        let (Some(slot), Some(vrt)) = (b.cfg.vslot, b.vrt.clone()) else { return };
        if self.driver.is_none() {
            b.verr = "driver not installed".into();
            return;
        }
        // The device appears a moment after it is requested; all of this is retried periodically.
        let Some(current) = vdev::get_rate(slot) else {
            b.verr = "virtual device starting…".into();
            return;
        };
        if !b.vrate_set {
            b.vrate_set = true;
            if current != self.vdev_rate {
                // Takes effect asynchronously; the stream is opened on the next retry.
                vdev::set_rate(slot, self.vdev_rate);
                b.verr = "virtual device starting…".into();
                return;
            }
        }
        match engine::open_output(&Target::Uid(&vdev::uid(slot)), vrt) {
            Ok((stream, _, rate)) => {
                b.vstream = Some(stream);
                b.vrate = rate;
            }
            Err(_) => b.verr = "virtual device starting…".into(),
        }
    }

    /// Tells the driver which virtual devices should exist (one per enabled output).
    pub(crate) fn sync_virtual_devices(&mut self) {
        let Some(plugin) = self.driver else { return };
        let mut lines = vec![String::new(); vdev::MAX_DEVICES];
        for b in &self.buses {
            if let Some(slot) = b.cfg.vslot.filter(|&s| s < vdev::MAX_DEVICES) {
                lines[slot] = virtual_name(&b.cfg);
            }
        }
        let text = lines.join("\n");
        if vdev::get_names(plugin).as_deref() != Some(&text) {
            vdev::set_names(plugin, &text);
        }
    }

    /// Keeps one aggregate "system output + virtual device" per virtual device, rebuilt
    /// when the system output or the name changes.
    pub(crate) fn sync_aggregates(&mut self) {
        let default = if self.couple && self.driver.is_some() { aggregate::default_output() } else { None };
        for b in &mut self.buses {
            let desired = match (&default, b.cfg.vslot) {
                // Only once the virtual device really exists.
                (Some(d), Some(slot)) if vdev::get_rate(slot).is_some() => {
                    Some((slot, (d.uid.clone(), virtual_name(&b.cfg)), d.name.clone()))
                }
                _ => None,
            };
            if b.agg.as_ref().map(|a| &a.key) == desired.as_ref().map(|d| &d.1) {
                continue;
            }
            if let Some(a) = b.agg.take() {
                aggregate::destroy(a.id);
            }
            if let Some((slot, key, hw_name)) = desired {
                let name = format!("{} + {}", key.1, hw_name);
                match aggregate::create(slot, &name, &key.0) {
                    Ok(id) => b.agg = Some(Aggregate { id, key, name, hw_name }),
                    Err(e) => b.verr = e,
                }
            }
        }
    }

    pub(crate) fn toggle_virtual(&mut self, j: usize) {
        if self.buses[j].cfg.vslot.is_some() {
            let b = &mut self.buses[j];
            if let Some(a) = b.agg.take() {
                aggregate::destroy(a.id);
            }
            b.cfg.vslot = None;
            b.vrt = None;
            b.vstream = None;
            b.verr.clear();
        } else {
            let used: Vec<usize> = self.buses.iter().filter_map(|b| b.cfg.vslot).collect();
            let Some(slot) = (0..vdev::MAX_DEVICES).find(|s| !used.contains(s)) else { return };
            let b = &mut self.buses[j];
            b.cfg.vslot = Some(slot);
            b.vrate_set = false;
            b.vrt = Some(Bus::sharing(b.rt.params.clone(), j));
        }
        self.sync_virtual_devices();
        self.open_virtual(j);
        self.reconnect_all();
    }

    pub(crate) fn add_bus(&mut self, cfg: BusCfg) {
        if self.buses.len() >= MAX_BUSES {
            return;
        }
        let j = self.buses.len();
        let rt = Bus::new(j);
        let vrt = cfg.vslot.map(|_| Bus::sharing(rt.params.clone(), j));
        self.buses.push(BusUi {
            cfg,
            rt,
            stream: None,
            dev_name: String::new(),
            err: String::new(),
            vrt,
            vstream: None,
            verr: String::new(),
            agg: None,
            rate: 0,
            vrate: 0,
            vrate_set: false,
            meter: Meter::default(),
        });
        self.sync_virtual_devices();
        self.open_bus_output(j);
        self.open_virtual(j);
        self.reconnect_all();
    }

    pub(crate) fn remove_bus(&mut self, j: usize) {
        if let Some(a) = self.buses.remove(j).agg {
            aggregate::destroy(a.id);
        }
        for (k, b) in self.buses.iter().enumerate() {
            b.rt.index.store(k, Relaxed);
            if let Some(v) = &b.vrt {
                v.index.store(k, Relaxed);
            }
        }
        for s in &mut self.strips {
            if j < s.cfg.sends.len() {
                s.cfg.sends.remove(j);
            }
        }
        self.sync_virtual_devices();
        self.reconnect_all();
    }

    /// Every running sink: the hardware output and/or the virtual device of each output.
    pub(crate) fn sinks(&self) -> Vec<Arc<Bus>> {
        self.buses
            .iter()
            .flat_map(|b| (!b.cfg.hw_off).then(|| b.rt.clone()).into_iter().chain(b.vrt.clone()))
            .collect()
    }

    pub(crate) fn detach(&self, strip_id: u64) {
        for b in &self.buses {
            b.rt.inputs.lock().unwrap().retain(|x| x.strip_id != strip_id);
            if let Some(v) = &b.vrt {
                v.inputs.lock().unwrap().retain(|x| x.strip_id != strip_id);
            }
        }
    }

    pub(crate) fn add_strip(&mut self, cfg: StripCfg) {
        let id = self.next_id;
        self.next_id += 1;
        self.strips.push(Strip { id, cfg, params: StripParams::new(), handle: None, status: String::new(), meter: Meter::default() });
        self.connect(self.strips.len() - 1);
    }

    pub(crate) fn remove_strip(&mut self, i: usize) {
        let s = self.strips.remove(i);
        self.detach(s.id);
    }

    pub(crate) fn reconnect_all(&mut self) {
        for i in 0..self.strips.len() {
            self.connect(i);
        }
    }

    /// (Ré)ouvre la source d'une tranche et la branche sur tous les bus.
    pub(crate) fn connect(&mut self, i: usize) {
        let sinks = self.sinks();
        let n = sinks.len();
        self.detach(self.strips[i].id);
        let n_outputs = self.buses.len();
        let s = &mut self.strips[i];
        s.cfg.sends.resize(n_outputs, false);
        s.handle = None;
        s.status.clear();
        let res = match &s.cfg.source {
            SourceCfg::None => return,
            SourceCfg::Device { name, left, right } => {
                engine::open_device_input(name, *left, *right, n).map(|(st, inp)| (Handle::Device(st), inp))
            }
            SourceCfg::App { bundle_id, .. } => match self.apps.iter().find(|a| &a.bundle_id == bundle_id) {
                Some(a) => tap::open_tap(&a.objects, s.cfg.mute_direct, n).map(|(t, inp)| (Handle::Tap(t), inp)),
                None => Err("app not running".into()),
            },
        };
        match res {
            Ok((h, inputs)) => {
                for (sink, input) in sinks.iter().zip(inputs) {
                    sink.inputs.lock().unwrap().push(BusInput { strip_id: s.id, params: s.params.clone(), input });
                }
                s.handle = Some(h);
            }
            Err(e) => s.status = e,
        }
    }

    pub(crate) fn set_latency(&mut self, frames: u32) {
        BUFFER_FRAMES.store(frames, Relaxed);
        for j in 0..self.buses.len() {
            self.open_bus_output(j);
            self.open_virtual(j);
        }
        self.reconnect_all();
    }

    pub(crate) fn apply(&mut self, action: Action) {
        match action {
            Action::AddStrip => {
                let n = self.strips.len() + 1;
                let mut sends = vec![false; self.buses.len()];
                sends[0] = true;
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
            Action::Reconnect(i) => {
                self.apps = tap::list_apps();
                self.connect(i);
            }
            Action::SetSource(i, src) => {
                let s = &mut self.strips[i];
                if s.cfg.name.starts_with("Input") || s.cfg.name.is_empty() {
                    if let SourceCfg::App { name, .. } | SourceCfg::Device { name, .. } = &src {
                        s.cfg.name = name.clone();
                    }
                }
                s.cfg.source = src;
                self.apps = tap::list_apps();
                self.connect(i);
            }
            Action::RemoveBus(j) => self.remove_bus(j),
            Action::ReopenBus(j) => {
                self.open_bus_output(j);
                self.reconnect_all();
            }
            Action::ToggleVirtual(j) => self.toggle_virtual(j),
            Action::VirtualRate(r) => {
                self.vdev_rate = r;
                for j in 0..self.buses.len() {
                    self.buses[j].vrate_set = false;
                    self.open_virtual(j);
                }
            }
            Action::Latency(f) => self.set_latency(f),
        }
    }

    /// Travail périodique : paramètres → threads audio, vu-mètres, rescans, sauvegarde.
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
            let p = &b.rt.params;
            p.gain.set(db_to_gain(b.cfg.db));
            p.mute.store(b.cfg.mute, Relaxed);
            b.meter.update([p.peak_l.take(), p.peak_r.take()], auto);
        }

        if self.last_scan.elapsed() > Duration::from_secs(2) {
            self.last_scan = Instant::now();
            self.in_devs = engine::input_devices();
            self.out_devs = engine::output_devices();
            self.apps = tap::list_apps();
            for i in 0..self.strips.len() {
                let s = &self.strips[i];
                let stale = match (&s.cfg.source, &s.handle) {
                    (SourceCfg::None, _) => false,
                    (_, None) => true,
                    // L'appli a quitté ou lancé de nouveaux processus audio : on refait le tap.
                    (SourceCfg::App { bundle_id, .. }, Some(Handle::Tap(t))) => self
                        .apps
                        .iter()
                        .find(|a| &a.bundle_id == bundle_id)
                        .is_none_or(|a| a.objects != t.objects),
                    _ => false,
                };
                if stale {
                    self.connect(i);
                }
            }
            self.driver = find_driver();
            self.sync_virtual_devices();
            self.sync_aggregates();
            for j in 0..self.buses.len() {
                // Reopen an output whose device or sample rate changed behind our back
                // (system default switched, rate changed in Audio MIDI Setup or by another app).
                let b = &self.buses[j];
                let hw_stale = !b.cfg.hw_off && {
                    let target = match &b.cfg.device {
                        Some(name) => Target::Name(name),
                        None => Target::Default,
                    };
                    b.stream.is_none()
                        || engine::output_info(&target).is_some_and(|(n, r)| n != b.dev_name || r != b.rate)
                };
                let v_stale = b.cfg.vslot.is_some_and(|slot| {
                    b.vstream.is_none() || vdev::get_rate(slot).is_some_and(|r| r != b.vrate)
                });
                if hw_stale {
                    self.open_bus_output(j);
                }
                if v_stale {
                    self.open_virtual(j);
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
        // The virtual devices only make sense while the mixer is running.
        for b in &mut self.buses {
            b.vstream = None;
            if let Some(a) = b.agg.take() {
                aggregate::destroy(a.id);
            }
        }
        if let Some(plugin) = self.driver {
            vdev::set_names(plugin, "");
        }
    }
}

