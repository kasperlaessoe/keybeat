//! Meter: how many beats make a bar, which beat is the one, and whether
//! beats divide in two (simple: 2/4, 3/4, 4/4) or three (compound: 6/8,
//! 9/8, 12/8).
//!
//! Every beat gets a few measurements (how much the harmony changed since
//! the previous beat, how hard the bass and the whole mix hit, and what
//! happens between it and the next beat). Over the last [`WINDOW`] beats,
//! each bar length from 2 to 7 and each starting beat is tried, and scored
//! by how far its downbeats stand out from the other beats, as a t-statistic
//! so short bars (more downbeats) and long bars (fewer) compare fairly.
//! Chords mostly change on the downbeat, which is what carries most of it.

use std::collections::VecDeque;

/// Beats of history the estimate looks at.
pub const WINDOW: usize = 64;
/// Beats needed before a meter is named.
const MIN_BEATS: usize = 16;
/// Strong estimates in a row needed to name a first meter...
const FIRST_RUNS: u32 = 8;
/// ...and to replace one already named.
const SWITCH_RUNS: u32 = 12;
/// Clear estimates in a row needed to move the downbeat of a named meter,
/// each putting it at least PHASE_MARGIN (in t) above the current one.
const PHASE_RUNS: u32 = 8;
const PHASE_MARGIN: f32 = 1.0;
/// Score (prior-weighted t) an estimate needs to count. The best of ~27
/// bar-length/phase fits reaches about 3.5 on random beats (see the
/// noise test), so the bar is set above that.
const NAME_SCORE: f32 = 4.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meter {
    /// Beats per bar as the beat tracker counts them (2–7). 2/4 and 4/4
    /// can't be told apart by ear alone and are both reported as 4.
    pub beats: u8,
    /// Beats divide in three (6/8, 9/8, 12/8) rather than two.
    pub compound: bool,
}

impl Meter {
    /// Conventional time signature: 4/4, 3/4, 6/8, 5/4, 7/8...
    pub fn signature(self) -> String {
        match (self.beats, self.compound) {
            (2, true) => "6/8".into(),
            (3, true) => "9/8".into(),
            (4, true) => "12/8".into(),
            (7, false) => "7/8".into(),
            (b, _) => format!("{b}/4"),
        }
    }
}

/// What one beat sounded like, measured over the span up to the next beat.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BeatFeatures {
    /// Onset strength at the beat.
    pub accent: f32,
    /// Low-frequency (kick, bass) onset strength at the beat.
    pub bass: f32,
    /// 1 - cosine similarity of this beat's chroma with the previous beat's.
    pub harmony: f32,
    /// Onset strength halfway to the next beat.
    pub half: f32,
    /// Mean onset strength a third and two thirds of the way.
    pub thirds: f32,
    /// A fingerprint of the beat: the rhythm inside it (8 slices of the
    /// onset envelope), the bass rhythm (8 slices) and its notes (12 pitch
    /// classes), each part scaled to unit length. Music repeats bar by bar,
    /// so a beat resembles the beat one bar earlier.
    pub pattern: [f32; PATTERN],
}

/// Length of [`BeatFeatures::pattern`].
pub const PATTERN: usize = 28;
/// Recent estimates a guess must dominate to be shown with a question mark.
const GUESS_WINDOW: usize = 32;

pub struct MeterTracker {
    feats: VecDeque<BeatFeatures>,
    count: u64,
    meter: Option<Meter>,
    phase: u64,
    confidence: f32,
    guess: Option<(Meter, f32)>,
    recent: VecDeque<Meter>,
    candidate: Option<Meter>,
    candidate_runs: u32,
    phase_candidate: Option<u64>,
    phase_runs: u32,
}

impl Default for MeterTracker {
    fn default() -> Self {
        Self::new()
    }
}

// Common meters first: 4/4 (and 2/4), then 3/4; odd meters need clearer evidence.
const PRIOR: [f32; 8] = [0.0, 0.0, 1.0, 0.9, 1.0, 0.75, 0.8, 0.7];

fn cosine(a: &[f32; PATTERN], b: &[f32; PATTERN]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na * nb > 1e-9 { dot / (na * nb) } else { 0.0 }
}

/// For each bar length m, a t-statistic for "a beat resembles the beat m
/// earlier more than it resembles beats at lags unrelated to m".
fn repetition(feats: &VecDeque<BeatFeatures>) -> [f32; 8] {
    let mut out = [0.0f32; 8];
    let n = feats.len();
    if n < 16 {
        return out;
    }
    let sims: Vec<[f32; 9]> = (8..n)
        .map(|k| {
            let mut r = [0.0f32; 9];
            for (l, v) in r.iter_mut().enumerate().skip(1) {
                *v = cosine(&feats[k].pattern, &feats[k - l].pattern);
            }
            r
        })
        .collect();
    for (m, o) in out.iter_mut().enumerate().skip(2) {
        let others: Vec<usize> = (1..=8).filter(|&l| l % m != 0 && m % l != 0).collect();
        let xs: Vec<f32> = sims
            .iter()
            .map(|r| r[m] - others.iter().map(|&l| r[l]).sum::<f32>() / others.len() as f32)
            .collect();
        let k = xs.len() as f32;
        let mean = xs.iter().sum::<f32>() / k;
        let sd = (xs.iter().map(|x| (x - mean).powi(2)).sum::<f32>() / (k - 1.0)).sqrt();
        *o = if sd > 1e-9 {
            mean / (sd / k.sqrt())
        } else {
            0.0
        };
    }
    out
}

fn zscores(v: &[f32]) -> Vec<f32> {
    let n = v.len() as f32;
    let mean = v.iter().sum::<f32>() / n;
    let var = v.iter().map(|x| (x - mean).powi(2)).sum::<f32>() / n;
    let sd = var.sqrt();
    if sd < 1e-9 {
        return vec![0.0; v.len()];
    }
    v.iter().map(|x| (x - mean) / sd).collect()
}

impl MeterTracker {
    pub fn new() -> MeterTracker {
        MeterTracker {
            feats: VecDeque::with_capacity(WINDOW + 1),
            count: 0,
            meter: None,
            phase: 0,
            confidence: 0.0,
            guess: None,
            recent: VecDeque::with_capacity(GUESS_WINDOW + 1),
            candidate: None,
            candidate_runs: 0,
            phase_candidate: None,
            phase_runs: 0,
        }
    }

    pub fn reset(&mut self) {
        *self = MeterTracker::new();
    }

    pub fn meter(&self) -> Option<Meter> {
        self.meter
    }

    /// A meter too weakly supported to name, but the best fit in at least
    /// three quarters of recent estimates, with the latest score. Worth
    /// showing as "4/4?".
    pub fn guess(&self) -> Option<(Meter, f32)> {
        let (m, score) = self.guess?;
        let agree = self.recent.iter().filter(|r| **r == m).count();
        (self.recent.len() >= GUESS_WINDOW / 2 && agree * 4 >= self.recent.len() * 3)
            .then_some((m, score))
    }

    /// The winning score: about 2 is noise level, 4+ is clear.
    pub fn confidence(&self) -> f32 {
        self.confidence
    }

    #[cfg(test)]
    pub fn subdivision(&self) -> (f32, f32) {
        let n = self.feats.len().max(1) as f32;
        (
            self.feats.iter().map(|f| f.half).sum::<f32>() / n,
            self.feats.iter().map(|f| f.thirds).sum::<f32>() / n,
        )
    }

    /// Index the next pushed beat will get.
    pub fn next_index(&self) -> u64 {
        self.count
    }

    /// Position in the bar (1 = downbeat) of the beat with this index.
    pub fn position(&self, index: u64) -> Option<u8> {
        let m = self.meter?;
        let b = m.beats as u64;
        Some(((index % b + b - self.phase % b) % b) as u8 + 1)
    }

    /// Skip beats that weren't heard (a pause): keeps indices counting so the
    /// downbeat stays put across a short gap, forgets the window after a long one.
    pub fn skip(&mut self, beats: u64) {
        if beats > 8 {
            self.feats.clear();
            self.count += beats;
        } else {
            for _ in 0..beats {
                self.push_raw(BeatFeatures::default());
            }
        }
    }

    fn push_raw(&mut self, f: BeatFeatures) {
        self.feats.push_back(f);
        if self.feats.len() > WINDOW {
            self.feats.pop_front();
        }
        self.count += 1;
    }

    /// Add the next beat's measurements and update the estimate.
    pub fn push(&mut self, f: BeatFeatures) {
        self.push_raw(f);
        self.estimate();
    }

    fn estimate(&mut self) {
        let n = self.feats.len();
        if n < MIN_BEATS {
            return;
        }
        let first = self.count - n as u64;
        let col = |g: fn(&BeatFeatures) -> f32| -> Vec<f32> { self.feats.iter().map(g).collect() };
        let zh = zscores(&col(|f| f.harmony));
        let zb = zscores(&col(|f| f.bass));
        let za = zscores(&col(|f| f.accent));
        let d: Vec<f32> = (0..n)
            // Chord changes and the kick mark the one; how loud the hit is
            // barely does (the snare on 2 and 4, a fill on the last beat).
            .map(|i| 0.45 * zh[i] + 0.45 * zb[i] + 0.1 * za[i])
            .collect();

        let reps = repetition(&self.feats);

        // Downbeat contrast for every bar length and phase.
        let mut phase_t = [[f32::MIN; 8]; 8];
        // Best phase and score for each bar length: the downbeat contrast and
        // the bar-to-bar repetition, combined (Stouffer) and weighted by a prior.
        let mut best = [(0.0f32, 0u64); 8];
        for m in 2..=7u64 {
            let mut top = (f32::MIN, 0u64);
            phase_t[m as usize] = [f32::MIN; 8];
            for phi in 0..m {
                let (mut s1, mut n1, mut s2, mut n2) = (0.0f32, 0usize, 0.0f32, 0usize);
                for (i, v) in d.iter().enumerate() {
                    if (first + i as u64) % m == phi {
                        s1 += v;
                        n1 += 1;
                    } else {
                        s2 += v;
                        n2 += 1;
                    }
                }
                if n1 < 3 || n2 < 3 {
                    continue;
                }
                let (m1, m2) = (s1 / n1 as f32, s2 / n2 as f32);
                let mut ss = 0.0f32;
                for (i, v) in d.iter().enumerate() {
                    let mean = if (first + i as u64) % m == phi {
                        m1
                    } else {
                        m2
                    };
                    ss += (v - mean).powi(2);
                }
                let var = ss / (n - 2) as f32;
                let t = (m1 - m2) / (var * (1.0 / n1 as f32 + 1.0 / n2 as f32)).sqrt().max(1e-6);
                phase_t[m as usize][phi as usize] = t;
                if t > top.0 {
                    top = (t, phi);
                }
            }
            let combined = (top.0 + reps[m as usize]) / 2f32.sqrt();
            best[m as usize] = (combined * PRIOR[m as usize], top.1);
        }
        let mut winner = 2usize;
        for m in 3..=7 {
            if best[m].0 > best[winner].0 {
                winner = m;
            }
        }
        let score = best[winner].0;

        // Compound when most beats divide more clearly in three than in two.
        let threes = self
            .feats
            .iter()
            .filter(|f| f.thirds + f.half > 1e-6 && f.thirds > 1.25 * f.half)
            .count();
        let compound = threes as f32 > 0.6 * n as f32;
        // 2/4 and 4/4 sound alike; call simple duple 4/4, phased by the 4-beat fit.
        let (beats, phase) = if winner == 2 && !compound {
            (4u8, best[4].1)
        } else {
            (winner as u8, best[winner].1)
        };
        let found = Meter { beats, compound };
        self.guess = Some((found, score));
        self.recent.push_back(found);
        if self.recent.len() > GUESS_WINDOW {
            self.recent.pop_front();
        }

        if self.meter == Some(found) {
            self.candidate = None;
            self.candidate_runs = 0;
            self.confidence = score;
            // The bar runs on as predicted; the downbeat moves only when
            // several clear estimates in a row put it somewhere else.
            let b = found.beats as u64;
            let gain = phase_t[b as usize][(phase % b) as usize]
                - phase_t[b as usize][(self.phase % b) as usize];
            if phase % b == self.phase % b || gain < PHASE_MARGIN {
                self.phase_runs = 0;
            } else if score >= NAME_SCORE * 0.7 {
                if self.phase_candidate == Some(phase % b) {
                    self.phase_runs += 1;
                } else {
                    self.phase_candidate = Some(phase % b);
                    self.phase_runs = 1;
                }
                if self.phase_runs >= PHASE_RUNS {
                    self.phase = phase;
                    self.phase_runs = 0;
                }
            }
            return;
        }
        // Only clear estimates count towards a new meter; weak ones neither
        // count nor break a streak.
        if score >= NAME_SCORE {
            if self.candidate == Some(found) {
                self.candidate_runs += 1;
            } else {
                self.candidate = Some(found);
                self.candidate_runs = 1;
            }
            let need = if self.meter.is_none() {
                FIRST_RUNS
            } else {
                SWITCH_RUNS
            };
            if self.candidate_runs >= need {
                self.meter = Some(found);
                self.phase = phase;
                self.phase_runs = 0;
                self.confidence = score;
                self.candidate = None;
                self.candidate_runs = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn beat(down: bool) -> BeatFeatures {
        BeatFeatures {
            accent: if down { 1.0 } else { 0.6 },
            bass: if down { 1.0 } else { 0.2 },
            harmony: if down { 0.5 } else { 0.05 },
            half: 0.3,
            thirds: 0.1,
            pattern: [0.0; PATTERN],
        }
    }

    fn feed(t: &mut MeterTracker, beats_per_bar: u64, offset: u64, n: u64) {
        for i in 0..n {
            // Some wobble so nothing is exactly constant.
            let pos = (i + offset) % beats_per_bar;
            let mut f = beat(pos == 0);
            f.accent += ((i * 7919) % 13) as f32 * 0.01;
            f.pattern[pos as usize] = 1.0;
            f.pattern[20] = 0.5;
            t.push(f);
        }
    }

    #[test]
    fn names_simple_meters_and_downbeat() {
        for (bpb, expect) in [(3, 3), (4, 4), (5, 5), (7, 7), (2, 4)] {
            let mut t = MeterTracker::new();
            feed(&mut t, bpb, 1, 40);
            let m = t.meter().unwrap_or_else(|| panic!("no meter for {bpb}"));
            assert_eq!(m.beats, expect, "for {bpb} beats per bar");
            assert!(!m.compound);
            // The beat with (index + 1) % bpb == 0 is the downbeat.
            let next = t.next_index();
            let down = (0..bpb)
                .map(|k| next + k)
                .find(|i| (i + 1) % bpb == 0)
                .unwrap();
            if expect == bpb as u8 {
                assert_eq!(t.position(down), Some(1), "downbeat for {bpb}");
            }
        }
    }

    #[test]
    fn compound_from_triplet_subdivision() {
        let mut t = MeterTracker::new();
        for i in 0..40 {
            let mut f = beat(i % 2 == 0);
            f.half = 0.1;
            f.thirds = 0.4;
            f.accent += (i % 5) as f32 * 0.01;
            t.push(f);
        }
        assert_eq!(
            t.meter(),
            Some(Meter {
                beats: 2,
                compound: true
            })
        );
        assert_eq!(t.meter().unwrap().signature(), "6/8");
    }

    #[test]
    fn needs_evidence_and_holds() {
        let mut t = MeterTracker::new();
        feed(&mut t, 4, 0, 10);
        assert_eq!(t.meter(), None, "too few beats");
        feed(&mut t, 4, 10, 30);
        assert_eq!(t.meter().map(|m| m.beats), Some(4));
        // A few bars of something else don't flip it...
        feed(&mut t, 3, 0, 6);
        assert_eq!(t.meter().map(|m| m.beats), Some(4));
        // ...a sustained change does.
        feed(&mut t, 3, 6, 60);
        assert_eq!(t.meter().map(|m| m.beats), Some(3));
    }

    #[test]
    fn noise_names_nothing() {
        // Beats with no bar structure, many seeds: the best of all the fits
        // must not clear the bar by chance.
        let mut named = 0;
        for seed in 1..=40u64 {
            let mut x = seed;
            let mut rnd = || {
                x = x
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (x >> 40) as f32 / (1u64 << 24) as f32
            };
            let mut t = MeterTracker::new();
            for _ in 0..300 {
                t.push(BeatFeatures {
                    accent: rnd(),
                    bass: rnd(),
                    harmony: rnd() * 0.3,
                    half: rnd(),
                    thirds: rnd(),
                    pattern: std::array::from_fn(|_| rnd()),
                });
            }
            if t.meter().is_some() {
                named += 1;
            }
        }
        assert!(named <= 1, "named a meter in {named} of 40 random songs");
    }

    #[test]
    fn signatures() {
        let s = |beats, compound| Meter { beats, compound }.signature();
        assert_eq!(s(4, false), "4/4");
        assert_eq!(s(3, false), "3/4");
        assert_eq!(s(5, false), "5/4");
        assert_eq!(s(7, false), "7/8");
        assert_eq!(s(2, true), "6/8");
        assert_eq!(s(4, true), "12/8");
    }
}
