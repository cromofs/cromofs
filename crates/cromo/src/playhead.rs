//! Playhead: one stream's frames in decode order, positioned by time (§9).
//!
//! A [`Playhead`] is the read side for players and transports (MSE, Media
//! over QUIC, WebRTC, …): it yields frames, not files. Containers and
//! packetization belong to the application.
//!
//! The playhead stores only its position. Each call borrows a
//! [`LogReader`], so the reader can be [refreshed](LogReader::refresh)
//! between calls (live playback): a playhead at the end of the recording
//! returns `None`, and after a refresh it continues from its last frame,
//! skipping anything the ring reclaimed in the meantime.
//!
//! ```ignore
//! let mut video = Playhead::new(0);
//! video.seek_time(&rd, None, t);                       // latest epoch covering t
//! let start = video.next(&rd).unwrap();                // KEY (maybe lead-in for a SEEK_P)
//! let mut audio = Playhead::new(1);
//! audio.seek_time(&rd, Some(start.frame.epoch), start.frame.t_key);
//! ```

use cromo_format::{FType, StreamInfo, StreamKind};

use crate::dev::BlockDev;
use crate::index::{Dir, EpochSpan, LogReader, Rap};
use crate::reader::{FrameIter, LogFrame, Pos};

/// A frame read by a [`Playhead`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayedFrame {
    pub frame: LogFrame,
    /// The `KEY` a `SEEK_P` start depends on: decode it, don't display it.
    /// (Frames before the requested time are lead-in too; compare `t_key`.)
    pub lead_in: bool,
    /// A `KEY` whose stream configuration differs from the previous `KEY`'s
    /// since the last seek; see [`Playhead::stream_info`].
    pub config_changed: bool,
}

/// Position in one stream of one log; see the [module docs](self).
///
/// Video streams (and streams with RAPs but no `INFO`) start decoding at a
/// random-access point. Other streams (audio) start at the frame itself.
pub struct Playhead<'a, D: BlockDev> {
    stream: u8,
    /// Where decoding last started: a RAP, or a frame of a non-RAP stream.
    start: Option<Pos>,
    /// First frame to return after a seek (inclusive).
    from: Option<Pos>,
    /// Last frame returned; reading resumes after it.
    last: Option<Pos>,
    /// A `SEEK_P` start's `KEY`, returned first.
    lead_in: Option<LogFrame>,
    /// Frames from `last` (or `from`) onward, all streams. Dropped at the end
    /// of the index snapshot and recreated on the next call.
    iter: Option<FrameIter<'a, D>>,
    info: Option<StreamInfo>,
    /// Segment `info` was read for.
    info_seq: u64,
    key_info: Option<StreamInfo>,
}

impl<'a, D: BlockDev> Playhead<'a, D> {
    /// An unpositioned playhead on `stream`: [`next`](Self::next) returns
    /// `None` until a seek succeeds.
    pub fn new(stream: u8) -> Self {
        Playhead {
            stream,
            start: None,
            from: None,
            last: None,
            lead_in: None,
            iter: None,
            info: None,
            info_seq: 0,
            key_info: None,
        }
    }

    pub fn stream(&self) -> u8 {
        self.stream
    }

    /// Where decoding last started (after a seek), if positioned.
    pub fn start(&self) -> Option<Pos> {
        self.start
    }

    /// Configuration in effect at the last frame read.
    pub fn stream_info(&self) -> Option<&StreamInfo> {
        self.info.as_ref()
    }

    /// Seek to wall time `t` (ns) in clock epoch `epoch`, or with `None` in
    /// the latest epoch whose time range covers `t`. The target is the
    /// stream's first frame there with `t_key ≥ t`. A video stream starts
    /// decoding at the RAP at or before it; at the ring tail, where that RAP
    /// or the `KEY` it depends on is gone, at the next decodable RAP of the
    /// epoch. Frames before `t` are decoder lead-in. Returns whether a
    /// start was found; if not, the playhead is unchanged.
    pub fn seek_time(&mut self, rd: &LogReader<'a, D>, epoch: Option<u32>, t: i64) -> bool {
        let Some(span) =
            rd.index().spans.iter().rev().find(|s| s.covers(t) && epoch.is_none_or(|e| s.epoch == e)).copied()
        else {
            return false;
        };
        let e = rd.index().entries[span.first];
        let span_start = Pos { seg_seq: e.seq, seg_idx: e.idx, offset: 0 };
        if self.has_raps(rd, span_start) {
            let before = rd.rap_at_or_before(self.stream, &span, t);
            if before.is_some_and(|r| self.try_rap(rd, &r)) {
                return true;
            }
            let (from, incl) = before.map_or((span_start, true), |r| (r.pos, false));
            let mut after = rd
                .raps(self.stream, from, Dir::Forward, incl)
                .take_while(|r| r.epoch <= span.epoch)
                .filter(|r| r.epoch == span.epoch);
            after.any(|r| self.try_rap(rd, &r))
        } else {
            self.seek_frame(rd, &span, t)
        }
    }

    /// Step to the next (`Forward`) or previous (`Backward`) decodable RAP
    /// from where decoding last started, across epochs (trick play).
    pub fn seek_rap(&mut self, rd: &LogReader<'a, D>, dir: Dir) -> bool {
        let Some(from) = self.start else { return false };
        let mut it = rd.raps(self.stream, from, dir, false);
        it.any(|r| self.try_rap(rd, &r))
    }

    /// Seek to the oldest recording still in the log.
    pub fn seek_oldest(&mut self, rd: &LogReader<'a, D>) -> bool {
        let Some(e) = rd.index().entries.first() else { return false };
        let pos = Pos { seg_seq: e.seq, seg_idx: e.idx, offset: 0 };
        if self.has_raps(rd, pos) {
            let mut it = rd.raps(self.stream, pos, Dir::Forward, true);
            it.any(|r| self.try_rap(rd, &r))
        } else {
            let f = rd.frames_from(pos).find(|f| f.stream_id == self.stream);
            f.is_some_and(|f| self.start_at(f.pos(), None))
        }
    }

    /// Seek to the live edge: the newest decodable RAP (video), or the
    /// newest frame (other streams). To keep audio in step with video, seek
    /// it with [`seek_time`](Self::seek_time) to the video start instead.
    pub fn seek_newest(&mut self, rd: &LogReader<'a, D>) -> bool {
        let Some(e) = rd.index().entries.last() else { return false };
        let end = Pos { seg_seq: e.seq, seg_idx: e.idx, offset: u32::MAX };
        if self.has_raps(rd, end) {
            let mut it = rd.raps(self.stream, end, Dir::Backward, false);
            it.any(|r| self.try_rap(rd, &r))
        } else {
            let last_seg = Pos { offset: 0, ..end };
            let f = rd.frames_from(last_seg).filter(|f| f.stream_id == self.stream).last();
            f.is_some_and(|f| self.start_at(f.pos(), None))
        }
    }

    /// The next frame of the stream in decode (log) order, or `None` at the
    /// end of the reader's index (refresh the reader to read further).
    /// `clock_discont` on the frame marks clock steps.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self, rd: &LogReader<'a, D>) -> Option<PlayedFrame> {
        if let Some(f) = self.lead_in.take() {
            return Some(self.emit(rd, f, true));
        }
        let resume = self.last.or(self.from)?;
        let iter = self.iter.get_or_insert_with(|| rd.frames_from(resume));
        for f in iter.by_ref() {
            let p = f.pos();
            let seen = match self.last {
                Some(l) => p <= l,
                None => self.from.is_some_and(|s| p < s),
            };
            if f.stream_id != self.stream || seen {
                continue;
            }
            self.last = Some(p);
            return Some(self.emit(rd, f, false));
        }
        self.iter = None;
        None
    }

    /// [`next`](Self::next) as an iterator, until the end of the index.
    pub fn frames<'p>(&'p mut self, rd: &'p LogReader<'a, D>) -> impl Iterator<Item = PlayedFrame> + 'p {
        std::iter::from_fn(move || self.next(rd))
    }

    /// Whether the stream starts decoding at RAPs: video by its `INFO` at
    /// `pos`; without one, whether it has any RAP in the log.
    fn has_raps(&self, rd: &LogReader<'a, D>, pos: Pos) -> bool {
        match rd.stream_info(pos, self.stream) {
            Some(si) => si.kind == StreamKind::Video,
            None => rd.index().entries.first().is_some_and(|e| {
                let oldest = Pos { seg_seq: e.seq, seg_idx: e.idx, offset: 0 };
                rd.raps(self.stream, oldest, Dir::Forward, true).next().is_some()
            }),
        }
    }

    /// Non-RAP stream: start at its first frame in `span` with `t_key ≥ t`.
    fn seek_frame(&mut self, rd: &LogReader<'a, D>, span: &EpochSpan, t: i64) -> bool {
        let f = rd
            .frames_at_time(span, t)
            .take_while(|f| f.epoch <= span.epoch)
            .find(|f| f.stream_id == self.stream && f.epoch == span.epoch && f.t_key >= t);
        f.is_some_and(|f| self.start_at(f.pos(), None))
    }

    /// Start at `rap` if it can be decoded: it and the `KEY` it depends on
    /// are still readable.
    fn try_rap(&mut self, rd: &LogReader<'a, D>, rap: &Rap) -> bool {
        let Some(key) = rd.key_for(rap) else { return false };
        let lead = if rap.ftype == FType::Key {
            None
        } else {
            match rd.frame_at(key.pos) {
                Some(f) => Some(f),
                None => return false,
            }
        };
        rd.frame_at(rap.pos).is_some() && self.start_at(rap.pos, lead)
    }

    fn start_at(&mut self, pos: Pos, lead_in: Option<LogFrame>) -> bool {
        self.start = Some(pos);
        self.from = Some(pos);
        self.last = None;
        self.lead_in = lead_in;
        self.iter = None;
        self.info = None;
        self.info_seq = 0;
        self.key_info = None;
        true
    }

    fn emit(&mut self, rd: &LogReader<'a, D>, frame: LogFrame, lead_in: bool) -> PlayedFrame {
        let key = frame.ftype == FType::Key;
        if key || self.info.is_none() || self.info_seq != frame.seg_seq {
            if let Some(si) = rd.stream_info(frame.pos(), self.stream) {
                self.info = Some(si);
            }
            self.info_seq = frame.seg_seq;
        }
        let mut config_changed = false;
        if key {
            config_changed = self.key_info.is_some() && self.key_info != self.info;
            self.key_info.clone_from(&self.info);
        }
        PlayedFrame { frame, lead_in, config_changed }
    }
}
