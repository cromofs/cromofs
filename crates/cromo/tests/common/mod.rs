//! Brute-force oracle for the segment index and time lookups: recomputes
//! everything from raw segment scans, independently of `cromo::index`.

#![allow(dead_code)]

use cromo::format::{FType, rflags};
use cromo::{BlockDev, Dir, LogReader, Pos, Rap, Volume, live_segments, read_log, scan_segment};

#[derive(Debug, Clone, Copy)]
pub struct RawRec {
    pub pos: Pos,
    pub stream_id: u8,
    pub ftype: FType,
    pub pts: i64,
    pub t_key: i64,
    pub epoch: u32,
    pub start: bool,
}

/// Every valid record of the log, in log order, with epochs.
pub fn raw_records<D: BlockDev>(vol: &Volume<D>, log: u16) -> Vec<RawRec> {
    let mut out = Vec::new();
    for (idx, hdr) in live_segments(vol, log).unwrap() {
        let Ok(seg) = vol.read_segment(log, idx) else { continue };
        let mut e = hdr.epoch;
        let mut prev = hdr.t_first;
        for r in scan_segment(&seg, hdr.seg_seq).records {
            let h = r.hdr;
            if h.t_key < prev {
                e += 1;
            }
            prev = h.t_key;
            out.push(RawRec {
                pos: Pos { seg_seq: hdr.seg_seq, seg_idx: idx, offset: r.offset },
                stream_id: h.stream_id,
                ftype: h.ftype,
                pts: h.pts,
                t_key: h.t_key,
                epoch: e,
                start: h.flags & (rflags::FRAG_MID | rflags::FRAG_LAST) == 0,
            });
        }
    }
    out
}

fn to_rap(r: &RawRec) -> Rap {
    Rap { pos: r.pos, stream_id: r.stream_id, ftype: r.ftype, pts: r.pts, t_key: r.t_key, epoch: r.epoch }
}

/// Expected epoch spans: (epoch, t_start, t_end) over timed records.
pub fn expected_spans(recs: &[RawRec]) -> Vec<(u32, i64, i64)> {
    let mut v: Vec<(u32, i64, i64)> = Vec::new();
    for r in recs.iter().filter(|r| r.t_key != i64::MIN) {
        match v.last_mut() {
            Some(s) if s.0 == r.epoch => s.2 = s.2.max(r.t_key),
            _ => v.push((r.epoch, r.t_key, r.t_key)),
        }
    }
    v
}

pub fn expected_find(recs: &[RawRec], spans: &[(u32, i64, i64)], stream: u8, t: i64) -> Vec<Rap> {
    let raps: Vec<&RawRec> = recs.iter().filter(|r| r.start && r.ftype.is_rap() && r.stream_id == stream).collect();
    spans
        .iter()
        .filter(|s| (s.1..=s.2).contains(&t))
        .filter_map(|s| {
            raps.iter()
                .rev()
                .find(|r| r.epoch == s.0 && r.t_key <= t)
                .or_else(|| raps.iter().find(|r| r.epoch == s.0 && r.t_key >= t))
                .map(|r| to_rap(r))
        })
        .collect()
}

/// How many time probes and RAP decode checks to run per stream.
#[derive(Clone, Copy)]
pub struct Budget {
    pub probes: usize,
    pub decodes: usize,
}

pub const FULL: Budget = Budget { probes: 400, decodes: 50 };
pub const LIGHT: Budget = Budget { probes: 12, decodes: 3 };

/// Check the index-based reader against the oracle. `extra_t` adds probe times.
pub fn check_reader<D: BlockDev>(vol: &Volume<D>, log: u16, streams: &[u8], extra_t: &[i64], b: Budget, ctx: &str) {
    let recs = raw_records(vol, log);
    let rd = LogReader::open(vol, log).unwrap();
    let ix = rd.index();

    // Entries = live segments that could be read.
    let live: Vec<u64> = live_segments(vol, log).unwrap().iter().map(|(_, h)| h.seg_seq).collect();
    let got: Vec<u64> = ix.entries.iter().map(|e| e.seq).collect();
    assert_eq!(got, live, "{ctx}: index entries");
    // Built from directories (§7.5) where present: same as probing everything.
    let probed = cromo::LogIndex::build_by_probing(vol, log).unwrap();
    assert_eq!(ix.entries, probed.entries, "{ctx}: directory build entries");
    assert_eq!(ix.spans, probed.spans, "{ctx}: directory build spans");
    assert!(ix.time_ranges().eq(probed.time_ranges()), "{ctx}: directory build time ranges");

    let spans = expected_spans(&recs);
    let got_spans: Vec<(u32, i64, i64)> = ix.spans.iter().map(|s| (s.epoch, s.t_start, s.t_end)).collect();
    if got_spans != spans {
        eprintln!("entries {:?}", &ix.entries[..ix.entries.len().min(3)]);
        for r in recs.iter().take(12) {
            eprintln!("  {r:?}");
        }
    }
    assert_eq!(got_spans, spans, "{ctx}: epoch spans");

    // Probe times: every record's t_key ±1, span edges, extras.
    let mut ts: Vec<i64> =
        recs.iter().filter(|r| r.t_key != i64::MIN).flat_map(|r| [r.t_key - 1, r.t_key, r.t_key + 1]).collect();
    ts.extend(spans.iter().flat_map(|s| [s.1 - 1, s.1, s.2, s.2 + 1]));
    ts.extend_from_slice(extra_t);
    ts.sort_unstable();
    ts.dedup();
    // Keep the check affordable on long logs.
    let stride = (ts.len() / b.probes).max(1);
    let frames = read_log(vol, log).unwrap().frames;
    for &s in streams {
        for &t in ts.iter().step_by(stride) {
            let (g, w) = (rd.find_time(s, t), expected_find(&recs, &spans, s, t));
            if g != w {
                if let Some(r) = g.first() {
                    let e = ix.entries.iter().find(|e| e.seq == r.pos.seg_seq).unwrap();
                    eprintln!("entry {e:?}\nsummary {:?}", vol.read_summary(log, e.idx, e.seq, e.hdr_crc));
                    let seg = vol.read_segment(log, e.idx).unwrap();
                    let sc = scan_segment(&seg, e.seq);
                    eprintln!("scan end {} stop {:?} nrec {}", sc.end, sc.stop, sc.records.len());
                    for x in recs.iter().filter(|x| x.pos.seg_seq == r.pos.seg_seq) {
                        eprintln!("  {x:?}");
                    }
                }
            }
            assert_eq!(g, w, "{ctx}: find_time(stream {s}, t {t})");
        }

        // RAP iteration in both directions over the whole log.
        let all: Vec<Rap> =
            recs.iter().filter(|r| r.start && r.ftype.is_rap() && r.stream_id == s).map(to_rap).collect();
        let origin = Pos { seg_seq: 0, seg_idx: 0, offset: 0 };
        let fwd: Vec<Rap> = rd.raps(s, origin, Dir::Forward, true).collect();
        assert_eq!(fwd, all, "{ctx}: raps forward, stream {s}");
        let end = Pos { seg_seq: u64::MAX, seg_idx: 0, offset: 0 };
        let mut back: Vec<Rap> = rd.raps(s, end, Dir::Backward, true).collect();
        back.reverse();
        assert_eq!(back, all, "{ctx}: raps backward, stream {s}");
        // From a RAP, exclusive.
        if let Some(mid) = all.get(all.len() / 2) {
            let after: Vec<Rap> = rd.raps_forward(s, mid.pos).collect();
            assert_eq!(after, all[all.len() / 2 + 1..], "{ctx}: raps after mid");
            let mut before: Vec<Rap> = rd.raps_backward(s, mid.pos).collect();
            before.reverse();
            assert_eq!(before, all[..all.len() / 2], "{ctx}: raps before mid");
        }

        // key_for / decodable / decode_from against complete frames.
        for rap in all.iter().step_by((all.len() / b.decodes).max(1)) {
            let key = all.iter().rev().find(|k| k.ftype == FType::Key && k.pos <= rap.pos).copied();
            assert_eq!(rd.key_for(rap), key, "{ctx}: key_for {rap:?}");
            let frame = |p: Pos| frames.iter().find(|f| f.pos() == p).cloned();
            let want = key.and_then(|k| {
                let mut v = vec![frame(k.pos)?];
                if rap.ftype != FType::Key {
                    v.push(frame(rap.pos)?);
                }
                Some(v)
            });
            assert_eq!(rd.decodable(rap), want, "{ctx}: decodable {rap:?}");
            let got: Option<Vec<_>> = rd.decode_from(rap).map(|it| it.take(40).collect());
            let want = want.map(|w| {
                let mut v: Vec<_> = if rap.ftype == FType::Key { vec![] } else { vec![w[0].clone()] };
                v.extend(frames.iter().filter(|f| f.pos() >= rap.pos && f.stream_id == s).cloned());
                v.truncate(40);
                v
            });
            assert_eq!(got.as_ref().map(|v| v.len()), want.as_ref().map(|v| v.len()), "{ctx}: decode_from len {rap:?}");
            assert_eq!(got, want, "{ctx}: decode_from {rap:?}");
        }
    }
}
