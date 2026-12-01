# 001: AdaptivePlayhead

Status: **built**: SPEC §9 "AdaptivePlayhead" (R9.12–R9.19); `crates/cromo/src/adaptive.rs`, tests in `crates/cromo/tests/adaptive.rs`. Spec references (SPEC §n) are to [SPEC.md](../../SPEC.md).

Built differently from the text below:

- **`seek_time(&logs, t)` takes no epoch**: epochs are per log, so one number cannot name a span in every alternate. It uses the latest epoch covering `t`.
- **`switched`** marks the first frame returned from the new alternate, lead-in included (the text had it on the first displayed frame in one place and on the RAP in another).
- **The policy type is `AdaptivePolicy`** (`Policy` is the retention policy of pool volumes).
- **The live edge.** At the end of the index a playhead cannot tell an alternate that stopped from one that is merely not written yet. It treats it as stopped only when another alternate is recorded more than `max_gap` past it (R9.17). So the last `max_gap` of a finished recording is played from the alternate that was current.
- **After a policy change, and at the live edge**, the target is looked for at every frame, not once per RAP: otherwise a planned switch waits a RAP interval of the current alternate before it even looks, and a live player never finds the target's next RAP, which is not recorded yet.
- **Sizes are learned late** for an alternate that had recorded nothing when the playhead was made.
- **Tests** check the properties (continuity, preference, where switches happen, lead-in, policy, ring tail, live, epochs, threads) on randomized HD gap patterns, not against a frame-by-frame oracle; the thread test has no concurrent writer, and the live test checks continuity and a bounded up-switch delay rather than equality with a later read.

Still open: the questions at the end (cross-log ordering in the format, `max_gap`, motion-gated recording in the recorder, an alternate-group id for multi-camera volumes).

One camera recorded at several resolutions, played as one track that uses the best resolution available, within a limit the application sets. Each resolution tier is an **alternate**: a `(log, track)` video track, one of a set of alternate tracks of the same content (an `altGroup` in a MoQ catalog). Today that means log 1 (HD) and log 0 (SD). The HD ring is shorter, so older recording exists only in SD. With motion-gated recording (the recorder writes HD only while there is motion; a recorder feature, not yet built), HD also has gaps. An `AdaptivePlayhead` drives one `Playhead` per alternate and switches between them at random-access points. It does not handle audio: audio is recorded once (SPEC §4), so the application plays it with its own `Playhead`, aligned by `t_key`.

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

**Epochs.** Epoch numbers are counted per log (SPEC §8), so they are not comparable across logs. With motion gating, HD may be off while the clock steps back by less than the time it was off: SD starts a new epoch, but HD's next `t_key` is still later than its last, so HD does not. Cross-log matching therefore uses wall time and rank: of the spans covering T, the latest in one log matches the latest in the other, the second-latest matches the second-latest, and so on. If the target has fewer spans covering T than the current log does, the time is ambiguous, and the playhead does not switch there. It stays on the current alternate, or for a forced switch it waits for the next time with an unambiguous match. A cross-log ordering in the format would remove the ambiguity; see SPEC §12.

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

## Open questions

- **Cross-log time ordering**: epochs don't match across logs, so wall time is ambiguous at times one log saw a clock step and another didn't. One fix is a volume-wide commit sequence in each segment header, so a frame's place in the volume's write order is known across logs. This is a format change; is it worth it, or is "don't switch at ambiguous times" enough?
- **`max_gap`**: 2 s is a guess. It must be larger than the longest normal frame interval (low-fps static scenes) and smaller than the shortest motion-gated gap.
- **Motion-gated recording** in `cromo record`: write HD only during motion. Each HD run must start on a keyframe: request an IDR from the encoder, or keep a pre-roll buffer of HD from the last keyframe so the start of the motion isn't lost. How the target encoders report motion and accept keyframe requests is still to find out.
- **Same camera**: `auto` assumes all video tracks on the volume show the same scene. A multi-camera volume would need an alternate-group id (MoQ `altGroup`) in `TRACK_INFO`.
