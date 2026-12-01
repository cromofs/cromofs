# CromoFS

A log-structured filesystem for continuous video recording (CVR) on microSD and other managed flash: circular logs aligned to the card's allocation units, ~1× write amplification, no mutable metadata, power-cut safe, binary-search playback.

- Specification and on-disk format: [`SPEC.md`](SPEC.md); rationale: [`RATIONALE.md`](RATIONALE.md); proposals: [`docs/proposals/`](docs/proposals/README.md)
- Project site: [`site/index.html`](www/index.html)

**Status:** early development. Milestones M1 (write path, commit, crash recovery) and M2 (time index, clock epochs, seek and RAP iteration, H.264/H.265/AAC ingest and export) are done, verified by randomized crash-injection tests and a bit-exact ffmpeg round trip. Playback is the application's: `cromo::Playhead` returns a track's frames in decode order by time, with trick play and live follow, for MSE, Media over QUIC or WebRTC. M4 is done: raw-device I/O on Linux, a recorder daemon (`cromo record`; a 24 h soak passed on the test card), card health (`cromo health`, Micron CMD56), and directory records that make a cold index build about 128× cheaper. Built since and tested on simulated devices and image files only, not yet on the card: pooled zones with guaranteed retention, superblock recovery, lagging commits, `AdaptivePlayhead`, the `cromod` daemon, multi-card volumes, the cloud mirror (`cromo-sync`, to a directory or mounted bucket) and the Media over QUIC mapping (`cromo-moq`, a library without a transport); see [docs/proposals](docs/proposals/README.md) for what each leaves out.

## Build

```sh
cargo build --release
cargo test                                   # includes 100 crash-injection seeds
CROMO_SEEDS=5000 cargo test --release -p cromo --test crash   # more seeds
scripts/e2e-media.sh                         # ffmpeg round trip (needs ffmpeg with x264/x265)
```

## Usage

```sh
cromo mkfs vol.img --size 1G            # image file
cromo mkfs /dev/mmcblk0 --force         # device (destroys contents)
cromo mkfs /dev/mmcblk0 --dry-run       # show layout only

# mkfs.<type> link: the binary run under that name acts as `mkfs`,
# so `mkfs -t cromofs /dev/mmcblk0 …` works too
sudo ln -s "$(command -v cromo)" /usr/local/sbin/mkfs.cromofs
sudo mkfs.cromofs -f /dev/mmcblk0
# Pool volume: logs share 1 GiB zones; SD (log 0) keeps 30 days, HD the rest
cromo mkfs /dev/mmcblk0 --zone-size 1G --log sd --log hd --force
cromo record /dev/mmcblk0 --retain 0:30d < feed.ts
cromo info vol.img
cromo repair-sb /dev/mmcblk0 [--write]    # both superblocks lost: rebuild from segment headers
cromo dump vol.img --log 0 [--seg N]
cromo synth vol.img --log 1 --seconds 60 --bitrate 8M   # record a synthetic track

# Real media: Annex B video (no B-frames) + optional AAC (ADTS)
ffmpeg -i in.mp4 -c:v copy -bsf:v h264_mp4toannexb -an v.h264 -vn -c:a copy a.aac
cromo ingest vol.img --video v.h264 --audio a.aac [--fps 30] [--start 2026-11-10T12:00:00Z]
cromo ls vol.img                                        # tracks, clock epochs, time ranges
cromo export vol.img --at 2026-11-10T12:00:10Z --duration 30 -o clip.h264 --audio-out clip.aac
cromo export vol.img --at end-60 -o last-minute.h264    # also: start, start+S; --epoch N

# Live recording from an MPEG-TS feed (encoder timestamps; two video tiers + AAC)
ffmpeg -re -i … -c:v libx264 -bf 0 -c:a aac -f mpegts - | cromo record /dev/sdX --stats-file stats.jsonl

# The recorder daemon: owns the card; publishers send frames over its socket (SPEC §11)
cromod cromo0                                           # /etc/cromo/cromo0.toml, /run/cromo/cromo0.sock
ffmpeg -re -i … -f mpegts - | cromo publish /run/cromo/cromo0.sock --video hd --video sd --audio audio

# Several cards as one volume (a pool volume); every command takes the same list
cromo mkfs /dev/mmcblk0,/dev/mmcblk1 --zone-size 1G
cromo record /dev/mmcblk0,/dev/mmcblk1 --retain 0:30d < feed.ts

# Mirror closed segments to an object store (here a directory or a mounted bucket), read-only on the card
cromo-sync /dev/mmcblk0 --to /mnt/bucket --prefix cameras --rate 4M

# Card wear (Linux, native SD slot, root): Micron CMD56 health report
cromo health /dev/mmcblk0

```

Options: `--seg-size` (match the card's allocation unit, default 4M), `--log NAME:WEIGHT` (repeatable; default `sub:39 main:58 audio:3`), `--discard`.

## License

Licensed under the [MIT license](LICENSE). Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this work shall be licensed as above, without any additional terms or conditions.
