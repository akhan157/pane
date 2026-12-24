/* moonlight pair HOST KEYDIR PIN
 * moonlight run HOST KEYDIR KBPS            -> [u64 time us][u32 length][frame] on stdout */
#include <Limelight.h>
#include <client.h>
#include <errors.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static int out;

static uint64_t now_us(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000000ull + t.tv_nsec / 1000;
}
static void put(const void *p, size_t n) {
    while (n) {
        ssize_t w = write(out, p, n);
        if (w <= 0) _exit(0);
        p = (const char *)p + w; n -= w;
    }
}
static int setup(int format, int w, int h, int fps, void *ctx, int flags) {
    fprintf(stderr, "moonlight: format %x %dx%d@%d\n", format, w, h, fps);
    return 0;
}
static int unit(PDECODE_UNIT u) {
    uint64_t t = now_us();
    uint32_t len = u->fullLength;
    put(&t, 8); put(&len, 4);
    for (PLENTRY e = u->bufferList; e; e = e->next) put(e->data, e->length);
    return DR_OK;
}
static void nop(void) {}
static void nopi(int a) { (void)a; }
static void stage_failed(int s, int e) { fprintf(stderr, "stage %s failed %d\n", LiGetStageName(s), e); }
static void terminated(int e) { fprintf(stderr, "terminated %d\n", e); _exit(1); }
static int ainit(int c, const POPUS_MULTISTREAM_CONFIGURATION o, void *x, int f) { return 0; }
static void aplay(char *d, int n) {}

int main(int argc, char **argv) {
    SERVER_DATA server = {0};
    out = dup(1); dup2(2, 1);
    int r = gs_init(&server, argv[2], 47989, argv[3], 1, true);
    if (r) { fprintf(stderr, "gs_init %d %s\n", r, gs_error); return 1; }
    if (!strcmp(argv[1], "pair")) {
        r = gs_pair(&server, argv[4]);
        fprintf(stderr, "pair %d %s\n", r, r ? gs_error : "ok");
        return r != 0;
    }
    PAPP_LIST apps;
    if (gs_applist(&server, &apps)) return 1;
    STREAM_CONFIGURATION c;
    LiInitializeStreamConfiguration(&c);
    c.width = 1920; c.height = 1080; c.fps = 60; c.bitrate = atoi(argv[4]);
    c.packetSize = 1024; c.streamingRemotely = STREAM_CFG_AUTO;
    c.audioConfiguration = AUDIO_CONFIGURATION_STEREO;
    c.supportedVideoFormats = VIDEO_FORMAT_H264 | VIDEO_FORMAT_H265;
    c.colorSpace = COLORSPACE_REC_709; c.colorRange = COLOR_RANGE_LIMITED;
    c.encryptionFlags = ENCFLG_AUDIO;
    server.currentGame = 0;
    r = gs_start_app(&server, &c, apps->id, false, true, 0);
    if (r) { fprintf(stderr, "start %d %s\n", r, gs_error); return 1; }
    DECODER_RENDERER_CALLBACKS v; LiInitializeVideoCallbacks(&v);
    v.setup = setup; v.submitDecodeUnit = unit; v.capabilities = CAPABILITY_DIRECT_SUBMIT;
    AUDIO_RENDERER_CALLBACKS a; LiInitializeAudioCallbacks(&a);
    a.init = ainit; a.decodeAndPlaySample = aplay; a.capabilities = CAPABILITY_DIRECT_SUBMIT;
    CONNECTION_LISTENER_CALLBACKS l; LiInitializeConnectionCallbacks(&l);
    l.stageStarting = nopi; l.stageComplete = nopi; l.stageFailed = stage_failed;
    l.connectionStarted = nop; l.connectionTerminated = terminated;
    r = LiStartConnection(&server.serverInfo, &c, &l, &v, &a, NULL, 0, NULL, 0);
    if (r) { fprintf(stderr, "connect %d\n", r); return 1; }
    for (;;) pause();
}
