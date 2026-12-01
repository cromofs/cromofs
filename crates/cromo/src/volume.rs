//! Volume creation (mkfs), superblock discovery, and read-only segment
//! inspection: header probing (§7.1) and record scanning (§7.2 step 4).

use std::io;

use cromo_format::{
    BLOCK_SIZE, DATA_OFF, DirEntry, FType, FormatError, LogDesc, MAX_SEG_SIZE, MIN_SEG_SIZE, REC_HDR_SIZE,
    RecordHeader, SegHeader, Summary, Superblock, align_up, decode_dir, dir_payload_len, hdr_crc_of, rflags,
    summary_off,
};

use crate::dev::BlockDev;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("format error: {0}")]
    Format(#[from] FormatError),
    #[error("no valid CromoFS superblock found")]
    NoSuperblock,
    #[error("{0}")]
    Geometry(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("device is write-protected (card end of life?); volume is read-only")]
    WriteProtected,
    #[error("device failed: {0}")]
    DeviceFailed(String),
    #[error("recorder halted by power_fail")]
    Halted,
}

pub type Result<T> = std::result::Result<T, Error>;

// ---------------------------------------------------------------------------
// mkfs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MkfsOptions {
    pub seg_size: u32,
    pub pad_unit: u32,
    /// (name, weight). Segments are split between logs in proportion to weight.
    pub logs: Vec<(String, u32)>,
    /// Issue a discard over all log segments (FTL hint; best effort).
    pub discard: bool,
    pub vol_uuid: [u8; 16],
    pub created_ns: u64,
    /// Pool volume (§4): segments per zone. 0 = every log gets a fixed range
    /// by weight. In a pool, weights are unused: retention is the recorder's
    /// policy ([`crate::Recorder::set_policy`]).
    pub zone_segs: u32,
}

impl MkfsOptions {
    /// Defaults from SPEC.md §0/§2: 4 MiB segments, 4 KiB pad, log 0 = sub
    /// video (39%), log 1 = main video (58%), log 2 = audio (3%).
    pub fn new(vol_uuid: [u8; 16], created_ns: u64) -> Self {
        MkfsOptions {
            seg_size: 4 << 20,
            pad_unit: 4096,
            logs: vec![("sub".into(), 39), ("main".into(), 58), ("audio".into(), 3)],
            discard: false,
            vol_uuid,
            created_ns,
            zone_segs: 0,
        }
    }
}

/// Compute the superblock for a device of `dev_bytes` without writing.
pub fn plan(dev_bytes: u64, opt: &MkfsOptions) -> Result<Superblock> {
    let seg = opt.seg_size as u64;
    let total = dev_bytes / seg;
    let nlogs = opt.logs.len() as u64;
    if nlogs == 0 {
        return Err(Error::Geometry("at least one log is required".into()));
    }
    // SB0 + SB1 + ≥2 segments per log.
    if total < 2 + 2 * nlogs {
        return Err(Error::Geometry(format!("device too small: {total} segments of {seg} bytes")));
    }
    let avail = total - 2;
    if opt.zone_segs > 0 {
        let logs = opt.logs.iter().enumerate();
        let logs = logs.map(|(i, (name, _))| LogDesc { log_id: i as u16, first_seg: 0, nsegs: 0, name: name.clone() });
        let sb = Superblock {
            vol_uuid: opt.vol_uuid,
            pad_unit: opt.pad_unit,
            seg_size: opt.seg_size,
            dev_bytes,
            created_ns: opt.created_ns,
            compat: 0,
            logs: logs.collect(),
            zone_segs: opt.zone_segs,
        };
        if (sb.nzones() as u64) < 2 * nlogs {
            return Err(Error::Geometry(format!(
                "{} zones of {} segments: {nlogs} logs need at least {}",
                sb.nzones(),
                opt.zone_segs,
                2 * nlogs
            )));
        }
        sb.validate()?;
        return Ok(sb);
    }
    let wsum: u64 = opt.logs.iter().map(|(_, w)| *w as u64).sum();
    if wsum == 0 {
        return Err(Error::Geometry("log weights sum to zero".into()));
    }
    // By weight, but no log below the minimum of 2 segments (a small share
    // of a small device); the heaviest log takes the rounding either way.
    let mut counts: Vec<u64> = opt.logs.iter().map(|(_, w)| (avail * *w as u64 / wsum).max(2)).collect();
    let heaviest = (0..opt.logs.len()).max_by_key(|&i| opt.logs[i].1).unwrap();
    let others: u64 = counts.iter().sum::<u64>() - counts[heaviest];
    counts[heaviest] = avail.saturating_sub(others);
    let mut logs = Vec::new();
    let mut next = 1u64;
    for (i, ((name, _), n)) in opt.logs.iter().zip(&counts).enumerate() {
        if *n < 2 {
            return Err(Error::Geometry(format!("log '{name}' would get {n} segments (min 2)")));
        }
        let n32 = u32::try_from(*n).map_err(|_| Error::Geometry("too many segments".into()))?;
        logs.push(LogDesc { log_id: i as u16, first_seg: next as u32, nsegs: n32, name: name.clone() });
        next += n;
    }
    let sb = Superblock {
        vol_uuid: opt.vol_uuid,
        pad_unit: opt.pad_unit,
        seg_size: opt.seg_size,
        dev_bytes,
        created_ns: opt.created_ns,
        compat: 0,
        logs,
        zone_segs: 0,
    };
    sb.validate()?;
    Ok(sb)
}

/// Format `dev`. Writes the two superblocks, and zeroes areas where other
/// tools look for partition tables / filesystem signatures (rest of the
/// first 64 KiB, and the unused tail past the last whole segment — where a
/// backup GPT lives) so nothing "repairs" the device over SB0, and the
/// places where an earlier format's backup superblock may lie. Log segments
/// are otherwise not touched (optional discard aside): stale data from
/// earlier formats is rejected at mount by `vol_uuid`.
pub fn mkfs<D: BlockDev>(dev: &D, opt: &MkfsOptions) -> Result<Superblock> {
    let sb = plan(dev.size(), opt)?;
    let seg = sb.seg_size as u64;
    if opt.discard {
        if sb.is_pool() {
            let _ = dev.discard(seg, sb.data_segs() * seg);
        }
        for l in &sb.logs {
            let _ = dev.discard(l.first_seg as u64 * seg, l.nsegs as u64 * seg);
        }
    }
    let sector = cromo_format::SECTOR_SIZE as u64;
    zero_range(dev, BLOCK_SIZE as u64, 64 * 1024 - BLOCK_SIZE as u64)?;
    let tail = (sb.sb1_seg() + 1) * seg;
    zero_range(dev, tail, (dev.size() - tail) / sector * sector)?;
    // A backup superblock of an earlier format with another segment size
    // sits elsewhere, and would be found if SB0 were ever lost: erase the
    // block where each legal segment size puts it.
    let mut s = MIN_SEG_SIZE as u64;
    while s <= MAX_SEG_SIZE as u64 {
        if dev.size() / s >= 2 {
            zero_range(dev, (dev.size() / s - 1) * s, BLOCK_SIZE as u64)?;
        }
        s *= 2;
    }
    let block = sb.encode()?;
    dev.write_at(&block[..], 0)?;
    dev.write_at(&block[..], sb.sb1_seg() * seg)?;
    dev.flush()?;
    Ok(sb)
}

fn zero_range<D: BlockDev>(dev: &D, mut off: u64, mut len: u64) -> Result<()> {
    const CHUNK: u64 = 1 << 20;
    let zeros = vec![0u8; CHUNK.min(len) as usize];
    while len > 0 {
        let n = CHUNK.min(len);
        dev.write_at(&zeros[..n as usize], off)?;
        off += n;
        len -= n;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Volume
// ---------------------------------------------------------------------------

/// Where the superblock was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SbSource {
    Primary,
    Backup,
}

/// Classification of a segment header probe (§7.1).
#[derive(Debug)]
pub enum SegProbe {
    /// Valid header for this volume, log and position.
    Cur(SegHeader),
    /// Readable but not a current header (never written, old format, garbage).
    None,
    /// I/O error.
    Err(io::Error),
}

pub struct Volume<D: BlockDev> {
    dev: D,
    sb: Superblock,
    sb_source: SbSource,
}

impl<D: BlockDev> Volume<D> {
    /// Read the superblock: SB0 at offset 0, else SB1 found by probing every
    /// legal segment size for "start of the last whole segment".
    pub fn open(dev: D) -> Result<Self> {
        let size = dev.size();
        let mut b = vec![0u8; BLOCK_SIZE];
        let accept = |sb: Superblock| -> Option<Superblock> { (sb.dev_bytes <= size).then_some(sb) };

        if size >= BLOCK_SIZE as u64 && dev.read_at(&mut b, 0).is_ok() {
            if let Some(sb) = Superblock::decode(&b).ok().and_then(accept) {
                return Ok(Volume { dev, sb, sb_source: SbSource::Primary });
            }
        }
        let mut s = MIN_SEG_SIZE as u64;
        while s <= MAX_SEG_SIZE as u64 {
            // SB1 is at the start of the last whole segment of the device as
            // formatted; assumes the device size hasn't changed since mkfs.
            if size / s >= 4 {
                let off = (size / s - 1) * s;
                if dev.read_at(&mut b, off).is_ok() {
                    if let Some(sb) = Superblock::decode(&b).ok().and_then(accept) {
                        if sb.seg_size as u64 == s && sb.sb1_seg() * s == off {
                            return Ok(Volume { dev, sb, sb_source: SbSource::Backup });
                        }
                    }
                }
            }
            s *= 2;
        }
        Err(Error::NoSuperblock)
    }

    pub fn superblock(&self) -> &Superblock {
        &self.sb
    }

    pub fn sb_source(&self) -> SbSource {
        self.sb_source
    }

    pub fn dev(&self) -> &D {
        &self.dev
    }

    /// Where audio goes when nothing says otherwise (R4.1): track 0 of the
    /// log named `audio`; on a volume without one, track 1 of log 0.
    pub fn audio_default(&self) -> (u16, u8) {
        self.sb.logs.iter().find(|l| l.name == "audio").map_or((0, 1), |l| (l.log_id, 0))
    }

    pub fn log(&self, log_id: u16) -> Result<&LogDesc> {
        self.sb.logs.get(log_id as usize).ok_or_else(|| Error::Geometry(format!("no log {log_id}")))
    }

    pub fn is_pool(&self) -> bool {
        self.sb.is_pool()
    }

    /// Size of `log_id`'s segment index space: its ring, or in a pool volume
    /// the whole data area (which the logs share).
    pub fn idx_space(&self, log_id: u16) -> Result<u32> {
        let l = self.log(log_id)?;
        Ok(if self.sb.is_pool() { self.sb.data_segs() as u32 } else { l.nsegs })
    }

    /// Byte offset of segment `idx` of log `log_id`. In a pool volume `idx`
    /// counts from the start of the data area, for every log.
    pub fn seg_offset(&self, log_id: u16, idx: u32) -> Result<u64> {
        let l = self.log(log_id)?;
        if idx >= self.idx_space(log_id)? {
            return Err(Error::Geometry(format!("segment {idx} out of range for log {log_id}")));
        }
        let first = if self.sb.is_pool() { 1 } else { l.first_seg as u64 };
        Ok((first + idx as u64) * self.sb.seg_size as u64)
    }

    /// Pool volumes: the header at data-area index `idx` if it is a valid
    /// header of this volume for that position, whichever log wrote it.
    pub fn probe_any(&self, idx: u32) -> Option<SegHeader> {
        let off = self.seg_offset(0, idx).ok()?;
        let mut b = vec![0u8; BLOCK_SIZE];
        self.dev.read_at(&mut b, off).ok()?;
        let h = SegHeader::decode(&b).ok()?;
        (h.vol_uuid == self.sb.vol_uuid && h.seg_idx == idx && (h.log_id as usize) < self.sb.logs.len()).then_some(h)
    }

    /// Probe and classify one segment header.
    pub fn probe(&self, log_id: u16, idx: u32) -> Result<SegProbe> {
        let off = self.seg_offset(log_id, idx)?;
        let mut b = vec![0u8; BLOCK_SIZE];
        if let Err(e) = self.dev.read_at(&mut b, off) {
            return Ok(SegProbe::Err(e));
        }
        Ok(match SegHeader::decode(&b) {
            Ok(h) if h.vol_uuid == self.sb.vol_uuid && h.log_id == log_id && h.seg_idx == idx => SegProbe::Cur(h),
            _ => SegProbe::None,
        })
    }

    /// Read a whole segment.
    pub fn read_segment(&self, log_id: u16, idx: u32) -> Result<Vec<u8>> {
        let off = self.seg_offset(log_id, idx)?;
        let mut buf = vec![0u8; self.sb.seg_size as usize];
        self.dev.read_at(&mut buf, off)?;
        Ok(buf)
    }

    /// Read segment `idx`'s header and, if it is the first record, its
    /// directory (§7.5), in one read sized for `max_entries`. Returns the
    /// header if it is current and carries `seg_seq`, and the entries if the
    /// directory record is valid (CRCs, chain, and it fits the read).
    pub fn read_dir(
        &self,
        log_id: u16,
        idx: u32,
        seg_seq: u64,
        max_entries: usize,
    ) -> Result<Option<(SegHeader, Option<Vec<DirEntry>>)>> {
        let off = self.seg_offset(log_id, idx)?;
        let want = DATA_OFF as u64 + (REC_HDR_SIZE + dir_payload_len(max_entries)) as u64;
        let len = align_up(want, BLOCK_SIZE as u64).min(summary_off(self.sb.seg_size) as u64) as usize;
        let mut b = vec![0u8; len];
        if self.dev.read_at(&mut b, off).is_err() {
            return Ok(None);
        }
        let hdr = match SegHeader::decode(&b[..BLOCK_SIZE]) {
            Ok(h)
                if h.vol_uuid == self.sb.vol_uuid && h.log_id == log_id && h.seg_idx == idx && h.seg_seq == seg_seq =>
            {
                h
            }
            _ => return Ok(None),
        };
        let o = DATA_OFF as usize;
        let entries = RecordHeader::decode(&b[o..o + REC_HDR_SIZE]).ok().and_then(|r| {
            let p = o + REC_HDR_SIZE;
            let ok = r.ftype == FType::Dir
                && r.seg_seq == seg_seq
                && r.rec_idx == 0
                && r.flags & rflags::FRAG_MASK == 0
                && r.prev_crc == hdr_crc_of(&b[..BLOCK_SIZE])
                && p + r.len as usize <= b.len()
                && r.verify_payload(&b[p..p + r.len as usize]);
            if ok { decode_dir(&b[p..p + r.len as usize]).ok() } else { None }
        });
        Ok(Some((hdr, entries)))
    }

    /// Read and decode a segment's summary, if it belongs to the header with
    /// `seg_seq` and CRC `hdr_crc` (a summary from a previous format or lap
    /// with the same seq doesn't).
    pub fn read_summary(&self, log_id: u16, idx: u32, seg_seq: u64, hdr_crc: u32) -> Result<Option<Summary>> {
        let off = self.seg_offset(log_id, idx)? + summary_off(self.sb.seg_size) as u64;
        let mut b = vec![0u8; BLOCK_SIZE];
        self.dev.read_at(&mut b, off)?;
        Ok(Summary::decode(&b).ok().filter(|s| s.seg_seq == seg_seq && s.hdr_crc == hdr_crc))
    }
}

// ---------------------------------------------------------------------------
// Record scanning
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanStop {
    /// Reached the end of the data area: the segment is full.
    Full,
    /// Header missing or invalid (never written past here, or torn).
    BadHeader,
    /// Header from another lap of the ring.
    SeqMismatch,
    /// `rec_idx` out of sequence.
    IdxMismatch,
    /// Record would extend past the data area.
    Overflow,
    /// Payload CRC mismatch (torn or corrupt).
    BadPayload,
    /// `prev_crc` doesn't match the previous record: stale data from before a crash.
    ChainMismatch,
}

#[derive(Debug, Clone)]
pub struct ScannedRecord {
    pub offset: u32,
    pub hdr: RecordHeader,
    /// This record's header CRC (the next record's `prev_crc`).
    pub hdr_crc: u32,
}

#[derive(Debug, Clone)]
pub struct SegmentScan {
    pub records: Vec<ScannedRecord>,
    /// Offset just past the last valid record.
    pub end: u32,
    pub stop: ScanStop,
}

/// Scan a segment's data area, accepting the longest valid chain of records
/// (§7.2 step 4). `seg` is the whole segment; `pad` is the volume's pad unit.
///
/// Where a record is invalid, the chain may continue at the next pad
/// boundary (R7.5): a writer that resumed after a crash starts there, so as
/// not to rewrite a block that may already be durable. The record there
/// must chain to the last valid one like any other.
pub fn scan_segment_padded(seg: &[u8], seg_seq: u64, pad: u32) -> SegmentScan {
    let seg_size = seg.len() as u32;
    let data_end = summary_off(seg_size);
    let mut off = DATA_OFF;
    let mut records: Vec<ScannedRecord> = Vec::new();
    // The first record chains to the segment header's CRC.
    let mut prev_crc = hdr_crc_of(&seg[..BLOCK_SIZE]);
    // One record at `at`, if valid as the next of the chain.
    let record_at = |at: u32, n: usize, prev_crc: u32| -> std::result::Result<(RecordHeader, u64), ScanStop> {
        if data_end - at < REC_HDR_SIZE as u32 {
            return Err(ScanStop::Full);
        }
        let o = at as usize;
        let hdr = RecordHeader::decode(&seg[o..o + REC_HDR_SIZE]).map_err(|_| ScanStop::BadHeader)?;
        if hdr.seg_seq != seg_seq {
            return Err(ScanStop::SeqMismatch);
        }
        if hdr.rec_idx as usize != n {
            return Err(ScanStop::IdxMismatch);
        }
        if hdr.prev_crc != prev_crc {
            return Err(ScanStop::ChainMismatch);
        }
        let size = hdr.size_on_disk();
        if at as u64 + size > data_end as u64 {
            return Err(ScanStop::Overflow);
        }
        let p = o + REC_HDR_SIZE;
        if !hdr.verify_payload(&seg[p..p + hdr.len as usize]) {
            return Err(ScanStop::BadPayload);
        }
        Ok((hdr, size))
    };
    let stop = loop {
        let (at, found) = match record_at(off, records.len(), prev_crc) {
            Ok(r) => (off, Ok(r)),
            Err(ScanStop::Full) => break ScanStop::Full,
            Err(stop) => {
                // After a resume: the next record is at the pad boundary.
                let next = align_up(off as u64, pad as u64) as u32;
                if next == off {
                    break stop;
                }
                match record_at(next, records.len(), prev_crc) {
                    Ok(r) => (next, Ok(r)),
                    // Nothing can follow the gap: the segment is full.
                    Err(ScanStop::Full) => break ScanStop::Full,
                    Err(_) => (off, Err(stop)),
                }
            }
        };
        let (hdr, size) = match found {
            Ok(r) => r,
            Err(stop) => break stop,
        };
        let o = at as usize;
        let hdr_crc = hdr_crc_of(&seg[o..o + REC_HDR_SIZE]);
        records.push(ScannedRecord { offset: at, hdr, hdr_crc });
        prev_crc = hdr_crc;
        off = at + size as u32;
    };
    SegmentScan { records, end: off, stop }
}

/// [`scan_segment_padded`] with the default pad unit (4 KiB).
pub fn scan_segment(seg: &[u8], seg_seq: u64) -> SegmentScan {
    scan_segment_padded(seg, seg_seq, BLOCK_SIZE as u32)
}
