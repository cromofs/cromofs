//! `cromod` wire protocol, version 1 (SPEC §11).
//!
//! Every message is a fixed 8-byte header and a body, little-endian:
//!
//! ```text
//! 0  u32 len    whole message, header included
//! 4  u8  kind
//! 5  u8[3] zero
//! ```
//!
//! On a `SOCK_SEQPACKET` socket one message is one packet; on a stream
//! socket (platforms without `SOCK_SEQPACKET` for `AF_UNIX`) `len` frames it.
//! The bytes are the same on both.

use cromo_format::{FType, TrackInfo};

pub const VERSION: u32 = 1;
pub const HDR: usize = 8;
/// Fixed part of an `OBJECT` body.
pub const OBJECT_FIXED: usize = 40;
/// Longest track name.
pub const MAX_NAME: usize = 64;

pub mod kind {
    pub const HELLO: u8 = 1;
    pub const PUBLISH: u8 = 2;
    pub const INFO: u8 = 3;
    pub const OBJECT: u8 = 4;
    pub const SYNC: u8 = 5;
    pub const PUBLISH_DONE: u8 = 6;
    pub const OK: u8 = 0x81;
    pub const ERR: u8 = 0x82;
    pub const DURABLE: u8 = 0x83;
}

/// `OBJECT` flags.
pub mod oflags {
    /// The publisher's clock stepped before this frame (SPEC §8).
    pub const CLOCK_DISCONT: u8 = 1;
    /// The payload is in the file descriptor passed with the message
    /// (`SCM_RIGHTS`), at the offset that follows the fixed body.
    pub const FD: u8 = 2;
    pub const KNOWN: u8 = CLOCK_DISCONT | FD;
}

/// `ERR` codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum ErrCode {
    /// No such track in the daemon's configuration.
    Unknown = 1,
    /// The connecting user may not publish this track.
    Denied = 2,
    /// The track already has a writer.
    Busy = 3,
    /// A message or frame the daemon cannot accept.
    Malformed = 4,
    /// The volume is read-only (SPEC §10): every track fails.
    ReadOnly = 5,
    /// Unsupported protocol version, or no `HELLO`.
    Version = 6,
    /// The device failed a write.
    Io = 7,
    /// Object larger than the daemon accepts.
    TooLarge = 8,
    /// Not a handle of this connection.
    BadHandle = 9,
}

impl ErrCode {
    pub fn from_u16(v: u16) -> Option<Self> {
        use ErrCode::*;
        [Unknown, Denied, Busy, Malformed, ReadOnly, Version, Io, TooLarge, BadHandle]
            .into_iter()
            .find(|c| *c as u16 == v)
    }
}

/// Handle value in an `ERR` that concerns no track.
pub const NO_HANDLE: u32 = u32::MAX;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectHdr {
    pub handle: u32,
    pub ftype: FType,
    pub flags: u8,
    pub pts: i64,
    pub dts: i64,
    /// Capture time, ns since the Unix epoch; 0: the daemon stamps arrival.
    pub wall_ns: i64,
    pub length: u32,
}

/// A track's durable state, in `DURABLE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Durable {
    pub handle: u32,
    /// Objects of this handle that are durable, counted from its `PUBLISH`.
    pub objects: u64,
    /// `pts` of the last of them (0 if none).
    pub pts: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    Hello {
        version: u32,
    },
    Publish {
        name: String,
        info: TrackInfo,
    },
    Info {
        handle: u32,
        info: TrackInfo,
    },
    /// `payload` is the inline payload, or the 8-byte fd offset with `oflags::FD`.
    Object {
        hdr: ObjectHdr,
        payload: Vec<u8>,
    },
    Sync,
    PublishDone {
        handle: u32,
    },
    /// `re` is the kind answered; `a`, `b`: `HELLO` → version, `max_inline`;
    /// `PUBLISH` → handle, 0.
    Ok {
        re: u8,
        a: u32,
        b: u32,
    },
    /// `re` is the kind answered, or 0 for an asynchronous error.
    Err {
        re: u8,
        code: u16,
        handle: u32,
        text: String,
    },
    Durable(Vec<Durable>),
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("malformed message: {0}")]
pub struct Malformed(pub &'static str);

fn start(kind: u8) -> Vec<u8> {
    vec![0, 0, 0, 0, kind, 0, 0, 0]
}

fn finish(mut b: Vec<u8>) -> Vec<u8> {
    let len = b.len() as u32;
    b[..4].copy_from_slice(&len.to_le_bytes());
    b
}

fn info_bytes(info: &TrackInfo) -> Result<Vec<u8>, Malformed> {
    info.encode().map_err(|_| Malformed("track info"))
}

/// Encode an `OBJECT` whose payload follows inline.
pub fn encode_object(h: &ObjectHdr, payload: &[u8]) -> Vec<u8> {
    let mut b = start(kind::OBJECT);
    b.reserve(OBJECT_FIXED + payload.len());
    b.extend_from_slice(&h.handle.to_le_bytes());
    b.push(h.ftype as u8);
    b.push(h.flags);
    b.extend_from_slice(&[0, 0]);
    b.extend_from_slice(&h.pts.to_le_bytes());
    b.extend_from_slice(&h.dts.to_le_bytes());
    b.extend_from_slice(&h.wall_ns.to_le_bytes());
    b.extend_from_slice(&h.length.to_le_bytes());
    b.extend_from_slice(&[0; 4]);
    b.extend_from_slice(payload);
    finish(b)
}

impl Msg {
    pub fn encode(&self) -> Result<Vec<u8>, Malformed> {
        Ok(match self {
            Msg::Hello { version } => {
                let mut b = start(kind::HELLO);
                b.extend_from_slice(&version.to_le_bytes());
                finish(b)
            }
            Msg::Publish { name, info } => {
                if name.is_empty() || name.len() > MAX_NAME {
                    return Err(Malformed("track name"));
                }
                let mut b = start(kind::PUBLISH);
                b.push(name.len() as u8);
                b.extend_from_slice(name.as_bytes());
                b.extend_from_slice(&info_bytes(info)?);
                finish(b)
            }
            Msg::Info { handle, info } => {
                let mut b = start(kind::INFO);
                b.extend_from_slice(&handle.to_le_bytes());
                b.extend_from_slice(&info_bytes(info)?);
                finish(b)
            }
            Msg::Object { hdr, payload } => encode_object(hdr, payload),
            Msg::Sync => finish(start(kind::SYNC)),
            Msg::PublishDone { handle } => {
                let mut b = start(kind::PUBLISH_DONE);
                b.extend_from_slice(&handle.to_le_bytes());
                finish(b)
            }
            Msg::Ok { re, a, b: b2 } => {
                let mut b = start(kind::OK);
                b.extend_from_slice(&[*re, 0, 0, 0]);
                b.extend_from_slice(&a.to_le_bytes());
                b.extend_from_slice(&b2.to_le_bytes());
                finish(b)
            }
            Msg::Err { re, code, handle, text } => {
                let mut b = start(kind::ERR);
                b.extend_from_slice(&[*re, 0]);
                b.extend_from_slice(&code.to_le_bytes());
                b.extend_from_slice(&handle.to_le_bytes());
                b.extend_from_slice(text.as_bytes());
                finish(b)
            }
            Msg::Durable(list) => {
                let mut b = start(kind::DURABLE);
                b.extend_from_slice(&(list.len() as u32).to_le_bytes());
                for d in list {
                    b.extend_from_slice(&d.handle.to_le_bytes());
                    b.extend_from_slice(&d.objects.to_le_bytes());
                    b.extend_from_slice(&d.pts.to_le_bytes());
                }
                finish(b)
            }
        })
    }

    /// Decode one whole message (header included).
    pub fn decode(m: &[u8]) -> Result<Msg, Malformed> {
        if m.len() < HDR || u32::from_le_bytes(m[..4].try_into().unwrap()) as usize != m.len() {
            return Err(Malformed("length"));
        }
        if m[5..8] != [0, 0, 0] {
            return Err(Malformed("header"));
        }
        let b = &m[HDR..];
        let u32_at =
            |o: usize| b.get(o..o + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap())).ok_or(Malformed("short"));
        let i64_at =
            |o: usize| b.get(o..o + 8).map(|s| i64::from_le_bytes(s.try_into().unwrap())).ok_or(Malformed("short"));
        let exact = |n: usize| if b.len() == n { Ok(()) } else { Err(Malformed("size")) };
        let info = |s: &[u8]| TrackInfo::decode(s).map_err(|_| Malformed("track info"));
        Ok(match m[4] {
            kind::HELLO => {
                exact(4)?;
                Msg::Hello { version: u32_at(0)? }
            }
            kind::PUBLISH => {
                let n = *b.first().ok_or(Malformed("short"))? as usize;
                if n == 0 || n > MAX_NAME || b.len() < 1 + n {
                    return Err(Malformed("track name"));
                }
                let name = std::str::from_utf8(&b[1..1 + n]).map_err(|_| Malformed("track name"))?.to_string();
                Msg::Publish { name, info: info(&b[1 + n..])? }
            }
            kind::INFO => Msg::Info { handle: u32_at(0)?, info: info(b.get(4..).ok_or(Malformed("short"))?)? },
            kind::OBJECT => {
                if b.len() < OBJECT_FIXED {
                    return Err(Malformed("short"));
                }
                let ftype = FType::try_from(b[4]).map_err(|_| Malformed("ftype"))?;
                if ftype.is_meta() {
                    return Err(Malformed("ftype"));
                }
                let flags = b[5];
                if flags & !oflags::KNOWN != 0 {
                    return Err(Malformed("flags"));
                }
                let hdr = ObjectHdr {
                    handle: u32_at(0)?,
                    ftype,
                    flags,
                    pts: i64_at(8)?,
                    dts: i64_at(16)?,
                    wall_ns: i64_at(24)?,
                    length: u32_at(32)?,
                };
                let payload = &b[OBJECT_FIXED..];
                let want = if flags & oflags::FD != 0 { 8 } else { hdr.length as usize };
                if payload.len() != want {
                    return Err(Malformed("object length"));
                }
                Msg::Object { hdr, payload: payload.to_vec() }
            }
            kind::SYNC => {
                exact(0)?;
                Msg::Sync
            }
            kind::PUBLISH_DONE => {
                exact(4)?;
                Msg::PublishDone { handle: u32_at(0)? }
            }
            kind::OK => {
                exact(12)?;
                Msg::Ok { re: b[0], a: u32_at(4)?, b: u32_at(8)? }
            }
            kind::ERR => {
                if b.len() < 8 {
                    return Err(Malformed("short"));
                }
                Msg::Err {
                    re: b[0],
                    code: u16::from_le_bytes([b[2], b[3]]),
                    handle: u32_at(4)?,
                    text: String::from_utf8_lossy(&b[8..]).into_owned(),
                }
            }
            kind::DURABLE => {
                let n = u32_at(0)? as usize;
                exact(4 + n * 20)?;
                Msg::Durable(
                    (0..n)
                        .map(|i| {
                            let o = 4 + i * 20;
                            Ok(Durable { handle: u32_at(o)?, objects: i64_at(o + 4)? as u64, pts: i64_at(o + 12)? })
                        })
                        .collect::<Result<_, Malformed>>()?,
                )
            }
            _ => return Err(Malformed("kind")),
        })
    }
}
