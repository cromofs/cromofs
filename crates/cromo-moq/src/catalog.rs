//! The catalog (R13.3): what a player needs to pick and decode a track,
//! built from `TRACK_INFO`.

use cromo_format::{TrackInfo, TrackKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogTrack {
    pub name: String,
    /// The codec string WebCodecs and MSE take, e.g. `avc1.64001F`.
    pub codec: String,
    pub kind: TrackKind,
    pub width: u32,
    pub height: u32,
    pub sample_rate: u32,
    pub channels: u16,
    pub timebase: (u32, u32),
    /// avcC / hvcC / AudioSpecificConfig: WebCodecs' `description`.
    pub init_data: Vec<u8>,
    /// Tracks with the same value are alternates of one another.
    pub alt_group: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Catalog {
    /// `(camera id, volume name)`.
    pub namespace: (String, String),
    pub tracks: Vec<CatalogTrack>,
}

/// The codec string for a track's configuration.
pub fn codec_string(info: &TrackInfo) -> String {
    let x = &info.extradata;
    match &info.codec {
        // avcC: profile, constraint flags, level.
        b"avc1" | b"avc3" if x.len() >= 4 => format!("avc1.{:02X}{:02X}{:02X}", x[1], x[2], x[3]),
        // hvcC: profile space and idc, compatibility flags (bit-reversed),
        // tier and level, constraint bytes without trailing zeros.
        b"hvc1" | b"hev1" if x.len() >= 13 => {
            let space = ["", "A", "B", "C"][(x[1] >> 6) as usize];
            let tier = if x[1] & 0x20 != 0 { 'H' } else { 'L' };
            let compat = u32::from_be_bytes([x[2], x[3], x[4], x[5]]).reverse_bits();
            let mut s = format!("hvc1.{space}{}.{compat:X}.{tier}{}", x[1] & 0x1F, x[12]);
            let constraints = &x[6..12];
            let n = constraints.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
            for b in &constraints[..n] {
                s.push_str(&format!(".{b:X}"));
            }
            s
        }
        // AudioSpecificConfig: audio object type.
        b"mp4a" if !x.is_empty() => format!("mp4a.40.{}", x[0] >> 3),
        b"Opus" => "opus".into(),
        other => String::from_utf8_lossy(other).trim().to_string(),
    }
}

impl CatalogTrack {
    pub fn new(name: &str, info: &TrackInfo, alt_group: Option<u32>) -> Self {
        CatalogTrack {
            name: name.into(),
            codec: codec_string(info),
            kind: info.kind,
            width: info.width,
            height: info.height,
            sample_rate: info.sample_rate,
            channels: info.channels,
            timebase: (info.timebase_num, info.timebase_den),
            init_data: info.extradata.clone(),
            alt_group,
        }
    }
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            out.push(if i <= c.len() { T[(n >> shift & 63) as usize] as char } else { '=' });
        }
    }
    out
}

fn json_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl Catalog {
    /// The catalog object: JSON, one line.
    pub fn to_json(&self) -> String {
        let tracks: Vec<String> = self
            .tracks
            .iter()
            .map(|t| {
                let mut f =
                    vec![format!("\"name\":{}", json_str(&t.name)), format!("\"codec\":{}", json_str(&t.codec))];
                match t.kind {
                    TrackKind::Video => f.push(format!("\"width\":{},\"height\":{}", t.width, t.height)),
                    TrackKind::Audio => f.push(format!("\"samplerate\":{},\"channels\":{}", t.sample_rate, t.channels)),
                    TrackKind::Meta => {}
                }
                f.push(format!("\"timebase\":[{},{}]", t.timebase.0, t.timebase.1));
                if !t.init_data.is_empty() {
                    f.push(format!("\"initData\":{}", json_str(&base64(&t.init_data))));
                }
                if let Some(g) = t.alt_group {
                    f.push(format!("\"altGroup\":{g}"));
                }
                format!("{{{}}}", f.join(","))
            })
            .collect();
        format!(
            "{{\"version\":1,\"namespace\":[{},{}],\"packaging\":\"loc\",\"tracks\":[{}]}}",
            json_str(&self.namespace.0),
            json_str(&self.namespace.1),
            tracks.join(",")
        )
    }
}
