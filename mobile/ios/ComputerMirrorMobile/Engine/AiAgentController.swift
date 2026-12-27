import AVFoundation
import CoreGraphics
import Foundation
import Observation
import UIKit

enum AiEngineMode: String, CaseIterable, Identifiable {
    case native
    case deskdive

    var id: String { rawValue }

    var label: String {
        switch self {
        case .native: return "CM-Native"
        case .deskdive: return "DeskDive"
        }
    }
}

enum VoiceCompanionPhase: Equatable {
    case idle
    case listening
    case executing
    case speaking
}

struct AiStepLog: Identifiable {
    let id = UUID()
    let step: Int
    let action: String
    let detail: String
    let isError: Bool
    let timestamp = Date()
}

struct AiParsedAction: Equatable {
    var action: String
    var x: Double?
    var y: Double?
    var text: String?
    var key: String?
    var delta: Double?
    var reason: String?
    var reply: String?
}

private final class SpeechDelegateProxy: NSObject, AVSpeechSynthesizerDelegate {
    var onFinished: (() -> Void)?

    func speechSynthesizer(_ synthesizer: AVSpeechSynthesizer, didFinish utterance: AVSpeechUtterance) {
        DispatchQueue.main.async { [weak self] in
            self?.onFinished?()
        }
    }

    func speechSynthesizer(_ synthesizer: AVSpeechSynthesizer, didCancel utterance: AVSpeechUtterance) {
        DispatchQueue.main.async { [weak self] in
            self?.onFinished?()
        }
    }
}

@Observable
final class AiAgentController {
    var engine: AiEngineMode = .native
    /// Default is LIVE auto-execute. Toggle to Dry-Run only when previewing without input.
    var dryRun = false
    var prompt = ""
    var isRunning = false
    var isSpeaking = false
    /// When true, automatically re-arms the microphone 300ms after TTS completion (echo-safe).
    var isContinuousArmed = false
    var statusText = ""
    var lastUserUtterance = ""
    var lastAiReply = ""
    var currentStepNumber = 0
    var maxStepCount = 12
    var overlayTarget: CGPoint?
    var overlayLabel: String?
    var logs: [AiStepLog] = []

    @ObservationIgnored private var activeTask: Task<Void, Never>?
    @ObservationIgnored private var gatewaySessionCookie: String?
    @ObservationIgnored private let speechSynthesizer = AVSpeechSynthesizer()
    @ObservationIgnored private let speechDelegate = SpeechDelegateProxy()
    @ObservationIgnored private var suppressNextRearm = false
    @ObservationIgnored private var pendingRearmWorkItem: DispatchWorkItem?
    @ObservationIgnored private var rearmHandler: (() -> Void)?

    init() {
        speechSynthesizer.delegate = speechDelegate
        speechDelegate.onFinished = { [weak self] in
            self?.handleSpeechDidFinish()
        }
    }

    func phase(isRecording: Bool) -> VoiceCompanionPhase {
        if isRunning { return .executing }
        if isRecording { return .listening }
        if isSpeaking { return .speaking }
        return .idle
    }

    static func systemPrompt(for hostOS: HostOS, isKorean: Bool = L10n.isKorean) -> String {
        if isKorean {
            let osHint: String
            switch hostOS {
            case .macos:
                osHint = """
                대상 OS는 macOS입니다. 중요: Computer Mirror 프로토콜에서 "ctrl" 키가 macOS의 Command(⌘)로 자동 매핑됩니다!
                따라서 픽셀 클릭보다 단축키를 우선 사용하세요:
                - 앱 실행: {"action":"key","key":"ctrl+space"} (Spotlight) -> 다음 스텝에서 {"action":"type","text":"Chrome\\n"}
                - 브라우저 주소창: {"action":"key","key":"ctrl+l"} -> {"action":"type","text":"https://naver.com\\n"}
                - 새 탭: "ctrl+t", 탭 닫기: "ctrl+w", 창 전환: "ctrl+tab", 복사/붙여넣기: "ctrl+c"/"ctrl+v"
                """
            case .windows:
                osHint = """
                대상 OS는 Windows입니다. 픽셀 클릭보다 단축키를 우선 사용하세요:
                - 앱 실행: {"action":"key","key":"win"} 또는 {"action":"key","key":"win+r"} -> {"action":"type","text":"notepad\\n"}
                - 브라우저 주소창: {"action":"key","key":"ctrl+l"} -> {"action":"type","text":"https://naver.com\\n"}
                - 새 탭: "ctrl+t", 탭 닫기: "ctrl+w", 창 전환: "alt+tab", 앱 닫기: "alt+f4", 바탕화면: "win+d"
                """
            case .linux:
                osHint = """
                대상 OS는 Ubuntu Linux입니다. 브라우저 주소창 "ctrl+l", 새 탭 "ctrl+t", 탭 닫기 "ctrl+w", 창 전환 "alt+tab" 등 단축키를 우선 활용하세요.
                """
            }

            return """
            당신은 원격 PC 화면을 보고 사용자의 음성/텍스트 지시를 즉시 실행하는 Computer Mirror 모바일 AI 에이전트입니다.
            반드시 JSON 객체 하나만 출력하세요 (마크다운/설명 금지).
            \(osHint)
            허용 action:
            - "click": {"action":"click","x":0.5,"y":0.5,"reason":"..."}
            - "double_click": {"action":"double_click","x":0.5,"y":0.5,"reason":"..."}
            - "right_click": {"action":"right_click","x":0.5,"y":0.5,"reason":"..."}
            - "type": {"action":"type","text":"입력할 텍스트(엔터 포함 시 \\n)","reason":"..."}
            - "key": {"action":"key","key":"ctrl+space|ctrl+l|ctrl+t|ctrl+w|win+r|alt+tab|enter|esc","reason":"..."}
            - "scroll": {"action":"scroll","x":0.5,"y":0.5,"delta":-360,"reason":"..."}
            - "wait": {"action":"wait","reason":"..."}
            - "done": {"action":"done","reply":"한국어로 1문장 간결한 완료 보고"}
            좌표 x, y는 왼쪽 위 (0.0, 0.0) ~ 오른쪽 아래 (1.0, 1.0) 정규화 비율입니다.
            목표가 달성되었거나 화면 설명 질문이라면 즉시 "done"으로 답하세요.
            """
        }

        let osHint: String
        switch hostOS {
        case .macos:
            osHint = """
            Target OS is macOS. IMPORTANT: In Computer Mirror's protocol, "ctrl" automatically maps to macOS Command (⌘)!
            Prefer keyboard shortcuts over pixel clicking:
            - Launch app: {"action":"key","key":"ctrl+space"} (Spotlight) -> next step {"action":"type","text":"Chrome\\n"}
            - Browser address bar: {"action":"key","key":"ctrl+l"} -> {"action":"type","text":"https://github.com\\n"}
            - New tab: "ctrl+t", Close tab: "ctrl+w", Switch window: "ctrl+tab", Copy/Paste: "ctrl+c"/"ctrl+v"
            """
        case .windows:
            osHint = """
            Target OS is Windows. Prefer keyboard shortcuts over pixel clicking:
            - Launch app: {"action":"key","key":"win"} or {"action":"key","key":"win+r"} -> {"action":"type","text":"notepad\\n"}
            - Browser address bar: {"action":"key","key":"ctrl+l"} -> {"action":"type","text":"https://github.com\\n"}
            - New tab: "ctrl+t", Close tab: "ctrl+w", Switch window: "alt+tab", Close app: "alt+f4", Desktop: "win+d"
            """
        case .linux:
            osHint = """
            Target OS is Ubuntu Linux. Prefer keyboard shortcuts such as "ctrl+l" (address bar), "ctrl+t" (new tab), "ctrl+w" (close tab), and "alt+tab" (switch window).
            """
        }

        return """
        You are the Computer Mirror mobile AI agent that observes a remote PC screen and executes the user's voice or text instructions immediately.
        Output ONLY a single JSON object (no markdown fences or extra commentary).
        \(osHint)
        Allowed actions:
        - "click": {"action":"click","x":0.5,"y":0.5,"reason":"..."}
        - "double_click": {"action":"double_click","x":0.5,"y":0.5,"reason":"..."}
        - "right_click": {"action":"right_click","x":0.5,"y":0.5,"reason":"..."}
        - "type": {"action":"type","text":"text to type (append \\n for Enter)","reason":"..."}
        - "key": {"action":"key","key":"ctrl+space|ctrl+l|ctrl+t|ctrl+w|win+r|alt+tab|enter|esc","reason":"..."}
        - "scroll": {"action":"scroll","x":0.5,"y":0.5,"delta":-360,"reason":"..."}
        - "wait": {"action":"wait","reason":"..."}
        - "done": {"action":"done","reply":"Concise 1-sentence completion reply in English"}
        Coordinates x, y are normalized from top-left (0.0, 0.0) to bottom-right (1.0, 1.0).
        If the goal is achieved or the user asked to describe the screen, reply immediately with "done".
        """
    }

    // MARK: - Unified Hero Voice Button & Continuous Echo-Safe Loop

    /// Single-thumb primary interaction:
    /// - Executing -> Instant <50ms STOP & disarm
    /// - Listening (with text) -> Commit spoken text immediately
    /// - Listening (silent) -> Cancel & disarm continuous loop
    /// - Speaking TTS -> Interrupt speech & listen immediately for next instruction
    /// - Idle -> Arm (continuous if enabled) & start listening
    func handleHeroVoiceTap(
        settings: AppSettings,
        session: MirrorSessionController,
        speech: SpeechRecognizer
    ) {
        if isRunning {
            stopImmediately(settings: settings, session: session, speech: speech)
            return
        }
        if speech.isRecording {
            let spoken = speech.liveTranscript.trimmingCharacters(in: .whitespacesAndNewlines)
            if !spoken.isEmpty {
                speech.stopAndCommitNow()
            } else {
                disarmContinuousVoice(
                    speech: speech,
                    status: L10n.tr("Voice standby ended.", "음성 대기를 종료했습니다.")
                )
            }
            return
        }
        if isSpeaking {
            stopSpeaking(suppressRearm: true)
            beginVoiceTurn(settings: settings, session: session, speech: speech)
            return
        }
        beginVoiceTurn(settings: settings, session: session, speech: speech)
    }

    func beginVoiceTurn(
        settings: AppSettings,
        session: MirrorSessionController,
        speech: SpeechRecognizer
    ) {
        pendingRearmWorkItem?.cancel()
        pendingRearmWorkItem = nil
        suppressNextRearm = false
        isContinuousArmed = settings.continuousVoiceMode
        rearmHandler = { [weak self] in
            guard let self, self.isContinuousArmed, !self.isRunning, !self.isSpeaking else { return }
            self.beginVoiceTurn(settings: settings, session: session, speech: speech)
        }

        speech.startListening(
            continuous: settings.continuousVoiceMode,
            silenceSeconds: 1.25,
            onPartial: { [weak self] partial in
                self?.prompt = partial
            },
            onCommit: { [weak self] finalText in
                guard let self else { return }
                if SpeechRecognizer.isVoiceStopCommand(finalText) {
                    self.disarmContinuousVoice(
                        speech: speech,
                        status: L10n.tr("Voice standby ended.", "음성 대기를 종료했습니다.")
                    )
                    if settings.hapticsEnabled {
                        UIImpactFeedbackGenerator(style: .light).impactOccurred()
                    }
                    return
                }
                self.start(promptOverride: finalText, settings: settings, session: session)
            }
        )
    }

    func disarmContinuousVoice(speech: SpeechRecognizer, status: String? = nil) {
        pendingRearmWorkItem?.cancel()
        pendingRearmWorkItem = nil
        isContinuousArmed = false
        rearmHandler = nil
        speech.cancel()
        if let status {
            statusText = status
        }
    }

    func stopSpeaking(suppressRearm: Bool = true) {
        pendingRearmWorkItem?.cancel()
        pendingRearmWorkItem = nil
        if suppressRearm {
            suppressNextRearm = true
        }
        if speechSynthesizer.isSpeaking {
            speechSynthesizer.stopSpeaking(at: .immediate)
        }
        isSpeaking = false
    }

    private func handleSpeechDidFinish() {
        isSpeaking = false
        let suppress = suppressNextRearm
        suppressNextRearm = false
        if !suppress {
            scheduleContinuousRearm(delay: 0.30)
        }
    }

    private func scheduleContinuousRearm(delay: TimeInterval) {
        pendingRearmWorkItem?.cancel()
        pendingRearmWorkItem = nil
        guard isContinuousArmed, !isRunning, !isSpeaking else { return }
        let item = DispatchWorkItem { [weak self] in
            guard let self, self.isContinuousArmed, !self.isRunning, !self.isSpeaking else { return }
            self.rearmHandler?()
        }
        pendingRearmWorkItem = item
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: item)
    }

    private func speakReply(_ text: String, enabled: Bool) {
        let clean = text.trimmingCharacters(in: .whitespacesAndNewlines)
        lastAiReply = clean
        guard enabled, !clean.isEmpty else {
            scheduleContinuousRearm(delay: 0.35)
            return
        }
        stopSpeaking(suppressRearm: true)
        suppressNextRearm = false
        isSpeaking = true
        let utterance = AVSpeechUtterance(string: String(clean.prefix(160)))
        let hasHangul = clean.unicodeScalars.contains { (0xAC00...0xD7A3).contains($0.value) }
        let voiceLang = hasHangul ? "ko-KR" : L10n.speechLocaleId
        utterance.voice = AVSpeechSynthesisVoice(language: voiceLang)
        utterance.rate = 0.52
        speechSynthesizer.speak(utterance)
    }

    func start(
        promptOverride: String? = nil,
        settings: AppSettings,
        session: MirrorSessionController
    ) {
        let candidate = (promptOverride ?? prompt).trimmingCharacters(in: .whitespacesAndNewlines)
        guard !candidate.isEmpty else { return }
        prompt = candidate
        lastUserUtterance = candidate

        if isRunning {
            activeTask?.cancel()
            activeTask = nil
            session.releaseAll()
        }
        stopSpeaking(suppressRearm: true)
        suppressNextRearm = false

        isRunning = true
        currentStepNumber = 0
        maxStepCount = dryRun ? 1 : 12
        statusText = dryRun
            ? L10n.tr("Analyzing (Dry-Run): \(candidate)", "분석 중 (Dry-Run): \(candidate)")
            : L10n.tr("Running: \(candidate)", "실행 중: \(candidate)")
        overlayTarget = nil
        overlayLabel = nil
        logs.removeAll()

        let currentEngine = engine
        let isDryRun = dryRun
        let hostOS = session.activeHost?.os ?? .windows
        activeTask = Task { [weak self] in
            guard let self else { return }
            switch currentEngine {
            case .native:
                await self.runNativeLoop(
                    task: candidate,
                    hostOS: hostOS,
                    dryRun: isDryRun,
                    settings: settings,
                    session: session
                )
            case .deskdive:
                await self.runDeskDiveGateway(task: candidate, dryRun: isDryRun, settings: settings)
            }
            await MainActor.run {
                self.isRunning = false
            }
        }
    }

    /// Instant `<50ms` kill-switch: cancels task, stops TTS & mic, disarms continuous loop, releases all host inputs.
    func stopImmediately(
        settings: AppSettings,
        session: MirrorSessionController,
        speech: SpeechRecognizer? = nil
    ) {
        pendingRearmWorkItem?.cancel()
        pendingRearmWorkItem = nil
        isContinuousArmed = false
        rearmHandler = nil
        activeTask?.cancel()
        activeTask = nil
        speech?.cancel()
        stopSpeaking(suppressRearm: true)
        session.releaseAll()
        if settings.hapticsEnabled {
            let gen = UINotificationFeedbackGenerator()
            gen.notificationOccurred(.warning)
        }
        isRunning = false
        overlayTarget = nil
        overlayLabel = "STOP"
        statusText = L10n.tr("Stopped immediately (all input released)", "즉시 정지됨 (모든 입력 해제)")
        logs.append(AiStepLog(
            step: logs.count + 1,
            action: "STOP",
            detail: L10n.tr("Emergency stop & released all keys/mouse", "긴급 정지 및 모든 키/마우스 해제"),
            isError: true
        ))

        if engine == .deskdive,
           let url = URL(string: settings.gatewayUrl.trimmingCharacters(in: CharacterSet(charactersIn: "/")) + "/api/stop") {
            var req = URLRequest(url: url)
            req.httpMethod = "POST"
            req.timeoutInterval = 2
            if let cookie = gatewaySessionCookie {
                req.setValue(cookie, forHTTPHeaderField: "Cookie")
            }
            Task.detached { _ = try? await URLSession.shared.data(for: req) }
        }
    }

    // MARK: - Track 3: Direct Native Vision Loop (Gateway PIN Relay OR Direct API Key)

    private func runNativeLoop(
        task: String,
        hostOS: HostOS,
        dryRun: Bool,
        settings: AppSettings,
        session: MirrorSessionController
    ) async {
        let directApiKey = KeychainStore.get(KeychainStore.aiApiKeyAccount)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let gatewayPin = KeychainStore.get(KeychainStore.gatewayPinAccount)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""

        let useDirectKey = !directApiKey.isEmpty
        if !useDirectKey && gatewayPin.isEmpty {
            let msg = L10n.tr(
                "Enter your 6-digit PIN once in Settings (from your PC's mobile-pin.txt).",
                "설정에서 6자리 PIN을 1번만 입력해 주세요 (PC의 mobile-pin.txt)."
            )
            await appendLog(step: 1, action: "error", detail: msg, isError: true)
            await setStatus(msg)
            await MainActor.run { self.isContinuousArmed = false }
            return
        }

        let sysPrompt = Self.systemPrompt(for: hostOS)
        let maxSteps = dryRun ? 1 : 12
        var history = ""

        for step in 1...maxSteps {
            if Task.isCancelled { return }
            await MainActor.run { self.currentStepNumber = step }

            guard let jpeg = session.captureJpegSnapshot(maxWidth: 1280, quality: 0.72) else {
                let msg = L10n.tr(
                    "Remote screen is not ready yet. Connect to a host before speaking.",
                    "아직 원격 화면이 열리지 않았습니다. 호스트 연결 후 말씀해 주세요."
                )
                await appendLog(step: step, action: "error", detail: msg, isError: true)
                await setStatus(msg)
                await MainActor.run { self.isContinuousArmed = false }
                return
            }

            let userText: String
            if L10n.isKorean {
                userText = history.isEmpty
                    ? "목표: \(task)\n현재 화면을 보고 다음 1단계 행동을 JSON으로 반환하세요."
                    : "목표: \(task)\n이전 진행:\n\(history)\n현재 화면을 보고 다음 1단계 행동을 JSON으로 반환하세요."
            } else {
                userText = history.isEmpty
                    ? "Goal: \(task)\nInspect the current screen and return the next single action as JSON."
                    : "Goal: \(task)\nPrevious steps:\n\(history)\nInspect the current screen and return the next single action as JSON."
            }

            let b64 = jpeg.base64EncodedString()

            do {
                let rawContent: String
                if useDirectKey {
                    guard let endpointURL = URL(string: settings.aiDirectEndpoint.trimmingCharacters(in: .whitespacesAndNewlines)),
                          endpointURL.scheme == "https" else {
                        throw NSError(domain: "CMVision", code: -1, userInfo: [NSLocalizedDescriptionKey: L10n.tr("AI endpoint must use HTTPS.", "AI 엔드포인트는 HTTPS여야 합니다.")])
                    }
                    let payload: [String: Any] = [
                        "model": settings.aiModel,
                        "temperature": 0.1,
                        "max_tokens": 380,
                        "reasoning_effort": "low",
                        "messages": [
                            ["role": "system", "content": sysPrompt],
                            [
                                "role": "user",
                                "content": [
                                    ["type": "text", "text": userText],
                                    ["type": "image_url", "image_url": ["url": "data:image/jpeg;base64,\(b64)"]],
                                ],
                            ],
                        ],
                    ]
                    rawContent = try await callDirectVisionEndpoint(url: endpointURL, apiKey: directApiKey, payload: payload)
                } else {
                    rawContent = try await callGatewayVisionStep(
                        gatewayBase: settings.gatewayUrl,
                        pin: gatewayPin,
                        systemPrompt: sysPrompt,
                        userPrompt: userText,
                        imageBase64: b64
                    )
                }

                if Task.isCancelled { return }
                guard let parsed = Self.parseActionJson(rawContent) else {
                    await appendLog(step: step, action: "done", detail: rawContent, isError: false)
                    await setStatus(rawContent)
                    await MainActor.run {
                        self.isRunning = false
                        self.speakReply(rawContent, enabled: settings.voiceRepliesEnabled)
                    }
                    return
                }

                if let x = parsed.x, let y = parsed.y {
                    await MainActor.run {
                        self.overlayTarget = CGPoint(x: x, y: y)
                        self.overlayLabel = parsed.action
                    }
                }

                if parsed.action == "done" || parsed.action == "finish" {
                    let msg = parsed.reply ?? parsed.reason ?? L10n.tr("Task completed.", "작업을 완료했습니다.")
                    await appendLog(step: step, action: "done", detail: msg, isError: false)
                    await setStatus(msg)
                    await MainActor.run {
                        self.isRunning = false
                        self.speakReply(msg, enabled: settings.voiceRepliesEnabled)
                    }
                    return
                }

                if dryRun {
                    let summary = Self.formatActionSummary(parsed)
                    await appendLog(step: step, action: "dry-run", detail: L10n.tr("\(summary) (no input sent)", "\(summary) (입력 미전송)"), isError: false)
                    await setStatus("Dry-Run: \(summary)")
                    return
                }

                let execResult = executeAction(parsed, on: session)
                await appendLog(step: step, action: parsed.action, detail: execResult, isError: false)
                await setStatus("[\(step)/\(maxSteps)] \(execResult)")
                history += "- Step \(step): \(parsed.action) (\(execResult))\n"
                try? await Task.sleep(nanoseconds: 700_000_000)
            } catch {
                if Task.isCancelled { return }
                await appendLog(step: step, action: "error", detail: error.localizedDescription, isError: true)
                await setStatus(L10n.tr("Error: \(error.localizedDescription)", "오류: \(error.localizedDescription)"))
                await MainActor.run { self.isContinuousArmed = false }
                return
            }
        }
        let doneMsg = L10n.tr("Stopped after completing 12 steps.", "12단계를 실행하고 종료했습니다.")
        await setStatus(doneMsg)
        await MainActor.run {
            self.isRunning = false
            self.speakReply(doneMsg, enabled: settings.voiceRepliesEnabled)
        }
    }

    private func executeAction(_ act: AiParsedAction, on session: MirrorSessionController) -> String {
        switch act.action {
        case "click":
            let x = CGFloat(act.x ?? 0.5)
            let y = CGFloat(act.y ?? 0.5)
            session.sendClick(normX: x, normY: y, button: 1, count: 1)
            return String(format: "%@ (%.2f, %.2f) %@", L10n.tr("Click", "클릭"), x, y, act.reason ?? "")
        case "double_click":
            let x = CGFloat(act.x ?? 0.5)
            let y = CGFloat(act.y ?? 0.5)
            session.sendClick(normX: x, normY: y, button: 1, count: 2)
            return String(format: "%@ (%.2f, %.2f)", L10n.tr("Double-click", "더블클릭"), x, y)
        case "right_click":
            let x = CGFloat(act.x ?? 0.5)
            let y = CGFloat(act.y ?? 0.5)
            session.sendClick(normX: x, normY: y, button: 2, count: 1)
            return String(format: "%@ (%.2f, %.2f)", L10n.tr("Right-click", "우클릭"), x, y)
        case "scroll":
            let x = CGFloat(act.x ?? 0.5)
            let y = CGFloat(act.y ?? 0.5)
            let wheel = Int16(max(min((act.delta ?? -300).rounded(), 1200), -1200))
            session.sendMouse(normX: x, normY: y, buttons: 0, wheelV: wheel)
            return "\(L10n.tr("Scroll", "스크롤")) \(wheel)"
        case "type":
            let text = act.text ?? ""
            session.sendUnicodeText(text)
            return "\(L10n.tr("Type", "입력")): \(text.replacingOccurrences(of: "\n", with: "↵"))"
        case "key", "hotkey", "press":
            let key = act.key ?? ""
            _ = session.sendKeyChord(key)
            return "\(L10n.tr("Key", "키")): \(key)"
        case "wait":
            return "\(L10n.tr("Wait", "대기")): \(act.reason ?? "")"
        default:
            return act.reply ?? act.action
        }
    }

    // MARK: - Gateway Auth & Vision Relay

    private func ensureGatewayCookie(base: String, pin: String, forceRefresh: Bool = false) async throws -> String {
        if !forceRefresh, let existing = gatewaySessionCookie, !existing.isEmpty {
            return existing
        }
        guard let loginUrl = URL(string: "\(base)/api/login"), loginUrl.scheme == "https" else {
            throw NSError(domain: "CMGateway", code: -1, userInfo: [NSLocalizedDescriptionKey: L10n.tr("Gateway URL must use HTTPS.", "게이트웨이 URL은 HTTPS여야 합니다.")])
        }
        var loginReq = URLRequest(url: loginUrl)
        loginReq.httpMethod = "POST"
        loginReq.setValue("application/json", forHTTPHeaderField: "Content-Type")
        loginReq.httpBody = try JSONSerialization.data(withJSONObject: ["pin": pin])
        loginReq.timeoutInterval = 10
        let (_, loginResp) = try await URLSession.shared.data(for: loginReq)
        guard let http = loginResp as? HTTPURLResponse, (200...299).contains(http.statusCode) else {
            let code = (loginResp as? HTTPURLResponse)?.statusCode ?? 0
            throw NSError(domain: "CMGateway", code: code, userInfo: [NSLocalizedDescriptionKey: L10n.tr("6-digit PIN login failed (HTTP \(code))", "6자리 PIN 로그인 실패 (HTTP \(code))")])
        }
        guard let setCookie = http.value(forHTTPHeaderField: "Set-Cookie"),
              let cookiePair = setCookie.components(separatedBy: ";").first else {
            throw NSError(domain: "CMGateway", code: -1, userInfo: [NSLocalizedDescriptionKey: L10n.tr("Failed to receive session cookie", "세션 쿠키 수신 실패")])
        }
        gatewaySessionCookie = cookiePair
        return cookiePair
    }

    private func callGatewayVisionStep(
        gatewayBase: String,
        pin: String,
        systemPrompt: String,
        userPrompt: String,
        imageBase64: String
    ) async throws -> String {
        let base = gatewayBase.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        guard let stepUrl = URL(string: "\(base)/api/vision/step"), stepUrl.scheme == "https" else {
            throw NSError(domain: "CMGateway", code: -1, userInfo: [NSLocalizedDescriptionKey: L10n.tr("Invalid gateway URL", "게이트웨이 URL 오류")])
        }
        let bodyData = try JSONSerialization.data(withJSONObject: [
            "system_prompt": systemPrompt,
            "user_prompt": userPrompt,
            "image_base64": imageBase64,
        ])

        for attempt in 0..<2 {
            let cookie = try await ensureGatewayCookie(base: base, pin: pin, forceRefresh: attempt == 1)
            var req = URLRequest(url: stepUrl)
            req.httpMethod = "POST"
            req.timeoutInterval = 60
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
            req.setValue(cookie, forHTTPHeaderField: "Cookie")
            req.httpBody = bodyData

            let (data, resp) = try await URLSession.shared.data(for: req)
            let code = (resp as? HTTPURLResponse)?.statusCode ?? 0
            if code == 401 && attempt == 0 {
                gatewaySessionCookie = nil
                continue
            }
            let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
            if (200...299).contains(code), let content = obj?["content"] as? String {
                return content.trimmingCharacters(in: .whitespacesAndNewlines)
            }
            let errText = (obj?["error"] as? String) ?? String(data: data, encoding: .utf8) ?? ""
            throw NSError(domain: "CMGateway", code: code, userInfo: [NSLocalizedDescriptionKey: L10n.tr("Vision relay error (\(code)): \(errText.prefix(160))", "비전 중계 오류 (\(code)): \(errText.prefix(160))")])
        }
        throw NSError(domain: "CMGateway", code: 401, userInfo: [NSLocalizedDescriptionKey: L10n.tr("PIN session expired", "PIN 인증 만료")])
    }

    // MARK: - Track 1: DeskDive Gateway Mode

    private func runDeskDiveGateway(task: String, dryRun: Bool, settings: AppSettings) async {
        let base = settings.gatewayUrl.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        guard let runUrl = URL(string: "\(base)/api/ai/run"), runUrl.scheme == "https" else {
            await appendLog(step: 1, action: "error", detail: L10n.tr("Gateway URL must use HTTPS.", "게이트웨이 URL은 HTTPS여야 합니다."), isError: true)
            await setStatus(L10n.tr("Invalid gateway URL", "게이트웨이 URL 오류"))
            await MainActor.run { self.isContinuousArmed = false }
            return
        }
        guard let pin = KeychainStore.get(KeychainStore.gatewayPinAccount), !pin.isEmpty else {
            let msg = L10n.tr(
                "Enter your 6-digit PIN in Settings (from your PC's mobile-pin.txt).",
                "설정에서 6자리 PIN을 입력해 주세요 (PC의 mobile-pin.txt)."
            )
            await appendLog(step: 1, action: "error", detail: msg, isError: true)
            await setStatus(msg)
            await MainActor.run { self.isContinuousArmed = false }
            return
        }

        do {
            let cookie = try await ensureGatewayCookie(base: base, pin: pin)
            var runReq = URLRequest(url: runUrl)
            runReq.httpMethod = "POST"
            runReq.setValue("application/json", forHTTPHeaderField: "Content-Type")
            runReq.setValue(cookie, forHTTPHeaderField: "Cookie")
            runReq.httpBody = try JSONSerialization.data(withJSONObject: [
                "prompt": task,
                "engine": "deskdive",
                "dry_run": dryRun,
            ])
            runReq.timeoutInterval = 90
            let (data, resp) = try await URLSession.shared.data(for: runReq)
            if Task.isCancelled { return }
            let statusCode = (resp as? HTTPURLResponse)?.statusCode ?? 0
            let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
            let msg = (obj?["message"] as? String) ?? (obj?["error"] as? String) ?? String(data: data, encoding: .utf8) ?? ""
            if (200...299).contains(statusCode) {
                await appendLog(step: 1, action: "deskdive", detail: msg, isError: false)
                await setStatus(msg)
                await MainActor.run {
                    self.isRunning = false
                    self.speakReply(msg, enabled: settings.voiceRepliesEnabled)
                }
            } else {
                await appendLog(step: 1, action: "error", detail: "HTTP \(statusCode): \(msg)", isError: true)
                await setStatus(L10n.tr("DeskDive error (\(statusCode))", "DeskDive 오류 (\(statusCode))"))
                await MainActor.run { self.isContinuousArmed = false }
            }
        } catch {
            if Task.isCancelled { return }
            await appendLog(step: 1, action: "error", detail: error.localizedDescription, isError: true)
            await setStatus(L10n.tr("Gateway error: \(error.localizedDescription)", "게이트웨이 오류: \(error.localizedDescription)"))
            await MainActor.run { self.isContinuousArmed = false }
        }
    }

    private func callDirectVisionEndpoint(url: URL, apiKey: String, payload: [String: Any]) async throws -> String {
        var req = URLRequest(url: url)
        req.httpMethod = "POST"
        req.timeoutInterval = 45
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        req.setValue("Bearer \(apiKey)", forHTTPHeaderField: "Authorization")
        req.httpBody = try JSONSerialization.data(withJSONObject: payload)

        let (data, resp) = try await URLSession.shared.data(for: req)
        let code = (resp as? HTTPURLResponse)?.statusCode ?? 0
        guard (200...299).contains(code) else {
            let body = String(data: data, encoding: .utf8) ?? ""
            throw NSError(domain: "CMVision", code: code, userInfo: [NSLocalizedDescriptionKey: "LLM HTTP \(code): \(body.prefix(160))"])
        }
        guard let root = try JSONSerialization.jsonObject(with: data) as? [String: Any],
              let choices = root["choices"] as? [[String: Any]],
              let message = choices.first?["message"] as? [String: Any],
              let content = message["content"] as? String else {
            throw NSError(domain: "CMVision", code: -1, userInfo: [NSLocalizedDescriptionKey: L10n.tr("Malformed LLM response", "LLM 응답 형식 오류")])
        }
        return content.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    // MARK: - Helpers (Testable)

    static func parseActionJson(_ raw: String) -> AiParsedAction? {
        var cleaned = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if cleaned.hasPrefix("```") {
            let lines = cleaned.components(separatedBy: .newlines)
            if lines.count >= 3 {
                cleaned = lines.dropFirst().dropLast().joined(separator: "\n")
            }
        }
        guard let start = cleaned.firstIndex(of: "{"),
              let end = cleaned.lastIndex(of: "}") else {
            return nil
        }
        let jsonSlice = String(cleaned[start...end])
        guard let data = jsonSlice.data(using: .utf8),
              let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
              let action = (obj["action"] as? String)?.lowercased() else {
            return nil
        }
        let normalizeCoord: (Double?) -> Double? = { v in
            guard let v else { return nil }
            // Support Qwen-VL 0..1000 native grid cleanly while preserving 0..1 clamping.
            let scaled = (v > 2.0 && v <= 1000.0) ? (v / 1000.0) : v
            return min(max(scaled, 0.0), 1.0)
        }
        let num: (String) -> Double? = { key in
            if let d = obj[key] as? Double { return d }
            if let i = obj[key] as? Int { return Double(i) }
            if let s = obj[key] as? String { return Double(s) }
            return nil
        }
        return AiParsedAction(
            action: action,
            x: normalizeCoord(num("x")),
            y: normalizeCoord(num("y")),
            text: obj["text"] as? String,
            key: obj["key"] as? String,
            delta: num("delta"),
            reason: obj["reason"] as? String,
            reply: (obj["reply"] as? String) ?? (obj["message"] as? String)
        )
    }

    private static func formatActionSummary(_ a: AiParsedAction) -> String {
        switch a.action {
        case "click", "double_click", "right_click":
            return String(format: "%@ (%.2f, %.2f) %@", a.action, a.x ?? 0.5, a.y ?? 0.5, a.reason ?? "")
        case "type":
            return "type '\(a.text ?? "")' \(a.reason ?? "")"
        case "key", "hotkey", "press":
            return "key '\(a.key ?? "")' \(a.reason ?? "")"
        case "scroll":
            return "scroll \(Int(a.delta ?? -300)) \(a.reason ?? "")"
        default:
            return a.reply ?? a.reason ?? a.action
        }
    }

    @MainActor
    private func appendLog(step: Int, action: String, detail: String, isError: Bool) {
        logs.append(AiStepLog(step: step, action: action, detail: detail, isError: isError))
    }

    @MainActor
    private func setStatus(_ text: String) {
        statusText = text
    }
}
