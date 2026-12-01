//! Message transport over a Unix socket: `SOCK_SEQPACKET` where the platform
//! has it for `AF_UNIX` (Linux), else a stream socket framed by the message
//! header's length. One file descriptor may travel with a message.

use std::io::{self, IoSlice, IoSliceMut};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use nix::errno::Errno;
use nix::sys::socket::{
    AddressFamily, Backlog, ControlMessage, ControlMessageOwned, MsgFlags, Shutdown, SockFlag, SockType, UnixAddr,
    accept, bind, connect, listen, recvmsg, sendmsg, shutdown, socket,
};

use crate::proto::HDR;

fn new_socket() -> io::Result<(OwnedFd, bool)> {
    match socket(AddressFamily::Unix, SockType::SeqPacket, SockFlag::empty(), None) {
        Ok(fd) => Ok((fd, true)),
        Err(Errno::EPROTONOSUPPORT | Errno::EPROTOTYPE | Errno::ESOCKTNOSUPPORT | Errno::EAFNOSUPPORT) => {
            Ok((socket(AddressFamily::Unix, SockType::Stream, SockFlag::empty(), None)?, false))
        }
        Err(e) => Err(e.into()),
    }
}

pub struct Listener {
    fd: OwnedFd,
    path: PathBuf,
    seqpacket: bool,
}

impl Listener {
    /// Bind `path` (replacing a stale socket) with the given file mode.
    pub fn bind(path: impl AsRef<Path>, mode: u32) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let _ = std::fs::remove_file(&path);
        let (fd, seqpacket) = new_socket()?;
        bind(fd.as_raw_fd(), &UnixAddr::new(&path)?)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
        listen(&fd, Backlog::new(64)?)?;
        Ok(Listener { fd, path, seqpacket })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn accept(&self) -> io::Result<Conn> {
        loop {
            match accept(self.fd.as_raw_fd()) {
                // SAFETY: `accept` returned a new descriptor that nothing else owns.
                Ok(fd) => return Ok(Conn::new(unsafe { OwnedFd::from_raw_fd(fd) }, self.seqpacket)),
                Err(Errno::EINTR | Errno::ECONNABORTED) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// One end of a connection. `send` may be called from several threads;
/// `recv` from one.
pub struct Conn {
    fd: OwnedFd,
    seqpacket: bool,
    send_lock: Mutex<()>,
}

impl Conn {
    fn new(fd: OwnedFd, seqpacket: bool) -> Self {
        Conn { fd, seqpacket, send_lock: Mutex::new(()) }
    }

    pub fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
        let (fd, seqpacket) = new_socket()?;
        connect(fd.as_raw_fd(), &UnixAddr::new(path.as_ref())?)?;
        Ok(Conn::new(fd, seqpacket))
    }

    /// (uid, gid) of the process at the other end.
    pub fn peer(&self) -> io::Result<(u32, u32)> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let c = nix::sys::socket::getsockopt(&self.fd, nix::sys::socket::sockopt::PeerCredentials)?;
            Ok((c.uid(), c.gid()))
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let (u, g) = nix::unistd::getpeereid(&self.fd)?;
            Ok((u.as_raw(), g.as_raw()))
        }
    }

    /// Send one whole message, with `fd` attached if given. With `wait`
    /// false it never blocks: a peer that is not reading gets `WouldBlock`
    /// (and, on a stream socket, a connection that must be closed, since
    /// part of the message may have been sent).
    pub fn send(&self, msg: &[u8], fd: Option<BorrowedFd>, wait: bool) -> io::Result<()> {
        let _g = self.send_lock.lock().unwrap();
        let raw: Option<[RawFd; 1]> = fd.map(|f| [f.as_raw_fd()]);
        let mut flags = if wait { MsgFlags::empty() } else { MsgFlags::MSG_DONTWAIT };
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            flags |= MsgFlags::MSG_NOSIGNAL;
        }
        if self.seqpacket {
            flags |= MsgFlags::MSG_EOR;
        }
        let mut sent = 0;
        while sent < msg.len() {
            let cmsg: Vec<ControlMessage> = match (&raw, sent) {
                (Some(r), 0) => vec![ControlMessage::ScmRights(r)],
                _ => Vec::new(),
            };
            match sendmsg::<()>(self.fd.as_raw_fd(), &[IoSlice::new(&msg[sent..])], &cmsg, flags, None) {
                Ok(n) if self.seqpacket && n != msg.len() => return Err(io::ErrorKind::WriteZero.into()),
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => sent += n,
                Err(Errno::EINTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// One `recvmsg`; returns the byte count and keeps the first descriptor received.
    fn recv_some(&self, buf: &mut [u8], fd: &mut Option<OwnedFd>) -> io::Result<(usize, bool)> {
        let mut space = nix::cmsg_space!([RawFd; 4]);
        #[allow(unused_mut)]
        let mut flags = MsgFlags::empty();
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            flags |= MsgFlags::MSG_CMSG_CLOEXEC;
        }
        loop {
            let mut iov = [IoSliceMut::new(buf)];
            match recvmsg::<()>(self.fd.as_raw_fd(), &mut iov, Some(&mut space), flags) {
                Ok(r) => {
                    for c in r.cmsgs()? {
                        if let ControlMessageOwned::ScmRights(fds) = c {
                            for raw in fds {
                                // SAFETY: the kernel just installed this descriptor for us.
                                let owned = unsafe { OwnedFd::from_raw_fd(raw) };
                                fd.get_or_insert(owned);
                            }
                        }
                    }
                    return Ok((r.bytes, r.flags.contains(MsgFlags::MSG_TRUNC)));
                }
                Err(Errno::EINTR) => {}
                Err(Errno::ECONNRESET) => return Ok((0, false)),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Receive one whole message of at most `max` bytes into `buf`.
    /// `Ok(None)` when the peer has closed; a message cut short by the close
    /// is dropped.
    pub fn recv(&self, buf: &mut Vec<u8>, max: usize) -> io::Result<Option<Option<OwnedFd>>> {
        let mut fd = None;
        let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_string());
        if self.seqpacket {
            buf.resize(max, 0);
            let (n, trunc) = self.recv_some(buf, &mut fd)?;
            if n == 0 {
                return Ok(None);
            }
            if trunc {
                return Err(bad("message too long"));
            }
            buf.truncate(n);
            return Ok(Some(fd));
        }
        buf.resize(HDR, 0);
        let mut got = 0;
        while got < buf.len() {
            let (n, _) = self.recv_some(&mut buf[got..], &mut fd)?;
            if n == 0 {
                return Ok(None);
            }
            got += n;
            if got == HDR && buf.len() == HDR {
                let len = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
                if len < HDR || len > max {
                    return Err(bad("message length"));
                }
                buf.resize(len, 0);
            }
        }
        Ok(Some(fd))
    }

    /// Close both directions; a blocked `recv` returns.
    pub fn shutdown(&self) {
        let _ = shutdown(self.fd.as_raw_fd(), Shutdown::Both);
    }
}
