# VFFS — Video Flash Filesystem

A log-structured filesystem for continuous video recording (CVR) on microSD and other managed flash: circular logs aligned to the card's allocation units, ~1× write amplification, no mutable metadata, power-cut safe, binary-search playback.

- Design and on-disk format: [`DESIGN.md`](DESIGN.md)
- Project site: [`site/index.html`](site/index.html)

**Status:** early development. Milestone M1 done: write path, commit, crash recovery, verified by randomized crash-injection tests. Next is M2, time-indexed seek and playback.

## Build

```sh
cargo build --release
cargo test                                   # includes 100 crash-injection seeds
VFFS_SEEDS=5000 cargo test --release -p vffs --test crash   # more seeds
```

## Usage

```sh
vffs mkfs vol.img --size 1G            # image file
vffs mkfs /dev/mmcblk0 --force         # device (destroys contents)
vffs mkfs /dev/mmcblk0 --dry-run       # show layout only
vffs info vol.img
vffs dump vol.img --log 0 [--seg N]
vffs synth vol.img --log 1 --seconds 60 --bitrate 8M   # record a synthetic stream
```

Options: `--seg-size` (match the card's allocation unit, default 4M), `--log NAME:WEIGHT` (repeatable; default `sub:41 main:59`), `--discard`.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option. Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this work shall be dual licensed as above, without any additional terms or conditions.
