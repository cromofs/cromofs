#!/usr/bin/env bash
# Cloud mirror end to end: record a synthetic stream to an image, mirror it
# into a directory with `cromo-sync --once`, and check that every object is
# a whole segment taken from the image unchanged, and that a second run has
# nothing left to do.
#
# Usage: scripts/e2e-sync.sh [workdir]
# spec: R12.1, R12.3
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
work=${1:-$(mktemp -d)}
mkdir -p "$work"
cd "$work"
cargo build -q --release --manifest-path "$root/Cargo.toml" -p cromo-cli -p cromo-sync
V="$root/target/release/cromo"
S="$root/target/release/cromo-sync"
seg=$((1024 * 1024))

rm -rf bucket
"$V" mkfs t.img --size 96M --seg-size 1M --force >/dev/null
"$V" synth t.img --seconds 40 --bitrate 8M >/dev/null 2>&1
"$S" t.img --to bucket --prefix cams --once 2>sync1.log
cat sync1.log
uuid=$("$V" info t.img | awk '$1 == "uuid" { print $2 }' | tr -d -)
dir="bucket/cams/$uuid"
[ -f "$dir/superblock" ] || { echo "FAIL no superblock object"; exit 1; }
cmp -s "$dir/superblock" <(head -c 4096 t.img) || { echo "FAIL superblock object differs"; exit 1; }
n=0
for f in "$dir"/main/seg/*; do
  [ "$(wc -c <"$f" | tr -d ' ')" = "$seg" ] || { echo "FAIL $f is not one segment"; exit 1; }
  # The object is somewhere in the image, at a segment boundary, byte for byte.
  seq=$((16#$(basename "$f")))
  found=0
  for k in $(seq 1 94); do
    if cmp -s "$f" <(dd if=t.img bs="$seg" skip="$k" count=1 2>/dev/null); then found=1; break; fi
  done
  [ "$found" = 1 ] || { echo "FAIL segment $seq is not in the image verbatim"; exit 1; }
  n=$((n + 1))
done
[ "$n" -ge 30 ] || { echo "FAIL only $n segments uploaded"; exit 1; }
echo "ok   $n segment objects, each a segment of the image unchanged"
"$S" t.img --to bucket --prefix cams --once 2>sync2.log
grep -q "main: 0 segments" sync2.log || { echo "FAIL the second run uploaded again"; cat sync2.log; exit 1; }
[ "$(ls "$dir"/main/seg | wc -l | tr -d ' ')" = "$n" ] || { echo "FAIL object count changed"; exit 1; }
echo "ok   a second run finds the bucket up to date"
echo "all ok ($work)"
