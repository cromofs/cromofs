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
- **v2**: protected/event clips (copy to a separate log), encryption (designed in [proposal 009](proposals/009-encryption.md); milestone M5), pooled logs with guaranteed retention (designed in [proposal 005](proposals/005-pooled-zones.md)), FEC parity segments, kernel module.

## Gaps between the original design and the code

Found when the spec was rewritten as rules; the design described these, the code does not have them:

- **Power-fail hook, remaining**: `Recorder::power_fail` exists (SPEC R6.7), but its commit has no deadline (a blocking write or flush cannot be cut short), and the hold-up time it needs on a target board is unmeasured (one write of under a chunk per log plus one flush). `cromo record` drops its reorder buffer (up to 1.5 s) on the signal; `cromod` should not hold frames back.
- **`durable_upto` and waiters**: a per-log `(seg_seq, rec_idx)` durable mark with wake-ups after each commit, for publishers that need to know what is durable (`cromod`'s `SYNC`, [proposal 004](proposals/004-cromod.md), needs it).
- **A writer thread with a bounded frame channel** between publishers and the recorder. Today the `Recorder` is single-threaded and its caller owns it; `cromod` would add the channel.
- **A `segment_abandoned` event**: abandonments are counted (`abandoned_segments`), not emitted as events.

