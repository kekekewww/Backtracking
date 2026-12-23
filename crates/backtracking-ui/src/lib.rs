//! Drawing, widgets and interaction math shared by the Backtracking desktop window and the
//! plug-in editor.
//!
//! Both show the same waveform, toolbar and options form in the same words, with their own sizes
//! and colours. Whatever differs between them is a parameter here, so each keeps its own look.
//! The crate depends on egui and `backtracking-core` only, except on Windows, where it also
//! calls the system for its fonts and its language.

mod first_steps;
mod form;
mod options;
mod selection;
mod spectrum;
pub mod stack;
#[cfg(any(windows, target_os = "macos"))]
mod system_fonts;
pub mod text;
mod theme;
mod timeline;
mod toolbar;
mod trace;

pub use first_steps::{EXPORTED_FILE, next_step, paint_empty_text, waiting_text};
pub use form::{
    OPTIONS_CONTROL_OUTLINE, OPTIONS_CONTROL_WIDTH, OPTIONS_LABEL_TEXT, OPTIONS_LABEL_WIDTH,
    OPTIONS_MENU_ROW_GAP, OPTIONS_NAVIGATION_ROW, OPTIONS_NAVIGATION_WIDTH, OPTIONS_NOTE_TEXT,
    OPTIONS_TITLE_TEXT, OPTIONS_TWO_COLUMN_WIDTH, OPTIONS_VALUE_TEXT, configure_options_menu,
    configure_options_style, options_bold_family, options_choice, options_control_right,
    options_control_width, options_field, options_group_heading, options_heading_node,
    options_heading_text, options_list, options_menu_height, options_named, options_navigation,
    options_navigation_item, options_note, options_section, options_text, options_value,
    remeasure_options_menu,
};
pub use options::{
    auto_resume_label, cleanup_age_label, combo_popup_height, combo_row_height, history_label,
    short_history_note, wav_format_label, wav_rate_label, wide_export_label,
};
pub use selection::{
    FadeEnd, dragged_fades, fade_end_at, fade_waveform_bins, paint_fades, paint_playhead,
};
pub use spectrum::{Spectrum, SpectrumError, SpectrumPalette, SpectrumStop};
#[cfg(any(windows, target_os = "macos"))]
pub use system_fonts::add_system_font_fallbacks;
pub use theme::{
    CENTER_LINE, GRAPHIC_CONTRAST, Legibility, MARK_DISTANCE, MIN_ALPHA, PLOT_BACKGROUND,
    RECORDING_DIM, RECORDING_LIT, TEXT_CONTRAST, Theme, accent_color, apply_accent, contrast_ratio,
    distinguishable, muted_accent, selected_waveform_color,
};
pub use timeline::{
    FlagReach, WHEEL_TURN, fit_frame_range, flag_handle_at, frame_x, paint_guide_lines,
    selection_modifiers, waveform_press, wheel_pan, wheel_turns,
};
pub use toolbar::{
    TransportGlyph, icon_button, meter_number, paint_transport_glyph, status_led, status_line,
};
pub use trace::{
    LoneSample, TraceStyle, paint_colored_waveform_trace, paint_waveform_trace, trace_bin,
};
