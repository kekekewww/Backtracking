//! The words of every Backtracking window, in the language the user reads.
//!
//! The code writes each text in English: `tr("Clear capture")`. The Traditional Chinese stands in
//! `text/zh-Hant.strings`, under the English wording, so equal texts read the same in the Windows
//! app, the macOS app and the plug-in. The file has the format of macOS' own `Localizable.strings`
//! because the macOS app is built with it. A text without a translation is shown in English.
//!
//! The tests below read the sources of all three, and of the crates that run the add-ons. They find
//! a text that has no translation, and a translation that nothing uses.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::{Display, Write};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU8, Ordering};

static TRADITIONAL_CHINESE: &str = include_str!("../text/zh-Hant.strings");

type Table = HashMap<Cow<'static, str>, Cow<'static, str>>;

static TABLE: LazyLock<Table> = LazyLock::new(|| {
    // The tests read the file as well and refuse what is dropped here.
    entries(TRADITIONAL_CHINESE).flatten().collect()
});

/// The language of the windows, 0 being the first of [`Language::ALL`].
static CURRENT: AtomicU8 = AtomicU8::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    English,
    TraditionalChinese,
}

impl Language {
    const ALL: [Self; 2] = [Self::English, Self::TraditionalChinese];

    /// The language the windows are written in: English until [`Self::make_current`].
    pub fn current() -> Self {
        Self::ALL[usize::from(CURRENT.load(Ordering::Relaxed))]
    }

    /// Writes every window of this process in `self`, from the next frame on.
    pub fn make_current(self) {
        CURRENT.store(self as u8, Ordering::Relaxed);
    }

    /// The language for a tag such as `zh-Hant-TW` or `en`. Chinese of every region is
    /// Traditional Chinese, and every other language English.
    pub fn from_tag(tag: &str) -> Self {
        let language = tag.split(['-', '_']).next().unwrap_or_default();
        if language.eq_ignore_ascii_case("zh") {
            Self::TraditionalChinese
        } else {
            Self::English
        }
    }

    /// The tag that the settings and the add-ons know this language by.
    pub fn tag(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::TraditionalChinese => "zh-Hant",
        }
    }

    /// `english` in this language. It has to be a literal, which the tests look up.
    pub fn tr(self, english: &'static str) -> &'static str {
        self.translation(english).unwrap_or(english)
    }

    fn translation(self, english: &str) -> Option<&'static str> {
        match self {
            Self::English => None,
            Self::TraditionalChinese => TABLE.get(english).map(AsRef::as_ref),
        }
    }

    /// [`Self::tr`] with each `{name}` in the text replaced by the value of that name.
    pub fn tr_with(self, english: &'static str, values: &[(&str, &dyn Display)]) -> String {
        fill(self.tr(english), values)
    }

    /// A text that a crate without windows hands on with its values, such as the reason why an
    /// add-on does not run. The tests look those literals up as well. Any other text stays as it
    /// is: what the maker of an add-on did wrong is told in English.
    pub fn tr_any<'a>(
        self,
        english: &str,
        values: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> String {
        let values: Vec<_> = values.collect();
        let values: Vec<(&str, &dyn Display)> = values
            .iter()
            .map(|(name, value)| (*name, value as &dyn Display))
            .collect();
        let text = self.translation(english).unwrap_or(english);
        // Without values it can quote anything, braces as well.
        if values.is_empty() {
            return text.to_owned();
        }
        fill(text, &values)
    }

    pub fn seconds(self, count: u64) -> String {
        match count {
            1 => self.tr("1 second").to_owned(),
            _ => self.tr_with("{count} seconds", &[("count", &count)]),
        }
    }

    pub fn minutes(self, count: u64) -> String {
        match count {
            1 => self.tr("1 minute").to_owned(),
            _ => self.tr_with("{count} minutes", &[("count", &count)]),
        }
    }

    /// A length of time in whole seconds: "1 minute 56 seconds".
    pub fn duration(self, seconds: f64) -> String {
        let total = seconds.max(0.0).floor() as u64;
        match (total / 60, total % 60) {
            (0, seconds) => self.seconds(seconds),
            (minutes, 0) => self.minutes(minutes),
            (minutes, seconds) => {
                format!("{} {}", self.minutes(minutes), self.seconds(seconds))
            }
        }
    }
}

/// The language setting. Backtracking follows the system until the user picks a language.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LanguageChoice {
    #[default]
    System,
    Fixed(Language),
}

impl LanguageChoice {
    pub const ALL: [Self; 3] = [
        Self::System,
        Self::Fixed(Language::English),
        Self::Fixed(Language::TraditionalChinese),
    ];
    /// The name of the settings file that keeps the choice.
    pub const FILE: &'static str = "language";

    /// A language is named in itself, so its readers find it whatever the window is written in.
    pub fn label(self) -> &'static str {
        match self {
            Self::System => tr("Same as the system"),
            Self::Fixed(Language::English) => "English",
            Self::Fixed(Language::TraditionalChinese) => "繁體中文",
        }
    }

    /// The text of the settings file.
    pub fn preference(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Fixed(language) => language.tag(),
        }
    }

    /// The choice a settings file holds. One this version does not know follows the system.
    pub fn from_preference(text: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|choice| choice.preference() == text.trim())
            .unwrap_or_default()
    }

    pub fn language(self) -> Language {
        match self {
            Self::System => Language::of_system(),
            Self::Fixed(language) => language,
        }
    }
}

/// `english` in the language of the windows. It has to be a literal, which the tests look up.
pub fn tr(english: &'static str) -> &'static str {
    Language::current().tr(english)
}

/// [`tr`] with each `{name}` in the text replaced by the value of that name:
/// `tr_with("Could not open {file}: {error}", &[("file", &name), ("error", &error)])`.
pub fn tr_with(english: &'static str, values: &[(&str, &dyn Display)]) -> String {
    Language::current().tr_with(english, values)
}

fn fill(text: &str, values: &[(&str, &dyn Display)]) -> String {
    let mut rest = text;
    let mut filled = String::with_capacity(rest.len() + 32);
    while let Some((before, after)) = rest.split_once('{') {
        let Some((name, after)) = after.split_once('}') else {
            break;
        };
        filled.push_str(before);
        match values.iter().find(|(known, _)| *known == name) {
            Some((_, value)) => {
                let _ = write!(filled, "{value}");
            }
            None => debug_assert!(false, "{text:?} has no value for {name}"),
        }
        rest = after;
    }
    filled.push_str(rest);
    filled
}

/// The `"key" = "value";` lines of a `.strings` file, or the line a mistake is on.
fn entries(
    source: &'static str,
) -> impl Iterator<Item = Result<(Cow<'static, str>, Cow<'static, str>), usize>> {
    let mut rest = source;
    std::iter::from_fn(move || {
        rest = skip_space(rest);
        if rest.is_empty() {
            return None;
        }
        let line = 1 + source[..source.len() - rest.len()].matches('\n').count();
        let entry = (|| {
            let (key, after) = quoted(rest)?;
            let (value, after) = quoted(skip_space(skip_space(after).strip_prefix('=')?))?;
            rest = skip_space(after).strip_prefix(';')?;
            Some((key, value))
        })();
        if entry.is_none() {
            rest = "";
        }
        Some(entry.ok_or(line))
    })
}

fn skip_space(mut text: &str) -> &str {
    loop {
        text = text.trim_start();
        match text
            .strip_prefix("/*")
            .and_then(|text| text.split_once("*/"))
        {
            Some((_, after)) => text = after,
            None => return text,
        }
    }
}

/// The string `text` starts with, and what follows it.
fn quoted(text: &'static str) -> Option<(Cow<'static, str>, &'static str)> {
    let text = text.strip_prefix('"')?;
    let mut escaped = false;
    let end = text.find(|letter| {
        let end = letter == '"' && !escaped;
        escaped = letter == '\\' && !escaped;
        end
    })?;
    let (inside, after) = (&text[..end], &text[end + 1..]);
    if !inside.contains('\\') {
        return Some((inside.into(), after));
    }
    let mut plain = String::with_capacity(inside.len());
    let mut letters = inside.chars();
    while let Some(letter) = letters.next() {
        plain.push(match letter {
            '\\' => match letters.next()? {
                'n' => '\n',
                letter @ ('"' | '\\') => letter,
                _ => return None,
            },
            letter => letter,
        });
    }
    Some((plain.into(), after))
}

#[cfg(windows)]
impl Language {
    /// The language Windows itself is shown in.
    pub fn of_system() -> Self {
        Self::of_windows(unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() })
    }

    /// A Windows language identifier holds the language in its low ten bits, the region above
    /// them.
    fn of_windows(identifier: u16) -> Self {
        const CHINESE: u16 = 0x04;
        if identifier & 0x3ff == CHINESE {
            Self::TraditionalChinese
        } else {
            Self::English
        }
    }
}

#[cfg(target_os = "macos")]
impl Language {
    /// The first of the user's languages, or of those chosen for this app in System Settings.
    pub fn of_system() -> Self {
        preferred_language().map_or(Self::English, |tag| Self::from_tag(&tag))
    }
}

#[cfg(target_os = "macos")]
fn preferred_language() -> Option<String> {
    use std::ffi::{CStr, c_char, c_long, c_uchar, c_void};

    const UTF_8: u32 = 0x0800_0100;
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFLocaleCopyPreferredLanguages() -> *const c_void;
        fn CFArrayGetCount(array: *const c_void) -> c_long;
        fn CFArrayGetValueAtIndex(array: *const c_void, index: c_long) -> *const c_void;
        fn CFStringGetCString(
            string: *const c_void,
            buffer: *mut c_char,
            size: c_long,
            encoding: u32,
        ) -> c_uchar;
        fn CFRelease(object: *const c_void);
    }

    let mut tag = [0 as c_char; 64];
    // The array owns its strings, so nothing of it is used once it is released.
    let written = unsafe {
        let languages = CFLocaleCopyPreferredLanguages();
        if languages.is_null() {
            return None;
        }
        let written = CFArrayGetCount(languages) > 0
            && CFStringGetCString(
                CFArrayGetValueAtIndex(languages, 0),
                tag.as_mut_ptr(),
                tag.len() as c_long,
                UTF_8,
            ) != 0;
        CFRelease(languages);
        written
    };
    // CFStringGetCString ends what it writes with a NUL.
    written.then(|| {
        unsafe { CStr::from_ptr(tag.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    })
}

#[cfg(not(any(windows, target_os = "macos")))]
impl Language {
    pub fn of_system() -> Self {
        Self::English
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};

    use super::*;

    #[test]
    fn a_strings_file_is_read_entry_by_entry() {
        let text = "/* A note\r\n   over two lines */\r\n\"Quit\" = \"結束\";\r\n\r\n\
                    \"Say \\\"hi\\\"\\n\\\\\"=\"說「嗨」\\n\\\\\" ; /**/ \"a\" = \"\";";
        let read: Vec<_> = entries(text).map(Result::unwrap).collect();
        assert_eq!(
            read,
            [
                ("Quit".into(), "結束".into()),
                ("Say \"hi\"\n\\".into(), "說「嗨」\n\\".into()),
                ("a".into(), "".into()),
            ]
        );
        assert_eq!(entries(" \r\n/* nothing */\n").count(), 0);
        for (mistake, line) in [
            ("\"a\" = \"b\";\n\n\"c\" = \"d\"\n\"e\" = \"f\";", 3),
            ("\"a\" = \"b\";\r\n\"c\";", 2),
            ("\"a\\t\" = \"b\";", 1),
            ("\n\"a\" = \"b;", 2),
            ("a = b;", 1),
            ("/* open", 1),
        ] {
            assert_eq!(entries(mistake).last(), Some(Err(line)), "{mistake}");
        }
    }

    #[test]
    fn a_text_is_shown_in_the_language_or_as_the_code_has_it() {
        let (english, chinese) = (Language::English, Language::TraditionalChinese);
        assert_eq!(english.tr("Quit"), "Quit");
        assert_eq!(chinese.tr("Quit"), "結束");
        assert_eq!(chinese.tr("Not in the table"), "Not in the table");
        // A value is written as it is, also when it looks like a name.
        let values: [(&str, &dyn Display); 2] = [("count", &3), ("time", &"{count}")];
        assert_eq!(
            english.tr_with("{time}, {count} and {count}", &values),
            "{count}, 3 and 3"
        );
        assert_eq!(chinese.tr_with("{count} seconds", &values), "3 秒");
        assert_eq!(chinese.tr_with("Open { it", &values), "Open { it");
    }

    #[test]
    fn a_reason_from_another_crate_is_looked_up_and_any_other_text_stays() {
        let (english, chinese) = (Language::English, Language::TraditionalChinese);
        let stopped = String::from("The add-on is not running");
        assert_eq!(english.tr_any(&stopped, [].into_iter()), stopped);
        assert_eq!(
            chinese.tr_any(&stopped, [].into_iter()),
            "附加元件沒有在執行"
        );
        let ended = "It ended {count} times within 60 seconds, last with exit code {code}";
        let values = [("code", "9"), ("count", "3")];
        assert_eq!(
            english.tr_any(ended, values.into_iter()),
            "It ended 3 times within 60 seconds, last with exit code 9"
        );
        assert_eq!(
            chinese.tr_any(ended, values.into_iter()),
            "它在 60 秒內結束了 3 次，最後的結束代碼為 9"
        );
        for told in ["Invalid JSON: expected `{`", "{count} seconds of {what}"] {
            assert_eq!(chinese.tr_any(told, [].into_iter()), told);
        }
    }

    #[test]
    fn durations_read_as_plain_words_in_both_languages() {
        let english = |seconds| Language::English.duration(seconds);
        assert_eq!(english(0.0), "0 seconds");
        assert_eq!(english(1.0), "1 second");
        assert_eq!(english(59.9), "59 seconds");
        assert_eq!(english(60.0), "1 minute");
        assert_eq!(english(61.0), "1 minute 1 second");
        assert_eq!(english(279.4), "4 minutes 39 seconds");
        let chinese = |seconds| Language::TraditionalChinese.duration(seconds);
        assert_eq!(chinese(42.0), "42 秒");
        assert_eq!(chinese(120.0), "2 分鐘");
        assert_eq!(chinese(279.4), "4 分鐘 39 秒");
    }

    #[test]
    fn a_choice_is_kept_by_its_tag_and_an_unknown_one_follows_the_system() {
        for choice in LanguageChoice::ALL {
            assert_eq!(LanguageChoice::from_preference(choice.preference()), choice);
        }
        let choice = LanguageChoice::from_preference("zh-Hant\r\n");
        assert_eq!(choice.language(), Language::TraditionalChinese);
        for unknown in ["", "ja", "ZH-HANT"] {
            assert_eq!(
                LanguageChoice::from_preference(unknown),
                LanguageChoice::System
            );
        }
    }

    #[test]
    fn chinese_of_every_region_is_traditional_chinese() {
        for tag in ["zh", "zh-Hant-TW", "zh_HK", "ZH-cn", "zh-Hans"] {
            assert_eq!(
                Language::from_tag(tag),
                Language::TraditionalChinese,
                "{tag}"
            );
        }
        for tag in ["en", "en-GB", "ja-JP", "zhuang", ""] {
            assert_eq!(Language::from_tag(tag), Language::English, "{tag}");
        }
        // Taiwan, China, Hong Kong, Singapore and Macao, then English, Japanese and others.
        #[cfg(windows)]
        for (identifiers, language) in [
            (
                [0x0404, 0x0804, 0x0c04, 0x1004, 0x1404],
                Language::TraditionalChinese,
            ),
            ([0x0409, 0x0411, 0x0412, 0x0407, 0x040c], Language::English),
        ] {
            for identifier in identifiers {
                assert_eq!(
                    Language::of_windows(identifier),
                    language,
                    "{identifier:#x}"
                );
            }
        }
    }

    /// The code that shows texts, with what holds none for the user left out.
    fn sources() -> Vec<(PathBuf, &'static str)> {
        const TEST_FILES: [&str; 5] = [
            "harness.rs",
            "test_profile.rs",
            "addon_integration.rs",
            "testing.rs",
            "tests.rs",
        ];
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut folders: Vec<_> = [
            "crates/backtracking-ui/src",
            "desktop/windows/src",
            "desktop/macos",
            "plugins/backtracking-plugin/src",
            "crates/backtracking-addon/src",
            "crates/backtracking-addon-host/src",
        ]
        .map(|folder| root.join(folder))
        .into();
        let mut sources = Vec::new();
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(&folder).unwrap() {
                let path = entry.unwrap().path();
                let kind = path.extension().and_then(|kind| kind.to_str());
                let test = TEST_FILES.iter().any(|file| path.ends_with(file));
                if path.is_dir() && !path.ends_with("tests") && !path.ends_with("build") {
                    folders.push(path);
                } else if matches!(kind, Some("rs" | "swift")) && !test {
                    let text = std::fs::read_to_string(&path).unwrap();
                    let path = path.strip_prefix(&root).unwrap().to_owned();
                    sources.push((path, Box::leak(plain(&text).into_boxed_str()) as &str));
                }
            }
        }
        assert!(sources.len() > 40, "{}", sources.len());
        sources
    }

    /// `source` up to its tests, without comments and with every literal on one line. In Swift the
    /// tests stand in `#if` blocks.
    fn plain(source: &str) -> String {
        const TESTS: [&str; 2] = [
            "#if BACKTRACKING_CAPTURE_VERIFY",
            "#if BACKTRACKING_UPDATER_TESTS",
        ];
        let source = source.replace("\r\n", "\n");
        let end = source.find("\nmod tests {").unwrap_or(source.len());
        let mut text = String::with_capacity(end);
        let mut blocks = Vec::new();
        for line in source[..end].split('\n') {
            match line.trim() {
                condition if condition.starts_with("#if ") => {
                    blocks.push(TESTS.contains(&condition))
                }
                "#else" => *blocks.last_mut().unwrap() = false,
                "#endif" => drop(blocks.pop()),
                _ => {}
            }
            if line.trim_start().starts_with("//") || blocks.contains(&true) {
                // Keeps the count of the lines.
            } else if text.ends_with('\\') {
                text.pop();
                text.push_str(line.trim_start());
                continue;
            } else {
                text.push('\n');
                text.push_str(line);
                continue;
            }
            text.push('\n');
        }
        text
    }

    /// The top-level arguments of the call whose bracket was just opened.
    fn arguments(text: &'static str) -> Vec<&'static str> {
        let (mut depth, mut start, mut found) = (0, 0, Vec::new());
        let mut at = 0;
        while let Some(letter) = text[at..].chars().next() {
            if letter == '"' {
                let Some((_, after)) = quoted(&text[at..]) else {
                    break;
                };
                at = text.len() - after.len();
                continue;
            }
            match letter {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' if depth == 0 => {
                    found.push(text[start..at].trim());
                    found.retain(|argument| !argument.is_empty());
                    return found;
                }
                ')' | ']' | '}' => depth -= 1,
                ',' if depth == 0 => {
                    found.push(text[start..at].trim());
                    start = at + 1;
                }
                _ => {}
            }
            at += letter.len_utf8();
        }
        found
    }

    /// The `{names}` in `text`.
    fn names(text: &str) -> BTreeSet<&str> {
        text.split('{')
            .skip(1)
            .filter_map(|text| text.split_once('}'))
            .map(|(name, _)| name)
            .collect()
    }

    /// Every use of one of `functions` in `source`: the line it is on, the function and what
    /// follows its bracket.
    fn calls<'a>(
        source: &'static str,
        functions: &'a [&'a str],
    ) -> impl Iterator<Item = (usize, &'a str, &'static str)> + 'a {
        source.match_indices('(').filter_map(move |(at, _)| {
            let before = &source[..at];
            let function = *functions.iter().find(|name| {
                before.strip_suffix(**name).is_some_and(|before| {
                    !before.ends_with(|letter: char| letter.is_alphanumeric() || letter == '_')
                        && !before.ends_with("fn ")
                        && !before.ends_with("func ")
                })
            })?;
            let line = before.matches('\n').count();
            Some((line, function, &source[at + 1..]))
        })
    }

    #[test]
    fn every_text_has_a_translation_and_every_translation_a_text() {
        let mut problems = Vec::new();
        let mut table = BTreeMap::new();
        for entry in entries(TRADITIONAL_CHINESE) {
            match entry {
                Ok((english, chinese)) => {
                    if names(&english) != names(&chinese) {
                        problems.push(format!("{english:?} and {chinese:?} name other values"));
                    }
                    if table.insert(english.clone(), false).is_some() {
                        problems.push(format!("{english:?} is in the table twice"));
                    }
                }
                Err(line) => problems.push(format!("line {line} of the table is not an entry")),
            }
        }
        const SWIFT: [&str; 1] = ["tr"];
        const RUST: [&str; 6] = [
            "tr",
            "tr_with",
            "with_detail",
            "failed",
            "Error::shown",
            "Error::shown_with",
        ];
        for (path, source) in sources() {
            let swift = path.extension().is_some_and(|kind| kind == "swift");
            for (line, function, call) in calls(source, if swift { &SWIFT } else { &RUST }) {
                let place = format!("{}:{line}", path.display());
                let arguments = arguments(call);
                let Some((english, _)) = arguments.first().and_then(|first| quoted(first)) else {
                    // The functions themselves, which hand on what they were given.
                    let own = ["text.rs", "messages.rs", "Localization.swift"];
                    if !own.iter().any(|file| path.ends_with(file)) {
                        problems.push(format!("{place} translates something else than a literal"));
                    }
                    continue;
                };
                match table.get_mut(&english) {
                    Some(used) => *used = true,
                    None => problems.push(format!("{place} has no translation: {english:?}")),
                }
                let given: BTreeSet<_> =
                    match arguments
                        .get(1)
                        .filter(|_| swift || function.ends_with("_with"))
                    {
                        Some(values) => {
                            let values = values.trim_start_matches('&').trim_start_matches('[');
                            self::arguments(values)
                                .into_iter()
                                .filter_map(|value| quoted(value.trim_start_matches(['(', '\n', ' '])))
                                .map(|(name, _)| name)
                                .collect()
                        }
                        None => BTreeSet::new(),
                    };
                if !given.iter().map(AsRef::as_ref).eq(names(&english)) {
                    problems.push(format!("{place} gives {given:?} to {english:?}"));
                }
            }
        }
        problems.extend(
            table
                .into_iter()
                .filter(|(_, used)| !used)
                .map(|(english, _)| format!("nothing shows {english:?}")),
        );
        assert!(problems.is_empty(), "\n{}", problems.join("\n"));
    }

    /// What a literal says itself, without the values that Swift puts into it.
    fn said(literal: &str) -> String {
        let (mut depth, mut text) = (0, String::new());
        for part in literal.split_inclusive(['(', ')']) {
            if depth == 0 {
                text.push_str(part);
            }
            depth = match part.chars().last() {
                Some('(') if depth > 0 || part.ends_with("\\(") => depth + 1,
                Some(')') if depth > 0 => depth - 1,
                _ => depth,
            };
        }
        text
    }

    /// The usual ways of putting a text on the screen, called with a text of its own.
    #[test]
    fn no_text_is_shown_past_the_translations() {
        const SWIFT: [&str; 17] = [
            "CaptureError",
            "MessageError",
            "NSAttributedString",
            "NSButton",
            "NSMenu",
            "NSMenuItem",
            "NSTextField",
            "add",
            "addButton",
            "addItem",
            "optionField",
            "optionGroup",
            "optionNote",
            "setAccessibilityHelp",
            "setAccessibilityLabel",
            "setIcon",
            "withDetail",
        ];
        const SWIFT_VALUES: [&str; 6] = [
            ".toolTip",
            ".title",
            ".stringValue",
            ".messageText",
            ".informativeText",
            "notice",
        ];
        const RUST: [&str; 18] = [
            "label",
            "button",
            "small_button",
            "checkbox",
            "heading",
            "hyperlink_to",
            "selectable_label",
            "RichText::new",
            "CollapsingHeader::new",
            "Button::new",
            "Label::new",
            "on_hover_text",
            "on_disabled_hover_text",
            "options_field",
            "options_group_heading",
            "options_note",
            "options_value",
            "toolbar_button",
        ];
        // Names, and the marks before them, read the same in every language.
        const NAMES: [&str; 4] = ["Backtracking", "English", "繁體中文", "【Sender】"];
        let mut problems = Vec::new();
        for (path, source) in sources() {
            let mut shown = Vec::new();
            let shows = if path.extension().is_some_and(|kind| kind == "swift") {
                for (at, _) in source.match_indices(" = \"") {
                    if SWIFT_VALUES
                        .iter()
                        .any(|value| source[..at].ends_with(value))
                    {
                        let line = source[at + 3..].lines().next().unwrap();
                        shown.push((source[..at].matches('\n').count(), "=", line));
                    }
                }
                &SWIFT[..]
            } else {
                &RUST[..]
            };
            for (line, function, call) in calls(source, shows) {
                for argument in arguments(call) {
                    let argument = argument.trim_start_matches('&');
                    let argument = argument.strip_prefix("format!(").unwrap_or(argument);
                    // Swift names its arguments.
                    let (name, value) = argument.split_once(": ").unwrap_or_default();
                    let named = !name.is_empty() && name.chars().all(char::is_alphanumeric);
                    shown.push((line, function, if named { value } else { argument }));
                }
            }
            for (line, function, text) in shown {
                let text = said(text);
                let Some(text) = text
                    .strip_prefix('"')
                    .and_then(|text| text.split('"').next())
                else {
                    continue;
                };
                let word = text.split([' ', '…']).any(|word| {
                    word.len() > 2
                        && word.starts_with(|letter: char| letter.is_uppercase())
                        && word.chars().skip(1).all(|letter| letter.is_lowercase())
                });
                if word && !NAMES.contains(&text) {
                    problems.push(format!("{}:{line} {function} {text:?}", path.display()));
                }
            }
            for (at, _) in source.match_indices('"') {
                let chinese = |letter: char| ('\u{2e80}'..='\u{ffef}').contains(&letter);
                let Some((text, _)) = quoted(&source[at..]) else {
                    continue;
                };
                if text.contains(chinese)
                    && !text.contains('\n')
                    && !NAMES.iter().any(|name| text.contains(name))
                {
                    let line = source[..at].matches('\n').count();
                    problems.push(format!("{}:{line} {text:?}", path.display()));
                }
            }
        }
        assert!(problems.is_empty(), "\n{}", problems.join("\n"));
    }
}
