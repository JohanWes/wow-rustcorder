// SPDX-License-Identifier: GPL-3.0-or-later

// The compositor's screen-cast stream. PipeWire runs on its own thread and
// only ever keeps the newest frame; the video thread borrows it. A buffer goes
// back to the compositor once a newer one took its place, so nothing the
// encoder still reads is drawn over.

#include "shim.h"

#include <drm_fourcc.h>
#include <fcntl.h>
#include <inttypes.h>
#include <pipewire/pipewire.h>
#include <spa/buffer/meta.h>
#include <spa/param/video/format-utils.h>
#include <spa/pod/dynamic.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

struct wrc_capture {
    struct pw_thread_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct spa_hook core_listener;
    struct pw_stream *stream;
    struct spa_hook stream_listener;
    struct spa_video_info_raw format;
    bool has_modifier;
    bool ended;
    // The newest frame nobody took yet, and the one the video thread uses.
    struct pw_buffer *newest;
    struct pw_buffer *taken;
    struct wrc_frame newest_frame;
    // The taken frame's planes, kept open even if PipeWire drops the buffer.
    int taken_fds[WRC_MAX_PLANES];
};

static const struct {
    uint32_t spa, fourcc;
} FORMATS[] = {
    {SPA_VIDEO_FORMAT_BGRx, DRM_FORMAT_XRGB8888},
    {SPA_VIDEO_FORMAT_RGBx, DRM_FORMAT_XBGR8888},
    {SPA_VIDEO_FORMAT_BGRA, DRM_FORMAT_ARGB8888},
    {SPA_VIDEO_FORMAT_RGBA, DRM_FORMAT_ABGR8888},
};

static bool has_picture(const struct spa_buffer *buffer) {
    const struct spa_meta_header *header =
        spa_buffer_find_meta_data(buffer, SPA_META_Header, sizeof(*header));
    if (header && (header->flags & SPA_META_HEADER_FLAG_CORRUPTED))
        return false;
    return buffer->n_datas > 0 && buffer->datas[0].type == SPA_DATA_DmaBuf &&
           buffer->datas[0].chunk->size != 0 &&
           !(buffer->datas[0].chunk->flags & SPA_CHUNK_FLAG_CORRUPTED);
}

static struct wrc_frame describe(const struct wrc_capture *self, const struct spa_buffer *buffer) {
    struct wrc_frame frame = {
        .planes = SPA_MIN(buffer->n_datas, (uint32_t)WRC_MAX_PLANES),
        .modifier = self->format.modifier,
        .has_modifier = self->has_modifier,
        .width = self->format.size.width,
        .height = self->format.size.height,
        .crop_width = self->format.size.width,
        .crop_height = self->format.size.height,
    };
    for (size_t i = 0; i < SPA_N_ELEMENTS(FORMATS); i++)
        if (FORMATS[i].spa == self->format.format)
            frame.fourcc = FORMATS[i].fourcc;
    for (uint32_t i = 0; i < frame.planes; i++) {
        frame.fds[i] = buffer->datas[i].fd;
        frame.offsets[i] = buffer->datas[i].chunk->offset;
        frame.strides[i] = buffer->datas[i].chunk->stride;
    }
    const struct spa_meta_region *crop =
        spa_buffer_find_meta_data(buffer, SPA_META_VideoCrop, sizeof(*crop));
    if (crop && spa_meta_region_is_valid(crop)) {
        frame.crop_x = crop->region.position.x;
        frame.crop_y = crop->region.position.y;
        frame.crop_width = crop->region.size.width;
        frame.crop_height = crop->region.size.height;
    }
    return frame;
}

static void on_process(void *data) {
    struct wrc_capture *self = data;
    struct pw_buffer *buffer;
    while ((buffer = pw_stream_dequeue_buffer(self->stream))) {
        // Cursor-only updates carry no picture.
        if (!has_picture(buffer->buffer)) {
            pw_stream_queue_buffer(self->stream, buffer);
            continue;
        }
        if (self->newest)
            pw_stream_queue_buffer(self->stream, self->newest);
        self->newest = buffer;
        self->newest_frame = describe(self, buffer->buffer);
    }
}

static void on_remove_buffer(void *data, struct pw_buffer *buffer) {
    struct wrc_capture *self = data;
    if (self->newest == buffer)
        self->newest = NULL;
    if (self->taken == buffer)
        self->taken = NULL;
}

static void on_param_changed(void *data, uint32_t id, const struct spa_pod *param) {
    struct wrc_capture *self = data;
    uint32_t type, subtype;
    if (!param || id != SPA_PARAM_Format || spa_format_parse(param, &type, &subtype) < 0 ||
        type != SPA_MEDIA_TYPE_video || subtype != SPA_MEDIA_SUBTYPE_raw ||
        spa_format_video_raw_parse(param, &self->format) < 0)
        return;
    self->has_modifier = spa_pod_find_prop(param, NULL, SPA_FORMAT_VIDEO_modifier) != NULL;
    fprintf(stderr, "the screen share delivers %ux%u, modifier %#" PRIx64 "\n",
            self->format.size.width, self->format.size.height, self->format.modifier);

    uint8_t bytes[1024];
    struct spa_pod_builder builder = SPA_POD_BUILDER_INIT(bytes, sizeof(bytes));
    const struct spa_pod *params[] = {
        spa_pod_builder_add_object(
            &builder, SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers, SPA_PARAM_BUFFERS_buffers,
            SPA_POD_CHOICE_RANGE_Int(5, 3, 16), SPA_PARAM_BUFFERS_dataType,
            SPA_POD_CHOICE_FLAGS_Int(1 << SPA_DATA_DmaBuf)),
        spa_pod_builder_add_object(&builder, SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
                                   SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Header),
                                   SPA_PARAM_META_size,
                                   SPA_POD_Int(sizeof(struct spa_meta_header))),
        spa_pod_builder_add_object(&builder, SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
                                   SPA_PARAM_META_type, SPA_POD_Id(SPA_META_VideoCrop),
                                   SPA_PARAM_META_size,
                                   SPA_POD_Int(sizeof(struct spa_meta_region))),
    };
    pw_stream_update_params(self->stream, params, SPA_N_ELEMENTS(params));
}

static void on_state_changed(void *data, enum pw_stream_state old, enum pw_stream_state state,
                             const char *error) {
    struct wrc_capture *self = data;
    // The stream only disconnects when sharing was stopped or the source is gone.
    if (state == PW_STREAM_STATE_ERROR ||
        (state == PW_STREAM_STATE_UNCONNECTED && old != PW_STREAM_STATE_UNCONNECTED)) {
        fprintf(stderr, "the screen share ended: %s\n", error ? error : "stopped");
        self->ended = true;
    }
}

static void on_core_error(void *data, uint32_t id, int seq, int res, const char *message) {
    (void)seq;
    struct wrc_capture *self = data;
    fprintf(stderr, "PipeWire error on %u: %s (%d)\n", id, message, res);
    if (id == PW_ID_CORE)
        self->ended = true;
}

static const struct pw_stream_events STREAM_EVENTS = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_state_changed,
    .param_changed = on_param_changed,
    .remove_buffer = on_remove_buffer,
    .process = on_process,
};

static const struct pw_core_events CORE_EVENTS = {
    PW_VERSION_CORE_EVENTS,
    .error = on_core_error,
};

// Offer one format; without modifiers it is the fallback for compositors and
// GPUs (AMD before Vega) that do not have them.
static const struct spa_pod *offer(struct spa_pod_builder *builder, uint32_t spa_format,
                                   const struct wrc_format *modifiers, uint32_t max_fps) {
    struct spa_pod_frame object, choice;
    spa_pod_builder_push_object(builder, &object, SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat);
    spa_pod_builder_add(builder, SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
                        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
                        SPA_FORMAT_VIDEO_format, SPA_POD_Id(spa_format), 0);
    if (modifiers) {
        spa_pod_builder_prop(builder, SPA_FORMAT_VIDEO_modifier,
                             SPA_POD_PROP_FLAG_MANDATORY | SPA_POD_PROP_FLAG_DONT_FIXATE);
        spa_pod_builder_push_choice(builder, &choice, SPA_CHOICE_Enum, 0);
        // The first value is the preferred one.
        spa_pod_builder_long(builder, modifiers->modifiers[0]);
        for (uint32_t i = 0; i < modifiers->count; i++)
            spa_pod_builder_long(builder, modifiers->modifiers[i]);
        spa_pod_builder_pop(builder, &choice);
    }
    // KWin scales the picture to the size preferred here, up to the native one.
    spa_pod_builder_add(
        builder, SPA_FORMAT_VIDEO_size,
        SPA_POD_CHOICE_RANGE_Rectangle(&SPA_RECTANGLE(16384, 16384), &SPA_RECTANGLE(1, 1),
                                       &SPA_RECTANGLE(16384, 16384)),
        SPA_FORMAT_VIDEO_framerate, SPA_POD_Fraction(&SPA_FRACTION(0, 1)),
        SPA_FORMAT_VIDEO_maxFramerate,
        SPA_POD_CHOICE_RANGE_Fraction(&SPA_FRACTION(max_fps, 1), &SPA_FRACTION(1, 1),
                                      &SPA_FRACTION(max_fps, 1)),
        0);
    return spa_pod_builder_pop(builder, &object);
}

static void close_planes(struct wrc_capture *self) {
    for (int i = 0; i < WRC_MAX_PLANES; i++) {
        if (self->taken_fds[i] >= 0)
            close(self->taken_fds[i]);
        self->taken_fds[i] = -1;
    }
}

struct wrc_capture *wrc_capture_open(int fd, uint32_t node, uint32_t max_fps,
                                     const struct wrc_format *formats, size_t count, char *error,
                                     size_t error_size) {
    pw_init(NULL, NULL);
    struct wrc_capture *self = calloc(1, sizeof(*self));
    memset(self->taken_fds, -1, sizeof(self->taken_fds));
    self->loop = pw_thread_loop_new("capture", NULL);
    self->context = pw_context_new(pw_thread_loop_get_loop(self->loop), NULL, 0);
    self->core = self->context ? pw_context_connect_fd(self->context, fd, NULL, 0) : NULL;
    if (!self->core) {
        snprintf(error, error_size, "cannot connect to PipeWire");
        wrc_capture_close(self);
        return NULL;
    }
    pw_core_add_listener(self->core, &self->core_listener, &CORE_EVENTS, self);
    self->stream = pw_stream_new(self->core, "Warcraft Rustcorder",
                                 pw_properties_new(PW_KEY_MEDIA_TYPE, "Video", PW_KEY_MEDIA_CATEGORY,
                                                   "Capture", PW_KEY_MEDIA_ROLE, "Screen", NULL));
    pw_stream_add_listener(self->stream, &self->stream_listener, &STREAM_EVENTS, self);

    struct spa_pod_dynamic_builder pods;
    spa_pod_dynamic_builder_init(&pods, NULL, 0, 4096);
    uint32_t offsets[2 * SPA_N_ELEMENTS(FORMATS)];
    uint32_t offered = 0;
    for (int with_modifiers = 1; with_modifiers >= 0; with_modifiers--) {
        for (size_t i = 0; i < SPA_N_ELEMENTS(FORMATS); i++) {
            const struct wrc_format *match = NULL;
            for (size_t j = 0; j < count; j++)
                if (formats[j].fourcc == FORMATS[i].fourcc)
                    match = &formats[j];
            if (with_modifiers && !match)
                continue;
            offsets[offered++] = pods.b.state.offset;
            offer(&pods.b, FORMATS[i].spa, with_modifiers ? match : NULL, max_fps);
        }
    }
    // The builder may have moved its memory while growing.
    const struct spa_pod *params[2 * SPA_N_ELEMENTS(FORMATS)];
    for (uint32_t i = 0; i < offered; i++)
        params[i] = SPA_PTROFF(pods.b.data, offsets[i], const struct spa_pod);
    int connected = pw_stream_connect(self->stream, PW_DIRECTION_INPUT, node,
                                      PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_DONT_RECONNECT,
                                      params, offered);
    spa_pod_dynamic_builder_clean(&pods);
    if (connected < 0 || pw_thread_loop_start(self->loop) < 0) {
        snprintf(error, error_size, "cannot open the screen-cast stream");
        wrc_capture_close(self);
        return NULL;
    }
    return self;
}

void wrc_capture_close(struct wrc_capture *self) {
    if (self->loop)
        pw_thread_loop_stop(self->loop);
    if (self->stream)
        pw_stream_destroy(self->stream);
    if (self->core)
        pw_core_disconnect(self->core);
    if (self->context)
        pw_context_destroy(self->context);
    if (self->loop)
        pw_thread_loop_destroy(self->loop);
    close_planes(self);
    free(self);
}

int wrc_capture_take(struct wrc_capture *self, struct wrc_frame *frame) {
    pw_thread_loop_lock(self->loop);
    int result = self->ended ? -1 : 0;
    if (!result && self->newest) {
        if (self->taken)
            pw_stream_queue_buffer(self->stream, self->taken);
        self->taken = self->newest;
        self->newest = NULL;
        close_planes(self);
        *frame = self->newest_frame;
        for (uint32_t i = 0; i < frame->planes; i++)
            frame->fds[i] = self->taken_fds[i] = fcntl(frame->fds[i], F_DUPFD_CLOEXEC, 0);
        result = 1;
    }
    pw_thread_loop_unlock(self->loop);
    return result;
}
