/* Crash image generator: runs the workload with the C port on a simulated
 * device, cutting power at random points (between operations, or after a
 * few more writes in the middle of one), and saves each crashed image as
 * PREFIX.K. tests/diff.sh then has both libraries recover from every image.
 * Checks here: opening a recorder performs no writes (I6) and every device
 * write is pad-unit aligned (I5). SPDX-License-Identifier: MIT OR Apache-2.0
 *
 *   crashgen IMAGE PREFIX SEED CRASHES STEPS */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "sim.h"
#include "vffs_int.h"
#include "workload.h"

typedef struct {
    simdev *sim;
    vf_vol vol;
    vf_recorder *rec;
} gen;

static int g_set(void *c, uint16_t log, uint8_t id, const VffsStreamInfo *i) {
    static vf_sinfo si;
    memset(&si, 0, sizeof si);
    si.kind = i->kind;
    memcpy(si.codec, i->codec, 4);
    si.timebase_num = i->timebase_num;
    si.timebase_den = i->timebase_den;
    si.width = i->width;
    si.height = i->height;
    si.sample_rate = i->sample_rate;
    si.channels = i->channels;
    si.extra_len = (uint32_t)i->extradata_len;
    memcpy(si.extra, i->extradata, i->extradata_len);
    return vf_recorder_set_stream(((gen *)c)->rec, log, id, &si);
}

static int g_append(void *c, uint16_t log, const VffsFrame *f) {
    return vf_recorder_append(((gen *)c)->rec, log, f->stream_id, f->ftype, f->pts, f->dts, f->wall_ns, f->data,
                              f->len, NULL);
}

static int g_commit(void *c) { return vf_recorder_commit(((gen *)c)->rec); }

static int open_rec(gen *g) {
    uint64_t before = g->sim->writes;
    vf_wcfg cfg;
    int rc;
    vf_wcfg_default(&cfg);
    if ((rc = vf_vol_open(&g->sim->base, &g->vol)) != 0) return rc;
    if ((rc = vf_recorder_open(&g->vol, &cfg, &g->rec)) != 0) return rc;
    if (g->sim->writes != before) {
        fprintf(stderr, "I6 violated: recorder open wrote %llu times\n",
                (unsigned long long)(g->sim->writes - before));
        exit(1);
    }
    return 0;
}

static int g_reopen(void *c) {
    gen *g = c;
    int rc = vf_recorder_close(g->rec);
    g->rec = NULL;
    return rc ? rc : open_rec(g);
}

static uint64_t rnd(void *s) { return wl_rand(s); }

int main(int argc, char **argv) {
    gen g;
    wl_ops o;
    wl_state s, cr;
    FILE *f;
    long size, k, crashes, steps, i;
    char path[4096];
    int rc;
    if (argc != 6) {
        fprintf(stderr, "usage: crashgen IMAGE PREFIX SEED CRASHES STEPS\n");
        return 2;
    }
    if (!(f = fopen(argv[1], "rb")) || fseek(f, 0, SEEK_END) != 0 || (size = ftell(f)) <= 0) return 1;
    fclose(f);
    g.sim = sim_new((uint64_t)size);
    if (sim_load(g.sim, argv[1]) != 0) return 1;
    g.sim->write_align = 4096; /* I5: the image's pad unit */
    crashes = strtol(argv[4], NULL, 10);
    steps = strtol(argv[5], NULL, 10);
    wl_init(&s, strtoull(argv[3], NULL, 10), INT64_C(1800000000) * 1000000000);
    wl_init(&cr, strtoull(argv[3], NULL, 10) + 77, 0);
    o.ctx = &g;
    o.set_stream = g_set;
    o.append = g_append;
    o.commit = g_commit;
    o.reopen = g_reopen;
    if ((rc = open_rec(&g)) != 0 || (rc = wl_streams(&s, &o)) != 0) {
        fprintf(stderr, "open: %d: %s\n", rc, vffs_last_error());
        return 1;
    }
    for (k = 0; k < crashes; k++) {
        long n = steps / 2 + (long)(wl_rand(&cr) % (uint64_t)steps);
        double p_keep = (double)(wl_rand(&cr) % 1000) / 1000.0, p_tear = (double)(wl_rand(&cr) % 500) / 1000.0;
        for (i = 0; i < n; i++)
            if ((rc = wl_step(&s, &o)) != 0) {
                fprintf(stderr, "step: %d: %s\n", rc, vffs_last_error());
                return 1;
            }
        if (wl_rand(&cr) % 2) {
            /* Cut power a few writes into the following operations. */
            g.sim->cut_after = (long)(g.sim->writes + wl_rand(&cr) % 12);
            for (i = 0; i < 400 && !g.sim->cut; i++)
                if ((rc = wl_step(&s, &o)) != 0) {
                    fprintf(stderr, "step: %d: %s\n", rc, vffs_last_error());
                    return 1;
                }
        }
        if (g.sim->misaligned) {
            fprintf(stderr, "I5 violated: unaligned device write\n");
            return 1;
        }
        vf_recorder_free(g.rec); /* power loss: nothing more is written */
        sim_crash(g.sim, rnd, &cr, p_keep, p_tear);
        snprintf(path, sizeof path, "%s.%ld", argv[2], k);
        if (sim_save(g.sim, path) != 0) return 1;
        if ((rc = open_rec(&g)) != 0 || (rc = wl_streams(&s, &o)) != 0) {
            fprintf(stderr, "recover after crash %ld: %d: %s\n", k, rc, vffs_last_error());
            return 1;
        }
    }
    vf_recorder_free(g.rec);
    vf_dev_close(&g.sim->base);
    wl_free(&s);
    wl_free(&cr);
    return 0;
}
