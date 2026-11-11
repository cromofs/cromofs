//! `vffs` command-line tool: mkfs, info, dump.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use vffs::format::Superblock;
use vffs::{BlockDev, FileDev, MkfsOptions, SegProbe, Volume, mkfs, plan, scan_segment};

#[derive(Parser)]
#[command(name = "vffs", version, about = "VFFS — Video Flash Filesystem tools")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a VFFS volume on a device or image file.
    Mkfs {
        /// Device (e.g. /dev/mmcblk0, /dev/rdisk4) or image file.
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
        /// Default: sub:41 main:59.
        #[arg(long = "log", value_parser = parse_log)]
        logs: Vec<(String, u32)>,
        /// Discard all log segments (FTL hint).
        #[arg(long)]
        discard: bool,
        /// Required to format a device node or overwrite an existing volume.
        #[arg(long)]
        force: bool,
        /// Show the layout without writing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show volume superblock and layout.
    Info { target: PathBuf },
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
    match Cli::parse().cmd {
        Cmd::Mkfs { target, size, seg_size, pad, logs, discard, force, dry_run } => {
            cmd_mkfs(&target, size, seg_size, pad, logs, discard, force, dry_run)
        }
        Cmd::Info { target } => cmd_info(&target),
        Cmd::Dump { target, log, seg, limit } => cmd_dump(&target, log, seg, limit),
    }
}

#[allow(clippy::too_many_arguments)]
fn cmd_mkfs(
    target: &Path,
    size: Option<u64>,
    seg_size: u64,
    pad: u64,
    logs: Vec<(String, u32)>,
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

    if dry_run {
        let bytes = match size {
            Some(s) => s,
            None => FileDev::open(target, false)?.size(),
        };
        print_sb(&plan(bytes, &opt)?);
        return Ok(());
    }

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
    if !force && Volume::open(&dev).is_ok() {
        bail!("{} already holds a VFFS volume; use --force to reformat", target.display());
    }
    let sb = mkfs(&dev, &opt)?;
    println!("Formatted {}", target.display());
    print_sb(&sb);
    Ok(())
}

fn cmd_info(target: &Path) -> Result<()> {
    let dev = FileDev::open(target, false).with_context(|| format!("opening {}", target.display()))?;
    let vol = Volume::open(dev)?;
    println!("Superblock: {:?}", vol.sb_source());
    print_sb(vol.superblock());
    Ok(())
}

fn print_sb(sb: &Superblock) {
    let seg = sb.seg_size as u64;
    println!("  uuid        {}", fmt_uuid(&sb.vol_uuid));
    println!("  device      {} ({})", fmt_bytes(sb.dev_bytes), sb.dev_bytes);
    println!("  segment     {} × {}", fmt_bytes(seg), sb.total_segs());
    println!("  pad unit    {}", fmt_bytes(sb.pad_unit as u64));
    println!("  created     {} ns since epoch", sb.created_ns);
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
    let dev = FileDev::open(target, false).with_context(|| format!("opening {}", target.display()))?;
    let vol = Volume::open(dev)?;
    let l = vol.log(log)?.clone();
    match seg {
        None => {
            let (mut cur, mut none, mut err) = (0u32, 0u32, 0u32);
            println!("log {} '{}': {} segments", l.log_id, l.name, l.nsegs);
            for i in 0..l.nsegs {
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
                    r.offset, h.rec_idx, h.stream_id, h.ftype, h.len, h.pts, h.t_key, h.flags
                );
            }
            if scan.records.len() > limit {
                println!("  … {} more", scan.records.len() - limit);
            }
            match vol.read_summary(log, i, h.seg_seq)? {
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

fn parse_log(s: &str) -> Result<(String, u32), String> {
    let (name, w) = s.split_once(':').ok_or("expected NAME:WEIGHT")?;
    let w: u32 = w.parse().map_err(|_| "bad weight")?;
    if name.is_empty() || name.len() > vffs::format::LOG_NAME_LEN {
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

fn now_ns() -> u64 {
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
