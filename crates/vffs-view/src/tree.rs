//! By-time file tree: `/<log>/<YYYY-MM-DD>/<HH>/<HH-MM-SS>.mp4` (UTC).
//!
//! Each file covers a fixed wall-clock window `[t, t + file_secs)`: it starts
//! at the random-access point at or before `t` and holds every video frame
//! before `t + file_secs`, so consecutive files overlap by less than one
//! RAP interval (~1 s with `SEEK_P`, else a GOP) and together cover the
//! recording without gaps. A window recorded in several clock epochs (§8)
//! appears once per epoch: the latest at the plain name, earlier ones as
//! `HH-MM-SS-e<N>.mp4`.
//!
//! Listing needs only the index: windows come from each segment's time
//! range. A segment longer than a window may hide a recording gap (the
//! recorder stopped and resumed in it); its windows are confirmed from the
//! summary's RAP times, and the segment is scanned only if some remain
//! unconfirmed. So a gap has no files, at the cost of one segment read per
//! gap. (A window holding only another stream's records at a segment's
//! edge can still list; its clip is not found and the listing drops it.)
//! A file's size needs its clip layout, which reads the window once;
//! layouts are cached.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use vffs::{BlockDev, Volume};

use crate::clip::{Clip, ClipSpec};
use crate::timefmt::civil;
use crate::{Error, Logs, NS, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioSel {
    /// The first audio stream found, trying the video's own log first.
    Auto,
    Off,
    Fixed(u16, u8),
}

#[derive(Debug, Clone, Copy)]
pub struct ViewConfig {
    /// Window length per file, whole seconds.
    pub file_secs: u32,
    pub audio: AudioSel,
    /// Segments kept in the read cache.
    pub cache_segs: usize,
    /// Clip layouts kept.
    pub cache_clips: usize,
}

impl Default for ViewConfig {
    fn default() -> Self {
        ViewConfig { file_secs: 60, audio: AudioSel::Auto, cache_segs: 8, cache_clips: 128 }
    }
}

/// A file: log, clock epoch, window start (ns).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileKey {
    pub log: u16,
    pub epoch: u32,
    pub t: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Node {
    Root,
    Log(u16),
    /// Start of the UTC day / hour, ns.
    Day(u16, i64),
    Hour(u16, i64),
    File(FileKey),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attr {
    pub dir: bool,
    pub size: u64,
    /// Start of the node's time range, ns since the Unix epoch.
    pub mtime_ns: i64,
}

/// Windows of one log: start → epochs recorded in it, latest first.
#[derive(Debug, Default)]
struct LogFiles {
    windows: BTreeMap<i64, Vec<u32>>,
}

const DAY: i64 = 86_400 * NS;
const HOUR: i64 = 3_600 * NS;

pub struct View<'a, D: BlockDev> {
    logs: Logs<'a, D>,
    cfg: ViewConfig,
    files: Mutex<HashMap<u16, Arc<LogFiles>>>,
    clips: Mutex<VecDeque<(FileKey, Arc<Clip>)>>,
    audio: Mutex<Option<Option<(u16, u8)>>>,
}

impl<'a, D: BlockDev> View<'a, D> {
    pub fn new(vol: &'a Volume<D>, cfg: ViewConfig) -> Self {
        assert!(cfg.file_secs > 0);
        View {
            logs: Logs::new(vol, cfg.cache_segs),
            cfg,
            files: Mutex::default(),
            clips: Mutex::default(),
            audio: Mutex::default(),
        }
    }

    pub fn logs(&self) -> &Logs<'a, D> {
        &self.logs
    }

    fn window(&self) -> i64 {
        self.cfg.file_secs as i64 * NS
    }

    fn log_name(&self, log: u16) -> Option<String> {
        let l = self.logs.volume().superblock().logs.get(log as usize)?;
        Some(l.name.replace('/', "_"))
    }

    fn log_files(&self, log: u16) -> Result<Arc<LogFiles>> {
        if let Some(f) = self.files.lock().unwrap().get(&log) {
            return Ok(f.clone());
        }
        let rd = self.logs.get(log)?;
        let w = self.window();
        let mut lf = LogFiles::default();
        if let Some(stream) = self.logs.video_stream(log)? {
            let win = |t: i64| t.div_euclid(w) * w;
            for i in 0..rd.index().entries.len() {
                for &(epoch, a, b) in rd.index().entry_ranges(i) {
                    let mut add = |t: i64| lf.windows.entry(t).or_default().push(epoch);
                    // A segment shorter than a window touches at most two, and
                    // both hold its first or last record.
                    if b - a <= w {
                        add(win(a));
                        if win(b) != win(a) {
                            add(win(b));
                        }
                        continue;
                    }
                    // A longer one may hold a recording gap (the recorder
                    // stopped and resumed in the same segment). Windows with a
                    // RAP of the stream are recorded; scan only if others remain.
                    let mut have: std::collections::BTreeSet<i64> = [win(a), win(b)].into();
                    for r in rd.entry_raps(i) {
                        if r.stream_id == stream && r.epoch == epoch {
                            have.insert(win(r.t_key));
                        }
                    }
                    let n = (win(b) - win(a)) / w + 1;
                    if (have.len() as i64) < n {
                        for (s, e, t) in rd.entry_times(i) {
                            if s == stream && e == epoch && (a..=b).contains(&t) {
                                have.insert(win(t));
                            }
                        }
                    }
                    for t in have {
                        add(t);
                    }
                }
            }
            for e in lf.windows.values_mut() {
                e.sort_unstable_by(|a, b| b.cmp(a));
                e.dedup();
            }
        }
        let lf = Arc::new(lf);
        self.files.lock().unwrap().insert(log, lf.clone());
        Ok(lf)
    }

    fn audio_source(&self, log: u16) -> Result<Option<(u16, u8)>> {
        match self.cfg.audio {
            AudioSel::Off => Ok(None),
            AudioSel::Fixed(l, s) => Ok(Some((l, s))),
            AudioSel::Auto => {
                let mut a = self.audio.lock().unwrap();
                if a.is_none() {
                    *a = Some(self.logs.find_audio(log)?);
                }
                Ok(a.unwrap())
            }
        }
    }

    /// Entries of a directory, sorted by name.
    pub fn list(&self, dir: Node) -> Result<Vec<(String, Node)>> {
        let mut out = Vec::new();
        match dir {
            Node::Root => {
                for (i, _) in self.logs.volume().superblock().logs.iter().enumerate() {
                    out.push((self.log_name(i as u16).unwrap(), Node::Log(i as u16)));
                }
            }
            Node::Log(l) => {
                let lf = self.log_files(l)?;
                let mut last = None;
                for &t in lf.windows.keys() {
                    let d = t.div_euclid(DAY) * DAY;
                    if last != Some(d) {
                        let (y, m, dd, ..) = civil(d);
                        out.push((format!("{y:04}-{m:02}-{dd:02}"), Node::Day(l, d)));
                        last = Some(d);
                    }
                }
            }
            Node::Day(l, d) => {
                let lf = self.log_files(l)?;
                let mut last = None;
                for &t in lf.windows.range(d..d + DAY).map(|(t, _)| t) {
                    let h = t.div_euclid(HOUR) * HOUR;
                    if last != Some(h) {
                        out.push((format!("{:02}", civil(h).3), Node::Hour(l, h)));
                        last = Some(h);
                    }
                }
            }
            Node::Hour(l, h) => {
                let lf = self.log_files(l)?;
                for (&t, epochs) in lf.windows.range(h..h + HOUR) {
                    let (.., hh, mm, ss) = civil(t);
                    for (k, &epoch) in epochs.iter().enumerate() {
                        let suffix = if k == 0 { String::new() } else { format!("-e{epoch}") };
                        out.push((
                            format!("{hh:02}-{mm:02}-{ss:02}{suffix}.mp4"),
                            Node::File(FileKey { log: l, epoch, t }),
                        ));
                    }
                }
            }
            Node::File(_) => return Err(Error::NotFound("not a directory".into())),
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    pub fn lookup(&self, dir: Node, name: &str) -> Result<Option<Node>> {
        Ok(self.list(dir)?.into_iter().find(|(n, _)| n == name).map(|(_, n)| n))
    }

    /// Resolve a `/`-separated path from the root.
    pub fn resolve(&self, path: &str) -> Result<Option<Node>> {
        let mut n = Node::Root;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            match self.lookup(n, part)? {
                Some(c) => n = c,
                None => return Ok(None),
            }
        }
        Ok(Some(n))
    }

    pub fn attr(&self, n: Node) -> Result<Attr> {
        Ok(match n {
            Node::Root | Node::Log(_) => Attr { dir: true, size: 0, mtime_ns: 0 },
            Node::Day(_, t) | Node::Hour(_, t) => Attr { dir: true, size: 0, mtime_ns: t },
            Node::File(k) => Attr { dir: false, size: self.clip(k)?.size(), mtime_ns: k.t },
        })
    }

    /// The clip for a file (cached).
    pub fn clip(&self, k: FileKey) -> Result<Arc<Clip>> {
        {
            let mut c = self.clips.lock().unwrap();
            if let Some(i) = c.iter().position(|(key, _)| *key == k) {
                let e = c.remove(i).unwrap();
                let clip = e.1.clone();
                c.push_front(e);
                return Ok(clip);
            }
        }
        let rd = self.logs.get(k.log)?;
        let span = rd
            .index()
            .spans
            .iter()
            .find(|s| s.epoch == k.epoch)
            .copied()
            .ok_or_else(|| Error::NotFound("epoch no longer recorded".into()))?;
        let stream = self.logs.video_stream(k.log)?.ok_or_else(|| Error::NotFound("no video stream".into()))?;
        let t_to = k.t + self.window();
        if span.t_end < k.t || span.t_start >= t_to {
            return Err(Error::NotFound("window no longer recorded".into()));
        }
        let spec = ClipSpec {
            log: k.log,
            stream,
            epoch: k.epoch,
            t_from: k.t.max(span.t_start),
            t_to,
            audio: self.audio_source(k.log)?,
        };
        let clip = match Clip::build(&self.logs, &spec) {
            Ok(c) => Arc::new(c),
            Err(e) => {
                if matches!(e, Error::NotFound(_)) {
                    // Listed from coarse index data but empty: stop listing it.
                    self.forget_window(k);
                }
                return Err(e);
            }
        };
        let mut c = self.clips.lock().unwrap();
        c.push_front((k, clip.clone()));
        c.truncate(self.cfg.cache_clips.max(1));
        Ok(clip)
    }

    fn forget_window(&self, k: FileKey) {
        let mut files = self.files.lock().unwrap();
        if let Some(lf) = files.get(&k.log) {
            let mut lf = LogFiles { windows: lf.windows.clone() };
            if let Some(e) = lf.windows.get_mut(&k.t) {
                e.retain(|&x| x != k.epoch);
                if e.is_empty() {
                    lf.windows.remove(&k.t);
                }
            }
            files.insert(k.log, Arc::new(lf));
        }
    }

    pub fn read(&self, k: FileKey, off: u64, buf: &mut [u8]) -> Result<usize> {
        self.clip(k)?.read_at(&self.logs, off, buf)
    }

    /// Catch up with the writer. Drops cached listings, and layouts that may
    /// have grown (open-ended) or lost their start to the ring tail.
    pub fn refresh(&mut self) -> Result<bool> {
        if !self.logs.refresh()? {
            return Ok(false);
        }
        self.files.lock().unwrap().clear();
        let logs = &self.logs;
        let live = |&(l, seq): &(u16, u64)| {
            logs.opened(l).and_then(|r| r.index().entries.first()).is_some_and(|e| e.seq <= seq)
        };
        self.clips.lock().unwrap().retain(|(_, c)| !c.info.open_ended && c.info.first_seqs.iter().all(live));
        Ok(true)
    }
}
