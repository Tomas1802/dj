//! Harmonic/tempo distance between tracks and the smoothest route to a target song.
use crate::engine::fold_ratio;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Meta {
    pub bpm: f64,
    /// Camelot index: (number - 1) * 2 + (1 if major).
    pub key: u8,
}

pub fn camelot(k: u8) -> String {
    format!("{}{}", k / 2 + 1, if k % 2 == 1 { 'B' } else { 'A' })
}

/// Steps on the Camelot wheel: 0 = same key, 1 = neighbour or relative major/minor.
pub fn key_dist(a: u8, b: u8) -> u8 {
    let d = (a / 2 + 12 - b / 2) % 12;
    d.min(12 - d) + (a % 2 != b % 2) as u8
}

/// Tempo change needed to beat-match, as a fraction (0.02 = 2 %).
pub fn tempo_diff(from_bpm: f64, to_bpm: f64) -> f64 {
    (fold_ratio(from_bpm / to_bpm) - 1.0).abs()
}

/// Cost of mixing a → b. Squared tempo term so several small steps beat one big jump.
fn step_cost(a: Meta, b: Meta) -> f64 {
    const KEY: [f64; 8] = [0.0, 0.3, 2.0, 4.0, 6.0, 8.0, 10.0, 12.0];
    let t = tempo_diff(a.bpm, b.bpm) * 100.0 / 3.0;
    t * t + KEY[key_dist(a.key, b.key) as usize] + 0.2
}

/// Dijkstra over all analysed tracks except `skip` (already played), from → to inclusive.
// ponytail: O(n²) dense Dijkstra, fine for a few thousand tracks
pub fn route(meta: &[Option<Meta>], from: usize, to: usize, skip: impl Fn(usize) -> bool) -> Option<Vec<usize>> {
    let n = meta.len();
    let usable = |i: usize| meta[i].is_some() && (i == from || i == to || !skip(i));
    if from >= n || to >= n || !usable(from) || !usable(to) {
        return None;
    }
    let (mut dist, mut prev, mut done) = (vec![f64::INFINITY; n], vec![usize::MAX; n], vec![false; n]);
    dist[from] = 0.0;
    loop {
        let u = (0..n).filter(|&i| !done[i] && dist[i].is_finite()).min_by(|&a, &b| dist[a].total_cmp(&dist[b]))?;
        if u == to {
            break;
        }
        done[u] = true;
        for v in (0..n).filter(|&v| !done[v] && usable(v)) {
            let c = dist[u] + step_cost(meta[u]?, meta[v]?);
            if c < dist[v] {
                dist[v] = c;
                prev[v] = u;
            }
        }
    }
    let mut path = vec![to];
    while *path.last()? != from {
        path.push(prev[*path.last()?]);
    }
    path.reverse();
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camelot_distances() {
        assert_eq!(camelot(14), "8A");
        assert_eq!(key_dist(14, 15), 1); // 8A ↔ 8B
        assert_eq!(key_dist(0, 22), 1); // 1A ↔ 12A wraps
        assert_eq!(key_dist(14, 20), 3);
        assert!(tempo_diff(95.0, 190.0) < 1e-9); // double time
    }

    #[test]
    fn route_takes_small_steps_and_skips_played() {
        let m = |bpm, key| Some(Meta { bpm, key });
        let lib = [m(95.0, 14), m(96.0, 16), m(97.0, 18), m(98.0, 20), m(140.0, 4)];
        assert_eq!(route(&lib, 0, 3, |_| false), Some(vec![0, 1, 2, 3]));
        assert_eq!(route(&lib, 0, 3, |i| i == 1), Some(vec![0, 2, 3]));
    }
}
