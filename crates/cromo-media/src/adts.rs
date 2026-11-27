//! AAC in ADTS framing. CromoFS stores raw AAC frames (no ADTS header); the
//! stream's extradata is the 2-byte AudioSpecificConfig.

use crate::{Error, Result};

pub const SAMPLE_RATES: [u32; 13] =
    [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];

/// Samples per AAC-LC frame.
pub const FRAME_SAMPLES: u32 = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdtsConfig {
    /// Audio object type (2 = AAC-LC).
    pub object_type: u8,
    pub sf_index: u8,
    pub channels: u8,
}

impl AdtsConfig {
    pub fn sample_rate(&self) -> u32 {
        SAMPLE_RATES.get(self.sf_index as usize).copied().unwrap_or(0)
    }

    /// From an AudioSpecificConfig (the stream's extradata).
    pub fn from_asc(asc: &[u8]) -> Result<Self> {
        let [a, b, ..] = *asc else { return Err(Error::Truncated("AudioSpecificConfig")) };
        let c = AdtsConfig { object_type: a >> 3, sf_index: ((a & 7) << 1) | (b >> 7), channels: (b >> 3) & 0xF };
        if !(1..=4).contains(&c.object_type) || c.sample_rate() == 0 || c.channels > 7 {
            return Err(Error::Unsupported("AudioSpecificConfig not expressible in ADTS"));
        }
        Ok(c)
    }

    /// The 7-byte ADTS header (no CRC) for a raw frame of `len` bytes.
    pub fn header(&self, len: usize) -> [u8; 7] {
        let n = len + 7;
        [
            0xFF,
            0xF1,
            ((self.object_type - 1) << 6) | (self.sf_index << 2) | (self.channels >> 2),
            ((self.channels & 3) << 6) | ((n >> 11) as u8 & 3),
            (n >> 3) as u8,
            ((n & 7) << 5) as u8 | 0x1F,
            0xFC,
        ]
    }

    /// AudioSpecificConfig (ISO 14496-3 §1.6.2.1).
    pub fn audio_specific_config(&self) -> [u8; 2] {
        let v: u16 = ((self.object_type as u16) << 11) | ((self.sf_index as u16) << 7) | ((self.channels as u16) << 3);
        v.to_be_bytes()
    }
}

/// Split an ADTS stream into (config, raw frames). All frames must share one config.
pub fn parse_adts(data: &[u8]) -> Result<(AdtsConfig, Vec<&[u8]>)> {
    let mut frames = Vec::new();
    let mut cfg: Option<AdtsConfig> = None;
    let mut i = 0;
    while i + 7 <= data.len() {
        let h = &data[i..];
        if h[0] != 0xFF || h[1] & 0xF0 != 0xF0 {
            return Err(Error::Invalid("ADTS sync"));
        }
        let protection_absent = h[1] & 1 == 1;
        let c = AdtsConfig {
            object_type: (h[2] >> 6) + 1,
            sf_index: (h[2] >> 2) & 0xF,
            channels: ((h[2] & 1) << 2) | (h[3] >> 6),
        };
        let len = (((h[3] & 3) as usize) << 11) | ((h[4] as usize) << 3) | ((h[5] >> 5) as usize);
        let raw_blocks = (h[6] & 3) + 1;
        let hlen = if protection_absent { 7 } else { 9 };
        if raw_blocks != 1 {
            return Err(Error::Unsupported("ADTS frames with several raw data blocks"));
        }
        if len < hlen || i + len > data.len() {
            return Err(Error::Truncated("ADTS frame"));
        }
        match cfg {
            None => cfg = Some(c),
            Some(p) if p != c => return Err(Error::Unsupported("ADTS config change")),
            _ => {}
        }
        frames.push(&data[i + hlen..i + len]);
        i += len;
    }
    let cfg = cfg.ok_or(Error::Invalid("no ADTS frames"))?;
    if cfg.sample_rate() == 0 {
        return Err(Error::Invalid("ADTS sample rate"));
    }
    Ok((cfg, frames))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asc_for_aac_lc_48k_stereo() {
        let c = AdtsConfig { object_type: 2, sf_index: 3, channels: 2 };
        assert_eq!(c.audio_specific_config(), [0x11, 0x90]);
        assert_eq!(c.sample_rate(), 48000);
    }

    #[test]
    fn header_round_trips_through_the_parser() {
        let c = AdtsConfig::from_asc(&[0x11, 0x90]).unwrap();
        assert_eq!(c, AdtsConfig { object_type: 2, sf_index: 3, channels: 2 });
        let mut d = c.header(3).to_vec();
        d.extend_from_slice(&[7, 8, 9]);
        assert_eq!(parse_adts(&d).unwrap(), (c, vec![&[7, 8, 9][..]]));
    }

    #[test]
    fn parses_frames() {
        // AAC-LC, 44.1 kHz (index 4), 2 ch, protection absent, 3 payload bytes.
        let len = 10usize;
        let hdr = [
            0xFF,
            0xF1,
            (1 << 6) | (4 << 2),
            (2 << 6) | ((len >> 11) as u8 & 3),
            (len >> 3) as u8,
            ((len & 7) << 5) as u8 | 0x1F,
            0xFC,
        ];
        let mut d = hdr.to_vec();
        d.extend_from_slice(&[1, 2, 3]);
        d.extend_from_slice(&hdr);
        d.extend_from_slice(&[4, 5, 6]);
        let (c, f) = parse_adts(&d).unwrap();
        assert_eq!(c, AdtsConfig { object_type: 2, sf_index: 4, channels: 2 });
        assert_eq!(f, vec![&[1, 2, 3][..], &[4, 5, 6][..]]);
    }
}
