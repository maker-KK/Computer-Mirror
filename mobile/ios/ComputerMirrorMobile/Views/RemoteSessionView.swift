import SwiftUI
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
    @State private var showHud = true
    @State private var showKeyboardBar = false
    @State private var showTextField = false
    @State private var hardwareKeyActive = false
    @State private var showAiDrawer = false
    @State private var showFileImporter = false
    @State private var showSettings = false

    init(initialHost: HostProfile, settings: AppSettings) {
        self.initialHost = initialHost
        self.settings = settings
        _currentHost = State(initialValue: initialHost)
        _trackpadMode = State(initialValue: settings.defaultTrackpadMode)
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
                    landscapeLayout
                } else {
                    portraitLayout
                }
            }
        }
        .statusBarHidden(true)
        .onAppear {
            UIApplication.shared.isIdleTimerDisabled = settings.keepScreenAwake
            session.connect(to: currentHost)
        }
        .onDisappear {
            speech.cancel()
            ai.stopImmediately(settings: settings, session: session)
            session.disconnect()
            UIApplication.shared.isIdleTimerDisabled = false
        }
        .onChange(of: scenePhase) { _, phase in
            if phase == .background || phase == .inactive {
                speech.cancel()
                session.releaseAll()
            } else if phase == .active {
                session.requestIdr()
            }
        }
        .fileImporter(isPresented: $showFileImporter, allowedContentTypes: [.item]) { result in
            if case .success(let url) = result {
                session.uploadFile(url: url)
            }
        }
        .sheet(isPresented: $showSettings) {
            SettingsView(settings: settings)
        }
    }

    // MARK: - Portrait: Strict Zero-Overlap Split Layout (PC screen ALWAYS 100% visible)

    private var portraitLayout: some View {
        VStack(spacing: 0) {
            topBar
                .padding(.bottom, 4)
                .background(Color.black)

            if let banner = session.transferBanner {
                Text(banner)
                    .font(.caption.weight(.medium))
                    .padding(.horizontal, 12)
                    .padding(.vertical, 5)
                    .background(Color.white.opacity(0.14), in: Capsule())
                    .foregroundStyle(.white)
                    .padding(.bottom, 4)
            }

            // Live 16:9/remote viewport sits cleanly ABOVE all controls — NEVER obscured
            MetalVideoContainer(
                session: session,
                ai: ai,
                trackpadMode: $trackpadMode,
                hapticsEnabled: $settings.hapticsEnabled,
                cursorNormalized: $cursorNormalized
            )
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .frame(minHeight: 190)
            .clipped()

            if !showAiDrawer && (speech.isRecording || ai.isRunning || !ai.statusText.isEmpty) {
                floatingVoiceStatusPill
                    .padding(.horizontal, 10)
                    .padding(.vertical, 6)
            }

            if showAiDrawer {
                AiAgentPanelView(ai: ai, speech: speech, settings: settings, session: session)
                    .transition(.move(edge: .bottom).combined(with: .opacity))
            }

            if showKeyboardBar {
                KeyboardAccessoryBar(session: session, showTextField: $showTextField)
                    .transition(.move(edge: .bottom).combined(with: .opacity))
            }

            bottomDock
        }
    }

    // MARK: - Landscape: Unobstructed Side-by-Side Layout (Video + Optional Side AI Rail)

    private var landscapeLayout: some View {
        HStack(spacing: 0) {
            VStack(spacing: 0) {
                ZStack(alignment: .top) {
                    MetalVideoContainer(
                        session: session,
                        ai: ai,
                        trackpadMode: $trackpadMode,
                        hapticsEnabled: $settings.hapticsEnabled,
                        cursorNormalized: $cursorNormalized
                    )
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .clipped()

                    VStack(spacing: 4) {
                        if showHud {
                            topBar
                        } else {
                            collapsedLandscapeTopBar
                        }
                        if let banner = session.transferBanner {
                            Text(banner)
                                .font(.caption.weight(.medium))
                                .padding(.horizontal, 12)
                                .padding(.vertical, 4)
                                .background(Color.black.opacity(0.75), in: Capsule())
                                .foregroundStyle(.white)
                        }
                        Spacer()
                        if !showAiDrawer && (speech.isRecording || ai.isRunning || !ai.statusText.isEmpty) {
                            floatingVoiceStatusPill
                                .padding(.horizontal, 12)
                                .padding(.bottom, 6)
                        }
                    }
                }

                if showKeyboardBar {
                    KeyboardAccessoryBar(session: session, showTextField: $showTextField)
                }

                if showHud {
                    bottomDock
                }
            }

            if showAiDrawer {
                AiAgentPanelView(ai: ai, speech: speech, settings: settings, session: session)
                    .frame(width: 280)
                    .background(Color(.systemBackground).opacity(0.95))
                    .transition(.move(edge: .trailing).combined(with: .opacity))
            }
        }
    }

    private var collapsedLandscapeTopBar: some View {
        HStack {
            Button {
                showHud = true
            } label: {
                Image(systemName: "slider.horizontal.3")
                    .font(.caption.bold())
                    .frame(width: 34, height: 34)
                    .background(.ultraThinMaterial, in: Circle())
            }
            .accessibilityLabel("도구 막대 표시")

            Spacer()

            Button {
                triggerHandsFreeVoice()
            } label: {
                Image(systemName: speech.isRecording ? "waveform.circle.fill" : "mic.fill")
                    .font(.body.bold())
                    .frame(width: 40, height: 40)
                    .background(speech.isRecording ? Color.red : Color.cyan, in: Circle())
                    .foregroundStyle(speech.isRecording ? .white : .black)
            }
            .accessibilityLabel("말해서 바로 제어")

            Button {
                speech.cancel()
                ai.stopImmediately(settings: settings, session: session)
            } label: {
                Text("STOP")
                    .font(.caption2.bold())
                    .padding(.horizontal, 10)
                    .frame(height: 34)
                    .background(Color.red, in: Capsule())
                    .foregroundStyle(.white)
            }
            .accessibilityLabel("긴급 정지")
        }
        .padding(.horizontal, 10)
        .padding(.top, 6)
    }

    private func triggerHandsFreeVoice() {
        ai.stopSpeaking()
        speech.toggleHandsFree(
            onPartial: { text in
                ai.prompt = text
            },
            onCommit: { finalText in
                ai.start(promptOverride: finalText, settings: settings, session: session)
            }
        )
    }

    private var floatingVoiceStatusPill: some View {
        HStack(spacing: 8) {
            if speech.isRecording {
                Image(systemName: "waveform")
                    .foregroundStyle(.red)
                Text(speech.liveTranscript.isEmpty ? "말씀하세요... (멈추면 자동 실행)" : speech.liveTranscript)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.white)
                    .lineLimit(2)
            } else if ai.isRunning {
                ProgressView()
                    .tint(.cyan)
                    .scaleEffect(0.8)
                Text(ai.statusText)
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.white)
                    .lineLimit(2)
            } else {
                Image(systemName: "sparkles")
                    .foregroundStyle(.cyan)
                Text(ai.statusText)
                    .font(.caption)
                    .foregroundStyle(.white)
                    .lineLimit(2)
            }
            Spacer(minLength: 4)
            if !speech.isRecording && !ai.isRunning {
                Button {
                    ai.statusText = ""
                } label: {
                    Image(systemName: "xmark.circle.fill")
                        .foregroundStyle(.white.opacity(0.65))
                }
                .accessibilityLabel("상태 닫기")
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(Color.white.opacity(0.12), in: RoundedRectangle(cornerRadius: 12))
    }

    private var topBar: some View {
        HStack(spacing: 8) {
            Button {
                dismiss()
            } label: {
                Image(systemName: "chevron.left")
                    .font(.body.weight(.bold))
                    .frame(width: 38, height: 38)
                    .background(.ultraThinMaterial, in: Circle())
            }
            .accessibilityLabel("닫기")

            Menu {
                ForEach(settings.hosts) { h in
                    Button {
                        currentHost = h
                        session.connect(to: h)
                    } label: {
                        Label(h.name, systemImage: h.id == currentHost.id ? "checkmark" : h.os.systemImage)
                    }
                }
            } label: {
                HStack(spacing: 6) {
                    Circle()
                        .fill(session.telemetry.connected ? Color.green : Color.orange)
                        .frame(width: 8, height: 8)
                    Text(currentHost.name)
                        .font(.caption.weight(.bold))
                        .lineLimit(1)
                    if session.telemetry.connected {
                        Text("\(session.telemetry.codecName) \(Int(session.telemetry.fps.rounded()))fps \(String(format: "%.0f", session.telemetry.netMs))ms")
                            .font(.caption2.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                    Image(systemName: "chevron.down")
                        .font(.caption2)
                }
                .padding(.horizontal, 12)
                .frame(height: 36)
                .background(.ultraThinMaterial, in: Capsule())
            }

            Spacer()

            Button {
                showHud.toggle()
            } label: {
                Image(systemName: showHud ? "eye.slash" : "eye")
                    .font(.caption.weight(.semibold))
                    .frame(width: 34, height: 34)
                    .background(.ultraThinMaterial, in: Circle())
            }
            .accessibilityLabel("도구 막대 접기")

            // Always-visible emergency STOP kill-switch
            Button {
                speech.cancel()
                ai.stopImmediately(settings: settings, session: session)
            } label: {
                Label("STOP", systemImage: "stop.fill")
                    .font(.caption.bold())
                    .padding(.horizontal, 12)
                    .frame(height: 36)
                    .background(Color.red, in: Capsule())
                    .foregroundStyle(.white)
            }
            .accessibilityLabel("긴급 정지")
        }
        .padding(.horizontal, 10)
        .padding(.top, 6)
    }

    private var bottomDock: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                // One-tap Hands-Free Voice Remote Control right on main dock!
                Button {
                    triggerHandsFreeVoice()
                } label: {
                    VStack(spacing: 3) {
                        Image(systemName: speech.isRecording ? "waveform.circle.fill" : "mic.fill")
                            .font(.subheadline.weight(.bold))
                        Text(speech.isRecording ? "듣는중" : "말로제어")
                            .font(.caption2.bold())
                            .lineLimit(1)
                    }
                    .frame(minWidth: 62, minHeight: 44)
                    .padding(.horizontal, 8)
                    .background(speech.isRecording ? Color.red : Color.cyan, in: RoundedRectangle(cornerRadius: 10))
                    .foregroundStyle(speech.isRecording ? .white : .black)
                }
                .accessibilityLabel("말해서 바로 제어")

                dockButton(
                    icon: "sparkles",
                    label: "AI패널",
                    active: showAiDrawer
                ) {
                    if reduceMotion {
                        showAiDrawer.toggle()
                    } else {
                        withAnimation(.easeOut(duration: 0.18)) {
                            showAiDrawer.toggle()
                        }
                    }
                }

                dockButton(
                    icon: trackpadMode ? "hand.draw" : "hand.point.up.left",
                    label: trackpadMode ? "트랙패드" : "직접터치",
                    active: true
                ) {
                    trackpadMode.toggle()
                }

                dockButton(
                    icon: "keyboard",
                    label: "키보드",
                    active: showKeyboardBar
                ) {
                    if reduceMotion {
                        showKeyboardBar.toggle()
                        showTextField = showKeyboardBar
                    } else {
                        withAnimation(.easeOut(duration: 0.18)) {
                            showKeyboardBar.toggle()
                            showTextField = showKeyboardBar
                        }
                    }
                }

                dockButton(
                    icon: "doc.on.clipboard",
                    label: "붙여넣기",
                    active: false
                ) {
                    session.sendLocalClipboard()
                }

                dockButton(
                    icon: session.audioEnabled ? "speaker.wave.2.fill" : "speaker.slash",
                    label: "오디오",
                    active: session.audioEnabled
                ) {
                    session.toggleAudio()
                }

                if session.telemetry.monitorCount > 1 {
                    dockButton(
                        icon: "display.2",
                        label: "화면\(session.telemetry.monitorIdx + 1)",
                        active: false
                    ) {
                        session.switchMonitor()
                    }
                }

                dockButton(
                    icon: "paperclip",
                    label: "파일전송",
                    active: false
                ) {
                    showFileImporter = true
                }

                dockButton(
                    icon: session.controlEnabled ? "cursorarrow" : "eye",
                    label: session.controlEnabled ? "제어ON" : "보기전용",
                    active: session.controlEnabled
                ) {
                    session.toggleControl()
                }

                dockButton(
                    icon: "gearshape",
                    label: "설정",
                    active: false
                ) {
                    showSettings = true
                }
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 8)
        }
        .background(.ultraThinMaterial)
    }

    private func dockButton(icon: String, label: String, active: Bool, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            VStack(spacing: 3) {
                Image(systemName: icon)
                    .font(.subheadline.weight(.semibold))
                Text(label)
                    .font(.caption2)
                    .lineLimit(1)
            }
            .frame(minWidth: 54, minHeight: 44)
            .padding(.horizontal, 6)
            .background(active ? Color.cyan.opacity(0.24) : Color.white.opacity(0.08), in: RoundedRectangle(cornerRadius: 10))
            .foregroundStyle(active ? .cyan : .primary)
        }
    }
}
