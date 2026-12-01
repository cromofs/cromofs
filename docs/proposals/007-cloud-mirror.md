# 007: Cloud mirror

Status: **built, without an S3 client**. It is specified in [SPEC.md](../../SPEC.md) §12 (R12.1–R12.10). Why: [RATIONALE](../../RATIONALE.md) §12. Code: `crates/cromo-sync` (`store`, `upload`, `chunk`, `source`, the `cromo-sync` binary). This file is kept because other proposals refer to it.

What was built differently from the proposal as written:

- **Reading is a virtual device, not a `SegmentSource` under `LogReader`.** `VirtualDev` assembles the sources into one read-only volume laid out by sequence number, so the existing `LogReader`, `Playhead` and `AdaptivePlayhead` read it without change (`Volume::open_virtual`). `TieredSource` is that device with the card first and the bucket second.
- **The reader does not use index chunks.** It reads headers, directories and summaries with ranged requests, as it does on a card (one small read per 128 segments where the writer left directories). The chunks are written, checked against the headers and summaries, and are there for readers that have no CromoFS code.
- **Chunks cover fixed ranges of 128 sequence numbers**, not the writer's `dir_every`.
- **Priority is by log.** The classes `meta` (a track within `sub`) and `main:events` are not built: tracks are not uploaded separately from their segment, and nothing defines an event window yet.
- **Losses are counted when seen**, not predicted: there is no deadline estimate from the ring's fill rate.

Not built:

- **An S3 client.** The store is an interface (`ObjectStore`: put, ranged get, list after a key) with a directory store and an in-memory one. S3 needs an HTTP and signing dependency and something to test against; pointing `--to` at a bucket mounted as a file system (rclone, s3fs, mountpoint-s3) works today.
- **`share` of the measured uplink** and the signal that pauses uploads during live viewing (the library has `set_paused`; nothing calls it).
- **Tail objects** of the open segment.
- **The `[cloud]` table in `/etc/cromo/NAME.toml`**: `cromo-sync` takes flags.
- **Reading a bucket from the CLI** (`cromo ls`, `cromo export`): the library reads it; the commands open devices only.
- **Lifecycle rules, Object Lock**: bucket configuration, outside this code. The uploader never deletes or overwrites.

## Open questions

- **Cold open of a long history.** A view probes one header per 32-segment zone and one directory per 128 segments: about 9,000 small requests for 90 days of SD at 1 Mb/s, one after another. Reading the index from chunks instead, and requests in parallel, would cut that.
- **Gaps.** A zone of the view is found by a header among its first nine segments (R7.24). Nine or more consecutive lost segments at the start of a zone hide the rest of that zone (up to 23 segments).
