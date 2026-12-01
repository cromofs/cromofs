//! Write path and commit (SPEC.md §5–§7).
//!
//! [`Recorder`] owns a volume and one [`LogWriter`] per log. Producers call
//! [`Recorder::append`]; [`Recorder::commit`] pads every log to the pad unit,
//! writes buffered data and issues a single device flush. Opening a recorder
//! performs recovery (§7) without writing anything (I6).

use std::collections::VecDeque;
use std::io;

use cromo_format::{
    BLOCK_SIZE, DATA_OFF, DirEntry, FType, LogHint, MAX_DIR_ENTRIES, MAX_RAPS, MAX_TRACKS, PAD_TRACK, Policy, Ptr,
    REC_ALIGN, REC_HDR_SIZE, RapEntry, RecordHeader, SegHeader, Summary, TrackInfo, TrackPtrs, align_up,
    dir_payload_len, encode_dir, encode_pad, encode_record, hdr_crc_of, rflags, sflags, summary_off,
};

use crate::dev::{BlockDev, MemberState};
use crate::pool::{Members, Pool, ZoneTable};
use crate::recover::{LiveMap, VERIFY_WINDOW, live_map_in};
use crate::volume::{Error, Geom, Result, ScanStop, SegProbe, Volume, scan_segment_padded};

/// Backward wall-clock steps up to this are clamped; larger ones start a new epoch (§8).
pub const CLOCK_BACKSTEP_NS: i64 = 2_000_000_000;
/// Forward jumps beyond this are flagged `CLOCK_DISCONT` (§8).
pub const CLOCK_FWD_JUMP_NS: i64 = 60_000_000_000;
/// Recorded duration (§8) counts the time between consecutive frames of a
/// log up to this much: a longer gap is time the recorder was not recording.
pub const REC_GAP_CAP_NS: i64 = 2_000_000_000;
/// Max encoded size of one track's INFO payload.
pub const MAX_INFO_BYTES: usize = 2048;

#[derive(Debug, Clone, Copy)]
pub struct WriterConfig {
    /// Buffered data is written out in multiples of this (≥ pad unit).
    pub chunk: usize,
    /// Write a directory of the previous segments (§7.5) into every segment
    /// whose `seg_seq` is a multiple of this, so readers can build the index
    /// from 1/`dir_every` of the headers. 0 turns it off; at most
    /// `MAX_DIR_ENTRIES`. Ignored when the segment is too small to hold one.
    pub dir_every: u16,
    /// Lagging commits (§6, R6.8): a commit writes a log's whole buffered
    /// blocks and keeps the partial last block in RAM instead of padding it,
    /// unless its oldest record is older than this (ns). 0: every commit
    /// pads, and makes everything appended durable.
    pub max_lag_ns: i64,
}

/// Default `max_lag`: 2 s.
pub const DEFAULT_MAX_LAG_NS: i64 = 2_000_000_000;

/// Default directory period: 128 entries make a 5 KiB record, so a cold
/// index build reads one 12 KiB block run per 128 segments (0.5 GiB at 4 MiB).
pub const DEFAULT_DIR_EVERY: u16 = 128;

impl Default for WriterConfig {
    fn default() -> Self {
        WriterConfig { chunk: 256 * 1024, dir_every: DEFAULT_DIR_EVERY, max_lag_ns: DEFAULT_MAX_LAG_NS }
    }
}

/// One access unit to record.
#[derive(Debug, Clone, Copy)]
pub struct Frame<'a> {
    pub track_id: u8,
    /// `Key`, `SeekP` or `Other`.
    pub ftype: FType,
    pub pts: i64,
    pub dts: i64,
    /// Capture wall-clock time, ns since the Unix epoch.
    pub wall_ns: i64,
    pub data: &'a [u8],
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WriterStats {
    /// Frame payload bytes appended (excludes INFO, PAD, headers).
    pub payload_bytes: u64,
    /// Bytes handed to the device.
    pub device_bytes: u64,
    /// Bytes of PAD / zero fill emitted by commits and segment ends.
    pub pad_bytes: u64,
    pub frames: u64,
    pub commits: u64,
    pub segments_closed: u64,
    pub abandoned_segments: u64,
    /// Flushes issued after writing a new segment header (§6 header barrier).
    pub barrier_flushes: u64,
    /// Buffered bytes lost when a segment was abandoned.
    pub dropped_bytes: u64,
    /// Pool volumes: zones the log moved into.
    pub zones_entered: u64,
    /// Pool volumes: zones of this log taken although, as a guaranteed log,
    /// it still owed their footage (`retention_shortfall`, R4.7).
    pub retention_shortfalls: u64,
}

impl WriterStats {
    /// Host write amplification: device bytes / payload bytes.
    pub fn waf(&self) -> f64 {
        if self.payload_bytes == 0 { 0.0 } else { self.device_bytes as f64 / self.payload_bytes as f64 }
    }
}

/// Where an appended record was placed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordRef {
    /// Segment holding the first fragment.
    pub seg_idx: u32,
    pub seg_seq: u64,
    pub offset: u32,
    /// Number of segments the record spans (>1 when fragmented).
    pub nsegs: u32,
}

/// Public view of a log writer's position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogPosition {
    /// Open segment (index, seq), or `None` if the next append opens one.
    pub open: Option<(u32, u64)>,
    /// Offset within the open segment.
    pub offset: u32,
    pub next_idx: u32,
    pub next_seq: u64,
    pub epoch: u32,
    /// The log's recorded duration so far (§8), ns.
    pub rec_cum_ns: u64,
    /// Everything before this `(seg_seq, offset)` was on the device at the
    /// last successful flush: a record that ends at or before it is durable.
    pub durable: (u64, u32),
}

// ---------------------------------------------------------------------------
// Clock (§8)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct Clock {
    /// `i64::MIN` until the first frame.
    t_key: i64,
    epoch: u32,
    /// Recorded duration (§8): never decreases.
    rec_cum: u64,
}

impl Clock {
    fn new() -> Self {
        Clock { t_key: i64::MIN, epoch: 0, rec_cum: 0 }
    }

    /// Count the step from the previous record's `t_key` to `t_key`: nothing
    /// across a clock step or discontinuity, at most `REC_GAP_CAP_NS`.
    fn record(&mut self, prev: i64, t_key: i64, discont: bool) {
        if !discont && prev != i64::MIN && t_key > prev {
            self.rec_cum += (t_key - prev).min(REC_GAP_CAP_NS) as u64;
        }
    }

    /// Returns `(t_key, discontinuity)`. `t_key` decreases only when the
    /// epoch increments, which lets recovery recount epochs from records.
    fn tick(&mut self, wall: i64) -> (i64, bool) {
        if self.t_key == i64::MIN {
            self.t_key = wall;
            return (wall, false);
        }
        if wall < self.t_key.saturating_sub(CLOCK_BACKSTEP_NS) {
            self.epoch += 1;
            self.t_key = wall;
            (wall, true)
        } else if wall < self.t_key {
            (self.t_key, false)
        } else {
            let jump = wall - self.t_key > CLOCK_FWD_JUMP_NS;
            self.record(self.t_key, wall, jump);
            self.t_key = wall;
            (wall, jump)
        }
    }
}

// ---------------------------------------------------------------------------
// LogWriter
// ---------------------------------------------------------------------------

struct OpenSeg {
    idx: u32,
    seq: u64,
    /// Next record offset within the segment.
    off: u32,
    /// Segment-relative offset of `buf[0]`; always pad-unit aligned.
    buf_off: u32,
    buf: Vec<u8>,
    rec_idx: u32,
    prev_len: u32,
    prev_crc: u32,
    raps: Vec<RapEntry>,
    /// The header's `epoch`, `t_first` and CRC, for the summary and the
    /// directory entry.
    hdr_epoch: u32,
    hdr_t_first: i64,
    hdr_crc: u32,
    /// `(end offset, t_key)` of records not yet written out completely,
    /// oldest first: what a lagging commit may leave in RAM.
    unwritten: VecDeque<(u32, i64)>,
}

pub(crate) struct LogWriter {
    log_id: u16,
    /// Size of the index space: the ring, or the pool's data area.
    nsegs: u32,
    /// Pool volume: segments come from zones, not a fixed ring.
    pooled: bool,
    /// Pool: end (exclusive) of the zone being written. At `next_idx ≥
    /// zone_end` the next segment opens a new zone.
    zone_end: u32,
    /// Pool: the retention policy, written into every header.
    policy: Policy,
    /// The segment holding the first fragment of the frame being appended.
    pinned: Option<u32>,
    /// Where the log's segments are on the device.
    geom: Geom,
    /// Multi-card volume mounted with a member missing (R7.29): the log's
    /// newest segments may be on it. Before the next segment, move past
    /// any sequence number they can have, into a zone of its own.
    jump: Option<u64>,
    seg_size: u32,
    pad: u32,
    data_end: u32,
    vol_uuid: [u8; 16],
    /// The encoded superblock of each member (one on a single device),
    /// copied into the headers of the segments on it (R3.16).
    sb_blocks: Vec<Box<cromo_format::Block>>,
    chunk: usize,

    seg: Option<OpenSeg>,
    next_idx: u32,
    next_seq: u64,

    tracks: Vec<Option<TrackInfo>>,
    ptrs: Vec<TrackPtrs>,
    clock: Clock,
    consecutive_abandons: u32,
    /// Flag the next frame `CLOCK_DISCONT` (`Recorder::mark_discont`).
    force_discont: bool,
    /// Summaries of closed segments, held until the segment's data area has
    /// been flushed: (segment index, device offset, block, directory entry).
    /// See `close_seg`.
    held_summaries: Vec<(u32, u64, Box<cromo_format::Block>, DirEntry)>,
    /// Directory period (§7.5); 0 = off.
    dir_every: u16,
    /// Closed segments with a written summary, oldest first, at most
    /// `dir_every`: what the next directory lists. A directory is only ever
    /// emitted right after the header-barrier flush, so everything here is
    /// durable by then.
    dir_hist: VecDeque<DirEntry>,
    pub(crate) stats: WriterStats,
    /// See [`LogPosition::durable`].
    durable: (u64, u32),
}

impl LogWriter {
    /// How far the device holds this log's data, once flushed.
    fn written(&self) -> (u64, u32) {
        self.seg.as_ref().map_or((self.next_seq, 0), |s| (s.seq, s.buf_off))
    }

    fn seg_dev_off(&self, idx: u32) -> u64 {
        self.geom.off(idx)
    }

    /// The index after `idx` in write order. In a pool it may be the zone's end.
    fn after(&self, idx: u32) -> u32 {
        if self.pooled { idx + 1 } else { (idx + 1) % self.nsegs }
    }

    fn position(&self) -> LogPosition {
        LogPosition {
            open: self.seg.as_ref().map(|s| (s.idx, s.seq)),
            offset: self.seg.as_ref().map_or(0, |s| s.off),
            next_idx: self.next_idx,
            next_seq: self.next_seq,
            epoch: self.clock.epoch,
            rec_cum_ns: self.clock.rec_cum,
            durable: self.durable,
        }
    }

    /// Recover writer state from the device (§7). Performs no writes.
    fn recover<D: BlockDev>(
        vol: &Volume<D>,
        log_id: u16,
        cfg: &WriterConfig,
        table: Option<&ZoneTable>,
    ) -> Result<Self> {
        let sb = vol.superblock();
        let l = vol.log(log_id)?;
        let pooled = sb.is_pool();
        let mut w = LogWriter {
            log_id,
            nsegs: vol.idx_space(log_id)?,
            pooled,
            zone_end: 0,
            policy: Policy::default(),
            pinned: None,
            geom: vol.geom(l),
            jump: None,
            seg_size: sb.seg_size,
            pad: sb.pad_unit,
            data_end: summary_off(sb.seg_size),
            vol_uuid: sb.vol_uuid,
            sb_blocks: if sb.is_multi() {
                (0..sb.members.len()).map(|m| sb.for_member(m).encode()).collect::<std::result::Result<_, _>>()?
            } else {
                vec![sb.encode()?]
            },
            chunk: align_up(cfg.chunk.max(sb.pad_unit as usize) as u64, sb.pad_unit as u64) as usize,
            seg: None,
            next_idx: 0,
            next_seq: 1,
            tracks: Vec::new(),
            ptrs: Vec::new(),
            clock: Clock::new(),
            consecutive_abandons: 0,
            force_discont: false,
            held_summaries: Vec::new(),
            dir_every: dir_every_for(cfg.dir_every, sb.seg_size),
            dir_hist: VecDeque::new(),
            stats: WriterStats::default(),
            durable: (1, 0),
        };
        let Some(map) = live_map_in(vol, log_id, table)? else { return Ok(w) };
        let (idx, hdr) = (map.head.idx, map.head.hdr.clone());
        w.next_idx = w.after(idx);
        w.next_seq = hdr.seg_seq + 1;
        w.durable = (w.next_seq, 0);
        w.ptrs = hdr.tracks.clone();
        w.clock = Clock { t_key: hdr.t_first, epoch: hdr.epoch, rec_cum: hdr.rec_cum_ns };
        w.policy = hdr.policy;
        if let Some(t) = table {
            let (start, len) = t.range(t.zone_of(idx));
            w.zone_end = start + len;
        }
        let prev = map.idx_of(hdr.seg_seq - 1);

        let seg = match vol.read_segment(log_id, idx) {
            Ok(b) => b,
            // Unreadable head: start fresh in the next segment.
            Err(_) => {
                w.recover_tracks_from(vol, prev, hdr.seg_seq - 1);
                return Ok(w);
            }
        };
        let scan = scan_segment_padded(&seg, hdr.seg_seq, sb.pad_unit);
        w.absorb_records(&seg, &scan.records, idx, hdr.seg_seq);
        if w.tracks.iter().all(Option::is_none) {
            w.recover_tracks_from(vol, prev, hdr.seg_seq - 1);
        }

        // Full: no room for another record (the data area may end in a
        // zero-filled gap shorter than a record header, R3.8).
        let complete = scan.stop == ScanStop::Full && vol.read_summary(log_id, idx, hdr.seg_seq, hdr.crc)?.is_some();
        w.seed_dir(vol, &map, complete);
        if complete {
            return Ok(w);
        }
        // Resume within the head segment, at the next pad boundary after the
        // valid records (R7.6): the block holding their end may be durable
        // (a lagging commit writes whole blocks), and a written block is
        // never written again (I4, R6.2). Readers step over the gap (R7.5).
        // A full head segment only lacks its summary (R7.8): nothing more
        // goes into its data area.
        let end = if scan.stop == ScanStop::Full { w.data_end } else { align_up(scan.end as u64, w.pad as u64) as u32 };
        let buf_off = end;
        let last = scan.records.last();
        let mut raps = Vec::new();
        for r in &scan.records {
            if r.hdr.is_start() && r.hdr.ftype.is_rap() {
                raps.push(RapEntry {
                    offset: r.offset,
                    track_id: r.hdr.track_id,
                    ftype: r.hdr.ftype,
                    pts: r.hdr.pts,
                    t_key: r.hdr.t_key,
                });
            }
        }
        w.seg = Some(OpenSeg {
            idx,
            seq: hdr.seg_seq,
            off: end,
            buf_off,
            buf: Vec::new(),
            rec_idx: scan.records.len() as u32,
            prev_len: last.map_or(0, |r| r.hdr.size_on_disk() as u32),
            prev_crc: last.map_or(hdr_crc_of(&seg[..BLOCK_SIZE]), |r| r.hdr_crc),
            raps,
            hdr_epoch: hdr.epoch,
            hdr_t_first: hdr.t_first,
            hdr_crc: hdr.crc,
            unwritten: VecDeque::new(),
        });
        w.durable = (hdr.seg_seq, buf_off);
        Ok(w)
    }

    /// Directory entries for the segments before the head, read from disk, so
    /// directories stay complete across writer restarts. (What was readable
    /// after a restart without a power cut may still sit in the device cache;
    /// the barrier flush before the next directory makes it durable.)
    fn seed_dir<D: BlockDev>(&mut self, vol: &Volume<D>, map: &LiveMap, head_closed: bool) {
        if self.dir_every == 0 {
            return;
        }
        let head_seq = map.head.hdr.seg_seq;
        let back = (self.dir_every as u64).min(self.nsegs as u64 - 1);
        let last = if head_closed { head_seq } else { head_seq - 1 };
        let first = (head_seq + 1).saturating_sub(back).max(1);
        for seq in first..=last {
            let Some(idx) = map.idx_of(seq) else { continue };
            let Ok(SegProbe::Cur(h)) = vol.probe(self.log_id, idx) else { continue };
            if h.seg_seq != seq {
                continue;
            }
            if let Ok(Some(sm)) = vol.read_summary(self.log_id, idx, seq, h.crc) {
                self.dir_push(DirEntry {
                    seg_idx: idx,
                    seg_seq: seq,
                    epoch: h.epoch,
                    t_first: h.t_first,
                    t_last: sm.t_last,
                    epoch_last: sm.epoch_last,
                    sum_flags: sm.flags,
                    hdr_crc: h.crc,
                });
            }
        }
    }

    /// Update tracks, pointers and clock from a segment's valid records.
    fn absorb_records(&mut self, seg: &[u8], records: &[crate::volume::ScannedRecord], idx: u32, seq: u64) {
        for r in records {
            let h = &r.hdr;
            if h.t_key < self.clock.t_key {
                self.clock.epoch += 1;
            }
            self.clock.record(self.clock.t_key, h.t_key, h.flags & rflags::CLOCK_DISCONT != 0);
            self.clock.t_key = h.t_key;
            match h.ftype {
                FType::Info if !h.is_fragment() => {
                    let p = r.offset as usize + REC_HDR_SIZE;
                    if let Ok(si) = TrackInfo::decode(&seg[p..p + h.len as usize]) {
                        self.set_track_slot(h.track_id, si);
                    }
                }
                ft if ft.is_rap() && h.is_start() => {
                    self.ensure_track_slots(h.track_id);
                    let p = Ptr { seg_idx: idx, offset: r.offset, seg_seq: seq, pts: h.pts };
                    let sp = &mut self.ptrs[h.track_id as usize];
                    sp.last_rap = Some(p);
                    if ft == FType::Key {
                        sp.last_kf = Some(p);
                    }
                }
                _ => {}
            }
        }
    }

    /// Fill in track infos from an earlier segment (if it is the expected one).
    fn recover_tracks_from<D: BlockDev>(&mut self, vol: &Volume<D>, idx: Option<u32>, seq: u64) {
        let Some(idx) = idx.filter(|_| seq > 0) else { return };
        if let Ok(SegProbe::Cur(h)) = vol.probe(self.log_id, idx) {
            if h.seg_seq == seq {
                if let Ok(seg) = vol.read_segment(self.log_id, idx) {
                    let scan = scan_segment_padded(&seg, seq, self.pad);
                    for r in &scan.records {
                        if r.hdr.ftype == FType::Info && !r.hdr.is_fragment() {
                            let p = r.offset as usize + REC_HDR_SIZE;
                            if let Ok(si) = TrackInfo::decode(&seg[p..p + r.hdr.len as usize]) {
                                self.set_track_slot(r.hdr.track_id, si);
                            }
                        }
                    }
                }
            }
        }
    }

    fn ensure_track_slots(&mut self, id: u8) {
        let n = id as usize + 1;
        if self.tracks.len() < n {
            self.tracks.resize(n, None);
        }
        if self.ptrs.len() < n {
            self.ptrs.resize(n, TrackPtrs::default());
        }
    }

    fn set_track_slot(&mut self, id: u8, si: TrackInfo) {
        self.ensure_track_slots(id);
        self.tracks[id as usize] = Some(si);
    }

    // --- writing -----------------------------------------------------------

    fn write_out<D: BlockDev>(&mut self, dev: &D, force: bool) -> Result<()> {
        self.write_units(dev, if force { 0 } else { self.chunk })
    }

    /// Write buffered data in multiples of `unit` bytes; 0: all of it (which
    /// must then end on a pad boundary).
    fn write_units<D: BlockDev>(&mut self, dev: &D, unit: usize) -> Result<()> {
        let Some(seg) = self.seg.as_mut() else { return Ok(()) };
        let n = match seg.buf.len().checked_div(unit) {
            Some(units) => units * unit,
            None => {
                debug_assert_eq!(seg.buf.len() % self.pad as usize, 0);
                seg.buf.len()
            }
        };
        if n == 0 {
            return Ok(());
        }
        let off = self.geom.off(seg.idx) + seg.buf_off as u64;
        let mut res = dev.write_at(&seg.buf[..n], off);
        if matches!(&res, Err(e) if e.kind() != io::ErrorKind::ReadOnlyFilesystem) {
            res = dev.write_at(&seg.buf[..n], off); // retry once
        }
        match res {
            Ok(()) => {
                seg.buf.drain(..n);
                seg.buf_off += n as u32;
                let done = seg.buf_off;
                while seg.unwritten.front().is_some_and(|&(end, _)| end <= done) {
                    seg.unwritten.pop_front();
                }
                self.stats.device_bytes += n as u64;
                self.consecutive_abandons = 0;
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::ReadOnlyFilesystem => Err(Error::WriteProtected),
            Err(_) => self.abandon(dev),
        }
    }

    /// Give up on the open segment after a write error (§7.3).
    fn abandon<D: BlockDev>(&mut self, dev: &D) -> Result<()> {
        let seg = self.seg.take().expect("open segment");
        self.stats.abandoned_segments += 1;
        self.stats.dropped_bytes += seg.buf.len() as u64;
        let _ = dev.discard(self.seg_dev_off(seg.idx), self.seg_size as u64);
        self.next_idx = self.after(seg.idx);
        self.next_seq = seg.seq + 1;
        // The segment's member is gone or read-only: so is the rest of the zone.
        let off = self.seg_dev_off(seg.idx);
        let members = dev.members();
        if members.len() > 1
            && members.iter().any(|m| m.state != MemberState::Ok && (m.base..m.base + m.size).contains(&off))
        {
            self.next_idx = self.next_idx.max(self.zone_end);
        }
        self.consecutive_abandons += 1;
        if self.consecutive_abandons > VERIFY_WINDOW {
            return Err(Error::DeviceFailed(format!(
                "log {}: {} consecutive segments failed to write",
                self.log_id, self.consecutive_abandons
            )));
        }
        Ok(())
    }

    /// Open the next segment: header + INFO for every known track. In a pool
    /// volume, first move into a new zone if the current one is used up.
    fn open_seg<D: BlockDev>(&mut self, dev: &D, mut pool: Option<&mut Pool>) -> Result<()> {
        debug_assert!(self.seg.is_none());
        if let Some(floor) = self.jump.take() {
            self.next_seq = self.next_seq.max(floor);
            self.next_idx = self.next_idx.max(self.zone_end);
        }
        let mut entering = None;
        if let Some(pool) = pool.as_deref_mut().filter(|_| self.next_idx >= self.zone_end) {
            let c = pool
                .choose(self.log_id)
                .ok_or_else(|| Error::DeviceFailed(format!("log {}: no zone to write to", self.log_id)))?;
            // The frame being appended would wrap onto its own first fragment (R5.6).
            if self.pinned.is_some_and(|i| pool.table.zone_of(i) == c.zone) {
                return Err(Error::InvalidArgument("frame does not fit in the log".into()));
            }
            let (start, len) = pool.table.range(c.zone);
            self.next_idx = start;
            self.zone_end = start + len;
            // Whatever the zone held is reclaimed, for every log (the
            // recorder drops the other logs' references).
            let gone = start..start + len;
            self.held_summaries.retain(|(i, _, _, _)| !gone.contains(i));
            self.dir_hist.retain(|e| !gone.contains(&e.seg_idx));
            pool.taken.push(gone);
            entering = Some(c);
        }
        // Ring wrapped within one commit interval: the held summary is moot.
        let idx = self.next_idx;
        self.held_summaries.retain(|(i, _, _, _)| *i != idx);
        // This overwrites the segment one lap back: forget it.
        if !self.pooled {
            let gone = self.next_seq.saturating_sub(self.nsegs as u64);
            self.dir_hist.retain(|e| e.seg_seq > gone);
        }
        let mut hdr = SegHeader {
            log_id: self.log_id,
            flags: 0,
            vol_uuid: self.vol_uuid,
            seg_seq: self.next_seq,
            seg_idx: self.next_idx,
            t_first: self.clock.t_key,
            epoch: self.clock.epoch,
            dir_every: self.dir_every,
            crc: 0,
            tracks: self.ptrs.clone(),
            rec_cum_ns: self.clock.rec_cum,
            policy: self.policy,
            hints: Vec::new(),
        };
        if let Some(pool) = pool.as_deref_mut().filter(|p| p.members.is_some()) {
            pool.hints[self.log_id as usize] =
                LogHint { seq: self.next_seq, rec_cum_ns: self.clock.rec_cum, epoch: self.clock.epoch };
            hdr.hints = pool.hints.clone();
        }
        let block = hdr.encode_with(Some(&self.sb_blocks[self.geom.member(self.next_idx)]))?;
        self.seg = Some(OpenSeg {
            idx: self.next_idx,
            seq: self.next_seq,
            off: DATA_OFF,
            buf_off: 0,
            buf: block.to_vec(),
            rec_idx: 0,
            prev_len: 0,
            prev_crc: hdr_crc_of(&block[..]),
            raps: Vec::new(),
            hdr_epoch: hdr.epoch,
            hdr_t_first: hdr.t_first,
            hdr_crc: hdr_crc_of(&block[..]),
            unwritten: VecDeque::new(),
        });
        // Header barrier (§6): write the header block alone and flush before
        // any data goes into the segment. Otherwise a crash could keep new
        // data chunks but lose the new header, leaving the old header and
        // summary describing records that were partly overwritten. Costs one
        // flush per segment, no extra bytes.
        self.write_out(dev, true)?;
        if self.seg.is_none() {
            // Abandoned; the caller opens the next segment. A zone whose
            // first segment can't be written is not entered at all, so a
            // zone's first valid header is always its owner's (R4.5).
            if let (Some(c), Some(pool)) = (entering, pool) {
                pool.avoid.push(c.zone);
                self.zone_end = 0;
            }
            return Ok(());
        }
        if let (Some(c), Some(pool)) = (entering, pool) {
            hdr.crc = hdr_crc_of(&block[..]);
            pool.enter(c.zone, &hdr);
            self.stats.zones_entered += 1;
            if let Some(l) = c.shortfall {
                pool.shortfalls[l as usize] += 1;
            }
        }
        dev.flush()?;
        self.stats.barrier_flushes += 1;
        if self.dir_every > 0 && hdr.seg_seq % self.dir_every as u64 == 0 && !self.dir_hist.is_empty() {
            self.emit_dir()?;
        }
        for id in 0..self.tracks.len() {
            if let Some(si) = self.tracks[id].clone() {
                self.emit_info(id as u8, &si)?;
            }
        }
        Ok(())
    }

    fn dir_push(&mut self, e: DirEntry) {
        if self.dir_every > 0 {
            self.dir_hist.push_back(e);
            while self.dir_hist.len() > self.dir_every as usize {
                self.dir_hist.pop_front();
            }
        }
    }

    /// The directory record (§7.5): first in the segment, before the INFOs.
    fn emit_dir(&mut self) -> Result<()> {
        let entries: Vec<DirEntry> = self.dir_hist.iter().copied().collect();
        let payload = encode_dir(&entries)?;
        let t_key = self.clock.t_key;
        let seg = self.seg.as_mut().expect("open segment");
        let mut h = RecordHeader {
            seg_seq: seg.seq,
            rec_idx: seg.rec_idx,
            len: 0,
            prev_len: seg.prev_len,
            track_id: PAD_TRACK,
            ftype: FType::Dir,
            flags: 0,
            pts: 0,
            dts: 0,
            prev_crc: seg.prev_crc,
            t_key,
            payload_crc: 0,
            total_len: 0,
        };
        let (size, crc) = encode_record(&mut h, &payload, &mut seg.buf)?;
        seg.off += size as u32;
        seg.rec_idx += 1;
        seg.prev_len = size as u32;
        seg.prev_crc = crc;
        Ok(())
    }

    fn emit_info(&mut self, id: u8, si: &TrackInfo) -> Result<()> {
        let payload = si.encode()?;
        let t_key = self.clock.t_key;
        let seg = self.seg.as_mut().expect("open segment");
        debug_assert!(seg.off as usize + REC_HDR_SIZE + payload.len() <= self.data_end as usize);
        let mut h = RecordHeader {
            seg_seq: seg.seq,
            rec_idx: seg.rec_idx,
            len: 0,
            prev_len: seg.prev_len,
            track_id: id,
            ftype: FType::Info,
            flags: 0,
            pts: 0,
            dts: 0,
            prev_crc: seg.prev_crc,
            t_key,
            payload_crc: 0,
            total_len: 0,
        };
        let (size, crc) = encode_record(&mut h, &payload, &mut seg.buf)?;
        seg.off += size as u32;
        seg.rec_idx += 1;
        seg.prev_len = size as u32;
        seg.prev_crc = crc;
        Ok(())
    }

    /// Fill the rest of the data area, write the summary, write everything out.
    fn close_seg<D: BlockDev>(&mut self, dev: &D) -> Result<()> {
        let t_key = self.clock.t_key;
        let epoch = self.clock.epoch;
        let data_end = self.data_end;
        let seg = self.seg.as_mut().expect("open segment");
        let gap = (data_end - seg.off) as u64;
        if gap >= REC_HDR_SIZE as u64 {
            let crc = encode_pad(seg.seq, seg.rec_idx, seg.prev_len, seg.prev_crc, t_key, gap, &mut seg.buf)?;
            seg.rec_idx += 1;
            seg.prev_crc = crc;
        } else {
            seg.buf.resize(seg.buf.len() + gap as usize, 0);
        }
        self.stats.pad_bytes += gap;
        seg.off = data_end;
        let entry = DirEntry {
            seg_idx: seg.idx,
            seg_seq: seg.seq,
            epoch: seg.hdr_epoch,
            t_first: seg.hdr_t_first,
            t_last: t_key,
            epoch_last: epoch,
            sum_flags: if seg.raps.len() > MAX_RAPS { sflags::TRUNCATED } else { 0 },
            hdr_crc: seg.hdr_crc,
        };
        let summary = Summary {
            seg_seq: seg.seq,
            hdr_crc: seg.hdr_crc,
            t_last: t_key,
            nrecs: seg.rec_idx,
            flags: 0,
            epoch_last: epoch,
            raps: std::mem::take(&mut seg.raps),
        };
        let block = summary.encode()?;
        let (idx, seq) = (seg.idx, seg.seq);
        self.write_out(dev, true)?;
        if self.seg.is_some() {
            // Not abandoned during write-out. The summary is written only after
            // the next flush: a valid summary then implies the whole data area
            // is durable, so readers may trust it instead of scanning. Written
            // together, a crash could persist the summary but lose a data chunk.
            let off = self.seg_dev_off(idx) + summary_off(self.seg_size) as u64;
            self.held_summaries.push((idx, off, block, entry));
            self.seg = None;
            self.next_idx = self.after(idx);
            self.next_seq = seq + 1;
            self.stats.segments_closed += 1;
        }
        Ok(())
    }

    /// Ensure there is an open segment with room for a header plus at least
    /// one aligned payload unit.
    fn ensure_room<D: BlockDev>(&mut self, dev: &D, mut pool: Option<&mut Pool>) -> Result<()> {
        loop {
            if self.seg.is_none() {
                self.open_seg(dev, pool.as_deref_mut())?;
            } else if self.seg_full() {
                self.close_seg(dev)?;
            } else {
                return Ok(());
            }
        }
    }

    /// The open segment has no room for another record.
    fn seg_full(&self) -> bool {
        self.seg.as_ref().is_some_and(|s| self.data_end - s.off < (REC_HDR_SIZE as u64 + REC_ALIGN) as u32)
    }

    fn append<D: BlockDev>(&mut self, dev: &D, f: &Frame, mut pool: Option<&mut Pool>) -> Result<RecordRef> {
        self.pinned = None;
        if !matches!(f.ftype, FType::Key | FType::SeekP | FType::Other) {
            return Err(Error::InvalidArgument("frame ftype must be Key, SeekP or Other".into()));
        }
        if f.track_id as usize >= MAX_TRACKS {
            return Err(Error::InvalidArgument("track_id".into()));
        }
        let total = u32::try_from(f.data.len()).map_err(|_| Error::InvalidArgument("frame too large".into()))?;
        // Close a full segment before ticking the clock: its summary must
        // record its own last time and epoch, not this frame's. Then tick, so a
        // segment opened for this frame starts with its time (`t_first`).
        if self.seg_full() {
            self.close_seg(dev)?;
        }
        let prev_cum = self.clock.rec_cum;
        let (t_key, mut discont) = self.clock.tick(f.wall_ns);
        if std::mem::take(&mut self.force_discont) {
            // A discontinuity the publisher declared: no recorded time across it.
            discont = true;
            self.clock.rec_cum = prev_cum;
        }
        if let Some(p) = pool.as_deref_mut() {
            p.now[self.log_id as usize] = self.clock.rec_cum;
        }
        let mut rest = f.data;
        let mut first = true;
        let mut rref: Option<RecordRef> = None;
        loop {
            // A frame that would wrap the ring onto its own first fragment
            // cannot be stored (R5.6). What was written of it is an
            // incomplete chain, which readers drop.
            if let Some(r) = &rref {
                let opening = match &self.seg {
                    None => Some(self.next_seq),
                    Some(s) if self.seg_full() => Some(s.seq + 1),
                    Some(_) => None,
                };
                if opening.is_some_and(|seq| seq - r.seg_seq >= self.nsegs as u64) {
                    return Err(Error::InvalidArgument("frame does not fit in the log".into()));
                }
            }
            self.ensure_room(dev, pool.as_deref_mut())?;
            let data_end = self.data_end;
            let seg = self.seg.as_mut().expect("open segment");
            let avail = (data_end - seg.off) as usize - REC_HDR_SIZE;
            let fits = rest.len() <= avail;
            let piece = if fits { rest } else { &rest[..avail] };
            let frag = match (first, fits) {
                (true, true) => 0,
                (true, false) => rflags::FRAG_FIRST,
                (false, false) => rflags::FRAG_MID,
                (false, true) => rflags::FRAG_LAST,
            };
            let mut h = RecordHeader {
                seg_seq: seg.seq,
                rec_idx: seg.rec_idx,
                len: 0,
                prev_len: seg.prev_len,
                track_id: f.track_id,
                ftype: f.ftype,
                flags: frag | if discont && first { rflags::CLOCK_DISCONT } else { 0 },
                pts: f.pts,
                dts: f.dts,
                prev_crc: seg.prev_crc,
                t_key,
                payload_crc: 0,
                total_len: total,
            };
            let start = seg.off;
            let (size, crc) = encode_record(&mut h, piece, &mut seg.buf)?;
            seg.off += size as u32;
            seg.rec_idx += 1;
            seg.prev_len = size as u32;
            seg.prev_crc = crc;
            let here = (seg.idx, seg.seq);
            seg.unwritten.push_back((seg.off, t_key));
            if first {
                self.pinned = Some(seg.idx);
                rref = Some(RecordRef { seg_idx: seg.idx, seg_seq: seg.seq, offset: start, nsegs: 1 });
            } else if let Some(r) = rref.as_mut() {
                // Count segments spanned (by seq, robust to abandonment).
                r.nsegs = (here.1 - r.seg_seq + 1) as u32;
            }
            if first && f.ftype.is_rap() {
                seg.raps.push(RapEntry { offset: start, track_id: f.track_id, ftype: f.ftype, pts: f.pts, t_key });
                let p = Ptr { seg_idx: seg.idx, offset: start, seg_seq: seg.seq, pts: f.pts };
                self.ensure_track_slots(f.track_id);
                let sp = &mut self.ptrs[f.track_id as usize];
                sp.last_rap = Some(p);
                if f.ftype == FType::Key {
                    sp.last_kf = Some(p);
                }
            }
            self.write_out(dev, false)?;
            rest = &rest[piece.len()..];
            first = false;
            if fits {
                break;
            }
        }
        self.pinned = None;
        self.stats.payload_bytes += f.data.len() as u64;
        self.stats.frames += 1;
        Ok(rref.expect("at least one record written"))
    }

    fn set_track<D: BlockDev>(&mut self, dev: &D, id: u8, si: TrackInfo) -> Result<()> {
        if id as usize >= MAX_TRACKS {
            return Err(Error::InvalidArgument("track_id".into()));
        }
        if si.encode()?.len() > MAX_INFO_BYTES {
            return Err(Error::InvalidArgument("track info too large".into()));
        }
        if self.tracks.get(id as usize).and_then(Option::as_ref) == Some(&si) {
            return Ok(());
        }
        self.set_track_slot(id, si.clone());
        // Emit now unless the next segment open will (it writes all tracks).
        if self.seg.is_some() {
            let need = (REC_HDR_SIZE + MAX_INFO_BYTES) as u32;
            if self.data_end - self.seg.as_ref().unwrap().off < need {
                self.close_seg(dev)?;
            } else {
                self.emit_info(id, &si)?;
                self.write_out(dev, false)?;
            }
        }
        Ok(())
    }

    /// Pad to the next pad-unit boundary (§6) and write everything out.
    /// After a flush: write the held summaries, whose data is now durable.
    /// They become durable with the next flush; until then readers scan.
    /// A failed write just leaves the segment without a summary.
    fn write_summaries<D: BlockDev>(&mut self, dev: &D) -> Result<()> {
        for (_, off, block, entry) in std::mem::take(&mut self.held_summaries) {
            match dev.write_at(&block[..], off) {
                Ok(()) => {
                    self.stats.device_bytes += block.len() as u64;
                    self.dir_push(entry);
                }
                Err(e) if e.kind() == io::ErrorKind::ReadOnlyFilesystem => return Err(Error::WriteProtected),
                Err(_) => {}
            }
        }
        Ok(())
    }

    /// `lag`: `(now, max_lag)` for a lagging commit (R6.8): if the partial
    /// last block holds only records younger than `max_lag` at wall time
    /// `now`, write the whole blocks and keep it. `None`: pad and write all.
    fn commit_prepare<D: BlockDev>(&mut self, dev: &D, lag: Option<(i64, i64)>) -> Result<()> {
        let pad = self.pad;
        let data_end = self.data_end;
        let t_key = self.clock.t_key;
        let Some(seg) = self.seg.as_mut() else { return Ok(()) };
        if let Some((now, max_lag)) = lag {
            let whole = seg.off & !(pad - 1);
            // The oldest record that a whole-block write leaves incomplete.
            let oldest = seg.unwritten.iter().find(|&&(end, _)| end > whole).map(|&(_, t)| t);
            // (A record from after a clock step back counts as old.)
            let young = oldest.is_some_and(|t| t <= now && now - t < max_lag);
            if seg.off % pad != 0 && seg.off != data_end && young {
                return self.write_units(dev, pad as usize);
            }
        }
        let target = align_up(seg.off as u64, pad as u64) as u32;
        let gap = target - seg.off;
        if gap > 0 {
            let size = if gap as usize >= REC_HDR_SIZE {
                gap
            } else if data_end - seg.off < REC_HDR_SIZE as u32 {
                0 // tail too small for a PAD: zero-fill below
            } else {
                gap + pad
            };
            if size == 0 {
                seg.buf.resize(seg.buf.len() + gap as usize, 0);
                seg.off += gap;
                self.stats.pad_bytes += gap as u64;
            } else {
                let crc =
                    encode_pad(seg.seq, seg.rec_idx, seg.prev_len, seg.prev_crc, t_key, size as u64, &mut seg.buf)?;
                seg.rec_idx += 1;
                seg.prev_len = size;
                seg.prev_crc = crc;
                seg.off += size;
                self.stats.pad_bytes += size as u64;
            }
        }
        if self.seg.as_ref().unwrap().off == data_end { self.close_seg(dev) } else { self.write_out(dev, true) }
    }
}

/// The directory period to use: `want`, clamped to `MAX_DIR_ENTRIES`, or 0
/// if a full directory record would take more than 1/16 of the data area.
fn dir_every_for(want: u16, seg_size: u32) -> u16 {
    let n = (want as usize).min(MAX_DIR_ENTRIES);
    let rec = REC_HDR_SIZE + dir_payload_len(n);
    if n == 0 || rec * 16 > (summary_off(seg_size) - DATA_OFF) as usize { 0 } else { n as u16 }
}

// ---------------------------------------------------------------------------
// Recorder
// ---------------------------------------------------------------------------

/// Owns a volume for writing. Single-threaded (SPEC.md §5 threading v1).
pub struct Recorder<D: BlockDev> {
    vol: Volume<D>,
    logs: Vec<LogWriter>,
    read_only: bool,
    /// Set by `power_fail`: no device writes until `resume`.
    halted: bool,
    max_lag_ns: i64,
    /// Wall time of the last frame appended (any log): "now" for lagging commits.
    latest_wall: i64,
    /// Pool volumes: who owns which zone, and what the allocator needs.
    pool: Option<Pool>,
}

impl<D: BlockDev> Recorder<D> {
    /// Recover all logs. Performs no device writes (I6).
    pub fn open(vol: Volume<D>, cfg: WriterConfig) -> Result<Self> {
        let table = if vol.is_pool() { Some(ZoneTable::probe(&vol)?) } else { None };
        let mut logs = (0..vol.superblock().logs.len() as u16)
            .map(|id| LogWriter::recover(&vol, id, &cfg, table.as_ref()))
            .collect::<Result<Vec<_>>>()?;
        let sb = vol.superblock();
        let members = sb.is_multi().then(|| Members {
            first_zone: sb.members.iter().map(|m| m.first_seg / sb.zone_segs).collect(),
            state: vol.member_states(),
            wear: vec![0; sb.members.len()],
        });
        // Where each log is, as far as the headers on the present members
        // know: its own newest header, and what the other logs' zones
        // remember of it (R3.17).
        let mut hints: Vec<LogHint> = logs
            .iter()
            .map(|l| LogHint { seq: l.next_seq - 1, rec_cum_ns: l.clock.rec_cum, epoch: l.clock.epoch })
            .collect();
        if let (Some(m), Some(t)) = (&members, &table) {
            for z in t.zones.iter().flatten() {
                for (h, known) in z.hdr.hints.iter().zip(hints.iter_mut()) {
                    known.seq = known.seq.max(h.seq);
                    known.rec_cum_ns = known.rec_cum_ns.max(h.rec_cum_ns);
                    known.epoch = known.epoch.max(h.epoch);
                }
            }
            // Mounted without a member (R7.29): a log's newest segments may
            // be on it. Resume past any sequence number they can have, in a
            // new zone and a new clock epoch.
            let missing = sb.members.iter().zip(&m.state).filter(|(_, s)| **s == MemberState::Missing);
            let missing: u64 = missing.map(|(mb, _)| mb.nsegs as u64).sum();
            if missing > 0 {
                for (l, h) in logs.iter_mut().zip(&hints) {
                    l.seg = None;
                    l.jump = Some(h.seq + 1 + missing);
                    l.clock.rec_cum = h.rec_cum_ns;
                    l.clock.epoch = h.epoch + 1;
                    l.clock.t_key = i64::MIN;
                }
            }
        }
        let pool = table.map(|table| Pool {
            table,
            policies: logs.iter().map(|l| l.policy).collect(),
            now: logs.iter().map(|l| l.clock.rec_cum).collect(),
            avoid: Vec::new(),
            taken: Vec::new(),
            shortfalls: vec![0; logs.len()],
            members,
            hints,
        });
        Ok(Recorder {
            vol,
            logs,
            read_only: false,
            halted: false,
            max_lag_ns: cfg.max_lag_ns,
            latest_wall: i64::MIN,
            pool,
        })
    }

    /// Pool volumes: the zone table and allocator inputs.
    pub fn pool(&self) -> Option<&Pool> {
        self.pool.as_ref()
    }

    /// Multi-card volumes: tell the allocator each member's wear, percent
    /// of life used (§10); guaranteed logs prefer the least worn (R4.8).
    pub fn set_member_wear(&mut self, wear: &[u8]) {
        if let Some(m) = self.pool.as_mut().and_then(|p| p.members.as_mut()) {
            for (w, v) in m.wear.iter_mut().zip(wear) {
                *w = *v;
            }
        }
    }

    /// The log's retention policy: the last one set, or recovered from the
    /// log's newest segment header; best effort for a log never written.
    pub fn policy(&self, log: u16) -> Option<Policy> {
        self.logs.get(log as usize).map(|l| l.policy)
    }

    /// Set a log's retention policy (pool volumes, R4.4). It is recorder
    /// configuration: it takes effect at the next zone the log or another
    /// log needs, and is written into the log's later segment headers.
    pub fn set_policy(&mut self, log: u16, policy: Policy) -> Result<()> {
        let Some(pool) = self.pool.as_mut() else {
            return Err(Error::InvalidArgument("retention policies need a pool volume".into()));
        };
        if matches!(policy, Policy::BestEffort { weight: 0, .. }) {
            return Err(Error::InvalidArgument("best-effort weight must be at least 1".into()));
        }
        let l = self.logs.get_mut(log as usize).ok_or_else(|| Error::InvalidArgument(format!("no log {log}")))?;
        l.policy = policy;
        pool.policies[log as usize] = policy;
        Ok(())
    }

    pub fn volume(&self) -> &Volume<D> {
        &self.vol
    }

    pub fn into_volume(self) -> Volume<D> {
        self.vol
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Whether [`Recorder::power_fail`] has halted writing.
    pub fn is_halted(&self) -> bool {
        self.halted
    }

    /// Writes are refused when the card is read-only or after `power_fail`.
    fn writable(&self) -> Result<()> {
        if self.read_only {
            Err(Error::WriteProtected)
        } else if self.halted {
            Err(Error::Halted)
        } else {
            Ok(())
        }
    }

    fn check<T>(&mut self, r: Result<T>) -> Result<T> {
        if matches!(r, Err(Error::WriteProtected)) {
            self.read_only = true;
        }
        r
    }

    /// Tracks known for a log (recovered from disk or set by the caller).
    pub fn tracks(&self, log: u16) -> &[Option<TrackInfo>] {
        self.logs.get(log as usize).map_or(&[], |l| &l.tracks)
    }

    /// Register or update a track. Writes an INFO record if it changed.
    pub fn set_track(&mut self, log: u16, track_id: u8, info: TrackInfo) -> Result<()> {
        self.writable()?;
        let Recorder { vol, logs, .. } = self;
        let l = logs.get_mut(log as usize).ok_or_else(|| Error::InvalidArgument(format!("no log {log}")))?;
        let r = l.set_track(vol.dev(), track_id, info);
        self.check(r)
    }

    /// Declare a clock discontinuity before the log's next frame (§8): it is
    /// flagged `CLOCK_DISCONT` and the step to it adds no recorded duration.
    pub fn mark_discont(&mut self, log: u16) {
        if let Some(l) = self.logs.get_mut(log as usize) {
            l.force_discont = true;
        }
    }

    /// Append a frame. Returns where its first fragment went; it is durable
    /// after the next successful [`Recorder::commit`].
    pub fn append(&mut self, log: u16, frame: &Frame) -> Result<RecordRef> {
        self.writable()?;
        self.latest_wall = frame.wall_ns;
        let Recorder { vol, logs, pool, .. } = self;
        if let Some(p) = pool.as_mut() {
            p.sync_members(vol);
        }
        let l = logs.get_mut(log as usize).ok_or_else(|| Error::InvalidArgument(format!("no log {log}")))?;
        if let Some(floor) = l.jump.as_mut() {
            // Past anything written before now, whatever the headers knew:
            // a log opens far fewer than 2^20 segments a second.
            *floor = (*floor).max(((frame.wall_ns.max(0) as u64) / 1_000_000_000) << 20);
        }
        let r = l.append(vol.dev(), frame, pool.as_mut());
        // Zones the log moved into are reclaimed for whoever owned them:
        // their summaries still held must not be written there.
        for gone in pool.iter_mut().flat_map(|p| p.taken.drain(..)) {
            for l in logs.iter_mut() {
                l.held_summaries.retain(|(i, _, _, _)| !gone.contains(i));
                l.dir_hist.retain(|e| !gone.contains(&e.seg_idx));
            }
        }
        self.check(r)
    }

    /// Commit: write every log's buffered data and flush once. With lagging
    /// commits (`WriterConfig::max_lag_ns` > 0, R6.8) a log's partial last
    /// block stays in RAM while its records are younger than `max_lag`, so
    /// the newest records of a log may not be durable yet:
    /// [`LogPosition::durable`] says how far each log is. [`Recorder::sync`]
    /// makes everything durable.
    pub fn commit(&mut self) -> Result<()> {
        let lag = (self.max_lag_ns > 0).then_some((self.latest_wall, self.max_lag_ns));
        self.commit_with(lag)
    }

    /// Make everything appended so far durable: pad every log, write, one flush.
    pub fn sync(&mut self) -> Result<()> {
        self.commit_with(None)
    }

    fn commit_with(&mut self, lag: Option<(i64, i64)>) -> Result<()> {
        self.writable()?;
        let Recorder { vol, logs, .. } = self;
        let mut r = Ok(());
        for l in logs.iter_mut() {
            r = l.commit_prepare(vol.dev(), lag);
            if r.is_err() {
                break;
            }
        }
        if r.is_ok() {
            r = vol.dev().flush().map_err(Error::from);
        }
        if r.is_ok() {
            for l in logs.iter_mut() {
                l.stats.commits += 1;
                l.durable = l.written();
                r = l.write_summaries(vol.dev());
                if r.is_err() {
                    break;
                }
            }
        }
        self.check(r)
    }

    /// Optional hook for an imminent power failure (SPEC R6.7), for boards
    /// with a power-fail signal and some hold-up time. Makes everything
    /// appended so far durable with the least device work, then halts:
    /// per log, pad and write the buffered remainder (less than one chunk plus
    /// a pad unit), then one flush. It opens no segment and writes no summary
    /// (those stay held). Every log and the flush are attempted even if a
    /// log's write fails; the first error is returned.
    ///
    /// Afterwards `append`, `set_track` and `commit` fail with
    /// [`Error::Halted`] without touching the device, so nothing is in
    /// flight when the supply collapses. If power holds after all, call
    /// [`Recorder::resume`]. Correctness never depends on this call: a cut
    /// without it, or during it, is an ordinary crash.
    pub fn power_fail(&mut self) -> Result<()> {
        if self.read_only {
            return Err(Error::WriteProtected);
        }
        if self.halted {
            return Ok(());
        }
        self.halted = true;
        let Recorder { vol, logs, .. } = self;
        let mut first_err = None;
        for l in logs.iter_mut() {
            match l.commit_prepare(vol.dev(), None) {
                Ok(()) => {}
                Err(Error::WriteProtected) => return self.check(Err(Error::WriteProtected)),
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        if let Err(e) = vol.dev().flush() {
            first_err.get_or_insert(e.into());
        }
        match first_err {
            Some(e) => Err(e),
            None => {
                for l in logs.iter_mut() {
                    l.stats.commits += 1;
                    l.durable = l.written();
                }
                Ok(())
            }
        }
    }

    /// Resume writing after a [`Recorder::power_fail`] that was a false
    /// alarm. Held summaries are written by the next commit.
    pub fn resume(&mut self) {
        self.halted = false;
    }

    /// Clean shutdown: commit, then flush once more so the summaries of
    /// segments closed in the last interval are durable too.
    pub fn close(mut self) -> Result<Volume<D>> {
        self.sync()?;
        self.vol.dev().flush()?;
        Ok(self.vol)
    }

    pub fn stats(&self, log: u16) -> WriterStats {
        let mut s = self.logs.get(log as usize).map_or_else(WriterStats::default, |l| l.stats);
        // Counted where the allocator decides, for the log that lost footage.
        s.retention_shortfalls = self.pool.as_ref().and_then(|p| p.shortfalls.get(log as usize)).copied().unwrap_or(0);
        s
    }

    pub fn total_stats(&self) -> WriterStats {
        let mut t = WriterStats::default();
        for id in 0..self.logs.len() as u16 {
            let s = self.stats(id);
            t.payload_bytes += s.payload_bytes;
            t.device_bytes += s.device_bytes;
            t.pad_bytes += s.pad_bytes;
            t.frames += s.frames;
            t.commits = t.commits.max(s.commits);
            t.segments_closed += s.segments_closed;
            t.abandoned_segments += s.abandoned_segments;
            t.barrier_flushes += s.barrier_flushes;
            t.dropped_bytes += s.dropped_bytes;
            t.zones_entered += s.zones_entered;
            t.retention_shortfalls += s.retention_shortfalls;
        }
        t
    }

    pub fn position(&self, log: u16) -> Option<LogPosition> {
        self.logs.get(log as usize).map(LogWriter::position)
    }
}
