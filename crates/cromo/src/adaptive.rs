//! AdaptivePlayhead: one camera recorded at several resolutions, played as
//! one track (SPEC.md §9).
//!
//! Each resolution is an *alternate*: a `(log, track)` video track of the
//! same scene. The HD ring is shorter than the SD ring, and HD may have gaps
//! (motion-gated recording), so the best resolution available changes along
//! the timeline. An [`AdaptivePlayhead`] drives one [`Playhead`] per
//! alternate and switches between them where the target can start decoding,
//! within the limit the application sets ([`AdaptivePolicy`]). The frames it
//! returns for display are continuous in wall time: none twice, and no time
//! skipped while an allowed alternate covers it.
//!
//! Audio is not handled here: it is recorded once, and the application
//! plays it with its own `Playhead`, aligned by `t_key`.

use std::collections::VecDeque;

use cromo_format::{FType, TrackInfo, TrackKind};

use crate::dev::BlockDev;
use crate::index::{Dir, EpochSpan, LogReader, Rap};
use crate::logs::Logs;
use crate::playhead::{PlayedFrame, Playhead};
use crate::reader::LogFrame;
use crate::volume::{Error, Result};

/// One resolution tier: a video track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Alternate {
    pub log: u16,
    pub track: u8,
}

/// Which alternates may be played.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AdaptivePolicy {
    /// The best alternate available.
    #[default]
    Auto,
    /// The best available alternate no taller than `height`; if none is
    /// that small, the smallest one.
    Max { height: u32 },
    /// This alternate only (an index into the list given to
    /// [`AdaptivePlayhead::new`]): no fallback, its gaps are skipped.
    Fixed(usize),
}

/// A frame read by an [`AdaptivePlayhead`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdaptiveFrame {
    pub frame: LogFrame,
    /// Index of the alternate it comes from.
    pub alternate: usize,
    /// Decode, don't display: the `KEY` a `SEEK_P` start depends on, and
    /// after a forced switch every frame before the time playback resumes.
    pub lead_in: bool,
    /// The first frame from another alternate than the frame before: a
    /// random-access point. See [`AdaptivePlayhead::track_info`].
    pub switched: bool,
    pub config_changed: bool,
}

/// Default for [`AdaptivePlayhead::set_max_gap`]: 2 s.
pub const DEFAULT_MAX_GAP_NS: i64 = 2_000_000_000;

struct Alt<'a, D: BlockDev> {
    at: Alternate,
    ph: Playhead<'a, D>,
    pixels: u64,
    height: u32,
}

/// Plays the best allowed alternate along the timeline; see the
/// [module docs](self).
pub struct AdaptivePlayhead<'a, D: BlockDev> {
    alts: Vec<Alt<'a, D>>,
    policy: AdaptivePolicy,
    max_gap: i64,
    cur: Option<usize>,
    /// The current alternate's next frame, read ahead.
    ahead: Option<PlayedFrame>,
    /// `t_key` of the last frame returned for display, and its epoch in
    /// the current alternate's log.
    last: Option<i64>,
    cur_epoch: Option<u32>,
    /// After a forced switch: frames before this time are lead-in.
    resume_at: Option<i64>,
    /// A switch waiting for the target's RAP at this time: (alternate, RAP).
    plan: Option<(usize, Rap)>,
    /// The next frame returned is the first of a new alternate.
    switched: bool,
    /// Look for a better alternate at the next frame, not only at the next
    /// RAP: the policy changed, or a better one is there but its next RAP is
    /// not yet (the live edge).
    recheck: bool,
    ready: VecDeque<AdaptiveFrame>,
}

impl<'a, D: BlockDev> AdaptivePlayhead<'a, D> {
    /// A playhead over `alternates`, unpositioned until a seek.
    pub fn new(logs: &Logs<'a, D>, alternates: &[Alternate]) -> Result<Self> {
        if alternates.is_empty() {
            return Err(Error::InvalidArgument("no alternates".into()));
        }
        let mut alts = Vec::new();
        for &at in alternates {
            let info = logs.get(at.log)?.latest_tracks().into_iter().find(|(id, _)| *id == at.track).map(|(_, i)| i);
            let (w, h) = info.map_or((0, 0), |i| (i.width, i.height));
            alts.push(Alt { at, ph: Playhead::new(at.track), pixels: w as u64 * h as u64, height: h });
        }
        Ok(AdaptivePlayhead {
            alts,
            policy: AdaptivePolicy::Auto,
            max_gap: DEFAULT_MAX_GAP_NS,
            cur: None,
            ahead: None,
            last: None,
            cur_epoch: None,
            resume_at: None,
            plan: None,
            switched: false,
            recheck: false,
            ready: VecDeque::new(),
        })
    }

    /// Every video track on the volume as one set of alternates: assumes one
    /// camera per volume.
    pub fn auto(logs: &Logs<'a, D>) -> Result<Self> {
        let mut alternates = Vec::new();
        for log in 0..logs.volume().superblock().logs.len() as u16 {
            for (track, info) in logs.get(log)?.latest_tracks() {
                if info.kind == TrackKind::Video {
                    alternates.push(Alternate { log, track });
                }
            }
        }
        Self::new(logs, &alternates)
    }

    pub fn alternates(&self) -> Vec<Alternate> {
        self.alts.iter().map(|a| a.at).collect()
    }

    /// The alternate being played.
    pub fn alternate(&self) -> Option<usize> {
        self.cur
    }

    /// Takes effect at the target alternate's next random-access point.
    pub fn set_policy(&mut self, policy: AdaptivePolicy) {
        self.policy = policy;
        self.plan = None;
        self.recheck = true;
    }

    /// Two consecutive frames further apart than this are a gap (ns).
    pub fn set_max_gap(&mut self, ns: i64) {
        self.max_gap = ns;
    }

    /// Configuration of the alternate being played, at the last frame read.
    pub fn track_info(&self) -> Option<&TrackInfo> {
        self.alts[self.cur?].ph.track_info()
    }

    /// An alternate that had recorded nothing when the playhead was made has
    /// no known size: read its `INFO` once it has one.
    fn learn_sizes(&mut self, logs: &Logs<'a, D>) {
        for a in self.alts.iter_mut().filter(|a| a.pixels == 0) {
            let Ok(rd) = logs.get(a.at.log) else { continue };
            if let Some((_, i)) = rd.latest_tracks().into_iter().find(|(id, _)| *id == a.at.track) {
                (a.pixels, a.height) = (i.width as u64 * i.height as u64, i.height);
            }
        }
    }

    /// Allowed alternates, the preferred first.
    fn ranked(&self) -> Vec<usize> {
        let mut all: Vec<usize> = (0..self.alts.len()).collect();
        all.sort_by_key(|&i| (std::cmp::Reverse(self.alts[i].pixels), i));
        match self.policy {
            AdaptivePolicy::Auto => all,
            AdaptivePolicy::Fixed(i) => all.into_iter().filter(|&a| a == i).collect(),
            AdaptivePolicy::Max { height } => {
                let fit: Vec<usize> = all.iter().copied().filter(|&i| self.alts[i].height <= height).collect();
                if fit.is_empty() { all.last().copied().into_iter().collect() } else { fit }
            }
        }
    }

    /// The span of `rd` that corresponds, at wall time `t`, to the span the
    /// current alternate is in. Epochs are counted per log, so spans are
    /// matched by rank among those covering `t`, the latest with the latest.
    /// `None` if `rd` has fewer such spans than the current log: ambiguous.
    fn span_at(&self, logs: &Logs<'a, D>, rd: &LogReader<'a, D>, t: i64) -> Option<EpochSpan> {
        let covering: Vec<EpochSpan> = rd.index().spans.iter().filter(|s| s.covers(t)).copied().collect();
        let (rank, count) = match (self.cur, self.cur_epoch) {
            (Some(c), Some(epoch)) => {
                let cur = logs.get(self.alts[c].at.log).ok()?;
                let mine: Vec<&EpochSpan> = cur.index().spans.iter().filter(|s| s.covers(t)).collect();
                (mine.iter().filter(|s| s.epoch > epoch).count(), mine.len().max(1))
            }
            // Not playing yet (a seek): the latest epoch covering `t`.
            _ => (0, 1),
        };
        if covering.len() < count {
            return None;
        }
        covering.len().checked_sub(1 + rank).map(|i| covering[i])
    }
}

/// What a seek or switch found in an alternate.
struct Found {
    /// Wall time of the first frame to display.
    t: i64,
    epoch: u32,
}

impl<'a, D: BlockDev> AdaptivePlayhead<'a, D> {
    /// Whether alternate `a` is *available* at `t`: it has a decodable RAP
    /// at or before `t`, and its frames continue from there to `t` with no
    /// gap longer than `max_gap`.
    fn available(&self, logs: &Logs<'a, D>, a: usize, t: i64) -> bool {
        let Ok(rd) = logs.get(self.alts[a].at.log) else { return false };
        let Some(span) = self.span_at(logs, rd, t) else { return false };
        let track = self.alts[a].at.track;
        let Some(rap) = rd.rap_at_or_before(track, &span, t) else { return false };
        if rd.decodable(&rap).is_none() {
            return false;
        }
        let mut prev = rap.t_key;
        for f in rd.frames_from(rap.pos).filter(|f| f.track_id == track) {
            if f.epoch != span.epoch || f.t_key - prev > self.max_gap {
                return false;
            }
            if f.t_key >= t {
                return true;
            }
            prev = f.t_key;
        }
        t - prev <= self.max_gap
    }

    /// The first frame of alternate `a` after wall time `after`: in the
    /// matching span, else in a span that starts later.
    fn first_after(&self, logs: &Logs<'a, D>, a: usize, after: i64) -> Option<Found> {
        let rd = logs.get(self.alts[a].at.log).ok()?;
        let track = self.alts[a].at.track;
        let spans = &rd.index().spans;
        let in_span = |s: &EpochSpan, from: i64| {
            let mut it =
                rd.frames_at_time(s, from).filter(|f| f.track_id == track && f.epoch == s.epoch && f.t_key > after);
            it.next().map(|f| Found { t: f.t_key, epoch: f.epoch })
        };
        if spans.iter().any(|s| s.covers(after)) {
            // (`None`: ambiguous, the logs disagree about clock steps here.)
            if let Some(f) = in_span(&self.span_at(logs, rd, after)?, after) {
                return Some(f);
            }
        }
        let mut later: Vec<&EpochSpan> = spans.iter().filter(|s| s.t_start > after).collect();
        later.sort_by_key(|s| s.t_start);
        later.into_iter().find_map(|s| in_span(s, s.t_start))
    }

    /// Start alternate `a` so that its first displayed frame is at `found`.
    fn start(&mut self, logs: &Logs<'a, D>, a: usize, found: &Found, forced: bool) -> bool {
        let Ok(rd) = logs.get(self.alts[a].at.log) else { return false };
        if !self.alts[a].ph.seek_time(rd, Some(found.epoch), found.t) {
            return false;
        }
        self.switched = self.cur.is_some_and(|c| c != a) || self.switched;
        self.cur = Some(a);
        self.ahead = None;
        self.plan = None;
        self.resume_at = forced.then_some(found.t);
        true
    }

    /// Seek to wall time `t`: the best allowed alternate available there,
    /// else the allowed alternate whose recording resumes soonest after `t`.
    pub fn seek_time(&mut self, logs: &Logs<'a, D>, t: i64) -> bool {
        self.reset();
        self.learn_sizes(logs);
        let ranked = self.ranked();
        for &a in &ranked {
            if self.available(logs, a, t) {
                let Ok(rd) = logs.get(self.alts[a].at.log) else { continue };
                if self.alts[a].ph.seek_time(rd, None, t) {
                    self.cur = Some(a);
                    self.resume_at = Some(t);
                    return true;
                }
            }
        }
        let soonest = ranked.iter().filter_map(|&a| self.first_after(logs, a, t - 1).map(|f| (f.t, a, f.epoch))).min();
        match soonest {
            Some((t, a, epoch)) => self.start(logs, a, &Found { t, epoch }, true),
            None => false,
        }
    }

    /// Seek to the oldest recording any allowed alternate still holds.
    pub fn seek_oldest(&mut self, logs: &Logs<'a, D>) -> bool {
        self.seek_end(logs, false)
    }

    /// Seek to the live edge: the newest random-access point of any allowed
    /// alternate, at the best alternate there.
    pub fn seek_newest(&mut self, logs: &Logs<'a, D>) -> bool {
        self.seek_end(logs, true)
    }

    fn seek_end(&mut self, logs: &Logs<'a, D>, newest: bool) -> bool {
        self.reset();
        // Where each allowed alternate would start.
        let mut ends: Vec<(i64, usize)> = Vec::new();
        for (rank, a) in self.ranked().into_iter().enumerate() {
            let Ok(rd) = logs.get(self.alts[a].at.log) else { continue };
            let ph = &mut self.alts[a].ph;
            if if newest { ph.seek_newest(rd) } else { ph.seek_oldest(rd) } {
                let mut probe = std::iter::from_fn(|| ph.next(rd));
                if let Some(f) = probe.find(|f| !f.lead_in) {
                    ends.push((if newest { -f.frame.t_key } else { f.frame.t_key }, rank));
                }
            }
        }
        let Some(&(t, _)) = ends.iter().min() else { return false };
        self.seek_time(logs, if newest { -t } else { t })
    }

    /// Step to the next or previous random-access point of the current
    /// alternate; the policy is applied again from there.
    pub fn seek_rap(&mut self, logs: &Logs<'a, D>, dir: Dir) -> bool {
        let Some(c) = self.cur else { return false };
        let Ok(rd) = logs.get(self.alts[c].at.log) else { return false };
        if !self.alts[c].ph.seek_rap(rd, dir) {
            return false;
        }
        self.reset();
        self.cur = Some(c);
        true
    }

    fn reset(&mut self) {
        self.cur = None;
        self.cur_epoch = None;
        self.ahead = None;
        self.last = None;
        self.resume_at = None;
        self.plan = None;
        self.switched = false;
        self.recheck = false;
        self.ready.clear();
    }

    /// The next frame in decode order, or `None` at the end of the index
    /// (refresh the `Logs` to read further).
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self, logs: &Logs<'a, D>) -> Option<AdaptiveFrame> {
        loop {
            if let Some(f) = self.ready.pop_front() {
                return Some(f);
            }
            let cur = self.cur?;
            let rd = logs.get(self.alts[cur].at.log).ok()?;
            let next = self.ahead.take().or_else(|| self.alts[cur].ph.next(rd));
            let lead = |f: &PlayedFrame, resume: Option<i64>| f.lead_in || resume.is_some_and(|t| f.frame.t_key < t);

            // A planned switch: the target's RAP has been reached.
            if let Some((target, rap)) = self.plan {
                let reached = next.as_ref().is_none_or(|f| !lead(f, self.resume_at) && f.frame.t_key >= rap.t_key);
                if reached {
                    if self.start(logs, target, &Found { t: rap.t_key, epoch: rap.epoch }, false) {
                        continue;
                    }
                    self.plan = None;
                }
            }

            let Some(f) = next else {
                // The end of the current alternate, or just the live edge?
                // Another alternate that is well ahead decides.
                let last = self.last?;
                let target = self.forced_target(logs, cur, last, None)?;
                if target.0 == cur || !self.start(logs, target.0, &target.1, true) {
                    return None;
                }
                continue;
            };

            let is_lead = lead(&f, self.resume_at);
            if !is_lead {
                // A gap in the current alternate: another may cover it.
                if let Some(last) = self.last {
                    if f.frame.t_key - last > self.max_gap && f.frame.epoch == self.cur_epoch.unwrap_or(f.frame.epoch) {
                        if let Some((a, found)) = self.forced_target(logs, cur, last, Some(f.frame.t_key)) {
                            if a != cur && self.start(logs, a, &found, true) {
                                continue;
                            }
                        }
                    }
                }
                self.resume_at = None;
                self.last = Some(f.frame.t_key);
                self.cur_epoch = Some(f.frame.epoch);
            }
            if f.config_changed {
                if let Some((w, h)) = self.alts[cur].ph.track_info().map(|i| (i.width, i.height)) {
                    self.alts[cur].pixels = w as u64 * h as u64;
                    self.alts[cur].height = h;
                }
            }
            // Once per RAP of the current alternate: is a better one there?
            if !is_lead && (f.frame.ftype != FType::Other || self.recheck) && self.plan.is_none() {
                self.learn_sizes(logs);
                (self.plan, self.recheck) = self.better(logs, cur, &f.frame);
            }
            let switched = std::mem::take(&mut self.switched);
            return Some(AdaptiveFrame {
                config_changed: f.config_changed || switched,
                frame: f.frame,
                alternate: cur,
                lead_in: is_lead,
                switched,
            });
        }
    }

    /// [`next`](Self::next) as an iterator, until the end of the index.
    pub fn frames<'p>(&'p mut self, logs: &'p Logs<'a, D>) -> impl Iterator<Item = AdaptiveFrame> + 'p {
        std::iter::from_fn(move || self.next(logs))
    }

    /// An alternate the policy prefers to `cur` and that is available at
    /// `at`'s time, with its first RAP after it: the switch point. The flag
    /// says to ask again at the next frame: such an alternate is there, but
    /// its next RAP is not recorded yet.
    fn better(&self, logs: &Logs<'a, D>, cur: usize, at: &LogFrame) -> (Option<(usize, Rap)>, bool) {
        let ranked = self.ranked();
        let limit = ranked.iter().position(|&a| a == cur).unwrap_or(ranked.len());
        for &a in &ranked[..limit] {
            if !self.available(logs, a, at.t_key) {
                continue;
            }
            let rap = (|| {
                let rd = logs.get(self.alts[a].at.log).ok()?;
                let track = self.alts[a].at.track;
                let span = self.span_at(logs, rd, at.t_key)?;
                let before = rd.rap_at_or_before(track, &span, at.t_key)?;
                let mut raps = rd.raps(track, before.pos, Dir::Forward, false);
                let rap = raps.find(|r| r.epoch != span.epoch || r.t_key > at.t_key)?;
                (rap.epoch == span.epoch && rd.decodable(&rap).is_some()).then_some(rap)
            })();
            return (rap.map(|r| (a, r)), rap.is_none());
        }
        (None, false)
    }

    /// Where to go when the current alternate stops at `last`: the best
    /// allowed alternate with a frame within `max_gap` after `last`, else
    /// whichever resumes first. `cur_next`: when the current one resumes, or
    /// `None` if it has no further frame; that may just be the live edge, so
    /// then only an alternate recorded well past `last` counts.
    fn forced_target(
        &self,
        logs: &Logs<'a, D>,
        cur: usize,
        last: i64,
        cur_next: Option<i64>,
    ) -> Option<(usize, Found)> {
        let mut found: Vec<(usize, Found)> = Vec::new();
        for a in self.ranked() {
            if a == cur {
                continue;
            }
            let Some(f) = self.first_after(logs, a, last) else { continue };
            let end = logs.get(self.alts[a].at.log).ok().and_then(|rd| rd.index().spans.iter().map(|s| s.t_end).max());
            if cur_next.is_some() || f.t - last > self.max_gap || end.is_some_and(|e| e - last > self.max_gap) {
                found.push((a, f));
            }
        }
        if let Some(i) = found.iter().position(|(_, f)| f.t - last <= self.max_gap) {
            return Some(found.swap_remove(i));
        }
        // No alternate covers the time after `last`: the earliest to resume.
        let earliest = found.into_iter().min_by_key(|(_, f)| f.t)?;
        cur_next.is_none_or(|t| earliest.1.t < t).then_some(earliest)
    }
}
