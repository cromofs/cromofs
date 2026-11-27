# CromoFS

A filesystem for continuous video recording on managed flash (formerly VFFS, Video Flash Filesystem). Crates and commands are `cromo`; the filesystem type is `cromofs`.

## Overview

CromoFS is intended for continuous video recording (CVR) workloads, where video is sequentially, continously recorded to managed flash, such as a microSD card.

Specification (what is built, binding): `SPEC.md`; why: `RATIONALE.md`; how it is built and tested: `docs/implementation.md`; designs not yet built: `docs/proposals/`; unresolved: `docs/open-questions.md`. Keep them updated when the design changes; a proposal moves into `SPEC.md` when it is built.

Implementation: Rust workspace (`crates/`). Target: Linux on ARM camera SoCs, but keep it portable — intended as an open-source community project. macOS is a dev platform (image files, raw `/dev/rdiskN`). Crash-consistency is validated with `SimDev` (simulated device with crash/torn-write injection) and property tests; see `docs/implementation.md`.

## Features / Goals

+ Log-structured filesystem that takes into account erase block sizes to avoid write amplification (i.e. write amplification factor (WAF) ~1x).
+ Essentially always nearly full / at capacity
+ Binary search for lookup / playback
+ Support automated deletion / overwrite of oldest content
+ Designed for a write-heavy continuous, sequential workload. Infrequent reads for playback.

+ Leverage microSD built-in capabilities (e.g. superblocks) but be resilient to single-points-of-failure
+ Able to have power-cut at any time and not corrupt filesystem
+ Minimize data lost on power-cut (bounded by commit/flush interval), but not at the cost of significant WAF
+ Support by Linux (ideally natively)
+ Variable GOP sizes: ~4 s typical, 8 s or more on static scenes; no fixed GOP assumed anywhere in the format
+ Reverse playback / trick play: index "fast-seek" P-frames (P-frames referencing only the GOP keyframe / long-term reference) as random-access points, so long GOPs remain seekable at ~1 s granularity
+ Audio support: audio is recorded only once, even when video is recorded at multiple resolutions (no duplicate audio per video tier)
+ Playback in the browser (MSE, Media over QUIC, WebRTC): the library returns frames in decode order by time (`cromo::Playhead`); containers, packetization and A/V muxing belong to the application, not CromoFS

## Later Features / Stretch Goals

+ Metrics / alerts when blocks are failing
+ Full-disk encryption
+ Redundancy (e.g. forward error correction / block codes / fountain/raptor codes) against bad blocks
+ More codecs (after the first implementation): Opus audio; VP8/VP9/AV1/AV2 video (see docs/implementation.md, Milestones, Later)
+ Support for multiple resolution tiers, each with separate "partition" (perhaps better as two instannces of filesysteem)?

## Test Hardware

Micron i300 256GB industrial microSDXC (MTSD256AKC7MS-1WT), identified by CSD C_SIZE 0x0746DB, MID 0x09, OID "AP". Datasheets: `datasheets/i300_microSD_card_128GB_1TB.pdf`, `datasheets/tnsd02_enable_sd_health_monitor_system.pdf`.

+ 3D QLC NAND; 240 TBW (~960 full-card writes); rated 24/7 @ 16 Mb/s for 3 years
+ 250,028,752,896 bytes (488,337,408 × 512B sectors)
+ Rated 100 MB/s seq read (measured ~93 MB/s on macOS reader), 35 MB/s seq write (100MB file — likely SLC-cache speed; sustained QLC rate TBD)
+ U3, A2 (command queue CMD43–47, cache via extension registers CMD48/49) — volatile write cache means durability requires explicit flush
+ CMD20 (speed class control) supported per SCR CMD_SUPPORT; SD spec 6.x (macOS misreports as 3.0)
+ DATA_STAT_AFTER_ERASE = 0 (erased reads as 0x00); built-in SPO protection, wear leveling, LDPC
+ AU size not in datasheet — read SSR on Linux (`preferred_erase_size`) and/or measure
+ Health: CMD56 arg 0x110005FB → 512B block, header "MEBU", byte 8 = QLC % life used, byte 9 = SLC % used. Linux-only (MMC_IOC_CMD). **At 100% the card goes permanently read-only** — CromoFS must degrade to read-only playback gracefully.

## Inspiration

- LogFS
- F2FS (suffers when nearly full, the typical condition for CromoFS)
