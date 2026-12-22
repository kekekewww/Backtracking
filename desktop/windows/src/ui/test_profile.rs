//! Prepares the separate data folder a test copy of the app runs in, and feeds it audio that
//! needs no sound device. Both are ignored tests, run by hand with `LOCALAPPDATA` pointing at
//! that folder (the test refuses the user's own folder):
//!
//! - `seed_test_profile` installs and enables the test tone add-on from
//!   `crates/backtracking-addon/target/test-tone.btaddon`, chooses its format and writes the
//!   capture sources and a few settings.
//! - `serve_stereo_sender` publishes a two-channel tone as a Sender for a while, so lane B can
//!   capture something too.
//! - `serve_wide_sender` publishes 12 steady tones, with or without 7.1.4 speaker labels;
//!   `BACKTRACKING_TEST_WIDE_TONES=spread` spaces them from 50 Hz to 12 kHz.
//! - `serve_spectrum_sender` publishes known material once, for colour by frequency: low and
//!   high bursts, a sweep, pink noise and drums (`BACKTRACKING_TEST_SPECTRUM_SIDES=split`
//!   plays them in another order on the right). Choose it with `sender-spectrum` for a lane.
//!
//! Settings, all optional:
//! - `BACKTRACKING_TEST_SYSTEM_FORMAT`: select System with All channels in lane A. A test
//!   instance accepts `5.1`, `7.1` or `7.1.4` followed by `:all` or `:stereo`.
//! - `BACKTRACKING_TEST_FORMAT`: `stereo`, `5.1` or `7.1.4` (default) for the test tone.
//! - `BACKTRACKING_TEST_LANE_B`: `off` (default), `sender` (the stereo Sender), `sender-7.1.4`
//!   (labelled), `sender-7.1.4-unlabelled`, `tone` or `atmos`. For either 7.1.4 value, run
//!   `serve_wide_sender` in the test profile alongside the test copy.
//! - `BACKTRACKING_TEST_LANE_B_ROUTE`: `all` stores All channels as lane B's route, as a choice
//!   kept from a wider device would be.
//! - `BACKTRACKING_TEST_PREFERENCES`: `name=value` pairs separated by `;`, named like the files
//!   in `Settings`, for example `split-waveform=1;history-seconds=600;meter-unit=LUFS`.
//! - `BACKTRACKING_TEST_SENDER_SECONDS`: how long the Sender runs (default 40).
//! - `BACKTRACKING_TEST_ADDONS`: which add-ons are installed, separated by `,`: `tone` (the
//!   default), `quits` (a package whose program exits at once, so it fails), `broken` (an
//!   installed folder whose `addon.json` cannot be read), or `none`. Add-ons from an earlier
//!   seed are removed first. Two more: `tone-opens` installs the test tone, under the same id,
//!   with the `open-files` capability for `.ec3` files (it ignores the file, but it makes a
//!   second add-on that opens them), and `atmos` installs the Dolby Atmos add-on from
//!   `BACKTRACKING_TEST_ATMOS_PACKAGE` (the path of a built `backtracking-joc.btaddon`), switches its
//!   `play_through_speakers` setting off as soon as it runs (and `capture_objects` on when `BACKTRACKING_TEST_ATMOS_OBJECTS=1`) and waits until the host holds
//!   that value. Nothing may make sound, so no file is ever opened before that.
//!   `theme` installs the example appearance add-on (`com.example.theme`) from
//!   `BACKTRACKING_TEST_THEME_PACKAGE`, or else packs
//!   `crates/backtracking-addon/examples/theme-package` with the `theme_example` example built
//!   in that crate (`cargo build --locked --release --example theme_example`) into
//!   `<LOCALAPPDATA>\packages\theme.btaddon`, and waits until it offers its look. Choose the look with `addon-look=com.example.theme` in
//!   `BACKTRACKING_TEST_PREFERENCES`, or with the harness's `look=` step.
//!   `control` installs and enables the example control add-on (`com.example.control`) packed
//!   the same way from `examples/control-package` and the `control_example` example. Its
//!   control switch stays off, as for any new add-on.
//! - `BACKTRACKING_TEST_EXTRA_PACKAGES`: more packages to install and enable, separated by `;`.
//! - `BACKTRACKING_TEST_ALLOW_CONTROL`: add-on ids whose control switch is turned on, separated
//!   by `,`, for tests that are not about asking the user.
//! - `BACKTRACKING_TEST_LANE_A`: `tone` (default when the test tone is installed), `atmos`
//!   (default when only the Atmos add-on is) or `off`. Lane B takes `atmos` as well. To see a
//!   missing source: `stopped` (the add-on from `quits`, which has stopped), `gone` (the test
//!   tone no longer offers it) or `uninstalled` (no such add-on).
//! - `BACKTRACKING_TEST_LANES`: every lane, in place of the two above, separated by `,`:
//!   `<source>[:<route>][*<count>]`. A source is `tone`, `atmos`, `sender`, `sender-7.1.4`,
//!   `sender-spectrum` or `system`; a route `merged` (the default; `all` for `system`), `left`,
//!   `right`, `side` or `all`; `*<count>` repeats the lane. `tone:left*64` is 64 mono lanes of
//!   the test tone. Lanes A and B are written as older versions read them, and every lane to
//!   `capture-lanes-v1`.
//!
//! Seeding also writes packages to drop on the window into `<LOCALAPPDATA>\packages`:
//! `tone-0.2.0.btaddon` (the test tone with a newer version), `quits.btaddon`,
//! `not-a-package.btaddon` (not a ZIP file) and `not-audio.ec3` (text, for the Atmos add-on).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use backtracking_addon::package;
use backtracking_core::{ChannelRoute, SenderEndpoint, capture_clock_ns};

use crate::addons::{AddonManager, AddonReply, AddonState};
use crate::controller::{CaptureSource, SourceSettings};
use crate::preferences::{Key, Preferences, serialize_lanes, serialize_sources};

const ADDON_ID: &str = "com.example.test-tone";
const QUITS_ID: &str = "com.example.quits";
const BROKEN_ID: &str = "com.example.broken";
const ATMOS_ID: &str = "com.kamelkyp.backtracking.joc";
const ATMOS_SETTING: &str = "play_through_speakers";
const THEME_ID: &str = "com.example.theme";
/// Sender ids are hexadecimal digits and dashes.
const STEREO_SENDER_ID: &str = "c1c1-5e7d-0002";
const STEREO_SENDER_NAME: &str = "Stereo test tone";
const SPECTRUM_SENDER_ID: &str = "c1c1-5e7d-0005";
const SPECTRUM_SENDER_NAME: &str = "Spectrum test";
const WIDE_SENDER_ID: &str = "c3c1-5e7d-0012";
const WIDE_SENDER_NAME: &str = "7.1.4 test tone";
const WIDE_SENDER_LABELS: [&str; 12] = [
    "FL", "FR", "FC", "LFE", "Lb", "Rb", "Ls", "Rs", "TFL", "TFR", "TBL", "TBR",
];

/// The folder in `LOCALAPPDATA`, after checking that it is not the user's own.
fn test_folder() -> PathBuf {
    let folder = PathBuf::from(
        std::env::var_os("LOCALAPPDATA").expect("run with LOCALAPPDATA set to a test folder"),
    );
    fs::create_dir_all(&folder).unwrap();
    crate::startup::check_test_data_folder().expect("LOCALAPPDATA must be a separate test folder");
    dunce::canonicalize(folder).unwrap()
}

fn wait_for(mut condition: impl FnMut() -> bool, reason: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out: {reason}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn preference_key(name: &str) -> Option<Key> {
    Some(match name {
        "history-seconds" => Key::History,
        "split-waveform" => Key::SplitWaveform,
        "waveform-only" => Key::WaveformOnly,
        "meter-unit" => Key::Meter,
        "meter-b-unit" => Key::MeterB,
        "meter-units-after-b-v1" => Key::MeterUnitsAfterB,
        "transparency-percent" => Key::Transparency,
        "show-level-meters" => Key::ShowMeters,
        "always-on-top" => Key::AlwaysOnTop,
        "wide-lane-export-v1" => Key::WideExport,
        "show-second-lines" => Key::SecondsLines,
        "keep-quiet-sections" => Key::RetainSilence,
        "hide-silent-channels" => Key::HideSilentChannels,
        "multichannel-pair-render" => Key::PairRender,
        "hotkeys-v1" => Key::Hotkeys,
        "addon-look" => Key::AddonLook,
        "waveform-color" => Key::WaveformColor,
        "waveform-gradient-v1" => Key::WaveformGradient,
        _ => return None,
    })
}

/// Writes a copy of the unpacked test tone with other manifest fields, packed as `output`.
fn repack(unpacked: &Path, work: &Path, changes: &[(&str, &str)], output: &Path) {
    repack_manifest(
        unpacked,
        work,
        |manifest| {
            for (field, value) in changes {
                manifest[*field] = serde_json::Value::from(*value);
            }
        },
        output,
    );
}

/// The same, with any change to the manifest.
fn repack_manifest(
    unpacked: &Path,
    work: &Path,
    change: impl FnOnce(&mut serde_json::Value),
    output: &Path,
) {
    let copy = work.join(output.file_stem().unwrap());
    if copy.exists() {
        fs::remove_dir_all(&copy).unwrap();
    }
    fs::create_dir_all(copy.join("bin")).unwrap();
    fs::copy(
        unpacked.join("bin/test-tone.exe"),
        copy.join("bin/test-tone.exe"),
    )
    .unwrap();
    let mut manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(unpacked.join("addon.json")).unwrap()).unwrap();
    change(&mut manifest);
    fs::write(copy.join("addon.json"), manifest.to_string()).unwrap();
    if output.exists() {
        fs::remove_file(output).unwrap();
    }
    package::pack(&copy, output).unwrap();
    fs::remove_dir_all(&copy).unwrap();
}

/// The example appearance add-on as a package: `BACKTRACKING_TEST_THEME_PACKAGE`, or one
/// packed from its package folder and the built example program into `output`.
fn theme_package(work: &Path, output: &Path) -> PathBuf {
    if let Some(path) = std::env::var_os("BACKTRACKING_TEST_THEME_PACKAGE") {
        return PathBuf::from(path);
    }
    example_package(work, "theme", output)
}

/// An example add-on of the SDK crate, `theme` or `control`, packed from its package folder
/// and the built example program into `output`.
fn example_package(work: &Path, name: &str, output: &Path) -> PathBuf {
    let addon = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../crates/backtracking-addon");
    let example = format!("{name}_example");
    let program = ["release", "debug"]
        .into_iter()
        .map(|profile| {
            addon
                .join("target")
                .join(profile)
                .join(format!("examples/{example}.exe"))
        })
        .find(|program| program.is_file())
        .unwrap_or_else(|| {
            panic!(
                "build the example first: cargo build --locked --release --manifest-path \
                 crates/backtracking-addon/Cargo.toml --example {example}"
            )
        });
    let folder = work.join(format!("{name}-package"));
    if folder.exists() {
        fs::remove_dir_all(&folder).unwrap();
    }
    fs::create_dir_all(folder.join("bin")).unwrap();
    fs::copy(
        addon.join(format!("examples/{name}-package/addon.json")),
        folder.join("addon.json"),
    )
    .unwrap();
    fs::copy(program, folder.join(format!("bin/{name}-example.exe"))).unwrap();
    if output.exists() {
        fs::remove_file(output).unwrap();
    }
    package::pack(&folder, output).unwrap();
    fs::remove_dir_all(&folder).unwrap();
    output.to_path_buf()
}

#[test]
#[ignore = "prepares a test copy's data folder; run by hand with LOCALAPPDATA set to it"]
fn seed_test_profile() {
    let folder = test_folder();
    let root = folder.join("Backtracking");
    let format = std::env::var("BACKTRACKING_TEST_FORMAT").unwrap_or_else(|_| "7.1.4".into());
    let tone_package = std::env::var_os("BACKTRACKING_TEST_ADDON_PACKAGE").map_or_else(
        || {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../crates/backtracking-addon/target/test-tone.btaddon")
        },
        PathBuf::from,
    );
    let wanted = std::env::var("BACKTRACKING_TEST_ADDONS").unwrap_or_else(|_| "tone".into());
    let wanted: Vec<&str> = wanted
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    for name in &wanted {
        assert!(
            ["tone", "tone-opens", "quits", "broken", "atmos", "theme", "control", "none"]
                .contains(name),
            "BACKTRACKING_TEST_ADDONS takes tone, tone-opens, quits, broken, atmos, theme, \
             control or none, not {name}"
        );
    }
    let tone_installed = wanted.contains(&"tone") || wanted.contains(&"tone-opens");

    // Packages to drop on the window, made from the test tone's own program.
    let packages = folder.join("packages");
    let work = packages.join("work");
    fs::create_dir_all(&work).unwrap();
    let unpacked = package::install(&tone_package, &work)
        .map(|info| work.join(info.manifest.id))
        .unwrap();
    repack(
        &unpacked,
        &work,
        &[("version", "0.2.0")],
        &packages.join("tone-0.2.0.btaddon"),
    );
    repack(
        &unpacked,
        &work,
        &[
            ("id", QUITS_ID),
            ("name", "Quits at once"),
            (
                "description",
                "A test package whose program stops as soon as it starts.",
            ),
        ],
        &packages.join("quits.btaddon"),
    );
    repack_manifest(
        &unpacked,
        &work,
        |manifest| {
            manifest["name"] = "Test tone with files".into();
            manifest["capabilities"]
                .as_array_mut()
                .unwrap()
                .push("open-files".into());
            manifest["open_files"] =
                serde_json::json!({"description": "E-AC-3 audio", "extensions": ["ec3"]});
        },
        &packages.join("tone-opens.btaddon"),
    );
    let theme = wanted
        .contains(&"theme")
        .then(|| theme_package(&work, &packages.join("theme.btaddon")));
    let control = wanted
        .contains(&"control")
        .then(|| example_package(&work, "control", &packages.join("control.btaddon")));
    // A file the Atmos add-on cannot decode, to see an add-on's error message.
    fs::write(
        packages.join("not-audio.ec3"),
        "This is not an E-AC-3 stream.",
    )
    .unwrap();
    fs::write(
        packages.join("not-a-package.btaddon"),
        "This is not a ZIP file.",
    )
    .unwrap();
    fs::remove_dir_all(&work).unwrap();

    // Only the add-ons asked for this time.
    for old in ["addons", "addon-data"] {
        let path = root.join(old);
        if path.exists() {
            fs::remove_dir_all(path).unwrap();
        }
    }
    let state = root.join("addon-host-v1.json");
    if state.exists() {
        fs::remove_file(state).unwrap();
    }
    if wanted.contains(&"broken") {
        let broken = root.join("addons").join(BROKEN_ID);
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join("addon.json"), "{ \"contract\": 1, \"id\": ").unwrap();
    }

    let manager = AddonManager::new(root.clone(), env!("CARGO_PKG_VERSION"), "en").unwrap();
    let handle = manager.handle();
    fn reply<T>(reply: AddonReply<T>) -> T {
        reply
            .recv_timeout(Duration::from_secs(15))
            .expect("add-on manager answers")
            .unwrap_or_else(|error| panic!("the add-on manager refused: {error}"))
    }
    if tone_installed {
        let path = if wanted.contains(&"tone-opens") {
            packages.join("tone-opens.btaddon")
        } else {
            tone_package
        };
        let inspected = reply(handle.inspect(path.clone()));
        reply(handle.install(path, inspected.identity));
        reply(handle.set_enabled(ADDON_ID, true));
        let running = |format: Option<&str>| {
            handle.snapshot().addon(ADDON_ID).is_some_and(|addon| {
                addon.state == AddonState::Running
                    && addon
                        .sources
                        .iter()
                        .any(|source| format.is_none_or(|format| source.format == format))
            })
        };
        wait_for(|| running(None), "the test tone runs");
        reply(handle.select_format(ADDON_ID, "main", &format));
        wait_for(
            || running(Some(&format)),
            "the test tone uses the chosen format",
        );
    }
    if wanted.contains(&"atmos") {
        let atmos_package = PathBuf::from(
            std::env::var_os("BACKTRACKING_TEST_ATMOS_PACKAGE")
                .expect("set BACKTRACKING_TEST_ATMOS_PACKAGE to the Atmos add-on package"),
        );
        let inspected = reply(handle.inspect(atmos_package.clone()));
        reply(handle.install(atmos_package, inspected.identity));
        reply(handle.set_enabled(ATMOS_ID, true));
        wait_for(
            || {
                handle
                    .snapshot()
                    .addon(ATMOS_ID)
                    .is_some_and(|addon| addon.state == AddonState::Running)
            },
            "the Atmos add-on runs",
        );
        // Before anything else can happen: it plays through the speakers unless told not to.
        // The add-on is Running before it has described its settings; ask again until they exist.
        let mut settings = vec![(ATMOS_SETTING, false)];
        if std::env::var("BACKTRACKING_TEST_ATMOS_OBJECTS").is_ok_and(|value| value == "1") {
            settings.push(("capture_objects", true));
        }
        for (key, value) in settings {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let answer = handle
                    .set_setting(ATMOS_ID, key, serde_json::json!(value))
                    .recv_timeout(Duration::from_secs(15))
                    .expect("add-on manager answers");
                match answer {
                    Ok(()) => break,
                    Err(error) => {
                        assert!(Instant::now() < deadline, "{key} refused: {error}");
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
            wait_for(
                || {
                    handle.snapshot().addon(ATMOS_ID).is_some_and(|addon| {
                        addon.settings.iter().any(|setting| {
                            setting.declaration.key == key
                                && setting.value == serde_json::json!(value)
                        })
                    })
                },
                "the Atmos add-on holds the setting",
            );
        }
    }
    if let Some(path) = theme {
        let inspected = reply(handle.inspect(path.clone()));
        reply(handle.install(path, inspected.identity));
        reply(handle.set_enabled(THEME_ID, true));
        wait_for(
            || {
                handle
                    .try_appearances()
                    .is_some_and(|offers| offers.contains_key(THEME_ID))
            },
            "the example appearance add-on offers its look",
        );
    }
    let extra = std::env::var_os("BACKTRACKING_TEST_EXTRA_PACKAGES").unwrap_or_default();
    for path in control.into_iter().chain(
        extra
            .to_string_lossy()
            .split(';')
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from),
    ) {
        let inspected = reply(handle.inspect(path.clone()));
        let id = inspected.info.manifest.id.clone();
        reply(handle.install(path, inspected.identity));
        reply(handle.set_enabled(&id, true));
    }
    // Only for tests that are not about asking the user: their consent is a click otherwise.
    for id in std::env::var("BACKTRACKING_TEST_ALLOW_CONTROL")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        reply(handle.set_control_allowed(id, true));
    }
    if wanted.contains(&"quits") {
        // Its program says hello as the test tone, is refused and exits with an error.
        let path = packages.join("quits.btaddon");
        let inspected = reply(handle.inspect(path.clone()));
        reply(handle.install(path, inspected.identity));
        reply(handle.set_enabled(QUITS_ID, true));
    }

    let tone = SourceSettings {
        source: CaptureSource::Addon {
            addon_id: ADDON_ID.into(),
            source_id: "main".into(),
            name: "Test tone".into(),
        },
        route: ChannelRoute::Merged,
    };
    let atmos = SourceSettings {
        source: CaptureSource::Addon {
            addon_id: ATMOS_ID.into(),
            source_id: "main".into(),
            name: "Dolby Atmos file".into(),
        },
        route: ChannelRoute::Merged,
    };
    // A lane whose add-on is stopped, whose source the add-on no longer offers, and whose
    // add-on is not installed: the three ways a saved add-on source can be missing.
    let missing = |addon_id: &str, source_id: &str, name: &str| SourceSettings {
        source: CaptureSource::Addon {
            addon_id: addon_id.into(),
            source_id: source_id.into(),
            name: name.into(),
        },
        route: ChannelRoute::Merged,
    };
    let spectrum_sender = SourceSettings {
        source: CaptureSource::Sender {
            id: SPECTRUM_SENDER_ID.into(),
            name: SPECTRUM_SENDER_NAME.into(),
        },
        route: ChannelRoute::Merged,
    };
    let lane_a = match std::env::var("BACKTRACKING_TEST_LANE_A").as_deref() {
        _ if std::env::var_os("BACKTRACKING_TEST_SYSTEM_FORMAT").is_some() => {
            Some(SourceSettings {
                source: CaptureSource::System,
                route: ChannelRoute::AllChannels,
            })
        }
        Ok("tone") => Some(tone.clone()),
        Ok("sender-spectrum") => Some(spectrum_sender.clone()),
        Ok("atmos") => Some(atmos.clone()),
        Ok("off") => None,
        Ok("stopped") => Some(missing(QUITS_ID, "main", "Quits at once stream")),
        Ok("gone") => Some(missing(ADDON_ID, "old-stream", "Old stream")),
        Ok("uninstalled") => Some(missing("com.example.removed", "main", "Removed stream")),
        Ok(other) => panic!(
            "BACKTRACKING_TEST_LANE_A is tone, sender-spectrum, atmos, stopped, gone, uninstalled \
             or off, not {other}"
        ),
        Err(_) if tone_installed => Some(tone.clone()),
        Err(_) if wanted.contains(&"atmos") => Some(atmos.clone()),
        Err(_) => Some(tone.clone()),
    };
    let lane_b = match std::env::var("BACKTRACKING_TEST_LANE_B").as_deref() {
        Ok("sender") => Some(SourceSettings {
            source: CaptureSource::Sender {
                id: STEREO_SENDER_ID.into(),
                name: STEREO_SENDER_NAME.into(),
            },
            route: ChannelRoute::Merged,
        }),
        Ok("sender-7.1.4" | "sender-7.1.4-unlabelled") => Some(SourceSettings {
            source: CaptureSource::Sender {
                id: WIDE_SENDER_ID.into(),
                name: WIDE_SENDER_NAME.into(),
            },
            route: ChannelRoute::Merged,
        }),
        Ok("tone") => Some(tone.clone()),
        Ok("atmos") => Some(atmos.clone()),
        Ok("sender-spectrum") => Some(spectrum_sender.clone()),
        Ok("off") | Err(_) => None,
        Ok(other) => panic!(
            "BACKTRACKING_TEST_LANE_B is off, sender, sender-7.1.4, sender-7.1.4-unlabelled, sender-spectrum, tone or atmos, not {other}"
        ),
    };
    // A stored All channels choice on a source of two channels, which falls back to Merged.
    let lane_b = lane_b.map(
        |settings| match std::env::var("BACKTRACKING_TEST_LANE_B_ROUTE") {
            Ok(route) if route == "all" => SourceSettings {
                route: ChannelRoute::AllChannels,
                ..settings
            },
            _ => settings,
        },
    );
    let preferences = Preferences::in_data_root(&root);
    match std::env::var("BACKTRACKING_TEST_LANES") {
        Ok(lanes) => {
            let lanes = test_lanes(&lanes, &tone, &atmos, &spectrum_sender);
            preferences
                .save(Key::CaptureSources, &serialize_sources(&lanes))
                .unwrap();
            preferences
                .save(Key::CaptureLanes, &serialize_lanes(&lanes))
                .unwrap();
        }
        Err(_) => preferences
            .save(Key::CaptureSources, &serialize_sources(&[lane_a, lane_b]))
            .unwrap(),
    }
    // Exports stay in the test folder, and the window does not sit above the user's.
    let exports = folder.join("exports");
    preferences
        .save(Key::Output, exports.join("output").to_str().unwrap())
        .unwrap();
    preferences
        .save(Key::SavedSnapshots, exports.join("saved").to_str().unwrap())
        .unwrap();
    preferences.save(Key::AlwaysOnTop, "0").unwrap();
    for pair in std::env::var("BACKTRACKING_TEST_PREFERENCES")
        .unwrap_or_default()
        .split(';')
    {
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        let key =
            preference_key(name.trim()).unwrap_or_else(|| panic!("unknown preference {name}"));
        preferences.save(key, value.trim()).unwrap();
    }
    drop(manager);
    eprintln!(
        "test profile ready in {} with add-ons {wanted:?} (test tone at {format}); packages in {}",
        folder.display(),
        packages.display()
    );
}

/// The lanes `BACKTRACKING_TEST_LANES` names (see the module's notes).
fn test_lanes(
    text: &str,
    tone: &SourceSettings,
    atmos: &SourceSettings,
    spectrum_sender: &SourceSettings,
) -> Vec<Option<SourceSettings>> {
    let sender = |id: &str, name: &str| CaptureSource::Sender {
        id: id.into(),
        name: name.into(),
    };
    let mut lanes = Vec::new();
    for lane in text
        .split(',')
        .map(str::trim)
        .filter(|lane| !lane.is_empty())
    {
        let (lane, count) = match lane.split_once('*') {
            Some((lane, count)) => (lane, count.trim().parse::<usize>().unwrap()),
            None => (lane, 1),
        };
        let (source, route) = match lane.split_once(':') {
            Some((source, route)) => (source.trim(), Some(route.trim())),
            None => (lane.trim(), None),
        };
        let source = match source {
            "tone" => tone.source.clone(),
            "atmos" => atmos.source.clone(),
            "sender" => sender(STEREO_SENDER_ID, STEREO_SENDER_NAME),
            "sender-7.1.4" => sender(WIDE_SENDER_ID, WIDE_SENDER_NAME),
            "sender-spectrum" => spectrum_sender.source.clone(),
            "system" => CaptureSource::System,
            other => panic!(
                "a lane is tone, atmos, sender, sender-7.1.4, sender-spectrum or system, not {other}"
            ),
        };
        let route = match route {
            None if matches!(source, CaptureSource::System) => ChannelRoute::AllChannels,
            None | Some("merged") => ChannelRoute::Merged,
            Some("left") => ChannelRoute::Left,
            Some("right") => ChannelRoute::Right,
            Some("side") => ChannelRoute::Side,
            Some("all") => ChannelRoute::AllChannels,
            Some(other) => panic!("a route is merged, left, right, side or all, not {other}"),
        };
        lanes.extend(std::iter::repeat_n(
            Some(SourceSettings { source, route }),
            count,
        ));
    }
    assert!(
        (1..=crate::controller::MAX_LANES).contains(&lanes.len()),
        "BACKTRACKING_TEST_LANES names 1 to 64 lanes, not {}",
        lanes.len()
    );
    lanes
}

#[test]
#[ignore = "feeds a test copy a stereo Sender; run by hand with LOCALAPPDATA set to its folder"]
fn serve_stereo_sender() {
    serve_sender(
        STEREO_SENDER_ID,
        STEREO_SENDER_NAME,
        2,
        &[],
        |time, pair| {
            // A slow swell tells this lane apart from the steady test tone.
            let swell = 0.35 + 0.3 * (std::f64::consts::TAU * 0.5 * time).sin();
            pair[0] = (swell * (std::f64::consts::TAU * 300.0 * time).sin()) as f32;
            pair[1] = (swell * 0.6 * (std::f64::consts::TAU * 500.0 * time).sin()) as f32;
        },
    );
}

#[test]
#[ignore = "feeds a test copy a wide Sender; run by hand with LOCALAPPDATA set to its folder"]
fn serve_wide_sender() {
    let labels = match std::env::var("BACKTRACKING_TEST_LANE_B").as_deref() {
        Ok("sender-7.1.4") => WIDE_SENDER_LABELS.as_slice(),
        Ok("sender-7.1.4-unlabelled") => &[],
        _ => panic!("choose sender-7.1.4 or sender-7.1.4-unlabelled for lane B"),
    };
    // `spread`: log-spaced from 50 Hz to 12 kHz, so each row has its own colour by frequency.
    let spread = std::env::var("BACKTRACKING_TEST_WIDE_TONES").is_ok_and(|value| value == "spread");
    serve_sender(
        WIDE_SENDER_ID,
        WIDE_SENDER_NAME,
        12,
        labels,
        |time, frame| {
            for (channel, sample) in frame.iter_mut().enumerate() {
                let frequency = if spread {
                    50.0 * (12_000.0f64 / 50.0).powf(channel as f64 / 11.0)
                } else {
                    181.0 + 37.0 * channel as f64
                };
                // Start between zero crossings, including at the 48 kHz sample positions.
                *sample =
                    (0.25 * (std::f64::consts::TAU * (frequency * time + 0.12345)).sin()) as f32;
            }
        },
    );
}

#[test]
#[ignore = "feeds a test copy known material for colour by frequency; run by hand with LOCALAPPDATA set to its folder"]
fn serve_spectrum_sender() {
    const RATE: f64 = 48_000.0;
    let split =
        std::env::var("BACKTRACKING_TEST_SPECTRUM_SIDES").is_ok_and(|value| value == "split");
    let left = spectrum_program(RATE, false);
    let right = if split {
        spectrum_program(RATE, true)
    } else {
        left.clone()
    };
    serve_sender(
        SPECTRUM_SENDER_ID,
        SPECTRUM_SENDER_NAME,
        2,
        &[],
        move |time, pair| {
            let index = (time * RATE).round() as usize;
            pair[0] = left.get(index).copied().unwrap_or(0.0);
            pair[1] = right.get(index).copied().unwrap_or(0.0);
        },
    );
}

/// Three seconds of silence, then once: a 70 Hz burst, an 8 kHz burst, a log sweep from 40 Hz
/// to 12 kHz, pink noise and a kick with a hi-hat, 100 ms apart. `mirrored` swaps the bursts,
/// sweeps down and plays the drums before the noise, for the other side of a split view.
fn spectrum_program(rate: f64, mirrored: bool) -> Vec<f32> {
    use std::f64::consts::TAU;
    let samples = |seconds: f64| (seconds * rate) as usize;
    let mut out = vec![0.0f32; samples(3.0)];
    let gap = |out: &mut Vec<f32>| out.extend(std::iter::repeat_n(0.0, samples(0.1)));
    // 10 ms fades keep the edges from clicking across the whole spectrum.
    let fade = |index: usize, length: usize| {
        let edge = samples(0.01) as f64;
        (index as f64 / edge)
            .min((length - index) as f64 / edge)
            .min(1.0)
    };
    let tone = |out: &mut Vec<f32>, frequency: f64| {
        let length = samples(1.5);
        out.extend((0..length).map(|index| {
            (0.5 * fade(index, length) * (TAU * frequency * index as f64 / rate).sin()) as f32
        }));
    };
    let sweep = |out: &mut Vec<f32>, from: f64, to: f64| {
        let length = samples(5.0);
        let seconds = length as f64 / rate;
        let k = (to / from).ln();
        out.extend((0..length).map(|index| {
            let time = index as f64 / rate;
            let phase = TAU * from * seconds / k * ((k * time / seconds).exp() - 1.0);
            (0.5 * fade(index, length) * phase.sin()) as f32
        }));
    };
    // A fixed generator, so every run draws the same noise.
    let mut seed = 0x2545_f491_u32;
    let mut white = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        f64::from(seed) / f64::from(u32::MAX) * 2.0 - 1.0
    };
    let pink = |out: &mut Vec<f32>, white: &mut dyn FnMut() -> f64| {
        // Paul Kellet's economy filter.
        let (mut b0, mut b1, mut b2) = (0.0, 0.0, 0.0);
        let length = samples(2.0);
        out.extend((0..length).map(|index| {
            let w = white();
            b0 = 0.99765 * b0 + w * 0.0990460;
            b1 = 0.96300 * b1 + w * 0.2965164;
            b2 = 0.57000 * b2 + w * 1.0526913;
            (0.12 * fade(index, length) * (b0 + b1 + b2 + w * 0.1848)) as f32
        }));
    };
    let drums = |out: &mut Vec<f32>, white: &mut dyn FnMut() -> f64| {
        let length = samples(3.0);
        let beat = samples(0.5);
        let mut previous = 0.0;
        out.extend((0..length).map(|index| {
            let since_kick = (index % beat) as f64 / rate;
            // The pitch falls from 150 Hz to 50 Hz: the phase is its integral.
            let phase =
                TAU * (50.0 * since_kick + 100.0 * 0.03 * (1.0 - (-since_kick / 0.03).exp()));
            let kick = 0.8 * (-since_kick / 0.15).exp() * phase.sin();
            let since_hat = ((index + beat / 2) % beat) as f64 / rate;
            let noise = white();
            // A first difference leaves mostly the top of the noise.
            let hat = 0.35 * (-since_hat / 0.03).exp() * (noise - previous);
            previous = noise;
            (fade(index, length) * (kick + hat)) as f32
        }));
    };
    if mirrored {
        tone(&mut out, 8_000.0);
        gap(&mut out);
        tone(&mut out, 70.0);
        gap(&mut out);
        sweep(&mut out, 12_000.0, 40.0);
        gap(&mut out);
        drums(&mut out, &mut white);
        gap(&mut out);
        pink(&mut out, &mut white);
    } else {
        tone(&mut out, 70.0);
        gap(&mut out);
        tone(&mut out, 8_000.0);
        gap(&mut out);
        sweep(&mut out, 40.0, 12_000.0);
        gap(&mut out);
        pink(&mut out, &mut white);
        gap(&mut out);
        drums(&mut out, &mut white);
    }
    out
}

fn serve_sender(
    id: &str,
    name: &str,
    channels: usize,
    labels: &[&str],
    fill_frame: impl Fn(f64, &mut [f32]),
) {
    test_folder();
    let seconds = std::env::var("BACKTRACKING_TEST_SENDER_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(40.0f64);
    let mut sender = SenderEndpoint::with_id(id).unwrap();
    assert_eq!(
        sender.id(),
        id,
        "an earlier Sender with this id is still registered"
    );
    const RATE: u32 = 48_000;
    const FRAMES: usize = 480;
    if !labels.is_empty() {
        sender
            .update_with_labels(name, true, RATE, channels, labels)
            .unwrap();
    }
    let started = Instant::now();
    let clock = capture_clock_ns();
    let mut frame = 0u64;
    let mut block = vec![0.0f32; FRAMES * channels];
    while started.elapsed().as_secs_f64() < seconds {
        // Windows sleeps in coarse steps, so catch up with every block that is due.
        while frame * 1_000_000 / u64::from(RATE) <= started.elapsed().as_micros() as u64 {
            for (index, samples) in block.chunks_exact_mut(channels).enumerate() {
                let time = (frame + index as u64) as f64 / f64::from(RATE);
                fill_frame(time, samples);
            }
            let timestamp = clock + frame * 1_000_000_000 / u64::from(RATE);
            sender
                .publish(name, RATE, channels, timestamp, &block, &[])
                .unwrap();
            frame += FRAMES as u64;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}
