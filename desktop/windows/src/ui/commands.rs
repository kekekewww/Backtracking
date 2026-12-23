//! One way to drive the window from outside it. [`Action`] is what can be done and
//! [`Recorder::run_action`] does it on the UI thread, through the same methods as the toolbar,
//! the keys and the Sources page. Two callers use it: add-ons with the `control` capability,
//! whose requests [`Recorder::run_control_calls`] turns into actions and answers, and the test
//! harness's `select=`, `save=`, `zoom=`, `rows=`, `select-lane=`, `separate=`,
//! `drag-prepare=`, `preview-plan`, `add-source=` and `remove-source=` steps.

use std::fs;
use std::io::Read;
use std::ops::Range;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use backtracking_addon::protocol::{
    ControlCommand, ControlError, ControlResult, ControlState, FrameSpan, LaneState, RowState,
    SavedFile, SelectionState, SourceInfo, control_codes as codes,
};
use eframe::egui;

use super::text::{ControlNote, Words};
use super::{
    CaptureSource, ChannelRoute, Controller, ExportedWav, FrozenEdit, Lane, Language, Recorder,
    RowSource, harness, lane_name, rows_between,
};
use crate::addons::ControlCall;

/// How long a reply waits for capture to say it paused or started, before it is sent anyway.
const CAPTURE_SETTLE: Duration = Duration::from_secs(2);
/// How long a `select` waits for its audio to be frozen.
const FREEZE_WITHIN: Duration = Duration::from_secs(8);
/// How long the window may wait for the capture worker to say what is held. The worker keeps it
/// longer only while it opens a device.
const HISTORY_WITHIN: Duration = Duration::from_millis(50);

/// Something done to the window, as the user would do it.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Action {
    StartCapture,
    PauseCapture,
    ClearHistory,
    /// Selects from `from` to `to` seconds back from the newest audio, as a drag would.
    SelectBack { from: f64, to: f64 },
    /// Selects these frames of the audio held.
    SelectFrames(Range<u64>),
    ClearSelection,
    /// "Edit separately" on or off, as Right Ctrl switches it.
    Separate(bool),
    /// Every row of this lane is what the selection covers.
    ChooseLane(usize),
    /// The rows from row `.1` of lane `.0` to row `.3` of lane `.2`, from 0, as a drag
    /// across them would choose.
    ChooseRows(usize, usize, usize, usize),
    /// Shows the newest this many seconds.
    ZoomNewest(f64),
    /// Shows these frames.
    View(Range<u64>),
    /// Shows everything held.
    ViewAll,
    /// Saves as the Save command does, into `folder`. Whatever writes the files makes it when it
    /// is missing, because the window must not wait for a slow drive.
    Save { folder: PathBuf, tag: Option<u64> },
    /// Writes the files a drag-out would carry, through the drag's own code.
    DragPrepare,
    /// Says what Space would play, without playing it.
    PreviewPlan,
    PlayPreview,
    StopPreview,
    AddSource(CaptureSource),
    RemoveSource(usize),
}

/// What an action left to wait for.
#[derive(Debug, PartialEq)]
pub(super) enum Ran {
    Done,
    /// The save is queued; its files are written later.
    SaveQueued,
    /// What `PreviewPlan` found.
    Note(String),
}

/// Why an action was not done: a stable code of the control contract and words for people.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Refusal {
    pub(super) code: &'static str,
    pub(super) message: String,
}

impl Refusal {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub(super) fn unable(message: impl Into<String>) -> Self {
        Self::new(codes::FAILED, message)
    }

    pub(super) fn no_audio(message: impl Into<String>) -> Self {
        Self::new(codes::NO_AUDIO, message)
    }

    fn error(self) -> ControlError {
        ControlError::new(self.code, self.message)
    }
}

impl From<Refusal> for String {
    fn from(refusal: Refusal) -> Self {
        refusal.message
    }
}

/// Control requests that wait for something before their reply.
#[derive(Default)]
pub(super) struct Control {
    waiting: Vec<(ControlCall, Wait)>,
    next_tag: u64,
    /// The window wakes when an add-on sends a request.
    subscribed: bool,
    context: Option<egui::Context>,
}

impl Control {
    /// Whether a reply waits on something that sends no repaint of its own.
    pub(super) fn waiting(&self) -> bool {
        !self.waiting.is_empty()
    }
}

enum Wait {
    /// Capture to report it is paused (true) or running (false).
    Capture { paused: bool, until: Instant },
    /// The selection's audio to be frozen.
    Freeze { until: Instant },
    /// The files of the save with this tag to be written.
    Save { tag: u64 },
    /// A scan of the sources that can be added: to list them, or to add the one with this id.
    Sources {
        scan: JoinHandle<Vec<CaptureSource>>,
        add: Option<String>,
    },
}

impl Recorder {
    /// Does `action` as the window's own controls would.
    pub(super) fn run_action(&mut self, action: Action) -> Result<Ran, Refusal> {
        // Selections and views are made from the audio held now. What the window drew last can be
        // behind, as it seldom draws while it is hidden. While a selection is open, the window
        // shows nothing but that selection's frozen copy.
        let (history, rate) = match (&action, &self.editing) {
            (Action::ZoomNewest(_) | Action::View(_) | Action::ViewAll, Some(edit)) => {
                (edit.frames(), edit.audio.tracks[0].sample_rate())
            }
            (
                Action::SelectBack { .. }
                | Action::SelectFrames(_)
                | Action::ZoomNewest(_)
                | Action::View(_)
                | Action::ViewAll,
                _,
            ) => self.newest_history()?,
            _ => (0..0, 1),
        };
        let frames = |seconds: f64| (seconds * f64::from(rate.max(1))).round() as u64;
        let needs_audio = matches!(
            action,
            Action::SelectBack { .. }
                | Action::SelectFrames(_)
                | Action::ZoomNewest(_)
                | Action::View(_)
        );
        if needs_audio && history.is_empty() {
            return Err(Refusal::new(codes::NO_AUDIO, "no audio yet"));
        }
        match action {
            Action::StartCapture => {
                if self.controller.is_paused() || self.controller.error().is_some() {
                    self.resume();
                }
            }
            Action::PauseCapture => {
                if !self.controller.is_paused() {
                    self.freeze();
                }
            }
            Action::ClearHistory => self.clear_capture(),
            Action::SelectBack { from, to } => {
                let start = history
                    .end
                    .saturating_sub(frames(from.max(to)))
                    .max(history.start);
                let end = history.end.saturating_sub(frames(from.min(to)));
                if start >= end {
                    return Err(Refusal::new(
                        codes::NO_AUDIO,
                        "no audio is held from that long ago",
                    ));
                }
                self.select_held(start..end);
            }
            Action::SelectFrames(range) => {
                let within = |held: &Range<u64>| held.start <= range.start && range.end <= held.end;
                let frozen = self.editing.as_ref().map(FrozenEdit::frames);
                if range.is_empty() || !(within(&history) || frozen.as_ref().is_some_and(within)) {
                    return Err(outside(&range, &history));
                }
                self.select_held(range);
            }
            Action::ClearSelection => self.cancel_selection(),
            Action::Separate(on) => {
                if self.row_count() < 2 {
                    return Err(Refusal::new(
                        codes::FAILED,
                        "editing separately needs more than one row",
                    ));
                }
                if self.separate_rows != on {
                    self.toggle_separate_rows();
                }
            }
            Action::ChooseLane(lane) => {
                let plan = self
                    .lanes
                    .iter()
                    .find(|plan| plan.lane == lane)
                    .ok_or_else(|| {
                        Refusal::new(codes::NOT_FOUND, "the window does not show that lane")
                    })?;
                let last = plan
                    .rows()
                    .checked_sub(1)
                    .ok_or_else(|| Refusal::new(codes::NOT_FOUND, "the lane has no rows"))?;
                let rows = rows_between(&self.lanes, plan.row(0), plan.row(last));
                self.choose_shown_rows(rows)?;
            }
            Action::ChooseRows(first_lane, first, last_lane, last) => {
                let row = |lane: usize, row: usize| {
                    self.lanes
                        .iter()
                        .find(|plan| plan.lane == lane)
                        .filter(|plan| row < plan.rows())
                        .map(|plan| plan.row(row))
                        .ok_or_else(|| {
                            Refusal::new(
                                codes::NOT_FOUND,
                                format!("the window has no row {} in that lane", row + 1),
                            )
                        })
                };
                let rows =
                    rows_between(&self.lanes, row(first_lane, first)?, row(last_lane, last)?);
                self.choose_shown_rows(rows)?;
            }
            Action::ZoomNewest(seconds) => {
                let count = frames(seconds).max(1);
                let start = history.end.saturating_sub(count);
                self.show_frames(&history, start, count);
            }
            Action::View(range) => {
                let start = range.start.max(history.start);
                let end = range.end.min(history.end);
                if start >= end {
                    return Err(outside(&range, &history));
                }
                self.show_frames(&history, start, end - start);
            }
            Action::ViewAll => {
                let count = history.end - history.start;
                if count > 0 {
                    self.show_frames(&history, history.start, count);
                }
            }
            Action::Save { folder, tag } => {
                if !self.save_snapshot_tagged(folder, tag) {
                    let message = if self.message.is_empty() {
                        "Nothing could be saved now".to_owned()
                    } else {
                        self.message.clone()
                    };
                    return Err(Refusal::new(codes::FAILED, message));
                }
                return Ok(Ran::SaveQueued);
            }
            Action::DragPrepare => {
                // As a drag past the window's edge does: freeze, then write the clip.
                self.invalidate_export();
                self.start_export();
            }
            Action::PreviewPlan => return Ok(Ran::Note(self.describe_preview())),
            Action::PlayPreview => {
                if self.selection.is_none() {
                    return Err(Refusal::new(codes::NO_SELECTION, "there is no selection to play"));
                }
                if self.test_copy {
                    // A test copy makes no sound.
                    return Err(Refusal::new(
                        codes::FAILED,
                        "a test copy of Backtracking does not play audio",
                    ));
                }
                if self.preview.is_none() {
                    let Some(ctx) = self.control_context() else {
                        return Err(Refusal::new(codes::FAILED, "the window is not ready"));
                    };
                    self.toggle_preview(&ctx);
                    if self.preview.is_none() {
                        return Err(Refusal::new(codes::FAILED, self.message.clone()));
                    }
                }
            }
            Action::StopPreview => self.stop_preview(),
            Action::AddSource(source) => self.add_source(source).map_err(|error| {
                Refusal::new(codes::FAILED, error)
            })?,
            Action::RemoveSource(lane) => self
                .remove_source(lane)
                .map_err(|error| Refusal::new(codes::FAILED, error))?,
        }
        Ok(Ran::Done)
    }

    /// The frames held now and their rate.
    fn newest_history(&self) -> Result<(Range<u64>, u32), Refusal> {
        let until = Instant::now() + HISTORY_WITHIN;
        loop {
            if let Some(history) = self.controller.try_history() {
                return Ok(history);
            }
            if Instant::now() >= until {
                return Err(Refusal::new(
                    codes::BUSY,
                    "the capture is busy; try again shortly",
                ));
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Selects frames that are held. An open selection's frozen copy stays when it has them, and
    /// otherwise a new one is made.
    pub(super) fn select_held(&mut self, range: Range<u64>) {
        let frozen = self.editing.as_ref().map(FrozenEdit::frames);
        if frozen.is_none_or(|frozen| range.start < frozen.start || range.end > frozen.end) {
            self.clear_snapshot();
        }
        self.select_frames(range);
    }

    /// As a finished drag does: freeze the audio, then keep the range.
    pub(super) fn select_frames(&mut self, range: Range<u64>) {
        self.message.clear();
        self.begin_editing();
        self.last_interaction = Instant::now();
        let flags = self.flag_update(
            range.clone(),
            self.selection_rows.clone(),
            self.selection_whole.clone(),
        );
        self.apply_flags(flags);
        self.selection = Some(range);
        self.selection_by = None;
        self.invalidate_export();
    }

    /// Makes `rows` what the next selection covers, as the drag that crossed them would. A
    /// selection already made moves onto them.
    fn choose_shown_rows(&mut self, rows: Vec<RowSource>) -> Result<(), Refusal> {
        if !self.rows_separate() {
            return Err(Refusal::new(
                codes::FAILED,
                "rows are chosen only while rows are edited separately",
            ));
        }
        self.choose_rows(rows);
        if let Some(selection) = self.selection.clone() {
            let flags = self.flag_update(
                selection,
                self.selection_rows.clone(),
                self.selection_whole.clone(),
            );
            self.apply_flags(flags);
            self.stop_preview();
            self.invalidate_export();
        }
        Ok(())
    }

    /// The main window's context, to start a preview with.
    fn control_context(&self) -> Option<egui::Context> {
        self.control.context.clone()
    }

    /// Wakes the window when an add-on sends a control request.
    pub(super) fn wake_on_control(&mut self, ctx: &egui::Context) {
        let Some(addons) = self.controller.addons() else {
            return;
        };
        if !self.primary || self.control.subscribed {
            return;
        }
        self.control.subscribed = true;
        let ctx = ctx.clone();
        addons.subscribe_control(Arc::new(move || {
            ctx.request_repaint_of(egui::ViewportId::ROOT);
        }));
    }

    /// Carries out the add-ons' control requests and answers them. Runs once a pass.
    pub(super) fn run_control_calls(&mut self, ctx: &egui::Context) {
        if !self.primary {
            return;
        }
        let Some(handle) = self.controller.addons().cloned() else {
            return;
        };
        if self.control.context.is_none() {
            self.control.context = Some(ctx.clone());
        }
        self.poll_control_waits(&handle);
        let calls = handle.take_control_calls();
        if calls.is_empty() {
            return;
        }
        let snapshot = handle.try_snapshot().unwrap_or_else(|| handle.snapshot());
        for call in calls {
            let allowed = snapshot
                .addon(&call.addon_id)
                .is_some_and(|addon| addon.control_allowed);
            if !allowed {
                handle.control_reply(
                    &call,
                    Err(ControlError::new(
                        codes::NOT_ALLOWED,
                        "The user has not let this add-on control Backtracking",
                    )),
                );
                continue;
            }
            self.start_control_call(&handle, call);
        }
    }

    fn start_control_call(&mut self, handle: &crate::addons::AddonHandle, call: ControlCall) {
        let quiet = matches!(
            call.command,
            ControlCommand::GetState | ControlCommand::ListSources | ControlCommand::StopPreview
        );
        if !quiet && let Some(reason) = self.control_busy() {
            let error = ControlError::new(
                codes::BUSY,
                format!("Backtracking is busy with {reason}; try again shortly"),
            );
            handle.control_reply(&call, Err(error));
            return;
        }
        let language = Language::current();
        let name = call.addon_name.clone();
        let result = match call.command.clone() {
            ControlCommand::GetState => Ok(None),
            ControlCommand::ListSources => {
                self.control_scan(call, None);
                return;
            }
            ControlCommand::StartCapture => self.run_action(Action::StartCapture).map(|_| {
                self.message = language.by_addon(language.control_note(ControlNote::Started), &name);
                Some(Wait::Capture {
                    paused: false,
                    until: Instant::now() + CAPTURE_SETTLE,
                })
            }),
            ControlCommand::PauseCapture => self.run_action(Action::PauseCapture).map(|_| {
                self.message = language.by_addon(language.control_note(ControlNote::Paused), &name);
                Some(Wait::Capture {
                    paused: true,
                    until: Instant::now() + CAPTURE_SETTLE,
                })
            }),
            ControlCommand::ClearHistory => self.run_action(Action::ClearHistory).map(|_| {
                self.message = language.by_addon(language.control_note(ControlNote::Cleared), &name);
                None
            }),
            ControlCommand::Select {
                from_seconds_ago,
                to_seconds_ago,
                start_frame,
                end_frame,
            } => {
                let action = match (from_seconds_ago, start_frame, end_frame) {
                    (Some(from), _, _) => Action::SelectBack {
                        from,
                        to: to_seconds_ago.unwrap_or(0.0),
                    },
                    (None, Some(start), Some(end)) => Action::SelectFrames(start..end),
                    _ => Action::SelectFrames(0..0),
                };
                self.run_action(action).map(|_| {
                    self.selection_by = Some(name.clone());
                    Some(Wait::Freeze {
                        until: Instant::now() + FREEZE_WITHIN,
                    })
                })
            }
            ControlCommand::ClearSelection => self.run_action(Action::ClearSelection).map(|_| None),
            ControlCommand::ChooseRows { lane, first, last } => {
                let lane_index = |letter: &str| self.control_lane(letter);
                let action = match (lane, first, last) {
                    (Some(lane), _, _) => lane_index(&lane).map(Action::ChooseLane),
                    (None, Some(first), Some(last)) => lane_index(&first.lane).and_then(|a| {
                        lane_index(&last.lane).map(|b| {
                            Action::ChooseRows(
                                a,
                                first.row.saturating_sub(1) as usize,
                                b,
                                last.row.saturating_sub(1) as usize,
                            )
                        })
                    }),
                    _ => Ok(Action::Separate(false)),
                };
                action.and_then(|action| {
                    if action != Action::Separate(false) && !self.rows_separate() {
                        self.run_action(Action::Separate(true))?;
                    }
                    if action == Action::Separate(false) && !self.separate_rows {
                        return Ok(None);
                    }
                    self.run_action(action).map(|_| None)
                })
            }
            ControlCommand::SetView {
                seconds,
                start_frame,
                end_frame,
            } => {
                let action = match (seconds, start_frame, end_frame) {
                    (Some(seconds), _, _) => Action::ZoomNewest(seconds),
                    (None, Some(start), Some(end)) => Action::View(start..end),
                    _ => Action::ViewAll,
                };
                self.run_action(action).map(|_| None)
            }
            ControlCommand::Save { folder } => {
                self.control.next_tag += 1;
                let tag = self.control.next_tag;
                let own = &self.saved_output;
                let folder = folder.map_or_else(|| own.clone(), PathBuf::from);
                if may_save_in(&folder, own) {
                    self.run_action(Action::Save {
                        folder,
                        tag: Some(tag),
                    })
                    .map(|_| Some(Wait::Save { tag }))
                } else {
                    Err(Refusal::new(
                        codes::INVALID_REQUEST,
                        "save.folder must be on a drive of this computer, or in the folder that \
                         Save uses",
                    ))
                }
            }
            ControlCommand::PlayPreview => self.run_action(Action::PlayPreview).map(|_| None),
            ControlCommand::StopPreview => self.run_action(Action::StopPreview).map(|_| None),
            ControlCommand::AddSource { source } => {
                if let Some(found) = self
                    .available_sources
                    .iter()
                    .find(|candidate| candidate.identity() == source)
                    .cloned()
                {
                    self.add_control_source(handle, call, found);
                } else {
                    self.control_scan(call, Some(source));
                }
                return;
            }
            ControlCommand::RemoveSource { lane } => self
                .control_lane(&lane)
                .and_then(|lane| {
                    if self.lane_count() < 2 {
                        return Err(Refusal::new(
                            codes::FAILED,
                            "the only lane cannot be removed; add another first",
                        ));
                    }
                    self.run_action(Action::RemoveSource(lane))
                })
                .map(|_| {
                    self.message = language
                        .by_addon(language.control_note(ControlNote::SourcesChanged), &name);
                    None
                }),
        };
        match result {
            Err(refusal) => handle.control_reply(&call, Err(refusal.error())),
            Ok(Some(wait)) => self.control.waiting.push((call, wait)),
            Ok(None) => {
                let restarted = matches!(call.command, ControlCommand::RemoveSource { .. });
                let result = ControlResult {
                    state: self.control_state(),
                    history_restarted: restarted,
                    ..ControlResult::default()
                };
                handle.control_reply(&call, Ok(result));
            }
        }
    }

    fn add_control_source(
        &mut self,
        handle: &crate::addons::AddonHandle,
        call: ControlCall,
        source: CaptureSource,
    ) {
        let language = Language::current();
        match self.run_action(Action::AddSource(source)) {
            Ok(_) => {
                self.message = language.by_addon(
                    language.control_note(ControlNote::SourcesChanged),
                    &call.addon_name,
                );
                let result = ControlResult {
                    state: self.control_state(),
                    history_restarted: true,
                    ..ControlResult::default()
                };
                handle.control_reply(&call, Ok(result));
            }
            Err(refusal) => handle.control_reply(&call, Err(refusal.error())),
        }
    }

    /// Scans the sources off this thread, as opening the Sources page's list does.
    fn control_scan(&mut self, call: ControlCall, add: Option<String>) {
        let snapshot = self.controller.addons().map(|addons| addons.snapshot());
        let scan = thread::Builder::new()
            .name("backtracking-control-sources".into())
            .spawn(move || match snapshot {
                Some(snapshot) => Controller::available_sources_with_addons(&snapshot),
                None => Controller::available_sources(),
            });
        match scan {
            Ok(scan) => self.control.waiting.push((call, Wait::Sources { scan, add })),
            Err(error) => {
                if let Some(handle) = self.controller.addons() {
                    handle.control_reply(
                        &call,
                        Err(ControlError::new(codes::FAILED, error.to_string())),
                    );
                }
            }
        }
    }

    /// Answers the requests whose wait is over.
    fn poll_control_waits(&mut self, handle: &crate::addons::AddonHandle) {
        let now = Instant::now();
        for (call, wait) in std::mem::take(&mut self.control.waiting) {
            match wait {
                Wait::Capture { paused, until } => {
                    if self.controller.is_paused() == paused
                        || self.controller.error().is_some()
                        || now >= until
                    {
                        let result = ControlResult {
                            state: self.control_state(),
                            ..ControlResult::default()
                        };
                        handle.control_reply(&call, Ok(result));
                    } else {
                        self.control.waiting.push((call, Wait::Capture { paused, until }));
                    }
                }
                Wait::Freeze { until } => {
                    if self.edit_request.is_some() && now < until {
                        self.control.waiting.push((call, Wait::Freeze { until }));
                    } else if self.editing.is_some() && self.selection.is_some() {
                        let result = ControlResult {
                            state: self.control_state(),
                            ..ControlResult::default()
                        };
                        handle.control_reply(&call, Ok(result));
                    } else {
                        let message = if self.edit_request.is_some() {
                            "the selection's audio was not ready in time".to_owned()
                        } else if self.message.is_empty() {
                            "no audio is available for this selection".to_owned()
                        } else {
                            self.message.clone()
                        };
                        handle.control_reply(
                            &call,
                            Err(ControlError::new(codes::NO_AUDIO, message)),
                        );
                    }
                }
                Wait::Save { tag } => {
                    if self.save_in_flight(tag) {
                        self.control.waiting.push((call, Wait::Save { tag }));
                    } else {
                        // It was dropped before its files were started: say what the status
                        // line says.
                        let message = if self.message.is_empty() {
                            "the audio could not be saved".to_owned()
                        } else {
                            self.message.clone()
                        };
                        handle.control_reply(&call, Err(ControlError::new(codes::FAILED, message)));
                    }
                }
                Wait::Sources { scan, add } => {
                    if !scan.is_finished() {
                        self.control.waiting.push((call, Wait::Sources { scan, add }));
                        continue;
                    }
                    let Ok(sources) = scan.join() else {
                        handle.control_reply(
                            &call,
                            Err(ControlError::new(codes::FAILED, "the source scan stopped")),
                        );
                        continue;
                    };
                    self.available_sources = sources;
                    match add {
                        None => {
                            let result = ControlResult {
                                state: self.control_state(),
                                sources: Some(
                                    self.available_sources.iter().map(source_info).collect(),
                                ),
                                ..ControlResult::default()
                            };
                            handle.control_reply(&call, Ok(result));
                        }
                        Some(id) => {
                            match self
                                .available_sources
                                .iter()
                                .find(|candidate| candidate.identity() == id)
                                .cloned()
                            {
                                Some(source) => self.add_control_source(handle, call, source),
                                None => handle.control_reply(
                                    &call,
                                    Err(ControlError::new(
                                        codes::NOT_FOUND,
                                        "no source with this id can be added now; list_sources \
                                         gives the ids",
                                    )),
                                ),
                            }
                        }
                    }
                }
            }
        }
    }

    /// Whether the save with `tag` is still queued or being written.
    fn save_in_flight(&self, tag: u64) -> bool {
        let marked = |saves: &[super::ClipSpec]| saves.iter().any(|spec| spec.tag == Some(tag));
        (self.snapshot_save_tag == Some(tag) && self.snapshot_save.is_some())
            || self.pending_snapshot_saves.iter().any(|clip| clip.tag() == Some(tag))
            || self.pending_snapshot_reads.iter().any(|read| marked(&read.saves))
            || self.pending_edit_save_reads.iter().any(|read| marked(&read.saves))
            || self
                .edit_request
                .as_ref()
                .is_some_and(|request| marked(&request.saves))
    }

    /// The files of the save with `tag` are written, or could not be: answer its request.
    pub(super) fn finish_control_save(&mut self, tag: u64, outcome: Result<ExportedWav, Refusal>) {
        let Some(index) = self
            .control
            .waiting
            .iter()
            .position(|(_, wait)| matches!(wait, Wait::Save { tag: waiting } if *waiting == tag))
        else {
            return;
        };
        let (call, _) = self.control.waiting.remove(index);
        let Some(handle) = self.controller.addons().cloned() else {
            return;
        };
        match outcome {
            Ok(file) => {
                let files = saved_files(&file);
                let folder = file
                    .paths
                    .first()
                    .and_then(|path| path.parent())
                    .map(|folder| folder.display().to_string());
                self.message = Language::current().by_addon(&self.message, &call.addon_name);
                let result = ControlResult {
                    state: self.control_state(),
                    folder,
                    files: Some(files),
                    ..ControlResult::default()
                };
                handle.control_reply(&call, Ok(result));
            }
            Err(refusal) => handle.control_reply(&call, Err(refusal.error())),
        }
    }

    /// Why a command that changes things would wait now, or `None`.
    fn control_busy(&self) -> Option<&'static str> {
        if self.gesture.is_some() || self.window_drag.is_some() || self.pan.is_some() {
            Some("a drag in the window")
        } else if self.export.is_some() || self.export_requested {
            Some("a drag-out being written")
        } else if self.snapshot_save.is_some()
            || !self.pending_snapshot_saves.is_empty()
            || !self.pending_snapshot_reads.is_empty()
            || !self.pending_edit_save_reads.is_empty()
            || self
                .edit_request
                .as_ref()
                .is_some_and(|request| !request.saves.is_empty())
        {
            Some("a save being written")
        } else {
            None
        }
    }

    /// A lane named by its letter, which must exist.
    fn control_lane(&self, letter: &str) -> Result<usize, Refusal> {
        Lane::from_letter(&letter.to_ascii_uppercase())
            .map(Lane::index)
            .filter(|&lane| lane < self.lane_count())
            .ok_or_else(|| Refusal::new(codes::NOT_FOUND, format!("there is no lane {letter}")))
    }

    /// What every control reply reports.
    pub(super) fn control_state(&self) -> ControlState {
        // What is held now, which the picture of an open selection or a hidden window is behind.
        let (history, rate) = self
            .newest_history()
            .unwrap_or_else(|_| (self.history_frames.clone(), self.sample_rate));
        let seconds = |frames: u64| {
            if rate == 0 {
                0.0
            } else {
                frames as f64 / f64::from(rate)
            }
        };
        let span = |range: &Range<u64>| FrameSpan {
            start_frame: range.start,
            end_frame: range.end,
            seconds: seconds(range.end.saturating_sub(range.start)),
        };
        let lanes = self
            .controller
            .sources()
            .iter()
            .enumerate()
            .filter_map(|(lane, settings)| {
                let settings = settings.as_ref()?;
                Some(LaneState {
                    lane: lane_name(lane).into(),
                    source: source_info(&settings.source),
                    channels: self
                        .controller
                        .track_channels(lane)
                        .and_then(|channels| u32::try_from(channels).ok()),
                    route: route_name(settings.route).into(),
                    problem: self
                        .controller
                        .source_status(lane)
                        .map(str::to_owned),
                })
            })
            .collect();
        let selection = self.selection.as_ref().map(|range| SelectionState {
            start_frame: range.start,
            end_frame: range.end,
            seconds: seconds(range.end.saturating_sub(range.start)),
            from_seconds_ago: seconds(history.end.saturating_sub(range.start)),
            to_seconds_ago: seconds(history.end.saturating_sub(range.end)),
        });
        let chosen_rows = self
            .selected_rows()
            .unwrap_or_default()
            .iter()
            .filter_map(|&row| {
                let plan = self.lanes.iter().find(|plan| plan.lane == row.lane())?;
                let index = (0..plan.rows()).position(|index| plan.row(index) == row)?;
                Some(RowState {
                    lane: lane_name(row.lane()).into(),
                    row: u32::try_from(index + 1).ok()?,
                    label: self.row_name(row),
                })
            })
            .collect();
        ControlState {
            capturing: !self.controller.is_paused() && self.controller.error().is_none(),
            recording: self.controller.is_recording(),
            problem: self
                .controller
                .error()
                .map(str::to_owned),
            sample_rate: rate,
            lanes,
            history: span(&history),
            selection,
            view: span(&self.visible_frames),
            separate_rows: self.rows_separate(),
            chosen_rows,
            preview_playing: self.preview.is_some(),
            save_folder: self.saved_output.display().to_string(),
            drag_folder: self.output.display().to_string(),
            busy: self.control_busy().map(str::to_owned),
        }
    }
}

fn outside(range: &Range<u64>, history: &Range<u64>) -> Refusal {
    Refusal::new(
        codes::NOT_FOUND,
        format!(
            "frames {}..{} are not all in the audio held, {}..{}",
            range.start, range.end, history.start, history.end
        ),
    )
}

fn route_name(route: ChannelRoute) -> &'static str {
    match route {
        ChannelRoute::Left => "left",
        ChannelRoute::Right => "right",
        ChannelRoute::Center => "center",
        ChannelRoute::Mid => "mid",
        ChannelRoute::Side => "side",
        ChannelRoute::Merged => "merged",
        ChannelRoute::AllChannels => "all",
    }
}

/// A source as `list_sources` and the lanes report it. `id` is the identity settings keep.
fn source_info(source: &CaptureSource) -> SourceInfo {
    let kind = match source {
        CaptureSource::System => "system",
        CaptureSource::DefaultMicrophone => "default-microphone",
        CaptureSource::Microphone { .. } => "microphone",
        CaptureSource::Application { .. } => "application",
        CaptureSource::Sender { .. } => "sender",
        CaptureSource::Addon { .. } => "addon",
    };
    SourceInfo {
        id: source.identity(),
        kind: kind.into(),
        name: source.label(Language::current()).into(),
    }
}

/// Whether an add-on may have files saved in `folder`. Whoever talks to the add-on can have chosen
/// it, and to name a server is to send the recording there.
fn may_save_in(folder: &Path, own: &Path) -> bool {
    let on_a_drive = folder.components().next().is_some_and(|first| {
        matches!(
            first,
            Component::Prefix(prefix)
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        )
    });
    let within_own =
        folder.starts_with(own) && folder.components().all(|part| part != Component::ParentDir);
    on_a_drive || within_own
}

/// Every file a save wrote, read back from its header once it is complete.
fn saved_files(file: &ExportedWav) -> Vec<SavedFile> {
    file.paths
        .iter()
        .enumerate()
        .map(|(index, path)| {
            let positions = path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("json"));
            let header = (!positions).then(|| read_header(path)).flatten();
            SavedFile {
                path: path.display().to_string(),
                kind: if positions { "positions" } else { "wav" }.into(),
                lane: file.lanes.get(index).map(|&lane| lane_name(lane).into()),
                channels: header.as_ref().map(|header| u32::from(header.channels)),
                sample_rate: header.as_ref().map(|header| header.rate),
                frames: header.as_ref().map(|header| header.frames),
            }
        })
        .collect()
}

/// The header of a WAV file, from its first megabyte: the data chunk starts well before.
fn read_header(path: &Path) -> Option<harness::WavHeader> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(1 << 20)
        .read_to_end(&mut bytes)
        .ok()?;
    harness::wav_header(&bytes)
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::{Fades, MeterMode, Preferences, Settings, SourceSettings, flag_keys};
    use super::*;

    #[test]
    fn routes_and_sources_have_the_names_the_contract_lists() {
        let names: Vec<_> = ChannelRoute::ALL.into_iter().map(route_name).collect();
        assert_eq!(
            names,
            ["left", "right", "center", "mid", "side", "merged", "all"]
        );
        let system = source_info(&CaptureSource::System);
        assert_eq!(
            (system.id.as_str(), system.kind.as_str(), system.name.as_str()),
            ("system", "system", "System audio")
        );
        let addon = source_info(&CaptureSource::Addon {
            addon_id: "com.example.test-tone".into(),
            source_id: "main".into(),
            name: "Test tone".into(),
        });
        assert_eq!(addon.id, "addon\tcom.example.test-tone\tmain");
        assert_eq!(addon.kind, "addon");
    }

    const RATE: u32 = 48_000;

    /// A new folder for the files of one test. They go away with it.
    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let name = format!("backtracking-window-{}-{nonce}", std::process::id());
            Self(std::env::temp_dir().join(name))
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The window's state without a window. Its only source is a Sender that nobody runs, so
    /// it opens no audio device. A test that writes files gives it a [`Folder`] for them.
    pub(in crate::ui) fn recorder() -> Recorder {
        recorder_with(|_| {})
    }

    pub(in crate::ui) fn recorder_with(change: impl FnOnce(&mut Settings)) -> Recorder {
        let folder = std::env::temp_dir().join("backtracking-no-preferences");
        let mut settings = Settings {
            // Never the folders of the person who runs the tests.
            output: folder.join("output"),
            saved_output: folder.join("saved"),
            sources: vec![Some(SourceSettings {
                source: CaptureSource::Sender {
                    id: "0".into(),
                    name: "Nobody".into(),
                },
                route: ChannelRoute::Merged,
            })],
            ..Settings::default()
        };
        change(&mut settings);
        let mut recorder = Recorder::new(
            Controller::new().unwrap(),
            Preferences::in_data_root(folder),
            settings,
            false,
        );
        recorder.controller.pause();
        recorder.sync_generation();
        recorder
    }

    /// Holds this many seconds of audio, as if capture had gone on until then.
    pub(in crate::ui) fn hold(recorder: &Recorder, seconds: usize) {
        let audio = vec![0.5; seconds * RATE as usize];
        recorder.controller.load_test_capture(RATE, &audio, 1);
    }

    /// Waits for the audio that a selection holds on to.
    fn freeze(recorder: &mut Recorder) {
        let until = Instant::now() + FREEZE_WITHIN;
        while recorder.edit_request.is_some() && Instant::now() < until {
            recorder.collect_editing();
            thread::sleep(Duration::from_millis(1));
        }
    }

    pub(in crate::ui) fn selected(
        recorder: &mut Recorder,
        action: Action,
    ) -> Result<[u64; 2], &'static str> {
        recorder
            .run_action(action)
            .map_err(|refusal| refusal.code)?;
        freeze(recorder);
        let frozen = recorder.editing.as_ref().expect("frozen audio").frames();
        let selection = recorder.selection.clone().expect("a selection");
        assert!(frozen.start <= selection.start && selection.end <= frozen.end);
        Ok([selection.start, selection.end].map(|frame| frame / u64::from(RATE)))
    }

    #[test]
    fn a_stored_lane_that_cannot_be_read_takes_its_meter_unit_with_it() {
        let sender = |id: &str| {
            Some(SourceSettings {
                source: CaptureSource::Sender {
                    id: id.into(),
                    name: "Nobody".into(),
                },
                route: ChannelRoute::Merged,
            })
        };
        let recorder = recorder_with(|settings| {
            settings.sources = vec![sender("0"), None, sender("1")];
            settings.meter_modes = vec![MeterMode::Dbfs, MeterMode::Vu, MeterMode::Lufs];
        });
        assert_eq!(*recorder.controller.sources(), [sender("0"), sender("1")]);
        assert_eq!(
            recorder.meter_modes[..3],
            [MeterMode::Dbfs, MeterMode::Lufs, MeterMode::Dbfs]
        );
    }

    #[test]
    fn seconds_count_back_from_the_newest_audio_whatever_the_window_shows() {
        let mut recorder = recorder();
        let back = |from, to| Action::SelectBack { from, to };
        let frames = |start: u64, end: u64| {
            Action::SelectFrames(start * u64::from(RATE)..end * u64::from(RATE))
        };
        assert_eq!(
            selected(&mut recorder, back(2.0, 0.0)),
            Err(codes::NO_AUDIO)
        );

        hold(&recorder, 5);
        // What the window drew last. A hidden window seldom draws, so it falls behind.
        recorder.history_frames = 0..5 * u64::from(RATE);
        assert_eq!(selected(&mut recorder, back(2.0, 0.0)), Ok([3, 5]));

        // The selection stays open, and its audio frozen, while capture goes on.
        hold(&recorder, 15);
        assert_eq!(selected(&mut recorder, back(2.0, 0.0)), Ok([13, 15]));
        assert_eq!(recorder.control_state().history.seconds, 15.0);
        hold(&recorder, 18);
        assert_eq!(selected(&mut recorder, frames(16, 18)), Ok([16, 18]));
        assert_eq!(
            selected(&mut recorder, frames(18, 19)),
            Err(codes::NOT_FOUND)
        );

        // More than is held is cut to it, but none of it is not a selection.
        assert_eq!(selected(&mut recorder, back(100.0, 0.0)), Ok([0, 18]));
        assert_eq!(
            selected(&mut recorder, back(100.0, 50.0)),
            Err(codes::NO_AUDIO)
        );
    }

    #[test]
    fn a_drag_out_waits_for_the_frozen_audio_and_writes_that_and_not_what_came_after() {
        let folder = Folder::new();
        let mut recorder = recorder();
        recorder.output = folder.0.clone();
        // The seconds of audio in the one file that the drag-out hands over.
        let dragged = |recorder: &mut Recorder| {
            let job = recorder.export.take().expect("files are being prepared");
            let files = job.worker.join().unwrap().unwrap();
            assert_eq!(files.paths.len(), 1);
            let header = read_header(&files.paths[0]).unwrap();
            assert_eq!((header.rate, header.channels), (RATE, 1));
            header.frames as f32 / RATE as f32
        };
        hold(&recorder, 3);
        recorder.history_frames = 0..3 * u64::from(RATE);
        recorder.update_lanes();
        // The live audio is not written while its own is not there yet.
        recorder.start_export();
        assert!(recorder.export_requested && recorder.export.is_none());
        freeze(&mut recorder);
        assert!(!recorder.export_requested);
        assert_eq!(dragged(&mut recorder), 3.0);

        // The frozen view stays open while more is recorded, and what it held rolls out.
        hold(&recorder, 1);
        recorder.start_export();
        assert_eq!(dragged(&mut recorder), 3.0);
        recorder.selection = Some(2 * u64::from(RATE)..5 * u64::from(RATE) / 2);
        recorder.start_export();
        assert_eq!(dragged(&mut recorder), 0.5);
    }

    #[test]
    fn rows_of_two_lanes_play_without_the_lane_between_them() {
        use super::super::clip::tests::frozen;
        use super::super::{LaneKind, LanePlan, RowSource, WaveformView};
        let mut recorder = recorder();
        let level = |value: f32| {
            backtracking_core::FrozenTrack::from_interleaved(RATE, 2, 0, &[value; 200]).unwrap()
        };
        let row = |lane| RowSource::View(lane, WaveformView::Merged);
        recorder.editing = Some(FrozenEdit {
            audio: frozen([level(0.1), level(0.4), level(0.2)], &[0, 1, 2]),
            bars: Vec::new(),
            retention_seconds: 600.0,
            activity: Vec::new(),
            activity_job: None,
        });
        recorder.lanes = (0..3)
            .map(|lane| LanePlan {
                lane,
                kind: LaneKind::Views(vec![WaveformView::Merged]),
            })
            .collect();
        recorder.separate_rows = true;
        let mut heard = |lanes: &[usize]| {
            recorder.choose_rows(lanes.iter().map(|&lane| row(lane)).collect());
            let preview = recorder.selection_preview(0..100)?;
            let mut first = 0.0;
            preview.render_with(1, |_, [left, _]| first = left);
            Some((first * 10.0).round() as u32)
        };
        assert_eq!(heard(&[0, 1]), Some(5));
        assert_eq!(heard(&[0, 1, 2]), Some(7));
        // A and C, and not B between them.
        assert_eq!(heard(&[0, 2]), Some(3));
    }

    #[test]
    fn everything_held_can_be_selected_and_trimmed_with_the_keyboard() {
        use egui::Key::{ArrowLeft, ArrowRight};
        let (none, shift) = (egui::Modifiers::NONE, egui::Modifiers::SHIFT);
        let mut recorder = recorder();
        recorder.select_all();
        assert_eq!(recorder.selection, None);

        let second = u64::from(RATE);
        let held = 0..10 * second;
        hold(&recorder, 10);
        recorder.history_frames = held.clone();
        recorder.visible_frames = held.clone();
        recorder.update_lanes();
        recorder.fades = Fades::new(second, 9 * second);
        recorder.select_all();
        freeze(&mut recorder);
        assert_eq!(recorder.selection, Some(held));
        assert_eq!(recorder.fades, Fades::NONE);
        assert_eq!(recorder.selection_rows.len(), 1);
        assert_eq!(recorder.selection_whole, [true]);

        // An arrow key moves a flag by a hundredth of what is on show.
        let press = |recorder: &mut Recorder, key, modifiers, times: usize| {
            let event = egui::Event::Key {
                key,
                physical_key: Some(key),
                pressed: true,
                repeat: false,
                modifiers,
            };
            let steps = flag_keys::flag_steps(&vec![event; times], &recorder.hotkeys);
            recorder.step_flags(&steps);
            recorder.selection.clone().unwrap()
        };
        assert_eq!(
            press(&mut recorder, ArrowRight, none, 30),
            3 * second..10 * second
        );
        assert_eq!(
            press(&mut recorder, ArrowLeft, shift, 20),
            3 * second..8 * second
        );
        assert_eq!(
            recorder.flags.as_ref().unwrap().frames,
            3 * second..8 * second
        );
        // A fade stays inside a selection that gets shorter.
        recorder.fades = Fades::new(2 * second, 3 * second);
        press(&mut recorder, ArrowLeft, shift, 10);
        assert_eq!(recorder.fades, Fades::new(2 * second, 2 * second));

        // Zoomed in, the steps are smaller, and the view follows a flag that is out of it.
        recorder.zoom_frames = Some(0..second);
        assert_eq!(
            press(&mut recorder, ArrowLeft, none, 10),
            29 * second / 10..7 * second
        );
        assert_eq!(
            recorder.zoom_frames,
            Some(24 * second / 10..34 * second / 10)
        );
        press(&mut recorder, ArrowRight, none, 10);
        assert_eq!(
            recorder.zoom_frames,
            Some(24 * second / 10..34 * second / 10)
        );

        // Without a selection there is no flag to move.
        recorder.cancel_selection();
        recorder.step_flags(&[]);
        assert_eq!(recorder.selection, None);
    }

    #[test]
    fn a_sideways_swipe_pans_and_leaves_a_press_to_the_waveform() {
        let mut recorder = recorder();
        let second = u64::from(RATE);
        hold(&recorder, 10);
        recorder.history_frames = 0..10 * second;
        recorder.visible_frames = 4 * second..5 * second;
        recorder.zoom_frames = Some(4 * second..5 * second);
        recorder.update_lanes();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(500.0, 200.0));
        recorder.plot_rect = screen;
        let audio = recorder.audio_rect(screen);
        let context = egui::Context::default();
        let wheel = |recorder: &mut Recorder, x: f32, y: f32, modifiers| {
            let events = vec![
                egui::Event::PointerMoved(audio.center()),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: egui::Vec2::new(x, y),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers,
                },
            ];
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let output = context.run_ui(input, |ui| {
                assert!(!recorder.interact_timeline(ui, screen));
            });
            output.drop_without_applying_deltas();
            recorder.zoom_frames.clone()
        };
        let turn = (48.0 / f64::from(audio.width()) * f64::from(RATE)).round() as u64;
        let none = egui::Modifiers::NONE;
        // To the right is towards earlier audio, and the little that it goes up does not zoom.
        let earlier = 4 * second - turn..5 * second - turn;
        assert_eq!(wheel(&mut recorder, 1.0, 0.4, none), Some(earlier));
        let start = 4 * second..5 * second;
        assert_eq!(wheel(&mut recorder, -1.0, 0.0, none), Some(start.clone()));
        let earlier = 4 * second - turn..5 * second - turn;
        assert_eq!(
            wheel(&mut recorder, 0.0, 1.0, egui::Modifiers::SHIFT),
            Some(earlier)
        );
        let zoomed = wheel(&mut recorder, 0.0, 1.0, none).unwrap();
        assert!(zoomed.end - zoomed.start < second);
        // All of it on show has nowhere to go.
        recorder.zoom_frames = None;
        assert_eq!(wheel(&mut recorder, 1.0, 0.0, none), None);
    }

    #[test]
    fn the_window_tells_how_to_export_until_that_was_done_once() {
        let mut recorder = recorder();
        assert_eq!(recorder.empty_text(), "No captured audio");
        hold(&recorder, 5);
        // Nothing was drawn yet, so there is nothing to select.
        assert_eq!(recorder.next_step(), None);
        recorder.history_frames = 0..5 * u64::from(RATE);
        assert_eq!(
            recorder.next_step().as_deref(),
            Some("Hold Ctrl and drag to select, then drag the selection into your DAW.")
        );

        // A selection says what it is for, with the key that plays it.
        let back = Action::SelectBack { from: 2.0, to: 0.0 };
        assert_eq!(selected(&mut recorder, back), Ok([3, 5]));
        assert_eq!(
            recorder.next_step().as_deref(),
            Some("Drag it into your DAW, or press Space to hear it.")
        );
        recorder.gesture = Some(super::super::Gesture::Export { preparing: false });
        assert_eq!(recorder.next_step(), None);
        recorder.gesture = None;

        recorder.note_exported();
        assert_eq!(recorder.next_step(), None);
        recorder.cancel_selection();
        assert_eq!(recorder.next_step(), None);
    }

    #[test]
    fn a_file_released_too_early_is_told_and_another_failure_stays_to_be_read() {
        let mut recorder = recorder();
        let not_ready = "The file was not ready yet. Drag it again.";
        // Back over the window, the user took the drag back.
        for (outside, after) in [(true, not_ready), (false, "")] {
            recorder.message = super::super::preparing_wav().into();
            recorder.end_undropped_drag(outside);
            assert_eq!(recorder.message, after);
        }
        recorder.message = "Could not prepare the WAV: disk full".into();
        recorder.end_undropped_drag(true);
        assert_eq!(recorder.message, "Could not prepare the WAV: disk full");
    }

    #[test]
    fn a_snapshot_asked_for_from_anywhere_waits_for_the_drag_under_way() {
        let folder = Folder::new();
        let mut recorder = recorder();
        recorder.saved_output = folder.0.clone();
        hold(&recorder, 5);
        recorder.gesture = Some(super::super::Gesture::Export { preparing: false });
        recorder.snapshot_asked = true;
        recorder.poll_snapshot_hotkey();
        assert!(recorder.snapshot_asked && recorder.pending_snapshot_reads.is_empty());

        recorder.gesture = None;
        recorder.poll_snapshot_hotkey();
        assert!(!recorder.snapshot_asked);
        // The app ends only once it is written.
        drop(recorder);
        assert_eq!(fs::read_dir(&folder.0).unwrap().count(), 1);
    }

    #[test]
    fn a_view_shows_the_audio_held_whatever_the_window_drew_last() {
        let mut recorder = recorder();
        let second = u64::from(RATE);
        let view = |recorder: &mut Recorder, start: u64, end: u64| {
            recorder
                .run_action(Action::View(start * second..end * second))
                .map_err(|refusal| refusal.code)?;
            Ok(recorder.zoom_frames.clone())
        };
        hold(&recorder, 15);
        // The window has been hidden since then.
        recorder.history_frames = 0..5 * second;
        assert_eq!(
            view(&mut recorder, 13, 15),
            Ok(Some(13 * second..15 * second))
        );
        assert_eq!(
            view(&mut recorder, 14, 20),
            Ok(Some(14 * second..15 * second))
        );
        assert_eq!(view(&mut recorder, 15, 20), Err(codes::NOT_FOUND));

        // The frames of the selection just made can be shown, but only from its frozen copy.
        let back = Action::SelectBack { from: 2.0, to: 0.0 };
        assert_eq!(selected(&mut recorder, back), Ok([13, 15]));
        hold(&recorder, 18);
        assert_eq!(
            view(&mut recorder, 13, 15),
            Ok(Some(13 * second..15 * second))
        );
        assert_eq!(view(&mut recorder, 16, 18), Err(codes::NOT_FOUND));
    }

    #[test]
    fn an_addon_saves_on_a_drive_or_where_save_does() {
        let own = Path::new(r"\\nas\audio");
        for folder in [
            r"D:\Clips",
            "D:/Clips",
            r"\\?\D:\Clips",
            r"\\nas\audio",
            r"\\nas\audio\takes",
        ] {
            assert!(may_save_in(Path::new(folder), own), "{folder}");
        }
        for folder in [
            r"\\server\share\takes",
            "//server/share/takes",
            r"\\?\UNC\server\share",
            r"\\.\pipe\takes",
            r"\\nas\audiobooks",
            r"\\nas\audio\..\..\private",
            "/takes",
        ] {
            assert!(!may_save_in(Path::new(folder), own), "{folder}");
        }
    }

    #[test]
    fn a_refusal_keeps_its_code_and_reads_as_its_message() {
        let refusal = Refusal::new(codes::NO_AUDIO, "no audio yet");
        assert_eq!(String::from(refusal.clone()), "no audio yet");
        assert_eq!(refusal.error().code, "no_audio");
    }
}
