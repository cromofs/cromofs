# CromoFS Rationale

Why [SPEC.md](SPEC.md) is the way it is: alternatives rejected, bugs found, measurements. Sections follow the spec's numbering. Nothing here is binding.

## 1. Model

- **I1 and reclaim.** A segment counts as reclaimed once the writer has begun overwriting it, even before that overwrite is committed, because a ring destroys its oldest data before the replacement is durable.
- **How the invariants are checked.** `crates/cromo/tests/crash.rs` runs randomized workloads with crashes both between operations and mid-operation (a power cut after N device writes), checks I1–I3, I5 and I6 after every crash, checks the segment index and time lookups against a brute-force scan, and has a deterministic test for stale records resurrected after a resume (R7.5). I7 is checked on a clean run (`host_waf_is_near_one`).

## 2. Volume layout

- **Superblocks take a whole segment each** so every segment stays aligned to `S`.
- **"A0" magics** (0x4130, as in 4130 chromoly steel) make CromoFS structures recognizable in any hex dump. Structures are `#[repr(C)]` with `zerocopy`.

- **`mkfs` zeroes the first 64 KiB and the tail.** Those areas are where foreign partition tables and signatures live; a stale backup GPT could otherwise be "repaired" over SB0.

## 3. Segment format

### 3.4 Fragmentation

- **Why fragment?** Every segment is then written completely and sequentially, so the FTL never sees a partially overwritten AU, which would be internal WAF. The alternative is padding a tail gap of up to a whole keyframe (1–3 MB at 4K).

## 4. Tracks and logs

### Sizing

`retention_i = size_i / rate_i`. To keep log 0 `k`× longer than log 1, set `size_i ∝ rate_i × retention_i`.

| Profile | log 1 (main) | log 0 (sub) | log 2 (audio) | 250 GB split, k = 4 (main / sub / audio) | Retention (main / sub, audio) |
|---|---|---|---|---|---|
| 1080p | 6 Mb/s | 1 Mb/s | 64 kb/s | 58.5% / 39% / 2.5% | ~2.3 d / ~9 d |
| 4K | 16 Mb/s | 1 Mb/s | 64 kb/s | 79% / 19.7% / 1.3% | ~1.1 d / ~4.6 d |

Default `mkfs` logs become `sub:39 main:58 audio:3` (audio slightly over its share, so it outlives SD).

(This table assumes audio in its own log, [proposal 003](docs/proposals/003-audio-log.md).)

**Endurance**: 240 TBW over 3 years ≈ 20 Mb/s average. The 4K profile (about 17 Mb/s) is inside that, with little margin. `mkfs` and the daemon should report the projected lifetime from configured rates.

## 6. Commit and durability

- **Flush on Linux.** `fdatasync()` on the block device becomes REQ_PREFLUSH and then an SD cache flush. Whether target kernels enable the SD cache at all is to be verified ([open questions](docs/open-questions.md)); if they don't, writes are durable on completion and the flush is a no-op, which is also correct.
- **Header barrier.** Without it, a crash could keep some of the new lap's data chunks but lose the new header. The old header and summary would then survive and describe records that were partly overwritten, and readers would trust them (found by the crash tests, as phantom RAPs at the ring tail). Pending writes persist in any order and tear at sector granularity, so the header can't share a write with data. Cost: one flush per segment, about every 0.5–4 s at typical rates, and no extra bytes.
- **Deferred summary.** A valid summary then implies the whole data area was durable before it, so readers can trust a summary without scanning. Written together, a crash could keep the summary but lose a data chunk. The summary is durable one commit later.
- **Power-fail hook (R6.7).** A board with a power-fail interrupt and some hold-up time can save the data appended since the last commit (up to `T`), which a cut would otherwise lose. The call does the least device work that makes it durable: full chunks are already written, so each log has under one chunk left, then one flush. It skips summaries (they would need a second flush, and readers scan a segment without one) and never opens a segment (a header barrier costs another flush). It then refuses writes so that nothing is in flight while the supply collapses: an interrupted program is where a card without full power-loss protection can damage data it already holds. It is optional because nothing relies on it: the crash tests cut power with and without it.

## 7. Mount and recovery

### 7.2 Find the head

- **Why the binary search works.** `CUR(i) ∧ seq(i) ≥ s0` is monotone: segments up to the head were written in the current lap, after segment 0, so their seq ≥ s0; segments after it date from the previous lap or were never written. The verification scan covers abandoned segments that still hold stale headers (R7.10).
- **The end of valid data** is where the last flush ended: everything after it postdates it.
- **Why the chain?** After a resume, the writer may write a record exactly as large as one that was lost. A stale record from before the crash then sits exactly where the next record belongs, with the right `seg_seq`, `rec_idx` and `prev_len`. Only the chain exposes it.
- **Why resume at `end`?** Resuming at `align_up(end, P)` would leave garbage between `end` and the next record, and every later scan would stop there.
- **Why this is safe (I4):** commits always end on `P` boundaries, so that block holds no committed data.

### 7.3 Bad segments

- **Live window.** A header older than `head_seq − n` belongs to a segment whose overwrite was lost in a crash; its remaining content was already reclaimed. Without the rule, reclaimed frames could reappear depending on where the ring walk starts.
- **Skipping is safe** because `seg_seq` is not tied to position; the verification scan tolerates up to K abandoned segments in a row that still carry stale headers.
- **Summaries bound to their header CRC.** Found on the card: after a reformat, the open head segment showed the old volume's summary, because it had the same `seg_seq` at the same position, and its time range was cut short.

### 7.4 Background index build

- **Why span starts are scanned.** `t_first` is only a lower bound on the first record's time: after a crash that lost a segment's first records, the writer resumes inside that segment. A lower bound is harmless for the binary search, since the RAP walk-back corrects it, but span start times must be exact.
Measured on the test card through the macOS reader, a full build probes 59,611 headers in about 20 s (about 3,000 reads/s). In a native SD slot (an ARM camera SoC: SDR104, Linux 5.15 `sdhci`) a random 4 KiB read costs about 0.29 ms wherever it lands. Coalescing summary(i) + header(i+1) into one 8 KiB read saves about 4%, and parallel reads gain nothing, because the host has no command queue. So probing costs about 0.58 ms per segment: 35 s for the 256 GB card and 2.3 min for 1 TB. Only reading fewer blocks helps, which is what directories do (§7.5).

### 7.5 Directories

- **Cost.** 48 B per entry, so a 128-entry record is 6 KiB, one per 512 MiB of 4 MiB segments: about 0.001% added host WAF.
- **Seeding after a restart** takes about 75 ms on the card; without it, segments written before a restart would have to be probed one by one.
- **Benefit.** On the 256 GB card a cold build reads about 470 directories instead of about 60,000 headers and summaries.
- **Why the ring tail is always probed.** When the writer crashed it may have begun overwriting the oldest segments (a torn header, or several when abandoned segments chain up to the limit); directories written earlier can't know that. The very first live segment is also always scanned because it starts a span.
- **Tests.** The crash suite checks directory builds against a full probe on 48-segment logs over several laps, with power cuts and restarts; a deterministic test tears tail headers out of order, and breaking the tail rule makes it fail.

## 8. Time

- **Why epochs.** The wall clock is not monotonic: the RTC can reset, NTP can step, the clock can be set badly. Plain clamping is unsafe, because a single jump to 2099 would pin all later footage there. Lookups return every epoch's match and presentation chooses (a `Playhead` takes the latest unless given an epoch).

## 9. Read path

- **Seek walk-back is short.** Each step is one 4 KiB summary read, and RAPs are dense (≥ 1 per GOP, `SEEK_P` about every 1 s). Header `last_rap`/`last_kf` pointers could make it O(1); not needed yet.
- **Why the library stops at frames.** Browser playback goes through MSE, Media over QUIC or WebRTC; each wants something different (fMP4 segments, per-frame objects, RTP packets), and what they share is frames in decode order with timing and codec configuration.

## 10. Health and failure handling

- **Vendor check.** CMD56 arguments are vendor-specific, so the query goes only to Micron cards unless forced; other vendors can be added.

- **On the test card** (native slot): 0% QLC and 0% SLC after the 24 h soak (about 1 full-card write of 960).
