use backtracking_core::wide_export::WideExportMode;
use backtracking_core::{AutoResumeDelay, DurationChoice, WavSampleFormat};

use crate::text::{Language, tr, tr_with};

/// The WAV sample rates on offer, with the label each is listed under.
pub const WAV_SAMPLE_RATES: [(u32, &str); 3] =
    [(44_100, "44.1 kHz"), (48_000, "48 kHz"), (96_000, "96 kHz")];
/// The WAV encodings on offer.
pub const WAV_SAMPLE_FORMATS: [WavSampleFormat; 3] = [
    WavSampleFormat::Pcm16,
    WavSampleFormat::Pcm24,
    WavSampleFormat::Float32,
];

/// What the list of WAV encodings calls `format`.
pub fn wav_format_label(format: WavSampleFormat) -> &'static str {
    match format {
        WavSampleFormat::Pcm16 => tr("16-bit PCM"),
        WavSampleFormat::Pcm24 => tr("24-bit PCM"),
        WavSampleFormat::Float32 => tr("32-bit float"),
    }
}

/// What the lists call the files a capture wider than stereo is written as.
pub fn wide_export_label(mode: WideExportMode) -> &'static str {
    match mode {
        WideExportMode::BinauralFiles => tr("Binaural, one file per channel"),
        WideExportMode::MonoFiles => tr("Mono, one file per channel"),
        WideExportMode::Multichannel => tr("One multichannel file"),
        WideExportMode::BinauralMix => tr("One binaural mix"),
    }
}

pub fn history_label(history: DurationChoice) -> String {
    let seconds = u64::from(history.seconds());
    if seconds <= 60 {
        Language::current().seconds(seconds)
    } else {
        Language::current().minutes(seconds / 60)
    }
}

/// Under the history setting: how much memory keeps, in seconds, when the width of what is
/// captured leaves room for less than was `asked` for.
pub fn short_history_note(asked: DurationChoice, kept: f64, channels: usize) -> Option<String> {
    let short = kept > 0.0 && kept < f64::from(asked.seconds()) - 0.5;
    short.then(|| {
        tr_with(
            "With {channels} channels, memory holds the latest {time}.",
            &[
                ("channels", &channels),
                ("time", &Language::current().duration(kept)),
            ],
        )
    })
}

/// "Off" leaves a paused capture paused. It is stored as 0 seconds, which never meant "at once".
pub fn auto_resume_label(delay: AutoResumeDelay) -> String {
    match delay.delay() {
        Some(delay) => Language::current().seconds(delay.as_secs()),
        None => tr("Off").to_owned(),
    }
}

/// How long an old file stays in the drag-and-drop folder.
pub fn cleanup_age_label(age: Option<u16>) -> String {
    match age {
        Some(days) => tr_with("After {days} days", &[("days", &days)]),
        None => tr("Off").to_owned(),
    }
}

/// The height of one row of a drop-down list in the current style.
pub fn combo_row_height(ui: &egui::Ui) -> f32 {
    ui.spacing().interact_size.y.max(
        ui.text_style_height(&egui::TextStyle::Button) + 2.0 * ui.spacing().button_padding.y,
    )
}

/// The height a drop-down list needs to show `item_count` rows `row_gap` apart without
/// scrolling. It stops growing at ten rows, and an empty list still gets one.
pub fn combo_popup_height(ui: &egui::Ui, item_count: usize, row_gap: f32) -> f32 {
    let rows = item_count.clamp(1, 10) as f32;
    rows * combo_row_height(ui) + (rows - 1.0) * row_gap
}

#[cfg(test)]
mod tests {
    use backtracking_core::WavExportProfile;

    use super::*;

    #[test]
    fn every_supported_wav_rate_and_encoding_is_listed_once() {
        assert_eq!(WAV_SAMPLE_RATES.map(|(rate, _)| rate), WavExportProfile::SAMPLE_RATES);
        assert_eq!(
            WAV_SAMPLE_FORMATS,
            [WavSampleFormat::Pcm16, WavSampleFormat::Pcm24, WavSampleFormat::Float32],
        );
    }

    #[test]
    fn the_lists_name_each_choice_by_what_it_does() {
        assert_eq!(
            AutoResumeDelay::ALL.map(auto_resume_label),
            ["Off", "5 seconds", "10 seconds"]
        );
        assert_eq!(history_label(DurationChoice::Seconds20), "20 seconds");
        assert_eq!(history_label(DurationChoice::Minutes10), "10 minutes");
        assert_eq!(cleanup_age_label(None), "Off");
        assert_eq!(cleanup_age_label(Some(30)), "After 30 days");
    }

    #[test]
    fn a_history_shorter_than_asked_for_says_how_long_it_is() {
        let note = |kept| short_history_note(DurationChoice::Minutes10, kept, 40);
        assert_eq!(
            note(279.4).as_deref(),
            Some("With 40 channels, memory holds the latest 4 minutes 39 seconds.")
        );
        for kept in [600.0, 599.6, 0.0, f64::NAN, f64::INFINITY] {
            assert_eq!(note(kept), None, "{kept}");
        }
    }

    #[test]
    fn popup_height_counts_rows_and_gaps_and_stops_at_ten_rows() {
        let context = egui::Context::default();
        context.run_ui(egui::RawInput::default(), |ui| {
            let style = ui.style_mut();
            style.text_styles.insert(egui::TextStyle::Button, egui::FontId::proportional(15.0));
            style.spacing.interact_size.y = 32.0;
            style.spacing.button_padding.y = 6.0;
            let row = combo_row_height(ui);
            assert!(row >= 32.0);
            assert!(row >= ui.text_style_height(&egui::TextStyle::Button) + 12.0);

            for gap in [4.0, 6.0] {
                assert_eq!(combo_popup_height(ui, 1, gap), row);
                assert_eq!(combo_popup_height(ui, 0, gap), row);
                assert_eq!(combo_popup_height(ui, 3, gap), 3.0 * row + 2.0 * gap);
                let ten = combo_popup_height(ui, 10, gap);
                assert_eq!(ten, 10.0 * row + 9.0 * gap);
                assert_eq!(combo_popup_height(ui, 11, gap), ten);
                assert_eq!(combo_popup_height(ui, 200, gap), ten);
            }

            // A tall interaction size sets the row height when the text is shorter.
            ui.spacing_mut().interact_size.y = 60.0;
            assert_eq!(combo_row_height(ui), 60.0);
        }).drop_without_applying_deltas();
    }
}
