//! Polyrhythms: a second layer of beats running against the beat, such as
//! the cymbals in threes over a bass in twos.
//!
//! Both layers share a fast pulse. If the beat is one layer, the other's
//! period is a ratio of it: 3/2 or 2/3 of a beat for three against two, 3/4
//! or 4/3 for four against three. A layer shows as extra repetition in the
//! onset envelope at the multiples of its period, over the pulse positions
//! that belong to neither layer. Three against two and four against three
//! predict some of the same lags (a 3/4 layer also repeats at 3/2), so each
//! finer layer is tested only on the lags the coarser one doesn't predict,
//! and first. Five-based ratios aren't tried: a 5/4 or 7/4 meter's accents
//! look like them.

/// One cycle of a polyrhythm: `beats` of the beat against `against` of the
/// other layer, both starting together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Poly {
    pub beats: u8,
    pub against: u8,
}

impl Poly {
    /// "3:2": beats, then the other layer, per cycle.
    pub fn label(&self) -> String {
        format!("{}:{}", self.beats, self.against)
    }

    /// The other layer's period, in beats.
    pub fn period(&self) -> f32 {
        self.beats as f32 / self.against as f32
    }

    /// The same ratio over `m` beats, if a cycle fits a whole number of
    /// times (6:4 in a bar of six).
    pub fn over(&self, m: u8) -> Option<Poly> {
        (m > 0 && m % self.beats == 0).then(|| Poly {
            beats: m,
            against: m / self.beats * self.against,
        })
    }
}

struct Hypothesis {
    poly: Poly,
    /// Test only odd multiples of the other layer's period: the even ones
    /// are the coarser hypothesis tested after it.
    odd_only: bool,
    threshold: f32,
}

/// Measured on recordings, the smoothed scores' peaks: songs in 2:3 reach
/// 0.085-0.15 and others at most 0.055 (a 7/4 groove); a 3-against-4
/// reaches 0.44 and others at most 0.08 (a 6/8 march).
const T_THREE_TWO: f32 = 0.06;
const T_FOUR_THREE: f32 = 0.15;

/// In testing order: the beat as the layer of four (finer 3/4 before 3/2),
/// then as the layer of three (finer 2/3 before 4/3).
const HYPOTHESES: [Hypothesis; 4] = [
    Hypothesis {
        poly: Poly {
            beats: 3,
            against: 4,
        },
        odd_only: true,
        threshold: T_FOUR_THREE,
    },
    Hypothesis {
        poly: Poly {
            beats: 3,
            against: 2,
        },
        odd_only: false,
        threshold: T_THREE_TWO,
    },
    Hypothesis {
        poly: Poly {
            beats: 2,
            against: 3,
        },
        odd_only: true,
        threshold: T_THREE_TWO,
    },
    Hypothesis {
        poly: Poly {
            beats: 4,
            against: 3,
        },
        odd_only: false,
        threshold: T_FOUR_THREE,
    },
];

/// Beats of lag the scores look across.
const SPAN_BEATS: u32 = 6;

/// How much a hypothesis's other layer stands out, given the onset
/// envelope's autocorrelation at a lag in beats.
fn score(h: &Hypothesis, ac: &impl Fn(f32) -> f32) -> f32 {
    // Lags k/q beats: the pulse. On the beat when q | k; on the other
    // layer (period p/q) when p | k.
    let (p, q) = (h.poly.beats as u32, h.poly.against as u32);
    let (mut test, mut nt, mut base, mut nb) = (0.0, 0, 0.0, 0);
    for k in 1..=SPAN_BEATS * q {
        let x = k as f32 / q as f32;
        let (on_beat, on_other) = (k % q == 0, k % p == 0);
        if on_other && !on_beat {
            if !h.odd_only || (k / p) % 2 == 1 {
                test += ac(x);
                nt += 1;
            }
        } else if !on_other && !on_beat {
            base += ac(x);
            nb += 1;
        }
    }
    if nt == 0 || nb == 0 {
        return 0.0;
    }
    test / nt as f32 - base / nb as f32
}

/// Per-estimate (0.5 s) decay of the scores: about 15 s of memory.
const DECAY: f32 = 0.967;
/// Estimates before anything is named, and in a row to name or change it.
const WARMUP: u32 = 20;
const NAME_RUNS: u32 = 8;
/// A named polyrhythm is dropped when its score falls below this fraction
/// of its threshold for that long.
const DROP_BELOW: f32 = 0.5;

pub struct PolyTracker {
    ema: [f32; 4],
    updates: u32,
    named: Option<usize>,
    candidate: Option<usize>,
    runs: u32,
    /// Grid position (frames) of a beat where a cycle starts.
    anchor: Option<f64>,
    anchor_candidate: f64,
    anchor_runs: u32,
}

impl Default for PolyTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl PolyTracker {
    pub fn new() -> Self {
        PolyTracker {
            ema: [0.0; 4],
            updates: 0,
            named: None,
            candidate: None,
            runs: 0,
            anchor: None,
            anchor_candidate: 0.0,
            anchor_runs: 0,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    pub fn poly(&self) -> Option<Poly> {
        self.named.map(|i| HYPOTHESES[i].poly)
    }

    /// The smoothed score of each hypothesis, for diagnosis.
    pub fn scores(&self) -> [f32; 4] {
        self.ema
    }

    /// One estimate: `ac` gives the envelope's autocorrelation at a lag in
    /// beats.
    pub fn update(&mut self, ac: impl Fn(f32) -> f32) {
        for (e, h) in self.ema.iter_mut().zip(&HYPOTHESES) {
            let s = score(h, &ac);
            // An even average until there's as much as the decay keeps,
            // so the first estimate doesn't stand for all of them.
            let w = (1.0 / (self.updates + 1) as f32).max(1.0 - DECAY);
            *e += w * (s - *e);
        }
        self.updates += 1;
        if self.updates < WARMUP {
            return;
        }
        let best = (0..HYPOTHESES.len()).find(|&i| self.ema[i] >= HYPOTHESES[i].threshold);
        if best == self.named {
            self.runs = 0;
            return;
        }
        // A named one holds until it's clearly gone, unless another wins.
        if best.is_none() {
            if let Some(i) = self.named {
                if self.ema[i] >= DROP_BELOW * HYPOTHESES[i].threshold {
                    self.runs = 0;
                    return;
                }
            }
        }
        if best == self.candidate {
            self.runs += 1;
        } else {
            self.candidate = best;
            self.runs = 1;
        }
        if self.runs >= NAME_RUNS {
            if self.named.map(|i| HYPOTHESES[i].poly) != best.map(|i| HYPOTHESES[i].poly) {
                self.anchor = None;
            }
            self.named = best;
            self.runs = 0;
        }
    }

    /// Where the cycle starts: `strength` is the onset strength near a grid
    /// position (frames), `last` the latest beat's position, `period` the
    /// beat in frames. Of the cycle's possible starts among the beats, the
    /// one whose other layer's off-beat onsets ring out is kept; a new one
    /// must win a few estimates running.
    pub fn place(&mut self, strength: impl Fn(f64) -> f32, last: f64, period: f64) {
        let Some(poly) = self.poly() else {
            return;
        };
        let (p, q) = (poly.beats as usize, poly.against as usize);
        let step = poly.period() as f64 * period;
        let cycles = 3;
        let mut best = (0, f32::MIN);
        for c in 0..p {
            let mut v = 0.0;
            for cycle in 1..=cycles {
                let start = last - (c + cycle * p) as f64 * period;
                for j in 1..q {
                    if (j * p) % q != 0 {
                        v += strength(start + j as f64 * step);
                    }
                }
            }
            if v > best.1 {
                best = (c, v);
            }
        }
        let start = last - best.0 as f64 * period;
        let same = |a: f64| {
            let d = (start - a) / (p as f64 * period);
            (d - d.round()).abs() < 0.25 / p as f64
        };
        match self.anchor {
            Some(a) if same(a) => {
                self.anchor = Some(start);
                self.anchor_runs = 0;
            }
            None => self.anchor = Some(start),
            Some(_) => {
                let d = (start - self.anchor_candidate) / (p as f64 * period);
                if self.anchor_runs > 0 && (d - d.round()).abs() < 0.25 / p as f64 {
                    self.anchor_runs += 1;
                } else {
                    self.anchor_runs = 1;
                }
                self.anchor_candidate = start;
                if self.anchor_runs >= 4 {
                    self.anchor = Some(start);
                    self.anchor_runs = 0;
                }
            }
        }
    }

    /// A beat at grid position `pos`: its place in the cycle, 0-based.
    pub fn position(&self, pos: f64, period: f64) -> Option<u8> {
        let (poly, anchor) = (self.poly()?, self.anchor?);
        let k = ((pos - anchor) / period).round() as i64;
        Some(k.rem_euclid(poly.beats as i64) as u8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The autocorrelation of click layers on a pulse of `q` per beat,
    /// sampled at 24 frames a beat: one layer clicks every `a` pulses, the
    /// other (if any) every `b`.
    fn layered(q: u32, a: u32, b: Option<u32>) -> impl Fn(f32) -> f32 {
        const F: u32 = 24;
        let n: usize = (F * 60) as usize;
        let every = |pulses: u32| F * pulses / q;
        let x: Vec<f32> = (0..n as u32)
            .map(|t| {
                let mut v = 0.1;
                if t % every(a) == 0 {
                    v += 1.0;
                }
                if b.is_some_and(|b| t % every(b) == 0) {
                    v += 1.0;
                }
                v
            })
            .collect();
        let m = x.iter().sum::<f32>() / n as f32;
        let y: Vec<f32> = x.iter().map(|v| v - m).collect();
        let a0: f32 = y.iter().map(|v| v * v).sum::<f32>() / n as f32;
        move |beats: f32| {
            let c = (beats * F as f32).round() as usize;
            (c - 1..=c + 1)
                .map(|l| (l..n).map(|i| y[i] * y[i - l]).sum::<f32>() / (n - l) as f32 / a0)
                .reduce(f32::max)
                .unwrap()
        }
    }

    fn run(ac: impl Fn(f32) -> f32) -> Option<Poly> {
        let mut t = PolyTracker::new();
        for _ in 0..40 {
            t.update(&ac);
        }
        t.poly()
    }

    #[test]
    fn names_layers_against_the_beat() {
        // Beat every 2 pulses, other layer every 3: three beats against two.
        assert_eq!(run(layered(2, 2, Some(3))).unwrap().label(), "3:2");
        // Beat every 3, other every 2.
        assert_eq!(run(layered(3, 3, Some(2))).unwrap().label(), "2:3");
        // Beat every 4 pulses, other every 3: three beats against four.
        assert_eq!(run(layered(4, 4, Some(3))).unwrap().label(), "3:4");
        assert_eq!(run(layered(3, 3, Some(4))).unwrap().label(), "4:3");
    }

    #[test]
    fn plain_beats_and_subdivisions_are_not_polyrhythms() {
        for (q, a, b) in [
            (1, 1, None),
            (2, 2, Some(1)),
            (3, 3, Some(1)),
            (4, 4, Some(2)),
        ] {
            assert_eq!(run(layered(q, a, b)), None, "{q} {a} {b:?}");
        }
    }

    #[test]
    fn over_a_bar() {
        let p = Poly {
            beats: 3,
            against: 2,
        };
        assert_eq!(p.over(6).unwrap().label(), "6:4");
        assert_eq!(p.over(4), None);
    }

    #[test]
    fn places_the_cycle() {
        let mut t = PolyTracker::new();
        let ac = layered(2, 2, Some(3));
        for _ in 0..40 {
            t.update(&ac);
        }
        // Beats every 10 frames; cycles start at multiples of 30, so the
        // other layer clicks at 15 (mod 30).
        let strength = |pos: f64| {
            let r = pos.rem_euclid(30.0);
            if (r - 15.0).abs() < 1.0 { 1.0 } else { 0.0 }
        };
        t.place(strength, 1000.0, 10.0);
        assert_eq!(t.position(990.0, 10.0), Some(0));
        assert_eq!(t.position(1000.0, 10.0), Some(1));
        assert_eq!(t.position(1010.0, 10.0), Some(2));
    }
}
