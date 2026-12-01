//! Finding a log's head and its live segments at mount (SPEC.md §7.2).
//! Read-only.

use cromo_format::SegHeader;

use crate::dev::BlockDev;
use crate::pool::ZoneTable;
use crate::volume::{Result, SegProbe, Volume};

/// `K`: how many segments in a row may lack a current header (lost, or
/// abandoned by the writer, which gives up after more than this many, R7.10).
/// Looking for a base and looking past a candidate head therefore take
/// `K + 1` probes: `K` such segments, then the one behind them.
pub const VERIFY_WINDOW: u32 = 8;

#[derive(Debug, Clone)]
pub struct Head {
    pub idx: u32,
    pub hdr: SegHeader,
}

/// Consecutive segment indices that hold consecutive `seg_seq`s: the segment
/// at `idx0 + k` is live only if its header carries `seq0 + k` (§7.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub seq0: u64,
    pub idx0: u32,
    pub len: u32,
}

/// Where a log's live segments are: the head, and every position that may
/// hold a live segment, as runs in `seg_seq` order. A fixed ring is one run,
/// or two when it wraps; in a pool volume each zone of the log is one.
#[derive(Debug, Clone)]
pub struct LiveMap {
    pub head: Head,
    pub runs: Vec<Run>,
}

impl LiveMap {
    /// The lowest `seg_seq` that can be live.
    pub fn oldest(&self) -> u64 {
        self.runs.first().map_or(self.head.hdr.seg_seq, |r| r.seq0)
    }

    /// Where `seq` lives, if it can be live.
    pub fn idx_of(&self, seq: u64) -> Option<u32> {
        let i = self.runs.partition_point(|r| r.seq0 <= seq).checked_sub(1)?;
        let r = &self.runs[i];
        (seq - r.seq0 < r.len as u64).then(|| r.idx0 + (seq - r.seq0) as u32)
    }

    /// Every `(seg_seq, idx)` that can be live, oldest first.
    pub fn iter(&self) -> impl Iterator<Item = (u64, u32)> + '_ {
        self.runs.iter().flat_map(|r| (0..r.len).map(move |k| (r.seq0 + k as u64, r.idx0 + k)))
    }

    /// [`iter`](Self::iter) from the first `seg_seq` above `seq`.
    pub fn after(&self, seq: u64) -> impl Iterator<Item = (u64, u32)> + '_ {
        let i = self.runs.partition_point(|r| r.seq0 + r.len as u64 <= seq + 1);
        self.runs[i..].iter().flat_map(move |r| {
            let from = (seq + 1).saturating_sub(r.seq0).min(r.len as u64) as u32;
            (from..r.len).map(move |k| (r.seq0 + k as u64, r.idx0 + k))
        })
    }
}

/// Locate the most recently written segment of `log_id`, or `None` if the
/// log has never been written.
pub fn find_head<D: BlockDev>(vol: &Volume<D>, log_id: u16) -> Result<Option<Head>> {
    Ok(live_map(vol, log_id)?.map(|m| m.head))
}

/// The log's head and live positions, or `None` if it has never been
/// written. In a pool volume this probes the zone table (§7.2).
pub fn live_map<D: BlockDev>(vol: &Volume<D>, log_id: u16) -> Result<Option<LiveMap>> {
    if vol.is_pool() { ZoneTable::probe(vol)?.live_map(vol, log_id) } else { ring_map(vol, log_id) }
}

/// [`live_map`] with a zone table already probed (pool volumes).
pub fn live_map_in<D: BlockDev>(vol: &Volume<D>, log_id: u16, table: Option<&ZoneTable>) -> Result<Option<LiveMap>> {
    match table {
        Some(t) => t.live_map(vol, log_id),
        None => live_map(vol, log_id),
    }
}

/// A fixed ring: the live window is the last `n` sequence numbers, and the
/// writer advances index and `seg_seq` together, so each has one position.
fn ring_map<D: BlockDev>(vol: &Volume<D>, log_id: u16) -> Result<Option<LiveMap>> {
    let n = vol.log(log_id)?.nsegs as u64;
    let Some(head) = ring_head(vol, log_id)? else { return Ok(None) };
    let s = head.hdr.seg_seq;
    let oldest = s.saturating_sub(n - 1).max(1);
    let count = s - oldest + 1;
    let i0 = (head.idx as u64 + n - (s - oldest) % n) % n;
    let mut runs = Vec::with_capacity(2);
    if i0 <= head.idx as u64 {
        runs.push(Run { seq0: oldest, idx0: i0 as u32, len: count as u32 });
    } else {
        runs.push(Run { seq0: oldest, idx0: i0 as u32, len: (n - i0) as u32 });
        runs.push(Run { seq0: oldest + n - i0, idx0: 0, len: head.idx + 1 });
    }
    Ok(Some(LiveMap { head, runs }))
}

/// Binary search on `P(i) := CUR(i) ∧ seq(i) ≥ s0`, which holds for a prefix
/// of the ring ending at the head: segments up to the head were written in
/// the current lap (after the base segment), later ones belong to the
/// previous lap or were never written. Unreadable probes are skipped. A
/// forward scan of `VERIFY_WINDOW + 1` headers then catches heads hidden
/// behind lost headers or abandoned segments.
fn ring_head<D: BlockDev>(vol: &Volume<D>, log_id: u16) -> Result<Option<Head>> {
    let n = vol.log(log_id)?.nsegs;

    // Base: first current segment near the start of the ring.
    let mut base = None;
    for i in 0..(VERIFY_WINDOW + 1).min(n) {
        if let SegProbe::Cur(h) = vol.probe(log_id, i)? {
            base = Some((i, h));
            break;
        }
    }
    let Some((b, bh)) = base else { return Ok(None) };
    let s0 = bh.seg_seq;
    let (lo, lo_hdr) = bisect(b, bh, n, |j| {
        Ok(match vol.probe(log_id, j)? {
            SegProbe::Cur(h) if h.seg_seq >= s0 => Some(Some(h)),
            SegProbe::Cur(_) | SegProbe::None => Some(None),
            SegProbe::Err(_) => None,
        })
    })?;

    // Verify: nothing newer within the window past the candidate.
    let (mut idx, mut hdr) = (lo, lo_hdr);
    'outer: loop {
        for k in 1..=(VERIFY_WINDOW + 1).min(n - 1) {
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

/// The last index in `[lo, hi)` where `p` holds, given that it holds at `lo`
/// (with header `lo_hdr`) and for a prefix of the range. `p` returns
/// `Some(Some(header))` where it holds, `Some(None)` where it doesn't, and
/// `None` for an unreadable segment, which is skipped.
fn bisect(
    mut lo: u32,
    mut lo_hdr: SegHeader,
    mut hi: u32,
    p: impl Fn(u32) -> Result<Option<Option<SegHeader>>>,
) -> Result<(u32, SegHeader)> {
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        let mut verdict = None;
        for j in mid..hi {
            if let Some(v) = p(j)? {
                verdict = v.map(|h| (j, h));
                break;
            }
        }
        match verdict {
            Some((j, h)) => {
                lo = j;
                lo_hdr = h;
            }
            // False at some j ≥ mid (or everything from mid unreadable):
            // the head is before mid.
            None => hi = mid,
        }
    }
    Ok((lo, lo_hdr))
}

/// The head inside one zone of a pool volume: the last segment at offset `k`
/// whose header is current for the log and carries `base + k` (the zone base
/// rule, §7.3). `k0` is an offset where that holds, with its header.
pub(crate) fn zone_head<D: BlockDev>(
    vol: &Volume<D>,
    log_id: u16,
    (start, len): (u32, u32),
    base: u64,
    (k0, hdr0): (u32, SegHeader),
) -> Result<Head> {
    let p = |k: u32| {
        Ok(match vol.probe(log_id, start + k)? {
            SegProbe::Cur(h) if h.seg_seq == base + k as u64 => Some(Some(h)),
            SegProbe::Cur(_) | SegProbe::None => Some(None),
            SegProbe::Err(_) => None,
        })
    };
    let (mut k, mut hdr) = bisect(k0, hdr0, len, p)?;
    'outer: loop {
        for d in 1..=(VERIFY_WINDOW + 1).min(len - 1 - k) {
            if let Some(Some(h)) = p(k + d)? {
                k += d;
                hdr = h;
                continue 'outer;
            }
        }
        break;
    }
    Ok(Head { idx: start + k, hdr })
}
