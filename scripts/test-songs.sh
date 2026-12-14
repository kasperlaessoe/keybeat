#!/bin/sh
# Makes tests/data/*.kbf again from the recordings listed in
# tests/data/songs.json (their first 90 s), e.g. after FRONT_VERSION changes.
# Needs curl, ffmpeg and jq. Downloads are cached in
# ${XDG_CACHE_HOME:-~/.cache}/keybeat-test-songs.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
cache=${XDG_CACHE_HOME:-$HOME/.cache}/keybeat-test-songs
mkdir -p "$cache"
cargo build --release --quiet --manifest-path "$root/Cargo.toml"
kb=$root/target/release/keybeat
jq -r '.[] | select(.url) | [.file, .url] | @tsv' "$root/tests/data/songs.json" |
while IFS="$(printf '\t')" read -r file url; do
  src=$cache/${file%.kbf}.src
  [ -s "$src" ] || curl -sfL --max-time 300 -o "$src" "$url"
  ffmpeg -nostdin -loglevel error -i "$src" -t 90 -f f32le -ac 1 -ar 22050 - |
    "$kb" --input - --no-history --dump-features "$root/tests/data/$file" >/dev/null
  echo "$file"
done
