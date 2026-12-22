//! Owns the add-on folder, and clears up what an interrupted install or removal left in it.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Display;
use std::fs;
use std::io::ErrorKind;
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use backtracking_addon::manifest::validate_id;
use backtracking_addon::package::{backup_id, transaction_id, validate_installed_folder};
use backtracking_addon::{Error, Result};

use super::files::{self, DataFolder};

/// The folder stays owned until the last clone is gone, which work on packages keeps.
#[derive(Clone)]
pub(super) struct PrimaryLease(Arc<DataFolder>);

impl Deref for PrimaryLease {
    type Target = DataFolder;

    fn deref(&self) -> &DataFolder {
        &self.0
    }
}

impl PrimaryLease {
    pub(super) fn acquire(root: &Path) -> Result<Self> {
        let folder = DataFolder::own(root).map_err(|error| {
            Error::shown_with(
                "Another Backtracking may be using the add-on folder ({reason})",
                &[("reason", &error)],
            )
        })?;
        Ok(Self(Arc::new(folder)))
    }

    /// What cannot be put back or deleted now waits for a later start. It must not keep the
    /// user from every add-on.
    pub(super) fn cleanup(&self) -> Result<()> {
        let addons = self.path().join("addons");
        match fs::symlink_metadata(&addons) {
            Ok(metadata) if files::is_link(&metadata) => return Err(files::linked(&addons)),
            Ok(_) => {
                let waiting = recover_backups(&addons);
                cleanup_entries(&addons, |name| {
                    stale_addon_entry(name).filter(|_| !waiting.iter().any(|kept| kept == name))
                });
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(cannot_use_folder(error)),
        }
        cleanup_entries(self.path(), |name| stale_file(name).then_some(Kind::File));
        Ok(())
    }
}

pub(super) fn cannot_use_folder(reason: impl Display) -> Error {
    Error::shown_with(
        "The add-on folder cannot be used ({reason})",
        &[("reason", &reason)],
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Folder,
}

/// What an install or a removal keeps next to the add-ons while it runs.
fn stale_addon_entry(name: &str) -> Option<Kind> {
    let name = name.strip_prefix('.')?;
    if let Some(id) = name.strip_suffix(".lock") {
        return validate_id(id).is_ok().then_some(Kind::File);
    }
    [".backup-", ".install-"]
        .into_iter()
        .any(|separator| transaction_id(name, separator).is_some())
        .then_some(Kind::Folder)
}

/// The private copy of a package, or a file that did not replace the one before it.
fn stale_file(name: &str) -> bool {
    let copy = name
        .strip_prefix(".install-")
        .and_then(|name| name.strip_suffix(".btaddon"));
    // While the folder of an add-on is packed into such a copy.
    let packing = name
        .strip_prefix('.')
        .and_then(|name| transaction_id(name, ".pack-"));
    let unfinished = name
        .strip_prefix(".addon-host-")
        .and_then(|name| name.strip_suffix(".tmp"))
        .and_then(|name| name.rsplit_once('-').map(|(_, token)| token));
    packing.is_some()
        || copy.or(unfinished).is_some_and(|token| {
            token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

/// Puts back the version an interrupted update had moved aside. `package::install` keeps it
/// as a backup only until the new version is in its place. Returns the folders that have to
/// stay, because each may be the only copy left.
fn recover_backups(addons: &Path) -> Vec<OsString> {
    let mut backups = BTreeMap::<String, Vec<OsString>>::new();
    for entry in fs::read_dir(addons).into_iter().flatten().flatten() {
        let name = entry.file_name();
        if let Some(id) = backup_id(&name) {
            backups.entry(id.to_owned()).or_default().push(name);
        }
    }
    let mut waiting = Vec::new();
    for (id, mut names) in backups {
        let target = addons.join(&id);
        if validate_installed_folder(&target, &id).is_ok() {
            continue;
        }
        // Without its manifest, a backup is only what a deletion left.
        names.retain(|name| !is_missing(&addons.join(name).join("addon.json")));
        if is_missing(&target) {
            let newest = names
                .iter()
                .map(|name| addons.join(name))
                .filter(|backup| validate_installed_folder(backup, &id).is_ok())
                .max_by_key(|backup| installed_at(backup));
            // An older version is no answer to a program that uses the newest one just now.
            if newest.is_some_and(|backup| fs::rename(backup, &target).is_ok()) {
                continue;
            }
        }
        // A manifest can be in use just now, or made for a newer version of the app.
        waiting.append(&mut names);
    }
    waiting
}

fn installed_at(folder: &Path) -> Option<SystemTime> {
    let manifest = fs::metadata(folder.join("addon.json")).ok()?;
    manifest.modified().ok()
}

fn is_missing(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|error| error.kind() == ErrorKind::NotFound)
}

/// Deletes the entries that `stale` names. A link goes, and what it leads to stays.
fn cleanup_entries(folder: &Path, stale: impl Fn(&str) -> Option<Kind>) {
    // Package discovery reports a folder that cannot be listed.
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let Some(kind) = entry.file_name().to_str().and_then(&stale) else {
            continue;
        };
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        let _ = if files::is_link(&metadata) {
            files::remove_link(&path)
        } else if metadata.is_dir() != (kind == Kind::Folder) {
            Ok(())
        } else if metadata.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{TestDir, link, write_folder};
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;

    const ID: &str = "com.example.test";

    fn setup() -> (TestDir, PathBuf, PrimaryLease) {
        let dir = TestDir::new();
        let addons = dir.0.join("addons");
        fs::create_dir(&addons).unwrap();
        let lease = PrimaryLease::acquire(&dir.0).unwrap();
        (dir, addons, lease)
    }

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// The app can end at any point of an update. The next start finds one complete version.
    #[test]
    fn an_interrupted_update_leaves_a_complete_version_installed() {
        // Before the old version moves aside, before the new one takes its place, before the
        // old one is deleted, and after.
        for phase in 0..4 {
            let (_dir, addons, lease) = setup();
            let target = addons.join(ID);
            let stage = addons.join(format!(".{ID}.install-1-1"));
            let backup = addons.join(format!(".{ID}.backup-1-2"));
            write_folder(&target, ID, "1");
            write_folder(&stage, ID, "2");
            if phase > 0 {
                fs::rename(&target, &backup).unwrap();
            }
            if phase > 1 {
                fs::rename(&stage, &target).unwrap();
            }
            if phase > 2 {
                fs::remove_dir_all(&backup).unwrap();
            }
            let wanted = if phase < 2 { "1" } else { "2" };
            for _ in 0..2 {
                lease.cleanup().unwrap();
                let installed = validate_installed_folder(&target, ID).unwrap();
                assert_eq!(installed.version, wanted);
                assert_eq!(fs::read_to_string(target.join("test.exe")).unwrap(), wanted);
                assert_eq!(names(&addons), [ID]);
            }
        }
    }

    #[test]
    fn the_newest_of_several_backups_comes_back() {
        for newest in ["2", "3"] {
            let (_dir, addons, lease) = setup();
            for version in ["2", "3"] {
                let backup = addons.join(format!(".{ID}.backup-1-{version}"));
                write_folder(&backup, ID, version);
                let age = Duration::from_secs(if version == newest { 60 } else { 3600 });
                let manifest = fs::File::options()
                    .write(true)
                    .open(backup.join("addon.json"))
                    .unwrap();
                manifest.set_modified(SystemTime::now() - age).unwrap();
            }
            lease.cleanup().unwrap();
            let installed = validate_installed_folder(&addons.join(ID), ID).unwrap();
            assert_eq!(installed.version, newest);
            assert_eq!(names(&addons), [ID]);
        }
    }

    /// Each of these may be the only copy left, or can be put back by a later version.
    #[test]
    fn a_backup_that_cannot_be_put_back_waits() {
        let backup = format!(".{ID}.backup-1-2");
        // The add-on is there but broken: the user can install it again, or remove both.
        let (_dir, addons, lease) = setup();
        write_folder(&addons.join(&backup), ID, "1");
        fs::create_dir(addons.join(ID)).unwrap();
        // Another add-on's backup was made for a newer version of the app.
        let newer = ".com.example.newer.backup-1-2";
        write_folder(&addons.join(newer), "com.example.newer", "1");
        fs::write(addons.join(newer).join("addon.json"), "{\"contract\":99}").unwrap();
        // This one is what a deletion left.
        fs::create_dir_all(addons.join(".com.example.gone.backup-1-2/bin")).unwrap();
        for _ in 0..2 {
            lease.cleanup().unwrap();
            assert_eq!(names(&addons), [newer, &backup, ID]);
        }
    }

    /// The running program of an add-on, for example, keeps its folder on Windows.
    #[cfg(windows)]
    #[test]
    fn what_a_program_uses_now_waits_for_a_later_start() {
        use std::os::windows::fs::OpenOptionsExt;
        let (_dir, addons, lease) = setup();
        let stuck = addons.join(".com.example.other.install-1-1");
        let old = addons.join(format!(".{ID}.backup-1-1"));
        let new = addons.join(format!(".{ID}.backup-1-2"));
        write_folder(&stuck, "com.example.other", "1");
        write_folder(&old, ID, "1");
        fs::File::options()
            .write(true)
            .open(old.join("addon.json"))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();
        write_folder(&new, ID, "2");
        let in_use = [&stuck, &new].map(|folder| {
            fs::File::options()
                .read(true)
                .share_mode(1)
                .open(folder.join("test.exe"))
                .unwrap()
        });
        lease.cleanup().unwrap();
        // The older version is no answer to that.
        assert!(old.is_dir() && new.is_dir() && !addons.join(ID).exists());
        assert!(stuck.is_dir());
        drop(in_use);
        lease.cleanup().unwrap();
        let installed = validate_installed_folder(&addons.join(ID), ID).unwrap();
        assert_eq!(installed.version, "2");
        assert_eq!(names(&addons), [ID]);
    }

    #[test]
    fn only_what_the_host_left_is_deleted() {
        let (dir, addons, lease) = setup();
        let token = "a".repeat(64);
        for name in [
            format!(".install-{token}.btaddon"),
            format!(".addon-host-v1.json-{token}.tmp"),
            format!(".addon-host-endpoint-v1.json-{token}.tmp"),
            format!(".{ID}.pack-1-2"),
        ] {
            fs::write(dir.0.join(name), "stale").unwrap();
        }
        let folder = format!(".install-{}.btaddon", "b".repeat(64));
        fs::create_dir(dir.0.join(&folder)).unwrap();
        let others = [
            ".addon-host.lock",
            ".install-user-download.btaddon",
            &folder,
            "addon-host-v1.json",
            "addons",
            "download.btaddon",
        ];
        for name in [others[1], others[3], others[5]] {
            fs::write(dir.0.join(name), "other").unwrap();
        }
        fs::write(addons.join(format!(".{ID}.lock")), "stale").unwrap();
        fs::write(addons.join(".notes.txt"), "other").unwrap();
        // The last is a broken add-on, which the user can see and remove.
        let folders = [
            ".com.example.other.lock",
            ".com.example.test.backup-1-2.extra",
            ".com.example.test.backup-notes",
            ID,
        ];
        for name in folders {
            fs::create_dir(addons.join(name)).unwrap();
        }
        lease.cleanup().unwrap();
        let mut others = others.map(str::to_owned);
        others.sort();
        assert_eq!(names(&dir.0), others);
        let left = names(&addons);
        assert_eq!(left[..3], folders[..3]);
        assert_eq!(left[3..], [".notes.txt", ID]);
    }

    #[test]
    fn a_link_goes_and_what_it_leads_to_stays() {
        let (dir, addons, lease) = setup();
        let private = dir.0.join("private");
        let stale = format!(".{ID}.install-1-1");
        write_folder(&private.join(&stale), ID, "1");
        link(&addons.join(&stale), &private);
        lease.cleanup().unwrap();
        assert!(names(&addons).is_empty());
        assert_eq!(names(&private), [stale.as_str()]);

        fs::remove_dir(&addons).unwrap();
        link(&addons, &private);
        let refusal = lease.cleanup().unwrap_err();
        assert!(refusal.text().contains("a link"), "{refusal}");
        assert_eq!(names(&private), [stale.as_str()]);
    }
}
