//! `cromod`: the recorder daemon (SPEC §11). One process owns a volume;
//! publishers send it frames over a Unix socket, one message per frame.
//!
//! - [`proto`]: the wire protocol. Publishers in any language implement it
//!   directly, without linking CromoFS.
//! - [`server`]: the daemon, generic over the block device.
//! - [`client`]: a publisher in Rust.

pub mod client;
pub mod config;
pub mod proto;
pub mod server;
pub mod sock;

pub use client::{Client, ClientError};
pub use config::{Config, Track};
pub use server::{Options, Running, Stats, start};
pub use sock::{Conn, Listener};

/// Open the configured volume on `dev` and start serving it. Refuses a
/// device that holds another volume, before anything is written; never
/// formats.
pub fn serve<D: cromo::BlockDev + 'static>(
    cfg: &Config,
    dev: D,
    listener: Listener,
    mut opts: Options,
) -> anyhow::Result<Running<D>> {
    let vol = cromo::Volume::open(dev)?;
    let tracks = cfg.resolve(vol.superblock())?;
    opts.commit = std::time::Duration::from_millis(cfg.commit_ms.max(1));
    Ok(start(vol, tracks, opts, listener)?)
}
