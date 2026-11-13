/* A fragmented MP4 for one time range, laid out once and read on demand;
 * port of vffs-view clip.rs and Logs (lib.rs).
 * SPDX-License-Identifier: MIT OR Apache-2.0
 *
 * Layout: ftyp moov sidx, then one fragment (moof + mdat) per keyframe-
 * delimited run of video, with the audio whose wall time falls in it. The
 * layout records, per byte range, literal box bytes or "frame at log
 * position p": reads fetch frames through the shared segment cache.
 *
 * Timing: the video timeline is the stream's own dts. Audio is placed on it
 * by wall time, re-anchored at every fragment (see vf_place_audio). */

#include <stdlib.h>

#include "vffs_int.h"

#define AAC_FRAME_SAMPLES 1024

/* ------------------------------------------------------------------------
 * Logs: per-log readers sharing one segment cache
 * ---------------------------------------------------------------------- */

int vf_logs_init(vf_logs *l, const vf_vol *v, size_t cache_segs) {
    memset(l, 0, sizeof *l);
    l->vol = v;
    l->cache = vf_cache_new(cache_segs);
    return l->cache ? 0 : vf_oom();
}

void vf_logs_free(vf_logs *l) {
    int i;
    for (i = 0; i < VF_MAX_LOGS; i++) vf_lreader_free(l->rd[i]);
    vf_cache_free(l->cache);
    memset(l, 0, sizeof *l);
}

int vf_logs_get(vf_logs *l, uint16_t log, vf_lreader **out) {
    int rc;
    if (log >= l->vol->sb.nlogs) return vf_err(VFFS_EINVAL, "no log %u", (unsigned)log);
    if (!l->rd[log] && (rc = vf_lreader_open(l->vol, log, l->cache, &l->rd[log])) != 0) return rc;
    *out = l->rd[log];
    return 0;
}

int vf_logs_refresh(vf_logs *l) {
    int i, changed = 0;
    for (i = 0; i < VF_MAX_LOGS; i++) {
        int rc;
        if (!l->rd[i]) continue;
        if ((rc = vf_lreader_refresh(l->rd[i])) < 0) return rc;
        changed |= rc;
    }
    return changed;
}

int vf_logs_find_audio(vf_logs *l, uint16_t first, uint16_t *log, uint8_t *stream) {
    vf_idinfo *a = malloc(VF_MAX_STREAMS * sizeof *a);
    uint16_t k;
    int rc = 0;
    if (!a) return vf_oom();
    for (k = 0; k <= l->vol->sb.nlogs && rc == 0; k++) {
        /* `first` first, then the others in order. */
        uint16_t lg = k == 0 ? first : (uint16_t)(k - 1);
        vf_lreader *rd;
        size_t n, i;
        if (k > 0 && lg == first) continue;
        if ((rc = vf_logs_get(l, lg, &rd)) != 0) break;
        if ((rc = vf_latest_streams(rd, a, &n)) != 0) break;
        for (i = 0; i < n; i++)
            if (a[i].info.kind == VFFS_KIND_AUDIO) {
                *log = lg;
                *stream = a[i].id;
                rc = 1;
                break;
            }
    }
    free(a);
    return rc;
}

/* ------------------------------------------------------------------------
 * Audio placement
 * ---------------------------------------------------------------------- */

void vf_placed_free(vf_placed *p, size_t n) {
    size_t i;
    for (i = 0; i < n; i++) {
        free(p[i].frames);
        free(p[i].durations);
    }
    free(p);
}

/* ap + q as i128, max(0), wrapped to i64. */
static int64_t target_of(int64_t ap, int64_t q) {
    if (q > 0 && ap > INT64_MAX - q) return vf_wadd(ap, q); /* positive overflow: wraps */
    if (q < 0 && ap < INT64_MIN - q) return 0;              /* negative overflow: clamped */
    return ap + q < 0 ? 0 : ap + q;
}

/* Place audio frames on the output timeline (clip.rs place_audio). Fragment
 * f's anchor video frame has wall time anchors[f][0] at output position
 * anchors[f][1] (audio timescale tb); fragment f takes audio with wall time
 * < ends[f]. Frames are laid end to end (duration d) while within d of their
 * target; one more than d ahead opens a gap, one more than d behind is dropped. */
int vf_place_audio(const int64_t (*anchors)[2], const int64_t *ends, size_t nfrag, const int64_t *t_audio,
                   size_t naudio, int64_t tb, int64_t d, vf_placed **out, size_t *nout, size_t *dropped) {
    vf_placed *o = NULL;
    size_t no = 0, capo = 0, i = 0, f;
    int have_pos = 0;
    int64_t pos = 0;
    *dropped = 0;
    for (f = 0; f < nfrag; f++) {
        int64_t at = anchors[f][0], ap = anchors[f][1], end = ends[f];
        vf_placed cur;
        size_t capf = 0, capd = 0;
        int have_cur = 0;
        memset(&cur, 0, sizeof cur);
        while (i < naudio && t_audio[i] < end) {
            int64_t target = target_of(ap, vf_muldiv(vf_wsub(t_audio[i], at), tb, VF_NS)), place;
            size_t k = i++;
            void *g;
            if (have_pos && target < vf_wsub(pos, d)) {
                (*dropped)++;
                continue;
            }
            place = have_pos && target <= vf_wadd(pos, d) ? pos : target;
            if (have_cur) /* a gap inside the fragment: the previous frame lasts until this one */
                cur.durations[cur.n - 1] += (uint32_t)(uint64_t)vf_wsub(place, pos);
            else {
                cur.frag = f;
                cur.base = (uint64_t)place;
                have_cur = 1;
            }
            if (!(g = vf_grow(cur.frames, &capf, cur.n + 1, sizeof *cur.frames))) goto oom;
            cur.frames = g;
            if (!(g = vf_grow(cur.durations, &capd, cur.n + 1, sizeof *cur.durations))) goto oom;
            cur.durations = g;
            cur.frames[cur.n] = k;
            cur.durations[cur.n] = (uint32_t)(uint64_t)d;
            cur.n++;
            pos = vf_wadd(place, d);
            have_pos = 1;
        }
        if (have_cur) {
            void *g = vf_grow(o, &capo, no + 1, sizeof *o);
            if (!g) goto oom;
            o = g;
            o[no++] = cur;
        }
        continue;
    oom:
        free(cur.frames);
        free(cur.durations);
        vf_placed_free(o, no);
        return vf_oom();
    }
    *out = o;
    *nout = no;
    return 0;
}

/* ------------------------------------------------------------------------
 * Clips
 * ---------------------------------------------------------------------- */

typedef struct {
    int is_frame;
    uint16_t log;
    vf_pos pos;
    uint64_t start, len; /* bytes: arena offset; both: length */
} piece;

struct vf_clip {
    vf_buf arena;
    piece *pieces;
    uint64_t *starts;
    size_t npieces;
    uint64_t size;
    vf_clipinfo info;
};

/* A frame without its payload. */
typedef struct {
    vf_pos pos;
    uint8_t ftype;
    int64_t pts, dts, t_key;
    uint32_t len;
} slim;

typedef struct {
    slim *a;
    size_t n, cap;
} slims;

static int slim_push(slims *s, const vf_frame *f) {
    slim *g = vf_grow(s->a, &s->cap, s->n + 1, sizeof *s->a);
    if (!g) return vf_oom();
    s->a = g;
    g += s->n++;
    g->pos = vf_frame_pos(f);
    g->ftype = f->ftype;
    g->pts = f->pts;
    g->dts = f->dts;
    g->t_key = f->t_key;
    g->len = (uint32_t)f->data.len;
    return 0;
}

static int codec_of(const uint8_t c[4]) {
    if (!memcmp(c, "avc1", 4) || !memcmp(c, "avc3", 4)) return VF_CODEC_H264;
    if (!memcmp(c, "hvc1", 4) || !memcmp(c, "hev1", 4)) return VF_CODEC_H265;
    return 0;
}

static uint32_t as_u32(int64_t x) { return (uint32_t)(uint64_t)x; }

/* Durations from successive decode times; the last sample repeats the previous. */
static void video_samples(const slim *v, size_t n, int64_t scale, vf_sample *out) {
    size_t i;
    for (i = 0; i < n; i++) {
        int has = 0;
        int64_t d = 0;
        if (i + 1 < n) {
            d = vf_wmul(vf_wsub(v[i + 1].dts, v[i].dts), scale);
            has = 1;
        } else if (i > 0) {
            d = vf_wmul(vf_wsub(v[i].dts, v[i - 1].dts), scale);
            has = 1;
        }
        out[i].duration = has && d > 0 ? as_u32(d) : 3000;
        out[i].size = v[i].len;
        out[i].sync = v[i].ftype == VF_KEY;
        out[i].cts_offset = vf_i32(as_u32(vf_wmul(vf_wsub(v[i].pts, v[i].dts), scale)));
    }
}

static int add_piece(vf_clip *c, size_t *cap, int is_frame, uint16_t log, vf_pos pos, uint64_t start, uint64_t len) {
    piece *g = vf_grow(c->pieces, cap, c->npieces + 1, sizeof *c->pieces);
    if (!g) return vf_oom();
    c->pieces = g;
    g += c->npieces++;
    g->is_frame = is_frame;
    g->log = log;
    g->pos = pos;
    g->start = start;
    g->len = len;
    return 0;
}

void vf_clip_free(vf_clip *c) {
    if (!c) return;
    vf_buf_free(&c->arena);
    free(c->pieces);
    free(c->starts);
    free(c);
}

uint64_t vf_clip_size(const vf_clip *c) { return c->size; }
const vf_clipinfo *vf_clip_info(const vf_clip *c) { return &c->info; }

/* The first frame of the stream inside [t_from, t_to) in the span's epoch. */
static int find_first(const vf_lreader *rd, const vf_clipspec *sp, const vf_span *span, vf_pos *first) {
    vf_fiter it;
    vf_frame f;
    int rc;
    memset(&f, 0, sizeof f);
    if ((rc = vf_frames_at_time(rd, span, sp->t_from, &it)) != 0) return rc;
    while ((rc = vf_fiter_next(&it, &f)) == 1) {
        if (f.stream_id != sp->stream) continue;
        if (!(f.epoch < span->epoch || (f.epoch == span->epoch && f.t_key < sp->t_to))) {
            rc = 0;
            break;
        }
        if (f.epoch == span->epoch && f.t_key >= sp->t_from) {
            *first = vf_frame_pos(&f);
            break;
        }
    }
    vf_fiter_free(&it);
    vf_frame_free(&f);
    if (rc == 0) return vf_err(VFFS_ENOTFOUND, "no video recorded in that time range");
    return rc < 0 ? rc : 0;
}

static int first_rap(const vf_lreader *rd, uint8_t stream, vf_pos p, int dir, vf_rap *out) {
    vf_rapiter it;
    int rc;
    vf_raps(rd, stream, p, dir, 1, &it);
    rc = vf_rapiter_next(&it, out);
    vf_rapiter_free(&it);
    return rc;
}

int vf_clip_build(vf_logs *l, const vf_clipspec *sp, vf_clip **out) {
    vf_lreader *rd, *ard = NULL;
    const vf_span *span = NULL, *aspan = NULL;
    vf_pos first;
    vf_rap rap;
    vf_sinfo *vinfo = NULL, *ainfo = NULL, *tmp = NULL;
    int codec, rc, lead, has_ainfo = 0;
    slims video = {NULL, 0, 0}, audio = {NULL, 0, 0};
    vf_frame f;
    vf_decode dec;
    vf_sample *vs = NULL, *as = NULL;
    size_t *cuts = NULL, ncuts = 0, nfrag, i, k, npl = 0, dropped = 0, capp = 0, pi = 0;
    int64_t vscale, vts, v0, origin_t;
    int64_t (*anchors)[2] = NULL, *ends = NULL, *t_audio = NULL;
    vf_placed *pl = NULL;
    vf_track tracks[2];
    size_t ntracks = 1;
    vf_buf hb = {NULL, 0, 0};
    uint64_t *hoff = NULL, total_v = 0, off;
    vf_sidxref *refs = NULL;
    vf_clip *c = NULL;

    memset(&f, 0, sizeof f);
    memset(&dec, 0, sizeof dec);
    if ((rc = vf_logs_get(l, sp->log, &rd)) != 0) return rc;
    for (i = 0; i < rd->ix.nspans; i++)
        if (rd->ix.spans[i].epoch == sp->epoch) {
            span = &rd->ix.spans[i];
            break;
        }
    if (!span) return vf_err(VFFS_ENOTFOUND, "no epoch %u in log %u", sp->epoch, (unsigned)sp->log);
    /* The first frame inside the range, then the RAP it decodes from: the
     * nearest at or before it in log order (else, at the ring tail, after). */
    if ((rc = find_first(rd, sp, span, &first)) != 0) return rc;
    rc = first_rap(rd, sp->stream, first, VF_BACKWARD, &rap);
    if (rc == 0) {
        rc = first_rap(rd, sp->stream, first, VF_FORWARD, &rap);
        if (rc == 1 && !(rap.epoch == span->epoch && rap.t_key < sp->t_to)) rc = 0;
    }
    if (rc < 0) return rc;
    if (rc == 0) return vf_err(VFFS_ENOTFOUND, "no keyframe for that time");
    vinfo = malloc(sizeof *vinfo);
    ainfo = malloc(sizeof *ainfo);
    tmp = malloc(sizeof *tmp);
    if (!vinfo || !ainfo || !tmp) {
        rc = vf_oom();
        goto out;
    }
    if ((rc = vf_stream_info(rd, rap.pos, sp->stream, vinfo)) <= 0) {
        if (rc == 0) rc = vf_err(VFFS_ENOTFOUND, "no stream info for the video stream");
        goto out;
    }
    if (!(codec = codec_of(vinfo->codec))) {
        rc = vf_err(VFFS_EUNSUPPORTED, "video codec %.4s", (const char *)vinfo->codec);
        goto out;
    }

    /* Video: KEY (then SEEK_P) and forward, until t_to. Frames before `first`
     * are decoder lead-in; the epoch and time bounds apply from `first` on. */
    if ((rc = vf_decode_from(rd, &rap, &dec)) <= 0) {
        if (rc == 0) rc = vf_err(VFFS_EGONE, "recording no longer available (overwritten or unreadable)");
        goto out;
    }
    while ((rc = vf_decode_next(&dec, &f)) == 1) {
        if (vf_pos_cmp(vf_frame_pos(&f), first) >= 0 && (f.epoch != span->epoch || f.t_key >= sp->t_to)) break;
        if (f.ftype == VF_KEY && video.n) {
            int s = vf_stream_info(rd, vf_frame_pos(&f), sp->stream, tmp);
            if (s < 0) {
                rc = s;
                goto out;
            }
            /* (A config change within the clip: the clip uses the first.) */
        }
        if ((rc = slim_push(&video, &f)) != 0) goto out;
    }
    if (rc < 0) goto out;
    if (!video.n || vf_pos_cmp(video.a[video.n - 1].pos, rap.pos) < 0) {
        rc = vf_err(VFFS_EGONE, "recording no longer available (overwritten or unreadable)");
        goto out;
    }
    lead = rap.ftype == VF_SEEKP;
    if (lead) { /* the KEY only feeds the decoder: one tick before the SEEK_P */
        video.a[0].dts = vf_wsub(video.a[1].dts, 1);
        video.a[0].pts = video.a[0].dts;
    }
    origin_t = rap.t_key;

    /* Audio: the same wall-clock range, from its own log. */
    if (sp->has_audio) {
        if ((rc = vf_logs_get(l, sp->audio_log, &ard)) != 0) goto out;
        /* Rust: spans.rev().filter(covers).max_by_key(epoch == span.epoch),
         * which returns the earliest of the best candidates. */
        for (i = 0; i < ard->ix.nspans; i++) {
            const vf_span *s = &ard->ix.spans[i];
            if (!vf_span_covers(s, origin_t)) continue;
            if (s->epoch == span->epoch) {
                aspan = s;
                break;
            }
            if (!aspan) aspan = s;
        }
        if (aspan) {
            vf_fiter it;
            int skipping = 1;
            if ((rc = vf_frames_at_time(ard, aspan, origin_t, &it)) != 0) goto out;
            while ((rc = vf_fiter_next(&it, &f)) == 1) {
                if (f.stream_id != sp->audio_stream || f.epoch != aspan->epoch) continue;
                if (skipping && f.t_key < origin_t) continue;
                skipping = 0;
                if (f.t_key >= sp->t_to) break;
                if ((rc = slim_push(&audio, &f)) != 0) break;
            }
            vf_fiter_free(&it);
            if (rc < 0) goto out;
            if (audio.n) {
                if ((rc = vf_stream_info(ard, audio.a[0].pos, sp->audio_stream, ainfo)) < 0) goto out;
                has_ainfo = rc == 1;
            }
        }
        if (!has_ainfo || memcmp(ainfo->codec, "mp4a", 4) != 0) {
            audio.n = 0; /* not AAC: left out */
            has_ainfo = 0;
        }
    }

    /* Tracks and timing. */
    vscale = vinfo->timebase_num > 1 ? vinfo->timebase_num : 1;
    vts = vinfo->timebase_den;
    memset(tracks, 0, sizeof tracks);
    tracks[0].id = 1;
    tracks[0].timescale = vinfo->timebase_den;
    tracks[0].is_video = 1;
    tracks[0].codec = codec;
    tracks[0].width = vinfo->width;
    tracks[0].height = vinfo->height;
    tracks[0].config = vinfo->extra;
    tracks[0].config_len = vinfo->extra_len;
    if (!(vs = malloc(video.n * sizeof *vs)) || !(cuts = malloc((video.n + 1) * sizeof *cuts))) {
        rc = vf_oom();
        goto out;
    }
    video_samples(video.a, video.n, vscale, vs);
    v0 = vf_wmul(video.a[0].dts, vscale);
    for (i = 0; i < video.n; i++)
        if (i == 0 || video.a[i].ftype == VF_KEY) cuts[ncuts++] = i;
    cuts[ncuts++] = video.n;
    nfrag = ncuts - 1;

    if (has_ainfo) {
        int64_t ats = ainfo->timebase_den, sr = ainfo->sample_rate > 1 ? ainfo->sample_rate : 1, d;
        tracks[1].id = 2;
        tracks[1].timescale = ainfo->timebase_den;
        tracks[1].sample_rate = ainfo->sample_rate;
        tracks[1].channels = ainfo->channels;
        tracks[1].config = ainfo->extra;
        tracks[1].config_len = ainfo->extra_len;
        ntracks = 2;
        d = AAC_FRAME_SAMPLES * ats / sr;
        if (d < 1) d = 1;
        anchors = malloc(nfrag * sizeof *anchors);
        ends = malloc(nfrag * sizeof *ends);
        t_audio = malloc((audio.n ? audio.n : 1) * sizeof *t_audio);
        if (!anchors || !ends || !t_audio) {
            rc = vf_oom();
            goto out;
        }
        for (k = 0; k < nfrag; k++) {
            size_t s = cuts[k], a = s == 0 && lead ? 1 : s;
            anchors[k][0] = video.a[a].t_key;
            anchors[k][1] = vf_wmul(vf_wsub(vf_wmul(video.a[a].dts, vscale), v0), ats) / vts;
            ends[k] = cuts[k + 1] < video.n ? video.a[cuts[k + 1]].t_key : INT64_MAX;
        }
        for (k = 0; k < audio.n; k++) t_audio[k] = audio.a[k].t_key;
        if ((rc = vf_place_audio((const int64_t(*)[2])anchors, ends, nfrag, t_audio, audio.n, ats, d, &pl, &npl,
                                 &dropped)) != 0)
            goto out;
    }

    /* Fragments: headers into hb (hoff[k] = start of fragment k's header). */
    c = calloc(1, sizeof *c);
    hoff = malloc((nfrag + 1) * sizeof *hoff);
    refs = malloc(nfrag * sizeof *refs);
    if (!c || !hoff || !refs) {
        rc = vf_oom();
        goto out;
    }
    for (k = 0; k < nfrag; k++) {
        size_t s = cuts[k], e = cuts[k + 1];
        vf_trun runs[2];
        size_t nr = 1;
        uint64_t data = 0, size, dur = 0;
        free(as);
        as = NULL;
        runs[0].track_id = 1;
        runs[0].base_dts = (uint64_t)vf_wsub(vf_wmul(video.a[s].dts, vscale), v0);
        runs[0].samples = vs + s;
        runs[0].n = e - s;
        if (pi < npl && pl[pi].frag == k) {
            const vf_placed *p = &pl[pi];
            if (!(as = malloc(p->n * sizeof *as))) {
                rc = vf_oom();
                goto out;
            }
            for (i = 0; i < p->n; i++) {
                as[i].duration = p->durations[i];
                as[i].size = audio.a[p->frames[i]].len;
                as[i].sync = 1;
                as[i].cts_offset = 0;
            }
            runs[1].track_id = 2;
            runs[1].base_dts = p->base;
            runs[1].samples = as;
            runs[1].n = p->n;
            nr = 2;
        }
        hoff[k] = hb.len;
        if ((rc = vf_mp4_fragment_header(&hb, (uint32_t)(k + 1), runs, nr)) != 0) goto out;
        for (i = 0; i < nr; i++) data += vf_trun_data_len(&runs[i]);
        size = (hb.len - hoff[k]) + data;
        if (size > UINT32_MAX) {
            rc = vf_err(VFFS_EUNSUPPORTED, "fragment over 4 GiB");
            goto out;
        }
        for (i = s; i < e; i++) dur += vs[i].duration;
        refs[k].size = (uint32_t)size;
        refs[k].duration = (uint32_t)dur;
        refs[k].sap = vs[s].sync;
        if (nr == 2) pi++;
    }
    hoff[nfrag] = hb.len;
    for (i = 0; i < video.n; i++) total_v += vs[i].duration;

    /* Assemble: init + sidx, then per fragment its header and its frames. */
    c->info.duration_ms = (uint64_t)vf_muldiv((int64_t)total_v, 1000, vts);
    if ((rc = vf_mp4_init_segment(&c->arena, tracks, ntracks, 1, c->info.duration_ms)) != 0 ||
        (rc = vf_mp4_sidx(&c->arena, 1, vinfo->timebase_den, vs[0].cts_offset > 0 ? (uint64_t)vs[0].cts_offset : 0,
                          refs, nfrag)) != 0)
        goto out;
    if ((rc = add_piece(c, &capp, 0, 0, first, 0, c->arena.len)) != 0) goto out;
    pi = 0;
    for (k = 0; k < nfrag; k++) {
        uint64_t at = c->arena.len;
        if ((rc = vf_buf_put(&c->arena, hb.p + hoff[k], (size_t)(hoff[k + 1] - hoff[k]))) != 0 ||
            (rc = add_piece(c, &capp, 0, 0, first, at, hoff[k + 1] - hoff[k])) != 0)
            goto out;
        for (i = cuts[k]; i < cuts[k + 1]; i++)
            if ((rc = add_piece(c, &capp, 1, sp->log, video.a[i].pos, 0, video.a[i].len)) != 0) goto out;
        if (pi < npl && pl[pi].frag == k) {
            for (i = 0; i < pl[pi].n; i++) {
                const slim *a = &audio.a[pl[pi].frames[i]];
                if ((rc = add_piece(c, &capp, 1, sp->audio_log, a->pos, 0, a->len)) != 0) goto out;
            }
            pi++;
        }
    }
    if (!(c->starts = malloc(c->npieces * sizeof *c->starts))) {
        rc = vf_oom();
        goto out;
    }
    for (off = 0, i = 0; i < c->npieces; i++) {
        c->starts[i] = off;
        off += c->pieces[i].len;
    }
    c->size = off;
    c->info.epoch = span->epoch;
    c->info.t_start = origin_t;
    c->info.t_last = video.a[video.n - 1].t_key;
    c->info.video_frames = video.n;
    for (i = 0; i < npl; i++) c->info.audio_frames += pl[i].n;
    c->info.audio_dropped = dropped;
    c->info.fragments = nfrag;
    c->info.open_ended =
        rd->ix.nspans && rd->ix.spans[rd->ix.nspans - 1].epoch == span->epoch && sp->t_to > span->t_end;
    *out = c;
    c = NULL;
    rc = 0;
out:
    vf_clip_free(c);
    vf_decode_free(&dec);
    vf_frame_free(&f);
    free(video.a);
    free(audio.a);
    free(vs);
    free(as);
    free(cuts);
    free(anchors);
    free(ends);
    free(t_audio);
    vf_placed_free(pl, npl);
    vf_buf_free(&hb);
    free(hoff);
    free(refs);
    free(vinfo);
    free(ainfo);
    free(tmp);
    return rc;
}

int64_t vf_clip_read(const vf_clip *c, vf_logs *l, uint64_t off, uint8_t *buf, size_t len) {
    size_t lo = 0, hi = c->npieces, i, n = 0;
    vf_frame f;
    int rc = 0;
    if (off >= c->size) return 0;
    while (lo < hi) { /* first piece starting after off */
        size_t mid = lo + (hi - lo) / 2;
        if (c->starts[mid] <= off)
            lo = mid + 1;
        else
            hi = mid;
    }
    memset(&f, 0, sizeof f);
    for (i = lo - 1; n < len && i < c->npieces; i++) {
        const piece *p = &c->pieces[i];
        uint64_t at = off + n - c->starts[i], want = len - n;
        if (want > p->len - at) want = p->len - at;
        if (!p->is_frame) {
            memcpy(buf + n, c->arena.p + p->start + at, (size_t)want);
        } else {
            vf_lreader *rd;
            if ((rc = vf_logs_get(l, p->log, &rd)) != 0) break;
            if ((rc = vf_frame_at(rd, p->pos, &f)) < 0) break;
            if (rc == 0 || f.data.len != p->len) {
                rc = vf_err(VFFS_EGONE, "recording no longer available (overwritten or unreadable)");
                break;
            }
            rc = 0;
            memcpy(buf + n, f.data.p + at, (size_t)want);
        }
        n += (size_t)want;
    }
    vf_frame_free(&f);
    return rc < 0 ? rc : (int64_t)n;
}
