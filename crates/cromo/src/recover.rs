//! Finding a log's head at mount (DESIGN.md §7.2). Read-only.

use cromo_format::SegHeader;

use crate::dev::BlockDev;
use crate::volume::{Result, SegProbe, Volume};

/// How far past a candidate head we look for a newer segment, and how many
/// leading segments we try when looking for a base. Tolerates up to this many
/// consecutive lost or abandoned segment headers.
pub const VERIFY_WINDOW: u32 = 8;

#[derive(Debug, Clone)]
pub struct Head {
    pub idx: u32,
    pub hdr: SegHeader,
}

/// Locate the most recently written segment of `log_id`, or `None` if the
/// log has never been written.
///
/// Binary search on `P(i) := CUR(i) ∧ seq(i) ≥ s0`, which holds for a prefix
/// of the ring ending at the head: segments up to the head were written in
/// the current lap (after the base segment), later ones belong to the
/// previous lap or were never written. Unreadable probes are skipped. A
/// forward scan of `VERIFY_WINDOW` headers then catches heads hidden behind
/// lost headers or abandoned segments.
pub fn find_head<D: BlockDev>(vol: &Volume<D>, log_id: u16) -> Result<Option<Head>> {
    let n = vol.log(log_id)?.nsegs;

    // Base: first current segment near the start of the ring.
    let mut base = None;
    for i in 0..VERIFY_WINDOW.min(n) {
        if let SegProbe::Cur(h) = vol.probe(log_id, i)? {
            base = Some((i, h));
            break;
        }
    }
    let Some((b, bh)) = base else { return Ok(None) };
    let s0 = bh.seg_seq;

    // Invariant: P(lo) is true (lo_hdr is its header); P is false at hi (hi == n is a sentinel).
    let (mut lo, mut lo_hdr, mut hi) = (b, bh, n);
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        // Probe mid, skipping unreadable segments up to hi.
        let mut verdict = None;
        for j in mid..hi {
            match vol.probe(log_id, j)? {
                SegProbe::Cur(h) if h.seg_seq >= s0 => {
                    verdict = Some(Some((j, h)));
                    break;
                }
                SegProbe::Cur(_) | SegProbe::None => {
                    verdict = Some(None);
                    break;
                }
                SegProbe::Err(_) => continue,
            }
        }
        match verdict {
            Some(Some((j, h))) => {
                lo = j;
                lo_hdr = h;
            }
            // False at some j ≥ mid (or everything from mid unreadable):
            // the head is before mid.
            _ => hi = mid,
        }
    }

    // Verify: nothing newer within the window past the candidate.
    let (mut idx, mut hdr) = (lo, lo_hdr);
    'outer: loop {
        for k in 1..=VERIFY_WINDOW.min(n - 1) {
            let j = (idx + k) % n;
            if let SegProbe::Cur(h) = vol.probe(log_id, j)? {
                if h.seg_seq > hdr.seg_seq {
                    idx = j;
                    hdr = h;
                    continue 'outer;
                }
            }
        }
        break;
    }
    Ok(Some(Head { idx, hdr }))
}
