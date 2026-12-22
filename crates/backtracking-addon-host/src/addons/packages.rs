//! A package from the user, copied to where nothing else changes it before it is installed.

use std::cmp::Ordering;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use backtracking_addon::package::{self, PackageInfo};
use backtracking_addon::{Error, Result};
use sha2::{Digest, Sha256};

use super::files;
use super::process::random_token;
use super::{InspectedPackage, VersionChange};

/// Room for ZIP headers and compressed representation overhead above the 512 MiB unpacked limit.
const MAX_INPUT: u64 = 1024 * 1024 * 1024;
const MANIFEST: &str = "addon.json";

/// True for a file named like an add-on package, and for the folder of an add-on that is not
/// packed or the `addon.json` in it. Whoever makes an add-on tries it that way. `inspect` checks
/// what is in it.
pub fn is_package(path: &Path) -> bool {
    has_package_extension(path) || unpacked(path).is_some()
}

fn has_package_extension(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| extension.eq_ignore_ascii_case("btaddon"))
}

/// The folder of an add-on that is not packed.
fn unpacked(path: &Path) -> Option<&Path> {
    if path.file_name() == Some(OsStr::new(MANIFEST)) {
        path.parent()
    } else {
        path.join(MANIFEST).is_file().then_some(path)
    }
}

pub(super) struct PreparedPackage {
    pub(super) path: PathBuf,
    pub(super) info: PackageInfo,
    pub(super) identity: [u8; 32],
}

impl PreparedPackage {
    /// Copies the package into `root` and checks the copy. Hash and inspect the same private
    /// bytes, so replacing the download cannot change the package between checking its
    /// identity and installing it. An add-on that is not packed is packed, which always makes
    /// the same bytes of the same files.
    pub(super) fn new(root: &Path, original: &Path) -> Result<Self> {
        let path = root.join(format!(".install-{}.btaddon", random_token()?));
        let result = (|| {
            match unpacked(original) {
                Some(folder) => pack(folder, &path)?,
                None => copy(original, &path)?,
            }
            let mut hasher = Sha256::new();
            let mut copied = File::open(&path)?;
            let mut bytes = [0_u8; 64 * 1024];
            loop {
                let count = copied.read(&mut bytes)?;
                if count == 0 {
                    break;
                }
                hasher.update(&bytes[..count]);
            }
            Ok(Self {
                path: path.clone(),
                info: package::inspect(&path)?,
                identity: hasher.finalize().into(),
            })
        })();
        if result.is_err() {
            let _ = fs::remove_file(&path);
        }
        result
    }

    /// What the user sees before installing it, in place of the version that is `installed`.
    pub(super) fn inspected(&self, installed: Option<&str>) -> InspectedPackage {
        InspectedPackage {
            info: self.info.clone(),
            identity: self.identity,
            change: installed.and_then(|old| compare(&self.info.manifest.version, old)),
        }
    }
}

impl Drop for PreparedPackage {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn copy(original: &Path, path: &Path) -> Result<()> {
    if !has_package_extension(original) {
        return Err(Error::shown(
            "An add-on package must have the .btaddon extension",
        ));
    }
    let mut input = files::open_untrusted(original)?;
    let metadata = input.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_INPUT {
        return Err(wrong_input());
    }
    let mut output = files::create_private(path)?;
    copy_input(&mut input, &mut output, MAX_INPUT)?;
    #[cfg(target_os = "macos")]
    package::quarantine::Quarantine::read(&input)
        .and_then(|quarantine| quarantine.apply(&output))?;
    Ok(output.sync_all()?)
}

fn pack(folder: &Path, path: &Path) -> Result<()> {
    package::pack(folder, path)?;
    // Files that were unpacked from a download carry its mark, which a program must not lose.
    #[cfg(target_os = "macos")]
    {
        let manifest = File::open(folder.join(MANIFEST))?;
        let output = fs::OpenOptions::new().write(true).open(path)?;
        package::quarantine::Quarantine::read(&manifest)
            .and_then(|quarantine| quarantine.apply(&output))?;
    }
    Ok(())
}

/// What installing version `new` in place of `old` is. Authors write a version as they like, so
/// nobody can always tell.
fn compare(new: &str, old: &str) -> Option<VersionChange> {
    if new == old {
        return Some(VersionChange::Same);
    }
    let ((new, new_test), (old, old_test)) = (version(new)?, version(old)?);
    let order = new.cmp(&old).then_with(|| match (new_test, old_test) {
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        _ => Ordering::Equal,
    });
    match order {
        Ordering::Greater => Some(VersionChange::Newer),
        Ordering::Less => Some(VersionChange::Older),
        // Two tests for one version, or 1.0 and 1.0.0.
        Ordering::Equal if new_test.is_some() => None,
        Ordering::Equal => Some(VersionChange::Same),
    }
}

/// The numbers of a version such as `1.10.2`, and what follows in `1.10.2-beta`, which comes
/// before 1.10.2 itself.
fn version(text: &str) -> Option<(Vec<u32>, Option<&str>)> {
    let (numbers, test) = match text.split_once('-') {
        Some((numbers, test)) => (numbers, Some(test)),
        None => (text, None),
    };
    let mut numbers = numbers
        .split('.')
        .map(|number| number.parse().ok())
        .collect::<Option<Vec<u32>>>()?;
    while numbers.last() == Some(&0) {
        numbers.pop();
    }
    Some((numbers, test))
}

/// The file can still grow after its size was checked.
fn copy_input(input: &mut impl Read, output: &mut impl Write, limit: u64) -> Result<()> {
    let count = std::io::copy(&mut input.take(limit), output)?;
    if count == limit && input.read(&mut [0])? != 0 {
        return Err(wrong_input());
    }
    Ok(())
}

fn wrong_input() -> Error {
    Error::shown("An add-on package has to be a file of at most 1 GiB")
}

#[cfg(test)]
mod tests {
    use super::super::testing::{TestDir, test_package, write_folder};
    use super::*;

    #[test]
    fn an_addon_that_is_not_packed_is_installed_from_its_folder() {
        let dir = TestDir::new();
        let folder = dir.0.join("work");
        write_folder(&folder, "com.example.test", "1");
        let manifest = folder.join(MANIFEST);
        let from_folder = PreparedPackage::new(&dir.0, &folder).unwrap();
        let from_manifest = PreparedPackage::new(&dir.0, &manifest).unwrap();
        // What was reviewed is what gets installed, as long as nothing in the folder changes.
        assert_eq!(from_folder.identity, from_manifest.identity);
        package::install(&from_folder.path, dir.0.join("addons")).unwrap();
        assert!(dir.0.join("addons/com.example.test/test.exe").is_file());
        fs::write(folder.join("test.exe"), "2").unwrap();
        let changed = PreparedPackage::new(&dir.0, &folder).unwrap();
        assert_ne!(changed.identity, from_folder.identity);

        drop((from_folder, from_manifest, changed));
        let left: Vec<_> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 2, "{left:?}");

        for package in [&folder, &manifest, &dir.0.join("Tone.BTADDON")] {
            assert!(is_package(package), "{package:?}");
        }
        for other in [
            &dir.0,
            &folder.join("test.exe"),
            &dir.0.join("tone.btaddon.zip"),
        ] {
            assert!(!is_package(other), "{other:?}");
        }
    }

    #[test]
    fn versions_are_compared_where_they_are_numbers() {
        use VersionChange::{Newer, Older, Same};
        for (new, old, change) in [
            ("1.10.0", "1.9.2", Some(Newer)),
            ("2", "1.9", Some(Newer)),
            ("1.0", "1.0.1", Some(Older)),
            ("1.0.0", "1.0", Some(Same)),
            ("1.0", "1.0-beta", Some(Newer)),
            ("1.0-beta", "1.0", Some(Older)),
            ("1.1-beta", "1.0", Some(Newer)),
            ("1.0-beta.2", "1.0-beta.1", None),
            ("spring", "winter", None),
            ("spring", "spring", Some(Same)),
            ("1.0", "", None),
            ("99999999999.0", "1.0", None),
        ] {
            assert_eq!(compare(new, old), change, "{new} in place of {old}");
        }
    }

    #[test]
    fn input_copy_checks_type_length_and_stream_growth() {
        let root = TestDir::new();
        let path = root.0.join("fixture.btaddon");
        fs::create_dir(&path).unwrap();
        assert!(PreparedPackage::new(&root.0, &path).is_err());
        fs::remove_dir(&path).unwrap();
        File::create(&path).unwrap().set_len(MAX_INPUT + 1).unwrap();
        let refusal = PreparedPackage::new(&root.0, &path).err().unwrap();
        assert!(refusal.text().contains("1 GiB"), "{refusal}");
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 1);
        for size in [3, 4, 5] {
            let data = vec![0; size];
            let mut copy = Vec::new();
            assert_eq!(
                copy_input(&mut data.as_slice(), &mut copy, 4).is_ok(),
                size <= 4
            );
            assert_eq!(copy.len(), size.min(4));
        }
    }

    #[test]
    fn install_uses_inspected_copy_when_the_selected_download_is_replaced() {
        let dir = TestDir::new();
        let original = test_package(&dir.0, "com.example.original", "original");
        let replacement = test_package(&dir.0, "com.example.replacement", "replacement");
        let prepared = PreparedPackage::new(&dir.0, &original).unwrap();
        let private_path = prepared.path.clone();
        fs::rename(replacement, &original).unwrap();
        let installed = package::install(&prepared.path, dir.0.join("addons")).unwrap();
        assert_eq!(installed.manifest.id, prepared.info.manifest.id);
        assert_eq!(installed.manifest.id, "com.example.original");
        assert!(!dir.0.join("addons/com.example.replacement").exists());
        drop(prepared);
        assert!(!private_path.exists());
    }
}
