#include "nvenc_encode.h"

#include <dlfcn.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES3/gl3.h>
#include <GLES2/gl2ext.h>

#include "ffnvcodec/dynlink_cuda.h"
#include "ffnvcodec/nvEncodeAPI.h"

#ifndef EGL_CUDA_DEVICE_NV
#define EGL_CUDA_DEVICE_NV 0x323A
#endif
#ifndef EGL_DRM_RENDER_NODE_FILE_EXT
#define EGL_DRM_RENDER_NODE_FILE_EXT 0x3377
#endif
#define FOURCC(a, b, c, d) ((uint32_t)(a) | (uint32_t)(b) << 8 | (uint32_t)(c) << 16 | (uint32_t)(d) << 24)
#define MODIFIER_INVALID 0x00ffffffffffffffULL

#define FAIL(...) do { snprintf(err, err_len, __VA_ARGS__); goto fail; } while (0)
#define CUDA(call) do { CUresult rc_ = cu.call; if (rc_ != CUDA_SUCCESS) FAIL("CUDA " #call ": error %d", (int)rc_); } while (0)

#define EGL_FUNCTIONS(F) \
    F(PFNEGLQUERYDEVICESEXTPROC, eglQueryDevicesEXT) \
    F(PFNEGLQUERYDEVICESTRINGEXTPROC, eglQueryDeviceStringEXT) \
    F(PFNEGLQUERYDEVICEATTRIBEXTPROC, eglQueryDeviceAttribEXT) \
    F(PFNEGLGETPLATFORMDISPLAYEXTPROC, eglGetPlatformDisplayEXT) \
    F(PFNEGLINITIALIZEPROC, eglInitialize) \
    F(PFNEGLBINDAPIPROC, eglBindAPI) \
    F(PFNEGLCREATECONTEXTPROC, eglCreateContext) \
    F(PFNEGLDESTROYCONTEXTPROC, eglDestroyContext) \
    F(PFNEGLMAKECURRENTPROC, eglMakeCurrent) \
    F(PFNEGLGETERRORPROC, eglGetError) \
    F(PFNEGLCREATEIMAGEKHRPROC, eglCreateImageKHR) \
    F(PFNEGLDESTROYIMAGEKHRPROC, eglDestroyImageKHR) \
    F(PFNEGLQUERYDMABUFMODIFIERSEXTPROC, eglQueryDmaBufModifiersEXT)

#define GL_FUNCTIONS(F) \
    F(PFNGLGENTEXTURESPROC, glGenTextures) \
    F(PFNGLDELETETEXTURESPROC, glDeleteTextures) \
    F(PFNGLBINDTEXTUREPROC, glBindTexture) \
    F(PFNGLTEXPARAMETERIPROC, glTexParameteri) \
    F(PFNGLTEXSTORAGE2DPROC, glTexStorage2D) \
    F(PFNGLTEXSUBIMAGE2DPROC, glTexSubImage2D) \
    F(PFNGLPIXELSTOREIPROC, glPixelStorei) \
    F(PFNGLGENFRAMEBUFFERSPROC, glGenFramebuffers) \
    F(PFNGLDELETEFRAMEBUFFERSPROC, glDeleteFramebuffers) \
    F(PFNGLBINDFRAMEBUFFERPROC, glBindFramebuffer) \
    F(PFNGLFRAMEBUFFERTEXTURE2DPROC, glFramebufferTexture2D) \
    F(PFNGLCHECKFRAMEBUFFERSTATUSPROC, glCheckFramebufferStatus) \
    F(PFNGLCREATESHADERPROC, glCreateShader) \
    F(PFNGLSHADERSOURCEPROC, glShaderSource) \
    F(PFNGLCOMPILESHADERPROC, glCompileShader) \
    F(PFNGLGETSHADERIVPROC, glGetShaderiv) \
    F(PFNGLGETSHADERINFOLOGPROC, glGetShaderInfoLog) \
    F(PFNGLDELETESHADERPROC, glDeleteShader) \
    F(PFNGLCREATEPROGRAMPROC, glCreateProgram) \
    F(PFNGLDELETEPROGRAMPROC, glDeleteProgram) \
    F(PFNGLATTACHSHADERPROC, glAttachShader) \
    F(PFNGLLINKPROGRAMPROC, glLinkProgram) \
    F(PFNGLGETPROGRAMIVPROC, glGetProgramiv) \
    F(PFNGLUSEPROGRAMPROC, glUseProgram) \
    F(PFNGLGETUNIFORMLOCATIONPROC, glGetUniformLocation) \
    F(PFNGLUNIFORM2FPROC, glUniform2f) \
    F(PFNGLGENVERTEXARRAYSPROC, glGenVertexArrays) \
    F(PFNGLBINDVERTEXARRAYPROC, glBindVertexArray) \
    F(PFNGLVIEWPORTPROC, glViewport) \
    F(PFNGLDRAWARRAYSPROC, glDrawArrays) \
    F(PFNGLGETERRORPROC, glGetError) \
    F(PFNGLEGLIMAGETARGETTEXTURE2DOESPROC, glEGLImageTargetTexture2DOES)

#define CUDA_FUNCTIONS(F) \
    F(tcuInit, Init, "cuInit") \
    F(tcuCtxCreate_v2, CtxCreate, "cuCtxCreate_v2") \
    F(tcuCtxDestroy_v2, CtxDestroy, "cuCtxDestroy_v2") \
    F(tcuCtxPushCurrent_v2, CtxPushCurrent, "cuCtxPushCurrent_v2") \
    F(tcuCtxPopCurrent_v2, CtxPopCurrent, "cuCtxPopCurrent_v2") \
    F(tcuMemAllocPitch_v2, MemAllocPitch, "cuMemAllocPitch_v2") \
    F(tcuMemFree_v2, MemFree, "cuMemFree_v2") \
    F(tcuMemcpy2DAsync_v2, Memcpy2DAsync, "cuMemcpy2DAsync_v2") \
    F(tcuStreamSynchronize, StreamSynchronize, "cuStreamSynchronize") \
    F(tcuGraphicsGLRegisterImage, GraphicsGLRegisterImage, "cuGraphicsGLRegisterImage") \
    F(tcuGraphicsUnregisterResource, GraphicsUnregisterResource, "cuGraphicsUnregisterResource") \
    F(tcuGraphicsMapResources, GraphicsMapResources, "cuGraphicsMapResources") \
    F(tcuGraphicsUnmapResources, GraphicsUnmapResources, "cuGraphicsUnmapResources") \
    F(tcuGraphicsSubResourceGetMappedArray, GraphicsSubResourceGetMappedArray, "cuGraphicsSubResourceGetMappedArray")

#define DECLARE(type, name) static type p_##name;
EGL_FUNCTIONS(DECLARE)
GL_FUNCTIONS(DECLARE)
#define MEMBER(type, name, symbol) type *name;
static struct { CUDA_FUNCTIONS(MEMBER) } cu;
static NV_ENCODE_API_FUNCTION_LIST nv = {.version = NV_ENCODE_API_FUNCTION_LIST_VER};

static pthread_once_t loaded = PTHREAD_ONCE_INIT;
static char load_error[256];

static void load_driver(void) {
    void *egl = dlopen("libEGL.so.1", RTLD_NOW | RTLD_LOCAL);
    void *cuda = dlopen("libcuda.so.1", RTLD_NOW | RTLD_LOCAL);
    void *enc = dlopen("libnvidia-encode.so.1", RTLD_NOW | RTLD_LOCAL);
    if (!egl || !cuda || !enc) {
        snprintf(load_error, sizeof(load_error), "part of the Nvidia driver is missing: %s",
                 !egl ? "libEGL.so.1" : !cuda ? "libcuda.so.1" : "libnvidia-encode.so.1");
        return;
    }
    PFNEGLGETPROCADDRESSPROC get = (PFNEGLGETPROCADDRESSPROC)dlsym(egl, "eglGetProcAddress");
#define LOAD_EGL(type, name) \
    p_##name = (type)dlsym(egl, #name); \
    if (!p_##name && get) p_##name = (type)get(#name); \
    if (!p_##name) { snprintf(load_error, sizeof(load_error), "EGL lacks %s", #name); return; }
#define LOAD_GL(type, name) \
    p_##name = get ? (type)get(#name) : NULL; \
    if (!p_##name) { snprintf(load_error, sizeof(load_error), "OpenGL ES lacks %s", #name); return; }
#define LOAD_CUDA(type, name, symbol) \
    cu.name = (type *)dlsym(cuda, symbol); \
    if (!cu.name) { snprintf(load_error, sizeof(load_error), "CUDA lacks %s", symbol); return; }
    EGL_FUNCTIONS(LOAD_EGL)
    GL_FUNCTIONS(LOAD_GL)
    CUDA_FUNCTIONS(LOAD_CUDA)
    NVENCSTATUS (*version)(uint32_t *) = (NVENCSTATUS (*)(uint32_t *))dlsym(enc, "NvEncodeAPIGetMaxSupportedVersion");
    NVENCSTATUS (*instance)(NV_ENCODE_API_FUNCTION_LIST *) =
        (NVENCSTATUS (*)(NV_ENCODE_API_FUNCTION_LIST *))dlsym(enc, "NvEncodeAPICreateInstance");
    uint32_t max = 0;
    if (!version || !instance || version(&max) != NV_ENC_SUCCESS ||
        max < (NVENCAPI_MAJOR_VERSION << 4 | NVENCAPI_MINOR_VERSION)) {
        snprintf(load_error, sizeof(load_error), "the Nvidia driver is too old, 530 or newer is needed");
        return;
    }
    NVENCSTATUS st = instance(&nv);
    if (st != NV_ENC_SUCCESS) {
        snprintf(load_error, sizeof(load_error), "NVENC does not start: error %d", (int)st);
        return;
    }
    CUresult rc = cu.Init(0);
    if (rc != CUDA_SUCCESS) {
        snprintf(load_error, sizeof(load_error), "CUDA does not start: error %d", (int)rc);
    }
}

/* The display of one card. It is shared by everyone who asks and therefore never closed. */
static EGLDisplay open_display(const char *render_node, CUdevice *cuda_device, char *err, size_t err_len) {
    pthread_once(&loaded, load_driver);
    if (load_error[0]) {
        FAIL("%s", load_error);
    }
    EGLDeviceEXT devices[16];
    EGLint count = 0;
    p_eglQueryDevicesEXT(16, devices, &count);
    for (int i = 0; i < count; i++) {
        const char *ext = p_eglQueryDeviceStringEXT(devices[i], EGL_EXTENSIONS);
        if (!ext || !strstr(ext, "EGL_NV_device_cuda")) {
            continue;
        }
        const char *node = strstr(ext, "EGL_EXT_device_drm_render_node")
            ? p_eglQueryDeviceStringEXT(devices[i], EGL_DRM_RENDER_NODE_FILE_EXT) : NULL;
        if (render_node && node && strcmp(render_node, node) != 0) {
            continue;
        }
        EGLAttrib device = 0;
        if (!p_eglQueryDeviceAttribEXT(devices[i], EGL_CUDA_DEVICE_NV, &device)) {
            continue;
        }
        EGLDisplay dpy = p_eglGetPlatformDisplayEXT(EGL_PLATFORM_DEVICE_EXT, devices[i], NULL);
        if (dpy == EGL_NO_DISPLAY || !p_eglInitialize(dpy, NULL, NULL)) {
            FAIL("EGL does not start on %s: error %x", node ? node : "the card", p_eglGetError());
        }
        *cuda_device = (CUdevice)device;
        return dpy;
    }
    FAIL("no Nvidia card at %s", render_node ? render_node : "all");
fail:
    return EGL_NO_DISPLAY;
}

struct PaneNvencEncoder {
    int codec, base_qp;
    uint32_t width, height;
    EGLDisplay dpy;
    EGLContext gl;
    GLuint programs[2][2]; /* [external texture][chroma] */
    GLint source_size[2][2], target_size[2][2];
    GLuint planes[2], framebuffers[2]; /* luma, chroma */
    GLuint upload;
    uint32_t upload_width, upload_height;
    CUcontext cuda;
    CUgraphicsResource resources[2];
    CUdeviceptr nv12;
    size_t pitch;
    void *session;
    NV_ENC_REGISTERED_PTR registered;
    NV_ENC_OUTPUT_PTR output;
    uint32_t frame;
    uint8_t *packet;
    size_t packet_capacity;
};

static const char VERTEX[] =
    "#version 300 es\n"
    "void main() { gl_Position = vec4(vec2(gl_VertexID & 1, gl_VertexID >> 1) * 4.0 - 1.0, 0.0, 1.0); }\n";

/* BT.709, limited range, gamma left alone. Each new pixel is the mean of what it covers, so text stays
 * readable when the picture has to shrink. Chroma sits on the left column, as decoders assume. */
static const char FRAGMENT[] =
    "precision highp float;\n"
    "uniform SAMPLER picture; uniform vec2 source, target; out vec4 color;\n"
    "vec3 mean(vec2 center, vec2 size) {\n"
    "    ivec2 n = max(ivec2(ceil(size - 0.01)), ivec2(1)); vec3 sum = vec3(0.0);\n"
    "    for (int y = 0; y < n.y; y++) for (int x = 0; x < n.x; x++)\n"
    "        sum += texture(picture, (center + ((vec2(x, y) + 0.5) / vec2(n) - 0.5) * size) / source).rgb;\n"
    "    return sum / float(n.x * n.y);\n"
    "}\n"
    "const vec3 LUMA = vec3(0.2126, 0.7152, 0.0722);\n"
    "void main() {\n"
    "    vec2 scale = source / target;\n"
    "#ifdef CHROMA\n"
    "    vec2 at = vec2(gl_FragCoord.x * 2.0 - 0.5, gl_FragCoord.y * 2.0) * scale, side = vec2(0.5 * scale.x, 0.0);\n"
    "    vec3 c = (mean(at - side, scale * vec2(1.0, 2.0)) + mean(at + side, scale * vec2(1.0, 2.0))) * 0.5;\n"
    "    color = vec4((128.0 + 224.0 * (c.br - dot(c, LUMA)) / vec2(1.8556, 1.5748)) / 255.0, 0.0, 1.0);\n"
    "#else\n"
    "    color = vec4((16.0 + 219.0 * dot(mean(gl_FragCoord.xy * scale, scale), LUMA)) / 255.0, 0.0, 0.0, 1.0);\n"
    "#endif\n"
    "}\n";

static GLuint build_program(bool external, bool chroma, char *err, size_t err_len) {
    GLuint program = p_glCreateProgram();
    for (int i = 0; i < 2; i++) {
        const char *parts[] = {
            i ? "#version 300 es\n" : VERTEX,
            i && external ? "#extension GL_OES_EGL_image_external_essl3 : require\n#define SAMPLER samplerExternalOES\n"
                          : i ? "#define SAMPLER sampler2D\n" : "",
            i && chroma ? "#define CHROMA\n" : "",
            i ? FRAGMENT : "",
        };
        GLuint shader = p_glCreateShader(i ? GL_FRAGMENT_SHADER : GL_VERTEX_SHADER);
        p_glShaderSource(shader, 4, parts, NULL);
        p_glCompileShader(shader);
        GLint ok = 0;
        p_glGetShaderiv(shader, GL_COMPILE_STATUS, &ok);
        if (!ok) {
            char log[160] = "";
            p_glGetShaderInfoLog(shader, sizeof(log), NULL, log);
            p_glDeleteShader(shader);
            FAIL("color conversion: %s", log);
        }
        p_glAttachShader(program, shader);
        p_glDeleteShader(shader);
    }
    p_glLinkProgram(program);
    GLint ok = 0;
    p_glGetProgramiv(program, GL_LINK_STATUS, &ok);
    if (!ok) FAIL("color conversion does not link");
    return program;
fail:
    p_glDeleteProgram(program);
    return 0;
}

static void smooth(GLenum target) {
    p_glTexParameteri(target, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
    p_glTexParameteri(target, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
    p_glTexParameteri(target, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    p_glTexParameteri(target, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
}

/* Everything runs with both contexts current on the calling thread, and leaves none behind. */
static bool enter(PaneNvencEncoder *enc, char *err, size_t err_len) {
    p_eglBindAPI(EGL_OPENGL_ES_API);
    if (!p_eglMakeCurrent(enc->dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, enc->gl)) {
        FAIL("OpenGL ES context: error %x", p_eglGetError());
    }
    if (enc->cuda && cu.CtxPushCurrent(enc->cuda) != CUDA_SUCCESS) {
        p_eglMakeCurrent(enc->dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
        FAIL("CUDA context");
    }
    return true;
fail:
    return false;
}

static void leave(PaneNvencEncoder *enc) {
    CUcontext old;
    if (enc->cuda) cu.CtxPopCurrent(&old);
    p_eglMakeCurrent(enc->dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
}

uint32_t pane_nvenc_block(int codec) {
    return codec == PANE_VAAPI_CODEC_H264 ? 16 : 32;
}

static int open_session(PaneNvencEncoder *enc, uint32_t fps, char *err, size_t err_len) {
    bool h264 = enc->codec == PANE_VAAPI_CODEC_H264;
    GUID codec = h264 ? NV_ENC_CODEC_H264_GUID : NV_ENC_CODEC_HEVC_GUID;
#define NVENC(what, call) do { NVENCSTATUS st_ = nv.call; if (st_ != NV_ENC_SUCCESS) \
        FAIL("%s: NVENC error %d %s", what, (int)st_, enc->session ? nv.nvEncGetLastErrorString(enc->session) : ""); } while (0)
    NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS open = {
        .version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
        .deviceType = NV_ENC_DEVICE_TYPE_CUDA,
        .device = enc->cuda,
        .apiVersion = NVENCAPI_VERSION,
    };
    NVENC("open", nvEncOpenEncodeSessionEx(&open, &enc->session));

    int max_width = 0, max_height = 0;
    NV_ENC_CAPS_PARAM caps = {.version = NV_ENC_CAPS_PARAM_VER, .capsToQuery = NV_ENC_CAPS_WIDTH_MAX};
    NVENC(h264 ? "H.264" : "HEVC", nvEncGetEncodeCaps(enc->session, codec, &caps, &max_width));
    caps.capsToQuery = NV_ENC_CAPS_HEIGHT_MAX;
    NVENC("limits", nvEncGetEncodeCaps(enc->session, codec, &caps, &max_height));
    if (enc->width > (uint32_t)max_width || enc->height > (uint32_t)max_height) {
        FAIL("this card encodes at most %dx%d", max_width, max_height);
    }

    GUID preset = NV_ENC_PRESET_P4_GUID;
    NV_ENC_PRESET_CONFIG defaults = {.version = NV_ENC_PRESET_CONFIG_VER, .presetCfg = {.version = NV_ENC_CONFIG_VER}};
    NVENC("preset", nvEncGetEncodePresetConfigEx(enc->session, codec, preset, NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY, &defaults));
    NV_ENC_CONFIG cfg = defaults.presetCfg;
    cfg.gopLength = NVENC_INFINITE_GOPLENGTH;
    cfg.frameIntervalP = 1;
    cfg.rcParams = (NV_ENC_RC_PARAMS){
        .version = NV_ENC_RC_PARAMS_VER,
        .rateControlMode = NV_ENC_PARAMS_RC_CONSTQP,
        .constQP = {enc->base_qp, enc->base_qp, enc->base_qp},
        .qpMapMode = NV_ENC_QP_MAP_DELTA,
        .zeroReorderDelay = 1,
    };
    /* Desktops are sRGB. Labelled as BT.709, phones would convert them and wash out dark colors. */
    NV_ENC_CONFIG_H264_VUI_PARAMETERS vui = {
        .videoSignalTypePresentFlag = 1,
        .videoFormat = NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED,
        .colourDescriptionPresentFlag = 1,
        .colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES_BT709,
        .transferCharacteristics = NV_ENC_VUI_TRANSFER_CHARACTERISTIC_SRGB,
        .colourMatrix = NV_ENC_VUI_MATRIX_COEFFS_BT709,
        .bitstreamRestrictionFlag = 1,
    };
    if (h264) {
        cfg.profileGUID = NV_ENC_H264_PROFILE_HIGH_GUID;
        cfg.encodeCodecConfig.h264Config.idrPeriod = NVENC_INFINITE_GOPLENGTH;
        cfg.encodeCodecConfig.h264Config.maxNumRefFrames = 1;
        cfg.encodeCodecConfig.h264Config.h264VUIParameters = vui;
    } else {
        cfg.profileGUID = NV_ENC_HEVC_PROFILE_MAIN_GUID;
        cfg.encodeCodecConfig.hevcConfig.idrPeriod = NVENC_INFINITE_GOPLENGTH;
        cfg.encodeCodecConfig.hevcConfig.maxCUSize = NV_ENC_HEVC_CUSIZE_32x32;
        cfg.encodeCodecConfig.hevcConfig.maxNumRefFramesInDPB = 1;
        cfg.encodeCodecConfig.hevcConfig.hevcVUIParameters = vui;
    }
    NV_ENC_INITIALIZE_PARAMS init = {
        .version = NV_ENC_INITIALIZE_PARAMS_VER,
        .encodeGUID = codec,
        .presetGUID = preset,
        .tuningInfo = NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
        .encodeWidth = enc->width,
        .encodeHeight = enc->height,
        .darWidth = enc->width,
        .darHeight = enc->height,
        .frameRateNum = fps,
        .frameRateDen = 1,
        .enablePTD = 1,
        .encodeConfig = &cfg,
    };
    NVENC("start", nvEncInitializeEncoder(enc->session, &init));

    NV_ENC_REGISTER_RESOURCE reg = {
        .version = NV_ENC_REGISTER_RESOURCE_VER,
        .resourceType = NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR,
        .width = enc->width,
        .height = enc->height,
        .pitch = (uint32_t)enc->pitch,
        .resourceToRegister = (void *)enc->nv12,
        .bufferFormat = NV_ENC_BUFFER_FORMAT_NV12,
        .bufferUsage = NV_ENC_INPUT_IMAGE,
    };
    NVENC("input", nvEncRegisterResource(enc->session, &reg));
    enc->registered = reg.registeredResource;
    NV_ENC_CREATE_BITSTREAM_BUFFER out = {.version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER};
    NVENC("output", nvEncCreateBitstreamBuffer(enc->session, &out));
    enc->output = out.bitstreamBuffer;
    return 0;
fail:
    return -1;
}

PaneNvencEncoder *pane_nvenc_create(const char *render_node, int codec, uint32_t width, uint32_t height,
                                    int base_qp, uint32_t fps, char *err, size_t err_len) {
    CUdevice device = 0;
    EGLDisplay dpy = open_display(render_node, &device, err, err_len);
    if (dpy == EGL_NO_DISPLAY) return NULL;
    PaneNvencEncoder *enc = calloc(1, sizeof(*enc));
    if (!enc) return NULL;
    enc->dpy = dpy;
    enc->codec = codec;
    enc->base_qp = base_qp;
    enc->width = width;
    enc->height = height;
    p_eglBindAPI(EGL_OPENGL_ES_API);
    const EGLint version[] = {EGL_CONTEXT_MAJOR_VERSION, 3, EGL_NONE};
    enc->gl = p_eglCreateContext(dpy, EGL_NO_CONFIG_KHR, EGL_NO_CONTEXT, version);
    if (enc->gl == EGL_NO_CONTEXT) {
        snprintf(err, err_len, "OpenGL ES 3: error %x", p_eglGetError());
        free(enc);
        return NULL;
    }
    if (!enter(enc, err, err_len)) {
        p_eglDestroyContext(dpy, enc->gl);
        free(enc);
        return NULL;
    }
    /* Leaves the new context current, as `enter` would. */
    CUDA(CtxCreate(&enc->cuda, 0, device));

    for (int e = 0; e < 2; e++) {
        for (int c = 0; c < 2; c++) {
            GLuint program = enc->programs[e][c] = build_program(e, c, err, err_len);
            if (!program) goto fail;
            enc->source_size[e][c] = p_glGetUniformLocation(program, "source");
            enc->target_size[e][c] = p_glGetUniformLocation(program, "target");
        }
    }
    GLuint vertices;
    p_glGenVertexArrays(1, &vertices);
    p_glBindVertexArray(vertices);
    p_glGenTextures(2, enc->planes);
    p_glGenFramebuffers(2, enc->framebuffers);
    for (int i = 0; i < 2; i++) {
        p_glBindTexture(GL_TEXTURE_2D, enc->planes[i]);
        p_glTexStorage2D(GL_TEXTURE_2D, 1, i ? GL_RG8 : GL_R8, (GLsizei)width >> i, (GLsizei)height >> i);
        smooth(GL_TEXTURE_2D);
        p_glBindFramebuffer(GL_FRAMEBUFFER, enc->framebuffers[i]);
        p_glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, enc->planes[i], 0);
        if (p_glCheckFramebufferStatus(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE) FAIL("cannot draw to the encoder's picture");
        CUDA(GraphicsGLRegisterImage(&enc->resources[i], enc->planes[i], GL_TEXTURE_2D, CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY));
    }
    CUDA(MemAllocPitch(&enc->nv12, &enc->pitch, width, (size_t)height * 3 / 2, 16));
    if (open_session(enc, fps, err, err_len) != 0) goto fail;
    leave(enc);
    return enc;
fail:
    leave(enc);
    pane_nvenc_destroy(enc);
    return NULL;
}

void pane_nvenc_destroy(PaneNvencEncoder *enc) {
    if (!enc) return;
    char err[64];
    if (enter(enc, err, sizeof(err))) {
        if (enc->session) {
            if (enc->output) nv.nvEncDestroyBitstreamBuffer(enc->session, enc->output);
            if (enc->registered) nv.nvEncUnregisterResource(enc->session, enc->registered);
            nv.nvEncDestroyEncoder(enc->session);
        }
        for (int i = 0; i < 2; i++) {
            if (enc->resources[i]) cu.GraphicsUnregisterResource(enc->resources[i]);
        }
        if (enc->nv12) cu.MemFree(enc->nv12);
        leave(enc);
    }
    if (enc->cuda) cu.CtxDestroy(enc->cuda);
    /* Takes its textures, programs and framebuffers along. */
    p_eglDestroyContext(enc->dpy, enc->gl);
    free(enc->packet);
    free(enc);
}

/* Draws the bound texture into both planes and copies them to where NVENC reads. */
static int convert(PaneNvencEncoder *enc, bool external, uint32_t width, uint32_t height, char *err, size_t err_len) {
    bool mapped = false;
    for (int i = 0; i < 2; i++) {
        p_glBindFramebuffer(GL_FRAMEBUFFER, enc->framebuffers[i]);
        p_glViewport(0, 0, (GLsizei)enc->width >> i, (GLsizei)enc->height >> i);
        p_glUseProgram(enc->programs[external][i]);
        p_glUniform2f(enc->source_size[external][i], (float)width, (float)height);
        p_glUniform2f(enc->target_size[external][i], (float)enc->width, (float)enc->height);
        p_glDrawArrays(GL_TRIANGLES, 0, 3);
    }
    GLenum error = p_glGetError();
    if (error != GL_NO_ERROR) FAIL("color conversion: OpenGL error %x", error);
    /* Mapping waits for the drawing above. */
    CUDA(GraphicsMapResources(2, enc->resources, NULL));
    mapped = true;
    for (int i = 0; i < 2; i++) {
        CUarray array;
        CUDA(GraphicsSubResourceGetMappedArray(&array, enc->resources[i], 0, 0));
        CUDA_MEMCPY2D copy = {
            .srcMemoryType = CU_MEMORYTYPE_ARRAY,
            .srcArray = array,
            .dstMemoryType = CU_MEMORYTYPE_DEVICE,
            .dstDevice = enc->nv12 + (i ? enc->pitch * enc->height : 0),
            .dstPitch = enc->pitch,
            .WidthInBytes = enc->width,
            .Height = enc->height >> i,
        };
        CUDA(Memcpy2DAsync(&copy, NULL));
    }
    mapped = false;
    CUDA(GraphicsUnmapResources(2, enc->resources, NULL));
    /* NVENC does not wait for CUDA by itself. */
    CUDA(StreamSynchronize(NULL));
    return 0;
fail:
    if (mapped) cu.GraphicsUnmapResources(2, enc->resources, NULL);
    return -1;
}

int pane_nvenc_load_dmabuf(PaneNvencEncoder *enc, const PaneVaapiDmaBufInput *in, char *err, size_t err_len) {
    EGLImageKHR image = EGL_NO_IMAGE_KHR;
    GLuint texture = 0;
    int result = -1;
    if (!enter(enc, err, err_len)) return -1;
    uint32_t fourcc = in->format == PANE_VAAPI_FMT_BGRX   ? FOURCC('X', 'R', '2', '4')
                      : in->format == PANE_VAAPI_FMT_BGRA ? FOURCC('A', 'R', '2', '4')
                      : in->format == PANE_VAAPI_FMT_RGBX ? FOURCC('X', 'B', '2', '4')
                      : in->format == PANE_VAAPI_FMT_RGBA ? FOURCC('A', 'B', '2', '4')
                                                          : 0;
    if (!fourcc || in->num_planes < 1) FAIL("unexpected pixel format %u", in->format);
    static const EGLint NAMES[4][5] = {
#define PLANE(n) {EGL_DMA_BUF_PLANE##n##_FD_EXT, EGL_DMA_BUF_PLANE##n##_OFFSET_EXT, EGL_DMA_BUF_PLANE##n##_PITCH_EXT, \
                  EGL_DMA_BUF_PLANE##n##_MODIFIER_LO_EXT, EGL_DMA_BUF_PLANE##n##_MODIFIER_HI_EXT}
        PLANE(0), PLANE(1), PLANE(2), PLANE(3)};
    EGLint attributes[64];
    int n = 0;
#define ADD(name, value) (attributes[n++] = (EGLint)(name), attributes[n++] = (EGLint)(value))
    ADD(EGL_WIDTH, in->width);
    ADD(EGL_HEIGHT, in->height);
    ADD(EGL_LINUX_DRM_FOURCC_EXT, fourcc);
    for (uint32_t i = 0; i < in->num_planes && i < 4; i++) {
        ADD(NAMES[i][0], in->fds[i]);
        ADD(NAMES[i][1], in->offsets[i]);
        ADD(NAMES[i][2], in->pitches[i]);
        if (in->drm_modifier != MODIFIER_INVALID) {
            ADD(NAMES[i][3], in->drm_modifier & 0xffffffff);
            ADD(NAMES[i][4], in->drm_modifier >> 32);
        }
    }
    attributes[n] = EGL_NONE;
    image = p_eglCreateImageKHR(enc->dpy, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, NULL, attributes);
    if (image == EGL_NO_IMAGE_KHR) {
        FAIL("the card cannot read the screen's buffer (layout %llx): error %x",
             (unsigned long long)in->drm_modifier, p_eglGetError());
    }
    p_glGenTextures(1, &texture);
    p_glBindTexture(GL_TEXTURE_EXTERNAL_OES, texture);
    smooth(GL_TEXTURE_EXTERNAL_OES);
    p_glEGLImageTargetTexture2DOES(GL_TEXTURE_EXTERNAL_OES, image);
    result = convert(enc, true, in->width, in->height, err, err_len);
fail:
    if (texture) p_glDeleteTextures(1, &texture);
    if (image != EGL_NO_IMAGE_KHR) p_eglDestroyImageKHR(enc->dpy, image);
    leave(enc);
    return result;
}

int pane_nvenc_load_cpu(PaneNvencEncoder *enc, const uint8_t *pixels, uint32_t stride, uint32_t width,
                        uint32_t height, bool rgba, char *err, size_t err_len) {
    if (!enter(enc, err, err_len)) return -1;
    if (enc->upload_width != width || enc->upload_height != height) {
        if (enc->upload) p_glDeleteTextures(1, &enc->upload);
        p_glGenTextures(1, &enc->upload);
        p_glBindTexture(GL_TEXTURE_2D, enc->upload);
        p_glTexStorage2D(GL_TEXTURE_2D, 1, GL_RGBA8, (GLsizei)width, (GLsizei)height);
        smooth(GL_TEXTURE_2D);
        enc->upload_width = width;
        enc->upload_height = height;
    }
    p_glBindTexture(GL_TEXTURE_2D, enc->upload);
    p_glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_SWIZZLE_R, rgba ? GL_RED : GL_BLUE);
    p_glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_SWIZZLE_B, rgba ? GL_BLUE : GL_RED);
    p_glPixelStorei(GL_UNPACK_ROW_LENGTH, (GLint)(stride / 4));
    p_glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, (GLsizei)width, (GLsizei)height, GL_RGBA, GL_UNSIGNED_BYTE, pixels);
    int result = convert(enc, false, width, height, err, err_len);
    leave(enc);
    return result;
}

int pane_nvenc_encode(PaneNvencEncoder *enc, bool force_keyframe, int64_t pts, int8_t *qp_delta, uint32_t count,
                      const uint8_t **data, size_t *size, bool *is_keyframe, char *err, size_t err_len) {
    NV_ENC_MAP_INPUT_RESOURCE map = {.version = NV_ENC_MAP_INPUT_RESOURCE_VER, .registeredResource = enc->registered};
    NV_ENC_LOCK_BITSTREAM lock = {.version = NV_ENC_LOCK_BITSTREAM_VER, .outputBitstream = enc->output};
    bool locked = false;
    int result = -1;
    if (cu.CtxPushCurrent(enc->cuda) != CUDA_SUCCESS) {
        snprintf(err, err_len, "CUDA context");
        return -1;
    }
    NVENC("map", nvEncMapInputResource(enc->session, &map));
    NV_ENC_PIC_PARAMS pic = {
        .version = NV_ENC_PIC_PARAMS_VER,
        .inputWidth = enc->width,
        .inputHeight = enc->height,
        .inputPitch = (uint32_t)enc->pitch,
        .encodePicFlags = force_keyframe ? NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS : 0,
        .frameIdx = enc->frame++,
        .inputTimeStamp = (uint64_t)pts,
        .inputBuffer = map.mappedResource,
        .outputBitstream = enc->output,
        .bufferFmt = map.mappedBufferFmt,
        .pictureStruct = NV_ENC_PIC_STRUCT_FRAME,
        .qpDeltaMap = qp_delta,
        .qpDeltaMapSize = count,
    };
    NVENC("encode", nvEncEncodePicture(enc->session, &pic));
    NVENC("read", nvEncLockBitstream(enc->session, &lock));
    locked = true;
    if (lock.bitstreamSizeInBytes > enc->packet_capacity) {
        uint8_t *bigger = realloc(enc->packet, lock.bitstreamSizeInBytes);
        if (!bigger) FAIL("out of memory");
        enc->packet = bigger;
        enc->packet_capacity = lock.bitstreamSizeInBytes;
    }
    if (lock.bitstreamSizeInBytes) memcpy(enc->packet, lock.bitstreamBufferPtr, lock.bitstreamSizeInBytes);
    *data = enc->packet;
    *size = lock.bitstreamSizeInBytes;
    *is_keyframe = lock.pictureType == NV_ENC_PIC_TYPE_IDR;
    result = 0;
fail:
    if (locked) nv.nvEncUnlockBitstream(enc->session, enc->output);
    if (map.mappedResource) nv.nvEncUnmapInputResource(enc->session, map.mappedResource);
    CUcontext old;
    cu.CtxPopCurrent(&old);
    return result;
}

int pane_nvenc_modifiers(const char *render_node, uint64_t *out, int max, char *err, size_t err_len) {
    CUdevice device;
    EGLint count = 0;
    EGLDisplay dpy = open_display(render_node, &device, err, err_len);
    if (dpy == EGL_NO_DISPLAY) return -1;
    if (!p_eglQueryDmaBufModifiersEXT(dpy, (EGLint)FOURCC('X', 'R', '2', '4'), max, (EGLuint64KHR *)out, NULL, &count)) {
        snprintf(err, err_len, "buffer layouts: error %x", p_eglGetError());
        return -1;
    }
    return count;
}
