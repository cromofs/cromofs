# CromoFS Rationale

Why [SPEC.md](SPEC.md) is the way it is: alternatives rejected, bugs found, measurements. Sections follow the spec's numbering. Nothing here is binding.

## 2. Volume layout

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

- **Header barrier.** Without it, a crash could keep some of the new lap's data chunks but lose the new header. The old header and summary would then survive and describe records that were partly overwritten, and readers would trust them (found by the crash tests, as phantom RAPs at the ring tail). Pending writes persist in any order and tear at sector granularity, so the header can't share a write with data. Cost: one flush per segment, about every 0.5–4 s at typical rates, and no extra bytes.
- **Deferred summary.** A valid summary then implies the whole data area was durable before it, so readers can trust a summary without scanning. Written together, a crash could keep the summary but lose a data chunk. The summary is durable one commit later.

## 7. Mount and recovery

### 7.2 Find the head

- **Why the chain?** After a resume, the writer may write a record exactly as large as one that was lost. A stale record from before the crash then sits exactly where the next record belongs, with the right `seg_seq`, `rec_idx` and `prev_len`. Only the chain exposes it.
- **Why resume at `end`?** Resuming at `align_up(end, P)` would leave garbage between `end` and the next record, and every later scan would stop there.
- **Why this is safe (I4):** commits always end on `P` boundaries, so that block holds no committed data.

### 7.3 Bad segments

- **Summaries bound to their header CRC.** Found on the card: after a reformat, the open head segment showed the old volume's summary, because it had the same `seg_seq` at the same position, and its time range was cut short.

### 7.4 Background index build

Measured on the test card through the macOS reader, a full build probes 59,611 headers in about 20 s (about 3,000 reads/s). In a native SD slot (an ARM camera SoC: SDR104, Linux 5.15 `sdhci`) a random 4 KiB read costs about 0.29 ms wherever it lands. Coalescing summary(i) + header(i+1) into one 8 KiB read saves about 4%, and parallel reads gain nothing, because the host has no command queue. So probing costs about 0.58 ms per segment: 35 s for the 256 GB card and 2.3 min for 1 TB. Only reading fewer blocks helps, which is what directories do (§7.5).

## 10. Health and failure handling

- **On the test card** (native slot): 0% QLC and 0% SLC after the 24 h soak (about 1 full-card write of 960).
