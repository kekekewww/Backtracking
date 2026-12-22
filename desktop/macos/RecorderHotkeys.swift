import AppKit
import Carbon

enum RecorderAction: String, Codable, CaseIterable {
    case globalSnapshot, toggleCapture, clear, undoClear, selectAll, cancelSelection, separateLanes
    case saveSnapshot, waveformOnly, keepOnTop, openOptions, quit

    var title: String {
        switch self {
        case .globalSnapshot: tr("Save snapshot from anywhere")
        case .toggleCapture: tr("Pause or resume capture")
        case .clear: tr("Clear capture")
        case .undoClear: tr("Undo clear")
        case .selectAll: tr("Select all")
        case .cancelSelection: tr("Cancel selection")
        case .separateLanes: tr("Edit separately")
        case .saveSnapshot: tr("Save snapshot")
        case .waveformOnly: tr("Show waveform only")
        case .keepOnTop: tr("Keep on top")
        case .openOptions: tr("Open Options")
        case .quit: tr("Quit")
        }
    }

    var presets: [RecorderShortcut] {
        switch self {
        case .globalSnapshot: [.init(code: RecorderShortcut.leftOfOne, modifiers: [.function], key: "Key left of 1")]
        case .toggleCapture: [.init(code: UInt16(kVK_Space), key: "Space")]
        case .clear: [.init(code: UInt16(kVK_ForwardDelete), key: "Forward Delete")]
        case .undoClear: [.commandZ]
        case .selectAll: [.commandA]
        case .cancelSelection: [.init(code: UInt16(kVK_Escape), key: "Esc"), .init(code: UInt16(kVK_Delete), key: "Backspace")]
        case .separateLanes: [.rightCommand]
        default: []
        }
    }
}

struct RecorderShortcut: Equatable, Codable {
    static let leftOfOne = UInt16.max
    static let rightCommand = Self(code: UInt16(kVK_RightCommand), key: "Right ⌘")
    static let commandZ = Self(code: UInt16(kVK_ANSI_Z), modifiers: [.command], key: "Z")
    static let commandA = Self(code: UInt16(kVK_ANSI_A), modifiers: [.command], key: "A")

    let code: UInt16
    private let flags: UInt
    /// Kept with the setting, in English in every language.
    let key: String

    var modifiers: NSEvent.ModifierFlags { NSEvent.ModifierFlags(rawValue: flags) }
    private static let allowed: NSEvent.ModifierFlags = [.command, .option, .control, .shift, .function]

    init(code: UInt16, modifiers: NSEvent.ModifierFlags = [], key: String) {
        self.code = code
        var filtered = modifiers.intersection(Self.allowed)
        // On compact keyboards the Fn key produces the standard Forward Delete event.
        if code == UInt16(kVK_ForwardDelete) { filtered.remove(.function) }
        flags = filtered.rawValue
        self.key = key
    }

    init(event: NSEvent) {
        let normalized = Self.normalizedCode(event.keyCode, type: Int16(LMGetKbdType()))
        let label: String
        switch normalized {
        case Self.leftOfOne: label = "Key left of 1"
        case UInt16(kVK_Space): label = "Space"
        case UInt16(kVK_Delete): label = "Backspace"
        case UInt16(kVK_ForwardDelete): label = "Forward Delete"
        case UInt16(kVK_Escape): label = "Esc"
        case UInt16(kVK_Tab): label = "Tab"
        case UInt16(kVK_Return), UInt16(kVK_ANSI_KeypadEnter): label = "Return"
        case UInt16(kVK_LeftArrow): label = "←"
        case UInt16(kVK_RightArrow): label = "→"
        case UInt16(kVK_UpArrow): label = "↑"
        case UInt16(kVK_DownArrow): label = "↓"
        default:
            let text = event.charactersIgnoringModifiers ?? ""
            if let scalar = text.unicodeScalars.first, (0xF704...0xF717).contains(scalar.value) {
                label = "F\(scalar.value - 0xF703)"
            } else {
                label = text.isEmpty || text.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) })
                    ? "Key \(event.keyCode)" : text.uppercased()
            }
        }
        self.init(code: normalized, modifiers: event.modifierFlags, key: label)
    }

    static func normalizedCode(_ code: UInt16, type: Int16) -> UInt16 {
        let grave = KBGetLayoutType(type) == UInt32(kKeyboardISO) ? kVK_ISO_Section : kVK_ANSI_Grave
        return code == UInt16(grave) ? leftOfOne : code
    }

    func matches(code: UInt16, modifiers: NSEvent.ModifierFlags) -> Bool {
        self == Self(code: code, modifiers: modifiers, key: "")
    }

    func bareKeyMatches(_ other: RecorderShortcut) -> Bool {
        modifiers.isEmpty && code == other.code
    }

    static func == (lhs: Self, rhs: Self) -> Bool { lhs.code == rhs.code && lhs.flags == rhs.flags }

    var title: String {
        let names: [(NSEvent.ModifierFlags, String)] = [
            (.function, "Fn/Globe"), (.control, "⌃"), (.option, "⌥"), (.shift, "⇧"), (.command, "⌘")
        ]
        return (names.compactMap { modifiers.contains($0.0) ? $0.1 : nil } + [keyTitle]).joined(separator: " + ")
    }

    private var keyTitle: String {
        switch code {
        case Self.leftOfOne: tr("Key left of 1")
        case Self.rightCommand.code: tr("Right ⌘")
        default: key
        }
    }

    func error(for action: RecorderAction) -> String? {
        if code == Self.rightCommand.code {
            return action == .separateLanes && self == Self.rightCommand
                ? nil : tr("A tap of Right Command works only for Edit separately.")
        }
        if code == UInt16(kVK_Escape) {
            return action == .cancelSelection && modifiers.isEmpty ? nil : tr("Escape is reserved for cancelling.")
        }
        if code == UInt16(kVK_Tab) { return tr("Tab moves keyboard focus.") }
        // The keys for undo and for selecting everything do the same here. In a text field they
        // stay the field's.
        if action == .undoClear, self == Self.commandZ { return nil }
        if action == .selectAll, self == Self.commandA { return nil }
        if modifiers.contains(.command), [
            kVK_ANSI_Q, kVK_ANSI_W, kVK_ANSI_X, kVK_ANSI_C, kVK_ANSI_V, kVK_ANSI_A, kVK_ANSI_Z
        ].contains(Int(code)) {
            return tr("macOS uses this shortcut.")
        }
        if action == .globalSnapshot, modifiers.intersection([.function, .control, .option, .command]).isEmpty {
            return tr("A system-wide shortcut needs Fn/Globe, Control, Option or Command.")
        }
        if flags & ~Self.allowed.rawValue != 0 || key.isEmpty || key.count > 40
            || (code > 127 && code != Self.leftOfOne) {
            return tr("This key combination is unavailable.")
        }
        return nil
    }
}

struct RecorderHotkeys {
    private(set) var bindings: [RecorderAction: [RecorderShortcut]]

    init(data: Data? = nil) {
        bindings = Dictionary(uniqueKeysWithValues: RecorderAction.allCases.map { ($0, $0.presets) })
        guard let data,
              let raw = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { return }

        // Package 11 / HK-22: decode per-action so a single malformed entry or conflict only resets
        // that action to its default; explicit [] remains cleared.
        var overrides: [RecorderAction: [RecorderShortcut]] = [:]
        let decoder = JSONDecoder()
        for (key, value) in raw {
            guard let action = RecorderAction(rawValue: key),
                  let array = value as? [Any] else { continue }
            if array.isEmpty {
                overrides[action] = []
                continue
            }
            var parsed: [RecorderShortcut] = []
            for item in array {
                if let itemData = try? JSONSerialization.data(withJSONObject: item),
                   let shortcut = try? decoder.decode(RecorderShortcut.self, from: itemData) {
                    parsed.append(shortcut)
                }
            }
            // Only an explicit empty array clears the action; if every entry was invalid, fall back to default.
            if !parsed.isEmpty {
                overrides[action] = parsed
            }
        }

        while true {
            var restored = RecorderHotkeys(defaultsOnly: true)
            for action in overrides.keys {
                restored.bindings[action] = []
            }
            var rejected: RecorderAction?
            for action in RecorderAction.allCases {
                guard let candidate = overrides[action] else { continue }
                if restored.set(candidate, for: action) != nil {
                    rejected = action
                    break
                }
            }
            if let rejected {
                overrides.removeValue(forKey: rejected)
            } else {
                self = restored
                return
            }
        }
    }

    private init(defaultsOnly: Bool) {
        bindings = Dictionary(uniqueKeysWithValues: RecorderAction.allCases.map { ($0, $0.presets) })
    }

    subscript(action: RecorderAction) -> [RecorderShortcut] { bindings[action] ?? [] }

    var data: Data? {
        try? JSONEncoder().encode(Dictionary(uniqueKeysWithValues: bindings.map { ($0.key.rawValue, $0.value) }))
    }

    func windowAction(for shortcut: RecorderShortcut) -> RecorderAction? {
        RecorderAction.allCases.first { $0 != .globalSnapshot && self[$0].contains(shortcut) }
    }

    /// Package 5 / HK-05: a bare cancel binding also matches when any modifiers are held or on key repeat,
    /// provided a selection/gesture can be cancelled. Right Command tap never cancels.
    func windowAction(for shortcut: RecorderShortcut, isRepeat: Bool, canCancel: Bool) -> RecorderAction? {
        if canCancel && shortcut.code != RecorderShortcut.rightCommand.code {
            if self[.cancelSelection].contains(where: { $0.bareKeyMatches(shortcut) }) {
                return .cancelSelection
            }
        }
        guard !isRepeat else { return nil }
        return windowAction(for: shortcut)
    }

    private func conflicts(_ a: RecorderShortcut, for actionA: RecorderAction,
                           with b: RecorderShortcut, for actionB: RecorderAction) -> Bool {
        if a == b { return true }
        let sameWindowScope = actionA != .globalSnapshot && actionB != .globalSnapshot
        guard sameWindowScope else { return false }
        if actionA == .cancelSelection && a.bareKeyMatches(b) { return true }
        if actionB == .cancelSelection && b.bareKeyMatches(a) { return true }
        return false
    }

    @discardableResult
    mutating func set(_ shortcuts: [RecorderShortcut], for action: RecorderAction) -> String? {
        guard shortcuts.count <= 2 else { return tr("An action can have two shortcuts at most.") }
        if shortcuts.count == 2, shortcuts[0] == shortcuts[1] { return tr("This action already has this shortcut.") }
        for shortcut in shortcuts {
            if let error = shortcut.error(for: action) { return error }
            if let other = RecorderAction.allCases.first(where: { other in
                other != action && self[other].contains(where: { conflicts(shortcut, for: action, with: $0, for: other) })
            }) {
                return tr("Already used by {action}.", ["action": other.title])
            }
        }
        bindings[action] = shortcuts
        return nil
    }
}
