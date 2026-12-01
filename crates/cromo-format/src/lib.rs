//! CromoFS on-disk format (see `SPEC.md` §2–§3).
//!
//! Pure data: fixed-layout little-endian structures, CRC32C sealing, and
//! encode/decode into domain types. No I/O. Decoders must never panic on
//! arbitrary input.

#![forbid(unsafe_code)]

use zerocopy::little_endian::{I32, I64, U16, U32, U64};
use zerocopy::{FromBytes, FromZeros, Immutable, IntoBytes, KnownLayout, Unaligned};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Size of headers, summaries and superblocks; also the minimum I/O unit we use.
pub const BLOCK_SIZE: usize = 4096;
pub const SECTOR_SIZE: u32 = 512;
pub const VERSION: u16 = 1;
pub const MAX_LOGS: usize = 8;
pub const MAX_TRACKS: usize = 16;
/// Most member cards of a multi-card volume (§2, R2.13).
pub const MAX_MEMBERS: usize = 8;
pub const LOG_NAME_LEN: usize = 48;
pub const REC_HDR_SIZE: usize = 64;
pub const REC_ALIGN: u64 = 8;
pub const MIN_SEG_SIZE: u32 = 64 * 1024;
pub const MAX_SEG_SIZE: u32 = 256 * 1024 * 1024;
/// Offset of the data area within a segment.
pub const DATA_OFF: u32 = BLOCK_SIZE as u32;

/// Every magic starts with "A0" (0x41 0x30): 4130, chromoly steel.
pub const MAGIC_SB: u32 = u32::from_le_bytes(*b"A0SB");
pub const MAGIC_SEG: u32 = u32::from_le_bytes(*b"A0SG");
pub const MAGIC_REC: u32 = u32::from_le_bytes(*b"A0RC");
pub const MAGIC_SUM: u32 = u32::from_le_bytes(*b"A0SM");

/// Track id used by PAD records.
pub const PAD_TRACK: u8 = 0xFF;

pub type Block = [u8; BLOCK_SIZE];

/// Offset of the summary block within a segment.
pub const fn summary_off(seg_size: u32) -> u32 {
    seg_size - BLOCK_SIZE as u32
}

/// Round `x` up to a multiple of `a` (a power of two).
pub const fn align_up(x: u64, a: u64) -> u64 {
    (x + a - 1) & !(a - 1)
}

/// On-disk footprint of a record with `len` payload bytes.
pub const fn record_size(len: u32) -> u64 {
    align_up(REC_HDR_SIZE as u64 + len as u64, REC_ALIGN)
}

pub fn crc32c(data: &[u8]) -> u32 {
    crc32c::crc32c(data)
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FormatError {
    #[error("buffer too short")]
    Short,
    #[error("bad magic")]
    BadMagic,
    #[error("bad CRC")]
    BadCrc,
    #[error("unsupported version {0}")]
    Version(u16),
    #[error("unsupported incompatible features {0:#x}")]
    Incompat(u32),
    #[error("invalid field: {0}")]
    Invalid(&'static str),
}

type Result<T> = std::result::Result<T, FormatError>;

fn le_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// Write CRC32C of bytes `8..` into bytes `4..8` of a 4 KiB block.
fn seal(block: &mut Block) {
    let c = crc32c(&block[8..]);
    block[4..8].copy_from_slice(&c.to_le_bytes());
}

/// Check magic and CRC of a 4 KiB block.
fn check_block(b: &[u8], magic: u32) -> Result<()> {
    if b.len() < BLOCK_SIZE {
        return Err(FormatError::Short);
    }
    if le_u32(b, 0) != magic {
        return Err(FormatError::BadMagic);
    }
    if le_u32(b, 4) != crc32c(&b[8..BLOCK_SIZE]) {
        return Err(FormatError::BadCrc);
    }
    Ok(())
}

fn new_block() -> Box<Block> {
    Box::new([0u8; BLOCK_SIZE])
}

// ---------------------------------------------------------------------------
// Superblock (§2)
// ---------------------------------------------------------------------------

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned, Clone, Copy)]
#[repr(C)]
struct LogDescRaw {
    log_id: U16,
    rsvd0: U16,
    first_seg: U32,
    nsegs: U32,
    rsvd1: U32,
    name: [u8; LOG_NAME_LEN],
}

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
struct SuperblockRaw {
    magic: U32,
    crc: U32,
    version: U16,
    nlogs: U16,
    incompat: U32,
    vol_uuid: [u8; 16],
    sector_size: U32,
    pad_unit: U32,
    seg_size: U32,
    compat: U32,
    dev_bytes: U64,
    created_ns: U64,
    logs: [LogDescRaw; MAX_LOGS],
    zone_segs: U32,
    member_idx: U16,
    nmembers: U16,
    members: [MemberRaw; MAX_MEMBERS],
}

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned, Clone, Copy)]
#[repr(C)]
struct MemberRaw {
    dev_bytes: U64,
    first_seg: U32,
    nsegs: U32,
}

const _: () = assert!(size_of::<LogDescRaw>() == 64);
const _: () = assert!(size_of::<SuperblockRaw>() == 64 + 64 * MAX_LOGS + 8 + 16 * MAX_MEMBERS);
const _: () = assert!(size_of::<SuperblockRaw>() <= 1024);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogDesc {
    pub log_id: u16,
    /// First segment (absolute segment number on the device).
    pub first_seg: u32,
    pub nsegs: u32,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Superblock {
    pub vol_uuid: [u8; 16],
    pub pad_unit: u32,
    pub seg_size: u32,
    pub dev_bytes: u64,
    pub created_ns: u64,
    pub compat: u32,
    pub logs: Vec<LogDesc>,
    /// Pool volume (§2, R2.11): segments per zone; 0 = every log owns a
    /// fixed range (`first_seg`, `nsegs`). In a pool volume those are 0.
    pub zone_segs: u32,
    /// Multi-card volume (R2.13): which member this superblock is on, and
    /// every member in order. Empty: a single-device volume. `dev_bytes`
    /// is this member's size.
    pub member_idx: u16,
    pub members: Vec<Member>,
}

/// One member card of a multi-card volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Member {
    pub dev_bytes: u64,
    /// The member's first segment in the volume's data area (global index).
    pub first_seg: u32,
    /// Its data segments: a whole number of zones.
    pub nsegs: u32,
}

/// Superblock `incompat` bits.
pub mod incompat {
    /// The data area is a pool of zones shared by the logs.
    pub const POOL: u32 = 1 << 0;
    /// The volume spans several member devices.
    pub const MULTI: u32 = 1 << 1;
    pub const KNOWN: u32 = POOL | MULTI;
}

impl Superblock {
    pub fn is_pool(&self) -> bool {
        self.zone_segs > 0
    }

    pub fn is_multi(&self) -> bool {
        !self.members.is_empty()
    }

    /// Segments of the data area: between SB0 and SB1, or in a multi-card
    /// volume every member's data segments.
    pub fn data_segs(&self) -> u64 {
        if self.is_multi() { self.members.iter().map(|m| m.nsegs as u64).sum() } else { self.total_segs() - 2 }
    }

    /// This volume's superblock as member `m` carries it.
    pub fn for_member(&self, m: usize) -> Superblock {
        Superblock { member_idx: m as u16, dev_bytes: self.members[m].dev_bytes, ..self.clone() }
    }

    /// The member holding data segment `idx`, and the segment's number on
    /// that member's device (its data area starts at segment 1).
    pub fn locate(&self, idx: u32) -> Option<(usize, u64)> {
        let m = self.members.iter().position(|m| idx >= m.first_seg && idx - m.first_seg < m.nsegs)?;
        Some((m, 1 + (idx - self.members[m].first_seg) as u64))
    }

    /// Zones in a pool volume (the last one may be short); 0 otherwise.
    pub fn nzones(&self) -> u32 {
        if self.zone_segs == 0 { 0 } else { self.data_segs().div_ceil(self.zone_segs as u64) as u32 }
    }

    /// Number of whole segments on the device (this member).
    pub fn total_segs(&self) -> u64 {
        self.dev_bytes / self.seg_size as u64
    }

    /// Absolute segment number holding the backup superblock.
    pub fn sb1_seg(&self) -> u64 {
        self.total_segs() - 1
    }

    pub fn validate(&self) -> Result<()> {
        use FormatError::Invalid;
        let s = self.seg_size;
        if !s.is_power_of_two() || !(MIN_SEG_SIZE..=MAX_SEG_SIZE).contains(&s) {
            return Err(Invalid("seg_size"));
        }
        let p = self.pad_unit;
        if !p.is_power_of_two() || p < SECTOR_SIZE || p > BLOCK_SIZE as u32 {
            return Err(Invalid("pad_unit"));
        }
        if self.logs.is_empty() || self.logs.len() > MAX_LOGS {
            return Err(Invalid("nlogs"));
        }
        let total = self.total_segs();
        if total < 4 {
            return Err(Invalid("device too small"));
        }
        if self.is_multi() {
            if !self.is_pool() {
                return Err(Invalid("multi-card volumes are pool volumes"));
            }
            if self.members.len() > MAX_MEMBERS || self.member_idx as usize >= self.members.len() {
                return Err(Invalid("members"));
            }
            if self.members[self.member_idx as usize].dev_bytes != self.dev_bytes {
                return Err(Invalid("member size"));
            }
            let mut next = 0u64;
            for m in &self.members {
                let segs = m.dev_bytes / s as u64;
                // Whole zones, between the member's SB0 and SB1.
                if m.first_seg as u64 != next
                    || m.nsegs == 0
                    || m.nsegs % self.zone_segs != 0
                    || segs < 2
                    || m.nsegs as u64 > segs - 2
                {
                    return Err(Invalid("member range"));
                }
                next += m.nsegs as u64;
            }
        } else if self.member_idx != 0 {
            return Err(Invalid("member_idx"));
        }
        if self.is_pool() {
            if self.data_segs() > u32::MAX as u64 {
                return Err(Invalid("too many segments"));
            }
            // Every log needs a zone to write and one more to move into.
            if (self.nzones() as usize) < 2 * self.logs.len() {
                return Err(Invalid("too few zones"));
            }
        }
        let mut next_free = 1u64; // segment 0 is SB0
        for (i, l) in self.logs.iter().enumerate() {
            if l.log_id as usize != i {
                return Err(Invalid("log_id"));
            }
            if l.name.len() > LOG_NAME_LEN {
                return Err(Invalid("log name"));
            }
            if self.is_pool() {
                if l.first_seg != 0 || l.nsegs != 0 {
                    return Err(Invalid("pool log range"));
                }
                continue;
            }
            if l.nsegs < 2 {
                return Err(Invalid("log nsegs"));
            }
            if (l.first_seg as u64) < next_free {
                return Err(Invalid("log overlap"));
            }
            next_free = l.first_seg as u64 + l.nsegs as u64;
        }
        if next_free > self.sb1_seg() {
            return Err(Invalid("logs overlap SB1"));
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Box<Block>> {
        self.validate()?;
        let mut raw = SuperblockRaw::new_zeroed();
        raw.magic.set(MAGIC_SB);
        raw.version.set(VERSION);
        raw.nlogs.set(self.logs.len() as u16);
        raw.vol_uuid = self.vol_uuid;
        raw.sector_size.set(SECTOR_SIZE);
        raw.pad_unit.set(self.pad_unit);
        raw.seg_size.set(self.seg_size);
        raw.compat.set(self.compat);
        raw.dev_bytes.set(self.dev_bytes);
        raw.created_ns.set(self.created_ns);
        raw.zone_segs.set(self.zone_segs);
        raw.incompat
            .set(if self.is_pool() { incompat::POOL } else { 0 } | if self.is_multi() { incompat::MULTI } else { 0 });
        raw.member_idx.set(self.member_idx);
        raw.nmembers.set(self.members.len() as u16);
        for (r, m) in raw.members.iter_mut().zip(&self.members) {
            r.dev_bytes.set(m.dev_bytes);
            r.first_seg.set(m.first_seg);
            r.nsegs.set(m.nsegs);
        }
        for (r, l) in raw.logs.iter_mut().zip(&self.logs) {
            r.log_id.set(l.log_id);
            r.first_seg.set(l.first_seg);
            r.nsegs.set(l.nsegs);
            r.name[..l.name.len()].copy_from_slice(l.name.as_bytes());
        }
        let mut b = new_block();
        b[..size_of::<SuperblockRaw>()].copy_from_slice(raw.as_bytes());
        seal(&mut b);
        Ok(b)
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        check_block(b, MAGIC_SB)?;
        let (raw, _) = SuperblockRaw::read_from_prefix(b).map_err(|_| FormatError::Short)?;
        if raw.version.get() != VERSION {
            return Err(FormatError::Version(raw.version.get()));
        }
        if raw.incompat.get() & !incompat::KNOWN != 0 {
            return Err(FormatError::Incompat(raw.incompat.get()));
        }
        let pool = raw.incompat.get() & incompat::POOL != 0;
        if pool != (raw.zone_segs.get() != 0) {
            return Err(FormatError::Invalid("zone_segs"));
        }
        if raw.sector_size.get() != SECTOR_SIZE {
            return Err(FormatError::Invalid("sector_size"));
        }
        let nmembers = raw.nmembers.get() as usize;
        if nmembers > MAX_MEMBERS || (raw.incompat.get() & incompat::MULTI != 0) != (nmembers != 0) {
            return Err(FormatError::Invalid("members"));
        }
        let members = raw.members[..nmembers].iter();
        let members = members
            .map(|m| Member { dev_bytes: m.dev_bytes.get(), first_seg: m.first_seg.get(), nsegs: m.nsegs.get() })
            .collect();
        let nlogs = raw.nlogs.get() as usize;
        if nlogs == 0 || nlogs > MAX_LOGS {
            return Err(FormatError::Invalid("nlogs"));
        }
        let mut logs = Vec::with_capacity(nlogs);
        for r in &raw.logs[..nlogs] {
            let end = r.name.iter().position(|&c| c == 0).unwrap_or(LOG_NAME_LEN);
            let name = std::str::from_utf8(&r.name[..end]).map_err(|_| FormatError::Invalid("log name"))?.to_owned();
            logs.push(LogDesc { log_id: r.log_id.get(), first_seg: r.first_seg.get(), nsegs: r.nsegs.get(), name });
        }
        let sb = Superblock {
            vol_uuid: raw.vol_uuid,
            pad_unit: raw.pad_unit.get(),
            seg_size: raw.seg_size.get(),
            dev_bytes: raw.dev_bytes.get(),
            created_ns: raw.created_ns.get(),
            compat: raw.compat.get(),
            logs,
            zone_segs: raw.zone_segs.get(),
            member_idx: raw.member_idx.get(),
            members,
        };
        sb.validate()?;
        Ok(sb)
    }
}

// ---------------------------------------------------------------------------
// Pointers and segment header (§3.1)
// ---------------------------------------------------------------------------

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned, Clone, Copy)]
#[repr(C)]
struct PtrRaw {
    seg_idx: U32,
    offset: U32,
    seg_seq: U64,
    pts: I64,
}

/// Reference to a record (its first fragment). Valid only while the segment
/// at `seg_idx` still carries `seg_seq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ptr {
    pub seg_idx: u32,
    pub offset: u32,
    pub seg_seq: u64,
    pub pts: i64,
}

impl PtrRaw {
    fn from_opt(p: Option<Ptr>) -> Self {
        let mut r = PtrRaw::new_zeroed();
        if let Some(p) = p {
            r.seg_idx.set(p.seg_idx);
            r.offset.set(p.offset);
            r.seg_seq.set(p.seg_seq);
            r.pts.set(p.pts);
        }
        r
    }
    /// `seg_seq == 0` encodes "none" (sequence numbers start at 1).
    fn to_opt(self) -> Option<Ptr> {
        (self.seg_seq.get() != 0).then(|| Ptr {
            seg_idx: self.seg_idx.get(),
            offset: self.offset.get(),
            seg_seq: self.seg_seq.get(),
            pts: self.pts.get(),
        })
    }
}

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned, Clone, Copy)]
#[repr(C)]
struct TrackPtrsRaw {
    last_kf: PtrRaw,
    last_rap: PtrRaw,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrackPtrs {
    pub last_kf: Option<Ptr>,
    pub last_rap: Option<Ptr>,
}

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
struct SegHeaderRaw {
    magic: U32,
    crc: U32,
    version: U16,
    log_id: U16,
    flags: U32,
    vol_uuid: [u8; 16],
    seg_seq: U64,
    seg_idx: U32,
    ntracks: U16,
    dir_every: U16,
    t_first: I64,
    epoch: U32,
    rsvd1: U32,
    tracks: [TrackPtrsRaw; MAX_TRACKS],
    rec_cum_ns: U64,
    policy: PolicyRaw,
    hints: [HintRaw; MAX_LOGS],
}

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned, Clone, Copy)]
#[repr(C)]
struct HintRaw {
    seq: U64,
    rec_cum_ns: U64,
    epoch: U32,
}

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned, Clone, Copy)]
#[repr(C)]
struct PolicyRaw {
    class: u8,
    rsvd: u8,
    min_zones: U16,
    weight: U32,
    retain_ns: U64,
}

/// A log's retention policy in a pool volume (§4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// Keep whatever space the guaranteed logs leave, shared between
    /// best-effort logs by `weight`; never fewer than `min_zones` zones.
    BestEffort { weight: u32, min_zones: u16 },
    /// Keep at least the newest `retain_ns` of recorded footage.
    Guaranteed { retain_ns: u64 },
}

impl Default for Policy {
    fn default() -> Self {
        Policy::BestEffort { weight: 1, min_zones: 2 }
    }
}

impl Policy {
    fn to_raw(self) -> PolicyRaw {
        let mut r = PolicyRaw::new_zeroed();
        match self {
            Policy::BestEffort { weight, min_zones } => {
                r.weight.set(weight);
                r.min_zones.set(min_zones);
            }
            Policy::Guaranteed { retain_ns } => {
                r.class = 1;
                r.retain_ns.set(retain_ns);
            }
        }
        r
    }

    /// All zeros (a header written before policies existed, or outside a
    /// pool) reads as the default.
    fn from_raw(r: &PolicyRaw) -> Result<Self> {
        match r.class {
            0 if r.weight.get() == 0 => Ok(Policy::default()),
            0 => Ok(Policy::BestEffort { weight: r.weight.get(), min_zones: r.min_zones.get() }),
            1 => Ok(Policy::Guaranteed { retain_ns: r.retain_ns.get() }),
            _ => Err(FormatError::Invalid("policy class")),
        }
    }
}

const _: () = assert!(size_of::<PtrRaw>() == 24);
const _: () = assert!(size_of::<SegHeaderRaw>() == 64 + 48 * MAX_TRACKS + 24 + 20 * MAX_LOGS);
const _: () = assert!(size_of::<SegHeaderRaw>() <= SB_COPY_OFF);
const _: () = assert!(std::mem::offset_of!(SegHeaderRaw, rec_cum_ns) == 832);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegHeader {
    pub log_id: u16,
    pub flags: u32,
    pub vol_uuid: [u8; 16],
    /// Per-log, strictly increasing, starts at 1, never reused.
    pub seg_seq: u64,
    /// Physical index within the log; in a pool volume, within the data area.
    pub seg_idx: u32,
    pub t_first: i64,
    pub epoch: u32,
    /// The writer puts a directory record (§7.5) in every segment whose
    /// `seg_seq` is a multiple of this; 0 = none.
    pub dir_every: u16,
    /// CRC of the encoded block: set by `decode`, ignored by `encode` (the
    /// encoded block carries its own, `hdr_crc_of`).
    pub crc: u32,
    /// Index = track id; length ≤ `MAX_TRACKS`.
    pub tracks: Vec<TrackPtrs>,
    /// The log's total recorded duration at this segment's first record (§8).
    pub rec_cum_ns: u64,
    /// The log's retention policy when the segment was opened (pool volumes).
    pub policy: Policy,
    /// Multi-card volumes (R3.17): where every log of the volume was when
    /// this segment was opened, index = log id. Empty elsewhere.
    pub hints: Vec<LogHint>,
}

/// A log's position as another log's header remembers it (R3.17): a writer
/// that mounts without the member holding the log's newest zones resumes
/// past it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogHint {
    /// The highest `seg_seq` the log had used (0: none).
    pub seq: u64,
    pub rec_cum_ns: u64,
    pub epoch: u32,
}

/// Offset and size of the superblock copy in a segment header (§3.1, R3.16).
pub const SB_COPY_OFF: usize = 1024;
pub const SB_COPY_LEN: usize = 1024;

/// The superblock copy carried by an encoded segment header, if it holds a
/// valid one: the superblock block's first `SB_COPY_LEN` bytes (the rest of
/// that block is zero), checked exactly as SB0 is. Also returns the block,
/// as it must be written back.
pub fn sb_copy_of(header: &[u8]) -> Option<(Superblock, Box<Block>)> {
    check_block(header, MAGIC_SEG).ok()?;
    let mut b = new_block();
    b[..SB_COPY_LEN].copy_from_slice(&header[SB_COPY_OFF..SB_COPY_OFF + SB_COPY_LEN]);
    let sb = Superblock::decode(&b[..]).ok()?;
    Some((sb, b))
}

impl SegHeader {
    pub fn encode(&self) -> Result<Box<Block>> {
        self.encode_with(None)
    }

    /// Encode with a copy of the volume's superblock block (R3.16), so the
    /// superblocks can be rebuilt from any segment.
    pub fn encode_with(&self, sb: Option<&Block>) -> Result<Box<Block>> {
        if self.seg_seq == 0 {
            return Err(FormatError::Invalid("seg_seq"));
        }
        if self.tracks.len() > MAX_TRACKS {
            return Err(FormatError::Invalid("ntracks"));
        }
        let mut raw = SegHeaderRaw::new_zeroed();
        raw.magic.set(MAGIC_SEG);
        raw.version.set(VERSION);
        raw.log_id.set(self.log_id);
        raw.flags.set(self.flags);
        raw.vol_uuid = self.vol_uuid;
        raw.seg_seq.set(self.seg_seq);
        raw.seg_idx.set(self.seg_idx);
        raw.ntracks.set(self.tracks.len() as u16);
        raw.dir_every.set(self.dir_every);
        raw.t_first.set(self.t_first);
        raw.epoch.set(self.epoch);
        for (r, s) in raw.tracks.iter_mut().zip(&self.tracks) {
            r.last_kf = PtrRaw::from_opt(s.last_kf);
            r.last_rap = PtrRaw::from_opt(s.last_rap);
        }
        raw.rec_cum_ns.set(self.rec_cum_ns);
        raw.policy = self.policy.to_raw();
        if self.hints.len() > MAX_LOGS {
            return Err(FormatError::Invalid("hints"));
        }
        for (r, h) in raw.hints.iter_mut().zip(&self.hints) {
            r.seq.set(h.seq);
            r.rec_cum_ns.set(h.rec_cum_ns);
            r.epoch.set(h.epoch);
        }
        let mut b = new_block();
        b[..size_of::<SegHeaderRaw>()].copy_from_slice(raw.as_bytes());
        if let Some(sb) = sb {
            b[SB_COPY_OFF..SB_COPY_OFF + SB_COPY_LEN].copy_from_slice(&sb[..SB_COPY_LEN]);
        }
        seal(&mut b);
        Ok(b)
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        check_block(b, MAGIC_SEG)?;
        let (raw, _) = SegHeaderRaw::read_from_prefix(b).map_err(|_| FormatError::Short)?;
        if raw.version.get() != VERSION {
            return Err(FormatError::Version(raw.version.get()));
        }
        let n = raw.ntracks.get() as usize;
        if n > MAX_TRACKS {
            return Err(FormatError::Invalid("ntracks"));
        }
        if raw.seg_seq.get() == 0 {
            return Err(FormatError::Invalid("seg_seq"));
        }
        Ok(SegHeader {
            log_id: raw.log_id.get(),
            flags: raw.flags.get(),
            vol_uuid: raw.vol_uuid,
            seg_seq: raw.seg_seq.get(),
            seg_idx: raw.seg_idx.get(),
            t_first: raw.t_first.get(),
            epoch: raw.epoch.get(),
            dir_every: raw.dir_every.get(),
            crc: raw.crc.get(),
            tracks: raw.tracks[..n]
                .iter()
                .map(|s| TrackPtrs { last_kf: s.last_kf.to_opt(), last_rap: s.last_rap.to_opt() })
                .collect(),
            rec_cum_ns: raw.rec_cum_ns.get(),
            policy: Policy::from_raw(&raw.policy)?,
            hints: {
                let h = raw.hints.iter();
                let mut h: Vec<LogHint> = h
                    .map(|h| LogHint { seq: h.seq.get(), rec_cum_ns: h.rec_cum_ns.get(), epoch: h.epoch.get() })
                    .collect();
                // Trailing zero entries are "none": a header without hints has none.
                while h.last() == Some(&LogHint::default()) {
                    h.pop();
                }
                h
            },
        })
    }
}

// ---------------------------------------------------------------------------
// Records (§3.2)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FType {
    Key = 1,
    SeekP = 2,
    Other = 3,
    Info = 4,
    Pad = 5,
    /// Directory of earlier segments (§7.5). Not a frame.
    Dir = 6,
}

impl FType {
    /// Random-access point: indexed in the segment summary.
    pub fn is_rap(self) -> bool {
        matches!(self, FType::Key | FType::SeekP)
    }

    /// Not a frame: INFO, PAD and DIR records.
    pub fn is_meta(self) -> bool {
        matches!(self, FType::Info | FType::Pad | FType::Dir)
    }
}

impl TryFrom<u8> for FType {
    type Error = FormatError;
    fn try_from(v: u8) -> Result<Self> {
        Ok(match v {
            1 => FType::Key,
            2 => FType::SeekP,
            3 => FType::Other,
            4 => FType::Info,
            5 => FType::Pad,
            6 => FType::Dir,
            _ => return Err(FormatError::Invalid("ftype")),
        })
    }
}

/// Record flag bits.
pub mod rflags {
    pub const FRAG_FIRST: u16 = 1 << 0;
    pub const FRAG_MID: u16 = 1 << 1;
    pub const FRAG_LAST: u16 = 1 << 2;
    pub const CLOCK_DISCONT: u16 = 1 << 3;
    pub const FRAG_MASK: u16 = FRAG_FIRST | FRAG_MID | FRAG_LAST;
    pub const KNOWN: u16 = FRAG_MASK | CLOCK_DISCONT;
}

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
struct RecordHeaderRaw {
    magic: U32,
    hdr_crc: U32,
    seg_seq: U64,
    rec_idx: U32,
    len: U32,
    prev_len: U32,
    track_id: u8,
    ftype: u8,
    flags: U16,
    pts: I64,
    dts_delta: I32,
    prev_crc: U32,
    t_key: I64,
    payload_crc: U32,
    total_len: U32,
}

const _: () = assert!(size_of::<RecordHeaderRaw>() == REC_HDR_SIZE);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordHeader {
    pub seg_seq: u64,
    pub rec_idx: u32,
    /// Payload bytes in this fragment.
    pub len: u32,
    /// On-disk size of the previous record in this segment (0 for the first).
    pub prev_len: u32,
    pub track_id: u8,
    pub ftype: FType,
    pub flags: u16,
    pub pts: i64,
    /// Stored on disk as `pts - dts` in 32 bits.
    pub dts: i64,
    /// `hdr_crc` of the previous record in this segment, or the segment
    /// header's CRC for the first record. Chains records so that stale data
    /// left behind by a crash can't masquerade as a continuation.
    pub prev_crc: u32,
    pub t_key: i64,
    /// CRC32C of this fragment's payload (0 for PAD; not checked).
    pub payload_crc: u32,
    /// Full payload length across all fragments.
    pub total_len: u32,
}

impl RecordHeader {
    pub fn size_on_disk(&self) -> u64 {
        record_size(self.len)
    }

    pub fn is_fragment(&self) -> bool {
        self.flags & rflags::FRAG_MASK != 0
    }

    /// True for a complete record or the first fragment of one.
    pub fn is_start(&self) -> bool {
        self.flags & (rflags::FRAG_MID | rflags::FRAG_LAST) == 0
    }

    fn check_fields(&self) -> Result<()> {
        if self.seg_seq == 0 {
            return Err(FormatError::Invalid("seg_seq"));
        }
        if self.flags & !rflags::KNOWN != 0 {
            return Err(FormatError::Invalid("flags"));
        }
        let frag = self.flags & rflags::FRAG_MASK;
        if frag != 0 && frag.count_ones() != 1 {
            return Err(FormatError::Invalid("fragment flags"));
        }
        if frag == 0 && self.len != self.total_len {
            return Err(FormatError::Invalid("len != total_len"));
        }
        if self.len > self.total_len {
            return Err(FormatError::Invalid("len > total_len"));
        }
        if self.ftype == FType::Pad && (self.track_id != PAD_TRACK || frag != 0) {
            return Err(FormatError::Invalid("pad"));
        }
        if self.ftype == FType::Dir && (self.track_id != PAD_TRACK || frag != 0) {
            return Err(FormatError::Invalid("dir"));
        }
        if !matches!(self.ftype, FType::Pad | FType::Dir) && self.track_id as usize >= MAX_TRACKS {
            return Err(FormatError::Invalid("track_id"));
        }
        Ok(())
    }

    /// Encode; the header CRC is in bytes 4..8 of the result (see [`hdr_crc_of`]).
    pub fn encode(&self) -> Result<[u8; REC_HDR_SIZE]> {
        self.check_fields()?;
        let delta = self.pts.checked_sub(self.dts).ok_or(FormatError::Invalid("dts"))?;
        let delta = i32::try_from(delta).map_err(|_| FormatError::Invalid("pts - dts out of range"))?;
        let raw = RecordHeaderRaw {
            magic: MAGIC_REC.into(),
            hdr_crc: 0.into(),
            seg_seq: self.seg_seq.into(),
            rec_idx: self.rec_idx.into(),
            len: self.len.into(),
            prev_len: self.prev_len.into(),
            track_id: self.track_id,
            ftype: self.ftype as u8,
            flags: self.flags.into(),
            pts: self.pts.into(),
            dts_delta: delta.into(),
            prev_crc: self.prev_crc.into(),
            t_key: self.t_key.into(),
            payload_crc: self.payload_crc.into(),
            total_len: self.total_len.into(),
        };
        let mut out = [0u8; REC_HDR_SIZE];
        out.copy_from_slice(raw.as_bytes());
        let c = crc32c(&out[8..]);
        out[4..8].copy_from_slice(&c.to_le_bytes());
        Ok(out)
    }

    /// Decode and validate a header (magic, header CRC, field sanity).
    /// Does not check the payload ([`RecordHeader::verify_payload`]) or the
    /// chain (`prev_crc`), which needs the previous record.
    pub fn decode(b: &[u8]) -> Result<Self> {
        if b.len() < REC_HDR_SIZE {
            return Err(FormatError::Short);
        }
        if le_u32(b, 0) != MAGIC_REC {
            return Err(FormatError::BadMagic);
        }
        if le_u32(b, 4) != crc32c(&b[8..REC_HDR_SIZE]) {
            return Err(FormatError::BadCrc);
        }
        let (raw, _) = RecordHeaderRaw::read_from_prefix(b).map_err(|_| FormatError::Short)?;
        let pts = raw.pts.get();
        let h = RecordHeader {
            seg_seq: raw.seg_seq.get(),
            rec_idx: raw.rec_idx.get(),
            len: raw.len.get(),
            prev_len: raw.prev_len.get(),
            track_id: raw.track_id,
            ftype: FType::try_from(raw.ftype)?,
            flags: raw.flags.get(),
            pts,
            dts: pts.checked_sub(raw.dts_delta.get() as i64).ok_or(FormatError::Invalid("dts"))?,
            prev_crc: raw.prev_crc.get(),
            t_key: raw.t_key.get(),
            payload_crc: raw.payload_crc.get(),
            total_len: raw.total_len.get(),
        };
        h.check_fields()?;
        Ok(h)
    }

    pub fn verify_payload(&self, payload: &[u8]) -> bool {
        self.ftype == FType::Pad || (payload.len() == self.len as usize && crc32c(payload) == self.payload_crc)
    }
}

/// The CRC stored in an encoded header or block (bytes 4..8).
pub fn hdr_crc_of(b: &[u8]) -> u32 {
    le_u32(b, 4)
}

/// Append a complete record (header, payload, zero padding to `REC_ALIGN`)
/// to `out`. Sets `hdr.len`, `hdr.payload_crc`, and — for non-fragments —
/// `hdr.total_len`. Returns `(on-disk size, header CRC)`.
pub fn encode_record(hdr: &mut RecordHeader, payload: &[u8], out: &mut Vec<u8>) -> Result<(u64, u32)> {
    let len = u32::try_from(payload.len()).map_err(|_| FormatError::Invalid("len"))?;
    hdr.len = len;
    if hdr.flags & rflags::FRAG_MASK == 0 {
        hdr.total_len = len;
    }
    hdr.payload_crc = if hdr.ftype == FType::Pad { 0 } else { crc32c(payload) };
    let h = hdr.encode()?;
    let size = record_size(len);
    out.extend_from_slice(&h);
    out.extend_from_slice(payload);
    out.resize(out.len() + (size as usize - REC_HDR_SIZE - payload.len()), 0);
    Ok((size, hdr_crc_of(&h)))
}

/// Append a PAD record occupying exactly `size` bytes (≥ `REC_HDR_SIZE`,
/// multiple of `REC_ALIGN`). Returns its header CRC.
pub fn encode_pad(
    seg_seq: u64,
    rec_idx: u32,
    prev_len: u32,
    prev_crc: u32,
    t_key: i64,
    size: u64,
    out: &mut Vec<u8>,
) -> Result<u32> {
    if size < REC_HDR_SIZE as u64 || size % REC_ALIGN != 0 {
        return Err(FormatError::Invalid("pad size"));
    }
    let len = u32::try_from(size - REC_HDR_SIZE as u64).map_err(|_| FormatError::Invalid("pad size"))?;
    let hdr = RecordHeader {
        seg_seq,
        rec_idx,
        len,
        prev_len,
        track_id: PAD_TRACK,
        ftype: FType::Pad,
        flags: 0,
        pts: 0,
        dts: 0,
        prev_crc,
        t_key,
        payload_crc: 0,
        total_len: len,
    };
    let h = hdr.encode()?;
    out.extend_from_slice(&h);
    out.resize(out.len() + len as usize, 0);
    Ok(hdr_crc_of(&h))
}

// ---------------------------------------------------------------------------
// Track info (payload of INFO records, §3.2)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TrackKind {
    Video = 1,
    Audio = 2,
    Meta = 3,
}

impl TryFrom<u8> for TrackKind {
    type Error = FormatError;
    fn try_from(v: u8) -> Result<Self> {
        Ok(match v {
            1 => TrackKind::Video,
            2 => TrackKind::Audio,
            3 => TrackKind::Meta,
            _ => return Err(FormatError::Invalid("track kind")),
        })
    }
}

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
struct TrackInfoRaw {
    version: u8,
    kind: u8,
    channels: U16,
    codec: [u8; 4],
    timebase_num: U32,
    timebase_den: U32,
    width: U32,
    height: U32,
    sample_rate: U32,
    extradata_len: U32,
}

const _: () = assert!(size_of::<TrackInfoRaw>() == 32);

/// Track description, repeated at the start of every segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackInfo {
    pub kind: TrackKind,
    /// Codec fourcc, e.g. `*b"avc1"`, `*b"hvc1"`, `*b"mp4a"`, `*b"Opus"`.
    pub codec: [u8; 4],
    pub timebase_num: u32,
    pub timebase_den: u32,
    pub width: u32,
    pub height: u32,
    pub sample_rate: u32,
    pub channels: u16,
    /// avcC / hvcC / AudioSpecificConfig / OpusHead, as in MP4.
    pub extradata: Vec<u8>,
}

impl TrackInfo {
    pub fn encode(&self) -> Result<Vec<u8>> {
        if self.timebase_num == 0 || self.timebase_den == 0 {
            return Err(FormatError::Invalid("timebase"));
        }
        let raw = TrackInfoRaw {
            version: 1,
            kind: self.kind as u8,
            channels: self.channels.into(),
            codec: self.codec,
            timebase_num: self.timebase_num.into(),
            timebase_den: self.timebase_den.into(),
            width: self.width.into(),
            height: self.height.into(),
            sample_rate: self.sample_rate.into(),
            extradata_len: u32::try_from(self.extradata.len()).map_err(|_| FormatError::Invalid("extradata"))?.into(),
        };
        let mut v = raw.as_bytes().to_vec();
        v.extend_from_slice(&self.extradata);
        Ok(v)
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        let (raw, rest) = TrackInfoRaw::read_from_prefix(b).map_err(|_| FormatError::Short)?;
        if raw.version != 1 {
            return Err(FormatError::Version(raw.version as u16));
        }
        let n = raw.extradata_len.get() as usize;
        if rest.len() != n {
            return Err(FormatError::Invalid("extradata_len"));
        }
        if raw.timebase_num.get() == 0 || raw.timebase_den.get() == 0 {
            return Err(FormatError::Invalid("timebase"));
        }
        Ok(TrackInfo {
            kind: TrackKind::try_from(raw.kind)?,
            codec: raw.codec,
            timebase_num: raw.timebase_num.get(),
            timebase_den: raw.timebase_den.get(),
            width: raw.width.get(),
            height: raw.height.get(),
            sample_rate: raw.sample_rate.get(),
            channels: raw.channels.get(),
            extradata: rest.to_vec(),
        })
    }
}

// ---------------------------------------------------------------------------
// Segment summary (§3.3)
// ---------------------------------------------------------------------------

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
struct SummaryRaw {
    magic: U32,
    crc: U32,
    seg_seq: U64,
    t_last: I64,
    nrecs: U32,
    nraps: U16,
    flags: U16,
    epoch_last: U32,
    hdr_crc: U32,
}

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned, Clone, Copy)]
#[repr(C)]
struct RapRaw {
    offset: U32,
    track_id: u8,
    ftype: u8,
    rsvd: U16,
    pts: I64,
    t_key: I64,
}

const _: () = assert!(size_of::<SummaryRaw>() == 40);
const _: () = assert!(size_of::<RapRaw>() == 24);

pub const MAX_RAPS: usize = (BLOCK_SIZE - size_of::<SummaryRaw>()) / size_of::<RapRaw>();

pub mod sflags {
    pub const TRUNCATED: u16 = 1 << 0;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RapEntry {
    pub offset: u32,
    pub track_id: u8,
    pub ftype: FType,
    pub pts: i64,
    pub t_key: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub seg_seq: u64,
    /// CRC of the segment header this summary belongs to. It binds the
    /// summary to that header (volume, seq, position, `t_first`): after a
    /// reformat, segments get the same seqs at the same positions, and a
    /// stale summary must not match a new header with the same `seg_seq`.
    pub hdr_crc: u32,
    pub t_last: i64,
    pub nrecs: u32,
    pub flags: u16,
    pub epoch_last: u32,
    pub raps: Vec<RapEntry>,
}

impl Summary {
    pub fn is_truncated(&self) -> bool {
        self.flags & sflags::TRUNCATED != 0
    }

    /// Encode; RAP tables longer than `MAX_RAPS` are truncated and flagged.
    pub fn encode(&self) -> Result<Box<Block>> {
        if self.seg_seq == 0 {
            return Err(FormatError::Invalid("seg_seq"));
        }
        let n = self.raps.len().min(MAX_RAPS);
        let mut flags = self.flags;
        if self.raps.len() > MAX_RAPS {
            flags |= sflags::TRUNCATED;
        }
        let raw = SummaryRaw {
            magic: MAGIC_SUM.into(),
            crc: 0.into(),
            seg_seq: self.seg_seq.into(),
            t_last: self.t_last.into(),
            nrecs: self.nrecs.into(),
            nraps: (n as u16).into(),
            flags: flags.into(),
            epoch_last: self.epoch_last.into(),
            hdr_crc: self.hdr_crc.into(),
        };
        let mut b = new_block();
        let hs = size_of::<SummaryRaw>();
        b[..hs].copy_from_slice(raw.as_bytes());
        for (i, r) in self.raps[..n].iter().enumerate() {
            let rr = RapRaw {
                offset: r.offset.into(),
                track_id: r.track_id,
                ftype: r.ftype as u8,
                rsvd: 0.into(),
                pts: r.pts.into(),
                t_key: r.t_key.into(),
            };
            let o = hs + i * size_of::<RapRaw>();
            b[o..o + size_of::<RapRaw>()].copy_from_slice(rr.as_bytes());
        }
        seal(&mut b);
        Ok(b)
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        check_block(b, MAGIC_SUM)?;
        let (raw, rest) = SummaryRaw::read_from_prefix(b).map_err(|_| FormatError::Short)?;
        let n = raw.nraps.get() as usize;
        if n > MAX_RAPS {
            return Err(FormatError::Invalid("nraps"));
        }
        let (raps_raw, _) = <[RapRaw]>::ref_from_prefix_with_elems(rest, n).map_err(|_| FormatError::Short)?;
        let mut raps = Vec::with_capacity(n);
        for r in raps_raw {
            let ftype = FType::try_from(r.ftype)?;
            if !ftype.is_rap() {
                return Err(FormatError::Invalid("rap ftype"));
            }
            raps.push(RapEntry {
                offset: r.offset.get(),
                track_id: r.track_id,
                ftype,
                pts: r.pts.get(),
                t_key: r.t_key.get(),
            });
        }
        if raw.seg_seq.get() == 0 {
            return Err(FormatError::Invalid("seg_seq"));
        }
        Ok(Summary {
            seg_seq: raw.seg_seq.get(),
            hdr_crc: raw.hdr_crc.get(),
            t_last: raw.t_last.get(),
            nrecs: raw.nrecs.get(),
            flags: raw.flags.get(),
            epoch_last: raw.epoch_last.get(),
            raps,
        })
    }
}

// ---------------------------------------------------------------------------
// Directory (§7.5)
// ---------------------------------------------------------------------------

/// One earlier segment as a directory record describes it: the fields of its
/// header and its summary that the segment index (§7.4) uses. A directory
/// lists only segments whose header and summary were durable before it was
/// written, so a reader may take these instead of reading them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirEntry {
    pub seg_idx: u32,
    pub seg_seq: u64,
    /// Header `epoch` and `t_first`.
    pub epoch: u32,
    pub t_first: i64,
    /// Summary `t_last`, `epoch_last` and `flags`.
    pub t_last: i64,
    pub epoch_last: u32,
    pub sum_flags: u16,
    /// The segment header's CRC (as its summary records it).
    pub hdr_crc: u32,
}

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
struct DirEntryRaw {
    seg_idx: U32,
    epoch: U32,
    seg_seq: U64,
    t_first: I64,
    t_last: I64,
    epoch_last: U32,
    sum_flags: U16,
    rsvd: U16,
    hdr_crc: U32,
    rsvd2: U32,
}

#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
#[repr(C)]
struct DirHdrRaw {
    count: U32,
    rsvd: U32,
}

const _: () = assert!(size_of::<DirEntryRaw>() == 48);
pub const DIR_ENTRY_SIZE: usize = size_of::<DirEntryRaw>();
/// Most entries in one directory record (so `dir_every` ≤ this).
pub const MAX_DIR_ENTRIES: usize = 256;

/// Payload bytes of a directory record with `n` entries.
pub const fn dir_payload_len(n: usize) -> usize {
    size_of::<DirHdrRaw>() + n * DIR_ENTRY_SIZE
}

pub fn encode_dir(entries: &[DirEntry]) -> Result<Vec<u8>> {
    if entries.len() > MAX_DIR_ENTRIES {
        return Err(FormatError::Invalid("dir entries"));
    }
    let mut out = Vec::with_capacity(dir_payload_len(entries.len()));
    let hdr = DirHdrRaw { count: U32::new(entries.len() as u32), rsvd: U32::new(0) };
    out.extend_from_slice(hdr.as_bytes());
    for e in entries {
        let r = DirEntryRaw {
            seg_idx: U32::new(e.seg_idx),
            epoch: U32::new(e.epoch),
            seg_seq: U64::new(e.seg_seq),
            t_first: I64::new(e.t_first),
            t_last: I64::new(e.t_last),
            epoch_last: U32::new(e.epoch_last),
            sum_flags: U16::new(e.sum_flags),
            rsvd: U16::new(0),
            hdr_crc: U32::new(e.hdr_crc),
            rsvd2: U32::new(0),
        };
        out.extend_from_slice(r.as_bytes());
    }
    Ok(out)
}

/// Decodes a directory payload. Entries must have strictly increasing,
/// nonzero `seg_seq`.
pub fn decode_dir(b: &[u8]) -> Result<Vec<DirEntry>> {
    let (hdr, rest) = DirHdrRaw::read_from_prefix(b).map_err(|_| FormatError::Short)?;
    let n = hdr.count.get() as usize;
    if n > MAX_DIR_ENTRIES || rest.len() != n * DIR_ENTRY_SIZE {
        return Err(FormatError::Invalid("dir count"));
    }
    let mut out: Vec<DirEntry> = Vec::with_capacity(n);
    for c in rest.chunks_exact(DIR_ENTRY_SIZE) {
        let r = DirEntryRaw::read_from_bytes(c).map_err(|_| FormatError::Short)?;
        let e = DirEntry {
            seg_idx: r.seg_idx.get(),
            seg_seq: r.seg_seq.get(),
            epoch: r.epoch.get(),
            t_first: r.t_first.get(),
            t_last: r.t_last.get(),
            epoch_last: r.epoch_last.get(),
            sum_flags: r.sum_flags.get(),
            hdr_crc: r.hdr_crc.get(),
        };
        if e.seg_seq == 0 || out.last().is_some_and(|p| p.seg_seq >= e.seg_seq) {
            return Err(FormatError::Invalid("dir order"));
        }
        out.push(e);
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
