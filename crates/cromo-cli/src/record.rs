//! `cromo record`: a minimal recorder daemon (DESIGN §11, M4).
//!
//! Input is an MPEG transport stream (e.g. `ffmpeg … -f mpegts -`, or an
//! encoder's TS output) on stdin or a file/FIFO. Video elementary streams
//! go to their logs, AAC to the audio log; timestamps are the encoder's.
//!
//! Wall time: one anchor `(dts, system clock)` shared by every track, so
//! frame times follow the encoder clock (smooth, A/V-consistent) and track
//! the system clock: when arrival drifts more than `RESYNC` from the
//! prediction (a clock step, a stalled encoder), the anchor resets. A step
//! back then shows up as a new clock epoch (§8).
//!
//! Frames pass through a short reorder buffer before being appended: the TS
//! muxer interleaves tracks only roughly, and within a log wall time must
//! not go backwards.
//!
//! Power-fail signal: SIGUSR1 (or SIGPWR on Linux) means power is about to
//! fail. The recorder commits what it has appended, writes nothing more and
//! exits with an error (SPEC R6.7).
//!
//! Metrics: every `--stats-secs`, one line on stderr and (optionally) one
//! JSON object per line to `--stats-file`: rates, host WAF, commits, flush
//! latency percentiles.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::timefmt;
use anyhow::{Context, Result, bail};
use cromo::format::{FType, TrackInfo, TrackKind};
use cromo::{BlockDev, Frame, Recorder, Volume, WriterConfig};
use cromo_media::adts::{self, AdtsConfig};
use cromo_media::h26x::{self, Codec, ParamSets};
use cromo_media::ts::{Demuxer, EsKind, Pes};

const NS: i64 = 1_000_000_000;
const TB90: i64 = 90_000;
/// Re-anchor wall time when arrival and prediction differ by more than this.
const RESYNC_NS: i64 = 2 * NS;
/// Hold frames this long (by wall time) to put them in order.
const REORDER_NS: i64 = 1_500_000_000;

/// Where tracks go when the command line doesn't say: the first video
/// stream to log 1 (`main`), the second to log 0 (`sub`), and audio once,
/// to `audio_default` (the volume's audio log, [`Volume::audio_default`]),
/// however many video tiers there are (SPEC R4.1).
pub fn default_tracks(
    video: Vec<(u16, u8)>,
    audio: Option<(u16, u8)>,
    no_audio: bool,
    audio_default: (u16, u8),
) -> TrackMap {
    let video = if video.is_empty() { vec![(1, 0), (0, 0)] } else { video };
    (video, if no_audio { None } else { Some(audio.unwrap_or(audio_default)) })
}

/// (log, track) per video stream, and for audio.
pub type TrackMap = (Vec<(u16, u8)>, Option<(u16, u8)>);

pub struct RecordArgs<'a> {
    pub target: &'a Path,
    pub input: Option<&'a Path>,
    /// (log, track) per video ES, in PMT order.
    pub video: Vec<(u16, u8)>,
    /// `--audio`; `None`: the volume's default, unless `no_audio`.
    pub audio: Option<(u16, u8)>,
    pub no_audio: bool,
    pub commit_ms: u64,
    pub stats_secs: u64,
    pub stats_file: Option<PathBuf>,
    /// Stop after this many seconds of input (0: until EOF or a signal).
    pub duration_s: u64,
    /// Query card health (CMD56) this often, if the target is a native SD
    /// card (0: never).
    pub health_secs: u64,
    /// `--retain`: (log, ns) to guarantee on a pool volume.
    pub retain: Vec<(u16, u64)>,
}

// ---------------------------------------------------------------------------
// Device timing
// ---------------------------------------------------------------------------

#[derive(Default)]
struct IoStats {
    write_bytes: u64,
    write_ns: u64,
    flushes: u64,
    /// Flush latencies in µs since the last report.
    flush_us: Vec<u32>,
    flush_max_us: u32,
}

/// A device wrapper that times writes and flushes.
struct TimedDev<D> {
    dev: D,
    st: Mutex<IoStats>,
}

impl<D: BlockDev> BlockDev for TimedDev<D> {
    fn size(&self) -> u64 {
        self.dev.size()
    }
    fn read_at(&self, buf: &mut [u8], off: u64) -> std::io::Result<()> {
        self.dev.read_at(buf, off)
    }
    fn write_at(&self, buf: &[u8], off: u64) -> std::io::Result<()> {
        let t = Instant::now();
        let r = self.dev.write_at(buf, off);
        let mut s = self.st.lock().unwrap();
        s.write_bytes += buf.len() as u64;
        s.write_ns += t.elapsed().as_nanos() as u64;
        r
    }
    fn flush(&self) -> std::io::Result<()> {
        let t = Instant::now();
        let r = self.dev.flush();
        let us = t.elapsed().as_micros().min(u32::MAX as u128) as u32;
        let mut s = self.st.lock().unwrap();
        s.flushes += 1;
        s.flush_us.push(us);
        s.flush_max_us = s.flush_max_us.max(us);
        r
    }
    fn discard(&self, off: u64, len: u64) -> std::io::Result<()> {
        self.dev.discard(off, len)
    }
    fn members(&self) -> Vec<cromo::MemberInfo> {
        self.dev.members()
    }
}

// ---------------------------------------------------------------------------
// Timing
// ---------------------------------------------------------------------------

fn now_ns() -> i64 {
    crate::now_ns() as i64
}

/// Encoder clock (90 kHz dts) → wall time, re-anchored on large drift.
struct WallClock {
    anchor: Option<(i64, i64)>,
    resyncs: u64,
}

impl WallClock {
    fn wall(&mut self, dts90: i64, arrival: i64) -> i64 {
        if let Some((d0, w0)) = self.anchor {
            let predicted = w0 + (dts90 - d0) * NS / TB90;
            if (predicted - arrival).abs() <= RESYNC_NS {
                return predicted;
            }
            self.resyncs += 1;
        }
        self.anchor = Some((dts90, arrival));
        arrival
    }
}

/// A frame waiting in the reorder buffer.
struct Held {
    wall: i64,
    seq: u64,
    log: u16,
    track: u8,
    ftype: FType,
    pts: i64,
    dts: i64,
    data: Vec<u8>,
}

impl PartialEq for Held {
    fn eq(&self, o: &Self) -> bool {
        (self.wall, self.seq) == (o.wall, o.seq)
    }
}
impl Eq for Held {}
impl PartialOrd for Held {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Held {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        (self.wall, self.seq).cmp(&(o.wall, o.seq))
    }
}

// ---------------------------------------------------------------------------
// Tracks
// ---------------------------------------------------------------------------

struct VideoState {
    codec: Codec,
    log: u16,
    track: u8,
    ps: ParamSets,
    started: bool,
    frames: u64,
    keys: u64,
    skipped: u64,
}

struct AudioState {
    log: u16,
    track: u8,
    cfg: Option<AdtsConfig>,
    /// Next expected pts in samples (keeps frames contiguous across PES rounding).
    next: Option<i64>,
    frames: u64,
}

#[derive(Default)]
struct Counters {
    late: u64,
    bad_video: u64,
    bad_audio: u64,
}

/// Where the frames go: a volume this process owns, or a daemon.
trait Sink {
    fn set_track(&mut self, log: u16, track: u8, info: TrackInfo) -> Result<()>;
    fn append(&mut self, log: u16, f: &Frame) -> Result<()>;
    fn commit(&mut self) -> Result<()>;
}

impl<D: BlockDev> Sink for Recorder<D> {
    fn set_track(&mut self, log: u16, track: u8, info: TrackInfo) -> Result<()> {
        Ok(Recorder::set_track(self, log, track, info)?)
    }
    fn append(&mut self, log: u16, f: &Frame) -> Result<()> {
        Recorder::append(self, log, f)?;
        Ok(())
    }
    fn commit(&mut self) -> Result<()> {
        Ok(Recorder::commit(self)?)
    }
}

struct Rec<S: Sink> {
    rec: S,
    clock: WallClock,
    heap: BinaryHeap<Reverse<Held>>,
    seq: u64,
    newest: i64,
    /// Last wall time appended per log.
    last_wall: Vec<i64>,
    video: Vec<Option<VideoState>>,
    audio: Option<AudioState>,
    cnt: Counters,
    commit_ns: i64,
    last_commit: i64,
    want_commit: bool,
}

impl<S: Sink> Rec<S> {
    fn new(rec: S, nlogs: usize, audio: Option<(u16, u8)>, commit_ms: u64) -> Self {
        Rec {
            rec,
            clock: WallClock { anchor: None, resyncs: 0 },
            heap: BinaryHeap::new(),
            seq: 0,
            newest: i64::MIN,
            last_wall: vec![i64::MIN; nlogs],
            video: Vec::new(),
            audio: audio.map(|(log, track)| AudioState { log, track, cfg: None, next: None, frames: 0 }),
            cnt: Counters::default(),
            commit_ns: commit_ms as i64 * 1_000_000,
            last_commit: i64::MIN,
            want_commit: false,
        }
    }

    fn hold(&mut self, h: Held) {
        self.newest = self.newest.max(h.wall);
        self.heap.push(Reverse(h));
    }

    fn pes(&mut self, p: Pes, arrival: i64) -> Result<()> {
        let wall = self.clock.wall(p.dts, arrival);
        match p.es.kind {
            EsKind::H264 | EsKind::H265 => self.video_pes(p, wall),
            EsKind::Aac => self.audio_pes(p, wall),
        }
    }

    fn video_pes(&mut self, p: Pes, wall: i64) -> Result<()> {
        let Some(Some(v)) = self.video.get_mut(p.es.index) else { return Ok(()) };
        let nals = h26x::split_annexb(&p.data);
        let aus = h26x::access_units(v.codec, &nals);
        let Some(au) = aus.into_iter().next() else {
            self.cnt.bad_video += 1;
            return Ok(());
        };
        if v.ps.update(&au.param_sets) && v.ps.complete(v.codec) {
            match h26x::decoder_config(v.codec, &v.ps) {
                Ok((config, sps)) => {
                    let info = TrackInfo {
                        kind: TrackKind::Video,
                        codec: v.codec.fourcc(),
                        timebase_num: 1,
                        timebase_den: TB90 as u32,
                        width: sps.width,
                        height: sps.height,
                        sample_rate: 0,
                        channels: 0,
                        extradata: config,
                    };
                    self.rec.set_track(v.log, v.track, info)?;
                }
                Err(e) => eprintln!("warning: video {}: bad parameter sets: {e}", p.es.index),
            }
        }
        v.started |= au.key && v.ps.complete(v.codec);
        if !v.started {
            v.skipped += 1;
            return Ok(());
        }
        v.frames += 1;
        v.keys += au.key as u64;
        let (log, track) = (v.log, v.track);
        let ftype = if au.key { FType::Key } else { FType::Other };
        self.seq += 1;
        let h = Held { wall, seq: self.seq, log, track, ftype, pts: p.pts, dts: p.dts, data: au.sample };
        self.hold(h);
        Ok(())
    }

    fn audio_pes(&mut self, p: Pes, wall: i64) -> Result<()> {
        let Some(a) = self.audio.as_mut() else { return Ok(()) };
        if p.es.index != 0 {
            return Ok(());
        }
        let (cfg, frames) = match adts::parse_adts(&p.data) {
            Ok(x) => x,
            Err(_) => {
                self.cnt.bad_audio += 1;
                return Ok(());
            }
        };
        if a.cfg != Some(cfg) {
            let sr = cfg.sample_rate();
            self.rec.set_track(
                a.log,
                a.track,
                TrackInfo {
                    kind: TrackKind::Audio,
                    codec: *b"mp4a",
                    timebase_num: 1,
                    timebase_den: sr,
                    width: 0,
                    height: 0,
                    sample_rate: sr,
                    channels: cfg.channels as u16,
                    extradata: cfg.audio_specific_config().to_vec(),
                },
            )?;
            a.cfg = Some(cfg);
            a.next = None;
        }
        let sr = cfg.sample_rate() as i64;
        let n = adts::FRAME_SAMPLES as i64;
        let base = p.pts * sr / TB90;
        let (log, track) = (a.log, a.track);
        let mut held = Vec::with_capacity(frames.len());
        for (k, f) in frames.iter().enumerate() {
            let mut pts = base + k as i64 * n;
            // Rounding from 90 kHz may be off by a sample or two; keep frames contiguous.
            if let Some(e) = a.next {
                if (pts - e).abs() <= 2 {
                    pts = e;
                }
            }
            a.next = Some(pts + n);
            a.frames += 1;
            let w = wall + k as i64 * n * NS / sr;
            self.seq += 1;
            held.push(Held {
                wall: w,
                seq: self.seq,
                log,
                track,
                ftype: FType::Other,
                pts,
                dts: pts,
                data: f.to_vec(),
            });
        }
        for h in held {
            self.hold(h);
        }
        Ok(())
    }

    /// Append frames older than the reorder window (all, if `drain`).
    fn release(&mut self, drain: bool) -> Result<()> {
        while let Some(Reverse(top)) = self.heap.peek() {
            if !drain && top.wall > self.newest.saturating_sub(REORDER_NS) {
                break;
            }
            let Reverse(h) = self.heap.pop().unwrap();
            let last = &mut self.last_wall[h.log as usize];
            let wall = if h.wall < *last {
                self.cnt.late += 1;
                *last
            } else {
                h.wall
            };
            *last = wall;
            let f = Frame { track_id: h.track, ftype: h.ftype, pts: h.pts, dts: h.dts, wall_ns: wall, data: &h.data };
            self.rec.append(h.log, &f)?;
            // SPEC R5.5: commit every T, plus early after each keyframe.
            self.want_commit |= h.ftype == FType::Key;
            if self.want_commit || wall.saturating_sub(self.last_commit) >= self.commit_ns {
                self.rec.commit()?;
                self.last_commit = wall;
                self.want_commit = false;
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Signals
// ---------------------------------------------------------------------------

static STOP: AtomicBool = AtomicBool::new(false);
/// Power is about to fail (SPEC R6.7): SIGUSR1, or SIGPWR on Linux.
static POWER_FAIL: AtomicBool = AtomicBool::new(false);
/// How often the main loop looks at the signal flags while input is idle.
/// It bounds the reaction time to a power-fail signal.
const POLL: Duration = Duration::from_millis(5);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

extern "C" fn on_power_fail(_: libc::c_int) {
    POWER_FAIL.store(true, Ordering::SeqCst);
}

fn install_signals() {
    // SAFETY: the handlers only store to an atomic.
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGUSR1, on_power_fail as *const () as libc::sighandler_t);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        libc::signal(libc::SIGPWR, on_power_fail as *const () as libc::sighandler_t);
    }
}

// ---------------------------------------------------------------------------
// Main loop
// ---------------------------------------------------------------------------

fn pct(v: &mut [u32], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_unstable();
    v[((v.len() - 1) as f64 * p).round() as usize] as f64 / 1000.0
}

pub fn record(a: RecordArgs) -> Result<()> {
    install_signals();
    let dev = crate::open_target(a.target, true)?;
    let direct = (0..dev.len()).filter_map(|m| dev.member(m)).all(|d| d.is_direct());
    let dev = TimedDev { dev, st: Mutex::new(IoStats::default()) };
    let vol = Volume::open(dev).context("not a CromoFS volume (mkfs first)")?;
    let nlogs = vol.superblock().logs.len();
    let (video, audio) = default_tracks(a.video.clone(), a.audio, a.no_audio, vol.audio_default());
    let a = RecordArgs { video, audio, ..a };
    for &(l, _) in a.video.iter().chain(a.audio.iter()) {
        if l as usize >= nlogs {
            bail!("no log {l} (volume has {nlogs})");
        }
    }
    let mut rec = Recorder::open(vol, WriterConfig::default())?;
    crate::apply_retain(&mut rec, &a.retain)?;

    // Input on its own thread; the main loop also watches for signals.
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(256);
    let mut input: Box<dyn Read + Send> = match a.input {
        Some(p) => Box::new(std::fs::File::open(p).with_context(|| format!("opening {}", p.display()))?),
        None => Box::new(std::io::stdin()),
    };
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 188 * 348];
        loop {
            match input.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut stats_out = a
        .stats_file
        .as_ref()
        .map(|p| std::fs::OpenOptions::new().create(true).append(true).open(p))
        .transpose()
        .context("opening --stats-file")?;

    let mut r = Rec::new(rec, nlogs, a.audio, a.commit_ms);
    let mut demux = Demuxer::new();
    let started = Instant::now();
    let t0 = now_ns();
    let mut last_report = Instant::now();
    let mut health = HealthPoll::new(a.target, a.health_secs);
    let mut last_bytes = 0u64;
    let mut input_bytes = 0u64;
    let mut known_tracks = 0;
    eprintln!(
        "recording to {} ({}), commit every {} ms",
        a.target.display(),
        if direct { "O_DIRECT" } else { "buffered" },
        a.commit_ms
    );

    loop {
        if POWER_FAIL.load(Ordering::SeqCst) {
            // Commit what has been appended and write nothing more: frames
            // still in the reorder buffer are lost, as in an unannounced cut.
            let t = Instant::now();
            let res = r.rec.power_fail();
            eprintln!("power-fail signal: commit took {:.1} ms; stopped", t.elapsed().as_secs_f64() * 1e3);
            res.context("power-fail commit")?;
            bail!("stopped by power-fail signal");
        }
        if STOP.load(Ordering::SeqCst) {
            eprintln!("signal: stopping");
            break;
        }
        if a.duration_s > 0 && started.elapsed().as_secs() >= a.duration_s {
            break;
        }
        let chunk = match rx.recv_timeout(POLL) {
            Ok(c) => Some(c),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if let Some(c) = chunk {
            input_bytes += c.len() as u64;
            let arrival = now_ns();
            let pes = demux.push(&c);
            if demux.streams().len() != known_tracks {
                known_tracks = demux.streams().len();
                setup_tracks(&mut r, &demux, &a.video)?;
            }
            for p in pes {
                r.pes(p, arrival)?;
            }
            r.release(false)?;
        }
        health.poll();
        if a.stats_secs > 0 && last_report.elapsed().as_secs() >= a.stats_secs {
            let rep = Report {
                started,
                last_report,
                input_bytes,
                ts_dropped: demux.dropped,
                final_: false,
                health: health.last,
            };
            report(&r, &rep, &mut last_bytes, &mut stats_out);
            last_report = Instant::now();
        }
    }
    let arrival = now_ns();
    for p in demux.finish() {
        r.pes(p, arrival)?;
    }
    r.release(true)?;
    let rep =
        Report { started, last_report, input_bytes, ts_dropped: demux.dropped, final_: true, health: health.last };
    report(&r, &rep, &mut last_bytes, &mut stats_out);
    for v in r.video.iter().flatten() {
        eprintln!(
            "  video → log {} track {}: {} frames, {} keyframes, {} skipped before the first keyframe",
            v.log, v.track, v.frames, v.keys, v.skipped
        );
    }
    if let Some(au) = &r.audio {
        eprintln!("  audio → log {} track {}: {} frames", au.log, au.track, au.frames);
    }
    eprintln!(
        "  {} .. {}; TS resyncs {}, PES dropped {}",
        timefmt::format(t0),
        timefmt::format(now_ns()),
        demux.resyncs,
        demux.dropped
    );
    r.rec.close()?;
    Ok(())
}

struct Report {
    started: Instant,
    last_report: Instant,
    input_bytes: u64,
    ts_dropped: u64,
    final_: bool,
    health: Option<(u8, u8, cromo_health::Level)>,
}

/// Periodic CMD56 health checks. Only native SD cards (with a sysfs
/// identity) are queried; anything else (image files, USB readers) disables
/// it after one try.
struct HealthPoll {
    dev: PathBuf,
    every: Option<Duration>,
    next: Instant,
    last: Option<(u8, u8, cromo_health::Level)>,
}

impl HealthPoll {
    fn new(dev: &Path, secs: u64) -> Self {
        let every = (secs > 0 && cromo_health::card_id(dev).is_ok()).then(|| Duration::from_secs(secs));
        HealthPoll { dev: dev.into(), every, next: Instant::now(), last: None }
    }

    fn poll(&mut self) {
        let Some(every) = self.every else { return };
        if Instant::now() < self.next {
            return;
        }
        self.next = Instant::now() + every;
        match cromo_health::query(&self.dev, false) {
            Ok((_, h)) => {
                let level = h.level();
                if level > cromo_health::Level::Ok && self.last.map(|l| l.2) != Some(level) {
                    eprintln!(
                        "health {level}: card wear QLC {} % SLC {} % (replace the card before 100 %: it then becomes read-only)",
                        h.qlc_used_pct, h.slc_used_pct
                    );
                }
                self.last = Some((h.qlc_used_pct, h.slc_used_pct, level));
            }
            Err(e) => {
                eprintln!("health: {e}; not checking again");
                self.every = None;
            }
        }
    }
}

fn report<D: BlockDev, W: Write>(
    r: &Rec<Recorder<TimedDev<D>>>,
    rp: &Report,
    last_bytes: &mut u64,
    out: &mut Option<W>,
) {
    let mut st = r.rec.volume().dev().st.lock().unwrap();
    let ws = r.rec.total_stats();
    let elapsed = rp.started.elapsed().as_secs_f64();
    let interval = rp.last_report.elapsed().as_secs_f64().max(1e-3);
    let mb = |b: u64| b as f64 / 1e6;
    let rate = mb(st.write_bytes - *last_bytes) / interval;
    let mut fl = std::mem::take(&mut st.flush_us);
    let (p50, p99) = (pct(&mut fl, 0.5), pct(&mut fl, 0.99));
    let vf: u64 = r.video.iter().flatten().map(|v| v.frames).sum();
    let af = r.audio.as_ref().map_or(0, |a| a.frames);
    let final_ = rp.final_;
    eprintln!(
        "{} {:>8.0}s  video {vf} audio {af}  wrote {:.1} MB ({rate:.2} MB/s)  WAF {:.4}  commits {}  flush p50 {p50:.1} p99 {p99:.1} max {:.1} ms  resync {} late {} ts-drop {}{}",
        if final_ { "final" } else { "stats" },
        elapsed,
        mb(st.write_bytes),
        ws.waf(),
        ws.commits,
        st.flush_max_us as f64 / 1000.0,
        r.clock.resyncs,
        r.cnt.late,
        rp.ts_dropped,
        rp.health.map_or(String::new(), |(q, sl, l)| format!("  health QLC {q} % SLC {sl} % {l}")),
    );
    if let Some(f) = out.as_mut() {
        let _ = writeln!(
            f,
            "{{\"t\":\"{}\",\"elapsed_s\":{elapsed:.1},\"video_frames\":{vf},\"audio_frames\":{af},\"input_bytes\":{},\"payload_bytes\":{},\"device_bytes\":{},\"pad_bytes\":{},\"abandoned_segments\":{},\"dropped_bytes\":{},\"zones_entered\":{},\"retention_shortfalls\":{},\"write_bytes\":{},\"write_MBps\":{rate:.3},\"host_waf\":{:.5},\"commits\":{},\"segments_closed\":{},\"flushes\":{},\"flush_p50_ms\":{p50:.2},\"flush_p99_ms\":{p99:.2},\"flush_max_ms\":{:.2},\"write_ms_total\":{},\"resyncs\":{},\"late\":{},\"bad_video\":{},\"bad_audio\":{},\"ts_dropped\":{},{}\"final\":{final_}}}",
            timefmt::format(now_ns()),
            rp.input_bytes,
            ws.payload_bytes,
            ws.device_bytes,
            ws.pad_bytes,
            ws.abandoned_segments,
            ws.dropped_bytes,
            ws.zones_entered,
            ws.retention_shortfalls,
            st.write_bytes,
            ws.waf(),
            ws.commits,
            ws.segments_closed,
            st.flushes,
            st.flush_max_us as f64 / 1000.0,
            st.write_ns / 1_000_000,
            r.clock.resyncs,
            r.cnt.late,
            r.cnt.bad_video,
            r.cnt.bad_audio,
            rp.ts_dropped,
            rp.health.map_or(String::new(), |(q, sl, l)| format!(
                "\"health_qlc_pct\":{q},\"health_slc_pct\":{sl},\"health\":\"{l}\","
            )),
        );
        let _ = f.flush();
    }
    *last_bytes = st.write_bytes;
}

// ---------------------------------------------------------------------------
// Publishing to a daemon
// ---------------------------------------------------------------------------

pub struct PublishArgs<'a> {
    pub socket: &'a Path,
    pub input: Option<&'a Path>,
    /// Daemon track name per video ES, in PMT order.
    pub video: Vec<String>,
    pub audio: Option<String>,
    pub duration_s: u64,
}

/// A daemon as the sink. Slot `i` (used as the "log" number) is the i-th
/// name; a track is published when its description is first known.
struct Remote {
    client: cromod::Client,
    slots: Vec<(String, Option<u32>)>,
    sent: u64,
}

impl Sink for Remote {
    fn set_track(&mut self, log: u16, _track: u8, info: TrackInfo) -> Result<()> {
        let (name, handle) = &mut self.slots[log as usize];
        match handle {
            Some(h) => self.client.info(*h, &info)?,
            None => {
                *handle = Some(self.client.publish(name, &info).with_context(|| format!("publishing track {name}"))?);
                eprintln!("  publishing {name}");
            }
        }
        Ok(())
    }
    fn append(&mut self, log: u16, f: &Frame) -> Result<()> {
        let Some(handle) = self.slots[log as usize].1 else { return Ok(()) };
        let o = cromod::client::Object {
            ftype: f.ftype,
            pts: f.pts,
            dts: f.dts,
            wall_ns: f.wall_ns,
            discont: false,
            data: f.data,
        };
        self.client.object(handle, &o)?;
        self.sent += 1;
        Ok(())
    }
    fn commit(&mut self) -> Result<()> {
        Ok(())
    }
}

/// `cromo publish`: demux a TS feed and send its frames to `cromod`.
pub fn publish(a: PublishArgs) -> Result<()> {
    install_signals();
    let client = cromod::Client::connect(a.socket).with_context(|| format!("connecting to {}", a.socket.display()))?;
    let names: Vec<String> = a.video.iter().chain(a.audio.iter()).cloned().collect();
    let video: Vec<(u16, u8)> = (0..a.video.len() as u16).map(|i| (i, 0)).collect();
    let audio = a.audio.as_ref().map(|_| (a.video.len() as u16, 0));
    let remote = Remote { client, slots: names.into_iter().map(|n| (n, None)).collect(), sent: 0 };
    let mut r = Rec::new(remote, a.video.len() + 1, audio, 1000);
    let mut input: Box<dyn Read> = match a.input {
        Some(p) => Box::new(std::fs::File::open(p).with_context(|| format!("opening {}", p.display()))?),
        None => Box::new(std::io::stdin()),
    };
    let mut demux = Demuxer::new();
    let started = Instant::now();
    let mut buf = vec![0u8; 188 * 348];
    let mut known_tracks = 0;
    loop {
        if STOP.load(Ordering::SeqCst) || (a.duration_s > 0 && started.elapsed().as_secs() >= a.duration_s) {
            break;
        }
        let n = match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        let arrival = now_ns();
        let pes = demux.push(&buf[..n]);
        if demux.streams().len() != known_tracks {
            known_tracks = demux.streams().len();
            setup_tracks(&mut r, &demux, &video)?;
        }
        for p in pes {
            r.pes(p, arrival)?;
        }
        r.release(false)?;
    }
    let arrival = now_ns();
    for p in demux.finish() {
        r.pes(p, arrival)?;
    }
    r.release(true)?;
    // Wait until the daemon has made the frames durable.
    // (Frames of a log shared with a silent track wait out the daemon's
    // reorder window first.)
    let deadline = Instant::now() + Duration::from_secs(10);
    let durable = loop {
        let d = r.rec.client.sync()?;
        if d.iter().map(|d| d.objects).sum::<u64>() >= r.rec.sent || Instant::now() >= deadline {
            break d;
        }
    };
    for d in &durable {
        let name = r.rec.slots.iter().find(|s| s.1 == Some(d.handle)).map_or("?", |s| s.0.as_str());
        eprintln!("  {name}: {} frames durable", d.objects);
    }
    for e in &r.rec.client.errors {
        eprintln!("  daemon error on handle {}: {:?}: {}", e.handle, e.code, e.text);
    }
    if !r.rec.client.errors.is_empty() {
        bail!("the daemon reported errors");
    }
    let stored: u64 = durable.iter().map(|d| d.objects).sum();
    if stored != r.rec.sent {
        bail!("sent {} frames, the daemon stored {stored}", r.rec.sent);
    }
    Ok(())
}

fn setup_tracks<S: Sink>(r: &mut Rec<S>, d: &Demuxer, video: &[(u16, u8)]) -> Result<()> {
    let videos: Vec<_> = d.streams().iter().filter(|s| s.kind.is_video()).collect();
    r.video = videos
        .iter()
        .map(|es| {
            let (log, track) = *video.get(es.index)?;
            let codec = if es.kind == EsKind::H265 { Codec::H265 } else { Codec::H264 };
            Some(VideoState {
                codec,
                log,
                track,
                ps: ParamSets::default(),
                started: false,
                frames: 0,
                keys: 0,
                skipped: 0,
            })
        })
        .collect();
    for (es, v) in videos.iter().zip(&r.video) {
        match v {
            Some(v) => eprintln!(
                "  input video {} ({:?}, pid {}) → log {} track {}",
                es.index, es.kind, es.pid, v.log, v.track
            ),
            None => eprintln!(
                "  input video {} ({:?}, pid {}): not recorded (no --video for it)",
                es.index, es.kind, es.pid
            ),
        }
    }
    if let (Some(au), Some(es)) = (&r.audio, d.streams().iter().find(|s| s.kind == EsKind::Aac)) {
        eprintln!("  input audio ({:?}, pid {}) → log {} track {}", es.kind, es.pid, au.log, au.track);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cromo::{MkfsOptions, mkfs};

    /// An in-memory device.
    struct MemDev(Mutex<Vec<u8>>);

    impl BlockDev for MemDev {
        fn size(&self) -> u64 {
            self.0.lock().unwrap().len() as u64
        }
        fn read_at(&self, buf: &mut [u8], off: u64) -> std::io::Result<()> {
            buf.copy_from_slice(&self.0.lock().unwrap()[off as usize..off as usize + buf.len()]);
            Ok(())
        }
        fn write_at(&self, buf: &[u8], off: u64) -> std::io::Result<()> {
            self.0.lock().unwrap()[off as usize..off as usize + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn rec() -> Rec<Recorder<TimedDev<MemDev>>> {
        let dev = MemDev(Mutex::new(vec![0; 16 << 20]));
        mkfs(&dev, &MkfsOptions { seg_size: 1 << 20, ..MkfsOptions::new([1; 16], 0) }).unwrap();
        let dev = TimedDev { dev, st: Mutex::new(IoStats::default()) };
        Rec {
            rec: Recorder::open(Volume::open(dev).unwrap(), WriterConfig::default()).unwrap(),
            clock: WallClock { anchor: None, resyncs: 0 },
            heap: BinaryHeap::new(),
            seq: 0,
            newest: i64::MIN,
            last_wall: vec![i64::MIN; 2],
            video: Vec::new(),
            audio: None,
            cnt: Counters::default(),
            commit_ns: NS,
            last_commit: i64::MIN,
            want_commit: false,
        }
    }

    /// Feed 6 s of 30 fps video (a keyframe every 2.5 s) into log 1, one
    /// frame at a time; returns the frames after which a commit happened.
    fn feed(r: &mut Rec<Recorder<TimedDev<MemDev>>>) -> Vec<(usize, bool)> {
        let mut commits = Vec::new();
        for i in 0..180usize {
            let key = i % 75 == 0;
            let wall = 1_700_000_000 * NS + i as i64 * NS / 30;
            let pts = i as i64 * 3000;
            let ftype = if key { FType::Key } else { FType::Other };
            r.hold(Held { wall, seq: i as u64, log: 1, track: 0, ftype, pts, dts: pts, data: vec![i as u8; 2000] });
            let before = r.rec.total_stats().commits;
            r.release(true).unwrap();
            if r.rec.total_stats().commits > before {
                commits.push((i, key));
            }
        }
        commits
    }

    // spec: R5.5
    #[test]
    fn commits_every_interval_and_after_each_keyframe() {
        let commits = feed(&mut rec());
        // After every keyframe (frames 0, 75, 150), and otherwise 1 s (30
        // frames) after the previous commit.
        let at: Vec<usize> = commits.iter().map(|c| c.0).collect();
        assert_eq!(at, [0, 30, 60, 75, 105, 135, 150]);
    }

    // spec: R6.6
    #[test]
    fn stats_line_carries_the_metrics() {
        let mut r = rec();
        feed(&mut r);
        let rp = Report {
            started: Instant::now(),
            last_report: Instant::now(),
            input_bytes: 0,
            ts_dropped: 0,
            final_: true,
            health: None,
        };
        let mut out = Some(Vec::new());
        report(&r, &rp, &mut 0, &mut out);
        let line = String::from_utf8(out.unwrap()).unwrap();
        for key in [
            "flush_p50_ms",
            "flush_p99_ms",
            "flush_max_ms",
            "device_bytes",
            "pad_bytes",
            "host_waf",
            "write_ms_total",
            "abandoned_segments",
            "dropped_bytes",
            "zones_entered",
            "retention_shortfalls",
        ] {
            assert!(line.contains(&format!("\"{key}\":")), "{key} missing from {line}");
        }
        assert!(line.contains("\"commits\":7,"), "{line}");
        assert!(line.trim_end().ends_with("\"final\":true}"));
    }

    // spec: R4.1
    #[test]
    fn audio_goes_once_to_the_audio_log() {
        // A default volume has a log named `audio`: audio is its track 0.
        let dev = MemDev(Mutex::new(vec![0; 64 << 20]));
        cromo::mkfs(&dev, &cromo::MkfsOptions { seg_size: 1 << 20, ..cromo::MkfsOptions::new([1; 16], 0) }).unwrap();
        let ad = Volume::open(&dev).unwrap().audio_default();
        assert_eq!(ad, (2, 0));
        // Two video tiers by default, any number when given: one audio destination.
        assert_eq!(default_tracks(vec![], None, false, ad), (vec![(1, 0), (0, 0)], Some((2, 0))));
        assert_eq!(default_tracks(vec![(1, 0), (0, 0), (0, 2)], None, false, ad).1, Some((2, 0)));
        assert_eq!(default_tracks(vec![], None, true, ad).1, None);
        assert_eq!(default_tracks(vec![], Some((0, 3)), false, ad).1, Some((0, 3)));
        // A volume without an audio log (as before): track 1 of log 0.
        let old = cromo::MkfsOptions {
            seg_size: 1 << 20,
            logs: vec![("sub".into(), 41), ("main".into(), 59)],
            ..cromo::MkfsOptions::new([1; 16], 0)
        };
        cromo::mkfs(&dev, &old).unwrap();
        assert_eq!(Volume::open(&dev).unwrap().audio_default(), (0, 1));
    }
}
