import XCTest
@testable import ComputerMirrorMobile

final class ComputerMirrorMobileTests: XCTestCase {
    func testCoordinateMapperAspectFitAndClamping() {
        let stream = CGSize(width: 1920, height: 1080) // 16:9
        let view = CGSize(width: 1000, height: 1000)   // square -> letterboxed vertically
        let fit = CoordinateMapper.aspectFitRect(streamSize: stream, viewSize: view)
        XCTAssertEqual(fit.width, 1000, accuracy: 0.1)
        XCTAssertEqual(fit.height, 562.5, accuracy: 0.1)
        XCTAssertEqual(fit.minY, 218.75, accuracy: 0.1)

        // Above letterbox clamps to y=0
        let topPt = CoordinateMapper.normalizedPoint(in: CGPoint(x: 500, y: 10), streamSize: stream, viewSize: view)
        XCTAssertEqual(topPt.x, 0.5, accuracy: 0.001)
        XCTAssertEqual(topPt.y, 0.0, accuracy: 0.001)

        // Center maps cleanly to (0.5, 0.5)
        let midPt = CoordinateMapper.normalizedPoint(in: CGPoint(x: 500, y: 500), streamSize: stream, viewSize: view)
        XCTAssertEqual(midPt.x, 0.5, accuracy: 0.001)
        XCTAssertEqual(midPt.y, 0.5, accuracy: 0.001)

        XCTAssertEqual(CoordinateMapper.toUInt16(0.0), 0)
        XCTAssertEqual(CoordinateMapper.toUInt16(1.0), 65535)
        XCTAssertEqual(CoordinateMapper.toUInt16(1.5), 65535)
    }

    func testAiActionJsonParsingFencedAndClamped() {
        let fenced = """
        ```json
        {"action":"CLICK","x":1.4,"y":-0.2,"reason":"확인 버튼"}
        ```
        """
        let parsed = AiAgentController.parseActionJson(fenced)
        XCTAssertEqual(parsed?.action, "click")
        XCTAssertEqual(parsed?.x ?? -1, 1.0, accuracy: 0.001)
        XCTAssertEqual(parsed?.y ?? -1, 0.0, accuracy: 0.001)
        XCTAssertEqual(parsed?.reason, "확인 버튼")

        let done = AiAgentController.parseActionJson("{\"action\":\"done\",\"reply\":\"완료되었습니다.\"}")
        XCTAssertEqual(done?.action, "done")
        XCTAssertEqual(done?.reply, "완료되었습니다.")
    }

    func testHostProfileCodableDefaults() throws {
        let encoded = try JSONEncoder().encode(HostProfile.defaults)
        let decoded = try JSONDecoder().decode([HostProfile].self, from: encoded)
        XCTAssertEqual(decoded, HostProfile.defaults)
        XCTAssertGreaterThanOrEqual(decoded.count, 3)
        XCTAssertTrue(decoded.contains(where: { $0.os == .linux }))
    }

    func testHidKeyMapperCoversCommonKeys() {
        XCTAssertEqual(HidKeyMapper.map(.keyboardReturnOrEnter)?.scancode, 0x1C)
        XCTAssertEqual(HidKeyMapper.map(.keyboardEscape)?.vk, 0x1B)
        XCTAssertEqual(HidKeyMapper.map(.keyboardUpArrow)?.ext, true)
        XCTAssertEqual(HidKeyMapper.map(.keyboardC)?.vk, 0x43)
    }

    func testRustCAbiInvalidIpFailsCleanly() {
        XCTAssertNil(MirrorSessionController.probeRtt(ip: "invalid-ip", port: 48760, timeoutMs: 100))
        let errMsg = MirrorSessionController.validateSessionStart(ip: "invalid-ip", port: 48760)
        XCTAssertNotNil(errMsg)
        XCTAssertTrue(errMsg?.contains("IPv4") ?? false, "unexpected err: \(errMsg ?? "nil")")
    }

    func testBuild3VoiceDefaultsAndOsPrompts() {
        let ai = AiAgentController()
        XCTAssertFalse(ai.dryRun, "Build 3 should default to LIVE auto-execute")

        let macPrompt = AiAgentController.systemPrompt(for: .macos)
        XCTAssertTrue(macPrompt.contains("ctrl+space"))
        let winPrompt = AiAgentController.systemPrompt(for: .windows)
        XCTAssertTrue(winPrompt.contains("win+r"))

        let withMessage = AiAgentController.parseActionJson("{\"action\":\"done\",\"message\":\"완료\"}")
        XCTAssertEqual(withMessage?.reply, "완료")
    }

    func testBuild4ContinuousVoiceAndQwenCoordScaling() {
        let ai = AiAgentController()
        XCTAssertEqual(ai.phase(isRecording: false), .idle)
        XCTAssertEqual(ai.phase(isRecording: true), .listening)

        XCTAssertTrue(SpeechRecognizer.isVoiceStopCommand("마이크 꺼"))
        XCTAssertTrue(SpeechRecognizer.isVoiceStopCommand("그만!"))
        XCTAssertTrue(SpeechRecognizer.isVoiceStopCommand("STOP"))
        XCTAssertFalse(SpeechRecognizer.isVoiceStopCommand("파이어폭스 열어줘"))

        // Qwen-VL 0..1000 native grid coordinates scale to 0..1 cleanly
        let qwen = AiAgentController.parseActionJson("{\"action\":\"click\",\"x\":450,\"y\":730}")
        XCTAssertEqual(qwen?.x ?? -1, 0.45, accuracy: 0.001)
        XCTAssertEqual(qwen?.y ?? -1, 0.73, accuracy: 0.001)
    }

    func testLocalizationEnglishKoreanAndBilingualVoice() {
        XCTAssertEqual(L10n.resolve(.auto, preferredLanguages: ["en-US"]), .en)
        XCTAssertEqual(L10n.resolve(.auto, preferredLanguages: ["ja-JP"]), .en)
        XCTAssertEqual(L10n.resolve(.auto, preferredLanguages: ["ko-KR"]), .ko)
        XCTAssertEqual(L10n.resolve(.en, preferredLanguages: ["ko-KR"]), .en)
        XCTAssertEqual(L10n.resolve(.ko, preferredLanguages: ["en-US"]), .ko)
        XCTAssertEqual(ResolvedLanguage.en.speechLocaleId, "en-US")
        XCTAssertEqual(ResolvedLanguage.ko.speechLocaleId, "ko-KR")

        // Bilingual voice stop commands
        XCTAssertTrue(SpeechRecognizer.isVoiceStopCommand("mute mic"))
        XCTAssertTrue(SpeechRecognizer.isVoiceStopCommand("stop listening"))
        XCTAssertTrue(SpeechRecognizer.isVoiceStopCommand("마이크 꺼"))

        // English & Korean system prompts
        let enMac = AiAgentController.systemPrompt(for: .macos, isKorean: false)
        XCTAssertTrue(enMac.contains("ctrl+space"))
        XCTAssertTrue(enMac.contains("English"))
        let koMac = AiAgentController.systemPrompt(for: .macos, isKorean: true)
        XCTAssertTrue(koMac.contains("ctrl+space"))
        XCTAssertTrue(koMac.contains("한국어"))

        // Syncing language to Rust core updates error text cleanly
        L10n.shared.sync(setting: .en)
        let enErr = MirrorSessionController.validateSessionStart(ip: "bad-ip") ?? ""
        XCTAssertTrue(enErr.contains("Invalid IPv4"), "unexpected en err: \(enErr)")
        L10n.shared.sync(setting: .ko)
        let koErr = MirrorSessionController.validateSessionStart(ip: "bad-ip") ?? ""
        XCTAssertTrue(koErr.contains("IPv4"), "unexpected ko err: \(koErr)")
        L10n.shared.sync(setting: .auto)
    }
}
