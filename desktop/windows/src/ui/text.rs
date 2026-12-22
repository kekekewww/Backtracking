//! The words of the window that take more than a look into the translations (`tr`): they depend on
//! a count, a state or a kind. Every other text stands where it is shown, as `tr("Clear capture")`.

use backtracking_addon::manifest::{Capability, OpenFiles};
use backtracking_addon::protocol::MessageLevel;
use backtracking_core::ChannelRoute;
pub(crate) use backtracking_ui::text::{Language, tr, tr_with};
use std::fmt::Display;

use crate::hotkeys::{Action, BindingError, Key, ReservedShortcut};
use crate::preferences::WaveformColoring;

/// Something an add-on did through `control` that the status line notes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ControlNote {
    Started,
    Paused,
    Cleared,
    SourcesChanged,
}

pub(crate) trait Words: Copy {
    fn tr(self, english: &'static str) -> &'static str;
    fn tr_with(self, english: &'static str, values: &[(&str, &dyn Display)]) -> String;
    fn reason(self, error: &backtracking_addon::Error) -> String;

    /// The tooltip of one of the two rows on top of a lane wider than stereo.
    fn pair_row(self, left: bool) -> &'static str {
        if left {
            self.tr("L: the left side of all channels mixed to stereo")
        } else {
            self.tr("R: the right side of all channels mixed to stereo")
        }
    }

    fn pair_render(self, binaural: bool) -> &'static str {
        if binaural {
            self.tr("Binaural")
        } else {
            self.tr("Stereo")
        }
    }

    /// What the Channel route list calls a route.
    fn route(self, route: ChannelRoute) -> &'static str {
        match route {
            ChannelRoute::Merged => self.tr("Merged"),
            ChannelRoute::Left => self.tr("Left"),
            ChannelRoute::Right => self.tr("Right"),
            ChannelRoute::Center => self.tr("Center"),
            ChannelRoute::Mid => self.tr("Mid"),
            ChannelRoute::Side => self.tr("Side"),
            ChannelRoute::AllChannels => self.tr("All channels"),
        }
    }

    /// A lane's problem on the status line, named by its letter. A message that already names
    /// the lane is left as it is.
    fn lane_problem(self, letter: &str, text: &str) -> String {
        if text.starts_with(&self.tr_with("Source {source} cannot start", &[("source", &letter)])) {
            return text.to_owned();
        }
        self.tr_with(
            "Source {source}: {text}",
            &[("source", &letter), ("text", &text)],
        )
    }

    /// After the first lane's problem on the status line: how many other lanes have one.
    fn more_lane_problems(self, count: usize) -> String {
        match count {
            1 => self.tr("1 more source has a problem").to_owned(),
            _ => self.tr_with("{count} more sources have a problem", &[("count", &count)]),
        }
    }

    /// At the foot of the Sources page. With more than one lane (`dual`) it also says that
    /// removing a lane moves the later ones up.
    fn sources_restart_history(self, dual: bool) -> &'static str {
        if dual {
            self.tr(
                "Adding, removing or changing a source starts a new history. Removing a source \
                 moves the ones after it up a letter.",
            )
        } else {
            self.tr("Adding, removing or changing a source starts a new history.")
        }
    }

    /// The "+N" button beside the meters that fit, `hidden` meters not shown.
    fn more_meters(self, hidden: usize) -> String {
        match hidden {
            1 => self
                .tr("1 more meter. Click to see every source's meter.")
                .to_owned(),
            _ => self.tr_with(
                "{count} more meters. Click to see every source's meter.",
                &[("count", &hidden)],
            ),
        }
    }

    /// Several files saved into `folder`: `wav` WAV files and `positions` positions files.
    fn files_in(self, wav: usize, positions: usize, folder: &str) -> String {
        let files = match wav {
            1 => self.tr("1 WAV file").to_owned(),
            _ => self.tr_with("{count} WAV files", &[("count", &wav)]),
        };
        match positions {
            0 => self.tr_with(
                "{files} in {folder}",
                &[("files", &files), ("folder", &folder)],
            ),
            1 => self.tr_with(
                "{files} and a positions file in {folder}",
                &[("files", &files), ("folder", &folder)],
            ),
            _ => self.tr_with(
                "{files} and {count} positions files in {folder}",
                &[
                    ("files", &files),
                    ("count", &positions),
                    ("folder", &folder),
                ],
            ),
        }
    }

    /// The status line once `files` are saved, by the Save command (`snapshot`) or a drag.
    fn saved(self, snapshot: bool, files: &str) -> String {
        if snapshot {
            self.tr_with("Saved snapshot {files}", &[("files", &files)])
        } else {
            self.tr_with("Saved {files}", &[("files", &files)])
        }
    }

    fn editing_separately(self, on: bool) -> &'static str {
        if on {
            self.tr("Editing rows separately")
        } else {
            self.tr("Editing all rows together")
        }
    }

    /// A shortcut's action on the Hotkeys page and in its notes.
    fn hotkey_action(self, action: Action) -> &'static str {
        match action {
            Action::SaveSnapshotGlobal => self.tr("Save snapshot from anywhere"),
            Action::ToggleCapture => self.tr("Pause or resume capture"),
            Action::Clear => self.tr("Clear capture"),
            Action::UndoClear => self.tr("Undo clear"),
            Action::SelectAll => self.tr("Select all"),
            Action::CancelSelection => self.tr("Cancel selection"),
            Action::SeparateLanes => self.tr("Edit separately"),
            Action::SaveSnapshot => self.tr("Save snapshot"),
            Action::WaveformOnly => self.tr("Show waveform only"),
            Action::KeepOnTop => self.tr("Keep on top"),
            Action::OpenOptions => self.tr("Open Options"),
            Action::Quit => self.tr("Quit"),
        }
    }

    /// Most keys are named as the keyboard has them printed.
    fn key_name(self, key: Key) -> String {
        match key {
            Key::KeyLeftOf1 => self.tr("the key left of 1").to_owned(),
            Key::ArrowUp => self.tr("Up Arrow").to_owned(),
            Key::ArrowDown => self.tr("Down Arrow").to_owned(),
            Key::ArrowLeft => self.tr("Left Arrow").to_owned(),
            Key::ArrowRight => self.tr("Right Arrow").to_owned(),
            key => key.to_string(),
        }
    }

    /// Why a shortcut was refused. The old one stays.
    fn hotkey_problem(self, error: BindingError) -> String {
        let text = match error {
            BindingError::Conflict(other) => {
                return self.tr_with(
                    "Already used by {action}.",
                    &[("action", &self.hotkey_action(other))],
                );
            }
            BindingError::UnsupportedGlobalKey(key) => {
                return self.tr_with(
                    "Windows cannot use {key} for a system-wide shortcut.",
                    &[("key", &self.key_name(key))],
                );
            }
            BindingError::Reserved(shortcut) => self.reserved_shortcut(shortcut),
            BindingError::GlobalNeedsModifier => {
                self.tr("A system-wide shortcut needs Ctrl or Alt.")
            }
            BindingError::GlobalRightCtrlTap => {
                self.tr("A tap of Right Ctrl works only in the Backtracking window.")
            }
            BindingError::TooManyBindings => self.tr("An action can have two shortcuts at most."),
            BindingError::KeyRequired => self.tr("Press a key together with the modifiers."),
        };
        text.to_owned()
    }

    /// Why a shortcut that Windows, the window or the page keeps cannot be used.
    fn reserved_shortcut(self, shortcut: ReservedShortcut) -> &'static str {
        use ReservedShortcut as R;
        match shortcut {
            R::AltF4 | R::CtrlAltDelete | R::WinL => {
                self.tr("Windows keeps this shortcut for itself.")
            }
            R::BareTab | R::BareEnter => {
                self.tr("Tab and Enter on their own move between buttons and press them.")
            }
            R::AltGr => self.tr("Ctrl + Alt with this key types a character on some keyboards."),
            R::ZoomIn | R::ZoomOut | R::ZoomReset => {
                self.tr("The window itself uses this shortcut to zoom.")
            }
            R::ShiftTab => {
                self.tr("The window itself uses Shift + Tab to move back between buttons.")
            }
            R::WindowWinModifier => {
                self.tr("The Windows key works only in the system-wide shortcut.")
            }
            R::RightCtrlTap => self.tr("A tap of Right Ctrl works only for Edit separately."),
            R::Clipboard => self.tr("The copy, cut and paste keys cannot be used."),
            R::DuplicateBinding => self.tr("This action already has this shortcut."),
        }
    }

    /// The mouse gestures of the Backtracking window and what each does. They cannot be changed.
    fn mouse_gestures(self) -> [(&'static str, &'static str); 8] {
        [
            (self.tr("Ctrl + drag"), self.tr("Free selection")),
            (
                self.tr("Shift + drag"),
                self.tr("Selection that snaps to flags, bar lines or seconds lines"),
            ),
            (
                self.tr("Alt + drag"),
                self.tr("Move the window; on a selection's flag, fade that end"),
            ),
            (
                self.tr("Mouse wheel"),
                self.tr(
                    "Zoom; over the side margins of a track whose rows do not fit, scroll its \
                     rows",
                ),
            ),
            (
                self.tr("Shift + wheel"),
                self.tr("Pan while zoomed in, as scrolling sideways does"),
            ),
            (self.tr("Middle-drag"), self.tr("Pan while zoomed in")),
            (self.tr("Right-click"), self.tr("Open the menu")),
            (
                self.tr("Left / Right Arrow"),
                self.tr(
                    "Move the selection's start flag; with Shift, its end flag; with Ctrl, in \
                     small steps",
                ),
            ),
        ]
    }

    fn waveform_coloring(self, coloring: WaveformColoring) -> &'static str {
        match coloring {
            WaveformColoring::Single => self.tr("Single color"),
            WaveformColoring::Frequency => self.tr("By frequency"),
        }
    }

    /// The add-on's own status line, after the word for its level.
    fn addon_message(self, level: MessageLevel, text: &str) -> String {
        match level {
            MessageLevel::Info => self.tr_with("Message: {text}", &[("text", &text)]),
            MessageLevel::Warning => self.tr_with("Warning: {text}", &[("text", &text)]),
            MessageLevel::Error => self.tr_with("Error: {text}", &[("text", &text)]),
        }
    }

    fn could_not_switch(self, on: bool, reason: &str) -> String {
        if on {
            self.tr_with("Could not turn it on: {reason}", &[("reason", &reason)])
        } else {
            self.tr_with("Could not turn it off: {reason}", &[("reason", &reason)])
        }
    }

    fn size_in_files(self, bytes: u64, files: usize) -> String {
        let size = byte_size(bytes);
        match files {
            1 => self.tr_with("{size} in 1 file", &[("size", &size)]),
            _ => self.tr_with(
                "{size} in {count} files",
                &[("size", &size), ("count", &files)],
            ),
        }
    }

    /// One line per declared capability, in the order of the contract's table.
    fn capability(self, capability: Capability, open_files: Option<&OpenFiles>) -> String {
        let text = match capability {
            Capability::Source => self.tr("Provide audio sources in the source list"),
            Capability::OpenFiles => {
                let (description, extensions) = open_files.map_or_else(Default::default, |files| {
                    let extensions: Vec<_> = files
                        .extensions
                        .iter()
                        .map(|extension| format!(".{extension}"))
                        .collect();
                    (files.description.clone(), extensions.join(self.tr(", ")))
                });
                return self.tr_with(
                    "Open files of these types: {description} ({extensions})",
                    &[("description", &description), ("extensions", &extensions)],
                );
            }
            Capability::Settings => self.tr("Have settings, which Backtracking shows and keeps"),
            Capability::Actions => self.tr("Add buttons to its entry on the Add-ons page"),
            Capability::Clips => self.tr("Be told about every clip you export, with its file path"),
            Capability::Appearance => self.tr(
                "Offer colors and line styles for the window, which you can turn on in Options",
            ),
            Capability::Control => self.tr(
                "Control Backtracking: start and pause recording, select, save files and change \
                 sources, once you allow it on the Add-ons page",
            ),
        };
        text.to_owned()
    }

    /// Ends a status line about something an add-on did through `control`. With nothing
    /// before it (after "Paused", say) it names the add-on alone.
    fn by_addon(self, what: &str, addon: &str) -> String {
        if what.is_empty() {
            self.tr_with("by {addon}", &[("addon", &addon)])
        } else {
            self.tr_with("{what} · by {addon}", &[("what", &what), ("addon", &addon)])
        }
    }

    /// What an add-on did through `control`, for the status line.
    fn control_note(self, note: ControlNote) -> &'static str {
        match note {
            ControlNote::Started => self.tr("Capture started"),
            // The status line already starts with "Paused".
            ControlNote::Paused => "",
            ControlNote::Cleared => self.tr("Cleared"),
            ControlNote::SourcesChanged => self.tr("Sources changed, recording started over"),
        }
    }

    fn other_drops_ignored(self, count: usize) -> String {
        match count {
            1 => self
                .tr("Only the first add-on is shown; the other add-on file was not opened.")
                .to_owned(),
            _ => self.tr_with(
                "Only the first add-on is shown; the other {count} add-on files were not opened.",
                &[("count", &count)],
            ),
        }
    }

    // Add-on sources in the Sources section: formats, files, transport and problems.

    fn channel_count(self, count: usize) -> String {
        match count {
            1 => self.tr("1 channel").to_owned(),
            _ => self.tr_with("{count} channels", &[("count", &count)]),
        }
    }

    fn transport_tip(self, playing: bool, source: &str) -> String {
        if playing {
            self.tr_with("Pause {source}", &[("source", &source)])
        } else {
            self.tr_with("Play {source}", &[("source", &source)])
        }
    }
}

impl Words for Language {
    fn tr(self, english: &'static str) -> &'static str {
        Language::tr(self, english)
    }

    fn tr_with(self, english: &'static str, values: &[(&str, &dyn Display)]) -> String {
        Language::tr_with(self, english, values)
    }

    fn reason(self, error: &backtracking_addon::Error) -> String {
        crate::messages::reason(self, error)
    }
}

/// A size as Windows Explorer shows it, in units of 1024.
pub(crate) fn byte_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if value < 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::Language::{English, TraditionalChinese};
    use super::Words;
    use crate::hotkeys::{Action, BindingError, ReservedShortcut as R};
    use backtracking_addon::protocol::MessageLevel;

    #[test]
    fn a_lane_problem_names_its_lane_once() {
        assert_eq!(
            English.lane_problem("C", "The device was unplugged."),
            "Source C: The device was unplugged."
        );
        assert_eq!(
            TraditionalChinese.lane_problem("C", "裝置已拔除。"),
            "來源 C：裝置已拔除。"
        );
        // The capture code's refusal already names the lane.
        let refused = crate::controller::lane_fits(6, 64, 1).unwrap_err();
        assert_eq!(English.lane_problem("G", &refused), refused);
        let refused = "來源 G 無法開始：來源 A 到 G 共有 65 個聲道，上限為 64 個。";
        assert_eq!(TraditionalChinese.lane_problem("G", refused), refused);
    }

    #[test]
    fn saved_files_are_counted_in_both_languages() {
        assert_eq!(English.files_in(12, 0, "D:\\x"), "12 WAV files in D:\\x");
        assert_eq!(
            English.files_in(1, 1, "D:\\x"),
            "1 WAV file and a positions file in D:\\x"
        );
        assert_eq!(
            English.files_in(3, 2, "D:\\x"),
            "3 WAV files and 2 positions files in D:\\x"
        );
        assert_eq!(
            TraditionalChinese.files_in(3, 1, "D:\\x"),
            "3 個 WAV 檔與 1 個位置檔，位於 D:\\x"
        );
    }

    #[test]
    fn counts_of_one_read_as_one() {
        assert_eq!(English.more_lane_problems(1), "1 more source has a problem");
        assert_eq!(
            English.more_lane_problems(3),
            "3 more sources have a problem"
        );
        assert!(English.more_meters(1).starts_with("1 more meter."));
        assert!(English.more_meters(5).starts_with("5 more meters."));
        assert_eq!(English.channel_count(1), "1 channel");
        assert_eq!(English.channel_count(12), "12 channels");
        assert!(
            English
                .other_drops_ignored(1)
                .contains("the other add-on file was not")
        );
        assert!(
            English
                .other_drops_ignored(2)
                .contains("the other 2 add-on files were not")
        );
        assert_eq!(English.size_in_files(2048, 1), "2.0 KB in 1 file");
        assert_eq!(English.size_in_files(2048, 3), "2.0 KB in 3 files");
    }

    #[test]
    fn sizes_read_as_explorer_shows_them() {
        assert_eq!(super::byte_size(0), "0 B");
        assert_eq!(super::byte_size(1023), "1023 B");
        assert_eq!(super::byte_size(1024), "1.0 KB");
        assert_eq!(super::byte_size(232_125), "227 KB");
        assert_eq!(super::byte_size(5 * 1024 * 1024 + 300 * 1024), "5.3 MB");
        assert_eq!(super::byte_size(512 * 1024 * 1024), "512 MB");
    }

    #[test]
    fn an_addon_message_leads_with_its_level() {
        assert_eq!(
            English.addon_message(MessageLevel::Error, "No objects."),
            "Error: No objects."
        );
        assert_eq!(
            TraditionalChinese.addon_message(MessageLevel::Info, "好"),
            "訊息：好"
        );
    }

    #[test]
    fn a_refused_shortcut_says_whose_it_is() {
        for language in [English, TraditionalChinese] {
            let problem = |shortcut| language.hotkey_problem(BindingError::Reserved(shortcut));
            // Only the keys Windows itself keeps say so; every other reason says its own.
            let windows = problem(R::AltF4);
            for shortcut in [R::CtrlAltDelete, R::WinL] {
                assert_eq!(problem(shortcut), windows);
            }
            let own = [
                R::BareTab,
                R::AltGr,
                R::ZoomIn,
                R::ShiftTab,
                R::WindowWinModifier,
                R::RightCtrlTap,
                R::Clipboard,
                R::DuplicateBinding,
            ]
            .map(problem);
            for (index, text) in own.iter().enumerate() {
                assert_ne!(*text, windows, "{index}");
                assert!(!own[..index].contains(text), "{text}");
            }
            for zoom in [R::ZoomOut, R::ZoomReset] {
                assert_eq!(problem(zoom), own[2]);
            }
            // Every action has its own name, so a conflict names one action only.
            let names = Action::ALL.map(|action| language.hotkey_action(action));
            for (index, name) in names.iter().enumerate() {
                assert!(!names[..index].contains(name), "{name}");
            }
        }
        // A bare cancel key conflicts with any chord on its key, and says whose it is.
        assert_eq!(
            English.hotkey_problem(BindingError::Conflict(Action::CancelSelection)),
            "Already used by Cancel selection."
        );
        assert_eq!(
            TraditionalChinese.hotkey_problem(BindingError::Conflict(Action::SaveSnapshot)),
            "已用於「儲存快照」。"
        );
    }
}
