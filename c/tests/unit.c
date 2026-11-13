/* Unit tests for the C port: CRC32C, 128-bit muldiv, on-disk format
 * round trips and rejections, sidx layout, and audio placement (the tests of
 * vffs-view clip.rs, ported). SPDX-License-Identifier: MIT OR Apache-2.0 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "vffs_int.h"

static int failures;
#define CHECK(c)                                                                \
    do {                                                                        \
        if (!(c)) {                                                             \
            fprintf(stderr, "%s:%d: check failed: %s\n", __FILE__, __LINE__, #c); \
            failures++;                                                         \
        }                                                                       \
    } while (0)

static void test_crc(void) {
    CHECK(vf_crc32c("123456789", 9) == 0xe3069283u);
    CHECK(vf_crc32c("", 0) == 0);
    {
        /* Unaligned starts and every length agree with byte-at-a-time. */
        static uint8_t b[100];
        size_t i, s, n;
        for (i = 0; i < sizeof b; i++) b[i] = (uint8_t)(i * 37 + 1);
        for (s = 0; s < 9; s++)
            for (n = 0; n + s <= sizeof b; n++) {
                uint32_t c = 0xffffffffu;
                size_t k, j;
                for (k = 0; k < n; k++) {
                    c ^= b[s + k];
                    for (j = 0; j < 8; j++) c = c & 1 ? (c >> 1) ^ 0x82f63b78u : c >> 1;
                }
                CHECK(vf_crc32c(b + s, n) == (c ^ 0xffffffffu));
            }
    }
}

static void test_muldiv(void) {
    CHECK(vf_muldiv(1000000000000000000, 48000, 1000000000) == INT64_C(48000000000000));
    CHECK(vf_muldiv(-7, 3, 2) == -10); /* truncates toward zero */
    CHECK(vf_muldiv(7, -3, 2) == -10);
    CHECK(vf_muldiv(-7, -3, -2) == -10);
    CHECK(vf_muldiv(7, 3, -2) == -10);
    CHECK(vf_muldiv(0, -5, -3) == 0);
    CHECK(vf_muldiv(INT64_MAX, INT64_MAX, INT64_MAX) == INT64_MAX);
    CHECK(vf_muldiv(INT64_MIN, 2, 2) == INT64_MIN);
    CHECK(vf_muldiv(INT64_MIN, -1, 1) == INT64_MIN); /* 2^63 wraps */
    CHECK(vf_muldiv(INT64_C(3000000000), INT64_C(3000000000), 1000) == INT64_C(9000000000000000));
}

static void test_superblock(void) {
    vf_mkfs_opts o;
    vf_sb sb, d;
    uint8_t b[VF_BLOCK], u[16];
    memset(u, 5, 16);
    vf_mkfs_defaults(&o, u, 42);
    CHECK(vf_plan(64u << 20, &o, &sb) == 0);
    /* 16 segments: 14 for logs, 41:59 → 5 and 9 (leftover to the heaviest). */
    CHECK(sb.logs[0].nsegs == 5 && sb.logs[1].nsegs == 9 && sb.logs[1].first_seg == 6);
    CHECK(vf_sb_encode(&sb, b) == 0);
    CHECK(vf_sb_decode(b, VF_BLOCK, &d) == 0);
    CHECK(!memcmp(d.vol_uuid, u, 16) && d.created_ns == 42 && !strcmp(d.logs[1].name, "main"));
    b[64 + 16] = 0xc0; /* invalid UTF-8 in a log name (CRC re-sealed) */
    vf_put32(b + 4, vf_crc32c(b + 8, VF_BLOCK - 8));
    CHECK(vf_sb_decode(b, VF_BLOCK, &d) == VFFS_EFORMAT);
    CHECK(vf_sb_decode(b, VF_BLOCK - 1, &d) == VFFS_EFORMAT);
    o.weights[0] = o.weights[1] = 1; /* equal weights: leftovers to the last */
    CHECK(vf_plan(15u << 22, &o, &sb) == 0 && sb.logs[1].nsegs == sb.logs[0].nsegs + 1);
}

static void test_records(void) {
    vf_rechdr h, d;
    vf_buf out = {NULL, 0, 0};
    uint64_t size;
    uint32_t crc;
    memset(&h, 0, sizeof h);
    h.seg_seq = 9;
    h.stream_id = 3;
    h.ftype = VF_SEEKP;
    h.pts = 1000;
    h.dts = 1000 - INT32_MAX;
    CHECK(vf_encode_record(&h, (const uint8_t *)"hello", 5, &out, &size, &crc) == 0);
    CHECK(size == 72 && out.len == 72 && h.total_len == 5);
    CHECK(vf_rec_decode(out.p, &d) == 0 && d.dts == h.dts && d.len == 5 && d.payload_crc == vf_crc32c("hello", 5));
    CHECK(vf_rec_verify_payload(&d, out.p + 64, 5));
    h.dts = h.pts - INT32_MAX - 1; /* delta out of i32 range */
    CHECK(vf_encode_record(&h, (const uint8_t *)"x", 1, &out, &size, &crc) == VFFS_EFORMAT && out.len == 72);
    h.dts = INT64_MIN;
    h.pts = 1; /* pts - dts overflows */
    CHECK(vf_encode_record(&h, (const uint8_t *)"x", 1, &out, &size, &crc) == VFFS_EFORMAT);
    h.pts = h.dts = 0;
    h.flags = VF_FRAG_FIRST | VF_FRAG_LAST;
    CHECK(vf_encode_record(&h, (const uint8_t *)"x", 1, &out, &size, &crc) == VFFS_EFORMAT);
    h.flags = 0;
    h.ftype = VF_PAD; /* PAD needs the PAD stream id */
    CHECK(vf_encode_record(&h, (const uint8_t *)"x", 1, &out, &size, &crc) == VFFS_EFORMAT);
    out.len = 0;
    CHECK(vf_encode_pad(9, 1, 72, crc, 5, 128, &out, &crc) == 0 && out.len == 128);
    CHECK(vf_encode_pad(9, 1, 72, crc, 5, 60, &out, &crc) == VFFS_EFORMAT);
    vf_buf_free(&out);
}

static void test_summary_and_dir(void) {
    vf_summary *s = calloc(1, sizeof *s), *d = calloc(1, sizeof *d);
    uint8_t b[VF_BLOCK];
    vf_dirent e[3], de[VF_MAX_DIR];
    vf_buf out = {NULL, 0, 0};
    size_t n;
    s->seg_seq = 4;
    s->nraps = VF_MAX_RAPS;
    s->raps[VF_MAX_RAPS - 1].ftype = VF_KEY;
    {
        size_t i;
        for (i = 0; i < VF_MAX_RAPS; i++) s->raps[i].ftype = VF_KEY;
    }
    CHECK(vf_summary_encode(s, VF_MAX_RAPS + 1, b) == 0);
    CHECK(vf_summary_decode(b, VF_BLOCK, d) == 0 && d->nraps == VF_MAX_RAPS && (d->flags & VF_SUM_TRUNCATED));
    b[VF_SUM_HDR + 5] = VF_OTHER; /* a non-RAP in the table */
    vf_put32(b + 4, vf_crc32c(b + 8, VF_BLOCK - 8));
    CHECK(vf_summary_decode(b, VF_BLOCK, d) == VFFS_EFORMAT);
    memset(e, 0, sizeof e);
    e[0].seg_seq = 1;
    e[1].seg_seq = 2;
    e[2].seg_seq = 2; /* not increasing */
    CHECK(vf_encode_dir(e, 3, &out) == 0 && out.len == vf_dir_payload_len(3));
    CHECK(vf_decode_dir(out.p, out.len, de, &n) == VFFS_EFORMAT);
    CHECK(vf_decode_dir(out.p, vf_dir_payload_len(2), de, &n) == VFFS_EFORMAT); /* count mismatch */
    out.len = 0;
    CHECK(vf_encode_dir(e, 2, &out) == 0 && vf_decode_dir(out.p, out.len, de, &n) == 0 && n == 2);
    vf_buf_free(&out);
    free(s);
    free(d);
}

static void test_sidx(void) {
    vf_sidxref r[2] = {{100, 9000, 1}, {50, 3000, 0}};
    vf_buf b = {NULL, 0, 0};
    CHECK(vf_mp4_sidx(&b, 1, 90000, 0, r, 2) == 0);
    CHECK(b.len == 12 + 28 + 24 && !memcmp(b.p + 4, "sidx", 4));
    CHECK(b.p[38] == 0 && b.p[39] == 2 && b.p[43] == 100 && (b.p[48] & 0x80) && !(b.p[60] & 0x80));
    vf_buf_free(&b);
}

/* --- place_audio (clip.rs tests) --------------------------------------- */

#define D 1024
#define TB 48000

static size_t audio_times(int64_t *t, size_t n, double ppm, const size_t *drop, size_t ndrop) {
    double nominal = (double)D * (double)VF_NS / TB;
    size_t k, m = 0, j;
    for (k = 0; k < n; k++) {
        int skip = 0;
        for (j = 0; j < ndrop; j++) skip |= drop[j] == k;
        if (!skip) t[m++] = (int64_t)((double)k * nominal * (1.0 + ppm * 1e-6));
    }
    return m;
}

static void frags(int64_t (*a)[2], int64_t *e, int64_t secs) {
    int64_t s;
    for (s = 0; s < secs; s++) {
        a[s][0] = s * VF_NS;
        a[s][1] = s * TB;
        e[s] = (s + 1) * VF_NS;
    }
}

/* Placed frames never overlap and each plays within D of its wall time. */
static void check_placed(const vf_placed *p, size_t np, const int64_t *t, int64_t (*a)[2]) {
    int64_t end = 0;
    size_t x, i;
    for (x = 0; x < np; x++) {
        int64_t pos = (int64_t)p[x].base;
        CHECK(pos >= end);
        for (i = 0; i < p[x].n; i++) {
            int64_t target = a[p[x].frag][1] + (t[p[x].frames[i]] - a[p[x].frag][0]) * TB / VF_NS;
            CHECK(llabs(pos - target) <= D);
            pos += p[x].durations[i];
        }
        end = pos;
    }
}

static int end_to_end(const vf_placed *p, size_t np) {
    size_t x, i;
    for (x = 0; x < np; x++)
        for (i = 0; i < p[x].n; i++)
            if (p[x].durations[i] != D) return 0;
    for (x = 1; x < np; x++)
        if (p[x - 1].base + p[x - 1].n * (uint64_t)D != p[x].base) return 0;
    return 1;
}

static void test_place_audio(void) {
    static int64_t a[600][2], e[600], t[600 * 47];
    vf_placed *p;
    size_t np, dropped, n, i;
    /* Perfect clock: contiguous. */
    frags(a, e, 60);
    n = audio_times(t, 60 * 47, 0.0, NULL, 0);
    CHECK(vf_place_audio((const int64_t(*)[2])a, e, 60, t, n, TB, D, &p, &np, &dropped) == 0);
    CHECK(dropped == 0);
    check_placed(p, np, t, a);
    CHECK(end_to_end(p, np));
    vf_placed_free(p, np);
    /* Drift both ways stays in sync. */
    frags(a, e, 600);
    {
        double ppms[2] = {-300.0, 300.0};
        int k;
        for (k = 0; k < 2; k++) {
            size_t kept = 0, inside = 0;
            n = audio_times(t, 600 * 47, ppms[k], NULL, 0);
            CHECK(vf_place_audio((const int64_t(*)[2])a, e, 600, t, n, TB, D, &p, &np, &dropped) == 0);
            check_placed(p, np, t, a);
            for (i = 0; i < np; i++) kept += p[i].n;
            for (i = 0; i < n; i++) inside += t[i] < 600 * VF_NS;
            CHECK(kept + dropped == inside);
            if (ppms[k] < 0)
                CHECK(dropped >= 6 && dropped <= 10);
            else
                CHECK(dropped == 0);
            vf_placed_free(p, np);
        }
    }
    /* Capture jitter of up to ±8 ms is absorbed. */
    frags(a, e, 120);
    {
        uint64_t x = 12345;
        n = audio_times(t, 120 * 47, 0.0, NULL, 0);
        for (i = 0; i < n; i++) {
            x = x * 6364136223846793005ULL + 1442695040888963407ULL;
            t[i] += (int64_t)((x >> 33) % 16000001) - 8000000;
        }
        t[0] = 0;
        if (t[1] < t[0] + 1) t[1] = t[0] + 1;
        CHECK(vf_place_audio((const int64_t(*)[2])a, e, 120, t, n, TB, D, &p, &np, &dropped) == 0);
        CHECK(dropped == 0);
        CHECK(end_to_end(p, np));
        vf_placed_free(p, np);
    }
    /* Gaps stay gaps. */
    frags(a, e, 10);
    {
        static const size_t drop[4] = {100, 101, 102, 300};
        int64_t full[104], want;
        size_t i103 = 0, x;
        int64_t pos103 = -1, pos102 = -1;
        n = audio_times(t, 470, 0.0, drop, 4);
        CHECK(vf_place_audio((const int64_t(*)[2])a, e, 10, t, n, TB, D, &p, &np, &dropped) == 0);
        CHECK(dropped == 0);
        check_placed(p, np, t, a);
        audio_times(full, 104, 0.0, NULL, 0);
        want = full[103];
        for (i = 0; i < n; i++)
            if (t[i] == want) i103 = i;
        for (x = 0; x < np; x++) {
            int64_t pos = (int64_t)p[x].base;
            for (i = 0; i < p[x].n; i++) {
                if (p[x].frames[i] == i103) pos103 = pos;
                if (p[x].frames[i] == i103 - 1) pos102 = pos;
                pos += p[x].durations[i];
            }
        }
        CHECK(pos103 >= 0 && pos102 >= 0 && llabs(pos103 - pos102 - 4 * D) <= 1);
        vf_placed_free(p, np);
    }
}

int main(void) {
    test_crc();
    test_muldiv();
    test_superblock();
    test_records();
    test_summary_and_dir();
    test_sidx();
    test_place_audio();
    if (failures) {
        fprintf(stderr, "%d failures\n", failures);
        return 1;
    }
    printf("unit tests passed\n");
    return 0;
}
