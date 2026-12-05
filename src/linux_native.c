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
#include <math.h>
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
