//! H.264 / H.265 Annex B: NAL splitting, access-unit grouping, SPS parsing
//! (dimensions, profile), `avcC` / `hvcC` records, and back to Annex B.
//!
//! CromoFS stores video samples as in MP4: NAL units with 4-byte big-endian
//! length prefixes, parameter sets out of band in the stream's extradata
//! (`avcC` / `hvcC`).

use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    H265,
}

impl Codec {
    pub fn fourcc(self) -> [u8; 4] {
        match self {
            Codec::H264 => *b"avc1",
            Codec::H265 => *b"hvc1",
        }
    }

    pub fn from_fourcc(f: &[u8; 4]) -> Option<Codec> {
        match f {
            b"avc1" | b"avc3" => Some(Codec::H264),
            b"hvc1" | b"hev1" => Some(Codec::H265),
            _ => None,
        }
    }

    pub fn nal_type(self, nal: &[u8]) -> u8 {
        match self {
            Codec::H264 => nal[0] & 0x1F,
            Codec::H265 => (nal[0] >> 1) & 0x3F,
        }
    }

    fn header_len(self) -> usize {
        match self {
            Codec::H264 => 1,
            Codec::H265 => 2,
        }
    }

    fn is_vcl(self, t: u8) -> bool {
        match self {
            Codec::H264 => (1..=5).contains(&t),
            Codec::H265 => t < 32,
        }
    }

    /// Random-access picture: H.264 IDR; H.265 IRAP (BLA, IDR, CRA).
    pub fn is_key(self, t: u8) -> bool {
        match self {
            Codec::H264 => t == 5,
            Codec::H265 => (16..=21).contains(&t),
        }
    }

    fn is_aud(self, t: u8) -> bool {
        match self {
            Codec::H264 => t == 9,
            Codec::H265 => t == 35,
        }
    }

    /// Parameter set kind, if any: 0 = VPS, 1 = SPS, 2 = PPS.
    fn param_set(self, t: u8) -> Option<usize> {
        match (self, t) {
            (Codec::H264, 7) => Some(1),
            (Codec::H264, 8) => Some(2),
            (Codec::H265, 32) => Some(0),
            (Codec::H265, 33) => Some(1),
            (Codec::H265, 34) => Some(2),
            _ => None,
        }
    }
}

/// Split an Annex B byte stream into NAL units (without start codes).
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut e = if k + 1 < starts.len() { starts[k + 1] - 3 } else { data.len() };
        // Trailing zeros belong to the next start code (4-byte form) or are padding.
        while e > s && data[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            out.push(&data[s..e]);
        }
    }
    out
}

/// One access unit (picture).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessUnit {
    pub key: bool,
    /// Sample data: length-prefixed NAL units, parameter sets and AUDs removed.
    pub sample: Vec<u8>,
    /// Parameter sets carried in-band with this AU, by kind (VPS, SPS, PPS).
    pub param_sets: [Vec<Vec<u8>>; 3],
}

/// Group NAL units into access units. A new AU starts at an AUD, or at a
/// VCL NAL that begins a picture (first_mb_in_slice == 0 /
/// first_slice_segment_in_pic_flag) once the current AU has a picture, or at a
/// parameter set / SEI after a picture.
pub fn access_units(codec: Codec, nals: &[&[u8]]) -> Vec<AccessUnit> {
    let mut out = Vec::new();
    let mut cur: Option<AccessUnit> = None;
    let mut has_vcl = false;
    for &nal in nals {
        if nal.len() < codec.header_len() {
            continue;
        }
        let t = codec.nal_type(nal);
        let vcl = codec.is_vcl(t);
        let first_in_pic = vcl && nal.len() > codec.header_len() && nal[codec.header_len()] & 0x80 != 0;
        let boundary = codec.is_aud(t) || (has_vcl && (first_in_pic || !vcl));
        if boundary {
            if let Some(au) = cur.take() {
                if has_vcl {
                    out.push(au);
                }
            }
            has_vcl = false;
        }
        let au =
            cur.get_or_insert_with(|| AccessUnit { key: false, sample: Vec::new(), param_sets: Default::default() });
        if codec.is_aud(t) {
            continue;
        }
        if let Some(k) = codec.param_set(t) {
            au.param_sets[k].push(nal.to_vec());
            continue;
        }
        if vcl {
            has_vcl = true;
            au.key |= codec.is_key(t);
        }
        au.sample.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        au.sample.extend_from_slice(nal);
    }
    if let Some(au) = cur {
        if has_vcl {
            out.push(au);
        }
    }
    out
}

/// Iterate the NAL units of a length-prefixed sample.
pub fn sample_nals(sample: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = sample;
    std::iter::from_fn(move || {
        if rest.len() < 4 {
            return None;
        }
        let n = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
        if rest.len() < 4 + n {
            return None;
        }
        let nal = &rest[4..4 + n];
        rest = &rest[4 + n..];
        Some(nal)
    })
}

// ---------------------------------------------------------------------------
// Bit reading
// ---------------------------------------------------------------------------

/// Remove emulation-prevention bytes (00 00 03 → 00 00).
pub fn rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    fn new(d: &'a [u8]) -> Self {
        Bits { d, pos: 0 }
    }

    fn u(&mut self, n: u32) -> Result<u64> {
        let mut v = 0u64;
        for _ in 0..n {
            let byte = *self.d.get(self.pos / 8).ok_or(Error::Truncated("SPS"))?;
            v = (v << 1) | ((byte >> (7 - self.pos % 8)) & 1) as u64;
            self.pos += 1;
        }
        Ok(v)
    }

    fn flag(&mut self) -> Result<bool> {
        Ok(self.u(1)? == 1)
    }

    fn ue(&mut self) -> Result<u64> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 32 {
                return Err(Error::Invalid("exp-golomb"));
            }
        }
        Ok((1u64 << zeros) - 1 + self.u(zeros)?)
    }

    fn se(&mut self) -> Result<i64> {
        let k = self.ue()?;
        Ok(if k % 2 == 1 { k.div_ceil(2) as i64 } else { -((k / 2) as i64) })
    }
}

// ---------------------------------------------------------------------------
// SPS
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpsInfo {
    pub width: u32,
    pub height: u32,
    pub chroma_format_idc: u8,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
}

/// Parse an H.264 SPS NAL (with header).
pub fn parse_sps_h264(nal: &[u8]) -> Result<SpsInfo> {
    let r = rbsp(nal);
    let mut b = Bits::new(r.get(1..).ok_or(Error::Truncated("SPS"))?);
    let profile = b.u(8)?;
    b.u(16)?; // constraint flags, level
    b.ue()?; // seq_parameter_set_id
    let (mut chroma, mut bdl, mut bdc) = (1u64, 8u64, 8u64);
    let mut separate = false;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma = b.ue()?;
        if chroma == 3 {
            separate = b.flag()?;
        }
        bdl = b.ue()? + 8;
        bdc = b.ue()? + 8;
        b.flag()?; // qpprime_y_zero_transform_bypass
        if b.flag()? {
            for i in 0..if chroma != 3 { 8 } else { 12 } {
                if b.flag()? {
                    let size = if i < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i64, 8i64);
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + b.se()? + 256) % 256;
                        }
                        last = if next == 0 { last } else { next };
                    }
                }
            }
        }
    }
    b.ue()?; // log2_max_frame_num_minus4
    match b.ue()? {
        0 => {
            b.ue()?;
        }
        1 => {
            b.flag()?;
            b.se()?;
            b.se()?;
            for _ in 0..b.ue()? {
                b.se()?;
            }
        }
        _ => {}
    }
    b.ue()?; // max_num_ref_frames
    b.flag()?; // gaps_in_frame_num_value_allowed
    let w_mbs = b.ue()? + 1;
    let h_units = b.ue()? + 1;
    let frame_mbs_only = b.flag()?;
    if !frame_mbs_only {
        b.flag()?;
    }
    b.flag()?; // direct_8x8_inference
    let (mut cl, mut cr, mut ct, mut cb) = (0, 0, 0, 0);
    if b.flag()? {
        (cl, cr, ct, cb) = (b.ue()?, b.ue()?, b.ue()?, b.ue()?);
    }
    let fmo = if frame_mbs_only { 1 } else { 2 };
    let (ux, uy) = match (chroma, separate) {
        (0, _) | (3, true) => (1, fmo),
        (1, _) => (2, 2 * fmo),
        (2, _) => (2, fmo),
        _ => (1, fmo),
    };
    let w = w_mbs * 16 - ux * (cl + cr);
    let h = fmo * h_units * 16 - uy * (ct + cb);
    Ok(SpsInfo {
        width: w as u32,
        height: h as u32,
        chroma_format_idc: chroma as u8,
        bit_depth_luma: bdl as u8,
        bit_depth_chroma: bdc as u8,
    })
}

/// H.265 SPS: dimensions plus the raw profile_tier_level general fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HevcSps {
    pub info: SpsInfo,
    /// general_profile_space .. general_level_idc (12 bytes), as in `hvcC`.
    pub ptl: [u8; 12],
    pub max_sub_layers: u8,
    pub temporal_id_nesting: bool,
}

/// Parse an H.265 SPS NAL (with header).
pub fn parse_sps_h265(nal: &[u8]) -> Result<HevcSps> {
    let r = rbsp(nal);
    let body = r.get(2..).ok_or(Error::Truncated("SPS"))?;
    if body.len() < 13 {
        return Err(Error::Truncated("SPS"));
    }
    let mut b = Bits::new(body);
    b.u(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = b.u(3)?;
    let nesting = b.flag()?;
    let ptl: [u8; 12] = body[1..13].try_into().unwrap();
    b.u(96)?; // general profile/tier/level
    let mut sub_profile = Vec::new();
    for _ in 0..max_sub_layers_minus1 {
        sub_profile.push((b.flag()?, b.flag()?));
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            b.u(2)?;
        }
    }
    for (p, l) in sub_profile {
        if p {
            b.u(88)?;
        }
        if l {
            b.u(8)?;
        }
    }
    b.ue()?; // sps_seq_parameter_set_id
    let chroma = b.ue()?;
    if chroma == 3 {
        b.flag()?;
    }
    let w = b.ue()?;
    let h = b.ue()?;
    let (sw, sh) = match chroma {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let (mut cl, mut cr, mut ct, mut cb) = (0, 0, 0, 0);
    if b.flag()? {
        (cl, cr, ct, cb) = (b.ue()?, b.ue()?, b.ue()?, b.ue()?);
    }
    let bdl = b.ue()? + 8;
    let bdc = b.ue()? + 8;
    Ok(HevcSps {
        info: SpsInfo {
            width: (w - sw * (cl + cr)) as u32,
            height: (h - sh * (ct + cb)) as u32,
            chroma_format_idc: chroma as u8,
            bit_depth_luma: bdl as u8,
            bit_depth_chroma: bdc as u8,
        },
        ptl,
        max_sub_layers: max_sub_layers_minus1 as u8 + 1,
        temporal_id_nesting: nesting,
    })
}

// ---------------------------------------------------------------------------
// Decoder configuration records
// ---------------------------------------------------------------------------

/// Parameter sets of a stream, by kind (VPS, SPS, PPS).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParamSets(pub [Vec<Vec<u8>>; 3]);

impl ParamSets {
    /// Replace kinds present in `new` (an AU's in-band sets). Returns whether anything changed.
    pub fn update(&mut self, new: &[Vec<Vec<u8>>; 3]) -> bool {
        let mut changed = false;
        for (mine, new) in self.0.iter_mut().zip(new) {
            if !new.is_empty() && new != mine {
                *mine = new.clone();
                changed = true;
            }
        }
        changed
    }

    pub fn complete(&self, codec: Codec) -> bool {
        let need = if codec == Codec::H265 { 0 } else { 1 };
        self.0[need..].iter().all(|v| !v.is_empty())
    }
}

/// Parameter sets in a decoder configuration record (`avcC` / `hvcC`), in
/// record order.
pub fn config_nals(codec: Codec, record: &[u8]) -> Result<Vec<&[u8]>> {
    let short = Error::Truncated("config record");
    let byte = |i: usize| record.get(i).copied().ok_or(short.clone());
    let mut out = Vec::new();
    // `n` length-prefixed NAL units at `*i`.
    let mut take = |i: &mut usize, n: usize| -> Result<()> {
        for _ in 0..n {
            let len = u16::from_be_bytes([byte(*i)?, byte(*i + 1)?]) as usize;
            out.push(record.get(*i + 2..*i + 2 + len).ok_or(short.clone())?);
            *i += 2 + len;
        }
        Ok(())
    };
    let mut i;
    match codec {
        Codec::H264 => {
            i = 6;
            take(&mut i, (byte(5)? & 0x1F) as usize)?;
            let n = byte(i)? as usize;
            i += 1;
            take(&mut i, n)?;
        }
        Codec::H265 => {
            i = 23;
            for _ in 0..byte(22)? {
                let n = u16::from_be_bytes([byte(i + 1)?, byte(i + 2)?]) as usize;
                i += 3;
                take(&mut i, n)?;
            }
        }
    }
    Ok(out)
}

/// Append `nals` to `out` as Annex B (4-byte start codes).
pub fn write_annexb<'a>(out: &mut Vec<u8>, nals: impl IntoIterator<Item = &'a [u8]>) {
    for nal in nals {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
}

/// Build the decoder configuration record (`avcC` or `hvcC` box payload)
/// and return it with the picture dimensions.
pub fn decoder_config(codec: Codec, ps: &ParamSets) -> Result<(Vec<u8>, SpsInfo)> {
    let [vps, sps, pps] = &ps.0;
    let first_sps = sps.first().ok_or(Error::Invalid("no SPS"))?;
    if pps.is_empty() || (codec == Codec::H265 && vps.is_empty()) {
        return Err(Error::Invalid("missing parameter sets"));
    }
    let mut out = Vec::new();
    match codec {
        Codec::H264 => {
            let info = parse_sps_h264(first_sps)?;
            if first_sps.len() < 4 {
                return Err(Error::Truncated("SPS"));
            }
            out.extend_from_slice(&[1, first_sps[1], first_sps[2], first_sps[3], 0xFF, 0xE0 | sps.len() as u8]);
            for s in sps {
                out.extend_from_slice(&(s.len() as u16).to_be_bytes());
                out.extend_from_slice(s);
            }
            out.push(pps.len() as u8);
            for p in pps {
                out.extend_from_slice(&(p.len() as u16).to_be_bytes());
                out.extend_from_slice(p);
            }
            if !matches!(first_sps[1], 66 | 77 | 88) {
                out.extend_from_slice(&[
                    0xFC | info.chroma_format_idc,
                    0xF8 | (info.bit_depth_luma - 8),
                    0xF8 | (info.bit_depth_chroma - 8),
                    0,
                ]);
            }
            Ok((out, info))
        }
        Codec::H265 => {
            let h = parse_sps_h265(first_sps)?;
            out.push(1);
            out.extend_from_slice(&h.ptl);
            out.extend_from_slice(&[0xF0, 0x00, 0xFC, 0xFC | h.info.chroma_format_idc]);
            out.push(0xF8 | (h.info.bit_depth_luma - 8));
            out.push(0xF8 | (h.info.bit_depth_chroma - 8));
            out.extend_from_slice(&[0, 0]); // avgFrameRate
            out.push(((h.max_sub_layers & 7) << 3) | ((h.temporal_id_nesting as u8) << 2) | 3);
            out.push(3);
            for (t, sets) in [(32u8, vps), (33, sps), (34, pps)] {
                out.push(0x80 | t);
                out.extend_from_slice(&(sets.len() as u16).to_be_bytes());
                for s in sets {
                    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
                    out.extend_from_slice(s);
                }
            }
            Ok((out, h.info))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_handles_3_and_4_byte_start_codes() {
        let d = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9, 9];
        assert_eq!(split_annexb(&d), vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 9, 9][..]]);
    }

    #[test]
    fn rbsp_strips_emulation_prevention() {
        assert_eq!(rbsp(&[0, 0, 3, 1, 0, 0, 3, 0, 3]), vec![0, 0, 1, 0, 0, 0, 3]);
    }

    #[test]
    fn exp_golomb() {
        // 1 → 0; 010 → 1; 011 → 2; 00100 → 3
        let d = [0b1010_0110, 0b0100_0000];
        let mut b = Bits::new(&d);
        assert_eq!((b.ue().unwrap(), b.ue().unwrap(), b.ue().unwrap(), b.ue().unwrap()), (0, 1, 2, 3));
    }

    #[test]
    fn config_records_back_to_nals() {
        let (sps, pps) = ([0x67u8, 0x42, 0, 0x1E], [0x68u8, 0xCE]);
        let avcc = [&[1, 0x42, 0, 0x1E, 0xFF, 0xE1, 0, 4][..], &sps, &[1, 0, 2], &pps].concat();
        assert_eq!(config_nals(Codec::H264, &avcc).unwrap(), vec![&sps[..], &pps[..]]);
        let vps = [0x40u8, 1, 7];
        let mut hvcc = vec![1; 22];
        hvcc.extend_from_slice(&[3]);
        for nal in [&vps[..], &sps[..], &pps[..]] {
            hvcc.extend_from_slice(&[0x20, 0, 1, 0, nal.len() as u8]);
            hvcc.extend_from_slice(nal);
        }
        assert_eq!(config_nals(Codec::H265, &hvcc).unwrap(), vec![&vps[..], &sps[..], &pps[..]]);
        assert!(config_nals(Codec::H264, &avcc[..10]).is_err());
        let mut out = Vec::new();
        write_annexb(&mut out, [&sps[..], &pps[..]]);
        assert_eq!(split_annexb(&out), vec![&sps[..], &pps[..]]);
    }

    #[test]
    fn groups_access_units() {
        let sps = [0x67u8, 0x42, 0, 0x1E];
        let idr = [0x65u8, 0x88, 1];
        let p1 = [0x41u8, 0x9A, 2];
        let p1b = [0x41u8, 0x1A, 3]; // second slice of the same picture
        let p2 = [0x41u8, 0x9B, 4];
        let nals: Vec<&[u8]> = vec![&sps, &idr, &p1, &p1b, &p2];
        let aus = access_units(Codec::H264, &nals);
        assert_eq!(aus.len(), 3);
        assert!(aus[0].key && !aus[1].key && !aus[2].key);
        assert_eq!(aus[0].param_sets[1], vec![sps.to_vec()]);
        assert_eq!(sample_nals(&aus[1].sample).collect::<Vec<_>>(), vec![&p1[..], &p1b[..]]);
    }
}
