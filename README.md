# keybeat

Live musical key, chord, tempo and beat detection from streaming audio, in Rust.

keybeat follows a song while it plays: it flashes on the beat, names the
chord that's sounding, and notices when the song lifts from G to A halfway
through. There is no whole-track pass; audio goes in a few milliseconds at a
time. The only dependencies are `rustfft` (and `serde` for the command-line
tool).

It powers the [Key & Beat](https://github.com/kasperlaessoe/omarchy-keybeat)
bar widget for Omarchy.

## Command line

```sh
cargo install --locked --git https://github.com/kasperlaessoe/keybeat
```

With no arguments it listens to what your speakers play (the default
output's monitor, through PipeWire's `pw-record`) and prints JSON lines:

```json
{"type":"beat","n":42}
{"type":"key","tonic":7,"minor":false,"at":66.7}
{"type":"status","bpm":104.3,"key":0,"minor":false,"chord":5,"chroma":[...],"track":{...}}
{"type":"history","entries":[...]}
```

Pitch classes are numbers, 0 = C to 11 = B. On stdin it takes tab-separated
commands: `track <id> <position s> <player> <artist> <title>` when a song
starts (it keeps the last songs and their key changes in
`~/.local/state/kasper-keybeat/history.json`), `reset` to start the
analysis over, and `delay <ms>` to report beats later, to line up with
outputs that play late, such as Bluetooth headphones.

To analyse a file instead:

```sh
ffmpeg -i song.flac -f f32le -ac 1 -ar 22050 - | keybeat --input - --no-history
```

## Library

```rust
use keybeat::{Analyzer, Event, HOP};

let mut analyzer = Analyzer::new();
let mut events = Vec::new();
for block in samples.chunks_exact(HOP) {      // mono f32 at keybeat::SR (22050 Hz)
    analyzer.process(block, &mut events);
    for event in events.drain(..) {
        match event {
            Event::Beat(n) => println!("beat {n}"),
            Event::KeyChange { key, at } => println!("key {:?} from {at:.1} s", key),
        }
    }
}
println!("{:.1} BPM, chord {:?}", analyzer.bpm, analyzer.chord);
```

## How it works

- **Tempo**: a spectral-flux onset envelope, autocorrelated over the last
  ~12 s with a log-normal prior around 120 BPM. The beat phase is the comb
  position that lines up best with recent onsets, followed by a gentle
  phase-locked loop so beats come out evenly spaced.
- **Key**: peak-picked 8192-point spectra folded onto the 12 pitch classes,
  corrected for tuning, averaged over ~8 s and correlated with the
  Krumhansl-Kessler major and minor profiles. A new key has to win for 3 s
  of sound before it is reported, and the change is dated back to when it
  started winning.
- **Chord**: the last ~0.6 s of chroma matched against major and minor
  triads.

It names a key after about 5 s of music and sees a modulation about 6–8 s
after it happens. Like most key finders it can confuse relative keys
(G major and E minor share their notes).

## Tests

`cargo test` renders synthetic songs (chords, bass and drums) and checks
that the analyser finds their key and tempo, follows a lift from G to A,
handles minor keys, detuning and silence, and shifts beats by the delay.

## License

MIT
