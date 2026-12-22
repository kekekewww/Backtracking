//! What the windows say to somebody who has not taken audio out of Backtracking yet: the empty
//! plot asks for something to play, and the status line tells how to select and how to export.

use egui::text::LayoutJob;
use egui::{Align, Color32, FontId, Painter, Pos2, Rect, Vec2};

use crate::text::{Language, tr, tr_with};

/// The settings file that reads `1` once a file was dragged out or a snapshot was saved. The
/// desktop app on Windows and the plug-in share it.
pub const EXPORTED_FILE: &str = "exported";

/// What an empty plot says while capture runs. `kept` is how many seconds memory will hold.
pub fn waiting_text(kept: f64) -> String {
    let time = Language::current().duration(kept);
    tr_with(
        "Play something. Backtracking keeps the latest {time}.",
        &[("time", &time)],
    )
}

/// What comes next, for the status line: how to select, or what to do with the selection. `play`
/// is the key that plays it.
pub fn next_step(selected: bool, play: Option<&str>) -> String {
    let modifier = if cfg!(target_os = "macos") {
        "Option"
    } else {
        "Ctrl"
    };
    match (selected, play) {
        (false, _) => tr_with(
            "Hold {key} and drag to select, then drag the selection into your DAW.",
            &[("key", &modifier)],
        ),
        (true, Some(key)) => tr_with(
            "Drag it into your DAW, or press {key} to hear it.",
            &[("key", &key)],
        ),
        (true, None) => tr("Drag it into your DAW.").to_owned(),
    }
}

/// Writes `text` in the middle of an empty plot, on as many lines as it takes and `rect` has
/// room for.
pub fn paint_empty_text(painter: &Painter, rect: Rect, text: String, size: f32, color: Color32) {
    let rect = rect.shrink2(Vec2::new(8.0, 0.0));
    let font = FontId::proportional(size);
    let line = painter.fonts_mut(|fonts| fonts.row_height(&font));
    let mut job = LayoutJob::simple(text, font, color, rect.width());
    job.halign = Align::Center;
    job.wrap.max_rows = ((rect.height() / line) as usize).max(1);
    let galley = painter.layout_job(job);
    let top = rect.center().y - galley.size().y / 2.0;
    painter.galley(Pos2::new(rect.center().x, top), galley, color);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rows of `text` as they are painted in a plot of that size, and the area they cover.
    fn painted(text: &str, size: Vec2) -> (Vec<String>, Rect) {
        let context = egui::Context::default();
        let plot = Rect::from_min_size(Pos2::new(10.0, 20.0), size);
        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            paint_empty_text(ui.painter(), plot, text.into(), 13.0, Color32::GRAY);
        });
        output.textures_delta.clear();
        let mut texts = output.shapes.iter().filter_map(|shape| match &shape.shape {
            egui::Shape::Text(text) => Some(text),
            _ => None,
        });
        let shape = texts.next_back().expect("a text");
        let rows = shape.galley.rows.iter().map(|row| row.text()).collect();
        (rows, shape.galley.rect.translate(shape.pos.to_vec2()))
    }

    #[test]
    fn the_text_of_an_empty_plot_stays_inside_it_and_in_its_middle() {
        let text = "Play something. Backtracking keeps the latest 20 seconds.";
        let (rows, area) = painted(text, Vec2::new(600.0, 100.0));
        assert_eq!(rows, [text]);
        assert!((area.center() - Pos2::new(310.0, 70.0)).length() < 1.0);

        // A narrow plot takes it on several lines, and a small one as much as fits.
        for size in [Vec2::new(180.0, 100.0), Vec2::new(180.0, 34.0)] {
            let plot = Rect::from_min_size(Pos2::new(10.0, 20.0), size);
            let (rows, area) = painted(text, size);
            assert!(rows.len() > 1, "{rows:?}");
            assert!(plot.expand(1.0).contains_rect(area), "{area:?} in {plot:?}");
            assert_eq!(rows.last().unwrap().ends_with('…'), size.y < 40.0);
        }
    }
}
