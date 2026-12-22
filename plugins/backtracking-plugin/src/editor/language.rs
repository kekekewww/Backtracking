//! The language of the editor. It belongs to the user and not to the project, so every instance
//! shares one choice, which on Windows is the desktop app's own setting.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use backtracking_ui::text::LanguageChoice;

static CHOICE: Mutex<LanguageChoice> = Mutex::new(LanguageChoice::System);

/// The choice the open editors show. [`load`] and [`choose`] change it.
pub(super) fn choice() -> LanguageChoice {
    *CHOICE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Takes up the stored choice, for a window that opens.
pub(super) fn load() {
    show(folder().map_or_else(LanguageChoice::default, |folder| read(&folder)));
}

/// Shows every open editor in the chosen language at once, and keeps the choice.
pub(super) fn choose(choice: LanguageChoice) -> io::Result<()> {
    show(choice);
    let folder = folder().ok_or(io::ErrorKind::NotFound)?;
    write(&folder, choice)
}

fn show(choice: LanguageChoice) {
    *CHOICE.lock().unwrap_or_else(PoisonError::into_inner) = choice;
    choice.language().make_current();
}

fn read(folder: &Path) -> LanguageChoice {
    fs::read_to_string(folder.join(LanguageChoice::FILE)).map_or_else(
        |_| LanguageChoice::default(),
        |text| LanguageChoice::from_preference(&text),
    )
}

fn write(folder: &Path, choice: LanguageChoice) -> io::Result<()> {
    fs::create_dir_all(folder)?;
    fs::write(folder.join(LanguageChoice::FILE), choice.preference())
}

/// The folder of the user's settings: the desktop app's own on Windows, and on macOS, where the
/// app keeps none in a file, the one that Backtracking's add-ons and Senders are in.
pub(super) fn folder() -> Option<PathBuf> {
    let (variable, inside) = if cfg!(windows) {
        ("LOCALAPPDATA", "Backtracking/Settings")
    } else if cfg!(target_os = "macos") {
        ("HOME", "Library/Application Support/Backtracking")
    } else {
        ("HOME", ".config/backtracking")
    };
    let root = PathBuf::from(std::env::var_os(variable)?);
    root.is_absolute().then(|| root.join(inside))
}

#[cfg(test)]
mod tests {
    use backtracking_ui::text::Language;

    use super::*;

    #[test]
    fn a_choice_is_kept_for_the_next_editor_and_the_desktop_app() {
        let folder = std::env::temp_dir()
            .join(format!("backtracking-language-{}", std::process::id()))
            .join("Settings");
        // Nothing was chosen yet, and the folder is not there either.
        assert_eq!(read(&folder), LanguageChoice::System);
        for choice in LanguageChoice::ALL {
            write(&folder, choice).unwrap();
            assert_eq!(read(&folder), choice);
        }
        let file = folder.join("language");
        assert_eq!(fs::read_to_string(&file).unwrap(), "zh-Hant");
        // One that a later version knows.
        fs::write(&file, "ja").unwrap();
        assert_eq!(read(&folder), LanguageChoice::System);
        fs::write(&file, "en\n").unwrap();
        assert_eq!(read(&folder), LanguageChoice::Fixed(Language::English));
        fs::remove_dir_all(folder.parent().unwrap()).unwrap();
    }
}
