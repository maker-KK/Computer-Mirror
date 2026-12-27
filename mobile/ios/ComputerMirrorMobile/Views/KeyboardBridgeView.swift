import SwiftUI
import UIKit

/// Maps iOS hardware Bluetooth keyboard HID usage codes to Windows Set-1 scancodes + VK codes.
enum HidKeyMapper {
    static func map(_ usage: UIKeyboardHIDUsage) -> (scancode: UInt16, vk: UInt16, ext: Bool)? {
        switch usage {
        case .keyboardReturnOrEnter: return (0x1C, 0x0D, false)
        case .keyboardEscape: return (0x01, 0x1B, false)
        case .keyboardDeleteOrBackspace: return (0x0E, 0x08, false)
        case .keyboardTab: return (0x0F, 0x09, false)
        case .keyboardSpacebar: return (0x39, 0x20, false)
        case .keyboardDeleteForward: return (0x53, 0x2E, true)
        case .keyboardUpArrow: return (0x48, 0x26, true)
        case .keyboardDownArrow: return (0x50, 0x28, true)
        case .keyboardLeftArrow: return (0x4B, 0x25, true)
        case .keyboardRightArrow: return (0x4D, 0x27, true)
        case .keyboardHome: return (0x47, 0x24, true)
        case .keyboardEnd: return (0x4F, 0x23, true)
        case .keyboardPageUp: return (0x49, 0x21, true)
        case .keyboardPageDown: return (0x51, 0x22, true)
        case .keyboardLeftControl: return (0x1D, 0xA2, false)
        case .keyboardRightControl: return (0x1D, 0xA3, true)
        case .keyboardLeftAlt: return (0x38, 0xA4, false)
        case .keyboardRightAlt: return (0x38, 0xA5, true)
        case .keyboardLeftShift: return (0x2A, 0xA0, false)
        case .keyboardRightShift: return (0x36, 0xA1, false)
        case .keyboardLeftGUI: return (0x5B, 0x5B, true)
        case .keyboardRightGUI: return (0x5C, 0x5C, true)
        case .keyboardF1: return (0x3B, 0x70, false)
        case .keyboardF2: return (0x3C, 0x71, false)
        case .keyboardF3: return (0x3D, 0x72, false)
        case .keyboardF4: return (0x3E, 0x73, false)
        case .keyboardF5: return (0x3F, 0x74, false)
        case .keyboardF8: return (0x42, 0x77, false)
        case .keyboardF11: return (0x57, 0x7A, false)
        case .keyboardA: return (0x1E, 0x41, false)
        case .keyboardB: return (0x30, 0x42, false)
        case .keyboardC: return (0x2E, 0x43, false)
        case .keyboardD: return (0x20, 0x44, false)
        case .keyboardE: return (0x12, 0x45, false)
        case .keyboardF: return (0x21, 0x46, false)
        case .keyboardG: return (0x22, 0x47, false)
        case .keyboardH: return (0x23, 0x48, false)
        case .keyboardI: return (0x17, 0x49, false)
        case .keyboardJ: return (0x24, 0x4A, false)
        case .keyboardK: return (0x25, 0x4B, false)
        case .keyboardL: return (0x26, 0x4C, false)
        case .keyboardM: return (0x32, 0x4D, false)
        case .keyboardN: return (0x31, 0x4E, false)
        case .keyboardO: return (0x18, 0x4F, false)
        case .keyboardP: return (0x19, 0x50, false)
        case .keyboardQ: return (0x10, 0x51, false)
        case .keyboardR: return (0x13, 0x52, false)
        case .keyboardS: return (0x1F, 0x53, false)
        case .keyboardT: return (0x14, 0x54, false)
        case .keyboardU: return (0x16, 0x55, false)
        case .keyboardV: return (0x2F, 0x56, false)
        case .keyboardW: return (0x11, 0x57, false)
        case .keyboardX: return (0x2D, 0x58, false)
        case .keyboardY: return (0x15, 0x59, false)
        case .keyboardZ: return (0x2C, 0x5A, false)
        case .keyboard0: return (0x0B, 0x30, false)
        case .keyboard1: return (0x02, 0x31, false)
        case .keyboard2: return (0x03, 0x32, false)
        case .keyboard3: return (0x04, 0x33, false)
        case .keyboard4: return (0x05, 0x34, false)
        case .keyboard5: return (0x06, 0x35, false)
        case .keyboard6: return (0x07, 0x36, false)
        case .keyboard7: return (0x08, 0x37, false)
        case .keyboard8: return (0x09, 0x38, false)
        case .keyboard9: return (0x0A, 0x39, false)
        default: return nil
        }
    }
}

/// Captures external Bluetooth keyboard presses directly as physical scancodes.
struct HardwareKeyboardCapture: UIViewRepresentable {
    let session: MirrorSessionController
    @Binding var active: Bool

    func makeUIView(context: Context) -> KeyCaptureView {
        let v = KeyCaptureView()
        v.session = session
        return v
    }

    func updateUIView(_ uiView: KeyCaptureView, context: Context) {
        uiView.session = session
        if active && !uiView.isFirstResponder {
            uiView.becomeFirstResponder()
        } else if !active && uiView.isFirstResponder {
            uiView.resignFirstResponder()
        }
    }

    final class KeyCaptureView: UIView, UIKeyInput {
        weak var session: MirrorSessionController?
        var hasText: Bool { true }
        override var canBecomeFirstResponder: Bool { true }

        func insertText(_ text: String) {
            if text == "\n" {
                session?.sendKeyChord("enter")
            } else {
                session?.sendUnicodeText(text)
            }
        }

        func deleteBackward() {
            session?.sendKeyChord("backspace")
        }

        override func pressesBegan(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
            var handled = false
            for press in presses {
                if let key = press.key, let mapped = HidKeyMapper.map(key.keyCode) {
                    let flags: UInt8 = 1 | (mapped.ext ? 2 : 0)
                    session?.sendRawKey(flags: flags, scancode: mapped.scancode, vk: mapped.vk)
                    handled = true
                }
            }
            if !handled {
                super.pressesBegan(presses, with: event)
            }
        }

        override func pressesEnded(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
            var handled = false
            for press in presses {
                if let key = press.key, let mapped = HidKeyMapper.map(key.keyCode) {
                    let flags: UInt8 = mapped.ext ? 2 : 0
                    session?.sendRawKey(flags: flags, scancode: mapped.scancode, vk: mapped.vk)
                    handled = true
                }
            }
            if !handled {
                super.pressesEnded(presses, with: event)
            }
        }
    }
}

struct KeyboardAccessoryBar: View {
    let session: MirrorSessionController
    @State private var textDraft = ""
    @Binding var showTextField: Bool

    private let shortcuts: [(label: String, chord: String)] = [
        ("Esc", "esc"),
        ("Tab", "tab"),
        ("한/영", "hangul"),
        ("Enter", "enter"),
        ("Del", "del"),
        ("Ctrl+C", "ctrl+c"),
        ("Ctrl+V", "ctrl+v"),
        ("Ctrl+Z", "ctrl+z"),
        ("Alt+Tab", "alt+tab"),
        ("Win+D", "win+d"),
        ("F5", "f5"),
        ("↑", "up"),
        ("↓", "down"),
        ("←", "left"),
        ("→", "right"),
    ]

    var body: some View {
        VStack(spacing: 6) {
            if showTextField {
                HStack(spacing: 8) {
                    TextField(L10n.tr("Type text to send to remote PC", "원격 PC에 입력할 텍스트 (한글 지원)"), text: $textDraft)
                        .textFieldStyle(.roundedBorder)
                        .submitLabel(.send)
                        .onSubmit {
                            sendDraft()
                        }
                    Button(L10n.tr("Send", "전송")) {
                        sendDraft()
                    }
                    .buttonStyle(.borderedProminent)
                    .frame(minWidth: 44, minHeight: 44)
                }
                .padding(.horizontal, 10)
            }

            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 6) {
                    ForEach(shortcuts, id: \.chord) { item in
                        Button(item.label) {
                            session.sendKeyChord(item.chord)
                        }
                        .font(.caption.weight(.semibold))
                        .padding(.horizontal, 10)
                        .frame(minWidth: 44, minHeight: 36)
                        .background(Color(.secondarySystemBackground).opacity(0.92))
                        .clipShape(RoundedRectangle(cornerRadius: 8))
                    }
                }
                .padding(.horizontal, 10)
            }
        }
        .padding(.vertical, 6)
        .background(.ultraThinMaterial)
    }

    private func sendDraft() {
        let t = textDraft
        guard !t.isEmpty else { return }
        session.sendUnicodeText(t)
        textDraft = ""
    }
}
