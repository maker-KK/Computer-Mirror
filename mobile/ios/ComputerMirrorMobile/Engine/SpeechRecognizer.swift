import AVFoundation
import Foundation
import Observation
import Speech
import UIKit

@Observable
final class SpeechRecognizer {
    var isRecording = false
    var liveTranscript = ""
    var errorMessage: String?
    /// Smoothed normalized microphone level (0.0 ... 1.0) for authentic voice feedback.
    var audioLevel: Float = 0

    @ObservationIgnored private var recognizer: SFSpeechRecognizer?
    @ObservationIgnored private var recognizerLocaleId = ""
    @ObservationIgnored private let audioEngine = AVAudioEngine()
    @ObservationIgnored private var request: SFSpeechAudioBufferRecognitionRequest?
    @ObservationIgnored private var task: SFSpeechRecognitionTask?
    @ObservationIgnored private var silenceWorkItem: DispatchWorkItem?
    @ObservationIgnored private var initialTimeoutWorkItem: DispatchWorkItem?
    @ObservationIgnored private var rolloverWorkItem: DispatchWorkItem?
    @ObservationIgnored private var commitHandler: ((String) -> Void)?
    @ObservationIgnored private var partialHandler: ((String) -> Void)?
    @ObservationIgnored private var hasCommitted = false
    @ObservationIgnored private var continuousActive = false
    @ObservationIgnored private var currentSilenceSeconds: TimeInterval = 1.25
    @ObservationIgnored private var consecutiveSilentErrors = 0
    @ObservationIgnored private var lastLevelPushTime: TimeInterval = 0

    /// Recognizes natural Korean/English voice commands that turn off continuous listening.
    static func isVoiceStopCommand(_ raw: String) -> Bool {
        let trimmed = raw
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .trimmingCharacters(in: CharacterSet.punctuationCharacters)
            .lowercased()
        let compact = trimmed.replacingOccurrences(of: " ", with: "")
        guard !compact.isEmpty, compact.count <= 16 else { return false }
        let stopWords: Set<String> = [
            "마이크꺼", "마이크꺼줘", "음성꺼", "음성꺼줘", "음성종료",
            "대기해", "대기모드", "그만", "그만해", "멈춰", "스톱", "정지",
            "stop", "halt", "cancel", "mutemic", "micoff", "turnoffmic", "stoplistening",
        ]
        return stopWords.contains(compact)
    }

    /// Starts listening for speech (one-shot or continuous companion mode).
    func startListening(
        continuous: Bool,
        silenceSeconds: TimeInterval = 1.25,
        onPartial: @escaping (String) -> Void,
        onCommit: @escaping (String) -> Void
    ) {
        errorMessage = nil
        liveTranscript = ""
        audioLevel = 0
        hasCommitted = false
        continuousActive = continuous
        currentSilenceSeconds = silenceSeconds
        consecutiveSilentErrors = 0
        partialHandler = onPartial
        commitHandler = onCommit

        SFSpeechRecognizer.requestAuthorization { [weak self] authStatus in
            DispatchQueue.main.async {
                guard let self else { return }
                guard authStatus == .authorized else {
                    self.errorMessage = L10n.tr(
                        "Please allow Speech Recognition permission in iPhone Settings.",
                        "아이폰 설정에서 음성 인식 권한을 허용해 주세요."
                    )
                    self.continuousActive = false
                    return
                }
                AVAudioApplication.requestRecordPermission { granted in
                    DispatchQueue.main.async {
                        guard granted else {
                            self.errorMessage = L10n.tr(
                                "Please allow Microphone permission in iPhone Settings.",
                                "아이폰 설정에서 마이크 권한을 허용해 주세요."
                            )
                            self.continuousActive = false
                            return
                        }
                        self.startEngine(
                            continuous: continuous,
                            silenceSeconds: silenceSeconds,
                            onPartial: onPartial
                        )
                    }
                }
            }
        }
    }

    /// Legacy hands-free toggle wrapper (preserved for callers/tests).
    func toggleHandsFree(
        silenceSeconds: TimeInterval = 1.25,
        onPartial: @escaping (String) -> Void,
        onCommit: @escaping (String) -> Void
    ) {
        if isRecording {
            stopAndCommitNow()
            return
        }
        startListening(
            continuous: false,
            silenceSeconds: silenceSeconds,
            onPartial: onPartial,
            onCommit: onCommit
        )
    }

    private func startEngine(
        continuous: Bool,
        silenceSeconds: TimeInterval,
        onPartial: @escaping (String) -> Void
    ) {
        cleanupEngineOnly()
        let targetLocale = L10n.speechLocaleId
        if recognizer == nil || recognizerLocaleId != targetLocale {
            recognizer = SFSpeechRecognizer(locale: Locale(identifier: targetLocale))
            recognizerLocaleId = targetLocale
        }
        guard let recognizer, recognizer.isAvailable else {
            errorMessage = L10n.tr(
                "Speech recognition is currently unavailable.",
                "음성 인식을 사용할 수 없습니다."
            )
            continuousActive = false
            return
        }
        do {
            let session = AVAudioSession.sharedInstance()
            try session.setCategory(
                .playAndRecord,
                mode: .measurement,
                options: [.defaultToSpeaker, .allowBluetooth, .mixWithOthers]
            )
            try session.setActive(true, options: .notifyOthersOnDeactivation)

            let req = SFSpeechAudioBufferRecognitionRequest()
            req.shouldReportPartialResults = true
            self.request = req

            let input = audioEngine.inputNode
            let format = input.outputFormat(forBus: 0)
            input.removeTap(onBus: 0)
            input.installTap(onBus: 0, bufferSize: 1024, format: format) { [weak self] buffer, _ in
                req.append(buffer)
                self?.pushAudioMeter(from: buffer)
            }
            audioEngine.prepare()
            try audioEngine.start()
            isRecording = true
            hasCommitted = false
            UIImpactFeedbackGenerator(style: .medium).impactOccurred()

            if continuous {
                // Apple SFSpeechRecognizer caps single tasks near 60s.
                // Quietly roll over at 48s when idle so continuous mode stays alive seamlessly.
                let roll = DispatchWorkItem { [weak self] in
                    guard let self,
                          self.isRecording,
                          self.continuousActive,
                          self.liveTranscript.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                        return
                    }
                    self.rolloverContinuousSession()
                }
                rolloverWorkItem = roll
                DispatchQueue.main.asyncAfter(deadline: .now() + 48.0, execute: roll)
            } else {
                let initTimer = DispatchWorkItem { [weak self] in
                    guard let self,
                          self.isRecording,
                          self.liveTranscript.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                        return
                    }
                    self.cancel()
                }
                initialTimeoutWorkItem = initTimer
                DispatchQueue.main.asyncAfter(deadline: .now() + 7.5, execute: initTimer)
            }

            task = recognizer.recognitionTask(with: req) { [weak self] result, error in
                DispatchQueue.main.async {
                    guard let self, !self.hasCommitted else { return }
                    if let result {
                        let text = result.bestTranscription.formattedString
                            .trimmingCharacters(in: .whitespacesAndNewlines)
                        if !text.isEmpty {
                            self.consecutiveSilentErrors = 0
                            self.liveTranscript = text
                            onPartial(text)
                            self.scheduleAutoCommit(after: silenceSeconds)
                        }
                        if result.isFinal {
                            let finalClean = self.liveTranscript.trimmingCharacters(in: .whitespacesAndNewlines)
                            if !finalClean.isEmpty {
                                self.stopAndCommitNow()
                            } else if self.continuousActive && self.isRecording {
                                self.rolloverContinuousSession()
                            }
                            return
                        }
                    }
                    if error != nil && self.isRecording {
                        let text = self.liveTranscript.trimmingCharacters(in: .whitespacesAndNewlines)
                        if !text.isEmpty {
                            self.stopAndCommitNow()
                        } else if self.continuousActive && self.consecutiveSilentErrors < 5 {
                            self.consecutiveSilentErrors += 1
                            DispatchQueue.main.asyncAfter(deadline: .now() + 0.25) { [weak self] in
                                guard let self, self.continuousActive, !self.hasCommitted else { return }
                                self.rolloverContinuousSession()
                            }
                        } else {
                            self.cancel()
                        }
                    }
                }
            }
        } catch {
            errorMessage = L10n.tr(
                "Failed to start voice recording: \(error.localizedDescription)",
                "음성 녹음 시작 실패: \(error.localizedDescription)"
            )
            cancel()
        }
    }

    private func rolloverContinuousSession() {
        guard continuousActive, let partial = partialHandler else { return }
        rolloverWorkItem?.cancel()
        rolloverWorkItem = nil
        startEngine(
            continuous: true,
            silenceSeconds: currentSilenceSeconds,
            onPartial: partial
        )
    }

    private func pushAudioMeter(from buffer: AVAudioPCMBuffer) {
        guard let channelData = buffer.floatChannelData?[0] else { return }
        let frameCount = Int(buffer.frameLength)
        guard frameCount > 0 else { return }
        let now = CACurrentMediaTime()
        guard now - lastLevelPushTime >= 0.065 else { return }
        lastLevelPushTime = now

        var sum: Float = 0
        for i in stride(from: 0, to: frameCount, by: 4) {
            let s = channelData[i]
            sum += s * s
        }
        let samples = max(frameCount / 4, 1)
        let rms = sqrt(sum / Float(samples))
        // Map typical voice RMS (0.005 ... 0.18) smoothly into 0...1
        let normalized = min(max((rms - 0.004) / 0.14, 0), 1)
        DispatchQueue.main.async { [weak self] in
            guard let self, self.isRecording else { return }
            self.audioLevel = self.audioLevel * 0.45 + normalized * 0.55
        }
    }

    private func scheduleAutoCommit(after delay: TimeInterval) {
        initialTimeoutWorkItem?.cancel()
        initialTimeoutWorkItem = nil
        rolloverWorkItem?.cancel()
        rolloverWorkItem = nil
        silenceWorkItem?.cancel()
        let item = DispatchWorkItem { [weak self] in
            self?.stopAndCommitNow()
        }
        silenceWorkItem = item
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: item)
    }

    /// Stops recording and fires `onCommit` exactly once if any text was captured.
    func stopAndCommitNow() {
        silenceWorkItem?.cancel()
        silenceWorkItem = nil
        initialTimeoutWorkItem?.cancel()
        initialTimeoutWorkItem = nil
        rolloverWorkItem?.cancel()
        rolloverWorkItem = nil

        let text = liveTranscript.trimmingCharacters(in: .whitespacesAndNewlines)
        let shouldFire = !hasCommitted && !text.isEmpty
        hasCommitted = true
        continuousActive = false
        let handler = commitHandler
        commitHandler = nil
        partialHandler = nil

        cleanupEngineOnly()
        if shouldFire {
            UIImpactFeedbackGenerator(style: .light).impactOccurred()
            handler?(text)
        }
    }

    /// Cancels recording without submitting.
    func cancel() {
        silenceWorkItem?.cancel()
        silenceWorkItem = nil
        initialTimeoutWorkItem?.cancel()
        initialTimeoutWorkItem = nil
        rolloverWorkItem?.cancel()
        rolloverWorkItem = nil
        hasCommitted = true
        continuousActive = false
        commitHandler = nil
        partialHandler = nil
        cleanupEngineOnly()
    }

    private func cleanupEngineOnly() {
        if audioEngine.isRunning {
            audioEngine.stop()
            audioEngine.inputNode.removeTap(onBus: 0)
        }
        request?.endAudio()
        request = nil
        task?.cancel()
        task = nil
        isRecording = false
        audioLevel = 0
        let session = AVAudioSession.sharedInstance()
        try? session.setCategory(.playback, options: [.mixWithOthers])
        try? session.setActive(true)
    }
}
