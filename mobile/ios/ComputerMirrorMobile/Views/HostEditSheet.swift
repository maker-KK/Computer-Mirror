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
                Section("기본 정보") {
                    TextField("이름 (예: Surface)", text: $name)
                    Picker("OS", selection: $os) {
                        ForEach(HostOS.allCases) { item in
                            Text(item.label).tag(item)
                        }
                    }
                    TextField("Tailscale / 사설 IPv4", text: $ip)
                        .keyboardType(.decimalPad)
                        .autocorrectionDisabled()
                    TextField("LAN 보조 IPv4 (선택)", text: $lanIp)
                        .keyboardType(.decimalPad)
                        .autocorrectionDisabled()
                    TextField("비디오 UDP 포트 (기본 48760)", text: $port)
                        .keyboardType(.numberPad)
                }

                Section("스트림 품질") {
                    Picker("코덱", selection: $codec) {
                        ForEach(CodecOption.allCases) { item in
                            Text(item.label).tag(item)
                        }
                    }
                    Stepper("프레임: \(fps) fps", value: $fps, in: 15...120, step: 15)
                    Stepper("비트레이트: \(bitrateMbps) Mbps", value: $bitrateMbps, in: 4...40, step: 1)
                    Stepper("FEC 복구율: \(fecPercent)%", value: $fecPercent, in: 0...40, step: 5)
                }

                Section("보안 (Keychain 저장)") {
                    SecureField("호스트 PSK 비밀번호 (선택)", text: $psk)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                }
            }
            .navigationTitle(existing == nil ? "호스트 추가" : "호스트 편집")
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("취소") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("저장") {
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
