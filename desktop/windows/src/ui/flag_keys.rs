//! Selecting without a mouse: everything at first, and then its two flags with the arrow keys.

use std::ops::Range;
use std::time::Instant;

use backtracking_core::Fades;
use eframe::egui;

use super::{Recorder, hotkeys_page};
use crate::hotkeys::{Hotkeys, Scope};

/// How far an arrow key moves a flag, in thousandths of what is on show.
const STEP: i64 = 10;
/// The same with Ctrl held.
const FINE_STEP: i64 = 1;

/// One press of the left or right arrow key while there is a selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FlagStep {
    /// Shift moves the end flag, and without it the start flag moves.
    end: bool,
    /// Thousandths of what is on show. To earlier audio is negative.
    thousandths: i64,
}

/// The steps among `events`. A held key repeats. A chord that the Hotkeys page gives to an
/// action is that action's.
pub(super) fn flag_steps(events: &[egui::Event], hotkeys: &Hotkeys) -> Vec<FlagStep> {
    events
        .iter()
        .filter_map(|event| {
            let egui::Event::Key {
                key,
                physical_key,
                pressed: true,
                modifiers,
                ..
            } = *event
            else {
                return None;
            };
            let direction = match key {
                egui::Key::ArrowLeft => -1,
                egui::Key::ArrowRight => 1,
                _ => return None,
            };
            let held = hotkeys_page::shortcut_modifiers(modifiers);
            let taken = hotkeys_page::shortcut_key(key, physical_key)
                .is_some_and(|key| hotkeys.find(Scope::Window, held, key).is_some());
            (!modifiers.alt && !taken).then_some(FlagStep {
                end: modifiers.shift,
                thousandths: direction * if held.ctrl { FINE_STEP } else { STEP },
            })
        })
        .collect()
}

impl FlagStep {
    /// `selection` with its flag moved, inside the `held` frames while `shown` of them are on
    /// show. A flag stops one frame before the other one.
    fn apply(self, selection: &Range<u64>, shown: u64, held: &Range<u64>) -> Range<u64> {
        let frames = (shown * self.thousandths.unsigned_abs() / 1000).max(1);
        let moved = |flag: u64| {
            if self.thousandths < 0 {
                flag.saturating_sub(frames)
            } else {
                flag.saturating_add(frames)
            }
        };
        if self.end {
            let first = (selection.start + 1).min(held.end);
            selection.start..moved(selection.end).clamp(first, held.end.max(first))
        } else {
            let last = selection.end.saturating_sub(1).max(held.start);
            moved(selection.start).clamp(held.start, last)..selection.end
        }
    }
}

impl Recorder {
    /// Selects all the audio held, as a drag across the whole of every row would.
    pub(super) fn select_all(&mut self) {
        let held = self.history_frames.clone();
        if held.is_empty() {
            return;
        }
        let rows = self
            .lanes
            .iter()
            .flat_map(|plan| (0..plan.rows()).map(|row| plan.row(row)))
            .collect();
        self.stop_preview();
        self.choose_rows(rows);
        self.fades = Fades::NONE;
        self.select_held(held);
    }

    /// Moves the flags of the selection as a drag of them would, and brings the last one moved
    /// into view.
    pub(super) fn step_flags(&mut self, steps: &[FlagStep]) {
        self.last_interaction = Instant::now();
        let (Some(selection), Some(last)) = (self.selection.clone(), steps.last()) else {
            return;
        };
        let view = self.requested_frames().clone();
        let shown = view.end - view.start;
        let range = steps.iter().fold(selection.clone(), |range, step| {
            step.apply(&range, shown, &self.history_frames)
        });
        if range == selection {
            return;
        }
        // The one that was playing was another selection.
        self.stop_preview();
        self.fades = self.fades.fitted(range.end - range.start);
        let flag = if last.end { range.end } else { range.start };
        self.select_frames(range);
        if flag < view.start || flag > view.end {
            self.set_visible_frames(flag.saturating_sub(shown / 2), shown);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkeys::{Action, Binding, Key, Modifiers};

    fn arrow(key: egui::Key, modifiers: egui::Modifiers, repeat: bool) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat,
            modifiers,
        }
    }

    #[test]
    fn the_arrow_keys_move_the_start_flag_and_with_shift_the_end_flag() {
        use egui::Key::{ArrowLeft, ArrowRight, ArrowUp};
        let (none, shift, ctrl, alt) = (
            egui::Modifiers::NONE,
            egui::Modifiers::SHIFT,
            egui::Modifiers::CTRL,
            egui::Modifiers::ALT,
        );
        let step = |end, thousandths| Some(FlagStep { end, thousandths });
        for (key, modifiers, expected) in [
            (ArrowLeft, none, step(false, -10)),
            (ArrowRight, none, step(false, 10)),
            (ArrowRight, shift, step(true, 10)),
            (ArrowLeft, ctrl, step(false, -1)),
            (ArrowLeft, ctrl | shift, step(true, -1)),
            (ArrowLeft, alt, None),
            (ArrowUp, none, None),
        ] {
            for repeat in [false, true] {
                let events = [arrow(key, modifiers, repeat)];
                assert_eq!(
                    flag_steps(&events, &Hotkeys::defaults()).first().copied(),
                    expected,
                    "{key:?} {modifiers:?}"
                );
            }
        }
        // A key that the user gave to an action does only that.
        let mut hotkeys = Hotkeys::defaults();
        let left = Binding::from_key(Modifiers::NONE, Some(Key::ArrowLeft)).unwrap();
        hotkeys.set(Action::KeepOnTop, &[left]).unwrap();
        let events = [
            arrow(ArrowLeft, none, false),
            arrow(ArrowLeft, shift, false),
        ];
        assert_eq!(flag_steps(&events, &hotkeys), [step(true, -10).unwrap()]);
    }

    #[test]
    fn a_flag_stays_in_the_audio_and_on_its_side_of_the_other() {
        let held = 1_000..11_000;
        let step = |end, thousandths| FlagStep { end, thousandths };
        for (step, selection, expected) in [
            (step(false, 10), 2_000..3_000, 2_100..3_000),
            (step(true, -10), 2_000..3_000, 2_000..2_900),
            (step(true, 1), 2_000..3_000, 2_000..3_010),
            (step(false, -10), 1_050..3_000, 1_000..3_000),
            (step(true, 10), 2_000..10_950, 2_000..11_000),
            (step(false, 10), 2_950..3_000, 2_999..3_000),
            (step(true, -10), 2_950..3_000, 2_950..2_951),
        ] {
            assert_eq!(step.apply(&selection, 10_000, &held), expected, "{step:?}");
        }
        // However far the view is zoomed in, a flag moves.
        assert_eq!(step(false, 1).apply(&(20..40), 60, &(0..100)), 21..40);
    }
}
