# 006: Multi-card volumes

Status: **proposed**. Spec references (SPEC §n) are to [SPEC.md](../../SPEC.md).

Several cards strapped into one larger volume: one `cromod`, one socket, one set of logs. Separate cards that are *not* strapped are simply separate volumes ([proposal 004](004-cromod.md), one daemon each).

#### Model

- **Members.** A volume has 1–8 member cards. Every member carries its own SB0/SB1, so any one card identifies the set. All members share `vol_uuid`.
- **Built on zones ([proposal 005](005-pooled-zones.md)).** The pool is every zone of every member. Zones are numbered across members in member order, so a global segment index (and `Ptr.seg_idx`) names a member and an offset with no table. A log's zones can lie on any members; reading a log is unchanged apart from that mapping.
- **One segment size.** `S` must be a multiple of every member's AU; `mkfs` uses the largest AU (powers of two).
- **Placement** (allocator rules, added to [proposal 005](005-pooled-zones.md)'s):
  1. a log's head zone is on one member at a time, so each card sees at most one open AU per log;
  2. heads of different logs go to different members when possible (HD on one card, SD and audio on another): bandwidth adds up, and each card keeps fewer AUs open;
  3. guaranteed logs prefer the least-worn member (SPEC §10).
- **Commit** flushes every member that has pending writes, in parallel; a commit is durable when all of them are.
- **Optional mirroring** of guaranteed logs: `guaranteed(T, copies = 2)` writes each of the log's zones on two members. SD and audio are small next to HD, so surviving a card failure costs little. Readers use either copy.

#### Failures

- **A member fails or is pulled:** its zones are lost, as a bad segment range is (SPEC §7.3): each log has a time gap where its zones were (none for mirrored logs). Recording continues on the remaining members; `cromod` reports the volume degraded. When the card returns (same `vol_uuid` and member index) its zones rejoin.
- **A member wears out** (read-only, SPEC §10): its zones stay readable and are never allocated again.
- **Mount with a member missing** is allowed and degraded: each member's superblock lists all members, so the gaps are known.

#### Format changes

- **Superblock:** `incompat` bit `MULTI`; `member_idx u16`, `nmembers u16`, and a member table (per member: size, AU, first global segment) after the zone fields of [proposal 005](005-pooled-zones.md).
- **Segment header:** none beyond [proposal 005](005-pooled-zones.md) (the global `seg_idx` already locates the member).

#### Not covered

- **Striping one log across cards** (segment `i` on card `i mod N`): a lost card would punch a gap every N segments into every log.
- **Growing a volume** (adding a card later): the new card's zones could simply join the pool, but every existing member's superblock would need the new member table, and superblocks are written only by `mkfs`. Open question ([open questions](../open-questions.md)).

#### Tests

- Two- and three-member SimDev volumes in the crash suite, with power cuts during cross-member zone handover and during multi-member commits; I1–I3, I5–I9 after every crash.
- Pull a member mid-recording: recording continues; the index shows gaps exactly where its zones were; reinserting it restores them.
- Mirrored guaranteed log: lose either member, still no gap in SD and audio.

## Open questions

- **Growing a multi-card volume** ([proposal 006](006-multi-card.md)): adding a member needs every existing superblock to learn the new member table, but superblocks are written only by `mkfs`. Options: a new superblock generation written by an explicit offline `cromo add-member` (two copies per card, one at a time, so a crash leaves a valid one), or members that discover each other from headers alone.
