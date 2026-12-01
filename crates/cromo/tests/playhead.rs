//! Playhead (§9): seeks, decode order, trick play, live follow and the ring
//! tail, checked against a whole-log read.

use cromo::format::{FType, TrackInfo, TrackKind};
use cromo::sim::SimDev;
use cromo::{Dir, Frame, LogFrame, LogReader, MkfsOptions, Playhead, Recorder, Volume, WriterConfig, mkfs, read_log};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

const SEG: u32 = 64 * 1024;
const SEC: i64 = 1_000_000_000;
const VIDEO: u8 = 0;
const AUDIO: u8 = 1;

fn setup(nsegs: u64) -> SimDev {
    let dev = SimDev::new((nsegs + 2) * SEG as u64);
    mkfs(&dev, &MkfsOptions { seg_size: SEG, logs: vec![("x".into(), 1)], ..MkfsOptions::new([9; 16], 0) }).unwrap();
    dev
}

fn recorder(dev: &SimDev) -> Recorder<&SimDev> {
    Recorder::open(Volume::open(dev).unwrap(), WriterConfig { chunk: 16 * 1024, dir_every: 4, max_lag_ns: 0 }).unwrap()
}

fn info(kind: TrackKind, width: u32) -> TrackInfo {
    TrackInfo {
        kind,
        codec: if kind == TrackKind::Video { *b"avc1" } else { *b"mp4a" },
        timebase_num: 1,
        timebase_den: 90_000,
        width,
        height: if kind == TrackKind::Video { 360 } else { 0 },
        sample_rate: if kind == TrackKind::Audio { 48_000 } else { 0 },
        channels: if kind == TrackKind::Audio { 1 } else { 0 },
        extradata: vec![1, 2, 3],
    }
}

/// Video at ~30 fps, variable GOPs, SEEK_P every second; audio at 50 fps.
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

    fn step(&mut self, r: &mut Recorder<&SimDev>) {
        self.tick += 1;
        self.wall += SEC / 100;
        if self.tick % 2 == 0 {
            let d = vec![0xAA; self.rng.random_range(100..400)];
            let pts = self.tick * 480;
            let f = Frame { track_id: AUDIO, ftype: FType::Other, pts, dts: pts, wall_ns: self.wall, data: &d };
            r.append(0, &f).unwrap();
        }
        if self.tick % 3 == 0 {
            let n = self.tick / 3;
            let (ftype, len) = if self.gop_left == 0 {
                self.gop_left = if self.rng.random_bool(0.3) { self.rng.random_range(240..360) } else { 120 };
                (FType::Key, self.rng.random_range(5000..90_000))
            } else if n % 30 == 0 {
                (FType::SeekP, 3000)
            } else {
                (FType::Other, self.rng.random_range(200..1500))
            };
            self.gop_left -= 1;
            let d = vec![n as u8; len];
            let pts = n * 3000;
            r.append(0, &Frame { track_id: VIDEO, ftype, pts, dts: pts, wall_ns: self.wall, data: &d }).unwrap();
        }
        if self.tick % 100 == 0 {
            r.commit().unwrap();
        }
    }
}

fn track_frames(all: &[LogFrame], track: u8) -> Vec<LogFrame> {
    all.iter().filter(|f| f.track_id == track).cloned().collect()
}

/// What a playhead started at `start` must return: for a KEY, every frame of
/// the track from it; for a SEEK_P, its KEY (lead-in), then the SEEK_P and
/// every later frame of the track.
fn expected(frames: &[LogFrame], start: cromo::Pos) -> Vec<(cromo::Pos, bool)> {
    let i = frames.iter().position(|f| f.pos() == start).expect("start frame in log");
    let mut out = Vec::new();
    if frames[i].ftype == FType::SeekP {
        let k = frames[..i].iter().rposition(|f| f.ftype == FType::Key).expect("KEY before SEEK_P");
        out.push((frames[k].pos(), true));
    }
    out.extend(frames[i..].iter().map(|f| (f.pos(), false)));
    out
}

fn played<'v, D: cromo::BlockDev>(ph: &mut Playhead<'v, D>, rd: &LogReader<'v, D>) -> Vec<(cromo::Pos, bool)> {
    ph.frames(rd).map(|p| (p.frame.pos(), p.lead_in)).collect()
}

// spec: R9.6, R9.7, R9.9

#[test]
fn seek_time_starts_at_the_right_frame_and_plays_in_order() {
    let dev = setup(64);
    let mut r = recorder(&dev);
    r.set_track(0, VIDEO, info(TrackKind::Video, 640)).unwrap();
    r.set_track(0, AUDIO, info(TrackKind::Audio, 0)).unwrap();
    let mut g = Gen::new(1);
    for _ in 0..8000 {
        g.step(&mut r);
    }
    r.commit().unwrap();
    let vol = Volume::open(&dev).unwrap();
    let rd = LogReader::open(&vol, 0).unwrap();
    let all = read_log(&vol, 0).unwrap().frames;
    let video = track_frames(&all, VIDEO);
    let audio = track_frames(&all, AUDIO);
    let span = rd.index().spans[0];
    let mut rng = StdRng::seed_from_u64(11);
    let mut seekp_starts = 0;
    for _ in 0..40 {
        let t = rng.random_range(span.t_start..=span.t_end);
        let mut v = Playhead::new(VIDEO);
        assert!(v.seek_time(&rd, None, t));
        let start = v.start().unwrap();
        // The last RAP at or before t.
        let want = video.iter().rfind(|f| f.ftype.is_rap() && f.t_key <= t).map(|f| f.pos()).unwrap();
        assert_eq!(start, want, "t={t}");
        seekp_starts += (video.iter().find(|f| f.pos() == start).unwrap().ftype == FType::SeekP) as u32;
        assert_eq!(played(&mut v, &rd), expected(&video, start));
        assert_eq!(v.track_info().unwrap().kind, TrackKind::Video);
        // Audio starts at its first frame with t_key ≥ t.
        let mut a = Playhead::new(AUDIO);
        assert!(a.seek_time(&rd, Some(span.epoch), t));
        let first = audio.iter().find(|f| f.t_key >= t).unwrap();
        assert_eq!(a.start(), Some(first.pos()));
        assert_eq!(a.frames(&rd).count(), audio.len() - audio.iter().position(|f| f == first).unwrap());
    }
    assert!(seekp_starts > 10, "{seekp_starts}");
    // Outside the recording: no start, and the playhead stays put.
    let mut v = Playhead::new(VIDEO);
    assert!(!v.seek_time(&rd, None, span.t_end + SEC));
    assert!(v.next(&rd).is_none());
    assert!(!v.seek_time(&rd, Some(span.epoch + 1), span.t_start));
}

// spec: R9.8

#[test]
fn seek_rap_steps_through_raps_both_ways() {
    let dev = setup(32);
    let mut r = recorder(&dev);
    let mut g = Gen::new(2);
    for _ in 0..5000 {
        g.step(&mut r);
    }
    r.commit().unwrap();
    let vol = Volume::open(&dev).unwrap();
    let rd = LogReader::open(&vol, 0).unwrap();
    // Decodable RAPs: a SEEK_P at the ring tail may have lost its KEY.
    let video = track_frames(&read_log(&vol, 0).unwrap().frames, VIDEO);
    let first_key = video.iter().position(|f| f.ftype == FType::Key).unwrap();
    let raps: Vec<_> = video[first_key..].iter().filter(|f| f.ftype.is_rap()).map(|f| f.pos()).collect();
    assert!(video[..first_key].iter().any(|f| f.ftype == FType::SeekP), "ring tail starts mid-GOP");
    // No INFO here: video is recognized by its RAPs.
    let mut v = Playhead::new(VIDEO);
    assert!(v.seek_oldest(&rd));
    assert_eq!(v.start(), Some(raps[0]));
    for want in &raps[1..] {
        assert!(v.seek_rap(&rd, Dir::Forward));
        assert_eq!(v.start(), Some(*want));
    }
    assert!(!v.seek_rap(&rd, Dir::Forward));
    assert_eq!(v.start(), raps.last().copied());
    for want in raps[..raps.len() - 1].iter().rev().take(20) {
        assert!(v.seek_rap(&rd, Dir::Backward));
        assert_eq!(v.start(), Some(*want));
    }
    assert!(v.seek_newest(&rd));
    assert_eq!(v.start(), raps.last().copied());
    // Audio has no RAPs: newest means its newest frame.
    let mut a = Playhead::new(AUDIO);
    assert!(a.seek_newest(&rd));
    assert_eq!(a.frames(&rd).count(), 1);
    assert!(!a.seek_rap(&rd, Dir::Backward));
}

// spec: R9.5, R9.10

#[test]
fn follows_a_live_recording_across_refreshes_and_laps() {
    let dev = setup(16);
    let mut r = recorder(&dev);
    let mut g = Gen::new(3);
    for _ in 0..500 {
        g.step(&mut r);
    }
    r.commit().unwrap();
    let vol = Volume::open(&dev).unwrap();
    let mut rd = LogReader::open(&vol, 0).unwrap();
    let mut v = Playhead::new(VIDEO);
    let mut a = Playhead::new(AUDIO);
    assert!(v.seek_oldest(&rd));
    assert!(a.seek_oldest(&rd));
    let (mut got_v, mut got_a) = (Vec::new(), Vec::new());
    let mut rng = StdRng::seed_from_u64(33);
    for round in 0..200 {
        got_v.extend(v.frames(&rd).map(|p| p.frame));
        got_a.extend(a.frames(&rd).map(|p| p.frame));
        // Sometimes fall more than a lap behind.
        let n = if round % 50 == 49 { 4000 } else { rng.random_range(1..150) };
        for _ in 0..n {
            g.step(&mut r);
        }
        if rng.random_bool(0.7) {
            r.commit().unwrap();
        }
        rd.refresh().unwrap();
    }
    r.commit().unwrap();
    rd.refresh().unwrap();
    got_v.extend(v.frames(&rd).map(|p| p.frame));
    got_a.extend(a.frames(&rd).map(|p| p.frame));
    // Strictly increasing positions (no repeats), each frame genuinely
    // recorded, and the playhead caught up with the end of the recording.
    let cur = read_log(&vol, 0).unwrap().frames;
    for (got, s) in [(&got_v, VIDEO), (&got_a, AUDIO)] {
        assert!(got.windows(2).all(|w| w[0].pos() < w[1].pos()));
        assert!(got.iter().all(|f| f.track_id == s));
        let pts: Vec<i64> = got.iter().map(|f| f.pts).collect();
        assert!(pts.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(got.last(), track_frames(&cur, s).last());
        // Everything still live after the last lap was read, in order.
        let live = track_frames(&cur, s);
        let tail = &got[got.len() - live.len()..];
        assert_eq!(tail, &live[..]);
    }
}

// spec: R9.6

#[test]
fn ring_tail_starts_at_a_decodable_rap() {
    let dev = setup(12);
    let mut r = recorder(&dev);
    let mut g = Gen::new(4);
    for _ in 0..20_000 {
        g.step(&mut r);
    }
    r.commit().unwrap();
    let vol = Volume::open(&dev).unwrap();
    let rd = LogReader::open(&vol, 0).unwrap();
    let video = track_frames(&read_log(&vol, 0).unwrap().frames, VIDEO);
    let span = rd.index().spans[0];
    // The oldest time: its RAP (or its SEEK_P's KEY) may be gone.
    for t in [span.t_start, span.t_start + SEC / 2, span.t_start + 2 * SEC] {
        let mut v = Playhead::new(VIDEO);
        assert!(v.seek_time(&rd, None, t));
        let start = v.start().unwrap();
        let out = played(&mut v, &rd);
        assert_eq!(out, expected(&video, start), "t={t}");
        let first = &video[video.iter().position(|f| f.pos() == out[0].0).unwrap()];
        assert_eq!(first.ftype, FType::Key);
    }
}

// spec: R9.9, R8.1

#[test]
fn config_changes_and_clock_epochs() {
    let dev = setup(96);
    let mut r = recorder(&dev);
    r.set_track(0, VIDEO, info(TrackKind::Video, 640)).unwrap();
    let mut g = Gen::new(5);
    let mut step_back_at = 0;
    for i in 0..6000 {
        if i == 2000 {
            r.set_track(0, VIDEO, info(TrackKind::Video, 1280)).unwrap();
        }
        if i == 4000 {
            step_back_at = g.wall;
            g.wall -= 30 * SEC; // clock steps back: epoch 1 repeats 30 s of epoch 0
        }
        g.step(&mut r);
    }
    r.commit().unwrap();
    let vol = Volume::open(&dev).unwrap();
    let rd = LogReader::open(&vol, 0).unwrap();
    let mut v = Playhead::new(VIDEO);
    assert!(v.seek_oldest(&rd));
    let out: Vec<_> = v.frames(&rd).collect();
    let changed: Vec<_> = out.iter().filter(|p| p.config_changed).collect();
    assert_eq!(changed.len(), 1, "one KEY after the change");
    assert_eq!(changed[0].frame.ftype, FType::Key);
    assert_eq!(v.track_info().unwrap().width, 1280);
    assert_eq!(out.windows(2).filter(|w| w[0].frame.epoch != w[1].frame.epoch).count(), 1);
    // A time recorded twice: latest epoch by default, or the one asked for.
    let t = step_back_at - 10 * SEC;
    let mut v0 = Playhead::new(VIDEO);
    let mut v1 = Playhead::new(VIDEO);
    assert!(v0.seek_time(&rd, Some(0), t));
    assert!(v1.seek_time(&rd, None, t));
    let (f0, f1) = (v0.next(&rd).unwrap().frame, v1.next(&rd).unwrap().frame);
    assert_eq!((f0.epoch, f1.epoch), (0, 1));
    assert!(f0.pos() < f1.pos());
    assert!(f0.t_key <= t && f1.t_key <= t);
}
