# CromoFS Rationale

Why [SPEC.md](SPEC.md) is the way it is: alternatives rejected, bugs found, measurements. Sections follow the spec's numbering. Nothing here is binding.

## 1. Model

- **I1 and reclaim.** A segment counts as reclaimed once the writer has begun overwriting it, even before that overwrite is committed, because a ring destroys its oldest data before the replacement is durable.
- **How the invariants are checked.** `crates/cromo/tests/crash.rs` runs randomized workloads with crashes both between operations and mid-operation (a power cut after N device writes), checks I1–I3, I5 and I6 after every crash, checks the segment index and time lookups against a brute-force scan, and has a deterministic test for stale records resurrected after a resume (R7.5). I7 is checked on a clean run (`host_waf_is_near_one`).

## 2. Volume layout

- **Superblocks take a whole segment each** so every segment stays aligned to `S`.
- **"A0" magics** (0x4130, as in 4130 chromoly steel) make CromoFS structures recognizable in any hex dump. Structures are `#[repr(C)]` with `zerocopy`.

- **`mkfs` zeroes the first 64 KiB and the tail.** Those areas are where foreign partition tables and signatures live; a stale backup GPT could otherwise be "repaired" over SB0.

- **Superblock copies (R3.16).** The header block is written anyway, so a copy of the superblock in it costs nothing, and it removes the one single point of failure in the layout: both superblocks gone with every segment intact. Mount ignores the copies so that a stale one can never change what a healthy volume mounts as; only the explicit repair reads them, and it accepts a copy only where the header's own position agrees with the copy's layout, which is what tells a reformatted card's new headers from its old ones.

## 3. Segment format

### 3.4 Fragmentation

- **Why fragment?** Every segment is then written completely and sequentially, so the FTL never sees a partially overwritten AU, which would be internal WAF. The alternative is padding a tail gap of up to a whole keyframe (1–3 MB at 4K).

### Multi-card volumes

- **Why strap cards at all.** Two cards double retention and write bandwidth for the price of a slot, and separate volumes cannot share retention: HD on one card and SD on the other wastes whichever fills last.
- **Why zones, not striping.** Segment `i` on card `i mod N` would punch a hole every `N` segments into every log when a card dies. With whole zones on one card, a lost card costs each log the time ranges of its zones there and nothing else.
- **Why a composite device.** A global segment index already names a member and an offset, so the only code that must know about members is the address mapping and the allocator. Everything else, including crash recovery, is the single-card code and its tests.
- **Why every member carries the whole member table.** Any one card must be enough to say what the volume is and which cards are missing, including in a reader that has only that card.
- **Why a missing member is a range of bad segments.** The format already survives unreadable segments (§7.3); a pulled card is many of them at once. No new reader rule is needed, and a card that returns is simply readable again.
- **Why a writer jumps its sequence numbers after a degraded mount (R7.29).** Liveness is decided by `seg_seq` alone (R7.25). If the log's newest zones are on the absent card and the writer resumed from the newest it can see, it would reuse numbers that card holds, and on its return two zones would claim the same place in the log. The jump makes everything written without the card sort after everything on it.
- **Why hints and a time floor, both.** The hints are exact knowledge but can be stale when the only active log lives wholly on the card that then disappears. The clock is independent of what any header knows but may not be set. Each covers the other's gap.
- **Why one worn-out card does not make the volume read-only.** Its zones are still good footage, and the other cards still record. Only the last writable member takes the volume read-only.

## 4. Tracks and logs

### Sizing

`retention_i = size_i / rate_i`. To keep log 0 `k`× longer than log 1, set `size_i ∝ rate_i × retention_i`.

| Profile | log 1 (main) | log 0 (sub) | log 2 (audio) | 250 GB split, k = 4 (main / sub / audio) | Retention (main / sub, audio) |
|---|---|---|---|---|---|
| 1080p | 6 Mb/s | 1 Mb/s | 64 kb/s | 58.5% / 39% / 2.5% | ~2.3 d / ~9 d |
| 4K | 16 Mb/s | 1 Mb/s | 64 kb/s | 79% / 19.7% / 1.3% | ~1.1 d / ~4.6 d |

Default `mkfs` logs are `sub:39 main:58 audio:3` (audio slightly over its share, so it outlives SD).

- **Why audio has its own log.** Independent retention (not a side effect of the SD tier's share), independent policy (audio is legally sensitive: its log can be left out at `mkfs`, kept shorter, wiped or keyed separately), audio without video and the reverse, and every video tier is then just an alternate. The cost was padding, which lagging commits remove (§6), and a third open allocation unit, whose effect on the card's internal WAF is still to be measured ([open questions](docs/open-questions.md)).

**Endurance**: 240 TBW over 3 years ≈ 20 Mb/s average. The 4K profile (about 17 Mb/s) is inside that, with little margin. `mkfs` and the daemon should report the projected lifetime from configured rates.

### Pooled zones

- **Why zones and not finer.** A zone is the unit that changes hands, so its size sets three costs: the stale part of each log's newest zone (half a zone on average), how much a best-effort log loses at once, and how far a guaranteed log overshoots (up to two zones). At 1 GiB on the 256 GB card that is under 1% stale, about 24 min of 6 Mb/s HD per handover and up to about 8 h of extra SD at 576 kb/s. Fifty 5 GB partitions would be the same design with 2–4% stale and 1.9 h of HD lost per step; the only gain is a mount 55 ms shorter.
- **Why no allocation map.** Every header already names its log. Ownership read from the zone's first header needs no mutable metadata (R1.2), and changing owner is one header write made durable by the barrier that exists anyway.
- **Why a zone is entered only at its first segment (R4.5).** If the first segment's write fails and the writer went on at the second, the previous owner's header could remain in the first, and mount would give the zone back to them. Giving the zone up keeps "first valid header = owner" true without a second mechanism. The zone is then left alone until restart because a failing write can block for seconds, and a free zone would otherwise be tried again at every allocation.
- **Why recorded duration (R8.5).** A guarantee measured by the wall clock fails at the first clock jump: one step to 2099 would make every zone look expired and hand the guaranteed footage to HD. Counting the steps between frames, capped at 2 s, also means that a camera off for three days still holds 30 days of footage, not 27.
- **Why "per unit of weight" by retained time.** Best-effort logs then converge to retention in proportion to their weights whatever their bitrates, which is what a user asks for ("keep HD and the wide camera equally long").
- **Why `min_zones`.** Without it a guaranteed log with too large a `T` would take a best-effort log down to nothing. With it the guaranteed log reports a shortfall instead, and the best-effort log keeps at least one full zone behind the one it writes.
- **Sizing: 30 days of SD on the test card.**

  | SD video + AAC | 30 days takes | HD (6 Mb/s) gets | HD retention |
  |---|---|---|---|
  | 1.06 Mb/s (the default sub profile) | 343 GB | doesn't fit | — |
  | 576 kb/s (512 + 64) | 187 GB | ≈ 61 GB | ≈ 23 h |
  | 758 kb/s | 246 GB | `min_zones` only | ≈ 45 min |

  SD plus audio must average under about 750 kb/s for the guarantee to hold, and about 600 kb/s for HD to keep most of a day. VBR is safe in either direction: a busy week takes zones from HD, a quiet one gives them back.
- **Tests.** The crash suite runs its random workload on pool volumes with the load shifting between a guaranteed and a best-effort log, checks I8 and I9 after every crash, and compares the zone table and binary search with a scan of every header. `tests/pool.rs` has the deterministic cases (handover lost, torn and durable; a failed first segment; a stale header of an earlier tenancy; clock jumps), and the allocator has property tests over random zone tables and rate traces. The checks were tried against deliberately broken code (an expiry test that fires early, `min_zones` ignored, a zone entered at its second segment, a held summary not dropped, the zone base rule not applied) and fail as they should.

## 6. Commit and durability

- **Flush on Linux.** `fdatasync()` on the block device becomes REQ_PREFLUSH and then an SD cache flush. Whether target kernels enable the SD cache at all is to be verified ([open questions](docs/open-questions.md)); if they don't, writes are durable on completion and the flush is a no-op, which is also correct.
- **Header barrier.** Without it, a crash could keep some of the new lap's data chunks but lose the new header. The old header and summary would then survive and describe records that were partly overwritten, and readers would trust them (found by the crash tests, as phantom RAPs at the ring tail). Pending writes persist in any order and tear at sector granularity, so the header can't share a write with data. Cost: one flush per segment, about every 0.5–4 s at typical rates, and no extra bytes.
- **Deferred summary.** A valid summary then implies the whole data area was durable before it, so readers can trust a summary without scanning. Written together, a crash could keep the summary but lose a data chunk. The summary is durable one commit later.
- **Lagging commits (R6.8).** Padding every commit costs too much on a log whose rate is near `P/T`: audio at about 11 KiB/s on disk padded about 1 KiB a second in the test, and nothing with lagging commits. The age test uses the newest frame's wall time because the writer has no clock of its own; a recorder with no frames arriving has nothing to commit either, and `sync`, `close` and `power_fail` pad regardless.
- **Power-fail hook (R6.7).** A board with a power-fail interrupt and some hold-up time can save the data appended since the last commit (up to `T`), which a cut would otherwise lose. The call does the least device work that makes it durable: full chunks are already written, so each log has under one chunk left, then one flush. It skips summaries (they would need a second flush, and readers scan a segment without one) and never opens a segment (a header barrier costs another flush). It then refuses writes so that nothing is in flight while the supply collapses: an interrupted program is where a card without full power-loss protection can damage data it already holds. It is optional because nothing relies on it: the crash tests cut power with and without it.

## 7. Mount and recovery

### 7.2 Find the head

- **Why the binary search works.** `CUR(i) ∧ seq(i) ≥ s0` is monotone: segments up to the head were written in the current lap, after segment 0, so their seq ≥ s0; segments after it date from the previous lap or were never written. The verification scan covers abandoned segments that still hold stale headers (R7.10). It reads `K + 1` headers because the writer may abandon `K` segments in a row: the head is then the `K + 1`th. The search for `s0` is bounded the same way, so mounting a never-written log costs `K + 1` reads, not one per segment.
- **The end of valid data** is where the last flush ended: everything after it postdates it.
- **Why the chain?** After a resume, the writer may write a record exactly as large as one that was lost. A stale record from before the crash then sits exactly where the next record belongs, with the right `seg_seq`, `rec_idx` and `prev_len`. Only the chain exposes it.
- **Why resume at the next block (R7.6)?** Until lagging commits, every commit ended on a `P` boundary, so the block holding the end of valid data was never durable, and the writer resumed at the end itself and wrote that block again. A lagging commit writes whole blocks whose last one holds the start of a record still in RAM; after a crash that block is durable, holds committed records and the torn one, and must not be rewritten (I4; an interrupted rewrite is also where a card can lose what it held). So the writer starts at the next boundary and the scan steps over the torn gap (R7.5). The record after the gap chains to the last valid one, so a stale record there is rejected like any other. Found by the trace test, which replays every write against I4. Cost: under one block per crash.
- **A full segment** whose data area ends in a zero-filled gap (R3.8) gets only its summary (R7.8).

### 7.3 Bad segments

- **Live window.** A header older than `head_seq − n` belongs to a segment whose overwrite was lost in a crash; its remaining content was already reclaimed. Without the rule, reclaimed frames could reappear depending on where the ring walk starts.
- **The zone base rule (R7.25)** is the live window's counterpart in a pool, where a log has no fixed `n`. It is stricter: every live segment's seq follows from its zone's base, so a stale header never needs an age test.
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
- **Why switches wait for the target's RAP (R9.14).** Switching at once needs lead-in frames from the target, and a burst of them is the opposite of what a switch down for bandwidth wants; waiting costs at most one RAP interval (about 1 s with `SEEK_P`). Only a forced switch pays for lead-in, because there the alternative is a hole in the picture.
- **Why the library stops at frames.** Browser playback goes through MSE, Media over QUIC or WebRTC; each wants something different (fMP4 segments, per-frame objects, RTP packets), and what they share is frames in decode order with timing and codec configuration.

## 10. Health and failure handling

- **Vendor check.** CMD56 arguments are vendor-specific, so the query goes only to Micron cards unless forced; other vendors can be added.

- **On the test card** (native slot): 0% QLC and 0% SLC after the 24 h soak (about 1 full-card write of 960).

## 11. Recorder daemon

- **Why a daemon and a socket, not a library in the encoder.** One process must own the card: the write discipline (I4, I5) and the single head per log cannot be shared by processes that each link the library. A socket also lets a publisher be written in any language and crash without taking the recording with it.
- **Why one message per frame, no TS.** The format stores frames; a container in between would have to be parsed and its timestamps unwrapped (the test recorder does this for MPEG-TS), and every publisher already has frames.
- **Why `SOCK_SEQPACKET`, and why the header still carries a length.** The kernel keeps message boundaries, so a publisher that dies mid-`send` cannot leave half a message that the next bytes would be read against. macOS has no `SOCK_SEQPACKET` for Unix sockets; the length lets the same bytes run over a stream socket there, where a message cut by a closing connection is dropped.
- **Why large frames travel in a file descriptor.** A 4K keyframe is megabytes; a `SOCK_SEQPACKET` message is limited by the socket buffer (about 200 KiB by default on Linux). The daemon reads the descriptor with `pread`, never maps it, so a publisher that truncates it causes an error, not a fault.
- **Why access is per track, by peer credentials.** The kernel reports the peer's uid and gid; nothing in a message is trusted. A CV process that may write metadata must not be able to replace the video.
- **Why the daemon never formats and checks `vol_uuid`.** A swapped or foreign card in the slot must not be overwritten by a service that starts at boot.
- **Why backpressure instead of dropping.** A dropped frame breaks every later frame of its GOP, and only the encoder can choose what to give up (skip a frame, lower a tier). Blocking tells it, and costs the daemon nothing.
- **Why merge by "every open track has a frame waiting".** The fixed 1.5 s hold of the test recorder delays every frame by 1.5 s and loses that much on a power cut. A track's frames arrive in order, so once every open track of a log has one waiting, the oldest of them cannot be overtaken. The timeout remains for a track that is open and silent.
- **Why replies are sent without waiting.** One writer thread serves every publisher; a publisher that stops reading must not be able to stall it. Replies are small and rare, so a full socket buffer means a broken peer.

## 12. Cloud mirror

- **Why segments are the objects.** A closed segment already has everything an object needs: it never changes, it checks itself, and `(vol_uuid, log, seg_seq)` names it for good. Uploading it verbatim needs no second format, and what plays from the card plays from the bucket.
- **Why the uploader is a separate, read-only process.** It has network access and credentials; the recorder has neither. A compromised uploader cannot damage the card, and one that only may `PutObject` cannot delete footage either.
- **Why the bucket is the uploader's state.** State on the card would be one more thing to keep crash-consistent, written by a process that should not write there. Keys that always get the same bytes make every upload repeatable.
- **Why verify before upload.** The bucket outlives the card. A segment the card has damaged, or one read while the writer was reusing it, must not be stored as footage.
- **Why count what is lost.** A typical uplink cannot carry full HD, so losing `main` segments is normal operation. A count says how much; a silent skip would look like complete coverage.
- **Why reading is a virtual device.** The readers, the index, the playheads and their tests are written against a volume. Laying the mirrored segments out as one, with a header's position no longer checked, reuses all of it; a second reader for buckets would have to be kept equal to the first by hand.
- **Why the card is asked first and checked after.** The card is local and holds the newest footage, including the open segment the bucket never has. The writer replaces a segment's header before its data (R6.4), so a header that still carries the sequence number after the data was read proves the data is that segment's.

## 13. Media over QUIC mapping

- **Why IDs come from log position.** Two sources must give the same IDs for the same media, or relays cannot cache across them and a player cannot switch between camera and cloud mid-stream. Mirrored segments are byte-identical, so `(seg_seq, rec_idx)` is the same in both, increases in write order, and survives clock steps, which timestamps do not.
- **Why a group start must be visible in the data.** The card's oldest segment and the bucket's begin at different frames. A rule that made "the first frame I can see" a group start would give the same audio second two IDs.
- **Why a second for audio and metadata.** They have no keyframes; a second is short enough to join quickly and long enough that group overhead does not dominate a 64 kb/s track.
- **Why the mapping without the wire.** The mapping has been stable across MoQ Transport drafts; message formats have not. Fixing names, IDs and the catalog lets the storage side be tested now (card and bucket agree) and leaves the transport to a library when one is chosen.
- **Why the bucket is the default source.** It costs the camera's uplink nothing, which live viewing and the uploader also need, and it works with the camera offline. The camera serves what only it has, and viewers on its own network.

