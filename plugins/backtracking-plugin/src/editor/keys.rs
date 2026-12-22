//! Which keys the editor uses. The host gets the others, so that its transport and shortcut keys
//! still work after a click in the editor's window.

use std::sync::{Arc, Mutex, PoisonError};

use nice_plug_egui::baseview::keyboard_types::{Key, KeyboardEvent, Modifiers, NamedKey};

/// What the editor has a use for now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct KeyUse {
    /// A text field is being edited.
    pub(super) text: bool,
    /// The Tab key went to another control.
    pub(super) control: bool,
    /// The options are open: Escape closes them and Tab goes to their controls.
    pub(super) options: bool,
    /// Escape cancels a selection or a drag.
    pub(super) cancel: bool,
    /// Space plays the selection or stops it.
    pub(super) preview: bool,
}

impl KeyUse {
    pub(super) fn takes(self, event: &KeyboardEvent) -> bool {
        let modifiers = event.modifiers;
        let alt = modifiers.contains(Modifiers::ALT);
        let command = modifiers.intersects(Modifiers::CONTROL | Modifiers::META);
        let plain = !alt && !command;
        // Option types characters on a Mac and moves by words there.
        let edits = self.text && (!alt || cfg!(target_os = "macos"));
        let focused = self.text || self.control;
        match &event.key {
            Key::Character(typed) if typed == " " => {
                (edits && !command)
                    || (plain && self.control)
                    || (plain && self.preview && !modifiers.contains(Modifiers::SHIFT))
            }
            Key::Character(typed) => {
                let editing = ["a", "c", "v", "x", "y", "z"];
                edits && (!command || editing.contains(&typed.to_lowercase().as_str()))
            }
            Key::Named(key) => match key {
                // By themselves these do nothing in a host, except that Alt opens the menu of the
                // host's window when it is released, as after a drag with Alt in the editor.
                NamedKey::Shift
                | NamedKey::Control
                | NamedKey::Alt
                | NamedKey::AltGraph
                | NamedKey::Meta => true,
                // Backspace cancels a selection here, and both delete something in most hosts. One
                // press too many must not reach a clip there, or this plug-in.
                NamedKey::Backspace | NamedKey::Delete => edits || plain,
                NamedKey::Escape => focused || self.options || self.cancel,
                NamedKey::Tab => plain && (focused || self.options),
                NamedKey::Enter => plain && focused,
                NamedKey::ArrowDown
                | NamedKey::ArrowLeft
                | NamedKey::ArrowRight
                | NamedKey::ArrowUp
                | NamedKey::End
                | NamedKey::Home
                | NamedKey::PageDown
                | NamedKey::PageUp => edits || (plain && self.control),
                NamedKey::Insert => edits,
                // An input method has the key, or an accent waits for its letter.
                NamedKey::Process | NamedKey::Dead | NamedKey::Unidentified => self.text,
                _ => false,
            },
        }
    }
}

/// What the editor last had a use for, as its window sees it.
#[derive(Clone, Default)]
pub(super) struct SharedKeyUse(Arc<Mutex<KeyUse>>);

impl SharedKeyUse {
    pub(super) fn get(&self) -> KeyUse {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn set(&self, keys: KeyUse) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = keys;
    }
}

#[cfg(test)]
mod tests {
    use nice_plug_egui::baseview::keyboard_types::Code;

    use super::*;

    /// The keys of `names`, such as `ctrl+s`, that the editor takes.
    fn taken(keys: KeyUse, names: &str) -> String {
        let takes = |name: &&str| {
            let mut event = KeyboardEvent::default();
            for part in name.split('+') {
                match part {
                    "ctrl" => event.modifiers |= Modifiers::CONTROL,
                    "alt" => event.modifiers |= Modifiers::ALT,
                    "shift" => event.modifiers |= Modifiers::SHIFT,
                    "space" => event.key = Key::Character(" ".into()),
                    _ if part.len() == 1 => event.key = Key::Character(part.into()),
                    _ => event.key = Key::Named(part.parse().unwrap()),
                }
            }
            event.code = Code::Unidentified;
            keys.takes(&event)
        };
        names
            .split_whitespace()
            .filter(takes)
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn the_host_keeps_its_transport_and_shortcut_keys() {
        let names = "space shift+space ctrl+space Enter Escape Tab s ctrl+s ctrl+z ctrl+q alt+f F3 \
            ArrowLeft Home MediaPlayPause Backspace Delete ctrl+Backspace ctrl+Delete Alt Control";
        let taken = |keys| taken(keys, names);
        assert_eq!(taken(KeyUse::default()), "Backspace Delete Alt Control");
        let selection = KeyUse {
            cancel: true,
            preview: true,
            ..KeyUse::default()
        };
        assert_eq!(
            taken(selection),
            "space Escape Backspace Delete Alt Control"
        );
        let selecting = KeyUse {
            cancel: true,
            ..KeyUse::default()
        };
        assert_eq!(taken(selecting), "Escape Backspace Delete Alt Control");
        let options = KeyUse {
            options: true,
            ..KeyUse::default()
        };
        assert_eq!(taken(options), "Escape Tab Backspace Delete Alt Control");
        let control = KeyUse {
            control: true,
            ..options
        };
        assert_eq!(
            taken(control),
            "space shift+space Enter Escape Tab ArrowLeft Home Backspace Delete Alt Control",
        );
    }

    #[test]
    fn a_text_field_takes_what_it_edits_with() {
        let keys = KeyUse {
            text: true,
            options: true,
            ..KeyUse::default()
        };
        let names = "space shift+space s S ctrl+s ctrl+c ctrl+V ctrl+a ctrl+space Enter Escape Tab \
            ctrl+Tab F3 ArrowLeft ctrl+ArrowLeft ctrl+Backspace Insert Process Dead MediaPlayPause";
        assert_eq!(
            taken(keys, names),
            "space shift+space s S ctrl+c ctrl+V ctrl+a Enter Escape Tab ArrowLeft ctrl+ArrowLeft \
             ctrl+Backspace Insert Process Dead",
        );
        // Option types characters on a Mac; Alt opens menus on Windows.
        let typed = if cfg!(target_os = "macos") {
            "alt+s alt+ArrowLeft"
        } else {
            ""
        };
        assert_eq!(taken(keys, "alt+s alt+ArrowLeft alt+F4"), typed);
    }
}
