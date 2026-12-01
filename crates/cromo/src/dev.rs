//! Block device abstraction (docs/implementation.md).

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
    /// The member devices behind this one, in address order: one for an
    /// ordinary device. A wrapper around a device forwards this.
    fn members(&self) -> Vec<MemberInfo> {
        vec![MemberInfo { base: 0, size: self.size(), state: MemberState::Ok }]
    }
}

/// State of one member of a multi-card volume (SPEC R2.14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberState {
    Ok,
    /// Readable; writes are refused (the card wore out, R10.5).
    ReadOnly,
    /// Not there, or failed: neither readable nor writable.
    Missing,
}

/// A member's place in a device's address space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemberInfo {
    pub base: u64,
    pub size: u64,
    pub state: MemberState,
}

impl<D: BlockDev + ?Sized> BlockDev for Arc<D> {
    fn size(&self) -> u64 {
        (**self).size()
    }
    fn members(&self) -> Vec<MemberInfo> {
        (**self).members()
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
    fn members(&self) -> Vec<MemberInfo> {
        (**self).members()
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
/// Raw devices bypass the page cache: on macOS `/dev/rdiskN` with
/// `F_NOCACHE`; on Linux block devices are opened `O_DIRECT`, and buffers
/// that are not 4 KiB-aligned go through an aligned bounce buffer.
pub struct FileDev {
    file: File,
    size: u64,
    is_device: bool,
    direct: bool,
}

/// Alignment for `O_DIRECT` buffers, offsets and lengths (≥ any logical
/// block size in use; CromoFS I/O is in 4 KiB units).
const DIRECT_ALIGN: usize = 4096;

impl FileDev {
    pub fn open(path: impl AsRef<Path>, writable: bool) -> io::Result<Self> {
        Self::open_with(path, writable, false)
    }

    /// Open for writing and, on a Linux block device, claim it exclusively
    /// (`O_EXCL`): the open fails with "busy" while it is mounted or another
    /// exclusive opener (a second recorder, `mkfs` tools) holds it, and
    /// theirs fail while this one does.
    pub fn open_exclusive(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::open_with(path, true, true)
    }

    fn open_with(path: impl AsRef<Path>, writable: bool, exclusive: bool) -> io::Result<Self> {
        let path = path.as_ref();
        let mut opts = OpenOptions::new();
        opts.read(true).write(writable);
        let direct = cfg!(target_os = "linux") && path_is_block_device(path);
        let _ = exclusive;
        #[cfg(target_os = "linux")]
        if direct {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_DIRECT | if exclusive { libc::O_EXCL } else { 0 });
        }
        let file = opts.open(path)?;
        let is_device = is_device(&file)?;
        let size = if is_device { device_size(&file)? } else { file.metadata()?.len() };
        if is_device {
            set_nocache(&file);
        }
        Ok(FileDev { file, size, is_device, direct })
    }

    /// Opened with `O_DIRECT` (Linux block device).
    pub fn is_direct(&self) -> bool {
        self.direct
    }

    /// Create (or truncate) an image file of `size` bytes.
    pub fn create_image(path: impl AsRef<Path>, size: u64) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path)?;
        file.set_len(size)?;
        Ok(FileDev { file, size, is_device: false, direct: false })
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
        if self.direct && !aligned(buf.as_ptr(), buf.len(), off) {
            return direct_read(&self.file, buf, off, self.size);
        }
        file_ext::read_exact_at(&self.file, buf, off)
    }

    fn write_at(&self, buf: &[u8], off: u64) -> io::Result<()> {
        check_range(off, buf.len(), self.size)?;
        if self.direct && !aligned(buf.as_ptr(), buf.len(), off) {
            return direct_write(&self.file, buf, off);
        }
        file_ext::write_all_at(&self.file, buf, off)
    }

    fn flush(&self) -> io::Result<()> {
        full_sync(&self.file, self.is_device)
    }
}

fn aligned(p: *const u8, len: usize, off: u64) -> bool {
    (p as usize) % DIRECT_ALIGN == 0 && len % DIRECT_ALIGN == 0 && off % DIRECT_ALIGN as u64 == 0
}

/// A zeroed, `DIRECT_ALIGN`-aligned buffer.
struct AlignedBuf {
    ptr: *mut u8,
    layout: std::alloc::Layout,
}

impl AlignedBuf {
    fn new(len: usize) -> Self {
        let layout = std::alloc::Layout::from_size_align(len.max(DIRECT_ALIGN), DIRECT_ALIGN).unwrap();
        // SAFETY: non-zero size; checked for null below.
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        if ptr.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        AlignedBuf { ptr, layout }
    }
    fn as_mut(&mut self) -> &mut [u8] {
        // SAFETY: ptr is valid for layout.size() bytes and uniquely borrowed.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.layout.size()) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        // SAFETY: allocated with this layout in `new`.
        unsafe { std::alloc::dealloc(self.ptr, self.layout) }
    }
}

/// Read through an aligned bounce buffer covering the aligned superset of the range.
fn direct_read(f: &File, buf: &mut [u8], off: u64, size: u64) -> io::Result<()> {
    let a = DIRECT_ALIGN as u64;
    let start = off / a * a;
    let end = (off + buf.len() as u64).div_ceil(a) * a;
    if end > size {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "unaligned read past the last aligned block"));
    }
    let mut b = AlignedBuf::new((end - start) as usize);
    file_ext::read_exact_at(f, b.as_mut(), start)?;
    let s = (off - start) as usize;
    buf.copy_from_slice(&b.as_mut()[s..s + buf.len()]);
    Ok(())
}

/// Write through an aligned bounce buffer. Offset and length must already be
/// aligned (CromoFS writes whole 4 KiB units); only the memory may not be.
fn direct_write(f: &File, buf: &[u8], off: u64) -> io::Result<()> {
    if off % DIRECT_ALIGN as u64 != 0 || buf.len() % DIRECT_ALIGN != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "O_DIRECT write not 4 KiB-aligned"));
    }
    let mut b = AlignedBuf::new(buf.len());
    b.as_mut()[..buf.len()].copy_from_slice(buf);
    file_ext::write_all_at(f, &b.as_mut()[..buf.len()], off)
}

fn path_is_block_device(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        std::fs::metadata(p).is_ok_and(|m| m.file_type().is_block_device())
    }
    #[cfg(not(unix))]
    {
        let _ = p;
        false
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
