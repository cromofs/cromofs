#!/bin/sh
# Run the sanitized C port (make asan) over the unit tests, a long workload,
# live reading, recovery from crash images, and corrupt (re-sealed) images.
set -eu
cd "$(dirname "$0")/.."
B=build/asan
T=${TMPDIR:-/tmp}/vffs-asan.$$
mkdir -p "$T"
trap 'rm -rf "$T"' EXIT
# A sanitizer report exits 99; API failures on corrupt images (exit 1) are fine.
export ASAN_OPTIONS=exitcode=99:abort_on_error=0 LSAN_OPTIONS=exitcode=99 UBSAN_OPTIONS=halt_on_error=1:exitcode=99:print_stacktrace=1
tolerant() {
    rc=0
    "$@" >/dev/null || rc=$?
    if [ "$rc" -ge 90 ]; then
        echo "sanitizer failure: $*"
        exit 1
    fi
}
"$B/unit"
truncate -s 64m "$T/a.img"
"$B/work" mkfs "$T/a.img" 128 7
"$B/work" write "$T/a.img" 3 15000 1800000000 >/dev/null
"$B/work" read "$T/a.img" "$T/out" 3
"$B/work" live "$T/a.img" "$T/out" 3 6000 1700000000
"$B/crashgen" "$T/a.img" "$T/cr" 4 5 2500
for k in 0 1 2 3 4; do
    "$B/work" read "$T/cr.$k" "$T/out" "$k"
    "$B/work" write "$T/cr.$k" "$k" 1500 1850000000 >/dev/null
done
for i in $(seq 1 ${MANGLES:-30}); do
    cp "$T/a.img" "$T/m.img"
    build/mangle "$T/m.img" "$i" $((i * 30))
    tolerant "$B/work" read "$T/m.img" "$T/out" "$i"
    tolerant "$B/work" write "$T/m.img" "$i" 400 1850000000
done
echo "sanitized runs clean"
