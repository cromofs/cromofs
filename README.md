# VFFS — Video Flash Filesystem

A log-structured filesystem for continuous video recording (CVR) on microSD and other managed flash: circular logs aligned to the card's allocation units, ~1× write amplification, no mutable metadata, power-cut safe, binary-search playback.

- Design and on-disk format: [`DESIGN.md`](DESIGN.md)
- Project site: [`site/index.html`](site/index.html)

**Status:** early development. Milestones M1 (write path, commit, crash recovery) and M2 (time index, clock epochs, seek and RAP iteration, H.264/H.265/AAC ingest and fragmented-MP4 export) are done, verified by randomized crash-injection tests and a bit-exact ffmpeg round trip. Next is M3: a read-only FUSE view with on-the-fly fMP4.

## Build

```sh
cargo build --release
cargo test                                   # includes 100 crash-injection seeds
VFFS_SEEDS=5000 cargo test --release -p vffs --test crash   # more seeds
scripts/e2e-media.sh                         # ffmpeg round trip (needs ffmpeg with x264/x265)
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
```

Options: `--seg-size` (match the card's allocation unit, default 4M), `--log NAME:WEIGHT` (repeatable; default `sub:41 main:59`), `--discard`.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option. Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this work shall be dual licensed as above, without any additional terms or conditions.
