//! The words of messages that do not come from the window's own text: capture errors, the update
//! dialogs and the notice that the app could not start.
//!
//! They stand beside Windows' own description of what went wrong, which is in the Windows display
//! language, so they follow it: Traditional Chinese when Windows is in Chinese, English in any
//! other language. The window itself is written in English (`ui/text.rs`).

use std::fmt::Display;
use std::sync::OnceLock;

use windows::Win32::Globalization::GetUserDefaultUILanguage;

/// Whether these messages are in Traditional Chinese. A test copy can be started with
/// `BACKTRACKING_TEST_LANGUAGE` set to `zh-Hant` or `en` to check either.
pub(crate) fn chinese() -> bool {
    static CHINESE: OnceLock<bool> = OnceLock::new();
    *CHINESE.get_or_init(|| {
        let asked = crate::startup::test_instance()
            .and_then(|_| std::env::var("BACKTRACKING_TEST_LANGUAGE").ok());
        match asked {
            Some(language) => language.eq_ignore_ascii_case("zh-Hant"),
            None => is_chinese(unsafe { GetUserDefaultUILanguage() }),
        }
    })
}

/// A Windows language identifier holds the language in its low ten bits, the region above them.
fn is_chinese(identifier: u16) -> bool {
    identifier & 0x3ff == 0x04
}

pub(crate) fn pick<'a>(english: &'a str, chinese: &'a str) -> &'a str {
    if self::chinese() { chinese } else { english }
}

/// What went wrong, and `detail` in the words of Windows.
pub(crate) fn with_detail(english: &str, chinese: &str, detail: impl Display) -> String {
    if self::chinese() {
        format!("{chinese}（{detail}）")
    } else {
        format!("{english}: {detail}")
    }
}

/// For `map_err`: what could not be done, followed by the error.
pub(crate) fn failed<E: Display>(
    english: &'static str,
    chinese: &'static str,
) -> impl Fn(E) -> String {
    move |error| with_detail(english, chinese, error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_chinese_region_reads_chinese_and_every_other_language_english() {
        // Taiwan, China, Hong Kong, Singapore, Macau.
        for identifier in [0x0404, 0x0804, 0x0c04, 0x1004, 0x1404] {
            assert!(is_chinese(identifier), "{identifier:#06x}");
        }
        // English, Japanese, Korean, German, French.
        for identifier in [0x0409, 0x0411, 0x0412, 0x0407, 0x040c] {
            assert!(!is_chinese(identifier), "{identifier:#06x}");
        }
    }

    /// People read these in the status line, an update dialog or a message box, so a Chinese
    /// message needs its English beside it. (`controller/layout.rs` has its own test.)
    #[test]
    fn every_chinese_message_has_an_english_one() {
        for (name, source) in [
            ("controller.rs", include_str!("controller.rs")),
            ("loopback.rs", include_str!("loopback.rs")),
            ("loopback/sources.rs", include_str!("loopback/sources.rs")),
            ("main.rs", include_str!("main.rs")),
            ("startup.rs", include_str!("startup.rs")),
            ("updater.rs", include_str!("updater.rs")),
            ("updater/dialog.rs", include_str!("updater/dialog.rs")),
            ("updater/install.rs", include_str!("updater/install.rs")),
        ] {
            let production = source.split("mod tests {").next().unwrap();
            assert_eq!(only_chinese(production), None, "{name}");
        }
    }

    #[test]
    fn a_message_in_chinese_alone_is_found_and_a_pair_is_not() {
        let pair = r#"Err(pick("Lost (again)", "已中斷").into())"#;
        let older = r#"const NOTE: &str = "Lost. / 已中斷。";"#;
        let branch = r#"if chinese() { format!("有新版本 v{version}") } else { other }"#;
        assert_eq!(
            only_chinese(&format!("{pair}\n{older}\n{branch}\n// 註解")),
            None
        );
        let alone = r#"return Err("已中斷".into());"#;
        assert_eq!(
            only_chinese(&format!("{pair}\n{alone}")).as_deref(),
            Some(alone)
        );
    }

    /// The first line of `code` with Chinese that is not in one of this module's pairs, a line
    /// that says the same in both languages, or a comment.
    fn only_chinese(code: &str) -> Option<String> {
        let mut rest = code.to_owned();
        for (start, open, close) in [
            ("pick(", '(', ')'),
            ("with_detail(", '(', ')'),
            ("failed(", '(', ')'),
            ("if chinese() {", '{', '}'),
        ] {
            while let Some(at) = rest.find(start) {
                let mut depth = 0;
                let end = rest[at..].char_indices().find_map(|(index, letter)| {
                    depth += i32::from(letter == open) - i32::from(letter == close);
                    (letter == close && depth == 0).then_some(at + index + 1)
                });
                rest.replace_range(at..end.unwrap_or(rest.len()), "");
            }
        }
        rest.lines()
            .map(str::trim)
            .find(|line| {
                line.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
                    && !line.starts_with("//")
                    && !line.contains(" / ")
            })
            .map(str::to_owned)
    }
}
