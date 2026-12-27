#ifndef CM_IOS_CORE_H
#define CM_IOS_CORE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct CmIosSession CmIosSession;

typedef struct CmIosConfig {
    const char *host_name;
    const char *host_ip;
    const char *lan_ip;       // nullable
    uint16_t video_port;      // default 48760
    uint8_t codec;            // 0 = auto (HEVC preferred), 1 = H.264, 2 = HEVC
    uint16_t fps;             // e.g. 60
    uint16_t bitrate_mbps;    // e.g. 15
    uint8_t fec_percent;      // e.g. 15
    uint16_t req_width;       // 0 = host native
    uint16_t req_height;      // 0 = host native
    uint8_t audio_enabled;    // 0 or 1
    const char *auth_psk;     // nullable / empty for no PSK
} CmIosConfig;

typedef void (*CmIosVideoFrameFn)(
    void *ctx,
    uint8_t codec,            // 1 = H.264, 2 = HEVC, 3 = AV1
    uint8_t is_keyframe,      // 0 or 1
    uint16_t width,
    uint16_t height,
    uint64_t capture_us,
    uint16_t encode_us,
    const uint8_t *data,
    size_t len
);

typedef void (*CmIosAudioPcmFn)(
    void *ctx,
    const int16_t *samples_i16,
    size_t sample_count
);

typedef struct CmIosCallbacks {
    void *ctx;
    CmIosVideoFrameFn on_video_frame;
    CmIosAudioPcmFn on_audio_pcm;
} CmIosCallbacks;

typedef struct CmIosTelemetry {
    uint8_t connected;
    uint8_t reconnecting;
    uint8_t uipi_blocked;
    uint8_t codec;
    uint32_t stream_w;
    uint32_t stream_h;
    uint32_t rx_fps_x10;
    uint32_t encode_us;
    uint32_t decode_us;
    uint32_t srtt_us;
    uint32_t jitter_us;
    uint32_t bitrate_kbps;
    uint32_t loss_permille;
    uint64_t fec_recovered_total;
    uint64_t frames_rendered;
    uint8_t monitor_idx;
    uint8_t monitor_count;
    uint32_t audio_buf_ms;
    uint8_t is_macos_host;
    char encoder_name[64];
    char status_line[128];
} CmIosTelemetry;

/// Sets the active Rust core language ("auto", "en", or "ko") for status and error messages.
void cm_ios_set_lang(const char *lang_code);

/// Probes host reachability via UDP CtrlOp::ProbeReq. Returns RTT in ms (>= 1) or -1 on failure.
int32_t cm_ios_probe_rtt(const char *ip, uint16_t video_port, uint32_t timeout_ms);

/// Starts a native Computer Mirror v2 UDP+FEC session (never locks or curtains host desktop).
/// Returns NULL on error and writes a UTF-8 message to `err_buf`.
CmIosSession *cm_ios_session_start(
    const CmIosConfig *cfg,
    CmIosCallbacks cbs,
    char *err_buf,
    size_t err_cap
);

/// Gracefully shuts down and frees a session WITHOUT locking the remote host desktop.
void cm_ios_session_stop(CmIosSession *s);

/// Copies the latest telemetry snapshot into `out`.
void cm_ios_session_telemetry(const CmIosSession *s, CmIosTelemetry *out);

/// Reports VideoToolbox decode duration (microseconds) for HUD & adaptive bitrate feedback.
void cm_ios_session_report_decode_us(const CmIosSession *s, uint32_t decode_us);

/// Sends normalized mouse event (`x_norm`, `y_norm` in 0..65535; `buttons` bitmask L=1,R=2,M=4).
void cm_ios_send_mouse(
    const CmIosSession *s,
    uint16_t x_norm,
    uint16_t y_norm,
    uint8_t buttons,
    int16_t wheel_v,
    int16_t wheel_h
);

/// Sends a single physical/unicode key event (`flags`: down=1, ext=2, unicode=4).
void cm_ios_send_key(const CmIosSession *s, uint8_t flags, uint16_t scancode, uint16_t vk);

/// Converts UTF-8 text (including Korean Hangul) into KEY_FLAG_UNICODE UTF-16 events and sends them.
void cm_ios_send_unicode_text(const CmIosSession *s, const char *utf8_text);

/// Sends a key chord like "ctrl+c", "alt+tab", "win+d", "esc", "enter", "hangul".
/// Returns 1 if recognized and sent, 0 otherwise.
int32_t cm_ios_send_key_chord(const CmIosSession *s, const char *chord_utf8);

void cm_ios_release_all(const CmIosSession *s);
void cm_ios_request_idr(const CmIosSession *s);
void cm_ios_switch_monitor(const CmIosSession *s);
void cm_ios_set_control_enabled(const CmIosSession *s, uint8_t enabled);
void cm_ios_set_audio_enabled(const CmIosSession *s, uint8_t enabled);

/// Sends UTF-8 clipboard text to the remote host.
void cm_ios_send_clipboard_text(const CmIosSession *s, const char *utf8_text);

/// Polls incoming remote UTF-8 clipboard text.
/// Returns byte length copied (>0), 0 if none pending, or -1 if buffer too small / error.
int32_t cm_ios_poll_clipboard_text(const CmIosSession *s, char *out_buf, size_t out_cap);

/// Uploads one local file to the host's default receive folder over authenticated CMF2 TCP.
/// Returns 1 on success, 0 on failure. Writes UTF-8 summary/error message to `out_msg`.
int32_t cm_ios_upload_file(
    const CmIosSession *s,
    const char *local_path,
    char *out_msg,
    size_t out_cap
);

#ifdef __cplusplus
}
#endif

#endif // CM_IOS_CORE_H
