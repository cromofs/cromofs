//! The daemon: an acceptor thread, one thread per connection, and one writer
//! thread that owns the [`Recorder`]. Connections hand frames to the writer
//! through a bounded queue; when it is full they stop reading their socket,
//! so the publisher's `send` blocks (no silent drops, SPEC R11.9).

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cromo::{BlockDev, Error, Frame, Recorder, Volume, WriterConfig};
use cromo_format::{FType, TrackInfo};

use crate::config::Track;
use crate::proto::{self, Durable, ErrCode, Msg, NO_HANDLE, kind, oflags};
use crate::sock::{Conn, Listener};

#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Commit interval.
    pub commit: Duration,
    /// Frames the writer's queue holds before publishers block.
    pub queue: usize,
    /// Largest payload accepted inline in an `OBJECT`.
    pub max_inline: u32,
    /// Largest payload accepted at all.
    pub max_object: u32,
    /// How long a frame waits for older frames of the other tracks of its log.
    pub reorder: Duration,
    pub writer: WriterConfig,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            commit: Duration::from_millis(1000),
            queue: 64,
            max_inline: 64 * 1024,
            max_object: 64 * 1024 * 1024,
            reorder: Duration::from_millis(1500),
            writer: WriterConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub connections: u64,
    /// Objects accepted from publishers.
    pub objects: u64,
    /// Objects appended to the volume.
    pub appended: u64,
    /// Total time connections spent blocked on a full queue, ns.
    pub blocked_ns: u64,
    pub commits: u64,
}

struct Obj {
    ftype: FType,
    discont: bool,
    pts: i64,
    dts: i64,
    wall: i64,
    arrived: Instant,
    data: Vec<u8>,
}

enum Cmd {
    Publish {
        conn: u64,
        track: usize,
        info: TrackInfo,
    },
    Info {
        track: usize,
        info: TrackInfo,
    },
    Object {
        track: usize,
        obj: Obj,
    },
    Sync {
        conn: u64,
    },
    /// The tracks' writer is gone (`PUBLISH_DONE`, or the connection closed).
    Done {
        tracks: Vec<usize>,
    },
    PowerFail,
    Stop,
}

struct Shared {
    tracks: Vec<Track>,
    opts: Options,
    /// Per track: the connection writing it.
    owners: Mutex<Vec<Option<u64>>>,
    conns: Mutex<HashMap<u64, Arc<Conn>>>,
    stop: AtomicBool,
    read_only: AtomicBool,
    connections: AtomicU64,
    objects: AtomicU64,
    appended: AtomicU64,
    blocked_ns: AtomicU64,
    commits: AtomicU64,
}

impl Shared {
    /// Send without ever blocking the caller; a peer that is not reading its
    /// replies is disconnected.
    fn send(&self, conn: &Conn, m: &Msg) -> bool {
        let ok = m.encode().is_ok_and(|b| conn.send(&b, None, false).is_ok());
        if !ok {
            conn.shutdown();
        }
        ok
    }

    fn send_to(&self, conn: u64, m: &Msg) {
        let c = self.conns.lock().unwrap().get(&conn).cloned();
        if let Some(c) = c {
            self.send(&c, m);
        }
    }
}

fn err(re: u8, code: ErrCode, handle: u32, text: impl Into<String>) -> Msg {
    Msg::Err { re, code: code as u16, handle, text: text.into() }
}

fn now_ns() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as i64).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Connection thread
// ---------------------------------------------------------------------------

fn queue(sh: &Shared, tx: &SyncSender<Cmd>, cmd: Cmd) -> bool {
    match tx.try_send(cmd) {
        Ok(()) => true,
        Err(TrySendError::Disconnected(_)) => false,
        Err(TrySendError::Full(cmd)) => {
            let t = Instant::now();
            let ok = tx.send(cmd).is_ok();
            sh.blocked_ns.fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            ok
        }
    }
}

fn serve_conn(sh: &Shared, id: u64, conn: &Conn, tx: &SyncSender<Cmd>) {
    let peer = conn.peer().ok();
    let max_msg = proto::HDR + proto::OBJECT_FIXED + (sh.opts.max_inline as usize).max(4096);
    let mut buf = Vec::new();
    let mut hello = false;
    // Tracks this connection has open, and those it was already told have failed.
    let mut mine: Vec<usize> = Vec::new();
    let mut failed: Vec<usize> = Vec::new();
    loop {
        let fd = match conn.recv(&mut buf, max_msg) {
            Ok(Some(fd)) => fd,
            Ok(None) | Err(_) => break,
        };
        let msg = match Msg::decode(&buf) {
            Ok(m) => m,
            Err(e) => {
                sh.send(conn, &err(buf.get(4).copied().unwrap_or(0), ErrCode::Malformed, NO_HANDLE, e.to_string()));
                break;
            }
        };
        match msg {
            Msg::Hello { version } if version == proto::VERSION => {
                hello = true;
                if !sh.send(conn, &Msg::Ok { re: kind::HELLO, a: proto::VERSION, b: sh.opts.max_inline }) {
                    break;
                }
            }
            Msg::Hello { version } => {
                sh.send(
                    conn,
                    &err(kind::HELLO, ErrCode::Version, NO_HANDLE, format!("version {version} not supported")),
                );
                break;
            }
            _ if !hello => {
                sh.send(conn, &err(0, ErrCode::Version, NO_HANDLE, "HELLO first"));
                break;
            }
            Msg::Publish { name, info } => {
                let refuse = |code, text: &str| sh.send(conn, &err(kind::PUBLISH, code, NO_HANDLE, text));
                let Some(track) = sh.tracks.iter().position(|t| t.name == name) else {
                    refuse(ErrCode::Unknown, "no such track");
                    continue;
                };
                if !peer.is_some_and(|(u, g)| sh.tracks[track].allows(u, g)) {
                    refuse(ErrCode::Denied, "not a writer of this track");
                    continue;
                }
                if sh.read_only.load(Ordering::SeqCst) {
                    refuse(ErrCode::ReadOnly, "the volume is read-only");
                    continue;
                }
                {
                    let mut owners = sh.owners.lock().unwrap();
                    if owners[track].is_some() {
                        drop(owners);
                        refuse(ErrCode::Busy, "the track has a writer");
                        continue;
                    }
                    owners[track] = Some(id);
                }
                mine.push(track);
                failed.retain(|t| *t != track);
                if !queue(sh, tx, Cmd::Publish { conn: id, track, info }) {
                    break;
                }
                if !sh.send(conn, &Msg::Ok { re: kind::PUBLISH, a: track as u32, b: 0 }) {
                    break;
                }
            }
            Msg::Info { handle, info } => {
                let track = handle as usize;
                if !mine.contains(&track) {
                    sh.send(conn, &err(0, ErrCode::BadHandle, handle, "not an open handle"));
                } else if !queue(sh, tx, Cmd::Info { track, info }) {
                    break;
                }
            }
            Msg::Object { hdr, payload } => {
                let track = hdr.handle as usize;
                // One ERR per failed track, then its objects are dropped.
                let mut fail = |code, text: &str| {
                    if !failed.contains(&track) {
                        failed.push(track);
                        sh.send(conn, &err(0, code, hdr.handle, text));
                    }
                };
                if !mine.contains(&track) {
                    fail(ErrCode::BadHandle, "not an open handle");
                    continue;
                }
                if sh.read_only.load(Ordering::SeqCst) {
                    // The writer thread has told every open track.
                    continue;
                }
                let data = if hdr.flags & oflags::FD != 0 {
                    let Some(fd) = fd else {
                        fail(ErrCode::Malformed, "no file descriptor with the object");
                        continue;
                    };
                    if hdr.length > sh.opts.max_object {
                        fail(ErrCode::TooLarge, "object too large");
                        continue;
                    }
                    let off = u64::from_le_bytes(payload[..8].try_into().unwrap());
                    let mut data = vec![0u8; hdr.length as usize];
                    if File::from(fd).read_exact_at(&mut data, off).is_err() {
                        fail(ErrCode::Malformed, "cannot read the object's file descriptor");
                        continue;
                    }
                    data
                } else {
                    payload
                };
                sh.objects.fetch_add(1, Ordering::Relaxed);
                let obj = Obj {
                    ftype: hdr.ftype,
                    discont: hdr.flags & oflags::CLOCK_DISCONT != 0,
                    pts: hdr.pts,
                    dts: hdr.dts,
                    wall: if hdr.wall_ns == 0 { now_ns() } else { hdr.wall_ns },
                    arrived: Instant::now(),
                    data,
                };
                if !queue(sh, tx, Cmd::Object { track, obj }) {
                    break;
                }
            }
            Msg::Sync => {
                if !queue(sh, tx, Cmd::Sync { conn: id }) {
                    break;
                }
            }
            Msg::PublishDone { handle } => {
                let track = handle as usize;
                if let Some(i) = mine.iter().position(|t| *t == track) {
                    mine.swap_remove(i);
                    // Queued before the track is free, so a new writer's
                    // PUBLISH reaches the writer thread after it.
                    let ok = queue(sh, tx, Cmd::Done { tracks: vec![track] });
                    sh.owners.lock().unwrap()[track] = None;
                    if !ok {
                        break;
                    }
                }
            }
            Msg::Ok { .. } | Msg::Err { .. } | Msg::Durable(_) => {
                sh.send(conn, &err(0, ErrCode::Malformed, NO_HANDLE, "not a publisher message"));
                break;
            }
        }
    }
    // A publisher that exits closes only its own tracks.
    if !mine.is_empty() {
        queue(sh, tx, Cmd::Done { tracks: mine.clone() });
        let mut owners = sh.owners.lock().unwrap();
        for t in mine {
            owners[t] = None;
        }
    }
    conn.shutdown();
    sh.conns.lock().unwrap().remove(&id);
}

// ---------------------------------------------------------------------------
// Writer thread
// ---------------------------------------------------------------------------

#[derive(Default)]
struct TrackState {
    owner: Option<u64>,
    q: VecDeque<Obj>,
    /// Objects appended since the track's `PUBLISH`, and the last one's pts.
    appended: u64,
    last_pts: i64,
    /// The owner has been sent an error for this track.
    failed: bool,
}

struct Writer<D: BlockDev> {
    sh: Arc<Shared>,
    rec: Recorder<D>,
    tracks: Vec<TrackState>,
    /// Appended since the last commit.
    dirty: bool,
    /// Connections waiting for `DURABLE`.
    waiters: Vec<u64>,
}

impl<D: BlockDev> Writer<D> {
    fn fail(&mut self, track: usize, e: &Error) {
        let code = match e {
            Error::WriteProtected => ErrCode::ReadOnly,
            Error::InvalidArgument(_) | Error::Format(_) => ErrCode::Malformed,
            _ => ErrCode::Io,
        };
        if matches!(e, Error::WriteProtected) {
            // A read-only volume fails every track (SPEC §10).
            self.sh.read_only.store(true, Ordering::SeqCst);
            for t in 0..self.tracks.len() {
                self.tell(t, code, e);
            }
        } else {
            self.tell(track, code, e);
        }
    }

    fn tell(&mut self, track: usize, code: ErrCode, e: &Error) {
        let t = &mut self.tracks[track];
        if let (Some(conn), false) = (t.owner, t.failed) {
            t.failed = true;
            self.sh.send_to(conn, &err(0, code, track as u32, e.to_string()));
        }
    }

    fn append(&mut self, track: usize, o: Obj) {
        let Track { log, id, .. } = self.sh.tracks[track];
        if o.discont {
            self.rec.mark_discont(log);
        }
        let f = Frame { track_id: id, ftype: o.ftype, pts: o.pts, dts: o.dts, wall_ns: o.wall, data: &o.data };
        match self.rec.append(log, &f) {
            Ok(_) => {
                let t = &mut self.tracks[track];
                t.appended += 1;
                t.last_pts = o.pts;
                self.dirty = true;
                self.sh.appended.fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => self.fail(track, &e),
        }
    }

    /// Append the log's queued frames in capture-time order. A frame goes
    /// out once every open track of the log has a frame queued (so none
    /// older can still come), or after it has waited `reorder`.
    fn drain(&mut self, log: u16, force: bool) {
        loop {
            let on_log = |i: &usize| self.sh.tracks[*i].log == log;
            let head = (0..self.tracks.len())
                .filter(on_log)
                .filter_map(|i| self.tracks[i].q.front().map(|o| (o.wall, i)))
                .min();
            let Some((_, i)) = head else { break };
            let all = (0..self.tracks.len())
                .filter(on_log)
                .all(|j| self.tracks[j].owner.is_none() || !self.tracks[j].q.is_empty());
            let waited = self.tracks[i].q.front().is_some_and(|o| o.arrived.elapsed() >= self.sh.opts.reorder);
            if !(force || all || waited) {
                break;
            }
            let o = self.tracks[i].q.pop_front().unwrap();
            self.append(i, o);
        }
    }

    fn drain_all(&mut self, force: bool) {
        for log in 0..self.rec.volume().superblock().logs.len() as u16 {
            self.drain(log, force);
        }
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Publish { conn, track, info } => {
                let Track { log, id, .. } = self.sh.tracks[track];
                // Frames of the track's previous writer go first.
                self.drain(log, true);
                self.tracks[track] = TrackState { owner: Some(conn), ..Default::default() };
                if let Err(e) = self.rec.set_track(log, id, info) {
                    self.fail(track, &e);
                }
            }
            Cmd::Info { track, info } => {
                let Track { log, id, .. } = self.sh.tracks[track];
                // The change applies after the frames already received.
                self.drain(log, true);
                if let Err(e) = self.rec.set_track(log, id, info) {
                    self.fail(track, &e);
                }
            }
            Cmd::Object { track, obj } => {
                self.tracks[track].q.push_back(obj);
                self.drain(self.sh.tracks[track].log, false);
            }
            Cmd::Sync { conn } => self.waiters.push(conn),
            Cmd::Done { tracks } => {
                for t in tracks {
                    self.tracks[t].owner = None;
                    self.drain(self.sh.tracks[t].log, false);
                }
            }
            Cmd::PowerFail => {
                self.drain_all(true);
                let _ = self.rec.power_fail();
            }
            Cmd::Stop => {}
        }
    }

    /// The commit tick.
    fn tick(&mut self) {
        self.drain_all(false);
        let waiters = std::mem::take(&mut self.waiters);
        if waiters.is_empty() && !self.dirty {
            return;
        }
        // A waiting SYNC makes everything appended durable; otherwise a
        // low-rate log may lag (SPEC R6.8).
        let r = if waiters.is_empty() { self.rec.commit() } else { self.rec.sync() };
        self.sh.commits.fetch_add(1, Ordering::Relaxed);
        match &r {
            Ok(()) => self.dirty = false,
            Err(e) => {
                for t in 0..self.tracks.len() {
                    self.fail(t, e);
                }
            }
        }
        for conn in waiters {
            let m = match &r {
                Ok(()) => Msg::Durable(
                    self.tracks
                        .iter()
                        .enumerate()
                        .filter(|(_, t)| t.owner == Some(conn))
                        .map(|(i, t)| Durable { handle: i as u32, objects: t.appended, pts: t.last_pts })
                        .collect(),
                ),
                Err(e) => err(kind::SYNC, ErrCode::Io, NO_HANDLE, e.to_string()),
            };
            self.sh.send_to(conn, &m);
        }
    }

    fn run(mut self, rx: Receiver<Cmd>) -> cromo::Result<Volume<D>> {
        let commit = self.sh.opts.commit;
        let mut next = Instant::now() + commit;
        loop {
            match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(Cmd::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(cmd) => self.handle(cmd),
                Err(RecvTimeoutError::Timeout) => {}
            }
            if Instant::now() >= next {
                self.tick();
                next = Instant::now() + commit;
            }
        }
        self.drain_all(true);
        if self.rec.is_read_only() || self.rec.is_halted() {
            return Ok(self.rec.into_volume());
        }
        self.rec.close()
    }
}

// ---------------------------------------------------------------------------
// Start and stop
// ---------------------------------------------------------------------------

/// A running daemon.
pub struct Running<D: BlockDev> {
    sh: Arc<Shared>,
    tx: SyncSender<Cmd>,
    path: std::path::PathBuf,
    acceptor: JoinHandle<Vec<JoinHandle<()>>>,
    writer: JoinHandle<cromo::Result<Volume<D>>>,
}

/// Start serving `tracks` of `vol` on `listener`. Recovers the logs (no
/// device write) and returns once the socket accepts connections.
pub fn start<D: BlockDev + 'static>(
    vol: Volume<D>,
    tracks: Vec<Track>,
    opts: Options,
    listener: Listener,
) -> cromo::Result<Running<D>> {
    let rec = Recorder::open(vol, opts.writer)?;
    let sh = Arc::new(Shared {
        owners: Mutex::new(vec![None; tracks.len()]),
        tracks,
        opts,
        conns: Mutex::new(HashMap::new()),
        stop: AtomicBool::new(false),
        read_only: AtomicBool::new(false),
        connections: AtomicU64::new(0),
        objects: AtomicU64::new(0),
        appended: AtomicU64::new(0),
        blocked_ns: AtomicU64::new(0),
        commits: AtomicU64::new(0),
    });
    let (tx, rx) = sync_channel(opts.queue.max(1));
    let w = Writer {
        sh: sh.clone(),
        rec,
        tracks: (0..sh.tracks.len()).map(|_| TrackState::default()).collect(),
        dirty: false,
        waiters: Vec::new(),
    };
    let writer = thread::Builder::new().name("cromod-writer".into()).spawn(move || w.run(rx))?;
    let path = listener.path().to_path_buf();
    let (sh2, tx2) = (sh.clone(), tx.clone());
    let acceptor = thread::Builder::new().name("cromod-accept".into()).spawn(move || {
        let mut threads: Vec<JoinHandle<()>> = Vec::new();
        loop {
            let Ok(conn) = listener.accept() else { break };
            if sh2.stop.load(Ordering::SeqCst) {
                break;
            }
            let id = sh2.connections.fetch_add(1, Ordering::SeqCst);
            let conn = Arc::new(conn);
            sh2.conns.lock().unwrap().insert(id, conn.clone());
            let (sh3, tx3) = (sh2.clone(), tx2.clone());
            threads.retain(|t| !t.is_finished());
            match thread::Builder::new().name("cromod-conn".into()).spawn(move || serve_conn(&sh3, id, &conn, &tx3)) {
                Ok(t) => threads.push(t),
                Err(_) => {
                    sh2.conns.lock().unwrap().remove(&id);
                }
            }
        }
        threads
    })?;
    Ok(Running { sh, tx, path, acceptor, writer })
}

impl<D: BlockDev> Running<D> {
    pub fn stats(&self) -> Stats {
        let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
        Stats {
            connections: l(&self.sh.connections),
            objects: l(&self.sh.objects),
            appended: l(&self.sh.appended),
            blocked_ns: l(&self.sh.blocked_ns),
            commits: l(&self.sh.commits),
        }
    }

    /// The volume went read-only (the card's end of life, SPEC §10).
    pub fn is_read_only(&self) -> bool {
        self.sh.read_only.load(Ordering::SeqCst)
    }

    /// Power is failing (SPEC R6.7): store everything received and halt.
    pub fn power_fail(&self) {
        let _ = self.tx.send(Cmd::PowerFail);
    }

    /// Stop: close every connection, store what was received, commit, and
    /// return the volume.
    pub fn stop(self) -> cromo::Result<Volume<D>> {
        self.sh.stop.store(true, Ordering::SeqCst);
        // Wake the acceptor.
        let _ = Conn::connect(&self.path);
        let threads = self.acceptor.join().unwrap_or_default();
        let conns: Vec<Arc<Conn>> = self.sh.conns.lock().unwrap().values().cloned().collect();
        for c in conns {
            c.shutdown();
        }
        for t in threads {
            let _ = t.join();
        }
        let _ = self.tx.send(Cmd::Stop);
        self.writer.join().unwrap_or_else(|_| Err(Error::DeviceFailed("writer thread panicked".into())))
    }
}
