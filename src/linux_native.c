// Computer Mirror v2.0 — Native Ubuntu/Linux Engine (x86_64 & ARM64).
//
// In-process native C bindings (ZERO ffmpeg/mpv subprocess spawning!):
// - libavcodec + libswscale: Hardware NVENC / VA-API / V4L2-M2M + ultrafast zerolatency fallback
// - X11 (XShmGetImage + XRandR + XFixes + XTest) & Wayland (XDG Portal + PipeWire)
// - PulseAudio / PipeWire-Pulse (libpulse-simple): 48 kHz stereo loopback capture & playback
// - SDL2 Viewer Window (native Wayland & X11): streaming GPU texture, input, Drag & Drop, clipboard
//
// Licensed under either of Apache License 2.0 or MIT license at your option.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <poll.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ipc.h>
#include <sys/shm.h>
#include <time.h>
#include <unistd.h>

#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/imgutils.h>
#include <libavutil/opt.h>
#include <libswscale/swscale.h>

#include <X11/Xatom.h>
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/XShm.h>
#include <X11/extensions/XTest.h>
#include <X11/extensions/Xfixes.h>
#include <X11/extensions/Xrandr.h>

#include <pulse/error.h>
#include <pulse/pulseaudio.h>
#include <pulse/simple.h>

#include <SDL2/SDL.h>

#ifdef CM_HAVE_WAYLAND_PORTAL
typedef struct CmWaylandPortal CmWaylandPortal;
extern CmWaylandPortal *cm_wayland_portal_open(char *err_buf, size_t err_cap);
extern bool cm_wayland_portal_grab(
    CmWaylandPortal *wl, uint8_t **out_bgra, uint32_t *out_w, uint32_t *out_h, uint64_t *io_last_seq);
extern void cm_wayland_portal_mouse_abs(CmWaylandPortal *wl, double x, double y);
extern void cm_wayland_portal_mouse_btn(CmWaylandPortal *wl, int32_t linux_btn, uint32_t state);
extern void cm_wayland_portal_mouse_axis(CmWaylandPortal *wl, uint32_t axis, int32_t steps);
extern void cm_wayland_portal_key(CmWaylandPortal *wl, int32_t evdev_kc, uint32_t state);
extern void cm_wayland_portal_close(CmWaylandPortal *wl);
#endif

static uint64_t cm_now_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000ULL + (uint64_t)ts.tv_nsec / 1000ULL;
}

void cm_linux_free(void *ptr) {
    free(ptr);
}

static pthread_once_t cm_x11_init_once = PTHREAD_ONCE_INIT;

static int cm_x11_nonfatal_error_handler(Display *dpy, XErrorEvent *err) {
    (void)dpy;
    (void)err;
    // Ignore transient X11 protocol errors (e.g. BadWindow if a clipboard requestor closed mid-transfer).
    return 0;
}

static void cm_x11_init_impl(void) {
    XInitThreads();
    XSetErrorHandler(cm_x11_nonfatal_error_handler);
}

static void cm_x11_ensure_init(void) {
    pthread_once(&cm_x11_init_once, cm_x11_init_impl);
}

// ============================================================================
// 1. Hardware Probe
// ============================================================================

void cm_linux_probe_hw(void) {
    av_log_set_level(AV_LOG_ERROR);
    const char *sess_type = getenv("XDG_SESSION_TYPE");
    const char *wl_disp = getenv("WAYLAND_DISPLAY");
    const char *x_disp = getenv("DISPLAY");
    printf("Session: XDG_SESSION_TYPE=%s WAYLAND_DISPLAY=%s DISPLAY=%s\n",
           sess_type ? sess_type : "(unset)",
           wl_disp ? wl_disp : "(unset)",
           x_disp ? x_disp : "(unset)");

    const char *enc_names[] = {
        "hevc_nvenc", "hevc_vaapi", "hevc_v4l2m2m", "libx265",
        "h264_nvenc", "h264_vaapi", "h264_v4l2m2m", "libx264", "libopenh264",
        "av1_nvenc", "av1_vaapi",
    };
    printf("Video Encoders (libavcodec):\n");
    for (size_t i = 0; i < sizeof(enc_names) / sizeof(enc_names[0]); i++) {
        const AVCodec *c = avcodec_find_encoder_by_name(enc_names[i]);
        if (c) printf("  [OK] %s\n", enc_names[i]);
    }
    printf("Video Decoders (libavcodec):\n");
    printf("  HEVC: %s\n", avcodec_find_decoder(AV_CODEC_ID_HEVC) ? "OK" : "Missing");
    printf("  H264: %s\n", avcodec_find_decoder(AV_CODEC_ID_H264) ? "OK" : "Missing");
    printf("  AV1 : %s\n", avcodec_find_decoder(AV_CODEC_ID_AV1) ? "OK" : "Missing");

    AVBufferRef *va = NULL;
    if (av_hwdevice_ctx_create(&va, AV_HWDEVICE_TYPE_VAAPI, "/dev/dri/renderD128", NULL, 0) == 0) {
        printf("VA-API Hardware Device: /dev/dri/renderD128 OK\n");
        av_buffer_unref(&va);
    } else {
        printf("VA-API Hardware Device: unavailable (will use NVENC or ultrafast CPU fallback)\n");
    }
#ifdef CM_HAVE_WAYLAND_PORTAL
    printf("Wayland RemoteDesktop Portal + PipeWire support: compiled in\n");
#else
    printf("Wayland RemoteDesktop Portal + PipeWire support: not compiled\n");
#endif
}

// ============================================================================
// 2. libavcodec Video Encoder (NVENC / VA-API / V4L2-M2M / ultrafast CPU)
// ============================================================================

typedef struct CmLinuxEncoder {
    AVCodecContext *ctx;
    AVFrame *sw_frame;
    AVFrame *hw_frame;
    AVPacket *pkt;
    struct SwsContext *sws;
    AVBufferRef *hw_dev;
    uint32_t src_w;
    uint32_t src_h;
    uint32_t dst_w;
    uint32_t dst_h;
    uint8_t wire_codec; // 1=H264, 2=HEVC, 3=AV1
    bool uses_vaapi;
    int64_t pts;
    char name[64];
} CmLinuxEncoder;

static bool cm_try_open_encoder(
    CmLinuxEncoder *enc,
    const char *codec_name,
    uint8_t wire_codec,
    uint32_t w,
    uint32_t h,
    uint32_t fps,
    uint32_t bitrate_bps
) {
    const AVCodec *codec = avcodec_find_encoder_by_name(codec_name);
    if (!codec) return false;

    AVCodecContext *ctx = avcodec_alloc_context3(codec);
    if (!ctx) return false;

    ctx->width = (int)w;
    ctx->height = (int)h;
    ctx->time_base = (AVRational){1, (int)fps};
    ctx->framerate = (AVRational){(int)fps, 1};
    ctx->bit_rate = (int64_t)bitrate_bps;
    ctx->rc_max_rate = (int64_t)bitrate_bps;
    ctx->rc_buffer_size = (int)(bitrate_bps / 2);
    ctx->gop_size = (int)(fps * 4);
    ctx->max_b_frames = 0;

    bool is_vaapi = strstr(codec_name, "vaapi") != NULL;
    bool is_nvenc = strstr(codec_name, "nvenc") != NULL;
    AVBufferRef *hw_dev = NULL;

    if (is_vaapi) {
        if (av_hwdevice_ctx_create(&hw_dev, AV_HWDEVICE_TYPE_VAAPI, "/dev/dri/renderD128", NULL, 0) < 0) {
            avcodec_free_context(&ctx);
            return false;
        }
        AVBufferRef *hw_frames = av_hwframe_ctx_alloc(hw_dev);
        if (!hw_frames) {
            av_buffer_unref(&hw_dev);
            avcodec_free_context(&ctx);
            return false;
        }
        AVHWFramesContext *fc = (AVHWFramesContext *)hw_frames->data;
        fc->format = AV_PIX_FMT_VAAPI;
        fc->sw_format = AV_PIX_FMT_NV12;
        fc->width = (int)w;
        fc->height = (int)h;
        fc->initial_pool_size = 8;
        if (av_hwframe_ctx_init(hw_frames) < 0) {
            av_buffer_unref(&hw_frames);
            av_buffer_unref(&hw_dev);
            avcodec_free_context(&ctx);
            return false;
        }
        ctx->pix_fmt = AV_PIX_FMT_VAAPI;
        ctx->hw_frames_ctx = av_buffer_ref(hw_frames);
        av_buffer_unref(&hw_frames);
        av_opt_set(ctx->priv_data, "low_power", "1", 0);
        av_opt_set(ctx->priv_data, "rc_mode", "CBR", 0);
    } else if (is_nvenc) {
        ctx->pix_fmt = AV_PIX_FMT_NV12;
        av_opt_set(ctx->priv_data, "preset", "p1", 0);
        av_opt_set(ctx->priv_data, "tune", "ull", 0);
        av_opt_set(ctx->priv_data, "zerolatency", "1", 0);
        av_opt_set(ctx->priv_data, "rc", "cbr", 0);
        av_opt_set(ctx->priv_data, "repeat-headers", "1", 0);
    } else if (strcmp(codec_name, "libx264") == 0) {
        ctx->pix_fmt = AV_PIX_FMT_YUV420P;
        ctx->thread_count = 4;
        ctx->thread_type = FF_THREAD_SLICE;
        av_opt_set(ctx->priv_data, "preset", "ultrafast", 0);
        av_opt_set(ctx->priv_data, "tune", "zerolatency", 0);
        av_opt_set(ctx->priv_data, "x264-params", "repeat-headers=1:annexb=1:sliced-threads=1:bframes=0", 0);
    } else if (strcmp(codec_name, "libx265") == 0) {
        ctx->pix_fmt = AV_PIX_FMT_YUV420P;
        ctx->thread_count = 4;
        av_opt_set(ctx->priv_data, "preset", "ultrafast", 0);
        av_opt_set(ctx->priv_data, "tune", "zerolatency", 0);
        av_opt_set(ctx->priv_data, "x265-params", "repeat-headers=1:annexb=1:bframes=0:log-level=error", 0);
    } else {
        ctx->pix_fmt = AV_PIX_FMT_YUV420P;
    }

    if (avcodec_open2(ctx, codec, NULL) < 0) {
        if (hw_dev) av_buffer_unref(&hw_dev);
        avcodec_free_context(&ctx);
        return false;
    }

    enc->ctx = ctx;
    enc->hw_dev = hw_dev;
    enc->uses_vaapi = is_vaapi;
    enc->wire_codec = wire_codec;
    snprintf(enc->name, sizeof(enc->name), "Linux %s", codec_name);
    return true;
}

CmLinuxEncoder *cm_linux_encoder_create(
    uint32_t src_w,
    uint32_t src_h,
    uint32_t dst_w,
    uint32_t dst_h,
    uint32_t fps,
    uint32_t bitrate_bps,
    uint8_t req_codec // 0=auto, 1=H264, 2=HEVC, 3=AV1
) {
    av_log_set_level(AV_LOG_ERROR);
    dst_w = (dst_w & ~1U);
    dst_h = (dst_h & ~1U);
    if (dst_w < 64) dst_w = 64;
    if (dst_h < 64) dst_h = 64;

    CmLinuxEncoder *enc = (CmLinuxEncoder *)calloc(1, sizeof(CmLinuxEncoder));
    if (!enc) return NULL;
    enc->src_w = src_w;
    enc->src_h = src_h;
    enc->dst_w = dst_w;
    enc->dst_h = dst_h;

    typedef struct { const char *name; uint8_t wire; } Cand;
    const Cand auto_list[] = {
        {"hevc_nvenc", 2}, {"hevc_vaapi", 2}, {"hevc_v4l2m2m", 2},
        {"h264_nvenc", 1}, {"h264_vaapi", 1}, {"h264_v4l2m2m", 1},
        {"libx264", 1}, {"libx265", 2}, {"libopenh264", 1},
    };
    const Cand hevc_list[] = {
        {"hevc_nvenc", 2}, {"hevc_vaapi", 2}, {"hevc_v4l2m2m", 2},
        {"libx265", 2}, {"libx264", 1},
    };
    const Cand h264_list[] = {
        {"h264_nvenc", 1}, {"h264_vaapi", 1}, {"h264_v4l2m2m", 1},
        {"libx264", 1}, {"libopenh264", 1},
    };
    const Cand av1_list[] = {
        {"av1_nvenc", 3}, {"av1_vaapi", 3},
        {"h264_nvenc", 1}, {"h264_vaapi", 1}, {"h264_v4l2m2m", 1}, {"libx264", 1}, {"libopenh264", 1},
    };

    const Cand *list = auto_list;
    size_t count = sizeof(auto_list) / sizeof(auto_list[0]);
    if (req_codec == 2) { list = hevc_list; count = sizeof(hevc_list) / sizeof(hevc_list[0]); }
    else if (req_codec == 1) { list = h264_list; count = sizeof(h264_list) / sizeof(h264_list[0]); }
    else if (req_codec == 3) { list = av1_list; count = sizeof(av1_list) / sizeof(av1_list[0]); }

    bool opened = false;
    for (size_t i = 0; i < count; i++) {
        if (cm_try_open_encoder(enc, list[i].name, list[i].wire, dst_w, dst_h, fps, bitrate_bps)) {
            opened = true;
            break;
        }
    }
    if (!opened) {
        free(enc);
        return NULL;
    }

    enum AVPixelFormat sw_fmt = enc->uses_vaapi ? AV_PIX_FMT_NV12 : enc->ctx->pix_fmt;
    enc->sw_frame = av_frame_alloc();
    enc->sw_frame->format = sw_fmt;
    enc->sw_frame->width = (int)dst_w;
    enc->sw_frame->height = (int)dst_h;
    if (av_frame_get_buffer(enc->sw_frame, 32) < 0) {
        goto fail;
    }
    if (enc->uses_vaapi) {
        enc->hw_frame = av_frame_alloc();
        if (!enc->hw_frame) {
            goto fail;
        }
    }
    enc->sws = sws_getContext(
        (int)src_w, (int)src_h, AV_PIX_FMT_BGR0,
        (int)dst_w, (int)dst_h, sw_fmt,
        SWS_FAST_BILINEAR, NULL, NULL, NULL);
    enc->pkt = av_packet_alloc();
    if (!enc->sws || !enc->pkt) goto fail;
    return enc;

fail:
    if (enc->sws) sws_freeContext(enc->sws);
    if (enc->pkt) av_packet_free(&enc->pkt);
    if (enc->hw_frame) av_frame_free(&enc->hw_frame);
    if (enc->sw_frame) av_frame_free(&enc->sw_frame);
    if (enc->ctx) avcodec_free_context(&enc->ctx);
    if (enc->hw_dev) av_buffer_unref(&enc->hw_dev);
    free(enc);
    return NULL;
}

uint8_t cm_linux_encoder_codec(CmLinuxEncoder *enc) {
    return enc ? enc->wire_codec : 1;
}

void cm_linux_encoder_name(CmLinuxEncoder *enc, char *out_buf, size_t cap) {
    if (!enc || !out_buf || cap == 0) return;
    snprintf(out_buf, cap, "%s", enc->name);
}

void cm_linux_encoder_set_bitrate(CmLinuxEncoder *enc, uint32_t bps) {
    if (!enc || !enc->ctx) return;
    enc->ctx->bit_rate = (int64_t)bps;
    enc->ctx->rc_max_rate = (int64_t)bps;
}

static bool cm_is_annexb(const uint8_t *buf, size_t len) {
    if (!buf || len < 4) return false;
    return (buf[0] == 0 && buf[1] == 0 && buf[2] == 1)
        || (buf[0] == 0 && buf[1] == 0 && buf[2] == 0 && buf[3] == 1);
}

static bool cm_annexb_has_param_set(const uint8_t *buf, size_t len, uint8_t wire_codec) {
    if (!buf || len < 5) return false;
    size_t i = 0;
    while (i + 4 <= len) {
        size_t sc = 0;
        if (buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 0 && buf[i + 3] == 1) sc = 4;
        else if (buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1) sc = 3;
        if (sc > 0 && i + sc < len) {
            uint8_t b = buf[i + sc];
            if (wire_codec == 2) {
                uint8_t ntype = (b >> 1) & 0x3F;
                if (ntype == 32 || ntype == 33) return true; // HEVC VPS/SPS
            } else if (wire_codec == 1) {
                uint8_t ntype = b & 0x1F;
                if (ntype == 7) return true; // H.264 SPS
            }
            i += sc + 1;
        } else {
            i++;
        }
    }
    return false;
}

// Encodes one BGRA frame. On success, allocates *out_data (free with cm_linux_free) and returns 1.
uint8_t cm_linux_encoder_encode(
    CmLinuxEncoder *enc,
    const uint8_t *bgra,
    uint32_t bgra_stride,
    uint8_t force_idr,
    uint8_t **out_data,
    size_t *out_len,
    uint8_t *out_is_keyframe,
    uint16_t *out_encode_us
) {
    if (!enc || !bgra || !out_data || !out_len) return 0;
    *out_data = NULL;
    *out_len = 0;

    uint64_t t0 = cm_now_us();
    if (av_frame_make_writable(enc->sw_frame) < 0) {
        return 0;
    }
    const uint8_t *src_slices[1] = {bgra};
    int src_strides[1] = {(int)bgra_stride};
    sws_scale(
        enc->sws, src_slices, src_strides, 0, (int)enc->src_h,
        enc->sw_frame->data, enc->sw_frame->linesize);

    AVFrame *send_frame = enc->sw_frame;
    if (enc->uses_vaapi) {
        // Allocate a fresh HW surface from the pool every frame so DPB references are never overwritten.
        av_frame_unref(enc->hw_frame);
        if (av_hwframe_get_buffer(enc->ctx->hw_frames_ctx, enc->hw_frame, 0) < 0) {
            return 0;
        }
        if (av_hwframe_transfer_data(enc->hw_frame, enc->sw_frame, 0) < 0) {
            av_frame_unref(enc->hw_frame);
            return 0;
        }
        send_frame = enc->hw_frame;
    }
    send_frame->pts = enc->pts++;
    send_frame->pict_type = force_idr ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;

    if (avcodec_send_frame(enc->ctx, send_frame) < 0) {
        return 0;
    }
    av_packet_unref(enc->pkt);
    if (avcodec_receive_packet(enc->ctx, enc->pkt) != 0 || enc->pkt->size <= 0) {
        return 0;
    }

    uint64_t dt = cm_now_us() - t0;
    bool is_kf = (enc->pkt->flags & AV_PKT_FLAG_KEY) != 0;
    size_t extra_len = 0;
    if (is_kf && enc->ctx->extradata && enc->ctx->extradata_size >= 4
        && cm_is_annexb(enc->ctx->extradata, (size_t)enc->ctx->extradata_size)
        && !cm_annexb_has_param_set(enc->pkt->data, (size_t)enc->pkt->size, enc->wire_codec)) {
        extra_len = (size_t)enc->ctx->extradata_size;
    }

    size_t total = extra_len + (size_t)enc->pkt->size;
    uint8_t *buf = (uint8_t *)malloc(total);
    if (!buf) {
        av_packet_unref(enc->pkt);
        return 0;
    }
    if (extra_len > 0) {
        memcpy(buf, enc->ctx->extradata, extra_len);
    }
    memcpy(buf + extra_len, enc->pkt->data, (size_t)enc->pkt->size);
    av_packet_unref(enc->pkt);

    *out_data = buf;
    *out_len = total;
    if (out_is_keyframe) *out_is_keyframe = is_kf ? 1 : 0;
    if (out_encode_us) *out_encode_us = (uint16_t)(dt > 65535 ? 65535 : dt);
    return 1;
}

void cm_linux_encoder_destroy(CmLinuxEncoder *enc) {
    if (!enc) return;
    if (enc->sws) sws_freeContext(enc->sws);
    if (enc->pkt) av_packet_free(&enc->pkt);
    if (enc->hw_frame) av_frame_free(&enc->hw_frame);
    if (enc->sw_frame) av_frame_free(&enc->sw_frame);
    if (enc->ctx) avcodec_free_context(&enc->ctx);
    if (enc->hw_dev) av_buffer_unref(&enc->hw_dev);
    free(enc);
}

// ============================================================================
// 3. libavcodec Video Decoder (H.264 / HEVC / AV1 -> BGRA)
// ============================================================================

typedef struct CmLinuxDecoder {
    AVCodecContext *ctx;
    AVFrame *frame;
    AVFrame *sw_frame;
    AVPacket *pkt;
    struct SwsContext *sws;
    AVBufferRef *hw_dev;
    uint8_t *bgra;
    uint32_t bgra_w;
    uint32_t bgra_h;
    int sws_fmt;
    char name[64];
} CmLinuxDecoder;

CmLinuxDecoder *cm_linux_decoder_create(uint8_t wire_codec) {
    av_log_set_level(AV_LOG_ERROR);
    enum AVCodecID cid = AV_CODEC_ID_H264;
    const char *cname = "H.264";
    if (wire_codec == 2) { cid = AV_CODEC_ID_HEVC; cname = "HEVC"; }
    else if (wire_codec == 3) { cid = AV_CODEC_ID_AV1; cname = "AV1"; }

    const AVCodec *codec = avcodec_find_decoder(cid);
    if (!codec) return NULL;

    CmLinuxDecoder *dec = (CmLinuxDecoder *)calloc(1, sizeof(CmLinuxDecoder));
    if (!dec) return NULL;
    dec->ctx = avcodec_alloc_context3(codec);
    if (!dec->ctx) { free(dec); return NULL; }

    dec->ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
    dec->ctx->flags2 |= AV_CODEC_FLAG2_FAST;
    dec->ctx->thread_count = 4;
    dec->ctx->thread_type = FF_THREAD_SLICE;

    // Try VA-API hardware decode if render node is available
    bool has_vaapi = false;
    if (av_hwdevice_ctx_create(&dec->hw_dev, AV_HWDEVICE_TYPE_VAAPI, "/dev/dri/renderD128", NULL, 0) == 0) {
        dec->ctx->hw_device_ctx = av_buffer_ref(dec->hw_dev);
        has_vaapi = true;
    }

    if (avcodec_open2(dec->ctx, codec, NULL) < 0) {
        avcodec_free_context(&dec->ctx);
        if (dec->hw_dev) {
            av_buffer_unref(&dec->hw_dev);
        }
        if (!has_vaapi) {
            free(dec);
            return NULL;
        }
        has_vaapi = false;
        dec->ctx = avcodec_alloc_context3(codec);
        if (!dec->ctx) {
            free(dec);
            return NULL;
        }
        dec->ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
        dec->ctx->flags2 |= AV_CODEC_FLAG2_FAST;
        dec->ctx->thread_count = 4;
        dec->ctx->thread_type = FF_THREAD_SLICE;
        if (avcodec_open2(dec->ctx, codec, NULL) < 0) {
            avcodec_free_context(&dec->ctx);
            free(dec);
            return NULL;
        }
    }

    dec->frame = av_frame_alloc();
    dec->sw_frame = av_frame_alloc();
    dec->pkt = av_packet_alloc();
    if (!dec->frame || !dec->sw_frame || !dec->pkt) {
        if (dec->pkt) av_packet_free(&dec->pkt);
        if (dec->sw_frame) av_frame_free(&dec->sw_frame);
        if (dec->frame) av_frame_free(&dec->frame);
        avcodec_free_context(&dec->ctx);
        if (dec->hw_dev) av_buffer_unref(&dec->hw_dev);
        free(dec);
        return NULL;
    }
    dec->sws_fmt = -1;
    snprintf(dec->name, sizeof(dec->name), "libavcodec %s (%s)", cname, has_vaapi ? "VA-API" : "SW");
    return dec;
}

void cm_linux_decoder_name(CmLinuxDecoder *dec, char *out_buf, size_t cap) {
    if (!dec || !out_buf || cap == 0) return;
    snprintf(out_buf, cap, "%s", dec->name);
}

// Returns pointer to internal BGRA buffer (valid until next decode/destroy), or NULL.
const uint8_t *cm_linux_decoder_decode(
    CmLinuxDecoder *dec,
    const uint8_t *data,
    size_t len,
    uint32_t *out_w,
    uint32_t *out_h,
    uint32_t *out_decode_us
) {
    if (!dec || !data || len == 0) return NULL;
    uint64_t t0 = cm_now_us();

    av_packet_unref(dec->pkt);
    if (av_new_packet(dec->pkt, (int)len) < 0) return NULL;
    memcpy(dec->pkt->data, data, len);

    if (avcodec_send_packet(dec->ctx, dec->pkt) < 0) {
        av_packet_unref(dec->pkt);
        return NULL;
    }
    av_packet_unref(dec->pkt);

    if (avcodec_receive_frame(dec->ctx, dec->frame) != 0) {
        return NULL;
    }

    AVFrame *src = dec->frame;
    if (dec->frame->format == AV_PIX_FMT_VAAPI) {
        av_frame_unref(dec->sw_frame);
        if (av_hwframe_transfer_data(dec->sw_frame, dec->frame, 0) < 0) {
            av_frame_unref(dec->frame);
            return NULL;
        }
        src = dec->sw_frame;
    }

    uint32_t w = (uint32_t)src->width;
    uint32_t h = (uint32_t)src->height;
    if (w == 0 || h == 0) {
        av_frame_unref(dec->frame);
        return NULL;
    }

    if (!dec->sws || !dec->bgra || dec->bgra_w != w || dec->bgra_h != h || dec->sws_fmt != src->format) {
        struct SwsContext *new_sws = sws_getContext(
            (int)w, (int)h, (enum AVPixelFormat)src->format,
            (int)w, (int)h, AV_PIX_FMT_BGRA,
            SWS_FAST_BILINEAR, NULL, NULL, NULL);
        uint8_t *new_bgra = new_sws ? (uint8_t *)malloc((size_t)w * (size_t)h * 4) : NULL;
        if (!new_sws || !new_bgra) {
            if (new_sws) sws_freeContext(new_sws);
            free(new_bgra);
            av_frame_unref(dec->frame);
            return NULL;
        }
        if (dec->sws) sws_freeContext(dec->sws);
        free(dec->bgra);
        dec->sws = new_sws;
        dec->bgra = new_bgra;
        dec->bgra_w = w;
        dec->bgra_h = h;
        dec->sws_fmt = src->format;
    }

    uint8_t *dst_slices[1] = {dec->bgra};
    int dst_strides[1] = {(int)(w * 4)};
    sws_scale(
        dec->sws,
        (const uint8_t * const *)src->data,
        src->linesize,
        0,
        (int)h,
        dst_slices,
        dst_strides);
    av_frame_unref(dec->frame);

    uint64_t dt = cm_now_us() - t0;
    if (out_w) *out_w = w;
    if (out_h) *out_h = h;
    if (out_decode_us) *out_decode_us = (uint32_t)dt;
    return dec->bgra;
}

void cm_linux_decoder_destroy(CmLinuxDecoder *dec) {
    if (!dec) return;
    if (dec->sws) sws_freeContext(dec->sws);
    free(dec->bgra);
    if (dec->pkt) av_packet_free(&dec->pkt);
    if (dec->sw_frame) av_frame_free(&dec->sw_frame);
    if (dec->frame) av_frame_free(&dec->frame);
    if (dec->ctx) avcodec_free_context(&dec->ctx);
    if (dec->hw_dev) av_buffer_unref(&dec->hw_dev);
    free(dec);
}

// ============================================================================
// 4. Ubuntu Screen Capture + Input (Pattern / X11 XShm+XTest / Wayland Portal)
// ============================================================================

typedef struct CmLinuxDisplay {
    int mode; // 0=pattern, 1=x11, 2=wayland
    Display *xdisp;
    Window xroot;
    XImage *ximg;
    XShmSegmentInfo shm;
    bool use_shm;
    int mon_x;
    int mon_y;
    uint32_t width;
    uint32_t height;
    uint8_t monitor_count;
    uint8_t monitor_idx;
    uint8_t *pattern_buf;
    uint32_t pattern_tick;
    uint8_t last_buttons;
    uint8_t pressed_evdev[256];
#ifdef CM_HAVE_WAYLAND_PORTAL
    CmWaylandPortal *wl;
    uint64_t wl_seq;
    uint8_t *wl_last_bgra;
#endif
} CmLinuxDisplay;

static void cm_x11_select_monitor(CmLinuxDisplay *d, uint8_t idx) {
    if (!d->xdisp) return;
    int screen = DefaultScreen(d->xdisp);
    int nmon = 0;
    XRRMonitorInfo *mons = XRRGetMonitors(d->xdisp, d->xroot, True, &nmon);
    if (mons && nmon > 0) {
        d->monitor_count = (uint8_t)(nmon > 16 ? 16 : nmon);
        uint8_t sel = (idx < d->monitor_count) ? idx : 0;
        d->monitor_idx = sel;
        d->mon_x = mons[sel].x;
        d->mon_y = mons[sel].y;
        d->width = (uint32_t)mons[sel].width;
        d->height = (uint32_t)mons[sel].height;
        XRRFreeMonitors(mons);
    } else {
        d->monitor_count = 1;
        d->monitor_idx = 0;
        d->mon_x = 0;
        d->mon_y = 0;
        d->width = (uint32_t)DisplayWidth(d->xdisp, screen);
        d->height = (uint32_t)DisplayHeight(d->xdisp, screen);
    }

    if (d->ximg) {
        if (d->use_shm) {
            XShmDetach(d->xdisp, &d->shm);
            XDestroyImage(d->ximg);
            shmdt(d->shm.shmaddr);
        } else {
            XDestroyImage(d->ximg);
        }
        d->ximg = NULL;
        d->use_shm = false;
    }

    if (XShmQueryExtension(d->xdisp)) {
        memset(&d->shm, 0, sizeof(d->shm));
        XImage *img = XShmCreateImage(
            d->xdisp,
            DefaultVisual(d->xdisp, screen),
            (unsigned int)DefaultDepth(d->xdisp, screen),
            ZPixmap,
            NULL,
            &d->shm,
            d->width,
            d->height);
        if (img) {
            d->shm.shmid = shmget(IPC_PRIVATE, (size_t)img->bytes_per_line * (size_t)img->height, IPC_CREAT | 0600);
            if (d->shm.shmid >= 0) {
                d->shm.shmaddr = img->data = (char *)shmat(d->shm.shmid, NULL, 0);
                d->shm.readOnly = False;
                shmctl(d->shm.shmid, IPC_RMID, NULL);
                if (d->shm.shmaddr != (char *)-1 && XShmAttach(d->xdisp, &d->shm)) {
                    XSync(d->xdisp, False);
                    d->ximg = img;
                    d->use_shm = true;
                    return;
                }
                if (d->shm.shmaddr != (char *)-1) shmdt(d->shm.shmaddr);
            }
            XDestroyImage(img);
        }
    }
}

CmLinuxDisplay *cm_linux_display_open(
    uint8_t monitor_idx,
    uint8_t force_pattern,
    uint8_t force_x11,
    char *err_buf,
    size_t err_cap
) {
    CmLinuxDisplay *d = (CmLinuxDisplay *)calloc(1, sizeof(CmLinuxDisplay));
    if (!d) return NULL;

    if (force_pattern) {
        d->mode = 0;
        d->width = 1280;
        d->height = 720;
        d->monitor_count = 1;
        d->monitor_idx = 0;
        d->pattern_buf = (uint8_t *)malloc((size_t)d->width * (size_t)d->height * 4);
        if (!d->pattern_buf) {
            snprintf(err_buf, err_cap, "OOM allocating test pattern buffer");
            free(d);
            return NULL;
        }
        return d;
    }

#ifdef CM_HAVE_WAYLAND_PORTAL
    const char *wl_disp = getenv("WAYLAND_DISPLAY");
    const char *sess_type = getenv("XDG_SESSION_TYPE");
    bool is_wayland = !force_x11
        && ((wl_disp && wl_disp[0]) || (sess_type && strcmp(sess_type, "wayland") == 0));
    if (is_wayland) {
        char wl_err[256] = {0};
        CmWaylandPortal *wl = cm_wayland_portal_open(wl_err, sizeof(wl_err));
        if (wl) {
            d->mode = 2;
            d->wl = wl;
            d->monitor_count = 1;
            d->monitor_idx = 0;
            uint8_t *probe = NULL;
            uint32_t pw = 1920, ph = 1080;
            cm_wayland_portal_grab(wl, &probe, &pw, &ph, &d->wl_seq);
            free(probe);
            d->width = pw > 0 ? pw : 1920;
            d->height = ph > 0 ? ph : 1080;
            return d;
        }
        fprintf(stderr, "[linux-host] Wayland portal unavailable (%s); attempting X11 fallback...\n", wl_err);
    }
#endif

    cm_x11_ensure_init();
    Display *xdisp = XOpenDisplay(NULL);
    if (xdisp) {
        d->mode = 1;
        d->xdisp = xdisp;
        d->xroot = DefaultRootWindow(xdisp);
        cm_x11_select_monitor(d, monitor_idx);
        return d;
    }

    snprintf(err_buf, err_cap, "No X11 or Wayland display available (use --pattern for headless test)");
    free(d);
    return NULL;
}

void cm_linux_display_info(
    CmLinuxDisplay *d,
    uint32_t *out_w,
    uint32_t *out_h,
    uint8_t *out_mon_count,
    uint8_t *out_mon_idx,
    int *out_mode
) {
    if (!d) return;
    if (out_w) *out_w = d->width;
    if (out_h) *out_h = d->height;
    if (out_mon_count) *out_mon_count = d->monitor_count;
    if (out_mon_idx) *out_mon_idx = d->monitor_idx;
    if (out_mode) *out_mode = d->mode;
}

void cm_linux_display_switch_monitor(CmLinuxDisplay *d, uint8_t idx) {
    if (!d || d->mode != 1) return;
    if (idx != d->monitor_idx && idx < d->monitor_count) {
        cm_x11_select_monitor(d, idx);
    }
}

// Captures one BGRA frame. Returns pointer valid until next capture/destroy, and stride in *out_stride.
const uint8_t *cm_linux_display_capture(
    CmLinuxDisplay *d,
    uint32_t *out_w,
    uint32_t *out_h,
    uint32_t *out_stride
) {
    if (!d) return NULL;
    if (d->mode == 0) {
        uint32_t w = d->width, h = d->height;
        uint32_t t = d->pattern_tick++;
        uint32_t bar_x = (t * 14) % w;
        for (uint32_t y = 0; y < h; y++) {
            uint8_t *row = d->pattern_buf + (size_t)y * w * 4;
            uint8_t g = (uint8_t)((y * 255) / h);
            for (uint32_t x = 0; x < w; x++) {
                bool bar = (x >= bar_x && x < bar_x + 48);
                row[x * 4 + 0] = bar ? 255 : (uint8_t)((x * 255) / w); // B
                row[x * 4 + 1] = bar ? 240 : g;                        // G
                row[x * 4 + 2] = bar ? 90 : (uint8_t)((t * 3) & 0xFF); // R
                row[x * 4 + 3] = 255;                                  // A
            }
        }
        *out_w = w;
        *out_h = h;
        *out_stride = w * 4;
        return d->pattern_buf;
    }

#ifdef CM_HAVE_WAYLAND_PORTAL
    if (d->mode == 2 && d->wl) {
        uint8_t *fresh = NULL;
        uint32_t fw = 0, fh = 0;
        cm_wayland_portal_grab(d->wl, &fresh, &fw, &fh, &d->wl_seq);
        if (fresh && fw > 0 && fh > 0) {
            free(d->wl_last_bgra);
            d->wl_last_bgra = fresh;
            d->width = fw;
            d->height = fh;
        }
        if (d->wl_last_bgra) {
            *out_w = d->width;
            *out_h = d->height;
            *out_stride = d->width * 4;
            return d->wl_last_bgra;
        }
        return NULL;
    }
#endif

    if (d->mode == 1 && d->xdisp) {
        if (d->use_shm && d->ximg) {
            if (XShmGetImage(d->xdisp, d->xroot, d->ximg, d->mon_x, d->mon_y, AllPlanes)) {
                *out_w = d->width;
                *out_h = d->height;
                *out_stride = (uint32_t)d->ximg->bytes_per_line;
                return (const uint8_t *)d->ximg->data;
            }
            // Detach SHM cleanly before falling back to XGetImage so d->use_shm stays accurate.
            XShmDetach(d->xdisp, &d->shm);
            XDestroyImage(d->ximg);
            shmdt(d->shm.shmaddr);
            d->ximg = NULL;
            d->use_shm = false;
        }
        if (d->ximg) {
            XDestroyImage(d->ximg);
            d->ximg = NULL;
        }
        XImage *img = XGetImage(d->xdisp, d->xroot, d->mon_x, d->mon_y, d->width, d->height, AllPlanes, ZPixmap);
        if (img) {
            d->ximg = img;
            *out_w = d->width;
            *out_h = d->height;
            *out_stride = (uint32_t)img->bytes_per_line;
            return (const uint8_t *)img->data;
        }
    }
    return NULL;
}

// Translates PS/2 Set 1 scancode (+ extended bit) / Windows VK into Linux evdev keycode.
// (X11 keycode = evdev + 8; Wayland portal takes evdev directly!)
static int cm_wire_to_evdev(uint16_t sc, uint16_t vk, bool ext) {
    if (ext) {
        switch (sc) {
            case 0x1C: return 96;  // KEY_KPENTER
            case 0x1D: return 97;  // KEY_RIGHTCTRL
            case 0x35: return 98;  // KEY_KPSLASH
            case 0x38: return 100; // KEY_RIGHTALT
            case 0x47: return 102; // KEY_HOME
            case 0x48: return 103; // KEY_UP
            case 0x49: return 104; // KEY_PAGEUP
            case 0x4B: return 105; // KEY_LEFT
            case 0x4D: return 106; // KEY_RIGHT
            case 0x4F: return 107; // KEY_END
            case 0x50: return 108; // KEY_DOWN
            case 0x51: return 109; // KEY_PAGEDOWN
            case 0x52: return 110; // KEY_INSERT
            case 0x53: return 111; // KEY_DELETE
            case 0x5B: return 125; // KEY_LEFTMETA (Super)
            case 0x5C: return 126; // KEY_RIGHTMETA
            case 0x5D: return 127; // KEY_COMPOSE
            default: break;
        }
    }
    // Standard PS/2 Set 1 scancodes 0x01..0x58 map 1:1 to Linux evdev!
    if (sc >= 0x01 && sc <= 0x58) {
        return (int)sc;
    }
    // Fallback by Windows VK
    switch (vk) {
        case 0x08: return 14;  // Backspace
        case 0x09: return 15;  // Tab
        case 0x0D: return 28;  // Enter
        case 0x15: return 122; // KEY_HANGEUL (Korean Hangul toggle)
        case 0x19: return 123; // KEY_HANJA (Korean Hanja)
        case 0x1B: return 1;   // Esc
        case 0x20: return 57;  // Space
        case 0x5B: return 125; // Super
        case 0x5C: return 126;
        default: return -1;
    }
}

void cm_linux_input_mouse(
    CmLinuxDisplay *d,
    uint16_t x_norm,
    uint16_t y_norm,
    uint8_t buttons,
    int16_t wheel_v,
    int16_t wheel_h
) {
    if (!d || d->mode == 0) return;

    double px = ((double)x_norm / 65535.0) * (double)(d->width > 1 ? d->width - 1 : 1);
    double py = ((double)y_norm / 65535.0) * (double)(d->height > 1 ? d->height - 1 : 1);

#ifdef CM_HAVE_WAYLAND_PORTAL
    if (d->mode == 2 && d->wl) {
        cm_wayland_portal_mouse_abs(d->wl, px, py);
        // BTN_LEFT=272, BTN_RIGHT=273, BTN_MIDDLE=274
        static const struct { uint8_t mask; int32_t btn; } bmap[3] = {
            {1, 272}, {2, 273}, {4, 274}
        };
        for (int i = 0; i < 3; i++) {
            bool was = (d->last_buttons & bmap[i].mask) != 0;
            bool now = (buttons & bmap[i].mask) != 0;
            if (was != now) {
                cm_wayland_portal_mouse_btn(d->wl, bmap[i].btn, now ? 1 : 0);
            }
        }
        d->last_buttons = buttons;
        if (wheel_v != 0) {
            int32_t steps = -(wheel_v / 120);
            if (steps == 0) steps = (wheel_v > 0) ? -1 : 1;
            cm_wayland_portal_mouse_axis(d->wl, 0, steps);
        }
        if (wheel_h != 0) {
            int32_t steps = (wheel_h / 120);
            if (steps == 0) steps = (wheel_h > 0) ? 1 : -1;
            cm_wayland_portal_mouse_axis(d->wl, 1, steps);
        }
        return;
    }
#endif

    if (d->mode == 1 && d->xdisp) {
        int tx = d->mon_x + (int)llround(px);
        int ty = d->mon_y + (int)llround(py);
        XTestFakeMotionEvent(d->xdisp, -1, tx, ty, CurrentTime);
        // X11 buttons: 1=Left, 2=Middle, 3=Right
        static const struct { uint8_t mask; unsigned int xbtn; } xmap[3] = {
            {1, 1}, {2, 3}, {4, 2}
        };
        for (int i = 0; i < 3; i++) {
            bool was = (d->last_buttons & xmap[i].mask) != 0;
            bool now = (buttons & xmap[i].mask) != 0;
            if (was != now) {
                XTestFakeButtonEvent(d->xdisp, xmap[i].xbtn, now ? True : False, CurrentTime);
            }
        }
        d->last_buttons = buttons;
        if (wheel_v != 0) {
            unsigned int btn = wheel_v > 0 ? 4 : 5;
            int steps = abs((int)wheel_v) / 120;
            if (steps < 1) steps = 1;
            if (steps > 8) steps = 8;
            for (int i = 0; i < steps; i++) {
                XTestFakeButtonEvent(d->xdisp, btn, True, CurrentTime);
                XTestFakeButtonEvent(d->xdisp, btn, False, CurrentTime);
            }
        }
        if (wheel_h != 0) {
            unsigned int btn = wheel_h > 0 ? 7 : 6;
            int steps = abs((int)wheel_h) / 120;
            if (steps < 1) steps = 1;
            if (steps > 8) steps = 8;
            for (int i = 0; i < steps; i++) {
                XTestFakeButtonEvent(d->xdisp, btn, True, CurrentTime);
                XTestFakeButtonEvent(d->xdisp, btn, False, CurrentTime);
            }
        }
        XFlush(d->xdisp);
    }
}

void cm_linux_input_key(CmLinuxDisplay *d, uint8_t flags, uint16_t scancode, uint16_t vk) {
    if (!d || d->mode == 0) return;
    bool down = (flags & 1) != 0;
    bool ext = (flags & 2) != 0;
    int evdev = cm_wire_to_evdev(scancode, vk, ext);
    if (evdev <= 0 || evdev >= 256) return;

    d->pressed_evdev[evdev] = down ? 1 : 0;

#ifdef CM_HAVE_WAYLAND_PORTAL
    if (d->mode == 2 && d->wl) {
        cm_wayland_portal_key(d->wl, evdev, down ? 1 : 0);
        return;
    }
#endif
    if (d->mode == 1 && d->xdisp) {
        XTestFakeKeyEvent(d->xdisp, (unsigned int)(evdev + 8), down ? True : False, CurrentTime);
        XFlush(d->xdisp);
    }
}

void cm_linux_input_release_all(CmLinuxDisplay *d) {
    if (!d || d->mode == 0) return;
    if (d->last_buttons != 0) {
        // Release held mouse buttons in-place WITHOUT warping the cursor to (0, 0).
#ifdef CM_HAVE_WAYLAND_PORTAL
        if (d->mode == 2 && d->wl) {
            static const struct { uint8_t mask; int32_t btn; } bmap[3] = {
                {1, 272}, {2, 273}, {4, 274}
            };
            for (int i = 0; i < 3; i++) {
                if (d->last_buttons & bmap[i].mask) {
                    cm_wayland_portal_mouse_btn(d->wl, bmap[i].btn, 0);
                }
            }
        }
#endif
        if (d->mode == 1 && d->xdisp) {
            static const struct { uint8_t mask; unsigned int xbtn; } xmap[3] = {
                {1, 1}, {2, 3}, {4, 2}
            };
            for (int i = 0; i < 3; i++) {
                if (d->last_buttons & xmap[i].mask) {
                    XTestFakeButtonEvent(d->xdisp, xmap[i].xbtn, False, CurrentTime);
                }
            }
        }
        d->last_buttons = 0;
    }
    for (int k = 1; k < 256; k++) {
        if (d->pressed_evdev[k]) {
            d->pressed_evdev[k] = 0;
#ifdef CM_HAVE_WAYLAND_PORTAL
            if (d->mode == 2 && d->wl) {
                cm_wayland_portal_key(d->wl, k, 0);
            }
#endif
            if (d->mode == 1 && d->xdisp) {
                XTestFakeKeyEvent(d->xdisp, (unsigned int)(k + 8), False, CurrentTime);
            }
        }
    }
    if (d->mode == 1 && d->xdisp) XFlush(d->xdisp);
}

void cm_linux_display_close(CmLinuxDisplay *d) {
    if (!d) return;
    cm_linux_input_release_all(d);
#ifdef CM_HAVE_WAYLAND_PORTAL
    if (d->wl) cm_wayland_portal_close(d->wl);
    free(d->wl_last_bgra);
#endif
    if (d->ximg && d->xdisp) {
        if (d->use_shm) {
            XShmDetach(d->xdisp, &d->shm);
            XDestroyImage(d->ximg);
            shmdt(d->shm.shmaddr);
        } else {
            XDestroyImage(d->ximg);
        }
    }
    if (d->xdisp) XCloseDisplay(d->xdisp);
    free(d->pattern_buf);
    free(d);
}

// ============================================================================
// 5. PulseAudio / PipeWire-Pulse 48 kHz Stereo Audio Capture & Playback
// ============================================================================
//
// Capture uses async `libpulse` (`pa_threaded_mainloop` + `pa_stream`) with a
// timed condition wait so session shutdown NEVER deadlocks when the audio sink
// is idle/suspended (which would block `pa_simple_read` indefinitely).

#define CM_PA_CAP_RING_SAMPLES (480 * 24) // 120ms stereo @ 48 kHz

typedef struct CmLinuxAudioCapture {
    pa_threaded_mainloop *ml;
    pa_context *ctx;
    pa_stream *stream;
    pthread_mutex_t lock;
    pthread_cond_t cond;
    int16_t ring[CM_PA_CAP_RING_SAMPLES];
    size_t rd;
    size_t wr;
    size_t count;
    bool failed;
    bool closed;
} CmLinuxAudioCapture;

static void cm_pa_ctx_state_cb(pa_context *c, void *userdata) {
    CmLinuxAudioCapture *cap = (CmLinuxAudioCapture *)userdata;
    pa_context_state_t st = pa_context_get_state(c);
    if (st == PA_CONTEXT_FAILED || st == PA_CONTEXT_TERMINATED) {
        pthread_mutex_lock(&cap->lock);
        cap->failed = true;
        pthread_cond_broadcast(&cap->cond);
        pthread_mutex_unlock(&cap->lock);
    }
    pa_threaded_mainloop_signal(cap->ml, 0);
}

static void cm_pa_stream_state_cb(pa_stream *s, void *userdata) {
    CmLinuxAudioCapture *cap = (CmLinuxAudioCapture *)userdata;
    pa_stream_state_t st = pa_stream_get_state(s);
    if (st == PA_STREAM_FAILED || st == PA_STREAM_TERMINATED) {
        pthread_mutex_lock(&cap->lock);
        cap->failed = true;
        pthread_cond_broadcast(&cap->cond);
        pthread_mutex_unlock(&cap->lock);
    }
    pa_threaded_mainloop_signal(cap->ml, 0);
}

static void cm_pa_stream_read_cb(pa_stream *s, size_t nbytes, void *userdata) {
    (void)nbytes;
    CmLinuxAudioCapture *cap = (CmLinuxAudioCapture *)userdata;
    while (pa_stream_readable_size(s) > 0) {
        const void *data = NULL;
        size_t len = 0;
        if (pa_stream_peek(s, &data, &len) < 0 || len == 0) {
            break;
        }
        size_t n_i16 = len / sizeof(int16_t);
        if (data && n_i16 > 0) {
            const int16_t *src = (const int16_t *)data;
            pthread_mutex_lock(&cap->lock);
            for (size_t i = 0; i < n_i16; i++) {
                if (cap->count == CM_PA_CAP_RING_SAMPLES) {
                    cap->rd = (cap->rd + 1) % CM_PA_CAP_RING_SAMPLES;
                    cap->count--;
                }
                cap->ring[cap->wr] = src[i];
                cap->wr = (cap->wr + 1) % CM_PA_CAP_RING_SAMPLES;
                cap->count++;
            }
            pthread_cond_signal(&cap->cond);
            pthread_mutex_unlock(&cap->lock);
        }
        pa_stream_drop(s);
    }
}

CmLinuxAudioCapture *cm_linux_audio_capture_open(void) {
    CmLinuxAudioCapture *cap = (CmLinuxAudioCapture *)calloc(1, sizeof(CmLinuxAudioCapture));
    if (!cap) return NULL;
    pthread_mutex_init(&cap->lock, NULL);
    pthread_condattr_t cattr;
    pthread_condattr_init(&cattr);
    pthread_condattr_setclock(&cattr, CLOCK_MONOTONIC);
    pthread_cond_init(&cap->cond, &cattr);
    pthread_condattr_destroy(&cattr);

    cap->ml = pa_threaded_mainloop_new();
    if (!cap->ml) goto fail;
    cap->ctx = pa_context_new(pa_threaded_mainloop_get_api(cap->ml), "Computer Mirror Host");
    if (!cap->ctx) goto fail;
    pa_context_set_state_callback(cap->ctx, cm_pa_ctx_state_cb, cap);

    if (pa_context_connect(cap->ctx, NULL, PA_CONTEXT_NOFLAGS, NULL) < 0) goto fail;
    if (pa_threaded_mainloop_start(cap->ml) < 0) goto fail;

    pa_threaded_mainloop_lock(cap->ml);
    while (true) {
        pa_context_state_t st = pa_context_get_state(cap->ctx);
        if (st == PA_CONTEXT_READY) break;
        if (!PA_CONTEXT_IS_GOOD(st)) {
            pa_threaded_mainloop_unlock(cap->ml);
            goto fail_started;
        }
        pa_threaded_mainloop_wait(cap->ml);
    }

    static const pa_sample_spec ss = {
        .format = PA_SAMPLE_S16LE,
        .rate = 48000,
        .channels = 2,
    };
    cap->stream = pa_stream_new(cap->ctx, "System Audio Loopback", &ss, NULL);
    if (!cap->stream) {
        pa_threaded_mainloop_unlock(cap->ml);
        goto fail_started;
    }
    pa_stream_set_state_callback(cap->stream, cm_pa_stream_state_cb, cap);
    pa_stream_set_read_callback(cap->stream, cm_pa_stream_read_cb, cap);

    pa_buffer_attr attr = {
        .maxlength = (uint32_t)-1,
        .tlength = (uint32_t)-1,
        .prebuf = (uint32_t)-1,
        .minreq = (uint32_t)-1,
        .fragsize = 960, // 5ms stereo @ 48 kHz
    };
    if (pa_stream_connect_record(
            cap->stream,
            "@DEFAULT_MONITOR@",
            &attr,
            PA_STREAM_ADJUST_LATENCY) < 0) {
        pa_threaded_mainloop_unlock(cap->ml);
        goto fail_started;
    }
    while (true) {
        pa_stream_state_t st = pa_stream_get_state(cap->stream);
        if (st == PA_STREAM_READY) break;
        if (!PA_STREAM_IS_GOOD(st)) {
            pa_threaded_mainloop_unlock(cap->ml);
            goto fail_started;
        }
        pa_threaded_mainloop_wait(cap->ml);
    }
    pa_threaded_mainloop_unlock(cap->ml);
    return cap;

fail_started:
    pa_threaded_mainloop_lock(cap->ml);
    if (cap->stream) {
        pa_stream_disconnect(cap->stream);
        pa_stream_unref(cap->stream);
        cap->stream = NULL;
    }
    if (cap->ctx) {
        pa_context_disconnect(cap->ctx);
        pa_context_unref(cap->ctx);
        cap->ctx = NULL;
    }
    pa_threaded_mainloop_unlock(cap->ml);
    pa_threaded_mainloop_stop(cap->ml);
fail:
    if (cap->ctx) pa_context_unref(cap->ctx);
    if (cap->ml) pa_threaded_mainloop_free(cap->ml);
    pthread_cond_destroy(&cap->cond);
    pthread_mutex_destroy(&cap->lock);
    free(cap);
    return NULL;
}

// Returns >0 sample count read, 0 on timeout (sink silent/idle), or -1 on stream failure.
int cm_linux_audio_capture_read(
    CmLinuxAudioCapture *cap,
    int16_t *dst,
    size_t samples,
    uint32_t timeout_ms
) {
    if (!cap || !dst || samples == 0) return -1;
    struct timespec dl;
    clock_gettime(CLOCK_MONOTONIC, &dl);
    dl.tv_sec += (time_t)(timeout_ms / 1000);
    dl.tv_nsec += (long)(timeout_ms % 1000) * 1000000L;
    if (dl.tv_nsec >= 1000000000L) {
        dl.tv_sec += 1;
        dl.tv_nsec -= 1000000000L;
    }

    pthread_mutex_lock(&cap->lock);
    while (cap->count < samples && !cap->failed && !cap->closed) {
        int rc = pthread_cond_timedwait(&cap->cond, &cap->lock, &dl);
        if (rc == ETIMEDOUT) {
            break;
        }
    }
    if (cap->failed || cap->closed) {
        pthread_mutex_unlock(&cap->lock);
        return -1;
    }
    if (cap->count < samples) {
        pthread_mutex_unlock(&cap->lock);
        return 0; // timed out without enough samples
    }
    for (size_t i = 0; i < samples; i++) {
        dst[i] = cap->ring[cap->rd];
        cap->rd = (cap->rd + 1) % CM_PA_CAP_RING_SAMPLES;
    }
    cap->count -= samples;
    pthread_mutex_unlock(&cap->lock);
    return (int)samples;
}

void cm_linux_audio_capture_close(CmLinuxAudioCapture *cap) {
    if (!cap) return;
    pthread_mutex_lock(&cap->lock);
    cap->closed = true;
    pthread_cond_broadcast(&cap->cond);
    pthread_mutex_unlock(&cap->lock);

    if (cap->ml) {
        pa_threaded_mainloop_lock(cap->ml);
        if (cap->stream) {
            pa_stream_set_read_callback(cap->stream, NULL, NULL);
            pa_stream_set_state_callback(cap->stream, NULL, NULL);
            pa_stream_disconnect(cap->stream);
            pa_stream_unref(cap->stream);
            cap->stream = NULL;
        }
        if (cap->ctx) {
            pa_context_set_state_callback(cap->ctx, NULL, NULL);
            pa_context_disconnect(cap->ctx);
            pa_context_unref(cap->ctx);
            cap->ctx = NULL;
        }
        pa_threaded_mainloop_unlock(cap->ml);
        pa_threaded_mainloop_stop(cap->ml);
        pa_threaded_mainloop_free(cap->ml);
    }
    pthread_cond_destroy(&cap->cond);
    pthread_mutex_destroy(&cap->lock);
    free(cap);
}

pa_simple *cm_linux_audio_player_open(void) {
    static const pa_sample_spec ss = {
        .format = PA_SAMPLE_S16LE,
        .rate = 48000,
        .channels = 2,
    };
    pa_buffer_attr attr = {
        .maxlength = 48000 * 4 / 10, // 100ms cap
        .tlength = 1920,             // 10ms target latency
        .prebuf = 960,
        .minreq = 480,
        .fragsize = (uint32_t)-1,
    };
    int err = 0;
    return pa_simple_new(
        NULL, "Computer Mirror Viewer", PA_STREAM_PLAYBACK,
        NULL, "Remote Desktop Audio", &ss, NULL, &attr, &err);
}

int cm_linux_audio_player_write(pa_simple *pa, const int16_t *samples, size_t count) {
    if (!pa || !samples || count == 0) return -1;
    int err = 0;
    return pa_simple_write(pa, samples, count * sizeof(int16_t), &err);
}

void cm_linux_audio_player_close(pa_simple *pa) {
    if (!pa) return;
    int err = 0;
    pa_simple_flush(pa, &err);
    pa_simple_free(pa);
}

// ============================================================================
// 6. Native SDL2 Viewer Window (Wayland & X11, Input, Drag & Drop, Clipboard)
// ============================================================================

typedef struct CmLinuxViewerCallbacks {
    void *ctx;
    void (*on_mouse)(void *ctx, uint16_t x_norm, uint16_t y_norm, uint8_t buttons, int16_t wv, int16_t wh);
    void (*on_key)(void *ctx, uint8_t flags, uint16_t scancode, uint16_t vk);
    void (*on_release_all)(void *ctx);
    void (*on_action)(void *ctx, uint32_t action_id);
    void (*on_drop_file)(void *ctx, const char *path);
    void (*on_clipboard_text)(void *ctx, const char *utf8);
} CmLinuxViewerCallbacks;

#define CM_LIN_ACT_TOGGLE_CONTROL      1
#define CM_LIN_ACT_TOGGLE_AUDIO        2
#define CM_LIN_ACT_TOGGLE_HUD          3
#define CM_LIN_ACT_SWITCH_MONITOR      4
#define CM_LIN_ACT_UPLOAD_FILES        5
#define CM_LIN_ACT_TOGGLE_FULLSCR      7
#define CM_LIN_ACT_SWITCH_HOST_TOGGLE  100
#define CM_LIN_ACT_SWITCH_HOST_PREV    101
#define CM_LIN_ACT_SWITCH_HOST_NEXT    102
#define CM_LIN_ACT_SWITCH_HOST_BASE    200

typedef struct CmLinuxViewerWin {
    SDL_Window *win;
    SDL_Renderer *ren;
    SDL_Texture *tex;
    uint32_t tex_w;
    uint32_t tex_h;
    bool fullscreen;
    bool has_multi_hosts;
    uint8_t buttons;
    uint8_t suppressed_sc[SDL_NUM_SCANCODES];
    SDL_Rect dst_rect;
    CmLinuxViewerCallbacks cbs;
} CmLinuxViewerWin;

static bool cm_sdl_scancode_to_wire(SDL_Scancode s, uint16_t *sc, uint16_t *vk, uint8_t *ext) {
    *ext = 0;
    // Letters A..Z
    if (s >= SDL_SCANCODE_A && s <= SDL_SCANCODE_Z) {
        static const uint16_t ps2[26] = {
            0x1E,0x30,0x2E,0x20,0x12,0x21,0x22,0x23,0x17,0x24,0x25,0x26,0x32,
            0x31,0x18,0x19,0x10,0x13,0x1F,0x14,0x16,0x2F,0x11,0x2D,0x15,0x2C
        };
        int idx = (int)(s - SDL_SCANCODE_A);
        *sc = ps2[idx];
        *vk = (uint16_t)('A' + idx);
        return true;
    }
    if (s >= SDL_SCANCODE_1 && s <= SDL_SCANCODE_9) {
        int idx = (int)(s - SDL_SCANCODE_1);
        *sc = (uint16_t)(0x02 + idx);
        *vk = (uint16_t)('1' + idx);
        return true;
    }
    switch (s) {
        case SDL_SCANCODE_0: *sc = 0x0B; *vk = '0'; return true;
        case SDL_SCANCODE_RETURN: *sc = 0x1C; *vk = 0x0D; return true;
        case SDL_SCANCODE_ESCAPE: *sc = 0x01; *vk = 0x1B; return true;
        case SDL_SCANCODE_BACKSPACE: *sc = 0x0E; *vk = 0x08; return true;
        case SDL_SCANCODE_TAB: *sc = 0x0F; *vk = 0x09; return true;
        case SDL_SCANCODE_SPACE: *sc = 0x39; *vk = 0x20; return true;
        case SDL_SCANCODE_MINUS: *sc = 0x0C; *vk = 0xBD; return true;
        case SDL_SCANCODE_EQUALS: *sc = 0x0D; *vk = 0xBB; return true;
        case SDL_SCANCODE_LEFTBRACKET: *sc = 0x1A; *vk = 0xDB; return true;
        case SDL_SCANCODE_RIGHTBRACKET: *sc = 0x1B; *vk = 0xDD; return true;
        case SDL_SCANCODE_BACKSLASH: *sc = 0x2B; *vk = 0xDC; return true;
        case SDL_SCANCODE_SEMICOLON: *sc = 0x27; *vk = 0xBA; return true;
        case SDL_SCANCODE_APOSTROPHE: *sc = 0x28; *vk = 0xDE; return true;
        case SDL_SCANCODE_GRAVE: *sc = 0x29; *vk = 0xC0; return true;
        case SDL_SCANCODE_COMMA: *sc = 0x33; *vk = 0xBC; return true;
        case SDL_SCANCODE_PERIOD: *sc = 0x34; *vk = 0xBE; return true;
        case SDL_SCANCODE_SLASH: *sc = 0x35; *vk = 0xBF; return true;
        case SDL_SCANCODE_CAPSLOCK: *sc = 0x3A; *vk = 0x14; return true;
        case SDL_SCANCODE_F1:  *sc = 0x3B; *vk = 0x70; return true;
        case SDL_SCANCODE_F2:  *sc = 0x3C; *vk = 0x71; return true;
        case SDL_SCANCODE_F3:  *sc = 0x3D; *vk = 0x72; return true;
        case SDL_SCANCODE_F4:  *sc = 0x3E; *vk = 0x73; return true;
        case SDL_SCANCODE_F5:  *sc = 0x3F; *vk = 0x74; return true;
        case SDL_SCANCODE_F6:  *sc = 0x40; *vk = 0x75; return true;
        case SDL_SCANCODE_F7:  *sc = 0x41; *vk = 0x76; return true;
        case SDL_SCANCODE_F8:  *sc = 0x42; *vk = 0x77; return true;
        case SDL_SCANCODE_F9:  *sc = 0x43; *vk = 0x78; return true;
        case SDL_SCANCODE_F10: *sc = 0x44; *vk = 0x79; return true;
        case SDL_SCANCODE_F11: *sc = 0x57; *vk = 0x7A; return true;
        case SDL_SCANCODE_F12: *sc = 0x58; *vk = 0x7B; return true;
        case SDL_SCANCODE_INSERT:   *sc = 0x52; *vk = 0x2D; *ext = 1; return true;
        case SDL_SCANCODE_HOME:     *sc = 0x47; *vk = 0x24; *ext = 1; return true;
        case SDL_SCANCODE_PAGEUP:   *sc = 0x49; *vk = 0x21; *ext = 1; return true;
        case SDL_SCANCODE_DELETE:   *sc = 0x53; *vk = 0x2E; *ext = 1; return true;
        case SDL_SCANCODE_END:      *sc = 0x4F; *vk = 0x23; *ext = 1; return true;
        case SDL_SCANCODE_PAGEDOWN: *sc = 0x51; *vk = 0x22; *ext = 1; return true;
        case SDL_SCANCODE_RIGHT:    *sc = 0x4D; *vk = 0x27; *ext = 1; return true;
        case SDL_SCANCODE_LEFT:     *sc = 0x4B; *vk = 0x25; *ext = 1; return true;
        case SDL_SCANCODE_DOWN:     *sc = 0x50; *vk = 0x28; *ext = 1; return true;
        case SDL_SCANCODE_UP:       *sc = 0x48; *vk = 0x26; *ext = 1; return true;
        case SDL_SCANCODE_LCTRL:    *sc = 0x1D; *vk = 0xA2; return true;
        case SDL_SCANCODE_LSHIFT:   *sc = 0x2A; *vk = 0xA0; return true;
        case SDL_SCANCODE_LALT:     *sc = 0x38; *vk = 0xA4; return true;
        case SDL_SCANCODE_LGUI:     *sc = 0x5B; *vk = 0x5B; *ext = 1; return true;
        case SDL_SCANCODE_RCTRL:    *sc = 0x1D; *vk = 0xA3; *ext = 1; return true;
        case SDL_SCANCODE_RSHIFT:   *sc = 0x36; *vk = 0xA1; return true;
        case SDL_SCANCODE_RALT:     *sc = 0x38; *vk = 0xA5; *ext = 1; return true;
        case SDL_SCANCODE_RGUI:     *sc = 0x5C; *vk = 0x5C; *ext = 1; return true;
        default: return false;
    }
}

CmLinuxViewerWin *cm_linux_viewer_open(
    const char *title,
    CmLinuxViewerCallbacks cbs,
    uint8_t has_multi_hosts,
    uint8_t use_rect,
    int32_t rx,
    int32_t ry,
    int32_t rw,
    int32_t rh,
    uint8_t start_fullscreen
) {
    SDL_SetHint(SDL_HINT_RENDER_SCALE_QUALITY, "1");
    if (SDL_Init(SDL_INIT_VIDEO | SDL_INIT_EVENTS) != 0) {
        return NULL;
    }
    int wx = (use_rect && rw >= 480 && rh >= 320) ? rx : SDL_WINDOWPOS_CENTERED;
    int wy = (use_rect && rw >= 480 && rh >= 320) ? ry : SDL_WINDOWPOS_CENTERED;
    int ww = (use_rect && rw >= 480 && rh >= 320) ? rw : 1280;
    int wh = (use_rect && rw >= 480 && rh >= 320) ? rh : 760;
    Uint32 wflags = SDL_WINDOW_RESIZABLE | SDL_WINDOW_ALLOW_HIGHDPI;
    if (start_fullscreen) {
        wflags |= SDL_WINDOW_FULLSCREEN_DESKTOP;
    }
    SDL_Window *win = SDL_CreateWindow(
        title ? title : "Computer Mirror v2",
        wx,
        wy,
        ww,
        wh,
        wflags);
    if (!win) {
        SDL_Quit();
        return NULL;
    }
    SDL_Renderer *ren = SDL_CreateRenderer(win, -1, SDL_RENDERER_ACCELERATED);
    if (!ren) {
        ren = SDL_CreateRenderer(win, -1, SDL_RENDERER_SOFTWARE);
    }
    if (!ren) {
        SDL_DestroyWindow(win);
        SDL_Quit();
        return NULL;
    }
    SDL_EventState(SDL_DROPFILE, SDL_ENABLE);

    CmLinuxViewerWin *w = (CmLinuxViewerWin *)calloc(1, sizeof(CmLinuxViewerWin));
    if (!w) {
        SDL_DestroyRenderer(ren);
        SDL_DestroyWindow(win);
        SDL_Quit();
        return NULL;
    }
    w->win = win;
    w->ren = ren;
    w->cbs = cbs;
    w->fullscreen = (start_fullscreen != 0);
    w->has_multi_hosts = (has_multi_hosts != 0);
    w->dst_rect = (SDL_Rect){0, 0, ww, wh};
    return w;
}

void cm_linux_viewer_get_rect(
    CmLinuxViewerWin *w,
    int32_t *out_x,
    int32_t *out_y,
    int32_t *out_w,
    int32_t *out_h,
    uint8_t *out_fullscreen
) {
    if (!w || !w->win) return;
    int x = 0, y = 0, ww = 1280, wh = 760;
    SDL_GetWindowPosition(w->win, &x, &y);
    SDL_GetWindowSize(w->win, &ww, &wh);
    if (out_x) *out_x = (int32_t)x;
    if (out_y) *out_y = (int32_t)y;
    if (out_w) *out_w = (int32_t)ww;
    if (out_h) *out_h = (int32_t)wh;
    if (out_fullscreen) *out_fullscreen = w->fullscreen ? 1 : 0;
}

char *cm_linux_viewer_get_clipboard(void) {
    if (!SDL_HasClipboardText()) return NULL;
    return SDL_GetClipboardText();
}

void cm_linux_viewer_free_clipboard(char *ptr) {
    if (ptr) SDL_free(ptr);
}

void cm_linux_viewer_set_title(CmLinuxViewerWin *w, const char *title) {
    if (w && w->win && title) {
        SDL_SetWindowTitle(w->win, title);
    }
}

void cm_linux_viewer_set_clipboard(const char *utf8) {
    if (utf8) SDL_SetClipboardText(utf8);
}

void cm_linux_viewer_present(CmLinuxViewerWin *w, const uint8_t *bgra, uint32_t fw, uint32_t fh) {
    if (!w || !w->ren || !bgra || fw == 0 || fh == 0) return;
    if (!w->tex || w->tex_w != fw || w->tex_h != fh) {
        if (w->tex) SDL_DestroyTexture(w->tex);
        w->tex = SDL_CreateTexture(w->ren, SDL_PIXELFORMAT_ARGB8888, SDL_TEXTUREACCESS_STREAMING, (int)fw, (int)fh);
        w->tex_w = fw;
        w->tex_h = fh;
    }
    if (!w->tex) return;
    SDL_UpdateTexture(w->tex, NULL, bgra, (int)(fw * 4));

    int out_w = 0, out_h = 0;
    SDL_GetRendererOutputSize(w->ren, &out_w, &out_h);
    double sr = (double)fw / (double)fh;
    double dr = (out_h > 0) ? ((double)out_w / (double)out_h) : sr;
    SDL_Rect dst;
    if (dr > sr) {
        dst.h = out_h;
        dst.w = (int)llround((double)out_h * sr);
        dst.x = (out_w - dst.w) / 2;
        dst.y = 0;
    } else {
        dst.w = out_w;
        dst.h = (int)llround((double)out_w / sr);
        dst.x = 0;
        dst.y = (out_h - dst.h) / 2;
    }
    // Store logical window rect for mouse coordinate mapping
    int win_w = 0, win_h = 0;
    SDL_GetWindowSize(w->win, &win_w, &win_h);
    double lr = (win_h > 0) ? ((double)win_w / (double)win_h) : sr;
    if (lr > sr) {
        w->dst_rect.h = win_h;
        w->dst_rect.w = (int)llround((double)win_h * sr);
        w->dst_rect.x = (win_w - w->dst_rect.w) / 2;
        w->dst_rect.y = 0;
    } else {
        w->dst_rect.w = win_w;
        w->dst_rect.h = (int)llround((double)win_w / sr);
        w->dst_rect.x = 0;
        w->dst_rect.y = (win_h - w->dst_rect.h) / 2;
    }

    SDL_SetRenderDrawColor(w->ren, 0, 0, 0, 255);
    SDL_RenderClear(w->ren);
    SDL_RenderCopy(w->ren, w->tex, NULL, &dst);
    SDL_RenderPresent(w->ren);
}

static void cm_sdl_send_mouse(CmLinuxViewerWin *w, int mx, int my, int16_t wv, int16_t wh) {
    if (!w->cbs.on_mouse || w->dst_rect.w <= 1 || w->dst_rect.h <= 1) return;
    double fx = ((double)(mx - w->dst_rect.x)) / (double)w->dst_rect.w;
    double fy = ((double)(my - w->dst_rect.y)) / (double)w->dst_rect.h;
    if (fx < 0.0) fx = 0.0; else if (fx > 1.0) fx = 1.0;
    if (fy < 0.0) fy = 0.0; else if (fy > 1.0) fy = 1.0;
    w->cbs.on_mouse(
        w->cbs.ctx,
        (uint16_t)(fx * 65535.0 + 0.5),
        (uint16_t)(fy * 65535.0 + 0.5),
        w->buttons,
        wv,
        wh);
}

// Polls all pending SDL events. Returns 0 if user closed window, 1 to keep running.
uint8_t cm_linux_viewer_poll_events(CmLinuxViewerWin *w) {
    if (!w) return 0;
    SDL_Event ev;
    while (SDL_PollEvent(&ev)) {
        switch (ev.type) {
            case SDL_QUIT:
                return 0;
            case SDL_WINDOWEVENT:
                if (ev.window.event == SDL_WINDOWEVENT_FOCUS_LOST && w->cbs.on_release_all) {
                    w->cbs.on_release_all(w->cbs.ctx);
                }
                break;
            case SDL_MOUSEMOTION:
                cm_sdl_send_mouse(w, ev.motion.x, ev.motion.y, 0, 0);
                break;
            case SDL_MOUSEBUTTONDOWN:
            case SDL_MOUSEBUTTONUP: {
                uint8_t mask = 0;
                if (ev.button.button == SDL_BUTTON_LEFT) mask = 1;
                else if (ev.button.button == SDL_BUTTON_RIGHT) mask = 2;
                else if (ev.button.button == SDL_BUTTON_MIDDLE) mask = 4;
                if (ev.type == SDL_MOUSEBUTTONDOWN) w->buttons |= mask;
                else w->buttons &= (uint8_t)~mask;
                cm_sdl_send_mouse(w, ev.button.x, ev.button.y, 0, 0);
                break;
            }
            case SDL_MOUSEWHEEL: {
                int mx = 0, my = 0;
                SDL_GetMouseState(&mx, &my);
                int32_t wv32 = (int32_t)ev.wheel.y * 120;
                int32_t wh32 = (int32_t)ev.wheel.x * 120;
                if (wv32 > 32000) wv32 = 32000; else if (wv32 < -32000) wv32 = -32000;
                if (wh32 > 32000) wh32 = 32000; else if (wh32 < -32000) wh32 = -32000;
                cm_sdl_send_mouse(w, mx, my, (int16_t)wv32, (int16_t)wh32);
                break;
            }
            case SDL_KEYDOWN:
            case SDL_KEYUP: {
                bool down = (ev.type == SDL_KEYDOWN);
                SDL_Scancode sc_sdl = ev.key.keysym.scancode;
                if (!down && (int)sc_sdl >= 0 && (int)sc_sdl < SDL_NUM_SCANCODES && w->suppressed_sc[sc_sdl]) {
                    w->suppressed_sc[sc_sdl] = 0;
                    break;
                }
                SDL_Keymod mods = SDL_GetModState();
                bool ctrl = (mods & KMOD_CTRL) != 0;
                bool shift = (mods & KMOD_SHIFT) != 0;
                bool alt = (mods & KMOD_ALT) != 0;
                if (down) {
                    bool consumed = false;
                    uint32_t action = 0;
                    if (sc_sdl == SDL_SCANCODE_F8 && !ctrl && !shift && !alt) {
                        consumed = true;
                        action = CM_LIN_ACT_TOGGLE_CONTROL;
                    } else if (sc_sdl == SDL_SCANCODE_F11 && !ctrl && !shift && !alt) {
                        consumed = true;
                        if (!ev.key.repeat) {
                            w->fullscreen = !w->fullscreen;
                            SDL_SetWindowFullscreen(w->win, w->fullscreen ? SDL_WINDOW_FULLSCREEN_DESKTOP : 0);
                        }
                    } else if (ctrl && shift && !alt) {
                        if (sc_sdl == SDL_SCANCODE_O) { consumed = true; action = CM_LIN_ACT_TOGGLE_HUD; }
                        else if (sc_sdl == SDL_SCANCODE_A) { consumed = true; action = CM_LIN_ACT_TOGGLE_AUDIO; }
                        else if (sc_sdl == SDL_SCANCODE_M) { consumed = true; action = CM_LIN_ACT_SWITCH_MONITOR; }
                        else if (sc_sdl == SDL_SCANCODE_T) { consumed = true; action = CM_LIN_ACT_UPLOAD_FILES; }
                    } else if (w->has_multi_hosts && ctrl && alt && !shift) {
                        if (sc_sdl == SDL_SCANCODE_GRAVE) {
                            consumed = true;
                            action = CM_LIN_ACT_SWITCH_HOST_TOGGLE;
                        } else if (sc_sdl == SDL_SCANCODE_LEFTBRACKET) {
                            consumed = true;
                            action = CM_LIN_ACT_SWITCH_HOST_PREV;
                        } else if (sc_sdl == SDL_SCANCODE_RIGHTBRACKET) {
                            consumed = true;
                            action = CM_LIN_ACT_SWITCH_HOST_NEXT;
                        } else if (sc_sdl >= SDL_SCANCODE_1 && sc_sdl <= SDL_SCANCODE_9) {
                            consumed = true;
                            action = CM_LIN_ACT_SWITCH_HOST_BASE + (uint32_t)(sc_sdl - SDL_SCANCODE_1);
                        }
                    }
                    if (consumed) {
                        if ((int)sc_sdl >= 0 && (int)sc_sdl < SDL_NUM_SCANCODES) {
                            w->suppressed_sc[sc_sdl] = 1;
                        }
                        if (!ev.key.repeat && action != 0 && w->cbs.on_action) {
                            w->cbs.on_action(w->cbs.ctx, action);
                        }
                        break;
                    }
                }
                if (w->cbs.on_key) {
                    uint16_t sc = 0, vk = 0;
                    uint8_t ext = 0;
                    if (cm_sdl_scancode_to_wire(sc_sdl, &sc, &vk, &ext)) {
                        uint8_t flags = (down ? 1 : 0) | (ext ? 2 : 0);
                        w->cbs.on_key(w->cbs.ctx, flags, sc, vk);
                    }
                }
                break;
            }
            case SDL_DROPFILE:
                if (ev.drop.file) {
                    if (w->cbs.on_drop_file) {
                        w->cbs.on_drop_file(w->cbs.ctx, ev.drop.file);
                    }
                    SDL_free(ev.drop.file);
                }
                break;
            case SDL_CLIPBOARDUPDATE:
                if (w->cbs.on_clipboard_text && SDL_HasClipboardText()) {
                    char *txt = SDL_GetClipboardText();
                    if (txt) {
                        w->cbs.on_clipboard_text(w->cbs.ctx, txt);
                        SDL_free(txt);
                    }
                }
                break;
            default:
                break;
        }
    }
    return 1;
}

void cm_linux_viewer_close(CmLinuxViewerWin *w) {
    if (!w) return;
    if (w->tex) SDL_DestroyTexture(w->tex);
    if (w->ren) SDL_DestroyRenderer(w->ren);
    if (w->win) SDL_DestroyWindow(w->win);
    SDL_Quit();
    free(w);
}

// ============================================================================
// 7. Native X11 Host Clipboard Engine (XFixes + ICCCM/INCR + DIB<->PNG/BMP)
// ============================================================================
//
// Dedicated thread owning its own X11 Display connection (ZERO contention with
// screen capture/input, ZERO xclip/xsel subprocess dependency, ZERO polling!):
// - Remote -> Linux Host: claims CLIPBOARD selection and serves TARGETS,
//   TIMESTAMP, MULTIPLE, UTF8_STRING, text/plain;charset=utf-8, text/plain,
//   STRING, TEXT, image/png, image/bmp (with full ICCCM INCR for large payloads).
// - Linux Host -> Remote: listens via XFixesSelectSelectionInput for CLIPBOARD
//   owner changes, fetches text or PNG/BMP images (with INCR support), converts
//   images to Windows CF_DIB, suppresses self-echo via FNV-1a hash, and queues
//   updates for immediate transmission by the Rust host control loop.

#define CM_CLIP_UTF8_TEXT 1u
#define CM_CLIP_DIB_IMAGE 2u
#define CM_CLIP_MAX_BYTES (4u * 1024u * 1024u)
#define CM_X11_INCR_CHUNK (196608u) // 192 KiB (safely below X11 256 KiB base max request)
#define CM_X11_MAX_INCR_SEND 4

static uint64_t cm_fnv1a_64(const uint8_t *data, size_t len) {
    uint64_t h = 0xcbf29ce484222325ULL;
    for (size_t i = 0; i < len; i++) {
        h = (h ^ (uint64_t)data[i]) * 0x100000001b3ULL;
    }
    return h;
}

static uint16_t cm_read_le16(const uint8_t *p) {
    return (uint16_t)p[0] | ((uint16_t)p[1] << 8);
}

static uint32_t cm_read_le32(const uint8_t *p) {
    return (uint32_t)p[0]
        | ((uint32_t)p[1] << 8)
        | ((uint32_t)p[2] << 16)
        | ((uint32_t)p[3] << 24);
}

static void cm_write_le16(uint8_t *p, uint16_t v) {
    p[0] = (uint8_t)(v & 0xFFu);
    p[1] = (uint8_t)((v >> 8) & 0xFFu);
}

static void cm_write_le32(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)(v & 0xFFu);
    p[1] = (uint8_t)((v >> 8) & 0xFFu);
    p[2] = (uint8_t)((v >> 16) & 0xFFu);
    p[3] = (uint8_t)((v >> 24) & 0xFFu);
}

static uint8_t cm_extract_mask_u8(uint32_t px, uint32_t mask) {
    if (mask == 0) return 0;
    unsigned shift = (unsigned)__builtin_ctz(mask);
    uint32_t maxv = mask >> shift;
    uint32_t v = (px & mask) >> shift;
    if (maxv == 255u) return (uint8_t)v;
    if (maxv == 0) return 0;
    return (uint8_t)((v * 255u + maxv / 2u) / maxv);
}

static bool cm_dib_pixel_offset(const uint8_t *dib, size_t dib_len, size_t *out_off) {
    if (!dib || dib_len < 40 || !out_off) return false;
    uint32_t bi_size = cm_read_le32(dib + 0);
    uint16_t bpp = cm_read_le16(dib + 14);
    uint32_t comp = cm_read_le32(dib + 16);
    uint32_t clr_used = cm_read_le32(dib + 32);
    if (bi_size < 40 || (size_t)bi_size > dib_len) return false;

    size_t extra = 0;
    if (bi_size == 40 && comp == 3u) {
        extra += 12u; // BI_BITFIELDS RGB masks
    } else if (bi_size == 40 && comp == 6u) {
        extra += 16u; // BI_ALPHABITFIELDS RGBA masks
    }
    if (bpp <= 8) {
        if (bpp == 0) return false;
        uint32_t ncolors = clr_used ? clr_used : (1u << bpp);
        if (ncolors > 256u) return false;
        extra += (size_t)ncolors * 4u;
    } else if (clr_used > 0) {
        if (clr_used > 256u) return false;
        extra += (size_t)clr_used * 4u;
    }
    if ((size_t)bi_size > dib_len || extra > dib_len - (size_t)bi_size) return false;
    *out_off = (size_t)bi_size + extra;
    return true;
}

// Wraps a Windows CF_DIB payload in a 14-byte BITMAPFILEHEADER to form a valid BMP file.
uint8_t *cm_linux_dib_to_bmp(const uint8_t *dib, size_t dib_len, size_t *out_len) {
    if (out_len) *out_len = 0;
    if (!dib || dib_len < 40 || dib_len > CM_CLIP_MAX_BYTES || !out_len) return NULL;

    size_t pixel_off = 0;
    if (!cm_dib_pixel_offset(dib, dib_len, &pixel_off)) return NULL;

    size_t total = 14u + dib_len;
    uint8_t *bmp = (uint8_t *)malloc(total);
    if (!bmp) return NULL;

    bmp[0] = 'B';
    bmp[1] = 'M';
    cm_write_le32(bmp + 2, (uint32_t)total);
    cm_write_le16(bmp + 6, 0);
    cm_write_le16(bmp + 8, 0);
    cm_write_le32(bmp + 10, (uint32_t)(14u + pixel_off));
    memcpy(bmp + 14, dib, dib_len);
    *out_len = total;
    return bmp;
}

// Strips the 14-byte BITMAPFILEHEADER (and any gap before bfOffBits) to produce a packed CF_DIB.
uint8_t *cm_linux_bmp_to_dib(const uint8_t *bmp, size_t bmp_len, size_t *out_len) {
    if (out_len) *out_len = 0;
    if (!bmp || bmp_len < 54 || bmp[0] != 'B' || bmp[1] != 'M' || !out_len) return NULL;

    uint32_t bf_off = cm_read_le32(bmp + 10);
    if (bf_off < 54u || (size_t)bf_off > bmp_len) return NULL;

    const uint8_t *raw_dib = bmp + 14;
    size_t raw_dib_len = bmp_len - 14u;
    size_t hdr_and_pal = 0;
    if (!cm_dib_pixel_offset(raw_dib, raw_dib_len, &hdr_and_pal)) return NULL;
    if ((size_t)bf_off < 14u + hdr_and_pal) return NULL;

    size_t gap = (size_t)bf_off - (14u + hdr_and_pal);
    size_t pixel_bytes = bmp_len - (size_t)bf_off;
    size_t dib_len = hdr_and_pal + pixel_bytes;
    if (dib_len < 40 || dib_len > CM_CLIP_MAX_BYTES) return NULL;

    uint8_t *dib = (uint8_t *)malloc(dib_len);
    if (!dib) return NULL;
    if (gap == 0) {
        memcpy(dib, raw_dib, dib_len);
    } else {
        memcpy(dib, raw_dib, hdr_and_pal);
        if (pixel_bytes > 0) {
            memcpy(dib + hdr_and_pal, bmp + bf_off, pixel_bytes);
        }
    }
    *out_len = dib_len;
    return dib;
}

// Encodes a 24/32-bpp BI_RGB/BI_BITFIELDS CF_DIB into PNG using in-process libavcodec.
uint8_t *cm_linux_dib_to_png(const uint8_t *dib, size_t dib_len, size_t *out_len) {
    if (out_len) *out_len = 0;
    if (!dib || dib_len < 40 || dib_len > CM_CLIP_MAX_BYTES || !out_len) return NULL;

    size_t pixel_off = 0;
    if (!cm_dib_pixel_offset(dib, dib_len, &pixel_off)) return NULL;

    uint32_t hdr_size = cm_read_le32(dib + 0);
    int32_t bi_w = (int32_t)cm_read_le32(dib + 4);
    int32_t bi_h = (int32_t)cm_read_le32(dib + 8);
    uint16_t bpp = cm_read_le16(dib + 14);
    uint32_t comp = cm_read_le32(dib + 16);

    bool top_down = (bi_h < 0);
    int64_t h64 = top_down ? -(int64_t)bi_h : (int64_t)bi_h;
    if (hdr_size < 40 || bi_w <= 0 || h64 <= 0 || bi_w > 4096 || h64 > 4096) return NULL;
    bool valid_fmt = (comp == 0u && (bpp == 24 || bpp == 32))
        || ((comp == 3u || comp == 6u) && bpp == 32);
    if (!valid_fmt) return NULL;

    uint32_t r_mask = 0x00FF0000u, g_mask = 0x0000FF00u, b_mask = 0x000000FFu;
    bool custom_masks = false;
    if ((comp == 3u || comp == 6u) && dib_len >= 52u) {
        uint32_t rm = cm_read_le32(dib + 40);
        uint32_t gm = cm_read_le32(dib + 44);
        uint32_t bm = cm_read_le32(dib + 48);
        if (rm != 0 && gm != 0 && bm != 0) {
            r_mask = rm;
            g_mask = gm;
            b_mask = bm;
            custom_masks = (r_mask != 0x00FF0000u || g_mask != 0x0000FF00u || b_mask != 0x000000FFu);
        }
    }

    int32_t w = bi_w;
    int32_t h = (int32_t)h64;
    size_t src_stride = (((size_t)w * (size_t)bpp + 31u) / 32u) * 4u;
    if (pixel_off > dib_len || src_stride * (size_t)h > dib_len - pixel_off) return NULL;

    const AVCodec *codec = avcodec_find_encoder(AV_CODEC_ID_PNG);
    if (!codec) return NULL;

    AVCodecContext *ctx = avcodec_alloc_context3(codec);
    AVFrame *frame = av_frame_alloc();
    AVPacket *pkt = av_packet_alloc();
    if (!ctx || !frame || !pkt) {
        if (pkt) av_packet_free(&pkt);
        if (frame) av_frame_free(&frame);
        if (ctx) avcodec_free_context(&ctx);
        return NULL;
    }

    ctx->width = w;
    ctx->height = h;
    ctx->pix_fmt = AV_PIX_FMT_RGB24;
    ctx->time_base = (AVRational){1, 1};
    ctx->compression_level = 3; // fast PNG compression for snappy paste

    uint8_t *result = NULL;
    if (avcodec_open2(ctx, codec, NULL) == 0) {
        frame->format = AV_PIX_FMT_RGB24;
        frame->width = w;
        frame->height = h;
        if (av_frame_get_buffer(frame, 32) == 0 && av_frame_make_writable(frame) == 0) {
            const uint8_t *src_base = dib + pixel_off;
            for (int32_t y = 0; y < h; y++) {
                int32_t sy = top_down ? y : (h - 1 - y);
                const uint8_t *sr = src_base + (size_t)sy * src_stride;
                uint8_t *dr = frame->data[0] + (size_t)y * (size_t)frame->linesize[0];
                if (bpp == 32 && custom_masks) {
                    for (int32_t x = 0; x < w; x++) {
                        uint32_t px = cm_read_le32(sr + (size_t)x * 4u);
                        dr[x * 3 + 0] = cm_extract_mask_u8(px, r_mask);
                        dr[x * 3 + 1] = cm_extract_mask_u8(px, g_mask);
                        dr[x * 3 + 2] = cm_extract_mask_u8(px, b_mask);
                    }
                } else if (bpp == 32) {
                    for (int32_t x = 0; x < w; x++) {
                        dr[x * 3 + 0] = sr[x * 4 + 2]; // R
                        dr[x * 3 + 1] = sr[x * 4 + 1]; // G
                        dr[x * 3 + 2] = sr[x * 4 + 0]; // B
                    }
                } else {
                    for (int32_t x = 0; x < w; x++) {
                        dr[x * 3 + 0] = sr[x * 3 + 2];
                        dr[x * 3 + 1] = sr[x * 3 + 1];
                        dr[x * 3 + 2] = sr[x * 3 + 0];
                    }
                }
            }
            frame->pts = 0;
            if (avcodec_send_frame(ctx, frame) == 0) {
                (void)avcodec_send_frame(ctx, NULL);
                if (avcodec_receive_packet(ctx, pkt) == 0 && pkt->size > 0
                    && (size_t)pkt->size <= CM_CLIP_MAX_BYTES) {
                    result = (uint8_t *)malloc((size_t)pkt->size);
                    if (result) {
                        memcpy(result, pkt->data, (size_t)pkt->size);
                        *out_len = (size_t)pkt->size;
                    }
                }
            }
        }
    }

    av_packet_free(&pkt);
    av_frame_free(&frame);
    avcodec_free_context(&ctx);
    return result;
}

// Decodes a PNG image into a bottom-up Windows CF_DIB (<= 4 MiB) using libavcodec + libswscale.
// Uses 32-bpp BGRA when it fits within 4 MiB; falls back to 24-bpp BGR24 and proportional
// downscaling so large Linux desktop screenshots (e.g. 1920x1080) still sync cleanly.
uint8_t *cm_linux_png_to_dib(const uint8_t *png, size_t png_len, size_t *out_len) {
    if (out_len) *out_len = 0;
    if (!png || png_len < 8 || png_len > CM_CLIP_MAX_BYTES || !out_len) return NULL;

    const AVCodec *codec = avcodec_find_decoder(AV_CODEC_ID_PNG);
    if (!codec) return NULL;

    AVCodecContext *ctx = avcodec_alloc_context3(codec);
    AVFrame *frame = av_frame_alloc();
    AVPacket *pkt = av_packet_alloc();
    if (!ctx || !frame || !pkt) {
        if (pkt) av_packet_free(&pkt);
        if (frame) av_frame_free(&frame);
        if (ctx) avcodec_free_context(&ctx);
        return NULL;
    }

    uint8_t *dib = NULL;
    if (avcodec_open2(ctx, codec, NULL) == 0 && av_new_packet(pkt, (int)png_len) == 0) {
        memcpy(pkt->data, png, png_len);
        if (avcodec_send_packet(ctx, pkt) == 0 && avcodec_receive_frame(ctx, frame) == 0) {
            int w = frame->width;
            int h = frame->height;
            if (w > 0 && h > 0 && w <= 8192 && h <= 8192) {
                int dst_w = w;
                int dst_h = h;
                uint16_t dst_bpp = 32;
                size_t max_px = CM_CLIP_MAX_BYTES - 40u;
                uint64_t bytes32 = (uint64_t)w * (uint64_t)h * 4ULL;
                if (bytes32 > (uint64_t)max_px) {
                    dst_bpp = 24;
                    size_t stride24 = (((size_t)w * 3u + 3u) & ~3u);
                    if ((uint64_t)stride24 * (uint64_t)h > (uint64_t)max_px) {
                        double scale = sqrt((double)max_px / ((double)w * (double)h * 3.0));
                        dst_w = (int)floor((double)w * scale);
                        dst_h = (int)floor((double)h * scale);
                        if (dst_w < 1) dst_w = 1;
                        if (dst_h < 1) dst_h = 1;
                        while ((((size_t)dst_w * 3u + 3u) & ~3u) * (size_t)dst_h > max_px) {
                            if (dst_w >= dst_h && dst_w > 1) dst_w--;
                            else if (dst_h > 1) dst_h--;
                            else break;
                        }
                    }
                }
                size_t row_bytes = (dst_bpp == 32) ? ((size_t)dst_w * 4u) : ((size_t)dst_w * 3u);
                size_t dst_stride = (row_bytes + 3u) & ~3u;
                size_t pixel_bytes = dst_stride * (size_t)dst_h;
                if (pixel_bytes > 0 && 40u + pixel_bytes <= CM_CLIP_MAX_BYTES) {
                    enum AVPixelFormat out_fmt =
                        (dst_bpp == 32) ? AV_PIX_FMT_BGRA : AV_PIX_FMT_BGR24;
                    int sws_flags = (dst_w == w && dst_h == h) ? SWS_POINT : SWS_AREA;
                    struct SwsContext *sws = sws_getContext(
                        w, h, (enum AVPixelFormat)frame->format,
                        dst_w, dst_h, out_fmt,
                        sws_flags, NULL, NULL, NULL);
                    uint8_t *tmp = sws ? (uint8_t *)calloc(1, pixel_bytes) : NULL;
                    if (sws && tmp) {
                        uint8_t *dst_slices[1] = {tmp};
                        int dst_strides[1] = {(int)dst_stride};
                        sws_scale(
                            sws,
                            (const uint8_t * const *)frame->data,
                            frame->linesize,
                            0,
                            h,
                            dst_slices,
                            dst_strides);
                        dib = (uint8_t *)calloc(1, 40u + pixel_bytes);
                        if (dib) {
                            cm_write_le32(dib + 0, 40u);
                            cm_write_le32(dib + 4, (uint32_t)dst_w);
                            cm_write_le32(dib + 8, (uint32_t)dst_h); // positive = bottom-up DIB
                            cm_write_le16(dib + 12, 1u);
                            cm_write_le16(dib + 14, dst_bpp);
                            cm_write_le32(dib + 20, (uint32_t)pixel_bytes);
                            uint8_t *dib_px = dib + 40;
                            for (int y = 0; y < dst_h; y++) {
                                memcpy(
                                    dib_px + (size_t)y * dst_stride,
                                    tmp + (size_t)(dst_h - 1 - y) * dst_stride,
                                    row_bytes);
                            }
                            *out_len = 40u + pixel_bytes;
                        }
                    }
                    free(tmp);
                    if (sws) sws_freeContext(sws);
                }
            }
        }
    }

    av_packet_free(&pkt);
    av_frame_free(&frame);
    avcodec_free_context(&ctx);
    return dib;
}

typedef enum CmClipReadStage {
    CM_READ_IDLE = 0,
    CM_READ_TARGETS = 1,
    CM_READ_DATA = 2,
    CM_READ_INCR = 3,
} CmClipReadStage;

typedef struct CmIncrSend {
    bool active;
    Window requestor;
    Atom prop;
    Atom type;
    uint8_t *data;
    size_t len;
    size_t offset;
    uint64_t deadline_us;
} CmIncrSend;

typedef struct CmLinuxClipboard {
    pthread_t thread;
    bool thread_started;
    int wake_pipe[2];
    pthread_mutex_t lock;
    bool stop;
    bool alive;

    // Pending Remote -> Linux Host write command (protected by lock)
    bool has_pending_write;
    uint32_t pending_write_seq;
    uint8_t pending_format;
    uint8_t *pending_data;
    size_t pending_len;
    uint64_t last_written_hash;
    uint64_t last_written_png_hash;
    uint64_t last_written_bmp_hash;

    // Pending Linux Host -> Remote read output (protected by lock)
    bool has_outgoing;
    uint8_t out_format;
    uint8_t *out_data;
    size_t out_len;
    uint64_t last_emitted_hash;
    uint64_t last_emitted_us;

    // X11 thread-private state (ONLY touched by clipboard thread)
    Display *dpy;
    Window win;
    int xfixes_ev_base;
    bool has_xfixes;

    Atom a_clipboard;
    Atom a_targets;
    Atom a_timestamp;
    Atom a_multiple;
    Atom a_incr;
    Atom a_utf8;
    Atom a_text;
    Atom a_text_plain_utf8;
    Atom a_text_plain;
    Atom a_image_png;
    Atom a_image_bmp;
    Atom a_image_xbmp;
    Atom a_prop_sel[4];
    Atom a_prop_ts;
    Atom a_atom_pair;

    bool has_owned;
    uint8_t owned_format;
    Time owned_timestamp;
    uint8_t *owned_utf8;
    size_t owned_utf8_len;
    uint8_t *owned_png;
    size_t owned_png_len;
    uint8_t *owned_bmp;
    size_t owned_bmp_len;

    CmIncrSend incr_sends[CM_X11_MAX_INCR_SEND];

    CmClipReadStage read_stage;
    uint32_t read_gen;
    Atom read_prop;
    Atom read_target;
    Time read_req_time;
    uint8_t read_kind; // 0=text, 1=png, 2=bmp
    Atom read_fallback_img_target;
    uint8_t read_fallback_img_kind;
    bool read_tried_string_fallback;
    uint8_t *incr_rx_buf;
    size_t incr_rx_len;
    size_t incr_rx_cap;
    uint64_t read_deadline_us;
    size_t max_single_prop;
} CmLinuxClipboard;

static const unsigned char cm_empty_prop_byte = 0;

static void cm_clip_clear_owned(CmLinuxClipboard *cb) {
    cb->has_owned = false;
    cb->owned_format = 0;
    cb->owned_timestamp = CurrentTime;
    free(cb->owned_utf8);
    cb->owned_utf8 = NULL;
    cb->owned_utf8_len = 0;
    free(cb->owned_png);
    cb->owned_png = NULL;
    cb->owned_png_len = 0;
    free(cb->owned_bmp);
    cb->owned_bmp = NULL;
    cb->owned_bmp_len = 0;
}

static void cm_clip_cancel_read(CmLinuxClipboard *cb) {
    cb->read_stage = CM_READ_IDLE;
    cb->read_prop = None;
    cb->read_target = None;
    cb->read_req_time = CurrentTime;
    cb->read_kind = 0;
    cb->read_fallback_img_target = None;
    cb->read_fallback_img_kind = 0;
    cb->read_tried_string_fallback = false;
    cb->incr_rx_len = 0;
    cb->read_deadline_us = 0;
}

static void cm_clip_clear_incr_slot(CmLinuxClipboard *cb, CmIncrSend *s, bool touch_x11) {
    if (!s->active) return;
    Window req_win = s->requestor;
    free(s->data);
    memset(s, 0, sizeof(*s));
    if (touch_x11 && cb && cb->dpy && req_win != None && req_win != cb->win) {
        bool still_used = false;
        for (int i = 0; i < CM_X11_MAX_INCR_SEND; i++) {
            if (cb->incr_sends[i].active && cb->incr_sends[i].requestor == req_win) {
                still_used = true;
                break;
            }
        }
        if (!still_used) {
            XSelectInput(cb->dpy, req_win, NoEventMask);
        }
    }
}

static Time cm_x11_get_server_time(CmLinuxClipboard *cb) {
    XChangeProperty(
        cb->dpy, cb->win, cb->a_prop_ts, XA_INTEGER, 8, PropModeAppend, &cm_empty_prop_byte, 0);
    XFlush(cb->dpy);
    uint64_t deadline = cm_now_us() + 25000ULL; // 25ms max
    XEvent ev;
    while (true) {
        if (XCheckTypedWindowEvent(cb->dpy, cb->win, PropertyNotify, &ev)) {
            if (ev.xproperty.atom == cb->a_prop_ts) {
                return ev.xproperty.time;
            }
            // Re-queue unrelated PropertyNotify (e.g. active INCR) so the main loop handles it.
            XPutBackEvent(cb->dpy, &ev);
            break;
        }
        uint64_t now = cm_now_us();
        if (now >= deadline) break;
        int wait_ms = (int)((deadline - now + 999ULL) / 1000ULL);
        if (wait_ms > 5) wait_ms = 5;
        struct pollfd pfd = {.fd = ConnectionNumber(cb->dpy), .events = POLLIN};
        int rc = poll(&pfd, 1, wait_ms);
        if (rc < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (rc > 0 && (pfd.revents & (POLLERR | POLLHUP | POLLNVAL))) {
            break;
        }
    }
    return CurrentTime;
}

// Serves one target into (requestor, prop). Returns true if satisfied (immediately or via INCR).
static bool cm_clip_serve_target(CmLinuxClipboard *cb, Window requestor, Atom target, Atom prop) {
    if (!cb->has_owned || prop == None) return false;

    if (target == cb->a_targets) {
        Atom list[12];
        int n = 0;
        list[n++] = cb->a_targets;
        list[n++] = cb->a_timestamp;
        list[n++] = cb->a_multiple;
        if (cb->owned_format == CM_CLIP_UTF8_TEXT) {
            list[n++] = cb->a_utf8;
            list[n++] = cb->a_text_plain_utf8;
            list[n++] = cb->a_text_plain;
            list[n++] = XA_STRING;
            list[n++] = cb->a_text;
        } else if (cb->owned_format == CM_CLIP_DIB_IMAGE) {
            if (cb->owned_png && cb->owned_png_len > 0) {
                list[n++] = cb->a_image_png;
            }
            if (cb->owned_bmp && cb->owned_bmp_len > 0) {
                list[n++] = cb->a_image_bmp;
                list[n++] = cb->a_image_xbmp;
            }
        }
        XChangeProperty(cb->dpy, requestor, prop, XA_ATOM, 32, PropModeReplace, (unsigned char *)list, n);
        return true;
    }

    if (target == cb->a_timestamp) {
        unsigned long ts = (unsigned long)cb->owned_timestamp;
        XChangeProperty(cb->dpy, requestor, prop, XA_INTEGER, 32, PropModeReplace, (unsigned char *)&ts, 1);
        return true;
    }

    const uint8_t *payload = NULL;
    size_t payload_len = 0;
    Atom prop_type = target;

    if (cb->owned_format == CM_CLIP_UTF8_TEXT && cb->owned_utf8 && cb->owned_utf8_len > 0) {
        if (target == cb->a_utf8 || target == cb->a_text_plain_utf8 || target == cb->a_text_plain
            || target == XA_STRING || target == cb->a_text) {
            payload = cb->owned_utf8;
            payload_len = cb->owned_utf8_len;
            prop_type = (target == cb->a_text) ? cb->a_utf8 : target;
        }
    } else if (cb->owned_format == CM_CLIP_DIB_IMAGE) {
        if (target == cb->a_image_png && cb->owned_png && cb->owned_png_len > 0) {
            payload = cb->owned_png;
            payload_len = cb->owned_png_len;
            prop_type = cb->a_image_png;
        } else if ((target == cb->a_image_bmp || target == cb->a_image_xbmp)
                   && cb->owned_bmp && cb->owned_bmp_len > 0) {
            payload = cb->owned_bmp;
            payload_len = cb->owned_bmp_len;
            prop_type = target;
        }
    }

    if (!payload || payload_len == 0) return false;

    if (payload_len <= cb->max_single_prop) {
        XChangeProperty(
            cb->dpy, requestor, prop, prop_type, 8, PropModeReplace, payload, (int)payload_len);
        return true;
    }

    // ICCCM INCR protocol for payloads larger than a single X11 property write.
    // Reuse any existing slot for the same (requestor, prop) to avoid stale data collisions.
    int slot = -1;
    uint64_t now = cm_now_us();
    for (int i = 0; i < CM_X11_MAX_INCR_SEND; i++) {
        if (cb->incr_sends[i].active
            && cb->incr_sends[i].requestor == requestor
            && cb->incr_sends[i].prop == prop) {
            cm_clip_clear_incr_slot(cb, &cb->incr_sends[i], false);
            slot = i;
            break;
        }
    }
    if (slot < 0) {
        for (int i = 0; i < CM_X11_MAX_INCR_SEND; i++) {
            if (cb->incr_sends[i].active && cb->incr_sends[i].deadline_us <= now) {
                cm_clip_clear_incr_slot(cb, &cb->incr_sends[i], true);
            }
            if (!cb->incr_sends[i].active && slot < 0) {
                slot = i;
            }
        }
    }
    if (slot < 0) {
        cm_clip_clear_incr_slot(cb, &cb->incr_sends[0], true);
        slot = 0;
    }

    uint8_t *copy = (uint8_t *)malloc(payload_len);
    if (!copy) return false;
    memcpy(copy, payload, payload_len);

    CmIncrSend *s = &cb->incr_sends[slot];
    s->active = true;
    s->requestor = requestor;
    s->prop = prop;
    s->type = prop_type;
    s->data = copy;
    s->len = payload_len;
    s->offset = 0;
    s->deadline_us = now + 10000000ULL; // 10s

    XSelectInput(cb->dpy, requestor, PropertyChangeMask);
    unsigned long size_hint = (unsigned long)payload_len;
    XChangeProperty(
        cb->dpy, requestor, prop, cb->a_incr, 32, PropModeReplace, (unsigned char *)&size_hint, 1);
    return true;
}

static void cm_clip_handle_selection_request(CmLinuxClipboard *cb, const XSelectionRequestEvent *req) {
    XSelectionEvent resp;
    memset(&resp, 0, sizeof(resp));
    resp.type = SelectionNotify;
    resp.display = req->display;
    resp.requestor = req->requestor;
    resp.selection = req->selection;
    resp.target = req->target;
    resp.time = req->time;
    resp.property = None;

    if (req->selection == cb->a_clipboard && cb->has_owned) {
        Atom prop = (req->property != None) ? req->property : req->target;
        if (req->target == cb->a_multiple) {
            if (req->property != None) {
                Atom actual_type = None;
                int actual_fmt = 0;
                unsigned long nitems = 0, bytes_after = 0;
                unsigned char *raw = NULL;
                if (XGetWindowProperty(
                        cb->dpy, req->requestor, req->property, 0, 1024, False,
                        AnyPropertyType, &actual_type, &actual_fmt, &nitems, &bytes_after, &raw) == Success
                    && raw && actual_fmt == 32 && nitems >= 2 && (nitems % 2 == 0)) {
                    Atom *pairs = (Atom *)raw;
                    bool modified = false;
                    for (unsigned long i = 0; i < nitems; i += 2) {
                        Atom t = pairs[i];
                        Atom p = pairs[i + 1];
                        if (t == None || p == None || !cm_clip_serve_target(cb, req->requestor, t, p)) {
                            pairs[i + 1] = None;
                            modified = true;
                        }
                    }
                    if (modified) {
                        XChangeProperty(
                            cb->dpy, req->requestor, req->property,
                            actual_type ? actual_type : cb->a_atom_pair,
                            32, PropModeReplace, (unsigned char *)pairs, (int)nitems);
                    }
                    resp.property = req->property;
                }
                if (raw) XFree(raw);
            }
        } else if (cm_clip_serve_target(cb, req->requestor, req->target, prop)) {
            resp.property = prop;
        }
    }

    XSendEvent(cb->dpy, req->requestor, False, 0, (XEvent *)&resp);
    XFlush(cb->dpy);
}

static void cm_clip_handle_incr_send_step(CmLinuxClipboard *cb, const XPropertyEvent *pev) {
    if (pev->state != PropertyDelete) return;
    for (int i = 0; i < CM_X11_MAX_INCR_SEND; i++) {
        CmIncrSend *s = &cb->incr_sends[i];
        if (!s->active || s->requestor != pev->window || s->prop != pev->atom) continue;
        if (s->offset >= s->len) {
            XChangeProperty(
                cb->dpy, s->requestor, s->prop, s->type, 8, PropModeReplace, &cm_empty_prop_byte, 0);
            cm_clip_clear_incr_slot(cb, s, true);
            XFlush(cb->dpy);
        } else {
            size_t rem = s->len - s->offset;
            size_t chunk = rem > cb->max_single_prop ? cb->max_single_prop : rem;
            XChangeProperty(
                cb->dpy, s->requestor, s->prop, s->type, 8, PropModeReplace,
                s->data + s->offset, (int)chunk);
            XFlush(cb->dpy);
            s->offset += chunk;
            s->deadline_us = cm_now_us() + 10000000ULL;
        }
        return;
    }
}

static void cm_clip_emit_read(CmLinuxClipboard *cb, uint8_t kind, const uint8_t *raw, size_t raw_len) {
    if (!raw || raw_len == 0 || raw_len > CM_CLIP_MAX_BYTES) return;

    // Fast raw-hash echo suppression BEFORE PNG/BMP decoding (prevents GNOME clipboard managers
    // or XWayland bridges that re-own our generated PNG/BMP from echoing back to Windows!).
    uint64_t raw_hash = cm_fnv1a_64(raw, raw_len);
    pthread_mutex_lock(&cb->lock);
    bool raw_echo = (kind == 0 && raw_hash == cb->last_written_hash)
        || (kind == 1 && raw_hash == cb->last_written_png_hash && cb->last_written_png_hash != 0)
        || (kind == 2 && raw_hash == cb->last_written_bmp_hash && cb->last_written_bmp_hash != 0);
    pthread_mutex_unlock(&cb->lock);
    if (raw_echo) return;

    uint8_t wire_fmt = 0;
    uint8_t *wire_buf = NULL;
    size_t wire_len = 0;

    if (kind == 0) {
        wire_buf = (uint8_t *)malloc(raw_len);
        if (!wire_buf) return;
        memcpy(wire_buf, raw, raw_len);
        wire_fmt = CM_CLIP_UTF8_TEXT;
        wire_len = raw_len;
    } else if (kind == 1) {
        wire_buf = cm_linux_png_to_dib(raw, raw_len, &wire_len);
        if (!wire_buf || wire_len == 0) {
            free(wire_buf);
            return;
        }
        wire_fmt = CM_CLIP_DIB_IMAGE;
    } else if (kind == 2) {
        wire_buf = cm_linux_bmp_to_dib(raw, raw_len, &wire_len);
        if (!wire_buf || wire_len == 0) {
            free(wire_buf);
            return;
        }
        wire_fmt = CM_CLIP_DIB_IMAGE;
    } else {
        return;
    }

    uint64_t hash = cm_fnv1a_64(wire_buf, wire_len);
    uint64_t now = cm_now_us();

    pthread_mutex_lock(&cb->lock);
    bool is_echo = (hash == cb->last_written_hash);
    bool is_dup_burst = (hash == cb->last_emitted_hash && (now - cb->last_emitted_us) < 100000ULL);
    if (!is_echo && !is_dup_burst) {
        free(cb->out_data);
        cb->out_data = wire_buf;
        cb->out_len = wire_len;
        cb->out_format = wire_fmt;
        cb->has_outgoing = true;
        cb->last_written_hash = 0;
        cb->last_written_png_hash = 0;
        cb->last_written_bmp_hash = 0;
        cb->last_emitted_hash = hash;
        cb->last_emitted_us = now;
        wire_buf = NULL;
    }
    pthread_mutex_unlock(&cb->lock);
    free(wire_buf);
}

static void cm_clip_begin_read_data(CmLinuxClipboard *cb, Atom target, uint8_t kind) {
    cb->read_gen++;
    cb->read_prop = cb->a_prop_sel[cb->read_gen & 3u];
    cb->read_stage = CM_READ_DATA;
    cb->read_target = target;
    cb->read_kind = kind;
    cb->read_deadline_us = cm_now_us() + 3000000ULL;
    XDeleteProperty(cb->dpy, cb->win, cb->read_prop);
    XConvertSelection(
        cb->dpy, cb->a_clipboard, target, cb->read_prop, cb->win,
        cb->read_req_time ? cb->read_req_time : CurrentTime);
    XFlush(cb->dpy);
}

static void cm_clip_handle_selection_notify(CmLinuxClipboard *cb, const XSelectionEvent *sev) {
    if (sev->selection != cb->a_clipboard) return;
    if (cb->read_stage == CM_READ_IDLE) {
        if (sev->property != None) XDeleteProperty(cb->dpy, cb->win, sev->property);
        return;
    }
    // Discard stale SelectionNotify from an earlier superseded request without cancelling active read.
    if (sev->property != None && sev->property != cb->read_prop) {
        XDeleteProperty(cb->dpy, cb->win, sev->property);
        return;
    }
    if (cb->read_stage == CM_READ_TARGETS && sev->target != cb->a_targets) {
        if (sev->property != None) XDeleteProperty(cb->dpy, cb->win, sev->property);
        return;
    }
    if (cb->read_stage == CM_READ_DATA && sev->target != cb->read_target) {
        if (sev->property != None) XDeleteProperty(cb->dpy, cb->win, sev->property);
        return;
    }

    if (cb->read_stage == CM_READ_TARGETS) {
        if (sev->property == None) {
            // Owner does not support TARGETS; fall back directly to UTF8_STRING.
            cb->read_tried_string_fallback = false;
            cb->read_fallback_img_target = None;
            cb->read_fallback_img_kind = 0;
            cm_clip_begin_read_data(cb, cb->a_utf8, 0);
            return;
        }
        Atom actual_type = None;
        int actual_fmt = 0;
        unsigned long nitems = 0, bytes_after = 0;
        unsigned char *raw = NULL;
        Atom chosen = None;
        uint8_t chosen_kind = 0;
        Atom img_fb = None;
        uint8_t img_fb_kind = 0;

        if (XGetWindowProperty(
                cb->dpy, cb->win, sev->property, 0, 1024, True, AnyPropertyType,
                &actual_type, &actual_fmt, &nitems, &bytes_after, &raw) == Success
            && raw && actual_fmt == 32 && nitems > 0) {
            const Atom *atoms = (const Atom *)raw;
            bool has_utf8 = false, has_tp_utf8 = false, has_tp = false, has_str = false;
            bool has_png = false, has_bmp = false, has_xbmp = false;
            for (unsigned long i = 0; i < nitems; i++) {
                Atom a = atoms[i];
                if (a == cb->a_utf8) has_utf8 = true;
                else if (a == cb->a_text_plain_utf8) has_tp_utf8 = true;
                else if (a == cb->a_text_plain) has_tp = true;
                else if (a == XA_STRING) has_str = true;
                else if (a == cb->a_image_png) has_png = true;
                else if (a == cb->a_image_bmp) has_bmp = true;
                else if (a == cb->a_image_xbmp) has_xbmp = true;
            }
            if (has_png) { img_fb = cb->a_image_png; img_fb_kind = 1; }
            else if (has_bmp) { img_fb = cb->a_image_bmp; img_fb_kind = 2; }
            else if (has_xbmp) { img_fb = cb->a_image_xbmp; img_fb_kind = 2; }

            if (has_utf8) { chosen = cb->a_utf8; chosen_kind = 0; }
            else if (has_tp_utf8) { chosen = cb->a_text_plain_utf8; chosen_kind = 0; }
            else if (has_tp) { chosen = cb->a_text_plain; chosen_kind = 0; }
            else if (has_str) { chosen = XA_STRING; chosen_kind = 0; }
            else if (img_fb != None) { chosen = img_fb; chosen_kind = img_fb_kind; img_fb = None; }
        }
        if (raw) XFree(raw);

        if (chosen != None) {
            cb->read_tried_string_fallback = (chosen == XA_STRING);
            cb->read_fallback_img_target = img_fb;
            cb->read_fallback_img_kind = img_fb_kind;
            cm_clip_begin_read_data(cb, chosen, chosen_kind);
        } else {
            cm_clip_cancel_read(cb);
        }
        return;
    }

    if (cb->read_stage == CM_READ_DATA) {
        if (sev->property == None) {
            if (cb->read_kind == 0 && !cb->read_tried_string_fallback && cb->read_target != XA_STRING) {
                cb->read_tried_string_fallback = true;
                cm_clip_begin_read_data(cb, XA_STRING, 0);
                return;
            }
            if (cb->read_kind == 0 && cb->read_fallback_img_target != None) {
                Atom fb = cb->read_fallback_img_target;
                uint8_t fbk = cb->read_fallback_img_kind;
                cb->read_fallback_img_target = None;
                cm_clip_begin_read_data(cb, fb, fbk);
                return;
            }
            cm_clip_cancel_read(cb);
            return;
        }
        Atom actual_type = None;
        int actual_fmt = 0;
        unsigned long nitems = 0, bytes_after = 0;
        unsigned char *raw = NULL;
        int rc = XGetWindowProperty(
            cb->dpy, cb->win, sev->property, 0, (long)(CM_CLIP_MAX_BYTES / 4u + 1u), True,
            AnyPropertyType, &actual_type, &actual_fmt, &nitems, &bytes_after, &raw);
        if (rc != Success) {
            if (raw) XFree(raw);
            cm_clip_cancel_read(cb);
            return;
        }
        if (actual_type == cb->a_incr) {
            if (raw) XFree(raw);
            cb->read_stage = CM_READ_INCR;
            cb->incr_rx_len = 0;
            cb->read_deadline_us = cm_now_us() + 5000000ULL;
            XFlush(cb->dpy);
            return;
        }
        if (raw && actual_fmt == 8 && nitems > 0 && bytes_after == 0) {
            uint8_t kind = cb->read_kind;
            cm_clip_cancel_read(cb);
            cm_clip_emit_read(cb, kind, raw, (size_t)nitems);
        } else if (cb->read_kind == 0 && cb->read_fallback_img_target != None) {
            Atom fb = cb->read_fallback_img_target;
            uint8_t fbk = cb->read_fallback_img_kind;
            cb->read_fallback_img_target = None;
            cm_clip_begin_read_data(cb, fb, fbk);
        } else {
            cm_clip_cancel_read(cb);
        }
        if (raw) XFree(raw);
    }
}

static void cm_clip_handle_incr_recv(CmLinuxClipboard *cb, const XPropertyEvent *pev) {
    if (cb->read_stage != CM_READ_INCR || pev->window != cb->win
        || pev->atom != cb->read_prop || pev->state != PropertyNewValue) {
        return;
    }
    Atom actual_type = None;
    int actual_fmt = 0;
    unsigned long nitems = 0, bytes_after = 0;
    unsigned char *raw = NULL;
    int rc = XGetWindowProperty(
        cb->dpy, cb->win, cb->read_prop, 0, (long)(CM_CLIP_MAX_BYTES / 4u + 1u), True,
        AnyPropertyType, &actual_type, &actual_fmt, &nitems, &bytes_after, &raw);
    if (rc != Success) {
        if (raw) XFree(raw);
        cm_clip_cancel_read(cb);
        return;
    }
    if (nitems == 0) {
        if (raw) XFree(raw);
        uint8_t kind = cb->read_kind;
        size_t total = cb->incr_rx_len;
        cm_clip_cancel_read(cb);
        if (total > 0 && cb->incr_rx_buf) {
            cm_clip_emit_read(cb, kind, cb->incr_rx_buf, total);
        }
        return;
    }
    if (actual_fmt == 8 && raw && cb->incr_rx_len + (size_t)nitems <= CM_CLIP_MAX_BYTES) {
        size_t need = cb->incr_rx_len + (size_t)nitems;
        if (need > cb->incr_rx_cap) {
            size_t new_cap = cb->incr_rx_cap ? cb->incr_rx_cap * 2u : 65536u;
            while (new_cap < need) new_cap *= 2u;
            if (new_cap > CM_CLIP_MAX_BYTES) new_cap = CM_CLIP_MAX_BYTES;
            uint8_t *nb = (uint8_t *)realloc(cb->incr_rx_buf, new_cap);
            if (!nb) {
                XFree(raw);
                cm_clip_cancel_read(cb);
                return;
            }
            cb->incr_rx_buf = nb;
            cb->incr_rx_cap = new_cap;
        }
        memcpy(cb->incr_rx_buf + cb->incr_rx_len, raw, (size_t)nitems);
        cb->incr_rx_len += (size_t)nitems;
        cb->read_deadline_us = cm_now_us() + 5000000ULL;
    } else {
        cm_clip_cancel_read(cb);
    }
    if (raw) XFree(raw);
    XFlush(cb->dpy);
}

static void cm_clip_apply_pending_write(CmLinuxClipboard *cb) {
    uint8_t fmt = 0;
    uint8_t *data = NULL;
    size_t len = 0;
    uint32_t seq = 0;

    pthread_mutex_lock(&cb->lock);
    if (cb->has_pending_write) {
        cb->has_pending_write = false;
        seq = cb->pending_write_seq;
        fmt = cb->pending_format;
        data = cb->pending_data;
        len = cb->pending_len;
        cb->pending_data = NULL;
        cb->pending_len = 0;
    }
    pthread_mutex_unlock(&cb->lock);

    if (!data || len == 0) {
        free(data);
        return;
    }

    // Cancel any in-flight local read so it cannot complete afterward and overwrite this remote update.
    // Note: keep any active INCR sends alive — each holds its own heap copy so pasting apps finish cleanly.
    cm_clip_cancel_read(cb);
    cm_clip_clear_owned(cb);

    uint64_t png_hash = 0;
    uint64_t bmp_hash = 0;
    if (fmt == CM_CLIP_UTF8_TEXT) {
        cb->owned_utf8 = data;
        cb->owned_utf8_len = len;
        cb->owned_format = CM_CLIP_UTF8_TEXT;
        cb->has_owned = true;
    } else if (fmt == CM_CLIP_DIB_IMAGE) {
        cb->owned_bmp = cm_linux_dib_to_bmp(data, len, &cb->owned_bmp_len);
        cb->owned_png = cm_linux_dib_to_png(data, len, &cb->owned_png_len);
        free(data);
        if (cb->owned_png && cb->owned_png_len > 0) {
            png_hash = cm_fnv1a_64(cb->owned_png, cb->owned_png_len);
        }
        if (cb->owned_bmp && cb->owned_bmp_len > 0) {
            bmp_hash = cm_fnv1a_64(cb->owned_bmp, cb->owned_bmp_len);
        }
        if ((cb->owned_bmp && cb->owned_bmp_len > 0) || (cb->owned_png && cb->owned_png_len > 0)) {
            cb->owned_format = CM_CLIP_DIB_IMAGE;
            cb->has_owned = true;
        }
    } else {
        free(data);
    }

    pthread_mutex_lock(&cb->lock);
    if (cb->pending_write_seq == seq) {
        cb->last_written_png_hash = png_hash;
        cb->last_written_bmp_hash = bmp_hash;
    }
    pthread_mutex_unlock(&cb->lock);

    if (cb->has_owned) {
        cb->owned_timestamp = cm_x11_get_server_time(cb);
        XSetSelectionOwner(cb->dpy, cb->a_clipboard, cb->win, cb->owned_timestamp);
        if (XGetSelectionOwner(cb->dpy, cb->a_clipboard) != cb->win) {
            // Retry once with CurrentTime if timestamp was slightly stale.
            cb->owned_timestamp = CurrentTime;
            XSetSelectionOwner(cb->dpy, cb->a_clipboard, cb->win, CurrentTime);
        }
        XFlush(cb->dpy);
    }
}

static void *cm_clip_thread_main(void *arg) {
    CmLinuxClipboard *cb = (CmLinuxClipboard *)arg;

    cm_x11_ensure_init();
    Display *dpy = XOpenDisplay(NULL);
    if (!dpy) {
        pthread_mutex_lock(&cb->lock);
        cb->alive = false;
        pthread_mutex_unlock(&cb->lock);
        return NULL;
    }
    cb->dpy = dpy;

    int screen = DefaultScreen(dpy);
    Window root = RootWindow(dpy, screen);
    cb->win = XCreateSimpleWindow(dpy, root, -10, -10, 1, 1, 0, 0, 0);
    XSelectInput(dpy, cb->win, PropertyChangeMask);

    cb->a_clipboard = XInternAtom(dpy, "CLIPBOARD", False);
    cb->a_targets = XInternAtom(dpy, "TARGETS", False);
    cb->a_timestamp = XInternAtom(dpy, "TIMESTAMP", False);
    cb->a_multiple = XInternAtom(dpy, "MULTIPLE", False);
    cb->a_incr = XInternAtom(dpy, "INCR", False);
    cb->a_utf8 = XInternAtom(dpy, "UTF8_STRING", False);
    cb->a_text = XInternAtom(dpy, "TEXT", False);
    cb->a_text_plain_utf8 = XInternAtom(dpy, "text/plain;charset=utf-8", False);
    cb->a_text_plain = XInternAtom(dpy, "text/plain", False);
    cb->a_image_png = XInternAtom(dpy, "image/png", False);
    cb->a_image_bmp = XInternAtom(dpy, "image/bmp", False);
    cb->a_image_xbmp = XInternAtom(dpy, "image/x-bmp", False);
    cb->a_prop_sel[0] = XInternAtom(dpy, "CM_CLIP_SEL_0", False);
    cb->a_prop_sel[1] = XInternAtom(dpy, "CM_CLIP_SEL_1", False);
    cb->a_prop_sel[2] = XInternAtom(dpy, "CM_CLIP_SEL_2", False);
    cb->a_prop_sel[3] = XInternAtom(dpy, "CM_CLIP_SEL_3", False);
    cb->a_prop_ts = XInternAtom(dpy, "CM_CLIP_TS", False);
    cb->a_atom_pair = XInternAtom(dpy, "ATOM_PAIR", False);

    long max_req = XExtendedMaxRequestSize(dpy);
    if (max_req <= 0) max_req = XMaxRequestSize(dpy);
    size_t max_bytes = (max_req > 64) ? (size_t)(max_req - 64) * 4u : CM_X11_INCR_CHUNK;
    if (max_bytes > CM_X11_INCR_CHUNK) max_bytes = CM_X11_INCR_CHUNK;
    if (max_bytes < 16384u) max_bytes = 16384u;
    cb->max_single_prop = max_bytes;

    int ev_base = 0, err_base = 0;
    if (XFixesQueryExtension(dpy, &ev_base, &err_base)) {
        cb->has_xfixes = true;
        cb->xfixes_ev_base = ev_base;
        XFixesSelectSelectionInput(dpy, cb->win, cb->a_clipboard, XFixesSetSelectionOwnerNotifyMask);
    }
    XFlush(dpy);

    pthread_mutex_lock(&cb->lock);
    cb->alive = true;
    pthread_mutex_unlock(&cb->lock);

    int xfd = ConnectionNumber(dpy);
    bool x11_dead = false;
    while (true) {
        pthread_mutex_lock(&cb->lock);
        bool should_stop = cb->stop;
        bool has_write = cb->has_pending_write;
        pthread_mutex_unlock(&cb->lock);
        if (should_stop) break;
        if (has_write) {
            cm_clip_apply_pending_write(cb);
        }

        while (XPending(dpy) > 0) {
            XEvent ev;
            XNextEvent(dpy, &ev);
            if (ev.type == SelectionRequest) {
                cm_clip_handle_selection_request(cb, &ev.xselectionrequest);
            } else if (ev.type == SelectionClear) {
                if (ev.xselectionclear.selection == cb->a_clipboard && cb->has_owned) {
                    bool is_stale = false;
                    if (cb->owned_timestamp != CurrentTime && ev.xselectionclear.time != CurrentTime) {
                        if ((int32_t)(ev.xselectionclear.time - cb->owned_timestamp) < 0) {
                            is_stale = true;
                        }
                    } else if (XGetSelectionOwner(cb->dpy, cb->a_clipboard) == cb->win) {
                        is_stale = true;
                    }
                    if (!is_stale) {
                        cm_clip_clear_owned(cb);
                    }
                }
            } else if (ev.type == SelectionNotify) {
                cm_clip_handle_selection_notify(cb, &ev.xselection);
            } else if (ev.type == PropertyNotify) {
                if (ev.xproperty.window == cb->win) {
                    cm_clip_handle_incr_recv(cb, &ev.xproperty);
                } else {
                    cm_clip_handle_incr_send_step(cb, &ev.xproperty);
                }
            } else if (cb->has_xfixes && ev.type == cb->xfixes_ev_base + XFixesSelectionNotify) {
                XFixesSelectionNotifyEvent *xfe = (XFixesSelectionNotifyEvent *)&ev;
                if (xfe->selection == cb->a_clipboard
                    && xfe->subtype == XFixesSetSelectionOwnerNotify) {
                    if (xfe->owner == cb->win) {
                        if (cb->has_owned && cb->owned_timestamp == CurrentTime
                            && xfe->selection_timestamp != CurrentTime) {
                            cb->owned_timestamp = xfe->selection_timestamp;
                        }
                    } else if (xfe->owner != None) {
                        bool is_stale = cb->has_owned
                            && cb->owned_timestamp != CurrentTime
                            && xfe->selection_timestamp != CurrentTime
                            && (int32_t)(xfe->selection_timestamp - cb->owned_timestamp) < 0;
                        if (!is_stale) {
                            cm_clip_cancel_read(cb);
                            cb->read_gen++;
                            cb->read_prop = cb->a_prop_sel[cb->read_gen & 3u];
                            cb->read_req_time = xfe->selection_timestamp
                                ? xfe->selection_timestamp
                                : CurrentTime;
                            cb->read_stage = CM_READ_TARGETS;
                            cb->read_deadline_us = cm_now_us() + 3000000ULL;
                            XDeleteProperty(cb->dpy, cb->win, cb->read_prop);
                            XConvertSelection(
                                cb->dpy, cb->a_clipboard, cb->a_targets, cb->read_prop, cb->win,
                                cb->read_req_time);
                            XFlush(cb->dpy);
                        }
                    }
                }
            }
        }

        uint64_t now = cm_now_us();
        if (cb->read_stage != CM_READ_IDLE && cb->read_deadline_us > 0 && now >= cb->read_deadline_us) {
            cm_clip_cancel_read(cb);
        }
        bool expired_incr = false;
        for (int i = 0; i < CM_X11_MAX_INCR_SEND; i++) {
            if (cb->incr_sends[i].active && now >= cb->incr_sends[i].deadline_us) {
                cm_clip_clear_incr_slot(cb, &cb->incr_sends[i], true);
                expired_incr = true;
            }
        }
        if (expired_incr) {
            XFlush(cb->dpy);
        }

        int timeout_ms = (cb->read_stage != CM_READ_IDLE) ? 200 : 1000;
        struct pollfd pfds[2] = {
            {.fd = xfd, .events = POLLIN},
            {.fd = cb->wake_pipe[0], .events = POLLIN},
        };
        int prc = poll(pfds, 2, timeout_ms);
        if (prc > 0) {
            if (pfds[1].revents & POLLIN) {
                char drain[64];
                while (read(cb->wake_pipe[0], drain, sizeof(drain)) > 0) {}
            }
            if (pfds[0].revents & (POLLERR | POLLHUP | POLLNVAL)) {
                x11_dead = true;
                break;
            }
        }
    }

    for (int i = 0; i < CM_X11_MAX_INCR_SEND; i++) {
        cm_clip_clear_incr_slot(cb, &cb->incr_sends[i], !x11_dead);
    }
    cm_clip_clear_owned(cb);
    free(cb->incr_rx_buf);
    cb->incr_rx_buf = NULL;
    if (!x11_dead) {
        if (cb->win) {
            XDestroyWindow(dpy, cb->win);
            cb->win = None;
        }
        XCloseDisplay(dpy);
    } else if (xfd >= 0) {
        // Avoid calling XCloseDisplay on a dead X11 socket (Xlib default IO error calls exit(1)).
        close(xfd);
    }
    cb->dpy = NULL;

    pthread_mutex_lock(&cb->lock);
    cb->alive = false;
    pthread_mutex_unlock(&cb->lock);
    return NULL;
}

static void cm_clip_wake(CmLinuxClipboard *cb) {
    if (!cb || cb->wake_pipe[1] < 0) return;
    char b = 'W';
    ssize_t _ignored = write(cb->wake_pipe[1], &b, 1);
    (void)_ignored;
}

CmLinuxClipboard *cm_linux_clipboard_open(void) {
    CmLinuxClipboard *cb = (CmLinuxClipboard *)calloc(1, sizeof(CmLinuxClipboard));
    if (!cb) return NULL;
    cb->wake_pipe[0] = -1;
    cb->wake_pipe[1] = -1;

    if (pipe(cb->wake_pipe) != 0) {
        free(cb);
        return NULL;
    }
    for (int i = 0; i < 2; i++) {
        int fl = fcntl(cb->wake_pipe[i], F_GETFL, 0);
        if (fl >= 0) fcntl(cb->wake_pipe[i], F_SETFL, fl | O_NONBLOCK);
        int fdfl = fcntl(cb->wake_pipe[i], F_GETFD, 0);
        if (fdfl >= 0) fcntl(cb->wake_pipe[i], F_SETFD, fdfl | FD_CLOEXEC);
    }

    pthread_mutex_init(&cb->lock, NULL);
    cb->alive = true; // optimistic until thread checks XOpenDisplay
    if (pthread_create(&cb->thread, NULL, cm_clip_thread_main, cb) != 0) {
        pthread_mutex_destroy(&cb->lock);
        close(cb->wake_pipe[0]);
        close(cb->wake_pipe[1]);
        free(cb);
        return NULL;
    }
    cb->thread_started = true;
    return cb;
}

uint8_t cm_linux_clipboard_is_alive(CmLinuxClipboard *cb) {
    if (!cb) return 0;
    pthread_mutex_lock(&cb->lock);
    uint8_t ok = cb->alive ? 1 : 0;
    pthread_mutex_unlock(&cb->lock);
    return ok;
}

uint8_t cm_linux_clipboard_write(CmLinuxClipboard *cb, uint8_t format, const uint8_t *data, size_t len) {
    if (!cb || !data || len == 0 || len > CM_CLIP_MAX_BYTES) return 0;
    if (format != CM_CLIP_UTF8_TEXT && format != CM_CLIP_DIB_IMAGE) return 0;

    uint8_t *copy = (uint8_t *)malloc(len);
    if (!copy) return 0;
    memcpy(copy, data, len);
    uint64_t hash = cm_fnv1a_64(data, len);

    pthread_mutex_lock(&cb->lock);
    if (!cb->alive) {
        pthread_mutex_unlock(&cb->lock);
        free(copy);
        return 0;
    }
    free(cb->pending_data);
    cb->pending_data = copy;
    cb->pending_len = len;
    cb->pending_format = format;
    cb->has_pending_write = true;
    cb->pending_write_seq++;
    cb->last_written_hash = hash;
    cb->last_written_png_hash = 0;
    cb->last_written_bmp_hash = 0;
    // Drop any stale queued local copy so it cannot race out after this newer remote update.
    free(cb->out_data);
    cb->out_data = NULL;
    cb->out_len = 0;
    cb->has_outgoing = false;
    pthread_mutex_unlock(&cb->lock);

    cm_clip_wake(cb);
    return 1;
}

// Non-blocking pop of a locally copied Linux clipboard payload.
// On success returns 1 and writes a malloc'd buffer into *out_ptr (free via cm_linux_free).
uint8_t cm_linux_clipboard_take(
    CmLinuxClipboard *cb,
    uint8_t *out_format,
    uint8_t **out_ptr,
    size_t *out_len
) {
    if (out_ptr) *out_ptr = NULL;
    if (out_len) *out_len = 0;
    if (!cb || !out_format || !out_ptr || !out_len) return 0;

    pthread_mutex_lock(&cb->lock);
    if (!cb->has_outgoing || !cb->out_data || cb->out_len == 0) {
        pthread_mutex_unlock(&cb->lock);
        return 0;
    }
    *out_format = cb->out_format;
    *out_ptr = cb->out_data;
    *out_len = cb->out_len;
    cb->out_data = NULL;
    cb->out_len = 0;
    cb->has_outgoing = false;
    pthread_mutex_unlock(&cb->lock);
    return 1;
}

void cm_linux_clipboard_drain(CmLinuxClipboard *cb) {
    if (!cb) return;
    pthread_mutex_lock(&cb->lock);
    free(cb->out_data);
    cb->out_data = NULL;
    cb->out_len = 0;
    cb->has_outgoing = false;
    cb->last_written_hash = 0;
    cb->last_written_png_hash = 0;
    cb->last_written_bmp_hash = 0;
    cb->last_emitted_hash = 0;
    cb->last_emitted_us = 0;
    pthread_mutex_unlock(&cb->lock);
}

void cm_linux_clipboard_close(CmLinuxClipboard *cb) {
    if (!cb) return;
    pthread_mutex_lock(&cb->lock);
    cb->stop = true;
    pthread_mutex_unlock(&cb->lock);
    cm_clip_wake(cb);

    if (cb->thread_started) {
        pthread_join(cb->thread, NULL);
        cb->thread_started = false;
    }
    pthread_mutex_lock(&cb->lock);
    free(cb->pending_data);
    cb->pending_data = NULL;
    free(cb->out_data);
    cb->out_data = NULL;
    pthread_mutex_unlock(&cb->lock);
    pthread_mutex_destroy(&cb->lock);
    if (cb->wake_pipe[0] >= 0) close(cb->wake_pipe[0]);
    if (cb->wake_pipe[1] >= 0) close(cb->wake_pipe[1]);
    free(cb);
}
