//! `cromo record`: a minimal recorder daemon (DESIGN §11, M4).
//!
//! Input is an MPEG transport stream (e.g. `ffmpeg … -f mpegts -`, or an
//! encoder's TS output) on stdin or a file/FIFO. Video elementary streams
//! go to their logs, AAC to the audio log; timestamps are the encoder's.
//!
//! Wall time: one anchor `(dts, system clock)` shared by every stream, so
//! frame times follow the encoder clock (smooth, A/V-consistent) and track
//! the system clock: when arrival drifts more than `RESYNC` from the
//! prediction (a clock step, a stalled encoder), the anchor resets. A step
//! back then shows up as a new clock epoch (§8).
//!
//! Frames pass through a short reorder buffer before being appended: the TS
//! muxer interleaves streams only roughly, and within a log wall time must
//! not go backwards.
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
use cromo::format::{FType, StreamInfo, StreamKind};
use cromo::{BlockDev, FileDev, Frame, Recorder, Volume, WriterConfig};
use cromo_media::adts::{self, AdtsConfig};
use cromo_media::h26x::{self, Codec, ParamSets};
use cromo_media::ts::{Demuxer, EsKind, Pes};

const NS: i64 = 1_000_000_000;
const TB90: i64 = 90_000;
/// Re-anchor wall time when arrival and prediction differ by more than this.
const RESYNC_NS: i64 = 2 * NS;
/// Hold frames this long (by wall time) to put them in order.
const REORDER_NS: i64 = 1_500_000_000;

pub struct RecordArgs<'a> {
    pub target: &'a Path,
    pub input: Option<&'a Path>,
    /// (log, stream) per video ES, in PMT order.
    pub video: Vec<(u16, u8)>,
    pub audio: Option<(u16, u8)>,
    pub commit_ms: u64,
    pub stats_secs: u64,
    pub stats_file: Option<PathBuf>,
    /// Stop after this many seconds of input (0: until EOF or a signal).
    pub duration_s: u64,
    /// Query card health (CMD56) this often, if the target is a native SD
    /// card (0: never).
    pub health_secs: u64,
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
    stream: u8,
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
// Streams
// ---------------------------------------------------------------------------

struct VideoState {
    codec: Codec,
    log: u16,
    stream: u8,
    ps: ParamSets,
    started: bool,
    frames: u64,
    keys: u64,
    skipped: u64,
}

struct AudioState {
    log: u16,
    stream: u8,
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

struct Rec<D: BlockDev> {
    rec: Recorder<D>,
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

impl<D: BlockDev> Rec<D> {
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
                    let info = StreamInfo {
                        kind: StreamKind::Video,
                        codec: v.codec.fourcc(),
                        timebase_num: 1,
                        timebase_den: TB90 as u32,
                        width: sps.width,
                        height: sps.height,
                        sample_rate: 0,
                        channels: 0,
                        extradata: config,
                    };
                    self.rec.set_stream(v.log, v.stream, info)?;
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
        let (log, stream) = (v.log, v.stream);
        let ftype = if au.key { FType::Key } else { FType::Other };
        self.seq += 1;
        let h = Held { wall, seq: self.seq, log, stream, ftype, pts: p.pts, dts: p.dts, data: au.sample };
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
            self.rec.set_stream(
                a.log,
                a.stream,
                StreamInfo {
                    kind: StreamKind::Audio,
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
        let (log, stream) = (a.log, a.stream);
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
                stream,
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
            let f = Frame { stream_id: h.stream, ftype: h.ftype, pts: h.pts, dts: h.dts, wall_ns: wall, data: &h.data };
            self.rec.append(h.log, &f)?;
            // DESIGN §0: commit every T, plus early after each keyframe.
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

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signals() {
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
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
    let dev = FileDev::open(a.target, true).with_context(|| format!("opening {}", a.target.display()))?;
    let direct = dev.is_direct();
    let dev = TimedDev { dev, st: Mutex::new(IoStats::default()) };
    let vol = Volume::open(dev).context("not a CromoFS volume (mkfs first)")?;
    let nlogs = vol.superblock().logs.len();
    for &(l, _) in a.video.iter().chain(a.audio.iter()) {
        if l as usize >= nlogs {
            bail!("no log {l} (volume has {nlogs})");
        }
    }
    let rec = Recorder::open(vol, WriterConfig::default())?;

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

    let mut r = Rec {
        rec,
        clock: WallClock { anchor: None, resyncs: 0 },
        heap: BinaryHeap::new(),
        seq: 0,
        newest: i64::MIN,
        last_wall: vec![i64::MIN; nlogs],
        video: Vec::new(),
        audio: a.audio.map(|(log, stream)| AudioState { log, stream, cfg: None, next: None, frames: 0 }),
        cnt: Counters::default(),
        commit_ns: a.commit_ms as i64 * 1_000_000,
        last_commit: i64::MIN,
        want_commit: false,
    };
    let mut demux = Demuxer::new();
    let started = Instant::now();
    let t0 = now_ns();
    let mut last_report = Instant::now();
    let mut health = HealthPoll::new(a.target, a.health_secs);
    let mut last_bytes = 0u64;
    let mut input_bytes = 0u64;
    let mut known_streams = 0;
    eprintln!(
        "recording to {} ({}), commit every {} ms",
        a.target.display(),
        if direct { "O_DIRECT" } else { "buffered" },
        a.commit_ms
    );

    loop {
        if STOP.load(Ordering::SeqCst) {
            eprintln!("signal: stopping");
            break;
        }
        if a.duration_s > 0 && started.elapsed().as_secs() >= a.duration_s {
            break;
        }
        let chunk = match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(c) => Some(c),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if let Some(c) = chunk {
            input_bytes += c.len() as u64;
            let arrival = now_ns();
            let pes = demux.push(&c);
            if demux.streams().len() != known_streams {
                known_streams = demux.streams().len();
                setup_streams(&mut r, &demux, &a)?;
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
            "  video → log {} stream {}: {} frames, {} keyframes, {} skipped before the first keyframe",
            v.log, v.stream, v.frames, v.keys, v.skipped
        );
    }
    if let Some(au) = &r.audio {
        eprintln!("  audio → log {} stream {}: {} frames", au.log, au.stream, au.frames);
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

fn report(r: &Rec<TimedDev<FileDev>>, rp: &Report, last_bytes: &mut u64, out: &mut Option<std::fs::File>) {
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
            "{{\"t\":\"{}\",\"elapsed_s\":{elapsed:.1},\"video_frames\":{vf},\"audio_frames\":{af},\"input_bytes\":{},\"payload_bytes\":{},\"device_bytes\":{},\"write_bytes\":{},\"write_MBps\":{rate:.3},\"host_waf\":{:.5},\"commits\":{},\"segments_closed\":{},\"flushes\":{},\"flush_p50_ms\":{p50:.2},\"flush_p99_ms\":{p99:.2},\"flush_max_ms\":{:.2},\"write_ms_total\":{},\"resyncs\":{},\"late\":{},\"bad_video\":{},\"bad_audio\":{},\"ts_dropped\":{},{}\"final\":{final_}}}",
            timefmt::format(now_ns()),
            rp.input_bytes,
            ws.payload_bytes,
            ws.device_bytes,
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

fn setup_streams<D: BlockDev>(r: &mut Rec<D>, d: &Demuxer, a: &RecordArgs) -> Result<()> {
    let videos: Vec<_> = d.streams().iter().filter(|s| s.kind.is_video()).collect();
    r.video = videos
        .iter()
        .map(|es| {
            let (log, stream) = *a.video.get(es.index)?;
            let codec = if es.kind == EsKind::H265 { Codec::H265 } else { Codec::H264 };
            Some(VideoState {
                codec,
                log,
                stream,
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
                "  input video {} ({:?}, pid {}) → log {} stream {}",
                es.index, es.kind, es.pid, v.log, v.stream
            ),
            None => eprintln!(
                "  input video {} ({:?}, pid {}): not recorded (no --video for it)",
                es.index, es.kind, es.pid
            ),
        }
    }
    if let (Some(au), Some(es)) = (&r.audio, d.streams().iter().find(|s| s.kind == EsKind::Aac)) {
        eprintln!("  input audio ({:?}, pid {}) → log {} stream {}", es.kind, es.pid, au.log, au.stream);
    }
    Ok(())
}
