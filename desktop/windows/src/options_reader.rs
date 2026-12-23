//! Connects the Options window to screen readers.
//!
//! eframe hands on to Windows what the main window holds, and only that window. The Options
//! window is a viewport of its own, which a screen reader would find empty.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use accesskit_windows::{HWND, SubclassingAdapter};
use eframe::egui::accesskit::{
    Action, ActionHandler, ActionRequest, ActivationHandler, TreeUpdate,
};
use eframe::egui::{self, ViewportId};
use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;

/// What passes between egui and Windows: the contents of the window as of its last pass, and
/// what a screen reader has asked for since.
#[derive(Default)]
struct Exchange {
    contents: Option<TreeUpdate>,
    requests: Vec<ActionRequest>,
}

type Shared = Arc<Mutex<Exchange>>;

fn lock(exchange: &Shared) -> MutexGuard<'_, Exchange> {
    exchange.lock().unwrap_or_else(PoisonError::into_inner)
}

/// egui's end: takes the contents of `viewport` after a pass, and gives its next pass the
/// requests.
struct Tap {
    viewport: ViewportId,
    exchange: Shared,
    /// The viewports whose passes run now. An immediate viewport's pass runs inside another's.
    running: Vec<ViewportId>,
}

impl egui::Plugin for Tap {
    fn debug_name(&self) -> &'static str {
        "screen reader for the Options window"
    }

    fn input_hook(&mut self, _ctx: &egui::Context, input: &mut egui::RawInput) {
        self.running.push(input.viewport_id);
        if input.viewport_id == self.viewport {
            let requests = std::mem::take(&mut lock(&self.exchange).requests);
            let events = requests
                .into_iter()
                .map(egui::Event::AccessKitActionRequest);
            input.events.extend(events);
        }
    }

    fn output_hook(&mut self, _ctx: &egui::Context, output: &mut egui::FullOutput) {
        if self.running.pop() == Some(self.viewport) {
            lock(&self.exchange).contents = output.platform_output.accesskit_update.take();
        }
    }
}

/// Windows' end, called when a screen reader first looks at the window and when it acts on it.
struct Reader {
    ctx: egui::Context,
    exchange: Shared,
}

impl Reader {
    /// The Options window is drawn with the main window.
    fn draw(&self) {
        self.ctx
            .request_repaint_after_for(Duration::from_millis(1), ViewportId::ROOT);
    }
}

impl ActivationHandler for Reader {
    fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
        self.ctx.enable_accesskit();
        self.draw();
        // The next pass has it.
        None
    }
}

impl ActionHandler for Reader {
    fn do_action(&mut self, mut request: ActionRequest) {
        // A click opens a drop-down and closes it, which is all that egui offers.
        if matches!(request.action, Action::Expand | Action::Collapse) {
            request.action = Action::Click;
        }
        lock(&self.exchange).requests.push(request);
        self.draw();
    }
}

/// The connection of one Options window after another: each time it opens it is a new window.
#[derive(Default)]
pub(crate) struct OptionsReader {
    exchange: Shared,
    adapter: Option<SubclassingAdapter>,
}

impl OptionsReader {
    /// Connects the window `hwnd` of `viewport`, which has not been shown yet. One that is on
    /// screen already keeps the connection it has.
    pub(crate) fn connect(&mut self, ctx: &egui::Context, viewport: ViewportId, hwnd: HWND) {
        if unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return;
        }
        // egui keeps the first one.
        ctx.add_plugin(Tap {
            viewport,
            exchange: self.exchange.clone(),
            running: Vec::new(),
        });
        let reader = || Reader {
            ctx: ctx.clone(),
            exchange: self.exchange.clone(),
        };
        self.adapter = None;
        self.adapter = Some(SubclassingAdapter::new(hwnd, reader(), reader()));
    }

    /// Hands on what the window's last pass drew, when a screen reader has looked at it.
    pub(crate) fn publish(&mut self) {
        let contents = lock(&self.exchange).contents.take();
        if let (Some(adapter), Some(contents)) = (&mut self.adapter, contents)
            && let Some(events) = adapter.update_if_active(|| contents)
        {
            events.raise();
        }
    }
}

#[cfg(test)]
mod tests {
    use eframe::egui::accesskit::{Node, NodeId, TreeId};

    use super::*;

    /// One pass of `viewport` with a button called `name`. Whether the button was pressed.
    fn pass(ctx: &egui::Context, viewport: ViewportId, name: &str) -> bool {
        let mut input = egui::RawInput {
            viewport_id: viewport,
            ..Default::default()
        };
        input.viewports.insert(viewport, Default::default());
        let mut pressed = false;
        ctx.run_ui(input, |ui| pressed = ui.button(name).clicked())
            .drop_without_applying_deltas();
        pressed
    }

    fn button(contents: &TreeUpdate) -> Option<(NodeId, &Node)> {
        let nodes = &mut contents.nodes.iter();
        nodes
            .find(|(_, node)| node.role() == egui::Role::Button)
            .map(|(id, node)| (*id, node))
    }

    #[test]
    fn a_screen_reader_gets_the_options_window_and_presses_what_is_in_it() {
        let options = ViewportId::from_hash_of("options");
        let ctx = egui::Context::default();
        let exchange = Shared::default();
        ctx.add_plugin(Tap {
            viewport: options,
            exchange: exchange.clone(),
            running: Vec::new(),
        });
        let mut reader = Reader {
            ctx: ctx.clone(),
            exchange: exchange.clone(),
        };

        // Nobody has looked yet, so nothing is described.
        pass(&ctx, options, "Reset");
        assert!(lock(&exchange).contents.is_none());
        assert!(reader.request_initial_tree().is_none());

        pass(&ctx, options, "Reset");
        let contents = lock(&exchange).contents.take().unwrap();
        let (target, node) = button(&contents).unwrap();
        assert_eq!(node.label(), Some("Reset"));

        reader.do_action(ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: target,
            data: None,
        });
        // The main window, which is eframe's to describe, neither takes the press nor hands
        // over what it shows.
        assert!(!pass(&ctx, ViewportId::ROOT, "Reset"));
        assert!(lock(&exchange).contents.is_none());
        assert!(pass(&ctx, options, "Reset"));
        assert!(!pass(&ctx, options, "Reset"));

        // A drop-down is opened and closed by a click.
        for action in [Action::Expand, Action::Collapse] {
            reader.do_action(ActionRequest {
                action,
                target_tree: TreeId::ROOT,
                target_node: target,
                data: None,
            });
            assert!(pass(&ctx, options, "Reset"));
        }
    }
}
