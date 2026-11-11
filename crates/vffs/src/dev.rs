//! Block device abstraction (DESIGN.md §11).

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::Arc;

/// A raw block device. Offsets and lengths of writes are `pad_unit`-aligned;
/// reads are at least sector-aligned.
pub trait BlockDev: Send + Sync {
    /// Size in bytes.
    fn size(&self) -> u64;
    fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<()>;
    fn write_at(&self, buf: &[u8], off: u64) -> io::Result<()>;
    /// Make all completed writes durable (device write cache included).
    fn flush(&self) -> io::Result<()>;
    /// Best-effort hint that a range no longer holds useful data.
    fn discard(&self, _off: u64, _len: u64) -> io::Result<()> {
        Ok(())
    }
}

impl<D: BlockDev + ?Sized> BlockDev for Arc<D> {
    fn size(&self) -> u64 {
        (**self).size()
    }
    fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        (**self).read_at(buf, off)
    }
    fn write_at(&self, buf: &[u8], off: u64) -> io::Result<()> {
        (**self).write_at(buf, off)
    }
    fn flush(&self) -> io::Result<()> {
        (**self).flush()
    }
    fn discard(&self, off: u64, len: u64) -> io::Result<()> {
        (**self).discard(off, len)
    }
}

impl<D: BlockDev + ?Sized> BlockDev for &D {
    fn size(&self) -> u64 {
        (**self).size()
    }
    fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        (**self).read_at(buf, off)
    }
    fn write_at(&self, buf: &[u8], off: u64) -> io::Result<()> {
        (**self).write_at(buf, off)
    }
    fn flush(&self) -> io::Result<()> {
        (**self).flush()
    }
    fn discard(&self, off: u64, len: u64) -> io::Result<()> {
        (**self).discard(off, len)
    }
}

/// An image file or a raw device node.
///
/// Raw devices: on macOS use `/dev/rdiskN` (opened with `F_NOCACHE`). Linux
/// `O_DIRECT` support (aligned buffers) arrives with `RawDev` in M4; until
/// then Linux block devices go through the page cache, flushed by `fdatasync`.
pub struct FileDev {
    file: File,
    size: u64,
    is_device: bool,
}

impl FileDev {
    pub fn open(path: impl AsRef<Path>, writable: bool) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(writable).open(path)?;
        let is_device = is_device(&file)?;
        let size = if is_device { device_size(&file)? } else { file.metadata()?.len() };
        if is_device {
            set_nocache(&file);
        }
        Ok(FileDev { file, size, is_device })
    }

    /// Create (or truncate) an image file of `size` bytes.
    pub fn create_image(path: impl AsRef<Path>, size: u64) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path)?;
        file.set_len(size)?;
        Ok(FileDev { file, size, is_device: false })
    }

    pub fn is_device(&self) -> bool {
        self.is_device
    }
}

impl BlockDev for FileDev {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        check_range(off, buf.len(), self.size)?;
        file_ext::read_exact_at(&self.file, buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> io::Result<()> {
        check_range(off, buf.len(), self.size)?;
        file_ext::write_all_at(&self.file, buf, off)
    }

    fn flush(&self) -> io::Result<()> {
        full_sync(&self.file, self.is_device)
    }
}

fn check_range(off: u64, len: usize, size: u64) -> io::Result<()> {
    match off.checked_add(len as u64) {
        Some(end) if end <= size => Ok(()),
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "I/O beyond end of device")),
    }
}

#[cfg(unix)]
mod file_ext {
    use std::fs::File;
    use std::io;
    use std::os::unix::fs::FileExt;
    pub fn read_exact_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<()> {
        f.read_exact_at(buf, off)
    }
    pub fn write_all_at(f: &File, buf: &[u8], off: u64) -> io::Result<()> {
        f.write_all_at(buf, off)
    }
}

#[cfg(unix)]
fn is_device(f: &File) -> io::Result<bool> {
    use std::os::unix::fs::FileTypeExt;
    let t = f.metadata()?.file_type();
    Ok(t.is_block_device() || t.is_char_device())
}

#[cfg(target_os = "macos")]
fn device_size(f: &File) -> io::Result<u64> {
    use std::os::fd::AsRawFd;
    // <sys/disk.h>: DKIOCGETBLOCKSIZE = _IOR('d', 24, uint32_t),
    //               DKIOCGETBLOCKCOUNT = _IOR('d', 25, uint64_t)
    const DKIOCGETBLOCKSIZE: libc::c_ulong = 0x4004_6418;
    const DKIOCGETBLOCKCOUNT: libc::c_ulong = 0x4008_6419;
    let fd = f.as_raw_fd();
    let mut bs: u32 = 0;
    let mut bc: u64 = 0;
    // SAFETY: ioctls write into the provided, correctly sized integers.
    unsafe {
        if libc::ioctl(fd, DKIOCGETBLOCKSIZE, &mut bs) != 0 || libc::ioctl(fd, DKIOCGETBLOCKCOUNT, &mut bc) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(bs as u64 * bc)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn device_size(f: &File) -> io::Result<u64> {
    use std::io::{Seek, SeekFrom};
    let mut f = f;
    let n = f.seek(SeekFrom::End(0))?;
    f.seek(SeekFrom::Start(0))?;
    Ok(n)
}

#[cfg(target_os = "macos")]
fn set_nocache(f: &File) {
    use std::os::fd::AsRawFd;
    // SAFETY: plain fcntl on an owned fd.
    unsafe {
        libc::fcntl(f.as_raw_fd(), libc::F_NOCACHE, 1);
    }
}

#[cfg(not(target_os = "macos"))]
fn set_nocache(_f: &File) {}

#[cfg(target_os = "macos")]
fn full_sync(f: &File, is_device: bool) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = f.as_raw_fd();
    if is_device {
        // Raw disk nodes reject fsync/F_FULLFSYNC (ENOTTY); flush the media
        // cache with DKIOCSYNCHRONIZE = _IOW('d', 22, dk_synchronize_t).
        #[repr(C)]
        struct DkSynchronize {
            offset: u64,
            length: u64, // 0 = whole device
            options: u32,
            reserved: [u8; 4],
        }
        const DKIOCSYNCHRONIZE: libc::c_ulong = 0x8018_6416;
        const _: () = assert!(size_of::<DkSynchronize>() == 24);
        let arg = DkSynchronize { offset: 0, length: 0, options: 0, reserved: [0; 4] };
        // SAFETY: ioctl reads the correctly sized, initialized struct.
        if unsafe { libc::ioctl(fd, DKIOCSYNCHRONIZE, &arg) } != 0 {
            return Err(io::Error::last_os_error());
        }
        return Ok(());
    }
    // fsync() on macOS does not flush the drive cache; F_FULLFSYNC does.
    // SAFETY: plain fcntl on an owned fd.
    if unsafe { libc::fcntl(fd, libc::F_FULLFSYNC) } == 0 {
        return Ok(());
    }
    f.sync_all()
}

#[cfg(not(target_os = "macos"))]
fn full_sync(f: &File, _is_device: bool) -> io::Result<()> {
    f.sync_data()
}
