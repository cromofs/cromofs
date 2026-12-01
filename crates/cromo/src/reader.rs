//! Sequential log reading with fragment reassembly (§3.4, §9).
//!
//! [`FrameIter`] walks a list of segments in `seg_seq` order and yields
//! complete frames. [`read_log`] is a whole-log read built on it, used for
//! verification and tooling; the time-indexed reader lives in `index`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use cromo_format::{BLOCK_SIZE, FType, REC_HDR_SIZE, SegHeader, rflags};

use crate::dev::BlockDev;
use crate::recover::{LiveMap, live_map};
use crate::volume::{Result, ScannedRecord, SegProbe, Volume, scan_segment_padded};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogFrame {
    pub track_id: u8,
    pub ftype: FType,
    pub pts: i64,
    pub dts: i64,
    pub t_key: i64,
    /// Clock epoch (§8), counted from the segment header's epoch.
    pub epoch: u32,
    pub clock_discont: bool,
    /// Index, within its segment, of the record holding the frame's first
    /// fragment. With `seg_seq` it names the frame wherever the segment is
    /// copied (R13.2).
    pub rec_idx: u32,
    /// Segment (seq, idx) holding the frame's first fragment.
    pub seg_seq: u64,
    pub seg_idx: u32,
    pub offset: u32,
    pub data: Vec<u8>,
}

impl LogFrame {
    pub fn pos(&self) -> Pos {
        Pos { seg_seq: self.seg_seq, seg_idx: self.seg_idx, offset: self.offset }
    }
}

/// Position of a record's first fragment. Orders by log order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pos {
    pub seg_seq: u64,
    pub offset: u32,
    pub seg_idx: u32,
}

#[derive(Debug, Clone, Default)]
pub struct LogContents {
    pub frames: Vec<LogFrame>,
    /// Segments holding current data, in seq order: (idx, seq).
    pub segments: Vec<(u32, u64)>,
}

/// Live segments of a log in write order: every position of its
/// [`LiveMap`] whose header is current and carries the sequence number that
/// belongs there.
///
/// The writer advances segment index and seq together (also when abandoning
/// a segment), so each live seq has one position: in a ring of n segments,
/// the last n seqs; in a pool volume, `base + k` at offset `k` of each of the
/// log's zones. Any other header belongs to a segment whose overwrite was
/// lost in a crash, or to an earlier tenancy of the zone; its content was
/// already reclaimed and must stay invisible.
pub fn live_segments<D: BlockDev>(vol: &Volume<D>, log_id: u16) -> Result<Vec<(u32, SegHeader)>> {
    match live_map(vol, log_id)? {
        Some(map) => live_in(vol, log_id, &map),
        None => Ok(Vec::new()),
    }
}

pub(crate) fn live_in<D: BlockDev>(vol: &Volume<D>, log_id: u16, map: &LiveMap) -> Result<Vec<(u32, SegHeader)>> {
    let mut out: Vec<(u32, SegHeader)> = Vec::new();
    for (seq, i) in map.iter() {
        if let SegProbe::Cur(h) = vol.probe(log_id, i)? {
            if h.seg_seq == seq {
                out.push((i, h));
            }
        }
    }
    Ok(out)
}

/// A segment's valid records, each tagged with its clock epoch.
pub(crate) struct LoadedSeg {
    pub idx: u32,
    pub hdr: SegHeader,
    pub data: Vec<u8>,
    pub records: Vec<ScannedRecord>,
    pub epochs: Vec<u32>,
}

impl LoadedSeg {
    pub fn payload(&self, r: &ScannedRecord) -> &[u8] {
        let p = r.offset as usize + REC_HDR_SIZE;
        &self.data[p..p + r.hdr.len as usize]
    }
}

/// Read and scan segment `idx`, if it still carries `seq` (it may have been
/// reclaimed since it was indexed). Unreadable segments are `None`: readers
/// treat them as holes.
pub(crate) fn load_segment<D: BlockDev>(vol: &Volume<D>, log_id: u16, idx: u32, seq: u64) -> Option<LoadedSeg> {
    let data = vol.read_segment(log_id, idx).ok()?;
    let hdr = SegHeader::decode(&data[..BLOCK_SIZE]).ok()?;
    if hdr.vol_uuid != vol.superblock().vol_uuid
        || hdr.log_id != log_id
        || !vol.idx_matches(hdr.seg_idx, idx)
        || hdr.seg_seq != seq
    {
        return None;
    }
    let records = scan_segment_padded(&data, seq, vol.superblock().pad_unit).records;
    let epochs = tag_epochs(&hdr, &records);
    Some(LoadedSeg { idx, hdr, data, records, epochs })
}

/// Epoch of each record: `t_key` decreases exactly when the epoch increments
/// (§8). Counts from the header exactly as writer recovery does.
pub(crate) fn tag_epochs(hdr: &SegHeader, records: &[ScannedRecord]) -> Vec<u32> {
    let mut e = hdr.epoch;
    let mut prev = hdr.t_first;
    records
        .iter()
        .map(|r| {
            if r.hdr.t_key < prev {
                e += 1;
            }
            prev = r.hdr.t_key;
            e
        })
        .collect()
}

/// (log, idx, seq)
type SegKey = (u16, u32, u64);

/// A small LRU of loaded segments, shared by readers that revisit the same
/// segments (e.g. a FUSE view serving byte ranges of a synthesized file).
///
/// Entries are keyed by `(log, idx, seq)`, so a reclaimed segment never
/// serves another lap's data. A segment that is still being written (the
/// head, or one whose summary is not yet on disk) can grow after it was
/// cached; [`LogReader::refresh`](crate::LogReader::refresh) evicts those.
pub struct SegCache {
    cap: usize,
    inner: Mutex<VecDeque<(SegKey, Arc<LoadedSeg>)>>,
}

impl SegCache {
    pub fn new(cap: usize) -> Arc<Self> {
        Arc::new(SegCache { cap: cap.max(1), inner: Mutex::new(VecDeque::new()) })
    }

    pub(crate) fn get<D: BlockDev>(&self, vol: &Volume<D>, log: u16, idx: u32, seq: u64) -> Option<Arc<LoadedSeg>> {
        let key = (log, idx, seq);
        {
            let mut q = self.inner.lock().unwrap();
            if let Some(i) = q.iter().position(|(k, _)| *k == key) {
                let e = q.remove(i).unwrap();
                let s = e.1.clone();
                q.push_front(e);
                return Some(s);
            }
        }
        let s = Arc::new(load_segment(vol, log, idx, seq)?);
        let mut q = self.inner.lock().unwrap();
        q.push_front((key, s.clone()));
        q.truncate(self.cap);
        Some(s)
    }

    /// Drop a segment (it may have grown since it was cached).
    pub fn evict(&self, log: u16, idx: u32, seq: u64) {
        self.inner.lock().unwrap().retain(|(k, _)| *k != (log, idx, seq));
    }

    pub fn clear(&self) {
        self.inner.lock().unwrap().clear();
    }
}

/// Load through `cache` if there is one.
pub(crate) fn load_cached<D: BlockDev>(
    vol: &Volume<D>,
    cache: Option<&SegCache>,
    log: u16,
    idx: u32,
    seq: u64,
) -> Option<Arc<LoadedSeg>> {
    match cache {
        Some(c) => c.get(vol, log, idx, seq),
        None => load_segment(vol, log, idx, seq).map(Arc::new),
    }
}

/// Forward iterator over complete frames of a sequence of segments.
///
/// Fragments are reassembled across consecutive seqs; a continuation must be
/// the first data record of the very next segment. Segments that are
/// unreadable or were reclaimed since the list was made are holes.
pub struct FrameIter<'a, D: BlockDev> {
    vol: &'a Volume<D>,
    log_id: u16,
    segs: Vec<(u32, u64)>,
    next_seg: usize,
    cur: Option<Arc<LoadedSeg>>,
    cache: Option<Arc<SegCache>>,
    rec: usize,
    first_data: bool,
    /// In-progress fragmented frame, its total length, and the seq of the
    /// segment its last piece was in.
    pending: Option<(LogFrame, u32, u64)>,
    /// Skip records before this offset in the first segment.
    start_offset: u32,
    /// Segments that could not be read (holes).
    pub holes: u32,
}

impl<'a, D: BlockDev> FrameIter<'a, D> {
    /// Iterate `segs` (idx, seq) in order, starting at `start_offset` within
    /// the first one (0 = from its beginning).
    pub fn new(vol: &'a Volume<D>, log_id: u16, segs: Vec<(u32, u64)>, start_offset: u32) -> Self {
        FrameIter {
            vol,
            log_id,
            segs,
            next_seg: 0,
            cur: None,
            cache: None,
            rec: 0,
            first_data: true,
            pending: None,
            start_offset,
            holes: 0,
        }
    }

    /// A fragmented frame is in progress (its remaining pieces would be in
    /// segments past the end of the list).
    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Load segments through a shared cache.
    pub fn with_cache(mut self, cache: Option<Arc<SegCache>>) -> Self {
        self.cache = cache;
        self
    }

    fn advance_seg(&mut self) -> bool {
        while self.next_seg < self.segs.len() {
            let (idx, seq) = self.segs[self.next_seg];
            let first = self.next_seg == 0;
            self.next_seg += 1;
            match load_cached(self.vol, self.cache.as_deref(), self.log_id, idx, seq) {
                Some(s) => {
                    self.rec = if first && self.start_offset > 0 {
                        s.records.partition_point(|r| r.offset < self.start_offset)
                    } else {
                        0
                    };
                    // Starting mid-segment: no continuation can follow.
                    self.first_data = self.rec == 0;
                    self.cur = Some(s);
                    return true;
                }
                None => {
                    self.holes += 1;
                    self.pending = None;
                }
            }
        }
        self.cur = None;
        false
    }
}

impl<D: BlockDev> Iterator for FrameIter<'_, D> {
    type Item = LogFrame;

    fn next(&mut self) -> Option<LogFrame> {
        loop {
            // Loaded segments may hold no (remaining) records.
            while self.cur.as_ref().is_none_or(|s| self.rec >= s.records.len()) {
                if !self.advance_seg() {
                    return None;
                }
            }
            let seg = self.cur.as_ref().unwrap();
            let r = &seg.records[self.rec];
            let epoch = seg.epochs[self.rec];
            self.rec += 1;
            let h = &r.hdr;
            if h.ftype.is_meta() {
                continue;
            }
            let payload = seg.payload(r);
            let frag = h.flags & rflags::FRAG_MASK;
            let is_first_data = std::mem::replace(&mut self.first_data, false);
            let seq = seg.hdr.seg_seq;
            if frag == 0 || frag == rflags::FRAG_FIRST {
                self.pending = None;
                let f = LogFrame {
                    track_id: h.track_id,
                    ftype: h.ftype,
                    pts: h.pts,
                    dts: h.dts,
                    t_key: h.t_key,
                    epoch,
                    clock_discont: h.flags & rflags::CLOCK_DISCONT != 0,
                    rec_idx: h.rec_idx,
                    seg_seq: seq,
                    seg_idx: seg.idx,
                    offset: r.offset,
                    data: payload.to_vec(),
                };
                if frag == 0 {
                    return Some(f);
                }
                self.pending = Some((f, h.total_len, seq));
                continue;
            }
            // Continuation: must be the first data record of the very next segment.
            let ok = self.pending.as_ref().is_some_and(|(f, total, last_seq)| {
                is_first_data
                    && *last_seq + 1 == seq
                    && f.track_id == h.track_id
                    && f.pts == h.pts
                    && *total == h.total_len
            });
            if !ok {
                self.pending = None;
                continue;
            }
            let (mut f, total, _) = self.pending.take().unwrap();
            f.data.extend_from_slice(payload);
            if frag == rflags::FRAG_LAST {
                if f.data.len() == total as usize {
                    return Some(f);
                }
            } else {
                self.pending = Some((f, total, seq));
            }
        }
    }
}

/// Read every complete frame in a log, oldest first. INFO and PAD records are
/// skipped; incomplete fragmented frames are dropped.
pub fn read_log<D: BlockDev>(vol: &Volume<D>, log_id: u16) -> Result<LogContents> {
    let segments: Vec<(u32, u64)> = live_segments(vol, log_id)?.into_iter().map(|(i, h)| (i, h.seg_seq)).collect();
    let frames = FrameIter::new(vol, log_id, segments.clone(), 0).collect();
    Ok(LogContents { frames, segments })
}
