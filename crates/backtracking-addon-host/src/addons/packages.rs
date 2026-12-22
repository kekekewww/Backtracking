//! A package from the user, copied to where nothing else changes it before it is installed.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use backtracking_addon::package::{self, PackageInfo};
use backtracking_addon::{Error, Result};
use sha2::{Digest, Sha256};

use super::InspectedPackage;
use super::files;
use super::process::random_token;

/// Room for ZIP headers and compressed representation overhead above the 512 MiB unpacked limit.
const MAX_INPUT: u64 = 1024 * 1024 * 1024;

pub(super) struct PreparedPackage {
    pub(super) path: PathBuf,
    pub(super) info: PackageInfo,
    pub(super) identity: [u8; 32],
}

impl PreparedPackage {
    /// Copies the package into `root` and checks the copy. Hash and inspect the same private
    /// bytes, so replacing the download cannot change the package between checking its
    /// identity and installing it.
    pub(super) fn new(root: &Path, original: &Path) -> Result<Self> {
        if !original
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|value| value.eq_ignore_ascii_case("btaddon"))
        {
            return Err(Error::shown(
                "An add-on package must have the .btaddon extension",
            ));
        }
        let mut input = files::open_untrusted(original)?;
        let metadata = input.metadata()?;
        if !metadata.is_file() || metadata.len() > MAX_INPUT {
            return Err(wrong_input());
        }
        let path = root.join(format!(".install-{}.btaddon", random_token()?));
        let result = (|| {
            let mut output = files::create_private(&path)?;
            copy_input(&mut input, &mut output, MAX_INPUT)?;
            #[cfg(target_os = "macos")]
            package::quarantine::Quarantine::read(&input)
                .and_then(|quarantine| quarantine.apply(&output))?;
            output.sync_all()?;
            drop(output);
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

    /// What the user sees before installing it.
    pub(super) fn inspected(&self) -> InspectedPackage {
        InspectedPackage {
            info: self.info.clone(),
            identity: self.identity,
        }
    }
}

impl Drop for PreparedPackage {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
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
    use super::super::testing::{TestDir, test_package};
    use super::*;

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
