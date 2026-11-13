/* Block device on an image file or a raw device node (dev.rs).
 * SPDX-License-Identifier: MIT OR Apache-2.0
 *
 * Raw devices bypass the page cache: on Linux, block devices are opened
 * O_DIRECT (buffers that aren't 4 KiB-aligned go through an aligned bounce
 * buffer); on macOS, F_NOCACHE, and flushes use DKIOCSYNCHRONIZE (raw disk
 * nodes) or F_FULLFSYNC (files), since fsync() there doesn't flush the
 * drive cache. Elsewhere: plain POSIX I/O and fsync().
 *
 * The platform feature macros below expose O_DIRECT and the Darwin fcntls;
 * they select library interfaces, not language extensions. */

#if defined(__linux__)
#define _GNU_SOURCE
#elif defined(__APPLE__)
#define _DARWIN_C_SOURCE
#else
#define _POSIX_C_SOURCE 200809L
#endif

#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <unistd.h>

#include "vffs_int.h"

#define DIRECT_ALIGN 4096u

typedef struct {
    vf_dev base;
    int fd;
    int is_device;
    int direct;
} filedev;

static int errno_code(int e) { return e == EROFS ? VFFS_EREADONLY : VFFS_EIO; }

static int check_range(const vf_dev *d, uint64_t off, size_t len) {
    return off <= d->size && len <= d->size - off ? 0 : VFFS_EINVAL;
}

static int pread_all(int fd, uint8_t *buf, size_t len, uint64_t off) {
    while (len) {
        ssize_t n = pread(fd, buf, len, (off_t)off);
        if (n < 0) {
            if (errno == EINTR) continue;
            return errno_code(errno);
        }
        if (n == 0) return VFFS_EIO; /* unexpected end of file */
        buf += n;
        len -= (size_t)n;
        off += (uint64_t)n;
    }
    return 0;
}

static int pwrite_all(int fd, const uint8_t *buf, size_t len, uint64_t off) {
    while (len) {
        ssize_t n = pwrite(fd, buf, len, (off_t)off);
        if (n < 0) {
            if (errno == EINTR) continue;
            return errno_code(errno);
        }
        if (n == 0) return VFFS_EIO;
        buf += n;
        len -= (size_t)n;
        off += (uint64_t)n;
    }
    return 0;
}

static int aligned(const void *p, size_t len, uint64_t off) {
    return (uintptr_t)p % DIRECT_ALIGN == 0 && len % DIRECT_ALIGN == 0 && off % DIRECT_ALIGN == 0;
}

static void *aligned_alloc_zero(size_t len) {
    void *p = NULL;
    if (len < DIRECT_ALIGN) len = DIRECT_ALIGN;
    if (posix_memalign(&p, DIRECT_ALIGN, len) != 0) return NULL;
    memset(p, 0, len);
    return p;
}

static int fd_read(vf_dev *d, void *buf, size_t len, uint64_t off) {
    filedev *f = (filedev *)d;
    int rc = check_range(d, off, len);
    if (rc) return rc;
    if (f->direct && !aligned(buf, len, off)) {
        uint64_t start = off / DIRECT_ALIGN * DIRECT_ALIGN;
        uint64_t end = (off + len + DIRECT_ALIGN - 1) / DIRECT_ALIGN * DIRECT_ALIGN;
        uint8_t *b;
        if (end > d->size) return VFFS_EINVAL; /* unaligned read past the last aligned block */
        b = aligned_alloc_zero((size_t)(end - start));
        if (!b) return VFFS_EIO;
        rc = pread_all(f->fd, b, (size_t)(end - start), start);
        if (!rc) memcpy(buf, b + (off - start), len);
        free(b);
        return rc;
    }
    return pread_all(f->fd, buf, len, off);
}

static int fd_write(vf_dev *d, const void *buf, size_t len, uint64_t off) {
    filedev *f = (filedev *)d;
    int rc = check_range(d, off, len);
    if (rc) return rc;
    if (f->direct && !aligned(buf, len, off)) {
        uint8_t *b;
        if (off % DIRECT_ALIGN || len % DIRECT_ALIGN) return VFFS_EINVAL; /* O_DIRECT write not aligned */
        b = aligned_alloc_zero(len);
        if (!b) return VFFS_EIO;
        memcpy(b, buf, len);
        rc = pwrite_all(f->fd, b, len, off);
        free(b);
        return rc;
    }
    return pwrite_all(f->fd, buf, len, off);
}

#if defined(__APPLE__)
/* <sys/disk.h> ioctls, by value so no Darwin-only header is needed. */
#define VF_DKIOCGETBLOCKSIZE 0x40046418ul
#define VF_DKIOCGETBLOCKCOUNT 0x40086419ul
#define VF_DKIOCSYNCHRONIZE 0x80186416ul
typedef struct {
    uint64_t offset, length; /* length 0 = whole device */
    uint32_t options;
    uint8_t reserved[4];
} vf_dk_synchronize;
#endif

static int fd_flush(vf_dev *d) {
    filedev *f = (filedev *)d;
#if defined(__APPLE__)
    if (f->is_device) {
        vf_dk_synchronize a;
        memset(&a, 0, sizeof a);
        return ioctl(f->fd, VF_DKIOCSYNCHRONIZE, &a) == 0 ? 0 : errno_code(errno);
    }
    if (fcntl(f->fd, F_FULLFSYNC) == 0) return 0;
    return fsync(f->fd) == 0 ? 0 : errno_code(errno);
#elif defined(__linux__)
    return fdatasync(f->fd) == 0 ? 0 : errno_code(errno);
#else
    return fsync(f->fd) == 0 ? 0 : errno_code(errno);
#endif
}

static void fd_close(vf_dev *d) {
    filedev *f = (filedev *)d;
    close(f->fd);
    free(f);
}

static const vf_dev_ops filedev_ops = {fd_read, fd_write, fd_flush, NULL, fd_close};

static int device_size(int fd, uint64_t *size) {
#if defined(__APPLE__)
    uint32_t bs = 0;
    uint64_t bc = 0;
    if (ioctl(fd, VF_DKIOCGETBLOCKSIZE, &bs) != 0 || ioctl(fd, VF_DKIOCGETBLOCKCOUNT, &bc) != 0) return -1;
    *size = (uint64_t)bs * bc;
    return 0;
#else
    off_t n = lseek(fd, 0, SEEK_END);
    if (n < 0 || lseek(fd, 0, SEEK_SET) < 0) return -1;
    *size = (uint64_t)n;
    return 0;
#endif
}

int vf_filedev_open(const char *path, int writable, vf_dev **out) {
    struct stat st;
    int flags = writable ? O_RDWR : O_RDONLY, fd;
    int direct = 0;
    filedev *f;
#if defined(__linux__)
    if (stat(path, &st) == 0 && S_ISBLK(st.st_mode)) {
        flags |= O_DIRECT;
        direct = 1;
    }
#endif
    fd = open(path, flags);
    if (fd < 0) return vf_err(VFFS_EIO, "opening %s: %s", path, strerror(errno));
    if (fstat(fd, &st) != 0) {
        int e = errno;
        close(fd);
        return vf_err(VFFS_EIO, "opening %s: %s", path, strerror(e));
    }
    f = calloc(1, sizeof *f);
    if (!f) {
        close(fd);
        return vf_oom();
    }
    f->base.ops = &filedev_ops;
    f->fd = fd;
    f->direct = direct;
    f->is_device = S_ISBLK(st.st_mode) || S_ISCHR(st.st_mode);
    if (f->is_device) {
        if (device_size(fd, &f->base.size) != 0) {
            int e = errno;
            close(fd);
            free(f);
            return vf_err(VFFS_EIO, "opening %s: %s", path, strerror(e));
        }
#if defined(__APPLE__)
        fcntl(fd, F_NOCACHE, 1);
#endif
    } else {
        f->base.size = (uint64_t)st.st_size;
    }
    *out = &f->base;
    return 0;
}
