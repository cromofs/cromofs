//! Deterministic tests for SPEC.md rules that the randomized suites don't
//! pin down one by one.

use std::collections::BTreeMap;
use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use cromo::format::{BLOCK_SIZE, FType, REC_HDR_SIZE, TrackInfo, TrackKind};
use cromo::sim::{Faults, SimDev};
use cromo::{
    BlockDev, Error, Frame, LogReader, MkfsOptions, Playhead, Recorder, SegProbe, Volume, WriterConfig, find_head,
    live_segments, mkfs, plan, read_log, scan_segment,
};

const SEG: u32 = 64 * 1024;

fn cfg() -> WriterConfig {
    WriterConfig { chunk: 16 * 1024, dir_every: 4, max_lag_ns: 0 }
}

/// One log of `nsegs` segments.
fn setup(nsegs: u64) -> SimDev {
    let dev = SimDev::new((nsegs + 2) * SEG as u64);
    mkfs(&dev, &MkfsOptions { seg_size: SEG, logs: vec![("x".into(), 1)], ..MkfsOptions::new([11; 16], 0) }).unwrap();
    dev
}

fn frame(i: i64, ftype: FType, data: &[u8]) -> Frame<'_> {
    Frame { track_id: 0, ftype, pts: i * 3000, dts: i * 3000, wall_ns: 1_000_000_000 + i * 33_000_000, data }
}

fn payload(i: i64, len: usize) -> Vec<u8> {
    (0..len).map(|k| (i as usize * 31 + k * 7) as u8).collect()
}

fn info() -> TrackInfo {
    TrackInfo {
        kind: TrackKind::Video,
        codec: *b"avc1",
        timebase_num: 1,
        timebase_den: 90_000,
        width: 640,
        height: 360,
        sample_rate: 0,
        channels: 0,
        extradata: vec![1; 20],
    }
}

/// Record `n` frames of 3000 bytes, committing every 10.
fn record(r: &mut Recorder<&SimDev>, from: i64, n: i64) {
    for i in from..from + n {
        r.append(0, &frame(i, FType::Key, &payload(i, 3000))).unwrap();
        if i % 10 == 9 {
            r.commit().unwrap();
        }
    }
    r.commit().unwrap();
}

/// The writer may abandon up to 8 segments in a row (R7.10); mount must
/// still find the head behind them (R7.3, R7.4), at the start of the ring
/// and in the middle of it.
fn head_found_behind_abandoned(first_bad: u32) {
    let dev = setup(40);
    let vol = Volume::open(&dev).unwrap();
    let bad: Vec<_> = (first_bad..first_bad + 8)
        .map(|i| {
            let o = vol.seg_offset(0, i).unwrap();
            o..o + SEG as u64
        })
        .collect();
    drop(vol);
    dev.set_faults(Faults { eio_writes: bad, ..Default::default() });
    let mut r = Recorder::open(Volume::open(&dev).unwrap(), cfg()).unwrap();
    // Fill up to the bad run, cross it, and stop a few frames into the first
    // good segment after it.
    let mut n = 0;
    while r.position(0).unwrap().open.map(|(i, _)| i) != Some(first_bad + 8) {
        r.append(0, &frame(n, FType::Key, &payload(n, 3000))).unwrap();
        n += 1;
        if n % 10 == 0 {
            r.commit().unwrap();
        }
    }
    record(&mut r, n, 3);
    n += 3;
    assert_eq!(r.stats(0).abandoned_segments, 8);
    let pos = r.position(0).unwrap();
    assert_eq!(pos.open.map(|(i, _)| i), Some(first_bad + 8));
    drop(r);

    let vol = Volume::open(&dev).unwrap();
    let head = cromo::find_head(&vol, 0).unwrap().expect("log is not empty");
    assert_eq!((head.idx, head.hdr.seg_seq), pos.open.unwrap());
    let frames = read_log(&vol, 0).unwrap().frames;
    assert!(frames.iter().any(|f| f.pts == (n - 1) * 3000), "newest committed frame is readable");
    let r = Recorder::open(Volume::open(&dev).unwrap(), cfg()).unwrap();
    let resumed = r.position(0).unwrap();
    assert_eq!((resumed.open, resumed.offset), (pos.open, pos.offset), "the writer resumes where it stopped");
}

// spec: R7.3, R7.10
#[test]
fn head_found_behind_eight_abandoned_segments_at_ring_start() {
    head_found_behind_abandoned(0);
}

// spec: R7.4, R7.10
#[test]
fn head_found_behind_eight_abandoned_segments_mid_ring() {
    for first_bad in [1, 5, 13, 20, 31] {
        head_found_behind_abandoned(first_bad);
    }
}

// ---------------------------------------------------------------------------
// A device that records what the writer does to it.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Write { off: u64, len: u64 },
    Flush,
}

struct TraceDev {
    inner: SimDev,
    ops: Mutex<Vec<Op>>,
    reads: AtomicU64,
}

impl TraceDev {
    fn new(inner: SimDev) -> Self {
        TraceDev { inner, ops: Mutex::new(Vec::new()), reads: AtomicU64::new(0) }
    }
    fn ops(&self) -> Vec<Op> {
        self.ops.lock().unwrap().clone()
    }
    fn reads(&self) -> u64 {
        self.reads.load(Ordering::SeqCst)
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
        self.ops.lock().unwrap().push(Op::Write { off, len: buf.len() as u64 });
        self.inner.write_at(buf, off)
    }
    fn flush(&self) -> io::Result<()> {
        self.ops.lock().unwrap().push(Op::Flush);
        self.inner.flush()
    }
}

/// Two logs of 64 KiB segments.
fn two_logs(total_segs: u64) -> TraceDev {
    let dev = SimDev::new(total_segs * SEG as u64);
    let logs = vec![("sub".into(), 41), ("main".into(), 59)];
    mkfs(&dev, &MkfsOptions { seg_size: SEG, logs, ..MkfsOptions::new([12; 16], 0) }).unwrap();
    TraceDev::new(dev)
}

/// What the trace checker knows about one log.
#[derive(Default)]
struct LogTrace {
    /// Open segment: (idx, end of the last write, end of flushed data).
    open: Option<(u32, u64, u64)>,
    /// Its header has been flushed (R6.3).
    barrier_done: bool,
    last_idx: Option<u32>,
    /// Closed segments awaiting their summary → a flush has followed their data.
    closed: BTreeMap<u32, bool>,
    summaries: u64,
}

/// Replays a write trace and checks the write discipline: I4, I5, R1.2,
/// R1.4, R2.3, R5.3, R6.3, R6.4. Returns the number of summaries written.
fn check_trace(vol: &Volume<&TraceDev>, ops: &[Op]) -> u64 {
    check_trace_from(vol, ops, 0)
}

/// As [`check_trace`], for a trace that starts at a mount where each log's
/// first `closed` segments were full: their data is durable, and a summary
/// may still follow.
fn check_trace_from(vol: &Volume<&TraceDev>, ops: &[Op], closed: u32) -> u64 {
    let sb = vol.superblock();
    let s = sb.seg_size as u64;
    let p = sb.pad_unit as u64;
    let data_end = s - BLOCK_SIZE as u64;
    let mut logs: Vec<LogTrace> = sb.logs.iter().map(|_| LogTrace::default()).collect();
    for l in &mut logs {
        l.closed = (0..closed).map(|i| (i, true)).collect();
        l.last_idx = closed.checked_sub(1);
    }
    for (n, op) in ops.iter().enumerate() {
        let (off, len) = match *op {
            Op::Flush => {
                for l in &mut logs {
                    if let Some(o) = &mut l.open {
                        o.2 = o.1;
                        l.barrier_done = true;
                    }
                    l.closed.values_mut().for_each(|f| *f = true);
                }
                continue;
            }
            Op::Write { off, len } => (off, len),
        };
        let ctx = format!("op {n}: write {len} @ {off}");
        assert!(off % p == 0 && len % p == 0 && len > 0, "I5 alignment, {ctx}");
        // R1.2, R2.3: every write lies inside one segment of one log.
        let (li, d) = sb
            .logs
            .iter()
            .enumerate()
            .find(|(_, d)| (d.first_seg as u64 * s..(d.first_seg as u64 + d.nsegs as u64) * s).contains(&off))
            .unwrap_or_else(|| panic!("write outside every log, {ctx}"));
        let l = &mut logs[li];
        let idx = ((off - d.first_seg as u64 * s) / s) as u32;
        let rel = off % s;
        assert!(rel + len <= s, "write crosses a segment boundary, {ctx}");
        if rel == 0 {
            // A new segment: the header block alone (R6.3), in the next
            // segment of the ring, after the previous one was filled (R1.4).
            assert_eq!(len, BLOCK_SIZE as u64, "header is written alone, {ctx}");
            assert!(l.open.is_none(), "previous segment not written completely, {ctx}");
            assert_eq!(idx, l.last_idx.map_or(0, |i| (i + 1) % d.nsegs), "segments in ring order, {ctx}");
            l.closed.remove(&idx); // the ring wrapped onto it: its summary is dropped
            l.open = Some((idx, BLOCK_SIZE as u64, 0));
            l.barrier_done = false;
            l.last_idx = Some(idx);
        } else if rel == data_end {
            // A deferred summary (R6.4): only for a closed segment, after a flush.
            assert_eq!(len, BLOCK_SIZE as u64, "{ctx}");
            assert_eq!(l.closed.remove(&idx), Some(true), "summary before its data was flushed, {ctx}");
            l.summaries += 1;
        } else {
            // Data: into the open segment, after its header barrier, never
            // over flushed data (I4), at or after the previous write (I5).
            let (oi, end, flushed) = l.open.unwrap_or_else(|| panic!("data with no open segment, {ctx}"));
            assert_eq!(idx, oi, "data outside the open segment, {ctx}");
            assert!(l.barrier_done, "data before the header was flushed, {ctx}");
            assert!(rel >= flushed, "rewrites committed data, {ctx}");
            assert_eq!(rel, end, "not appended, {ctx}");
            assert!(rel + len <= data_end, "data runs into the summary block, {ctx}");
            l.open = Some((oi, rel + len, flushed));
            if rel + len == data_end {
                l.open = None;
                l.closed.insert(idx, false);
            }
        }
    }
    logs.iter().map(|l| l.summaries).sum()
}

// spec: I4, I5, R1.2, R1.4, R2.2, R2.3, R5.1, R5.3, R6.3, R6.4
#[test]
fn writes_append_within_the_open_segment_only() {
    let dev = two_logs(26);
    let sb_block = |seg: u64| {
        let mut b = vec![0u8; BLOCK_SIZE];
        dev.read_at(&mut b, seg * SEG as u64).unwrap();
        b
    };
    let sbs = (sb_block(0), sb_block(25));
    let mut r = Recorder::open(Volume::open(&dev).unwrap(), cfg()).unwrap();
    r.set_track(0, 0, info()).unwrap();
    r.set_track(1, 0, info()).unwrap();
    // Several laps of both logs, with frames that fragment over up to three
    // segments, and a restart without a clean close in the middle.
    for i in 0..1500i64 {
        if i == 700 {
            drop(r);
            r = Recorder::open(Volume::open(&dev).unwrap(), cfg()).unwrap();
        }
        let len = match i % 37 {
            0 => 130_000,
            5 | 20 => 40_000,
            k => 500 + 97 * k as usize,
        };
        let reads = dev.reads();
        r.append((i % 2) as u16, &frame(i, if i % 30 == 0 { FType::Key } else { FType::Other }, &payload(i, len)))
            .unwrap();
        if i % 7 == 6 {
            r.commit().unwrap();
        }
        // R5.1: the writer works from its state in RAM.
        assert_eq!(dev.reads(), reads, "append and commit read nothing");
    }
    r.close().unwrap();
    let vol = Volume::open(&dev).unwrap();
    let summaries = check_trace(&vol, &dev.ops());
    assert!(summaries > 40, "{summaries} summaries");
    for log in 0..2 {
        assert!(find_head(&vol, log).unwrap().unwrap().hdr.seg_seq > 3 * vol.log(log).unwrap().nsegs as u64);
    }
    // R2.2: the superblocks are written only by mkfs.
    assert!(sbs == (sb_block(0), sb_block(25)));
}

// spec: R2.4, R5.4
#[test]
fn commit_is_one_flush_for_every_log() {
    let dev = two_logs(26);
    let mut r = Recorder::open(Volume::open(&dev).unwrap(), cfg()).unwrap();
    let small = payload(1, 300);
    for log in 0..2 {
        r.append(log, &frame(0, FType::Key, &small)).unwrap();
    }
    r.commit().unwrap();
    // No segment boundary: one write per log, then the flush.
    let n = dev.ops().len();
    for log in 0..2 {
        r.append(log, &frame(1, FType::Other, &small)).unwrap();
    }
    r.commit().unwrap();
    let ops = dev.ops()[n..].to_vec();
    assert!(matches!(ops[..], [Op::Write { .. }, Op::Write { .. }, Op::Flush]), "{ops:?}");

    // Fill and close segments in both logs: their summaries are held back
    // until the commit's flush, and written right after it.
    let closed = |r: &Recorder<&TraceDev>| r.total_stats().segments_closed;
    let mut i = 2;
    while r.stats(0).segments_closed == 0 || r.stats(1).segments_closed == 0 {
        for log in 0..2 {
            r.append(log, &frame(i, FType::Other, &payload(i, 3000))).unwrap();
        }
        i += 1;
    }
    let n = dev.ops().len();
    let want = closed(&r);
    r.commit().unwrap();
    let ops = dev.ops()[n..].to_vec();
    let flush = ops.iter().position(|o| *o == Op::Flush).unwrap();
    assert_eq!(ops.iter().filter(|o| **o == Op::Flush).count(), 1, "{ops:?}");
    let after: Vec<u64> = ops[flush + 1..]
        .iter()
        .map(|o| match o {
            Op::Write { off, len } if *len == BLOCK_SIZE as u64 => off % SEG as u64,
            o => panic!("{o:?} after the commit's flush"),
        })
        .collect();
    assert_eq!(after.len() as u64, want, "one summary per closed segment");
    assert!(after.iter().all(|&rel| rel == (SEG as usize - BLOCK_SIZE) as u64), "only summaries follow the flush");
}

// spec: R2.5, R4.2
#[test]
fn default_layout_and_limits() {
    let seg = 4u64 << 20;
    let sb = plan(1002 * seg, &MkfsOptions::new([1; 16], 0)).unwrap();
    let l: Vec<_> = sb.logs.iter().map(|l| (l.log_id, l.name.as_str(), l.first_seg, l.nsegs)).collect();
    assert_eq!(l, [(0, "sub", 1, 390), (1, "main", 391, 580), (2, "audio", 971, 30)]);

    // At most 8 logs per volume.
    let many =
        |n: usize| MkfsOptions { logs: (0..n).map(|i| (format!("l{i}"), 1)).collect(), ..MkfsOptions::new([1; 16], 0) };
    assert!(plan(1002 * seg, &many(8)).is_ok());
    assert!(plan(1002 * seg, &many(9)).is_err());

    // At most 16 tracks per log, interleaved in arrival order.
    let dev = setup(12);
    let mut r = Recorder::open(Volume::open(&dev).unwrap(), cfg()).unwrap();
    let d = payload(0, 700);
    let bad = Frame { track_id: 16, ..frame(0, FType::Key, &d) };
    assert!(matches!(r.append(0, &bad), Err(Error::InvalidArgument(_))));
    assert!(matches!(r.set_track(0, 16, info()), Err(Error::InvalidArgument(_))));
    let order: Vec<u8> = (0..200u32).map(|i| ((i * 7 + i / 3) % 16) as u8).collect();
    for (i, &t) in order.iter().enumerate() {
        r.append(0, &Frame { track_id: t, ..frame(i as i64, FType::Other, &d) }).unwrap();
    }
    r.close().unwrap();
    let frames = read_log(&Volume::open(&dev).unwrap(), 0).unwrap().frames;
    assert_eq!(frames.iter().map(|f| f.track_id).collect::<Vec<_>>(), order);
}

// spec: R3.1, R3.2, R3.3, R3.7, R9.1
#[test]
fn segment_layout_sequence_numbers_and_pointers() {
    let dev = setup(10);
    let mut r = Recorder::open(Volume::open(&dev).unwrap(), cfg()).unwrap();
    r.set_track(0, 0, info()).unwrap();
    r.set_track(0, 1, info()).unwrap();
    let mut i = 0i64;
    let mut step = |r: &mut Recorder<&SimDev>, n: i64| {
        for _ in 0..n {
            let (ftype, len) = match i % 25 {
                0 => (FType::Key, if i % 50 == 0 { 90_000 } else { 5000 }),
                8 | 16 => (FType::SeekP, 2000),
                k => (FType::Other, 300 + 53 * k as usize),
            };
            r.append(0, &frame(i, ftype, &payload(i, len))).unwrap();
            // A second track with no RAPs.
            r.append(0, &Frame { track_id: 1, ..frame(i, FType::Other, &payload(i, 211)) }).unwrap();
            if i % 9 == 8 {
                r.commit().unwrap();
            }
            i += 1;
        }
    };
    // R3.2: the first segment ever written has seq 1.
    step(&mut r, 1);
    match Volume::open(&dev).unwrap().probe(0, 0).unwrap() {
        SegProbe::Cur(h) => assert_eq!(h.seg_seq, 1),
        p => panic!("{p:?}"),
    }
    step(&mut r, 400);
    r.close().unwrap();
    let mut r = Recorder::open(Volume::open(&dev).unwrap(), cfg()).unwrap();
    step(&mut r, 400);
    r.close().unwrap();

    let vol = Volume::open(&dev).unwrap();
    let live = live_segments(&vol, 0).unwrap();
    assert_eq!(live.len(), 10);
    // R3.2: strictly increasing along the ring, across laps and a restart.
    assert!(live.windows(2).all(|w| w[1].1.seg_seq == w[0].1.seg_seq + 1));
    assert!(live[0].1.seg_seq > 10, "several laps");
    let frames = read_log(&vol, 0).unwrap().frames;
    // R9.1: positions are ordered as the log is.
    assert!(frames.windows(2).all(|w| w[0].pos() < w[1].pos()));
    let data_end = SEG - BLOCK_SIZE as u32;
    for (idx, hdr) in &live {
        let seg = vol.read_segment(0, *idx).unwrap();
        let scan = scan_segment(&seg, hdr.seg_seq);
        // R3.1: records are 8-byte aligned and lie in [4 KiB, S − 4 KiB).
        assert!(!scan.records.is_empty());
        for rec in &scan.records {
            assert_eq!(rec.offset % 8, 0);
            assert!(rec.offset >= BLOCK_SIZE as u32);
            assert!(rec.offset as u64 + rec.hdr.size_on_disk() <= data_end as u64);
        }
        // R3.7: after an optional directory, the segment starts with one
        // INFO per track, before any frame or fragment.
        let lead: Vec<_> = scan.records.iter().skip_while(|r| r.hdr.ftype == FType::Dir).take(2).collect();
        assert!(lead.iter().all(|r| r.hdr.ftype == FType::Info), "seq {}", hdr.seg_seq);
        assert_eq!(lead.iter().map(|r| r.hdr.track_id).collect::<Vec<_>>(), [0, 1]);
        // R3.3: the header's pointers name the track's last KEY and last RAP
        // before this segment, by the first fragment's position.
        let before = |want: fn(FType) -> bool| {
            frames.iter().rev().find(|f| f.track_id == 0 && f.seg_seq < hdr.seg_seq && want(f.ftype))
        };
        let oldest = live[0].1.seg_seq;
        for (ptr, want) in [
            (hdr.tracks[0].last_kf, (|t| t == FType::Key) as fn(FType) -> bool),
            (hdr.tracks[0].last_rap, FType::is_rap as fn(FType) -> bool),
        ] {
            let ptr = ptr.expect("track 0 has had a KEY since the first segment");
            if ptr.seg_seq < oldest {
                // Reclaimed: the segment at that index carries another seq.
                assert!(live.iter().all(|(i, h)| *i != ptr.seg_idx || h.seg_seq != ptr.seg_seq));
                continue;
            }
            let f = before(want).expect("a live target");
            assert_eq!((ptr.seg_idx, ptr.seg_seq, ptr.offset, ptr.pts), (f.seg_idx, f.seg_seq, f.offset, f.pts));
        }
        assert_eq!(hdr.tracks[1].last_rap, None, "a track without RAPs has no pointer");
    }
}

// spec: R3.5, R3.6
#[test]
fn payloads_are_opaque_and_frame_types_are_the_publishers() {
    let dev = setup(12);
    let mut r = Recorder::open(Volume::open(&dev).unwrap(), cfg()).unwrap();
    // Payloads that look like CromoFS structures, and an empty one.
    let vol = Volume::open(&dev).unwrap();
    let mut sb = vec![0u8; BLOCK_SIZE];
    vol.dev().read_at(&mut sb, 0).unwrap();
    let mut lookalike = Vec::new();
    for _ in 0..40 {
        lookalike.extend_from_slice(b"A0RC");
        lookalike.extend_from_slice(&[0xFF; 60]);
        lookalike.extend_from_slice(b"A0SG");
    }
    let payloads: Vec<Vec<u8>> = vec![sb, lookalike, Vec::new(), vec![0; 5000], b"A0SM".repeat(3000)];
    let types = [FType::Key, FType::SeekP, FType::Other, FType::Other, FType::Key];
    for (i, (d, t)) in payloads.iter().zip(types).enumerate() {
        r.append(0, &frame(i as i64, t, d)).unwrap();
    }
    for t in [FType::Info, FType::Pad, FType::Dir] {
        assert!(matches!(r.append(0, &frame(9, t, b"x")), Err(Error::InvalidArgument(_))), "{t:?}");
    }
    r.close().unwrap();
    let frames = read_log(&vol, 0).unwrap().frames;
    assert_eq!(frames.iter().map(|f| f.ftype).collect::<Vec<_>>(), types);
    assert!(frames.iter().map(|f| &f.data).eq(payloads.iter()));
}

// spec: R5.6
#[test]
fn a_frame_larger_than_the_log_is_an_error() {
    let dev = setup(4);
    let mut r = Recorder::open(Volume::open(&dev).unwrap(), cfg()).unwrap();
    r.append(0, &frame(0, FType::Key, &payload(0, 1000))).unwrap();
    // Spans three of the four segments: stored.
    r.append(0, &frame(1, FType::Key, &payload(1, 150_000))).unwrap();
    r.commit().unwrap();
    // Would wrap onto its own first fragment: refused, not silently dropped.
    let big = payload(2, 4 * SEG as usize);
    assert!(matches!(r.append(0, &frame(2, FType::Key, &big)), Err(Error::InvalidArgument(_))));
    // The log stays usable, and nothing of the refused frame is read back.
    r.append(0, &frame(3, FType::Key, &payload(3, 1000))).unwrap();
    r.close().unwrap();
    let frames = read_log(&Volume::open(&dev).unwrap(), 0).unwrap().frames;
    assert!(frames.iter().all(|f| f.data == payload(f.pts / 3000, f.data.len())));
    assert_eq!(frames.last().map(|f| f.pts), Some(3 * 3000));
    assert!(frames.iter().all(|f| f.pts != 2 * 3000));
}

// spec: R6.1, R9.4
#[test]
fn data_is_durable_only_after_the_flush() {
    let dev = setup(12);
    let mut r = Recorder::open(Volume::open(&dev).unwrap(), cfg()).unwrap();
    let app = |r: &mut Recorder<&SimDev>, i: i64| {
        r.append(0, &frame(i, FType::Key, &payload(i, 3000))).unwrap();
    };
    (0..5).for_each(|i| app(&mut r, i));
    r.commit().unwrap();
    // 10 more frames within the same segment: full chunks reach the device,
    // nothing is flushed.
    (5..15).for_each(|i| app(&mut r, i));
    assert_eq!(r.position(0).unwrap().open.map(|(i, _)| i), Some(0));
    assert!(dev.pending_writes() > 0);
    let count = |d: &SimDev| read_log(&Volume::open(d).unwrap(), 0).unwrap().frames.len();
    // R9.4: a reader sees what has been written, committed or not.
    let seen = count(&dev);
    assert!((6..15).contains(&seen), "{seen}");
    // R6.1: a power cut keeps only what was flushed.
    assert_eq!(count(&dev.crash_select(|_| false)), 5);
    r.commit().unwrap();
    assert_eq!(count(&dev.crash_select(|_| false)), 15);
}

// spec: R6.5, R8.2
#[test]
fn summary_and_next_header_split_the_clock_at_a_segment_boundary() {
    let dev = setup(12);
    let mut r =
        Recorder::open(Volume::open(&dev).unwrap(), WriterConfig { chunk: 16 * 1024, dir_every: 0, max_lag_ns: 0 })
            .unwrap();
    // 14 records of exactly 4 KiB fill a 56 KiB data area: the 15th frame
    // finds its segment full. The clock steps back an hour at that frame.
    let d = payload(0, BLOCK_SIZE - REC_HDR_SIZE);
    let wall = |i: i64| 1_000_000_000_000 + i * 1_000_000 - if i >= 14 { 3_600_000_000_000 } else { 0 };
    for i in 0..20 {
        r.append(0, &Frame { wall_ns: wall(i), ..frame(i, FType::Other, &d) }).unwrap();
    }
    r.close().unwrap();
    let vol = Volume::open(&dev).unwrap();
    let hdr = |idx| match vol.probe(0, idx).unwrap() {
        SegProbe::Cur(h) => h,
        p => panic!("{p:?}"),
    };
    let (h0, h1) = (hdr(0), hdr(1));
    let sum = vol.read_summary(0, 0, h0.seg_seq, h0.crc).unwrap().expect("summary of the closed segment");
    // The summary describes its own records; the next header starts with the new frame.
    assert_eq!((h0.t_first, h0.epoch), (wall(0), 0));
    assert_eq!((sum.t_last, sum.epoch_last, sum.nrecs), (wall(13), 0, 14));
    assert_eq!((h1.t_first, h1.epoch), (wall(14), 1));
}

// spec: I6, R7.1
#[test]
fn mounting_and_reading_never_write() {
    let dev = two_logs(26);
    let mut r = Recorder::open(Volume::open(&dev).unwrap(), cfg()).unwrap();
    r.set_track(0, 0, info()).unwrap();
    for i in 0..600i64 {
        let ftype = if (i / 2) % 10 == 0 { FType::Key } else { FType::Other };
        r.append((i % 2) as u16, &frame(i, ftype, &payload(i, 2500))).unwrap();
        if i % 10 == 9 {
            r.commit().unwrap();
        }
    }
    drop(r); // not a clean close: summaries and a partial segment are left behind
    let ops = dev.ops().len();
    let vol = Volume::open(&dev).unwrap();
    for log in 0..2 {
        assert!(find_head(&vol, log).unwrap().is_some());
        assert!(!read_log(&vol, log).unwrap().frames.is_empty());
        let mut rd = LogReader::open(&vol, log).unwrap();
        let t = rd.index().spans[0].t_end;
        assert!(!rd.find_time(0, t).is_empty());
        let mut ph = Playhead::new(0);
        assert!(ph.seek_oldest(&rd));
        assert!(ph.frames(&rd).count() > 10);
        rd.refresh().unwrap();
    }
    let rec = Recorder::open(Volume::open(&dev).unwrap(), cfg()).unwrap();
    drop(rec);
    assert_eq!(dev.ops().len(), ops, "no write and no flush");
}

// spec: R9.3
#[test]
fn seek_before_the_oldest_rap_starts_at_the_first_one_after() {
    let dev = setup(8);
    let mut r = Recorder::open(Volume::open(&dev).unwrap(), cfg()).unwrap();
    // GOPs of 50 frames (about 2.7 segments): after a few laps the oldest
    // live segment starts in the middle of a GOP.
    for i in 0..1000i64 {
        let ftype = if i % 50 == 0 { FType::Key } else { FType::Other };
        r.append(0, &frame(i, ftype, &payload(i, 3000))).unwrap();
        if i % 10 == 9 {
            r.commit().unwrap();
        }
    }
    r.close().unwrap();
    let vol = Volume::open(&dev).unwrap();
    let frames = read_log(&vol, 0).unwrap().frames;
    let first_key = frames.iter().find(|f| f.ftype == FType::Key).unwrap();
    assert!(frames[0].ftype != FType::Key && frames[0].t_key < first_key.t_key);
    let rd = LogReader::open(&vol, 0).unwrap();
    for t in [frames[0].t_key, first_key.t_key - 1] {
        let raps = rd.find_time(0, t);
        assert_eq!(raps.len(), 1);
        assert_eq!((raps[0].pos, raps[0].t_key), (first_key.pos(), first_key.t_key));
    }
    // From the first RAP on, lookups return the RAP at or before `t`.
    let later = frames.iter().find(|f| f.pos() > first_key.pos()).unwrap();
    assert_eq!(rd.find_time(0, later.t_key)[0].pos, first_key.pos());
}

// spec: R7.8, I4
#[test]
fn a_full_head_segment_is_not_written_again_after_mount() {
    // Fill segment 0 to within 16 bytes of the end of its data area (too
    // little for another record: the tail is zero-filled, R3.8) and commit,
    // which closes it.
    let fill = |keep_summary: bool| -> TraceDev {
        let dev = setup(12);
        let wc = WriterConfig { chunk: 16 * 1024, dir_every: 0, max_lag_ns: 0 };
        let mut r = Recorder::open(Volume::open(&dev).unwrap(), wc).unwrap();
        for i in 0..14 {
            let len = if i == 13 { BLOCK_SIZE - REC_HDR_SIZE - 16 } else { BLOCK_SIZE - REC_HDR_SIZE };
            r.append(0, &frame(i, FType::Key, &payload(i, len))).unwrap();
        }
        r.commit().unwrap();
        assert_eq!(r.stats(0).segments_closed, 1);
        assert_eq!(dev.pending_writes(), 1, "the summary, written after the commit's flush");
        drop(r);
        // A power cut that keeps or loses the summary.
        TraceDev::new(dev.crash_select(|_| keep_summary))
    };
    let seg0 = SEG as u64; // the log's segment 0 follows SB0
    let summary_off = seg0 + (SEG as usize - BLOCK_SIZE) as u64;
    for keep_summary in [true, false] {
        let dev = fill(keep_summary);
        let wc = WriterConfig { chunk: 16 * 1024, dir_every: 0, max_lag_ns: 0 };
        let mut r = Recorder::open(Volume::open(&dev).unwrap(), wc).unwrap();
        r.append(0, &frame(14, FType::Key, &payload(14, 1000))).unwrap();
        r.commit().unwrap();
        r.close().unwrap();
        let ops = dev.ops();
        // The first write opens segment 1.
        assert_eq!(ops[0], Op::Write { off: seg0 + SEG as u64, len: BLOCK_SIZE as u64 }, "{ops:?}");
        // Segment 0 gets its missing summary, after a flush, and nothing else.
        let into_seg0: Vec<Op> =
            ops.iter().copied().filter(|o| matches!(o, Op::Write { off, .. } if *off < seg0 + SEG as u64)).collect();
        let want = if keep_summary { vec![] } else { vec![Op::Write { off: summary_off, len: BLOCK_SIZE as u64 }] };
        assert_eq!(into_seg0, want, "summary kept: {keep_summary}");
        let vol = Volume::open(&dev).unwrap();
        check_trace_from(&vol, &ops, 1);
        let h = match vol.probe(0, 0).unwrap() {
            SegProbe::Cur(h) => h,
            p => panic!("{p:?}"),
        };
        assert_eq!(vol.read_summary(0, 0, h.seg_seq, h.crc).unwrap().map(|s| s.nrecs), Some(14));
        assert_eq!(read_log(&vol, 0).unwrap().frames.len(), 15);
    }
}

// ---------------------------------------------------------------------------
// Lagging commits (§6)
// ---------------------------------------------------------------------------

fn lag_cfg() -> WriterConfig {
    WriterConfig { max_lag_ns: 2_000_000_000, ..cfg() }
}

const SEC: i64 = 1_000_000_000;

/// An audio-like log: 170-byte frames, 47 a second (about 8 KiB/s on disk
/// with record headers), committed every second for two minutes. Returns
/// the recorder and, per commit, the frames appended so far.
fn record_audio(dev: &SimDev, wc: WriterConfig) -> Recorder<&SimDev> {
    let mut r = Recorder::open(Volume::open(dev).unwrap(), wc).unwrap();
    for i in 0..120 * 47i64 {
        let d = payload(i, 170);
        let f = Frame { track_id: 0, ftype: FType::Other, pts: i, dts: i, wall_ns: i * SEC / 47, data: &d };
        r.append(0, &f).unwrap();
        if i % 47 == 46 {
            r.commit().unwrap();
        }
    }
    r
}

// spec: R6.8, R6.9, I7
#[test]
fn a_low_rate_log_commits_whole_blocks_without_padding() {
    let (plain, lag) = (setup(40), setup(40));
    let padded = record_audio(&plain, cfg()).stats(0);
    let mut r = record_audio(&lag, lag_cfg());
    let s = r.stats(0);
    // Padding every commit costs this log about 1 KiB a second (7% of its
    // writes); lagging commits pad only where a segment ends.
    assert!(padded.pad_bytes > 100_000, "{padded:?}");
    assert!(s.pad_bytes < 8_000, "{s:?}");
    assert!(s.device_bytes + 100_000 < padded.device_bytes, "{} vs {}", s.device_bytes, padded.device_bytes);
    assert_eq!(s.commits, padded.commits);

    // What a commit leaves in RAM is less than one block: at this rate,
    // under half a second of audio.
    let pos = r.position(0).unwrap();
    let (seq, off) = pos.durable;
    assert_eq!(Some(seq), pos.open.map(|(_, s)| s));
    assert!(off % 4096 == 0 && pos.offset - off < 4096, "{pos:?}");
    let cut = lag.crash_select(|_| false);
    let got = read_log(&Volume::open(&cut).unwrap(), 0).unwrap().frames;
    let total = 120 * 47;
    assert!(got.len() < total && total - got.len() <= 4096 / 234 + 1, "{} of {total} frames survive", got.len());
    assert!(got.iter().enumerate().all(|(i, f)| f.pts == i as i64), "a prefix, in order");
    assert!(got.iter().all(|f| (f.seg_seq, f.offset) < pos.durable));

    // `sync` makes all of it durable (as do `close` and `power_fail`).
    r.sync().unwrap();
    assert_eq!(r.position(0).unwrap().durable.1 % 4096, 0);
    let cut = lag.crash_select(|_| false);
    assert_eq!(read_log(&Volume::open(&cut).unwrap(), 0).unwrap().frames.len(), total);
}

// spec: R6.8
#[test]
fn a_sparse_log_is_padded_once_its_tail_is_older_than_max_lag() {
    // One 200-byte record a second (metadata), committed each second.
    let dev = setup(40);
    let mut r = Recorder::open(Volume::open(&dev).unwrap(), lag_cfg()).unwrap();
    for i in 0..60i64 {
        let d = payload(i, 200);
        r.append(0, &Frame { track_id: 0, ftype: FType::Other, pts: i, dts: i, wall_ns: i * SEC, data: &d }).unwrap();
        r.commit().unwrap();
        // A power cut now loses nothing older than max_lag (2 s).
        let cut = dev.crash_select(|_| false);
        let last = read_log(&Volume::open(&cut).unwrap(), 0).unwrap().frames.last().map_or(-1, |f| f.pts);
        assert!(last >= i - 2, "at {i} s the newest durable record is {last}");
    }
    // It padded on about every third commit, not on every one.
    let pads = r.stats(0).pad_bytes / 4096;
    assert!((15..=25).contains(&pads), "{pads} blocks of padding in 60 commits");
}

// spec: R6.8, I4, I5, R6.2, R7.5, R7.6
#[test]
fn lagging_commits_keep_the_write_discipline() {
    let dev = two_logs(26);
    let mut r = Recorder::open(Volume::open(&dev).unwrap(), lag_cfg()).unwrap();
    // Log 0 at a low rate, log 1 with frames that fragment, a restart
    // without a clean close, and a power-fail commit in the middle.
    for i in 0..3000i64 {
        if i == 1400 {
            drop(r);
            r = Recorder::open(Volume::open(&dev).unwrap(), lag_cfg()).unwrap();
        }
        let (log, len) = if i % 3 == 0 { (1, if i % 111 == 0 { 100_000 } else { 2500 }) } else { (0, 170) };
        let d = payload(i, len);
        let f = Frame { track_id: 0, ftype: FType::Key, pts: i, dts: i, wall_ns: i * SEC / 60, data: &d };
        r.append(log, &f).unwrap();
        if i % 20 == 19 {
            r.commit().unwrap();
        }
        if i == 2000 {
            r.power_fail().unwrap();
            assert_eq!(r.position(0).unwrap().durable.1 % 4096, 0);
            r.resume();
        }
    }
    r.close().unwrap();
    let vol = Volume::open(&dev).unwrap();
    // I4, I5: no written block is written again, by a lagging commit or
    // by the resume after the restart.
    assert!(check_trace(&vol, &dev.ops()) > 20);
    for log in 0..2 {
        let pts: Vec<i64> = read_log(&vol, log).unwrap().frames.iter().map(|f| f.pts).collect();
        assert!(pts.windows(2).all(|w| w[0] < w[1]) && pts.last().is_some_and(|p| *p >= 2997));
    }
}
