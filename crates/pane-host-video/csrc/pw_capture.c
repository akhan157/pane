#define _GNU_SOURCE
#include "pw_capture.h"

#include <errno.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>

#include <pipewire/pipewire.h>
#include <spa/buffer/meta.h>
#include <spa/param/props.h>
#include <spa/param/video/format-utils.h>
#include <spa/pod/builder.h>

#define DRM_FORMAT_MOD_INVALID ((1ULL << 56) - 1)
#define DRM_FORMAT_MOD_LINEAR 0ULL

static pthread_once_t g_pw_init_once = PTHREAD_ONCE_INIT;
static void do_pw_init(void) {
    pw_init(NULL, NULL);
}

static uint64_t monotonic_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000ULL + (uint64_t)ts.tv_nsec / 1000ULL;
}

static PanePwPixelFormat spa_to_pane_format(uint32_t fmt) {
    switch (fmt) {
        case SPA_VIDEO_FORMAT_BGRx: return PANE_PW_FMT_BGRX;
        case SPA_VIDEO_FORMAT_BGRA: return PANE_PW_FMT_BGRA;
        case SPA_VIDEO_FORMAT_RGBx: return PANE_PW_FMT_RGBX;
        case SPA_VIDEO_FORMAT_RGBA: return PANE_PW_FMT_RGBA;
        case SPA_VIDEO_FORMAT_NV12: return PANE_PW_FMT_NV12;
        default: return PANE_PW_FMT_UNKNOWN;
    }
}

struct PanePwStream {
    struct pw_thread_loop *loop;
    struct pw_stream *stream;
    struct spa_hook stream_listener;
    struct spa_video_info_raw video_info;
    bool has_format;
    bool has_modifier;
    uint32_t target_width;
    uint32_t target_height;
    bool lock_size;
    uint32_t max_fps;
    PanePwFrameCallback on_frame;
    PanePwStateCallback on_state;
    void *user_data;
    /* Damage and cursor bitmap carried over from buffers we skipped in favour of a newer one. */
    PanePwRect skipped_damage[PANE_PW_MAX_DAMAGE];
    uint32_t num_skipped_damage;
    bool skipped_damage_overflow;
};

static const struct spa_pod *build_format_param(
    struct spa_pod_builder *b,
    /* One is a decision, several an offer; none asks for memory the CPU can read. */
    const uint64_t *modifiers,
    uint32_t num_modifiers,
    uint32_t fixed_fmt,
    uint32_t req_w,
    uint32_t req_h,
    bool lock_size,
    uint32_t max_fps
) {
    struct spa_pod_frame obj_frame;
    struct spa_pod_frame choice_frame;
    uint32_t w = req_w >= 64 ? req_w : 1920;
    uint32_t h = req_h >= 64 ? req_h : 1080;
    struct spa_rectangle def_size = SPA_RECTANGLE(w, h);
    struct spa_rectangle min_size = SPA_RECTANGLE(64, 64);
    struct spa_rectangle max_size = SPA_RECTANGLE(8192, 4352);
    /* Variable framerate (0/1) guarantees genuine 0-FPS idle when desktop is static. */
    struct spa_fraction def_fps = SPA_FRACTION(0, 1);
    struct spa_fraction min_fps = SPA_FRACTION(0, 1);
    struct spa_fraction max_fps_frac = SPA_FRACTION(max_fps > 0 ? max_fps : 144, 1);

    spa_pod_builder_push_object(
        b, &obj_frame, SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat
    );
    spa_pod_builder_add(
        b,
        SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        0
    );

    if (fixed_fmt != 0) {
        spa_pod_builder_add(b, SPA_FORMAT_VIDEO_format, SPA_POD_Id(fixed_fmt), 0);
    } else {
        spa_pod_builder_add(
            b,
            SPA_FORMAT_VIDEO_format,
            SPA_POD_CHOICE_ENUM_Id(
                6,
                SPA_VIDEO_FORMAT_BGRx,
                SPA_VIDEO_FORMAT_BGRx,
                SPA_VIDEO_FORMAT_BGRA,
                SPA_VIDEO_FORMAT_RGBx,
                SPA_VIDEO_FORMAT_RGBA,
                SPA_VIDEO_FORMAT_NV12
            ),
            0
        );
    }

    if (num_modifiers > 0) {
        if (num_modifiers == 1) {
            spa_pod_builder_prop(
                b, SPA_FORMAT_VIDEO_modifier, SPA_POD_PROP_FLAG_MANDATORY
            );
            spa_pod_builder_long(b, (int64_t)modifiers[0]);
        } else {
            spa_pod_builder_prop(
                b,
                SPA_FORMAT_VIDEO_modifier,
                SPA_POD_PROP_FLAG_MANDATORY | SPA_POD_PROP_FLAG_DONT_FIXATE
            );
            spa_pod_builder_push_choice(b, &choice_frame, SPA_CHOICE_Enum, 0);
            /* The preferred one comes first, and again as one of the choices. */
            spa_pod_builder_long(b, (int64_t)modifiers[0]);
            for (uint32_t i = 0; i < num_modifiers; i++) {
                spa_pod_builder_long(b, (int64_t)modifiers[i]);
            }
            spa_pod_builder_pop(b, &choice_frame);
        }
    }

    if (lock_size) {
        spa_pod_builder_add(
            b,
            SPA_FORMAT_VIDEO_size,
            SPA_POD_Rectangle(&def_size),
            0
        );
    } else {
        spa_pod_builder_add(
            b,
            SPA_FORMAT_VIDEO_size,
            SPA_POD_CHOICE_RANGE_Rectangle(&def_size, &min_size, &max_size),
            0
        );
    }

    spa_pod_builder_add(
        b,
        SPA_FORMAT_VIDEO_framerate,
        SPA_POD_CHOICE_RANGE_Fraction(&def_fps, &min_fps, &max_fps_frac),
        SPA_FORMAT_VIDEO_maxFramerate,
        SPA_POD_CHOICE_RANGE_Fraction(&max_fps_frac, &min_fps, &max_fps_frac),
        0
    );

    return (const struct spa_pod *)spa_pod_builder_pop(b, &obj_frame);
}

static void on_stream_state_changed(
    void *data,
    enum pw_stream_state old_state,
    enum pw_stream_state state,
    const char *error
) {
    struct PanePwStream *ctx = (struct PanePwStream *)data;
    if (ctx->on_state) {
        ctx->on_state(ctx->user_data, (int)state, error);
    }
}

static void on_stream_param_changed(
    void *data,
    uint32_t id,
    const struct spa_pod *param
) {
    struct PanePwStream *ctx = (struct PanePwStream *)data;
    if (!param || id != SPA_PARAM_Format) {
        return;
    }

    uint32_t media_type = 0;
    uint32_t media_subtype = 0;
    if (spa_format_parse(param, &media_type, &media_subtype) < 0) {
        return;
    }
    if (media_type != SPA_MEDIA_TYPE_video || media_subtype != SPA_MEDIA_SUBTYPE_raw) {
        return;
    }

    memset(&ctx->video_info, 0, sizeof(ctx->video_info));
    if (spa_format_video_raw_parse(param, &ctx->video_info) < 0) {
        return;
    }
    ctx->has_format = true;
    ctx->has_modifier = (spa_pod_find_prop(param, NULL, SPA_FORMAT_VIDEO_modifier) != NULL);

    uint8_t buf[2048];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buf, sizeof(buf));
    const struct spa_pod *params[8];
    uint32_t n_params = 0;

    if (ctx->has_modifier &&
        (ctx->video_info.flags & SPA_VIDEO_FLAG_MODIFIER_FIXATION_REQUIRED)) {
        uint32_t fix_w = ctx->lock_size
            ? ctx->target_width
            : (ctx->video_info.size.width >= 64 ? ctx->video_info.size.width : ctx->target_width);
        uint32_t fix_h = ctx->lock_size
            ? ctx->target_height
            : (ctx->video_info.size.height >= 64 ? ctx->video_info.size.height : ctx->target_height);

        /* Fixate modifier while preserving the target/negotiated stream size */
        params[n_params++] = build_format_param(
            &b,
            &ctx->video_info.modifier,
            1,
            ctx->video_info.format,
            fix_w,
            fix_h,
            ctx->lock_size,
            ctx->max_fps
        );
        params[n_params++] = build_format_param(
            &b,
            NULL,
            0,
            ctx->video_info.format,
            fix_w,
            fix_h,
            ctx->lock_size,
            ctx->max_fps
        );
    }

    int32_t data_types = (1 << SPA_DATA_MemPtr) | (1 << SPA_DATA_MemFd);
    if (ctx->has_modifier) {
        data_types |= (1 << SPA_DATA_DmaBuf);
    }

    params[n_params++] = (const struct spa_pod *)spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
        SPA_PARAM_BUFFERS_buffers, SPA_POD_CHOICE_RANGE_Int(4, 2, 16),
        SPA_PARAM_BUFFERS_blocks, SPA_POD_CHOICE_RANGE_Int(1, 1, 4),
        SPA_PARAM_BUFFERS_dataType, SPA_POD_CHOICE_FLAGS_Int(data_types)
    );

    params[n_params++] = (const struct spa_pod *)spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Header),
        SPA_PARAM_META_size, SPA_POD_Int(sizeof(struct spa_meta_header))
    );

    params[n_params++] = (const struct spa_pod *)spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_VideoDamage),
        SPA_PARAM_META_size, SPA_POD_CHOICE_RANGE_Int(
            sizeof(struct spa_meta_region) * 16,
            sizeof(struct spa_meta_region) * 1,
            sizeof(struct spa_meta_region) * PANE_PW_MAX_DAMAGE
        )
    );

    /* RGBA cursor bitmap + headers. The upper limit must be generous: if it is below what KWin
     * offers, the two sides silently agree on having no cursor at all. */
    const int32_t cursor_default =
        (int32_t)(sizeof(struct spa_meta_cursor) + sizeof(struct spa_meta_bitmap) + 128 * 128 * 4);
    const int32_t cursor_max =
        (int32_t)(sizeof(struct spa_meta_cursor) + sizeof(struct spa_meta_bitmap) + 1024 * 1024 * 4);
    params[n_params++] = (const struct spa_pod *)spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Cursor),
        SPA_PARAM_META_size, SPA_POD_CHOICE_RANGE_Int(
            cursor_default,
            (int32_t)sizeof(struct spa_meta_cursor),
            cursor_max
        )
    );

    pw_stream_update_params(ctx->stream, params, n_params);
}

static void add_damage(PanePwRect *rects, uint32_t *count, bool *overflow, const struct spa_region *r) {
    if (r->size.width == 0 || r->size.height == 0) {
        return;
    }
    if (*count >= PANE_PW_MAX_DAMAGE) {
        *overflow = true;
        return;
    }
    rects[*count].x = r->position.x;
    rects[*count].y = r->position.y;
    rects[*count].width = r->size.width;
    rects[*count].height = r->size.height;
    (*count)++;
}

/* A buffer we do not display still describes changes that the newer one contains. */
static void remember_skipped_damage(struct PanePwStream *ctx, struct spa_buffer *buf) {
    struct spa_meta *meta = spa_buffer_find_meta(buf, SPA_META_VideoDamage);
    if (!meta || !meta->data) {
        ctx->skipped_damage_overflow = true;
        return;
    }
    struct spa_meta_region *r;
    spa_meta_for_each(r, meta) {
        if (!spa_meta_region_is_valid(r)) {
            break;
        }
        add_damage(ctx->skipped_damage, &ctx->num_skipped_damage, &ctx->skipped_damage_overflow, &r->region);
    }
}

static bool has_cursor_bitmap(struct spa_buffer *buf) {
    struct spa_meta *meta = spa_buffer_find_meta(buf, SPA_META_Cursor);
    if (!meta || !meta->data || meta->size < sizeof(struct spa_meta_cursor)) {
        return false;
    }
    const struct spa_meta_cursor *mc = (const struct spa_meta_cursor *)meta->data;
    return spa_meta_cursor_is_valid(mc) && mc->bitmap_offset >= sizeof(struct spa_meta_cursor);
}

/* KWin marks buffers that only move the pointer as corrupted: in the chunk, older versions in the
 * header. Their pixels are leftovers of an earlier picture. */
static bool has_picture(struct spa_buffer *buf) {
    const struct spa_meta_header *hdr = (const struct spa_meta_header *)spa_buffer_find_meta_data(
        buf, SPA_META_Header, sizeof(*hdr)
    );
    if (hdr && (hdr->flags & SPA_META_HEADER_FLAG_CORRUPTED)) {
        return false;
    }
    if (buf->n_datas == 0 || !buf->datas[0].chunk) {
        return false;
    }
    const struct spa_chunk *chunk = buf->datas[0].chunk;
    return chunk->size > 0 && !(chunk->flags & SPA_CHUNK_FLAG_CORRUPTED);
}

static void deliver_buffer(struct PanePwStream *ctx, struct pw_buffer *b, bool cursor_only);

static void on_stream_process(void *data) {
    struct PanePwStream *ctx = (struct PanePwStream *)data;
    if (!ctx->has_format || !ctx->on_frame) {
        struct pw_buffer *drop = pw_stream_dequeue_buffer(ctx->stream);
        if (drop) {
            pw_stream_queue_buffer(ctx->stream, drop);
        }
        return;
    }

    /* Show only the newest picture to avoid queue buildup. A buffer that only moves the pointer
     * must not replace a picture queued before it. */
    struct pw_buffer *picture = NULL;
    struct pw_buffer *cursor = NULL;
    struct pw_buffer *next = NULL;
    while ((next = pw_stream_dequeue_buffer(ctx->stream)) != NULL) {
        /* KWin sends each cursor shape once; do not lose it with a stale buffer. */
        if (cursor != NULL) {
            if (has_cursor_bitmap(cursor->buffer)) {
                deliver_buffer(ctx, cursor, true);
            }
            if (cursor != picture) {
                pw_stream_queue_buffer(ctx->stream, cursor);
            }
        }
        cursor = next;
        if (has_picture(next->buffer)) {
            if (picture != NULL) {
                remember_skipped_damage(ctx, picture->buffer);
                pw_stream_queue_buffer(ctx->stream, picture);
            }
            picture = next;
        }
    }
    /* The pointer goes first, as encoding the picture takes longer. */
    if (cursor != NULL) {
        deliver_buffer(ctx, cursor, true);
        if (cursor != picture) {
            pw_stream_queue_buffer(ctx->stream, cursor);
        }
    }
    if (picture != NULL) {
        deliver_buffer(ctx, picture, false);
        pw_stream_queue_buffer(ctx->stream, picture);
    }
}

/* Hands over either the pointer or the picture of a buffer.
 * Invokes the consumer while the buffer is still ours, so KWin cannot draw into it meanwhile. */
static void deliver_buffer(struct PanePwStream *ctx, struct pw_buffer *b, bool cursor_only) {
    struct spa_buffer *buf = b->buffer;
    PanePwFrame frame;
    memset(&frame, 0, sizeof(frame));
    frame.capture_us = monotonic_us();
    frame.width = ctx->video_info.size.width;
    frame.height = ctx->video_info.size.height;
    frame.format = spa_to_pane_format(ctx->video_info.format);
    frame.drm_modifier = ctx->has_modifier ? ctx->video_info.modifier : DRM_FORMAT_MOD_INVALID;

    struct spa_meta_header *hdr = (struct spa_meta_header *)spa_buffer_find_meta_data(
        buf, SPA_META_Header, sizeof(*hdr)
    );
    if (hdr) {
        frame.pts_ns = (uint64_t)(hdr->pts > 0 ? hdr->pts : 0);
        frame.seq = hdr->seq;
    }

    /* Extract SPA_META_VideoDamage rectangles */
    bool overflow = false;
    struct spa_meta *dmg_meta = spa_buffer_find_meta(buf, SPA_META_VideoDamage);
    if (dmg_meta && dmg_meta->data && dmg_meta->size >= sizeof(struct spa_meta_region)) {
        frame.has_damage_meta = true;
        struct spa_meta_region *r;
        spa_meta_for_each(r, dmg_meta) {
            if (!spa_meta_region_is_valid(r)) {
                break;
            }
            add_damage(frame.damage, &frame.num_damage, &overflow, &r->region);
        }
    }
    if (!cursor_only) {
        for (uint32_t i = 0; i < ctx->num_skipped_damage; i++) {
            const struct spa_region region = {
                .position = {ctx->skipped_damage[i].x, ctx->skipped_damage[i].y},
                .size = {ctx->skipped_damage[i].width, ctx->skipped_damage[i].height},
            };
            add_damage(frame.damage, &frame.num_damage, &overflow, &region);
        }
        if (overflow || ctx->skipped_damage_overflow) {
            frame.num_damage = 1;
            frame.damage[0] = (PanePwRect){0, 0, frame.width, frame.height};
        }
        ctx->num_skipped_damage = 0;
        ctx->skipped_damage_overflow = false;
    }

    /* Extract SPA_META_Cursor (separate cursor position + bitmap, never baked in video) */
    struct spa_meta *cur_meta = cursor_only ? spa_buffer_find_meta(buf, SPA_META_Cursor) : NULL;
    if (cur_meta && cur_meta->data && cur_meta->size >= sizeof(struct spa_meta_cursor)) {
        const struct spa_meta_cursor *mc = (const struct spa_meta_cursor *)cur_meta->data;
        if (spa_meta_cursor_is_valid(mc)) {
            frame.cursor.valid = true;
            frame.cursor.id = mc->id;
            frame.cursor.x = mc->position.x;
            frame.cursor.y = mc->position.y;
            frame.cursor.hotspot_x = mc->hotspot.x;
            frame.cursor.hotspot_y = mc->hotspot.y;
            frame.cursor.visible = true;

            if (mc->bitmap_offset >= sizeof(struct spa_meta_cursor) &&
                mc->bitmap_offset + sizeof(struct spa_meta_bitmap) <= cur_meta->size) {
                const uint8_t *base = (const uint8_t *)cur_meta->data;
                const struct spa_meta_bitmap *mb =
                    (const struct spa_meta_bitmap *)(base + mc->bitmap_offset);
                if (spa_meta_bitmap_is_valid(mb)) {
                    frame.cursor.has_bitmap = true;
                    frame.cursor.bitmap_format = spa_to_pane_format(mb->format);
                    frame.cursor.bitmap_width = mb->size.width;
                    frame.cursor.bitmap_height = mb->size.height;
                    frame.cursor.bitmap_stride = mb->stride;
                    if (mb->offset == 0 || mb->size.width == 0 || mb->size.height == 0) {
                        frame.cursor.visible = false;
                    } else {
                        size_t pixel_off = (size_t)mc->bitmap_offset + (size_t)mb->offset;
                        size_t needed = (size_t)(mb->stride > 0 ? mb->stride : 0) * (size_t)mb->size.height;
                        if (pixel_off + needed <= cur_meta->size) {
                            frame.cursor.bitmap_data = base + pixel_off;
                            frame.cursor.bitmap_data_size = (uint32_t)needed;
                        }
                    }
                }
            }
        }
    }

    /* Extract video planes (DMA-BUF preferred; MemFd / MemPtr fallback) */
    void *mapped_ptrs[PANE_PW_MAX_PLANES] = {NULL, NULL, NULL, NULL};
    size_t mapped_lens[PANE_PW_MAX_PLANES] = {0, 0, 0, 0};

    if (!cursor_only) {
        uint32_t n_planes = buf->n_datas;
        if (n_planes > PANE_PW_MAX_PLANES) {
            n_planes = PANE_PW_MAX_PLANES;
        }
        uint32_t dtype = buf->datas[0].type;

        if (dtype == SPA_DATA_DmaBuf && buf->datas[0].fd >= 0) {
            frame.buffer_kind = PANE_PW_BUF_DMABUF;
            frame.has_video_data = true;
            frame.num_planes = n_planes;
            for (uint32_t i = 0; i < n_planes; i++) {
                frame.planes[i].fd = (int)buf->datas[i].fd;
                frame.planes[i].offset = buf->datas[i].chunk->offset;
                frame.planes[i].stride = (uint32_t)buf->datas[i].chunk->stride;
                frame.planes[i].size = buf->datas[i].chunk->size;
            }
        } else if (dtype == SPA_DATA_MemPtr && buf->datas[0].data != NULL) {
            frame.buffer_kind = PANE_PW_BUF_CPU_PTR;
            frame.has_video_data = true;
            frame.num_planes = n_planes;
            for (uint32_t i = 0; i < n_planes; i++) {
                frame.planes[i].fd = -1;
                frame.planes[i].offset = buf->datas[i].chunk->offset;
                frame.planes[i].stride = (uint32_t)buf->datas[i].chunk->stride;
                frame.planes[i].size = buf->datas[i].chunk->size;
                frame.planes[i].cpu_data =
                    (const uint8_t *)buf->datas[i].data + buf->datas[i].chunk->offset;
            }
        } else if (dtype == SPA_DATA_MemFd && buf->datas[0].fd >= 0) {
            bool ok = true;
            frame.buffer_kind = PANE_PW_BUF_CPU_PTR;
            frame.num_planes = n_planes;
            for (uint32_t i = 0; i < n_planes; i++) {
                size_t map_len = (size_t)buf->datas[i].maxsize;
                if (map_len == 0) {
                    map_len = (size_t)buf->datas[i].mapoffset +
                              (size_t)buf->datas[i].chunk->offset +
                              (size_t)buf->datas[i].chunk->size;
                }
                void *ptr = mmap(
                    NULL, map_len, PROT_READ, MAP_SHARED, (int)buf->datas[i].fd, 0
                );
                if (ptr == MAP_FAILED) {
                    ok = false;
                    break;
                }
                mapped_ptrs[i] = ptr;
                mapped_lens[i] = map_len;
                frame.planes[i].fd = -1;
                frame.planes[i].offset = buf->datas[i].chunk->offset;
                frame.planes[i].stride = (uint32_t)buf->datas[i].chunk->stride;
                frame.planes[i].size = buf->datas[i].chunk->size;
                frame.planes[i].cpu_data =
                    (const uint8_t *)ptr + buf->datas[i].mapoffset + buf->datas[i].chunk->offset;
            }
            frame.has_video_data = ok;
        }
    }

    ctx->on_frame(ctx->user_data, &frame);

    for (uint32_t i = 0; i < PANE_PW_MAX_PLANES; i++) {
        if (mapped_ptrs[i]) {
            munmap(mapped_ptrs[i], mapped_lens[i]);
        }
    }
}

static const struct pw_stream_events g_stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_stream_state_changed,
    .param_changed = on_stream_param_changed,
    .process = on_stream_process,
};

PanePwStream *pane_pw_stream_start(
    const char *target_object,
    uint32_t target_width,
    uint32_t target_height,
    bool lock_size,
    uint32_t max_fps,
    const uint64_t *modifiers,
    uint32_t num_modifiers,
    PanePwFrameCallback on_frame,
    PanePwStateCallback on_state,
    void *user_data,
    char *err_buf,
    size_t err_buf_len
) {
    pthread_once(&g_pw_init_once, do_pw_init);

    struct PanePwStream *ctx = (struct PanePwStream *)calloc(1, sizeof(*ctx));
    if (!ctx) {
        snprintf(err_buf, err_buf_len, "out of memory allocating PanePwStream");
        return NULL;
    }
    ctx->target_width = target_width >= 64 ? target_width : 1920;
    ctx->target_height = target_height >= 64 ? target_height : 1080;
    ctx->lock_size = lock_size;
    ctx->max_fps = max_fps > 0 ? max_fps : 144;
    ctx->on_frame = on_frame;
    ctx->on_state = on_state;
    ctx->user_data = user_data;

    ctx->loop = pw_thread_loop_new("pane-pw-capture", NULL);
    if (!ctx->loop) {
        snprintf(err_buf, err_buf_len, "pw_thread_loop_new failed");
        free(ctx);
        return NULL;
    }

    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Video",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Screen",
        PW_KEY_APP_NAME, "Pane Host",
        NULL
    );
    if (target_object && target_object[0] != '\0') {
        pw_properties_set(props, PW_KEY_TARGET_OBJECT, target_object);
    }

    ctx->stream = pw_stream_new_simple(
        pw_thread_loop_get_loop(ctx->loop),
        "pane-screencast-sink",
        props,
        &g_stream_events,
        ctx
    );
    if (!ctx->stream) {
        snprintf(err_buf, err_buf_len, "pw_stream_new_simple failed");
        pw_thread_loop_destroy(ctx->loop);
        free(ctx);
        return NULL;
    }

    uint8_t pod_buf[2048];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    const struct spa_pod *params[2];
    params[0] = build_format_param(
        &b, modifiers, num_modifiers, 0, ctx->target_width, ctx->target_height, ctx->lock_size, ctx->max_fps
    );
    params[1] = build_format_param(
        &b, NULL, 0, 0, ctx->target_width, ctx->target_height, ctx->lock_size, ctx->max_fps
    );

    int rc = pw_stream_connect(
        ctx->stream,
        PW_DIRECTION_INPUT,
        PW_ID_ANY,
        (enum pw_stream_flags)(PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS),
        params,
        2
    );
    if (rc < 0) {
        snprintf(err_buf, err_buf_len, "pw_stream_connect failed: %s", strerror(-rc));
        pw_stream_destroy(ctx->stream);
        pw_thread_loop_destroy(ctx->loop);
        free(ctx);
        return NULL;
    }

    rc = pw_thread_loop_start(ctx->loop);
    if (rc < 0) {
        snprintf(err_buf, err_buf_len, "pw_thread_loop_start failed: %s", strerror(-rc));
        pw_stream_disconnect(ctx->stream);
        pw_stream_destroy(ctx->stream);
        pw_thread_loop_destroy(ctx->loop);
        free(ctx);
        return NULL;
    }

    return ctx;
}

void pane_pw_stream_stop(PanePwStream *ctx) {
    if (!ctx) {
        return;
    }
    if (ctx->loop) {
        pw_thread_loop_stop(ctx->loop);
    }
    if (ctx->stream) {
        pw_stream_disconnect(ctx->stream);
        pw_stream_destroy(ctx->stream);
    }
    if (ctx->loop) {
        pw_thread_loop_destroy(ctx->loop);
    }
    free(ctx);
}
