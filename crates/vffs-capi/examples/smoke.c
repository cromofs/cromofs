/* VFFS C API smoke test: record 10 s of (fake) H.264 frames into a
 * formatted volume, then synthesize the 2..8 s clip and write it out.
 *
 *   cc -I crates/vffs-capi/include crates/vffs-capi/examples/smoke.c \
 *      target/release/libvffs_capi.a -lpthread -ldl -lm -o smoke
 *   ./smoke vol.img clip.mp4
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#include "vffs.h"

#define CHECK(call)                                                         \
    do {                                                                    \
        int rc_ = (call);                                                   \
        if (rc_ < 0) {                                                      \
            fprintf(stderr, "%s: %d: %s\n", #call, rc_, vffs_last_error()); \
            return 1;                                                       \
        }                                                                   \
    } while (0)

int main(int argc, char **argv) {
    if (argc != 3) {
        fprintf(stderr, "usage: %s VOLUME OUT.mp4\n", argv[0]);
        return 2;
    }
    printf("libvffs %s\n", vffs_version());
    const int64_t SEC = 1000000000LL;
    int64_t t0 = (int64_t)time(NULL) * SEC;

    VffsRecorder *rec = NULL;
    CHECK(vffs_recorder_open(argv[1], &rec));
    static const uint8_t avcc[] = {1, 0x42, 0, 0x1e, 0xff, 0xe0, 0};
    VffsStreamInfo vi = {.kind = VFFS_KIND_VIDEO, .codec = {'a', 'v', 'c', '1'}, .timebase_num = 1,
                         .timebase_den = 90000, .width = 640, .height = 360,
                         .extradata = avcc, .extradata_len = sizeof avcc};
    CHECK(vffs_recorder_set_stream(rec, 1, 0, &vi));
    static uint8_t buf[20000];
    for (int n = 0; n < 300; n++) {
        int key = n % 60 == 0;
        memset(buf, n, sizeof buf);
        VffsFrame f = {.stream_id = 0, .ftype = key ? VFFS_FRAME_KEY : VFFS_FRAME_OTHER,
                       .pts = n * 3000, .dts = n * 3000, .wall_ns = t0 + n * SEC / 30,
                       .data = buf, .len = key ? 20000 : 2000};
        CHECK(vffs_recorder_append(rec, 1, &f));
        if (key || n % 30 == 29) CHECK(vffs_recorder_commit(rec));
    }
    VffsStats st;
    CHECK(vffs_recorder_stats(rec, &st));
    printf("recorded %llu frames, host WAF %.4f\n", (unsigned long long)st.frames, st.host_waf);
    CHECK(vffs_recorder_close(rec));

    VffsReader *rd = NULL;
    CHECK(vffs_reader_open(argv[1], &rd));
    VffsRange r[8];
    int64_t n = vffs_reader_ranges(rd, 1, r, 8);
    CHECK((int)n);
    printf("log 1: %lld clock epoch(s); latest %.1f s long\n", (long long)n, (r[n - 1].t_end - r[n - 1].t_start) / 1e9);
    VffsClipSpec spec = {.log = 1, .stream = 0, .epoch = VFFS_EPOCH_LATEST, .t_from = t0 + 2 * SEC,
                         .t_to = t0 + 8 * SEC, .audio_log = VFFS_AUDIO_NONE};
    VffsClip *clip = NULL;
    CHECK(vffs_clip_open(rd, &spec, &clip));
    VffsClipInfo ci;
    CHECK(vffs_clip_info(clip, &ci));
    uint64_t size = vffs_clip_size(clip);
    FILE *out = fopen(argv[2], "wb");
    if (!out) return 1;
    static uint8_t chunk[65536];
    for (uint64_t off = 0; off < size;) {
        int64_t got = vffs_clip_read(clip, off, chunk, sizeof chunk);
        CHECK((int)got);
        fwrite(chunk, 1, (size_t)got, out);
        off += (uint64_t)got;
    }
    fclose(out);
    printf("clip: %llu bytes, %llu frames, %llu fragments, %llu ms\n", (unsigned long long)size,
           (unsigned long long)ci.video_frames, (unsigned long long)ci.fragments,
           (unsigned long long)ci.duration_ms);
    vffs_clip_free(clip);
    vffs_reader_close(rd);
    return 0;
}
