/* VFFS C port: internal declarations. SPDX-License-Identifier: MIT OR Apache-2.0
 *
 * A module-for-module port of the Rust crates (vffs-format, vffs, the clip
 * part of vffs-view and vffs-media, vffs-capi). Same on-disk format, same
 * decisions: given the same calls, both write the same bytes. See DESIGN.md.
 *
 * Conventions: functions return 0 (or a count / boolean >= 0) on success
 * and a negative VFFS_E* code on failure. Lookups that may find nothing
 * return 1 (found) or 0 (not found). */

#ifndef VFFS_INT_H
#define VFFS_INT_H

#include <stddef.h>
#include <stdint.h>
#include <string.h>

#include "vffs.h"

/* ------------------------------------------------------------------------
 * Constants (vffs-format)
 * ---------------------------------------------------------------------- */

#define VF_BLOCK 4096u
#define VF_SECTOR 512u
#define VF_VERSION 1u
#define VF_MAX_LOGS 8
#define VF_MAX_STREAMS 16
#define VF_LOG_NAME_LEN 48
#define VF_REC_HDR 64u
#define VF_REC_ALIGN 8u
#define VF_MIN_SEG (64u * 1024u)
#define VF_MAX_SEG (256u * 1024u * 1024u)
#define VF_DATA_OFF VF_BLOCK

#define VF_MAGIC_SB 0x42534656u  /* "VFSB" */
#define VF_MAGIC_SEG 0x47534656u /* "VFSG" */
#define VF_MAGIC_REC 0x43524656u /* "VFRC" */
#define VF_MAGIC_SUM 0x4d534656u /* "VFSM" */

#define VF_PAD_STREAM 0xffu
#define VF_SUM_HDR 40u
#define VF_RAP_SIZE 24u
#define VF_MAX_RAPS ((VF_BLOCK - VF_SUM_HDR) / VF_RAP_SIZE) /* 169 */
#define VF_DIR_ENTRY 48u
#define VF_MAX_DIR 256u
#define VF_INFO_HDR 32u
/* Max encoded INFO payload the writer accepts; larger INFO records (never
 * written by a VFFS writer) are ignored on read. */
#define VF_MAX_INFO 2048u
#define VF_MAX_EXTRA (VF_MAX_INFO - VF_INFO_HDR)

/* Recovery window (recover.rs VERIFY_WINDOW). */
#define VF_VERIFY_WINDOW 8u

/* Frame / record types. */
enum { VF_KEY = 1, VF_SEEKP = 2, VF_OTHER = 3, VF_INFO = 4, VF_PAD = 5, VF_DIR = 6 };
#define VF_IS_RAP(t) ((t) == VF_KEY || (t) == VF_SEEKP)
#define VF_IS_META(t) ((t) == VF_INFO || (t) == VF_PAD || (t) == VF_DIR)

/* Record flags. */
#define VF_FRAG_FIRST 1u
#define VF_FRAG_MID 2u
#define VF_FRAG_LAST 4u
#define VF_CLOCK_DISCONT 8u
#define VF_FRAG_MASK 7u
#define VF_RFLAGS_KNOWN 15u

/* Summary flags. */
#define VF_SUM_TRUNCATED 1u

#define VF_NS INT64_C(1000000000)

/* ------------------------------------------------------------------------
 * Errors
 * ---------------------------------------------------------------------- */

/* Set the calling thread's error message; returns `code`. */
int vf_err(int code, const char *fmt, ...);
/* Reason of the last format-decode failure in this thread (static string). */
const char *vf_fmt_reason(void);
int vf_fmt_fail(const char *why); /* sets the reason; returns VFFS_EFORMAT */
/* An out-of-memory failure (VFFS_EINTERNAL). */
int vf_oom(void);
/* A device error from an operation where the Rust port reports a plain
 * I/O error (any code becomes VFFS_EIO). */
int vf_io(int rc, const char *what);

/* ------------------------------------------------------------------------
 * Little endian, wrapping arithmetic, buffers
 * ---------------------------------------------------------------------- */

static inline uint16_t vf_get16(const uint8_t *b) { return (uint16_t)(b[0] | (unsigned)b[1] << 8); }
static inline uint32_t vf_get32(const uint8_t *b) {
    return (uint32_t)b[0] | (uint32_t)b[1] << 8 | (uint32_t)b[2] << 16 | (uint32_t)b[3] << 24;
}
static inline uint64_t vf_get64(const uint8_t *b) { return (uint64_t)vf_get32(b) | (uint64_t)vf_get32(b + 4) << 32; }
static inline void vf_put16(uint8_t *b, uint16_t v) {
    b[0] = (uint8_t)v;
    b[1] = (uint8_t)(v >> 8);
}
static inline void vf_put32(uint8_t *b, uint32_t v) {
    b[0] = (uint8_t)v;
    b[1] = (uint8_t)(v >> 8);
    b[2] = (uint8_t)(v >> 16);
    b[3] = (uint8_t)(v >> 24);
}
static inline void vf_put64(uint8_t *b, uint64_t v) {
    vf_put32(b, (uint32_t)v);
    vf_put32(b + 4, (uint32_t)(v >> 32));
}

/* Two's-complement conversions and wrapping arithmetic (Rust release-build
 * semantics, without signed-overflow UB). */
static inline int64_t vf_i64(uint64_t u) {
    return u <= (uint64_t)INT64_MAX ? (int64_t)u : (int64_t)(u - (uint64_t)INT64_MAX - 1u) + INT64_MIN;
}
static inline int32_t vf_i32(uint32_t u) {
    return u <= (uint32_t)INT32_MAX ? (int32_t)u : (int32_t)(u - (uint32_t)INT32_MAX - 1u) + INT32_MIN;
}
static inline int64_t vf_wadd(int64_t a, int64_t b) { return vf_i64((uint64_t)a + (uint64_t)b); }
static inline int64_t vf_wsub(int64_t a, int64_t b) { return vf_i64((uint64_t)a - (uint64_t)b); }
static inline int64_t vf_wmul(int64_t a, int64_t b) { return vf_i64((uint64_t)a * (uint64_t)b); }
static inline int64_t vf_sat_sub(int64_t a, int64_t b) { /* b >= 0 */
    return a < INT64_MIN + b ? INT64_MIN : a - b;
}
/* (a * b) / c in 128-bit arithmetic, truncated toward zero, then wrapped to
 * 64 bits (Rust: `(a as i128 * b as i128 / c as i128) as i64`). c != 0. */
int64_t vf_muldiv(int64_t a, int64_t b, int64_t c);

static inline uint64_t vf_align_up(uint64_t x, uint64_t a) { return (x + a - 1) & ~(a - 1); }
static inline uint64_t vf_record_size(uint32_t len) { return vf_align_up((uint64_t)VF_REC_HDR + len, VF_REC_ALIGN); }
static inline uint32_t vf_summary_off(uint32_t seg_size) { return seg_size - VF_BLOCK; }

uint32_t vf_crc32c(const void *data, size_t len);

typedef struct {
    uint8_t *p;
    size_t len, cap;
} vf_buf;

int vf_buf_reserve(vf_buf *b, size_t extra);
int vf_buf_put(vf_buf *b, const void *d, size_t n);
int vf_buf_zeros(vf_buf *b, size_t n);
void vf_buf_drain(vf_buf *b, size_t n); /* drop the first n bytes */
void vf_buf_free(vf_buf *b);

/* Grow `p` (elements of `elsz`) so it holds `need`; returns the new pointer
 * or NULL (p is then unchanged and still owned by the caller). */
void *vf_grow(void *p, size_t *cap, size_t need, size_t elsz);

/* ------------------------------------------------------------------------
 * On-disk structures (vffs-format)
 * ---------------------------------------------------------------------- */

typedef struct {
    uint16_t log_id;
    uint32_t first_seg, nsegs;
    char name[VF_LOG_NAME_LEN + 1];
} vf_logdesc;

typedef struct {
    uint8_t vol_uuid[16];
    uint32_t pad_unit, seg_size;
    uint64_t dev_bytes, created_ns;
    uint32_t compat;
    uint16_t nlogs;
    vf_logdesc logs[VF_MAX_LOGS];
} vf_sb;

static inline uint64_t vf_sb_total_segs(const vf_sb *s) { return s->dev_bytes / s->seg_size; }
static inline uint64_t vf_sb_sb1_seg(const vf_sb *s) { return vf_sb_total_segs(s) - 1; }
int vf_sb_validate(const vf_sb *s);
int vf_sb_encode(const vf_sb *s, uint8_t b[VF_BLOCK]);
int vf_sb_decode(const uint8_t *b, size_t len, vf_sb *s);

/* A pointer to a record; seg_seq == 0 means none. */
typedef struct {
    uint32_t seg_idx, offset;
    uint64_t seg_seq;
    int64_t pts;
} vf_ptr;

typedef struct {
    vf_ptr last_kf, last_rap;
} vf_sptrs;

typedef struct {
    uint16_t log_id;
    uint32_t flags;
    uint8_t vol_uuid[16];
    uint64_t seg_seq;
    uint32_t seg_idx;
    int64_t t_first;
    uint32_t epoch;
    uint16_t dir_every;
    uint32_t crc; /* set by decode, ignored by encode */
    uint16_t nstreams;
    vf_sptrs streams[VF_MAX_STREAMS];
} vf_seghdr;

int vf_seghdr_encode(const vf_seghdr *h, uint8_t b[VF_BLOCK]);
int vf_seghdr_decode(const uint8_t *b, size_t len, vf_seghdr *h);

typedef struct {
    uint64_t seg_seq;
    uint32_t rec_idx, len, prev_len;
    uint8_t stream_id, ftype;
    uint16_t flags;
    int64_t pts, dts;
    uint32_t prev_crc;
    int64_t t_key;
    uint32_t payload_crc, total_len;
} vf_rechdr;

static inline int vf_rec_is_fragment(const vf_rechdr *h) { return (h->flags & VF_FRAG_MASK) != 0; }
static inline int vf_rec_is_start(const vf_rechdr *h) { return (h->flags & (VF_FRAG_MID | VF_FRAG_LAST)) == 0; }
int vf_rec_encode(const vf_rechdr *h, uint8_t out[VF_REC_HDR]);
int vf_rec_decode(const uint8_t *b, vf_rechdr *h);
int vf_rec_verify_payload(const vf_rechdr *h, const uint8_t *p, size_t n);
/* Append header + payload + alignment padding to `out`; sets len,
 * payload_crc and (non-fragments) total_len. */
int vf_encode_record(vf_rechdr *h, const uint8_t *payload, size_t n, vf_buf *out, uint64_t *size, uint32_t *crc);
int vf_encode_pad(uint64_t seq, uint32_t rec_idx, uint32_t prev_len, uint32_t prev_crc, int64_t t_key, uint64_t size,
                  vf_buf *out, uint32_t *crc);

typedef struct {
    uint8_t kind;
    uint8_t codec[4];
    uint32_t timebase_num, timebase_den, width, height, sample_rate;
    uint16_t channels;
    uint32_t extra_len;
    uint8_t extra[VF_MAX_EXTRA];
} vf_sinfo;

int vf_sinfo_encode(const vf_sinfo *s, uint8_t *out, size_t *len); /* out: VF_MAX_INFO bytes */
int vf_sinfo_decode(const uint8_t *b, size_t len, vf_sinfo *s);
int vf_sinfo_eq(const vf_sinfo *a, const vf_sinfo *b);

typedef struct {
    uint32_t offset;
    uint8_t stream_id, ftype;
    int64_t pts, t_key;
} vf_rapent;

typedef struct {
    uint64_t seg_seq;
    uint32_t hdr_crc;
    int64_t t_last;
    uint32_t nrecs;
    uint16_t flags;
    uint32_t epoch_last;
    uint16_t nraps;
    vf_rapent raps[VF_MAX_RAPS];
} vf_summary;

/* `total_raps` > VF_MAX_RAPS sets the TRUNCATED flag; s->nraps entries are written. */
int vf_summary_encode(const vf_summary *s, size_t total_raps, uint8_t b[VF_BLOCK]);
int vf_summary_decode(const uint8_t *b, size_t len, vf_summary *s);

typedef struct {
    uint32_t seg_idx;
    uint64_t seg_seq;
    uint32_t epoch;
    int64_t t_first, t_last;
    uint32_t epoch_last;
    uint16_t sum_flags;
    uint32_t hdr_crc;
} vf_dirent;

static inline size_t vf_dir_payload_len(size_t n) { return 8 + n * VF_DIR_ENTRY; }
int vf_encode_dir(const vf_dirent *e, size_t n, vf_buf *out);
int vf_decode_dir(const uint8_t *b, size_t len, vf_dirent *out, size_t *n); /* out: VF_MAX_DIR */

/* ------------------------------------------------------------------------
 * Block devices (dev.rs)
 * ---------------------------------------------------------------------- */

typedef struct vf_dev vf_dev;
typedef struct {
    /* 0, or VFFS_EIO / VFFS_EREADONLY (write-protected) / VFFS_EINVAL. */
    int (*read)(vf_dev *d, void *buf, size_t len, uint64_t off);
    int (*write)(vf_dev *d, const void *buf, size_t len, uint64_t off);
    int (*flush)(vf_dev *d);
    int (*discard)(vf_dev *d, uint64_t off, uint64_t len); /* may be NULL */
    void (*close)(vf_dev *d);
} vf_dev_ops;

struct vf_dev {
    const vf_dev_ops *ops;
    uint64_t size;
};

int vf_filedev_open(const char *path, int writable, vf_dev **out);
static inline void vf_dev_close(vf_dev *d) {
    if (d) d->ops->close(d);
}

/* ------------------------------------------------------------------------
 * Volume (volume.rs, recover.rs)
 * ---------------------------------------------------------------------- */

typedef struct {
    uint32_t seg_size, pad_unit;
    uint16_t nlogs;
    char names[VF_MAX_LOGS][VF_LOG_NAME_LEN + 1];
    uint32_t weights[VF_MAX_LOGS];
    int discard;
    uint8_t vol_uuid[16];
    uint64_t created_ns;
} vf_mkfs_opts;

void vf_mkfs_defaults(vf_mkfs_opts *o, const uint8_t uuid[16], uint64_t created_ns);
int vf_plan(uint64_t dev_bytes, const vf_mkfs_opts *o, vf_sb *sb);
int vf_mkfs(vf_dev *d, const vf_mkfs_opts *o, vf_sb *sb);

typedef struct {
    vf_dev *dev;
    vf_sb sb;
    int backup; /* superblock came from SB1 */
} vf_vol;

int vf_vol_open(vf_dev *d, vf_vol *v);
int vf_seg_offset(const vf_vol *v, uint16_t log, uint32_t idx, uint64_t *off);

enum { VF_PROBE_NONE = 0, VF_PROBE_CUR = 1, VF_PROBE_ERR = 2 };
/* VF_PROBE_*, or < 0 on a geometry error. */
int vf_probe(const vf_vol *v, uint16_t log, uint32_t idx, vf_seghdr *h);
int vf_read_segment(const vf_vol *v, uint16_t log, uint32_t idx, uint8_t *buf);
/* 1 if the header is current with `seq` (then *has_ents says whether the
 * directory record was valid), 0 if not, < 0 on a geometry error. */
int vf_read_dir(const vf_vol *v, uint16_t log, uint32_t idx, uint64_t seq, size_t max_entries, vf_seghdr *h,
                vf_dirent *ents, size_t *nents, int *has_ents);
/* 1 if a summary for (seq, hdr_crc) was found, 0 if not, < 0 on error. */
int vf_read_summary(const vf_vol *v, uint16_t log, uint32_t idx, uint64_t seq, uint32_t hdr_crc, vf_summary *s);

enum {
    VF_STOP_FULL,
    VF_STOP_BAD_HEADER,
    VF_STOP_SEQ,
    VF_STOP_IDX,
    VF_STOP_OVERFLOW,
    VF_STOP_BAD_PAYLOAD,
    VF_STOP_CHAIN
};

typedef struct {
    uint32_t offset;
    vf_rechdr hdr;
    uint32_t hdr_crc;
} vf_scanrec;

typedef struct {
    vf_scanrec *recs;
    size_t n, cap;
    uint32_t end;
    int stop;
} vf_scan;

int vf_scan_segment(const uint8_t *seg, uint32_t seg_size, uint64_t seq, vf_scan *out);
void vf_scan_free(vf_scan *s);

/* 1 found, 0 the log was never written, < 0 error. */
int vf_find_head(const vf_vol *v, uint16_t log, uint32_t *idx, vf_seghdr *h);

/* ------------------------------------------------------------------------
 * Writer (writer.rs)
 * ---------------------------------------------------------------------- */

typedef struct {
    size_t chunk;
    uint16_t dir_every;
} vf_wcfg;

#define VF_DEFAULT_DIR_EVERY 128u
void vf_wcfg_default(vf_wcfg *c);

typedef struct {
    uint64_t payload_bytes, device_bytes, pad_bytes, frames, commits, segments_closed, abandoned_segments,
        barrier_flushes, dropped_bytes;
} vf_wstats;

typedef struct {
    uint32_t seg_idx;
    uint64_t seg_seq;
    uint32_t offset, nsegs;
} vf_recref;

typedef struct {
    int has_open;
    uint32_t open_idx;
    uint64_t open_seq;
    uint32_t offset, next_idx;
    uint64_t next_seq;
    uint32_t epoch;
} vf_logpos;

typedef struct vf_recorder vf_recorder;

/* Takes ownership of nothing: `vol` must outlive the recorder. */
int vf_recorder_open(vf_vol *vol, const vf_wcfg *cfg, vf_recorder **out);
int vf_recorder_set_stream(vf_recorder *r, uint16_t log, uint8_t id, const vf_sinfo *si);
int vf_recorder_append(vf_recorder *r, uint16_t log, uint8_t stream_id, uint8_t ftype, int64_t pts, int64_t dts,
                       int64_t wall_ns, const uint8_t *data, size_t len, vf_recref *ref);
int vf_recorder_commit(vf_recorder *r);
/* Commit, flush once more, free. The recorder is freed even on failure. */
int vf_recorder_close(vf_recorder *r);
void vf_recorder_free(vf_recorder *r); /* drop without committing */
void vf_recorder_total_stats(const vf_recorder *r, vf_wstats *s);
int vf_recorder_position(const vf_recorder *r, uint16_t log, vf_logpos *p);
int vf_recorder_read_only(const vf_recorder *r);

/* ------------------------------------------------------------------------
 * Reading (reader.rs, index.rs)
 * ---------------------------------------------------------------------- */

/* Position of a record's first fragment; orders by (seg_seq, offset, seg_idx). */
typedef struct {
    uint64_t seg_seq;
    uint32_t offset, seg_idx;
} vf_pos;

int vf_pos_cmp(vf_pos a, vf_pos b);

/* What the index uses of a segment header. */
typedef struct {
    uint32_t idx;
    uint64_t seq;
    uint32_t epoch;
    int64_t t_first;
    uint32_t crc;
} vf_seginfo;

void vf_seginfo_of(vf_seginfo *s, uint32_t idx, const vf_seghdr *h);
/* Live segments in write order; *out is malloc'd (free it). */
int vf_live_segments(const vf_vol *v, uint16_t log, vf_seginfo **out, size_t *n);

/* A loaded, scanned segment (refcounted; shared through the cache). */
typedef struct {
    int refs;
    uint16_t log;
    uint32_t idx;
    uint64_t seq;
    uint8_t *data;
    vf_scan scan;
    uint32_t *epochs;
} vf_lseg;

void vf_lseg_unref(vf_lseg *s);
static inline const uint8_t *vf_lseg_payload(const vf_lseg *s, size_t i) {
    return s->data + s->scan.recs[i].offset + VF_REC_HDR;
}

typedef struct vf_cache vf_cache;
vf_cache *vf_cache_new(size_t cap);
void vf_cache_free(vf_cache *c);
void vf_cache_evict(vf_cache *c, uint16_t log, uint32_t idx, uint64_t seq);
/* 1 loaded (*out holds a reference), 0 hole (unreadable or reclaimed), < 0 error. */
int vf_load_segment(const vf_vol *v, uint16_t log, uint32_t idx, uint64_t seq, vf_lseg **out);
int vf_load_cached(const vf_vol *v, vf_cache *c, uint16_t log, uint32_t idx, uint64_t seq, vf_lseg **out);

typedef struct {
    uint8_t stream_id, ftype;
    int64_t pts, dts, t_key;
    uint32_t epoch;
    int clock_discont;
    uint64_t seg_seq;
    uint32_t seg_idx, offset;
    vf_buf data;
} vf_frame;

static inline vf_pos vf_frame_pos(const vf_frame *f) {
    vf_pos p;
    p.seg_seq = f->seg_seq;
    p.offset = f->offset;
    p.seg_idx = f->seg_idx;
    return p;
}
void vf_frame_free(vf_frame *f);

typedef struct {
    uint32_t idx;
    uint64_t seq;
} vf_segref;

typedef struct {
    const vf_vol *vol;
    uint16_t log;
    vf_segref *segs;
    size_t nsegs, next_seg;
    vf_lseg *cur;
    vf_cache *cache;
    size_t rec;
    int first_data;
    int has_pending;
    vf_frame pending;
    uint32_t pending_total;
    uint64_t pending_seq;
    uint32_t start_offset;
    uint32_t holes;
} vf_fiter;

/* Takes ownership of `segs` (malloc'd, may be NULL when n == 0). */
void vf_fiter_init(vf_fiter *it, const vf_vol *v, uint16_t log, vf_segref *segs, size_t n, uint32_t start_offset,
                   vf_cache *cache);
/* 1 = *out holds a frame, 0 = end, < 0 = error. */
int vf_fiter_next(vf_fiter *it, vf_frame *out);
void vf_fiter_free(vf_fiter *it);

typedef struct {
    uint32_t idx;
    uint64_t seq;
    uint32_t epoch, epoch_last;
    int64_t t_first, t_last;
    int has_summary, summary_usable;
    uint32_t hdr_crc;
} vf_segentry;

typedef struct {
    uint32_t epoch;
    size_t first, last;
    int64_t t_start, t_end;
} vf_span;

static inline int vf_span_covers(const vf_span *s, int64_t t) { return t >= s->t_start && t <= s->t_end; }

typedef struct {
    uint32_t epoch;
    int64_t a, b;
} vf_trange;

typedef struct {
    vf_trange *r;
    size_t n;
} vf_tranges;

typedef struct {
    uint16_t log;
    vf_segentry *e;
    vf_tranges *ranges; /* one per entry */
    size_t n, cap;
    vf_span *spans;
    size_t nspans, capspans;
} vf_index;

int vf_index_build(const vf_vol *v, uint16_t log, vf_index *ix);
int vf_index_build_by_probing(const vf_vol *v, uint16_t log, vf_index *ix);
void vf_index_free(vf_index *ix);

typedef struct {
    vf_pos pos;
    uint8_t stream_id, ftype;
    int64_t pts, t_key;
    uint32_t epoch;
} vf_rap;

typedef struct {
    const vf_vol *vol;
    vf_index ix;
    vf_cache *cache; /* shared, not owned */
} vf_lreader;

int vf_lreader_open(const vf_vol *v, uint16_t log, vf_cache *cache, vf_lreader **out);
void vf_lreader_free(vf_lreader *r);
/* 1 if the index changed, 0 if not, < 0 on error. */
int vf_lreader_refresh(vf_lreader *r);

enum { VF_FORWARD, VF_BACKWARD };

typedef struct {
    const vf_lreader *r;
    uint8_t stream;
    int dir;
    ptrdiff_t next;
    vf_rap *buf;
    size_t nbuf, cap;
    int has_from, incl;
    vf_pos from;
} vf_rapiter;

void vf_raps(const vf_lreader *r, uint8_t stream, vf_pos from, int dir, int inclusive, vf_rapiter *it);
int vf_rapiter_next(vf_rapiter *it, vf_rap *out);
void vf_rapiter_free(vf_rapiter *it);
/* RAPs whose first fragment is in entry i; *out malloc'd. */
int vf_seg_raps(const vf_lreader *r, size_t i, vf_rap **out, size_t *n);
int vf_key_for(const vf_lreader *r, const vf_rap *rap, vf_rap *key);

int vf_frames_from(const vf_lreader *r, vf_pos pos, vf_fiter *it);
int vf_frames_at_time(const vf_lreader *r, const vf_span *span, int64_t t, vf_fiter *it);
int vf_frame_at(const vf_lreader *r, vf_pos pos, vf_frame *out);

typedef struct {
    uint8_t id;
    vf_sinfo info;
} vf_idinfo;
/* Stream configs in effect at pos, sorted by id; out: VF_MAX_STREAMS entries. */
int vf_streams_at(const vf_lreader *r, vf_pos pos, vf_idinfo *out, size_t *n);
int vf_stream_info(const vf_lreader *r, vf_pos pos, uint8_t stream, vf_sinfo *out);
int vf_latest_streams(const vf_lreader *r, vf_idinfo *out, size_t *n);

/* Decode order from a RAP: KEY, then (for SEEK_P) the SEEK_P and every later frame of the stream. */
typedef struct {
    int has_first;
    vf_frame first;
    vf_fiter rest;
    int has_peek;
    vf_frame peek;
    uint8_t stream;
} vf_decode;

/* 1 = ready, 0 = not decodable (reclaimed), < 0 error. */
int vf_decode_from(const vf_lreader *r, const vf_rap *rap, vf_decode *d);
int vf_decode_next(vf_decode *d, vf_frame *out);
void vf_decode_free(vf_decode *d);

/* ------------------------------------------------------------------------
 * fMP4 and clips (vffs-media mp4.rs, vffs-view clip.rs)
 * ---------------------------------------------------------------------- */

typedef struct {
    uint32_t duration, size;
    int sync;
    int32_t cts_offset;
} vf_sample;

enum { VF_CODEC_H264 = 1, VF_CODEC_H265 = 2 };

typedef struct {
    uint32_t id, timescale;
    int is_video;
    int codec;
    uint32_t width, height;
    uint32_t sample_rate;
    uint16_t channels;
    const uint8_t *config;
    size_t config_len;
} vf_track;

typedef struct {
    uint32_t track_id;
    uint64_t base_dts;
    const vf_sample *samples;
    size_t n;
} vf_trun;

typedef struct {
    uint32_t size, duration;
    int sap;
} vf_sidxref;

int vf_mp4_init_segment(vf_buf *w, const vf_track *t, size_t nt, int has_dur, uint64_t duration_ms);
int vf_mp4_sidx(vf_buf *w, uint32_t track_id, uint32_t timescale, uint64_t earliest, const vf_sidxref *r, size_t n);
int vf_mp4_fragment_header(vf_buf *w, uint32_t seq, const vf_trun *runs, size_t nruns);
uint64_t vf_trun_data_len(const vf_trun *r);

/* Per-log readers sharing one segment cache (vffs-view Logs). */
typedef struct {
    const vf_vol *vol;
    vf_lreader *rd[VF_MAX_LOGS];
    vf_cache *cache;
} vf_logs;

int vf_logs_init(vf_logs *l, const vf_vol *v, size_t cache_segs);
void vf_logs_free(vf_logs *l);
int vf_logs_get(vf_logs *l, uint16_t log, vf_lreader **out);
int vf_logs_refresh(vf_logs *l);
/* 1 found (*log, *stream), 0 none, < 0 error. */
int vf_logs_find_audio(vf_logs *l, uint16_t first, uint16_t *log, uint8_t *stream);

typedef struct {
    uint16_t log;
    uint8_t stream;
    uint32_t epoch;
    int64_t t_from, t_to;
    int has_audio;
    uint16_t audio_log;
    uint8_t audio_stream;
} vf_clipspec;

typedef struct {
    uint32_t epoch;
    int64_t t_start, t_last;
    size_t video_frames, audio_frames, audio_dropped, fragments;
    uint64_t duration_ms;
    int open_ended;
} vf_clipinfo;

typedef struct vf_clip vf_clip;
int vf_clip_build(vf_logs *l, const vf_clipspec *s, vf_clip **out);
uint64_t vf_clip_size(const vf_clip *c);
const vf_clipinfo *vf_clip_info(const vf_clip *c);
/* Bytes read (short only at EOF), or < 0 (VFFS_EGONE once data was reclaimed). */
int64_t vf_clip_read(const vf_clip *c, vf_logs *l, uint64_t off, uint8_t *buf, size_t len);
void vf_clip_free(vf_clip *c);

/* Audio placement (clip.rs place_audio), exposed for tests. */
typedef struct {
    size_t frag;
    uint64_t base;
    size_t *frames;
    uint32_t *durations;
    size_t n;
} vf_placed;

int vf_place_audio(const int64_t (*anchors)[2], const int64_t *ends, size_t nfrag, const int64_t *t_audio,
                   size_t naudio, int64_t tb, int64_t d, vf_placed **out, size_t *nout, size_t *dropped);
void vf_placed_free(vf_placed *p, size_t n);

#endif /* VFFS_INT_H */
