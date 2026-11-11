# VFFS — Video Flash Filesystem

A log-structured filesystem for continuous video recording (CVR) on microSD and other managed flash: circular logs aligned to the card's allocation units, ~1× write amplification, no mutable metadata, power-cut safe, binary-search playback.

- Design and on-disk format: [`DESIGN.md`](DESIGN.md)
- Project site: [`site/index.html`](site/index.html)

**Status:** early development (milestone M0: on-disk format, simulated/file devices, `mkfs`/`info`/`dump`).

## Build

```sh
cargo build --release
cargo test
```

## Usage

```sh
vffs mkfs vol.img --size 1G            # image file
vffs mkfs /dev/mmcblk0 --force         # device (destroys contents)
vffs mkfs /dev/mmcblk0 --dry-run       # show layout only
vffs info vol.img
vffs dump vol.img --log 0 [--seg N]
```

Options: `--seg-size` (match the card's allocation unit, default 4M), `--log NAME:WEIGHT` (repeatable; default `sub:41 main:59`), `--discard`.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option. Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this work shall be dual licensed as above, without any additional terms or conditions.
