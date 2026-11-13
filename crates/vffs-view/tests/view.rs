//! The by-time tree and its clips, against ground truth from `read_log`.

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use vffs::format::{FType, StreamInfo, StreamKind};
use vffs::sim::SimDev;
use vffs::{Frame, LogFrame, MkfsOptions, Recorder, Volume, WriterConfig, mkfs, read_log};
use vffs_view::{AudioSel, Error, FileKey, Node, View, ViewConfig, timefmt};

const SEG: u32 = 256 * 1024;
const SEC: i64 = 1_000_000_000;
const W: i64 = 20 * SEC; // window per file in these tests

fn setup(nsegs: u64) -> SimDev {
    let dev = SimDev::new((nsegs + 2) * SEG as u64);
    let opt = MkfsOptions {
        seg_size: SEG,
        logs: vec![("sub".into(), 1), ("main".into(), 3)],
        ..MkfsOptions::new([7; 16], 0)
    };
    mkfs(&dev, &opt).unwrap();
    dev
}

fn video_info() -> StreamInfo {
    StreamInfo {
        kind: StreamKind::Video,
        codec: *b"avc1",
        timebase_num: 1,
        timebase_den: 90_000,
        width: 640,
        height: 360,
        sample_rate: 0,
        channels: 0,
        extradata: vec![1, 0x42, 0, 0x1e, 0xff, 0xe0, 0],
    }
}

fn audio_info() -> StreamInfo {
    StreamInfo {
        kind: StreamKind::Audio,
        codec: *b"mp4a",
        timebase_num: 1,
        timebase_den: 48_000,
        width: 0,
        height: 0,
        sample_rate: 48_000,
        channels: 2,
        extradata: vec![0x11, 0x90],
    }
}

/// Video in log 1 (30 fps, KEY every 2–6 s, SEEK_P every second), AAC in log 0.
struct Gen {
    rng: StdRng,
    wall: i64,
    tick: i64,
    gop_left: u32,
    n_video: i64,
    n_audio: i64,
}

impl Gen {
    fn new(seed: u64, start: i64) -> Self {
        Gen { rng: StdRng::seed_from_u64(seed), wall: start, tick: 0, gop_left: 0, n_video: 0, n_audio: 0 }
    }

    /// Advance 1 ms of wall time.
    fn step(&mut self, r: &mut Recorder<&SimDev>) {
        self.tick += 1;
        self.wall += SEC / 1000;
        // Audio: 1024 samples at 48 kHz = 21.333 ms.
        if self.tick * 48 >= (self.n_audio + 1) * 1024 {
            let pts = self.n_audio * 1024;
            let d: Vec<u8> = (0..self.rng.random_range(150..300)).map(|i| (i as i64 + self.n_audio) as u8).collect();
            r.append(0, &Frame { stream_id: 1, ftype: FType::Other, pts, dts: pts, wall_ns: self.wall, data: &d })
                .unwrap();
            self.n_audio += 1;
        }
        // Video: 30 fps.
        if self.tick * 30 >= (self.n_video + 1) * 1000 {
            let n = self.n_video;
            let (ftype, len) = if self.gop_left == 0 {
                self.gop_left = self.rng.random_range(2..=6) * 30;
                (FType::Key, self.rng.random_range(20_000..60_000))
            } else if n % 30 == 0 {
                (FType::SeekP, 4000)
            } else {
                (FType::Other, self.rng.random_range(500..3000))
            };
            self.gop_left -= 1;
            let d: Vec<u8> = (0..len).map(|i| (i as i64 * 7 + n) as u8).collect();
            let pts = n * 3000;
            r.append(1, &Frame { stream_id: 0, ftype, pts, dts: pts, wall_ns: self.wall, data: &d }).unwrap();
            self.n_video += 1;
            if ftype == FType::Key {
                r.commit().unwrap();
            }
        }
    }

    fn run(&mut self, r: &mut Recorder<&SimDev>, ms: i64) {
        for _ in 0..ms {
            self.step(r);
        }
        r.commit().unwrap();
    }
}

fn recorder(dev: &SimDev) -> Recorder<&SimDev> {
    let mut r =
        Recorder::open(Volume::open(dev).unwrap(), WriterConfig { chunk: 64 * 1024, ..Default::default() }).unwrap();
    r.set_stream(1, 0, video_info()).unwrap();
    r.set_stream(0, 1, audio_info()).unwrap();
    r
}

fn cfg() -> ViewConfig {
    ViewConfig { file_secs: (W / SEC) as u32, ..Default::default() }
}

// ---- minimal MP4 parsing ---------------------------------------------------

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
}

fn boxes(b: &[u8]) -> Vec<(String, usize, usize)> {
    let mut v = Vec::new();
    let mut i = 0;
    while i + 8 <= b.len() {
        let n = u32_at(b, i) as usize;
        assert!(n >= 8 && i + n <= b.len(), "box at {i}: size {n}");
        v.push((String::from_utf8_lossy(&b[i + 4..i + 8]).into_owned(), i, n));
        i += n;
    }
    assert_eq!(i, b.len());
    v
}

/// Per fragment: per track id, (base_dts, sample sizes, durations), and the mdat payload.
#[allow(clippy::type_complexity)]
fn fragments(file: &[u8]) -> Vec<(Vec<(u32, u64, Vec<u32>, Vec<u32>)>, Vec<u8>)> {
    let top = boxes(file);
    let mut out = Vec::new();
    for w in top.windows(2) {
        if w[0].0 != "moof" {
            continue;
        }
        assert_eq!(w[1].0, "mdat");
        let moof = &file[w[0].1 + 8..w[0].1 + w[0].2];
        let mut runs = Vec::new();
        for (t, s, n) in boxes(moof) {
            if t != "traf" {
                continue;
            }
            let traf = &moof[s + 8..s + n];
            let (mut id, mut base, mut sizes, mut durs) = (0, 0, vec![], vec![]);
            for (t, s, n) in boxes(traf) {
                let b = &traf[s + 8..s + n];
                match t.as_str() {
                    "tfhd" => id = u32_at(b, 4),
                    "tfdt" => base = u64::from_be_bytes(b[4..12].try_into().unwrap()),
                    "trun" => {
                        let count = u32_at(b, 4) as usize;
                        for k in 0..count {
                            durs.push(u32_at(b, 12 + 16 * k));
                            sizes.push(u32_at(b, 16 + 16 * k));
                        }
                    }
                    _ => {}
                }
            }
            runs.push((id, base, sizes, durs));
        }
        out.push((runs, file[w[1].1 + 8..w[1].1 + w[1].2].to_vec()));
    }
    out
}

fn read_all(v: &View<&SimDev>, k: FileKey) -> Vec<u8> {
    let clip = v.clip(k).unwrap();
    let mut out = Vec::new();
    clip.write_to(v.logs(), &mut out).unwrap();
    assert_eq!(out.len() as u64, clip.size());
    out
}

/// Every file of a log: (name path, key).
fn all_files(v: &View<&SimDev>, log: &str) -> Vec<(String, FileKey)> {
    let mut out = Vec::new();
    let Some(ln) = v.resolve(log).unwrap() else { return out };
    for (d, dn) in v.list(ln).unwrap() {
        for (h, hn) in v.list(dn).unwrap() {
            for (f, fnode) in v.list(hn).unwrap() {
                let Node::File(k) = fnode else { panic!("{f}") };
                out.push((format!("/{log}/{d}/{h}/{f}"), k));
            }
        }
    }
    out
}

/// Check one file against the log: the right video frames, then audio.
fn check_file(v: &View<&SimDev>, k: FileKey, video: &[LogFrame], audio: &[LogFrame], ctx: &str) {
    let bytes = read_all(v, k);
    let top: Vec<String> = boxes(&bytes).into_iter().map(|b| b.0).collect();
    assert_eq!(&top[..3], ["ftyp", "moov", "sidx"], "{ctx}");
    let frags = fragments(&bytes);
    let clip = v.clip(k).unwrap();
    assert_eq!(frags.len(), clip.info.fragments, "{ctx}");

    // Expected video: the first frame in the window (from max(window start,
    // epoch start)), decoded from the nearest RAP at or before it in log order.
    let ep_start = video.iter().find(|f| f.epoch == k.epoch).unwrap().t_key;
    let t0 = k.t.max(ep_start);
    let t_to = k.t + W;
    let fi =
        video.iter().position(|f| f.epoch == k.epoch && f.t_key >= t0 && f.t_key < t_to).expect("frames in window");
    let ri = video[..=fi]
        .iter()
        .rposition(|f| f.ftype.is_rap())
        .unwrap_or_else(|| fi + video[fi..].iter().position(|f| f.ftype.is_rap()).unwrap());
    let mut want: Vec<&LogFrame> = Vec::new();
    if video[ri].ftype == FType::SeekP {
        want.push(video[..ri].iter().rev().find(|f| f.ftype == FType::Key).unwrap());
    }
    let first = video[fi].pos();
    want.extend(video[ri..].iter().take_while(|f| f.pos() < first || (f.epoch == k.epoch && f.t_key < t_to)));
    let origin_t = video[ri].t_key;
    let got_video: Vec<u8> = frags
        .iter()
        .flat_map(|(runs, mdat)| {
            let n: usize = runs.iter().find(|r| r.0 == 1).unwrap().2.iter().map(|&s| s as usize).sum();
            mdat[..n].to_vec()
        })
        .collect();
    let want_video: Vec<u8> = want.iter().flat_map(|f| f.data.iter().copied()).collect();
    assert_eq!(clip.info.video_frames, want.len(), "{ctx}");
    assert!(got_video == want_video, "{ctx}: video payload differs");

    // Audio: in log order, from the RAP's wall time to the window end, none dropped.
    let a_want: Vec<u8> = audio
        .iter()
        .filter(|f| f.epoch == k.epoch && f.t_key >= origin_t && f.t_key < t_to)
        .flat_map(|f| f.data.iter().copied())
        .collect();
    let got_audio: Vec<u8> = frags
        .iter()
        .flat_map(|(runs, mdat)| {
            let n: usize = runs.iter().find(|r| r.0 == 1).unwrap().2.iter().map(|&s| s as usize).sum();
            mdat[n..].to_vec()
        })
        .collect();
    assert_eq!(clip.info.audio_dropped, 0, "{ctx}");
    assert!(got_audio == a_want, "{ctx}: audio payload differs ({} vs {} bytes)", got_audio.len(), a_want.len());
    // A/V alignment at each fragment: audio starts within one frame of its wall time.
    for (runs, _) in &frags {
        let (Some(vr), Some(ar)) = (runs.iter().find(|r| r.0 == 1), runs.iter().find(|r| r.0 == 2)) else { continue };
        let v_s = vr.1 as f64 / 90_000.0;
        let a_s = ar.1 as f64 / 48_000.0;
        assert!(a_s + 0.03 >= v_s, "{ctx}: audio at {a_s} before its fragment's video at {v_s}");
    }
}

#[test]
fn tree_files_hold_the_right_frames() {
    let dev = setup(160);
    let mut r = recorder(&dev);
    let start = timefmt::parse_abs("2026-11-10T11:58:30Z").unwrap();
    let mut g = Gen::new(1, start);
    g.run(&mut r, 149_990); // 2.5 min, across an hour boundary
    let vol = Volume::open(&dev).unwrap();
    let v = View::new(&vol, cfg());
    let names: Vec<String> = v.list(Node::Root).unwrap().into_iter().map(|e| e.0).collect();
    assert_eq!(names, ["main", "sub"]);
    // Audio-only log: no video, no files.
    assert!(all_files(&v, "sub").is_empty());
    let files = all_files(&v, "main");
    let paths: Vec<&str> = files.iter().map(|f| f.0.as_str()).collect();
    assert_eq!(paths.first(), Some(&"/main/2026-11-10/11/11-58-20.mp4"));
    assert_eq!(paths.last(), Some(&"/main/2026-11-10/12/12-00-40.mp4"));
    assert_eq!(files.len(), 8, "{paths:?}");
    assert!(v.resolve("/main/2026-11-10/12/12-00-00.mp4").unwrap().is_some());
    assert!(v.resolve("/main/2026-11-10/12/12-00-01.mp4").unwrap().is_none());

    let video: Vec<LogFrame> = read_log(&vol, 1).unwrap().frames;
    let audio: Vec<LogFrame> = read_log(&vol, 0).unwrap().frames;
    for (p, k) in &files {
        check_file(&v, *k, &video, &audio, p);
    }

    // Random byte ranges equal the whole file.
    let mut rng = StdRng::seed_from_u64(9);
    for (p, k) in files.iter().take(3) {
        let whole = read_all(&v, *k);
        for _ in 0..200 {
            let off = rng.random_range(0..whole.len());
            let len = rng.random_range(1..300_000);
            let mut buf = vec![0u8; len];
            let n = v.read(*k, off as u64, &mut buf).unwrap();
            assert_eq!(n, len.min(whole.len() - off), "{p}");
            assert!(buf[..n] == whole[off..off + n], "{p} @{off}+{len}");
        }
        let mut buf = [0u8; 16];
        assert_eq!(v.read(*k, whole.len() as u64, &mut buf).unwrap(), 0);
    }

    // sidx references match the fragments that follow it.
    let whole = read_all(&v, files[2].1);
    let top = boxes(&whole);
    let sidx = &whole[top[2].1..top[2].1 + top[2].2];
    let n = u16::from_be_bytes(sidx[38..40].try_into().unwrap()) as usize;
    let frag_sizes: Vec<usize> = top[3..].chunks(2).map(|c| c[0].2 + c[1].2).collect();
    let refs: Vec<usize> = (0..n).map(|i| (u32_at(sidx, 40 + 12 * i) & 0x7FFF_FFFF) as usize).collect();
    assert_eq!(refs, frag_sizes);
}

#[test]
fn audio_can_be_left_out() {
    let dev = setup(80);
    let mut r = recorder(&dev);
    let mut g = Gen::new(2, 1_800_000_000 * SEC);
    g.run(&mut r, 45_000);
    let vol = Volume::open(&dev).unwrap();
    let v = View::new(&vol, ViewConfig { audio: AudioSel::Off, ..cfg() });
    let (_, k) = all_files(&v, "main")[1];
    let clip = v.clip(k).unwrap();
    assert_eq!(clip.info.audio_frames, 0);
    let frags = fragments(&read_all(&v, k));
    assert!(frags.iter().all(|(runs, _)| runs.len() == 1));
}

#[test]
fn clock_epochs_get_suffixes() {
    let dev = setup(200);
    let mut r = recorder(&dev);
    let start = timefmt::parse_abs("2026-11-10T08:00:00Z").unwrap();
    let mut g = Gen::new(3, start);
    g.run(&mut r, 50_000);
    g.wall -= 40 * SEC; // clock steps back from 08:00:50 to 08:00:10
    g.run(&mut r, 29_990); // epoch 1: 08:00:10 .. 08:00:40
    let vol = Volume::open(&dev).unwrap();
    let v = View::new(&vol, cfg());
    let names: Vec<String> = all_files(&v, "main").into_iter().map(|f| f.0).collect();
    let hour = "/main/2026-11-10/08/";
    let want: Vec<String> = ["08-00-00-e0.mp4", "08-00-00.mp4", "08-00-20-e0.mp4", "08-00-20.mp4", "08-00-40.mp4"]
        .iter()
        .map(|n| format!("{hour}{n}"))
        .collect();
    assert_eq!(names, want);
    let video: Vec<LogFrame> = read_log(&vol, 1).unwrap().frames;
    let audio: Vec<LogFrame> = read_log(&vol, 0).unwrap().frames;
    for (p, k) in all_files(&v, "main") {
        check_file(&v, k, &video, &audio, &p);
    }
}

#[test]
fn live_refresh_and_ring_tail() {
    let dev = setup(40); // main: ~29 segments ≈ 2 min of retention
    let mut r = recorder(&dev);
    let mut g = Gen::new(4, 1_900_000_000 * SEC - 5 * SEC);
    g.run(&mut r, 30_000);
    let vol = Volume::open(&dev).unwrap();
    let mut v = View::new(&vol, cfg());
    let files = all_files(&v, "main");
    let (_, newest) = *files.last().unwrap();
    let (_, oldest) = files[0];
    let c0 = v.clip(newest).unwrap();
    assert!(c0.info.open_ended);
    let old_clip = v.clip(oldest).unwrap();
    assert!(!old_clip.info.open_ended);

    // More recording: the open-ended file grows after a refresh.
    g.run(&mut r, 10_000);
    assert!(v.refresh().unwrap(), "refresh sees new data");
    let c1 = v.clip(newest).unwrap();
    assert!(c1.info.video_frames > c0.info.video_frames, "{} vs {}", c1.info.video_frames, c0.info.video_frames);
    let video: Vec<LogFrame> = read_log(&vol, 1).unwrap().frames;
    let audio: Vec<LogFrame> = read_log(&vol, 0).unwrap().frames;
    check_file(&v, newest, &video, &audio, "grown");

    // Record past a full lap: the oldest file's data is reclaimed. A stale
    // layout must fail rather than return newer data.
    g.run(&mut r, 200_000);
    let mut buf = vec![0u8; old_clip.size() as usize];
    assert!(matches!(old_clip.read_at(v.logs(), 0, &mut buf), Err(Error::Gone)));
    v.refresh().unwrap();
    let after = all_files(&v, "main");
    assert!(after.iter().all(|(_, k)| k.t > oldest.t));
    let video: Vec<LogFrame> = read_log(&vol, 1).unwrap().frames;
    let audio: Vec<LogFrame> = read_log(&vol, 0).unwrap().frames;
    // The oldest listed file may start inside the ring tail; all others are complete.
    for (p, k) in &after[1..] {
        check_file(&v, *k, &video, &audio, p);
    }
}

#[test]
fn recording_gaps_have_no_files() {
    let dev = setup(200);
    let mut r = recorder(&dev);
    let start = timefmt::parse_abs("2026-11-10T09:00:00Z").unwrap();
    let mut g = Gen::new(6, start);
    g.run(&mut r, 45_000);
    // Off for 2 hours, same clock: the recorder resumes (a new GOP) in the
    // same epoch, possibly in the same segment.
    g.wall += 2 * 3600 * SEC;
    g.gop_left = 0;
    g.run(&mut r, 45_000);
    let vol = Volume::open(&dev).unwrap();
    let v = View::new(&vol, cfg());
    let files = all_files(&v, "main");
    let hours: Vec<&str> = files.iter().map(|f| &f.0[17..20]).collect();
    assert!(!hours.contains(&"10/"), "no files in the gap hour: {:?}", files.iter().map(|f| &f.0).collect::<Vec<_>>());
    let video: Vec<LogFrame> = read_log(&vol, 1).unwrap().frames;
    let audio: Vec<LogFrame> = read_log(&vol, 0).unwrap().frames;
    let resume = start + 45 * SEC + 2 * 3600 * SEC;
    let mut built = 0;
    for (p, k) in &files {
        match v.clip(*k) {
            Ok(c) => {
                check_file(&v, *k, &video, &audio, p);
                // Nothing from before the gap in a window after it.
                if k.t >= resume - W {
                    assert!(c.info.t_start >= resume, "{p}: starts at {}", timefmt::format(c.info.t_start));
                }
                built += 1;
            }
            Err(e) => panic!("{p}: {e}"),
        }
    }
    assert!(built >= 6, "{built}");
}

#[test]
fn long_segments_without_raps_in_every_window() {
    // Low bitrate and 50 s GOPs without SEEK_P: segments last longer than a
    // window, and some windows hold frames but no RAP.
    let dev = setup(40);
    let mut r = recorder(&dev);
    let start = timefmt::parse_abs("2026-11-10T07:00:00Z").unwrap();
    for n in 0..30 * 130i64 {
        let ftype = if n % (30 * 50) == 0 { FType::Key } else { FType::Other };
        let d = [n as u8; 80];
        let wall = start + n * SEC / 30;
        r.append(1, &Frame { stream_id: 0, ftype, pts: n * 3000, dts: n * 3000, wall_ns: wall, data: &d }).unwrap();
    }
    r.commit().unwrap();
    let vol = Volume::open(&dev).unwrap();
    let v = View::new(&vol, ViewConfig { audio: AudioSel::Off, ..cfg() });
    let rd = v.logs().get(1).unwrap();
    assert!(rd.index().entries.iter().any(|e| e.t_last - e.t_first > W), "a segment longer than a window");
    let names: Vec<String> = all_files(&v, "main").into_iter().map(|f| f.0[20..].to_string()).collect();
    let want: Vec<String> = (0..7).map(|k| format!("07-0{}-{:02}.mp4", k * 20 / 60, k * 20 % 60)).collect();
    assert_eq!(names, want);
    let video: Vec<LogFrame> = read_log(&vol, 1).unwrap().frames;
    for (p, k) in all_files(&v, "main") {
        check_file(&v, k, &video, &[], &p);
    }
}
