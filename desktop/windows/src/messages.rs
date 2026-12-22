//! Messages that end with another program's words: what went wrong, then the reason that
//! Windows or a library gives for it.

use std::fmt::Display;

use backtracking_addon::Error;
use backtracking_ui::text::{Language, tr, tr_with};

/// `problem` in the language of the windows, and `detail` as it came. Like the text of `tr`,
/// `problem` has to be a literal.
pub(crate) fn with_detail(problem: &'static str, detail: impl Display) -> String {
    tr_with(
        "{problem}: {detail}",
        &[("problem", &tr(problem)), ("detail", &detail)],
    )
}

/// For `map_err`: what could not be done, followed by the error.
pub(crate) fn failed<E: Display>(problem: &'static str) -> impl Fn(E) -> String {
    move |error| with_detail(problem, error)
}

/// Why the add-on manager refused something, or why an add-on does not run.
pub(crate) fn reason(language: Language, error: &Error) -> String {
    language.tr_any(error.text(), error.values())
}
