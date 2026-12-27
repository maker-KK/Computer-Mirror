import SwiftUI

struct AiAgentPanelView: View {
    @Bindable var ai: AiAgentController
    @Bindable var speech: SpeechRecognizer
    @Bindable var settings: AppSettings
    let session: MirrorSessionController
    @Environment(\.dismiss) private var dismiss

    private var quickCommands: [(label: String, prompt: String)] {
        [
            (
                L10n.tr("Describe Screen", "화면 설명"),
                L10n.tr("Describe what is currently visible on the screen in one sentence.", "현재 화면에 무엇이 보이는지 한 문장으로 설명해줘.")
            ),
            (
                L10n.tr("New Tab", "새 탭"),
                L10n.tr("Open a new tab in the browser.", "브라우저에서 새 탭을 열어줘.")
            ),
            (
                L10n.tr("Scroll Down", "아래 스크롤"),
                L10n.tr("Scroll down on the screen.", "화면을 아래로 스크롤해줘.")
            ),
            (
                L10n.tr("Close Tab", "창 닫기"),
                L10n.tr("Close the currently active tab or window.", "현재 활성 탭이나 창을 닫아줘.")
            ),
        ]
    }

    var body: some View {
        NavigationStack {
            VStack(spacing: 12) {
                HStack(spacing: 8) {
                    Picker(L10n.tr("Engine", "엔진"), selection: $ai.engine) {
                        ForEach(AiEngineMode.allCases) { mode in
                            Text(mode.label).tag(mode)
                        }
                    }
                    .pickerStyle(.segmented)
                    .frame(maxWidth: 196)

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

                    if ai.isRunning {
                        Button {
                            ai.stopImmediately(settings: settings, session: session, speech: speech)
                        } label: {
                            Label("STOP", systemImage: "stop.fill")
                                .font(.caption.bold())
                                .padding(.horizontal, 12)
                                .frame(height: 36)
                                .background(Color.red, in: Capsule())
                                .foregroundStyle(.white)
                        }
                    }
                }

                HStack(spacing: 8) {
                    Button {
                        ai.handleHeroVoiceTap(settings: settings, session: session, speech: speech)
                    } label: {
                        Image(systemName: speech.isRecording ? "waveform" : "mic.fill")
                            .font(.body.bold())
                            .frame(width: 44, height: 44)
                            .background(speech.isRecording ? Color.green : Color.cyan, in: Circle())
                            .foregroundStyle(.black)
                    }
                    .accessibilityLabel(L10n.tr("Speak voice command", "음성으로 명령 입력"))

                    TextField(L10n.tr("Enter command (e.g. Open browser)", "지시 입력 (예: 네이버 열어줘)"), text: $ai.prompt)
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
                    .accessibilityLabel(L10n.tr("Run text command", "텍스트 실행"))
                }

                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 8) {
                        ForEach(quickCommands, id: \.label) { item in
                            Button(item.label) {
                                ai.start(promptOverride: item.prompt, settings: settings, session: session)
                            }
                            .font(.caption.weight(.semibold))
                            .padding(.horizontal, 12)
                            .frame(minHeight: 34)
                            .background(Color.white.opacity(0.10), in: Capsule())
                        }
                    }
                }

                if let err = speech.errorMessage, !err.isEmpty {
                    Text(err)
                        .font(.caption)
                        .foregroundStyle(.orange)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }

                if !ai.statusText.isEmpty {
                    Text(ai.statusText)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }

                Divider()

                if ai.logs.isEmpty {
                    VStack(spacing: 8) {
                        Image(systemName: "waveform.and.mic")
                            .font(.title2)
                            .foregroundStyle(.cyan.opacity(0.8))
                        Text(L10n.tr("No execution history yet", "아직 실행 기록이 없습니다"))
                            .font(.subheadline.weight(.semibold))
                        Text(L10n.tr(
                            "Tap the bottom-center mic and try saying \"Open Firefox and go to GitHub\".",
                            "하단 중앙 마이크를 누르고 \"파이어폭스 열어서 네이버 들어가줘\"처럼 말씀해 보세요."
                        ))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .multilineTextAlignment(.center)
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .padding(.horizontal, 24)
                } else {
                    ScrollView {
                        VStack(alignment: .leading, spacing: 8) {
                            ForEach(ai.logs) { item in
                                HStack(alignment: .top, spacing: 8) {
                                    Text("#\(item.step)")
                                        .font(.caption.monospacedDigit())
                                        .foregroundStyle(.secondary)
                                        .frame(width: 24, alignment: .leading)
                                    Text(item.action)
                                        .font(.caption.bold())
                                        .foregroundStyle(item.isError ? .red : .cyan)
                                        .frame(minWidth: 56, alignment: .leading)
                                    Text(item.detail)
                                        .font(.caption)
                                        .foregroundStyle(.primary)
                                    Spacer(minLength: 0)
                                }
                                .padding(.vertical, 4)
                            }
                        }
                    }
                }
            }
            .padding(16)
            .navigationTitle(L10n.tr("AI Log & Commands", "AI 기록 · 지시"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10n.tr("Close", "닫기")) { dismiss() }
                }
            }
        }
    }
}
