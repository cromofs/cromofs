# 005: Pooled zones (guaranteed retention)

Status: **proposed (v2)**. Spec references (SPEC §n) are to [SPEC.md](../../SPEC.md).

Not implemented. In v1 every log owns a fixed range of segments, so it keeps a fixed number of bytes, and its retention in time floats with the bitrate (SPEC §4). The pool lets a log keep a **guaranteed duration** instead, with the rest of the card going to **best-effort** logs. The typical use is 30 days of SD video and audio, with HD kept for as long as the remaining space allows.

#### Model

- **Zones.** The data area (between SB0 and SB1) is cut into zones of `zone_segs` segments (default 1 GiB: 256 × 4 MiB, so 233 zones on the test card). A zone belongs to one log at a time.
- **A log's zones are its ring.** A log writes a zone front to back and then moves to another zone, chosen by the allocator below. Within a zone everything stays as in v1: sequential whole segments, header barrier, deferred summaries, fragmentation. WAF is unchanged.
- **Ownership is self-describing.** Every segment header already carries `log_id`. A zone's owner is the log in its first valid header, and there is no allocation map. Changing a zone's owner is the new owner opening the zone's first segment, which the header barrier makes durable (SPEC §6).
- **Policies** (per log):
  - `guaranteed(T)`: keep at least the newest `T` of recorded footage.
  - `best_effort(weight, min_zones)`: keep whatever space is left. Default `min_zones = 2`, so a best-effort log always keeps at least one full zone.

#### Retention is recorded duration, not calendar time

A guarantee measured by the wall clock would fail at the first clock jump: one step to 2099 would make every zone look expired and hand the guaranteed footage to HD. So `T` counts **recorded** time.

- Each segment header gains `rec_cum_ns`: the log's total recorded duration at the segment's start. The writer accumulates it from the gaps between consecutive `t_key`s, capping each gap at 2 s and counting 0 across a clock step or `CLOCK_DISCONT` (SPEC §8). It never decreases, and after a resume it is rebuilt from the head segment's header and records.
- A zone of a guaranteed log is **expired** when the recorded time after it is at least `T`:
  `rec_cum(now) − rec_cum_start(next zone of the log) ≥ T`.
  Everything in an expired zone is older than the newest `T` of footage.
- If the camera is off for three days, SD still holds 30 days of footage, not 27. With continuous recording, recorded time and calendar time are the same.

#### Allocator

When a log fills its zone, it takes the first zone it finds in this order:

1. a **free** zone (never written since `mkfs`, or entirely bad);
2. an **expired** zone of a guaranteed log (that log's oldest);
3. the oldest zone of the best-effort log with the most retained recording per unit of `weight`, if that log owns more than `min_zones`;
4. otherwise, **shortfall**: the requesting log's own oldest zone. For a guaranteed log this breaks its guarantee, so the writer emits `retention_shortfall` and counts it.

A log never gives up its head zone. A guaranteed log never takes another guaranteed log's unexpired zone. A guaranteed log reuses its own oldest zone through rule 2 once that zone expires, so in steady state it stays at `T` plus at most two zones (the partly expired oldest zone and the partly written head zone). All other space flows to best-effort logs. If the SD bitrate drops, HD grows. If SD's bitrate rises, SD takes zones from HD's tail, one zone at a time.

The allocator is a pure function of the zone table, the policies and `rec_cum`. It is unit-tested on its own and needs no persistent state: after a crash the writer recomputes it.

#### Sizing: 30 days of SD on the test card

| SD video + AAC | 30 days takes | HD (6 Mb/s) gets | HD retention |
|---|---|---|---|
| 1.06 Mb/s (SPEC §4 default) | 343 GB | doesn't fit | — |
| 576 kb/s (512 + 64) | 187 GB | ≈ 61 GB | ≈ 23 h |
| 758 kb/s | 246 GB | `min_zones` only | ≈ 45 min |

Things to note:
- The default sub profile doesn't fit 30 days on a 250 GB card. SD plus audio must average under about 750 kb/s, and in practice about 600 kb/s so that HD keeps most of a day.
- VBR is safe in either direction: a busy week takes zones from HD, and a quiet one gives them back.
- `mkfs` and the recorder should report the guaranteed log's projected footprint and HD's projected retention from the measured rates.

#### Format changes

- **Superblock:** a new `incompat` bit, `POOL`, so v1 readers refuse the volume, and `zone_segs u32` at offset 576. In a pool volume, `logs[].first_seg` and `nsegs` are 0.
- **Segment header:**
  - `seg_idx` is the segment's index in the volume's data area, not within the log, and `Ptr.seg_idx` means the same;
  - at offset 832: `rec_cum_ns u64`;
  - at offset 840, 16 bytes: the log's policy at the time of writing (`class u8`, `rsvd u8`, `min_zones u16`, `weight u32`, `retain_ns u64`).

  The policy is recorder configuration (`retain` in the `cromod` config, [proposal 004](004-cromod.md)), so changing it needs no `mkfs`. It is stored in every header so that a restarted writer without configuration keeps the last policy, and so that tools can report it.
- **Zone base.** In a zone that log L entered with `seg_seq = b`, the segment at offset `k` is live for L only if it is `CUR` for L with `seg_seq == b + k`. This replaces the v1 live window `(head_seq − n, head_seq]` (SPEC §7.3), which assumed a fixed `n`. It is stricter: every live segment's seq follows from its zone's base. The writer advances offset and seq together, as now, including on abandonment.

#### Mount and recovery

1. **Zone table.** Probe the first header of every zone, re-probing forward up to K segments on `NONE`/`ERR`, as for bad segments (SPEC §7.3). Each probe gives the owner and the base `b = seg_seq − k`. That's 233 probes on the test card, about 70 ms in a native slot.
2. **Per log:** sort its zones by base; the newest is the head zone. Inside it, find the head with the v1 binary search and verification scan (SPEC §7.2 steps 2–5), with `P(i) := CUR_L(i) ∧ seq(i) == b + k`.
3. **Allocator state:** each zone's `rec_cum_start` is in the header already read in step 1, so recording can resume after step 2.
4. **Index build** (SPEC §7.4) walks each log's zones in base order. Directories (SPEC §7.5) already list `seg_idx` explicitly, so they work unchanged; only the seq-to-index mapping goes through the zone table instead of arithmetic.

**Reclaim is per zone.** Once a new owner has opened a zone's first segment, the whole zone counts as reclaimed for its previous owner (I1), and readers drop it at the next refresh. A best-effort log therefore loses one zone at a time (about 23 minutes of HD at 6 Mb/s per 1 GiB zone). A crash before the new owner's header is durable leaves the zone with its previous owner, possibly minus its first segment if the header write tore. Either way, every live segment belongs to exactly one log.

#### Invariants and tests

- **I8 (guarantee).** A guaranteed log always retains at least `min(T, everything it recorded)` of recorded footage, unless `retention_shortfall` was reported.
- **I9 (ownership).** Every live segment has exactly one owner, and all live segments in a zone share that owner and base.
- Crash suite ([implementation](../implementation.md)): random per-log rates, including idle periods, SD bursts that force zone stealing, and clock steps both ways; power cuts in the middle of a zone handover. Check I1–I3 and I5–I9 after every crash, and check index builds from directories against a full probe.
- Allocator property tests: on random zone tables and rate traces, the victim never violates I8 when a non-shortfall choice exists.

#### Not covered

- **Maximum retention** (privacy rules such as "delete after 30 days"). The pool reclaims expired zones only when space is needed, so old footage can outlive `T`. Enforcing a maximum would need an active discard of expired zones and a calendar-time policy, which brings back the clock problem above.
- **Migrating v1 volumes.** A pool volume is a `mkfs`-time choice.
