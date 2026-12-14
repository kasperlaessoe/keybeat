//! Replays real songs' saved features through the analysis and checks the
//! tempo, the meter, that the bar count never skips, and the polyrhythm (or
//! that there is none). The songs are the
//! openly licensed ones in tests/data, plus, on a machine that has them,
//! private ones in clips/ (git-ignored; same songs.json format).

use keybeat::features::read_features;
use keybeat::{Analyzer, Event, FPS};
use serde_json::Value;
use std::path::{Path, PathBuf};

struct Run {
    /// (seconds, bpm) every 5 s.
    bpm: Vec<(f32, f32)>,
    /// Bar position of every beat.
    bars: Vec<Option<u8>>,
    signature: Option<String>,
    /// The polyrhythm every 5 s, in lowest terms.
    poly: Vec<(f32, Option<(u8, u8)>)>,
    /// The first polyrhythm named, any time.
    first_poly: Option<(f32, (u8, u8))>,
}

fn lowest(beats: u8, against: u8) -> (u8, u8) {
    let mut g = (beats, against);
    while g.1 != 0 {
        g = (g.1, g.0 % g.1);
    }
    (beats / g.0, against / g.0)
}

fn replay(path: &Path) -> Run {
    let file = std::fs::File::open(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let feats = read_features(std::io::BufReader::new(file))
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut a = Analyzer::new();
    let mut ev = Vec::new();
    let mut run = Run {
        bpm: Vec::new(),
        bars: Vec::new(),
        signature: None,
        poly: Vec::new(),
        first_poly: None,
    };
    let every = (5.0 * FPS) as usize;
    for (i, f) in feats.iter().enumerate() {
        a.process_features(f, &mut ev);
        for e in ev.drain(..) {
            if let Event::Beat { bar, .. } = e {
                run.bars.push(bar);
            }
        }
        let t = (i + 1) as f32 / FPS;
        let poly = a.poly().map(|p| lowest(p.beats, p.against));
        if let (None, Some(p)) = (run.first_poly, poly) {
            run.first_poly = Some((t, p));
        }
        if (i + 1) % every == 0 {
            run.bpm.push((t, a.bpm));
            run.poly.push((t, poly));
        }
    }
    run.signature = a.meter().map(|m| m.signature());
    run
}

/// Each song with the folder its features are in.
fn songs() -> Vec<(PathBuf, Value)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut out = Vec::new();
    for dir in [root.join("tests/data"), root.join("clips")] {
        let Ok(text) = std::fs::read_to_string(dir.join("songs.json")) else {
            continue;
        };
        let list: Vec<Value> = serde_json::from_str(&text).expect("songs.json");
        out.extend(list.into_iter().map(|s| (dir.clone(), s)));
    }
    out
}

/// Beats in a bar and whether they divide in three: "6/8" is (2, true),
/// "7/8" and "7/4" are both (7, false): the analysis hears beats, not how
/// they're written. None for anything else.
fn beats_in_bar(sig: &str) -> Option<(u32, bool)> {
    let (n, d) = sig.split_once('/')?;
    let (n, d): (u32, u32) = (n.parse().ok()?, d.parse().ok()?);
    Some(if d == 8 && n % 3 == 0 && n > 3 {
        (n / 3, true)
    } else {
        (n, false)
    })
}

/// What's wrong with this song's analysis, if anything.
fn problems((dir, song): &(PathBuf, Value)) -> Vec<String> {
    let title = song["title"].as_str().unwrap_or("?");
    let want_bpm = song["bpm"].as_f64().expect("bpm") as f32;
    // No meter for a song that is only a polyrhythm.
    let want_meter = song["meter"].as_str();
    let want_poly = song["poly"].as_str().map(|p| {
        let (a, b) = p.split_once(':').expect("poly like 3:2");
        lowest(a.parse().unwrap(), b.parse().unwrap())
    });
    let run = replay(&dir.join(song["file"].as_str().expect("file")));
    let mut out = Vec::new();

    // Tempo: right from 10 s on, never at half or double.
    for &(t, bpm) in run.bpm.iter().filter(|(t, _)| *t >= 10.0) {
        if (bpm / want_bpm - 1.0).abs() > 0.04 {
            out.push(format!("{t:.0} s: {bpm:.1} BPM, want {want_bpm}"));
        }
    }
    // A polyrhythm: named by 45 s and kept from then on; otherwise never.
    match want_poly {
        None => {
            if let Some((t, (a, b))) = run.first_poly {
                out.push(format!("{t:.0} s: names a polyrhythm {a}:{b}"));
            }
        }
        Some(w) => {
            for &(t, p) in run.poly.iter().filter(|(t, _)| *t >= 45.0) {
                if p != Some(w) {
                    out.push(format!("{t:.0} s: polyrhythm {p:?}, want {w:?}"));
                }
            }
        }
    }
    let Some(want_meter) = want_meter else {
        return out.into_iter().map(|p| format!("{title}: {p}")).collect();
    };
    let want = beats_in_bar(want_meter);
    if want.is_none() || run.signature.as_deref().and_then(beats_in_bar) != want {
        out.push(format!("meter {:?}, want {want_meter}", run.signature));
    }
    // Once the bar is counted, every beat is the next one in it.
    let beats = run.bars.iter().flatten().max().copied().unwrap_or(1);
    match run.bars.iter().position(|b| b.is_some()) {
        None => out.push("never counted a bar".into()),
        Some(first) => {
            let first_s = first as f32 * 60.0 / want_bpm;
            if first_s > 60.0 {
                out.push(format!("first bar counted only at {first_s:.0} s"));
            }
            for (i, w) in run.bars[first..].windows(2).enumerate() {
                match (w[0], w[1]) {
                    (Some(a), Some(b)) if b == a % beats + 1 => {}
                    (a, b) => out.push(format!("beat {}: bar {a:?} then {b:?}", first + i + 1)),
                }
            }
        }
    }
    out.into_iter().map(|p| format!("{title}: {p}")).collect()
}

fn check(todo: bool) {
    let failed: Vec<String> = songs()
        .iter()
        .filter(|(_, s)| s.get("todo").is_some() == todo)
        .flat_map(problems)
        .collect();
    assert!(failed.is_empty(), "\n{}", failed.join("\n"));
}

#[test]
fn real_songs() {
    check(false);
}

/// Songs the analysis doesn't get right yet (their `todo` says why).
#[test]
#[ignore]
fn real_songs_todo() {
    check(true);
}
