//! The uploader (R12.3–R12.7): copies closed segments to the object store,
//! verbatim, in priority order, as fast as its rate allows.
//!
//! It only reads the card. Its state is the bucket: the newest segment
//! object of each log says where to go on, so a crash at any point just
//! repeats an object with the same key and the same bytes.

use std::io;

use cromo::{BlockDev, LogIndex, ScanStop, Volume, scan_segment_padded};
use cromo_format::{BLOCK_SIZE, SegHeader, Summary, hdr_crc_of, summary_off};

use crate::chunk::{self, CHUNK_SEGS, Entry};
use crate::keys;
use crate::store::ObjectStore;

#[derive(Debug, Clone)]
pub struct SyncConfig {
    /// Key prefix in the bucket.
    pub prefix: String,
    /// Log names, most urgent first (R12.5). Logs not named are not uploaded.
    pub order: Vec<String>,
    /// Upload rate limit, bytes per second; 0: none.
    pub rate: u64,
}

/// What one [`Uploader::step`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Uploaded {
        log: u16,
        seq: u64,
        bytes: u64,
    },
    /// The rate limit allows the next segment in this many nanoseconds.
    Wait(u64),
    /// Paused by the application (live viewing has the uplink).
    Paused,
    /// Nothing closed is waiting.
    Idle,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogStats {
    pub uploaded: u64,
    pub bytes: u64,
    /// Segments the card reclaimed before they were uploaded (R12.6).
    pub lost_before_upload: u64,
    /// Segments that failed verification and were not uploaded (R12.4).
    pub bad_segments: u64,
    /// Closed segments waiting, as of the log's last look at the card.
    pub backlog: u64,
    pub chunks: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncStats {
    /// Index = log id.
    pub logs: Vec<LogStats>,
    /// `(log, seg_seq)` of segments that failed verification.
    pub bad: Vec<(u16, u64)>,
}

struct LogState {
    name: String,
    /// The next `seg_seq` to upload.
    next: u64,
    /// The bucket held segments of this log, or we have uploaded some:
    /// from then on a segment that vanishes before upload is a loss.
    started: bool,
    /// Entries of the index chunk being filled, and its first `seg_seq`.
    pending: Vec<Entry>,
    chunk_first: u64,
    index: Option<LogIndex>,
}

struct Bucket {
    rate: u64,
    burst: f64,
    tokens: f64,
    last_ns: u64,
}

impl Bucket {
    /// Take `n` bytes at `now`; or how long until they are there.
    fn take(&mut self, n: u64, now_ns: u64) -> Result<(), u64> {
        if self.rate == 0 {
            return Ok(());
        }
        let dt = now_ns.saturating_sub(self.last_ns) as f64 / 1e9;
        self.last_ns = self.last_ns.max(now_ns);
        self.tokens = (self.tokens + dt * self.rate as f64).min(self.burst);
        if self.tokens >= n as f64 {
            self.tokens -= n as f64;
            Ok(())
        } else {
            Err(((n as f64 - self.tokens) / self.rate as f64 * 1e9).ceil() as u64)
        }
    }
}

/// Why a segment read from the card is not uploaded.
enum Reject {
    /// The card has reused the segment: its header carries another `seg_seq`.
    Reclaimed,
    Bad,
}

pub struct Uploader<'v, D: BlockDev, S: ObjectStore> {
    vol: &'v Volume<D>,
    store: S,
    vol_key: String,
    /// Log ids in upload order.
    order: Vec<u16>,
    logs: Vec<LogState>,
    bucket: Bucket,
    paused: bool,
    stats: SyncStats,
}

impl<'v, D: BlockDev, S: ObjectStore> Uploader<'v, D, S> {
    /// Read from the bucket where each log's upload stands (R12.3). Writes
    /// the superblock object if it is not there.
    pub fn new(vol: &'v Volume<D>, store: S, cfg: &SyncConfig) -> io::Result<Self> {
        let sb = vol.superblock();
        let vol_key = keys::volume(&cfg.prefix, &sb.vol_uuid);
        let mut order = Vec::new();
        for name in &cfg.order {
            let l = sb.logs.iter().find(|l| &l.name == name);
            let l = l.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("no log named {name:?}")))?;
            if !order.contains(&l.log_id) {
                order.push(l.log_id);
            }
        }
        let sb_key = keys::superblock(&vol_key);
        if store.get_range(&sb_key, 0, 1)?.is_none() {
            let block = sb.encode().map_err(io::Error::other)?;
            store.put(&sb_key, &block[..])?;
        }
        let seg_size = sb.seg_size;
        let mut logs = Vec::new();
        for l in &sb.logs {
            let prefix = keys::seg_prefix(&vol_key, &l.name);
            let newest = store.last(&prefix)?.as_deref().and_then(keys::seq_of);
            let next = newest.map_or(1, |s| s + 1);
            let mut st = LogState {
                name: l.name.clone(),
                next,
                started: newest.is_some(),
                pending: Vec::new(),
                chunk_first: chunk::first_of(next),
                index: None,
            };
            // The chunk that covers the newest uploaded segment may not have
            // been written (a crash between the object and its chunk), or is
            // still being filled: take its entries from the objects.
            if let Some(newest) = newest {
                let first = chunk::first_of(newest);
                if store.get_range(&keys::idx(&vol_key, &l.name, first), 0, 1)?.is_none() {
                    st.chunk_first = first;
                    let after = keys::seg(&vol_key, &l.name, first - 1);
                    for key in store.list(&prefix, &after, CHUNK_SEGS as usize)? {
                        let Some(seq) = keys::seq_of(&key).filter(|s| *s < first + CHUNK_SEGS) else { break };
                        let head = store.get_range(&key, 0, BLOCK_SIZE)?.unwrap_or_default();
                        let tail = store.get_range(&key, summary_off(seg_size) as u64, BLOCK_SIZE)?.unwrap_or_default();
                        if let (Ok(h), Ok(sum)) = (SegHeader::decode(&head), Summary::decode(&tail)) {
                            if h.seg_seq == seq {
                                st.pending.push(Entry::new(&h, hdr_crc_of(&head), &sum));
                            }
                        }
                    }
                }
            }
            logs.push(st);
        }
        let burst = (cfg.rate.max(seg_size as u64)) as f64;
        let stats = SyncStats { logs: vec![LogStats::default(); logs.len()], bad: Vec::new() };
        let bucket = Bucket { rate: cfg.rate, burst, tokens: burst, last_ns: 0 };
        let mut u = Uploader { vol, store, vol_key, order, logs, bucket, paused: false, stats };
        for l in 0..u.logs.len() {
            u.roll_chunk(l)?;
        }
        Ok(u)
    }

    pub fn stats(&self) -> &SyncStats {
        &self.stats
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    /// Stop or resume uploading (the application's signal that live
    /// viewing needs the uplink).
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    /// Write the index chunk being filled once `next` has left its range.
    fn roll_chunk(&mut self, l: usize) -> io::Result<()> {
        let st = &mut self.logs[l];
        let first = chunk::first_of(st.next);
        if first == st.chunk_first {
            return Ok(());
        }
        if !st.pending.is_empty() {
            let key = keys::idx(&self.vol_key, &st.name, st.chunk_first);
            self.store.put(&key, &chunk::encode(l as u16, &st.pending))?;
            self.stats.logs[l].chunks += 1;
        }
        st.pending.clear();
        st.chunk_first = first;
        Ok(())
    }

    /// Check a segment read from the card before it is uploaded (R12.4):
    /// the header is this volume's, this log's and carries `seq`; the
    /// summary belongs to that header; every record's CRCs hold, to the end.
    fn verify(&self, l: u16, seq: u64, seg: &[u8]) -> Result<Entry, Reject> {
        let sb = self.vol.superblock();
        let head = &seg[..BLOCK_SIZE];
        let h = SegHeader::decode(head).map_err(|_| Reject::Bad)?;
        if h.vol_uuid != sb.vol_uuid || h.log_id != l {
            return Err(Reject::Bad);
        }
        if h.seg_seq != seq {
            return Err(Reject::Reclaimed);
        }
        let crc = hdr_crc_of(head);
        let tail = &seg[summary_off(sb.seg_size) as usize..][..BLOCK_SIZE];
        let sum = Summary::decode(tail).map_err(|_| Reject::Bad)?;
        if sum.seg_seq != seq || sum.hdr_crc != crc {
            return Err(Reject::Bad);
        }
        if scan_segment_padded(seg, seq, sb.pad_unit).stop != ScanStop::Full {
            return Err(Reject::Bad);
        }
        Ok(Entry::new(&h, crc, &sum))
    }

    /// Upload at most one segment: the oldest closed one of the most urgent
    /// log that has any. `now_ns` is a monotonic clock for the rate limit.
    pub fn step(&mut self, now_ns: u64) -> io::Result<Step> {
        if self.paused {
            return Ok(Step::Paused);
        }
        for l in self.order.clone() {
            let li = l as usize;
            self.roll_chunk(li)?;
            loop {
                if self.logs[li].index.is_none() {
                    self.logs[li].index = Some(LogIndex::build(self.vol, l).map_err(io::Error::other)?);
                }
                let st = &mut self.logs[li];
                let entries = &st.index.as_ref().unwrap().entries;
                let Some(oldest) = entries.first() else {
                    st.index = None;
                    break;
                };
                if st.next < oldest.seq {
                    // The ring overtook the upload.
                    if st.started {
                        self.stats.logs[li].lost_before_upload += oldest.seq - st.next;
                    }
                    st.next = oldest.seq;
                }
                let pos = entries.partition_point(|e| e.seq < st.next);
                let closed = entries[pos..].iter().filter(|e| e.has_summary).count() as u64;
                self.stats.logs[li].backlog = closed;
                let Some(e) = entries.get(pos).copied() else {
                    // Caught up: look at the card again next time.
                    st.index = None;
                    break;
                };
                // Sequence numbers of abandoned segments are skipped.
                st.next = e.seq;
                if !e.has_summary {
                    if pos + 2 >= entries.len() {
                        // The open segment, or one whose summary the writer
                        // still holds (SPEC R6.5): not closed yet.
                        st.index = None;
                        break;
                    }
                    self.stats.logs[li].bad_segments += 1;
                    self.stats.bad.push((l, e.seq));
                    st.next = e.seq + 1;
                    self.roll_chunk(li)?;
                    continue;
                }
                let seg = match self.vol.read_segment(l, e.idx) {
                    Ok(s) => s,
                    Err(_) => {
                        let st = &mut self.logs[li];
                        self.stats.logs[li].bad_segments += 1;
                        self.stats.bad.push((l, e.seq));
                        st.next = e.seq + 1;
                        self.roll_chunk(li)?;
                        continue;
                    }
                };
                let entry = match self.verify(l, e.seq, &seg) {
                    Ok(entry) => entry,
                    Err(why) => {
                        let st = &mut self.logs[li];
                        match why {
                            Reject::Reclaimed => {
                                self.stats.logs[li].lost_before_upload += 1;
                                st.index = None;
                            }
                            Reject::Bad => {
                                self.stats.logs[li].bad_segments += 1;
                                self.stats.bad.push((l, e.seq));
                            }
                        }
                        st.next = e.seq + 1;
                        self.roll_chunk(li)?;
                        continue;
                    }
                };
                if let Err(wait) = self.bucket.take(seg.len() as u64, now_ns) {
                    return Ok(Step::Wait(wait));
                }
                let st = &mut self.logs[li];
                self.store.put(&keys::seg(&self.vol_key, &st.name, e.seq), &seg)?;
                st.pending.push(entry);
                st.next = e.seq + 1;
                st.started = true;
                let s = &mut self.stats.logs[li];
                s.uploaded += 1;
                s.bytes += seg.len() as u64;
                s.backlog = s.backlog.saturating_sub(1);
                self.roll_chunk(li)?;
                return Ok(Step::Uploaded { log: l, seq: e.seq, bytes: seg.len() as u64 });
            }
        }
        Ok(Step::Idle)
    }

    /// Upload until nothing closed is waiting, ignoring the rate limit's
    /// clock (time is advanced as the limit asks). Returns segments uploaded.
    pub fn drain(&mut self) -> io::Result<u64> {
        let (mut now, mut n) = (self.bucket.last_ns, 0);
        loop {
            match self.step(now)? {
                Step::Uploaded { .. } => n += 1,
                Step::Wait(ns) => now += ns,
                Step::Paused | Step::Idle => return Ok(n),
            }
        }
    }
}
