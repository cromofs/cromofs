/* Corrupt an image, then re-seal CRCs so the corruption reaches the
 * decoders' field checks instead of stopping at a CRC mismatch: superblocks,
 * segment headers and summaries (4 KiB blocks), and record headers.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 *
 *   mangle IMAGE SEED MUTATIONS */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "vffs_int.h"

static uint64_t rng;
static uint64_t rnd(void) {
    rng ^= rng >> 12;
    rng ^= rng << 25;
    rng ^= rng >> 27;
    return rng * 0x2545F4914F6CDD1DULL;
}

int main(int argc, char **argv) {
    FILE *f;
    long size, i, n;
    uint8_t *img;
    uint64_t off;
    if (argc != 4) return 2;
    if (!(f = fopen(argv[1], "r+b")) || fseek(f, 0, SEEK_END) != 0 || (size = ftell(f)) <= 0) return 1;
    rewind(f);
    img = malloc((size_t)size);
    if (!img || fread(img, 1, (size_t)size, f) != (size_t)size) return 1;
    rng = strtoull(argv[2], NULL, 10) * 0x9E3779B97F4A7C15ULL | 1;
    n = strtol(argv[3], NULL, 10);
    for (i = 0; i < n; i++) {
        /* Aim at structure: block starts, record headers, or anywhere. */
        uint64_t k = rnd() % 4, len = 1 + rnd() % 8, j;
        off = rnd() % (uint64_t)size;
        if (k == 0) off = off / VF_BLOCK * VF_BLOCK + rnd() % 64;
        if (k == 1) off = off / VF_BLOCK * VF_BLOCK + rnd() % 128;
        for (j = 0; j < len && off + j < (uint64_t)size; j++) {
            switch (rnd() % 4) {
            case 0: img[off + j] = 0; break;
            case 1: img[off + j] = 0xff; break;
            case 2: img[off + j] ^= (uint8_t)(1u << (rnd() % 8)); break;
            default: img[off + j] = (uint8_t)rnd(); break;
            }
        }
    }
    /* Re-seal: 4 KiB blocks with a known magic, and record headers. */
    for (off = 0; off + VF_BLOCK <= (uint64_t)size; off += VF_BLOCK) {
        uint32_t m = vf_get32(img + off);
        if (m == VF_MAGIC_SB || m == VF_MAGIC_SEG || m == VF_MAGIC_SUM)
            vf_put32(img + off + 4, vf_crc32c(img + off + 8, VF_BLOCK - 8));
    }
    for (off = 0; off + VF_REC_HDR <= (uint64_t)size; off += VF_REC_ALIGN)
        if (vf_get32(img + off) == VF_MAGIC_REC && rnd() % 4) /* most, not all */
            vf_put32(img + off + 4, vf_crc32c(img + off + 8, VF_REC_HDR - 8));
    rewind(f);
    if (fwrite(img, 1, (size_t)size, f) != (size_t)size) return 1;
    fclose(f);
    free(img);
    return 0;
}
