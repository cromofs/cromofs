//! `ingest`, `export` and `ls`: real media in and out of a volume.

use std::io::Write;
use std::path::Path;

use crate::timefmt;
use anyhow::{Context, Result, bail};
use cromo::format::{FType, TrackInfo, TrackKind};
use cromo::{EpochSpan, FileDev, Frame, LogReader, Logs, Playhead, Recorder, Volume, WriterConfig};
use cromo_media::adts;
use cromo_media::h26x::{self, Codec, ParamSets};

const NS: i64 = 1_000_000_000;
const VIDEO_TB: u32 = 90_000;

pub struct IngestArgs<'a> {
    pub target: &'a Path,
    pub video: &'a Path,
    pub codec: Option<Codec>,
    pub fps: f64,
    pub log: u16,
    pub track: u8,
    pub audio: Option<&'a Path>,
    /// `(log, track)` for audio; `None`: the volume's default.
    pub audio_dest: Option<(u16, u8)>,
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

fn video_info(codec: Codec, ps: &ParamSets) -> Result<TrackInfo> {
    let (config, sps) = h26x::decoder_config(codec, ps).context("building decoder config")?;
    Ok(TrackInfo {
        kind: TrackKind::Video,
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
    let vol = Volume::open(dev)?;
    let (audio_log, audio_track) = a.audio_dest.unwrap_or(vol.audio_default());
    let mut rec = Recorder::open(vol, WriterConfig::default())?;
    if let Some(c) = acfg {
        rec.set_track(
            audio_log,
            audio_track,
            TrackInfo {
                kind: TrackKind::Audio,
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
                    rec.set_track(a.log, a.track, video_info(codec, &ps)?)?;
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
                    &Frame { track_id: a.track, ftype, pts, dts: pts, wall_ns: *wall, data: &au.sample },
                )?;
                nvideo += 1;
                nkeys += au.key as u64;
                au.key
            }
            Ev::Audio(k, f) => {
                let pts = *k as i64 * adts::FRAME_SAMPLES as i64;
                rec.append(
                    audio_log,
                    &Frame { track_id: audio_track, ftype: FType::Other, pts, dts: pts, wall_ns: *wall, data: f },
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
            "log {} '{}': {} live of {} segments{}, {} scanned",
            l.log_id,
            l.name,
            ix.entries.len(),
            vol.idx_space(l.log_id)?,
            if vol.is_pool() { " in the pool" } else { "" },
            ix.entries.iter().filter(|e| !e.summary_usable).count()
        );
        for (id, si) in rd.latest_tracks() {
            println!("  track {id}: {}", describe(&si));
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

fn describe(si: &TrackInfo) -> String {
    let c = String::from_utf8_lossy(&si.codec);
    match si.kind {
        TrackKind::Video => format!("video {c} {}x{}", si.width, si.height),
        TrackKind::Audio => format!("audio {c} {} Hz, {} ch", si.sample_rate, si.channels),
        _ => format!("{:?} {c}", si.kind),
    }
}

// ---------------------------------------------------------------------------
// export
// ---------------------------------------------------------------------------

pub struct ExportArgs<'a> {
    pub target: &'a Path,
    pub log: u16,
    pub track: u8,
    pub at: &'a str,
    pub duration_ns: i64,
    pub epoch: Option<u32>,
    /// Audio source (default: auto-detect); used with `audio_out`.
    pub audio: Option<(u16, u8)>,
    pub out: &'a Path,
    pub audio_out: Option<&'a Path>,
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
    let end = t + a.duration_ns;
    let mut ph = Playhead::new(a.track);
    if !ph.seek_time(rd, Some(span.epoch), t) {
        bail!("no decodable video of track {} at {}", a.track, timefmt::format(t));
    }
    let mut w = create(a.out)?;
    let mut buf = Vec::new();
    let (mut frames, mut t_start, mut t_last) = (0u64, None, t);
    while let Some(p) = ph.next(rd) {
        let f = &p.frame;
        if f.epoch != span.epoch || (!p.lead_in && f.t_key >= end) {
            break;
        }
        let si = ph.track_info().context("video track has no INFO record")?;
        let codec = Codec::from_fourcc(&si.codec)
            .with_context(|| format!("unsupported video codec {}", String::from_utf8_lossy(&si.codec)))?;
        buf.clear();
        if f.ftype == FType::Key {
            h26x::write_annexb(&mut buf, h26x::config_nals(codec, &si.extradata).context("bad decoder config")?);
        }
        h26x::write_annexb(&mut buf, h26x::sample_nals(&f.data));
        w.write_all(&buf)?;
        frames += 1;
        if !p.lead_in {
            t_start.get_or_insert(f.t_key);
            t_last = f.t_key;
        }
    }
    w.flush()?;
    let t_start = t_start.unwrap_or(t);
    println!(
        "wrote {}: {} video frames ({:.2} s from {}, epoch {})",
        a.out.display(),
        frames,
        (t_last - t_start) as f64 / NS as f64,
        timefmt::format(t_start),
        span.epoch
    );
    if t_start < t {
        println!(
            "  starts {:.2} s before the requested time, at the preceding random-access point",
            (t - t_start) as f64 / NS as f64
        );
    }
    let Some(audio_out) = a.audio_out else { return Ok(()) };
    let (alog, atrack) = match a.audio {
        Some(x) => x,
        None => logs.find_audio(a.log)?.context("no audio track found (pass --audio LOG:TRACK)")?,
    };
    // Audio from the video's first displayed frame. Epochs are per log, so
    // another log's audio is taken from its latest epoch covering that time.
    let ard = logs.get(alog)?;
    let mut ah = Playhead::new(atrack);
    let mut w = create(audio_out)?;
    let mut n = 0u64;
    if ah.seek_time(ard, (alog == a.log).then_some(span.epoch), t_start) {
        let mut epoch = None;
        while let Some(p) = ah.next(ard) {
            let f = &p.frame;
            if *epoch.get_or_insert(f.epoch) != f.epoch || f.t_key >= end {
                break;
            }
            let si = ah.track_info().context("audio track has no INFO record")?;
            if &si.codec != b"mp4a" {
                bail!("unsupported audio codec {}", String::from_utf8_lossy(&si.codec));
            }
            let cfg = adts::AdtsConfig::from_asc(&si.extradata).context("bad AudioSpecificConfig")?;
            w.write_all(&cfg.header(f.data.len()))?;
            w.write_all(&f.data)?;
            n += 1;
        }
    }
    w.flush()?;
    println!("wrote {}: {} audio frames (log {}, track {})", audio_out.display(), n, alog, atrack);
    Ok(())
}

fn create(p: &Path) -> Result<std::io::BufWriter<std::fs::File>> {
    let f = std::fs::File::create(p).with_context(|| format!("creating {}", p.display()))?;
    Ok(std::io::BufWriter::new(f))
}
