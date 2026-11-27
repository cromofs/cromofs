# 008: Streaming over Media over QUIC

Status: **proposed**. Spec references (SPEC §n) are to [SPEC.md](../../SPEC.md).

Play live and recorded video through MoQ relays, from the camera or the cloud mirror ([proposal 007](007-cloud-mirror.md)), whichever has the data and is cheaper, with a player able to switch source mid-stream. MoQ Transport is still a draft; this section fixes the mapping (names, IDs, catalog, sources), which has been stable across drafts, not wire details.

#### Mapping

| MoQ | CromoFS |
|---|---|
| Namespace | `(camera id, volume NAME)`, e.g. `("cam-7f3a", "cromo0")` |
| Track name | the `cromod` track name (`hd`, `sd`, `audio`, `cvmeta`; [proposal 004](004-cromod.md)), resolved to `(log, track_id)` |
| Catalog track | built from `TRACK_INFO` (below) |
| Group | video: `KEY` to the next `KEY`; audio and metadata: one wall-clock second |
| Object | one frame, payload as stored |

**Deterministic IDs.** Both sources must produce the same IDs for the same media, or relays cannot cache across them and a player cannot switch source. Cloud segments are byte-identical copies of the card's, so IDs come from log position:
- **Group ID** = `(seg_seq << 24) | rec_idx` of the group's first frame (its first fragment). `rec_idx < 2^22` even in a 256 MiB segment, and `seg_seq` stays far below 2^38, so it fits MoQ's 62-bit IDs. It increases in write order, survives clock steps (unlike timestamps), and is the same on card and bucket.
- **Group boundaries** are computable from stored data alone: video groups start at `KEY` frames; an audio or metadata group starts at the first frame whose `t_key` is in a new whole second (`t_key / 10^9` changes) or a new epoch.
- **Object ID** = the frame's index within its group, from 0.
- **Subgroups:** one per group for now. `SEEK_P` points could later start subgroups for faster mid-GOP joins.

**Catalog** (one object per configuration change), from `TRACK_INFO`: per track the codec string (e.g. `avc1.64001F`, from the SPS), resolution or sample rate and channels, timebase, `initData` = extradata (avcC/hvcC/AudioSpecificConfig, which WebCodecs takes as `description`), and `altGroup` shared by the video alternates ([proposal 001](001-adaptive-playhead.md)). A config change (`config_changed`) publishes a new catalog version before the group that uses it.

**Objects** use the low-overhead container (LOC): the payload is the stored frame unchanged (length-prefixed NAL units, raw AAC), which WebCodecs decodes directly. Header extensions carry the media timestamp (pts, in µs) and the capture time (`t_key`). Frames sealed under [proposal 009](009-encryption.md) stay sealed; relays route opaque payloads.

#### Time and history

MoQ addresses groups, not times. Two more tracks per namespace make time-based access possible:
- **`timeline`**: per group of each track, `(group ID, epoch, t_key of its first frame)`, published as groups are closed. A player maps a wall time to a group ID with it (as the MOQT streaming format's timeline track does), then `FETCH`es from that group.
- **`index`**: one object per closed segment, the same entry as a cloud index chunk ([proposal 007](007-cloud-mirror.md)): `seg_seq`, epoch, `t_first`, `t_last`, RAPs. The origin uses it to know what the card holds without asking per group.

**Live** is a `SUBSCRIBE` to the latest group: video joins at the newest `KEY`. Latency is the commit interval plus a reader refresh (about 1–1.5 s), since the publisher reads committed data through `Playhead` (live follow). A lower-latency tap from `cromod` (frames forwarded before commit) is possible later without changing IDs, since positions are assigned when frames are serialized, before commit.

#### Components

- **`cromo-moq`** on the camera, one per volume: a read-only subscriber of the volume (group `cromo-read`, like `cromo-sync`) and a MoQ publisher. It announces the namespace to a relay, publishes catalog, `timeline`, `index` and every track live, and answers `FETCH` for any group still on the card, or reports it does not exist (reclaimed by the ring, or never recorded: motion-gated HD).
- **`cromo-origin`** in the cloud: the origin relays subscribe to. It holds the tiered index ([proposal 007](007-cloud-mirror.md): bucket index chunks plus the camera's `index` track) and serves each requested group from one source:

  | Situation | Source |
  |---|---|
  | live edge, or a segment not yet in the bucket | camera |
  | in the bucket | bucket (no camera uplink, works with the camera offline) |
  | not in the bucket, still on the card (unuploaded HD) | camera, if reachable |
  | nowhere | reported absent; the player falls back to another alternate |

  "Cheaper" is a cost per source and group: availability first, then the camera's uplink budget (shared with live and with `cromo-sync`), cloud egress price (zero on R2), and the viewer's location. A viewer on the camera's LAN subscribes to the camera's own relay endpoint directly and never touches the cloud.
- **Demand-driven upload:** when the origin pulls a group from the camera, it raises that segment's priority in `cromo-sync`, so watched footage reaches the bucket first.
- **Players** pick alternates from the catalog (`altGroup`) by bandwidth and view size, as `AdaptivePlayhead` does locally ([proposal 001](001-adaptive-playhead.md)); absent HD groups fall back to SD. Audio is its own track, aligned by timestamp.

#### Tests (to write before implementing)

1. **ID equality:** record on SimDev, mirror to an in-memory bucket; for every track, the (group ID, object ID, payload) sequence from the card equals the bucket's.
2. **Group rules:** video groups start exactly at `KEY` frames; audio and metadata groups at second boundaries and epoch changes; IDs strictly increase across segments, laps, clock steps, zones ([proposal 005](005-pooled-zones.md)) and members ([proposal 006](006-multi-card.md)).
3. **Source switch mid-stream:** a subscriber reading groups alternately from camera and bucket receives the same objects as one reading from a single source.
4. **Live join:** a `SUBSCRIBE` at a random moment starts at the newest `KEY`; objects arrive within commit interval plus refresh.
5. **Absent groups:** motion-gated HD gaps and ring-reclaimed groups are reported absent, never served with another lap's data (the `seq` check of [proposal 007](007-cloud-mirror.md)).
6. **Timeline:** for random wall times, timeline lookup plus `FETCH` yields the same first frame as `Playhead::seek_time` on the card.
7. **Origin policy:** unit tests of the source choice over availability, uplink budget, egress price and viewer location.
