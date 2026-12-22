import Foundation

/// The language of the windows, which stays the same while Backtracking runs.
///
/// The code writes each text in English: `tr("Clear capture")`. The Traditional Chinese stands in
/// `crates/backtracking-ui/text/zh-Hant.strings`, which the Windows app and the plug-in read as well,
/// and `build.sh` puts it into this app. The tests of that crate look through the code here, too, for
/// a text without a translation.
enum AppLanguage: Equatable {
    case english, zhHant

    private(set) static var current = AppLanguage.english
    fileprivate private(set) static var texts: [String: String] = [:]

    /// The first of the user's languages. `Locale` would name the one chosen for this app alone.
    static var ofSystem: AppLanguage {
        let everywhere = UserDefaults.standard.persistentDomain(forName: UserDefaults.globalDomain)
        let languages = everywhere?[LanguageChoice.key] as? [String] ?? Locale.preferredLanguages
        return AppLanguage(tag: languages.first ?? "")
    }

    /// Chinese of every region is Traditional Chinese, and every other language English.
    init(tag: String) {
        let language = tag.prefix { $0 != "-" && $0 != "_" }
        self = language.lowercased() == "zh" ? .zhHant : .english
    }

    /// The tag that the add-ons know this language by.
    var tag: String { self == .zhHant ? "zh-Hant" : "en" }

    /// Writes the windows in this language. Called before the first of them is made.
    func makeCurrent() {
        Self.current = self
        Self.texts = self == .zhHant ? Self.traditionalChinese() : [:]
    }

    private static func traditionalChinese() -> [String: String] {
        #if BACKTRACKING_CAPTURE_VERIFY
        // The verification is a bare program, so it reads the file that the app is built with.
        let path = ProcessInfo.processInfo.environment["BACKTRACKING_VERIFY_STRINGS"]
        #else
        let path = Bundle.main.path(forResource: "Localizable", ofType: "strings", inDirectory: nil, forLocalization: "zh-Hant")
        #endif
        return path.flatMap { NSDictionary(contentsOfFile: $0) as? [String: String] } ?? [:]
    }
}

/// `english` in the language of the windows, with each `{name}` in it replaced by the value of that
/// name: `tr("Could not open {file}: {reason}", ["file": name, "reason": reason])`. The tests look the
/// text up, so it has to be one literal without interpolation.
func tr(_ english: String, _ values: [String: CustomStringConvertible] = [:]) -> String {
    var rest = Substring(AppLanguage.texts[english] ?? english)
    guard !values.isEmpty else { return String(rest) }
    var text = ""
    while let open = rest.firstIndex(of: "{"), let close = rest[open...].firstIndex(of: "}") {
        let name = String(rest[rest.index(after: open)..<close])
        assert(values[name] != nil, "\(english) has no value for \(name)")
        text += rest[..<open]
        text += values[name]?.description ?? ""
        rest = rest[rest.index(after: close)...]
    }
    return text + String(rest)
}

/// A text that the add-on host hands on with its values, such as the reason why an add-on does not
/// run. The tests look those up as well. Any other text stays as it is: what the maker of an add-on
/// did wrong is told in English.
func trAny(_ english: String, _ values: [String: String]) -> String {
    tr(english, values)
}

/// `problem`, followed by what the system says about it.
func withDetail(_ problem: String, _ detail: String) -> String {
    tr("{problem}: {detail}", ["problem": problem, "detail": detail])
}

/// Lengths of time in words, as the Windows app and the plug-in write them.
enum TimeText {
    static func seconds(_ count: UInt32) -> String {
        count == 1 ? tr("1 second") : tr("{count} seconds", ["count": count])
    }

    static func minutes(_ count: UInt32) -> String {
        count == 1 ? tr("1 minute") : tr("{count} minutes", ["count": count])
    }

    /// "1 minute 56 seconds"
    static func duration(_ total: UInt32) -> String {
        if total < 60 { return seconds(total) }
        if total % 60 == 0 { return minutes(total / 60) }
        return "\(minutes(total / 60)) \(seconds(total % 60))"
    }
}

/// The language setting. macOS keeps the languages chosen for one app alone in that app's own
/// settings, where System Settings > General > Language & Region changes them as well.
enum LanguageChoice: UInt32, CaseIterable {
    case system, english, zhHant

    static let key = "AppleLanguages"

    /// The choice that the app's own `languages` stand for.
    init(languages: [String]?) {
        switch languages?.first.map(AppLanguage.init(tag:)) {
        case .english?: self = .english
        case .zhHant?: self = .zhHant
        case nil: self = .system
        }
    }

    /// What is kept: nothing for the language of the system.
    var languages: [String]? {
        switch self {
        case .system: nil
        case .english: ["en"]
        case .zhHant: ["zh-Hant"]
        }
    }

    /// A language is named in itself, so its readers find it whatever the window is written in.
    var label: String {
        switch self {
        case .system: tr("Same as the system")
        case .english: "English"
        case .zhHant: "繁體中文"
        }
    }

    var language: AppLanguage {
        switch self {
        case .system: .ofSystem
        case .english: .english
        case .zhHant: .zhHant
        }
    }
}
