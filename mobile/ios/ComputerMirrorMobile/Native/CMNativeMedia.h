#ifndef CM_NATIVE_MEDIA_H
#define CM_NATIVE_MEDIA_H

#include <CoreVideo/CoreVideo.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct CmIosDecoder CmIosDecoder;
typedef struct CmIosAudioPlayer CmIosAudioPlayer;

/// Creates a hardware-accelerated iOS VideoToolbox decoder (`1` = H.264, `2` = HEVC).
CmIosDecoder *cm_ios_decoder_create(uint8_t codec);
void cm_ios_decoder_destroy(CmIosDecoder *dec);
void cm_ios_decoder_name(CmIosDecoder *dec, char *out_buf, size_t out_len);

/// Decodes one Annex-B H.264 or HEVC access unit into a retained `CVPixelBufferRef` (32BGRA, Metal-compatible).
/// Caller owns the returned buffer (Swift ARC automatically releases it via `CF_RETURNS_RETAINED`).
CVPixelBufferRef _Nullable cm_ios_decoder_decode_annexb(
    CmIosDecoder * _Nullable dec,
    const uint8_t * _Nullable data,
    size_t len,
    uint32_t * _Nullable out_decode_us,
    uint32_t * _Nullable out_w,
    uint32_t * _Nullable out_h
) CF_RETURNS_RETAINED;

void cm_ios_pixel_buffer_release(CVPixelBufferRef pb);

/// Encodes a `CVPixelBufferRef` directly to JPEG (resized to `max_width` if wider) using CoreImage.
/// Returns 1 on success and writes malloc'd bytes to `*out_data` / `*out_len` (free via `cm_ios_free`).
int32_t cm_ios_pixel_buffer_to_jpeg(
    CVPixelBufferRef pb,
    int32_t max_width,
    float quality,
    uint8_t **out_data,
    size_t *out_len
);

void cm_ios_free(void *ptr);

/// Native iOS 48 kHz stereo `AudioQueue` ring-buffer player.
CmIosAudioPlayer *cm_ios_audio_player_create(void);
void cm_ios_audio_player_push(CmIosAudioPlayer *player, const int16_t *samples, size_t count);
void cm_ios_audio_player_set_muted(CmIosAudioPlayer *player, uint8_t muted);
void cm_ios_audio_player_destroy(CmIosAudioPlayer *player);

#ifdef __cplusplus
}
#endif

#endif // CM_NATIVE_MEDIA_H
