//! A fragmented MP4 for one time range, laid out once and read on demand.
//!
//! File layout: `ftyp` `moov` `sidx`, then one fragment (`moof` + `mdat`) per
//! keyframe-delimited run of video, carrying the audio whose wall time falls
//! in it. The layout records, for every byte range, either literal box bytes
//! or "frame at log position p": reads fetch frames through the shared
//! segment cache.
//!
//! Timing: the video timeline is the stream's own dts, so variable frame
//! rate and dropped frames come out right (a sample lasts until the next
//! one). Audio is placed on that timeline by wall time, re-anchored at every
//! fragment: audio gaps stay gaps, and drift between the audio and video
//! clocks is absorbed by dropping a frame or opening a gap of at most about
//! one audio frame (see [`place_audio`]).

use vffs::format::{FType, StreamInfo};
use vffs::{BlockDev, Dir, Pos};
use vffs_media::adts;
use vffs_media::h26x::Codec;
use vffs_media::mp4::{self, Sample, SidxRef, Track, TrackKind, TrackRun};

use crate::{Error, Logs, NS, Result};

/// What to put in a clip. `t_from` must lie in the epoch's span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipSpec {
    pub log: u16,
    pub stream: u8,
    pub epoch: u32,
    /// Start with the first video frame at or after this time, decoded from
    /// its random-access point (so the clip may begin a little earlier).
    pub t_from: i64,
    /// Video frames with `t_key < t_to`.
    pub t_to: i64,
    /// Audio source (log, stream), or none.
    pub audio: Option<(u16, u8)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipInfo {
    pub epoch: u32,
    /// Wall time of the first displayed frame (the RAP) and of the last frame.
    pub t_start: i64,
    pub t_last: i64,
    pub video_frames: usize,
    pub audio_frames: usize,
    /// Audio frames left out to keep audio in sync (clock drift, overlaps).
    pub audio_dropped: usize,
    pub fragments: usize,
    pub duration_ms: u64,
    /// The range ends past the newest data: the clip may grow on refresh.
    pub open_ended: bool,
    /// Oldest segment the clip reads, per log (for invalidation at the ring tail).
    pub first_seqs: Vec<(u16, u64)>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
enum Piece {
    Bytes { start: usize, len: usize },
    Frame { log: u16, pos: Pos, len: u32 },
}

impl Piece {
    fn len(&self) -> u64 {
        match *self {
            Piece::Bytes { len, .. } => len as u64,
            Piece::Frame { len, .. } => len as u64,
        }
    }
}

#[derive(Debug)]
pub struct Clip {
    arena: Vec<u8>,
    pieces: Vec<Piece>,
    /// File offset of each piece.
    starts: Vec<u64>,
    size: u64,
    pub info: ClipInfo,
}

/// A frame without its payload.
#[derive(Debug, Clone, Copy)]
struct Slim {
    pos: Pos,
    ftype: FType,
    pts: i64,
    dts: i64,
    t_key: i64,
    len: u32,
}

impl Slim {
    fn of(f: &vffs::LogFrame) -> Self {
        Slim { pos: f.pos(), ftype: f.ftype, pts: f.pts, dts: f.dts, t_key: f.t_key, len: f.data.len() as u32 }
    }
}

/// Durations from successive decode times; the last sample repeats the previous duration.
fn video_samples(frames: &[Slim], scale: i64) -> Vec<Sample> {
    (0..frames.len())
        .map(|i| {
            let d = frames.get(i + 1).map(|n| (n.dts - frames[i].dts) * scale);
            let d = d.or_else(|| i.checked_sub(1).map(|p| (frames[i].dts - frames[p].dts) * scale));
            Sample {
                duration: d.filter(|&d| d > 0).map_or(3000, |d| d as u32),
                size: frames[i].len,
                sync: frames[i].ftype == FType::Key,
                cts_offset: ((frames[i].pts - frames[i].dts) * scale) as i32,
            }
        })
        .collect()
}

/// Audio frames placed in one fragment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placed {
    pub frag: usize,
    /// Decode time of the first frame, in the audio timescale.
    pub base: u64,
    /// Indexes into the audio frame list, and each frame's duration.
    pub frames: Vec<usize>,
    pub durations: Vec<u32>,
}

/// Place audio frames on the output timeline.
///
/// `anchors[f] = (wall, pos)`: fragment `f`'s anchor video frame, with its
/// wall time and its position on the output timeline (audio timescale `tb`).
/// Fragment `f` takes audio with wall time `< ends[f]`. Each frame's target
/// is its wall time relative to the anchor; frames are laid end to end
/// (duration `d`) while within `d` of their target, a frame more than `d`
/// ahead of the running position opens a gap (the previous frame's duration
/// grows, or the next fragment starts later), and one more than `d` behind
/// it is dropped. Audio never overlaps, and every kept frame plays within
/// `d` of its wall time.
pub fn place_audio(anchors: &[(i64, i64)], ends: &[i64], t_audio: &[i64], tb: i64, d: i64) -> (Vec<Placed>, usize) {
    let mut out = Vec::new();
    let mut dropped = 0;
    let mut pos: Option<i64> = None;
    let mut i = 0;
    for (f, (&(at, ap), &end)) in anchors.iter().zip(ends).enumerate() {
        let mut cur: Option<Placed> = None;
        while i < t_audio.len() && t_audio[i] < end {
            let target = (ap as i128 + (t_audio[i] - at) as i128 * tb as i128 / NS as i128).max(0) as i64;
            let k = i;
            i += 1;
            let place = match pos {
                Some(p) if target < p - d => {
                    dropped += 1;
                    continue;
                }
                Some(p) if target <= p + d => p,
                _ => target,
            };
            match &mut cur {
                None => cur = Some(Placed { frag: f, base: place as u64, frames: vec![k], durations: vec![d as u32] }),
                Some(c) => {
                    // A gap inside the fragment: the previous frame lasts until this one.
                    *c.durations.last_mut().unwrap() += (place - pos.unwrap()) as u32;
                    c.frames.push(k);
                    c.durations.push(d as u32);
                }
            }
            pos = Some(place + d);
        }
        out.extend(cur);
    }
    (out, dropped)
}

impl Clip {
    /// Lay out a clip. Reads the range once (payloads are not kept).
    pub fn build<D: BlockDev>(logs: &Logs<'_, D>, spec: &ClipSpec) -> Result<Clip> {
        let rd = logs.get(spec.log)?;
        let span = rd
            .index()
            .spans
            .iter()
            .find(|s| s.epoch == spec.epoch)
            .copied()
            .ok_or_else(|| Error::NotFound(format!("no epoch {} in log {}", spec.epoch, spec.log)))?;
        // The first frame inside the range, then the RAP it decodes from: the
        // nearest at or before it in log order. Its GOP may have begun before
        // t_from, in an earlier clock epoch, or before a recording gap; a
        // window after a gap thus starts at the resume keyframe, not at
        // whatever came before the gap.
        let first = rd
            .frames_at_time(&span, spec.t_from)
            .filter(|f| f.stream_id == spec.stream)
            .take_while(|f| f.epoch < span.epoch || (f.epoch == span.epoch && f.t_key < spec.t_to))
            .find(|f| f.epoch == span.epoch && f.t_key >= spec.t_from)
            .ok_or_else(|| Error::NotFound("no video recorded in that time range".into()))?
            .pos();
        let rap = rd
            .raps(spec.stream, first, Dir::Backward, true)
            .next()
            // Ring tail: the GOP's start was reclaimed; begin at the next RAP.
            .or_else(|| {
                rd.raps(spec.stream, first, Dir::Forward, true)
                    .next()
                    .filter(|r| r.epoch == span.epoch && r.t_key < spec.t_to)
            })
            .ok_or_else(|| Error::NotFound("no keyframe for that time".into()))?;
        let vinfo = rd
            .stream_info(rap.pos, spec.stream)
            .ok_or_else(|| Error::NotFound("no stream info for the video stream".into()))?;
        let codec = Codec::from_fourcc(&vinfo.codec)
            .ok_or_else(|| Error::Unsupported(format!("video codec {:?}", String::from_utf8_lossy(&vinfo.codec))))?;
        let mut warnings = Vec::new();

        // Video: KEY (then SEEK_P) and forward, until t_to. Frames before
        // `first` are decoder lead-in, wherever they came from; the epoch
        // and time bounds apply from `first` on.
        let mut config_changed = false;
        let mut video: Vec<Slim> = Vec::new();
        for f in rd.decode_from(&rap).ok_or(Error::Gone)? {
            if f.pos() >= first && (f.epoch != span.epoch || f.t_key >= spec.t_to) {
                break;
            }
            if f.ftype == FType::Key
                && !video.is_empty()
                && rd.stream_info(f.pos(), spec.stream).is_some_and(|s| s != vinfo)
            {
                config_changed = true;
            }
            video.push(Slim::of(&f));
        }
        if config_changed {
            warnings.push("stream config changes within the clip; the clip uses the first".into());
        }
        if video.is_empty() || video.last().unwrap().pos < rap.pos {
            return Err(Error::Gone);
        }
        let lead = rap.ftype == FType::SeekP;
        if lead {
            // The KEY only feeds the decoder: place it one tick before the SEEK_P.
            video[0].dts = video[1].dts - 1;
            video[0].pts = video[0].dts;
        }
        let origin_t = rap.t_key;
        let mut first_seqs = vec![(spec.log, video[0].pos.seg_seq)];

        // Audio: the same wall-clock range, from its own log.
        let mut audio: Vec<Slim> = Vec::new();
        let mut ainfo: Option<StreamInfo> = None;
        if let Some((alog, astream)) = spec.audio {
            let ard = logs.get(alog)?;
            // Prefer the same epoch number; else the latest covering span.
            let aspan = ard
                .index()
                .spans
                .iter()
                .rev()
                .filter(|s| s.covers(origin_t))
                .max_by_key(|s| s.epoch == span.epoch)
                .copied();
            if let Some(aspan) = aspan {
                audio = ard
                    .frames_at_time(&aspan, origin_t)
                    .filter(|f| f.stream_id == astream && f.epoch == aspan.epoch)
                    .skip_while(|f| f.t_key < origin_t)
                    .take_while(|f| f.t_key < spec.t_to)
                    .map(|f| Slim::of(&f))
                    .collect();
                ainfo = audio.first().and_then(|f| ard.stream_info(f.pos, astream));
            }
            if ainfo.as_ref().is_none_or(|s| &s.codec != b"mp4a") {
                if !audio.is_empty() {
                    warnings.push("audio is not AAC; left out".into());
                }
                audio.clear();
                ainfo = None;
            }
            if let Some(a) = audio.first() {
                first_seqs.push((alog, a.pos.seg_seq));
            }
        }

        // Tracks and timing.
        let vscale = vinfo.timebase_num.max(1) as i64;
        let vts = vinfo.timebase_den as i64;
        let mut tracks = vec![Track {
            id: 1,
            timescale: vinfo.timebase_den,
            kind: TrackKind::Video { codec, width: vinfo.width, height: vinfo.height, config: vinfo.extradata.clone() },
        }];
        let vsamples = video_samples(&video, vscale);
        let v0 = video[0].dts * vscale;
        let mut cuts: Vec<usize> = (0..video.len()).filter(|&i| i == 0 || video[i].ftype == FType::Key).collect();
        cuts.push(video.len());
        let nfrag = cuts.len() - 1;

        let mut placed: Vec<Placed> = Vec::new();
        let mut audio_dropped = 0;
        if let Some(ai) = &ainfo {
            let ats = ai.timebase_den as i64;
            tracks.push(Track {
                id: 2,
                timescale: ai.timebase_den,
                kind: TrackKind::Aac { sample_rate: ai.sample_rate, channels: ai.channels, asc: ai.extradata.clone() },
            });
            let d = (adts::FRAME_SAMPLES as i64 * ats / ai.sample_rate.max(1) as i64).max(1);
            let anchors: Vec<(i64, i64)> = cuts[..nfrag]
                .iter()
                .map(|&s| {
                    let a = if s == 0 && lead { 1 } else { s };
                    (video[a].t_key, (video[a].dts * vscale - v0) * ats / vts)
                })
                .collect();
            let ends: Vec<i64> = cuts[1..].iter().map(|&e| video.get(e).map_or(i64::MAX, |f| f.t_key)).collect();
            let t_audio: Vec<i64> = audio.iter().map(|a| a.t_key).collect();
            (placed, audio_dropped) = place_audio(&anchors, &ends, &t_audio, ats, d);
        }

        // Fragments.
        let mut headers: Vec<Vec<u8>> = Vec::with_capacity(nfrag);
        let mut items: Vec<Vec<Piece>> = Vec::with_capacity(nfrag);
        let mut sidx_refs = Vec::with_capacity(nfrag);
        let mut pl = placed.iter().peekable();
        let alog = spec.audio.map_or(0, |a| a.0);
        for (f, w) in cuts.windows(2).enumerate() {
            let (s, e) = (w[0], w[1]);
            let mut runs =
                vec![TrackRun { track_id: 1, base_dts: (video[s].dts * vscale - v0) as u64, samples: &vsamples[s..e] }];
            let mut frames: Vec<Piece> =
                video[s..e].iter().map(|v| Piece::Frame { log: spec.log, pos: v.pos, len: v.len }).collect();
            let asamples: Vec<Sample>;
            if let Some(p) = pl.next_if(|p| p.frag == f) {
                asamples = p
                    .frames
                    .iter()
                    .zip(&p.durations)
                    .map(|(&k, &dur)| Sample { duration: dur, size: audio[k].len, sync: true, cts_offset: 0 })
                    .collect();
                runs.push(TrackRun { track_id: 2, base_dts: p.base, samples: &asamples });
                frames.extend(p.frames.iter().map(|&k| Piece::Frame {
                    log: alog,
                    pos: audio[k].pos,
                    len: audio[k].len,
                }));
            }
            let h = mp4::fragment_header(f as u32 + 1, &runs);
            let data: u64 = runs.iter().map(|r| r.data_len() as u64).sum();
            let size = h.len() as u64 + data;
            if size > u32::MAX as u64 {
                return Err(Error::Unsupported("fragment over 4 GiB".into()));
            }
            let dur: u64 = vsamples[s..e].iter().map(|s| s.duration as u64).sum();
            sidx_refs.push(SidxRef { size: size as u32, duration: dur as u32, sap: vsamples[s].sync });
            headers.push(h);
            items.push(frames);
        }
        let total_v: u64 = vsamples.iter().map(|s| s.duration as u64).sum();
        let duration_ms = (total_v as i128 * 1000 / vts as i128) as u64;

        // Assemble.
        let mut arena = mp4::init_segment(&tracks, Some(duration_ms));
        arena.extend(mp4::sidx(1, vinfo.timebase_den, vsamples[0].cts_offset.max(0) as u64, &sidx_refs));
        let mut pieces = vec![Piece::Bytes { start: 0, len: arena.len() }];
        for (h, fr) in headers.into_iter().zip(items) {
            pieces.push(Piece::Bytes { start: arena.len(), len: h.len() });
            arena.extend(h);
            pieces.extend(fr);
        }
        let mut starts = Vec::with_capacity(pieces.len());
        let mut off = 0u64;
        for p in &pieces {
            starts.push(off);
            off += p.len();
        }
        let last_span = rd.index().spans.last().is_some_and(|s| s.epoch == span.epoch);
        let info = ClipInfo {
            epoch: span.epoch,
            t_start: origin_t,
            t_last: video.last().unwrap().t_key,
            video_frames: video.len(),
            audio_frames: placed.iter().map(|p| p.frames.len()).sum(),
            audio_dropped,
            fragments: nfrag,
            duration_ms,
            open_ended: last_span && spec.t_to > span.t_end,
            first_seqs,
            warnings,
        };
        Ok(Clip { arena, pieces, starts, size: off, info })
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Fill `buf` from file offset `off`; returns the bytes read (short only at EOF).
    pub fn read_at<D: BlockDev>(&self, logs: &Logs<'_, D>, off: u64, buf: &mut [u8]) -> Result<usize> {
        if off >= self.size {
            return Ok(0);
        }
        let mut i = self.starts.partition_point(|&s| s <= off) - 1;
        let mut n = 0usize;
        while n < buf.len() && i < self.pieces.len() {
            let at = off + n as u64 - self.starts[i];
            let want = (buf.len() - n).min((self.pieces[i].len() - at) as usize);
            let dst = &mut buf[n..n + want];
            match self.pieces[i] {
                Piece::Bytes { start, .. } => {
                    let s = start + at as usize;
                    dst.copy_from_slice(&self.arena[s..s + want]);
                }
                Piece::Frame { log, pos, len } => {
                    let f = logs.get(log)?.frame_at(pos).filter(|f| f.data.len() == len as usize).ok_or(Error::Gone)?;
                    dst.copy_from_slice(&f.data[at as usize..at as usize + want]);
                }
            }
            n += want;
            i += 1;
        }
        Ok(n)
    }

    /// Write the whole clip.
    pub fn write_to<D: BlockDev>(&self, logs: &Logs<'_, D>, mut w: impl std::io::Write) -> std::io::Result<()> {
        let mut buf = vec![0u8; 1 << 20];
        let mut off = 0;
        while off < self.size {
            let n = self.read_at(logs, off, &mut buf).map_err(std::io::Error::other)?;
            w.write_all(&buf[..n])?;
            off += n as u64;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: i64 = 1024;
    const TB: i64 = 48_000;

    /// Wall times of audio frames with clock error `ppm` and the given dropped frames.
    fn audio_times(n: usize, ppm: f64, drop: &[usize]) -> Vec<i64> {
        let nominal = D as f64 * NS as f64 / TB as f64;
        (0..n).filter(|k| !drop.contains(k)).map(|k| (k as f64 * nominal * (1.0 + ppm * 1e-6)) as i64).collect()
    }

    /// One fragment per second of a perfect video clock.
    fn frags(secs: i64) -> (Vec<(i64, i64)>, Vec<i64>) {
        ((0..secs).map(|s| (s * NS, s * TB)).collect(), (1..=secs).map(|s| s * NS).collect())
    }

    /// Placed frames never overlap and each plays within D of its wall time.
    fn check(p: &[Placed], t: &[i64], anchors: &[(i64, i64)]) {
        let mut end = 0i64;
        for x in p {
            let mut pos = x.base as i64;
            assert!(pos >= end, "overlap: {pos} < {end}");
            let (at, ap) = anchors[x.frag];
            for (&k, &dur) in x.frames.iter().zip(&x.durations) {
                let target = ap + (t[k] - at) * TB / NS;
                assert!((pos - target).abs() <= D, "frame {k} at {pos}, target {target}");
                pos += dur as i64;
            }
            end = pos;
        }
    }

    #[test]
    fn perfect_clock_is_contiguous() {
        let (a, e) = frags(60);
        let t = audio_times(60 * 47, 0.0, &[]);
        let (p, dropped) = place_audio(&a, &e, &t, TB, D);
        assert_eq!(dropped, 0);
        check(&p, &t, &a);
        // End to end: every frame lasts D and each fragment starts where the last ended.
        assert!(p.iter().all(|x| x.durations.iter().all(|&d| d as i64 == D)));
        for w in p.windows(2) {
            assert_eq!(w[0].base + w[0].frames.len() as u64 * D as u64, w[1].base);
        }
    }

    #[test]
    fn drift_both_ways_stays_in_sync() {
        let (a, e) = frags(600);
        for ppm in [-300.0, 300.0] {
            let t = audio_times(600 * 47, ppm, &[]);
            let (p, dropped) = place_audio(&a, &e, &t, TB, D);
            check(&p, &t, &a);
            let kept: usize = p.iter().map(|x| x.frames.len()).sum();
            assert_eq!(kept + dropped, t.iter().filter(|&&x| x < 600 * NS).count());
            if ppm < 0.0 {
                // Audio clock fast: more frames than real time can hold; ~300 ppm of them go.
                assert!((6..=10).contains(&dropped), "{dropped}");
            } else {
                assert_eq!(dropped, 0);
            }
        }
    }

    #[test]
    fn capture_jitter_is_absorbed() {
        // Wall stamps jittered by up to ±8 ms (a busy capture thread): no
        // gaps, no drops, audio stays end to end.
        let (a, e) = frags(120);
        let mut x: u64 = 12345;
        let mut t: Vec<i64> = audio_times(120 * 47, 0.0, &[])
            .into_iter()
            .map(|t| {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                t + ((x >> 33) % 16_000_001) as i64 - 8_000_000
            })
            .collect();
        // Worst case: the first frame (which sets the baseline) is the earliest.
        t[0] = 0;
        t[1] = t[1].max(t[0] + 1);
        let (p, dropped) = place_audio(&a, &e, &t, TB, D);
        assert_eq!(dropped, 0);
        assert!(p.iter().all(|x| x.durations.iter().all(|&d| d as i64 == D)));
        for w in p.windows(2) {
            assert_eq!(w[0].base + w[0].frames.len() as u64 * D as u64, w[1].base);
        }
    }

    #[test]
    fn gaps_stay_gaps() {
        let (a, e) = frags(10);
        let t = audio_times(470, 0.0, &[100, 101, 102, 300]);
        let (p, dropped) = place_audio(&a, &e, &t, TB, D);
        assert_eq!(dropped, 0);
        check(&p, &t, &a);
        // Frame 99's (or the fragment boundary's) successor starts 3 frames later.
        let pos_of = |k: usize| {
            let x = p.iter().find(|x| x.frames.contains(&k)).unwrap();
            let j = x.frames.iter().position(|&f| f == k).unwrap();
            x.base as i64 + x.durations[..j].iter().map(|&d| d as i64).sum::<i64>()
        };
        let i103 = t.iter().position(|&x| x == audio_times(104, 0.0, &[])[103]).unwrap();
        assert!((pos_of(i103) - pos_of(i103 - 1) - 4 * D).abs() <= 1);
    }
}
