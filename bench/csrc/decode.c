#include <libavcodec/avcodec.h>
#include <string.h>

struct dec { AVCodecContext *ctx; AVFrame *frame; AVPacket *pkt; };

struct dec *dec_open(int hevc) {
    struct dec *d = calloc(1, sizeof *d);
    const AVCodec *c = avcodec_find_decoder(hevc ? AV_CODEC_ID_HEVC : AV_CODEC_ID_H264);
    d->ctx = avcodec_alloc_context3(c);
    d->ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
    d->ctx->flags2 |= AV_CODEC_FLAG2_FAST;
    d->ctx->thread_type = FF_THREAD_SLICE;
    d->ctx->thread_count = 4;
    avcodec_open2(d->ctx, c, NULL);
    d->frame = av_frame_alloc();
    d->pkt = av_packet_alloc();
    return d;
}

/* Returns 1 with the luma plane, 0 if no picture came out, negative on error. */
int dec_push(struct dec *d, uint8_t *data, int len, uint8_t **y, int *stride, int *w, int *h) {
    av_new_packet(d->pkt, len);
    memcpy(d->pkt->data, data, len);
    int r = avcodec_send_packet(d->ctx, d->pkt);
    av_packet_unref(d->pkt);
    if (r < 0) return r;
    r = avcodec_receive_frame(d->ctx, d->frame);
    if (r == AVERROR(EAGAIN)) return 0;
    if (r < 0) return r;
    *y = d->frame->data[0]; *stride = d->frame->linesize[0];
    *w = d->frame->width; *h = d->frame->height;
    return 1;
}
