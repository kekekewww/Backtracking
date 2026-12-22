//! What the host keeps about each add-on: whether it is on, its settings and formats, and
//! whether it may control Backtracking.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::Path;

use backtracking_addon::manifest::validate_id;
use backtracking_addon::protocol::HostMessage;
use backtracking_addon::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::files;

pub(super) const FILE: &str = "addon-host-v1.json";
/// Where preferences that could not be read are kept once new ones are saved.
const UNREADABLE_FILE: &str = "addon-host-v1.unreadable.json";
const MAX_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct SavedAddon {
    pub(super) enabled: bool,
    pub(super) settings: BTreeMap<String, Value>,
    pub(super) formats: BTreeMap<String, String>,
    /// "Let this add-on control Backtracking". Off unless the user switched it on.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) control: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct SavedState {
    pub(super) addons: BTreeMap<String, SavedAddon>,
}

pub(super) fn read(root: &Path) -> Result<SavedState> {
    read_file(&root.join(FILE)).map_err(|reason| {
        Error::shown_with(
            "The settings of the add-ons cannot be read, so every add-on is off ({reason})",
            &[("reason", &reason)],
        )
    })
}

fn read_file(path: &Path) -> Result<SavedState> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(SavedState::default()),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    check_size(&bytes)?;
    let saved: SavedState = serde_json::from_slice(&bytes)?;
    for (id, state) in &saved.addons {
        validate_id(id)?;
        HostMessage::Welcome {
            contract: 1,
            app: String::new(),
            app_version: String::new(),
            settings: state.settings.clone(),
        }
        .validate()?;
    }
    Ok(saved)
}

pub(super) fn write(root: &Path, saved: &SavedState) -> Result<()> {
    let result = (|| {
        let bytes = serde_json::to_vec_pretty(saved)?;
        check_size(&bytes)?;
        files::replace(root, FILE, &bytes)
    })();
    result.map_err(cannot_save)
}

/// Keeps preferences that could not be read, which new ones would otherwise replace.
pub(super) fn set_aside(root: &Path) -> Result<()> {
    match fs::rename(root.join(FILE), root.join(UNREADABLE_FILE)) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(cannot_save(error)),
        _ => Ok(()),
    }
}

pub(super) fn cannot_save(reason: impl Display) -> Error {
    Error::shown_with(
        "The settings of the add-ons cannot be saved ({reason})",
        &[("reason", &reason)],
    )
}

fn check_size(bytes: &[u8]) -> Result<()> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(Error::new("more than 8 MiB"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::testing::TestDir;
    use super::*;
    use serde_json::json;

    #[test]
    fn preferences_round_trip_and_leave_an_old_preferences_folder_untouched() {
        let dir = TestDir::new();
        fs::create_dir(dir.0.join("Settings")).unwrap();
        fs::write(dir.0.join("Settings/history"), "600").unwrap();
        assert_eq!(read(&dir.0).unwrap(), SavedState::default());
        let saved = SavedState {
            addons: BTreeMap::from([(
                "com.example.test".into(),
                SavedAddon {
                    enabled: true,
                    settings: BTreeMap::from([
                        ("level".into(), json!(-6)),
                        ("mute".into(), json!(true)),
                    ]),
                    formats: BTreeMap::from([("main".into(), "5.1".into())]),
                    control: true,
                },
            )]),
        };
        write(&dir.0, &saved).unwrap();
        assert_eq!(read(&dir.0).unwrap(), saved);
        write(&dir.0, &SavedState::default()).unwrap();
        assert_eq!(read(&dir.0).unwrap(), SavedState::default());
        assert_eq!(
            fs::read_to_string(dir.0.join("Settings/history")).unwrap(),
            "600"
        );
        // Nothing else is left of the two writes.
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
    }

    #[test]
    fn preferences_that_cannot_be_read_are_kept_beside_the_new_ones() {
        let dir = TestDir::new();
        fs::write(dir.0.join(FILE), "{\"half\": ").unwrap();
        let reason = read(&dir.0).unwrap_err();
        assert!(reason.text().contains("cannot be read"), "{reason}");
        // The second time, nothing is there to keep.
        for _ in 0..2 {
            set_aside(&dir.0).unwrap();
            assert_eq!(
                fs::read_to_string(dir.0.join(UNREADABLE_FILE)).unwrap(),
                "{\"half\": "
            );
        }
        assert_eq!(read(&dir.0).unwrap(), SavedState::default());
    }
}
