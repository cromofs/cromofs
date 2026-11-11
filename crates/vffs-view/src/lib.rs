//! Playback views of a VFFS volume (DESIGN §9).
//!
//! - [`Clip`]: a fragmented MP4 for one time range of a video stream, with
//!   optional audio from any log. Building a clip reads the range once to
//!   lay it out; afterwards any byte range is synthesized on demand from the
//!   log ([`Clip::read_at`]), so serving a file costs a small segment cache,
//!   not the file's size in memory.
//! - [`View`]: a by-time file tree of clips, `/<log>/<YYYY-MM-DD>/<HH>/<HH-MM-SS>.mp4`,
//!   for a FUSE mount or tools.

pub mod clip;
pub mod timefmt;
pub mod tree;

use std::sync::Arc;
use std::sync::OnceLock;

use vffs::format::StreamKind;
use vffs::{BlockDev, LogReader, SegCache, Volume};

pub use clip::{Clip, ClipInfo, ClipSpec};
pub use tree::{Attr, AudioSel, FileKey, Node, View, ViewConfig};

pub const NS: i64 = 1_000_000_000;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Vffs(#[from] vffs::Error),
    #[error("no log {0}")]
    NoLog(u16),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Unsupported(String),
    /// Data a clip refers to was reclaimed or became unreadable.
    #[error("recording no longer available (overwritten or unreadable)")]
    Gone,
}

pub type Result<T> = std::result::Result<T, Error>;

/// Per-log readers sharing one segment cache. Each log's index is built on
/// first use: a full build probes every segment header (seconds on a large card).
pub struct Logs<'a, D: BlockDev> {
    vol: &'a Volume<D>,
    cells: Vec<OnceLock<LogReader<'a, D>>>,
    cache: Arc<SegCache>,
}

impl<'a, D: BlockDev> Logs<'a, D> {
    /// `cache_segs`: segments kept in memory (each is one segment size).
    pub fn new(vol: &'a Volume<D>, cache_segs: usize) -> Self {
        Logs {
            vol,
            cells: (0..vol.superblock().logs.len()).map(|_| OnceLock::new()).collect(),
            cache: SegCache::new(cache_segs),
        }
    }

    pub fn volume(&self) -> &'a Volume<D> {
        self.vol
    }

    pub fn get(&self, log: u16) -> Result<&LogReader<'a, D>> {
        let cell = self.cells.get(log as usize).ok_or(Error::NoLog(log))?;
        if cell.get().is_none() {
            let mut rd = LogReader::open(self.vol, log)?;
            rd.set_cache(Some(self.cache.clone()));
            let _ = cell.set(rd);
        }
        Ok(cell.get().unwrap())
    }

    /// The reader for `log` if its index was already built.
    pub fn opened(&self, log: u16) -> Option<&LogReader<'a, D>> {
        self.cells.get(log as usize)?.get()
    }

    /// Catch up with the writer in every log opened so far. Returns whether
    /// any index changed.
    pub fn refresh(&mut self) -> Result<bool> {
        let mut changed = false;
        for c in &mut self.cells {
            if let Some(rd) = c.get_mut() {
                changed |= rd.refresh()?;
            }
        }
        Ok(changed)
    }

    /// The first video stream of a log (by its newest configs).
    pub fn video_stream(&self, log: u16) -> Result<Option<u8>> {
        Ok(self.get(log)?.latest_streams().into_iter().find(|(_, s)| s.kind == StreamKind::Video).map(|(id, _)| id))
    }

    /// The first log/stream whose newest config is audio, trying `first` first.
    pub fn find_audio(&self, first: u16) -> Result<Option<(u16, u8)>> {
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
