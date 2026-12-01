//! Pooled zones (SPEC.md §4, §7.2): a log with guaranteed retention next to
//! a best-effort log, zone handovers, and what a crash in one leaves.

mod common;

use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use cromo::format::{BLOCK_SIZE, FType, Policy, SegHeader};
use cromo::sim::{Faults, SimDev};
use cromo::{
    BlockDev, Error, Frame, LogFrame, LogIndex, LogReader, MkfsOptions, Recorder, Volume, WriterConfig, ZoneTable,
    find_head, live_segments, mkfs, read_log,
};

const SEG: u32 = 64 * 1024;
const SEC: i64 = 1_000_000_000;
const SD: u16 = 0;
const HD: u16 = 1;

fn cfg() -> WriterConfig {
    WriterConfig { chunk: 16 * 1024, dir_every: 4, max_lag_ns: 0 }
}

/// A pool of `zones` zones of `zone_segs` 64 KiB segments, logs `sd` and `hd`.
fn setup(zones: u64, zone_segs: u32) -> SimDev {
    let dev = SimDev::new((zones * zone_segs as u64 + 2) * SEG as u64);
    let logs = vec![("sd".into(), 1), ("hd".into(), 1)];
    mkfs(&dev, &MkfsOptions { seg_size: SEG, logs, zone_segs, ..MkfsOptions::new([21; 16], 0) }).unwrap();
    dev
}

fn open<D: BlockDev>(dev: D, retain_s: i64) -> Recorder<D> {
    let mut r = Recorder::open(Volume::open(dev).unwrap(), cfg()).unwrap();
    r.set_policy(SD, Policy::Guaranteed { retain_ns: (retain_s * SEC) as u64 }).unwrap();
    r
}

fn payload(i: i64, len: usize) -> Vec<u8> {
    (0..len).map(|k| (i as usize * 31 + k * 7) as u8).collect()
}

/// Records both logs: one frame each every 100 ms of wall time.
struct Feed {
    /// Wall clock, ns.
    t: i64,
    n: i64,
}

impl Feed {
    fn new() -> Self {
        Feed { t: 1_700_000_000 * SEC, n: 0 }
    }

    /// `secs` seconds with frames of `sd` and `hd` bytes (0: that log is
    /// idle), committing every second.
    fn run<D: BlockDev>(&mut self, r: &mut Recorder<D>, secs: i64, sd: usize, hd: usize) {
        for _ in 0..secs * 10 {
            self.tick(r, sd, hd);
            if self.n % 10 == 0 {
                r.commit().unwrap();
            }
        }
        r.commit().unwrap();
    }

    /// 100 ms: one frame for each log that isn't idle. No commit.
    fn tick<D: BlockDev>(&mut self, r: &mut Recorder<D>, sd: usize, hd: usize) {
        self.t += SEC / 10;
        self.n += 1;
        for (log, len) in [(SD, sd), (HD, hd)] {
            if len > 0 {
                let d = payload(self.n, len);
                let (pts, wall_ns) = (self.n * 9000, self.t);
                r.append(log, &Frame { track_id: 0, ftype: FType::Key, pts, dts: pts, wall_ns, data: &d }).unwrap();
            }
        }
    }
}

/// Zones each log owns, and free ones.
fn owned<D: BlockDev>(r: &Recorder<D>) -> (usize, usize, usize) {
    let t = &r.pool().unwrap().table;
    (t.zones_of(SD).len(), t.zones_of(HD).len(), t.zones.iter().filter(|z| z.is_none()).count())
}

/// Recorded duration (§8) of what a log still holds, in seconds.
fn retained_s<D: BlockDev>(vol: &Volume<D>, log: u16) -> f64 {
    recorded_ns(&read_log(vol, log).unwrap().frames) as f64 / SEC as f64
}

fn recorded_ns(frames: &[LogFrame]) -> u64 {
    let mut d = 0;
    for w in frames.windows(2) {
        if w[1].epoch == w[0].epoch && !w[1].clock_discont && w[1].t_key > w[0].t_key {
            d += ((w[1].t_key - w[0].t_key) as u64).min(2 * SEC as u64);
        }
    }
    d
}

/// The index, and reads through it, agree with a scan of the live segments.
fn check_readers(dev: &SimDev, ctx: &str) {
    let vol = Volume::open(dev).unwrap();
    for log in [SD, HD] {
        common::check_reader(&vol, log, &[0], &[], common::LIGHT, ctx);
    }
}

// 3 KB every 100 ms fills a zone (4 segments) in about 7.4 s; 12 KB in about 1.9 s.
const SD_ZONE_S: f64 = 7.4;

// spec: I8, R4.3, R4.4, R4.6, R8.5
#[test]
fn guaranteed_log_keeps_its_duration_and_best_effort_takes_the_rest() {
    let dev = setup(30, 4);
    let mut r = open(&dev, 30);
    let mut feed = Feed::new();
    let vol = Volume::open(&dev).unwrap();

    // Steady state: SD holds 30 s plus at most two zones; HD everything else.
    feed.run(&mut r, 300, 3000, 12_000);
    let (sd, hd, free) = owned(&r);
    assert_eq!((free, sd + hd), (0, 30), "the card is full");
    assert!((5..=7).contains(&sd), "SD owns {sd} zones");
    let kept = retained_s(&vol, SD);
    assert!((30.0..=30.0 + 2.5 * SD_ZONE_S).contains(&kept), "SD retains {kept:.1} s");
    let hd_kept = retained_s(&vol, HD);
    assert!(hd_kept > 1.8 * (hd as f64 - 1.5), "HD retains {hd_kept:.1} s in {hd} zones");
    check_readers(&dev, "steady");

    // SD's bitrate triples: it takes zones from HD's tail to keep its 30 s.
    feed.run(&mut r, 120, 9000, 12_000);
    let (sd3, hd3, _) = owned(&r);
    assert!((13..=16).contains(&sd3) && hd3 == 30 - sd3, "SD owns {sd3} zones at three times the rate");
    assert!(retained_s(&vol, SD) >= 30.0);
    assert!(retained_s(&vol, HD) < hd_kept * 0.75, "HD gave up footage");
    check_readers(&dev, "busy");

    // A quiet scene: SD's expired zones go back to HD.
    feed.run(&mut r, 300, 3000, 12_000);
    let (sd1, hd1, _) = owned(&r);
    assert!((5..=7).contains(&sd1) && hd1 == 30 - sd1, "SD owns {sd1} zones again");
    assert!(retained_s(&vol, SD) >= 30.0);
    assert!(retained_s(&vol, HD) > hd_kept * 0.9, "HD has its space back");
    check_readers(&dev, "quiet");

    assert_eq!(r.total_stats().retention_shortfalls, 0, "the guarantee was never broken");
    assert!(r.stats(SD).zones_entered > 40 && r.stats(HD).zones_entered > 300);
}

// spec: R4.7, R4.6
#[test]
fn a_guarantee_that_does_not_fit_is_reported_as_a_shortfall() {
    let dev = setup(8, 4);
    // 300 s of SD is about 40 zones; the card has 8, and HD keeps 2.
    let mut r = open(&dev, 300);
    let mut feed = Feed::new();
    feed.run(&mut r, 40, 3000, 12_000);
    assert_eq!(r.stats(SD).retention_shortfalls, 0, "SD is still taking HD's zones");
    feed.run(&mut r, 120, 3000, 12_000);
    let (sd, hd, _) = owned(&r);
    assert_eq!((sd, hd), (6, 2), "HD is down to min_zones");
    assert!(r.stats(SD).retention_shortfalls > 0, "SD overwrote footage it owed");
    assert_eq!(r.stats(HD).retention_shortfalls, 0);
    // Recording carried on: SD holds what fits, newest first.
    let vol = Volume::open(&dev).unwrap();
    let kept = retained_s(&vol, SD);
    assert!((4.5 * SD_ZONE_S..300.0).contains(&kept), "SD retains {kept:.1} s");
    let last = read_log(&vol, SD).unwrap().frames.last().unwrap().t_key;
    assert_eq!(last, feed.t);
    check_readers(&dev, "shortfall");
}

// spec: R8.4, R8.5, R8.6
#[test]
fn retention_counts_recorded_time_not_the_wall_clock() {
    let dev = setup(30, 4);
    let mut r = open(&dev, 30);
    let mut feed = Feed::new();
    feed.run(&mut r, 100, 3000, 12_000);
    let cum = |r: &Recorder<&SimDev>| r.position(SD).unwrap().rec_cum_ns as f64 / SEC as f64;
    assert!((cum(&r) - 99.9).abs() < 0.01, "100 s recorded: {}", cum(&r));

    // The clock jumps to 2099: the wall clock says every zone is decades
    // old. Nothing expires; SD still holds its 30 s.
    feed.t += 73 * 365 * 86_400 * SEC;
    feed.run(&mut r, 20, 3000, 12_000);
    assert!((cum(&r) - 119.8).abs() < 0.2, "the jump itself is not recorded time: {}", cum(&r));
    let vol = Volume::open(&dev).unwrap();
    assert!(retained_s(&vol, SD) >= 30.0);
    assert!((5..=7).contains(&owned(&r).0));

    // Back to the right time (a new clock epoch), then the camera is off
    // for three days: neither counts, beyond the gap cap.
    feed.t -= 73 * 365 * 86_400 * SEC;
    feed.run(&mut r, 10, 3000, 12_000);
    feed.t += 3 * 86_400 * SEC;
    feed.run(&mut r, 10, 3000, 12_000);
    assert!((cum(&r) - 139.6).abs() < 0.5, "{}", cum(&r));
    assert!(retained_s(&vol, SD) >= 30.0, "SD holds 30 s of footage, not 30 s of calendar");

    // A gap shorter than a discontinuity counts up to the cap (2 s).
    let before = cum(&r);
    feed.t += 30 * SEC;
    feed.run(&mut r, 1, 3000, 12_000);
    assert!((cum(&r) - before - 3.0).abs() < 0.11, "{}", cum(&r) - before);

    // The writer recovers the count from the head segment (R8.6).
    let pos = r.position(SD).unwrap();
    drop(r);
    let r = Recorder::open(Volume::open(&dev).unwrap(), cfg()).unwrap();
    assert_eq!(r.position(SD).unwrap().rec_cum_ns, pos.rec_cum_ns);
    assert_eq!(r.position(SD).unwrap().epoch, pos.epoch);
}

// spec: R4.4, R7.25
#[test]
fn policy_and_zones_are_recovered_from_headers() {
    let dev = setup(30, 4);
    let mut r = open(&dev, 30);
    r.set_policy(HD, Policy::BestEffort { weight: 3, min_zones: 4 }).unwrap();
    let mut feed = Feed::new();
    feed.run(&mut r, 200, 3000, 12_000);
    let table = r.pool().unwrap().table.clone();
    let now = r.pool().unwrap().now.clone();
    drop(r);

    // A recorder without configuration carries on with the same policies.
    let mut r = Recorder::open(Volume::open(&dev).unwrap(), cfg()).unwrap();
    assert_eq!(r.policy(SD), Some(Policy::Guaranteed { retain_ns: 30 * SEC as u64 }));
    assert_eq!(r.policy(HD), Some(Policy::BestEffort { weight: 3, min_zones: 4 }));
    let got = &r.pool().unwrap().table;
    let key =
        |t: &ZoneTable| t.zones.iter().map(|z| z.as_ref().map(|z| (z.owner, z.base, z.rec_cum))).collect::<Vec<_>>();
    assert_eq!(key(got), key(&table), "the zone table is derived from the headers");
    assert_eq!(r.pool().unwrap().now, now);
    feed.run(&mut r, 200, 3000, 12_000);
    assert_eq!(r.total_stats().retention_shortfalls, 0);
    assert!(retained_s(&Volume::open(&dev).unwrap(), SD) >= 30.0);

    // A policy needs a pool volume.
    let plain = SimDev::new(22 * SEG as u64);
    mkfs(&plain, &MkfsOptions { seg_size: SEG, ..MkfsOptions::new([22; 16], 0) }).unwrap();
    let mut r = Recorder::open(Volume::open(&plain).unwrap(), cfg()).unwrap();
    assert!(matches!(r.set_policy(0, Policy::default()), Err(Error::InvalidArgument(_))));
}

/// Record until SD is about to take a zone from HD: its head segment is the
/// last of its zone. Returns the zone the allocator will hand over.
fn until_handover(r: &mut Recorder<&SimDev>, feed: &mut Feed) -> u32 {
    feed.run(r, 150, 3000, 12_000);
    loop {
        feed.tick(r, 3000, 0);
        let p = r.position(SD).unwrap();
        let pool = r.pool().unwrap();
        let Some((cur, _)) = p.open else { continue };
        let (start, len) = pool.table.range(pool.table.zone_of(cur));
        // In the last segment of its zone, with room for one more frame at most.
        if cur != start + len - 1 || p.offset < SEG - 4096 - 2 * 3100 {
            continue;
        }
        let z = pool.choose(SD).unwrap().zone;
        if pool.table.zones[z as usize].as_ref().is_some_and(|e| e.owner == HD) {
            r.commit().unwrap();
            return z;
        }
        // SD would reuse its own expired zone: let HD take that one first.
        feed.run(r, 2, 0, 12_000);
    }
}

fn pts_of<D: BlockDev>(vol: &Volume<D>, log: u16) -> Vec<i64> {
    read_log(vol, log).unwrap().frames.iter().map(|f| f.pts).collect()
}

// spec: R4.5, R7.23, R7.24, I9
#[test]
fn a_power_cut_during_a_zone_handover_leaves_one_owner() {
    let dev = setup(30, 4);
    let mut r = open(&dev, 30);
    let mut feed = Feed::new();
    let z = until_handover(&mut r, &mut feed);
    let (start, len) = r.pool().unwrap().table.range(z);
    let before = Volume::open(&dev).unwrap();
    let hd_before = pts_of(&before, HD);
    let sd_before = pts_of(&before, SD);
    let in_zone: Vec<i64> = read_log(&before, HD)
        .unwrap()
        .frames
        .iter()
        .filter(|f| (start..start + len).contains(&f.seg_idx))
        .map(|f| f.pts)
        .collect();
    assert!(in_zone.len() > 10);
    drop(before);

    // SD's next frames close its zone and open the first segment of HD's
    // oldest zone: one header write, then the barrier flush.
    let off = Volume::open(&dev).unwrap().seg_offset(SD, start).unwrap();
    let pre = dev.crash_select(|_| false);
    for _ in 0..3 {
        feed.tick(&mut r, 3000, 0);
    }
    assert_eq!(r.pool().unwrap().table.zones[z as usize].as_ref().unwrap().owner, SD);
    drop(r);

    // (a) The header never reached the card: the zone is still HD's, whole.
    let lost = pre.crash_select(|_| false);
    let vol = Volume::open(&lost).unwrap();
    assert_eq!(ZoneTable::probe(&vol).unwrap().zones[z as usize].as_ref().unwrap().owner, HD);
    assert_eq!(pts_of(&vol, HD), hd_before, "HD lost nothing");
    assert!(pts_of(&vol, SD).starts_with(&sd_before), "SD keeps what it committed");
    check_readers(&lost, "header lost");

    // (b) The header write tore: the zone stays HD's, minus its first segment.
    let torn = pre.crash_select(|_| false);
    let garbage = vec![0xA5u8; 512];
    torn.write_at(&garbage, off + 1024).unwrap();
    torn.flush().unwrap();
    let vol = Volume::open(&torn).unwrap();
    let t = ZoneTable::probe(&vol).unwrap();
    let e = t.zones[z as usize].as_ref().unwrap();
    assert_eq!((e.owner, e.first_k), (HD, 1));
    let hd_now = pts_of(&vol, HD);
    assert!(hd_now.len() < hd_before.len() && hd_now.iter().all(|p| hd_before.contains(p)));
    assert!(
        hd_before.iter().filter(|p| !in_zone.contains(p)).all(|p| hd_now.contains(p)),
        "only that zone lost frames"
    );
    assert!(live_segments(&vol, HD).unwrap().iter().all(|(i, _)| *i != start));
    check_readers(&torn, "header torn");
    // The writer takes the damaged zone again and carries on.
    let mut r = open(&torn, 30);
    let mut f2 = Feed { t: feed.t, n: feed.n };
    f2.run(&mut r, 60, 3000, 12_000);
    drop(r);
    check_readers(&torn, "after torn handover");

    // (c) The header is durable: the whole zone is SD's, and HD has lost
    // exactly the frames that were in it, although most of its segments
    // still hold HD's old headers and data.
    let dev = dev.crash_select(|_| false);
    let vol = Volume::open(&dev).unwrap();
    let e = ZoneTable::probe(&vol).unwrap().zones[z as usize].clone().unwrap();
    assert_eq!((e.owner, e.first_k), (SD, 0));
    let hd_now = pts_of(&vol, HD);
    let stale = (1..len).filter(|k| matches!(vol.probe(HD, start + k).unwrap(), cromo::SegProbe::Cur(_))).count();
    assert!(stale > 0, "HD's headers are still in the zone");
    let expect: Vec<i64> = hd_before.iter().copied().filter(|p| !in_zone.contains(p)).collect();
    // A frame that began in the zone before continues into this one.
    assert!(hd_now.len() <= expect.len() && expect.len() - hd_now.len() <= 1, "HD lost the zone and nothing else");
    assert!(live_segments(&vol, HD).unwrap().iter().all(|(i, _)| !(start..start + len).contains(i)));
    assert_eq!(find_head(&vol, SD).unwrap().unwrap().idx, start);
    check_readers(&dev, "handed over");
}

// spec: R4.5, R7.10
#[test]
fn a_zone_whose_first_segment_fails_is_not_entered() {
    let dev = setup(12, 4);
    let vol = Volume::open(&dev).unwrap();
    // Zone 2's first segment can't be written; nor can a segment inside zone 3.
    let bad = [vol.seg_offset(0, 8).unwrap(), vol.seg_offset(0, 13).unwrap()];
    drop(vol);
    dev.set_faults(Faults { eio_writes: bad.iter().map(|&o| o..o + SEG as u64).collect(), ..Default::default() });
    let mut r = open(&dev, 30);
    let mut feed = Feed::new();
    feed.run(&mut r, 25, 3000, 0);
    let t = &r.pool().unwrap().table;
    assert!(t.zones[2].is_none(), "zone 2 was skipped, not entered at its second segment");
    let zones: Vec<u32> = t.zones_of(SD).iter().map(|(z, _)| *z).collect();
    assert_eq!(zones, vec![0, 1, 3, 4]);
    assert_eq!(r.stats(SD).abandoned_segments, 2);
    let head = r.position(SD).unwrap().open.unwrap().0;
    drop(r);
    // Mount agrees, and finds the head behind the abandoned segments.
    let vol = Volume::open(&dev).unwrap();
    let t = ZoneTable::probe(&vol).unwrap();
    assert!(t.zones[2].is_none());
    let live: Vec<u32> = live_segments(&vol, SD).unwrap().iter().map(|(i, _)| *i).collect();
    let expect: Vec<u32> = (0..=head).filter(|i| !(8..12).contains(i) && *i != 13).collect();
    assert_eq!(live, expect);
    assert_eq!(find_head(&vol, SD).unwrap().unwrap().idx, head);
    let frames = read_log(&vol, SD).unwrap().frames;
    assert_eq!(frames.last().unwrap().t_key, feed.t);
    check_readers(&dev, "bad zone start");
}

// spec: R5.6
#[test]
fn a_frame_larger_than_the_logs_zones_is_an_error() {
    // One log, two zones of two segments: under 240 KiB of data.
    let dev = SimDev::new(6 * SEG as u64);
    let opt = MkfsOptions { seg_size: SEG, logs: vec![("x".into(), 1)], zone_segs: 2, ..MkfsOptions::new([23; 16], 0) };
    mkfs(&dev, &opt).unwrap();
    let mut r = Recorder::open(Volume::open(&dev).unwrap(), cfg()).unwrap();
    let big = payload(1, 300_000);
    fn f(i: i64, d: &[u8]) -> Frame<'_> {
        Frame { track_id: 0, ftype: FType::Key, pts: i, dts: i, wall_ns: i * SEC, data: d }
    }
    assert!(matches!(r.append(0, &f(1, &big)), Err(Error::InvalidArgument(_))));
    // The log is still usable, and a frame that fits wraps the two zones.
    for i in 2..12 {
        let d = payload(i, 60_000);
        r.append(0, &f(i, &d)).unwrap();
        r.commit().unwrap();
    }
    let vol = Volume::open(&dev).unwrap();
    let pts = pts_of(&vol, 0);
    assert_eq!(pts.last(), Some(&11));
    assert!(pts.len() >= 2 && pts.windows(2).all(|w| w[1] == w[0] + 1), "{pts:?}");
}

// ---------------------------------------------------------------------------
// A device that counts reads and notes every segment header written.
// ---------------------------------------------------------------------------

struct TraceDev {
    inner: SimDev,
    reads: AtomicU64,
    /// (data-area segment index, header) of each header write, in order.
    headers: Mutex<Vec<(u32, SegHeader)>>,
    /// Every write: (segment index, offset in the segment, length).
    writes: Mutex<Vec<(u32, u64, u64)>>,
}

impl TraceDev {
    fn new(inner: SimDev) -> Self {
        TraceDev { inner, reads: AtomicU64::new(0), headers: Mutex::default(), writes: Mutex::default() }
    }
}

impl BlockDev for TraceDev {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.read_at(buf, off)
    }
    fn write_at(&self, buf: &[u8], off: u64) -> io::Result<()> {
        let (seg, rel) = ((off / SEG as u64) as u32 - 1, off % SEG as u64);
        self.writes.lock().unwrap().push((seg, rel, buf.len() as u64));
        if rel == 0 {
            self.headers.lock().unwrap().push((seg, SegHeader::decode(&buf[..BLOCK_SIZE]).unwrap()));
        }
        self.inner.write_at(buf, off)
    }
    fn flush(&self) -> io::Result<()> {
        self.inner.flush()
    }
}

// spec: I5, R4.3, R4.5, R3.15
#[test]
fn a_log_writes_each_zone_front_to_back() {
    let dev = TraceDev::new(setup(30, 4));
    let mut r = open(&dev, 30);
    let mut feed = Feed::new();
    feed.run(&mut r, 200, 3000, 12_000);
    drop(r);
    let headers = dev.headers.lock().unwrap().clone();
    assert!(headers.len() > 300);
    let mut last: [Option<(u32, u64)>; 2] = [None; 2];
    // Which log's segment is open at each index.
    let mut open_at = std::collections::BTreeMap::new();
    for (idx, h) in &headers {
        assert_eq!(h.seg_idx, *idx, "seg_idx is the index in the data area");
        let l = h.log_id as usize;
        match last[l] {
            // The next segment of the zone, or the first of another zone
            // once this one is used up; seq advances with it.
            Some((i, seq)) => {
                assert_eq!(h.seg_seq, seq + 1);
                assert!(
                    *idx == i + 1 && idx % 4 != 0 || i % 4 == 3 && idx % 4 == 0,
                    "log {l}: segment {idx} after {i}"
                );
            }
            None => assert_eq!((idx % 4, h.seg_seq), (0, 1)),
        }
        // rec_cum never decreases along a log.
        last[l] = Some((*idx, h.seg_seq));
        open_at.retain(|_, owner| *owner != l);
        open_at.insert(*idx, l);
    }
    let cums: Vec<Vec<u64>> =
        (0..2).map(|l| headers.iter().filter(|(_, h)| h.log_id == l).map(|(_, h)| h.rec_cum_ns).collect()).collect();
    assert!(cums.iter().all(|c| c.windows(2).all(|w| w[0] <= w[1]) && c.last() > c.first()));
    assert!(
        headers
            .iter()
            .filter(|(_, h)| h.log_id == SD)
            .all(|(_, h)| h.policy == Policy::Guaranteed { retain_ns: 30 * SEC as u64 })
    );
    // Every write is inside one segment: I5 holds per zone as it does per ring.
    for &(_, rel, len) in dev.writes.lock().unwrap().iter() {
        assert!(rel % 4096 == 0 && len % 4096 == 0 && rel + len <= SEG as u64);
    }
}

// spec: R7.23, R7.24, I6
#[test]
fn mount_reads_one_header_per_zone() {
    let sim = setup(64, 16);
    let mut r = open(&sim, 30);
    let mut feed = Feed::new();
    feed.run(&mut r, 500, 3000, 12_000);
    drop(r);
    let dev = TraceDev::new(sim);
    let vol = Volume::open(&dev).unwrap();
    let base = dev.reads.load(Ordering::SeqCst);
    let t = ZoneTable::probe(&vol).unwrap();
    assert_eq!(dev.reads.load(Ordering::SeqCst) - base, 64, "zone table: one read per zone");
    assert!(t.zones.iter().all(|z| z.is_some()));
    // Head of each log: a binary search inside its newest zone (4 probes
    // for 16 segments) and the verification scan (up to K + 1 = 9).
    for log in [SD, HD] {
        let before = dev.reads.load(Ordering::SeqCst);
        let head = t.live_map(&vol, log).unwrap().unwrap().head;
        assert!(dev.reads.load(Ordering::SeqCst) - before <= 4 + 9);
        let newest = live_segments(&vol, log).unwrap().into_iter().map(|(i, h)| (h.seg_seq, i)).max().unwrap();
        assert_eq!((head.hdr.seg_seq, head.idx), newest);
    }
    assert!(dev.writes.lock().unwrap().is_empty(), "I6");
}

// spec: R7.16, R7.25
#[test]
fn a_reader_follows_zone_handovers() {
    let dev = setup(30, 4);
    let mut r = open(&dev, 30);
    let mut feed = Feed::new();
    feed.run(&mut r, 100, 3000, 12_000);
    let vol = Volume::open(&dev).unwrap();
    let mut rd = [LogReader::open(&vol, SD).unwrap(), LogReader::open(&vol, HD).unwrap()];
    // Rates change so zones move both ways while the readers follow.
    for (round, (sd, hd)) in [(9000, 12_000), (3000, 12_000), (9000, 3000), (3000, 12_000)].into_iter().enumerate() {
        for step in 0..12 {
            feed.run(&mut r, 10, sd, hd);
            for (log, rd) in rd.iter_mut().enumerate() {
                rd.refresh().unwrap();
                let fresh = LogIndex::build(&vol, log as u16).unwrap();
                assert_eq!(rd.index().entries, fresh.entries, "round {round} step {step} log {log}");
                assert_eq!(rd.index().spans, fresh.spans, "round {round} step {step} log {log}");
            }
        }
    }
    assert!(r.stats(SD).zones_entered > 20);
}

// spec: I5, R4.5, R6.4
#[test]
fn a_summary_held_for_a_zone_is_dropped_when_the_zone_is_handed_over() {
    let dev = TraceDev::new(setup(4, 4));
    let mut r = open(&dev, 3000);
    r.set_policy(HD, Policy::BestEffort { weight: 1, min_zones: 1 }).unwrap();
    let mut feed = Feed::new();
    // HD fills the card, then SD takes two of its zones and stops at the
    // very end of the second.
    feed.run(&mut r, 20, 0, 12_000);
    while owned(&r).0 < 2 {
        feed.run(&mut r, 1, 3000, 0);
    }
    loop {
        let p = r.position(SD).unwrap();
        if p.open.is_some_and(|(i, _)| i % 4 == 3) && p.offset >= SEG - 4096 - 2 * 3100 {
            break;
        }
        feed.tick(&mut r, 3000, 0);
    }
    r.commit().unwrap();
    assert_eq!(owned(&r), (2, 2, 0));
    // HD crosses from one of its two zones into the other: the summary of
    // the segment it just closed waits for the next commit's flush.
    let zone_of_head = |r: &Recorder<&TraceDev>| r.position(HD).unwrap().open.map(|(i, _)| i / 4);
    let from = zone_of_head(&r);
    while zone_of_head(&r) == from || zone_of_head(&r).is_none() {
        feed.tick(&mut r, 0, 12_000);
    }
    let left = from.unwrap();
    // SD needs a zone now and takes the one HD just left (HD's oldest).
    let n = dev.writes.lock().unwrap().len();
    while owned(&r).0 < 3 {
        feed.tick(&mut r, 3000, 0);
    }
    assert_eq!(r.pool().unwrap().table.zones[left as usize].as_ref().unwrap().owner, SD);
    r.commit().unwrap();
    r.commit().unwrap();
    // Since the handover, the only writes into that zone are SD's, into its
    // first segment: HD's summary for the zone's last segment was dropped.
    let writes = dev.writes.lock().unwrap()[n..].to_vec();
    let strays: Vec<_> = writes.iter().filter(|(seg, _, _)| seg / 4 == left && *seg != left * 4).collect();
    assert!(strays.is_empty(), "writes into a zone handed over: {strays:?}");
    assert!(writes.iter().any(|(seg, rel, _)| *seg == left * 4 && *rel == 0), "SD's header");
}

// spec: R7.11, R7.25, I2, I3
#[test]
fn a_stale_header_of_an_earlier_tenancy_is_not_live() {
    let dev = setup(4, 4);
    let mut r = open(&dev, 30);
    let mut feed = Feed::new();
    // HD alone goes round all four zones once, so every segment holds one
    // of its headers. Then segment 5 (zone 1, offset 1) stops taking writes:
    // each later pass abandons it, and its header from the first pass stays.
    feed.run(&mut r, 9, 0, 12_000);
    assert!(r.stats(HD).zones_entered >= 5);
    let off = Volume::open(&dev).unwrap().seg_offset(HD, 5).unwrap();
    let before = match Volume::open(&dev).unwrap().probe(HD, 5).unwrap() {
        cromo::SegProbe::Cur(h) => h.seg_seq,
        other => panic!("{other:?}"),
    };
    let bad = off..off + SEG as u64;
    dev.set_faults(Faults { eio_writes: [bad].into(), ..Default::default() });
    for round in 0..30 {
        feed.run(&mut r, 1, 0, 12_000);
        let vol = Volume::open(&dev).unwrap();
        // The header is still there, current for HD, and never live.
        assert!(matches!(vol.probe(HD, 5).unwrap(), cromo::SegProbe::Cur(h) if h.seg_seq == before));
        let live = live_segments(&vol, HD).unwrap();
        assert!(live.iter().all(|(i, _)| *i != 5), "round {round}");
        assert!(live.windows(2).all(|w| w[0].1.seg_seq < w[1].1.seg_seq));
        let pts = pts_of(&vol, HD);
        assert!(pts.windows(2).all(|w| w[0] < w[1]), "round {round}: frames out of order");
        assert_eq!(pts.last(), Some(&(feed.n * 9000)));
        let head = find_head(&vol, HD).unwrap().unwrap();
        // (A commit that exactly fills the segment closes it.)
        let p = r.position(HD).unwrap();
        assert_eq!((head.idx, head.hdr.seg_seq), p.open.unwrap_or((p.next_idx - 1, p.next_seq - 1)));
        check_readers(&dev, "stale header");
    }
    assert!(r.stats(HD).abandoned_segments >= 2);
}
