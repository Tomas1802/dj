//! One-button transition. Picks a style from tempo/key distance, waits for the next
//! 16-beat phrase of the playing deck, then rides crossfader + EQ/filter on the audio thread.
use crate::engine::Mixer;
use crate::plan::{camelot, key_dist, tempo_diff};

const PHRASE: f64 = 16.0;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Style {
    /// Synced blend, lows swapped on the middle downbeat.
    BassSwap,
    /// Tempos too far apart to sync: sweep a high-pass out, drop the new track.
    FilterCut,
}

#[derive(Clone, Copy, Debug)]
pub struct AutoMix {
    pub from: usize,
    pub style: Style,
    /// Outgoing-deck beat where the transition starts.
    pub start: f64,
    pub beats: f64,
    started: bool,
    /// Outgoing low, incoming low, outgoing filter: restored afterwards.
    saved: [f32; 3],
}

impl AutoMix {
    /// 0..1 through the transition, negative while waiting for the phrase.
    pub fn progress(&self, m: &Mixer) -> f64 {
        let k = &m.decks[self.from];
        k.track.as_ref().map_or(1.0, |t| (t.beat_at(k.pos) - self.start) / self.beats)
    }
}

/// The plan the button would apply now, plus a one-line reason.
pub fn suggest(m: &Mixer) -> Option<(AutoMix, String)> {
    let from = match (m.decks[0].playing, m.decks[1].playing) {
        (true, false) => 0,
        (false, true) => 1,
        _ => return None,
    };
    let (out, inc) = (&m.decks[from], &m.decks[1 - from]);
    let (ot, it) = (out.track.as_ref()?, inc.track.as_ref()?);
    let diff = tempo_diff(ot.bpm * out.base_rate(), it.bpm);
    let kd = key_dist(ot.key, it.key);
    let (style, beats) = match (diff <= 0.08, kd <= 1) {
        (true, true) => (Style::BassSwap, 32.0),
        (true, false) => (Style::BassSwap, 16.0), // keys clash: keep the overlap short
        (false, _) => (Style::FilterCut, 8.0),
    };
    let now = ot.beat_at(out.pos);
    let end = ot.beat_at(ot.frames.len() as f64);
    let mut start = ((now + 2.0) / PHRASE).ceil() * PHRASE;
    if start + beats > end {
        start = (now + 1.0).ceil(); // track ending: go on the next beat
    }
    let a = AutoMix {
        from,
        style,
        start,
        beats,
        started: false,
        saved: [out.eq[0], inc.eq[0], out.filter],
    };
    let how = match style {
        Style::BassSwap => format!("Bass swap over {beats} beats"),
        Style::FilterCut => "Filter-out + drop (tempos too far to sync)".into(),
    };
    let fit = if kd <= 1 { "✓" } else { "✗ clash" };
    let why = format!(
        "{how} · tempo {:.1}% · key {}→{} {fit}",
        diff * 100.0,
        camelot(ot.key),
        camelot(it.key)
    );
    Some((a, why))
}

/// Button: start the suggested mix, or cancel a running one.
pub fn toggle(m: &mut Mixer) {
    if let Some(a) = m.auto.take() {
        restore(m, &a);
        return;
    }
    let Some((a, _)) = suggest(m) else { return };
    let (f, t) = (a.from, 1 - a.from);
    m.decks[t].pos = m.decks[t].cue;
    if a.style == Style::BassSwap {
        m.decks[f].sync = false; // keeps its rate_lock, so no tempo jump
        m.decks[t].sync = true;
    }
    m.auto = Some(a);
}

fn restore(m: &mut Mixer, a: &AutoMix) {
    let (f, t) = (a.from, 1 - a.from);
    m.decks[f].eq[0] = a.saved[0];
    m.decks[t].eq[0] = a.saved[1];
    m.decks[f].filter = a.saved[2];
}

/// Called once per audio block.
pub fn tick(m: &mut Mixer) {
    let Some(mut a) = m.auto else { return };
    let (f, t) = (a.from, 1 - a.from);
    let (out_x, in_x) = (f as f32, t as f32);
    let mut p = a.progress(m);
    if !m.decks[f].playing {
        if !a.started {
            m.auto = None; // user stopped the outgoing deck: cancel
            return;
        }
        p = 1.0; // outgoing track ran out: finish now
    }
    if p < 0.0 {
        return;
    }
    if !a.started {
        a.started = true;
        if a.style == Style::BassSwap {
            m.decks[t].eq[0] = 0.0;
            m.decks[t].pos = m.decks[t].cue;
            m.decks[t].playing = true;
            m.align(t);
        }
    }
    if p >= 1.0 {
        restore(m, &a);
        m.decks[t].playing = true;
        m.decks[f].playing = false;
        m.xfader = in_x;
        m.auto = None;
        return;
    }
    let p = p as f32;
    match a.style {
        Style::BassSwap => {
            // Additive crossfader: both full at the centre, which p = 0.5 reaches.
            m.xfader = out_x + (in_x - out_x) * p;
            let swapped = p >= 0.5;
            m.decks[f].eq[0] = if swapped { 0.0 } else { a.saved[0] };
            m.decks[t].eq[0] = if swapped { a.saved[1] } else { 0.0 };
        }
        Style::FilterCut => m.decks[f].filter = a.saved[2] + (0.9 - a.saved[2]) * p,
    }
    m.auto = Some(a);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::silent;

    fn mix(bpm_in: f64) -> Mixer {
        let mut m = Mixer::new(44_100, 2);
        m.load(0, silent(95.0, 0.0, 120));
        m.load(1, silent(bpm_in, 0.1, 120));
        m.decks[0].pos = 44_100.0 * 10.0;
        m.xfader = 0.0;
        m.play(0);
        m
    }

    #[test]
    fn bass_swap_runs_to_completion() {
        let mut m = mix(97.0);
        toggle(&mut m);
        let a = m.auto.expect("plan");
        assert_eq!(a.style, Style::BassSwap);
        assert_eq!(a.start % PHRASE, 0.0);
        let mut buf = vec![0.0; 2 * 512];
        let mut saw_overlap = false;
        for _ in 0..20_000 {
            m.render(&mut buf);
            saw_overlap |= m.decks[0].playing && m.decks[1].playing;
            if m.auto.is_none() {
                break;
            }
        }
        assert!(m.auto.is_none() && saw_overlap);
        assert!(m.decks[1].playing && !m.decks[0].playing);
        assert_eq!(m.xfader, 1.0);
        assert_eq!((m.decks[0].eq[0], m.decks[1].eq[0]), (0.5, 0.5));
        assert!((m.decks[1].bpm() - 95.0).abs() < 1e-6, "incoming stays synced");
    }

    #[test]
    fn far_tempo_uses_filter_cut() {
        let m = mix(125.0);
        assert_eq!(suggest(&m).unwrap().0.style, Style::FilterCut);
    }
}
