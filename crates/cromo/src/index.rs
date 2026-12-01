//! Segment index and time-based reading (§7.4, §8, §9).
//!
//! [`LogIndex`] holds one small entry per live segment, built from headers
//! and summaries. A segment is scanned instead only when its summary can't
//! answer: the head (no summary yet), segments where the clock epoch changes,
//! and the first segment of a log (`t_first = i64::MIN`).
//!
//! [`LogReader`] pairs an index with its volume and implements lookups:
//! time → RAP per epoch, RAP iteration in both directions, and the frames
//! needed to start decoding at a RAP (`KEY`, then `SEEK_P`).
//!
//! The index is a snapshot. Every read re-validates `seg_seq`, so segments
//! reclaimed since the build read as holes rather than wrong data.

use std::sync::Arc;

use std::collections::HashMap;

use cromo_format::{DirEntry, FType, RapEntry, SegHeader, TrackInfo, sflags};

use crate::dev::BlockDev;
use crate::pool::ZoneTable;
use crate::reader::{FrameIter, LoadedSeg, LogFrame, Pos, SegCache, live_in, load_cached, load_segment};
use crate::recover::{LiveMap, VERIFY_WINDOW, live_map, live_map_in};
use crate::volume::{Result, SegProbe, Volume};

/// `(epoch, first t_key, last t_key)` of a segment's records in one epoch.
pub type TimeRange = (u32, i64, i64);

/// One live segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegEntry {
    pub idx: u32,
    pub seq: u64,
    /// Epoch at the segment's first record / after its last record.
    pub epoch: u32,
    pub epoch_last: u32,
    /// `t_key` of the first and last timed records; `i64::MIN` if none.
    /// From the header and summary, `t_first` may be a lower bound (§8).
    pub t_first: i64,
    pub t_last: i64,
    /// A valid, complete summary was found.
    pub has_summary: bool,
    /// Its RAP table is complete and the segment lies in a single epoch, so
    /// RAP lookups can use it without scanning.
    pub summary_usable: bool,
    /// The header's CRC (summaries are bound to it).
    pub hdr_crc: u32,
}

/// A maximal run of the index in one clock epoch. Inside a span `t_key` never
/// decreases, so it is binary-searchable by time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpochSpan {
    pub epoch: u32,
    /// Range of index entries (inclusive) holding records of this epoch.
    pub first: usize,
    pub last: usize,
    pub t_start: i64,
    pub t_end: i64,
}

impl EpochSpan {
    pub fn covers(&self, t: i64) -> bool {
        (self.t_start..=self.t_end).contains(&t)
    }
}

/// A random-access point: the first fragment of a `KEY` or `SEEK_P` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rap {
    pub pos: Pos,
    pub track_id: u8,
    pub ftype: FType,
    pub pts: i64,
    pub t_key: i64,
    pub epoch: u32,
}

#[derive(Debug, Clone, Default)]
pub struct LogIndex {
    pub log_id: u16,
    pub entries: Vec<SegEntry>,
    pub spans: Vec<EpochSpan>,
    /// Per entry: (epoch, t_min, t_max) of its timed records, per epoch.
    ranges: Vec<Vec<(u32, i64, i64)>>,
}

impl LogIndex {
    /// Build from headers and summaries; scan segments the summary can't
    /// describe. Where the writer left directories (§7.5), take headers and
    /// summaries from them instead of reading each segment's.
    pub fn build<D: BlockDev>(vol: &Volume<D>, log_id: u16) -> Result<Self> {
        Self::build_in(vol, log_id, live_map(vol, log_id)?.as_ref())
    }

    fn build_in<D: BlockDev>(vol: &Volume<D>, log_id: u16, map: Option<&LiveMap>) -> Result<Self> {
        match map {
            Some(m) if m.head.hdr.dir_every > 0 => Self::build_from_dirs(vol, log_id, m),
            Some(m) => Self::probe_all(vol, log_id, m),
            None => Ok(LogIndex { log_id, ..Default::default() }),
        }
    }

    /// Build by reading every live segment's header and summary.
    pub fn build_by_probing<D: BlockDev>(vol: &Volume<D>, log_id: u16) -> Result<Self> {
        match live_map(vol, log_id)? {
            Some(m) => Self::probe_all(vol, log_id, &m),
            None => Ok(LogIndex { log_id, ..Default::default() }),
        }
    }

    fn probe_all<D: BlockDev>(vol: &Volume<D>, log_id: u16, map: &LiveMap) -> Result<Self> {
        let mut ix = LogIndex { log_id, ..Default::default() };
        for (idx, hdr) in live_in(vol, log_id, map)? {
            ix.push(vol, idx, &hdr);
        }
        Ok(ix)
    }

    /// Same result as [`build_by_probing`](Self::build_by_probing), reading
    /// one directory per `dir_every` segments. The writer advances segment
    /// index and `seg_seq` together (§7.3), so live seq `s` lives at a known
    /// index. Segments no directory lists are probed: those after the last
    /// directory, those written while directories were off or before a
    /// writer restart, the directory segments themselves, and the oldest few,
    /// which the writer may have begun overwriting when it crashed.
    fn build_from_dirs<D: BlockDev>(vol: &Volume<D>, log_id: u16, map: &LiveMap) -> Result<Self> {
        let mut ix = LogIndex { log_id, ..Default::default() };
        let head = &map.head.hdr;
        let head_seq = head.seg_seq;
        let every = head.dir_every as u64;
        let oldest = map.oldest();
        let trust_from = oldest + DIR_UNTRUSTED_OLDEST;
        let mut listed: HashMap<u64, DirEntry> = HashMap::new();
        let mut hdrs: HashMap<u64, SegHeader> = HashMap::new();
        let mut s = oldest.div_ceil(every) * every;
        while s <= head_seq {
            if let Some(idx) = map.idx_of(s) {
                if let Some((h, entries)) = vol.read_dir(log_id, idx, s, every as usize)? {
                    for e in entries.into_iter().flatten() {
                        let at = map.idx_of(e.seg_seq);
                        if e.seg_seq >= trust_from && e.seg_seq < s && at.is_some_and(|i| vol.idx_matches(e.seg_idx, i))
                        {
                            listed.insert(e.seg_seq, e);
                        }
                    }
                    hdrs.insert(s, h);
                }
            }
            s += every;
        }
        for (seq, idx) in map.iter() {
            if let Some(e) = listed.get(&seq) {
                let summary = Some(SumFacts {
                    t_last: e.t_last,
                    epoch_last: e.epoch_last,
                    truncated: e.sum_flags & sflags::TRUNCATED != 0,
                });
                let f = SegFacts { seq, epoch: e.epoch, t_first: e.t_first, hdr_crc: e.hdr_crc, summary };
                ix.push_facts(vol, idx, &f);
                continue;
            }
            let hdr = match hdrs.remove(&seq) {
                Some(h) => Some(h),
                None if seq == head_seq => Some(head.clone()),
                None => match vol.probe(log_id, idx)? {
                    SegProbe::Cur(h) if h.seg_seq == seq => Some(h),
                    _ => None,
                },
            };
            if let Some(h) = hdr {
                ix.push(vol, idx, &h);
            }
        }
        Ok(ix)
    }

    /// Index one segment after the existing entries.
    fn push<D: BlockDev>(&mut self, vol: &Volume<D>, idx: u32, hdr: &SegHeader) {
        let f = seg_facts(vol, self.log_id, idx, hdr);
        self.push_facts(vol, idx, &f);
    }

    fn push_facts<D: BlockDev>(&mut self, vol: &Volume<D>, idx: u32, f: &SegFacts) {
        let last_epoch = self.spans.last().map(|s| s.epoch);
        if let Some((e, r)) = index_facts(vol, self.log_id, idx, f, |ep| last_epoch != Some(ep)) {
            let i = self.entries.len();
            self.entries.push(e);
            self.add_ranges(i, &r);
            self.ranges.push(r);
        }
    }

    fn add_ranges(&mut self, i: usize, ranges: &[(u32, i64, i64)]) {
        for &(e, a, b) in ranges {
            match self.spans.last_mut() {
                Some(s) if s.epoch == e => {
                    s.last = i;
                    s.t_end = s.t_end.max(b);
                }
                _ => self.spans.push(EpochSpan { epoch: e, first: i, last: i, t_start: a, t_end: b }),
            }
        }
    }

    fn rebuild_spans(&mut self) {
        self.spans.clear();
        let ranges = std::mem::take(&mut self.ranges);
        for (i, r) in ranges.iter().enumerate() {
            self.add_ranges(i, r);
        }
        self.ranges = ranges;
    }

    /// Bring the index up to date, re-reading only what changed: segments
    /// written after the indexed ones, trailing entries without a summary
    /// (they may still grow), and the reclaimed ring tail. The result equals
    /// a fresh [`build`](Self::build). Returns the `(idx, seq)` of entries
    /// dropped or re-indexed (callers evict them from caches).
    pub fn refresh<D: BlockDev>(&mut self, vol: &Volume<D>) -> Result<Vec<(u32, u64)>> {
        self.refresh_in(vol, None)
    }

    /// [`refresh`](Self::refresh) with a zone table already probed (pool volumes).
    pub fn refresh_in<D: BlockDev>(&mut self, vol: &Volume<D>, table: Option<&ZoneTable>) -> Result<Vec<(u32, u64)>> {
        let all = |ix: &Self| ix.entries.iter().map(|e| (e.idx, e.seq)).collect::<Vec<_>>();
        let map = live_map_in(vol, self.log_id, table)?;
        let fresh = |ix: &mut Self| -> Result<Vec<(u32, u64)>> {
            let old = all(ix);
            *ix = Self::build_in(vol, ix.log_id, map.as_ref())?;
            Ok(old)
        };
        let Some(map) = map.as_ref() else { return fresh(self) };
        let head_seq = map.head.hdr.seg_seq;
        let live = |e: &SegEntry| e.seq <= head_seq && map.idx_of(e.seq) == Some(e.idx);
        // Reclaimed entries are the oldest ones (the ring tail, or the log's
        // oldest zones). Anything else: start over.
        let k = self.entries.partition_point(|e| !live(e));
        if k == self.entries.len() || !self.entries[k..].iter().all(live) {
            return fresh(self);
        }
        let mut changed = Vec::new();
        changed.extend(self.entries.drain(..k).map(|e| (e.idx, e.seq)));
        self.ranges.drain(..k);
        // The new first entry starts a span: it must be scanned (exact t_first).
        if k > 0 {
            while let Some(e) = self.entries.first().copied() {
                let h = match vol.probe(self.log_id, e.idx)? {
                    SegProbe::Cur(h) if h.seg_seq == e.seq => Some(h),
                    _ => None,
                };
                self.entries.remove(0);
                self.ranges.remove(0);
                changed.push((e.idx, e.seq));
                if let Some((ne, r)) = h.and_then(|h| index_segment(vol, self.log_id, e.idx, &h, |_| true)) {
                    self.entries.insert(0, ne);
                    self.ranges.insert(0, r);
                    break;
                }
            }
        }
        // Trailing entries without a summary may have grown.
        while self.entries.last().is_some_and(|e| !e.has_summary) {
            let e = self.entries.pop().unwrap();
            self.ranges.pop();
            changed.push((e.idx, e.seq));
        }
        let Some(&last) = self.entries.last() else {
            changed.extend(fresh(self)?);
            return Ok(changed);
        };
        self.rebuild_spans();
        // New segments, up to the head (as `live_segments`).
        for (seq, j) in map.after(last.seq) {
            if let SegProbe::Cur(h) = vol.probe(self.log_id, j)? {
                if h.seg_seq == seq {
                    self.push(vol, j, &h);
                }
            }
        }
        Ok(changed)
    }

    /// Time covered by each live segment, per clock epoch, in log order:
    /// `(epoch, first t_key, last t_key)`. Finer than [`spans`](Self::spans):
    /// a gap in recording (the recorder was off) shows up as a gap here.
    pub fn time_ranges(&self) -> impl Iterator<Item = (u32, i64, i64)> + '_ {
        self.ranges.iter().flatten().copied()
    }

    /// [`time_ranges`](Self::time_ranges) of entry `i` alone.
    pub fn entry_ranges(&self, i: usize) -> &[(u32, i64, i64)] {
        &self.ranges[i]
    }

    /// Index entry holding `seq`, or where it would be.
    fn entry_for(&self, seq: u64) -> std::result::Result<usize, usize> {
        self.entries.binary_search_by_key(&seq, |e| e.seq)
    }

    /// Last entry in `span` whose part in the span's epoch starts at or before
    /// `t` (by `t_first`, a lower bound: the RAP walk-back corrects for it).
    fn seek_entry(&self, span: &EpochSpan, t: i64) -> usize {
        // The span's first entry may start in an earlier epoch; it starts the span.
        let tail = &self.entries[span.first + 1..=span.last];
        span.first + tail.partition_point(|e| e.t_first <= t)
    }

    /// Segment list (idx, seq) from entry `i` onward.
    fn segs_from(&self, i: usize) -> Vec<(u32, u64)> {
        self.entries[i..].iter().map(|e| (e.idx, e.seq)).collect()
    }
}

/// The oldest live segments are always probed, never taken from a directory:
/// when the writer crashed it may have begun overwriting them (a torn header,
/// up to the abandonment limit in a row), which a directory can't know.
const DIR_UNTRUSTED_OLDEST: u64 = VERIFY_WINDOW as u64 + 2;

/// What the index uses from a segment's header and summary.
struct SegFacts {
    seq: u64,
    /// Header `epoch` and `t_first`.
    epoch: u32,
    t_first: i64,
    hdr_crc: u32,
    /// From a valid summary for this header, if there is one.
    summary: Option<SumFacts>,
}

fn seg_facts<D: BlockDev>(vol: &Volume<D>, log_id: u16, idx: u32, hdr: &SegHeader) -> SegFacts {
    let summary = vol.read_summary(log_id, idx, hdr.seg_seq, hdr.crc).ok().flatten().map(|s| SumFacts {
        t_last: s.t_last,
        epoch_last: s.epoch_last,
        truncated: s.is_truncated(),
    });
    SegFacts { seq: hdr.seg_seq, epoch: hdr.epoch, t_first: hdr.t_first, hdr_crc: hdr.crc, summary }
}

struct SumFacts {
    t_last: i64,
    epoch_last: u32,
    truncated: bool,
}

/// Index entry and per-epoch time ranges for one segment, from its header
/// and summary, or by scanning it. `starts_span(epoch)` says whether a
/// segment starting in `epoch` would start a new epoch span.
fn index_segment<D: BlockDev>(
    vol: &Volume<D>,
    log_id: u16,
    idx: u32,
    hdr: &SegHeader,
    starts_span: impl Fn(u32) -> bool,
) -> Option<(SegEntry, Vec<TimeRange>)> {
    index_facts(vol, log_id, idx, &seg_facts(vol, log_id, idx, hdr), starts_span)
}

fn index_facts<D: BlockDev>(
    vol: &Volume<D>,
    log_id: u16,
    idx: u32,
    f: &SegFacts,
    starts_span: impl Fn(u32) -> bool,
) -> Option<(SegEntry, Vec<TimeRange>)> {
    let seq = f.seq;
    // (epoch, t_min, t_max) for each epoch with timed records here.
    let mut ranges: Vec<(u32, i64, i64)> = Vec::new();
    // A summary describes a single-epoch segment, except that the header's
    // `t_first` is only a lower bound: after a crash that lost the segment's
    // first records, the writer resumes in it. Scan where exactness matters:
    // the segment that starts an epoch span.
    let entry = match &f.summary {
        Some(s) if f.epoch == s.epoch_last && f.t_first != i64::MIN && !starts_span(f.epoch) => {
            ranges.push((f.epoch, f.t_first, s.t_last));
            SegEntry {
                idx,
                seq,
                epoch: f.epoch,
                epoch_last: s.epoch_last,
                t_first: f.t_first,
                t_last: s.t_last,
                has_summary: true,
                summary_usable: !s.truncated,
                hdr_crc: f.hdr_crc,
            }
        }
        _ => {
            let seg = load_segment(vol, log_id, idx, seq)?;
            for (r, &e) in seg.records.iter().zip(&seg.epochs) {
                let t = r.hdr.t_key;
                if t == i64::MIN {
                    continue;
                }
                match ranges.last_mut() {
                    Some(x) if x.0 == e => x.2 = t,
                    _ => ranges.push((e, t, t)),
                }
            }
            SegEntry {
                idx,
                seq,
                epoch: seg.epochs.first().copied().unwrap_or(f.epoch),
                epoch_last: seg.epochs.last().copied().unwrap_or(f.epoch),
                t_first: ranges.first().map_or(i64::MIN, |r| r.1),
                t_last: ranges.last().map_or(i64::MIN, |r| r.2),
                has_summary: f.summary.is_some(),
                // Summary RAPs carry no epoch; scan multi-epoch segments.
                summary_usable: false,
                hdr_crc: f.hdr_crc,
            }
        }
    };
    Some((entry, ranges))
}

/// Time-indexed reader for one log.
pub struct LogReader<'a, D: BlockDev> {
    vol: &'a Volume<D>,
    index: LogIndex,
    cache: Option<Arc<SegCache>>,
}

impl<'a, D: BlockDev> LogReader<'a, D> {
    pub fn open(vol: &'a Volume<D>, log_id: u16) -> Result<Self> {
        Ok(LogReader { vol, index: LogIndex::build(vol, log_id)?, cache: None })
    }

    /// Read segments through a shared cache (several readers may share one).
    pub fn set_cache(&mut self, cache: Option<Arc<SegCache>>) {
        self.cache = cache;
    }

    fn load(&self, e: &SegEntry) -> Option<Arc<LoadedSeg>> {
        load_cached(self.vol, self.cache.as_deref(), self.index.log_id, e.idx, e.seq)
    }

    pub fn index(&self) -> &LogIndex {
        &self.index
    }

    pub fn volume(&self) -> &'a Volume<D> {
        self.vol
    }

    /// Catch up with the writer (incrementally, see [`LogIndex::refresh`]).
    /// Returns whether the index changed.
    pub fn refresh(&mut self) -> Result<bool> {
        self.refresh_in(None)
    }

    /// [`refresh`](Self::refresh) with a zone table already probed (pool
    /// volumes), so several logs can share one probe.
    pub fn refresh_in(&mut self, table: Option<&ZoneTable>) -> Result<bool> {
        let before =
            (self.index.entries.first().copied(), self.index.entries.last().copied(), self.index.entries.len());
        let changed = self.index.refresh_in(self.vol, table)?;
        if let Some(c) = &self.cache {
            for &(idx, seq) in &changed {
                c.evict(self.index.log_id, idx, seq);
            }
        }
        let after = (self.index.entries.first().copied(), self.index.entries.last().copied(), self.index.entries.len());
        Ok(before != after)
    }

    /// RAPs whose first fragment is in index entry `i`, in log order (all
    /// tracks). From the summary when usable (one 4 KiB read), else a scan.
    pub fn entry_raps(&self, i: usize) -> Vec<Rap> {
        self.seg_raps(i)
    }

    /// `(track, epoch, t_key)` of every frame starting in entry `i` (reads
    /// the segment). For finding recording gaps inside one segment.
    pub fn entry_times(&self, i: usize) -> Vec<(u8, u32, i64)> {
        let Some(seg) = self.load(&self.index.entries[i]) else { return Vec::new() };
        seg.records
            .iter()
            .zip(&seg.epochs)
            .filter(|(r, _)| r.hdr.is_start() && !r.hdr.ftype.is_meta())
            .map(|(r, &e)| (r.hdr.track_id, e, r.hdr.t_key))
            .collect()
    }

    /// RAPs whose first fragment is in index entry `i`, in log order.
    fn seg_raps(&self, i: usize) -> Vec<Rap> {
        let e = &self.index.entries[i];
        let log = self.index.log_id;
        let mk = |r: &RapEntry, epoch| Rap {
            pos: Pos { seg_seq: e.seq, seg_idx: e.idx, offset: r.offset },
            track_id: r.track_id,
            ftype: r.ftype,
            pts: r.pts,
            t_key: r.t_key,
            epoch,
        };
        if e.summary_usable {
            if let Ok(Some(s)) = self.vol.read_summary(log, e.idx, e.seq, e.hdr_crc) {
                return s.raps.iter().map(|r| mk(r, e.epoch)).collect();
            }
        }
        let Some(seg) = self.load(e) else { return Vec::new() };
        seg.records
            .iter()
            .zip(&seg.epochs)
            .filter(|(r, _)| r.hdr.is_start() && r.hdr.ftype.is_rap())
            .map(|(r, &ep)| {
                let h = &r.hdr;
                mk(&RapEntry { offset: r.offset, track_id: h.track_id, ftype: h.ftype, pts: h.pts, t_key: h.t_key }, ep)
            })
            .collect()
    }

    /// The last RAP of `track` in `span`'s epoch with `t_key ≤ t`.
    pub fn rap_at_or_before(&self, track: u8, span: &EpochSpan, t: i64) -> Option<Rap> {
        let k = self.index.seek_entry(span, t);
        // Walk back through the span. RAPs are dense (≥ 1 per GOP, and SEEK_P
        // ~1 s), and each step costs one 4 KiB summary read.
        (span.first..=k).rev().find_map(|i| {
            self.seg_raps(i).into_iter().rev().find(|r| r.track_id == track && r.epoch == span.epoch && r.t_key <= t)
        })
    }

    /// For each epoch whose time range covers `t`, in log order: the RAP of
    /// `track` to start playback at — the last at or before `t`, or, if that
    /// has been reclaimed (ring tail), the first after it in the same epoch.
    pub fn find_time(&self, track: u8, t: i64) -> Vec<Rap> {
        self.index
            .spans
            .iter()
            .filter(|s| s.covers(t))
            .filter_map(|s| {
                self.rap_at_or_before(track, s, t).or_else(|| {
                    let from = self.index.entries[s.first];
                    self.raps(track, Pos { seg_seq: from.seq, seg_idx: from.idx, offset: 0 }, Dir::Forward, true)
                        .take_while(|r| r.epoch <= s.epoch)
                        .find(|r| r.epoch == s.epoch && r.t_key >= t)
                })
            })
            .collect()
    }

    /// RAPs of `track` strictly after (`Forward`) or before (`Backward`)
    /// `from`, in that direction, crossing epochs. `inclusive` also yields a
    /// RAP exactly at `from`.
    pub fn raps(&self, track: u8, from: Pos, dir: Dir, inclusive: bool) -> RapIter<'_, 'a, D> {
        let (start, exact) = match self.index.entry_for(from.seg_seq) {
            Ok(i) => (i as isize, true),
            // Not live (reclaimed or a hole): start at the neighbouring entry.
            Err(i) => (if dir == Dir::Forward { i as isize } else { i as isize - 1 }, false),
        };
        RapIter { r: self, track, dir, next: start, buf: Vec::new(), from: exact.then_some((from, inclusive)) }
    }

    pub fn raps_backward(&self, track: u8, from: Pos) -> RapIter<'_, 'a, D> {
        self.raps(track, from, Dir::Backward, false)
    }

    pub fn raps_forward(&self, track: u8, from: Pos) -> RapIter<'_, 'a, D> {
        self.raps(track, from, Dir::Forward, false)
    }

    /// The `KEY` a RAP depends on: itself, or for `SEEK_P` the track's
    /// nearest preceding `KEY` (the GOP keyframe). `None` if reclaimed.
    pub fn key_for(&self, rap: &Rap) -> Option<Rap> {
        if rap.ftype == FType::Key {
            return Some(*rap);
        }
        self.raps(rap.track_id, rap.pos, Dir::Backward, false).find(|r| r.ftype == FType::Key)
    }

    /// Frames from `pos` onward, all tracks, in log order.
    pub fn frames_from(&self, pos: Pos) -> FrameIter<'a, D> {
        let (i, off) = match self.index.entry_for(pos.seg_seq) {
            Ok(i) => (i, pos.offset),
            Err(i) => (i, 0),
        };
        FrameIter::new(self.vol, self.index.log_id, self.index.segs_from(i), off).with_cache(self.cache.clone())
    }

    /// Frames from the start of the segment where `t` falls in `span`, in
    /// log order. Callers skip frames with `t_key < t` (audio, data tracks).
    pub fn frames_at_time(&self, span: &EpochSpan, t: i64) -> FrameIter<'a, D> {
        let i = self.index.seek_entry(span, t);
        FrameIter::new(self.vol, self.index.log_id, self.index.segs_from(i), 0).with_cache(self.cache.clone())
    }

    /// Track configs in effect at `pos`: from the INFO records before it in
    /// its segment (every segment starts with INFO for all known tracks).
    pub fn tracks_at(&self, pos: Pos) -> Vec<(u8, TrackInfo)> {
        let Ok(i) = self.index.entry_for(pos.seg_seq) else { return Vec::new() };
        let Some(seg) = self.load(&self.index.entries[i]) else { return Vec::new() };
        let mut out: Vec<(u8, TrackInfo)> = Vec::new();
        for r in seg.records.iter().take_while(|r| r.offset <= pos.offset) {
            if r.hdr.ftype == FType::Info && !r.hdr.is_fragment() {
                if let Ok(si) = TrackInfo::decode(seg.payload(r)) {
                    out.retain(|(id, _)| *id != r.hdr.track_id);
                    out.push((r.hdr.track_id, si));
                }
            }
        }
        out.sort_by_key(|(id, _)| *id);
        out
    }

    pub fn track_info(&self, pos: Pos, track: u8) -> Option<TrackInfo> {
        self.tracks_at(pos).into_iter().find(|(id, _)| *id == track).map(|(_, s)| s)
    }

    /// Track configs at the newest data of the log.
    pub fn latest_tracks(&self) -> Vec<(u8, TrackInfo)> {
        let Some(e) = self.index.entries.last() else { return Vec::new() };
        self.tracks_at(Pos { seg_seq: e.seq, seg_idx: e.idx, offset: u32::MAX })
    }

    /// The frame starting at `pos`, if complete and readable.
    pub fn frame_at(&self, pos: Pos) -> Option<LogFrame> {
        let i = self.index.entry_for(pos.seg_seq).ok()?;
        let entries = &self.index.entries;
        // Few frames span more than a segment boundary: look at a couple of
        // segments first, more only while a fragmented frame is incomplete.
        let mut n = 2;
        loop {
            let end = (i + n).min(entries.len());
            let segs = entries[i..end].iter().map(|e| (e.idx, e.seq)).collect();
            let mut it = FrameIter::new(self.vol, self.index.log_id, segs, pos.offset).with_cache(self.cache.clone());
            let f = it.next();
            if f.is_some() || !it.pending() || end == entries.len() {
                return f.filter(|f| f.pos() == pos);
            }
            n *= 4;
        }
    }

    /// The units needed to start decoding at `rap`: `[KEY]` or `[KEY, SEEK_P]`.
    pub fn decodable(&self, rap: &Rap) -> Option<Vec<LogFrame>> {
        let key = self.key_for(rap)?;
        let mut v = vec![self.frame_at(key.pos)?];
        if rap.ftype != FType::Key {
            v.push(self.frame_at(rap.pos)?);
        }
        Some(v)
    }

    /// Decode order for `track` starting at `rap`: `KEY`, then (for a
    /// `SEEK_P`) the `SEEK_P` and every later frame of the track. Frames
    /// between the `KEY` and the `SEEK_P` are skipped: a `SEEK_P` references
    /// only the keyframe.
    pub fn decode_from(&self, rap: &Rap) -> Option<impl Iterator<Item = LogFrame> + 'a> {
        let key = self.key_for(rap)?;
        let first = if rap.ftype == FType::Key { None } else { Some(self.frame_at(key.pos)?) };
        let mut rest = self.frames_from(rap.pos).peekable();
        if rest.peek().is_none_or(|f| f.pos() != rap.pos) {
            return None;
        }
        let track = rap.track_id;
        Some(first.into_iter().chain(rest.filter(move |f| f.track_id == track)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    Forward,
    Backward,
}

/// Iterator over RAPs of one track; see [`LogReader::raps`].
pub struct RapIter<'r, 'a, D: BlockDev> {
    r: &'r LogReader<'a, D>,
    track: u8,
    dir: Dir,
    /// Next index entry to load.
    next: isize,
    /// Loaded RAPs not yet yielded, in yield order reversed (pop from the end).
    buf: Vec<Rap>,
    /// Filter for the first loaded segment.
    from: Option<(Pos, bool)>,
}

impl<D: BlockDev> Iterator for RapIter<'_, '_, D> {
    type Item = Rap;

    fn next(&mut self) -> Option<Rap> {
        loop {
            if let Some(r) = self.buf.pop() {
                return Some(r);
            }
            if self.next < 0 || self.next as usize >= self.r.index.entries.len() {
                return None;
            }
            let i = self.next as usize;
            self.next += if self.dir == Dir::Forward { 1 } else { -1 };
            let mut v: Vec<Rap> = self.r.seg_raps(i).into_iter().filter(|r| r.track_id == self.track).collect();
            if let Some((p, incl)) = self.from.take() {
                v.retain(|r| match self.dir {
                    Dir::Forward => r.pos.offset > p.offset || (incl && r.pos.offset == p.offset),
                    Dir::Backward => r.pos.offset < p.offset || (incl && r.pos.offset == p.offset),
                });
            }
            if self.dir == Dir::Forward {
                v.reverse();
            }
            self.buf = v;
        }
    }
}
