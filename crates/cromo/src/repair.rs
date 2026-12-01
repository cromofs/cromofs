//! Rebuilding lost superblocks from the copies in segment headers
//! (SPEC.md §7.7). Offline repair: besides `mkfs`, the only code that
//! writes a superblock. Mount never looks at the copies.

use cromo_format::{BLOCK_SIZE, Block, MAX_SEG_SIZE, MIN_SEG_SIZE, SegHeader, Superblock, sb_copy_of};

use crate::dev::BlockDev;
use crate::volume::{Error, Result};

/// A superblock found in a segment header that is consistent with where the
/// header lies on the device.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub sb: Superblock,
    /// The superblock block to write back.
    pub block: Box<Block>,
    /// Headers that carried it.
    pub found: u32,
}

/// Headers looked at per candidate segment size: this many at the start of
/// the device, at the end, and spread evenly in between.
const PROBES: u64 = 16;

/// Search the device for superblock copies (R7.26). Segments start at
/// multiples of the segment size, which is unknown: every legal size is
/// tried. A copy counts only if it describes the header it came from: same
/// `vol_uuid`, that segment size, and the header's offset is where the
/// copy's layout puts its `log_id` and `seg_idx`. Candidates are distinct
/// volumes, newest (`created_ns`) first.
pub fn find_superblocks<D: BlockDev>(dev: &D) -> Vec<Candidate> {
    let size = dev.size();
    let mut out: Vec<Candidate> = Vec::new();
    let mut b = vec![0u8; BLOCK_SIZE];
    let mut s = MIN_SEG_SIZE as u64;
    while s <= MAX_SEG_SIZE as u64 {
        let total = size / s;
        let mut ks: Vec<u64> = (1..=PROBES).collect();
        ks.extend((1..=PROBES).map(|j| total.saturating_sub(1 + j)));
        ks.extend((1..PROBES).map(|j| total * j / PROBES));
        ks.retain(|&k| k >= 1 && k + 1 < total);
        ks.sort_unstable();
        ks.dedup();
        for k in ks {
            if dev.read_at(&mut b, k * s).is_err() {
                continue;
            }
            let Ok(h) = SegHeader::decode(&b) else { continue };
            let Some((sb, block)) = sb_copy_of(&b) else { continue };
            let at = if sb.is_multi() {
                // On this member, at the place its own table gives the index.
                sb.locate(h.seg_idx).filter(|(m, _)| *m == sb.member_idx as usize).map(|(_, k)| k)
            } else if sb.is_pool() {
                Some(1 + h.seg_idx as u64)
            } else {
                sb.logs
                    .get(h.log_id as usize)
                    .filter(|l| h.seg_idx < l.nsegs)
                    .map(|l| l.first_seg as u64 + h.seg_idx as u64)
            };
            let fits = sb.vol_uuid == h.vol_uuid && sb.seg_size as u64 == s && at == Some(k) && sb.dev_bytes <= size;
            if !fits {
                continue;
            }
            match out.iter_mut().find(|c| c.sb == sb) {
                Some(c) => c.found += 1,
                None => out.push(Candidate { sb, block, found: 1 }),
            }
        }
        s *= 2;
    }
    out.sort_by_key(|c| std::cmp::Reverse(c.sb.created_ns));
    out
}

/// Write `c` as SB0 and SB1 (R7.27) and flush.
pub fn write_superblocks<D: BlockDev>(dev: &D, c: &Candidate) -> Result<()> {
    // The block must still be a valid superblock for this device.
    let sb = Superblock::decode(&c.block[..])?;
    if sb != c.sb || sb.dev_bytes > dev.size() {
        return Err(Error::Geometry("superblock copy does not fit this device".into()));
    }
    dev.write_at(&c.block[..], 0)?;
    dev.write_at(&c.block[..], sb.sb1_seg() * sb.seg_size as u64)?;
    dev.flush()?;
    Ok(())
}
