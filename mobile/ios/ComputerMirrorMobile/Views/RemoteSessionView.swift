import SwiftUI
import UIKit
import UniformTypeIdentifiers

struct RemoteSessionView: View {
    let initialHost: HostProfile
    @Bindable var settings: AppSettings

    @Environment(\.dismiss) private var dismiss
    @Environment(\.scenePhase) private var scenePhase
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    @State private var session = MirrorSessionController()
    @State private var ai = AiAgentController()
    @State private var speech = SpeechRecognizer()
    @State private var currentHost: HostProfile
    @State private var trackpadMode = true
    @State private var cursorNormalized = CGPoint(x: 0.5, y: 0.5)
    @State private var railCollapsed = false
    @State private var showKeyboardBar = false
    @State private var showTextField = false
    @State private var hardwareKeyActive = false
    @State private var showAiSheet = false
    @State private var showFileImporter = false
    @State private var showSettings = false
    @State private var pausedInBackground = false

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

    init(initialHost: HostProfile, settings: AppSettings) {
        self.initialHost = initialHost
        self.settings = settings
        _currentHost = State(initialValue: initialHost)
        _trackpadMode = State(initialValue: settings.defaultTrackpadMode)
    }

    private var voicePhase: VoiceCompanionPhase {
        ai.phase(isRecording: speech.isRecording)
    }

    var body: some View {
        GeometryReader { geo in
            let isLandscape = geo.size.width > geo.size.height

            ZStack {
                Color.black.ignoresSafeArea()

                // Hidden hardware Bluetooth keyboard bridge
                HardwareKeyboardCapture(session: session, active: $hardwareKeyActive)
                    .frame(width: 1, height: 1)
                    .opacity(0.01)

                if isLandscape {
                    landscapeLayout(size: geo.size)
                } else {
                    portraitLayout(size: geo.size)
                }
            }
        }
        .dynamicTypeSize(.small ... .large)
        .statusBarHidden(true)
        .onAppear {
            UIApplication.shared.isIdleTimerDisabled = settings.keepScreenAwake
            session.connect(to: currentHost)
        }
        .onDisappear {
            ai.disarmContinuousVoice(speech: speech)
            ai.stopImmediately(settings: settings, session: session, speech: speech)
            session.disconnect()
            UIApplication.shared.isIdleTimerDisabled = false
        }
        .onChange(of: scenePhase) { _, phase in
            switch phase {
            case .inactive:
                ai.disarmContinuousVoice(speech: speech)
                ai.stopSpeaking(suppressRearm: true)
                session.releaseAll()
            case .background:
                // Immediately release UDP session & audio in background so we never steal sessions
                // from desktop viewers (ZBook/Surface) or drain battery while backgrounded.
                ai.disarmContinuousVoice(speech: speech)
                ai.stopSpeaking(suppressRearm: true)
                session.releaseAll()
                if !session.replacedByOtherDevice {
                    pausedInBackground = true
                }
                session.disconnect()
            case .active:
                if pausedInBackground {
                    pausedInBackground = false
                    session.connect(to: currentHost)
                } else if session.telemetry.connected {
                    session.requestIdr()
                }
            @unknown default:
                break
            }
        }
        .onReceive(NotificationCenter.default.publisher(for: UIApplication.didEnterBackgroundNotification)) { _ in
            ai.disarmContinuousVoice(speech: speech)
            ai.stopSpeaking(suppressRearm: true)
            session.releaseAll()
            if !session.replacedByOtherDevice {
                pausedInBackground = true
            }
            session.disconnect()
        }
        .fileImporter(isPresented: $showFileImporter, allowedContentTypes: [.item]) { result in
            if case .success(let url) = result {
                session.uploadFile(url: url)
            }
        }
        .sheet(isPresented: $showAiSheet) {
            AiAgentPanelView(ai: ai, speech: speech, settings: settings, session: session)
                .presentationDetents([.medium, .large])
                .presentationDragIndicator(.visible)
        }
        .sheet(isPresented: $showSettings) {
            SettingsView(settings: settings)
        }
    }

    // MARK: - Portrait: One-Handed Voice-First Split Layout (Zero Video Overlap)

    private func portraitLayout(size: CGSize) -> some View {
        let streamSz = session.streamSize()
        let rawAspect = (streamSz.width > 0 && streamSz.height > 0)
            ? (streamSz.width / streamSz.height)
            : (16.0 / 9.0)
        let clampedAspect = min(max(rawAspect, 1.25), 2.15)
        let viewportHeight = min(size.width / clampedAspect, size.height * 0.43)

        return VStack(spacing: 0) {
            portraitTopBar
                .padding(.horizontal, 12)
                .padding(.top, 4)
                .padding(.bottom, 6)

            // Top-anchored unobstructed 16:9 remote viewport
            ZStack(alignment: .top) {
                MetalVideoContainer(
                    session: session,
                    ai: ai,
                    trackpadMode: $trackpadMode,
                    hapticsEnabled: $settings.hapticsEnabled,
                    cursorNormalized: $cursorNormalized
                )
                .frame(maxWidth: .infinity)
                .frame(height: max(viewportHeight, 180))
                .clipped()
                .overlay(alignment: .bottom) {
                    Rectangle()
                        .fill(Color.white.opacity(0.08))
                        .frame(height: 1)
                }

                if let banner = session.transferBanner {
                    Text(banner)
                        .font(.caption.weight(.medium))
                        .padding(.horizontal, 12)
                        .padding(.vertical, 5)
                        .background(Color.black.opacity(0.78), in: Capsule())
                        .foregroundStyle(.white)
                        .padding(.top, 8)
                }
            }

            // Adaptive live voice transcript / AI status / quick command strip
            voiceStatusStrip
                .padding(.horizontal, 12)
                .padding(.top, 10)
                .padding(.bottom, 8)

            // Adaptive lower deck: Keyboard bar OR Dedicated Thumb Trackpad OR Direct-Touch Summary
            Group {
                if showKeyboardBar {
                    VStack(spacing: 0) {
                        Spacer(minLength: 4)
                        KeyboardAccessoryBar(session: session, showTextField: $showTextField)
                            .clipShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
                            .overlay(
                                RoundedRectangle(cornerRadius: 16, style: .continuous)
                                    .stroke(Color.white.opacity(0.08), lineWidth: 1)
                            )
                            .padding(.horizontal, 10)
                            .padding(.bottom, 6)
                    }
                    .transition(reduceMotion ? .opacity : .move(edge: .bottom).combined(with: .opacity))
                } else if trackpadMode {
                    RemoteTrackpadDeck(
                        session: session,
                        hapticsEnabled: $settings.hapticsEnabled,
                        cursorNormalized: $cursorNormalized,
                        onSwitchToDirectTouch: { trackpadMode = false }
                    )
                    .padding(.horizontal, 12)
                    .padding(.bottom, 10)
                } else {
                    directTouchSummaryDeck
                        .padding(.horizontal, 12)
                        .padding(.bottom, 10)
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)

            portraitBottomHeroDock
        }
    }

    private var portraitTopBar: some View {
        HStack(spacing: 10) {
            Button {
                dismiss()
            } label: {
                Image(systemName: "chevron.left")
                    .font(.body.weight(.semibold))
                    .foregroundStyle(.white)
                    .frame(width: 40, height: 40)
                    .background(Color.white.opacity(0.10), in: Circle())
            }
            .frame(minWidth: 44, minHeight: 44)
            .accessibilityLabel(L10n.tr("Back to host list", "호스트 목록으로 돌아가기"))

            Spacer(minLength: 4)

            hostSwitcherPill

            Spacer(minLength: 4)

            overflowMoreMenu
        }
    }

    private var hostSwitcherPill: some View {
        Menu {
            Section(L10n.tr("Switch Host", "호스트 전환")) {
                ForEach(settings.hosts) { h in
                    Button {
                        currentHost = h
                        session.connect(to: h)
                    } label: {
                        Label(
                            h.name,
                            systemImage: h.id == currentHost.id ? "checkmark" : h.os.systemImage
                        )
                    }
                }
            }
            if session.telemetry.connected {
                Section(L10n.tr("Active Stream", "현재 스트림")) {
                    Text("\(session.telemetry.codecName) · \(Int(session.telemetry.fps.rounded()))fps · \(String(format: "%.0f", session.telemetry.netMs))ms")
                    if !session.telemetry.encoderName.isEmpty {
                        Text(session.telemetry.encoderName)
                    }
                }
            }
        } label: {
            HStack(spacing: 6) {
                Circle()
                    .fill(session.telemetry.connected ? Color.green : Color.orange)
                    .frame(width: 7, height: 7)
                Text(currentHost.name)
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(.white)
                    .lineLimit(1)
                    .minimumScaleFactor(0.85)
                if session.telemetry.connected {
                    Text("· \(String(format: "%.0f", session.telemetry.netMs))ms")
                        .font(.caption.monospacedDigit().weight(.medium))
                        .foregroundStyle(Color.white.opacity(0.68))
                        .fixedSize()
                }
                Image(systemName: "chevron.down")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(Color.white.opacity(0.62))
            }
            .padding(.horizontal, 13)
            .frame(height: 36)
            .background(.ultraThinMaterial, in: Capsule())
            .overlay(Capsule().stroke(Color.white.opacity(0.14), lineWidth: 1))
        }
        .tint(.white)
        .accessibilityLabel(L10n.tr("Switch Host: \(currentHost.name)", "호스트 전환: \(currentHost.name)"))
    }

    private var overflowMoreMenu: some View {
        Menu {
            Button {
                session.toggleAudio()
            } label: {
                Label(
                    session.audioEnabled ? L10n.tr("Mute Audio", "오디오 끄기") : L10n.tr("Unmute Audio", "오디오 켜기"),
                    systemImage: session.audioEnabled ? "speaker.wave.2.fill" : "speaker.slash"
                )
            }

            Button {
                session.sendLocalClipboard()
            } label: {
                Label(L10n.tr("Send Clipboard", "클립보드 붙여넣기"), systemImage: "doc.on.clipboard")
            }

            Button {
                showFileImporter = true
            } label: {
                Label(L10n.tr("Send File", "파일 전송"), systemImage: "paperclip")
            }

            if session.telemetry.monitorCount > 1 {
                Button {
                    session.switchMonitor()
                } label: {
                    Label(
                        L10n.tr("Switch Monitor (#\(session.telemetry.monitorIdx + 1))", "화면 전환 (현재 \(session.telemetry.monitorIdx + 1)번)"),
                        systemImage: "display.2"
                    )
                }
            }

            Button {
                session.toggleControl()
            } label: {
                Label(
                    session.controlEnabled ? L10n.tr("Switch to View-Only", "보기 전용으로 전환") : L10n.tr("Enable Input Control", "입력 제어 켜기"),
                    systemImage: session.controlEnabled ? "eye" : "cursorarrow"
                )
            }

            Divider()

            Button {
                showSettings = true
            } label: {
                Label(L10n.tr("Settings", "설정"), systemImage: "gearshape")
            }
        } label: {
            Image(systemName: "ellipsis")
                .font(.body.weight(.semibold))
                .foregroundStyle(.white)
                .frame(width: 40, height: 40)
                .background(Color.white.opacity(0.11), in: Circle())
                .overlay(Circle().stroke(Color.white.opacity(0.08), lineWidth: 1))
        }
        .tint(.white)
        .frame(minWidth: 44, minHeight: 44)
        .accessibilityLabel(L10n.tr("More actions", "추가 기능"))
    }

    // MARK: - Live Voice Transcript & AI Status Strip

    @ViewBuilder
    private var voiceStatusStrip: some View {
        switch voicePhase {
        case .listening:
            HStack(spacing: 10) {
                LiveAudioBars(level: speech.audioLevel, tint: .green, reduceMotion: reduceMotion)
                VStack(alignment: .leading, spacing: 2) {
                    Text(
                        speech.liveTranscript.isEmpty
                            ? (ai.isContinuousArmed
                                ? L10n.tr("Listening continuously… speak to execute", "연속 듣는 중… 말씀하시면 자동 실행")
                                : L10n.tr("Speak now… pauses trigger execution", "말씀하세요… 멈추면 바로 실행"))
                            : speech.liveTranscript
                    )
                    .font(.subheadline.weight(.medium))
                    .foregroundStyle(.white)
                    .lineLimit(2)
                    if !speech.liveTranscript.isEmpty {
                        Text(L10n.tr("Tap again to run now · Say \"Stop\" to end", "버튼을 다시 누르면 즉시 실행 · \"마이크 꺼\"로 종료"))
                            .font(.caption2)
                            .foregroundStyle(.green.opacity(0.85))
                    }
                }
                Spacer(minLength: 4)
                Button {
                    ai.disarmContinuousVoice(speech: speech, status: "")
                } label: {
                    Image(systemName: "xmark.circle.fill")
                        .font(.title3)
                        .foregroundStyle(.white.opacity(0.65))
                        .frame(width: 36, height: 36)
                }
                .accessibilityLabel(L10n.tr("Cancel voice", "음성 취소"))
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 10)
            .background(Color(white: 0.10), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: 16, style: .continuous)
                    .stroke(Color.green.opacity(0.45), lineWidth: 1)
            )

        case .executing:
            HStack(spacing: 10) {
                ProgressView()
                    .tint(.cyan)
                VStack(alignment: .leading, spacing: 2) {
                    Text(ai.statusText.isEmpty ? L10n.tr("AI is analyzing the screen…", "AI가 화면을 분석하고 있습니다…") : ai.statusText)
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(.white)
                        .lineLimit(2)
                    if !ai.lastUserUtterance.isEmpty {
                        Text(L10n.tr("Command: \(ai.lastUserUtterance)", "지시: \(ai.lastUserUtterance)"))
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                }
                Spacer(minLength: 4)
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 10)
            .background(Color(white: 0.10), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: 16, style: .continuous)
                    .stroke(Color.cyan.opacity(0.35), lineWidth: 1)
            )

        case .speaking:
            Button {
                ai.handleHeroVoiceTap(settings: settings, session: session, speech: speech)
            } label: {
                HStack(spacing: 10) {
                    Image(systemName: "speaker.wave.2.fill")
                        .font(.body.weight(.semibold))
                        .foregroundStyle(.cyan)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(ai.lastAiReply.isEmpty ? ai.statusText : ai.lastAiReply)
                            .font(.subheadline.weight(.medium))
                            .foregroundStyle(.white)
                            .multilineTextAlignment(.leading)
                            .lineLimit(2)
                        Text(
                            ai.isContinuousArmed
                                ? L10n.tr("Auto-resumes listening after speaking · Tap to interrupt", "보고 끝나면 자동으로 다시 듣습니다 · 탭해 바로 말하기")
                                : L10n.tr("Tap to speak next command", "탭해서 다음 명령 말하기")
                        )
                            .font(.caption2)
                            .foregroundStyle(.cyan.opacity(0.85))
                    }
                    Spacer(minLength: 4)
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
                .background(Color(white: 0.10), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 16, style: .continuous)
                        .stroke(Color.cyan.opacity(0.38), lineWidth: 1)
                )
            }
            .buttonStyle(.plain)

        case .idle:
            if let err = speech.errorMessage, !err.isEmpty {
                HStack(spacing: 8) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(.orange)
                    Text(err)
                        .font(.caption)
                        .foregroundStyle(.white)
                        .lineLimit(2)
                    Spacer(minLength: 4)
                    Button {
                        speech.errorMessage = nil
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                            .foregroundStyle(.white.opacity(0.6))
                            .frame(width: 32, height: 32)
                    }
                    .accessibilityLabel(L10n.tr("Dismiss error", "오류 닫기"))
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(Color(white: 0.11), in: RoundedRectangle(cornerRadius: 14, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 14, style: .continuous)
                        .stroke(Color.orange.opacity(0.45), lineWidth: 1)
                )
            } else if !ai.statusText.isEmpty {
                let isErr = ai.statusText.hasPrefix("오류") || ai.statusText.hasPrefix("Error")
                HStack(spacing: 8) {
                    Image(systemName: isErr ? "exclamationmark.circle.fill" : "sparkles")
                        .foregroundStyle(isErr ? .red : .cyan)
                    Text(ai.statusText)
                        .font(.caption)
                        .foregroundStyle(.white)
                        .lineLimit(2)
                    Spacer(minLength: 4)
                    Button {
                        ai.statusText = ""
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                            .foregroundStyle(.white.opacity(0.6))
                            .frame(width: 32, height: 32)
                    }
                    .accessibilityLabel(L10n.tr("Dismiss status", "상태 닫기"))
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(Color(white: 0.10), in: RoundedRectangle(cornerRadius: 14, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 14, style: .continuous)
                        .stroke(Color.white.opacity(0.08), lineWidth: 1)
                )
            } else {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 8) {
                        ForEach(quickCommands, id: \.label) { item in
                            Button {
                                ai.start(promptOverride: item.prompt, settings: settings, session: session)
                            } label: {
                                Text(item.label)
                                    .font(.caption.weight(.semibold))
                                    .foregroundStyle(.white.opacity(0.9))
                                    .padding(.horizontal, 12)
                                    .frame(height: 34)
                                    .background(Color.white.opacity(0.09), in: Capsule())
                                    .overlay(
                                        Capsule().stroke(Color.white.opacity(0.08), lineWidth: 1)
                                    )
                            }
                            .buttonStyle(TactileScaleButtonStyle())
                        }
                    }
                }
            }
        }
    }

    // MARK: - Direct-Touch Mode Lower Deck (Useful Fallback Instead of Blank Space)

    private var directTouchSummaryDeck: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Label(L10n.tr("Direct Touch Mode", "직접 터치 모드"), systemImage: "hand.point.up.left.fill")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.cyan)
                Spacer()
                Button {
                    trackpadMode = true
                } label: {
                    Text(L10n.tr("Switch to Trackpad", "트랙패드로 전환"))
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(.white.opacity(0.85))
                        .padding(.horizontal, 10)
                        .frame(height: 28)
                        .background(Color.white.opacity(0.10), in: Capsule())
                }
            }

            if ai.logs.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text(L10n.tr("Tap or drag the PC screen above, or pinch with two fingers to zoom.", "위 PC 화면을 직접 탭·드래그하거나 두 손가락으로 확대하세요."))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Text(L10n.tr("Tap the bottom-center mic once for continuous hands-free voice control.", "하단 중앙 마이크를 한 번 누르면 말로 계속 조작할 수 있습니다."))
                        .font(.caption2)
                        .foregroundStyle(.secondary.opacity(0.85))
                }
                Spacer(minLength: 0)
            } else {
                ScrollView {
                    VStack(alignment: .leading, spacing: 6) {
                        ForEach(ai.logs.suffix(4)) { item in
                            HStack(alignment: .top, spacing: 6) {
                                Text("#\(item.step)")
                                    .font(.caption2.monospacedDigit())
                                    .foregroundStyle(.secondary)
                                Text(item.action)
                                    .font(.caption2.bold())
                                    .foregroundStyle(item.isError ? .red : .cyan)
                                Text(item.detail)
                                    .font(.caption2)
                                    .foregroundStyle(.white.opacity(0.9))
                                    .lineLimit(2)
                                Spacer(minLength: 0)
                            }
                        }
                    }
                }
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(Color(white: 0.085), in: RoundedRectangle(cornerRadius: 20, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 20, style: .continuous)
                .stroke(Color.white.opacity(0.08), lineWidth: 1)
        )
    }

    // MARK: - Portrait 5-Slot Fixed Bottom Hero Voice Dock (Zero Horizontal Scroll)

    private var portraitBottomHeroDock: some View {
        HStack(alignment: .bottom, spacing: 4) {
            dockActionSlot(
                icon: "keyboard",
                label: L10n.tr("Keys", "키보드"),
                active: showKeyboardBar
            ) {
                toggleKeyboard()
            }

            dockActionSlot(
                icon: "sparkles",
                label: L10n.tr("AI Log", "AI기록"),
                active: showAiSheet,
                badgeCount: ai.logs.count
            ) {
                showAiSheet = true
            }

            HeroVoiceButton(
                phase: voicePhase,
                continuousEnabled: settings.continuousVoiceMode,
                audioLevel: speech.audioLevel,
                orbSize: 68,
                compactLabel: false,
                reduceMotion: reduceMotion
            ) {
                ai.handleHeroVoiceTap(settings: settings, session: session, speech: speech)
            }
            .frame(width: 84)
            .offset(y: -4)

            dockActionSlot(
                icon: trackpadMode ? "hand.draw.fill" : "hand.point.up.left.fill",
                label: trackpadMode ? L10n.tr("Trackpad", "트랙패드") : L10n.tr("Touch", "직접터치"),
                active: trackpadMode
            ) {
                trackpadMode.toggle()
            }

            dockActionSlot(
                icon: "repeat",
                label: settings.continuousVoiceMode ? L10n.tr("Loop", "연속") : L10n.tr("Once", "1회"),
                active: settings.continuousVoiceMode,
                accent: ai.isContinuousArmed ? .green : .cyan
            ) {
                toggleContinuousVoiceSetting()
            }
        }
        .padding(.horizontal, 8)
        .padding(.top, 10)
        .padding(.bottom, 6)
        .background(
            Color(white: 0.06)
                .overlay(alignment: .top) {
                    Rectangle()
                        .fill(Color.white.opacity(0.08))
                        .frame(height: 1)
                }
                .ignoresSafeArea(edges: .bottom)
        )
    }

    private func dockActionSlot(
        icon: String,
        label: String,
        active: Bool,
        accent: Color = .cyan,
        badgeCount: Int = 0,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            VStack(spacing: 4) {
                ZStack(alignment: .topTrailing) {
                    Image(systemName: icon)
                        .font(.system(size: 18, weight: .semibold))
                        .frame(width: 28, height: 24)
                    if badgeCount > 0 {
                        Circle()
                            .fill(Color.cyan)
                            .frame(width: 6, height: 6)
                            .offset(x: 3, y: -1)
                    } else if active {
                        Circle()
                            .fill(accent)
                            .frame(width: 5, height: 5)
                            .offset(x: 4, y: -1)
                    }
                }
                Text(label)
                    .font(.caption2.weight(active ? .semibold : .medium))
                    .lineLimit(1)
                    .minimumScaleFactor(0.85)
            }
            .frame(maxWidth: .infinity, minHeight: 50)
            .foregroundStyle(active ? .white : Color.white.opacity(0.62))
            .background(
                active ? Color.white.opacity(0.08) : Color.clear,
                in: RoundedRectangle(cornerRadius: 12, style: .continuous)
            )
        }
        .buttonStyle(TactileScaleButtonStyle())
        .accessibilityLabel(label)
    }

    // MARK: - Landscape: Full-Height Video Left + Right-Side Vertical Control Rail

    private func landscapeLayout(size: CGSize) -> some View {
        HStack(spacing: 0) {
            // Left / Main Pane: Unobstructed full-bleed 16:9 PC viewport
            VStack(spacing: 0) {
                ZStack {
                    MetalVideoContainer(
                        session: session,
                        ai: ai,
                        trackpadMode: $trackpadMode,
                        hapticsEnabled: $settings.hapticsEnabled,
                        cursorNormalized: $cursorNormalized
                    )
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .clipped()

                    // Minimal top-left host capsule & bottom-center live transcript (only when active)
                    VStack(spacing: 6) {
                        if !railCollapsed {
                            HStack(spacing: 8) {
                                Button {
                                    dismiss()
                                } label: {
                                    Image(systemName: "chevron.left")
                                        .font(.caption.weight(.bold))
                                        .foregroundStyle(.white)
                                        .frame(width: 34, height: 34)
                                        .background(.ultraThinMaterial, in: Circle())
                                }
                                .frame(minWidth: 40, minHeight: 40)
                                .accessibilityLabel(L10n.tr("Close", "닫기"))

                                hostSwitcherPill

                                Spacer()
                            }
                            .padding(.horizontal, 10)
                            .padding(.top, 6)
                        }

                        if let banner = session.transferBanner {
                            Text(banner)
                                .font(.caption.weight(.medium))
                                .padding(.horizontal, 12)
                                .padding(.vertical, 4)
                                .background(Color.black.opacity(0.78), in: Capsule())
                                .foregroundStyle(.white)
                        }

                        Spacer()

                        if voicePhase != .idle || !ai.statusText.isEmpty || speech.errorMessage != nil {
                            voiceStatusStrip
                                .frame(maxWidth: 460)
                                .padding(.horizontal, 14)
                                .padding(.bottom, 8)
                        }
                    }
                }

                if showKeyboardBar {
                    KeyboardAccessoryBar(session: session, showTextField: $showTextField)
                        .transition(reduceMotion ? .opacity : .move(edge: .bottom).combined(with: .opacity))
                }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)

            // Right-Side Vertical Control Rail (Right-Hand Thumb Home)
            landscapeRightRail
        }
    }

    private var landscapeRightRail: some View {
        Group {
            if railCollapsed {
                VStack(spacing: 12) {
                    Button {
                        withAnimation(reduceMotion ? nil : .easeOut(duration: 0.2)) {
                            railCollapsed = false
                        }
                    } label: {
                        Image(systemName: "chevron.left")
                            .font(.caption.weight(.bold))
                            .foregroundStyle(.white)
                            .frame(width: 38, height: 38)
                            .background(Color.white.opacity(0.10), in: Circle())
                    }
                    .frame(minWidth: 44, minHeight: 44)
                    .accessibilityLabel(L10n.tr("Expand right toolbar", "우측 도구 펼치기"))

                    Spacer()

                    HeroVoiceButton(
                        phase: voicePhase,
                        continuousEnabled: settings.continuousVoiceMode,
                        audioLevel: speech.audioLevel,
                        orbSize: 48,
                        compactLabel: true,
                        reduceMotion: reduceMotion
                    ) {
                        ai.handleHeroVoiceTap(settings: settings, session: session, speech: speech)
                    }

                    Spacer()
                }
                .padding(.vertical, 10)
                .frame(width: 58)
            } else {
                VStack(spacing: 6) {
                    // Top utility pair: More Menu + Collapse Rail
                    HStack(spacing: 4) {
                        overflowMoreMenu
                            .scaleEffect(0.86)
                            .frame(width: 36, height: 36)

                        Button {
                            withAnimation(reduceMotion ? nil : .easeOut(duration: 0.2)) {
                                railCollapsed = true
                            }
                        } label: {
                            Image(systemName: "chevron.right")
                                .font(.caption.weight(.bold))
                                .foregroundStyle(.white.opacity(0.8))
                                .frame(width: 34, height: 34)
                                .background(Color.white.opacity(0.09), in: Circle())
                        }
                        .accessibilityLabel(L10n.tr("Collapse right toolbar", "우측 도구 접기"))
                    }

                    // Upper controls: Keyboard & AI Log
                    VStack(spacing: 4) {
                        railCompactButton(
                            icon: "keyboard",
                            label: L10n.tr("Keys", "키보드"),
                            active: showKeyboardBar
                        ) {
                            toggleKeyboard()
                        }

                        railCompactButton(
                            icon: "sparkles",
                            label: L10n.tr("AI Log", "AI기록"),
                            active: showAiSheet,
                            badgeCount: ai.logs.count
                        ) {
                            showAiSheet = true
                        }
                    }

                    Spacer(minLength: 4)

                    // Center-Right Thumb Home: Hero Voice / STOP Button
                    HeroVoiceButton(
                        phase: voicePhase,
                        continuousEnabled: settings.continuousVoiceMode,
                        audioLevel: speech.audioLevel,
                        orbSize: 62,
                        compactLabel: true,
                        reduceMotion: reduceMotion
                    ) {
                        ai.handleHeroVoiceTap(settings: settings, session: session, speech: speech)
                    }

                    Spacer(minLength: 4)

                    // Lower controls: Touch Mode & Continuous Voice Toggle
                    VStack(spacing: 4) {
                        railCompactButton(
                            icon: trackpadMode ? "hand.draw.fill" : "hand.point.up.left.fill",
                            label: trackpadMode ? L10n.tr("Trackpad", "트랙패드") : L10n.tr("Touch", "직접터치"),
                            active: trackpadMode
                        ) {
                            trackpadMode.toggle()
                        }

                        railCompactButton(
                            icon: "repeat",
                            label: settings.continuousVoiceMode ? L10n.tr("Loop", "연속") : L10n.tr("Once", "1회"),
                            active: settings.continuousVoiceMode,
                            accent: ai.isContinuousArmed ? .green : .cyan
                        ) {
                            toggleContinuousVoiceSetting()
                        }
                    }
                }
                .padding(.vertical, 8)
                .padding(.horizontal, 6)
                .frame(width: 84)
            }
        }
        .frame(maxHeight: .infinity)
        .background(
            Color(white: 0.06)
                .overlay(alignment: .leading) {
                    Rectangle()
                        .fill(Color.white.opacity(0.08))
                        .frame(width: 1)
                }
                .ignoresSafeArea(edges: [.trailing, .top, .bottom])
        )
    }

    private func railCompactButton(
        icon: String,
        label: String,
        active: Bool,
        accent: Color = .cyan,
        badgeCount: Int = 0,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            VStack(spacing: 2) {
                ZStack(alignment: .topTrailing) {
                    Image(systemName: icon)
                        .font(.system(size: 16, weight: .semibold))
                        .frame(width: 24, height: 20)
                    if badgeCount > 0 {
                        Circle()
                            .fill(Color.cyan)
                            .frame(width: 6, height: 6)
                            .offset(x: 3, y: -1)
                    } else if active {
                        Circle()
                            .fill(accent)
                            .frame(width: 5, height: 5)
                            .offset(x: 4, y: -1)
                    }
                }
                Text(label)
                    .font(.system(size: 10, weight: active ? .semibold : .medium))
                    .lineLimit(1)
                    .minimumScaleFactor(0.85)
            }
            .frame(maxWidth: .infinity, minHeight: 40)
            .foregroundStyle(active ? .white : Color.white.opacity(0.62))
            .background(
                active ? Color.white.opacity(0.09) : Color.white.opacity(0.03),
                in: RoundedRectangle(cornerRadius: 11, style: .continuous)
            )
        }
        .buttonStyle(TactileScaleButtonStyle())
        .accessibilityLabel(label)
    }

    // MARK: - Shared Actions

    private func toggleKeyboard() {
        let next = !showKeyboardBar
        if reduceMotion {
            showKeyboardBar = next
            showTextField = next
        } else {
            withAnimation(.easeOut(duration: 0.2)) {
                showKeyboardBar = next
                showTextField = next
            }
        }
    }

    private func toggleContinuousVoiceSetting() {
        settings.continuousVoiceMode.toggle()
        if !settings.continuousVoiceMode {
            ai.isContinuousArmed = false
            if speech.isRecording && speech.liveTranscript.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                ai.disarmContinuousVoice(
                    speech: speech,
                    status: L10n.tr("Switched to single-shot voice mode.", "1회 음성 모드로 전환했습니다.")
                )
            }
        } else {
            if settings.hapticsEnabled {
                UIImpactFeedbackGenerator(style: .light).impactOccurred()
            }
        }
    }
}

// MARK: - Hero Voice / STOP Morphing Button (Single Thumb Anchor)

private struct HeroVoiceButton: View {
    let phase: VoiceCompanionPhase
    let continuousEnabled: Bool
    let audioLevel: Float
    let orbSize: CGFloat
    let compactLabel: Bool
    let reduceMotion: Bool
    let action: () -> Void

    private var fillColor: Color {
        switch phase {
        case .idle: return .cyan
        case .listening: return .green
        case .executing: return .red
        case .speaking: return Color(red: 0.25, green: 0.48, blue: 0.96)
        }
    }

    private var iconColor: Color {
        switch phase {
        case .idle, .listening: return .black
        case .executing, .speaking: return .white
        }
    }

    private var iconName: String {
        switch phase {
        case .idle: return "mic.fill"
        case .listening: return "waveform"
        case .executing: return "stop.fill"
        case .speaking: return "speaker.wave.2.fill"
        }
    }

    private var titleText: String {
        switch phase {
        case .idle: return continuousEnabled ? L10n.tr("Speak", "말하기") : L10n.tr("Speak Once", "1회 말하기")
        case .listening: return L10n.tr("Listening", "듣는 중")
        case .executing: return "STOP"
        case .speaking: return L10n.tr("Speaking", "보고 중")
        }
    }

    var body: some View {
        Button(action: action) {
            VStack(spacing: compactLabel ? 3 : 4) {
                ZStack {
                    if phase == .listening {
                        let ringScale: CGFloat = reduceMotion ? 1.12 : (1.08 + CGFloat(audioLevel) * 0.28)
                        Circle()
                            .stroke(fillColor.opacity(0.42), lineWidth: 2.5)
                            .frame(width: orbSize, height: orbSize)
                            .scaleEffect(ringScale)
                            .animation(reduceMotion ? nil : .easeOut(duration: 0.12), value: audioLevel)
                    }

                    Circle()
                        .fill(fillColor)
                        .frame(width: orbSize, height: orbSize)
                        .shadow(color: Color.black.opacity(0.45), radius: 8, x: 0, y: 4)
                        .overlay(
                            Circle()
                                .stroke(Color.white.opacity(phase == .executing ? 0.35 : 0.18), lineWidth: 1)
                        )

                    Image(systemName: iconName)
                        .font(.system(size: orbSize * 0.38, weight: .bold))
                        .foregroundStyle(iconColor)
                        .contentTransition(.symbolEffect(.replace))
                }

                Text(titleText)
                    .font(compactLabel ? .system(size: 10, weight: .bold) : .caption2.bold())
                    .foregroundStyle(phase == .executing ? .red : (phase == .listening ? .green : .white))
                    .lineLimit(1)
            }
        }
        .buttonStyle(TactileScaleButtonStyle())
        .accessibilityLabel(titleText)
    }
}

// MARK: - Dedicated One-Handed Thumb Trackpad Deck (Portrait)

private struct RemoteTrackpadDeck: View {
    let session: MirrorSessionController
    @Binding var hapticsEnabled: Bool
    @Binding var cursorNormalized: CGPoint
    let onSwitchToDirectTouch: () -> Void

    var body: some View {
        VStack(spacing: 0) {
            // Subtle trackpad header
            HStack(spacing: 6) {
                Image(systemName: "hand.draw")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(.cyan.opacity(0.85))
                Text(L10n.tr("Trackpad", "트랙패드"))
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(Color.white.opacity(0.76))
                Spacer(minLength: 4)
                Text(L10n.tr("Move · Tap Click · 2-Finger Scroll", "이동 · 탭 클릭 · 2손가락 스크롤"))
                    .font(.caption2)
                    .foregroundStyle(Color.white.opacity(0.45))
                    .lineLimit(1)
                    .minimumScaleFactor(0.85)
            }
            .padding(.horizontal, 14)
            .padding(.top, 10)
            .padding(.bottom, 4)

            // Main high-precision gesture pad
            TrackpadSurfaceRepresentable(
                session: session,
                hapticsEnabled: $hapticsEnabled,
                cursorNormalized: $cursorNormalized
            )
            .frame(maxWidth: .infinity, maxHeight: .infinity)

            // Tactile Left / Right mouse button strip along lower edge of trackpad
            HStack(spacing: 1) {
                Button {
                    triggerClick(button: 1)
                } label: {
                    Text(L10n.tr("Left Click", "좌클릭"))
                        .font(.caption.weight(.medium))
                        .foregroundStyle(.white.opacity(0.75))
                        .frame(maxWidth: .infinity, minHeight: 38)
                        .background(Color.white.opacity(0.04))
                }
                .buttonStyle(TactileScaleButtonStyle())

                Rectangle()
                    .fill(Color.white.opacity(0.08))
                    .frame(width: 1, height: 24)

                Button {
                    triggerClick(button: 2)
                } label: {
                    Text(L10n.tr("Right Click", "우클릭"))
                        .font(.caption.weight(.medium))
                        .foregroundStyle(.white.opacity(0.75))
                        .frame(maxWidth: .infinity, minHeight: 38)
                        .background(Color.white.opacity(0.04))
                }
                .buttonStyle(TactileScaleButtonStyle())
            }
            .overlay(alignment: .top) {
                Rectangle()
                    .fill(Color.white.opacity(0.07))
                    .frame(height: 1)
            }
        }
        .background(Color(white: 0.09), in: RoundedRectangle(cornerRadius: 20, style: .continuous))
        .clipShape(RoundedRectangle(cornerRadius: 20, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 20, style: .continuous)
                .stroke(Color.white.opacity(0.09), lineWidth: 1)
        )
    }

    private func triggerClick(button: UInt8) {
        if hapticsEnabled {
            UIImpactFeedbackGenerator(style: button == 1 ? .light : .medium).impactOccurred()
        }
        let target = cursorNormalized
        DispatchQueue.global(qos: .userInteractive).async {
            session.sendClick(normX: target.x, normY: target.y, button: button, count: 1)
        }
    }
}

private struct TrackpadSurfaceRepresentable: UIViewRepresentable {
    let session: MirrorSessionController
    @Binding var hapticsEnabled: Bool
    @Binding var cursorNormalized: CGPoint

    func makeCoordinator() -> Coordinator {
        Coordinator(parent: self)
    }

    func makeUIView(context: Context) -> UIView {
        let view = UIView()
        view.backgroundColor = .clear
        view.isMultipleTouchEnabled = true

        let tap1 = UITapGestureRecognizer(target: context.coordinator, action: #selector(Coordinator.handleSingleTap(_:)))
        tap1.numberOfTapsRequired = 1
        tap1.numberOfTouchesRequired = 1
        view.addGestureRecognizer(tap1)

        let dblTap = UITapGestureRecognizer(target: context.coordinator, action: #selector(Coordinator.handleDoubleTap(_:)))
        dblTap.numberOfTapsRequired = 2
        dblTap.numberOfTouchesRequired = 1
        view.addGestureRecognizer(dblTap)
        tap1.require(toFail: dblTap)

        let tap2 = UITapGestureRecognizer(target: context.coordinator, action: #selector(Coordinator.handleTwoFingerTap(_:)))
        tap2.numberOfTapsRequired = 1
        tap2.numberOfTouchesRequired = 2
        view.addGestureRecognizer(tap2)

        let pan1 = UIPanGestureRecognizer(target: context.coordinator, action: #selector(Coordinator.handleOneFingerPan(_:)))
        pan1.minimumNumberOfTouches = 1
        pan1.maximumNumberOfTouches = 1
        view.addGestureRecognizer(pan1)

        let pan2 = UIPanGestureRecognizer(target: context.coordinator, action: #selector(Coordinator.handleTwoFingerScroll(_:)))
        pan2.minimumNumberOfTouches = 2
        pan2.maximumNumberOfTouches = 2
        view.addGestureRecognizer(pan2)

        let longPress = UILongPressGestureRecognizer(target: context.coordinator, action: #selector(Coordinator.handleLongPress(_:)))
        longPress.minimumPressDuration = 0.40
        view.addGestureRecognizer(longPress)

        return view
    }

    func updateUIView(_ uiView: UIView, context: Context) {
        context.coordinator.parent = self
    }

    final class Coordinator: NSObject {
        var parent: TrackpadSurfaceRepresentable
        private var lastPanPoint: CGPoint = .zero
        private var lastScrollY: CGFloat = 0
        private var dragActive = false

        init(parent: TrackpadSurfaceRepresentable) {
            self.parent = parent
        }

        private func haptic(_ style: UIImpactFeedbackGenerator.FeedbackStyle) {
            guard parent.hapticsEnabled else { return }
            UIImpactFeedbackGenerator(style: style).impactOccurred()
        }

        @objc func handleSingleTap(_ g: UITapGestureRecognizer) {
            let target = parent.cursorNormalized
            haptic(.light)
            DispatchQueue.global(qos: .userInteractive).async { [session = parent.session] in
                session.sendClick(normX: target.x, normY: target.y, button: 1, count: 1)
            }
        }

        @objc func handleDoubleTap(_ g: UITapGestureRecognizer) {
            let target = parent.cursorNormalized
            haptic(.medium)
            DispatchQueue.global(qos: .userInteractive).async { [session = parent.session] in
                session.sendClick(normX: target.x, normY: target.y, button: 1, count: 2)
            }
        }

        @objc func handleTwoFingerTap(_ g: UITapGestureRecognizer) {
            let target = parent.cursorNormalized
            haptic(.medium)
            DispatchQueue.global(qos: .userInteractive).async { [session = parent.session] in
                session.sendClick(normX: target.x, normY: target.y, button: 2, count: 1)
            }
        }

        @objc func handleOneFingerPan(_ g: UIPanGestureRecognizer) {
            guard let v = g.view else { return }
            let pt = g.translation(in: v)
            if g.state == .began {
                lastPanPoint = pt
                return
            }
            let dx = (pt.x - lastPanPoint.x) / max(v.bounds.width, 1) * 1.45
            let dy = (pt.y - lastPanPoint.y) / max(v.bounds.height, 1) * 1.45
            lastPanPoint = pt
            let nx = min(max(parent.cursorNormalized.x + dx, 0), 1)
            let ny = min(max(parent.cursorNormalized.y + dy, 0), 1)
            parent.cursorNormalized = CGPoint(x: nx, y: ny)
            parent.session.sendMouse(normX: nx, normY: ny, buttons: dragActive ? 1 : 0)
        }

        @objc func handleTwoFingerScroll(_ g: UIPanGestureRecognizer) {
            guard let v = g.view else { return }
            let tr = g.translation(in: v)
            if g.state == .began {
                lastScrollY = tr.y
                return
            }
            let delta = (tr.y - lastScrollY) * 2.4
            lastScrollY = tr.y
            let wheel = Int16(max(min(delta.rounded(), 600), -600))
            if wheel != 0 {
                parent.session.sendMouse(
                    normX: parent.cursorNormalized.x,
                    normY: parent.cursorNormalized.y,
                    buttons: 0,
                    wheelV: wheel
                )
            }
        }

        @objc func handleLongPress(_ g: UILongPressGestureRecognizer) {
            switch g.state {
            case .began:
                dragActive = true
                haptic(.medium)
                parent.session.sendMouse(normX: parent.cursorNormalized.x, normY: parent.cursorNormalized.y, buttons: 1)
            case .ended, .cancelled, .failed:
                dragActive = false
                parent.session.sendMouse(normX: parent.cursorNormalized.x, normY: parent.cursorNormalized.y, buttons: 0)
            default:
                break
            }
        }
    }
}

// MARK: - Live Audio Bars & Tactile Press Style

private struct LiveAudioBars: View {
    let level: Float
    let tint: Color
    let reduceMotion: Bool

    var body: some View {
        HStack(spacing: 3) {
            ForEach(0..<3, id: \.self) { idx in
                let weight: CGFloat = idx == 1 ? 1.0 : 0.65
                let h: CGFloat = reduceMotion ? 14 : max(6, min(22, 6 + CGFloat(level) * 18 * weight))
                Capsule()
                    .fill(tint)
                    .frame(width: 3.5, height: h)
                    .animation(reduceMotion ? nil : .easeOut(duration: 0.1), value: level)
            }
        }
        .frame(width: 18, height: 22)
    }
}

private struct TactileScaleButtonStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .scaleEffect(configuration.isPressed ? 0.96 : 1.0)
            .opacity(configuration.isPressed ? 0.88 : 1.0)
            .animation(.easeOut(duration: 0.14), value: configuration.isPressed)
    }
}
