//! Whether the user has taken audio out of Backtracking before, which ends the hints on how to.
//! Like the language it belongs to the user: every instance and, on Windows, the desktop app
//! share it.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use backtracking_ui::EXPORTED_FILE;

use super::language::folder;

static DONE: AtomicBool = AtomicBool::new(false);

pub(super) fn done() -> bool {
    DONE.load(Ordering::Relaxed)
}

/// Reads it again, for a window that opens.
pub(super) fn load() {
    DONE.store(folder().is_some_and(|folder| read(&folder)), Ordering::Relaxed);
}

/// A file was dropped somewhere, or a snapshot was saved.
pub(super) fn note() {
    if !DONE.swap(true, Ordering::Relaxed)
        && let Some(folder) = folder()
    {
        write(&folder);
    }
}

fn read(folder: &Path) -> bool {
    fs::read_to_string(folder.join(EXPORTED_FILE)).is_ok_and(|text| text.trim() == "1")
}

/// A folder that cannot be written only brings the hints back in the next session.
fn write(folder: &Path) {
    let _ = fs::create_dir_all(folder);
    let _ = fs::write(folder.join(EXPORTED_FILE), "1");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_kept_for_the_next_editor_and_the_desktop_app() {
        let folder = std::env::temp_dir()
            .join(format!("backtracking-exported-{}", std::process::id()))
            .join("Settings");
        assert!(!read(&folder));
        write(&folder);
        assert!(read(&folder));
        assert_eq!(fs::read_to_string(folder.join("exported")).unwrap(), "1");
        fs::remove_dir_all(folder.parent().unwrap()).unwrap();
    }
}
