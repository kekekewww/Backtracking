//! Shared contract types and local connections for Backtracking add-ons.

pub mod client;
pub mod host;
pub mod manifest;
#[cfg(feature = "install")]
pub mod package;
pub mod protocol;
mod transport;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::{self, Display};

/// An invalid package, message, or failed local operation, told in English.
///
/// Backtracking shows some of these to its user, who may read another language. [`Error::shown`]
/// and [`Error::shown_with`] make those: the values in such a text stay apart from it, so that it
/// can be looked up in a translation. [`Error::new`] is for the author of an add-on.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Error {
    text: Cow<'static, str>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    values: BTreeMap<Cow<'static, str>, String>,
}

impl Error {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            text: Cow::Owned(message.into()),
            values: BTreeMap::new(),
        }
    }

    /// A text for the user of Backtracking. It has to be a literal, which the tests of
    /// `backtracking-ui` look up in the translations.
    pub fn shown(text: &'static str) -> Self {
        Self::shown_with(text, &[])
    }

    /// [`Error::shown`] with each `{name}` in the text replaced by the value of that name:
    /// `Error::shown_with("Cannot replace {folder}", &[("folder", &folder)])`.
    pub fn shown_with(text: &'static str, values: &[(&'static str, &dyn Display)]) -> Self {
        Self {
            text: Cow::Borrowed(text),
            values: values
                .iter()
                .map(|(name, value)| (Cow::Borrowed(*name), value.to_string()))
                .collect(),
        }
    }

    /// Made for the user, by [`Error::shown`] or [`Error::shown_with`].
    #[cfg(feature = "install")]
    fn is_shown(&self) -> bool {
        matches!(self.text, Cow::Borrowed(_))
    }

    /// The English text, with `{names}` where [`Error::values`] belong.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The values in [`Error::text`], by name.
    pub fn values(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values
            .iter()
            .map(|(name, value)| (name.as_ref(), value.as_str()))
    }
}

impl Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut rest = self.text.as_ref();
        // A text without values can quote anything, braces as well.
        while !self.values.is_empty() {
            let Some((before, after)) = rest.split_once('{') else {
                break;
            };
            let Some((name, after)) = after.split_once('}') else {
                break;
            };
            f.write_str(before)?;
            match self.values.get(name) {
                Some(value) => f.write_str(value)?,
                None => debug_assert!(false, "{:?} has no value for {name}", self.text),
            }
            rest = after;
        }
        f.write_str(rest)
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(value: std::io::Error) -> Self {
        Self::new(value.to_string())
    }
}

impl From<serde_json::Error> for Error {
    fn from(value: serde_json::Error) -> Self {
        Self::new(format!("Invalid JSON: {value}"))
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_keeps_its_values_apart_from_its_text() {
        let error = Error::shown_with(
            "Cannot replace {folder}: {reason}",
            &[("reason", &"in use {now}"), ("folder", &"C:\\Add-ons")],
        );
        assert_eq!(
            error.to_string(),
            "Cannot replace C:\\Add-ons: in use {now}"
        );
        assert_eq!(error.text(), "Cannot replace {folder}: {reason}");
        assert_eq!(
            error.values().collect::<Vec<_>>(),
            [("folder", "C:\\Add-ons"), ("reason", "in use {now}")]
        );

        // The windows of the app and the macOS app get it as JSON.
        let json = serde_json::to_string(&error).unwrap();
        assert_eq!(serde_json::from_str::<Error>(&json).unwrap(), error);
        let plain = Error::shown("This add-on is not installed");
        assert_eq!(
            serde_json::to_string(&plain).unwrap(),
            r#"{"text":"This add-on is not installed"}"#
        );
    }

    #[test]
    fn a_message_without_values_is_told_as_it_is() {
        for message in ["Invalid JSON: expected `{`", "a {name} b", "{"] {
            assert_eq!(Error::new(message).to_string(), message);
        }
    }
}
