# Proposals

Designed but not built. Each moves into [SPEC.md](../../SPEC.md) when it is built and its tests pass.

| # | Proposal | Status | Decision |
|---|---|---|---|
| 001 | [AdaptivePlayhead](001-adaptive-playhead.md) | **built** (SPEC §9) | Several resolutions played as one track, switching at RAPs within an application-set limit |
| 002 | [Superblock recovery](002-superblock-recovery.md) | **built** (SPEC §7.7) | Every segment header embeds a superblock copy so both superblocks can be rebuilt |
| 003 | [Audio log, lagging commits](003-audio-log.md) | **built** (SPEC R4.1, R6.8) | Audio in its own log; low-rate logs commit only whole blocks |
| 004 | [`cromod` daemon](004-cromod.md) | **built** (SPEC §11) | `cromod`: one daemon and socket per volume, one message per frame, per-track access control. No TS |
| 005 | [Pooled zones](005-pooled-zones.md) | **built** (SPEC §4) | Guaranteed recorded duration for some logs, the rest of the card best-effort |
| 006 | [Multi-card volumes](006-multi-card.md) | proposed | Separate cards are separate volumes; strapped cards form one volume over pooled zones ([proposal 006](006-multi-card.md), proposed) |
| 007 | [Cloud mirror](007-cloud-mirror.md) | proposed | Closed segments uploaded verbatim as objects by a separate read-only uploader, by priority as bandwidth permits; playback from card, bucket or both ([proposal 007](007-cloud-mirror.md), proposed) |
| 008 | [MoQ streaming](008-moq-streaming.md) | proposed | Tracks, groups and frames map 1:1 to MoQ; group and object IDs derive from log position, identical on card and in the bucket; an origin serves each group from camera or cloud ([proposal 008](008-moq-streaming.md), proposed) |
| 009 | [Encryption](009-encryption.md) | proposed (v2) | AES-128-GCM per frame, a random key at least per segment, wrapped to viewers' public keys (HPKE P-256). The camera can't decrypt; viewers do. No full-disk encryption ([proposal 009](009-encryption.md)) |
