//! `cromo-sync TARGET --to DIR`: mirror a volume's closed segments into an
//! object store (SPEC §12). Opens the card read-only; run it next to the
//! recorder. Its only state is the bucket.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use cromo::{FileDev, MultiDev, Volume};
use cromo_sync::{DirStore, Step, SyncConfig, Uploader};

#[derive(Parser)]
#[command(name = "cromo-sync", about = "Mirror a CromoFS volume to an object store")]
struct Args {
    /// Device or image; the members of a multi-card volume separated by commas.
    target: PathBuf,
    /// Directory that holds the objects (a local mirror, or a mounted bucket).
    #[arg(long)]
    to: PathBuf,
    /// Key prefix under which the volume's objects go.
    #[arg(long, default_value = "")]
    prefix: String,
    /// Logs to upload, most urgent first, by name. Default: every log,
    /// `audio` and `sub` before the rest.
    #[arg(long, value_delimiter = ',')]
    order: Vec<String>,
    /// Upload rate limit in bits per second (e.g. 4M); 0: none.
    #[arg(long, default_value = "0", value_parser = parse_rate)]
    rate: u64,
    /// Upload what is closed now and exit, instead of following the recording.
    #[arg(long)]
    once: bool,
}

fn parse_rate(s: &str) -> Result<u64, String> {
    let (num, mul) = match s.chars().last() {
        Some('k' | 'K') => (&s[..s.len() - 1], 1_000),
        Some('m' | 'M') => (&s[..s.len() - 1], 1_000_000),
        Some('g' | 'G') => (&s[..s.len() - 1], 1_000_000_000),
        _ => (s, 1),
    };
    num.parse::<f64>().map(|v| (v * mul as f64) as u64).map_err(|e| e.to_string())
}

fn main() -> Result<()> {
    let a = Args::parse();
    let paths: Vec<PathBuf> = a.target.to_string_lossy().split(',').map(PathBuf::from).collect();
    let devs = paths
        .iter()
        .map(|p| FileDev::open(p, false).with_context(|| format!("opening {}", p.display())))
        .collect::<Result<Vec<_>>>()?;
    let vol = Volume::open(MultiDev::open(devs)?)?;
    let mut order = a.order.clone();
    if order.is_empty() {
        let names: Vec<&str> = vol.superblock().logs.iter().map(|l| l.name.as_str()).collect();
        let urgent = ["audio", "sub"];
        order.extend(urgent.iter().filter(|n| names.contains(n)).map(|n| n.to_string()));
        order.extend(names.iter().filter(|n| !urgent.contains(n)).map(|n| n.to_string()));
    }
    let cfg = SyncConfig { prefix: a.prefix.clone(), order, rate: a.rate / 8 };
    let store = DirStore::new(&a.to).with_context(|| format!("opening {}", a.to.display()))?;
    let mut up = Uploader::new(&vol, store, &cfg)?;
    let start = Instant::now();
    let mut reported = Instant::now();
    loop {
        match up.step(start.elapsed().as_nanos() as u64)? {
            Step::Uploaded { .. } => {}
            Step::Wait(ns) => std::thread::sleep(Duration::from_nanos(ns.min(1_000_000_000))),
            Step::Idle if a.once => break,
            Step::Idle | Step::Paused => std::thread::sleep(Duration::from_millis(500)),
        }
        if reported.elapsed() >= Duration::from_secs(10) {
            report(&vol, &up);
            reported = Instant::now();
        }
    }
    report(&vol, &up);
    Ok(())
}

fn report<D: cromo::BlockDev, S: cromo_sync::ObjectStore>(vol: &Volume<D>, up: &Uploader<D, S>) {
    for (l, s) in vol.superblock().logs.iter().zip(&up.stats().logs) {
        eprintln!(
            "  {}: {} segments ({} bytes) uploaded, {} waiting, {} lost before upload, {} bad",
            l.name, s.uploaded, s.bytes, s.backlog, s.lost_before_upload, s.bad_segments
        );
    }
}
