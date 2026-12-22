//! The recorder window's right-click menu and the commands it shares with the keyboard, and the
//! native popup that this menu and the one of the notification area icon are shown with.
//!
//! The menu is a native popup rather than an egui one: egui draws inside its own window, and the
//! recorder, above all in waveform-only mode, is far shorter than the menu.

use std::ptr::null;

use backtracking_ui::text::Language;
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, HMENU, MF_CHECKED, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, PostMessageW, SetForegroundWindow, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenu, WM_NULL,
};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::hotkeys::Action;

/// An everyday action that the menu, the keyboard and the toolbar all run the same way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowCommand {
    ToggleCapture,
    Clear,
    UndoClear,
    SelectAll,
    SaveSnapshot,
    SeparateLanes,
    WaveformOnly,
    KeepOnTop,
    Options,
    Quit,
}

impl WindowCommand {
    /// The shortcut action that runs this command while the recorder window has keyboard focus.
    pub(crate) fn action(self) -> Action {
        match self {
            Self::ToggleCapture => Action::ToggleCapture,
            Self::Clear => Action::Clear,
            Self::UndoClear => Action::UndoClear,
            Self::SelectAll => Action::SelectAll,
            Self::SaveSnapshot => Action::SaveSnapshot,
            Self::SeparateLanes => Action::SeparateLanes,
            Self::WaveformOnly => Action::WaveformOnly,
            Self::KeepOnTop => Action::KeepOnTop,
            Self::Options => Action::OpenOptions,
            Self::Quit => Action::Quit,
        }
    }

    /// The command a shortcut of the recorder window runs. Cancelling a selection is no command:
    /// it works only while there is one. The system-wide save is not the window's.
    pub(crate) fn for_action(action: Action) -> Option<Self> {
        Some(match action {
            Action::ToggleCapture => Self::ToggleCapture,
            Action::Clear => Self::Clear,
            Action::UndoClear => Self::UndoClear,
            Action::SelectAll => Self::SelectAll,
            Action::SaveSnapshot => Self::SaveSnapshot,
            Action::SeparateLanes => Self::SeparateLanes,
            Action::WaveformOnly => Self::WaveformOnly,
            Action::KeepOnTop => Self::KeepOnTop,
            Action::OpenOptions => Self::Options,
            Action::Quit => Self::Quit,
            Action::SaveSnapshotGlobal | Action::CancelSelection => return None,
        })
    }
}

/// What the transport item will do, which is the opposite of what capture is doing now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Transport {
    Pause,
    Resume,
    Retry,
}

impl Transport {
    pub(crate) fn label(self, language: Language) -> &'static str {
        match self {
            Self::Pause => language.tr("Pause capture"),
            Self::Resume => language.tr("Resume capture"),
            Self::Retry => language.tr("Retry capture"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct State {
    pub(crate) transport: Transport,
    /// False while a waveform gesture owns the capture, as for the toolbar buttons.
    pub(crate) capture_controls: bool,
    /// Cleared audio can still come back.
    pub(crate) can_undo_clear: bool,
    pub(crate) waveform_only: bool,
    pub(crate) keep_on_top: bool,
    /// The window shows more than one row, so rows can be edited on their own.
    pub(crate) several_rows: bool,
    pub(crate) separate_rows: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    Separator,
    Item {
        command: WindowCommand,
        label: &'static str,
        /// The key that runs the command, as the Hotkeys page names it; none when unbound.
        shortcut: Option<String>,
        checked: bool,
        enabled: bool,
    },
}

impl Entry {
    fn line(&self) -> Line {
        let Self::Item {
            label,
            shortcut,
            checked,
            enabled,
            ..
        } = self
        else {
            return Line::Separator;
        };
        Line::Item {
            text: match shortcut {
                Some(shortcut) => format!("{label}\t{shortcut}"),
                None => (*label).to_owned(),
            },
            checked: *checked,
            enabled: *enabled,
        }
    }
}

/// `shortcut` names the current key of a command, if it has one.
pub(crate) fn entries(
    state: State,
    language: Language,
    shortcut: impl Fn(WindowCommand) -> Option<String>,
) -> Vec<Entry> {
    let item = |command, label, checked, enabled| Entry::Item {
        command,
        label,
        shortcut: shortcut(command),
        checked,
        enabled,
    };
    let capture = state.capture_controls;
    let mut entries = vec![
        item(
            WindowCommand::ToggleCapture,
            state.transport.label(language),
            false,
            capture,
        ),
        item(
            WindowCommand::Clear,
            language.tr("Clear capture"),
            false,
            capture,
        ),
        item(
            WindowCommand::SaveSnapshot,
            language.tr("Save snapshot"),
            false,
            capture,
        ),
        Entry::Separator,
        item(
            WindowCommand::SeparateLanes,
            language.tr("Edit separately"),
            state.several_rows && state.separate_rows,
            state.several_rows,
        ),
        item(
            WindowCommand::WaveformOnly,
            language.tr("Show waveform only"),
            state.waveform_only,
            true,
        ),
        item(
            WindowCommand::KeepOnTop,
            language.tr("Keep on top"),
            state.keep_on_top,
            true,
        ),
        Entry::Separator,
        item(WindowCommand::Options, language.tr("Options…"), false, true),
        item(WindowCommand::Quit, language.tr("Quit"), false, true),
    ];
    if state.can_undo_clear {
        let undo = item(
            WindowCommand::UndoClear,
            language.tr("Undo clear"),
            false,
            capture,
        );
        // Right after the command it undoes.
        entries.insert(2, undo);
    }
    entries
}

/// A line of a native menu. A tab in the text right-aligns what follows it, as Windows menus
/// have their shortcuts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Line {
    Separator,
    Item {
        text: String,
        checked: bool,
        enabled: bool,
    },
}

struct Menu(HMENU);

impl Menu {
    fn new(lines: &[Line]) -> Option<Self> {
        let menu = unsafe { CreatePopupMenu() };
        if menu.is_null() {
            return None;
        }
        let menu = Self(menu);
        for (index, line) in lines.iter().enumerate() {
            let appended = match line {
                Line::Separator => unsafe { AppendMenuW(menu.0, MF_SEPARATOR, 0, null()) },
                Line::Item {
                    text,
                    checked,
                    enabled,
                } => {
                    let text: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
                    let mut flags = MF_STRING;
                    if *checked {
                        flags |= MF_CHECKED;
                    }
                    if !*enabled {
                        flags |= MF_GRAYED;
                    }
                    // Identifier zero means "dismissed", so lines are numbered from one.
                    unsafe { AppendMenuW(menu.0, flags, index + 1, text.as_ptr()) }
                }
            };
            if appended == 0 {
                return None;
            }
        }
        Some(menu)
    }
}

impl Drop for Menu {
    fn drop(&mut self) {
        let _ = unsafe { DestroyMenu(self.0) };
    }
}

/// Shows a native menu at `position` and waits for the user to choose from it or dismiss it.
/// Returns the index of the chosen line. Capture carries on in its own threads meanwhile. Only
/// the painting of this program's windows waits.
pub(crate) fn popup(hwnd: HWND, position: POINT, lines: &[Line]) -> Option<usize> {
    let menu = Menu::new(lines)?;
    let chosen = unsafe {
        // A popup menu only closes on an outside click when its owner is the foreground window.
        let _ = SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(
            menu.0,
            TPM_NONOTIFY | TPM_RETURNCMD | TPM_RIGHTBUTTON,
            position.x,
            position.y,
            0,
            hwnd,
            null(),
        );
        let _ = PostMessageW(hwnd, WM_NULL, 0, 0);
        chosen
    };
    let index = usize::try_from(chosen).ok()?.checked_sub(1)?;
    matches!(lines.get(index)?, Line::Item { enabled: true, .. }).then_some(index)
}

/// Shows the menu at the pointer and returns the command that the user chose.
pub(crate) fn show(window: &Window, entries: &[Entry]) -> Option<WindowCommand> {
    let handle = window.window_handle().ok()?;
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return None;
    };
    let mut position = POINT::default();
    if unsafe { GetCursorPos(&mut position) } == 0 {
        return None;
    }
    let lines: Vec<_> = entries.iter().map(Entry::line).collect();
    match entries.get(popup(handle.hwnd.get() as HWND, position, &lines)?)? {
        Entry::Item { command, .. } => Some(*command),
        Entry::Separator => None,
    }
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetMenuItemCount, GetMenuItemID, GetMenuState, GetMenuStringW, MF_BYPOSITION,
    };

    use super::{Entry, Language, Line, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, Menu};
    use super::{State, Transport, WindowCommand};
    use crate::hotkeys::{Action, Hotkeys};

    fn state() -> State {
        State {
            transport: Transport::Pause,
            capture_controls: true,
            can_undo_clear: false,
            waveform_only: false,
            keep_on_top: false,
            several_rows: true,
            separate_rows: false,
        }
    }

    /// Names each command's first binding. The recorder window names them through the Hotkeys
    /// page (`ui::menu_entries`), which its own tests check.
    fn shortcuts(hotkeys: &Hotkeys) -> impl Fn(WindowCommand) -> Option<String> + '_ {
        |command| {
            hotkeys
                .bindings(command.action())
                .first()
                .map(ToString::to_string)
        }
    }

    fn entries(state: State) -> Vec<Entry> {
        super::entries(state, Language::English, shortcuts(&Hotkeys::defaults()))
    }

    fn texts(entries: &[Entry]) -> Vec<String> {
        entries
            .iter()
            .map(|entry| match entry.line() {
                Line::Separator => "-".into(),
                Line::Item { text, .. } => text,
            })
            .collect()
    }

    fn item(entries: &[Entry], wanted: WindowCommand) -> (&'static str, bool, bool) {
        entries
            .iter()
            .find_map(|entry| match entry {
                Entry::Item {
                    command,
                    label,
                    checked,
                    enabled,
                    ..
                } if *command == wanted => Some((*label, *checked, *enabled)),
                _ => None,
            })
            .expect("the menu offers this command")
    }

    #[test]
    fn menu_lists_everyday_commands_in_order_with_their_shortcuts() {
        assert_eq!(
            texts(&entries(state())),
            [
                "Pause capture\tSpace",
                "Clear capture\tDelete",
                "Save snapshot",
                "-",
                "Edit separately\tRight Ctrl",
                "Show waveform only",
                "Keep on top",
                "-",
                "Options…",
                "Quit",
            ]
        );
    }

    #[test]
    fn undo_clear_stands_after_clear_while_there_is_something_to_bring_back() {
        let entries = entries(State {
            can_undo_clear: true,
            ..state()
        });
        assert_eq!(
            texts(&entries)[..4],
            [
                "Pause capture\tSpace",
                "Clear capture\tDelete",
                "Undo clear\tCtrl + Z",
                "Save snapshot",
            ]
        );
    }

    #[test]
    fn windows_gets_every_line_with_its_text_number_and_state() {
        let lines = [("暫停擷取", false, true), ("Keep on top\tF6", true, true)];
        let mut lines = lines
            .map(|(text, checked, enabled)| Line::Item {
                text: text.into(),
                checked,
                enabled,
            })
            .to_vec();
        lines.insert(1, Line::Separator);
        lines.push(Line::Item {
            text: "Save snapshot".into(),
            checked: false,
            enabled: false,
        });
        let menu = Menu::new(&lines).unwrap();
        assert_eq!(unsafe { GetMenuItemCount(menu.0) }, 4);
        for (index, line) in lines.iter().enumerate() {
            let position = index as i32;
            let flags = unsafe { GetMenuState(menu.0, index as u32, MF_BYPOSITION) };
            let Line::Item {
                text,
                checked,
                enabled,
            } = line
            else {
                assert_ne!(flags & MF_SEPARATOR, 0);
                continue;
            };
            let mut read = [0; 64];
            let length = unsafe {
                GetMenuStringW(menu.0, index as u32, read.as_mut_ptr(), 64, MF_BYPOSITION)
            };
            assert_eq!(String::from_utf16_lossy(&read[..length as usize]), *text);
            assert_eq!(
                (flags & MF_CHECKED != 0, flags & MF_GRAYED == 0),
                (*checked, *enabled)
            );
            assert_eq!(unsafe { GetMenuItemID(menu.0, position) }, index as u32 + 1);
        }
    }

    #[test]
    fn every_command_has_its_action_and_back() {
        for command in [
            WindowCommand::ToggleCapture,
            WindowCommand::Clear,
            WindowCommand::UndoClear,
            WindowCommand::SelectAll,
            WindowCommand::SaveSnapshot,
            WindowCommand::SeparateLanes,
            WindowCommand::WaveformOnly,
            WindowCommand::KeepOnTop,
            WindowCommand::Options,
            WindowCommand::Quit,
        ] {
            assert_eq!(WindowCommand::for_action(command.action()), Some(command));
        }
        assert_eq!(WindowCommand::for_action(Action::CancelSelection), None);
        assert_eq!(WindowCommand::for_action(Action::SaveSnapshotGlobal), None);
    }

    #[test]
    fn transport_item_names_what_it_will_do_and_toggles_show_their_state() {
        for (transport, label) in [
            (Transport::Pause, "Pause capture"),
            (Transport::Resume, "Resume capture"),
            (Transport::Retry, "Retry capture"),
        ] {
            let entries = entries(State {
                transport,
                ..state()
            });
            assert_eq!(
                item(&entries, WindowCommand::ToggleCapture),
                (label, false, true)
            );
        }

        let off = entries(state());
        assert_eq!(
            item(&off, WindowCommand::WaveformOnly),
            ("Show waveform only", false, true)
        );
        assert_eq!(
            item(&off, WindowCommand::KeepOnTop),
            ("Keep on top", false, true)
        );
        let on = entries(State {
            waveform_only: true,
            keep_on_top: true,
            ..state()
        });
        assert!(item(&on, WindowCommand::WaveformOnly).1);
        assert!(item(&on, WindowCommand::KeepOnTop).1);
    }

    #[test]
    fn capture_commands_are_unavailable_during_a_waveform_gesture() {
        let entries = entries(State {
            capture_controls: false,
            ..state()
        });
        for command in [
            WindowCommand::ToggleCapture,
            WindowCommand::Clear,
            WindowCommand::SaveSnapshot,
        ] {
            assert!(!item(&entries, command).2, "{command:?}");
        }
        for command in [
            WindowCommand::SeparateLanes,
            WindowCommand::WaveformOnly,
            WindowCommand::KeepOnTop,
            WindowCommand::Options,
            WindowCommand::Quit,
        ] {
            assert!(item(&entries, command).2, "{command:?}");
        }
    }

    #[test]
    fn edit_separately_needs_more_than_one_row_and_shows_when_it_is_on() {
        let label = "Edit separately";
        let on = entries(State {
            separate_rows: true,
            ..state()
        });
        assert_eq!(item(&on, WindowCommand::SeparateLanes), (label, true, true));
        let off = entries(state());
        assert_eq!(
            item(&off, WindowCommand::SeparateLanes),
            (label, false, true)
        );
        // One merged row has nothing to keep apart.
        let one = entries(State {
            several_rows: false,
            separate_rows: true,
            ..state()
        });
        assert_eq!(
            item(&one, WindowCommand::SeparateLanes),
            (label, false, false)
        );
        let chinese = super::entries(state(), Language::TraditionalChinese, |_| None);
        assert_eq!(item(&chinese, WindowCommand::SeparateLanes).0, "分開編輯");
    }
}
