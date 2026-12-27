import Foundation
import Observation

enum AppLanguage: String, Codable, CaseIterable, Identifiable {
    case auto
    case en
    case ko

    var id: String { rawValue }

    var displayLabel: String {
        switch self {
        case .auto: return L10n.tr("Auto (System)", "자동 (시스템 언어)")
        case .en: return "English"
        case .ko: return "한국어 (Korean)"
        }
    }
}

enum ResolvedLanguage: String, Equatable {
    case en
    case ko

    var speechLocaleId: String {
        self == .ko ? "ko-KR" : "en-US"
    }
}

@Observable
final class L10n {
    static let shared = L10n()

    private(set) var setting: AppLanguage = .auto
    private(set) var resolved: ResolvedLanguage = L10n.detectSystemLanguage()

    private init() {}

    static func detectSystemLanguage(preferredLanguages: [String] = Locale.preferredLanguages) -> ResolvedLanguage {
        if let first = preferredLanguages.first?.lowercased(), first.hasPrefix("ko") {
            return .ko
        }
        return .en
    }

    static func resolve(_ setting: AppLanguage, preferredLanguages: [String] = Locale.preferredLanguages) -> ResolvedLanguage {
        switch setting {
        case .en: return .en
        case .ko: return .ko
        case .auto: return detectSystemLanguage(preferredLanguages: preferredLanguages)
        }
    }

    var isKorean: Bool { resolved == .ko }
    var speechLocaleId: String { resolved.speechLocaleId }

    func sync(setting: AppLanguage, preferredLanguages: [String] = Locale.preferredLanguages) {
        self.setting = setting
        let next = Self.resolve(setting, preferredLanguages: preferredLanguages)
        self.resolved = next
        next.rawValue.withCString { cm_ios_set_lang($0) }
    }

    static var isKorean: Bool { shared.isKorean }
    static var speechLocaleId: String { shared.speechLocaleId }

    static func tr(_ en: String, _ ko: String) -> String {
        shared.isKorean ? ko : en
    }
}
