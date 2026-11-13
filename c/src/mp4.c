/* Fragmented MP4 (ISO BMFF) writer: init segment (ftyp + moov), sidx, and
 * fragment headers (moof + mdat header). Port of vffs-media mp4.rs.
 * SPDX-License-Identifier: MIT OR Apache-2.0 */

#include "vffs_int.h"

/* Writes accumulate an error in `w_err` so box code reads straight through. */
typedef struct {
    vf_buf *b;
    int err;
} wr;

static void w_bytes(wr *w, const void *p, size_t n) {
    if (!w->err) w->err = vf_buf_put(w->b, p, n);
}
static void w_u8(wr *w, uint8_t v) { w_bytes(w, &v, 1); }
static void w_u16(wr *w, uint16_t v) {
    uint8_t b[2];
    b[0] = (uint8_t)(v >> 8);
    b[1] = (uint8_t)v;
    w_bytes(w, b, 2);
}
static void w_u32(wr *w, uint32_t v) {
    uint8_t b[4];
    b[0] = (uint8_t)(v >> 24);
    b[1] = (uint8_t)(v >> 16);
    b[2] = (uint8_t)(v >> 8);
    b[3] = (uint8_t)v;
    w_bytes(w, b, 4);
}
static void w_u64(wr *w, uint64_t v) {
    w_u32(w, (uint32_t)(v >> 32));
    w_u32(w, (uint32_t)v);
}
static void w_zeros(wr *w, size_t n) {
    if (!w->err) w->err = vf_buf_zeros(w->b, n);
}
static void set_u32(vf_buf *b, size_t at, uint32_t v) {
    b->p[at] = (uint8_t)(v >> 24);
    b->p[at + 1] = (uint8_t)(v >> 16);
    b->p[at + 2] = (uint8_t)(v >> 8);
    b->p[at + 3] = (uint8_t)v;
}
/* A box: size placeholder and type; close with box_end. */
static size_t box(wr *w, const char *typ) {
    size_t at = w->b->len;
    w_u32(w, 0);
    w_bytes(w, typ, 4);
    return at;
}
static size_t full(wr *w, const char *typ, uint8_t version, uint32_t flags) {
    size_t at = box(w, typ);
    w_u32(w, (uint32_t)version << 24 | flags);
    return at;
}
static void box_end(wr *w, size_t at) {
    if (!w->err) set_u32(w->b, at, (uint32_t)(w->b->len - at));
}

static const uint32_t MATRIX[9] = {0x00010000u, 0, 0, 0, 0x00010000u, 0, 0, 0, 0x40000000u};
static void w_matrix(wr *w) {
    int i;
    for (i = 0; i < 9; i++) w_u32(w, MATRIX[i]);
}

/* ES_Descriptor for AAC (ISO 14496-1 §7.2.6.5), single-byte lengths. */
static void esds(wr *w, const uint8_t *asc, size_t n) {
    size_t dcd_payload = 13 + 2 + n, es_payload = 3 + (2 + dcd_payload) + 3;
    w_u8(w, 0x03);
    w_u8(w, (uint8_t)es_payload);
    w_u16(w, 0);
    w_u8(w, 0);
    w_u8(w, 0x04);
    w_u8(w, (uint8_t)dcd_payload);
    w_u8(w, 0x40);
    w_u8(w, 0x15);
    w_zeros(w, 3);
    w_u32(w, 0);
    w_u32(w, 0);
    w_u8(w, 0x05);
    w_u8(w, (uint8_t)n);
    w_bytes(w, asc, n);
    w_u8(w, 0x06);
    w_u8(w, 1);
    w_u8(w, 0x02);
}

static void sample_entry(wr *w, const vf_track *t) {
    size_t a, c;
    if (t->is_video) {
        a = box(w, t->codec == VF_CODEC_H264 ? "avc1" : "hvc1");
        w_zeros(w, 6);
        w_u16(w, 1); /* data_reference_index */
        w_zeros(w, 16);
        w_u16(w, (uint16_t)t->width);
        w_u16(w, (uint16_t)t->height);
        w_u32(w, 0x00480000u);
        w_u32(w, 0x00480000u);
        w_u32(w, 0);
        w_u16(w, 1);
        w_zeros(w, 32);
        w_u16(w, 0x0018);
        w_u16(w, 0xffff);
        c = box(w, t->codec == VF_CODEC_H264 ? "avcC" : "hvcC");
        w_bytes(w, t->config, t->config_len);
        box_end(w, c);
        box_end(w, a);
    } else {
        a = box(w, "mp4a");
        w_zeros(w, 6);
        w_u16(w, 1);
        w_zeros(w, 8);
        w_u16(w, t->channels);
        w_u16(w, 16);
        w_u16(w, 0);
        w_u16(w, 0);
        w_u32(w, t->sample_rate << 16);
        c = full(w, "esds", 0, 0);
        esds(w, t->config, t->config_len);
        box_end(w, c);
        box_end(w, a);
    }
}

static void trak(wr *w, const vf_track *t) {
    size_t tr, b, md, mi, di, dr, u, st, sd;
    tr = box(w, "trak");
    b = full(w, "tkhd", 0, 3);
    w_u32(w, 0);
    w_u32(w, 0);
    w_u32(w, t->id);
    w_u32(w, 0);
    w_u32(w, 0);
    w_zeros(w, 8);
    w_u16(w, 0);
    w_u16(w, 0);
    w_u16(w, t->is_video ? 0 : 0x0100);
    w_u16(w, 0);
    w_matrix(w);
    w_u32(w, (t->is_video ? t->width : 0) << 16);
    w_u32(w, (t->is_video ? t->height : 0) << 16);
    box_end(w, b);
    md = box(w, "mdia");
    b = full(w, "mdhd", 0, 0);
    w_u32(w, 0);
    w_u32(w, 0);
    w_u32(w, t->timescale);
    w_u32(w, 0);
    w_u16(w, 0x55c4); /* "und" */
    w_u16(w, 0);
    box_end(w, b);
    b = full(w, "hdlr", 0, 0);
    w_u32(w, 0);
    w_bytes(w, t->is_video ? "vide" : "soun", 4);
    w_zeros(w, 12);
    if (t->is_video)
        w_bytes(w, "VideoHandler", 13);
    else
        w_bytes(w, "SoundHandler", 13);
    box_end(w, b);
    mi = box(w, "minf");
    if (t->is_video) {
        b = full(w, "vmhd", 0, 1);
        w_zeros(w, 8);
    } else {
        b = full(w, "smhd", 0, 0);
        w_zeros(w, 4);
    }
    box_end(w, b);
    di = box(w, "dinf");
    dr = full(w, "dref", 0, 0);
    w_u32(w, 1);
    u = full(w, "url ", 0, 1);
    box_end(w, u);
    box_end(w, dr);
    box_end(w, di);
    st = box(w, "stbl");
    sd = full(w, "stsd", 0, 0);
    w_u32(w, 1);
    sample_entry(w, t);
    box_end(w, sd);
    b = full(w, "stts", 0, 0);
    w_u32(w, 0);
    box_end(w, b);
    b = full(w, "stsc", 0, 0);
    w_u32(w, 0);
    box_end(w, b);
    b = full(w, "stsz", 0, 0);
    w_u32(w, 0);
    w_u32(w, 0);
    box_end(w, b);
    b = full(w, "stco", 0, 0);
    w_u32(w, 0);
    box_end(w, b);
    box_end(w, st);
    box_end(w, mi);
    box_end(w, md);
    box_end(w, tr);
}

int vf_mp4_init_segment(vf_buf *out, const vf_track *t, size_t nt, int has_dur, uint64_t duration_ms) {
    wr w;
    size_t f, moov, b, mvex;
    uint32_t dur = !has_dur ? 0 : duration_ms > UINT32_MAX ? UINT32_MAX : (uint32_t)duration_ms, maxid = 0;
    size_t i;
    w.b = out;
    w.err = 0;
    f = box(&w, "ftyp");
    w_bytes(&w, "isom", 4);
    w_u32(&w, 0x200);
    w_bytes(&w, "isomiso6mp41", 12);
    box_end(&w, f);
    moov = box(&w, "moov");
    b = full(&w, "mvhd", 0, 0);
    w_u32(&w, 0);
    w_u32(&w, 0);
    w_u32(&w, 1000);
    w_u32(&w, dur);
    w_u32(&w, 0x00010000u);
    w_u16(&w, 0x0100);
    w_zeros(&w, 10);
    w_matrix(&w);
    w_zeros(&w, 24);
    for (i = 0; i < nt; i++)
        if (t[i].id > maxid) maxid = t[i].id;
    w_u32(&w, maxid + 1);
    box_end(&w, b);
    for (i = 0; i < nt; i++) trak(&w, &t[i]);
    mvex = box(&w, "mvex");
    if (dur > 0) {
        b = full(&w, "mehd", 0, 0);
        w_u32(&w, dur);
        box_end(&w, b);
    }
    for (i = 0; i < nt; i++) {
        b = full(&w, "trex", 0, 0);
        w_u32(&w, t[i].id);
        w_u32(&w, 1);
        w_u32(&w, 0);
        w_u32(&w, 0);
        w_u32(&w, 0);
        box_end(&w, b);
    }
    box_end(&w, mvex);
    box_end(&w, moov);
    return w.err;
}

int vf_mp4_sidx(vf_buf *out, uint32_t track_id, uint32_t timescale, uint64_t earliest, const vf_sidxref *r, size_t n) {
    wr w;
    size_t b, i;
    w.b = out;
    w.err = 0;
    b = full(&w, "sidx", 1, 0);
    w_u32(&w, track_id);
    w_u32(&w, timescale);
    w_u64(&w, earliest);
    w_u64(&w, 0);
    w_u16(&w, 0);
    w_u16(&w, (uint16_t)n);
    for (i = 0; i < n; i++) {
        w_u32(&w, r[i].size & 0x7fffffffu);
        w_u32(&w, r[i].duration);
        w_u32(&w, r[i].sap ? 0x90000000u : 0);
    }
    box_end(&w, b);
    return w.err;
}

uint64_t vf_trun_data_len(const vf_trun *r) {
    uint64_t n = 0;
    size_t i;
    for (i = 0; i < r->n; i++) n += r->samples[i].size;
    return n;
}

int vf_mp4_fragment_header(vf_buf *out, uint32_t seq, const vf_trun *runs, size_t nruns) {
    wr w;
    size_t moof_at = out->len, moof, b, tf, i, k, fields[8];
    uint64_t off, mdat = 8;
    w.b = out;
    w.err = 0;
    if (nruns > 8) return VFFS_EINTERNAL;
    moof = box(&w, "moof");
    b = full(&w, "mfhd", 0, 0);
    w_u32(&w, seq);
    box_end(&w, b);
    for (i = 0; i < nruns; i++) {
        const vf_trun *r = &runs[i];
        tf = box(&w, "traf");
        b = full(&w, "tfhd", 0, 0x020000u);
        w_u32(&w, r->track_id);
        box_end(&w, b);
        b = full(&w, "tfdt", 1, 0);
        w_u64(&w, r->base_dts);
        box_end(&w, b);
        b = full(&w, "trun", 1, 0xf01u);
        w_u32(&w, (uint32_t)r->n);
        fields[i] = out->len;
        w_u32(&w, 0);
        for (k = 0; k < r->n; k++) {
            const vf_sample *s = &r->samples[k];
            w_u32(&w, s->duration);
            w_u32(&w, s->size);
            w_u32(&w, s->sync ? 0x02000000u : 0x01010000u);
            w_u32(&w, (uint32_t)s->cts_offset);
        }
        box_end(&w, b);
        box_end(&w, tf);
    }
    box_end(&w, moof);
    if (w.err) return w.err;
    /* data_offset is relative to the start of the moof (default-base-is-moof). */
    off = out->len - moof_at + 8;
    for (i = 0; i < nruns; i++) {
        set_u32(out, fields[i], (uint32_t)off);
        off += vf_trun_data_len(&runs[i]);
    }
    for (i = 0; i < nruns; i++) mdat += vf_trun_data_len(&runs[i]);
    w_u32(&w, (uint32_t)mdat);
    w_bytes(&w, "mdat", 4);
    return w.err;
}
