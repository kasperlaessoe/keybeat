# keybeat

Live musical key, chord, tempo, beat and meter detection from streaming audio, in Rust.

keybeat follows a song while it plays: it flashes on the beat, names the
chord that's sounding, counts the bar (4/4, 3/4, 6/8…), and notices when
the song lifts from G to A halfway through. There is no whole-track pass; audio goes in a few milliseconds at a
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
{"type":"beat","n":42,"bar":1,"cycle":null}
{"type":"key","tonic":7,"minor":false,"at":66.7}
{"type":"status","bpm":104.3,"key":0,"minor":false,"chord":5,"signature":"4/4","poly":null,"chroma":[...],"track":{...}}
{"type":"history","entries":[...]}
```

Pitch classes are numbers, 0 = C to 11 = B. A beat's `bar` is its place in
the bar (1 = the downbeat), `null` until the meter is known. In a
polyrhythm, `poly` is `{"beats":3,"against":2,"label":"3:2"}` (three beats
against two of the other layer) and a beat's `cycle` its place in that
cycle, from 0. On stdin it takes tab-separated
commands: `track <id> <position s> <player> <artist> <title>` when a song
starts (it keeps the last songs and their key changes in
`~/.local/state/kasper-keybeat/history.json`), `reset` to start the
analysis over, and `delay <ms>` to report beats later, to line up with
outputs that play late, such as Bluetooth headphones.

To analyse a file instead:

```sh
ffmpeg -i song.flac -f f32le -ac 1 -ar 22050 - | keybeat --input - --no-history
```

Add `--dump-features song.kbf` to also save what the analysis hears: two
onset strengths per 11.6 ms and the notes sounding (chroma), not the audio.
`keybeat --features song.kbf` replays the analysis from that file alone.

## Library

```rust
use keybeat::{Analyzer, Event, HOP};

let mut analyzer = Analyzer::new();
let mut events = Vec::new();
for block in samples.chunks_exact(HOP) {      // mono f32 at keybeat::SR (22050 Hz)
    analyzer.process(block, &mut events);
    for event in events.drain(..) {
        match event {
            Event::Beat { n, bar } => println!("beat {n}, {bar:?} in the bar"),
            Event::KeyChange { key, at } => println!("key {:?} from {at:.1} s", key),
        }
    }
}
println!("{:.1} BPM, chord {:?}", analyzer.bpm, analyzer.chord);
```

## How it works

- **Tempo**: a spectral-flux onset envelope, autocorrelated over the last
  ~12 s with a log-normal prior around 120 BPM and smoothed over ~4 s. A
  tempo and its double (or 3/2) fit the autocorrelation about equally, so
  the faster one wins only if its grid lands on onsets nearly as well as
  the slower one's. The other way, the half tempo wins when its pulse
  repeats clearly more strongly (a slow song with busy eighth notes, which
  the preference for 120 would otherwise double). Once locked, the tempo is kept while it still fits
  within 30% of the best; another must win clearly for ~2.5 s to take over.
- **Beats** come from the predicted grid, not from hearing each one: the
  comb position that lines up best with recent onsets nudges the grid
  through a gentle phase-locked loop. Every grid beat is counted, so the
  bar keeps its place through a quiet beat, and beats carry on through up
  to 3 s of quiet.
- **Key**: peak-picked 8192-point spectra folded onto the 12 pitch classes,
  corrected for tuning, averaged over ~8 s and correlated with the
  Krumhansl-Kessler major and minor profiles. A new key has to win for 3 s
  of sound before it is reported, and the change is dated back to when it
  started winning.
- **Chord**: the last ~0.6 s of chroma matched against major and minor
  triads.
- **Meter**: each beat is measured once it has passed: its onset strength,
  its bass, how much the harmony changed, whether the beat divides in two or
  in three, and a fingerprint of its rhythm and notes. Over the last 64
  beats, every bar length from 2 to 7 and every phase is scored on two
  pieces of evidence: downbeats are stronger and bring chord changes, and
  music repeats bar by bar, so a beat resembles the one a bar earlier. A
  meter is named only after it has won clearly for a while (random beats
  don't reach the bar); until then the best fit is offered as a guess.
  The downbeat, once found, stays put unless several clear estimates in a
  row put it elsewhere.
  Beats dividing in three make it compound: 6/8, 9/8, 12/8.
- **Polyrhythm**: a second layer against the beat, such as cymbals in
  threes over a bass in twos. If the beat is one layer, the other's period
  is 3/2 or 2/3 of a beat (three against two) or 3/4 or 4/3 (four against
  three); a layer shows as extra repetition at its period's multiples over
  the pulse positions that belong to neither. Each finer layer is tested
  first, on the lags only it predicts. The score is averaged over ~15 s and
  must hold for 4 s. The cycle starts where the other layer's off-beat
  onsets fall; when it keeps starting on the downbeat it is counted over
  the bar (6:4 in six).

It names a key after about 5 s of music and sees a modulation about 6–8 s
after it happens, and the meter after about 20–30 s of steady tempo. Like
most key finders it can confuse relative keys (G major and E minor share
their notes). Meter is harder still: 2/4 and 4/4 sound alike and are both
called 4/4, a fast waltz can be heard as a slow 6/8, rubato (much
classical music) has no steady bar to find. Polyrhythms are recognised in
three against two and four against three; five against three isn't, as its
accents look like a 5/4 or 7/4 meter's. Tempos above 200 BPM come out at
half speed.

## Tests

`cargo test` renders synthetic songs (chords, bass and drums) and checks
that the analyser finds their key and tempo, follows a lift from G to A,
handles minor keys, detuning and silence, shifts beats by the delay, and
counts bars of 4/4, 3/4, 5/4, 7/8 and 6/8, while naming no meter for beats
with no pattern. `tests/songs.rs` replays real recordings from their saved features
(openly licensed music in `tests/data`, plus your own in a git-ignored
`clips/`; see `tests/data/README.md`) and checks their tempo, meter and
that the bar count never skips; `cargo test -- --ignored` runs the ones it
doesn't get right yet.

## License

MIT
