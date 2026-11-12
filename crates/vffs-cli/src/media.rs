//! `ingest`, `export` and `ls`: real media in and out of a volume.

use std::path::Path;

use anyhow::{Context, Result, bail};
use vffs::format::{FType, StreamInfo, StreamKind};
use vffs::{EpochSpan, FileDev, Frame, LogReader, Recorder, Volume, WriterConfig};
use vffs_media::adts;
use vffs_media::h26x::{self, Codec, ParamSets};
use vffs_view::{Clip, ClipSpec, Logs, Node, View, ViewConfig, timefmt};

const NS: i64 = 1_000_000_000;
const VIDEO_TB: u32 = 90_000;

pub struct IngestArgs<'a> {
    pub target: &'a Path,
    pub video: &'a Path,
    pub codec: Option<Codec>,
    pub fps: f64,
    pub log: u16,
    pub stream: u8,
    pub audio: Option<&'a Path>,
    pub audio_log: u16,
    pub audio_stream: u8,
    pub start_ns: Option<i64>,
    pub commit_ms: u64,
}

pub fn codec_from_ext(p: &Path) -> Option<Codec> {
    match p.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "h264" | "264" | "avc" => Some(Codec::H264),
        "h265" | "265" | "hevc" => Some(Codec::H265),
        _ => None,
    }
}

fn video_info(codec: Codec, ps: &ParamSets) -> Result<StreamInfo> {
    let (config, sps) = h26x::decoder_config(codec, ps).context("building decoder config")?;
    Ok(StreamInfo {
        kind: StreamKind::Video,
        codec: codec.fourcc(),
        timebase_num: 1,
        timebase_den: VIDEO_TB,
        width: sps.width,
        height: sps.height,
        sample_rate: 0,
        channels: 0,
        extradata: config,
    })
}

enum Ev<'a> {
    Video(usize, &'a h26x::AccessUnit),
    Audio(usize, &'a [u8]),
}

pub fn ingest(a: IngestArgs) -> Result<()> {
    let codec = a.codec.or_else(|| codec_from_ext(a.video)).context("unknown video codec: use --codec")?;
    if a.fps.is_nan() || a.fps <= 0.0 {
        bail!("--fps must be > 0");
    }
    let raw = std::fs::read(a.video).with_context(|| format!("reading {}", a.video.display()))?;
    let nals = h26x::split_annexb(&raw);
    let aus = h26x::access_units(codec, &nals);
    if aus.is_empty() {
        bail!("no access units in {}", a.video.display());
    }
    let audio_raw = a.audio.map(std::fs::read).transpose().context("reading audio")?;
    let (acfg, aframes) = match &audio_raw {
        Some(d) => {
            let (c, f) = adts::parse_adts(d).context("parsing ADTS")?;
            (Some(c), f)
        }
        None => (None, Vec::new()),
    };

    let frame_wall = |i: usize| (i as f64 * NS as f64 / a.fps).round() as i64;
    let dur_ns = frame_wall(aus.len());
    let start = a.start_ns.unwrap_or_else(|| crate::now_ns() as i64 - dur_ns);

    // Interleave by wall time.
    let mut evs: Vec<(i64, Ev)> =
        aus.iter().enumerate().map(|(i, au)| (start + frame_wall(i), Ev::Video(i, au))).collect();
    if let Some(c) = acfg {
        let sr = c.sample_rate() as i64;
        for (k, f) in aframes.iter().enumerate() {
            evs.push((start + k as i64 * adts::FRAME_SAMPLES as i64 * NS / sr, Ev::Audio(k, f)));
        }
    }
    evs.sort_by_key(|(t, _)| *t);

    let dev = FileDev::open(a.target, true).with_context(|| format!("opening {}", a.target.display()))?;
    let mut rec = Recorder::open(Volume::open(dev)?, WriterConfig::default())?;
    if let Some(c) = acfg {
        rec.set_stream(
            a.audio_log,
            a.audio_stream,
            StreamInfo {
                kind: StreamKind::Audio,
                codec: *b"mp4a",
                timebase_num: 1,
                timebase_den: c.sample_rate(),
                width: 0,
                height: 0,
                sample_rate: c.sample_rate(),
                channels: c.channels as u16,
                extradata: c.audio_specific_config().to_vec(),
            },
        )?;
    }

    let mut ps = ParamSets::default();
    let mut started = false;
    let (mut nkeys, mut nvideo, mut skipped) = (0u64, 0u64, 0u64);
    let mut last_commit = start;
    let commit_ns = a.commit_ms as i64 * 1_000_000;
    for (wall, ev) in &evs {
        let key = match ev {
            Ev::Video(i, au) => {
                if ps.update(&au.param_sets) && ps.complete(codec) {
                    rec.set_stream(a.log, a.stream, video_info(codec, &ps)?)?;
                }
                // Start at the first keyframe with complete parameter sets.
                started |= au.key && ps.complete(codec);
                if !started {
                    skipped += 1;
                    continue;
                }
                let pts = (*i as f64 * VIDEO_TB as f64 / a.fps).round() as i64;
                let ftype = if au.key { FType::Key } else { FType::Other };
                rec.append(
                    a.log,
                    &Frame { stream_id: a.stream, ftype, pts, dts: pts, wall_ns: *wall, data: &au.sample },
                )?;
                nvideo += 1;
                nkeys += au.key as u64;
                au.key
            }
            Ev::Audio(k, f) => {
                let pts = *k as i64 * adts::FRAME_SAMPLES as i64;
                rec.append(
                    a.audio_log,
                    &Frame { stream_id: a.audio_stream, ftype: FType::Other, pts, dts: pts, wall_ns: *wall, data: f },
                )?;
                false
            }
        };
        // DESIGN §0: commit every T, plus early after each keyframe.
        if key || wall - last_commit >= commit_ns {
            rec.commit()?;
            last_commit = *wall;
        }
    }
    let stats = rec.total_stats();
    rec.close()?;
    println!(
        "ingested {} video frames ({} keyframes, {} skipped before first keyframe), {} audio frames",
        nvideo,
        nkeys,
        skipped,
        aframes.len()
    );
    println!("  {} .. {}", timefmt::format(start), timefmt::format(start + dur_ns));
    println!("  host WAF {:.4}, {} commits", stats.waf(), stats.commits);
    Ok(())
}

// ---------------------------------------------------------------------------
// ls
// ---------------------------------------------------------------------------

pub fn ls(target: &Path) -> Result<()> {
    let dev = FileDev::open(target, false).with_context(|| format!("opening {}", target.display()))?;
    let vol = Volume::open(dev)?;
    for l in &vol.superblock().logs {
        let rd = LogReader::open(&vol, l.log_id)?;
        let ix = rd.index();
        println!(
            "log {} '{}': {} live of {} segments, {} scanned",
            l.log_id,
            l.name,
            ix.entries.len(),
            l.nsegs,
            ix.entries.iter().filter(|e| !e.summary_usable).count()
        );
        for (id, si) in rd.latest_streams() {
            println!("  stream {id}: {}", describe(&si));
        }
        for s in &ix.spans {
            println!(
                "  epoch {:>3}: {} .. {}  ({:.1} s, segs {}..={})",
                s.epoch,
                timefmt::format(s.t_start),
                timefmt::format(s.t_end),
                (s.t_end - s.t_start) as f64 / NS as f64,
                ix.entries[s.first].seq,
                ix.entries[s.last].seq
            );
        }
    }
    Ok(())
}

fn describe(si: &StreamInfo) -> String {
    let c = String::from_utf8_lossy(&si.codec);
    match si.kind {
        StreamKind::Video => format!("video {c} {}x{}", si.width, si.height),
        StreamKind::Audio => format!("audio {c} {} Hz, {} ch", si.sample_rate, si.channels),
        _ => format!("{:?} {c}", si.kind),
    }
}

// ---------------------------------------------------------------------------
// export
// ---------------------------------------------------------------------------

pub struct ExportArgs<'a> {
    pub target: &'a Path,
    pub log: u16,
    pub stream: u8,
    pub at: &'a str,
    pub duration_ns: i64,
    pub epoch: Option<u32>,
    /// `None` = auto-detect, `Some(None)` = no audio.
    pub audio: Option<Option<(u16, u8)>>,
    pub out: &'a Path,
}

/// Resolve `--at`: absolute (RFC 3339 / Unix seconds) or relative to the
/// chosen epoch: `start`, `end`, `start+S`, `end-S`. An absolute time just
/// before a recording starts (within `dur`) resolves to its start.
fn resolve_time(spans: &[EpochSpan], at: &str, epoch: Option<u32>, dur: i64) -> Result<(EpochSpan, i64)> {
    let pick = |pred: &dyn Fn(&EpochSpan) -> bool| -> Option<EpochSpan> {
        spans.iter().rev().find(|s| epoch.is_none_or(|e| s.epoch == e) && pred(s)).copied()
    };
    let rel = |base: &str| at.strip_prefix(base).map(|r| r.trim());
    let (span, t) = if let Some(r) = rel("start") {
        let s = pick(&|_| true).context("no such epoch")?;
        (s, s.t_start + if r.is_empty() { 0 } else { timefmt::parse_secs(r).context("bad offset")? })
    } else if let Some(r) = rel("end") {
        let s = pick(&|_| true).context("no such epoch")?;
        (s, s.t_end + if r.is_empty() { 0 } else { timefmt::parse_secs(r).context("bad offset")? })
    } else {
        let t = timefmt::parse_abs(at).context("bad --at time")?;
        match pick(&|s| s.covers(t)) {
            Some(s) => (s, t),
            None => {
                let s = spans
                    .iter()
                    .filter(|s| epoch.is_none_or(|e| s.epoch == e) && s.t_start > t && s.t_start - t < dur)
                    .min_by_key(|s| s.t_start)
                    .copied()
                    .with_context(|| format!("no recording at {}", timefmt::format(t)))?;
                (s, s.t_start)
            }
        }
    };
    if !span.covers(t) {
        bail!(
            "{} is outside epoch {} ({} .. {})",
            timefmt::format(t),
            span.epoch,
            timefmt::format(span.t_start),
            timefmt::format(span.t_end)
        );
    }
    Ok((span, t))
}

pub fn export(a: ExportArgs) -> Result<()> {
    let dev = FileDev::open(a.target, false).with_context(|| format!("opening {}", a.target.display()))?;
    let vol = Volume::open(dev)?;
    let logs = Logs::new(&vol, 8);
    let rd = logs.get(a.log)?;
    let (span, t) = resolve_time(&rd.index().spans, a.at, a.epoch, a.duration_ns)?;
    let audio = match a.audio {
        Some(x) => x,
        None => logs.find_audio(a.log)?,
    };
    let spec = ClipSpec { log: a.log, stream: a.stream, epoch: span.epoch, t_from: t, t_to: t + a.duration_ns, audio };
    let clip = Clip::build(&logs, &spec)?;
    let out = std::fs::File::create(a.out).with_context(|| format!("creating {}", a.out.display()))?;
    clip.write_to(&logs, std::io::BufWriter::new(out)).with_context(|| format!("writing {}", a.out.display()))?;
    let i = &clip.info;
    for w in &i.warnings {
        eprintln!("warning: {w}");
    }
    if a.audio.is_some_and(|x| x.is_some()) && i.audio_frames == 0 {
        eprintln!("warning: no AAC audio found for that time");
    }
    println!(
        "wrote {}: {} video frames ({:.2} s from {}, epoch {}), {} audio frames, {} fragments",
        a.out.display(),
        i.video_frames,
        (i.t_last - i.t_start) as f64 / NS as f64,
        timefmt::format(i.t_start),
        i.epoch,
        i.audio_frames,
        i.fragments
    );
    if i.audio_dropped > 0 {
        println!("  {} audio frames dropped to stay in sync", i.audio_dropped);
    }
    if i.t_start < t {
        println!(
            "  starts {:.2} s before the requested time, at the preceding random-access point",
            (t - i.t_start) as f64 / NS as f64
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// view: the by-time tree without FUSE
// ---------------------------------------------------------------------------

pub struct ViewArgs<'a> {
    pub target: &'a Path,
    pub path: &'a str,
    pub long: bool,
    pub out: Option<&'a Path>,
    pub cfg: ViewConfig,
}

pub fn view(a: ViewArgs) -> Result<()> {
    let dev = FileDev::open(a.target, false).with_context(|| format!("opening {}", a.target.display()))?;
    let vol = Volume::open(dev)?;
    let v = View::new(&vol, a.cfg);
    let node = v.resolve(a.path)?.with_context(|| format!("no such path: {}", a.path))?;
    if let Node::File(k) = node {
        let clip = v.clip(k)?;
        let out = a.out.context("a file: pass -o OUT to write it")?;
        let f = std::fs::File::create(out).with_context(|| format!("creating {}", out.display()))?;
        clip.write_to(v.logs(), std::io::BufWriter::new(f))?;
        let i = &clip.info;
        println!(
            "wrote {}: {} bytes, {} video frames from {}, {} audio frames",
            out.display(),
            clip.size(),
            i.video_frames,
            timefmt::format(i.t_start),
            i.audio_frames
        );
        return Ok(());
    }
    for (name, n) in v.list(node)? {
        if a.long {
            match v.attr(n) {
                Ok(at) if at.dir => println!("{:>12}  {name}/", "-"),
                Ok(at) => println!("{:>12}  {name}", at.size),
                Err(e) => println!("{:>12}  {name}  ({e})", "?"),
            }
        } else {
            println!("{name}{}", if matches!(n, Node::File(_)) { "" } else { "/" });
        }
    }
    Ok(())
}
