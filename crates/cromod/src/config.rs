//! Daemon configuration (`/etc/cromo/NAME.toml`).

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use cromo_format::Superblock;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The volume to record to. Any other card is refused.
    pub vol_uuid: String,
    /// Member devices; use `/dev/disk/by-id/...` paths.
    pub members: Vec<PathBuf>,
    #[serde(default = "default_commit_ms")]
    pub commit_ms: u64,
    /// Socket path; default `/run/cromo/NAME.sock`.
    pub socket: Option<PathBuf>,
    /// Track name → where it is stored and who may publish it.
    pub tracks: BTreeMap<String, TrackEntry>,
}

fn default_commit_ms() -> u64 {
    1000
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrackEntry {
    /// Log name, as given to `mkfs`.
    pub log: String,
    /// Track id within the log.
    pub id: u8,
    /// User names, group names, or numeric uids.
    pub writers: Vec<String>,
}

/// A configured track, resolved against the volume and the user database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub name: String,
    pub log: u16,
    pub id: u8,
    pub uids: Vec<u32>,
    pub gids: Vec<u32>,
}

impl Track {
    pub fn allows(&self, uid: u32, gid: u32) -> bool {
        self.uids.contains(&uid) || self.gids.contains(&gid)
    }
}

pub fn parse_uuid(s: &str) -> Result<[u8; 16]> {
    let hex: Vec<u8> = s.bytes().filter(|b| *b != b'-').collect();
    if hex.len() != 32 {
        bail!("vol_uuid: expected 32 hex digits, got {}", hex.len());
    }
    let mut out = [0u8; 16];
    for (i, o) in out.iter_mut().enumerate() {
        let pair = std::str::from_utf8(&hex[2 * i..2 * i + 2])?;
        *o = u8::from_str_radix(pair, 16).context("vol_uuid: not hex")?;
    }
    Ok(out)
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        Ok(toml::from_str(text)?)
    }

    /// Check the volume is the configured one and resolve the tracks.
    pub fn resolve(&self, sb: &Superblock) -> Result<Vec<Track>> {
        let want = parse_uuid(&self.vol_uuid)?;
        if sb.vol_uuid != want {
            bail!("wrong card: the device holds another volume than the configured vol_uuid");
        }
        let mut out: Vec<Track> = Vec::new();
        for (name, t) in &self.tracks {
            if name.is_empty() || name.len() > crate::proto::MAX_NAME {
                bail!("track {name:?}: name must be 1..={} bytes", crate::proto::MAX_NAME);
            }
            let log = sb
                .logs
                .iter()
                .find(|l| l.name == t.log)
                .with_context(|| format!("track {name}: the volume has no log named {:?}", t.log))?
                .log_id;
            if let Some(o) = out.iter().find(|o| o.log == log && o.id == t.id) {
                bail!("tracks {} and {name} are both log {:?} id {}", o.name, t.log, t.id);
            }
            let (mut uids, mut gids) = (Vec::new(), Vec::new());
            for w in &t.writers {
                if let Ok(uid) = w.parse::<u32>() {
                    uids.push(uid);
                    continue;
                }
                let user = nix::unistd::User::from_name(w)?;
                let group = nix::unistd::Group::from_name(w)?;
                if user.is_none() && group.is_none() {
                    bail!("track {name}: no user or group named {w:?}");
                }
                uids.extend(user.map(|u| u.uid.as_raw()));
                gids.extend(group.map(|g| g.gid.as_raw()));
            }
            out.push(Track { name: name.clone(), log, id: t.id, uids, gids });
        }
        Ok(out)
    }
}
