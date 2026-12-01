# 003: Audio in its own log; lagging commits

Status: **built**: SPEC R2.5, R4.1 (layout), R6.8, R6.9 (lagging commits), R7.5, R7.6 (recovery). Spec references (SPEC §n) are to [SPEC.md](../../SPEC.md).

Built differently from the text below:

- **Recovery had to change.** A lagging commit leaves a durable block that holds the start of a record still in RAM. The old resume rule (R7.6: rewrite the block holding the end of valid data) would have rewritten committed data after a crash. The writer now resumes at the next block boundary and scans step over the torn gap (R7.5).
- **`commit` no longer means "everything is durable"** when `max_lag` > 0: each log has a durable mark (R6.9), and `sync` pads everything.
- **The age of a tail** is measured against the wall time of the newest frame appended to any log, since the writer has no clock.

Still open: the open-AU measurement below.

## Layout

Default configuration (replaces SPEC §2):

- **log 0** `sub`: low-res video, the longest video retention
- **log 1** `main`: main video
- **log 2** `audio`: audio only, sized to outlive every video tier (SPEC §4)

Default `mkfs` logs: `sub:39 main:58 audio:3` (sizing: [RATIONALE §4](../../RATIONALE.md#4-tracks-and-logs)).

## Why

Audio is recorded **once**, in **its own log**, not alongside a video tier. Reasons:
  1. **Independent retention**: audio is sized for its own duration, not as a side effect of the SD tier's share; the SD tier can be resized, gated or dropped without touching audio.
  2. **Independent policy**: audio is legally sensitive (consent laws in many jurisdictions). Its own log can be left out at `mkfs`, given a shorter retention, wiped, or (v2, [proposal 009](009-encryption.md)) keyed separately, without touching video.
  3. **Audio without video**: recording can continue while video is off (privacy zones, a covered lens), and vice versa.
  4. **Symmetry**: every video tier is just an alternate (SPEC §9); none carries extra tracks.

  The two costs that kept it in log 0 in v1, and how they are handled:
  - **Padding**: committing a 64 kb/s log every second pads about 2 KiB per 8 KiB of audio (≈1.25× WAF on that log). A low-rate log therefore **commits only whole blocks** (SPEC §6, lagging commits): no padding in steady state, at the cost of up to `P/R` (0.5 s at 64 kb/s) more audio lost on a power cut than video.
  - **Open AUs**: three logs keep three AUs open (plus briefly a closed one's summary block). Whether the card's FTL tracks that many without internal WAF must be measured on the test card ([open questions](../open-questions.md)).

## Lagging commits (SPEC §6)

Padding every commit costs too much on a log whose rate is near `P/T` (audio at 64 kb/s writes 8 KiB/s, so a 4 KiB pad is a large fraction). At each commit such a log writes only its **whole** buffered blocks and keeps the partial tail in RAM, unless the tail's oldest record is older than `max_lag` (default 2 s), in which case it pads as usual. Steady-state audio then never pads; a sparse log (metadata) pads at most every `max_lag`. The flush is still shared, `durable_upto` simply advances less for that log, and a power cut loses at most `max(T, P/R)` of it. Applied to every log automatically (a high-rate log always has its tail younger than `max_lag`, so nothing changes for video). I7 becomes `1 + (P/2)/(R·max(T, min(max_lag, P/R)))`.

## Open questions

- **Open AUs with a separate audio log** (SPEC §4): three logs means three open AUs. Measure on the test card whether its FTL keeps internal WAF near 1 with three interleaved sequential tracks (soak with `sub`, `main`, `audio` and compare the card's wear counter per TB written against the two-log soak).
