import LocalAuthentication
import SwiftUI

@main
struct ComputerMirrorMobileApp: App {
    @State private var settings = AppSettings()
    @State private var isUnlocked = false
    @State private var lockError: String?

    var body: some Scene {
        WindowGroup {
            Group {
                if settings.faceIdEnabled && !isUnlocked {
                    LockGateView(errorMessage: lockError) {
                        authenticate()
                    }
                } else {
                    #if DEBUG
                    if ProcessInfo.processInfo.arguments.contains("-CMDemoLandscape"),
                       let demoHost = settings.hosts.first {
                        RemoteSessionView(initialHost: demoHost, settings: settings)
                            .onAppear {
                                DispatchQueue.main.asyncAfter(deadline: .now() + 0.35) {
                                    if let scene = UIApplication.shared.connectedScenes.first as? UIWindowScene {
                                        scene.requestGeometryUpdate(.iOS(interfaceOrientations: .landscapeRight))
                                    }
                                }
                            }
                    } else if ProcessInfo.processInfo.arguments.contains("-CMDemoSession"),
                       let demoHost = settings.hosts.first {
                        RemoteSessionView(initialHost: demoHost, settings: settings)
                    } else {
                        HostListView(settings: settings)
                    }
                    #else
                    HostListView(settings: settings)
                    #endif
                }
            }
            .preferredColorScheme(.dark)
            .onAppear {
                if settings.faceIdEnabled && !isUnlocked {
                    authenticate()
                } else {
                    isUnlocked = true
                }
            }
        }
    }

    private func authenticate() {
        let context = LAContext()
        var err: NSError?
        guard context.canEvaluatePolicy(.deviceOwnerAuthentication, error: &err) else {
            isUnlocked = true
            return
        }
        context.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: "Computer Mirror Mobile 잠금 해제") { ok, evalErr in
            DispatchQueue.main.async {
                if ok {
                    isUnlocked = true
                    lockError = nil
                } else {
                    lockError = evalErr?.localizedDescription ?? "인증에 실패했습니다."
                }
            }
        }
    }
}

private struct LockGateView: View {
    let errorMessage: String?
    let onUnlock: () -> Void

    var body: some View {
        VStack(spacing: 20) {
            Image(systemName: "lock.shield.fill")
                .font(.largeTitle)
                .imageScale(.large)
                .foregroundStyle(.cyan)
            Text("Computer Mirror")
                .font(.title2.bold())
            Text("원격 호스트 접근 보호가 활성화되어 있습니다.")
                .font(.subheadline)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
            if let errorMessage {
                Text(errorMessage)
                    .font(.caption)
                    .foregroundStyle(.red)
            }
            Button("Face ID / 암호로 열기", action: onUnlock)
                .buttonStyle(.borderedProminent)
                .tint(.cyan)
                .controlSize(.large)
                .frame(minHeight: 44)
        }
        .padding(32)
    }
}
