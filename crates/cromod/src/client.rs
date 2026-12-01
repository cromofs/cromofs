//! A publisher: connects to a daemon and sends frames.

use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::path::Path;

use cromo_format::{FType, TrackInfo};

use crate::proto::{self, Durable, ErrCode, Msg, ObjectHdr, encode_object, kind, oflags};
use crate::sock::Conn;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    /// The daemon answered `ERR`.
    #[error("refused ({code:?}): {text}")]
    Refused { code: Option<ErrCode>, text: String },
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("the daemon closed the connection")]
    Closed,
}

type Result<T> = std::result::Result<T, ClientError>;

/// One frame to publish.
#[derive(Debug, Clone, Copy)]
pub struct Object<'a> {
    pub ftype: FType,
    pub pts: i64,
    pub dts: i64,
    /// 0: the daemon stamps the arrival time.
    pub wall_ns: i64,
    pub discont: bool,
    pub data: &'a [u8],
}

/// An asynchronous error from the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncErr {
    pub code: Option<ErrCode>,
    pub handle: u32,
    pub text: String,
}

pub struct Client {
    conn: Conn,
    max_inline: u32,
    buf: Vec<u8>,
    /// Asynchronous errors seen while waiting for replies.
    pub errors: Vec<AsyncErr>,
}

/// An unnamed file to pass a large payload in.
fn payload_file(data: &[u8]) -> io::Result<File> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let f = File::from(nix::sys::memfd::memfd_create("cromo-object", nix::sys::memfd::MFdFlags::MFD_CLOEXEC)?);
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let f = {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "cromo-obj-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let f = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&p)?;
        std::fs::remove_file(&p)?;
        f
    };
    f.write_all_at(data, 0)?;
    Ok(f)
}

impl Client {
    pub fn connect(path: impl AsRef<Path>) -> Result<Self> {
        let mut c = Client { conn: Conn::connect(path)?, max_inline: 0, buf: Vec::new(), errors: Vec::new() };
        c.send(&Msg::Hello { version: proto::VERSION })?;
        match c.reply(kind::HELLO)? {
            Msg::Ok { b, .. } => c.max_inline = b,
            m => return Err(ClientError::Protocol(format!("unexpected reply {m:?}"))),
        }
        Ok(c)
    }

    /// Largest payload sent inline; larger ones go in a file descriptor.
    pub fn max_inline(&self) -> u32 {
        self.max_inline
    }

    fn send(&self, m: &Msg) -> Result<()> {
        let b = m.encode().map_err(|e| ClientError::Protocol(e.to_string()))?;
        Ok(self.conn.send(&b, None, true)?)
    }

    /// Next message from the daemon; asynchronous errors go to `errors`.
    fn reply(&mut self, re: u8) -> Result<Msg> {
        loop {
            let max = 64 * 1024;
            if self.conn.recv(&mut self.buf, max)?.is_none() {
                return Err(ClientError::Closed);
            }
            match Msg::decode(&self.buf).map_err(|e| ClientError::Protocol(e.to_string()))? {
                Msg::Err { re: 0, code, handle, text } => {
                    self.errors.push(AsyncErr { code: ErrCode::from_u16(code), handle, text });
                }
                Msg::Err { re: r, code, text, .. } if r == re => {
                    return Err(ClientError::Refused { code: ErrCode::from_u16(code), text });
                }
                Msg::Ok { re: r, .. } if r != re => {
                    return Err(ClientError::Protocol(format!("reply to {r}, expected {re}")));
                }
                m => return Ok(m),
            }
        }
    }

    /// Open a track for writing. Returns its handle.
    pub fn publish(&mut self, name: &str, info: &TrackInfo) -> Result<u32> {
        self.send(&Msg::Publish { name: name.to_string(), info: info.clone() })?;
        match self.reply(kind::PUBLISH)? {
            Msg::Ok { a, .. } => Ok(a),
            m => Err(ClientError::Protocol(format!("unexpected reply {m:?}"))),
        }
    }

    /// The track's configuration changed (new parameter sets).
    pub fn info(&mut self, handle: u32, info: &TrackInfo) -> Result<()> {
        self.send(&Msg::Info { handle, info: info.clone() })
    }

    /// Send one frame: inline if it fits, else in a file descriptor. Blocks
    /// while the daemon's queue is full.
    pub fn object(&mut self, handle: u32, o: &Object) -> Result<()> {
        if o.data.len() <= self.max_inline as usize {
            let h = self.hdr(handle, o, 0);
            return Ok(self.conn.send(&encode_object(&h, o.data), None, true)?);
        }
        let f = payload_file(o.data)?;
        self.object_fd(handle, o, f.as_fd(), 0)
    }

    /// Send one frame whose payload is `o.data.len()` bytes at `offset` of
    /// `fd` (`o.data` itself is not sent).
    pub fn object_fd(&mut self, handle: u32, o: &Object, fd: std::os::fd::BorrowedFd, offset: u64) -> Result<()> {
        let h = self.hdr(handle, o, oflags::FD);
        Ok(self.conn.send(&encode_object(&h, &offset.to_le_bytes()), Some(fd), true)?)
    }

    fn hdr(&self, handle: u32, o: &Object, flags: u8) -> ObjectHdr {
        ObjectHdr {
            handle,
            ftype: o.ftype,
            flags: flags | if o.discont { oflags::CLOCK_DISCONT } else { 0 },
            pts: o.pts,
            dts: o.dts,
            wall_ns: o.wall_ns,
            length: o.data.len() as u32,
        }
    }

    /// Wait for the next commit; returns what is durable of each track this
    /// connection has open.
    pub fn sync(&mut self) -> Result<Vec<Durable>> {
        self.send(&Msg::Sync)?;
        match self.reply(kind::SYNC)? {
            Msg::Durable(d) => Ok(d),
            m => Err(ClientError::Protocol(format!("unexpected reply {m:?}"))),
        }
    }

    /// Close a track.
    pub fn done(&mut self, handle: u32) -> Result<()> {
        self.send(&Msg::PublishDone { handle })
    }
}
