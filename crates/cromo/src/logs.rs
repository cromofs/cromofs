//! Per-log readers sharing one segment cache.

use std::sync::{Arc, OnceLock};

use cromo_format::TrackKind;

use crate::dev::BlockDev;
use crate::index::LogReader;
use crate::reader::SegCache;
use crate::volume::{Error, Result, Volume};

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
        let cell = self.cells.get(log as usize).ok_or_else(|| Error::InvalidArgument(format!("no log {log}")))?;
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
        // Pool volumes: one zone-table probe serves every log.
        let table = if self.vol.is_pool() { Some(crate::pool::ZoneTable::probe(self.vol)?) } else { None };
        for c in &mut self.cells {
            if let Some(rd) = c.get_mut() {
                changed |= rd.refresh_in(table.as_ref())?;
            }
        }
        Ok(changed)
    }

    /// The first video track of a log (by its newest configs).
    pub fn video_track(&self, log: u16) -> Result<Option<u8>> {
        Ok(self.get(log)?.latest_tracks().into_iter().find(|(_, s)| s.kind == TrackKind::Video).map(|(id, _)| id))
    }

    /// The first log/track whose newest config is audio, trying `first` first.
    pub fn find_audio(&self, first: u16) -> Result<Option<(u16, u8)>> {
        let mut order: Vec<u16> = vec![first];
        order.extend((0..self.cells.len() as u16).filter(|&l| l != first));
        for l in order {
            if let Some((id, _)) = self.get(l)?.latest_tracks().into_iter().find(|(_, s)| s.kind == TrackKind::Audio) {
                return Ok(Some((l, id)));
            }
        }
        Ok(None)
    }
}
