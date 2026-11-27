#!/usr/bin/env bash
# Recorder end to end (M4): encode a 40 s MPEG-TS with two video tiers and
# AAC, replay it in real time (`ffmpeg -re -c copy`) into `cromo record`, then
# export every stream and check that each video frame and audio packet is
# bit-identical to the source, with the source's timing.
#
# Usage: scripts/e2e-record.sh [workdir] [target]   (target: image (default) or a device)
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
"$V" export "$target" --log 1 --at "$t0" --duration 60 --no-audio -o main.mp4 >/dev/null
"$V" export "$target" --log 0 --at "$t0" --duration 60 -o sub.mp4 >/dev/null
md5s -i src.ts -map 0:v:0 >src-main.md5
md5s -i src.ts -map 0:v:1 >src-sub.md5
# TS carries AAC with ADTS headers; MP4 (and CromoFS) store raw frames.
md5s -i src.ts -map 0:a -c copy -bsf:a aac_adtstoasc >src-a.md5
md5s -i main.mp4 -map 0:v >main.md5
md5s -i sub.mp4 -map 0:v >sub.md5
md5s -i sub.mp4 -map 0:a -c copy >sub-a.md5
check "main video (log 1)" main.md5 src-main.md5
check "sub video (log 0)" sub.md5 src-sub.md5
# A clip's audio starts at its first video frame: skip source packets before it.
v0=$(ffprobe -v error -select_streams v:1 -show_entries packet=pts -read_intervals "%+#1" -of csv=p=0 src.ts | grep . | head -1)
skip=$(ffprobe -v error -select_streams a -show_entries packet=pts -of csv=p=0 src.ts | grep . |
  awk -v v0="$v0" -F, '$1 * 1 < v0 * 1 { n++ } END { print n + 0 }')
tail -n +$((skip + 1)) src-a.md5 >src-a-clip.md5
check "audio (log 0, from packet $skip at the first video frame)" sub-a.md5 src-a-clip.md5
# Encoder timing survives: 30 fps video, contiguous audio.
ffprobe -v error -select_streams v -show_entries packet=pts -of csv=p=0 main.mp4 | grep . |
  awk 'NR > 1 && $1 - p != 3000 { print "FAIL video timing at packet " NR ": +" $1 - p; bad = 1; exit } { p = $1 }
       END { if (!bad) print "ok   video timing: " NR " frames at 30 fps"; exit bad }'
ffprobe -v error -select_streams a -show_entries packet=pts -of csv=p=0 sub.mp4 | grep . |
  awk 'NR > 1 && $1 - p != 1024 { print "FAIL audio timing at packet " NR ": +" $1 - p; bad = 1; exit } { p = $1 }
       END { if (!bad) print "ok   audio timing: " NR " packets contiguous"; exit bad }'
tail -1 stats.jsonl | grep -q '"final":true' && echo "ok   stats: $(wc -l <stats.jsonl | tr -d ' ') JSON lines"
echo "all ok ($work)"
