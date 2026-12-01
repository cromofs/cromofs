//! Several member cards as one device (SPEC §2, multi-card volumes).
//!
//! [`MultiDev`] lays its members end to end in one address space, each at
//! the offset its predecessors' sizes add up to, whether or not they are
//! present. A [`Volume`](crate::Volume) on it maps a segment to its member;
//! nothing else in the library knows about members, except through
//! [`BlockDev::members`]: a member that is missing reads and writes with an
//! error, as a range of bad segments does (§7.3), and one that is
//! read-only refuses writes.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, RwLock};

use cromo_format::{BLOCK_SIZE, MAX_SEG_SIZE, MIN_SEG_SIZE, Superblock};

use crate::dev::{BlockDev, MemberInfo, MemberState};
use crate::volume::{Error, Result};

/// Consecutive failed writes after which a member counts as failed.
const FAIL_AFTER: u32 = 4;

struct Slot<D> {
    base: u64,
    size: u64,
    dev: RwLock<Option<Arc<D>>>,
    read_only: AtomicBool,
    failed: AtomicBool,
    /// Written since its last flush.
    dirty: AtomicBool,
    write_errors: AtomicU32,
}

impl<D> Slot<D> {
    fn state(&self) -> MemberState {
        if self.failed.load(Ordering::SeqCst) || self.dev.read().unwrap().is_none() {
            MemberState::Missing
        } else if self.read_only.load(Ordering::SeqCst) {
            MemberState::ReadOnly
        } else {
            MemberState::Ok
        }
    }
}

pub struct MultiDev<D> {
    slots: Vec<Slot<D>>,
}

fn gone(m: usize) -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, format!("member {m} is missing"))
}

/// A device's superblock: SB0, else SB1 at the last whole segment of any
/// legal segment size (as [`Volume::open`](crate::Volume::open) finds it).
pub(crate) fn read_superblock<D: BlockDev + ?Sized>(dev: &D, base: u64, size: u64) -> Option<(Superblock, bool)> {
    let mut b = vec![0u8; BLOCK_SIZE];
    let accept = |sb: Superblock| (sb.dev_bytes <= size).then_some(sb);
    if size >= BLOCK_SIZE as u64 && dev.read_at(&mut b, base).is_ok() {
        if let Some(sb) = Superblock::decode(&b).ok().and_then(accept) {
            return Some((sb, true));
        }
    }
    let mut s = MIN_SEG_SIZE as u64;
    while s <= MAX_SEG_SIZE as u64 {
        // SB1 is at the start of the last whole segment of the device as
        // formatted; assumes the device size hasn't changed since mkfs.
        if size / s >= 4 {
            let off = (size / s - 1) * s;
            if dev.read_at(&mut b, base + off).is_ok() {
                if let Some(sb) = Superblock::decode(&b).ok().and_then(accept) {
                    if sb.seg_size as u64 == s && sb.sb1_seg() * s == off {
                        return Some((sb, false));
                    }
                }
            }
        }
        s *= 2;
    }
    None
}

impl<D: BlockDev> MultiDev<D> {
    /// Assemble a volume from the member devices that are there, in any
    /// order. Members that are absent are left out: the volume is degraded
    /// (R2.14). A device that holds an ordinary single-device volume, or
    /// nothing, becomes a one-member `MultiDev` that behaves as the device.
    pub fn open(devs: Vec<D>) -> Result<Self> {
        if devs.is_empty() {
            return Err(Error::InvalidArgument("no devices".into()));
        }
        let sbs: Vec<Option<Superblock>> = devs.iter().map(|d| read_superblock(d, 0, d.size()).map(|x| x.0)).collect();
        let Some(first) = sbs.iter().flatten().find(|sb| sb.is_multi()) else {
            if devs.len() != 1 {
                return Err(Error::Geometry("several devices given, but none holds a multi-card volume".into()));
            }
            let size = devs[0].size();
            return Ok(Self::from_slots(vec![(size, devs.into_iter().next())]));
        };
        let mut slots: Vec<(u64, Option<D>)> = first.members.iter().map(|m| (m.dev_bytes, None)).collect();
        for (dev, sb) in devs.into_iter().zip(&sbs) {
            let Some(sb) = sb else {
                return Err(Error::Geometry("a device holds no CromoFS superblock".into()));
            };
            // The same volume: everything but the member's own index and size.
            if !sb.is_multi() || sb.for_member(first.member_idx as usize) != *first {
                return Err(Error::Geometry("the devices are not members of one volume".into()));
            }
            let slot = &mut slots[sb.member_idx as usize];
            if slot.1.is_some() {
                return Err(Error::Geometry(format!("two devices claim to be member {}", sb.member_idx)));
            }
            if dev.size() < slot.0 {
                return Err(Error::Geometry(format!("member {} is smaller than when formatted", sb.member_idx)));
            }
            slot.1 = Some(dev);
        }
        Ok(Self::from_slots(slots))
    }

    /// Members of the given sizes, present or not, without looking at them.
    pub fn from_slots(members: Vec<(u64, Option<D>)>) -> Self {
        let mut base = 0;
        let slots = members
            .into_iter()
            .map(|(size, dev)| {
                let s = Slot {
                    base,
                    size,
                    dev: RwLock::new(dev.map(Arc::new)),
                    read_only: AtomicBool::new(false),
                    failed: AtomicBool::new(false),
                    dirty: AtomicBool::new(false),
                    write_errors: AtomicU32::new(0),
                };
                base += size;
                s
            })
            .collect();
        MultiDev { slots }
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Member `m`'s device, if present.
    pub fn member(&self, m: usize) -> Option<Arc<D>> {
        self.slots.get(m)?.dev.read().unwrap().clone()
    }

    pub fn state(&self, m: usize) -> MemberState {
        self.slots[m].state()
    }

    /// The card was pulled: member `m` is missing from now on.
    pub fn detach(&self, m: usize) -> Option<Arc<D>> {
        self.slots[m].dev.write().unwrap().take()
    }

    /// The card is back. The caller has checked it is this volume's member
    /// `m` ([`MultiDev::check_member`]).
    pub fn attach(&self, m: usize, dev: D) -> Result<()> {
        let s = &self.slots[m];
        if dev.size() < s.size {
            return Err(Error::Geometry(format!("member {m} is smaller than when formatted")));
        }
        *s.dev.write().unwrap() = Some(Arc::new(dev));
        s.failed.store(false, Ordering::SeqCst);
        s.read_only.store(false, Ordering::SeqCst);
        s.write_errors.store(0, Ordering::SeqCst);
        s.dirty.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Which member of the volume described by `sb` the device `dev` is, if
    /// it is one: same volume, and the member index its superblock names.
    pub fn check_member(sb: &Superblock, dev: &D) -> Option<usize> {
        let (found, _) = read_superblock(dev, 0, dev.size())?;
        let m = found.member_idx as usize;
        (sb.is_multi() && m < sb.members.len() && found == sb.for_member(m)).then_some(m)
    }

    /// Mark member `m` read-only (its card reports end of life, R10.2).
    pub fn set_read_only(&self, m: usize) {
        self.slots[m].read_only.store(true, Ordering::SeqCst);
    }

    /// The slot holding `off..off + len`; an access never spans members.
    fn slot(&self, off: u64, len: usize) -> io::Result<(usize, &Slot<D>)> {
        let m = self.slots.partition_point(|s| s.base + s.size <= off);
        match self.slots.get(m) {
            Some(s) if off + len as u64 <= s.base + s.size => Ok((m, s)),
            _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "access outside or across member devices")),
        }
    }

    fn live(&self, m: usize, s: &Slot<D>) -> io::Result<Arc<D>> {
        if s.failed.load(Ordering::SeqCst) {
            return Err(gone(m));
        }
        s.dev.read().unwrap().clone().ok_or_else(|| gone(m))
    }

    fn any_writable(&self) -> bool {
        self.slots.iter().any(|s| s.state() == MemberState::Ok)
    }
}

impl<D: BlockDev> BlockDev for MultiDev<D> {
    fn size(&self) -> u64 {
        self.slots.last().map_or(0, |s| s.base + s.size)
    }

    fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        let (m, s) = self.slot(off, buf.len())?;
        self.live(m, s)?.read_at(buf, off - s.base)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> io::Result<()> {
        let (m, s) = self.slot(off, buf.len())?;
        let single = self.slots.len() == 1;
        let dev = self.live(m, s)?;
        if s.read_only.load(Ordering::SeqCst) && !single {
            return Err(io::Error::other(format!("member {m} is read-only")));
        }
        match dev.write_at(buf, off - s.base) {
            Ok(()) => {
                s.dirty.store(true, Ordering::SeqCst);
                s.write_errors.store(0, Ordering::SeqCst);
                Ok(())
            }
            Err(e) if single => Err(e),
            Err(e) if e.kind() == io::ErrorKind::ReadOnlyFilesystem => {
                // One worn-out card does not make the volume read-only; the
                // last one does.
                s.read_only.store(true, Ordering::SeqCst);
                if self.any_writable() { Err(io::Error::other(format!("member {m} is read-only"))) } else { Err(e) }
            }
            Err(e) => {
                if s.write_errors.fetch_add(1, Ordering::SeqCst) + 1 >= FAIL_AFTER {
                    s.failed.store(true, Ordering::SeqCst);
                }
                Err(e)
            }
        }
    }

    /// Flush every member written since its last flush, in parallel. A
    /// member that fails to flush has failed: its zones are lost with it
    /// (R2.14), and the flush succeeds for the others.
    fn flush(&self) -> io::Result<()> {
        let dirty: Vec<(usize, &Slot<D>, Arc<D>)> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.dirty.swap(false, Ordering::SeqCst))
            .filter_map(|(m, s)| Some((m, s, self.live(m, s).ok()?)))
            .collect();
        let results: Vec<io::Result<()>> = match dirty.as_slice() {
            [] => return Ok(()),
            [(_, _, d)] => vec![d.flush()],
            _ => std::thread::scope(|sc| {
                let hs: Vec<_> = dirty.iter().map(|(_, _, d)| sc.spawn(|| d.flush())).collect();
                hs.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(io::Error::other("flush panicked")))).collect()
            }),
        };
        if self.slots.len() == 1 {
            return results.into_iter().next().unwrap();
        }
        for ((_, s, _), r) in dirty.iter().zip(&results) {
            if r.is_err() {
                s.failed.store(true, Ordering::SeqCst);
            }
        }
        if self.slots.iter().all(|s| s.state() == MemberState::Missing) {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "every member has failed"));
        }
        Ok(())
    }

    fn discard(&self, off: u64, len: u64) -> io::Result<()> {
        let (m, s) = self.slot(off, len as usize)?;
        self.live(m, s)?.discard(off - s.base, len)
    }

    fn members(&self) -> Vec<MemberInfo> {
        self.slots.iter().map(|s| MemberInfo { base: s.base, size: s.size, state: s.state() }).collect()
    }
}
