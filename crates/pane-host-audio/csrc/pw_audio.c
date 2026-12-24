/* Records what the default output device plays, as 48 kHz stereo floats. */
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>

#include <pipewire/pipewire.h>
#include <spa/param/audio/format-utils.h>

typedef void (*PaneAudioCallback)(void *user, const float *samples, uint32_t count);

typedef struct PaneAudio {
    struct pw_thread_loop *loop;
    struct pw_stream *stream;
    PaneAudioCallback callback;
    void *user;
} PaneAudio;

static void on_process(void *data) {
    PaneAudio *a = data;
    struct pw_buffer *b;
    while ((b = pw_stream_dequeue_buffer(a->stream))) {
        struct spa_data *d = &b->buffer->datas[0];
        if (d->data && d->chunk) {
            uint32_t offset = SPA_MIN(d->chunk->offset, d->maxsize);
            uint32_t size = SPA_MIN(d->chunk->size, d->maxsize - offset);
            a->callback(a->user, SPA_PTROFF(d->data, offset, const float), size / sizeof(float));
        }
        pw_stream_queue_buffer(a->stream, b);
    }
}

static const struct pw_stream_events events = {
    PW_VERSION_STREAM_EVENTS,
    .process = on_process,
};

void pane_audio_stop(PaneAudio *a) {
    if (!a) return;
    if (a->loop) pw_thread_loop_stop(a->loop);
    if (a->stream) pw_stream_destroy(a->stream);
    if (a->loop) pw_thread_loop_destroy(a->loop);
    free(a);
}

/* The callback runs on PipeWire's thread until pane_audio_stop returns. */
PaneAudio *pane_audio_start(const char *target, PaneAudioCallback callback, void *user) {
    pw_init(NULL, NULL);
    PaneAudio *a = calloc(1, sizeof *a);
    if (!a) return NULL;
    a->callback = callback;
    a->user = user;
    a->loop = pw_thread_loop_new("pane-audio", NULL);
    if (!a->loop) goto fail;

    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Screen",
        PW_KEY_NODE_NAME, "pane-sound",
        PW_KEY_NODE_DESCRIPTION, "Pane: sound for the phone",
        /* The output device itself rather than a microphone. Follows the default device. */
        PW_KEY_STREAM_CAPTURE_SINK, "true",
        /* Lets the device sleep while nothing plays. */
        PW_KEY_NODE_PASSIVE, "true",
        PW_KEY_NODE_LATENCY, "480/48000",
        NULL);
    if (target) pw_properties_set(props, PW_KEY_TARGET_OBJECT, target);

    pw_thread_loop_lock(a->loop);
    a->stream = pw_stream_new_simple(
        pw_thread_loop_get_loop(a->loop), "Pane sound", props, &events, a);
    if (!a->stream) {
        pw_thread_loop_unlock(a->loop);
        goto fail;
    }
    uint8_t buffer[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buffer, sizeof buffer);
    const struct spa_pod *params[1] = {spa_format_audio_raw_build(
        &b, SPA_PARAM_EnumFormat,
        &SPA_AUDIO_INFO_RAW_INIT(.format = SPA_AUDIO_FORMAT_F32, .rate = 48000, .channels = 2,
                                 .position = {SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR}))};
    int res = pw_stream_connect(
        a->stream, PW_DIRECTION_INPUT, PW_ID_ANY,
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_RT_PROCESS,
        params, 1);
    if (res >= 0) res = pw_thread_loop_start(a->loop);
    pw_thread_loop_unlock(a->loop);
    if (res >= 0) return a;
fail:
    pane_audio_stop(a);
    return NULL;
}
