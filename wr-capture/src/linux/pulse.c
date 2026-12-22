// SPDX-License-Identifier: GPL-3.0-or-later

// Records through libpulse, which PipeWire serves too. The mixer thread polls
// it, so there is no extra thread and nothing to lock.

#include "shim.h"

#include <pulse/pulseaudio.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define MAX_SOURCES 8
#define RETRY_USEC (2 * PA_USEC_PER_SEC)

struct source {
    char *name;
    pa_sample_spec spec;
    pa_stream *stream;
    bool holds_fragment;
    bool reported;
    pa_usec_t retry_at;
};

struct wrc_pulse {
    pa_mainloop *loop;
    pa_context *context;
    pa_usec_t retry_at;
    bool subscribed;
    char *default_sink, *default_source;
    struct source sources[MAX_SOURCES];
    int count;
};

struct wrc_pulse *wrc_pulse_new(void) {
    struct wrc_pulse *self = calloc(1, sizeof(*self));
    self->loop = pa_mainloop_new();
    return self;
}

int wrc_pulse_add(struct wrc_pulse *self, const char *name, uint32_t rate) {
    if (self->count == MAX_SOURCES)
        return -1;
    self->sources[self->count] = (struct source){
        .name = strdup(name),
        .spec = {.format = PA_SAMPLE_FLOAT32LE, .rate = rate, .channels = 2},
    };
    return self->count++;
}

// The server may be gone by the time something is asked of it.
static void forget(pa_operation *operation) {
    if (operation)
        pa_operation_unref(operation);
}

static void drop_stream(struct source *source) {
    if (!source->stream)
        return;
    pa_stream_disconnect(source->stream);
    pa_stream_unref(source->stream);
    source->stream = NULL;
    source->holds_fragment = false;
}

static void connect_stream(struct wrc_pulse *self, struct source *source) {
    source->stream = pa_stream_new(self->context, "Recording", &source->spec, NULL);
    if (!source->stream)
        return;
    const pa_buffer_attr buffer = {
        .maxlength = (uint32_t)-1,
        .fragsize = pa_usec_to_bytes(20 * PA_USEC_PER_MSEC, &source->spec),
    };
    pa_stream_connect_record(source->stream, source->name, &buffer,
                             PA_STREAM_ADJUST_LATENCY | PA_STREAM_AUTO_TIMING_UPDATE |
                                 PA_STREAM_INTERPOLATE_TIMING);
}

// `name` picks a device once, when the stream connects: start over when the
// user makes another one the default.
static void default_changed(struct wrc_pulse *self, char **known, const char *now,
                            const char *name) {
    if (!now || (*known && !strcmp(*known, now)))
        return;
    for (int i = 0; *known && i < self->count; i++) {
        if (!strcmp(self->sources[i].name, name)) {
            drop_stream(&self->sources[i]);
            self->sources[i].retry_at = 0;
        }
    }
    free(*known);
    *known = strdup(now);
}

static void on_server_info(pa_context *context, const pa_server_info *info, void *data) {
    (void)context;
    struct wrc_pulse *self = data;
    if (!info)
        return;
    default_changed(self, &self->default_sink, info->default_sink_name, "@DEFAULT_MONITOR@");
    default_changed(self, &self->default_source, info->default_source_name, "@DEFAULT_SOURCE@");
}

static void on_server_event(pa_context *context, pa_subscription_event_type_t type, uint32_t index,
                            void *data) {
    (void)type, (void)index;
    forget(pa_context_get_server_info(context, on_server_info, data));
}

void wrc_pulse_poll(struct wrc_pulse *self) {
    while (pa_mainloop_iterate(self->loop, 0, NULL) > 0) {
    }
    pa_usec_t now = pa_rtclock_now();
    pa_context_state_t state =
        self->context ? pa_context_get_state(self->context) : PA_CONTEXT_FAILED;
    if (!PA_CONTEXT_IS_GOOD(state)) {
        if (now < self->retry_at)
            return;
        self->retry_at = now + RETRY_USEC;
        for (int i = 0; i < self->count; i++)
            drop_stream(&self->sources[i]);
        if (self->context)
            pa_context_unref(self->context);
        self->context =
            pa_context_new(pa_mainloop_get_api(self->loop), "Warcraft Rustcorder");
        pa_context_set_subscribe_callback(self->context, on_server_event, self);
        pa_context_connect(self->context, NULL, PA_CONTEXT_NOAUTOSPAWN, NULL);
        self->subscribed = false;
        return;
    }
    if (state != PA_CONTEXT_READY)
        return;
    if (!self->subscribed) {
        self->subscribed = true;
        forget(pa_context_subscribe(self->context, PA_SUBSCRIPTION_MASK_SERVER, NULL, NULL));
        forget(pa_context_get_server_info(self->context, on_server_info, self));
    }
    for (int i = 0; i < self->count; i++) {
        struct source *source = &self->sources[i];
        if (source->stream && PA_STREAM_IS_GOOD(pa_stream_get_state(source->stream))) {
            source->reported &= pa_stream_get_state(source->stream) != PA_STREAM_READY;
            continue;
        }
        if (source->stream && !source->reported) {
            fprintf(stderr, "audio source %s: %s\n", source->name,
                    pa_strerror(pa_context_errno(self->context)));
            source->reported = true;
        }
        drop_stream(source);
        if (now >= source->retry_at) {
            source->retry_at = now + RETRY_USEC;
            connect_stream(self, source);
        }
    }
}

bool wrc_pulse_read(struct wrc_pulse *self, int index, const float **samples, size_t *frames,
                    int64_t *age_us) {
    struct source *source = &self->sources[index];
    if (!source->stream || pa_stream_get_state(source->stream) != PA_STREAM_READY)
        return false;
    for (;;) {
        if (source->holds_fragment)
            pa_stream_drop(source->stream);
        source->holds_fragment = false;
        const void *data;
        size_t size;
        pa_usec_t latency;
        int ahead;
        // Until the first timing update there is nothing to place samples by.
        if (pa_stream_get_latency(source->stream, &latency, &ahead) < 0 ||
            pa_stream_peek(source->stream, &data, &size) < 0 || size == 0)
            return false;
        source->holds_fragment = true;
        if (!data)
            continue; // a hole; the mixer fills gaps with silence
        *samples = data;
        *frames = size / pa_frame_size(&source->spec);
        *age_us = ahead ? -(int64_t)latency : (int64_t)latency;
        return true;
    }
}

static void print_source(pa_context *context, const pa_source_info *info, int last, void *done) {
    (void)context;
    if (last)
        *(bool *)done = true;
    else
        printf("%s|%s|%s\n", info->monitor_of_sink == PA_INVALID_INDEX ? "input" : "output",
               info->name, info->description);
}

bool wrc_pulse_list(void) {
    pa_mainloop *loop = pa_mainloop_new();
    pa_context *context = pa_context_new(pa_mainloop_get_api(loop), "Warcraft Rustcorder");
    pa_context_connect(context, NULL, PA_CONTEXT_NOAUTOSPAWN, NULL);
    bool asked = false, done = false;
    while (!done && PA_CONTEXT_IS_GOOD(pa_context_get_state(context))) {
        if (!asked && pa_context_get_state(context) == PA_CONTEXT_READY) {
            forget(pa_context_get_source_info_list(context, print_source, &done));
            asked = true;
        }
        if (pa_mainloop_iterate(loop, 1, NULL) < 0)
            break;
    }
    pa_context_disconnect(context);
    pa_context_unref(context);
    pa_mainloop_free(loop);
    return done;
}
