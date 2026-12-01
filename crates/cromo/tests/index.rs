//! Segment index and time lookups (§8, §9), checked against a brute-force
//! oracle (`common`).

mod common;

use cromo::format::FType;
use cromo::sim::SimDev;
use cromo::{Frame, LogReader, MkfsOptions, Recorder, Volume, WriterConfig, mkfs};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

const SEG: u32 = 64 * 1024;
const SEC: i64 = 1_000_000_000;

fn setup(nsegs: u64) -> SimDev {
    let dev = SimDev::new((nsegs + 2) * SEG as u64);
    mkfs(&dev, &MkfsOptions { seg_size: SEG, logs: vec![("x".into(), 1)], ..MkfsOptions::new([9; 16], 0) }).unwrap();
    dev
}

/// Video (track 0) at 30 fps with variable GOPs and SEEK_P every second,
/// plus audio (track 1) at 50 fps. `clock(i)` adjusts wall time per tick.
struct Gen {
    rng: StdRng,
    wall: i64,
    tick: i64,
    gop_left: u32,
}

impl Gen {
    fn new(seed: u64) -> Self {
        Gen { rng: StdRng::seed_from_u64(seed), wall: 1_700_000_000 * SEC, tick: 0, gop_left: 0 }
    }

    fn step(&mut self, r: &mut Recorder<&SimDev>, key_big: bool) {
        // 10 ms ticks: video every 3rd-ish (≈33 ms), audio every 2nd (20 ms).
        self.tick += 1;
        self.wall += SEC / 100;
        if self.tick % 2 == 0 {
            let d = vec![0xAA; self.rng.random_range(100..400)];
            let pts = self.tick * 480;
            r.append(0, &Frame { track_id: 1, ftype: FType::Other, pts, dts: pts, wall_ns: self.wall, data: &d })
                .unwrap();
        }
        if self.tick % 3 == 0 {
            let n = self.tick / 3;
            let (ftype, len) = if self.gop_left == 0 {
                // 4 s typical, 8–12 s on "static scenes".
                self.gop_left = if self.rng.random_bool(0.3) { self.rng.random_range(240..360) } else { 120 };
                (FType::Key, if key_big { self.rng.random_range(70_000..150_000) } else { 6000 })
            } else if n % 30 == 0 {
                (FType::SeekP, 3000)
            } else {
                (FType::Other, self.rng.random_range(200..1500))
            };
            self.gop_left -= 1;
            let d = vec![n as u8; len];
            let pts = n * 3000;
            r.append(0, &Frame { track_id: 0, ftype, pts, dts: pts, wall_ns: self.wall, data: &d }).unwrap();
        }
        if self.tick % 100 == 0 {
            r.commit().unwrap();
        }
    }
}

fn recorder(dev: &SimDev) -> Recorder<&SimDev> {
    Recorder::open(Volume::open(dev).unwrap(), WriterConfig { chunk: 16 * 1024, dir_every: 4, max_lag_ns: 0 }).unwrap()
}

// spec: R1.1, R7.14, R8.3, R8.4

#[test]
fn steady_clock_many_laps() {
    let dev = setup(16);
    let mut r = recorder(&dev);
    let mut g = Gen::new(1);
    for _ in 0..30_000 {
        g.step(&mut r, false);
    }
    r.commit().unwrap();
    let vol = Volume::open(&dev).unwrap();
    let rd = LogReader::open(&vol, 0).unwrap();
    assert_eq!(rd.index().spans.len(), 1);
    assert!(rd.index().entries.iter().filter(|e| e.summary_usable).count() >= 14, "{:?}", rd.index().entries);
    common::check_reader(&vol, 0, &[0, 1], &[0, i64::MAX], common::FULL, "steady");
}

// spec: R3.12, R3.13, R3.14

#[test]
fn fragmented_keyframes() {
    let dev = setup(24);
    let mut r = recorder(&dev);
    let mut g = Gen::new(2);
    for _ in 0..20_000 {
        g.step(&mut r, true);
    }
    r.commit().unwrap();
    let vol = Volume::open(&dev).unwrap();
    common::check_reader(&vol, 0, &[0], &[], common::FULL, "fragmented");
}

// spec: R8.1, R8.2, R8.3, R8.4, R7.15

#[test]
fn clock_epochs() {
    let dev = setup(96); // ~150 s of retention: keeps all epochs
    let mut r = recorder(&dev);
    let mut g = Gen::new(3);
    for i in 0..12_000 {
        if i % 2500 == 1777 {
            g.wall -= 1800 * SEC; // clock steps back 30 min: new epoch, overlapping times
        }
        if i == 6000 {
            g.wall += 3600 * SEC; // forward jump: same epoch
        }
        g.step(&mut r, false);
    }
    r.commit().unwrap();
    let vol = Volume::open(&dev).unwrap();
    let rd = LogReader::open(&vol, 0).unwrap();
    let ix = rd.index();
    assert!(ix.spans.len() >= 4, "{:?}", ix.spans);
    // Some segment straddles an epoch change.
    assert!(ix.entries.iter().any(|e| e.epoch != e.epoch_last));
    // A time recorded in several epochs has several hits, in log order.
    let t = ix
        .spans
        .iter()
        .map(|s| s.t_start + SEC)
        .find(|&t| ix.spans.iter().filter(|s| s.covers(t)).count() >= 2)
        .expect("overlapping epochs");
    let hits = rd.find_time(0, t);
    assert!(hits.len() >= 2, "{hits:?} {:?}", ix.spans);
    assert!(hits.windows(2).all(|w| w[0].pos < w[1].pos && w[0].epoch < w[1].epoch));
    common::check_reader(&vol, 0, &[0, 1], &[t], common::FULL, "epochs");
}

// spec: R3.10, R3.11

#[test]
fn truncated_summary_falls_back_to_scan() {
    let dev = setup(8);
    let mut r = recorder(&dev);
    // Tiny frames, all RAPs: far more than MAX_RAPS per segment. Pairs share a
    // wall time, so segment boundaries split equal-t_key runs.
    for i in 0..3000i64 {
        let d = [i as u8; 16];
        let ftype = if i % 10 == 0 { FType::Key } else { FType::SeekP };
        r.append(0, &Frame { track_id: 0, ftype, pts: i, dts: i, wall_ns: (1000 + i / 2) * SEC, data: &d }).unwrap();
    }
    r.commit().unwrap();
    let vol = Volume::open(&dev).unwrap();
    let rd = LogReader::open(&vol, 0).unwrap();
    assert!(rd.index().entries.iter().any(|e| e.has_summary && !e.summary_usable));
    common::check_reader(&vol, 0, &[0], &[], common::FULL, "truncated");
}

// spec: R9.2, R7.12

#[test]
fn reclaimed_segments_read_as_holes() {
    let dev = setup(8);
    let mut r = recorder(&dev);
    let mut g = Gen::new(4);
    for _ in 0..3000 {
        g.step(&mut r, false);
    }
    r.commit().unwrap();
    let vol = Volume::open(&dev).unwrap();
    let rd = LogReader::open(&vol, 0).unwrap();
    let oldest = rd.raps_forward(0, cromo::Pos { seg_seq: 0, seg_idx: 0, offset: 0 }).next().unwrap();
    assert!(rd.frame_at(oldest.pos).is_some());
    // Keep recording until the reader's snapshot is a full lap stale.
    for _ in 0..6000 {
        g.step(&mut r, false);
    }
    r.commit().unwrap();
    assert_eq!(rd.frame_at(oldest.pos), None, "reclaimed frame must not be returned");
    assert!(rd.decodable(&oldest).is_none());
    // Every frame returned from the stale snapshot is genuinely current.
    let cur = cromo::read_log(&vol, 0).unwrap().frames;
    for f in rd.frames_from(oldest.pos) {
        assert!(cur.contains(&f));
    }
}

// spec: R7.16

#[test]
fn incremental_refresh_matches_build() {
    let dev = setup(16);
    let mut r = recorder(&dev);
    let mut g = Gen::new(5);
    let mut rng = StdRng::seed_from_u64(55);
    let vol = Volume::open(&dev).unwrap();
    let mut rd = LogReader::open(&vol, 0).unwrap();
    let cache = cromo::SegCache::new(4);
    rd.set_cache(Some(cache.clone()));
    let mut refreshes = 0;
    for i in 0..40_000 {
        if i % 9000 == 4321 {
            g.wall -= 600 * SEC; // new epoch
        }
        g.step(&mut r, i % 7000 < 2000);
        // Mostly short gaps; sometimes more than a lap (full rebuild path).
        let check = if i % 15_000 == 14_999 { true } else { rng.random_ratio(1, 150) };
        if !check {
            continue;
        }
        if rng.random_bool(0.5) {
            r.commit().unwrap();
        }
        // Prime the cache with segments that are about to grow.
        let _ = rd.frames_from(cromo::Pos { seg_seq: 0, seg_idx: 0, offset: 0 }).count();
        rd.refresh().unwrap();
        refreshes += 1;
        let fresh = LogReader::open(&vol, 0).unwrap();
        assert_eq!(rd.index().entries, fresh.index().entries, "entries after step {i}");
        assert_eq!(rd.index().spans, fresh.index().spans, "spans after step {i}");
        let start = cromo::Pos { seg_seq: 0, seg_idx: 0, offset: 0 };
        let via_cache: Vec<_> = rd.frames_from(start).collect();
        let direct: Vec<_> = fresh.frames_from(start).collect();
        assert_eq!(via_cache, direct, "frames through the cache after step {i}");
    }
    assert!(refreshes > 100, "{refreshes}");
}

/// Counts reads, to measure index builds.
struct Counting<'a>(&'a SimDev, std::sync::atomic::AtomicU64);

impl cromo::BlockDev for Counting<'_> {
    fn size(&self) -> u64 {
        self.0.size()
    }
    fn read_at(&self, buf: &mut [u8], off: u64) -> std::io::Result<()> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.0.read_at(buf, off)
    }
    fn write_at(&self, buf: &[u8], off: u64) -> std::io::Result<()> {
        self.0.write_at(buf, off)
    }
    fn flush(&self) -> std::io::Result<()> {
        self.0.flush()
    }
}

// spec: R7.20, R7.22

#[test]
fn directories_make_cold_builds_cheap() {
    use std::sync::atomic::Ordering::Relaxed;
    // 1.5 laps of a 600-segment log, with a writer restart in the middle (its
    // directories then cover only what it wrote itself).
    let nsegs = 600;
    let dev = setup(nsegs);
    let cfg = WriterConfig { chunk: 16 * 1024, dir_every: 64, max_lag_ns: 0 };
    let mut wall = 1_700_000_000 * SEC;
    let mut n = 0i64;
    for part in 0..2 {
        let mut r = Recorder::open(Volume::open(&dev).unwrap(), cfg).unwrap();
        while r.position(0).unwrap().next_seq < [500, 900][part] {
            n += 1;
            wall += SEC / 30;
            let ftype = if n % 120 == 1 { FType::Key } else { FType::Other };
            let d = vec![n as u8; if ftype == FType::Key { 30_000 } else { 3_000 }];
            r.append(0, &Frame { track_id: 0, ftype, pts: n * 3000, dts: n * 3000, wall_ns: wall, data: &d }).unwrap();
            if n % 30 == 0 {
                r.commit().unwrap();
            }
        }
        r.close().unwrap();
    }
    let c = Counting(&dev, Default::default());
    let vol = Volume::open(&c).unwrap();
    let before = c.1.load(Relaxed);
    let fast = cromo::LogIndex::build(&vol, 0).unwrap();
    let fast_reads = c.1.load(Relaxed) - before;
    let probed = cromo::LogIndex::build_by_probing(&vol, 0).unwrap();
    let probe_reads = c.1.load(Relaxed) - before - fast_reads;
    assert_eq!(fast.entries, probed.entries);
    assert_eq!(fast.spans, probed.spans);
    assert!(fast.time_ranges().eq(probed.time_ranges()));
    assert_eq!(fast.entries.len(), nsegs as usize);
    eprintln!("cold build: {fast_reads} reads with directories, {probe_reads} probing");
    assert!(fast_reads * 8 < probe_reads, "{fast_reads} reads with directories vs {probe_reads}");
    common::check_reader(&vol, 0, &[0], &[], common::LIGHT, "directories");
}

// spec: R7.21

#[test]
fn directories_never_vouch_for_the_ring_tail() {
    // A crash while the writer begins overwriting the oldest segment can
    // leave its header torn. Directories written earlier still list it, so
    // the oldest segments must be probed, never taken from a directory.
    let nsegs = 40;
    let dev = setup(nsegs);
    let mut r =
        Recorder::open(Volume::open(&dev).unwrap(), WriterConfig { chunk: 16 * 1024, dir_every: 4, max_lag_ns: 0 })
            .unwrap();
    let mut wall = 1_700_000_000 * SEC;
    let mut n = 0i64;
    while r.position(0).unwrap().next_seq < 3 * nsegs + 7 {
        n += 1;
        wall += SEC / 30;
        let d = vec![n as u8; 4000];
        r.append(0, &Frame { track_id: 0, ftype: FType::Key, pts: n, dts: n, wall_ns: wall, data: &d }).unwrap();
        if n % 10 == 0 {
            r.commit().unwrap();
        }
    }
    let vol = r.close().unwrap();
    let ix = cromo::LogIndex::build(&vol, 0).unwrap();
    use cromo::BlockDev;
    // An abandon chain can leave the oldest intact and tear one behind it
    // (the first entry is always scanned anyway: it starts a span). Tear
    // the 2nd, 4th, ... oldest, up to the abandonment limit.
    let oldest: Vec<_> = ix.entries[..10].to_vec();
    for k in [1, 3, 5, 7, 9] {
        let victim = oldest[k];
        let off = vol.seg_offset(0, victim.idx).unwrap();
        dev.write_at(&[0x5Au8; 512], off + 512).unwrap();
        dev.flush().unwrap();
        let fast = cromo::LogIndex::build(&vol, 0).unwrap();
        let probed = cromo::LogIndex::build_by_probing(&vol, 0).unwrap();
        assert_eq!(fast.entries, probed.entries, "torn header of the #{k} oldest");
        assert!(!fast.entries.iter().any(|e| e.seq == victim.seq), "#{k}: torn segment indexed");
    }
}

// spec: R3.9, R2.7

#[test]
fn summaries_from_a_previous_format_are_ignored() {
    // Seqs restart at 1 in segment 0 after mkfs, so a new volume's open head
    // segment has the same seq as the old volume's segment there, whose
    // summary is still on disk. Found on the real card: the head's time
    // range was cut short by the old summary's `t_last`.
    let dev = setup(16);
    let fill = |dev: &SimDev, until_seq: u64, t0: i64| {
        let mut r = recorder(dev);
        let mut n = 0i64;
        while r.position(0).unwrap().next_seq < until_seq || r.position(0).unwrap().offset < 30_000 {
            n += 1;
            let d = vec![n as u8; 2000];
            let ftype = if n % 30 == 1 { FType::Key } else { FType::Other };
            r.append(0, &Frame { track_id: 0, ftype, pts: n, dts: n, wall_ns: t0 + n * SEC / 30, data: &d }).unwrap();
            if n % 15 == 0 {
                r.commit().unwrap();
            }
        }
        r.commit().unwrap();
        drop(r); // power cut: the head segment stays open, without a summary
    };
    fill(&dev, 12, 1_700_000_000 * SEC);
    let opt = MkfsOptions { seg_size: SEG, logs: vec![("x".into(), 1)], ..MkfsOptions::new([7; 16], 0) };
    mkfs(&dev, &opt).unwrap();
    // A later recording: the old summaries say the segments end in the past.
    fill(&dev, 5, 1_800_000_000 * SEC);
    let vol = Volume::open(&dev).unwrap();
    common::check_reader(&vol, 0, &[0], &[], common::LIGHT, "after reformat");
    let rd = LogReader::open(&vol, 0).unwrap();
    let last = rd.index().entries.last().unwrap();
    assert!(!last.has_summary, "the open head has no summary of its own: {last:?}");
}
