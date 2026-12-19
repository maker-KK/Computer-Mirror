import AppKit
import AVFoundation
import Carbon.HIToolbox
import CoreGraphics
import Security
import Speech
import SwiftUI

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
        case .smart: return "🧠 스마트"
        case .fast: return "⚡ 초고속"
        case .accurate: return "🎯 정밀"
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

    private let recognizer = SFSpeechRecognizer(locale: Locale(identifier: "ko-KR"))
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
                    self.transcript = "음성 인식 권한을 시스템 설정 > 개인정보 보호에서 허용해 주세요."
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
            transcript = "마이크 시작 실패: \(error.localizedDescription)"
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
                        self.scheduleSilenceTimer(seconds: 1.2, commitIfEmpty: false)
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

// MARK: - Native macOS Local Screen Capture & CGEvent Input

enum MacLocalDesktop {
    static func captureJpeg(maxWidth: Int = 1280) throws -> Data {
        let tmp = URL(fileURLWithPath: NSTemporaryDirectory()).appendingPathComponent("cm-mac-ai-cap.jpg")
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/usr/sbin/screencapture")
        proc.arguments = ["-x", "-t", "jpg", tmp.path]
        try proc.run()
        proc.waitUntilExit()
        guard proc.terminationStatus == 0 else {
            throw NSError(domain: "MacCapture", code: Int(proc.terminationStatus), userInfo: [NSLocalizedDescriptionKey: "macOS 화면 녹화 권한을 확인해 주세요 (시스템 설정 > 개인정보 보호 > 화면 녹화)."])
        }
        let sips = Process()
        sips.executableURL = URL(fileURLWithPath: "/usr/bin/sips")
        sips.arguments = ["-Z", "\(maxWidth)", tmp.path]
        sips.standardOutput = Pipe()
        sips.standardError = Pipe()
        try? sips.run()
        sips.waitUntilExit()
        return try Data(contentsOf: tmp)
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
            return String(format: "이동 (%.2f, %.2f)", act.x ?? 0.5, act.y ?? 0.5)

        case "click":
            CGEvent(mouseEventSource: src, mouseType: .mouseMoved, mouseCursorPosition: px, mouseButton: .left)?.post(tap: .cghidEventTap)
            usleep(20_000)
            CGEvent(mouseEventSource: src, mouseType: .leftMouseDown, mouseCursorPosition: px, mouseButton: .left)?.post(tap: .cghidEventTap)
            usleep(25_000)
            CGEvent(mouseEventSource: src, mouseType: .leftMouseUp, mouseCursorPosition: px, mouseButton: .left)?.post(tap: .cghidEventTap)
            return String(format: "클릭 (%.2f, %.2f)", act.x ?? 0.5, act.y ?? 0.5)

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
            return String(format: "더블클릭 (%.2f, %.2f)", act.x ?? 0.5, act.y ?? 0.5)

        case "right_click":
            CGEvent(mouseEventSource: src, mouseType: .rightMouseDown, mouseCursorPosition: px, mouseButton: .right)?.post(tap: .cghidEventTap)
            usleep(25_000)
            CGEvent(mouseEventSource: src, mouseType: .rightMouseUp, mouseCursorPosition: px, mouseButton: .right)?.post(tap: .cghidEventTap)
            return String(format: "우클릭 (%.2f, %.2f)", act.x ?? 0.5, act.y ?? 0.5)

        case "scroll":
            let delta = Int32((act.delta ?? -240) / 30)
            CGEvent(mouseEventSource: src, mouseType: .mouseMoved, mouseCursorPosition: px, mouseButton: .left)?.post(tap: .cghidEventTap)
            CGEvent(scrollWheelEvent2Source: src, units: .line, wheelCount: 1, wheel1: delta, wheel2: 0, wheel3: 0)?.post(tap: .cghidEventTap)
            return "스크롤 (\(delta))"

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
            return "입력: \(text.replacingOccurrences(of: "\n", with: "↵"))"

        case "key", "hotkey", "press":
            let chord = (act.key ?? "").lowercased()
            sendChord(src: src, chord: chord)
            return "단축키: \(chord)"

        case "wait":
            usleep(500_000)
            return "대기"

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
    @Published var mode: MacAiTargetMode = .localMac
    @Published var profile: MacAiProfile = .smart
    @Published var dryRun = false
    @Published var ttsEnabled = true
    @Published var continuousMode = true
    @Published var voiceArmed = false
    @Published var isSpeaking = false
    @Published var alwaysOnTop = true
    @Published var isRunning = false
    @Published var statusText = "연속 대화 켜기를 한 번 누르면 말→실행→음성보고→재대기가 자동으로 이어집니다"
    @Published var inputText = ""
    @Published var logs: [MacStepLog] = []
    @Published var viewerBridge: ViewerBridgeEndpoint?
    @Published var gatewayUrl: String = UserDefaults.standard.string(forKey: "cm_mac_gw_url") ?? ""
    @Published var hasPin: Bool = !(MacKeychain.get(MacKeychain.pinAccount) ?? "").isEmpty

    let voice = MacVoiceRecognizer()
    private var activeTask: Task<Void, Never>?
    private var gatewayCookie: String?
    private var conversation: [[String: String]] = []
    private let synthesizer = AVSpeechSynthesizer()

    func resetConversation() {
        conversation.removeAll()
        logs.removeAll()
        statusText = "새 대화가 시작되었습니다."
    }

    init(attachViewer: Bool) {
        super.init()
        synthesizer.delegate = self
        Task {
            await refreshViewerBridge()
            if attachViewer && viewerBridge != nil {
                mode = .viewerBridge
                statusText = "연결된 Computer Mirror 뷰어와 연동됨"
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
        let compact = text.replacingOccurrences(of: " ", with: "")
        if ["마이크꺼", "음성꺼", "그만들어", "대기해"].contains(compact) {
            voiceArmed = false
            voice.cancel()
            speakKo("마이크를 껐습니다.")
            return
        }
        if ["멈춰", "스톱", "정지", "그만"].contains(compact) {
            stopImmediately()
            return
        }
        runTask(text)
    }

    func saveSettings(url: String, newPin: String) {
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
        statusText = "설정이 저장되었습니다."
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
                statusText = "마이크 꺼짐"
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
        statusText = "실행 중: \(task)"
        logs.append(MacStepLog(step: logs.count + 1, badge: "명령", detail: task, meta: profile.label, isError: false, isDone: false))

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
        statusText = "즉시 정지 완료 (모든 입력 해제)"
        logs.append(MacStepLog(step: logs.count + 1, badge: "STOP", detail: "긴급 정지 및 모든 키 해제", meta: "", isError: true, isDone: false))
    }

    func speakKo(_ text: String) {
        guard ttsEnabled, !text.isEmpty else {
            rearmContinuousMicIfNeeded()
            return
        }
        voice.cancel()
        synthesizer.stopSpeaking(at: .immediate)
        isSpeaking = true
        let u = AVSpeechUtterance(string: text)
        u.voice = AVSpeechSynthesisVoice(language: "ko-KR")
        u.rate = 0.52
        synthesizer.speak(u)
    }

    private func executeLoop(task: String, targetMode: MacAiTargetMode, profile: MacAiProfile, dryRun: Bool) async {
        let pin = MacKeychain.get(MacKeychain.pinAccount) ?? ""

        let maxSteps = dryRun ? 1 : 12
        var history = ""

        for step in 1...maxSteps {
            if Task.isCancelled { return }
            do {
                let (jpg, targetOS): (Data, String)
                if targetMode == .viewerBridge {
                    await refreshViewerBridge()
                    guard let br = viewerBridge else {
                        throw NSError(domain: "CMBridge", code: -1, userInfo: [NSLocalizedDescriptionKey: "연결된 Computer Mirror 뷰어를 찾지 못했습니다."])
                    }
                    jpg = try await bridgeSnapshot(br)
                    targetOS = br.hostOS
                } else {
                    jpg = try await Task.detached { try MacLocalDesktop.captureJpeg(maxWidth: 1280) }.value
                    targetOS = "macOS"
                }

                let sys = systemPrompt(for: targetOS)
                let usr = history.isEmpty
                    ? "목표: \(task)\n현재 화면을 보고 다음 1단계 행동을 JSON으로 반환하세요."
                    : "목표: \(task)\n이전 진행:\n\(history)\n현재 화면을 보고 다음 1단계 행동을 JSON으로 반환하세요."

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
                    logs.append(MacStepLog(step: step, badge: "미리보기", detail: "[\(act.action)] \(desc)", meta: meta, isError: false, isDone: true))
                    statusText = "미리보기: \(desc)"
                    return
                }

                if act.action.lowercased() == "done" || act.action.lowercased() == "finish" {
                    let reply = act.reply ?? act.message ?? act.thought ?? "작업을 완료했습니다."
                    logs.append(MacStepLog(step: step, badge: "완료", detail: reply, meta: meta, isError: false, isDone: true))
                    statusText = "완료 · \(reply)"
                    conversation.append(["role": "user", "content": task])
                    conversation.append(["role": "assistant", "content": reply])
                    if conversation.count > 12 { conversation.removeFirst(conversation.count - 12) }
                    speakKo(reply)
                    return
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
                try? await Task.sleep(nanoseconds: 420_000_000)
            } catch {
                logs.append(MacStepLog(step: step, badge: "오류", detail: error.localizedDescription, meta: "", isError: true, isDone: false))
                statusText = "오류: \(error.localizedDescription)"
                return
            }
        }
    }

    private func systemPrompt(for os: String) -> String {
        let isMac = os.lowercased().contains("mac")
        let hint = isMac
            ? "대상 OS는 macOS입니다. 단축키 ctrl+space(Spotlight), ctrl+l(주소창), ctrl+t(새 탭), ctrl+w(닫기)를 우선 사용하세요."
            : "대상 OS는 Windows입니다. 단축키 win, win+r, ctrl+l, ctrl+t, alt+tab을 우선 사용하세요."
        return """
        당신은 데스크탑 화면을 보고 사용자의 음성/텍스트 지시를 실행하는 Computer Mirror AI 에이전트입니다.
        반드시 JSON 객체 하나만 출력하세요 (마크다운 금지).
        \(hint)
        허용 action: click, double_click, right_click, type, key, scroll, wait, done
        예: {"action":"click","x":0.5,"y":0.5,"thought":"버튼 클릭"} 또는 {"action":"done","reply":"한국어 1문장 완료 보고"}
        화면 설명 질문이거나 목표가 완료되면 즉시 "done"으로 답하세요.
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
            throw NSError(domain: "CMGateway", code: -1, userInfo: [NSLocalizedDescriptionKey: "게이트웨이 URL은 HTTPS여야 합니다."])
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
            throw NSError(domain: "CMGateway", code: code, userInfo: [NSLocalizedDescriptionKey: "6자리 PIN 로그인 실패 (HTTP \(code))"])
        }
        gatewayCookie = pair
        return pair
    }

    private func callVisionStep(pin: String, sys: String, history: [[String: String]], usr: String, imageB64: String, profile: String) async throws -> (String, String, Int) {
        let base = gatewayUrl.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        guard let url = URL(string: "\(base)/api/vision/step"), url.scheme == "https" else {
            throw NSError(domain: "CMGateway", code: -1, userInfo: [NSLocalizedDescriptionKey: "게이트웨이 URL 오류"])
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
                    throw NSError(domain: "CMGateway", code: 401, userInfo: [NSLocalizedDescriptionKey: "Tailscale 자동 인증 실패 · Tailscale 로그인을 확인하거나 PIN을 입력해 주세요."])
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
            throw NSError(domain: "CMGateway", code: code, userInfo: [NSLocalizedDescriptionKey: "비전 중계 오류: \(err)"])
        }
        throw NSError(domain: "CMGateway", code: 401, userInfo: [NSLocalizedDescriptionKey: "PIN 인증 만료"])
    }

    private func bridgeSnapshot(_ br: ViewerBridgeEndpoint) async throws -> Data {
        var req = URLRequest(url: URL(string: "http://127.0.0.1:\(br.port)/snapshot.jpg")!)
        req.timeoutInterval = 5
        req.setValue(br.token, forHTTPHeaderField: "X-Bridge-Token")
        let (data, resp) = try await URLSession.shared.data(for: req)
        guard (resp as? HTTPURLResponse)?.statusCode == 200, !data.isEmpty else {
            throw NSError(domain: "CMBridge", code: -1, userInfo: [NSLocalizedDescriptionKey: "뷰어 스냅샷 수신 실패"])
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
            throw NSError(domain: "CMBridge", code: -1, userInfo: [NSLocalizedDescriptionKey: (obj?["error"] as? String) ?? "뷰어 실행 실패"])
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

    var body: some View {
        VStack(spacing: 0) {
            // Header
            HStack(spacing: 8) {
                Circle()
                    .fill(ai.isRunning ? Color.cyan : Color.green)
                    .frame(width: 9, height: 9)
                Text("Computer Mirror AI")
                    .font(.headline)
                Spacer()
                Button("새 대화") {
                    ai.resetConversation()
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
                Toggle("위 고정", isOn: $ai.alwaysOnTop)
                    .toggleStyle(.checkbox)
                    .font(.caption)
                Button("설정") {
                    editUrl = ai.gatewayUrl
                    editPin = ""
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
                    Picker("대상", selection: $ai.mode) {
                        Text("🖥️ 내 Mac (로컬)").tag(MacAiTargetMode.localMac)
                        if let br = ai.viewerBridge {
                            Text("🔗 뷰어 · \(br.hostName)").tag(MacAiTargetMode.viewerBridge)
                        } else {
                            Text("🔗 연결된 뷰어 (없음)").tag(MacAiTargetMode.viewerBridge)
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
                    Picker("엔진", selection: $ai.profile) {
                        ForEach(MacAiProfile.allCases) { p in
                            Text(p.label).tag(p)
                        }
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()

                    Button(ai.dryRun ? "미리보기" : "LIVE") {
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
                                ? (ai.continuousMode ? "연속 대화 켜기" : "1회 말하기")
                                : (ai.isSpeaking ? "🔊 말하는 중" : (ai.isRunning ? "⚙️ 실행 중" : "🎙️ 계속 듣는 중 (끄기)")),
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
                    Toggle("연속 듣기", isOn: $ai.continuousMode)
                        .toggleStyle(.checkbox)
                        .font(.caption)
                    Spacer()
                    Button("🔊 소리 테스트") {
                        ai.speakKo("컴퓨터 미러 에이아이 음성 출력이 정상 작동 중입니다.")
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.mini)
                    Button(ai.ttsEnabled ? "TTS 켜짐" : "TTS 꺼짐") {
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
                        ("화면 설명", "현재 화면에 무엇이 보이는지 한 문장으로 설명해줘"),
                        ("새 탭", "브라우저에서 새 탭을 열어줘"),
                        ("스크롤", "화면을 아래로 스크롤해줘"),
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
                            Text("내 Mac 화면을 직접 조종하거나, Computer Mirror Viewer의 ✨ AI 버튼(Ctrl+Shift+I)으로 원격 PC를 말로 조종하세요.")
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
                TextField("명령 입력 후 Enter…", text: $ai.inputText)
                    .textFieldStyle(.roundedBorder)
                    .onSubmit { ai.runTask(ai.inputText) }
                Button("실행") { ai.runTask(ai.inputText) }
                    .buttonStyle(.borderedProminent)
                    .disabled(ai.inputText.trimmingCharacters(in: .whitespaces).isEmpty)
            }
            .padding(10)
        }
        .frame(minWidth: 370, idealWidth: 410, minHeight: 540, idealHeight: 680)
        .background(WindowAccessor(alwaysOnTop: ai.alwaysOnTop))
        .sheet(isPresented: $showSettings) {
            VStack(alignment: .leading, spacing: 12) {
                Text("Surface AI 게이트웨이 설정").font(.headline)
                Text("본인 Tailscale 계정 기기에서는 PIN 없이 자동 인증됩니다. (외부 접속 시에만 선택 입력)")
                    .font(.caption).foregroundStyle(.secondary)
                TextField("게이트웨이 URL", text: $editUrl).textFieldStyle(.roundedBorder)
                SecureField("6자리 PIN (선택 · 기본 불필요)", text: $editPin).textFieldStyle(.roundedBorder)
                HStack {
                    Spacer()
                    Button("취소") { showSettings = false }
                    Button("저장") {
                        ai.saveSettings(url: editUrl, newPin: editPin)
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
