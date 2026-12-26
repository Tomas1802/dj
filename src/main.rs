#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod analysis;
mod automix;
mod engine;
mod midi;
mod plan;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use eframe::egui::{self, Color32, Pos2, Rect, RichText, Sense, Stroke, Vec2};

use engine::{Deck, Mixer, Track, PEAK_HOP};
use midi::UiCmd;
use plan::Meta;

/// UI edits are queued as closures and applied under one short lock per frame.
type Act = Box<dyn FnOnce(&mut Mixer)>;
type Loaded = (usize, PathBuf, Result<Track, String>);
type Scanned = (PathBuf, Option<Meta>);

const COLORS: [Color32; 2] = [Color32::from_rgb(255, 140, 40), Color32::from_rgb(40, 190, 255)];
const AUDIO_EXT: &[&str] = &["mp3", "flac", "wav", "m4a", "aac", "ogg", "aiff", "aif"];
/// Seconds of audio visible in the scrolling waveform at 0 % pitch.
const WINDOW_SECS: f64 = 8.0;

fn main() -> eframe::Result {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1400.0, 900.0]).with_title("DJ"),
        ..Default::default()
    };
    eframe::run_native("DJ", opts, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}

fn dev_name(d: &cpal::Device) -> String {
    d.description().map(|x| x.name().to_string()).unwrap_or_default()
}

fn output_names() -> Vec<String> {
    cpal::default_host().output_devices().map(|ds| ds.map(|d| dev_name(&d)).collect()).unwrap_or_default()
}

/// Saved choice, else the Windows default, else Realtek, else anything real. Windows makes the
/// console the default when plugged in (no speakers on it here), and Steam adds virtual devices.
fn pick_device(want: Option<&str>) -> Option<cpal::Device> {
    let host = cpal::default_host();
    let devs: Vec<cpal::Device> = host.output_devices().ok()?.collect();
    let bad = |d: &cpal::Device| {
        let n = dev_name(d).to_lowercase();
        n.contains("mixtrack") || n.contains("steam streaming")
    };
    want.and_then(|w| devs.iter().find(|d| dev_name(d) == w).cloned())
        .or_else(|| host.default_output_device().filter(|d| !bad(d)))
        .or_else(|| devs.iter().find(|d| dev_name(d).to_lowercase().contains("realtek")).cloned())
        .or_else(|| devs.iter().find(|d| !bad(d)).cloned())
}

/// Open an output stream feeding `mixer`; returns (stream, device name, status text).
/// Set by the stream's error callback (e.g. a Bluetooth speaker dropped); the UI reopens the device.
static AUDIO_LOST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn start_audio(mixer: &Arc<Mutex<Mixer>>, want: Option<&str>) -> Result<(cpal::Stream, String, String), String> {
    let dev = pick_device(want).ok_or("no usable audio output device")?;
    let name = dev_name(&dev);
    let cfg = dev.default_output_config().map_err(|e| e.to_string())?;
    if cfg.sample_format() != cpal::SampleFormat::F32 {
        return Err(format!("{name}: unsupported sample format {:?}", cfg.sample_format()));
    }
    let (ch, sr) = (cfg.channels() as usize, cfg.sample_rate());
    if let Ok(mut m) = mixer.lock() {
        if m.sr != sr || m.channels != ch {
            // ponytail: new device format = fresh mixer; only loaded tracks and positions carry over
            let old = m.clone();
            *m = Mixer::new(sr, ch);
            for (k, o) in m.decks.iter_mut().zip(old.decks) {
                (k.track, k.pos, k.cue) = (o.track, o.pos, o.cue);
            }
        }
    }
    let m2 = mixer.clone();
    let stream = dev
        .build_output_stream(
            cfg.config(),
            // ponytail: plain mutex shared with UI/MIDI (held for microseconds); lock-free if dropouts show up
            move |out: &mut [f32], _: &cpal::OutputCallbackInfo| match m2.lock() {
                Ok(mut m) => m.render(out),
                Err(_) => out.fill(0.0),
            },
            |e| {
                eprintln!("audio: {e}");
                AUDIO_LOST.store(true, std::sync::atomic::Ordering::Relaxed);
            },
            None,
        )
        .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    let cue = if ch >= 4 { "headphone cue on outputs 3-4" } else { "no headphone cue" };
    Ok((stream, name, format!("{sr} Hz · {ch} ch · {cue}")))
}

struct App {
    mixer: Arc<Mutex<Mixer>>,
    _stream: Option<cpal::Stream>,
    audio_dev: String,
    devices: Vec<String>,
    audio_info: String,
    ctrl: Option<midi::Controller>,
    ctrl_info: String,
    ui_tx: mpsc::Sender<UiCmd>,
    ui_rx: mpsc::Receiver<UiCmd>,
    load_tx: mpsc::Sender<Loaded>,
    load_rx: mpsc::Receiver<Loaded>,
    loading: [bool; 2],
    folder: Option<PathBuf>,
    files: Vec<PathBuf>,
    search: String,
    selected: usize,
    scroll_to_sel: bool,
    status: String,
    /// BPM/key per file, filled by background analysis and cached in app storage.
    meta: HashMap<PathBuf, Meta>,
    meta_tx: mpsc::Sender<Scanned>,
    meta_rx: mpsc::Receiver<Scanned>,
    scanning: usize,
    /// Tracks heard this session; the route planner skips them.
    played: HashSet<PathBuf>,
    deck_path: [Option<PathBuf>; 2],
    target: Option<PathBuf>,
    route: Vec<PathBuf>,
    route_key: (Option<PathBuf>, Option<PathBuf>, usize, usize),
}

impl App {
    fn new(cc: &eframe::CreationContext) -> Self {
        let mixer = Arc::new(Mutex::new(Mixer::new(48_000, 2)));
        let saved = cc.storage.and_then(|s| s.get_string("audio_dev"));
        let (stream, audio_dev, audio_info) = match start_audio(&mixer, saved.as_deref()) {
            Ok((s, n, i)) => (Some(s), n, i),
            Err(e) => (None, String::new(), format!("Audio error: {e}")),
        };
        let (ui_tx, ui_rx) = mpsc::channel();
        let (load_tx, load_rx) = mpsc::channel();
        let (meta_tx, meta_rx) = mpsc::channel();
        let mut app = Self {
            mixer,
            _stream: stream,
            audio_dev,
            devices: output_names(),
            audio_info,
            ctrl: None,
            ctrl_info: String::new(),
            ui_tx,
            ui_rx,
            load_tx,
            load_rx,
            loading: [false; 2],
            folder: None,
            files: vec![],
            search: String::new(),
            selected: 0,
            scroll_to_sel: false,
            status: String::new(),
            meta: HashMap::new(),
            meta_tx,
            meta_rx,
            scanning: 0,
            played: HashSet::new(),
            deck_path: [None, None],
            target: None,
            route: vec![],
            route_key: (None, None, 0, 0),
        };
        for line in cc.storage.and_then(|s| s.get_string("meta_v2")).unwrap_or_default().lines() {
            let mut it = line.splitn(3, '\t');
            if let (Some(Ok(bpm)), Some(Ok(key)), Some(p)) =
                (it.next().map(str::parse), it.next().map(str::parse), it.next())
            {
                app.meta.insert(PathBuf::from(p), Meta { bpm, key });
            }
        }
        app.connect_controller();
        if let Some(f) = cc.storage.and_then(|s| s.get_string("folder")) {
            app.set_folder(PathBuf::from(f));
        }
        app
    }

    fn switch_audio(&mut self, name: String) {
        self._stream = None; // release the old device first
        match start_audio(&self.mixer, Some(&name)) {
            Ok((s, n, i)) => (self._stream, self.audio_dev, self.audio_info) = (Some(s), n, i),
            Err(e) => self.audio_info = format!("Audio error: {e}"),
        }
    }

    fn connect_controller(&mut self) {
        self.ctrl = None;
        match midi::connect(self.mixer.clone(), self.ui_tx.clone()) {
            Ok(c) => {
                self.ctrl_info = format!("Controller: {}", c.name);
                self.ctrl = Some(c);
            }
            Err(e) => self.ctrl_info = e,
        }
    }

    fn set_folder(&mut self, p: PathBuf) {
        self.files.clear();
        scan(&p, &mut self.files);
        self.files.sort_by_key(|f| f.file_name().map(|n| n.to_ascii_lowercase()));
        self.folder = Some(p);
        self.selected = 0;
        self.scan_meta();
    }

    // ponytail: cache keyed by path only; an edited file keeps its old BPM/key
    fn scan_meta(&mut self) {
        let todo: Vec<PathBuf> = self.files.iter().filter(|f| !self.meta.contains_key(*f)).cloned().collect();
        self.scanning += todo.len();
        let queue = Arc::new(Mutex::new(todo));
        let workers = std::thread::available_parallelism().map_or(2, |n| n.get() / 2).max(1);
        for _ in 0..workers {
            let (q, tx) = (queue.clone(), self.meta_tx.clone());
            std::thread::spawn(move || {
                while let Some(p) = q.lock().ok().and_then(|mut v| v.pop()) {
                    let m = analysis::meta(&p).ok();
                    if tx.send((p, m)).is_err() {
                        break;
                    }
                }
            });
        }
    }

    /// The track the crowd hears: the playing deck with the most crossfader × volume gain.
    fn current(&self, m: &Mixer) -> Option<PathBuf> {
        let gain = |d: usize| {
            let x = if d == 0 { 1.0 - m.xfader } else { m.xfader };
            (2.0 * x).min(1.0) * m.decks[d].volume
        };
        (0..2)
            .filter(|&d| m.decks[d].playing && gain(d) > 0.0)
            .max_by(|&a, &b| gain(a).total_cmp(&gain(b)))
            .and_then(|d| self.deck_path[d].clone())
    }

    fn update_route(&mut self, m: &Mixer) {
        let cur = self.current(m);
        let key = (cur.clone(), self.target.clone(), self.played.len(), self.meta.len());
        if key == self.route_key {
            return;
        }
        self.route_key = key;
        let idx = |p: &PathBuf| self.files.iter().position(|f| f == p);
        let (Some(from), Some(to)) = (cur.as_ref().and_then(idx), self.target.as_ref().and_then(idx)) else {
            self.route.clear();
            return;
        };
        let meta: Vec<Option<Meta>> = self.files.iter().map(|f| self.meta.get(f).copied()).collect();
        self.route = plan::route(&meta, from, to, |i| self.played.contains(&self.files[i]))
            .map_or(vec![], |r| r.into_iter().map(|i| self.files[i].clone()).collect());
    }

    /// Load onto whichever deck is not playing.
    fn load_free(&mut self, p: PathBuf) {
        let free = self.mixer.lock().ok().and_then(|m| (0..2).rev().find(|&d| !m.decks[d].playing));
        match free {
            Some(d) => self.load(d, p),
            None => self.status = "Both decks are playing".into(),
        }
    }

    fn filtered(&self) -> Vec<usize> {
        let q = self.search.to_lowercase();
        (0..self.files.len())
            .filter(|&i| q.is_empty() || display_name(&self.files[i]).to_lowercase().contains(&q))
            .collect()
    }

    fn load(&mut self, d: usize, path: PathBuf) {
        if self.loading[d] {
            return;
        }
        if self.mixer.lock().is_ok_and(|m| m.decks[d].playing) {
            self.status = format!("Deck {} is playing: stop it before loading", deck_name(d));
            return;
        }
        self.loading[d] = true;
        let tx = self.load_tx.clone();
        std::thread::spawn(move || {
            let r = analysis::load(&path);
            let _ = tx.send((d, path, r));
        });
    }

    fn poll(&mut self) {
        while let Ok(cmd) = self.ui_rx.try_recv() {
            match cmd {
                UiCmd::Browse(n) => {
                    self.selected = (self.selected as i64 + n as i64).max(0) as usize;
                    self.scroll_to_sel = true;
                }
                UiCmd::Load(d) => {
                    if let Some(&i) = self.filtered().get(self.selected) {
                        self.load(d, self.files[i].clone());
                    }
                }
            }
        }
        while let Ok((p, m)) = self.meta_rx.try_recv() {
            self.scanning = self.scanning.saturating_sub(1);
            if let Some(m) = m {
                self.meta.insert(p, m);
            }
        }
        while let Ok((d, path, r)) = self.load_rx.try_recv() {
            self.loading[d] = false;
            match r {
                Ok(t) => {
                    self.meta.insert(path.clone(), Meta { bpm: t.bpm, key: t.key });
                    self.deck_path[d] = Some(path);
                    self.status = format!("Deck {}: {} · {:.2} BPM", deck_name(d), t.name, t.bpm);
                    if let Ok(mut m) = self.mixer.lock() {
                        m.load(d, Arc::new(t));
                    }
                }
                Err(e) => self.status = format!("Load failed: {e}"),
            }
        }
    }

    fn library_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui.button("📁 Music folder…").clicked() {
                if let Some(p) = rfd::FileDialog::new().pick_folder() {
                    self.set_folder(p);
                }
            }
            ui.label(self.folder.as_ref().map_or("No folder selected".into(), |p| p.display().to_string()));
            ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("Search…").desired_width(260.0));
            ui.label(RichText::new("Browse knob + LOAD buttons work too").weak());
            if self.scanning > 0 {
                ui.spinner();
                ui.label(format!("Analysing BPM/key: {} left", self.scanning));
            }
        });
        if let Some(t) = self.target.clone() {
            let mut pick = None;
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(format!("🎯 Target: {}", display_name(&t))).strong());
                if ui.small_button("✕").clicked() {
                    self.target = None;
                }
                if self.route.is_empty() {
                    ui.label(RichText::new("Play a track to plan the route (unanalysed songs are skipped)").weak());
                }
                for p in self.route.iter().skip(1) {
                    ui.label("→");
                    if ui.button(display_name(p)).on_hover_text("Load on the free deck").clicked() {
                        pick = Some(p.clone());
                    }
                }
            });
            if let Some(p) = pick {
                self.load_free(p);
            }
        }
        let list = self.filtered();
        if list.is_empty() {
            return;
        }
        self.selected = self.selected.min(list.len() - 1);
        let row_h = ui.spacing().interact_size.y;
        let mut sa = egui::ScrollArea::vertical().auto_shrink(false);
        if std::mem::take(&mut self.scroll_to_sel) {
            let step = row_h + ui.spacing().item_spacing.y;
            sa = sa.vertical_scroll_offset((self.selected as f32 - 3.0).max(0.0) * step);
        }
        let mut load = None;
        sa.show_rows(ui, row_h, list.len(), |ui, rows| {
            for row in rows {
                let path = &self.files[list[row]];
                ui.horizontal(|ui| {
                    for d in 0..2 {
                        if ui.small_button(RichText::new(deck_name(d)).color(COLORS[d])).clicked() {
                            load = Some((d, path.clone()));
                        }
                    }
                    if ui.small_button("🎯").on_hover_text("Plan a route to this song").clicked() {
                        self.target = Some(path.clone());
                    }
                    let tag = self.meta.get(path).map_or("  ?    ".into(), |m| format!("{:5.1} {:>3}", m.bpm, plan::camelot(m.key)));
                    ui.label(RichText::new(tag).monospace().weak());
                    let mut name = RichText::new(display_name(path));
                    if self.route.contains(path) {
                        name = name.color(Color32::LIGHT_GREEN);
                    } else if self.played.contains(path) {
                        name = name.weak();
                    }
                    if ui.selectable_label(row == self.selected, name).clicked() {
                        self.selected = row;
                    }
                });
            }
        });
        if let Some((d, p)) = load {
            self.load(d, p);
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll();
        let Ok(snap) = self.mixer.lock().map(|m| m.clone()) else { return };
        if let Some(c) = &mut self.ctrl {
            c.update_leds(&snap);
        }
        for d in 0..2 {
            if let (true, Some(p)) = (snap.decks[d].playing, &self.deck_path[d]) {
                if !self.played.contains(p) {
                    self.played.insert(p.clone());
                }
            }
        }
        self.update_route(&snap);
        if AUDIO_LOST.swap(false, std::sync::atomic::Ordering::Relaxed) {
            // ponytail: reopens once per error; a device that keeps failing retries every frame it errors
            self.switch_audio(self.audio_dev.clone());
            self.status = format!("Audio output reconnected: {}", self.audio_dev);
        }
        let mut acts: Vec<Act> = vec![];

        egui::Panel::top("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                let mut pick = None;
                let combo = egui::ComboBox::from_id_salt("audio_dev")
                    .selected_text(format!("🔊 {}", self.audio_dev))
                    .show_ui(ui, |ui| {
                        for n in &self.devices {
                            if ui.selectable_label(*n == self.audio_dev, n).clicked() {
                                pick = Some(n.clone());
                            }
                        }
                    });
                if combo.response.clicked() {
                    self.devices = output_names();
                }
                if let Some(n) = pick {
                    self.switch_audio(n);
                }
                ui.label(&self.audio_info);
                ui.separator();
                ui.label(&self.ctrl_info);
                if ui.button(if self.ctrl.is_none() { "Retry" } else { "⟳" }).on_hover_text("Reconnect controller").clicked() {
                    self.connect_controller();
                }
                ui.separator();
                ui.label(&self.status);
            });
        });
        egui::Panel::bottom("library")
            .resizable(true)
            .default_size(280.0)
            .show(ui, |ui| self.library_ui(ui));
        egui::CentralPanel::default().show(ui, |ui| {
            for d in 0..2 {
                waveform(ui, &snap.decks[d], d, &mut acts);
            }
            ui.add_space(6.0);
            ui.columns(3, |c| {
                deck_ui(&mut c[0], &snap, 0, self.loading[0], &mut acts);
                mixer_ui(&mut c[1], &snap, &mut acts);
                deck_ui(&mut c[2], &snap, 1, self.loading[1], &mut acts);
            });
        });

        if !acts.is_empty() {
            if let Ok(mut m) = self.mixer.lock() {
                for a in acts {
                    a(&mut m);
                }
            }
        }
        ui.ctx().request_repaint();
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        if let Some(f) = &self.folder {
            storage.set_string("folder", f.display().to_string());
        }
        storage.set_string("audio_dev", self.audio_dev.clone());
        let meta: String = self.meta.iter().map(|(p, m)| format!("{}\t{}\t{}\n", m.bpm, m.key, p.display())).collect();
        storage.set_string("meta_v2", meta);
    }
}

fn scan(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            scan(&p, out);
        } else if p
            .extension()
            .and_then(|x| x.to_str())
            .is_some_and(|x| AUDIO_EXT.contains(&x.to_lowercase().as_str()))
        {
            out.push(p);
        }
    }
}

fn display_name(p: &Path) -> String {
    p.file_stem().map_or_else(String::new, |s| s.to_string_lossy().into_owned())
}

fn deck_name(d: usize) -> &'static str {
    ["A", "B"][d]
}

fn mmss(s: f64) -> String {
    let s = s.max(0.0);
    format!("{}:{:04.1}", (s / 60.0) as u32, s % 60.0)
}

fn slider(ui: &mut egui::Ui, label: &str, v: f32, acts: &mut Vec<Act>, set: impl FnOnce(&mut Mixer, f32) + 'static) {
    let mut x = v;
    if ui.add(egui::Slider::new(&mut x, 0.0..=1.0).text(label).show_value(false)).changed() {
        acts.push(Box::new(move |m| set(m, x)));
    }
}

fn deck_ui(ui: &mut egui::Ui, m: &Mixer, d: usize, loading: bool, acts: &mut Vec<Act>) {
    let k = &m.decks[d];
    let col = COLORS[d];
    ui.group(|ui| {
        let title = if loading {
            "Loading + analysing…".to_string()
        } else {
            k.track.as_ref().map_or("empty".into(), |t| t.name.clone())
        };
        ui.label(RichText::new(format!("{}  {title}", deck_name(d))).color(col).strong().size(16.0));
        if let Some(t) = &k.track {
            let secs = k.pos / t.sr as f64;
            let total = t.frames.len() as f64 / t.sr as f64;
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("{:.1} BPM", k.bpm())).size(24.0).color(col));
                ui.label(format!("{:+.2}%", (k.base_rate() - 1.0) * 100.0));
                ui.label(RichText::new(format!("{}  -{}", mmss(secs), mmss(total - secs))).monospace());
            });
        }
        ui.horizontal(|ui| {
            if ui.selectable_label(k.playing, RichText::new("▶ PLAY").size(16.0)).clicked() {
                acts.push(Box::new(move |m| m.play(d)));
            }
            let cue = ui.button(RichText::new("CUE").size(16.0));
            if cue.hovered() && ui.input(|i| i.pointer.primary_pressed()) {
                acts.push(Box::new(move |m| m.cue(d, true)));
            }
            if k.cue_preview && ui.input(|i| i.pointer.primary_released()) {
                acts.push(Box::new(move |m| m.cue(d, false)));
            }
            if ui.selectable_label(k.sync, RichText::new("SYNC").size(16.0)).clicked() {
                acts.push(Box::new(move |m| m.toggle_sync(d)));
            }
            if ui.selectable_label(k.scratch_mode, "VINYL").on_hover_text("Jog wheel scratches when touched").clicked() {
                acts.push(Box::new(move |m| m.decks[d].scratch_mode = !m.decks[d].scratch_mode));
            }
        });
        ui.horizontal(|ui| {
            ui.label("Hot cues");
            for i in 0..4 {
                let set = k.hotcues[i].is_some();
                let r = ui.selectable_label(set, format!(" {} ", i + 1)).on_hover_text("Click: set/jump · Right-click: clear");
                if r.clicked() {
                    acts.push(Box::new(move |m| m.hotcue(d, i, false)));
                }
                if r.secondary_clicked() {
                    acts.push(Box::new(move |m| m.hotcue(d, i, true)));
                }
            }
        });
        ui.horizontal(|ui| {
            ui.label("Loop");
            for beats in [2.0, 4.0, 8.0, 16.0] {
                let active = k.looping
                    && k.track.as_ref().zip(k.loop_in.zip(k.loop_out)).is_some_and(|(t, (a, b))| {
                        ((b - a) - beats * t.beat_len() * t.sr as f64).abs() < 1.0
                    });
                if ui.selectable_label(active, format!("{beats}")).clicked() {
                    acts.push(Box::new(move |m| m.beat_loop(d, beats)));
                }
            }
            if ui.button("IN").clicked() {
                acts.push(Box::new(move |m| m.loop_in(d)));
            }
            if ui.button("OUT").clicked() {
                acts.push(Box::new(move |m| m.loop_out(d)));
            }
            if ui.selectable_label(k.looping, if k.looping { "EXIT" } else { "RELOOP" }).clicked() {
                acts.push(Box::new(move |m| m.reloop(d)));
            }
            if ui.button("½").clicked() {
                acts.push(Box::new(move |m| m.loop_scale(d, 0.5)));
            }
            if ui.button("2×").clicked() {
                acts.push(Box::new(move |m| m.loop_scale(d, 2.0)));
            }
        });
        let mut pct = (k.pitch * k.range * 100.0) as f32;
        let range = (k.range * 100.0) as f32;
        let r = ui.add(egui::Slider::new(&mut pct, -range..=range).text("Pitch %").fixed_decimals(2));
        if r.changed() {
            let v = pct as f64 / (k.range * 100.0);
            acts.push(Box::new(move |m| m.set_pitch(d, v)));
        }
        if r.double_clicked() {
            acts.push(Box::new(move |m| m.set_pitch(d, 0.0)));
        }
    });
}

fn automix_ui(ui: &mut egui::Ui, m: &Mixer, acts: &mut Vec<Act>) {
    let plan = automix::suggest(m);
    let (label, info) = match (&m.auto, &plan) {
        (Some(a), _) => {
            let p = a.progress(m);
            let s = if p < 0.0 { format!("waiting for phrase: {:.0} beats", -p * a.beats) } else { format!("{:.0}%", p * 100.0) };
            ("⏹ CANCEL AI MIX".to_string(), s)
        }
        (None, Some((_, why))) => ("🤖 AI MIX".into(), why.clone()),
        (None, None) => ("🤖 AI MIX".into(), "Play one deck, load the next song on the other".into()),
    };
    let enabled = m.auto.is_some() || plan.is_some();
    if ui.add_enabled(enabled, egui::Button::new(RichText::new(label).size(18.0)).min_size(Vec2::new(ui.available_width(), 32.0))).clicked() {
        acts.push(Box::new(automix::toggle));
    }
    ui.label(RichText::new(info).weak());
    ui.separator();
}

fn mixer_ui(ui: &mut egui::Ui, m: &Mixer, acts: &mut Vec<Act>) {
    ui.group(|ui| {
        automix_ui(ui, m, acts);
        ui.columns(2, |c| {
            for (d, ui) in c.iter_mut().enumerate() {
                let k = &m.decks[d];
                ui.label(RichText::new(format!("Deck {}", deck_name(d))).color(COLORS[d]).strong());
                for (i, name) in [(2, "HIGH"), (1, "MID"), (0, "LOW")] {
                    slider(ui, name, k.eq[i], acts, move |m, v| m.decks[d].eq[i] = v);
                }
                slider(ui, "FILTER", k.filter, acts, move |m, v| m.decks[d].filter = v);
                slider(ui, "VOLUME", k.volume, acts, move |m, v| m.decks[d].volume = v);
                ui.add(egui::ProgressBar::new(k.level.min(1.0)).desired_height(6.0));
                if ui.selectable_label(k.pfl, "🎧 CUE").clicked() {
                    acts.push(Box::new(move |m| m.decks[d].pfl = !m.decks[d].pfl));
                }
            }
        });
        ui.separator();
        let mut x = m.xfader;
        ui.horizontal(|ui| {
            ui.label("A");
            ui.spacing_mut().slider_width = ui.available_width() - 30.0;
            if ui.add(egui::Slider::new(&mut x, 0.0..=1.0).show_value(false)).changed() {
                acts.push(Box::new(move |m| m.xfader = x));
            }
            ui.label("B");
        });
        slider(ui, "MASTER", m.master, acts, |m, v| m.master = v);
        ui.add(egui::ProgressBar::new(m.master_level.min(1.0)).desired_height(6.0));
        slider(ui, "CUE/MASTER", m.head_mix, acts, |m, v| m.head_mix = v);
        slider(ui, "PHONES", m.head_gain, acts, |m, v| m.head_gain = v);
    });
}

fn peak_max(peaks: &[f32], a: isize, b: isize) -> f32 {
    let a = a.clamp(0, peaks.len() as isize) as usize;
    let b = b.clamp(0, peaks.len() as isize) as usize;
    peaks[a..b.max(a)].iter().copied().fold(0.0, f32::max)
}

fn waveform(ui: &mut egui::Ui, k: &Deck, d: usize, acts: &mut Vec<Act>) {
    let w = ui.available_width();
    let (zoom, p) = ui.allocate_painter(Vec2::new(w, 90.0), Sense::drag());
    let (over, p2) = ui.allocate_painter(Vec2::new(w, 22.0), Sense::click_and_drag());
    let (r, r2) = (zoom.rect, over.rect);
    p.rect_filled(r, 2.0, Color32::from_gray(18));
    p2.rect_filled(r2, 2.0, Color32::from_gray(28));
    let Some(t) = &k.track else { return };
    let col = COLORS[d];
    let sr = t.sr as f64;
    let hop_s = PEAK_HOP as f64 / sr;

    // Zoomed view, scaled by tempo so synced decks show matching grid spacing.
    let span = WINDOW_SECS * k.base_rate().max(0.1);
    let now = k.pos / sr;
    let t_at = |x: f32| now + ((x - r.center().x) / r.width()) as f64 * span;
    let x_at = |s: f64| r.center().x + ((s - now) / span) as f32 * r.width();
    if let (Some(a), Some(b)) = (k.loop_in, k.loop_out) {
        let lr = Rect::from_x_y_ranges(x_at(a / sr)..=x_at(b / sr), r.y_range()).intersect(r);
        p.rect_filled(lr, 0.0, Color32::from_rgba_unmultiplied(80, 200, 80, if k.looping { 60 } else { 20 }));
    }
    let (mid, h) = (r.center().y, r.height() * 0.48);
    for px in 0..r.width() as usize {
        let x = r.left() + px as f32;
        let a = (t_at(x) / hop_s) as isize;
        let b = (t_at(x + 1.0) / hop_s) as isize;
        let pk = peak_max(&t.peaks, a, b.max(a + 1));
        if pk > 0.0 {
            p.line_segment([Pos2::new(x, mid - pk * h), Pos2::new(x, mid + pk * h)], Stroke::new(1.0, col));
        }
    }
    let b0 = t.beat_at(t_at(r.left()) * sr).ceil() as i64;
    let b1 = t.beat_at(t_at(r.right()) * sr).floor() as i64;
    for b in b0..=b1 {
        let x = x_at(t.frame_at(b as f64) / sr);
        // ponytail: bar lines count from the first detected beat; downbeat detection comes later
        let bar = b.rem_euclid(4) == 0;
        let s = Stroke::new(if bar { 2.0 } else { 1.0 }, Color32::from_white_alpha(if bar { 150 } else { 50 }));
        p.line_segment([Pos2::new(x, r.top()), Pos2::new(x, r.bottom())], s);
    }
    let marks = std::iter::once((k.cue, "C".to_string()))
        .chain(k.hotcues.iter().enumerate().filter_map(|(i, h)| h.map(|f| (f, (i + 1).to_string()))));
    for (f, label) in marks {
        let x = x_at(f / sr);
        if r.x_range().contains(x) {
            p.line_segment([Pos2::new(x, r.top()), Pos2::new(x, r.bottom())], Stroke::new(1.5, Color32::YELLOW));
            p.text(Pos2::new(x + 2.0, r.top()), egui::Align2::LEFT_TOP, label, egui::FontId::monospace(11.0), Color32::YELLOW);
        }
    }
    p.line_segment([Pos2::new(r.center().x, r.top()), Pos2::new(r.center().x, r.bottom())], Stroke::new(2.0, Color32::RED));
    if zoom.dragged() {
        let ds = -(zoom.drag_delta().x / r.width()) as f64 * span * sr;
        acts.push(Box::new(move |m| m.decks[d].pos = (m.decks[d].pos + ds).max(0.0)));
    }

    // Overview: whole track, click/drag to seek.
    let n = t.peaks.len() as f32;
    let (mid2, h2) = (r2.center().y, r2.height() * 0.45);
    for px in 0..r2.width() as usize {
        let a = (px as f32 / r2.width() * n) as isize;
        let b = ((px + 1) as f32 / r2.width() * n) as isize;
        let pk = peak_max(&t.peaks, a, b.max(a + 1));
        let x = r2.left() + px as f32;
        p2.line_segment([Pos2::new(x, mid2 - pk * h2), Pos2::new(x, mid2 + pk * h2)], Stroke::new(1.0, col.gamma_multiply(0.6)));
    }
    let len = t.frames.len() as f64;
    let px = r2.left() + (k.pos / len) as f32 * r2.width();
    p2.line_segment([Pos2::new(px, r2.top()), Pos2::new(px, r2.bottom())], Stroke::new(2.0, Color32::RED));
    if over.clicked() || over.dragged() {
        if let Some(pos) = over.interact_pointer_pos() {
            let f = ((pos.x - r2.left()) / r2.width()).clamp(0.0, 1.0) as f64 * (len - 1.0);
            acts.push(Box::new(move |m| m.decks[d].pos = f));
        }
    }
}
