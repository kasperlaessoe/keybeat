# Songs, as features

Each `.kbf` file is what keybeat's front end heard in about a minute of an
openly licensed recording: two onset strengths every 11.6 ms and a 12-note
chroma every 46 ms (see `src/features.rs`). That is enough to replay the
whole analysis (tempo, beats, bars, meter, key) without the audio.

`songs.json` says where each recording comes from, its licence, and what it
should come out as (tempo and meter, checked by ear). `tests/songs.rs`
replays them. An entry with `todo` is a known failure, run with
`cargo test -- --ignored`.

The same test also replays private songs from `clips/songs.json` when that
folder exists (it is git-ignored), so you can keep your own recordings as
regression tests without publishing anything derived from them.

To make features from a recording of what the speakers play:

```sh
timeout -s INT 75 pw-record --raw -P '{ stream.capture.sink=true }' \
  --format f32 --rate 22050 --channels 1 - > song.f32
keybeat --input - --no-history --dump-features song.kbf < song.f32
```

or from a file:

```sh
ffmpeg -i song.ogg -f f32le -ac 1 -ar 22050 - | keybeat --input - --no-history --dump-features song.kbf
```

Feature files carry the front end's version (`FRONT_VERSION`); when the
front end changes they have to be made again from the audio.
