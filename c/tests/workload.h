/* A deterministic recording workload, shared by the differential driver
 * (public API, either library) and the crash generator (internal API on a
 * simulated device). SPDX-License-Identifier: MIT OR Apache-2.0
 *
 * Log 0: H.264 video (stream 0) + AAC audio (stream 1, every frame a RAP,
 * so summaries overflow their RAP tables). Log 1: H.265 video (stream 0).
 * Occasional large frames fragment across segments; the wall clock steps
 * back (new epoch), back a little (clamped) and jumps forward; streams
 * change configuration; the recorder is closed and reopened. */

#ifndef VFFS_WORKLOAD_H
#define VFFS_WORKLOAD_H

#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include "vffs.h"

typedef struct {
    void *ctx;
    int (*set_stream)(void *ctx, uint16_t log, uint8_t id, const VffsStreamInfo *si);
    int (*append)(void *ctx, uint16_t log, const VffsFrame *f);
    int (*commit)(void *ctx);
    int (*reopen)(void *ctx);
} wl_ops;

typedef struct {
    uint64_t rng;
    int64_t wall;
    int64_t vpts[2], apts;
    int gop_left[2], fno[2];
    uint8_t cfg[2];
    uint64_t id;
    unsigned since_commit;
    uint8_t *buf;
} wl_state;

#define WL_MAX_FRAME (400 * 1024)

static uint64_t wl_rand(wl_state *s) {
    uint64_t x = s->rng;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    s->rng = x;
    return x * 0x2545F4914F6CDD1DULL;
}

static uint64_t wl_range(wl_state *s, uint64_t lo, uint64_t hi) { return lo + wl_rand(s) % (hi - lo); }

static void wl_init(wl_state *s, uint64_t seed, int64_t wall0) {
    memset(s, 0, sizeof *s);
    s->rng = seed * 0x9E3779B97F4A7C15ULL + 0x1234567ULL;
    if (!s->rng) s->rng = 1;
    s->wall = wall0;
    s->buf = malloc(WL_MAX_FRAME);
}

static void wl_free(wl_state *s) { free(s->buf); }

static int wl_streams(wl_state *s, const wl_ops *o) {
    static uint8_t avcc[24], hvcc[30];
    static const uint8_t asc[2] = {0x11, 0x90}; /* AAC-LC 48 kHz stereo */
    VffsStreamInfo v, a, h;
    int rc;
    memset(&v, 0, sizeof v);
    v.kind = VFFS_KIND_VIDEO;
    memcpy(v.codec, "avc1", 4);
    v.timebase_num = 1;
    v.timebase_den = 90000;
    v.width = 1920;
    v.height = 1080;
    memset(avcc, 1, sizeof avcc);
    avcc[1] = s->cfg[0];
    v.extradata = avcc;
    v.extradata_len = sizeof avcc;
    if ((rc = o->set_stream(o->ctx, 0, 0, &v)) != 0) return rc;
    memset(&a, 0, sizeof a);
    a.kind = VFFS_KIND_AUDIO;
    memcpy(a.codec, "mp4a", 4);
    a.timebase_num = 1;
    a.timebase_den = 48000;
    a.sample_rate = 48000;
    a.channels = 2;
    a.extradata = asc;
    a.extradata_len = sizeof asc;
    if ((rc = o->set_stream(o->ctx, 0, 1, &a)) != 0) return rc;
    h = v;
    memcpy(h.codec, "hvc1", 4);
    h.width = 3840;
    h.height = 2160;
    memset(hvcc, 2, sizeof hvcc);
    hvcc[1] = s->cfg[1];
    h.extradata = hvcc;
    h.extradata_len = sizeof hvcc;
    return o->set_stream(o->ctx, 1, 0, &h);
}

static void wl_fill(wl_state *s, size_t len) {
    size_t i;
    uint64_t x = ++s->id * 0x9E3779B97F4A7C15ULL | 1;
    for (i = 0; i < len; i++) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        s->buf[i] = (uint8_t)x;
    }
}

/* One step. Returns the first failing call's code (0 if none). */
static int wl_step(wl_state *s, const wl_ops *o) {
    uint64_t r = wl_rand(s) % 10000;
    VffsFrame f;
    int log, rc;
    if (r < 2) {
        s->wall -= 10 * INT64_C(1000000000); /* backward step: new epoch */
    } else if (r < 6) {
        s->wall -= INT64_C(1000000000); /* small backward step: clamped */
    } else if (r < 8) {
        s->wall += 120 * INT64_C(1000000000); /* forward jump */
    } else if (r < 12) {
        int l = (int)(wl_rand(s) % 2);
        s->cfg[l]++;
        return wl_streams(s, o);
    } else if (r < 16) {
        if ((rc = o->reopen(o->ctx)) != 0) return rc;
        return wl_streams(s, o);
    }
    memset(&f, 0, sizeof f);
    s->wall += 11 * INT64_C(1000000);
    log = wl_rand(s) % 10 < 6 ? 0 : 1;
    if (log == 0 && wl_rand(s) % 2) {
        size_t len = (size_t)wl_range(s, 200, 700);
        wl_fill(s, len);
        f.stream_id = 1;
        f.ftype = VFFS_FRAME_KEY;
        f.pts = f.dts = s->apts;
        s->apts += 1024;
        f.len = len;
    } else {
        size_t len;
        if (s->gop_left[log] <= 0) {
            f.ftype = VFFS_FRAME_KEY;
            s->gop_left[log] = (int)wl_range(s, 30, 150);
            s->fno[log] = 0;
            len = (size_t)wl_range(s, 20000, 60000);
        } else {
            f.ftype = s->fno[log] % 30 == 0 ? VFFS_FRAME_SEEK_P : VFFS_FRAME_OTHER;
            len = (size_t)wl_range(s, 1000, 15000);
        }
        if (wl_rand(s) % 100 < 3) len = (size_t)wl_range(s, 150000, WL_MAX_FRAME);
        s->gop_left[log]--;
        s->fno[log]++;
        wl_fill(s, len);
        f.stream_id = 0;
        s->vpts[log] += 3000;
        f.pts = s->vpts[log];
        f.dts = f.pts - (int64_t)(wl_rand(s) % 3) * 3000;
        f.len = len;
    }
    f.wall_ns = s->wall;
    f.data = s->buf;
    if ((rc = o->append(o->ctx, (uint16_t)log, &f)) != 0) return rc;
    if (++s->since_commit >= 30 || (f.stream_id == 0 && f.ftype == VFFS_FRAME_KEY)) {
        s->since_commit = 0;
        return o->commit(o->ctx);
    }
    return 0;
}

#endif /* VFFS_WORKLOAD_H */
