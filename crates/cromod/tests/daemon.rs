//! The daemon end to end over its socket, on a simulated device.

use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use cromo::format::{FType, TrackInfo, TrackKind};
use cromo::sim::{CrashOpts, Faults, SimDev};
use cromo::{BlockDev, LogFrame, MkfsOptions, Volume, WriterConfig, mkfs, read_log};
use cromod::client::Object;
use cromod::proto::{self, ErrCode, Msg, ObjectHdr, encode_object};
use cromod::{Client, ClientError, Config, Conn, Listener, Options, Running, Track};
use rand::SeedableRng;
use rand::rngs::StdRng;

const SEG: u32 = 64 * 1024;
const UUID: [u8; 16] = [0x5A; 16];
/// Logs of the default layout.
const SUB: u16 = 0;
const MAIN: u16 = 1;
const AUDIO: u16 = 2;
const T0: i64 = 1_700_000_000_000_000_000;
const MS: i64 = 1_000_000;

fn sock_path() -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    std::env::temp_dir().join(format!("cd{}-{}.sock", std::process::id(), N.fetch_add(1, Ordering::Relaxed)))
}

fn new_dev() -> Arc<SimDev> {
    let d = Arc::new(SimDev::new(200 * SEG as u64));
    mkfs(&d, &MkfsOptions { seg_size: SEG, ..MkfsOptions::new(UUID, 1) }).unwrap();
    d
}

fn me() -> u32 {
    nix::unistd::getuid().as_raw()
}

fn track(name: &str, log: u16, id: u8, uid: u32) -> Track {
    Track { name: name.into(), log, id, uids: vec![uid], gids: vec![] }
}

/// hd → main:0, sd → sub:0, cvmeta → sub:1, audio → audio:0; `locked` belongs to someone else.
fn tracks() -> Vec<Track> {
    vec![
        track("hd", MAIN, 0, me()),
        track("sd", SUB, 0, me()),
        track("cvmeta", SUB, 1, me()),
        track("audio", AUDIO, 0, me()),
        track("locked", MAIN, 1, me() + 1),
    ]
}

fn opts() -> Options {
    Options {
        commit: Duration::from_millis(20),
        writer: WriterConfig { chunk: 4096, ..WriterConfig::default() },
        ..Options::default()
    }
}

fn start<D: BlockDev + 'static>(dev: D, o: Options) -> (Running<D>, PathBuf) {
    let path = sock_path();
    let l = Listener::bind(&path, 0o600).unwrap();
    (cromod::start(Volume::open(dev).unwrap(), tracks(), o, l).unwrap(), path)
}

fn info(kind: TrackKind, tag: u8) -> TrackInfo {
    TrackInfo {
        kind,
        codec: *b"avc1",
        timebase_num: 1,
        timebase_den: 90_000,
        width: 640,
        height: 360,
        sample_rate: 0,
        channels: 0,
        extradata: vec![tag; 12],
    }
}

/// Frame `i` of a track: distinct, checkable content.
fn payload(tag: u8, i: u32, len: usize) -> Vec<u8> {
    let mut v = vec![tag; len.max(8)];
    v[..4].copy_from_slice(&i.to_le_bytes());
    v
}

fn obj(i: u32, wall: i64, data: &[u8]) -> Object<'_> {
    Object {
        ftype: if i % 10 == 0 { FType::Key } else { FType::Other },
        pts: i as i64 * 3000,
        dts: i as i64 * 3000 - 1,
        wall_ns: wall,
        discont: false,
        data,
    }
}

fn frames(d: &Arc<SimDev>, log: u16, track: u8) -> Vec<LogFrame> {
    let v = Volume::open(d.clone()).unwrap();
    read_log(&v, log).unwrap().frames.into_iter().filter(|f| f.track_id == track).collect()
}

fn refused(r: Result<u32, ClientError>) -> Option<ErrCode> {
    match r {
        Err(ClientError::Refused { code, .. }) => code,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

// spec: R11.4, R11.5, R11.6, R11.8, R11.13

#[test]
fn frames_from_several_publishers_are_stored_exactly() {
    let d = new_dev();
    let (run, path) = start(d.clone(), opts());

    // An encoder with two video tracks, an audio daemon, and a CV process
    // that shares the sub log with the encoder.
    let mut enc = Client::connect(&path).unwrap();
    let mut aud = Client::connect(&path).unwrap();
    let mut cv = Client::connect(&path).unwrap();
    assert_eq!(enc.max_inline(), opts().max_inline);
    let hd = enc.publish("hd", &info(TrackKind::Video, 1)).unwrap();
    let sd = enc.publish("sd", &info(TrackKind::Video, 2)).unwrap();
    let au = aud.publish("audio", &info(TrackKind::Audio, 3)).unwrap();
    let meta = cv.publish("cvmeta", &info(TrackKind::Meta, 4)).unwrap();

    let n = 120u32;
    let big = opts().max_inline as usize + 5000;
    for i in 0..n {
        let wall = T0 + i as i64 * 33 * MS;
        // HD keyframes are too large for a message: they travel in a file descriptor.
        let len = if i % 10 == 0 { big } else { 900 };
        enc.object(hd, &obj(i, wall, &payload(1, i, len))).unwrap();
        enc.object(sd, &obj(i, wall, &payload(2, i, 300))).unwrap();
        aud.object(au, &obj(i, wall + MS, &payload(3, i, 60))).unwrap();
        cv.object(meta, &obj(i, wall + 2 * MS, &payload(4, i, 40))).unwrap();
    }
    enc.done(hd).unwrap();
    enc.done(sd).unwrap();
    aud.done(au).unwrap();
    cv.done(meta).unwrap();
    // A reply after the last message: everything before it has been taken.
    for c in [&mut enc, &mut aud, &mut cv] {
        c.sync().unwrap();
        assert!(c.errors.is_empty(), "{:?}", c.errors);
    }
    let stats = run.stats();
    run.stop().unwrap();
    assert_eq!(stats.objects, 4 * n as u64);

    for (log, id, tag, len, dw) in
        [(MAIN, 0, 1u8, 900, 0), (SUB, 0, 2, 300, 0), (AUDIO, 0, 3, 60, MS), (SUB, 1, 4, 40, 2 * MS)]
    {
        let got = frames(&d, log, id);
        assert_eq!(got.len(), n as usize, "log {log} track {id}");
        for (i, f) in got.iter().enumerate() {
            let i = i as u32;
            let len = if tag == 1 && i % 10 == 0 { big } else { len };
            assert_eq!(f.data, payload(tag, i, len), "log {log} track {id} frame {i}");
            assert_eq!((f.pts, f.dts), (i as i64 * 3000, i as i64 * 3000 - 1));
            assert_eq!(f.t_key, T0 + i as i64 * 33 * MS + dw);
            assert_eq!(f.ftype, if i % 10 == 0 { FType::Key } else { FType::Other });
        }
    }
    // The two tracks that share the sub log are merged in capture-time order.
    let v = Volume::open(d.clone()).unwrap();
    let sub = read_log(&v, SUB).unwrap().frames;
    assert!(sub.windows(2).all(|w| w[0].t_key <= w[1].t_key));
    // The track descriptions arrived.
    let rec = cromo::Recorder::open(v, WriterConfig::default()).unwrap();
    assert_eq!(rec.tracks(SUB)[1].as_ref().unwrap().extradata, vec![4; 12]);
    assert_eq!(rec.tracks(MAIN)[0].as_ref().unwrap().kind, TrackKind::Video);
}

// spec: R11.3, R11.5

#[test]
fn publish_is_refused_for_unknown_denied_and_busy_tracks() {
    let d = new_dev();
    let before = d.stats();
    let (run, path) = start(d.clone(), opts());
    let mut a = Client::connect(&path).unwrap();
    let mut b = Client::connect(&path).unwrap();
    let i = info(TrackKind::Video, 1);

    assert_eq!(refused(a.publish("nosuch", &i)), Some(ErrCode::Unknown));
    // `locked` lists another uid as its only writer.
    assert_eq!(refused(a.publish("locked", &i)), Some(ErrCode::Denied));
    // An object on a handle that was never opened is not stored.
    a.object(4, &obj(0, T0, b"intruder")).unwrap();
    a.sync().unwrap();
    assert_eq!(a.errors.len(), 1);
    assert_eq!(a.errors[0].code, Some(ErrCode::BadHandle));
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(d.stats().writes, before.writes, "nothing is written for refused publishers");

    // One writer per track; the track is free again when its writer is done.
    let h = a.publish("hd", &i).unwrap();
    assert_eq!(refused(b.publish("hd", &i)), Some(ErrCode::Busy));
    a.done(h).unwrap();
    a.sync().unwrap();
    let h2 = b.publish("hd", &i).unwrap();
    assert_eq!(h2, h);
    // A handle is the connection's own: `a` can no longer use it.
    a.object(h, &obj(0, T0, b"stale handle")).unwrap();
    a.sync().unwrap();
    assert_eq!(a.errors.last().unwrap().code, Some(ErrCode::BadHandle));
    b.object(h2, &obj(0, T0, b"the only frame")).unwrap();
    b.sync().unwrap();
    run.stop().unwrap();
    let got = frames(&d, MAIN, 0);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].data, b"the only frame");
}

// spec: R11.2

#[test]
fn a_connection_must_say_hello_with_a_known_version() {
    let (run, path) = start(new_dev(), opts());
    let mut buf = Vec::new();
    for first in [Msg::Hello { version: 99 }, Msg::Sync] {
        let c = Conn::connect(&path).unwrap();
        c.send(&first.encode().unwrap(), None, true).unwrap();
        c.recv(&mut buf, 4096).unwrap().unwrap();
        let Msg::Err { code, .. } = Msg::decode(&buf).unwrap() else { panic!("expected ERR") };
        assert_eq!(code, ErrCode::Version as u16);
        // The daemon then closes the connection.
        assert!(c.recv(&mut buf, 4096).unwrap().is_none());
    }
    run.stop().unwrap();
}

// spec: R11.10

#[test]
fn a_publisher_that_dies_closes_only_its_own_tracks() {
    let d = new_dev();
    let (run, path) = start(d.clone(), opts());
    let mut good = Client::connect(&path).unwrap();
    let sd = good.publish("sd", &info(TrackKind::Video, 2)).unwrap();

    // The doomed publisher speaks the protocol by hand so it can die mid-message.
    let doomed = Conn::connect(&path).unwrap();
    let mut buf = Vec::new();
    let say = |m: Vec<u8>| doomed.send(&m, None, true).unwrap();
    say(Msg::Hello { version: proto::VERSION }.encode().unwrap());
    doomed.recv(&mut buf, 4096).unwrap().unwrap();
    say(Msg::Publish { name: "hd".into(), info: info(TrackKind::Video, 1) }.encode().unwrap());
    doomed.recv(&mut buf, 4096).unwrap().unwrap();
    let Msg::Ok { a: hd, .. } = Msg::decode(&buf).unwrap() else { panic!("expected OK") };

    let hdr = |i: u32, len: usize, flags: u8| ObjectHdr {
        handle: hd,
        ftype: FType::Key,
        flags,
        pts: i as i64,
        dts: i as i64,
        wall_ns: T0 + i as i64 * MS,
        length: len as u32,
    };
    let n = 40u32;
    for i in 0..n {
        good.object(sd, &obj(i, T0 + i as i64 * MS, &payload(2, i, 200))).unwrap();
        say(encode_object(&hdr(i, 500, 0), &payload(1, i, 500)));
    }
    // A frame in a file descriptor is in flight when it dies...
    let big = payload(1, n, 100_000);
    let path_f = std::env::temp_dir().join(format!("cd{}-inflight", std::process::id()));
    let f = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path_f).unwrap();
    std::fs::remove_file(&path_f).unwrap();
    f.write_all_at(&big, 0).unwrap();
    doomed
        .send(&encode_object(&hdr(n, big.len(), proto::oflags::FD), &0u64.to_le_bytes()), Some(f.as_fd()), true)
        .unwrap();
    // ...and its last message is cut short.
    let whole = encode_object(&hdr(n + 1, 500, 0), &payload(1, n + 1, 500));
    let _ = doomed.send(&whole[..whole.len() / 2], None, true);
    drop(doomed);
    drop(f);

    // The other publisher carries on, and the dead one's track can be taken over.
    for i in n..2 * n {
        good.object(sd, &obj(i, T0 + i as i64 * MS, &payload(2, i, 200))).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let hd2 = loop {
        match good.publish("hd", &info(TrackKind::Video, 1)) {
            Ok(h) => break h,
            Err(ClientError::Refused { code: Some(ErrCode::Busy), .. }) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5))
            }
            Err(e) => panic!("{e}"),
        }
    };
    good.object(hd2, &obj(0, T0 + 3 * n as i64 * MS, b"new writer")).unwrap();
    good.sync().unwrap();
    assert!(good.errors.is_empty(), "{:?}", good.errors);
    run.stop().unwrap();

    let sub = frames(&d, SUB, 0);
    assert_eq!(sub.len(), 2 * n as usize, "the surviving track has every frame");
    assert!(sub.iter().enumerate().all(|(i, f)| f.data == payload(2, i as u32, 200)));
    // Every complete message of the dead publisher is stored; the cut one is not.
    let main = frames(&d, MAIN, 0);
    assert_eq!(main.len(), n as usize + 2);
    assert!(main[..n as usize].iter().enumerate().all(|(i, f)| f.data == payload(1, i as u32, 500)));
    assert_eq!(main[n as usize].data, big);
    assert_eq!(main[n as usize + 1].data, b"new writer");
}

/// A device whose writes take a while.
struct SlowDev(Arc<SimDev>, Duration);

impl BlockDev for SlowDev {
    fn size(&self) -> u64 {
        self.0.size()
    }
    fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        self.0.read_at(buf, off)
    }
    fn write_at(&self, buf: &[u8], off: u64) -> io::Result<()> {
        std::thread::sleep(self.1);
        self.0.write_at(buf, off)
    }
    fn flush(&self) -> io::Result<()> {
        self.0.flush()
    }
}

// spec: R11.9

#[test]
fn a_slow_device_blocks_publishers_and_loses_nothing() {
    let d = new_dev();
    let o = Options { queue: 4, ..opts() };
    let (run, path) = start(SlowDev(d.clone(), Duration::from_millis(2)), o);
    let n = 400u32;
    let publishers: Vec<_> = [("hd", 1u8), ("sd", 2), ("audio", 3)]
        .into_iter()
        .map(|(name, tag)| {
            let path = path.clone();
            std::thread::spawn(move || {
                let mut c = Client::connect(&path).unwrap();
                let h = c.publish(name, &info(TrackKind::Video, tag)).unwrap();
                for i in 0..n {
                    c.object(h, &obj(i, T0 + i as i64 * MS, &payload(tag, i, 3000))).unwrap();
                }
                c.done(h).unwrap();
                c.sync().unwrap();
                assert!(c.errors.is_empty(), "{:?}", c.errors);
            })
        })
        .collect();
    for p in publishers {
        p.join().unwrap();
    }
    let stats = run.stats();
    run.stop().unwrap();
    assert!(stats.blocked_ns > 0, "the queue of 4 frames never filled: {stats:?}");
    assert_eq!((stats.objects, stats.appended), (3 * n as u64, 3 * n as u64));
    // 1.2 MB per log is more than a log of this volume holds: check the
    // newest frames are all there, in order.
    for (log, tag) in [(MAIN, 1u8), (SUB, 2), (AUDIO, 3)] {
        let got = frames(&d, log, 0);
        assert!(!got.is_empty());
        let first = n - got.len() as u32;
        for (k, f) in got.iter().enumerate() {
            assert_eq!(f.data, payload(tag, first + k as u32, 3000), "log {log} frame {k}");
        }
    }
}

// spec: R11.7

#[test]
fn frames_reported_durable_survive_a_power_cut() {
    for seed in 0..6u64 {
        let d = new_dev();
        // A long commit interval would let SYNC wait; lagging commits are on
        // (the default), so only SYNC makes the audio-rate track durable.
        let (run, path) = start(d.clone(), Options { commit: Duration::from_millis(15), ..opts() });
        let mut c = Client::connect(&path).unwrap();
        let hd = c.publish("hd", &info(TrackKind::Video, 1)).unwrap();
        let au = c.publish("audio", &info(TrackKind::Audio, 3)).unwrap();
        let n = 30 + seed as u32 * 7;
        for i in 0..n {
            c.object(hd, &obj(i, T0 + i as i64 * MS, &payload(1, i, 700))).unwrap();
            c.object(au, &obj(i, T0 + i as i64 * MS, &payload(3, i, 50))).unwrap();
        }
        let durable = c.sync().unwrap();
        // Power is cut right after the reply; more frames were in flight.
        for i in n..n + 20 {
            c.object(hd, &obj(i, T0 + i as i64 * MS, &payload(1, i, 700))).unwrap();
        }
        let cut = Arc::new(d.crash(&mut StdRng::seed_from_u64(seed), CrashOpts { p_keep: 0.0, p_tear: 0.5 }));
        assert_eq!(durable.len(), 2);
        for dur in durable {
            let (log, tag, len) = if dur.handle == hd { (MAIN, 1u8, 700) } else { (AUDIO, 3, 50) };
            assert_eq!(dur.objects, n as u64, "everything sent before SYNC is reported");
            assert_eq!(dur.pts, (n as i64 - 1) * 3000);
            let got = frames(&cut, log, 0);
            assert!(got.len() >= n as usize, "seed {seed} log {log}: {} of {n} frames survived", got.len());
            assert!(got.iter().enumerate().all(|(i, f)| f.data == payload(tag, i as u32, len)));
        }
        run.stop().unwrap();
    }
}

// spec: R11.8

#[test]
fn tracks_sharing_a_log_are_merged_by_capture_time() {
    let d = new_dev();
    let (run, path) = start(d.clone(), opts());
    let mut a = Client::connect(&path).unwrap();
    let mut b = Client::connect(&path).unwrap();
    let sd = a.publish("sd", &info(TrackKind::Video, 2)).unwrap();
    let meta = b.publish("cvmeta", &info(TrackKind::Meta, 4)).unwrap();
    // The CV process is a second behind: all of the video arrives first.
    let n = 50u32;
    for i in 0..n {
        a.object(sd, &obj(i, T0 + i as i64 * 20 * MS, &payload(2, i, 100))).unwrap();
    }
    a.sync().unwrap();
    for i in 0..n {
        b.object(meta, &obj(i, T0 + i as i64 * 20 * MS + 10 * MS, &payload(4, i, 30))).unwrap();
    }
    a.done(sd).unwrap();
    b.done(meta).unwrap();
    a.sync().unwrap();
    b.sync().unwrap();
    run.stop().unwrap();
    let v = Volume::open(d.clone()).unwrap();
    let all = read_log(&v, SUB).unwrap().frames;
    assert_eq!(all.len(), 2 * n as usize);
    // Strictly alternating: video i, then its metadata.
    for (k, f) in all.iter().enumerate() {
        assert_eq!(f.track_id, (k % 2) as u8, "frame {k}");
        assert_eq!(f.t_key, T0 + (k as i64 / 2) * 20 * MS + (k as i64 % 2) * 10 * MS);
    }
}

// spec: R11.8

#[test]
fn a_silent_track_holds_the_others_back_only_for_the_reorder_window() {
    let d = new_dev();
    let o = Options { reorder: Duration::from_millis(150), ..opts() };
    let (run, path) = start(d.clone(), o);
    let mut a = Client::connect(&path).unwrap();
    let mut b = Client::connect(&path).unwrap();
    let sd = a.publish("sd", &info(TrackKind::Video, 2)).unwrap();
    let _meta = b.publish("cvmeta", &info(TrackKind::Meta, 4)).unwrap();
    for i in 0..10 {
        a.object(sd, &obj(i, T0 + i as i64 * MS, &payload(2, i, 100))).unwrap();
    }
    // The metadata track is open and silent: the video waits for it...
    assert_eq!(a.sync().unwrap()[0].objects, 0);
    // ...but not for long.
    let deadline = Instant::now() + Duration::from_secs(5);
    while a.sync().unwrap()[0].objects < 10 {
        assert!(Instant::now() < deadline, "frames were never released");
    }
    run.stop().unwrap();
    assert_eq!(frames(&d, SUB, 0).len(), 10);
}

// spec: R11.6

#[test]
fn arrival_time_is_stamped_and_a_declared_discontinuity_is_recorded() {
    let d = new_dev();
    let (run, path) = start(d.clone(), opts());
    let mut c = Client::connect(&path).unwrap();
    let h = c.publish("hd", &info(TrackKind::Video, 1)).unwrap();
    let before = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as i64;
    c.object(h, &obj(0, 0, b"no capture time")).unwrap();
    c.object(h, &Object { discont: true, ..obj(1, 0, b"after a clock step") }).unwrap();
    c.sync().unwrap();
    run.stop().unwrap();
    let after = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as i64;
    let got = frames(&d, MAIN, 0);
    assert_eq!(got.len(), 2);
    assert!(got.iter().all(|f| (before..=after).contains(&f.t_key)));
    assert_eq!([got[0].clock_discont, got[1].clock_discont], [false, true]);
}

// spec: R11.11, R10.5

#[test]
fn a_read_only_volume_fails_every_track() {
    let d = new_dev();
    let (run, path) = start(d.clone(), opts());
    let mut a = Client::connect(&path).unwrap();
    let mut b = Client::connect(&path).unwrap();
    let hd = a.publish("hd", &info(TrackKind::Video, 1)).unwrap();
    let sd = b.publish("sd", &info(TrackKind::Video, 2)).unwrap();
    b.sync().unwrap();
    // The card reaches its end of life.
    d.set_faults(Faults { write_protect_after: Some(0), ..Faults::default() });
    for i in 0..30 {
        a.object(hd, &obj(i, T0 + i as i64 * MS, &payload(1, i, 2000))).unwrap();
    }
    // SYNC is answered with an error; both publishers are told, though only one wrote.
    assert!(matches!(a.sync(), Err(ClientError::Refused { .. })) || !a.errors.is_empty());
    let deadline = Instant::now() + Duration::from_secs(5);
    while !run.is_read_only() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = b.sync();
    assert_eq!(a.errors.iter().map(|e| (e.code, e.handle)).collect::<Vec<_>>(), [(Some(ErrCode::ReadOnly), hd)]);
    assert_eq!(b.errors.iter().map(|e| (e.code, e.handle)).collect::<Vec<_>>(), [(Some(ErrCode::ReadOnly), sd)]);
    // New tracks are refused.
    let mut c = Client::connect(&path).unwrap();
    assert_eq!(refused(c.publish("audio", &info(TrackKind::Audio, 3))), Some(ErrCode::ReadOnly));
    run.stop().unwrap();
}

const CONFIG: &str = r#"
vol_uuid = "5a5a5a5a-5a5a-5a5a-5a5a-5a5a5a5a5a5a"
members  = ["/dev/disk/by-id/mmc-MTSD256AKC7MS_0x1a2b3c4d"]
commit_ms = 20

[tracks]
hd     = { log = "main",  id = 0, writers = ["WHO"] }
sd     = { log = "sub",   id = 0, writers = ["WHO"] }
audio  = { log = "audio", id = 0, writers = ["WHO"] }
cvmeta = { log = "sub",   id = 1, writers = ["WHO", "0"] }
"#;

fn config() -> Config {
    Config::parse(&CONFIG.replace("WHO", &me().to_string())).unwrap()
}

// spec: R11.1

#[test]
fn the_configuration_names_tracks_logs_and_writers() {
    let d = new_dev();
    let cfg = config();
    let v = Volume::open(d.clone()).unwrap();
    let t = cfg.resolve(v.superblock()).unwrap();
    assert_eq!(
        t.iter().map(|t| (t.name.as_str(), t.log, t.id)).collect::<Vec<_>>(),
        [("audio", AUDIO, 0), ("cvmeta", SUB, 1), ("hd", MAIN, 0), ("sd", SUB, 0)]
    );
    assert!(t[1].allows(0, 77) && t[1].allows(me(), 77) && !t[0].allows(me() + 1, 77));

    let bad = |from: &str, to: &str| {
        Config::parse(&CONFIG.replace("WHO", "0").replace(from, to)).and_then(|c| c.resolve(v.superblock()))
    };
    assert!(bad("\"main\"", "\"nosuchlog\"").is_err());
    assert!(bad("id = 1", "id = 0").is_err(), "two tracks in one slot");
    assert!(bad("\"0\"]", "\"no-such-user-or-group\"]").is_err());
    assert!(bad("commit_ms", "comit_ms").is_err(), "unknown keys are errors");

    // Served from the configuration, a publisher's frames are stored.
    let path = sock_path();
    let run = cromod::serve(&cfg, d.clone(), Listener::bind(&path, 0o600).unwrap(), opts()).unwrap();
    let mut c = Client::connect(&path).unwrap();
    let h = c.publish("hd", &info(TrackKind::Video, 1)).unwrap();
    c.object(h, &obj(0, T0, b"configured")).unwrap();
    c.sync().unwrap();
    run.stop().unwrap();
    assert_eq!(frames(&d, MAIN, 0)[0].data, b"configured");
}

// spec: R11.12

#[test]
fn another_volume_is_refused_and_not_written() {
    // The slot holds a card formatted as some other volume.
    let d = Arc::new(SimDev::new(200 * SEG as u64));
    mkfs(&d, &MkfsOptions { seg_size: SEG, ..MkfsOptions::new([0x11; 16], 1) }).unwrap();
    let before = d.stats();
    let path = sock_path();
    let e = cromod::serve(&config(), d.clone(), Listener::bind(&path, 0o600).unwrap(), opts()).err().unwrap();
    assert!(e.to_string().contains("wrong card"), "{e}");
    // An unformatted card is refused too: the daemon never formats.
    let blank = Arc::new(SimDev::new(200 * SEG as u64));
    assert!(cromod::serve(&config(), blank.clone(), Listener::bind(&path, 0o600).unwrap(), opts()).is_err());
    assert_eq!(d.stats(), before);
    assert_eq!(blank.stats().writes, 0);
}

// spec: R6.7

#[test]
fn a_power_fail_signal_stores_what_was_received_and_halts() {
    let d = new_dev();
    let (run, path) = start(d.clone(), Options { commit: Duration::from_secs(30), ..opts() });
    let mut c = Client::connect(&path).unwrap();
    let h = c.publish("sd", &info(TrackKind::Video, 2)).unwrap();
    let _silent = c.publish("cvmeta", &info(TrackKind::Meta, 4)).unwrap();
    for i in 0..20 {
        c.object(h, &obj(i, T0 + i as i64 * MS, &payload(2, i, 400))).unwrap();
    }
    // Let the daemon take the frames; the commit interval is far away, and
    // the frames wait for the silent track.
    let deadline = Instant::now() + Duration::from_secs(5);
    while run.stats().objects < 20 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    run.power_fail();
    let deadline = Instant::now() + Duration::from_secs(5);
    let cut = loop {
        let cut = Arc::new(d.crash(&mut StdRng::seed_from_u64(1), CrashOpts { p_keep: 0.0, p_tear: 0.0 }));
        if frames(&cut, SUB, 0).len() == 20 {
            break cut;
        }
        assert!(Instant::now() < deadline, "the frames never became durable");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(frames(&cut, SUB, 0).iter().enumerate().all(|(i, f)| f.data == payload(2, i as u32, 400)));
    run.stop().unwrap();
}

// spec: R11.2

#[test]
fn messages_round_trip_and_malformed_ones_are_rejected() {
    let msgs = [
        Msg::Hello { version: 1 },
        Msg::Publish { name: "hd".into(), info: info(TrackKind::Video, 1) },
        Msg::Info { handle: 3, info: info(TrackKind::Audio, 9) },
        Msg::Object {
            hdr: ObjectHdr { handle: 2, ftype: FType::SeekP, flags: 1, pts: -5, dts: -9, wall_ns: T0, length: 3 },
            payload: vec![1, 2, 3],
        },
        Msg::Sync,
        Msg::PublishDone { handle: 7 },
        Msg::Ok { re: proto::kind::HELLO, a: 1, b: 65536 },
        Msg::Err { re: 0, code: ErrCode::Busy as u16, handle: 4, text: "busy".into() },
        Msg::Durable(vec![
            proto::Durable { handle: 1, objects: 99, pts: -3 },
            proto::Durable { handle: 2, objects: 0, pts: 0 },
        ]),
    ];
    for m in msgs {
        let b = m.encode().unwrap();
        assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()) as usize, b.len());
        assert_eq!(Msg::decode(&b).unwrap(), m);
        // A cut or extended message is never mistaken for a whole one.
        assert!(Msg::decode(&b[..b.len() - 1]).is_err());
        let mut longer = b.clone();
        longer.push(0);
        assert!(Msg::decode(&longer).is_err());
    }
    // An object may not claim to be an INFO or PAD record, or carry unknown flags.
    let h = ObjectHdr { handle: 0, ftype: FType::Key, flags: 0, pts: 0, dts: 0, wall_ns: 0, length: 1 };
    let mut b = encode_object(&h, &[0]);
    b[proto::HDR + 4] = FType::Pad as u8;
    assert!(Msg::decode(&b).is_err());
    b[proto::HDR + 4] = FType::Key as u8;
    b[proto::HDR + 5] = 0x80;
    assert!(Msg::decode(&b).is_err());
    // The length field must match the payload.
    let mut b = encode_object(&h, &[0, 0]);
    assert!(Msg::decode(&b).is_err());
    b[proto::HDR + 32] = 2;
    assert!(Msg::decode(&b).is_ok());
}
