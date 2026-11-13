# VFFS Design

Status: **implementation spec, v1**. Goals live in `CLAUDE.md`; this file records the design, decisions and rationale. Sections marked *(v2)* are out of scope for the first implementation; the format reserves room for them.

## 0. Decisions summary

| Topic | Decision |
|---|---|
| Language | Rust workspace; C API via `cbindgen`; a C99 port of the library behind the same API (`c/`) |
| Target | Linux on ARM (aarch64/armv7) camera SoCs; portable, open-source. macOS supported for development (file images, raw `/dev/rdiskN`) |
| Model | N circular logs on a raw block device. No GC, no mutable metadata |
| Segment size `S` | Format-time parameter, power of two, = AU. Default 4 MiB; `mkfs` reads `preferred_erase_size` on Linux |
| Pad unit `P` | 4 KiB |
| Commit interval `T` | 1 s, plus an early commit after each `KEY` |
| Write chunk | 256 KiB (tunable) |
| Records spanning segments | **Fragmented** so every segment is written completely (§3.4) |
| Head finding | On-disk binary search on `seg_seq ≥ s0`, plus a short forward verification scan (§7) |
| Time lookup | **In-RAM segment index** built in the background after mount. It handles clock steps via epochs (§8) |
| Bad segments | Abandon, best-effort discard, continue. `seg_seq` is not tied to position (§7.3) |
| Power-fail signal | Optional hook: stop issuing new writes, attempt one flush. Correctness never depends on it |
| Out of scope for v1 | Protected clips, encryption, FEC, kernel module, cache-disable via CMD49 |

## 1. Model

VFFS is a **set of circular logs on a raw block device**, not a general-purpose filesystem.

- Space is reclaimed only by overwriting the oldest segment. There is **no garbage collection, no compaction, no allocation map**.
- There is **no mutable metadata**: no checkpoint, journal, or inode table. All state is derived at mount time from self-describing segment headers and records. Directory records (§7.5) only shorten that derivation: they are ordinary append-only records, written once, and readers may ignore them.
- Writes are strictly sequential and append-only within each log. Every segment is written front to back, completely. Committed data is never rewritten in place.

### Invariants

These are what the tests (§11) must check.

- **I1** After a crash, every committed record is recovered, absent media corruption, unless its segment has been reclaimed. A segment counts as reclaimed once the writer has begun overwriting it, even if that overwrite was not yet committed: a ring destroys its oldest data before the replacement is durable.
- **I2** Recovery never yields a record that was not written in that form (checked by CRCs, the `prev_crc` chain, `seg_seq` and `vol_uuid`).
- **I3** Per log, the recovered records appear in write order: a subsequence of what was written. Uncommitted records may survive a crash partially and with gaps, never out of order.

`crates/vffs/tests/crash.rs` checks I1–I3, I5 and I6 over randomized workloads with crashes, both between operations and mid-operation (a power cut after N device writes). After every crash it also checks the segment index and time lookups (§8–§9) against a brute-force scan. It also has a deterministic test for stale records resurrected after a resume (§7.2).
- **I4** No byte of committed data is rewritten until its segment is reclaimed.
- **I5** Every device write is `P`-aligned and goes either to the log's open segment, at or after the previous write offset, or to the summary block of a segment the log closed earlier (§6, deferred summaries).
- **I6** Mount and all read paths perform no writes.
- **I7** Host WAF (device bytes written / payload bytes) ≤ `1 + (P/2)/(R·T) + ε`, where ε covers headers.

## 2. Volume layout

```
| SB0 (1 seg) | log 0 segs ... | log 1 segs ... | ... | SB1 (1 seg) |
```

- **Superblocks** SB0 and SB1 are identical copies, written **only by `mkfs`**, and occupy one segment each so everything stays aligned. Mount uses the first one that validates.
- Each **log** is a contiguous range of segments with its own ring. A log is the unit of retention.
- **Default configuration**:
  - **log 0**: low-res video + **audio**, the longest retention
  - **log 1**: main video

  Logs share one device, one commit coordinator and one flush.
- `mkfs` writes only the superblocks, plus zeros over the rest of the first 64 KiB and the unused tail past the last whole segment. Those areas are where foreign partition tables and signatures live; a stale backup GPT could otherwise be "repaired" over SB0. It may also discard (`BLKDISCARD`) all segments as an FTL hint. Log segments are otherwise untouched: correctness never depends on erased contents, because data from a previous format is rejected by `vol_uuid`.

### Superblock (in block 0 of its segment)

| Off | Field | Type | Notes |
|---|---|---|---|
| 0 | magic | u32 | `"VFSB"` |
| 4 | crc | u32 | CRC32C of bytes 8..4095 |
| 8 | version | u16 | 1 |
| 10 | nlogs | u16 | ≤ 8 |
| 12 | incompat | u32 | Feature bits a reader must understand (encryption, FEC). 0 in v1 |
| 16 | vol_uuid | u8[16] | |
| 32 | sector_size | u32 | 512 |
| 36 | pad_unit | u32 | `P` |
| 40 | seg_size | u32 | `S` |
| 44 | compat | u32 | Ignorable feature bits |
| 48 | dev_bytes | u64 | Device size at format |
| 56 | created_ns | u64 | |
| 64 | logs[8] | 64 B each | `log_id u16, rsvd u16, first_seg u32, nsegs u32, rsvd u32, name [u8;48]` |

All integers are little-endian. Structs are fixed-layout (`#[repr(C)]` with `zerocopy`), and every header is CRC32C-checked.

## 3. Segment format

```
| seg hdr (4 KiB) | rec | rec | ... | rec | PAD | rec ... | summary (4 KiB) |
  ^ 0                                               data ends ^      ^ S − 4 KiB
```

The data area is `[4 KiB, S − 4 KiB)`. Records are 8-byte aligned. The writer writes the header block alone and flushes (§6, header barrier), fills the data area completely (§3.4), and writes the summary after the next flush (§6, deferred summary).

### 3.1 Segment header

| Off | Field | Type | Notes |
|---|---|---|---|
| 0 | magic | u32 | `"VFSG"` |
| 4 | crc | u32 | CRC32C of bytes 8..4095 |
| 8 | version | u16 | |
| 10 | log_id | u16 | |
| 12 | flags | u32 | |
| 16 | vol_uuid | u8[16] | |
| 32 | seg_seq | u64 | Per log, strictly increasing, never reused, **not** tied to position |
| 40 | seg_idx | u32 | Physical index within the log, for self-checking |
| 44 | nstreams | u16 | |
| 46 | dir_every | u16 | This writer puts a directory (§7.5) in every segment whose `seg_seq` is a multiple of this; 0 = none |
| 48 | t_first | i64 | `t_key` of the first record (§8) |
| 56 | epoch | u32 | Clock epoch at segment start (§8) |
| 60 | rsvd | u32 | |
| 64 | streams[16] | 48 B each | `last_kf: Ptr`, `last_rap: Ptr`, in effect at segment start |

`Ptr` (24 B) = `seg_idx u32, offset u32, seg_seq u64, pts i64`. `seg_seq` starts at 1, so an all-zero `Ptr` means none. It is valid only if the segment at `seg_idx` still carries `seg_seq`. `offset` points to the record's first fragment.

### 3.2 Record

The record header is 64 bytes:

| Off | Field | Type | Notes |
|---|---|---|---|
| 0 | magic | u32 | `"VFRC"` |
| 4 | hdr_crc | u32 | CRC32C of bytes 8..63 |
| 8 | seg_seq | u64 | Must equal the segment header's |
| 16 | rec_idx | u32 | Sequential within the segment, starting at 0 |
| 20 | len | u32 | Payload bytes in **this fragment** |
| 24 | prev_len | u32 | Total aligned size of the previous record, for backward traversal (0 for the first) |
| 28 | stream_id | u8 | 0xFF for PAD |
| 29 | ftype | u8 | `KEY=1, SEEK_P=2, OTHER=3, INFO=4, PAD=5, DIR=6` |
| 30 | flags | u16 | `FRAG_FIRST`, `FRAG_MID`, `FRAG_LAST`, `CLOCK_DISCONT` |
| 32 | pts | i64 | Stream timebase |
| 40 | dts_delta | i32 | `pts − dts`, in stream timebase (32 bits, like MP4's composition offset) |
| 44 | prev_crc | u32 | `hdr_crc` of the previous record in this segment, or the segment header's CRC for record 0 (§7.2) |
| 48 | t_key | i64 | ns (§8); INFO and PAD records carry the current `t_key` |
| 56 | payload_crc | u32 | CRC32C of this fragment's payload |
| 60 | total_len | u32 | Full payload length (same in every fragment) |

- **Payload**: one access unit (video frame or audio frame) or a STREAM_INFO blob. VFFS is codec-agnostic and never parses bitstreams.
- **ftype** comes from the producer, which takes it from encoder metadata:
  - `KEY`: IDR or keyframe
  - `SEEK_P`: references only the GOP keyframe or a long-term reference
  - `OTHER`: any other frame (audio frames use `OTHER`)
- **STREAM_INFO** (`INFO`): `stream_id`, kind (video/audio/meta), codec fourcc, timebase, width/height or rate/channels, and extradata (avcC/hvcC/AudioSpecificConfig/OpusHead). It is written as the first records of **every** segment and again whenever the config changes. The encoded size is ≤ 2 KiB per stream.
- **Payload conventions** (`vffs-media`; VFFS itself never looks inside payloads):
  - video `avc1` / `hvc1`: one access unit per record, as NAL units with 4-byte big-endian length prefixes (the MP4 sample format). Parameter sets live out of band in the extradata (`avcC` / `hvcC`); when they change, the producer writes a new STREAM_INFO. AUDs are dropped. pts and dts in a 90 kHz timebase.
  - audio `mp4a` (AAC): one raw AAC frame per record (no ADTS header); extradata is the AudioSpecificConfig; timebase = sample rate.
  - Opus (`Opus`, extradata = OpusHead) and VP8/VP9/AV1/AV2 video are reserved for a later milestone (see §11, Later); the tools don't ingest them yet.
- **PAD**: a header with `len` covering the gap to the next `P` boundary. If the gap is under 64 bytes, the pad extends to the following boundary. Any trailing gap under 64 bytes at the end of the data area is zero-filled.

### 3.3 Segment summary (at offset `S − 4 KiB`, written after the next flush)

| Off | Field | Type |
|---|---|---|
| 0 | magic | u32 `"VFSM"` |
| 4 | crc | u32 |
| 8 | seg_seq | u64 |
| 16 | t_last | i64 |
| 24 | nrecs | u32 |
| 28 | nraps | u16 |
| 30 | flags | u16 (`TRUNCATED`) |
| 32 | epoch_last | u32 |
| 36 | hdr_crc | u32 | CRC of this segment's header. Binds the summary to it: after a reformat, seqs restart at 1 in segment 0, so a stale summary from the previous volume has the right `seg_seq` at the right position |
| 40 | raps[] | 24 B each: `offset u32, stream_id u8, ftype u8, rsvd u16, pts i64, t_key i64` (≤ 168 entries) |

The RAP table lists every `KEY` and `SEEK_P`; audio isn't indexed. If the table overflows, it is truncated and readers scan. A segment whose summary is missing or invalid (the head segment, or a torn one) is scanned.

### 3.4 Fragmentation

A record that doesn't fit in the remaining data area is split. The first part goes in this segment with `FRAG_FIRST`, and the rest continues at the start of the next segment's data area, after its header and STREAM_INFO records, with `FRAG_MID` and `FRAG_LAST`.

- **Why fragment?** Every segment is then written completely and sequentially, so the FTL never sees a partially overwritten AU, which would be internal WAF. The alternative is padding a tail gap of up to a whole keyframe (1–3 MB at 4K).
- Readers reassemble fragments by `(stream_id, pts)` across consecutive segments. A fragment whose predecessor was reclaimed or lost is dropped.
- `Ptr` and RAP offsets always point at `FRAG_FIRST`.

## 4. Streams and logs

- Audio is recorded **once**, in log 0, alongside the longest-retained video tier. Reasons:
  1. Retention: audio must outlive every video tier.
  2. Padding cost: a standalone 64 kb/s log would have about 1.25× WAF.
  3. Fewer open AUs.
- Streams within a log are interleaved in arrival order. At most 16 streams per log and 8 logs per volume.

### Sizing

`retention_i = size_i / rate_i`. To keep log 0 `k`× longer than log 1, set `size_i ∝ rate_i × retention_i`.

| Profile | log 1 (main) | log 0 (sub + audio) | 250 GB split, k = 4 | Retention (main / sub) |
|---|---|---|---|---|
| 1080p | 6 Mb/s | 1.06 Mb/s | 59% / 41% | ~2.3 d / ~9 d |
| 4K | 16 Mb/s | 1.06 Mb/s | 79% / 21% | ~1.1 d / ~4.6 d |

**Endurance**: 240 TBW over 3 years ≈ 20 Mb/s average. The 4K profile (about 17 Mb/s) is inside that, with little margin. `mkfs` and the daemon should report the projected lifetime from configured rates.

## 5. Write path

```
producers ──append(stream, ftype, pts, dts, wall_ns, bytes)──▶ LogWriter[log]  (RAM buffer)
                                                                   │
                         CommitCoordinator (every T, or after KEY) ┘──▶ pwrite (O_DIRECT, aligned) ──▶ flush
```

- **`LogWriter`** owns one log's open segment and keeps in RAM:
  - the write offset;
  - `last_kf`/`last_rap` per stream;
  - the open segment's RAP list;
  - the stream configs;
  - the clock state (§8).

  It serializes records into an aligned buffer and writes out full 256 KiB chunks as they fill. It also writes the segment header and STREAM_INFO records on segment entry, fragments records at the boundary, and writes the summary when the data area is full.
- **`CommitCoordinator`** runs one commit per device:
  1. for each log: pad to `P`, then write the remaining buffer;
  2. issue a single `flush()`;
  3. advance each log's `durable_upto` (a `(seg_seq, rec_idx)` per log) and wake any waiters.
- **Threading (v1)**: one writer thread owns all `LogWriter`s and the coordinator. Producers hand frames over through a bounded channel. If the channel fills, the producer is told (it may drop or block); VFFS never silently drops frames.
- **Power-fail hook (optional)**: `power_fail()` stops new device writes immediately, makes one best-effort commit within a deadline, then refuses further writes.

### Recorder (`vffs record`, M4)

A minimal daemon in front of the `Recorder`. Input is an MPEG transport stream on stdin or a FIFO (ffmpeg or an encoder's TS output); `vffs-media::ts` demuxes it (PAT/PMT, PES with 33-bit PTS/DTS unwrapped). Video elementary streams map to logs in input order (default: the first to `main`, the second to `sub`); AAC goes to log 0.

- **Timestamps** are the encoder's pts/dts. **Wall time** follows the encoder clock from one anchor `(dts, system time)` shared by all streams, so it is smooth and A/V-consistent; when arrival drifts more than 2 s from the prediction (a clock step, a stalled encoder), the anchor resets, and a step back becomes a new clock epoch (§8).
- **Ordering**: the TS muxer interleaves streams only roughly, so frames wait in a 1.5 s reorder buffer and reach each log in wall-time order. Later stragglers are clamped and counted (`late`).
- **Commits** every `--commit-ms` (1 s) and after each keyframe. SIGINT/SIGTERM or end of input drains the buffer, commits and closes.
- **Metrics**: every `--stats-secs`, a line on stderr and a JSON object to `--stats-file`: frames, bytes, write rate, host WAF, commits, flush latency p50/p99/max, resyncs, late frames, TS drops.

`scripts/e2e-record.sh` replays a two-tier + AAC TS in real time into `vffs record` and checks every frame and audio packet bit-exact with the encoder's timing; `scripts/soak.sh` runs a long CBR feed with a monitor reading the live volume.

## 6. Commit and durability

- The card has a volatile write cache (A2), so data is durable only after `flush()`. On Linux, `flush()` = `fdatasync()` on the block device, which becomes REQ_PREFLUSH and then an SD cache flush. To verify on target kernels: whether the kernel enables the SD cache at all. If it doesn't, writes are durable on completion and flush is a no-op, which is also correct.
- **Never rewrite the partial tail block.** Pad forward with PAD. The space after a commit's PAD is where the next commit starts.
- **Header barrier.** On opening a segment, the writer writes the 4 KiB header block on its own and flushes before any record goes into the segment. Without it, a crash could keep some of the new lap's data chunks but lose the new header. The old header and summary would then survive and describe records that were partly overwritten, and readers would trust them (found by the crash tests, as phantom RAPs at the ring tail). Pending writes persist in any order and tear at sector granularity, so the header can't share a write with data. Cost: one flush per segment, about every 0.5–4 s at typical rates, and no extra bytes.
- **Deferred summary.** A closed segment's summary is written only after the next flush (the next commit). A valid summary then implies the whole data area was durable before it, so readers can trust a summary without scanning. Written together, a crash could keep the summary but lose a data chunk. The summary is durable one commit later; if a crash comes first, the segment simply has none and readers scan it. If the ring wraps onto the segment before the summary is written, it is dropped. Briefly, this leaves two AUs open per log (the closed one's last block and the new one), which SD cards handle. `Recorder::close` flushes once more so the last summaries are durable on a clean shutdown.
- **Clock and segment boundaries.** `append` closes a full segment *before* ticking the clock for the new frame, so the summary's `t_last` and `epoch_last` describe the segment's own records. It opens the next segment *after* the tick, so `t_first` is the new frame's time.
- Host WAF from padding is `1 + (P/2)/(R·T)`. At 1 s and 4 KiB: 8 Mb/s → 1.002, 1 Mb/s → 1.016.
- **Metrics**: flush latency (p50/p99/max), commit bytes, pad bytes, achieved host WAF.

## 7. Mount and recovery

Mount is read-only (I6). For each log:

### 7.1 Classify segments

When probing segment `i`, read and classify its header:
- `CUR(seq)`: valid, matching `vol_uuid` and `log_id`, `seg_idx == i`.
- `NONE`: readable but not a valid header for this volume and log (never written, a previous format, or garbage).
- `ERR`: I/O error.

### 7.2 Find the head

1. **Find `s0`** = `seg_seq` of segment 0. If segment 0 is `NONE` or `ERR`, probe forward to the first `CUR`. If there is none at all, the log is empty and the head is segment 0, offset 4 KiB.
2. **Binary search.** The predicate `P(i) := CUR(i) ∧ seq(i) ≥ s0` is monotone. Segments up to the head were written in the current lap, after segment 0, so their seq ≥ s0. Segments after the head date from the previous lap or were never written, so their seq < s0 or they are `NONE`. On `ERR`, re-probe at `i+1`, `i+2`, …
3. **Verify** by scanning up to `K = 8` headers past the candidate. If any is `CUR` with a higher seq, move the head forward and repeat. This covers abandoned segments that still hold stale headers (§7.3).
4. **Find the end of valid data in the head segment.** Scan records from 4 KiB, accepting each only if:
   - `hdr_crc` is OK,
   - `seg_seq` matches,
   - `rec_idx` is sequential,
   - `prev_crc` equals the previous record's `hdr_crc` (the **chain**),
   - `payload_crc` is OK.

   Stop at the first failure. Everything after it postdates the last flush.

   **Why the chain?** After a resume, the writer may write a record exactly as large as one that was lost. A stale record from before the crash then sits exactly where the next record belongs, with the right `seg_seq`, `rec_idx` and `prev_len`. Only the chain exposes it.
5. **Resume at `end` itself**, not at the next aligned offset. The first write after mount re-emits the valid bytes `[align_down(end, P), end)` together with new records.
   - **Why at `end`?** Resuming at `align_up(end, P)` would leave garbage between `end` and the next record, and every later scan would stop there.
   - **Why this is safe (I4):** commits always end on `P` boundaries, so that block holds no committed data.

   Also rebuild the RAP list, `last_kf`/`last_rap`, the stream infos and the clock from the scan:
   - The epoch is the header's epoch plus the number of `t_key` decreases among the records.
   - If the head segment has no INFO records, stream infos are taken from the previous segment.

   **If the head segment is full but its summary is missing**, the summary is written on the first write after mount. If the summary is present, the next write opens the next segment. Mount itself never writes (I6).
6. **Tail**: the oldest `CUR` segment. That's head + 1 when the ring is full; otherwise the first `CUR`.

Cost: O(log n) header reads, plus K, plus one segment scan (≤ `S`).

### 7.3 Bad segments

On a write error, the writer retries once, then **abandons** the segment:
1. best-effort discard of it;
2. move to the next segment with `seg_seq + 1`;
3. emit `segment_abandoned` and increase a counter.

Buffered, not yet written data for the abandoned segment is dropped (`dropped_bytes`). It is at most one commit interval or one chunk. If more than K segments in a row fail, the writer reports `DeviceFailed`.

**Live window:** the writer always advances segment index and `seg_seq` together, including on abandonment. A log of n segments therefore holds live seqs only in `(head_seq − n, head_seq]`. Readers ignore headers older than that: such a segment's overwrite was lost in a crash, and its remaining content was already reclaimed. Without this rule, reclaimed frames could reappear depending on where the ring walk starts.

A summary is valid only for the header whose CRC it carries (§3.3). Found on the card: after a reformat, the open head segment showed the old volume's summary, because it had the same `seg_seq` at the same position, and its time range was cut short.

Readers treat non-`CUR` or out-of-sequence segments as holes. Because `seg_seq` isn't tied to position, skipping is safe; the verification scan in §7.2 step 3 tolerates abandoned segments that still carry stale headers, up to K in a row. A write-protect error (the card is worn out, §10) is different: it puts the volume into read-only mode.

### 7.4 Background index build

After mount, a background task reads every segment's header and summary (about 2 × 4 KiB per segment) and builds the **segment index** (§8). Writing can start immediately. Time queries wait for the index or fall back to on-disk binary search when only one epoch exists. The index costs ~48 B per segment: 3 MB for 250 GB at 4 MiB, and 12 MB for 1 TB.

Measured on the test card through the macOS reader, a full build probes 59,611 headers in about 20 s (about 3,000 reads/s). In a native SD slot (an ARM camera SoC: SDR104, Linux 5.15 `sdhci`) a random 4 KiB read costs about 0.29 ms wherever it lands. Coalescing summary(i) + header(i+1) into one 8 KiB read saves about 4%, and parallel reads gain nothing, because the host has no command queue. So probing costs about 0.58 ms per segment: 35 s for the 256 GB card and 2.3 min for 1 TB. Only reading fewer blocks helps, which is what directories do (§7.5).

A segment is **scanned** instead of described by its header and summary when:
- it has no valid summary (the head, a torn segment, or a summary not yet written; §6);
- its summary spans an epoch change (`epoch ≠ epoch_last`): summary RAPs carry no epoch;
- its RAP table is truncated (RAP lookups only);
- it starts an epoch span, or it is a log's first segment (`t_first = i64::MIN`).

The last rule exists because `t_first` is only a **lower bound** on the first record's time. After a crash that lost a segment's first records, the writer resumes inside that segment. A lower bound is harmless for the binary search, since the RAP walk-back corrects it, but span start times must be exact.

**Refresh** (`LogReader::refresh`) catches up with a running writer without a rebuild: find the head (O(log n) probes), drop entries the ring reclaimed (rescanning the new first entry, which now starts a span), re-index trailing entries that have no summary yet (they may still grow), and probe new segments up to the head. The result equals a fresh build (tested after random write bursts, across laps and epochs). Readers sharing a segment cache evict re-indexed segments.

### 7.5 Directories

Every `dir_every`-th segment (default 128, `seg_seq % dir_every == 0`) starts with a **DIR** record at 4 KiB, before its INFO records. It lists the earlier segments of the log: for each one, the header fields and summary fields the index uses (`seg_idx`, `seg_seq`, header CRC, `epoch`, `t_first`; `t_last`, `epoch_last`, summary flags). That's 48 bytes per entry, so a 128-entry record is 6 KiB, one per 512 MiB of 4 MiB segments, and adds about 0.001% to the host WAF.

- **What a directory lists.** It lists only closed segments whose summary write succeeded, at most `dir_every` of them, oldest first. The record is emitted right after the segment's header-barrier flush (§6), so everything it describes is durable before it is written. After a restart the writer seeds the list by reading the headers and summaries of the segments before the head: at most `dir_every` probes, about 75 ms on the card. Without that, the segments written before a restart would have to be probed one by one.
- **Cold build** (`LogIndex::build` when the head has `dir_every > 0`):
  1. Find the head (§7.2).
  2. Map each live seq to its index; the writer advances them together (§7.3).
  3. Read each directory segment's header and DIR record in one 12 KiB read.
  4. Take each live, listed segment from the directory. Probe every other live seq as before: those after the last directory, those written while directories were off, and the directory segments themselves.
  5. Segments that need a scan are still scanned: span starts, multi-epoch segments, and segments without a summary.

  On the 256 GB card this is about 470 directory reads instead of about 60,000 header and summary reads.
- **The ring tail is always probed.** The oldest `VERIFY_WINDOW + 2` live seqs never come from a directory. When the writer crashed, it may have begun overwriting them: a torn header, or several when abandoned segments chain up to the limit. Directories written earlier can't know that. (The very first live segment is also always scanned, because it starts a span.)
- **Same result.** A build from directories equals `LogIndex::build_by_probing` (the full probe). The crash suite checks this on 48-segment logs over several laps, with power cuts and restarts. A deterministic test tears tail headers out of order, and breaking the tail rule makes that test fail.

Directories are immutable and redundant. A torn or missing DIR record (CRC, chain, `rec_idx == 0`) just means probing that range.

## 8. Time

Wall clock is not monotonic: the RTC can reset, NTP can step, the clock can be set badly. Plain clamping is unsafe, because a single jump to 2099 would pin all later footage there.

- **`t_key`** = wall clock in ns, with these rules applied per log:
  - small backward steps (≤ 2 s) are clamped to `prev_t_key`;
  - a larger backward step starts a **new epoch** (`epoch += 1`, with `t_key = wall`);
  - a forward jump > 60 s sets `CLOCK_DISCONT`.

  Inside an epoch, `t_key` never decreases. Equivalently, `t_key` decreases exactly when the epoch increments, so records don't store the epoch: recovery and indexing count the decreases. The first segment of a never-written log has `t_first = i64::MIN`.
- **The segment index** is in RAM: `(seg_idx, seg_seq, epoch, epoch_last, t_first, t_last, has_summary)` ordered by `seg_seq` (`vffs::LogIndex`). Epochs form contiguous runs, the **epoch spans**: `(epoch, first entry, last entry, t_start, t_end)`. A segment where the clock stepped back belongs to two spans. Each span is binary-searchable by `t_first`.
- **Lookup** returns **all** matches (one per epoch covering t), ordered by `seg_seq`. Presentation decides how to show them; the FUSE view puts later epochs at the plain path and earlier ones with a suffix such as `-e3`.

## 9. Read path

### API (`vffs::LogReader`, M2)

```rust
let vol = Volume::open(dev)?;
let rd = LogReader::open(&vol, log_id)?;                    // builds the index (§7.4)
for rap in rd.find_time(stream, t) {                        // one per clock epoch covering t, in log order
    let frames = rd.decode_from(&rap).unwrap();             // KEY, then SEEK_P, then the stream forward
    for f in frames { /* f.pts, f.dts, f.ftype, f.t_key, f.epoch, f.data */ }
}
let rap = rd.rap_at_or_before(stream, &span, t);            // trick play, within one epoch span
let units = rd.decodable(&rap);                             // [KEY] or [KEY, SEEK_P]
let back = rd.raps_backward(stream, rap.pos);               // fast rewind (log order, crosses epochs)
let fwd = rd.raps_forward(stream, rap.pos);
let audio = rd.frames_at_time(&span, t);                    // non-RAP streams: skip t_key < t
let info = rd.stream_info(rap.pos, stream);                 // config in effect at a position
```

Positions (`Pos`) are `(seg_seq, offset)`, which is stable and ordered. Everything returning frames re-validates `seg_seq`, so reclaimed segments read as holes, never as wrong data. If a reclaimed RAP leaves no RAP at or before `t` (ring tail), `find_time` returns the first one after `t` in the same epoch.

### Seek to time t

1. Find the epoch spans covering `t`; in each, binary-search the last segment with `t_first ≤ t`.
2. Use the summary (or a scan) to find the last RAP for the stream in that epoch with `t_key ≤ t`; walk back through earlier segments of the span until one qualifies. Each step is one 4 KiB summary read, and RAPs are dense (≥ 1 per GOP, `SEEK_P` about every 1 s), so the walk is short. Header `last_rap`/`last_kf` pointers could make it O(1); they are not needed yet.
3. For a `SEEK_P`, the decoder also needs the stream's nearest preceding `KEY` (`key_for`).
4. Decode `KEY`, then `SEEK_P`, then forward.

Cost: a few reads, and at most about 1 s of decoding regardless of GOP length.

### Reverse playback and trick play

- **Fast rewind**: walk RAPs backwards, using the summary within a segment and the previous `seg_seq` from the index across segments.
- **Smooth 1× reverse**: decode forward from each RAP and present the frames in reverse. This is client-side, buffering about 1 s.
- **Scrubbing** may use log 0's low-res, short-GOP tier.
- Without `SEEK_P` from the encoder, RAPs fall back to keyframes.

### Concurrency with the writer

Readers re-validate `seg_seq` after every read. A mismatch means the segment was reclaimed mid-read, so the reader skips to the new tail. A reader may see records up to the writer's write offset, but only `durable_upto` is guaranteed to survive power loss.

### Ring tail

The oldest segment may start with fragments or mid-GOP frames whose keyframe has been reclaimed. Playback starts at its first complete RAP.

### Playback view (`vffs-view`, `vffs-fuse`; M3)

A read-only tree of fragmented MP4 files, one per fixed wall-clock window (default 60 s, UTC):

```
/<log>/<YYYY-MM-DD>/<HH>/<HH-MM-SS>.mp4        latest clock epoch covering the window
/<log>/<YYYY-MM-DD>/<HH>/<HH-MM-SS>-e<N>.mp4   earlier epochs (§8)
```

- **A file for window `[t, t + W)`** holds every frame of the log's video stream with `t_key` in the window, preceded by the decoder lead-in from that first frame's RAP: the nearest RAP at or before it in log order (`KEY`, or `KEY` + `SEEK_P` with the `KEY` one tick earlier). Consecutive files thus overlap by less than one RAP interval (~1 s with `SEEK_P`, else a GOP) and leave no gaps. The lead-in may come from an earlier epoch (a GOP continuing across a clock step) or from before a short stall; after a recording gap, the first frame is the resume keyframe, so nothing from before the gap appears.
- **Audio** (optional; default: the first AAC stream, trying the video's own log first) covers the same wall-clock range from its own log.
- **Listing** uses only the index: windows come from each segment's time range. A segment longer than a window may hide a recording gap (a recorder that stops and resumes keeps writing the same segment), so its windows are confirmed from the summary's RAP times, and the segment is scanned only if some remain unconfirmed. Gaps get no files, at the cost of about one segment read per gap.
- **File layout**: `ftyp`, `moov` (duration in `mvhd`/`mehd`), `sidx` (one reference per fragment, so players can seek without reading every `moof`), then one fragment per keyframe-delimited run of video with the audio whose wall time falls in it. Building a file's layout reads its window once and keeps only box bytes and `(log position, length)` per frame. Any byte range is then synthesized on demand through a small LRU of segments, so serving a file costs about one segment of memory, not the file. A file's size, which `stat` needs, needs its layout; layouts are cached, and `ls -l` of an hour reads that hour once.
- **Timing**: the video timeline is the stream's own dts, so variable frame rate and dropped frames come out right (a sample lasts until the next one). Audio is placed on that timeline by wall time, re-anchored at every fragment's first video frame. Frames are laid end to end while within one frame duration `d` of their target; a frame more than `d` late opens a gap (the previous frame lasts longer), and one more than `d` early is dropped. So audio never overlaps, every kept frame plays within `d` of its wall time, capture jitter is absorbed, and clock drift between audio and video costs one dropped frame or a short gap per `d` of drift.
- **Live data**: the view refreshes the index at most every few seconds (on lookups and directory reads). A file whose window is still being recorded is re-laid out after a refresh; files whose start the ring reclaimed disappear. A read of data reclaimed since the layout was built fails (`EIO`) rather than return other data.
- **Mount**: `vffs mount` (cargo feature `fuse`) via `fuser`: pure-Rust mount on Linux (needs `fusermount3`); on macOS, macFUSE. `fuser` 0.18 mounts through libfuse's `fuse_mount_compat25`, which macFUSE 5 stubs out (returns −1 with errno 0), so on macOS `vffs-fuse` calls `fuse_mount` itself and serves the descriptor with `Session::from_fd`. Unmount with `umount` (macOS) or `fusermount3 -u` (Linux). `vffs view` serves the same tree without FUSE (list a directory, or write a file).

## 10. Health and failure handling

- **Micron CMD56** (`vffs-health`; `arg 0x110005FB`, Linux `MMC_IOC_CMD`, needs a native SD host and `CAP_SYS_RAWIO`): read the 512-byte block, check the header `"MEBU"`, then byte 8 = QLC % used and byte 9 = SLC % used.
  - **Levels:** the more worn area decides; warn at 80%, critical at 95%, read-only at 100%.
  - **Vendor check:** the query is sent only to cards with MID 0x09 (Micron) unless forced, since CMD56 arguments are vendor-specific. Other vendors can be added.
  - **Where to see it:** `vffs health DEV` prints it. `vffs record` polls it at startup and hourly (`--health-secs`) and adds it to the stats lines.
  - **On the test card** (native slot): 0% QLC and 0% SLC after the 24 h soak (about 1 full-card write of 960).
- **Write-protect or `WP_VIOLATION` error**: the volume becomes read-only. Stop recording, alert, and keep serving playback.
- **Metrics**:
  - flush latency
  - write latency per chunk
  - host WAF
  - CRC failures during scans or reads
  - abandoned segments
  - `ERR` probes
  - projected end of life

## 11. Implementation plan

### Rust workspace

```
crates/
  vffs-format   on-disk structs (zerocopy), CRC32C, encode/decode; no I/O
  vffs          BlockDev trait, Volume, LogWriter, CommitCoordinator, mount/recovery, index, readers;
                `vffs::sim` (feature `sim`): SimDev, in-memory device with a crash/fault model
  vffs-media    H.264/H.265 Annex B + AAC ADTS parsing, avcC/hvcC, fragmented MP4 writer; no I/O
  vffs-view     clips (fMP4 laid out once, bytes synthesized on demand), by-time tree, audio placement
  vffs-fuse     read-only FUSE mount of the tree (Linux: pure Rust; macOS: macFUSE); not a default member
  vffs-cli      mkfs, info, dump, synth, ls (index), ingest, export, view; mount (feature `fuse`); verify (fsck) later
  vffs-capi     C API (cbindgen header include/vffs.h; lib vffs_capi, static and shared): recorder, clips by time
  vffs-health   CMD56 health query (Linux MMC_IOC_CMD) and portable parsing
```

### C port

`c/` is a module-for-module port of `vffs-format`, `vffs`, the clip part of
`vffs-view` and `vffs-media`, and `vffs-capi`, in C99 (no compiler
extensions) plus POSIX, behind the same `vffs.h`: a program links against
either library unchanged. Not ported: the CLI, the FUSE view, MPEG-TS
ingest and the health query.

The two are kept equivalent by a differential test (`make -C c diff`): one
workload, built against both libraries, must leave byte-identical images
and read back identical clips, also after a reformat, with a reader open
while recording, from crash images (torn and lost writes, from a C port of
`SimDev`) and from corrupt images. That makes equivalence a decision-level
property: ties, rounding, error codes and the probe order of binary
searches (which matters only on corrupt data) follow the Rust code. A
change to either side's decisions needs the same change in the other.

### BlockDev trait

```rust
trait BlockDev {
    fn size(&self) -> u64;
    fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<()>;
    fn write_at(&self, buf: &[u8], off: u64) -> io::Result<()>;   // P-aligned
    fn flush(&self) -> io::Result<()>;
    fn discard(&self, off: u64, len: u64) -> io::Result<()>;      // best-effort hint
}
```

Implementations:
- **`FileDev`**: an image file (`fsync`; `F_FULLFSYNC` on macOS).
- **Raw devices** (`FileDev`): on Linux, block devices open `O_DIRECT`; buffers not 4 KiB-aligned go through an aligned bounce buffer (offsets and lengths are already 4 KiB units), and flush is `fdatasync`, which the block layer turns into a cache flush only if the device reports a volatile write cache (`/sys/block/X/queue/write_cache`). Through a USB SD reader (`usb-storage`) the test card reports `write through`: no flush command is sent (measured flush latency ~0), so durability rests on the reader and card writing through, which only a power-cut rig can confirm. On macOS, `/dev/rdiskN`: size via `DKIOCGETBLOCKCOUNT`, `F_NOCACHE`, and flush via `DKIOCSYNCHRONIZE`, because `fsync`/`F_FULLFSYNC` return ENOTTY on raw nodes.
- **`SimDev`**: the simulated device for tests.

### SimDev crash model

The central test tool. Writes since the last `flush()` are held as pending. At an injected crash, the persisted state is:
- all flushed data;
- plus an **arbitrary subset** of pending writes, in **any order**, each possibly **torn** at 512 B granularity.

Optional fault modes:
- flip bits in previously flushed data (media corruption);
- return `EIO` on chosen ranges;
- write-protect after N bytes;
- **power cut after N writes**: from that write on, nothing more becomes pending or durable, while the host carries on unaware. It is followed by a crash. This injects crashes *inside* an operation, for example between a segment's data and its summary, or between a header and its barrier flush. Crashes between API calls can't reach those windows.

### Test strategy

1. **Unit and round-trip tests** of every struct, plus fuzzing of the decoders (`cargo-fuzz`). Decoders must never panic on arbitrary bytes.
2. **Property tests** (`proptest`): generate random workloads (streams, frame sizes, ftypes, clock behavior, commit points), crash at random points with random persistence, mount, and check I1–I6. Also check I7 on clean runs.
3. **Deterministic, seeded simulation**: long runs over many laps (small `S` and small logs), with crashes after every N writes.
4. **Real device**: run the cli against an image file, then against the test card (`/dev/rdisk4` on macOS, `/dev/mmcblkN` on Linux).
5. **Later**: a relay-controlled power-cut rig on Linux to validate the card's sudden-power-off claims.

### Milestones

| | Scope | Done when |
|---|---|---|
| M0 ✅ | Workspace, `vffs-format`, `SimDev`, `FileDev`, `mkfs`/`info`/`dump` | Format round-trips; fuzzers run |
| M1 ✅ | `LogWriter`, `CommitCoordinator`, fragmentation, mount/recovery, bad-segment abandon | Crash property tests pass for I1–I6 over many laps |
| M2 ✅ | Segment index, epochs, seek, RAP iterators, `ingest` (H.264/H.265 Annex B + AAC; other codecs deferred to Later) and `export` (fMP4) | Ingest an ffmpeg-made file, then export and play at a chosen time (`scripts/e2e-media.sh`: frames and audio packets bit-identical) |
| M3 ✅ | `vffs-fuse` with an fMP4 by-time view and optional audio | Files play in VLC/ffplay; seek works (`scripts/e2e-media.sh` on macOS/macFUSE: mounted files identical to `vffs view`, bit-exact frames and audio, frame-accurate seek; tree also checked on the test card through `vffs view`). Not yet: interactive VLC, a Linux mount, the card through the mount |
| M4 ✅ | `RawDev` on the real card, `vffs-health`, `vffs-capi`, a minimal recorder daemon | 24 h soak on the card with WAF and flush metrics. Done: `O_DIRECT` on Linux, `vffs record` (bit-exact on the card through a USB reader), `vffs-capi` (Rust tests; C and C++ smoke builds on macOS and Linux). 24 h soak passed (`/dev/sde`, USB reader): 1080p 20 Mb/s + 360p 2 Mb/s + AAC, 236.5 GB written at 2.9 MB/s, host WAF 1.0064, 5,184,000 video and 4,050,001 audio frames with 0 resyncs, late frames or drops, `main` wrapped (≈15,700 segments reclaimed), and 123/123 live-volume decodes clean; flush latency is not meaningful through a write-through reader. `vffs-health` works in a native slot (`vffs health`, recorder stats). Directories (§7.5) cut cold index builds by about 128×. Native slot (ARM camera SoC, write-back cache): flush p50 0.2 ms, max 6 ms; a cold open of 10.7k segments in 0.48 s instead of 17.2 s; on a physical card pull mid-recording, everything committed before the last ~1.5–2 s (commit interval plus reorder hold) survived and recording resumed on reinsert. That test found stale summaries after a reformat, now bound to their header CRC (§3.3) |
| Later | More codecs in `vffs-media`, `ingest` and the fMP4 writer: Opus audio (`Opus` sample entry + `dOps`, 48 kHz timebase, pre-skip from OpusHead) and VP8/VP9/AV1/AV2 video (`vp08`/`vp09` + `vpcC`, `av01` + `av1C`; AV2 fourcc and config box once its MP4 binding is final). Map keyframes to `KEY` and frames that reference only the keyframe (e.g. AV1 with a single reference to it) to `SEEK_P`. No on-disk format change: payloads stay opaque to VFFS | Each codec round-trips bit-exactly through `scripts/e2e-media.sh` and plays from the export |

## 12. Open questions

- **AU size of the test card**: `mkfs` default 4 MiB until measured, by reading `preferred_erase_size` on Linux or by timing.
- **SD cache on target kernels**: does the kernel enable it, and do flushes reach the card? Verify with a trace or the power-cut rig.
- **Irregular frame timing** (clock drift, an overloaded system dropping or delaying frames, variable frame rate): the format and index assume no period. Every record carries its own pts/dts and wall time `t_key`; lookup is by `t_key`; clips take video timing from dts and place audio by wall time (§9, Playback view; unit-tested for ±300 ppm drift, ±8 ms jitter and dropped frames). Still open:
  - `ingest` invents timestamps from `--fps` (Annex B has none). Take real ones instead: from the recorder daemon (M4), or from a container or an ffprobe timestamp list.
  - an end-to-end test with real VFR / drifting media (needs timestamped ingest).
- **FUSE mount**: tested on macOS (macFUSE 5.5, kernel backend) with an image. Still to check: a Linux mount (pure-Rust `fuser`), the card through the mount, kernel read sizes and readahead, and players or file managers that `stat` whole directories (each `stat` lays out a file).
- **Ingest timestamps**: `ingest` takes Annex B without timestamps, so it assumes constant fps and no B-frames (pts = dts). `vffs record` takes real pts/dts from a TS feed; B-frames (pts ≠ dts) are stored as given (`dts_delta`) but not yet tested end to end.
- **Index build time** on large cards (§7.4): about 20 s for 60 k segments on the macOS reader. Coalesced and parallel reads are not yet implemented.
- **Encoder support for `SEEK_P`**: which target SoC encoders can emit long-term-reference P-frames, and how to get frame-type metadata from them.
- **Disabling the card cache via CMD49**: a later experiment.
- **License**: Apache-2.0/MIT dual licensing is the Rust norm; GPL-2.0 would ease a future kernel port. **This is your decision.**
- **v2**: protected/event clips (copy to a separate log), encryption (AEAD per record, nonce `(log_id, seg_seq, rec_idx)`, signalled via `incompat`), FEC parity segments, kernel module.
