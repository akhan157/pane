#ifndef PANE_VAAPI_ENCODE_H
#define PANE_VAAPI_ENCODE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define PANE_VAAPI_CODEC_HEVC 0
#define PANE_VAAPI_CODEC_H264 1


#define PANE_VAAPI_FMT_BGRX 1
#define PANE_VAAPI_FMT_BGRA 2
#define PANE_VAAPI_FMT_RGBX 3
#define PANE_VAAPI_FMT_RGBA 4
#define PANE_VAAPI_FMT_NV12 5

typedef struct PaneVaapiRoi {
    int32_t left;
    int32_t top;
    int32_t right;
    int32_t bottom;
    /* Fractional QP offset in [-1.0, 1.0]: negative = finer QP (sharper), positive = coarser QP. */
    float qoffset;
} PaneVaapiRoi;

typedef struct PaneVaapiDmaBufInput {
    uint32_t width;
    uint32_t height;
    uint32_t format; /* PANE_VAAPI_FMT_* */
    uint64_t drm_modifier;
    uint32_t num_planes;
    int fds[4];
    uint32_t offsets[4];
    uint32_t pitches[4];
    uint32_t sizes[4];
} PaneVaapiDmaBufInput;

typedef struct PaneVaapiPacket {
    uint8_t *data;
    size_t size;
    bool is_keyframe;
    int64_t pts;
} PaneVaapiPacket;

typedef struct PaneVaapiProbeInfo {
    char driver_vendor[128];
    bool hevc_enc;
    bool h264_enc;
    bool vpp_supported;
    uint32_t hevc_max_roi_regions;
    uint32_t h264_max_roi_regions;
} PaneVaapiProbeInfo;

typedef struct PaneVaapiEncoder PaneVaapiEncoder;

int pane_vaapi_probe(
    const char *render_node,
    PaneVaapiProbeInfo *out_info,
    char *err_buf,
    size_t err_buf_len
);

PaneVaapiEncoder *pane_vaapi_encoder_create(
    const char *render_node,
    int codec,
    uint32_t width,
    uint32_t height,
    int base_qp,
    uint32_t nominal_fps,
    char *err_buf,
    size_t err_buf_len
);

void pane_vaapi_encoder_destroy(PaneVaapiEncoder *enc);

/* Converts a frame into the encoder's GPU cache without encoding it. With `wait`, returns only
 * once the source buffer has been read and may be reused by its owner. */
int pane_vaapi_encoder_load_dmabuf(
    PaneVaapiEncoder *enc,
    const PaneVaapiDmaBufInput *input,
    bool wait,
    char *err_buf,
    size_t err_buf_len
);

int pane_vaapi_encoder_load_cpu_bgra(
    PaneVaapiEncoder *enc,
    const uint8_t *bgra,
    uint32_t stride,
    uint32_t width,
    uint32_t height,
    bool is_rgba_order,
    char *err_buf,
    size_t err_buf_len
);

/* Encodes the most recently loaded frame. May be called repeatedly, e.g. at a finer QP. */
int pane_vaapi_encoder_encode_last(
    PaneVaapiEncoder *enc,
    bool force_keyframe,
    int64_t pts,
    const PaneVaapiRoi *rois,
    uint32_t num_rois,
    PaneVaapiPacket *out_pkt,
    char *err_buf,
    size_t err_buf_len
);

void pane_vaapi_packet_free(PaneVaapiPacket *pkt);

/* Self-test helper: creates a real GPU BGRA surface on the encoder's VADisplay,
 * renders a synthetic desktop pattern into it, and exports it as a DRM PRIME DMA-BUF. */
int pane_vaapi_create_test_dmabuf(
    PaneVaapiEncoder *enc,
    uint32_t width,
    uint32_t height,
    uint32_t pattern_seed,
    PaneVaapiDmaBufInput *out_dmabuf,
    uint32_t *out_surface_id,
    char *err_buf,
    size_t err_buf_len
);

void pane_vaapi_release_test_dmabuf(
    PaneVaapiEncoder *enc,
    PaneVaapiDmaBufInput *dmabuf,
    uint32_t surface_id
);

#ifdef __cplusplus
}
#endif

#endif /* PANE_VAAPI_ENCODE_H */
