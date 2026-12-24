#define _GNU_SOURCE
#include "vaapi_encode.h"

#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include <libavcodec/avcodec.h>
#include <libavutil/avutil.h>
#include <libavutil/error.h>
#include <libavutil/frame.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_vaapi.h>
#include <libavutil/imgutils.h>
#include <libavutil/opt.h>

#include <va/va.h>
#include <va/va_drm.h>
#include <va/va_drmcommon.h>
#include <va/va_vpp.h>

#define PANE_FOURCC(a, b, c, d) \
    ((uint32_t)(a) | ((uint32_t)(b) << 8) | ((uint32_t)(c) << 16) | ((uint32_t)(d) << 24))

#define PANE_DRM_FORMAT_XRGB8888 PANE_FOURCC('X', 'R', '2', '4')
#define PANE_DRM_FORMAT_ARGB8888 PANE_FOURCC('A', 'R', '2', '4')
#define PANE_DRM_FORMAT_XBGR8888 PANE_FOURCC('X', 'B', '2', '4')
#define PANE_DRM_FORMAT_ABGR8888 PANE_FOURCC('A', 'B', '2', '4')
#define PANE_DRM_FORMAT_NV12     PANE_FOURCC('N', 'V', '1', '2')

struct PaneVaapiEncoder {
    AVBufferRef *hw_device_ctx;
    AVBufferRef *hw_frames_ctx;
    AVCodecContext *codec_ctx;
    AVPacket *pkt;
    AVFrame *last_nv12_frame;
    VADisplay va_dpy;
    VAConfigID vpp_config;
    VAContextID vpp_context;
    bool has_vpp;
    uint32_t width;
    uint32_t height;
    uint32_t max_roi_regions;
};

static void set_av_err(char *buf, size_t len, const char *prefix, int errnum) {
    char avbuf[128];
    av_strerror(errnum, avbuf, sizeof(avbuf));
    snprintf(buf, len, "%s: %s (%d)", prefix, avbuf, errnum);
}

static uint32_t query_max_roi(VADisplay dpy, VAProfile profile) {
    VAConfigAttrib attrib;
    memset(&attrib, 0, sizeof(attrib));
    attrib.type = VAConfigAttribEncROI;
    if (vaGetConfigAttributes(dpy, profile, VAEntrypointEncSlice, &attrib, 1) != VA_STATUS_SUCCESS) {
        return 0;
    }
    if (attrib.value == VA_ATTRIB_NOT_SUPPORTED) {
        return 0;
    }
    VAConfigAttribValEncROI roi;
    roi.value = attrib.value;
    return roi.bits.num_roi_regions;
}

int pane_vaapi_probe(
    const char *render_node,
    PaneVaapiProbeInfo *out_info,
    char *err_buf,
    size_t err_buf_len
) {
    if (!render_node || !out_info) {
        snprintf(err_buf, err_buf_len, "invalid probe arguments");
        return -1;
    }
    memset(out_info, 0, sizeof(*out_info));

    int fd = open(render_node, O_RDWR);
    if (fd < 0) {
        snprintf(err_buf, err_buf_len, "open(%s) failed: %s", render_node, strerror(errno));
        return -1;
    }

    VADisplay dpy = vaGetDisplayDRM(fd);
    if (!dpy) {
        close(fd);
        snprintf(err_buf, err_buf_len, "vaGetDisplayDRM failed for %s", render_node);
        return -1;
    }

    int major = 0, minor = 0;
    VAStatus st = vaInitialize(dpy, &major, &minor);
    if (st != VA_STATUS_SUCCESS) {
        vaTerminate(dpy);
        close(fd);
        snprintf(err_buf, err_buf_len, "vaInitialize failed: %s", vaErrorStr(st));
        return -1;
    }

    const char *vendor = vaQueryVendorString(dpy);
    if (vendor) {
        snprintf(out_info->driver_vendor, sizeof(out_info->driver_vendor), "%s", vendor);
    }

    int max_ep = vaMaxNumEntrypoints(dpy);
    VAEntrypoint *eps = (VAEntrypoint *)calloc((size_t)max_ep, sizeof(VAEntrypoint));
    if (eps) {
        int num_ep = 0;
        if (vaQueryConfigEntrypoints(dpy, VAProfileHEVCMain, eps, &num_ep) == VA_STATUS_SUCCESS) {
            for (int i = 0; i < num_ep; i++) {
                if (eps[i] == VAEntrypointEncSlice || eps[i] == VAEntrypointEncSliceLP) {
                    out_info->hevc_enc = true;
                }
            }
        }
        num_ep = 0;
        if (vaQueryConfigEntrypoints(dpy, VAProfileH264Main, eps, &num_ep) == VA_STATUS_SUCCESS) {
            for (int i = 0; i < num_ep; i++) {
                if (eps[i] == VAEntrypointEncSlice || eps[i] == VAEntrypointEncSliceLP) {
                    out_info->h264_enc = true;
                }
            }
        }
        num_ep = 0;
        if (vaQueryConfigEntrypoints(dpy, VAProfileNone, eps, &num_ep) == VA_STATUS_SUCCESS) {
            for (int i = 0; i < num_ep; i++) {
                if (eps[i] == VAEntrypointVideoProc) {
                    out_info->vpp_supported = true;
                }
            }
        }
        free(eps);
    }

    if (out_info->hevc_enc) {
        out_info->hevc_max_roi_regions = query_max_roi(dpy, VAProfileHEVCMain);
    }
    if (out_info->h264_enc) {
        out_info->h264_max_roi_regions = query_max_roi(dpy, VAProfileH264Main);
    }

    vaTerminate(dpy);
    close(fd);
    return 0;
}

static void init_vpp(struct PaneVaapiEncoder *enc) {
    enc->vpp_config = VA_INVALID_ID;
    enc->vpp_context = VA_INVALID_ID;
    enc->has_vpp = false;

    VAStatus st = vaCreateConfig(
        enc->va_dpy, VAProfileNone, VAEntrypointVideoProc, NULL, 0, &enc->vpp_config
    );
    if (st != VA_STATUS_SUCCESS) {
        return;
    }
    st = vaCreateContext(
        enc->va_dpy,
        enc->vpp_config,
        (int)enc->width,
        (int)enc->height,
        0,
        NULL,
        0,
        &enc->vpp_context
    );
    if (st != VA_STATUS_SUCCESS) {
        vaDestroyConfig(enc->va_dpy, enc->vpp_config);
        enc->vpp_config = VA_INVALID_ID;
        return;
    }
    enc->has_vpp = true;
}

PaneVaapiEncoder *pane_vaapi_encoder_create(
    const char *render_node,
    int codec,
    uint32_t width,
    uint32_t height,
    int base_qp,
    uint32_t nominal_fps,
    char *err_buf,
    size_t err_buf_len
) {
    av_log_set_level(AV_LOG_ERROR);

    if (!render_node || width < 64 || height < 64 || (width & 1) || (height & 1)) {
        snprintf(
            err_buf,
            err_buf_len,
            "invalid encoder parameters (render_node=%s, %ux%u must be even >= 64)",
            render_node ? render_node : "(null)",
            width,
            height
        );
        return NULL;
    }

    struct PaneVaapiEncoder *enc = (struct PaneVaapiEncoder *)calloc(1, sizeof(*enc));
    if (!enc) {
        snprintf(err_buf, err_buf_len, "out of memory allocating PaneVaapiEncoder");
        return NULL;
    }
    enc->width = width;
    enc->height = height;
    enc->vpp_config = VA_INVALID_ID;
    enc->vpp_context = VA_INVALID_ID;

    int rc = av_hwdevice_ctx_create(
        &enc->hw_device_ctx, AV_HWDEVICE_TYPE_VAAPI, render_node, NULL, 0
    );
    if (rc < 0) {
        set_av_err(err_buf, err_buf_len, "av_hwdevice_ctx_create(VAAPI) failed", rc);
        pane_vaapi_encoder_destroy(enc);
        return NULL;
    }

    AVHWDeviceContext *dev_ctx = (AVHWDeviceContext *)enc->hw_device_ctx->data;
    AVVAAPIDeviceContext *va_dev = (AVVAAPIDeviceContext *)dev_ctx->hwctx;
    enc->va_dpy = va_dev->display;
    init_vpp(enc);

    const char *codec_name = (codec == PANE_VAAPI_CODEC_HEVC) ? "hevc_vaapi" : "h264_vaapi";
    const AVCodec *av_codec = avcodec_find_encoder_by_name(codec_name);
    if (!av_codec) {
        snprintf(err_buf, err_buf_len, "this PC's FFmpeg cannot encode with '%s'. On Fedora, install ffmpeg-libs and the freeworld video drivers from RPM Fusion", codec_name);
        pane_vaapi_encoder_destroy(enc);
        return NULL;
    }

    enc->hw_frames_ctx = av_hwframe_ctx_alloc(enc->hw_device_ctx);
    if (!enc->hw_frames_ctx) {
        snprintf(err_buf, err_buf_len, "av_hwframe_ctx_alloc failed");
        pane_vaapi_encoder_destroy(enc);
        return NULL;
    }

    AVHWFramesContext *frames_ctx = (AVHWFramesContext *)enc->hw_frames_ctx->data;
    frames_ctx->format = AV_PIX_FMT_VAAPI;
    frames_ctx->sw_format = AV_PIX_FMT_NV12;
    frames_ctx->width = (int)width;
    frames_ctx->height = (int)height;
    frames_ctx->initial_pool_size = 8;

    rc = av_hwframe_ctx_init(enc->hw_frames_ctx);
    if (rc < 0) {
        set_av_err(err_buf, err_buf_len, "av_hwframe_ctx_init failed", rc);
        pane_vaapi_encoder_destroy(enc);
        return NULL;
    }

    enc->codec_ctx = avcodec_alloc_context3(av_codec);
    if (!enc->codec_ctx) {
        snprintf(err_buf, err_buf_len, "avcodec_alloc_context3 failed");
        pane_vaapi_encoder_destroy(enc);
        return NULL;
    }

    uint32_t fps = nominal_fps > 0 ? nominal_fps : 60;
    enc->codec_ctx->width = (int)width;
    enc->codec_ctx->height = (int)height;
    enc->codec_ctx->time_base = (AVRational){1, (int)fps};
    enc->codec_ctx->framerate = (AVRational){(int)fps, 1};
    enc->codec_ctx->sample_aspect_ratio = (AVRational){1, 1};
    enc->codec_ctx->pix_fmt = AV_PIX_FMT_VAAPI;
    enc->codec_ctx->hw_frames_ctx = av_buffer_ref(enc->hw_frames_ctx);
    enc->codec_ctx->color_primaries = AVCOL_PRI_BT709;
    /* Desktops are sRGB. Labelled as BT.709, phones would convert them and wash out dark colors. */
    enc->codec_ctx->color_trc = AVCOL_TRC_IEC61966_2_1;
    enc->codec_ctx->colorspace = AVCOL_SPC_BT709;
    enc->codec_ctx->color_range = AVCOL_RANGE_MPEG;

    /* Zero picture reordering, zero B-frames, single reference frame, on-demand GOP. */
    enc->codec_ctx->max_b_frames = 0;
    enc->codec_ctx->refs = 1;
    enc->codec_ctx->gop_size = 30000;
    enc->codec_ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;

    AVDictionary *opts = NULL;
    av_dict_set(&opts, "async_depth", "1", 0);
    av_dict_set(&opts, "idr_interval", "0", 0);
    av_dict_set(&opts, "aud", "0", 0);

    if (codec == PANE_VAAPI_CODEC_HEVC) {
        av_dict_set(&opts, "profile", "main", 0);
        enc->max_roi_regions = query_max_roi(enc->va_dpy, VAProfileHEVCMain);
    } else {
        av_dict_set(&opts, "profile", "high", 0);
        enc->max_roi_regions = query_max_roi(enc->va_dpy, VAProfileH264Main);
    }

    /* Constant QP; the per-frame QP is applied through ROI offsets so that it can change on every
     * frame without rebuilding the encoder (which would force a keyframe). */
    const char *vendor = vaQueryVendorString(enc->va_dpy);
    if (vendor && strstr(vendor, "Intel")) {
        /* With CQP, FFmpeg declares that no block has a QP of its own. Mesa corrects that; Intel's
         * driver does not, and phones then decode every region with the wrong QP (wrong contrast).
         * ICQ declares it properly and gives the same quality for the same number. */
        av_dict_set(&opts, "rc_mode", "ICQ", 0);
    } else {
        av_dict_set(&opts, "rc_mode", "CQP", 0);
    }
    enc->codec_ctx->global_quality = base_qp < 1 ? 1 : (base_qp > 51 ? 51 : base_qp);

    /* VAEncMiscParameterBufferQualityLevel for radeonsi: bit 0 = valid, bits 1-2 = preset
     * (2 = quality). Costs 0.5 ms per 1080p frame, but follows scrolling far better: half the bytes
     * at 4 dB higher quality in our benchmark. Other drivers accept 1..7 or ignore it. */
    av_dict_set(&opts, "compression_level", "5", 0);

    rc = avcodec_open2(enc->codec_ctx, av_codec, &opts);
    av_dict_free(&opts);
    if (rc < 0) {
        set_av_err(err_buf, err_buf_len, "avcodec_open2 failed", rc);
        pane_vaapi_encoder_destroy(enc);
        return NULL;
    }

    enc->pkt = av_packet_alloc();
    if (!enc->pkt) {
        snprintf(err_buf, err_buf_len, "av_packet_alloc failed");
        pane_vaapi_encoder_destroy(enc);
        return NULL;
    }

    return enc;
}

void pane_vaapi_encoder_destroy(PaneVaapiEncoder *enc) {
    if (!enc) {
        return;
    }
    if (enc->last_nv12_frame) {
        av_frame_free(&enc->last_nv12_frame);
    }
    if (enc->pkt) {
        av_packet_free(&enc->pkt);
    }
    if (enc->codec_ctx) {
        avcodec_free_context(&enc->codec_ctx);
    }
    if (enc->vpp_context != VA_INVALID_ID && enc->va_dpy) {
        vaDestroyContext(enc->va_dpy, enc->vpp_context);
    }
    if (enc->vpp_config != VA_INVALID_ID && enc->va_dpy) {
        vaDestroyConfig(enc->va_dpy, enc->vpp_config);
    }
    if (enc->hw_frames_ctx) {
        av_buffer_unref(&enc->hw_frames_ctx);
    }
    if (enc->hw_device_ctx) {
        av_buffer_unref(&enc->hw_device_ctx);
    }
    free(enc);
}

static void attach_rois(
    struct PaneVaapiEncoder *enc,
    AVFrame *frame,
    const PaneVaapiRoi *rois,
    uint32_t num_rois
) {
    if (!rois || num_rois == 0 || enc->max_roi_regions == 0) {
        return;
    }
    uint32_t count = num_rois;
    if (count > enc->max_roi_regions) {
        count = enc->max_roi_regions;
    }
    AVFrameSideData *sd = av_frame_new_side_data(
        frame, AV_FRAME_DATA_REGIONS_OF_INTEREST, (size_t)count * sizeof(AVRegionOfInterest)
    );
    if (!sd) {
        return;
    }
    AVRegionOfInterest *arr = (AVRegionOfInterest *)sd->data;
    for (uint32_t i = 0; i < count; i++) {
        arr[i].self_size = sizeof(AVRegionOfInterest);
        arr[i].left = rois[i].left;
        arr[i].top = rois[i].top;
        arr[i].right = rois[i].right;
        arr[i].bottom = rois[i].bottom;
        /* Convert float qoffset [-1.0, 1.0] to AVRational; 5100 represents whole QP steps exactly */
        float q = rois[i].qoffset;
        if (q < -1.0f) q = -1.0f;
        if (q > 1.0f) q = 1.0f;
        arr[i].qoffset = (AVRational){(int)lrintf(q * 5100.0f), 5100};
    }
}

static int encode_vaapi_frame(
    struct PaneVaapiEncoder *enc,
    AVFrame *hw_frame,
    bool force_keyframe,
    int64_t pts,
    const PaneVaapiRoi *rois,
    uint32_t num_rois,
    PaneVaapiPacket *out_pkt,
    char *err_buf,
    size_t err_buf_len
) {
    av_frame_remove_side_data(hw_frame, AV_FRAME_DATA_REGIONS_OF_INTEREST);
    hw_frame->pts = pts;
    hw_frame->pict_type = force_keyframe ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_P;
    if (force_keyframe) {
        hw_frame->flags |= AV_FRAME_FLAG_KEY;
    } else {
        hw_frame->flags &= ~AV_FRAME_FLAG_KEY;
    }

    attach_rois(enc, hw_frame, rois, num_rois);

    int rc = avcodec_send_frame(enc->codec_ctx, hw_frame);
    if (rc < 0) {
        set_av_err(err_buf, err_buf_len, "avcodec_send_frame failed", rc);
        return -1;
    }

    av_packet_unref(enc->pkt);
    rc = avcodec_receive_packet(enc->codec_ctx, enc->pkt);
    if (rc < 0) {
        set_av_err(err_buf, err_buf_len, "avcodec_receive_packet failed", rc);
        return -1;
    }

    uint8_t *copy = (uint8_t *)malloc((size_t)enc->pkt->size);
    if (!copy) {
        snprintf(err_buf, err_buf_len, "out of memory copying encoded packet");
        av_packet_unref(enc->pkt);
        return -1;
    }
    memcpy(copy, enc->pkt->data, (size_t)enc->pkt->size);

    out_pkt->data = copy;
    out_pkt->size = (size_t)enc->pkt->size;
    out_pkt->is_keyframe = (enc->pkt->flags & AV_PKT_FLAG_KEY) != 0;
    out_pkt->pts = enc->pkt->pts;

    av_packet_unref(enc->pkt);
    return 0;
}

static int run_vpp_convert(
    struct PaneVaapiEncoder *enc,
    VASurfaceID src_surface,
    uint32_t src_w,
    uint32_t src_h,
    VASurfaceID dst_surface,
    char *err_buf,
    size_t err_buf_len
) {
    if (!enc->has_vpp) {
        snprintf(err_buf, err_buf_len, "VA-API VPP not available on render node");
        return -1;
    }

    VAProcPipelineParameterBuffer param;
    memset(&param, 0, sizeof(param));
    VARectangle src_rect = {0, 0, (unsigned short)src_w, (unsigned short)src_h};
    VARectangle dst_rect = {0, 0, (unsigned short)enc->width, (unsigned short)enc->height};

    param.surface = src_surface;
    param.surface_region = &src_rect;
    param.output_region = &dst_rect;
    param.output_background_color = 0xff000000;
    /* HQ scaling is a slower shader path; only pay for it when actually scaling. */
    param.filter_flags =
        (src_w == enc->width && src_h == enc->height) ? 0 : VA_FILTER_SCALING_HQ;
    /* Only the RGB to YUV matrix may change. Left to guess, the driver also applies another gamma
     * curve, which makes dark grays visibly lighter. Numbers are from ITU-T H.273: BT.709 primaries,
     * sRGB transfer, and RGB or BT.709 matrix. */
    param.surface_color_standard = VAProcColorStandardExplicit;
    param.input_color_properties.colour_primaries = 1;
    param.input_color_properties.transfer_characteristics = 13;
    param.input_color_properties.matrix_coefficients = 0;
    param.output_color_standard = VAProcColorStandardExplicit;
    param.output_color_properties.colour_primaries = 1;
    param.output_color_properties.transfer_characteristics = 13;
    param.output_color_properties.matrix_coefficients = 1;
    param.input_color_properties.color_range = VA_SOURCE_RANGE_FULL;
    param.output_color_properties.color_range = VA_SOURCE_RANGE_REDUCED;

    VABufferID param_buf = VA_INVALID_ID;
    VAStatus st = vaCreateBuffer(
        enc->va_dpy,
        enc->vpp_context,
        VAProcPipelineParameterBufferType,
        sizeof(param),
        1,
        &param,
        &param_buf
    );
    if (st != VA_STATUS_SUCCESS) {
        snprintf(err_buf, err_buf_len, "vaCreateBuffer(VPP) failed: %s", vaErrorStr(st));
        return -1;
    }

    st = vaBeginPicture(enc->va_dpy, enc->vpp_context, dst_surface);
    if (st != VA_STATUS_SUCCESS) {
        vaDestroyBuffer(enc->va_dpy, param_buf);
        snprintf(err_buf, err_buf_len, "vaBeginPicture(VPP) failed: %s", vaErrorStr(st));
        return -1;
    }

    st = vaRenderPicture(enc->va_dpy, enc->vpp_context, &param_buf, 1);
    if (st != VA_STATUS_SUCCESS) {
        vaEndPicture(enc->va_dpy, enc->vpp_context);
        vaDestroyBuffer(enc->va_dpy, param_buf);
        snprintf(err_buf, err_buf_len, "vaRenderPicture(VPP) failed: %s", vaErrorStr(st));
        return -1;
    }

    st = vaEndPicture(enc->va_dpy, enc->vpp_context);
    vaDestroyBuffer(enc->va_dpy, param_buf);
    if (st != VA_STATUS_SUCCESS) {
        snprintf(err_buf, err_buf_len, "vaEndPicture(VPP) failed: %s", vaErrorStr(st));
        return -1;
    }

    return 0;
}

static uint32_t pane_fmt_to_drm_fourcc(uint32_t fmt) {
    switch (fmt) {
        case PANE_VAAPI_FMT_BGRX: return PANE_DRM_FORMAT_XRGB8888;
        case PANE_VAAPI_FMT_BGRA: return PANE_DRM_FORMAT_ARGB8888;
        case PANE_VAAPI_FMT_RGBX: return PANE_DRM_FORMAT_XBGR8888;
        case PANE_VAAPI_FMT_RGBA: return PANE_DRM_FORMAT_ABGR8888;
        case PANE_VAAPI_FMT_NV12: return PANE_DRM_FORMAT_NV12;
        default: return PANE_DRM_FORMAT_XRGB8888;
    }
}

static uint32_t pane_fmt_to_va_fourcc(uint32_t fmt) {
    switch (fmt) {
        case PANE_VAAPI_FMT_BGRX: return VA_FOURCC_BGRX;
        case PANE_VAAPI_FMT_BGRA: return VA_FOURCC_BGRA;
        case PANE_VAAPI_FMT_RGBX: return VA_FOURCC_RGBX;
        case PANE_VAAPI_FMT_RGBA: return VA_FOURCC_RGBA;
        case PANE_VAAPI_FMT_NV12: return VA_FOURCC_NV12;
        default: return VA_FOURCC_BGRX;
    }
}

int pane_vaapi_encoder_load_dmabuf(
    PaneVaapiEncoder *enc,
    const PaneVaapiDmaBufInput *input,
    bool wait,
    char *err_buf,
    size_t err_buf_len
) {
    if (!enc || !input || input->num_planes == 0 || input->num_planes > 4) {
        snprintf(err_buf, err_buf_len, "invalid DMA-BUF encode input");
        return -1;
    }

    VADRMPRIMESurfaceDescriptor desc;
    memset(&desc, 0, sizeof(desc));
    desc.fourcc = pane_fmt_to_va_fourcc(input->format);
    desc.width = input->width;
    desc.height = input->height;
    desc.num_objects = input->num_planes;
    for (uint32_t i = 0; i < input->num_planes; i++) {
        desc.objects[i].fd = input->fds[i];
        desc.objects[i].size = input->sizes[i] > 0
            ? input->sizes[i]
            : (input->pitches[i] * input->height);
        desc.objects[i].drm_format_modifier = input->drm_modifier;
    }

    desc.num_layers = 1;
    desc.layers[0].drm_format = pane_fmt_to_drm_fourcc(input->format);
    desc.layers[0].num_planes = input->num_planes;
    for (uint32_t i = 0; i < input->num_planes; i++) {
        desc.layers[0].object_index[i] = i;
        desc.layers[0].offset[i] = input->offsets[i];
        desc.layers[0].pitch[i] = input->pitches[i];
    }

    VASurfaceAttrib attribs[2];
    memset(attribs, 0, sizeof(attribs));
    attribs[0].type = VASurfaceAttribMemoryType;
    attribs[0].flags = VA_SURFACE_ATTRIB_SETTABLE;
    attribs[0].value.type = VAGenericValueTypeInteger;
    attribs[0].value.value.i = VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2;

    attribs[1].type = VASurfaceAttribExternalBufferDescriptor;
    attribs[1].flags = VA_SURFACE_ATTRIB_SETTABLE;
    attribs[1].value.type = VAGenericValueTypePointer;
    attribs[1].value.value.p = &desc;

    unsigned int rt_fmt = (input->format == PANE_VAAPI_FMT_NV12)
        ? VA_RT_FORMAT_YUV420
        : VA_RT_FORMAT_RGB32;

    VASurfaceID imported = VA_INVALID_ID;
    VAStatus st = vaCreateSurfaces(
        enc->va_dpy,
        rt_fmt,
        input->width,
        input->height,
        &imported,
        1,
        attribs,
        2
    );
    if (st != VA_STATUS_SUCCESS) {
        snprintf(err_buf, err_buf_len, "vaCreateSurfaces(DRM_PRIME_2) failed: %s", vaErrorStr(st));
        return -1;
    }

    AVFrame *nv12_frame = av_frame_alloc();
    if (!nv12_frame) {
        vaDestroySurfaces(enc->va_dpy, &imported, 1);
        snprintf(err_buf, err_buf_len, "av_frame_alloc failed");
        return -1;
    }

    int rc = av_hwframe_get_buffer(enc->hw_frames_ctx, nv12_frame, 0);
    if (rc < 0) {
        av_frame_free(&nv12_frame);
        vaDestroySurfaces(enc->va_dpy, &imported, 1);
        set_av_err(err_buf, err_buf_len, "av_hwframe_get_buffer failed", rc);
        return -1;
    }

    VASurfaceID dst_surface = (VASurfaceID)(uintptr_t)nv12_frame->data[3];
    rc = run_vpp_convert(enc, imported, input->width, input->height, dst_surface, err_buf, err_buf_len);
    vaDestroySurfaces(enc->va_dpy, &imported, 1);
    if (rc < 0) {
        av_frame_free(&nv12_frame);
        return -1;
    }

    /* Keep the converted frame: encode_last() encodes from it, possibly more than once. */
    if (enc->last_nv12_frame) {
        av_frame_free(&enc->last_nv12_frame);
    }
    enc->last_nv12_frame = nv12_frame;

    /* The caller hands the source buffer back to the compositor as soon as we return, so the
     * conversion must have finished reading it. */
    if (wait) {
        vaSyncSurface(enc->va_dpy, dst_surface);
    }
    return 0;
}

static inline uint8_t clamp_u8(int v) {
    if (v < 0) return 0;
    if (v > 255) return 255;
    return (uint8_t)v;
}

/* BT.709 limited-range (16..235 Y, 16..240 UV) BGRA/RGBA -> NV12 conversion for CPU fallback & tests. */
static void convert_rgb32_to_nv12(
    const uint8_t *src,
    uint32_t src_stride,
    uint32_t width,
    uint32_t height,
    bool is_rgba_order,
    uint8_t *dst_y,
    uint32_t dst_y_stride,
    uint8_t *dst_uv,
    uint32_t dst_uv_stride
) {
    const int r_off = is_rgba_order ? 0 : 2;
    const int g_off = 1;
    const int b_off = is_rgba_order ? 2 : 0;

    for (uint32_t y = 0; y < height; y++) {
        const uint8_t *row = src + (size_t)y * src_stride;
        uint8_t *y_out = dst_y + (size_t)y * dst_y_stride;
        for (uint32_t x = 0; x < width; x++) {
            int r = row[x * 4 + r_off];
            int g = row[x * 4 + g_off];
            int b = row[x * 4 + b_off];
            int luma = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
            y_out[x] = clamp_u8(luma);
        }
    }

    for (uint32_t y = 0; y < height; y += 2) {
        const uint8_t *row0 = src + (size_t)y * src_stride;
        const uint8_t *row1 = src + (size_t)(y + 1 < height ? y + 1 : y) * src_stride;
        uint8_t *uv_out = dst_uv + (size_t)(y / 2) * dst_uv_stride;
        for (uint32_t x = 0; x < width; x += 2) {
            uint32_t x1 = (x + 1 < width) ? (x + 1) : x;
            int r = (row0[x * 4 + r_off] + row0[x1 * 4 + r_off] +
                     row1[x * 4 + r_off] + row1[x1 * 4 + r_off] + 2) >> 2;
            int g = (row0[x * 4 + g_off] + row0[x1 * 4 + g_off] +
                     row1[x * 4 + g_off] + row1[x1 * 4 + g_off] + 2) >> 2;
            int b = (row0[x * 4 + b_off] + row0[x1 * 4 + b_off] +
                     row1[x * 4 + b_off] + row1[x1 * 4 + b_off] + 2) >> 2;
            int u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
            int v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
            uv_out[x] = clamp_u8(u);
            uv_out[x + 1] = clamp_u8(v);
        }
    }
}

int pane_vaapi_encoder_load_cpu_bgra(
    PaneVaapiEncoder *enc,
    const uint8_t *bgra,
    uint32_t stride,
    uint32_t width,
    uint32_t height,
    bool is_rgba_order,
    char *err_buf,
    size_t err_buf_len
) {
    if (!enc || !bgra || width != enc->width || height != enc->height) {
        snprintf(err_buf, err_buf_len, "invalid CPU BGRA encode input or mismatched dimensions");
        return -1;
    }

    AVFrame *sw_frame = av_frame_alloc();
    AVFrame *hw_frame = av_frame_alloc();
    if (!sw_frame || !hw_frame) {
        av_frame_free(&sw_frame);
        av_frame_free(&hw_frame);
        snprintf(err_buf, err_buf_len, "av_frame_alloc failed");
        return -1;
    }

    sw_frame->format = AV_PIX_FMT_NV12;
    sw_frame->width = (int)enc->width;
    sw_frame->height = (int)enc->height;
    int rc = av_frame_get_buffer(sw_frame, 32);
    if (rc < 0) {
        av_frame_free(&sw_frame);
        av_frame_free(&hw_frame);
        set_av_err(err_buf, err_buf_len, "av_frame_get_buffer(SW) failed", rc);
        return -1;
    }

    convert_rgb32_to_nv12(
        bgra,
        stride,
        width,
        height,
        is_rgba_order,
        sw_frame->data[0],
        (uint32_t)sw_frame->linesize[0],
        sw_frame->data[1],
        (uint32_t)sw_frame->linesize[1]
    );

    rc = av_hwframe_get_buffer(enc->hw_frames_ctx, hw_frame, 0);
    if (rc < 0) {
        av_frame_free(&sw_frame);
        av_frame_free(&hw_frame);
        set_av_err(err_buf, err_buf_len, "av_hwframe_get_buffer failed", rc);
        return -1;
    }

    rc = av_hwframe_transfer_data(hw_frame, sw_frame, 0);
    av_frame_free(&sw_frame);
    if (rc < 0) {
        av_frame_free(&hw_frame);
        set_av_err(err_buf, err_buf_len, "av_hwframe_transfer_data failed", rc);
        return -1;
    }

    if (enc->last_nv12_frame) {
        av_frame_free(&enc->last_nv12_frame);
    }
    enc->last_nv12_frame = hw_frame;
    return 0;
}

int pane_vaapi_encoder_encode_last(
    PaneVaapiEncoder *enc,
    bool force_keyframe,
    int64_t pts,
    const PaneVaapiRoi *rois,
    uint32_t num_rois,
    PaneVaapiPacket *out_pkt,
    char *err_buf,
    size_t err_buf_len
) {
    if (!enc || !out_pkt || !enc->last_nv12_frame) {
        snprintf(err_buf, err_buf_len, "no frame has been loaded yet");
        return -1;
    }

    AVFrame *clone = av_frame_clone(enc->last_nv12_frame);
    if (!clone) {
        snprintf(err_buf, err_buf_len, "av_frame_clone failed");
        return -1;
    }

    int rc = encode_vaapi_frame(
        enc, clone, force_keyframe, pts, rois, num_rois, out_pkt, err_buf, err_buf_len
    );
    av_frame_free(&clone);
    return rc;
}

void pane_vaapi_packet_free(PaneVaapiPacket *pkt) {
    if (pkt && pkt->data) {
        free(pkt->data);
        pkt->data = NULL;
        pkt->size = 0;
    }
}

int pane_vaapi_create_test_dmabuf(
    PaneVaapiEncoder *enc,
    uint32_t width,
    uint32_t height,
    uint32_t pattern_seed,
    PaneVaapiDmaBufInput *out_dmabuf,
    uint32_t *out_surface_id,
    char *err_buf,
    size_t err_buf_len
) {
    if (!enc || !out_dmabuf || !out_surface_id) {
        snprintf(err_buf, err_buf_len, "invalid test dmabuf args");
        return -1;
    }
    memset(out_dmabuf, 0, sizeof(*out_dmabuf));

    VASurfaceAttrib attrib;
    memset(&attrib, 0, sizeof(attrib));
    attrib.type = VASurfaceAttribPixelFormat;
    attrib.flags = VA_SURFACE_ATTRIB_SETTABLE;
    attrib.value.type = VAGenericValueTypeInteger;
    attrib.value.value.i = VA_FOURCC_BGRX;

    VASurfaceID surf = VA_INVALID_ID;
    VAStatus st = vaCreateSurfaces(
        enc->va_dpy, VA_RT_FORMAT_RGB32, width, height, &surf, 1, &attrib, 1
    );
    if (st != VA_STATUS_SUCCESS) {
        snprintf(err_buf, err_buf_len, "vaCreateSurfaces(test RGB32) failed: %s", vaErrorStr(st));
        return -1;
    }

    VAImage img;
    memset(&img, 0, sizeof(img));
    st = vaDeriveImage(enc->va_dpy, surf, &img);
    if (st == VA_STATUS_SUCCESS) {
        void *ptr = NULL;
        if (vaMapBuffer(enc->va_dpy, img.buf, &ptr) == VA_STATUS_SUCCESS && ptr) {
            uint8_t *base = (uint8_t *)ptr + img.offsets[0];
            for (uint32_t y = 0; y < height; y++) {
                uint8_t *row = base + (size_t)y * img.pitches[0];
                for (uint32_t x = 0; x < width; x++) {
                    /* High-contrast crisp text-like grid pattern */
                    bool bar = ((x + pattern_seed * 7) % 16 < 3) && (y % 20 < 14);
                    uint8_t v = bar ? 240 : 28;
                    row[x * 4 + 0] = v;
                    row[x * 4 + 1] = bar ? 245 : 30;
                    row[x * 4 + 2] = bar ? 250 : 34;
                    row[x * 4 + 3] = 255;
                }
            }
            vaUnmapBuffer(enc->va_dpy, img.buf);
        }
        vaDestroyImage(enc->va_dpy, img.image_id);
    }

    VADRMPRIMESurfaceDescriptor desc;
    memset(&desc, 0, sizeof(desc));
    st = vaExportSurfaceHandle(
        enc->va_dpy,
        surf,
        VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
        VA_EXPORT_SURFACE_READ_ONLY | VA_EXPORT_SURFACE_COMPOSED_LAYERS,
        &desc
    );
    if (st != VA_STATUS_SUCCESS) {
        vaDestroySurfaces(enc->va_dpy, &surf, 1);
        snprintf(err_buf, err_buf_len, "vaExportSurfaceHandle failed: %s", vaErrorStr(st));
        return -1;
    }

    out_dmabuf->width = desc.width;
    out_dmabuf->height = desc.height;
    out_dmabuf->format = PANE_VAAPI_FMT_BGRX;
    out_dmabuf->drm_modifier = desc.objects[0].drm_format_modifier;
    out_dmabuf->num_planes = desc.layers[0].num_planes;
    for (uint32_t i = 0; i < out_dmabuf->num_planes && i < 4; i++) {
        uint32_t obj_idx = desc.layers[0].object_index[i];
        out_dmabuf->fds[i] = desc.objects[obj_idx].fd;
        out_dmabuf->sizes[i] = desc.objects[obj_idx].size;
        out_dmabuf->offsets[i] = desc.layers[0].offset[i];
        out_dmabuf->pitches[i] = desc.layers[0].pitch[i];
    }
    *out_surface_id = (uint32_t)surf;
    return 0;
}

void pane_vaapi_release_test_dmabuf(
    PaneVaapiEncoder *enc,
    PaneVaapiDmaBufInput *dmabuf,
    uint32_t surface_id
) {
    if (dmabuf) {
        for (uint32_t i = 0; i < dmabuf->num_planes && i < 4; i++) {
            if (dmabuf->fds[i] >= 0) {
                /* Avoid double-closing when multiple planes share the same object fd */
                bool dup_fd = false;
                for (uint32_t j = 0; j < i; j++) {
                    if (dmabuf->fds[j] == dmabuf->fds[i]) {
                        dup_fd = true;
                        break;
                    }
                }
                if (!dup_fd) {
                    close(dmabuf->fds[i]);
                }
                dmabuf->fds[i] = -1;
            }
        }
    }
    if (enc && surface_id != VA_INVALID_ID) {
        VASurfaceID s = (VASurfaceID)surface_id;
        vaDestroySurfaces(enc->va_dpy, &s, 1);
    }
}
