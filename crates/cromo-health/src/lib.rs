//! SD card health for CromoFS recorders.
//!
//! Micron's industrial cards (i200, i300) answer a vendor HEALTH STATUS query:
//! CMD56 (GEN_CMD) in read mode with argument `0x110005FB` returns one 512-byte
//! block. Bytes 0..4 are the header `"MEBU"`. Byte 7 is the step size (1 %).
//! Byte 8 is the percentage of rated P/E cycles used in the QLC/TLC area, which
//! holds user data. Byte 9 is the same for the SLC area, which holds firmware
//! blocks and caches. When either reaches 100 % the card makes itself
//! permanently read-only: writes fail with `WP_VIOLATION` and the CSD's
//! `PERM_WRITE_PROTECT` bit is set. A recorder should alert well before that,
//! and CromoFS then serves playback only (SPEC.md §10).
//!
//! [`parse`] decodes a block on any platform. [`query`] sends the command
//! through Linux's `MMC_IOC_CMD` ioctl, which needs a native SD host
//! (`/dev/mmcblkN`) and `CAP_SYS_RAWIO`. USB card readers don't pass SD
//! commands through. Because CMD56 arguments are vendor-specific, [`query`]
//! refuses cards whose manufacturer ID isn't Micron's unless `force` is set.

use std::fmt;
use std::path::{Path, PathBuf};

/// The HEALTH STATUS argument. Bit 0 set means read mode.
pub const CMD56_HEALTH_ARG: u32 = 0x1100_05FB;
/// Micron's SD manufacturer ID (CID MID).
pub const MICRON_MID: u32 = 0x09;
/// Usage at or above this is reported as [`Level::Warn`].
pub const WARN_PCT: u8 = 80;
/// Usage at or above this is reported as [`Level::Critical`].
pub const CRITICAL_PCT: u8 = 95;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("not an SD/MMC block device with sysfs identity: {0}")]
    NotMmc(PathBuf),
    #[error(
        "card manufacturer 0x{mid:02x} ({name}) is not Micron; CMD56 health arguments are vendor-specific (use force to try anyway)"
    )]
    NotMicron { mid: u32, name: String },
    #[error("health block has header {0:02x?}, expected \"MEBU\" (card doesn't support HEALTH STATUS)")]
    BadHeader([u8; 4]),
    #[error("health block reports {what} {value} (expected a percentage 0..=100)")]
    BadValue { what: &'static str, value: u8 },
    #[error("CMD56 health query needs Linux (MMC_IOC_CMD)")]
    Unsupported,
}

pub type Result<T> = std::result::Result<T, Error>;

/// How close the card is to wearing out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Ok,
    /// At least [`WARN_PCT`] used: plan a replacement.
    Warn,
    /// At least [`CRITICAL_PCT`] used: replace soon.
    Critical,
    /// 100 % used: the card is (or is about to be) permanently read-only.
    ReadOnly,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Ok => "ok",
            Level::Warn => "warn",
            Level::Critical => "critical",
            Level::ReadOnly => "read-only",
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A decoded HEALTH STATUS block.
#[derive(Clone, Debug)]
pub struct Health {
    /// Percentage of rated P/E cycles used in the QLC/TLC (user data) area.
    pub qlc_used_pct: u8,
    /// Percentage of rated P/E cycles used in the SLC (firmware, cache) area.
    pub slc_used_pct: u8,
    /// Resolution of the two percentages (1 on the cards documented so far).
    pub step_pct: u8,
    /// The whole block, for logging.
    pub raw: [u8; 512],
}

impl Health {
    /// The more worn of the two areas decides: either at 100 % locks the card.
    pub fn used_pct(&self) -> u8 {
        self.qlc_used_pct.max(self.slc_used_pct)
    }

    pub fn level(&self) -> Level {
        match self.used_pct() {
            100.. => Level::ReadOnly,
            p if p >= CRITICAL_PCT => Level::Critical,
            p if p >= WARN_PCT => Level::Warn,
            _ => Level::Ok,
        }
    }
}

/// Decodes a HEALTH STATUS block.
pub fn parse(block: &[u8; 512]) -> Result<Health> {
    let hdr = [block[0], block[1], block[2], block[3]];
    if &hdr != b"MEBU" {
        return Err(Error::BadHeader(hdr));
    }
    let pct = |what, value: u8| if value <= 100 { Ok(value) } else { Err(Error::BadValue { what, value }) };
    Ok(Health {
        qlc_used_pct: pct("QLC usage", block[8])?,
        slc_used_pct: pct("SLC usage", block[9])?,
        step_pct: block[7],
        raw: *block,
    })
}

/// A card's identity, from sysfs.
#[derive(Clone, Debug)]
pub struct CardId {
    /// Manufacturer ID (CID MID).
    pub mid: u32,
    /// OEM/application ID, as text when printable (e.g. "AP").
    pub oem: String,
    /// Product name (e.g. "MB6BC").
    pub name: String,
    /// The full CID register, hex.
    pub cid: String,
    /// Manufacturing date as sysfs prints it (MM/YYYY).
    pub date: String,
    /// The card's preferred erase size (its allocation unit), in bytes.
    pub preferred_erase_size: Option<u64>,
}

/// Reads a block device's card identity from `/sys/block/<dev>/device`.
/// Partitions (`mmcblk0p1`) resolve to their whole disk.
pub fn card_id(dev: &Path) -> Result<CardId> {
    let sys = sysfs_device(dev)?;
    let read = |k: &str| std::fs::read_to_string(sys.join(k)).map(|s| s.trim().to_string());
    let hex = |s: &str| u32::from_str_radix(s.trim_start_matches("0x"), 16).ok();
    let mid = read("manfid").ok().as_deref().and_then(hex).ok_or_else(|| Error::NotMmc(dev.into()))?;
    let oem = read("oemid").unwrap_or_default();
    let oem = hex(&oem)
        .filter(|v| *v <= 0xffff)
        .map(|v| [(v >> 8) as u8, v as u8])
        .filter(|b| b.iter().all(u8::is_ascii_graphic))
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or(oem);
    Ok(CardId {
        mid,
        oem,
        name: read("name").unwrap_or_default(),
        cid: read("cid").unwrap_or_default(),
        date: read("date").unwrap_or_default(),
        preferred_erase_size: read("preferred_erase_size").ok().and_then(|s| s.parse().ok()),
    })
}

fn sysfs_device(dev: &Path) -> Result<PathBuf> {
    let real = std::fs::canonicalize(dev)?;
    let name = real.file_name().and_then(|n| n.to_str()).ok_or_else(|| Error::NotMmc(dev.into()))?;
    // mmcblk0p1 → mmcblk0
    let disk = match name.rfind('p') {
        Some(i) if name.starts_with("mmcblk") && i > 6 && name[i + 1..].bytes().all(|b| b.is_ascii_digit()) => {
            &name[..i]
        }
        _ => name,
    };
    let sys = Path::new("/sys/block").join(disk).join("device");
    if sys.join("manfid").exists() { Ok(sys) } else { Err(Error::NotMmc(dev.into())) }
}

/// CMD56 arguments are vendor-specific: only Micron cards are queried,
/// unless `force` is set.
pub fn check_vendor(id: &CardId, force: bool) -> Result<()> {
    if id.mid != MICRON_MID && !force {
        return Err(Error::NotMicron { mid: id.mid, name: id.name.clone() });
    }
    Ok(())
}

/// Reads the card's HEALTH STATUS. Checks the card is Micron's first unless
/// `force` is set.
pub fn query(dev: &Path, force: bool) -> Result<(CardId, Health)> {
    let id = card_id(dev)?;
    check_vendor(&id, force)?;
    let block = cmd56_read(dev, CMD56_HEALTH_ARG)?;
    Ok((id, parse(&block)?))
}

/// Sends CMD56 in read mode and returns the 512-byte data block.
#[cfg(target_os = "linux")]
pub fn cmd56_read(dev: &Path, arg: u32) -> Result<[u8; 512]> {
    use std::os::fd::AsRawFd;
    // linux/mmc/ioctl.h, struct mmc_ioc_cmd (72 bytes).
    #[repr(C)]
    #[derive(Default)]
    struct MmcIocCmd {
        write_flag: libc::c_int,
        is_acmd: libc::c_int,
        opcode: u32,
        arg: u32,
        response: [u32; 4],
        flags: libc::c_uint,
        blksz: libc::c_uint,
        blocks: libc::c_uint,
        postsleep_min_us: libc::c_uint,
        postsleep_max_us: libc::c_uint,
        data_timeout_ns: libc::c_uint,
        cmd_timeout_ms: libc::c_uint,
        pad: u32,
        data_ptr: u64,
    }
    const _: () = assert!(std::mem::size_of::<MmcIocCmd>() == 72);
    // linux/mmc/core.h response and command-type flags.
    const MMC_RSP_PRESENT: u32 = 1 << 0;
    const MMC_RSP_CRC: u32 = 1 << 2;
    const MMC_RSP_OPCODE: u32 = 1 << 4;
    const MMC_CMD_ADTC: u32 = 1 << 5;
    const MMC_RSP_SPI_S1: u32 = 1 << 7;
    const MMC_RSP_R1: u32 = MMC_RSP_PRESENT | MMC_RSP_CRC | MMC_RSP_OPCODE;
    const SD_GEN_CMD: u32 = 56;
    // _IOWR(MMC_BLOCK_MAJOR = 179, 0, struct mmc_ioc_cmd)
    const MMC_IOC_CMD: u32 = (3 << 30) | ((std::mem::size_of::<MmcIocCmd>() as u32) << 16) | (179 << 8);

    let f = std::fs::OpenOptions::new().read(true).write(true).open(dev)?;
    let mut buf = [0u8; 512];
    let mut cmd = MmcIocCmd {
        opcode: SD_GEN_CMD,
        arg,
        flags: MMC_RSP_SPI_S1 | MMC_RSP_R1 | MMC_CMD_ADTC,
        blksz: 512,
        blocks: 1,
        data_ptr: buf.as_mut_ptr() as u64,
        ..Default::default()
    };
    // SAFETY: `cmd` matches the kernel's struct mmc_ioc_cmd layout, and
    // `data_ptr` points at a live 512-byte buffer (blksz × blocks).
    let r = unsafe { libc::ioctl(f.as_raw_fd(), MMC_IOC_CMD as _, &mut cmd as *mut MmcIocCmd) };
    if r < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(buf)
}

#[cfg(not(target_os = "linux"))]
pub fn cmd56_read(_dev: &Path, _arg: u32) -> Result<[u8; 512]> {
    Err(Error::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(qlc: u8, slc: u8) -> [u8; 512] {
        let mut b = [0xffu8; 512];
        b[..4].copy_from_slice(b"MEBU");
        b[7] = 1;
        b[8] = qlc;
        b[9] = slc;
        b
    }

    // spec: R10.1

    #[test]
    fn parses_the_documented_example() {
        // TN-SD-02's example from a used card: QLC 21 %, SLC 2 %.
        let h = parse(&block(0x15, 0x02)).unwrap();
        assert_eq!((h.qlc_used_pct, h.slc_used_pct, h.step_pct), (21, 2, 1));
        assert_eq!(h.level(), Level::Ok);
    }

    // spec: R10.2

    #[test]
    fn levels_follow_the_more_worn_area() {
        assert_eq!(parse(&block(79, 0)).unwrap().level(), Level::Ok);
        assert_eq!(parse(&block(0, 80)).unwrap().level(), Level::Warn);
        assert_eq!(parse(&block(94, 3)).unwrap().level(), Level::Warn);
        assert_eq!(parse(&block(95, 3)).unwrap().level(), Level::Critical);
        assert_eq!(parse(&block(10, 100)).unwrap().level(), Level::ReadOnly);
    }

    // spec: R10.3

    #[test]
    fn only_micron_cards_are_queried_unless_forced() {
        let card = |mid| CardId {
            mid,
            oem: "AP".into(),
            name: "MB6BC".into(),
            cid: String::new(),
            date: String::new(),
            preferred_erase_size: None,
        };
        assert!(check_vendor(&card(0x09), false).is_ok());
        assert!(matches!(check_vendor(&card(0x03), false), Err(Error::NotMicron { mid: 0x03, .. })));
        assert!(check_vendor(&card(0x03), true).is_ok());
    }

    // spec: R10.1

    #[test]
    fn rejects_other_blocks() {
        let mut b = block(1, 1);
        b[0] = 0;
        assert!(matches!(parse(&b), Err(Error::BadHeader(_))));
        assert!(matches!(parse(&[0u8; 512]), Err(Error::BadHeader(_))));
        assert!(matches!(parse(&block(101, 0)), Err(Error::BadValue { .. })));
    }
}
