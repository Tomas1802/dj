//! Audio engine: two decks, 3-band kill EQ, filter, crossfader, headphone cue.
use std::f32::consts::PI;
use std::sync::Arc;

/// Frames per waveform peak / analysis hop.
pub const PEAK_HOP: usize = 256;

pub struct Track {
    pub name: String,
    pub frames: Vec<[f32; 2]>,
    pub sr: u32,
    pub bpm: f64,
    /// Seconds from track start to the first detected beat.
    pub first_beat: f64,
    pub peaks: Vec<f32>,
    /// Camelot index, see `plan::camelot`.
    pub key: u8,
}

impl Track {
    pub fn beat_len(&self) -> f64 {
        60.0 / self.bpm
    }
    pub fn beat_at(&self, frame: f64) -> f64 {
        (frame / self.sr as f64 - self.first_beat) / self.beat_len()
    }
    pub fn frame_at(&self, beat: f64) -> f64 {
        (self.first_beat + beat * self.beat_len()) * self.sr as f64
    }
    fn snap(&self, frame: f64) -> f64 {
        self.frame_at(self.beat_at(frame).round()).max(0.0)
    }
}

#[derive(Clone, Copy)]
struct Biquad {
    b: [f32; 3],
    a: [f32; 2],
    z: [[f32; 2]; 2],
}

impl Biquad {
    fn new(highpass: bool, f: f32, sr: f32, q: f32) -> Self {
        let w = 2.0 * PI * f.min(sr * 0.45) / sr;
        let (s, c) = w.sin_cos();
        let alpha = s / (2.0 * q);
        let a0 = 1.0 + alpha;
        let b = if highpass {
            [(1.0 + c) / 2.0, -(1.0 + c), (1.0 + c) / 2.0]
        } else {
            [(1.0 - c) / 2.0, 1.0 - c, (1.0 - c) / 2.0]
        };
        Self {
            b: b.map(|x| x / a0),
            a: [-2.0 * c / a0, (1.0 - alpha) / a0],
            z: [[0.0; 2]; 2],
        }
    }

    fn run(&mut self, ch: usize, x: f32) -> f32 {
        let z = &mut self.z[ch];
        let y = self.b[0] * x + z[0];
        z[0] = self.b[1] * x - self.a[0] * y + z[1];
        z[1] = self.b[2] * x - self.a[1] * y;
        y
    }
}

/// Fold a tempo ratio into 0.75..1.5 so half/double-time tracks still lock beat-to-beat.
pub fn fold_ratio(mut r: f64) -> f64 {
    while r > 1.5 {
        r /= 2.0;
    }
    while r < 0.75 {
        r *= 2.0;
    }
    r
}

/// Knob 0..1 → gain. 0 = kill, 0.5 = unity, 1 = +6 dB.
fn eq_gain(k: f32) -> f32 {
    if k <= 0.5 {
        (k * 2.0).powi(2)
    } else {
        1.0 + (k - 0.5) * 2.0
    }
}

/// One-knob filter: left = low-pass sweep, right = high-pass sweep, centre = off.
fn filter_for(k: f32, sr: f32) -> Option<Biquad> {
    let d = k - 0.5;
    if d.abs() < 0.02 {
        None
    } else if d < 0.0 {
        Some(Biquad::new(false, 20_000.0 * (50.0f32 / 20_000.0).powf(-d * 2.0), sr, 1.0))
    } else {
        Some(Biquad::new(true, 20.0 * (10_000.0f32 / 20.0).powf(d * 2.0), sr, 1.0))
    }
}

#[derive(Clone)]
pub struct Deck {
    pub track: Option<Arc<Track>>,
    /// Playhead in source frames.
    pub pos: f64,
    pub playing: bool,
    /// Pitch fader, -1..1.
    pub pitch: f64,
    /// Pitch fader range (0.08 = ±8 %).
    pub range: f64,
    /// Rate set by sync; survives sync-off until the pitch fader moves (no tempo jump).
    pub rate_lock: Option<f64>,
    pub bend: f64,
    pub jog: f64,
    /// Pending wheel movement in seconds, consumed by the audio thread.
    pub scratch: f64,
    pub touching: bool,
    pub scratch_mode: bool,
    pub volume: f32,
    /// Low, mid, high knobs 0..1.
    pub eq: [f32; 3],
    pub filter: f32,
    pub pfl: bool,
    pub sync: bool,
    pub cue: f64,
    pub cue_preview: bool,
    pub hotcues: [Option<f64>; 4],
    pub loop_in: Option<f64>,
    pub loop_out: Option<f64>,
    pub looping: bool,
    pub level: f32,
    step: f64,
    gains: [f32; 3],
    lp: Biquad,
    hp: Biquad,
    flt: Option<Biquad>,
    flt_knob: f32,
    sr: f32,
}

impl Deck {
    fn new(sr: u32) -> Self {
        let sr = sr as f32;
        Self {
            track: None,
            pos: 0.0,
            playing: false,
            pitch: 0.0,
            range: 0.08,
            rate_lock: None,
            bend: 0.0,
            jog: 0.0,
            scratch: 0.0,
            touching: false,
            scratch_mode: true,
            volume: 1.0,
            eq: [0.5; 3],
            filter: 0.5,
            pfl: false,
            sync: false,
            cue: 0.0,
            cue_preview: false,
            hotcues: [None; 4],
            loop_in: None,
            loop_out: None,
            looping: false,
            level: 0.0,
            step: 0.0,
            gains: [1.0; 3],
            // Same crossover points as Mixxx's default kill EQ.
            lp: Biquad::new(false, 246.0, sr, std::f32::consts::FRAC_1_SQRT_2),
            hp: Biquad::new(true, 2484.0, sr, std::f32::consts::FRAC_1_SQRT_2),
            flt: None,
            flt_knob: 0.5,
            sr,
        }
    }

    pub fn base_rate(&self) -> f64 {
        self.rate_lock.unwrap_or(1.0 + self.pitch * self.range)
    }

    pub fn bpm(&self) -> f64 {
        self.track.as_ref().map_or(0.0, |t| t.bpm * self.base_rate())
    }

    fn prepare(&mut self, n: usize, out_sr: u32) {
        self.jog *= 0.9;
        self.level *= 0.85;
        self.step = 0.0;
        self.gains = self.eq.map(eq_gain);
        if (self.filter - self.flt_knob).abs() > 1e-4 {
            self.flt_knob = self.filter;
            let old = self.flt;
            self.flt = filter_for(self.filter, self.sr).map(|mut f| {
                if let Some(o) = old {
                    f.z = o.z;
                }
                f
            });
        }
        let Some(t) = &self.track else { return };
        let src = t.sr as f64;
        if self.playing && !(self.touching && self.scratch_mode) {
            self.step = (self.base_rate() + self.bend + self.jog) * src / out_sr as f64;
        }
        // ponytail: per-block smoothing of wheel ticks, so feel depends on buffer size; fine at ~10 ms
        let mv = self.scratch * 0.3;
        self.scratch -= mv;
        if self.scratch.abs() < 1e-5 {
            self.scratch = 0.0;
        }
        self.step += mv * src / n.max(1) as f64;
    }

    fn next(&mut self) -> [f32; 2] {
        if self.step == 0.0 {
            return [0.0; 2];
        }
        let (mut x, last) = match &self.track {
            Some(t) => {
                let i = self.pos as usize;
                let fr = (self.pos - i as f64) as f32;
                let a = t.frames[i];
                let b = t.frames[(i + 1).min(t.frames.len() - 1)];
                ([a[0] + (b[0] - a[0]) * fr, a[1] + (b[1] - a[1]) * fr], (t.frames.len() - 1) as f64)
            }
            None => return [0.0; 2],
        };
        self.pos += self.step;
        if let (true, Some(a), Some(b)) = (self.looping, self.loop_in, self.loop_out) {
            if self.pos >= b {
                self.pos = a + (self.pos - b);
            }
        }
        if self.pos < 0.0 {
            self.pos = 0.0;
        }
        if self.pos >= last {
            self.pos = last;
            self.playing = false;
        }
        let g = self.gains;
        for (c, s) in x.iter_mut().enumerate() {
            let low = self.lp.run(c, *s);
            let high = self.hp.run(c, *s);
            let mut y = g[0] * low + g[1] * (*s - low - high) + g[2] * high;
            if let Some(f) = &mut self.flt {
                y = f.run(c, y);
            }
            *s = y;
        }
        x
    }
}

#[derive(Clone)]
pub struct Mixer {
    pub decks: [Deck; 2],
    /// 0 = deck A, 1 = deck B.
    pub xfader: f32,
    pub master: f32,
    /// 0 = cue only, 1 = master only.
    pub head_mix: f32,
    pub head_gain: f32,
    pub sr: u32,
    pub channels: usize,
    pub master_level: f32,
    pub auto: Option<crate::automix::AutoMix>,
}

impl Mixer {
    pub fn new(sr: u32, channels: usize) -> Self {
        Self {
            decks: [Deck::new(sr), Deck::new(sr)],
            xfader: 0.5,
            master: 0.5,
            head_mix: 0.5,
            head_gain: 0.5,
            sr,
            channels,
            master_level: 0.0,
            auto: None,
        }
    }

    /// Fill an interleaved output buffer. Outputs 1-2 = master, 3-4 = headphones.
    pub fn render(&mut self, out: &mut [f32]) {
        let ch = self.channels.max(1);
        let n = out.len() / ch;
        crate::automix::tick(self);
        self.follow_sync();
        for d in &mut self.decks {
            d.prepare(n, self.sr);
        }
        self.master_level *= 0.85;
        // Additive curve: both decks at full volume in the centre, like a club mixer.
        let ga = (2.0 * (1.0 - self.xfader)).min(1.0);
        let gb = (2.0 * self.xfader).min(1.0);
        let (mg, hg, hm) = (self.master * 2.0, self.head_gain * 2.0, self.head_mix);
        let vol = [self.decks[0].volume.powi(2), self.decks[1].volume.powi(2)];
        let pfl = [self.decks[0].pfl as u8 as f32, self.decks[1].pfl as u8 as f32];
        for f in out.chunks_mut(ch) {
            let a = self.decks[0].next();
            let b = self.decks[1].next();
            // Post-crossfader, so a deck faded out on the crossfader reads as silent.
            self.decks[0].level = self.decks[0].level.max(a[0].abs() * vol[0] * ga);
            self.decks[1].level = self.decks[1].level.max(b[0].abs() * vol[1] * gb);
            for c in 0..2 {
                let m = (a[c] * vol[0] * ga + b[c] * vol[1] * gb) * mg;
                let cue = a[c] * pfl[0] + b[c] * pfl[1];
                self.master_level = self.master_level.max(m.abs());
                if let Some(s) = f.get_mut(c) {
                    *s = m.clamp(-1.0, 1.0);
                }
                if let Some(s) = f.get_mut(c + 2) {
                    *s = ((cue * (1.0 - hm) + m * hm) * hg).clamp(-1.0, 1.0);
                }
            }
            for s in f.iter_mut().skip(4) {
                *s = 0.0;
            }
        }
    }

    fn follow_sync(&mut self) {
        for d in 0..2 {
            if self.decks[d].sync && self.decks[1 - d].playing {
                if let Some(r) = self.sync_rate(d) {
                    self.decks[d].rate_lock = Some(r);
                }
            }
        }
    }

    fn sync_rate(&self, d: usize) -> Option<f64> {
        let (me, other) = (&self.decks[d], &self.decks[1 - d]);
        let (t, ot) = (me.track.as_ref()?, other.track.as_ref()?);
        let r = ot.bpm * other.base_rate() / t.bpm;
        (r.is_finite() && r > 0.0).then(|| fold_ratio(r))
    }

    /// Move deck `d` the shortest distance that puts its beats on the other deck's beats.
    pub(crate) fn align(&mut self, d: usize) {
        let (Some(t), Some(ot)) = (self.decks[d].track.clone(), self.decks[1 - d].track.clone()) else {
            return;
        };
        let phase = ot.beat_at(self.decks[1 - d].pos).rem_euclid(1.0);
        let b = t.beat_at(self.decks[d].pos);
        self.decks[d].pos = t.frame_at((b - phase).round() + phase).max(0.0);
    }

    pub fn load(&mut self, d: usize, track: Arc<Track>) {
        let k = &mut self.decks[d];
        k.cue = track.frame_at(0.0).max(0.0);
        k.pos = k.cue;
        k.playing = false;
        k.cue_preview = false;
        k.hotcues = [None; 4];
        k.loop_in = None;
        k.loop_out = None;
        k.looping = false;
        if !k.sync {
            k.rate_lock = None;
        }
        k.track = Some(track);
    }

    pub fn play(&mut self, d: usize) {
        let k = &mut self.decks[d];
        if k.track.is_none() {
            return;
        }
        if k.cue_preview {
            k.cue_preview = false;
            return;
        }
        k.playing = !k.playing;
        if k.playing && k.sync {
            self.align(d);
        }
    }

    /// CDJ-style cue: stop and return while playing, preview while held, set when parked elsewhere.
    pub fn cue(&mut self, d: usize, down: bool) {
        let k = &mut self.decks[d];
        if k.track.is_none() {
            return;
        }
        if down {
            if k.playing {
                k.playing = false;
                k.pos = k.cue;
            } else if (k.pos - k.cue).abs() < 1.0 {
                k.playing = true;
                k.cue_preview = true;
            } else {
                k.cue = k.pos;
            }
        } else if k.cue_preview {
            k.cue_preview = false;
            k.playing = false;
            k.pos = k.cue;
        }
    }

    pub fn toggle_sync(&mut self, d: usize) {
        self.decks[d].sync = !self.decks[d].sync;
        if self.decks[d].sync {
            if let Some(r) = self.sync_rate(d) {
                self.decks[d].rate_lock = Some(r);
            }
            self.align(d);
        }
    }

    pub fn set_pitch(&mut self, d: usize, v: f64) {
        let k = &mut self.decks[d];
        k.pitch = v.clamp(-1.0, 1.0);
        if !k.sync {
            k.rate_lock = None;
        }
    }

    pub fn hotcue(&mut self, d: usize, i: usize, clear: bool) {
        let k = &mut self.decks[d];
        if k.track.is_none() {
            return;
        }
        match (clear, k.hotcues[i]) {
            (true, _) => k.hotcues[i] = None,
            (false, Some(p)) => k.pos = p,
            (false, None) => k.hotcues[i] = Some(k.pos),
        }
    }

    pub fn beat_loop(&mut self, d: usize, beats: f64) {
        let k = &mut self.decks[d];
        let Some(t) = k.track.clone() else { return };
        let len = beats * t.beat_len() * t.sr as f64;
        if let (true, Some(a), Some(b)) = (k.looping, k.loop_in, k.loop_out) {
            if ((b - a) - len).abs() < 1.0 {
                k.looping = false;
                return;
            }
        }
        let start = match (k.looping, k.loop_in) {
            (true, Some(a)) => a,
            _ => t.frame_at(t.beat_at(k.pos).floor()).max(0.0),
        };
        k.loop_in = Some(start);
        k.loop_out = Some(start + len);
        k.looping = true;
    }

    pub fn loop_in(&mut self, d: usize) {
        let k = &mut self.decks[d];
        let Some(t) = &k.track else { return };
        k.loop_in = Some(t.snap(k.pos));
        k.loop_out = None;
        k.looping = false;
    }

    pub fn loop_out(&mut self, d: usize) {
        let k = &mut self.decks[d];
        let (Some(t), Some(a)) = (&k.track, k.loop_in) else { return };
        let b = t.snap(k.pos);
        if b > a {
            k.loop_out = Some(b);
            k.looping = true;
        }
    }

    pub fn reloop(&mut self, d: usize) {
        let k = &mut self.decks[d];
        if k.looping {
            k.looping = false;
        } else if let (Some(a), Some(b)) = (k.loop_in, k.loop_out) {
            k.looping = true;
            if k.pos > b {
                k.pos = a;
            }
        }
    }

    pub fn loop_scale(&mut self, d: usize, factor: f64) {
        let k = &mut self.decks[d];
        if let (Some(a), Some(b)) = (k.loop_in, k.loop_out) {
            k.loop_out = Some(a + (b - a) * factor);
        }
    }
}

#[cfg(test)]
pub fn silent(bpm: f64, first_beat: f64, secs: usize) -> Arc<Track> {
    Arc::new(Track {
        name: String::new(),
        frames: vec![[0.0; 2]; 44_100 * secs],
        sr: 44_100,
        bpm,
        first_beat,
        peaks: vec![],
        key: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(bpm: f64, first_beat: f64) -> Arc<Track> {
        silent(bpm, first_beat, 30)
    }

    fn phase(m: &Mixer, d: usize) -> f64 {
        let k = &m.decks[d];
        k.track.as_ref().unwrap().beat_at(k.pos).rem_euclid(1.0)
    }

    #[test]
    fn sync_locks_tempo_and_phase() {
        let mut m = Mixer::new(48_000, 2);
        m.load(0, track(100.0, 0.1));
        m.load(1, track(95.0, 0.25));
        m.decks[0].pos = 44_100.0 * 5.3;
        m.play(0);
        m.decks[1].pos = 44_100.0 * 7.0;
        m.toggle_sync(1);
        assert!((m.decks[1].bpm() - 100.0).abs() < 1e-9);
        assert!((phase(&m, 0) - phase(&m, 1)).abs() < 1e-6);
        m.play(1);
        let mut buf = vec![0.0; 2 * 4096];
        m.render(&mut buf);
        let diff = (phase(&m, 0) - phase(&m, 1)).abs();
        assert!(diff.min(1.0 - diff) < 1e-4, "phase drift {diff}");
    }

    #[test]
    fn eq_at_unity_is_transparent() {
        let mut d = Deck::new(44_100);
        let input: Vec<[f32; 2]> = (0..2000).map(|i| [(i as f32 * 0.37).sin(), 0.0]).collect();
        d.track = Some(Arc::new(Track {
            name: String::new(),
            frames: input.clone(),
            sr: 44_100,
            bpm: 120.0,
            first_beat: 0.0,
            peaks: vec![],
            key: 0,
        }));
        d.playing = true;
        d.prepare(1000, 44_100);
        for f in input.iter().take(1000) {
            assert!((d.next()[0] - f[0]).abs() < 1e-4);
        }
    }
}
