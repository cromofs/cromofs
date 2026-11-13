/* Errors, buffers, CRC32C, arithmetic. SPDX-License-Identifier: MIT OR Apache-2.0 */

#include <pthread.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>

#include "vffs_int.h"

/* ------------------------------------------------------------------------
 * Per-thread error state (POSIX thread-specific data: C99 has no
 * thread-local storage).
 * ---------------------------------------------------------------------- */

#define ERR_LEN 512

typedef struct {
    char msg[ERR_LEN];
    const char *fmt_reason;
} err_state;

static pthread_key_t err_key;
static pthread_once_t err_once = PTHREAD_ONCE_INIT;
static int err_key_ok;
/* Used if thread-specific storage is unavailable (allocation failure). */
static err_state err_fallback;

static void err_init(void) { err_key_ok = pthread_key_create(&err_key, free) == 0; }

static err_state *err_get(void) {
    err_state *s;
    pthread_once(&err_once, err_init);
    if (!err_key_ok) return &err_fallback;
    s = pthread_getspecific(err_key);
    if (!s) {
        s = calloc(1, sizeof *s);
        if (!s || pthread_setspecific(err_key, s) != 0) {
            free(s);
            return &err_fallback;
        }
    }
    return s;
}

int vf_err(int code, const char *fmt, ...) {
    err_state *s = err_get();
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(s->msg, sizeof s->msg, fmt, ap);
    va_end(ap);
    return code;
}

const char *vffs_last_error(void) { return err_get()->msg; }

const char *vf_fmt_reason(void) {
    const char *r = err_get()->fmt_reason;
    return r ? r : "invalid data";
}

int vf_fmt_fail(const char *why) {
    err_get()->fmt_reason = why;
    return VFFS_EFORMAT;
}

int vf_oom(void) { return vf_err(VFFS_EINTERNAL, "out of memory"); }

int vf_io(int rc, const char *what) {
    (void)rc;
    return vf_err(VFFS_EIO, "I/O error: %s", what);
}

/* ------------------------------------------------------------------------
 * Buffers
 * ---------------------------------------------------------------------- */

void *vf_grow(void *p, size_t *cap, size_t need, size_t elsz) {
    size_t c = p ? *cap : 0;
    void *q;
    if (p && need <= c) return p;
    if (c < 8) c = 8;
    while (c < need) {
        if (c > ((size_t)-1) / 2) return NULL;
        c *= 2;
    }
    if (c > ((size_t)-1) / elsz) return NULL;
    q = realloc(p, c * elsz);
    if (!q) return NULL;
    *cap = c;
    return q;
}

int vf_buf_reserve(vf_buf *b, size_t extra) {
    void *q;
    if (extra > ((size_t)-1) - b->len) return vf_oom();
    if (b->len + extra <= b->cap && b->p) return 0;
    q = vf_grow(b->p, &b->cap, b->len + extra, 1);
    if (!q) return vf_oom();
    b->p = q;
    return 0;
}

int vf_buf_put(vf_buf *b, const void *d, size_t n) {
    int rc = vf_buf_reserve(b, n);
    if (rc) return rc;
    if (n) memcpy(b->p + b->len, d, n);
    b->len += n;
    return 0;
}

int vf_buf_zeros(vf_buf *b, size_t n) {
    int rc = vf_buf_reserve(b, n);
    if (rc) return rc;
    if (n) memset(b->p + b->len, 0, n);
    b->len += n;
    return 0;
}

void vf_buf_drain(vf_buf *b, size_t n) {
    if (n >= b->len) {
        b->len = 0;
        return;
    }
    memmove(b->p, b->p + n, b->len - n);
    b->len -= n;
}

void vf_buf_free(vf_buf *b) {
    free(b->p);
    b->p = NULL;
    b->len = b->cap = 0;
}

/* ------------------------------------------------------------------------
 * CRC32C
 * ---------------------------------------------------------------------- */

#include "crc32c_tab.h"

uint32_t vf_crc32c(const void *data, size_t len) {
    const uint8_t *p = data;
    uint32_t c = 0xffffffffu;
    while (len && ((uintptr_t)p & 7)) {
        c = crc32c_tab[0][(c ^ *p++) & 0xff] ^ (c >> 8);
        len--;
    }
    while (len >= 8) {
        uint32_t lo = c ^ vf_get32(p), hi = vf_get32(p + 4);
        c = crc32c_tab[7][lo & 0xff] ^ crc32c_tab[6][(lo >> 8) & 0xff] ^ crc32c_tab[5][(lo >> 16) & 0xff] ^
            crc32c_tab[4][lo >> 24] ^ crc32c_tab[3][hi & 0xff] ^ crc32c_tab[2][(hi >> 8) & 0xff] ^
            crc32c_tab[1][(hi >> 16) & 0xff] ^ crc32c_tab[0][hi >> 24];
        p += 8;
        len -= 8;
    }
    while (len--) c = crc32c_tab[0][(c ^ *p++) & 0xff] ^ (c >> 8);
    return c ^ 0xffffffffu;
}

/* ------------------------------------------------------------------------
 * 128-bit multiply-divide
 * ---------------------------------------------------------------------- */

static uint64_t mag(int64_t x) { return x < 0 ? (uint64_t)0 - (uint64_t)x : (uint64_t)x; }

int64_t vf_muldiv(int64_t a, int64_t b, int64_t c) {
    uint64_t ua = mag(a), ub = mag(b), uc = mag(c);
    uint64_t a0 = ua & 0xffffffffu, a1 = ua >> 32, b0 = ub & 0xffffffffu, b1 = ub >> 32;
    uint64_t p00 = a0 * b0, p01 = a0 * b1, p10 = a1 * b0, p11 = a1 * b1;
    uint64_t mid = (p00 >> 32) + (p01 & 0xffffffffu) + (p10 & 0xffffffffu);
    uint64_t lo = (p00 & 0xffffffffu) | (mid << 32);
    uint64_t hi = p11 + (p01 >> 32) + (p10 >> 32) + (mid >> 32);
    /* 128 / 64 long division, keeping a 128-bit quotient. */
    uint64_t qhi = 0, qlo = 0, rem = 0;
    int i, neg = ((a < 0) ^ (b < 0) ^ (c < 0)) != 0;
    for (i = 127; i >= 0; i--) {
        uint64_t bit = i >= 64 ? (hi >> (i - 64)) & 1 : (lo >> i) & 1;
        int carry = (int)((rem >> 63) & 1);
        rem = rem << 1 | bit;
        qhi = qhi << 1 | qlo >> 63;
        qlo <<= 1;
        if (carry || rem >= uc) {
            rem -= uc;
            qlo |= 1;
        }
    }
    (void)qhi;
    if (neg) qlo = (uint64_t)0 - qlo;
    return vf_i64(qlo);
}
