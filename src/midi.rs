//! Numark Mixtrack (Pro) 3 mapping, ported from Mixxx's
//! `Numark-Mixtrack-3.midi.xml` + `Numark-Mixtrack-3-scripts.js` (GPL-2.0+).
use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use midir::{MidiInput, MidiInputConnection, MidiOutput, MidiOutputConnection};

use crate::engine::Mixer;

// ponytail: one hard-coded controller; parse Mixxx XML mappings when a second controller shows up
const PORT_MATCH: &str = "mixtrack";
/// Seconds of audio per jog tick: Mixxx uses 1200 ticks/rev at 33⅓ rpm.
const SECS_PER_TICK: f64 = 1.8 / 1200.0;
const BEND: f64 = 0.03;

pub enum UiCmd {
    Browse(i32),
    Load(usize),
}

pub struct Controller {
    pub name: String,
    _input: MidiInputConnection<()>,
    output: Option<MidiOutputConnection>,
    leds: HashMap<(u8, u8), u8>,
}

#[derive(Default)]
struct State {
    shift: [bool; 2],
    pitch_hi: [u8; 2],
}

fn find_port<T: midir::MidiIO>(io: &T) -> Option<T::Port> {
    io.ports()
        .into_iter()
        .find(|p| io.port_name(p).is_ok_and(|n| n.to_lowercase().contains(PORT_MATCH)))
}

pub fn connect(mixer: Arc<Mutex<Mixer>>, tx: Sender<UiCmd>) -> Result<Controller, String> {
    let input = MidiInput::new("dj-in").map_err(|e| e.to_string())?;
    let Some(port) = find_port(&input) else {
        let names: Vec<String> = input.ports().iter().filter_map(|p| input.port_name(p).ok()).collect();
        let list = if names.is_empty() { "none".to_string() } else { names.join(", ") };
        return Err(format!("Mixtrack not found (MIDI inputs: {list})"));
    };
    let name = input.port_name(&port).unwrap_or_default();
    let mut st = State::default();
    let conn = input
        .connect(
            &port,
            "dj",
            move |_, msg, _| {
                if let Ok(mut m) = mixer.lock() {
                    handle(msg, &mut m, &mut st, &tx);
                }
            },
            (),
        )
        .map_err(|e| e.to_string())?;
    let output = MidiOutput::new("dj-out")
        .ok()
        .and_then(|o| find_port(&o).and_then(|p| o.connect(&p, "dj").ok()));
    let mut c = Controller { name, _input: conn, output, leds: HashMap::new() };
    // Mixxx: "all on" is the only way the pad-mode LEDs light up; update_leds then sets each one.
    c.send(0x90, 0x75, 0x7F);
    Ok(c)
}

fn handle(msg: &[u8], m: &mut Mixer, st: &mut State, tx: &Sender<UiCmd>) {
    let &[status, d1, d2] = msg else { return };
    let kind = status & 0xF0;
    let ch = (status & 0x0F) as usize;
    let v = if kind == 0x80 { 0 } else { d2 };
    let knob = v as f32 / 127.0;
    let down = v > 0;
    match (kind, ch) {
        (0x80 | 0x90, 0) => match d1 {
            0x0E | 0x0F if down => {
                let k = &mut m.decks[(d1 - 0x0E) as usize];
                k.pfl = !k.pfl;
            }
            0x10 | 0x11 if down => {
                let _ = tx.send(UiCmd::Load((d1 - 0x10) as usize));
            }
            _ => {}
        },
        (0x80 | 0x90, 1 | 2) => button(m, st, ch - 1, d1, down),
        (0xB0, 0) => match d1 {
            0x07 => m.xfader = knob,
            0x08 => m.head_gain = knob,
            0x09 => m.head_mix = knob,
            0x0A => m.master = knob,
            0x17 => {
                let _ = tx.send(UiCmd::Browse(relative(v) as i32));
            }
            _ => {}
        },
        (0xB0, 1 | 2) => {
            let d = ch - 1;
            match d1 {
                0x01 => m.decks[d].eq[2] = knob,
                0x02 => m.decks[d].eq[1] = knob,
                0x03 => m.decks[d].eq[0] = knob,
                0x04 => m.decks[d].filter = knob,
                0x05 => m.decks[d].volume = knob,
                0x11 => wheel(m, d, relative(v)),
                0x18 => st.pitch_hi[d] = v,
                // 14-bit fader, Technics direction (down = faster), exactly as Mixxx computes it.
                0x38 => {
                    let raw = st.pitch_hi[d] as f64 * 128.0 + v as f64;
                    m.set_pitch(d, (8192.0 - raw) / 8192.0);
                }
                _ => {}
            }
        }
        _ => {}
    }
}

fn relative(v: u8) -> f64 {
    if v > 63 {
        v as f64 - 128.0
    } else {
        v as f64
    }
}

fn button(m: &mut Mixer, st: &mut State, d: usize, note: u8, down: bool) {
    let shift = st.shift[d];
    match note {
        0x01 if down => m.play(d),
        0x02 if down => m.toggle_sync(d),
        0x03 => m.cue(d, down),
        0x04 => m.decks[d].bend = if down { -BEND } else { 0.0 },
        0x05 => m.decks[d].bend = if down { BEND } else { 0.0 },
        0x06 if down => m.decks[d].scratch_mode = !m.decks[d].scratch_mode,
        0x0B => st.shift[d] = down,
        0x0C => m.decks[d].touching = down,
        0x13 if down => m.loop_in(d),
        0x14 if down => m.loop_out(d),
        0x15 if down => m.reloop(d),
        0x16 if down => m.loop_scale(d, if shift { 2.0 } else { 0.5 }),
        0x17..=0x1A if down => m.beat_loop(d, [2.0, 4.0, 8.0, 16.0][(note - 0x17) as usize]),
        0x1B..=0x1E if down => m.hotcue(d, (note - 0x1B) as usize, shift),
        _ => {}
    }
}

fn wheel(m: &mut Mixer, d: usize, ticks: f64) {
    let k = &mut m.decks[d];
    if !k.playing || (k.touching && k.scratch_mode) {
        k.scratch += ticks * SECS_PER_TICK;
    } else {
        // Mixxx's gamma curve for pitch-bend nudging, scaled to a ±7.5 % max bend.
        k.jog = ticks.signum() * 0.075 * (ticks.abs() / (13.0 * 0.8)).sqrt();
    }
}

impl Controller {
    fn send(&mut self, status: u8, note: u8, v: u8) {
        if let Some(o) = &mut self.output {
            let _ = o.send(&[status, note, v]);
        }
    }

    /// Push LED state; only changed LEDs are sent.
    pub fn update_leds(&mut self, m: &Mixer) {
        let on = |b: bool| if b { 0x7F } else { 0 };
        let mut want = Vec::with_capacity(64);
        for (d, k) in m.decks.iter().enumerate() {
            let s = 0x91 + d as u8;
            want.extend([
                (s, 0x01, on(k.playing)),
                (s, 0x02, on(k.sync)),
                (s, 0x03, on(k.track.is_some() && !k.playing)),
                (s, 0x06, on(k.scratch_mode)),
                (s, 0x13, on(k.loop_in.is_some())),
                (s, 0x14, on(k.loop_out.is_some())),
                (s, 0x15, on(k.looping)),
                (s, 0x16, 0),
                (0x90, 0x0E + d as u8, on(k.pfl)),
            ]);
            for i in 0..4u8 {
                want.push((s, 0x1B + i, on(k.hotcues[i as usize].is_some())));
                want.push((s, 0x17 + i, 0));
                want.push((s, 0x20 + i, 0));
            }
            want.extend([0x07, 0x08, 0x09, 0x0A].map(|n| (s, n, 0)));
        }
        for (s, n, v) in want {
            if self.leds.get(&(s, n)) != Some(&v) {
                self.send(s, n, v);
                self.leds.insert((s, n), v);
            }
        }
    }
}
