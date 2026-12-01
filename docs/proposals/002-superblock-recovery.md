# 002: Superblock recovery

Status: **built**: SPEC §7.7 (R7.26–R7.28) and R3.16; tests in `crates/cromo/tests/repair.rs`. Spec references (SPEC §n) are to [SPEC.md](../../SPEC.md).

Built differently from the text below: the copy is 1024 bytes at 1024..2047 (the superblock grew past 576 bytes with pool volumes); the search also samples headers across the device, not only at its ends; and `mkfs` now erases the places where an earlier format's SB1 may lie, because test 3 showed that such a block survived a reformat with another segment size and would have been mounted once SB0 was lost.

Format change: the segment header gains, at offset 1024:

| Off | Field | Type | Notes |
|---|---|---|---|
| 1024 | sb_copy | 576 B | The superblock's bytes 0..575, so it can be rebuilt |
| 1600 | rsvd | | zero to 4095 |

Mount needs a superblock: the geometry (`S`, `P`), the log layout and the current `vol_uuid` are nowhere else, so if SB0 and SB1 are both lost (the first and last segments fail, or a stray tool overwrites the start of the card) every segment is intact but unreadable. To make that recoverable, every segment header carries `sb_copy` (above): the superblock's first 576 bytes, verbatim.

- **Cost**: none in I/O or wear. The header block is written anyway; the copy only fills bytes that are zero today. The writer already holds the superblock.
- **Integrity**: the header CRC covers the copy. The copy's own `crc` field also checks, computed over its bytes 8..575 followed by zeros to 4095 (the superblock block is zero past 576), so a copy is validated exactly as SB0 is.
- **Mount is unchanged**: it reads SB0/SB1 as before and never looks at `sb_copy`, and stays read-only (I6). Rebuilding is an explicit offline repair command (`cromo repair-sb`), the only tool besides `mkfs` that writes superblocks.

**Finding a header without the geometry.** Segments start at multiples of `S` from the start of the device, and SB0 is segment 0, so the first log segment is at offset `S`. For each candidate `S` (powers of two, 64 KiB to 256 MiB: 13 candidates), read the 4 KiB at `k·S` for k = 1, 2, … up to a few probes, plus the same from the end of the device (the last log's segments, before SB1). A valid header (magic, CRC) with a valid `sb_copy` is a candidate superblock.

**Choosing among candidates.** A card reformatted over old data still holds old headers with old copies. A candidate is accepted only if it is consistent with where it was found: the header's `vol_uuid` equals the copy's, its `seg_size` equals the candidate `S`, and its offset equals `(first_seg + seg_idx) · S` from the copy's log table for the header's `log_id`. Among accepted candidates the newest `created_ns` wins, and the repair reports any conflicting candidates and asks before writing.

**Not recoverable**: a volume whose superblocks were lost before any segment was written. It holds no recordings, so `mkfs` again.

**Tests** (to write before implementing):
1. Every header written (all logs, after abandonment, after resume) carries an `sb_copy` equal to SB0's first 576 bytes, and its `crc` validates.
2. Zero both superblocks, repair: the rebuilt SB0/SB1 are byte-identical to the originals, and the index built after repair equals the index before.
3. Reformat with a different `S` and `vol_uuid` over an image full of old segments, write a little, zero both superblocks: repair picks the new volume, not the old.
4. Fresh `mkfs`, zero both superblocks: repair reports the volume unrecoverable and writes nothing.
5. Corrupt `sb_copy` in the first headers it would find: repair skips them and uses a later one.
6. Mount never reads `sb_copy` (mount with copies zeroed behaves exactly as before), and the crash suite is unchanged.
