// Native Apple Silicon Zero-Copy Capture, VideoToolbox Encoder, Input, Cursor & Clipboard Bridge
// for Computer Mirror v2.0 (macOS 13.0+, arm64 / x86_64).
//
// Zero ffmpeg, zero CPU pixel copies:
//   ScreenCaptureKit (SCStream, NV12 IOSurface) -> VTCompressionSession (HEVC / H.264 HW)
//   -> Annex-B NAL bitstream with VPS/SPS/PPS headers -> Rust CMV2/CMC2 + RS FEC UDP transport.

#import <AppKit/AppKit.h>
#import <Carbon/Carbon.h>
#import <CoreAudio/CoreAudioTypes.h>
#import <CoreFoundation/CoreFoundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <VideoToolbox/VideoToolbox.h>
#import <dispatch/dispatch.h>
#import <dlfcn.h>
#import <mach/mach_time.h>
#import <pthread.h>
#import <stdatomic.h>
#import <stdint.h>
#import <stdlib.h>
#import <string.h>
#import <unistd.h>

// Codec IDs matching Rust `protocol::VideoCodec`
#define CM_CODEC_H264 1
#define CM_CODEC_HEVC 2

// Clipboard formats matching Rust `protocol::ClipboardFormat`
#define CM_CLIP_UTF8_TEXT 1
#define CM_CLIP_DIB_IMAGE 2
#define CM_CLIP_MAX_BYTES (4 * 1024 * 1024)

// Mouse flags matching Rust `protocol::MOUSE_FLAG_*`
#define CM_MOUSE_FLAG_ABS  (1 << 0)
#define CM_MOUSE_FLAG_REL  (1 << 1)
#define CM_MOUSE_FLAG_EDGE (1 << 2)

// Key flags matching Rust `protocol::KEY_FLAG_*`
#define CM_KEY_FLAG_DOWN     (1 << 0)
#define CM_KEY_FLAG_EXTENDED (1 << 1)
#define CM_KEY_FLAG_UNICODE  (1 << 2)

typedef struct {
    uint32_t display_id;
    uint32_t pixel_width;
    uint32_t pixel_height;
    int32_t logical_left;
    int32_t logical_top;
    int32_t logical_width;
    int32_t logical_height;
} CmMacDisplayInfo;

typedef struct {
    uint8_t codec;          // CM_CODEC_HEVC or CM_CODEC_H264
    uint8_t monitor_idx;
    uint8_t monitor_count;
    uint8_t is_hardware;
    uint32_t src_width;
    uint32_t src_height;
    uint32_t enc_width;
    uint32_t enc_height;
    int32_t logical_left;
    int32_t logical_top;
    int32_t logical_width;
    int32_t logical_height;
    char encoder_name[64];
} CmMacPipelineInfo;

typedef void (*CmMacFrameCallback)(
    void *user_ctx,
    const uint8_t *data,
    size_t len,
    uint8_t is_keyframe,
    uint16_t encode_us,
    uint16_t width,
    uint16_t height
);

typedef void (*CmMacAudioCallback)(
    void *user_ctx,
    const float *stereo_f32,
    size_t stereo_frames,
    uint32_t sample_rate
);

// -----------------------------------------------------------------------------
// High-resolution monotonic clock (microseconds)
// -----------------------------------------------------------------------------

static uint64_t cm_monotonic_us(void) {
    static mach_timebase_info_data_t tb = {0, 0};
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        mach_timebase_info(&tb);
    });
    uint64_t t = mach_absolute_time();
    // Avoid overflow by dividing/multiplying carefully
    uint64_t ns = (t / tb.denom) * tb.numer + ((t % tb.denom) * tb.numer) / tb.denom;
    return ns / 1000ULL;
}

// -----------------------------------------------------------------------------
// Permissions & Display Enumeration & Hardware Probe
// -----------------------------------------------------------------------------

static NSData *g_ref_ibeam = nil;
static NSData *g_ref_hand = nil;
static NSData *g_ref_we = nil;
static NSData *g_ref_ns = nil;
static NSData *g_ref_cross = nil;
static NSData *g_ref_no = nil;
static atomic_bool g_cursor_refs_ready = false;

static void cm_init_cursor_refs_on_main(void) {
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        @try {
            g_ref_ibeam = [[[NSCursor IBeamCursor] image] TIFFRepresentation];
            g_ref_hand  = [[[NSCursor pointingHandCursor] image] TIFFRepresentation];
            g_ref_we    = [[[NSCursor resizeLeftRightCursor] image] TIFFRepresentation];
            g_ref_ns    = [[[NSCursor resizeUpDownCursor] image] TIFFRepresentation];
            g_ref_cross = [[[NSCursor crosshairCursor] image] TIFFRepresentation];
            g_ref_no    = [[[NSCursor operationNotAllowedCursor] image] TIFFRepresentation];
            atomic_store_explicit(&g_cursor_refs_ready, true, memory_order_release);
        } @catch (NSException *ex) {
            (void)ex;
        }
    });
}

static BOOL cm_mac_is_korean(void) {
    static int cached = -1;
    if (cached >= 0) return cached != 0;
    const char *env = getenv("CM_LANG");
    if (!env || !*env) env = getenv("COMPUTER_MIRROR_LANG");
    if (env && *env && strcasecmp(env, "auto") != 0) {
        cached = (strncasecmp(env, "ko", 2) == 0) ? 1 : 0;
        return cached != 0;
    }
    NSArray<NSString *> *langs = [NSLocale preferredLanguages];
    NSString *first = langs.firstObject.lowercaseString;
    cached = (first && ([first isEqualToString:@"ko"] || [first hasPrefix:@"ko-"] || [first hasPrefix:@"ko_"])) ? 1 : 0;
    return cached != 0;
}

#define CM_TR(en_str, ko_str) (cm_mac_is_korean() ? (ko_str) : (en_str))

static atomic_bool g_mac_shutdown = false;
static atomic_bool g_mac_lock_on_disc = true;
static atomic_bool g_mac_audio_enabled = true;
static NSString *g_mac_status_text = nil;
static NSStatusItem *g_status_item = nil;
static NSMenu *g_status_menu = nil;
static NSMenuItem *g_item_status = nil;
static NSMenuItem *g_item_screen = nil;
static NSMenuItem *g_item_access = nil;
static NSMenuItem *g_item_lock = nil;
static NSMenuItem *g_item_audio = nil;

uint8_t cm_mac_should_shutdown(void) {
    return atomic_load(&g_mac_shutdown) ? 1 : 0;
}

uint8_t cm_mac_get_lock_on_disconnect(void) {
    return atomic_load(&g_mac_lock_on_disc) ? 1 : 0;
}

void cm_mac_set_lock_on_disconnect(uint8_t enabled) {
    atomic_store(&g_mac_lock_on_disc, enabled != 0);
}

uint8_t cm_mac_get_audio_enabled(void) {
    return atomic_load(&g_mac_audio_enabled) ? 1 : 0;
}

void cm_mac_set_audio_enabled(uint8_t enabled) {
    atomic_store(&g_mac_audio_enabled, enabled != 0);
}

static NSString *cm_mac_app_version(void) {
    static NSString *ver = nil;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        id v = [[NSBundle mainBundle] objectForInfoDictionaryKey:@"CFBundleShortVersionString"];
        if ([v isKindOfClass:[NSString class]] && [(NSString *)v length] > 0) {
            ver = [(NSString *)v copy];
        } else {
            ver = @"2.1.5";
        }
    });
    return ver;
}

@interface CmTsmNudgePanel : NSPanel
@end

@implementation CmTsmNudgePanel
- (BOOL)canBecomeKeyWindow {
    return YES;
}
- (void)keyDown:(NSEvent *)event {
    (void)event; // Suppress NSBeep if a key arrives during the 25ms TSM nudge.
}
@end

static int g_tis_observer_token = 0;
static atomic_uint_fast64_t g_tis_change_seq = 0;
static atomic_uint_fast64_t g_hangul_toggle_gen = 0;
static atomic_int g_hotkey60_fail_streak = 0;
static atomic_uint_fast64_t g_hotkey60_cooldown_until_us = 0;
static NSString *g_tis_last_id_main = nil;           // main thread only
static CmTsmNudgePanel *g_tsm_nudge_panel = nil;     // main thread only
static NSRunningApplication *g_tsm_restore_app = nil; // main thread only
static uint64_t g_tsm_nudge_seq_main = 0;            // main thread only

static NSString *cm_copy_current_tis_id_on_main(void) {
    TISInputSourceRef cur = TISCopyCurrentKeyboardInputSource();
    if (!cur) return nil;
    CFStringRef cid = (CFStringRef)TISGetInputSourceProperty(cur, kTISPropertyInputSourceID);
    NSString *res = cid ? [(__bridge NSString *)cid copy] : nil;
    CFRelease(cur);
    return res;
}

static void cm_tis_changed_callback(
    CFNotificationCenterRef center,
    void *observer,
    CFNotificationName name,
    const void *object,
    CFDictionaryRef userInfo
) {
    (void)center; (void)observer; (void)name; (void)object; (void)userInfo;
    @autoreleasepool {
        atomic_fetch_add_explicit(&g_tis_change_seq, 1, memory_order_release);
        if ([NSThread isMainThread]) {
            g_tis_last_id_main = cm_copy_current_tis_id_on_main();
        } else {
            dispatch_async(dispatch_get_main_queue(), ^{
                g_tis_last_id_main = cm_copy_current_tis_id_on_main();
            });
        }
    }
}

static void cm_init_tis_observer_on_main(void) {
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        g_tis_last_id_main = cm_copy_current_tis_id_on_main();
        CFNotificationCenterAddObserver(
            CFNotificationCenterGetDistributedCenter(),
            &g_tis_observer_token,
            cm_tis_changed_callback,
            kTISNotifySelectedKeyboardInputSourceChanged,
            NULL,
            CFNotificationSuspensionBehaviorDeliverImmediately
        );
    });
}

static void cm_tsm_restore_focus_on_main(NSRunningApplication *restore) {
    if (restore && !restore.terminated) {
        SEL yieldSel = @selector(yieldActivationToApplication:);
        if (NSApp != nil && [NSApp respondsToSelector:yieldSel]) {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunguarded-availability-new"
            [NSApp yieldActivationToApplication:restore];
#pragma clang diagnostic pop
            [restore activateWithOptions:0];
        } else {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
            [restore activateWithOptions:NSApplicationActivateIgnoringOtherApps];
#pragma clang diagnostic pop
        }
    } else if (NSApp != nil) {
        [NSApp hide:nil];
    }
}

static void cm_tsm_nudge_cancel_on_main(void) {
    g_tsm_nudge_seq_main++;
    bool was_active = (g_tsm_nudge_panel && g_tsm_nudge_panel.isVisible) || (g_tsm_restore_app != nil);
    if (g_tsm_nudge_panel) {
        [g_tsm_nudge_panel orderOut:nil];
    }
    NSRunningApplication *restore = g_tsm_restore_app;
    g_tsm_restore_app = nil;
    if (was_active) {
        cm_tsm_restore_focus_on_main(restore);
    }
}

static void cm_tis_teardown_on_main(void) {
    atomic_fetch_add_explicit(&g_hangul_toggle_gen, 1, memory_order_acq_rel);
    cm_tsm_nudge_cancel_on_main();
    g_tsm_nudge_panel = nil;
    CFNotificationCenterRemoveObserver(
        CFNotificationCenterGetDistributedCenter(),
        &g_tis_observer_token,
        kTISNotifySelectedKeyboardInputSourceChanged,
        NULL
    );
}

void cm_mac_set_status_text(const char *utf8) {
    if (!utf8) return;
    @autoreleasepool {
        NSString *str = [NSString stringWithUTF8String:utf8];
        if (!str) return;
        dispatch_async(dispatch_get_main_queue(), ^{
            g_mac_status_text = str;
            if (g_item_status) {
                g_item_status.title = [NSString stringWithFormat:@"Computer Mirror v%@ · %@", cm_mac_app_version(), str];
            }
        });
    }
}

void cm_mac_lock_screen(void) {
    static void *handle = NULL;
    if (!handle) {
        handle = dlopen("/System/Library/PrivateFrameworks/login.framework/Versions/Current/login", RTLD_LAZY);
    }
    if (handle) {
        typedef void (*LockFn)(void);
        LockFn fn = (LockFn)dlsym(handle, "SACLockScreenImmediate");
        if (fn) {
            fn();
            return;
        }
    }
    @autoreleasepool {
        NSTask *task = [[NSTask alloc] init];
        task.executableURL = [NSURL fileURLWithPath:@"/usr/bin/pmset"];
        task.arguments = @[@"displaysleepnow"];
        [task launchAndReturnError:nil];
    }
}

@interface CmMacAppDelegate : NSObject <NSApplicationDelegate, NSMenuDelegate>
@end

@implementation CmMacAppDelegate

- (void)refreshMenuItems {
    BOOL scr = CGPreflightScreenCaptureAccess();
    BOOL acc = CGPreflightPostEventAccess();
    if (g_status_item && g_status_item.button) {
        if (g_status_item.button.image) {
            g_status_item.button.title = (scr && acc) ? @"" : @"!";
        } else {
            g_status_item.button.title = (scr && acc) ? @"CM2" : @"CM2!";
        }
        g_status_item.button.toolTip = (scr && acc)
            ? [NSString stringWithFormat:@"Computer Mirror v%@ Native Host", cm_mac_app_version()]
            : [NSString stringWithFormat:CM_TR(@"Computer Mirror v%@ — Permissions Required (Click)", @"Computer Mirror v%@ — 권한 설정 필요 (클릭)"), cm_mac_app_version()];
    }
    g_item_status.title = [NSString stringWithFormat:@"Computer Mirror v%@ · %@", cm_mac_app_version(), g_mac_status_text ?: CM_TR(@"Idle", @"대기 중")];
    g_item_screen.title = scr
        ? CM_TR(@"Screen Recording: Allowed ✓", @"화면 녹화 권한: 허용됨 ✓")
        : CM_TR(@"Screen Recording: Required (Click to open Settings)", @"화면 녹화 권한: 필요 (클릭하여 설정 열기)");
    g_item_access.title = acc
        ? CM_TR(@"Accessibility: Allowed ✓", @"손쉬운 사용 권한: 허용됨 ✓")
        : CM_TR(@"Accessibility: Required (Click to open Settings)", @"손쉬운 사용 권한: 필요 (클릭하여 설정 열기)");
    g_item_lock.state = atomic_load(&g_mac_lock_on_disc) ? NSControlStateValueOn : NSControlStateValueOff;
    if (g_item_audio) {
        g_item_audio.state = atomic_load(&g_mac_audio_enabled) ? NSControlStateValueOn : NSControlStateValueOff;
    }
}

- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    (void)notification;
    cm_init_cursor_refs_on_main();
    cm_init_tis_observer_on_main();

    g_status_item = [[NSStatusBar systemStatusBar] statusItemWithLength:NSVariableStatusItemLength];
    if (g_status_item.button) {
        NSImage *img = [NSImage imageWithSystemSymbolName:@"display.2" accessibilityDescription:@"Computer Mirror"];
        if (img) {
            [img setTemplate:YES];
            g_status_item.button.image = img;
        } else {
            g_status_item.button.title = @"CM2";
        }
        g_status_item.button.toolTip = [NSString stringWithFormat:@"Computer Mirror v%@ Native Host", cm_mac_app_version()];
    }

    g_status_menu = [[NSMenu alloc] initWithTitle:@"Computer Mirror"];
    g_status_menu.delegate = self;

    g_item_status = [[NSMenuItem alloc] initWithTitle:[NSString stringWithFormat:@"Computer Mirror v%@ · %@", cm_mac_app_version(), CM_TR(@"Idle", @"대기 중")] action:nil keyEquivalent:@""];
    g_item_status.enabled = NO;
    [g_status_menu addItem:g_item_status];
    [g_status_menu addItem:[NSMenuItem separatorItem]];

    g_item_screen = [[NSMenuItem alloc] initWithTitle:CM_TR(@"Checking Screen Recording permission...", @"화면 녹화 권한 확인 중...") action:@selector(openScreenSettings:) keyEquivalent:@""];
    g_item_screen.target = self;
    [g_status_menu addItem:g_item_screen];

    g_item_access = [[NSMenuItem alloc] initWithTitle:CM_TR(@"Checking Accessibility permission...", @"손쉬운 사용 권한 확인 중...") action:@selector(openAccessSettings:) keyEquivalent:@""];
    g_item_access.target = self;
    [g_status_menu addItem:g_item_access];

    [g_status_menu addItem:[NSMenuItem separatorItem]];

    g_item_lock = [[NSMenuItem alloc] initWithTitle:CM_TR(@"Lock screen on remote disconnect", @"원격 종료 시 화면 잠금") action:@selector(toggleLock:) keyEquivalent:@""];
    g_item_lock.target = self;
    [g_status_menu addItem:g_item_lock];

    g_item_audio = [[NSMenuItem alloc] initWithTitle:CM_TR(@"Remote audio streaming (48 kHz stereo)", @"원격 오디오 스트리밍 (48kHz 스테레오)") action:@selector(toggleAudio:) keyEquivalent:@""];
    g_item_audio.target = self;
    [g_status_menu addItem:g_item_audio];

    NSMenuItem *recv_item = [[NSMenuItem alloc] initWithTitle:CM_TR(@"Open received files folder", @"받은 파일 폴더 열기") action:@selector(openRecvFolder:) keyEquivalent:@""];
    recv_item.target = self;
    [g_status_menu addItem:recv_item];

    NSMenuItem *log_item = [[NSMenuItem alloc] initWithTitle:CM_TR(@"Open host log", @"호스트 로그 열기") action:@selector(openLog:) keyEquivalent:@""];
    log_item.target = self;
    [g_status_menu addItem:log_item];

    [g_status_menu addItem:[NSMenuItem separatorItem]];

    NSMenuItem *quit_item = [[NSMenuItem alloc] initWithTitle:CM_TR(@"Quit Computer Mirror", @"Computer Mirror 종료") action:@selector(quitHost:) keyEquivalent:@"q"];
    quit_item.target = self;
    [g_status_menu addItem:quit_item];

    [self refreshMenuItems];
    g_status_item.menu = g_status_menu;
}

- (void)menuWillOpen:(NSMenu *)menu {
    (void)menu;
    [self refreshMenuItems];
}

- (void)openScreenSettings:(id)sender {
    (void)sender;
    NSURL *url = [NSURL URLWithString:@"x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"];
    [[NSWorkspace sharedWorkspace] openURL:url];
}

- (void)openAccessSettings:(id)sender {
    (void)sender;
    NSURL *url = [NSURL URLWithString:@"x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"];
    [[NSWorkspace sharedWorkspace] openURL:url];
}

- (void)toggleLock:(id)sender {
    (void)sender;
    bool next = !atomic_load(&g_mac_lock_on_disc);
    atomic_store(&g_mac_lock_on_disc, next);
    [self refreshMenuItems];
}

- (void)toggleAudio:(id)sender {
    (void)sender;
    bool next = !atomic_load(&g_mac_audio_enabled);
    atomic_store(&g_mac_audio_enabled, next);
    [self refreshMenuItems];
}

- (void)openRecvFolder:(id)sender {
    (void)sender;
    NSString *path = [NSHomeDirectory() stringByAppendingPathComponent:@"Downloads/ComputerMirror"];
    [[NSFileManager defaultManager] createDirectoryAtPath:path withIntermediateDirectories:YES attributes:nil error:nil];
    [[NSWorkspace sharedWorkspace] openURL:[NSURL fileURLWithPath:path]];
}

- (void)openLog:(id)sender {
    (void)sender;
    NSString *path = [NSHomeDirectory() stringByAppendingPathComponent:@"Library/Logs/ComputerMirrorHost.log"];
    [[NSWorkspace sharedWorkspace] openURL:[NSURL fileURLWithPath:path]];
}

- (void)quitHost:(id)sender {
    (void)sender;
    atomic_store(&g_mac_shutdown, true);
    cm_tis_teardown_on_main();
    [NSApp stop:nil];
    NSEvent *ev = [NSEvent otherEventWithType:NSEventTypeApplicationDefined
                                     location:NSZeroPoint
                                modifierFlags:0
                                    timestamp:0
                                 windowNumber:0
                                      context:nil
                                      subtype:0
                                        data1:0
                                        data2:0];
    [NSApp postEvent:ev atStart:YES];
}

- (void)applicationWillTerminate:(NSNotification *)notification {
    (void)notification;
    atomic_store(&g_mac_shutdown, true);
    cm_tis_teardown_on_main();
}

- (BOOL)applicationShouldHandleReopen:(NSApplication *)sender hasVisibleWindows:(BOOL)flag {
    (void)sender;
    (void)flag;
    return NO;
}
@end

static CmMacAppDelegate *g_app_delegate = nil;

void cm_mac_run_app_loop(void) {
    @autoreleasepool {
        NSApplication *app = [NSApplication sharedApplication];
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];
        g_app_delegate = [[CmMacAppDelegate alloc] init];
        [app setDelegate:g_app_delegate];
        [app run];
    }
}

void cm_mac_stop_app_loop(void) {
    atomic_fetch_add_explicit(&g_hangul_toggle_gen, 1, memory_order_acq_rel);
    dispatch_async(dispatch_get_main_queue(), ^{
        @autoreleasepool {
            cm_tis_teardown_on_main();
            [NSApp stop:nil];
            // Post a dummy event so [NSApp run] wakes immediately and exits.
            NSEvent *ev = [NSEvent otherEventWithType:NSEventTypeApplicationDefined
                                             location:NSZeroPoint
                                        modifierFlags:0
                                            timestamp:0
                                         windowNumber:0
                                              context:nil
                                              subtype:0
                                                data1:0
                                                data2:0];
            [NSApp postEvent:ev atStart:YES];
        }
    });
}

void cm_mac_init_appkit(void) {
    // Kept as no-op for CLI utilities (--probe-hw / --bench-encode) so LaunchServices
    // AppleEvents never time out with -1712 when running short-lived commands.
}

uint8_t cm_mac_screen_allowed(void) {
    return CGPreflightScreenCaptureAccess() ? 1 : 0;
}

uint8_t cm_mac_request_screen(void) {
    return CGRequestScreenCaptureAccess() ? 1 : 0;
}

uint8_t cm_mac_accessibility_allowed(void) {
    return CGPreflightPostEventAccess() ? 1 : 0;
}

void cm_mac_gpu_name(char *buf, size_t buf_len) {
    @autoreleasepool {
        if (!buf || buf_len == 0) return;
        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        const char *name = dev ? [[dev name] UTF8String] : "Apple Silicon GPU";
        if (!name) name = "Apple Silicon GPU";
        strncpy(buf, name, buf_len - 1);
        buf[buf_len - 1] = '\0';
    }
}

uint32_t cm_mac_list_displays(CmMacDisplayInfo *out_list, uint32_t max_count) {
    CGDirectDisplayID ids[16];
    uint32_t count = 0;
    if (CGGetActiveDisplayList(16, ids, &count) != kCGErrorSuccess || count == 0) {
        return 0;
    }
    if (count > max_count) count = max_count;
    for (uint32_t i = 0; i < count; i++) {
        CGDirectDisplayID did = ids[i];
        CGRect bounds = CGDisplayBounds(did);
        size_t pw = (size_t)bounds.size.width;
        size_t ph = (size_t)bounds.size.height;
        CGDisplayModeRef mode = CGDisplayCopyDisplayMode(did);
        if (mode) {
            size_t mpw = CGDisplayModeGetPixelWidth(mode);
            size_t mph = CGDisplayModeGetPixelHeight(mode);
            if (mpw > 0 && mph > 0) {
                pw = mpw;
                ph = mph;
            }
            CGDisplayModeRelease(mode);
        }
        out_list[i].display_id = (uint32_t)did;
        out_list[i].pixel_width = (uint32_t)pw;
        out_list[i].pixel_height = (uint32_t)ph;
        out_list[i].logical_left = (int32_t)bounds.origin.x;
        out_list[i].logical_top = (int32_t)bounds.origin.y;
        out_list[i].logical_width = (int32_t)bounds.size.width;
        out_list[i].logical_height = (int32_t)bounds.size.height;
    }
    return count;
}

static uint8_t cm_test_vt_encoder(CMVideoCodecType codec_type, bool require_hw) {
    NSDictionary *spec = require_hw
        ? @{
            (__bridge NSString *)kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: @YES,
            (__bridge NSString *)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: @YES,
          }
        : @{
            (__bridge NSString *)kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: @YES,
          };
    VTCompressionSessionRef session = NULL;
    OSStatus st = VTCompressionSessionCreate(
        kCFAllocatorDefault,
        1920,
        1080,
        codec_type,
        (__bridge CFDictionaryRef)spec,
        NULL,
        NULL,
        NULL,
        NULL,
        &session
    );
    if (st == noErr && session != NULL) {
        VTCompressionSessionInvalidate(session);
        CFRelease(session);
        return 1;
    }
    return 0;
}

uint8_t cm_mac_probe_hw_encoder(uint8_t codec) {
    CMVideoCodecType ctype = (codec == CM_CODEC_HEVC) ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264;
    return cm_test_vt_encoder(ctype, true);
}

// -----------------------------------------------------------------------------
// Zero-Copy ScreenCaptureKit + VideoToolbox Pipeline
// -----------------------------------------------------------------------------

@class CmStreamDelegate;

typedef struct CmMacPipeline {
    VTCompressionSessionRef vt_session;
    SCStream *sc_stream;
    CmStreamDelegate *sc_delegate;
    dispatch_queue_t capture_queue;
    dispatch_queue_t audio_queue;
    dispatch_queue_t pattern_queue;
    dispatch_source_t pattern_timer;

    pthread_mutex_t pb_lock;
    CVPixelBufferRef last_pb;
    CVPixelBufferPoolRef pattern_pool;
    uint32_t pattern_frame;

    CmMacFrameCallback frame_cb;
    CmMacAudioCallback audio_cb;
    void *user_ctx;

    uint8_t codec;
    uint8_t pattern_mode;
    uint32_t enc_width;
    uint32_t enc_height;
    uint32_t fps;
    uint32_t bitrate_bps;
    uint64_t frame_index;

    atomic_bool running;
    atomic_bool force_idr;
    atomic_bool audio_enabled;
    atomic_uint_fast64_t last_emit_us;

    CmMacPipelineInfo info;
} CmMacPipeline;

// Append 4-byte Annex-B start code + payload
static void cm_append_nal(NSMutableData *dst, const uint8_t *bytes, size_t len) {
    static const uint8_t start_code[4] = {0x00, 0x00, 0x00, 0x01};
    [dst appendBytes:start_code length:4];
    [dst appendBytes:bytes length:len];
}

// VideoToolbox compression output callback -> converts HVCC/AVCC to Annex-B and calls Rust!
static void cm_vt_output_callback(
    void *outputCallbackRefCon,
    void *sourceFrameRefCon,
    OSStatus status,
    VTEncodeInfoFlags infoFlags,
    CMSampleBufferRef sampleBuffer
) {
    (void)infoFlags;
    if (status != noErr || sampleBuffer == NULL || !CMSampleBufferDataIsReady(sampleBuffer)) {
        return;
    }
    CmMacPipeline *pipe = (CmMacPipeline *)outputCallbackRefCon;
    if (!pipe || !atomic_load(&pipe->running)) {
        return;
    }

    uint64_t t0_us = (uint64_t)(uintptr_t)sourceFrameRefCon;
    uint64_t now_us = cm_monotonic_us();
    uint64_t diff_us = (now_us >= t0_us) ? (now_us - t0_us) : 0;
    uint16_t encode_us = (diff_us > 65535ULL) ? 65535 : (uint16_t)diff_us;

    @autoreleasepool {
        // Detect sync/keyframe via sample attachment
        bool is_keyframe = true;
        CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
        if (attachments && CFArrayGetCount(attachments) > 0) {
            CFDictionaryRef dict = (CFDictionaryRef)CFArrayGetValueAtIndex(attachments, 0);
            if (dict) {
                CFBooleanRef not_sync = (CFBooleanRef)CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync);
                if (not_sync == kCFBooleanTrue) {
                    is_keyframe = false;
                }
            }
        }

        CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sampleBuffer);
        if (!block) return;

        size_t total_len = CMBlockBufferGetDataLength(block);
        if (total_len == 0) return;

        NSMutableData *annexb = [NSMutableData dataWithCapacity:total_len + 256];

        // Extract NAL length header size and prepend VPS/SPS/PPS on keyframes
        int nal_len_size = 4;
        CMFormatDescriptionRef fmt = CMSampleBufferGetFormatDescription(sampleBuffer);
        if (fmt) {
            if (pipe->codec == CM_CODEC_HEVC) {
                size_t ps_count = 0;
                int header_len = 4;
                if (CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(fmt, 0, NULL, NULL, &ps_count, &header_len) == noErr) {
                    if (header_len == 1 || header_len == 2 || header_len == 4) {
                        nal_len_size = header_len;
                    }
                    if (is_keyframe) {
                        for (size_t i = 0; i < ps_count; i++) {
                            const uint8_t *ps_ptr = NULL;
                            size_t ps_len = 0;
                            if (CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(fmt, i, &ps_ptr, &ps_len, NULL, NULL) == noErr && ps_ptr && ps_len > 0) {
                                cm_append_nal(annexb, ps_ptr, ps_len);
                            }
                        }
                    }
                }
            } else {
                size_t ps_count = 0;
                int header_len = 4;
                if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, 0, NULL, NULL, &ps_count, &header_len) == noErr) {
                    if (header_len == 1 || header_len == 2 || header_len == 4) {
                        nal_len_size = header_len;
                    }
                    if (is_keyframe) {
                        for (size_t i = 0; i < ps_count; i++) {
                            const uint8_t *ps_ptr = NULL;
                            size_t ps_len = 0;
                            if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, i, &ps_ptr, &ps_len, NULL, NULL) == noErr && ps_ptr && ps_len > 0) {
                                cm_append_nal(annexb, ps_ptr, ps_len);
                            }
                        }
                    }
                }
            }
        }

        // Obtain contiguous access to compressed NAL bytes
        char *raw_ptr = NULL;
        size_t len_at_offset = 0;
        uint8_t *copied_buf = NULL;
        const uint8_t *src = NULL;
        if (CMBlockBufferIsRangeContiguous(block, 0, total_len) &&
            CMBlockBufferGetDataPointer(block, 0, &len_at_offset, NULL, &raw_ptr) == kCMBlockBufferNoErr &&
            len_at_offset >= total_len && raw_ptr != NULL) {
            src = (const uint8_t *)raw_ptr;
        } else {
            copied_buf = (uint8_t *)malloc(total_len);
            if (!copied_buf) return;
            if (CMBlockBufferCopyDataBytes(block, 0, total_len, copied_buf) != kCMBlockBufferNoErr) {
                free(copied_buf);
                return;
            }
            src = copied_buf;
        }

        size_t off = 0;
        while (off + (size_t)nal_len_size <= total_len) {
            uint32_t nal_len = 0;
            for (int b = 0; b < nal_len_size; b++) {
                nal_len = (nal_len << 8) | src[off + b];
            }
            off += (size_t)nal_len_size;
            if (nal_len == 0 || off + nal_len > total_len) {
                break;
            }
            cm_append_nal(annexb, src + off, nal_len);
            off += nal_len;
        }

        if (copied_buf) {
            free(copied_buf);
        }

        if ([annexb length] > 0 && pipe->frame_cb) {
            atomic_store(&pipe->last_emit_us, cm_monotonic_us());
            pipe->frame_cb(
                pipe->user_ctx,
                (const uint8_t *)[annexb bytes],
                [annexb length],
                is_keyframe ? 1 : 0,
                encode_us,
                (uint16_t)pipe->enc_width,
                (uint16_t)pipe->enc_height
            );
        }
    }
}

static void cm_encode_pixel_buffer(CmMacPipeline *pipe, CVPixelBufferRef pb, bool force_idr_now) {
    if (!pipe || !pb || !pipe->vt_session || !atomic_load(&pipe->running)) {
        return;
    }

    bool pending_idr = atomic_exchange(&pipe->force_idr, false);
    bool need_idr = force_idr_now || pending_idr;
    NSDictionary *frame_props = need_idr
        ? @{ (__bridge NSString *)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES }
        : nil;

    CMTime pts = CMTimeMake((int64_t)pipe->frame_index, (int32_t)(pipe->fps > 0 ? pipe->fps : 60));
    CMTime dur = CMTimeMake(1, (int32_t)(pipe->fps > 0 ? pipe->fps : 60));
    pipe->frame_index++;

    uint64_t t0_us = cm_monotonic_us();
    VTEncodeInfoFlags flags = 0;
    VTCompressionSessionEncodeFrame(
        pipe->vt_session,
        pb,
        pts,
        dur,
        (__bridge CFDictionaryRef)frame_props,
        (void *)(uintptr_t)t0_us,
        &flags
    );
}

@interface CmStreamDelegate : NSObject <SCStreamOutput, SCStreamDelegate> {
    _Atomic(CmMacPipeline *) _pipe;
}
- (void)attachPipe:(CmMacPipeline *)pipe;
- (void)detachPipe;
- (CmMacPipeline *)loadPipe;
@end

static void cm_handle_audio_sample_buffer(CmMacPipeline *pipe, CMSampleBufferRef sampleBuffer) {
    if (!pipe || !pipe->audio_cb || !atomic_load(&pipe->running)) return;
    if (!atomic_load(&pipe->audio_enabled)) return;
    if (!CMSampleBufferDataIsReady(sampleBuffer)) return;

    CMFormatDescriptionRef fmt = CMSampleBufferGetFormatDescription(sampleBuffer);
    if (!fmt) return;
    const AudioStreamBasicDescription *asbd = CMAudioFormatDescriptionGetStreamBasicDescription(fmt);
    if (!asbd || asbd->mFormatID != kAudioFormatLinearPCM || asbd->mChannelsPerFrame == 0) return;

    size_t abl_size = 0;
    OSStatus st = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sampleBuffer, &abl_size, NULL, 0, NULL, NULL, 0, NULL);
    if (st != noErr || abl_size < sizeof(AudioBufferList) || abl_size > 4096) return;

    _Alignas(AudioBufferList) uint8_t abl_storage[4096];
    AudioBufferList *abl = (AudioBufferList *)abl_storage;
    CMBlockBufferRef block_buf = NULL;
    st = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sampleBuffer,
        NULL,
        abl,
        abl_size,
        NULL,
        NULL,
        kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
        &block_buf
    );
    if (st != noErr || !block_buf || abl->mNumberBuffers == 0) {
        if (block_buf) CFRelease(block_buf);
        return;
    }

    uint32_t sr = (uint32_t)(asbd->mSampleRate > 0.0 ? asbd->mSampleRate : 48000.0);
    bool is_float = (asbd->mFormatFlags & kAudioFormatFlagIsFloat) != 0;
    bool is_non_interleaved = (asbd->mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
    uint32_t bits = asbd->mBitsPerChannel;
    uint32_t ch = asbd->mChannelsPerFrame;

    size_t frames = 0;
    if (is_non_interleaved && is_float && bits == 32 && abl->mBuffers[0].mData) {
        frames = abl->mBuffers[0].mDataByteSize / sizeof(float);
        if (frames > 0) {
            float stack_buf[4096];
            float *dst = (frames * 2 <= 4096) ? stack_buf : (float *)malloc(frames * 2 * sizeof(float));
            if (dst) {
                const float *l_ptr = (const float *)abl->mBuffers[0].mData;
                const float *r_ptr = (abl->mNumberBuffers >= 2 && abl->mBuffers[1].mData &&
                                      abl->mBuffers[1].mDataByteSize >= frames * sizeof(float))
                    ? (const float *)abl->mBuffers[1].mData
                    : l_ptr;
                for (size_t i = 0; i < frames; i++) {
                    dst[i * 2] = l_ptr[i];
                    dst[i * 2 + 1] = r_ptr[i];
                }
                pipe->audio_cb(pipe->user_ctx, dst, frames, sr);
                if (dst != stack_buf) free(dst);
            }
        }
    } else if (!is_non_interleaved && is_float && bits == 32 && abl->mBuffers[0].mData) {
        frames = abl->mBuffers[0].mDataByteSize / (sizeof(float) * ch);
        if (frames > 0) {
            const float *src = (const float *)abl->mBuffers[0].mData;
            if (ch == 2) {
                pipe->audio_cb(pipe->user_ctx, src, frames, sr);
            } else {
                float stack_buf[4096];
                float *dst = (frames * 2 <= 4096) ? stack_buf : (float *)malloc(frames * 2 * sizeof(float));
                if (dst) {
                    for (size_t i = 0; i < frames; i++) {
                        float l = src[i * ch];
                        float r = (ch >= 2) ? src[i * ch + 1] : l;
                        dst[i * 2] = l;
                        dst[i * 2 + 1] = r;
                    }
                    pipe->audio_cb(pipe->user_ctx, dst, frames, sr);
                    if (dst != stack_buf) free(dst);
                }
            }
        }
    } else if (!is_non_interleaved && !is_float && bits == 16 && abl->mBuffers[0].mData) {
        frames = abl->mBuffers[0].mDataByteSize / (sizeof(int16_t) * ch);
        if (frames > 0) {
            const int16_t *src = (const int16_t *)abl->mBuffers[0].mData;
            float stack_buf[4096];
            float *dst = (frames * 2 <= 4096) ? stack_buf : (float *)malloc(frames * 2 * sizeof(float));
            if (dst) {
                for (size_t i = 0; i < frames; i++) {
                    float l = (float)src[i * ch] / 32768.0f;
                    float r = (ch >= 2) ? ((float)src[i * ch + 1] / 32768.0f) : l;
                    dst[i * 2] = l;
                    dst[i * 2 + 1] = r;
                }
                pipe->audio_cb(pipe->user_ctx, dst, frames, sr);
                if (dst != stack_buf) free(dst);
            }
        }
    }

    CFRelease(block_buf);
}

@implementation CmStreamDelegate

- (void)attachPipe:(CmMacPipeline *)pipe {
    atomic_store_explicit(&_pipe, pipe, memory_order_release);
}

- (void)detachPipe {
    atomic_store_explicit(&_pipe, NULL, memory_order_release);
}

- (CmMacPipeline *)loadPipe {
    return atomic_load_explicit(&_pipe, memory_order_acquire);
}

- (void)stream:(SCStream *)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
    ofType:(SCStreamOutputType)type
{
    (void)stream;
    CmMacPipeline *pipe = [self loadPipe];
    if (!pipe || !atomic_load(&pipe->running)) {
        return;
    }
    if (type == SCStreamOutputTypeAudio) {
        cm_handle_audio_sample_buffer(pipe, sampleBuffer);
        return;
    }
    if (type != SCStreamOutputTypeScreen) {
        return;
    }

    // Check ScreenCaptureKit frame status; ignore Idle / Blank / Suspended
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
    if (attachments && CFArrayGetCount(attachments) > 0) {
        CFDictionaryRef dict = (CFDictionaryRef)CFArrayGetValueAtIndex(attachments, 0);
        if (dict) {
            NSNumber *statusNum = (__bridge NSNumber *)CFDictionaryGetValue(dict, (__bridge const void *)SCStreamFrameInfoStatus);
            if (statusNum && [statusNum integerValue] != SCFrameStatusComplete) {
                return;
            }
        }
    }

    CVPixelBufferRef pb = CMSampleBufferGetImageBuffer(sampleBuffer);
    if (!pb) return;

    // Retain latest GPU IOSurface NV12 buffer so static screens can answer PLI/IDR immediately!
    pthread_mutex_lock(&pipe->pb_lock);
    if (pipe->last_pb) {
        CVPixelBufferRelease(pipe->last_pb);
    }
    pipe->last_pb = CVPixelBufferRetain(pb);
    pthread_mutex_unlock(&pipe->pb_lock);

    cm_encode_pixel_buffer(pipe, pb, false);
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream;
    if (error) {
        fprintf(stderr, "[mac-capture] SCStream stopped with error: %s\n", [[error localizedDescription] UTF8String]);
    }
}

@end

static int cm_configure_vt_bitrate(VTCompressionSessionRef session, uint32_t bitrate_bps) {
    if (!session) return -1;
    int32_t avg = (int32_t)bitrate_bps;
    CFNumberRef avg_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &avg);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_AverageBitRate, avg_num);
    CFRelease(avg_num);

    // Peak constrained low-delay VBR: 1.5x bytes per 1.0s window
    int64_t peak_bytes = ((int64_t)bitrate_bps * 3) / (2 * 8);
    if (peak_bytes < 250000) peak_bytes = 250000;
    double window_sec = 1.0;
    NSArray *limits = @[ @(peak_bytes), @(window_sec) ];
    VTSessionSetProperty(session, kVTCompressionPropertyKey_DataRateLimits, (__bridge CFArrayRef)limits);
    return 0;
}

static int cm_create_vt_session(CmMacPipeline *pipe, uint8_t req_codec) {
    // Codec preference order: Auto/Hevc -> [HEVC, H264]; H264 -> [H264]
    uint8_t order[2];
    int n_order = 0;
    if (req_codec == CM_CODEC_H264) {
        order[n_order++] = CM_CODEC_H264;
    } else {
        order[n_order++] = CM_CODEC_HEVC;
        order[n_order++] = CM_CODEC_H264;
    }

    for (int i = 0; i < n_order; i++) {
        uint8_t c = order[i];
        CMVideoCodecType ctype = (c == CM_CODEC_HEVC) ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264;

        for (int hw_pass = 0; hw_pass < 3; hw_pass++) {
            bool req_hw = (hw_pass < 2);
            bool low_lat_rc = (hw_pass == 0);
            NSMutableDictionary *spec = [NSMutableDictionary dictionaryWithDictionary:@{
                (__bridge NSString *)kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: @YES,
            }];
            if (req_hw) {
                spec[(__bridge NSString *)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder] = @YES;
            }
            if (low_lat_rc) {
                spec[(__bridge NSString *)kVTVideoEncoderSpecification_EnableLowLatencyRateControl] = @YES;
            }

            NSDictionary *src_attrs = @{
                (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
                (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey: @{},
            };

            VTCompressionSessionRef sess = NULL;
            OSStatus st = VTCompressionSessionCreate(
                kCFAllocatorDefault,
                (int32_t)pipe->enc_width,
                (int32_t)pipe->enc_height,
                ctype,
                (__bridge CFDictionaryRef)spec,
                (__bridge CFDictionaryRef)src_attrs,
                NULL,
                cm_vt_output_callback,
                pipe,
                &sess
            );
            if (st != noErr || !sess) {
                continue;
            }

            // Ultra-low-latency tuning (0 B-frames, RealTime, Speed Priority, Long GOP 10s, BT.709)
            VTSessionSetProperty(sess, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
            VTSessionSetProperty(sess, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
            VTSessionSetProperty(sess, kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, kCFBooleanTrue);

            if (!low_lat_rc) {
                int32_t max_delay = 1;
                CFNumberRef delay_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &max_delay);
                VTSessionSetProperty(sess, kVTCompressionPropertyKey_MaxFrameDelayCount, delay_num);
                CFRelease(delay_num);
            }

            int32_t fps_val = (int32_t)(pipe->fps > 0 ? pipe->fps : 60);
            CFNumberRef fps_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &fps_val);
            VTSessionSetProperty(sess, kVTCompressionPropertyKey_ExpectedFrameRate, fps_num);
            CFRelease(fps_num);

            int32_t gop = fps_val * 10;
            CFNumberRef gop_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &gop);
            VTSessionSetProperty(sess, kVTCompressionPropertyKey_MaxKeyFrameInterval, gop_num);
            CFRelease(gop_num);

            double gop_sec = 10.0;
            CFNumberRef gop_sec_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberDoubleType, &gop_sec);
            VTSessionSetProperty(sess, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, gop_sec_num);
            CFRelease(gop_sec_num);

            if (c == CM_CODEC_HEVC) {
                VTSessionSetProperty(sess, kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_HEVC_Main_AutoLevel);
            } else {
                VTSessionSetProperty(sess, kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel);
                VTSessionSetProperty(sess, kVTCompressionPropertyKey_H264EntropyMode, kVTH264EntropyMode_CABAC);
            }

            VTSessionSetProperty(sess, kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2);
            VTSessionSetProperty(sess, kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2);
            VTSessionSetProperty(sess, kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2);

            cm_configure_vt_bitrate(sess, pipe->bitrate_bps);

            if (VTCompressionSessionPrepareToEncodeFrames(sess) != noErr) {
                VTCompressionSessionInvalidate(sess);
                CFRelease(sess);
                continue;
            }

            // Query actual hardware-accelerated property
            CFBooleanRef using_hw = kCFBooleanFalse;
            bool is_hw = req_hw;
            if (VTSessionCopyProperty(sess, kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder, kCFAllocatorDefault, &using_hw) == noErr && using_hw) {
                is_hw = (using_hw == kCFBooleanTrue);
                CFRelease(using_hw);
            }

            pipe->vt_session = sess;
            pipe->codec = c;
            pipe->info.codec = c;
            pipe->info.is_hardware = is_hw ? 1 : 0;
            snprintf(
                pipe->info.encoder_name,
                sizeof(pipe->info.encoder_name),
                "Apple VideoToolbox %s (%s)",
                (c == CM_CODEC_HEVC) ? "HEVC" : "H.264",
                is_hw ? "HW" : "SW"
            );
            return 0;
        }
    }
    return -1;
}

static void cm_compute_encode_dims(
    uint32_t src_w, uint32_t src_h,
    uint32_t max_w, uint32_t max_h,
    uint32_t *out_w, uint32_t *out_h
) {
    uint32_t w = src_w;
    uint32_t h = src_h;
    if (max_w >= 320 && max_h >= 240 && (w > max_w || h > max_h)) {
        double sw = (double)max_w / (double)w;
        double sh = (double)max_h / (double)h;
        double s = (sw < sh) ? sw : sh;
        w = (uint32_t)(w * s + 0.5);
        h = (uint32_t)(h * s + 0.5);
        if (w < 320) w = 320;
        if (h < 240) h = 240;
    }
    w = (w & ~1u);
    h = (h & ~1u);
    if (w < 2) w = 2;
    if (h < 2) h = 2;
    *out_w = w;
    *out_h = h;
}

static void cm_fill_pattern_nv12(CVPixelBufferRef pb, uint32_t frame) {
    CVPixelBufferLockBaseAddress(pb, 0);
    size_t w = CVPixelBufferGetWidth(pb);
    size_t h = CVPixelBufferGetHeight(pb);
    uint8_t *y_plane = (uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 0);
    size_t y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
    uint8_t *uv_plane = (uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 1);
    size_t uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);

    if (frame == 0) {
        for (size_t row = 0; row < h; row++) {
            memset(y_plane + row * y_stride, (uint8_t)(24 + (row * 160 / (h ? h : 1))), w);
        }
        for (size_t row = 0; row < h / 2; row++) {
            memset(uv_plane + row * uv_stride, 128, w);
        }
    }

    // Animate moving bright bar so encoder produces realistic motion vectors
    size_t bar_w = 96;
    if (bar_w > w) bar_w = w;
    size_t x = ((size_t)frame * 24) % ((w > bar_w) ? (w - bar_w) : 1);
    uint8_t y_val = (uint8_t)(100 + (frame * 7) % 130);
    uint8_t u_val = (uint8_t)(80 + (frame * 5) % 100);
    uint8_t v_val = (uint8_t)(80 + (frame * 11) % 100);

    size_t top = 120;
    size_t bot = top + 128;
    if (bot > h) bot = h;
    for (size_t row = top; row < bot; row++) {
        memset(y_plane + row * y_stride + x, y_val, bar_w);
    }
    for (size_t row = top / 2; row < bot / 2; row++) {
        uint8_t *dst = uv_plane + row * uv_stride + (x & ~1ULL);
        for (size_t col = 0; col + 1 < bar_w; col += 2) {
            dst[col] = u_val;
            dst[col + 1] = v_val;
        }
    }
    CVPixelBufferUnlockBaseAddress(pb, 0);
}

void cm_mac_pipeline_stop(CmMacPipeline *pipe);

CmMacPipeline *cm_mac_pipeline_start(
    uint8_t monitor_idx,
    uint8_t req_codec,
    uint32_t req_width,
    uint32_t req_height,
    uint32_t fps,
    uint32_t bitrate_bps,
    uint8_t pattern_mode,
    uint8_t audio_enabled,
    CmMacFrameCallback frame_cb,
    CmMacAudioCallback audio_cb,
    void *user_ctx,
    CmMacPipelineInfo *out_info,
    char *err_buf,
    size_t err_buf_len
) {
    @autoreleasepool {
        if (err_buf && err_buf_len > 0) err_buf[0] = '\0';

        CmMacPipeline *pipe = (CmMacPipeline *)calloc(1, sizeof(CmMacPipeline));
        if (!pipe) {
            if (err_buf) snprintf(err_buf, err_buf_len, "Out of memory");
            return NULL;
        }
        pthread_mutex_init(&pipe->pb_lock, NULL);
        pipe->frame_cb = frame_cb;
        pipe->audio_cb = audio_cb;
        pipe->user_ctx = user_ctx;
        pipe->fps = (fps >= 30 && fps <= 120) ? fps : 60;
        pipe->bitrate_bps = (bitrate_bps >= 2000000) ? bitrate_bps : 20000000;
        pipe->pattern_mode = pattern_mode;
        atomic_store(&pipe->running, true);
        atomic_store(&pipe->force_idr, true);
        atomic_store(&pipe->audio_enabled, audio_enabled != 0);
        atomic_store(&pipe->last_emit_us, cm_monotonic_us());

        if (pattern_mode) {
            uint32_t src_w = (req_width >= 320) ? (req_width & ~1u) : 1920;
            uint32_t src_h = (req_height >= 240) ? (req_height & ~1u) : 1200;
            pipe->enc_width = src_w;
            pipe->enc_height = src_h;
            pipe->info.monitor_idx = 0;
            pipe->info.monitor_count = 1;
            pipe->info.src_width = src_w;
            pipe->info.src_height = src_h;
            pipe->info.enc_width = src_w;
            pipe->info.enc_height = src_h;
            pipe->info.logical_left = 0;
            pipe->info.logical_top = 0;
            pipe->info.logical_width = (int32_t)src_w;
            pipe->info.logical_height = (int32_t)src_h;

            if (cm_create_vt_session(pipe, req_codec) != 0) {
                if (err_buf) snprintf(err_buf, err_buf_len, "Failed to create VideoToolbox compression session");
                pthread_mutex_destroy(&pipe->pb_lock);
                free(pipe);
                return NULL;
            }

            NSDictionary *pool_attrs = @{
                (__bridge NSString *)kCVPixelBufferPoolMinimumBufferCountKey: @4,
            };
            NSDictionary *pb_attrs = @{
                (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
                (__bridge NSString *)kCVPixelBufferWidthKey: @(src_w),
                (__bridge NSString *)kCVPixelBufferHeightKey: @(src_h),
                (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey: @{},
            };
            if (CVPixelBufferPoolCreate(kCFAllocatorDefault, (__bridge CFDictionaryRef)pool_attrs, (__bridge CFDictionaryRef)pb_attrs, &pipe->pattern_pool) != kCVReturnSuccess) {
                VTCompressionSessionInvalidate(pipe->vt_session);
                CFRelease(pipe->vt_session);
                pthread_mutex_destroy(&pipe->pb_lock);
                free(pipe);
                if (err_buf) snprintf(err_buf, err_buf_len, "CVPixelBufferPoolCreate failed");
                return NULL;
            }

            dispatch_queue_attr_t qattr = dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0);
            pipe->pattern_queue = dispatch_queue_create("net.computermirror.pattern", qattr);
            pipe->pattern_timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, pipe->pattern_queue);
            uint64_t interval_ns = 1000000000ULL / (uint64_t)pipe->fps;
            dispatch_source_set_timer(pipe->pattern_timer, DISPATCH_TIME_NOW, interval_ns, 500000ULL);
            dispatch_source_set_event_handler(pipe->pattern_timer, ^{
                if (!atomic_load(&pipe->running)) return;
                CVPixelBufferRef pb = NULL;
                if (CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, pipe->pattern_pool, &pb) == kCVReturnSuccess && pb) {
                    cm_fill_pattern_nv12(pb, pipe->pattern_frame++);
                    cm_encode_pixel_buffer(pipe, pb, false);
                    CVPixelBufferRelease(pb);
                }
            });
            dispatch_resume(pipe->pattern_timer);

            if (out_info) *out_info = pipe->info;
            return pipe;
        }

        // Real Zero-Copy ScreenCaptureKit path!
        __block SCShareableContent *content = nil;
        __block NSError *share_err = nil;
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        [SCShareableContent getShareableContentExcludingDesktopWindows:NO
                                                   onScreenWindowsOnly:YES
                                                     completionHandler:^(SCShareableContent *sc, NSError *err) {
            content = sc;
            share_err = err;
            dispatch_semaphore_signal(sem);
        }];
        if (dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) != 0 || !content || content.displays.count == 0) {
            if (err_buf) {
                snprintf(err_buf, err_buf_len, "ScreenCaptureKit getShareableContent failed: %s",
                         share_err ? [[share_err localizedDescription] UTF8String] : "no displays or Screen Recording permission denied");
            }
            pthread_mutex_destroy(&pipe->pb_lock);
            free(pipe);
            return NULL;
        }

        NSUInteger mon_count = content.displays.count;
        NSUInteger chosen = (monitor_idx < mon_count) ? monitor_idx : 0;
        SCDisplay *display = content.displays[chosen];
        CGDirectDisplayID did = display.displayID;
        CGRect bounds = CGDisplayBounds(did);

        uint32_t src_w = (uint32_t)display.width;
        uint32_t src_h = (uint32_t)display.height;
        CGDisplayModeRef mode = CGDisplayCopyDisplayMode(did);
        if (mode) {
            size_t mpw = CGDisplayModeGetPixelWidth(mode);
            size_t mph = CGDisplayModeGetPixelHeight(mode);
            if (mpw > 0 && mph > 0) {
                src_w = (uint32_t)mpw;
                src_h = (uint32_t)mph;
            }
            CGDisplayModeRelease(mode);
        }

        uint32_t enc_w = 0, enc_h = 0;
        cm_compute_encode_dims(src_w, src_h, req_width, req_height, &enc_w, &enc_h);
        pipe->enc_width = enc_w;
        pipe->enc_height = enc_h;
        pipe->info.monitor_idx = (uint8_t)chosen;
        pipe->info.monitor_count = (uint8_t)(mon_count > 16 ? 16 : mon_count);
        pipe->info.src_width = src_w;
        pipe->info.src_height = src_h;
        pipe->info.enc_width = enc_w;
        pipe->info.enc_height = enc_h;
        pipe->info.logical_left = (int32_t)bounds.origin.x;
        pipe->info.logical_top = (int32_t)bounds.origin.y;
        pipe->info.logical_width = (int32_t)bounds.size.width;
        pipe->info.logical_height = (int32_t)bounds.size.height;

        if (cm_create_vt_session(pipe, req_codec) != 0) {
            if (err_buf) snprintf(err_buf, err_buf_len, "Failed to create VideoToolbox hardware encoder");
            pthread_mutex_destroy(&pipe->pb_lock);
            free(pipe);
            return NULL;
        }

        SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
        SCStreamConfiguration *sc_cfg = [[SCStreamConfiguration alloc] init];
        sc_cfg.width = enc_w;
        sc_cfg.height = enc_h;
        sc_cfg.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        sc_cfg.minimumFrameInterval = CMTimeMake(1, (int32_t)pipe->fps);
        sc_cfg.queueDepth = 3;
        sc_cfg.showsCursor = NO;
        sc_cfg.scalesToFit = YES;
        sc_cfg.colorSpaceName = kCGColorSpaceITUR_709;
        if (audio_cb != NULL) {
            sc_cfg.capturesAudio = YES;
            sc_cfg.excludesCurrentProcessAudio = YES;
            sc_cfg.sampleRate = 48000;
            sc_cfg.channelCount = 2;
        }

        CmStreamDelegate *delegate = [[CmStreamDelegate alloc] init];
        [delegate attachPipe:pipe];
        pipe->sc_delegate = delegate;

        dispatch_queue_attr_t qattr = dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0);
        pipe->capture_queue = dispatch_queue_create("net.computermirror.sck", qattr);
        if (audio_cb != NULL) {
            pipe->audio_queue = dispatch_queue_create("net.computermirror.sck.audio", qattr);
        }

        SCStream *stream = [[SCStream alloc] initWithFilter:filter configuration:sc_cfg delegate:delegate];
        pipe->sc_stream = stream;

        NSError *add_err = nil;
        if (![stream addStreamOutput:delegate type:SCStreamOutputTypeScreen sampleHandlerQueue:pipe->capture_queue error:&add_err]) {
            if (err_buf) {
                snprintf(err_buf, err_buf_len, "SCStream addStreamOutput failed: %s",
                         add_err ? [[add_err localizedDescription] UTF8String] : "unknown");
            }
            pipe->sc_stream = nil;
            cm_mac_pipeline_stop(pipe);
            return NULL;
        }
        if (audio_cb != NULL && pipe->audio_queue) {
            NSError *audio_err = nil;
            if (![stream addStreamOutput:delegate type:SCStreamOutputTypeAudio sampleHandlerQueue:pipe->audio_queue error:&audio_err]) {
                fprintf(stderr, "[mac-audio] SCStream audio output unavailable (continuing video-only): %s\n",
                        audio_err ? [[audio_err localizedDescription] UTF8String] : "unknown");
            }
        }

        __block NSError *start_err = nil;
        dispatch_semaphore_t start_sem = dispatch_semaphore_create(0);
        [stream startCaptureWithCompletionHandler:^(NSError *err) {
            start_err = err;
            dispatch_semaphore_signal(start_sem);
        }];
        if (dispatch_semaphore_wait(start_sem, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) != 0 || start_err != nil) {
            if (err_buf) {
                snprintf(err_buf, err_buf_len, "SCStream startCapture failed: %s",
                         start_err ? [[start_err localizedDescription] UTF8String] : "timeout");
            }
            cm_mac_pipeline_stop(pipe);
            return NULL;
        }

        if (out_info) *out_info = pipe->info;
        return pipe;
    }
}

void cm_mac_pipeline_set_bitrate(CmMacPipeline *pipe, uint32_t bitrate_bps) {
    if (!pipe || !atomic_load(&pipe->running)) return;
    dispatch_queue_t q = pipe->pattern_mode ? pipe->pattern_queue : pipe->capture_queue;
    if (q) {
        dispatch_async(q, ^{
            if (!atomic_load(&pipe->running) || !pipe->vt_session) return;
            pipe->bitrate_bps = bitrate_bps;
            cm_configure_vt_bitrate(pipe->vt_session, bitrate_bps);
        });
    } else if (pipe->vt_session) {
        pipe->bitrate_bps = bitrate_bps;
        cm_configure_vt_bitrate(pipe->vt_session, bitrate_bps);
    }
}

void cm_mac_pipeline_force_idr(CmMacPipeline *pipe) {
    if (!pipe || !atomic_load(&pipe->running)) return;
    atomic_store(&pipe->force_idr, true);

    // If screen is static, immediately re-encode the retained GPU NV12 buffer as an IDR!
    if (!pipe->pattern_mode && pipe->capture_queue) {
        dispatch_async(pipe->capture_queue, ^{
            if (!atomic_load(&pipe->running)) return;
            pthread_mutex_lock(&pipe->pb_lock);
            CVPixelBufferRef pb = pipe->last_pb ? CVPixelBufferRetain(pipe->last_pb) : NULL;
            pthread_mutex_unlock(&pipe->pb_lock);
            if (pb) {
                cm_encode_pixel_buffer(pipe, pb, true);
                CVPixelBufferRelease(pb);
            }
        });
    }
}

void cm_mac_pipeline_keepalive(CmMacPipeline *pipe, uint32_t idle_ms) {
    if (!pipe || pipe->pattern_mode || !atomic_load(&pipe->running) || !pipe->capture_queue) return;
    uint64_t now = cm_monotonic_us();
    uint64_t last = atomic_load(&pipe->last_emit_us);
    if (now >= last && (now - last) >= ((uint64_t)idle_ms * 1000ULL)) {
        dispatch_async(pipe->capture_queue, ^{
            if (!atomic_load(&pipe->running)) return;
            pthread_mutex_lock(&pipe->pb_lock);
            CVPixelBufferRef pb = pipe->last_pb ? CVPixelBufferRetain(pipe->last_pb) : NULL;
            pthread_mutex_unlock(&pipe->pb_lock);
            if (pb) {
                cm_encode_pixel_buffer(pipe, pb, false);
                CVPixelBufferRelease(pb);
            }
        });
    }
}

void cm_mac_pipeline_set_audio_enabled(CmMacPipeline *pipe, uint8_t enabled) {
    if (!pipe) return;
    atomic_store(&pipe->audio_enabled, enabled != 0);
}

void cm_mac_pipeline_stop(CmMacPipeline *pipe) {
    if (!pipe) return;
    atomic_store(&pipe->running, false);

    if (pipe->pattern_timer) {
        dispatch_source_cancel(pipe->pattern_timer);
        pipe->pattern_timer = nil;
    }
    if (pipe->pattern_queue) {
        dispatch_sync(pipe->pattern_queue, ^{});
        pipe->pattern_queue = nil;
    }

    // Detach delegate atomically FIRST so no new ScreenCaptureKit callback can dereference `pipe`!
    if (pipe->sc_delegate) {
        [pipe->sc_delegate detachPipe];
    }

    if (pipe->sc_stream) {
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        [pipe->sc_stream stopCaptureWithCompletionHandler:^(NSError *err) {
            (void)err;
            dispatch_semaphore_signal(sem);
        }];
        dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC));
        if (pipe->sc_delegate) {
            [pipe->sc_stream removeStreamOutput:pipe->sc_delegate type:SCStreamOutputTypeScreen error:nil];
            [pipe->sc_stream removeStreamOutput:pipe->sc_delegate type:SCStreamOutputTypeAudio error:nil];
        }
        pipe->sc_stream = nil;
    }
    if (pipe->capture_queue) {
        dispatch_sync(pipe->capture_queue, ^{});
        pipe->capture_queue = nil;
    }
    if (pipe->audio_queue) {
        dispatch_sync(pipe->audio_queue, ^{});
        pipe->audio_queue = nil;
    }
    pipe->sc_delegate = nil;

    if (pipe->vt_session) {
        VTCompressionSessionCompleteFrames(pipe->vt_session, kCMTimeInvalid);
        VTCompressionSessionInvalidate(pipe->vt_session);
        CFRelease(pipe->vt_session);
        pipe->vt_session = NULL;
    }

    pthread_mutex_lock(&pipe->pb_lock);
    if (pipe->last_pb) {
        CVPixelBufferRelease(pipe->last_pb);
        pipe->last_pb = NULL;
    }
    pthread_mutex_unlock(&pipe->pb_lock);

    if (pipe->pattern_pool) {
        CVPixelBufferPoolRelease(pipe->pattern_pool);
        pipe->pattern_pool = NULL;
    }

    pthread_mutex_destroy(&pipe->pb_lock);
    free(pipe);
}

// -----------------------------------------------------------------------------
// Native CoreGraphics Mouse & Physical-ScanCode Keyboard Input
// -----------------------------------------------------------------------------

typedef struct {
    uint8_t simulate;
    uint8_t buttons;
    uint8_t uipi_blocked;
    int32_t mon_left;
    int32_t mon_top;
    int32_t mon_width;
    int32_t mon_height;
    double cur_x;
    double cur_y;
    uint64_t last_click_us;
    double last_click_x;
    double last_click_y;
    int64_t click_state;
    uint8_t last_click_btn;
    uint64_t mod_flags;
    uint64_t last_hangul_toggle_us;
    CGEventSourceRef event_source;
    uint8_t pressed_keys[128];
} CmMacInput;

CmMacInput *cm_mac_input_new(uint8_t simulate, int32_t left, int32_t top, int32_t width, int32_t height) {
    CmMacInput *inp = (CmMacInput *)calloc(1, sizeof(CmMacInput));
    if (!inp) return NULL;
    inp->simulate = simulate;
    inp->mon_left = left;
    inp->mon_top = top;
    inp->mon_width = width > 0 ? width : 1920;
    inp->mon_height = height > 0 ? height : 1080;
    inp->cur_x = (double)left + (double)inp->mon_width * 0.5;
    inp->cur_y = (double)top + (double)inp->mon_height * 0.5;
    inp->mod_flags = kCGEventFlagMaskNonCoalesced;
    if (!simulate) {
        inp->event_source = CGEventSourceCreate(kCGEventSourceStateHIDSystemState);
        dispatch_async(dispatch_get_main_queue(), ^{
            if (NSApp != nil) {
                cm_init_tis_observer_on_main();
            }
        });
    }
    return inp;
}

void cm_mac_input_set_rect(CmMacInput *inp, int32_t left, int32_t top, int32_t width, int32_t height) {
    if (!inp) return;
    inp->mon_left = left;
    inp->mon_top = top;
    inp->mon_width = width > 0 ? width : 1920;
    inp->mon_height = height > 0 ? height : 1080;
}

uint8_t cm_mac_input_blocked(CmMacInput *inp) {
    return inp ? inp->uipi_blocked : 0;
}

static bool cm_post_cg_event(CmMacInput *inp, CGEventRef ev) {
    if (!ev) return false;
    CGEventSetFlags(ev, (CGEventFlags)inp->mod_flags);
    CGEventPost(kCGHIDEventTap, ev);
    CFRelease(ev);
    return true;
}

uint8_t cm_mac_input_apply_mouse(
    CmMacInput *inp,
    uint16_t x_norm,
    uint16_t y_norm,
    int16_t dx,
    int16_t dy,
    uint8_t buttons,
    int16_t wheel_v,
    int16_t wheel_h,
    uint8_t flags
) {
    if (!inp) return 0;
    if (inp->simulate) {
        inp->buttons = buttons;
        return 1;
    }
    if (!CGPreflightPostEventAccess()) {
        inp->uipi_blocked = 1;
        return 0;
    }
    inp->uipi_blocked = 0;

    bool moved = false;
    if (flags & CM_MOUSE_FLAG_REL) {
        if (dx != 0 || dy != 0) {
            inp->cur_x += (double)dx;
            inp->cur_y += (double)dy;
            double max_x = (double)(inp->mon_left + inp->mon_width - 1);
            double max_y = (double)(inp->mon_top + inp->mon_height - 1);
            if (inp->cur_x < inp->mon_left) inp->cur_x = inp->mon_left;
            if (inp->cur_y < inp->mon_top) inp->cur_y = inp->mon_top;
            if (inp->cur_x > max_x) inp->cur_x = max_x;
            if (inp->cur_y > max_y) inp->cur_y = max_y;
            moved = true;
        }
    } else if (flags & CM_MOUSE_FLAG_ABS) {
        inp->cur_x = (double)inp->mon_left + ((double)x_norm / 65535.0) * (double)(inp->mon_width > 1 ? inp->mon_width - 1 : 1);
        inp->cur_y = (double)inp->mon_top + ((double)y_norm / 65535.0) * (double)(inp->mon_height > 1 ? inp->mon_height - 1 : 1);
        moved = true;
    }

    CGPoint pt = CGPointMake(inp->cur_x, inp->cur_y);
    uint8_t old_btn = inp->buttons;

    if (moved) {
        CGEventType mtype = kCGEventMouseMoved;
        CGMouseButton mbtn = kCGMouseButtonLeft;
        if (old_btn & 1) {
            mtype = kCGEventLeftMouseDragged;
            mbtn = kCGMouseButtonLeft;
        } else if (old_btn & 2) {
            mtype = kCGEventRightMouseDragged;
            mbtn = kCGMouseButtonRight;
        } else if (old_btn & 28) {
            mtype = kCGEventOtherMouseDragged;
            mbtn = (old_btn & 4) ? kCGMouseButtonCenter : ((old_btn & 8) ? (CGMouseButton)3 : (CGMouseButton)4);
        }
        CGEventRef ev = CGEventCreateMouseEvent(inp->event_source, mtype, pt, mbtn);
        cm_post_cg_event(inp, ev);
    }

    const struct { uint8_t mask; CGMouseButton btn; CGEventType down; CGEventType up; } map[5] = {
        { 1,  kCGMouseButtonLeft,   kCGEventLeftMouseDown,  kCGEventLeftMouseUp  },
        { 2,  kCGMouseButtonRight,  kCGEventRightMouseDown, kCGEventRightMouseUp },
        { 4,  kCGMouseButtonCenter, kCGEventOtherMouseDown, kCGEventOtherMouseUp },
        { 8,  (CGMouseButton)3,     kCGEventOtherMouseDown, kCGEventOtherMouseUp },
        { 16, (CGMouseButton)4,     kCGEventOtherMouseDown, kCGEventOtherMouseUp },
    };

    uint64_t now_us = cm_monotonic_us();
    for (int i = 0; i < 5; i++) {
        if ((old_btn ^ buttons) & map[i].mask) {
            bool is_down = (buttons & map[i].mask) != 0;
            if (is_down) {
                double dist = fabs(pt.x - inp->last_click_x) + fabs(pt.y - inp->last_click_y);
                if (inp->last_click_btn == map[i].mask && (now_us - inp->last_click_us) < 450000ULL && dist < 8.0) {
                    inp->click_state = (inp->click_state < 3) ? (inp->click_state + 1) : 1;
                } else {
                    inp->click_state = 1;
                }
                inp->last_click_us = now_us;
                inp->last_click_x = pt.x;
                inp->last_click_y = pt.y;
                inp->last_click_btn = map[i].mask;
            }
            CGEventRef ev = CGEventCreateMouseEvent(inp->event_source, is_down ? map[i].down : map[i].up, pt, map[i].btn);
            if (ev) {
                CGEventSetIntegerValueField(ev, kCGMouseEventClickState, inp->click_state > 0 ? inp->click_state : 1);
                if (map[i].mask >= 4) {
                    CGEventSetIntegerValueField(ev, kCGMouseEventButtonNumber, (int64_t)map[i].btn);
                }
                cm_post_cg_event(inp, ev);
            }
        }
    }
    inp->buttons = buttons;

    if (wheel_v != 0 || wheel_h != 0) {
        // Windows WHEEL_DELTA is 120 per notch -> convert to smooth pixel scroll (~42px per notch)
        int32_t sv = (wheel_v != 0) ? ((int32_t)wheel_v * 42) / 120 : 0;
        if (wheel_v != 0 && sv == 0) sv = (wheel_v > 0) ? 12 : -12;
        int32_t sh = (wheel_h != 0) ? (-(int32_t)wheel_h * 42) / 120 : 0;
        if (wheel_h != 0 && sh == 0) sh = (wheel_h > 0) ? -12 : 12;

        CGEventRef ev = CGEventCreateScrollWheelEvent2(inp->event_source, kCGScrollEventUnitPixel, 2, sv, sh, 0);
        cm_post_cg_event(inp, ev);
    }
    return 1;
}

// Map Windows PS/2 Set-1 scancode (+ extended) or VK to macOS CGKeyCode (`kVK_*`).
// Note: Windows Ctrl -> macOS Command (⌘) for ergonomic Windows->macOS shortcuts (Ctrl+C/V/Z/S/A/W/T),
// and Windows Win key -> macOS Control (⌃).
static int cm_translate_key_to_mac(uint16_t scancode, uint16_t vk, bool extended) {
    // Handle extended keys first (arrows, nav cluster, right ctrl/alt, win keys, numpad enter/div)
    if (extended) {
        switch (scancode) {
            case 0x1C: return 76;  // Numpad Enter -> kVK_ANSI_KeypadEnter
            case 0x1D: return 54;  // Right Ctrl -> kVK_RightCommand
            case 0x35: return 75;  // Numpad / -> kVK_ANSI_KeypadDivide
            case 0x38: return 61;  // Right Alt -> kVK_RightOption
            case 0x47: return 115; // Home
            case 0x48: return 126; // Up Arrow
            case 0x49: return 116; // Page Up
            case 0x4B: return 123; // Left Arrow
            case 0x4D: return 124; // Right Arrow
            case 0x4F: return 119; // End
            case 0x50: return 125; // Down Arrow
            case 0x51: return 121; // Page Down
            case 0x52: return 114; // Insert -> Help
            case 0x53: return 117; // Delete -> ForwardDelete
            case 0x5B: return 59;  // Left Win -> kVK_Control
            case 0x5C: return 62;  // Right Win -> kVK_RightControl
            default: break;
        }
    }

    // Standard PS/2 Set-1 scancodes
    switch (scancode) {
        case 0x01: return 53;  // Escape
        case 0x02: return 18;  // 1
        case 0x03: return 19;  // 2
        case 0x04: return 20;  // 3
        case 0x05: return 21;  // 4
        case 0x06: return 23;  // 5
        case 0x07: return 22;  // 6
        case 0x08: return 26;  // 7
        case 0x09: return 28;  // 8
        case 0x0A: return 25;  // 9
        case 0x0B: return 29;  // 0
        case 0x0C: return 27;  // -
        case 0x0D: return 24;  // =
        case 0x0E: return 51;  // Backspace -> Delete
        case 0x0F: return 48;  // Tab
        case 0x10: return 12;  // Q
        case 0x11: return 13;  // W
        case 0x12: return 14;  // E
        case 0x13: return 15;  // R
        case 0x14: return 17;  // T
        case 0x15: return 16;  // Y
        case 0x16: return 32;  // U
        case 0x17: return 34;  // I
        case 0x18: return 31;  // O
        case 0x19: return 35;  // P
        case 0x1A: return 33;  // [
        case 0x1B: return 30;  // ]
        case 0x1C: return 36;  // Enter -> Return
        case 0x1D: return 55;  // Left Ctrl -> kVK_Command
        case 0x1E: return 0;   // A
        case 0x1F: return 1;   // S
        case 0x20: return 2;   // D
        case 0x21: return 3;   // F
        case 0x22: return 5;   // G
        case 0x23: return 4;   // H
        case 0x24: return 38;  // J
        case 0x25: return 40;  // K
        case 0x26: return 37;  // L
        case 0x27: return 41;  // ;
        case 0x28: return 39;  // '
        case 0x29: return 50;  // `
        case 0x2A: return 56;  // Left Shift
        case 0x2B: return 42;  // Backslash
        case 0x2C: return 6;   // Z
        case 0x2D: return 7;   // X
        case 0x2E: return 8;   // C
        case 0x2F: return 9;   // V
        case 0x30: return 11;  // B
        case 0x31: return 45;  // N
        case 0x32: return 46;  // M
        case 0x33: return 43;  // ,
        case 0x34: return 47;  // .
        case 0x35: return 44;  // /
        case 0x36: return 60;  // Right Shift
        case 0x37: return 67;  // Numpad *
        case 0x38: return 58;  // Left Alt -> kVK_Option
        case 0x39: return 49;  // Space
        case 0x3A: return 57;  // CapsLock
        case 0x3B: return 122; // F1
        case 0x3C: return 120; // F2
        case 0x3D: return 99;  // F3
        case 0x3E: return 118; // F4
        case 0x3F: return 96;  // F5
        case 0x40: return 97;  // F6
        case 0x41: return 98;  // F7
        case 0x42: return 100; // F8
        case 0x43: return 101; // F9
        case 0x44: return 109; // F10
        case 0x57: return 103; // F11
        case 0x58: return 111; // F12
        case 0x47: return 89;  // Numpad 7
        case 0x48: return 91;  // Numpad 8
        case 0x49: return 92;  // Numpad 9
        case 0x4A: return 78;  // Numpad -
        case 0x4B: return 86;  // Numpad 4
        case 0x4C: return 87;  // Numpad 5
        case 0x4D: return 88;  // Numpad 6
        case 0x4E: return 69;  // Numpad +
        case 0x4F: return 83;  // Numpad 1
        case 0x50: return 84;  // Numpad 2
        case 0x51: return 85;  // Numpad 3
        case 0x52: return 82;  // Numpad 0
        case 0x53: return 65;  // Numpad .
        default: break;
    }

    // Fallback by Windows VK
    if (vk >= 'A' && vk <= 'Z') {
        static const uint8_t az[26] = {0,11,8,2,14,3,5,4,34,38,40,37,46,45,31,35,12,15,1,17,32,9,13,7,16,6};
        return az[vk - 'A'];
    }
    if (vk >= '0' && vk <= '9') {
        static const uint8_t d09[10] = {29,18,19,20,21,23,22,26,28,25};
        return d09[vk - '0'];
    }
    switch (vk) {
        case 0x08: return 51;  // VK_BACK
        case 0x09: return 48;  // VK_TAB
        case 0x0D: return 36;  // VK_RETURN
        case 0x10: case 0xA0: return 56;
        case 0xA1: return 60;
        case 0x11: case 0xA2: return 55;
        case 0xA3: return 54;
        case 0x12: case 0xA4: return 58;
        case 0xA5: return 61;
        case 0x14: return 57;
        case 0x1B: return 53;
        case 0x20: return 49;
        case 0x21: return 116;
        case 0x22: return 121;
        case 0x23: return 119;
        case 0x24: return 115;
        case 0x25: return 123;
        case 0x26: return 126;
        case 0x27: return 124;
        case 0x28: return 125;
        case 0x2E: return 117;
        case 0x5B: return 59;
        case 0x5C: return 62;
        default: return -1;
    }
}

// Standard IOKit/NeXT device-dependent modifier bits preserved on real macOS keyboard events.
#define CM_NX_DEVICELCTLKEYMASK   0x00000001ULL
#define CM_NX_DEVICELSHIFTKEYMASK 0x00000002ULL
#define CM_NX_DEVICERSHIFTKEYMASK 0x00000004ULL
#define CM_NX_DEVICELCMDKEYMASK   0x00000008ULL
#define CM_NX_DEVICERCMDKEYMASK   0x00000010ULL
#define CM_NX_DEVICELALTKEYMASK   0x00000020ULL
#define CM_NX_DEVICERALTKEYMASK   0x00000040ULL
#define CM_NX_DEVICERCTLKEYMASK   0x00002000ULL

static bool cm_mac_is_modifier_kc(int kc) {
    // Exclude CapsLock (57), which macOS handles as a toggle via AlphaShift.
    return (kc == 54 || kc == 55 || kc == 56 || kc == 58 || kc == 59 || kc == 60 || kc == 61 || kc == 62);
}

static void cm_update_mod_flags(CmMacInput *inp) {
    uint64_t f = kCGEventFlagMaskNonCoalesced;
    // Preserve live Caps Lock state so synthetic events never clear AlphaShift.
    f |= (uint64_t)(CGEventSourceFlagsState(kCGEventSourceStateHIDSystemState) & kCGEventFlagMaskAlphaShift);
    if (inp->pressed_keys[56]) f |= kCGEventFlagMaskShift | CM_NX_DEVICELSHIFTKEYMASK;
    if (inp->pressed_keys[60]) f |= kCGEventFlagMaskShift | CM_NX_DEVICERSHIFTKEYMASK;
    if (inp->pressed_keys[59]) f |= kCGEventFlagMaskControl | CM_NX_DEVICELCTLKEYMASK;
    if (inp->pressed_keys[62]) f |= kCGEventFlagMaskControl | CM_NX_DEVICERCTLKEYMASK;
    if (inp->pressed_keys[58]) f |= kCGEventFlagMaskAlternate | CM_NX_DEVICELALTKEYMASK;
    if (inp->pressed_keys[61]) f |= kCGEventFlagMaskAlternate | CM_NX_DEVICERALTKEYMASK;
    if (inp->pressed_keys[55]) f |= kCGEventFlagMaskCommand | CM_NX_DEVICELCMDKEYMASK;
    if (inp->pressed_keys[54]) f |= kCGEventFlagMaskCommand | CM_NX_DEVICERCMDKEYMASK;
    inp->mod_flags = f;
}

static bool cm_mac_read_input_switch_hotkey(int *out_kc, uint64_t *out_mods) {
    @autoreleasepool {
        NSDictionary *prefs = [[NSUserDefaults standardUserDefaults] persistentDomainForName:@"com.apple.symbolichotkeys"];
        id hotkeysObj = [prefs isKindOfClass:[NSDictionary class]] ? [prefs objectForKey:@"AppleSymbolicHotKeys"] : nil;
        NSDictionary *hotkeys = [hotkeysObj isKindOfClass:[NSDictionary class]] ? (NSDictionary *)hotkeysObj : nil;
        // Symbolic Hotkey 60 = "Select the previous input source" (default: Control+Space).
        id hk60Obj = hotkeys ? [hotkeys objectForKey:@"60"] : nil;
        if (![hk60Obj isKindOfClass:[NSDictionary class]]) {
            // Default macOS shortcut if preference was never customized.
            *out_kc = 49;
            *out_mods = kCGEventFlagMaskControl;
            return true;
        }
        NSDictionary *hk60 = (NSDictionary *)hk60Obj;
        id enabledObj = [hk60 objectForKey:@"enabled"];
        if ([enabledObj isKindOfClass:[NSNumber class]] && ![(NSNumber *)enabledObj boolValue]) {
            return false;
        }
        id valObj = [hk60 objectForKey:@"value"];
        id paramsObj = [valObj isKindOfClass:[NSDictionary class]] ? [(NSDictionary *)valObj objectForKey:@"parameters"] : nil;
        if ([paramsObj isKindOfClass:[NSArray class]] && [(NSArray *)paramsObj count] >= 3) {
            NSArray *params = (NSArray *)paramsObj;
            id kcObj = [params objectAtIndex:1];
            id modsObj = [params objectAtIndex:2];
            if ([kcObj isKindOfClass:[NSNumber class]] && [modsObj isKindOfClass:[NSNumber class]]) {
                int kc = [(NSNumber *)kcObj intValue];
                uint64_t mods = (uint64_t)[(NSNumber *)modsObj unsignedLongLongValue];
                // Intentionally exclude kCGEventFlagMaskAlternate (Option) and unsupported flags
                // (e.g. Fn/Globe) so synthetic input switching NEVER fires Option (which can
                // trigger Double-Tap Option shortcuts such as Claude Desktop Quick Entry) and
                // never injects a bare unmodified key like Space.
                const uint64_t supported = kCGEventFlagMaskControl
                    | kCGEventFlagMaskCommand
                    | kCGEventFlagMaskShift;
                if (kc >= 0 && kc < 128 && (mods & supported) != 0 && (mods & ~supported) == 0) {
                    *out_kc = kc;
                    *out_mods = mods;
                    return true;
                }
            }
            return false;
        }
        *out_kc = 49;
        *out_mods = kCGEventFlagMaskControl;
        return true;
    }
}

static bool cm_tis_source_is_ascii(TISInputSourceRef src) {
    if (!src) return false;
    CFBooleanRef b = (CFBooleanRef)TISGetInputSourceProperty(src, kTISPropertyInputSourceIsASCIICapable);
    return b && CFBooleanGetValue(b);
}

static bool cm_tis_source_is_korean(TISInputSourceRef src, NSString *sid) {
    if (sid) {
        if ([sid rangeOfString:@"korean" options:NSCaseInsensitiveSearch].location != NSNotFound
            || [sid rangeOfString:@"hangul" options:NSCaseInsensitiveSearch].location != NSNotFound) {
            return true;
        }
    }
    if (!src) return false;
    CFArrayRef langs = (CFArrayRef)TISGetInputSourceProperty(src, kTISPropertyInputSourceLanguages);
    if (langs) {
        CFIndex n = CFArrayGetCount(langs);
        for (CFIndex i = 0; i < n; i++) {
            id item = (__bridge id)CFArrayGetValueAtIndex(langs, i);
            if ([item isKindOfClass:[NSString class]]) {
                NSString *l = (NSString *)item;
                if ([l isEqualToString:@"ko"] || [l hasPrefix:@"ko-"] || [l hasPrefix:@"ko_"]) {
                    return true;
                }
            }
        }
    }
    return false;
}

static bool cm_tis_source_is_cjkv_mode(TISInputSourceRef src) {
    if (!src) return false;
    CFStringRef t = (CFStringRef)TISGetInputSourceProperty(src, kTISPropertyInputSourceType);
    if (t && CFEqual(t, kTISTypeKeyboardInputMode)) {
        return true;
    }
    return !cm_tis_source_is_ascii(src);
}

static bool cm_tis_source_is_leaf_selectable(TISInputSourceRef src) {
    if (!src) return false;
    CFStringRef t = (CFStringRef)TISGetInputSourceProperty(src, kTISPropertyInputSourceType);
    if (!t) return false;
    return CFEqual(t, kTISTypeKeyboardLayout)
        || CFEqual(t, kTISTypeKeyboardInputMode)
        || CFEqual(t, kTISTypeKeyboardInputMethodWithoutModes);
}

static void cm_mac_select_next_input_source_tis_on_main(void) {
    @autoreleasepool {
        cm_init_tis_observer_on_main();
        TISInputSourceRef cur = TISCopyCurrentKeyboardInputSource();
        CFStringRef cur_id_cf = cur ? (CFStringRef)TISGetInputSourceProperty(cur, kTISPropertyInputSourceID) : NULL;
        NSString *cur_id = cur_id_cf ? [(__bridge NSString *)cur_id_cf copy] : nil;
        bool cur_is_korean = cm_tis_source_is_korean(cur, cur_id);
        bool cur_is_ascii = cm_tis_source_is_ascii(cur) && !cur_is_korean;
        bool cur_is_cjkv = cm_tis_source_is_cjkv_mode(cur);

        NSDictionary *filter = @{
            (__bridge NSString *)kTISPropertyInputSourceCategory: (__bridge NSString *)kTISCategoryKeyboardInputSource,
            (__bridge NSString *)kTISPropertyInputSourceIsSelectCapable: @YES,
            (__bridge NSString *)kTISPropertyInputSourceIsEnabled: @YES,
        };
        CFArrayRef list = TISCreateInputSourceList((__bridge CFDictionaryRef)filter, false);
        if (list) {
            CFIndex raw_count = CFArrayGetCount(list);
            NSMutableArray<NSNumber *> *valid_indices = [NSMutableArray arrayWithCapacity:(NSUInteger)raw_count];
            NSMutableSet<NSString *> *seen_ids = [NSMutableSet setWithCapacity:(NSUInteger)raw_count];
            for (CFIndex i = 0; i < raw_count; i++) {
                TISInputSourceRef item = (TISInputSourceRef)CFArrayGetValueAtIndex(list, i);
                if (!cm_tis_source_is_leaf_selectable(item)) continue;
                CFStringRef iid_cf = (CFStringRef)TISGetInputSourceProperty(item, kTISPropertyInputSourceID);
                if (!iid_cf) continue;
                NSString *iid = (__bridge NSString *)iid_cf;
                if ([seen_ids containsObject:iid]) continue;
                [seen_ids addObject:iid];
                [valid_indices addObject:@(i)];
            }

            NSUInteger count = [valid_indices count];
            if (count >= 2) {
                NSInteger cur_pos = -1;
                NSInteger first_korean_pos = -1;
                NSInteger first_ascii_pos = -1;
                for (NSUInteger pos = 0; pos < count; pos++) {
                    CFIndex raw_i = [[valid_indices objectAtIndex:pos] integerValue];
                    TISInputSourceRef item = (TISInputSourceRef)CFArrayGetValueAtIndex(list, raw_i);
                    CFStringRef iid_cf = (CFStringRef)TISGetInputSourceProperty(item, kTISPropertyInputSourceID);
                    NSString *iid = iid_cf ? (__bridge NSString *)iid_cf : nil;
                    if (cur_id && iid && [cur_id isEqualToString:iid]) {
                        cur_pos = (NSInteger)pos;
                    }
                    bool item_kor = cm_tis_source_is_korean(item, iid);
                    bool item_ascii = cm_tis_source_is_ascii(item) && !item_kor;
                    if (item_kor && first_korean_pos < 0) {
                        first_korean_pos = (NSInteger)pos;
                    }
                    if (item_ascii && first_ascii_pos < 0) {
                        first_ascii_pos = (NSInteger)pos;
                    }
                }

                NSInteger target_pos = -1;
                if (cur_is_ascii && first_korean_pos >= 0 && first_korean_pos != cur_pos) {
                    target_pos = first_korean_pos;
                } else if (!cur_is_ascii && first_ascii_pos >= 0 && first_ascii_pos != cur_pos) {
                    target_pos = first_ascii_pos;
                } else {
                    target_pos = (cur_pos >= 0) ? ((cur_pos + 1) % (NSInteger)count) : 0;
                }

                CFIndex target_raw = [[valid_indices objectAtIndex:(NSUInteger)target_pos] integerValue];
                TISInputSourceRef target_src = (TISInputSourceRef)CFArrayGetValueAtIndex(list, target_raw);
                if (target_src) {
                    bool needs_tsm_nudge = cur_is_cjkv || cm_tis_source_is_cjkv_mode(target_src);
                    TISSelectInputSource(target_src);

                    // macOS CJKV TSM workaround: calling TISSelectInputSource from a background
                    // accessory app updates the menu bar icon, but frontmost apps (Chrome,
                    // Electron/Claude, Terminal) can keep typing in the old input context until
                    // TSM observes a focus cycle. Briefly activate an off-screen 1x1 transparent
                    // panel, re-assert TISSelectInputSource, and restore the user's app 25ms later.
                    if (needs_tsm_nudge && NSApp != nil) {
                        NSRunningApplication *front = [[NSWorkspace sharedWorkspace] frontmostApplication];
                        if (front && front.processIdentifier != getpid()) {
                            g_tsm_restore_app = front;
                        }
                        if (!g_tsm_nudge_panel) {
                            g_tsm_nudge_panel = [[CmTsmNudgePanel alloc]
                                initWithContentRect:NSMakeRect(-10000.0, -10000.0, 1.0, 1.0)
                                          styleMask:NSWindowStyleMaskBorderless
                                            backing:NSBackingStoreBuffered
                                              defer:NO];
                            g_tsm_nudge_panel.opaque = NO;
                            g_tsm_nudge_panel.backgroundColor = [NSColor clearColor];
                            g_tsm_nudge_panel.alphaValue = 0.0;
                            g_tsm_nudge_panel.ignoresMouseEvents = YES;
                            g_tsm_nudge_panel.hasShadow = NO;
                            g_tsm_nudge_panel.level = NSPopUpMenuWindowLevel;
                            g_tsm_nudge_panel.collectionBehavior =
                                NSWindowCollectionBehaviorCanJoinAllSpaces
                                | NSWindowCollectionBehaviorTransient
                                | NSWindowCollectionBehaviorIgnoresCycle
                                | NSWindowCollectionBehaviorFullScreenAuxiliary;
                        }
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
                        [[NSRunningApplication currentApplication]
                            activateWithOptions:NSApplicationActivateIgnoringOtherApps];
#pragma clang diagnostic pop
                        [g_tsm_nudge_panel makeKeyAndOrderFront:nil];
                        TISSelectInputSource(target_src);
                        uint64_t nudge_seq = ++g_tsm_nudge_seq_main;

                        dispatch_after(
                            dispatch_time(DISPATCH_TIME_NOW, (int64_t)(25 * NSEC_PER_MSEC)),
                            dispatch_get_main_queue(),
                            ^{
                                if (g_tsm_nudge_seq_main != nudge_seq) {
                                    return;
                                }
                                [g_tsm_nudge_panel orderOut:nil];
                                NSRunningApplication *restore = g_tsm_restore_app;
                                g_tsm_restore_app = nil;
                                cm_tsm_restore_focus_on_main(restore);
                                g_tis_last_id_main = cm_copy_current_tis_id_on_main();
                            }
                        );
                    } else {
                        g_tis_last_id_main = cm_copy_current_tis_id_on_main();
                    }
                }
            }
            CFRelease(list);
        }
        if (cur) CFRelease(cur);
    }
}

static void cm_mac_toggle_input_source(CmMacInput *inp) {
    uint64_t now_us = cm_monotonic_us();
    if (inp->last_hangul_toggle_us != 0 && (now_us - inp->last_hangul_toggle_us) < 120000ULL) {
        return;
    }
    inp->last_hangul_toggle_us = now_us;

    uint64_t my_gen = atomic_fetch_add_explicit(&g_hangul_toggle_gen, 1, memory_order_acq_rel) + 1;

    uint64_t cooldown_until = atomic_load_explicit(&g_hotkey60_cooldown_until_us, memory_order_acquire);
    bool in_cooldown = (cooldown_until != 0 && now_us < cooldown_until);
    if (cooldown_until != 0 && now_us >= cooldown_until) {
        // Cooldown expired: allow one Stage-1 probe; if it fails again we re-enter cooldown.
        atomic_store_explicit(&g_hotkey60_cooldown_until_us, 0, memory_order_release);
        atomic_store_explicit(&g_hotkey60_fail_streak, 1, memory_order_release);
    }

    int hk_kc = 49;
    uint64_t hk_mods = kCGEventFlagMaskControl;
    if (!in_cooldown && cm_mac_read_input_switch_hotkey(&hk_kc, &hk_mods)) {
        uint64_t base_flags = kCGEventFlagMaskNonCoalesced
            | (uint64_t)(CGEventSourceFlagsState(kCGEventSourceStateHIDSystemState) & kCGEventFlagMaskAlphaShift);
        int mod_kcs[3];
        uint64_t mod_bits[3];
        int mod_count = 0;
        if (hk_mods & kCGEventFlagMaskControl) {
            mod_kcs[mod_count] = 59; // kVK_Control
            mod_bits[mod_count] = kCGEventFlagMaskControl | CM_NX_DEVICELCTLKEYMASK;
            mod_count++;
        }
        if (hk_mods & kCGEventFlagMaskCommand) {
            mod_kcs[mod_count] = 55; // kVK_Command
            mod_bits[mod_count] = kCGEventFlagMaskCommand | CM_NX_DEVICELCMDKEYMASK;
            mod_count++;
        }
        if (hk_mods & kCGEventFlagMaskShift) {
            mod_kcs[mod_count] = 56; // kVK_Shift
            mod_bits[mod_count] = kCGEventFlagMaskShift | CM_NX_DEVICELSHIFTKEYMASK;
            mod_count++;
        }
        if (mod_count > 0) {
            uint64_t seq_before = atomic_load_explicit(&g_tis_change_seq, memory_order_acquire);

            // Stage 1: Send hardware-authentic Symbolic Hotkey 60 sequence synchronously (30ms
            // total) so subsequent typed keys never interleave with the temporary modifier state.
            uint64_t accum_flags = base_flags;
            for (int i = 0; i < mod_count; i++) {
                accum_flags |= mod_bits[i];
                if (!inp->pressed_keys[mod_kcs[i]]) {
                    CGEventRef md = CGEventCreateKeyboardEvent(inp->event_source, (CGKeyCode)mod_kcs[i], true);
                    if (md) {
                        CGEventSetType(md, kCGEventFlagsChanged);
                        CGEventSetFlags(md, (CGEventFlags)accum_flags);
                        CGEventPost(kCGHIDEventTap, md);
                        CFRelease(md);
                    }
                }
            }
            usleep(10000);
            CGEventRef kd = CGEventCreateKeyboardEvent(inp->event_source, (CGKeyCode)hk_kc, true);
            if (kd) {
                CGEventSetFlags(kd, (CGEventFlags)accum_flags);
                CGEventPost(kCGHIDEventTap, kd);
                CFRelease(kd);
            }
            usleep(10000);
            CGEventRef ku = CGEventCreateKeyboardEvent(inp->event_source, (CGKeyCode)hk_kc, false);
            if (ku) {
                CGEventSetFlags(ku, (CGEventFlags)accum_flags);
                CGEventPost(kCGHIDEventTap, ku);
                CFRelease(ku);
            }
            usleep(10000);
            cm_update_mod_flags(inp);
            for (int i = mod_count - 1; i >= 0; i--) {
                accum_flags &= ~mod_bits[i];
                if (!inp->pressed_keys[mod_kcs[i]]) {
                    uint64_t restore = (i == 0) ? inp->mod_flags : (accum_flags | inp->mod_flags);
                    CGEventRef mu = CGEventCreateKeyboardEvent(inp->event_source, (CGKeyCode)mod_kcs[i], false);
                    if (mu) {
                        CGEventSetType(mu, kCGEventFlagsChanged);
                        CGEventSetFlags(mu, (CGEventFlags)restore);
                        CGEventPost(kCGHIDEventTap, mu);
                        CFRelease(mu);
                    }
                }
            }

            // Self-verify 65ms later on the main thread: if WindowServer ignored synthetic
            // Symbolic Hotkey 60 (or an app swallowed Ctrl+Space), immediately fall back to
            // Stage 2 (TISSelectInputSource + CJKV TSM focus-sync) so the keypress still succeeds!
            dispatch_after(
                dispatch_time(DISPATCH_TIME_NOW, (int64_t)(65 * NSEC_PER_MSEC)),
                dispatch_get_main_queue(),
                ^{
                    if (atomic_load_explicit(&g_hangul_toggle_gen, memory_order_acquire) != my_gen) {
                        return;
                    }
                    cm_init_tis_observer_on_main();
                    bool seq_changed = (atomic_load_explicit(&g_tis_change_seq, memory_order_acquire) != seq_before);
                    NSString *cur_id = cm_copy_current_tis_id_on_main();
                    bool id_changed = (g_tis_last_id_main && cur_id && ![g_tis_last_id_main isEqualToString:cur_id]);
                    if (seq_changed || id_changed) {
                        g_tis_last_id_main = cur_id;
                        atomic_store_explicit(&g_hotkey60_fail_streak, 0, memory_order_release);
                        atomic_store_explicit(&g_hotkey60_cooldown_until_us, 0, memory_order_release);
                        return;
                    }
                    int streak = atomic_fetch_add_explicit(&g_hotkey60_fail_streak, 1, memory_order_acq_rel) + 1;
                    if (streak >= 2) {
                        atomic_store_explicit(
                            &g_hotkey60_cooldown_until_us,
                            cm_monotonic_us() + 60000000ULL,
                            memory_order_release
                        );
                    }
                    cm_mac_select_next_input_source_tis_on_main();
                }
            );
            return;
        }
    }

    // Stage 2 directly when Symbolic Hotkey 60 is disabled, uses Option/Fn, or is in cooldown.
    dispatch_async(dispatch_get_main_queue(), ^{
        if (atomic_load_explicit(&g_hangul_toggle_gen, memory_order_acquire) == my_gen) {
            cm_mac_select_next_input_source_tis_on_main();
        }
    });
}

uint8_t cm_mac_input_apply_key(CmMacInput *inp, uint8_t flags, uint16_t scancode, uint16_t vk) {
    if (!inp) return 0;
    if (inp->simulate) return 1;
    if (!CGPreflightPostEventAccess()) {
        inp->uipi_blocked = 1;
        return 0;
    }
    inp->uipi_blocked = 0;

    bool down = (flags & CM_KEY_FLAG_DOWN) != 0;
    bool extended = (flags & CM_KEY_FLAG_EXTENDED) != 0;
    bool unicode = (flags & CM_KEY_FLAG_UNICODE) != 0;

    if (unicode) {
        if (down && scancode != 0) {
            UniChar ch = (UniChar)scancode;
            CGEventRef d = CGEventCreateKeyboardEvent(inp->event_source, 0, true);
            if (d) {
                CGEventKeyboardSetUnicodeString(d, 1, &ch);
                CGEventPost(kCGHIDEventTap, d);
                CFRelease(d);
            }
            CGEventRef u = CGEventCreateKeyboardEvent(inp->event_source, 0, false);
            if (u) {
                CGEventKeyboardSetUnicodeString(u, 1, &ch);
                CGEventPost(kCGHIDEventTap, u);
                CFRelease(u);
            }
        }
        return 1;
    }

    // Korean Hangul toggle (VK_HANGUL = 0x15 or dedicated Hangul scancodes 0x72 / 0xF2)
    if (vk == 0x15 || scancode == 0x72 || scancode == 0xF2) {
        if (down) {
            cm_mac_toggle_input_source(inp);
        }
        return 1;
    }
    // Korean Hanja key (VK_HANJA = 0x19 or dedicated Hanja scancodes 0x71 / 0xF1):
    // consume cleanly so it never falls through as Right Command (0xE01D).
    if (vk == 0x19 || scancode == 0x71 || scancode == 0xF1) {
        return 1;
    }

    int mac_kc = cm_translate_key_to_mac(scancode, vk, extended);
    if (mac_kc < 0 || mac_kc >= 128) {
        return 1;
    }

    bool is_mod = cm_mac_is_modifier_kc(mac_kc);
    inp->pressed_keys[mac_kc] = down ? 1 : 0;
    cm_update_mod_flags(inp);

    CGEventRef ev = CGEventCreateKeyboardEvent(inp->event_source, (CGKeyCode)mac_kc, down);
    if (ev) {
        if (is_mod) {
            CGEventSetType(ev, kCGEventFlagsChanged);
            CGEventSetFlags(ev, (CGEventFlags)inp->mod_flags);
        } else if (mac_kc == 57) {
            // Preserve macOS's newly toggled CapsLock state without re-ORing the stale pre-toggle bit.
            CGEventSetFlags(
                ev,
                CGEventGetFlags(ev) | (CGEventFlags)(inp->mod_flags & ~kCGEventFlagMaskAlphaShift)
            );
        } else {
            CGEventSetFlags(ev, (CGEventFlags)inp->mod_flags);
        }
        CGEventPost(kCGHIDEventTap, ev);
        CFRelease(ev);
        if (is_mod) {
            // Brief settle so WindowServer commits the HID modifier transition before a bundled character key.
            usleep(1000);
        }
    }
    return 1;
}

void cm_mac_input_release_all(CmMacInput *inp) {
    if (!inp) return;
    if (inp->buttons != 0) {
        cm_mac_input_apply_mouse(inp, 0, 0, 0, 0, 0, 0, 0, 0);
    }
    for (int kc = 0; kc < 128; kc++) {
        if (inp->pressed_keys[kc]) {
            inp->pressed_keys[kc] = 0;
            cm_update_mod_flags(inp);
            if (!inp->simulate && CGPreflightPostEventAccess()) {
                CGEventRef ev = CGEventCreateKeyboardEvent(inp->event_source, (CGKeyCode)kc, false);
                if (ev) {
                    if (cm_mac_is_modifier_kc(kc)) {
                        CGEventSetType(ev, kCGEventFlagsChanged);
                    }
                    CGEventSetFlags(ev, (CGEventFlags)inp->mod_flags);
                    CGEventPost(kCGHIDEventTap, ev);
                    CFRelease(ev);
                }
            }
        }
    }
    inp->mod_flags = kCGEventFlagMaskNonCoalesced;
}

void cm_mac_input_destroy(CmMacInput *inp) {
    if (!inp) return;
    // Cancel any pending Stage-1 Hangul verification or active Stage-2 TSM nudge so
    // session teardown / screen-lock never mutates input sources or focus afterwards.
    atomic_fetch_add_explicit(&g_hangul_toggle_gen, 1, memory_order_acq_rel);
    if (!inp->simulate) {
        dispatch_async(dispatch_get_main_queue(), ^{
            cm_tsm_nudge_cancel_on_main();
        });
    }
    cm_mac_input_release_all(inp);
    if (inp->event_source) {
        CFRelease(inp->event_source);
        inp->event_source = NULL;
    }
    free(inp);
}

// -----------------------------------------------------------------------------
// Cursor Shape Mapping (matching Windows CURSOR_IDS 0..12)
// -----------------------------------------------------------------------------

uint8_t cm_mac_cursor_shape(void) {
    @autoreleasepool {
        @try {
            if (!atomic_load_explicit(&g_cursor_refs_ready, memory_order_acquire)) return 0;
            if (!g_ref_ibeam) return 0;
            NSCursor *cur = [NSCursor currentSystemCursor];
            if (!cur) return 0;
            NSImage *img = [cur image];
            if (!img) return 0;
            NSData *cur_tiff = [img TIFFRepresentation];
            if (!cur_tiff) return 0;

            if (g_ref_ibeam && [cur_tiff isEqualToData:g_ref_ibeam]) return 1; // IDC_IBEAM
            if (g_ref_hand  && [cur_tiff isEqualToData:g_ref_hand])  return 2; // IDC_HAND
            if (g_ref_we    && [cur_tiff isEqualToData:g_ref_we])    return 3; // IDC_SIZEWE
            if (g_ref_ns    && [cur_tiff isEqualToData:g_ref_ns])    return 4; // IDC_SIZENS
            if (g_ref_cross && [cur_tiff isEqualToData:g_ref_cross]) return 8; // IDC_CROSS
            if (g_ref_no    && [cur_tiff isEqualToData:g_ref_no])    return 11; // IDC_NO
            return 0; // IDC_ARROW
        } @catch (NSException *ex) {
            (void)ex;
            return 0;
        }
    }
}

// -----------------------------------------------------------------------------
// NSPasteboard Bidirectional Clipboard (UTF-8 Text + CF_DIB Image Conversion)
// -----------------------------------------------------------------------------

int64_t cm_mac_clipboard_change_count(void) {
    @autoreleasepool {
        return (int64_t)[[NSPasteboard generalPasteboard] changeCount];
    }
}

static NSData *cm_bitmap_to_dib(NSBitmapImageRep *rep) {
    if (!rep) return nil;
    NSInteger w = [rep pixelsWide];
    NSInteger h = [rep pixelsHigh];
    if (w <= 0 || h <= 0 || w > 4096 || h > 4096) return nil;
    size_t pixel_bytes = (size_t)w * (size_t)h * 4;
    if (40 + pixel_bytes > CM_CLIP_MAX_BYTES) return nil;

    NSMutableData *dib = [NSMutableData dataWithLength:40 + pixel_bytes];
    uint8_t *dst = (uint8_t *)[dib mutableBytes];
    memset(dst, 0, 40);
    uint32_t hdr_size = 40;
    int32_t bi_w = (int32_t)w;
    int32_t bi_h = (int32_t)h; // positive = bottom-up DIB (Windows standard)
    uint16_t planes = 1;
    uint16_t bpp = 32;
    uint32_t img_size = (uint32_t)pixel_bytes;
    memcpy(dst + 0,  &hdr_size, 4);
    memcpy(dst + 4,  &bi_w, 4);
    memcpy(dst + 8,  &bi_h, 4);
    memcpy(dst + 12, &planes, 2);
    memcpy(dst + 14, &bpp, 2);
    memcpy(dst + 20, &img_size, 4);

    // Draw into RGBA8 premultiplied context then write bottom-up BGRA into DIB
    CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
    uint8_t *rgba = (uint8_t *)calloc(1, pixel_bytes);
    if (!rgba) {
        CGColorSpaceRelease(cs);
        return nil;
    }
    CGContextRef ctx = CGBitmapContextCreate(
        rgba, (size_t)w, (size_t)h, 8, (size_t)w * 4, cs,
        kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big
    );
    CGColorSpaceRelease(cs);
    if (!ctx) {
        free(rgba);
        return nil;
    }
    CGImageRef cg = [rep CGImage];
    CGContextDrawImage(ctx, CGRectMake(0, 0, (CGFloat)w, (CGFloat)h), cg);
    CGContextRelease(ctx);

    uint8_t *dib_px = dst + 40;
    for (NSInteger y = 0; y < h; y++) {
        const uint8_t *src_row = rgba + (size_t)(h - 1 - y) * (size_t)w * 4;
        uint8_t *dst_row = dib_px + (size_t)y * (size_t)w * 4;
        for (NSInteger x = 0; x < w; x++) {
            dst_row[x * 4 + 0] = src_row[x * 4 + 2]; // B
            dst_row[x * 4 + 1] = src_row[x * 4 + 1]; // G
            dst_row[x * 4 + 2] = src_row[x * 4 + 0]; // R
            dst_row[x * 4 + 3] = src_row[x * 4 + 3]; // A
        }
    }
    free(rgba);
    return dib;
}

uint8_t cm_mac_clipboard_read(uint8_t *out_format, uint8_t **out_ptr, size_t *out_len) {
    @autoreleasepool {
        if (!out_format || !out_ptr || !out_len) return 0;
        *out_ptr = NULL;
        *out_len = 0;

        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        NSString *str = [pb stringForType:NSPasteboardTypeString];
        if (str && [str length] > 0) {
            NSData *utf8 = [str dataUsingEncoding:NSUTF8StringEncoding];
            if (utf8 && [utf8 length] > 0 && [utf8 length] <= CM_CLIP_MAX_BYTES) {
                uint8_t *buf = (uint8_t *)malloc([utf8 length]);
                if (!buf) return 0;
                memcpy(buf, [utf8 bytes], [utf8 length]);
                *out_format = CM_CLIP_UTF8_TEXT;
                *out_ptr = buf;
                *out_len = [utf8 length];
                return 1;
            }
        }

        NSData *img_data = [pb dataForType:NSPasteboardTypePNG];
        if (!img_data) img_data = [pb dataForType:NSPasteboardTypeTIFF];
        if (img_data) {
            NSBitmapImageRep *rep = [NSBitmapImageRep imageRepWithData:img_data];
            NSData *dib = cm_bitmap_to_dib(rep);
            if (dib && [dib length] > 0) {
                uint8_t *buf = (uint8_t *)malloc([dib length]);
                if (!buf) return 0;
                memcpy(buf, [dib bytes], [dib length]);
                *out_format = CM_CLIP_DIB_IMAGE;
                *out_ptr = buf;
                *out_len = [dib length];
                return 1;
            }
        }
        return 0;
    }
}

void cm_mac_free(void *ptr) {
    if (ptr) free(ptr);
}

uint8_t cm_mac_clipboard_write(uint8_t format, const uint8_t *data, size_t len) {
    @autoreleasepool {
        if (!data || len == 0 || len > CM_CLIP_MAX_BYTES) return 0;
        NSPasteboard *pb = [NSPasteboard generalPasteboard];

        if (format == CM_CLIP_UTF8_TEXT) {
            NSString *str = [[NSString alloc] initWithBytes:data length:len encoding:NSUTF8StringEncoding];
            if (!str) return 0;
            [pb clearContents];
            return [pb setString:str forType:NSPasteboardTypeString] ? 1 : 0;
        }

        if (format == CM_CLIP_DIB_IMAGE && len >= 40) {
            uint32_t hdr_size = 0;
            int32_t bi_w = 0, bi_h = 0;
            uint16_t bpp = 0;
            uint32_t comp = 0;
            memcpy(&hdr_size, data + 0, 4);
            memcpy(&bi_w, data + 4, 4);
            memcpy(&bi_h, data + 8, 4);
            memcpy(&bpp, data + 14, 2);
            memcpy(&comp, data + 16, 4);

            bool top_down = (bi_h < 0);
            int32_t h = top_down ? -bi_h : bi_h;
            int32_t w = bi_w;
            if (hdr_size < 40 || w <= 0 || h <= 0 || w > 4096 || h > 4096) return 0;
            if ((bpp != 24 && bpp != 32) || (comp != 0 && comp != 3)) return 0;

            size_t pixel_off = hdr_size;
            if (comp == 3 && hdr_size == 40) pixel_off += 12; // BI_BITFIELDS masks
            size_t src_stride = (((size_t)w * (size_t)bpp + 31) / 32) * 4;
            if (pixel_off + src_stride * (size_t)h > len) return 0;

            NSBitmapImageRep *rep = [[NSBitmapImageRep alloc]
                initWithBitmapDataPlanes:NULL
                              pixelsWide:w
                              pixelsHigh:h
                           bitsPerSample:8
                         samplesPerPixel:4
                                hasAlpha:YES
                                isPlanar:NO
                          colorSpaceName:NSCalibratedRGBColorSpace
                             bytesPerRow:(size_t)w * 4
                            bitsPerPixel:32];
            if (!rep) return 0;
            uint8_t *dst = [rep bitmapData];
            const uint8_t *src_base = data + pixel_off;
            for (int32_t y = 0; y < h; y++) {
                int32_t sy = top_down ? y : (h - 1 - y);
                const uint8_t *sr = src_base + (size_t)sy * src_stride;
                uint8_t *dr = dst + (size_t)y * (size_t)w * 4;
                for (int32_t x = 0; x < w; x++) {
                    if (bpp == 32) {
                        dr[x * 4 + 0] = sr[x * 4 + 2]; // R
                        dr[x * 4 + 1] = sr[x * 4 + 1]; // G
                        dr[x * 4 + 2] = sr[x * 4 + 0]; // B
                        dr[x * 4 + 3] = 255;           // opaque alpha (Windows DIB alpha often 0)
                    } else {
                        dr[x * 4 + 0] = sr[x * 3 + 2];
                        dr[x * 4 + 1] = sr[x * 3 + 1];
                        dr[x * 4 + 2] = sr[x * 3 + 0];
                        dr[x * 4 + 3] = 255;
                    }
                }
            }
            NSData *png = [rep representationUsingType:NSBitmapImageFileTypePNG properties:@{}];
            if (!png) return 0;
            [pb clearContents];
            return [pb setData:png forType:NSPasteboardTypePNG] ? 1 : 0;
        }
        return 0;
    }
}
