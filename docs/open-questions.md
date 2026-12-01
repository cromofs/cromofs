# Open questions

Not yet decided or measured. Questions specific to a proposal are in that proposal.

- **AU size of the test card**: `mkfs` default 4 MiB until measured, by reading `preferred_erase_size` on Linux or by timing.
- **SD cache on target kernels**: does the kernel enable it, and do flushes reach the card? Verify with a trace or the power-cut rig.
- **Irregular frame timing** (clock drift, an overloaded system dropping or delaying frames, variable frame rate): the format and index assume no period. Every record carries its own pts/dts and wall time `t_key`; lookup is by `t_key`, and players align audio to video by wall time (SPEC §9). Still open:
  - `ingest` invents timestamps from `--fps` (Annex B has none). Take real ones instead: from the recorder daemon (M4), or from a container or an ffprobe timestamp list.
  - an end-to-end test with real VFR / drifting media (needs timestamped ingest).
- **Ingest timestamps**: `ingest` takes Annex B without timestamps, so it assumes constant fps and no B-frames (pts = dts). `cromo record` takes real pts/dts from a TS feed; B-frames (pts ≠ dts) are stored as given (`dts_delta`) but not yet tested end to end.
- **Index build time** on large cards (SPEC §7.4): about 20 s for 60 k segments on the macOS reader. Coalesced and parallel reads are not yet implemented.
- **Encoder support for `SEEK_P`**: which target SoC encoders can emit long-term-reference P-frames, and how to get frame-type metadata from them.
- **Disabling the card cache via CMD49**: a later experiment.
- **v2**: protected/event clips (copy to a separate log), encryption (designed in [proposal 009](proposals/009-encryption.md); milestone M5), maximum retention for pooled logs (not covered by [proposal 005](proposals/005-pooled-zones.md)), FEC parity segments, kernel module.
- **Open allocation units with three logs** (SPEC R2.5): `sub`, `main` and `audio` keep three AUs open (plus briefly a closed segment's summary block). Measure on the test card whether its FTL keeps internal WAF near 1 with three interleaved sequential streams: soak with all three and compare the wear counter per TB written with the two-log soak.
- **Pool volumes** (SPEC §4):
  - `LogReader::refresh` reads the whole zone table each time (233 reads on the test card, about 70 ms in a native slot). A live player that refreshes several times a second may want a cheaper check, e.g. re-reading only the head zone and the oldest zone's first header.
  - Stale space: each log's newest zone is on average half stale. Not measured on a card.
  - Not exercised on the card or in the soak test yet; `scripts/soak.sh` uses a fixed volume.
  - `mkfs` and the recorder do not yet report a guaranteed log's projected footprint or the best-effort logs' projected retention from measured rates.
  - `cromo ingest` has no `--retain`; `cromo record` and `cromo synth` do.
- **`cromod`** (SPEC §11):
  - Built and tested on macOS, where the socket is the stream fallback. The `SOCK_SEQPACKET` path, `SO_PEERCRED`, memfd payloads and the `O_EXCL` open are Linux-only code that has compiled nowhere yet: build and run `cargo test -p cromod` and `scripts/e2e-cromod.sh` on a Linux target.
  - The udev rule and the `cromod@.service` unit are not written.
  - `scripts/soak.sh` still drives `cromo record`; a soak through the daemon has not run.
  - `DURABLE` reports only after a `SYNC`; there is no per-log durable mark pushed to publishers after ordinary commits.
  - A publisher that sends faster than the card writes is blocked without limit; whether an encoder would rather drop to a lower tier is its decision, and it has no signal for it besides the blocking.
- **Multi-card volumes** (SPEC R2.13, R2.14):
  - Mirroring of guaranteed logs is not built ([proposal 006](proposals/006-multi-card.md)).
  - Tested on `SimDev` and image files only. How a real slot reports a pulled card (which errno, how long a write stalls first) is unmeasured; `MultiDev` drops a member after four failed writes in a row or a failed flush.
  - `cromod` does not notice a card returning while it runs, and reports a degraded volume only on stderr at start.
  - Nothing feeds per-member wear to the allocator yet (`Recorder::set_member_wear`).
  - The multi-card crash test checks I1–I3; the full invariant suite runs on single devices.
  - On a full volume, heads are placed by retention, not by member: two logs can end up with their heads on one card.
- **Cloud mirror** (SPEC §12):
  - No S3 client: the uploader writes to a directory (or a bucket mounted as one). Nothing has run against a real object store.
  - Cold open of a long history is thousands of sequential small requests ([proposal 007](proposals/007-cloud-mirror.md)).
  - The uploader rebuilds a log's index from the card whenever it has caught up, which on a pool volume reads the zone table each time.
  - Not built: event-based priority for `main`, tail objects, the uplink share, the pause signal, bucket reading from the CLI.
- **MoQ** (SPEC §13): only the mapping is built. No transport, no `cromo-moq` or `cromo-origin` process; which MoQ Transport draft and QUIC library to target is undecided. The timeline is built by reading every segment ([proposal 008](proposals/008-moq-streaming.md)).

## Gaps between the original design and the code

Found when the spec was rewritten as rules; the design described these, the code does not have them:

- **Power-fail hook, remaining**: `Recorder::power_fail` exists (SPEC R6.7), but its commit has no deadline (a blocking write or flush cannot be cut short), and the hold-up time it needs on a target board is unmeasured (one write of under a chunk per log plus one flush). `cromo record` drops its reorder buffer (up to 1.5 s) on the signal; `cromod` appends what it holds first (R11.13).
- **A `segment_abandoned` event**: abandonments are counted (`abandoned_segments`), not emitted as events.
- **Health metrics (SPEC R10.6)**: the recorder's stats carry flush latency, host WAF, pad bytes, abandoned segments and dropped bytes. Not built: write latency per chunk (only the total write time), counts of CRC failures in scans and reads, counts of `ERR` probes, and a projected end of life.
- **Recorder timing is not checked end to end**: `scripts/e2e-record.sh` exports raw streams, which carry no timestamps, so it no longer checks pts spacing as it did through MP4. Only the 33-bit pts unwrap has a unit test (`cromo-media::ts`); a check needs a frame listing with timestamps from the CLI. `cromo health` (R10.4) has no test: it needs a card in a native slot.

