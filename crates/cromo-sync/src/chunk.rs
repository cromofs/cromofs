//! Index chunks (R12.2): what a reader needs to index a run of uploaded
//! segments without opening them. One entry per segment: the fields of a
//! directory entry (SPEC §7.5) and the summary's RAP table.
//!
//! ```text
//! 0   u32 magic "A0IX"     4  u32 crc32c of bytes 8..
//! 8   u16 version (1)      10 u16 log_id       12 u32 entries
//! 16  entries: u64 seg_seq, u32 hdr_crc, u32 epoch, i64 t_first, i64 t_last,
//!              u32 epoch_last, u16 flags, u16 nraps,
//!              nraps × (u32 offset, u8 track, u8 ftype, u16 0, i64 pts, i64 t_key)
//! ```

use cromo_format::{FType, RapEntry, SegHeader, Summary, crc32c};

pub const MAGIC: u32 = u32::from_le_bytes(*b"A0IX");
/// Segments per chunk: chunk `g` covers `seg_seq` `g × 128 + 1 ..= (g + 1) × 128`.
pub const CHUNK_SEGS: u64 = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub seg_seq: u64,
    pub hdr_crc: u32,
    pub epoch: u32,
    pub t_first: i64,
    pub t_last: i64,
    pub epoch_last: u32,
    pub flags: u16,
    pub raps: Vec<RapEntry>,
}

impl Entry {
    pub fn new(hdr: &SegHeader, hdr_crc: u32, sum: &Summary) -> Self {
        Entry {
            seg_seq: hdr.seg_seq,
            hdr_crc,
            epoch: hdr.epoch,
            t_first: hdr.t_first,
            t_last: sum.t_last,
            epoch_last: sum.epoch_last,
            flags: sum.flags,
            raps: sum.raps.clone(),
        }
    }
}

/// The first `seg_seq` of the chunk that covers `seq`.
pub fn first_of(seq: u64) -> u64 {
    (seq - 1) / CHUNK_SEGS * CHUNK_SEGS + 1
}

pub fn encode(log_id: u16, entries: &[Entry]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&MAGIC.to_le_bytes());
    b.extend_from_slice(&[0; 4]);
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&log_id.to_le_bytes());
    b.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for e in entries {
        b.extend_from_slice(&e.seg_seq.to_le_bytes());
        b.extend_from_slice(&e.hdr_crc.to_le_bytes());
        b.extend_from_slice(&e.epoch.to_le_bytes());
        b.extend_from_slice(&e.t_first.to_le_bytes());
        b.extend_from_slice(&e.t_last.to_le_bytes());
        b.extend_from_slice(&e.epoch_last.to_le_bytes());
        b.extend_from_slice(&e.flags.to_le_bytes());
        b.extend_from_slice(&(e.raps.len() as u16).to_le_bytes());
        for r in &e.raps {
            b.extend_from_slice(&r.offset.to_le_bytes());
            b.extend_from_slice(&[r.track_id, r.ftype as u8, 0, 0]);
            b.extend_from_slice(&r.pts.to_le_bytes());
            b.extend_from_slice(&r.t_key.to_le_bytes());
        }
    }
    let crc = crc32c(&b[8..]);
    b[4..8].copy_from_slice(&crc.to_le_bytes());
    b
}

/// Decode a chunk; `None` if it is not a valid one.
pub fn decode(b: &[u8]) -> Option<(u16, Vec<Entry>)> {
    let u16_at = |o: usize| b.get(o..o + 2).map(|s| u16::from_le_bytes(s.try_into().unwrap()));
    let u32_at = |o: usize| b.get(o..o + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap()));
    let u64_at = |o: usize| b.get(o..o + 8).map(|s| u64::from_le_bytes(s.try_into().unwrap()));
    if u32_at(0)? != MAGIC || u32_at(4)? != crc32c(b.get(8..)?) || u16_at(8)? != 1 {
        return None;
    }
    let log_id = u16_at(10)?;
    let n = u32_at(12)? as usize;
    let mut o = 16;
    let mut entries = Vec::new();
    for _ in 0..n {
        let nraps = u16_at(o + 38)? as usize;
        let mut e = Entry {
            seg_seq: u64_at(o)?,
            hdr_crc: u32_at(o + 8)?,
            epoch: u32_at(o + 12)?,
            t_first: u64_at(o + 16)? as i64,
            t_last: u64_at(o + 24)? as i64,
            epoch_last: u32_at(o + 32)?,
            flags: u16_at(o + 36)?,
            raps: Vec::with_capacity(nraps),
        };
        o += 40;
        for _ in 0..nraps {
            e.raps.push(RapEntry {
                offset: u32_at(o)?,
                track_id: *b.get(o + 4)?,
                ftype: FType::try_from(*b.get(o + 5)?).ok()?,
                pts: u64_at(o + 8)? as i64,
                t_key: u64_at(o + 16)? as i64,
            });
            o += 24;
        }
        entries.push(e);
    }
    (o == b.len()).then_some((log_id, entries))
}
