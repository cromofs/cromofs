# 007: Cloud mirror

Status: **proposed**. Spec references (SPEC §n) are to [SPEC.md](../../SPEC.md).

Opportunistically copy the volume to an object store (S3 or compatible: R2, B2, MinIO) as bandwidth permits, and play back from the card, the cloud, or both. No on-disk format change.

#### Segments are the objects

A closed segment (summary written, SPEC §6) is immutable, self-describing (header, `INFO`, records, summary), CRC-checked, and named for good by `(vol_uuid, log, seg_seq)`, since `seg_seq` is never reused. `Ptr` and directory entries carry `seg_seq`, so references between segments resolve without card positions. At 4 MiB it is also a good object size. So mirroring uploads closed segments **verbatim**, one object each:

```
<prefix>/<vol_uuid>/<log>/seg/<seg_seq, 16 hex digits>      segment bytes, unchanged
<prefix>/<vol_uuid>/<log>/idx/<first seg_seq, 16 hex>       index chunk: one entry per segment
<prefix>/<vol_uuid>/superblock                              the superblock block (geometry, log names)
```

- **Index chunks** carry, per segment, the fields a directory record (SPEC §7.5) lists plus the summary's RAP table: `seg_seq`, header CRC, `epoch`, `t_first`, `t_last`, `epoch_last`, flags, RAPs. One chunk per `dir_every` segments, written when its last segment is uploaded. A cloud reader builds its index from chunks alone, without listing or opening segment objects.
- **Keys sort by sequence.** Hex, fixed width: a `ListObjectsV2` with `StartAfter` finds the newest uploaded segment of a log.
- **Only closed segments** with a valid summary are uploaded. The head segment stays on the card (see latency below).

#### Uploader (`cromo-sync`)

A separate process, one per volume (`cromo-sync@NAME`), next to `cromod` ([proposal 004](004-cromod.md)):

- **Read-only on the card.** It is in `cromo-read` and opens the volume like playback (`LogReader` with refresh). It has network access; `cromod` has none. A compromised uploader cannot damage the card.
- **No state on the card.** The bucket is the state: on start, per log, list the newest uploaded `seg_seq` (and index chunk) and continue from there. Uploads are idempotent (same key, same bytes), so a crash mid-upload just repeats the object.
- **Verify before upload:** re-read the segment, check header, summary and record CRCs; a segment that fails is reported and not uploaded (the card is going bad, SPEC §10).
- **Bandwidth:** a token-bucket limit (`rate`) plus a share of measured uplink (`share`); pauses or yields while live viewing is active (a signal from the application).
- **Priority.** A typical uplink cannot keep up with full HD, so uploads are ordered by policy:

  | Class (default order) | What | Why |
  |---|---|---|
  | 1 | `audio`, `sub` | small (~1 Mb/s), complete coverage |
  | 2 | meta tracks (SPEC §5 `cvmeta`) | tiny, searchable in the cloud |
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

#### Reading from either place

- **`SegmentSource`** under `LogReader`: `get(log, seq) → segment bytes`. Implementations:
  - `CardSource`: the volume, as today (`seq` → index through the live window or zone table);
  - `ObjectSource`: the bucket, with a local LRU cache of whole segments;
  - `TieredSource`: the card while the segment is in its live window and its header still carries `seq` (checked on read, so a segment reclaimed meanwhile falls through), otherwise the bucket.
- **Index:** a `LogIndex` built from index chunks covers the cloud; the card's covers the recent past. The tiered index is their union by `seg_seq`: cloud entries older than the card's tail, card entries from the tail to the head. Epoch spans (SPEC §8) are rebuilt over the union.
- `Playhead` (SPEC §9) and `AdaptivePlayhead` ([proposal 001](001-adaptive-playhead.md)) work unchanged on any source: they need frames by time, not a device.
- **Where playback runs:**
  - on the camera or LAN: tiered, card first, bucket for history;
  - in the cloud with the camera offline or gone: a service using `ObjectSource`;
  - possibly with no server: the reader compiled to WebAssembly fetching objects through signed URLs (later).

#### Retention, integrity, cost

- **Cloud retention** is independent of the card's: lifecycle rules by key prefix per log (e.g. `sub` 90 days, `main` 7 days).
- **Tamper resistance:** with S3 Object Lock (WORM), uploaded footage survives a stolen camera or a compromised uploader key, as long as the key can only `PutObject`. The uploader needs no delete or overwrite permission at all.
- **Encryption ([proposal 009](009-encryption.md)):** frames are already sealed to viewers' keys, so the bucket holds no plaintext video or audio; headers, timestamps and index chunks are readable, as an index needs.
- **Cost** (S3 standard, rough): full upload at 7 Mb/s is ~75 GB and ~19k PUTs a day (~$0.10/day in requests; storage dominates); SD + audio only is ~7× less.

#### Tests (to write before implementing)

1. Round trip: record on SimDev, upload everything to an in-memory object store, build an `ObjectSource` index: it equals the card's index, and every frame reads back bit-exact.
2. Restart: kill the uploader at random points (mid-object, between object and index chunk); after restart the bucket converges to the same contents, with no duplicate or missing segment.
3. Ring overtakes upload: throttle the uploader below the recording rate; segments reclaimed first are counted in `lost_before_upload`, the priority order holds (SD complete before HD), and no reclaimed segment is uploaded with another lap's content (the `seq` check).
4. Tiered playback across the boundary: a `Playhead` playing from cloud-only history into card-only recent footage yields the same frames as a single source holding both; also with the card removed (bucket only) and with the bucket unreachable (card only).
5. Corruption: a segment with a bad CRC on the card is not uploaded and is reported.
