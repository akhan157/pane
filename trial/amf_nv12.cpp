// Encoder for trial.py on AMD's own runtime:
//   amf_nv12 MODE FRAMES WIDTH HEIGHT PLAN OUT.hevc OUT.csv
// MODE flat: one QP per frame, the finest asked for.
// MODE raw, to calibrate the importance map: `qp` is the frame QP and `background_qp` the importance (0-10) of the region; 5 elsewhere.
// g++ -O2 -I AMF/amf amf_nv12.cpp -o amf_nv12 -ldl
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <dlfcn.h>
#include <string>
#include <thread>
#include <vector>
#include "public/include/components/VideoEncoderHEVC.h"
#include "public/include/core/Context.h"
#include "public/include/core/Factory.h"

#define CHECK(call) do { AMF_RESULT r_ = (call); if (r_ != AMF_OK) { \
    fprintf(stderr, "%s: AMF error %d\n", #call, int(r_)); return 1; } } while (0)

int main(int argc, char **argv) {
    if (argc != 8) return 2;
    std::string mode = argv[1];
    int w = atoi(argv[3]), h = atoi(argv[4]);
    FILE *in = fopen(argv[2], "rb"), *plan = fopen(argv[5], "r"), *out = fopen(argv[6], "wb"), *csv = fopen(argv[7], "w");
    void *lib = dlopen(AMF_DLL_NAMEA, RTLD_NOW);
    if (!in || !plan || !out || !csv || !lib) { fprintf(stderr, "open: %s\n", dlerror()); return 1; }
    auto init = (AMFInit_Fn)dlsym(lib, AMF_INIT_FUNCTION_NAME);
    amf::AMFFactory *factory = nullptr;
    CHECK(init(AMF_FULL_VERSION, &factory));
    amf::AMFContextPtr ctx;
    CHECK(factory->CreateContext(&ctx));
    CHECK(amf::AMFContext1Ptr(ctx)->InitVulkan(nullptr));
    amf::AMFComponentPtr enc;
    CHECK(factory->CreateComponent(ctx, AMFVideoEncoder_HEVC, &enc));
    CHECK(enc->SetProperty(AMF_VIDEO_ENCODER_HEVC_USAGE, AMF_VIDEO_ENCODER_HEVC_USAGE_ULTRA_LOW_LATENCY));
    CHECK(enc->SetProperty(AMF_VIDEO_ENCODER_HEVC_FRAMESIZE, AMFConstructSize(w, h)));
    CHECK(enc->SetProperty(AMF_VIDEO_ENCODER_HEVC_FRAMERATE, AMFConstructRate(60, 1)));
    CHECK(enc->SetProperty(AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD, AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD_CONSTANT_QP));
    CHECK(enc->SetProperty(AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET, AMF_VIDEO_ENCODER_HEVC_QUALITY_PRESET_QUALITY));
    CHECK(enc->SetProperty(AMF_VIDEO_ENCODER_HEVC_GOP_SIZE, 0));
    CHECK(enc->SetProperty(AMF_VIDEO_ENCODER_HEVC_NUM_GOPS_PER_IDR, 0));
    enc->SetProperty(AMF_VIDEO_ENCODER_HEVC_ENABLE_VBAQ, false);
    enc->SetProperty(AMF_VIDEO_ENCODER_HEVC_HIGH_MOTION_QUALITY_BOOST_ENABLE, false);
    CHECK(enc->Init(amf::AMF_SURFACE_NV12, w, h));

    std::vector<uint8_t> pic(size_t(w) * h * 3 / 2);
    int n, key, qp, bg, x, y, rw, rh;
    while (fscanf(plan, "%d %d %d %d %d %d %d %d", &n, &key, &qp, &bg, &x, &y, &rw, &rh) == 8) {
        if (fseek(in, long(n * pic.size()), SEEK_SET) || fread(pic.data(), 1, pic.size(), in) != pic.size()) return 1;
        amf::AMFSurfacePtr frame;
        CHECK(ctx->AllocSurface(amf::AMF_MEMORY_HOST, amf::AMF_SURFACE_NV12, w, h, &frame));
        for (int p = 0, at = 0; p < 2; p++) {
            amf::AMFPlane *plane = frame->GetPlaneAt(p);
            for (int r = 0; r < (p ? h / 2 : h); r++, at += w)
                memcpy((uint8_t *)plane->GetNative() + r * plane->GetHPitch(), &pic[at], w);
        }
        CHECK(enc->SetProperty(AMF_VIDEO_ENCODER_HEVC_QP_I, qp));
        CHECK(enc->SetProperty(AMF_VIDEO_ENCODER_HEVC_QP_P, qp));
        if (key) {
            CHECK(frame->SetProperty(AMF_VIDEO_ENCODER_HEVC_FORCE_PICTURE_TYPE, AMF_VIDEO_ENCODER_HEVC_PICTURE_TYPE_IDR));
            CHECK(frame->SetProperty(AMF_VIDEO_ENCODER_HEVC_INSERT_HEADER, true));
        }
        if (rw && mode == "raw") {
            amf::AMFSurfacePtr map;
            CHECK(ctx->AllocSurface(amf::AMF_MEMORY_HOST, amf::AMF_SURFACE_GRAY32, (w + 63) / 64, (h + 63) / 64, &map));
            amf::AMFPlane *plane = map->GetPlaneAt(0);
            for (int r = 0; r < (h + 63) / 64; r++)
                for (int c = 0; c < (w + 63) / 64; c++) {
                    bool inside = c >= x / 64 && c * 64 < x + rw && r >= y / 64 && r * 64 < y + rh;
                    uint32_t v = inside ? bg : 5;
                    memcpy((uint8_t *)plane->GetNative() + r * plane->GetHPitch() + c * 4, &v, 4);
                }
            CHECK(frame->SetProperty(AMF_VIDEO_ENCODER_HEVC_ROI_DATA, amf::AMFVariant(map)));
        }
        CHECK(frame->Convert(amf::AMF_MEMORY_VULKAN));
        auto start = std::chrono::steady_clock::now();
        CHECK(enc->SubmitInput(frame));
        amf::AMFDataPtr data;
        AMF_RESULT res;
        while ((res = enc->QueryOutput(&data)) == AMF_REPEAT || (res == AMF_OK && !data)) {
            std::this_thread::sleep_for(std::chrono::microseconds(100));
            if (std::chrono::steady_clock::now() - start > std::chrono::seconds(2)) { fprintf(stderr, "no output\n"); return 1; }
        }
        CHECK(res);
        double ms = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - start).count();
        amf::AMFBufferPtr buf(data);
        fwrite(buf->GetNative(), 1, buf->GetSize(), out);
        fprintf(csv, "%zu,%.2f\n", size_t(buf->GetSize()), ms);
    }
    fclose(out); fclose(csv);
    enc->Terminate(); ctx->Terminate();
    return 0;
}
