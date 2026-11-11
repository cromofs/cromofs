//! Segment index and time lookups (§8, §9), checked against a brute-force
//! oracle (`common`).

mod common;

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use vffs::format::FType;
use vffs::sim::SimDev;
use vffs::{Frame, LogReader, MkfsOptions, Recorder, Volume, WriterConfig, mkfs};

const SEG: u32 = 64 * 1024;
const SEC: i64 = 1_000_000_000;

fn setup(nsegs: u64) -> SimDev {
    let dev = SimDev::new((nsegs + 2) * SEG as u64);
    mkfs(&dev, &MkfsOptions { seg_size: SEG, logs: vec![("x".into(), 1)], ..MkfsOptions::new([9; 16], 0) }).unwrap();
    dev
}

/// Video (stream 0) at 30 fps with variable GOPs and SEEK_P every second,
/// plus audio (stream 1) at 50 fps. `clock(i)` adjusts wall time per tick.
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
            r.append(0, &Frame { stream_id: 1, ftype: FType::Other, pts, dts: pts, wall_ns: self.wall, data: &d })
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
            r.append(0, &Frame { stream_id: 0, ftype, pts, dts: pts, wall_ns: self.wall, data: &d }).unwrap();
        }
        if self.tick % 100 == 0 {
            r.commit().unwrap();
        }
    }
}

fn recorder(dev: &SimDev) -> Recorder<&SimDev> {
    Recorder::open(Volume::open(dev).unwrap(), WriterConfig { chunk: 16 * 1024 }).unwrap()
}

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

#[test]
fn truncated_summary_falls_back_to_scan() {
    let dev = setup(8);
    let mut r = recorder(&dev);
    // Tiny frames, all RAPs: far more than MAX_RAPS per segment. Pairs share a
    // wall time, so segment boundaries split equal-t_key runs.
    for i in 0..3000i64 {
        let d = [i as u8; 16];
        let ftype = if i % 10 == 0 { FType::Key } else { FType::SeekP };
        r.append(0, &Frame { stream_id: 0, ftype, pts: i, dts: i, wall_ns: (1000 + i / 2) * SEC, data: &d }).unwrap();
    }
    r.commit().unwrap();
    let vol = Volume::open(&dev).unwrap();
    let rd = LogReader::open(&vol, 0).unwrap();
    assert!(rd.index().entries.iter().any(|e| e.has_summary && !e.summary_usable));
    common::check_reader(&vol, 0, &[0], &[], common::FULL, "truncated");
}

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
    let oldest = rd.raps_forward(0, vffs::Pos { seg_seq: 0, seg_idx: 0, offset: 0 }).next().unwrap();
    assert!(rd.frame_at(oldest.pos).is_some());
    // Keep recording until the reader's snapshot is a full lap stale.
    for _ in 0..6000 {
        g.step(&mut r, false);
    }
    r.commit().unwrap();
    assert_eq!(rd.frame_at(oldest.pos), None, "reclaimed frame must not be returned");
    assert!(rd.decodable(&oldest).is_none());
    // Every frame returned from the stale snapshot is genuinely current.
    let cur = vffs::read_log(&vol, 0).unwrap().frames;
    for f in rd.frames_from(oldest.pos) {
        assert!(cur.contains(&f));
    }
}

#[test]
fn incremental_refresh_matches_build() {
    let dev = setup(16);
    let mut r = recorder(&dev);
    let mut g = Gen::new(5);
    let mut rng = StdRng::seed_from_u64(55);
    let vol = Volume::open(&dev).unwrap();
    let mut rd = LogReader::open(&vol, 0).unwrap();
    let cache = vffs::SegCache::new(4);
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
        let _ = rd.frames_from(vffs::Pos { seg_seq: 0, seg_idx: 0, offset: 0 }).count();
        rd.refresh().unwrap();
        refreshes += 1;
        let fresh = LogReader::open(&vol, 0).unwrap();
        assert_eq!(rd.index().entries, fresh.index().entries, "entries after step {i}");
        assert_eq!(rd.index().spans, fresh.index().spans, "spans after step {i}");
        let start = vffs::Pos { seg_seq: 0, seg_idx: 0, offset: 0 };
        let via_cache: Vec<_> = rd.frames_from(start).collect();
        let direct: Vec<_> = fresh.frames_from(start).collect();
        assert_eq!(via_cache, direct, "frames through the cache after step {i}");
    }
    assert!(refreshes > 100, "{refreshes}");
}
