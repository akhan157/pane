#ifndef PANE_NVENC_ENCODE_H
#define PANE_NVENC_ENCODE_H

#include "vaapi_encode.h" /* codecs, pixel formats and PaneVaapiDmaBufInput */

/* Encoding on Nvidia cards: the frame is an OpenGL ES texture, a shader turns it into NV12 at the
 * encoder's size, CUDA hands that to NVENC. All of it belongs to the driver and is loaded when
 * needed, so other PCs do without. Functions return 0 on success and explain failures in `err`. */

typedef struct PaneNvencEncoder PaneNvencEncoder;

/* `render_node` picks the card; NULL for the first one. */
PaneNvencEncoder *pane_nvenc_create(const char *render_node, int codec, uint32_t width, uint32_t height,
                                    int base_qp, uint32_t fps, char *err, size_t err_len);
void pane_nvenc_destroy(PaneNvencEncoder *enc);

/* Both return once the source is no longer needed. */
int pane_nvenc_load_dmabuf(PaneNvencEncoder *enc, const PaneVaapiDmaBufInput *in, char *err, size_t err_len);
int pane_nvenc_load_cpu(PaneNvencEncoder *enc, const uint8_t *pixels, uint32_t stride, uint32_t width,
                        uint32_t height, bool rgba, char *err, size_t err_len);

/* Encodes the loaded frame, as often as wanted. `qp_delta` holds one value per block of
 * `pane_nvenc_block` pixels, row by row, relative to `base_qp`. `data` stays valid until the next call. */
int pane_nvenc_encode(PaneNvencEncoder *enc, bool force_keyframe, int64_t pts, int8_t *qp_delta, uint32_t count,
                      const uint8_t **data, size_t *size, bool *is_keyframe, char *err, size_t err_len);
uint32_t pane_nvenc_block(int codec);

/* Memory layouts of 32 bit RGB buffers this card can read, at most `max`. Returns how many, or -1. */
int pane_nvenc_modifiers(const char *render_node, uint64_t *out, int max, char *err, size_t err_len);

#endif
