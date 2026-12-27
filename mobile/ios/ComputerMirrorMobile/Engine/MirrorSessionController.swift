import AVFoundation
import CoreVideo
import Foundation
import Observation
import os
import UIKit

struct TelemetrySnapshot: Equatable {
    var connected = false
    var reconnecting = false
    var uipiBlocked = false
    var codecName = "—"
    var streamWidth = 0
    var streamHeight = 0
    var fps: Double = 0
    var encodeMs: Double = 0
    var decodeMs: Double = 0
    var netMs: Double = 0
    var bitrateMbps: Double = 0
    var lossPercent: Double = 0
    var fecRecovered: UInt64 = 0
    var monitorIdx = 0
    var monitorCount = 1
    var audioBufMs = 0
    var isMacosHost = false
    var encoderName = ""
    var statusLine = L10n.tr("Idle", "대기 중")
}

@Observable
final class MirrorSessionController {
    var activeHost: HostProfile?
    var telemetry = TelemetrySnapshot()
    var lastError: String?
    var replacedByOtherDevice = false
    var controlEnabled = true
    var audioEnabled = true
    var transferBanner: String?

    @ObservationIgnored private var sessionPtr: OpaquePointer?
    @ObservationIgnored private var decoderPtr: OpaquePointer?
    @ObservationIgnored private var decoderCodec: UInt8 = 0
    @ObservationIgnored private var audioPlayerPtr: OpaquePointer?
    @ObservationIgnored private var frameLock = os_unfair_lock_s()
    @ObservationIgnored private var latestPixelBuffer: CVPixelBuffer?
    @ObservationIgnored private var latestFrameSize = CGSize(width: 1920, height: 1080)
    @ObservationIgnored private var decoderLock = os_unfair_lock_s()
    @ObservationIgnored private var pollTimer: Timer?
    @ObservationIgnored private var lastWrittenClipHash: Int = 0
    @ObservationIgnored private var lastBannerExpiry: Date?

    func streamSize() -> CGSize {
        os_unfair_lock_lock(&frameLock)
        let sz = latestFrameSize
        os_unfair_lock_unlock(&frameLock)
        return sz
    }

    func copyLatestPixelBuffer() -> CVPixelBuffer? {
        os_unfair_lock_lock(&frameLock)
        let pb = latestPixelBuffer
        os_unfair_lock_unlock(&frameLock)
        return pb
    }

    func connect(to host: HostProfile) {
        disconnect()
        activeHost = host
        lastError = nil
        replacedByOtherDevice = false
        telemetry = TelemetrySnapshot(statusLine: L10n.tr("Connecting to \(host.ip)...", "\(host.ip) 연결 중..."))

        let psk = KeychainStore.get(KeychainStore.hostPskAccount(for: host.id)) ?? ""
        let selfPtr = Unmanaged.passUnretained(self).toOpaque()

        if audioPlayerPtr == nil {
            audioPlayerPtr = cm_ios_audio_player_create()
            if let ap = audioPlayerPtr {
                cm_ios_audio_player_set_muted(ap, audioEnabled ? 0 : 1)
            }
        }

        let started: OpaquePointer? = host.name.withCString { nameC in
            host.ip.withCString { ipC in
                psk.withCString { pskC in
                    let startWithLan: (UnsafePointer<CChar>?) -> OpaquePointer? = { lanC in
                        var cfg = CmIosConfig(
                            host_name: nameC,
                            host_ip: ipC,
                            lan_ip: lanC,
                            video_port: host.port,
                            codec: host.codec.wireValue,
                            fps: host.fps,
                            bitrate_mbps: host.bitrateMbps,
                            fec_percent: host.fecPercent,
                            req_width: 0,
                            req_height: 0,
                            audio_enabled: self.audioEnabled ? 1 : 0,
                            auth_psk: pskC
                        )
                        let cbs = CmIosCallbacks(
                            ctx: selfPtr,
                            on_video_frame: { ctx, codec, _, width, height, _, _, data, len in
                                guard let ctx, let data, len > 0 else { return }
                                let owner = Unmanaged<MirrorSessionController>.fromOpaque(ctx).takeUnretainedValue()
                                owner.handleVideoFrame(codec: codec, width: width, height: height, data: data, len: len)
                            },
                            on_audio_pcm: { ctx, samples, count in
                                guard let ctx, let samples, count > 0 else { return }
                                let owner = Unmanaged<MirrorSessionController>.fromOpaque(ctx).takeUnretainedValue()
                                if let ap = owner.audioPlayerPtr {
                                    cm_ios_audio_player_push(ap, samples, count)
                                }
                            }
                        )
                        var errBuf = [CChar](repeating: 0, count: 256)
                        let ptr = cm_ios_session_start(&cfg, cbs, &errBuf, errBuf.count)
                        if ptr == nil {
                            let msg = String(cString: errBuf)
                            DispatchQueue.main.async {
                                self.lastError = msg.isEmpty
                                    ? L10n.tr("Unable to start session.", "세션을 시작할 수 없습니다.")
                                    : msg
                            }
                        }
                        return ptr
                    }
                    if let lan = host.lanIp, !lan.trimmingCharacters(in: .whitespaces).isEmpty {
                        return lan.withCString { startWithLan($0) }
                    } else {
                        return startWithLan(nil)
                    }
                }
            }
        }

        guard let started else { return }
        sessionPtr = started
        cm_ios_set_control_enabled(started, controlEnabled ? 1 : 0)
        startTelemetryTimer()
    }

    func disconnect() {
        pollTimer?.invalidate()
        pollTimer = nil

        if let s = sessionPtr {
            sessionPtr = nil
            cm_ios_session_stop(s)
        }
        os_unfair_lock_lock(&decoderLock)
        if let d = decoderPtr {
            cm_ios_decoder_destroy(d)
            decoderPtr = nil
            decoderCodec = 0
        }
        os_unfair_lock_unlock(&decoderLock)

        os_unfair_lock_lock(&frameLock)
        latestPixelBuffer = nil
        os_unfair_lock_unlock(&frameLock)

        if let ap = audioPlayerPtr {
            cm_ios_audio_player_destroy(ap)
            audioPlayerPtr = nil
        }
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
        telemetry.connected = false
        telemetry.fps = 0
    }

    deinit {
        disconnect()
    }

    private func handleVideoFrame(codec: UInt8, width: UInt16, height: UInt16, data: UnsafePointer<UInt8>, len: Int) {
        guard codec == 1 || codec == 2 else { return }
        os_unfair_lock_lock(&decoderLock)
        if decoderPtr == nil || decoderCodec != codec {
            if let old = decoderPtr {
                cm_ios_decoder_destroy(old)
            }
            decoderPtr = cm_ios_decoder_create(codec)
            decoderCodec = codec
        }
        guard let dec = decoderPtr else {
            os_unfair_lock_unlock(&decoderLock)
            return
        }
        var decUs: UInt32 = 0
        var outW: UInt32 = UInt32(width)
        var outH: UInt32 = UInt32(height)
        let pb = cm_ios_decoder_decode_annexb(dec, data, len, &decUs, &outW, &outH)
        os_unfair_lock_unlock(&decoderLock)

        if let pb {
            os_unfair_lock_lock(&frameLock)
            latestPixelBuffer = pb
            if outW > 0 && outH > 0 {
                latestFrameSize = CGSize(width: CGFloat(outW), height: CGFloat(outH))
            }
            os_unfair_lock_unlock(&frameLock)
            if let s = sessionPtr {
                cm_ios_session_report_decode_us(s, decUs)
            }
        }
    }

    private func startTelemetryTimer() {
        pollTimer?.invalidate()
        pollTimer = Timer.scheduledTimer(withTimeInterval: 0.25, repeats: true) { [weak self] _ in
            self?.refreshTelemetry()
        }
    }

    private func refreshTelemetry() {
        guard let s = sessionPtr else { return }
        var raw = CmIosTelemetry()
        cm_ios_session_telemetry(s, &raw)
        let encoder = Self.stringFromCBuffer(&raw.encoder_name)
        let status = Self.stringFromCBuffer(&raw.status_line)
        let cName: String
        switch raw.codec {
        case 1: cName = "H.264"
        case 2: cName = "HEVC"
        case 3: cName = "AV1"
        default: cName = "—"
        }
        telemetry = TelemetrySnapshot(
            connected: raw.connected != 0,
            reconnecting: raw.reconnecting != 0,
            uipiBlocked: raw.uipi_blocked != 0,
            codecName: cName,
            streamWidth: Int(raw.stream_w),
            streamHeight: Int(raw.stream_h),
            fps: Double(raw.rx_fps_x10) / 10.0,
            encodeMs: Double(raw.encode_us) / 1000.0,
            decodeMs: Double(raw.decode_us) / 1000.0,
            netMs: Double(raw.srtt_us) / 2000.0,
            bitrateMbps: Double(raw.bitrate_kbps) / 1000.0,
            lossPercent: Double(raw.loss_permille) / 10.0,
            fecRecovered: raw.fec_recovered_total,
            monitorIdx: Int(raw.monitor_idx),
            monitorCount: max(Int(raw.monitor_count), 1),
            audioBufMs: Int(raw.audio_buf_ms),
            isMacosHost: raw.is_macos_host != 0,
            encoderName: encoder,
            statusLine: raw.connected != 0 ? L10n.tr("Connected", "연결됨") : status
        )

        if raw.connected == 0 && raw.reconnecting == 0 && (status.contains("다른 기기") || status.lowercased().contains("another device")) {
            replacedByOtherDevice = true
            disconnect()
            telemetry.statusLine = status
            return
        }

        var clipBuf = [CChar](repeating: 0, count: 65536)
        let copied = cm_ios_poll_clipboard_text(s, &clipBuf, clipBuf.count)
        if copied > 0 {
            let text = String(cString: clipBuf)
            if !text.isEmpty && text.hashValue != lastWrittenClipHash {
                lastWrittenClipHash = text.hashValue
                UIPasteboard.general.string = text
                showBanner(L10n.tr("Copied remote clipboard.", "원격 클립보드를 복사했습니다."))
            }
        }
        if let exp = lastBannerExpiry, Date() >= exp {
            transferBanner = nil
            lastBannerExpiry = nil
        }
    }

    func showBanner(_ message: String, seconds: TimeInterval = 4.0) {
        transferBanner = message
        lastBannerExpiry = Date().addingTimeInterval(seconds)
    }

    private static func stringFromCBuffer<T>(_ tuple: inout T) -> String {
        withUnsafePointer(to: &tuple) { ptr in
            ptr.withMemoryRebound(to: CChar.self, capacity: MemoryLayout<T>.size) { cPtr in
                String(cString: cPtr)
            }
        }
    }

    // MARK: - Controls

    func sendMouse(normX: CGFloat, normY: CGFloat, buttons: UInt8, wheelV: Int16 = 0, wheelH: Int16 = 0) {
        guard let s = sessionPtr else { return }
        cm_ios_send_mouse(
            s,
            CoordinateMapper.toUInt16(normX),
            CoordinateMapper.toUInt16(normY),
            buttons,
            wheelV,
            wheelH
        )
    }

    func sendClick(normX: CGFloat, normY: CGFloat, button: UInt8 = 1, count: Int = 1) {
        guard sessionPtr != nil else { return }
        for idx in 0..<max(count, 1) {
            sendMouse(normX: normX, normY: normY, buttons: button)
            usleep(25_000)
            sendMouse(normX: normX, normY: normY, buttons: 0)
            if idx + 1 < count {
                usleep(60_000)
            }
        }
    }

    func sendRawKey(flags: UInt8, scancode: UInt16, vk: UInt16) {
        guard let s = sessionPtr else { return }
        cm_ios_send_key(s, flags, scancode, vk)
    }

    func sendUnicodeText(_ text: String) {
        guard let s = sessionPtr, !text.isEmpty else { return }
        text.withCString { cm_ios_send_unicode_text(s, $0) }
    }

    @discardableResult
    func sendKeyChord(_ chord: String) -> Bool {
        guard let s = sessionPtr else { return false }
        return chord.withCString { cm_ios_send_key_chord(s, $0) == 1 }
    }

    func releaseAll() {
        guard let s = sessionPtr else { return }
        cm_ios_release_all(s)
    }

    func requestIdr() {
        guard let s = sessionPtr else { return }
        cm_ios_request_idr(s)
    }

    func switchMonitor() {
        guard let s = sessionPtr else { return }
        cm_ios_switch_monitor(s)
    }

    func toggleControl() {
        controlEnabled.toggle()
        if let s = sessionPtr {
            cm_ios_set_control_enabled(s, controlEnabled ? 1 : 0)
        }
    }

    func toggleAudio() {
        audioEnabled.toggle()
        if let s = sessionPtr {
            cm_ios_set_audio_enabled(s, audioEnabled ? 1 : 0)
        }
        if let ap = audioPlayerPtr {
            cm_ios_audio_player_set_muted(ap, audioEnabled ? 0 : 1)
        }
    }

    func sendLocalClipboard() {
        guard let s = sessionPtr, let text = UIPasteboard.general.string, !text.isEmpty else {
            showBanner(L10n.tr("No clipboard text to send.", "보낼 클립보드 텍스트가 없습니다."))
            return
        }
        text.withCString { cm_ios_send_clipboard_text(s, $0) }
        showBanner(L10n.tr("Sent iPhone clipboard to remote PC.", "iPhone 클립보드를 원격 PC로 전송했습니다."))
    }

    func uploadFile(url: URL) {
        guard let s = sessionPtr else {
            showBanner(L10n.tr("Please connect to a host first.", "먼저 호스트에 연결해 주세요."))
            return
        }
        showBanner(L10n.tr("Uploading file: \(url.lastPathComponent)", "파일 전송 중: \(url.lastPathComponent)"), seconds: 15)
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            let scoped = url.startAccessingSecurityScopedResource()
            defer {
                if scoped { url.stopAccessingSecurityScopedResource() }
            }
            let tempURL = FileManager.default.temporaryDirectory.appendingPathComponent(url.lastPathComponent)
            let targetPath: String
            do {
                if FileManager.default.fileExists(atPath: tempURL.path) {
                    try FileManager.default.removeItem(at: tempURL)
                }
                try FileManager.default.copyItem(at: url, to: tempURL)
                targetPath = tempURL.path
            } catch {
                targetPath = url.path
            }
            defer { try? FileManager.default.removeItem(at: tempURL) }

            var msgBuf = [CChar](repeating: 0, count: 512)
            let ok = targetPath.withCString { pC in
                cm_ios_upload_file(s, pC, &msgBuf, msgBuf.count)
            }
            let msg = String(cString: msgBuf)
            DispatchQueue.main.async {
                let fallback = ok == 1
                    ? L10n.tr("Transfer complete", "전송 완료")
                    : L10n.tr("Transfer failed", "전송 실패")
                self?.showBanner(msg.isEmpty ? fallback : msg, seconds: 6)
            }
        }
    }

    func captureJpegSnapshot(maxWidth: Int32 = 1280, quality: Float = 0.72) -> Data? {
        guard let pb = copyLatestPixelBuffer() else { return nil }
        var outPtr: UnsafeMutablePointer<UInt8>?
        var outLen: Int = 0
        let ok = cm_ios_pixel_buffer_to_jpeg(pb, maxWidth, quality, &outPtr, &outLen)
        guard ok == 1, let ptr = outPtr, outLen > 0 else { return nil }
        defer { cm_ios_free(ptr) }
        return Data(bytes: ptr, count: outLen)
    }

    static func probeRtt(ip: String, port: UInt16, timeoutMs: UInt32 = 350) -> Int? {
        let ms = ip.withCString { cm_ios_probe_rtt($0, port, timeoutMs) }
        return ms >= 0 ? Int(ms) : nil
    }

    static func validateSessionStart(ip: String, port: UInt16 = 48760) -> String? {
        var errBuf = [CChar](repeating: 0, count: 128)
        let ptr = ip.withCString { ipC in
            "".withCString { emptyC in
                var cfg = CmIosConfig(
                    host_name: emptyC,
                    host_ip: ipC,
                    lan_ip: nil,
                    video_port: port,
                    codec: 0,
                    fps: 60,
                    bitrate_mbps: 15,
                    fec_percent: 15,
                    req_width: 0,
                    req_height: 0,
                    audio_enabled: 0,
                    auth_psk: emptyC
                )
                let cbs = CmIosCallbacks(ctx: nil, on_video_frame: nil, on_audio_pcm: nil)
                return cm_ios_session_start(&cfg, cbs, &errBuf, errBuf.count)
            }
        }
        if let ptr {
            cm_ios_session_stop(ptr)
            return nil
        }
        return String(cString: errBuf)
    }
}
