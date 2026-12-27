import SwiftUI

struct HostListView: View {
    @Bindable var settings: AppSettings

    @State private var rttMap: [String: Int?] = [:]
    @State private var probing = false
    @State private var selectedHost: HostProfile?
    @State private var editingHost: HostProfile?
    @State private var showAddHost = false
    @State private var showSettings = false

    var body: some View {
        NavigationStack {
            List {
                Section {
                    ForEach(settings.hosts) { host in
                        Button {
                            selectedHost = host
                        } label: {
                            HostRowCard(host: host, rttMs: rttMap[host.id] ?? nil, probing: probing)
                        }
                        .buttonStyle(.plain)
                        .swipeActions(edge: .trailing) {
                            Button(role: .destructive) {
                                if let idx = settings.hosts.firstIndex(where: { $0.id == host.id }) {
                                    settings.hosts.remove(at: idx)
                                }
                            } label: {
                                Label(L10n.tr("Delete", "삭제"), systemImage: "trash")
                            }
                            Button {
                                editingHost = host
                            } label: {
                                Label(L10n.tr("Edit", "편집"), systemImage: "pencil")
                            }
                            .tint(.blue)
                        }
                    }
                } header: {
                    HStack {
                        Text(L10n.tr("Hosts", "호스트 목록"))
                        Spacer()
                        Button {
                            probeAllHosts()
                        } label: {
                            Label(
                                probing ? L10n.tr("Probing…", "측정 중…") : L10n.tr("Check RTT", "RTT 점검"),
                                systemImage: "arrow.clockwise"
                            )
                                .font(.caption.weight(.semibold))
                        }
                        .disabled(probing)
                    }
                } footer: {
                    Text(L10n.tr(
                        "Keep your private VPN (e.g. Tailscale) active to reach private IPs (100.x.x.x). After connecting, tap the center mic to start hands-free voice control.",
                        "iPhone Tailscale 앱이 켜져 있어야 사설 IP(100.x.x.x)로 연결됩니다. 접속 후 하단 중앙 마이크로 연속 음성 제어를 바로 시작할 수 있습니다."
                    ))
                        .font(.caption)
                }
            }
            .listStyle(.insetGrouped)
            .navigationTitle("Computer Mirror")
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button {
                        showSettings = true
                    } label: {
                        Image(systemName: "gearshape")
                            .frame(minWidth: 44, minHeight: 44)
                    }
                    .accessibilityLabel(L10n.tr("Settings", "설정"))
                }
                ToolbarItem(placement: .topBarTrailing) {
                    Button {
                        showAddHost = true
                    } label: {
                        Image(systemName: "plus")
                            .frame(minWidth: 44, minHeight: 44)
                    }
                    .accessibilityLabel(L10n.tr("Add Host", "호스트 추가"))
                }
            }
            .refreshable {
                probeAllHosts()
            }
            .onAppear {
                probeAllHosts()
            }
            .fullScreenCover(item: $selectedHost) { host in
                RemoteSessionView(initialHost: host, settings: settings)
            }
            .sheet(isPresented: $showAddHost) {
                HostEditSheet(existing: nil) { saved, psk in
                    settings.upsertHost(saved)
                    KeychainStore.set(psk, for: KeychainStore.hostPskAccount(for: saved.id))
                    probeAllHosts()
                }
            }
            .sheet(item: $editingHost) { host in
                HostEditSheet(existing: host) { saved, psk in
                    settings.upsertHost(saved)
                    KeychainStore.set(psk, for: KeychainStore.hostPskAccount(for: saved.id))
                    probeAllHosts()
                }
            }
            .sheet(isPresented: $showSettings) {
                SettingsView(settings: settings)
            }
        }
    }

    private func probeAllHosts() {
        guard !probing else { return }
        probing = true
        let list = settings.hosts
        DispatchQueue.global(qos: .utility).async {
            var next: [String: Int?] = [:]
            let group = DispatchGroup()
            let lock = NSLock()
            for host in list {
                group.enter()
                DispatchQueue.global(qos: .utility).async {
                    let ms = MirrorSessionController.probeRtt(ip: host.ip, port: host.port, timeoutMs: 450)
                    lock.lock()
                    next[host.id] = ms
                    lock.unlock()
                    group.leave()
                }
            }
            group.wait()
            DispatchQueue.main.async {
                rttMap = next
                probing = false
            }
        }
    }
}

private struct HostRowCard: View {
    let host: HostProfile
    let rttMs: Int?
    let probing: Bool

    private func rttColor(for ms: Int) -> Color {
        if ms <= 65 { return .green }
        if ms <= 150 { return .yellow }
        return .orange
    }

    var body: some View {
        HStack(spacing: 14) {
            ZStack {
                RoundedRectangle(cornerRadius: 12, style: .continuous)
                    .fill(Color.cyan.opacity(0.14))
                    .frame(width: 44, height: 44)
                Image(systemName: host.os.systemImage)
                    .font(.title3)
                    .foregroundStyle(.cyan)
            }
            VStack(alignment: .leading, spacing: 3) {
                Text(host.name)
                    .font(.body.weight(.semibold))
                    .foregroundStyle(.primary)
                    .lineLimit(1)
                    .minimumScaleFactor(0.78)
                Text(host.port == 48760 ? "\(host.os.label) · \(host.ip)" : "\(host.os.label) · \(host.ip):\(String(host.port))")
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .minimumScaleFactor(0.78)
            }
            Spacer(minLength: 4)
            statusBadge
                .fixedSize()
        }
        .padding(.vertical, 6)
        .contentShape(Rectangle())
    }

    @ViewBuilder
    private var statusBadge: some View {
        if let ms = rttMs {
            let tint = rttColor(for: ms)
            HStack(spacing: 4) {
                Circle().fill(tint).frame(width: 7, height: 7)
                Text("\(ms) ms")
                    .font(.caption.monospacedDigit().weight(.semibold))
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 4)
            .background(tint.opacity(0.16), in: Capsule())
            .foregroundStyle(tint)
        } else if probing {
            ProgressView()
                .scaleEffect(0.75)
        } else {
            Text(L10n.tr("Idle", "대기"))
                .font(.caption.weight(.medium))
                .padding(.horizontal, 8)
                .padding(.vertical, 4)
                .background(Color.secondary.opacity(0.18), in: Capsule())
                .foregroundStyle(.secondary)
        }
    }
}
