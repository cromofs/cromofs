//! Cloud mirror (SPEC §12): copy a volume's closed segments to an object
//! store as bandwidth permits, and read a volume back from the card, the
//! store, or both.
//!
//! - [`store`]: the object store interface, with an in-memory store and a
//!   directory-backed one.
//! - [`upload`]: the uploader. Read-only on the card; its only state is
//!   the bucket.
//! - [`chunk`]: index chunks, one entry per uploaded segment.
//! - [`source`]: a read-only device assembled from segment sources, so
//!   `cromo::LogReader` and `cromo::Playhead` play from a bucket, or from
//!   the card with the bucket behind it.

pub mod chunk;
pub mod source;
pub mod store;
pub mod upload;

pub use source::{CardSource, Got, ObjectSource, SegmentSource, VirtualDev};
pub use store::{DirStore, MemStore, ObjectStore};
pub use upload::{Step, SyncConfig, SyncStats, Uploader};

/// Object keys (R12.1). Sequence numbers are 16 hex digits, so keys sort
/// by sequence.
pub mod keys {
    pub fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// `<prefix>/<vol_uuid>`, without a leading slash for an empty prefix.
    pub fn volume(prefix: &str, vol_uuid: &[u8; 16]) -> String {
        let p = prefix.trim_matches('/');
        if p.is_empty() { hex(vol_uuid) } else { format!("{p}/{}", hex(vol_uuid)) }
    }

    pub fn superblock(vol: &str) -> String {
        format!("{vol}/superblock")
    }

    pub fn seg_prefix(vol: &str, log: &str) -> String {
        format!("{vol}/{log}/seg/")
    }

    pub fn seg(vol: &str, log: &str, seq: u64) -> String {
        format!("{vol}/{log}/seg/{seq:016x}")
    }

    pub fn idx(vol: &str, log: &str, first_seq: u64) -> String {
        format!("{vol}/{log}/idx/{first_seq:016x}")
    }

    /// The sequence number a segment or index key ends in.
    pub fn seq_of(key: &str) -> Option<u64> {
        let tail = key.rsplit('/').next()?;
        (tail.len() == 16).then(|| u64::from_str_radix(tail, 16).ok())?
    }
}
