/* Differential test driver: uses only vffs.h, so it links against either
 * the C port (c/build/libvffs.a) or the Rust library (libvffs_capi.a).
 * Run both with the same arguments: the images and outputs must match.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 *
 *   work mkfs  IMAGE SEG_KIB UUID_BYTE
 *   work write IMAGE SEED STEPS WALL0_S
 *   work read  IMAGE OUT SEED
 *   work live  IMAGE OUT SEED STEPS WALL0_S   (reader open while recording)
 *
 * OUT gets one line per observation: ranges, and per clip its status,
 * info, size and FNV-1a hashes of the whole file and of random byte ranges. */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "vffs.h"
#include "workload.h"

#define SEC INT64_C(1000000000)

static int fail(const char *what, int rc) {
    fprintf(stderr, "%s: %d: %s\n", what, rc, vffs_last_error());
    return 1;
}

/* ------------------------------------------------------------------------
 * Recording through the public API
 * ---------------------------------------------------------------------- */

typedef struct {
    const char *path;
    VffsRecorder *r;
} rec_ctx;

static int r_set(void *c, uint16_t log, uint8_t id, const VffsStreamInfo *si) {
    return vffs_recorder_set_stream(((rec_ctx *)c)->r, log, id, si);
}
static int r_append(void *c, uint16_t log, const VffsFrame *f) {
    return vffs_recorder_append(((rec_ctx *)c)->r, log, f);
}
static int r_commit(void *c) { return vffs_recorder_commit(((rec_ctx *)c)->r); }
static int r_reopen(void *c) {
    rec_ctx *x = c;
    int rc = vffs_recorder_close(x->r);
    x->r = NULL;
    if (rc) return rc;
    return vffs_recorder_open(x->path, &x->r);
}

static int record(const char *img, uint64_t seed, long steps, int64_t wall0) {
    rec_ctx c;
    wl_ops o;
    wl_state s;
    VffsStats st;
    long i;
    int rc;
    c.path = img;
    if ((rc = vffs_recorder_open(img, &c.r)) != 0) return fail("open", rc);
    o.ctx = &c;
    o.set_stream = r_set;
    o.append = r_append;
    o.commit = r_commit;
    o.reopen = r_reopen;
    wl_init(&s, seed, wall0 * SEC);
    if ((rc = wl_streams(&s, &o)) != 0) return fail("streams", rc);
    for (i = 0; i < steps; i++)
        if ((rc = wl_step(&s, &o)) != 0) return fail("step", rc);
    if ((rc = vffs_recorder_stats(c.r, &st)) != 0) return fail("stats", rc);
    printf("frames %llu payload %llu device %llu pad %llu commits %llu closed %llu waf %.4f\n",
           (unsigned long long)st.frames, (unsigned long long)st.payload_bytes, (unsigned long long)st.device_bytes,
           (unsigned long long)st.pad_bytes, (unsigned long long)st.commits, (unsigned long long)st.segments_closed,
           st.host_waf);
    if ((rc = vffs_recorder_close(c.r)) != 0) return fail("close", rc);
    wl_free(&s);
    return 0;
}

/* ------------------------------------------------------------------------
 * Reading
 * ---------------------------------------------------------------------- */

static uint64_t fnv(uint64_t h, const uint8_t *p, size_t n) {
    while (n--) h = (h ^ *p++) * 0x100000001b3ULL;
    return h;
}

static void clip_line(FILE *out, VffsReader *rd, const VffsClipSpec *sp, wl_state *s) {
    VffsClip *c = NULL;
    VffsClipInfo ci;
    static uint8_t buf[1 << 20];
    uint64_t size, off, h = 0xcbf29ce484222325ULL;
    int rc = vffs_clip_open(rd, sp, &c), k;
    fprintf(out, "clip log %u stream %u epoch %lld from %lld to %lld audio %d/%u: ", sp->log, sp->stream,
            (long long)sp->epoch, (long long)sp->t_from, (long long)sp->t_to, sp->audio_log, sp->audio_stream);
    if (rc) {
        fprintf(out, "rc %d\n", rc);
        return;
    }
    vffs_clip_info(c, &ci);
    size = vffs_clip_size(c);
    fprintf(out, "epoch %u start %lld last %lld v %llu a %llu frags %llu ms %llu open %u size %llu", ci.epoch,
            (long long)ci.t_start, (long long)ci.t_last, (unsigned long long)ci.video_frames,
            (unsigned long long)ci.audio_frames, (unsigned long long)ci.fragments,
            (unsigned long long)ci.duration_ms, ci.open_ended, (unsigned long long)size);
    /* The whole file in odd-sized reads (crossing piece boundaries). */
    for (off = 0; off < size;) {
        int64_t n = vffs_clip_read(c, off, buf, 65521);
        if (n <= 0) {
            fprintf(out, " read@%llu %lld", (unsigned long long)off, (long long)n);
            break;
        }
        h = fnv(h, buf, (size_t)n);
        off += (uint64_t)n;
    }
    fprintf(out, " h %016llx", (unsigned long long)h);
    /* Random ranges, including past the end. */
    for (k = 0; k < 6 && size; k++) {
        uint64_t o = wl_rand(s) % (size + 100);
        size_t len = (size_t)(wl_rand(s) % sizeof buf);
        int64_t n = vffs_clip_read(c, o, buf, len);
        fprintf(out, " r%llu+%llu=%lld:%016llx", (unsigned long long)o, (unsigned long long)len, (long long)n,
                (unsigned long long)(n > 0 ? fnv(0xcbf29ce484222325ULL, buf, (size_t)n) : 0));
    }
    fputc('\n', out);
    vffs_clip_free(c);
}

static int read_all(VffsReader *rd, FILE *out, wl_state *s) {
    int nlogs = vffs_reader_logs(rd), l;
    fprintf(out, "logs %d\n", nlogs);
    for (l = 0; l < nlogs; l++) {
        VffsRange r[64];
        int64_t n = vffs_reader_ranges(rd, (uint16_t)l, r, 64), k;
        fprintf(out, "log %d ranges %lld:", l, (long long)n);
        for (k = 0; k < n && k < 64; k++)
            fprintf(out, " [%u %lld %lld]", r[k].epoch, (long long)r[k].t_start, (long long)r[k].t_end);
        fputc('\n', out);
        for (k = 0; k < n && k < 64; k++) {
            VffsClipSpec sp;
            int64_t dur = r[k].t_end - r[k].t_start + 1;
            int j;
            memset(&sp, 0, sizeof sp);
            sp.log = (uint16_t)l;
            sp.stream = 0;
            /* The whole epoch, with audio found automatically. */
            sp.epoch = (int64_t)r[k].epoch;
            sp.t_from = r[k].t_start;
            sp.t_to = r[k].t_end + 1;
            sp.audio_log = VFFS_AUDIO_AUTO;
            clip_line(out, rd, &sp, s);
            /* Random windows: latest epoch, assorted audio choices. */
            for (j = 0; j < 12; j++) {
                uint64_t a = wl_rand(s) % 4;
                sp.epoch = j == 0 ? (int64_t)r[k].epoch : VFFS_EPOCH_LATEST;
                sp.t_from = r[k].t_start + (int64_t)(wl_rand(s) % (uint64_t)dur) - (j % 4 == 3 ? 5 * SEC : 0);
                sp.t_to = sp.t_from + 1 + (int64_t)(wl_rand(s) % (uint64_t)(30 * SEC));
                sp.audio_log = a == 0 ? VFFS_AUDIO_NONE : a == 1 ? VFFS_AUDIO_AUTO : 0;
                sp.audio_stream = a == 3 ? 0 : 1; /* a == 3: a video stream as audio */
                clip_line(out, rd, &sp, s);
            }
        }
    }
    return 0;
}

static int cmd_read(const char *img, const char *outp, uint64_t seed) {
    VffsReader *rd;
    FILE *out = fopen(outp, "w");
    wl_state s;
    int rc;
    if (!out) return 1;
    if ((rc = vffs_reader_open(img, &rd)) != 0) {
        fprintf(out, "open rc %d\n", rc);
        fclose(out);
        return 0;
    }
    wl_init(&s, seed, 0);
    read_all(rd, out, &s);
    vffs_reader_close(rd);
    wl_free(&s);
    fclose(out);
    return 0;
}

/* A reader open while recording: read, record more, refresh, read again. */
static int cmd_live(const char *img, const char *outp, uint64_t seed, long steps, int64_t wall0) {
    VffsReader *rd;
    FILE *out = fopen(outp, "w");
    rec_ctx c;
    wl_ops o;
    wl_state s, rs;
    long i, round;
    int rc;
    if (!out) return 1;
    if ((rc = vffs_reader_open(img, &rd)) != 0) return fail("reader", rc);
    c.path = img;
    if ((rc = vffs_recorder_open(img, &c.r)) != 0) return fail("open", rc);
    o.ctx = &c;
    o.set_stream = r_set;
    o.append = r_append;
    o.commit = r_commit;
    o.reopen = r_reopen;
    wl_init(&s, seed, wall0 * SEC);
    wl_init(&rs, seed + 1000, 0);
    if ((rc = wl_streams(&s, &o)) != 0) return fail("streams", rc);
    for (round = 0; round < 6; round++) {
        read_all(rd, out, &rs);
        for (i = 0; i < steps / 6; i++)
            if ((rc = wl_step(&s, &o)) != 0) return fail("step", rc);
        if ((rc = vffs_recorder_commit(c.r)) != 0) return fail("commit", rc);
        fprintf(out, "refresh %d\n", vffs_reader_refresh(rd));
    }
    read_all(rd, out, &rs);
    if ((rc = vffs_recorder_close(c.r)) != 0) return fail("close", rc);
    fprintf(out, "refresh %d\n", vffs_reader_refresh(rd));
    read_all(rd, out, &rs);
    vffs_reader_close(rd);
    wl_free(&s);
    wl_free(&rs);
    fclose(out);
    return 0;
}

int main(int argc, char **argv) {
    if (argc == 5 && !strcmp(argv[1], "mkfs")) {
        VffsMkfsOptions o;
        const char *names[2] = {"a", "b"};
        uint32_t w[2] = {1, 2};
        int rc;
        memset(&o, 0, sizeof o);
        o.seg_size = (uint32_t)strtoul(argv[3], NULL, 10) * 1024u;
        o.nlogs = 2;
        o.log_names = names;
        o.log_weights = w;
        memset(o.vol_uuid, (int)strtoul(argv[4], NULL, 10), 16);
        o.created_ns = 1;
        if ((rc = vffs_mkfs(argv[2], &o)) != 0) return fail("mkfs", rc);
        return 0;
    }
    if (argc == 6 && !strcmp(argv[1], "write"))
        return record(argv[2], strtoull(argv[3], NULL, 10), strtol(argv[4], NULL, 10),
                      strtoll(argv[5], NULL, 10));
    if (argc == 5 && !strcmp(argv[1], "read")) return cmd_read(argv[2], argv[3], strtoull(argv[4], NULL, 10));
    if (argc == 7 && !strcmp(argv[1], "live"))
        return cmd_live(argv[2], argv[3], strtoull(argv[4], NULL, 10), strtol(argv[5], NULL, 10),
                        strtoll(argv[6], NULL, 10));
    fprintf(stderr, "usage: see the header of tests/work.c\n");
    return 2;
}
