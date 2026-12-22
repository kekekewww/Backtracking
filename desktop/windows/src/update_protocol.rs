use backtracking_ui::text::tr;
use ed25519_dalek::{Signature, VerifyingKey};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(crate) const PLATFORM: &str = "windows-x64";
pub(crate) const ARTIFACT: &str = "Backtracking-update-windows-x64.exe";
pub(crate) const MANIFEST: &str = "Backtracking-update-windows-x64.json";
pub(crate) const SIGNATURE: &str = "Backtracking-update-windows-x64.json.sig";
pub(crate) const MAX_MANIFEST: usize = 8 * 1024;
pub(crate) const MAX_ARTIFACT: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    #[default]
    Ask,
    Automatic,
    Manual,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Policy {
    pub(crate) mode: Mode,
    /// The version the user was asked about and put off.
    pub(crate) skipped: Option<String>,
    /// The version that could not be installed. It is not tried again at each start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) failed: Option<String>,
}

impl Policy {
    /// A mode the user chose. It forgets the versions that were passed over.
    pub(crate) fn new(mode: Mode) -> Self {
        Self {
            mode,
            ..Self::default()
        }
    }

    /// Whether a start of the app leaves `version` alone.
    pub(crate) fn passes_over(&self, version: &Version) -> bool {
        [&self.skipped, &self.failed]
            .into_iter()
            .flatten()
            .filter_map(|passed| Version::parse(passed).ok())
            .any(|passed| &passed >= version)
    }

    /// Keeps what the user said when asked about `version`.
    pub(crate) fn answered(&mut self, answer: Answer, version: &Version) {
        if let Some(mode) = answer.mode {
            *self = Self::new(mode);
        } else if !answer.install {
            self.skipped = Some(version.to_string());
        }
    }
}

/// What the user said to an update.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Answer {
    pub(crate) install: bool,
    /// How to deal with updates from now on; `None` leaves that as it is.
    pub(crate) mode: Option<Mode>,
}

#[derive(Deserialize)]
pub(crate) struct Release {
    pub(crate) tag_name: String,
    pub(crate) body: Option<String>,
    pub(crate) draft: bool,
    pub(crate) prerelease: bool,
    pub(crate) assets: Vec<Asset>,
}

#[derive(Deserialize)]
pub(crate) struct Asset {
    name: String,
}

impl Release {
    pub(crate) fn update_version(&self, current: &Version) -> Option<Version> {
        if self.draft || self.prerelease {
            return None;
        }
        let version = stable_version(self.tag_name.strip_prefix('v')?)?;
        (version > *current).then_some(version)
    }

    pub(crate) fn has_update_assets(&self) -> bool {
        [ARTIFACT, MANIFEST, SIGNATURE]
            .into_iter()
            .all(|expected| self.assets.iter().any(|asset| asset.name == expected))
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    pub(crate) version: String,
    platform: String,
    artifact: String,
    pub(crate) size: usize,
    sha256: String,
}

impl Manifest {
    pub(crate) fn verify(
        key: &VerifyingKey,
        json: &[u8],
        signature: &[u8],
        expected_version: &Version,
    ) -> Result<Self, String> {
        if json.len() > MAX_MANIFEST {
            return Err(tr("The update manifest is invalid.").into());
        }
        let signature = Signature::from_slice(signature)
            .map_err(|_| tr("The release has an invalid update signature."))?;
        key.verify_strict(json, &signature)
            .map_err(|_| tr("The release signature does not match the trusted key."))?;
        let manifest: Self =
            serde_json::from_slice(json).map_err(|_| tr("The update manifest is invalid."))?;
        if stable_version(&manifest.version).as_ref() != Some(expected_version)
            || manifest.platform != PLATFORM
            || manifest.artifact != ARTIFACT
            || manifest.size == 0
            || manifest.size > MAX_ARTIFACT
            || hex_array::<32>(&manifest.sha256).is_none()
        {
            return Err(tr("The update manifest does not describe this update.").into());
        }
        Ok(manifest)
    }

    pub(crate) fn verify_artifact(&self, bytes: &[u8]) -> Result<(), String> {
        if bytes.len() != self.size {
            return Err(tr("The update download is incomplete.").into());
        }
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        if Some(digest) != hex_array::<32>(&self.sha256) {
            return Err(tr("The update download failed its SHA-256 integrity check.").into());
        }
        if !is_x64_executable(bytes) {
            return Err(tr("The update is not a Windows x64 executable.").into());
        }
        Ok(())
    }
}

pub(crate) fn stable_version(value: &str) -> Option<Version> {
    let version = Version::parse(value).ok()?;
    (version.pre.is_empty() && version.build.is_empty() && version.to_string() == value)
        .then_some(version)
}

pub(crate) fn hex_array<const N: usize>(value: &str) -> Option<[u8; N]> {
    let mut output = [0; N];
    if value.len() != N * 2 {
        return None;
    }
    let nibble = |byte| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    for (pair, byte) in value.as_bytes().as_chunks::<2>().0.iter().zip(&mut output) {
        *byte = nibble(pair[0])? << 4 | nibble(pair[1])?;
    }
    Some(output)
}

fn is_x64_executable(bytes: &[u8]) -> bool {
    if !bytes.starts_with(b"MZ") {
        return false;
    }
    let Some(offset) = bytes
        .get(0x3c..0x40)
        .and_then(|value| value.try_into().ok())
        .map(u32::from_le_bytes)
        .map(|value| value as usize)
    else {
        return false;
    };
    offset.checked_add(6).and_then(|end| bytes.get(offset..end)) == Some(b"PE\0\0\x64\x86")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn only_newer_canonical_stable_tags_are_offered() {
        let current = Version::new(0, 1, 5);
        let mut release = Release {
            tag_name: "Save-Fix".into(),
            body: Some("release notes".into()),
            draft: false,
            prerelease: false,
            assets: [ARTIFACT, MANIFEST, SIGNATURE]
                .map(|name| Asset { name: name.into() })
                .into_iter()
                .collect(),
        };
        assert!(release.has_update_assets());
        assert_eq!(release.body.as_deref(), Some("release notes"));
        for tag in ["Save-Fix", "v0.1.5", "v0.1.4", "v0.2.0-rc.1", "0.2.0"] {
            release.tag_name = tag.into();
            assert_eq!(release.update_version(&current), None, "{tag}");
        }
        release.tag_name = "v0.2.0".into();
        assert_eq!(
            release.update_version(&current),
            Some(Version::new(0, 2, 0))
        );
        release.prerelease = true;
        assert_eq!(release.update_version(&current), None);
    }

    #[test]
    fn a_start_passes_over_the_version_put_off_or_failed_and_older_ones() {
        let (older, version, newer) = (
            Version::new(0, 1, 9),
            Version::new(0, 2, 0),
            Version::new(0, 2, 1),
        );
        let put_off = Policy {
            skipped: Some("0.2.0".into()),
            ..Policy::default()
        };
        let failed = Policy {
            failed: Some("0.2.0".into()),
            ..Policy::new(Mode::Automatic)
        };
        for policy in [put_off, failed] {
            assert!(policy.passes_over(&older));
            assert!(policy.passes_over(&version));
            assert!(!policy.passes_over(&newer));
        }
        assert!(!Policy::default().passes_over(&older));
    }

    #[test]
    fn an_answer_changes_the_mode_only_when_it_says_so() {
        let version = Version::new(0, 2, 0);
        let after = |answer| {
            let mut policy = Policy::default();
            policy.answered(answer, &version);
            policy
        };
        let once = Answer {
            install: true,
            mode: None,
        };
        assert_eq!(after(once), Policy::default());
        let later = Answer {
            install: false,
            mode: None,
        };
        assert_eq!(after(later).mode, Mode::Ask);
        assert!(after(later).passes_over(&version));
        let always = Answer {
            install: true,
            mode: Some(Mode::Automatic),
        };
        assert_eq!(after(always), Policy::new(Mode::Automatic));
    }

    /// Version 0.2.2 wrote no `failed`, and reads a file that has one.
    #[test]
    fn the_policy_file_of_an_older_version_is_read_and_stays_readable() {
        let old: Policy = serde_json::from_str(r#"{"mode":"automatic","skipped":null}"#).unwrap();
        assert_eq!(old, Policy::new(Mode::Automatic));
        assert_eq!(
            serde_json::to_string(&old).unwrap(),
            r#"{"mode":"automatic","skipped":null}"#
        );
    }

    #[test]
    fn signed_update_rejects_tampering_wrong_keys_and_wrong_artifacts() {
        let signing = SigningKey::from_bytes(&[0x5a; 32]);
        let wrong_key = SigningKey::from_bytes(&[0xa5; 32]).verifying_key();
        let mut exe = vec![0u8; 128];
        exe[..2].copy_from_slice(b"MZ");
        exe[0x3c] = 0x40;
        exe[0x40..0x46].copy_from_slice(b"PE\0\0\x64\x86");
        let hash = format!("{:x}", Sha256::digest(&exe));
        let json = serde_json::to_vec(&serde_json::json!({
            "version": "0.2.0",
            "platform": PLATFORM,
            "artifact": ARTIFACT,
            "size": exe.len(),
            "sha256": hash,
        }))
        .unwrap();
        let sig = signing.sign(&json).to_bytes();
        let key = signing.verifying_key();
        let version = Version::new(0, 2, 0);
        let manifest = Manifest::verify(&key, &json, &sig, &version).unwrap();
        assert!(manifest.verify_artifact(&exe).is_ok());
        exe[127] ^= 1;
        assert!(manifest.verify_artifact(&exe).is_err());
        assert!(Manifest::verify(&wrong_key, &json, &sig, &version).is_err());
        assert!(Manifest::verify(&key, &json, &sig[..63], &version).is_err());
        assert!(Manifest::verify(&key, &json, &sig, &Version::new(0, 3, 0)).is_err());
        let mut tampered = json.clone();
        tampered.push(b' ');
        assert!(Manifest::verify(&key, &tampered, &sig, &version).is_err());
    }
}
