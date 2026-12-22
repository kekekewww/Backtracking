//! What an add-on may offer, and what may be asked of it. Its manifest decides both.

use std::collections::BTreeSet;
use std::path::Path;

use backtracking_addon::manifest::Capability;
use backtracking_addon::protocol::{
    Action, HostMessage, Setting, SettingKind, Source, TransportCommand,
};
use backtracking_addon::{Error, Result};
use serde_json::Value;

use super::{AddonInfo, AddonState};

pub(super) fn has_capability(info: &AddonInfo, capability: Capability) -> bool {
    info.manifest
        .as_ref()
        .is_some_and(|manifest| manifest.capabilities.contains(&capability))
}

/// Leaves out what the manifest does not declare.
pub(super) fn filter_description(
    info: &AddonInfo,
    sources: &mut Vec<Source>,
    settings: &mut Vec<Setting>,
    actions: &mut Vec<Action>,
) {
    if !has_capability(info, Capability::Source) {
        sources.clear();
    }
    if !has_capability(info, Capability::Settings) {
        settings.clear();
    }
    if !has_capability(info, Capability::Actions) {
        actions.clear();
    }
}

pub(super) fn validate_description(
    sources: &[Source],
    settings: &[Setting],
    actions: &[Action],
) -> Result<()> {
    unique(sources.iter().map(|source| source.id.as_str()), "source id")?;
    unique(
        settings.iter().map(|setting| setting.key.as_str()),
        "setting key",
    )?;
    unique(actions.iter().map(|action| action.id.as_str()), "action id")?;
    for source in sources {
        unique(
            source.formats.iter().map(|format| format.id.as_str()),
            "format id",
        )?;
        if let Some(groups) = &source.groups {
            unique(groups.iter().map(|group| group.id.as_str()), "group id")?;
        }
    }
    for setting in settings {
        if let SettingKind::Choice { options, .. } = &setting.kind {
            unique(
                options.iter().map(|option| option.value.as_str()),
                "choice value",
            )?;
        }
    }
    Ok(())
}

fn unique<'a>(values: impl Iterator<Item = &'a str>, label: &str) -> Result<()> {
    let mut seen = BTreeSet::new();
    for value in values {
        if !seen.insert(value) {
            return Err(Error::new(format!("Duplicate {label}: {value}")));
        }
    }
    Ok(())
}

pub(super) fn setting_default(setting: &Setting) -> Value {
    match &setting.kind {
        SettingKind::Toggle { default } => Value::Bool(*default),
        SettingKind::Choice { default, .. } | SettingKind::Text { default } => {
            Value::String(default.clone())
        }
        SettingKind::Number { default, .. } => Value::from(*default),
    }
}

/// Checks a message of the app before the add-on gets it.
pub(super) fn validate_command(info: &AddonInfo, message: &HostMessage) -> Result<()> {
    if info.state != AddonState::Running {
        return Err(not_running());
    }
    message.validate()?;
    let capability = match message {
        HostMessage::SetSetting { .. } => Capability::Settings,
        HostMessage::RunAction { .. } => Capability::Actions,
        HostMessage::OpenFile { .. } => Capability::OpenFiles,
        HostMessage::SelectFormat { .. } | HostMessage::Transport { .. } => Capability::Source,
        HostMessage::ClipExported { .. } => Capability::Clips,
        _ => return Err(Error::new("This message is reserved for the add-on host")),
    };
    if !has_capability(info, capability) {
        return Err(Error::new("The add-on did not declare this capability"));
    }
    let source = |id: &str| info.sources.iter().find(|source| source.id == id);
    match message {
        HostMessage::SetSetting { key, value } => info
            .settings
            .iter()
            .find(|setting| setting.declaration.key == *key)
            .ok_or_else(not_offered)?
            .declaration
            .validate_value(value)?,
        HostMessage::RunAction { id } => {
            if !info.actions.iter().any(|action| action.id == *id) {
                return Err(not_offered());
            }
        }
        HostMessage::OpenFile { path } => {
            let path = Path::new(path);
            let extension = path.extension().and_then(|value| value.to_str());
            let open = info
                .manifest
                .as_ref()
                .and_then(|manifest| manifest.open_files.as_ref());
            if !extension.zip(open).is_some_and(|(extension, open)| {
                open.extensions
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(extension))
            }) {
                return Err(Error::shown("The add-on does not open files of this kind"));
            }
            if !path.is_file() {
                return Err(Error::shown("The file does not exist"));
            }
        }
        HostMessage::SelectFormat { source: id, format } => {
            if !source(id).is_some_and(|source| source.formats.iter().any(|f| f.id == *format)) {
                return Err(not_offered());
            }
        }
        HostMessage::Transport {
            source: id,
            command,
            position,
        } => {
            let transport = source(id)
                .and_then(|source| source.transport.as_ref())
                .ok_or_else(not_offered)?;
            if *command == TransportCommand::Seek
                && position
                    .zip(transport.duration)
                    .is_some_and(|(position, duration)| position > duration)
            {
                return Err(Error::new("Seek position exceeds the source duration"));
            }
        }
        HostMessage::ClipExported {
            files,
            sample_rate,
            frames,
        } if files.is_empty() || *sample_rate == 0 || *frames == 0 => {
            return Err(Error::new(
                "Clip notification requires files, a sample rate and audio frames",
            ));
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn not_running() -> Error {
    Error::shown("The add-on is not running")
}

/// The add-on changed what it offers after a window drew it.
fn not_offered() -> Error {
    Error::shown("The add-on no longer offers this")
}

#[cfg(test)]
mod tests {
    use super::super::testing::info;
    use super::*;
    use serde_json::json;

    #[test]
    fn outbound_commands_require_capabilities_and_known_valid_values() {
        let empty = info(Vec::new());
        let set = |key: &str, value| HostMessage::SetSetting {
            key: key.into(),
            value: json!(value),
        };
        let run = |id: &str| HostMessage::RunAction { id: id.into() };
        let select = |format: &str| HostMessage::SelectFormat {
            source: "main".into(),
            format: format.into(),
        };
        let transport = |command, position| HostMessage::Transport {
            source: "main".into(),
            command,
            position,
        };
        let clip = |files: &[&str], sample_rate, frames| HostMessage::ClipExported {
            files: files.iter().map(ToString::to_string).collect(),
            sample_rate,
            frames,
        };
        for command in [
            set("level", -6),
            run("restart"),
            HostMessage::OpenFile {
                path: "C:\\test.wav".into(),
            },
            select("5.1"),
            transport(TransportCommand::Play, None),
            clip(&["C:\\test.wav"], 48000, 100),
        ] {
            let refusal = validate_command(&empty, &command).unwrap_err();
            assert!(refusal.text().contains("capability"), "{refusal}");
        }
        let mut full = info(vec![
            Capability::Source,
            Capability::Settings,
            Capability::Actions,
            Capability::Clips,
        ]);
        for (command, allowed) in [
            (set("level", -6), true),
            (set("level", 1), false),
            (run("restart"), true),
            (select("5.1"), true),
            (transport(TransportCommand::Seek, Some(61.0)), false),
            (transport(TransportCommand::Seek, Some(f64::NAN)), false),
            (clip(&["C:\\test.wav"], 48000, 100), true),
            (clip(&[], 48000, 100), false),
            (clip(&["C:\\test.wav"], 0, 100), false),
            (clip(&["C:\\test.wav"], 48000, 0), false),
        ] {
            assert_eq!(validate_command(&full, &command).is_ok(), allowed);
        }
        for unknown in [set("other", -6), run("other"), select("missing")] {
            assert_eq!(validate_command(&full, &unknown), Err(not_offered()));
        }
        full.state = AddonState::Stopped;
        assert_eq!(validate_command(&full, &run("restart")), Err(not_running()));
    }

    #[test]
    fn a_file_goes_only_to_an_addon_that_opens_its_kind() {
        let dir = super::super::testing::TestDir::new();
        let path = dir.0.join("Take 1.WAV");
        std::fs::write(&path, b"").unwrap();
        let info = info(vec![Capability::OpenFiles]);
        let open = |path: &Path| {
            let path = path.to_str().unwrap().into();
            validate_command(&info, &HostMessage::OpenFile { path })
        };
        open(&path).unwrap();
        let missing = open(&dir.0.join("other.wav")).unwrap_err();
        assert_eq!(missing.text(), "The file does not exist");
        for other in ["Take 1.mp3", "Take 1"] {
            let refusal = open(&dir.0.join(other)).unwrap_err();
            assert!(refusal.text().contains("of this kind"), "{refusal}");
        }
    }

    #[test]
    fn undeclared_inbound_lists_are_ignored() {
        let empty = info(Vec::new());
        let mut sources = empty.sources.clone();
        let mut settings = empty
            .settings
            .iter()
            .map(|setting| setting.declaration.clone())
            .collect();
        let mut actions = empty.actions.clone();
        filter_description(&empty, &mut sources, &mut settings, &mut actions);
        assert!(sources.is_empty() && settings.is_empty() && actions.is_empty());
        let source_only = info(vec![Capability::Source]);
        let mut sources = source_only.sources.clone();
        filter_description(&source_only, &mut sources, &mut settings, &mut actions);
        assert_eq!(sources.len(), 1);
    }

    #[test]
    fn ambiguous_source_format_group_and_setting_ids_are_rejected() {
        let info = info(vec![Capability::Source]);
        assert!(validate_description(&info.sources, &[], &[]).is_ok());
        assert!(
            validate_description(
                &[info.sources[0].clone(), info.sources[0].clone()],
                &[],
                &[]
            )
            .is_err()
        );
        let mut source = info.sources[0].clone();
        source.formats.push(source.formats[0].clone());
        assert!(validate_description(&[source], &[], &[]).is_err());
        let mut source = info.sources[0].clone();
        let groups = source.groups.as_mut().unwrap();
        groups.push(groups[0].clone());
        assert!(validate_description(&[source], &[], &[]).is_err());
        let setting = info.settings[0].declaration.clone();
        assert!(validate_description(&[], &[setting.clone(), setting], &[]).is_err());
    }
}
