#!/bin/sh
# Differential test: the same workload through the C port and through the
# Rust library must leave byte-identical images and read back identically.
#
#   tests/diff.sh [SEEDS] [STEPS]     (run from c/; needs cargo)
set -eu

SEEDS=${1:-4}
STEPS=${2:-6000}
cd "$(dirname "$0")/.."
T=${TMPDIR:-/tmp}/vffs-diff.$$
mkdir -p "$T"
trap 'rm -rf "$T"' EXIT

make -s build/libvffs.a
(cd .. && cargo build -q --release -p vffs-capi)
CC=${CC:-cc}
INC="-I../crates/vffs-capi/include -Itests"
$CC -std=c99 -O2 $INC tests/work.c build/libvffs.a -lpthread -lm -o "$T/work-c"
$CC -std=c99 -O2 $INC tests/work.c ../target/release/libvffs_capi.a -lpthread -ldl -lm -o "$T/work-rs" 2>/dev/null ||
    $CC -std=c99 -O2 $INC tests/work.c ../target/release/libvffs_capi.a -lpthread -lm -o "$T/work-rs"

$CC -std=c99 -O2 $INC -Isrc tests/crashgen.c build/libvffs.a -lpthread -lm -o "$T/crashgen"
CRASHES=${CRASHES:-6}

fails=0
check() { # name, files...
    name=$1
    shift
    for f in "$@"; do
        if ! cmp -s "$T/c.$f" "$T/rs.$f"; then
            echo "FAIL $name: $f differs"
            cmp "$T/c.$f" "$T/rs.$f" | head -1 || true
            fails=$((fails + 1))
        fi
    done
}
both() { # args... (IMG/OUT placeholders replaced per library)
    for lib in c rs; do
        eval "\"$T/work-$lib\" $(echo "$*" | sed "s|IMG|$T/$lib.img|g; s|OUT|$T/$lib.out|g")" >"$T/$lib.log" 2>&1 ||
            { echo "work-$lib $* failed:"; cat "$T/$lib.log"; fails=$((fails + 1)); }
    done
}

seed=1
while [ "$seed" -le "$SEEDS" ]; do
    # 64 MiB, 128 KiB segments: ~170 + ~340 segments per log, so the ring
    # wraps several times and directories (every 128 segments) are written.
    for lib in c rs; do rm -f "$T/$lib.img"; truncate -s 64m "$T/$lib.img"; done
    both mkfs IMG 128 7
    check "seed $seed mkfs" img
    both write IMG "$seed" "$STEPS" 1800000000
    check "seed $seed write" img log
    both read IMG OUT "$seed"
    check "seed $seed read" img out
    both live IMG OUT "$seed" "$((STEPS / 2))" 1700000000
    check "seed $seed live" img out
    # Reformat over old data (new UUID) and record again: stale headers and
    # summaries from the previous format must be ignored identically.
    both mkfs IMG 128 9
    both write IMG "$((seed + 100))" "$((STEPS / 3))" 1900000000
    both read IMG OUT "$seed"
    check "seed $seed reformat" img out
    # Power cuts: crashed images (torn and lost writes) from the C port on a
    # simulated device. Both libraries must read each one identically,
    # recover from it identically, and record on identically.
    rm -f "$T/base.img"
    truncate -s 64m "$T/base.img"
    "$T/work-c" mkfs "$T/base.img" 128 7
    "$T/crashgen" "$T/base.img" "$T/crash" "$seed" "$CRASHES" "$((STEPS / 4))" ||
        { echo "FAIL seed $seed: crashgen"; fails=$((fails + 1)); }
    k=0
    while [ "$k" -lt "$CRASHES" ] && [ -f "$T/crash.$k" ]; do
        cp "$T/crash.$k" "$T/c.img"
        cp "$T/crash.$k" "$T/rs.img"
        both read IMG OUT "$((seed + k))"
        check "seed $seed crash $k read" out
        both write IMG "$((seed * 10 + k))" "$((STEPS / 8))" 1850000000
        check "seed $seed crash $k recover+write" img
        both read IMG OUT "$seed"
        check "seed $seed crash $k reread" out
        k=$((k + 1))
    done
    rm -f "$T"/crash.*
    echo "seed $seed ok"
    seed=$((seed + 1))
done
if [ "$fails" -ne 0 ]; then
    echo "$fails differences"
    exit 1
fi
echo "C port and Rust library agree on $SEEDS seeds"
