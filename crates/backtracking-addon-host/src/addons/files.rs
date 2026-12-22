//! What the host does with files in one way on Windows and in another on macOS.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(super) use unix::*;
#[cfg(windows)]
pub(super) use windows::*;

use std::fs;
use std::io::Write;
use std::path::Path;

use backtracking_addon::{Error, Result};

use super::process::random_token;

/// Writes a file for the user alone. Whoever reads it gets the old contents or the new ones.
pub(super) fn replace(folder: &Path, name: &str, contents: &[u8]) -> Result<()> {
    let temporary = folder.join(format!(".{name}-{}.tmp", random_token()?));
    let result = (|| {
        let mut file = create_private(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, folder.join(name))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    Ok(result?)
}

/// The host does not go through links, which could lead it to delete or run something else.
pub(super) fn linked(path: &Path) -> Error {
    Error::shown_with(
        "{path} is a link to another place. Delete the link first.",
        &[("path", &path.display())],
    )
}
