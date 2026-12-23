//! Backtracking: who gets the keys of an embedded window, the window or its host.

use crate::EventStatus;
use keyboard_types::{Code, KeyState, KeyboardEvent};
#[cfg(target_os = "windows")]
use keyboard_types::{Key, NamedKey};
use std::cell::RefCell;
use std::collections::HashSet;

/// Says whether the window has a use for a key.
pub(crate) type KeyFilter = Box<dyn Fn(&KeyboardEvent) -> bool>;

#[derive(Default)]
pub(crate) struct KeyOwner {
    filter: RefCell<Option<KeyFilter>>,
    /// The keys pressed for the window and not released yet.
    own: RefCell<HashSet<Code>>,
}

impl KeyOwner {
    pub fn set_filter(&self, filter: KeyFilter) {
        *self.filter.borrow_mut() = Some(filter);
    }

    /// Whether the window edits text: its filter has a use for the keys of an input method.
    #[cfg(target_os = "windows")]
    pub fn edits_text(&self) -> bool {
        let key = Key::Named(NamedKey::Process);
        let event = KeyboardEvent { key, ..KeyboardEvent::default() };
        self.filter.borrow().as_ref().is_some_and(|uses| uses(&event))
    }

    /// Gives the window's handler a key event, or returns `false`: the event is the host's, and
    /// the handler hears nothing of it. Without a filter the handler hears of every key, and its
    /// answer decides.
    pub fn offer(
        &self, event: KeyboardEvent, handle: impl FnOnce(KeyboardEvent) -> EventStatus,
    ) -> bool {
        let (code, state, repeat) = (event.code, event.state, event.repeat);
        let used = self.filter.borrow().as_ref().map(|uses| uses(&event));
        let Some(used) = used else {
            let used = handle(event) != EventStatus::Ignored;
            return self.keeps(code, state, repeat, used);
        };

        let keeps = self.keeps(code, state, repeat, used);
        if keeps {
            handle(event);
        }
        keeps
    }

    /// The press decides for the key's repeats and its release as well. It can change what the
    /// window uses next: a Backspace held down would first cancel something in the window and
    /// then delete something in the host.
    fn keeps(&self, code: Code, state: KeyState, repeat: bool, used: bool) -> bool {
        let mut own = self.own.borrow_mut();
        match state {
            KeyState::Down if repeat => own.contains(&code),
            KeyState::Down if used => {
                own.insert(code);
                true
            }
            KeyState::Down => {
                own.remove(&code);
                false
            }
            KeyState::Up => own.remove(&code),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use KeyState::{Down, Up};

    fn event(code: Code, state: KeyState, repeat: bool) -> KeyboardEvent {
        KeyboardEvent { code, state, repeat, ..KeyboardEvent::default() }
    }

    #[test]
    fn a_key_stays_with_whoever_got_its_press() {
        let owner = KeyOwner::default();
        // The press canceled a selection, so the window has no use for the repeats.
        assert!(owner.keeps(Code::Backspace, Down, false, true));
        assert!(owner.keeps(Code::Backspace, Down, true, false));
        assert!(owner.keeps(Code::Backspace, Up, false, false));
        assert!(!owner.keeps(Code::Backspace, Down, false, false));
        assert!(!owner.keeps(Code::Backspace, Up, false, false));
        // The host got the press, and a text field took the focus meanwhile.
        assert!(!owner.keeps(Code::KeyA, Down, false, false));
        assert!(!owner.keeps(Code::KeyA, Down, true, true));
        assert!(!owner.keeps(Code::KeyA, Up, false, true));
        // Pressed before the window had the keyboard.
        assert!(!owner.keeps(Code::Space, Down, true, true));
        assert!(!owner.keeps(Code::Space, Up, false, true));
        // The release went to another window.
        assert!(owner.keeps(Code::Space, Down, false, true));
        assert!(!owner.keeps(Code::Space, Down, false, false));
        assert!(!owner.keeps(Code::Space, Up, false, false));
    }

    #[test]
    fn the_handler_hears_only_of_the_keys_the_filter_names() {
        let owner = KeyOwner::default();
        let heard = Cell::new(0);
        let handle = |_: KeyboardEvent| {
            heard.set(heard.get() + 1);
            EventStatus::Ignored
        };
        owner.set_filter(Box::new(|event| event.code == Code::Escape));
        assert!(owner.offer(event(Code::Escape, Down, false), handle));
        assert!(owner.offer(event(Code::Escape, Up, false), handle));
        assert_eq!(heard.get(), 2);
        assert!(!owner.offer(event(Code::KeyS, Down, false), handle));
        assert!(!owner.offer(event(Code::KeyS, Up, false), handle));
        assert_eq!(heard.get(), 2);
    }

    #[test]
    fn without_a_filter_the_handler_decides() {
        let owner = KeyOwner::default();
        assert!(owner.offer(event(Code::KeyS, Down, false), |_| EventStatus::Captured));
        assert!(owner.offer(event(Code::KeyS, Up, false), |_| EventStatus::Ignored));
        assert!(!owner.offer(event(Code::KeyS, Down, false), |_| EventStatus::Ignored));
    }
}
