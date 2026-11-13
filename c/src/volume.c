/* Volume creation (mkfs), superblock discovery, segment probing (§7.1),
 * record scanning (§7.2 step 4) and head finding (§7.2). Port of
 * volume.rs and recover.rs. SPDX-License-Identifier: MIT OR Apache-2.0 */

#include <stdlib.h>

#include "vffs_int.h"

/* ------------------------------------------------------------------------
 * mkfs
 * ---------------------------------------------------------------------- */

void vf_mkfs_defaults(vf_mkfs_opts *o, const uint8_t uuid[16], uint64_t created_ns) {
    memset(o, 0, sizeof *o);
    o->seg_size = 4u << 20;
    o->pad_unit = 4096;
    o->nlogs = 2;
    strcpy(o->names[0], "sub");
    o->weights[0] = 41;
    strcpy(o->names[1], "main");
    o->weights[1] = 59;
    memcpy(o->vol_uuid, uuid, 16);
    o->created_ns = created_ns;
}

int vf_plan(uint64_t dev_bytes, const vf_mkfs_opts *o, vf_sb *sb) {
    uint64_t seg = o->seg_size, total, avail, wsum = 0, sum = 0, next = 1, counts[VF_MAX_LOGS];
    uint16_t i, heaviest = 0;
    int rc;
    if (seg == 0) return vf_err(VFFS_EINVAL, "segment size 0");
    total = dev_bytes / seg;
    if (o->nlogs == 0) return vf_err(VFFS_EINVAL, "at least one log is required");
    if (o->nlogs > VF_MAX_LOGS) return vf_err(VFFS_EFORMAT, "format error: invalid field: nlogs");
    if (total < 2 + 2 * (uint64_t)o->nlogs)
        return vf_err(VFFS_EINVAL, "device too small: %llu segments of %llu bytes", (unsigned long long)total,
                      (unsigned long long)seg);
    avail = total - 2;
    for (i = 0; i < o->nlogs; i++) wsum += o->weights[i];
    if (wsum == 0) return vf_err(VFFS_EINVAL, "log weights sum to zero");
    for (i = 0; i < o->nlogs; i++) {
        counts[i] = avail * o->weights[i] / wsum;
        sum += counts[i];
        if (o->weights[i] >= o->weights[heaviest]) heaviest = i; /* last of equals, as max_by_key */
    }
    counts[heaviest] += avail - sum; /* rounding leftovers to the heaviest log */
    memset(sb, 0, sizeof *sb);
    for (i = 0; i < o->nlogs; i++) {
        if (counts[i] < 2)
            return vf_err(VFFS_EINVAL, "log '%s' would get %llu segments (min 2)", o->names[i],
                          (unsigned long long)counts[i]);
        if (counts[i] > UINT32_MAX) return vf_err(VFFS_EINVAL, "too many segments");
        sb->logs[i].log_id = i;
        sb->logs[i].first_seg = (uint32_t)next;
        sb->logs[i].nsegs = (uint32_t)counts[i];
        memcpy(sb->logs[i].name, o->names[i], sizeof sb->logs[i].name);
        next += counts[i];
    }
    sb->nlogs = o->nlogs;
    memcpy(sb->vol_uuid, o->vol_uuid, 16);
    sb->pad_unit = o->pad_unit;
    sb->seg_size = o->seg_size;
    sb->dev_bytes = dev_bytes;
    sb->created_ns = o->created_ns;
    if ((rc = vf_sb_validate(sb)) != 0) return vf_err(rc, "format error: invalid field: %s", vf_fmt_reason());
    return 0;
}

static int zero_range(vf_dev *d, uint64_t off, uint64_t len) {
    const uint64_t chunk = 1u << 20;
    uint8_t *z;
    int rc = 0;
    if (!len) return 0;
    z = calloc(1, (size_t)(len < chunk ? len : chunk));
    if (!z) return vf_oom();
    while (len && !rc) {
        uint64_t n = len < chunk ? len : chunk;
        rc = d->ops->write(d, z, (size_t)n, off);
        off += n;
        len -= n;
    }
    free(z);
    return rc ? vf_io(rc, "zeroing") : 0;
}

int vf_mkfs(vf_dev *d, const vf_mkfs_opts *o, vf_sb *sb) {
    uint8_t block[VF_BLOCK];
    uint64_t seg, tail;
    uint16_t i;
    int rc = vf_plan(d->size, o, sb);
    if (rc) return rc;
    seg = sb->seg_size;
    if (o->discard && d->ops->discard)
        for (i = 0; i < sb->nlogs; i++)
            (void)d->ops->discard(d, sb->logs[i].first_seg * seg, sb->logs[i].nsegs * seg);
    if ((rc = zero_range(d, VF_BLOCK, 64 * 1024 - VF_BLOCK)) != 0) return rc;
    tail = (vf_sb_sb1_seg(sb) + 1) * seg;
    if ((rc = zero_range(d, tail, (d->size - tail) / VF_SECTOR * VF_SECTOR)) != 0) return rc;
    if ((rc = vf_sb_encode(sb, block)) != 0) return vf_err(rc, "format error: %s", vf_fmt_reason());
    if ((rc = d->ops->write(d, block, VF_BLOCK, 0)) != 0) return vf_io(rc, "writing SB0");
    if ((rc = d->ops->write(d, block, VF_BLOCK, vf_sb_sb1_seg(sb) * seg)) != 0) return vf_io(rc, "writing SB1");
    if ((rc = d->ops->flush(d)) != 0) return vf_io(rc, "flush");
    return 0;
}

/* ------------------------------------------------------------------------
 * Volume
 * ---------------------------------------------------------------------- */

int vf_vol_open(vf_dev *d, vf_vol *v) {
    uint8_t b[VF_BLOCK];
    uint64_t size = d->size, s;
    vf_sb sb;
    if (size >= VF_BLOCK && d->ops->read(d, b, VF_BLOCK, 0) == 0 && vf_sb_decode(b, VF_BLOCK, &sb) == 0 &&
        sb.dev_bytes <= size) {
        v->dev = d;
        v->sb = sb;
        v->backup = 0;
        return 0;
    }
    /* SB1: at the start of the last whole segment, for every legal size. */
    for (s = VF_MIN_SEG; s <= VF_MAX_SEG; s *= 2) {
        uint64_t off;
        if (size / s < 4) continue;
        off = (size / s - 1) * s;
        if (d->ops->read(d, b, VF_BLOCK, off) == 0 && vf_sb_decode(b, VF_BLOCK, &sb) == 0 && sb.dev_bytes <= size &&
            sb.seg_size == s && vf_sb_sb1_seg(&sb) * s == off) {
            v->dev = d;
            v->sb = sb;
            v->backup = 1;
            return 0;
        }
    }
    return vf_err(VFFS_EFORMAT, "no valid VFFS superblock found");
}

int vf_seg_offset(const vf_vol *v, uint16_t log, uint32_t idx, uint64_t *off) {
    const vf_logdesc *l;
    if (log >= v->sb.nlogs) return vf_err(VFFS_EINVAL, "no log %u", (unsigned)log);
    l = &v->sb.logs[log];
    if (idx >= l->nsegs) return vf_err(VFFS_EINVAL, "segment %u out of range for log %u", idx, (unsigned)log);
    *off = ((uint64_t)l->first_seg + idx) * v->sb.seg_size;
    return 0;
}

static int hdr_current(const vf_vol *v, const vf_seghdr *h, uint16_t log, uint32_t idx) {
    return !memcmp(h->vol_uuid, v->sb.vol_uuid, 16) && h->log_id == log && h->seg_idx == idx;
}

int vf_probe(const vf_vol *v, uint16_t log, uint32_t idx, vf_seghdr *h) {
    uint8_t b[VF_BLOCK];
    uint64_t off = 0;
    int rc = vf_seg_offset(v, log, idx, &off);
    if (rc) return rc;
    if (v->dev->ops->read(v->dev, b, VF_BLOCK, off) != 0) return VF_PROBE_ERR;
    if (vf_seghdr_decode(b, VF_BLOCK, h) == 0 && hdr_current(v, h, log, idx)) return VF_PROBE_CUR;
    return VF_PROBE_NONE;
}

int vf_read_segment(const vf_vol *v, uint16_t log, uint32_t idx, uint8_t *buf) {
    uint64_t off = 0;
    int rc = vf_seg_offset(v, log, idx, &off);
    if (rc) return rc;
    rc = v->dev->ops->read(v->dev, buf, v->sb.seg_size, off);
    return rc ? vf_io(rc, "reading segment") : 0;
}

int vf_read_dir(const vf_vol *v, uint16_t log, uint32_t idx, uint64_t seq, size_t max_entries, vf_seghdr *h,
                vf_dirent *ents, size_t *nents, int *has_ents) {
    uint64_t off = 0, want, len;
    uint8_t *b;
    vf_rechdr r;
    const size_t o = VF_DATA_OFF, p = VF_DATA_OFF + VF_REC_HDR;
    int rc = vf_seg_offset(v, log, idx, &off);
    if (rc) return rc;
    want = VF_DATA_OFF + VF_REC_HDR + vf_dir_payload_len(max_entries);
    len = vf_align_up(want, VF_BLOCK);
    if (len > vf_summary_off(v->sb.seg_size)) len = vf_summary_off(v->sb.seg_size);
    b = malloc((size_t)len);
    if (!b) return vf_oom();
    *has_ents = 0;
    if (v->dev->ops->read(v->dev, b, (size_t)len, off) != 0 || vf_seghdr_decode(b, VF_BLOCK, h) != 0 ||
        !hdr_current(v, h, log, idx) || h->seg_seq != seq) {
        free(b);
        return 0;
    }
    if (vf_rec_decode(b + o, &r) == 0 && r.ftype == VF_DIR && r.seg_seq == seq && r.rec_idx == 0 &&
        !(r.flags & VF_FRAG_MASK) && r.prev_crc == vf_get32(b + 4) && r.len <= len - p &&
        vf_rec_verify_payload(&r, b + p, r.len) && vf_decode_dir(b + p, r.len, ents, nents) == 0)
        *has_ents = 1;
    free(b);
    return 1;
}

int vf_read_summary(const vf_vol *v, uint16_t log, uint32_t idx, uint64_t seq, uint32_t hdr_crc, vf_summary *s) {
    uint8_t b[VF_BLOCK];
    uint64_t off = 0;
    int rc = vf_seg_offset(v, log, idx, &off);
    if (rc) return rc;
    off += vf_summary_off(v->sb.seg_size);
    if ((rc = v->dev->ops->read(v->dev, b, VF_BLOCK, off)) != 0) return vf_io(rc, "reading summary");
    return vf_summary_decode(b, VF_BLOCK, s) == 0 && s->seg_seq == seq && s->hdr_crc == hdr_crc;
}

/* ------------------------------------------------------------------------
 * Record scanning
 * ---------------------------------------------------------------------- */

int vf_scan_segment(const uint8_t *seg, uint32_t seg_size, uint64_t seq, vf_scan *out) {
    uint32_t data_end = vf_summary_off(seg_size), off = VF_DATA_OFF;
    uint32_t prev_crc = vf_get32(seg + 4); /* the first record chains to the header */
    out->n = 0;
    for (;;) {
        vf_rechdr h;
        uint64_t size;
        vf_scanrec *r;
        if (data_end - off < VF_REC_HDR) {
            out->stop = VF_STOP_FULL;
            break;
        }
        if (vf_rec_decode(seg + off, &h) != 0) {
            out->stop = VF_STOP_BAD_HEADER;
            break;
        }
        if (h.seg_seq != seq) {
            out->stop = VF_STOP_SEQ;
            break;
        }
        if (h.rec_idx != out->n) {
            out->stop = VF_STOP_IDX;
            break;
        }
        if (h.prev_crc != prev_crc) {
            out->stop = VF_STOP_CHAIN;
            break;
        }
        size = vf_record_size(h.len);
        if (off + size > data_end) {
            out->stop = VF_STOP_OVERFLOW;
            break;
        }
        if (!vf_rec_verify_payload(&h, seg + off + VF_REC_HDR, h.len)) {
            out->stop = VF_STOP_BAD_PAYLOAD;
            break;
        }
        r = vf_grow(out->recs, &out->cap, out->n + 1, sizeof *out->recs);
        if (!r) return vf_oom();
        out->recs = r;
        r = &out->recs[out->n++];
        r->offset = off;
        r->hdr = h;
        r->hdr_crc = vf_get32(seg + off + 4);
        prev_crc = r->hdr_crc;
        off += (uint32_t)size;
    }
    out->end = off;
    return 0;
}

void vf_scan_free(vf_scan *s) {
    free(s->recs);
    s->recs = NULL;
    s->n = s->cap = 0;
}

/* ------------------------------------------------------------------------
 * Head finding (§7.2)
 * ---------------------------------------------------------------------- */

int vf_find_head(const vf_vol *v, uint16_t log, uint32_t *head_idx, vf_seghdr *head) {
    uint32_t n, i, b = 0, lo, hi, idx, win;
    vf_seghdr bh, h;
    int found = 0, rc;
    uint64_t s0;
    if (log >= v->sb.nlogs) return vf_err(VFFS_EINVAL, "no log %u", (unsigned)log);
    n = v->sb.logs[log].nsegs;
    /* Base: the first current segment near the start of the ring. */
    for (i = 0; i < (VF_VERIFY_WINDOW < n ? VF_VERIFY_WINDOW : n); i++) {
        if ((rc = vf_probe(v, log, i, &bh)) < 0) return rc;
        if (rc == VF_PROBE_CUR) {
            b = i;
            found = 1;
            break;
        }
    }
    if (!found) return 0;
    s0 = bh.seg_seq;
    /* Binary search on P(i) := CUR(i) && seq(i) >= s0: true at lo, false at hi. */
    lo = b;
    *head = bh;
    hi = n;
    while (hi - lo > 1) {
        uint32_t mid = lo + (hi - lo) / 2, j;
        int verdict = 0; /* 0: false (or all unreadable), 1: true at j */
        for (j = mid; j < hi; j++) {
            if ((rc = vf_probe(v, log, j, &h)) < 0) return rc;
            if (rc == VF_PROBE_ERR) continue;
            if (rc == VF_PROBE_CUR && h.seg_seq >= s0) {
                verdict = 1;
                lo = j;
                *head = h;
            }
            break;
        }
        if (!verdict) hi = mid;
    }
    /* Verify: nothing newer within the window past the candidate. */
    idx = lo;
    win = VF_VERIFY_WINDOW < n - 1 ? VF_VERIFY_WINDOW : n - 1;
    for (;;) {
        uint32_t k;
        int moved = 0;
        for (k = 1; k <= win; k++) {
            uint32_t j = (uint32_t)(((uint64_t)idx + k) % n);
            if ((rc = vf_probe(v, log, j, &h)) < 0) return rc;
            if (rc == VF_PROBE_CUR && h.seg_seq > head->seg_seq) {
                idx = j;
                *head = h;
                moved = 1;
                break;
            }
        }
        if (!moved) break;
    }
    *head_idx = idx;
    return 1;
}
