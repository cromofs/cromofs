//! Write path and commit (SPEC.md §5–§7).
//!
//! [`Recorder`] owns a volume and one [`LogWriter`] per log. Producers call
//! [`Recorder::append`]; [`Recorder::commit`] pads every log to the pad unit,
//! writes buffered data and issues a single device flush. Opening a recorder
//! performs recovery (§7) without writing anything (I6).

use std::collections::VecDeque;
use std::io;

use cromo_format::{
    BLOCK_SIZE, DATA_OFF, DirEntry, FType, MAX_DIR_ENTRIES, MAX_RAPS, MAX_TRACKS, PAD_TRACK, Ptr, REC_ALIGN,
    REC_HDR_SIZE, RapEntry, RecordHeader, SegHeader, Summary, TrackInfo, TrackPtrs, align_up, dir_payload_len,
    encode_dir, encode_pad, encode_record, hdr_crc_of, rflags, sflags, summary_off,
};

use crate::dev::BlockDev;
use crate::recover::{VERIFY_WINDOW, find_head};
use crate::volume::{Error, Result, SegProbe, Volume, scan_segment};

/// Backward wall-clock steps up to this are clamped; larger ones start a new epoch (§8).
pub const CLOCK_BACKSTEP_NS: i64 = 2_000_000_000;
/// Forward jumps beyond this are flagged `CLOCK_DISCONT` (§8).
pub const CLOCK_FWD_JUMP_NS: i64 = 60_000_000_000;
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
}

/// Default directory period: 128 entries make a 5 KiB record, so a cold
/// index build reads one 12 KiB block run per 128 segments (0.5 GiB at 4 MiB).
pub const DEFAULT_DIR_EVERY: u16 = 128;

impl Default for WriterConfig {
    fn default() -> Self {
        WriterConfig { chunk: 256 * 1024, dir_every: DEFAULT_DIR_EVERY }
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
}

// ---------------------------------------------------------------------------
// Clock (§8)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct Clock {
    /// `i64::MIN` until the first frame.
    t_key: i64,
    epoch: u32,
}

impl Clock {
    fn new() -> Self {
        Clock { t_key: i64::MIN, epoch: 0 }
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
}

pub(crate) struct LogWriter {
    log_id: u16,
    nsegs: u32,
    /// Byte offset of the log's segment 0 on the device.
    base: u64,
    seg_size: u32,
    pad: u32,
    data_end: u32,
    vol_uuid: [u8; 16],
    chunk: usize,

    seg: Option<OpenSeg>,
    next_idx: u32,
    next_seq: u64,

    tracks: Vec<Option<TrackInfo>>,
    ptrs: Vec<TrackPtrs>,
    clock: Clock,
    consecutive_abandons: u32,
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
}

impl LogWriter {
    fn seg_dev_off(&self, idx: u32) -> u64 {
        self.base + idx as u64 * self.seg_size as u64
    }

    fn position(&self) -> LogPosition {
        LogPosition {
            open: self.seg.as_ref().map(|s| (s.idx, s.seq)),
            offset: self.seg.as_ref().map_or(0, |s| s.off),
            next_idx: self.next_idx,
            next_seq: self.next_seq,
            epoch: self.clock.epoch,
        }
    }

    /// Recover writer state from the device (§7). Performs no writes.
    fn recover<D: BlockDev>(vol: &Volume<D>, log_id: u16, cfg: &WriterConfig) -> Result<Self> {
        let sb = vol.superblock();
        let l = vol.log(log_id)?;
        let mut w = LogWriter {
            log_id,
            nsegs: l.nsegs,
            base: l.first_seg as u64 * sb.seg_size as u64,
            seg_size: sb.seg_size,
            pad: sb.pad_unit,
            data_end: summary_off(sb.seg_size),
            vol_uuid: sb.vol_uuid,
            chunk: align_up(cfg.chunk.max(sb.pad_unit as usize) as u64, sb.pad_unit as u64) as usize,
            seg: None,
            next_idx: 0,
            next_seq: 1,
            tracks: Vec::new(),
            ptrs: Vec::new(),
            clock: Clock::new(),
            consecutive_abandons: 0,
            held_summaries: Vec::new(),
            dir_every: dir_every_for(cfg.dir_every, sb.seg_size),
            dir_hist: VecDeque::new(),
            stats: WriterStats::default(),
        };
        let Some(head) = find_head(vol, log_id)? else { return Ok(w) };
        let (idx, hdr) = (head.idx, head.hdr);
        w.next_idx = (idx + 1) % w.nsegs;
        w.next_seq = hdr.seg_seq + 1;
        w.ptrs = hdr.tracks.clone();
        w.clock = Clock { t_key: hdr.t_first, epoch: hdr.epoch };

        let seg = match vol.read_segment(log_id, idx) {
            Ok(b) => b,
            // Unreadable head: start fresh in the next segment.
            Err(_) => {
                w.recover_tracks_from(vol, (idx + w.nsegs - 1) % w.nsegs, hdr.seg_seq - 1);
                return Ok(w);
            }
        };
        let scan = scan_segment(&seg, hdr.seg_seq);
        w.absorb_records(&seg, &scan.records, idx, hdr.seg_seq);
        if w.tracks.iter().all(Option::is_none) {
            w.recover_tracks_from(vol, (idx + w.nsegs - 1) % w.nsegs, hdr.seg_seq - 1);
        }

        let complete = scan.end == w.data_end && vol.read_summary(log_id, idx, hdr.seg_seq, hdr.crc)?.is_some();
        w.seed_dir(vol, idx, hdr.seg_seq, complete);
        if complete {
            return Ok(w);
        }
        // Resume within the head segment. The block containing `end` holds no
        // committed data (commits end on pad boundaries), so re-emitting its
        // valid prefix in the next write is safe (I4).
        let end = scan.end;
        let buf_off = end & !(w.pad - 1);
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
            buf: seg[buf_off as usize..end as usize].to_vec(),
            rec_idx: scan.records.len() as u32,
            prev_len: last.map_or(0, |r| r.hdr.size_on_disk() as u32),
            prev_crc: last.map_or(hdr_crc_of(&seg[..BLOCK_SIZE]), |r| r.hdr_crc),
            raps,
            hdr_epoch: hdr.epoch,
            hdr_t_first: hdr.t_first,
            hdr_crc: hdr.crc,
        });
        Ok(w)
    }

    /// Directory entries for the segments before the head, read from disk, so
    /// directories stay complete across writer restarts. (What was readable
    /// after a restart without a power cut may still sit in the device cache;
    /// the barrier flush before the next directory makes it durable.)
    fn seed_dir<D: BlockDev>(&mut self, vol: &Volume<D>, head_idx: u32, head_seq: u64, head_closed: bool) {
        if self.dir_every == 0 {
            return;
        }
        let back = (self.dir_every as u64).min(self.nsegs as u64 - 1);
        let last = if head_closed { head_seq } else { head_seq - 1 };
        let first = (head_seq + 1).saturating_sub(back).max(1);
        for seq in first..=last {
            let idx = ((head_idx as u64 + self.nsegs as u64 - (head_seq - seq)) % self.nsegs as u64) as u32;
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
    fn recover_tracks_from<D: BlockDev>(&mut self, vol: &Volume<D>, idx: u32, seq: u64) {
        if seq == 0 {
            return;
        }
        if let Ok(SegProbe::Cur(h)) = vol.probe(self.log_id, idx) {
            if h.seg_seq == seq {
                if let Ok(seg) = vol.read_segment(self.log_id, idx) {
                    let scan = scan_segment(&seg, seq);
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
        let Some(seg) = self.seg.as_mut() else { return Ok(()) };
        let n = if force {
            debug_assert_eq!(seg.buf.len() % self.pad as usize, 0);
            seg.buf.len()
        } else {
            seg.buf.len() / self.chunk * self.chunk
        };
        if n == 0 {
            return Ok(());
        }
        let off = self.base + seg.idx as u64 * self.seg_size as u64 + seg.buf_off as u64;
        let mut res = dev.write_at(&seg.buf[..n], off);
        if matches!(&res, Err(e) if e.kind() != io::ErrorKind::ReadOnlyFilesystem) {
            res = dev.write_at(&seg.buf[..n], off); // retry once
        }
        match res {
            Ok(()) => {
                seg.buf.drain(..n);
                seg.buf_off += n as u32;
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
        self.next_idx = (seg.idx + 1) % self.nsegs;
        self.next_seq = seg.seq + 1;
        self.consecutive_abandons += 1;
        if self.consecutive_abandons > VERIFY_WINDOW {
            return Err(Error::DeviceFailed(format!(
                "log {}: {} consecutive segments failed to write",
                self.log_id, self.consecutive_abandons
            )));
        }
        Ok(())
    }

    /// Open the next segment: header + INFO for every known track.
    fn open_seg<D: BlockDev>(&mut self, dev: &D) -> Result<()> {
        debug_assert!(self.seg.is_none());
        // Ring wrapped within one commit interval: the held summary is moot.
        let idx = self.next_idx;
        self.held_summaries.retain(|(i, _, _, _)| *i != idx);
        // This overwrites the segment one lap back: forget it.
        let gone = self.next_seq.saturating_sub(self.nsegs as u64);
        self.dir_hist.retain(|e| e.seg_seq > gone);
        let hdr = SegHeader {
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
        };
        let block = hdr.encode()?;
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
        });
        // Header barrier (§6): write the header block alone and flush before
        // any data goes into the segment. Otherwise a crash could keep new
        // data chunks but lose the new header, leaving the old header and
        // summary describing records that were partly overwritten. Costs one
        // flush per segment, no extra bytes.
        self.write_out(dev, true)?;
        if self.seg.is_none() {
            return Ok(()); // abandoned; the caller opens the next segment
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
            self.next_idx = (idx + 1) % self.nsegs;
            self.next_seq = seq + 1;
            self.stats.segments_closed += 1;
        }
        Ok(())
    }

    /// Ensure there is an open segment with room for a header plus at least
    /// one aligned payload unit.
    fn ensure_room<D: BlockDev>(&mut self, dev: &D) -> Result<()> {
        loop {
            if self.seg.is_none() {
                self.open_seg(dev)?;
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

    fn append<D: BlockDev>(&mut self, dev: &D, f: &Frame) -> Result<RecordRef> {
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
        let (t_key, discont) = self.clock.tick(f.wall_ns);
        let mut rest = f.data;
        let mut first = true;
        let mut rref = None;
        loop {
            self.ensure_room(dev)?;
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
            if first {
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

    fn commit_prepare<D: BlockDev>(&mut self, dev: &D) -> Result<()> {
        let pad = self.pad;
        let data_end = self.data_end;
        let t_key = self.clock.t_key;
        let Some(seg) = self.seg.as_mut() else { return Ok(()) };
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
}

impl<D: BlockDev> Recorder<D> {
    /// Recover all logs. Performs no device writes (I6).
    pub fn open(vol: Volume<D>, cfg: WriterConfig) -> Result<Self> {
        let logs = (0..vol.superblock().logs.len() as u16)
            .map(|id| LogWriter::recover(&vol, id, &cfg))
            .collect::<Result<Vec<_>>>()?;
        Ok(Recorder { vol, logs, read_only: false, halted: false })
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

    /// Append a frame. Returns where its first fragment went; it is durable
    /// after the next successful [`Recorder::commit`].
    pub fn append(&mut self, log: u16, frame: &Frame) -> Result<RecordRef> {
        self.writable()?;
        let Recorder { vol, logs, .. } = self;
        let l = logs.get_mut(log as usize).ok_or_else(|| Error::InvalidArgument(format!("no log {log}")))?;
        let r = l.append(vol.dev(), frame);
        self.check(r)
    }

    /// Make everything appended so far durable: pad every log, write, one flush.
    pub fn commit(&mut self) -> Result<()> {
        self.writable()?;
        let Recorder { vol, logs, .. } = self;
        let mut r = Ok(());
        for l in logs.iter_mut() {
            r = l.commit_prepare(vol.dev());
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
            match l.commit_prepare(vol.dev()) {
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
        self.commit()?;
        self.vol.dev().flush()?;
        Ok(self.vol)
    }

    pub fn stats(&self, log: u16) -> WriterStats {
        self.logs.get(log as usize).map_or_else(WriterStats::default, |l| l.stats)
    }

    pub fn total_stats(&self) -> WriterStats {
        let mut t = WriterStats::default();
        for l in &self.logs {
            let s = l.stats;
            t.payload_bytes += s.payload_bytes;
            t.device_bytes += s.device_bytes;
            t.pad_bytes += s.pad_bytes;
            t.frames += s.frames;
            t.commits = t.commits.max(s.commits);
            t.segments_closed += s.segments_closed;
            t.abandoned_segments += s.abandoned_segments;
            t.dropped_bytes += s.dropped_bytes;
        }
        t
    }

    pub fn position(&self, log: u16) -> Option<LogPosition> {
        self.logs.get(log as usize).map(LogWriter::position)
    }
}
