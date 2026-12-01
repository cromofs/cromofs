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
//! On pool volumes (§4) also:
//!   I8  a guaranteed log keeps its recorded duration unless a shortfall was reported;
//!   I9  every live segment has one owner, and the zone table found by
//!       binary search agrees with a scan of every header.
//!
//! Seeds: `CROMO_SEEDS` (default 100) and `CROMO_SEED_BASE` (default 0).

mod common;

use cromo::format::{FType, Policy, TrackInfo, TrackKind};
use cromo::sim::{CrashOpts, SimDev};
use cromo::{Frame, LogFrame, MkfsOptions, Recorder, SegProbe, Volume, WriterConfig, ZoneTable, mkfs, read_log};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

const SEG: u32 = 64 * 1024;
const PAD: u64 = 4096;
const NLOGS: usize = 2;

fn env_u64(k: &str, d: u64) -> u64 {
    std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d)
}

fn cfg() -> WriterConfig {
    WriterConfig { chunk: 16 * 1024, dir_every: 4, max_lag_ns: 0 }
}

/// With lagging commits (R6.8): a commit may leave a log's last partial block in RAM.
fn lag_cfg() -> WriterConfig {
    WriterConfig { max_lag_ns: 2_000_000_000, ..cfg() }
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
    /// Where the frame ends: (seg_seq, offset). Durable once the log's
    /// durable mark has reached it.
    end: (u64, u32),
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

/// Pool volumes: the same bookkeeping. Entering a zone reclaims all of it,
/// for every log; `prev` is the zone table as last seen.
fn track_pool(models: &mut [Model], r: &Recorder<&SimDev>, prev: &mut [Option<(u16, u64)>]) {
    let t = &r.pool().unwrap().table;
    for (z, (zone, prev)) in t.zones.iter().zip(prev.iter_mut()).enumerate() {
        let cur = zone.as_ref().map(|e| (e.owner, e.base));
        if cur != *prev {
            let (s, l) = t.range(z as u32);
            for m in models.iter_mut() {
                m.touched.extend(s..s + l);
            }
            *prev = cur;
        }
    }
    for (log, m) in models.iter_mut().enumerate() {
        let p = r.position(log as u16).unwrap();
        let Some(cur) = p.open.map(|(i, _)| i).or(p.next_idx.checked_sub(1)) else { continue };
        if let Some(last) = m.last_idx {
            if t.zone_of(last) == t.zone_of(cur) {
                m.touched.extend(last + 1..=cur);
            } else {
                // The rest of the zone it left; the one it entered is above.
                let (s, l) = t.range(t.zone_of(last));
                m.touched.extend(last + 1..s + l);
            }
        }
        m.last_idx = Some(cur);
    }
}

fn zone_owners(r: &Recorder<&SimDev>) -> Vec<Option<(u16, u64)>> {
    r.pool().unwrap().table.zones.iter().map(|z| z.as_ref().map(|e| (e.owner, e.base))).collect()
}

/// Live `seg_seq`s of `log` in a pool volume, from every header on the
/// device: each zone belongs to the log in its first valid header, and the
/// segment at offset `k` is live with `seg_seq == base + k`, up to where the
/// log's next zone begins.
fn brute_live(vol: &Volume<&SimDev>, log: u16) -> Vec<(u64, u32)> {
    let sb = vol.superblock();
    let (zs, n) = (sb.zone_segs, sb.data_segs() as u32);
    let mut zones: Vec<(u64, Vec<(u64, u32)>)> = Vec::new();
    for start in (0..n).step_by(zs as usize) {
        let len = zs.min(n - start);
        let Some((k0, h0)) = (0..len.min(9)).find_map(|k| vol.probe_any(start + k).map(|h| (k, h))) else { continue };
        if h0.log_id != log || h0.seg_seq <= k0 as u64 {
            continue;
        }
        let base = h0.seg_seq - k0 as u64;
        let live = (0..len).filter_map(|k| match vol.probe(log, start + k).unwrap() {
            SegProbe::Cur(h) if h.seg_seq == base + k as u64 => Some((h.seg_seq, start + k)),
            _ => None,
        });
        zones.push((base, live.collect()));
    }
    zones.sort_by_key(|z| z.0);
    let bases: Vec<u64> = zones.iter().map(|z| z.0).collect();
    let mut out = Vec::new();
    for (i, (_, live)) in zones.into_iter().enumerate() {
        let end = bases.get(i + 1).copied().unwrap_or(u64::MAX);
        out.extend(live.into_iter().filter(|&(seq, _)| seq < end));
    }
    out
}

/// I9: the zone table and binary search find exactly the live segments a
/// full scan finds, and no segment is live for two logs.
fn check_ownership(vol: &Volume<&SimDev>, ctx: &str) {
    let table = ZoneTable::probe(vol).unwrap();
    let mut seen = std::collections::BTreeSet::new();
    for log in 0..NLOGS as u16 {
        let live: Vec<(u64, u32)> =
            cromo::live_segments(vol, log).unwrap().into_iter().map(|(i, h)| (h.seg_seq, i)).collect();
        assert_eq!(live, brute_live(vol, log), "{ctx}: log {log}: live segments");
        for &(_, idx) in &live {
            let z = table.zones[table.zone_of(idx) as usize].as_ref();
            assert_eq!(z.map(|z| z.owner), Some(log), "{ctx}: log {log}: segment {idx} live in another log's zone");
            assert!(seen.insert(idx), "{ctx}: segment {idx} live for two logs");
        }
    }
}

/// Recorded duration (§8) of recovered frames, as the writer counts it.
fn recorded_ns(frames: &[LogFrame]) -> u64 {
    let mut d = 0u64;
    for w in frames.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        if b.epoch == a.epoch && !b.clock_discont && b.t_key > a.t_key {
            d += ((b.t_key - a.t_key) as u64).min(2_000_000_000);
        }
    }
    d
}

/// What the I8 check needs to know about a guaranteed log.
#[derive(Default, Clone, Copy)]
struct Kept {
    retain_ns: u64,
    /// Recorded duration at the last commit, and at the last append.
    committed: u64,
    now: u64,
    shortfalls: u64,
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
    open_cfg(dev, cfg())
}

fn open_cfg(dev: &SimDev, cfg: WriterConfig) -> Recorder<&SimDev> {
    dev.set_write_align(PAD);
    let before = dev.stats().writes;
    let r = Recorder::open(Volume::open(dev).unwrap(), cfg).unwrap();
    assert_eq!(dev.stats().writes, before, "I6: open must not write");
    r
}

/// Check recovered log contents against the model; then adopt them.
fn verify(dev: &SimDev, models: &mut [Model], kept: &[Kept], lag_ns: u64, clean: bool, ctx: &str) {
    let vol = Volume::open(dev).unwrap();
    let pool = vol.is_pool();
    if pool {
        check_ownership(&vol, ctx);
    }
    for (log, m) in models.iter_mut().enumerate() {
        let c = read_log(&vol, log as u16).unwrap();
        // I8: what a guaranteed log recorded up to the last commit is still
        // there, up to its retention. The allocator counted frames that were
        // not committed yet (they are lost now), and a zone's first frame may
        // be the tail of one that began in the zone before it.
        let k = kept[log];
        if k.retain_ns > 0 && k.shortfalls == 0 {
            let have = recorded_ns(&c.frames);
            // (With lagging commits, up to `max_lag` of what a commit counted is not durable yet.)
            let owed = k.retain_ns.min(k.committed).saturating_sub(k.now - k.committed + I8_SLACK_NS + lag_ns);
            assert!(
                have >= owed,
                "{ctx}: log {log}: I8: retains {have} ns of {owed} ns owed ({} committed)",
                k.committed
            );
        }
        let map = if pool { cromo::live_map(&vol, log as u16).unwrap() } else { None };
        // The index and time lookups agree with a brute-force scan.
        common::check_reader(&vol, log as u16, &[0, 1, 2], &[], common::LIGHT, ctx);
        // I2 + I3: each frame matches a history entry, in increasing order.
        let mut idxs = Vec::with_capacity(c.frames.len());
        let mut cursor = 0usize;
        for f in &c.frames {
            assert!(f.data.len() >= 8, "{ctx}: short frame");
            let id = u64::from_le_bytes(f.data[..8].try_into().unwrap());
            let pos = m.history[cursor..].iter().position(|d| d.id == id).map(|p| p + cursor).unwrap_or_else(|| {
                for i in 0..vol.idx_space(log as u16).unwrap() {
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
        // (In a pool another log may take the zone holding all of them.)
        if m.committed > 0 && !pool {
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
            let nsegs = vol.idx_space(log as u16).unwrap();
            let lost_seg = (0..k).any(|j| {
                // Pool: a seq is live only at its place in one of the log's zones.
                let idx = if pool {
                    match map.as_ref().and_then(|m| m.idx_of(sq + j as u64)) {
                        Some(i) => i,
                        None => return true,
                    }
                } else {
                    (si + j) % nsegs
                };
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

/// `zone_segs` > 0: a pool volume, log 0 guaranteed `RETAIN_NS`, log 1 best effort.
fn run(seed: u64, steps: usize, dev_segs: u64, zone_segs: u32) {
    run_cfg(seed, steps, dev_segs, zone_segs, cfg())
}

/// How many of the model's frames are durable: those that end at or before
/// the log's durable mark. Without lagging commits that is all of them.
fn durable_frames(m: &Model, r: &Recorder<&SimDev>, log: usize) -> usize {
    let mark = r.position(log as u16).unwrap().durable;
    m.history.partition_point(|d| d.end <= mark)
}

fn run_cfg(seed: u64, steps: usize, dev_segs: u64, zone_segs: u32, wc: WriterConfig) {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut dev = SimDev::new(dev_segs * SEG as u64);
    let opt = MkfsOptions {
        seg_size: SEG,
        logs: vec![("a".into(), 1), ("b".into(), 1)],
        zone_segs,
        ..MkfsOptions::new([1; 16], 0)
    };
    mkfs(&dev, &opt).unwrap();
    let pool = zone_segs > 0;
    let policies = [Policy::Guaranteed { retain_ns: RETAIN_NS }, Policy::BestEffort { weight: 1, min_zones: 2 }];
    fn open_cfg_with<'a>(dev: &'a SimDev, policies: &[Policy], wc: WriterConfig) -> Recorder<&'a SimDev> {
        let mut r = open_cfg(dev, wc);
        for (log, p) in policies.iter().enumerate() {
            r.set_policy(log as u16, *p).unwrap();
        }
        r
    }
    let policies = if pool { &policies[..] } else { &[] };
    let mut kept = [Kept::default(); NLOGS];
    if pool {
        kept[0].retain_ns = RETAIN_NS;
    }
    let mut owners: Vec<Option<(u16, u64)>> = Vec::new();
    // Which log gets most of the frames changes now and then, so that the
    // guaranteed log both takes zones from the other and gives them back.
    let mut bias = 0.5;

    let nsegs = Volume::open(&dev).unwrap().idx_space(0).unwrap();
    let mut models: Vec<Model> = (0..NLOGS)
        .map(|_| Model { history: vec![], committed: 0, touched: Default::default(), last_idx: None })
        .collect();
    let mut next_id = 1u64;
    let mut wall: i64 = 1_700_000_000_000_000_000;
    let mut pts: i64 = 0;
    let mut rec = Some(open_cfg_with(&dev, policies, wc));
    if pool {
        owners = zone_owners(rec.as_ref().unwrap());
    }
    // Note which segments the writers have begun to overwrite.
    macro_rules! track_all {
        () => {{
            let r = rec.as_ref().unwrap();
            if pool {
                track_pool(&mut models, r, &mut owners);
            } else {
                for (log, m) in models.iter_mut().enumerate() {
                    track(m, r, log, nsegs);
                }
            }
        }};
    }
    // The recorder is about to go away: keep what I8 needs from it.
    macro_rules! note_kept {
        () => {{
            let r = rec.as_ref().unwrap();
            for (log, k) in kept.iter_mut().enumerate() {
                k.now = r.position(log as u16).unwrap().rec_cum_ns;
                k.shortfalls += r.stats(log as u16).retention_shortfalls;
            }
        }};
    }
    let mut info_ver = 0u8;
    rec.as_mut().unwrap().set_track(0, 0, info(info_ver)).unwrap();

    // Crash: drop the recorder without committing, persist a random subset of
    // pending writes, verify, reopen.
    macro_rules! crash_and_verify {
        ($ctx:expr) => {{
            note_kept!();
            drop(rec.take());
            let opts = CrashOpts { p_keep: rng.random_range(0.0..1.0), p_tear: rng.random_range(0.0..0.5) };
            dev = dev.crash(&mut rng, opts);
            verify(&dev, &mut models, &kept, wc.max_lag_ns as u64, false, $ctx);
            rec = Some(open_cfg_with(&dev, policies, wc));
            reopened!();
        }};
    }
    // A new recorder: its positions and zone table are the baseline.
    macro_rules! reopened {
        () => {{
            let r = rec.as_ref().unwrap();
            if pool {
                owners = zone_owners(r);
            }
            for (log, k) in kept.iter_mut().enumerate() {
                k.committed = r.position(log as u16).unwrap().rec_cum_ns;
                k.now = k.committed;
            }
            track_all!();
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
        if step % 150 == 0 {
            bias = [0.5, 0.2, 0.8][rng.random_range(0..3)];
        }
        let r: f64 = rng.random();
        if r < 0.70 {
            let log = if rng.random_bool(bias) { 0 } else { 1 };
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
            let rr = rec.as_mut().unwrap().append(log as u16, &f).unwrap_or_else(|e| {
                let r = rec.as_ref().unwrap();
                let zones = r.pool().map(|p| {
                    zone_owners(r)
                        .into_iter()
                        .zip(&p.table.zones)
                        .map(|(o, z)| (o, z.as_ref().map(|z| z.rec_cum)))
                        .collect::<Vec<_>>()
                });
                panic!(
                    "{ctx}: log {log}: append of {len} bytes: {e}; positions {:?} {:?}; now {:?}; zones {zones:?}",
                    r.position(0),
                    r.position(1),
                    r.pool().map(|p| p.now.clone())
                )
            });
            track_all!();
            models[log].history.push(Desc {
                id,
                track_id: f.track_id,
                ftype,
                pts,
                dts,
                len: data.len(),
                span: (rr.seg_idx, rr.seg_seq, rr.nsegs),
                end: {
                    let p = rec.as_ref().unwrap().position(log as u16).unwrap();
                    (p.open.map_or(p.next_seq, |(_, seq)| seq), p.offset)
                },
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
                m.committed = durable_frames(m, rec.as_ref().unwrap(), log);
                m.touched.clear();
                m.last_idx = None;
                kept[log].committed = rec.as_ref().unwrap().position(log as u16).unwrap().rec_cum_ns;
            }
            track_all!();
        } else if r < 0.87 {
            info_ver = info_ver.wrapping_add(1);
            rec.as_mut().unwrap().set_track(0, 0, info(info_ver)).unwrap();
            track_all!();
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
            // Clean shutdown: sync, reopen, nothing lost.
            rec.as_mut().unwrap().sync().unwrap();
            for (log, m) in models.iter_mut().enumerate() {
                m.committed = m.history.len();
                m.touched.clear();
                kept[log].committed = rec.as_ref().unwrap().position(log as u16).unwrap().rec_cum_ns;
            }
            note_kept!();
            drop(rec.take());
            verify(&dev, &mut models, &kept, wc.max_lag_ns as u64, true, &ctx);
            rec = Some(open_cfg_with(&dev, policies, wc));
            reopened!();
        }
    }
    // Final crash with nothing persisted beyond the last commit.
    note_kept!();
    drop(rec.take());
    let dev = dev.crash(&mut rng, CrashOpts { p_keep: 0.0, p_tear: 0.0 });
    verify(&dev, &mut models, &kept, wc.max_lag_ns as u64, false, &format!("seed {seed} final"));
}

/// Retention of the guaranteed log in the pool runs: a few zones' worth.
const RETAIN_NS: u64 = 6_000_000_000;
/// What I8 may be short by: the frame at the start of the oldest zone may
/// be the tail of one that began in the zone before it, and is then dropped
/// with the step to the next frame.
const I8_SLACK_NS: u64 = 1_500_000_000;

// spec: I1, I2, I3, I5, I6, R6.2, R6.3, R6.4, R7.3, R7.4, R7.5, R7.6, R7.8, R7.9, R7.11, R3.13, R7.15

#[test]
fn random_workloads_survive_crashes() {
    let n = env_u64("CROMO_SEEDS", 100);
    let base = env_u64("CROMO_SEED_BASE", 0);
    for seed in base..base + n {
        run(seed, 400, 22, 0);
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
        run(seed, 2500, 2 + 2 * 48, 0);
    }
}

/// The same workloads with lagging commits (R6.8): what a commit makes
/// durable is each log's durable mark, not everything appended.
// spec: R6.8, R6.9, I1, I4
#[test]
fn random_workloads_with_lagging_commits_survive_crashes() {
    let n = env_u64("CROMO_SEEDS", 100) / 2;
    let base = env_u64("CROMO_SEED_BASE", 0) + 30_000;
    for seed in base..base + n {
        run_cfg(seed, 400, 22, 0, lag_cfg());
    }
    for seed in base..base + n / 4 {
        run_cfg(seed + 5000, 2000, 2 + 24 * 4, 4, lag_cfg());
    }
}

/// The same workload on a pool volume (§4): 24 zones of 4 segments, log 0
/// guaranteed, log 1 best effort, the load shifting between them, with
/// crashes and power cuts in the middle of zone handovers.
// spec: I8, I9, R4.3, R4.5, R4.6, R7.23, R7.24, R7.25
#[test]
fn random_workloads_on_pooled_zones_survive_crashes() {
    let n = env_u64("CROMO_SEEDS", 100) / 4;
    let base = env_u64("CROMO_SEED_BASE", 0) + 20_000;
    for seed in base..base + n {
        run(seed, 2500, 2 + 24 * 4, 4);
    }
    // Fewer zones, the last one short (3 segments: the largest frame, which
    // spans three, must still fit in a zone other than the one it starts in).
    for seed in base..base + n {
        run(seed + 5000, 1200, 2 + 7 * 4 + 3, 4);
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
    let formatted = dev.stats().bytes_written;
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
    assert_eq!(dev.stats().bytes_written, s.device_bytes + formatted, "device bytes accounted");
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

// spec: R5.6, R7.10, R7.12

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
    assert!(r.stats(0).dropped_bytes > 0, "what the abandoned segment lost is counted");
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
    let wc = WriterConfig { chunk: 4096, dir_every: 4, max_lag_ns: 0 };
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
