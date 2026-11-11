//! Sequential log reading (oldest → newest) with fragment reassembly.
//!
//! M1 scope: a whole-log read used for verification and tooling. The
//! time-indexed reader (§8–§9) builds on this in M2.

use vffs_format::{FType, REC_HDR_SIZE, SegHeader, rflags};

use crate::dev::BlockDev;
use crate::recover::find_head;
use crate::volume::{Result, SegProbe, Volume, scan_segment};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogFrame {
    pub stream_id: u8,
    pub ftype: FType,
    pub pts: i64,
    pub dts: i64,
    pub t_key: i64,
    pub clock_discont: bool,
    /// Segment (seq, idx) holding the frame's first fragment.
    pub seg_seq: u64,
    pub seg_idx: u32,
    pub offset: u32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct LogContents {
    pub frames: Vec<LogFrame>,
    /// Segments holding current data, in seq order: (idx, seq).
    pub segments: Vec<(u32, u64)>,
}

/// Live segments of a log in write order: walk the ring from just after the
/// head, keeping current headers whose seq strictly increases and lies in the
/// live window `(head_seq − nsegs, head_seq]`.
///
/// The writer advances segment index and seq together (also when abandoning
/// a segment), so a ring of n segments can only hold seqs in that window. An
/// older header belongs to a segment whose overwrite was lost in a crash; its
/// remaining content was already reclaimed and must stay invisible, or it
/// could reappear depending on where the ring walk starts.
pub fn live_segments<D: BlockDev>(vol: &Volume<D>, log_id: u16) -> Result<Vec<(u32, SegHeader)>> {
    let n = vol.log(log_id)?.nsegs;
    let Some(head) = find_head(vol, log_id)? else { return Ok(Vec::new()) };
    let oldest_live = head.hdr.seg_seq.saturating_sub(n as u64 - 1);
    let mut out: Vec<(u32, SegHeader)> = Vec::new();
    for k in 1..=n {
        let i = (head.idx + k) % n;
        if let SegProbe::Cur(h) = vol.probe(log_id, i)? {
            if (oldest_live..=head.hdr.seg_seq).contains(&h.seg_seq)
                && out.last().is_none_or(|(_, p)| h.seg_seq > p.seg_seq)
            {
                out.push((i, h));
            }
        }
    }
    Ok(out)
}

/// Read every complete frame in a log, oldest first. INFO and PAD records are
/// skipped; incomplete fragmented frames are dropped.
pub fn read_log<D: BlockDev>(vol: &Volume<D>, log_id: u16) -> Result<LogContents> {
    let segs = live_segments(vol, log_id)?;
    let mut out = LogContents::default();
    // In-progress fragmented frame and the seq of the segment its last piece was in.
    let mut pending: Option<(LogFrame, u32, u64)> = None;
    for (idx, hdr) in segs {
        out.segments.push((idx, hdr.seg_seq));
        let seg = match vol.read_segment(log_id, idx) {
            Ok(b) => b,
            Err(_) => {
                pending = None;
                continue;
            }
        };
        let scan = scan_segment(&seg, hdr.seg_seq);
        let mut first_data = true;
        for r in &scan.records {
            let h = &r.hdr;
            if matches!(h.ftype, FType::Pad | FType::Info) {
                continue;
            }
            let p = r.offset as usize + REC_HDR_SIZE;
            let payload = &seg[p..p + h.len as usize];
            let frag = h.flags & rflags::FRAG_MASK;
            let is_first_data = std::mem::replace(&mut first_data, false);
            if frag == 0 || frag == rflags::FRAG_FIRST {
                pending = None;
                let f = LogFrame {
                    stream_id: h.stream_id,
                    ftype: h.ftype,
                    pts: h.pts,
                    dts: h.dts,
                    t_key: h.t_key,
                    clock_discont: h.flags & rflags::CLOCK_DISCONT != 0,
                    seg_seq: hdr.seg_seq,
                    seg_idx: idx,
                    offset: r.offset,
                    data: payload.to_vec(),
                };
                if frag == 0 {
                    out.frames.push(f);
                } else {
                    pending = Some((f, h.total_len, hdr.seg_seq));
                }
                continue;
            }
            // Continuation: must be the first data record of the very next segment.
            let ok = match &pending {
                Some((f, total, last_seq)) => {
                    is_first_data
                        && *last_seq + 1 == hdr.seg_seq
                        && f.stream_id == h.stream_id
                        && f.pts == h.pts
                        && *total == h.total_len
                }
                None => false,
            };
            if !ok {
                pending = None;
                continue;
            }
            let (mut f, total, _) = pending.take().unwrap();
            f.data.extend_from_slice(payload);
            if frag == rflags::FRAG_LAST {
                if f.data.len() == total as usize {
                    out.frames.push(f);
                }
            } else {
                pending = Some((f, total, hdr.seg_seq));
            }
        }
    }
    Ok(out)
}
