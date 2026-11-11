//! Fragmented MP4 (ISO BMFF) writer: an init segment (`ftyp` + `moov`) and
//! self-contained fragments (`moof` + `mdat`). Each fragment can be produced
//! independently, which is what the on-the-fly FUSE view needs (M3).

use crate::h26x::Codec;

#[derive(Debug, Clone)]
pub enum TrackKind {
    Video {
        codec: Codec,
        width: u32,
        height: u32,
        config: Vec<u8>,
    },
    /// AAC; `asc` is the AudioSpecificConfig.
    Aac {
        sample_rate: u32,
        channels: u16,
        asc: Vec<u8>,
    },
}

#[derive(Debug, Clone)]
pub struct Track {
    pub id: u32,
    pub timescale: u32,
    pub kind: TrackKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub duration: u32,
    pub size: u32,
    pub sync: bool,
    /// Composition (pts) minus decode (dts) time.
    pub cts_offset: i32,
}

/// One track's samples within a fragment.
pub struct TrackRun<'a> {
    pub track_id: u32,
    /// Decode time of the first sample, in the track's timescale.
    pub base_dts: u64,
    pub samples: &'a [Sample],
}

impl TrackRun<'_> {
    pub fn data_len(&self) -> usize {
        self.samples.iter().map(|s| s.size as usize).sum()
    }
}

const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

struct W(Vec<u8>);

impl W {
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.0.extend_from_slice(b);
        self
    }
    fn zeros(&mut self, n: usize) -> &mut Self {
        self.0.resize(self.0.len() + n, 0);
        self
    }
    /// A box: size, type, then whatever `f` writes.
    fn bx(&mut self, typ: &[u8; 4], f: impl FnOnce(&mut W)) -> &mut Self {
        let start = self.0.len();
        self.u32(0).bytes(typ);
        f(self);
        let size = (self.0.len() - start) as u32;
        self.0[start..start + 4].copy_from_slice(&size.to_be_bytes());
        self
    }
    /// A full box: box plus version and flags.
    fn full(&mut self, typ: &[u8; 4], version: u8, flags: u32, f: impl FnOnce(&mut W)) -> &mut Self {
        self.bx(typ, |w| {
            w.u32((version as u32) << 24 | flags);
            f(w);
        })
    }
    fn matrix(&mut self) -> &mut Self {
        for m in MATRIX {
            self.u32(m);
        }
        self
    }
}

/// `ftyp` + `moov` for the given tracks. `duration_ms`, if known, goes in
/// `mvhd` and `mehd` so players can show a timeline before reading fragments.
pub fn init_segment(tracks: &[Track], duration_ms: Option<u64>) -> Vec<u8> {
    let dur = duration_ms.unwrap_or(0).min(u32::MAX as u64) as u32;
    let mut w = W(Vec::new());
    w.bx(b"ftyp", |w| {
        w.bytes(b"isom").u32(0x200);
        for b in [b"isom", b"iso6", b"mp41"] {
            w.bytes(b);
        }
    });
    w.bx(b"moov", |w| {
        w.full(b"mvhd", 0, 0, |w| {
            w.u32(0).u32(0).u32(1000).u32(dur).u32(0x0001_0000).u16(0x0100).zeros(10).matrix().zeros(24);
            w.u32(tracks.iter().map(|t| t.id).max().unwrap_or(0) + 1);
        });
        for t in tracks {
            trak(w, t);
        }
        w.bx(b"mvex", |w| {
            if dur > 0 {
                w.full(b"mehd", 0, 0, |w| {
                    w.u32(dur);
                });
            }
            for t in tracks {
                w.full(b"trex", 0, 0, |w| {
                    w.u32(t.id).u32(1).u32(0).u32(0).u32(0);
                });
            }
        });
    });
    w.0
}

fn trak(w: &mut W, t: &Track) {
    let (is_video, width, height) = match &t.kind {
        TrackKind::Video { width, height, .. } => (true, *width, *height),
        TrackKind::Aac { .. } => (false, 0, 0),
    };
    w.bx(b"trak", |w| {
        w.full(b"tkhd", 0, 3, |w| {
            w.u32(0).u32(0).u32(t.id).u32(0).u32(0).zeros(8);
            w.u16(0).u16(0).u16(if is_video { 0 } else { 0x0100 }).u16(0).matrix();
            w.u32(width << 16).u32(height << 16);
        });
        w.bx(b"mdia", |w| {
            w.full(b"mdhd", 0, 0, |w| {
                w.u32(0).u32(0).u32(t.timescale).u32(0).u16(0x55C4).u16(0); // "und"
            });
            w.full(b"hdlr", 0, 0, |w| {
                w.u32(0).bytes(if is_video { b"vide" } else { b"soun" }).zeros(12);
                w.bytes(if is_video { b"VideoHandler\0" } else { b"SoundHandler\0" });
            });
            w.bx(b"minf", |w| {
                if is_video {
                    w.full(b"vmhd", 0, 1, |w| {
                        w.zeros(8);
                    });
                } else {
                    w.full(b"smhd", 0, 0, |w| {
                        w.zeros(4);
                    });
                }
                w.bx(b"dinf", |w| {
                    w.full(b"dref", 0, 0, |w| {
                        w.u32(1).full(b"url ", 0, 1, |_| {});
                    });
                });
                w.bx(b"stbl", |w| {
                    w.full(b"stsd", 0, 0, |w| {
                        w.u32(1);
                        sample_entry(w, &t.kind);
                    });
                    w.full(b"stts", 0, 0, |w| {
                        w.u32(0);
                    });
                    w.full(b"stsc", 0, 0, |w| {
                        w.u32(0);
                    });
                    w.full(b"stsz", 0, 0, |w| {
                        w.u32(0).u32(0);
                    });
                    w.full(b"stco", 0, 0, |w| {
                        w.u32(0);
                    });
                });
            });
        });
    });
}

fn sample_entry(w: &mut W, k: &TrackKind) {
    match k {
        TrackKind::Video { codec, width, height, config } => {
            w.bx(&codec.fourcc(), |w| {
                w.zeros(6).u16(1); // reserved, data_reference_index
                w.zeros(16).u16(*width as u16).u16(*height as u16);
                w.u32(0x0048_0000).u32(0x0048_0000).u32(0).u16(1).zeros(32).u16(0x0018).u16(0xFFFF);
                let cfg_box = match codec {
                    Codec::H264 => b"avcC",
                    Codec::H265 => b"hvcC",
                };
                w.bx(cfg_box, |w| {
                    w.bytes(config);
                });
            });
        }
        TrackKind::Aac { sample_rate, channels, asc } => {
            w.bx(b"mp4a", |w| {
                w.zeros(6).u16(1).zeros(8);
                w.u16(*channels).u16(16).u16(0).u16(0).u32(sample_rate << 16);
                w.full(b"esds", 0, 0, |w| esds(w, asc));
            });
        }
    }
}

/// ES_Descriptor for AAC (ISO 14496-1 §7.2.6.5), single-byte lengths.
fn esds(w: &mut W, asc: &[u8]) {
    // Payload lengths: DSI = asc; DCD = 13 + DSI (with its 2-byte header);
    // ES = ES_ID + flags (3) + DCD + SL (3), each sub-descriptor with header.
    let dcd_payload = 13 + 2 + asc.len();
    let es_payload = 3 + (2 + dcd_payload) + 3;
    w.u8(0x03).u8(es_payload as u8).u16(0).u8(0);
    w.u8(0x04).u8(dcd_payload as u8).u8(0x40).u8(0x15).zeros(3).u32(0).u32(0);
    w.u8(0x05).u8(asc.len() as u8).bytes(asc);
    w.u8(0x06).u8(1).u8(0x02);
}

/// One `sidx` reference: a fragment (`moof` + `mdat`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SidxRef {
    /// Bytes from this fragment's `moof` to the next one's.
    pub size: u32,
    /// Duration in the sidx timescale.
    pub duration: u32,
    /// The fragment starts with a sync sample.
    pub sap: bool,
}

/// Segment index (ISO 14496-12 §8.16.3) over fragments that immediately
/// follow it, for `track_id`'s timeline. Lets players seek without reading
/// every `moof`.
pub fn sidx(track_id: u32, timescale: u32, earliest_pts: u64, refs: &[SidxRef]) -> Vec<u8> {
    let mut w = W(Vec::new());
    w.full(b"sidx", 1, 0, |w| {
        w.u32(track_id).u32(timescale).u64(earliest_pts).u64(0).u16(0).u16(refs.len() as u16);
        for r in refs {
            w.u32(r.size & 0x7FFF_FFFF).u32(r.duration);
            w.u32(if r.sap { 0x9000_0000 } else { 0 });
        }
    });
    w.0
}

/// A fragment's `moof` (one `traf` per run) and its `mdat` box header. The
/// `mdat` payload that follows is the runs' sample data, in run order.
pub fn fragment_header(seq: u32, runs: &[TrackRun]) -> Vec<u8> {
    let mut w = W(Vec::new());
    let mut offset_fields = Vec::new();
    w.bx(b"moof", |w| {
        w.full(b"mfhd", 0, 0, |w| {
            w.u32(seq);
        });
        for r in runs {
            w.bx(b"traf", |w| {
                w.full(b"tfhd", 0, 0x02_0000, |w| {
                    w.u32(r.track_id);
                });
                w.full(b"tfdt", 1, 0, |w| {
                    w.u64(r.base_dts);
                });
                w.full(b"trun", 1, 0xF01, |w| {
                    w.u32(r.samples.len() as u32);
                    offset_fields.push(w.0.len());
                    w.u32(0);
                    for s in r.samples {
                        let flags = if s.sync { 0x0200_0000 } else { 0x0101_0000 };
                        w.u32(s.duration).u32(s.size).u32(flags).u32(s.cts_offset as u32);
                    }
                });
            });
        }
    });
    // data_offset is relative to the start of the moof (default-base-is-moof).
    let mut off = w.0.len() + 8;
    for (r, &f) in runs.iter().zip(&offset_fields) {
        w.0[f..f + 4].copy_from_slice(&(off as u32).to_be_bytes());
        off += r.data_len();
    }
    let mdat = 8 + runs.iter().map(|r| r.data_len()).sum::<usize>();
    w.u32(mdat as u32).bytes(b"mdat");
    w.0
}

/// A whole fragment; `data[i]` is run `i`'s concatenated sample data.
pub fn fragment(seq: u32, runs: &[TrackRun], data: &[&[u8]]) -> Vec<u8> {
    let mut out = fragment_header(seq, runs);
    for (r, d) in runs.iter().zip(data) {
        assert_eq!(r.data_len(), d.len(), "run data length");
        out.extend_from_slice(d);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Walk top-level boxes: (type, size).
    fn boxes(b: &[u8]) -> Vec<([u8; 4], usize)> {
        let mut v = Vec::new();
        let mut i = 0;
        while i + 8 <= b.len() {
            let n = u32::from_be_bytes(b[i..i + 4].try_into().unwrap()) as usize;
            v.push((b[i + 4..i + 8].try_into().unwrap(), n));
            i += n;
        }
        assert_eq!(i, b.len());
        v
    }

    #[test]
    fn fragment_layout_and_offsets() {
        let s = [Sample { duration: 3000, size: 3, sync: true, cts_offset: 0 }];
        let a = [Sample { duration: 1024, size: 2, sync: true, cts_offset: 0 }];
        let f = fragment(
            1,
            &[TrackRun { track_id: 1, base_dts: 0, samples: &s }, TrackRun { track_id: 2, base_dts: 0, samples: &a }],
            &[&[1, 2, 3], &[4, 5]],
        );
        let bx = boxes(&f);
        assert_eq!(bx.iter().map(|b| &b.0).collect::<Vec<_>>(), [b"moof", b"mdat"]);
        let moof = bx[0].1;
        assert_eq!(&f[moof + 8..], &[1, 2, 3, 4, 5]);
    }

    #[test]
    fn init_segment_is_well_formed() {
        let t = Track {
            id: 1,
            timescale: 90000,
            kind: TrackKind::Video { codec: Codec::H264, width: 640, height: 360, config: vec![1, 2, 3] },
        };
        let i = init_segment(&[t], Some(1234));
        let bx = boxes(&i);
        assert_eq!(bx.iter().map(|b| &b.0).collect::<Vec<_>>(), [b"ftyp", b"moov"]);
        assert!(i.windows(4).any(|w| w == b"mehd"));
    }

    #[test]
    fn sidx_layout() {
        let refs = [SidxRef { size: 100, duration: 9000, sap: true }, SidxRef { size: 50, duration: 3000, sap: false }];
        let b = sidx(1, 90000, 0, &refs);
        assert_eq!(boxes(&b), vec![(*b"sidx", 12 + 28 + 24)]);
        assert_eq!(&b[38..40], &2u16.to_be_bytes());
        assert_eq!(&b[40..44], &100u32.to_be_bytes());
        assert_eq!(b[48] & 0x80, 0x80);
        assert_eq!(b[60] & 0x80, 0);
    }
}
