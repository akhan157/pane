/* Pane's own Nvidia encoder for trial.py: `nvenc CODEC FRAMES WIDTH HEIGHT PLAN OUT CSV`, CODEC hevc or h264.
 * cc -O2 -I../crates/pane-host-video/csrc nvenc.c ../crates/pane-host-video/csrc/nvenc_encode.c -o nvenc -ldl */
#include "nvenc_encode.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#define BASE_QP 28
#define CHECK(call) do { if (call) { fprintf(stderr, "%s\n", err); return 1; } } while (0)

static double now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1e3 + t.tv_nsec / 1e6;
}

int main(int argc, char **argv) {
    char err[256] = "";
    if (argc != 8) return 2;
    int codec = strcmp(argv[1], "h264") ? PANE_VAAPI_CODEC_HEVC : PANE_VAAPI_CODEC_H264;
    int w = atoi(argv[3]), h = atoi(argv[4]);
    /* SHRINK=2 encodes at half the size. */
    int shrink = getenv("SHRINK") ? atoi(getenv("SHRINK")) : 1, ew = w / shrink, eh = h / shrink;
    FILE *in = fopen(argv[2], "rb"), *plan = fopen(argv[5], "r"), *out = fopen(argv[6], "wb"), *csv = fopen(argv[7], "w");
    if (!in || !plan || !out || !csv) return 1;
    PaneNvencEncoder *enc = pane_nvenc_create(NULL, codec, ew, eh, BASE_QP, 60, err, sizeof(err));
    CHECK(!enc);
    int block = pane_nvenc_block(codec), cols = (ew + block - 1) / block, rows = (eh + block - 1) / block;
    int8_t *map = malloc(cols * rows);
    size_t size = (size_t)w * h * 4;
    uint8_t *pic = malloc(size);
    int n, key, qp, bg, x, y, rw, rh, i = 0;
    double loading = 0;
    while (fscanf(plan, "%d %d %d %d %d %d %d %d", &n, &key, &qp, &bg, &x, &y, &rw, &rh) == 8) {
        if (fseek(in, (long)(n * size), SEEK_SET) || fread(pic, 1, size, in) != size) return 1;
        double start = now();
        CHECK(pane_nvenc_load_cpu(enc, pic, w * 4, w, h, false, err, sizeof(err)));
        loading += now() - start;
        for (int r = 0; r < rows; r++) for (int c = 0; c < cols; c++) {
            int in_region = !rw || (c >= x / block && c * block < x + rw && r >= y / block && r * block < y + rh);
            map[r * cols + c] = (in_region ? qp : bg) - BASE_QP;
        }
        const uint8_t *data;
        size_t bytes;
        bool is_key;
        start = now();
        CHECK(pane_nvenc_encode(enc, key, i, map, cols * rows, &data, &bytes, &is_key, err, sizeof(err)));
        fprintf(csv, "%zu,%.2f\n", bytes, now() - start);
        if (is_key != (i == 0 || key)) { fprintf(stderr, "frame %d: keyframe %d\n", i, is_key); return 1; }
        fwrite(data, 1, bytes, out);
        i++;
    }
    fprintf(stderr, "uploading and converting: %.2f ms per frame\n", loading / i);
    pane_nvenc_destroy(enc);
    fclose(out); fclose(csv);
    return 0;
}
