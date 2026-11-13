/* The public C API (vffs.h); port of crates/vffs-capi.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 *
 * Handles are not thread-safe: use each from one thread at a time. A clip
 * must be freed before the reader it came from is closed. */

#define _POSIX_C_SOURCE 200809L

#include <stdio.h>
#include <stdlib.h>
#include <time.h>

#include "vffs_int.h"

#define VFFS_C_VERSION "0.1.0"

const char *vffs_version(void) { return VFFS_C_VERSION; }

static int inval(const char *msg) { return vf_err(VFFS_EINVAL, "%s", msg); }

/* ------------------------------------------------------------------------
 * Formatting
 * ---------------------------------------------------------------------- */

static int random_uuid(uint8_t u[16]) {
    FILE *f = fopen("/dev/urandom", "rb");
    size_t n;
    if (!f) return vf_err(VFFS_EIO, "/dev/urandom: cannot open");
    n = fread(u, 1, 16, f);
    fclose(f);
    if (n != 16) return vf_err(VFFS_EIO, "/dev/urandom: short read");
    u[6] = (uint8_t)((u[6] & 0x0f) | 0x40); /* RFC 4122 v4 */
    u[8] = (uint8_t)((u[8] & 0x3f) | 0x80);
    return 0;
}

static uint64_t now_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_REALTIME, &ts) != 0 || ts.tv_sec < 0) return 0;
    return (uint64_t)ts.tv_sec * 1000000000u + (uint64_t)ts.tv_nsec;
}

int32_t vffs_mkfs(const char *path, const VffsMkfsOptions *opt) {
    static const uint8_t zero[16] = {0};
    uint8_t uuid[16];
    uint64_t created;
    vf_mkfs_opts o;
    vf_dev *d;
    vf_sb sb;
    int rc;
    uint32_t i;
    if (!path) return inval("null path");
    if (opt && memcmp(opt->vol_uuid, zero, 16) != 0)
        memcpy(uuid, opt->vol_uuid, 16);
    else if ((rc = random_uuid(uuid)) != 0)
        return rc;
    created = opt && opt->created_ns ? opt->created_ns : now_ns();
    vf_mkfs_defaults(&o, uuid, created);
    if (opt) {
        if (opt->seg_size) o.seg_size = opt->seg_size;
        if (opt->pad_unit) o.pad_unit = opt->pad_unit;
        o.discard = opt->discard != 0;
        if (opt->nlogs) {
            if (!opt->log_names || !opt->log_weights) return inval("null log_names or log_weights");
            if (opt->nlogs > VF_MAX_LOGS) return vf_err(VFFS_EFORMAT, "format error: invalid field: nlogs");
            memset(o.names, 0, sizeof o.names);
            for (i = 0; i < opt->nlogs; i++) {
                const char *nm = opt->log_names[i];
                if (!nm) return inval("bad log name");
                if (strlen(nm) > VF_LOG_NAME_LEN) return vf_err(VFFS_EFORMAT, "format error: invalid field: log name");
                strcpy(o.names[i], nm);
                o.weights[i] = opt->log_weights[i];
            }
            o.nlogs = (uint16_t)opt->nlogs;
        }
    }
    if ((rc = vf_filedev_open(path, 1, &d)) != 0) return rc;
    rc = vf_mkfs(d, &o, &sb);
    vf_dev_close(d);
    return rc;
}

/* ------------------------------------------------------------------------
 * Recording
 * ---------------------------------------------------------------------- */

struct VffsRecorder {
    vf_dev *dev;
    vf_vol vol;
    vf_recorder *rec;
};

int32_t vffs_recorder_open(const char *path, VffsRecorder **out) {
    VffsRecorder *r;
    vf_wcfg cfg;
    int rc;
    if (!out) return inval("null out");
    if (!path) return inval("null path");
    if (!(r = calloc(1, sizeof *r))) return vf_oom();
    if ((rc = vf_filedev_open(path, 1, &r->dev)) != 0 || (rc = vf_vol_open(r->dev, &r->vol)) != 0) {
        vf_dev_close(r->dev);
        free(r);
        return rc;
    }
    vf_wcfg_default(&cfg);
    if ((rc = vf_recorder_open(&r->vol, &cfg, &r->rec)) != 0) {
        vf_dev_close(r->dev);
        free(r);
        return rc;
    }
    *out = r;
    return 0;
}

int32_t vffs_recorder_set_stream(VffsRecorder *r, uint16_t log, uint8_t stream_id, const VffsStreamInfo *info) {
    vf_sinfo *si;
    int rc;
    if (!r) return inval("null recorder");
    if (!info) return inval("null info");
    if (info->kind < VFFS_KIND_VIDEO || info->kind > VFFS_KIND_META) return inval("bad stream kind");
    if (info->extradata_len && !info->extradata) return inval("null data with non-zero length");
    if (!(si = calloc(1, sizeof *si))) return vf_oom();
    si->kind = info->kind;
    memcpy(si->codec, info->codec, 4);
    si->timebase_num = info->timebase_num;
    si->timebase_den = info->timebase_den;
    si->width = info->width;
    si->height = info->height;
    si->sample_rate = info->sample_rate;
    si->channels = info->channels;
    /* Too large: the length is kept (the writer rejects it), the bytes not. */
    si->extra_len = info->extradata_len > UINT32_MAX ? UINT32_MAX : (uint32_t)info->extradata_len;
    if (info->extradata_len <= VF_MAX_EXTRA && info->extradata_len)
        memcpy(si->extra, info->extradata, info->extradata_len);
    rc = vf_recorder_set_stream(r->rec, log, stream_id, si);
    free(si);
    return rc;
}

int32_t vffs_recorder_append(VffsRecorder *r, uint16_t log, const VffsFrame *f) {
    if (!r) return inval("null recorder");
    if (!f) return inval("null frame");
    if (f->ftype != VFFS_FRAME_KEY && f->ftype != VFFS_FRAME_SEEK_P && f->ftype != VFFS_FRAME_OTHER)
        return inval("bad frame type");
    if (f->len && !f->data) return inval("null data with non-zero length");
    return vf_recorder_append(r->rec, log, f->stream_id, f->ftype, f->pts, f->dts, f->wall_ns, f->data, f->len, NULL);
}

int32_t vffs_recorder_commit(VffsRecorder *r) {
    if (!r) return inval("null recorder");
    return vf_recorder_commit(r->rec);
}

int32_t vffs_recorder_stats(const VffsRecorder *r, VffsStats *out) {
    vf_wstats s;
    if (!r) return inval("null recorder");
    if (!out) return inval("null out");
    vf_recorder_total_stats(r->rec, &s);
    out->payload_bytes = s.payload_bytes;
    out->device_bytes = s.device_bytes;
    out->pad_bytes = s.pad_bytes;
    out->frames = s.frames;
    out->commits = s.commits;
    out->segments_closed = s.segments_closed;
    out->host_waf = s.payload_bytes ? (double)s.device_bytes / (double)s.payload_bytes : 0.0;
    return 0;
}

int32_t vffs_recorder_close(VffsRecorder *r) {
    int rc;
    if (!r) return 0;
    rc = vf_recorder_close(r->rec);
    vf_dev_close(r->dev);
    free(r);
    return rc;
}

/* ------------------------------------------------------------------------
 * Playback
 * ---------------------------------------------------------------------- */

struct VffsReader {
    vf_dev *dev;
    vf_vol vol;
    vf_logs logs;
};

struct VffsClip {
    vf_clip *clip;
    VffsReader *reader;
};

int32_t vffs_reader_open(const char *path, VffsReader **out) {
    VffsReader *r;
    int rc;
    if (!out) return inval("null out");
    if (!path) return inval("null path");
    if (!(r = calloc(1, sizeof *r))) return vf_oom();
    if ((rc = vf_filedev_open(path, 0, &r->dev)) != 0 || (rc = vf_vol_open(r->dev, &r->vol)) != 0 ||
        (rc = vf_logs_init(&r->logs, &r->vol, 8)) != 0) {
        vf_dev_close(r->dev);
        free(r);
        return rc;
    }
    *out = r;
    return 0;
}

int32_t vffs_reader_refresh(VffsReader *r) {
    if (!r) return inval("null reader");
    return vf_logs_refresh(&r->logs);
}

int32_t vffs_reader_logs(const VffsReader *r) {
    if (!r) return inval("null reader");
    return r->vol.sb.nlogs;
}

int64_t vffs_reader_ranges(const VffsReader *r, uint16_t log, VffsRange *out, size_t cap) {
    vf_lreader *lr;
    size_t k;
    int rc;
    if (!r) return inval("null reader");
    /* Building a log's index on first use mutates the reader's cache of
     * per-log readers; the handle is logically const. */
    if ((rc = vf_logs_get((vf_logs *)&r->logs, log, &lr)) != 0) return rc;
    for (k = 0; k < lr->ix.nspans && k < cap; k++) {
        out[k].epoch = lr->ix.spans[k].epoch;
        out[k].t_start = lr->ix.spans[k].t_start;
        out[k].t_end = lr->ix.spans[k].t_end;
    }
    return (int64_t)lr->ix.nspans;
}

int32_t vffs_clip_open(const VffsReader *r, const VffsClipSpec *s, VffsClip **out) {
    vf_logs *logs;
    vf_lreader *lr;
    const vf_span *span = NULL;
    vf_clipspec cs;
    VffsClip *c;
    size_t i;
    int rc;
    if (!r) return inval("null reader");
    if (!s) return inval("null spec");
    if (!out) return inval("null out");
    if (s->t_to <= s->t_from) return inval("t_to must be after t_from");
    logs = (vf_logs *)&r->logs;
    if ((rc = vf_logs_get(logs, s->log, &lr)) != 0) return rc;
    if (s->epoch == VFFS_EPOCH_LATEST) {
        for (i = lr->ix.nspans; i-- > 0;) {
            const vf_span *x = &lr->ix.spans[i];
            if (vf_span_covers(x, s->t_from) || (x->t_start >= s->t_from && x->t_start < s->t_to)) {
                span = x;
                break;
            }
        }
    } else {
        for (i = 0; i < lr->ix.nspans; i++)
            if ((int64_t)lr->ix.spans[i].epoch == s->epoch) {
                span = &lr->ix.spans[i];
                break;
            }
    }
    if (!span) return vf_err(VFFS_ENOTFOUND, "nothing recorded in that range");
    memset(&cs, 0, sizeof cs);
    if (s->audio_log == VFFS_AUDIO_NONE) {
        cs.has_audio = 0;
    } else if (s->audio_log == VFFS_AUDIO_AUTO) {
        uint16_t al;
        uint8_t as;
        if ((rc = vf_logs_find_audio(logs, s->log, &al, &as)) < 0) return rc;
        cs.has_audio = rc == 1;
        cs.audio_log = al;
        cs.audio_stream = as;
        if (!cs.has_audio) cs.audio_log = 0, cs.audio_stream = 0;
    } else if (s->audio_log >= 0) {
        cs.has_audio = 1;
        cs.audio_log = (uint16_t)s->audio_log; /* truncating, as the Rust port */
        cs.audio_stream = s->audio_stream;
    } else {
        return inval("bad audio_log");
    }
    cs.log = s->log;
    cs.stream = s->stream;
    cs.epoch = span->epoch;
    cs.t_from = s->t_from > span->t_start ? s->t_from : span->t_start;
    cs.t_to = s->t_to;
    if (!(c = calloc(1, sizeof *c))) return vf_oom();
    if ((rc = vf_clip_build(logs, &cs, &c->clip)) != 0) {
        free(c);
        return rc;
    }
    c->reader = (VffsReader *)r;
    *out = c;
    return 0;
}

uint64_t vffs_clip_size(const VffsClip *c) { return c ? vf_clip_size(c->clip) : 0; }

int32_t vffs_clip_info(const VffsClip *c, VffsClipInfo *out) {
    const vf_clipinfo *i;
    if (!c) return inval("null clip");
    if (!out) return inval("null out");
    i = vf_clip_info(c->clip);
    out->epoch = i->epoch;
    out->t_start = i->t_start;
    out->t_last = i->t_last;
    out->video_frames = i->video_frames;
    out->audio_frames = i->audio_frames;
    out->fragments = i->fragments;
    out->duration_ms = i->duration_ms;
    out->open_ended = (uint8_t)i->open_ended;
    return 0;
}

int64_t vffs_clip_read(const VffsClip *c, uint64_t off, uint8_t *buf, size_t len) {
    if (!c) return inval("null clip");
    if (!c->reader) return inval("clip has no reader");
    if (len == 0) return 0;
    if (!buf) return inval("null buffer");
    return vf_clip_read(c->clip, &c->reader->logs, off, buf, len);
}

void vffs_clip_free(VffsClip *c) {
    if (!c) return;
    vf_clip_free(c->clip);
    free(c);
}

void vffs_reader_close(VffsReader *r) {
    if (!r) return;
    vf_logs_free(&r->logs);
    vf_dev_close(r->dev);
    free(r);
}
