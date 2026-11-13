/* Write path and commit (DESIGN.md §5-§7); port of writer.rs.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 *
 * A recorder owns one log writer per log. Appends buffer records; a commit
 * pads every log to the pad unit, writes buffered data and issues a single
 * device flush. Opening a recorder performs recovery (§7) without writing
 * anything (I6). */

#include <stdlib.h>

#include "vffs_int.h"

#define CLOCK_BACKSTEP_NS INT64_C(2000000000)
#define CLOCK_FWD_JUMP_NS INT64_C(60000000000)

void vf_wcfg_default(vf_wcfg *c) {
    c->chunk = 256 * 1024;
    c->dir_every = VF_DEFAULT_DIR_EVERY;
}

typedef struct {
    uint32_t idx;
    uint64_t seq;
    uint32_t off;     /* next record offset in the segment */
    uint32_t buf_off; /* segment offset of buf[0]; pad-unit aligned */
    vf_buf buf;
    uint32_t rec_idx, prev_len, prev_crc;
    vf_rapent raps[VF_MAX_RAPS]; /* the first VF_MAX_RAPS of nraps */
    size_t nraps;
    uint32_t hdr_epoch;
    int64_t hdr_t_first;
    uint32_t hdr_crc;
} openseg;

typedef struct {
    uint32_t idx;
    uint64_t off;
    uint8_t block[VF_BLOCK];
    vf_dirent entry;
} held_summary;

typedef struct {
    uint16_t log_id;
    uint32_t nsegs;
    uint64_t base; /* device offset of the log's segment 0 */
    uint32_t seg_size, pad, data_end;
    uint8_t vol_uuid[16];
    size_t chunk;

    int has_seg;
    openseg seg;
    uint32_t next_idx;
    uint64_t next_seq;

    /* Rust: streams: Vec<Option<StreamInfo>>, ptrs: Vec<StreamPtrs>. */
    size_t nstreams;
    int has_info[VF_MAX_STREAMS];
    vf_sinfo info[VF_MAX_STREAMS];
    size_t nptrs;
    vf_sptrs ptrs[VF_MAX_STREAMS];

    int64_t clock_t_key; /* INT64_MIN until the first frame */
    uint32_t clock_epoch;
    uint32_t consecutive_abandons;
    /* Summaries of closed segments, held until their data was flushed. */
    held_summary *held;
    size_t nheld, capheld;
    uint16_t dir_every;
    vf_dirent dir_hist[VF_MAX_DIR];
    size_t ndir;
    vf_wstats stats;
} logw;

struct vf_recorder {
    vf_vol *vol;
    logw *logs[VF_MAX_LOGS];
    uint16_t nlogs;
    int read_only;
};

/* ------------------------------------------------------------------------
 * Clock (§8)
 * ---------------------------------------------------------------------- */

/* t_key decreases only when the epoch increments. */
static int64_t clock_tick(logw *w, int64_t wall, int *discont) {
    if (w->clock_t_key == INT64_MIN) {
        w->clock_t_key = wall;
        *discont = 0;
        return wall;
    }
    if (wall < vf_sat_sub(w->clock_t_key, CLOCK_BACKSTEP_NS)) {
        w->clock_epoch++;
        w->clock_t_key = wall;
        *discont = 1;
        return wall;
    }
    if (wall < w->clock_t_key) {
        *discont = 0;
        return w->clock_t_key;
    }
    *discont = vf_wsub(wall, w->clock_t_key) > CLOCK_FWD_JUMP_NS;
    w->clock_t_key = wall;
    return wall;
}

/* ------------------------------------------------------------------------
 * Stream slots
 * ---------------------------------------------------------------------- */

static void ensure_slots(logw *w, uint8_t id) {
    size_t n = (size_t)id + 1;
    while (w->nstreams < n) w->has_info[w->nstreams++] = 0;
    while (w->nptrs < n) {
        memset(&w->ptrs[w->nptrs], 0, sizeof w->ptrs[0]);
        w->nptrs++;
    }
}

static void set_slot(logw *w, uint8_t id, const vf_sinfo *si) {
    ensure_slots(w, id);
    w->info[id] = *si;
    w->has_info[id] = 1;
}

static void dir_push(logw *w, const vf_dirent *e) {
    if (!w->dir_every) return;
    w->dir_hist[w->ndir++] = *e;
    while (w->ndir > w->dir_every) {
        memmove(w->dir_hist, w->dir_hist + 1, (w->ndir - 1) * sizeof w->dir_hist[0]);
        w->ndir--;
    }
}

static uint64_t seg_dev_off(const logw *w, uint32_t idx) { return w->base + (uint64_t)idx * w->seg_size; }

/* ------------------------------------------------------------------------
 * Recovery (§7): no writes.
 * ---------------------------------------------------------------------- */

/* Fill in stream infos from an earlier segment, if it is the expected one. */
static int recover_streams_from(logw *w, const vf_vol *v, uint32_t idx, uint64_t seq) {
    vf_seghdr h;
    uint8_t *seg;
    vf_scan sc;
    size_t i;
    if (seq == 0) return 0;
    if (vf_probe(v, w->log_id, idx, &h) != VF_PROBE_CUR || h.seg_seq != seq) return 0;
    seg = malloc(w->seg_size);
    if (!seg) return vf_oom();
    memset(&sc, 0, sizeof sc);
    if (vf_read_segment(v, w->log_id, idx, seg) == 0) {
        if (vf_scan_segment(seg, w->seg_size, seq, &sc) != 0) {
            free(seg);
            vf_scan_free(&sc);
            return vf_oom();
        }
        for (i = 0; i < sc.n; i++) {
            const vf_rechdr *r = &sc.recs[i].hdr;
            vf_sinfo si;
            if (r->ftype == VF_INFO && !vf_rec_is_fragment(r) &&
                vf_sinfo_decode(seg + sc.recs[i].offset + VF_REC_HDR, r->len, &si) == 0)
                set_slot(w, r->stream_id, &si);
        }
    }
    vf_scan_free(&sc);
    free(seg);
    return 0;
}

/* Update streams, pointers and clock from a segment's valid records. */
static void absorb_records(logw *w, const uint8_t *seg, const vf_scan *sc, uint32_t idx, uint64_t seq) {
    size_t i;
    for (i = 0; i < sc->n; i++) {
        const vf_scanrec *r = &sc->recs[i];
        const vf_rechdr *h = &r->hdr;
        if (h->t_key < w->clock_t_key) w->clock_epoch++;
        w->clock_t_key = h->t_key;
        if (h->ftype == VF_INFO && !vf_rec_is_fragment(h)) {
            vf_sinfo si;
            if (vf_sinfo_decode(seg + r->offset + VF_REC_HDR, h->len, &si) == 0) set_slot(w, h->stream_id, &si);
        } else if (VF_IS_RAP(h->ftype) && vf_rec_is_start(h)) {
            vf_ptr p;
            ensure_slots(w, h->stream_id);
            p.seg_idx = idx;
            p.offset = r->offset;
            p.seg_seq = seq;
            p.pts = h->pts;
            w->ptrs[h->stream_id].last_rap = p;
            if (h->ftype == VF_KEY) w->ptrs[h->stream_id].last_kf = p;
        }
    }
}

/* Directory entries for the segments before the head, read from disk, so
 * directories stay complete across writer restarts. */
static int seed_dir(logw *w, const vf_vol *v, uint32_t head_idx, uint64_t head_seq, int head_closed) {
    uint64_t back, last, first, seq;
    if (!w->dir_every) return 0;
    back = w->dir_every < (uint64_t)w->nsegs - 1 ? w->dir_every : (uint64_t)w->nsegs - 1;
    last = head_closed ? head_seq : head_seq - 1;
    first = head_seq + 1 > back ? head_seq + 1 - back : 0;
    if (first < 1) first = 1;
    for (seq = first; seq <= last; seq++) {
        uint32_t idx = (uint32_t)(((uint64_t)head_idx + w->nsegs - (head_seq - seq)) % w->nsegs);
        vf_seghdr h;
        vf_summary sm;
        vf_dirent e;
        if (vf_probe(v, w->log_id, idx, &h) != VF_PROBE_CUR || h.seg_seq != seq) continue;
        if (vf_read_summary(v, w->log_id, idx, seq, h.crc, &sm) != 1) continue;
        e.seg_idx = idx;
        e.seg_seq = seq;
        e.epoch = h.epoch;
        e.t_first = h.t_first;
        e.t_last = sm.t_last;
        e.epoch_last = sm.epoch_last;
        e.sum_flags = sm.flags;
        e.hdr_crc = h.crc;
        dir_push(w, &e);
    }
    return 0;
}

/* The directory period to use: `want` clamped to VF_MAX_DIR, or 0 if a full
 * directory record would take more than 1/16 of the data area. */
static uint16_t dir_every_for(uint16_t want, uint32_t seg_size) {
    size_t n = want < VF_MAX_DIR ? want : VF_MAX_DIR;
    size_t rec = VF_REC_HDR + vf_dir_payload_len(n);
    if (n == 0 || rec * 16 > (size_t)(vf_summary_off(seg_size) - VF_DATA_OFF)) return 0;
    return (uint16_t)n;
}

static int logw_recover(const vf_vol *v, uint16_t log_id, const vf_wcfg *cfg, logw **out) {
    const vf_sb *sb = &v->sb;
    const vf_logdesc *l;
    vf_seghdr hdr;
    uint32_t idx = 0;
    uint8_t *seg = NULL;
    vf_scan sc;
    size_t chunk, i;
    int rc, complete = 0;
    logw *w;
    if (log_id >= sb->nlogs) return vf_err(VFFS_EINVAL, "no log %u", (unsigned)log_id);
    l = &sb->logs[log_id];
    w = calloc(1, sizeof *w);
    if (!w) return vf_oom();
    w->log_id = log_id;
    w->nsegs = l->nsegs;
    w->base = (uint64_t)l->first_seg * sb->seg_size;
    w->seg_size = sb->seg_size;
    w->pad = sb->pad_unit;
    w->data_end = vf_summary_off(sb->seg_size);
    memcpy(w->vol_uuid, sb->vol_uuid, 16);
    chunk = cfg->chunk > sb->pad_unit ? cfg->chunk : sb->pad_unit;
    w->chunk = (size_t)vf_align_up(chunk, sb->pad_unit);
    w->next_seq = 1;
    w->clock_t_key = INT64_MIN;
    w->dir_every = dir_every_for(cfg->dir_every, sb->seg_size);
    *out = w;

    rc = vf_find_head(v, log_id, &idx, &hdr);
    if (rc <= 0) return rc;
    w->next_idx = (idx + 1) % w->nsegs;
    w->next_seq = hdr.seg_seq + 1;
    w->nptrs = hdr.nstreams;
    memcpy(w->ptrs, hdr.streams, sizeof w->ptrs[0] * hdr.nstreams);
    w->clock_t_key = hdr.t_first;
    w->clock_epoch = hdr.epoch;

    seg = malloc(w->seg_size);
    if (!seg) return vf_oom();
    if (vf_read_segment(v, log_id, idx, seg) != 0) {
        /* Unreadable head: start fresh in the next segment. */
        free(seg);
        return recover_streams_from(w, v, (idx + w->nsegs - 1) % w->nsegs, hdr.seg_seq - 1);
    }
    memset(&sc, 0, sizeof sc);
    if ((rc = vf_scan_segment(seg, w->seg_size, hdr.seg_seq, &sc)) != 0) goto out;
    absorb_records(w, seg, &sc, idx, hdr.seg_seq);
    {
        int any = 0;
        for (i = 0; i < w->nstreams; i++) any |= w->has_info[i];
        if (!any && (rc = recover_streams_from(w, v, (idx + w->nsegs - 1) % w->nsegs, hdr.seg_seq - 1)) != 0)
            goto out;
    }
    if (sc.end == w->data_end) {
        vf_summary sm;
        rc = vf_read_summary(v, log_id, idx, hdr.seg_seq, hdr.crc, &sm);
        if (rc < 0) goto out;
        complete = rc == 1;
        rc = 0;
    }
    seed_dir(w, v, idx, hdr.seg_seq, complete);
    if (!complete) {
        /* Resume within the head segment. The block containing `end` holds no
         * committed data (commits end on pad boundaries), so re-emitting its
         * valid prefix in the next write is safe (I4). */
        uint32_t end = sc.end, buf_off = end & ~(w->pad - 1);
        openseg *s = &w->seg;
        w->has_seg = 1;
        s->idx = idx;
        s->seq = hdr.seg_seq;
        s->off = end;
        s->buf_off = buf_off;
        if ((rc = vf_buf_put(&s->buf, seg + buf_off, end - buf_off)) != 0) goto out;
        s->rec_idx = (uint32_t)sc.n;
        s->prev_len = sc.n ? (uint32_t)vf_record_size(sc.recs[sc.n - 1].hdr.len) : 0;
        s->prev_crc = sc.n ? sc.recs[sc.n - 1].hdr_crc : vf_get32(seg + 4);
        s->nraps = 0;
        for (i = 0; i < sc.n; i++) {
            const vf_scanrec *r = &sc.recs[i];
            if (vf_rec_is_start(&r->hdr) && VF_IS_RAP(r->hdr.ftype)) {
                if (s->nraps < VF_MAX_RAPS) {
                    vf_rapent *e = &s->raps[s->nraps];
                    e->offset = r->offset;
                    e->stream_id = r->hdr.stream_id;
                    e->ftype = r->hdr.ftype;
                    e->pts = r->hdr.pts;
                    e->t_key = r->hdr.t_key;
                }
                s->nraps++;
            }
        }
        s->hdr_epoch = hdr.epoch;
        s->hdr_t_first = hdr.t_first;
        s->hdr_crc = hdr.crc;
    }
out:
    vf_scan_free(&sc);
    free(seg);
    return rc;
}

static void logw_free(logw *w) {
    if (!w) return;
    vf_buf_free(&w->seg.buf);
    free(w->held);
    free(w);
}

/* ------------------------------------------------------------------------
 * Writing
 * ---------------------------------------------------------------------- */

/* Give up on the open segment after a write error (§7.3). */
static int abandon(logw *w, vf_dev *d) {
    openseg *s = &w->seg;
    w->stats.abandoned_segments++;
    w->stats.dropped_bytes += s->buf.len;
    if (d->ops->discard) (void)d->ops->discard(d, seg_dev_off(w, s->idx), w->seg_size);
    w->next_idx = (s->idx + 1) % w->nsegs;
    w->next_seq = s->seq + 1;
    w->has_seg = 0;
    s->buf.len = 0;
    w->consecutive_abandons++;
    if (w->consecutive_abandons > VF_VERIFY_WINDOW)
        return vf_err(VFFS_EIO, "device failed: log %u: %u consecutive segments failed to write",
                      (unsigned)w->log_id, w->consecutive_abandons);
    return 0;
}

static int write_out(logw *w, vf_dev *d, int force) {
    openseg *s = &w->seg;
    size_t n;
    uint64_t off;
    int rc;
    if (!w->has_seg) return 0;
    n = force ? s->buf.len : s->buf.len / w->chunk * w->chunk;
    if (n == 0) return 0;
    off = w->base + (uint64_t)s->idx * w->seg_size + s->buf_off;
    rc = d->ops->write(d, s->buf.p, n, off);
    if (rc && rc != VFFS_EREADONLY) rc = d->ops->write(d, s->buf.p, n, off); /* retry once */
    if (rc == 0) {
        vf_buf_drain(&s->buf, n);
        s->buf_off += (uint32_t)n;
        w->stats.device_bytes += n;
        w->consecutive_abandons = 0;
        return 0;
    }
    if (rc == VFFS_EREADONLY)
        return vf_err(VFFS_EREADONLY, "device is write-protected (card end of life?); volume is read-only");
    return abandon(w, d);
}

/* Append a record to the open segment's buffer and advance the chain. */
static int put_record(openseg *s, vf_rechdr *h, const uint8_t *payload, size_t n) {
    uint64_t size;
    uint32_t crc;
    int rc = vf_encode_record(h, payload, n, &s->buf, &size, &crc);
    if (rc) return rc == VFFS_EFORMAT ? vf_err(rc, "format error: invalid field: %s", vf_fmt_reason()) : rc;
    s->off += (uint32_t)size;
    s->rec_idx++;
    s->prev_len = (uint32_t)size;
    s->prev_crc = crc;
    return 0;
}

static void meta_header(const logw *w, uint8_t stream_id, uint8_t ftype, vf_rechdr *h) {
    memset(h, 0, sizeof *h);
    h->seg_seq = w->seg.seq;
    h->rec_idx = w->seg.rec_idx;
    h->prev_len = w->seg.prev_len;
    h->stream_id = stream_id;
    h->ftype = ftype;
    h->prev_crc = w->seg.prev_crc;
    h->t_key = w->clock_t_key;
}

/* The directory record (§7.5): first in the segment, before the INFOs. */
static int emit_dir(logw *w) {
    vf_buf p = {NULL, 0, 0};
    vf_rechdr h;
    int rc = vf_encode_dir(w->dir_hist, w->ndir, &p);
    if (!rc) {
        meta_header(w, VF_PAD_STREAM, VF_DIR, &h);
        rc = put_record(&w->seg, &h, p.p, p.len);
    }
    vf_buf_free(&p);
    return rc;
}

static int emit_info(logw *w, uint8_t id, const vf_sinfo *si) {
    uint8_t p[VF_MAX_INFO];
    size_t n;
    vf_rechdr h;
    int rc = vf_sinfo_encode(si, p, &n);
    if (rc) return vf_err(rc, "format error: invalid field: %s", vf_fmt_reason());
    meta_header(w, id, VF_INFO, &h);
    return put_record(&w->seg, &h, p, n);
}

/* Open the next segment: header + INFO for every known stream. */
static int open_seg(logw *w, vf_dev *d) {
    uint32_t idx = w->next_idx;
    uint64_t gone;
    size_t i, k;
    vf_seghdr hdr;
    uint8_t block[VF_BLOCK];
    openseg *s = &w->seg;
    int rc;
    /* Ring wrapped within one commit interval: the held summary is moot. */
    for (i = k = 0; i < w->nheld; i++)
        if (w->held[i].idx != idx) w->held[k++] = w->held[i];
    w->nheld = k;
    /* This overwrites the segment one lap back: forget it. */
    gone = w->next_seq > w->nsegs ? w->next_seq - w->nsegs : 0;
    for (i = k = 0; i < w->ndir; i++)
        if (w->dir_hist[i].seg_seq > gone) w->dir_hist[k++] = w->dir_hist[i];
    w->ndir = k;
    memset(&hdr, 0, sizeof hdr);
    hdr.log_id = w->log_id;
    memcpy(hdr.vol_uuid, w->vol_uuid, 16);
    hdr.seg_seq = w->next_seq;
    hdr.seg_idx = w->next_idx;
    hdr.t_first = w->clock_t_key;
    hdr.epoch = w->clock_epoch;
    hdr.dir_every = w->dir_every;
    hdr.nstreams = (uint16_t)w->nptrs;
    memcpy(hdr.streams, w->ptrs, sizeof w->ptrs[0] * w->nptrs);
    if ((rc = vf_seghdr_encode(&hdr, block)) != 0) return vf_err(rc, "format error: %s", vf_fmt_reason());
    w->has_seg = 1;
    s->idx = w->next_idx;
    s->seq = w->next_seq;
    s->off = VF_DATA_OFF;
    s->buf_off = 0;
    s->buf.len = 0;
    if ((rc = vf_buf_put(&s->buf, block, VF_BLOCK)) != 0) return rc;
    s->rec_idx = 0;
    s->prev_len = 0;
    s->prev_crc = vf_get32(block + 4);
    s->nraps = 0;
    s->hdr_epoch = hdr.epoch;
    s->hdr_t_first = hdr.t_first;
    s->hdr_crc = vf_get32(block + 4);
    /* Header barrier (§6): the header alone, flushed, before any data. */
    if ((rc = write_out(w, d, 1)) != 0) return rc;
    if (!w->has_seg) return 0; /* abandoned; the caller opens the next segment */
    if ((rc = d->ops->flush(d)) != 0) return vf_io(rc, "flush");
    w->stats.barrier_flushes++;
    if (w->dir_every > 0 && hdr.seg_seq % w->dir_every == 0 && w->ndir > 0 && (rc = emit_dir(w)) != 0) return rc;
    for (i = 0; i < w->nstreams; i++)
        if (w->has_info[i] && (rc = emit_info(w, (uint8_t)i, &w->info[i])) != 0) return rc;
    return 0;
}

/* Fill the rest of the data area, queue the summary, write everything out. */
static int close_seg(logw *w, vf_dev *d) {
    openseg *s = &w->seg;
    int64_t t_key = w->clock_t_key;
    uint32_t epoch = w->clock_epoch, idx, crc;
    uint64_t gap = w->data_end - s->off, seq;
    vf_dirent entry;
    vf_summary *sum;
    held_summary *hs;
    size_t nraps;
    int rc;
    if (gap >= VF_REC_HDR) {
        if ((rc = vf_encode_pad(s->seq, s->rec_idx, s->prev_len, s->prev_crc, t_key, gap, &s->buf, &crc)) != 0)
            return rc == VFFS_EFORMAT ? vf_err(rc, "format error: %s", vf_fmt_reason()) : rc;
        s->rec_idx++;
        s->prev_crc = crc;
    } else if ((rc = vf_buf_zeros(&s->buf, (size_t)gap)) != 0) {
        return rc;
    }
    w->stats.pad_bytes += gap;
    s->off = w->data_end;
    entry.seg_idx = s->idx;
    entry.seg_seq = s->seq;
    entry.epoch = s->hdr_epoch;
    entry.t_first = s->hdr_t_first;
    entry.t_last = t_key;
    entry.epoch_last = epoch;
    entry.sum_flags = s->nraps > VF_MAX_RAPS ? VF_SUM_TRUNCATED : 0;
    entry.hdr_crc = s->hdr_crc;
    sum = malloc(sizeof *sum);
    if (!sum) return vf_oom();
    memset(sum, 0, sizeof *sum);
    sum->seg_seq = s->seq;
    sum->hdr_crc = s->hdr_crc;
    sum->t_last = t_key;
    sum->nrecs = s->rec_idx;
    sum->epoch_last = epoch;
    nraps = s->nraps < VF_MAX_RAPS ? s->nraps : VF_MAX_RAPS;
    sum->nraps = (uint16_t)nraps;
    memcpy(sum->raps, s->raps, nraps * sizeof s->raps[0]);
    hs = vf_grow(w->held, &w->capheld, w->nheld + 1, sizeof *w->held);
    if (!hs) {
        free(sum);
        return vf_oom();
    }
    w->held = hs;
    hs = &w->held[w->nheld];
    rc = vf_summary_encode(sum, s->nraps, hs->block);
    free(sum);
    if (rc) return vf_err(rc, "format error: %s", vf_fmt_reason());
    s->nraps = 0;
    idx = s->idx;
    seq = s->seq;
    if ((rc = write_out(w, d, 1)) != 0) return rc;
    if (w->has_seg) {
        /* Not abandoned. The summary is written only after the next flush: a
         * valid summary then implies the whole data area is durable. */
        hs->idx = idx;
        hs->off = seg_dev_off(w, idx) + vf_summary_off(w->seg_size);
        hs->entry = entry;
        w->nheld++;
        w->has_seg = 0;
        w->next_idx = (idx + 1) % w->nsegs;
        w->next_seq = seq + 1;
        w->stats.segments_closed++;
    }
    return 0;
}

/* The open segment has no room for another record. */
static int seg_full(const logw *w) { return w->has_seg && w->data_end - w->seg.off < VF_REC_HDR + VF_REC_ALIGN; }

static int ensure_room(logw *w, vf_dev *d) {
    int rc;
    for (;;) {
        if (!w->has_seg) {
            if ((rc = open_seg(w, d)) != 0) return rc;
        } else if (seg_full(w)) {
            if ((rc = close_seg(w, d)) != 0) return rc;
        } else {
            return 0;
        }
    }
}

static int logw_append(logw *w, vf_dev *d, uint8_t stream_id, uint8_t ftype, int64_t pts, int64_t dts,
                       int64_t wall_ns, const uint8_t *data, size_t len, vf_recref *ref) {
    int64_t t_key;
    int discont, first = 1, rc;
    size_t rest = len;
    const uint8_t *p = data;
    if (ftype != VF_KEY && ftype != VF_SEEKP && ftype != VF_OTHER)
        return vf_err(VFFS_EINVAL, "invalid argument: frame ftype must be Key, SeekP or Other");
    if (stream_id >= VF_MAX_STREAMS) return vf_err(VFFS_EINVAL, "invalid argument: stream_id");
    if (len > UINT32_MAX) return vf_err(VFFS_EINVAL, "invalid argument: frame too large");
    /* Close a full segment before ticking the clock: its summary records its
     * own last time and epoch, not this frame's. */
    if (seg_full(w) && (rc = close_seg(w, d)) != 0) return rc;
    t_key = clock_tick(w, wall_ns, &discont);
    for (;;) {
        openseg *s;
        size_t avail, piece;
        int fits;
        uint32_t start;
        vf_rechdr h;
        if ((rc = ensure_room(w, d)) != 0) return rc;
        s = &w->seg;
        avail = (size_t)(w->data_end - s->off) - VF_REC_HDR;
        fits = rest <= avail;
        piece = fits ? rest : avail;
        memset(&h, 0, sizeof h);
        h.seg_seq = s->seq;
        h.rec_idx = s->rec_idx;
        h.prev_len = s->prev_len;
        h.stream_id = stream_id;
        h.ftype = ftype;
        h.flags = (uint16_t)((first ? (fits ? 0 : VF_FRAG_FIRST) : (fits ? VF_FRAG_LAST : VF_FRAG_MID)) |
                             (discont && first ? VF_CLOCK_DISCONT : 0));
        h.pts = pts;
        h.dts = dts;
        h.prev_crc = s->prev_crc;
        h.t_key = t_key;
        h.total_len = (uint32_t)len;
        start = s->off;
        if ((rc = put_record(s, &h, p, piece)) != 0) return rc;
        if (first) {
            ref->seg_idx = s->idx;
            ref->seg_seq = s->seq;
            ref->offset = start;
            ref->nsegs = 1;
        } else {
            ref->nsegs = (uint32_t)(s->seq - ref->seg_seq + 1);
        }
        if (first && VF_IS_RAP(ftype)) {
            vf_ptr ptr;
            if (s->nraps < VF_MAX_RAPS) {
                vf_rapent *e = &s->raps[s->nraps];
                e->offset = start;
                e->stream_id = stream_id;
                e->ftype = ftype;
                e->pts = pts;
                e->t_key = t_key;
            }
            s->nraps++;
            ptr.seg_idx = s->idx;
            ptr.offset = start;
            ptr.seg_seq = s->seq;
            ptr.pts = pts;
            ensure_slots(w, stream_id);
            w->ptrs[stream_id].last_rap = ptr;
            if (ftype == VF_KEY) w->ptrs[stream_id].last_kf = ptr;
        }
        if ((rc = write_out(w, d, 0)) != 0) return rc;
        p += piece;
        rest -= piece;
        first = 0;
        if (fits) break;
    }
    w->stats.payload_bytes += len;
    w->stats.frames++;
    return 0;
}

static int logw_set_stream(logw *w, vf_dev *d, uint8_t id, const vf_sinfo *si) {
    uint8_t scratch[VF_MAX_INFO];
    size_t n;
    int rc;
    if (id >= VF_MAX_STREAMS) return vf_err(VFFS_EINVAL, "invalid argument: stream_id");
    /* As the Rust port: an invalid timebase is a format error, checked
     * before the size (si->extra_len may exceed VF_MAX_EXTRA here, with
     * the bytes not copied). */
    if (si->timebase_num == 0 || si->timebase_den == 0) return vf_err(VFFS_EFORMAT, "format error: invalid field: timebase");
    if (si->extra_len > VF_MAX_EXTRA) return vf_err(VFFS_EINVAL, "invalid argument: stream info too large");
    if ((rc = vf_sinfo_encode(si, scratch, &n)) != 0)
        return vf_err(rc, "format error: invalid field: %s", vf_fmt_reason());
    if (id < w->nstreams && w->has_info[id] && vf_sinfo_eq(&w->info[id], si)) return 0;
    set_slot(w, id, si);
    /* Emit now unless the next segment open will (it writes all streams). */
    if (w->has_seg) {
        if (w->data_end - w->seg.off < VF_REC_HDR + VF_MAX_INFO) return close_seg(w, d);
        if ((rc = emit_info(w, id, si)) != 0) return rc;
        return write_out(w, d, 0);
    }
    return 0;
}

/* After a flush: write the held summaries (their data is durable now). A
 * failed write just leaves the segment without a summary. */
static int write_summaries(logw *w, vf_dev *d) {
    size_t i, n = w->nheld;
    w->nheld = 0;
    for (i = 0; i < n; i++) {
        int rc = d->ops->write(d, w->held[i].block, VF_BLOCK, w->held[i].off);
        if (rc == 0) {
            w->stats.device_bytes += VF_BLOCK;
            dir_push(w, &w->held[i].entry);
        } else if (rc == VFFS_EREADONLY) {
            return vf_err(VFFS_EREADONLY, "device is write-protected (card end of life?); volume is read-only");
        }
    }
    return 0;
}

/* Pad to the next pad-unit boundary (§6) and write everything out. */
static int commit_prepare(logw *w, vf_dev *d) {
    openseg *s = &w->seg;
    uint32_t target, gap, crc;
    int rc;
    if (!w->has_seg) return 0;
    target = (uint32_t)vf_align_up(s->off, w->pad);
    gap = target - s->off;
    if (gap > 0) {
        uint32_t size;
        if (gap >= VF_REC_HDR)
            size = gap;
        else if (w->data_end - s->off < VF_REC_HDR)
            size = 0; /* tail too small for a PAD: zero-fill */
        else
            size = gap + w->pad;
        if (size == 0) {
            if ((rc = vf_buf_zeros(&s->buf, gap)) != 0) return rc;
            s->off += gap;
            w->stats.pad_bytes += gap;
        } else {
            rc = vf_encode_pad(s->seq, s->rec_idx, s->prev_len, s->prev_crc, w->clock_t_key, size, &s->buf, &crc);
            if (rc) return rc == VFFS_EFORMAT ? vf_err(rc, "format error: %s", vf_fmt_reason()) : rc;
            s->rec_idx++;
            s->prev_len = size;
            s->prev_crc = crc;
            s->off += size;
            w->stats.pad_bytes += size;
        }
    }
    return s->off == w->data_end ? close_seg(w, d) : write_out(w, d, 1);
}

/* ------------------------------------------------------------------------
 * Recorder
 * ---------------------------------------------------------------------- */

int vf_recorder_open(vf_vol *vol, const vf_wcfg *cfg, vf_recorder **out) {
    vf_recorder *r = calloc(1, sizeof *r);
    uint16_t i;
    if (!r) return vf_oom();
    r->vol = vol;
    r->nlogs = vol->sb.nlogs;
    for (i = 0; i < r->nlogs; i++) {
        int rc = logw_recover(vol, i, cfg, &r->logs[i]);
        if (rc) {
            vf_recorder_free(r);
            return rc;
        }
    }
    *out = r;
    return 0;
}

void vf_recorder_free(vf_recorder *r) {
    uint16_t i;
    if (!r) return;
    for (i = 0; i < VF_MAX_LOGS; i++) logw_free(r->logs[i]);
    free(r);
}

static int check(vf_recorder *r, int rc) {
    if (rc == VFFS_EREADONLY) r->read_only = 1;
    return rc;
}

static int writable_log(vf_recorder *r, uint16_t log) {
    if (r->read_only)
        return vf_err(VFFS_EREADONLY, "device is write-protected (card end of life?); volume is read-only");
    if (log >= r->nlogs) return vf_err(VFFS_EINVAL, "invalid argument: no log %u", (unsigned)log);
    return 0;
}

int vf_recorder_set_stream(vf_recorder *r, uint16_t log, uint8_t id, const vf_sinfo *si) {
    int rc = writable_log(r, log);
    if (rc) return rc;
    return check(r, logw_set_stream(r->logs[log], r->vol->dev, id, si));
}

int vf_recorder_append(vf_recorder *r, uint16_t log, uint8_t stream_id, uint8_t ftype, int64_t pts, int64_t dts,
                       int64_t wall_ns, const uint8_t *data, size_t len, vf_recref *ref) {
    vf_recref dummy;
    int rc = writable_log(r, log);
    if (rc) return rc;
    return check(r, logw_append(r->logs[log], r->vol->dev, stream_id, ftype, pts, dts, wall_ns, data, len,
                                ref ? ref : &dummy));
}

int vf_recorder_commit(vf_recorder *r) {
    vf_dev *d = r->vol->dev;
    uint16_t i;
    int rc = 0;
    if (r->read_only)
        return vf_err(VFFS_EREADONLY, "device is write-protected (card end of life?); volume is read-only");
    for (i = 0; i < r->nlogs && !rc; i++) rc = commit_prepare(r->logs[i], d);
    if (!rc && (rc = d->ops->flush(d)) != 0) rc = vf_io(rc, "flush");
    for (i = 0; i < r->nlogs && !rc; i++) {
        r->logs[i]->stats.commits++;
        rc = write_summaries(r->logs[i], d);
    }
    return check(r, rc);
}

int vf_recorder_close(vf_recorder *r) {
    int rc;
    if (!r) return 0;
    rc = vf_recorder_commit(r);
    if (!rc && (rc = r->vol->dev->ops->flush(r->vol->dev)) != 0) rc = vf_io(rc, "flush");
    vf_recorder_free(r);
    return rc;
}

void vf_recorder_total_stats(const vf_recorder *r, vf_wstats *t) {
    uint16_t i;
    memset(t, 0, sizeof *t);
    for (i = 0; i < r->nlogs; i++) {
        const vf_wstats *s = &r->logs[i]->stats;
        t->payload_bytes += s->payload_bytes;
        t->device_bytes += s->device_bytes;
        t->pad_bytes += s->pad_bytes;
        t->frames += s->frames;
        if (s->commits > t->commits) t->commits = s->commits;
        t->segments_closed += s->segments_closed;
        t->abandoned_segments += s->abandoned_segments;
        t->dropped_bytes += s->dropped_bytes;
    }
}

int vf_recorder_position(const vf_recorder *r, uint16_t log, vf_logpos *p) {
    const logw *w;
    if (log >= r->nlogs) return VFFS_EINVAL;
    w = r->logs[log];
    p->has_open = w->has_seg;
    p->open_idx = w->has_seg ? w->seg.idx : 0;
    p->open_seq = w->has_seg ? w->seg.seq : 0;
    p->offset = w->has_seg ? w->seg.off : 0;
    p->next_idx = w->next_idx;
    p->next_seq = w->next_seq;
    p->epoch = w->clock_epoch;
    return 0;
}

int vf_recorder_read_only(const vf_recorder *r) { return r->read_only; }
