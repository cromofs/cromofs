//! VFFS: a log-structured filesystem for continuous video recording on
//! managed flash. See `DESIGN.md` at the repository root.

pub mod dev;
pub mod reader;
pub mod recover;
#[cfg(any(test, feature = "sim"))]
pub mod sim;
pub mod volume;
pub mod writer;

pub use dev::{BlockDev, FileDev};
pub use reader::{LogContents, LogFrame, live_segments, read_log};
pub use recover::{Head, find_head};
pub use vffs_format as format;
pub use volume::{
    Error, MkfsOptions, Result, SbSource, ScanStop, ScannedRecord, SegProbe, SegmentScan, Volume, mkfs, plan,
    scan_segment,
};
pub use writer::{Frame, LogPosition, RecordRef, Recorder, WriterConfig, WriterStats};
