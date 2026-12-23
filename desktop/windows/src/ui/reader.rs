//! What a screen reader finds on the waveform, and what it says without being asked.
//!
//! The waveform is one widget. It paints its lanes, their switches and the selection itself and
//! compares the pointer with where it painted them, so egui has nothing to tell about them. The
//! rest of the window needs no more than names. None of this is done until a screen reader, or
//! another program that reads windows, asks for the contents of this one.

use std::time::{Duration, Instant};

use eframe::egui::accesskit::{Action, Live, Node, Role};
use eframe::egui::{self, Rect, ViewportId};

use super::text::{Language, Words};
use super::{Recorder, options_viewport};

/// How long a selection rests before it is read out: an arrow key held down moves it many times
/// a second.
const REST: Duration = Duration::from_millis(400);
/// How long what was said stays in the window, for the reader to fetch.
const KEPT: Duration = Duration::from_secs(5);

/// What can change without the user looking at it, as words. Empty while there is none.
#[derive(Clone, Debug, Default, PartialEq)]
struct Heard {
    paused: bool,
    /// Why nothing, or not everything, is recorded.
    problem: String,
    /// The held audio was cleared, and can be brought back.
    cleared: bool,
    /// What the last command came to.
    message: String,
    /// What a page of the Options window says of itself.
    notice: String,
    selection: String,
}

#[derive(Debug)]
struct Said {
    text: String,
    /// Words that come a second time are another announcement.
    number: u64,
    at: Instant,
    window: ViewportId,
}

/// Picks what is worth saying from what changed. Levels, the time left until capture resumes
/// and sound that comes and goes are not: they would never let the reader finish.
#[derive(Debug, Default)]
pub(super) struct Announcer {
    heard: Option<Heard>,
    /// The selection last read out, and since when there has been another.
    selection_said: String,
    selection_moved: Option<Instant>,
    said: Option<Said>,
    number: u64,
}

impl Announcer {
    /// What to say now. The first time nothing: what is there already is for the user to read.
    fn hear(&mut self, now: Instant, heard: Heard, dragging: bool) -> Option<String> {
        let language = Language::current();
        let Some(before) = self.heard.replace(heard.clone()) else {
            self.selection_said = heard.selection;
            return None;
        };
        let mut news: Vec<String> = Vec::new();
        if before.paused != heard.paused {
            let state = if heard.paused {
                language.tr("Capture paused")
            } else {
                language.tr("Capture resumed")
            };
            news.push(state.to_owned());
        }
        if heard.cleared && !before.cleared {
            news.push(language.tr("Capture cleared.").to_owned());
        }
        for (before, text) in [
            (before.problem, heard.problem),
            (before.message, heard.message),
            (before.notice, heard.notice),
        ] {
            if text != before && !text.is_empty() && !news.contains(&text) {
                news.push(text);
            }
        }
        if before.selection != heard.selection {
            self.selection_moved = Some(now);
        }
        if !dragging
            && self
                .selection_moved
                .is_some_and(|moved| now.saturating_duration_since(moved) >= REST)
        {
            self.selection_moved = None;
            if self.selection_said != heard.selection {
                news.push(if heard.selection.is_empty() {
                    language.tr("Nothing is selected").to_owned()
                } else {
                    heard.selection.clone()
                });
                self.selection_said = heard.selection;
            }
        }
        (!news.is_empty()).then(|| news.join("\n"))
    }

    fn say(&mut self, now: Instant, text: String, window: ViewportId) {
        self.number += 1;
        self.said = Some(Said {
            text,
            number: self.number,
            at: now,
            window,
        });
    }

    /// Puts what was said into the window being drawn, when it is meant for that one. A new node
    /// is what makes the reader speak.
    pub(super) fn show(&self, ctx: &egui::Context) {
        let window = ctx.viewport_id();
        let Some(said) = self.said.as_ref().filter(|said| said.window == window) else {
            return;
        };
        ctx.accesskit_node_builder(egui::Id::unique(("said", said.number)), |node| {
            node.set_role(Role::Label);
            node.set_value(said.text.as_str());
            node.set_live(Live::Polite);
        });
    }
}

/// `text` for one line, as a tooltip gives it in several.
fn one_line(text: &str) -> String {
    text.replace('\n', ". ")
}

fn set_bounds(node: &mut Node, rect: Rect) {
    node.set_bounds(egui::accesskit::Rect {
        x0: rect.min.x.into(),
        y0: rect.min.y.into(),
        x1: rect.max.x.into(),
        y1: rect.max.y.into(),
    });
}

/// A button for something that is painted at `rect` and pressed by looking at the pointer. True
/// when a screen reader presses it. It is not a stop for the Tab key.
fn painted_button(ui: &egui::Ui, id: egui::Id, rect: Rect, name: &str) -> bool {
    let response = ui.interact(rect, id, egui::Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(Role::Button, true, name));
    ui.ctx()
        .accesskit_node_builder(id, |node| node.add_action(Action::Click));
    ui.input(|input| input.has_accesskit_action_request(id, Action::Click))
}

impl Recorder {
    /// Describes the waveform `plot`, whose rows are drawn in `rect`, does what a screen reader
    /// asked of it, and finds out what there is to say. `blocked` while the window is dragged.
    pub(super) fn read_waveform(
        &mut self,
        ui: &mut egui::Ui,
        plot: &egui::Response,
        rect: Rect,
        blocked: bool,
    ) {
        let language = Language::current();
        plot.widget_info(|| {
            let length = backtracking_ui::history_label(self.controller.retention());
            let name = language.tr_with("Waveform of the latest {length}", &[("length", &length)]);
            egui::WidgetInfo::labeled(Role::Group, true, name)
        });
        if !ui.ctx().has_accesskit_node(plot.id) {
            // Whoever asked for it is gone. The next one starts anew.
            self.announcer = Announcer::default();
            return;
        }
        let selection = self.selection_words();
        let state = if !selection.is_empty() {
            selection.clone()
        } else if self.history_frames.is_empty() {
            one_line(&self.empty_text())
        } else {
            language.tr("Nothing is selected").to_owned()
        };
        ui.ctx().accesskit_node_builder(plot.id, |node| {
            // Clicks count where the pointer is, so one without a place does nothing.
            node.remove_action(Action::Click);
            node.set_description(state);
        });
        self.read_lanes(ui, plot.id, rect, blocked);
        self.announce(ui.ctx(), selection);
    }

    fn read_lanes(&mut self, ui: &mut egui::Ui, plot: egui::Id, rect: Rect, blocked: bool) {
        let inner = self.timeline_rect(rect);
        let boxes = self.lane_boxes(inner.height());
        let groups = self.group_chips(ui, rect, &boxes);
        let transports = self.transport_chips(ui, rect, &boxes);
        let mut show = None;
        let mut play = None;
        for (index, plan) in self.lanes.iter().enumerate() {
            let lane = plan.lane;
            let node = egui::UiBuilder::new()
                .scope_id(plot.with(("lane", lane)))
                .accessibility_parent(plot)
                .accessibility_role(Role::Group)
                .accessibility_label(one_line(&self.lane_tip(lane)));
            let child = ui.new_child(node);
            // One that is scrolled out of sight is still a source that records.
            if let Some(lane_box) = boxes.get(index).filter(|lane_box| lane_box.shown > 0) {
                let top = inner.top() + lane_box.top;
                let area = Rect::from_x_y_ranges(rect.x_range(), top..=top + lane_box.height);
                ui.ctx()
                    .accesskit_node_builder(child.unique_id(), |node| set_bounds(node, area));
            }
            for chip in groups.iter().filter(|chip| chip.lane == lane) {
                let id = plot.with(("group", lane, &chip.id));
                if painted_button(&child, id, chip.rect, &self.group_tip(chip)) && !chip.current {
                    show = Some((lane, chip.id.clone()));
                }
            }
            for chip in transports.iter().filter(|chip| chip.lane == lane) {
                let id = plot.with(("transport", lane));
                let name = Language::current().transport_tip(chip.chip.playing, &chip.chip.source);
                if painted_button(&child, id, chip.rect, &name) {
                    play = Some((chip.addon_id.clone(), chip.source_id.clone()));
                }
            }
        }
        if blocked || self.gesture.is_some() {
            return;
        }
        if let Some((lane, id)) = show
            && let Err(error) = self.show_group(lane, &id)
        {
            self.message = error;
        }
        if let Some((addon, source)) = play
            && let Some(handle) = self.controller.addons().cloned()
        {
            self.addon_sources.toggle_play(&handle, &addon, &source);
        }
    }

    /// The selection in words, or nothing while there is none.
    fn selection_words(&self) -> String {
        let Some(selection) = &self.selection else {
            return String::new();
        };
        let seconds = |frames: u64| format!("{:.2}", frames as f64 / f64::from(self.sample_rate));
        let before_end = |frame: u64| seconds(self.history_frames.end.saturating_sub(frame));
        let words = Language::current().tr_with(
            "{length} seconds selected, from {start} to {end} seconds before the end",
            &[
                ("length", &seconds(selection.end - selection.start)),
                ("start", &before_end(selection.start)),
                ("end", &before_end(selection.end)),
            ],
        );
        match self.selected_rows() {
            Some(rows) => format!("{words}, {}", self.rows_name(rows)),
            None => words,
        }
    }

    fn announce(&mut self, ctx: &egui::Context, selection: String) {
        let now = Instant::now();
        let heard = Heard {
            paused: self.controller.is_paused(),
            problem: self.capture_problem().unwrap_or_default(),
            cleared: self.controller.can_undo_clear(),
            message: self.message.clone(),
            notice: self.options_notice().unwrap_or_default(),
            selection,
        };
        let dragging = self.gesture.is_some();
        if let Some(text) = self.announcer.hear(now, heard, dragging) {
            // A reader only speaks for the window in front.
            let options = self.options_open
                && ctx.input_for(options_viewport(), |input| input.viewport().focused)
                    == Some(true);
            let window = if options {
                options_viewport()
            } else {
                ViewportId::ROOT
            };
            self.announcer.say(now, text, window);
            // The Options window is drawn after this one. The main window shows it next time.
            ctx.request_repaint();
        }
        if self.announcer.selection_moved.is_some() {
            ctx.request_repaint_after(REST);
        }
        let said = &mut self.announcer.said;
        if said
            .as_ref()
            .is_some_and(|said| now.saturating_duration_since(said.at) > KEPT)
        {
            *said = None;
        }
        self.announcer.show(ctx);
    }

    /// The line that a page of the Options window shows after a command given there.
    fn options_notice(&self) -> Option<String> {
        use super::OptionsSection::{Addons, Hotkeys, Updates};
        if !self.options_open {
            return None;
        }
        match self.options_section {
            Hotkeys => self.hotkeys_page.notice(Language::current()),
            Addons => self.addons_page.notice(Language::current()),
            Updates => self.updates.notice(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use eframe::egui::accesskit::{ActionRequest, NodeId, TreeId};

    use super::super::OptionsSection;
    use super::super::commands::tests::{hold, recorder, recorder_with, selected};
    use super::*;
    use crate::preferences::WaveformColoring;
    use crate::ui::commands::Action as Command;

    type Nodes = Vec<(NodeId, Node)>;

    /// Draws `contents` once in a window whose contents a screen reader has asked for.
    fn draw(
        context: &egui::Context,
        events: Vec<egui::Event>,
        contents: impl FnMut(&mut egui::Ui),
    ) -> Nodes {
        context.enable_accesskit();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(900.0, 3000.0));
        let input = egui::RawInput {
            screen_rect: Some(screen),
            events,
            ..Default::default()
        };
        let mut output = context.run_ui(input, contents);
        let update = output.platform_output.accesskit_update.take().unwrap();
        output.drop_without_applying_deltas();
        update.nodes
    }

    fn named<'a>(nodes: &'a Nodes, name: &str) -> &'a (NodeId, Node) {
        let mut found = nodes.iter().filter(|(_, node)| node.label() == Some(name));
        found.next().unwrap_or_else(|| {
            let names: Vec<_> = nodes.iter().filter_map(|(_, node)| node.label()).collect();
            panic!("no {name} in {names:?}")
        })
    }

    #[test]
    fn a_change_is_said_once_and_a_selection_when_it_rests() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut announcer = Announcer::default();
        let mut heard = Heard {
            message: "An old message".into(),
            ..Heard::default()
        };
        let mut hear = |ms: u64, heard: &Heard, dragging: bool| {
            announcer.hear(at(ms), heard.clone(), dragging)
        };
        // What was there before the reader came is not news.
        assert_eq!(hear(0, &heard, false), None);
        heard.paused = true;
        assert_eq!(hear(10, &heard, false).as_deref(), Some("Capture paused"));
        assert_eq!(hear(20, &heard, false), None);

        // Several at once are one announcement, and the same words are said once.
        heard.paused = false;
        heard.problem = "The microphone is gone".into();
        heard.message = "The microphone is gone".into();
        assert_eq!(
            hear(30, &heard, false).as_deref(),
            Some("Capture resumed\nThe microphone is gone")
        );
        // A problem or a message that goes away says nothing.
        heard.problem.clear();
        heard.message.clear();
        assert_eq!(hear(40, &heard, false), None);
        heard.cleared = true;
        assert_eq!(hear(50, &heard, false).as_deref(), Some("Capture cleared."));
        heard.cleared = false;
        assert_eq!(hear(60, &heard, false), None);

        // An arrow key held down moves the selection again before it has rested.
        for step in 0..5 {
            heard.selection = format!("{step} seconds selected");
            assert_eq!(hear(1000 + 100 * step, &heard, false), None);
        }
        assert_eq!(hear(1799, &heard, false), None);
        assert_eq!(
            hear(1800, &heard, false).as_deref(),
            Some("4 seconds selected")
        );
        assert_eq!(hear(5000, &heard, false), None);
        // Moved and put back, it is as it was said.
        heard.selection = "5 seconds selected".into();
        assert_eq!(hear(6000, &heard, false), None);
        heard.selection = "4 seconds selected".into();
        assert_eq!(hear(6100, &heard, false), None);
        assert_eq!(hear(7000, &heard, false), None);
        // A drag is read out when it ends, however long it takes.
        heard.selection = "6 seconds selected".into();
        assert_eq!(hear(8000, &heard, true), None);
        assert_eq!(hear(9000, &heard, true), None);
        assert_eq!(
            hear(9010, &heard, false).as_deref(),
            Some("6 seconds selected")
        );
        heard.selection.clear();
        assert_eq!(hear(9020, &heard, false), None);
        assert_eq!(
            hear(9500, &heard, false).as_deref(),
            Some("Nothing is selected")
        );
    }

    #[test]
    fn the_waveform_tells_its_sources_and_what_is_selected() {
        let mut recorder = recorder();
        let context = egui::Context::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(500.0, 200.0));
        recorder.plot_rect = rect;
        recorder.update_lanes();
        let read = |recorder: &mut Recorder| {
            draw(&context, Vec::new(), |ui| {
                let plot = ui.allocate_rect(rect, egui::Sense::click_and_drag());
                recorder.read_waveform(ui, &plot, rect, false);
            })
        };
        let name = "Waveform of the latest 20 seconds";
        let nodes = read(&mut recorder);
        let (_, plot) = named(&nodes, name);
        assert_eq!(plot.role(), Role::Group);
        assert_eq!(plot.description(), Some("No captured audio"));
        // The keyboard can go there. A press without a place on it means nothing.
        assert!(plot.supports_action(Action::Focus) && !plot.supports_action(Action::Click));
        let lane = nodes
            .iter()
            .find(|(_, node)| node.label().is_some_and(|label| label.contains("Nobody")))
            .unwrap();
        assert!(lane.1.label().unwrap().starts_with("Source A: Nobody"));

        hold(&recorder, 10);
        recorder.history_frames = 0..10 * 48_000;
        recorder.sample_rate = 48_000;
        let back = Command::SelectBack { from: 3.0, to: 1.0 };
        selected(&mut recorder, back).unwrap();
        let said = "2.00 seconds selected, from 3.00 to 1.00 seconds before the end";
        let nodes = read(&mut recorder);
        assert_eq!(named(&nodes, name).1.description(), Some(said));
        let live = |nodes: &Nodes| -> Vec<String> {
            let live = nodes.iter().filter(|(_, node)| node.live().is_some());
            live.map(|(_, node)| node.value().unwrap().to_owned())
                .collect()
        };
        assert_eq!(live(&nodes), Vec::<String>::new());
        std::thread::sleep(REST);
        assert_eq!(live(&read(&mut recorder)), [said]);
        // It stays the same announcement while it is there.
        let id = |nodes: &Nodes| {
            let live = nodes.iter().find(|(_, node)| node.live().is_some());
            live.map(|(id, _)| *id)
        };
        let first = id(&read(&mut recorder));
        assert_eq!(first, id(&read(&mut recorder)));
        recorder.message = said.into();
        assert_ne!(first, id(&read(&mut recorder)));
    }

    #[test]
    fn a_painted_button_is_pressed_by_the_reader_only() {
        let context = egui::Context::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::splat(20.0));
        let button = egui::Id::unique("painted");
        let press = |events| {
            let mut pressed = false;
            let nodes = draw(&context, events, |ui| {
                pressed = painted_button(ui, button, rect, "Show Objects");
            });
            assert!(
                !named(&nodes, "Show Objects")
                    .1
                    .supports_action(Action::Focus)
            );
            pressed
        };
        assert!(!press(Vec::new()));
        let request = |node| {
            vec![egui::Event::AccessKitActionRequest(ActionRequest {
                action: Action::Click,
                target_tree: TreeId::ROOT,
                target_node: node,
                data: None,
            })]
        };
        assert!(press(request(button.accesskit_id())));
        assert!(!press(request(egui::Id::unique("other").accesskit_id())));
    }

    #[test]
    fn no_two_controls_of_an_options_page_sound_the_same_and_none_is_silent() {
        let mut recorder = recorder_with(|settings| {
            let first = settings.sources[0].clone();
            settings.sources.push(first);
            settings.waveform_coloring = WaveformColoring::Frequency;
        });
        recorder.primary = true;
        let frame = eframe::Frame::_new_kittest();
        for section in OptionsSection::ALL {
            recorder.options_section = section;
            let context = egui::Context::default();
            let nodes = draw(&context, Vec::new(), |ui| {
                let _ = recorder.options_contents(ui, &frame);
            });
            let mut names = Vec::new();
            for (id, node) in &nodes {
                if !egui::accessibility::is_input(node.role()) {
                    continue;
                }
                let name = node.label().unwrap_or("");
                assert!(!name.is_empty(), "{section:?}: {node:?}");
                // Two sources have the same controls, each in the source's own group.
                let group = nodes
                    .iter()
                    .find(|(_, parent)| parent.role() == Role::Group && holds(&nodes, parent, *id));
                names.push((group.and_then(|(_, group)| group.label()), name));
            }
            assert!(names.len() >= OptionsSection::ALL.len(), "{section:?}");
            names.sort_unstable();
            for pair in names.windows(2) {
                assert_ne!(pair[0], pair[1], "{section:?}");
            }
        }
    }

    fn holds(nodes: &Nodes, parent: &Node, id: NodeId) -> bool {
        parent.children().iter().any(|child| {
            *child == id
                || nodes
                    .iter()
                    .any(|(node, inner)| node == child && holds(nodes, inner, id))
        })
    }
}
