# VFFS — Video Flash Filesystem

A log-structured filesystem for continuous video recording (CVR) on microSD and other managed flash: circular logs aligned to the card's allocation units, ~1× write amplification, no mutable metadata, power-cut safe, binary-search playback.

- Design and on-disk format: [`DESIGN.md`](DESIGN.md)
- Project site: [`site/index.html`](site/index.html)

**Status:** early development. Milestones M1 (write path, commit, crash recovery) and M2 (time index, clock epochs, seek and RAP iteration, H.264/H.265/AAC ingest and fragmented-MP4 export) are done, verified by randomized crash-injection tests and a bit-exact ffmpeg round trip. M3 (a by-time tree of fMP4 files synthesized on demand, served by `vffs view` or a read-only FUSE mount) is done. M4 is done: raw-device I/O on Linux, a recorder daemon (`vffs record`; a 24 h soak passed on the test card), the C API, card health (`vffs health`, Micron CMD56), and directory records that make a cold index build about 128× cheaper.

## Build

```sh
cargo build --release
cargo test                                   # includes 100 crash-injection seeds
VFFS_SEEDS=5000 cargo test --release -p vffs --test crash   # more seeds
scripts/e2e-media.sh                         # ffmpeg round trip (needs ffmpeg with x264/x265)
cargo build --release -p vffs-cli --features fuse   # adds `vffs mount` (Linux: fusermount3; macOS: macFUSE)
```

## Usage

```sh
vffs mkfs vol.img --size 1G            # image file
vffs mkfs /dev/mmcblk0 --force         # device (destroys contents)
vffs mkfs /dev/mmcblk0 --dry-run       # show layout only
vffs info vol.img
vffs dump vol.img --log 0 [--seg N]
vffs synth vol.img --log 1 --seconds 60 --bitrate 8M   # record a synthetic stream

# Real media: Annex B video (no B-frames) + optional AAC (ADTS)
ffmpeg -i in.mp4 -c:v copy -bsf:v h264_mp4toannexb -an v.h264 -vn -c:a copy a.aac
vffs ingest vol.img --video v.h264 --audio a.aac [--fps 30] [--start 2026-11-10T12:00:00Z]
vffs ls vol.img                                        # streams, clock epochs, time ranges
vffs export vol.img --at 2026-11-10T12:00:10Z --duration 30 -o clip.mp4
vffs export vol.img --at end-60 -o last-minute.mp4     # also: start, start+S; --epoch N

# Live recording from an MPEG-TS feed (encoder timestamps; two video tiers + AAC)
ffmpeg -re -i … -c:v libx264 -bf 0 -c:a aac -f mpegts - | vffs record /dev/sdX --stats-file stats.jsonl

# Card wear (Linux, native SD slot, root): Micron CMD56 health report
vffs health /dev/mmcblk0

# The by-time tree: one fMP4 per minute, /<log>/<YYYY-MM-DD>/<HH>/<HH-MM-SS>.mp4 (UTC)
vffs view vol.img /main/2026-11-10/12                  # list (-l: sizes)
vffs view vol.img /main/2026-11-10/12/12-00-00.mp4 -o clip.mp4
vffs mount vol.img /mnt/vffs                           # same tree via FUSE (--features fuse); umount to stop
```

C API: `cargo build --release -p vffs-capi` builds `libvffs_capi.a` / `.so` with the header `crates/vffs-capi/include/vffs.h` (recording: open, set_stream, append, commit, close; playback: ranges, clip by time, size, read any byte range). Example: `crates/vffs-capi/examples/smoke.c` (link with `-lpthread -ldl -lm` on Linux).

C port: `make -C c` builds `c/build/libvffs.a`, the same library in plain C99 (plus POSIX) behind the same header, for toolchains without Rust. It writes and reads byte-for-byte what the Rust library does; see [`c/README.md`](c/README.md).

Options: `--seg-size` (match the card's allocation unit, default 4M), `--log NAME:WEIGHT` (repeatable; default `sub:41 main:59`), `--discard`.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option. Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this work shall be dual licensed as above, without any additional terms or conditions.
