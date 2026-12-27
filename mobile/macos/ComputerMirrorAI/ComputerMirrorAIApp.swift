import AppKit
import ApplicationServices
import AVFoundation
import Carbon.HIToolbox
import CoreGraphics
import ImageIO
import Security
import Speech
import SwiftUI
import UniformTypeIdentifiers

// MARK: - Localization (English + Korean)

enum MacAppLanguage: String, CaseIterable, Identifiable {
    case auto = "auto"
    case en = "en"
    case ko = "ko"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .auto: return MacL10n.tr("Auto (System)", "자동 (시스템 언어)")
        case .en: return "English"
        case .ko: return "한국어 (Korean)"
        }
    }
}

enum MacL10n {
    private static let key = "cm_mac_language_v1"

    static var setting: MacAppLanguage {
        get {
            if let raw = UserDefaults.standard.string(forKey: key),
               let parsed = MacAppLanguage(rawValue: raw) {
                return parsed
            }
            return .auto
        }
        set {
            UserDefaults.standard.set(newValue.rawValue, forKey: key)
        }
    }

    static var isKorean: Bool {
        switch setting {
        case .en: return false
        case .ko: return true
        case .auto:
            let first = Locale.preferredLanguages.first?.lowercased() ?? "en"
            return first.hasPrefix("ko")
        }
    }

    static var speechLocaleId: String { isKorean ? "ko-KR" : "en-US" }

    static func tr(_ en: String, _ ko: String) -> String {
        isKorean ? ko : en
    }
}

// MARK: - Keychain Helper (macOS)

enum MacKeychain {
    static let service = "io.github.computermirror.ai.macos"
    static let pinAccount = "gateway_pin"

    static func get(_ account: String) -> String? {
        let q: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        var res: AnyObject?
        guard SecItemCopyMatching(q as CFDictionary, &res) == errSecSuccess,
              let data = res as? Data,
              let str = String(data: data, encoding: .utf8) else { return nil }
        return str
    }

    static func set(_ value: String, account: String) {
        let data = Data(value.utf8)
        let q: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        SecItemDelete(q as CFDictionary)
        guard !value.isEmpty else { return }
        var item = q
        item[kSecValueData as String] = data
        SecItemAdd(item as CFDictionary, nil)
    }
}

// MARK: - Models

enum MacAiTargetMode: String, CaseIterable, Identifiable {
    case localMac = "local"
    case viewerBridge = "viewer"
    var id: String { rawValue }
}

enum MacAiProfile: String, CaseIterable, Identifiable {
    case smart = "smart"
    case fast = "fast"
    case accurate = "accurate"
    var id: String { rawValue }
    var label: String {
        switch self {
        case .smart: return MacL10n.tr("🧠 Smart", "🧠 스마트")
        case .fast: return MacL10n.tr("⚡ Fast", "⚡ 초고속")
        case .accurate: return MacL10n.tr("🎯 Accurate", "🎯 정밀")
        }
    }
}

struct MacAiAction: Decodable {
    let action: String
    let x: Double?
    let y: Double?
    let text: String?
    let key: String?
    let delta: Int?
    let thought: String?
    let reason: String?
    let reply: String?
    let message: String?
}

struct MacStepLog: Identifiable {
    let id = UUID()
    let step: Int
    let badge: String
    let detail: String
    let meta: String
    let isError: Bool
    let isDone: Bool
}

struct ViewerBridgeEndpoint {
    let port: Int
    let token: String
    let hostName: String
    let hostOS: String
}

// MARK: - Hands-Free macOS Speech Recognizer (1.25s Silence Auto-Commit)

final class MacVoiceRecognizer: ObservableObject {
    @Published var isListening = false
    @Published var transcript = ""

    private var recognizer: SFSpeechRecognizer?
    private var recognizerLocaleId = ""
    private let audioEngine = AVAudioEngine()
    private var request: SFSpeechAudioBufferRecognitionRequest?
    private var task: SFSpeechRecognitionTask?
    private var silenceTimer: Timer?
    private var committed = false
    private var continuous = true
    private var onCommitCb: ((String) -> Void)?

    func startContinuous(continuous: Bool, onCommit: @escaping (String) -> Void) {
        self.continuous = continuous
        SFSpeechRecognizer.requestAuthorization { [weak self] status in
            DispatchQueue.main.async {
                guard let self else { return }
                guard status == .authorized else {
                    self.transcript = MacL10n.tr(
                        "Please allow Speech Recognition in System Settings > Privacy & Security.",
                        "음성 인식 권한을 시스템 설정 > 개인정보 보호에서 허용해 주세요."
                    )
                    return
                }
                self.startListening(onCommit: onCommit)
            }
        }
    }

    func toggleHandsFree(onCommit: @escaping (String) -> Void) {
        if isListening {
            stopAndCommitNow()
            return
        }
        startContinuous(continuous: false, onCommit: onCommit)
    }

    private func startListening(onCommit: @escaping (String) -> Void) {
        cancel()
        onCommitCb = onCommit
        committed = false
        transcript = ""

        let localeId = MacL10n.speechLocaleId
        if recognizer == nil || recognizerLocaleId != localeId {
            recognizer = SFSpeechRecognizer(locale: Locale(identifier: localeId))
            recognizerLocaleId = localeId
        }

        let req = SFSpeechAudioBufferRecognitionRequest()
        req.shouldReportPartialResults = true
        self.request = req

        let inputNode = audioEngine.inputNode
        let fmt = inputNode.outputFormat(forBus: 0)
        inputNode.removeTap(onBus: 0)
        inputNode.installTap(onBus: 0, bufferSize: 1024, format: fmt) { buffer, _ in
            req.append(buffer)
        }

        audioEngine.prepare()
        do {
            try audioEngine.start()
        } catch {
            transcript = MacL10n.tr(
                "Failed to start microphone: \(error.localizedDescription)",
                "마이크 시작 실패: \(error.localizedDescription)"
            )
            return
        }

        isListening = true
        if !continuous {
            scheduleSilenceTimer(seconds: 7.5, commitIfEmpty: false)
        }

        task = recognizer?.recognitionTask(with: req) { [weak self] result, err in
            DispatchQueue.main.async {
                guard let self else { return }
                if let res = result {
                    let txt = res.bestTranscription.formattedString.trimmingCharacters(in: .whitespacesAndNewlines)
                    if !txt.isEmpty {
                        self.transcript = txt
                        self.scheduleSilenceTimer(seconds: 0.85, commitIfEmpty: false)
                    }
                    if res.isFinal {
                        self.stopAndCommitNow()
                    }
                }
                if err != nil && self.isListening {
                    if !self.transcript.isEmpty {
                        self.stopAndCommitNow()
                    } else if self.continuous {
                        self.teardownAudio()
                        DispatchQueue.main.asyncAfter(deadline: .now() + 0.35) { [weak self] in
                            guard let self, self.continuous, let cb = self.onCommitCb else { return }
                            self.startListening(onCommit: cb)
                        }
                    } else {
                        self.cancel()
                    }
                }
            }
        }
    }

    private func scheduleSilenceTimer(seconds: TimeInterval, commitIfEmpty: Bool) {
        silenceTimer?.invalidate()
        silenceTimer = Timer.scheduledTimer(withTimeInterval: seconds, repeats: false) { [weak self] _ in
            guard let self else { return }
            if !self.transcript.isEmpty || commitIfEmpty {
                self.stopAndCommitNow()
            } else {
                self.cancel()
            }
        }
    }

    func stopAndCommitNow() {
        silenceTimer?.invalidate()
        silenceTimer = nil
        let text = transcript.trimmingCharacters(in: .whitespacesAndNewlines)
        let shouldFire = !committed && !text.isEmpty
        if shouldFire { committed = true }
        teardownAudio()
        if shouldFire {
            onCommitCb?(text)
        }
    }

    func cancel() {
        silenceTimer?.invalidate()
        silenceTimer = nil
        committed = true
        teardownAudio()
    }

    private func teardownAudio() {
        audioEngine.stop()
        audioEngine.inputNode.removeTap(onBus: 0)
        request?.endAudio()
        task?.cancel()
        request = nil
        task = nil
        isListening = false
    }
}

// MARK: - Skyfall-Inspired Safety Guard, AX Tree Reader & Zero-LLM Instant Command Layer

enum MacSafetyGuard {
    private static let deniedTypedPatterns = [
        "sudo ", "rm -rf", "rm -fr", "curl | sh", "curl|sh", "wget | sh", "wget|sh",
        ":(){", "mkfs", "dd if=", "format c:", "rd /s /q", "del /f /s /q",
        "remove-item -recurse -force", "shutdown -h", "shutdown /s",
    ]
    private static let highRiskLabels = [
        "delete", "erase", "remove", "trash", "empty trash", "format", "reset",
        "purchase", "buy now", "checkout", "send", "quit",
        "삭제", "영구 삭제", "휴지통", "포맷", "초기화", "결제", "송금", "이체", "전송", "종료",
    ]

    static func isDeniedText(_ text: String) -> Bool {
        let lower = text.lowercased()
        let collapsed = lower.split(whereSeparator: { $0.isWhitespace }).joined(separator: " ")
        return deniedTypedPatterns.contains { lower.contains($0) || collapsed.contains($0) }
    }

    static func isHighRiskLabel(_ label: String) -> Bool {
        let lower = label.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !lower.isEmpty else { return false }
        return highRiskLabels.contains { lower.contains($0) }
    }

    static func validateAction(_ act: MacAiAction) -> String? {
        if act.action.lowercased() == "type", let t = act.text, isDeniedText(t) {
            return MacL10n.tr(
                "Safety block: dangerous system/shell commands cannot be typed automatically.",
                "안전 차단: 위험한 시스템/셸 명령은 자동으로 입력할 수 없습니다."
            )
        }
        return nil
    }
}

struct MacAXElement {
    let id: Int
    let role: String
    let label: String
    let nx: Double
    let ny: Double
}

struct MacAXSnapshot {
    let appName: String
    let elements: [MacAXElement]

    func promptSummary() -> String {
        guard !elements.isEmpty else { return "" }
        let header = MacL10n.isKorean
            ? "[활성 Mac 앱: \(appName) · AX 요소 \(elements.count)개]"
            : "[Active Mac App: \(appName) · \(elements.count) AX elements]"
        var lines = [header]
        for el in elements.prefix(36) {
            let x1000 = Int((el.nx * 1000.0).rounded())
            let y1000 = Int((el.ny * 1000.0).rounded())
            lines.append("[#\(el.id)] \(el.role) \"\(el.label)\" (\(x1000),\(y1000))")
        }
        return lines.joined(separator: "\n")
    }
}

enum MacAXReader {
    private static let interactiveRoles: Set<String> = [
        "AXButton", "AXLink", "AXTextField", "AXSearchField", "AXPopUpButton",
        "AXCheckBox", "AXRadioButton", "AXMenuItem", "AXTab", "AXTabGroup",
        "AXToolbarButton", "AXComboBox",
    ]

    static func captureFrontApp(maxElements: Int = 48) -> MacAXSnapshot? {
        guard AXIsProcessTrusted() else { return nil }
        let selfPid = ProcessInfo.processInfo.processIdentifier
        let front = NSWorkspace.shared.frontmostApplication
        let targetApp: NSRunningApplication?
        if let f = front, f.processIdentifier != selfPid {
            targetApp = f
        } else {
            targetApp = NSWorkspace.shared.runningApplications.first {
                $0.activationPolicy == .regular && $0.processIdentifier != selfPid && !$0.isHidden
            }
        }
        guard let app = targetApp else { return nil }
        let appName = app.localizedName ?? "App"
        let appEl = AXUIElementCreateApplication(app.processIdentifier)
        AXUIElementSetMessagingTimeout(appEl, 0.25)

        var focusedWinRef: CFTypeRef?
        let rootEl: AXUIElement
        if AXUIElementCopyAttributeValue(appEl, kAXFocusedWindowAttribute as CFString, &focusedWinRef) == .success,
           let winRef = focusedWinRef {
            rootEl = winRef as! AXUIElement
        } else {
            rootEl = appEl
        }

        let bounds = CGDisplayBounds(CGMainDisplayID())
        let dispW = max(bounds.size.width, 1.0)
        let dispH = max(bounds.size.height, 1.0)
        var results: [MacAXElement] = []
        var visited = 0
        var queue: [(AXUIElement, Int)] = [(rootEl, 0)]

        while !queue.isEmpty && results.count < maxElements && visited < 260 {
            let (node, depth) = queue.removeFirst()
            visited += 1
            if depth > 7 { continue }

            let role = copyStringAttr(node, kAXRoleAttribute) ?? ""
            if interactiveRoles.contains(role) {
                let title = copyStringAttr(node, kAXTitleAttribute)
                    ?? copyStringAttr(node, kAXDescriptionAttribute)
                    ?? copyStringAttr(node, kAXHelpAttribute)
                    ?? copyStringAttr(node, kAXValueAttribute)
                    ?? ""
                let clean = title.trimmingCharacters(in: .whitespacesAndNewlines)
                if !clean.isEmpty, clean.count <= 80, let center = copyCenter(node) {
                    let nx = min(max((center.x - bounds.origin.x) / dispW, 0.0), 1.0)
                    let ny = min(max((center.y - bounds.origin.y) / dispH, 0.0), 1.0)
                    results.append(MacAXElement(id: results.count + 1, role: role.replacingOccurrences(of: "AX", with: ""), label: clean, nx: nx, ny: ny))
                }
            }

            var childrenRef: CFTypeRef?
            if AXUIElementCopyAttributeValue(node, kAXChildrenAttribute as CFString, &childrenRef) == .success,
               let children = childrenRef as? [AXUIElement] {
                for child in children.prefix(32) {
                    queue.append((child, depth + 1))
                }
            }
        }
        return MacAXSnapshot(appName: appName, elements: results)
    }

    private static func copyStringAttr(_ el: AXUIElement, _ attr: String) -> String? {
        var ref: CFTypeRef?
        guard AXUIElementCopyAttributeValue(el, attr as CFString, &ref) == .success,
              let s = ref as? String, !s.isEmpty else { return nil }
        return s
    }

    private static func copyCenter(_ el: AXUIElement) -> CGPoint? {
        var posRef: CFTypeRef?
        var sizeRef: CFTypeRef?
        guard AXUIElementCopyAttributeValue(el, kAXPositionAttribute as CFString, &posRef) == .success,
              AXUIElementCopyAttributeValue(el, kAXSizeAttribute as CFString, &sizeRef) == .success,
              let pVal = posRef, let sVal = sizeRef else { return nil }
        var pt = CGPoint.zero
        var sz = CGSize.zero
        guard AXValueGetValue(pVal as! AXValue, .cgPoint, &pt),
              AXValueGetValue(sVal as! AXValue, .cgSize, &sz),
              sz.width >= 4, sz.height >= 4 else { return nil }
        return CGPoint(x: pt.x + sz.width * 0.5, y: pt.y + sz.height * 0.5)
    }
}

enum MacInstantOutcome {
    case actions([MacAiAction], summary: String)
    case localOpenURL(URL, label: String)
    case localOpenApp(String)
    case blocked(String)
    case needsModel
}

enum MacInstantCommand {
    static func resolve(
        _ rawTask: String,
        targetOS: String,
        isLocalMac: Bool,
        axSnapshot: MacAXSnapshot?,
        lastScrollDelta: Int?
    ) -> MacInstantOutcome {
        let trimmed = rawTask.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return .needsModel }
        if MacSafetyGuard.isDeniedText(trimmed) {
            return .blocked(MacL10n.tr(
                "Safety block: dangerous system/shell commands cannot be executed.",
                "안전 차단: 위험한 시스템/셸 명령은 실행할 수 없습니다."
            ))
        }

        var norm = trimmed.lowercased()
        while let last = norm.last, [".", "!", "?", ",", "…"].contains(String(last)) {
            norm.removeLast()
            norm = norm.trimmingCharacters(in: .whitespaces)
        }
        let compact = norm.replacingOccurrences(of: " ", with: "")
        let isMac = targetOS.lowercased().contains("mac")

        func keyAct(_ k: String, _ desc: String) -> MacAiAction {
            MacAiAction(action: "key", x: nil, y: nil, text: nil, key: k, delta: nil, thought: desc, reason: desc, reply: nil, message: desc)
        }
        func scrollAct(_ d: Int, _ desc: String) -> MacAiAction {
            MacAiAction(action: "scroll", x: 0.5, y: 0.5, text: nil, key: nil, delta: d, thought: desc, reason: desc, reply: nil, message: desc)
        }
        func typeAct(_ t: String, _ desc: String) -> MacAiAction {
            MacAiAction(action: "type", x: nil, y: nil, text: t, key: nil, delta: nil, thought: desc, reason: desc, reply: nil, message: desc)
        }

        // 1. Repeat last scroll
        if ["more", "again", "더", "조금더", "한번더", "계속"].contains(compact), let prev = lastScrollDelta {
            let desc = MacL10n.tr("Repeat last scroll", "이전 스크롤 반복")
            return .actions([scrollAct(prev, desc)], summary: desc)
        }

        // 2. Scroll
        if ["scrolldown", "scroll", "스크롤", "스크롤내려", "스크롤내려줘", "아래로스크롤", "아래로스크롤해줘", "화면을아래로스크롤해줘", "밑으로내려", "내려줘", "더내려"].contains(compact) {
            let desc = MacL10n.tr("Scroll down", "아래로 스크롤")
            return .actions([scrollAct(-360, desc)], summary: desc)
        }
        if ["조금내려", "조금내려줘", "살짝내려"].contains(compact) {
            let desc = MacL10n.tr("Scroll down slightly", "조금 아래로 스크롤")
            return .actions([scrollAct(-180, desc)], summary: desc)
        }
        if ["많이내려", "많이내려줘", "확내려", "쭉내려", "scrolldownalot"].contains(compact) {
            let desc = MacL10n.tr("Scroll down fast", "크게 아래로 스크롤")
            return .actions([scrollAct(-840, desc)], summary: desc)
        }
        if ["scrollup", "스크롤올려", "스크롤올려줘", "위로스크롤", "위로스크롤해줘", "화면을위로스크롤해줘", "위로올려", "올려줘", "더올려"].contains(compact) {
            let desc = MacL10n.tr("Scroll up", "위로 스크롤")
            return .actions([scrollAct(360, desc)], summary: desc)
        }
        if ["많이올려", "많이올려줘", "확올려", "쭉올려", "scrollupalot"].contains(compact) {
            let desc = MacL10n.tr("Scroll up fast", "크게 위로 스크롤")
            return .actions([scrollAct(840, desc)], summary: desc)
        }

        // 3. Zero-LLM OS-aware shortcuts
        let shortcutMap: [String: (String, String)] = [
            "newtab": ("ctrl+t", MacL10n.tr("New tab", "새 탭 열기")), "새탭": ("ctrl+t", MacL10n.tr("New tab", "새 탭 열기")), "새탭열어": ("ctrl+t", MacL10n.tr("New tab", "새 탭 열기")), "새탭열어줘": ("ctrl+t", MacL10n.tr("New tab", "새 탭 열기")), "브라우저에서새탭을열어줘": ("ctrl+t", MacL10n.tr("New tab", "새 탭 열기")), "openanewtabinthebrowser": ("ctrl+t", MacL10n.tr("New tab", "새 탭 열기")),
            "closetab": ("ctrl+w", MacL10n.tr("Close tab", "현재 탭 닫기")), "탭닫기": ("ctrl+w", MacL10n.tr("Close tab", "현재 탭 닫기")), "탭닫아": ("ctrl+w", MacL10n.tr("Close tab", "현재 탭 닫기")), "탭닫아줘": ("ctrl+w", MacL10n.tr("Close tab", "현재 탭 닫기")),
            "nexttab": ("ctrl+tab", MacL10n.tr("Next tab", "다음 탭")), "다음탭": ("ctrl+tab", MacL10n.tr("Next tab", "다음 탭")),
            "prevtab": ("ctrl+shift+tab", MacL10n.tr("Previous tab", "이전 탭")), "이전탭": ("ctrl+shift+tab", MacL10n.tr("Previous tab", "이전 탭")),
            "reload": ("ctrl+r", MacL10n.tr("Refresh", "새로고침")), "refresh": ("ctrl+r", MacL10n.tr("Refresh", "새로고침")), "새로고침": ("ctrl+r", MacL10n.tr("Refresh", "새로고침")), "새로고침해줘": ("ctrl+r", MacL10n.tr("Refresh", "새로고침")), "리로드": ("ctrl+r", MacL10n.tr("Refresh", "새로고침")),
            "back": (isMac ? "ctrl+[" : "alt+left", MacL10n.tr("Back", "뒤로 가기")), "goback": (isMac ? "ctrl+[" : "alt+left", MacL10n.tr("Back", "뒤로 가기")), "뒤로": (isMac ? "ctrl+[" : "alt+left", MacL10n.tr("Back", "뒤로 가기")), "뒤로가": (isMac ? "ctrl+[" : "alt+left", MacL10n.tr("Back", "뒤로 가기")), "뒤로가기": (isMac ? "ctrl+[" : "alt+left", MacL10n.tr("Back", "뒤로 가기")),
            "forward": (isMac ? "ctrl+]" : "alt+right", MacL10n.tr("Forward", "앞으로 가기")), "앞으로": (isMac ? "ctrl+]" : "alt+right", MacL10n.tr("Forward", "앞으로 가기")), "앞으로가기": (isMac ? "ctrl+]" : "alt+right", MacL10n.tr("Forward", "앞으로 가기")),
            "주소창": ("ctrl+l", MacL10n.tr("Address bar", "주소창")), "주소창열어": ("ctrl+l", MacL10n.tr("Address bar", "주소창")), "addressbar": ("ctrl+l", MacL10n.tr("Address bar", "주소창")),
            "zoomin": ("ctrl+=", MacL10n.tr("Zoom in", "화면 확대")), "확대": ("ctrl+=", MacL10n.tr("Zoom in", "화면 확대")), "확대해줘": ("ctrl+=", MacL10n.tr("Zoom in", "화면 확대")),
            "zoomout": ("ctrl+-", MacL10n.tr("Zoom out", "화면 축소")), "축소": ("ctrl+-", MacL10n.tr("Zoom out", "화면 축소")), "축소해줘": ("ctrl+-", MacL10n.tr("Zoom out", "화면 축소")),
            "actualsize": ("ctrl+0", MacL10n.tr("Actual size", "원래 크기")), "원래크기": ("ctrl+0", MacL10n.tr("Actual size", "원래 크기")),
            "undo": ("ctrl+z", MacL10n.tr("Undo", "실행 취소")), "실행취소": ("ctrl+z", MacL10n.tr("Undo", "실행 취소")), "되돌리기": ("ctrl+z", MacL10n.tr("Undo", "실행 취소")),
            "redo": (isMac ? "ctrl+shift+z" : "ctrl+y", MacL10n.tr("Redo", "다시 실행")), "다시실행": (isMac ? "ctrl+shift+z" : "ctrl+y", MacL10n.tr("Redo", "다시 실행")),
            "copy": ("ctrl+c", MacL10n.tr("Copy", "복사")), "복사": ("ctrl+c", MacL10n.tr("Copy", "복사")), "복사해줘": ("ctrl+c", MacL10n.tr("Copy", "복사")),
            "paste": ("ctrl+v", MacL10n.tr("Paste", "붙여넣기")), "붙여넣기": ("ctrl+v", MacL10n.tr("Paste", "붙여넣기")), "붙여넣어줘": ("ctrl+v", MacL10n.tr("Paste", "붙여넣기")),
            "cut": ("ctrl+x", MacL10n.tr("Cut", "잘라내기")), "잘라내기": ("ctrl+x", MacL10n.tr("Cut", "잘라내기")),
            "selectall": ("ctrl+a", MacL10n.tr("Select all", "전체 선택")), "전체선택": ("ctrl+a", MacL10n.tr("Select all", "전체 선택")),
            "save": ("ctrl+s", MacL10n.tr("Save", "저장")), "저장": ("ctrl+s", MacL10n.tr("Save", "저장")), "저장해줘": ("ctrl+s", MacL10n.tr("Save", "저장")),
            "find": ("ctrl+f", MacL10n.tr("Find", "찾기")), "찾기": ("ctrl+f", MacL10n.tr("Find", "찾기")),
            "엔터": ("enter", MacL10n.tr("Press Enter", "Enter 입력")), "엔터쳐": ("enter", MacL10n.tr("Press Enter", "Enter 입력")), "엔터눌러": ("enter", MacL10n.tr("Press Enter", "Enter 입력")), "pressenter": ("enter", MacL10n.tr("Press Enter", "Enter 입력")),
            "esc": ("esc", MacL10n.tr("Press Esc", "ESC 입력")), "이스케이프": ("esc", MacL10n.tr("Press Esc", "ESC 입력")), "pressesc": ("esc", MacL10n.tr("Press Esc", "ESC 입력")),
            "스페이스": ("space", MacL10n.tr("Press Space", "Space 입력")), "pressspace": ("space", MacL10n.tr("Press Space", "Space 입력")),
        ]
        if let (k, desc) = shortcutMap[compact] {
            return .actions([keyAct(k, desc)], summary: desc)
        }

        // 4. Direct URL open
        let urlPresets: [String: (String, String)] = [
            "네이버열어": ("https://www.naver.com", MacL10n.tr("Naver", "네이버")), "네이버열어줘": ("https://www.naver.com", MacL10n.tr("Naver", "네이버")), "opennaver": ("https://www.naver.com", MacL10n.tr("Naver", "네이버")),
            "구글열어": ("https://www.google.com", MacL10n.tr("Google", "구글")), "구글열어줘": ("https://www.google.com", MacL10n.tr("Google", "구글")), "opengoogle": ("https://www.google.com", MacL10n.tr("Google", "구글")),
            "유튜브열어": ("https://www.youtube.com", MacL10n.tr("YouTube", "유튜브")), "유튜브열어줘": ("https://www.youtube.com", MacL10n.tr("YouTube", "유튜브")), "openyoutube": ("https://www.youtube.com", MacL10n.tr("YouTube", "유튜브")),
            "깃허브열어": ("https://github.com", "GitHub"), "깃허브열어줘": ("https://github.com", "GitHub"), "opengithub": ("https://github.com", "GitHub"),
        ]
        if let (urlStr, label) = urlPresets[compact], let url = URL(string: urlStr) {
            if isLocalMac {
                return .localOpenURL(url, label: label)
            }
            let openDesc = MacL10n.tr("Open \(label)", "\(label) 열기")
            return .actions([keyAct("ctrl+l", MacL10n.tr("Address bar", "주소창")), typeAct("\(urlStr)\n", openDesc)], summary: openDesc)
        }

        // 5. Direct App open
        let appAliases: [String: String] = [
            "사파리": "Safari", "safari": "Safari",
            "크롬": "Google Chrome", "chrome": "Google Chrome",
            "파인더": "Finder", "finder": "Finder",
            "메모": "Notes", "notes": "Notes", "메모장": "Notes",
            "계산기": "Calculator", "calculator": "Calculator",
            "터미널": "Terminal", "terminal": "Terminal",
            "설정": "System Settings", "시스템설정": "System Settings",
            "카카오톡": "KakaoTalk", "카톡": "KakaoTalk",
            "슬랙": "Slack", "slack": "Slack",
        ]
        for suf in [" 열어줘", " 열어", " 켜줘", " 켜", " 실행해줘", " 실행"] {
            if norm.hasSuffix(suf) {
                let head = String(norm.dropLast(suf.count)).trimmingCharacters(in: .whitespaces).replacingOccurrences(of: " ", with: "")
                if let appName = appAliases[head] {
                    if isLocalMac {
                        return .localOpenApp(appName)
                    } else if isMac {
                        let desc = MacL10n.tr("Launch \(appName)", "\(appName) 실행")
                        return .actions([keyAct("ctrl+space", "Spotlight"), typeAct("\(appName)\n", desc)], summary: desc)
                    }
                }
            }
        }
        for pref in ["open ", "launch ", "switch to "] {
            if norm.hasPrefix(pref) {
                let rest = String(norm.dropFirst(pref.count)).trimmingCharacters(in: .whitespaces).replacingOccurrences(of: " ", with: "")
                if let appName = appAliases[rest] {
                    if isLocalMac {
                        return .localOpenApp(appName)
                    } else if isMac {
                        let desc = MacL10n.tr("Launch \(appName)", "\(appName) 실행")
                        return .actions([keyAct("ctrl+space", "Spotlight"), typeAct("\(appName)\n", desc)], summary: desc)
                    }
                }
            }
        }

        // 6. Direct Type ("<text> 입력해줘" / "type <text>")
        for suf in [" 입력해줘", " 입력해", "라고 쳐줘", "라고 써줘"] {
            if trimmed.hasSuffix(suf) {
                let head = String(trimmed.dropLast(suf.count)).trimmingCharacters(in: .whitespaces).trimmingCharacters(in: CharacterSet(charactersIn: "\"'"))
                if !head.isEmpty && !head.contains("창에 ") && !head.contains("칸에 ") {
                    if MacSafetyGuard.isDeniedText(head) {
                        return .blocked(MacL10n.tr("Safety block: dangerous system/shell commands cannot be typed.", "안전 차단: 위험한 시스템/셸 명령은 입력할 수 없습니다."))
                    }
                    return .actions([typeAct(head, MacL10n.tr("Type text", "텍스트 입력"))], summary: MacL10n.tr("Type: \(head)", "입력: \(head)"))
                }
            }
        }
        if norm.hasPrefix("type ") {
            let head = String(trimmed.dropFirst(5)).trimmingCharacters(in: .whitespaces).trimmingCharacters(in: CharacterSet(charactersIn: "\"'"))
            if !head.isEmpty {
                if MacSafetyGuard.isDeniedText(head) {
                    return .blocked(MacL10n.tr("Safety block: dangerous system/shell commands cannot be typed.", "안전 차단: 위험한 시스템/셸 명령은 입력할 수 없습니다."))
                }
                return .actions([typeAct(head, MacL10n.tr("Type text", "텍스트 입력"))], summary: MacL10n.tr("Type: \(head)", "입력: \(head)"))
            }
        }

        // 7. Exact macOS AXUIElement label click (0 ms, no LLM!)
        if isLocalMac, let snap = axSnapshot, !snap.elements.isEmpty {
            var targetLabel: String?
            for suf in [" 눌러줘", " 눌러", " 클릭해줘", " 클릭해", " 클릭"] {
                if norm.hasSuffix(suf) {
                    targetLabel = String(norm.dropLast(suf.count)).trimmingCharacters(in: .whitespaces)
                    break
                }
            }
            if targetLabel == nil, norm.hasPrefix("click ") {
                targetLabel = String(norm.dropFirst(6)).trimmingCharacters(in: .whitespaces)
            }
            if let lbl = targetLabel, !lbl.isEmpty, !MacSafetyGuard.isHighRiskLabel(lbl) {
                let hits = snap.elements.filter { $0.label.lowercased() == lbl }
                if hits.count == 1, let hit = hits.first {
                    let act = MacAiAction(
                        action: "click", x: hit.nx, y: hit.ny, text: nil, key: nil, delta: nil,
                        thought: MacL10n.tr("Instant click AX element '\(hit.label)'", "AX 요소 '\(hit.label)' 즉시 클릭"),
                        reason: nil, reply: nil, message: nil
                    )
                    return .actions([act], summary: MacL10n.tr("Instant click '\(hit.label)'", "'\(hit.label)' 즉시 클릭"))
                }
            }
        }

        return .needsModel
    }
}

// MARK: - Native macOS Local Screen Capture & CGEvent Input

enum MacLocalDesktop {
    /// Fast in-memory CoreGraphics JPEG capture + downscale (zero `sips` disk subprocess!),
    /// falling back to `screencapture` only when `CGWindowListCreateImage` is unavailable.
    static func captureJpeg(maxWidth: Int = 1280) throws -> Data {
        if let cgImg = CGWindowListCreateImage(
            CGRect.infinite,
            .optionOnScreenOnly,
            kCGNullWindowID,
            [.bestResolution]
        ), let encoded = encodeResizedJpeg(cgImg, maxWidth: maxWidth, quality: 0.72) {
            return encoded
        }
        let tmp = URL(fileURLWithPath: NSTemporaryDirectory()).appendingPathComponent("cm-mac-ai-cap.jpg")
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/usr/sbin/screencapture")
        proc.arguments = ["-x", "-t", "jpg", tmp.path]
        try proc.run()
        proc.waitUntilExit()
        guard proc.terminationStatus == 0 else {
            throw NSError(domain: "MacCapture", code: Int(proc.terminationStatus), userInfo: [NSLocalizedDescriptionKey: MacL10n.tr(
                "Please check macOS Screen Recording permission (System Settings > Privacy & Security > Screen Recording).",
                "macOS 화면 녹화 권한을 확인해 주세요 (시스템 설정 > 개인정보 보호 > 화면 녹화)."
            )])
        }
        if let src = CGImageSourceCreateWithURL(tmp as CFURL, nil),
           let cgImg = CGImageSourceCreateImageAtIndex(src, 0, nil),
           let encoded = encodeResizedJpeg(cgImg, maxWidth: maxWidth, quality: 0.72) {
            return encoded
        }
        return try Data(contentsOf: tmp)
    }

    private static func encodeResizedJpeg(_ image: CGImage, maxWidth: Int, quality: CGFloat) -> Data? {
        let srcW = image.width
        let srcH = image.height
        guard srcW > 0, srcH > 0 else { return nil }
        let outImg: CGImage
        if srcW > maxWidth {
            let scale = Double(maxWidth) / Double(srcW)
            let dstW = maxWidth
            let dstH = max(2, Int((Double(srcH) * scale).rounded()) & ~1)
            let cs = CGColorSpaceCreateDeviceRGB()
            if let ctx = CGContext(
                data: nil, width: dstW, height: dstH, bitsPerComponent: 8, bytesPerRow: 0,
                space: cs, bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue
            ) {
                ctx.interpolationQuality = .medium
                ctx.draw(image, in: CGRect(x: 0, y: 0, width: dstW, height: dstH))
                outImg = ctx.makeImage() ?? image
            } else {
                outImg = image
            }
        } else {
            outImg = image
        }
        let data = NSMutableData()
        guard let dest = CGImageDestinationCreateWithData(data, UTType.jpeg.identifier as CFString, 1, nil) else {
            return nil
        }
        CGImageDestinationAddImage(dest, outImg, [kCGImageDestinationLossyCompressionQuality: quality] as CFDictionary)
        guard CGImageDestinationFinalize(dest) else { return nil }
        return data as Data
    }

    static func releaseAllModifiers() {
        let src = CGEventSource(stateID: .hidSystemState)
        for kc: CGKeyCode in [55, 56, 58, 59] {
            if let ev = CGEvent(keyboardEventSource: src, virtualKey: kc, keyDown: false) {
                ev.post(tap: .cghidEventTap)
            }
        }
    }

    static func normalizeCoord(_ rx: Double?, _ ry: Double?) -> (Double, Double) {
        let x = rx ?? 0.5
        let y = ry ?? 0.5
        if x <= 1.0 && y <= 1.0 {
            return (min(max(x, 0), 1), min(max(y, 0), 1))
        }
        if x <= 1000.0 && y <= 1000.0 {
            return (min(max(x / 1000.0, 0), 1), min(max(y / 1000.0, 0), 1))
        }
        return (min(max(x / 1280.0, 0), 1), min(max(y / 720.0, 0), 1))
    }

    static func execute(_ act: MacAiAction) -> String {
        let bounds = CGDisplayBounds(CGMainDisplayID())
        let (nx, ny) = normalizeCoord(act.x, act.y)
        let px = CGPoint(
            x: bounds.origin.x + bounds.size.width * nx,
            y: bounds.origin.y + bounds.size.height * ny
        )
        let src = CGEventSource(stateID: .hidSystemState)

        switch act.action.lowercased() {
        case "move":
            CGEvent(mouseEventSource: src, mouseType: .mouseMoved, mouseCursorPosition: px, mouseButton: .left)?.post(tap: .cghidEventTap)
            return String(format: "%@ (%.2f, %.2f)", MacL10n.tr("Move", "이동"), act.x ?? 0.5, act.y ?? 0.5)

        case "click":
            CGEvent(mouseEventSource: src, mouseType: .mouseMoved, mouseCursorPosition: px, mouseButton: .left)?.post(tap: .cghidEventTap)
            usleep(20_000)
            CGEvent(mouseEventSource: src, mouseType: .leftMouseDown, mouseCursorPosition: px, mouseButton: .left)?.post(tap: .cghidEventTap)
            usleep(25_000)
            CGEvent(mouseEventSource: src, mouseType: .leftMouseUp, mouseCursorPosition: px, mouseButton: .left)?.post(tap: .cghidEventTap)
            return String(format: "%@ (%.2f, %.2f)", MacL10n.tr("Click", "클릭"), act.x ?? 0.5, act.y ?? 0.5)

        case "double_click":
            for clickCount in 1...2 {
                let down = CGEvent(mouseEventSource: src, mouseType: .leftMouseDown, mouseCursorPosition: px, mouseButton: .left)
                down?.setIntegerValueField(.mouseEventClickState, value: Int64(clickCount))
                down?.post(tap: .cghidEventTap)
                usleep(20_000)
                let up = CGEvent(mouseEventSource: src, mouseType: .leftMouseUp, mouseCursorPosition: px, mouseButton: .left)
                up?.setIntegerValueField(.mouseEventClickState, value: Int64(clickCount))
                up?.post(tap: .cghidEventTap)
                usleep(25_000)
            }
            return String(format: "%@ (%.2f, %.2f)", MacL10n.tr("Double-click", "더블클릭"), act.x ?? 0.5, act.y ?? 0.5)

        case "right_click":
            CGEvent(mouseEventSource: src, mouseType: .rightMouseDown, mouseCursorPosition: px, mouseButton: .right)?.post(tap: .cghidEventTap)
            usleep(25_000)
            CGEvent(mouseEventSource: src, mouseType: .rightMouseUp, mouseCursorPosition: px, mouseButton: .right)?.post(tap: .cghidEventTap)
            return String(format: "%@ (%.2f, %.2f)", MacL10n.tr("Right-click", "우클릭"), act.x ?? 0.5, act.y ?? 0.5)

        case "scroll":
            let delta = Int32((act.delta ?? -240) / 30)
            CGEvent(mouseEventSource: src, mouseType: .mouseMoved, mouseCursorPosition: px, mouseButton: .left)?.post(tap: .cghidEventTap)
            CGEvent(scrollWheelEvent2Source: src, units: .line, wheelCount: 1, wheel1: delta, wheel2: 0, wheel3: 0)?.post(tap: .cghidEventTap)
            return "\(MacL10n.tr("Scroll", "스크롤")) (\(delta))"

        case "type":
            let text = act.text ?? ""
            for ch in text {
                if ch == "\n" {
                    postKey(src: src, vk: CGKeyCode(kVK_Return), flags: [])
                } else if ch == "\t" {
                    postKey(src: src, vk: CGKeyCode(kVK_Tab), flags: [])
                } else {
                    var utf16 = Array(String(ch).utf16)
                    if let down = CGEvent(keyboardEventSource: src, virtualKey: 0, keyDown: true) {
                        down.keyboardSetUnicodeString(stringLength: utf16.count, unicodeString: &utf16)
                        down.post(tap: .cghidEventTap)
                    }
                    if let up = CGEvent(keyboardEventSource: src, virtualKey: 0, keyDown: false) {
                        up.keyboardSetUnicodeString(stringLength: utf16.count, unicodeString: &utf16)
                        up.post(tap: .cghidEventTap)
                    }
                }
                usleep(7_000)
            }
            return "\(MacL10n.tr("Type", "입력")): \(text.replacingOccurrences(of: "\n", with: "↵"))"

        case "key", "hotkey", "press":
            let chord = (act.key ?? "").lowercased()
            sendChord(src: src, chord: chord)
            return "\(MacL10n.tr("Shortcut", "단축키")): \(chord)"

        case "wait":
            usleep(500_000)
            return MacL10n.tr("Wait", "대기")

        default:
            return act.reply ?? act.message ?? act.action
        }
    }

    private static func postKey(src: CGEventSource?, vk: CGKeyCode, flags: CGEventFlags) {
        if let down = CGEvent(keyboardEventSource: src, virtualKey: vk, keyDown: true) {
            down.flags = flags
            down.post(tap: .cghidEventTap)
        }
        usleep(18_000)
        if let up = CGEvent(keyboardEventSource: src, virtualKey: vk, keyDown: false) {
            up.flags = flags
            up.post(tap: .cghidEventTap)
        }
    }

    private static func sendChord(src: CGEventSource?, chord: String) {
        let parts = chord.split(separator: "+").map { String($0).trimmingCharacters(in: .whitespaces) }
        var flags: CGEventFlags = []
        var mainKey: CGKeyCode?
        for p in parts {
            switch p {
            case "cmd", "command", "ctrl", "control", "win", "meta":
                flags.insert(.maskCommand)
            case "shift":
                flags.insert(.maskShift)
            case "alt", "opt", "option":
                flags.insert(.maskAlternate)
            default:
                mainKey = mapKeyCode(p)
            }
        }
        if let vk = mainKey {
            postKey(src: src, vk: vk, flags: flags)
        }
    }

    private static func mapKeyCode(_ key: String) -> CGKeyCode? {
        let map: [String: Int] = [
            "space": kVK_Space, "enter": kVK_Return, "return": kVK_Return,
            "esc": kVK_Escape, "escape": kVK_Escape, "tab": kVK_Tab,
            "backspace": kVK_Delete, "delete": kVK_ForwardDelete,
            "up": kVK_UpArrow, "down": kVK_DownArrow, "left": kVK_LeftArrow, "right": kVK_RightArrow,
            "a": kVK_ANSI_A, "b": kVK_ANSI_B, "c": kVK_ANSI_C, "d": kVK_ANSI_D,
            "e": kVK_ANSI_E, "f": kVK_ANSI_F, "g": kVK_ANSI_G, "h": kVK_ANSI_H,
            "i": kVK_ANSI_I, "j": kVK_ANSI_J, "k": kVK_ANSI_K, "l": kVK_ANSI_L,
            "m": kVK_ANSI_M, "n": kVK_ANSI_N, "o": kVK_ANSI_O, "p": kVK_ANSI_P,
            "q": kVK_ANSI_Q, "r": kVK_ANSI_R, "s": kVK_ANSI_S, "t": kVK_ANSI_T,
            "u": kVK_ANSI_U, "v": kVK_ANSI_V, "w": kVK_ANSI_W, "x": kVK_ANSI_X,
            "y": kVK_ANSI_Y, "z": kVK_ANSI_Z,
            "[": kVK_ANSI_LeftBracket, "]": kVK_ANSI_RightBracket,
            "=": kVK_ANSI_Equal, "-": kVK_ANSI_Minus,
            "1": kVK_ANSI_1, "2": kVK_ANSI_2, "3": kVK_ANSI_3, "4": kVK_ANSI_4,
            "5": kVK_ANSI_5, "6": kVK_ANSI_6, "7": kVK_ANSI_7, "8": kVK_ANSI_8,
            "9": kVK_ANSI_9, "0": kVK_ANSI_0,
        ]
        return map[key].map { CGKeyCode($0) }
    }
}

// MARK: - AI Orchestrator (Gateway PIN -> Surface Qwen4/Mistral + Live Viewer Bridge)

@MainActor
final class MacAiOrchestrator: NSObject, ObservableObject, AVSpeechSynthesizerDelegate {
    @Published var language: MacAppLanguage = MacL10n.setting {
        didSet {
            MacL10n.setting = language
            objectWillChange.send()
        }
    }
    @Published var mode: MacAiTargetMode = .localMac
    @Published var profile: MacAiProfile = .fast
    @Published var dryRun = false
    @Published var ttsEnabled = true
    @Published var continuousMode = true
    @Published var voiceArmed = false
    @Published var isSpeaking = false
    @Published var alwaysOnTop = true
    @Published var isRunning = false
    @Published var statusText = MacL10n.tr(
        "Click Start Continuous Voice once to loop Speak → Run → Reply → Listen automatically.",
        "연속 대화 켜기를 한 번 누르면 말→실행→음성보고→재대기가 자동으로 이어집니다"
    )
    @Published var inputText = ""
    @Published var logs: [MacStepLog] = []
    @Published var viewerBridge: ViewerBridgeEndpoint?
    @Published var gatewayUrl: String = UserDefaults.standard.string(forKey: "cm_mac_gw_url") ?? ""
    @Published var hasPin: Bool = !(MacKeychain.get(MacKeychain.pinAccount) ?? "").isEmpty

    let voice = MacVoiceRecognizer()
    private var activeTask: Task<Void, Never>?
    private var gatewayCookie: String?
    private var conversation: [[String: String]] = []
    private var lastScrollDelta: Int? = nil
    private let synthesizer = AVSpeechSynthesizer()

    func resetConversation() {
        conversation.removeAll()
        logs.removeAll()
        statusText = MacL10n.tr("Started a new conversation.", "새 대화가 시작되었습니다.")
    }

    init(attachViewer: Bool) {
        super.init()
        synthesizer.delegate = self
        Task {
            await refreshViewerBridge()
            if attachViewer && viewerBridge != nil {
                mode = .viewerBridge
                statusText = MacL10n.tr("Linked with Computer Mirror Viewer", "연결된 Computer Mirror 뷰어와 연동됨")
            }
        }
    }

    nonisolated func speechSynthesizer(_ synthesizer: AVSpeechSynthesizer, didFinish utterance: AVSpeechUtterance) {
        Task { @MainActor [weak self] in
            guard let self else { return }
            self.isSpeaking = false
            self.rearmContinuousMicIfNeeded()
        }
    }

    private func rearmContinuousMicIfNeeded() {
        guard voiceArmed, continuousMode, !isRunning, !isSpeaking else { return }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.3) { [weak self] in
            guard let self, self.voiceArmed, self.continuousMode, !self.isRunning, !self.isSpeaking else { return }
            self.voice.startContinuous(continuous: true) { [weak self] text in
                Task { @MainActor [weak self] in
                    self?.handleSpokenCommand(text)
                }
            }
        }
    }

    private func handleSpokenCommand(_ text: String) {
        let lower = text.trimmingCharacters(in: .whitespacesAndNewlines)
            .trimmingCharacters(in: .punctuationCharacters)
            .lowercased()
        let compact = lower.replacingOccurrences(of: " ", with: "")
        if ["마이크꺼", "음성꺼", "그만들어", "대기해", "mutemic", "micoff", "stoplistening", "turnoffmic"].contains(compact) {
            voiceArmed = false
            voice.cancel()
            speakText(MacL10n.tr("Microphone turned off.", "마이크를 껐습니다."))
            return
        }
        if ["멈춰", "스톱", "정지", "그만", "stop", "halt", "cancel"].contains(compact) {
            stopImmediately()
            return
        }
        runTask(text)
    }

    func saveSettings(url: String, newPin: String, newLanguage: MacAppLanguage) {
        language = newLanguage
        let trimmed = url.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.hasPrefix("https://") {
            gatewayUrl = trimmed
            UserDefaults.standard.set(trimmed, forKey: "cm_mac_gw_url")
        }
        let pin = newPin.trimmingCharacters(in: .whitespacesAndNewlines)
        if !pin.isEmpty {
            MacKeychain.set(pin, account: MacKeychain.pinAccount)
            gatewayCookie = nil
            hasPin = true
        }
        statusText = MacL10n.tr("Settings saved.", "설정이 저장되었습니다.")
    }

    func refreshViewerBridge() async {
        let path = FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("Library/Application Support/ComputerMirror/viewer-bridge.json")
        guard let data = try? Data(contentsOf: path),
              let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let port = obj["port"] as? Int,
              let token = obj["token"] as? String,
              let url = URL(string: "http://127.0.0.1:\(port)/info") else {
            viewerBridge = nil
            if mode == .viewerBridge { mode = .localMac }
            return
        }
        var req = URLRequest(url: url)
        req.timeoutInterval = 0.6
        req.setValue(token, forHTTPHeaderField: "X-Bridge-Token")
        do {
            let (respData, resp) = try await URLSession.shared.data(for: req)
            guard (resp as? HTTPURLResponse)?.statusCode == 200,
                  let info = try? JSONSerialization.jsonObject(with: respData) as? [String: Any] else {
                viewerBridge = nil
                return
            }
            viewerBridge = ViewerBridgeEndpoint(
                port: port,
                token: token,
                hostName: (info["host_name"] as? String) ?? "Remote Host",
                hostOS: (info["host_os"] as? String) ?? "Windows"
            )
        } catch {
            viewerBridge = nil
            if mode == .viewerBridge { mode = .localMac }
        }
    }

    func toggleVoice() {
        if voiceArmed {
            if voice.isListening && !voice.transcript.isEmpty {
                voice.stopAndCommitNow()
            } else {
                voiceArmed = false
                voice.cancel()
                statusText = MacL10n.tr("Mic off", "마이크 꺼짐")
            }
            return
        }
        synthesizer.stopSpeaking(at: .immediate)
        isSpeaking = false
        voiceArmed = true
        voice.startContinuous(continuous: continuousMode) { [weak self] text in
            Task { @MainActor [weak self] in
                self?.handleSpokenCommand(text)
            }
        }
    }

    func runTask(_ raw: String) {
        let task = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !task.isEmpty else { return }
        inputText = ""
        voice.cancel()
        activeTask?.cancel()
        isRunning = true
        statusText = MacL10n.tr("Running: \(task)", "실행 중: \(task)")
        logs.append(MacStepLog(step: logs.count + 1, badge: MacL10n.tr("CMD", "명령"), detail: task, meta: profile.label, isError: false, isDone: false))

        let selectedMode = mode
        let selectedProfile = profile
        let isDry = dryRun
        activeTask = Task {
            await executeLoop(task: task, targetMode: selectedMode, profile: selectedProfile, dryRun: isDry)
            isRunning = false
            if !isSpeaking {
                rearmContinuousMicIfNeeded()
            }
        }
    }

    func stopImmediately() {
        activeTask?.cancel()
        activeTask = nil
        voiceArmed = false
        voice.cancel()
        synthesizer.stopSpeaking(at: .immediate)
        isSpeaking = false
        MacLocalDesktop.releaseAllModifiers()
        if let br = viewerBridge {
            Task { await bridgePost(br, path: "/release", body: [:]) }
        }
        isRunning = false
        statusText = MacL10n.tr("Stopped immediately (all input released)", "즉시 정지 완료 (모든 입력 해제)")
        logs.append(MacStepLog(
            step: logs.count + 1,
            badge: "STOP",
            detail: MacL10n.tr("Emergency stop & released all keys", "긴급 정지 및 모든 키 해제"),
            meta: "",
            isError: true,
            isDone: false
        ))
    }

    func speakText(_ text: String) {
        guard ttsEnabled, !text.isEmpty else {
            rearmContinuousMicIfNeeded()
            return
        }
        voice.cancel()
        synthesizer.stopSpeaking(at: .immediate)
        isSpeaking = true
        let u = AVSpeechUtterance(string: text)
        let hasHangul = text.unicodeScalars.contains { (0xAC00...0xD7A3).contains($0.value) }
        u.voice = AVSpeechSynthesisVoice(language: hasHangul ? "ko-KR" : MacL10n.speechLocaleId)
        u.rate = 0.52
        synthesizer.speak(u)
    }

    private func executeLoop(task: String, targetMode: MacAiTargetMode, profile: MacAiProfile, dryRun: Bool) async {
        let pin = MacKeychain.get(MacKeychain.pinAccount) ?? ""

        let maxSteps = dryRun ? 1 : 12
        var history = ""

        // Skyfall-inspired Zero-LLM Instant Layer + AX Tree check on Step 1 (0 ms!)
        let isLocal = (targetMode == .localMac)
        let targetOSHint: String
        if targetMode == .viewerBridge {
            await refreshViewerBridge()
            targetOSHint = viewerBridge?.hostOS ?? "Windows"
        } else {
            targetOSHint = "macOS"
        }
        let initialAX: MacAXSnapshot? = isLocal
            ? await Task.detached { MacAXReader.captureFrontApp() }.value
            : nil

        switch MacInstantCommand.resolve(
            task,
            targetOS: targetOSHint,
            isLocalMac: isLocal,
            axSnapshot: initialAX,
            lastScrollDelta: lastScrollDelta
        ) {
        case .blocked(let reason):
            logs.append(MacStepLog(step: 1, badge: MacL10n.tr("Blocked", "차단"), detail: reason, meta: "0ms · safety", isError: true, isDone: true))
            statusText = reason
            speakText(reason)
            return
        case .localOpenURL(let url, let label):
            if dryRun {
                logs.append(MacStepLog(step: 1, badge: MacL10n.tr("Dry-Run", "미리보기"), detail: MacL10n.tr("[Instant] Open \(label) (\(url.absoluteString))", "[즉시] \(label) 열기 (\(url.absoluteString))"), meta: "0ms · instant", isError: false, isDone: true))
                statusText = MacL10n.tr("Dry-Run: Open \(label)", "미리보기: \(label) 열기")
                return
            }
            NSWorkspace.shared.open(url)
            logs.append(MacStepLog(step: 1, badge: MacL10n.tr("Instant", "즉시"), detail: MacL10n.tr("Open \(label)", "\(label) 열기"), meta: "0ms · instant", isError: false, isDone: true))
            statusText = MacL10n.tr("Done · Open \(label) (0ms)", "완료 · \(label) 열기 (0ms)")
            return
        case .localOpenApp(let appName):
            if dryRun {
                logs.append(MacStepLog(step: 1, badge: MacL10n.tr("Dry-Run", "미리보기"), detail: MacL10n.tr("[Instant] Open \(appName)", "[즉시] \(appName) 열기"), meta: "0ms · instant", isError: false, isDone: true))
                statusText = MacL10n.tr("Dry-Run: Open \(appName)", "미리보기: \(appName) 열기")
                return
            }
            let proc = Process()
            proc.executableURL = URL(fileURLWithPath: "/usr/bin/open")
            proc.arguments = ["-a", appName]
            try? proc.run()
            logs.append(MacStepLog(step: 1, badge: MacL10n.tr("Instant", "즉시"), detail: MacL10n.tr("Launch \(appName)", "\(appName) 실행"), meta: "0ms · instant", isError: false, isDone: true))
            statusText = MacL10n.tr("Done · Launch \(appName) (0ms)", "완료 · \(appName) 실행 (0ms)")
            return
        case .actions(let acts, let summary):
            for (i, act) in acts.enumerated() {
                if Task.isCancelled { return }
                if act.action == "scroll", let d = act.delta { lastScrollDelta = d }
                if dryRun {
                    logs.append(MacStepLog(step: 1, badge: MacL10n.tr("Dry-Run", "미리보기"), detail: MacL10n.tr("[Instant] \(summary)", "[즉시] \(summary)"), meta: "0ms · instant", isError: false, isDone: true))
                    statusText = MacL10n.tr("Dry-Run: \(summary)", "미리보기: \(summary)")
                    return
                }
                if let err = MacSafetyGuard.validateAction(act) {
                    logs.append(MacStepLog(step: 1, badge: MacL10n.tr("Blocked", "차단"), detail: err, meta: "0ms · safety", isError: true, isDone: true))
                    statusText = err
                    return
                }
                do {
                    let res: String
                    if targetMode == .viewerBridge, let br = viewerBridge {
                        res = try await bridgeAction(br, act: act)
                    } else {
                        res = await Task.detached { MacLocalDesktop.execute(act) }.value
                    }
                    logs.append(MacStepLog(step: i + 1, badge: MacL10n.tr("Instant", "즉시"), detail: res, meta: "0ms · instant", isError: false, isDone: i + 1 == acts.count))
                    if i + 1 < acts.count {
                        try? await Task.sleep(nanoseconds: 120_000_000)
                    }
                } catch {
                    logs.append(MacStepLog(step: i + 1, badge: MacL10n.tr("Error", "오류"), detail: error.localizedDescription, meta: "", isError: true, isDone: false))
                    statusText = MacL10n.tr("Error: \(error.localizedDescription)", "오류: \(error.localizedDescription)")
                    return
                }
            }
            statusText = MacL10n.tr("Done · \(summary) (0ms)", "완료 · \(summary) (0ms)")
            return
        case .needsModel:
            break
        }

        for step in 1...maxSteps {
            if Task.isCancelled { return }
            do {
                let (jpg, targetOS, axText): (Data, String, String)
                if targetMode == .viewerBridge {
                    await refreshViewerBridge()
                    guard let br = viewerBridge else {
                        throw NSError(domain: "CMBridge", code: -1, userInfo: [NSLocalizedDescriptionKey: MacL10n.tr("Linked Computer Mirror viewer not found.", "연결된 Computer Mirror 뷰어를 찾지 못했습니다.")])
                    }
                    jpg = try await bridgeSnapshot(br)
                    targetOS = br.hostOS
                    axText = ""
                } else {
                    let snap = (step == 1) ? initialAX : await Task.detached { MacAXReader.captureFrontApp() }.value
                    jpg = try await Task.detached { try MacLocalDesktop.captureJpeg(maxWidth: 1280) }.value
                    targetOS = "macOS"
                    axText = snap?.promptSummary() ?? ""
                }

                let sys = systemPrompt(for: targetOS, axSummary: axText)
                let usr: String
                if MacL10n.isKorean {
                    usr = history.isEmpty
                        ? "목표: \(task)\n현재 화면을 보고 다음 1단계 행동을 JSON으로 반환하세요."
                        : "목표: \(task)\n이전 진행:\n\(history)\n현재 화면을 보고 다음 1단계 행동을 JSON으로 반환하세요."
                } else {
                    usr = history.isEmpty
                        ? "Goal: \(task)\nInspect the current screen and return the next single action as JSON."
                        : "Goal: \(task)\nPrevious steps:\n\(history)\nInspect the current screen and return the next single action as JSON."
                }

                let (rawContent, usedModel, ms) = try await callVisionStep(
                    pin: pin,
                    sys: sys,
                    history: conversation,
                    usr: usr,
                    imageB64: jpg.base64EncodedString(),
                    profile: profile.rawValue
                )
                if Task.isCancelled { return }

                let act = parseAction(rawContent)
                let shortModel = usedModel.components(separatedBy: "-").first ?? usedModel
                let meta = "Step \(step) · \(ms)ms · \(shortModel)"

                if dryRun {
                    let desc = act.reply ?? act.message ?? act.thought ?? act.reason ?? act.action
                    logs.append(MacStepLog(step: step, badge: MacL10n.tr("Dry-Run", "미리보기"), detail: "[\(act.action)] \(desc)", meta: meta, isError: false, isDone: true))
                    statusText = MacL10n.tr("Dry-Run: \(desc)", "미리보기: \(desc)")
                    return
                }

                if act.action.lowercased() == "done" || act.action.lowercased() == "finish" {
                    let reply = act.reply ?? act.message ?? act.thought ?? MacL10n.tr("Task completed.", "작업을 완료했습니다.")
                    logs.append(MacStepLog(step: step, badge: MacL10n.tr("Done", "완료"), detail: reply, meta: meta, isError: false, isDone: true))
                    statusText = MacL10n.tr("Done · \(reply)", "완료 · \(reply)")
                    conversation.append(["role": "user", "content": task])
                    conversation.append(["role": "assistant", "content": reply])
                    if conversation.count > 12 { conversation.removeFirst(conversation.count - 12) }
                    speakText(reply)
                    return
                }

                if let safetyErr = MacSafetyGuard.validateAction(act) {
                    logs.append(MacStepLog(step: step, badge: MacL10n.tr("Blocked", "차단"), detail: safetyErr, meta: meta, isError: true, isDone: true))
                    statusText = safetyErr
                    speakText(safetyErr)
                    return
                }
                if act.action.lowercased() == "scroll", let d = act.delta {
                    lastScrollDelta = d
                }

                let summary: String
                if targetMode == .viewerBridge, let br = viewerBridge {
                    await bridgePost(br, path: "/overlay", body: ["text": "✨ AI: \(act.thought ?? act.action)"])
                    summary = try await bridgeAction(br, act: act)
                } else {
                    summary = await Task.detached { MacLocalDesktop.execute(act) }.value
                }

                logs.append(MacStepLog(step: step, badge: act.action.uppercased(), detail: summary, meta: meta, isError: false, isDone: false))
                statusText = "\(summary) (\(ms)ms)"
                history += "- Step \(step): \(act.action) -> \(summary)\n"
                let settleNs: UInt64 = ["key", "hotkey", "press", "scroll", "type"].contains(act.action.lowercased()) ? 180_000_000 : 320_000_000
                try? await Task.sleep(nanoseconds: settleNs)
            } catch {
                logs.append(MacStepLog(step: step, badge: MacL10n.tr("Error", "오류"), detail: error.localizedDescription, meta: "", isError: true, isDone: false))
                statusText = MacL10n.tr("Error: \(error.localizedDescription)", "오류: \(error.localizedDescription)")
                return
            }
        }
    }

    private func systemPrompt(for os: String, axSummary: String = "") -> String {
        let isMac = os.lowercased().contains("mac")
        let axBlock = axSummary.isEmpty ? "" : "\n\(axSummary)"
        if MacL10n.isKorean {
            let hint = isMac
                ? "대상 OS는 macOS입니다. 단축키 ctrl+space(Spotlight), ctrl+l(주소창), ctrl+t(새 탭), ctrl+w(닫기)를 우선 사용하세요."
                : "대상 OS는 Windows입니다. 단축키 win, win+r, ctrl+l, ctrl+t, alt+tab을 우선 사용하세요."
            return """
            당신은 데스크탑 화면을 보고 사용자의 음성/텍스트 지시를 실행하는 Computer Mirror AI 에이전트입니다.
            반드시 JSON 객체 하나만 출력하세요 (마크다운 금지).
            \(hint)\(axBlock)
            허용 action: click, double_click, right_click, type, key, scroll, wait, done
            예: {"action":"click","x":0.5,"y":0.5,"thought":"버튼 클릭"} 또는 {"action":"done","reply":"한국어 1문장 완료 보고"}
            화면 설명 질문이거나 목표가 완료되면 즉시 "done"으로 답하세요.
            """
        }
        let hint = isMac
            ? "Target OS is macOS. Prefer shortcuts: ctrl+space (Spotlight), ctrl+l (address bar), ctrl+t (new tab), ctrl+w (close tab)."
            : "Target OS is Windows. Prefer shortcuts: win, win+r, ctrl+l, ctrl+t, alt+tab."
        return """
        You are the Computer Mirror AI agent observing a desktop screen and executing user voice or text instructions.
        Output ONLY a single JSON object (no markdown fences).
        \(hint)\(axBlock)
        Allowed actions: click, double_click, right_click, type, key, scroll, wait, done
        Example: {"action":"click","x":0.5,"y":0.5,"thought":"Click button"} or {"action":"done","reply":"Concise 1-sentence completion reply in English"}
        If the user asked to describe the screen or the goal is complete, respond immediately with "done".
        """
    }

    private func parseAction(_ raw: String) -> MacAiAction {
        var cleaned = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if let start = cleaned.firstIndex(of: "{"), let end = cleaned.lastIndex(of: "}") {
            cleaned = String(cleaned[start...end])
        }
        if let data = cleaned.data(using: .utf8),
           let decoded = try? JSONDecoder().decode(MacAiAction.self, from: data) {
            return decoded
        }
        return MacAiAction(action: "done", x: nil, y: nil, text: nil, key: nil, delta: nil, thought: nil, reason: nil, reply: raw, message: raw)
    }

    private func ensureCookie(base: String, pin: String, force: Bool) async throws -> String {
        if !force, let c = gatewayCookie, !c.isEmpty { return c }
        guard let url = URL(string: "\(base)/api/login"), url.scheme == "https" else {
            throw NSError(domain: "CMGateway", code: -1, userInfo: [NSLocalizedDescriptionKey: MacL10n.tr("Gateway URL must use HTTPS.", "게이트웨이 URL은 HTTPS여야 합니다.")])
        }
        var req = URLRequest(url: url)
        req.httpMethod = "POST"
        req.timeoutInterval = 10
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.httpBody = try JSONSerialization.data(withJSONObject: ["pin": pin])
        let (_, resp) = try await URLSession.shared.data(for: req)
        guard let http = resp as? HTTPURLResponse, (200...299).contains(http.statusCode),
              let setCookie = http.value(forHTTPHeaderField: "Set-Cookie"),
              let pair = setCookie.components(separatedBy: ";").first else {
            let code = (resp as? HTTPURLResponse)?.statusCode ?? 0
            throw NSError(domain: "CMGateway", code: code, userInfo: [NSLocalizedDescriptionKey: MacL10n.tr("6-digit PIN login failed (HTTP \(code))", "6자리 PIN 로그인 실패 (HTTP \(code))")])
        }
        gatewayCookie = pair
        return pair
    }

    private func callVisionStep(pin: String, sys: String, history: [[String: String]], usr: String, imageB64: String, profile: String) async throws -> (String, String, Int) {
        let base = gatewayUrl.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        guard let url = URL(string: "\(base)/api/vision/step"), url.scheme == "https" else {
            throw NSError(domain: "CMGateway", code: -1, userInfo: [NSLocalizedDescriptionKey: MacL10n.tr("Invalid gateway URL", "게이트웨이 URL 오류")])
        }
        let body = try JSONSerialization.data(withJSONObject: [
            "system_prompt": sys,
            "history": history,
            "user_prompt": usr,
            "image_base64": imageB64,
            "model_profile": profile,
        ])

        for attempt in 0..<2 {
            var req = URLRequest(url: url)
            req.httpMethod = "POST"
            req.timeoutInterval = 60
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
            if attempt == 0 {
                if let c = gatewayCookie, !c.isEmpty {
                    req.setValue(c, forHTTPHeaderField: "Cookie")
                }
            } else {
                if pin.isEmpty {
                    throw NSError(domain: "CMGateway", code: 401, userInfo: [NSLocalizedDescriptionKey: MacL10n.tr(
                        "Private VPN auto-auth failed · Check your VPN login or enter a 6-digit PIN.",
                        "사설 VPN 자동 인증 실패 · 로그인 상태를 확인하거나 PIN을 입력해 주세요."
                    )])
                }
                let cookie = try await ensureCookie(base: base, pin: pin, force: true)
                req.setValue(cookie, forHTTPHeaderField: "Cookie")
            }
            req.httpBody = body
            let (data, resp) = try await URLSession.shared.data(for: req)
            let code = (resp as? HTTPURLResponse)?.statusCode ?? 0
            if code == 401 && attempt == 0 {
                gatewayCookie = nil
                continue
            }
            let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
            if (200...299).contains(code), let content = obj?["content"] as? String {
                let model = (obj?["model"] as? String) ?? profile
                let ms = (obj?["llm_ms"] as? Int) ?? 0
                return (content, model, ms)
            }
            let err = (obj?["error"] as? String) ?? "HTTP \(code)"
            throw NSError(domain: "CMGateway", code: code, userInfo: [NSLocalizedDescriptionKey: MacL10n.tr("Vision relay error: \(err)", "비전 중계 오류: \(err)")])
        }
        throw NSError(domain: "CMGateway", code: 401, userInfo: [NSLocalizedDescriptionKey: MacL10n.tr("PIN session expired", "PIN 인증 만료")])
    }

    private func bridgeSnapshot(_ br: ViewerBridgeEndpoint) async throws -> Data {
        var req = URLRequest(url: URL(string: "http://127.0.0.1:\(br.port)/snapshot.jpg")!)
        req.timeoutInterval = 5
        req.setValue(br.token, forHTTPHeaderField: "X-Bridge-Token")
        let (data, resp) = try await URLSession.shared.data(for: req)
        guard (resp as? HTTPURLResponse)?.statusCode == 200, !data.isEmpty else {
            throw NSError(domain: "CMBridge", code: -1, userInfo: [NSLocalizedDescriptionKey: MacL10n.tr("Failed to fetch viewer snapshot", "뷰어 스냅샷 수신 실패")])
        }
        return data
    }

    private func bridgeAction(_ br: ViewerBridgeEndpoint, act: MacAiAction) async throws -> String {
        var req = URLRequest(url: URL(string: "http://127.0.0.1:\(br.port)/action")!)
        req.httpMethod = "POST"
        req.timeoutInterval = 5
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.setValue(br.token, forHTTPHeaderField: "X-Bridge-Token")
        req.httpBody = try JSONSerialization.data(withJSONObject: [
            "action": act.action,
            "x": act.x ?? 0.5,
            "y": act.y ?? 0.5,
            "text": act.text ?? "",
            "key": act.key ?? "",
            "delta": act.delta ?? 0,
            "thought": act.thought ?? act.reason ?? "",
            "message": act.reply ?? act.message ?? "",
        ])
        let (data, resp) = try await URLSession.shared.data(for: req)
        let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
        guard (resp as? HTTPURLResponse)?.statusCode == 200 else {
            throw NSError(domain: "CMBridge", code: -1, userInfo: [NSLocalizedDescriptionKey: (obj?["error"] as? String) ?? MacL10n.tr("Viewer action failed", "뷰어 실행 실패")])
        }
        return (obj?["summary"] as? String) ?? act.action
    }

    private func bridgePost(_ br: ViewerBridgeEndpoint, path: String, body: [String: Any]) async {
        guard let url = URL(string: "http://127.0.0.1:\(br.port)\(path)") else { return }
        var req = URLRequest(url: url)
        req.httpMethod = "POST"
        req.timeoutInterval = 1
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.setValue(br.token, forHTTPHeaderField: "X-Bridge-Token")
        req.httpBody = try? JSONSerialization.data(withJSONObject: body)
        _ = try? await URLSession.shared.data(for: req)
    }
}

// MARK: - Window Configurator (Exclude AI Window from Screen Capture + Floating)

struct WindowAccessor: NSViewRepresentable {
    let alwaysOnTop: Bool
    func makeNSView(context: Context) -> NSView {
        let v = NSView()
        DispatchQueue.main.async {
            if let win = v.window {
                // Exclude this AI HUD from macOS screencapture so AI never clicks its own window!
                win.sharingType = .none
                win.level = alwaysOnTop ? .floating : .normal
                win.collectionBehavior.insert(.canJoinAllSpaces)
            }
        }
        return v
    }
    func updateNSView(_ nsView: NSView, context: Context) {
        DispatchQueue.main.async {
            if let win = nsView.window {
                win.sharingType = .none
                win.level = alwaysOnTop ? .floating : .normal
            }
        }
    }
}

// MARK: - SwiftUI Interface

struct ContentView: View {
    @ObservedObject var ai: MacAiOrchestrator
    @State private var showSettings = false
    @State private var editUrl = ""
    @State private var editPin = ""
    @State private var editLanguage: MacAppLanguage = MacL10n.setting

    var body: some View {
        let _ = ai.language
        VStack(spacing: 0) {
            // Header
            HStack(spacing: 8) {
                Circle()
                    .fill(ai.isRunning ? Color.cyan : Color.green)
                    .frame(width: 9, height: 9)
                Text("Computer Mirror AI")
                    .font(.headline)
                Spacer()
                Button(MacL10n.tr("New Chat", "새 대화")) {
                    ai.resetConversation()
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
                Toggle(MacL10n.tr("Pin Top", "위 고정"), isOn: $ai.alwaysOnTop)
                    .toggleStyle(.checkbox)
                    .font(.caption)
                Button(MacL10n.tr("Settings", "설정")) {
                    editUrl = ai.gatewayUrl
                    editPin = ""
                    editLanguage = ai.language
                    showSettings = true
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 10)
            .background(.bar)

            Divider()

            // Target & Engine Controls
            VStack(spacing: 8) {
                HStack(spacing: 6) {
                    Picker(MacL10n.tr("Target", "대상"), selection: $ai.mode) {
                        Text(MacL10n.tr("🖥️ This Mac (Local)", "🖥️ 내 Mac (로컬)")).tag(MacAiTargetMode.localMac)
                        if let br = ai.viewerBridge {
                            Text(MacL10n.tr("🔗 Viewer · \(br.hostName)", "🔗 뷰어 · \(br.hostName)")).tag(MacAiTargetMode.viewerBridge)
                        } else {
                            Text(MacL10n.tr("🔗 Linked Viewer (None)", "🔗 연결된 뷰어 (없음)")).tag(MacAiTargetMode.viewerBridge)
                        }
                    }
                    .labelsHidden()
                    Button {
                        Task { await ai.refreshViewerBridge() }
                    } label: {
                        Image(systemName: "arrow.clockwise")
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                }

                HStack(spacing: 6) {
                    Picker(MacL10n.tr("Engine", "엔진"), selection: $ai.profile) {
                        ForEach(MacAiProfile.allCases) { p in
                            Text(p.label).tag(p)
                        }
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()

                    Button(ai.dryRun ? MacL10n.tr("Dry-Run", "미리보기") : "LIVE") {
                        ai.dryRun.toggle()
                    }
                    .buttonStyle(.bordered)
                    .tint(ai.dryRun ? .orange : .green)
                    .controlSize(.small)
                }
            }
            .padding(12)

            // Voice & STOP Hero
            VStack(spacing: 8) {
                HStack(spacing: 8) {
                    Button {
                        ai.toggleVoice()
                    } label: {
                        Label(
                            !ai.voiceArmed
                                ? (ai.continuousMode
                                    ? MacL10n.tr("Start Continuous Voice", "연속 대화 켜기")
                                    : MacL10n.tr("Speak Once", "1회 말하기"))
                                : (ai.isSpeaking
                                    ? MacL10n.tr("🔊 Speaking", "🔊 말하는 중")
                                    : (ai.isRunning
                                        ? MacL10n.tr("⚙️ Running", "⚙️ 실행 중")
                                        : MacL10n.tr("🎙️ Listening (Stop)", "🎙️ 계속 듣는 중 (끄기)"))),
                            systemImage: ai.voiceArmed ? "waveform.circle.fill" : "mic.fill"
                        )
                        .frame(maxWidth: .infinity, minHeight: 34)
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(ai.voiceArmed ? (ai.isSpeaking || ai.isRunning ? .orange : .green) : .accentColor)

                    Button("■ STOP") {
                        ai.stopImmediately()
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(.red)
                    .frame(minHeight: 34)
                    .keyboardShortcut(.escape, modifiers: [])
                }

                HStack(spacing: 8) {
                    Toggle(MacL10n.tr("Continuous", "연속 듣기"), isOn: $ai.continuousMode)
                        .toggleStyle(.checkbox)
                        .font(.caption)
                    Spacer()
                    Button(MacL10n.tr("🔊 Test Voice", "🔊 소리 테스트")) {
                        ai.speakText(MacL10n.tr(
                            "Computer Mirror AI voice output is working normally.",
                            "컴퓨터 미러 에이아이 음성 출력이 정상 작동 중입니다."
                        ))
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.mini)
                    Button(ai.ttsEnabled ? MacL10n.tr("TTS On", "TTS 켜짐") : MacL10n.tr("TTS Off", "TTS 꺼짐")) {
                        ai.ttsEnabled.toggle()
                    }
                    .buttonStyle(.borderless)
                    .font(.caption2)
                }

                Text(ai.voice.isListening && !ai.voice.transcript.isEmpty ? "🎙️ \(ai.voice.transcript)" : ai.statusText)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .lineLimit(2)

                HStack(spacing: 6) {
                    ForEach([
                        (
                            MacL10n.tr("Describe Screen", "화면 설명"),
                            MacL10n.tr("Describe what is currently visible on the screen in one sentence.", "현재 화면에 무엇이 보이는지 한 문장으로 설명해줘")
                        ),
                        (
                            MacL10n.tr("New Tab", "새 탭"),
                            MacL10n.tr("Open a new tab in the browser.", "브라우저에서 새 탭을 열어줘")
                        ),
                        (
                            MacL10n.tr("Scroll", "스크롤"),
                            MacL10n.tr("Scroll down on the screen.", "화면을 아래로 스크롤해줘")
                        ),
                    ], id: \.0) { label, cmd in
                        Button(label) { ai.runTask(cmd) }
                            .buttonStyle(.bordered)
                            .controlSize(.mini)
                    }
                    Spacer()
                }
            }
            .padding(.horizontal, 12)
            .padding(.bottom, 10)

            Divider()

            // Logs
            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 6) {
                        if ai.logs.isEmpty {
                            Text(MacL10n.tr(
                                "Control this Mac directly or click the ✨ AI button (Ctrl+Shift+I) in Computer Mirror Viewer to control a remote PC by voice.",
                                "내 Mac 화면을 직접 조종하거나, Computer Mirror Viewer의 ✨ AI 버튼(Ctrl+Shift+I)으로 원격 PC를 말로 조종하세요."
                            ))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .padding(.vertical, 24)
                                .frame(maxWidth: .infinity)
                        } else {
                            ForEach(ai.logs) { item in
                                VStack(alignment: .leading, spacing: 3) {
                                    HStack {
                                        Text(item.badge)
                                            .font(.caption2.bold())
                                            .foregroundStyle(item.isError ? .red : (item.isDone ? .green : .accentColor))
                                        Spacer()
                                        Text(item.meta)
                                            .font(.caption2.monospacedDigit())
                                            .foregroundStyle(.secondary)
                                    }
                                    Text(item.detail)
                                        .font(.callout)
                                        .textSelection(.enabled)
                                }
                                .padding(8)
                                .background(Color(nsColor: .controlBackgroundColor))
                                .clipShape(RoundedRectangle(cornerRadius: 8))
                                .id(item.id)
                            }
                        }
                    }
                    .padding(12)
                }
                .onChange(of: ai.logs.count) { _ in
                    if let last = ai.logs.last { proxy.scrollTo(last.id, anchor: .bottom) }
                }
            }

            Divider()

            // Text Command Input
            HStack(spacing: 8) {
                TextField(MacL10n.tr("Type command and press Enter…", "명령 입력 후 Enter…"), text: $ai.inputText)
                    .textFieldStyle(.roundedBorder)
                    .onSubmit { ai.runTask(ai.inputText) }
                Button(MacL10n.tr("Run", "실행")) { ai.runTask(ai.inputText) }
                    .buttonStyle(.borderedProminent)
                    .disabled(ai.inputText.trimmingCharacters(in: .whitespaces).isEmpty)
            }
            .padding(10)
        }
        .frame(minWidth: 370, idealWidth: 410, minHeight: 540, idealHeight: 680)
        .background(WindowAccessor(alwaysOnTop: ai.alwaysOnTop))
        .sheet(isPresented: $showSettings) {
            VStack(alignment: .leading, spacing: 12) {
                Text(MacL10n.tr("AI Gateway & Language Settings", "AI 게이트웨이 & 언어 설정")).font(.headline)
                Picker(MacL10n.tr("Language / 언어", "언어 (Language)"), selection: $editLanguage) {
                    ForEach(MacAppLanguage.allCases) { lang in
                        Text(lang.label).tag(lang)
                    }
                }
                Text(MacL10n.tr(
                    "Same-account private VPN devices auto-authenticate without a PIN (PIN is optional for external access).",
                    "본인 사설 VPN 계정 기기에서는 PIN 없이 자동 인증됩니다. (외부 접속 시에만 선택 입력)"
                ))
                    .font(.caption).foregroundStyle(.secondary)
                TextField(MacL10n.tr("Gateway URL", "게이트웨이 URL"), text: $editUrl).textFieldStyle(.roundedBorder)
                SecureField(MacL10n.tr("6-digit PIN (optional)", "6자리 PIN (선택 · 기본 불필요)"), text: $editPin).textFieldStyle(.roundedBorder)
                HStack {
                    Spacer()
                    Button(MacL10n.tr("Cancel", "취소")) { showSettings = false }
                    Button(MacL10n.tr("Save", "저장")) {
                        ai.saveSettings(url: editUrl, newPin: editPin, newLanguage: editLanguage)
                        showSettings = false
                    }
                    .buttonStyle(.borderedProminent)
                }
            }
            .padding(18)
            .frame(width: 360)
        }
    }
}

@main
struct ComputerMirrorAIApp: App {
    @StateObject private var ai: MacAiOrchestrator

    init() {
        let attach = CommandLine.arguments.contains("--attach-viewer")
        _ai = StateObject(wrappedValue: MacAiOrchestrator(attachViewer: attach))
    }

    var body: some Scene {
        WindowGroup("Computer Mirror AI") {
            ContentView(ai: ai)
        }
        .defaultSize(width: 410, height: 680)
    }
}
