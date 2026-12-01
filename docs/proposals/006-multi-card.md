# 006: Multi-card volumes

Status: **built, except mirroring**. It is specified in [SPEC.md](../../SPEC.md): the member table and states (R2.13, R2.14), header hints (R3.17), placement (R4.8), commit (R6.10) and mounting without a member (R7.29). Why: [RATIONALE](../../RATIONALE.md), "Multi-card volumes". Code: `cromo::MultiDev` (`crates/cromo/src/multi.rs`), `mkfs_multi`, `pool::choose_placed`; every CLI command takes the members as `a,b,…`, and `cromod` takes several `members`. This file is kept because other proposals refer to it.

What was built differently from the proposal as written:

- **Members are a composite block device.** `MultiDev` lays the members end to end in one address space and `Volume` maps a segment index to a member. The writer, readers, index and recovery are the code that runs on one card; they learn about members only through `BlockDev::members`.
- **The member table holds size, first segment and segment count**, not the allocation unit: `S` is chosen at `mkfs` and must already be a multiple of every card's AU.
- **Each member's data area is a whole number of zones**, so a zone never spans cards (a single-card pool may end in a short zone).
- **Headers carry hints** (R3.17), and a writer mounted without a member jumps its sequence numbers (R7.29). The proposal said the returning card's zones rejoin; without this, footage written while it was away could collide with them.
- **Placement applies to free zones only** (R4.8). On a full volume the zone to reclaim is decided by retention, so heads end up where the oldest zones are.
- **A member that fails a flush is dropped and the flush succeeds** (R6.10), so recording continues without an error to the publishers.

Not built:

- **Mirroring of guaranteed logs** (`copies = 2`). It needs a second zone per zone on another member, written in step, and a recovery rule for copies that differ after a power cut. The headers of the two copies differ (`seg_idx`), and the record chain starts from the header CRC, so a copy is not byte-identical and every record would be encoded twice.
- **A member returning while `cromod` runs** is handled by the library (`MultiDev::attach`), but `cromod` does not watch for cards: it picks a returned member up at its next start.
- **Wear-aware placement has no input yet**: nothing calls `Recorder::set_member_wear` (the CMD56 poll is per device in `cromo record`).
- **The crash suite** checks that committed frames survive and logs stay ordered across power cuts on three members (I1–I3); it does not yet run the full invariant checks (I5–I9) of the single-card suite on multi-card volumes.

## Open questions

- **Growing a multi-card volume**: adding a member needs every existing superblock to learn the new member table, but superblocks are written only by `mkfs`. Options: a new superblock generation written by an explicit offline `cromo add-member` (two copies per card, one at a time, so a crash leaves a valid one), or members that discover each other from headers alone.
- **A clock that is not set** and a log with no header on any present member newer than its last zone change: R7.29 (a) may then fall short. The hints make this unlikely (any log opening a segment refreshes them); a counter in the superblock would close it, but superblocks are not rewritten.
