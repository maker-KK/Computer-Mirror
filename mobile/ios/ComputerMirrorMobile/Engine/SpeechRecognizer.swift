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

    @ObservationIgnored private let recognizer = SFSpeechRecognizer(locale: Locale(identifier: "ko-KR"))
    @ObservationIgnored private let audioEngine = AVAudioEngine()
    @ObservationIgnored private var request: SFSpeechAudioBufferRecognitionRequest?
    @ObservationIgnored private var task: SFSpeechRecognitionTask?
    @ObservationIgnored private var silenceWorkItem: DispatchWorkItem?
    @ObservationIgnored private var initialTimeoutWorkItem: DispatchWorkItem?
    @ObservationIgnored private var commitHandler: ((String) -> Void)?
    @ObservationIgnored private var hasCommitted = false

    /// Hands-free toggle:
    /// - If idle: starts listening and automatically calls `onCommit` after `silenceSeconds` of pause.
    /// - If already listening: immediately commits whatever was spoken so far (no separate "Send" tap needed).
    func toggleHandsFree(
        silenceSeconds: TimeInterval = 1.25,
        onPartial: @escaping (String) -> Void,
        onCommit: @escaping (String) -> Void
    ) {
        if isRecording {
            stopAndCommitNow()
            return
        }
        errorMessage = nil
        liveTranscript = ""
        hasCommitted = false
        commitHandler = onCommit

        SFSpeechRecognizer.requestAuthorization { [weak self] authStatus in
            DispatchQueue.main.async {
                guard let self else { return }
                guard authStatus == .authorized else {
                    self.errorMessage = "아이폰 설정에서 음성 인식 권한을 허용해 주세요."
                    return
                }
                AVAudioApplication.requestRecordPermission { granted in
                    DispatchQueue.main.async {
                        guard granted else {
                            self.errorMessage = "아이폰 설정에서 마이크 권한을 허용해 주세요."
                            return
                        }
                        self.startEngine(silenceSeconds: silenceSeconds, onPartial: onPartial)
                    }
                }
            }
        }
    }

    private func startEngine(silenceSeconds: TimeInterval, onPartial: @escaping (String) -> Void) {
        cleanupEngineOnly()
        guard let recognizer, recognizer.isAvailable else {
            errorMessage = "한국어 음성 인식을 사용할 수 없습니다."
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
            input.installTap(onBus: 0, bufferSize: 1024, format: format) { buffer, _ in
                req.append(buffer)
            }
            audioEngine.prepare()
            try audioEngine.start()
            isRecording = true
            UIImpactFeedbackGenerator(style: .medium).impactOccurred()

            // Cancel automatically if nothing is spoken within 7 seconds
            let initTimer = DispatchWorkItem { [weak self] in
                guard let self, self.isRecording, self.liveTranscript.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
                self.cancel()
            }
            initialTimeoutWorkItem = initTimer
            DispatchQueue.main.asyncAfter(deadline: .now() + 7.0, execute: initTimer)

            task = recognizer.recognitionTask(with: req) { [weak self] result, error in
                DispatchQueue.main.async {
                    guard let self, !self.hasCommitted else { return }
                    if let result {
                        let text = result.bestTranscription.formattedString
                            .trimmingCharacters(in: .whitespacesAndNewlines)
                        if !text.isEmpty {
                            self.liveTranscript = text
                            onPartial(text)
                            self.scheduleAutoCommit(after: silenceSeconds)
                        }
                        if result.isFinal {
                            self.stopAndCommitNow()
                            return
                        }
                    }
                    if error != nil && self.isRecording {
                        let text = self.liveTranscript.trimmingCharacters(in: .whitespacesAndNewlines)
                        if !text.isEmpty {
                            self.stopAndCommitNow()
                        } else {
                            self.cancel()
                        }
                    }
                }
            }
        } catch {
            errorMessage = "음성 녹음 시작 실패: \(error.localizedDescription)"
            cancel()
        }
    }

    private func scheduleAutoCommit(after delay: TimeInterval) {
        initialTimeoutWorkItem?.cancel()
        initialTimeoutWorkItem = nil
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

        let text = liveTranscript.trimmingCharacters(in: .whitespacesAndNewlines)
        let shouldFire = !hasCommitted && !text.isEmpty
        hasCommitted = true
        let handler = commitHandler
        commitHandler = nil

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
        hasCommitted = true
        commitHandler = nil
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
        let session = AVAudioSession.sharedInstance()
        try? session.setCategory(.playback, options: [.mixWithOthers])
        try? session.setActive(true)
    }
}
