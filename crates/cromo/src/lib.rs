//! CromoFS: a log-structured filesystem for continuous video recording on
//! managed flash. See `SPEC.md` at the repository root.

pub mod adaptive;
pub mod dev;
pub mod index;
pub mod logs;
pub mod multi;
pub mod playhead;
pub mod pool;
pub mod reader;
pub mod recover;
pub mod repair;
#[cfg(any(test, feature = "sim"))]
pub mod sim;
pub mod volume;
pub mod writer;

pub use adaptive::{AdaptiveFrame, AdaptivePlayhead, AdaptivePolicy, Alternate};
pub use cromo_format as format;
pub use dev::{BlockDev, FileDev, MemberInfo, MemberState};
pub use index::{Dir, EpochSpan, LogIndex, LogReader, Rap, RapIter, SegEntry, TimeRange};
pub use logs::Logs;
pub use multi::MultiDev;
pub use playhead::{PlayedFrame, Playhead};
pub use pool::{Choice, Members, Pool, Zone, ZoneTable};
pub use reader::{FrameIter, LogContents, LogFrame, Pos, SegCache, live_segments, read_log};
pub use recover::{Head, LiveMap, Run, find_head, live_map};
pub use repair::{Candidate, find_superblocks, write_superblocks};
pub use volume::{
    Error, MkfsOptions, Result, SbSource, ScanStop, ScannedRecord, SegProbe, SegmentScan, Volume, mkfs, mkfs_multi,
    plan, plan_multi, scan_segment, scan_segment_padded,
};
pub use writer::{Frame, LogPosition, RecordRef, Recorder, WriterConfig, WriterStats};
