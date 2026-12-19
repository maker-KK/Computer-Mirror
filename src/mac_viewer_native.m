// Computer Mirror v2.0 — Native Zero-Copy macOS Viewer (Apple Silicon & Intel, macOS 13.0+).
//
// Zero external dependencies! Built directly on Apple system frameworks:
// - VideoToolbox (`VTDecompressionSession`) Hardware HEVC / H.264 -> IOSurface CVPixelBuffer
// - QuartzCore (`CALayer.contents = IOSurface`) Zero-Copy WindowServer presentation
// - AudioToolbox (`AudioQueue`) 48 kHz Stereo Low-Latency PCM Playback
// - AppKit (`NSWindow` + `NSView` + `NSOpenPanel` + `NSPasteboard` + Drag & Drop)
//
// Licensed under either of Apache License 2.0 or MIT license at your option.

#import <AppKit/AppKit.h>
#import <AudioToolbox/AudioToolbox.h>
#import <CoreImage/CoreImage.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <QuartzCore/QuartzCore.h>
#import <VideoToolbox/VideoToolbox.h>
#import <mach/mach_time.h>

#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

// ============================================================================
// 1. Hardware VideoToolbox Decoder (Annex-B HEVC / H.264 -> IOSurface BGRA)
// ============================================================================

typedef struct CmMacDecoder {
    uint8_t codec; // 1 = H.264, 2 = HEVC
    CMVideoFormatDescriptionRef fmt_desc;
    VTDecompressionSessionRef session;
    uint8_t *vps;
    size_t vps_len;
    uint8_t *sps;
    size_t sps_len;
    uint8_t *pps;
    size_t pps_len;
    CVPixelBufferRef last_frame;
    uint32_t out_width;
    uint32_t out_height;
    char name[64];
} CmMacDecoder;

static double cm_mach_to_us(uint64_t ticks) {
    static mach_timebase_info_data_t tb = {0, 0};
    if (tb.denom == 0) {
        mach_timebase_info(&tb);
    }
    return ((double)ticks * (double)tb.numer) / ((double)tb.denom * 1000.0);
}

static void cm_decoder_output_cb(
    void *decompressionOutputRefCon,
    void *sourceFrameRefCon,
    OSStatus status,
    VTDecodeInfoFlags infoFlags,
    CVImageBufferRef imageBuffer,
    CMTime presentationTimeStamp,
    CMTime presentationDuration
) {
    (void)sourceFrameRefCon;
    (void)infoFlags;
    (void)presentationTimeStamp;
    (void)presentationDuration;
    CmMacDecoder *dec = (CmMacDecoder *)decompressionOutputRefCon;
    if (!dec || status != noErr || !imageBuffer) {
        return;
    }
    if (dec->last_frame) {
        CVPixelBufferRelease(dec->last_frame);
    }
    dec->last_frame = CVPixelBufferRetain(imageBuffer);
    dec->out_width = (uint32_t)CVPixelBufferGetWidth(imageBuffer);
    dec->out_height = (uint32_t)CVPixelBufferGetHeight(imageBuffer);
}

static void cm_decoder_reset_session(CmMacDecoder *dec) {
    if (dec->session) {
        VTDecompressionSessionInvalidate(dec->session);
        CFRelease(dec->session);
        dec->session = NULL;
    }
    if (dec->fmt_desc) {
        CFRelease(dec->fmt_desc);
        dec->fmt_desc = NULL;
    }
}

static bool cm_decoder_ensure_session(CmMacDecoder *dec) {
    if (dec->session && dec->fmt_desc) {
        return true;
    }
    CMVideoFormatDescriptionRef new_desc = NULL;
    OSStatus st = -1;
    if (dec->codec == 2) {
        if (!dec->vps || !dec->sps || !dec->pps) {
            return false;
        }
        const uint8_t *ptrs[3] = {dec->vps, dec->sps, dec->pps};
        size_t sizes[3] = {dec->vps_len, dec->sps_len, dec->pps_len};
        st = CMVideoFormatDescriptionCreateFromHEVCParameterSets(
            kCFAllocatorDefault, 3, ptrs, sizes, 4, NULL, &new_desc);
    } else if (dec->codec == 1) {
        if (!dec->sps || !dec->pps) {
            return false;
        }
        const uint8_t *ptrs[2] = {dec->sps, dec->pps};
        size_t sizes[2] = {dec->sps_len, dec->pps_len};
        st = CMVideoFormatDescriptionCreateFromH264ParameterSets(
            kCFAllocatorDefault, 2, ptrs, sizes, 4, &new_desc);
    }
    if (st != noErr || !new_desc) {
        return false;
    }

    VTDecompressionSessionRef sess = NULL;
    @autoreleasepool {
        NSDictionary *decoderSpec = @{
            (__bridge NSString *)kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: @YES,
        };
        NSDictionary *destAttrs = @{
            (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_32BGRA),
            (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey: @{},
        };
        VTDecompressionOutputCallbackRecord cb = {
            .decompressionOutputCallback = cm_decoder_output_cb,
            .decompressionOutputRefCon = dec,
        };
        st = VTDecompressionSessionCreate(
            kCFAllocatorDefault,
            new_desc,
            (__bridge CFDictionaryRef)decoderSpec,
            (__bridge CFDictionaryRef)destAttrs,
            &cb,
            &sess);
    }
    if (st != noErr || !sess) {
        CFRelease(new_desc);
        return false;
    }
    VTSessionSetProperty(sess, kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue);

    cm_decoder_reset_session(dec);
    dec->fmt_desc = new_desc;
    dec->session = sess;
    snprintf(
        dec->name,
        sizeof(dec->name),
        "Apple VideoToolbox %s (HW)",
        dec->codec == 2 ? "HEVC" : "H.264");
    return true;
}

static bool cm_replace_buf(uint8_t **dst, size_t *dst_len, const uint8_t *src, size_t len) {
    if (*dst && *dst_len == len && memcmp(*dst, src, len) == 0) {
        return false; // unchanged
    }
    free(*dst);
    *dst = (uint8_t *)malloc(len);
    if (!*dst) {
        *dst_len = 0;
        return false;
    }
    memcpy(*dst, src, len);
    *dst_len = len;
    return true;
}

CmMacDecoder *cm_mac_decoder_create(uint8_t codec) {
    if (codec != 1 && codec != 2) {
        return NULL;
    }
    CmMacDecoder *dec = (CmMacDecoder *)calloc(1, sizeof(CmMacDecoder));
    if (!dec) return NULL;
    dec->codec = codec;
    snprintf(
        dec->name,
        sizeof(dec->name),
        "Apple VideoToolbox %s",
        codec == 2 ? "HEVC" : "H.264");
    return dec;
}

void cm_mac_decoder_destroy(CmMacDecoder *dec) {
    if (!dec) return;
    cm_decoder_reset_session(dec);
    if (dec->last_frame) {
        CVPixelBufferRelease(dec->last_frame);
        dec->last_frame = NULL;
    }
    free(dec->vps);
    free(dec->sps);
    free(dec->pps);
    free(dec);
}

void cm_mac_decoder_name(CmMacDecoder *dec, char *out_buf, size_t out_len) {
    if (!dec || !out_buf || out_len == 0) return;
    strlcpy(out_buf, dec->name, out_len);
}

// Decodes an Annex-B access unit. Returns retained CVPixelBufferRef on success (caller must release
// via cm_mac_pixel_buffer_release) or NULL if waiting for parameter sets / error.
void *cm_mac_decoder_decode_annexb(
    CmMacDecoder *dec,
    const uint8_t *data,
    size_t len,
    uint32_t *out_decode_us,
    uint32_t *out_w,
    uint32_t *out_h
) {
    if (!dec || !data || len < 4) return NULL;

    // Parse Annex-B start codes into raw NAL slices (stack fast-path + dynamic heap growth)
    typedef struct { const uint8_t *ptr; size_t len; bool keep; } NalSlice;
    NalSlice stack_nals[64];
    NalSlice *nals = stack_nals;
    size_t nal_cap = 64;
    size_t nal_count = 0;

    size_t i = 0;
    size_t cur_start = SIZE_MAX;
    while (i + 3 <= len) {
        size_t sc_len = 0;
        if (i + 4 <= len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1) {
            sc_len = 4;
        } else if (data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1) {
            sc_len = 3;
        }
        if (sc_len > 0) {
            if (cur_start != SIZE_MAX && i > cur_start) {
                if (nal_count == nal_cap) {
                    size_t next_cap = nal_cap * 2;
                    NalSlice *grown = (nals == stack_nals)
                        ? (NalSlice *)malloc(next_cap * sizeof(NalSlice))
                        : (NalSlice *)realloc(nals, next_cap * sizeof(NalSlice));
                    if (!grown) {
                        if (nals != stack_nals) free(nals);
                        return NULL;
                    }
                    if (nals == stack_nals) {
                        memcpy(grown, stack_nals, nal_count * sizeof(NalSlice));
                    }
                    nals = grown;
                    nal_cap = next_cap;
                }
                nals[nal_count].ptr = data + cur_start;
                nals[nal_count].len = i - cur_start;
                nals[nal_count].keep = false;
                nal_count++;
            }
            i += sc_len;
            cur_start = i;
        } else {
            i++;
        }
    }
    if (cur_start != SIZE_MAX && len > cur_start) {
        if (nal_count == nal_cap) {
            size_t next_cap = nal_cap * 2;
            NalSlice *grown = (nals == stack_nals)
                ? (NalSlice *)malloc(next_cap * sizeof(NalSlice))
                : (NalSlice *)realloc(nals, next_cap * sizeof(NalSlice));
            if (!grown) {
                if (nals != stack_nals) free(nals);
                return NULL;
            }
            if (nals == stack_nals) {
                memcpy(grown, stack_nals, nal_count * sizeof(NalSlice));
            }
            nals = grown;
            nal_cap = next_cap;
        }
        nals[nal_count].ptr = data + cur_start;
        nals[nal_count].len = len - cur_start;
        nals[nal_count].keep = false;
        nal_count++;
    }
    if (nal_count == 0) {
        if (nals != stack_nals) free(nals);
        return NULL;
    }

    // Separate parameter sets from VCL NALs and build 4-byte length-prefixed AVCC/HVCC payload
    bool ps_changed = false;
    size_t avcc_total = 0;
    for (size_t k = 0; k < nal_count; k++) {
        const uint8_t *p = nals[k].ptr;
        size_t nlen = nals[k].len;
        if (nlen == 0) continue;
        if (dec->codec == 2) {
            uint8_t ntype = (p[0] >> 1) & 0x3F;
            if (ntype == 32) {
                if (cm_replace_buf(&dec->vps, &dec->vps_len, p, nlen)) ps_changed = true;
            } else if (ntype == 33) {
                if (cm_replace_buf(&dec->sps, &dec->sps_len, p, nlen)) ps_changed = true;
            } else if (ntype == 34) {
                if (cm_replace_buf(&dec->pps, &dec->pps_len, p, nlen)) ps_changed = true;
            } else if (ntype != 35) { // skip AUD
                nals[k].keep = true;
                avcc_total += 4 + nlen;
            }
        } else {
            uint8_t ntype = p[0] & 0x1F;
            if (ntype == 7) {
                if (cm_replace_buf(&dec->sps, &dec->sps_len, p, nlen)) ps_changed = true;
            } else if (ntype == 8) {
                if (cm_replace_buf(&dec->pps, &dec->pps_len, p, nlen)) ps_changed = true;
            } else if (ntype != 9) { // skip AUD
                nals[k].keep = true;
                avcc_total += 4 + nlen;
            }
        }
    }

    if (ps_changed) {
        cm_decoder_reset_session(dec);
    }
    if (avcc_total == 0 || !cm_decoder_ensure_session(dec)) {
        if (nals != stack_nals) free(nals);
        return NULL;
    }

    uint8_t *avcc = (uint8_t *)malloc(avcc_total);
    if (!avcc) {
        if (nals != stack_nals) free(nals);
        return NULL;
    }
    size_t pos = 0;
    for (size_t k = 0; k < nal_count; k++) {
        if (!nals[k].keep) continue;
        uint32_t nl = (uint32_t)nals[k].len;
        avcc[pos] = (uint8_t)((nl >> 24) & 0xFF);
        avcc[pos + 1] = (uint8_t)((nl >> 16) & 0xFF);
        avcc[pos + 2] = (uint8_t)((nl >> 8) & 0xFF);
        avcc[pos + 3] = (uint8_t)(nl & 0xFF);
        memcpy(avcc + pos + 4, nals[k].ptr, nl);
        pos += 4 + nl;
    }
    if (nals != stack_nals) free(nals);

    CMBlockBufferRef block_buf = NULL;
    OSStatus st = CMBlockBufferCreateWithMemoryBlock(
        kCFAllocatorDefault,
        avcc,
        avcc_total,
        kCFAllocatorMalloc,
        NULL,
        0,
        avcc_total,
        0,
        &block_buf);
    if (st != noErr || !block_buf) {
        free(avcc);
        return NULL;
    }

    CMSampleBufferRef sample_buf = NULL;
    const size_t sample_size = avcc_total;
    st = CMSampleBufferCreateReady(
        kCFAllocatorDefault,
        block_buf,
        dec->fmt_desc,
        1,
        0,
        NULL,
        1,
        &sample_size,
        &sample_buf);
    CFRelease(block_buf);
    if (st != noErr || !sample_buf) {
        return NULL;
    }

    if (dec->last_frame) {
        CVPixelBufferRelease(dec->last_frame);
        dec->last_frame = NULL;
    }

    uint64_t t0 = mach_absolute_time();
    VTDecodeInfoFlags flags_out = 0;
    st = VTDecompressionSessionDecodeFrame(dec->session, sample_buf, 0, NULL, &flags_out);
    CFRelease(sample_buf);
    uint64_t dt = mach_absolute_time() - t0;

    if (st == kVTInvalidSessionErr || st == kVTVideoDecoderMalfunctionErr) {
        cm_decoder_reset_session(dec);
        return NULL;
    }
    if (st != noErr || !dec->last_frame) {
        return NULL;
    }
    if (out_decode_us) {
        *out_decode_us = (uint32_t)cm_mach_to_us(dt);
    }
    if (out_w) *out_w = dec->out_width;
    if (out_h) *out_h = dec->out_height;

    CVPixelBufferRef result = dec->last_frame;
    dec->last_frame = NULL;
    return (void *)result;
}

void cm_mac_pixel_buffer_release(void *pb) {
    if (pb) {
        CVPixelBufferRelease((CVPixelBufferRef)pb);
    }
}

uint8_t cm_mac_pixel_buffer_to_jpeg(
    void *pb,
    uint32_t max_w,
    float quality,
    uint8_t **out_ptr,
    size_t *out_len
) {
    if (!pb || !out_ptr || !out_len) return 0;
    *out_ptr = NULL;
    *out_len = 0;
    @autoreleasepool {
        CIImage *img = [CIImage imageWithCVPixelBuffer:(CVPixelBufferRef)pb];
        if (!img) return 0;
        CGRect ext = img.extent;
        if (max_w > 0 && ext.size.width > (CGFloat)max_w) {
            CGFloat scale = (CGFloat)max_w / ext.size.width;
            img = [img imageByApplyingTransform:CGAffineTransformMakeScale(scale, scale)];
        }
        static CIContext *s_ci_ctx = nil;
        static dispatch_once_t onceToken;
        dispatch_once(&onceToken, ^{
            s_ci_ctx = [CIContext contextWithOptions:@{kCIContextUseSoftwareRenderer: @NO}];
        });
        CGColorSpaceRef cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        if (!cs) return 0;
        NSDictionary *opts = @{(id)kCGImageDestinationLossyCompressionQuality: @(quality)};
        NSData *jpg = [s_ci_ctx JPEGRepresentationOfImage:img colorSpace:cs options:opts];
        CGColorSpaceRelease(cs);
        if (!jpg || jpg.length == 0) return 0;
        uint8_t *buf = (uint8_t *)malloc(jpg.length);
        if (!buf) return 0;
        memcpy(buf, jpg.bytes, jpg.length);
        *out_ptr = buf;
        *out_len = jpg.length;
        return 1;
    }
}

// ============================================================================
// 2. Native macOS 48 kHz Stereo AudioQueue Playback (Zero Virtual Drivers)
// ============================================================================

#define CM_AQ_BUFFERS 4
#define CM_AQ_FRAME_SAMPLES 480 // 5ms stereo @ 48kHz = 240 frames * 2 ch
#define CM_AQ_RING_SAMPLES (480 * 24) // 120ms ring capacity

typedef struct CmMacAudioPlayer {
    AudioQueueRef queue;
    AudioQueueBufferRef bufs[CM_AQ_BUFFERS];
    pthread_mutex_t lock;
    int16_t ring[CM_AQ_RING_SAMPLES];
    size_t rd;
    size_t wr;
    size_t count;
    _Atomic bool stopped;
} CmMacAudioPlayer;

static void cm_aq_callback(void *inUserData, AudioQueueRef inAQ, AudioQueueBufferRef inBuffer) {
    CmMacAudioPlayer *p = (CmMacAudioPlayer *)inUserData;
    if (!p || atomic_load_explicit(&p->stopped, memory_order_acquire)) return;
    int16_t *dst = (int16_t *)inBuffer->mAudioData;
    size_t want = CM_AQ_FRAME_SAMPLES;

    pthread_mutex_lock(&p->lock);
    size_t avail = p->count < want ? p->count : want;
    for (size_t i = 0; i < avail; i++) {
        dst[i] = p->ring[p->rd];
        p->rd = (p->rd + 1) % CM_AQ_RING_SAMPLES;
    }
    p->count -= avail;
    pthread_mutex_unlock(&p->lock);

    if (avail < want) {
        memset(dst + avail, 0, (want - avail) * sizeof(int16_t));
    }
    inBuffer->mAudioDataByteSize = (UInt32)(want * sizeof(int16_t));
    AudioQueueEnqueueBuffer(inAQ, inBuffer, 0, NULL);
}

CmMacAudioPlayer *cm_mac_audio_player_create(void) {
    CmMacAudioPlayer *p = (CmMacAudioPlayer *)calloc(1, sizeof(CmMacAudioPlayer));
    if (!p) return NULL;
    pthread_mutex_init(&p->lock, NULL);

    AudioStreamBasicDescription fmt;
    memset(&fmt, 0, sizeof(fmt));
    fmt.mSampleRate = 48000.0;
    fmt.mFormatID = kAudioFormatLinearPCM;
    fmt.mFormatFlags = kLinearPCMFormatFlagIsSignedInteger | kLinearPCMFormatFlagIsPacked;
    fmt.mBitsPerChannel = 16;
    fmt.mChannelsPerFrame = 2;
    fmt.mBytesPerFrame = 4;
    fmt.mFramesPerPacket = 1;
    fmt.mBytesPerPacket = 4;

    OSStatus st = AudioQueueNewOutput(&fmt, cm_aq_callback, p, NULL, NULL, 0, &p->queue);
    if (st != noErr || !p->queue) {
        pthread_mutex_destroy(&p->lock);
        free(p);
        return NULL;
    }
    UInt32 buf_bytes = (UInt32)(CM_AQ_FRAME_SAMPLES * sizeof(int16_t));
    for (int i = 0; i < CM_AQ_BUFFERS; i++) {
        st = AudioQueueAllocateBuffer(p->queue, buf_bytes, &p->bufs[i]);
        if (st != noErr || !p->bufs[i]) {
            AudioQueueDispose(p->queue, true);
            pthread_mutex_destroy(&p->lock);
            free(p);
            return NULL;
        }
        memset(p->bufs[i]->mAudioData, 0, buf_bytes);
        p->bufs[i]->mAudioDataByteSize = buf_bytes;
        AudioQueueEnqueueBuffer(p->queue, p->bufs[i], 0, NULL);
    }
    if (AudioQueueStart(p->queue, NULL) != noErr) {
        AudioQueueDispose(p->queue, true);
        pthread_mutex_destroy(&p->lock);
        free(p);
        return NULL;
    }
    return p;
}

void cm_mac_audio_player_push(CmMacAudioPlayer *p, const int16_t *samples, size_t count) {
    if (!p || !samples || count == 0) return;
    pthread_mutex_lock(&p->lock);
    for (size_t i = 0; i < count; i++) {
        if (p->count == CM_AQ_RING_SAMPLES) {
            p->rd = (p->rd + 1) % CM_AQ_RING_SAMPLES;
            p->count--;
        }
        p->ring[p->wr] = samples[i];
        p->wr = (p->wr + 1) % CM_AQ_RING_SAMPLES;
        p->count++;
    }
    pthread_mutex_unlock(&p->lock);
}

void cm_mac_audio_player_destroy(CmMacAudioPlayer *p) {
    if (!p) return;
    atomic_store_explicit(&p->stopped, true, memory_order_release);
    if (p->queue) {
        AudioQueueStop(p->queue, true);
        AudioQueueDispose(p->queue, true);
        p->queue = NULL;
    }
    pthread_mutex_destroy(&p->lock);
    free(p);
}

// ============================================================================
// 3. macOS keyCode -> PS/2 Set 1 Scancode & Windows VK Translation
// ============================================================================

static bool cm_mac_kc_to_wire(
    uint16_t kc,
    bool is_macos_host,
    uint16_t *out_sc,
    uint16_t *out_vk,
    uint8_t *out_ext
) {
    *out_ext = 0;
    switch (kc) {
        // Letters
        case 0:  *out_sc = 0x1E; *out_vk = 'A'; return true;
        case 11: *out_sc = 0x30; *out_vk = 'B'; return true;
        case 8:  *out_sc = 0x2E; *out_vk = 'C'; return true;
        case 2:  *out_sc = 0x20; *out_vk = 'D'; return true;
        case 14: *out_sc = 0x12; *out_vk = 'E'; return true;
        case 3:  *out_sc = 0x21; *out_vk = 'F'; return true;
        case 5:  *out_sc = 0x22; *out_vk = 'G'; return true;
        case 4:  *out_sc = 0x23; *out_vk = 'H'; return true;
        case 34: *out_sc = 0x17; *out_vk = 'I'; return true;
        case 38: *out_sc = 0x24; *out_vk = 'J'; return true;
        case 40: *out_sc = 0x25; *out_vk = 'K'; return true;
        case 37: *out_sc = 0x26; *out_vk = 'L'; return true;
        case 46: *out_sc = 0x32; *out_vk = 'M'; return true;
        case 45: *out_sc = 0x31; *out_vk = 'N'; return true;
        case 31: *out_sc = 0x18; *out_vk = 'O'; return true;
        case 35: *out_sc = 0x19; *out_vk = 'P'; return true;
        case 12: *out_sc = 0x10; *out_vk = 'Q'; return true;
        case 15: *out_sc = 0x13; *out_vk = 'R'; return true;
        case 1:  *out_sc = 0x1F; *out_vk = 'S'; return true;
        case 17: *out_sc = 0x14; *out_vk = 'T'; return true;
        case 32: *out_sc = 0x16; *out_vk = 'U'; return true;
        case 9:  *out_sc = 0x2F; *out_vk = 'V'; return true;
        case 13: *out_sc = 0x11; *out_vk = 'W'; return true;
        case 7:  *out_sc = 0x2D; *out_vk = 'X'; return true;
        case 16: *out_sc = 0x15; *out_vk = 'Y'; return true;
        case 6:  *out_sc = 0x2C; *out_vk = 'Z'; return true;
        // Digits
        case 18: *out_sc = 0x02; *out_vk = '1'; return true;
        case 19: *out_sc = 0x03; *out_vk = '2'; return true;
        case 20: *out_sc = 0x04; *out_vk = '3'; return true;
        case 21: *out_sc = 0x05; *out_vk = '4'; return true;
        case 23: *out_sc = 0x06; *out_vk = '5'; return true;
        case 22: *out_sc = 0x07; *out_vk = '6'; return true;
        case 26: *out_sc = 0x08; *out_vk = '7'; return true;
        case 28: *out_sc = 0x09; *out_vk = '8'; return true;
        case 25: *out_sc = 0x0A; *out_vk = '9'; return true;
        case 29: *out_sc = 0x0B; *out_vk = '0'; return true;
        // Punctuation & controls
        case 53: *out_sc = 0x01; *out_vk = 0x1B; return true; // Esc
        case 27: *out_sc = 0x0C; *out_vk = 0xBD; return true; // -
        case 24: *out_sc = 0x0D; *out_vk = 0xBB; return true; // =
        case 51: *out_sc = 0x0E; *out_vk = 0x08; return true; // Backspace
        case 48: *out_sc = 0x0F; *out_vk = 0x09; return true; // Tab
        case 33: *out_sc = 0x1A; *out_vk = 0xDB; return true; // [
        case 30: *out_sc = 0x1B; *out_vk = 0xDD; return true; // ]
        case 36: *out_sc = 0x1C; *out_vk = 0x0D; return true; // Return
        case 41: *out_sc = 0x27; *out_vk = 0xBA; return true; // ;
        case 39: *out_sc = 0x28; *out_vk = 0xDE; return true; // '
        case 50: *out_sc = 0x29; *out_vk = 0xC0; return true; // `
        case 42: *out_sc = 0x2B; *out_vk = 0xDC; return true; // backslash
        case 43: *out_sc = 0x33; *out_vk = 0xBC; return true; // ,
        case 47: *out_sc = 0x34; *out_vk = 0xBE; return true; // .
        case 44: *out_sc = 0x35; *out_vk = 0xBF; return true; // /
        case 49: *out_sc = 0x39; *out_vk = 0x20; return true; // Space
        case 57: *out_sc = 0x3A; *out_vk = 0x14; return true; // CapsLock
        // Function keys
        case 122: *out_sc = 0x3B; *out_vk = 0x70; return true; // F1
        case 120: *out_sc = 0x3C; *out_vk = 0x71; return true; // F2
        case 99:  *out_sc = 0x3D; *out_vk = 0x72; return true; // F3
        case 118: *out_sc = 0x3E; *out_vk = 0x73; return true; // F4
        case 96:  *out_sc = 0x3F; *out_vk = 0x74; return true; // F5
        case 97:  *out_sc = 0x40; *out_vk = 0x75; return true; // F6
        case 98:  *out_sc = 0x41; *out_vk = 0x76; return true; // F7
        case 100: *out_sc = 0x42; *out_vk = 0x77; return true; // F8
        case 101: *out_sc = 0x43; *out_vk = 0x78; return true; // F9
        case 109: *out_sc = 0x44; *out_vk = 0x79; return true; // F10
        case 103: *out_sc = 0x57; *out_vk = 0x7A; return true; // F11
        case 111: *out_sc = 0x58; *out_vk = 0x7B; return true; // F12
        // Navigation (extended)
        case 115: *out_sc = 0x47; *out_vk = 0x24; *out_ext = 1; return true; // Home
        case 126: *out_sc = 0x48; *out_vk = 0x26; *out_ext = 1; return true; // Up
        case 116: *out_sc = 0x49; *out_vk = 0x21; *out_ext = 1; return true; // PgUp
        case 123: *out_sc = 0x4B; *out_vk = 0x25; *out_ext = 1; return true; // Left
        case 124: *out_sc = 0x4D; *out_vk = 0x27; *out_ext = 1; return true; // Right
        case 119: *out_sc = 0x4F; *out_vk = 0x23; *out_ext = 1; return true; // End
        case 125: *out_sc = 0x50; *out_vk = 0x28; *out_ext = 1; return true; // Down
        case 121: *out_sc = 0x51; *out_vk = 0x22; *out_ext = 1; return true; // PgDn
        case 117: *out_sc = 0x53; *out_vk = 0x2E; *out_ext = 1; return true; // Forward Delete
        // Modifiers
        case 56: *out_sc = 0x2A; *out_vk = 0xA0; return true; // LShift
        case 60: *out_sc = 0x36; *out_vk = 0xA1; return true; // RShift
        case 58: *out_sc = 0x38; *out_vk = 0xA4; return true; // LOpt -> LAlt
        case 61: *out_sc = 0x38; *out_vk = 0xA5; *out_ext = 1; return true; // ROpt -> RAlt
        case 59: // LCtrl
            if (is_macos_host) { *out_sc = 0x5B; *out_vk = 0x5B; *out_ext = 1; }
            else               { *out_sc = 0x1D; *out_vk = 0xA2; }
            return true;
        case 62: // RCtrl
            if (is_macos_host) { *out_sc = 0x5C; *out_vk = 0x5C; *out_ext = 1; }
            else               { *out_sc = 0x1D; *out_vk = 0xA3; *out_ext = 1; }
            return true;
        case 55: // LCmd
            if (is_macos_host) { *out_sc = 0x1D; *out_vk = 0xA2; }
            else               { *out_sc = 0x5B; *out_vk = 0x5B; *out_ext = 1; }
            return true;
        case 54: // RCmd
            if (is_macos_host) { *out_sc = 0x1D; *out_vk = 0xA3; *out_ext = 1; }
            else               { *out_sc = 0x5C; *out_vk = 0x5C; *out_ext = 1; }
            return true;
        default:
            return false;
    }
}

// ============================================================================
// 4. Native AppKit Viewer Window (Zero-Copy IOSurface + Input + Drag & Drop)
// ============================================================================

typedef struct CmMacViewerCallbacks {
    void *ctx;
    void (*on_mouse)(void *ctx, uint16_t x_norm, uint16_t y_norm, uint8_t buttons, int16_t wv, int16_t wh);
    void (*on_key)(void *ctx, uint8_t flags, uint16_t scancode, uint16_t vk);
    void (*on_release_all)(void *ctx);
    void (*on_action)(void *ctx, uint32_t action_id);
    void (*on_drop_files)(void *ctx, const char * const *paths, size_t count);
    void (*on_closed)(void *ctx);
    uint8_t (*is_macos_host)(void *ctx);
} CmMacViewerCallbacks;

// Action IDs shared with Rust
#define CM_MAC_ACT_TOGGLE_CONTROL      1
#define CM_MAC_ACT_TOGGLE_AUDIO        2
#define CM_MAC_ACT_TOGGLE_HUD          3
#define CM_MAC_ACT_SWITCH_MONITOR      4
#define CM_MAC_ACT_UPLOAD_FILES        5
#define CM_MAC_ACT_DOWNLOAD_FILES      6
#define CM_MAC_ACT_TOGGLE_FULLSCR      7
#define CM_MAC_ACT_TOGGLE_AI           8
#define CM_MAC_ACT_SWITCH_HOST_TOGGLE  100
#define CM_MAC_ACT_SWITCH_HOST_PREV    101
#define CM_MAC_ACT_SWITCH_HOST_NEXT    102
#define CM_MAC_ACT_SWITCH_HOST_PICK    103
#define CM_MAC_ACT_SWITCH_HOST_BASE    200

@interface CmViewerView : NSView <NSDraggingDestination>
@property (nonatomic, assign) CmMacViewerCallbacks cbs;
@property (nonatomic, assign) BOOL destroyed;
@property (nonatomic, assign) BOOL hasMultiHosts;
@property (nonatomic, strong) CALayer *videoLayer;
@property (nonatomic, strong) NSTextField *hudLabel;
@property (nonatomic, assign) uint32_t videoW;
@property (nonatomic, assign) uint32_t videoH;
@property (nonatomic, assign) uint8_t buttons;
@property (nonatomic, assign) NSEventModifierFlags lastMods;
@property (nonatomic, assign) CVPixelBufferRef retainedBuffer;
@end

@implementation CmViewerView {
    uint8_t _suppressedKeyUp[128];
}

- (instancetype)initWithFrame:(NSRect)frame callbacks:(CmMacViewerCallbacks)cbs {
    self = [super initWithFrame:frame];
    if (self) {
        _cbs = cbs;
        _videoW = 1920;
        _videoH = 1080;
        self.wantsLayer = YES;
        self.layer.backgroundColor = CGColorGetConstantColor(kCGColorBlack);

        _videoLayer = [CALayer layer];
        _videoLayer.frame = self.bounds;
        _videoLayer.autoresizingMask = kCALayerWidthSizable | kCALayerHeightSizable;
        _videoLayer.contentsGravity = kCAGravityResizeAspect;
        _videoLayer.backgroundColor = CGColorGetConstantColor(kCGColorBlack);
        [self.layer addSublayer:_videoLayer];

        _hudLabel = [NSTextField labelWithString:@"Connecting..."];
        _hudLabel.font = [NSFont monospacedSystemFontOfSize:11 weight:NSFontWeightMedium];
        _hudLabel.textColor = [NSColor colorWithWhite:0.96 alpha:1.0];
        _hudLabel.backgroundColor = [NSColor colorWithRed:0.07 green:0.10 blue:0.16 alpha:0.78];
        _hudLabel.drawsBackground = YES;
        _hudLabel.bezeled = NO;
        _hudLabel.editable = NO;
        _hudLabel.selectable = NO;
        _hudLabel.frame = NSMakeRect(12, frame.size.height - 32, 620, 22);
        _hudLabel.autoresizingMask = NSViewMinYMargin | NSViewMaxXMargin;
        [self addSubview:_hudLabel];

        [self registerForDraggedTypes:@[NSPasteboardTypeFileURL]];
    }
    return self;
}

- (void)dealloc {
    _videoLayer.contents = nil;
    if (_retainedBuffer) {
        CVPixelBufferRelease(_retainedBuffer);
        _retainedBuffer = NULL;
    }
}

- (BOOL)acceptsFirstResponder { return YES; }

- (void)layout {
    [super layout];
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    self.videoLayer.frame = self.bounds;
    [CATransaction commit];
}

- (void)presentPixelBuffer:(CVPixelBufferRef)pb {
    if (!pb) return;
    if (self.destroyed) {
        CVPixelBufferRelease(pb);
        return;
    }
    IOSurfaceRef surf = CVPixelBufferGetIOSurface(pb);
    if (!surf) {
        CVPixelBufferRelease(pb);
        return;
    }
    self.videoW = (uint32_t)CVPixelBufferGetWidth(pb);
    self.videoH = (uint32_t)CVPixelBufferGetHeight(pb);

    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    self.videoLayer.contents = (__bridge id)surf;
    [CATransaction commit];

    // Release previous IOSurface only AFTER CALayer switched to the new IOSurface.
    CVPixelBufferRef old = self.retainedBuffer;
    self.retainedBuffer = pb;
    if (old) {
        CVPixelBufferRelease(old);
    }
}

- (void)mapPoint:(NSPoint)pt toNormX:(uint16_t *)nx normY:(uint16_t *)ny {
    NSRect b = self.bounds;
    double vw = b.size.width;
    double vh = b.size.height;
    double vx = 0, vy = 0;
    if (self.videoW > 0 && self.videoH > 0 && vw > 1 && vh > 1) {
        double srcRatio = (double)self.videoW / (double)self.videoH;
        double dstRatio = vw / vh;
        if (dstRatio > srcRatio) {
            double fitW = vh * srcRatio;
            vx = (vw - fitW) * 0.5;
            vw = fitW;
        } else {
            double fitH = vw / srcRatio;
            vy = (vh - fitH) * 0.5;
            vh = fitH;
        }
    }
    double fx = vw > 1.0 ? (pt.x - vx) / vw : 0.0;
    // AppKit is bottom-up; wire protocol is top-down
    double fy = vh > 1.0 ? 1.0 - ((pt.y - vy) / vh) : 0.0;
    if (fx < 0.0) fx = 0.0; else if (fx > 1.0) fx = 1.0;
    if (fy < 0.0) fy = 0.0; else if (fy > 1.0) fy = 1.0;
    *nx = (uint16_t)(fx * 65535.0 + 0.5);
    *ny = (uint16_t)(fy * 65535.0 + 0.5);
}

- (void)sendMouseFromEvent:(NSEvent *)ev wheelV:(int16_t)wv wheelH:(int16_t)wh {
    if (self.destroyed || !self.cbs.on_mouse) return;
    NSPoint pt = [self convertPoint:ev.locationInWindow fromView:nil];
    uint16_t nx = 0, ny = 0;
    [self mapPoint:pt toNormX:&nx normY:&ny];
    self.cbs.on_mouse(self.cbs.ctx, nx, ny, self.buttons, wv, wh);
}

- (void)mouseMoved:(NSEvent *)ev        { [self sendMouseFromEvent:ev wheelV:0 wheelH:0]; }
- (void)mouseDragged:(NSEvent *)ev      { [self sendMouseFromEvent:ev wheelV:0 wheelH:0]; }
- (void)rightMouseDragged:(NSEvent *)ev { [self sendMouseFromEvent:ev wheelV:0 wheelH:0]; }
- (void)otherMouseDragged:(NSEvent *)ev { [self sendMouseFromEvent:ev wheelV:0 wheelH:0]; }

- (void)mouseDown:(NSEvent *)ev {
    [self.window makeFirstResponder:self];
    self.buttons |= 1;
    [self sendMouseFromEvent:ev wheelV:0 wheelH:0];
}
- (void)mouseUp:(NSEvent *)ev {
    self.buttons &= (uint8_t)~1;
    [self sendMouseFromEvent:ev wheelV:0 wheelH:0];
}
- (void)rightMouseDown:(NSEvent *)ev {
    [self.window makeFirstResponder:self];
    self.buttons |= 2;
    [self sendMouseFromEvent:ev wheelV:0 wheelH:0];
}
- (void)rightMouseUp:(NSEvent *)ev {
    self.buttons &= (uint8_t)~2;
    [self sendMouseFromEvent:ev wheelV:0 wheelH:0];
}
- (void)otherMouseDown:(NSEvent *)ev {
    [self.window makeFirstResponder:self];
    self.buttons |= 4;
    [self sendMouseFromEvent:ev wheelV:0 wheelH:0];
}
- (void)otherMouseUp:(NSEvent *)ev {
    self.buttons &= (uint8_t)~4;
    [self sendMouseFromEvent:ev wheelV:0 wheelH:0];
}
- (void)scrollWheel:(NSEvent *)ev {
    double mult = ev.hasPreciseScrollingDeltas ? 3.0 : 120.0;
    int32_t wv = (int32_t)(ev.scrollingDeltaY * mult);
    int32_t wh = (int32_t)(-ev.scrollingDeltaX * mult);
    if (wv > 32000) wv = 32000; else if (wv < -32000) wv = -32000;
    if (wh > 32000) wh = 32000; else if (wh < -32000) wh = -32000;
    [self sendMouseFromEvent:ev wheelV:(int16_t)wv wheelH:(int16_t)wh];
}

- (BOOL)handleLocalHotkey:(NSEvent *)ev {
    NSEventModifierFlags mods = ev.modifierFlags & NSEventModifierFlagDeviceIndependentFlagsMask;
    bool ctrl = (mods & NSEventModifierFlagControl) != 0;
    bool shift = (mods & NSEventModifierFlagShift) != 0;
    bool opt = (mods & NSEventModifierFlagOption) != 0;
    bool cmd = (mods & NSEventModifierFlagCommand) != 0;
    uint16_t kc = ev.keyCode;

    if (kc == 100 && mods == 0) { // F8
        if (!ev.isARepeat && self.cbs.on_action) self.cbs.on_action(self.cbs.ctx, CM_MAC_ACT_TOGGLE_CONTROL);
        return YES;
    }
    if (kc == 103 && mods == 0) { // F11
        if (!ev.isARepeat && self.cbs.on_action) self.cbs.on_action(self.cbs.ctx, CM_MAC_ACT_TOGGLE_FULLSCR);
        return YES;
    }
    if (ctrl && shift && !opt && !cmd) {
        if (kc == 31) { // O -> HUD
            if (!ev.isARepeat && self.cbs.on_action) self.cbs.on_action(self.cbs.ctx, CM_MAC_ACT_TOGGLE_HUD);
            return YES;
        }
        if (kc == 0) { // A -> Audio
            if (!ev.isARepeat && self.cbs.on_action) self.cbs.on_action(self.cbs.ctx, CM_MAC_ACT_TOGGLE_AUDIO);
            return YES;
        }
        if (kc == 46) { // M -> Monitor
            if (!ev.isARepeat && self.cbs.on_action) self.cbs.on_action(self.cbs.ctx, CM_MAC_ACT_SWITCH_MONITOR);
            return YES;
        }
        if (kc == 17) { // T -> File Upload
            if (!ev.isARepeat && self.cbs.on_action) self.cbs.on_action(self.cbs.ctx, CM_MAC_ACT_UPLOAD_FILES);
            return YES;
        }
        if (kc == 34) { // I -> AI Assistant
            if (!ev.isARepeat && self.cbs.on_action) self.cbs.on_action(self.cbs.ctx, CM_MAC_ACT_TOGGLE_AI);
            return YES;
        }
    }
    // Software-KVM Instant Host Switching (Control+Option+` / 1..9 / [ / ])
    if (self.hasMultiHosts && ctrl && opt && !shift && !cmd) {
        uint32_t act = 0;
        if (kc == 50) { // ` (grave)
            act = CM_MAC_ACT_SWITCH_HOST_TOGGLE;
        } else if (kc == 33) { // [
            act = CM_MAC_ACT_SWITCH_HOST_PREV;
        } else if (kc == 30) { // ]
            act = CM_MAC_ACT_SWITCH_HOST_NEXT;
        } else {
            static const uint16_t digit_kcs[9] = {18, 19, 20, 21, 23, 22, 26, 28, 25};
            for (uint32_t i = 0; i < 9; i++) {
                if (kc == digit_kcs[i]) {
                    act = CM_MAC_ACT_SWITCH_HOST_BASE + i;
                    break;
                }
            }
        }
        if (act != 0) {
            if (!ev.isARepeat && self.cbs.on_action) {
                self.cbs.on_action(self.cbs.ctx, act);
            }
            return YES;
        }
    }
    return NO;
}

- (void)keyDown:(NSEvent *)ev {
    if (self.destroyed) return;
    if ([self handleLocalHotkey:ev]) {
        if (ev.keyCode < 128) _suppressedKeyUp[ev.keyCode] = 1;
        return;
    }
    if (!self.cbs.on_key) return;
    bool mac_host = self.cbs.is_macos_host && self.cbs.is_macos_host(self.cbs.ctx) != 0;
    uint16_t sc = 0, vk = 0;
    uint8_t ext = 0;
    if (cm_mac_kc_to_wire(ev.keyCode, mac_host, &sc, &vk, &ext)) {
        uint8_t flags = 1 | (ext ? 2 : 0);
        self.cbs.on_key(self.cbs.ctx, flags, sc, vk);
    }
}

- (void)keyUp:(NSEvent *)ev {
    if (self.destroyed) return;
    if (ev.keyCode < 128 && _suppressedKeyUp[ev.keyCode]) {
        _suppressedKeyUp[ev.keyCode] = 0;
        return;
    }
    if (!self.cbs.on_key) return;
    bool mac_host = self.cbs.is_macos_host && self.cbs.is_macos_host(self.cbs.ctx) != 0;
    uint16_t sc = 0, vk = 0;
    uint8_t ext = 0;
    if (cm_mac_kc_to_wire(ev.keyCode, mac_host, &sc, &vk, &ext)) {
        uint8_t flags = ext ? 2 : 0;
        self.cbs.on_key(self.cbs.ctx, flags, sc, vk);
    }
}

- (void)flagsChanged:(NSEvent *)ev {
    if (self.destroyed || !self.cbs.on_key) return;
    NSEventModifierFlags cur = ev.modifierFlags;
    NSEventModifierFlags mask = 0;
    switch (ev.keyCode) {
        case 56: case 60: mask = NSEventModifierFlagShift; break;
        case 59: case 62: mask = NSEventModifierFlagControl; break;
        case 58: case 61: mask = NSEventModifierFlagOption; break;
        case 55: case 54: mask = NSEventModifierFlagCommand; break;
        case 57: mask = NSEventModifierFlagCapsLock; break;
        default: break;
    }
    bool down = mask != 0 && ((cur & mask) != 0);
    self.lastMods = cur;
    bool mac_host = self.cbs.is_macos_host && self.cbs.is_macos_host(self.cbs.ctx) != 0;
    uint16_t sc = 0, vk = 0;
    uint8_t ext = 0;
    if (cm_mac_kc_to_wire(ev.keyCode, mac_host, &sc, &vk, &ext)) {
        uint8_t flags = (down ? 1 : 0) | (ext ? 2 : 0);
        self.cbs.on_key(self.cbs.ctx, flags, sc, vk);
    }
}

// Drag & Drop from Finder straight onto the remote desktop!
- (NSDragOperation)draggingEntered:(id<NSDraggingInfo>)sender {
    return NSDragOperationCopy;
}

- (BOOL)performDragOperation:(id<NSDraggingInfo>)sender {
    if (self.destroyed || !self.cbs.on_drop_files) return NO;
    NSPasteboard *pb = [sender draggingPasteboard];
    NSArray<NSURL *> *urls = [pb readObjectsForClasses:@[[NSURL class]]
                                               options:@{NSPasteboardURLReadingFileURLsOnlyKey: @YES}];
    if (!urls || urls.count == 0) return NO;
    size_t n = urls.count;
    const char **paths = (const char **)calloc(n, sizeof(char *));
    if (!paths) return NO;
    size_t valid = 0;
    for (NSURL *u in urls) {
        if (u.path.UTF8String) {
            paths[valid++] = u.path.UTF8String;
        }
    }
    if (valid > 0) {
        self.cbs.on_drop_files(self.cbs.ctx, paths, valid);
    }
    free(paths);
    return valid > 0;
}

@end

@interface CmViewerWindowDelegate : NSObject <NSWindowDelegate>
@property (nonatomic, assign) CmMacViewerCallbacks cbs;
@property (nonatomic, weak) NSWindow *win;
@property (nonatomic, weak) CmViewerView *view;
@property (nonatomic, strong) NSMutableArray<NSButton *> *toolbarButtons;
@end

@implementation CmViewerWindowDelegate
- (void)windowDidResignKey:(NSNotification *)notification {
    (void)notification;
    if (self.cbs.on_release_all) self.cbs.on_release_all(self.cbs.ctx);
}
- (void)windowWillClose:(NSNotification *)notification {
    (void)notification;
    if (self.cbs.on_closed) self.cbs.on_closed(self.cbs.ctx);
    [NSApp stop:nil];
    NSEvent *wakeup = [NSEvent otherEventWithType:NSEventTypeApplicationDefined
                                         location:NSZeroPoint
                                    modifierFlags:0
                                        timestamp:0
                                     windowNumber:0
                                          context:nil
                                          subtype:0
                                            data1:0
                                            data2:0];
    [NSApp postEvent:wakeup atStart:YES];
}
- (void)onToolbarButton:(NSButton *)sender {
    if (self.cbs.on_action) {
        self.cbs.on_action(self.cbs.ctx, (uint32_t)sender.tag);
    }
}
@end

typedef struct CmMacViewerWindow {
    void *window_ptr;   // retained NSWindow
    void *view_ptr;     // retained CmViewerView
    void *delegate_ptr; // retained CmViewerWindowDelegate
} CmMacViewerWindow;

CmMacViewerWindow *cm_mac_viewer_create(
    const char *title,
    CmMacViewerCallbacks cbs,
    uint8_t has_multi_hosts,
    uint8_t use_rect,
    int32_t rx,
    int32_t ry,
    int32_t rw,
    int32_t rh,
    uint8_t start_fullscreen
) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];

        NSRect frame = (use_rect && rw >= 480 && rh >= 320)
            ? NSMakeRect((CGFloat)rx, (CGFloat)ry, (CGFloat)rw, (CGFloat)rh)
            : NSMakeRect(120, 120, 1280, 780);
        NSWindowStyleMask style = NSWindowStyleMaskTitled | NSWindowStyleMaskClosable |
                                  NSWindowStyleMaskMiniaturizable | NSWindowStyleMaskResizable;
        NSWindow *win = [[NSWindow alloc] initWithContentRect:frame
                                                    styleMask:style
                                                      backing:NSBackingStoreBuffered
                                                        defer:NO];
        win.title = (title ? [NSString stringWithUTF8String:title] : nil) ?: @"Computer Mirror v2";
        win.acceptsMouseMovedEvents = YES;
        win.releasedWhenClosed = NO;

        CmViewerWindowDelegate *del = [[CmViewerWindowDelegate alloc] init];
        del.cbs = cbs;
        del.win = win;
        del.toolbarButtons = [NSMutableArray arrayWithCapacity:10];
        win.delegate = del;

        NSView *root = [[NSView alloc] initWithFrame:win.contentView.bounds];
        root.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
        win.contentView = root;

        CGFloat barH = 34.0;
        NSView *bar = [[NSView alloc] initWithFrame:NSMakeRect(0, root.bounds.size.height - barH, root.bounds.size.width, barH)];
        bar.autoresizingMask = NSViewWidthSizable | NSViewMinYMargin;
        bar.wantsLayer = YES;
        bar.layer.backgroundColor = [NSColor colorWithRed:0.10 green:0.13 blue:0.19 alpha:1.0].CGColor;
        [root addSubview:bar];

        CGFloat xOff = 10.0;
        if (has_multi_hosts) {
            NSButton *sb = [NSButton buttonWithTitle:@"Switch Host ▾"
                                              target:del
                                              action:@selector(onToolbarButton:)];
            sb.tag = (NSInteger)CM_MAC_ACT_SWITCH_HOST_PICK;
            sb.bezelStyle = NSBezelStyleRounded;
            sb.frame = NSMakeRect(xOff, 4, 108, 26);
            [bar addSubview:sb];
            [del.toolbarButtons addObject:sb];
            xOff += 114.0;
        }
        struct { const char *label; uint32_t tag; CGFloat w; } btns[] = {
            {"Upload Files",   CM_MAC_ACT_UPLOAD_FILES,   102},
            {"Download",       CM_MAC_ACT_DOWNLOAD_FILES,  86},
            {"Audio",          CM_MAC_ACT_TOGGLE_AUDIO,    68},
            {"Control/View",   CM_MAC_ACT_TOGGLE_CONTROL, 102},
            {"Monitor",        CM_MAC_ACT_SWITCH_MONITOR,  74},
            {"HUD",            CM_MAC_ACT_TOGGLE_HUD,      56},
            {"✨ AI",          CM_MAC_ACT_TOGGLE_AI,       62},
            {"Fullscreen",     CM_MAC_ACT_TOGGLE_FULLSCR,  86},
        };
        for (size_t i = 0; i < sizeof(btns) / sizeof(btns[0]); i++) {
            NSButton *b = [NSButton buttonWithTitle:[NSString stringWithUTF8String:btns[i].label]
                                             target:del
                                             action:@selector(onToolbarButton:)];
            b.tag = (NSInteger)btns[i].tag;
            b.bezelStyle = NSBezelStyleRounded;
            b.frame = NSMakeRect(xOff, 4, btns[i].w, 26);
            [bar addSubview:b];
            [del.toolbarButtons addObject:b];
            xOff += btns[i].w + 6.0;
        }

        CmViewerView *view = [[CmViewerView alloc]
            initWithFrame:NSMakeRect(0, 0, root.bounds.size.width, root.bounds.size.height - barH)
                callbacks:cbs];
        view.hasMultiHosts = (has_multi_hosts != 0);
        view.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
        [root addSubview:view];
        del.view = view;

        if (!use_rect) {
            [win center];
        }
        [win makeKeyAndOrderFront:nil];
        [win makeFirstResponder:view];
        [NSApp activateIgnoringOtherApps:YES];
        if (start_fullscreen) {
            [win toggleFullScreen:nil];
        }

        CmMacViewerWindow *handle = (CmMacViewerWindow *)calloc(1, sizeof(CmMacViewerWindow));
        if (!handle) {
            win.delegate = nil;
            [win close];
            return NULL;
        }
        handle->window_ptr = (__bridge_retained void *)win;
        handle->view_ptr = (__bridge_retained void *)view;
        handle->delegate_ptr = (__bridge_retained void *)del;
        return handle;
    }
}

void cm_mac_viewer_get_frame(
    CmMacViewerWindow *w,
    int32_t *out_x,
    int32_t *out_y,
    int32_t *out_w,
    int32_t *out_h,
    uint8_t *out_fullscreen
) {
    if (!w) return;
    void (^query)(void) = ^{
        @autoreleasepool {
            NSWindow *win = (__bridge NSWindow *)w->window_ptr;
            NSRect r = [win contentRectForFrameRect:win.frame];
            if (out_x) *out_x = (int32_t)r.origin.x;
            if (out_y) *out_y = (int32_t)r.origin.y;
            if (out_w) *out_w = (int32_t)r.size.width;
            if (out_h) *out_h = (int32_t)r.size.height;
            if (out_fullscreen) {
                *out_fullscreen = ((win.styleMask & NSWindowStyleMaskFullScreen) != 0) ? 1 : 0;
            }
        }
    };
    if ([NSThread isMainThread]) query();
    else dispatch_sync(dispatch_get_main_queue(), query);
}

void cm_mac_viewer_present(CmMacViewerWindow *w, void *pb_retained) {
    if (!w || !pb_retained) {
        if (pb_retained) CVPixelBufferRelease((CVPixelBufferRef)pb_retained);
        return;
    }
    @autoreleasepool {
        CmViewerView *view = (__bridge CmViewerView *)w->view_ptr;
        dispatch_async(dispatch_get_main_queue(), ^{
            @autoreleasepool {
                [view presentPixelBuffer:(CVPixelBufferRef)pb_retained];
            }
        });
    }
}

void cm_mac_viewer_set_hud(CmMacViewerWindow *w, const char *text, uint8_t visible) {
    if (!w || !text) return;
    @autoreleasepool {
        CmViewerView *view = (__bridge CmViewerView *)w->view_ptr;
        NSString *s = [NSString stringWithUTF8String:text];
        dispatch_async(dispatch_get_main_queue(), ^{
            @autoreleasepool {
                if (view.destroyed) return;
                view.hudLabel.hidden = (visible == 0);
                if (s) view.hudLabel.stringValue = s;
            }
        });
    }
}

void cm_mac_viewer_toggle_fullscreen(CmMacViewerWindow *w) {
    if (!w) return;
    @autoreleasepool {
        NSWindow *win = (__bridge NSWindow *)w->window_ptr;
        CmViewerView *view = (__bridge CmViewerView *)w->view_ptr;
        dispatch_async(dispatch_get_main_queue(), ^{
            @autoreleasepool {
                if (!view.destroyed) [win toggleFullScreen:nil];
            }
        });
    }
}

void cm_mac_viewer_close(CmMacViewerWindow *w) {
    if (!w) return;
    @autoreleasepool {
        NSWindow *win = (__bridge NSWindow *)w->window_ptr;
        dispatch_async(dispatch_get_main_queue(), ^{
            @autoreleasepool {
                [win close];
            }
        });
    }
}

void cm_mac_viewer_run_loop(void) {
    @autoreleasepool {
        [NSApp run];
    }
}

void cm_mac_viewer_destroy(CmMacViewerWindow *w) {
    if (!w) return;
    // Run synchronously on the main queue so all in-flight UI events and dispatched blocks
    // finish BEFORE Rust frees the callback context (`raw_ctx`).
    void (^cleanup)(void) = ^{
        @autoreleasepool {
            NSWindow *win = (__bridge_transfer NSWindow *)w->window_ptr;
            CmViewerView *view = (__bridge_transfer CmViewerView *)w->view_ptr;
            CmViewerWindowDelegate *del = (__bridge_transfer CmViewerWindowDelegate *)w->delegate_ptr;
            CmMacViewerCallbacks zero_cbs;
            memset(&zero_cbs, 0, sizeof(zero_cbs));
            view.destroyed = YES;
            view.cbs = zero_cbs;
            del.cbs = zero_cbs;
            for (NSButton *b in del.toolbarButtons) {
                b.target = nil;
                b.action = NULL;
            }
            [del.toolbarButtons removeAllObjects];
            win.delegate = nil;
            view.videoLayer.contents = nil;
            if (view.retainedBuffer) {
                CVPixelBufferRelease(view.retainedBuffer);
                view.retainedBuffer = NULL;
            }
            [win orderOut:nil];
            [win close];
            free(w);
        }
    };
    if ([NSThread isMainThread]) cleanup();
    else dispatch_sync(dispatch_get_main_queue(), cleanup);
}

// Native NSOpenPanel file picker for uploading files/folders (returns NUL-separated UTF-8 string; free with free())
char *cm_mac_pick_upload_files(size_t *out_count) {
    if (out_count) *out_count = 0;
    __block char *result = NULL;
    __block size_t count = 0;

    void (^block)(void) = ^{
        @autoreleasepool {
            NSOpenPanel *panel = [NSOpenPanel openPanel];
            panel.canChooseFiles = YES;
            panel.canChooseDirectories = YES;
            panel.allowsMultipleSelection = YES;
            panel.title = @"Select files or folders to send to remote host";
            if ([panel runModal] == NSModalResponseOK) {
                NSMutableData *buf = [NSMutableData data];
                for (NSURL *u in panel.URLs) {
                    const char *p = u.path.UTF8String;
                    if (p) {
                        [buf appendBytes:p length:strlen(p) + 1];
                        count++;
                    }
                }
                if (count > 0 && buf.length > 0) {
                    result = (char *)malloc(buf.length);
                    if (result) memcpy(result, buf.bytes, buf.length);
                }
            }
        }
    };
    if ([NSThread isMainThread]) block();
    else dispatch_sync(dispatch_get_main_queue(), block);

    if (out_count) *out_count = count;
    return result;
}

void cm_mac_show_alert(const char *title, const char *message, uint8_t is_error) {
    @autoreleasepool {
        NSString *t = (title ? [NSString stringWithUTF8String:title] : nil) ?: @"Computer Mirror";
        NSString *m = (message ? [NSString stringWithUTF8String:message] : nil) ?: @"";
        void (^block)(void) = ^{
            @autoreleasepool {
                [NSApplication sharedApplication];
                [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
                NSAlert *alert = [[NSAlert alloc] init];
                alert.messageText = t;
                alert.informativeText = m;
                alert.alertStyle = is_error ? NSAlertStyleCritical : NSAlertStyleInformational;
                [alert addButtonWithTitle:@"OK"];
                [alert runModal];
            }
        };
        if ([NSThread isMainThread]) block();
        else dispatch_sync(dispatch_get_main_queue(), block);
    }
}

// Native macOS Host Picker dialog when launching without --host/--target.
// Returns: >= 0 selected target index, -2 Add New Host requested, -1 Cancelled.
int32_t cm_mac_pick_host_dialog(
    const char * const *labels,
    size_t count,
    char *out_name, size_t out_name_cap,
    char *out_os, size_t out_os_cap,
    char *out_ip, size_t out_ip_cap,
    char *out_psk, size_t out_psk_cap
) {
    __block int32_t ret = -1;
    void (^block)(void) = ^{
        @autoreleasepool {
            [NSApplication sharedApplication];
            [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
            [NSApp activateIgnoringOtherApps:YES];

            if (count > 0) {
                NSAlert *alert = [[NSAlert alloc] init];
                alert.messageText = @"Computer Mirror v2.0";
                alert.informativeText = @"Select a remote host to connect, or add a new host:";
                [alert addButtonWithTitle:@"Connect"];
                [alert addButtonWithTitle:@"+ Add Host"];
                [alert addButtonWithTitle:@"Quit"];

                NSPopUpButton *popup = [[NSPopUpButton alloc] initWithFrame:NSMakeRect(0, 0, 360, 28)];
                for (size_t i = 0; i < count; i++) {
                    NSString *s = (labels[i] ? [NSString stringWithUTF8String:labels[i]] : nil) ?: @"Host";
                    [popup addItemWithTitle:s];
                }
                alert.accessoryView = popup;
                NSModalResponse r = [alert runModal];
                if (r == NSAlertFirstButtonReturn) {
                    ret = (int32_t)popup.indexOfSelectedItem;
                    return;
                } else if (r == NSAlertThirdButtonReturn) {
                    ret = -1;
                    return;
                }
                // Fall through to Add Host modal
            }

            // Add Host modal
            NSAlert *add = [[NSAlert alloc] init];
            add.messageText = @"Add Remote Host · Computer Mirror";
            add.informativeText = @"Enter your host PC's Tailscale / WireGuard or LAN IPv4 address:";
            [add addButtonWithTitle:@"Save & Connect"];
            [add addButtonWithTitle:@"Cancel"];

            NSView *form = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, 360, 132)];
            NSTextField *lName = [NSTextField labelWithString:@"Name:"];
            lName.frame = NSMakeRect(0, 104, 80, 22);
            NSTextField *fName = [[NSTextField alloc] initWithFrame:NSMakeRect(86, 102, 270, 24)];
            fName.placeholderString = @"My PC";

            NSTextField *lOs = [NSTextField labelWithString:@"OS:"];
            lOs.frame = NSMakeRect(0, 72, 80, 22);
            NSPopUpButton *fOs = [[NSPopUpButton alloc] initWithFrame:NSMakeRect(84, 68, 274, 26)];
            [fOs addItemsWithTitles:@[@"Windows", @"Windows ARM64", @"macOS Apple Silicon", @"Ubuntu Linux"]];

            NSTextField *lIp = [NSTextField labelWithString:@"Host IP:"];
            lIp.frame = NSMakeRect(0, 40, 80, 22);
            NSTextField *fIp = [[NSTextField alloc] initWithFrame:NSMakeRect(86, 38, 270, 24)];
            fIp.placeholderString = @"100.64.0.10 or 192.168.1.50";

            NSTextField *lPsk = [NSTextField labelWithString:@"PSK (opt):"];
            lPsk.frame = NSMakeRect(0, 8, 80, 22);
            NSSecureTextField *fPsk = [[NSSecureTextField alloc] initWithFrame:NSMakeRect(86, 6, 270, 24)];
            fPsk.placeholderString = @"Optional shared password";

            [form addSubview:lName]; [form addSubview:fName];
            [form addSubview:lOs];   [form addSubview:fOs];
            [form addSubview:lIp];   [form addSubview:fIp];
            [form addSubview:lPsk];  [form addSubview:fPsk];
            add.accessoryView = form;

            if ([add runModal] == NSAlertFirstButtonReturn) {
                strlcpy(out_name, fName.stringValue.UTF8String ?: "", out_name_cap);
                strlcpy(out_os, fOs.titleOfSelectedItem.UTF8String ?: "Windows", out_os_cap);
                strlcpy(out_ip, fIp.stringValue.UTF8String ?: "", out_ip_cap);
                strlcpy(out_psk, fPsk.stringValue.UTF8String ?: "", out_psk_cap);
                ret = -2;
            }
        }
    };
    if ([NSThread isMainThread]) block();
    else dispatch_sync(dispatch_get_main_queue(), block);
    return ret;
}

// Generic modal popup picker for remote file browsing/downloading on macOS.
int32_t cm_mac_pick_list_item(
    const char *title,
    const char *subtitle,
    const char * const *items,
    size_t count
) {
    if (!items || count == 0) return -1;
    __block int32_t ret = -1;
    @autoreleasepool {
        NSString *t = (title ? [NSString stringWithUTF8String:title] : nil) ?: @"Select File";
        NSString *s = (subtitle ? [NSString stringWithUTF8String:subtitle] : nil) ?: @"";
        NSMutableArray<NSString *> *arr = [NSMutableArray arrayWithCapacity:count];
        for (size_t i = 0; i < count; i++) {
            NSString *item = (items[i] ? [NSString stringWithUTF8String:items[i]] : nil) ?: @"";
            [arr addObject:item];
        }
        void (^block)(void) = ^{
            @autoreleasepool {
                NSAlert *alert = [[NSAlert alloc] init];
                alert.messageText = t;
                alert.informativeText = s;
                [alert addButtonWithTitle:@"Select"];
                [alert addButtonWithTitle:@"Cancel"];
                NSPopUpButton *popup = [[NSPopUpButton alloc] initWithFrame:NSMakeRect(0, 0, 420, 28)];
                [popup addItemsWithTitles:arr];
                alert.accessoryView = popup;
                if ([alert runModal] == NSAlertFirstButtonReturn) {
                    ret = (int32_t)popup.indexOfSelectedItem;
                }
            }
        };
        if ([NSThread isMainThread]) block();
        else dispatch_sync(dispatch_get_main_queue(), block);
    }
    return ret;
}
