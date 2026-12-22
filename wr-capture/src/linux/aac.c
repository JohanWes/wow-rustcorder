// SPDX-License-Identifier: GPL-3.0-or-later

#include "shim.h"

#include <libavcodec/avcodec.h>
#include <libavutil/channel_layout.h>
#include <libavutil/opt.h>

struct wrc_aac {
    AVCodecContext *context;
    AVFrame *frame;
    AVPacket *packet;
};

struct wrc_aac *wrc_aac_open(uint32_t rate, uint32_t bitrate) {
    const AVCodec *codec = avcodec_find_encoder(AV_CODEC_ID_AAC);
    AVCodecContext *context = codec ? avcodec_alloc_context3(codec) : NULL;
    if (!context)
        return NULL;
    context->sample_rate = rate;
    context->bit_rate = bitrate;
    context->sample_fmt = AV_SAMPLE_FMT_FLTP;
    context->time_base = (AVRational){1, rate};
    context->ch_layout = (AVChannelLayout)AV_CHANNEL_LAYOUT_STEREO;
    // Raw frames; the MP4 track describes them.
    context->flags |= AV_CODEC_FLAG_GLOBAL_HEADER;
    // Two thirds less CPU than the default coder, and as good at this bitrate.
    av_opt_set(context->priv_data, "aac_coder", "fast", 0);
    if (avcodec_open2(context, codec, NULL) < 0) {
        avcodec_free_context(&context);
        return NULL;
    }
    struct wrc_aac *self = calloc(1, sizeof(*self));
    self->context = context;
    self->packet = av_packet_alloc();
    self->frame = av_frame_alloc();
    self->frame->format = context->sample_fmt;
    self->frame->nb_samples = context->frame_size;
    self->frame->sample_rate = rate;
    av_channel_layout_copy(&self->frame->ch_layout, &context->ch_layout);
    av_frame_get_buffer(self->frame, 0);
    return self;
}

bool wrc_aac_encode(struct wrc_aac *self, const float *samples, int64_t pts) {
    if (av_frame_make_writable(self->frame) < 0)
        return false;
    float *left = (float *)self->frame->data[0];
    float *right = (float *)self->frame->data[1];
    for (int i = 0; i < self->frame->nb_samples; i++) {
        left[i] = samples[2 * i];
        right[i] = samples[2 * i + 1];
    }
    self->frame->pts = pts;
    return avcodec_send_frame(self->context, self->frame) >= 0;
}

bool wrc_aac_packet(struct wrc_aac *self, struct wrc_packet *out) {
    av_packet_unref(self->packet);
    if (avcodec_receive_packet(self->context, self->packet) < 0)
        return false;
    *out = (struct wrc_packet){self->packet->data, self->packet->size, self->packet->pts, true};
    return true;
}
