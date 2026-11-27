//! `mkfs.<type>` link: the binary run through a symlink acts as `mkfs`.

#![cfg(unix)]

use std::process::Command;

#[test]
fn formats_through_mkfs_link() {
    let dir = std::env::temp_dir().join(format!("cromo-mkfs-link-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let link = dir.join("mkfs.cromofs");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_cromo"), &link).unwrap();
    let img = dir.join("card.img");
    let _ = std::fs::remove_file(&img);

    let out = Command::new(&link).arg("--size").arg("64M").arg("--seg-size").arg("1M").arg(&img).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let info = Command::new(env!("CARGO_BIN_EXE_cromo")).arg("info").arg(&img).output().unwrap();
    assert!(info.status.success(), "{}", String::from_utf8_lossy(&info.stderr));
    std::fs::remove_dir_all(&dir).unwrap();
}
