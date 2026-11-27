//! MPEG transport stream demuxer (ISO 13818-1): enough for a live encoder
//! feed. PAT → PMT → elementary streams (H.264, H.265, AAC/ADTS); PES
//! packets are reassembled per PID and emitted with their PTS/DTS, unwrapped
//! from 33 bits to a continuous 90 kHz timeline.
//!
//! Feed bytes with [`Demuxer::push`] in any chunking; completed PES packets
//! come out in stream order. A video PES holds one access unit (Annex B),
//! as encoders and ffmpeg write it; an audio PES may hold several ADTS
//! frames.

use std::collections::HashMap;

pub const PACKET: usize = 188;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EsKind {
    H264,
    H265,
    Aac,
}

impl EsKind {
    fn from_stream_type(t: u8) -> Option<Self> {
        match t {
            0x1B => Some(EsKind::H264),
            0x24 => Some(EsKind::H265),
            0x0F => Some(EsKind::Aac),
            _ => None,
        }
    }

    pub fn is_video(self) -> bool {
        matches!(self, EsKind::H264 | EsKind::H265)
    }
}

/// An elementary stream from the PMT, in PMT order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Es {
    pub pid: u16,
    pub kind: EsKind,
    /// Index among the program's supported streams of the same class
    /// (video or audio), in PMT order.
    pub index: usize,
}

/// One reassembled PES packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pes {
    pub es: Es,
    /// 90 kHz, unwrapped. `dts` equals `pts` when the packet carries no DTS.
    pub pts: i64,
    pub dts: i64,
    pub data: Vec<u8>,
}

#[derive(Default)]
struct Pending {
    pts: i64,
    dts: i64,
    data: Vec<u8>,
    /// PES_packet_length if non-zero: the packet is complete at this size.
    want: Option<usize>,
    started: bool,
}

/// 33-bit timestamp unwrapping against the previous value.
#[derive(Default, Clone, Copy)]
struct Unwrap {
    last: Option<i64>,
}

impl Unwrap {
    fn apply(&mut self, raw: i64) -> i64 {
        const WRAP: i64 = 1 << 33;
        let v = match self.last {
            None => raw,
            Some(l) => {
                // The closest value to `l` congruent to raw mod 2^33.
                let base = l - l.rem_euclid(WRAP);
                [base - WRAP + raw, base + raw, base + WRAP + raw].into_iter().min_by_key(|c| (c - l).abs()).unwrap()
            }
        };
        self.last = Some(v);
        v
    }
}

#[derive(Default)]
pub struct Demuxer {
    buf: Vec<u8>,
    pmt_pid: Option<u16>,
    streams: Vec<Es>,
    pending: HashMap<u16, Pending>,
    /// One unwrap state for the whole program: all streams share the clock.
    unwrap: Unwrap,
    /// Packets skipped for lost sync or bad headers.
    pub resyncs: u64,
    /// PES packets dropped (continuity errors, truncated packets).
    pub dropped: u64,
    cc: HashMap<u16, u8>,
}

impl Demuxer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Elementary streams found so far (after the PMT).
    pub fn streams(&self) -> &[Es] {
        &self.streams
    }

    /// Feed bytes; returns completed PES packets.
    pub fn push(&mut self, data: &[u8]) -> Vec<Pes> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        let mut i = 0;
        while i + PACKET <= self.buf.len() {
            if self.buf[i] != 0x47 {
                // Lost sync: find the next 0x47 followed by another one a packet later.
                self.resyncs += 1;
                match (i + 1..self.buf.len())
                    .find(|&j| self.buf[j] == 0x47 && (j + PACKET >= self.buf.len() || self.buf[j + PACKET] == 0x47))
                {
                    Some(j) => {
                        i = j;
                        continue;
                    }
                    None => {
                        i = self.buf.len();
                        break;
                    }
                }
            }
            let pkt: [u8; PACKET] = self.buf[i..i + PACKET].try_into().unwrap();
            self.packet(&pkt, &mut out);
            i += PACKET;
        }
        self.buf.drain(..i);
        out
    }

    /// Flush PES packets still being assembled (end of input).
    pub fn finish(&mut self) -> Vec<Pes> {
        let mut out = Vec::new();
        let pids: Vec<u16> = self.streams.iter().map(|s| s.pid).collect();
        for pid in pids {
            self.complete(pid, &mut out);
        }
        out
    }

    fn packet(&mut self, p: &[u8; PACKET], out: &mut Vec<Pes>) {
        let tei = p[1] & 0x80 != 0;
        let pusi = p[1] & 0x40 != 0;
        let pid = u16::from_be_bytes([p[1] & 0x1F, p[2]]);
        let afc = (p[3] >> 4) & 3;
        let cc = p[3] & 0x0F;
        if tei || afc == 0 {
            self.resyncs += 1;
            return;
        }
        let mut off = 4;
        if afc & 2 != 0 {
            off += 1 + p[4] as usize;
        }
        if afc & 1 == 0 || off >= PACKET {
            return; // adaptation field only
        }
        // Continuity: a gap loses the PES in progress.
        if self.streams.iter().any(|s| s.pid == pid) {
            let expect = self.cc.get(&pid).map(|c| (c + 1) & 0x0F);
            self.cc.insert(pid, cc);
            if expect.is_some_and(|e| e != cc) && !pusi {
                if self.pending.remove(&pid).is_some_and(|q| q.started) {
                    self.dropped += 1;
                }
                return;
            }
        }
        let payload = &p[off..];
        if pid == 0 {
            if pusi {
                self.pat(payload);
            }
        } else if Some(pid) == self.pmt_pid {
            if pusi {
                self.pmt(payload);
            }
        } else if self.streams.iter().any(|s| s.pid == pid) {
            if pusi {
                self.complete(pid, out);
                self.start_pes(pid, payload);
            } else if let Some(q) = self.pending.get_mut(&pid) {
                if q.started {
                    q.data.extend_from_slice(payload);
                }
            }
            if self.pending.get(&pid).is_some_and(|q| q.want.is_some_and(|w| q.data.len() >= w)) {
                self.complete(pid, out);
            }
        }
    }

    /// PSI section after the pointer field.
    fn section(payload: &[u8]) -> Option<&[u8]> {
        let ptr = *payload.first()? as usize;
        let s = payload.get(1 + ptr..)?;
        let len = (u16::from_be_bytes([*s.get(1)? & 0x0F, *s.get(2)?])) as usize;
        // Header through last_section_number is 8 bytes; drop the CRC.
        s.get(8..(3 + len).checked_sub(4)?)
    }

    fn pat(&mut self, payload: &[u8]) {
        let Some(s) = Self::section(payload) else { return };
        for e in s.chunks_exact(4) {
            let program = u16::from_be_bytes([e[0], e[1]]);
            if program != 0 {
                self.pmt_pid = Some(u16::from_be_bytes([e[2] & 0x1F, e[3]]));
                return;
            }
        }
    }

    fn pmt(&mut self, payload: &[u8]) {
        let Some(s) = Self::section(payload) else { return };
        if s.len() < 4 {
            return;
        }
        let info_len = (u16::from_be_bytes([s[2] & 0x0F, s[3]])) as usize;
        let mut i = 4 + info_len;
        let mut streams = Vec::new();
        let (mut nv, mut na) = (0, 0);
        while i + 5 <= s.len() {
            let st = s[i];
            let pid = u16::from_be_bytes([s[i + 1] & 0x1F, s[i + 2]]);
            let es_len = (u16::from_be_bytes([s[i + 3] & 0x0F, s[i + 4]])) as usize;
            if let Some(kind) = EsKind::from_stream_type(st) {
                let index = if kind.is_video() { nv } else { na };
                if kind.is_video() {
                    nv += 1;
                } else {
                    na += 1;
                }
                streams.push(Es { pid, kind, index });
            }
            i += 5 + es_len;
        }
        if streams != self.streams {
            self.streams = streams;
        }
    }

    fn start_pes(&mut self, pid: u16, p: &[u8]) {
        let mut q = Pending::default();
        if p.len() >= 9 && p[0] == 0 && p[1] == 0 && p[2] == 1 {
            let pes_len = u16::from_be_bytes([p[4], p[5]]) as usize;
            let flags = p[7];
            let hdr_len = p[8] as usize;
            let ts = |b: &[u8]| -> i64 {
                (((b[0] as i64 >> 1) & 7) << 30)
                    | ((b[1] as i64) << 22)
                    | (((b[2] as i64) >> 1) << 15)
                    | ((b[3] as i64) << 7)
                    | ((b[4] as i64) >> 1)
            };
            if flags & 0x80 != 0 && p.len() >= 14 && 9 + hdr_len <= p.len() {
                let pts = ts(&p[9..14]);
                let dts = if flags & 0x40 != 0 && p.len() >= 19 { ts(&p[14..19]) } else { pts };
                // Unwrap dts first (it never runs ahead), then pts near it.
                q.dts = self.unwrap.apply(dts);
                let mut u = Unwrap { last: Some(q.dts) };
                q.pts = u.apply(pts);
                q.data.extend_from_slice(&p[9 + hdr_len..]);
                q.want = (pes_len > 0).then(|| (pes_len + 6).saturating_sub(9 + hdr_len));
                q.started = true;
            }
        }
        if !q.started {
            self.dropped += 1;
        }
        self.pending.insert(pid, q);
    }

    fn complete(&mut self, pid: u16, out: &mut Vec<Pes>) {
        let Some(q) = self.pending.remove(&pid) else { return };
        if !q.started {
            return;
        }
        if q.want.is_some_and(|w| q.data.len() < w) {
            self.dropped += 1;
            return;
        }
        let mut data = q.data;
        if let Some(w) = q.want {
            data.truncate(w);
        }
        let es = *self.streams.iter().find(|s| s.pid == pid).unwrap();
        out.push(Pes { es, pts: q.pts, dts: q.dts, data });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crc32_mpeg(d: &[u8]) -> u32 {
        let mut c = 0xFFFF_FFFFu32;
        for &b in d {
            c ^= (b as u32) << 24;
            for _ in 0..8 {
                c = if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04C1_1DB7 } else { c << 1 };
            }
        }
        c
    }

    fn psi(pid: u16, table_id: u8, body: &[u8]) -> [u8; PACKET] {
        let mut sec = vec![table_id, 0, 0, 0, 1, 0xC1, 0, 0];
        sec.extend_from_slice(body);
        let len = sec.len() - 3 + 4;
        sec[1] = 0xB0 | (len >> 8) as u8;
        sec[2] = len as u8;
        let crc = crc32_mpeg(&sec);
        sec.extend_from_slice(&crc.to_be_bytes());
        let mut p = [0xFFu8; PACKET];
        p[..4].copy_from_slice(&[0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10]);
        p[4] = 0;
        p[5..5 + sec.len()].copy_from_slice(&sec);
        p
    }

    fn ts_bytes(v: i64, marker: u8) -> [u8; 5] {
        [
            (marker << 4) | (((v >> 30) & 7) as u8) << 1 | 1,
            (v >> 22) as u8,
            (((v >> 15) & 0x7F) as u8) << 1 | 1,
            (v >> 7) as u8,
            ((v & 0x7F) as u8) << 1 | 1,
        ]
    }

    /// PES packets for `pid` split into TS packets (with stuffing in the last).
    fn pes(pid: u16, cc: &mut u8, pts: i64, dts: Option<i64>, data: &[u8]) -> Vec<[u8; PACKET]> {
        let mut h = vec![0, 0, 1, 0xE0, 0, 0, 0x80];
        match dts {
            Some(d) => {
                h.push(0xC0);
                h.push(10);
                h.extend_from_slice(&ts_bytes(pts, 3));
                h.extend_from_slice(&ts_bytes(d, 1));
            }
            None => {
                h.push(0x80);
                h.push(5);
                h.extend_from_slice(&ts_bytes(pts, 2));
            }
        }
        h.extend_from_slice(data);
        let mut out = Vec::new();
        for (k, chunk) in h.chunks(PACKET - 4).enumerate() {
            let mut p = [0xFFu8; PACKET];
            p[1] = (if k == 0 { 0x40 } else { 0 }) | (pid >> 8) as u8;
            p[2] = pid as u8;
            p[0] = 0x47;
            if chunk.len() == PACKET - 4 {
                p[3] = 0x10 | *cc;
                p[4..].copy_from_slice(chunk);
            } else {
                // Adaptation field stuffing to fill the packet.
                let af = PACKET - 4 - chunk.len() - 1;
                p[3] = 0x30 | *cc;
                p[4] = af as u8;
                if af > 0 {
                    p[5] = 0;
                }
                p[5 + af..].copy_from_slice(chunk);
            }
            *cc = (*cc + 1) & 0x0F;
            out.push(p);
        }
        out
    }

    fn program() -> Vec<u8> {
        let pat = psi(0, 0, &[0, 1, 0xE1, 0x00]);
        let pmt = psi(0x100, 2, &[0xE1, 0x01, 0xF0, 0, 0x1B, 0xE1, 0x01, 0xF0, 0, 0x0F, 0xE1, 0x02, 0xF0, 0]);
        [pat, pmt].concat()
    }

    #[test]
    fn demuxes_streams_and_timestamps_in_any_chunking() {
        let mut ts = program();
        let (mut cv, mut ca) = (0, 0);
        let frames: Vec<Vec<u8>> = (0..20).map(|i| vec![i as u8; 100 + i * 97]).collect();
        for (i, f) in frames.iter().enumerate() {
            for p in pes(0x101, &mut cv, 9000 + i as i64 * 3000, Some(6000 + i as i64 * 3000), f) {
                ts.extend_from_slice(&p);
            }
            for p in pes(0x102, &mut ca, 9000 + i as i64 * 1920, None, &[0xAA; 50]) {
                ts.extend_from_slice(&p);
            }
        }
        for chunk in [1usize, 7, 188, 1000, ts.len()] {
            let mut d = Demuxer::new();
            let mut got = Vec::new();
            for c in ts.chunks(chunk) {
                got.extend(d.push(c));
            }
            got.extend(d.finish());
            let v: Vec<&Pes> = got.iter().filter(|p| p.es.kind == EsKind::H264).collect();
            let a: Vec<&Pes> = got.iter().filter(|p| p.es.kind == EsKind::Aac).collect();
            assert_eq!(v.len(), 20, "chunk {chunk}");
            assert_eq!(a.len(), 20);
            for (i, p) in v.iter().enumerate() {
                assert_eq!(p.data, frames[i]);
                assert_eq!((p.pts, p.dts), (9000 + i as i64 * 3000, 6000 + i as i64 * 3000));
            }
            assert_eq!(a[3].dts, a[3].pts);
            assert_eq!(d.streams().len(), 2);
            assert_eq!(d.dropped, 0);
        }
    }

    #[test]
    fn timestamps_unwrap_past_33_bits() {
        let mut ts = program();
        let mut cv = 0;
        let near = (1i64 << 33) - 6000;
        for i in 0..4 {
            let t = (near + i * 3000) & ((1 << 33) - 1);
            for p in pes(0x101, &mut cv, t, None, &[1, 2, 3]) {
                ts.extend_from_slice(&p);
            }
        }
        let mut d = Demuxer::new();
        let mut got = d.push(&ts);
        got.extend(d.finish());
        let pts: Vec<i64> = got.iter().map(|p| p.pts).collect();
        assert_eq!(pts, (0..4).map(|i| near + i * 3000).collect::<Vec<_>>());
    }

    #[test]
    fn continuity_gap_drops_only_the_broken_packet() {
        let mut ts = program();
        let mut cv = 0;
        let mut pkts = Vec::new();
        for i in 0..5 {
            pkts.push(pes(0x101, &mut cv, i * 3000, None, &vec![i as u8; 400]));
        }
        // Lose the second TS packet of PES 2.
        pkts[2].remove(1);
        for p in pkts.into_iter().flatten() {
            ts.extend_from_slice(&p);
        }
        let mut d = Demuxer::new();
        let mut got = d.push(&ts);
        got.extend(d.finish());
        let ids: Vec<u8> = got.iter().map(|p| p.data[0]).collect();
        assert_eq!(ids, [0, 1, 3, 4]);
        assert_eq!(d.dropped, 1);
    }
}
