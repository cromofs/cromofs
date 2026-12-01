//! Reading from the card, the bucket, or both (R12.8, R12.9).
//!
//! [`VirtualDev`] is a read-only block device assembled from segment
//! sources. It lays every segment of every log out by sequence number, as
//! a pool volume (SPEC §4) whose zones each hold a run of consecutive
//! segments, and synthesizes the superblock for that layout. Opened with
//! [`Volume::open_virtual`], it is read by the same `LogReader`, `Playhead`
//! and `AdaptivePlayhead` as a card: they need frames by time, not a device.
//!
//! A segment is asked of each source in turn. With the card first and the
//! bucket second, the card serves what it still holds and the bucket the
//! history the card has reclaimed.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};

use cromo::{BlockDev, Volume, live_segments};
use cromo_format::{BLOCK_SIZE, Block, LogDesc, SegHeader, Superblock};

use crate::keys;
use crate::store::ObjectStore;

/// Segments per zone of the virtual layout.
const ZONE: u32 = 32;
/// Room past the newest segment known when the view was built, in zones,
/// for a recording that goes on.
const GROWTH: u32 = 64;
/// Reads up to this size are ranged requests; larger ones fetch the object.
const SMALL_READ: usize = 64 * 1024;

pub trait SegmentSource: Send + Sync {
    /// The volume's superblock (for the geometry and log names).
    fn superblock(&self) -> io::Result<Superblock>;
    /// The lowest and highest `seg_seq` of `log` the source may hold.
    fn range(&self, log: u16) -> Option<(u64, u64)>;
    /// Fill `buf` from offset `off` of segment `seq`, if the source holds it.
    fn read(&self, log: u16, seq: u64, off: u32, buf: &mut [u8]) -> io::Result<Got>;
    /// Look again at what the source holds.
    fn refresh(&self) -> io::Result<()>;
}

/// A source's answer to a read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Got {
    Yes,
    /// The source does not hold the segment.
    No,
    /// The source thought it held the segment and found it gone (the card
    /// reused it): what it knows is out of date.
    Stale,
}

// ---------------------------------------------------------------------------
// The bucket
// ---------------------------------------------------------------------------

/// A cached segment: `(log, seg_seq)` and its bytes.
type Cached = ((u16, u64), Arc<Vec<u8>>);

pub struct ObjectSource<S: ObjectStore> {
    store: S,
    vol_key: String,
    sb: Superblock,
    /// Per log: the `seg_seq`s that have an object.
    have: Mutex<Vec<BTreeSet<u64>>>,
    /// Whole segments, most recently used last.
    cache: Mutex<VecDeque<Cached>>,
    cache_segs: usize,
    /// Header blocks: closed segments never change.
    headers: Mutex<HashMap<(u16, u64), Box<Block>>>,
}

impl<S: ObjectStore> ObjectSource<S> {
    /// The volume `vol_uuid` under `prefix`, caching up to `cache_segs`
    /// whole segments.
    pub fn open(store: S, prefix: &str, vol_uuid: &[u8; 16], cache_segs: usize) -> io::Result<Self> {
        let vol_key = keys::volume(prefix, vol_uuid);
        let block = store.get(&keys::superblock(&vol_key))?;
        let block = block.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no superblock object"))?;
        let sb = Superblock::decode(&block).map_err(io::Error::other)?;
        let src = ObjectSource {
            store,
            vol_key,
            have: Mutex::new(vec![BTreeSet::new(); sb.logs.len()]),
            sb,
            cache: Mutex::new(VecDeque::new()),
            cache_segs: cache_segs.max(1),
            headers: Mutex::new(HashMap::new()),
        };
        src.refresh()?;
        Ok(src)
    }

    fn key(&self, log: u16, seq: u64) -> String {
        keys::seg(&self.vol_key, &self.sb.logs[log as usize].name, seq)
    }

    fn whole(&self, log: u16, seq: u64) -> io::Result<Option<Arc<Vec<u8>>>> {
        let mut cache = self.cache.lock().unwrap();
        if let Some(i) = cache.iter().position(|(k, _)| *k == (log, seq)) {
            let hit = cache.remove(i).unwrap();
            cache.push_back(hit.clone());
            return Ok(Some(hit.1));
        }
        drop(cache);
        let Some(data) = self.store.get(&self.key(log, seq))? else { return Ok(None) };
        let data = Arc::new(data);
        let mut cache = self.cache.lock().unwrap();
        cache.push_back(((log, seq), data.clone()));
        while cache.len() > self.cache_segs {
            cache.pop_front();
        }
        Ok(Some(data))
    }
}

impl<S: ObjectStore> SegmentSource for ObjectSource<S> {
    fn superblock(&self) -> io::Result<Superblock> {
        Ok(self.sb.clone())
    }

    fn range(&self, log: u16) -> Option<(u64, u64)> {
        let have = self.have.lock().unwrap();
        let h = have.get(log as usize)?;
        Some((*h.first()?, *h.last()?))
    }

    fn read(&self, log: u16, seq: u64, off: u32, buf: &mut [u8]) -> io::Result<Got> {
        if !self.have.lock().unwrap().get(log as usize).is_some_and(|h| h.contains(&seq)) {
            return Ok(Got::No);
        }
        let header_only = off == 0 && buf.len() == BLOCK_SIZE;
        if header_only {
            if let Some(b) = self.headers.lock().unwrap().get(&(log, seq)) {
                buf.copy_from_slice(&b[..]);
                return Ok(Got::Yes);
            }
        }
        let got = if buf.len() <= SMALL_READ {
            self.store.get_range(&self.key(log, seq), off as u64, buf.len())?
        } else {
            self.whole(log, seq)?.map(|d| d.get(off as usize..).unwrap_or_default()[..].to_vec())
        };
        let Some(got) = got else { return Ok(Got::No) };
        if got.len() < buf.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "segment object is short"));
        }
        buf.copy_from_slice(&got[..buf.len()]);
        if header_only {
            let mut b: Box<Block> = Box::new([0; BLOCK_SIZE]);
            b.copy_from_slice(buf);
            self.headers.lock().unwrap().insert((log, seq), b);
        }
        Ok(Got::Yes)
    }

    fn refresh(&self) -> io::Result<()> {
        for (l, log) in self.sb.logs.iter().enumerate() {
            // Objects are only ever added: list from the newest known.
            let prefix = keys::seg_prefix(&self.vol_key, &log.name);
            let newest = self.have.lock().unwrap()[l].last().copied();
            let mut after = newest.map_or(String::new(), |s| self.key(l as u16, s));
            loop {
                let page = self.store.list(&prefix, &after, 1000)?;
                let Some(last) = page.last().cloned() else { break };
                self.have.lock().unwrap()[l].extend(page.iter().filter_map(|k| keys::seq_of(k)));
                after = last;
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// The card
// ---------------------------------------------------------------------------

pub struct CardSource<D: BlockDev> {
    vol: Volume<D>,
    /// Per log: where each live `seg_seq` is on the card.
    at: Mutex<Vec<HashMap<u64, u32>>>,
}

impl<D: BlockDev> CardSource<D> {
    pub fn new(vol: Volume<D>) -> io::Result<Self> {
        let src = CardSource { at: Mutex::new(vec![HashMap::new(); vol.superblock().logs.len()]), vol };
        src.refresh()?;
        Ok(src)
    }
}

impl<D: BlockDev> SegmentSource for CardSource<D> {
    fn superblock(&self) -> io::Result<Superblock> {
        Ok(self.vol.superblock().clone())
    }

    fn range(&self, log: u16) -> Option<(u64, u64)> {
        let at = self.at.lock().unwrap();
        let m = at.get(log as usize)?;
        Some((*m.keys().min()?, *m.keys().max()?))
    }

    fn read(&self, log: u16, seq: u64, off: u32, buf: &mut [u8]) -> io::Result<Got> {
        let Some(idx) = self.at.lock().unwrap().get(log as usize).and_then(|m| m.get(&seq).copied()) else {
            return Ok(Got::No);
        };
        let base = self.vol.seg_offset(log, idx).map_err(io::Error::other)?;
        if self.vol.dev().read_at(buf, base + off as u64).is_err() {
            return Ok(Got::No);
        }
        // The card may have reused the segment since we looked (R12.9).
        // The writer replaces the header before anything else in a segment
        // (SPEC R6.4), so a header that still carries `seq` after the data
        // was read means the data is that segment's.
        let mut head = [0u8; BLOCK_SIZE];
        if self.vol.dev().read_at(&mut head, base).is_err() {
            return Ok(Got::No);
        }
        let sb = self.vol.superblock();
        let same =
            SegHeader::decode(&head).is_ok_and(|h| h.vol_uuid == sb.vol_uuid && h.log_id == log && h.seg_seq == seq);
        Ok(if same { Got::Yes } else { Got::Stale })
    }

    fn refresh(&self) -> io::Result<()> {
        for l in 0..self.vol.superblock().logs.len() {
            let live = live_segments(&self.vol, l as u16).map_err(io::Error::other)?;
            self.at.lock().unwrap()[l] = live.into_iter().map(|(idx, h)| (h.seg_seq, idx)).collect();
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// The view
// ---------------------------------------------------------------------------

pub struct VirtualDev {
    sources: Vec<Box<dyn SegmentSource>>,
    sb: Superblock,
    block: Box<Block>,
    /// Per log: the `seg_seq` at the start of its part of the layout.
    base: Vec<u64>,
    /// Segments per log in the layout.
    cap: u32,
}

impl VirtualDev {
    /// A view of the volume the sources hold, tried in the order given.
    pub fn new(sources: Vec<Box<dyn SegmentSource>>) -> io::Result<Self> {
        let real = sources.iter().find_map(|s| s.superblock().ok());
        let real =
            real.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no source has the volume's superblock"))?;
        let nlogs = real.logs.len();
        let z = ZONE as u64;
        let mut base = vec![1u64; nlogs];
        let mut need = 0u64;
        for (l, b) in base.iter_mut().enumerate() {
            let ranges: Vec<(u64, u64)> = sources.iter().filter_map(|s| s.range(l as u16)).collect();
            let (Some(min), Some(max)) = (ranges.iter().map(|r| r.0).min(), ranges.iter().map(|r| r.1).max()) else {
                continue;
            };
            // Zones start at sequence numbers ≡ 1 (mod ZONE).
            *b = (min - 1) / z * z + 1;
            need = need.max(max - *b + 1);
        }
        let cap = (need.div_ceil(z) + GROWTH as u64) * z;
        let total = cap.checked_mul(nlogs as u64).filter(|t| *t <= u32::MAX as u64);
        let total = total.ok_or_else(|| io::Error::other("too many segments for one view"))?;
        let logs = real.logs.iter();
        let sb = Superblock {
            dev_bytes: (total + 2) * real.seg_size as u64,
            logs: logs.map(|l| LogDesc { first_seg: 0, nsegs: 0, ..l.clone() }).collect(),
            zone_segs: ZONE,
            member_idx: 0,
            members: Vec::new(),
            ..real
        };
        let block = sb.encode().map_err(io::Error::other)?;
        Ok(VirtualDev { sources, sb, block, base, cap: cap as u32 })
    }

    /// Look again at what every source holds (new uploads, the card's ring
    /// moving on). A source that cannot be reached keeps what it knew.
    pub fn refresh(&self) {
        for s in &self.sources {
            let _ = s.refresh();
        }
    }

    /// The log and `seg_seq` at data-area index `idx` of the layout.
    fn locate(&self, idx: u64) -> Option<(u16, u64)> {
        let l = idx / self.cap as u64;
        Some((l as u16, self.base.get(l as usize)? + idx % self.cap as u64))
    }
}

impl BlockDev for VirtualDev {
    fn size(&self) -> u64 {
        self.sb.dev_bytes
    }

    fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        let seg = self.sb.seg_size as u64;
        let (k, intra) = (off / seg, off % seg);
        buf.fill(0);
        if intra + buf.len() as u64 > seg {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "read across segments"));
        }
        if k == 0 || k == self.sb.sb1_seg() {
            // SB0 and SB1: the synthesized superblock, then zeros.
            if intra < BLOCK_SIZE as u64 {
                let n = buf.len().min(BLOCK_SIZE - intra as usize);
                buf[..n].copy_from_slice(&self.block[intra as usize..][..n]);
            }
            return Ok(());
        }
        let Some((log, seq)) = self.locate(k - 1) else { return Ok(()) };
        let mut failed = None;
        for attempt in 0..2 {
            let mut stale = false;
            failed = None;
            for s in &self.sources {
                match s.read(log, seq, intra as u32, buf) {
                    Ok(Got::Yes) => return Ok(()),
                    Ok(Got::No) => {}
                    Ok(Got::Stale) => stale = true,
                    Err(e) => failed = Some(e),
                }
            }
            // A source found its picture out of date: the segment has
            // moved on (the card reclaimed it, and it may be in the bucket
            // by now). Look again, once.
            if !stale || attempt == 1 {
                break;
            }
            self.refresh();
        }
        // Nowhere: never written, lost before upload, or beyond the newest.
        // That reads as an empty segment, unless a source that might have
        // had it could not be asked.
        buf.fill(0);
        failed.map_or(Ok(()), Err)
    }

    fn write_at(&self, _buf: &[u8], _off: u64) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::ReadOnlyFilesystem, "a view of a mirrored volume is read-only"))
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
}
