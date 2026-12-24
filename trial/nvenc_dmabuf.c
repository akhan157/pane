/* Checks that Pane reads an Nvidia screen buffer in place: the same picture must give the same bytes as
 * when it comes from ordinary memory. Needs /dev/dri/renderD128 and libgbm.
 * cc -O2 -I../crates/pane-host-video/csrc nvenc_dmabuf.c ../crates/pane-host-video/csrc/nvenc_encode.c -o t -ldl -lgbm -lEGL */
#include "nvenc_encode.h"

#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES3/gl3.h>
#include <GLES2/gl2ext.h>
#include <fcntl.h>
#include <gbm.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define W 1920
#define H 1080
#define DIE(...) do { fprintf(stderr, __VA_ARGS__); fprintf(stderr, " (EGL %x)\n", eglGetError()); return 1; } while (0)
#define GL(type, name) type name##_ = (type)eglGetProcAddress(#name)

static double now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1e3 + t.tv_nsec / 1e6;
}

int main(void) {
    const char *node = "/dev/dri/renderD128";
    char err[256] = "";
    uint64_t mods[64];
    int n = pane_nvenc_modifiers(NULL, mods, 64, err, sizeof(err));
    if (n < 1) DIE("modifiers: %d %s", n, err);
    int fd = open(node, O_RDWR | O_CLOEXEC);
    struct gbm_device *gbm = fd < 0 ? NULL : gbm_create_device(fd);
    if (!gbm) DIE("gbm device");
    printf("%d layouts, gbm backend %s\n", n, gbm_device_get_backend_name(gbm));
    struct gbm_bo *bo = gbm_bo_create_with_modifiers(gbm, W, H, GBM_FORMAT_XRGB8888, mods, n);
    if (!bo) DIE("gbm buffer");
    PaneVaapiDmaBufInput in = {.width = W, .height = H, .format = PANE_VAAPI_FMT_BGRX, .drm_modifier = gbm_bo_get_modifier(bo),
        .num_planes = 1, .fds = {gbm_bo_get_fd(bo)}, .offsets = {gbm_bo_get_offset(bo, 0)}, .pitches = {gbm_bo_get_stride(bo)}};
    printf("layout %llx, stride %u\n", (unsigned long long)in.drm_modifier, in.pitches[0]);

    /* Draw into it as KWin would, on a context of our own. */
    EGLDisplay dpy = eglGetPlatformDisplay(EGL_PLATFORM_GBM_KHR, gbm, NULL);
    if (!eglInitialize(dpy, NULL, NULL)) DIE("display");
    eglBindAPI(EGL_OPENGL_ES_API);
    EGLContext ctx = eglCreateContext(dpy, EGL_NO_CONFIG_KHR, EGL_NO_CONTEXT, (EGLint[]){EGL_CONTEXT_MAJOR_VERSION, 3, EGL_NONE});
    if (!eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, ctx)) DIE("context");
    GL(PFNEGLCREATEIMAGEKHRPROC, eglCreateImageKHR);
    GL(PFNGLEGLIMAGETARGETTEXTURE2DOESPROC, glEGLImageTargetTexture2DOES);
    GL(PFNGLGENTEXTURESPROC, glGenTextures); GL(PFNGLBINDTEXTUREPROC, glBindTexture);
    GL(PFNGLTEXSUBIMAGE2DPROC, glTexSubImage2D); GL(PFNGLGETERRORPROC, glGetError); GL(PFNGLFINISHPROC, glFinish);
    EGLint at[] = {EGL_WIDTH, W, EGL_HEIGHT, H, EGL_LINUX_DRM_FOURCC_EXT, GBM_FORMAT_XRGB8888, EGL_DMA_BUF_PLANE0_FD_EXT, in.fds[0],
        EGL_DMA_BUF_PLANE0_OFFSET_EXT, in.offsets[0], EGL_DMA_BUF_PLANE0_PITCH_EXT, in.pitches[0],
        EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT, (EGLint)in.drm_modifier, EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT, (EGLint)(in.drm_modifier >> 32), EGL_NONE};
    EGLImageKHR image = eglCreateImageKHR_(dpy, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, NULL, at);
    if (!image) DIE("image");
    GLuint tex;
    glGenTextures_(1, &tex); glBindTexture_(GL_TEXTURE_2D, tex); glEGLImageTargetTexture2DOES_(GL_TEXTURE_2D, image);

    /* Shapes and noise, so that a wrong layout, order or offset shows. */
    uint8_t *pic = malloc(W * H * 4);
    int bad = 0;
    for (int half = 1; half <= 2; half++) {
        PaneNvencEncoder *a = pane_nvenc_create(NULL, 0, W / half, H / half, 28, 60, err, sizeof(err));
        PaneNvencEncoder *b = pane_nvenc_create(NULL, 0, W / half, H / half, 28, 60, err, sizeof(err));
        if (!a || !b) DIE("encoder: %s", err);
        double ms = 0;
        for (int f = 0; f < 60; f++) {
            for (int y = 0; y < H; y++) for (int x = 0; x < W; x++) {
                uint8_t *p = pic + (y * W + x) * 4;
                int ink = ((x + f * 11) * 7 + y * 3) % 14 < 4 && (y + x / 40) % 18 < 12;
                p[0] = ink ? 20 : 250 - x / 16; p[1] = ink ? 40 : 240 - y / 8; p[2] = ink ? 60 : 200; p[3] = 255;
            }
            glTexSubImage2D_(GL_TEXTURE_2D, 0, 0, 0, W, H, GL_RGBA, GL_UNSIGNED_BYTE, pic);
            int e = glGetError_();
            glFinish_();
            if (e) DIE("upload: %x", e);
            const uint8_t *da, *db; size_t sa, sb; bool k;
            static int8_t map[60 * 34];
            uint32_t count = ((W / half + 31) / 32) * ((H / half + 31) / 32);
            double start = now();
            if (pane_nvenc_load_dmabuf(b, &in, err, sizeof(err))) DIE("import: %s", err);
            ms += now() - start;
            if (eglGetCurrentContext() == ctx) printf("context was left alone\n");
            eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, ctx);
            if (pane_nvenc_load_cpu(a, pic, W * 4, W, H, true, err, sizeof(err))) DIE("cpu: %s", err);
            eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, ctx);
            if (pane_nvenc_encode(a, f == 30, f, map, count, &da, &sa, &k, err, sizeof(err)) ||
                pane_nvenc_encode(b, f == 30, f, map, count, &db, &sb, &k, err, sizeof(err))) DIE("encode: %s", err);
            if (sa != sb || memcmp(da, db, sa)) bad++;
        }
        printf("size 1/%d: %d of 60 frames differ, importing and converting %.2f ms\n", half, bad, ms / 60);
        pane_nvenc_destroy(a); pane_nvenc_destroy(b);
        eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, ctx);
    }
    return bad != 0;
}
