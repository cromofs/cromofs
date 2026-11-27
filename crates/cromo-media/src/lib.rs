//! Media helpers for CromoFS producers and readers. CromoFS itself is codec
//! agnostic; these define the payload conventions used by the tools
//! (DESIGN.md §3.2 "Payload conventions"):
//!
//! - video `avc1` / `hvc1`: samples are NAL units with 4-byte length
//!   prefixes; extradata is the `avcC` / `hvcC` record.
//! - audio `mp4a` (AAC): raw AAC frames; extradata is the AudioSpecificConfig.

pub mod adts;
pub mod h26x;
pub mod ts;

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("truncated {0}")]
    Truncated(&'static str),
    #[error("invalid {0}")]
    Invalid(&'static str),
    #[error("unsupported: {0}")]
    Unsupported(&'static str),
}

pub type Result<T> = std::result::Result<T, Error>;
