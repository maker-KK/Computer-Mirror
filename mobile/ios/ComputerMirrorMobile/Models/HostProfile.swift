import CoreGraphics
import Foundation
import Observation

enum HostOS: String, Codable, CaseIterable, Identifiable {
    case windows
    case linux
    case macos

    var id: String { rawValue }

    var label: String {
        switch self {
        case .windows: return "Windows"
        case .linux: return "Ubuntu Linux"
        case .macos: return "macOS"
        }
    }

    var systemImage: String {
        switch self {
        case .windows: return "desktopcomputer"
        case .linux: return "server.rack"
        case .macos: return "laptopcomputer"
        }
    }
}

enum CodecOption: String, Codable, CaseIterable, Identifiable {
    case auto
    case hevc
    case h264

    var id: String { rawValue }

    var label: String {
        switch self {
        case .auto: return L10n.tr("Auto (HEVC Preferred)", "자동 (HEVC 우선)")
        case .hevc: return "HEVC"
        case .h264: return "H.264"
        }
    }

    var wireValue: UInt8 {
        switch self {
        case .auto: return 0
        case .h264: return 1
        case .hevc: return 2
        }
    }
}

struct HostProfile: Codable, Identifiable, Hashable {
    var id: String
    var name: String
    var os: HostOS
    var ip: String
    var lanIp: String?
    var port: UInt16
    var codec: CodecOption
    var fps: UInt16
    var bitrateMbps: UInt16
    var fecPercent: UInt8

    static let defaults: [HostProfile] = [
        HostProfile(
            id: "windows-host",
            name: "Windows Desktop",
            os: .windows,
            ip: "100.64.0.10",
            lanIp: nil,
            port: 48760,
            codec: .auto,
            fps: 60,
            bitrateMbps: 15,
            fecPercent: 15
        ),
        HostProfile(
            id: "ubuntu-host",
            name: "Ubuntu Linux Host",
            os: .linux,
            ip: "100.64.0.20",
            lanIp: nil,
            port: 48760,
            codec: .auto,
            fps: 60,
            bitrateMbps: 15,
            fecPercent: 15
        ),
        HostProfile(
            id: "macos-host",
            name: "macOS Host",
            os: .macos,
            ip: "100.64.0.30",
            lanIp: nil,
            port: 48760,
            codec: .auto,
            fps: 60,
            bitrateMbps: 15,
            fecPercent: 15
        ),
    ]
}

@Observable
final class AppSettings {
    private static let hostsKey = "cm_mobile_hosts_v1"
    private static let aiEndpointKey = "cm_mobile_ai_endpoint_v1"
    private static let aiModelKey = "cm_mobile_ai_model_v1"
    private static let gatewayUrlKey = "cm_mobile_gateway_url_v1"
    private static let faceIdKey = "cm_mobile_faceid_v1"
    private static let awakeKey = "cm_mobile_keep_awake_v1"
    private static let trackpadKey = "cm_mobile_trackpad_v1"
    private static let hapticsKey = "cm_mobile_haptics_v1"
    private static let voiceRepliesKey = "cm_mobile_voice_replies_v1"
    private static let continuousVoiceKey = "cm_mobile_continuous_voice_v1"
    private static let languageKey = "cm_mobile_language_v1"

    var hosts: [HostProfile] {
        didSet { saveHosts() }
    }

    var aiDirectEndpoint: String {
        didSet { UserDefaults.standard.set(aiDirectEndpoint, forKey: Self.aiEndpointKey) }
    }

    var aiModel: String {
        didSet { UserDefaults.standard.set(aiModel, forKey: Self.aiModelKey) }
    }

    var gatewayUrl: String {
        didSet { UserDefaults.standard.set(gatewayUrl, forKey: Self.gatewayUrlKey) }
    }

    var faceIdEnabled: Bool {
        didSet { UserDefaults.standard.set(faceIdEnabled, forKey: Self.faceIdKey) }
    }

    var keepScreenAwake: Bool {
        didSet { UserDefaults.standard.set(keepScreenAwake, forKey: Self.awakeKey) }
    }

    var defaultTrackpadMode: Bool {
        didSet { UserDefaults.standard.set(defaultTrackpadMode, forKey: Self.trackpadKey) }
    }

    var hapticsEnabled: Bool {
        didSet { UserDefaults.standard.set(hapticsEnabled, forKey: Self.hapticsKey) }
    }

    var voiceRepliesEnabled: Bool {
        didSet { UserDefaults.standard.set(voiceRepliesEnabled, forKey: Self.voiceRepliesKey) }
    }

    var continuousVoiceMode: Bool {
        didSet { UserDefaults.standard.set(continuousVoiceMode, forKey: Self.continuousVoiceKey) }
    }

    var language: AppLanguage {
        didSet {
            UserDefaults.standard.set(language.rawValue, forKey: Self.languageKey)
            L10n.shared.sync(setting: language)
        }
    }

    init() {
        let defaults = UserDefaults.standard
        if let raw = defaults.data(forKey: Self.hostsKey),
           let decoded = try? JSONDecoder().decode([HostProfile].self, from: raw),
           !decoded.isEmpty {
            self.hosts = decoded
        } else {
            self.hosts = HostProfile.defaults
        }
        self.aiDirectEndpoint = defaults.string(forKey: Self.aiEndpointKey)
            ?? "http://127.0.0.1:8080/v1/chat/completions"
        self.aiModel = defaults.string(forKey: Self.aiModelKey) ?? "local-vision"
        self.gatewayUrl = defaults.string(forKey: Self.gatewayUrlKey) ?? ""
        self.faceIdEnabled = defaults.bool(forKey: Self.faceIdKey)
        self.keepScreenAwake = defaults.object(forKey: Self.awakeKey) as? Bool ?? true
        self.defaultTrackpadMode = defaults.object(forKey: Self.trackpadKey) as? Bool ?? true
        self.hapticsEnabled = defaults.object(forKey: Self.hapticsKey) as? Bool ?? true
        self.voiceRepliesEnabled = defaults.object(forKey: Self.voiceRepliesKey) as? Bool ?? true
        self.continuousVoiceMode = defaults.object(forKey: Self.continuousVoiceKey) as? Bool ?? true
        let savedLang = defaults.string(forKey: Self.languageKey).flatMap(AppLanguage.init(rawValue:)) ?? .auto
        self.language = savedLang
        L10n.shared.sync(setting: savedLang)
    }

    private func saveHosts() {
        if let data = try? JSONEncoder().encode(hosts) {
            UserDefaults.standard.set(data, forKey: Self.hostsKey)
        }
    }

    func upsertHost(_ profile: HostProfile) {
        if let idx = hosts.firstIndex(where: { $0.id == profile.id }) {
            hosts[idx] = profile
        } else {
            hosts.append(profile)
        }
    }

    func deleteHosts(at offsets: IndexSet) {
        hosts.remove(atOffsets: offsets)
    }

    func resetHostsToDefault() {
        hosts = HostProfile.defaults
    }
}

/// Letterbox-safe coordinate mapping between a view frame and a remote stream rectangle.
enum CoordinateMapper {
    static func aspectFitRect(streamSize: CGSize, viewSize: CGSize) -> CGRect {
        guard streamSize.width > 0, streamSize.height > 0,
              viewSize.width > 0, viewSize.height > 0 else {
            return CGRect(origin: .zero, size: viewSize)
        }
        let scale = min(viewSize.width / streamSize.width, viewSize.height / streamSize.height)
        let w = streamSize.width * scale
        let h = streamSize.height * scale
        let x = (viewSize.width - w) * 0.5
        let y = (viewSize.height - h) * 0.5
        return CGRect(x: x, y: y, width: w, height: h)
    }

    static func normalizedPoint(
        in viewPoint: CGPoint,
        streamSize: CGSize,
        viewSize: CGSize,
        zoom: CGFloat = 1.0,
        pan: CGPoint = .zero
    ) -> CGPoint {
        let fit = aspectFitRect(streamSize: streamSize, viewSize: viewSize)
        let center = CGPoint(x: viewSize.width * 0.5, y: viewSize.height * 0.5)
        let unpanned = CGPoint(
            x: (viewPoint.x - center.x - pan.x) / max(zoom, 1.0) + center.x,
            y: (viewPoint.y - center.y - pan.y) / max(zoom, 1.0) + center.y
        )
        let nx = (unpanned.x - fit.minX) / max(fit.width, 1.0)
        let ny = (unpanned.y - fit.minY) / max(fit.height, 1.0)
        return CGPoint(
            x: min(max(nx, 0.0), 1.0),
            y: min(max(ny, 0.0), 1.0)
        )
    }

    static func viewPoint(
        fromNormalized norm: CGPoint,
        streamSize: CGSize,
        viewSize: CGSize,
        zoom: CGFloat = 1.0,
        pan: CGPoint = .zero
    ) -> CGPoint {
        let fit = aspectFitRect(streamSize: streamSize, viewSize: viewSize)
        let center = CGPoint(x: viewSize.width * 0.5, y: viewSize.height * 0.5)
        let baseX = fit.minX + min(max(norm.x, 0.0), 1.0) * fit.width
        let baseY = fit.minY + min(max(norm.y, 0.0), 1.0) * fit.height
        return CGPoint(
            x: (baseX - center.x) * max(zoom, 1.0) + center.x + pan.x,
            y: (baseY - center.y) * max(zoom, 1.0) + center.y + pan.y
        )
    }

    static func toUInt16(_ value: CGFloat) -> UInt16 {
        let clamped = min(max(Double(value), 0.0), 1.0)
        return UInt16((clamped * 65535.0).rounded())
    }
}
