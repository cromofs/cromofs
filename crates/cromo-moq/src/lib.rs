//! CromoFS as Media over QUIC tracks (SPEC §13): the mapping, not a
//! transport. MoQ Transport is still a draft; what is fixed here is what a
//! publisher and an origin must agree on whatever the wire looks like:
//! which frames form a group, the group and object IDs, the catalog, the
//! timeline, and which source serves a group.
//!
//! IDs come from log position, so a segment copied to a bucket
//! (`cromo-sync`) yields the same groups, IDs and payloads as the card.

pub mod catalog;
pub mod origin;

use cromo::{BlockDev, LogFrame, LogReader, Pos};
use cromo_format::{FType, TrackInfo, TrackKind};

/// Bits of a group ID that hold `rec_idx`.
pub const REC_BITS: u32 = 24;

/// The group ID of a group whose first frame is record `rec_idx` of segment
/// `seg_seq` (R13.2). It fits MoQ's 62-bit IDs and increases in write order.
pub fn group_id(seg_seq: u64, rec_idx: u32) -> u64 {
    debug_assert!(rec_idx < 1 << REC_BITS && seg_seq < 1 << (62 - REC_BITS));
    seg_seq << REC_BITS | rec_idx as u64
}

/// `(seg_seq, rec_idx)` of a group ID.
pub fn split_id(id: u64) -> (u64, u32) {
    (id >> REC_BITS, (id & ((1 << REC_BITS) - 1)) as u32)
}

/// Where a track's groups begin (R13.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cadence {
    /// Video: a group is a `KEY` frame and everything up to the next.
    Key,
    /// Audio and metadata: a group is one wall-clock second of one epoch.
    Second,
}

impl Cadence {
    pub fn of(info: &TrackInfo) -> Self {
        if info.kind == TrackKind::Video { Cadence::Key } else { Cadence::Second }
    }
}

/// One frame as a MoQ object: the payload as stored, with what the
/// low-overhead container's header extensions carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    /// Index within the group, from 0.
    pub id: u64,
    pub ftype: FType,
    /// Media timestamp in the track's timebase, and in microseconds.
    pub pts: i64,
    pub pts_us: i64,
    /// Capture time, ns since the Unix epoch.
    pub t_key: i64,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub id: u64,
    pub epoch: u32,
    /// Capture time of the first frame.
    pub t_key: i64,
    pub objects: Vec<Object>,
}

/// A `timeline` track entry: where a group is in time (R13.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimelineEntry {
    pub group: u64,
    pub epoch: u32,
    pub t_key: i64,
}

/// One track of one log as MoQ groups.
pub struct Track<'r, 'a, D: BlockDev> {
    rd: &'r LogReader<'a, D>,
    track: u8,
    cadence: Cadence,
    /// The track's timebase, for `pts_us`.
    timebase: (u32, u32),
}

/// Second and epoch of a frame: a `Second` group is the frames that share them.
fn second(f: &LogFrame) -> (u32, i64) {
    (f.epoch, f.t_key.div_euclid(1_000_000_000))
}

impl<'r, 'a, D: BlockDev> Track<'r, 'a, D> {
    pub fn new(rd: &'r LogReader<'a, D>, track: u8, info: &TrackInfo) -> Self {
        Track { rd, track, cadence: Cadence::of(info), timebase: (info.timebase_num, info.timebase_den) }
    }

    pub fn cadence(&self) -> Cadence {
        self.cadence
    }

    fn object(&self, id: u64, f: LogFrame) -> Object {
        let (num, den) = (self.timebase.0 as i128, self.timebase.1.max(1) as i128);
        let pts_us = (f.pts as i128 * 1_000_000 * num / den) as i64;
        Object { id, ftype: f.ftype, pts: f.pts, pts_us, t_key: f.t_key, payload: f.data }
    }

    /// The track's frames from the start of the segment at index entry `i`.
    fn frames_from(&self, i: usize) -> impl Iterator<Item = LogFrame> + 'r {
        let track = self.track;
        let e = self.rd.index().entries.get(i);
        let pos = e.map(|e| Pos { seg_seq: e.seq, seg_idx: e.idx, offset: 0 });
        pos.into_iter().flat_map(|p| self.rd.frames_from(p)).filter(move |f| f.track_id == track)
    }

    /// Whole groups from index entry `i` on, in order. A group counts only
    /// from a start that the stored frames themselves show: a `KEY`, or a
    /// frame in another second or epoch than the track's frame before it.
    /// So frames before the first such start are not served, and the same
    /// groups come out wherever the reading begins and whichever copy of
    /// the segments is read. The last group is whole only once the frame
    /// that starts the next one exists; with `open_tail` it is returned
    /// as far as it goes (the live edge).
    fn groups_from(&self, i: usize, open_tail: bool) -> impl Iterator<Item = Group> + '_ {
        let mut frames = self.frames_from(i).peekable();
        let mut prev: Option<(u32, i64)> = None;
        let cadence = self.cadence;
        let starts = move |f: &LogFrame, prev: Option<(u32, i64)>| match cadence {
            Cadence::Key => f.ftype == FType::Key,
            Cadence::Second => prev.is_some_and(|p| p != second(f)),
        };
        std::iter::from_fn(move || {
            // Find the next start.
            let first = loop {
                let f = frames.next()?;
                let is_start = starts(&f, prev);
                prev = Some(second(&f));
                if is_start {
                    break f;
                }
            };
            let mut g = Group {
                id: group_id(first.seg_seq, first.rec_idx),
                epoch: first.epoch,
                t_key: first.t_key,
                objects: Vec::new(),
            };
            g.objects.push(self.object(0, first));
            loop {
                match frames.peek() {
                    None => return open_tail.then_some(g),
                    Some(f) if starts(f, prev) => return Some(g),
                    Some(_) => {
                        let f = frames.next().unwrap();
                        prev = Some(second(&f));
                        g.objects.push(self.object(g.objects.len() as u64, f));
                    }
                }
            }
        })
    }

    /// Every whole group the source holds, oldest first.
    pub fn groups(&self) -> impl Iterator<Item = Group> + '_ {
        self.groups_from(0, false)
    }

    /// Whole groups with IDs above `after`, oldest first: what a publisher
    /// sends after a refresh, and what a subscriber that has `after` gets next.
    pub fn groups_after(&self, after: u64) -> impl Iterator<Item = Group> + '_ {
        let i = self.entry_before(split_id(after).0);
        self.groups_from(i, false).filter(move |g| g.id > after)
    }

    /// The index entry to start reading at so that a group starting in
    /// segment `seq` is recognized: the segment before it, whose last frame
    /// decides whether a `Second` group starts at the segment's first.
    fn entry_before(&self, seq: u64) -> usize {
        let i = self.rd.index().entries.partition_point(|e| e.seq < seq);
        i.saturating_sub(1)
    }

    /// `FETCH`: the group with this ID, whole; `None` if the source does not
    /// hold it (reclaimed, never recorded, not uploaded) or it is not a
    /// group's ID. Never another lap's data: the segment must still carry
    /// the sequence number (R13.4).
    pub fn fetch(&self, id: u64) -> Option<Group> {
        let (seq, _) = split_id(id);
        let entries = &self.rd.index().entries;
        entries.binary_search_by_key(&seq, |e| e.seq).ok()?;
        self.groups_from(self.entry_before(seq), true).take_while(|g| g.id <= id).find(|g| g.id == id)
    }

    /// The live edge (R13.6): the newest group that has started, as far as
    /// it goes. A video subscriber joins at the newest `KEY`.
    pub fn latest(&self) -> Option<Group> {
        let n = self.rd.index().entries.len();
        // The newest start is in one of the last segments; go back until one is found.
        (0..n).rev().find_map(|i| self.groups_from(i, true).last())
    }

    /// The `timeline` track: one entry per whole group (R13.5).
    pub fn timeline(&self) -> Vec<TimelineEntry> {
        self.groups().map(|g| TimelineEntry { group: g.id, epoch: g.epoch, t_key: g.t_key }).collect()
    }
}

/// The group to `FETCH` for wall time `t`: the last one that starts at or
/// before `t`, in `epoch` if given, else in the newest epoch that has one.
pub fn group_at(timeline: &[TimelineEntry], epoch: Option<u32>, t: i64) -> Option<u64> {
    let fits = |e: &&TimelineEntry| e.t_key <= t && epoch.is_none_or(|ep| ep == e.epoch);
    let best = timeline.iter().filter(fits).max_by_key(|e| (e.epoch, e.t_key, e.group))?;
    Some(best.group)
}
