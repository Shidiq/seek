// A system-wide hotkey through Carbon's RegisterEventHotKey (no Accessibility
// permission needed).

import AppKit
import Carbon.HIToolbox

final class HotKey {
    struct Combo {
        let keyCode: UInt32
        let modifiers: UInt32  // Carbon modifier mask
        let display: String

        /// "hyper+space", "opt+space", "cmd+shift+k". `hyper` is ⌘⌃⌥⇧ (Karabiner's
        /// Caps Lock hyper key).
        static func parse(_ spec: String) -> Combo? {
            var mods: UInt32 = 0
            var symbols = ""
            var key: (UInt32, String)?
            for part in spec.lowercased().split(separator: "+").map({ $0.trimmingCharacters(in: .whitespaces) }) {
                switch part {
                case "cmd", "command": mods |= UInt32(cmdKey)
                case "opt", "option", "alt": mods |= UInt32(optionKey)
                case "ctrl", "control": mods |= UInt32(controlKey)
                case "shift": mods |= UInt32(shiftKey)
                case "hyper": mods |= UInt32(cmdKey | optionKey | controlKey | shiftKey)
                default:
                    guard let k = keys[part] else { return nil }
                    key = (k, part == "space" ? "Space" : part.uppercased())
                }
            }
            guard let key, mods != 0 else { return nil }
            let hyper = UInt32(cmdKey | optionKey | controlKey | shiftKey)
            if mods == hyper { return Combo(keyCode: key.0, modifiers: mods, display: "Hyper+" + key.1) }
            if mods & UInt32(controlKey) != 0 { symbols += "⌃" }
            if mods & UInt32(optionKey) != 0 { symbols += "⌥" }
            if mods & UInt32(shiftKey) != 0 { symbols += "⇧" }
            if mods & UInt32(cmdKey) != 0 { symbols += "⌘" }
            return Combo(keyCode: key.0, modifiers: mods, display: symbols + key.1)
        }

        private static let keys: [String: UInt32] = {
            var m: [String: UInt32] = ["space": UInt32(kVK_Space)]
            let letters: [UInt32] = [
                UInt32(kVK_ANSI_A), UInt32(kVK_ANSI_B), UInt32(kVK_ANSI_C), UInt32(kVK_ANSI_D),
                UInt32(kVK_ANSI_E), UInt32(kVK_ANSI_F), UInt32(kVK_ANSI_G), UInt32(kVK_ANSI_H),
                UInt32(kVK_ANSI_I), UInt32(kVK_ANSI_J), UInt32(kVK_ANSI_K), UInt32(kVK_ANSI_L),
                UInt32(kVK_ANSI_M), UInt32(kVK_ANSI_N), UInt32(kVK_ANSI_O), UInt32(kVK_ANSI_P),
                UInt32(kVK_ANSI_Q), UInt32(kVK_ANSI_R), UInt32(kVK_ANSI_S), UInt32(kVK_ANSI_T),
                UInt32(kVK_ANSI_U), UInt32(kVK_ANSI_V), UInt32(kVK_ANSI_W), UInt32(kVK_ANSI_X),
                UInt32(kVK_ANSI_Y), UInt32(kVK_ANSI_Z),
            ]
            for (i, code) in letters.enumerated() {
                m[String(UnicodeScalar(UInt8(97 + i)))] = code
            }
            let digits: [UInt32] = [
                UInt32(kVK_ANSI_0), UInt32(kVK_ANSI_1), UInt32(kVK_ANSI_2), UInt32(kVK_ANSI_3),
                UInt32(kVK_ANSI_4), UInt32(kVK_ANSI_5), UInt32(kVK_ANSI_6), UInt32(kVK_ANSI_7),
                UInt32(kVK_ANSI_8), UInt32(kVK_ANSI_9),
            ]
            for (i, code) in digits.enumerated() { m[String(i)] = code }
            return m
        }()
    }

    let combo: Combo
    private let action: () -> Void
    private var hotKeyRef: EventHotKeyRef?
    private var handlerRef: EventHandlerRef?

    /// `nil` when the combination is taken by another app.
    init?(_ combo: Combo, action: @escaping () -> Void) {
        self.combo = combo
        self.action = action

        var spec = EventTypeSpec(eventClass: OSType(kEventClassKeyboard), eventKind: UInt32(kEventHotKeyPressed))
        let me = Unmanaged.passUnretained(self).toOpaque()
        let installed = InstallEventHandler(GetApplicationEventTarget(), { _, _, userData in
            guard let userData else { return noErr }
            Unmanaged<HotKey>.fromOpaque(userData).takeUnretainedValue().action()
            return noErr
        }, 1, &spec, me, &handlerRef)
        guard installed == noErr else { return nil }

        let id = EventHotKeyID(signature: OSType(0x534B_4B59), id: 1)  // 'SKKY'
        let registered = RegisterEventHotKey(combo.keyCode, combo.modifiers, id, GetApplicationEventTarget(), 0, &hotKeyRef)
        guard registered == noErr else {
            if let handlerRef { RemoveEventHandler(handlerRef) }
            return nil
        }
    }

    deinit {
        if let hotKeyRef { UnregisterEventHotKey(hotKeyRef) }
        if let handlerRef { RemoveEventHandler(handlerRef) }
    }
}
