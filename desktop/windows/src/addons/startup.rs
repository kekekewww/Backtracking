//! Holds primary ownership while cleaning up interrupted package operations.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use backtracking_addon::manifest::validate_id;
use backtracking_addon::package::{backup_id, transaction_id, validate_installed_folder};

#[derive(Clone)]
pub(super) struct PrimaryLease {
    _file: Arc<File>,
    root: PathBuf,
}

impl PrimaryLease {
    pub(super) fn acquire(root: &Path) -> Result<Self, String> {
        // Keep this file in place. Windows releases its exclusive handle after a
        // crash, and task clones keep it locked until every operation has ended.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(root.join(".addon-host.lock"))
            .map_err(|error| {
                format!("Cannot own the add-on folder; another add-on host may be running: {error}")
            })?;
        Ok(Self {
            _file: Arc::new(file),
            root: root.to_owned(),
        })
    }

    pub(super) fn cleanup(&self) -> Result<(), String> {
        let root = &self.root;
        let addons = root.join("addons");
        match fs::symlink_metadata(&addons) {
            Ok(metadata) if metadata.file_attributes() & 0x400 != 0 => {
                return Err("The add-ons folder is a symbolic link or reparse point".into());
            }
            Ok(_) => {
                let waiting = recover_backups(&addons);
                cleanup_entries(&addons, |name| {
                    stale_addon_entry(name).filter(|_| !waiting.iter().any(|kept| kept == name))
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
        cleanup_entries(root, |name| {
            name.strip_prefix(".install-")
                .and_then(|tail| tail.strip_suffix(".btaddon"))
                .is_some_and(|token| {
                    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                .then_some(false)
        });
        Ok(())
    }
}

fn stale_addon_entry(name: &str) -> Option<bool> {
    let name = name.strip_prefix('.')?;
    if let Some(id) = name.strip_suffix(".lock") {
        return validate_id(id).is_ok().then_some(false);
    }
    [".backup-", ".install-"]
        .into_iter()
        .any(|separator| transaction_id(name, separator).is_some())
        .then_some(true)
}

/// Puts back the version an interrupted update had moved aside. `package::install` keeps it
/// as a backup only until the new version is in its place. Returns the folders that could not
/// be put back now. Each is the only copy left, and has to stay for a later start.
fn recover_backups(addons: &Path) -> Vec<OsString> {
    let entries: Vec<_> = fs::read_dir(addons)
        .map(|entries| entries.flatten().collect())
        .unwrap_or_default();
    let mut waiting = Vec::new();
    for entry in entries {
        let name = entry.file_name();
        let Some(id) = backup_id(&name) else {
            continue;
        };
        let (backup, target) = (entry.path(), addons.join(id));
        if !is_missing(&target) {
            continue;
        }
        let put_back =
            validate_installed_folder(&backup, id).is_ok() && fs::rename(&backup, target).is_ok();
        // Its manifest can be in use just now, or made for a newer version of the app. Without
        // one, the folder is only what a deletion left.
        if !put_back && !is_missing(&backup.join("addon.json")) {
            waiting.push(name);
        }
    }
    waiting
}

fn is_missing(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

/// Deletes the entries `matches` names. One that cannot go now, such as the folder of a program
/// that still runs, must not keep the user from every add-on: it waits for a later start.
fn cleanup_entries(root: &Path, matches: impl Fn(&str) -> Option<bool>) {
    // Package discovery reports a folder that cannot be listed.
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(directory) = entry.file_name().to_str().and_then(&matches) else {
            continue;
        };
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        let attributes = metadata.file_attributes();
        // symlink_metadata reports a junction as a link, not a directory.
        let is_directory = attributes & 0x10 != 0;
        if is_directory != directory {
            continue;
        }
        let _ = if is_directory {
            if attributes & 0x400 != 0 {
                fs::remove_dir(&path)
            } else {
                fs::remove_dir_all(&path)
            }
        } else {
            fs::remove_file(&path)
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::Command;

    struct Directory(PathBuf);

    impl Directory {
        fn new() -> Self {
            let root = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap())
                .join(format!("cleanup-{}", super::super::random_token().unwrap()));
            fs::create_dir_all(root.join("addons")).unwrap();
            Self(root)
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn primary_removes_stale_operations_but_keeps_installed_addons_and_other_files() {
        let root = Directory::new();
        let addons = root.0.join("addons");
        for name in [
            ".com.example.test.backup-100-1",
            ".com.example.test.install-100-2",
        ] {
            fs::create_dir(addons.join(name)).unwrap();
            fs::write(addons.join(name).join("old-file"), b"old").unwrap();
        }
        fs::write(addons.join(".com.example.test.lock"), b"").unwrap();
        let private_package = root.0.join(format!(".install-{}.btaddon", "a".repeat(64)));
        fs::write(&private_package, b"old").unwrap();
        let private_named_directory = root.0.join(format!(".install-{}.btaddon", "b".repeat(64)));
        fs::create_dir(&private_named_directory).unwrap();
        fs::create_dir(addons.join(".com.foo.backup-notes")).unwrap();
        fs::write(root.0.join(".install-user-download.btaddon"), b"keep").unwrap();
        fs::create_dir(addons.join("com.example.test")).unwrap();
        fs::write(addons.join("com.example.test/addon.json"), b"keep").unwrap();
        fs::write(addons.join(".notes.txt"), b"keep").unwrap();
        fs::write(root.0.join("download.btaddon"), b"keep").unwrap();

        let primary = PrimaryLease::acquire(&root.0).unwrap();
        primary.cleanup().unwrap();

        assert!(!addons.join(".com.example.test.lock").exists());
        assert!(!addons.join(".com.example.test.backup-100-1").exists());
        assert!(!addons.join(".com.example.test.install-100-2").exists());
        assert!(!private_package.exists());
        assert!(private_named_directory.is_dir());
        assert!(addons.join(".com.foo.backup-notes").is_dir());
        assert_eq!(
            fs::read(root.0.join(".install-user-download.btaddon")).unwrap(),
            b"keep"
        );
        assert_eq!(
            fs::read(addons.join("com.example.test/addon.json")).unwrap(),
            b"keep"
        );
        assert_eq!(fs::read(addons.join(".notes.txt")).unwrap(), b"keep");
        assert_eq!(fs::read(root.0.join("download.btaddon")).unwrap(), b"keep");
    }

    /// Holds a file as a running program does: nobody can delete it.
    fn hold(file: PathBuf) -> File {
        OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(file)
            .unwrap()
    }

    #[test]
    fn what_cannot_be_cleaned_up_now_waits_for_a_later_start() {
        let root = Directory::new();
        let addons = root.0.join("addons");
        let stuck = addons.join(".com.example.test.install-100-1");
        let other = addons.join(".com.example.test.install-100-2");
        let private_package = root.0.join(format!(".install-{}.btaddon", "a".repeat(64)));
        // An interrupted update moved this version aside.
        let moved_aside = addons.join(".com.example.moved.backup-100-3");
        for folder in [&stuck, &other, &moved_aside] {
            fs::create_dir(folder).unwrap();
            fs::write(folder.join("program.exe"), b"program").unwrap();
        }
        fs::write(
            moved_aside.join("addon.json"),
            r#"{"contract":1,"id":"com.example.moved","name":"Moved","version":"1","author":"A",
                "description":"D","capabilities":[],
                "run":{"windows-x86_64":{"program":"program.exe"}}}"#,
        )
        .unwrap();
        fs::write(&private_package, b"old").unwrap();
        let held = [&stuck, &moved_aside].map(|folder| hold(folder.join("program.exe")));

        let primary = PrimaryLease::acquire(&root.0).unwrap();
        primary.cleanup().unwrap();
        assert!(!other.exists());
        assert!(!private_package.exists());
        assert!(moved_aside.join("addon.json").exists());

        drop(held);
        primary.cleanup().unwrap();
        assert!(!stuck.exists());
        assert!(!moved_aside.exists());
        assert!(
            validate_installed_folder(&addons.join("com.example.moved"), "com.example.moved")
                .is_ok()
        );
    }

    #[test]
    fn the_only_copy_of_an_addon_stays_when_this_version_cannot_read_it() {
        let root = Directory::new();
        let addons = root.0.join("addons");
        let newer = addons.join(".com.example.newer.backup-100-1");
        // What a deletion left of a version that had been replaced.
        let remains = addons.join(".com.example.remains.backup-100-2");
        for folder in [&newer, &remains] {
            fs::create_dir(folder).unwrap();
            fs::write(folder.join("program.exe"), b"program").unwrap();
        }
        fs::write(newer.join("addon.json"), r#"{"contract":99}"#).unwrap();
        let primary = PrimaryLease::acquire(&root.0).unwrap();
        primary.cleanup().unwrap();
        assert!(newer.join("program.exe").exists());
        assert!(!remains.exists());
    }

    #[test]
    fn competing_primary_cannot_clean_while_an_install_worker_keeps_ownership() {
        let root = Directory::new();
        let primary = PrimaryLease::acquire(&root.0).unwrap();
        let install_worker = primary.clone();
        drop(primary);
        let stage = root.0.join("addons").join(".com.example.test.install-1-1");
        fs::create_dir(&stage).unwrap();
        assert!(PrimaryLease::acquire(&root.0).is_err());
        assert!(stage.exists());
        drop(install_worker);
        let restarted = PrimaryLease::acquire(&root.0).unwrap();
        restarted.cleanup().unwrap();
        assert!(!stage.exists());
    }

    fn junction(link: &Path, target: &Path) {
        let output = Command::new("cmd.exe")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .creation_flags(0x0800_0000)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "Cannot create test junction: {output:?}"
        );
    }

    #[test]
    fn stale_junction_removal_keeps_its_target() {
        let root = Directory::new();
        let target = root.0.join("keep-target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep"), b"keep").unwrap();
        let stage = root.0.join("addons").join(".com.example.test.install-1-1");
        junction(&stage, &target);

        PrimaryLease::acquire(&root.0).unwrap().cleanup().unwrap();

        assert!(!stage.exists());
        assert_eq!(fs::read(target.join("keep")).unwrap(), b"keep");
    }

    #[test]
    fn cleanup_does_not_follow_an_addons_folder_junction() {
        let root = Directory::new();
        let target = root.0.join("keep-target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join(".com.example.test.lock"), b"keep").unwrap();
        fs::remove_dir(root.0.join("addons")).unwrap();
        junction(&root.0.join("addons"), &target);

        assert!(PrimaryLease::acquire(&root.0).unwrap().cleanup().is_err());

        assert_eq!(
            fs::read(target.join(".com.example.test.lock")).unwrap(),
            b"keep"
        );
    }
}
