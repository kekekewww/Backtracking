use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use backtracking_addon::manifest::validate_id;
use backtracking_addon::{Error, Result};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// The data folder of the add-ons, which one host at a time owns.
pub(in crate::addons) struct DataFolder {
    root: PathBuf,
    _lock: File,
}

impl DataFolder {
    /// Fails while another host has the folder. Windows closes the lock when a program ends in
    /// any way, and the file itself stays.
    pub(in crate::addons) fn own(root: &Path) -> io::Result<Self> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(root.join(".addon-host.lock"))?;
        Ok(Self {
            root: root.to_owned(),
            _lock: lock,
        })
    }

    pub(in crate::addons) fn path(&self) -> &Path {
        &self.root
    }

    /// Makes a file that was just renamed in the folder last. Windows keeps a journal for that.
    pub(in crate::addons) fn sync(&self) -> io::Result<()> {
        Ok(())
    }

    /// Deletes what an add-on has saved.
    pub(in crate::addons) fn remove_addon_data(&self, id: &str) -> Result<()> {
        validate_id(id)?;
        let parent = self.root.join("addon-data");
        let target = parent.join(id);
        for folder in [&parent, &target] {
            match fs::symlink_metadata(folder) {
                Ok(metadata) if is_link(&metadata) => return Err(super::linked(folder)),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
        let parent = fs::canonicalize(parent)?;
        let target = fs::canonicalize(target)?;
        if target.parent() != Some(parent.as_path()) {
            return Err(Error::new("The add-on data folder escapes its parent"));
        }
        Ok(fs::remove_dir_all(target)?)
    }
}

/// Makes a folder for the user alone, as every folder in `LOCALAPPDATA` is.
pub(in crate::addons) fn private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

/// Makes a new file for the user alone.
pub(in crate::addons) fn create_private(path: &Path) -> io::Result<File> {
    OpenOptions::new().create_new(true).write(true).open(path)
}

/// Opens the end of a file, or a new one for the user alone. Whatever else writes to the file,
/// what is written here goes to its end.
pub(in crate::addons) fn append_private(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

/// Opens what may not be a file at all, without waiting for its other end.
pub(in crate::addons) fn open_untrusted(path: &Path) -> io::Result<File> {
    File::open(path)
}

/// Junctions count as links, too. The metadata has to come from `symlink_metadata`.
pub(in crate::addons) fn is_link(metadata: &Metadata) -> bool {
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// Deletes a link and leaves what it leads to.
pub(in crate::addons) fn remove_link(path: &Path) -> io::Result<()> {
    fs::remove_dir(path).or_else(|_| fs::remove_file(path))
}
