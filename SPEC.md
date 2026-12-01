# CromoFS Specification

Status: **what is built** (v1, and pool volumes: §4). Code and tests must match this file. Each rule (**R*s*.*n***) and invariant (**I*n***) is one requirement; tests name the rules they check with a `spec:` comment, and `scripts/spec-coverage.py` (run in CI) lists each rule's tests and every rule that has none. Why: [RATIONALE](RATIONALE.md), by section. How it is built and tested: [docs/implementation.md](docs/implementation.md). Not yet built: [docs/proposals/](docs/proposals/README.md). Unresolved: [docs/open-questions.md](docs/open-questions.md). Goals: `CLAUDE.md`.

Conventions: *must* is a requirement; text in *italics* or marked "Note" is explanation. `S` = segment size, `P` = pad unit (4 KiB), `T` = commit interval, `R` = a log's write rate.

## 0. Decisions summary

| Topic                     | Decision                                                                                                                                                                    |
| ------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Language                  | Rust workspace                                                                                  |
| Target                    | Linux on ARM (aarch64/armv7) camera SoCs; portable, open-source. macOS supported for development (file images, raw `/dev/rdiskN`)                                           |
| Model                     | N circular logs on a raw block device. No GC, no mutable metadata                                                                                                           |
| Segment size `S`          | Format-time parameter, power of two, = AU. Default 4 MiB; `mkfs` reads `preferred_erase_size` on Linux                                                                      |
| Pad unit `P`              | 4 KiB                                                                                                                                                                       |
| Commit interval `T`       | 1 s, plus an early commit after each `KEY`                                                                                                                                  |
| Write chunk               | 256 KiB (tunable)                                                                                                                                                           |
| Records spanning segments | **Fragmented** so every segment is written completely (§3.4)                                                                                                                |
| Head finding              | On-disk binary search on `seg_seq ≥ s0`, plus a short forward verification scan (§7)                                                                                        |
| Time lookup               | **In-RAM segment index** built in the background after mount. It handles clock steps via epochs (§8)                                                                        |
| Superblocks               | Two immutable copies (first and last segment), written only by `mkfs`; every segment header carries a copy to rebuild them from (`cromo repair-sb`, §7.7) |
| Retention                 | Fixed volume: each log owns a range of segments sized at `mkfs`. Pool volume: logs share zones; a log keeps a guaranteed recorded duration or, best effort, what is left (§4)        |
| Bad segments              | Abandon, best-effort discard, continue. `seg_seq` is not tied to position (§7.3)                                                                                            |
| Power-fail signal         | Optional: `Recorder::power_fail` commits what is buffered and halts (R6.7). Correctness never depends on it                                                                 |
| License                   | MIT. It is GPL-compatible, so a future kernel port can include the code                                                                                                    |
| Out of scope for v1       | Protected clips, FEC, kernel module, cache-disable via CMD49; everything under [`docs/proposals/`](docs/proposals/)                                                 |

## 1. Model

CromoFS is a set of circular logs on a raw block device, not a general-purpose filesystem.

### Terms (aligned with Media over QUIC)

Media terms are MoQ's, so tracks and frames map one-to-one onto MoQ ([proposal 008](docs/proposals/008-moq-streaming.md)); storage terms are CromoFS's own.

| Term | Meaning | MoQ |
|---|---|---|
| **track** | One media sequence of one kind (HD video, SD video, audio, CV metadata), identified on disk by `(log, track_id)`. Configured by `TRACK_INFO` records | track |
| **group** | An independently decodable run of a track's frames: for video, from one `KEY` to the next (a GOP); for audio and metadata, one wall-clock second ([proposal 008](docs/proposals/008-moq-streaming.md)) | group |
| **frame** | One access unit (video frame, audio frame, metadata sample), stored as one record or a chain of fragments (§3.4) | object (one frame per object) |
| **alternate** | One of several video tracks of the same scene at different resolutions (§9; [proposal 001](docs/proposals/001-adaptive-playhead.md)) | alternate track (`altGroup` in the catalog) |
| **publisher** | A process that sends frames to the writer (to `cromod`, §11; the test recorder `cromo record` is its own publisher) | publisher |
| **subscriber** | A process playing or forwarding frames (`Playhead`, a MoQ origin, the cloud uploader) | subscriber |
| **log** | A ring of segments with its own retention; holds one or more tracks | (none: storage) |
| **segment** | One allocation unit of a log, written once front to back | (none: storage) |

### Rules

- **R1.1** Space is reclaimed only by overwriting a log's oldest segment; in a pool volume (§4), a log's oldest zone, by that log or another. There is no garbage collection, compaction or allocation map.
- **R1.2** There is no mutable metadata (no checkpoint, journal or inode table). All state is derived at mount from segment headers and records.
- **R1.3** Directory records (§7.5) only shorten that derivation: they are append-only, written once, and a reader that ignores them gets the same result.
- **R1.4** Within a log, writes are sequential and append-only, every segment is written front to back completely, and committed data is never rewritten in place.

### Invariants

Checked after every crash by the crash suite (`crates/cromo/tests/crash.rs`).

- **I1** After a crash, every committed record is recovered, absent media corruption, unless its segment has been reclaimed. A segment counts as reclaimed once the writer has begun overwriting it, even if that overwrite was not committed; in a pool volume, once any log has begun overwriting the first segment of its zone (R7.25).
- **I2** Recovery never yields a record that was not written in that form (CRCs, the `prev_crc` chain, `seg_seq`, `vol_uuid`).
- **I3** Per log, recovered records appear in write order: a subsequence of what was written. Uncommitted records may survive partially and with gaps, never out of order.
- **I4** No byte of committed data is rewritten until its segment is reclaimed.
- **I5** Every device write is `P`-aligned and goes either to the log's open segment, at or after the previous write offset, or to the summary block of a segment the log closed earlier (§6, deferred summary).
- **I6** Mount and all read paths perform no writes.
- **I8** (pool volumes) A log with policy `guaranteed(T)` always retains at least `min(T, everything it recorded)` of recorded duration (R8.5), unless a `retention_shortfall` was reported (R4.7). After a crash this holds for what was committed.
- **I9** (pool volumes) Every live segment belongs to exactly one log, and all live segments of a zone belong to that zone's owner and follow its base (R7.25).
- **I7** Host WAF (device bytes written / payload bytes) ≤ `1 + (P/2)/(R·T) + ε`, where ε covers headers. With lagging commits (R6.8) a log pads only when its tail is older than `max_lag`: `1 + (P/2)/(R·max(T, min(max_lag, P/R))) + ε`.

## 2. Volume layout

```
| SB0 (1 seg) | log 0 segs ... | log 1 segs ... | ... | SB1 (1 seg) |
```

- **R2.1** Segment `k` starts at byte `k·S`. SB0 is segment 0, SB1 the last whole segment, and the logs' segments lie between them.
- **R2.2** SB0 and SB1 are identical and written only by `mkfs`. Mount uses the first that validates.
- **R2.3** In a fixed volume each log is a contiguous range of segments (`first_seg`, `nsegs`) with its own ring. In a pool volume the logs share the segments between SB0 and SB1 (the data area) as zones (§4). Either way the log is the unit of retention.
- **R2.4** All logs of a volume share one device, one commit and one flush.
- **R2.5** Default `mkfs` layout (`sub:39 main:58 audio:3`): log 0 `sub` holds low-res video, log 1 `main` main video, log 2 `audio` audio only, sized to outlive every video tier. Segments are split by weight, with no log below 2 segments.
- **R2.6** `mkfs` writes only the superblocks, zeros over the rest of the first 64 KiB and over the tail past the last whole segment, a zeroed block wherever another legal segment size would put SB1 (so an earlier format's backup superblock can never be mounted), and optionally discards (`BLKDISCARD`) all segments as an FTL hint. It writes nothing else into log segments.
- **R2.7** Correctness never depends on erased contents: a header from a previous format is rejected by `vol_uuid`.

### Superblock (block 0 of SB0 and SB1)

| Off | Field       | Type      | Notes                                                                                                                           |
| --- | ----------- | --------- | ------------------------------------------------------------------------------------------------------------------------------- |
| 0   | magic       | u32       | `"A0SB"`                                                                                                                        |
| 4   | crc         | u32       | CRC32C of bytes 8..4095                                                                                                         |
| 8   | version     | u16       | 1                                                                                                                               |
| 10  | nlogs       | u16       | ≤ 8                                                                                                                             |
| 12  | incompat    | u32       | Feature bits a reader must understand: bit 0 `POOL` (§4), bit 1 `MULTI` (R2.13). Later: `ENCRYPTED` ([proposal 009](docs/proposals/009-encryption.md)), FEC |
| 16  | vol_uuid    | u8[16]    |                                                                                                                                 |
| 32  | sector_size | u32       | 512                                                                                                                             |
| 36  | pad_unit    | u32       | `P`                                                                                                                             |
| 40  | seg_size    | u32       | `S`                                                                                                                             |
| 44  | compat      | u32       | Ignorable feature bits                                                                                                          |
| 48  | dev_bytes   | u64       | Device size at format                                                                                                           |
| 56  | created_ns  | u64       |                                                                                                                                 |
| 64  | logs[8]     | 64 B each | `log_id u16, rsvd u16, first_seg u32, nsegs u32, rsvd u32, name [u8;48]`                                                        |
| 576 | zone_segs   | u32       | Pool volume: segments per zone. 0 in a fixed volume                                                                             |
| 580 | member_idx  | u16       | Multi-card volume: which member this superblock is on                                                                           |
| 582 | nmembers    | u16       | Members of the volume; 0 on a single device                                                                                     |
| 584 | members[8]  | 16 B each | `dev_bytes u64, first_seg u32, nsegs u32`: the member's size, its first segment in the volume's data area, its data segments    |

- **R2.8** Every magic begins with the bytes `41 30` ("A0"). All integers are little-endian; structures are fixed-layout.
- **R2.9** Every header (superblock, segment header, record header, summary) carries a CRC32C, and decoders reject a structure whose magic, CRC, version or field ranges are wrong, without panicking on any input.
- **R2.10** A superblock is valid only if `version` = 1, `incompat` has no bit other than `POOL` and `MULTI`, `sector_size` = 512, `S` is a power of two in [64 KiB, 256 MiB], `P` is a power of two in [512 B, 4 KiB], 1 ≤ `nlogs` ≤ 8, log `i` has `log_id = i`, and (fixed volume) each log has at least 2 segments and the logs lie in order between SB0 and SB1 without overlap.
- **R2.11** A pool volume has `POOL` set and `zone_segs` > 0 (both or neither), every log's `first_seg` and `nsegs` are 0, and there are at least two zones per log. The data area is cut into zones of `zone_segs` segments, the last one shorter if it does not divide evenly.
- **R2.12** A reader that finds an `incompat` bit it does not know must refuse the volume. *A v1 reader therefore refuses a pool volume.*
- **R2.13** **Multi-card volume**: 2 to 8 member devices strapped into one pool volume (one `cromod`, one set of logs). `MULTI` is set with `nmembers` > 0 (both or neither), and the volume is a pool volume. Every member carries its own SB0 and SB1 (R2.1), identical on all members but for `member_idx` and `dev_bytes` (the member's own size), so any one card describes the set. A member's data area is the whole zones that fit between its SB0 and SB1; the volume's data area is the members' in order: member `m` holds segment indexes `first_seg .. first_seg + nsegs`, index `i` at its segment `1 + i − first_seg`. *A global segment index names a member and an offset with no table lookup beyond the superblock, so headers, `Ptr`s, the zone table and readers are unchanged.* `mkfs` given several devices makes one; a zone never spans members.
- **R2.14** **Member states.** A member is `ok`, `read_only` (its writes fail as write-protected: the card wore out, R10.5) or `missing` (absent, or failed: it fails four writes in a row or a flush). A missing member's segments read and write with an error, as bad segments do (§7.3): each log has a gap where its zones were, and the volume is degraded, not unusable. A read-only member's zones stay readable. The allocator never takes a zone on a member that is not `ok` (R4.8); a writer whose segment is on one gives up the rest of that zone at once. The volume becomes read-only (R7.13) only when no member is writable. A member that returns (same volume, same `member_idx`) has its zones read again: they rejoin their logs as older footage. Separate cards that are not strapped are separate volumes.

## 3. Segment format

```
| seg hdr (4 KiB) | rec | rec | ... | rec | PAD | rec ... | summary (4 KiB) |
  ^ 0                                               data ends ^      ^ S − 4 KiB
```

- **R3.1** The data area is `[4 KiB, S − 4 KiB)`; records are 8-byte aligned.

### 3.1 Segment header

| Off | Field | Type | Notes |
|---|---|---|---|
| 0 | magic | u32 | `"A0SG"` |
| 4 | crc | u32 | CRC32C of bytes 8..4095 |
| 8 | version | u16 | |
| 10 | log_id | u16 | |
| 12 | flags | u32 | |
| 16 | vol_uuid | u8[16] | |
| 32 | seg_seq | u64 | Per log, strictly increasing, never reused, **not** tied to position |
| 40 | seg_idx | u32 | Physical index within the log, for self-checking; in a pool volume, within the data area |
| 44 | ntracks | u16 | |
| 46 | dir_every | u16 | This writer puts a directory (§7.5) in every segment whose `seg_seq` is a multiple of this; 0 = none |
| 48 | t_first | i64 | `t_key` of the first record (§8) |
| 56 | epoch | u32 | Clock epoch at segment start (§8) |
| 60 | rsvd | u32 | |
| 64 | tracks[16] | 48 B each | `last_kf: Ptr`, `last_rap: Ptr`, in effect at segment start |
| 832 | rec_cum_ns | u64 | The log's recorded duration at the segment's first record (R8.5) |
| 840 | policy | 16 B | `class u8` (0 best effort, 1 guaranteed), `rsvd u8`, `min_zones u16`, `weight u32`, `retain_ns u64`: the log's retention policy when the segment was opened (R4.4). All zero reads as best effort, weight 1, `min_zones` 2 |
| 856 | hints[8] | 20 B each | Multi-card volumes: `seq u64, rec_cum_ns u64, epoch u32` per log (R3.17). Zero elsewhere |
| 1016 | rsvd | | zero to 1023 |
| 1024 | sb_copy | 1024 B | The superblock block's bytes 0..1023 (R3.16) |
| 2048 | rsvd | | zero to 4095 |

`Ptr` (24 B) = `seg_idx u32, offset u32, seg_seq u64, pts i64`.

- **R3.2** `seg_seq` starts at 1 per log, strictly increases, is never reused, and is not tied to position.
- **R3.15** Every header carries `rec_cum_ns` and the policy, in fixed and pool volumes; `rec_cum_ns` never decreases along a log. In a pool volume `seg_idx`, and `Ptr.seg_idx`, count from the start of the data area.
- **R3.16** Every segment header carries `sb_copy`: the first 1024 bytes of the volume's superblock block, verbatim (the rest of that block is zero). The header CRC covers it, and the copy validates exactly as SB0 does. *It costs no I/O: the header block is written anyway.*
- **R3.17** In a multi-card volume every header also carries `hints`: for each log of the volume, the highest `seg_seq` it had used when this segment was opened, its recorded duration and its clock epoch (exact for the header's own log). The header's `sb_copy` is the superblock of the member the segment is on. *A log's newest segments may all be on a card that is absent at the next mount; the other logs' headers on the cards that are there remember roughly where it was (R7.29).*
- **R3.3** A `Ptr` is valid only if the segment at `seg_idx` still carries `seg_seq`. An all-zero `Ptr` means none. `offset` points at the record's first fragment.

### 3.2 Record

| Off | Field | Type | Notes |
|---|---|---|---|
| 0 | magic | u32 | `"A0RC"` |
| 4 | hdr_crc | u32 | CRC32C of bytes 8..63 |
| 8 | seg_seq | u64 | Must equal the segment header's |
| 16 | rec_idx | u32 | Sequential within the segment, starting at 0 |
| 20 | len | u32 | Payload bytes in **this fragment** |
| 24 | prev_len | u32 | Total aligned size of the previous record, for backward traversal (0 for the first) |
| 28 | track_id | u8 | 0xFF for PAD |
| 29 | ftype | u8 | `KEY=1, SEEK_P=2, OTHER=3, INFO=4, PAD=5, DIR=6`; v2 adds `WRAP=7` ([proposal 009](docs/proposals/009-encryption.md)) |
| 30 | flags | u16 | `FRAG_FIRST`, `FRAG_MID`, `FRAG_LAST`, `CLOCK_DISCONT` |
| 32 | pts | i64 | Track timebase |
| 40 | dts_delta | i32 | `pts − dts`, in track timebase (32 bits, like MP4's composition offset) |
| 44 | prev_crc | u32 | `hdr_crc` of the previous record in this segment, or the segment header's CRC for record 0 (§7.2) |
| 48 | t_key | i64 | ns (§8); INFO and PAD records carry the current `t_key` |
| 56 | payload_crc | u32 | CRC32C of this fragment's payload |
| 60 | total_len | u32 | Full payload length (same in every fragment) |

- **R3.4** A record's `seg_seq` equals its segment header's, `rec_idx` counts from 0 within the segment, and `prev_crc` is the previous record's `hdr_crc` (the segment header's CRC for record 0).
- **R3.5** Payloads are opaque: CromoFS never parses them.
- **R3.6** `ftype` comes from the publisher: `KEY` for an IDR or keyframe, `SEEK_P` for a frame that references only the GOP keyframe or a long-term reference, `OTHER` for any other frame (audio uses `OTHER`).
- **R3.7** `TRACK_INFO` (`INFO`: track id, kind, codec fourcc, timebase, width/height or rate/channels, extradata; ≤ 2 KiB per track) is written as the first records of every segment and again whenever a track's configuration changes.
- **R3.8** `PAD` covers the gap to the next `P` boundary; a gap under 64 bytes extends the pad to the following boundary; a trailing gap under 64 bytes at the end of the data area is zero-filled.

Note: payload conventions used by `cromo-media` and the tools, not checked by the filesystem:

- video `avc1` / `hvc1`: one access unit per record, as NAL units with 4-byte big-endian length prefixes (the MP4 sample format). Parameter sets live out of band in the extradata (`avcC` / `hvcC`); when they change, the publisher writes a new TRACK_INFO. AUDs are dropped. pts and dts in a 90 kHz timebase.
- audio `mp4a` (AAC): one raw AAC frame per record (no ADTS header); extradata is the AudioSpecificConfig; timebase = sample rate.
- Opus (`Opus`, extradata = OpusHead) and VP8/VP9/AV1/AV2 video are reserved for a later milestone (see [implementation](docs/implementation.md), Later); the tools don't ingest them yet.

### 3.3 Segment summary (at `S − 4 KiB`)

| Off | Field | Type |
|---|---|---|
| 0 | magic | u32 `"A0SM"` |
| 4 | crc | u32 |
| 8 | seg_seq | u64 |
| 16 | t_last | i64 |
| 24 | nrecs | u32 |
| 28 | nraps | u16 |
| 30 | flags | u16 (`TRUNCATED`) |
| 32 | epoch_last | u32 |
| 36 | hdr_crc | u32 | CRC of this segment's header. Binds the summary to it: after a reformat, seqs restart at 1 in segment 0, so a stale summary from the previous volume has the right `seg_seq` at the right position |
| 40 | raps[] | 24 B each: `offset u32, track_id u8, ftype u8, rsvd u16, pts i64, t_key i64` (≤ 169 entries) |

- **R3.9** A summary is valid only for the segment header whose CRC it carries in `hdr_crc`.
- **R3.10** The RAP table lists every `KEY` and `SEEK_P` in the segment (audio is not indexed). If it overflows, it is truncated and flagged `TRUNCATED`.
- **R3.11** A segment whose summary is missing, invalid or truncated (for RAP lookups) is scanned instead.

### 3.4 Fragmentation

- **R3.12** A record that does not fit in the remaining data area is split: `FRAG_FIRST` in this segment, then `FRAG_MID`/`FRAG_LAST` at the start of the next segment's data area, after its header and `TRACK_INFO` records. Every segment's data area is therefore filled completely.
- **R3.13** Readers reassemble fragments by `(track_id, pts)` across consecutive segments and drop a fragment whose predecessor was reclaimed or lost.
- **R3.14** `Ptr` and RAP offsets always point at `FRAG_FIRST`.

## 4. Tracks and logs

- **R4.1** Audio is recorded once, however many video tiers there are, in its own log: track 0 of the log named `audio`. On a volume without such a log it is track 1 of log 0.
- **R4.2** Tracks within a log are interleaved in arrival order. A log has at most 16 tracks; a volume at most 8 logs.

Sizing and endurance: [RATIONALE](RATIONALE.md) §4.

### Pooled zones

In a fixed volume a log keeps a fixed number of bytes, so its retention in time floats with its bitrate. A pool volume (`mkfs --zone-size`, R2.11) lets a log keep a guaranteed duration instead, whatever its bitrate, with the rest of the card going to the other logs. *The typical use: 30 days of SD video and audio, HD for as long as the remaining space allows.*

- **R4.3** A zone belongs to one log at a time. A log writes a zone front to back, one segment after the other as in a ring (§5, §6: header barrier, deferred summary, fragmentation), then moves into another zone (R4.6). Its zones, in the order it entered them, are its ring.
- **R4.4** Each log has a policy: `guaranteed(T)` keeps at least the newest `T` of recorded duration (R8.5); `best_effort(weight, min_zones)` keeps what the guaranteed logs leave, shared between best-effort logs by `weight`, and is never taken below `min_zones` zones by another log. The policy is recorder configuration (`Recorder::set_policy`, `--retain`), not part of `mkfs`. The writer stores it in every segment header, and a recorder started without configuration continues with the policy in each log's newest header; a log never written is `best_effort(1, 2)`.
- **R4.5** A log enters a zone by writing the header of the zone's first segment, with the header barrier (R6.3). From then the whole zone is reclaimed for its previous owner. If that write fails, the log does not enter the zone at its second segment: it abandons the segment (R7.10), picks another zone, and does not try that zone again until the recorder restarts. *So a zone's first valid header is always its owner's.* Summaries still held (R6.4) for segments of a zone are dropped when any log enters it.
- **R4.6** When a log needs a zone it takes, in this order: (1) a free zone, lowest first; (2) the oldest zone of a guaranteed log, if expired: that log has recorded at least its `T` since it entered its next zone (the longest-expired first); (3) the oldest zone of the best-effort log that retains the most recorded duration per unit of `weight`, among the best-effort logs owning more than their `min_zones` and the log itself (which gives nothing up by reusing its own oldest zone); (4) its own oldest zone, if it owns at least two; (5) owning fewer than two, the oldest zone of another log that owns at least two (best-effort logs first, then the one owning the most); (6) its only zone. Another log's newest zone is never taken. *Rule 5 gives every log a zone to write and one to move into, so a frame that crosses a zone boundary never lands on its own first fragment.* The choice is a function of the zone table (R7.23), the policies and the logs' recorded durations only; nothing about allocation is stored.
- **R4.7** A guaranteed log whose unexpired zone is taken has lost footage it owed: by itself under rule 4 or 6, or by a log with fewer than two zones under rule 5. The writer counts a `retention_shortfall` for that log (`WriterStats::retention_shortfalls`, and in the recorder's stats) and keeps recording. In no other case is an unexpired zone of a guaranteed log taken.
- **R4.8** **Multi-card volumes** add placement to R4.6. Zones on members that are not `ok` (R2.14) take no part: they are neither free nor anyone's to give up, and they do not count towards a log's zones. Among free zones a log takes the one on the member holding the fewest other logs' newest zones (heads spread over the cards, so bandwidth adds up and each card has fewer allocation units open), and a guaranteed log first prefers the least worn member (`Recorder::set_member_wear`, §10); ties go to the lowest zone. Which zone is reclaimed under rules 2 to 6 is not changed by placement: reclaiming anything but a log's oldest zone would cut a hole in its footage.

Note: a guaranteed log settles at `T` plus at most two zones (its partly expired oldest zone and its partly written newest). The card stays full; what a zone costs is the stale part of each log's newest zone, about one zone on average with two logs. A maximum retention (delete after `T`) is not provided: expired zones are reused only when space is needed. A frame must fit in the log's zones other than the one it starts in (R5.6); with zones of hundreds of segments that is every frame.

## 5. Write path

```
caller ──append(log, track, ftype, pts, dts, wall_ns, bytes)──▶ LogWriter[log]  (RAM buffer)
                                                                  │
                         Recorder::commit (every T, or after KEY) ┘──▶ pwrite (O_DIRECT, aligned) ──▶ flush
```

- **R5.1** A `LogWriter` owns one log's open segment and keeps in RAM its write offset, `last_kf`/`last_rap` per track, the open segment's RAP list, the track configurations and the clock state (§8).
- **R5.2** It serializes records into an aligned buffer and writes full chunks (256 KiB by default) as they fill.
- **R5.3** On entering a segment it writes the header (§6, R6.3) and the `TRACK_INFO` records; at the end of the data area it fragments (R3.12); when the data area is full it closes the segment (summary: R6.4).
- **R5.4** `Recorder::commit` writes each log's buffer (padded to `P`, or with lagging commits its whole blocks, R6.8), then issues one `flush()`, then writes the deferred summaries (R6.4). `Recorder::sync`, `close` and `power_fail` always pad, so they make everything appended durable.
- **R5.5** The caller decides when to commit; `cromo record` commits every `T` (1 s) and after each `KEY`.
- **R5.6** A `Recorder` owns all of a volume's `LogWriter`s and is single-threaded: its owner calls `append` and `commit`. It never silently drops a frame: a frame it cannot store (one that would wrap the ring, or in a pool the log's zones, onto its own first fragment) is an error, and data dropped by an abandoned segment (R7.10) is counted.

### Test recorder (`cromo record`)

TS ingest is not part of the product interface; publishers write frames to `cromod` (§11). `cromo record` is a test tool that owns the volume itself; `cromo publish` is the same front end sending to a daemon.

A minimal daemon in front of the `Recorder`. Input is an MPEG transport stream on stdin or a FIFO (ffmpeg or an encoder's TS output); `cromo-media::ts` demuxes it (PAT/PMT, PES with 33-bit PTS/DTS unwrapped). Video elementary streams map to logs in input order (default: the first to `main`, the second to `sub`); AAC goes to log 0.

- **Timestamps** are the encoder's pts/dts. **Wall time** follows the encoder clock from one anchor `(dts, system time)` shared by all tracks, so it is smooth and A/V-consistent; when arrival drifts more than 2 s from the prediction (a clock step, a stalled encoder), the anchor resets, and a step back becomes a new clock epoch (§8).
- **Ordering**: the TS muxer interleaves tracks only roughly, so frames wait in a 1.5 s reorder buffer and reach each log in wall-time order. Later stragglers are clamped and counted (`late`).
- **Commits** every `--commit-ms` (1 s) and after each keyframe. SIGINT/SIGTERM or end of input drains the buffer, commits and closes.
- **Audio** goes to the volume's audio log by default (R4.1).
- **Power-fail signal**: SIGUSR1, or SIGPWR on Linux, calls `power_fail` (R6.7) within about 5 ms and exits with an error. Frames still in the reorder buffer are not written.
- **Retention** (pool volumes): `--retain LOG:DURATION` sets a log's policy to `guaranteed` (R4.4); it stays in force for later runs.
- **Metrics**: every `--stats-secs`, a line on stderr and a JSON object to `--stats-file`: frames, bytes, write rate, host WAF, commits, flush latency p50/p99/max, resyncs, late frames, TS drops.

`scripts/e2e-record.sh` replays a two-tier + AAC TS in real time into `cromo record` and exports each track as a raw stream and checks every frame and audio packet bit-exact; `scripts/soak.sh` runs a long CBR feed with a monitor reading the live volume.

## 6. Commit and durability

- **R6.1** Data is durable only after `flush()` (the card has a volatile write cache). On Linux, `flush()` is `fdatasync()` on the block device.
- **R6.2** The writer never rewrites a partially written block: a commit pads forward with `PAD`, and the next commit starts after the pad.
- **R6.3** **Header barrier:** on entering a segment, the writer writes the 4 KiB header block alone and flushes before any record goes into the segment. ([RATIONALE](RATIONALE.md) §6.)
- **R6.4** **Deferred summary:** a closed segment's summary is written only after the next flush. If the ring wraps onto the segment first, the summary is dropped. Closing the recorder flushes once more so the last summaries are durable. ([RATIONALE](RATIONALE.md) §6.)
- **R6.5** `append` closes a full segment before advancing the clock for the new frame, and opens the next segment after it, so a summary's `t_last`/`epoch_last` describe its own records and the next header's `t_first` is the new frame's time.
- **R6.6** Metrics: flush latency (p50/p99/max), commit bytes, pad bytes, achieved host WAF.
- **R6.7** **Power-fail hook (optional):** `Recorder::power_fail` pads each log to `P`, writes its remaining buffer (less than one chunk plus `P` per log) and issues one `flush()`; it opens no segment and writes no summary. It attempts every log and the flush even if a log's write fails. The recorder is then halted: `append`, `set_track` and `commit` fail with `Halted` without touching the device, until `resume` (a false alarm), after which it continues as after a commit. A power cut without the call, or during it, is an ordinary crash (I1–I6). ([RATIONALE](RATIONALE.md) §6.)
- **R6.8** Lagging commits (`max_lag`, default 2 s; 0 turns them off): at a commit, a log whose buffer ends inside a block writes only its whole blocks and keeps the partial block in RAM, unless the oldest record not yet written completely is `max_lag` old or older (by the wall time of the newest frame appended to any log), in which case it pads as in R6.2. *A low-rate log (audio at 64 kb/s writes 8 KiB/s) then never pads in steady state, a sparse one pads at most every `max_lag`, and a power cut loses at most `max(T, P/R)` of a log, bounded by `T + max_lag`.*
- **R6.9** Each log has a durable mark `(seg_seq, offset)` (`LogPosition::durable`): everything before it was on the device at the last successful flush, so a record that ends at or before it survives a power cut (I1). `sync` moves it to the end of what was appended.
- **R6.10** In a multi-card volume a flush (a commit, the header barrier) flushes every member written since its last flush, in parallel, and no other. A commit is durable when all of them are. A member that fails a flush is `missing` from then on (R2.14) and the flush succeeds for the others: what was on that member is lost with it.

Note: host WAF from padding is `1 + (P/2)/(R·T)`; at 1 s and 4 KiB, 8 Mb/s → 1.002, 1 Mb/s → 1.016 (I7).

## 7. Mount and recovery

- **R7.1** Mount is read-only (I6) and runs per log.

### 7.1 Classify segments

Probing segment `i` reads its header and classifies it as `CUR(seq)` (valid, matching `vol_uuid` and `log_id`, `seg_idx == i`), `NONE` (readable but not a valid header for this volume and log) or `ERR` (I/O error).

- **R7.2** Probing classifies every segment as exactly one of `CUR`, `NONE`, `ERR`.

### 7.2 Find the head

- **R7.3** `K = 8` is the number of segments in a row that may lack a current header (the writer gives up beyond it, R7.10). `s0` is the `seg_seq` of segment 0, or of the first `CUR` segment among the next `K` if segment 0 is `NONE` or `ERR`. A log with no `CUR` segment among its first `K + 1` is empty: its head is segment 0, offset 4 KiB.
- **R7.4** The head is the last segment satisfying `CUR(i) ∧ seq(i) ≥ s0`, found by binary search (re-probing `i+1`, `i+2`, … on `ERR`), then verified by scanning up to `K + 1` headers past it (`K` abandoned segments, then the one behind them) and moving forward to any `CUR` with a higher seq, repeatedly.
- **R7.5** A segment's valid records are the longest chain from 4 KiB in which every record passes: `hdr_crc`, matching `seg_seq`, sequential `rec_idx`, `prev_crc` equal to the previous record's `hdr_crc`, `payload_crc`. Where a record fails at an offset that is not a multiple of `P`, the chain may continue at the next multiple of `P`, with a record that passes the same checks against the last valid one (the gap is what a crash tore, R7.6); otherwise valid data ends there. ([RATIONALE](RATIONALE.md) §7.2, the chain.)
- **R7.6** The writer resumes at the next multiple of `P` at or after that end, and never writes the block that holds the end again: it may already be durable (R6.8), and a written block is not rewritten (I4, R6.2). ([RATIONALE](RATIONALE.md) §7.2.)
- **R7.7** From the head segment's scan, recovery rebuilds the RAP list, `last_kf`/`last_rap`, the track configurations (from the previous segment if the head has no `INFO`) and the clock: the epoch is the header's plus the number of `t_key` decreases among the records.
- **R7.8** A head segment is full when its data area has no room for another record header. If it is full and its summary is missing, the writer writes the summary after its next flush and nothing else into that segment; if the summary is present, it writes nothing into it. Either way the next record opens the next segment. Mount itself never writes.
- **R7.9** The tail is the oldest `CUR` segment: head + 1 when the ring is full, otherwise the first `CUR`.

Note: cost is O(log n) header reads, plus K + 1, plus one segment scan (≤ `S`).

### 7.3 Bad segments

- **R7.10** On a write error the writer retries once, then abandons the segment: best-effort discard, move to the next segment with `seg_seq + 1`, count it (`abandoned_segments`). Buffered data for the abandoned segment is dropped (`dropped_bytes`; at most one commit interval or chunk). More than `VERIFY_WINDOW` (8) abandoned segments in a row is `DeviceFailed`.
- **R7.11** The writer advances segment index and `seg_seq` together, including on abandonment, so each live seq has one position. A fixed log of `n` segments holds live seqs only in `(head_seq − n, head_seq]`, and readers ignore headers outside that window; for a pool volume see R7.25.
- **R7.12** Readers treat non-`CUR` and out-of-sequence segments as holes.
- **R7.13** A write-protect error (the card is worn out, §10) makes the volume read-only: recording stops, playback continues.

### 7.4 Background index build

- **R7.14** After mount, a background task builds the segment index (§8) from every segment's header and summary (about 2 × 4 KiB read per segment); writing can start immediately, and time queries wait for the index or, with a single epoch, binary-search on disk.
- **R7.15** A segment is scanned instead of read from its header and summary when it has no valid summary, its summary spans an epoch change (`epoch ≠ epoch_last`), its RAP table is truncated (RAP lookups only), or it starts an epoch span or is a log's first segment (`t_first` is only a lower bound).
- **R7.16** `LogReader::refresh` catches up with a running writer (find the head, drop reclaimed entries and rescan the new first one, re-index trailing entries without a summary, probe new segments), and the result equals a fresh build. Readers sharing a segment cache evict re-indexed segments.

Note: the index costs ~48 B per segment (3 MB for 250 GB at 4 MiB). Build times: [RATIONALE](RATIONALE.md) §7.4.

### 7.5 Directories

- **R7.17** Every segment whose `seg_seq` is a multiple of `dir_every` (default 128) starts with a `DIR` record at 4 KiB, before its `INFO` records, listing for up to `dir_every` earlier segments of the log (oldest first) `seg_idx`, `seg_seq`, header CRC, `epoch`, `t_first`, `t_last`, `epoch_last` and summary flags (48 B each).
- **R7.18** A directory lists only closed segments whose summary write succeeded, and is written after the segment's header-barrier flush, so everything it lists is durable before it.
- **R7.19** After a restart the writer seeds the list from the headers and summaries of the segments before the head (at most `dir_every` probes).
- **R7.20** A cold build reads each directory segment's header and `DIR` record in one read, takes listed live segments from it, and probes every other live seq; segments that need a scan (R7.15) are still scanned.
- **R7.21** The oldest `VERIFY_WINDOW + 2` live seqs are always probed, never taken from a directory.
- **R7.22** A build from directories equals a full probe (`LogIndex::build_by_probing`). A torn or missing `DIR` record just means probing that range.

### 7.7 Superblock repair

Mount needs a superblock: the geometry, the log layout and `vol_uuid` are nowhere else. If SB0 and SB1 are both lost, every segment is intact but unreadable.

- **R7.26** `find_superblocks` (`cromo repair-sb`) looks for superblock copies (R3.16) without knowing the geometry: for each legal segment size `S` it reads headers at multiples of `S` near the start, near the end and across the device. A copy is a candidate only if it describes the header it came from: the same `vol_uuid`, `seg_size = S`, and the header's offset is where the copy's layout puts its `log_id` and `seg_idx`. Distinct candidates (an older format's headers survive a reformat) are reported newest `created_ns` first; headers with a damaged copy are skipped.
- **R7.27** Repair writes the chosen candidate's block as SB0 and SB1, byte-identical to what `mkfs` wrote. It is the only code besides `mkfs` that writes a superblock, it is explicit and offline, and with more than one candidate or a volume that still mounts it needs the operator's confirmation.
- **R7.28** Mount reads SB0, else SB1, as before: it never reads `sb_copy` and stays read-only (I6). A volume whose superblocks were lost before any segment was written has no copy and cannot be rebuilt.

### 7.6 Pool volumes

- **R7.23** The zone table is read at mount, with one header read per zone: a zone's owner is the log of the valid header (matching `vol_uuid`, `seg_idx` and a known `log_id`) in its first segment, looking up to `K` segments further if that one is `NONE` or `ERR`; a zone with none is free. A header at offset `k` with `seg_seq = s` gives the zone's base `b = s − k` and the owner's `rec_cum_ns` and policy on entering.
- **R7.24** A log's zones are ordered by base; the newest is its head zone. The head is found inside it as in R7.4, with the predicate `CUR(i) ∧ seq(i) = b + k` for the segment at offset `k`, and the verification scan bounded by the zone's end. Every later step (R7.5–R7.8) is unchanged.
- **R7.25** The segment at offset `k` of a zone with base `b` is live for the zone's owner only if it is `CUR` for that log with `seg_seq = b + k`, and below the base of the log's next zone. *This replaces the live window of R7.11: any other header is from an earlier tenancy of the zone or from an abandoned segment.* Reclaim is per zone: once a new owner's first header is durable, readers drop the whole zone for its previous owner at the next refresh, although most of its segments still hold the old headers and data. A crash before that header is durable leaves the zone with its previous owner, without its first segment if the header write tore. Directories (R7.20) and `LogReader::refresh` (R7.16) work as in a ring, with a seq's position taken from the zone table.
- **R7.29** **Mount with a member missing** is allowed. Readers see each log's zones on the members present. A writer cannot know how far a log had got on the missing member, and must not reuse its sequence numbers: before a log's next segment it moves to a new zone and to a `seg_seq` above (a) the highest it knows for the log, from the log's own headers and the hints in every zone's first header (R3.17), plus the number of segments on the missing members, and (b) the wall-clock time of the frame in seconds × 2^20. It also starts a new clock epoch. *(a) is exact enough whenever some header on a present member was written after the log's last zone change; (b) covers the rest wherever the clock is set, since no log opens 2^20 segments a second. Either way the returning member's segments sort before what was written without it.*

Note: on the 256 GB card with 1 GiB zones the table is 233 reads, about 70 ms in a native slot. `LogReader::refresh` reads it again each time (`Logs::refresh` once for all logs).

## 8. Time

- **R8.1** `t_key` is the wall clock in ns, per log: a backward step ≤ 2 s is clamped to the previous `t_key`; a larger backward step starts a new epoch (`epoch += 1`, `t_key = wall`); a forward jump > 60 s sets `CLOCK_DISCONT`.
- **R8.2** Within an epoch `t_key` never decreases, and it decreases exactly where the epoch increments; records do not store the epoch.
- **R8.3** The segment index (`cromo::LogIndex`, in RAM) holds `(seg_idx, seg_seq, epoch, epoch_last, t_first, t_last, has_summary)` per segment, ordered by `seg_seq`, grouped into epoch spans `(epoch, first, last, t_start, t_end)`; a segment where the clock stepped back belongs to two spans. Each span is binary-searchable by `t_first`.
- **R8.4** A time lookup returns every match (one per epoch covering `t`), ordered by `seg_seq`.
- **R8.5** Recorded duration: per log, the writer accumulates `rec_cum_ns` from the step between consecutive records' `t_key`s, counting at most 2 s per step and nothing across a new epoch or a `CLOCK_DISCONT`. It never decreases. Retention (R4.4) is measured in it, not in wall-clock time: *a clock jump expires nothing, and time the recorder was off does not count.*
- **R8.6** Each segment header stores `rec_cum_ns` as of its first record. After a restart the writer continues from the head segment's header plus the steps between its valid records, counted the same way.

Why epochs: [RATIONALE](RATIONALE.md) §8.

## 9. Read path

### API (`cromo::LogReader`)

```rust
let vol = Volume::open(dev)?;
let rd = LogReader::open(&vol, log_id)?;                    // builds the index (§7.4)
for rap in rd.find_time(track, t) {                        // one per clock epoch covering t, in log order
    let frames = rd.decode_from(&rap).unwrap();             // KEY, then SEEK_P, then the track forward
    for f in frames { /* f.pts, f.dts, f.ftype, f.t_key, f.epoch, f.data */ }
}
let rap = rd.rap_at_or_before(track, &span, t);            // trick play, within one epoch span
let units = rd.decodable(&rap);                             // [KEY] or [KEY, SEEK_P]
let back = rd.raps_backward(track, rap.pos);               // fast rewind (log order, crosses epochs)
let fwd = rd.raps_forward(track, rap.pos);
let audio = rd.frames_at_time(&span, t);                    // non-RAP tracks: skip t_key < t
let info = rd.track_info(rap.pos, track);                 // config in effect at a position
```

- **R9.1** A position (`Pos`) is `(seg_seq, offset)`, stable and ordered.
- **R9.2** Every read that returns frames re-validates `seg_seq`, so a segment reclaimed meanwhile reads as a hole, never as wrong data; on a mismatch mid-read the reader skips to the new tail.
- **R9.3** If no RAP is left at or before `t` (ring tail), `find_time` returns the first RAP after `t` in the same epoch.
- **R9.4** A reader may see records up to the writer's write offset; only data written before the last commit's flush is guaranteed to survive power loss.

### Playhead (`cromo::Playhead`)

```rust
let mut v = Playhead::new(track);
v.seek_time(&rd, None, t);                                  // or Some(epoch)
while let Some(p) = v.next(&rd) { /* p.frame, p.lead_in, p.config_changed; v.track_info() */ }
let mut a = Playhead::new(audio_track);                    // audio in step with the video start
a.seek_time(&rd, Some(first.frame.epoch), first.frame.t_key);
```

- **R9.5** A playhead returns one track's frames in decode order as `LogFrame` (track, frame type, pts/dts, `t_key`, epoch, `clock_discont`, payload) with `lead_in` and `config_changed`. It holds only a position on one track of one log; each call borrows a `LogReader`, which may be refreshed between calls.
- **R9.6** `seek_time(rd, epoch, t)` (`None`: the latest epoch whose span covers `t`) targets the track's first frame in that epoch with `t_key ≥ t`. A video track (by its `INFO`; without one, a track with RAPs) starts decoding at the RAP at or before it in log order; if that RAP or its `KEY` is gone (ring tail), at the next decodable RAP of the epoch. Other tracks start at the frame itself. Frames before `t` are lead-in.
- **R9.7** A `SEEK_P` start returns its GOP's `KEY` first, flagged `lead_in`, and skips the frames between them.
- **R9.8** `seek_rap(rd, dir)` moves to the next or previous decodable RAP from where decoding last started, across epochs. `seek_oldest` and `seek_newest` go to the ends of the log.
- **R9.9** `next(rd)` returns the track's frames in log order (`frames(rd)` is the same as an iterator). `config_changed` marks a `KEY` whose configuration differs from the previous `KEY`'s; `track_info()` is the configuration at the last frame read; `clock_discont` and epoch changes mark clock steps.
- **R9.10** At the end of the reader's index `next` returns `None`; after `refresh` it continues after its last frame, skipping anything reclaimed meanwhile.

### AdaptivePlayhead (`cromo::AdaptivePlayhead`)

One camera recorded at several resolutions, played as one track. Each resolution is an *alternate*: a `(log, track)` video track of the same scene. The HD ring is shorter than the SD ring, and HD may have gaps (motion-gated recording), so the best resolution available changes along the timeline. It does not handle audio (R4.1): the application plays that with its own `Playhead`, aligned by `t_key`.

- **R9.12** An `AdaptivePlayhead` drives one `Playhead` per alternate (`new` with a list, or `auto`: every video track on the volume) and returns `AdaptiveFrame { frame, alternate, lead_in, switched, config_changed }`. Alternates are ranked by pixel count from their `INFO`. An alternate is *available* at wall time `T` if it has a decodable RAP at or before `T` and its frames continue from there to `T` with no two consecutive frames more than `max_gap` (default 2 s) apart. Under `Auto` (the default policy) it plays the best alternate available. *The ring tail, a recorder restart and motion gating all look the same: a gap.*
- **R9.13** Frames returned for display (not `lead_in`) are continuous in wall time: none is returned twice, and no time is skipped while an allowed alternate covers it. Each frame keeps its own alternate's pts/dts; the common timeline is `t_key`.
- **R9.14** A switch to a preferred alternate (it became available, or the policy changed) happens at that alternate's next RAP after the current position: the current alternate's frames before the RAP's time, then the target from the RAP, with no lead-in other than the `KEY` of a `SEEK_P`. The target is looked for once per RAP of the current alternate, and at every frame after a policy change or while the target's next RAP is not recorded yet. `switched` marks the first frame returned from another alternate than the frame before.
- **R9.15** When the current alternate stops (its next frame is more than `max_gap` after the last one returned, or it has none), the playhead switches to the best allowed alternate that has a frame within `max_gap` after the last one returned: decoding starts at that alternate's RAP at or before the resume time, and frames before it are flagged `lead_in`. If no allowed alternate covers that time, it goes on with whichever resumes first.
- **R9.16** `set_policy` at any time: `Max { height }` allows alternates no taller than `height` (if none, the smallest); `Fixed(alternate)` plays that one only, never falls back and skips its gaps. A change takes effect as in R9.14.
- **R9.17** `seek_time` starts at the best allowed alternate available at `t`, else at the one whose recording resumes soonest after `t`; `seek_oldest` and `seek_newest` use the oldest and newest time of any allowed alternate; `seek_rap` steps through the current alternate's RAPs. At the end of the index `next` returns `None` and continues after a refresh: an alternate with no further frame is taken to have stopped only if another is recorded more than `max_gap` past it, since otherwise that is just the live edge.
- **R9.18** Epoch numbers are per log and not comparable. At wall time `T` the spans covering `T` are matched by rank, the latest in one log with the latest in the other. If the target has fewer spans covering `T` than the current log, the time is ambiguous and the playhead does not switch there.
- **R9.19** Any number of adaptive playheads, with different policies, can share one `Logs` from several threads; each returns what it would alone.

### Seek to time t

1. Find the epoch spans covering `t`; in each, binary-search the last segment with `t_first ≤ t`.
2. From the summary (or a scan), take the last RAP of the track in that epoch with `t_key ≤ t`, walking back through earlier segments of the span until one qualifies (one 4 KiB summary read per step).
3. For a `SEEK_P`, also find the track's nearest preceding `KEY` (`key_for`).
4. Decode `KEY`, then `SEEK_P`, then forward: a few reads and at most about 1 s of decoding, whatever the GOP length.

### Trick play

Fast rewind walks RAPs backwards (summary within a segment, the index across segments); smooth 1× reverse decodes forward from each RAP and presents in reverse (client-side, ~1 s buffer); scrubbing may use log 0's low-res tier. Without `SEEK_P`, RAPs are keyframes only.

### Scope

- **R9.11** The library stops at frames: containers, packetization and A/V alignment belong to the application (MSE, MoQ, WebRTC). `cromo export` writes raw streams (Annex B, ADTS) through a playhead, for checking recordings.

## 10. Health and failure handling

- **R10.1** `cromo-health` reads Micron CMD56 (`arg 0x110005FB`, Linux `MMC_IOC_CMD`, native SD host, `CAP_SYS_RAWIO`): a 512-byte block with header `"MEBU"`, byte 8 = QLC % used, byte 9 = SLC % used; any other block is rejected.
- **R10.2** The more worn area decides the level: warn at 80%, critical at 95%, read-only at 100%.
- **R10.3** The query is sent only to cards with MID 0x09 (Micron) unless forced.
- **R10.4** `cromo health DEV` prints it; `cromo record` polls it at start and every `--health-secs` (1 h) and adds it to its stats.
- **R10.5** A write-protect or `WP_VIOLATION` error makes the volume read-only (R7.13) and raises an alert.
- **R10.6** Metrics: flush latency, write latency per chunk, host WAF, CRC failures in scans or reads, abandoned segments, `ERR` probes, projected end of life.

## 11. Recorder daemon (`cromod`)

The production write interface. One process owns a volume; any number of publishers (encoder, audio capture, CV) send it frames over a Unix socket. One message is one frame. Reading does not go through the daemon: playback opens the volume read-only beside it (§9, I6).

- **R11.1** **One daemon per volume**, `cromod NAME` (a systemd template unit `cromod@NAME`), with its configuration `/etc/cromo/NAME.toml` and socket `/run/cromo/NAME.sock`. The configuration gives `vol_uuid`, `members` (device paths: one, or the cards of a multi-card volume, R2.13; an absent one is left out and the volume runs degraded), `commit_ms` (1000) and the tracks: a MoQ track name → its log (by name), its track id there, and its `writers` (user names, group names or numeric uids). Two tracks in one slot, a log the volume does not have, an unknown user or an unknown key are errors at start.
- **R11.2** **Protocol v1.** Every message is an 8-byte header (`u32 len` of the whole message, `u8 kind`, three zero bytes) and a body, little-endian. The socket is `SOCK_SEQPACKET` where the platform has it for Unix sockets (Linux), one message per packet; elsewhere a stream socket, framed by `len`. The bytes are the same. A connection starts with `HELLO`; another version, or any other first message, gets `ERR version` and the connection is closed, as is a connection that sends a malformed message. The protocol is the interface: publishers in any language implement it without linking CromoFS.

  | Kind | Message | Body | Reply |
  |---|---|---|---|
  | 1 | `HELLO` | `u32 version` (1) | `OK`: version, `max_inline` |
  | 2 | `PUBLISH` | `u8 n`, name (n bytes), TRACK_INFO (as in an `INFO` record, §3.2) | `OK`: handle; or `ERR` |
  | 3 | `INFO` | `u32 handle`, TRACK_INFO | none |
  | 4 | `OBJECT` | `u32 handle`, `u8 ftype`, `u8 flags`, `u16` 0, `i64 pts`, `i64 dts`, `i64 wall_ns`, `u32 length`, `u32` 0, then the payload, or with flag `FD` a `u64` offset | none |
  | 5 | `SYNC` | none | `DURABLE` |
  | 6 | `PUBLISH_DONE` | `u32 handle` | none |
  | 0x81 | `OK` | `u8 re` (kind answered), 3 zero bytes, `u32 a`, `u32 b` | |
  | 0x82 | `ERR` | `u8 re` (0: asynchronous), `u8` 0, `u16 code`, `u32 handle` (or `0xFFFFFFFF`), text | |
  | 0x83 | `DURABLE` | `u32 n`, then n × (`u32 handle`, `u64 objects`, `i64 pts`) | |

  `ERR` codes: 1 `unknown`, 2 `denied`, 3 `busy`, 4 `malformed`, 5 `read_only`, 6 `version`, 7 `io`, 8 `too_large`, 9 `bad_handle`. `OBJECT` flags: 1 `CLOCK_DISCONT`, 2 `FD`; `ftype` is `KEY`, `SEEK_P` or `OTHER`.
- **R11.3** **Access.** The socket's mode and group decide who may connect. `PUBLISH` is checked against the track's `writers` with the peer's uid and gid as the kernel reports them (`SO_PEERCRED`; `getpeereid` elsewhere): a track not in the configuration is `unknown`, a peer not among its writers `denied`. Nothing is written for a refused publisher.
- **R11.4** **Objects.** An `OBJECT` is stored as one frame of its track, exactly: payload, `ftype`, `pts`, `dts`. A payload of at most `max_inline` bytes (64 KiB) travels in the message; a larger one in a file descriptor passed with it (`SCM_RIGHTS`; a memfd on Linux), read at the given offset. Objects of one track are stored in the order sent.
- **R11.5** **Handles.** A track has one writer at a time: a second `PUBLISH` is `busy` until the first writer sends `PUBLISH_DONE` or its connection closes. A handle belongs to its connection; an `INFO` or `OBJECT` with a handle the connection does not have open is answered with an asynchronous `ERR bad_handle` and not stored.
- **R11.6** **Time.** `wall_ns` is the capture time and goes through the clock handling of §8; 0 means the daemon stamps the arrival time. An object with `CLOCK_DISCONT` is stored with that flag and adds no recorded duration (R8.5).
- **R11.7** **`SYNC`** is answered after the next commit, which then makes everything appended durable (`Recorder::sync`, R6.9), with `DURABLE`: for each track the connection has open, the number of its objects that are durable, counted from its `PUBLISH`, and the last one's `pts`. After `DURABLE`, a power cut keeps those frames.
- **R11.8** **Order within a log.** Tracks sharing a log are merged in capture-time order: a frame is appended once every open track of its log has a frame waiting (so none older can still come), or after it has waited 1.5 s. A log with one open track is not delayed.
- **R11.9** **No silent drops.** Connections hand frames to the writer through a bounded queue (64 frames). When it is full the daemon stops reading the sockets, so a publisher's `send` blocks; the blocked time is counted. No frame is dropped or reordered.
- **R11.10** **Isolation.** A publisher that exits closes only its own tracks; the others keep recording without gaps. Its frames up to its last complete message are stored, including one whose file descriptor was in flight. The daemon never blocks on a publisher: replies are sent without waiting, and a publisher that does not read them is disconnected.
- **R11.11** **Errors** after `PUBLISH` arrive as asynchronous `ERR` messages, one per failed track. A read-only volume (R10.5) fails every open track with `read_only` and refuses new ones.
- **R11.12** **Card ownership.** At start the daemon checks the device's superblock against `vol_uuid` and refuses any other volume or an unformatted device, having written nothing. It never formats. On Linux it opens a block device with `O_EXCL` and `O_DIRECT`, so a mounted card or a second daemon is refused as busy.
- **R11.13** **Stop.** On SIGINT or SIGTERM the daemon closes its connections, stores what it has received, commits, removes its socket and exits. On SIGUSR1 (SIGPWR on Linux) it stores everything received, including frames still waiting to be merged, and calls `power_fail` (R6.7).

`cromo publish SOCKET --video NAME … --audio NAME` is a publisher for testing: it demuxes a TS feed like the test recorder (§5) and sends the frames to a daemon. `scripts/e2e-cromod.sh` runs ffmpeg through it into `cromod` and checks every frame bit-exact.

## 12. Cloud mirror (`cromo-sync`)

A volume's closed segments are copied to an object store as bandwidth permits, and a volume is played from the card, the store, or both. No on-disk format change.

- **R12.1** **Segments are the objects.** A closed segment (one with a valid summary) is uploaded verbatim, one object each; the open segment stays on the card. Keys:

  ```
  <prefix>/<vol_uuid, 32 hex>/<log name>/seg/<seg_seq, 16 hex>     the segment's bytes, unchanged
  <prefix>/<vol_uuid, 32 hex>/<log name>/idx/<first seg_seq, 16 hex>   an index chunk (R12.2)
  <prefix>/<vol_uuid, 32 hex>/superblock                           the superblock block
  ```

  *A closed segment is immutable, self-describing and named for good by `(vol_uuid, log, seg_seq)`, since `seg_seq` is never reused (R3.2). Fixed-width hex makes keys sort by sequence.*
- **R12.2** **Index chunks.** Chunk `g` of a log covers `seg_seq` `128g + 1 ..= 128(g + 1)` and has one entry per uploaded segment in that range: `seg_seq`, header CRC, `epoch`, `t_first`, and the summary's `t_last`, `epoch_last`, flags and RAP table. It is written once the upload has passed the range. Layout (little-endian): `"A0IX"`, CRC32C of the rest, `u16 version` (1), `u16 log_id`, `u32 entries`, then per entry `u64 seg_seq, u32 hdr_crc, u32 epoch, i64 t_first, i64 t_last, u32 epoch_last, u16 flags, u16 nraps` and `nraps` × `(u32 offset, u8 track, u8 ftype, u16 0, i64 pts, i64 t_key)`. A decoder rejects a chunk whose magic, CRC, version or length is wrong.
- **R12.3** **The uploader reads the card and keeps no state on it.** It opens the volume read-only (I6) and never writes to it. The bucket is its state: at start it lists each log's newest segment object and continues after it, and rebuilds the entries of the index chunk that covers it from the objects if that chunk is not there. A key always gets the same bytes, so an uploader killed at any point, in an object or between an object and its chunk, leaves a bucket that the next run completes to exactly what an uninterrupted run leaves.
- **R12.4** **Verify before upload.** A segment read from the card is uploaded only if its header is this volume's and this log's and carries the expected `seg_seq`, its summary belongs to that header, and every record's CRCs hold to the end of the segment. A segment that fails is counted (`bad_segments`), reported by `(log, seg_seq)` and skipped; the segments around it are uploaded. A header that carries another `seg_seq` means the card has reused the segment: it is counted as lost (R12.6), and nothing of the new lap is stored under the old key.
- **R12.5** **Priority.** The configuration names the logs to upload, most urgent first (default: `audio`, `sub`, then the rest). The uploader takes the oldest closed segment of the most urgent log that has one, so a log is complete before a less urgent one gets the uplink.
- **R12.6** **Losses are counted.** A segment the card reclaims before it is uploaded is counted in the log's `lost_before_upload`, never skipped silently: uploaded plus lost is every sequence number from the first uploaded to the newest.
- **R12.7** **Rate.** Uploads keep to a byte rate (a token bucket of at least one segment), and stop while the application has paused the uploader (live viewing needs the uplink).
- **R12.8** **A view.** `VirtualDev` is a read-only device assembled from segment sources: `CardSource` (a volume) and `ObjectSource` (a bucket, with a cache of whole segments and ranged requests for headers, directories and summaries). It lays every segment of a log out by `seg_seq` as a pool volume of 32-segment zones and synthesizes that superblock; opened with `Volume::open_virtual`, where a header's `seg_idx` is not compared with its position (`seg_seq` still is), it is read by `LogReader`, `Playhead` and `AdaptivePlayhead` unchanged. A view of a bucket alone has the card's index entries and frames, bit-exact, for everything uploaded.
- **R12.9** **Card first, bucket behind.** A segment is asked of each source in turn. With the card first it serves what it still holds, and recent footage needs no request to the bucket; the bucket serves the history the card has reclaimed. After reading from the card the source checks that the segment's header still carries the `seg_seq`: a segment reclaimed since the source last looked makes it look again and falls through to the bucket. A bucket that cannot be reached leaves what the card holds playable.
- **R12.10** **The object store** needs `put`, a ranged `get`, and a `list` of keys with a prefix after a given key, in order. Nothing is deleted or overwritten with different bytes, so the uploader's credentials need only `PutObject`, `GetObject` and `ListBucket`. Stores: a directory (a local mirror, or a bucket mounted as a file system) and an in-memory one for tests.

`cromo-sync TARGET --to DIR [--prefix P] [--order audio,sub,main] [--rate 4M] [--once]` runs the uploader next to the recorder.

## 13. Media over QUIC mapping (`cromo-moq`)

How a volume's tracks appear as MoQ tracks, from the card or from the cloud mirror (§12). MoQ Transport is still a draft: this fixes what a publisher and an origin must agree on whatever the wire looks like, and is built as a library with no transport.

| MoQ | CromoFS |
|---|---|
| Namespace | `(camera id, volume NAME)` |
| Track name | the `cromod` track name (§11), resolved to `(log, track_id)` |
| Group | video: a `KEY` and everything up to the next; audio and metadata: one wall-clock second of one clock epoch |
| Object | one frame, payload as stored |

- **R13.1** **Groups** are decided by the stored frames alone. A video group starts at a `KEY`; a group of any other track starts at a frame whose `(epoch, t_key / 10^9)` differs from that of the track's frame before it. Frames before the first start a source can show are not served as a group (a source whose oldest segment begins mid-group has no frame before it to compare with). A group is whole once the frame that starts the next one exists. Objects are the group's frames in order, numbered from 0, each with its `pts` (also in µs) and capture time `t_key`, the payload unchanged.
- **R13.2** **Group ID** = `(seg_seq << 24) | rec_idx` of the group's first frame (the record holding its first fragment). It fits MoQ's 62-bit IDs, increases in write order across segments, laps of a ring, clock steps, zones and member cards, and is the same on the card and in the bucket, since mirrored segments are byte-identical: both sources give the same groups, IDs and payloads, so relays can cache across them and a player can switch source.
- **R13.3** **Catalog**, from `TRACK_INFO`: per track its name, the codec string (`avc1.PPCCLL` from avcC, `hvc1.…` from hvcC, `mp4a.40.N` from the AudioSpecificConfig, `opus`), resolution or sample rate and channels, timebase, `initData` (the extradata, base64: WebCodecs' `description`), and `altGroup` shared by alternates (§9). It is one JSON object with `"packaging":"loc"`.
- **R13.4** **`FETCH`** of a group ID returns that group from a source that holds it, the newest one as far as it goes. An ID that is not a group's, or whose segment the source does not hold (reclaimed by the ring, never recorded, not uploaded), is absent: never another lap's or another group's data.
- **R13.5** **`timeline`**: per whole group `(group ID, epoch, t_key of its first frame)`. The group for a wall time is the last one starting at or before it (in a given epoch, or the newest epoch that has one); fetching it yields the frame `Playhead::seek_time` starts at.
- **R13.6** **Live.** The live edge of a track is its newest group that has started: a video subscriber joins at the newest `KEY`. A group keeps its ID while it fills. After each refresh the publisher sends the whole groups above the last ID it sent, each once.
- **R13.7** **Source.** For each group the origin picks the camera or the bucket: only the source that has it, if only one does (the camera must be reachable); a viewer on the camera's network gets what the camera has from the camera; otherwise the bucket, unless serving from the camera is strictly cheaper than cloud egress and at least a quarter of its uplink budget is free. A group that is nowhere is reported absent. If the chosen source turns out not to hold the group, the other is tried.

## 14. Changes proposed to this spec

Designed, not built; each moves into this spec when built: [proposal 009](docs/proposals/009-encryption.md) encryption. Index: [docs/proposals/](docs/proposals/README.md).
