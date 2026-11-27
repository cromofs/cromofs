#!/usr/bin/env bash
# Soak test (M4): record a live, constant-bitrate feed to a device for hours,
# with a monitor that reads the live volume while it records.
#
#   main  1080p30 H.264 CBR (default 20 Mb/s, noisy source so bits are real)
#   sub   360p30  H.264 CBR (2 Mb/s)          → log 0, with
#   audio AAC 96 kb/s                         → log 0
#
# Usage: scripts/soak.sh DEVICE HOURS [MAIN_MBPS] [OUTDIR]
#   e.g. scripts/soak.sh /dev/sde 24
# Writes OUTDIR/{record.log,stats.jsonl,monitor.log}. Stop early with
#   pkill -INT -f 'cromo record'   (commits and closes cleanly)
set -euo pipefail
dev=$1
hours=$2
mbps=${3:-20}
out=${4:-$HOME/cromo-soak-$(date +%Y%m%d-%H%M)}
root=$(cd "$(dirname "$0")/.." && pwd)
V="$root/target/release/cromo"
secs=$(awk -v h="$hours" 'BEGIN { printf "%d", h * 3600 }')
mkdir -p "$out"
cd "$out"
echo "soak: $dev for ${hours} h (${secs} s), main ${mbps} Mb/s, output in $out"

ffmpeg -hide_banner -loglevel warning -nostdin -re \
  -f lavfi -i "testsrc2=size=1920x1080:rate=30,noise=alls=12:allf=t" \
  -f lavfi -i "sine=frequency=440:sample_rate=48000" -t "$secs" \
  -filter_complex "[0:v]split[a][b];[b]scale=640:360[s]" -map "[a]" -map "[s]" -map 1:a \
  -c:v libx264 -preset veryfast -bf 0 -g 120 -keyint_min 120 -sc_threshold 0 -pix_fmt yuv420p \
  -b:v:0 "${mbps}M" -minrate:v:0 "${mbps}M" -maxrate:v:0 "${mbps}M" -bufsize:v:0 "${mbps}M" \
  -b:v:1 2M -minrate:v:1 2M -maxrate:v:1 2M -bufsize:v:1 2M -x264-params nal-hrd=cbr \
  -c:a aac -b:a 96k -f mpegts - 2>ffmpeg.log |
  "$V" record "$dev" --stats-secs 60 --stats-file stats.jsonl >record.log 2>&1 &
pipeline=$!

# Monitor: every 10 minutes, list the newest hour and decode its newest
# complete file from the live volume.
(
  while kill -0 "$pipeline" 2>/dev/null; do
    sleep 600
    day=$("$V" view "$dev" /main 2>/dev/null | tail -1)
    hour=$("$V" view "$dev" "/main/$day" 2>/dev/null | tail -1)
    files=$("$V" view "$dev" "/main/$day$hour" 2>/dev/null | grep -v -- '-e[0-9]*\.mp4$' || true)
    f=$(echo "$files" | tail -2 | head -1)
    t=$(date -u +%FT%TZ)
    if [ -z "$f" ]; then
      echo "$t no files yet" >>monitor.log
      continue
    fi
    if "$V" view "$dev" "/main/$day$hour$f" -o /tmp/soak-check.mp4 >/dev/null 2>&1 &&
      ffmpeg -hide_banner -v error -i /tmp/soak-check.mp4 -f null - 2>/tmp/soak-check.err; then
      n=$(ffprobe -v error -count_packets -select_streams v -show_entries stream=nb_read_packets -of csv=p=0 /tmp/soak-check.mp4)
      echo "$t ok   /main/$day$hour$f: $n video frames, decodes cleanly" >>monitor.log
    else
      echo "$t FAIL /main/$day$hour$f: $(head -3 /tmp/soak-check.err | tr '\n' ' ')" >>monitor.log
    fi
  done
) &
wait "$pipeline"
echo "soak finished: $(tail -1 stats.jsonl)"
