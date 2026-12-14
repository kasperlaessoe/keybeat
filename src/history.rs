//! What was played and what key it was in: the song being analysed now and
//! the last few before it, kept in a JSON file so the bar can show them
//! after a restart.

use keybeat::{Key, Meter};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// A key change during a song shorter than this is treated as noise.
const MIN_SEGMENT: f32 = 10.0;
/// Changes within this many seconds of the first key are corrections of an
/// early guess, not modulations.
const SETTLE: f32 = 12.0;
/// A song needs this much analysed sound to be kept.
const MIN_ANALYZED: f32 = 15.0;
/// Coming back to the song at the top of the history within this many
/// seconds continues that entry instead of starting a new one.
const RESUME_WINDOW: u64 = 180;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct KeyMark {
    pub tonic: u8,
    pub minor: bool,
    /// Position in the song, seconds.
    pub at: f32,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct HomeKey {
    pub tonic: u8,
    pub minor: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MeterName {
    pub beats: u8,
    pub compound: bool,
    /// "4/4", "3/4", "6/8"...
    pub signature: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Entry {
    pub id: String,
    pub artist: String,
    pub title: String,
    pub player: String,
    /// Unix seconds.
    pub started: u64,
    pub updated: u64,
    /// Seconds of sound analysed.
    pub analyzed: f32,
    pub bpm: f32,
    pub keys: Vec<KeyMark>,
    /// The key of the song as a whole.
    pub home: Option<HomeKey>,
    pub meter: Option<MeterName>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct FileFormat {
    version: u32,
    entries: Vec<Entry>,
}

pub struct Track {
    pub entry: Entry,
    raw: Vec<KeyMark>,
    bpms: Vec<f32>,
    analyzed_before: f32,
    start_pos: f32,
    start_time: f64,
}

impl Track {
    fn position(&self, stream_time: f64) -> f32 {
        (self.start_pos as f64 + (stream_time - self.start_time)).max(0.0) as f32
    }
}

pub struct History {
    path: Option<PathBuf>,
    keep: usize,
    pub entries: Vec<Entry>,
    pub current: Option<Track>,
    dirty: bool,
    last_save: Instant,
    /// Bumped whenever `entries` changes, so the caller knows to resend it.
    pub revision: u64,
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Drop control characters and cap the length of text that came from a
/// media player.
pub fn clean(s: &str, max: usize) -> String {
    let s: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let s = s.trim();
    if s.chars().count() > max {
        let mut t: String = s.chars().take(max - 1).collect();
        t.push('…');
        t
    } else {
        s.to_string()
    }
}

fn same(a: &KeyMark, b: &KeyMark) -> bool {
    a.tonic == b.tonic && a.minor == b.minor
}

/// Turn the raw key decisions into the key timeline worth showing.
/// `end` is the song position where listening stopped, once the song is over.
pub fn summarize(raw: &[KeyMark], end: Option<f32>) -> Vec<KeyMark> {
    let Some(first) = raw.first() else {
        return Vec::new();
    };
    let settle = first.at + SETTLE;
    let initial = raw
        .iter()
        .take_while(|m| m.at <= settle)
        .last()
        .unwrap_or(first);
    let mut out = vec![KeyMark {
        at: first.at,
        ..*initial
    }];
    out.extend(raw.iter().filter(|m| m.at > settle).copied());
    loop {
        out.dedup_by(|b, a| same(a, b));
        let n = out.len();
        let blip = (1..n.saturating_sub(1)).find(|&i| out[i + 1].at - out[i].at < MIN_SEGMENT);
        if let Some(i) = blip {
            out.remove(i);
            continue;
        }
        if let Some(end) = end {
            if n > 1 && end - out[n - 1].at < MIN_SEGMENT * 0.8 {
                out.pop();
                continue;
            }
        }
        break;
    }
    out
}

fn median(v: &[f32]) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    s[s.len() / 2]
}

impl History {
    pub fn load(path: Option<PathBuf>, keep: usize) -> History {
        let entries = path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<FileFormat>(&b).ok())
            .map(|f| f.entries)
            .unwrap_or_default()
            .into_iter()
            .map(|mut e| {
                e.id = clean(&e.id, 400);
                e.artist = clean(&e.artist, 200);
                e.title = clean(&e.title, 200);
                e.player = clean(&e.player, 64);
                e.keys.truncate(32);
                e.keys.retain(|k| k.tonic < 12 && k.at.is_finite());
                e.home = e.home.filter(|k| k.tonic < 12);
                e.meter = e.meter.filter(|m| (2..=7).contains(&m.beats));
                e
            })
            .take(keep)
            .collect();
        History {
            path,
            keep,
            entries,
            current: None,
            dirty: false,
            last_save: Instant::now(),
            revision: 1,
        }
    }

    /// A new song started (or the analyser came back to one). Returns true
    /// when the analysis should start over.
    pub fn begin(
        &mut self,
        id: &str,
        pos: f32,
        player: &str,
        artist: &str,
        title: &str,
        t: f64,
    ) -> bool {
        let id = clean(id, 400);
        if id.is_empty() {
            return false;
        }
        if self.current.as_ref().is_some_and(|c| c.entry.id == id) {
            return false;
        }
        self.finish(t);
        let pos = if pos.is_finite() {
            pos.clamp(0.0, 86_400.0)
        } else {
            0.0
        };
        let resume = self
            .entries
            .first()
            .is_some_and(|e| e.id == id && now().saturating_sub(e.updated) < RESUME_WINDOW);
        let (entry, raw, bpms, before) = if resume {
            let e = self.entries.remove(0);
            self.revision += 1;
            let raw = e.keys.clone();
            let bpms = if e.bpm > 0.0 {
                vec![e.bpm; 20]
            } else {
                Vec::new()
            };
            let before = e.analyzed;
            (e, raw, bpms, before)
        } else {
            let e = Entry {
                id,
                artist: clean(artist, 200),
                title: clean(title, 200),
                player: clean(player, 64),
                started: now(),
                updated: now(),
                ..Default::default()
            };
            (e, Vec::new(), Vec::new(), 0.0)
        };
        self.current = Some(Track {
            entry,
            raw,
            bpms,
            analyzed_before: before,
            start_pos: pos,
            start_time: t,
        });
        true
    }

    /// The analysis was started over on the same song.
    pub fn restart(&mut self, t: f64) {
        if let Some(c) = self.current.as_mut() {
            c.start_pos = c.position(t);
            c.start_time = t;
            c.analyzed_before = 0.0;
            c.raw.clear();
            c.bpms.clear();
            c.entry.keys.clear();
            c.entry.analyzed = 0.0;
            c.entry.bpm = 0.0;
            c.entry.home = None;
            c.entry.meter = None;
        }
    }

    pub fn key_change(&mut self, key: Key, at: f64) {
        if let Some(c) = self.current.as_mut() {
            if c.raw.len() < 256 {
                let at = c.position(at);
                c.raw.push(KeyMark {
                    tonic: key.tonic,
                    minor: key.minor,
                    at,
                });
                c.entry.keys = summarize(&c.raw, None);
                self.dirty = true;
            }
        }
    }

    /// Called a few times a second with the analyser's state.
    pub fn tick(
        &mut self,
        active: f32,
        bpm: f32,
        bpm_conf: f32,
        home: Option<Key>,
        meter: Option<Meter>,
    ) {
        let Some(c) = self.current.as_mut() else {
            return;
        };
        if let Some(m) = meter {
            c.entry.meter = Some(MeterName {
                beats: m.beats,
                compound: m.compound,
                signature: m.signature(),
            });
        }
        // A resumed song keeps its earlier home key until the new analysis has one.
        if let Some(k) = home {
            c.entry.home = Some(HomeKey {
                tonic: k.tonic,
                minor: k.minor,
            });
        }
        c.entry.analyzed = c.analyzed_before + active;
        if bpm > 0.0 && bpm_conf > 0.1 && active > 8.0 && c.bpms.len() < 8000 {
            c.bpms.push(bpm);
        }
        c.entry.bpm = (median(&c.bpms) * 10.0).round() / 10.0;
        c.entry.updated = now();
        self.dirty = true;
        if self.last_save.elapsed().as_secs() >= 15 {
            self.save();
        }
    }

    /// Move the current song into the history (if there was enough of it).
    pub fn finish(&mut self, t: f64) {
        let Some(mut c) = self.current.take() else {
            return;
        };
        let end = c.position(t);
        c.entry.keys = summarize(&c.raw, Some(end));
        if c.entry.analyzed >= MIN_ANALYZED && !c.entry.keys.is_empty() {
            self.entries.insert(0, c.entry);
            self.entries.truncate(self.keep);
            self.revision += 1;
        }
        self.dirty = true;
        self.save();
    }

    fn kept_current(&self) -> Option<&Entry> {
        self.current
            .as_ref()
            .map(|c| &c.entry)
            .filter(|e| e.analyzed >= MIN_ANALYZED && !e.keys.is_empty())
    }

    pub fn save(&mut self) {
        self.last_save = Instant::now();
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let Some(path) = self.path.as_ref() else {
            return;
        };
        let mut entries: Vec<Entry> = self.kept_current().into_iter().cloned().collect();
        entries.extend(self.entries.iter().cloned());
        entries.truncate(self.keep);
        let file = FileFormat {
            version: 1,
            entries,
        };
        let Ok(json) = serde_json::to_vec_pretty(&file) else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(tonic: u8, at: f32) -> KeyMark {
        KeyMark {
            tonic,
            minor: false,
            at,
        }
    }

    #[test]
    fn early_guess_is_a_correction() {
        let s = summarize(&[m(4, 0.0), m(7, 6.0), m(9, 100.0)], Some(180.0));
        assert_eq!(s, vec![m(7, 0.0), m(9, 100.0)]);
    }

    #[test]
    fn blips_are_dropped_and_merged() {
        let s = summarize(
            &[m(7, 0.0), m(2, 50.0), m(7, 55.0), m(9, 120.0)],
            Some(200.0),
        );
        assert_eq!(s, vec![m(7, 0.0), m(9, 120.0)]);
    }

    #[test]
    fn a_change_right_at_the_end_is_dropped() {
        let s = summarize(&[m(7, 0.0), m(9, 175.0)], Some(180.0));
        assert_eq!(s, vec![m(7, 0.0)]);
        // ...but kept while the song is still playing.
        assert_eq!(summarize(&[m(7, 0.0), m(9, 175.0)], None).len(), 2);
    }

    #[test]
    fn clean_strips_control_and_caps() {
        assert_eq!(clean("a\u{0}b\nc", 10), "a b c");
        assert_eq!(clean("abcdef", 4), "abc…");
        assert_eq!(clean("<img src=x>", 40), "<img src=x>");
    }

    #[test]
    fn keeps_last_n_and_resumes() {
        let dir = std::env::temp_dir().join(format!("keybeat-test-{}", std::process::id()));
        let path = dir.join("h.json");
        let mut h = History::load(Some(path.clone()), 3);
        for i in 0..5 {
            h.begin(
                &format!("id{i}"),
                0.0,
                "spotify",
                "Artist",
                &format!("Song {i}"),
                i as f64 * 100.0,
            );
            h.key_change(Key::new(7, false), i as f64 * 100.0);
            h.tick(30.0, 120.0, 0.5, Some(Key::new(7, false)), None);
        }
        h.finish(500.0);
        assert_eq!(h.entries.len(), 3);
        assert_eq!(h.entries[0].title, "Song 4");
        let h2 = History::load(Some(path.clone()), 3);
        assert_eq!(h2.entries.len(), 3);
        assert_eq!(h2.entries[0].bpm, 120.0);
        assert_eq!(
            h2.entries[0].home,
            Some(HomeKey {
                tonic: 7,
                minor: false
            })
        );
        let mut h2 = h2;
        assert!(h2.begin("id4", 60.0, "spotify", "Artist", "Song 4", 0.0));
        assert_eq!(
            h2.entries.len(),
            2,
            "the song came back off the list to continue"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
