# CromoFS Specification

Status: **what is built (v1)**. Code and tests must match this file. Each rule (**R*s*.*n***) and invariant (**I*n***) is one requirement; tests name the rules they check with a `spec:` comment, and `scripts/spec-coverage.py` (run in CI) lists each rule's tests and every rule that has none. Why: [RATIONALE](RATIONALE.md), by section. How it is built and tested: [docs/implementation.md](docs/implementation.md). Not yet built: [docs/proposals/](docs/proposals/README.md). Unresolved: [docs/open-questions.md](docs/open-questions.md). Goals: `CLAUDE.md`.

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
| Superblocks               | Two immutable copies (first and last segment), written only by `mkfs`                          |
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
| **publisher** | A process that sends frames to the writer (today `cromo record`; `cromod`, [proposal 004](docs/proposals/004-cromod.md)) | publisher |
| **subscriber** | A process playing or forwarding frames (`Playhead`, a MoQ origin, the cloud uploader) | subscriber |
| **log** | A ring of segments with its own retention; holds one or more tracks | (none: storage) |
| **segment** | One allocation unit of a log, written once front to back | (none: storage) |

### Rules

- **R1.1** Space is reclaimed only by overwriting a log's oldest segment. There is no garbage collection, compaction or allocation map.
- **R1.2** There is no mutable metadata (no checkpoint, journal or inode table). All state is derived at mount from segment headers and records.
- **R1.3** Directory records (§7.5) only shorten that derivation: they are append-only, written once, and a reader that ignores them gets the same result.
- **R1.4** Within a log, writes are sequential and append-only, every segment is written front to back completely, and committed data is never rewritten in place.

### Invariants

Checked after every crash by the crash suite (`crates/cromo/tests/crash.rs`).

- **I1** After a crash, every committed record is recovered, absent media corruption, unless its segment has been reclaimed. A segment counts as reclaimed once the writer has begun overwriting it, even if that overwrite was not committed.
- **I2** Recovery never yields a record that was not written in that form (CRCs, the `prev_crc` chain, `seg_seq`, `vol_uuid`).
- **I3** Per log, recovered records appear in write order: a subsequence of what was written. Uncommitted records may survive partially and with gaps, never out of order.
- **I4** No byte of committed data is rewritten until its segment is reclaimed.
- **I5** Every device write is `P`-aligned and goes either to the log's open segment, at or after the previous write offset, or to the summary block of a segment the log closed earlier (§6, deferred summary).
- **I6** Mount and all read paths perform no writes.
- **I7** Host WAF (device bytes written / payload bytes) ≤ `1 + (P/2)/(R·T) + ε`, where ε covers headers.

## 2. Volume layout

```
| SB0 (1 seg) | log 0 segs ... | log 1 segs ... | ... | SB1 (1 seg) |
```

- **R2.1** Segment `k` starts at byte `k·S`. SB0 is segment 0, SB1 the last whole segment, and the logs' segments lie between them.
- **R2.2** SB0 and SB1 are identical and written only by `mkfs`. Mount uses the first that validates.
- **R2.3** Each log is a contiguous range of segments (`first_seg`, `nsegs`) with its own ring; the log is the unit of retention.
- **R2.4** All logs of a volume share one device, one commit and one flush.
- **R2.5** Default `mkfs` layout (`sub:41 main:59`): log 0 `sub` holds low-res video (track 0) and audio (track 1); log 1 `main` holds main video. ([proposal 003](docs/proposals/003-audio-log.md) moves audio to its own log.)
- **R2.6** `mkfs` writes only the superblocks, zeros over the rest of the first 64 KiB and over the tail past the last whole segment, and optionally discards (`BLKDISCARD`) all segments as an FTL hint. It writes nothing else into log segments.
- **R2.7** Correctness never depends on erased contents: a header from a previous format is rejected by `vol_uuid`.

### Superblock (block 0 of SB0 and SB1)

| Off | Field       | Type      | Notes                                                                                                                           |
| --- | ----------- | --------- | ------------------------------------------------------------------------------------------------------------------------------- |
| 0   | magic       | u32       | `"A0SB"`                                                                                                                        |
| 4   | crc         | u32       | CRC32C of bytes 8..4095                                                                                                         |
| 8   | version     | u16       | 1                                                                                                                               |
| 10  | nlogs       | u16       | ≤ 8                                                                                                                             |
| 12  | incompat    | u32       | Feature bits a reader must understand (encryption: `ENCRYPTED`, [proposal 009](docs/proposals/009-encryption.md); FEC). 0 in v1 |
| 16  | vol_uuid    | u8[16]    |                                                                                                                                 |
| 32  | sector_size | u32       | 512                                                                                                                             |
| 36  | pad_unit    | u32       | `P`                                                                                                                             |
| 40  | seg_size    | u32       | `S`                                                                                                                             |
| 44  | compat      | u32       | Ignorable feature bits                                                                                                          |
| 48  | dev_bytes   | u64       | Device size at format                                                                                                           |
| 56  | created_ns  | u64       |                                                                                                                                 |
| 64  | logs[8]     | 64 B each | `log_id u16, rsvd u16, first_seg u32, nsegs u32, rsvd u32, name [u8;48]`                                                        |

- **R2.8** Every magic begins with the bytes `41 30` ("A0"). All integers are little-endian; structures are fixed-layout.
- **R2.9** Every header (superblock, segment header, record header, summary) carries a CRC32C, and decoders reject a structure whose magic, CRC, version or field ranges are wrong, without panicking on any input.
- **R2.10** A superblock is valid only if `version` = 1, `incompat` = 0, `sector_size` = 512, `S` is a power of two in [64 KiB, 256 MiB], `P` is a power of two in [512 B, 4 KiB], 1 ≤ `nlogs` ≤ 8, log `i` has `log_id = i` and at least 2 segments, and the logs lie in order between SB0 and SB1 without overlap.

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
| 40 | seg_idx | u32 | Physical index within the log, for self-checking |
| 44 | ntracks | u16 | |
| 46 | dir_every | u16 | This writer puts a directory (§7.5) in every segment whose `seg_seq` is a multiple of this; 0 = none |
| 48 | t_first | i64 | `t_key` of the first record (§8) |
| 56 | epoch | u32 | Clock epoch at segment start (§8) |
| 60 | rsvd | u32 | |
| 64 | tracks[16] | 48 B each | `last_kf: Ptr`, `last_rap: Ptr`, in effect at segment start |
| 832 | rsvd | | zero to 4095 ([proposal 002](docs/proposals/002-superblock-recovery.md) reserves 1024..1599 for a superblock copy) |

`Ptr` (24 B) = `seg_idx u32, offset u32, seg_seq u64, pts i64`.

- **R3.2** `seg_seq` starts at 1 per log, strictly increases, is never reused, and is not tied to position.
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
| 40 | raps[] | 24 B each: `offset u32, track_id u8, ftype u8, rsvd u16, pts i64, t_key i64` (≤ 168 entries) |

- **R3.9** A summary is valid only for the segment header whose CRC it carries in `hdr_crc`.
- **R3.10** The RAP table lists every `KEY` and `SEEK_P` in the segment (audio is not indexed). If it overflows, it is truncated and flagged `TRUNCATED`.
- **R3.11** A segment whose summary is missing, invalid or truncated (for RAP lookups) is scanned instead.

### 3.4 Fragmentation

- **R3.12** A record that does not fit in the remaining data area is split: `FRAG_FIRST` in this segment, then `FRAG_MID`/`FRAG_LAST` at the start of the next segment's data area, after its header and `TRACK_INFO` records. Every segment's data area is therefore filled completely.
- **R3.13** Readers reassemble fragments by `(track_id, pts)` across consecutive segments and drop a fragment whose predecessor was reclaimed or lost.
- **R3.14** `Ptr` and RAP offsets always point at `FRAG_FIRST`.

## 4. Tracks and logs

- **R4.1** Audio is recorded once, as track 1 of log 0 (`sub`), however many video tiers there are.
- **R4.2** Tracks within a log are interleaved in arrival order. A log has at most 16 tracks; a volume at most 8 logs.

Sizing and endurance: [RATIONALE](RATIONALE.md) §4.

## 5. Write path

```
caller ──append(log, track, ftype, pts, dts, wall_ns, bytes)──▶ LogWriter[log]  (RAM buffer)
                                                                  │
                         Recorder::commit (every T, or after KEY) ┘──▶ pwrite (O_DIRECT, aligned) ──▶ flush
```

- **R5.1** A `LogWriter` owns one log's open segment and keeps in RAM its write offset, `last_kf`/`last_rap` per track, the open segment's RAP list, the track configurations and the clock state (§8).
- **R5.2** It serializes records into an aligned buffer and writes full chunks (256 KiB by default) as they fill.
- **R5.3** On entering a segment it writes the header (§6, R6.3) and the `TRACK_INFO` records; at the end of the data area it fragments (R3.12); when the data area is full it closes the segment (summary: R6.4).
- **R5.4** `Recorder::commit` pads each log to `P` and writes its remaining buffer, then issues one `flush()`, then writes the deferred summaries (R6.4).
- **R5.5** The caller decides when to commit; `cromo record` commits every `T` (1 s) and after each `KEY`.
- **R5.6** A `Recorder` owns all of a volume's `LogWriter`s and is single-threaded: its owner calls `append` and `commit`. It never silently drops a frame: a frame it cannot store is an error, and data dropped by an abandoned segment (R7.10) is counted.

### Test recorder (`cromo record`) *(to be replaced by `cromod`, [proposal 004](docs/proposals/004-cromod.md))*

TS ingest is not part of the product interface; publishers write frames to `cromod`. This section describes the current test recorder until `cromod` and its test client replace it (with `e2e-record.sh` and `soak.sh` ported to the client).

A minimal daemon in front of the `Recorder`. Input is an MPEG transport stream on stdin or a FIFO (ffmpeg or an encoder's TS output); `cromo-media::ts` demuxes it (PAT/PMT, PES with 33-bit PTS/DTS unwrapped). Video elementary streams map to logs in input order (default: the first to `main`, the second to `sub`); AAC goes to log 0.

- **Timestamps** are the encoder's pts/dts. **Wall time** follows the encoder clock from one anchor `(dts, system time)` shared by all tracks, so it is smooth and A/V-consistent; when arrival drifts more than 2 s from the prediction (a clock step, a stalled encoder), the anchor resets, and a step back becomes a new clock epoch (§8).
- **Ordering**: the TS muxer interleaves tracks only roughly, so frames wait in a 1.5 s reorder buffer and reach each log in wall-time order. Later stragglers are clamped and counted (`late`).
- **Commits** every `--commit-ms` (1 s) and after each keyframe. SIGINT/SIGTERM or end of input drains the buffer, commits and closes.
- **Power-fail signal**: SIGUSR1, or SIGPWR on Linux, calls `power_fail` (R6.7) within about 5 ms and exits with an error. Frames still in the reorder buffer are not written.
- **Metrics**: every `--stats-secs`, a line on stderr and a JSON object to `--stats-file`: frames, bytes, write rate, host WAF, commits, flush latency p50/p99/max, resyncs, late frames, TS drops.

`scripts/e2e-record.sh` replays a two-tier + AAC TS in real time into `cromo record` and checks every frame and audio packet bit-exact with the encoder's timing; `scripts/soak.sh` runs a long CBR feed with a monitor reading the live volume.

## 6. Commit and durability

- **R6.1** Data is durable only after `flush()` (the card has a volatile write cache). On Linux, `flush()` is `fdatasync()` on the block device.
- **R6.2** The writer never rewrites a partially written block: a commit pads forward with `PAD`, and the next commit starts after the pad.
- **R6.3** **Header barrier:** on entering a segment, the writer writes the 4 KiB header block alone and flushes before any record goes into the segment. ([RATIONALE](RATIONALE.md) §6.)
- **R6.4** **Deferred summary:** a closed segment's summary is written only after the next flush. If the ring wraps onto the segment first, the summary is dropped. Closing the recorder flushes once more so the last summaries are durable. ([RATIONALE](RATIONALE.md) §6.)
- **R6.5** `append` closes a full segment before advancing the clock for the new frame, and opens the next segment after it, so a summary's `t_last`/`epoch_last` describe its own records and the next header's `t_first` is the new frame's time.
- **R6.6** Metrics: flush latency (p50/p99/max), commit bytes, pad bytes, achieved host WAF.
- **R6.7** **Power-fail hook (optional):** `Recorder::power_fail` pads each log to `P`, writes its remaining buffer (less than one chunk plus `P` per log) and issues one `flush()`; it opens no segment and writes no summary. It attempts every log and the flush even if a log's write fails. The recorder is then halted: `append`, `set_track` and `commit` fail with `Halted` without touching the device, until `resume` (a false alarm), after which it continues as after a commit. A power cut without the call, or during it, is an ordinary crash (I1–I6). ([RATIONALE](RATIONALE.md) §6.)

Note: host WAF from padding is `1 + (P/2)/(R·T)`; at 1 s and 4 KiB, 8 Mb/s → 1.002, 1 Mb/s → 1.016 (I7).

## 7. Mount and recovery

- **R7.1** Mount is read-only (I6) and runs per log.

### 7.1 Classify segments

Probing segment `i` reads its header and classifies it as `CUR(seq)` (valid, matching `vol_uuid` and `log_id`, `seg_idx == i`), `NONE` (readable but not a valid header for this volume and log) or `ERR` (I/O error).

- **R7.2** Probing classifies every segment as exactly one of `CUR`, `NONE`, `ERR`.

### 7.2 Find the head

- **R7.3** `s0` is the `seg_seq` of segment 0, or of the first `CUR` segment after it if segment 0 is `NONE` or `ERR`. A log with no `CUR` segment is empty: its head is segment 0, offset 4 KiB.
- **R7.4** The head is the last segment satisfying `CUR(i) ∧ seq(i) ≥ s0`, found by binary search (re-probing `i+1`, `i+2`, … on `ERR`), then verified by scanning up to `K = 8` headers past it and moving forward to any `CUR` with a higher seq.
- **R7.5** The end of valid data in the head segment is the first record, scanning from 4 KiB, that fails any of: `hdr_crc`, matching `seg_seq`, sequential `rec_idx`, `prev_crc` equal to the previous record's `hdr_crc`, `payload_crc`. ([RATIONALE](RATIONALE.md) §7.2, the chain.)
- **R7.6** The writer resumes at that end itself, not at the next aligned offset: its first write re-emits the valid bytes `[align_down(end, P), end)` together with new records. ([RATIONALE](RATIONALE.md) §7.2.)
- **R7.7** From the head segment's scan, recovery rebuilds the RAP list, `last_kf`/`last_rap`, the track configurations (from the previous segment if the head has no `INFO`) and the clock: the epoch is the header's plus the number of `t_key` decreases among the records.
- **R7.8** If the head segment is full and its summary missing, the first write after mount writes the summary; if present, the next write opens the next segment. Mount itself never writes.
- **R7.9** The tail is the oldest `CUR` segment: head + 1 when the ring is full, otherwise the first `CUR`.

Note: cost is O(log n) header reads, plus K, plus one segment scan (≤ `S`).

### 7.3 Bad segments

- **R7.10** On a write error the writer retries once, then abandons the segment: best-effort discard, move to the next segment with `seg_seq + 1`, count it (`abandoned_segments`). Buffered data for the abandoned segment is dropped (`dropped_bytes`; at most one commit interval or chunk). More than `VERIFY_WINDOW` (8) abandoned segments in a row is `DeviceFailed`.
- **R7.11** The writer advances segment index and `seg_seq` together, including on abandonment, so a log of `n` segments holds live seqs only in `(head_seq − n, head_seq]`. Readers ignore headers outside that window.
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

## 8. Time

- **R8.1** `t_key` is the wall clock in ns, per log: a backward step ≤ 2 s is clamped to the previous `t_key`; a larger backward step starts a new epoch (`epoch += 1`, `t_key = wall`); a forward jump > 60 s sets `CLOCK_DISCONT`.
- **R8.2** Within an epoch `t_key` never decreases, and it decreases exactly where the epoch increments; records do not store the epoch. The first segment of a never-written log has `t_first = i64::MIN`.
- **R8.3** The segment index (`cromo::LogIndex`, in RAM) holds `(seg_idx, seg_seq, epoch, epoch_last, t_first, t_last, has_summary)` per segment, ordered by `seg_seq`, grouped into epoch spans `(epoch, first, last, t_start, t_end)`; a segment where the clock stepped back belongs to two spans. Each span is binary-searchable by `t_first`.
- **R8.4** A time lookup returns every match (one per epoch covering `t`), ordered by `seg_seq`.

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

## 11. Changes proposed to this spec

Designed, not built; each moves into this spec when built: [proposal 001](docs/proposals/001-adaptive-playhead.md) AdaptivePlayhead, [proposal 002](docs/proposals/002-superblock-recovery.md) superblock recovery, [proposal 003](docs/proposals/003-audio-log.md) audio log and lagging commits, [proposal 004](docs/proposals/004-cromod.md) `cromod`, [proposal 005](docs/proposals/005-pooled-zones.md) pooled zones, [proposal 006](docs/proposals/006-multi-card.md) multi-card volumes, [proposal 007](docs/proposals/007-cloud-mirror.md) cloud mirror, [proposal 008](docs/proposals/008-moq-streaming.md) MoQ streaming, [proposal 009](docs/proposals/009-encryption.md) encryption. Index: [docs/proposals/](docs/proposals/README.md).
