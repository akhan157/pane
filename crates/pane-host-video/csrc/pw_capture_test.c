/* Runs the buffer selection of pw_capture.c on made-up queues, without PipeWire or KWin. */

#include <pipewire/pipewire.h>

static struct pw_buffer *test_dequeue(struct pw_stream *stream);
static int test_queue(struct pw_stream *stream, struct pw_buffer *b);

#define pw_stream_dequeue_buffer test_dequeue
#define pw_stream_queue_buffer test_queue
#define pane_pw_stream_start test_pane_pw_stream_start
#define pane_pw_stream_stop test_pane_pw_stream_stop
#include "pw_capture.c"

#define TEST_MAX_BUFFERS 8

typedef struct PanePwTestBuffer {
    bool has_picture;
    /* Also the x position of its damage, so a test can tell whose damage arrived. */
    uint32_t id;
    /* 0 for none. Also the width of the bitmap. */
    uint32_t cursor_bitmap;
} PanePwTestBuffer;

struct test_buffer {
    struct pw_buffer pw;
    struct spa_buffer spa;
    struct spa_data data;
    struct spa_chunk chunk;
    struct spa_meta metas[2];
    struct spa_meta_region damage[2];
    struct {
        struct spa_meta_cursor cursor;
        struct spa_meta_bitmap bitmap;
        uint8_t pixels[TEST_MAX_BUFFERS * 4];
    } cursor;
    uint8_t pixels[4];
};

static struct test_buffer g_queue[TEST_MAX_BUFFERS];
static uint32_t g_count, g_next, g_returned;

static struct pw_buffer *test_dequeue(struct pw_stream *stream) {
    return g_next < g_count ? &g_queue[g_next++].pw : NULL;
}

static int test_queue(struct pw_stream *stream, struct pw_buffer *b) {
    g_returned++;
    return 0;
}

/* Returns how many buffers were given back. */
uint32_t pane_pw_test_process(
    const PanePwTestBuffer *buffers, uint32_t count, PanePwFrameCallback on_frame, void *user_data
) {
    memset(g_queue, 0, sizeof(g_queue));
    g_count = count < TEST_MAX_BUFFERS ? count : TEST_MAX_BUFFERS;
    g_next = 0;
    g_returned = 0;
    for (uint32_t i = 0; i < g_count; i++) {
        struct test_buffer *t = &g_queue[i];
        t->pw.buffer = &t->spa;
        t->spa.n_datas = 1;
        t->spa.datas = &t->data;
        t->spa.n_metas = 2;
        t->spa.metas = t->metas;

        t->pixels[0] = (uint8_t)buffers[i].id;
        t->data.type = SPA_DATA_MemPtr;
        t->data.data = t->pixels;
        t->data.chunk = &t->chunk;
        t->chunk.size = sizeof(t->pixels);
        t->chunk.stride = sizeof(t->pixels);
        t->chunk.flags = buffers[i].has_picture ? SPA_CHUNK_FLAG_NONE : SPA_CHUNK_FLAG_CORRUPTED;

        t->metas[0] = (struct spa_meta){SPA_META_VideoDamage, sizeof(t->damage), t->damage};
        if (buffers[i].has_picture) {
            t->damage[0].region.position.x = (int32_t)buffers[i].id;
            t->damage[0].region.size = SPA_RECTANGLE(1, 1);
        }

        t->metas[1] = (struct spa_meta){SPA_META_Cursor, sizeof(t->cursor), &t->cursor};
        t->cursor.cursor.id = 1;
        t->cursor.cursor.position.x = (int32_t)buffers[i].id;
        if (buffers[i].cursor_bitmap) {
            t->cursor.cursor.bitmap_offset = sizeof(struct spa_meta_cursor);
            t->cursor.bitmap.format = SPA_VIDEO_FORMAT_BGRA;
            t->cursor.bitmap.size = SPA_RECTANGLE(buffers[i].cursor_bitmap, 1);
            t->cursor.bitmap.stride = (int32_t)buffers[i].cursor_bitmap * 4;
            t->cursor.bitmap.offset = sizeof(struct spa_meta_bitmap);
        }
    }
    struct PanePwStream ctx;
    memset(&ctx, 0, sizeof(ctx));
    ctx.has_format = true;
    ctx.video_info.size = SPA_RECTANGLE(1920, 1080);
    ctx.video_info.format = SPA_VIDEO_FORMAT_BGRx;
    ctx.on_frame = on_frame;
    ctx.user_data = user_data;
    on_stream_process(&ctx);
    return g_returned;
}
