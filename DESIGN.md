# CromoFS Design

Status: **implementation spec, v1**. Goals live in `CLAUDE.md`; this file records the design, decisions and rationale. Sections marked *(v2)* are out of scope for the first implementation; the format reserves room for them.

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
| Superblocks               | Two immutable copies (first and last segment), written only by `mkfs`. Every segment header embeds a copy so both can be rebuilt (§7.6, proposed)                          |
| Bad segments              | Abandon, best-effort discard, continue. `seg_seq` is not tied to position (§7.3)                                                                                            |
| Power-fail signal         | Optional hook: stop issuing new writes, attempt one flush. Correctness never depends on it                                                                                  |
| Encryption *(v2)*         | AES-128-GCM per frame, a random key at least per segment, wrapped to viewers' public keys (HPKE P-256). The camera can't decrypt; viewers do. No full-disk encryption (§13) |
| License                   | MIT. It is GPL-compatible, so a future kernel port can include the code                                                                                                    |
| Ingest                    | `cromod`: one daemon and socket per volume, one message per frame, per-track access control (§5). No TS                                                                   |
| Multi-card                | Separate cards are separate volumes; strapped cards form one volume over pooled zones (§15, proposed)                                                                     |
| Cloud mirror              | Closed segments uploaded verbatim as objects by a separate read-only uploader, by priority as bandwidth permits; playback from card, bucket or both (§16, proposed)          |
| MoQ streaming             | Tracks, groups and frames map 1:1 to MoQ; group and object IDs derive from log position, identical on card and in the bucket; an origin serves each group from camera or cloud (§17, proposed) |
| Out of scope for v1       | Protected clips, encryption (§13), pooled logs with guaranteed retention (§14), FEC, kernel module, cache-disable via CMD49                                                 |

## 1. Model

### Terms (aligned with Media over QUIC)

CromoFS uses MoQ's names for media, so tracks and frames map one-to-one onto MoQ when they are streamed (§9). Storage terms MoQ has no equivalent for stay CromoFS's own.

| Term | Meaning | MoQ |
|---|---|---|
| **track** | One media sequence of one kind (HD video, SD video, audio, CV metadata), identified on disk by `(log, track_id)`. Configured by `TRACK_INFO` records | track |
| **group** | An independently decodable run of a track's frames: for video, from one `KEY` to the next (a GOP); for audio and metadata, one wall-clock second (§17) | group |
| **frame** | One access unit (video frame, audio frame, metadata sample), stored as one record or a chain of fragments (§3.4) | object (one frame per object) |
| **alternate** | One of several video tracks of the same scene at different resolutions (§9, AdaptivePlayhead) | alternate track (`altGroup` in the catalog) |
| **publisher** | A process that sends frames to `cromod` (§5) | publisher |
| **subscriber** | A process playing or forwarding frames (`Playhead`, a MoQ origin, the cloud uploader) | subscriber |
| **log** | A ring of segments with its own retention; holds one or more tracks | (none: storage) |
| **segment** | One allocation unit of a log, written once front to back | (none: storage) |


CromoFS is a **set of circular logs on a raw block device**, not a general-purpose filesystem.

- Space is reclaimed only by overwriting the oldest segment. There is **no garbage collection, no compaction, no allocation map**.
- There is **no mutable metadata**: no checkpoint, journal, or inode table. All state is derived at mount time from self-describing segment headers and records. Directory records (§7.5) only shorten that derivation: they are ordinary append-only records, written once, and readers may ignore them.
- Writes are strictly sequential and append-only within each log. Every segment is written front to back, completely. Committed data is never rewritten in place.

### Invariants

These are what the tests (§11) must check.

- **I1** After a crash, every committed record is recovered, absent media corruption, unless its segment has been reclaimed. A segment counts as reclaimed once the writer has begun overwriting it, even if that overwrite was not yet committed: a ring destroys its oldest data before the replacement is durable.
- **I2** Recovery never yields a record that was not written in that form (checked by CRCs, the `prev_crc` chain, `seg_seq` and `vol_uuid`).
- **I3** Per log, the recovered records appear in write order: a subsequence of what was written. Uncommitted records may survive a crash partially and with gaps, never out of order.

`crates/cromo/tests/crash.rs` checks I1–I3, I5 and I6 over randomized workloads with crashes, both between operations and mid-operation (a power cut after N device writes). After every crash it also checks the segment index and time lookups (§8–§9) against a brute-force scan. It also has a deterministic test for stale records resurrected after a resume (§7.2).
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
- **Default configuration** *(audio log: designed, not implemented; today audio is track 1 of log 0)*:
  - **log 0** `sub`: low-res video, the longest video retention
  - **log 1** `main`: main video
  - **log 2** `audio`: audio only, sized to outlive every video tier (§4)

  Logs share one device, one commit coordinator and one flush.
- `mkfs` writes only the superblocks, plus zeros over the rest of the first 64 KiB and the unused tail past the last whole segment. Those areas are where foreign partition tables and signatures live; a stale backup GPT could otherwise be "repaired" over SB0. It may also discard (`BLKDISCARD`) all segments as an FTL hint. Log segments are otherwise untouched: correctness never depends on erased contents, because data from a previous format is rejected by `vol_uuid`.

### Superblock (in block 0 of its segment)

| Off | Field | Type | Notes |
|---|---|---|---|
| 0 | magic | u32 | `"A0SB"` |
| 4 | crc | u32 | CRC32C of bytes 8..4095 |
| 8 | version | u16 | 1 |
| 10 | nlogs | u16 | ≤ 8 |
| 12 | incompat | u32 | Feature bits a reader must understand (encryption: `ENCRYPTED`, §13; FEC). 0 in v1 |
| 16 | vol_uuid | u8[16] | |
| 32 | sector_size | u32 | 512 |
| 36 | pad_unit | u32 | `P` |
| 40 | seg_size | u32 | `S` |
| 44 | compat | u32 | Ignorable feature bits |
| 48 | dev_bytes | u64 | Device size at format |
| 56 | created_ns | u64 | |
| 64 | logs[8] | 64 B each | `log_id u16, rsvd u16, first_seg u32, nsegs u32, rsvd u32, name [u8;48]` |

Every magic begins with the bytes `41 30` ("A0"): 0x4130, as in 4130 chromoly steel, so a CromoFS structure is recognizable in any hex dump. All integers are little-endian. Structs are fixed-layout (`#[repr(C)]` with `zerocopy`), and every header is CRC32C-checked.

## 3. Segment format

```
| seg hdr (4 KiB) | rec | rec | ... | rec | PAD | rec ... | summary (4 KiB) |
  ^ 0                                               data ends ^      ^ S − 4 KiB
```

The data area is `[4 KiB, S − 4 KiB)`. Records are 8-byte aligned. The writer writes the header block alone and flushes (§6, header barrier), fills the data area completely (§3.4), and writes the summary after the next flush (§6, deferred summary).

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
| 832 | rsvd | 192 B | zero |
| 1024 | sb_copy | 576 B | *(proposed)* The superblock's bytes 0..575, so it can be rebuilt (§7.6) |
| 1600 | rsvd | | zero to 4095 |

`Ptr` (24 B) = `seg_idx u32, offset u32, seg_seq u64, pts i64`. `seg_seq` starts at 1, so an all-zero `Ptr` means none. It is valid only if the segment at `seg_idx` still carries `seg_seq`. `offset` points to the record's first fragment.

### 3.2 Record

The record header is 64 bytes:

| Off | Field | Type | Notes |
|---|---|---|---|
| 0 | magic | u32 | `"A0RC"` |
| 4 | hdr_crc | u32 | CRC32C of bytes 8..63 |
| 8 | seg_seq | u64 | Must equal the segment header's |
| 16 | rec_idx | u32 | Sequential within the segment, starting at 0 |
| 20 | len | u32 | Payload bytes in **this fragment** |
| 24 | prev_len | u32 | Total aligned size of the previous record, for backward traversal (0 for the first) |
| 28 | track_id | u8 | 0xFF for PAD |
| 29 | ftype | u8 | `KEY=1, SEEK_P=2, OTHER=3, INFO=4, PAD=5, DIR=6`; v2 adds `WRAP=7` (§13) |
| 30 | flags | u16 | `FRAG_FIRST`, `FRAG_MID`, `FRAG_LAST`, `CLOCK_DISCONT` |
| 32 | pts | i64 | Track timebase |
| 40 | dts_delta | i32 | `pts − dts`, in track timebase (32 bits, like MP4's composition offset) |
| 44 | prev_crc | u32 | `hdr_crc` of the previous record in this segment, or the segment header's CRC for record 0 (§7.2) |
| 48 | t_key | i64 | ns (§8); INFO and PAD records carry the current `t_key` |
| 56 | payload_crc | u32 | CRC32C of this fragment's payload |
| 60 | total_len | u32 | Full payload length (same in every fragment) |

- **Payload**: one access unit (video frame or audio frame) or a TRACK_INFO blob. CromoFS is codec-agnostic and never parses bitstreams.
- **ftype** comes from the publisher, which takes it from encoder metadata:
  - `KEY`: IDR or keyframe
  - `SEEK_P`: references only the GOP keyframe or a long-term reference
  - `OTHER`: any other frame (audio frames use `OTHER`)
- **TRACK_INFO** (`INFO`): `track_id`, kind (video/audio/meta), codec fourcc, timebase, width/height or rate/channels, and extradata (avcC/hvcC/AudioSpecificConfig/OpusHead). It is written as the first records of **every** segment and again whenever the config changes. The encoded size is ≤ 2 KiB per track.
- **Payload conventions** (`cromo-media`; CromoFS itself never looks inside payloads):
  - video `avc1` / `hvc1`: one access unit per record, as NAL units with 4-byte big-endian length prefixes (the MP4 sample format). Parameter sets live out of band in the extradata (`avcC` / `hvcC`); when they change, the publisher writes a new TRACK_INFO. AUDs are dropped. pts and dts in a 90 kHz timebase.
  - audio `mp4a` (AAC): one raw AAC frame per record (no ADTS header); extradata is the AudioSpecificConfig; timebase = sample rate.
  - Opus (`Opus`, extradata = OpusHead) and VP8/VP9/AV1/AV2 video are reserved for a later milestone (see §11, Later); the tools don't ingest them yet.
- **PAD**: a header with `len` covering the gap to the next `P` boundary. If the gap is under 64 bytes, the pad extends to the following boundary. Any trailing gap under 64 bytes at the end of the data area is zero-filled.

### 3.3 Segment summary (at offset `S − 4 KiB`, written after the next flush)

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

The RAP table lists every `KEY` and `SEEK_P`; audio isn't indexed. If the table overflows, it is truncated and readers scan. A segment whose summary is missing or invalid (the head segment, or a torn one) is scanned.

### 3.4 Fragmentation

A record that doesn't fit in the remaining data area is split. The first part goes in this segment with `FRAG_FIRST`, and the rest continues at the start of the next segment's data area, after its header and TRACK_INFO records, with `FRAG_MID` and `FRAG_LAST`.

- **Why fragment?** Every segment is then written completely and sequentially, so the FTL never sees a partially overwritten AU, which would be internal WAF. The alternative is padding a tail gap of up to a whole keyframe (1–3 MB at 4K).
- Readers reassemble fragments by `(track_id, pts)` across consecutive segments. A fragment whose predecessor was reclaimed or lost is dropped.
- `Ptr` and RAP offsets always point at `FRAG_FIRST`.

## 4. Tracks and logs

- Audio is recorded **once**, in **its own log**, not alongside a video tier *(designed, not implemented; v1 put it in log 0)*. Reasons:
  1. **Independent retention**: audio is sized for its own duration, not as a side effect of the SD tier's share; the SD tier can be resized, gated or dropped without touching audio.
  2. **Independent policy**: audio is legally sensitive (consent laws in many jurisdictions). Its own log can be left out at `mkfs`, given a shorter retention, wiped, or (v2, §13) keyed separately, without touching video.
  3. **Audio without video**: recording can continue while video is off (privacy zones, a covered lens), and vice versa.
  4. **Symmetry**: every video tier is just an alternate (§9); none carries extra tracks.

  The two costs that kept it in log 0 in v1, and how they are handled:
  - **Padding**: committing a 64 kb/s log every second pads about 2 KiB per 8 KiB of audio (≈1.25× WAF on that log). A low-rate log therefore **commits only whole blocks** (§6, lagging commits): no padding in steady state, at the cost of up to `P/R` (0.5 s at 64 kb/s) more audio lost on a power cut than video.
  - **Open AUs**: three logs keep three AUs open (plus briefly a closed one's summary block). Whether the card's FTL tracks that many without internal WAF must be measured on the test card (§12).
- Tracks within a log are interleaved in arrival order. At most 16 tracks per log and 8 logs per volume.

### Sizing

`retention_i = size_i / rate_i`. To keep log 0 `k`× longer than log 1, set `size_i ∝ rate_i × retention_i`.

| Profile | log 1 (main) | log 0 (sub) | log 2 (audio) | 250 GB split, k = 4 (main / sub / audio) | Retention (main / sub, audio) |
|---|---|---|---|---|---|
| 1080p | 6 Mb/s | 1 Mb/s | 64 kb/s | 58.5% / 39% / 2.5% | ~2.3 d / ~9 d |
| 4K | 16 Mb/s | 1 Mb/s | 64 kb/s | 79% / 19.7% / 1.3% | ~1.1 d / ~4.6 d |

Default `mkfs` logs become `sub:39 main:58 audio:3` (audio slightly over its share, so it outlives SD).

**Endurance**: 240 TBW over 3 years ≈ 20 Mb/s average. The 4K profile (about 17 Mb/s) is inside that, with little margin. `mkfs` and the daemon should report the projected lifetime from configured rates.

## 5. Write path

```
publishers ──append(track, ftype, pts, dts, wall_ns, bytes)──▶ LogWriter[log]  (RAM buffer)
                                                                   │
                         CommitCoordinator (every T, or after KEY) ┘──▶ pwrite (O_DIRECT, aligned) ──▶ flush
```

- **`LogWriter`** owns one log's open segment and keeps in RAM:
  - the write offset;
  - `last_kf`/`last_rap` per track;
  - the open segment's RAP list;
  - the track configs;
  - the clock state (§8).

  It serializes records into an aligned buffer and writes out full 256 KiB chunks as they fill. It also writes the segment header and TRACK_INFO records on segment entry, fragments records at the boundary, and writes the summary when the data area is full.
- **`CommitCoordinator`** runs one commit per device:
  1. for each log: pad to `P`, then write the remaining buffer;
  2. issue a single `flush()`;
  3. advance each log's `durable_upto` (a `(seg_seq, rec_idx)` per log) and wake any waiters.
- **Threading (v1)**: one writer thread owns all `LogWriter`s and the coordinator. Publishers hand frames over through a bounded channel. If the channel fills, the publisher is told (it may drop or block); CromoFS never silently drops frames.
- **Power-fail hook (optional)**: `power_fail()` stops new device writes immediately, makes one best-effort commit within a deadline, then refuses further writes.

### Recorder (`cromo record`, M4) *(to be removed: replaced by `cromod`, below)*

TS ingest is not part of the product interface; publishers write frames to `cromod`. This section describes the current test recorder until `cromod` and its test client replace it (with `e2e-record.sh` and `soak.sh` ported to the client).

A minimal daemon in front of the `Recorder`. Input is an MPEG transport stream on stdin or a FIFO (ffmpeg or an encoder's TS output); `cromo-media::ts` demuxes it (PAT/PMT, PES with 33-bit PTS/DTS unwrapped). Video elementary streams map to logs in input order (default: the first to `main`, the second to `sub`); AAC goes to log 0.

- **Timestamps** are the encoder's pts/dts. **Wall time** follows the encoder clock from one anchor `(dts, system time)` shared by all tracks, so it is smooth and A/V-consistent; when arrival drifts more than 2 s from the prediction (a clock step, a stalled encoder), the anchor resets, and a step back becomes a new clock epoch (§8).
- **Ordering**: the TS muxer interleaves tracks only roughly, so frames wait in a 1.5 s reorder buffer and reach each log in wall-time order. Later stragglers are clamped and counted (`late`).
- **Commits** every `--commit-ms` (1 s) and after each keyframe. SIGINT/SIGTERM or end of input drains the buffer, commits and closes.
- **Metrics**: every `--stats-secs`, a line on stderr and a JSON object to `--stats-file`: frames, bytes, write rate, host WAF, commits, flush latency p50/p99/max, resyncs, late frames, TS drops.

`scripts/e2e-record.sh` replays a two-tier + AAC TS in real time into `cromo record` and checks every frame and audio packet bit-exact with the encoder's timing; `scripts/soak.sh` runs a long CBR feed with a monitor reading the live volume.

### Daemon (`cromod`) *(designed, not implemented)*

The production write interface. One process owns a volume; any number of publishers (encoder, audio capture, CV) send it frames over a socket. No TS, no files: one message is one frame.

**One daemon per volume.** A volume is one card or several strapped together (§15). Each runs as its own instance, `cromod@NAME` (a systemd template unit), with its own socket `/run/cromo/NAME.sock` and config `/etc/cromo/NAME.toml`. Separate cards are separate volumes with separate daemons, so a failure or restart of one never touches another. `NAME` is the administrator's (`cromo0`, `cromo1`, …), never the kernel's probe order.

```toml
# /etc/cromo/cromo0.toml
vol_uuid = "3f6c…"                                 # refuse any other card
members  = ["/dev/disk/by-id/mmc-MTSD256AKC7MS_0x1a2b3c4d"]   # one entry per strapped card
commit_ms = 1000

[tracks]                                           # MoQ track name → log and track id there, who may publish it
hd     = { log = "main",  id = 0, writers = ["encoder"] }
sd     = { log = "sub",   id = 0, writers = ["encoder"] }
audio  = { log = "audio", id = 0, writers = ["audiod"] }
cvmeta = { log = "sub",   id = 1, writers = ["cv"] }
```

**Card ownership.** Protection comes from who can open the card, not from the interface:
- A udev rule gives member devices to user `cromo`, group `cromo-read`, mode 0640. Only `cromod` (and root) can write; playback processes in `cromo-read` open the volume read-only through the library (`LogReader`, `Playhead`), which never writes (I6).
- `cromod` opens each member `O_EXCL` (and `O_DIRECT`), so mounts, auto-mounters and `mkfs` tools that also claim exclusively get "busy".
- At start it checks every member's superblock against `vol_uuid` and refuses to run on anything else, so a swapped card is never written. It never formats: `mkfs` stays a separate, explicit tool.
- Writes that still get through (root) are detected, not prevented: CRCs and `vol_uuid` checks make readers skip what they damaged.

**Socket.** `/run/cromo/NAME.sock`, `SOCK_SEQPACKET` (the kernel keeps message boundaries), mode 0660, group `cromo-write`. The connecting process's uid/gid (`SO_PEERCRED`) is checked against each track's `writers`.

**Protocol (v1).** Little-endian, each message a fixed header plus body. The protocol is the interface: publishers in any language implement it directly, without linking CromoFS.

| Message | Body | Reply |
|---|---|---|
| `HELLO` | protocol version | `OK` with version, `max_inline` |
| `PUBLISH` | track name, TRACK_INFO (codec, timebase, extradata) | `OK` with a track handle, or `ERR` (`unknown`, `denied`, `busy`: one writer per track) |
| `INFO` | handle, new TRACK_INFO (parameter-set change) | none |
| `OBJECT` | handle, `ftype`, flags (`CLOCK_DISCONT`), `pts`, `dts`, `wall_ns` (0: stamped on arrival), length; payload inline up to `max_inline`, else an `SCM_RIGHTS` memfd with offset (4K keyframes are megabytes) | none |
| `SYNC` | none | `DURABLE` with each open track's last durable frame, after the next commit |
| `PUBLISH_DONE` | handle | none |

- **No silent drops** (§5): when the writer's queue is full, `cromod` stops reading the socket and the publisher's `send` blocks (or returns `EAGAIN`). Blocked time is counted.
- **Isolation:** a publisher that exits closes only its own tracks; the others keep recording. A track's handle dies with its connection.
- **Errors** after `PUBLISH` (a malformed frame, a write-protected card) arrive as asynchronous `ERR` messages; a read-only volume (§10) fails every track.
- **Time and order:** `wall_ns` goes through the clock handling of §8. Tracks sharing a log are merged in wall-time order through a per-log reorder buffer (as in the test recorder, 1.5 s).
- **Reading** does not go through the socket: playback opens the volume read-only alongside the daemon (§9, concurrency).

**Tests** (to write before implementing):
1. Protocol round trip: a test client replays ffmpeg-made H.264/H.265 + AAC elementary streams (and a synthetic meta track) as tracks; export is bit-exact with the encoder's timestamps (replaces `e2e-record.sh`).
2. Access: `PUBLISH` of a track not in the config, by a uid not in `writers`, or a second writer on an open track, fails with the right `ERR`; nothing is written.
3. Isolation: kill one publisher mid-track (including with a memfd frame in flight); other tracks continue without gaps; the killed track's frames up to its last complete message are stored.
4. Backpressure: a slow device (SimDev with latency) makes publishers block; no frame is lost or reordered.
5. `SYNC`: after `DURABLE`, a power cut (SimDev) keeps every frame up to the reported ones.
6. Wrong card: a member with another `vol_uuid` makes `cromod` refuse to start, with nothing written.
7. Soak: the client drives `soak.sh` (replaces the TS feed).

## 6. Commit and durability

- The card has a volatile write cache (A2), so data is durable only after `flush()`. On Linux, `flush()` = `fdatasync()` on the block device, which becomes REQ_PREFLUSH and then an SD cache flush. To verify on target kernels: whether the kernel enables the SD cache at all. If it doesn't, writes are durable on completion and flush is a no-op, which is also correct.
- **Never rewrite the partial tail block.** Pad forward with PAD. The space after a commit's PAD is where the next commit starts.
- **Header barrier.** On opening a segment, the writer writes the 4 KiB header block on its own and flushes before any record goes into the segment. Without it, a crash could keep some of the new lap's data chunks but lose the new header. The old header and summary would then survive and describe records that were partly overwritten, and readers would trust them (found by the crash tests, as phantom RAPs at the ring tail). Pending writes persist in any order and tear at sector granularity, so the header can't share a write with data. Cost: one flush per segment, about every 0.5–4 s at typical rates, and no extra bytes.
- **Deferred summary.** A closed segment's summary is written only after the next flush (the next commit). A valid summary then implies the whole data area was durable before it, so readers can trust a summary without scanning. Written together, a crash could keep the summary but lose a data chunk. The summary is durable one commit later; if a crash comes first, the segment simply has none and readers scan it. If the ring wraps onto the segment before the summary is written, it is dropped. Briefly, this leaves two AUs open per log (the closed one's last block and the new one), which SD cards handle. `Recorder::close` flushes once more so the last summaries are durable on a clean shutdown.
- **Clock and segment boundaries.** `append` closes a full segment *before* ticking the clock for the new frame, so the summary's `t_last` and `epoch_last` describe the segment's own records. It opens the next segment *after* the tick, so `t_first` is the new frame's time.
- Host WAF from padding is `1 + (P/2)/(R·T)`. At 1 s and 4 KiB: 8 Mb/s → 1.002, 1 Mb/s → 1.016.
- **Lagging commits for low-rate logs** *(designed, not implemented)*. Padding every commit costs too much on a log whose rate is near `P/T` (audio at 64 kb/s writes 8 KiB/s, so a 4 KiB pad is a large fraction). At each commit such a log writes only its **whole** buffered blocks and keeps the partial tail in RAM, unless the tail's oldest record is older than `max_lag` (default 2 s), in which case it pads as usual. Steady-state audio then never pads; a sparse log (metadata) pads at most every `max_lag`. The flush is still shared, `durable_upto` simply advances less for that log, and a power cut loses at most `max(T, P/R)` of it. Applied to every log automatically (a high-rate log always has its tail younger than `max_lag`, so nothing changes for video). I7 becomes `1 + (P/2)/(R·max(T, min(max_lag, P/R)))`.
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

   Also rebuild the RAP list, `last_kf`/`last_rap`, the track infos and the clock from the scan:
   - The epoch is the header's epoch plus the number of `t_key` decreases among the records.
   - If the head segment has no INFO records, track infos are taken from the previous segment.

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

### 7.6 Superblock recovery *(proposed, not implemented)*

Mount needs a superblock: the geometry (`S`, `P`), the log layout and the current `vol_uuid` are nowhere else, so if SB0 and SB1 are both lost (the first and last segments fail, or a stray tool overwrites the start of the card) every segment is intact but unreadable. To make that recoverable, every segment header carries `sb_copy` (§3.1): the superblock's first 576 bytes, verbatim.

- **Cost**: none in I/O or wear. The header block is written anyway; the copy only fills bytes that are zero today. The writer already holds the superblock.
- **Integrity**: the header CRC covers the copy. The copy's own `crc` field also checks, computed over its bytes 8..575 followed by zeros to 4095 (the superblock block is zero past 576), so a copy is validated exactly as SB0 is.
- **Mount is unchanged**: it reads SB0/SB1 as before and never looks at `sb_copy`, and stays read-only (I6). Rebuilding is an explicit offline repair command (`cromo repair-sb`), the only tool besides `mkfs` that writes superblocks.

**Finding a header without the geometry.** Segments start at multiples of `S` from the start of the device, and SB0 is segment 0, so the first log segment is at offset `S`. For each candidate `S` (powers of two, 64 KiB to 256 MiB: 13 candidates), read the 4 KiB at `k·S` for k = 1, 2, … up to a few probes, plus the same from the end of the device (the last log's segments, before SB1). A valid header (magic, CRC) with a valid `sb_copy` is a candidate superblock.

**Choosing among candidates.** A card reformatted over old data still holds old headers with old copies. A candidate is accepted only if it is consistent with where it was found: the header's `vol_uuid` equals the copy's, its `seg_size` equals the candidate `S`, and its offset equals `(first_seg + seg_idx) · S` from the copy's log table for the header's `log_id`. Among accepted candidates the newest `created_ns` wins, and the repair reports any conflicting candidates and asks before writing.

**Not recoverable**: a volume whose superblocks were lost before any segment was written. It holds no recordings, so `mkfs` again.

**Tests** (to write before implementing):
1. Every header written (all logs, after abandonment, after resume) carries an `sb_copy` equal to SB0's first 576 bytes, and its `crc` validates.
2. Zero both superblocks, repair: the rebuilt SB0/SB1 are byte-identical to the originals, and the index built after repair equals the index before.
3. Reformat with a different `S` and `vol_uuid` over an image full of old segments, write a little, zero both superblocks: repair picks the new volume, not the old.
4. Fresh `mkfs`, zero both superblocks: repair reports the volume unrecoverable and writes nothing.
5. Corrupt `sb_copy` in the first headers it would find: repair skips them and uses a later one.
6. Mount never reads `sb_copy` (mount with copies zeroed behaves exactly as before), and the crash suite is unchanged.

## 8. Time

Wall clock is not monotonic: the RTC can reset, NTP can step, the clock can be set badly. Plain clamping is unsafe, because a single jump to 2099 would pin all later footage there.

- **`t_key`** = wall clock in ns, with these rules applied per log:
  - small backward steps (≤ 2 s) are clamped to `prev_t_key`;
  - a larger backward step starts a **new epoch** (`epoch += 1`, with `t_key = wall`);
  - a forward jump > 60 s sets `CLOCK_DISCONT`.

  Inside an epoch, `t_key` never decreases. Equivalently, `t_key` decreases exactly when the epoch increments, so records don't store the epoch: recovery and indexing count the decreases. The first segment of a never-written log has `t_first = i64::MIN`.
- **The segment index** is in RAM: `(seg_idx, seg_seq, epoch, epoch_last, t_first, t_last, has_summary)` ordered by `seg_seq` (`cromo::LogIndex`). Epochs form contiguous runs, the **epoch spans**: `(epoch, first entry, last entry, t_start, t_end)`. A segment where the clock stepped back belongs to two spans. Each span is binary-searchable by `t_first`.
- **Lookup** returns **all** matches (one per epoch covering t), ordered by `seg_seq`. Presentation decides how to show them; a [`Playhead`](#playhead) takes the latest unless given an epoch.

## 9. Read path

### API (`cromo::LogReader`, M2)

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

Positions (`Pos`) are `(seg_seq, offset)`, which is stable and ordered. Everything returning frames re-validates `seg_seq`, so reclaimed segments read as holes, never as wrong data. If a reclaimed RAP leaves no RAP at or before `t` (ring tail), `find_time` returns the first one after `t` in the same epoch.

### Playhead (`cromo::Playhead`)

The API for players and transports: a **playhead** on one track of one log returns its frames in decode order (`LogFrame`: track, frame type, pts/dts, wall time `t_key`, epoch, `clock_discont`, payload), plus `lead_in` and `config_changed`. It holds only a position, and each call borrows a `LogReader`, so the reader can be refreshed between calls.

```rust
let mut v = Playhead::new(track);
v.seek_time(&rd, None, t);                                  // or Some(epoch)
while let Some(p) = v.next(&rd) { /* p.frame, p.lead_in, p.config_changed; v.track_info() */ }
let mut a = Playhead::new(audio_track);                    // audio in step with the video start
a.seek_time(&rd, Some(first.frame.epoch), first.frame.t_key);
```

- `seek_time(rd, epoch, t)` (`None`: the latest epoch whose span covers `t`) finds the track's first frame in that epoch with `t_key ≥ t`. For a video track (by its `INFO`; without one, a track that has RAPs), decoding starts at the RAP at or before it in log order. At the ring tail that RAP, or the `KEY` a `SEEK_P` depends on, may be gone; then decoding starts at the next RAP in the epoch that can be decoded. Other tracks (audio) start at the frame itself. Frames before `t` are decoder lead-in: the caller decodes them and displays from `t`.
- A `SEEK_P` start returns its GOP's `KEY` first, flagged `lead_in`; the frames between the two are skipped.
- `seek_rap(rd, Dir::Forward | Dir::Backward)`: the next or previous decodable RAP from where decoding last started, across epochs (trick play). `seek_oldest` and `seek_newest` (the live edge) go to the ends of the log.
- `next(rd)` returns the track's frames in log order (`frames(rd)` is the same thing as an iterator). `clock_discont` marks clock steps, and the epoch changes where the clock stepped back. `config_changed` marks a `KEY` whose configuration differs from the previous `KEY`'s; `track_info()` gives the configuration at the last frame read.
- **Live**: at the end of the reader's index, `next` returns `None`. After `LogReader::refresh` it continues after its last frame, skipping anything the ring reclaimed in the meantime.

### AdaptivePlayhead (`cromo::AdaptivePlayhead`) *(designed, not implemented)*

One camera recorded at several resolutions, played as one track that uses the best resolution available, within a limit the application sets. Each resolution tier is an **alternate**: a `(log, track)` video track, one of a set of alternate tracks of the same content (an `altGroup` in a MoQ catalog). Today that means log 1 (HD) and log 0 (SD). The HD ring is shorter, so older recording exists only in SD. With motion-gated recording (the recorder writes HD only while there is motion; a recorder feature, not yet built), HD also has gaps. An `AdaptivePlayhead` drives one `Playhead` per alternate and switches between them at random-access points. It does not handle audio: audio is recorded once (§4), so the application plays it with its own `Playhead`, aligned by `t_key`.

```rust
let logs: Logs<_> = …;
let mut v = AdaptivePlayhead::new(&logs, alternates)?;      // or AdaptivePlayhead::auto(&logs)
v.set_policy(Policy::Max { height: 480 });                  // e.g. a small player, or low bandwidth
v.seek_time(&logs, None, t);
while let Some(f) = v.next(&logs) {
    // f.frame, f.alternate, f.lead_in, f.switched, f.config_changed; v.track_info()
}
```

**Renditions.** `new` takes an explicit list. `auto` takes every video track on the volume, which assumes one camera per volume. Renditions are ranked by pixel count from their `INFO`, re-read on `config_changed`, so a tier whose resolution changes is re-ranked. Each call borrows `&Logs`, as `Playhead` borrows `&LogReader`. Refresh, concurrency and live follow work the same way.

**Policy** (`set_policy`, at any time):

- `Auto`: the best alternate available. The default.
- `Max { height }`: the best available alternate with height ≤ `height`. If none fits, the smallest available. The application sets it from bandwidth estimates or the size of the video element. The library has neither.
- `Fixed(alternate)`: that alternate only, never falling back. Its gaps are skipped as a plain `Playhead` skips them.

**Availability.** Alternate r is *available at* wall time T if it has a decodable RAP at or before T in the matched epoch (see Epochs), and frames of r continue to T: no gap longer than `max_gap` (default 2 s, configurable) between that RAP and T. A gap is two consecutive frames of a track whose `t_key`s differ by more than `max_gap`. The ring tail, a recorder restart and motion gating all look the same here.

**Switching** happens only where the target alternate can start decoding. The frames returned are always continuous in wall time: no frame is displayed twice, and no wall time is skipped while some allowed alternate covers it.

- **Up** (the preferred alternate becomes available, or the policy allows a higher one): keep playing the current alternate until the target has a RAP at or after the current position. The switch happens at that RAP's time R: the current alternate's frames with `t_key < R`, then the target from R. There is no lead-in, so nothing is sent twice. Latency is up to one RAP interval of the target (~1 s with `SEEK_P`). To keep the cost bounded, the target is checked once per RAP of the current alternate, one summary read each.
- **Down, planned** (the policy lowers the limit): the same rule, at the target's next RAP. It is not immediate on purpose: an immediate switch needs lead-in frames, and sending a burst of them to save bandwidth is self-defeating.
- **Down, forced** (the current alternate stops: a gap is coming, or the ring tail): the current alternate's next frame is read ahead. If its `t_key` jumps more than `max_gap` past the last one returned, or it has none while a lower alternate has frames beyond the last one returned, the playhead switches to the best allowed alternate available just after the last frame returned. Let T be the time of the first frame of the target after the last frame returned. Decoding starts at the target's RAP at or before T, and frames with `t_key < T` come back flagged `lead_in`. That costs up to one RAP interval of extra decoding in the target. SD is cheap, and with `SEEK_P` this is ≤ ~1 s.
- **None available**: the playhead goes on to the earliest later time that some allowed alternate covers (a gap in every tier), as a `Playhead` does. At the end of the index, `next` returns `None`: this is the live edge, not a switch.

**Frames.** `AdaptiveFrame { frame: LogFrame, alternate, lead_in, switched, config_changed }`. `switched` marks the first frame from a new alternate, which is a RAP, possibly preceded by its `lead_in` frames. `track_info()` gives the new configuration. `lead_in` means decode but do not display. It covers the `KEY` of a `SEEK_P` start and every frame before the target time. Unlike `Playhead`, the caller never compares `t_key` itself. Each frame keeps its own alternate's pts/dts, whose timebase and origin differ between alternates. The common timeline is `t_key`: a player rebases pts at each switch (for MSE, `timestampOffset`, and a new init segment or `SourceBuffer.changeType`; for MoQ, another track; for WebRTC, a renegotiation or a simulcast layer).

**Seeks** follow `Playhead`. `seek_time` picks the best allowed alternate available at t, else the allowed alternate whose recording starts soonest after t. `seek_rap` steps through the current alternate's RAPs, then reapplies the policy at the new position. `seek_oldest` and `seek_newest` use the oldest or newest time of any allowed alternate, at the best alternate there.

**Epochs.** Epoch numbers are counted per log (§8), so they are not comparable across logs. With motion gating, HD may be off while the clock steps back by less than the time it was off: SD starts a new epoch, but HD's next `t_key` is still later than its last, so HD does not. Cross-log matching therefore uses wall time and rank: of the spans covering T, the latest in one log matches the latest in the other, the second-latest matches the second-latest, and so on. If the target has fewer spans covering T than the current log does, the time is ambiguous, and the playhead does not switch there. It stays on the current alternate, or for a forced switch it waits for the next time with an unambiguous match. A cross-log ordering in the format would remove the ambiguity; see §12.

**Tests (written before the implementation).** All on `SimDev` with two video tiers (different resolutions, timebases and GOPs, both with `SEEK_P`) and audio, checked against an oracle that computes, from whole-log reads, the wall-time coverage of each alternate and the expected output frame by frame:

1. **Continuity**: over randomized gap patterns in HD (motion on and off at random times), the displayed frames (not `lead_in`) are strictly increasing in `t_key`, with no wall time skipped while some allowed alternate covers it, and every frame is genuinely recorded.
2. **Preference**: under `Auto`, HD is played wherever it is available, except within one RAP interval after HD resumes (the wait for an up-switch).
3. **Up-switch**: at an HD RAP, with no `lead_in`, and `switched` set on exactly that frame.
4. **Forced down-switch**: at an HD gap, the SD frames before T are `lead_in` and start at a decodable SD RAP; the first displayed SD frame is the first after the last HD frame.
5. **Policy changes mid-play**: `Max` and `Fixed` take effect at the target's next RAP; `Fixed` never switches and skips its own gaps.
6. **Ring tail**: seeking to a time only SD still holds plays SD and switches up once HD's oldest time is reached.
7. **Live**: following a recording across refreshes and ring laps while HD toggles. The result equals what a fresh playhead returns over the same data.
8. **Epochs**: a clock step back that only SD sees (HD off at the time). The playhead does not switch at the ambiguous times and does not mix epochs.
9. **Concurrency**: several adaptive playheads with different policies on one shared `Logs`, from several threads, with a writer and periodic refresh. Each one returns what a single-threaded run returns.

### Seek to time t

1. Find the epoch spans covering `t`; in each, binary-search the last segment with `t_first ≤ t`.
2. Use the summary (or a scan) to find the last RAP for the track in that epoch with `t_key ≤ t`; walk back through earlier segments of the span until one qualifies. Each step is one 4 KiB summary read, and RAPs are dense (≥ 1 per GOP, `SEEK_P` about every 1 s), so the walk is short. Header `last_rap`/`last_kf` pointers could make it O(1); they are not needed yet.
3. For a `SEEK_P`, the decoder also needs the track's nearest preceding `KEY` (`key_for`).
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

### Playback is the application's

Playback targets browsers: Media Source Extensions, Media over QUIC, or WebRTC. Each wants something different (fMP4 segments, per-frame objects, RTP packets), and what they share is frames in decode order with timing and codec configuration. So the library stops at frames ([`Playhead`](#playhead)); containers, packetization and A/V alignment belong to the application. There is no MP4 code and no file view. `cromo export` writes raw streams (Annex B, ADTS) through the playhead, for checking recordings.

## 10. Health and failure handling

- **Micron CMD56** (`cromo-health`; `arg 0x110005FB`, Linux `MMC_IOC_CMD`, needs a native SD host and `CAP_SYS_RAWIO`): read the 512-byte block, check the header `"MEBU"`, then byte 8 = QLC % used and byte 9 = SLC % used.
  - **Levels:** the more worn area decides; warn at 80%, critical at 95%, read-only at 100%.
  - **Vendor check:** the query is sent only to cards with MID 0x09 (Micron) unless forced, since CMD56 arguments are vendor-specific. Other vendors can be added.
  - **Where to see it:** `cromo health DEV` prints it. `cromo record` polls it at startup and hourly (`--health-secs`) and adds it to the stats lines.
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
  cromo-format   on-disk structs (zerocopy), CRC32C, encode/decode; no I/O
  cromo          BlockDev trait, Volume, LogWriter, CommitCoordinator, mount/recovery, index, readers;
                `cromo::sim` (feature `sim`): SimDev, in-memory device with a crash/fault model
  cromo-media    H.264/H.265 Annex B and AAC ADTS, parsing and writing; avcC/hvcC; MPEG-TS demux; no I/O
  cromo-cli      mkfs, info, dump, synth, ls (index), ingest, export (raw streams), record, health; verify (fsck) later.
                Multi-call: run as `mkfs.<type>` (a link), it acts as `mkfs`, so `mkfs -t <type>` works
  cromo-health   CMD56 health query (Linux MMC_IOC_CMD) and portable parsing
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
2. **Property tests** (`proptest`): generate random workloads (tracks, frame sizes, ftypes, clock behavior, commit points), crash at random points with random persistence, mount, and check I1–I6. Also check I7 on clean runs.
3. **Deterministic, seeded simulation**: long runs over many laps (small `S` and small logs), with crashes after every N writes.
4. **Real device**: run the cli against an image file, then against the test card (`/dev/rdisk4` on macOS, `/dev/mmcblkN` on Linux).
5. **Later**: a relay-controlled power-cut rig on Linux to validate the card's sudden-power-off claims.

### Milestones

| | Scope | Done when |
|---|---|---|
| M0 ✅ | Workspace, `cromo-format`, `SimDev`, `FileDev`, `mkfs`/`info`/`dump` | Format round-trips; fuzzers run |
| M1 ✅ | `LogWriter`, `CommitCoordinator`, fragmentation, mount/recovery, bad-segment abandon | Crash property tests pass for I1–I6 over many laps |
| M2 ✅ | Segment index, epochs, seek, RAP iterators, `ingest` (H.264/H.265 Annex B + AAC; other codecs deferred to Later) and `export` (then fMP4; now raw streams through the playhead) | Ingest an ffmpeg-made file, then export and play at a chosen time (`scripts/e2e-media.sh`: frames and audio packets bit-identical) |
| M3 *(removed)* | `cromo-fuse` with an fMP4 by-time view and optional audio | Done and later dropped: browser playback (MSE, MoQ, WebRTC) needs frames, not files, so playback is the application's (§9) and the library ends at `Playhead` |
| M4 ✅ | `RawDev` on the real card, `cromo-health`, a minimal recorder daemon | 24 h soak on the card with WAF and flush metrics. Done: `O_DIRECT` on Linux, `cromo record` (bit-exact on the card through a USB reader). 24 h soak passed (`/dev/sde`, USB reader): 1080p 20 Mb/s + 360p 2 Mb/s + AAC, 236.5 GB written at 2.9 MB/s, host WAF 1.0064, 5,184,000 video and 4,050,001 audio frames with 0 resyncs, late frames or drops, `main` wrapped (≈15,700 segments reclaimed), and 123/123 live-volume decodes clean; flush latency is not meaningful through a write-through reader. `cromo-health` works in a native slot (`cromo health`, recorder stats). Directories (§7.5) cut cold index builds by about 128×. Native slot (ARM camera SoC, write-back cache): flush p50 0.2 ms, max 6 ms; a cold open of 10.7k segments in 0.48 s instead of 17.2 s; on a physical card pull mid-recording, everything committed before the last ~1.5–2 s (commit interval plus reorder hold) survived and recording resumed on reinsert. That test found stale summaries after a reformat, now bound to their header CRC (§3.3) |
| M5 *(v2)* | Encryption (§13): `ENCRYPTED` bit, `WRAP` records, per-AU AES-128-GCM with HPKE-wrapped keys; a browser player (WebCrypto + MSE) | Crash property tests also assert that no (key, nonce) pair repeats, across resumes and laps; flipping a byte of any frame or of its associated header fields fails decryption, while recovery and indexing still work without keys; an encrypted clip plays and seeks in Chrome, Firefox, Safari (macOS) and iOS Safari 17.1+, from the camera on a LAN with no cloud access |
| Later | More codecs in `cromo-media`, `ingest` and `export`: Opus audio (extradata OpusHead, 48 kHz timebase) and VP8/VP9/AV1/AV2 video (extradata `vpcC` / `av1C`, as in MP4; AV2 once its binding is final). Map keyframes to `KEY` and frames that reference only the keyframe (e.g. AV1 with a single reference to it) to `SEEK_P`. No on-disk format change: payloads stay opaque to CromoFS | Each codec round-trips bit-exactly through `scripts/e2e-media.sh` and decodes from the export |

## 12. Open questions

- **AU size of the test card**: `mkfs` default 4 MiB until measured, by reading `preferred_erase_size` on Linux or by timing.
- **SD cache on target kernels**: does the kernel enable it, and do flushes reach the card? Verify with a trace or the power-cut rig.
- **Irregular frame timing** (clock drift, an overloaded system dropping or delaying frames, variable frame rate): the format and index assume no period. Every record carries its own pts/dts and wall time `t_key`; lookup is by `t_key`, and players align audio to video by wall time (§9). Still open:
  - `ingest` invents timestamps from `--fps` (Annex B has none). Take real ones instead: from the recorder daemon (M4), or from a container or an ffprobe timestamp list.
  - an end-to-end test with real VFR / drifting media (needs timestamped ingest).
- **Ingest timestamps**: `ingest` takes Annex B without timestamps, so it assumes constant fps and no B-frames (pts = dts). `cromo record` takes real pts/dts from a TS feed; B-frames (pts ≠ dts) are stored as given (`dts_delta`) but not yet tested end to end.
- **Index build time** on large cards (§7.4): about 20 s for 60 k segments on the macOS reader. Coalesced and parallel reads are not yet implemented.
- **AdaptivePlayhead** (§9):
  - **Cross-log time ordering**: epochs don't match across logs, so wall time is ambiguous at times one log saw a clock step and another didn't. One fix is a volume-wide commit sequence in each segment header, so a frame's place in the volume's write order is known across logs. This is a format change; is it worth it, or is "don't switch at ambiguous times" enough?
  - **`max_gap`**: 2 s is a guess. It must be larger than the longest normal frame interval (low-fps static scenes) and smaller than the shortest motion-gated gap.
  - **Motion-gated recording** in `cromo record`: write HD only during motion. Each HD run must start on a keyframe: request an IDR from the encoder, or keep a pre-roll buffer of HD from the last keyframe so the start of the motion isn't lost. How the target encoders report motion and accept keyframe requests is still to find out.
  - **Same camera**: `auto` assumes all video tracks on the volume show the same scene. A multi-camera volume would need an alternate-group id (MoQ `altGroup`) in `TRACK_INFO`.
- **Encoder support for `SEEK_P`**: which target SoC encoders can emit long-term-reference P-frames, and how to get frame-type metadata from them.
- **Disabling the card cache via CMD49**: a later experiment.
- **Growing a multi-card volume** (§15): adding a member needs every existing superblock to learn the new member table, but superblocks are written only by `mkfs`. Options: a new superblock generation written by an explicit offline `cromo add-member` (two copies per card, one at a time, so a crash leaves a valid one), or members that discover each other from headers alone.
- **`cromod` readers**: playback opens the volume read-only beside the daemon. If that is too much privilege for a web server, a read API on a second socket (`/run/cromo/NAME.read.sock`) could serve frames instead.
- **Open AUs with a separate audio log** (§4): three logs means three open AUs. Measure on the test card whether its FTL keeps internal WAF near 1 with three interleaved sequential tracks (soak with `sub`, `main`, `audio` and compare the card's wear counter per TB written against the two-log soak).
- **v2**: protected/event clips (copy to a separate log), encryption (designed in §13; milestone M5), pooled logs with guaranteed retention (designed in §14), FEC parity segments, kernel module.

## 13. Encryption *(v2)*

Not implemented. Video and audio frames are encrypted one frame at a time with AES-128-GCM, under a random key that changes at least once per segment. Each key is wrapped to the viewers' public keys with HPKE. The camera can seal frames but never open them: someone who steals the card or the whole camera can't read past recordings, and a compromised camera exposes only what it records from then on. No full-disk encryption: its key would have to live on the camera, so it protects only against card theft, and its XTS mode detects no tampering.

### What is encrypted

| Encrypted | Readable |
|---|---|
| Frame payloads: `KEY`, `SEEK_P`, `OTHER` | Superblock, segment headers, summaries, record headers (timestamps, sizes, frame types), `INFO`, `DIR`, `PAD`, `WRAP` |

Everything the camera needs without a key stays readable: head finding, recovery, the segment index, seeking, ring reclaim, and serving frames with their timestamps for the application's container (`INFO` holds the codec configuration, e.g. for an MP4 header). What this reveals:
- recording times;
- frame sizes, so motion shows as bitrate spikes;
- resolution, codec and profile.

Padding frame sizes would hide activity at a bandwidth cost; it's left out of v2.

### Format changes

- **Superblock.** A new `incompat` bit, `ENCRYPTED`, so v1 readers refuse the volume. Viewers' public keys are not stored on disk. They are recorder configuration, so adding or revoking a viewer writes nothing to the card.
- **`WRAP` record** (`ftype = 7`). It holds one data key, wrapped once for each viewer: an 8-byte key fingerprint, the 65-byte HPKE `enc`, and the 32-byte wrapped key (16 B key + 16 B tag). That's about 105 B per viewer.
  - It's written first in every segment, after `DIR` and before `INFO`.
  - It's written again as the first record after every resume (§7.2 step 5).
  - Each frame after a `WRAP` record uses its key, up to the next `WRAP`. The key is drawn fresh from the OS CSPRNG each time (`getrandom`, waiting until the generator is seeded at boot).
- **Encrypted frames.**
  - The unit of encryption is the access unit (AU), not the fragment. An AU split across segments (§3.4) uses the key in effect at its `FRAG_FIRST`.
  - The 16-byte tag follows the ciphertext, at the end of `FRAG_LAST`; `total_len` includes it.
  - `payload_crc` covers ciphertext, so recovery and scanning work without keys.
- **Nonce** (96 bits): the `rec_idx` of the AU's `FRAG_FIRST` record (u32), followed by zeros.

  It's unique per key because a key lives only between its `WRAP` record and the next one, within one segment and one writer session, and `rec_idx` only grows within a segment.

  The new `WRAP` after a resume is what makes this safe. Recovery resumes at the end of valid data in the head segment, so records lost in a crash are written again with the same `seg_seq` and `rec_idx` but different contents (§7.2). The nonce `(log_id, seg_seq, rec_idx)` considered earlier would repeat under the old key, which breaks GCM: it exposes both plaintexts and allows forged tags. The valid bytes that a resume writes again are identical ciphertext, so they don't count as reuse.
- **Associated data:**
  - from the volume and log: `vol_uuid`, `log_id`;
  - from the record header: `track_id`, `ftype`, `pts`, `dts_delta`, `t_key`, `total_len`, `CLOCK_DISCONT`.

  A frame can't be moved to another time, track or log, or have its type changed, without the tag failing. Fragment fields (`len`, `flags` other than `CLOCK_DISCONT`, chain CRCs) are excluded, since they differ between an AU's fragments.
- **HPKE** (RFC 9180): base mode, `DHKEM(P-256, HKDF-SHA256)`, `HKDF-SHA256`, `AES-128-GCM`. The HPKE `info` is `"cromofs-v2-wrap"`, then `vol_uuid`, `log_id`, `seg_seq` and the `WRAP` record's `rec_idx`. A wrapped key therefore opens only at its own place on the card.

  P-256 and AES-GCM were chosen because browsers implement them natively in WebCrypto (ECDH P-256, HKDF and AES-GCM in every engine). Camera SoCs with ARMv8 crypto instructions run AES-GCM at far more than the card's write rate.
- **Cost.** 16 B per frame: about 1.7 KB/s for two 30 fps video tracks plus AAC, or 0.1% at 16 Mb/s. Also one `WRAP` record (about 170 B for one viewer) and one ECDH per viewer per segment, every ~2 s at 16 Mb/s.

Audio stays in its own log with its own keys, so it is still stored once and mixed in at playback, whichever resolution is playing.

### Not covered

- **Origin authenticity.** Anyone can encrypt to a public key. Someone with the card could replace segments with their own, correctly wrapped and tagged. If recordings must serve as evidence, the camera must also sign. One option is a device key in a secure element signing each summary over a hash of the segment's records; that stays a later extension.
- **Deletion and rollback.** Segments can be erased or old ones restored. The `seg_seq` gaps and `vol_uuid` show a reformat or a hole, but nothing proves completeness.

### Playback

The camera never decrypts. It serves ciphertext, and the viewer decrypts:

1. **Clips.** The application's fMP4 packager emits the encrypted samples in `mdat`, with `trun` sample sizes equal to the plaintext size. Each fragment carries a box listing, for each sample:
   - which wrapped key it uses (the `WRAP` record's contents, sent once per key);
   - its nonce;
   - its tag.

   The box layout is to be decided; CENC's `senc`/`saiz`/`saio` structure is one candidate.
2. **Browser.**
   - WebCrypto unwraps each key with ECDH P-256 and HKDF, then decrypts each sample in place with AES-GCM (ciphertext plus tag).
   - JavaScript strips the box and appends the fragment to Media Source Extensions: Chrome, Edge, Firefox and Safari on macOS, and `ManagedMediaSource` on iOS 17.1+.
   - Seeking works at any RAP, because every frame decrypts on its own.

   Not CENC with EME: Clear Key isn't supported in Safari, and FairPlay or Widevine need licences and a licence server.
3. **Other transports** (Media over QUIC, WebRTC, through the reader API): frames pass through encrypted, with their nonce and key reference, and are decrypted at the viewer. Media over QUIC can carry them as end-to-end encrypted objects as they are. WebRTC uses its own frame encryption (SFrame, RFC 9605), so the camera would have to re-encrypt, unless a later revision makes the on-card format SFrame-compatible.

### Keys

- **The private key lives with the viewers.** It's created on the user's phone at onboarding; the camera receives only the public key.
- **Local playback needs no cloud.** Apps keep the private key in secure storage, and browsers keep it as a non-extractable WebCrypto key in IndexedDB.
- **New devices** get the key once, by QR pairing with the phone or from a cloud backup encrypted under the user's passkey or password.
- **Several viewers:** the camera wraps each key to every one of them, or to a shared household key.
- **Rotation and revocation:** after the recipient list changes, new segments are wrapped to the new list, and old keys age out of the ring with their video. Revocation is complete once the ring has wrapped. Video recorded earlier, and copies already exported, stay readable to the old viewer.

## 14. Pooled logs *(v2, proposed)*

Not implemented. In v1 every log owns a fixed range of segments, so it keeps a fixed number of bytes, and its retention in time floats with the bitrate (§4). The pool lets a log keep a **guaranteed duration** instead, with the rest of the card going to **best-effort** logs. The typical use is 30 days of SD video and audio, with HD kept for as long as the remaining space allows.

### Model

- **Zones.** The data area (between SB0 and SB1) is cut into zones of `zone_segs` segments (default 1 GiB: 256 × 4 MiB, so 233 zones on the test card). A zone belongs to one log at a time.
- **A log's zones are its ring.** A log writes a zone front to back and then moves to another zone, chosen by the allocator below. Within a zone everything stays as in v1: sequential whole segments, header barrier, deferred summaries, fragmentation. WAF is unchanged.
- **Ownership is self-describing.** Every segment header already carries `log_id`. A zone's owner is the log in its first valid header, and there is no allocation map. Changing a zone's owner is the new owner opening the zone's first segment, which the header barrier makes durable (§6).
- **Policies** (per log):
  - `guaranteed(T)`: keep at least the newest `T` of recorded footage.
  - `best_effort(weight, min_zones)`: keep whatever space is left. Default `min_zones = 2`, so a best-effort log always keeps at least one full zone.

### Retention is recorded duration, not calendar time

A guarantee measured by the wall clock would fail at the first clock jump: one step to 2099 would make every zone look expired and hand the guaranteed footage to HD. So `T` counts **recorded** time.

- Each segment header gains `rec_cum_ns`: the log's total recorded duration at the segment's start. The writer accumulates it from the gaps between consecutive `t_key`s, capping each gap at 2 s and counting 0 across a clock step or `CLOCK_DISCONT` (§8). It never decreases, and after a resume it is rebuilt from the head segment's header and records.
- A zone of a guaranteed log is **expired** when the recorded time after it is at least `T`:
  `rec_cum(now) − rec_cum_start(next zone of the log) ≥ T`.
  Everything in an expired zone is older than the newest `T` of footage.
- If the camera is off for three days, SD still holds 30 days of footage, not 27. With continuous recording, recorded time and calendar time are the same.

### Allocator

When a log fills its zone, it takes the first zone it finds in this order:

1. a **free** zone (never written since `mkfs`, or entirely bad);
2. an **expired** zone of a guaranteed log (that log's oldest);
3. the oldest zone of the best-effort log with the most retained recording per unit of `weight`, if that log owns more than `min_zones`;
4. otherwise, **shortfall**: the requesting log's own oldest zone. For a guaranteed log this breaks its guarantee, so the writer emits `retention_shortfall` and counts it.

A log never gives up its head zone. A guaranteed log never takes another guaranteed log's unexpired zone. A guaranteed log reuses its own oldest zone through rule 2 once that zone expires, so in steady state it stays at `T` plus at most two zones (the partly expired oldest zone and the partly written head zone). All other space flows to best-effort logs. If the SD bitrate drops, HD grows. If SD's bitrate rises, SD takes zones from HD's tail, one zone at a time.

The allocator is a pure function of the zone table, the policies and `rec_cum`. It is unit-tested on its own and needs no persistent state: after a crash the writer recomputes it.

### Sizing: 30 days of SD on the test card

| SD video + AAC | 30 days takes | HD (6 Mb/s) gets | HD retention |
|---|---|---|---|
| 1.06 Mb/s (§4 default) | 343 GB | doesn't fit | — |
| 576 kb/s (512 + 64) | 187 GB | ≈ 61 GB | ≈ 23 h |
| 758 kb/s | 246 GB | `min_zones` only | ≈ 45 min |

Things to note:
- The default sub profile doesn't fit 30 days on a 250 GB card. SD plus audio must average under about 750 kb/s, and in practice about 600 kb/s so that HD keeps most of a day.
- VBR is safe in either direction: a busy week takes zones from HD, and a quiet one gives them back.
- `mkfs` and the recorder should report the guaranteed log's projected footprint and HD's projected retention from the measured rates.

### Format changes

- **Superblock:** a new `incompat` bit, `POOL`, so v1 readers refuse the volume, and `zone_segs u32` at offset 576. In a pool volume, `logs[].first_seg` and `nsegs` are 0.
- **Segment header:**
  - `seg_idx` is the segment's index in the volume's data area, not within the log, and `Ptr.seg_idx` means the same;
  - at offset 832: `rec_cum_ns u64`;
  - at offset 840, 16 bytes: the log's policy at the time of writing (`class u8`, `rsvd u8`, `min_zones u16`, `weight u32`, `retain_ns u64`).

  The policy is recorder configuration (`retain` in the `cromod` config, §5), so changing it needs no `mkfs`. It is stored in every header so that a restarted writer without configuration keeps the last policy, and so that tools can report it.
- **Zone base.** In a zone that log L entered with `seg_seq = b`, the segment at offset `k` is live for L only if it is `CUR` for L with `seg_seq == b + k`. This replaces the v1 live window `(head_seq − n, head_seq]` (§7.3), which assumed a fixed `n`. It is stricter: every live segment's seq follows from its zone's base. The writer advances offset and seq together, as now, including on abandonment.

### Mount and recovery

1. **Zone table.** Probe the first header of every zone, re-probing forward up to K segments on `NONE`/`ERR`, as for bad segments (§7.3). Each probe gives the owner and the base `b = seg_seq − k`. That's 233 probes on the test card, about 70 ms in a native slot.
2. **Per log:** sort its zones by base; the newest is the head zone. Inside it, find the head with the v1 binary search and verification scan (§7.2 steps 2–5), with `P(i) := CUR_L(i) ∧ seq(i) == b + k`.
3. **Allocator state:** each zone's `rec_cum_start` is in the header already read in step 1, so recording can resume after step 2.
4. **Index build** (§7.4) walks each log's zones in base order. Directories (§7.5) already list `seg_idx` explicitly, so they work unchanged; only the seq-to-index mapping goes through the zone table instead of arithmetic.

**Reclaim is per zone.** Once a new owner has opened a zone's first segment, the whole zone counts as reclaimed for its previous owner (I1), and readers drop it at the next refresh. A best-effort log therefore loses one zone at a time (about 23 minutes of HD at 6 Mb/s per 1 GiB zone). A crash before the new owner's header is durable leaves the zone with its previous owner, possibly minus its first segment if the header write tore. Either way, every live segment belongs to exactly one log.

### Invariants and tests

- **I8 (guarantee).** A guaranteed log always retains at least `min(T, everything it recorded)` of recorded footage, unless `retention_shortfall` was reported.
- **I9 (ownership).** Every live segment has exactly one owner, and all live segments in a zone share that owner and base.
- Crash suite (§11): random per-log rates, including idle periods, SD bursts that force zone stealing, and clock steps both ways; power cuts in the middle of a zone handover. Check I1–I3 and I5–I9 after every crash, and check index builds from directories against a full probe.
- Allocator property tests: on random zone tables and rate traces, the victim never violates I8 when a non-shortfall choice exists.

### Not covered

- **Maximum retention** (privacy rules such as "delete after 30 days"). The pool reclaims expired zones only when space is needed, so old footage can outlive `T`. Enforcing a maximum would need an active discard of expired zones and a calendar-time policy, which brings back the clock problem above.
- **Migrating v1 volumes.** A pool volume is a `mkfs`-time choice.

## 15. Multi-card volumes *(proposed, not implemented)*

Several cards strapped into one larger volume: one `cromod`, one socket, one set of logs. Separate cards that are *not* strapped are simply separate volumes (§5, one daemon each).

### Model

- **Members.** A volume has 1–8 member cards. Every member carries its own SB0/SB1, so any one card identifies the set. All members share `vol_uuid`.
- **Built on zones (§14).** The pool is every zone of every member. Zones are numbered across members in member order, so a global segment index (and `Ptr.seg_idx`) names a member and an offset with no table. A log's zones can lie on any members; reading a log is unchanged apart from that mapping.
- **One segment size.** `S` must be a multiple of every member's AU; `mkfs` uses the largest AU (powers of two).
- **Placement** (allocator rules, added to §14's):
  1. a log's head zone is on one member at a time, so each card sees at most one open AU per log;
  2. heads of different logs go to different members when possible (HD on one card, SD and audio on another): bandwidth adds up, and each card keeps fewer AUs open;
  3. guaranteed logs prefer the least-worn member (§10).
- **Commit** flushes every member that has pending writes, in parallel; a commit is durable when all of them are.
- **Optional mirroring** of guaranteed logs: `guaranteed(T, copies = 2)` writes each of the log's zones on two members. SD and audio are small next to HD, so surviving a card failure costs little. Readers use either copy.

### Failures

- **A member fails or is pulled:** its zones are lost, as a bad segment range is (§7.3): each log has a time gap where its zones were (none for mirrored logs). Recording continues on the remaining members; `cromod` reports the volume degraded. When the card returns (same `vol_uuid` and member index) its zones rejoin.
- **A member wears out** (read-only, §10): its zones stay readable and are never allocated again.
- **Mount with a member missing** is allowed and degraded: each member's superblock lists all members, so the gaps are known.

### Format changes

- **Superblock:** `incompat` bit `MULTI`; `member_idx u16`, `nmembers u16`, and a member table (per member: size, AU, first global segment) after the zone fields of §14.
- **Segment header:** none beyond §14 (the global `seg_idx` already locates the member).

### Not covered

- **Striping one log across cards** (segment `i` on card `i mod N`): a lost card would punch a gap every N segments into every log.
- **Growing a volume** (adding a card later): the new card's zones could simply join the pool, but every existing member's superblock would need the new member table, and superblocks are written only by `mkfs`. Open question (§12).

### Tests

- Two- and three-member SimDev volumes in the crash suite, with power cuts during cross-member zone handover and during multi-member commits; I1–I3, I5–I9 after every crash.
- Pull a member mid-recording: recording continues; the index shows gaps exactly where its zones were; reinserting it restores them.
- Mirrored guaranteed log: lose either member, still no gap in SD and audio.

## 16. Cloud mirror *(proposed, not implemented)*

Opportunistically copy the volume to an object store (S3 or compatible: R2, B2, MinIO) as bandwidth permits, and play back from the card, the cloud, or both. No on-disk format change.

### Segments are the objects

A closed segment (summary written, §6) is immutable, self-describing (header, `INFO`, records, summary), CRC-checked, and named for good by `(vol_uuid, log, seg_seq)`, since `seg_seq` is never reused. `Ptr` and directory entries carry `seg_seq`, so references between segments resolve without card positions. At 4 MiB it is also a good object size. So mirroring uploads closed segments **verbatim**, one object each:

```
<prefix>/<vol_uuid>/<log>/seg/<seg_seq, 16 hex digits>      segment bytes, unchanged
<prefix>/<vol_uuid>/<log>/idx/<first seg_seq, 16 hex>       index chunk: one entry per segment
<prefix>/<vol_uuid>/superblock                              the superblock block (geometry, log names)
```

- **Index chunks** carry, per segment, the fields a directory record (§7.5) lists plus the summary's RAP table: `seg_seq`, header CRC, `epoch`, `t_first`, `t_last`, `epoch_last`, flags, RAPs. One chunk per `dir_every` segments, written when its last segment is uploaded. A cloud reader builds its index from chunks alone, without listing or opening segment objects.
- **Keys sort by sequence.** Hex, fixed width: a `ListObjectsV2` with `StartAfter` finds the newest uploaded segment of a log.
- **Only closed segments** with a valid summary are uploaded. The head segment stays on the card (see latency below).

### Uploader (`cromo-sync`)

A separate process, one per volume (`cromo-sync@NAME`), next to `cromod` (§5):

- **Read-only on the card.** It is in `cromo-read` and opens the volume like playback (`LogReader` with refresh). It has network access; `cromod` has none. A compromised uploader cannot damage the card.
- **No state on the card.** The bucket is the state: on start, per log, list the newest uploaded `seg_seq` (and index chunk) and continue from there. Uploads are idempotent (same key, same bytes), so a crash mid-upload just repeats the object.
- **Verify before upload:** re-read the segment, check header, summary and record CRCs; a segment that fails is reported and not uploaded (the card is going bad, §10).
- **Bandwidth:** a token-bucket limit (`rate`) plus a share of measured uplink (`share`); pauses or yields while live viewing is active (a signal from the application).
- **Priority.** A typical uplink cannot keep up with full HD, so uploads are ordered by policy:

  | Class (default order) | What | Why |
  |---|---|---|
  | 1 | `audio`, `sub` | small (~1 Mb/s), complete coverage |
  | 2 | meta tracks (§5 `cvmeta`) | tiny, searchable in the cloud |
  | 3 | `main` near events | segments overlapping event windows (from CV metadata or motion, with pre/post roll) |
  | 4 | the rest of `main` | best effort |

  Within a class, oldest first, with a **deadline**: the estimated time until the card's ring reclaims the segment (from the log's fill rate). A segment whose deadline passes before upload is counted in `lost_before_upload`, never silently skipped.
- **Latency** is the time to close a segment: about 5 s for 6 Mb/s HD, 34 s for 1 Mb/s SD, and about 9 minutes for 64 kb/s audio. Optional **tail objects** (`<log>/tail/<seg_seq>-<offset>`) upload committed data of the head segment every `tail_secs` and are deleted once the segment object exists. Live viewing does not depend on this (it is WebRTC or MoQ from the camera).
- **Metrics:** bytes and segments uploaded per log, backlog per class, oldest unuploaded segment age, `lost_before_upload`, upload errors and retries.

```toml
# /etc/cromo/cromo0.toml
[cloud]
url    = "s3://bucket/cameras"   # S3-compatible endpoint, credentials from the environment
rate   = "4M"                    # bits/s cap
share  = 0.8                     # of measured uplink
order  = ["audio", "sub", "meta", "main:events", "main"]
events = { pre = "10s", post = "30s" }
```

### Reading from either place

- **`SegmentSource`** under `LogReader`: `get(log, seq) → segment bytes`. Implementations:
  - `CardSource`: the volume, as today (`seq` → index through the live window or zone table);
  - `ObjectSource`: the bucket, with a local LRU cache of whole segments;
  - `TieredSource`: the card while the segment is in its live window and its header still carries `seq` (checked on read, so a segment reclaimed meanwhile falls through), otherwise the bucket.
- **Index:** a `LogIndex` built from index chunks covers the cloud; the card's covers the recent past. The tiered index is their union by `seg_seq`: cloud entries older than the card's tail, card entries from the tail to the head. Epoch spans (§8) are rebuilt over the union.
- `Playhead` and `AdaptivePlayhead` (§9) work unchanged on any source: they need frames by time, not a device.
- **Where playback runs:**
  - on the camera or LAN: tiered, card first, bucket for history;
  - in the cloud with the camera offline or gone: a service using `ObjectSource`;
  - possibly with no server: the reader compiled to WebAssembly fetching objects through signed URLs (later).

### Retention, integrity, cost

- **Cloud retention** is independent of the card's: lifecycle rules by key prefix per log (e.g. `sub` 90 days, `main` 7 days).
- **Tamper resistance:** with S3 Object Lock (WORM), uploaded footage survives a stolen camera or a compromised uploader key, as long as the key can only `PutObject`. The uploader needs no delete or overwrite permission at all.
- **Encryption (§13):** frames are already sealed to viewers' keys, so the bucket holds no plaintext video or audio; headers, timestamps and index chunks are readable, as an index needs.
- **Cost** (S3 standard, rough): full upload at 7 Mb/s is ~75 GB and ~19k PUTs a day (~$0.10/day in requests; storage dominates); SD + audio only is ~7× less.

### Tests (to write before implementing)

1. Round trip: record on SimDev, upload everything to an in-memory object store, build an `ObjectSource` index: it equals the card's index, and every frame reads back bit-exact.
2. Restart: kill the uploader at random points (mid-object, between object and index chunk); after restart the bucket converges to the same contents, with no duplicate or missing segment.
3. Ring overtakes upload: throttle the uploader below the recording rate; segments reclaimed first are counted in `lost_before_upload`, the priority order holds (SD complete before HD), and no reclaimed segment is uploaded with another lap's content (the `seq` check).
4. Tiered playback across the boundary: a `Playhead` playing from cloud-only history into card-only recent footage yields the same frames as a single source holding both; also with the card removed (bucket only) and with the bucket unreachable (card only).
5. Corruption: a segment with a bad CRC on the card is not uploaded and is reported.

## 17. Streaming over Media over QUIC *(proposed, not implemented)*

Play live and recorded video through MoQ relays, from the camera or the cloud mirror (§16), whichever has the data and is cheaper, with a player able to switch source mid-stream. MoQ Transport is still a draft; this section fixes the mapping (names, IDs, catalog, sources), which has been stable across drafts, not wire details.

### Mapping

| MoQ | CromoFS |
|---|---|
| Namespace | `(camera id, volume NAME)`, e.g. `("cam-7f3a", "cromo0")` |
| Track name | the `cromod` track name (`hd`, `sd`, `audio`, `cvmeta`; §5), resolved to `(log, track_id)` |
| Catalog track | built from `TRACK_INFO` (below) |
| Group | video: `KEY` to the next `KEY`; audio and metadata: one wall-clock second |
| Object | one frame, payload as stored |

**Deterministic IDs.** Both sources must produce the same IDs for the same media, or relays cannot cache across them and a player cannot switch source. Cloud segments are byte-identical copies of the card's, so IDs come from log position:
- **Group ID** = `(seg_seq << 24) | rec_idx` of the group's first frame (its first fragment). `rec_idx < 2^22` even in a 256 MiB segment, and `seg_seq` stays far below 2^38, so it fits MoQ's 62-bit IDs. It increases in write order, survives clock steps (unlike timestamps), and is the same on card and bucket.
- **Group boundaries** are computable from stored data alone: video groups start at `KEY` frames; an audio or metadata group starts at the first frame whose `t_key` is in a new whole second (`t_key / 10^9` changes) or a new epoch.
- **Object ID** = the frame's index within its group, from 0.
- **Subgroups:** one per group for now. `SEEK_P` points could later start subgroups for faster mid-GOP joins.

**Catalog** (one object per configuration change), from `TRACK_INFO`: per track the codec string (e.g. `avc1.64001F`, from the SPS), resolution or sample rate and channels, timebase, `initData` = extradata (avcC/hvcC/AudioSpecificConfig, which WebCodecs takes as `description`), and `altGroup` shared by the video alternates (§9). A config change (`config_changed`) publishes a new catalog version before the group that uses it.

**Objects** use the low-overhead container (LOC): the payload is the stored frame unchanged (length-prefixed NAL units, raw AAC), which WebCodecs decodes directly. Header extensions carry the media timestamp (pts, in µs) and the capture time (`t_key`). Frames sealed under §13 stay sealed; relays route opaque payloads.

### Time and history

MoQ addresses groups, not times. Two more tracks per namespace make time-based access possible:
- **`timeline`**: per group of each track, `(group ID, epoch, t_key of its first frame)`, published as groups are closed. A player maps a wall time to a group ID with it (as the MOQT streaming format's timeline track does), then `FETCH`es from that group.
- **`index`**: one object per closed segment, the same entry as a cloud index chunk (§16): `seg_seq`, epoch, `t_first`, `t_last`, RAPs. The origin uses it to know what the card holds without asking per group.

**Live** is a `SUBSCRIBE` to the latest group: video joins at the newest `KEY`. Latency is the commit interval plus a reader refresh (about 1–1.5 s), since the publisher reads committed data through `Playhead` (live follow). A lower-latency tap from `cromod` (frames forwarded before commit) is possible later without changing IDs, since positions are assigned when frames are serialized, before commit.

### Components

- **`cromo-moq`** on the camera, one per volume: a read-only subscriber of the volume (group `cromo-read`, like `cromo-sync`) and a MoQ publisher. It announces the namespace to a relay, publishes catalog, `timeline`, `index` and every track live, and answers `FETCH` for any group still on the card, or reports it does not exist (reclaimed by the ring, or never recorded: motion-gated HD).
- **`cromo-origin`** in the cloud: the origin relays subscribe to. It holds the tiered index (§16: bucket index chunks plus the camera's `index` track) and serves each requested group from one source:

  | Situation | Source |
  |---|---|
  | live edge, or a segment not yet in the bucket | camera |
  | in the bucket | bucket (no camera uplink, works with the camera offline) |
  | not in the bucket, still on the card (unuploaded HD) | camera, if reachable |
  | nowhere | reported absent; the player falls back to another alternate |

  "Cheaper" is a cost per source and group: availability first, then the camera's uplink budget (shared with live and with `cromo-sync`), cloud egress price (zero on R2), and the viewer's location. A viewer on the camera's LAN subscribes to the camera's own relay endpoint directly and never touches the cloud.
- **Demand-driven upload:** when the origin pulls a group from the camera, it raises that segment's priority in `cromo-sync`, so watched footage reaches the bucket first.
- **Players** pick alternates from the catalog (`altGroup`) by bandwidth and view size, as `AdaptivePlayhead` does locally (§9); absent HD groups fall back to SD. Audio is its own track, aligned by timestamp.

### Tests (to write before implementing)

1. **ID equality:** record on SimDev, mirror to an in-memory bucket; for every track, the (group ID, object ID, payload) sequence from the card equals the bucket's.
2. **Group rules:** video groups start exactly at `KEY` frames; audio and metadata groups at second boundaries and epoch changes; IDs strictly increase across segments, laps, clock steps, zones (§14) and members (§15).
3. **Source switch mid-stream:** a subscriber reading groups alternately from camera and bucket receives the same objects as one reading from a single source.
4. **Live join:** a `SUBSCRIBE` at a random moment starts at the newest `KEY`; objects arrive within commit interval plus refresh.
5. **Absent groups:** motion-gated HD gaps and ring-reclaimed groups are reported absent, never served with another lap's data (the `seq` check of §16).
6. **Timeline:** for random wall times, timeline lookup plus `FETCH` yields the same first frame as `Playhead::seek_time` on the card.
7. **Origin policy:** unit tests of the source choice over availability, uplink budget, egress price and viewer location.

