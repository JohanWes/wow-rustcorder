// SPDX-License-Identifier: GPL-3.0-or-later

// Draws captured DMA-BUFs into the encoder's NV12 surfaces with OpenGL ES and
// encodes them through FFmpeg's VAAPI encoders. Frames never leave the GPU.
// GL rather than Vulkan because the VAAPI driver shares Mesa's GL driver, so
// this adds no second GPU driver to the process.

#include "shim.h"

#include <EGL/egl.h>
#include <EGL/eglext.h>
// clang-format off: gl2ext.h needs the types of gl3.h
#include <GLES3/gl3.h>
#include <GLES2/gl2ext.h>
// clang-format on
#include <drm_fourcc.h>
#include <fcntl.h>
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_vaapi.h>
#include <libavutil/opt.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <va/va_drmcommon.h>
#include <wayland-client.h>

#define MAX_SURFACES 32

// One encoder surface with its planes as render targets.
struct target {
    VASurfaceID surface;
    GLuint framebuffers[2];
    GLuint textures[2];
};

struct wrc_video {
    struct wl_display *wayland;
    EGLDisplay egl;
    EGLContext gl;
    char render_node[64];
    PFNEGLCREATEIMAGEKHRPROC create_image;
    PFNEGLDESTROYIMAGEKHRPROC destroy_image;
    PFNGLEGLIMAGETARGETTEXTURE2DOESPROC image_to_texture;
    GLuint programs[2];
    GLint source_uniforms[2];
    GLuint source;

    AVBufferRef *device;
    VADisplay va;
    AVCodecContext *encoder;
    AVPacket *packet;
    // The last drawn picture, for repeats.
    AVFrame *picture;
    struct target targets[MAX_SURFACES];
    uint32_t target_count;
};

static const char VERTEX[] =
    "#version 300 es\n"
    "uniform vec4 source;\n" // offset and size of the crop, in texture units
    "out vec2 at;\n"
    "void main() {\n"
    "  vec2 corner = vec2(gl_VertexID & 1, gl_VertexID >> 1) * 2.0;\n"
    "  at = source.xy + corner * source.zw;\n"
    "  gl_Position = vec4(corner * 2.0 - 1.0, 0.0, 1.0);\n"
    "}\n";
// Full-range RGB to limited-range BT.709.
static const char LUMA[] =
    "#version 300 es\n"
    "precision highp float;\n"
    "uniform sampler2D frame;\n"
    "in vec2 at;\n"
    "out vec4 color;\n"
    "void main() {\n"
    "  vec3 rgb = texture(frame, at).rgb;\n"
    "  color.r = dot(rgb, vec3(0.182586, 0.614231, 0.062007)) + 16.0 / 255.0;\n"
    "}\n";
static const char CHROMA[] =
    "#version 300 es\n"
    "precision highp float;\n"
    "uniform sampler2D frame;\n"
    "in vec2 at;\n"
    "out vec4 color;\n"
    "void main() {\n"
    "  vec3 rgb = texture(frame, at).rgb;\n"
    "  color.r = dot(rgb, vec3(-0.100644, -0.338572, 0.439216)) + 128.0 / 255.0;\n"
    "  color.g = dot(rgb, vec3(0.439216, -0.398942, -0.040274)) + 128.0 / 255.0;\n"
    "}\n";

static GLuint program(const char *fragment) {
    GLuint id = glCreateProgram();
    const struct {
        GLenum type;
        const char *text;
    } shaders[] = {{GL_VERTEX_SHADER, VERTEX}, {GL_FRAGMENT_SHADER, fragment}};
    for (int i = 0; i < 2; i++) {
        GLuint shader = glCreateShader(shaders[i].type);
        glShaderSource(shader, 1, &shaders[i].text, NULL);
        glCompileShader(shader);
        glAttachShader(id, shader);
        glDeleteShader(shader);
    }
    glLinkProgram(id);
    GLint linked = 0;
    glGetProgramiv(id, GL_LINK_STATUS, &linked);
    return linked ? id : 0;
}

#define FAIL(...)                                                                                  \
    do {                                                                                           \
        snprintf(error, error_size, __VA_ARGS__);                                                  \
        return false;                                                                              \
    } while (0)

static bool setup(struct wrc_video *self, char *error, size_t error_size) {
    // The compositor's GPU is the one its frames can be read on.
    self->wayland = wl_display_connect(NULL);
    if (!self->wayland)
        FAIL("cannot connect to the Wayland display");
    self->egl = eglGetPlatformDisplay(EGL_PLATFORM_WAYLAND_KHR, self->wayland, NULL);
    if (!eglInitialize(self->egl, NULL, NULL) || !eglBindAPI(EGL_OPENGL_ES_API))
        FAIL("cannot initialize EGL");
    const EGLint attributes[] = {EGL_CONTEXT_MAJOR_VERSION, 3, EGL_NONE};
    self->gl = eglCreateContext(self->egl, EGL_NO_CONFIG_KHR, EGL_NO_CONTEXT, attributes);
    if (!self->gl || !eglMakeCurrent(self->egl, EGL_NO_SURFACE, EGL_NO_SURFACE, self->gl))
        FAIL("cannot create an OpenGL ES context");

    PFNEGLQUERYDISPLAYATTRIBEXTPROC query_display =
        (void *)eglGetProcAddress("eglQueryDisplayAttribEXT");
    PFNEGLQUERYDEVICESTRINGEXTPROC query_device =
        (void *)eglGetProcAddress("eglQueryDeviceStringEXT");
    EGLAttrib device = 0;
    const char *node = NULL;
    if (query_display && query_device && query_display(self->egl, EGL_DEVICE_EXT, &device))
        node = query_device((EGLDeviceEXT)device, EGL_DRM_RENDER_NODE_FILE_EXT);
    snprintf(self->render_node, sizeof(self->render_node), "%s",
             node ? node : "/dev/dri/renderD128");

    self->create_image = (void *)eglGetProcAddress("eglCreateImageKHR");
    self->destroy_image = (void *)eglGetProcAddress("eglDestroyImageKHR");
    self->image_to_texture = (void *)eglGetProcAddress("glEGLImageTargetTexture2DOES");
    if (!self->create_image || !self->destroy_image || !self->image_to_texture)
        FAIL("the OpenGL driver cannot import DMA-BUFs");

    self->programs[0] = program(LUMA);
    self->programs[1] = program(CHROMA);
    if (!self->programs[0] || !self->programs[1])
        FAIL("cannot compile the colour conversion");
    for (int i = 0; i < 2; i++)
        self->source_uniforms[i] = glGetUniformLocation(self->programs[i], "source");
    glGenTextures(1, &self->source);
    glDisable(GL_DITHER);
    return true;
}

struct wrc_video *wrc_video_open(char *error, size_t error_size) {
    struct wrc_video *self = calloc(1, sizeof(*self));
    if (!setup(self, error, error_size)) {
        wrc_video_close(self);
        return NULL;
    }
    return self;
}

void wrc_video_close(struct wrc_video *self) {
    av_frame_free(&self->picture);
    av_packet_free(&self->packet);
    avcodec_free_context(&self->encoder);
    av_buffer_unref(&self->device);
    if (self->egl) {
        eglMakeCurrent(self->egl, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
        eglTerminate(self->egl);
    }
    if (self->wayland)
        wl_display_disconnect(self->wayland);
    free(self);
}

size_t wrc_video_formats(struct wrc_video *self, struct wrc_format *formats, size_t max) {
    static const uint32_t FOURCCS[] = {DRM_FORMAT_XRGB8888, DRM_FORMAT_XBGR8888,
                                       DRM_FORMAT_ARGB8888, DRM_FORMAT_ABGR8888};
    PFNEGLQUERYDMABUFMODIFIERSEXTPROC query =
        (void *)eglGetProcAddress("eglQueryDmaBufModifiersEXT");
    size_t found = 0;
    for (size_t i = 0; query && i < sizeof(FOURCCS) / sizeof(*FOURCCS) && found < max; i++) {
        EGLuint64KHR modifiers[WRC_MAX_MODIFIERS];
        EGLBoolean external[WRC_MAX_MODIFIERS];
        EGLint count = 0;
        if (!query(self->egl, FOURCCS[i], WRC_MAX_MODIFIERS, modifiers, external, &count))
            continue;
        struct wrc_format *format = &formats[found];
        *format = (struct wrc_format){.fourcc = FOURCCS[i]};
        for (EGLint j = 0; j < count; j++)
            if (!external[j])
                format->modifiers[format->count++] = modifiers[j];
        if (format->count)
            found++;
    }
    return found;
}

// How the encoder is entered: Intel's newer GPUs only have the low-power one.
static bool entrypoint(VADisplay va, VAProfile profile, bool *low_power) {
    VAEntrypoint entries[32];
    int count = 0;
    if (vaMaxNumEntrypoints(va) > 32 ||
        vaQueryConfigEntrypoints(va, profile, entries, &count) != VA_STATUS_SUCCESS)
        return false;
    bool found = false;
    *low_power = true;
    for (int i = 0; i < count; i++) {
        if (entries[i] == VAEntrypointEncSlice)
            *low_power = false;
        found |= entries[i] == VAEntrypointEncSlice || entries[i] == VAEntrypointEncSliceLP;
    }
    return found;
}

// AMD's first AV1 encoders (VCN 4) only take sizes that are multiples of
// 64x16 and offer no cropping; Mesa reports what each GPU needs.
static void align_av1(VADisplay va, bool low_power, uint32_t *width, uint32_t *height) {
    VAConfigID config;
    if (vaCreateConfig(va, VAProfileAV1Profile0,
                       low_power ? VAEntrypointEncSliceLP : VAEntrypointEncSlice, NULL, 0,
                       &config) != VA_STATUS_SUCCESS)
        return;
    VASurfaceAttrib attributes[64];
    unsigned int count = 64;
    if (vaQuerySurfaceAttributes(va, config, attributes, &count) == VA_STATUS_SUCCESS) {
        for (unsigned int i = 0; i < count; i++) {
            if (attributes[i].type != VASurfaceAttribAlignmentSize)
                continue;
            uint32_t log2 = attributes[i].value.value.i;
            *width = FFALIGN(*width, 1u << (log2 & 0xF));
            *height = FFALIGN(*height, 1u << (log2 >> 4 & 0xF));
        }
    }
    vaDestroyConfig(va, config);
}

bool wrc_video_start(struct wrc_video *self, int codec_index, uint32_t *width, uint32_t *height,
                     uint32_t fps, uint32_t kbps, char *error, size_t error_size) {
    static const struct {
        const char *encoder, *name;
        VAProfile profile;
        int av_profile;
    } CODECS[] = {
        {"h264_vaapi", "H.264", VAProfileH264High, AV_PROFILE_H264_HIGH},
        {"hevc_vaapi", "HEVC", VAProfileHEVCMain, AV_PROFILE_HEVC_MAIN},
        {"av1_vaapi", "AV1", VAProfileAV1Profile0, AV_PROFILE_AV1_MAIN},
    };
    av_log_set_level(AV_LOG_ERROR);
    if (av_hwdevice_ctx_create(&self->device, AV_HWDEVICE_TYPE_VAAPI, self->render_node, NULL, 0) <
        0)
        FAIL("no VAAPI driver for %s", self->render_node);
    self->va = ((AVVAAPIDeviceContext *)((AVHWDeviceContext *)self->device->data)->hwctx)->display;
    bool low_power = false;
    const AVCodec *codec = avcodec_find_encoder_by_name(CODECS[codec_index].encoder);
    if (!codec || !entrypoint(self->va, CODECS[codec_index].profile, &low_power))
        FAIL("this GPU has no %s encoder; pick another codec", CODECS[codec_index].name);
    *width = FFALIGN(*width, 2);
    *height = FFALIGN(*height, 2);
    if (codec_index == 2)
        align_av1(self->va, low_power, width, height);

    AVBufferRef *pool = av_hwframe_ctx_alloc(self->device);
    AVHWFramesContext *frames = (AVHWFramesContext *)pool->data;
    frames->format = AV_PIX_FMT_VAAPI;
    frames->sw_format = AV_PIX_FMT_NV12;
    frames->width = *width;
    frames->height = *height;
    if (av_hwframe_ctx_init(pool) < 0) {
        av_buffer_unref(&pool);
        FAIL("cannot allocate encoder surfaces");
    }

    AVCodecContext *encoder = self->encoder = avcodec_alloc_context3(codec);
    encoder->hw_frames_ctx = pool;
    encoder->pix_fmt = AV_PIX_FMT_VAAPI;
    encoder->width = *width;
    encoder->height = *height;
    encoder->sample_aspect_ratio = (AVRational){1, 1};
    encoder->time_base = (AVRational){1, 1000000};
    encoder->framerate = (AVRational){fps, 1};
    encoder->profile = CODECS[codec_index].av_profile;
    encoder->gop_size = fps * 2;
    encoder->max_b_frames = 0;
    encoder->bit_rate = kbps * 1000LL;
    encoder->rc_max_rate = encoder->bit_rate;
    encoder->rc_buffer_size = encoder->bit_rate;
    encoder->color_range = AVCOL_RANGE_MPEG;
    encoder->colorspace = AVCOL_SPC_BT709;
    encoder->color_primaries = AVCOL_PRI_BT709;
    encoder->color_trc = AVCOL_TRC_BT709;
    AVDictionary *options = NULL;
    av_dict_set(&options, "rc_mode", "CBR", 0);
    // Frames in flight: each one costs a surface and a bitstream buffer.
    av_dict_set_int(&options, "async_depth", 2, 0);
    av_dict_set_int(&options, "low_power", low_power, 0);
    int opened = avcodec_open2(encoder, codec, &options);
    av_dict_free(&options);
    if (opened < 0)
        FAIL("the %s encoder refused %ux%u at %u fps: %s", CODECS[codec_index].name, *width,
             *height, fps, av_err2str(opened));
    self->packet = av_packet_alloc();
    return true;
}

const char *wrc_video_name(struct wrc_video *self) {
    return self->encoder->codec->name;
}

struct plane {
    int fd;
    uint32_t offset, stride;
    uint64_t modifier;
    bool has_modifier;
};

static EGLImage import(struct wrc_video *self, uint32_t fourcc, int width, int height,
                       const struct plane *planes, uint32_t count) {
    static const EGLint KEYS[WRC_MAX_PLANES][5] = {
        {EGL_DMA_BUF_PLANE0_FD_EXT, EGL_DMA_BUF_PLANE0_OFFSET_EXT, EGL_DMA_BUF_PLANE0_PITCH_EXT,
         EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT, EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT},
        {EGL_DMA_BUF_PLANE1_FD_EXT, EGL_DMA_BUF_PLANE1_OFFSET_EXT, EGL_DMA_BUF_PLANE1_PITCH_EXT,
         EGL_DMA_BUF_PLANE1_MODIFIER_LO_EXT, EGL_DMA_BUF_PLANE1_MODIFIER_HI_EXT},
        {EGL_DMA_BUF_PLANE2_FD_EXT, EGL_DMA_BUF_PLANE2_OFFSET_EXT, EGL_DMA_BUF_PLANE2_PITCH_EXT,
         EGL_DMA_BUF_PLANE2_MODIFIER_LO_EXT, EGL_DMA_BUF_PLANE2_MODIFIER_HI_EXT},
        {EGL_DMA_BUF_PLANE3_FD_EXT, EGL_DMA_BUF_PLANE3_OFFSET_EXT, EGL_DMA_BUF_PLANE3_PITCH_EXT,
         EGL_DMA_BUF_PLANE3_MODIFIER_LO_EXT, EGL_DMA_BUF_PLANE3_MODIFIER_HI_EXT},
    };
    EGLint attributes[7 + WRC_MAX_PLANES * 10];
    int at = 0;
#define ADD(key, value) (attributes[at++] = (key), attributes[at++] = (EGLint)(value))
    ADD(EGL_WIDTH, width);
    ADD(EGL_HEIGHT, height);
    ADD(EGL_LINUX_DRM_FOURCC_EXT, fourcc);
    for (uint32_t i = 0; i < count; i++) {
        ADD(KEYS[i][0], planes[i].fd);
        ADD(KEYS[i][1], planes[i].offset);
        ADD(KEYS[i][2], planes[i].stride);
        if (planes[i].has_modifier && planes[i].modifier != DRM_FORMAT_MOD_INVALID) {
            ADD(KEYS[i][3], planes[i].modifier & 0xFFFFFFFF);
            ADD(KEYS[i][4], planes[i].modifier >> 32);
        }
    }
    attributes[at] = EGL_NONE;
    return self->create_image(self->egl, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, NULL, attributes);
}

// The render targets of an encoder surface. The pool reuses a handful of
// surfaces, so each is exported once.
static struct target *target(struct wrc_video *self, const AVFrame *picture) {
    VASurfaceID surface = (VASurfaceID)(uintptr_t)picture->data[3];
    for (uint32_t i = 0; i < self->target_count; i++)
        if (self->targets[i].surface == surface)
            return &self->targets[i];
    if (self->target_count == MAX_SURFACES)
        return NULL;

    VADRMPRIMESurfaceDescriptor prime;
    if (vaExportSurfaceHandle(self->va, surface, VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
                              VA_EXPORT_SURFACE_WRITE_ONLY | VA_EXPORT_SURFACE_SEPARATE_LAYERS,
                              &prime) != VA_STATUS_SUCCESS)
        return NULL;
    struct target *made = &self->targets[self->target_count];
    bool complete = prime.num_layers == 2;
    glGenTextures(2, made->textures);
    glGenFramebuffers(2, made->framebuffers);
    for (int i = 0; complete && i < 2; i++) {
        struct plane planes[WRC_MAX_PLANES];
        for (uint32_t j = 0; j < prime.layers[i].num_planes; j++) {
            uint32_t object = prime.layers[i].object_index[j];
            planes[j] = (struct plane){prime.objects[object].fd, prime.layers[i].offset[j],
                                       prime.layers[i].pitch[j],
                                       prime.objects[object].drm_format_modifier, true};
        }
        EGLImage image = import(self, i ? DRM_FORMAT_GR88 : DRM_FORMAT_R8, prime.width >> i,
                                prime.height >> i, planes, prime.layers[i].num_planes);
        if (!image) {
            complete = false;
            break;
        }
        glBindTexture(GL_TEXTURE_2D, made->textures[i]);
        self->image_to_texture(GL_TEXTURE_2D, image);
        self->destroy_image(self->egl, image);
        glBindFramebuffer(GL_FRAMEBUFFER, made->framebuffers[i]);
        glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D,
                               made->textures[i], 0);
        complete = glCheckFramebufferStatus(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE;
    }
    for (uint32_t i = 0; i < prime.num_objects; i++)
        close(prime.objects[i].fd);
    if (!complete) {
        glDeleteFramebuffers(2, made->framebuffers);
        glDeleteTextures(2, made->textures);
        return NULL;
    }
    made->surface = surface;
    self->target_count++;
    return made;
}

// Draw the frame centred into the target, scaled down or up only when its size
// differs, with black bars where the shape does.
static bool draw(struct wrc_video *self, const struct wrc_frame *frame, struct target *into) {
    struct plane planes[WRC_MAX_PLANES];
    for (uint32_t i = 0; i < frame->planes; i++)
        planes[i] = (struct plane){frame->fds[i], frame->offsets[i], frame->strides[i],
                                   frame->modifier, frame->has_modifier};
    EGLImage image =
        import(self, frame->fourcc, frame->width, frame->height, planes, frame->planes);
    if (!image)
        return false;
    glBindTexture(GL_TEXTURE_2D, self->source);
    self->image_to_texture(GL_TEXTURE_2D, image);

    int out_width = self->encoder->width, out_height = self->encoder->height;
    int width = frame->crop_width, height = frame->crop_height;
    bool padded = out_width - width >= 0 && out_width - width < 64 && out_height - height >= 0 &&
                  out_height - height < 16;
    if (!padded) {
        if ((int64_t)out_width * height <= (int64_t)out_height * width) {
            height = (int)((int64_t)height * out_width / width);
            width = out_width;
        } else {
            width = (int)((int64_t)width * out_height / height);
            height = out_height;
        }
    }
    int x = (out_width - width) / 2 & ~1, y = (out_height - height) / 2 & ~1;
    for (int i = 0; i < 2; i++) {
        // One texel per pixel needs no filter for luma; chroma averages four.
        GLint filter = padded && i == 0 ? GL_NEAREST : GL_LINEAR;
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, filter);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, filter);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
        glBindFramebuffer(GL_FRAMEBUFFER, into->framebuffers[i]);
        if (width != out_width || height != out_height) {
            glClearColor(i ? 128 / 255.f : 16 / 255.f, 128 / 255.f, 0, 1);
            glClear(GL_COLOR_BUFFER_BIT);
        }
        glViewport(x >> i, y >> i, (width + i) >> i, (height + i) >> i);
        glUseProgram(self->programs[i]);
        glUniform4f(self->source_uniforms[i], (float)frame->crop_x / frame->width,
                    (float)frame->crop_y / frame->height, (float)frame->crop_width / frame->width,
                    (float)frame->crop_height / frame->height);
        glDrawArrays(GL_TRIANGLES, 0, 3);
    }
    // The kernel orders the encoder's read after this submission.
    glFlush();
    self->destroy_image(self->egl, image);
    return glGetError() == GL_NO_ERROR;
}

bool wrc_video_encode(struct wrc_video *self, const struct wrc_frame *frame, int64_t pts,
                      bool keyframe, char *error, size_t error_size) {
    if (frame) {
        AVFrame *picture = av_frame_alloc();
        if (av_hwframe_get_buffer(self->encoder->hw_frames_ctx, picture, 0) < 0) {
            av_frame_free(&picture);
            FAIL("out of encoder surfaces");
        }
        struct target *into = target(self, picture);
        if (!into || !draw(self, frame, into)) {
            av_frame_free(&picture);
            FAIL("cannot convert a %dx%d frame", frame->width, frame->height);
        }
        av_frame_free(&self->picture);
        self->picture = picture;
    }
    self->picture->pts = pts;
    self->picture->pict_type = keyframe ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    self->picture->color_range = AVCOL_RANGE_MPEG;
    int sent = avcodec_send_frame(self->encoder, self->picture);
    if (sent < 0)
        FAIL("the encoder failed: %s", av_err2str(sent));
    return true;
}

bool wrc_video_packet(struct wrc_video *self, struct wrc_packet *out) {
    av_packet_unref(self->packet);
    if (avcodec_receive_packet(self->encoder, self->packet) < 0)
        return false;
    *out = (struct wrc_packet){self->packet->data, self->packet->size, self->packet->pts,
                               self->packet->flags & AV_PKT_FLAG_KEY};
    return true;
}
