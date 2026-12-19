import SwiftUI

struct AiAgentPanelView: View {
    @Bindable var ai: AiAgentController
    @Bindable var speech: SpeechRecognizer
    @Bindable var settings: AppSettings
    let session: MirrorSessionController

    private let quickCommands: [(label: String, prompt: String)] = [
        ("화면 설명", "현재 화면에 무엇이 보이는지 한 문장으로 설명해줘."),
        ("새 탭", "브라우저에서 새 탭을 열어줘."),
        ("아래 스크롤", "화면을 아래로 스크롤해줘."),
        ("창 닫기", "현재 활성 탭이나 창을 닫아줘."),
    ]

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                Picker("엔진", selection: $ai.engine) {
                    ForEach(AiEngineMode.allCases) { mode in
                        Text(mode.label).tag(mode)
                    }
                }
                .pickerStyle(.segmented)
                .frame(maxWidth: 190)

                Toggle(isOn: Binding(
                    get: { !ai.dryRun },
                    set: { ai.dryRun = !$0 }
                )) {
                    Text(ai.dryRun ? "Dry-Run" : "LIVE")
                        .font(.caption.bold())
                        .foregroundStyle(ai.dryRun ? .cyan : .orange)
                }
                .toggleStyle(.button)
                .tint(ai.dryRun ? .cyan : .orange)
                .frame(minHeight: 36)

                Spacer()
            }

            HStack(spacing: 8) {
                Button {
                    ai.stopSpeaking()
                    speech.toggleHandsFree(
                        onPartial: { text in
                            ai.prompt = text
                        },
                        onCommit: { finalText in
                            ai.start(promptOverride: finalText, settings: settings, session: session)
                        }
                    )
                } label: {
                    HStack(spacing: 5) {
                        Image(systemName: speech.isRecording ? "waveform.circle.fill" : "mic.fill")
                        Text(speech.isRecording ? "듣는 중" : "말하기")
                            .font(.caption.bold())
                    }
                    .padding(.horizontal, 12)
                    .frame(minHeight: 44)
                    .background(speech.isRecording ? Color.red : Color.cyan, in: RoundedRectangle(cornerRadius: 10))
                    .foregroundStyle(speech.isRecording ? .white : .black)
                }
                .accessibilityLabel("말해서 바로 실행")

                TextField("말하면 1.2초 뒤 자동 실행", text: $ai.prompt)
                    .textFieldStyle(.roundedBorder)
                    .submitLabel(.go)
                    .onSubmit {
                        ai.start(settings: settings, session: session)
                    }

                Button {
                    ai.start(settings: settings, session: session)
                } label: {
                    Image(systemName: "arrow.up.circle.fill")
                        .font(.title2)
                        .frame(width: 44, height: 44)
                }
                .disabled(ai.isRunning || ai.prompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                .accessibilityLabel("텍스트 실행")
            }

            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 6) {
                    ForEach(quickCommands, id: \.label) { item in
                        Button(item.label) {
                            ai.start(promptOverride: item.prompt, settings: settings, session: session)
                        }
                        .font(.caption2.weight(.semibold))
                        .padding(.horizontal, 10)
                        .frame(minHeight: 32)
                        .background(Color.white.opacity(0.1), in: Capsule())
                    }
                }
            }

            if let err = speech.errorMessage {
                Text(err)
                    .font(.caption2)
                    .foregroundStyle(.orange)
            }

            if !ai.statusText.isEmpty {
                Text(ai.statusText)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
            }

            if !ai.logs.isEmpty {
                ScrollView {
                    VStack(alignment: .leading, spacing: 4) {
                        ForEach(ai.logs) { item in
                            HStack(alignment: .top, spacing: 6) {
                                Text("#\(item.step)")
                                    .font(.caption2.monospacedDigit())
                                    .foregroundStyle(.secondary)
                                Text(item.action)
                                    .font(.caption2.bold())
                                    .foregroundStyle(item.isError ? .red : .cyan)
                                Text(item.detail)
                                    .font(.caption2)
                                    .foregroundStyle(.primary)
                                Spacer()
                            }
                        }
                    }
                }
                .frame(maxHeight: 110)
            }
        }
        .padding(12)
        .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 16))
        .padding(.horizontal, 8)
        .padding(.bottom, 4)
    }
}
