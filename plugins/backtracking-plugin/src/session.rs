use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(test)]
use backtracking_core::Snapshot;
use backtracking_core::{
    AutoResumeDelay, Capture, CaptureState, DurationChoice, Fades, FrozenTrack, MeterReadings,
    PreviewSlot, SenderEndpoint, TimedAudioQueue, WavExportProfile, WaveformView, capture_clock_ns,
};

use crate::settings::{CaptureInput, MeterMode, SessionSettings, SettingsStore, WaveformLayout};
use crate::surround::{WideLayout, WideRow, WideSave};

pub(crate) const WAVEFORM_BINS: usize = 512;

/// The capture thread's wait between passes while audio or commands keep arriving.
const ACTIVE_WAIT: Duration = Duration::from_millis(4);
/// Its wait while the host is not processing and nothing else is pending. The
/// editor wakes it directly; a Sender connection or a snapshot request from the
/// desktop app is noticed within this time.
const IDLE_WAIT: Duration = Duration::from_millis(50);
/// Stay on the short wait this long after the last work. Host blocks can be
/// nearly 200 ms apart (8192 frames at 44.1 kHz) without the host having stopped.
const ACTIVE_HOLD: Duration = Duration::from_millis(250);

/// Chooses how long the capture thread waits before it looks for work again.
struct Pace {
    last_work: Option<Instant>,
}

impl Pace {
    fn starting_at(now: Instant) -> Self {
        // A new worker usually means the host is about to process.
        Self { last_work: Some(now) }
    }

    fn wait(&mut self, had_work: bool, now: Instant) -> Duration {
        if had_work {
            self.last_work = Some(now);
        }
        if self
            .last_work
            .is_some_and(|last| now.saturating_duration_since(last) < ACTIVE_HOLD)
        {
            ACTIVE_WAIT
        } else {
            IDLE_WAIT
        }
    }
}

/// Frames and packet slots of the queue between the audio callback and the
/// capture thread. Two seconds of audio absorb cold allocation and snapshot work,
/// and the slots cover an eighth of a second of single-frame blocks, which is more
/// than twice `IDLE_WAIT`.
fn queue_capacity(rate: u32, max_buffer: u32) -> (usize, usize) {
    let block_capacity = (max_buffer as usize).saturating_mul(2).min(rate as usize);
    let frames = (rate as usize)
        .saturating_mul(2)
        .max(block_capacity)
        .max(4096)
        .next_power_of_two();
    (frames, frames.div_ceil(16).clamp(4096, 65_536))
}

#[derive(Clone)]
pub(crate) struct WaveformPeaks {
    pub(crate) minimum: Vec<f32>,
    pub(crate) maximum: Vec<f32>,
}

impl Default for WaveformPeaks {
    fn default() -> Self {
        Self {
            minimum: vec![0.0; WAVEFORM_BINS],
            maximum: vec![0.0; WAVEFORM_BINS],
        }
    }
}

pub(crate) fn waveform_views(layout: WaveformLayout, channels: usize) -> &'static [WaveformView] {
    if channels > 2 || (layout == WaveformLayout::Stereo && channels == 2) {
        &[WaveformView::Left, WaveformView::Right]
    } else {
        &[WaveformView::Merged]
    }
}

#[derive(Clone, Default)]
pub(crate) struct WaveformTimeline {
    pub(crate) epoch: u64,
    pub(crate) frames: Range<u64>,
    pub(crate) sample_rate: u32,
    pub(crate) channels: usize,
    pub(crate) wide: Option<WideLayout>,
    pub(crate) b_channels: Option<usize>,
    pub(crate) bar_markers: Vec<u64>,
    /// The history memory holds at the capture's width, in seconds.
    pub(crate) retention_seconds: f64,
}

#[derive(Clone)]
pub(crate) struct EditingSnapshot {
    pub(crate) token: u64,
    pub(crate) timeline: Arc<WaveformTimeline>,
    /// The lanes of one frozen view. They share the capture's pages.
    pub(crate) snapshots: Arc<[FrozenTrack]>,
}

#[derive(Default)]
struct PublishedState {
    epoch: u64,
    paused: bool,
    recording: bool,
    input_expires_at: Option<Instant>,
    meter: MeterReadings,
    sidechain: bool,
    host_track_name: Option<String>,
    /// When the last clear can no longer be undone.
    undo_clear_until: Option<Instant>,
    editing: Option<EditingSnapshot>,
    editing_pending: bool,
}

enum EditorAction {
    Begin,
    /// The selection and the fades at its flags.
    Selection(Option<Range<u64>>, Fades),
    End(bool),
    Cancel,
    Gesture(bool),
}

struct EditorCommand {
    epoch: u64,
    token: u64,
    action: EditorAction,
}

impl WaveformTimeline {
    pub(crate) fn duration(&self) -> f32 {
        (self.frames.end - self.frames.start) as f32 / self.sample_rate.max(1) as f32
    }
}

struct Consumer {
    queue: Arc<TimedAudioQueue>,
    capture: Capture,
    scratch: Vec<f32>,
    routed: Vec<f32>,
    bars: Vec<usize>,
    sample_rate: u32,
    wide: Option<WideLayout>,
    main_channels: usize,
    sidechain_channels: usize,
    input: CaptureInput,
    waveform: WaveformCache,
    last_input: Option<Instant>,
    input_timeout: Duration,
}

#[derive(Default)]
struct WaveformCache {
    revision: Option<u64>,
    layout: WaveformLayout,
    range: Range<u64>,
    peaks: [WaveformPeaks; 2],
    /// The rows of a capture wider than stereo, read only for the rows on screen.
    rows: RowCache,
}

#[derive(Default)]
struct RowCache {
    revision: Option<u64>,
    rows: Vec<WideRow>,
    range: Range<u64>,
    bins: usize,
    peaks: Vec<WaveformPeaks>,
}

pub(crate) struct ExportSnapshots {
    pub(crate) epoch: u64,
    pub(crate) tracks: Arc<[FrozenTrack]>,
    pub(crate) mask: u32,
    /// The speaker layout of a main input wider than stereo in `tracks`.
    pub(crate) wide: Option<WideLayout>,
}

impl Consumer {
    fn wav_mask(&self) -> u32 {
        self.shown_wide().map_or(0, |wide| wide.mask)
    }

    /// The layout of the main input when it is wider than stereo and being captured.
    fn shown_wide(&self) -> Option<&WideLayout> {
        self.wide
            .as_ref()
            .filter(|_| self.input != CaptureInput::Sidechain)
    }

    fn timeline(&self, epoch: u64) -> WaveformTimeline {
        let frames = self.capture.frame_range();
        WaveformTimeline {
            epoch,
            bar_markers: self.capture.bar_markers(frames.clone()),
            frames,
            sample_rate: self.sample_rate,
            channels: self.capture.track_channels(0).unwrap_or(1),
            wide: self.shown_wide().cloned(),
            b_channels: self.capture.track_channels(1),
            retention_seconds: self.capture.effective_retention_seconds(),
        }
    }

    /// Peaks for `rows` of a capture wider than stereo over `range`.
    fn rows(
        &mut self,
        rows: &[WideRow],
        range: Range<u64>,
        bins: usize,
        peaks: &mut Vec<WaveformPeaks>,
    ) {
        let cache = &mut self.waveform.rows;
        let revision = self.capture.revision();
        if cache.revision != Some(revision)
            || cache.rows != rows
            || cache.range != range
            || cache.bins != bins
        {
            cache.peaks.resize_with(rows.len(), WaveformPeaks::default);
            for (row, trace) in rows.iter().zip(&mut cache.peaks) {
                trace.minimum.resize(bins, 0.0);
                trace.maximum.resize(bins, 0.0);
                let (minimum, maximum) = (&mut trace.minimum, &mut trace.maximum);
                match (*row, &self.wide) {
                    (WideRow::Pair(side), Some(wide)) => {
                        self.capture.track_pair_waveform_range(
                            0,
                            &wide.group,
                            side,
                            range.clone(),
                            minimum,
                            maximum,
                        );
                    }
                    (WideRow::Channel(channel), _) => {
                        self.capture.track_channel_waveform_range(
                            0,
                            channel,
                            range.clone(),
                            minimum,
                            maximum,
                        );
                    }
                    (WideRow::Sidechain, _) => {
                        self.capture.track_waveform_range(
                            1,
                            WaveformView::Merged,
                            range.clone(),
                            minimum,
                            maximum,
                        );
                    }
                    (WideRow::Pair(_), None) => {
                        minimum.fill(0.0);
                        maximum.fill(0.0);
                    }
                }
            }
            cache.revision = Some(revision);
            cache.rows.clear();
            cache.rows.extend_from_slice(rows);
            cache.range = range;
            cache.bins = bins;
        }
        peaks.clone_from(&cache.peaks);
    }

    fn has_fresh_input(&self) -> bool {
        self.last_input
            .is_some_and(|last| last.elapsed() < self.input_timeout)
    }

    fn discard(&mut self) {
        self.queue.discard_pending(&mut self.scratch);
    }

    fn capture_for(&self, input: CaptureInput, retention: DurationChoice) -> Option<Capture> {
        let main = self.main_channels;
        let sidechain = self.sidechain_channels;
        let (a, b) = match input {
            CaptureInput::Main => (main, None),
            CaptureInput::Sidechain => (sidechain, None),
            CaptureInput::Both => (main, Some(sidechain)),
        };
        Capture::new_tracks(self.sample_rate, a, b, retention).ok()
    }

    fn drain(&mut self, max_blocks: usize) {
        let mut received_input = false;
        for _ in 0..max_blocks.min(self.queue.pending_packets()) {
            let Some((packet, tags)) = self.queue.pop_tagged(&mut self.scratch) else {
                break;
            };
            received_input = true;
            fill_bar_offsets(&mut self.bars, packet.frames, tags);
            let samples = route_block(
                &self.scratch,
                self.main_channels,
                self.sidechain_channels,
                self.input,
                &mut self.routed,
            );
            let _ = self
                .capture
                .push_interleaved_with_markers(samples, &self.bars);
        }
        if received_input {
            self.last_input = Some(Instant::now());
        }
    }

    fn waveform(
        &mut self,
        layout: WaveformLayout,
        range: Range<u64>,
        bins: usize,
        peaks: &mut [WaveformPeaks; 2],
    ) {
        let cache = &mut self.waveform;
        let revision = self.capture.revision();
        if cache.revision != Some(revision) || cache.layout != layout || cache.range != range
            || cache.peaks[0].minimum.len() != bins
        {
            let a = self.capture.track_channels(0).unwrap_or(1);
            let dual = self.capture.track_channels(1).is_some();
            let views = waveform_views(layout, a);
            for (index, trace) in cache.peaks.iter_mut().enumerate() {
                trace.minimum.resize(bins, 0.0);
                trace.maximum.resize(bins, 0.0);
                let route = if dual {
                    Some((index, WaveformView::Merged))
                } else {
                    views.get(index).map(|&view| (0, view))
                };
                if let Some((lane, view)) = route {
                    if lane == 0 && a > 2 {
                        self.wide
                            .as_ref()
                            .unwrap()
                            .peaks(view, trace, |group, side, lo, hi| {
                                self.capture.track_pair_waveform_range(
                                    0,
                                    group,
                                    side,
                                    range.clone(),
                                    lo,
                                    hi,
                                );
                            });
                    } else {
                        self.capture.track_waveform_range(
                            lane,
                            view,
                            range.clone(),
                            &mut trace.minimum,
                            &mut trace.maximum,
                        );
                    }
                } else {
                    trace.minimum.fill(0.0);
                    trace.maximum.fill(0.0);
                }
            }
            cache.revision = Some(revision);
            cache.layout = layout;
            cache.range = range;
        }
        for (peaks, cached) in peaks.iter_mut().zip(&cache.peaks) {
            peaks.minimum.clone_from(&cached.minimum);
            peaks.maximum.clone_from(&cached.maximum);
        }
    }
}

fn route_block<'a>(
    samples: &'a [f32],
    main: usize,
    sidechain: usize,
    input: CaptureInput,
    routed: &'a mut Vec<f32>,
) -> &'a [f32] {
    if sidechain == 0 || input == CaptureInput::Both {
        return samples;
    }
    let route = if input == CaptureInput::Main { 0..main } else { main..main + sidechain };
    routed.clear();
    for frame in samples.chunks_exact(main + sidechain) {
        routed.extend_from_slice(&frame[route.clone()]);
    }
    routed
}

fn fill_bar_offsets<T>(offsets: &mut Vec<T>, frames: usize, tags: [u64; 2])
where
    T: TryFrom<usize>,
{
    offsets.clear();
    let mut frame = f64::from_bits(tags[0]);
    let interval = f64::from_bits(tags[1]);
    if !interval.is_finite() || interval < 1. {
        return;
    }
    while frame.round() < frames as f64 {
        if let Ok(offset) = T::try_from(frame.round() as usize) {
            offsets.push(offset);
        }
        frame += interval;
    }
}

struct State {
    retention: DurationChoice,
    idle_resume: AutoResumeDelay,
    consumer: Option<Consumer>,
    timeline_epoch: u64,
    paused: bool,
    gesture_active: bool,
    selection: Option<Range<u64>>,
    /// The fades of `selection`, which a snapshot of it is written with.
    fades: Fades,
    editing: Option<EditingSnapshot>,
    editing_pending: bool,
    edit_serial: u64,
    host_track_name: Option<String>,
    last_interaction: Instant,
}

pub(crate) struct Session {
    settings: SettingsStore,
    continuous_processing_requested: Arc<AtomicBool>,
    state: Mutex<State>,
    published: Mutex<PublishedState>,
    editor_commands: mpsc::Sender<EditorCommand>,
    editor_requests: Mutex<mpsc::Receiver<EditorCommand>>,
    edit_requested: AtomicBool,
    edit_token: AtomicU64,
    snapshot_commands: mpsc::Sender<u64>,
    snapshot_requests: Mutex<mpsc::Receiver<u64>>,
    accepting: AtomicBool,
    writer_active: AtomicBool,
    dropped_frames: AtomicUsize,
    snapshot_result: Arc<Mutex<Option<SnapshotResult>>>,
    /// Writes the snapshots a shortcut or the desktop app asks for, from the first one on. It
    /// belongs to the session, so a new stream format does not wait for a save.
    snapshot_writer: Mutex<Option<SnapshotWriter>>,
    /// Bits of the tempo the host last reported, or zero while it has reported none.
    host_tempo: AtomicU64,
    /// The running capture thread, so the editor can end its wait early. Never
    /// touched from the audio callback.
    consumer_thread: Mutex<Option<thread::Thread>>,
    /// The selection the editor is playing. The audio callback mixes it into the output.
    pub(crate) preview: PreviewSlot,
    /// Whether the editor's window is open. Unset in a session that has no editor.
    editor_open: OnceLock<EditorOpen>,
}

type EditorOpen = Arc<dyn Fn() -> bool + Send + Sync>;
type SnapshotResult = (u64, Range<u64>, Result<Vec<PathBuf>, String>);

struct SnapshotWriter {
    jobs: SyncSender<SnapshotJob>,
    thread: JoinHandle<()>,
}

impl Drop for Session {
    /// Waits for the snapshots still being written. The host may quit, or unload the plug-in's
    /// code, once its last instance is gone.
    fn drop(&mut self) {
        let writer = self.snapshot_writer.get_mut().unwrap_or_else(|error| error.into_inner());
        if let Some(SnapshotWriter { jobs, thread }) = writer.take() {
            drop(jobs);
            let _ = thread.join();
        }
    }
}

/// Previews hold the gate every Backtracking recorder on this computer reads, so that one
/// recording System playback records silence instead. Tests use a gate of their own, so they
/// never silence a Backtracking that is recording here.
fn preview_slot() -> PreviewSlot {
    #[cfg(test)]
    return PreviewSlot::with_gate(Box::leak(Box::new(backtracking_core::PreviewGate::local())));
    #[cfg(not(test))]
    PreviewSlot::new()
}

impl Session {
    pub(crate) fn new(settings: SettingsStore) -> Self {
        let continuous_processing_requested = settings.continuous_processing_signal();
        let (retention, idle_resume) = {
            let settings = settings.lock();
            continuous_processing_requested.store(settings.requires_continuous_processing(), Ordering::Release);
            (settings.retention, settings.idle_resume)
        };
        let (editor_commands, editor_requests) = mpsc::channel();
        let (snapshot_commands, snapshot_requests) = mpsc::channel();
        Self {
            settings,
            continuous_processing_requested,
            state: Mutex::new(State {
                retention,
                idle_resume,
                consumer: None,
                timeline_epoch: 0,
                paused: false,
                gesture_active: false,
                selection: None,
                fades: Fades::NONE,
                editing: None,
                editing_pending: false,
                edit_serial: 0,
                host_track_name: None,
                last_interaction: Instant::now(),
            }),
            published: Mutex::new(PublishedState::default()),
            editor_commands,
            editor_requests: Mutex::new(editor_requests),
            edit_requested: AtomicBool::new(false),
            edit_token: AtomicU64::new(0),
            snapshot_commands,
            snapshot_requests: Mutex::new(snapshot_requests),
            accepting: AtomicBool::new(false),
            writer_active: AtomicBool::new(false),
            dropped_frames: AtomicUsize::new(0),
            snapshot_result: Arc::new(Mutex::new(None)),
            snapshot_writer: Mutex::new(None),
            host_tempo: AtomicU64::new(0),
            consumer_thread: Mutex::new(None),
            preview: preview_slot(),
            editor_open: OnceLock::new(),
        }
    }

    /// Lets the session ask whether the editor's window is open.
    pub(crate) fn set_editor_open(&self, open: EditorOpen) {
        let _ = self.editor_open.set(open);
    }

    /// Whether the editor's window has closed. The host does not tell the editor when that happens.
    fn editor_closed(&self) -> bool {
        self.editor_open.get().is_some_and(|open| !open())
    }

    /// Stops a preview whose editor has closed, as nothing would show it or stop it.
    fn stop_unseen_preview(&self) {
        if self.preview.is_occupied() && self.editor_closed() {
            self.preview.stop();
        }
    }

    /// Hands a snapshot to the thread that writes them, which the first one starts.
    fn queue_snapshot(&self, job: SnapshotJob) {
        let (epoch, range) = (job.epoch, job.range.clone());
        let mut writer = self.snapshot_writer.lock().unwrap_or_else(|error| error.into_inner());
        let start = || {
            let (jobs, incoming) = mpsc::sync_channel::<SnapshotJob>(2);
            let result = self.snapshot_result.clone();
            let thread = thread::Builder::new()
                .name("backtracking-shortcut-save".to_owned())
                .spawn(move || {
                    for job in incoming {
                        *result.lock().unwrap_or_else(|error| error.into_inner()) =
                            Some(job.write());
                    }
                })?;
            Ok(SnapshotWriter { jobs, thread })
        };
        if writer.is_none() {
            match start() {
                Ok(started) => *writer = Some(started),
                Err(error) => return self.report_snapshot(epoch, range, error),
            }
        }
        let Some(SnapshotWriter { jobs, .. }) = &*writer else { return };
        if let Err(error) = jobs.try_send(job) {
            self.report_snapshot(epoch, range, match error {
                TrySendError::Full(_) => std::io::Error::other(crate::tr(
                    "Other snapshots are still being saved",
                )),
                TrySendError::Disconnected(_) => std::io::Error::other(crate::tr("Saving has stopped")),
            });
        }
    }

    fn report_snapshot(&self, epoch: u64, range: Range<u64>, error: std::io::Error) {
        *self.snapshot_result.lock().unwrap_or_else(|error| error.into_inner()) =
            Some((epoch, range, Err(error.to_string())));
    }

    /// Ends the capture thread's wait so it acts on a command now. For the
    /// editor and other non-realtime callers only: it takes a lock and may make
    /// a system call.
    fn wake_consumer(&self) {
        if let Some(thread) = &*self.consumer_thread.lock().unwrap_or_else(|error| error.into_inner()) {
            thread.unpark();
        }
    }

    fn set_consumer_thread(&self, thread: thread::Thread) {
        *self.consumer_thread.lock().unwrap_or_else(|error| error.into_inner()) = Some(thread);
    }

    /// Forgets `thread` unless a newer worker has already replaced it.
    fn clear_consumer_thread(&self, thread: &thread::Thread) {
        let mut current = self.consumer_thread.lock().unwrap_or_else(|error| error.into_inner());
        if current.as_ref().is_some_and(|current| current.id() == thread.id()) {
            *current = None;
        }
    }

    /// Called from the audio callback: one atomic store, no lock and no allocation.
    pub(crate) fn set_host_tempo(&self, tempo: Option<f64>) {
        let tempo = tempo.filter(|tempo| tempo.is_finite() && *tempo > 0.0);
        self.host_tempo.store(tempo.map_or(0, f64::to_bits), Ordering::Relaxed);
    }

    /// The tempo the host is playing at, in beats per minute. Exported files are named after it.
    pub(crate) fn host_tempo(&self) -> Option<f64> {
        match self.host_tempo.load(Ordering::Relaxed) {
            0 => None,
            bits => Some(f64::from_bits(bits)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn published(&self) -> MutexGuard<'_, PublishedState> {
        self.published.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn publish(&self, state: &State) {
        let consumer = state.consumer.as_ref();
        let fresh = consumer.is_some_and(Consumer::has_fresh_input);
        let mut published = self.published();
        published.epoch = state.timeline_epoch;
        published.paused = state.paused;
        published.recording = !state.paused && fresh
            && consumer.is_some_and(|consumer| consumer.capture.state() == CaptureState::Recording);
        published.input_expires_at = consumer.and_then(|consumer|
            consumer.last_input.map(|last| last + consumer.input_timeout));
        published.meter = consumer.filter(|_| !state.paused && fresh)
            .map_or_else(MeterReadings::default, |consumer| consumer.capture.meter_readings());
        published.sidechain = consumer.is_some_and(|consumer| consumer.sidechain_channels != 0);
        published.host_track_name.clone_from(&state.host_track_name);
        let now = Instant::now();
        published.undo_clear_until = consumer
            .and_then(|consumer| consumer.capture.undo_clear_left(now))
            .map(|left| now + left);
        let previous_editing = std::mem::replace(&mut published.editing, state.editing.clone());
        published.editing_pending = state.editing_pending;
        drop(published);
        // Releasing the last large snapshot must never hold the metadata lock.
        drop(previous_editing);
    }

    pub(crate) fn editing_snapshot(&self) -> Option<EditingSnapshot> {
        if !self.edit_requested.load(Ordering::Acquire) { return None; }
        let token = self.edit_token.load(Ordering::Acquire);
        self.published().editing.as_ref().filter(|edit| edit.token == token).cloned()
    }

    pub(crate) fn editing_pending(&self) -> bool {
        self.edit_requested.load(Ordering::Acquire) && self.editing_snapshot().is_none()
    }

    pub(crate) fn settings(&self) -> SessionSettings {
        self.settings.lock().clone()
    }

    /// Host continuation request; the local capture gate uses its own setting.
    pub(crate) fn continuous_processing_requested(&self) -> bool {
        self.continuous_processing_requested.load(Ordering::Acquire)
    }

    pub(crate) fn set_output_dir(&self, output_dir: PathBuf) {
        self.settings.lock().output_dir = output_dir;
    }

    pub(crate) fn set_saved_dir(&self, saved_dir: PathBuf) {
        self.settings.lock().saved_dir = saved_dir;
    }

    pub(crate) fn set_panel_transparency(&self, panel_transparency: u8) {
        self.settings.lock().panel_transparency = panel_transparency;
    }

    pub(crate) fn set_accent(&self, accent: [u8; 3]) {
        self.settings.lock().accent = accent;
    }

    pub(crate) fn set_meter_mode(&self, meter_mode: MeterMode) {
        self.settings.lock().meter_mode = meter_mode;
    }

    pub(crate) fn set_wav_export(&self, profile: WavExportProfile, force_mono: bool) {
        let mut settings = self.settings.lock();
        settings.wav_profile = profile;
        settings.force_mono = force_mono;
    }

    pub(crate) fn set_show_waveform_only(&self, show_waveform_only: bool) {
        self.settings.lock().show_waveform_only = show_waveform_only;
    }

    pub(crate) fn set_waveform_layout(&self, layout: WaveformLayout) {
        self.settings.lock().waveform_layout = layout;
    }

    pub(crate) fn update_editor_settings(&self, mut settings: SessionSettings) {
        {
            let mut current = self.settings.lock();
            settings.sender_id = current.sender_id.clone();
            *current = settings;
            self.continuous_processing_requested.store(current.requires_continuous_processing(), Ordering::Release);
        }
        self.wake_consumer();
    }

    pub(crate) fn sidechain_available(&self) -> bool {
        self.published().sidechain
    }

    pub(crate) fn host_track_name(&self) -> Option<String> {
        self.published().host_track_name.clone()
    }

    pub(crate) fn set_host_track_name(&self, name: Option<&str>) {
        let mut state = self.lock();
        state.host_track_name = name.filter(|value| !value.trim().is_empty()).map(str::to_owned);
        self.publish(&state);
    }

    pub(crate) fn set_retention(&self, retention: DurationChoice) {
        self.settings.lock().retention = retention;
        self.wake_consumer();
    }

    pub(crate) fn set_idle_resume(&self, idle_resume: AutoResumeDelay) {
        self.settings.lock().idle_resume = idle_resume;
        self.apply_capture_settings(&mut self.lock());
    }

    fn apply_capture_settings(&self, state: &mut State) {
        let (retention, idle_resume, capture_input, retain_silence) = {
            let settings = self.settings.lock();
            self.continuous_processing_requested.store(settings.requires_continuous_processing(), Ordering::Release);
            (
                settings.retention,
                settings.idle_resume,
                settings.capture_input,
                settings.retain_silence,
            )
        };
        if let Some(consumer) = &mut state.consumer {
            let input = if consumer.sidechain_channels == 0 {
                CaptureInput::Main
            } else {
                capture_input
            };
            if input != consumer.input
                && let Some(mut capture) = consumer.capture_for(input, retention)
            {
                consumer.discard();
                if state.paused {
                    capture.pause();
                }
                consumer.capture = capture;
                consumer.input = input;
                consumer.waveform = WaveformCache::default();
                state.timeline_epoch = state.timeline_epoch.wrapping_add(1);
                state.gesture_active = false;
                state.selection = None;
                state.editing = None;
                state.editing_pending = false;
                self.edit_requested.store(false, Ordering::Release);
            }
        }
        if retention != state.retention {
            state.retention = retention;
            if let Some(consumer) = &mut state.consumer {
                consumer.capture.set_retention(retention);
            }
        }
        if state.consumer.as_ref()
            .is_some_and(|consumer| consumer.capture.retain_silence() != retain_silence)
        {
            // Pin pending edits before draining queued audio under the old mode.
            self.apply_editor_commands(state);
            self.pin_editing_material(state);
            let consumer = state.consumer.as_mut().unwrap();
            if !state.paused && self.accepting.load(Ordering::SeqCst) {
                consumer.drain(usize::MAX);
            } else {
                consumer.discard();
            }
            consumer.capture.set_retain_silence(retain_silence);
        }
        if idle_resume != state.idle_resume {
            state.idle_resume = idle_resume;
            state.last_interaction = Instant::now();
        }
    }

    pub(crate) fn pause(&self) {
        let mut state = self.lock();
        self.pause_locked(&mut state);
        self.publish(&state);
    }

    fn pause_locked(&self, state: &mut State) {
        state.last_interaction = Instant::now();
        if state.paused {
            return;
        }
        let was_accepting = self.accepting.swap(false, Ordering::SeqCst);
        if let Some(consumer) = &mut state.consumer {
            if was_accepting {
                // Bring the snapshot up to date with audio already published by the producer.
                consumer.drain(usize::MAX);
            } else {
                consumer.discard();
            }
            consumer.capture.pause();
        }
        state.paused = true;
    }

    pub(crate) fn resume(&self) {
        {
            let mut state = self.lock();
            Self::resume_locked(&mut state);
            self.publish(&state);
        }
        // The capture thread re-arms the audio callback.
        self.wake_consumer();
    }

    /// Empties the capture. For a while [`Self::undo_clear`] brings the audio back.
    pub(crate) fn clear(&self) {
        self.edit_requested.store(false, Ordering::Release);
        let mut state = self.lock();
        state.last_interaction = Instant::now();
        state.timeline_epoch = state.timeline_epoch.wrapping_add(1);
        state.gesture_active = false;
        self.accepting.store(false, Ordering::SeqCst);
        if let Some(consumer) = &mut state.consumer {
            // Discard audio published before the clear. The worker re-arms only after any
            // in-flight producer has also finished and its remaining frames are discarded.
            consumer.discard();
            consumer.capture.clear_with_undo();
            consumer.last_input = None;
        }
        state.selection = None;
        state.editing = None;
        state.editing_pending = false;
        self.publish(&state);
        drop(state);
        // The capture thread re-arms the audio callback.
        self.wake_consumer();
    }

    pub(crate) fn can_undo_clear(&self) -> bool {
        self.published()
            .undo_clear_until
            .is_some_and(|until| Instant::now() < until)
    }

    /// Brings back what the last clear took away, before all that was recorded since. A
    /// selection made in the meantime stays valid.
    pub(crate) fn undo_clear(&self) {
        let mut state = self.lock();
        state.last_interaction = Instant::now();
        if let Some(consumer) = &mut state.consumer {
            consumer.capture.undo_clear();
        }
        self.publish(&state);
    }

    fn resume_locked(state: &mut State) {
        if let Some(consumer) = &mut state.consumer {
            consumer.capture.resume();
        }
        state.paused = false;
        state.last_interaction = Instant::now();
    }

    pub(crate) fn mark_interaction(&self) {
        if let Ok(mut state) = self.state.try_lock() {
            state.last_interaction = Instant::now();
        }
    }

    pub(crate) fn set_gesture_active(&self, active: bool) {
        self.queue_editor_action(EditorAction::Gesture(active));
    }

    pub(crate) fn begin_waveform_gesture(&self) {
        if !self.edit_requested.swap(true, Ordering::AcqRel) {
            self.edit_token.fetch_add(1, Ordering::AcqRel);
        }
        self.queue_editor_action(EditorAction::Begin);
    }

    pub(crate) fn set_snapshot_selection(&self, selection: Option<Range<u64>>) {
        self.set_snapshot_edit(selection, Fades::NONE);
    }

    /// The selection a snapshot takes and the fades it is written with.
    pub(crate) fn set_snapshot_edit(&self, selection: Option<Range<u64>>, fades: Fades) {
        let selection = selection.filter(|range| !range.is_empty());
        let fades = if selection.is_some() { fades } else { Fades::NONE };
        self.queue_editor_action(EditorAction::Selection(selection, fades));
    }

    pub(crate) fn end_waveform_gesture(&self, keep_selection: bool) {
        if !keep_selection {
            self.edit_requested.store(false, Ordering::Release);
        }
        self.queue_editor_action(EditorAction::End(keep_selection));
    }

    pub(crate) fn cancel_waveform_selection(&self) {
        self.edit_requested.store(false, Ordering::Release);
        self.queue_editor_action(EditorAction::Cancel);
    }

    fn queue_editor_action(&self, action: EditorAction) {
        let _ = self.editor_commands.send(EditorCommand {
            epoch: self.published().epoch,
            token: self.edit_token.load(Ordering::Acquire),
            action,
        });
        self.wake_consumer();
    }

    fn apply_editor_commands(&self, state: &mut State) {
        let requests = self.editor_requests.lock().unwrap_or_else(|error| error.into_inner());
        for command in requests.try_iter() {
            if command.epoch != state.timeline_epoch { continue; }
            if !matches!(command.action, EditorAction::Begin | EditorAction::Gesture(_))
                && command.token != state.edit_serial { continue; }
            match command.action {
                EditorAction::Begin => {
                    state.gesture_active = true;
                    if state.edit_serial != command.token {
                        state.edit_serial = command.token;
                        state.editing = None;
                        state.editing_pending = true;
                        state.selection = None;
                    }
                }
                EditorAction::Selection(selection, fades) => {
                    state.selection = selection;
                    state.fades = fades;
                }
                EditorAction::End(keep) => {
                    state.gesture_active = false;
                    if !keep {
                        state.selection = None;
                        state.editing = None;
                        state.editing_pending = false;
                    }
                }
                EditorAction::Cancel => {
                    state.gesture_active = false;
                    state.selection = None;
                    state.editing = None;
                    state.editing_pending = false;
                }
                EditorAction::Gesture(active) => state.gesture_active = active,
            }
            state.last_interaction = Instant::now();
        }
    }

    pub(crate) fn timeline_epoch(&self) -> u64 {
        self.published().epoch
    }

    #[cfg(test)]
    fn positioned_snapshots(&self, live: bool) -> Option<(u64, Arc<[FrozenTrack]>)> {
        self.export_snapshots(live).map(|s| (s.epoch, s.tracks))
    }

    pub(crate) fn export_snapshots(&self, live: bool) -> Option<ExportSnapshots> {
        if !live && self.edit_requested.load(Ordering::Acquire) {
            let editing = self.editing_snapshot()?;
            return Some(ExportSnapshots {
                epoch: editing.timeline.epoch,
                tracks: editing.snapshots,
                mask: editing.timeline.wide.as_ref().map_or(0, |w| w.mask),
                wide: editing.timeline.wide.clone(),
            });
        }
        let mut state = self.lock();
        let recording = live && !state.paused && self.accepting.load(Ordering::SeqCst);
        let epoch = state.timeline_epoch;
        let consumer = state.consumer.as_mut()?;
        if recording {
            consumer.drain(usize::MAX);
        }
        Some(ExportSnapshots {
            epoch,
            tracks: track_snapshots(&consumer.capture).into(),
            mask: consumer.wav_mask(),
            wide: consumer.shown_wide().cloned(),
        })
    }

    #[cfg(test)]
    fn positioned_snapshot(&self, live: bool) -> Option<(u64, Snapshot)> {
        let (epoch, snapshots) = self.positioned_snapshots(live)?;
        snapshots.first().map(|track| (epoch, track.snapshot()))
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Option<Snapshot> {
        self.positioned_snapshot(false)
            .map(|(_, snapshot)| snapshot)
    }

    #[cfg(test)]
    pub(crate) fn snapshot_live(&self) -> Option<Snapshot> {
        self.positioned_snapshot(true).map(|(_, snapshot)| snapshot)
    }

    #[cfg(test)]
    pub(crate) fn waveform(
        &self,
        layout: WaveformLayout,
        peaks: &mut [WaveformPeaks; 2],
    ) -> WaveformTimeline {
        self.waveform_in_range(layout, None, peaks)
    }

    #[cfg(test)]
    pub(crate) fn waveform_in_range(
        &self,
        layout: WaveformLayout,
        visible: Option<Range<u64>>,
        peaks: &mut [WaveformPeaks; 2],
    ) -> WaveformTimeline {
        self.waveform_in_range_with_bins(layout, visible, WAVEFORM_BINS, peaks)
    }

    #[cfg(test)]
    pub(crate) fn waveform_in_range_with_bins(
        &self,
        layout: WaveformLayout,
        visible: Option<Range<u64>>,
        bins: usize,
        peaks: &mut [WaveformPeaks; 2],
    ) -> WaveformTimeline {
        Self::render_waveform(&mut self.lock(), layout, visible, bins, peaks)
    }

    pub(crate) fn try_waveform_in_range_with_bins(
        &self,
        layout: WaveformLayout,
        visible: Option<Range<u64>>,
        bins: usize,
        peaks: &mut [WaveformPeaks; 2],
    ) -> Option<WaveformTimeline> {
        let mut state = self.state.try_lock().ok()?;
        Some(Self::render_waveform(&mut state, layout, visible, bins, peaks))
    }

    fn render_waveform(
        state: &mut State,
        layout: WaveformLayout,
        visible: Option<Range<u64>>,
        bins: usize,
        peaks: &mut [WaveformPeaks; 2],
    ) -> WaveformTimeline {
        let bins = bins.clamp(1, backtracking_core::waveform::MAX_WAVEFORM_BINS);
        let epoch = state.timeline_epoch;
        let Some(consumer) = &mut state.consumer else {
            peaks.fill(WaveformPeaks::default());
            return WaveformTimeline {
                epoch,
                ..WaveformTimeline::default()
            };
        };
        let frames = consumer.capture.frame_range();
        let range = visible
            .map(|range| range.start.max(frames.start)..range.end.min(frames.end))
            .filter(|range| !range.is_empty())
            .unwrap_or_else(|| frames.clone());
        consumer.waveform(layout, range, bins, peaks);
        consumer.timeline(epoch)
    }

    /// Like [`Self::try_waveform_in_range_with_bins`] for the `rows` of a capture wider than
    /// stereo: `peaks` gets one entry per row, in the order asked.
    pub(crate) fn try_wide_rows(
        &self,
        rows: &[WideRow],
        visible: Option<Range<u64>>,
        bins: usize,
        peaks: &mut Vec<WaveformPeaks>,
    ) -> Option<WaveformTimeline> {
        let mut state = self.state.try_lock().ok()?;
        let bins = bins.clamp(1, backtracking_core::waveform::MAX_WAVEFORM_BINS);
        let epoch = state.timeline_epoch;
        let Some(consumer) = &mut state.consumer else {
            peaks.clear();
            return Some(WaveformTimeline {
                epoch,
                ..WaveformTimeline::default()
            });
        };
        let frames = consumer.capture.frame_range();
        let range = visible
            .map(|range| range.start.max(frames.start)..range.end.min(frames.end))
            .filter(|range| !range.is_empty())
            .unwrap_or(frames);
        consumer.rows(rows, range, bins, peaks);
        Some(consumer.timeline(epoch))
    }

    /// Pins the retained part of `frames` of every lane, for the editor's waveform colors to
    /// read on a thread of their own, with the timeline's epoch. Like the waveform calls it
    /// only tries the session lock, and holds it for a pointer per second of audio and a copy
    /// of the one page still being written. `None` while the capture thread has the session,
    /// or when nothing is captured.
    pub(crate) fn try_freeze_frames(&self, frames: Range<u64>) -> Option<(u64, Arc<[FrozenTrack]>)> {
        let (epoch, frozen) = {
            let state = self.state.try_lock().ok()?;
            let capture = &state.consumer.as_ref()?.capture;
            let retained = capture.frame_range();
            let start = frames.start.clamp(retained.start, retained.end);
            let frozen = capture.freeze_range(start..frames.end.clamp(start, retained.end))?;
            (state.timeline_epoch, frozen)
        };
        Some((epoch, frozen.tracks().into()))
    }

    /// How many pages of the live capture hold band energies; see
    /// [`backtracking_core::Capture::spectrum_cache_pages`].
    #[cfg(test)]
    pub(crate) fn spectrum_cache_pages(&self) -> usize {
        self.lock()
            .consumer
            .as_ref()
            .map_or(0, |consumer| consumer.capture.spectrum_cache_pages())
    }


    pub(crate) fn is_paused(&self) -> bool {
        self.published().paused
    }

    pub(crate) fn is_recording(&self) -> bool {
        if let Ok(state) = self.state.try_lock() { self.publish(&state); }
        let published = self.published();
        published.recording && published.input_expires_at.is_some_and(|deadline| Instant::now() < deadline)
    }

    pub(crate) fn meter_readings(&self) -> MeterReadings {
        let published = self.published();
        if published.input_expires_at.is_some_and(|deadline| Instant::now() < deadline) {
            published.meter
        } else { MeterReadings::default() }
    }

    pub(crate) fn dropped_frames(&self) -> usize {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    pub(crate) fn take_snapshot_result(&self) -> Option<SnapshotResult> {
        self.snapshot_result.lock().unwrap_or_else(|error| error.into_inner()).take()
    }

    pub(crate) fn request_snapshot(&self) {
        let _ = self.snapshot_commands.send(self.timeline_epoch());
        self.wake_consumer();
    }

    fn try_snapshot_for_shortcut(&self, expected_epoch: Option<u64>) -> SnapshotAttempt {
        self.try_snapshot(expected_epoch, false)
    }

    fn try_snapshot(&self, expected_epoch: Option<u64>, full_history: bool) -> SnapshotAttempt {
        let mut state = self.lock();
        if expected_epoch.is_some_and(|epoch| epoch != state.timeline_epoch) {
            return SnapshotAttempt::Empty;
        }
        // A shortcut can arrive after consume() and after the editor queued its
        // latest selection. Observe those commands before choosing the material.
        self.apply_editor_commands(&mut state);
        if full_history {
            self.pin_editing_material(&mut state);
        } else if state.editing_pending || state.gesture_active {
            return SnapshotAttempt::Pending;
        }
        self.snapshot_for_shortcut_locked(&mut state, full_history)
            .map_or(SnapshotAttempt::Empty, SnapshotAttempt::Ready)
    }

    #[cfg(test)]
    fn snapshot_for_shortcut(&self) -> Option<SnapshotJob> {
        match self.try_snapshot_for_shortcut(None) {
            SnapshotAttempt::Ready(job) => Some(job),
            SnapshotAttempt::Pending | SnapshotAttempt::Empty => None,
        }
    }

    fn snapshot_for_shortcut_locked(&self, state: &mut State, full_history: bool) -> Option<SnapshotJob> {
        let settings = self.settings();
        let selected = if full_history { None } else { state.selection.clone() };
        let fades = if selected.is_some() { state.fades } else { Fades::NONE };
        let epoch = state.timeline_epoch;
        let snapshots: Arc<[FrozenTrack]> = if selected.is_some() {
            if state.editing_pending { return None; }
            state.editing.as_ref()?.snapshots.clone()
        } else {
            let recording = !state.paused && self.accepting.load(Ordering::SeqCst);
            let consumer = state.consumer.as_mut()?;
            if recording { consumer.drain(usize::MAX); }
            track_snapshots(&consumer.capture).into()
        };
        let mask = state.consumer.as_ref()?.wav_mask();
        let wide = state.consumer.as_ref()?.shown_wide().cloned();
        let available = snapshots.first()?.frame_range();
        let range = selected
            .clone()
            .map_or(available.clone(), |range| {
                range.start.max(available.start)..range.end.min(available.end)
            });
        if range.is_empty() {
            return None;
        }
        let first = (range.start - available.start) as usize;
        let end = (range.end - available.start) as usize;
        if selected.is_some() {
            if self.edit_token.load(Ordering::Acquire) == state.edit_serial {
                self.edit_requested.store(false, Ordering::Release);
            }
            state.selection = None;
            state.editing = None;
            state.editing_pending = false;
            state.gesture_active = false;
        }
        self.publish(&state);
        Some(SnapshotJob {
            tempo: self.host_tempo(),
            settings,
            snapshots,
            epoch,
            range,
            mask,
            wide,
            relative: first..end,
            fades,
        })
    }

    /// Returns whether more work is already known to be waiting: input that
    /// could not be re-armed yet, or packets left in the queue.
    fn consume(&self) -> bool {
        let mut state = self.lock();
        self.apply_capture_settings(&mut state);
        self.apply_editor_commands(&mut state);
        // A folder dialog stays on screen when the editor closes. Capture resumes without it.
        if state.gesture_active && self.editor_closed() {
            state.gesture_active = false;
        }
        self.pin_editing_material(&mut state);
        self.publish(&state);
        if state.paused
            && !state.gesture_active
            && state.selection.is_none()
            && state.idle_resume.remaining(state.last_interaction.elapsed())
                .is_some_and(|remaining| remaining.is_zero())
        {
            Self::resume_locked(&mut state);
        }

        let paused = state.paused;
        let Some(consumer) = &mut state.consumer else {
            return false;
        };
        consumer.capture.expire_cleared(Instant::now());
        let accepting = self.accepting.load(Ordering::SeqCst);
        if accepting && !paused {
            // Yield the session lock regularly even when a DAW renders ahead of realtime.
            consumer.drain(256);
        } else {
            consumer.discard();
        }
        if !accepting && !paused {
            self.accept_input_when_safe(consumer);
        }
        let pending = consumer.queue.pending_packets() != 0
            || (!paused && !self.accepting.load(Ordering::SeqCst));
        self.publish(&state);
        pending
    }

    fn pin_editing_material(&self, state: &mut State) {
        // Pin the already displayed material before queued audio advances the
        // rolling boundary. The audio callback continues accepting packets.
        if state.editing_pending && let Some(consumer) = &state.consumer {
            let editing = EditingSnapshot {
                token: state.edit_serial,
                timeline: Arc::new(consumer.timeline(state.timeline_epoch)),
                snapshots: track_snapshots(&consumer.capture).into(),
            };
            state.editing = Some(editing);
            state.editing_pending = false;
        }
    }

    fn accept_input_when_safe(&self, consumer: &mut Consumer) {
        if !self.writer_active.load(Ordering::SeqCst) {
            // A callback may have started just before Pause. Clear anything it published after
            // the frozen snapshot before accepting input again.
            consumer.discard();
            self.accepting.store(true, Ordering::SeqCst);
        }
    }
}

/// Pins every lane of the retained audio. The lanes share the capture's one-second
/// pages, so under the session lock this clones one pointer per retained second and
/// copies only the page still being written.
fn track_snapshots(capture: &Capture) -> Vec<FrozenTrack> {
    capture.freeze().tracks()
}

struct SnapshotJob {
    mask: u32,
    /// The layout of a main input wider than stereo, written in the mode the settings choose.
    wide: Option<WideLayout>,
    settings: SessionSettings,
    snapshots: Arc<[FrozenTrack]>,
    epoch: u64,
    range: Range<u64>,
    relative: Range<usize>,
    tempo: Option<f64>,
    fades: Fades,
}

enum SnapshotAttempt {
    Pending,
    Empty,
    Ready(SnapshotJob),
}

impl SnapshotJob {
    fn write(self) -> SnapshotResult {
        let wide = self.wide.map(|layout| WideSave {
            layout,
            mode: self.settings.wide_export,
            pair_binaural: self.settings.pair_render.binaural(),
        });
        let result = crate::surround::export_clip(
            &self.settings.saved_dir,
            &self.snapshots,
            self.relative,
            self.settings.wav_profile,
            self.settings.force_mono,
            self.tempo,
            self.fades,
            self.mask,
            wide.as_ref(),
        )
        .map_err(|error| error.to_string());
        (self.epoch, self.range, result)
    }
}

pub(crate) struct Worker {
    session: Arc<Session>,
    queue: Arc<TimedAudioQueue>,
    sender_queue: Arc<TimedAudioQueue>,
    sender_active: Arc<AtomicBool>,
    sender_clock: AtomicU64,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    rate: u32,
    channels: usize,
    sidechain: usize,
    capacity_frames: usize,
    labels: Vec<String>,
}

impl Worker {
    #[cfg(test)]
    pub(crate) fn stop_background_for_test(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            self.session.clear_consumer_thread(thread.thread());
            thread.thread().unpark();
            thread.join().unwrap();
        }
    }

    #[cfg(test)]
    pub(crate) fn new(
        session: Arc<Session>,
        rate: u32,
        channels: usize,
        max_buffer: u32,
    ) -> Option<Self> {
        Self::with_sidechain(session, rate, channels, 0, max_buffer)
    }

    #[cfg(test)]
    pub(crate) fn with_sidechain(
        session: Arc<Session>,
        rate: u32,
        channels: usize,
        sidechain: usize,
        max_buffer: u32,
    ) -> Option<Self> {
        Self::with_labels(session, rate, channels, sidechain, max_buffer, Vec::new())
    }

    #[cfg(test)]
    pub(crate) fn with_labels(
        session: Arc<Session>,
        rate: u32,
        channels: usize,
        sidechain: usize,
        max_buffer: u32,
        labels: Vec<String>,
    ) -> Option<Self> {
        Self::with_layout(session, rate, channels, sidechain, max_buffer, labels, 0)
    }

    pub(crate) fn with_layout(
        session: Arc<Session>,
        rate: u32,
        channels: usize,
        sidechain: usize,
        max_buffer: u32,
        labels: Vec<String>,
        speaker_mask: u64,
    ) -> Option<Self> {
        if rate == 0 || !(1..=16).contains(&channels) || sidechain > 2 {
            return None;
        }
        let (queue, capacity_frames, metadata_slots) = {
            let mut state = session.lock();
            session.apply_capture_settings(&mut state);
            let (input, retain_silence) = {
                let settings = session.settings.lock();
                session.continuous_processing_requested.store(settings.requires_continuous_processing(), Ordering::Release);
                (
                    if sidechain == 0 { CaptureInput::Main } else { settings.capture_input },
                    settings.retain_silence,
                )
            };
            let (a, b) = match input {
                CaptureInput::Main => (channels, None),
                CaptureInput::Sidechain => (sidechain, None),
                CaptureInput::Both => (channels, Some(sidechain)),
            };
            let mut capture = Capture::new_tracks(rate, a, b, state.retention).ok()?;
            capture.set_retain_silence(retain_silence);
            if state.paused {
                capture.pause();
            }
            // A bounded two-second backlog absorbs cold allocation/snapshot work
            // while the realtime callback keeps publishing without taking locks.
            let (capacity_frames, metadata_slots) = queue_capacity(rate, max_buffer);
            let queue = TimedAudioQueue::new(capacity_frames, metadata_slots, channels + sidechain);
            state.timeline_epoch = state.timeline_epoch.wrapping_add(1);
            state.gesture_active = false;
            state.selection = None;
            state.editing = None;
            state.editing_pending = false;
            session.edit_requested.store(false, Ordering::Release);
            state.consumer = Some(Consumer {
                queue: queue.clone(),
                capture,
                scratch: Vec::new(),
                routed: Vec::new(),
                bars: Vec::new(),
                sample_rate: rate,
                wide: WideLayout::new(channels, &labels).map(|mut wide| {
                    wide.speaker_mask = speaker_mask;
                    wide
                }),
                main_channels: channels,
                sidechain_channels: sidechain,
                input,
                waveform: WaveformCache::default(),
                last_input: None,
                // A stopped host may stop sending blocks before the gate receives silence.
                input_timeout: Duration::from_secs_f64(
                    (2.0 * f64::from(max_buffer) / f64::from(rate)).max(0.25),
                ),
            });
            session.accepting.store(!state.paused, Ordering::SeqCst);
            session.publish(&state);
            (queue, capacity_frames, metadata_slots)
        };
        session.dropped_frames.store(0, Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker_session = session.clone();
        let sender_queue = TimedAudioQueue::new(capacity_frames, metadata_slots, channels + sidechain);
        let worker_sender_queue = sender_queue.clone();
        let sender_active = Arc::new(AtomicBool::new(false));
        let worker_sender_active = sender_active.clone();
        let sender_labels = labels.clone();
        let worker_queue = queue.clone();
        let thread = match thread::Builder::new()
            .name("backtracking-capture".to_owned())
            .spawn(move || {
                let mut sender = SenderWorker::new(
                    worker_sender_queue,
                    worker_sender_active,
                    rate,
                    channels,
                    sidechain,
                );
                sender.labels = sender_labels;
                let mut pace = Pace::starting_at(Instant::now());
                while !worker_stop.load(Ordering::Relaxed) {
                    // Blocks the host delivered since the last pass show that it is
                    // processing. Reading the queue costs the audio callback nothing.
                    let arrived = worker_queue.pending_packets() != 0
                        || sender.queue.pending_packets() != 0;
                    let pending = worker_session.consume();
                    sender.update(&worker_session);
                    worker_session.stop_unseen_preview();
                    // A preview that has played out is freed here, off the audio thread.
                    worker_session.preview.reap();
                    let had_work = arrived || pending || sender.pending_snapshots != 0;
                    thread::park_timeout(pace.wait(had_work, Instant::now()));
                }
            }) {
            Ok(thread) => thread,
            Err(_) => {
                session.accepting.store(false, Ordering::SeqCst);
                session.lock().consumer = None;
                return None;
            }
        };
        session.set_consumer_thread(thread.thread().clone());
        Some(Self {
            session,
            queue,
            sender_queue,
            sender_active,
            sender_clock: AtomicU64::new(0),
            stop,
            thread: Some(thread),
            rate,
            channels,
            sidechain,
            capacity_frames,
            labels,
        })
    }

    /// The rate the host processes at, which a preview must have been captured at.
    pub(crate) fn sample_rate(&self) -> u32 {
        self.rate
    }

    pub(crate) fn matches(
        &self,
        rate: u32,
        channels: usize,
        sidechain: usize,
        max_buffer: u32,
        labels: &[String],
    ) -> bool {
        self.rate == rate
            && self.channels == channels
            && self.sidechain == sidechain
            // A host may change its block size often (Nuendo's ASIO-Guard, for one). Keep the
            // history while the queue still holds a block.
            && self.capacity_frames >= max_buffer.min(rate) as usize
            && self.labels == labels
    }

    #[cfg(test)]
    pub(crate) fn push(&self, audio: &[&mut [f32]]) {
        self.push_block(audio, &[], None);
    }

    pub(crate) fn push_block(
        &self,
        audio: &[&mut [f32]],
        sidechain: &[&mut [f32]],
        bars: Option<(f64, f64)>,
    ) {
        let Some(first) = audio.first().filter(|_| audio.len() == self.channels) else {
            return;
        };
        let frames = first.len();
        let tags = bars.map_or([0; 2], |(first, interval)| [first.to_bits(), interval.to_bits()]);
        let sample = |frame: usize, channel: usize| {
            if channel < self.channels {
                audio[channel][frame]
            } else {
                sidechain
                    .get(channel - self.channels)
                    .and_then(|samples| samples.get(frame))
                    .copied()
                    .unwrap_or(0.)
            }
        };
        self.session.writer_active.store(true, Ordering::SeqCst);
        if self.session.accepting.load(Ordering::SeqCst) {
            let written = self.queue.push_tagged(0, self.rate, frames, tags, sample);
            if written < frames {
                self.session
                    .dropped_frames
                    .fetch_add(frames - written, Ordering::Relaxed);
            }
        }
        self.session.writer_active.store(false, Ordering::SeqCst);
        if self.sender_active.load(Ordering::Relaxed) {
            let now = capture_clock_ns();
            let expected = self.sender_clock.load(Ordering::Relaxed);
            let duration = (frames as u64).saturating_mul(1_000_000_000) / u64::from(self.rate);
            let start = if expected == 0 || expected.abs_diff(now) > 80_000_000 {
                now
            } else {
                expected
            };
            self.sender_clock.store(start.saturating_add(duration), Ordering::Relaxed);
            self.sender_queue.push_tagged(start, self.rate, frames, tags, sample);
        } else {
            self.sender_clock.store(0, Ordering::Relaxed);
        }
    }
}

struct SenderWorker {
    endpoint: Option<SenderEndpoint>,
    published_route: Option<CaptureInput>,
    retry_at: Instant,
    queue: Arc<TimedAudioQueue>,
    active: Arc<AtomicBool>,
    pending_snapshots: usize,
    pending_snapshot_epoch: Option<u64>,
    rate: u32,
    main: usize,
    sidechain: usize,
    labels: Vec<String>,
    scratch: Vec<f32>,
    routed: Vec<f32>,
    bars: Vec<u32>,
}

impl SenderWorker {
    fn new(
        queue: Arc<TimedAudioQueue>,
        active: Arc<AtomicBool>,
        rate: u32,
        main: usize,
        sidechain: usize,
    ) -> Self {
        Self {
            endpoint: None,
            published_route: None,
            retry_at: Instant::now(),
            queue,
            active,
            pending_snapshots: 0,
            pending_snapshot_epoch: None,
            rate,
            main,
            labels: Vec::new(),
            sidechain,
            scratch: Vec::new(),
            routed: Vec::new(),
            bars: Vec::new(),
        }
    }

    fn update(&mut self, session: &Session) {
        // Local saves work independently of the Sender connection. Both paths
        // collect audio and hand it to the same writer on this worker thread.
        self.process_local_snapshots(session);
        let (mut name, enabled, input, preferred_id) = {
            let settings = session.settings.lock();
            (
                settings.sender_name.clone(),
                settings.sender_enabled,
                settings.capture_input,
                settings.sender_id.clone(),
            )
        };
        let needs_endpoint = self.endpoint.as_ref().is_none_or(|endpoint| {
            preferred_id.as_deref().is_some_and(|id| endpoint.id() != id)
        });
        if needs_endpoint && Instant::now() >= self.retry_at {
            self.retry_at = Instant::now() + Duration::from_secs(2);
            if let Ok(endpoint) = SenderEndpoint::with_id(preferred_id.as_deref().unwrap_or("")) {
                let mut settings = session.settings.lock();
                if settings.sender_id == preferred_id {
                    settings.sender_id = Some(endpoint.id().to_owned());
                    self.endpoint = Some(endpoint);
                    self.published_route = None;
                    self.retry_at = Instant::now();
                }
            }
        }
        let Some(endpoint) = &mut self.endpoint else { return };
        if let Some(host_name) = session.host_track_name() {
            name = host_name;
        }
        let (route, channels) = if input == CaptureInput::Sidechain && self.sidechain != 0 {
            (CaptureInput::Sidechain, self.sidechain)
        } else {
            (CaptureInput::Main, self.main)
        };
        if self.published_route == Some(route) {
            endpoint.update(&name, enabled, self.rate, channels);
        } else {
            // Only a surround main input is named. The desktop app ignores names for mono and
            // stereo, and a stereo Sender that kept FL/FR would drop its listeners each time the
            // capture input switched between Main and Sidechain.
            let labels = if route == CaptureInput::Main && self.main > 2 {
                self.labels.as_slice()
            } else {
                &[]
            };
            let names: Vec<_> = labels.iter().map(String::as_str).collect();
            if endpoint
                .update_with_labels(&name, enabled, self.rate, channels, &names)
                .is_err()
            {
                self.active.store(false, Ordering::Relaxed);
                return;
            }
            self.published_route = Some(route);
        }
        self.active.store(enabled, Ordering::Relaxed);
        if enabled {
            for _ in 0..self.queue.pending_packets().min(64) {
                let Some((packet, tags)) = self.queue.pop_tagged(&mut self.scratch) else { break };
                fill_bar_offsets(&mut self.bars, packet.frames, tags);
                let audio = route_block(
                    &self.scratch, self.main, self.sidechain, route, &mut self.routed,
                );
                let _ = endpoint.publish(
                    &name, self.rate, channels, packet.timestamp_ns, audio, &self.bars,
                );
            }
        } else {
            self.queue.discard_pending(&mut self.scratch);
        }
        if endpoint.take_snapshot_request() {
            self.add_snapshot_request(session.timeline_epoch());
        }
        if let Some(job) = self.take_ready_snapshot(session) {
            session.queue_snapshot(job);
        }
    }

    fn add_snapshot_request(&mut self, epoch: u64) {
        if self.pending_snapshot_epoch != Some(epoch) {
            self.pending_snapshots = 0;
            self.pending_snapshot_epoch = Some(epoch);
        }
        self.pending_snapshots = self.pending_snapshots.saturating_add(1);
    }

    fn process_local_snapshots(&mut self, session: &Session) {
        let requests = session.snapshot_requests.lock().unwrap_or_else(|error| error.into_inner());
        for epoch in requests.try_iter() {
            match session.try_snapshot(Some(epoch), true) {
                SnapshotAttempt::Ready(job) => session.queue_snapshot(job),
                SnapshotAttempt::Empty => {
                    *session.snapshot_result.lock().unwrap_or_else(|error| error.into_inner()) =
                        Some((epoch, 0..0, Err(crate::tr("No audio captured yet.").into())));
                }
                SnapshotAttempt::Pending => unreachable!("full history snapshots never await a gesture"),
            }
        }
    }

    fn take_ready_snapshot(&mut self, session: &Session) -> Option<SnapshotJob> {
        if self.pending_snapshots == 0 { return None; }
        match session.try_snapshot_for_shortcut(self.pending_snapshot_epoch) {
            SnapshotAttempt::Pending => None,
            SnapshotAttempt::Empty => {
                self.pending_snapshots -= 1;
                None
            }
            SnapshotAttempt::Ready(job) => {
                self.pending_snapshots -= 1;
                Some(job)
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            self.session.clear_consumer_thread(thread.thread());
            thread.thread().unpark();
            let _ = thread.join();
        }
        self.session.accepting.store(false, Ordering::SeqCst);
        // The host is not processing, so nothing would play the preview out.
        self.session.preview.clear();
        let mut state = self.session.lock();
        state.consumer = None;
        state.selection = None;
        state.timeline_epoch = state.timeline_epoch.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use nice_plug::params::persist::PersistentField;

    use super::*;

    #[test]
    fn wide_routes_keep_native_samples_and_share_the_history_budget() {
        for side in 0..=2 {
            for input in [
                CaptureInput::Main,
                CaptureInput::Sidechain,
                CaptureInput::Both,
            ] {
                let settings = SettingsStore::default();
                settings.lock().capture_input = input;
                settings.lock().retention = DurationChoice::Minutes10;
                let session = Arc::new(Session::new(settings));
                let mut worker =
                    Worker::with_sidechain(session.clone(), 48_000, 12, side, 512).unwrap();
                worker.stop_background_for_test();
                let mut main = (0..12)
                    .map(|c| vec![(c + 1) as f32 / 16.; 128])
                    .collect::<Vec<_>>();
                let mut aux = vec![vec![-0.5; 128]; side];
                worker.push_block(
                    &main.iter_mut().map(Vec::as_mut_slice).collect::<Vec<_>>(),
                    &aux.iter_mut().map(Vec::as_mut_slice).collect::<Vec<_>>(),
                    None,
                );
                let (_, tracks) = session.positioned_snapshots(true).unwrap();
                let main_selected = side == 0 || input != CaptureInput::Sidechain;
                let both = side != 0 && input == CaptureInput::Both;
                let a = if main_selected { 12 } else { side };
                assert_eq!(tracks.len(), 1 + usize::from(both));
                assert_eq!(tracks[0].channels(), a);
                for (ch, sample) in tracks[0].snapshot().samples[..a].iter().enumerate() {
                    assert_eq!(*sample, if main_selected { main[ch][0] } else { -0.5 });
                }
                if both {
                    assert_eq!(tracks[1].channels(), side);
                    assert_eq!(tracks[1].snapshot().samples, vec![-0.5; 128 * side]);
                }
                let state = session.lock();
                let capture = &state.consumer.as_ref().unwrap().capture;
                let width = a + if both { side } else { 0 };
                assert_eq!(
                    capture.effective_retention_frames(),
                    (64 * 1024 * 1024 / width).min(600 * 48_000)
                );
            }
        }
        for (rate, main, side) in [(0, 12, 0), (48000, 0, 0), (48000, 17, 0), (48000, 12, 3)] {
            assert!(
                Worker::with_sidechain(
                    Arc::new(Session::new(SettingsStore::default())),
                    rate,
                    main,
                    side,
                    512
                )
                .is_none()
            );
        }
    }

    #[test]
    fn worker_publishes_named_audio_to_a_receiver() {
        let store = SettingsStore::default();
        store.lock().sender_enabled = true;
        let session = Arc::new(Session::new(store));
        let labels = crate::surround::speaker_labels(&[0, 1, 2, 3, 4, 5, 9, 10, 12, 14, 15, 17]);
        let worker =
            Worker::with_labels(session.clone(), 48_000, 12, 0, 512, labels.clone()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut receiver = loop {
            if let Some(id) = session.settings().sender_id
                && let Ok(receiver) = backtracking_core::SenderReceiver::connect(&id)
            {
                break receiver;
            }
            assert!(Instant::now() < deadline, "sender registration timed out");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(receiver.labels(), Some(labels.as_slice()));
        let mut audio: Vec<_> = (0..12).map(|c| vec![c as f32 / 16.; 64]).collect();
        let mut samples = Vec::new();
        loop {
            worker.push(&audio.iter_mut().map(Vec::as_mut_slice).collect::<Vec<_>>());
            if receiver
                .packet(&mut samples, &mut Vec::new())
                .unwrap()
                .is_some()
            {
                break;
            }
            assert!(Instant::now() < deadline, "sender audio timed out");
            thread::sleep(Duration::from_millis(5));
        }
        let expected: Vec<_> = (0..12).map(|c| c as f32 / 16.).collect();
        assert_eq!(samples, expected.repeat(64));
    }

    #[test]
    fn a_stereo_worker_publishes_its_audio_without_names() {
        let store = SettingsStore::default();
        store.lock().sender_enabled = true;
        let session = Arc::new(Session::new(store));
        // A stereo VST3 bus is named FL and FR, as every VST3 instance is.
        let labels = crate::surround::speaker_labels(&[0, 1]);
        assert_eq!(labels, ["FL", "FR"]);
        let worker = Worker::with_labels(session.clone(), 48_000, 2, 0, 512, labels).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut receiver = loop {
            if let Some(id) = session.settings().sender_id
                && let Ok(receiver) = backtracking_core::SenderReceiver::connect(&id)
            {
                break receiver;
            }
            assert!(Instant::now() < deadline, "sender registration timed out");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(receiver.labels(), None);
        let mut audio = [vec![0.25; 64], vec![-0.5; 64]];
        let mut samples = Vec::new();
        loop {
            worker.push(&audio.iter_mut().map(Vec::as_mut_slice).collect::<Vec<_>>());
            if receiver
                .packet(&mut samples, &mut Vec::new())
                .unwrap()
                .is_some()
            {
                break;
            }
            assert!(Instant::now() < deadline, "sender audio timed out");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(samples, [0.25, -0.5].repeat(64));
    }

    #[test]
    #[ignore = "release push_block timing"]
    fn time_capture_callback() {
        for width in [2, 12, 12, 2, 2, 12, 12, 2] {
            let session = Arc::new(Session::new(SettingsStore::default()));
            let mut worker = Worker::new(session.clone(), 48_000, width, 512).unwrap();
            worker.stop_background_for_test();
            let mut audio = vec![vec![0.25; 512]; width];
            let channels: Vec<_> = audio.iter_mut().map(Vec::as_mut_slice).collect();
            let mut elapsed = Duration::ZERO;
            for batch in 0..41 {
                let start = Instant::now();
                for _ in 0..128 {
                    worker.push(&channels);
                }
                if batch != 0 {
                    elapsed += start.elapsed();
                }
                session.lock().consumer.as_mut().unwrap().discard();
            }
            assert_eq!(session.dropped_frames(), 0);
            println!(
                "{width} channels {:.3} us/block",
                elapsed.as_secs_f64() * 1e6 / (40. * 128.)
            );
        }
    }
    #[test]
    fn split_and_merged_waveforms_preserve_the_same_stereo_capture() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let worker = Worker::new(session.clone(), 48_000, 2, 256).unwrap();
        worker.push(&[&mut [0.5; 64], &mut [-0.5; 64]]);
        session.pause();
        let original = session.snapshot().unwrap();
        let mut peaks = std::array::from_fn(|_| WaveformPeaks::default());
        let merged = session.waveform(WaveformLayout::Merged, &mut peaks);
        assert_eq!(merged.frames, original.frame_range());
        assert!(peaks[0].minimum.iter().all(|&sample| sample == 0.0));
        assert!(peaks[0].maximum.iter().all(|&sample| sample == 0.0));
        let split = session.waveform(WaveformLayout::Stereo, &mut peaks);
        assert_eq!(split.frames, merged.frames);
        assert_eq!(split.epoch, merged.epoch);
        assert!(peaks[0].maximum.iter().all(|&sample| sample == 0.5));
        assert!(peaks[1].minimum.iter().all(|&sample| sample == -0.5));
        assert_eq!(session.snapshot().unwrap(), original);
    }

    #[test]
    fn fresh_instances_default_to_ten_second_idle_resume() {
        assert_eq!(
            Session::new(SettingsStore::default())
                .settings()
                .idle_resume,
            AutoResumeDelay::Seconds10
        );
    }

    #[test]
    fn host_tempo_is_kept_for_file_names_only_while_the_host_reports_a_usable_one() {
        let session = Session::new(SettingsStore::default());
        assert_eq!(session.host_tempo(), None);
        session.set_host_tempo(Some(128.5));
        assert_eq!(session.host_tempo(), Some(128.5));
        for unusable in [None, Some(0.0), Some(-90.0), Some(f64::NAN), Some(f64::INFINITY)] {
            session.set_host_tempo(Some(140.0));
            session.set_host_tempo(unusable);
            assert_eq!(session.host_tempo(), None);
        }
    }

    #[test]
    fn host_settings_restore_updates_running_capture_without_reactivating() {
        let settings = SettingsStore::default();
        let session = Arc::new(Session::new(settings.clone()));
        let worker = Worker::new(session.clone(), 1_000, 1, 256).unwrap();
        let mut input = [0.5; 3_000];
        for _ in 0..5 {
            worker.push(&[&mut input]);
            session.consume();
        }
        assert_eq!(session.snapshot().unwrap().frame_count(), 15_000);

        settings.set(BTreeMap::from([
            ("history_seconds".into(), "10".into()),
            ("auto_resume_delay_seconds".into(), "5".into()),
        ]));
        session.consume();

        assert_eq!(session.snapshot().unwrap().frame_count(), 10_000);
        assert!(!session.is_paused());
        assert_eq!(session.lock().idle_resume, AutoResumeDelay::Seconds5);
    }

    #[test]
    fn quiet_sections_toggle_only_future_capture_and_keep_pins_and_sender_audio() {
        let settings = SettingsStore::default();
        settings.lock().capture_input = CaptureInput::Both;
        settings.lock().idle_resume = AutoResumeDelay::Off;
        let set_keep = |enabled: bool| {
            let mut fields = settings.map(Clone::clone);
            fields.insert("retain_silence".into(), enabled.to_string());
            settings.set(fields);
        };
        set_keep(true);
        let session = Arc::new(Session::new(settings.clone()));
        let mut worker = Worker::with_sidechain(session.clone(), 1_000, 1, 1, 256).unwrap();
        worker.stop.store(true, Ordering::Relaxed);
        let thread = worker.thread.take().unwrap();
        thread.thread().unpark();
        thread.join().unwrap();
        worker.sender_active.store(true, Ordering::Relaxed);

        let mut main: Vec<_> = (0..400).map(|frame| [0.0, 0.00001, -0.00001][frame % 3]).collect();
        let mut side: Vec<_> = (0..400).map(|frame| [0.0, -0.00002][frame % 2]).collect();
        let initial_main = main.clone();
        let initial_side = side.clone();
        worker.push_block(&[&mut main], &[&mut side], Some((3.0, 50.0)));
        session.consume();
        let (epoch, captured) = session.positioned_snapshots(true).unwrap();
        assert_eq!(captured[0].frame_count(), 400);
        assert_eq!(captured[0].snapshot().samples, initial_main);
        assert_eq!(captured[1].snapshot().samples, initial_side);
        assert!(session.is_recording());
        let mut sent = Vec::new();
        let (packet, _) = worker.sender_queue.pop_tagged(&mut sent).unwrap();
        assert_eq!(packet.frames, 400);
        assert_eq!(sent, initial_main.iter().zip(&initial_side).flat_map(|(&a, &b)| [a, b]).collect::<Vec<_>>());

        session.begin_waveform_gesture();
        session.set_snapshot_selection(Some(40..120));
        session.end_waveform_gesture(true);
        worker.push_block(&[&mut [0.00002; 80]], &[&mut [-0.00001; 80]], Some((17.0, 50.0)));
        set_keep(false);
        session.consume();
        let pinned = session.editing_snapshot().unwrap();
        assert_eq!(pinned.timeline.frames, 0..400, "pending editing material must be pinned before queued input is drained");

        worker.push_block(&[&mut [0.0; 1200]], &[&mut [0.0; 1200]], Some((7.0, 50.0)));
        session.consume();
        let (after_off_epoch, after_off) = session.positioned_snapshots(true).unwrap();
        assert_eq!(after_off_epoch, epoch);
        assert_eq!(&after_off[0].snapshot().samples[..400], initial_main);
        assert_eq!(&after_off[1].snapshot().samples[..400], initial_side);
        assert_eq!(&after_off[0].snapshot().samples[400..], [0.00002; 80]);
        assert_eq!(&after_off[1].snapshot().samples[400..], [-0.00001; 80]);
        let (packet, _) = worker.sender_queue.pop_tagged(&mut sent).unwrap();
        assert_eq!(packet.frames, 80);
        assert_eq!(sent, [0.00002, -0.00001].repeat(80));
        let (packet, _) = worker.sender_queue.pop_tagged(&mut sent).unwrap();
        assert_eq!(packet.frames, 1200);
        assert_eq!(sent, [0.0; 2400]);

        worker.push_block(&[&mut [0.0; 70]], &[&mut [0.0; 70]], Some((5.0, 50.0)));
        set_keep(true);
        session.consume();
        worker.push_block(&[&mut [0.00001; 600]], &[&mut [0.0; 600]], Some((13.0, 100.0)));
        session.consume();
        let (after_on_epoch, after_on) = session.positioned_snapshots(true).unwrap();
        assert_eq!(after_on_epoch, epoch);
        assert_eq!(after_on[0].frame_range(), 0..1080);
        assert_eq!(after_on[1].frame_range(), 0..1080);
        assert_eq!(&after_on[0].snapshot().samples[..400], initial_main);
        assert_eq!(&after_on[1].snapshot().samples[..400], initial_side);
        assert_eq!(&after_on[0].snapshot().samples[400..480], [0.00002; 80]);
        assert_eq!(&after_on[1].snapshot().samples[400..480], [-0.00001; 80]);
        assert_eq!(&after_on[0].snapshot().samples[480..], [0.00001; 600]);
        assert_eq!(&after_on[1].snapshot().samples[480..], [0.0; 600]);
        assert_eq!(session.lock().selection, Some(40..120));
        assert!(Arc::ptr_eq(&pinned.snapshots, &session.editing_snapshot().unwrap().snapshots));
        assert!(!session.is_paused());
        assert_eq!(session.lock().consumer.as_ref().unwrap().capture.bar_markers(0..1080),
            [3, 53, 103, 153, 203, 253, 303, 353, 417, 467, 493, 593, 693, 793, 893, 993]);
        session.pause();
        set_keep(false);
        session.consume();
        assert!(session.is_paused());
    }

    #[test]
    fn continuous_processing_mirror_follows_initial_editor_and_restored_settings() {
        assert!(!Session::new(SettingsStore::default()).continuous_processing_requested());
        let sender_settings = SettingsStore::default();
        sender_settings.lock().sender_enabled = true;
        let sender_only = Session::new(sender_settings);
        assert!(sender_only.continuous_processing_requested());
        assert!(!sender_only.settings().retain_silence);
        let settings = SettingsStore::default();
        settings.lock().retain_silence = true;
        let session = Arc::new(Session::new(settings.clone()));
        assert!(session.continuous_processing_requested());
        let mut worker = Worker::new(session.clone(), 1_000, 1, 256).unwrap();
        worker.stop.store(true, Ordering::Relaxed);
        let thread = worker.thread.take().unwrap();
        thread.thread().unpark();
        thread.join().unwrap();

        let mut restored = settings.map(Clone::clone);
        restored.insert("retain_silence".into(), "false".into());
        settings.set(restored);
        assert!(!session.continuous_processing_requested(), "restored settings must be visible before the next capture worker tick");
        session.consume();
        assert!(!session.continuous_processing_requested());

        let mut edited = session.settings();
        edited.retain_silence = true;
        session.update_editor_settings(edited);
        assert!(session.continuous_processing_requested(), "audio processing must observe the editor request without waiting for the capture mutex");
        let mut edited = session.settings();
        edited.retain_silence = false;
        edited.sender_enabled = true;
        session.update_editor_settings(edited);
        assert!(session.continuous_processing_requested());
        let mut edited = session.settings();
        edited.sender_enabled = false;
        session.update_editor_settings(edited);
        assert!(!session.continuous_processing_requested());
    }

    #[test]
    fn retained_quiet_mode_is_applied_when_the_capture_input_is_replaced() {
        let settings = SettingsStore::default();
        settings.lock().retain_silence = true;
        let session = Arc::new(Session::new(settings.clone()));
        let mut worker = Worker::with_sidechain(session.clone(), 1_000, 1, 1, 256).unwrap();
        worker.stop.store(true, Ordering::Relaxed);
        let thread = worker.thread.take().unwrap();
        thread.thread().unpark();
        thread.join().unwrap();
        worker.push_block(&[&mut [0.00001; 64]], &[&mut [-0.00002; 64]], None);
        session.consume();
        assert_eq!(session.snapshot_live().unwrap().samples, [0.00001; 64]);
        let epoch = session.timeline_epoch();

        settings.lock().capture_input = CaptureInput::Sidechain;
        session.consume();
        assert_ne!(session.timeline_epoch(), epoch);
        worker.push_block(&[&mut [0.00001; 96]], &[&mut [-0.00002; 96]], None);
        session.consume();
        assert_eq!(session.snapshot_live().unwrap().samples, [-0.00002; 96]);
        assert!(!session.is_paused());
    }

    #[test]
    fn sender_only_processing_does_not_enable_the_local_quiet_gate() {
        let settings = SettingsStore::default();
        settings.lock().capture_input = CaptureInput::Both;
        let session = Arc::new(Session::new(settings));
        let mut worker = Worker::with_sidechain(session.clone(), 1_000, 1, 1, 256).unwrap();
        worker.stop_background_for_test();
        let mut edited = session.settings();
        edited.sender_enabled = true;
        session.update_editor_settings(edited);
        assert!(session.continuous_processing_requested());
        session.consume();
        worker.sender_active.store(true, Ordering::Relaxed);
        worker.push_block(&[&mut [0.0; 512]], &[&mut [0.00001; 512]], None);
        session.consume();
        let (_, live) = session.positioned_snapshots(true).unwrap();
        assert!(live[0].snapshot().samples.is_empty());
        assert!(live[1].snapshot().samples.is_empty());
        assert!(!session.lock().consumer.as_ref().unwrap().capture.retain_silence());
        let mut sent = Vec::new();
        let (packet, _) = worker.sender_queue.pop_tagged(&mut sent).unwrap();
        assert_eq!(packet.frames, 512);
        assert_eq!(sent, [0.0, 0.00001].repeat(512));
        session.pause();
        worker.push_block(&[&mut [0.0; 128]], &[&mut [0.00001; 128]], None);
        let (packet, _) = worker.sender_queue.pop_tagged(&mut sent).unwrap();
        assert_eq!(packet.frames, 128);
        assert_eq!(sent, [0.0, 0.00001].repeat(128));
        assert!(session.snapshot_live().unwrap().samples.is_empty());
        assert!(session.continuous_processing_requested());
        let mut edited = session.settings();
        edited.sender_enabled = false;
        session.update_editor_settings(edited);
        assert!(!session.continuous_processing_requested());
        assert!(!session.settings().retain_silence);
    }

    #[test]
    fn clear_discards_pending_and_retained_audio_without_changing_pause_state() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let worker = Worker::new(session.clone(), 1_000, 1, 256).unwrap();
        worker.push(&[&mut [0.25; 32]]);
        session.consume();
        assert!(!session.snapshot().unwrap().samples.is_empty());

        worker.push(&[&mut [0.5; 32]]);
        session.clear();
        session.consume();
        assert!(!session.is_paused());
        assert!(session.snapshot().unwrap().samples.is_empty());

        worker.push(&[&mut [0.75; 32]]);
        session.pause();
        // It fades in where it joins the cleared audio, should that come back.
        let samples = session.snapshot().unwrap().samples;
        assert_eq!(samples.len(), 32);
        assert_eq!(samples[2..], [0.75; 30]);
        session.clear();
        assert!(session.is_paused());
        assert!(session.snapshot().unwrap().samples.is_empty());
    }

    #[test]
    fn a_clear_is_undone_before_what_was_recorded_since_and_only_in_time() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let worker = Worker::new(session.clone(), 1_000, 1, 256).unwrap();
        let samples = |session: &Session| session.snapshot().unwrap().samples;
        worker.push(&[&mut [0.25; 32]]);
        session.consume();
        assert!(!session.can_undo_clear());
        session.clear();
        assert!(session.can_undo_clear());
        assert!(samples(&session).is_empty());
        session.consume();
        worker.push(&[&mut [0.5; 32]]);
        session.pause();
        assert_eq!(samples(&session).len(), 32);
        let epoch = session.timeline_epoch();
        session.undo_clear();
        // Between the two there is a short fade.
        let both = samples(&session);
        assert_eq!(both.len(), 64);
        assert_eq!((both[8], both[56]), (0.25, 0.5));
        assert_eq!(
            session.timeline_epoch(),
            epoch,
            "a new selection stays valid"
        );
        assert!(!session.can_undo_clear());

        // Too late, also while nothing is captured.
        session.clear();
        let later = Instant::now() + backtracking_core::UNDO_CLEAR;
        session
            .lock()
            .consumer
            .as_mut()
            .unwrap()
            .capture
            .expire_cleared(later);
        session.consume();
        assert!(!session.can_undo_clear());
        session.undo_clear();
        assert!(samples(&session).is_empty());
    }

    #[test]
    fn clear_followed_by_pause_cannot_restore_an_in_flight_block() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let worker = Worker::new(session.clone(), 1_000, 1, 256).unwrap();

        session.writer_active.store(true, Ordering::SeqCst);
        session.clear();
        // Model a callback that observed the old accepting flag but published after Clear.
        assert_eq!(worker.queue.push_interleaved(0, 1_000, &[0.5; 32]), 32);
        session.pause();
        session.writer_active.store(false, Ordering::SeqCst);

        assert!(session.is_paused());
        assert!(session.snapshot().unwrap().samples.is_empty());
    }

    #[test]
    fn pauses_without_recording_later_audio_and_appends_after_resuming() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let worker = Worker::new(session.clone(), 1_000, 1, 256).unwrap();

        worker.push(&[&mut [0.25; 32]]);
        session.pause();
        worker.push(&[&mut [0.5; 32]]);
        assert_eq!(session.snapshot().unwrap().samples, vec![0.25; 32]);

        session.resume();
        session.consume();
        worker.push(&[&mut [0.75; 32]]);
        session.pause();
        let recorded = session.snapshot().unwrap();
        assert_eq!(&recorded.samples[..32], &[0.25; 32]);
        assert_eq!(&recorded.samples[32..], &[0.75; 32]);
    }

    #[test]
    fn live_snapshot_includes_large_queued_block_without_stopping_capture() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let mut worker = Worker::new(session.clone(), 48_000, 1, 32_768).unwrap();
        worker.stop.store(true, Ordering::Relaxed);
        let thread = worker.thread.take().unwrap();
        thread.thread().unpark();
        thread.join().unwrap();

        worker.push(&[&mut vec![0.25; 40_000]]);
        let snapshot = session.snapshot_live().unwrap();
        assert_eq!(snapshot.frame_count(), 40_000);
        assert!(!session.is_paused());

        worker.push(&[&mut [0.75; 32]]);
        let latest = session.snapshot_live().unwrap();
        assert_eq!(latest.frame_count(), 40_032);
        assert_eq!(&latest.samples[40_000..], &[0.75; 32]);
        assert_eq!(snapshot.samples.last(), Some(&0.25));
    }

    #[test]
    fn recording_indicator_stops_when_host_stops_sending_audio() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let worker = Worker::new(session.clone(), 48_000, 1, 256).unwrap();

        worker.push(&[&mut [0.25; 32]]);
        session.consume();
        assert!(session.is_recording());

        let mut state = session.lock();
        let consumer = state.consumer.as_mut().unwrap();
        consumer.last_input = Some(Instant::now() - consumer.input_timeout);
        drop(state);
        assert!(!session.is_recording());
        assert_eq!(session.snapshot().unwrap().samples, vec![0.25; 32]);
    }

    #[test]
    fn idle_resume_does_not_pause_live_edits_or_release_an_explicit_pause() {
        for delay in AutoResumeDelay::ALL {
            let session = Session::new(SettingsStore::default());
            session.set_idle_resume(delay);
            session.begin_waveform_gesture();
            let after_delay = Instant::now() - Duration::from_secs(u64::from(delay.seconds()) + 1);
            session.lock().last_interaction = after_delay;
            session.consume();
            assert!(!session.is_paused());
            session.end_waveform_gesture(false);

            session.pause();
            session.begin_waveform_gesture();
            session.lock().last_interaction = after_delay;
            session.consume();
            assert!(session.is_paused());

            session.set_snapshot_selection(Some(10..20));
            session.end_waveform_gesture(true);
            session.lock().last_interaction = after_delay;
            session.consume();
            assert!(session.is_paused());

            session.cancel_waveform_selection();
            assert!(session.is_paused());
            session.resume();
            assert!(!session.is_paused());
        }
    }

    #[test]
    fn pinned_editing_material_shares_the_capture_pages_instead_of_copying_them() {
        let settings = SettingsStore::default();
        settings.lock().capture_input = CaptureInput::Both;
        settings.lock().retention = DurationChoice::Seconds10;
        let session = Arc::new(Session::new(settings));
        let mut worker = Worker::with_sidechain(session.clone(), 10, 2, 1, 256).unwrap();
        worker.stop.store(true, Ordering::Relaxed);
        let thread = worker.thread.take().unwrap();
        thread.thread().unpark();
        thread.join().unwrap();
        worker.push_block(&[&mut [0.25; 64], &mut [-0.25; 64]], &[&mut [0.75; 64]], None);
        session.consume();
        session.begin_waveform_gesture();
        session.consume();
        let editing = session.editing_snapshot().unwrap();
        assert_eq!(editing.snapshots.len(), 2);
        assert_eq!(editing.snapshots[0].frame_range(), 0..64);
        // 64 frames at 10 Hz are six complete one-second pages and one still open.
        let pinned = editing.snapshots[0].capture();
        assert_eq!(pinned.page_count(), 7);
        assert_eq!(pinned.shared_pages(editing.snapshots[1].capture()), 7);
        let live = session.lock().consumer.as_ref().unwrap().capture.freeze();
        assert_eq!(pinned.shared_pages(&live), 6, "pinning copied the capture's pages");
        assert_eq!(editing.snapshots[0].snapshot().samples, [0.25, -0.25].repeat(64));
        assert_eq!(editing.snapshots[1].snapshot().samples, [0.75; 64]);
    }

    #[test]
    fn waveform_gesture_keeps_recording_and_pins_both_original_tracks() {
        let settings = SettingsStore::default();
        settings.lock().capture_input = CaptureInput::Both;
        settings.lock().retention = DurationChoice::Seconds10;
        let session = Arc::new(Session::new(settings));
        let mut worker = Worker::with_sidechain(session.clone(), 10, 2, 1, 256).unwrap();
        worker.stop.store(true, Ordering::Relaxed);
        let thread = worker.thread.take().unwrap();
        thread.thread().unpark();
        thread.join().unwrap();
        worker.push_block(&[&mut [0.25; 64], &mut [-0.25; 64]], &[&mut [0.75; 64]], None);
        session.consume();
        session.begin_waveform_gesture();
        assert!(!session.is_paused(), "selection must not stop the producer");
        assert!(session.accepting.load(Ordering::SeqCst));
        assert!(session.positioned_snapshots(false).is_none(), "pending edits must not export a live replacement");
        session.consume();
        session.set_snapshot_selection(Some(8..24));
        session.end_waveform_gesture(true);
        worker.push_block(&[&mut [0.5; 256], &mut [-0.5; 256]], &[&mut [0.9; 256]], None);
        session.consume();
        assert!(!session.is_paused());
        let live = session.positioned_snapshots(true).unwrap().1;
        assert!(live[0].first_frame() > 24, "the live ring must continue past the old selection");
        let job = session.snapshot_for_shortcut().unwrap();
        assert_eq!(job.range, 8..24);
        assert_eq!(job.snapshots[0].snapshot().frames(job.relative.clone()).unwrap(), [0.25, -0.25].repeat(16));
        assert_eq!(job.snapshots[1].snapshot().frames(job.relative.clone()).unwrap(), [0.75; 16]);
        assert!(!session.is_paused());
    }

    #[test]
    fn waveform_gesture_does_not_release_an_explicit_pause() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let mut worker = Worker::new(session.clone(), 1_000, 1, 256).unwrap();
        worker.stop.store(true, Ordering::Relaxed);
        let thread = worker.thread.take().unwrap();
        thread.thread().unpark();
        thread.join().unwrap();
        worker.push(&[&mut [0.25; 32]]);
        session.pause();
        session.begin_waveform_gesture();
        session.consume();
        session.set_snapshot_selection(Some(8..20));
        session.end_waveform_gesture(true);
        session.cancel_waveform_selection();
        assert!(session.is_paused());
        worker.push(&[&mut [0.5; 32]]);
        assert_eq!(session.snapshot().unwrap().samples, [0.25; 32]);
    }

    #[test]
    fn editing_commands_and_paint_reads_return_while_the_capture_mutex_is_busy() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let (locked, ready) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let busy = session.clone();
        let thread = thread::spawn(move || {
            let _guard = busy.lock();
            locked.send(()).unwrap();
            let _ = wait.recv_timeout(Duration::from_millis(250));
        });
        ready.recv().unwrap();
        let started = Instant::now();
        session.mark_interaction();
        let mut settings = session.settings();
        settings.retain_silence = true;
        session.update_editor_settings(settings);
        assert!(session.settings().retain_silence);
        assert!(session.continuous_processing_requested());
        let mut settings = session.settings();
        settings.retain_silence = false;
        settings.sender_enabled = true;
        session.update_editor_settings(settings);
        assert!(!session.settings().retain_silence);
        assert!(session.continuous_processing_requested());
        session.begin_waveform_gesture();
        assert!(session.editing_pending());
        assert!(session.positioned_snapshots(false).is_none());
        session.set_snapshot_selection(Some(8..20));
        session.end_waveform_gesture(true);
        session.cancel_waveform_selection();
        assert!(!session.is_paused());
        assert!(!session.is_recording());
        let _ = session.meter_readings();
        let _ = session.timeline_epoch();
        let _ = session.sidechain_available();
        let _ = session.host_track_name();
        session.request_snapshot();
        let mut peaks = std::array::from_fn(|_| WaveformPeaks::default());
        peaks[0].maximum.fill(0.75);
        assert!(session.try_waveform_in_range_with_bins(
            WaveformLayout::Merged, None, 128, &mut peaks,
        ).is_none());
        assert!(peaks[0].maximum.iter().all(|&sample| sample == 0.75));
        let elapsed = started.elapsed();
        let _ = release.send(());
        thread.join().unwrap();
        assert!(elapsed < Duration::from_millis(50), "UI waited for the capture mutex: {elapsed:?}");
        assert_eq!(session.snapshot_requests.lock().unwrap().try_recv().unwrap(), session.timeline_epoch());
        session.consume();
        assert!(!session.editing_pending());
        assert!(session.editing_snapshot().is_none());
    }

    #[test]
    fn play_and_shorter_history_keep_the_original_edit_material() {
        let settings = SettingsStore::default();
        settings.lock().retention = DurationChoice::Minutes3;
        let session = Arc::new(Session::new(settings));
        let mut worker = Worker::new(session.clone(), 100, 1, 256).unwrap();
        worker.stop.store(true, Ordering::Relaxed);
        let thread = worker.thread.take().unwrap();
        thread.thread().unpark();
        thread.join().unwrap();
        worker.push(&[&mut [0.25; 2000]]);
        session.consume();
        session.begin_waveform_gesture();
        session.consume();
        session.set_snapshot_selection(Some(8..24));
        session.end_waveform_gesture(true);
        session.consume();
        session.pause();
        session.resume();
        assert!(!session.is_paused());
        assert_eq!(session.lock().selection, Some(8..24));
        session.set_retention(DurationChoice::Seconds10);
        session.consume();
        assert_eq!(session.positioned_snapshots(true).unwrap().1[0].first_frame(), 1000);
        let job = session.snapshot_for_shortcut().unwrap();
        assert_eq!(job.range, 8..24);
        assert_eq!(job.snapshots[0].snapshot().frames(job.relative).unwrap(), [0.25; 16]);
    }

    #[test]
    fn clear_and_input_changes_cancel_old_edit_tokens_and_queued_actions() {
        let settings = SettingsStore::default();
        settings.lock().capture_input = CaptureInput::Both;
        let session = Arc::new(Session::new(settings));
        let mut worker = Worker::with_sidechain(session.clone(), 1_000, 1, 1, 256).unwrap();
        worker.stop.store(true, Ordering::Relaxed);
        let thread = worker.thread.take().unwrap();
        thread.thread().unpark();
        thread.join().unwrap();
        worker.push_block(&[&mut [0.25; 32]], &[&mut [0.75; 32]], None);
        session.consume();
        session.begin_waveform_gesture();
        session.consume();
        session.set_snapshot_selection(Some(8..20)); // Queued against the old epoch.
        let epoch = session.timeline_epoch();
        session.clear();
        session.consume();
        assert!(session.timeline_epoch() != epoch);
        assert!(!session.lock().gesture_active);
        assert!(session.lock().selection.is_none());
        assert!(session.editing_snapshot().is_none());
        assert!(!session.editing_pending());

        session.begin_waveform_gesture();
        session.consume();
        let epoch = session.timeline_epoch();
        session.settings.lock().capture_input = CaptureInput::Sidechain;
        session.consume();
        assert!(session.timeline_epoch() != epoch);
        assert!(!session.lock().gesture_active);
        assert!(session.lock().selection.is_none());
        assert!(session.editing_snapshot().is_none());
        assert!(!session.editing_pending());
    }

    #[test]
    fn a_one_second_producer_backlog_survives_a_busy_capture_worker() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let mut worker = Worker::new(session.clone(), 48_000, 2, 256).unwrap();
        worker.stop.store(true, Ordering::Relaxed);
        let thread = worker.thread.take().unwrap();
        thread.thread().unpark();
        thread.join().unwrap();
        for _ in 0..250 {
            worker.push(&[&mut [0.25; 192], &mut [-0.25; 192]]);
        }
        while worker.queue.pending_packets() > 0 { session.consume(); }
        assert_eq!(session.dropped_frames(), 0);
        assert_eq!(session.snapshot_live().unwrap().frame_count(), 48_000);
    }

    #[test]
    fn tiny_host_packets_keep_a_full_second_of_backlog_without_metadata_loss() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let mut worker = Worker::new(session.clone(), 96_000, 2, 16).unwrap();
        worker.stop.store(true, Ordering::Relaxed);
        let thread = worker.thread.take().unwrap();
        thread.thread().unpark();
        thread.join().unwrap();
        for _ in 0..6000 { worker.push(&[&mut [0.25; 16], &mut [-0.25; 16]]); }
        while worker.queue.pending_packets() > 0 { session.consume(); }
        assert_eq!(session.dropped_frames(), 0);
        assert_eq!(session.snapshot_live().unwrap().frame_count(), 96_000);
    }

    #[test]
    fn tiny_host_packets_are_consumed_faster_than_the_normal_poll_arrival_rate() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let mut worker = Worker::new(session.clone(), 96_000, 2, 16).unwrap();
        worker.stop.store(true, Ordering::Relaxed);
        let thread = worker.thread.take().unwrap();
        thread.thread().unpark();
        thread.join().unwrap();
        // A 96 kHz host publishes 24 sixteen-frame packets per four milliseconds.
        for _ in 0..250 {
            for _ in 0..24 { worker.push(&[&mut [0.25; 16], &mut [-0.25; 16]]); }
            session.consume();
        }
        assert_eq!(worker.queue.pending_packets(), 0, "normal host input must not build an ever-growing backlog");
        assert_eq!(session.dropped_frames(), 0);
        assert_eq!(session.snapshot_live().unwrap().frame_count(), 96_000);
    }

    #[test]
    fn auto_resume_off_keeps_gesture_audio_and_respects_manual_pause() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let mut worker = Worker::new(session.clone(), 1_000, 1, 256).unwrap();
        // Verify the first block after release without relying on the periodic worker.
        worker.stop.store(true, Ordering::Relaxed);
        let thread = worker.thread.take().unwrap();
        thread.thread().unpark();
        thread.join().unwrap();
        session.set_idle_resume(AutoResumeDelay::Off);
        session.begin_waveform_gesture();
        session.consume();
        assert!(!session.is_paused());
        worker.push(&[&mut [0.25; 32]]);

        session.end_waveform_gesture(false);
        assert!(!session.is_paused());
        worker.push(&[&mut [0.5; 32]]);

        session.pause();
        assert_eq!(session.snapshot().unwrap().samples, [vec![0.25; 32], vec![0.5; 32]].concat());
        session.consume();
        assert!(session.is_paused());
        session.end_waveform_gesture(false);
        assert!(session.is_paused());
        session.resume();
        assert!(!session.is_paused());
    }

    #[test]
    fn a_dialog_left_behind_by_its_editor_does_not_keep_capture_paused() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let mut worker = Worker::new(session.clone(), 1_000, 1, 256).unwrap();
        worker.stop_background_for_test();
        let open = Arc::new(AtomicBool::new(true));
        let showing = open.clone();
        session.set_editor_open(Arc::new(move || showing.load(Ordering::Relaxed)));
        session.pause();
        session.set_gesture_active(true);
        session.consume();
        for (closed, paused) in [(false, true), (true, false)] {
            open.store(!closed, Ordering::Relaxed);
            session.lock().last_interaction = Instant::now() - Duration::from_secs(11);
            session.consume();
            assert_eq!(session.is_paused(), paused);
        }
    }

    #[test]
    fn legacy_idle_resume_values_do_not_enable_immediate_resume() {
        let settings = SettingsStore::default();
        for value in ["0", "10", "20", "30"] {
            settings.set(BTreeMap::from([(
                "idle_resume_seconds".into(),
                value.into(),
            )]));
            assert_eq!(settings.lock().idle_resume, AutoResumeDelay::Seconds10);
        }
    }

    #[test]
    fn mono_sidechain_and_stereo_main_share_bounds_without_changing_input() {
        let settings = SettingsStore::default();
        settings.lock().capture_input = CaptureInput::Both;
        let session = Arc::new(Session::new(settings));
        let worker = Worker::with_sidechain(session.clone(), 1_000, 2, 1, 256).unwrap();
        let mut left = [0.25; 32];
        let mut right = [-0.25; 32];
        let mut side = [0.75; 32];
        worker.push_block(&[&mut left, &mut right], &[&mut side], Some((0., 16.)));
        worker.push_block(&[&mut left, &mut right], &[], Some((0., 16.)));
        session.pause();
        let (_, snapshots) = session.positioned_snapshots(false).unwrap();
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].frame_range(), snapshots[1].frame_range());
        assert_eq!(snapshots[0].snapshot().samples, [0.25, -0.25].repeat(64));
        assert_eq!(&snapshots[1].snapshot().samples[..32], &[0.75; 32]);
        assert_eq!(&snapshots[1].snapshot().samples[32..], &[0.; 32]);
        assert_eq!(left, [0.25; 32]);
        assert_eq!(right, [-0.25; 32]);
        let mut peaks = std::array::from_fn(|_| WaveformPeaks::default());
        let wave = session.waveform_in_range(WaveformLayout::Merged, Some(5..25), &mut peaks);
        assert_eq!(wave.bar_markers, [0, 16, 32, 48]);
        assert_eq!(wave.channels, 2);
        assert_eq!(wave.b_channels, Some(1));
        assert_eq!(peaks[1].maximum, [0.75; WAVEFORM_BINS]);
    }

    #[test]
    fn waveform_resolution_follows_requested_bins_without_changing_capture() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let worker = Worker::new(session.clone(), 1_000, 1, 256).unwrap();
        let mut samples = [0.25; 128];
        samples[63] = 0.9;
        worker.push(&[&mut samples]);
        session.pause();
        let original = session.snapshot().unwrap();
        let mut peaks = std::array::from_fn(|_| WaveformPeaks::default());
        for bins in [32, 1024, 128] {
            let timeline = session.waveform_in_range_with_bins(
                WaveformLayout::Merged, None, bins, &mut peaks,
            );
            assert_eq!(timeline.frames, original.frame_range());
            assert_eq!(peaks[0].minimum.len(), bins);
            assert_eq!(peaks[0].maximum.len(), bins);
            assert_eq!(peaks[0].maximum.iter().copied().fold(0.0_f32, f32::max), 0.9);
            assert_eq!(session.snapshot().unwrap(), original);
        }
    }

    #[test]
    fn snapshot_hotkey_exports_a_selection_and_resumes_even_without_editor() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let worker = Worker::new(session.clone(), 1_000, 1, 256).unwrap();
        worker.push(&[&mut [0.25; 32]]);
        session.consume();
        session.begin_waveform_gesture();
        session.consume();
        session.set_snapshot_selection(Some(8..20));
        session.end_waveform_gesture(true);
        session.consume();
        let job = session.snapshot_for_shortcut().unwrap();
        assert_eq!(job.range, 8..20);
        assert_eq!(job.relative, 8..20);
        assert!(!session.is_paused());
        worker.push(&[&mut [0.75; 32]]);
        let next = session.snapshot_for_shortcut().unwrap();
        assert_eq!(next.range, 0..64);
        assert!(!session.is_paused());
    }

    #[test]
    fn snapshot_hotkey_writes_a_selection_with_its_fades_and_the_whole_history_without() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let worker = Worker::new(session.clone(), 48_000, 1, 256).unwrap();
        worker.push(&[&mut [0.25; 32]]);
        session.consume();
        session.begin_waveform_gesture();
        session.consume();
        session.set_snapshot_edit(Some(8..20), Fades::new(3, 5));
        session.end_waveform_gesture(true);
        session.consume();
        let job = session.snapshot_for_shortcut().unwrap();
        assert_eq!((job.range.clone(), job.fades), (8..20, Fades::new(3, 5)));

        let output = std::env::temp_dir().join(format!(
            "backtracking-faded-snapshot-test-{}", std::process::id(),
        ));
        let mut settings = job.settings.clone();
        settings.saved_dir = output.clone();
        let (_, _, written) = SnapshotJob { settings, ..job }.write();
        let wav = std::fs::read(&written.unwrap()[0]).unwrap();
        let data = wav.windows(4).position(|chunk| chunk == b"data").unwrap() + 8;
        let samples: Vec<_> = wav[data..]
            .chunks_exact(4)
            .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
            .collect();
        assert_eq!(samples.len(), 12);
        assert_eq!((samples[0], samples[11]), (0.0, 0.0));
        assert_eq!(&samples[3..7], &[0.25; 4]);
        std::fs::remove_dir_all(output).unwrap();

        // Without a selection the whole history is written, unfaded.
        worker.push(&[&mut [0.75; 32]]);
        assert_eq!(session.snapshot_for_shortcut().unwrap().fades, Fades::NONE);
    }

    #[test]
    fn local_snapshot_writes_full_history_without_sender_and_preserves_a_later_selection() {
        let output = std::env::temp_dir().join(format!(
            "backtracking-local-snapshot-test-{}", std::process::id(),
        ));
        let settings = SettingsStore::default();
        settings.lock().saved_dir = output.clone();
        settings.lock().capture_input = CaptureInput::Both;
        let session = Arc::new(Session::new(settings));
        let mut worker = Worker::with_sidechain(session.clone(), 48_000, 1, 1, 256).unwrap();
        worker.stop.store(true, Ordering::Relaxed);
        let thread = worker.thread.take().unwrap();
        thread.thread().unpark();
        thread.join().unwrap();
        let mut sender = SenderWorker::new(
            worker.sender_queue.clone(), worker.sender_active.clone(), 48_000, 1, 1,
        );
        sender.retry_at = Instant::now() + Duration::from_secs(60);
        worker.push_block(&[&mut [0.25; 32]], &[&mut [0.75; 32]], None);
        session.consume();
        session.request_snapshot();

        // A new gesture between the UI request and the worker must neither
        // narrow the requested full snapshot nor get cancelled by that save.
        session.begin_waveform_gesture();
        session.set_snapshot_selection(Some(8..20));
        session.end_waveform_gesture(true);
        worker.push_block(&[&mut [0.5; 32]], &[&mut [0.9; 32]], None);
        sender.update(&session);
        assert!(sender.endpoint.is_none());
        assert!(!sender.active.load(Ordering::Relaxed));
        assert!(!session.is_paused());
        assert_eq!(session.lock().selection, Some(8..20));
        assert_eq!(session.editing_snapshot().unwrap().timeline.frames, 0..32);
        let deadline = Instant::now() + Duration::from_secs(5);
        let (epoch, range, result) = loop {
            if let Some(result) = session.take_snapshot_result() { break result; }
            assert!(Instant::now() < deadline, "background snapshot writer timed out");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(epoch, session.timeline_epoch());
        assert_eq!(range, 0..64);
        let paths = result.unwrap();
        assert_eq!(paths.len(), 2);
        for (path, expected) in paths.iter().zip([
            [vec![0.25_f32; 32], vec![0.5; 32]].concat(),
            [vec![0.75_f32; 32], vec![0.9; 32]].concat(),
        ]) {
            let wav = std::fs::read(path).unwrap();
            let data = wav.windows(4).position(|chunk| chunk == b"data").unwrap() + 8;
            let actual: Vec<_> = wav[data..].chunks_exact(4)
                .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap())).collect();
            assert_eq!(actual, expected);
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(output).unwrap();
    }

    #[test]
    fn a_shortcut_snapshot_is_written_in_full_before_the_plugin_goes() {
        let output = std::env::temp_dir().join(format!(
            "backtracking-last-snapshot-test-{}", std::process::id(),
        ));
        let settings = SettingsStore::default();
        settings.lock().saved_dir = output.clone();
        let session = Arc::new(Session::new(settings));
        let mut worker = Worker::new(session.clone(), 48_000, 1, 1_024).unwrap();
        worker.stop_background_for_test();
        for _ in 0..200 {
            worker.push(&[&mut [0.25; 1_024]]);
            session.consume();
        }
        // The host takes the plug-in away the moment the shortcut is pressed.
        let job = session.snapshot_for_shortcut().unwrap();
        session.queue_snapshot(job);
        drop(worker);
        assert_eq!(Arc::strong_count(&session), 1);
        drop(session);

        let saved: Vec<_> = std::fs::read_dir(&output).unwrap().map(|file| file.unwrap().path())
            .collect();
        let [path] = &saved[..] else { panic!("{saved:?}") };
        let wav = std::fs::read(path).unwrap();
        let data = wav.windows(4).position(|chunk| chunk == b"data").unwrap() + 4;
        let length = u32::from_le_bytes(wav[data..data + 4].try_into().unwrap()) as usize;
        assert_eq!((length, wav.len()), (200 * 1_024 * 4, data + 4 + length));
        std::fs::remove_dir_all(output).unwrap();
    }

    #[test]
    fn a_preview_stops_once_its_editor_has_closed() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let worker = Worker::new(session.clone(), 48_000, 1, 256).unwrap();
        for _ in 0..100 {
            worker.push(&[&mut [0.25; 256]]);
        }
        let open = Arc::new(AtomicBool::new(true));
        let showing = open.clone();
        session.set_editor_open(Arc::new(move || showing.load(Ordering::Relaxed)));
        let deadline = Instant::now() + Duration::from_secs(5);
        let track = loop {
            if let Some(job) = session.snapshot_for_shortcut().filter(|job| job.range.end > 9_600) {
                break job.snapshots[0].clone();
            }
            assert!(Instant::now() < deadline, "the capture thread took no audio");
            thread::sleep(Duration::from_millis(5));
        };
        let lane = backtracking_core::waveform::PreviewLane {
            track: &track,
            route: backtracking_core::ChannelRoute::Merged,
            selected: None,
            group: None,
        };
        session.preview.play(
            backtracking_core::Preview::with_channels(&[lane], 0..9_600, None, false, Fades::NONE)
                .unwrap(),
        );
        // The open editor's preview is left alone for many passes of the capture thread.
        thread::sleep(Duration::from_millis(150));
        assert!(session.preview.is_occupied());
        open.store(false, Ordering::Relaxed);
        while session.preview.is_occupied() {
            assert!(Instant::now() < deadline, "the preview outlived its editor");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn snapshot_hotkey_observes_editor_commands_between_worker_ticks() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let mut worker = Worker::new(session.clone(), 1_000, 1, 256).unwrap();
        worker.stop.store(true, Ordering::Relaxed);
        let thread = worker.thread.take().unwrap();
        thread.thread().unpark();
        thread.join().unwrap();
        worker.push(&[&mut [0.25; 32]]);
        session.consume();
        session.begin_waveform_gesture();
        session.consume();

        // The UI finished its drag after the audio worker's latest consume().
        session.set_snapshot_selection(Some(8..20));
        session.end_waveform_gesture(true);
        let job = session.snapshot_for_shortcut().unwrap();
        assert_eq!(job.range, 8..20);
        assert_eq!(job.snapshots[0].snapshot().frames(job.relative).unwrap(), [0.25; 12]);

        session.begin_waveform_gesture();
        session.consume();
        session.set_snapshot_selection(Some(5..10));
        session.end_waveform_gesture(true);
        session.consume();
        // Cancel also takes effect before a later consume(), so it cannot save
        // the selection that the user has already dismissed.
        session.cancel_waveform_selection();
        worker.push(&[&mut [0.75; 32]]);
        let job = session.snapshot_for_shortcut().unwrap();
        assert_eq!(job.range, 0..64);
        assert_eq!(job.snapshots[0].snapshot().frames(32..64).unwrap(), [0.75; 32]);
    }

    #[test]
    fn snapshot_hotkey_waits_for_pinned_material_and_a_finished_gesture() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let mut worker = Worker::new(session.clone(), 1_000, 1, 256).unwrap();
        worker.stop.store(true, Ordering::Relaxed);
        let thread = worker.thread.take().unwrap();
        thread.thread().unpark();
        thread.join().unwrap();
        let mut sender = SenderWorker::new(
            worker.sender_queue.clone(), worker.sender_active.clone(), 1_000, 1, 0,
        );
        worker.push(&[&mut [0.25; 32]]);
        session.consume();
        session.begin_waveform_gesture();
        sender.pending_snapshots = 1;
        sender.pending_snapshot_epoch = Some(session.timeline_epoch());
        assert!(sender.take_ready_snapshot(&session).is_none());
        assert_eq!(sender.pending_snapshots, 1, "pinning must not consume the shortcut");
        worker.push(&[&mut [0.75; 32]]);
        session.consume();
        assert!(sender.take_ready_snapshot(&session).is_none());
        assert_eq!(sender.pending_snapshots, 1, "an active drag must not save the live buffer");
        session.set_snapshot_selection(Some(8..20));
        session.end_waveform_gesture(true);
        let job = sender.take_ready_snapshot(&session).unwrap();
        assert_eq!(job.range, 8..20);
        assert_eq!(job.snapshots[0].snapshot().frames(job.relative).unwrap(), [0.25; 12]);
        assert_eq!(sender.pending_snapshots, 0);
        assert!(sender.take_ready_snapshot(&session).is_none());
        assert!(!session.is_paused());

        // Clear changes the material generation. A deferred request cannot
        // accidentally save audio that arrived after that operation.
        session.begin_waveform_gesture();
        sender.pending_snapshots = 1;
        sender.pending_snapshot_epoch = Some(session.timeline_epoch());
        assert!(sender.take_ready_snapshot(&session).is_none());
        session.clear();
        worker.push(&[&mut [0.9; 32]]);
        session.consume();
        assert!(sender.take_ready_snapshot(&session).is_none());
        assert_eq!(sender.pending_snapshots, 0);

        // A request with no available audio is consumed, never postponed until
        // unrelated audio is recorded later.
        session.clear();
        sender.pending_snapshots = 1;
        sender.pending_snapshot_epoch = Some(session.timeline_epoch());
        assert!(sender.take_ready_snapshot(&session).is_none());
        assert_eq!(sender.pending_snapshots, 0);
    }

    #[test]
    fn the_capture_thread_backs_off_only_after_the_host_has_been_quiet_for_a_while() {
        let start = Instant::now();
        let at = |milliseconds| start + Duration::from_millis(milliseconds);
        let mut pace = Pace::starting_at(start);
        assert_eq!(pace.wait(false, at(0)), ACTIVE_WAIT);
        // Blocks of 8192 frames at 44.1 kHz arrive 186 ms apart and keep the short wait.
        for block in 1..=10 {
            assert_eq!(pace.wait(true, at(block * 186)), ACTIVE_WAIT);
            assert_eq!(pace.wait(false, at(block * 186 + 180)), ACTIVE_WAIT);
        }
        let last = 1_860;
        assert_eq!(pace.wait(false, at(last + 249)), ACTIVE_WAIT);
        assert_eq!(pace.wait(false, at(last + 250)), IDLE_WAIT);
        assert_eq!(pace.wait(false, at(last + 60_000)), IDLE_WAIT);
        // The first block after a stop returns to the short wait at once.
        assert_eq!(pace.wait(true, at(last + 60_050)), ACTIVE_WAIT);
    }

    #[test]
    fn the_queue_holds_far_more_than_the_longest_wait_at_every_sample_rate() {
        // Twice the idle wait leaves room for a late wake-up of the capture thread.
        let wait = (2 * IDLE_WAIT).as_secs_f64();
        for rate in [8_000u32, 44_100, 48_000, 96_000, 192_000, 384_000, 768_000] {
            for max_buffer in [1u32, 16, 64, 512, 8_192, 65_536] {
                let (frames, slots) = queue_capacity(rate, max_buffer);
                let backlog = (f64::from(rate) * wait).ceil() as usize;
                assert!(frames >= 8 * backlog, "{rate} Hz: {frames} frames");
                // Even a host that delivered single-frame blocks would fit, up to
                // 384 kHz. Above that the slot count is capped and two frames do.
                let smallest_block = if rate <= 384_000 { 1 } else { 2 };
                assert!(slots >= backlog.div_ceil(smallest_block), "{rate} Hz: {slots} slots");
            }
        }
        assert_eq!(queue_capacity(48_000, 512), (131_072, 8_192));
    }

    #[test]
    fn editor_commands_end_the_capture_threads_wait_and_the_audio_callback_never_does() {
        let session = Session::new(SettingsStore::default());
        // Stand in for the capture thread: a wake-up makes the next park return at once.
        session.set_consumer_thread(thread::current());
        let woken = || {
            let started = Instant::now();
            thread::park_timeout(Duration::from_secs(5));
            started.elapsed() < Duration::from_secs(2)
        };
        let commands: [(&str, &dyn Fn()); 7] = [
            ("snapshot", &|| session.request_snapshot()),
            ("resume", &|| session.resume()),
            ("clear", &|| session.clear()),
            ("gesture", &|| session.begin_waveform_gesture()),
            ("selection", &|| session.set_snapshot_selection(None)),
            ("retention", &|| session.set_retention(DurationChoice::Seconds60)),
            ("settings", &|| session.update_editor_settings(session.settings())),
        ];
        for (name, command) in commands {
            command();
            assert!(woken(), "{name} left the capture thread waiting");
        }

        // What the audio callback calls only stores atomics. A wait can also end early for no
        // reason, so one of a few has to last.
        let lasted = (0..5).any(|_| {
            session.set_host_tempo(Some(120.0));
            let _ = session.continuous_processing_requested();
            let started = Instant::now();
            thread::park_timeout(Duration::from_millis(150));
            started.elapsed() >= Duration::from_millis(100)
        });
        assert!(lasted);
    }

    #[test]
    fn a_replaced_worker_does_not_take_the_new_workers_wake_handle_with_it() {
        let session = Arc::new(Session::new(SettingsStore::default()));
        let old = Worker::new(session.clone(), 48_000, 2, 256).unwrap();
        let new = Worker::new(session.clone(), 48_000, 2, 256).unwrap();
        let new_thread = new.thread.as_ref().unwrap().thread().id();
        drop(old);
        let registered = session.consumer_thread.lock().unwrap().as_ref().map(thread::Thread::id);
        assert_eq!(registered, Some(new_thread));
        drop(new);
        assert!(session.consumer_thread.lock().unwrap().is_none());
    }
}
