//! Live musical key, chord, tempo and beat detection from streaming audio.
//!
//! Feed mono `f32` samples at [`SR`] Hz in blocks of [`HOP`] to an
//! [`Analyzer`]; it reports beats and key changes as [`Event`]s while it
//! goes, and keeps the current tempo, key, chord and chroma in its fields.
//! Everything is incremental: there is no whole-track pass, so it can follow
//! a song as it plays, including a modulation from G to A halfway through.
//!
//! ```
//! use keybeat::{Analyzer, Event, HOP, SR};
//!
//! let mut analyzer = Analyzer::new();
//! let mut events = Vec::new();
//! // Ten seconds of a 440 Hz tone stands in for your audio.
//! let audio: Vec<f32> = (0..SR as usize * 10)
//!     .map(|i| 0.2 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / SR).sin())
//!     .collect();
//! for block in audio.chunks_exact(HOP) {
//!     analyzer.process(block, &mut events);
//!     for event in events.drain(..) {
//!         if let Event::KeyChange { key, at } = event {
//!             println!("key {}{} from {at:.1} s", key.tonic, if key.minor { "m" } else { "" });
//!         }
//!     }
//! }
//! println!("tempo {:.1} BPM, chord {:?}", analyzer.bpm, analyzer.chord);
//! ```
//!
//! Tempo comes from a spectral-flux onset envelope (autocorrelation with a
//! prior around 120 BPM, then a phase-locked beat grid); key from a
//! tuning-corrected, peak-picked chromagram correlated with the
//! Krumhansl-Kessler profiles; chord from major/minor triad templates.

pub mod dsp;
pub mod features;
pub mod meter;
pub mod poly;

pub use dsp::{Analyzer, Event, FPS, FRONT_VERSION, Features, HOP, Key, SR};
pub use meter::Meter;
pub use poly::Poly;
