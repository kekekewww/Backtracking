//! What the tests of the host have in common.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use backtracking_addon::manifest::{Capability, Manifest, OpenFiles, RunEntry, current_platform};
use backtracking_addon::package;
use backtracking_addon::protocol::{
    Action, ChannelGroup, Format, Setting, SettingKind, Source, Transport, TransportState,
};
use serde_json::json;

use super::process::{AddonProcess, random_token};
use super::{AddonInfo, AddonSetting, AddonState};

pub(super) struct TestDir(pub(super) PathBuf);

impl TestDir {
    pub(super) fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "backtracking-addon-host-{}",
            random_token().unwrap()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) fn manifest(capabilities: Vec<Capability>) -> Manifest {
    Manifest {
        contract: 1,
        id: "com.example.test".into(),
        name: "Test".into(),
        version: "1".into(),
        author: "Test".into(),
        description: "Test".into(),
        homepage: None,
        license: None,
        open_files: capabilities
            .contains(&Capability::OpenFiles)
            .then(|| OpenFiles {
                description: "Audio".into(),
                extensions: vec!["wav".into()],
            }),
        capabilities,
        optional_capabilities: Vec::new(),
        run: BTreeMap::from([(
            current_platform().unwrap().into(),
            RunEntry {
                program: "test.exe".into(),
                args: Vec::new(),
            },
        )]),
    }
}

/// A running add-on that offers one of each.
pub(super) fn info(capabilities: Vec<Capability>) -> AddonInfo {
    let manifest = manifest(capabilities);
    let format = |id: &str, label: &str| Format {
        id: id.into(),
        label: label.into(),
    };
    AddonInfo {
        id: manifest.id.clone(),
        manifest: Some(manifest),
        enabled: true,
        state: AddonState::Running,
        pid: None,
        message: None,
        sources: vec![Source {
            id: "main".into(),
            name: "Test".into(),
            sender: "abc-123".into(),
            formats: vec![format("stereo", "Stereo"), format("5.1", "5.1")],
            format: "stereo".into(),
            groups: Some(vec![ChannelGroup {
                id: "channels".into(),
                label: "Channels".into(),
                channels: vec!["L".into(), "R".into()],
                positioned: false,
            }]),
            transport: Some(Transport {
                state: TransportState::Playing,
                position: 0.0,
                duration: Some(60.0),
            }),
        }],
        settings: vec![AddonSetting {
            declaration: Setting {
                key: "level".into(),
                label: "Level".into(),
                help: None,
                kind: SettingKind::Number {
                    default: -12.0,
                    min: -60.0,
                    max: 0.0,
                    step: 1.0,
                },
            },
            value: json!(-12),
        }],
        actions: vec![Action {
            id: "restart".into(),
            label: "Restart".into(),
        }],
        control_allowed: false,
        control_asked: false,
        log: None,
    }
}

/// An installed add-on, whose program holds its version.
pub(super) fn write_folder(folder: &Path, id: &str, version: &str) {
    write_package(folder, id, version, Vec::new());
}

fn write_package(folder: &Path, id: &str, version: &str, capabilities: Vec<Capability>) {
    let mut manifest = manifest(capabilities);
    manifest.id = id.into();
    manifest.version = version.into();
    fs::create_dir_all(folder).unwrap();
    fs::write(
        folder.join("addon.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    fs::write(folder.join("test.exe"), version).unwrap();
}

pub(super) fn test_package(root: &Path, id: &str, name: &str) -> PathBuf {
    write_folder(&root.join(name), id, "1");
    pack(root, name)
}

/// A package of an add-on that asks to control Backtracking.
pub(super) fn control_package(root: &Path, version: &str) -> PathBuf {
    let id = "com.example.control";
    write_package(&root.join(version), id, version, vec![Capability::Control]);
    pack(root, version)
}

fn pack(root: &Path, name: &str) -> PathBuf {
    let path = root.join(format!("{name}.btaddon"));
    package::pack(root.join(name), &path).unwrap();
    path
}

/// Makes `link` lead to the folder `target`.
pub(super) fn link(link: &Path, target: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    // Anyone may make a junction, and only some users a symbolic link.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let output = std::process::Command::new("cmd.exe")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

/// A program that runs until it is ended: this one, which waits in one of its tests.
pub(super) fn child() -> AddonProcess {
    let executable = std::env::current_exe().unwrap();
    AddonProcess::launch(
        &executable,
        &[
            "--exact".into(),
            "addons::process::tests::helper_child".into(),
        ],
        executable.parent().unwrap(),
        &[("BACKTRACKING_PROCESS_UNIT_TEST_CHILD".into(), "1".into())],
        None,
    )
    .unwrap()
}

/// What `helper_addon` prints before it ends with exit code 7.
pub(super) const ADDON_SAID: [&str; 2] = ["This is the add-on", "It cannot go on"];

/// With these, the program of the tests is that add-on.
pub(super) fn addon_arguments() -> Vec<String> {
    [
        "--exact",
        "addons::process::tests::helper_addon",
        "--nocapture",
    ]
    .map(Into::into)
    .into()
}

/// The lines of a log, without the time in those of the host.
pub(super) fn log_lines(path: &Path) -> Vec<String> {
    let time = "--- 2026-12-22 14:03:05 ".len();
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| match line.strip_prefix("--- ") {
            Some(_) => format!("--- {}", &line[time..]),
            None => line.to_owned(),
        })
        .collect()
}

/// An installed add-on that fails at each start.
pub(super) fn write_failing(root: &Path, id: &str) {
    let folder = root.join("addons").join(id);
    write_folder(&folder, id, "1");
    let mut manifest = manifest(Vec::new());
    manifest.id = id.into();
    for run in manifest.run.values_mut() {
        run.args = addon_arguments();
    }
    fs::write(
        folder.join("addon.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    fs::copy(std::env::current_exe().unwrap(), folder.join("test.exe")).unwrap();
}
