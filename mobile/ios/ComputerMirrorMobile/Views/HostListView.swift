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
                    VStack(alignment: .leading, spacing: 6) {
                        HStack(spacing: 10) {
                            Image(systemName: "bolt.horizontal.circle.fill")
                                .font(.title2)
                                .foregroundStyle(.cyan)
                            VStack(alignment: .leading, spacing: 2) {
                                Text("네이티브 UDP + FEC · VideoToolbox")
                                    .font(.subheadline.weight(.semibold))
                                Text("게이트웨이 없이 60fps 직접 연결 · AI 원격 제어 통합")
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                        }
                    }
                    .padding(.vertical, 4)
                }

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
                                Label("삭제", systemImage: "trash")
                            }
                            Button {
                                editingHost = host
                            } label: {
                                Label("편집", systemImage: "pencil")
                            }
                            .tint(.blue)
                        }
                    }
                } header: {
                    HStack {
                        Text("호스트 목록")
                        Spacer()
                        Button {
                            probeAllHosts()
                        } label: {
                            Label(probing ? "측정 중..." : "RTT 점검", systemImage: "arrow.clockwise")
                                .font(.caption.weight(.semibold))
                        }
                        .disabled(probing)
                    }
                }

                Section("빠른 안내") {
                    VStack(alignment: .leading, spacing: 6) {
                        Label("iPhone Tailscale 앱이 켜져 있어야 사설 IP(100.x.x.x)로 연결됩니다.", systemImage: "network")
                        Label("원격 PC를 종료해도 바탕화면은 잠기지 않습니다.", systemImage: "lock.open")
                    }
                    .font(.caption)
                    .foregroundStyle(.secondary)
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
                    .accessibilityLabel("설정")
                }
                ToolbarItem(placement: .topBarTrailing) {
                    Button {
                        showAddHost = true
                    } label: {
                        Image(systemName: "plus")
                            .frame(minWidth: 44, minHeight: 44)
                    }
                    .accessibilityLabel("호스트 추가")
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
                    let ms = MirrorSessionController.probeRtt(ip: host.ip, port: host.port, timeoutMs: 350)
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

    var body: some View {
        HStack(spacing: 14) {
            ZStack {
                RoundedRectangle(cornerRadius: 12)
                    .fill(Color.cyan.opacity(0.16))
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
                    .minimumScaleFactor(0.82)
                Text("\(host.os.label) · \(host.ip):\(String(host.port))")
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .minimumScaleFactor(0.82)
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
            HStack(spacing: 4) {
                Circle().fill(.green).frame(width: 7, height: 7)
                Text("\(ms) ms")
                    .font(.caption.monospacedDigit().weight(.semibold))
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 4)
            .background(Color.green.opacity(0.16), in: Capsule())
            .foregroundStyle(.green)
        } else if probing {
            ProgressView()
                .scaleEffect(0.75)
        } else {
            Text("대기")
                .font(.caption.weight(.medium))
                .padding(.horizontal, 8)
                .padding(.vertical, 4)
                .background(Color.secondary.opacity(0.18), in: Capsule())
                .foregroundStyle(.secondary)
        }
    }
}
