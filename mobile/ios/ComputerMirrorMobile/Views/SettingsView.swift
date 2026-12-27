import SwiftUI

struct SettingsView: View {
    @Bindable var settings: AppSettings
    @Environment(\.dismiss) private var dismiss

    @State private var aiApiKey = ""
    @State private var gatewayPin = ""
    @State private var showPrivacySheet = false

    var body: some View {
        NavigationStack {
            Form {
                Section(L10n.tr("Language / 언어", "언어 (Language)")) {
                    Picker(L10n.tr("App Language", "앱 언어"), selection: $settings.language) {
                        ForEach(AppLanguage.allCases) { lang in
                            Text(lang.displayLabel).tag(lang)
                        }
                    }
                }

                Section {
                    TextField(L10n.tr("Gateway URL", "게이트웨이 URL"), text: $settings.gatewayUrl)
                        .keyboardType(.URL)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                    SecureField(L10n.tr("6-digit PIN (Stored in Keychain)", "6자리 PIN (Keychain 보관)"), text: $gatewayPin)
                        .keyboardType(.numberPad)
                } header: {
                    Text(L10n.tr("Quick AI Remote Setup (6-digit PIN)", "AI 원격 제어 빠른 설정 (6자리 PIN 1회)"))
                } footer: {
                    Text(L10n.tr(
                        "Enter the 6-digit number from your PC's mobile-pin.txt once to use both CM-Native and DeskDive without a separate API key.",
                        "PC의 mobile-pin.txt 6자리 숫자만 1번 넣으면 별도 API Key 없이 CM-Native(모든 호스트)와 DeskDive가 둘 다 바로 동작합니다."
                    ))
                }

                Section(L10n.tr("Controls & Voice", "조작 및 음성")) {
                    Toggle(L10n.tr("Continuous Voice Mode (Auto re-listen)", "연속 대화 모드 (완료 후 자동 재청취)"), isOn: $settings.continuousVoiceMode)
                    Toggle(L10n.tr("Spoken Voice Replies (TTS)", "완료 결과 음성 안내 (TTS)"), isOn: $settings.voiceRepliesEnabled)
                    Toggle(L10n.tr("Face ID / Passcode App Lock", "Face ID / 암호 앱 잠금"), isOn: $settings.faceIdEnabled)
                    Toggle(L10n.tr("Keep Screen Awake During Session", "원격 중 화면 꺼짐 방지"), isOn: $settings.keepScreenAwake)
                    Toggle(L10n.tr("Default Input: Trackpad Mode", "기본 조작: 트랙패드 모드"), isOn: $settings.defaultTrackpadMode)
                    Toggle(L10n.tr("Touch Haptic Feedback", "터치 햅틱 피드백"), isOn: $settings.hapticsEnabled)
                }

                Section {
                    TextField("Chat Completions URL", text: $settings.aiDirectEndpoint)
                        .keyboardType(.URL)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                    TextField(L10n.tr("Model Name", "모델명"), text: $settings.aiModel)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                    SecureField(L10n.tr("Direct API Key (leave blank to use 6-digit PIN)", "직접 연결용 API Key (비워두면 6자리 PIN 사용)"), text: $aiApiKey)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                } header: {
                    Text(L10n.tr("Advanced · Direct Vision LLM (Optional)", "고급 · 직접 비전 LLM 연결 (선택)"))
                }

                Section {
                    Button(L10n.tr("Restore Default Hosts", "기본 호스트 복원")) {
                        settings.resetHostsToDefault()
                    }
                    .foregroundStyle(.orange)
                }

                Section(L10n.tr("About", "정보")) {
                    HStack {
                        Text(L10n.tr("Version", "버전"))
                        Spacer()
                        Text("1.0.0 (Build 4)")
                            .foregroundStyle(.secondary)
                    }
                    HStack {
                        Text(L10n.tr("Transport Engine", "전송 엔진"))
                        Spacer()
                        Text("Rust UDP+FEC · VideoToolbox · Metal")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Button(L10n.tr("Privacy Policy", "개인정보 처리방침 안내")) {
                        showPrivacySheet = true
                    }
                }
            }
            .navigationTitle(L10n.tr("Settings", "설정"))
            .sheet(isPresented: $showPrivacySheet) {
                PrivacyPolicySheet()
            }
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10n.tr("Done", "완료")) {
                        KeychainStore.set(aiApiKey, for: KeychainStore.aiApiKeyAccount)
                        KeychainStore.set(gatewayPin, for: KeychainStore.gatewayPinAccount)
                        dismiss()
                    }
                }
            }
            .onAppear {
                aiApiKey = KeychainStore.get(KeychainStore.aiApiKeyAccount) ?? ""
                gatewayPin = KeychainStore.get(KeychainStore.gatewayPinAccount) ?? ""
            }
        }
    }
}

private struct PrivacyPolicySheet: View {
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    Text(L10n.tr("Privacy Policy", "개인정보 처리방침 (Privacy Policy)"))
                        .font(.headline)
                    Text(L10n.tr(
                        "Computer Mirror Mobile uses zero tracking, ad SDKs, or third-party analytics.",
                        "Computer Mirror Mobile은 추적(Tracking), 광고 SDK, 제3자 분석 도구를 전혀 사용하지 않습니다."
                    ))
                    Text(L10n.tr(
                        "• Remote video, audio, and input travel directly over UDP+FEC only to hosts you configure on your local network or private VPN.",
                        "• 원격 화면·오디오·입력 데이터는 사용자가 지정한 로컬 네트워크/사설 VPN 호스트와 직접 UDP+FEC로만 통신합니다."
                    ))
                    Text(L10n.tr(
                        "• Host PSK passwords, Vision LLM API keys, and gateway PINs are stored encrypted only in your device's iOS Keychain.",
                        "• 호스트 PSK 비밀번호, Vision LLM API Key, 게이트웨이 PIN은 기기 내부 iOS Keychain에만 암호화 저장됩니다."
                    ))
                    Text(L10n.tr(
                        "• During AI control, JPEG screenshots are sent only to the HTTPS AI endpoint configured by you.",
                        "• AI 제어 실행 시 현재 화면 캡처(JPEG)는 사용자가 설정에 입력한 HTTPS AI 엔드포인트로만 전송됩니다."
                    ))
                    Text(L10n.tr(
                        "• Speech recognition activates only when you speak a command and converts audio to text via Apple's Speech framework.",
                        "• 음성 인식 기능은 음성 명령 입력 시에만 활성화되며 Apple Speech 프레임워크를 통해 텍스트로 변환됩니다."
                    ))
                }
                .font(.subheadline)
                .padding(20)
            }
            .navigationTitle(L10n.tr("Privacy", "개인정보 안내"))
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10n.tr("Close", "닫기")) { dismiss() }
                }
            }
        }
    }
}
