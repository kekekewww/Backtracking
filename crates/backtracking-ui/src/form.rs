//! The Options form: its type scale, colours and the widgets every page is built from.
//!
//! The desktop shows the form in a window of its own and the plug-in inside its editor. Each
//! lays out its own frame around these pieces, so the pages read the same in both.

use backtracking_core::waveform;
use egui::accesskit::{Node, Role};
use egui::{Color32, Pos2, Rect, Stroke, Vec2};

use crate::options::combo_popup_height;

// Text in the Options form, brightest first: a title, what a control holds, the name of a
// setting, and a note under one. Titles and values lead; names and notes step back.
pub const OPTIONS_TITLE_TEXT: Color32 = Color32::from_gray(240);
pub const OPTIONS_VALUE_TEXT: Color32 = Color32::from_gray(222);
pub const OPTIONS_LABEL_TEXT: Color32 = Color32::from_gray(186);
pub const OPTIONS_NOTE_TEXT: Color32 = Color32::from_gray(138);
/// The outline that sets a button, a drop-down or a checkbox apart from the page.
pub const OPTIONS_CONTROL_OUTLINE: Color32 = Color32::from_gray(74);
pub const OPTIONS_NAVIGATION_WIDTH: f32 = 172.0;
pub const OPTIONS_NAVIGATION_ROW: f32 = 36.0;
/// A setting's name sits beside its control from this form width up, and above it below.
pub const OPTIONS_TWO_COLUMN_WIDTH: f32 = 440.0;
pub const OPTIONS_LABEL_WIDTH: f32 = 236.0;
/// The most of a two-column row that the name of a setting may take.
const OPTIONS_LABEL_SHARE: f32 = 0.46;
/// Every drop-down has this width when there is room, so a page lines up.
pub const OPTIONS_CONTROL_WIDTH: f32 = 300.0;
pub const OPTIONS_MENU_ROW_GAP: f32 = 4.0;

/// The bundled bold face, or the regular one where it is not loaded, as in a headless frame.
/// `RichText::strong` only changes colour in egui, so headings name the face itself.
pub fn options_bold_family(ui: &egui::Ui) -> egui::FontFamily {
    let bold = egui::FontFamily::Name(waveform::HINT_BOLD_FAMILY.into());
    if ui.fonts(|fonts| fonts.families().contains(&bold)) {
        bold
    } else {
        egui::FontFamily::Proportional
    }
}

pub fn configure_options_style(ui: &mut egui::Ui) {
    let bold = options_bold_family(ui);
    let style = ui.style_mut();
    style.text_styles.insert(egui::TextStyle::Body, egui::FontId::proportional(15.0));
    style.text_styles.insert(egui::TextStyle::Button, egui::FontId::proportional(15.0));
    style.text_styles.insert(egui::TextStyle::Small, egui::FontId::proportional(13.0));
    style.text_styles.insert(egui::TextStyle::Heading, egui::FontId::new(20.0, bold));
    style.spacing.interact_size.y = 32.0;
    style.spacing.button_padding = Vec2::new(10.0, 6.0);
    // One gap between every pair of rows, whatever kind of control they hold.
    style.spacing.item_spacing.y = 10.0;
    // A page that runs on fades out at the edge and keeps its scroll handle in view.
    style.spacing.scroll.dormant_handle_opacity = 0.5;
    style.spacing.scroll.fade.strength = 1.0;
    style.spacing.scroll.fade.size = 28.0;
    let widgets = &mut style.visuals.widgets;
    widgets.noninteractive.fg_stroke.color = OPTIONS_LABEL_TEXT;
    widgets.inactive.fg_stroke.color = OPTIONS_VALUE_TEXT;
    widgets.inactive.bg_stroke = egui::Stroke::new(1.0, OPTIONS_CONTROL_OUTLINE);
}

pub fn options_heading_text(ui: &egui::Ui, label: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(label)
        .font(egui::FontId::new(size, options_bold_family(ui)))
        .color(OPTIONS_TITLE_TEXT)
}

pub fn options_group_heading(ui: &mut egui::Ui, label: &str) {
    ui.add_space(2.0);
    let text = options_heading_text(ui, label, 15.0);
    let heading = ui.label(text);
    options_heading_node(&heading, label, 2);
}

/// Makes the label `heading` a heading for screen readers too, which can go from one to the
/// next. A page's title has `level` 1.
pub fn options_heading_node(heading: &egui::Response, text: &str, level: usize) {
    heading.ctx.accesskit_node_builder(heading.id, |node| {
        node.set_role(Role::Heading);
        node.set_level(level);
        // A label is read by its value, anything else by its name.
        node.clear_value();
        node.set_label(text);
    });
}

/// The list of pages on the left, which a screen reader finds as one set of tabs.
pub fn options_navigation<R>(
    ui: &mut egui::Ui,
    name: &str,
    items: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    options_group(ui, name, Role::TabList, name, items)
}

/// A part of a page that has a name of its own, such as one source among several. Screen
/// readers say the name on the way in, so the same controls in the next part are told apart.
pub fn options_section<R>(
    ui: &mut egui::Ui,
    id: impl std::hash::Hash + std::fmt::Debug,
    name: &str,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    options_group(ui, id, Role::Group, name, contents)
}

fn options_group<R>(
    ui: &mut egui::Ui,
    id: impl std::hash::Hash + std::fmt::Debug,
    role: Role,
    name: &str,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let group = egui::UiBuilder::new()
        .id_salt(id)
        .accessibility_role(role)
        .accessibility_label(name);
    ui.scope_builder(group, contents).inner
}

/// One page in the list on the left. Its size never depends on whether it is selected.
pub fn options_navigation_item(
    ui: &mut egui::Ui,
    label: &str,
    selected: bool,
    accent: Color32,
) -> egui::Response {
    let size = Vec2::new(ui.available_width(), OPTIONS_NAVIGATION_ROW);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(Role::Tab, true, selected, label)
    });
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.clear_toggled();
        node.set_selected(selected);
    });
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let fill = if selected {
            Color32::from_gray(48)
        } else if response.hovered() || response.has_focus() {
            Color32::from_gray(38)
        } else {
            Color32::TRANSPARENT
        };
        painter.rect_filled(rect, 6.0, fill);
        if response.has_focus() {
            let ring = Stroke::new(1.0, accent);
            painter.rect_stroke(rect, 6.0, ring, egui::StrokeKind::Inside);
        }
        if selected {
            let bar = Rect::from_min_max(
                Pos2::new(rect.left(), rect.top() + 9.0),
                Pos2::new(rect.left() + 3.0, rect.bottom() - 9.0),
            );
            painter.rect_filled(bar, 1.5, accent);
        }
        painter.text(
            Pos2::new(rect.left() + 14.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(15.0),
            if selected { OPTIONS_TITLE_TEXT } else { OPTIONS_LABEL_TEXT },
        );
    }
    response
}

pub fn options_control_width(ui: &egui::Ui) -> f32 {
    ui.available_width().min(OPTIONS_CONTROL_WIDTH)
}

/// Where the right edge of the control in an `options_field` row placed in `ui` now falls, so
/// something above the rows can line up with them.
pub fn options_control_right(ui: &egui::Ui) -> f32 {
    let (left, width) = (ui.cursor().left(), ui.available_width());
    if width < OPTIONS_TWO_COLUMN_WIDTH {
        return left + width.min(OPTIONS_CONTROL_WIDTH);
    }
    let label = OPTIONS_LABEL_WIDTH.min(width * OPTIONS_LABEL_SHARE);
    let spacing = ui.spacing().item_spacing.x;
    left + label + spacing + (width - label - spacing).min(OPTIONS_CONTROL_WIDTH)
}

/// A value that is shown, not edited, on the same line height as a control.
pub fn options_value(ui: &mut egui::Ui, text: &str) {
    let size = Vec2::new(ui.available_width(), ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.set_min_height(size.y);
        ui.add(egui::Label::new(egui::RichText::new(text).color(OPTIONS_VALUE_TEXT)).truncate())
            .on_hover_text(text);
    });
}

/// A value like `options_value` that takes as many lines as it needs.
pub fn options_text(ui: &mut egui::Ui, text: &str) {
    // The first line stands level with the name beside it, which is centred on a control.
    let line = ui.text_style_height(&egui::TextStyle::Body);
    ui.add_space(((ui.spacing().interact_size.y - line) / 2.0).max(0.0));
    ui.add(egui::Label::new(egui::RichText::new(text).color(OPTIONS_VALUE_TEXT)).wrap());
}

/// A quiet line of explanation under a control.
pub fn options_note(ui: &mut egui::Ui, text: impl Into<String>) {
    let text = egui::RichText::new(text).size(13.0).color(OPTIONS_NOTE_TEXT);
    ui.add(egui::Label::new(text).wrap());
}

/// One page of the form: its rows run down, as wide as the space, and long text wraps.
pub fn options_list<R>(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
        configure_options_style(ui);
        ui.set_width(ui.available_width());
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
        contents(ui)
    }).inner
}

pub fn options_menu_height(ui: &egui::Ui, item_count: usize) -> f32 {
    combo_popup_height(ui, item_count, OPTIONS_MENU_ROW_GAP)
}

/// Makes an open drop-down list measure its rows again on the next frame.
///
/// egui measures a list once, when it opens, and its scroll area never grows past that size.
/// A list that gains rows while it is open would keep its first height and hide the rest.
/// `menu` is `ui.layer_id()` taken inside the list. Call this before the list is drawn; the
/// list is invisible for the one frame in which it is measured.
pub fn remeasure_options_menu(ctx: &egui::Context, menu: egui::LayerId) {
    if !egui::Popup::is_id_open(ctx, menu.id) {
        return;
    }
    if let Some(mut state) = egui::AreaState::load(ctx, menu.id) {
        state.size = None;
        ctx.memory_mut(|memory| memory.areas_mut().set_state(menu, state));
    }
}

/// Where the list whose row was just pressed without the mouse is kept, as its popup's id.
fn pressed_menu() -> egui::Id {
    egui::Id::unique("options-menu-pressed")
}

/// Closes the open list `ui` when one of its rows is pressed with the keyboard or by a screen
/// reader. egui itself closes a list only after a click.
fn close_menu_after_key(ui: &egui::Ui) {
    let (ctx, layer) = (ui.ctx(), ui.layer_id());
    let rows: Vec<egui::Id> = ctx.viewport(|viewport| {
        viewport.prev_pass.widgets.get_layer(layer).map(|row| row.id).collect()
    });
    let pressed = !ui.input(|input| input.pointer.any_click())
        && rows.into_iter().any(|row| ctx.read_response(row).is_some_and(|row| row.clicked()));
    if pressed {
        ui.close();
        // `options_named` gives the keyboard back to the drop-down.
        ctx.data_mut(|data| data.insert_temp(pressed_menu(), layer.id));
    }
}

pub fn configure_options_menu(ui: &mut egui::Ui, width: f32) {
    close_menu_after_key(ui);
    configure_options_style(ui);
    ui.set_max_width(width);
    ui.spacing_mut().item_spacing.y = OPTIONS_MENU_ROW_GAP;
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
}

/// A named setting: the name on the left and its control on the right, or stacked when the
/// form is too narrow for both.
pub fn options_field<R>(
    ui: &mut egui::Ui,
    label: &str,
    control: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    options_named(ui, label, |ui| options_row(ui, label, control))
}

fn options_row<R>(
    ui: &mut egui::Ui,
    label: &str,
    control: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let width = ui.available_width();
    if width < OPTIONS_TWO_COLUMN_WIDTH {
        return ui.vertical(|ui| {
            ui.label(label);
            control(ui)
        }).inner;
    }
    ui.horizontal_top(|ui| {
        // The name is centred on the first line of the control beside it.
        let name = Vec2::new(
            OPTIONS_LABEL_WIDTH.min(width * OPTIONS_LABEL_SHARE),
            ui.spacing().interact_size.y,
        );
        ui.allocate_ui_with_layout(name, egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.set_min_size(name);
            ui.add(egui::Label::new(label).truncate()).on_hover_text(label);
        });
        ui.vertical(|ui| control(ui)).inner
    }).inner
}

/// Tells screen readers that the controls `add` draws belong to the setting `name`: egui
/// knows nothing of a name that stands beside a control. A drop-down among them gets the
/// keyboard back when a row of its list was pressed.
pub fn options_named<R>(
    ui: &mut egui::Ui,
    name: &str,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    // egui keeps the widgets of a layer in the order they were added. An open drop-down list
    // is a layer of its own.
    let layer = ui.layer_id();
    let before = ui.ctx().viewport(|viewport| viewport.this_pass.widgets.get_layer(layer).count());
    let result = add(ui);
    let pressed: Option<egui::Id> = ui.ctx().data(|data| data.get_temp(pressed_menu()));
    let (owner, described) = ui.ctx().viewport(|viewport| {
        let pass = &viewport.this_pass;
        let added = || pass.widgets.get_layer(layer).skip(before).map(|widget| widget.id);
        let owner = pressed.and_then(|menu| added().find(|id| id.with("popup") == menu));
        let described: Vec<egui::Id> = pass.accesskit_state.iter()
            .flat_map(|tree| added().filter(|id| tree.nodes.contains_key(id)))
            .collect();
        (owner, described)
    });
    if let Some(owner) = owner {
        ui.ctx().memory_mut(|memory| memory.request_focus(owner));
        ui.ctx().data_mut(|data| data.remove::<egui::Id>(pressed_menu()));
    }
    for id in described {
        // Where a drop-down keeps its list.
        let open = egui::Popup::is_id_open(ui.ctx(), id.with("popup"));
        ui.ctx().accesskit_node_builder(id, |node| name_control(node, name, open));
    }
    result
}

fn name_control(node: &mut Node, setting: &str, open: bool) {
    // The tooltip that shows a shortened text in full would be read after the text.
    if node.description().is_some() && node.description() == node.value() {
        node.clear_description();
    }
    let role = node.role();
    let named = matches!(
        role,
        Role::Button
            | Role::ColorWell
            | Role::ComboBox
            | Role::Slider
            | Role::SpinButton
            | Role::TextInput
    );
    if !named || !node.labelled_by().is_empty() {
        return;
    }
    if role == Role::ComboBox {
        node.set_expanded(open);
    }
    // A control without a text of its own has its tooltip for a name, or the word "Color",
    // in English in every language.
    let own = node.label().filter(|own| {
        !own.is_empty()
            && Some(*own) != node.value()
            && Some(*own) != node.description()
            && !(role == Role::ColorWell && *own == "Color")
    });
    let name = match own {
        Some(own) => format!("{setting}, {own}"),
        None => setting.to_owned(),
    };
    node.set_label(name);
}

/// A drop-down for one of `choices`. True when the user picked a different one.
pub fn options_choice<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    id: &str,
    selected: &mut T,
    choices: impl IntoIterator<Item = (T, String)>,
) -> bool {
    let choices: Vec<_> = choices.into_iter().collect();
    let text = choices.iter().find(|(value, _)| value == selected)
        .map_or_else(String::new, |(_, text)| text.clone());
    let before = *selected;
    let width = options_control_width(ui);
    egui::ComboBox::from_id_salt(id)
        .width(width)
        .height(options_menu_height(ui, choices.len()))
        .selected_text(&text)
        .truncate()
        .show_ui(ui, |ui| {
            configure_options_menu(ui, width);
            for (value, label) in choices {
                ui.selectable_value(selected, value, label);
            }
        }).response.on_hover_text(text);
    *selected != before
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: f32, contents: impl FnMut(&mut egui::Ui)) {
        egui::Context::default().run_ui(egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 400.0))),
            ..Default::default()
        }, contents).drop_without_applying_deltas();
    }

    #[test]
    fn a_setting_sits_beside_its_control_only_when_the_form_is_wide_enough() {
        for (width, beside) in [(300.0, false), (439.0, false), (460.0, true), (700.0, true)] {
            frame(width, |ui| {
                options_list(ui, |ui| {
                    let form = ui.available_width();
                    let mut value = 1;
                    let (row, control) = {
                        let row = ui.scope(|ui| options_field(ui, "A setting", |ui| {
                            options_choice(ui, "choice", &mut value,
                                [(1, "One".to_owned()), (2, "Two".to_owned())]);
                            ui.min_rect()
                        }));
                        (row.response.rect, row.inner)
                    };
                    assert_eq!(control.left() > row.left() + 100.0, beside, "at {width}");
                    assert!(row.right() <= ui.max_rect().left() + form + 1.0, "at {width}");
                    // The name never takes more than its share, so the control keeps room.
                    if beside {
                        assert!(control.left() - row.left() <= OPTIONS_LABEL_WIDTH + 16.0);
                        assert!(control.width() >= 200.0, "control {control:?} at {width}");
                    }
                });
            });
        }
    }

    #[test]
    fn a_text_beside_its_name_wraps_and_starts_level_with_it() {
        let long = "Zoom; over the side margins of a track whose rows do not fit, scroll its rows";
        let context = egui::Context::default();
        let output = context.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 400.0))),
                ..Default::default()
            },
            |ui| {
                options_list(ui, |ui| {
                    options_field(ui, "Mouse wheel", |ui| options_text(ui, long));
                    options_field(ui, "Next", |ui| options_text(ui, "Short"));
                });
            },
        );
        let texts: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some((
                    text.galley.text().to_owned(),
                    text.galley.rows.len(),
                    text.galley.elided,
                    text.visual_bounding_rect(),
                )),
                _ => None,
            })
            .collect();
        output.drop_without_applying_deltas();
        let find = |wanted: &str| {
            texts
                .iter()
                .find(|(text, ..)| text == wanted)
                .expect(wanted)
        };
        let (name, value, next) = (find("Mouse wheel"), find(long), find("Next"));
        assert!(value.1 > 1 && !value.2, "{value:?}");
        assert!(
            (name.3.top() - value.3.top()).abs() < 3.0,
            "{name:?} {value:?}"
        );
        assert!(next.3.top() > value.3.bottom(), "{next:?} {value:?}");
    }

    #[test]
    fn the_page_under_the_keyboard_has_a_ring() {
        let accent = Color32::from_rgb(1, 2, 3);
        let context = egui::Context::default();
        let mut rings = Vec::new();
        for tab in [false, true] {
            let event = egui::Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            };
            let output = context.run_ui(
                egui::RawInput {
                    events: tab.then_some(event).into_iter().collect(),
                    ..Default::default()
                },
                |ui| {
                    options_navigation_item(ui, "Actions", true, accent);
                },
            );
            rings.push(
                output
                    .shapes
                    .iter()
                    .filter(|shape| {
                        matches!(&shape.shape,
                egui::Shape::Rect(rect) if rect.stroke.color == accent && rect.stroke.width > 0.0)
                    })
                    .count(),
            );
            output.drop_without_applying_deltas();
        }
        assert_eq!(rings, [0, 1]);
    }

    /// Draws one frame of a drop-down list of `rows` rows and returns where its button is and,
    /// while the list is open, its layer.
    fn menu_frame(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        rows: usize,
        remeasure: Option<egui::LayerId>,
    ) -> (Rect, Option<egui::LayerId>) {
        let mut seen = (Rect::NOTHING, None);
        ctx.run_ui(egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 700.0))),
            events,
            ..Default::default()
        }, |ui| {
            if let Some(menu) = remeasure {
                remeasure_options_menu(ui.ctx(), menu);
            }
            options_list(ui, |ui| {
                let width = options_control_width(ui);
                let button = egui::ComboBox::from_id_salt("menu")
                    .width(width)
                    .height(options_menu_height(ui, rows))
                    .selected_text("Row 0")
                    .show_ui(ui, |ui| {
                        configure_options_menu(ui, width);
                        seen.1 = Some(ui.layer_id());
                        for row in 0..rows {
                            let _ = ui.selectable_label(row == 0, format!("Row {row}"));
                        }
                    }).response.rect;
                seen.0 = button;
            });
        }).drop_without_applying_deltas();
        seen
    }

    fn menu_height(ctx: &egui::Context, menu: egui::LayerId) -> f32 {
        egui::AreaState::load(ctx, menu.id).and_then(|state| state.size).map_or(0.0, |size| size.y)
    }

    #[test]
    fn a_list_that_gains_rows_while_open_shows_them_once_it_is_measured_again() {
        let ctx = egui::Context::default();
        let (button, closed) = menu_frame(&ctx, Vec::new(), 1, None);
        assert!(closed.is_none());
        let press = |pressed| egui::Event::PointerButton {
            pos: button.center(),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        menu_frame(&ctx, vec![egui::Event::PointerMoved(button.center()), press(true)], 1, None);
        // The list opens with one row, as the source list does while it is still scanning.
        let menu = menu_frame(&ctx, vec![press(false)], 1, None).1.expect("the list opened");
        menu_frame(&ctx, Vec::new(), 1, None);
        let one_row = menu_height(&ctx, menu);

        // Eight rows arrive. Without a new measurement the list stays too short for them.
        let eight_rows = 8.0 * 24.0;
        for _ in 0..3 {
            assert_eq!(menu_frame(&ctx, Vec::new(), 8, None).1, Some(menu));
        }
        let stuck = menu_height(&ctx, menu);
        assert!(stuck < eight_rows, "the list grew by itself from {one_row} to {stuck}");

        menu_frame(&ctx, Vec::new(), 8, Some(menu));
        assert_eq!(menu_frame(&ctx, Vec::new(), 8, None).1, Some(menu), "the list stays open");
        let measured = menu_height(&ctx, menu);
        assert!(measured >= eight_rows, "the list is {measured} tall after measuring, {stuck} before");

        // A closed list is left alone.
        let ctx = egui::Context::default();
        menu_frame(&ctx, Vec::new(), 1, Some(menu));
        assert!(egui::AreaState::load(&ctx, menu.id).is_none());
    }

    #[test]
    fn the_form_style_stays_inside_the_form() {
        frame(600.0, |ui| {
            let outside = ui.style().text_styles.clone();
            options_list(ui, |ui| {
                assert!(ui.style().text_styles[&egui::TextStyle::Body].size >= 15.0);
                assert!(ui.style().text_styles[&egui::TextStyle::Button].size >= 15.0);
                assert!(ui.style().text_styles[&egui::TextStyle::Small].size >= 13.0);
            });
            assert_eq!(ui.style().text_styles, outside);
        });
    }

    #[test]
    fn a_navigation_item_keeps_its_size_and_reports_a_click() {
        let context = egui::Context::default();
        let mut clicked = 0;
        let mut sizes = Vec::new();
        let press = |pressed| egui::Event::PointerButton {
            pos: Pos2::new(40.0, 18.0),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for events in [vec![], vec![egui::Event::PointerMoved(Pos2::new(40.0, 18.0)), press(true)],
            vec![press(false)], vec![]]
        {
            context.run_ui(egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(172.0, 200.0))),
                events,
                ..Default::default()
            }, |ui| {
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                for selected in [clicked > 0, false] {
                    let item = options_navigation_item(ui, "Capture", selected, Color32::GREEN);
                    sizes.push(item.rect.size());
                    if selected == (clicked > 0) && item.clicked() && item.rect.top() < 1.0 {
                        clicked += 1;
                    }
                }
            }).drop_without_applying_deltas();
        }
        assert_eq!(clicked, 1);
        assert!(sizes.iter().all(|size| *size == Vec2::new(172.0, OPTIONS_NAVIGATION_ROW)));
    }

    /// Frames of one page as a screen reader gets them.
    struct Page {
        context: egui::Context,
    }

    impl Page {
        fn new() -> Self {
            let context = egui::Context::default();
            context.enable_accesskit();
            Self { context }
        }

        /// Draws `contents` once with `events`. Returns every node that has a role of its own.
        fn draw(
            &self,
            events: Vec<egui::Event>,
            contents: impl FnMut(&mut egui::Ui),
        ) -> Vec<(egui::accesskit::NodeId, Node)> {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(700.0, 600.0))),
                focused: true,
                events,
                ..Default::default()
            };
            let mut output = self.context.run_ui(input, contents);
            let update = output.platform_output.accesskit_update.take().unwrap();
            output.drop_without_applying_deltas();
            update.nodes.into_iter()
                .filter(|(_, node)| node.role() != Role::GenericContainer)
                .collect()
        }
    }

    fn key(key: egui::Key) -> Vec<egui::Event> {
        [true, false].map(|pressed| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }).into()
    }

    #[test]
    fn a_screen_reader_hears_which_setting_a_control_belongs_to() {
        let page = Page::new();
        let mut value = 1;
        let mut text = String::new();
        let mut color = [1, 2, 3];
        let nodes = page.draw(Vec::new(), |ui| {
            options_list(ui, |ui| {
                options_group_heading(ui, "Files");
                options_field(ui, "Length", |ui| {
                    options_choice(ui, "length", &mut value,
                        [(1, "One".to_owned()), (2, "Two".to_owned())]);
                });
                options_field(ui, "File name", |ui| ui.text_edit_singleline(&mut text));
                options_field(ui, "Theme color", |ui| {
                    ui.color_edit_button_srgb(&mut color);
                    let _ = ui.button("Reset");
                    options_value(ui, "The usual one");
                });
                // What names itself is left alone.
                let _ = ui.button("Reset all");
            });
        });
        let found = |role: Role| -> Vec<_> {
            // The nodes come in no order.
            let mut found: Vec<_> = nodes.iter()
                .filter(|(_, node)| node.role() == role)
                .map(|(_, node)| (node.label().unwrap_or(""), node.value().unwrap_or("")))
                .collect();
            found.sort_unstable();
            found
        };
        assert_eq!(found(Role::Heading), [("Files", "")]);
        assert_eq!(found(Role::ComboBox), [("Length", "One")]);
        assert_eq!(found(Role::TextInput), [("File name", "")]);
        assert_eq!(found(Role::ColorWell).iter().map(|(name, _)| *name).collect::<Vec<_>>(),
            ["Theme color"]);
        assert_eq!(found(Role::Button), [("Reset all", ""), ("Theme color, Reset", "")]);
        // The tooltip of a text that may be cut short is not read after the same text.
        for (_, node) in &nodes {
            assert!(node.description().is_none(), "{node:?}");
        }
    }

    #[test]
    fn the_pages_are_tabs_and_a_part_of_a_page_has_its_name() {
        let page = Page::new();
        let nodes = page.draw(Vec::new(), |ui| {
            options_navigation(ui, "Options", |ui| {
                for name in ["Actions", "Export"] {
                    options_navigation_item(ui, name, name == "Export", Color32::WHITE);
                }
            });
            options_section(ui, 0, "Source A", |ui| ui.button("Remove"));
        });
        let node = |name: &str| nodes.iter()
            .find(|(_, node)| node.label() == Some(name))
            .unwrap_or_else(|| panic!("no {name}"));
        for (parent, role, child) in [
            ("Options", Role::TabList, "Export"),
            ("Source A", Role::Group, "Remove"),
        ] {
            let (parent, child) = (&node(parent).1, node(child).0);
            assert_eq!(parent.role(), role);
            assert!(parent.children().contains(&child));
        }
        for (name, selected) in [("Actions", false), ("Export", true)] {
            let (_, tab) = node(name);
            assert_eq!((tab.role(), tab.is_selected(), tab.toggled()),
                (Role::Tab, Some(selected), None));
        }
    }

    #[test]
    fn a_row_pressed_with_the_keyboard_closes_its_list_and_the_drop_down_has_the_keyboard() {
        let page = Page::new();
        let mut value = 1;
        let mut draw = |events| {
            let nodes = page.draw(events, |ui| {
                options_list(ui, |ui| options_field(ui, "Length", |ui| {
                    options_choice(ui, "length", &mut value,
                        [(1, "One".to_owned()), (2, "Two".to_owned())]);
                }));
            });
            let (id, combo) = nodes.into_iter()
                .find(|(_, node)| node.role() == Role::ComboBox)
                .unwrap();
            let focused = page.context.memory(|memory| memory.focused());
            (combo.is_expanded(), focused.is_some_and(|focused| focused.accesskit_id() == id))
        };
        draw(Vec::new());
        draw(key(egui::Key::Tab));
        assert_eq!(draw(Vec::new()), (Some(false), true));
        draw(key(egui::Key::Enter));
        // The list is measured for a frame before it can be used.
        draw(Vec::new());
        assert_eq!(draw(Vec::new()), (Some(true), true));
        for _ in 0..2 {
            draw(key(egui::Key::ArrowDown));
        }
        assert_eq!(draw(Vec::new()), (Some(true), false));
        draw(key(egui::Key::Enter));
        assert_eq!(draw(Vec::new()), (Some(false), true));
        assert_eq!(value, 2);
    }
}
