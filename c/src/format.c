/* On-disk format (DESIGN.md §2-§3, §7.5): fixed-layout little-endian
 * structures sealed with CRC32C. Pure data, no I/O; decoders accept any
 * input. Port of crates/vffs-format. SPDX-License-Identifier: MIT OR Apache-2.0 */

#include "vffs_int.h"

static void seal(uint8_t *b) { vf_put32(b + 4, vf_crc32c(b + 8, VF_BLOCK - 8)); }

static int check_block(const uint8_t *b, size_t len, uint32_t magic) {
    if (len < VF_BLOCK) return vf_fmt_fail("buffer too short");
    if (vf_get32(b) != magic) return vf_fmt_fail("bad magic");
    if (vf_get32(b + 4) != vf_crc32c(b + 8, VF_BLOCK - 8)) return vf_fmt_fail("bad CRC");
    return 0;
}

static int is_pow2(uint32_t x) { return x && !(x & (x - 1)); }

/* Strict UTF-8 (as Rust's str::from_utf8). */
static int utf8_ok(const uint8_t *s, size_t n) {
    size_t i = 0;
    while (i < n) {
        uint8_t c = s[i];
        size_t k, need;
        uint32_t cp, min;
        if (c < 0x80) {
            i++;
            continue;
        }
        if (c >= 0xc2 && c <= 0xdf) {
            need = 1;
            cp = c & 0x1f;
            min = 0x80;
        } else if (c >= 0xe0 && c <= 0xef) {
            need = 2;
            cp = c & 0x0f;
            min = 0x800;
        } else if (c >= 0xf0 && c <= 0xf4) {
            need = 3;
            cp = c & 0x07;
            min = 0x10000;
        } else {
            return 0;
        }
        if (n - i - 1 < need) return 0;
        for (k = 1; k <= need; k++) {
            if ((s[i + k] & 0xc0) != 0x80) return 0;
            cp = cp << 6 | (s[i + k] & 0x3f);
        }
        if (cp < min || cp > 0x10ffff || (cp >= 0xd800 && cp <= 0xdfff)) return 0;
        i += need + 1;
    }
    return 1;
}

/* ------------------------------------------------------------------------
 * Superblock (§2)
 * ---------------------------------------------------------------------- */

int vf_sb_validate(const vf_sb *s) {
    uint64_t total, next_free = 1; /* segment 0 is SB0 */
    uint16_t i;
    if (!is_pow2(s->seg_size) || s->seg_size < VF_MIN_SEG || s->seg_size > VF_MAX_SEG) return vf_fmt_fail("seg_size");
    if (!is_pow2(s->pad_unit) || s->pad_unit < VF_SECTOR || s->pad_unit > VF_BLOCK) return vf_fmt_fail("pad_unit");
    if (s->nlogs == 0 || s->nlogs > VF_MAX_LOGS) return vf_fmt_fail("nlogs");
    total = vf_sb_total_segs(s);
    if (total < 4) return vf_fmt_fail("device too small");
    for (i = 0; i < s->nlogs; i++) {
        const vf_logdesc *l = &s->logs[i];
        if (l->log_id != i) return vf_fmt_fail("log_id");
        if (l->nsegs < 2) return vf_fmt_fail("log nsegs");
        if ((uint64_t)l->first_seg < next_free) return vf_fmt_fail("log overlap");
        next_free = (uint64_t)l->first_seg + l->nsegs;
        if (strlen(l->name) > VF_LOG_NAME_LEN) return vf_fmt_fail("log name");
    }
    if (next_free > vf_sb_sb1_seg(s)) return vf_fmt_fail("logs overlap SB1");
    return 0;
}

int vf_sb_encode(const vf_sb *s, uint8_t b[VF_BLOCK]) {
    int rc = vf_sb_validate(s);
    uint16_t i;
    if (rc) return rc;
    memset(b, 0, VF_BLOCK);
    vf_put32(b, VF_MAGIC_SB);
    vf_put16(b + 8, VF_VERSION);
    vf_put16(b + 10, s->nlogs);
    memcpy(b + 16, s->vol_uuid, 16);
    vf_put32(b + 32, VF_SECTOR);
    vf_put32(b + 36, s->pad_unit);
    vf_put32(b + 40, s->seg_size);
    vf_put32(b + 44, s->compat);
    vf_put64(b + 48, s->dev_bytes);
    vf_put64(b + 56, s->created_ns);
    for (i = 0; i < s->nlogs; i++) {
        uint8_t *r = b + 64 + 64 * i;
        vf_put16(r, s->logs[i].log_id);
        vf_put32(r + 4, s->logs[i].first_seg);
        vf_put32(r + 8, s->logs[i].nsegs);
        memcpy(r + 16, s->logs[i].name, strlen(s->logs[i].name));
    }
    seal(b);
    return 0;
}

int vf_sb_decode(const uint8_t *b, size_t len, vf_sb *s) {
    int rc = check_block(b, len, VF_MAGIC_SB);
    uint16_t nlogs, i;
    if (rc) return rc;
    if (vf_get16(b + 8) != VF_VERSION) return vf_fmt_fail("unsupported version");
    if (vf_get32(b + 12) != 0) return vf_fmt_fail("unsupported incompatible features");
    if (vf_get32(b + 32) != VF_SECTOR) return vf_fmt_fail("sector_size");
    nlogs = vf_get16(b + 10);
    if (nlogs == 0 || nlogs > VF_MAX_LOGS) return vf_fmt_fail("nlogs");
    memset(s, 0, sizeof *s);
    for (i = 0; i < nlogs; i++) {
        const uint8_t *r = b + 64 + 64 * i;
        size_t end = 0;
        while (end < VF_LOG_NAME_LEN && r[16 + end]) end++;
        if (!utf8_ok(r + 16, end)) return vf_fmt_fail("log name");
        s->logs[i].log_id = vf_get16(r);
        s->logs[i].first_seg = vf_get32(r + 4);
        s->logs[i].nsegs = vf_get32(r + 8);
        memcpy(s->logs[i].name, r + 16, end);
        s->logs[i].name[end] = 0;
    }
    s->nlogs = nlogs;
    memcpy(s->vol_uuid, b + 16, 16);
    s->pad_unit = vf_get32(b + 36);
    s->seg_size = vf_get32(b + 40);
    s->compat = vf_get32(b + 44);
    s->dev_bytes = vf_get64(b + 48);
    s->created_ns = vf_get64(b + 56);
    return vf_sb_validate(s);
}

/* ------------------------------------------------------------------------
 * Segment header (§3.1)
 * ---------------------------------------------------------------------- */

static void put_ptr(uint8_t *b, const vf_ptr *p) {
    if (p->seg_seq == 0) return; /* none: zeros */
    vf_put32(b, p->seg_idx);
    vf_put32(b + 4, p->offset);
    vf_put64(b + 8, p->seg_seq);
    vf_put64(b + 16, (uint64_t)p->pts);
}

static void get_ptr(const uint8_t *b, vf_ptr *p) {
    p->seg_seq = vf_get64(b + 8);
    if (p->seg_seq == 0) {
        p->seg_idx = p->offset = 0;
        p->pts = 0;
        return;
    }
    p->seg_idx = vf_get32(b);
    p->offset = vf_get32(b + 4);
    p->pts = vf_i64(vf_get64(b + 16));
}

int vf_seghdr_encode(const vf_seghdr *h, uint8_t b[VF_BLOCK]) {
    uint16_t i;
    if (h->seg_seq == 0) return vf_fmt_fail("seg_seq");
    if (h->nstreams > VF_MAX_STREAMS) return vf_fmt_fail("nstreams");
    memset(b, 0, VF_BLOCK);
    vf_put32(b, VF_MAGIC_SEG);
    vf_put16(b + 8, VF_VERSION);
    vf_put16(b + 10, h->log_id);
    vf_put32(b + 12, h->flags);
    memcpy(b + 16, h->vol_uuid, 16);
    vf_put64(b + 32, h->seg_seq);
    vf_put32(b + 40, h->seg_idx);
    vf_put16(b + 44, h->nstreams);
    vf_put16(b + 46, h->dir_every);
    vf_put64(b + 48, (uint64_t)h->t_first);
    vf_put32(b + 56, h->epoch);
    for (i = 0; i < h->nstreams; i++) {
        put_ptr(b + 64 + 48 * i, &h->streams[i].last_kf);
        put_ptr(b + 64 + 48 * i + 24, &h->streams[i].last_rap);
    }
    seal(b);
    return 0;
}

int vf_seghdr_decode(const uint8_t *b, size_t len, vf_seghdr *h) {
    int rc = check_block(b, len, VF_MAGIC_SEG);
    uint16_t n, i;
    if (rc) return rc;
    if (vf_get16(b + 8) != VF_VERSION) return vf_fmt_fail("unsupported version");
    n = vf_get16(b + 44);
    if (n > VF_MAX_STREAMS) return vf_fmt_fail("nstreams");
    if (vf_get64(b + 32) == 0) return vf_fmt_fail("seg_seq");
    h->log_id = vf_get16(b + 10);
    h->flags = vf_get32(b + 12);
    memcpy(h->vol_uuid, b + 16, 16);
    h->seg_seq = vf_get64(b + 32);
    h->seg_idx = vf_get32(b + 40);
    h->nstreams = n;
    h->dir_every = vf_get16(b + 46);
    h->t_first = vf_i64(vf_get64(b + 48));
    h->epoch = vf_get32(b + 56);
    h->crc = vf_get32(b + 4);
    for (i = 0; i < n; i++) {
        get_ptr(b + 64 + 48 * i, &h->streams[i].last_kf);
        get_ptr(b + 64 + 48 * i + 24, &h->streams[i].last_rap);
    }
    return 0;
}

/* ------------------------------------------------------------------------
 * Records (§3.2)
 * ---------------------------------------------------------------------- */

static int popcount16(unsigned v) {
    int n = 0;
    while (v) {
        n += v & 1;
        v >>= 1;
    }
    return n;
}

static int rec_check(const vf_rechdr *h) {
    unsigned frag = h->flags & VF_FRAG_MASK;
    if (h->seg_seq == 0) return vf_fmt_fail("seg_seq");
    if (h->flags & ~VF_RFLAGS_KNOWN) return vf_fmt_fail("flags");
    if (frag && popcount16(frag) != 1) return vf_fmt_fail("fragment flags");
    if (!frag && h->len != h->total_len) return vf_fmt_fail("len != total_len");
    if (h->len > h->total_len) return vf_fmt_fail("len > total_len");
    if (h->ftype == VF_PAD && (h->stream_id != VF_PAD_STREAM || frag)) return vf_fmt_fail("pad");
    if (h->ftype == VF_DIR && (h->stream_id != VF_PAD_STREAM || frag)) return vf_fmt_fail("dir");
    if (h->ftype != VF_PAD && h->ftype != VF_DIR && h->stream_id >= VF_MAX_STREAMS) return vf_fmt_fail("stream_id");
    return 0;
}

int vf_rec_encode(const vf_rechdr *h, uint8_t out[VF_REC_HDR]) {
    int rc = rec_check(h);
    int64_t delta;
    if (rc) return rc;
    if (h->ftype < VF_KEY || h->ftype > VF_DIR) return vf_fmt_fail("ftype");
    if ((h->dts < 0 && h->pts > INT64_MAX + h->dts) || (h->dts > 0 && h->pts < INT64_MIN + h->dts))
        return vf_fmt_fail("dts");
    delta = h->pts - h->dts;
    if (delta < INT32_MIN || delta > INT32_MAX) return vf_fmt_fail("pts - dts out of range");
    memset(out, 0, VF_REC_HDR);
    vf_put32(out, VF_MAGIC_REC);
    vf_put64(out + 8, h->seg_seq);
    vf_put32(out + 16, h->rec_idx);
    vf_put32(out + 20, h->len);
    vf_put32(out + 24, h->prev_len);
    out[28] = h->stream_id;
    out[29] = h->ftype;
    vf_put16(out + 30, h->flags);
    vf_put64(out + 32, (uint64_t)h->pts);
    vf_put32(out + 40, (uint32_t)(int32_t)delta);
    vf_put32(out + 44, h->prev_crc);
    vf_put64(out + 48, (uint64_t)h->t_key);
    vf_put32(out + 56, h->payload_crc);
    vf_put32(out + 60, h->total_len);
    vf_put32(out + 4, vf_crc32c(out + 8, VF_REC_HDR - 8));
    return 0;
}

int vf_rec_decode(const uint8_t *b, vf_rechdr *h) {
    int64_t delta;
    if (vf_get32(b) != VF_MAGIC_REC) return vf_fmt_fail("bad magic");
    if (vf_get32(b + 4) != vf_crc32c(b + 8, VF_REC_HDR - 8)) return vf_fmt_fail("bad CRC");
    h->seg_seq = vf_get64(b + 8);
    h->rec_idx = vf_get32(b + 16);
    h->len = vf_get32(b + 20);
    h->prev_len = vf_get32(b + 24);
    h->stream_id = b[28];
    h->ftype = b[29];
    h->flags = vf_get16(b + 30);
    h->pts = vf_i64(vf_get64(b + 32));
    delta = vf_i32(vf_get32(b + 40));
    h->prev_crc = vf_get32(b + 44);
    h->t_key = vf_i64(vf_get64(b + 48));
    h->payload_crc = vf_get32(b + 56);
    h->total_len = vf_get32(b + 60);
    if (h->ftype < VF_KEY || h->ftype > VF_DIR) return vf_fmt_fail("ftype");
    if ((delta > 0 && h->pts < INT64_MIN + delta) || (delta < 0 && h->pts > INT64_MAX + delta))
        return vf_fmt_fail("dts");
    h->dts = h->pts - delta;
    return rec_check(h);
}

int vf_rec_verify_payload(const vf_rechdr *h, const uint8_t *p, size_t n) {
    return h->ftype == VF_PAD || (n == h->len && vf_crc32c(p, n) == h->payload_crc);
}

int vf_encode_record(vf_rechdr *h, const uint8_t *payload, size_t n, vf_buf *out, uint64_t *size, uint32_t *crc) {
    uint8_t hb[VF_REC_HDR];
    uint64_t sz;
    int rc;
    if (n > UINT32_MAX) return vf_fmt_fail("len");
    h->len = (uint32_t)n;
    if (!(h->flags & VF_FRAG_MASK)) h->total_len = h->len;
    h->payload_crc = h->ftype == VF_PAD ? 0 : vf_crc32c(payload, n);
    if ((rc = vf_rec_encode(h, hb)) != 0) return rc;
    sz = vf_record_size(h->len);
    if ((rc = vf_buf_reserve(out, (size_t)sz)) != 0) return rc;
    memcpy(out->p + out->len, hb, VF_REC_HDR);
    if (n) memcpy(out->p + out->len + VF_REC_HDR, payload, n);
    memset(out->p + out->len + VF_REC_HDR + n, 0, (size_t)sz - VF_REC_HDR - n);
    out->len += (size_t)sz;
    *size = sz;
    *crc = vf_get32(hb + 4);
    return 0;
}

int vf_encode_pad(uint64_t seq, uint32_t rec_idx, uint32_t prev_len, uint32_t prev_crc, int64_t t_key, uint64_t size,
                  vf_buf *out, uint32_t *crc) {
    vf_rechdr h;
    uint8_t hb[VF_REC_HDR];
    int rc;
    if (size < VF_REC_HDR || size % VF_REC_ALIGN) return vf_fmt_fail("pad size");
    if (size - VF_REC_HDR > UINT32_MAX) return vf_fmt_fail("pad size");
    memset(&h, 0, sizeof h);
    h.seg_seq = seq;
    h.rec_idx = rec_idx;
    h.len = (uint32_t)(size - VF_REC_HDR);
    h.prev_len = prev_len;
    h.stream_id = VF_PAD_STREAM;
    h.ftype = VF_PAD;
    h.prev_crc = prev_crc;
    h.t_key = t_key;
    h.total_len = h.len;
    if ((rc = vf_rec_encode(&h, hb)) != 0) return rc;
    if ((rc = vf_buf_put(out, hb, VF_REC_HDR)) != 0) return rc;
    if ((rc = vf_buf_zeros(out, h.len)) != 0) return rc;
    *crc = vf_get32(hb + 4);
    return 0;
}

/* ------------------------------------------------------------------------
 * Stream info (INFO payload)
 * ---------------------------------------------------------------------- */

int vf_sinfo_encode(const vf_sinfo *s, uint8_t *out, size_t *len) {
    if (s->timebase_num == 0 || s->timebase_den == 0) return vf_fmt_fail("timebase");
    if (s->extra_len > VF_MAX_EXTRA) return vf_fmt_fail("extradata");
    memset(out, 0, VF_INFO_HDR);
    out[0] = 1;
    out[1] = s->kind;
    vf_put16(out + 2, s->channels);
    memcpy(out + 4, s->codec, 4);
    vf_put32(out + 8, s->timebase_num);
    vf_put32(out + 12, s->timebase_den);
    vf_put32(out + 16, s->width);
    vf_put32(out + 20, s->height);
    vf_put32(out + 24, s->sample_rate);
    vf_put32(out + 28, s->extra_len);
    memcpy(out + VF_INFO_HDR, s->extra, s->extra_len);
    *len = VF_INFO_HDR + s->extra_len;
    return 0;
}

int vf_sinfo_decode(const uint8_t *b, size_t len, vf_sinfo *s) {
    uint32_t n;
    if (len < VF_INFO_HDR) return vf_fmt_fail("buffer too short");
    if (b[0] != 1) return vf_fmt_fail("unsupported version");
    n = vf_get32(b + 28);
    if (len - VF_INFO_HDR != n) return vf_fmt_fail("extradata_len");
    if (vf_get32(b + 8) == 0 || vf_get32(b + 12) == 0) return vf_fmt_fail("timebase");
    if (b[1] < 1 || b[1] > 3) return vf_fmt_fail("stream kind");
    if (n > VF_MAX_EXTRA) return vf_fmt_fail("extradata too large");
    s->kind = b[1];
    s->channels = vf_get16(b + 2);
    memcpy(s->codec, b + 4, 4);
    s->timebase_num = vf_get32(b + 8);
    s->timebase_den = vf_get32(b + 12);
    s->width = vf_get32(b + 16);
    s->height = vf_get32(b + 20);
    s->sample_rate = vf_get32(b + 24);
    s->extra_len = n;
    memcpy(s->extra, b + VF_INFO_HDR, n);
    return 0;
}

int vf_sinfo_eq(const vf_sinfo *a, const vf_sinfo *b) {
    return a->kind == b->kind && !memcmp(a->codec, b->codec, 4) && a->timebase_num == b->timebase_num &&
           a->timebase_den == b->timebase_den && a->width == b->width && a->height == b->height &&
           a->sample_rate == b->sample_rate && a->channels == b->channels && a->extra_len == b->extra_len &&
           !memcmp(a->extra, b->extra, a->extra_len);
}

/* ------------------------------------------------------------------------
 * Segment summary (§3.3)
 * ---------------------------------------------------------------------- */

int vf_summary_encode(const vf_summary *s, size_t total_raps, uint8_t b[VF_BLOCK]) {
    uint16_t flags = s->flags, i;
    if (s->seg_seq == 0) return vf_fmt_fail("seg_seq");
    if (total_raps > VF_MAX_RAPS) flags |= VF_SUM_TRUNCATED;
    memset(b, 0, VF_BLOCK);
    vf_put32(b, VF_MAGIC_SUM);
    vf_put64(b + 8, s->seg_seq);
    vf_put64(b + 16, (uint64_t)s->t_last);
    vf_put32(b + 24, s->nrecs);
    vf_put16(b + 28, s->nraps);
    vf_put16(b + 30, flags);
    vf_put32(b + 32, s->epoch_last);
    vf_put32(b + 36, s->hdr_crc);
    for (i = 0; i < s->nraps; i++) {
        uint8_t *r = b + VF_SUM_HDR + VF_RAP_SIZE * i;
        vf_put32(r, s->raps[i].offset);
        r[4] = s->raps[i].stream_id;
        r[5] = s->raps[i].ftype;
        vf_put64(r + 8, (uint64_t)s->raps[i].pts);
        vf_put64(r + 16, (uint64_t)s->raps[i].t_key);
    }
    seal(b);
    return 0;
}

int vf_summary_decode(const uint8_t *b, size_t len, vf_summary *s) {
    int rc = check_block(b, len, VF_MAGIC_SUM);
    uint16_t n, i;
    if (rc) return rc;
    n = vf_get16(b + 28);
    if (n > VF_MAX_RAPS) return vf_fmt_fail("nraps");
    for (i = 0; i < n; i++) {
        const uint8_t *r = b + VF_SUM_HDR + VF_RAP_SIZE * i;
        if (r[5] < VF_KEY || r[5] > VF_DIR) return vf_fmt_fail("ftype");
        if (!VF_IS_RAP(r[5])) return vf_fmt_fail("rap ftype");
        s->raps[i].offset = vf_get32(r);
        s->raps[i].stream_id = r[4];
        s->raps[i].ftype = r[5];
        s->raps[i].pts = vf_i64(vf_get64(r + 8));
        s->raps[i].t_key = vf_i64(vf_get64(r + 16));
    }
    if (vf_get64(b + 8) == 0) return vf_fmt_fail("seg_seq");
    s->nraps = n;
    s->seg_seq = vf_get64(b + 8);
    s->hdr_crc = vf_get32(b + 36);
    s->t_last = vf_i64(vf_get64(b + 16));
    s->nrecs = vf_get32(b + 24);
    s->flags = vf_get16(b + 30);
    s->epoch_last = vf_get32(b + 32);
    return 0;
}

/* ------------------------------------------------------------------------
 * Directory (§7.5)
 * ---------------------------------------------------------------------- */

int vf_encode_dir(const vf_dirent *e, size_t n, vf_buf *out) {
    size_t i;
    int rc;
    uint8_t *p;
    if (n > VF_MAX_DIR) return vf_fmt_fail("dir entries");
    if ((rc = vf_buf_reserve(out, vf_dir_payload_len(n))) != 0) return rc;
    p = out->p + out->len;
    memset(p, 0, vf_dir_payload_len(n));
    vf_put32(p, (uint32_t)n);
    for (i = 0; i < n; i++) {
        uint8_t *r = p + 8 + VF_DIR_ENTRY * i;
        vf_put32(r, e[i].seg_idx);
        vf_put32(r + 4, e[i].epoch);
        vf_put64(r + 8, e[i].seg_seq);
        vf_put64(r + 16, (uint64_t)e[i].t_first);
        vf_put64(r + 24, (uint64_t)e[i].t_last);
        vf_put32(r + 32, e[i].epoch_last);
        vf_put16(r + 36, e[i].sum_flags);
        vf_put32(r + 40, e[i].hdr_crc);
    }
    out->len += vf_dir_payload_len(n);
    return 0;
}

int vf_decode_dir(const uint8_t *b, size_t len, vf_dirent *out, size_t *nout) {
    uint32_t n, i;
    if (len < 8) return vf_fmt_fail("buffer too short");
    n = vf_get32(b);
    if (n > VF_MAX_DIR || len - 8 != (size_t)n * VF_DIR_ENTRY) return vf_fmt_fail("dir count");
    for (i = 0; i < n; i++) {
        const uint8_t *r = b + 8 + VF_DIR_ENTRY * i;
        vf_dirent *e = &out[i];
        e->seg_idx = vf_get32(r);
        e->epoch = vf_get32(r + 4);
        e->seg_seq = vf_get64(r + 8);
        e->t_first = vf_i64(vf_get64(r + 16));
        e->t_last = vf_i64(vf_get64(r + 24));
        e->epoch_last = vf_get32(r + 32);
        e->sum_flags = vf_get16(r + 36);
        e->hdr_crc = vf_get32(r + 40);
        if (e->seg_seq == 0 || (i > 0 && out[i - 1].seg_seq >= e->seg_seq)) return vf_fmt_fail("dir order");
    }
    *nout = n;
    return 0;
}
