#ifndef PANE_PW_CAPTURE_H
#define PANE_PW_CAPTURE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define PANE_PW_MAX_PLANES 4
#define PANE_PW_MAX_DAMAGE 64

typedef enum PanePwBufferKind {
    PANE_PW_BUF_NONE = 0,
    PANE_PW_BUF_DMABUF = 1,
    PANE_PW_BUF_CPU_PTR = 2,
} PanePwBufferKind;

typedef enum PanePwPixelFormat {
    PANE_PW_FMT_UNKNOWN = 0,
    PANE_PW_FMT_BGRX = 1,
    PANE_PW_FMT_BGRA = 2,
    PANE_PW_FMT_RGBX = 3,
    PANE_PW_FMT_RGBA = 4,
    PANE_PW_FMT_NV12 = 5,
} PanePwPixelFormat;

typedef struct PanePwRect {
    int32_t x;
    int32_t y;
    uint32_t width;
    uint32_t height;
} PanePwRect;

typedef struct PanePwPlane {
    int fd;
    uint32_t offset;
    uint32_t stride;
    uint32_t size;
    const uint8_t *cpu_data;
} PanePwPlane;

typedef struct PanePwCursorInfo {
    bool valid;
    uint32_t id;
    int32_t x;
    int32_t y;
    int32_t hotspot_x;
    int32_t hotspot_y;
    bool has_bitmap;
    bool visible;
    PanePwPixelFormat bitmap_format;
    uint32_t bitmap_width;
    uint32_t bitmap_height;
    int32_t bitmap_stride;
    const uint8_t *bitmap_data;
    uint32_t bitmap_data_size;
} PanePwCursorInfo;

typedef struct PanePwFrame {
    uint64_t capture_us;
    uint64_t pts_ns;
    uint64_t seq;
    uint32_t width;
    uint32_t height;
    PanePwPixelFormat format;
    uint64_t drm_modifier;
    PanePwBufferKind buffer_kind;
    bool has_video_data;
    uint32_t num_planes;
    PanePwPlane planes[PANE_PW_MAX_PLANES];
    bool has_damage_meta;
    uint32_t num_damage;
    PanePwRect damage[PANE_PW_MAX_DAMAGE];
    PanePwCursorInfo cursor;
} PanePwFrame;

typedef void (*PanePwFrameCallback)(void *user_data, const PanePwFrame *frame);
typedef void (*PanePwStateCallback)(void *user_data, int state_code, const char *error_msg);

typedef struct PanePwStream PanePwStream;

PanePwStream *pane_pw_stream_start(
    const char *target_object,
    uint32_t target_width,
    uint32_t target_height,
    bool lock_size,
    uint32_t max_fps,
    /* Memory layouts of GPU buffers the encoder can read, best first. */
    const uint64_t *modifiers,
    uint32_t num_modifiers,
    PanePwFrameCallback on_frame,
    PanePwStateCallback on_state,
    void *user_data,
    char *err_buf,
    size_t err_buf_len
);

void pane_pw_stream_stop(PanePwStream *stream);

#ifdef __cplusplus
}
#endif

#endif /* PANE_PW_CAPTURE_H */
