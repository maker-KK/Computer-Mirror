#import "CMNativeMedia.h"

#import <AVFoundation/AVFoundation.h>
#import <AudioToolbox/AudioToolbox.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreImage/CoreImage.h>
#import <CoreMedia/CoreMedia.h>
#import <Foundation/Foundation.h>
#import <ImageIO/ImageIO.h>
#import <VideoToolbox/VideoToolbox.h>
#import <mach/mach_time.h>

#include <pthread.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>

// ============================================================================
// 1. Hardware iOS VideoToolbox Decoder (Annex-B H.264 / HEVC -> Metal BGRA)
// ============================================================================

struct CmIosDecoder {
    pthread_mutex_t lock;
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
};

static double cm_ios_mach_to_us(uint64_t ticks) {
    static mach_timebase_info_data_t tb = {0, 0};
    if (tb.denom == 0) {
        mach_timebase_info(&tb);
    }
    return ((double)ticks * (double)tb.numer) / ((double)tb.denom * 1000.0);
}

static void cm_ios_decoder_output_cb(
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
    CmIosDecoder *dec = (CmIosDecoder *)decompressionOutputRefCon;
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

static void cm_ios_decoder_reset_session_locked(CmIosDecoder *dec) {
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

static bool cm_ios_decoder_ensure_session_locked(CmIosDecoder *dec) {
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
        // On iOS, hardware-accelerated VideoToolbox decoding is automatic; pass NULL spec
        // (macOS-only kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder is unavailable).
        NSDictionary *destAttrs = @{
            (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_32BGRA),
            (__bridge NSString *)kCVPixelBufferMetalCompatibilityKey: @YES,
            (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey: @{},
        };
        VTDecompressionOutputCallbackRecord cb = {
            .decompressionOutputCallback = cm_ios_decoder_output_cb,
            .decompressionOutputRefCon = dec,
        };
        st = VTDecompressionSessionCreate(
            kCFAllocatorDefault,
            new_desc,
            NULL,
            (__bridge CFDictionaryRef)destAttrs,
            &cb,
            &sess);
    }
    if (st != noErr || !sess) {
        CFRelease(new_desc);
        return false;
    }
    VTSessionSetProperty(sess, kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue);

    cm_ios_decoder_reset_session_locked(dec);
    dec->fmt_desc = new_desc;
    dec->session = sess;
    snprintf(
        dec->name,
        sizeof(dec->name),
        "VideoToolbox %s (HW)",
        dec->codec == 2 ? "HEVC" : "H.264");
    return true;
}

static bool cm_ios_replace_buf(uint8_t **dst, size_t *dst_len, const uint8_t *src, size_t len) {
    if (*dst && *dst_len == len && memcmp(*dst, src, len) == 0) {
        return false;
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

CmIosDecoder *cm_ios_decoder_create(uint8_t codec) {
    if (codec != 1 && codec != 2) {
        return NULL;
    }
    CmIosDecoder *dec = (CmIosDecoder *)calloc(1, sizeof(CmIosDecoder));
    if (!dec) {
        return NULL;
    }
    pthread_mutex_init(&dec->lock, NULL);
    dec->codec = codec;
    snprintf(
        dec->name,
        sizeof(dec->name),
        "VideoToolbox %s",
        codec == 2 ? "HEVC" : "H.264");
    return dec;
}

void cm_ios_decoder_destroy(CmIosDecoder *dec) {
    if (!dec) {
        return;
    }
    pthread_mutex_lock(&dec->lock);
    cm_ios_decoder_reset_session_locked(dec);
    if (dec->last_frame) {
        CVPixelBufferRelease(dec->last_frame);
        dec->last_frame = NULL;
    }
    free(dec->vps);
    free(dec->sps);
    free(dec->pps);
    dec->vps = NULL;
    dec->sps = NULL;
    dec->pps = NULL;
    pthread_mutex_unlock(&dec->lock);
    pthread_mutex_destroy(&dec->lock);
    free(dec);
}

void cm_ios_decoder_name(CmIosDecoder *dec, char *out_buf, size_t out_len) {
    if (!dec || !out_buf || out_len == 0) {
        return;
    }
    pthread_mutex_lock(&dec->lock);
    strlcpy(out_buf, dec->name, out_len);
    pthread_mutex_unlock(&dec->lock);
}

CVPixelBufferRef cm_ios_decoder_decode_annexb(
    CmIosDecoder *dec,
    const uint8_t *data,
    size_t len,
    uint32_t *out_decode_us,
    uint32_t *out_w,
    uint32_t *out_h
) {
    if (!dec || !data || len < 4) {
        return NULL;
    }

    pthread_mutex_lock(&dec->lock);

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
                        pthread_mutex_unlock(&dec->lock);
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
                pthread_mutex_unlock(&dec->lock);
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
        pthread_mutex_unlock(&dec->lock);
        return NULL;
    }

    bool ps_changed = false;
    size_t avcc_total = 0;
    for (size_t k = 0; k < nal_count; k++) {
        const uint8_t *p = nals[k].ptr;
        size_t nlen = nals[k].len;
        if (nlen == 0) continue;
        if (dec->codec == 2) {
            uint8_t ntype = (p[0] >> 1) & 0x3F;
            if (ntype == 32) {
                if (cm_ios_replace_buf(&dec->vps, &dec->vps_len, p, nlen)) ps_changed = true;
            } else if (ntype == 33) {
                if (cm_ios_replace_buf(&dec->sps, &dec->sps_len, p, nlen)) ps_changed = true;
            } else if (ntype == 34) {
                if (cm_ios_replace_buf(&dec->pps, &dec->pps_len, p, nlen)) ps_changed = true;
            } else if (ntype != 35) {
                nals[k].keep = true;
                avcc_total += 4 + nlen;
            }
        } else {
            uint8_t ntype = p[0] & 0x1F;
            if (ntype == 7) {
                if (cm_ios_replace_buf(&dec->sps, &dec->sps_len, p, nlen)) ps_changed = true;
            } else if (ntype == 8) {
                if (cm_ios_replace_buf(&dec->pps, &dec->pps_len, p, nlen)) ps_changed = true;
            } else if (ntype != 9) {
                nals[k].keep = true;
                avcc_total += 4 + nlen;
            }
        }
    }

    if (ps_changed) {
        cm_ios_decoder_reset_session_locked(dec);
    }
    if (avcc_total == 0 || !cm_ios_decoder_ensure_session_locked(dec)) {
        if (nals != stack_nals) free(nals);
        pthread_mutex_unlock(&dec->lock);
        return NULL;
    }

    uint8_t *avcc = (uint8_t *)malloc(avcc_total);
    if (!avcc) {
        if (nals != stack_nals) free(nals);
        pthread_mutex_unlock(&dec->lock);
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
        pthread_mutex_unlock(&dec->lock);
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
        pthread_mutex_unlock(&dec->lock);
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
        cm_ios_decoder_reset_session_locked(dec);
        pthread_mutex_unlock(&dec->lock);
        return NULL;
    }
    if (st != noErr || !dec->last_frame) {
        pthread_mutex_unlock(&dec->lock);
        return NULL;
    }
    if (out_decode_us) {
        *out_decode_us = (uint32_t)cm_ios_mach_to_us(dt);
    }
    if (out_w) *out_w = dec->out_width;
    if (out_h) *out_h = dec->out_height;

    CVPixelBufferRef result = dec->last_frame;
    dec->last_frame = NULL;
    pthread_mutex_unlock(&dec->lock);
    return result;
}

void cm_ios_pixel_buffer_release(CVPixelBufferRef pb) {
    if (pb) {
        CVPixelBufferRelease(pb);
    }
}

int32_t cm_ios_pixel_buffer_to_jpeg(
    CVPixelBufferRef pb,
    int32_t max_width,
    float quality,
    uint8_t **out_data,
    size_t *out_len
) {
    if (!pb || !out_data || !out_len) {
        return 0;
    }
    *out_data = NULL;
    *out_len = 0;

    @autoreleasepool {
        static CIContext *sharedCtx = nil;
        static dispatch_once_t onceToken;
        dispatch_once(&onceToken, ^{
            sharedCtx = [CIContext contextWithOptions:@{
                kCIContextUseSoftwareRenderer: @NO,
            }];
        });
        if (!sharedCtx) {
            return 0;
        }
        CIImage *img = [CIImage imageWithCVPixelBuffer:pb];
        if (!img) {
            return 0;
        }
        CGRect extent = img.extent;
        if (max_width > 0 && extent.size.width > (CGFloat)max_width) {
            CGFloat scale = (CGFloat)max_width / extent.size.width;
            img = [img imageByApplyingTransform:CGAffineTransformMakeScale(scale, scale)];
        }
        CGColorSpaceRef colorSpace = CGColorSpaceCreateDeviceRGB();
        if (!colorSpace) {
            return 0;
        }
        float q = quality;
        if (q < 0.2f) q = 0.2f;
        if (q > 1.0f) q = 1.0f;
        NSData *jpeg = [sharedCtx
            JPEGRepresentationOfImage:img
            colorSpace:colorSpace
            options:@{(CIImageRepresentationOption)kCGImageDestinationLossyCompressionQuality: @(q)}];
        CGColorSpaceRelease(colorSpace);
        if (!jpeg || jpeg.length == 0) {
            return 0;
        }
        uint8_t *buf = (uint8_t *)malloc(jpeg.length);
        if (!buf) {
            return 0;
        }
        memcpy(buf, jpeg.bytes, jpeg.length);
        *out_data = buf;
        *out_len = jpeg.length;
        return 1;
    }
}

void cm_ios_free(void *ptr) {
    free(ptr);
}

// ============================================================================
// 2. Native iOS 48 kHz Stereo AudioQueue Ring-Buffer Player
// ============================================================================

#define CM_IOS_AQ_BUFFERS 4
#define CM_IOS_AQ_FRAME_SAMPLES 480
#define CM_IOS_AQ_RING_SAMPLES (480 * 24)

struct CmIosAudioPlayer {
    AudioQueueRef queue;
    AudioQueueBufferRef bufs[CM_IOS_AQ_BUFFERS];
    pthread_mutex_t lock;
    int16_t ring[CM_IOS_AQ_RING_SAMPLES];
    size_t rd;
    size_t wr;
    size_t count;
    _Atomic bool stopped;
    _Atomic bool muted;
};

static void cm_ios_aq_callback(void *inUserData, AudioQueueRef inAQ, AudioQueueBufferRef inBuffer) {
    CmIosAudioPlayer *p = (CmIosAudioPlayer *)inUserData;
    if (!p || atomic_load_explicit(&p->stopped, memory_order_acquire)) {
        return;
    }
    int16_t *dst = (int16_t *)inBuffer->mAudioData;
    size_t want = CM_IOS_AQ_FRAME_SAMPLES;

    if (atomic_load_explicit(&p->muted, memory_order_relaxed)) {
        memset(dst, 0, want * sizeof(int16_t));
    } else {
        pthread_mutex_lock(&p->lock);
        size_t avail = p->count < want ? p->count : want;
        for (size_t i = 0; i < avail; i++) {
            dst[i] = p->ring[p->rd];
            p->rd = (p->rd + 1) % CM_IOS_AQ_RING_SAMPLES;
        }
        p->count -= avail;
        pthread_mutex_unlock(&p->lock);
        if (avail < want) {
            memset(dst + avail, 0, (want - avail) * sizeof(int16_t));
        }
    }
    inBuffer->mAudioDataByteSize = (UInt32)(want * sizeof(int16_t));
    AudioQueueEnqueueBuffer(inAQ, inBuffer, 0, NULL);
}

CmIosAudioPlayer *cm_ios_audio_player_create(void) {
    @autoreleasepool {
        AVAudioSession *session = [AVAudioSession sharedInstance];
        [session setCategory:AVAudioSessionCategoryPlayback
                 withOptions:AVAudioSessionCategoryOptionMixWithOthers
                       error:nil];
        [session setPreferredSampleRate:48000.0 error:nil];
        [session setPreferredIOBufferDuration:0.005 error:nil];
        [session setActive:YES error:nil];
    }

    CmIosAudioPlayer *p = (CmIosAudioPlayer *)calloc(1, sizeof(CmIosAudioPlayer));
    if (!p) {
        return NULL;
    }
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

    OSStatus st = AudioQueueNewOutput(&fmt, cm_ios_aq_callback, p, NULL, NULL, 0, &p->queue);
    if (st != noErr || !p->queue) {
        pthread_mutex_destroy(&p->lock);
        free(p);
        return NULL;
    }
    UInt32 buf_bytes = (UInt32)(CM_IOS_AQ_FRAME_SAMPLES * sizeof(int16_t));
    for (int i = 0; i < CM_IOS_AQ_BUFFERS; i++) {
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

void cm_ios_audio_player_push(CmIosAudioPlayer *p, const int16_t *samples, size_t count) {
    if (!p || !samples || count == 0 || atomic_load_explicit(&p->muted, memory_order_relaxed)) {
        return;
    }
    pthread_mutex_lock(&p->lock);
    for (size_t i = 0; i < count; i++) {
        if (p->count == CM_IOS_AQ_RING_SAMPLES) {
            p->rd = (p->rd + 1) % CM_IOS_AQ_RING_SAMPLES;
            p->count--;
        }
        p->ring[p->wr] = samples[i];
        p->wr = (p->wr + 1) % CM_IOS_AQ_RING_SAMPLES;
        p->count++;
    }
    pthread_mutex_unlock(&p->lock);
}

void cm_ios_audio_player_set_muted(CmIosAudioPlayer *p, uint8_t muted) {
    if (!p) {
        return;
    }
    atomic_store_explicit(&p->muted, muted != 0, memory_order_relaxed);
    if (muted != 0) {
        pthread_mutex_lock(&p->lock);
        p->rd = 0;
        p->wr = 0;
        p->count = 0;
        pthread_mutex_unlock(&p->lock);
    }
}

void cm_ios_audio_player_destroy(CmIosAudioPlayer *p) {
    if (!p) {
        return;
    }
    atomic_store_explicit(&p->stopped, true, memory_order_release);
    if (p->queue) {
        AudioQueueStop(p->queue, true);
        AudioQueueDispose(p->queue, true);
        p->queue = NULL;
    }
    pthread_mutex_destroy(&p->lock);
    free(p);
}
