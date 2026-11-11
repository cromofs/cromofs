//! Read-only FUSE mount of a VFFS volume (DESIGN §9): the [`vffs_view::View`]
//! tree, `/<log>/<YYYY-MM-DD>/<HH>/<HH-MM-SS>.mp4`, with each file's bytes
//! synthesized on demand.
//!
//! The index is refreshed at most every `refresh` interval (on lookups and
//! directory reads), so a mount of a card that is still recording shows new
//! files as they are written and drops ones the ring has reclaimed. Reads of
//! reclaimed data fail with `EIO` rather than return other data.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, LockOwner, MountOption,
    OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEntry, ReplyOpen, ReplyStatfs, Request,
};
use vffs::BlockDev;
use vffs_view::{Error, Node, View};

#[derive(Debug, Clone)]
pub struct MountOpts {
    /// Re-check the device for new data at most this often (0: never).
    pub refresh: Duration,
    /// Let other users read the mount (needs `user_allow_other` in /etc/fuse.conf).
    pub allow_other: bool,
    /// Extra mount options passed through (e.g. macFUSE's `backend=fskit`).
    pub extra: Vec<String>,
}

impl Default for MountOpts {
    fn default() -> Self {
        MountOpts { refresh: Duration::from_secs(5), allow_other: false, extra: Vec::new() }
    }
}

/// Node ↔ inode numbers, allocated on first sight and never reused.
#[derive(Default)]
struct Inodes {
    by_node: HashMap<Node, u64>,
    nodes: Vec<Node>,
}

impl Inodes {
    fn new() -> Self {
        let mut i = Inodes::default();
        i.ino(Node::Root); // = 1 = FUSE_ROOT_ID
        i
    }

    fn ino(&mut self, n: Node) -> u64 {
        if let Some(&i) = self.by_node.get(&n) {
            return i;
        }
        self.nodes.push(n);
        let i = self.nodes.len() as u64;
        self.by_node.insert(n, i);
        i
    }

    fn node(&self, ino: u64) -> Option<Node> {
        self.nodes.get((ino as usize).checked_sub(1)?).copied()
    }
}

pub struct VffsFs<D: BlockDev + 'static> {
    view: RwLock<View<'static, D>>,
    inodes: Mutex<Inodes>,
    opts: MountOpts,
    last_refresh: Mutex<Instant>,
    uid: u32,
    gid: u32,
}

const TTL: Duration = Duration::from_secs(1);

fn errno(e: &Error) -> Errno {
    match e {
        Error::NotFound(_) | Error::NoLog(_) => Errno::ENOENT,
        _ => Errno::EIO,
    }
}

fn time(ns: i64) -> SystemTime {
    if ns >= 0 { UNIX_EPOCH + Duration::from_nanos(ns as u64) } else { UNIX_EPOCH }
}

impl<D: BlockDev + 'static> VffsFs<D> {
    pub fn new(view: View<'static, D>, opts: MountOpts) -> Self {
        // SAFETY: getuid/getgid cannot fail.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        VffsFs {
            view: RwLock::new(view),
            inodes: Mutex::new(Inodes::new()),
            opts,
            last_refresh: Mutex::new(Instant::now()),
            uid,
            gid,
        }
    }

    fn maybe_refresh(&self) {
        if self.opts.refresh.is_zero() {
            return;
        }
        let mut last = self.last_refresh.lock().unwrap();
        if last.elapsed() < self.opts.refresh {
            return;
        }
        *last = Instant::now();
        if let Err(e) = self.view.write().unwrap().refresh() {
            eprintln!("vffs-fuse: refresh failed: {e}");
        }
    }

    fn node(&self, ino: INodeNo) -> Option<Node> {
        self.inodes.lock().unwrap().node(ino.0)
    }

    fn attr(&self, ino: u64, n: Node) -> Result<FileAttr, Errno> {
        let a = self.view.read().unwrap().attr(n).map_err(|e| errno(&e))?;
        let t = time(a.mtime_ns);
        Ok(FileAttr {
            ino: INodeNo(ino),
            size: a.size,
            blocks: a.size.div_ceil(512),
            atime: t,
            mtime: t,
            ctime: t,
            crtime: t,
            kind: if a.dir { FileType::Directory } else { FileType::RegularFile },
            perm: if a.dir { 0o555 } else { 0o444 },
            nlink: if a.dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 128 * 1024,
            flags: 0,
        })
    }
}

impl<D: BlockDev + 'static> Filesystem for VffsFs<D> {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        self.maybe_refresh();
        let (Some(dir), Some(name)) = (self.node(parent), name.to_str()) else { return reply.error(Errno::ENOENT) };
        let child = match self.view.read().unwrap().lookup(dir, name) {
            Ok(Some(c)) => c,
            Ok(None) => return reply.error(Errno::ENOENT),
            Err(e) => return reply.error(errno(&e)),
        };
        let ino = self.inodes.lock().unwrap().ino(child);
        match self.attr(ino, child) {
            Ok(a) => reply.entry(&TTL, &a, Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let Some(n) = self.node(ino) else { return reply.error(Errno::ENOENT) };
        match self.attr(ino.0, n) {
            Ok(a) => reply.attr(&TTL, &a),
            Err(e) => reply.error(e),
        }
    }

    fn readdir(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        if offset == 0 {
            self.maybe_refresh();
        }
        let Some(n) = self.node(ino) else { return reply.error(Errno::ENOENT) };
        let list = match self.view.read().unwrap().list(n) {
            Ok(l) => l,
            Err(e) => return reply.error(errno(&e)),
        };
        let mut inodes = self.inodes.lock().unwrap();
        let mut entries: Vec<(u64, FileType, String)> =
            vec![(ino.0, FileType::Directory, ".".into()), (ino.0, FileType::Directory, "..".into())];
        for (name, c) in list {
            let kind = if matches!(c, Node::File(_)) { FileType::RegularFile } else { FileType::Directory };
            entries.push((inodes.ino(c), kind, name));
        }
        for (i, (ino, kind, name)) in entries.into_iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(ino), i as u64 + 1, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        if flags.0 & libc::O_ACCMODE != libc::O_RDONLY {
            return reply.error(Errno::EROFS);
        }
        match self.node(ino) {
            Some(Node::File(k)) => match self.view.read().unwrap().clip(k) {
                // Closed windows never change: let the kernel cache them.
                Ok(c) if !c.info.open_ended => reply.opened(FileHandle(0), FopenFlags::FOPEN_KEEP_CACHE),
                Ok(_) => reply.opened(FileHandle(0), FopenFlags::empty()),
                Err(e) => reply.error(errno(&e)),
            },
            Some(_) => reply.error(Errno::EISDIR),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let Some(Node::File(k)) = self.node(ino) else { return reply.error(Errno::ENOENT) };
        let mut buf = vec![0u8; size as usize];
        match self.view.read().unwrap().read(k, offset, &mut buf) {
            Ok(n) => reply.data(&buf[..n]),
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let v = self.view.read().unwrap();
        let blocks = v.logs().volume().dev().size() / 4096;
        reply.statfs(blocks, 0, 0, 0, 0, 4096, 255, 4096);
    }
}

/// Mount `view` at `mountpoint` and serve until unmounted.
pub fn mount<D: BlockDev + 'static>(view: View<'static, D>, mountpoint: &Path, opts: MountOpts) -> std::io::Result<()> {
    let mut cfg = Config::default();
    cfg.mount_options = vec![MountOption::RO, MountOption::FSName("vffs".into())];
    // `subtype` is Linux-only; macFUSE names the volume instead.
    if cfg!(target_os = "macos") {
        cfg.mount_options.push(MountOption::CUSTOM("volname=VFFS".into()));
    } else {
        cfg.mount_options.push(MountOption::Subtype("vffs".into()));
    }
    if opts.allow_other {
        cfg.acl = fuser::SessionACL::All;
    }
    cfg.mount_options.extend(opts.extra.iter().map(|o| MountOption::CUSTOM(o.clone())));
    let mountpoint = mountpoint.canonicalize()?;
    let fs = VffsFs::new(view, opts);
    #[cfg(not(target_os = "macos"))]
    return fuser::mount(fs, &mountpoint, &cfg);
    #[cfg(target_os = "macos")]
    return macos::mount(fs, &mountpoint, cfg);
}

/// macOS: mount with macFUSE's `fuse_mount` and serve the descriptor.
#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{CString, c_char, c_int, c_void};
    use std::io;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use fuser::{Config, Filesystem, MountOption, Session};

    #[repr(C)]
    struct FuseArgs {
        argc: c_int,
        argv: *const *const c_char,
        allocated: c_int,
    }

    #[cfg(not(feature = "no-libfuse"))]
    unsafe extern "C" {
        fn fuse_mount(mountpoint: *const c_char, args: *const FuseArgs) -> *mut c_void;
        fn fuse_chan_fd(ch: *mut c_void) -> c_int;
        fn fuse_unmount(mountpoint: *const c_char, ch: *mut c_void);
    }

    #[cfg(feature = "no-libfuse")]
    unsafe fn fuse_mount(_: *const c_char, _: *const FuseArgs) -> *mut c_void {
        std::ptr::null_mut()
    }
    #[cfg(feature = "no-libfuse")]
    unsafe fn fuse_chan_fd(_: *mut c_void) -> c_int {
        -1
    }
    #[cfg(feature = "no-libfuse")]
    unsafe fn fuse_unmount(_: *const c_char, _: *mut c_void) {}

    fn option(o: &MountOption) -> String {
        match o {
            MountOption::RO => "ro".into(),
            MountOption::FSName(n) => format!("fsname={n}"),
            MountOption::CUSTOM(c) => c.clone(),
            other => format!("{other:?}").to_lowercase(),
        }
    }

    pub(super) fn mount<FS: Filesystem>(fs: FS, mountpoint: &Path, cfg: Config) -> io::Result<()> {
        let mp = CString::new(mountpoint.as_os_str().as_bytes())?;
        let mut strs = vec![CString::new("vffs").unwrap()];
        for o in &cfg.mount_options {
            strs.push(CString::new("-o").unwrap());
            strs.push(CString::new(option(o))?);
        }
        if cfg.acl == fuser::SessionACL::All {
            strs.push(CString::new("-o").unwrap());
            strs.push(CString::new("allow_other").unwrap());
        }
        let argv: Vec<*const c_char> = strs.iter().map(|s| s.as_ptr()).collect();
        let args = FuseArgs { argc: argv.len() as c_int, argv: argv.as_ptr(), allocated: 0 };
        // SAFETY: argv and mp outlive the call; libfuse copies what it keeps.
        let ch = unsafe { fuse_mount(mp.as_ptr(), &args) };
        if ch.is_null() {
            return Err(io::Error::other("macFUSE fuse_mount failed (is macFUSE installed and allowed?)"));
        }
        // fuser owns a duplicate; the channel keeps its own for fuse_unmount.
        // SAFETY: ch is a live channel; dup returns a new descriptor we own.
        let fd = unsafe { libc::dup(fuse_chan_fd(ch)) };
        let res = if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            let acl = cfg.acl;
            // SAFETY: fd is a fresh descriptor from dup.
            Session::from_fd(fs, unsafe { OwnedFd::from_raw_fd(fd) }, acl, cfg).and_then(|s| s.run())
        };
        // SAFETY: ch came from fuse_mount and is released exactly once.
        unsafe { fuse_unmount(mp.as_ptr(), ch) };
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inodes_are_stable() {
        let mut i = Inodes::new();
        assert_eq!(i.node(1), Some(Node::Root));
        let a = i.ino(Node::Log(0));
        assert_eq!(i.ino(Node::Log(0)), a);
        assert_eq!(i.node(a), Some(Node::Log(0)));
        assert_eq!(i.node(0), None);
        assert_eq!(i.node(99), None);
    }
}
