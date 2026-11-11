//! `ingest`, `export` and `ls`: real media in and out of a volume.

use std::path::Path;

use anyhow::{Context, Result, bail};
use vffs::format::{FType, StreamInfo, StreamKind};
use vffs::{BlockDev, EpochSpan, FileDev, Frame, LogFrame, LogReader, Recorder, Volume, WriterConfig};
use vffs_media::adts;
use vffs_media::h26x::{self, Codec, ParamSets};
use vffs_media::mp4::{self, Sample, Track, TrackKind, TrackRun};

use crate::timefmt;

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
/// chosen epoch: `start`, `end`, `start+S`, `end-S`.
fn resolve_time(spans: &[EpochSpan], at: &str, epoch: Option<u32>) -> Result<(EpochSpan, i64)> {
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
        let s = pick(&|s| s.covers(t)).with_context(|| format!("no recording at {}", timefmt::format(t)))?;
        (s, t)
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

/// Per-log readers, each index built at most once (a full build probes
/// every segment header).
struct Readers<'a, D: BlockDev> {
    vol: &'a Volume<D>,
    cells: Vec<std::cell::OnceCell<LogReader<'a, D>>>,
}

impl<'a, D: BlockDev> Readers<'a, D> {
    fn new(vol: &'a Volume<D>) -> Self {
        Readers { vol, cells: (0..vol.superblock().logs.len()).map(|_| Default::default()).collect() }
    }

    fn get(&self, log: u16) -> Result<&LogReader<'a, D>> {
        let cell = self.cells.get(log as usize).with_context(|| format!("no log {log}"))?;
        if cell.get().is_none() {
            let _ = cell.set(LogReader::open(self.vol, log)?);
        }
        Ok(cell.get().unwrap())
    }

    /// The first log/stream whose latest config is audio, trying `first` first.
    fn find_audio(&self, first: u16) -> Result<Option<(u16, u8)>> {
        let mut order: Vec<u16> = vec![first];
        order.extend((0..self.cells.len() as u16).filter(|&l| l != first));
        for l in order {
            if let Some((id, _)) = self.get(l)?.latest_streams().into_iter().find(|(_, s)| s.kind == StreamKind::Audio)
            {
                return Ok(Some((l, id)));
            }
        }
        Ok(None)
    }
}

/// Durations from successive decode times; the last sample repeats the previous duration.
fn samples(frames: &[LogFrame], scale: i64, sync: impl Fn(&LogFrame) -> bool, nominal: u32) -> Vec<Sample> {
    (0..frames.len())
        .map(|i| {
            let d = frames.get(i + 1).map(|n| (n.dts - frames[i].dts) * scale);
            let d = d.or_else(|| i.checked_sub(1).map(|p| (frames[i].dts - frames[p].dts) * scale));
            Sample {
                duration: d.filter(|&d| d > 0).map_or(nominal, |d| d as u32),
                size: frames[i].data.len() as u32,
                sync: sync(&frames[i]),
                cts_offset: ((frames[i].pts - frames[i].dts) * scale) as i32,
            }
        })
        .collect()
}

pub fn export(a: ExportArgs) -> Result<()> {
    let dev = FileDev::open(a.target, false).with_context(|| format!("opening {}", a.target.display()))?;
    let vol = Volume::open(dev)?;
    let readers = Readers::new(&vol);
    let rd = readers.get(a.log)?;
    let (span, t) = resolve_time(&rd.index().spans, a.at, a.epoch)?;
    let rap = rd
        .find_time(a.stream, t)
        .into_iter()
        .find(|r| r.epoch == span.epoch)
        .with_context(|| format!("no keyframe for stream {} near {}", a.stream, timefmt::format(t)))?;
    let vinfo = rd.stream_info(rap.pos, a.stream).context("no stream info for the video stream")?;
    let codec = Codec::from_fourcc(&vinfo.codec)
        .with_context(|| format!("unsupported video codec {:?}", String::from_utf8_lossy(&vinfo.codec)))?;
    let t_end = t + a.duration_ns;

    // Video: KEY (then SEEK_P) and forward, within the epoch, until t_end.
    let mut video: Vec<LogFrame> = rd
        .decode_from(&rap)
        .context("keyframe for that time is no longer readable")?
        .take_while(|f| f.epoch == span.epoch && f.t_key <= t_end)
        .collect();
    let mut changed = false;
    if rap.ftype == FType::SeekP && video.len() >= 2 {
        // The KEY only feeds the decoder: place it one tick before the SEEK_P.
        video[0].dts = video[1].dts - 1;
        video[0].pts = video[0].dts;
    }
    for f in &video {
        if f.ftype == FType::Key && rd.stream_info(f.pos(), a.stream).is_some_and(|s| s != vinfo) {
            changed = true;
        }
    }
    if changed {
        eprintln!("warning: stream config changes within the export; output uses the first");
    }
    if video.is_empty() {
        bail!("no frames");
    }
    // Wall time of the first displayed frame (the RAP).
    let origin_t = rap.t_key;

    // Audio: same wall-clock range, from its own log.
    let audio_src = match a.audio {
        Some(x) => x,
        None => readers.find_audio(a.log)?,
    };
    let mut audio: Vec<LogFrame> = Vec::new();
    let mut ainfo = None;
    if let Some((alog, astream)) = audio_src {
        let ard = readers.get(alog)?;
        // Prefer the same epoch number; else the latest covering span.
        let aspan = ard
            .index()
            .spans
            .iter()
            .rev()
            .filter(|s| s.covers(origin_t))
            .max_by_key(|s| s.epoch == span.epoch)
            .copied();
        if let Some(aspan) = aspan {
            audio = ard
                .frames_at_time(&aspan, origin_t)
                .filter(|f| f.stream_id == astream && f.epoch == aspan.epoch)
                .skip_while(|f| f.t_key < origin_t)
                .take_while(|f| f.t_key <= t_end)
                .collect();
            ainfo = audio.first().and_then(|f| ard.stream_info(f.pos(), astream));
        }
        if ainfo.as_ref().is_none_or(|s| &s.codec != b"mp4a") {
            if a.audio.is_some() {
                eprintln!("warning: no AAC audio found for that time");
            }
            audio.clear();
            ainfo = None;
        }
    }

    // Tracks.
    let vscale = vinfo.timebase_num.max(1) as i64;
    let mut tracks = vec![Track {
        id: 1,
        timescale: vinfo.timebase_den,
        kind: TrackKind::Video {
            codec,
            width: vinfo.width,
            height: vinfo.height,
            config: vinfo.extradata.clone(),
        },
    }];
    if let Some(ai) = &ainfo {
        tracks.push(Track {
            id: 2,
            timescale: ai.timebase_den,
            kind: TrackKind::Aac { sample_rate: ai.sample_rate, channels: ai.channels, asc: ai.extradata.clone() },
        });
    }
    let mut out = mp4::init_segment(&tracks);

    // Fragments: one per keyframe-delimited run of video, with the audio
    // whose wall time falls in it.
    let vsamples = samples(&video, vscale, |f| f.ftype == FType::Key, 3000);
    let ascale = ainfo.as_ref().map_or(1, |a| a.timebase_num.max(1) as i64);
    let asamples = samples(&audio, ascale, |_| true, adts::FRAME_SAMPLES);
    let a_base0 = audio.first().map_or(0, |f| {
        let tb = ainfo.as_ref().unwrap().timebase_den as i64;
        ((f.t_key - origin_t) * tb / NS).max(0) as u64
    });
    let v0 = video[0].dts * vscale;
    let mut cuts: Vec<usize> = (0..video.len()).filter(|&i| i == 0 || video[i].ftype == FType::Key).collect();
    cuts.push(video.len());
    let (mut ai, mut a_dts) = (0usize, a_base0);
    for (seq, w) in cuts.windows(2).enumerate() {
        let (s, e) = (w[0], w[1]);
        let frag_end_t = video.get(e).map_or(i64::MAX, |f| f.t_key);
        let vdata: Vec<u8> = video[s..e].iter().flat_map(|f| f.data.iter().copied()).collect();
        let a_start = ai;
        while ai < audio.len() && audio[ai].t_key < frag_end_t {
            ai += 1;
        }
        let adata: Vec<u8> = audio[a_start..ai].iter().flat_map(|f| f.data.iter().copied()).collect();
        let mut runs = vec![TrackRun {
            track_id: 1,
            base_dts: (video[s].dts * vscale - v0) as u64,
            samples: &vsamples[s..e],
            data: &vdata,
        }];
        if ai > a_start {
            runs.push(TrackRun { track_id: 2, base_dts: a_dts, samples: &asamples[a_start..ai], data: &adata });
            a_dts += asamples[a_start..ai].iter().map(|s| s.duration as u64).sum::<u64>();
        }
        out.extend_from_slice(&mp4::fragment(seq as u32 + 1, &runs));
    }
    std::fs::write(a.out, &out).with_context(|| format!("writing {}", a.out.display()))?;
    let secs = (video.last().unwrap().t_key - origin_t) as f64 / NS as f64;
    println!(
        "wrote {}: {} video frames ({:.2} s from {}, epoch {}), {} audio frames, {} fragments",
        a.out.display(),
        video.len(),
        secs,
        timefmt::format(origin_t),
        span.epoch,
        audio.len(),
        cuts.len() - 1
    );
    if origin_t < t {
        println!(
            "  starts {:.2} s before the requested time, at the preceding random-access point",
            (t - origin_t) as f64 / NS as f64
        );
    }
    Ok(())
}
