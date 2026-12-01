#!/usr/bin/env bash
# End-to-end media round trip: make H.264 + AAC and H.265 clips with ffmpeg
# (variable GOPs, no B-frames), ingest them into a CromoFS image, export time
# ranges through the playhead as raw streams (Annex B, ADTS), and check that
# every decoded video frame and every audio packet is bit-identical to the
# source and starts at the right random-access point.
#
# Usage: scripts/e2e-media.sh [workdir]     (needs ffmpeg with libx264/libx265)
# spec: R9.11 (export goes through the playhead; frames and audio bit-identical)
set -euo pipefail
# SIP strips DYLD_* when exec'ing bash; pass a broken-Homebrew workaround as
# E2E_DYLD_LIBRARY_PATH (e.g. an older x265 lib dir).
if [ -n "${E2E_DYLD_LIBRARY_PATH:-}" ]; then export DYLD_LIBRARY_PATH="$E2E_DYLD_LIBRARY_PATH"; fi

root=$(cd "$(dirname "$0")/.." && pwd)
work=${1:-$(mktemp -d)}
mkdir -p "$work"
cd "$work"
cargo build -q --release --manifest-path "$root/Cargo.toml" -p cromo-cli
V="$root/target/release/cromo"
ff() { ffmpeg -hide_banner -loglevel error -y "$@"; }
md5s() { ffmpeg -hide_banner -v error "$@" -f framemd5 - | grep -v '^#' | awk -F, '{print $6}'; }

# Sources: keyframes at 0 4 8 16 20 32 36 s (GOPs of 4, 8 and 12 s).
ff -f lavfi -i testsrc2=size=640x360:rate=30 -f lavfi -i sine=frequency=440:sample_rate=48000 -t 40 \
  -c:v libx264 -bf 0 -g 600 -keyint_min 600 -sc_threshold 0 -force_key_frames 0,4,8,16,20,32,36 \
  -pix_fmt yuv420p -c:a aac -b:a 96k src264.mp4
ff -i src264.mp4 -c:v copy -bsf:v h264_mp4toannexb -an v.h264 -vn -c:a copy a.aac
ff -f lavfi -i testsrc2=size=1280x720:rate=30 -t 30 -c:v libx265 \
  -x265-params bframes=0:keyint=240:min-keyint=60:scenecut=0:log-level=error \
  -force_key_frames 'expr:gte(t,n_forced*4)' -pix_fmt yuv420p v.h265

"$V" mkfs t.img --size 256M --seg-size 1M --force >/dev/null
"$V" ingest t.img --video v.h264 --audio a.aac --start 2026-11-10T12:00:00Z
"$V" ingest t.img --video v.h265 --start 2026-11-10T12:01:00Z
"$V" ls t.img

# check NAME EXPORTED SOURCE_MD5S EXPECTED_FIRST_INDEX
check() {
  local n idx
  n=$(wc -l <"$2" | tr -d ' ')
  # Compare at the expected index: a first-match search is wrong when units
  # repeat (the sine tone's AAC packets recur every 75).
  if ! sed -n "$(($4 + 1)),$(($4 + n))p" "$3" | cmp -s - "$2"; then
    idx=$(grep -n -m1 "$(head -1 "$2")" "$3" | cut -d: -f1)
    echo "FAIL $1: differs from source index $4 (first unit found at index $((${idx:-0} - 1)))"
    exit 1
  fi
  echo "ok   $1: $n units from source index $4, bit-identical"
}

# H.264 at 12:00:10 → starts at the keyframe at 8 s (frame 240); audio packet 375 = 8.000 s.
"$V" export t.img --at 2026-11-10T12:00:10Z --duration 8 -o x.h264 --audio-out x.aac
ffmpeg -hide_banner -v error -i x.h264 -f null -
md5s -i v.h264 >src.md5
md5s -i x.h264 >x.md5
check "h264 video" x.md5 src.md5 240
md5s -i a.aac -c copy >srca.md5
md5s -i x.aac -c copy >xa.md5
check "aac audio" xa.md5 srca.md5 375

# H.265, relative to the end: end-10 → keyframe at 16 s (frame 480).
"$V" export t.img --at end-10 --duration 30 -o x.h265
ffmpeg -hide_banner -v error -i x.h265 -f null -
md5s -i v.h265 >src5.md5
md5s -i x.h265 >x5.md5
check "h265 video" x5.md5 src5.md5 480

# Clock steps back: the same wall time now exists in two epochs.
"$V" ingest t.img --video v.h264 --audio a.aac --start 2026-11-10T12:00:05Z >/dev/null
"$V" export t.img --at 2026-11-10T12:00:10Z --duration 4 -o e1.h264 | grep -q 'epoch 1'
"$V" export t.img --at 2026-11-10T12:00:10Z --duration 4 --epoch 0 -o e0.h264 | grep -q 'epoch 0'
ffmpeg -hide_banner -v error -i e1.h264 -f null - && ffmpeg -hide_banner -v error -i e0.h264 -f null -
echo "ok   epochs: latest by default, --epoch selects the earlier one"

echo "all ok ($work)"
