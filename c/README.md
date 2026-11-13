# vffs in C

A port of the vffs library to C99, for toolchains without Rust: camera SDKs,
RTOS ports, older vendor compilers.

It is the same library behind the same header
([`crates/vffs-capi/include/vffs.h`](../crates/vffs-capi/include/vffs.h)):
format a card, record frames, list recorded time ranges, and read playable
fragmented MP4 clips by time. Link a program against `libvffs.a` (C) or
`libvffs_capi.a` (Rust) without changing it. Both write the same bytes and
read back the same clips.

## Build

```
make -C c                 # c/build/libvffs.a
cc -I crates/vffs-capi/include app.c c/build/libvffs.a -lpthread -lm
```

Requirements: a C99 compiler (built with `-std=c99 -pedantic-errors`: no
compiler extensions) and POSIX (`pread`/`pwrite`, `fsync`, threads for the
per-thread error message). On-disk fields are serialized byte by byte, so
host byte order doesn't matter. Tested on x86_64 and aarch64 (Linux, macOS),
with GCC and Clang; 32-bit builds compile cleanly but haven't been run.

On Linux, block devices are opened `O_DIRECT`; on macOS, raw disks use
`F_NOCACHE` and `DKIOCSYNCHRONIZE`. Elsewhere it uses plain POSIX I/O and `fsync`.

## Use

```c
VffsRecorder *r;
vffs_mkfs("/dev/mmcblk0", NULL);          /* defaults: 4 MiB segments, logs "sub" and "main" */
vffs_recorder_open("/dev/mmcblk0", &r);
vffs_recorder_set_stream(r, 1, 0, &video_info);
vffs_recorder_append(r, 1, &frame);       /* per frame */
vffs_recorder_commit(r);                  /* every ~1 s and after keyframes */
vffs_recorder_close(r);
```

Playback: `vffs_reader_open`, `vffs_reader_ranges`, `vffs_clip_open` (a time
range of a video stream, with audio found automatically), then
`vffs_clip_size` / `vffs_clip_read` at any offset (e.g. to serve HTTP range
requests). Full example: [`crates/vffs-capi/examples/smoke.c`](../crates/vffs-capi/examples/smoke.c).

## Tests

```
make -C c check   # unit tests; the smoke example
make -C c asan    # ASan + UBSan (+ LSan on Linux): long workload, live reads,
                  # recovery from crash images, corrupt images
make -C c diff    # against the Rust library (needs cargo)
```

The differential test runs one deterministic workload, built against both
libraries. The workload has two logs, H.264, H.265 and AAC, frames
fragmented across segments, clock steps and jumps, configuration changes,
reopens, and several laps of the ring. It requires:

- byte-identical images after recording, after a reformat over old data, and
  with a reader open during recording;
- identical clips: info, sizes, and hashes of the whole file and of random
  byte ranges;
- identical recovery and continued recording from crash images, which a C
  port of `SimDev` produces by power cuts with torn and lost writes.

`tests/mangle.c` corrupts images and re-seals their CRCs, so corrupt fields
reach validation. Both libraries agree on those images too.

## Not ported

- The CLI (`vffs mkfs`, `record`, `export`, `ls`, …), the FUSE view, MPEG-TS
  ingest and the card health query. Use the Rust tools, or the API.
- CRC32C is table-driven software. The Rust library uses CPU CRC
  instructions, so the C port takes about 1.3–1.4× its CPU time. Both are
  far faster than the card.
- An INFO record whose codec configuration is over 2016 bytes is ignored on
  read. A vffs writer never writes one; the Rust library accepts them.
