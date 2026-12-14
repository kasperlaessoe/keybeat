//! Signal analysis.
//!
//! Tempo: a spectral-flux onset envelope, autocorrelated over the last ~12 s
//! with a log-normal prior around 120 BPM; the beat phase is the comb
//! position that best lines up with recent onsets, followed by a gentle PLL
//! so beats come out evenly spaced.
//!
//! Pitch: peak-picked 8192-point spectra folded onto the 12 pitch classes
//! (tuning-corrected), smoothed twice: a short average for the chord that is
//! sounding now, and a long one (time constant `KEY_TAU`) correlated against
//! the Krumhansl-Kessler major/minor profiles for the key. A key change has
//! to win for `KEY_HOLD` seconds of sound before it is reported.

use crate::meter::{BeatFeatures, Meter, MeterTracker, PATTERN};
use crate::poly::{Poly, PolyTracker};
use rustfft::{Fft, FftPlanner, num_complex::Complex32};
use std::collections::VecDeque;
use std::f32::consts::PI;
use std::sync::Arc;

pub const SR: f32 = 22050.0;
pub const HOP: usize = 256;
/// Onset frames per second (~86.1).
pub const FPS: f32 = SR / HOP as f32;

const ONSET_WIN: usize = 1024;
const CHROMA_WIN: usize = 8192;
const CHROMA_EVERY: u64 = 4;
const CHROMA_DT: f32 = CHROMA_EVERY as f32 / FPS;
/// Longest autocorrelation lag (frames), past three beats at 60 BPM.
const MAX_LAG: usize = 270;
/// Per-estimate (0.5 s) decay of the smoothed tempo scores: about 4 s of memory.
const TEMPO_DECAY: f32 = 0.88;
/// The current tempo is kept while its smoothed score is at least this
/// fraction of the best one.
const TEMPO_KEEP: f32 = 0.7;
/// Seconds of quiet the beat carries on through, as predicted.
const FLYWHEEL_S: f32 = 3.0;
/// The double tempo must score this fraction of the slow one to be considered...
const OCTAVE_CLOSE: f32 = 0.6;
/// ...and its grid must hit onsets this well relative to the slow grid's.
const FAST_GRID_HOLDS: f32 = 0.875;
/// The half tempo wins when its pulse repeats this much more strongly than
/// the tempo's own, whatever the preference for tempos near 120. Songs whose
/// beat is the faster one reach about 1.45 at times; Covert Affair, 68 BPM
/// with busy eighths, stays above 1.75.
const SLOW_REPEATS: f32 = 1.6;
/// No tempo below this is a beat (the slowest lag considered).
const MIN_BPM: f32 = 60.0;
const ENV_LEN: usize = 1024;
const TEMPO_EVERY: u64 = 43;
const SILENCE_RMS: f32 = 3e-4;

/// Long chroma average time constant, seconds.
const KEY_TAU: f32 = 8.0;
/// Seconds of sound before the first key is named.
const KEY_FIRST: f32 = 5.0;
/// Seconds a new key must keep winning before the change is reported.
const KEY_HOLD: f32 = 3.0;
/// The long average trails the music; a change is dated this much before
/// the moment the new key first started winning.
const KEY_LAG: f64 = 4.0;
const CHORD_TAU: f32 = 0.6;

const MAJOR: [f32; 12] = [
    6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88,
];
const MINOR: [f32; 12] = [
    6.33, 2.68, 3.52, 5.38, 2.60, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17,
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Key {
    pub tonic: u8,
    pub minor: bool,
}

impl Key {
    pub fn new(tonic: u8, minor: bool) -> Key {
        Key {
            tonic: tonic % 12,
            minor,
        }
    }
    fn index(self) -> usize {
        self.tonic as usize + if self.minor { 12 } else { 0 }
    }
    fn from_index(i: usize) -> Key {
        Key {
            tonic: (i % 12) as u8,
            minor: i >= 12,
        }
    }
}

/// What the audio front end hears in one hop. Everything after it (tempo,
/// beats, meter, key, chords) works from these alone, so a song's features
/// can be saved and replayed without the audio (see [`crate::features`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Features {
    /// Onset strength: spectral flux over the whole spectrum.
    pub flux: f32,
    /// Onset strength below ~150 Hz (kick, bass).
    pub low: f32,
    /// The hop was below the silence threshold.
    pub quiet: bool,
    /// Every fourth hop: the notes sounding, a tuning-corrected
    /// pitch-class profile with its largest value 1 (C first).
    pub chroma: Option<[f32; 12]>,
}

/// Version of what [`Analyzer::hear`] extracts. Bump it whenever that
/// changes: saved features from another version are refused.
pub const FRONT_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Event {
    /// The `n`th beat; `bar` is its place in the bar (1 = downbeat) once
    /// the meter is known, and `cycle` its place (0-based) in the cycle of
    /// [`Analyzer::poly`] once there is a polyrhythm.
    Beat {
        n: u64,
        bar: Option<u8>,
        cycle: Option<u8>,
    },
    /// `at` is stream time in seconds (see [`Analyzer::time`]).
    KeyChange { key: Key, at: f64 },
}

pub struct Analyzer {
    ring: Vec<f32>,
    ring_pos: usize,
    samples: u64,

    onset_fft: Arc<dyn Fft<f32>>,
    chroma_fft: Arc<dyn Fft<f32>>,
    onset_window: Vec<f32>,
    chroma_window: Vec<f32>,
    fft_buf: Vec<Complex32>,
    scratch: Vec<Complex32>,
    prev_log: Vec<f32>,
    mags: Vec<f32>,
    prefix: Vec<f32>,

    env: Vec<f32>,
    /// Onset envelope of the low end (kick, bass), below ~150 Hz.
    env_low: Vec<f32>,
    frame: u64,
    pub level_db: f32,
    silent_run: u32,

    pub bpm: f32,
    pub bpm_conf: f32,
    pending_bpm: f32,
    pending_count: u32,
    /// Tempo scores per lag, decayed over recent estimates.
    tempo_acc: Vec<f32>,
    /// The autocorrelation per lag, decayed the same way, without the
    /// tempo preference.
    ac_acc: Vec<f32>,
    next_beat: f64,
    beat_locked: bool,
    /// Beats are reported this many seconds after they reach the capture,
    /// to line up with outputs that play late (Bluetooth: ~0.2 s).
    pub beat_delay: f32,
    beats: u64,
    meter: MeterTracker,
    poly: PolyTracker,
    /// Beats in a row where the polyrhythm's cycle started on the bar.
    poly_on_bar: u32,
    /// Grid position (onset frames) of the last reported beat.
    last_beat: Option<f64>,
    /// The beat period the meter's beats were measured on.
    meter_period: f64,
    prev_span: Option<[f32; 12]>,
    /// Recent per-frame chroma with the onset frame it is centred on.
    chroma_hist: VecDeque<(u64, [f32; 12])>,

    tuning_z: (f32, f32),
    /// Estimated detuning from A440 in semitones (-0.5..0.5).
    pub tuning: f32,
    short: [f32; 12],
    whole: [f32; 12],
    long: [f32; 12],
    chroma_frames: u32,
    /// The chroma sounding now, scaled so the loudest class is 1.
    pub chroma: [f32; 12],
    pub scores: [f32; 24],
    pub key: Option<Key>,
    /// Lead of the best key's correlation over the runner-up.
    pub key_conf: f32,
    /// The key of the song as a whole: every frame since the last reset,
    /// equally weighted. Steady through modulations and tonicisations, so a
    /// piece that wanders (a Rachmaninoff prelude) keeps its home key here
    /// while [`Analyzer::key`] follows where the music is now.
    pub home: Option<Key>,
    pub home_conf: f32,
    candidate: Option<Key>,
    candidate_active: f32,
    candidate_time: f64,
    pub chord: Option<Key>,
    pub chord_conf: f32,
    /// Seconds of non-silent audio since the last reset.
    pub active: f32,
    started_at: f64,
}

impl Default for Analyzer {
    fn default() -> Self {
        Self::new()
    }
}

impl Analyzer {
    pub fn new() -> Analyzer {
        let mut planner = FftPlanner::<f32>::new();
        let onset_fft = planner.plan_fft_forward(ONSET_WIN);
        let chroma_fft = planner.plan_fft_forward(CHROMA_WIN);
        let scratch_len = onset_fft
            .get_inplace_scratch_len()
            .max(chroma_fft.get_inplace_scratch_len());
        let hann = |n: usize| -> Vec<f32> {
            (0..n)
                .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / n as f32).cos())
                .collect()
        };
        Analyzer {
            ring: vec![0.0; CHROMA_WIN],
            ring_pos: 0,
            samples: 0,
            onset_window: hann(ONSET_WIN),
            chroma_window: hann(CHROMA_WIN),
            onset_fft,
            chroma_fft,
            fft_buf: vec![Complex32::new(0.0, 0.0); CHROMA_WIN],
            scratch: vec![Complex32::new(0.0, 0.0); scratch_len],
            prev_log: vec![0.0; ONSET_WIN / 2],
            mags: vec![0.0; CHROMA_WIN / 2],
            prefix: vec![0.0; CHROMA_WIN / 2 + 1],
            env: vec![0.0; ENV_LEN],
            env_low: vec![0.0; ENV_LEN],
            frame: 0,
            level_db: -120.0,
            silent_run: u32::MAX / 2,
            bpm: 0.0,
            bpm_conf: 0.0,
            pending_bpm: 0.0,
            pending_count: 0,
            tempo_acc: vec![0.0; MAX_LAG + 1],
            ac_acc: vec![0.0; MAX_LAG + 1],
            next_beat: 0.0,
            beat_locked: false,
            beat_delay: 0.0,
            beats: 0,
            meter: MeterTracker::new(),
            poly: PolyTracker::new(),
            poly_on_bar: 0,
            last_beat: None,
            meter_period: 0.0,
            prev_span: None,
            chroma_hist: VecDeque::with_capacity(256),
            tuning_z: (0.0, 0.0),
            tuning: 0.0,
            short: [0.0; 12],
            whole: [0.0; 12],
            long: [0.0; 12],
            chroma_frames: 0,
            chroma: [0.0; 12],
            scores: [0.0; 24],
            key: None,
            key_conf: 0.0,
            home: None,
            home_conf: 0.0,
            candidate: None,
            candidate_active: 0.0,
            candidate_time: 0.0,
            chord: None,
            chord_conf: 0.0,
            active: 0.0,
            started_at: 0.0,
        }
    }

    /// Stream time in seconds: hops analysed since the analyzer was made.
    pub fn time(&self) -> f64 {
        self.frame as f64 * HOP as f64 / SR as f64
    }

    pub fn silent(&self) -> bool {
        self.silent_run as f32 > FPS * 0.5
    }

    /// Forget the song: tempo, beat grid, chroma averages and key.
    pub fn reset(&mut self) {
        self.env.iter_mut().for_each(|v| *v = 0.0);
        self.env_low.iter_mut().for_each(|v| *v = 0.0);
        self.meter.reset();
        self.poly.reset();
        self.poly_on_bar = 0;
        self.last_beat = None;
        self.meter_period = 0.0;
        self.prev_span = None;
        self.chroma_hist.clear();
        self.prev_log.iter_mut().for_each(|v| *v = 0.0);
        self.frame = 0;
        self.bpm = 0.0;
        self.bpm_conf = 0.0;
        self.pending_bpm = 0.0;
        self.pending_count = 0;
        self.tempo_acc.iter_mut().for_each(|v| *v = 0.0);
        self.ac_acc.iter_mut().for_each(|v| *v = 0.0);
        self.next_beat = 0.0;
        self.beat_locked = false;
        self.tuning_z = (0.0, 0.0);
        self.tuning = 0.0;
        self.short = [0.0; 12];
        self.whole = [0.0; 12];
        self.long = [0.0; 12];
        self.chroma_frames = 0;
        self.chroma = [0.0; 12];
        self.scores = [0.0; 24];
        self.key = None;
        self.key_conf = 0.0;
        self.home = None;
        self.home_conf = 0.0;
        self.candidate = None;
        self.chord = None;
        self.chord_conf = 0.0;
        self.active = 0.0;
        self.started_at = self.time();
    }

    /// Feed exactly `HOP` mono samples at `SR`.
    pub fn process(&mut self, hop: &[f32], events: &mut Vec<Event>) {
        let f = self.hear(hop);
        self.process_features(&f, events);
    }

    /// The front end: what one hop of audio sounds like.
    pub fn hear(&mut self, hop: &[f32]) -> Features {
        debug_assert_eq!(hop.len(), HOP);
        let mut sumsq = 0.0f32;
        for &s in hop {
            let s = if s.is_finite() {
                s.clamp(-4.0, 4.0)
            } else {
                0.0
            };
            self.ring[self.ring_pos] = s;
            self.ring_pos = (self.ring_pos + 1) % CHROMA_WIN;
            sumsq += s * s;
        }
        self.samples += HOP as u64;
        let rms = (sumsq / HOP as f32).sqrt();
        self.level_db = 20.0 * rms.max(1e-6).log10();
        let quiet = rms < SILENCE_RMS;
        let (flux, low) = if quiet {
            self.prev_log.iter_mut().for_each(|v| *v = 0.0);
            (0.0, 0.0)
        } else {
            self.onset_flux()
        };
        let hops = self.samples / HOP as u64;
        let chroma = if hops % CHROMA_EVERY == 0 && !quiet && self.samples >= CHROMA_WIN as u64 {
            self.chroma_frame()
        } else {
            None
        };
        Features {
            flux,
            low,
            quiet,
            chroma,
        }
    }

    /// Everything after the front end: feed it one hop's features, from
    /// [`Analyzer::hear`] or a saved file.
    pub fn process_features(&mut self, f: &Features, events: &mut Vec<Event>) {
        let clean = |v: f32| {
            if v.is_finite() {
                v.clamp(0.0, 1e3)
            } else {
                0.0
            }
        };
        let (flux, low, quiet) = (clean(f.flux), clean(f.low), f.quiet);
        self.silent_run = if quiet {
            self.silent_run.saturating_add(1)
        } else {
            self.active += 1.0 / FPS;
            0
        };
        self.env[(self.frame % ENV_LEN as u64) as usize] = flux;
        self.env_low[(self.frame % ENV_LEN as u64) as usize] = low;
        self.frame += 1;

        if self.frame % TEMPO_EVERY == 0 && self.frame as f32 >= 4.0 * FPS && !self.silent() {
            self.estimate_tempo();
        }

        // Beats come from the predicted grid, not from hearing each one: the
        // tracker above only nudges the grid. Every grid beat is counted, so
        // the bar keeps its place through a quiet beat, and through a short
        // quiet patch the beats carry on as predicted.
        if self.bpm > 0.0 && self.beat_locked {
            let period = (60.0 * FPS / self.bpm) as f64;
            let due = (self.frame as f64) - (self.beat_delay.clamp(0.0, 2.0) * FPS) as f64;
            let coasting = (self.silent_run as f32) < FLYWHEEL_S * FPS;
            let heard = !self.silent();
            let mut fired = false;
            while self.next_beat <= due {
                let pos = self.next_beat;
                self.next_beat += period;
                if !coasting {
                    continue;
                }
                if let Some(bar) = self.measure_beat(pos, period, heard) {
                    let cycle = self.poly_position(pos, period, bar);
                    if !fired {
                        self.beats += 1;
                        events.push(Event::Beat {
                            n: self.beats,
                            bar,
                            cycle,
                        });
                        fired = true;
                    }
                }
            }
        }

        if let Some(c) = f.chroma {
            if c.iter().all(|v| v.is_finite()) {
                self.apply_chroma(c.map(|v| v.clamp(0.0, 1.0)), events);
            }
        }
    }

    fn load(&mut self, n: usize, windowed_by_chroma: bool) {
        let start = (self.ring_pos + CHROMA_WIN - n) % CHROMA_WIN;
        for i in 0..n {
            let w = if windowed_by_chroma {
                self.chroma_window[i]
            } else {
                self.onset_window[i]
            };
            self.fft_buf[i] = Complex32::new(self.ring[(start + i) % CHROMA_WIN] * w, 0.0);
        }
    }

    /// Spectral flux over the whole spectrum and over the low end.
    fn onset_flux(&mut self) -> (f32, f32) {
        const LOW_BINS: usize = 7; // up to ~150 Hz
        self.load(ONSET_WIN, false);
        self.onset_fft
            .process_with_scratch(&mut self.fft_buf[..ONSET_WIN], &mut self.scratch);
        let (mut flux, mut low) = (0.0, 0.0);
        for b in 1..ONSET_WIN / 2 {
            let l = (1.0 + 100.0 * self.fft_buf[b].norm()).ln();
            let d = l - self.prev_log[b];
            if d > 0.0 {
                flux += d;
                if b <= LOW_BINS {
                    low += d;
                }
            }
            self.prev_log[b] = l;
        }
        (flux / (ONSET_WIN / 2) as f32, low / LOW_BINS as f32)
    }

    /// The meter, once there is enough music to tell.
    pub fn meter(&self) -> Option<Meter> {
        self.meter.meter()
    }

    /// The best-fitting meter right now and its score, even below the
    /// threshold for naming it.
    pub fn meter_guess(&self) -> Option<(Meter, f32)> {
        self.meter.guess()
    }

    /// How clearly the meter stands out (a t-statistic: ~2 borderline, 4+ clear).
    pub fn meter_confidence(&self) -> f32 {
        self.meter.confidence()
    }

    /// A polyrhythm against the beat, once one is clear: over the bar (6:4
    /// in six) when its cycle keeps starting on the downbeat.
    pub fn poly(&self) -> Option<Poly> {
        let p = self.poly.poly()?;
        match self.meter().and_then(|m| p.over(m.beats)) {
            Some(bar) if self.poly_on_bar >= 2 * bar.beats as u32 => Some(bar),
            _ => Some(p),
        }
    }

    /// The smoothed score of each polyrhythm hypothesis, for diagnosis.
    pub fn poly_scores(&self) -> [f32; 4] {
        self.poly.scores()
    }

    /// The beat at `pos` (in the bar at `bar`): its place in the cycle of
    /// [`Analyzer::poly`].
    fn poly_position(&mut self, pos: f64, period: f64, bar: Option<u8>) -> Option<u8> {
        let c = self.poly.position(pos, period)?;
        let beats = self.poly.poly()?.beats;
        match bar {
            Some(b) if (b - 1) % beats == c => self.poly_on_bar += 1,
            _ => self.poly_on_bar = 0,
        }
        match (self.poly(), bar) {
            (Some(p), Some(b)) if p.beats != beats => Some(b - 1),
            _ => Some(c),
        }
    }

    /// Largest envelope value within `radius` frames of grid position `pos`.
    fn env_peak(&self, low: bool, pos: f64, radius: i64) -> f32 {
        let env = if low { &self.env_low } else { &self.env };
        let c = pos.round() as i64;
        let mut best = 0.0f32;
        for i in c - radius..=c + radius {
            if i < 0 || i as u64 >= self.frame || self.frame - i as u64 > ENV_LEN as u64 {
                continue;
            }
            best = best.max(env[(i as u64 % ENV_LEN as u64) as usize]);
        }
        best
    }

    /// Largest envelope value over grid positions `[from, to)`.
    fn env_max(&self, low: bool, from: f64, to: f64) -> f32 {
        let env = if low { &self.env_low } else { &self.env };
        let (a, b) = (
            from.round() as i64,
            (to.round() as i64).max(from.round() as i64 + 1),
        );
        (a.max(0)..b)
            .filter(|&i| (i as u64) < self.frame && self.frame - (i as u64) <= ENV_LEN as u64)
            .map(|i| env[(i as u64 % ENV_LEN as u64) as usize])
            .fold(0.0, f32::max)
    }

    /// The grid has reached a beat at `pos`: measure the beat before it (now
    /// that its whole span has passed; only counted if it wasn't `heard`),
    /// feed the meter, and return this beat's place in the bar. None if
    /// `pos` is too close to the last beat to be a new one (the grid was
    /// pulled back).
    fn measure_beat(&mut self, pos: f64, period: f64, heard: bool) -> Option<Option<u8>> {
        // A new tempo is a new grid: beats measured on the old one say
        // nothing about where the bars fall now.
        if (period / self.meter_period - 1.0).abs() > 0.08 {
            if self.meter_period > 0.0 {
                self.meter.reset();
                self.last_beat = None;
                self.prev_span = None;
            }
            self.meter_period = period;
        }
        if let Some(prev) = self.last_beat {
            let gap = (pos - prev) / period;
            if gap < 0.5 {
                return None;
            }
            if gap >= 1.5 {
                // A jump in the grid: count the last beat and the missing ones.
                self.meter.skip(gap.round() as u64);
                self.prev_span = None;
            } else if !heard {
                self.meter.skip(1);
                self.prev_span = None;
            } else {
                let span = pos - prev;
                let mut sum = [0.0f32; 12];
                let mut count = 0;
                for (f, c) in &self.chroma_hist {
                    let f = *f as f64;
                    if f >= prev && f < pos {
                        for (s, v) in sum.iter_mut().zip(c) {
                            *s += v;
                        }
                        count += 1;
                    }
                }
                let harmony = match (count, self.prev_span) {
                    (0, _) | (_, None) => 0.0,
                    (_, Some(p)) => {
                        let dot: f32 = sum.iter().zip(&p).map(|(a, b)| a * b).sum();
                        let na = sum.iter().map(|v| v * v).sum::<f32>().sqrt();
                        let nb = p.iter().map(|v| v * v).sum::<f32>().sqrt();
                        if na * nb > 1e-9 {
                            1.0 - dot / (na * nb)
                        } else {
                            0.0
                        }
                    }
                };
                if count > 0 {
                    self.prev_span = Some(sum);
                }
                let mut pattern = [0.0f32; PATTERN];
                for k in 0..8 {
                    let a = prev + span * k as f64 / 8.0;
                    let b = prev + span * (k + 1) as f64 / 8.0;
                    pattern[k] = self.env_max(false, a, b);
                    pattern[8 + k] = self.env_max(true, a, b);
                }
                pattern[16..].copy_from_slice(&sum);
                for part in [0..8, 8..16, 16..PATTERN] {
                    let norm = pattern[part.clone()]
                        .iter()
                        .map(|v| v * v)
                        .sum::<f32>()
                        .sqrt();
                    if norm > 1e-9 {
                        pattern[part].iter_mut().for_each(|v| *v /= norm);
                    }
                }
                let f = BeatFeatures {
                    pattern,
                    accent: self.env_peak(false, prev, 2),
                    bass: self.env_peak(true, prev, 2),
                    harmony,
                    half: self.env_peak(false, prev + span / 2.0, 2),
                    thirds: (self.env_peak(false, prev + span / 3.0, 2)
                        + self.env_peak(false, prev + 2.0 * span / 3.0, 2))
                        / 2.0,
                };
                self.meter.push(f);
            }
        }
        self.last_beat = Some(pos);
        Some(self.meter.position(self.meter.next_index()))
    }

    fn estimate_tempo(&mut self) {
        let n = (self.frame as usize).min(ENV_LEN);
        let first = self.frame as usize - n;
        let x: Vec<f32> = (0..n).map(|i| self.env[(first + i) % ENV_LEN]).collect();

        // Remove the slow trend, keep the rises.
        let mut ps = vec![0.0f32; n + 1];
        for i in 0..n {
            ps[i + 1] = ps[i] + x[i];
        }
        let rect: Vec<f32> = (0..n)
            .map(|i| {
                let lo = i.saturating_sub(8);
                let hi = (i + 9).min(n);
                (x[i] - (ps[hi] - ps[lo]) / (hi - lo) as f32).max(0.0)
            })
            .collect();
        // Smoothed for the autocorrelation, so a beat that falls between
        // two integer lags (37.45 frames at 138 BPM) keeps its full peak and
        // doesn't lose to a wrong pulse that happens to land on an integer.
        const KERNEL: [f32; 5] = [1.0 / 16.0, 4.0 / 16.0, 6.0 / 16.0, 4.0 / 16.0, 1.0 / 16.0];
        let smooth: Vec<f32> = (0..n)
            .map(|i| {
                KERNEL
                    .iter()
                    .enumerate()
                    .map(|(k, w)| w * rect[(i + k).saturating_sub(2).min(n - 1)])
                    .sum()
            })
            .collect();
        let mean = smooth.iter().sum::<f32>() / n as f32;
        let y: Vec<f32> = smooth.iter().map(|v| v - mean).collect();

        let max_lag = MAX_LAG.min(n - 1);
        let mut ac = vec![0.0f32; max_lag + 1];
        for (l, a) in ac.iter_mut().enumerate() {
            let mut s = 0.0;
            for i in l..n {
                s += y[i] * y[i - l];
            }
            *a = s / (n - l) as f32;
        }
        if ac[0] <= 1e-12 {
            return;
        }
        let a0 = ac[0];
        ac.iter_mut().for_each(|v| *v /= a0);

        let lag_min = (60.0 * FPS / 200.0).ceil() as usize;
        let lag_max = ((60.0 * FPS / MIN_BPM).floor() as usize).min(max_lag);
        let score = |l: usize| -> f32 {
            let bpm = 60.0 * FPS / l as f32;
            let z = (bpm / 120.0).log2() / 0.9;
            let prior = (-0.5 * z * z).exp();
            // Credit a pulse whose bar-level multiple repeats too, in two
            // or in three, so a waltz's bar doesn't pull the beat to 2/3.
            // Within a frame either side: an integer lag times 3 can miss a sharp peak.
            let at = |k: usize| {
                (k * l - 1..=k * l + 1)
                    .filter(|&j| j <= max_lag)
                    .map(|j| ac[j].max(0.0))
                    .fold(0.0, f32::max)
            };
            prior * (ac[l].max(0.0) + 0.5 * at(2).max(at(3)))
        };
        // Smooth the scores over recent estimates (~4 s), so one bar where
        // the half or double tempo happens to fit better doesn't win.
        for (l, a) in self.tempo_acc.iter_mut().enumerate() {
            let s = if (lag_min..=lag_max).contains(&l) {
                score(l)
            } else {
                0.0
            };
            *a = TEMPO_DECAY * *a + (1.0 - TEMPO_DECAY) * s;
        }
        for (l, a) in self.ac_acc.iter_mut().enumerate() {
            let v = ac.get(l).map_or(0.0, |v| v.max(0.0));
            *a = TEMPO_DECAY * *a + (1.0 - TEMPO_DECAY) * v;
        }
        let acc = &self.tempo_acc;
        let raw = &self.ac_acc;
        // The pulse's strength at a lag, within a frame either side.
        let raw_at = |l: usize| -> f32 {
            (l.saturating_sub(1)..=(l + 1).min(MAX_LAG))
                .map(|j| raw[j])
                .fold(0.0, f32::max)
        };
        let peak_in = |lo: usize, hi: usize| -> usize {
            let (lo, hi) = (lo.max(lag_min), hi.min(lag_max));
            (lo..=hi).fold(lo, |b, l| if acc[l] > acc[b] { l } else { b })
        };
        let refine = |l: usize| -> f32 {
            let mut lag = l as f32;
            if l > lag_min && l < lag_max {
                let (a, b, c) = (acc[l - 1], acc[l], acc[l + 1]);
                let den = a - 2.0 * b + c;
                if den.abs() > 1e-9 {
                    lag += (0.5 * (a - c) / den).clamp(-0.5, 0.5);
                }
            }
            lag
        };
        // Between a tempo and its double (or 3/2) the autocorrelation can't
        // choose; listen to the grids instead. The faster one wins if its
        // beats land on onsets about as well as the slow one's do: for the
        // double, that's when what falls halfway between the slow beats is
        // nearly as strong as they are (a waltz's "pah-pah", the snare on 2
        // and 4; not hi-hats alone).
        let recent = &rect[n.saturating_sub((6.0 * FPS) as usize)..];
        let grid_mean = |lag: f32| -> f32 {
            let m = recent.len();
            let mut best = 0.0f32;
            let mut phase = 0.0;
            while phase < lag {
                let (mut s, mut k) = (0.0, 0);
                let mut t = m as f32 - 1.0 - phase;
                while t >= 0.0 {
                    let i = t.round() as usize;
                    s += recent[i.saturating_sub(1)..(i + 2).min(m)]
                        .iter()
                        .fold(0.0f32, |a, &b| a.max(b));
                    k += 1;
                    t -= lag;
                }
                if k > 0 {
                    best = best.max(s / k as f32);
                }
                phase += 1.0;
            }
            best
        };
        // Whether the pulse at the slow lag repeats clearly more strongly
        // than at the fast one: then the slow one is the beat, whatever the
        // grids say. Only on a full envelope: the long lags of a short one
        // are noise.
        let slow_repeats = |fast: usize, slow: usize| -> bool {
            n >= ENV_LEN && raw_at(slow) >= SLOW_REPEATS * raw_at(fast)
        };
        let faster = |l: usize| -> usize {
            for ratio in [2.0f32, 1.5] {
                let h = (l as f32 / ratio).round() as usize;
                if h < lag_min + 1 {
                    continue;
                }
                let fast = peak_in(h - 1, h + 1);
                if acc[fast] >= OCTAVE_CLOSE * acc[l]
                    && grid_mean(refine(fast)) >= FAST_GRID_HOLDS * grid_mean(refine(l))
                    && !slow_repeats(fast, l)
                {
                    return fast;
                }
            }
            l
        };
        // The other way: a slow song with busy eighth notes (Covert Affair,
        // 68 BPM) scores better at the double, just for being nearer 120. If
        // the half tempo's pulse repeats clearly more strongly than this
        // one's, the half is the beat.
        let slower = |l: usize| -> usize {
            if 2 * l > lag_max || !slow_repeats(l, 2 * l) {
                return l;
            }
            peak_in(2 * l - 2, 2 * l + 2)
        };
        let best = slower(faster(peak_in(lag_min, lag_max)));
        if acc[best] <= 0.0 {
            return;
        }

        let mut jumped = false;
        if self.bpm == 0.0 {
            self.bpm = 60.0 * FPS / refine(best);
            jumped = true;
        } else {
            // Keep the current tempo while it still fits nearly as well as the
            // best: follow its own peak, so it can drift with the music.
            let cur = (60.0 * FPS / self.bpm).round() as usize;
            let mine = peak_in(cur.saturating_sub(2), cur + 2);
            let keep = mine == best
                || (acc[mine] >= TEMPO_KEEP * acc[best]
                    && faster(mine) == mine
                    && slower(mine) == mine);
            if keep {
                let follow = 60.0 * FPS / refine(mine);
                self.bpm += 0.3 * (follow - self.bpm);
                self.pending_count = 0;
            } else {
                let new_bpm = 60.0 * FPS / refine(best);
                if self.pending_count > 0 && (new_bpm / self.pending_bpm - 1.0).abs() < 0.04 {
                    self.pending_count += 1;
                } else {
                    self.pending_bpm = new_bpm;
                    self.pending_count = 1;
                }
                if self.pending_count >= 5 {
                    self.bpm = new_bpm;
                    self.pending_count = 0;
                    jumped = true;
                }
            }
        }
        let cur = ((60.0 * FPS / self.bpm).round() as usize).min(max_lag);
        self.bpm_conf = ac[cur].clamp(0.0, 1.0);

        // Beat phase: the comb offset that best matches the recent onsets.
        let period = 60.0 * FPS / self.bpm;
        let last = (n - 1) as f32;
        let at = |pos: f32| -> f32 {
            if pos < 0.0 {
                return 0.0;
            }
            let i = pos.floor() as usize;
            let f = pos - i as f32;
            let a = rect[i.min(n - 1)];
            let b = rect[(i + 1).min(n - 1)];
            a + f * (b - a)
        };
        let mut best_phi = 0.0f32;
        let mut best_v = f32::MIN;
        let mut phi = 0.0f32;
        while phi < period {
            let mut v = 0.0;
            let mut w = 1.0;
            for k in 0..8 {
                v += w * at(last - phi - k as f32 * period);
                w *= 0.85;
            }
            if v > best_v {
                best_v = v;
                best_phi = phi;
            }
            phi += 0.25;
        }
        let grid = (self.frame - 1) as f64 - best_phi as f64;
        let next_grid = grid + period as f64;

        // A second layer against the beat: on a full envelope, at this tempo.
        if jumped {
            self.poly.reset();
            self.poly_on_bar = 0;
        }
        if n >= ENV_LEN {
            let ac_beats = |beats: f32| -> f32 {
                let c = (beats * period).round() as usize;
                (c.saturating_sub(1)..=c + 1)
                    .filter(|&l| l + 1 < n)
                    .map(|l| (l..n).map(|i| y[i] * y[i - l]).sum::<f32>() / (n - l) as f32 / a0)
                    .reduce(f32::max)
                    .unwrap_or(0.0)
            };
            self.poly.update(ac_beats);
            let mut poly = std::mem::take(&mut self.poly);
            poly.place(|pos| self.env_peak(false, pos, 2), grid, period as f64);
            self.poly = poly;
        }
        if jumped || !self.beat_locked {
            self.next_beat = next_grid;
            self.beat_locked = true;
        } else {
            let p = period as f64;
            let mut diff = next_grid - self.next_beat;
            diff -= p * (diff / p).round();
            self.next_beat += 0.35 * diff;
        }
    }

    /// A tuning-corrected pitch-class profile of the last 8192 samples.
    fn chroma_frame(&mut self) -> Option<[f32; 12]> {
        self.load(CHROMA_WIN, true);
        self.chroma_fft
            .process_with_scratch(&mut self.fft_buf, &mut self.scratch);
        let n = CHROMA_WIN as f32;
        let bmin = (50.0 * n / SR).ceil() as usize;
        let bmax = (2100.0 * n / SR) as usize;
        for b in 0..=bmax + 12 {
            self.mags[b] = self.fft_buf[b].norm();
        }
        for b in 0..=bmax + 12 {
            self.prefix[b + 1] = self.prefix[b] + self.mags[b];
        }
        let m = &self.mags;
        let avg = |b: usize| -> f32 {
            let lo = b.saturating_sub(10);
            let hi = b + 11;
            (self.prefix[hi] - self.prefix[lo]) / (hi - lo) as f32
        };

        let mut c = [0.0f32; 12];
        let (mut zr, mut zi) = (0.0f32, 0.0f32);
        for b in bmin..bmax {
            let a = avg(b);
            if !(m[b] > m[b - 1] && m[b] >= m[b + 1] && m[b] > 1.5 * a && m[b] > 1e-3) {
                continue;
            }
            let (la, lb, lc) = ((m[b - 1] + 1e-9).ln(), m[b].ln(), (m[b + 1] + 1e-9).ln());
            let den = la - 2.0 * lb + lc;
            let delta = if den.abs() > 1e-9 {
                (0.5 * (la - lc) / den).clamp(-0.5, 0.5)
            } else {
                0.0
            };
            let f = (b as f32 + delta) * SR / n;
            let midi_raw = 69.0 + 12.0 * (f / 440.0).log2();
            let strength = (m[b] - a).sqrt();
            let ph = 2.0 * PI * (midi_raw - midi_raw.round());
            zr += strength * ph.cos();
            zi += strength * ph.sin();

            let midi = midi_raw - self.tuning;
            let r = midi.round();
            let dev = midi - r;
            let shape = (PI * dev).cos().powi(2);
            let register = (-0.5 * ((midi - 60.0) / 18.0).powi(2)).exp();
            let pc = (r as i32).rem_euclid(12) as usize;
            c[pc] += strength * shape * register;
        }
        self.tuning_z.0 = 0.98 * self.tuning_z.0 + 0.02 * zr;
        self.tuning_z.1 = 0.98 * self.tuning_z.1 + 0.02 * zi;
        self.tuning = self.tuning_z.1.atan2(self.tuning_z.0) / (2.0 * PI);

        let cmax = c.iter().cloned().fold(0.0, f32::max);
        if cmax <= 0.0 {
            return None;
        }
        c.iter_mut().for_each(|v| *v /= cmax);
        Some(c)
    }

    /// Fold one chroma frame into the chord, key and meter averages.
    fn apply_chroma(&mut self, c: [f32; 12], events: &mut Vec<Event>) {
        // The 8192-sample window is centred ~16 onset frames back.
        self.chroma_hist
            .push_back((self.frame.saturating_sub(16), c));
        if self.chroma_hist.len() > 200 {
            self.chroma_hist.pop_front();
        }

        let a_short = CHROMA_DT / CHORD_TAU;
        self.chroma_frames += 1;
        let a_long = (CHROMA_DT / KEY_TAU).max(1.0 / self.chroma_frames as f32);
        for (i, &ci) in c.iter().enumerate() {
            self.short[i] += a_short * (ci - self.short[i]);
            self.long[i] += a_long * (ci - self.long[i]);
            self.whole[i] += ci;
        }
        let smax = self.short.iter().cloned().fold(1e-9, f32::max);
        for i in 0..12 {
            self.chroma[i] = self.short[i] / smax;
        }

        self.update_key(events);
        self.update_chord();
    }

    fn update_home(&mut self) {
        let mut scores = [0.0f32; 24];
        for t in 0..12 {
            scores[t] = pearson(&self.whole, &MAJOR, t);
            scores[t + 12] = pearson(&self.whole, &MINOR, t);
        }
        let (bi, bs) = argmax(&scores);
        let second = scores
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != bi)
            .map(|(_, v)| *v)
            .fold(f32::MIN, f32::max);
        self.home_conf = (bs - second).max(0.0);
        if self.active >= KEY_FIRST {
            self.home = Some(Key::from_index(bi));
        }
    }

    fn update_key(&mut self, events: &mut Vec<Event>) {
        self.update_home();
        for t in 0..12 {
            self.scores[t] = pearson(&self.long, &MAJOR, t);
            self.scores[t + 12] = pearson(&self.long, &MINOR, t);
        }
        let (bi, bs) = argmax(&self.scores);
        let second = self
            .scores
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != bi)
            .map(|(_, v)| *v)
            .fold(f32::MIN, f32::max);
        self.key_conf = (bs - second).max(0.0);
        let best = Key::from_index(bi);

        match self.key {
            None => {
                if self.active >= KEY_FIRST {
                    self.key = Some(best);
                    events.push(Event::KeyChange {
                        key: best,
                        at: self.started_at,
                    });
                }
            }
            Some(cur) if cur != best => {
                if self.candidate == Some(best) {
                    if self.active - self.candidate_active >= KEY_HOLD
                        && bs - self.scores[cur.index()] > 0.03
                    {
                        self.key = Some(best);
                        self.candidate = None;
                        let at = self.candidate_time.max(self.started_at);
                        events.push(Event::KeyChange { key: best, at });
                    }
                } else {
                    self.candidate = Some(best);
                    self.candidate_active = self.active;
                    self.candidate_time = self.time() - KEY_LAG;
                }
            }
            _ => self.candidate = None,
        }
    }

    fn update_chord(&mut self) {
        let norm = self.short.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm <= 1e-9 {
            return;
        }
        let sim = |k: Key| -> f32 {
            let third = if k.minor { 3 } else { 4 };
            let t = k.tonic as usize;
            (self.short[t] + self.short[(t + third) % 12] + self.short[(t + 7) % 12])
                / (norm * 3f32.sqrt())
        };
        let mut best = Key::new(0, false);
        let mut best_s = f32::MIN;
        for i in 0..24 {
            let k = Key::from_index(i);
            let s = sim(k);
            if s > best_s {
                best_s = s;
                best = k;
            }
        }
        if best_s < 0.62 {
            self.chord = None;
            self.chord_conf = best_s.max(0.0);
            return;
        }
        match self.chord {
            Some(cur) if cur != best && best_s < sim(cur) + 0.02 => {
                self.chord_conf = sim(cur);
            }
            _ => {
                self.chord = Some(best);
                self.chord_conf = best_s;
            }
        }
    }
}

fn pearson(x: &[f32; 12], profile: &[f32; 12], tonic: usize) -> f32 {
    let mx = x.iter().sum::<f32>() / 12.0;
    let mp = profile.iter().sum::<f32>() / 12.0;
    let (mut sxy, mut sxx, mut syy) = (0.0, 0.0, 0.0);
    for pc in 0..12 {
        let a = x[pc] - mx;
        let b = profile[(pc + 12 - tonic) % 12] - mp;
        sxy += a * b;
        sxx += a * a;
        syy += b * b;
    }
    if sxx <= 1e-12 {
        0.0
    } else {
        sxy / (sxx * syy).sqrt()
    }
}

fn argmax(v: &[f32]) -> (usize, f32) {
    v.iter().cloned().enumerate().fold(
        (0, f32::MIN),
        |(bi, bv), (i, x)| if x > bv { (i, x) } else { (bi, bv) },
    )
}

#[cfg(test)]
pub mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> f32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
        }
    }

    fn midi_hz(m: f32) -> f32 {
        440.0 * 2f32.powf((m - 69.0) / 12.0)
    }

    fn tone(buf: &mut [f32], start: usize, len: usize, midi: f32, amp: f32) {
        let f = midi_hz(midi);
        for i in 0..len.min(buf.len().saturating_sub(start)) {
            let t = i as f32 / SR;
            let env = (t / 0.01).min(1.0) * (-t * 1.5).exp();
            let ph = 2.0 * PI * f * t;
            buf[start + i] +=
                amp * env * (ph.sin() + 0.5 * (2.0 * ph).sin() + 0.25 * (3.0 * ph).sin());
        }
    }

    fn drums(buf: &mut [f32], start: usize, backbeat: bool, rng: &mut Rng) {
        let len = (0.15 * SR) as usize;
        let mut ph = 0.0f32;
        for i in 0..len.min(buf.len().saturating_sub(start)) {
            let t = i as f32 / SR;
            let f = 50.0 + 70.0 * (-t * 30.0).exp();
            ph += 2.0 * PI * f / SR;
            let mut v = 0.6 * (-t * 25.0).exp() * ph.sin();
            if t < 0.005 {
                v += 0.3 * rng.next();
            }
            if backbeat {
                v += 0.25 * (-t * 40.0).exp() * rng.next();
            }
            buf[start + i] += v;
        }
    }

    /// Chords as (root pitch class, minor), two beats each, looped.
    pub fn render(chords: &[(u8, bool)], bpm: f32, seconds: f32, detune: f32) -> Vec<f32> {
        let n = (seconds * SR) as usize;
        let mut buf = vec![0.0f32; n];
        let mut rng = Rng(7);
        let beat = (60.0 / bpm * SR) as usize;
        let mut b = 0usize;
        while b * beat < n {
            drums(&mut buf, b * beat, b % 2 == 1, &mut rng);
            if b % 2 == 0 {
                let (root, minor) = chords[(b / 2) % chords.len()];
                let r = root as f32 + detune;
                let len = 2 * beat;
                tone(&mut buf, b * beat, len, 36.0 + r, 0.12);
                for iv in [0.0, if minor { 3.0 } else { 4.0 }, 7.0] {
                    let mut m = 55.0 + ((r + iv - 7.0).rem_euclid(12.0));
                    if m < 57.0 {
                        m += 12.0;
                    }
                    tone(&mut buf, b * beat, len, m, 0.08);
                }
            }
            b += 1;
        }
        buf
    }

    fn noise_hit(buf: &mut [f32], start: usize, amp: f32, decay: f32, rng: &mut Rng) {
        let len = (0.08 * SR) as usize;
        for i in 0..len.min(buf.len().saturating_sub(start)) {
            let t = i as f32 / SR;
            buf[start + i] += amp * (-t * decay).exp() * rng.next();
        }
    }

    fn kick(buf: &mut [f32], start: usize, amp: f32) {
        let len = (0.15 * SR) as usize;
        let mut ph = 0.0f32;
        for i in 0..len.min(buf.len().saturating_sub(start)) {
            let t = i as f32 / SR;
            ph += 2.0 * PI * (50.0 + 70.0 * (-t * 30.0).exp()) / SR;
            buf[start + i] += amp * (-t * 25.0).exp() * ph.sin();
        }
    }

    /// Bars of `beats` beats: a new chord, bass note and kick on each
    /// downbeat, a snare on the stressed beats, lighter chord stabs on the
    /// others, and hats dividing each beat in two or (compound) three.
    pub fn render_meter(beats: usize, compound: bool, bpm: f32, seconds: f32) -> Vec<f32> {
        const PROG: [(u8, bool); 4] = [(7, false), (0, false), (2, false), (4, true)];
        let n = (seconds * SR) as usize;
        let mut buf = vec![0.0f32; n];
        let mut rng = Rng(11);
        let beat = (60.0 / bpm * SR) as usize;
        let snare: &[usize] = match beats {
            2 => &[1],
            3 => &[],
            4 => &[1, 3],
            5 => &[3],
            6 => &[3],
            _ => &[2, 4, 6],
        };
        let mut b = 0usize;
        while b * beat < n {
            let pos = b % beats;
            let bar = b / beats;
            let (root, minor) = PROG[bar % PROG.len()];
            let at = b * beat;
            if pos == 0 {
                kick(&mut buf, at, 0.7);
                tone(&mut buf, at, beats * beat, 36.0 + root as f32, 0.14);
            } else if snare.contains(&pos) {
                noise_hit(&mut buf, at, 0.3, 35.0, &mut rng);
            }
            let chord_amp = if pos == 0 { 0.07 } else { 0.035 };
            for iv in [0.0, if minor { 3.0 } else { 4.0 }, 7.0] {
                let mut m = 55.0 + ((root as f32 + iv - 7.0).rem_euclid(12.0));
                if m < 57.0 {
                    m += 12.0;
                }
                tone(&mut buf, at, beat, m, chord_amp);
            }
            let subs = if compound { 3 } else { 2 };
            for k in 0..subs {
                noise_hit(
                    &mut buf,
                    at + k * beat / subs,
                    if k == 0 { 0.12 } else { 0.06 },
                    120.0,
                    &mut rng,
                );
            }
            b += 1;
        }
        buf
    }

    fn meter_of(
        beats: usize,
        compound: bool,
        bpm: f32,
    ) -> (Option<Meter>, f32, Vec<Option<u8>>, (f32, f32)) {
        let mut a = Analyzer::new();
        let mut ev = Vec::new();
        run(&mut a, &render_meter(beats, compound, bpm, 45.0), &mut ev);
        let bars = ev
            .iter()
            .filter_map(|e| match e {
                Event::Beat { bar, .. } => Some(*bar),
                _ => None,
            })
            .collect();
        (a.meter(), a.bpm, bars, a.meter.subdivision())
    }

    #[test]
    fn meter_on_audio() {
        let cases = [
            (4, false, 112.0, "4/4"),
            (3, false, 138.0, "3/4"),
            (5, false, 120.0, "5/4"),
            (7, false, 132.0, "7/8"),
            (2, true, 100.0, "6/8"),
        ];
        let mut report = Vec::new();
        for (beats, compound, bpm, want) in cases {
            let (m, got_bpm, bars, sub) = meter_of(beats, compound, bpm);
            let got = m.map(|m| m.signature()).unwrap_or_else(|| "none".into());
            let tail: Vec<_> = bars.iter().rev().take(beats * 2).rev().collect();
            report.push(format!(
                "{want}: got {got} at {got_bpm:.1} BPM, last bars {tail:?} sub {:?}",
                sub
            ));
        }
        let ok = report
            .iter()
            .zip(cases)
            .all(|(r, c)| r.starts_with(&format!("{}: got {} ", c.3, c.3)));
        assert!(ok, "\n{}", report.join("\n"));
    }

    fn run(a: &mut Analyzer, audio: &[f32], events: &mut Vec<Event>) {
        for hop in audio.chunks_exact(HOP) {
            a.process(hop, events);
        }
    }

    fn keys(events: &[Event]) -> Vec<(Key, f64)> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::KeyChange { key, at } => Some((*key, *at)),
                _ => None,
            })
            .collect()
    }

    const G_MAJOR: [(u8, bool); 4] = [(7, false), (0, false), (2, false), (7, false)];
    const A_MAJOR: [(u8, bool); 4] = [(9, false), (2, false), (4, false), (9, false)];
    const A_MINOR: [(u8, bool); 4] = [(9, true), (2, true), (4, false), (9, true)];

    #[test]
    fn finds_key_and_tempo() {
        let mut a = Analyzer::new();
        let mut ev = Vec::new();
        run(&mut a, &render(&G_MAJOR, 120.0, 30.0, 0.0), &mut ev);
        assert_eq!(a.key, Some(Key::new(7, false)), "scores {:?}", a.scores);
        assert!((a.bpm - 120.0).abs() < 2.0, "bpm {}", a.bpm);
        let beats = ev
            .iter()
            .filter(|e| matches!(e, Event::Beat { .. }))
            .count();
        assert!((45..=55).contains(&beats), "beats {beats}");
    }

    #[test]
    fn follows_a_lift_from_g_to_a() {
        let mut a = Analyzer::new();
        let mut ev = Vec::new();
        run(&mut a, &render(&G_MAJOR, 120.0, 40.0, 0.0), &mut ev);
        run(&mut a, &render(&A_MAJOR, 120.0, 30.0, 0.0), &mut ev);
        let k = keys(&ev);
        assert_eq!(k.first().map(|x| x.0), Some(Key::new(7, false)), "{k:?}");
        assert_eq!(k.last().map(|x| x.0), Some(Key::new(9, false)), "{k:?}");
        let change = k.last().unwrap().1;
        assert!((36.0..=48.0).contains(&change), "change dated {change}");
    }

    #[test]
    fn home_key_stays_while_the_key_wanders() {
        // C# minor, with excursions to its relative major and its dominant
        // minor, the way a prelude wanders before coming home.
        const CSM: [(u8, bool); 4] = [(1, true), (6, true), (8, false), (1, true)];
        const E: [(u8, bool); 4] = [(4, false), (9, false), (11, false), (4, false)];
        const GSM: [(u8, bool); 4] = [(8, true), (1, true), (3, false), (8, true)];
        let mut a = Analyzer::new();
        let mut ev = Vec::new();
        run(&mut a, &render(&CSM, 80.0, 30.0, 0.0), &mut ev);
        assert_eq!(a.home, Some(Key::new(1, true)));
        run(&mut a, &render(&E, 80.0, 20.0, 0.0), &mut ev);
        assert_eq!(
            a.key,
            Some(Key::new(4, false)),
            "the key follows the excursion"
        );
        assert_eq!(a.home, Some(Key::new(1, true)), "home stays");
        run(&mut a, &render(&GSM, 80.0, 15.0, 0.0), &mut ev);
        run(&mut a, &render(&CSM, 80.0, 20.0, 0.0), &mut ev);
        assert_eq!(a.home, Some(Key::new(1, true)), "home after the round trip");
        assert_eq!(a.key, Some(Key::new(1, true)));
    }

    #[test]
    fn minor_key() {
        let mut a = Analyzer::new();
        let mut ev = Vec::new();
        run(&mut a, &render(&A_MINOR, 96.0, 30.0, 0.0), &mut ev);
        assert_eq!(a.key, Some(Key::new(9, true)), "scores {:?}", a.scores);
        assert!((a.bpm - 96.0).abs() < 2.0, "bpm {}", a.bpm);
    }

    #[test]
    fn tolerates_detuning_and_fast_tempo() {
        let mut a = Analyzer::new();
        let mut ev = Vec::new();
        run(&mut a, &render(&G_MAJOR, 140.0, 30.0, 0.35), &mut ev);
        assert_eq!(
            a.key,
            Some(Key::new(7, false)),
            "tuning {} scores {:?}",
            a.tuning,
            a.scores
        );
        assert!((a.bpm - 140.0).abs() < 2.5, "bpm {}", a.bpm);
    }

    #[test]
    fn beat_delay_shifts_beats() {
        let audio = render(&G_MAJOR, 120.0, 20.0, 0.0);
        let beat_frames = |delay: f32| -> Vec<u64> {
            let mut a = Analyzer::new();
            a.beat_delay = delay;
            let mut out = Vec::new();
            let mut ev = Vec::new();
            for (i, hop) in audio.chunks_exact(HOP).enumerate() {
                a.process(hop, &mut ev);
                for e in ev.drain(..) {
                    if matches!(e, Event::Beat { .. }) {
                        out.push(i as u64);
                    }
                }
            }
            out
        };
        let (a, b) = (beat_frames(0.0), beat_frames(0.2));
        let shift = (0.2 * FPS).round() as i64;
        let late = a.iter().rev().take(10).zip(b.iter().rev().take(10));
        for (x, y) in late {
            let d = *y as i64 - *x as i64;
            assert!((d - shift).abs() <= 1, "shift {d} frames, expected {shift}");
        }
    }

    #[test]
    fn silence_names_nothing() {
        let mut a = Analyzer::new();
        let mut ev = Vec::new();
        run(&mut a, &vec![0.0; (10.0 * SR) as usize], &mut ev);
        assert!(ev.is_empty());
        assert!(a.key.is_none() && a.bpm == 0.0 && a.silent());
    }

    #[test]
    fn reset_forgets_the_song() {
        let mut a = Analyzer::new();
        let mut ev = Vec::new();
        run(&mut a, &render(&G_MAJOR, 120.0, 20.0, 0.0), &mut ev);
        a.reset();
        assert!(a.key.is_none() && a.bpm == 0.0);
        ev.clear();
        run(&mut a, &render(&A_MINOR, 100.0, 25.0, 0.0), &mut ev);
        assert_eq!(a.key, Some(Key::new(9, true)));
        assert_eq!(keys(&ev).len(), 1);
    }
}
