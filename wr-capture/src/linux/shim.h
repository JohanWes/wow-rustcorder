// SPDX-License-Identifier: GPL-3.0-or-later

// The parts of the Linux recorder that live on C headers: PipeWire's inline
// SPA builders, EGL/GLES and libavcodec's structs. Mirrored in ffi.rs.

#pragma once

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#define WRC_MAX_PLANES 4
#define WRC_MAX_MODIFIERS 64

// A DMA-BUF format the GPU can sample, with its modifiers.
struct wrc_format {
    uint32_t fourcc;
    uint32_t count;
    uint64_t modifiers[WRC_MAX_MODIFIERS];
};

struct wrc_frame {
    uint32_t fourcc;
    uint32_t planes;
    int32_t fds[WRC_MAX_PLANES];
    uint32_t offsets[WRC_MAX_PLANES];
    uint32_t strides[WRC_MAX_PLANES];
    uint64_t modifier;
    bool has_modifier;
    int32_t width, height;
    // The part of the buffer that shows the source.
    int32_t crop_x, crop_y, crop_width, crop_height;
};

struct wrc_packet {
    const uint8_t *data;
    size_t size;
    int64_t pts;
    bool key;
};

// --- capture.c: a PipeWire screen-cast stream ---

struct wrc_capture;

struct wrc_capture *wrc_capture_open(int fd, uint32_t node, uint32_t max_fps,
                                     const struct wrc_format *formats, size_t count,
                                     char *error, size_t error_size);
void wrc_capture_close(struct wrc_capture *capture);
// 1: `frame` is a new frame, valid until the next call that returns 1.
// 0: nothing new. -1: the stream ended.
int wrc_capture_take(struct wrc_capture *capture, struct wrc_frame *frame);

// --- video.c: GPU colour conversion and the VAAPI encoder ---

struct wrc_video;

struct wrc_video *wrc_video_open(char *error, size_t error_size);
void wrc_video_close(struct wrc_video *video);
// Up to `max` sampleable formats; returns how many.
size_t wrc_video_formats(struct wrc_video *video, struct wrc_format *formats, size_t max);
// codec: 0 H.264, 1 HEVC, 2 AV1. The size may grow to what the encoder needs.
bool wrc_video_start(struct wrc_video *video, int codec, uint32_t *width, uint32_t *height,
                     uint32_t fps, uint32_t kbps, char *error, size_t error_size);
// Encode `frame`, or the previous picture again when it is NULL.
bool wrc_video_encode(struct wrc_video *video, const struct wrc_frame *frame, int64_t pts,
                      bool keyframe, char *error, size_t error_size);
// The next finished packet, valid until the next call.
bool wrc_video_packet(struct wrc_video *video, struct wrc_packet *packet);
const char *wrc_video_name(struct wrc_video *video);

// --- pulse.c: PulseAudio (or PipeWire's stand-in) sources ---

struct wrc_pulse;

struct wrc_pulse *wrc_pulse_new(void);
// Record `name` as interleaved float stereo; returns its index.
int wrc_pulse_add(struct wrc_pulse *pulse, const char *name, uint32_t rate);
// Handle what arrived, without waiting, and reconnect what broke.
void wrc_pulse_poll(struct wrc_pulse *pulse);
// The next block of source `index`, valid until the next call. `age_us` is how
// long ago its first sample was heard; negative if it is still to be.
bool wrc_pulse_read(struct wrc_pulse *pulse, int index, const float **samples, size_t *frames,
                    int64_t *age_us);
// Print `output|<name>|<description>` and `input|...` per source.
bool wrc_pulse_list(void);

// --- aac.c ---

struct wrc_aac;

struct wrc_aac *wrc_aac_open(uint32_t rate, uint32_t bitrate);
// Encode one frame of 1024 interleaved stereo samples; pts in samples.
bool wrc_aac_encode(struct wrc_aac *aac, const float *samples, int64_t pts);
bool wrc_aac_packet(struct wrc_aac *aac, struct wrc_packet *packet);
