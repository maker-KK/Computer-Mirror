import SwiftUI

struct HostEditSheet: View {
    let existing: HostProfile?
    let onSave: (HostProfile, String) -> Void

    @Environment(\.dismiss) private var dismiss

    @State private var name = ""
    @State private var os: HostOS = .windows
    @State private var ip = ""
    @State private var lanIp = ""
    @State private var port = "48760"
    @State private var codec: CodecOption = .auto
    @State private var fps = 60
    @State private var bitrateMbps = 15
    @State private var fecPercent = 15
    @State private var psk = ""

    var body: some View {
        NavigationStack {
            Form {
                Section(L10n.tr("General", "기본 정보")) {
                    TextField(L10n.tr("Name (e.g. Desktop PC)", "이름 (예: Desktop PC)"), text: $name)
                    Picker("OS", selection: $os) {
                        ForEach(HostOS.allCases) { item in
                            Text(item.label).tag(item)
                        }
                    }
                    TextField(L10n.tr("Tailscale / Private IPv4", "Tailscale / 사설 IPv4"), text: $ip)
                        .keyboardType(.decimalPad)
                        .autocorrectionDisabled()
                    TextField(L10n.tr("Secondary LAN IPv4 (optional)", "LAN 보조 IPv4 (선택)"), text: $lanIp)
                        .keyboardType(.decimalPad)
                        .autocorrectionDisabled()
                    TextField(L10n.tr("Video UDP Port (default 48760)", "비디오 UDP 포트 (기본 48760)"), text: $port)
                        .keyboardType(.numberPad)
                }

                Section(L10n.tr("Stream Quality", "스트림 품질")) {
                    Picker(L10n.tr("Codec", "코덱"), selection: $codec) {
                        ForEach(CodecOption.allCases) { item in
                            Text(item.label).tag(item)
                        }
                    }
                    Stepper(L10n.tr("Frame Rate: \(fps) fps", "프레임: \(fps) fps"), value: $fps, in: 15...120, step: 15)
                    Stepper(L10n.tr("Bitrate: \(bitrateMbps) Mbps", "비트레이트: \(bitrateMbps) Mbps"), value: $bitrateMbps, in: 4...40, step: 1)
                    Stepper(L10n.tr("FEC Parity: \(fecPercent)%", "FEC 복구율: \(fecPercent)%"), value: $fecPercent, in: 0...40, step: 5)
                }

                Section(L10n.tr("Security (Saved in Keychain)", "보안 (Keychain 저장)")) {
                    SecureField(L10n.tr("Host PSK Password (optional)", "호스트 PSK 비밀번호 (선택)"), text: $psk)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                }
            }
            .navigationTitle(
                existing == nil
                    ? L10n.tr("Add Host", "호스트 추가")
                    : L10n.tr("Edit Host", "호스트 편집")
            )
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(L10n.tr("Cancel", "취소")) { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10n.tr("Save", "저장")) {
                        let id = existing?.id ?? UUID().uuidString.lowercased()
                        let cleanLan = lanIp.trimmingCharacters(in: .whitespacesAndNewlines)
                        let profile = HostProfile(
                            id: id,
                            name: name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? ip : name.trimmingCharacters(in: .whitespacesAndNewlines),
                            os: os,
                            ip: ip.trimmingCharacters(in: .whitespacesAndNewlines),
                            lanIp: cleanLan.isEmpty ? nil : cleanLan,
                            port: UInt16(port) ?? 48760,
                            codec: codec,
                            fps: UInt16(fps),
                            bitrateMbps: UInt16(bitrateMbps),
                            fecPercent: UInt8(fecPercent)
                        )
                        onSave(profile, psk)
                        dismiss()
                    }
                    .disabled(ip.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
            }
            .onAppear {
                if let e = existing {
                    name = e.name
                    os = e.os
                    ip = e.ip
                    lanIp = e.lanIp ?? ""
                    port = String(e.port)
                    codec = e.codec
                    fps = Int(e.fps)
                    bitrateMbps = Int(e.bitrateMbps)
                    fecPercent = Int(e.fecPercent)
                    psk = KeychainStore.get(KeychainStore.hostPskAccount(for: e.id)) ?? ""
                }
            }
        }
    }
}
