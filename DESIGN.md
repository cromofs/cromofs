# VFFS Design

Status: **implementation spec, v1**. Goals live in `CLAUDE.md`; this file records the design, decisions and rationale. Sections marked *(v2)* are out of scope for the first implementation; the format reserves room for them.

## 0. Decisions summary

| Topic | Decision |
|---|---|
| Language | Rust workspace; C API via `cbindgen` |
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
- There is **no mutable metadata**: no checkpoint, journal, or inode table. All state is derived at mount time from self-describing segment headers and records.
- Writes are strictly sequential and append-only within each log. Every segment is written front to back, completely. Committed data is never rewritten in place.

### Invariants

These are what the tests (§11) must check.

- **I1** After a crash, every committed record is recovered, absent media corruption, unless its segment has been reclaimed. A segment counts as reclaimed once the writer has begun overwriting it, even if that overwrite was not yet committed: a ring destroys its oldest data before the replacement is durable.
- **I2** Recovery never yields a record that was not written in that form (checked by CRCs, the `prev_crc` chain, `seg_seq` and `vol_uuid`).
- **I3** Per log, the recovered records appear in write order: a subsequence of what was written. Uncommitted records may survive a crash partially and with gaps, never out of order.

`crates/vffs/tests/crash.rs` checks I1–I3, I5 and I6 over randomized workloads with crashes. It also has a deterministic test for stale records resurrected after a resume (§7.2).
- **I4** No byte of committed data is rewritten until its segment is reclaimed.
- **I5** Every device write is `P`-aligned, within the log's single open segment, and at or after the previous write offset.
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

The data area is `[4 KiB, S − 4 KiB)`. Records are 8-byte aligned. The writer fills the data area completely (§3.4), then writes the summary.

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
| 46 | rsvd | u16 | |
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
| 29 | ftype | u8 | `KEY=1, SEEK_P=2, OTHER=3, INFO=4, PAD=5` |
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
- **PAD**: a header with `len` covering the gap to the next `P` boundary. If the gap is under 64 bytes, the pad extends to the following boundary. Any trailing gap under 64 bytes at the end of the data area is zero-filled.

### 3.3 Segment summary (at offset `S − 4 KiB`, written last)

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
| 36 | rsvd | u32 |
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

## 6. Commit and durability

- The card has a volatile write cache (A2), so data is durable only after `flush()`. On Linux, `flush()` = `fdatasync()` on the block device, which becomes REQ_PREFLUSH and then an SD cache flush. To verify on target kernels: whether the kernel enables the SD cache at all. If it doesn't, writes are durable on completion and flush is a no-op, which is also correct.
- **Never rewrite the partial tail block.** Pad forward with PAD. The space after a commit's PAD is where the next commit starts.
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

Readers treat non-`CUR` or out-of-sequence segments as holes. Because `seg_seq` isn't tied to position, skipping is safe; the verification scan in §7.2 step 3 tolerates abandoned segments that still carry stale headers, up to K in a row. A write-protect error (the card is worn out, §10) is different: it puts the volume into read-only mode.

### 7.4 Background index build

After mount, a background task reads every segment's header and summary (about 2 × 4 KiB per segment) and builds the **segment index** (§8). Writing can start immediately. Time queries wait for the index or fall back to on-disk binary search when only one epoch exists. The index costs ~48 B per segment: 3 MB for 250 GB at 4 MiB, and 12 MB for 1 TB.

## 8. Time

Wall clock is not monotonic: the RTC can reset, NTP can step, the clock can be set badly. Plain clamping is unsafe, because a single jump to 2099 would pin all later footage there.

- **`t_key`** = wall clock in ns, with these rules applied per log:
  - small backward steps (≤ 2 s) are clamped to `prev_t_key`;
  - a larger backward step starts a **new epoch** (`epoch += 1`, with `t_key = wall`);
  - a forward jump > 60 s sets `CLOCK_DISCONT`.

  Inside an epoch, `t_key` never decreases. Equivalently, `t_key` decreases exactly when the epoch increments, so records don't store the epoch: recovery and indexing count the decreases. The first segment of a never-written log has `t_first = i64::MIN`.
- **The segment index** is in RAM: `(seg_idx, seg_seq, epoch, t_first, t_last, has_summary)` ordered by `seg_seq`. Epochs are contiguous `seg_seq` ranges, and each is binary-searchable by time.
- **Lookup** returns **all** matches (one per epoch covering t), ordered by `seg_seq`. Presentation decides how to show them; the FUSE view puts later epochs at the plain path and earlier ones with a suffix such as `-e3`.

## 9. Read path

### API sketch

```rust
let vol = Volume::open(dev, OpenMode::ReadOnly)?;          // or ReadWrite for the recorder
let log = vol.log(0)?;
for hit in log.find_time(t)? {                              // one per clock epoch
    let mut it = log.decode_from(hit, stream)?;             // starts at KEY, then SEEK_P, then forward
    while let Some(rec) = it.next()? { /* rec.pts, rec.ftype, rec.payload */ }
}
let rap = log.rap_at_or_before(stream, t)?;                 // trick play
let units = log.decodable(rap)?;                            // [KEY bytes, SEEK_P bytes?]
let mut back = log.raps_backward(stream, t)?;               // fast rewind
```

### Seek to time t

1. Look up the segment in the index.
2. Use the summary (or a scan) to find the last RAP for the stream with `pts ≤ t`.
3. If none qualifies, follow `last_rap`/`last_kf` back.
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

## 10. Health and failure handling

- **Micron CMD56** (`arg 0x110005FB`, Linux `MMC_IOC_CMD`): read the 512-byte block, check the header `"MEBU"`, then byte 8 = QLC % used and byte 9 = SLC % used. Poll hourly. This is a vendor-specific plugin; other vendors can be added.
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
  vffs-cli      mkfs, info, dump (headers/records), verify (fsck, read-only), ingest, export (MP4)
  vffs-fuse     read-only FUSE view with fMP4 synthesis (Linux; macFUSE optional)
  vffs-capi     C API via cbindgen
  vffs-health   CMD56 (Linux)
```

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
- **`RawDev`**: on Linux, a block device with `O_DIRECT` (M4). On macOS, `FileDev` already handles `/dev/rdiskN`: size via `DKIOCGETBLOCKCOUNT`, `F_NOCACHE`, and flush via `DKIOCSYNCHRONIZE`, because `fsync`/`F_FULLFSYNC` return ENOTTY on raw nodes.
- **`SimDev`**: the simulated device for tests.

### SimDev crash model

The central test tool. Writes since the last `flush()` are held as pending. At an injected crash, the persisted state is:
- all flushed data;
- plus an **arbitrary subset** of pending writes, in **any order**, each possibly **torn** at 512 B granularity.

Optional fault modes:
- flip bits in previously flushed data (media corruption);
- return `EIO` on chosen ranges;
- write-protect after N bytes.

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
| M2 | Segment index, epochs, seek, RAP iterators, `ingest` (H.264/H.265 Annex B + AAC/Opus) and `export` (MP4) | Ingest an ffmpeg-made file, then export and play at a chosen time |
| M3 | `vffs-fuse` with an fMP4 by-time view and optional audio | Files play in VLC/ffplay; seek works |
| M4 | `RawDev` on the real card, `vffs-health`, `vffs-capi`, a minimal recorder daemon | 24 h soak on the card with WAF and flush metrics |

## 12. Open questions

- **AU size of the test card**: `mkfs` default 4 MiB until measured, by reading `preferred_erase_size` on Linux or by timing.
- **SD cache on target kernels**: does the kernel enable it, and do flushes reach the card? Verify with a trace or the power-cut rig.
- **Encoder support for `SEEK_P`**: which target SoC encoders can emit long-term-reference P-frames, and how to get frame-type metadata from them.
- **Disabling the card cache via CMD49**: a later experiment.
- **License**: Apache-2.0/MIT dual licensing is the Rust norm; GPL-2.0 would ease a future kernel port. **This is your decision.**
- **v2**: protected/event clips (copy to a separate log), encryption (AEAD per record, nonce `(log_id, seg_seq, rec_idx)`, signalled via `incompat`), FEC parity segments, kernel module.
