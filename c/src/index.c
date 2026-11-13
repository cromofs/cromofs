/* Segment index and time-based reading (§7.4, §7.5, §8, §9); port of
 * index.rs. SPDX-License-Identifier: MIT OR Apache-2.0
 *
 * The index holds one small entry per live segment, from headers and
 * summaries (or directories). A segment is scanned only when its summary
 * can't answer: the head, segments where the clock epoch changes, and the
 * first segment of a span. The index is a snapshot; every read re-validates
 * seg_seq, so segments reclaimed since the build read as holes. */

#include <stdlib.h>

#include "vffs_int.h"

/* The oldest live segments are always probed, never taken from a directory. */
#define DIR_UNTRUSTED_OLDEST ((uint64_t)VF_VERIFY_WINDOW + 2)

typedef struct {
    uint64_t seq;
    uint32_t epoch;
    int64_t t_first;
    uint32_t hdr_crc;
    int has_summary;
    int64_t t_last;
    uint32_t epoch_last;
    int truncated;
} segfacts;

void vf_index_free(vf_index *ix) {
    size_t i;
    for (i = 0; i < ix->n; i++) free(ix->ranges[i].r);
    free(ix->e);
    free(ix->ranges);
    free(ix->spans);
    memset(ix, 0, sizeof *ix);
}

static int add_ranges(vf_index *ix, size_t i, const vf_tranges *r) {
    size_t k;
    for (k = 0; k < r->n; k++) {
        const vf_trange *t = &r->r[k];
        vf_span *s = ix->nspans ? &ix->spans[ix->nspans - 1] : NULL;
        if (s && s->epoch == t->epoch) {
            s->last = i;
            if (t->b > s->t_end) s->t_end = t->b;
        } else {
            vf_span *g = vf_grow(ix->spans, &ix->capspans, ix->nspans + 1, sizeof *ix->spans);
            if (!g) return vf_oom();
            ix->spans = g;
            s = &ix->spans[ix->nspans++];
            s->epoch = t->epoch;
            s->first = s->last = i;
            s->t_start = t->a;
            s->t_end = t->b;
        }
    }
    return 0;
}

static int rebuild_spans(vf_index *ix) {
    size_t i;
    int rc;
    ix->nspans = 0;
    for (i = 0; i < ix->n; i++)
        if ((rc = add_ranges(ix, i, &ix->ranges[i])) != 0) return rc;
    return 0;
}

/* Insert entry `e` with ranges `r` (ownership taken) at position `at`. */
static int insert_entry(vf_index *ix, size_t at, const vf_segentry *e, vf_tranges r) {
    size_t cap = ix->cap;
    void *g = vf_grow(ix->e, &cap, ix->n + 1, sizeof *ix->e);
    if (!g) {
        free(r.r);
        return vf_oom();
    }
    ix->e = g;
    cap = ix->cap;
    g = vf_grow(ix->ranges, &cap, ix->n + 1, sizeof *ix->ranges);
    if (!g) {
        free(r.r);
        return vf_oom();
    }
    ix->ranges = g;
    ix->cap = cap;
    memmove(ix->e + at + 1, ix->e + at, (ix->n - at) * sizeof *ix->e);
    memmove(ix->ranges + at + 1, ix->ranges + at, (ix->n - at) * sizeof *ix->ranges);
    ix->e[at] = *e;
    ix->ranges[at] = r;
    ix->n++;
    return 0;
}

static void remove_entries(vf_index *ix, size_t at, size_t k) {
    size_t i;
    for (i = at; i < at + k; i++) free(ix->ranges[i].r);
    memmove(ix->e + at, ix->e + at + k, (ix->n - at - k) * sizeof *ix->e);
    memmove(ix->ranges + at, ix->ranges + at + k, (ix->n - at - k) * sizeof *ix->ranges);
    ix->n -= k;
}

static int push_range(vf_tranges *r, size_t *cap, uint32_t e, int64_t a, int64_t b) {
    vf_trange *g = vf_grow(r->r, cap, r->n + 1, sizeof *r->r);
    if (!g) return vf_oom();
    r->r = g;
    g[r->n].epoch = e;
    g[r->n].a = a;
    g[r->n].b = b;
    r->n++;
    return 0;
}

static void seg_facts(const vf_vol *v, uint16_t log, const vf_seginfo *h, segfacts *f) {
    vf_summary s;
    f->seq = h->seq;
    f->epoch = h->epoch;
    f->t_first = h->t_first;
    f->hdr_crc = h->crc;
    f->has_summary = vf_read_summary(v, log, h->idx, h->seq, h->crc, &s) == 1;
    if (f->has_summary) {
        f->t_last = s.t_last;
        f->epoch_last = s.epoch_last;
        f->truncated = (s.flags & VF_SUM_TRUNCATED) != 0;
    }
}

/* Index entry and per-epoch time ranges for one segment, from its facts or
 * by scanning it. `starts_span`: a segment starting in its epoch would start
 * a new span. 1 = entry, 0 = unreadable (skipped), < 0 = error. */
static int index_facts(const vf_vol *v, uint16_t log, uint32_t idx, const segfacts *f, int starts_span,
                       vf_segentry *e, vf_tranges *r) {
    size_t cap = 0, i;
    vf_lseg *seg;
    int rc;
    r->r = NULL;
    r->n = 0;
    memset(e, 0, sizeof *e);
    e->idx = idx;
    e->seq = f->seq;
    e->hdr_crc = f->hdr_crc;
    /* A summary describes a single-epoch segment, except that t_first is only
     * a lower bound: scan the segment that starts an epoch span. */
    if (f->has_summary && f->epoch == f->epoch_last && f->t_first != INT64_MIN && !starts_span) {
        if ((rc = push_range(r, &cap, f->epoch, f->t_first, f->t_last)) != 0) return rc;
        e->epoch = f->epoch;
        e->epoch_last = f->epoch_last;
        e->t_first = f->t_first;
        e->t_last = f->t_last;
        e->has_summary = 1;
        e->summary_usable = !f->truncated;
        return 1;
    }
    if ((rc = vf_load_segment(v, log, idx, f->seq, &seg)) != 1) return rc;
    for (i = 0; i < seg->scan.n; i++) {
        int64_t t = seg->scan.recs[i].hdr.t_key;
        uint32_t ep = seg->epochs[i];
        if (t == INT64_MIN) continue;
        if (r->n && r->r[r->n - 1].epoch == ep) {
            r->r[r->n - 1].b = t;
        } else if ((rc = push_range(r, &cap, ep, t, t)) != 0) {
            vf_lseg_unref(seg);
            free(r->r);
            return rc;
        }
    }
    e->epoch = seg->scan.n ? seg->epochs[0] : f->epoch;
    e->epoch_last = seg->scan.n ? seg->epochs[seg->scan.n - 1] : f->epoch;
    e->t_first = r->n ? r->r[0].a : INT64_MIN;
    e->t_last = r->n ? r->r[r->n - 1].b : INT64_MIN;
    e->has_summary = f->has_summary;
    e->summary_usable = 0; /* summary RAPs carry no epoch; scan multi-epoch segments */
    vf_lseg_unref(seg);
    return 1;
}

static int push_facts(const vf_vol *v, vf_index *ix, uint32_t idx, const segfacts *f) {
    vf_segentry e;
    vf_tranges r;
    int starts = !ix->nspans || ix->spans[ix->nspans - 1].epoch != f->epoch;
    int rc = index_facts(v, ix->log, idx, f, starts, &e, &r);
    if (rc != 1) return rc;
    if ((rc = insert_entry(ix, ix->n, &e, r)) != 0) return rc;
    return add_ranges(ix, ix->n - 1, &ix->ranges[ix->n - 1]);
}

static int push(const vf_vol *v, vf_index *ix, const vf_seginfo *h) {
    segfacts f;
    seg_facts(v, ix->log, h, &f);
    return push_facts(v, ix, h->idx, &f);
}

int vf_index_build_by_probing(const vf_vol *v, uint16_t log, vf_index *ix) {
    vf_seginfo *live;
    size_t n, i;
    int rc;
    memset(ix, 0, sizeof *ix);
    ix->log = log;
    if ((rc = vf_live_segments(v, log, &live, &n)) != 0) return rc;
    for (i = 0; i < n && !rc; i++) rc = push(v, ix, &live[i]);
    free(live);
    if (rc) vf_index_free(ix);
    return rc;
}

/* Same result as probing, reading one directory per dir_every segments. */
static int build_from_dirs(const vf_vol *v, uint16_t log, uint32_t head_idx, const vf_seghdr *head, vf_index *ix) {
    uint64_t n = v->sb.logs[log].nsegs, head_seq = head->seg_seq, every = head->dir_every;
    uint64_t oldest = head_seq > n - 1 ? head_seq - (n - 1) : 0, trust_from, s0, s, seq, nlive, ndirs;
    vf_dirent *listed = NULL, *ents = NULL;
    uint8_t *is_listed = NULL, *has_hdr = NULL;
    vf_seginfo *hdrs = NULL;
    int rc = 0;
#define IDX_OF(q) ((uint32_t)(((uint64_t)head_idx + n - (head_seq - (q)) % n) % n))
    if (oldest < 1) oldest = 1;
    trust_from = oldest + DIR_UNTRUSTED_OLDEST;
    nlive = head_seq - oldest + 1;
    s0 = (oldest + every - 1) / every * every;
    ndirs = s0 <= head_seq ? (head_seq - s0) / every + 1 : 0;
    listed = malloc((size_t)nlive * sizeof *listed);
    is_listed = calloc((size_t)nlive, 1);
    hdrs = malloc((size_t)(ndirs ? ndirs : 1) * sizeof *hdrs);
    has_hdr = calloc((size_t)(ndirs ? ndirs : 1), 1);
    ents = malloc(VF_MAX_DIR * sizeof *ents);
    if (!listed || !is_listed || !hdrs || !has_hdr || !ents) {
        rc = vf_oom();
        goto out;
    }
    for (s = s0; s <= head_seq; s += every) {
        vf_seghdr h;
        size_t ne = 0, k;
        int has_ents;
        rc = vf_read_dir(v, log, IDX_OF(s), s, (size_t)every, &h, ents, &ne, &has_ents);
        if (rc < 0) goto out;
        if (rc == 0) continue;
        rc = 0;
        if (has_ents)
            for (k = 0; k < ne; k++) {
                const vf_dirent *e = &ents[k];
                if (e->seg_seq >= trust_from && e->seg_seq < s && IDX_OF(e->seg_seq) == e->seg_idx) {
                    listed[e->seg_seq - oldest] = *e;
                    is_listed[e->seg_seq - oldest] = 1;
                }
            }
        vf_seginfo_of(&hdrs[(s - s0) / every], IDX_OF(s), &h);
        has_hdr[(s - s0) / every] = 1;
    }
    for (seq = oldest; seq <= head_seq && !rc; seq++) {
        uint32_t idx = IDX_OF(seq);
        vf_seginfo hi;
        int have = 0;
        if (is_listed[seq - oldest]) {
            const vf_dirent *e = &listed[seq - oldest];
            segfacts f;
            f.seq = seq;
            f.epoch = e->epoch;
            f.t_first = e->t_first;
            f.hdr_crc = e->hdr_crc;
            f.has_summary = 1;
            f.t_last = e->t_last;
            f.epoch_last = e->epoch_last;
            f.truncated = (e->sum_flags & VF_SUM_TRUNCATED) != 0;
            rc = push_facts(v, ix, idx, &f);
            continue;
        }
        if (seq >= s0 && (seq - s0) % every == 0 && has_hdr[(seq - s0) / every]) {
            hi = hdrs[(seq - s0) / every];
            have = 1;
        } else if (seq == head_seq) {
            vf_seginfo_of(&hi, idx, head);
            have = 1;
        } else {
            vf_seghdr h;
            int p = vf_probe(v, log, idx, &h);
            if (p < 0) {
                rc = p;
                break;
            }
            if (p == VF_PROBE_CUR && h.seg_seq == seq) {
                vf_seginfo_of(&hi, idx, &h);
                have = 1;
            }
        }
        if (have) rc = push(v, ix, &hi);
    }
#undef IDX_OF
out:
    free(listed);
    free(is_listed);
    free(hdrs);
    free(has_hdr);
    free(ents);
    return rc;
}

int vf_index_build(const vf_vol *v, uint16_t log, vf_index *ix) {
    uint32_t hidx;
    vf_seghdr head;
    int rc = vf_find_head(v, log, &hidx, &head);
    if (rc < 0) return rc;
    if (rc == 1 && head.dir_every > 0) {
        memset(ix, 0, sizeof *ix);
        ix->log = log;
        if ((rc = build_from_dirs(v, log, hidx, &head, ix)) != 0) vf_index_free(ix);
        return rc;
    }
    return vf_index_build_by_probing(v, log, ix);
}

/* ------------------------------------------------------------------------
 * Refresh
 * ---------------------------------------------------------------------- */

typedef struct {
    vf_segref *r;
    size_t n, cap;
} reflist;

static int note(reflist *l, uint32_t idx, uint64_t seq) {
    vf_segref *g = vf_grow(l->r, &l->cap, l->n + 1, sizeof *l->r);
    if (!g) return vf_oom();
    l->r = g;
    g[l->n].idx = idx;
    g[l->n].seq = seq;
    l->n++;
    return 0;
}

/* Rebuild from scratch, noting every old entry as changed. */
static int fresh(const vf_vol *v, vf_index *ix, reflist *changed) {
    vf_index nx;
    size_t i;
    int rc = vf_index_build(v, ix->log, &nx);
    if (rc) return rc;
    for (i = 0; i < ix->n && !rc; i++) rc = note(changed, ix->e[i].idx, ix->e[i].seq);
    vf_index_free(ix);
    *ix = nx;
    return rc;
}

/* Bring the index up to date, re-reading only what changed; equals a fresh
 * build. Collects the (idx, seq) of entries dropped or re-indexed. */
static int index_refresh(const vf_vol *v, vf_index *ix, reflist *changed) {
    uint32_t n = v->sb.logs[ix->log].nsegs, hidx, j;
    vf_seghdr head, h;
    uint64_t head_seq, oldest, last_seq;
    size_t k = 0, i;
    int rc = vf_find_head(v, ix->log, &hidx, &head);
    if (rc < 0) return rc;
    if (rc == 0) return fresh(v, ix, changed);
    head_seq = head.seg_seq;
    oldest = head_seq > (uint64_t)n - 1 ? head_seq - ((uint64_t)n - 1) : 0;
    if (!ix->n || ix->e[ix->n - 1].seq > head_seq || ix->e[ix->n - 1].seq < oldest) return fresh(v, ix, changed);
    /* Ring tail: entries reclaimed since the last refresh. */
    while (k < ix->n && ix->e[k].seq < oldest) k++;
    for (i = 0; i < k; i++)
        if ((rc = note(changed, ix->e[i].idx, ix->e[i].seq)) != 0) return rc;
    remove_entries(ix, 0, k);
    /* The new first entry starts a span: it must be scanned (exact t_first). */
    if (k > 0) {
        while (ix->n) {
            vf_segentry e = ix->e[0], ne;
            vf_tranges r;
            int p = vf_probe(v, ix->log, e.idx, &h), cur = 0;
            if (p < 0) return p;
            cur = p == VF_PROBE_CUR && h.seg_seq == e.seq;
            remove_entries(ix, 0, 1);
            if ((rc = note(changed, e.idx, e.seq)) != 0) return rc;
            if (cur) {
                segfacts f;
                vf_seginfo si;
                vf_seginfo_of(&si, e.idx, &h);
                seg_facts(v, ix->log, &si, &f);
                rc = index_facts(v, ix->log, e.idx, &f, 1, &ne, &r);
                if (rc < 0) return rc;
                if (rc == 1) {
                    if ((rc = insert_entry(ix, 0, &ne, r)) != 0) return rc;
                    break;
                }
            }
        }
    }
    /* Trailing entries without a summary may have grown. */
    while (ix->n && !ix->e[ix->n - 1].has_summary) {
        if ((rc = note(changed, ix->e[ix->n - 1].idx, ix->e[ix->n - 1].seq)) != 0) return rc;
        remove_entries(ix, ix->n - 1, 1);
    }
    if (!ix->n) return fresh(v, ix, changed);
    if ((rc = rebuild_spans(ix)) != 0) return rc;
    /* New segments, in ring order up to the head (as live_segments). */
    last_seq = ix->e[ix->n - 1].seq;
    j = ix->e[ix->n - 1].idx;
    while (j != hidx) {
        j = (j + 1) % n;
        if ((rc = vf_probe(v, ix->log, j, &h)) < 0) return rc;
        if (rc == VF_PROBE_CUR && h.seg_seq > last_seq && h.seg_seq <= head_seq) {
            vf_seginfo si;
            last_seq = h.seg_seq;
            vf_seginfo_of(&si, j, &h);
            if ((rc = push(v, ix, &si)) != 0) return rc;
        }
    }
    return 0;
}

static int entry_eq(const vf_segentry *a, const vf_segentry *b) {
    return a->idx == b->idx && a->seq == b->seq && a->epoch == b->epoch && a->epoch_last == b->epoch_last &&
           a->t_first == b->t_first && a->t_last == b->t_last && a->has_summary == b->has_summary &&
           a->summary_usable == b->summary_usable && a->hdr_crc == b->hdr_crc;
}

/* ------------------------------------------------------------------------
 * Log reader
 * ---------------------------------------------------------------------- */

int vf_lreader_open(const vf_vol *v, uint16_t log, vf_cache *cache, vf_lreader **out) {
    vf_lreader *r = calloc(1, sizeof *r);
    int rc;
    if (!r) return vf_oom();
    r->vol = v;
    r->cache = cache;
    if ((rc = vf_index_build(v, log, &r->ix)) != 0) {
        free(r);
        return rc;
    }
    *out = r;
    return 0;
}

void vf_lreader_free(vf_lreader *r) {
    if (!r) return;
    vf_index_free(&r->ix);
    free(r);
}

int vf_lreader_refresh(vf_lreader *r) {
    vf_segentry bf = {0}, bl = {0}, af = {0}, al = {0};
    size_t bn = r->ix.n, i;
    reflist ch = {NULL, 0, 0};
    int rc;
    if (bn) {
        bf = r->ix.e[0];
        bl = r->ix.e[bn - 1];
    }
    rc = index_refresh(r->vol, &r->ix, &ch);
    if (rc) {
        free(ch.r);
        return rc;
    }
    if (r->cache)
        for (i = 0; i < ch.n; i++) vf_cache_evict(r->cache, r->ix.log, ch.r[i].idx, ch.r[i].seq);
    free(ch.r);
    if (r->ix.n) {
        af = r->ix.e[0];
        al = r->ix.e[r->ix.n - 1];
    }
    return !(bn == r->ix.n && (!bn || (entry_eq(&bf, &af) && entry_eq(&bl, &al))));
}

/* Entry holding seq: 1 with *i, or 0 with *i = insertion point. */
static int entry_for(const vf_index *ix, uint64_t seq, size_t *i) {
    size_t lo = 0, hi = ix->n;
    while (lo < hi) {
        size_t mid = lo + (hi - lo) / 2;
        if (ix->e[mid].seq < seq)
            lo = mid + 1;
        else if (ix->e[mid].seq > seq)
            hi = mid;
        else {
            *i = mid;
            return 1;
        }
    }
    *i = lo;
    return 0;
}

/* Segment list from entry i onward (malloc'd). */
static int segs_from(const vf_index *ix, size_t i, size_t end, vf_segref **out, size_t *n) {
    size_t k;
    *out = NULL;
    *n = end > i ? end - i : 0;
    if (!*n) return 0;
    *out = malloc(*n * sizeof **out);
    if (!*out) return vf_oom();
    for (k = 0; k < *n; k++) {
        (*out)[k].idx = ix->e[i + k].idx;
        (*out)[k].seq = ix->e[i + k].seq;
    }
    return 0;
}

int vf_seg_raps(const vf_lreader *r, size_t i, vf_rap **out, size_t *nout) {
    const vf_segentry *e = &r->ix.e[i];
    vf_rap *a = NULL;
    size_t n = 0, cap = 0, k;
    int rc;
    *out = NULL;
    *nout = 0;
    if (e->summary_usable) {
        vf_summary *s = malloc(sizeof *s);
        if (!s) return vf_oom();
        if (vf_read_summary(r->vol, r->ix.log, e->idx, e->seq, e->hdr_crc, s) == 1) {
            if (s->nraps && !(a = malloc(s->nraps * sizeof *a))) {
                free(s);
                return vf_oom();
            }
            for (k = 0; k < s->nraps; k++) {
                a[k].pos.seg_seq = e->seq;
                a[k].pos.seg_idx = e->idx;
                a[k].pos.offset = s->raps[k].offset;
                a[k].stream_id = s->raps[k].stream_id;
                a[k].ftype = s->raps[k].ftype;
                a[k].pts = s->raps[k].pts;
                a[k].t_key = s->raps[k].t_key;
                a[k].epoch = e->epoch;
            }
            *out = a;
            *nout = s->nraps;
            free(s);
            return 0;
        }
        free(s);
    }
    {
        vf_lseg *seg;
        if ((rc = vf_load_cached(r->vol, r->cache, r->ix.log, e->idx, e->seq, &seg)) != 1) return rc;
        for (k = 0; k < seg->scan.n; k++) {
            const vf_scanrec *sr = &seg->scan.recs[k];
            vf_rap *g;
            if (!vf_rec_is_start(&sr->hdr) || !VF_IS_RAP(sr->hdr.ftype)) continue;
            g = vf_grow(a, &cap, n + 1, sizeof *a);
            if (!g) {
                free(a);
                vf_lseg_unref(seg);
                return vf_oom();
            }
            a = g;
            a[n].pos.seg_seq = e->seq;
            a[n].pos.seg_idx = e->idx;
            a[n].pos.offset = sr->offset;
            a[n].stream_id = sr->hdr.stream_id;
            a[n].ftype = sr->hdr.ftype;
            a[n].pts = sr->hdr.pts;
            a[n].t_key = sr->hdr.t_key;
            a[n].epoch = seg->epochs[k];
            n++;
        }
        vf_lseg_unref(seg);
    }
    *out = a;
    *nout = n;
    return 0;
}

void vf_raps(const vf_lreader *r, uint8_t stream, vf_pos from, int dir, int inclusive, vf_rapiter *it) {
    size_t i;
    int exact = entry_for(&r->ix, from.seg_seq, &i);
    memset(it, 0, sizeof *it);
    it->r = r;
    it->stream = stream;
    it->dir = dir;
    /* Not live (reclaimed or a hole): start at the neighbouring entry. */
    it->next = exact ? (ptrdiff_t)i : dir == VF_FORWARD ? (ptrdiff_t)i : (ptrdiff_t)i - 1;
    it->has_from = exact;
    it->from = from;
    it->incl = inclusive;
}

int vf_rapiter_next(vf_rapiter *it, vf_rap *out) {
    for (;;) {
        vf_rap *v;
        size_t n, k, m;
        int rc;
        if (it->nbuf) {
            *out = it->buf[--it->nbuf];
            return 1;
        }
        if (it->next < 0 || (size_t)it->next >= it->r->ix.n) return 0;
        rc = vf_seg_raps(it->r, (size_t)it->next, &v, &n);
        if (rc) return rc;
        it->next += it->dir == VF_FORWARD ? 1 : -1;
        for (k = m = 0; k < n; k++) {
            int keep = v[k].stream_id == it->stream;
            if (keep && it->has_from) {
                uint32_t o = v[k].pos.offset, p = it->from.offset;
                keep = it->dir == VF_FORWARD ? (o > p || (it->incl && o == p)) : (o < p || (it->incl && o == p));
            }
            if (keep) v[m++] = v[k];
        }
        it->has_from = 0;
        if (it->dir == VF_FORWARD)
            for (k = 0; k < m / 2; k++) {
                vf_rap t = v[k];
                v[k] = v[m - 1 - k];
                v[m - 1 - k] = t;
            }
        free(it->buf);
        it->buf = v;
        it->nbuf = m;
        it->cap = n;
    }
}

void vf_rapiter_free(vf_rapiter *it) {
    free(it->buf);
    it->buf = NULL;
    it->nbuf = 0;
}

int vf_key_for(const vf_lreader *r, const vf_rap *rap, vf_rap *key) {
    vf_rapiter it;
    int rc;
    if (rap->ftype == VF_KEY) {
        *key = *rap;
        return 1;
    }
    vf_raps(r, rap->stream_id, rap->pos, VF_BACKWARD, 0, &it);
    while ((rc = vf_rapiter_next(&it, key)) == 1)
        if (key->ftype == VF_KEY) break;
    vf_rapiter_free(&it);
    return rc;
}

int vf_frames_from(const vf_lreader *r, vf_pos pos, vf_fiter *it) {
    size_t i, n;
    vf_segref *segs;
    int exact = entry_for(&r->ix, pos.seg_seq, &i), rc;
    if ((rc = segs_from(&r->ix, i, r->ix.n, &segs, &n)) != 0) return rc;
    vf_fiter_init(it, r->vol, r->ix.log, segs, n, exact ? pos.offset : 0, r->cache);
    return 0;
}

int vf_frames_at_time(const vf_lreader *r, const vf_span *span, int64_t t, vf_fiter *it) {
    /* Last entry in the span whose part starts at or before t (by t_first);
     * the span's first entry starts the span whatever its t_first. */
    size_t base = span->first + 1, size = span->last - span->first, n;
    vf_segref *segs;
    int rc;
    /* Rust's slice::partition_point, probe for probe (core >= 1.82): on a
     * corrupt card t_first may not be monotonic, and the answer then
     * depends on which entries the search looks at. */
    if (size > 0) {
        while (size > 1) {
            size_t half = size / 2;
            if (r->ix.e[base + half].t_first <= t) base += half;
            size -= half;
        }
        if (r->ix.e[base].t_first <= t) base++;
    }
    if ((rc = segs_from(&r->ix, base - 1, r->ix.n, &segs, &n)) != 0) return rc;
    vf_fiter_init(it, r->vol, r->ix.log, segs, n, 0, r->cache);
    return 0;
}

int vf_frame_at(const vf_lreader *r, vf_pos pos, vf_frame *out) {
    size_t i, k = 2;
    if (!entry_for(&r->ix, pos.seg_seq, &i)) return 0;
    /* Few frames span more than a segment boundary: look at a couple of
     * segments first, more only while a fragmented frame is incomplete. */
    for (;;) {
        size_t end = i + k < r->ix.n ? i + k : r->ix.n, n;
        vf_segref *segs;
        vf_fiter it;
        int rc = segs_from(&r->ix, i, end, &segs, &n), pending;
        if (rc) return rc;
        vf_fiter_init(&it, r->vol, r->ix.log, segs, n, pos.offset, r->cache);
        rc = vf_fiter_next(&it, out);
        pending = it.has_pending;
        vf_fiter_free(&it);
        if (rc < 0) return rc;
        if (rc == 1 || !pending || end == r->ix.n) return rc == 1 && vf_pos_cmp(vf_frame_pos(out), pos) == 0;
        k *= 4;
    }
}

int vf_streams_at(const vf_lreader *r, vf_pos pos, vf_idinfo *out, size_t *nout) {
    size_t i, k, j, n = 0;
    vf_lseg *seg;
    int rc;
    *nout = 0;
    if (!entry_for(&r->ix, pos.seg_seq, &i)) return 0;
    if ((rc = vf_load_cached(r->vol, r->cache, r->ix.log, r->ix.e[i].idx, r->ix.e[i].seq, &seg)) != 1) return rc;
    for (k = 0; k < seg->scan.n && seg->scan.recs[k].offset <= pos.offset; k++) {
        const vf_rechdr *h = &seg->scan.recs[k].hdr;
        vf_idinfo t;
        if (h->ftype != VF_INFO || vf_rec_is_fragment(h)) continue;
        if (vf_sinfo_decode(vf_lseg_payload(seg, k), h->len, &t.info) != 0) continue;
        t.id = h->stream_id;
        for (j = 0; j < n && out[j].id != t.id; j++) {
        }
        if (j < n) {
            memmove(out + j, out + j + 1, (n - j - 1) * sizeof *out);
            n--;
        }
        out[n++] = t;
    }
    vf_lseg_unref(seg);
    /* Sort by id (insertion sort; at most VF_MAX_STREAMS). */
    for (k = 1; k < n; k++) {
        for (j = k; j > 0 && out[j - 1].id > out[j].id; j--) {
            vf_idinfo t = out[j];
            out[j] = out[j - 1];
            out[j - 1] = t;
        }
    }
    *nout = n;
    return 0;
}

int vf_stream_info(const vf_lreader *r, vf_pos pos, uint8_t stream, vf_sinfo *out) {
    vf_idinfo *a = malloc(VF_MAX_STREAMS * sizeof *a);
    size_t n, k;
    int rc;
    if (!a) return vf_oom();
    if ((rc = vf_streams_at(r, pos, a, &n)) == 0) {
        for (k = 0; k < n && a[k].id != stream; k++) {
        }
        rc = k < n;
        if (rc) *out = a[k].info;
    }
    free(a);
    return rc;
}

int vf_latest_streams(const vf_lreader *r, vf_idinfo *out, size_t *n) {
    vf_pos p;
    *n = 0;
    if (!r->ix.n) return 0;
    p.seg_seq = r->ix.e[r->ix.n - 1].seq;
    p.seg_idx = r->ix.e[r->ix.n - 1].idx;
    p.offset = UINT32_MAX;
    return vf_streams_at(r, p, out, n);
}

/* ------------------------------------------------------------------------
 * Decode order from a RAP
 * ---------------------------------------------------------------------- */

void vf_decode_free(vf_decode *d) {
    vf_frame_free(&d->first);
    vf_frame_free(&d->peek);
    vf_fiter_free(&d->rest);
}

int vf_decode_from(const vf_lreader *r, const vf_rap *rap, vf_decode *d) {
    vf_rap key;
    int rc;
    memset(d, 0, sizeof *d);
    d->stream = rap->stream_id;
    if ((rc = vf_key_for(r, rap, &key)) != 1) return rc;
    if (rap->ftype != VF_KEY) {
        if ((rc = vf_frame_at(r, key.pos, &d->first)) != 1) {
            vf_decode_free(d);
            return rc;
        }
        d->has_first = 1;
    }
    if ((rc = vf_frames_from(r, rap->pos, &d->rest)) != 0) {
        vf_decode_free(d);
        return rc;
    }
    rc = vf_fiter_next(&d->rest, &d->peek);
    if (rc != 1 || vf_pos_cmp(vf_frame_pos(&d->peek), rap->pos) != 0) {
        vf_decode_free(d);
        return rc < 0 ? rc : 0;
    }
    d->has_peek = 1;
    return 1;
}

static void swap_frames(vf_frame *a, vf_frame *b) {
    vf_frame t = *a;
    *a = *b;
    *b = t;
}

int vf_decode_next(vf_decode *d, vf_frame *out) {
    int rc;
    if (d->has_first) {
        d->has_first = 0;
        swap_frames(out, &d->first);
        return 1;
    }
    if (d->has_peek) {
        d->has_peek = 0;
        swap_frames(out, &d->peek); /* the RAP itself: its stream is d->stream */
        return 1;
    }
    while ((rc = vf_fiter_next(&d->rest, out)) == 1)
        if (out->stream_id == d->stream) return 1;
    return rc;
}
