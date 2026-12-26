//! Decoding + BPM / beatgrid detection.
use std::fs::File;
use std::path::Path;

use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

use crate::engine::{Track, PEAK_HOP};
use crate::plan::Meta;

pub fn load(path: &Path) -> Result<Track, String> {
    let (frames, sr) = decode(path)?;
    if frames.len() < sr as usize * 5 {
        return Err("track is shorter than 5 seconds".into());
    }
    let (bpm, first_beat, peaks) = analyze(&frames, sr);
    let key = detect_key(&frames, sr);
    let name = path.file_stem().map_or_else(String::new, |s| s.to_string_lossy().into_owned());
    Ok(Track { name, frames, sr, bpm, first_beat, peaks, key })
}

/// BPM + Camelot key only, for library scanning.
pub fn meta(path: &Path) -> Result<Meta, String> {
    let t = load(path)?;
    Ok(Meta { bpm: t.bpm, key: t.key })
}

const MAJOR: [f64; 12] = [6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88];
const MINOR: [f64; 12] = [6.33, 2.68, 3.52, 5.38, 2.60, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17];

/// Camelot index ((number-1)*2 + major) from a Goertzel chromagram (C3..B6, one window
/// per second) matched against Krumhansl-Kessler key profiles.
fn detect_key(frames: &[[f32; 2]], sr: u32) -> u8 {
    const N: usize = 8192;
    let tau = 2.0 * std::f32::consts::PI;
    let win: Vec<f32> = (0..N).map(|i| 0.5 - 0.5 * (tau * i as f32 / N as f32).cos()).collect();
    let notes: Vec<(usize, f32)> = (48..96)
        .map(|m| (m % 12, 2.0 * (tau * 440.0 * 2f32.powf((m as f32 - 69.0) / 12.0) / sr as f32).cos()))
        .collect();
    let (mut chroma, mut buf) = ([0f64; 12], vec![0f32; N]);
    for start in (0..frames.len().saturating_sub(N)).step_by(sr as usize) {
        for (i, b) in buf.iter_mut().enumerate() {
            let f = frames[start + i];
            *b = 0.5 * (f[0] + f[1]) * win[i];
        }
        for &(pc, c) in &notes {
            let (mut s1, mut s2) = (0f32, 0f32);
            for &x in &buf {
                let s = x + c * s1 - s2;
                s2 = s1;
                s1 = s;
            }
            chroma[pc] += ((s1 * s1 + s2 * s2 - c * s1 * s2).max(0.0) as f64).sqrt();
        }
    }
    let mean = |v: &[f64; 12]| v.iter().sum::<f64>() / 12.0;
    let (cm, mut best) = (mean(&chroma), (f64::MIN, 0u8));
    for root in 0..12 {
        for (major, prof) in [(true, &MAJOR), (false, &MINOR)] {
            let pm = mean(prof);
            let (mut num, mut da, mut db) = (0.0, 0.0, 0.0);
            for i in 0..12 {
                let (a, b) = (chroma[(root + i) % 12] - cm, prof[i] - pm);
                num += a * b;
                da += a * a;
                db += b * b;
            }
            let r = num / (da * db).sqrt().max(1e-12);
            if r > best.0 {
                let rel_major = if major { root } else { (root + 3) % 12 };
                best = (r, ((7 * rel_major + 7) % 12 * 2 + major as usize) as u8);
            }
        }
    }
    best.1
}

// ponytail: whole track decoded to RAM (~45 MB per 4-min song); stream from disk if memory matters
fn decode(path: &Path) -> Result<(Vec<[f32; 2]>, u32), String> {
    let err = |e: Error| format!("{}: {e}", path.display());
    let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let mut format = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        .map_err(err)?;
    let track = format.default_track(TrackType::Audio).ok_or("no audio track")?;
    let id = track.id;
    let Some(CodecParameters::Audio(params)) = &track.codec_params else {
        return Err("no audio codec parameters".into());
    };
    let mut sr = params.sample_rate.unwrap_or(0);
    let mut dec = symphonia::default::get_codecs()
        .make_audio_decoder(params, &AudioDecoderOptions::default())
        .map_err(err)?;
    let (mut out, mut buf) = (Vec::new(), Vec::<f32>::new());
    loop {
        let packet = match format.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) | Err(Error::ResetRequired) => break,
            Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(err(e)),
        };
        if packet.track_id != id {
            continue;
        }
        let decoded = match dec.decode(&packet) {
            Ok(d) => d,
            Err(Error::DecodeError(_)) => continue, // skip a corrupt frame, keep the track
            Err(e) => return Err(err(e)),
        };
        sr = decoded.spec().rate();
        let ch = decoded.spec().channels().count().max(1);
        decoded.copy_to_vec_interleaved(&mut buf);
        out.extend(buf.chunks_exact(ch).map(|f| [f[0], f[ch.min(2) - 1]]));
    }
    if out.is_empty() || sr == 0 {
        return Err(format!("{}: no audio decoded", path.display()));
    }
    Ok((out, sr))
}

/// Returns (bpm, first beat in seconds, waveform peaks per PEAK_HOP frames).
pub fn analyze(frames: &[[f32; 2]], sr: u32) -> (f64, f64, Vec<f32>) {
    // Kick-band energy envelope: reggaeton's dembow kick carries the grid.
    let a = 1.0 - (-2.0 * std::f32::consts::PI * 150.0 / sr as f32).exp();
    let mut lp = 0.0f32;
    let (mut peaks, mut env) = (Vec::new(), Vec::new());
    for chunk in frames.chunks(PEAK_HOP) {
        let (mut pk, mut e) = (0.0f32, 0.0f32);
        for f in chunk {
            let m = 0.5 * (f[0] + f[1]);
            pk = pk.max(m.abs());
            lp += a * (m - lp);
            e += lp * lp;
        }
        peaks.push(pk);
        env.push((e / chunk.len() as f32 + 1e-10).ln());
    }
    let onset: Vec<f64> = std::iter::once(0.0)
        .chain(env.windows(2).map(|w| (w[1] - w[0]).max(0.0) as f64))
        .collect();
    let fps = sr as f64 / PEAK_HOP as f64;
    let (bpm, phase) = find_tempo(&onset, fps);
    (bpm, phase / fps, peaks)
}

/// Tempo candidates from the strongest autocorrelation peaks, each refined by a comb search
/// over the whole track; the comb that lands on the most onsets wins. Folded into 75..150 BPM.
/// Taking only the top autocorrelation peak locks dembow onto its 3-3-2 accents (4/3 tempo).
fn find_tempo(onset: &[f64], fps: f64) -> (f64, f64) {
    let ac = |lag: usize| -> f64 { onset.iter().zip(&onset[lag..]).map(|(a, b)| a * b).sum() };
    let scores: Vec<(f64, f64)> = (0..=240)
        .map(|i| 60.0 + i as f64 * 0.5)
        .filter_map(|bpm| {
            let lag = (fps * 60.0 / bpm).round() as usize;
            (lag < onset.len()).then(|| (bpm, ac(lag)))
        })
        .collect();
    let mut peaks: Vec<(f64, f64)> = scores
        .windows(3)
        .filter(|w| w[1].1 >= w[0].1 && w[1].1 >= w[2].1)
        .map(|w| w[1])
        .collect();
    peaks.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut cands: Vec<f64> = vec![];
    for (bpm, _) in peaks {
        let mut c = bpm;
        while c < 75.0 {
            c *= 2.0;
        }
        while c >= 150.0 {
            c /= 2.0;
        }
        if cands.iter().all(|&x| (x - c).abs() > 1.0) {
            cands.push(c);
        }
        if cands.len() == 5 {
            break;
        }
    }
    if cands.is_empty() {
        cands.push(120.0);
    }
    // ponytail: 5 full-resolution comb searches (~0.3 s per track); coarse-to-fine if loads feel slow
    let mut best = (cands[0], 0.0, f64::MIN);
    for c in cands {
        for i in -150..=150 {
            let bpm = c + i as f64 * 0.01;
            let period = fps * 60.0 / bpm;
            let mut ph = 0.0;
            while ph < period {
                let s = comb(onset, ph, period);
                if s > best.2 {
                    best = (bpm, ph, s);
                }
                ph += 0.25;
            }
        }
    }
    (best.0, best.1)
}

/// Mean onset strength sampled every `period` hops starting at `phase`.
fn comb(onset: &[f64], phase: f64, period: f64) -> f64 {
    let (mut s, mut n, mut x) = (0.0, 0, phase);
    while (x as usize) + 1 < onset.len() {
        let i = x as usize;
        let f = x - i as f64;
        s += onset[i] * (1.0 - f) + onset[i + 1] * f;
        n += 1;
        x += period;
    }
    if n == 0 {
        0.0
    } else {
        s / n as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_bpm_and_first_beat_of_kick_track() {
        let (sr, bpm, first) = (44_100u32, 96.0, 0.3);
        let mut frames = vec![[0.0f32; 2]; sr as usize * 30];
        let mut tb = first;
        while tb < 29.5 {
            let start = (tb * sr as f64) as usize;
            for j in 0..(sr as usize / 12) {
                let t = j as f32 / sr as f32;
                let v = (2.0 * std::f32::consts::PI * 60.0 * t).sin() * (-t * 40.0).exp();
                frames[start + j] = [v, v];
            }
            tb += 60.0 / bpm;
        }
        let (got_bpm, got_first, peaks) = analyze(&frames, sr);
        assert!((got_bpm - bpm).abs() < 0.1, "bpm {got_bpm}");
        let beat = 60.0 / bpm;
        let err = (got_first - first).rem_euclid(beat);
        assert!(err.min(beat - err) < 0.015, "first beat {got_first}");
        assert_eq!(peaks.len(), frames.len().div_ceil(PEAK_HOP));
    }

    /// Dembow: soft kick on every beat, loud 808 on the 3-3-2 accents (0, ¾, 1½ of each 2 beats).
    #[test]
    fn dembow_is_not_read_as_four_thirds_tempo() {
        let (sr, bpm, first) = (44_100u32, 91.0, 0.2);
        let mut frames = vec![[0.0f32; 2]; sr as usize * 40];
        let mut hit = |at: f64, amp: f32| {
            let start = (at * sr as f64) as usize;
            for j in 0..(sr as usize / 10) {
                let t = j as f32 / sr as f32;
                let v = amp * (2.0 * std::f32::consts::PI * 55.0 * t).sin() * (-t * 25.0).exp();
                if let Some(f) = frames.get_mut(start + j) {
                    f[0] += v;
                    f[1] += v;
                }
            }
        };
        let beat = 60.0 / bpm;
        for i in 0..60 {
            let t0 = first + i as f64 * 2.0 * beat;
            hit(t0, 0.4);
            hit(t0 + beat, 0.4);
            for k in [0.0, 0.75, 1.5] {
                hit(t0 + k * beat, 0.6);
            }
        }
        let (got, _, _) = analyze(&frames, sr);
        assert!((got - bpm).abs() < 0.2, "bpm {got}");
    }

    fn chord(hz: &[f32]) -> Vec<[f32; 2]> {
        (0..44_100 * 10)
            .map(|i| {
                let t = i as f32 / 44_100.0;
                let v = hz.iter().map(|f| (2.0 * std::f32::consts::PI * f * t).sin()).sum::<f32>() * 0.2;
                [v, v]
            })
            .collect()
    }

    #[test]
    fn detects_key_of_triads() {
        assert_eq!(crate::plan::camelot(detect_key(&chord(&[261.63, 329.63, 392.0]), 44_100)), "8B"); // C
        assert_eq!(crate::plan::camelot(detect_key(&chord(&[220.0, 261.63, 329.63]), 44_100)), "8A"); // Am
    }
}
