/* Simulated block device with crash and torn-write injection (sim.rs).
 * SPDX-License-Identifier: MIT OR Apache-2.0
 *
 * Writes are visible to reads at once but durable only after flush(). A
 * crash keeps all flushed data plus a random subset of pending writes,
 * applied in random order, each possibly torn at 512-byte granularity. A
 * power cut armed after N writes makes later writes visible but never
 * durable (the host doesn't know yet). */

#ifndef VFFS_SIM_H
#define VFFS_SIM_H

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "vffs_int.h"

#define SIM_SECTOR 512u

typedef struct {
    uint64_t off;
    size_t len;
    uint8_t *data;
} sim_pending;

typedef struct {
    vf_dev base;
    uint8_t *cur, *durable;
    sim_pending *pend;
    size_t npend, cappend;
    uint64_t writes, flushes, durable_flushes;
    long cut_after; /* -1: no cut armed */
    int cut;
    uint64_t write_align;
    int misaligned;
} simdev;

static int sim_read(vf_dev *d, void *buf, size_t len, uint64_t off) {
    simdev *s = (simdev *)d;
    if (off > d->size || len > d->size - off) return VFFS_EINVAL;
    memcpy(buf, s->cur + off, len);
    return 0;
}

static int sim_write(vf_dev *d, const void *buf, size_t len, uint64_t off) {
    simdev *s = (simdev *)d;
    if (off > d->size || len > d->size - off) return VFFS_EINVAL;
    if (off % s->write_align || len % s->write_align) s->misaligned = 1;
    memcpy(s->cur + off, buf, len);
    s->writes++;
    if (s->cut_after >= 0 && (long)s->writes > s->cut_after) s->cut = 1;
    if (!s->cut) {
        sim_pending *g = vf_grow(s->pend, &s->cappend, s->npend + 1, sizeof *s->pend);
        if (!g) abort();
        s->pend = g;
        g[s->npend].off = off;
        g[s->npend].len = len;
        g[s->npend].data = malloc(len ? len : 1);
        if (!g[s->npend].data) abort();
        memcpy(g[s->npend].data, buf, len);
        s->npend++;
    }
    return 0;
}

static void sim_drop_pending(simdev *s) {
    size_t i;
    for (i = 0; i < s->npend; i++) free(s->pend[i].data);
    s->npend = 0;
}

static int sim_flush(vf_dev *d) {
    simdev *s = (simdev *)d;
    size_t i;
    s->flushes++;
    if (s->cut) return 0;
    for (i = 0; i < s->npend; i++) memcpy(s->durable + s->pend[i].off, s->pend[i].data, s->pend[i].len);
    sim_drop_pending(s);
    s->durable_flushes++;
    return 0;
}

static void sim_close(vf_dev *d) {
    simdev *s = (simdev *)d;
    sim_drop_pending(s);
    free(s->pend);
    free(s->cur);
    free(s->durable);
    free(s);
}

static const vf_dev_ops sim_ops = {sim_read, sim_write, sim_flush, NULL, sim_close};

static simdev *sim_new(uint64_t size) {
    simdev *s = calloc(1, sizeof *s);
    if (!s) abort();
    s->base.ops = &sim_ops;
    s->base.size = size;
    s->cur = calloc(1, (size_t)size);
    s->durable = calloc(1, (size_t)size);
    if (!s->cur || !s->durable) abort();
    s->cut_after = -1;
    s->write_align = SIM_SECTOR;
    return s;
}

typedef uint64_t (*sim_rand_fn)(void *);

/* Power loss: durable + a random subset of pending writes (random order,
 * maybe torn). Afterwards cur == durable == the crashed image. */
static void sim_crash(simdev *s, sim_rand_fn rnd, void *rctx, double p_keep, double p_tear) {
    size_t i;
    for (i = s->npend; i > 1; i--) { /* shuffle */
        size_t j = (size_t)(rnd(rctx) % i);
        sim_pending t = s->pend[i - 1];
        s->pend[i - 1] = s->pend[j];
        s->pend[j] = t;
    }
    for (i = 0; i < s->npend; i++) {
        const sim_pending *p = &s->pend[i];
        double u = (double)(rnd(rctx) % 1000000) / 1e6;
        if (u < p_keep) {
            memcpy(s->durable + p->off, p->data, p->len);
        } else if (u < p_keep + p_tear) {
            size_t k;
            for (k = 0; k < p->len; k += SIM_SECTOR)
                if (rnd(rctx) % 2) memcpy(s->durable + p->off + k, p->data + k, SIM_SECTOR);
        }
    }
    sim_drop_pending(s);
    memcpy(s->cur, s->durable, (size_t)s->base.size);
    s->cut = 0;
    s->cut_after = -1;
}

static int sim_save(const simdev *s, const char *path) {
    FILE *f = fopen(path, "wb");
    if (!f) return -1;
    if (fwrite(s->durable, 1, (size_t)s->base.size, f) != s->base.size) {
        fclose(f);
        return -1;
    }
    return fclose(f);
}

static int sim_load(simdev *s, const char *path) {
    FILE *f = fopen(path, "rb");
    size_t n;
    if (!f) return -1;
    n = fread(s->durable, 1, (size_t)s->base.size, f);
    fclose(f);
    memcpy(s->cur, s->durable, (size_t)s->base.size);
    return n == s->base.size ? 0 : -1;
}

#endif /* VFFS_SIM_H */
