//! `cromo` command-line tool: mkfs, info, dump, synth, ingest, export, ls, record, health.

mod media;
mod record;
mod timefmt;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use cromo::format::{FType, Superblock, TrackInfo, TrackKind};
use cromo::{
    BlockDev, FileDev, Frame, MkfsOptions, MultiDev, Recorder, SegProbe, Volume, WriterConfig, mkfs, plan, scan_segment,
};

#[derive(Parser)]
#[command(name = "cromo", version, about = "CromoFS tools: format, inspect, record and export")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a CromoFS volume on a device or image file.
    Mkfs {
        /// Device (e.g. /dev/mmcblk0, /dev/rdisk4) or image file. Several,
        /// separated by commas, make one multi-card volume (a pool volume);
        /// every other command takes the same list as its TARGET.
        target: PathBuf,
        /// Create/resize an image file of this size (e.g. 1G). Files only.
        #[arg(long, value_parser = parse_size)]
        size: Option<u64>,
        /// Segment size; should equal the card's allocation unit (e.g. 4M).
        #[arg(long, default_value = "4M", value_parser = parse_size)]
        seg_size: u64,
        /// Commit pad unit.
        #[arg(long, default_value = "4K", value_parser = parse_size)]
        pad: u64,
        /// Log as NAME:WEIGHT; repeat for each log, in log-id order.
        /// Default: sub:39 main:58 audio:3. With --zone-size the weight is unused
        /// (and may be left out).
        #[arg(long = "log", value_parser = parse_log)]
        logs: Vec<(String, u32)>,
        /// Make a pool volume: the logs share zones of this size (e.g. 1G)
        /// instead of owning fixed ranges, and recorders set how much each
        /// keeps (`--retain`).
        #[arg(long, value_parser = parse_size)]
        zone_size: Option<u64>,
        /// Discard all log segments (FTL hint).
        #[arg(long)]
        discard: bool,
        /// Required to format a device node or overwrite an existing volume.
        #[arg(short, long)]
        force: bool,
        /// Show the layout without writing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show volume superblock and layout.
    Info { target: PathBuf },
    /// Rebuild lost superblocks from the copies in segment headers.
    ///
    /// For a volume that no longer mounts because both superblocks are gone
    /// (the start of the card was overwritten, or its first and last
    /// segments failed). Shows what it found; writes only with --write.
    RepairSb {
        target: PathBuf,
        /// Write the superblocks (default: only report).
        #[arg(long)]
        write: bool,
        /// Which volume to restore when several are found (0 = newest).
        #[arg(long, default_value_t = 0)]
        pick: usize,
        /// Write even if the volume still mounts, or several volumes were found.
        #[arg(short, long)]
        force: bool,
    },
    /// Record a synthetic video track (for testing the write path).
    Synth {
        target: PathBuf,
        #[arg(long, default_value_t = 1)]
        log: u16,
        /// Seconds of video to record.
        #[arg(long, default_value_t = 30)]
        seconds: u64,
        /// Average bitrate in bits/s (e.g. 8M).
        #[arg(long, default_value = "8M", value_parser = parse_rate)]
        bitrate: u64,
        #[arg(long, default_value_t = 30)]
        fps: u64,
        /// GOP length in seconds (keyframe interval).
        #[arg(long, default_value_t = 4)]
        gop: u64,
        /// Pool volumes: keep at least this much recorded footage of a log,
        /// as LOG:DURATION (e.g. `0:30d`; units s, m, h, d). Other logs share
        /// what is left. Repeat per log. Stays in force until changed.
        #[arg(long, value_parser = parse_retain)]
        retain: Vec<(u16, u64)>,
    },
    /// Record H.264/H.265 Annex B video (and optional AAC ADTS audio).
    ///
    /// Make inputs with ffmpeg, e.g.
    /// `ffmpeg -i in.mp4 -c:v copy -bsf:v h264_mp4toannexb -an v.h264 -vn -c:a copy a.aac`.
    /// B-frames are not supported (pts = dts); use an encoder with `-bf 0`.
    Ingest {
        target: PathBuf,
        /// Annex B elementary stream (.h264/.264 or .h265/.265/.hevc).
        #[arg(long)]
        video: PathBuf,
        #[arg(long, value_parser = parse_codec)]
        codec: Option<cromo_media::h26x::Codec>,
        #[arg(long, default_value_t = 30.0)]
        fps: f64,
        /// Log for the video (default: 1, "main").
        #[arg(long, default_value_t = 1)]
        log: u16,
        #[arg(long, default_value_t = 0)]
        track: u8,
        /// AAC in ADTS framing.
        #[arg(long)]
        audio: Option<PathBuf>,
        /// Log for audio (default: the volume's `audio` log, track 0; on a
        /// volume without one, log 0 track 1).
        #[arg(long, requires = "audio_track")]
        audio_log: Option<u16>,
        #[arg(long, requires = "audio_log")]
        audio_track: Option<u8>,
        /// Wall-clock time of the first frame (RFC 3339 or Unix seconds).
        /// Default: so that the recording ends now.
        #[arg(long)]
        start: Option<String>,
        /// Commit interval (plus a commit after each keyframe).
        #[arg(long, default_value_t = 1000)]
        commit_ms: u64,
    },
    /// Export a time range as raw streams (read-only): video as Annex B
    /// (.h264/.h265), audio as AAC in ADTS (.aac). For checking recordings;
    /// players get frames from the library (`cromo::Playhead`).
    Export {
        target: PathBuf,
        #[arg(long, default_value_t = 1)]
        log: u16,
        #[arg(long, default_value_t = 0)]
        track: u8,
        /// Start time: RFC 3339, Unix seconds, or relative to an epoch:
        /// `start`, `start+10`, `end-30`. Rounded down to a random-access point.
        #[arg(long, allow_hyphen_values = true)]
        at: String,
        /// Seconds to export.
        #[arg(long, default_value_t = 30.0)]
        duration: f64,
        /// Clock epoch (default: the latest one covering the time).
        #[arg(long)]
        epoch: Option<u32>,
        /// Audio source as LOG:TRACK (default: auto-detect AAC).
        #[arg(long, value_parser = parse_log_track, requires = "audio_out")]
        audio: Option<(u16, u8)>,
        /// Video output (Annex B).
        #[arg(short, long)]
        out: PathBuf,
        /// Also write the audio over the same time range (ADTS).
        #[arg(long)]
        audio_out: Option<PathBuf>,
    },
    /// List logs: tracks, clock epochs and their time ranges (builds the index).
    Ls { target: PathBuf },
    /// Card health: Micron CMD56 wear report (Linux, native SD slot, root).
    Health {
        /// The card's block device, e.g. /dev/mmcblk1.
        device: PathBuf,
        /// Print one JSON object instead of text.
        #[arg(long)]
        json: bool,
        /// Also hex-dump the 512-byte health block.
        #[arg(long)]
        dump: bool,
        /// Send the query even if the card isn't Micron's.
        #[arg(long)]
        force: bool,
    },
    /// Send a live MPEG-TS feed (stdin or --input) to a running `cromod`.
    ///
    /// Video streams map to --video NAME in input order, AAC to --audio
    /// NAME; the names are the daemon's track names.
    Publish {
        /// The daemon's socket, e.g. /run/cromo/cromo0.sock.
        socket: PathBuf,
        #[arg(long)]
        input: Option<PathBuf>,
        #[arg(long = "video")]
        video: Vec<String>,
        #[arg(long)]
        audio: Option<String>,
        /// Stop after this many seconds (0: until end of input or a signal).
        #[arg(long, default_value_t = 0)]
        duration: u64,
    },
    /// Record a live MPEG-TS feed (stdin or --input): the minimal recorder daemon.
    ///
    /// E.g. `ffmpeg -re -i … -c:v libx264 -bf 0 -c:a aac -f mpegts - | cromo record /dev/sdX`.
    /// Video tracks map to --video LOG:TRACK in input order (default: the
    /// first to log 1, the second to log 0); AAC to --audio (default: the
    /// `audio` log, track 0).
    /// Stops at end of input or on SIGINT/SIGTERM, committing what it has.
    /// SIGUSR1 (or SIGPWR on Linux) signals an imminent power failure: it
    /// commits what it has appended, writes nothing more and exits with an error.
    Record {
        target: PathBuf,
        /// TS file or FIFO (default: stdin).
        #[arg(long)]
        input: Option<PathBuf>,
        #[arg(long = "video", value_parser = parse_log_track)]
        video: Vec<(u16, u8)>,
        #[arg(long, value_parser = parse_log_track, conflicts_with = "no_audio")]
        audio: Option<(u16, u8)>,
        #[arg(long)]
        no_audio: bool,
        /// Commit interval (plus a commit after each keyframe).
        #[arg(long, default_value_t = 1000)]
        commit_ms: u64,
        /// Print a stats line every N seconds (0: only at the end).
        #[arg(long, default_value_t = 60)]
        stats_secs: u64,
        /// Append one JSON object per stats line to this file.
        #[arg(long)]
        stats_file: Option<PathBuf>,
        /// Stop after N seconds (0: run until end of input or a signal).
        #[arg(long, default_value_t = 0)]
        duration: u64,
        /// Check card wear (CMD56, native SD cards only) every N seconds; 0 turns it off.
        #[arg(long, default_value_t = 3600)]
        health_secs: u64,
        /// Pool volumes: keep at least this much recorded footage of a log,
        /// as LOG:DURATION (e.g. `0:30d`; units s, m, h, d). Other logs share
        /// what is left. Repeat per log. Stays in force until changed.
        #[arg(long, value_parser = parse_retain)]
        retain: Vec<(u16, u64)>,
    },
    /// Inspect segments of a log (read-only).
    Dump {
        target: PathBuf,
        #[arg(long, default_value_t = 0)]
        log: u16,
        /// Show one segment in detail (header, records, summary).
        #[arg(long)]
        seg: Option<u32>,
        /// Max records to print with --seg.
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
}

fn main() -> Result<()> {
    // Rust ignores SIGPIPE, so `cromo view … | head` would panic on a closed
    // stdout. Restore the default: exit quietly like other CLI tools.
    #[cfg(unix)]
    // SAFETY: called before any threads start; SIG_DFL is a valid disposition.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    match Cli::parse_from(multicall_args(std::env::args_os())).cmd {
        Cmd::Mkfs { target, size, seg_size, pad, logs, zone_size, discard, force, dry_run } => {
            cmd_mkfs(&target, size, seg_size, pad, logs, zone_size, discard, force, dry_run)
        }
        Cmd::Info { target } => cmd_info(&target),
        Cmd::RepairSb { target, write, pick, force } => cmd_repair_sb(&target, write, pick, force),
        Cmd::Synth { target, log, seconds, bitrate, fps, gop, retain } => {
            cmd_synth(&target, log, seconds, bitrate, fps, gop, &retain)
        }
        Cmd::Dump { target, log, seg, limit } => cmd_dump(&target, log, seg, limit),
        Cmd::Ingest { target, video, codec, fps, log, track, audio, audio_log, audio_track, start, commit_ms } => {
            let start_ns =
                start.map(|s| timefmt::parse_abs(&s).with_context(|| format!("bad --start '{s}'"))).transpose()?;
            media::ingest(media::IngestArgs {
                target: &target,
                video: &video,
                codec,
                fps,
                log,
                track,
                audio: audio.as_deref(),
                audio_dest: audio_log.zip(audio_track),
                start_ns,
                commit_ms,
            })
        }
        Cmd::Export { target, log, track, at, duration, epoch, audio, out, audio_out } => {
            media::export(media::ExportArgs {
                target: &target,
                log,
                track,
                at: &at,
                duration_ns: (duration * 1e9) as i64,
                epoch,
                audio,
                out: &out,
                audio_out: audio_out.as_deref(),
            })
        }
        Cmd::Ls { target } => media::ls(&target),
        Cmd::Health { device, json, dump, force } => cmd_health(&device, json, dump, force),
        Cmd::Publish { socket, input, video, audio, duration } => record::publish(record::PublishArgs {
            socket: &socket,
            input: input.as_deref(),
            video,
            audio,
            duration_s: duration,
        }),
        Cmd::Record {
            target,
            input,
            video,
            audio,
            no_audio,
            commit_ms,
            stats_secs,
            stats_file,
            duration,
            health_secs,
            retain,
        } => record::record(record::RecordArgs {
            no_audio,
            target: &target,
            input: input.as_deref(),
            video,
            audio,
            commit_ms,
            stats_secs,
            stats_file,
            duration_s: duration,
            health_secs,
            retain,
        }),
    }
}

/// Multi-call binary: run as `mkfs.<type>` (a link to this binary), act as
/// the `mkfs` subcommand. Linux `mkfs -t <type> …` runs `mkfs.<type> …`.
fn multicall_args(args: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut args: Vec<OsString> = args.into_iter().collect();
    let as_mkfs = args
        .first()
        .and_then(|a| Path::new(a).file_name())
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("mkfs."));
    if as_mkfs {
        args.insert(1, "mkfs".into());
    }
    args
}

#[allow(clippy::too_many_arguments)]
fn cmd_mkfs(
    target: &Path,
    size: Option<u64>,
    seg_size: u64,
    pad: u64,
    logs: Vec<(String, u32)>,
    zone_size: Option<u64>,
    discard: bool,
    force: bool,
    dry_run: bool,
) -> Result<()> {
    let mut opt = MkfsOptions::new(random_uuid(), now_ns());
    opt.seg_size = u32::try_from(seg_size).context("seg-size too large")?;
    opt.pad_unit = u32::try_from(pad).context("pad too large")?;
    opt.discard = discard;
    if !logs.is_empty() {
        opt.logs = logs;
    }
    if let Some(z) = zone_size {
        if z == 0 || z % seg_size != 0 {
            bail!("--zone-size must be a multiple of the segment size");
        }
        opt.zone_segs = u32::try_from(z / seg_size).context("zone-size too large")?;
    }

    let paths = target_paths(target);
    if dry_run {
        let sizes = paths
            .iter()
            .map(|p| {
                Ok(match size {
                    Some(s) => s,
                    None => FileDev::open(p, false)?.size(),
                })
            })
            .collect::<Result<Vec<u64>>>()?;
        match sizes.as_slice() {
            [bytes] => print_sb(&plan(*bytes, &opt)?),
            _ => print_sb(&cromo::plan_multi(&sizes, &opt)?[0]),
        }
        return Ok(());
    }

    let mut devs = Vec::new();
    for target in &paths {
        let dev = match size {
            Some(s) => {
                if target.exists() && !std::fs::metadata(target)?.is_file() {
                    bail!("--size is only valid for image files");
                }
                if target.exists() && !force {
                    bail!("{} exists; use --force to overwrite", target.display());
                }
                FileDev::create_image(target, s)?
            }
            None => FileDev::open(target, true).with_context(|| format!("opening {}", target.display()))?,
        };
        if dev.is_device() && !force {
            bail!("{} is a device node; this will destroy its contents. Re-run with --force.", target.display());
        }
        if !force && MultiDev::open(vec![&dev]).is_ok_and(|d| Volume::open(d).is_ok()) {
            bail!("{} already holds a CromoFS volume; use --force to reformat", target.display());
        }
        devs.push(dev);
    }
    let sb = match devs.as_slice() {
        [dev] => mkfs(dev, &opt)?,
        // Several targets: one multi-card volume (a pool volume).
        _ => cromo::mkfs_multi(&devs, &opt)?.swap_remove(0),
    };
    println!("Formatted {}", target.display());
    print_sb(&sb);
    Ok(())
}

/// The member devices a TARGET names: one path, or several separated by
/// commas (a multi-card volume).
pub(crate) fn target_paths(target: &Path) -> Vec<PathBuf> {
    target.to_string_lossy().split(',').filter(|s| !s.is_empty()).map(PathBuf::from).collect()
}

/// Open TARGET: a device or image, or the members of a multi-card volume.
/// A single device opens as a one-member [`MultiDev`], which behaves as
/// the device.
pub(crate) fn open_target(target: &Path, write: bool) -> Result<MultiDev<FileDev>> {
    let devs = target_paths(target)
        .iter()
        .map(|p| FileDev::open(p, write).with_context(|| format!("opening {}", p.display())))
        .collect::<Result<Vec<_>>>()?;
    Ok(MultiDev::open(devs)?)
}

fn cmd_info(target: &Path) -> Result<()> {
    let vol = Volume::open(open_target(target, false)?)?;
    println!("Superblock: {:?}", vol.sb_source());
    print_sb(vol.superblock());
    let sb = vol.superblock();
    for (i, (m, st)) in sb.members.iter().zip(vol.member_states()).enumerate() {
        println!(
            "  member {i}: {}, zones {}..{}, {}",
            fmt_bytes(m.dev_bytes),
            m.first_seg / sb.zone_segs,
            (m.first_seg + m.nsegs) / sb.zone_segs,
            match st {
                cromo::MemberState::Ok => "present",
                cromo::MemberState::ReadOnly => "read-only",
                cromo::MemberState::Missing => "MISSING",
            }
        );
    }
    if vol.is_pool() {
        // Who holds what, from one header per zone.
        let t = cromo::ZoneTable::probe(&vol)?;
        let zone = t.zone_segs as u64 * vol.superblock().seg_size as u64;
        for l in &vol.superblock().logs {
            let zs = t.zones_of(l.log_id);
            let policy = match zs.last().map(|(_, z)| z.policy) {
                Some(cromo::format::Policy::Guaranteed { retain_ns }) => {
                    format!("guaranteed {}", fmt_dur(retain_ns))
                }
                Some(cromo::format::Policy::BestEffort { weight, min_zones }) => {
                    format!("best effort (weight {weight}, at least {min_zones} zones)")
                }
                None => "never written".into(),
            };
            println!(
                "  log {} '{}': {} zones (up to {}), {policy}",
                l.log_id,
                l.name,
                zs.len(),
                fmt_bytes(zs.len() as u64 * zone)
            );
        }
        // Zones on a missing member are unknown, not free.
        let states = vol.member_states();
        let present = |z: usize| {
            let m = sb.locate(z as u32 * sb.zone_segs).map_or(0, |(m, _)| m);
            !sb.is_multi() || states[m] != cromo::MemberState::Missing
        };
        let free = (0..t.zones.len()).filter(|&z| t.zones[z].is_none() && present(z)).count();
        println!("  free zones  {free}");
        let unknown = (0..t.zones.len()).filter(|&z| !present(z)).count();
        if unknown > 0 {
            println!("  on missing members  {unknown} zones");
        }
    }
    Ok(())
}

fn cmd_repair_sb(target: &Path, write: bool, pick: usize, force: bool) -> Result<()> {
    let dev = FileDev::open(target, write).with_context(|| format!("opening {}", target.display()))?;
    let mounts = Volume::open(&dev).is_ok();
    if mounts {
        println!("{} still has a valid superblock.", target.display());
    }
    let found = cromo::find_superblocks(&dev);
    if found.is_empty() {
        bail!("no superblock copy found: the volume was never written, or this is not a CromoFS device");
    }
    for (i, c) in found.iter().enumerate() {
        println!("[{i}] found in {} segment headers:", c.found);
        print_sb(&c.sb);
    }
    if !write {
        println!("Nothing written. Re-run with --write to restore [{pick}].");
        return Ok(());
    }
    let c = found.get(pick).with_context(|| format!("no candidate {pick}"))?;
    if (mounts || found.len() > 1) && !force {
        bail!("refusing without --force: the volume still mounts, or more than one volume was found");
    }
    cromo::write_superblocks(&dev, c)?;
    println!("Superblocks restored from candidate [{pick}].");
    Ok(())
}

fn fmt_dur(ns: u64) -> String {
    let s = ns as f64 / 1e9;
    match s {
        s if s >= 86_400.0 => format!("{:.1} d", s / 86_400.0),
        s if s >= 3600.0 => format!("{:.1} h", s / 3600.0),
        s if s >= 60.0 => format!("{:.1} min", s / 60.0),
        s => format!("{s:.1} s"),
    }
}

/// Apply `--retain LOG:DURATION` options to a recorder.
pub(crate) fn apply_retain<D: BlockDev>(rec: &mut Recorder<D>, retain: &[(u16, u64)]) -> Result<()> {
    for &(log, retain_ns) in retain {
        rec.set_policy(log, cromo::format::Policy::Guaranteed { retain_ns })
            .with_context(|| format!("--retain for log {log}"))?;
    }
    Ok(())
}

fn print_sb(sb: &Superblock) {
    let seg = sb.seg_size as u64;
    println!("  uuid        {}", fmt_uuid(&sb.vol_uuid));
    println!("  device      {} ({})", fmt_bytes(sb.dev_bytes), sb.dev_bytes);
    println!("  segment     {} × {}", fmt_bytes(seg), sb.total_segs());
    println!("  pad unit    {}", fmt_bytes(sb.pad_unit as u64));
    println!("  created     {} ns since epoch", sb.created_ns);
    if sb.is_pool() {
        let zone = sb.zone_segs as u64 * seg;
        println!("  pool        {} zones of {} ({} segments)", sb.nzones(), fmt_bytes(zone), sb.zone_segs);
        println!("  logs (sharing the pool):");
        for l in &sb.logs {
            println!("    [{}] {}", l.log_id, l.name);
        }
        return;
    }
    println!("  logs:");
    for l in &sb.logs {
        println!(
            "    [{}] {:<12} segs {:>7}..{:<7} ({} segs, {})",
            l.log_id,
            l.name,
            l.first_seg,
            l.first_seg as u64 + l.nsegs as u64,
            l.nsegs,
            fmt_bytes(l.nsegs as u64 * seg)
        );
    }
}

fn cmd_dump(target: &Path, log: u16, seg: Option<u32>, limit: usize) -> Result<()> {
    let vol = Volume::open(open_target(target, false)?)?;
    let l = vol.log(log)?.clone();
    let nsegs = vol.idx_space(log)?;
    match seg {
        None => {
            let (mut cur, mut none, mut err) = (0u32, 0u32, 0u32);
            println!(
                "log {} '{}': {} segments{}",
                l.log_id,
                l.name,
                nsegs,
                if vol.is_pool() { " in the pool" } else { "" }
            );
            for i in 0..nsegs {
                match vol.probe(log, i)? {
                    SegProbe::Cur(h) => {
                        cur += 1;
                        println!("  seg {:>7}  seq {:>10}  epoch {:>3}  t_first {}", i, h.seg_seq, h.epoch, h.t_first);
                    }
                    SegProbe::None => none += 1,
                    SegProbe::Err(e) => {
                        err += 1;
                        println!("  seg {i:>7}  I/O error: {e}");
                    }
                }
            }
            println!("current: {cur}, empty/stale: {none}, errors: {err}");
        }
        Some(i) => {
            let h = match vol.probe(log, i)? {
                SegProbe::Cur(h) => h,
                SegProbe::None => {
                    println!("segment {i}: no current header");
                    return Ok(());
                }
                SegProbe::Err(e) => bail!("segment {i}: {e}"),
            };
            println!("segment {i}: {h:#?}");
            let buf = vol.read_segment(log, i)?;
            let scan = scan_segment(&buf, h.seg_seq);
            println!("records: {} (end {} / stop {:?})", scan.records.len(), scan.end, scan.stop);
            for r in scan.records.iter().take(limit) {
                let h = &r.hdr;
                println!(
                    "  @{:<9} #{:<6} s{:<3} {:<6?} len {:<8} pts {:<12} t_key {} flags {:#x}",
                    r.offset, h.rec_idx, h.track_id, h.ftype, h.len, h.pts, h.t_key, h.flags
                );
            }
            if scan.records.len() > limit {
                println!("  … {} more", scan.records.len() - limit);
            }
            match vol.read_summary(log, i, h.seg_seq, h.crc)? {
                Some(s) => println!(
                    "summary: {} recs, {} RAPs, t_last {}, truncated {}",
                    s.nrecs,
                    s.raps.len(),
                    s.t_last,
                    s.is_truncated()
                ),
                None => println!("summary: none (open or torn segment)"),
            }
        }
    }
    Ok(())
}

fn cmd_synth(
    target: &Path,
    log: u16,
    seconds: u64,
    bitrate: u64,
    fps: u64,
    gop: u64,
    retain: &[(u16, u64)],
) -> Result<()> {
    if fps == 0 || gop == 0 {
        bail!("fps and gop must be > 0");
    }
    let mut rec = Recorder::open(Volume::open(open_target(target, true)?)?, WriterConfig::default())?;
    apply_retain(&mut rec, retain)?;
    let before = rec.position(log).context("no such log")?;
    rec.set_track(
        log,
        0,
        TrackInfo {
            kind: TrackKind::Video,
            codec: *b"avc1",
            timebase_num: 1,
            timebase_den: 90_000,
            width: 1920,
            height: 1080,
            sample_rate: 0,
            channels: 0,
            extradata: vec![],
        },
    )?;
    // Keyframes are 10x a P-frame; sizes chosen so the average hits `bitrate`.
    let gop_frames = gop * fps;
    let unit = bitrate / 8 * gop / (gop_frames + 9);
    let key = vec![0xA5u8; (unit * 10) as usize];
    let p = vec![0x5Au8; unit as usize];
    let start = std::time::Instant::now();
    let wall0 = now_ns() as i64;
    let mut max_commit = std::time::Duration::ZERO;
    for i in 0..seconds * fps {
        let ftype = if i % gop_frames == 0 {
            FType::Key
        } else if i % fps == 0 {
            FType::SeekP
        } else {
            FType::Other
        };
        let data = if ftype == FType::Key { &key } else { &p };
        let pts = (i * 90_000 / fps) as i64;
        rec.append(
            log,
            &Frame { track_id: 0, ftype, pts, dts: pts, wall_ns: wall0 + (i * 1_000_000_000 / fps) as i64, data },
        )?;
        if i % fps == fps - 1 {
            let t = std::time::Instant::now();
            rec.commit()?;
            max_commit = max_commit.max(t.elapsed());
        }
    }
    rec.commit()?;
    let el = start.elapsed();
    let s = rec.stats(log);
    let after = rec.position(log).unwrap();
    println!(
        "recorded {seconds} s @ {} Mb/s in {:.2} s ({:.1}x realtime)",
        bitrate as f64 / 1e6,
        el.as_secs_f64(),
        seconds as f64 / el.as_secs_f64()
    );
    println!(
        "  frames {}  payload {}  device {}  host WAF {:.4}",
        s.frames,
        fmt_bytes(s.payload_bytes),
        fmt_bytes(s.device_bytes),
        s.waf()
    );
    println!(
        "  pad {}  segments closed {}  commits {}  max commit {:.1} ms",
        fmt_bytes(s.pad_bytes),
        s.segments_closed,
        s.commits,
        max_commit.as_secs_f64() * 1e3
    );
    println!("  position before {:?}", before);
    println!("  position after  {:?}", after);
    Ok(())
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let digits_end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num, suf) = s.split_at(digits_end);
    let n: u64 = num.parse().map_err(|_| format!("bad size '{s}'"))?;
    let mult: u64 = match suf.trim().to_ascii_uppercase().trim_end_matches("IB").trim_end_matches('B') {
        "" => 1,
        "K" => 1 << 10,
        "M" => 1 << 20,
        "G" => 1 << 30,
        "T" => 1 << 40,
        _ => return Err(format!("bad size suffix in '{s}'")),
    };
    n.checked_mul(mult).ok_or_else(|| format!("size overflow '{s}'"))
}

/// Bits per second with optional decimal K/M/G suffix (e.g. "8M", "500K").
fn parse_rate(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let (num, mult) = match s.chars().last().map(|c| c.to_ascii_uppercase()) {
        Some('K') => (&s[..s.len() - 1], 1_000),
        Some('M') => (&s[..s.len() - 1], 1_000_000),
        Some('G') => (&s[..s.len() - 1], 1_000_000_000),
        _ => (s, 1),
    };
    let n: f64 = num.parse().map_err(|_| format!("bad rate '{s}'"))?;
    Ok((n * mult as f64) as u64)
}

/// `LOG:DURATION`, e.g. `0:30d`, `1:12h`, `0:90` (seconds).
fn parse_retain(s: &str) -> Result<(u16, u64), String> {
    let (l, d) = s.split_once(':').ok_or("expected LOG:DURATION")?;
    let d = d.trim();
    let (num, unit) = match d.chars().last() {
        Some('s') => (&d[..d.len() - 1], 1.0),
        Some('m') => (&d[..d.len() - 1], 60.0),
        Some('h') => (&d[..d.len() - 1], 3600.0),
        Some('d') => (&d[..d.len() - 1], 86_400.0),
        _ => (d, 1.0),
    };
    let n: f64 = num.parse().map_err(|_| format!("bad duration '{d}'"))?;
    if !n.is_finite() || n <= 0.0 {
        return Err(format!("bad duration '{d}'"));
    }
    Ok((l.parse().map_err(|_| "bad log")?, (n * unit * 1e9) as u64))
}

fn parse_log(s: &str) -> Result<(String, u32), String> {
    let (name, w) = s.split_once(':').unwrap_or((s, "1"));
    let w: u32 = w.parse().map_err(|_| "bad weight")?;
    if name.is_empty() || name.len() > cromo::format::LOG_NAME_LEN {
        return Err("bad log name".into());
    }
    Ok((name.to_owned(), w))
}

fn random_uuid() -> [u8; 16] {
    // Avoid an RNG dependency in the CLI: read the OS RNG.
    let mut u = [0u8; 16];
    let f = std::fs::File::open("/dev/urandom").expect("open /dev/urandom");
    std::io::Read::read_exact(&mut &f, &mut u).expect("read /dev/urandom");
    u[6] = (u[6] & 0x0f) | 0x40; // RFC 4122 v4
    u[8] = (u[8] & 0x3f) | 0x80;
    u
}

fn parse_codec(s: &str) -> Result<cromo_media::h26x::Codec, String> {
    match s.to_ascii_lowercase().as_str() {
        "h264" | "avc" => Ok(cromo_media::h26x::Codec::H264),
        "h265" | "hevc" => Ok(cromo_media::h26x::Codec::H265),
        _ => Err("expected h264 or h265".into()),
    }
}

fn parse_log_track(s: &str) -> Result<(u16, u8), String> {
    let (l, st) = s.split_once(':').ok_or("expected LOG:TRACK")?;
    Ok((l.parse().map_err(|_| "bad log")?, st.parse().map_err(|_| "bad track")?))
}

pub(crate) fn now_ns() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

fn fmt_uuid(u: &[u8; 16]) -> String {
    let h: String = u.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

fn fmt_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{b} B") } else { format!("{v:.1} {}", U[i]) }
}

fn cmd_health(dev: &Path, json: bool, dump: bool, force: bool) -> Result<()> {
    let (id, h) = cromo_health::query(dev, force).with_context(|| format!("health query on {}", dev.display()))?;
    if json {
        println!(
            "{{\"device\":{:?},\"mid\":{},\"oem\":{:?},\"name\":{:?},\"date\":{:?},\"qlc_used_pct\":{},\"slc_used_pct\":{},\"level\":\"{}\"}}",
            dev.display().to_string(),
            id.mid,
            id.oem,
            id.name,
            id.date,
            h.qlc_used_pct,
            h.slc_used_pct,
            h.level()
        );
    } else {
        println!("card    {} {} (MID 0x{:02x}, OEM {}), made {}", dev.display(), id.name, id.mid, id.oem, id.date);
        if let Some(au) = id.preferred_erase_size {
            println!("AU      {} KiB (preferred erase size)", au / 1024);
        }
        println!("QLC     {:3} % of rated P/E cycles used (user data)", h.qlc_used_pct);
        println!("SLC     {:3} % used (firmware, cache)", h.slc_used_pct);
        println!(
            "status  {} (warn at {} %, critical at {} %, read-only at 100 %)",
            h.level(),
            cromo_health::WARN_PCT,
            cromo_health::CRITICAL_PCT
        );
    }
    if dump {
        for (i, row) in h.raw.chunks(16).enumerate() {
            let hex: Vec<String> = row.iter().map(|b| format!("{b:02x}")).collect();
            eprintln!("{:03}: {}", i * 16, hex.join(" "));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn mkfs_link_runs_mkfs() {
        let a = multicall_args(args(&["/usr/local/sbin/mkfs.cromofs", "-f", "/dev/mmcblk0"]));
        assert_eq!(a, args(&["/usr/local/sbin/mkfs.cromofs", "mkfs", "-f", "/dev/mmcblk0"]));
        match Cli::try_parse_from(a).unwrap().cmd {
            Cmd::Mkfs { target, force, .. } => {
                assert_eq!(target, Path::new("/dev/mmcblk0"));
                assert!(force);
            }
            _ => panic!("not mkfs"),
        }
    }

    #[test]
    fn plain_binary_is_unchanged() {
        for argv0 in ["cromo", "/usr/bin/cromo", "./target/release/cromo", "mkfs"] {
            let a = args(&[argv0, "info", "x.img"]);
            assert_eq!(multicall_args(a.clone()), a);
        }
    }
}
