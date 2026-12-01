# 008: Streaming over Media over QUIC

Status: **the mapping is built; no transport**. It is specified in [SPEC.md](../../SPEC.md) §13 (R13.1–R13.7). Why: [RATIONALE](../../RATIONALE.md) §13. Code: `crates/cromo-moq` (groups and IDs, `fetch`, `timeline`, `latest`, `catalog`, `origin`). This file is kept because other proposals refer to it.

What was built differently from the proposal as written:

- **A library, not the two services.** `cromo-moq` turns a `LogReader` (over the card, or over a view of the bucket, [proposal 007](007-cloud-mirror.md)) into groups and objects and answers fetches; `origin::choose` and `origin::serve` are the origin's policy. Nothing speaks MoQ Transport.
- **A group start must be visible in the stored frames.** A source whose oldest segment begins in the middle of an audio second serves nothing until the next second starts. Otherwise the card and the bucket, which begin at different places, would give that partial second different IDs.
- **The epoch in the audio rule is implied.** A new epoch starts only when the clock steps back more than two seconds, so the second always changes with it.
- **The origin's policy** is availability, then the viewer's network, then cost with an uplink reserve of a quarter. Viewer location beyond "on the camera's network" is not modelled.

Not built:

- **The wire**: MoQ Transport sessions, `ANNOUNCE`/`SUBSCRIBE`/`FETCH` messages, LOC encoding of objects and header extensions. It needs a QUIC library and a draft to target.
- **`cromo-moq` and `cromo-origin` as processes**, and the camera's relay endpoint.
- **The `index` track.** Its entry is the cloud index chunk entry (`cromo_sync::chunk::Entry`), which exists; nothing publishes it.
- **Catalog versions on a configuration change.** The catalog is built from the tracks' latest `TRACK_INFO`.
- **Demand-driven upload** (the origin raising a segment's priority in `cromo-sync`).
- **Subgroups** at `SEEK_P` points, and a low-latency tap from `cromod` before commit.

## Open questions

- **The timeline reads every segment.** A group ID needs the first frame's `rec_idx`, which summaries and index chunks do not carry (RAP entries have offsets). IDs from `(seg_seq, offset)` would let the video timeline come from summaries alone; the proposal fixed `rec_idx`.
- **Latency of the live edge** (commit interval plus refresh) is not measured: there is no transport to measure it through.
