//! VFFS: a log-structured filesystem for continuous video recording on
//! managed flash. See `DESIGN.md` at the repository root.

pub mod dev;
#[cfg(any(test, feature = "sim"))]
pub mod sim;
pub mod volume;

pub use dev::{BlockDev, FileDev};
pub use vffs_format as format;
pub use volume::{
    Error, MkfsOptions, Result, SbSource, ScanStop, ScannedRecord, SegProbe, SegmentScan, Volume, mkfs, plan,
    scan_segment,
};
