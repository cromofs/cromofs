/* Sequential log reading with fragment reassembly (§3.4, §9); port of
 * reader.rs. SPDX-License-Identifier: MIT OR Apache-2.0 */

#include <stdlib.h>

#include "vffs_int.h"

int vf_pos_cmp(vf_pos a, vf_pos b) {
    if (a.seg_seq != b.seg_seq) return a.seg_seq < b.seg_seq ? -1 : 1;
    if (a.offset != b.offset) return a.offset < b.offset ? -1 : 1;
    if (a.seg_idx != b.seg_idx) return a.seg_idx < b.seg_idx ? -1 : 1;
    return 0;
}

void vf_seginfo_of(vf_seginfo *s, uint32_t idx, const vf_seghdr *h) {
    s->idx = idx;
    s->seq = h->seg_seq;
    s->epoch = h->epoch;
    s->t_first = h->t_first;
    s->crc = h->crc;
}

/* Live segments in write order: walk the ring from just after the head,
 * keeping current headers whose seq strictly increases and lies in the
 * live window (head_seq - nsegs, head_seq]. */
int vf_live_segments(const vf_vol *v, uint16_t log, vf_seginfo **out, size_t *nout) {
    uint32_t n, k, hidx;
    vf_seghdr head, h;
    uint64_t oldest;
    vf_seginfo *a = NULL;
    size_t na = 0, cap = 0;
    int rc;
    *out = NULL;
    *nout = 0;
    if (log >= v->sb.nlogs) return vf_err(VFFS_EINVAL, "no log %u", (unsigned)log);
    n = v->sb.logs[log].nsegs;
    rc = vf_find_head(v, log, &hidx, &head);
    if (rc <= 0) return rc;
    oldest = head.seg_seq > (uint64_t)n - 1 ? head.seg_seq - ((uint64_t)n - 1) : 0;
    for (k = 1; k <= n; k++) {
        uint32_t i = (uint32_t)(((uint64_t)hidx + k) % n);
        if ((rc = vf_probe(v, log, i, &h)) < 0) {
            free(a);
            return rc;
        }
        if (rc == VF_PROBE_CUR && h.seg_seq >= oldest && h.seg_seq <= head.seg_seq &&
            (na == 0 || h.seg_seq > a[na - 1].seq)) {
            vf_seginfo *g = vf_grow(a, &cap, na + 1, sizeof *a);
            if (!g) {
                free(a);
                return vf_oom();
            }
            a = g;
            vf_seginfo_of(&a[na++], i, &h);
        }
    }
    *out = a;
    *nout = na;
    return 0;
}

/* ------------------------------------------------------------------------
 * Loaded segments and the cache
 * ---------------------------------------------------------------------- */

void vf_lseg_unref(vf_lseg *s) {
    if (!s || --s->refs > 0) return;
    free(s->data);
    vf_scan_free(&s->scan);
    free(s->epochs);
    free(s);
}

int vf_load_segment(const vf_vol *v, uint16_t log, uint32_t idx, uint64_t seq, vf_lseg **out) {
    vf_lseg *s;
    vf_seghdr h;
    uint32_t e;
    int64_t prev;
    size_t i;
    int rc;
    if (log >= v->sb.nlogs || idx >= v->sb.logs[log].nsegs) return 0; /* as unreadable */
    s = calloc(1, sizeof *s);
    if (!s) return vf_oom();
    s->data = malloc(v->sb.seg_size);
    if (!s->data) {
        free(s);
        return vf_oom();
    }
    s->refs = 1;
    s->log = log;
    s->idx = idx;
    s->seq = seq;
    if (vf_read_segment(v, log, idx, s->data) != 0 || vf_seghdr_decode(s->data, VF_BLOCK, &h) != 0 ||
        memcmp(h.vol_uuid, v->sb.vol_uuid, 16) != 0 || h.log_id != log || h.seg_idx != idx || h.seg_seq != seq) {
        vf_lseg_unref(s);
        return 0;
    }
    if ((rc = vf_scan_segment(s->data, v->sb.seg_size, seq, &s->scan)) != 0) {
        vf_lseg_unref(s);
        return rc;
    }
    s->epochs = malloc((s->scan.n ? s->scan.n : 1) * sizeof *s->epochs);
    if (!s->epochs) {
        vf_lseg_unref(s);
        return vf_oom();
    }
    /* Epoch of each record: t_key decreases exactly when the epoch increments (§8). */
    e = h.epoch;
    prev = h.t_first;
    for (i = 0; i < s->scan.n; i++) {
        if (s->scan.recs[i].hdr.t_key < prev) e++;
        prev = s->scan.recs[i].hdr.t_key;
        s->epochs[i] = e;
    }
    *out = s;
    return 1;
}

typedef struct {
    uint16_t log;
    uint32_t idx;
    uint64_t seq;
    vf_lseg *seg;
} cache_ent;

/* A small LRU of loaded segments, most recent first, keyed by (log, idx, seq). */
struct vf_cache {
    size_t cap, n;
    cache_ent *e;
};

vf_cache *vf_cache_new(size_t cap) {
    vf_cache *c = calloc(1, sizeof *c);
    if (!c) return NULL;
    c->cap = cap ? cap : 1;
    c->e = calloc(c->cap + 1, sizeof *c->e);
    if (!c->e) {
        free(c);
        return NULL;
    }
    return c;
}

void vf_cache_free(vf_cache *c) {
    size_t i;
    if (!c) return;
    for (i = 0; i < c->n; i++) vf_lseg_unref(c->e[i].seg);
    free(c->e);
    free(c);
}

void vf_cache_evict(vf_cache *c, uint16_t log, uint32_t idx, uint64_t seq) {
    size_t i, k;
    for (i = k = 0; i < c->n; i++) {
        if (c->e[i].log == log && c->e[i].idx == idx && c->e[i].seq == seq)
            vf_lseg_unref(c->e[i].seg);
        else
            c->e[k++] = c->e[i];
    }
    c->n = k;
}

int vf_load_cached(const vf_vol *v, vf_cache *c, uint16_t log, uint32_t idx, uint64_t seq, vf_lseg **out) {
    size_t i;
    cache_ent hit;
    int rc;
    if (!c) return vf_load_segment(v, log, idx, seq, out);
    for (i = 0; i < c->n; i++) {
        if (c->e[i].log == log && c->e[i].idx == idx && c->e[i].seq == seq) {
            hit = c->e[i];
            memmove(c->e + 1, c->e, i * sizeof *c->e);
            c->e[0] = hit;
            hit.seg->refs++;
            *out = hit.seg;
            return 1;
        }
    }
    if ((rc = vf_load_segment(v, log, idx, seq, out)) != 1) return rc;
    memmove(c->e + 1, c->e, c->n * sizeof *c->e);
    c->e[0].log = log;
    c->e[0].idx = idx;
    c->e[0].seq = seq;
    c->e[0].seg = *out;
    (*out)->refs++;
    if (++c->n > c->cap) vf_lseg_unref(c->e[--c->n].seg);
    return 1;
}

/* ------------------------------------------------------------------------
 * Frame iterator
 * ---------------------------------------------------------------------- */

void vf_frame_free(vf_frame *f) { vf_buf_free(&f->data); }

void vf_fiter_init(vf_fiter *it, const vf_vol *v, uint16_t log, vf_segref *segs, size_t n, uint32_t start_offset,
                   vf_cache *cache) {
    memset(it, 0, sizeof *it);
    it->vol = v;
    it->log = log;
    it->segs = segs;
    it->nsegs = n;
    it->cache = cache;
    it->first_data = 1;
    it->start_offset = start_offset;
}

void vf_fiter_free(vf_fiter *it) {
    free(it->segs);
    it->segs = NULL;
    vf_lseg_unref(it->cur);
    it->cur = NULL;
    vf_frame_free(&it->pending);
}

/* 1 = a segment is loaded, 0 = no more, < 0 = error. */
static int advance_seg(vf_fiter *it) {
    vf_lseg_unref(it->cur);
    it->cur = NULL;
    while (it->next_seg < it->nsegs) {
        vf_segref sr = it->segs[it->next_seg];
        int first = it->next_seg == 0, rc;
        vf_lseg *s;
        it->next_seg++;
        rc = vf_load_cached(it->vol, it->cache, it->log, sr.idx, sr.seq, &s);
        if (rc < 0) return rc;
        if (rc == 1) {
            size_t r = 0;
            if (first && it->start_offset > 0)
                while (r < s->scan.n && s->scan.recs[r].offset < it->start_offset) r++;
            it->rec = r;
            it->first_data = r == 0; /* starting mid-segment: no continuation can follow */
            it->cur = s;
            return 1;
        }
        it->holes++;
        it->has_pending = 0;
    }
    return 0;
}

static void swap_frames(vf_frame *a, vf_frame *b) {
    vf_frame t = *a;
    *a = *b;
    *b = t;
}

int vf_fiter_next(vf_fiter *it, vf_frame *out) {
    for (;;) {
        const vf_lseg *s;
        const vf_scanrec *r;
        const vf_rechdr *h;
        const uint8_t *payload;
        unsigned frag;
        int is_first_data, rc;
        uint32_t epoch;
        while (!it->cur || it->rec >= it->cur->scan.n) {
            if ((rc = advance_seg(it)) <= 0) return rc;
        }
        s = it->cur;
        r = &s->scan.recs[it->rec];
        epoch = s->epochs[it->rec];
        it->rec++;
        h = &r->hdr;
        if (VF_IS_META(h->ftype)) continue;
        payload = s->data + r->offset + VF_REC_HDR;
        frag = h->flags & VF_FRAG_MASK;
        is_first_data = it->first_data;
        it->first_data = 0;
        if (frag == 0 || frag == VF_FRAG_FIRST) {
            vf_frame *f = frag == 0 ? out : &it->pending;
            it->has_pending = 0;
            f->stream_id = h->stream_id;
            f->ftype = h->ftype;
            f->pts = h->pts;
            f->dts = h->dts;
            f->t_key = h->t_key;
            f->epoch = epoch;
            f->clock_discont = (h->flags & VF_CLOCK_DISCONT) != 0;
            f->seg_seq = s->seq;
            f->seg_idx = s->idx;
            f->offset = r->offset;
            f->data.len = 0;
            if ((rc = vf_buf_put(&f->data, payload, h->len)) != 0) return rc;
            if (frag == 0) return 1;
            it->has_pending = 1;
            it->pending_total = h->total_len;
            it->pending_seq = s->seq;
            continue;
        }
        /* Continuation: the first data record of the very next segment. */
        if (!(it->has_pending && is_first_data && it->pending_seq + 1 == s->seq &&
              it->pending.stream_id == h->stream_id && it->pending.pts == h->pts &&
              it->pending_total == h->total_len)) {
            it->has_pending = 0;
            continue;
        }
        if ((rc = vf_buf_put(&it->pending.data, payload, h->len)) != 0) return rc;
        if (frag == VF_FRAG_LAST) {
            it->has_pending = 0;
            if (it->pending.data.len == it->pending_total) {
                swap_frames(out, &it->pending);
                return 1;
            }
        } else {
            it->pending_seq = s->seq;
        }
    }
}
