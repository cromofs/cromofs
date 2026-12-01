#!/usr/bin/env bash
# Recorder end to end (M4): encode a 40 s MPEG-TS with two video tiers and
# AAC, replay it in real time (`ffmpeg -re -c copy`) into `cromo record`, then
# export every track as a raw stream (Annex B, ADTS) and check that each video
# frame and audio packet is bit-identical to the source.
#
# Usage: scripts/e2e-record.sh [workdir] [target]   (target: image (default) or a device)
# spec: R4.1, R5.5 (audio once, in its own log; every frame committed and readable)
set -euo pipefail
if [ -n "${E2E_DYLD_LIBRARY_PATH:-}" ]; then export DYLD_LIBRARY_PATH="$E2E_DYLD_LIBRARY_PATH"; fi

root=$(cd "$(dirname "$0")/.." && pwd)
work=${1:-$(mktemp -d)}
mkdir -p "$work"
cd "$work"
cargo build -q --release --manifest-path "$root/Cargo.toml" -p cromo-cli
V="$root/target/release/cromo"
target=${2:-t.img}
ff() { ffmpeg -hide_banner -loglevel error -y "$@"; }
md5s() { ffmpeg -hide_banner -v error "$@" -f framemd5 - | grep -v '^#' | awk -F, '{print $6}'; }

ff -f lavfi -i testsrc2=size=1280x720:rate=30 -f lavfi -i sine=frequency=440:sample_rate=48000 -t 40 \
  -filter_complex "[0:v]split[a][b];[b]scale=640:360[s]" -map "[a]" -map "[s]" -map 1:a \
  -c:v libx264 -bf 0 -g 120 -keyint_min 120 -sc_threshold 0 -pix_fmt yuv420p -c:a aac -b:a 96k -f mpegts src.ts

if [ "$target" = t.img ]; then "$V" mkfs t.img --size 512M --seg-size 1M --force >/dev/null; fi
# A device may hold older recordings: export from this run's start.
t0=$(date +%s)
ffmpeg -hide_banner -loglevel error -re -i src.ts -map 0 -c copy -f mpegts - |
  "$V" record "$target" --stats-secs 10 --stats-file stats.jsonl
"$V" ls "$target"

check() { # NAME GOT WANT
  local n w
  n=$(wc -l <"$2" | tr -d ' ')
  w=$(wc -l <"$3" | tr -d ' ')
  [ "$n" = "$w" ] || { echo "FAIL $1: $n units, source has $w"; exit 1; }
  cmp -s "$2" "$3" || { echo "FAIL $1: content differs"; exit 1; }
  echo "ok   $1: all $n units bit-identical"
}
"$V" export "$target" --log 1 --at "$t0" --duration 60 -o main.h264 >/dev/null
"$V" export "$target" --log 0 --at "$t0" --duration 60 -o sub.h264 --audio-out sub.aac | tee export.txt >/dev/null
grep -q "audio frames (log 2, track 0)" export.txt || { echo "FAIL audio is not in log 2"; exit 1; }
md5s -i src.ts -map 0:v:0 >src-main.md5
md5s -i src.ts -map 0:v:1 >src-sub.md5
md5s -i src.ts -map 0:a -c copy >src-a.md5
md5s -i main.h264 >main.md5
md5s -i sub.h264 >sub.md5
md5s -i sub.aac -c copy >sub-a.md5
check "main video (log 1)" main.md5 src-main.md5
check "sub video (log 0)" sub.md5 src-sub.md5
# A clip's audio starts at its first video frame: skip source packets before it.
v0=$(ffprobe -v error -select_streams v:1 -show_entries packet=pts -read_intervals "%+#1" -of csv=p=0 src.ts | grep . | head -1)
skip=$(ffprobe -v error -select_streams a -show_entries packet=pts -of csv=p=0 src.ts | grep . |
  awk -v v0="$v0" -F, '$1 * 1 < v0 * 1 { n++ } END { print n + 0 }')
tail -n +$((skip + 1)) src-a.md5 >src-a-clip.md5
check "audio, once, in the audio log (from packet $skip at the first video frame)" sub-a.md5 src-a-clip.md5
tail -1 stats.jsonl | grep -q '"final":true' && echo "ok   stats: $(wc -l <stats.jsonl | tr -d ' ') JSON lines"
echo "all ok ($work)"
