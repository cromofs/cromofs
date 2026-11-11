#!/usr/bin/env bash
# End-to-end media round trip (M2 + M3 acceptance): make H.264 + AAC and
# H.265 clips with ffmpeg (variable GOPs, no B-frames), ingest them into a
# VFFS image, export time ranges as fragmented MP4, and check that every
# decoded video frame and every audio packet is bit-identical to the source.
# Then the by-time tree (`vffs view`, and `vffs mount` if FUSE is available):
# files are bit-exact, seek to the right frame, and keep audio contiguous.
#
# Usage: scripts/e2e-media.sh [workdir]     (needs ffmpeg with libx264/libx265)
set -euo pipefail
# SIP strips DYLD_* when exec'ing bash; pass a broken-Homebrew workaround as
# E2E_DYLD_LIBRARY_PATH (e.g. an older x265 lib dir).
if [ -n "${E2E_DYLD_LIBRARY_PATH:-}" ]; then export DYLD_LIBRARY_PATH="$E2E_DYLD_LIBRARY_PATH"; fi

root=$(cd "$(dirname "$0")/.." && pwd)
work=${1:-$(mktemp -d)}
mkdir -p "$work"
cd "$work"
cargo build -q --release --manifest-path "$root/Cargo.toml" -p vffs-cli
V="$root/target/release/vffs"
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
  idx=$(grep -n -m1 "$(head -1 "$2")" "$3" | cut -d: -f1)
  [ "$((idx - 1))" = "$4" ] || { echo "FAIL $1: starts at source index $((idx - 1)), expected $4"; exit 1; }
  sed -n "${idx},$((idx + n - 1))p" "$3" | cmp -s - "$2" || { echo "FAIL $1: content differs"; exit 1; }
  echo "ok   $1: $n units from source index $4, bit-identical"
}

# H.264 at 12:00:10 → starts at the keyframe at 8 s (frame 240); audio packet 375 = 8.000 s.
"$V" export t.img --at 2026-11-10T12:00:10Z --duration 8 -o x264.mp4
ffmpeg -hide_banner -v error -i x264.mp4 -f null -
md5s -i v.h264 >src.md5
md5s -i x264.mp4 -map 0:v >x.md5
check "h264 video" x.md5 src.md5 240
md5s -i src264.mp4 -map 0:a -c copy >srca.md5
md5s -i x264.mp4 -map 0:a -c copy >xa.md5
check "aac audio" xa.md5 srca.md5 375

# H.265, relative to the end: end-10 → keyframe at 16 s (frame 480).
"$V" export t.img --at end-10 --duration 30 -o x265.mp4
ffmpeg -hide_banner -v error -i x265.mp4 -f null -
md5s -i v.h265 >src5.md5
md5s -i x265.mp4 >x5.md5
check "h265 video" x5.md5 src5.md5 480

# Clock steps back: the same wall time now exists in two epochs.
"$V" ingest t.img --video v.h264 --audio a.aac --start 2026-11-10T12:00:05Z >/dev/null
"$V" export t.img --at 2026-11-10T12:00:10Z --duration 4 -o e1.mp4 | grep -q 'epoch 1'
"$V" export t.img --at 2026-11-10T12:00:10Z --duration 4 --epoch 0 -o e0.mp4 | grep -q 'epoch 0'
ffmpeg -hide_banner -v error -i e1.mp4 -f null - && ffmpeg -hide_banner -v error -i e0.mp4 -f null -
echo "ok   epochs: latest by default, --epoch selects the earlier one"

# --- M3: the by-time tree --------------------------------------------------
want="12-00-00-e0.mp4 12-00-00.mp4 12-01-00.mp4"
got=$("$V" view t.img /main/2026-11-10/12 | tr '\n' ' ' | sed 's/ $//')
[ "$got" = "$want" ] || { echo "FAIL tree: got '$got', want '$want'"; exit 1; }
echo "ok   tree: $got"
# The epoch-0 file for 12:00 holds the whole first H.264 ingest and its audio.
"$V" view t.img /main/2026-11-10/12/12-00-00-e0.mp4 -o f0.mp4 >/dev/null
ffmpeg -hide_banner -v error -i f0.mp4 -f null -
md5s -i f0.mp4 -map 0:v >f0.md5
check "tree file video" f0.md5 src.md5 0
md5s -i f0.mp4 -map 0:a -c copy >f0a.md5
check "tree file audio" f0a.md5 srca.md5 0
# Seeking: frame-accurate seek decodes from the right keyframe.
for t in 20 25 33.5; do
  f=$(ffmpeg -hide_banner -v error -ss "$t" -i f0.mp4 -map 0:v -frames:v 1 -f framemd5 - | grep -v '^#' | awk -F, '{print $6}')
  n=$(grep -n -m1 "$f" src.md5 | cut -d: -f1)
  exp=$(awk -v t="$t" 'BEGIN { printf "%d", t * 30 }')
  [ "$((n - 1))" = "$exp" ] || { echo "FAIL seek $t s: source frame $((n - 1)), want $exp"; exit 1; }
done
echo "ok   seek: 20, 25, 33.5 s land on source frames 600, 750, 1005"
# Audio stays end to end on the video timeline: packet k at k * 1024 / 48000 s.
ffprobe -v error -select_streams a -show_entries packet=pts -of csv=p=0 f0.mp4 |
  awk '{ if ($1 != (NR - 1) * 1024) { print "FAIL audio pts: packet " NR - 1 " at " $1; bad = 1; exit } }
       END { if (!bad) print "ok   audio timing: " NR " packets contiguous from 0" ; exit bad }'

# FUSE mount, if this build and host support it.
if cargo build -q --release --manifest-path "$root/Cargo.toml" -p vffs-cli --features fuse 2>/dev/null; then
  mkdir -p mnt
  "$V" mount t.img mnt --refresh-secs 0 >/dev/null &
  pid=$!
  for _ in $(seq 50); do [ -d mnt/main ] && break; sleep 0.1; done
  if [ -d mnt/main ]; then
    ls -l mnt/main/2026-11-10/12
    cmp mnt/main/2026-11-10/12/12-00-00-e0.mp4 f0.mp4 || { echo "FAIL mount: file differs from vffs view"; exit 1; }
    ffmpeg -hide_banner -v error -ss 25 -i mnt/main/2026-11-10/12/12-01-00.mp4 -frames:v 1 -f null -
    echo "ok   mount: file identical to vffs view, plays and seeks"
    (fusermount3 -u mnt 2>/dev/null || fusermount -u mnt 2>/dev/null || umount mnt) && wait "$pid" || true
  else
    kill "$pid" 2>/dev/null || true
    echo "skip mount: FUSE mount failed on this host"
  fi
else
  echo "skip mount: build with FUSE unavailable (Linux: fusermount3; macOS: macFUSE)"
fi
echo "all ok ($work)"
