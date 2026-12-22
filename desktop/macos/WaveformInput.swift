import AppKit
import Carbon

/// How far a swipe on a trackpad goes for one turn of a wheel, in points. A turn of the wheel
/// moves the waveform this far too (Windows `WHEEL_TURN`).
let wheelTurn: CGFloat = 48

/// One press of the left or right arrow key while there is a selection (Windows `FlagStep`).
struct FlagStep: Equatable {
    /// Shift moves the end flag, and without it the start flag moves.
    let end: Bool
    /// Thousandths of what is on show. To earlier audio is negative.
    let thousandths: Int

    init?(_ shortcut: RecorderShortcut) {
        let direction: Int
        switch Int(shortcut.code) {
        case kVK_LeftArrow: direction = -1
        case kVK_RightArrow: direction = 1
        default: return nil
        }
        // The arrow keys say by themselves that Fn is held.
        let held = shortcut.modifiers.subtracting(.function)
        guard held.isSubset(of: [.shift, .option]) else { return nil }
        end = held.contains(.shift)
        thousandths = direction * (held.contains(.option) ? 1 : 10)
    }

    /// `selection` with its flag moved, inside the `held` frames while `shown` of them are on
    /// show. A flag stops one frame before the other one.
    func applied(to selection: Range<UInt64>, shown: UInt64, held: Range<UInt64>) -> Range<UInt64> {
        let current = selection.clamped(to: held)
        guard !current.isEmpty else { return selection }
        let frames = max(1, shown * UInt64(thousandths.magnitude) / 1_000)
        func moved(_ flag: UInt64) -> UInt64 { thousandths < 0 ? flag - min(flag, frames) : flag + frames }
        if end {
            let last = min(max(moved(current.upperBound), current.lowerBound + 1), held.upperBound)
            return current.lowerBound..<last
        }
        let first = min(max(moved(current.lowerBound), held.lowerBound), current.upperBound - 1)
        return first..<current.upperBound
    }
}
