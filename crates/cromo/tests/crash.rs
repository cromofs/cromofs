//! Crash-consistency tests (SPEC.md §1 invariants; docs/implementation.md, test strategy).
//!
//! A random workload of appends, commits, track changes, clean reopens and
//! crashes runs against `SimDev`. After every crash the log contents must
//! satisfy:
//!   I1  every committed frame not yet reclaimed by the ring is present;
//!   I2  every recovered frame was written, byte for byte;
//!   I3  recovered frames appear in write order (a subsequence of history);
//!   I5  every device write is pad-unit aligned (enforced by SimDev);
//!   I6  opening a recorder performs no writes.
//!
//! Seeds: `CROMO_SEEDS` (default 100) and `CROMO_SEED_BASE` (default 0).

mod common;

use cromo::format::{FType, TrackInfo, TrackKind};
use cromo::sim::{CrashOpts, SimDev};
use cromo::{Frame, MkfsOptions, Recorder, Volume, WriterConfig, mkfs, read_log};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

const SEG: u32 = 64 * 1024;
const PAD: u64 = 4096;
const NLOGS: usize = 2;

fn env_u64(k: &str, d: u64) -> u64 {
    std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d)
}

fn cfg() -> WriterConfig {
    WriterConfig { chunk: 16 * 1024, dir_every: 4 }
}

/// Deterministic payload: first 8 bytes = frame id, rest derived from it.
fn payload(id: u64, len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(len.max(8));
    v.extend_from_slice(&id.to_le_bytes());
    let mut x = id.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    while v.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.push(x as u8);
    }
    v.truncate(len.max(8));
    v
}

#[derive(Debug, Clone, PartialEq)]
struct Desc {
    id: u64,
    track_id: u8,
    ftype: FType,
    pts: i64,
    dts: i64,
    len: usize,
    /// Segments the frame occupies: (first idx, first seq, count), from the writer.
    span: (u32, u64, u32),
}

struct Model {
    /// Frames that logically exist, in write order.
    history: Vec<Desc>,
    /// `history[..committed]` is durable.
    committed: usize,
    /// Segment indices the writer has written into since the last commit:
    /// old data there may be destroyed by uncommitted overwrites.
    touched: std::collections::BTreeSet<u32>,
    last_idx: Option<u32>,
}

/// Record segments the writer has *opened* (begun overwriting) since the
/// last commit/open: every segment after the previously seen position up to
/// the current one. Appending further into an already-open segment doesn't
/// count: it never overwrites committed data.
fn track(m: &mut Model, r: &Recorder<&SimDev>, log: usize, nsegs: u32) {
    let p = r.position(log as u16).unwrap();
    let cur = p.open.map(|(i, _)| i).unwrap_or((p.next_idx + nsegs - 1) % nsegs);
    if let Some(mut i) = m.last_idx {
        while i != cur {
            i = (i + 1) % nsegs;
            m.touched.insert(i);
        }
    }
    m.last_idx = Some(cur);
}

fn info(v: u8) -> TrackInfo {
    TrackInfo {
        kind: TrackKind::Video,
        codec: *b"avc1",
        timebase_num: 1,
        timebase_den: 90_000,
        width: 640,
        height: 360,
        sample_rate: 0,
        channels: 0,
        extradata: vec![v; 20],
    }
}

fn open(dev: &SimDev) -> Recorder<&SimDev> {
    dev.set_write_align(PAD);
    let before = dev.stats().writes;
    let r = Recorder::open(Volume::open(dev).unwrap(), cfg()).unwrap();
    assert_eq!(dev.stats().writes, before, "I6: open must not write");
    r
}

/// Check recovered log contents against the model; then adopt them.
fn verify(dev: &SimDev, models: &mut [Model], clean: bool, ctx: &str) {
    let vol = Volume::open(dev).unwrap();
    for (log, m) in models.iter_mut().enumerate() {
        let c = read_log(&vol, log as u16).unwrap();
        // The index and time lookups agree with a brute-force scan.
        common::check_reader(&vol, log as u16, &[0, 1, 2], &[], common::LIGHT, ctx);
        // I2 + I3: each frame matches a history entry, in increasing order.
        let mut idxs = Vec::with_capacity(c.frames.len());
        let mut cursor = 0usize;
        for f in &c.frames {
            assert!(f.data.len() >= 8, "{ctx}: short frame");
            let id = u64::from_le_bytes(f.data[..8].try_into().unwrap());
            let pos = m.history[cursor..].iter().position(|d| d.id == id).map(|p| p + cursor).unwrap_or_else(|| {
                for i in 0..vol.log(log as u16).unwrap().nsegs {
                    if let cromo::SegProbe::Cur(h) = vol.probe(log as u16, i).unwrap() {
                        eprintln!("  idx {i} seq {}", h.seg_seq);
                    } else {
                        eprintln!("  idx {i} -");
                    }
                }
                eprintln!(
                    "frame at seg idx {} seq {}; live {:?}; history ids {:?}",
                    f.seg_idx,
                    f.seg_seq,
                    c.segments,
                    m.history.iter().map(|d| d.id).collect::<Vec<_>>()
                );
                panic!("{ctx}: log {log}: frame {id} not in history after index {cursor}")
            });
            let d = &m.history[pos];
            assert_eq!(
                (f.track_id, f.ftype, f.pts, f.dts, &f.data),
                (d.track_id, d.ftype, d.pts, d.dts, &payload(d.id, d.len)),
                "{ctx}: log {log}: frame {id} content"
            );
            idxs.push(pos);
            cursor = pos + 1;
        }
        // I1 + retention: a committed frame may be missing only if the segment
        // it was last seen in has been overwritten, or the writer had written
        // into that segment since the last commit (an uncommitted overwrite of
        // the oldest data, inherent to a ring). Frames never read back yet
        // (unknown segment) may only be missing from the front.
        if m.committed > 0 {
            assert!(!idxs.is_empty(), "{ctx}: log {log}: all {} committed frames lost", m.committed);
        }
        let mut present = idxs.iter().peekable();
        for (i, d) in m.history[..m.committed].iter().enumerate() {
            if present.peek() == Some(&&i) {
                present.next();
                continue;
            }
            // Legit only if some segment the frame occupies was overwritten
            // (no longer holds the expected seq) or touched since the last commit.
            let (si, sq, k) = d.span;
            let nsegs = vol.log(log as u16).unwrap().nsegs;
            let lost_seg = (0..k).any(|j| {
                let idx = (si + j) % nsegs;
                let intact =
                    matches!(vol.probe(log as u16, idx).unwrap(), cromo::SegProbe::Cur(h) if h.seg_seq == sq + j as u64);
                !intact || m.touched.contains(&idx)
            });
            assert!(
                lost_seg,
                "{ctx}: log {log}: committed frame {} (#{i}) lost but its segments {:?} are intact and untouched",
                d.id, d.span
            );
        }
        // After a clean shutdown everything was committed and nothing is
        // touched, so the span check above admits only ring reclamation.
        if clean {
            assert!(m.touched.is_empty(), "{ctx}: touched segments after clean shutdown");
            assert_eq!(m.committed, m.history.len());
        }
        m.history = idxs
            .iter()
            .zip(&c.frames)
            .map(|(&i, f)| {
                assert_eq!((f.seg_idx, f.seg_seq), (m.history[i].span.0, m.history[i].span.1), "{ctx}: frame location");
                m.history[i].clone()
            })
            .collect();
        m.committed = m.history.len();
        m.touched.clear();
        m.last_idx = None;
    }
}

fn run(seed: u64, steps: usize, dev_segs: u64) {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut dev = SimDev::new(dev_segs * SEG as u64);
    let opt =
        MkfsOptions { seg_size: SEG, logs: vec![("a".into(), 1), ("b".into(), 1)], ..MkfsOptions::new([1; 16], 0) };
    mkfs(&dev, &opt).unwrap();

    let nsegs = Volume::open(&dev).unwrap().log(0).unwrap().nsegs;
    let mut models: Vec<Model> = (0..NLOGS)
        .map(|_| Model { history: vec![], committed: 0, touched: Default::default(), last_idx: None })
        .collect();
    let mut next_id = 1u64;
    let mut wall: i64 = 1_700_000_000_000_000_000;
    let mut pts: i64 = 0;
    let mut rec = Some(open(&dev));
    let mut info_ver = 0u8;
    rec.as_mut().unwrap().set_track(0, 0, info(info_ver)).unwrap();

    // Crash: drop the recorder without committing, persist a random subset of
    // pending writes, verify, reopen.
    macro_rules! crash_and_verify {
        ($ctx:expr) => {{
            drop(rec.take());
            let opts = CrashOpts { p_keep: rng.random_range(0.0..1.0), p_tear: rng.random_range(0.0..0.5) };
            dev = dev.crash(&mut rng, opts);
            verify(&dev, &mut models, false, $ctx);
            rec = Some(open(&dev));
            for (log, m) in models.iter_mut().enumerate() {
                track(m, rec.as_ref().unwrap(), log, nsegs);
            }
        }};
    }
    // A power cut armed to hit mid-operation, after some number of writes.
    let mut armed = false;
    for step in 0..steps {
        let ctx = format!("seed {seed} step {step}");
        if armed && dev.is_cut() {
            // The cut hit during the previous operation; crash now.
            armed = false;
            crash_and_verify!(&ctx);
            continue;
        }
        let r: f64 = rng.random();
        if r < 0.70 {
            let log = rng.random_range(0..NLOGS);
            let len = if rng.random_bool(0.08) { rng.random_range(30_000..140_000) } else { rng.random_range(8..4000) };
            let ftype = match rng.random_range(0..10) {
                0 => FType::Key,
                1 | 2 => FType::SeekP,
                _ => FType::Other,
            };
            wall += match rng.random_range(0..100) {
                0 => -10_000_000_000, // backward step: new epoch
                1 => -1_000_000_000,  // small backward: clamped
                2 => 120_000_000_000, // forward jump
                _ => 33_000_000,
            };
            pts += 3000;
            let dts = pts - rng.random_range(0..6000);
            let id = next_id;
            next_id += 1;
            let data = payload(id, len);
            let f = Frame { track_id: rng.random_range(0..3), ftype, pts, dts, wall_ns: wall, data: &data };
            let rr = rec.as_mut().unwrap().append(log as u16, &f).unwrap();
            track(&mut models[log], rec.as_ref().unwrap(), log, nsegs);
            models[log].history.push(Desc {
                id,
                track_id: f.track_id,
                ftype,
                pts,
                dts,
                len: data.len(),
                span: (rr.seg_idx, rr.seg_seq, rr.nsegs),
            });
        } else if r < 0.85 {
            let before = dev.stats().durable_flushes;
            if rng.random_bool(0.1) {
                // The power-fail hook, then a false alarm: same guarantee as a commit.
                let r = rec.as_mut().unwrap();
                r.power_fail().unwrap();
                r.resume();
            } else {
                rec.as_mut().unwrap().commit().unwrap();
            }
            if dev.stats().durable_flushes == before {
                continue; // cut before the commit's flush: nothing committed
            }
            for (log, m) in models.iter_mut().enumerate() {
                m.committed = m.history.len();
                m.touched.clear();
                m.last_idx = None;
                track(m, rec.as_ref().unwrap(), log, nsegs);
            }
        } else if r < 0.87 {
            info_ver = info_ver.wrapping_add(1);
            rec.as_mut().unwrap().set_track(0, 0, info(info_ver)).unwrap();
            track(&mut models[0], rec.as_ref().unwrap(), 0, nsegs);
        } else if r < 0.94 {
            if armed {
                continue;
            }
            if rng.random_bool(0.5) {
                // Cut power inside a later operation, after a few more writes.
                let n = dev.stats().writes + rng.random_range(0..12);
                dev.set_faults(cromo::sim::Faults { power_cut_after_writes: Some(n), ..Default::default() });
                armed = true;
                continue;
            }
            crash_and_verify!(&ctx);
        } else if armed {
            continue; // no clean shutdown while a cut is pending
        } else {
            // Clean shutdown: commit, reopen, nothing lost.
            rec.as_mut().unwrap().commit().unwrap();
            for m in models.iter_mut() {
                m.committed = m.history.len();
                m.touched.clear();
            }
            drop(rec.take());
            verify(&dev, &mut models, true, &ctx);
            rec = Some(open(&dev));
            for (log, m) in models.iter_mut().enumerate() {
                track(m, rec.as_ref().unwrap(), log, nsegs);
            }
        }
    }
    // Final crash with nothing persisted beyond the last commit.
    drop(rec.take());
    let dev = dev.crash(&mut rng, CrashOpts { p_keep: 0.0, p_tear: 0.0 });
    verify(&dev, &mut models, false, &format!("seed {seed} final"));
}

// spec: I1, I2, I3, I5, I6, R6.2, R6.3, R6.4, R7.3, R7.4, R7.5, R7.6, R7.8, R7.9, R7.11, R3.13, R7.15

#[test]
fn random_workloads_survive_crashes() {
    let n = env_u64("CROMO_SEEDS", 100);
    let base = env_u64("CROMO_SEED_BASE", 0);
    for seed in base..base + n {
        run(seed, 400, 22);
    }
}

/// Logs large enough that index builds take most segments from directories
/// (§7.5) rather than probing (the oldest few are always probed), with ring
/// wraps, crashes mid-overwrite and restarts. `verify` checks the
/// directory-built index against a full probe.
// spec: R1.3, R7.17, R7.18, R7.19, R7.20, R7.21, R7.22
#[test]
fn random_workloads_with_directories_survive_crashes() {
    let n = env_u64("CROMO_SEEDS", 100) / 10;
    let base = env_u64("CROMO_SEED_BASE", 0) + 10_000;
    for seed in base..base + n {
        run(seed, 2500, 2 + 2 * 48);
    }
}

// spec: R3.7, R7.7

#[test]
fn tracks_recovered_after_reopen() {
    let dev = SimDev::new(22 * SEG as u64);
    mkfs(&dev, &MkfsOptions { seg_size: SEG, ..MkfsOptions::new([2; 16], 0) }).unwrap();
    let mut r = open(&dev);
    r.set_track(1, 2, info(7)).unwrap();
    let data = payload(1, 100);
    r.append(1, &Frame { track_id: 2, ftype: FType::Key, pts: 0, dts: 0, wall_ns: 1, data: &data }).unwrap();
    r.commit().unwrap();
    drop(r);
    let r = open(&dev);
    assert_eq!(r.tracks(1).get(2), Some(&Some(info(7))));
}

// spec: R7.7, R8.2

#[test]
fn clock_epochs_recovered() {
    let dev = SimDev::new(22 * SEG as u64);
    mkfs(&dev, &MkfsOptions { seg_size: SEG, ..MkfsOptions::new([3; 16], 0) }).unwrap();
    let mut r = open(&dev);
    let d = payload(1, 100);
    let mut wall = 1_000_000_000_000i64;
    for i in 0..300 {
        if i % 100 == 99 {
            wall -= 3_600_000_000_000; // clock steps back an hour
        }
        wall += 33_000_000;
        r.append(0, &Frame { track_id: 0, ftype: FType::Other, pts: i, dts: i, wall_ns: wall, data: &d }).unwrap();
    }
    r.commit().unwrap();
    let epoch = r.position(0).unwrap().epoch;
    assert_eq!(epoch, 3);
    drop(r);
    assert_eq!(open(&dev).position(0).unwrap().epoch, epoch);
}

// spec: I7, R5.2

#[test]
fn host_waf_is_near_one() {
    // ~1 Mb/s (4 KB frames at 30 fps), commit every second, 1 MiB segments.
    let seg = 1 << 20;
    let dev = SimDev::new(40 * seg as u64);
    mkfs(&dev, &MkfsOptions { seg_size: seg, logs: vec![("x".into(), 1)], ..MkfsOptions::new([4; 16], 0) }).unwrap();
    let mut r = Recorder::open(Volume::open(&dev).unwrap(), WriterConfig::default()).unwrap();
    r.set_track(0, 0, info(0)).unwrap();
    let d = payload(1, 4000);
    for i in 0..30 * 300 {
        let f = Frame {
            track_id: 0,
            ftype: if i % 30 == 0 { FType::SeekP } else { FType::Other },
            pts: i,
            dts: i,
            wall_ns: i * 33_000_000,
            data: &d,
        };
        r.append(0, &f).unwrap();
        if i % 30 == 29 {
            r.commit().unwrap();
        }
    }
    let s = r.total_stats();
    let waf = s.waf();
    // Expected ≈ 1 + pad (2 KiB per 120 KB commit) + headers (64 B/frame) + seg overhead (8 KiB/MiB) ≈ 1.04.
    assert!(waf < 1.06, "host WAF {waf:.4} ({s:?})");
    assert_eq!(dev.stats().bytes_written, s.device_bytes + 2 * 4096 + 60 * 1024, "device bytes accounted");
}

// spec: R7.13, R10.5

#[test]
fn write_protect_makes_recorder_read_only() {
    let dev = SimDev::new(22 * SEG as u64);
    mkfs(&dev, &MkfsOptions { seg_size: SEG, ..MkfsOptions::new([5; 16], 0) }).unwrap();
    let mut r = open(&dev);
    dev.set_faults(cromo::sim::Faults { write_protect_after: Some(dev.stats().bytes_written), ..Default::default() });
    let d = payload(1, 100);
    // The first device write (the segment header barrier, at the first
    // append) or the commit reports it.
    let res = r.append(0, &Frame { track_id: 0, ftype: FType::Key, pts: 0, dts: 0, wall_ns: 1, data: &d });
    let res = res.and_then(|_| r.commit());
    assert!(matches!(res, Err(cromo::Error::WriteProtected)), "{res:?}");
    assert!(r.is_read_only());
    assert!(matches!(r.commit(), Err(cromo::Error::WriteProtected)));
    assert!(matches!(
        r.append(0, &Frame { track_id: 0, ftype: FType::Key, pts: 1, dts: 1, wall_ns: 2, data: &d }),
        Err(cromo::Error::WriteProtected)
    ));
}

// spec: R7.10, R7.12

#[test]
#[allow(clippy::single_range_in_vec_init)]
fn write_errors_abandon_segment_and_continue() {
    let dev = SimDev::new(22 * SEG as u64);
    mkfs(&dev, &MkfsOptions { seg_size: SEG, ..MkfsOptions::new([6; 16], 0) }).unwrap();
    let vol = Volume::open(&dev).unwrap();
    let bad = vol.seg_offset(0, 1).unwrap();
    drop(vol);
    dev.set_faults(cromo::sim::Faults { eio_writes: vec![bad..bad + SEG as u64], ..Default::default() });
    let mut r = open(&dev);
    let d = payload(1, 3000);
    for i in 0..100 {
        r.append(0, &Frame { track_id: 0, ftype: FType::Other, pts: i, dts: i, wall_ns: i, data: &d }).unwrap();
    }
    r.commit().unwrap();
    assert_eq!(r.stats(0).abandoned_segments, 1);
    drop(r);
    let vol = Volume::open(&dev).unwrap();
    let c = read_log(&vol, 0).unwrap();
    assert!(c.segments.iter().all(|&(i, _)| i != 1));
    assert!(!c.frames.is_empty());
}

// spec: R6.7

#[test]
fn power_fail_commits_once_then_halts() {
    let dev = SimDev::new(22 * SEG as u64);
    mkfs(&dev, &MkfsOptions { seg_size: SEG, ..MkfsOptions::new([8; 16], 0) }).unwrap();
    let mut r = open(&dev);
    r.set_track(0, 0, info(0)).unwrap();
    fn frame(i: i64, d: &[u8]) -> Frame<'_> {
        Frame { track_id: 0, ftype: FType::Key, pts: i, dts: i, wall_ns: i, data: d }
    }
    // Enough to close segments (their summaries are then held) and to leave
    // an uncommitted remainder in both logs.
    let n = 60;
    for i in 0..n {
        let d = payload(i as u64, 3000);
        r.append(0, &frame(i, &d)).unwrap();
        r.append(1, &frame(i, &d)).unwrap();
    }
    assert!(r.stats(0).segments_closed >= 2);
    let before = dev.stats();
    r.power_fail().unwrap();
    assert!(r.is_halted());
    let after = dev.stats();
    assert_eq!(after.flushes, before.flushes + 1, "one flush");
    assert!(after.writes - before.writes <= NLOGS as u64, "one write per log at most");
    assert!(after.bytes_written - before.bytes_written < NLOGS as u64 * (cfg().chunk as u64 + PAD));
    assert_eq!(dev.pending_writes(), 0, "nothing written after the flush (no summaries)");

    // Halted: every write call fails without touching the device.
    let d = payload(999, 3000);
    assert!(matches!(r.append(0, &frame(n, &d)), Err(cromo::Error::Halted)));
    assert!(matches!(r.commit(), Err(cromo::Error::Halted)));
    assert!(matches!(r.set_track(0, 0, info(1)), Err(cromo::Error::Halted)));
    r.power_fail().unwrap(); // again: no-op
    assert_eq!(dev.stats(), after);

    // The power cut: everything appended before the call survives.
    let cut = dev.crash_select(|_| false);
    let vol = Volume::open(&cut).unwrap();
    for log in 0..NLOGS as u16 {
        let c = read_log(&vol, log).unwrap();
        assert_eq!(c.frames.len(), n as usize, "log {log}");
        assert!(c.frames.iter().enumerate().all(|(i, f)| f.data == payload(i as u64, 3000)));
    }

    // False alarm instead: resume, and recording carries on.
    r.resume();
    r.append(0, &frame(n, &d)).unwrap();
    r.close().unwrap();
    let vol = Volume::open(&dev).unwrap();
    assert_eq!(read_log(&vol, 0).unwrap().frames.len(), n as usize + 1);
}

// spec: R7.5, R7.6, R3.4

#[test]
fn stale_records_after_resume_are_not_resurrected() {
    // F1 committed; F2, F3, F4 written but not committed; the crash loses
    // only F2. Recovery resumes after F1 and writes G2 (same size as F2) over
    // F2's slot; stale F3 now sits exactly where G2's successor belongs, with
    // matching seq, rec_idx and prev_len. Only the CRC chain rejects it.
    let dev = SimDev::new(22 * SEG as u64);
    mkfs(&dev, &MkfsOptions { seg_size: SEG, ..MkfsOptions::new([7; 16], 0) }).unwrap();
    let wc = WriterConfig { chunk: 4096, dir_every: 4 };
    let frame = |id: u64| payload(id, 4096 - 64); // record = exactly one 4 KiB block
    let mut r = Recorder::open(Volume::open(&dev).unwrap(), wc).unwrap();
    let app = |r: &mut Recorder<&SimDev>, id: u64| {
        let d = frame(id);
        r.append(
            0,
            &Frame { track_id: 0, ftype: FType::Other, pts: id as i64, dts: id as i64, wall_ns: id as i64, data: &d },
        )
        .unwrap();
    };
    app(&mut r, 1);
    r.commit().unwrap();
    for id in [2, 3, 4] {
        app(&mut r, id);
    }
    assert_eq!(dev.pending_writes(), 3);
    drop(r);
    let dev = dev.crash_select(|i| i != 0);

    let mut r = Recorder::open(Volume::open(&dev).unwrap(), wc).unwrap();
    app(&mut r, 102);
    r.commit().unwrap();
    drop(r);
    let dev = dev.crash_select(|_| false);

    let ids: Vec<u64> = read_log(&Volume::open(&dev).unwrap(), 0)
        .unwrap()
        .frames
        .iter()
        .map(|f| u64::from_le_bytes(f.data[..8].try_into().unwrap()))
        .collect();
    assert_eq!(ids, vec![1, 102]);
}
