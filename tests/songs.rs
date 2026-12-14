//! Replays real songs' saved features through the analysis and checks the
//! tempo, the meter, and that the bar count never skips. The songs are the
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
    };
    let every = (5.0 * FPS) as usize;
    for (i, f) in feats.iter().enumerate() {
        a.process_features(f, &mut ev);
        for e in ev.drain(..) {
            if let Event::Beat { bar, .. } = e {
                run.bars.push(bar);
            }
        }
        if (i + 1) % every == 0 {
            run.bpm.push(((i + 1) as f32 / FPS, a.bpm));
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

/// What's wrong with this song's analysis, if anything.
fn problems((dir, song): &(PathBuf, Value)) -> Vec<String> {
    let title = song["title"].as_str().unwrap_or("?");
    let want_bpm = song["bpm"].as_f64().expect("bpm") as f32;
    let want_meter = song["meter"].as_str().expect("meter");
    let run = replay(&dir.join(song["file"].as_str().expect("file")));
    let mut out = Vec::new();

    // Tempo: right from 10 s on, never at half or double.
    for &(t, bpm) in run.bpm.iter().filter(|(t, _)| *t >= 10.0) {
        if (bpm / want_bpm - 1.0).abs() > 0.04 {
            out.push(format!("{t:.0} s: {bpm:.1} BPM, want {want_bpm}"));
        }
    }
    if run.signature.as_deref() != Some(want_meter) {
        out.push(format!("meter {:?}, want {want_meter}", run.signature));
    }
    // Once the bar is counted, every beat is the next one in it.
    let beats = run.bars.iter().flatten().max().copied().unwrap_or(1);
    match run.bars.iter().position(|b| b.is_some()) {
        None => out.push("never counted a bar".into()),
        Some(first) => {
            let first_s = first as f32 * 60.0 / want_bpm;
            if first_s > 45.0 {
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
