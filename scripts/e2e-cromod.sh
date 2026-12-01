#!/usr/bin/env bash
# Daemon end to end: start `cromod` on an image, replay a 20 s MPEG-TS with
# two video tiers and AAC in real time into `cromo publish`, stop the daemon,
# then export every track as a raw stream and check that each video frame and
# audio packet is bit-identical to the source.
#
# Usage: scripts/e2e-cromod.sh [workdir]
# spec: R11.4, R11.6, R11.13 (frames sent over the socket are stored exactly; the daemon stops cleanly)
set -euo pipefail
if [ -n "${E2E_DYLD_LIBRARY_PATH:-}" ]; then export DYLD_LIBRARY_PATH="$E2E_DYLD_LIBRARY_PATH"; fi

root=$(cd "$(dirname "$0")/.." && pwd)
work=${1:-$(mktemp -d)}
mkdir -p "$work"
cd "$work"
cargo build -q --release --manifest-path "$root/Cargo.toml" -p cromo-cli -p cromod
V="$root/target/release/cromo"
D="$root/target/release/cromod"
ff() { ffmpeg -hide_banner -loglevel error -y "$@"; }
md5s() { ffmpeg -hide_banner -v error "$@" -f framemd5 - | grep -v '^#' | awk -F, '{print $6}'; }

ff -f lavfi -i testsrc2=size=1280x720:rate=30 -f lavfi -i sine=frequency=440:sample_rate=48000 -t 20 \
  -filter_complex "[0:v]split[a][b];[b]scale=640:360[s]" -map "[a]" -map "[s]" -map 1:a \
  -c:v libx264 -bf 0 -g 120 -keyint_min 120 -sc_threshold 0 -pix_fmt yuv420p -c:a aac -b:a 96k -f mpegts src.ts

"$V" mkfs t.img --size 512M --seg-size 1M --force >/dev/null
uuid=$("$V" info t.img | awk '$1 == "uuid" { print $2 }')
# Unix socket paths are short: keep it out of a deep work directory.
sock=$(mktemp -u /tmp/cromod-e2e.XXXXXX)
cat >cromod.toml <<TOML
vol_uuid = "$uuid"
members = ["$PWD/t.img"]
commit_ms = 500

[tracks]
hd    = { log = "main",  id = 0, writers = ["$(id -u)"] }
sd    = { log = "sub",   id = 0, writers = ["$(id -u)"] }
audio = { log = "audio", id = 0, writers = ["$(id -u)"] }
TOML

# The daemon refuses a card that is not the configured volume.
sed 's/^vol_uuid = .*/vol_uuid = "00000000-0000-0000-0000-000000000001"/' cromod.toml >wrong.toml
if "$D" --config wrong.toml --socket "$sock" 2>wrong.txt; then echo "FAIL started on the wrong volume"; exit 1; fi
grep -q "wrong card" wrong.txt || { echo "FAIL not refused as the wrong card"; cat wrong.txt; exit 1; }
echo "ok   another volume is refused"

t0=$(date +%s)
"$D" --config cromod.toml --socket "$sock" 2>cromod.log &
dpid=$!
trap 'kill $dpid 2>/dev/null || true; rm -f "$sock"' EXIT
for _ in $(seq 100); do [ -S "$sock" ] && break; sleep 0.05; done
[ -S "$sock" ] || { echo "FAIL cromod did not start"; cat cromod.log; exit 1; }

ffmpeg -hide_banner -loglevel error -re -i src.ts -map 0 -c copy -f mpegts - |
  "$V" publish "$sock" --video hd --video sd --audio audio 2>publish.log
cat publish.log
kill -TERM $dpid
wait $dpid || { echo "FAIL cromod exited with an error"; cat cromod.log; exit 1; }
trap - EXIT
[ ! -e "$sock" ] || { echo "FAIL the socket was left behind"; exit 1; }
echo "ok   cromod stopped cleanly and removed its socket"
cat cromod.log
"$V" ls t.img

check() { # NAME GOT WANT
  local n w
  n=$(wc -l <"$2" | tr -d ' ')
  w=$(wc -l <"$3" | tr -d ' ')
  [ "$n" = "$w" ] || { echo "FAIL $1: $n units, source has $w"; exit 1; }
  cmp -s "$2" "$3" || { echo "FAIL $1: content differs"; exit 1; }
  echo "ok   $1: all $n units bit-identical"
}
"$V" export t.img --log 1 --at "$t0" --duration 60 -o main.h264 >/dev/null
"$V" export t.img --log 0 --at "$t0" --duration 60 -o sub.h264 --audio-out sub.aac | tee export.txt >/dev/null
grep -q "audio frames (log 2, track 0)" export.txt || { echo "FAIL audio is not in log 2"; exit 1; }
md5s -i src.ts -map 0:v:0 >src-main.md5
md5s -i src.ts -map 0:v:1 >src-sub.md5
md5s -i src.ts -map 0:a -c copy >src-a.md5
md5s -i main.h264 >main.md5
md5s -i sub.h264 >sub.md5
md5s -i sub.aac -c copy >sub-a.md5
check "hd → main (log 1)" main.md5 src-main.md5
check "sd → sub (log 0)" sub.md5 src-sub.md5
v0=$(ffprobe -v error -select_streams v:1 -show_entries packet=pts -read_intervals "%+#1" -of csv=p=0 src.ts | grep . | head -1)
skip=$(ffprobe -v error -select_streams a -show_entries packet=pts -of csv=p=0 src.ts | grep . |
  awk -v v0="$v0" -F, '$1 * 1 < v0 * 1 { n++ } END { print n + 0 }')
tail -n +$((skip + 1)) src-a.md5 >src-a-clip.md5
check "audio → audio (log 2), from packet $skip at the first video frame" sub-a.md5 src-a-clip.md5
echo "all ok ($work)"
