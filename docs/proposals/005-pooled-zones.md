# 005: Pooled zones (guaranteed retention)

Status: **built**. It is specified in [SPEC.md](../../SPEC.md): §4 "Pooled zones" (R4.3–R4.7), the pool superblock (R2.11, R2.12), the header fields (R3.15), mount (§7.6, R7.23–R7.25), recorded duration (R8.5, R8.6) and invariants I8 and I9. Why: [RATIONALE](../../RATIONALE.md) §4. This file is kept because other proposals refer to it.

What was built differently from the proposal as written:

- **A zone is entered only at its first segment.** The proposal let a writer whose first segment failed carry on at the second. A stale header of the previous owner would then stay at the zone's start and the zone would be read as still theirs. The writer now gives the zone up and takes another (R4.5).
- **A zone that failed is not retried until the recorder restarts**, since a failing write can stall for seconds.
- **A log that owns no zone** (a new log on a full card) takes the oldest zone of the log owning the most, which the proposal did not cover (R4.6).
- **`rec_cum_ns` and the policy are in every header**, in fixed volumes too (R3.15).
- **Summaries held for a zone are dropped when the zone is handed over** (R4.5).

Still not covered, as in the proposal: a maximum retention (delete after `T`), and migrating a fixed volume to a pool volume (it is a `mkfs`-time choice).
