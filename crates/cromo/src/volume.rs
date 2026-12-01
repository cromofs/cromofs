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
}

impl MkfsOptions {
    /// Defaults from SPEC.md §0/§2: 4 MiB segments, 4 KiB pad, log 0 =
    /// sub-track + audio (41%), log 1 = main (59%).
    pub fn new(vol_uuid: [u8; 16], created_ns: u64) -> Self {
        MkfsOptions {
            seg_size: 4 << 20,
            pad_unit: 4096,
            logs: vec![("sub".into(), 41), ("main".into(), 59)],
            discard: false,
            vol_uuid,
            created_ns,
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
    let wsum: u64 = opt.logs.iter().map(|(_, w)| *w as u64).sum();
    if wsum == 0 {
        return Err(Error::Geometry("log weights sum to zero".into()));
    }
    let mut counts: Vec<u64> = opt.logs.iter().map(|(_, w)| avail * *w as u64 / wsum).collect();
    // Give rounding leftovers to the heaviest log.
    let leftover = avail - counts.iter().sum::<u64>();
    let heaviest = (0..opt.logs.len()).max_by_key(|&i| opt.logs[i].1).unwrap();
    counts[heaviest] += leftover;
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
    };
    sb.validate()?;
    Ok(sb)
}

/// Format `dev`. Writes the two superblocks, and zeroes areas where other
/// tools look for partition tables / filesystem signatures (rest of the
/// first 64 KiB, and the unused tail past the last whole segment — where a
/// backup GPT lives) so nothing "repairs" the device over SB0. Log segments
/// are not touched (optional discard aside): stale data from earlier formats
/// is rejected at mount by `vol_uuid`.
pub fn mkfs<D: BlockDev>(dev: &D, opt: &MkfsOptions) -> Result<Superblock> {
    let sb = plan(dev.size(), opt)?;
    let seg = sb.seg_size as u64;
    if opt.discard {
        for l in &sb.logs {
            let _ = dev.discard(l.first_seg as u64 * seg, l.nsegs as u64 * seg);
        }
    }
    let sector = cromo_format::SECTOR_SIZE as u64;
    zero_range(dev, BLOCK_SIZE as u64, 64 * 1024 - BLOCK_SIZE as u64)?;
    let tail = (sb.sb1_seg() + 1) * seg;
    zero_range(dev, tail, (dev.size() - tail) / sector * sector)?;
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

    pub fn log(&self, log_id: u16) -> Result<&LogDesc> {
        self.sb.logs.get(log_id as usize).ok_or_else(|| Error::Geometry(format!("no log {log_id}")))
    }

    /// Byte offset of segment `idx` of log `log_id`.
    pub fn seg_offset(&self, log_id: u16, idx: u32) -> Result<u64> {
        let l = self.log(log_id)?;
        if idx >= l.nsegs {
            return Err(Error::Geometry(format!("segment {idx} out of range for log {log_id}")));
        }
        Ok((l.first_seg as u64 + idx as u64) * self.sb.seg_size as u64)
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

/// Scan a segment's data area, accepting the longest valid prefix of records
/// (§7.2 step 4). `seg` is the whole segment.
pub fn scan_segment(seg: &[u8], seg_seq: u64) -> SegmentScan {
    let seg_size = seg.len() as u32;
    let data_end = summary_off(seg_size);
    let mut off = DATA_OFF;
    let mut records: Vec<ScannedRecord> = Vec::new();
    // The first record chains to the segment header's CRC.
    let mut prev_crc = hdr_crc_of(&seg[..BLOCK_SIZE]);
    let stop = loop {
        if data_end - off < REC_HDR_SIZE as u32 {
            break ScanStop::Full;
        }
        let o = off as usize;
        let hdr = match RecordHeader::decode(&seg[o..o + REC_HDR_SIZE]) {
            Ok(h) => h,
            Err(_) => break ScanStop::BadHeader,
        };
        if hdr.seg_seq != seg_seq {
            break ScanStop::SeqMismatch;
        }
        if hdr.rec_idx as usize != records.len() {
            break ScanStop::IdxMismatch;
        }
        if hdr.prev_crc != prev_crc {
            break ScanStop::ChainMismatch;
        }
        let size = hdr.size_on_disk();
        if off as u64 + size > data_end as u64 {
            break ScanStop::Overflow;
        }
        let p = o + REC_HDR_SIZE;
        if !hdr.verify_payload(&seg[p..p + hdr.len as usize]) {
            break ScanStop::BadPayload;
        }
        let hdr_crc = hdr_crc_of(&seg[o..o + REC_HDR_SIZE]);
        records.push(ScannedRecord { offset: off, hdr, hdr_crc });
        prev_crc = hdr_crc;
        off += size as u32;
    };
    SegmentScan { records, end: off, stop }
}
