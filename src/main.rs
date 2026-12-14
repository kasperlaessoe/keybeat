//! keybeat: listens to what the speakers play (the default sink's monitor,
//! via `pw-record`) and prints JSON lines with the tempo, beats, key, chord and
//! chroma, for the kasper.keybeat Omarchy bar widget.
//!
//! Output lines (one JSON object each):
//!   {"type":"beat","n":42,"bar":1}        bar: place in the bar once the meter is known
//!   {"type":"key","tonic":7,"minor":false,"at":12.5}
//!   {"type":"status", ...}          about ten a second while sound flows
//!   {"type":"history","entries":[...]}   when the list of past songs changes
//!
//! Commands on stdin, tab separated:
//!   track <id> <position s> <player> <artist> <title>
//!   reset
//!   delay <ms>        report beats this much later (output latency)
//! End of stdin (or SIGTERM) saves the history and exits.

mod history;

use history::History;
use keybeat::features::{FeatureWriter, read_features};
use keybeat::{Analyzer, Event, Features, HOP, SR};
use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc;
use std::time::Duration;

static STOP: AtomicBool = AtomicBool::new(false);
static CHILD: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

enum Msg {
    Audio(Vec<f32>),
    Features(Features),
    AudioEnd(String),
    Cmd(Cmd),
}

enum Cmd {
    Track {
        id: String,
        pos: f32,
        player: String,
        artist: String,
        title: String,
    },
    Reset,
    Delay(f32),
    Quit,
}

struct Args {
    target: Option<String>,
    history: Option<PathBuf>,
    keep: usize,
    /// Offline: audio from stdin or saved features, no player commands.
    stdin_audio: bool,
    features_in: Option<PathBuf>,
    dump_features: Option<PathBuf>,
    beat_delay_ms: f32,
}

fn usage() -> ! {
    eprintln!(
        "usage: keybeat [--target <sink name or serial>] [--beat-delay <ms>] [--history <file> | --no-history] [--keep N]\n\
         \x20      keybeat --input - [--dump-features <file.kbf>] [--no-history]\n\
         \x20      keybeat --features <file.kbf> [--no-history]\n\
         \n\
         Default target is the default output, followed as it changes.\n\
         --input - reads raw float32le mono {} Hz from stdin instead, e.g.\n\
         ffmpeg -i song.flac -f f32le -ac 1 -ar {} - | keybeat --input - --no-history\n\
         --dump-features also saves what the analysis hears (onsets and chroma, not\n\
         the audio) for --features to replay, e.g. as test data.",
        SR as u32, SR as u32
    );
    std::process::exit(2)
}

fn parse_args() -> Args {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")));
    let mut a = Args {
        target: None,
        history: state.map(|s| s.join("kasper-keybeat/history.json")),
        keep: 10,
        stdin_audio: false,
        features_in: None,
        dump_features: None,
        beat_delay_ms: 0.0,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--target" => a.target = Some(it.next().unwrap_or_else(|| usage())),
            "--history" => a.history = Some(it.next().unwrap_or_else(|| usage()).into()),
            "--no-history" => a.history = None,
            "--beat-delay" => {
                a.beat_delay_ms = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .filter(|v: &f32| (0.0..=2000.0).contains(v))
                    .unwrap_or_else(|| usage())
            }
            "--keep" => {
                a.keep = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .filter(|n| (1..=100).contains(n))
                    .unwrap_or_else(|| usage())
            }
            "--input" => {
                if it.next().as_deref() != Some("-") {
                    usage()
                }
                a.stdin_audio = true
            }
            "--features" => {
                a.features_in = Some(it.next().unwrap_or_else(|| usage()).into());
                a.stdin_audio = true
            }
            "--dump-features" => {
                a.dump_features = Some(it.next().unwrap_or_else(|| usage()).into())
            }
            _ => usage(),
        }
    }
    if a.dump_features.is_some() && (!a.stdin_audio || a.features_in.is_some()) {
        usage()
    }
    a
}

fn read_audio(mut r: impl Read, tx: mpsc::SyncSender<Msg>) {
    let mut bytes = vec![0u8; HOP * 4];
    loop {
        if let Err(e) = r.read_exact(&mut bytes) {
            let _ = tx.send(Msg::AudioEnd(e.to_string()));
            return;
        }
        let hop = bytes
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        if tx.send(Msg::Audio(hop)).is_err() {
            return;
        }
    }
}

fn read_commands(tx: mpsc::SyncSender<Msg>) {
    let stdin = std::io::stdin();
    let mut line = String::new();
    let mut r = BufReader::new(stdin.lock());
    loop {
        line.clear();
        match r.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let l = line.trim_end_matches(['\n', '\r']);
        let l: String = l.chars().take(2000).collect();
        let f: Vec<&str> = l.split('\t').collect();
        let cmd = match f.as_slice() {
            ["track", id, pos, player, artist, title, ..] => Cmd::Track {
                id: id.to_string(),
                pos: pos.parse().unwrap_or(0.0),
                player: player.to_string(),
                artist: artist.to_string(),
                title: title.to_string(),
            },
            ["reset", ..] => Cmd::Reset,
            ["delay", ms, ..] => match ms.parse::<f32>() {
                Ok(v) if v.is_finite() => Cmd::Delay(v.clamp(0.0, 2000.0)),
                _ => continue,
            },
            ["quit", ..] => Cmd::Quit,
            _ => continue,
        };
        if tx.send(Msg::Cmd(cmd)).is_err() {
            return;
        }
    }
    let _ = tx.send(Msg::Cmd(Cmd::Quit));
}

fn spawn_capture(target: Option<&str>) -> std::io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    // Capturing a sink records its monitor: what the speakers play. With no
    // target, PipeWire keeps the stream on the default output as it changes.
    let mut cmd = Command::new("pw-record");
    cmd.args([
        "--raw",
        "-P",
        "{ stream.capture.sink=true node.name=keybeat node.description=\"Key and beat analysis\" media.name=\"Key and beat analysis\" node.dont-reconnect=false }",
        "--format",
        "f32",
        "--rate",
        &format!("{}", SR as u32),
        "--channels",
        "1",
        "--latency",
        "256",
    ]);
    if let Some(t) = target {
        cmd.args(["--target", t]);
    }
    cmd.arg("-").stdin(Stdio::null()).stdout(Stdio::piped());
    // SAFETY: prctl is async-signal-safe; the child dies with us.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    cmd.spawn()
}

fn kill_child() {
    let pid = CHILD.swap(0, Ordering::SeqCst);
    if pid > 0 {
        // SAFETY: plain kill(2) on the pid we spawned.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
}

struct Out(std::io::Stdout);
impl Out {
    fn line(&mut self, v: serde_json::Value) -> bool {
        let mut o = self.0.lock();
        writeln!(o, "{v}").and_then(|_| o.flush()).is_ok()
    }
}

/// Round for output; through f64 so JSON gets 0.1, not 0.10000000149.
fn r(v: f32, digits: i32) -> f64 {
    let p = 10f64.powi(digits);
    (v as f64 * p).round() / p
}

fn status(a: &Analyzer, h: &History) -> serde_json::Value {
    let track = h.current.as_ref().map(|c| {
        json!({
            "id": c.entry.id,
            "artist": c.entry.artist,
            "title": c.entry.title,
            "bpm": r(c.entry.bpm, 1),
            "analyzed": r(c.entry.analyzed, 1),
            "keys": c.entry.keys,
            "home": c.entry.home,
            "meter": c.entry.meter,
        })
    });
    json!({
        "type": "status",
        "silent": a.silent(),
        "level": r(a.level_db, 1),
        "bpm": r(a.bpm, 1),
        "bpmConf": r(a.bpm_conf, 2),
        "key": a.key.map(|k| k.tonic),
        "minor": a.key.map(|k| k.minor).unwrap_or(false),
        "keyConf": r(a.key_conf, 3),
        "home": a.home.map(|k| k.tonic),
        "homeMinor": a.home.map(|k| k.minor).unwrap_or(false),
        "homeConf": r(a.home_conf, 3),
        "meter": a.meter().map(|m| m.beats),
        "compound": a.meter().map(|m| m.compound).unwrap_or(false),
        "signature": a.meter().map(|m| m.signature()),
        "meterConf": r(a.meter_confidence(), 2),
        "meterGuess": a.meter_guess().map(|(m, s)| json!({
            "beats": m.beats,
            "compound": m.compound,
            "signature": m.signature(),
            "score": r(s, 2),
        })),
        "poly": a.poly().map(|p| json!({
            "beats": p.beats,
            "against": p.against,
            "label": p.label(),
        })),
        "polyScores": a.poly_scores().iter().map(|v| r(*v, 3)).collect::<Vec<_>>(),
        "chord": a.chord.map(|k| k.tonic),
        "chordMinor": a.chord.map(|k| k.minor).unwrap_or(false),
        "chroma": a.chroma.iter().map(|v| r(*v, 2)).collect::<Vec<_>>(),
        "tuning": (a.tuning * 100.0).round(),
        "analyzed": r(a.active, 1),
        "track": track,
    })
}

fn main() {
    let args = parse_args();
    // SAFETY: installing a handler that only stores an atomic.
    unsafe {
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::signal(s, on_signal as *const () as libc::sighandler_t);
        }
    }

    let (tx, rx) = mpsc::sync_channel::<Msg>(256);
    let mut child = None;
    if let Some(path) = &args.features_in {
        let feats = match std::fs::File::open(path)
            .and_then(|f| read_features(std::io::BufReader::new(f)))
        {
            Ok(f) => f,
            Err(e) => {
                eprintln!("keybeat: {}: {e}", path.display());
                std::process::exit(1);
            }
        };
        let t = tx.clone();
        std::thread::spawn(move || {
            for f in feats {
                if t.send(Msg::Features(f)).is_err() {
                    return;
                }
            }
            let _ = t.send(Msg::AudioEnd("end of features".into()));
        });
    } else if args.stdin_audio {
        let t = tx.clone();
        std::thread::spawn(move || read_audio(std::io::stdin(), t));
    } else {
        let mut c = match spawn_capture(args.target.as_deref()) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("keybeat: cannot start pw-record: {e}");
                std::process::exit(1);
            }
        };
        CHILD.store(c.id() as i32, Ordering::SeqCst);
        let stdout = c.stdout.take().expect("piped stdout");
        let t = tx.clone();
        std::thread::spawn(move || read_audio(stdout, t));
        let t = tx.clone();
        std::thread::spawn(move || read_commands(t));
        child = Some(c);
    }
    drop(tx);

    let mut a = Analyzer::new();
    a.beat_delay = args.beat_delay_ms / 1000.0;
    let mut dump = args.dump_features.as_ref().map(|p| {
        std::fs::File::create(p)
            .and_then(|f| FeatureWriter::new(std::io::BufWriter::new(f)))
            .unwrap_or_else(|e| {
                eprintln!("keybeat: {}: {e}", p.display());
                std::process::exit(1);
            })
    });
    let mut h = History::load(args.history.clone(), args.keep);
    let mut out = Out(std::io::stdout());
    let mut events = Vec::new();
    let mut hops = 0u64;
    let mut sent_revision = 0u64;
    let mut code = 0;

    let send_history = |h: &History, out: &mut Out| -> bool {
        out.line(json!({ "type": "history", "entries": h.entries }))
    };
    if !args.stdin_audio {
        send_history(&h, &mut out);
        sent_revision = h.revision;
    }

    loop {
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        let msg = match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(m) => m,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let mut ok = true;
        match msg {
            m @ (Msg::Audio(_) | Msg::Features(_)) => {
                let f = match m {
                    Msg::Audio(hop) => a.hear(&hop),
                    Msg::Features(f) => f,
                    _ => unreachable!(),
                };
                if let Some(d) = dump.as_mut() {
                    if let Err(e) = d.push(&f) {
                        eprintln!("keybeat: saving features: {e}");
                        code = 1;
                        break;
                    }
                }
                a.process_features(&f, &mut events);
                for e in events.drain(..) {
                    match e {
                        Event::Beat { n, bar, cycle } => {
                            ok &= out
                                .line(json!({ "type": "beat", "n": n, "bar": bar, "cycle": cycle }))
                        }
                        Event::KeyChange { key, at } => {
                            h.key_change(key, at);
                            ok &= out.line(json!({
                                "type": "key", "tonic": key.tonic, "minor": key.minor, "at": r(at as f32, 1)
                            }));
                        }
                    }
                }
                hops += 1;
                if hops % 9 == 0 {
                    h.tick(a.active, a.bpm, a.bpm_conf, a.home, a.meter());
                    if !args.stdin_audio || hops % 432 == 0 {
                        ok &= out.line(status(&a, &h));
                    }
                }
            }
            Msg::AudioEnd(e) => {
                if !args.stdin_audio {
                    eprintln!("keybeat: audio stream ended: {e}");
                    code = 1;
                } else {
                    let _ = out.line(status(&a, &h));
                }
                break;
            }
            Msg::Cmd(Cmd::Track {
                id,
                pos,
                player,
                artist,
                title,
            }) => {
                if h.begin(&id, pos, &player, &artist, &title, a.time()) {
                    a.reset();
                }
                ok &= out.line(status(&a, &h));
            }
            Msg::Cmd(Cmd::Delay(ms)) => a.beat_delay = ms / 1000.0,
            Msg::Cmd(Cmd::Reset) => {
                a.reset();
                h.restart(a.time());
                ok &= out.line(status(&a, &h));
            }
            Msg::Cmd(Cmd::Quit) => break,
        }
        if h.revision != sent_revision && !args.stdin_audio {
            sent_revision = h.revision;
            ok &= send_history(&h, &mut out);
        }
        if !ok {
            break;
        }
    }

    h.finish(a.time());
    if let Some(d) = dump {
        if let Err(e) = d.finish() {
            eprintln!("keybeat: saving features: {e}");
            code = 1;
        }
    }
    kill_child();
    if let Some(mut c) = child {
        let _ = c.wait();
    }
    std::process::exit(code);
}
