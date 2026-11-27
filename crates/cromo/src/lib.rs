//! CromoFS: a log-structured filesystem for continuous video recording on
//! managed flash. See `DESIGN.md` at the repository root.

pub mod dev;
pub mod index;
pub mod logs;
pub mod playhead;
pub mod reader;
pub mod recover;
#[cfg(any(test, feature = "sim"))]
pub mod sim;
pub mod volume;
pub mod writer;

pub use cromo_format as format;
pub use dev::{BlockDev, FileDev};
pub use index::{Dir, EpochSpan, LogIndex, LogReader, Rap, RapIter, SegEntry, TimeRange};
pub use logs::Logs;
pub use playhead::{PlayedFrame, Playhead};
pub use reader::{FrameIter, LogContents, LogFrame, Pos, SegCache, live_segments, read_log};
pub use recover::{Head, find_head};
pub use volume::{
    Error, MkfsOptions, Result, SbSource, ScanStop, ScannedRecord, SegProbe, SegmentScan, Volume, mkfs, plan,
    scan_segment,
};
pub use writer::{Frame, LogPosition, RecordRef, Recorder, WriterConfig, WriterStats};
