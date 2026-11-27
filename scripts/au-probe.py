#!/usr/bin/env python3
"""Measure how many allocation units (AUs) an SD card keeps open.

flashbench-style "open AU" test: for N = 1, 2, ..., write chunks round-robin
across N AUs, filling each AU front to back. While N is within the card's
open-AU limit, throughput stays near the sequential rate; past it, the
controller has to merge (copy) partially written AUs and throughput drops,
usually sharply, with long write stalls.

DESTRUCTIVE: overwrites the test region of the device. Reformat afterwards.

  sudo scripts/au-probe.py /dev/rdisk4 --yes-destroy-data             # macOS
  sudo scripts/au-probe.py /dev/mmcblk0 --yes-destroy-data            # Linux
  scripts/au-probe.py test.img --size 2G --yes-destroy-data           # dry run on a file
"""

import argparse
import fcntl
import mmap
import os
import platform
import struct
import sys
import time

I300_BYTES = 250_028_752_896


def parse_size(s):
    units = {"K": 1 << 10, "M": 1 << 20, "G": 1 << 30}
    s = s.strip().upper().rstrip("B").rstrip("I")
    if s and s[-1] in units:
        return int(float(s[:-1]) * units[s[-1]])
    return int(s)


def open_dev(path, size_hint):
    is_file = os.path.isfile(path) or (size_hint and not os.path.exists(path))
    if is_file:
        fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o644)
        if size_hint:
            os.ftruncate(fd, size_hint)
        size = os.fstat(fd).st_size
    elif platform.system() == "Linux":
        fd = os.open(path, os.O_RDWR | os.O_DIRECT)
        size = struct.unpack("Q", fcntl.ioctl(fd, 0x80081272, b"\0" * 8))[0]  # BLKGETSIZE64
    else:  # macOS raw disk
        fd = os.open(path, os.O_RDWR)
        fcntl.fcntl(fd, 48, 1)  # F_NOCACHE
        bs = struct.unpack("I", fcntl.ioctl(fd, 0x40046418, b"\0" * 4))[0]  # DKIOCGETBLOCKSIZE
        n = struct.unpack("Q", fcntl.ioctl(fd, 0x40086419, b"\0" * 8))[0]  # DKIOCGETBLOCKCOUNT
        size = bs * n
    return fd, size, is_file


def run(fd, base, au, chunk, n, total, buf):
    """Write `total` bytes as successive groups of `n` AUs, round-robin by chunk.
    Returns (MB/s, max write latency ms, p99 latency ms)."""
    lat = []
    group_bytes = n * au
    groups = max(1, total // group_bytes)
    t0 = time.perf_counter()
    for g in range(groups):
        aus = [base + (g * n + i) * au for i in range(n)]
        for off in range(0, au, chunk):
            for a in aus:
                t = time.perf_counter()
                os.pwrite(fd, buf, a + off)
                lat.append(time.perf_counter() - t)
    dt = time.perf_counter() - t0
    lat.sort()
    written = groups * group_bytes
    return written / dt / 1e6, lat[-1] * 1e3, lat[int(len(lat) * 0.99)] * 1e3, written


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("device")
    ap.add_argument("--au", default="4M", help="allocation unit size (default 4M)")
    ap.add_argument("--chunk", default="16K", help="write size (default 16K)")
    ap.add_argument("--max-open", type=int, default=12, help="largest N to try (default 12)")
    ap.add_argument("--per-test", default="512M", help="bytes written per N (default 512M; must exceed the card's cache)")
    ap.add_argument("--offset", default="16G", help="start of the test region (default 16G)")
    ap.add_argument("--size", default=None, help="create/resize an image file of this size (files only)")
    ap.add_argument("--any-size", action="store_true", help="allow a device that is not the 256 GB i300")
    ap.add_argument("--yes-destroy-data", action="store_true", help="required: the test region is overwritten")
    a = ap.parse_args()

    au, chunk, per_test, base = parse_size(a.au), parse_size(a.chunk), parse_size(a.per_test), parse_size(a.offset)
    if au % chunk or chunk % 4096:
        sys.exit("chunk must be a multiple of 4K and divide the AU size")
    if not a.yes_destroy_data:
        sys.exit("refusing to run: this overwrites data on the device; pass --yes-destroy-data")

    fd, size, is_file = open_dev(a.device, parse_size(a.size) if a.size else None)
    if not is_file and size != I300_BYTES and not a.any_size:
        sys.exit(f"device is {size} bytes, not the i300 ({I300_BYTES}); pass --any-size to test it anyway")
    base -= base % au
    need = base + a.max_open * per_test + a.max_open * au
    if need > size:
        sys.exit(f"test region needs {need} bytes, device has {size}; lower --offset/--per-test/--max-open")

    buf = mmap.mmap(-1, chunk)  # page-aligned, as O_DIRECT requires
    buf.write(os.urandom(chunk))  # incompressible

    print(f"device {a.device}: {size / 1e9:.1f} GB, AU {au >> 20} MiB, chunk {chunk >> 10} KiB, "
          f"{per_test >> 20} MiB per test, region from {base >> 30} GiB")
    print(f"{'open AUs':>8} {'MB/s':>8} {'vs N=1':>7} {'p99 ms':>8} {'max ms':>8}")
    first = None
    for n in range(1, a.max_open + 1):
        # each N gets its own fresh region, so no test starts on AUs another just filled
        region = base + (n - 1) * (per_test + au)
        mbps, mx, p99, _ = run(fd, region, au, chunk, n, per_test, buf)
        first = first or mbps
        print(f"{n:>8} {mbps:>8.1f} {mbps / first:>6.0%} {p99:>8.2f} {mx:>8.1f}", flush=True)
    os.close(fd)
    print("\nThe open-AU limit is the last N before throughput drops sharply and max latency jumps.")


if __name__ == "__main__":
    main()
