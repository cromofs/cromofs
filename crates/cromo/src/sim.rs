//! Simulated block device with crash, torn-write and fault injection
//! (docs/implementation.md, "SimDev crash model").
//!
//! Model: writes are visible to reads immediately but are only *durable*
//! after `flush()`. At a crash, the persisted image is all flushed data plus
//! an arbitrary subset of pending (unflushed) writes, applied in arbitrary
//! order, each possibly torn at 512-byte sector granularity.

use std::io;
use std::ops::Range;
use std::sync::Mutex;

use rand::Rng;
use rand::seq::SliceRandom;

use crate::dev::BlockDev;

pub const SIM_SECTOR: u64 = 512;

#[derive(Debug, Clone, Default)]
pub struct Faults {
    /// Reads overlapping these ranges fail with EIO.
    pub eio_reads: Vec<Range<u64>>,
    /// Writes overlapping these ranges fail with EIO (nothing is written).
    pub eio_writes: Vec<Range<u64>>,
    /// After this many bytes have been written, writes fail as read-only.
    pub write_protect_after: Option<u64>,
    /// Power cut after this many writes, mid-operation: later writes and
    /// flushes still succeed (the host doesn't know yet) but nothing more
    /// becomes durable or pending. Follow with [`SimDev::crash`].
    pub power_cut_after_writes: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
pub struct CrashOpts {
    /// Probability a pending write persists completely.
    pub p_keep: f64,
    /// Probability a pending write persists torn (random subset of sectors).
    pub p_tear: f64,
}

impl Default for CrashOpts {
    fn default() -> Self {
        CrashOpts { p_keep: 0.5, p_tear: 0.3 }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SimStats {
    pub bytes_written: u64,
    pub writes: u64,
    pub flushes: u64,
    /// Flushes that took effect (before any power cut).
    pub durable_flushes: u64,
}

struct Pending {
    off: u64,
    data: Vec<u8>,
}

struct State {
    /// What reads observe.
    cur: Vec<u8>,
    /// What survives a crash with no pending writes.
    durable: Vec<u8>,
    pending: Vec<Pending>,
    faults: Faults,
    stats: SimStats,
    /// Writes must be aligned (offset and length) to this.
    write_align: u64,
}

pub struct SimDev {
    st: Mutex<State>,
}

fn overlaps(r: &Range<u64>, off: u64, len: u64) -> bool {
    off < r.end && r.start < off + len
}

impl SimDev {
    pub fn new(size: u64) -> Self {
        Self::from_image(vec![0u8; size as usize])
    }

    /// A device whose current and durable contents are `img`.
    pub fn from_image(img: Vec<u8>) -> Self {
        SimDev {
            st: Mutex::new(State {
                cur: img.clone(),
                durable: img,
                pending: Vec::new(),
                faults: Faults::default(),
                stats: SimStats::default(),
                write_align: SIM_SECTOR,
            }),
        }
    }

    pub fn set_faults(&self, f: Faults) {
        self.st.lock().unwrap().faults = f;
    }

    /// Require writes aligned to `align` (e.g. the pad unit, to check I5).
    pub fn set_write_align(&self, align: u64) {
        self.st.lock().unwrap().write_align = align;
    }

    pub fn stats(&self) -> SimStats {
        self.st.lock().unwrap().stats
    }

    /// Current contents (as reads see them).
    pub fn image(&self) -> Vec<u8> {
        self.st.lock().unwrap().cur.clone()
    }

    /// A `power_cut_after_writes` fault has triggered.
    pub fn is_cut(&self) -> bool {
        let st = self.st.lock().unwrap();
        st.faults.power_cut_after_writes.is_some_and(|n| st.stats.writes >= n)
    }

    pub fn pending_writes(&self) -> usize {
        self.st.lock().unwrap().pending.len()
    }

    /// Simulate power loss: returns a fresh device holding what persisted.
    /// `self` is left unchanged so a test can crash the same state repeatedly.
    pub fn crash(&self, rng: &mut impl Rng, opts: CrashOpts) -> SimDev {
        let st = self.st.lock().unwrap();
        let mut img = st.durable.clone();
        let mut order: Vec<usize> = (0..st.pending.len()).collect();
        order.shuffle(rng);
        for i in order {
            let p = &st.pending[i];
            let r: f64 = rng.random();
            if r < opts.p_tear {
                for (s, chunk) in p.data.chunks(SIM_SECTOR as usize).enumerate() {
                    if rng.random_bool(0.5) {
                        let o = (p.off + s as u64 * SIM_SECTOR) as usize;
                        img[o..o + chunk.len()].copy_from_slice(chunk);
                    }
                }
            } else if r < opts.p_tear + opts.p_keep {
                let o = p.off as usize;
                img[o..o + p.data.len()].copy_from_slice(&p.data);
            }
        }
        SimDev::from_image(img)
    }

    /// Deterministic crash: pending write number `i` (in issue order)
    /// persists completely iff `keep(i)`.
    pub fn crash_select(&self, keep: impl Fn(usize) -> bool) -> SimDev {
        let st = self.st.lock().unwrap();
        let mut img = st.durable.clone();
        for (i, p) in st.pending.iter().enumerate() {
            if keep(i) {
                img[p.off as usize..p.off as usize + p.data.len()].copy_from_slice(&p.data);
            }
        }
        SimDev::from_image(img)
    }

    /// Flip `n` random bits within `range` of both durable and current data
    /// (simulates media corruption of already-flushed data).
    pub fn flip_bits(&self, rng: &mut impl Rng, range: Range<u64>, n: usize) {
        let mut st = self.st.lock().unwrap();
        for _ in 0..n {
            let byte = rng.random_range(range.clone()) as usize;
            let bit = 1u8 << rng.random_range(0..8);
            st.durable[byte] ^= bit;
            st.cur[byte] ^= bit;
        }
    }
}

fn check(off: u64, len: usize, size: usize) -> io::Result<()> {
    if off % SIM_SECTOR != 0 || len as u64 % SIM_SECTOR != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "unaligned I/O"));
    }
    if off as usize + len > size {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "I/O beyond end of device"));
    }
    Ok(())
}

impl BlockDev for SimDev {
    fn size(&self) -> u64 {
        self.st.lock().unwrap().cur.len() as u64
    }

    fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        let st = self.st.lock().unwrap();
        check(off, buf.len(), st.cur.len())?;
        if st.faults.eio_reads.iter().any(|r| overlaps(r, off, buf.len() as u64)) {
            return Err(io::Error::other("simulated read EIO"));
        }
        buf.copy_from_slice(&st.cur[off as usize..off as usize + buf.len()]);
        Ok(())
    }

    fn write_at(&self, buf: &[u8], off: u64) -> io::Result<()> {
        let mut st = self.st.lock().unwrap();
        check(off, buf.len(), st.cur.len())?;
        if off % st.write_align != 0 || buf.len() as u64 % st.write_align != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "write not aligned to write_align"));
        }
        if let Some(limit) = st.faults.write_protect_after {
            if st.stats.bytes_written + buf.len() as u64 > limit {
                return Err(io::Error::new(io::ErrorKind::ReadOnlyFilesystem, "simulated write protect"));
            }
        }
        if st.faults.eio_writes.iter().any(|r| overlaps(r, off, buf.len() as u64)) {
            return Err(io::Error::other("simulated write EIO"));
        }
        let cut = st.faults.power_cut_after_writes.is_some_and(|n| st.stats.writes >= n);
        st.cur[off as usize..off as usize + buf.len()].copy_from_slice(buf);
        if !cut {
            st.pending.push(Pending { off, data: buf.to_vec() });
        }
        st.stats.bytes_written += buf.len() as u64;
        st.stats.writes += 1;
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        let mut st = self.st.lock().unwrap();
        st.stats.flushes += 1;
        if st.faults.power_cut_after_writes.is_some_and(|n| st.stats.writes >= n) {
            return Ok(()); // device is off: nothing more becomes durable
        }
        st.stats.durable_flushes += 1;
        let pending = std::mem::take(&mut st.pending);
        for p in pending {
            st.durable[p.off as usize..p.off as usize + p.data.len()].copy_from_slice(&p.data);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    #[test]
    fn flushed_data_survives_every_crash() {
        let d = SimDev::new(64 * 1024);
        d.write_at(&[1u8; 4096], 0).unwrap();
        d.flush().unwrap();
        d.write_at(&[2u8; 4096], 4096).unwrap();
        for seed in 0..200 {
            let c = d.crash(&mut StdRng::seed_from_u64(seed), CrashOpts::default());
            let mut b = [0u8; 4096];
            c.read_at(&mut b, 0).unwrap();
            assert_eq!(b, [1u8; 4096]);
        }
    }

    #[test]
    fn unflushed_data_can_be_kept_dropped_or_torn() {
        let d = SimDev::new(64 * 1024);
        d.write_at(&[2u8; 4096], 4096).unwrap();
        let (mut kept, mut dropped, mut torn) = (0, 0, 0);
        for seed in 0..500 {
            let c = d.crash(&mut StdRng::seed_from_u64(seed), CrashOpts::default());
            let mut b = [0u8; 4096];
            c.read_at(&mut b, 4096).unwrap();
            let n = b.chunks(512).filter(|s| s[0] == 2).count();
            // Tearing happens at sector granularity only.
            assert!(b.chunks(512).all(|s| s.iter().all(|&x| x == s[0])));
            match n {
                8 => kept += 1,
                0 => dropped += 1,
                _ => torn += 1,
            }
        }
        assert!(kept > 0 && dropped > 0 && torn > 0, "{kept} {dropped} {torn}");
    }

    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn faults_and_alignment() {
        let d = SimDev::new(64 * 1024);
        assert!(d.write_at(&[0u8; 100], 0).is_err());
        assert!(d.write_at(&[0u8; 512], 100).is_err());
        d.set_faults(Faults { eio_writes: vec![8192..8193], write_protect_after: Some(4096), ..Default::default() });
        assert!(d.write_at(&[0u8; 512], 8192).is_err());
        d.write_at(&[0u8; 4096], 0).unwrap();
        let e = d.write_at(&[0u8; 512], 0).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ReadOnlyFilesystem);
    }
}
