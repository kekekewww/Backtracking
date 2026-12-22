use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, TryLockError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use backtracking_core::lanes::LaneChannel;
pub(crate) use backtracking_core::rows::LaneGroup;
use backtracking_core::{
    CaptureError, CaptureState, ChannelRoute, ChannelRouting, DurationChoice, FrozenTrack,
    FrozenPositionTrack,
    MeterReadings, SenderInfo, SenderReceiver, SynchronizedCapture, TimedPacket, WaveformView,
    discover_senders,
};

use backtracking_ui::text::{Language, tr, tr_with};

use crate::addons::{AddonHandle, AddonPositions, AddonSnapshot, AddonState};
use crate::messages::{self, with_detail};
use crate::position_timeline::PositionTimeline;
use crate::preferences::{
    Key, PreferenceWriter, Preferences, SourceGroupChoices, serialize_shown_groups,
    source_preference_key,
};
mod configure;
mod layout;
mod waveform;
#[cfg(test)]
mod waveform_tests;
use configure::lane_channels;
pub(crate) use layout::{LaneMeterReadings, lane_fits};
use layout::{lane_groups, lane_meter_readings, machine_history_budget_samples};
pub(crate) use waveform::ChannelWaveform;
use waveform::ChannelWaveforms;

pub(crate) use crate::loopback::{CaptureSource, SENDER_MARK};
use crate::loopback::{
    DataWake, Format, Loopback, PACKET_QUEUE_CAPACITY, QuietModeBarrier, now_ns,
};

const COMMON_RATE: u32 = 48_000;
const RETRY_DELAY: Duration = Duration::from_secs(2);
const SENDER_LAYOUT_POLL: Duration = Duration::from_millis(250);
/// A Sender source is a socket that nothing announces, so it is read on a timer:
/// quickly while its packets keep arriving and slowly while it is silent.
const SENDER_ACTIVE_POLL: Duration = Duration::from_millis(4);
const SENDER_IDLE_POLL: Duration = Duration::from_millis(20);
const SENDER_ACTIVE_WINDOW: Duration = Duration::from_millis(250);
/// New capture data asks the UI for a repaint at most this often, which is the
/// rate its refresh timer used to run at.
const UI_NOTIFY_INTERVAL: Duration = Duration::from_millis(80);
/// The least sample rate at which capture goes on when a device with a higher one takes over. A
/// headset's microphone runs at 16 kHz or less, and a better one is not recorded like that.
const LEAST_KEPT_RATE: u32 = 44_100;
/// How long the window waits for the worker to carry out a command, and for it to end when
/// the app closes. That takes milliseconds unless an audio driver hangs.
const WORKER_TIMEOUT: Duration = Duration::from_secs(5);

/// Asks the UI thread for one repaint. Safe to call from any thread.
pub(crate) type RepaintRequest = Arc<dyn Fn() + Send + Sync>;

/// What the capture worker shares with the UI besides the session itself.
struct UiLink {
    repaint: OnceLock<RepaintRequest>,
    /// False while nothing displays the waveform or the meters.
    watching: AtomicBool,
}

/// The parts of a session that the UI draws. The worker compares two of these
/// to decide whether the UI has anything new to show.
#[derive(Clone, Debug, Default, PartialEq)]
struct DisplayStamp {
    /// Everything except the waveform and the meters.
    status: u64,
    revision: u64,
    /// Tenths of a decibel, which is as fine as the readout shows, by lane.
    meters: Vec<Option<[i32; 3]>>,
}

impl DisplayStamp {
    fn of(state: &CaptureSession) -> Self {
        let capture = state.capture.as_ref().map(SynchronizedCapture::capture);
        let mut status = DefaultHasher::new();
        state.generation.hash(&mut status);
        state.is_paused().hash(&mut status);
        state.is_recording().hash(&mut status);
        state.can_undo_clear().hash(&mut status);
        state.error.hash(&mut status);
        state.mode_error.hash(&mut status);
        state.statuses.hash(&mut status);
        state.position_overflowed.hash(&mut status);
        state.started_over.hash(&mut status);
        for (lane, format) in state.formats.iter().enumerate() {
            format.as_ref().map(Arc::as_ptr).hash(&mut status);
            capture
                .and_then(|capture| {
                    capture.track_channels(state.capture_lanes.get(lane).copied()??)
                })
                .hash(&mut status);
        }
        Self {
            status: status.finish(),
            revision: state.revision,
            meters: state
                .capture_lanes
                .iter()
                .map(|&physical| {
                    capture
                        .and_then(|capture| capture.track_meter_readings(physical?))
                        .map(|meter| {
                            [meter.peak_dbfs, meter.vu, meter.momentary_lufs]
                                .map(|value| (value * 10.0).round() as i32)
                        })
                })
                .collect(),
        }
    }

    /// Waveform and meter changes only count while something displays them.
    fn differs(&self, shown: &Self, watching: bool) -> bool {
        self.status != shown.status
            || (watching && (self.revision != shown.revision || self.meters != shown.meters))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Notify {
    Now,
    Later(Duration),
    Idle,
}

/// Limits UI repaint requests to one per `UI_NOTIFY_INTERVAL`. The first change
/// after a quiet spell goes out at once and the last one is never dropped.
#[derive(Default)]
struct RepaintThrottle {
    last: Option<Instant>,
    dirty: bool,
}

impl RepaintThrottle {
    fn update(&mut self, changed: bool, now: Instant) -> Notify {
        self.dirty |= changed;
        if !self.dirty {
            return Notify::Idle;
        }
        match self.last.map(|last| now.saturating_duration_since(last)) {
            Some(since) if since < UI_NOTIFY_INTERVAL => Notify::Later(UI_NOTIFY_INTERVAL - since),
            _ => {
                self.dirty = false;
                self.last = Some(now);
                Notify::Now
            }
        }
    }
}

struct WorkerWait {
    paused: bool,
    sender_connected: bool,
    since_sender_packet: Option<Duration>,
    mode_retry_in: Option<Duration>,
    source_retry_in: Option<Duration>,
    /// Until cleared audio has to go, which a pause does not put off.
    undo_clear_left: Option<Duration>,
}

/// How long the capture worker may block before it has work that no command
/// or capture-thread wake announces. `None` blocks until one arrives.
fn worker_wait(state: &WorkerWait) -> Option<Duration> {
    if state.paused {
        return state.undo_clear_left;
    }
    let sender = state.sender_connected.then(|| {
        if state
            .since_sender_packet
            .is_some_and(|since| since < SENDER_ACTIVE_WINDOW)
        {
            SENDER_ACTIVE_POLL
        } else {
            SENDER_IDLE_POLL
        }
    });
    [
        sender,
        state.mode_retry_in,
        state.source_retry_in,
        state.undo_clear_left,
    ]
    .into_iter()
    .flatten()
    .min()
}

/// Wakes the capture worker when dropped, including during an unwind.
struct WakeOnDrop(DataWake);

impl Drop for WakeOnDrop {
    fn drop(&mut self) {
        (self.0)();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SourceSettings {
    pub(crate) source: CaptureSource,
    pub(crate) route: ChannelRoute,
}

impl Default for SourceSettings {
    fn default() -> Self {
        Self {
            source: CaptureSource::System,
            route: ChannelRoute::Merged,
        }
    }
}

struct Input {
    source: CaptureSource,
    stream: Stream,
}

struct PendingInput {
    source: CaptureSource,
    result: mpsc::Receiver<Result<Stream, String>>,
}

enum Stream {
    Wasapi(Loopback),
    Sender {
        receiver: Option<SenderReceiver>,
        format: Arc<Format>,
        id: String,
        error: Option<String>,
    },
}

impl Stream {
    fn open(source: CaptureSource, wake: DataWake, all_channels: bool) -> Result<Self, String> {
        match source {
            CaptureSource::Sender { id, .. } => {
                let receiver = SenderReceiver::connect(&id).map_err(|error| error.to_string())?;
                let format = Arc::new(
                    Format::sender(receiver.info.sample_rate, receiver.info.channels)
                        .with_sender_labels(receiver.labels()),
                );
                Ok(Self::Sender {
                    receiver: Some(receiver),
                    format,
                    id,
                    error: None,
                })
            }
            _ => Loopback::start(source, wake, all_channels).map(Self::Wasapi),
        }
    }

    fn format(&self) -> &Arc<Format> {
        match self {
            Self::Wasapi(stream) => &stream.format,
            Self::Sender { format, .. } => format,
        }
    }

    fn packet(&mut self, samples: &mut Vec<f32>, bars: &mut Vec<usize>) -> Option<TimedPacket> {
        bars.clear();
        match self {
            Self::Wasapi(stream) => stream.packet(samples),
            Self::Sender {
                receiver, error, ..
            } => match receiver.as_mut()?.packet(samples, bars) {
                Ok(packet) => packet.map(|packet| TimedPacket {
                    timestamp_ns: packet.timestamp_ns,
                    sample_rate: packet.sample_rate,
                    frames: packet.frames,
                    discontinuity: false,
                }),
                Err(problem) => {
                    *receiver = None;
                    *error = Some(problem.to_string());
                    None
                }
            },
        }
    }

    fn discard_pending(&mut self, samples: &mut Vec<f32>, bars: &mut Vec<usize>) {
        match self {
            Self::Wasapi(stream) => stream.discard_pending(samples),
            Self::Sender { .. } => {
                for _ in 0..PACKET_QUEUE_CAPACITY {
                    if self.packet(samples, bars).is_none() {
                        break;
                    }
                }
            }
        }
    }

    fn pause(&mut self) -> Result<(), String> {
        match self {
            Self::Wasapi(stream) => stream.pause(),
            Self::Sender { .. } => Ok(()),
        }
    }

    fn suspend(&mut self) {
        if let Self::Sender { receiver, .. } = self {
            *receiver = None;
        }
    }

    fn resume(&mut self) -> Result<(), String> {
        match self {
            Self::Wasapi(stream) => stream.resume(),
            Self::Sender {
                receiver,
                format,
                id,
                ..
            } => {
                let next = SenderReceiver::connect(id).map_err(|error| error.to_string())?;
                if next.info.sample_rate != format.sample_rate
                    || next.info.channels != format.channels
                    || (format.channels > 2 && next.labels() != format.sender_labels())
                {
                    return Err(tr("The Sender changed its audio format").into());
                }
                *receiver = Some(next);
                Ok(())
            }
        }
    }

    fn take_error(&mut self) -> Option<String> {
        match self {
            Self::Wasapi(stream) => stream.take_error(),
            Self::Sender { error, .. } => error.take(),
        }
    }

    fn set_retain_silence(&mut self, retain_silence: bool) -> Result<(), String> {
        match self {
            Self::Wasapi(stream) => stream.set_retain_silence(retain_silence),
            Self::Sender { .. } => Ok(()),
        }
    }

    fn prepare_retain_silence(
        &mut self,
        retain_silence: bool,
    ) -> Result<Option<QuietModeBarrier>, String> {
        match self {
            Self::Wasapi(stream) => stream.prepare_retain_silence(retain_silence).map(Some),
            Self::Sender { .. } => Ok(None),
        }
    }
}

/// The sources of lanes A, B, C, … in order: 1 to [`MAX_LANES`] of them, every one `Some` once
/// [`Controller::set_sources`] has taken the list. A `None` handed to it is a lane switched off,
/// which [`compact_sources`] removes.
pub(crate) type Sources = Vec<Option<SourceSettings>>;

pub(crate) use backtracking_core::MAX_LANES;

/// The lanes of `sources` that are on, in order, so a lane after one switched off moves up into
/// its place, as lane B moves into lane A. At most [`MAX_LANES`] are kept, and with none on, lane
/// A records system audio.
pub(crate) fn compact_sources(sources: Sources) -> Sources {
    let mut lanes: Sources = sources
        .into_iter()
        .filter(Option::is_some)
        .take(MAX_LANES)
        .collect();
    if lanes.is_empty() {
        lanes.push(Some(SourceSettings::default()));
    }
    lanes
}

fn requests_all_channels(sources: &Sources, source: &CaptureSource) -> bool {
    sources
        .iter()
        .flatten()
        .any(|lane| lane.source.same_source(source) && lane.route == ChannelRoute::AllChannels)
}

/// The entries every source list starts with: system audio and the default microphone.
const FIXED_SOURCES: usize = 2;

/// Lists plug-in senders right after the fixed entries. Someone switched each one on, and a
/// long list of devices and applications would otherwise push them out of the visible rows.
fn with_senders(mut sources: Vec<CaptureSource>, senders: Vec<SenderInfo>) -> Vec<CaptureSource> {
    let at = sources.len().min(FIXED_SOURCES);
    sources.splice(
        at..at,
        senders.into_iter().map(|sender| CaptureSource::Sender {
            id: sender.id,
            name: format!("{SENDER_MARK}{}", sender.name),
        }),
    );
    sources
}

fn sources_with_addons(
    sources: Vec<CaptureSource>,
    senders: Vec<SenderInfo>,
    snapshot: &AddonSnapshot,
) -> Vec<CaptureSource> {
    let owned: std::collections::HashSet<_> = snapshot
        .addons
        .iter()
        .flat_map(|addon| addon.sources.iter().map(|source| source.sender.as_str()))
        .collect();
    let mut sources = with_senders(
        sources,
        senders
            .into_iter()
            .filter(|sender| !owned.contains(sender.id.as_str()))
            .collect(),
    );
    let entries = snapshot
        .addons
        .iter()
        .filter(|addon| addon.state == AddonState::Running)
        .flat_map(|addon| {
            addon.sources.iter().map(|source| CaptureSource::Addon {
                addon_id: addon.id.clone(),
                source_id: source.id.clone(),
                name: source.name.clone(),
            })
        });
    let at = sources.len().min(FIXED_SOURCES);
    sources.splice(at..at, entries);
    sources
}

fn is_sender(source: &CaptureSource) -> bool {
    matches!(
        source,
        CaptureSource::Sender { .. } | CaptureSource::Addon { .. }
    )
}

fn effective_route(format: &Format, route: ChannelRoute) -> ChannelRoute {
    if route == ChannelRoute::AllChannels && format.channels <= 2 {
        ChannelRoute::Merged
    } else {
        route
    }
}

fn capture_channels(source: &CaptureSource, format: &Format, route: ChannelRoute) -> Option<usize> {
    if is_sender(source) && format.channels > 2 {
        ChannelRouting::Native.output_channels(format.channels, None)
    } else {
        format.route_channels(effective_route(format, route))
    }
}

fn route_samples(
    source: &CaptureSource,
    format: &Format,
    route: ChannelRoute,
    samples: &[f32],
    output: &mut Vec<f32>,
) {
    if is_sender(source) && format.channels > 2 {
        let _ = ChannelRouting::Native.route_interleaved(samples, format.channels, None, output);
    } else {
        format.route(effective_route(format, route), samples, output);
    }
}
type WaveformBuffers<'a> = (&'a mut [f32], &'a mut [f32]);
/// The frames held, those that were drawn, the sample rate and the bar lines among them.
type RenderedWaveforms = (Range<u64>, Range<u64>, u32, Vec<u64>);

pub(crate) struct EditSnapshot {
    /// The lanes of one frozen view. They share the capture's pages.
    pub(crate) snapshots: Arc<[FrozenTrack]>,
    /// Position history by logical lane, shared with this view until live writes diverge.
    pub(crate) positions: Vec<FrozenPositionTrack>,
    pub(crate) bar_markers: Vec<u64>,
    pub(crate) generation: u64,
    /// Group metadata is frozen with the audio, before a later format change. By logical lane.
    pub(crate) groups: Vec<Vec<LaneGroup>>,
    pub(crate) shown_groups: Vec<Option<String>>,
    /// Physical snapshot index to logical lane (A = 0, B = 1, C = 2, …).
    pub(crate) lanes: Vec<usize>,
}

enum CaptureCommand {
    SetSources(Sources),
    SetRetention(DurationChoice),
    SetRetainSilence(bool),
    SetShownGroups(SourceGroupChoices),
    Pause,
    Resume,
    Clear,
    UndoClear,
    #[cfg(test)]
    Snapshot {
        selection: Option<Range<u64>>,
        reply: mpsc::SyncSender<Option<Arc<[FrozenTrack]>>>,
    },
    EditSnapshot {
        reply: mpsc::SyncSender<Option<EditSnapshot>>,
    },
    /// A capture thread queued packets or an error, or a source finished opening.
    Wake,
    Shutdown,
}

struct Request {
    command: CaptureCommand,
    complete: Option<mpsc::SyncSender<SourceStatus>>,
}

/// What the UI reads of the session, by logical lane where a field has one value per lane.
#[derive(Default)]
struct SourceStatus {
    formats: Vec<Option<Arc<Format>>>,
    statuses: Vec<Option<String>>,
    error: Option<String>,
    paused: bool,
    recording: bool,
    can_undo_clear: bool,
    generation: u64,
    revision: u64,
    channels: Vec<Option<usize>>,
    meters: Vec<Option<MeterReadings>>,
    groups: Vec<Vec<LaneGroup>>,
    shown_groups: Vec<Option<String>>,
    effective_retention_seconds: Option<f64>,
    lanes: Vec<usize>,
}

impl SourceStatus {
    fn from_session(state: &CaptureSession) -> Self {
        let capture = state.capture.as_ref().map(SynchronizedCapture::capture);
        let physical = |lane: usize| state.capture_lanes.get(lane).copied().flatten();
        Self {
            formats: state.formats.clone(),
            statuses: (0..state.lane_count())
                .map(|lane| {
                    // Until the history holds only audio from after it.
                    let started_over = state.started_over[lane].filter(|&frame| {
                        capture.is_some_and(|capture| {
                            let kept = capture.effective_retention_frames() as u64;
                            capture.frame_range().end < frame + kept
                        })
                    });
                    state.statuses[lane]
                        .clone()
                        .or_else(|| {
                            state.falls_back_to_merged(lane).then(|| {
                                tr("All channels is unavailable. Using Merged.").into()
                            })
                        })
                        .or_else(|| {
                            started_over.map(|_| {
                                tr("This source came back in another format, so its history started over.").into()
                            })
                        })
                        .or_else(|| {
                        state.position_overflowed[lane].then(|| {
                            tr("Position history was trimmed to its memory limit.").into()
                        })
                    })
                })
                .collect(),
            error: state.error.clone().or_else(|| state.mode_error.clone()),
            paused: state.is_paused(),
            recording: state.is_recording(),
            can_undo_clear: state.can_undo_clear(),
            generation: state.generation,
            revision: state.revision,
            channels: (0..state.lane_count())
                .map(|lane| capture.and_then(|capture| capture.track_channels(physical(lane)?)))
                .collect(),
            meters: (0..state.lane_count())
                .map(|lane| {
                    capture.and_then(|capture| capture.track_meter_readings(physical(lane)?))
                })
                .collect(),
            groups: state.groups.clone(),
            shown_groups: state.current_shown_groups(),
            effective_retention_seconds: capture
                .map(|capture| capture.effective_retention_seconds()),
            lanes: state.active_lanes(),
        }
    }
}

#[derive(Default)]
struct ActivityRead {
    generation: u64,
    mask: Option<(u64, u64)>, // capture revision and active-channel bits
    pending: Option<mpsc::Receiver<Option<ActivityResult>>>,
    #[cfg(test)]
    worker_time: Duration,
}
struct ActivityResult {
    revision: u64,
    mask: u64,
    #[cfg(test)]
    worker_time: Duration,
}

pub(crate) struct Controller {
    sources: Sources,
    retention: DurationChoice,
    retain_silence: bool,
    source_status: SourceStatus,
    state: Arc<Mutex<CaptureSession>>,
    ui: Arc<UiLink>,
    commands: mpsc::Sender<Request>,
    worker: Option<JoinHandle<()>>,
    addons: Option<AddonHandle>,
    shown_groups: SourceGroupChoices,
    group_preferences: Option<PreferenceWriter>,
    channel_waveforms: Mutex<ChannelWaveforms>,
    /// By logical lane; a lane gets its entry when it is first read.
    activity: Mutex<Vec<ActivityRead>>,
    #[cfg(test)]
    channel_waveform_lock_ns: std::sync::atomic::AtomicU64,
}

impl Controller {
    #[cfg(test)]
    pub(crate) fn new() -> io::Result<Self> {
        Self::create(None)
    }

    pub(crate) fn with_addons(addons: AddonHandle) -> io::Result<Self> {
        Self::create(Some(addons))
    }

    fn create(addons: Option<AddonHandle>) -> io::Result<Self> {
        let (commands, requests) = mpsc::channel();
        // Many packets can arrive before the worker runs. One queued wake covers them all.
        let wake_pending = Arc::new(AtomicBool::new(false));
        let wake: DataWake = {
            let commands = commands.clone();
            let pending = Arc::clone(&wake_pending);
            Arc::new(move || {
                if !pending.swap(true, Ordering::AcqRel) {
                    let _ = commands.send(Request {
                        command: CaptureCommand::Wake,
                        complete: None,
                    });
                }
            })
        };
        if let Some(addons) = &addons {
            addons.subscribe(Arc::clone(&wake));
        }
        let mut session = CaptureSession::with_wake(wake);
        session.addons = addons.clone();
        let state = Arc::new(Mutex::new(session));
        let ui = Arc::new(UiLink {
            repaint: OnceLock::new(),
            watching: AtomicBool::new(true),
        });
        let worker_state = Arc::clone(&state);
        let worker_ui = Arc::clone(&ui);
        let channel_waveforms = Mutex::new(ChannelWaveforms::new(Arc::clone(&ui))?);
        let worker = thread::Builder::new()
            .name("backtracking-capture".into())
            .spawn(move || {
                CaptureSession::run(&worker_state, requests, &wake_pending, &worker_ui)
            })?;
        Ok(Self {
            sources: vec![Some(SourceSettings::default())],
            retention: DurationChoice::Seconds20,
            retain_silence: false,
            source_status: SourceStatus {
                paused: true,
                ..SourceStatus::default()
            },
            state,
            ui,
            commands,
            worker: Some(worker),
            addons,
            shown_groups: SourceGroupChoices::new(),
            group_preferences: None,
            channel_waveforms,
            activity: Default::default(),
            #[cfg(test)]
            channel_waveform_lock_ns: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Installs the way the capture worker asks for a repaint when what the UI
    /// draws has changed. Until then the UI only sees the changes it polls for.
    pub(crate) fn set_repaint(&self, repaint: RepaintRequest) {
        if let Some(addons) = &self.addons {
            addons.subscribe(Arc::clone(&repaint));
        }
        let _ = self.ui.repaint.set(repaint);
    }

    /// Tells the worker whether the waveform and meters are on screen. While
    /// they are not, only status changes ask for a repaint.
    pub(crate) fn set_watching(&self, watching: bool) {
        self.ui.watching.store(watching, Ordering::Relaxed);
    }

    /// The lanes' sources, A first: 1 to [`MAX_LANES`] of them, all `Some`.
    pub(crate) fn sources(&self) -> &Sources {
        &self.sources
    }

    /// How many lanes there are, from 1 to [`MAX_LANES`].
    pub(crate) fn lane_count(&self) -> usize {
        self.sources.len()
    }

    /// Records these lanes from now on: this is how a lane is added, removed, moved or given
    /// another source. The lanes that are off (`None`) are taken out first ([`compact_sources`]).
    /// When the list differs from the one held, the capture worker opens what is new, closes
    /// inputs no lane uses any more, and starts a new, empty history: every lane's retained
    /// audio, positions and channel groups are dropped, as when lane B changed before. Lanes
    /// that share a source share one input.
    pub(crate) fn set_sources(&mut self, sources: impl Into<Sources>) {
        let sources = compact_sources(sources.into());
        if self.sources != sources {
            self.sources = sources.clone();
            self.request(CaptureCommand::SetSources(sources));
            // A new source can recover from an earlier policy-control failure.
            let _ = self.commands.send(Request {
                command: CaptureCommand::SetRetainSilence(self.retain_silence),
                complete: None,
            });
        }
    }

    pub(crate) fn available_sources() -> Vec<CaptureSource> {
        with_senders(Loopback::available_sources(), discover_senders())
    }

    pub(crate) fn available_sources_with_addons(snapshot: &AddonSnapshot) -> Vec<CaptureSource> {
        sources_with_addons(Loopback::available_sources(), discover_senders(), snapshot)
    }

    pub(crate) fn addons(&self) -> Option<&AddonHandle> {
        self.addons.as_ref()
    }

    /// Enables persistent group choices using the same injected preferences as the recorder.
    pub(crate) fn set_group_preferences(&mut self, preferences: Preferences) -> io::Result<()> {
        let choices = preferences.load_shown_groups();
        self.group_preferences = Some(PreferenceWriter::new(preferences)?);
        self.set_shown_groups(choices);
        Ok(())
    }

    pub(crate) fn set_shown_groups(&mut self, choices: SourceGroupChoices) {
        self.shown_groups = choices.clone();
        self.request(CaptureCommand::SetShownGroups(choices));
    }

    pub(crate) fn lane_groups(&self, lane: usize) -> &[LaneGroup] {
        self.source_status
            .groups
            .get(lane)
            .map_or(&[], Vec::as_slice)
    }

    pub(crate) fn shown_group(&self, lane: usize) -> Option<&LaneGroup> {
        let id = self.source_status.shown_groups.get(lane)?.as_ref()?;
        self.lane_groups(lane).iter().find(|group| group.id == *id)
    }

    pub(crate) fn select_group(&mut self, lane: usize, id: &str) -> Result<(), String> {
        if !self.lane_groups(lane).iter().any(|group| group.id == id) {
            return Err(tr("This channel group is not available").into());
        }
        let source = &self
            .sources
            .get(lane)
            .and_then(Option::as_ref)
            .ok_or_else(|| tr("This lane has no source"))?
            .source;
        self.shown_groups
            .insert(source_preference_key(source), id.into());
        if let Some(writer) = &self.group_preferences {
            writer
                .save(
                    Key::ShownGroups,
                    &serialize_shown_groups(&self.shown_groups),
                )
                .map_err(|error| error.to_string())?;
        }
        self.request(CaptureCommand::SetShownGroups(self.shown_groups.clone()));
        Ok(())
    }

    pub(crate) fn group_preference_error(&self) -> Option<io::Error> {
        self.group_preferences
            .as_ref()
            .and_then(PreferenceWriter::poll_error)
    }

    /// Returns the newest completed mask for the displayed generation. Freezing
    /// pages and building cold channel peaks both happen on the activity worker.
    pub(crate) fn try_active_channels(&self, lane: usize) -> Option<u64> {
        if self.track_channels(lane)? <= 2 {
            return Some(0);
        }
        let generation = self.source_status.generation;
        let mut reads = self.activity.try_lock().ok()?;
        if reads.len() <= lane {
            reads.resize_with(lane + 1, ActivityRead::default);
        }
        let read = reads.get_mut(lane)?;
        if read.generation != generation {
            *read = ActivityRead {
                generation,
                ..Default::default()
            };
        }
        if let Some(pending) = &read.pending {
            match pending.try_recv() {
                Ok(Some(result)) => {
                    read.mask = Some((result.revision, result.mask));
                    #[cfg(test)]
                    {
                        read.worker_time = result.worker_time;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => return read.mask.map(|(_, mask)| mask),
                _ => {}
            }
            read.pending = None;
        }
        let last = read.mask.map(|(_, mask)| mask);
        if read
            .mask
            .is_some_and(|(rev, _)| rev >= self.source_status.revision)
        {
            return last;
        }
        if let Ok(worker) = self.channel_waveforms.try_lock() {
            let (send, result) = mpsc::channel();
            let state = Arc::downgrade(&self.state);
            if worker.try_queue(move || {
                let result = (|| {
                    let state = state.upgrade()?;
                    let state = lock(&state);
                    if state.generation != generation {
                        return None;
                    }
                    let revision = state.revision;
                    let physical = state.capture_lanes.get(lane).copied().flatten()?;
                    let track = state.capture.as_ref()?.capture().freeze().track(physical)?;
                    drop(state);
                    #[cfg(test)]
                    let start = Instant::now();
                    let mask = track.active_channels();
                    Some(ActivityResult {
                        revision,
                        mask,
                        #[cfg(test)]
                        worker_time: start.elapsed(),
                    })
                })();
                let _ = send.send(result);
            }) {
                read.pending = Some(result);
            }
        }
        last
    }

    pub(crate) fn route_available(&self, lane: usize, route: ChannelRoute) -> bool {
        if self
            .sources
            .get(lane)
            .and_then(Option::as_ref)
            .is_some_and(|s| is_sender(&s.source))
            && self
                .track_channels(lane)
                .is_some_and(|channels| channels > 2)
        {
            return route == ChannelRoute::Merged;
        }
        if let Some(format) = self
            .source_status
            .formats
            .get(lane)
            .and_then(Option::as_ref)
        {
            if route == ChannelRoute::AllChannels {
                return format.offers_all_channels();
            }
            return format.route_channels(route).is_some();
        }
        // Until a source opens, avoid rejecting a saved route that the device may support.
        !matches!(route, ChannelRoute::Center | ChannelRoute::AllChannels)
    }

    pub(crate) fn source_status(&self, lane: usize) -> Option<&str> {
        self.source_status
            .statuses
            .get(lane)
            .and_then(Option::as_deref)
    }

    /// Returns false when the capture worker was busy and the status is unchanged.
    pub(crate) fn poll(&mut self) -> bool {
        // Audio work can include a cold allocation, page release, or a snapshot
        // copy. A paint must retain the last complete metadata instead of
        // waiting for that work on the UI thread.
        let Some(state) = try_lock(&self.state) else {
            return false;
        };
        self.source_status = SourceStatus::from_session(&state);
        true
    }

    pub(crate) fn pause(&mut self) {
        self.request(CaptureCommand::Pause);
    }

    pub(crate) fn resume(&mut self) {
        self.request(CaptureCommand::Resume);
    }

    /// Empties the capture. For a while `undo_clear` brings the audio back.
    pub(crate) fn clear(&mut self) {
        self.request(CaptureCommand::Clear);
    }

    pub(crate) fn can_undo_clear(&self) -> bool {
        self.source_status.can_undo_clear
    }

    pub(crate) fn undo_clear(&mut self) {
        self.request(CaptureCommand::UndoClear);
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.source_status.paused
    }

    pub(crate) fn is_recording(&self) -> bool {
        self.source_status.recording
    }

    pub(crate) fn generation(&self) -> u64 {
        self.source_status.generation
    }

    #[cfg(test)]
    pub(crate) fn snapshots(&self, selection: Option<Range<u64>>) -> Option<Arc<[FrozenTrack]>> {
        self.request_snapshots(selection).recv().ok().flatten()
    }

    #[cfg(test)]
    pub(crate) fn request_snapshots(
        &self,
        selection: Option<Range<u64>>,
    ) -> mpsc::Receiver<Option<Arc<[FrozenTrack]>>> {
        let (reply, result) = mpsc::sync_channel(1);
        let _ = self.commands.send(Request {
            command: CaptureCommand::Snapshot { selection, reply },
            complete: None,
        });
        result
    }

    /// Asks the capture worker to pin every lane and the complete matching bar history in one
    /// transaction, independently of the last visible waveform zoom. The UI thread polls for
    /// the result and does not wait for it.
    pub(crate) fn request_edit_snapshot(&self) -> mpsc::Receiver<Option<EditSnapshot>> {
        let (reply, result) = mpsc::sync_channel(1);
        let _ = self.commands.send(Request {
            command: CaptureCommand::EditSnapshot { reply },
            complete: None,
        });
        result
    }

    pub(crate) fn track_meter_readings(&self, lane: usize) -> Option<MeterReadings> {
        self.source_status.meters.get(lane).copied().flatten()
    }

    pub(crate) fn lane_meter_readings(&self, lane: usize) -> Option<LaneMeterReadings> {
        Some(lane_meter_readings(
            self.track_meter_readings(lane)?,
            self.track_channels(lane)?,
        ))
    }

    pub(crate) fn effective_retention_seconds(&self) -> Option<f64> {
        self.source_status.effective_retention_seconds
    }

    /// `try_render_rows` for native channels only, as the tests ask for them.
    #[cfg(test)]
    pub(crate) fn try_render_channel_waveforms(
        &self,
        channels: &[(usize, usize)],
        views: &[(usize, WaveformView)],
        zoom: Option<Range<u64>>,
        traces: &mut [WaveformBuffers<'_>],
        view_traces: &mut [WaveformBuffers<'_>],
    ) -> Option<waveform::RenderedRange> {
        let rows: Vec<_> = channels
            .iter()
            .map(|&(lane, index)| (lane, ChannelWaveform::Native(index)))
            .collect();
        self.try_render_rows(&rows, views, zoom, traces, view_traces)
    }

    /// Pins the visible audio, then renders requested rows off the capture and UI
    /// threads. Pending work leaves every bin untouched. The last field is the
    /// rendered revision, which can precede the newest capture revision.
    pub(crate) fn try_render_rows(
        &self,
        channels: &[(usize, ChannelWaveform)],
        views: &[(usize, WaveformView)],
        zoom: Option<Range<u64>>,
        traces: &mut [WaveformBuffers<'_>],
        view_traces: &mut [WaveformBuffers<'_>],
    ) -> Option<waveform::RenderedRange> {
        let state = try_lock(&self.state)?;
        #[cfg(test)]
        let locked_at = Instant::now();
        let rendered = self
            .channel_waveforms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .render(&state, channels, views, zoom, traces, view_traces);
        #[cfg(test)]
        self.channel_waveform_lock_ns
            .store(locked_at.elapsed().as_nanos() as u64, Ordering::Relaxed);
        rendered
    }

    /// Pins the retained part of `frames` for reading off the capture and window threads, as
    /// the channel rows' worker does: by logical lane, with the frames pinned and the capture's
    /// generation. Sealed pages are shared, so this holds the session lock for a pointer per
    /// second of audio and a copy of the one page still being written. `None` while the capture
    /// worker holds the session, or when nothing is captured.
    pub(crate) fn try_freeze_frames(
        &self,
        frames: Range<u64>,
    ) -> Option<(Vec<Option<FrozenTrack>>, Range<u64>, u64)> {
        let state = try_lock(&self.state)?;
        let capture = state.capture.as_ref().map(SynchronizedCapture::capture)?;
        let retained = capture.frame_range();
        let start = frames.start.clamp(retained.start, retained.end);
        let frames = start..frames.end.clamp(start, retained.end);
        let frozen = capture.freeze_range(frames.clone())?;
        let tracks = state
            .capture_lanes
            .iter()
            .map(|lane| lane.and_then(|lane| frozen.track(lane)))
            .collect();
        Some((tracks, frames, state.generation))
    }

    /// The frames held now and their rate, which the window's last picture can be behind.
    /// `None` while the capture worker holds the session.
    pub(crate) fn try_history(&self) -> Option<(Range<u64>, u32)> {
        let state = try_lock(&self.state)?;
        let rate = state.shape.as_ref().map_or(COMMON_RATE, |shape| shape.0);
        let capture = state.capture.as_ref().map(SynchronizedCapture::capture);
        Some((capture.map_or(0..0, |capture| capture.frame_range()), rate))
    }

    /// Puts `interleaved` audio of `channels` channels in lane A, as captured audio.
    #[cfg(test)]
    pub(crate) fn load_test_capture(&self, rate: u32, interleaved: &[f32], channels: usize) {
        let mut state = lock(&self.state);
        let mut capture =
            SynchronizedCapture::new(rate, channels, None, DurationChoice::Seconds20).unwrap();
        capture.set_retain_silence(true);
        capture
            .push_native_interleaved(0, interleaved, false)
            .unwrap();
        state.capture = Some(capture);
        state.shape = Some((rate, vec![channels]));
        state.capture_lanes = vec![Some(0), None];
    }

    /// How many retained pages hold band energies a spectrum read has started; see
    /// [`backtracking_core::Capture::spectrum_cache_pages`].
    #[cfg(test)]
    pub(crate) fn spectrum_cache_pages(&self) -> usize {
        lock(&self.state)
            .capture
            .as_ref()
            .map_or(0, |capture| capture.capture().spectrum_cache_pages())
    }

    pub(crate) fn track_channels(&self, lane: usize) -> Option<usize> {
        self.source_status.channels.get(lane).copied().flatten()
    }

    pub(crate) fn active_lanes(&self) -> &[usize] {
        &self.source_status.lanes
    }

    #[cfg(test)]
    fn render_waveforms(
        &self,
        views: &[(usize, WaveformView)],
        zoom: Option<Range<u64>>,
        traces: &mut [WaveformBuffers<'_>],
    ) -> RenderedWaveforms {
        let state = lock(&self.state);
        Self::render_waveforms_from(&state, views, zoom, traces)
    }

    /// Leaves every output buffer untouched when the capture worker is busy.
    /// The caller can retain its previous waveform and selection for this frame.
    pub(crate) fn try_render_waveforms(
        &self,
        views: &[(usize, WaveformView)],
        zoom: Option<Range<u64>>,
        traces: &mut [WaveformBuffers<'_>],
    ) -> Option<RenderedWaveforms> {
        let state = try_lock(&self.state)?;
        Some(Self::render_waveforms_from(&state, views, zoom, traces))
    }

    fn render_waveforms_from(
        state: &CaptureSession,
        views: &[(usize, WaveformView)],
        zoom: Option<Range<u64>>,
        traces: &mut [WaveformBuffers<'_>],
    ) -> RenderedWaveforms {
        let rate = state.shape.as_ref().map_or(COMMON_RATE, |shape| shape.0);
        let Some(capture) = state.capture.as_ref().map(SynchronizedCapture::capture) else {
            for (minimum, maximum) in traces {
                minimum.fill(0.0);
                maximum.fill(0.0);
            }
            return (0..0, 0..0, rate, Vec::new());
        };
        let history = capture.frame_range();
        let visible = zoom.map_or_else(
            || history.clone(),
            |zoom| {
                backtracking_ui::fit_frame_range(
                    &history,
                    zoom.start,
                    zoom.end.saturating_sub(zoom.start),
                )
            },
        );
        for (&(lane, view), (minimum, maximum)) in views.iter().zip(traces) {
            match state.capture_lanes.get(lane).copied().flatten() {
                Some(lane) => {
                    capture.track_waveform_range(lane, view, visible.clone(), minimum, maximum);
                }
                None => {
                    minimum.fill(0.0);
                    maximum.fill(0.0);
                }
            }
        }
        let bars = capture.bar_markers(visible.clone());
        (history, visible, rate, bars)
    }

    pub(crate) fn revision(&self) -> u64 {
        self.source_status.revision
    }

    pub(crate) fn retention(&self) -> DurationChoice {
        self.retention
    }

    pub(crate) fn set_retention(&mut self, retention: DurationChoice) {
        self.retention = retention;
        let _ = self.commands.send(Request {
            command: CaptureCommand::SetRetention(retention),
            complete: None,
        });
    }

    pub(crate) fn retain_silence(&self) -> bool {
        self.retain_silence
    }

    pub(crate) fn set_retain_silence(&mut self, retain_silence: bool) {
        if self.retain_silence == retain_silence {
            return;
        }
        self.retain_silence = retain_silence;
        let _ = self.commands.send(Request {
            command: CaptureCommand::SetRetainSilence(retain_silence),
            complete: None,
        });
    }

    pub(crate) fn error(&self) -> Option<&str> {
        self.source_status.error.as_deref()
    }

    fn request(&mut self, command: CaptureCommand) {
        let (reply, result) = mpsc::sync_channel(1);
        if self
            .commands
            .send(Request {
                command,
                complete: Some(reply),
            })
            .is_ok()
        {
            match result.recv_timeout(WORKER_TIMEOUT) {
                Ok(status) => self.source_status = status,
                // The command is still carried out when the driver returns, and `poll` then
                // replaces this.
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.source_status.error =
                        Some(tr("The audio device is not responding").into());
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {}
            }
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        let _ = self.commands.send(Request {
            command: CaptureCommand::Shutdown,
            complete: None,
        });
        if let Some(worker) = self.worker.take() {
            let deadline = Instant::now() + WORKER_TIMEOUT;
            while !worker.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            // A worker that hangs in a driver keeps the session, and ends with the process.
            if worker.is_finished() {
                let _ = worker.join();
            }
        }
    }
}

fn lock(state: &Mutex<CaptureSession>) -> MutexGuard<'_, CaptureSession> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn try_lock(state: &Mutex<CaptureSession>) -> Option<MutexGuard<'_, CaptureSession>> {
    match state.try_lock() {
        Ok(state) => Some(state),
        Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// The capture worker's state. `sources` and every other field with one value per lane
/// (`formats`, `statuses`, `positions`, `position_overflowed`, `groups`, `source_groups`,
/// `source_channels`, `started_over`, `layout_blocked`, `capture_lanes`, `waiting`) are lists of
/// the same length, by logical lane.
struct CaptureSession {
    sources: Sources,
    /// One per distinct source, shared by every lane that records it.
    inputs: Vec<Input>,
    pending: Vec<PendingInput>,
    formats: Vec<Option<Arc<Format>>>,
    statuses: Vec<Option<String>>,
    capture: Option<SynchronizedCapture>,
    scratch: Vec<f32>,
    native: Vec<f32>,
    bars: Vec<usize>,
    discard_before_ns: u64,
    retention: DurationChoice,
    retain_silence: bool,
    requested_retain_silence: bool,
    /// The capture's rate and the width of each of its physical lanes.
    shape: Option<(u32, Vec<usize>)>,
    generation: u64,
    revision: u64,
    paused: bool,
    next_retry: Instant,
    /// When a source was last opened, or tried to be.
    last_opening: Option<Instant>,
    error: Option<String>,
    mode_error: Option<String>,
    next_mode_retry: Instant,
    /// Wakes the worker that owns this session. Every capture thread gets a copy.
    wake: DataWake,
    sender_packet_at: Option<Instant>,
    addons: Option<AddonHandle>,
    addon_snapshot: Option<Arc<AddonSnapshot>>,
    positions: Vec<PositionTimeline>,
    position_cursor: u64,
    position_overflowed: Vec<bool>,
    /// The channels each lane has. They differ from those of its source while the lane keeps the
    /// channels of the audio it holds.
    groups: Vec<Vec<LaneGroup>>,
    /// The channels of each lane's source when the capture was last set up for them.
    source_groups: Vec<Vec<LaneGroup>>,
    /// The names of those channels for the lanes the capture has, none for one that is waiting.
    source_channels: Vec<Option<Vec<LaneChannel>>>,
    /// The frame at which a lane started over, because its source came back in a format that what
    /// it held could not go on in.
    started_over: Vec<Option<u64>>,
    shown_groups: SourceGroupChoices,
    history_budget_samples: usize,
    next_layout_check: Instant,
    layout_blocked: Vec<bool>,
    /// Logical lane to the capture's physical lane, which only lanes that record have.
    capture_lanes: Vec<Option<usize>>,
    /// Lanes that cannot record now, and are in the capture for the audio they hold.
    waiting: Vec<bool>,
    /// Kept between drains, so routing a shared source allocates nothing.
    shared_routes: Vec<ChannelRoute>,
}

impl CaptureSession {
    #[cfg(test)]
    fn new() -> Self {
        Self::with_wake(Arc::new(|| {}))
    }

    fn with_wake(wake: DataWake) -> Self {
        // The recorder loads the saved source preferences before starting capture. Until then
        // there are two lanes, the second off.
        Self {
            sources: vec![Some(SourceSettings::default()), None],
            inputs: Vec::new(),
            pending: Vec::new(),
            formats: vec![None, None],
            statuses: vec![None, None],
            capture: None,
            scratch: Vec::new(),
            native: Vec::new(),
            bars: Vec::new(),
            discard_before_ns: 0,
            retention: DurationChoice::Seconds20,
            retain_silence: false,
            requested_retain_silence: false,
            shape: None,
            generation: 0,
            revision: 0,
            paused: true,
            next_retry: Instant::now(),
            last_opening: None,
            error: None,
            mode_error: None,
            next_mode_retry: Instant::now(),
            wake,
            sender_packet_at: None,
            addons: None,
            addon_snapshot: None,
            positions: vec![PositionTimeline::default(), PositionTimeline::default()],
            position_cursor: 0,
            position_overflowed: vec![false; 2],
            groups: vec![Vec::new(), Vec::new()],
            source_groups: vec![Vec::new(), Vec::new()],
            source_channels: vec![None, None],
            started_over: vec![None, None],
            shown_groups: SourceGroupChoices::new(),
            history_budget_samples: machine_history_budget_samples(),
            next_layout_check: Instant::now(),
            layout_blocked: vec![false; 2],
            capture_lanes: vec![Some(0), Some(1)],
            waiting: vec![false; 2],
            shared_routes: Vec::new(),
        }
    }

    fn lane_count(&self) -> usize {
        self.sources.len()
    }

    /// Gives every per-lane field one entry per lane: a lane added gets empty state, and the
    /// state of a lane removed is dropped.
    fn fit_lanes(&mut self) {
        let lanes = self.lane_count();
        self.formats.resize(lanes, None);
        self.statuses.resize(lanes, None);
        self.positions.resize_with(lanes, PositionTimeline::default);
        self.position_overflowed.resize(lanes, false);
        self.groups.resize(lanes, Vec::new());
        self.source_groups.resize(lanes, Vec::new());
        self.source_channels.resize(lanes, None);
        self.started_over.resize(lanes, None);
        self.layout_blocked.resize(lanes, false);
        self.capture_lanes.resize(lanes, None);
        self.waiting.resize(lanes, false);
    }

    fn run(
        session: &Mutex<Self>,
        requests: mpsc::Receiver<Request>,
        wake_pending: &AtomicBool,
        ui: &UiLink,
    ) {
        let mut wait = None;
        let mut shown = DisplayStamp::default();
        let mut throttle = RepaintThrottle::default();
        loop {
            let request = match wait {
                Some(wait) => requests.recv_timeout(wait),
                None => requests
                    .recv()
                    .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            };
            let mut state = lock(session);
            match request {
                Ok(Request { command, complete }) => {
                    match command {
                        CaptureCommand::SetSources(sources) => state.set_sources(sources),
                        CaptureCommand::SetRetention(retention) => state.set_retention(retention),
                        CaptureCommand::SetRetainSilence(retain_silence) => {
                            state.set_retain_silence(retain_silence);
                        }
                        CaptureCommand::SetShownGroups(choices) => {
                            state.shown_groups = choices;
                            state.revision = state.revision.wrapping_add(1);
                        }
                        CaptureCommand::Pause => state.pause(),
                        CaptureCommand::Resume => state.resume(),
                        CaptureCommand::Clear => state.clear(),
                        CaptureCommand::UndoClear => state.undo_clear(),
                        #[cfg(test)]
                        CaptureCommand::Snapshot { selection, reply } => {
                            state.poll();
                            let _ = reply.send(state.snapshots(selection));
                        }
                        CaptureCommand::EditSnapshot { reply } => {
                            state.poll();
                            let _ = reply.send(state.edit_snapshot());
                        }
                        CaptureCommand::Wake => {
                            // Cleared first: a packet queued from here on sends a new wake.
                            wake_pending.store(false, Ordering::Release);
                            state.poll();
                        }
                        CaptureCommand::Shutdown => {
                            // Closed here, so that no driver call is left to the window.
                            state.inputs.clear();
                            state.pending.clear();
                            break;
                        }
                    }
                    if let Some(complete) = complete {
                        let _ = complete.send(SourceStatus::from_session(&state));
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => state.poll(),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            let now = Instant::now();
            let stamp = DisplayStamp::of(&state);
            wait = state.next_wait(now);
            drop(state);
            let changed = stamp.differs(&shown, ui.watching.load(Ordering::Relaxed));
            match throttle.update(changed, now) {
                Notify::Now => {
                    shown = stamp;
                    if let Some(repaint) = ui.repaint.get() {
                        repaint();
                    }
                }
                // Wake up to deliver the newest state even if nothing else happens.
                Notify::Later(delay) => wait = Some(wait.map_or(delay, |wait| wait.min(delay))),
                Notify::Idle => {}
            }
        }
    }

    fn source_missing(&self) -> bool {
        self.sources.iter().flatten().any(|lane| {
            self.resolved_source(&lane.source).is_ok()
                && !self
                    .inputs
                    .iter()
                    .any(|input| input.source.same_source(&lane.source))
                && !self
                    .pending
                    .iter()
                    .any(|pending| pending.source.same_source(&lane.source))
        })
    }

    fn next_wait(&self, now: Instant) -> Option<Duration> {
        let wait = worker_wait(&WorkerWait {
            paused: self.paused,
            sender_connected: self.inputs.iter().any(|input| {
                matches!(
                    &input.stream,
                    Stream::Sender {
                        receiver: Some(_),
                        ..
                    }
                )
            }),
            since_sender_packet: self
                .sender_packet_at
                .map(|at| now.saturating_duration_since(at)),
            mode_retry_in: (self.requested_retain_silence != self.retain_silence)
                .then(|| self.next_mode_retry.saturating_duration_since(now)),
            source_retry_in: self
                .source_missing()
                .then(|| self.next_retry.saturating_duration_since(now)),
            undo_clear_left: self
                .capture
                .as_ref()
                .and_then(|capture| capture.capture().undo_clear_left(now)),
        });
        if !self.paused
            && self
                .sources
                .iter()
                .flatten()
                .any(|lane| is_sender(&lane.source))
        {
            let layout = self.next_layout_check.saturating_duration_since(now);
            Some(wait.map_or(layout, |wait| wait.min(layout)))
        } else {
            wait
        }
    }

    fn set_sources(&mut self, sources: Sources) {
        // A lane past the end of a list is off, like a `None` in it.
        fn lane(list: &Sources, lane: usize) -> Option<&SourceSettings> {
            list.get(lane).and_then(Option::as_ref)
        }
        let settings_changed = (0..self.sources.len().max(sources.len())).any(|index| {
            match (lane(&self.sources, index), lane(&sources, index)) {
                (Some(previous), Some(next)) => {
                    previous.route != next.route || !previous.source.same_source(&next.source)
                }
                (None, None) => false,
                _ => true,
            }
        });
        let previous_sources = std::mem::replace(&mut self.sources, sources);
        self.fit_lanes();
        if !settings_changed {
            return;
        }

        let keep_input = |source: &CaptureSource| {
            self.sources
                .iter()
                .flatten()
                .any(|lane| lane.source.same_source(source))
                && (!matches!(source, CaptureSource::Application { .. })
                    || requests_all_channels(&previous_sources, source)
                        == requests_all_channels(&self.sources, source))
        };
        self.inputs.retain(|input| keep_input(&input.source));
        self.pending.retain(|pending| keep_input(&pending.source));
        self.discard_before_ns = now_ns();
        for input in &mut self.inputs {
            input
                .stream
                .discard_pending(&mut self.native, &mut self.bars);
        }
        self.formats = (0..self.lane_count())
            .map(|lane| {
                let source = &self.sources[lane].as_ref()?.source;
                self.inputs
                    .iter()
                    .find(|input| input.source.same_source(source))
                    .map(|input| Arc::clone(input.stream.format()))
            })
            .collect();
        self.statuses = (0..self.lane_count())
            .map(|lane| {
                let settings = self.sources[lane].as_ref()?;
                let format = self.formats[lane].as_ref()?;
                missing_capture_channel(&settings.source, format, settings.route)
            })
            .collect();
        self.error = None;
        self.layout_blocked = vec![false; self.lane_count()];
        self.groups = vec![Vec::new(); self.lane_count()];
        self.source_groups = vec![Vec::new(); self.lane_count()];
        self.reset_capture();
        self.configure_capture();
        if !self.paused {
            self.request_missing();
        }
    }

    fn poll(&mut self) {
        self.refresh_addon_state();
        self.refresh_positions();
        self.expire_cleared(Instant::now());
        if self.paused {
            return;
        }
        self.check_sender_layouts();
        self.poll_pending();
        if self.requested_retain_silence != self.retain_silence
            && Instant::now() >= self.next_mode_retry
        {
            self.set_retain_silence(self.requested_retain_silence);
        }
        self.drain(false);
        let had_inputs = !self.inputs.is_empty();
        let mut index = 0;
        while index < self.inputs.len() {
            let Some(error) = self.inputs[index].stream.take_error() else {
                index += 1;
                continue;
            };
            let input = self.inputs.remove(index);
            self.set_source_status(&input.source, error);
            // Nothing is recorded until it is back, so it is opened again at once. One that
            // stops as soon as it is open waits like one that does not open.
            let due = self
                .last_opening
                .map_or_else(Instant::now, |at| at + RETRY_DELAY);
            self.next_retry = self.next_retry.min(due);
        }
        if had_inputs
            && self.inputs.is_empty()
            && let Some(capture) = &mut self.capture
        {
            capture.drain(true);
            capture.reset_input();
            capture.capture_mut().pause();
            capture.capture_mut().smooth_next_join();
            capture.capture_mut().resume();
            self.revision = self.revision.wrapping_add(1);
        }
        if Instant::now() >= self.next_retry {
            self.request_missing();
        }
        self.update_error();
    }

    fn resolved_source(&self, source: &CaptureSource) -> Result<CaptureSource, String> {
        let CaptureSource::Addon {
            addon_id,
            source_id,
            ..
        } = source
        else {
            return Ok(source.clone());
        };
        let addon = self
            .addon_snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.addon(addon_id))
            .ok_or_else(|| tr("The add-on is not installed").to_string())?;
        let reason = match &addon.state {
            AddonState::Running => None,
            AddonState::Starting => Some(tr("The add-on is starting").into()),
            AddonState::Stopping => Some(tr("The add-on is stopping").into()),
            AddonState::Stopped => Some(tr("The add-on is stopped").into()),
            AddonState::NotResponding => Some(tr("The add-on is not responding").into()),
            AddonState::Failed(error) | AddonState::BrokenPackage(error) => {
                Some(tr_with(
                    "The add-on is not available: {reason}",
                    &[("reason", &messages::reason(Language::current(), error))],
                ))
            }
        };
        if let Some(reason) = reason {
            return Err(reason);
        }
        let source = addon
            .sources
            .iter()
            .find(|source| source.id == *source_id)
            .ok_or_else(|| tr("The add-on does not offer this source now").to_string())?;
        Ok(CaptureSource::Sender {
            id: source.sender.clone(),
            name: source.name.clone(),
        })
    }

    fn addon_source(
        &self,
        source: &CaptureSource,
    ) -> Option<&backtracking_addon::protocol::Source> {
        let CaptureSource::Addon {
            addon_id,
            source_id,
            ..
        } = source
        else {
            return None;
        };
        self.addon_snapshot.as_ref()?.source(addon_id, source_id)
    }

    fn refresh_addon_state(&mut self) {
        // This worker may wait for the short Arc swap. A UI frame must use try_snapshot instead.
        let Some(next) = self.addons.as_ref().map(AddonHandle::snapshot) else {
            return;
        };
        self.apply_addon_snapshot(next);
    }

    fn refresh_positions(&mut self) {
        let Some(addons) = &self.addons else {
            return;
        };
        let messages = addons.positions_since(&mut self.position_cursor);
        for message in messages {
            self.receive_positions(&message);
        }
    }

    fn receive_positions(&mut self, message: &AddonPositions) {
        if message.time < self.discard_before_ns {
            return;
        }
        for lane in 0..self.lane_count() {
            let Some(settings) = &self.sources[lane] else {
                continue;
            };
            let CaptureSource::Addon {
                addon_id,
                source_id,
                ..
            } = &settings.source
            else {
                continue;
            };
            if *addon_id != message.addon_id || *source_id != message.source_id {
                continue;
            }
            let Some(source) = self.addon_source(&settings.source) else {
                continue;
            };
            let channels = message
                .channels
                .iter()
                .filter_map(|channel| {
                    let mut channel = *channel;
                    channel.channel =
                        positioned_lane_channel(source, settings.route, channel.channel)?;
                    Some(channel)
                })
                .collect::<Vec<_>>();
            if !channels.is_empty() {
                let clock = self.capture.as_ref().zip(self.capture_lanes[lane]);
                if self.paused
                    && !clock.is_some_and(|(capture, physical)| {
                        matches!(
                            capture.retained_frame_at(physical, message.time),
                            std::task::Poll::Ready(Some(_))
                        )
                    })
                {
                    continue;
                }
                self.positions[lane].receive(message.time, channels);
                if let Some((capture, physical)) = clock {
                    self.positions[lane].resolve_capture(capture, physical);
                }
            }
        }
    }

    fn apply_addon_snapshot(&mut self, next: Arc<AddonSnapshot>) {
        if self
            .addon_snapshot
            .as_ref()
            .is_some_and(|old| old.revision == next.revision)
        {
            return;
        }
        let previous = self.addon_snapshot.replace(next);
        let selected: Vec<_> = self
            .sources
            .iter()
            .flatten()
            .map(|lane| lane.source.clone())
            .collect();
        let mut reconnect = false;
        for source in selected {
            let CaptureSource::Addon {
                addon_id,
                source_id,
                ..
            } = &source
            else {
                continue;
            };
            let old = previous
                .as_ref()
                .and_then(|snapshot| snapshot.source(addon_id, source_id));
            let new = self.addon_source(&source);
            // Only a reopened stream can establish that its audio layout changed.
            let input_changed = match (old, new) {
                (Some(old), Some(new)) => old.sender != new.sender || old.format != new.format,
                (None, None) => false,
                _ => true,
            };
            let groups_changed = match (old, new) {
                (Some(old), Some(new)) => old.groups != new.groups,
                (None, Some(_)) => true,
                _ => false,
            };
            if input_changed {
                self.inputs
                    .retain(|input| !input.source.same_source(&source));
                self.pending
                    .retain(|pending| !pending.source.same_source(&source));
                reconnect = true;
            }
            // The channels of another stream are those of the audio only once it is open, which
            // `configure_capture` then sees to.
            if groups_changed && !input_changed {
                let lanes: Vec<_> = (0..self.lane_count())
                    .filter(|&lane| {
                        self.formats[lane].is_some()
                            && self.sources[lane]
                                .as_ref()
                                .is_some_and(|settings| settings.source.same_source(&source))
                    })
                    .collect();
                if lanes
                    .iter()
                    .any(|&lane| self.waiting[lane] || self.layout_blocked[lane])
                {
                    // The groups may describe the audio now, which the lane then records.
                    self.configure_capture();
                } else {
                    for lane in lanes {
                        let allowed = self.sources[lane]
                            .as_ref()
                            .and_then(|settings| {
                                let source = self.addon_source(&settings.source)?;
                                Some(
                                    (0..64)
                                        .filter_map(|channel| {
                                            positioned_lane_channel(source, settings.route, channel)
                                                .map(|channel| channel as usize)
                                        })
                                        .collect::<Vec<_>>(),
                                )
                            })
                            .unwrap_or_default();
                        self.positions[lane].retain_channels(&allowed);
                        if !allowed.is_empty()
                            && let Some(physical) = self.capture_lanes[lane]
                            && let Some(capture) = &mut self.capture
                            && let Err(error) = capture.enable_frame_clock(physical)
                        {
                            self.error = Some(error.to_string());
                        }
                        match self.groups_for_lane(lane) {
                            Ok(groups) => {
                                let channels = lane_channels(&groups);
                                let physical = self.capture_lanes[lane];
                                self.source_channels[lane] = physical.map(|_| channels.clone());
                                self.source_groups[lane] = groups.clone();
                                // A lane that has kept other channels goes on to show those.
                                match self.capture.as_mut().zip(physical) {
                                    Some((capture, lane))
                                        if capture.lane_places(lane).is_some() =>
                                    {
                                        capture.rename_source(lane, channels);
                                    }
                                    _ => self.groups[lane] = groups,
                                }
                            }
                            Err(reason) => {
                                self.statuses[lane] = Some(reason);
                                self.layout_blocked[lane] = true;
                            }
                        }
                    }
                }
                self.revision = self.revision.wrapping_add(1);
            }
            if let Err(reason) = self.resolved_source(&source) {
                self.set_source_status(&source, reason);
            } else if input_changed {
                self.set_source_status(&source, tr("Waiting for the add-on's audio").into());
            }
        }
        if reconnect {
            self.next_retry = Instant::now();
            self.next_layout_check = Instant::now();
        }
    }

    fn check_sender_layouts(&mut self) {
        let now = Instant::now();
        if now < self.next_layout_check {
            return;
        }
        self.next_layout_check = now + SENDER_LAYOUT_POLL;
        if !self.inputs.iter().any(|input| is_sender(&input.source)) {
            return;
        }
        let registrations = discover_senders();
        let mut changed = Vec::new();
        for input in &self.inputs {
            let Stream::Sender { id, format, .. } = &input.stream else {
                continue;
            };
            match registrations.iter().find(|sender| sender.id == *id) {
                Some(sender)
                    if sender.channels == format.channels
                        && sender.sample_rate == format.sample_rate => {}
                Some(_) => changed.push((
                    input.source.clone(),
                    tr("Waiting for the Sender's channels"),
                )),
                None => changed.push((input.source.clone(), tr("The Sender is not running"))),
            }
        }
        if changed.is_empty() {
            return;
        }
        self.inputs.retain(|input| {
            !changed
                .iter()
                .any(|(source, _)| input.source.same_source(source))
        });
        for (source, status) in &changed {
            for (lane, settings) in self.sources.iter().enumerate() {
                if settings
                    .as_ref()
                    .is_some_and(|settings| settings.source.same_source(source))
                {
                    self.statuses[lane] = Some((*status).into());
                    self.layout_blocked[lane] = false;
                }
            }
        }
        self.next_retry = now;
    }

    fn active_lanes(&self) -> Vec<usize> {
        let Some(capture) = self.capture.as_ref() else {
            return Vec::new();
        };
        let mut lanes: Vec<_> = self
            .capture_lanes
            .iter()
            .enumerate()
            .filter_map(|(logical, physical)| {
                let physical = (*physical)?;
                capture
                    .capture()
                    .track_channels(physical)
                    .map(|_| (physical, logical))
            })
            .collect();
        lanes.sort_unstable();
        lanes.into_iter().map(|(_, logical)| logical).collect()
    }

    fn current_shown_groups(&self) -> Vec<Option<String>> {
        (0..self.lane_count())
            .map(|lane| {
                let source = &self.sources[lane].as_ref()?.source;
                let saved = self.shown_groups.get(&source_preference_key(source));
                self.groups[lane]
                    .iter()
                    .find(|group| Some(&group.id) == saved)
                    .or_else(|| self.groups[lane].first())
                    .map(|group| group.id.clone())
            })
            .collect()
    }

    fn groups_for_lane(&self, lane: usize) -> Result<Vec<LaneGroup>, String> {
        let settings = self.sources[lane]
            .as_ref()
            .ok_or_else(|| tr("This lane has no source"))?;
        let format = self.formats[lane]
            .as_ref()
            .ok_or_else(|| tr("Waiting for the source's channels"))?;
        let channels = capture_channels(&settings.source, format, settings.route)
            .ok_or_else(|| tr("The source does not have the selected channel"))?;
        if matches!(settings.source, CaptureSource::Addon { .. })
            && self.addon_source(&settings.source).is_none()
            && !self.source_groups[lane].is_empty()
        {
            return Ok(self.source_groups[lane].clone());
        }
        let mut native_groups = lane_groups(self.addon_source(&settings.source), format.channels)?;
        if channels == format.channels {
            if channels > 2
                && !matches!(settings.source, CaptureSource::Addon { .. })
                && let Some(labels) = format.speaker_labels()
            {
                native_groups[0].labels = labels;
            }
            return Ok(native_groups);
        }
        // Mono/stereo routing keeps its existing behavior; group coordinates describe its output.
        let mut groups = lane_groups(None, channels)?;
        if channels == 1 {
            groups[0].labels[0] = settings.route.label().into();
        }
        Ok(groups)
    }

    fn request_missing(&mut self) {
        self.refresh_addon_state();
        self.next_retry = Instant::now() + RETRY_DELAY;
        let sources: Vec<_> = self
            .sources
            .iter()
            .flatten()
            .map(|lane| lane.source.clone())
            .collect();
        for source in sources {
            if self
                .inputs
                .iter()
                .any(|input| input.source.same_source(&source))
                || self
                    .pending
                    .iter()
                    .any(|pending| pending.source.same_source(&source))
            {
                continue;
            }
            let selected = match self.resolved_source(&source) {
                Ok(source) => source,
                Err(reason) => {
                    self.set_source_status(&source, reason);
                    continue;
                }
            };
            self.last_opening = Some(Instant::now());
            let (sender, result) = mpsc::sync_channel(1);
            let all_channels = requests_all_channels(&self.sources, &source);
            let wake = Arc::clone(&self.wake);
            match thread::Builder::new()
                .name("backtracking-source-open".into())
                .spawn(move || {
                    // Declared first so that it runs last: by then the result is
                    // queued or, after a panic, its sender is gone.
                    let _wake = WakeOnDrop(Arc::clone(&wake));
                    let sender = sender;
                    let _ = sender.send(Stream::open(selected, wake, all_channels));
                }) {
                Ok(_) => self.pending.push(PendingInput { source, result }),
                Err(error) => self.set_source_status(&source, error.to_string()),
            }
        }
    }

    fn poll_pending(&mut self) {
        let mut index = 0;
        while index < self.pending.len() {
            let result = match self.pending[index].result.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => {
                    index += 1;
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err(tr("The audio source connection was lost").into())
                }
            };
            let PendingInput { source, .. } = self.pending.remove(index);
            match result {
                Ok(mut stream) => {
                    if let Err(error) = stream.set_retain_silence(self.retain_silence) {
                        self.set_source_status(&source, error);
                        continue;
                    }
                    for (lane, settings) in self.sources.iter().enumerate() {
                        if let Some(settings) = settings
                            && settings.source.same_source(&source)
                        {
                            self.formats[lane] = Some(Arc::clone(stream.format()));
                            self.statuses[lane] = missing_capture_channel(
                                &settings.source,
                                stream.format(),
                                settings.route,
                            );
                        }
                    }
                    self.inputs.push(Input { source, stream });
                    self.configure_capture();
                    if self.requested_retain_silence != self.retain_silence {
                        self.next_mode_retry = Instant::now();
                    }
                }
                Err(error) => self.set_source_status(&source, error),
            }
        }
    }

    fn set_source_status(&mut self, source: &CaptureSource, error: String) {
        for (lane, settings) in self.sources.iter().enumerate() {
            if settings
                .as_ref()
                .is_some_and(|settings| settings.source.same_source(source))
            {
                self.statuses[lane] = Some(error.clone());
            }
        }
    }

    /// All channels was chosen for a source of one or two channels, which Merged records whole.
    fn falls_back_to_merged(&self, lane: usize) -> bool {
        let (Some(settings), Some(format)) = (&self.sources[lane], &self.formats[lane]) else {
            return false;
        };
        effective_route(format, settings.route) != settings.route
    }

    fn update_error(&mut self) {
        let active = self.sources.iter().enumerate().any(|(lane, settings)| {
            settings.as_ref().is_some_and(|settings| {
                self.statuses[lane].is_none()
                    && self
                    .inputs
                    .iter()
                    .any(|input| input.source.same_source(&settings.source))
            })
        });
        self.error = if active || !self.pending.is_empty() {
            None
        } else {
            self.statuses
                .iter()
                .zip(&self.sources)
                .filter(|(_, source)| {
                    !source.as_ref().is_some_and(|settings| {
                        matches!(settings.source, CaptureSource::Addon { .. })
                    })
                })
                .find_map(|(status, _)| status.clone())
        };
    }

    fn reset_capture(&mut self) {
        self.capture = None;
        self.clear_positions();
        self.shape = None;
        self.source_channels = vec![None; self.lane_count()];
        self.started_over = vec![None; self.lane_count()];
        self.waiting = vec![false; self.lane_count()];
        self.bump_generation();
    }

    fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.revision = self.revision.wrapping_add(1);
    }

    fn clear_positions(&mut self) {
        for positions in &mut self.positions {
            positions.clear();
        }
        self.position_overflowed = vec![false; self.lane_count()];
    }

    /// Whether every recording lane records the same source, with `routes` set to their routes
    /// in order. Then each packet of that source is routed into all lanes at once on its own
    /// clock, and the capture runs at the source's rate. Lanes recording two or more sources
    /// are aligned at 48 kHz instead, and `routes` is left empty.
    fn shared_source_routes(&self, routes: &mut Vec<ChannelRoute>) -> bool {
        routes.clear();
        let mut first: Option<&CaptureSource> = None;
        for (lane, settings) in self.sources.iter().enumerate() {
            let Some(settings) = settings.as_ref().filter(|_| self.records(lane)) else {
                continue;
            };
            match first {
                None => first = Some(&settings.source),
                Some(first) if !first.same_source(&settings.source) => {
                    routes.clear();
                    return false;
                }
                Some(_) => {}
            }
            routes.push(settings.route);
        }
        first.is_some()
    }

    fn drain(&mut self, flush: bool) {
        let mut shared_routes = std::mem::take(&mut self.shared_routes);
        let shared = self.shared_source_routes(&mut shared_routes);
        let capture_rate = self.shape.as_ref().map_or(COMMON_RATE, |shape| shape.0);
        let Some(capture) = &mut self.capture else {
            self.shared_routes = shared_routes;
            return;
        };
        let before = capture.capture().revision();
        // Drain one packet from each input per round, so a burst from one device
        // cannot commit silence over queued data from the other device.
        for _ in 0..PACKET_QUEUE_CAPACITY {
            let mut found = false;
            for input in &mut self.inputs {
                let Some(packet) = input.stream.packet(&mut self.native, &mut self.bars) else {
                    continue;
                };
                found = true;
                if matches!(input.stream, Stream::Sender { .. }) {
                    self.sender_packet_at = Some(Instant::now());
                }
                let format = input.stream.format();
                if !self.sources.iter().enumerate().any(|(lane, source)| {
                    self.capture_lanes[lane].is_some()
                        && source
                            .as_ref()
                            .is_some_and(|source| source.source.same_source(&input.source))
                }) {
                    continue;
                }
                let delta = self.discard_before_ns.saturating_sub(packet.timestamp_ns);
                let skip = (u128::from(delta) * u128::from(packet.sample_rate))
                    .div_ceil(1_000_000_000) as usize;
                if skip >= packet.frames {
                    continue;
                }
                let samples = &self.native[skip * format.channels..];
                self.bars.retain(|&marker| marker >= skip);
                for marker in &mut self.bars {
                    *marker -= skip;
                }
                let timestamp_ns = packet.timestamp_ns.saturating_add(
                    (skip as u128 * 1_000_000_000 / u128::from(packet.sample_rate)) as u64,
                );
                if shared && packet.sample_rate == capture_rate {
                    // Every route came from the same hardware frame and can stay on
                    // its native clock. WAV export converts the complete selection once.
                    if is_sender(&input.source) && format.channels > 2 {
                        self.scratch.clear();
                        for frame in samples.chunks_exact(format.channels) {
                            for _ in 0..shared_routes.len() {
                                self.scratch.extend_from_slice(frame);
                            }
                        }
                    } else {
                        // Only the shared input gets here, and the change is idempotent.
                        for route in &mut shared_routes {
                            *route = effective_route(format, *route);
                        }
                        format.route_tracks(&shared_routes, samples, &mut self.scratch);
                    }
                    if let Err(error) = capture.push_native_interleaved_with_markers(
                        timestamp_ns,
                        &self.scratch,
                        packet.discontinuity,
                        &self.bars,
                    ) {
                        for (lane, status) in self.statuses.iter_mut().enumerate() {
                            if self.capture_lanes[lane].is_some() {
                                *status = Some(error.to_string());
                            }
                        }
                    }
                    continue;
                }
                for (lane, source) in self.sources.iter().enumerate() {
                    let Some(physical_lane) =
                        self.capture_lanes[lane].filter(|_| !self.waiting[lane])
                    else {
                        continue;
                    };
                    let Some(source) = source
                        .as_ref()
                        .filter(|source| source.source.same_source(&input.source))
                    else {
                        continue;
                    };
                    route_samples(
                        &source.source,
                        format,
                        source.route,
                        samples,
                        &mut self.scratch,
                    );
                    if !self.scratch.is_empty()
                        && let Err(error) = capture.push_with_markers(
                            physical_lane,
                            timestamp_ns,
                            packet.sample_rate,
                            &self.scratch,
                            packet.discontinuity,
                            &self.bars,
                        )
                    {
                        self.statuses[lane] = Some(error.to_string());
                    }
                }
            }
            if !found {
                break;
            }
            capture.drain(false);
        }
        if flush {
            capture.drain(true);
        }
        if let Some(error) = capture.take_capture_error() {
            for (source, status) in self.sources.iter().zip(&mut self.statuses) {
                if source.is_some() {
                    *status = Some(error.to_string());
                }
            }
        }
        if capture.capture().revision() != before {
            self.revision = self.revision.wrapping_add(1);
        }
        // Those of cleared audio too, as long as it can come back.
        let frames = capture.capture().held_range();
        for (lane, positions) in self.positions.iter_mut().enumerate() {
            if let Some(physical) = self.capture_lanes[lane] {
                positions.resolve_capture(capture, physical);
                if let Some(first) = capture.take_frame_clock_eviction(physical) {
                    positions.clock_evicted_before(first);
                }
            }
            positions.retain_frames(frames.clone());
            self.position_overflowed[lane] |= positions.take_overflowed();
        }
        self.shared_routes = shared_routes;
    }

    fn pause(&mut self) {
        if self.paused {
            return;
        }
        self.paused = true;
        // Drop pending receivers so a connection that finishes after a pause shuts down.
        self.pending.clear();
        let mut index = 0;
        while index < self.inputs.len() {
            match self.inputs[index].stream.pause() {
                Ok(()) => index += 1,
                Err(error) => {
                    let input = self.inputs.remove(index);
                    self.set_source_status(&input.source, error);
                }
            }
        }
        self.drain(true);
        for positions in &mut self.positions { positions.stop_pending(); }
        for input in &mut self.inputs {
            input.stream.suspend();
        }
        if let Some(capture) = &mut self.capture {
            capture.capture_mut().pause();
            capture.reset_input();
        }
        self.update_error();
    }

    fn resume(&mut self) {
        if !self.paused {
            if self.is_paused() {
                self.request_missing();
                self.update_error();
            }
            return;
        }
        self.paused = false;
        let mut index = 0;
        while index < self.inputs.len() {
            match self.inputs[index].stream.resume() {
                Ok(()) => index += 1,
                Err(error) => {
                    let input = self.inputs.remove(index);
                    self.set_source_status(&input.source, error);
                }
            }
        }
        if (self.capture.as_ref()).is_some_and(SynchronizedCapture::has_outlived_channels) {
            self.configure_capture();
        }
        if let Some(capture) = &mut self.capture {
            capture.reset_input();
            capture.capture_mut().smooth_next_join();
            capture.capture_mut().resume();
        }
        self.request_missing();
        self.update_error();
    }

    fn is_paused(&self) -> bool {
        self.paused || (self.inputs.is_empty() && self.pending.is_empty())
    }

    fn is_recording(&self) -> bool {
        !self.paused
            && !self.inputs.is_empty()
            && self
                .capture
                .as_ref()
                .is_some_and(|capture| capture.capture().state() == CaptureState::Recording)
    }

    /// Pins the requested frames of every active lane. The lanes share the capture's
    /// one-second pages, so while the capture lock is held this clones one pointer per
    /// retained second and copies only the page still being written.
    fn snapshots(&self, selection: Option<Range<u64>>) -> Option<Arc<[FrozenTrack]>> {
        let capture = self.capture.as_ref()?.capture();
        let frames = selection.unwrap_or_else(|| capture.frame_range());
        if frames.is_empty() {
            return None;
        }
        let frozen = capture.freeze_range(frames)?;
        let tracks = (0..capture.lane_count())
            .map(|lane| frozen.track(lane))
            .collect::<Option<Vec<_>>>()?;
        Some(tracks.into())
    }

    fn edit_snapshot(&self) -> Option<EditSnapshot> {
        let capture = self.capture.as_ref()?.capture();
        let frames = capture.frame_range();
        Some(EditSnapshot {
            snapshots: self.snapshots(Some(frames.clone()))?,
            positions: self
                .positions
                .iter()
                .map(PositionTimeline::freeze)
                .collect(),
            bar_markers: capture.bar_markers(frames),
            generation: self.generation,
            groups: self.groups.clone(),
            shown_groups: self.current_shown_groups(),
            lanes: self.active_lanes(),
        })
    }

    fn clear(&mut self) {
        self.discard_before_ns = now_ns();
        for input in &mut self.inputs {
            input
                .stream
                .discard_pending(&mut self.native, &mut self.bars);
        }
        // A capture that kept its rate or its channels through a change of device takes those of
        // the device now that it holds nothing. The audio cannot come back into those.
        let first = self.capture_lanes.iter().position(Option::is_some);
        let kept_rate = self.shape.as_ref().zip(first);
        let changes = self.keeps_channels()
            || kept_rate.is_some_and(|((rate, _), first)| *rate != self.source_rate(first));
        if let Some(capture) = &mut self.capture {
            capture.reset_input();
            if changes {
                capture.capture_mut().clear();
            } else {
                capture.capture_mut().clear_with_undo();
            }
        }
        if !self.can_undo_clear() {
            self.clear_positions();
        }
        self.started_over = vec![None; self.lane_count()];
        self.bump_generation();
        if changes {
            self.configure_capture();
        }
    }

    fn can_undo_clear(&self) -> bool {
        self.capture
            .as_ref()
            .is_some_and(|capture| capture.capture().undo_clear_left(Instant::now()).is_some())
    }

    fn undo_clear(&mut self) {
        if let Some(capture) = &mut self.capture
            && capture.capture_mut().undo_clear()
        {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// Lets go of cleared audio when its time is over, which a paused capture does not do itself.
    fn expire_cleared(&mut self, now: Instant) {
        let Some(capture) = &mut self.capture else {
            return;
        };
        let held = capture.capture().held_range();
        capture.capture_mut().expire_cleared(now);
        let left = capture.capture().held_range();
        if held != left {
            for positions in &mut self.positions {
                positions.retain_frames(left.clone());
            }
        }
    }

    fn set_retention(&mut self, retention: DurationChoice) {
        self.retention = retention;
        let lanes = self.positioned_lanes();
        if let Some(capture) = &mut self.capture {
            let before = capture.capture().revision();
            capture.capture_mut().set_retention(retention);
            for physical in lanes.into_iter().flatten() {
                if let Err(error) = capture.enable_frame_clock(physical) {
                    self.error = Some(error.to_string());
                }
            }
            if capture.capture().revision() != before {
                self.revision = self.revision.wrapping_add(1);
            }
        }
        if let Some(capture) = &self.capture {
            let frames = capture.capture().held_range();
            for positions in &mut self.positions {
                positions.retain_frames(frames.clone());
            }
        }
    }

    fn set_retain_silence(&mut self, retain_silence: bool) {
        self.requested_retain_silence = retain_silence;
        if self.retain_silence == retain_silence {
            self.mode_error = None;
            return;
        }
        // Freeze native synthetic padding before draining. Real packets keep
        // flowing, but no old idle tail can cross the capture-policy boundary.
        let mut barriers = Vec::new();
        let mut failures = Vec::new();
        for input in &mut self.inputs {
            match input.stream.prepare_retain_silence(retain_silence) {
                Ok(Some(barrier)) => barriers.push(barrier),
                Ok(None) => {}
                Err(error) => failures.push((input.source.clone(), error)),
            }
        }
        if !failures.is_empty() {
            for barrier in barriers {
                barrier.cancel();
            }
            self.mode_error = failures
                .into_iter()
                .next()
                .map(|(_, error)| {
                    with_detail("Could not change what happens to quiet sections", error)
                });
            self.next_mode_retry = Instant::now() + RETRY_DELAY;
            return;
        }
        self.drain(true);
        self.retain_silence = retain_silence;
        if let Some(capture) = &mut self.capture {
            capture.set_retain_silence(retain_silence);
        }
        drop(barriers);
        self.mode_error = None;
    }
}

/// Positions use the captured lane's channel indices, after narrow source routing.
fn positioned_lane_channel(
    source: &backtracking_addon::protocol::Source,
    route: ChannelRoute,
    channel: u32,
) -> Option<u32> {
    let mut offset = 0;
    let mut positioned = false;
    for group in source.groups.iter().flatten() {
        let end = offset + group.channels.len();
        if (offset..end).contains(&(channel as usize)) {
            positioned = group.positioned;
        }
        offset = end;
    }
    if !positioned {
        return None;
    }
    if offset > 2 {
        return Some(channel);
    }
    match route {
        ChannelRoute::Merged => Some(channel),
        ChannelRoute::Left if channel == 0 => Some(0),
        ChannelRoute::Right if channel == 1 => Some(0),
        // Mid and Side combine two positions into one sample; neither has a
        // single source position. Center does not exist in a narrow stream.
        _ => None,
    }
}

fn missing_channel(format: &Format, route: ChannelRoute) -> Option<String> {
    format
        .route_channels(effective_route(format, route))
        .is_none()
        .then(|| tr("The source does not have the selected channel").into())
}

fn missing_capture_channel(
    source: &CaptureSource,
    format: &Format,
    route: ChannelRoute,
) -> Option<String> {
    if is_sender(source) && format.channels > 2 {
        None
    } else {
        missing_channel(format, route)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sender_groups_use_labels_only_on_wide_lanes() {
        let labels = [
            "FL", "FR", "FC", "LFE", "Lb", "Rb", "Ls", "Rs", "TFL", "TFR", "TBL", "TBR",
        ];
        let mut sender = backtracking_core::SenderEndpoint::new().unwrap();
        let source = CaptureSource::Sender {
            id: sender.id().into(),
            name: "Sender groups".into(),
        };
        let mut session = CaptureSession::new();
        session.sources[1] = Some(SourceSettings {
            source: source.clone(),
            route: ChannelRoute::Merged,
        });
        for (channels, names, expected) in [
            (12, labels.as_slice(), labels.map(str::to_owned).to_vec()),
            (12, &[], (1..=12).map(|i| format!("Channel {i}")).collect()),
            (
                2,
                &labels[..2],
                vec!["Channel 1".into(), "Channel 2".into()],
            ),
        ] {
            sender
                .update_with_labels("Sender groups", true, 48_000, channels, names)
                .unwrap();
            let stream = Stream::open(source.clone(), Arc::new(|| {}), false).unwrap();
            session.formats[1] = Some(Arc::clone(stream.format()));
            let groups = session.groups_for_lane(1).unwrap();
            assert_eq!(groups.len(), 1);
            assert_eq!(groups[0].channels, 0..channels);
            assert_eq!(groups[0].labels, expected);
            assert!(!groups[0].positioned);
        }
    }

    #[test]
    fn connected_sender_reopens_for_new_labels_and_frozen_audio_keeps_its_layout() {
        let old = [
            "FL", "FR", "FC", "LFE", "Ls", "Rs", "TFL", "TFR", "TBL", "TBR",
        ];
        let new = [
            "FL", "FR", "FC", "LFE", "Lb", "Rb", "Ls", "Rs", "TFL", "TFR",
        ];
        let mut sender = backtracking_core::SenderEndpoint::new().unwrap();
        sender
            .update_with_labels("Ten channels", true, 48_000, 10, &old)
            .unwrap();
        let mut session = CaptureSession::new();
        session.history_budget_samples = 48_000;
        session.paused = false;
        session.set_sources(vec![
            Some(SourceSettings {
                source: CaptureSource::Sender {
                    id: sender.id().into(),
                    name: "Ten channels".into(),
                },
                route: ChannelRoute::Merged,
            }),
            None,
        ]);
        let pump_until_recording =
            |sender: &mut backtracking_core::SenderEndpoint, session: &mut CaptureSession| {
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    sender
                        .publish("Ten channels", 48_000, 10, now_ns(), &[0.25; 4800], &[])
                        .unwrap();
                    session.poll();
                    session.drain(true);
                    if !session.inputs.is_empty()
                        && let Some(snapshot) = session.edit_snapshot()
                    {
                        return snapshot;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "Sender failed to record: {:?}",
                        session.error
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            };
        let frozen = pump_until_recording(&mut sender, &mut session);
        assert_eq!(frozen.groups[0][0].labels, old);
        sender
            .update_with_labels("Ten channels", true, 48_000, 10, &new)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while session.groups[0][0].labels != new {
            session.poll();
            assert!(
                Instant::now() < deadline,
                "Sender did not reconnect: {:?}",
                session.error
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(session.generation > frozen.generation);
        assert!(session.edit_snapshot().is_none());
        let resumed = pump_until_recording(&mut sender, &mut session);
        assert_eq!(resumed.groups[0][0].labels, new);
        assert_eq!(frozen.groups[0][0].labels, old);
        assert!(!frozen.snapshots[0].frame_range().is_empty());
    }

    fn addon_fixture(state: AddonState) -> AddonSnapshot {
        use backtracking_addon::protocol::{ChannelGroup, Format as AddonFormat, Source};
        AddonSnapshot {
            revision: 1,
            error: None,
            addons: vec![crate::addons::AddonInfo {
                id: "test.addon".into(),
                manifest: None,
                enabled: true,
                state,
                pid: None,
                message: None,
                settings: Vec::new(),
                actions: Vec::new(),
                control_allowed: false,
                control_asked: false,
                log: None,
                sources: vec![Source {
                    id: "main".into(),
                    name: "Six channels".into(),
                    sender: "abc-123".into(),
                    formats: vec![AddonFormat {
                        id: "5.1".into(),
                        label: "5.1".into(),
                    }],
                    format: "5.1".into(),
                    transport: None,
                    groups: Some(vec![ChannelGroup {
                        id: "bed".into(),
                        label: "Bed".into(),
                        channels: ["L", "R", "C", "LFE", "Ls", "Rs"]
                            .map(str::to_string)
                            .into(),
                        positioned: false,
                    }]),
                }],
            }],
        }
    }

    fn addon_selection() -> CaptureSource {
        CaptureSource::Addon {
            addon_id: "test.addon".into(),
            source_id: "main".into(),
            name: "Six channels".into(),
        }
    }

    fn activity_fixture(width: usize, rate: u32, seconds: usize, warm_peaks: bool) -> Controller {
        let mut controller = Controller::new().unwrap();
        let mut capture = SynchronizedCapture::new_with_budget(
            rate,
            width,
            None,
            DurationChoice::Minutes10,
            rate as usize * width * seconds,
        )
        .unwrap();
        capture.set_retain_silence(true);
        let frames = rate as usize / 10;
        let mut packet = vec![0.; frames * width];
        packet[0] = 0.25;
        for i in 0..seconds * 10 {
            capture
                .push_native_interleaved(i as u64 * 100_000_000, &packet, false)
                .unwrap();
        }
        if warm_peaks {
            let track = capture.capture().freeze().track(0).unwrap();
            let start = Instant::now();
            for i in 0..width {
                std::hint::black_box(track.channel_extrema(i, track.frame_range()));
            }
            eprintln!("built all native peaks in {:?}", start.elapsed());
        }
        let mut state = lock(&controller.state);
        state.capture = Some(capture);
        state.shape = Some((rate, vec![width]));
        state.capture_lanes = vec![Some(0), None];
        state.revision = 1;
        controller.source_status = SourceStatus::from_session(&state);
        drop(state);
        controller
    }

    #[test]
    fn activity_keeps_last_mask_while_waveform_worker_refreshes() {
        let mut controller = activity_fixture(8, 8000, 1, false);
        let (wake, ready) = mpsc::channel();
        controller.set_repaint(Arc::new(move || {
            let _ = wake.send(());
        }));
        let state = lock(&controller.state);
        assert_eq!(controller.try_active_channels(0), None);
        drop(state);
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(controller.try_active_channels(0), Some(1));
        let mut state = lock(&controller.state);
        let capture = state.capture.as_mut().unwrap();
        let mut frame = [0.; 8];
        frame[4] = 0.1;
        capture
            .push_native_interleaved(1_000_000_000, &frame, false)
            .unwrap();
        state.revision += 1;
        controller.source_status = SourceStatus::from_session(&state);
        assert_eq!(controller.try_active_channels(0), Some(1));
        drop(state);
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(controller.try_active_channels(0), Some(17));
        let mut state = lock(&controller.state);
        state.generation += 1;
        controller.source_status = SourceStatus::from_session(&state);
        assert_eq!(controller.try_active_channels(0), None);
    }

    #[test]
    #[ignore = "full-history waveform worker activity and window latency"]
    fn activity_worker_cost() {
        for (width, warm) in [(8, false), (12, false), (32, false), (12, true)] {
            let controller = activity_fixture(width, 48000, 600, warm);
            let (wake, ready) = mpsc::channel();
            controller.set_repaint(Arc::new(move || {
                let _ = wake.send(());
            }));
            let start = Instant::now();
            assert_eq!(controller.try_active_channels(0), None);
            let enqueue = start.elapsed();
            ready.recv_timeout(Duration::from_secs(120)).unwrap();
            assert_eq!(controller.try_active_channels(0), Some(1));
            let start = Instant::now();
            for _ in 0..10000 {
                assert_eq!(controller.try_active_channels(0), Some(1));
            }
            let cached = start.elapsed() / 10000;
            let reads = controller.activity.lock().unwrap();
            eprintln!(
                "width={width} existing_peaks={warm} window_enqueue={enqueue:?} worker={:?} window_cached={cached:?}",
                reads[0].worker_time
            );
        }
    }

    #[test]
    fn saved_native_route_follows_reopened_stereo_format() {
        let source = CaptureSource::System;
        let route = ChannelRoute::AllChannels;
        let wide = Format::sender(48000, 8);
        let stereo = Format::sender(48000, 2);
        assert_eq!(capture_channels(&source, &wide, route), Some(8));
        assert_eq!(capture_channels(&source, &stereo, route), Some(2));
        assert!(missing_capture_channel(&source, &wide, route).is_none());
        assert!(missing_capture_channel(&source, &stereo, route).is_none());
        let mut result = Vec::new();
        route_samples(&source, &stereo, route, &[0.25, -0.5], &mut result);
        assert_eq!(result, [0.25, -0.5]);
    }

    /// Opens `source` for the session as its device would come back, `stream` in place of WASAPI.
    fn reopen(session: &mut CaptureSession, source: CaptureSource, stream: Stream) {
        session.inputs.clear();
        let (reply, result) = mpsc::sync_channel(1);
        reply.send(Ok(stream)).unwrap();
        session.pending.push(PendingInput { source, result });
        session.poll_pending();
    }

    #[test]
    fn a_device_at_another_rate_continues_the_history_of_the_one_before() {
        for source in [CaptureSource::System, CaptureSource::DefaultMicrophone] {
            let mut session = CaptureSession::new();
            session.paused = false;
            session.history_budget_samples = 480_000;
            session.sources[0] = Some(SourceSettings {
                source: source.clone(),
                route: ChannelRoute::Merged,
            });
            let stub = |rate| Stream::Sender {
                receiver: None,
                format: Arc::new(Format::sender(rate, 2)),
                id: String::new(),
                error: None,
            };
            reopen(&mut session, source.clone(), stub(48_000));
            assert_eq!(session.shape, Some((48_000, vec![2])));
            session
                .capture
                .as_mut()
                .unwrap()
                .push_native_interleaved(0, &[0.25; 2 * 4800], false)
                .unwrap();
            let generation = session.generation;

            // The user switches to headphones that run at 44.1 kHz and play on.
            let mut sender = backtracking_core::SenderEndpoint::new().unwrap();
            sender.update("Headphones", true, 44_100, 2);
            let device = CaptureSource::Sender {
                id: sender.id().into(),
                name: "Headphones".into(),
            };
            let stream = Stream::open(device, Arc::new(|| {}), false).unwrap();
            reopen(&mut session, source.clone(), stream);
            assert_eq!(session.generation, generation, "{source:?}");
            assert_eq!(session.shape, Some((48_000, vec![2])));
            let held = |session: &CaptureSession| {
                session.capture.as_ref().unwrap().capture().frame_range()
            };
            assert_eq!(held(&session), 0..4800);

            // 100 ms at 44.1 kHz becomes 100 ms at the rate of the history it joins.
            let deadline = Instant::now() + Duration::from_secs(10);
            let start = now_ns();
            for packet in 0..10u64 {
                let samples = [0.5; 2 * 441];
                sender
                    .publish(
                        "Headphones",
                        44_100,
                        2,
                        start + packet * 10_000_000,
                        &samples,
                        &[],
                    )
                    .unwrap();
            }
            while held(&session).end < 9600 {
                session.drain(true);
                assert!(Instant::now() < deadline, "held {:?}", held(&session));
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(held(&session), 0..9600);
            let snapshot = session.edit_snapshot().unwrap();
            let mut samples = vec![0.0; 2 * 9600];
            assert!(snapshot.snapshots[0].read_frames(0, &mut samples));
            assert!(samples[..2 * 4000].iter().all(|&sample| sample == 0.25));
            assert!(
                samples[2 * 6000..2 * 9000]
                    .iter()
                    .all(|sample| (sample - 0.5).abs() < 0.01)
            );

            // Cleared, there is nothing left to match: the device's own rate is used again.
            session.clear();
            assert_eq!(session.shape, Some((44_100, vec![2])));
            assert!(held(&session).is_empty());
        }
    }

    fn device(rate: u32, channels: usize) -> Stream {
        Stream::Sender {
            receiver: None,
            format: Arc::new(Format::sender(rate, channels)),
            id: String::new(),
            error: None,
        }
    }

    /// Records 10 ms of `frame`, the channels of every source that records, over and over.
    fn record(session: &mut CaptureSession, frame: &[f32]) {
        let capture = session.capture.as_mut().unwrap();
        capture
            .push_native_interleaved(0, &frame.repeat(480), false)
            .unwrap();
        capture.reset_input();
    }

    /// The frame of `lane` in the middle of the 10 ms that were recorded as number `take`.
    fn recorded(session: &CaptureSession, lane: usize, take: usize) -> Vec<f32> {
        let capture = session.capture.as_ref().unwrap().capture();
        let snapshot = capture.track_snapshot(lane).unwrap();
        let first = (take * 480 + 240) * snapshot.channels;
        snapshot.samples[first..first + snapshot.channels].to_vec()
    }

    #[test]
    fn a_device_with_other_channels_keeps_the_history_of_both_lanes() {
        let mut session = CaptureSession::new();
        session.paused = false;
        session.history_budget_samples = 1_000_000;
        let lane = |source: &CaptureSource| {
            Some(SourceSettings {
                source: source.clone(),
                route: ChannelRoute::Merged,
            })
        };
        let microphone = CaptureSource::DefaultMicrophone;
        session.sources = vec![lane(&CaptureSource::System), lane(&microphone)];
        reopen(&mut session, CaptureSource::System, device(48_000, 2));
        reopen(&mut session, microphone.clone(), device(48_000, 1));
        assert_eq!(session.shape, Some((48_000, vec![2, 1])));
        record(&mut session, &[0.5, -0.5, 0.25]);
        // A stereo interface takes over from the mono microphone: its audio is in both channels.
        let generation = session.generation;
        reopen(&mut session, microphone.clone(), device(48_000, 2));
        assert_ne!(session.generation, generation);
        assert_eq!(session.shape, Some((48_000, vec![2, 2])));
        record(&mut session, &[0.5, -0.5, 0.75, -0.75]);
        // And back: the lane stays stereo for the audio it holds.
        reopen(&mut session, microphone.clone(), device(48_000, 1));
        assert_eq!(session.shape, Some((48_000, vec![2, 2])));
        assert_eq!(session.groups[1][0].labels, ["Channel 1", "Channel 2"]);
        record(&mut session, &[0.5, -0.5, 0.125]);
        for (take, wanted) in [[0.25, 0.25], [0.75, -0.75], [0.125, 0.125]]
            .iter()
            .enumerate()
        {
            assert_eq!(recorded(&session, 0, take), [0.5, -0.5]);
            assert_eq!(recorded(&session, 1, take), wanted);
        }
        assert!(session.statuses.iter().all(Option::is_none));

        // Another opening of the same device changes nothing.
        let generation = session.generation;
        reopen(&mut session, microphone.clone(), device(48_000, 1));
        assert_eq!(session.generation, generation);
        // Cleared, there is nothing that needs the stereo channels any more.
        session.clear();
        assert_eq!(session.shape, Some((48_000, vec![2, 1])));
        assert_eq!(session.groups[1][0].labels, ["Channel 1"]);
    }

    #[test]
    fn a_lane_that_starts_later_leaves_the_history_of_the_others_alone() {
        let mut session = CaptureSession::new();
        session.paused = false;
        session.history_budget_samples = 1_000_000;
        let microphone = CaptureSource::DefaultMicrophone;
        session.sources = [microphone.clone(), CaptureSource::System]
            .map(|source| {
                Some(SourceSettings {
                    source,
                    route: ChannelRoute::Merged,
                })
            })
            .into();
        // No microphone is there yet, so the system's sound is lane B on its own.
        reopen(&mut session, CaptureSource::System, device(44_100, 2));
        assert_eq!(session.capture_lanes, [None, Some(0)]);
        record(&mut session, &[0.5, -0.5]);
        reopen(&mut session, microphone, device(48_000, 1));
        assert_eq!(session.capture_lanes, [Some(0), Some(1)]);
        assert_eq!(session.shape, Some((44_100, vec![1, 2])));
        record(&mut session, &[0.25, 0.75, -0.75]);
        assert_eq!(recorded(&session, 0, 0), [0.0]);
        assert_eq!(recorded(&session, 1, 0), [0.5, -0.5]);
        assert_eq!(recorded(&session, 0, 1), [0.25]);
        assert_eq!(recorded(&session, 1, 1), [0.75, -0.75]);
        assert_eq!(SourceStatus::from_session(&session).statuses, [None, None]);
    }

    #[test]
    fn all_channels_of_a_device_go_on_beside_stereo_ones() {
        let mut session = CaptureSession::new();
        session.paused = false;
        session.history_budget_samples = 1_000_000;
        session.sources[0] = Some(SourceSettings {
            source: CaptureSource::System,
            route: ChannelRoute::AllChannels,
        });
        reopen(&mut session, CaptureSource::System, device(48_000, 8));
        let wide = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8];
        record(&mut session, &wide);
        // Headphones take over from the receiver.
        reopen(&mut session, CaptureSource::System, device(48_000, 2));
        assert_eq!(session.shape, Some((48_000, vec![8])));
        assert_eq!(
            SourceStatus::from_session(&session).statuses[0].as_deref(),
            Some("All channels is unavailable. Using Merged.")
        );
        session.update_error();
        assert_eq!(session.error, None);
        record(&mut session, &[0.5, -0.5]);
        assert_eq!(recorded(&session, 0, 0), wide);
        assert_eq!(
            recorded(&session, 0, 1),
            [0.5, -0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
        );
        // A resumed capture keeps the wide lane while it holds such audio, and not after that.
        session.pause();
        session.resume();
        assert_eq!(session.shape, Some((48_000, vec![8])));
        for _ in 0..DurationChoice::Seconds20.seconds() * 100 {
            record(&mut session, &[0.5, -0.5]);
        }
        session.pause();
        session.resume();
        assert_eq!(session.shape, Some((48_000, vec![2])));
        assert_eq!(recorded(&session, 0, 0), [0.5, -0.5]);
    }

    #[test]
    fn a_lane_that_cannot_record_keeps_its_audio() {
        let mut session = CaptureSession::new();
        session.paused = false;
        session.history_budget_samples = 1_000_000;
        let lane = |route| {
            Some(SourceSettings {
                source: CaptureSource::System,
                route,
            })
        };
        session.sources = vec![lane(ChannelRoute::Side), lane(ChannelRoute::Merged)];
        reopen(&mut session, CaptureSource::System, device(48_000, 2));
        record(&mut session, &[0.25, 0.5, -0.5]);
        // A mono device has no side.
        reopen(&mut session, CaptureSource::System, device(48_000, 1));
        assert_eq!(session.capture_lanes, [Some(0), Some(1)]);
        assert!(session.statuses[0].is_some());
        assert!(!session.records(0) && session.records(1));
        record(&mut session, &[0.75]);
        assert_eq!(recorded(&session, 0, 0), [0.25]);
        assert_eq!(recorded(&session, 0, 1), [0.0]);
        assert_eq!(recorded(&session, 1, 0), [0.5, -0.5]);
        assert_eq!(recorded(&session, 1, 1), [0.75, 0.75]);
        reopen(&mut session, CaptureSource::System, device(48_000, 2));
        assert!(session.statuses[0].is_none());
        record(&mut session, &[0.125, 0.5, -0.5]);
        assert_eq!(recorded(&session, 0, 2), [0.125]);
        // Without audio to keep it is taken out, as when it could never record.
        reopen(&mut session, CaptureSource::System, device(48_000, 1));
        session.clear();
        assert_eq!(session.capture_lanes, [None, Some(0)]);
    }

    #[test]
    fn a_lane_that_starts_over_says_so_until_the_history_is_full_again() {
        let mut session = CaptureSession::new();
        session.paused = false;
        session.history_budget_samples = 48_000 * 5;
        session.sources[0] = Some(SourceSettings {
            source: CaptureSource::DefaultMicrophone,
            route: ChannelRoute::Merged,
        });
        let status = |session: &CaptureSession| SourceStatus::from_session(session).statuses;
        reopen(
            &mut session,
            CaptureSource::DefaultMicrophone,
            device(16_000, 1),
        );
        record(&mut session, &[0.25]);
        assert_eq!(status(&session)[0], None);
        reopen(
            &mut session,
            CaptureSource::DefaultMicrophone,
            device(48_000, 1),
        );
        assert!(!session.holds_audio());
        let started_over = "This source came back in another format, so its history started over.";
        assert_eq!(status(&session)[0].as_deref(), Some(started_over));
        record(&mut session, &[0.25]);
        assert_eq!(status(&session)[0].as_deref(), Some(started_over));
        for _ in 0..500 {
            record(&mut session, &[0.25]);
        }
        assert_eq!(status(&session)[0], None);
    }

    #[test]
    fn a_better_device_is_not_recorded_at_the_rate_of_a_headset_microphone() {
        for (held, device, kept) in [
            (16_000, 48_000, false),
            (16_000, 8_000, true),
            (44_100, 96_000, true),
            (96_000, 48_000, true),
        ] {
            let mut session = CaptureSession::new();
            session.paused = false;
            session.history_budget_samples = 480_000;
            session.sources[0] = Some(SourceSettings {
                source: CaptureSource::DefaultMicrophone,
                route: ChannelRoute::Merged,
            });
            let stub = |rate| Stream::Sender {
                receiver: None,
                format: Arc::new(Format::sender(rate, 1)),
                id: String::new(),
                error: None,
            };
            reopen(&mut session, CaptureSource::DefaultMicrophone, stub(held));
            session
                .capture
                .as_mut()
                .unwrap()
                .push_native_interleaved(0, &[0.25; 800], false)
                .unwrap();
            reopen(&mut session, CaptureSource::DefaultMicrophone, stub(device));
            assert_eq!(session.holds_audio(), kept, "{held} to {device}");
            let rate = if kept { held } else { device };
            assert_eq!(session.shape, Some((rate, vec![1])));
        }
    }

    #[test]
    fn a_device_at_another_rate_sets_the_rate_while_nothing_is_held() {
        let mut session = CaptureSession::new();
        session.paused = false;
        session.history_budget_samples = 480_000;
        for rate in [48_000, 44_100, 96_000] {
            let stub = Stream::Sender {
                receiver: None,
                format: Arc::new(Format::sender(rate, 2)),
                id: String::new(),
                error: None,
            };
            reopen(&mut session, CaptureSource::System, stub);
            assert_eq!(session.shape, Some((rate, vec![2])));
        }
    }

    #[test]
    fn positioned_channels_follow_narrow_routes_and_native_wide_lanes() {
        let mut snapshot = addon_fixture(AddonState::Running);
        let source = &mut snapshot.addons[0].sources[0];
        source.groups.as_mut().unwrap()[0].positioned = true;
        assert_eq!(
            positioned_lane_channel(source, ChannelRoute::Right, 5),
            Some(5)
        );
        source.groups.as_mut().unwrap()[0].channels.truncate(2);
        assert_eq!(
            positioned_lane_channel(source, ChannelRoute::Right, 1),
            Some(0)
        );
        assert_eq!(
            positioned_lane_channel(source, ChannelRoute::Right, 0),
            None
        );
        assert_eq!(
            positioned_lane_channel(source, ChannelRoute::Left, 0),
            Some(0)
        );
        assert_eq!(
            positioned_lane_channel(source, ChannelRoute::Merged, 1),
            Some(1)
        );
        assert_eq!(positioned_lane_channel(source, ChannelRoute::Mid, 0), None);
        assert_eq!(positioned_lane_channel(source, ChannelRoute::Side, 1), None);
    }

    #[test]
    fn removing_positioned_stops_new_states_but_keeps_frozen_history() {
        use backtracking_addon::protocol::ChannelPosition;
        let mut session = retained_addon_session();
        let mut description = addon_fixture(AddonState::Running);
        description.revision = 2;
        description.addons[0].sources[0].groups.as_mut().unwrap()[0].positioned = true;
        session.apply_addon_snapshot(Arc::new(description.clone()));
        record_at(&mut session, 1_000_000);
        let mut message = AddonPositions {
            sequence: 1,
            addon_id: "test.addon".into(),
            source_id: "main".into(),
            time: 1_100_000,
            channels: vec![ChannelPosition::new(2, -0.5, 0.5, 0.0)],
        };
        session.receive_positions(&message);
        assert_eq!(session.positions[0].freeze().len(), 1);
        message.time = 2_100_000;
        session.receive_positions(&message);
        description.revision = 3;
        description.addons[0].sources[0].groups.as_mut().unwrap()[0].channels[2] = "Renamed".into();
        session.apply_addon_snapshot(Arc::new(description.clone()));
        record_at(&mut session, 2_000_000);
        assert_eq!(
            session.positions[0].freeze().len(),
            2,
            "label changes must preserve future states"
        );
        let frozen = session.positions[0].freeze();
        description.revision = 4;
        description.addons[0].sources[0].groups.as_mut().unwrap()[0].positioned = false;
        session.apply_addon_snapshot(Arc::new(description));
        message.time = 2_150_000;
        session.receive_positions(&message);
        assert_eq!(session.positions[0].freeze().len(), 2);
        assert_eq!(frozen.len(), 2);
        // The positions go with the audio, once a clear can no longer be undone.
        session.clear();
        assert_eq!(session.positions[0].freeze().len(), 2);
        session.expire_cleared(Instant::now() + backtracking_core::UNDO_CLEAR);
        assert!(session.positions[0].freeze().is_empty());
        assert_eq!(frozen.len(), 2);
    }

    #[test]
    fn a_clear_is_undone_with_all_that_belongs_to_the_audio() {
        let mut session = retained_addon_session();
        let mut description = addon_fixture(AddonState::Running);
        description.revision = 2;
        description.addons[0].sources[0].groups.as_mut().unwrap()[0].positioned = true;
        session.apply_addon_snapshot(Arc::new(description));
        record_at(&mut session, 1_000_000);
        session.receive_positions(&AddonPositions {
            sequence: 1,
            addon_id: "test.addon".into(),
            source_id: "main".into(),
            time: 1_100_000,
            channels: vec![backtracking_addon::protocol::ChannelPosition::new(
                2, -0.5, 0.5, 0.0,
            )],
        });
        let (samples, positions) = (retained_samples(&session), session.positions[0].freeze());
        let (generation, held) = (session.generation, session.positions[0].freeze().len());
        assert_eq!(held, 1);

        session.clear();
        assert_ne!(session.generation, generation);
        assert!(SourceStatus::from_session(&session).can_undo_clear);
        assert!(session.next_wait(Instant::now()).unwrap() <= backtracking_core::UNDO_CLEAR);
        assert!(retained_samples(&session).iter().all(Vec::is_empty));
        session.poll();
        assert_eq!(session.positions[0].freeze().len(), held);
        let (generation, revision) = (session.generation, session.revision);
        session.undo_clear();
        assert_eq!(retained_samples(&session), samples);
        assert_eq!(session.positions[0].freeze().len(), positions.len());
        assert_eq!(
            session.generation, generation,
            "a new selection stays valid"
        );
        assert_ne!(session.revision, revision);
        assert!(!SourceStatus::from_session(&session).can_undo_clear);

        // While paused nothing arrives that would take the place of the audio.
        session.clear();
        session.paused = true;
        session.expire_cleared(Instant::now() + backtracking_core::UNDO_CLEAR);
        assert!(!SourceStatus::from_session(&session).can_undo_clear);
        assert_eq!(session.next_wait(Instant::now()), None);
        session.undo_clear();
        assert!(retained_samples(&session).iter().all(Vec::is_empty));
        assert!(session.positions[0].freeze().is_empty());
    }

    #[test]
    fn addon_identity_and_source_list_do_not_duplicate_its_sender() {
        let snapshot = addon_fixture(AddonState::Running);
        let source = addon_selection();
        assert!(source.same_source(&CaptureSource::Addon {
            addon_id: "test.addon".into(),
            source_id: "main".into(),
            name: "New name".into(),
        }));
        let listed = sources_with_addons(
            vec![CaptureSource::System, CaptureSource::DefaultMicrophone],
            vec![
                SenderInfo {
                    id: "abc-123".into(),
                    name: "Unlabelled".into(),
                    sample_rate: 48000,
                    channels: 6,
                },
                SenderInfo {
                    id: "def-456".into(),
                    name: "Other".into(),
                    sample_rate: 48000,
                    channels: 2,
                },
            ],
            &snapshot,
        );
        assert_eq!(listed.len(), 4);
        assert_eq!(listed[2], source);
        assert!(matches!(&listed[3], CaptureSource::Sender { id, .. } if id == "def-456"));
    }

    fn retained_addon_session() -> CaptureSession {
        let mut session = CaptureSession::new();
        session.sources = vec![
            Some(SourceSettings {
                source: addon_selection(),
                route: ChannelRoute::Merged,
            }),
            Some(SourceSettings {
                source: CaptureSource::System,
                route: ChannelRoute::Merged,
            }),
        ];
        session.addon_snapshot = Some(Arc::new(addon_fixture(AddonState::Running)));
        session.formats = vec![
            Some(Arc::new(Format::sender(48_000, 6))),
            Some(Arc::new(Format::sender(48_000, 2))),
        ];
        session.history_budget_samples = 1024;
        session.paused = false;
        session.configure_capture();
        session.inputs.push(Input {
            source: addon_selection(),
            stream: Stream::Sender {
                receiver: None,
                format: Arc::clone(session.formats[0].as_ref().unwrap()),
                id: "abc-123".into(),
                error: None,
            },
        });
        session
            .capture
            .as_mut()
            .unwrap()
            .push_native_interleaved_with_markers(0, &[0.5; 80], false, &[])
            .unwrap();
        session
    }

    /// Ten more frames of both lanes arrive, which start at `time`.
    fn record_at(session: &mut CaptureSession, time: u64) {
        let capture = session.capture.as_mut().unwrap();
        capture
            .push_native_interleaved_with_markers(time, &[0.5; 80], false, &[])
            .unwrap();
        session.drain(false);
    }

    fn retained_samples(session: &CaptureSession) -> [Vec<f32>; 2] {
        std::array::from_fn(|lane| {
            session
                .capture
                .as_ref()
                .unwrap()
                .capture()
                .track_snapshot(lane)
                .unwrap()
                .samples
        })
    }

    fn reopen_retained_sender(session: &mut CaptureSession, rate: u32, channels: usize) {
        let (reply, result) = mpsc::sync_channel(1);
        reply
            .send(Ok(Stream::Sender {
                receiver: None,
                format: Arc::new(Format::sender(rate, channels)),
                id: "abc-123".into(),
                error: None,
            }))
            .unwrap();
        session.pending.push(PendingInput {
            source: session.sources[0].as_ref().unwrap().source.clone(),
            result,
        });
        session.poll_pending();
    }

    #[test]
    fn a_source_that_stops_is_opened_again_at_once_unless_it_was_just_opened() {
        let source = CaptureSource::Sender {
            id: "not-there".into(),
            name: "Gone".into(),
        };
        let mut session = CaptureSession::new();
        session.sources = vec![
            Some(SourceSettings {
                source: source.clone(),
                route: ChannelRoute::Merged,
            }),
            None,
        ];
        session.paused = false;
        let stop = |session: &mut CaptureSession| {
            session.inputs.push(Input {
                source: source.clone(),
                stream: Stream::Sender {
                    receiver: None,
                    format: Arc::new(Format::sender(48_000, 2)),
                    id: "not-there".into(),
                    error: Some("stopped".into()),
                },
            });
            // The last round of looking for missing sources has just been.
            session.next_retry = Instant::now() + RETRY_DELAY;
            session.poll();
            assert!(session.inputs.is_empty());
        };
        stop(&mut session);
        assert_eq!(session.pending.len(), 1);

        session.pending.clear();
        stop(&mut session);
        assert!(session.pending.is_empty());
        assert!(session.next_retry > Instant::now());

        session.last_opening = Instant::now().checked_sub(RETRY_DELAY);
        stop(&mut session);
        assert_eq!(session.pending.len(), 1);
    }

    #[test]
    fn addon_disappearance_and_return_preserve_both_lanes() {
        for state in [
            AddonState::Stopped,
            AddonState::Starting,
            AddonState::Failed(backtracking_addon::Error::new("crashed")),
        ] {
            let mut session = retained_addon_session();
            let samples = retained_samples(&session);
            let generation = session.generation;
            let groups = session.groups.clone();
            let mut snapshot = addon_fixture(state);
            snapshot.revision = 2;
            snapshot.addons[0].sources.clear();
            session.apply_addon_snapshot(Arc::new(snapshot));
            assert_eq!(retained_samples(&session), samples);
            assert_eq!(session.generation, generation);
            assert_eq!(session.groups, groups);
            assert!(session.inputs.is_empty());
            assert!(session.statuses[0].is_some());
            // Reconfiguring another input must not erase the missing source's status.
            session.configure_capture();
            assert!(session.statuses[0].is_some());
            let mut snapshot = addon_fixture(AddonState::Running);
            snapshot.revision = 3;
            snapshot.addons[0].sources[0].sender = "abc-124".into();
            session.apply_addon_snapshot(Arc::new(snapshot));
            reopen_retained_sender(&mut session, 48_000, 6);
            assert_eq!(retained_samples(&session), samples);
            assert_eq!(session.generation, generation);
            assert!(session.statuses[0].is_none());
            session
                .capture
                .as_mut()
                .unwrap()
                .push_native_interleaved_with_markers(208_334, &[0.25; 80], false, &[])
                .unwrap();
            let resumed = retained_samples(&session);
            for lane in 0..2 {
                assert!(resumed[lane].len() > samples[lane].len());
                assert_eq!(&resumed[lane][..samples[lane].len()], &samples[lane]);
            }
        }
    }

    #[test]
    fn addon_group_and_format_labels_preserve_both_lanes() {
        let mut session = retained_addon_session();
        let samples = retained_samples(&session);
        let generation = session.generation;
        let mut snapshot = addon_fixture(AddonState::Running);
        snapshot.revision = 2;
        snapshot.addons[0].sources[0].groups.as_mut().unwrap()[0].channels[0] = "Left".into();
        session.apply_addon_snapshot(Arc::new(snapshot.clone()));
        assert_eq!(retained_samples(&session), samples);
        assert_eq!(session.generation, generation);
        assert_eq!(session.groups[0][0].labels[0], "Left");
        assert_eq!(session.inputs.len(), 1);
        snapshot.revision = 3;
        snapshot.addons[0].sources[0].format = "renamed".into();
        snapshot.addons[0].sources[0].formats[0].id = "renamed".into();
        session.apply_addon_snapshot(Arc::new(snapshot));
        reopen_retained_sender(&mut session, 48_000, 6);
        assert_eq!(retained_samples(&session), samples);
        assert_eq!(session.generation, generation);
    }

    /// A surround file, one with more channels in another order, and the first one again: the
    /// lane keeps its audio, and each position stays with the channel it belongs to.
    #[test]
    fn an_addon_that_opens_another_layout_keeps_its_audio_and_positions() {
        use backtracking_addon::protocol::ChannelPosition;
        const WIDE: [&str; 8] = ["L", "R", "C", "LFE", "Lb", "Rb", "Ls", "Rs"];
        let mut session = retained_addon_session();
        session.history_budget_samples = 48_000;
        session.reset_capture();
        session.configure_capture();
        let mut description = addon_fixture(AddonState::Running);
        description.addons[0].sources[0].groups.as_mut().unwrap()[0].positioned = true;
        let surround = description.addons[0].sources[0].clone();
        let mut wide = surround.clone();
        wide.format = "7.1".into();
        wide.formats[0].id = "7.1".into();
        wide.groups.as_mut().unwrap()[0].channels = WIDE.map(str::to_owned).into();

        // The left surround channel is at 0.25, 0.5 and 0.75 in the three files.
        let files = [(&surround, 4), (&wide, 6), (&surround, 4)];
        for (index, (source, left_surround)) in (1u64..).zip(files) {
            let held = session.groups.clone();
            description.revision += 1;
            description.addons[0].sources[0] = source.clone();
            session.apply_addon_snapshot(Arc::new(description.clone()));
            let place = index as f64 / 4.0;
            session.receive_positions(&AddonPositions {
                sequence: index,
                addon_id: "test.addon".into(),
                source_id: "main".into(),
                time: index * 1_000_000_000,
                channels: vec![ChannelPosition::new(left_surround, place, 0.5, 0.0)],
            });
            if index > 1 {
                // What is held keeps its names until the stream of the new file is open.
                assert!(session.inputs.is_empty());
                assert_eq!(session.groups, held);
                let width = source.groups.as_ref().unwrap()[0].channels.len();
                reopen_retained_sender(&mut session, 48_000, width);
            }
            let mut frame = vec![0.0; if left_surround == 6 { 8 } else { 6 }];
            frame[left_surround as usize] = place as f32;
            let capture = session.capture.as_mut().unwrap();
            for (lane, frame) in [frame, vec![0.5, -0.5]].iter().enumerate() {
                let samples = frame.repeat(1_000);
                capture
                    .push(lane, index * 1_000_000_000, 48_000, &samples)
                    .unwrap();
            }
            session.drain(true);
            let width = if index == 1 { 6 } else { 8 };
            assert_eq!(session.shape, Some((48_000, vec![width, 2])));
        }

        assert_eq!(session.groups[0][0].labels, WIDE);
        let positions = session.positions[0].freeze();
        let keys = positions.channel_positions(6, 0..u64::MAX);
        assert_eq!(
            keys.iter().map(|key| key.position.x).collect::<Vec<_>>(),
            [0.25, 0.5, 0.75]
        );
        assert_eq!(positions.len(), 3);
        let [lane, stereo] = retained_samples(&session);
        for key in keys {
            // Away from the fades between the files.
            let middle = key.frame as usize + 500;
            let frame = &lane[middle * 8..][..8];
            assert_eq!(f64::from(frame[6]), key.position.x);
            assert!((0..8).all(|channel| channel == 6 || frame[channel] == 0.0));
            assert_eq!(stereo[middle * 2..][..2], [0.5, -0.5]);
        }

        // Another name for a channel changes nothing about where the channels go.
        let generation = session.generation;
        description.revision += 1;
        description.addons[0].sources[0].groups.as_mut().unwrap()[0].channels[2] = "Vocals".into();
        session.apply_addon_snapshot(Arc::new(description));
        session.configure_capture();
        assert_eq!(session.source_groups[0][0].labels[2], "Vocals");
        assert_eq!(session.groups[0][0].labels, WIDE);
        assert_eq!(session.generation, generation);
        assert_eq!(retained_samples(&session), [lane, stereo]);
    }

    #[test]
    fn missing_sender_registration_and_a_real_format_change_preserve_both_lanes() {
        for (rate, channels) in [(96_000, 6), (48_000, 8)] {
            let mut session = retained_addon_session();
            session.sources[0].as_mut().unwrap().source = CaptureSource::Sender {
                id: "abc-123".into(),
                name: "Sender".into(),
            };
            session.inputs[0].source = session.sources[0].as_ref().unwrap().source.clone();
            session.configure_capture();
            let samples = retained_samples(&session);
            let generation = session.generation;
            session.check_sender_layouts();
            assert_eq!(retained_samples(&session), samples);
            assert_eq!(session.generation, generation);
            assert!(session.inputs.is_empty());
            assert_eq!(
                session.statuses[0].as_deref(),
                Some("The Sender is not running")
            );
            reopen_retained_sender(&mut session, 48_000, 6);
            assert_eq!(retained_samples(&session), samples);
            assert_eq!(session.generation, generation);
            assert!(session.statuses[0].is_none());
            session.inputs.clear();
            reopen_retained_sender(&mut session, rate, channels);
            assert_eq!(session.shape, Some((48_000, vec![channels, 2])));
            assert_eq!(session.generation > generation, channels != 6);
            let [wide, stereo] = retained_samples(&session);
            assert_eq!(stereo, samples[1]);
            for frame in wide.chunks_exact(channels) {
                assert!(frame[..6].iter().all(|&sample| sample == 0.5));
                assert!(frame[6..].iter().all(|&sample| sample == 0.0));
            }
        }
    }

    #[test]
    fn two_sender_connections_keep_counted_packets_and_fade_jittered_joins() {
        for jitter in [false, true] {
            let mut session = CaptureSession::new();
            session.paused = false;
            session.history_budget_samples = 48000;
            session.discard_before_ns = 0;
            let mut endpoints: [backtracking_core::SenderEndpoint; 2] =
                std::array::from_fn(|lane| {
                    let mut endpoint = backtracking_core::SenderEndpoint::new().unwrap();
                    endpoint.update("Packet clock test", true, 48000, 1);
                    let source = CaptureSource::Sender {
                        id: endpoint.id().into(),
                        name: "Packet clock test".into(),
                    };
                    let stream = Stream::open(source.clone(), Arc::new(|| {}), false).unwrap();
                    session.formats[lane] = Some(Arc::clone(stream.format()));
                    session.sources[lane] = Some(SourceSettings {
                        source: source.clone(),
                        route: ChannelRoute::Merged,
                    });
                    session.inputs.push(Input { source, stream });
                    endpoint
                });
            session.configure_capture();
            let samples: Vec<_> = (0..480).map(|i| 0.2 + i as f32 / 1000.).collect();
            for i in 0..20 {
                for (lane, endpoint) in endpoints.iter_mut().enumerate() {
                    let time = 1_000_000_000
                        + i * 10_000_000
                        + if jitter && lane == 0 {
                            i % 2 * 1_000_000
                        } else {
                            0
                        };
                    endpoint
                        .publish("Packet clock test", 48000, 1, time, &samples, &[])
                        .unwrap();
                }
                session.drain(false);
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while session
                .capture
                .as_ref()
                .unwrap()
                .capture()
                .frame_range()
                .end
                < 19 * 480
            {
                assert!(
                    Instant::now() < deadline,
                    "last Sender packet was not received"
                );
                std::thread::yield_now();
                session.drain(false);
            }
            session.drain(true);
            let audio = session
                .capture
                .as_ref()
                .unwrap()
                .capture()
                .track_snapshot(0)
                .unwrap()
                .samples;
            if jitter {
                for i in 1..19 {
                    let start = i * 480 + 48;
                    assert_eq!(audio[start], 0.);
                    assert_eq!(audio[start + 100], samples[100]);
                    assert_eq!(audio[start + 479], 0.);
                }
            } else {
                assert_eq!(audio, samples.repeat(20));
            }
        }
    }

    #[test]
    fn sender_audio_switched_off_preserves_both_lanes() {
        let mut endpoint = backtracking_core::SenderEndpoint::new().unwrap();
        endpoint.update("Retention test", true, 48_000, 6);
        let mut session = retained_addon_session();
        session.sources[0].as_mut().unwrap().source = CaptureSource::Sender {
            id: endpoint.id().into(),
            name: "Sender".into(),
        };
        session.inputs[0].source = session.sources[0].as_ref().unwrap().source.clone();
        if let Stream::Sender { id, .. } = &mut session.inputs[0].stream {
            *id = endpoint.id().into();
        }
        let samples = retained_samples(&session);
        let generation = session.generation;
        session.check_sender_layouts();
        assert_eq!(session.inputs.len(), 1);
        endpoint.update("Retention test", false, 48_000, 6);
        session.next_layout_check = Instant::now();
        session.check_sender_layouts();
        assert!(session.inputs.is_empty());
        assert_eq!(retained_samples(&session), samples);
        assert_eq!(session.generation, generation);
        assert!(session.statuses[0].is_some());
    }

    #[test]
    fn stopped_addon_has_status_without_repeated_connection_attempts() {
        let mut session = CaptureSession::new();
        session.sources = vec![
            Some(SourceSettings {
                source: addon_selection(),
                route: ChannelRoute::Merged,
            }),
            None,
        ];
        session.addon_snapshot = Some(Arc::new(addon_fixture(AddonState::Stopped)));
        session.paused = false;
        assert!(!session.source_missing());
        session.request_missing();
        assert!(session.pending.is_empty());
        assert_eq!(
            session.statuses[0].as_deref(),
            Some("The add-on is stopped")
        );
        session.update_error();
        assert!(session.error.is_none());
    }

    #[test]
    fn wide_sender_ignores_saved_stereo_route_and_preserves_native_channels() {
        let mut session = CaptureSession::new();
        let source = addon_selection();
        session.sources = vec![
            Some(SourceSettings {
                source: source.clone(),
                route: ChannelRoute::Left,
            }),
            None,
        ];
        session.addon_snapshot = Some(Arc::new(addon_fixture(AddonState::Running)));
        session.formats[0] = Some(Arc::new(Format::sender(10, 6)));
        session.history_budget_samples = 120;
        session.configure_capture();
        assert_eq!(session.shape, Some((10, vec![6])));
        assert_eq!(session.groups[0][0].channels, 0..6);
        assert_eq!(
            session.groups[0][0].labels,
            ["L", "R", "C", "LFE", "Ls", "Rs"]
        );
        let input = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6];
        let mut routed = Vec::new();
        route_samples(
            &source,
            session.formats[0].as_ref().unwrap(),
            ChannelRoute::Left,
            &input,
            &mut routed,
        );
        assert_eq!(routed, input);
        assert_eq!(
            session
                .capture
                .as_ref()
                .unwrap()
                .capture()
                .effective_retention_seconds(),
            2.0
        );
    }

    #[test]
    fn second_lane_over_64_is_refused_without_allocating_its_channels() {
        let mut session = CaptureSession::new();
        session.sources = ["abc-1", "abc-2"]
            .map(|id| {
                Some(SourceSettings {
                    source: CaptureSource::Sender {
                        id: id.into(),
                        name: id.into(),
                    },
                    route: ChannelRoute::Merged,
                })
            })
            .into();
        session.formats = vec![
            Some(Arc::new(Format::sender(48_000, 40))),
            Some(Arc::new(Format::sender(48_000, 25))),
        ];
        session.history_budget_samples = 640;
        session.configure_capture();
        assert_eq!(session.shape, Some((48_000, vec![40])));
        assert!(
            session.statuses[1]
                .as_ref()
                .unwrap()
                .contains("limit is 64")
        );
        assert!(
            session
                .capture
                .as_ref()
                .unwrap()
                .capture()
                .track_channels(1)
                .is_none()
        );
        session.formats[1] = Some(Arc::new(Format::sender(48_000, 24)));
        session.configure_capture();
        assert_eq!(session.shape, Some((48_000, vec![40, 24])));
        assert!(session.statuses[1].is_none());
    }

    fn sender_lanes(lanes: &[(&str, ChannelRoute)]) -> Sources {
        lanes
            .iter()
            .map(|&(id, route)| {
                Some(SourceSettings {
                    source: CaptureSource::Sender {
                        id: id.into(),
                        name: id.into(),
                    },
                    route,
                })
            })
            .collect()
    }

    #[test]
    fn lanes_that_are_off_are_taken_out_and_later_lanes_move_up() {
        let [a, b, c] = ["abc-1", "abc-2", "abc-3"]
            .map(|id| sender_lanes(&[(id, ChannelRoute::Merged)]).pop().unwrap());
        // Lane B off: C becomes B.
        assert_eq!(
            compact_sources(vec![a.clone(), None, c.clone()]),
            [a.clone(), c.clone()]
        );
        // Two lanes, B off, as version 0.2.1 stored them: one lane.
        assert_eq!(
            compact_sources(vec![a.clone(), None]),
            std::slice::from_ref(&a)
        );
        assert_eq!(
            compact_sources(vec![None, b.clone(), c.clone()]),
            [b.clone(), c]
        );
        // Every lane off leaves lane A on system audio, as a new installation starts.
        assert_eq!(
            compact_sources(vec![None, None]),
            [Some(SourceSettings::default())]
        );
        assert_eq!(
            compact_sources(Vec::new()),
            [Some(SourceSettings::default())]
        );
        // No more than 64 lanes.
        let many = compact_sources(vec![a.clone(); 70]);
        assert_eq!(many.len(), MAX_LANES);
        // The controller holds the compact list.
        let mut controller = Controller::new().unwrap();
        controller.set_sources(vec![a.clone(), None, b.clone()]);
        assert_eq!(controller.sources(), &[a, b]);
        assert_eq!(controller.lane_count(), 2);
    }

    #[test]
    fn a_lane_past_64_channels_in_all_is_refused_by_name_and_later_lanes_still_start() {
        let mut session = CaptureSession::new();
        session.sources = sender_lanes(&[
            ("abc-1", ChannelRoute::Merged),
            ("abc-2", ChannelRoute::Merged),
            ("abc-3", ChannelRoute::Merged),
            ("abc-4", ChannelRoute::Merged),
            ("abc-5", ChannelRoute::Merged),
        ]);
        session.fit_lanes();
        session.formats = [40, 20, 8, 4, 2]
            .map(|channels| Some(Arc::new(Format::sender(48_000, channels))))
            .into();
        session.history_budget_samples = 6_400;
        session.configure_capture();
        // A, B and D fit in 64 channels; C would make 68 and E 66.
        assert_eq!(session.shape, Some((48_000, vec![40, 20, 4])));
        assert_eq!(
            session.capture_lanes,
            [Some(0), Some(1), None, Some(2), None]
        );
        assert_eq!(
            session.statuses[2].as_deref(),
            Some(
                "Source C cannot start: the sources up to it would have 68 channels in all, and \
                 the limit is 64."
            )
        );
        assert!(
            session.statuses[4]
                .as_deref()
                .unwrap()
                .starts_with("Source E cannot start: the sources up to it would have 66 channels"),
            "{:?}",
            session.statuses[4]
        );
        assert!(session.statuses[..2].iter().all(Option::is_none));
        assert!(session.statuses[3].is_none());
        let capture = session.capture.as_ref().unwrap().capture();
        assert_eq!(capture.lane_count(), 3);
        assert_eq!(capture.track_channels(2), Some(4));
        assert_eq!(
            SourceStatus::from_session(&session).channels,
            [Some(40), Some(20), None, Some(4), None]
        );
        // Lane C gets room once A narrows.
        session.formats[0] = Some(Arc::new(Format::sender(48_000, 32)));
        session.configure_capture();
        assert_eq!(session.shape, Some((48_000, vec![32, 20, 8, 4])));
        assert!(session.statuses[2].is_none());
        assert!(
            session.statuses[4]
                .as_deref()
                .unwrap()
                .contains("66 channels")
        );
    }

    #[test]
    fn sixty_four_mono_lanes_of_one_source_record_at_its_own_rate() {
        let mut session = CaptureSession::new();
        let routes = [ChannelRoute::Left, ChannelRoute::Right];
        let lanes: Vec<_> = (0..MAX_LANES)
            .map(|lane| ("abc-1", routes[lane % 2]))
            .collect();
        session.sources = sender_lanes(&lanes);
        session.fit_lanes();
        session.formats = vec![Some(Arc::new(Format::sender(44_100, 2))); MAX_LANES];
        session.history_budget_samples = 64 * 441;
        session.configure_capture();
        assert_eq!(session.shape, Some((44_100, vec![1; MAX_LANES])));
        assert!(session.statuses.iter().all(Option::is_none));
        assert_eq!(session.capture_lanes[63], Some(63));
        // One packet of the shared source lands in every lane: left in A, right in B, ...
        let mut routes = Vec::new();
        assert!(session.shared_source_routes(&mut routes));
        assert_eq!(routes.len(), MAX_LANES);
        let format = session.formats[0].clone().unwrap();
        let mut routed = Vec::new();
        format.route_tracks(&routes, &[0.25, -0.5, 0.75, -1.0], &mut routed);
        assert_eq!(&routed[..4], &[0.25, -0.5, 0.25, -0.5]);
        assert_eq!(routed.len(), 2 * MAX_LANES);
        assert_eq!(&routed[MAX_LANES..MAX_LANES + 2], &[0.75, -1.0]);
    }

    #[test]
    fn lanes_record_at_the_source_rate_only_while_every_lane_shares_one_source() {
        let mut session = CaptureSession::new();
        session.sources = sender_lanes(&[
            ("abc-1", ChannelRoute::Merged),
            ("abc-1", ChannelRoute::Left),
            ("abc-1", ChannelRoute::Side),
        ]);
        session.fit_lanes();
        session.formats = vec![Some(Arc::new(Format::sender(44_100, 2))); 3];
        session.history_budget_samples = 4_410;
        session.configure_capture();
        assert_eq!(session.shape, Some((44_100, vec![2, 1, 1])));
        // A third lane from another source: every lane is aligned at 48 kHz.
        session.sources = sender_lanes(&[
            ("abc-1", ChannelRoute::Merged),
            ("abc-1", ChannelRoute::Left),
            ("abc-2", ChannelRoute::Merged),
        ]);
        session.configure_capture();
        assert_eq!(session.shape, Some((COMMON_RATE, vec![2, 1, 2])));
        let mut routes = Vec::new();
        assert!(!session.shared_source_routes(&mut routes));
        assert!(routes.is_empty());
        // Once that lane cannot record, the two lanes left share one source again.
        session.formats[2] = None;
        session.configure_capture();
        assert_eq!(session.shape, Some((44_100, vec![2, 1])));
        assert_eq!(session.capture_lanes, [Some(0), Some(1), None]);
    }

    #[test]
    fn lanes_that_share_a_source_share_one_input() {
        let mut session = CaptureSession::new();
        session.sources = sender_lanes(&[
            ("abc-1", ChannelRoute::Merged),
            ("abc-2", ChannelRoute::Merged),
            ("abc-1", ChannelRoute::Left),
        ]);
        session.fit_lanes();
        session.paused = false;
        let sources: Vec<_> = session
            .sources
            .iter()
            .flatten()
            .map(|lane| lane.source.clone())
            .collect();
        for source in &sources[..2] {
            let (_, result) = mpsc::sync_channel(1);
            session.pending.push(PendingInput {
                source: source.clone(),
                result,
            });
        }
        // Lane C's source is already being opened for lane A, so nothing more is asked for.
        assert!(!session.source_missing());
        session.request_missing();
        assert_eq!(session.pending.len(), 2);
    }

    #[test]
    fn mismatched_addon_groups_do_not_start_capture() {
        let mut session = CaptureSession::new();
        session.sources = vec![
            Some(SourceSettings {
                source: addon_selection(),
                route: ChannelRoute::Merged,
            }),
            None,
        ];
        session.addon_snapshot = Some(Arc::new(addon_fixture(AddonState::Running)));
        session.formats[0] = Some(Arc::new(Format::sender(10, 12)));
        session.configure_capture();
        assert!(session.capture.is_none());
        assert!(
            session.statuses[0]
                .as_ref()
                .unwrap()
                .contains("but sends 12")
        );
    }

    #[test]
    fn lane_b_records_while_lane_a_is_unavailable_without_phantom_channels() {
        let mut session = CaptureSession::new();
        session.sources = vec![
            Some(SourceSettings {
                source: addon_selection(),
                route: ChannelRoute::Merged,
            }),
            Some(SourceSettings {
                source: CaptureSource::Sender {
                    id: "def-1".into(),
                    name: "B".into(),
                },
                route: ChannelRoute::Merged,
            }),
        ];
        session.addon_snapshot = Some(Arc::new(addon_fixture(AddonState::Stopped)));
        session.formats[1] = Some(Arc::new(Format::sender(10, 6)));
        session.history_budget_samples = 120;
        session.paused = false;
        session.configure_capture();
        assert_eq!(session.shape, Some((10, vec![6])));
        assert_eq!(session.capture_lanes, [None, Some(0)]);
        assert_eq!(
            SourceStatus::from_session(&session).channels,
            [None, Some(6)]
        );
        let capture = session.capture.as_mut().unwrap();
        assert_eq!(capture.capture().effective_retention_seconds(), 2.0);
        capture
            .push_native_interleaved_with_markers(0, &[0.5; 60], false, &[])
            .unwrap();
        let frozen = session.edit_snapshot().unwrap();
        assert_eq!(frozen.lanes, vec![1]);
        assert_eq!(frozen.snapshots.len(), 1);
        assert_eq!(frozen.snapshots[0].channels(), 6);
        let mut low = [0.0; 2];
        let mut high = [0.0; 2];
        Controller::render_waveforms_from(
            &session,
            &[(1, WaveformView::Merged)],
            None,
            &mut [(&mut low, &mut high)],
        );
        assert!(high.iter().any(|&peak| peak > 0.0));
    }

    #[test]
    fn a_sender_at_another_rate_goes_on_in_the_same_history() {
        let mut session = CaptureSession::new();
        session.sources = ["abc-1", "abc-2"]
            .map(|id| {
                Some(SourceSettings {
                    source: CaptureSource::Sender {
                        id: id.into(),
                        name: id.into(),
                    },
                    route: ChannelRoute::Merged,
                })
            })
            .into();
        session.formats = vec![
            Some(Arc::new(Format::sender(44_100, 6))),
            Some(Arc::new(Format::sender(48_000, 2))),
        ];
        session.history_budget_samples = 1024;
        session.paused = false;
        session.configure_capture();
        assert_eq!(session.shape, Some((48_000, vec![6, 2])));
        session
            .capture
            .as_mut()
            .unwrap()
            .push_native_interleaved_with_markers(0, &[0.5; 80], false, &[])
            .unwrap();
        let before = session.generation;
        let (reply, result) = mpsc::sync_channel(1);
        reply
            .send(Ok(Stream::Sender {
                receiver: None,
                format: Arc::new(Format::sender(96_000, 6)),
                id: "abc-1".into(),
                error: None,
            }))
            .unwrap();
        session.pending.push(PendingInput {
            source: session.sources[0].as_ref().unwrap().source.clone(),
            result,
        });
        session.poll_pending();
        assert_eq!(session.shape, Some((48_000, vec![6, 2])));
        assert_eq!(session.generation, before);
        assert_eq!(retained_samples(&session), [vec![0.5; 60], vec![0.5; 20]]);
    }

    #[test]
    fn frozen_snapshot_keeps_channel_groups_after_live_layout_changes() {
        let mut session = CaptureSession::new();
        session.sources = vec![
            Some(SourceSettings {
                source: addon_selection(),
                route: ChannelRoute::Merged,
            }),
            None,
        ];
        session.addon_snapshot = Some(Arc::new(addon_fixture(AddonState::Running)));
        session.formats[0] = Some(Arc::new(Format::sender(10, 6)));
        session.history_budget_samples = 120;
        session.paused = false;
        session.configure_capture();
        session
            .capture
            .as_mut()
            .unwrap()
            .push_native_interleaved_with_markers(0, &[0.5; 60], false, &[])
            .unwrap();
        let frozen = session.edit_snapshot().unwrap();
        session.groups[0][0].labels[0] = "Changed".into();
        assert_eq!(frozen.groups[0][0].labels[0], "L");
        assert_eq!(frozen.shown_groups[0].as_deref(), Some("bed"));
        assert_eq!(frozen.snapshots[0].channels(), 6);
    }

    #[test]
    fn senders_are_listed_right_after_the_fixed_sources() {
        let sender = |id: &str, name: &str| SenderInfo {
            id: id.into(),
            name: name.into(),
            sample_rate: 48_000,
            channels: 2,
        };
        let microphone = |name: &str| CaptureSource::Microphone {
            id: name.into(),
            name: name.into(),
        };
        let devices = vec![
            CaptureSource::System,
            CaptureSource::DefaultMicrophone,
            microphone("Input 1"),
            microphone("Input 2"),
        ];
        let listed = with_senders(
            devices.clone(),
            vec![sender("a-1", "Drums"), sender("b-2", "Bass")],
        );
        assert_eq!(listed.len(), 6);
        assert_eq!(listed[..2], devices[..2]);
        assert_eq!(
            listed[2],
            CaptureSource::Sender {
                id: "a-1".into(),
                name: "【Sender】Drums".into()
            }
        );
        assert_eq!(
            listed[3],
            CaptureSource::Sender {
                id: "b-2".into(),
                name: "【Sender】Bass".into()
            }
        );
        assert_eq!(listed[4..], devices[2..]);
        // Without senders the list is unchanged, and a short list still takes them.
        assert_eq!(with_senders(devices.clone(), Vec::new()), devices);
        assert_eq!(
            with_senders(Vec::new(), vec![sender("a-1", "Drums")]).len(),
            1
        );
    }

    fn wait_native_condition(
        controller: &mut Controller,
        timeout: Duration,
        mut ready: impl FnMut(&Controller) -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            controller.poll();
            if ready(controller) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn native_recorded_end(controller: &Controller) -> u64 {
        lock(&controller.state)
            .capture
            .as_ref()
            .map_or(0, |capture| capture.capture().frame_range().end)
    }

    #[test]
    #[ignore = "native Process Loopback smoke; requires an isolated silent backtracking-quiet fixture PID"]
    fn native_quiet_retention_process_loopback_smoke() {
        use std::path::PathBuf;
        use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_TIMEOUT};
        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, WaitForSingleObject,
        };
        use windows::core::PWSTR;

        struct FixtureHandle(HANDLE);
        impl Drop for FixtureHandle {
            fn drop(&mut self) {
                let _ = unsafe { CloseHandle(self.0) };
            }
        }

        let pid: u32 = std::env::var("BACKTRACKING_QUIET_TEST_PROCESS_ID")
            .expect("set BACKTRACKING_QUIET_TEST_PROCESS_ID to the isolated silent fixture")
            .parse()
            .expect("fixture PID must be an integer");
        assert!(pid != 0 && pid != std::process::id());
        assert!(
            CaptureSource::supports_app_capture(),
            "Process Loopback is unsupported"
        );
        let handle = FixtureHandle(
            unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    false,
                    pid,
                )
            }
            .expect("cannot query the exact fixture process"),
        );
        assert_eq!(unsafe { WaitForSingleObject(handle.0, 0) }, WAIT_TIMEOUT);
        let mut name = vec![0u16; 32_768];
        let mut length = name.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                handle.0,
                PROCESS_NAME_WIN32,
                PWSTR(name.as_mut_ptr()),
                &mut length,
            )
        }
        .expect("cannot resolve the exact fixture executable");
        let path = PathBuf::from(String::from_utf16(&name[..length as usize]).unwrap());
        let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        assert!(
            path.canonicalize()
                .unwrap()
                .starts_with(workspace.join("target").canonicalize().unwrap()),
            "the native test may only capture a fixture under the workspace target directory"
        );
        assert!(
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .to_ascii_lowercase()
                .starts_with("backtracking-quiet"),
            "unexpected fixture executable"
        );
        let path = path.to_string_lossy().into_owned();
        assert_eq!(
            crate::loopback::resolved_process_id_for_test(&path).unwrap(),
            pid,
            "Application source resolution selected a different process"
        );
        eprintln!("native quiet smoke: fixture identity verified");

        let source = CaptureSource::Application {
            path,
            name: "Quiet native fixture".into(),
        };
        let mut controller = Controller::new().unwrap();
        controller.set_sources([
            Some(SourceSettings {
                source: source.clone(),
                route: ChannelRoute::Merged,
            }),
            None,
        ]);
        controller.resume();
        eprintln!("native quiet smoke: dedicated Process Loopback activation requested");
        assert!(
            wait_native_condition(&mut controller, Duration::from_secs(8), |controller| {
                let state = lock(&controller.state);
                state.capture.is_some()
                    && state.inputs.len() == 1
                    && state.inputs[0].source.same_source(&source)
                    && matches!(state.inputs[0].stream, Stream::Wasapi(_))
            }),
            "could not activate the isolated fixture: {:?}",
            controller.error()
        );
        eprintln!("native quiet smoke: dedicated Process Loopback activated");
        assert!(
            controller.sources()[0]
                .as_ref()
                .unwrap()
                .source
                .same_source(&source)
        );
        let rate = lock(&controller.state).shape.as_ref().unwrap().0;

        thread::sleep(Duration::from_millis(900));
        assert_eq!(
            native_recorded_end(&controller),
            0,
            "default OFF retained idle audio"
        );
        eprintln!("native quiet smoke: default OFF stable");
        controller.set_retain_silence(true);
        assert!(wait_native_condition(
            &mut controller,
            Duration::from_secs(2),
            |controller| lock(&controller.state).retain_silence
        ));
        let on_start = native_recorded_end(&controller);
        let on_clock = Instant::now();
        assert!(
            wait_native_condition(&mut controller, Duration::from_secs(6), |controller| {
                native_recorded_end(controller) >= on_start + u64::from(rate) * 3 / 5
            }),
            "quiet ON did not advance the connected, silent Process Loopback stream"
        );
        let on_elapsed = on_clock.elapsed().as_secs_f64();
        let on_end = native_recorded_end(&controller);
        eprintln!("native quiet smoke: quiet ON advances");
        assert!(
            (on_end - on_start) as f64 <= (on_elapsed + 0.3) * f64::from(rate),
            "quiet ON retroactively retained the earlier OFF idle interval"
        );
        let pinned = controller.request_edit_snapshot().recv().unwrap().unwrap();
        let pinned_range = pinned.snapshots[0].frame_range();
        assert!(pinned_range.end >= on_end);
        assert!(
            pinned
                .snapshots
                .iter()
                .flat_map(|track| track.snapshot().samples)
                .all(|sample| sample == 0.0),
            "the isolated silent fixture unexpectedly produced nonzero audio"
        );

        controller.set_retain_silence(false);
        assert!(wait_native_condition(
            &mut controller,
            Duration::from_secs(2),
            |controller| !lock(&controller.state).retain_silence
        ));
        let off_end = native_recorded_end(&controller);
        thread::sleep(Duration::from_millis(700));
        assert_eq!(
            native_recorded_end(&controller),
            off_end,
            "quiet OFF kept advancing"
        );
        eprintln!("native quiet smoke: quiet OFF stable");

        controller.pause();
        controller.set_retain_silence(true);
        assert!(wait_native_condition(
            &mut controller,
            Duration::from_secs(2),
            |controller| lock(&controller.state).retain_silence
        ));
        let paused_end = native_recorded_end(&controller);
        thread::sleep(Duration::from_millis(650));
        assert_eq!(
            native_recorded_end(&controller),
            paused_end,
            "manual Pause recorded quiet audio"
        );
        assert!(controller.is_paused());
        eprintln!("native quiet smoke: manual Pause stable with quiet ON");
        controller.resume();
        let resume_clock = Instant::now();
        assert!(
            wait_native_condition(&mut controller, Duration::from_secs(6), |controller| {
                native_recorded_end(controller) >= paused_end + u64::from(rate) / 4
            }),
            "quiet recording did not continue after Resume"
        );
        let resumed_frames = native_recorded_end(&controller) - paused_end;
        let resume_elapsed = resume_clock.elapsed().as_secs_f64();
        assert!(
            resumed_frames as f64 <= (resume_elapsed + 0.3) * f64::from(rate),
            "Resume backfilled the manually paused interval"
        );
        assert_eq!(pinned.snapshots[0].frame_range(), pinned_range);
        assert_eq!(unsafe { WaitForSingleObject(handle.0, 0) }, WAIT_TIMEOUT);
        eprintln!("native quiet smoke: Resume advances without paused backfill");
        println!(
            "{}",
            serde_json::json!({
                "scope": "isolated silent Process Loopback; memory snapshots only",
                "sample_rate": rate, "quiet_on_frames": on_end - on_start,
                "quiet_on_seconds_observed": on_elapsed, "quiet_off_end": off_end,
                "paused_end": paused_end, "resumed_frames": resumed_frames,
                "resume_seconds_observed": resume_elapsed,
            })
        );
    }

    #[test]
    fn quiet_retention_command_returns_while_capture_work_is_busy() {
        let controller = Controller::new().unwrap();
        assert!(!controller.retain_silence());
        let state = Arc::clone(&controller.state);
        let busy = lock(&state);
        let (posted, result) = mpsc::sync_channel(1);
        let ui = thread::spawn(move || {
            let mut controller = controller;
            controller.set_retain_silence(true);
            assert!(controller.retain_silence());
            posted.send(controller).unwrap();
        });
        let response = result.recv_timeout(Duration::from_millis(100));
        let returned_while_busy = response.is_ok();
        drop(busy);
        ui.join().unwrap();
        assert!(
            returned_while_busy,
            "quiet retention waited for the capture mutex"
        );
        let controller = response.unwrap();
        assert!(controller.request_snapshots(None).recv().unwrap().is_none());
        assert!(lock(&state).retain_silence);
    }

    #[test]
    fn quiet_retention_switch_preserves_a_b_audio_and_an_existing_edit() {
        let mut controller = Controller::new().unwrap();
        {
            let mut session = lock(&controller.state);
            session.sources[1] = Some(SourceSettings::default());
            session.shape = Some((10, vec![1, 1]));
            session.generation = 7;
            session.paused = false;
            session.next_retry = Instant::now() + Duration::from_secs(3600);
            let mut capture =
                SynchronizedCapture::new(10, 1, Some(1), DurationChoice::Seconds20).unwrap();
            capture
                .push_native_interleaved_with_markers(0, &[0.25, -0.5].repeat(6), false, &[1])
                .unwrap();
            session.capture = Some(capture);
        }
        let edit = controller.request_edit_snapshot().recv().unwrap().unwrap();
        assert_eq!(edit.snapshots[0].frame_range(), 0..6);
        controller.set_retain_silence(true);
        controller.request_snapshots(None).recv().unwrap();
        {
            let mut session = lock(&controller.state);
            assert!(session.retain_silence);
            assert!(!session.paused);
            assert_eq!(session.generation, 7);
            let capture = session.capture.as_mut().unwrap();
            assert!(capture.retain_silence());
            assert_eq!(capture.capture().state(), CaptureState::Recording);
            capture
                .push_native_interleaved_with_markers(600_000_000, &[0.0; 20], false, &[2, 7])
                .unwrap();
        }
        let live = controller.snapshots(None).unwrap();
        assert!(
            live.iter()
                .all(|snapshot| snapshot.frame_range() == (0..16))
        );
        assert_eq!(&live[0].snapshot().samples[..6], &[0.25; 6]);
        assert_eq!(&live[1].snapshot().samples[..6], &[-0.5; 6]);
        assert_eq!(&live[0].snapshot().samples[6..], &[0.0; 10]);
        assert_eq!(&live[1].snapshot().samples[6..], &[0.0; 10]);
        assert_eq!(edit.generation, 7);
        assert_eq!(edit.bar_markers, [1]);
        assert_eq!(edit.snapshots[0].snapshot().samples, [0.25; 6]);
        assert_eq!(edit.snapshots[1].snapshot().samples, [-0.5; 6]);

        controller.set_retain_silence(false);
        controller.request_snapshots(None).recv().unwrap();
        {
            let mut session = lock(&controller.state);
            assert!(!session.retain_silence);
            assert_eq!(session.generation, 7);
            session
                .capture
                .as_mut()
                .unwrap()
                .push_native_interleaved_with_markers(1_600_000_000, &[0.0; 200], false, &[])
                .unwrap();
        }
        let after = controller.snapshots(None).unwrap();
        assert!(after[0].frame_range().end < 116);
        assert!(after[0].frame_range().end >= 16);
        assert_eq!(after[0].frame_range(), after[1].frame_range());
        assert_eq!(
            &after[0].snapshot().samples[..16],
            &live[0].snapshot().samples
        );
        assert_eq!(
            &after[1].snapshot().samples[..16],
            &live[1].snapshot().samples
        );
    }

    #[test]
    fn quiet_retention_retries_a_failed_requested_policy_without_another_ui_change() {
        let mut session = CaptureSession::new();
        session.paused = false;
        session.next_retry = Instant::now() + Duration::from_secs(3600);
        session.requested_retain_silence = true;
        session.mode_error = Some("temporary source-control timeout".into());
        session.next_mode_retry = Instant::now();
        let mut capture = SynchronizedCapture::new(10, 1, None, DurationChoice::Seconds20).unwrap();
        capture
            .push_native_interleaved(0, &[0.25; 4], false)
            .unwrap();
        session.capture = Some(capture);

        session.poll();

        assert!(session.retain_silence);
        assert!(session.requested_retain_silence);
        assert!(session.mode_error.is_none());
        assert!(!session.paused);
        let capture = session.capture.as_ref().unwrap();
        assert!(capture.retain_silence());
        assert_eq!(capture.capture().frame_range(), 0..4);
        assert_eq!(
            capture
                .capture()
                .track_snapshot_range(0, 0..4)
                .unwrap()
                .samples,
            [0.25; 4]
        );
    }

    #[test]
    fn quiet_retention_is_applied_when_the_source_format_is_created_or_changes() {
        let mut session = CaptureSession::new();
        session.set_retain_silence(true);
        session.formats[0] = Some(Arc::new(Format::sender(10, 2)));
        session.configure_capture();
        assert!(session.capture.as_ref().unwrap().retain_silence());
        assert_eq!(session.shape, Some((10, vec![2])));
        session.formats[0] = Some(Arc::new(Format::sender(20, 1)));
        session.configure_capture();
        assert!(session.capture.as_ref().unwrap().retain_silence());
        assert_eq!(session.shape, Some((20, vec![1])));
    }

    #[test]
    fn paint_metadata_never_waits_for_busy_capture_work() {
        let mut controller = Controller::new().unwrap();
        {
            let mut session = lock(&controller.state);
            session.generation = 7;
            session.revision = 9;
            let mut capture =
                SynchronizedCapture::new(10, 2, None, DurationChoice::Seconds20).unwrap();
            capture
                .capture_mut()
                .push_interleaved(&[0.5, -0.25])
                .unwrap();
            session.capture = Some(capture);
        }
        controller.poll();
        let state = Arc::clone(&controller.state);
        let busy = lock(&state);
        let (started, start) = mpsc::sync_channel(1);
        let (finished, finish) = mpsc::sync_channel(1);
        let paint = thread::spawn(move || {
            started.send(()).unwrap();
            controller.poll();
            assert!(controller.is_paused());
            assert!(!controller.is_recording());
            assert_eq!(controller.generation(), 7);
            assert_eq!(controller.revision(), 9);
            assert_eq!(controller.track_channels(0), Some(2));
            assert!(
                controller
                    .track_meter_readings(0)
                    .unwrap()
                    .peak_dbfs
                    .is_finite()
            );
            let mut minimum = [-123.0; 4];
            let mut maximum = [456.0; 4];
            assert!(
                controller
                    .try_render_waveforms(
                        &[(0, WaveformView::Merged)],
                        None,
                        &mut [(&mut minimum, &mut maximum)],
                    )
                    .is_none()
            );
            assert_eq!(minimum, [-123.0; 4]);
            assert_eq!(maximum, [456.0; 4]);
            finished.send(()).unwrap();
        });
        start.recv().unwrap();
        let returned_while_busy = finish.recv_timeout(Duration::from_millis(100)).is_ok();
        drop(busy);
        paint.join().unwrap();
        assert!(
            returned_while_busy,
            "paint metadata waited for the capture mutex"
        );
    }

    /// An audio driver that never returns keeps the worker, and with it the session's lock.
    #[test]
    fn a_stuck_audio_driver_does_not_freeze_the_window_or_keep_the_app_open() {
        let mut controller = Controller::new().unwrap();
        let state = Arc::clone(&controller.state);
        let stuck = lock(&state);
        let (posted, result) = mpsc::sync_channel(1);
        thread::spawn(move || {
            controller.pause();
            posted.send(controller.error().map(str::to_owned)).unwrap();
            drop(controller);
            posted.send(None).unwrap();
        });
        let limit = WORKER_TIMEOUT + Duration::from_secs(5);
        let shown = result.recv_timeout(limit).expect("the window froze");
        assert!(shown.is_some());
        result.recv_timeout(limit).expect("the app did not close");
        drop(stuck);
    }

    #[test]
    fn snapshot_request_returns_while_busy_and_copies_the_requested_original_frames() {
        let controller = Controller::new().unwrap();
        let state = Arc::clone(&controller.state);
        {
            let mut session = lock(&state);
            let mut capture =
                SynchronizedCapture::new(10, 1, None, DurationChoice::Seconds20).unwrap();
            capture
                .capture_mut()
                .push_interleaved(&[0.1, 0.2, 0.3, 0.4])
                .unwrap();
            session.capture = Some(capture);
        }
        let busy = lock(&state);
        let (posted, request) = mpsc::sync_channel(1);
        let painter = thread::spawn(move || {
            posted
                .send(controller.request_snapshots(Some(1..3)))
                .unwrap();
        });
        let result = request.recv_timeout(Duration::from_millis(100));
        let returned_while_busy = result.is_ok();
        drop(busy);
        painter.join().unwrap();
        assert!(
            returned_while_busy,
            "snapshot request waited for capture work"
        );
        let snapshots = result.unwrap().recv().unwrap().unwrap();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].frame_range(), 1..3);
        assert_eq!(snapshots[0].snapshot().samples, [0.2, 0.3]);
    }

    #[test]
    fn edit_snapshot_has_full_atomic_bar_history_and_survives_live_retention_trim() {
        let mut controller = Controller::new().unwrap();
        {
            let mut session = lock(&controller.state);
            session.sources[1] = Some(SourceSettings::default());
            session.shape = Some((10, vec![1, 1]));
            session.generation = 7;
            let mut capture =
                SynchronizedCapture::new(10, 1, Some(1), DurationChoice::Minutes10).unwrap();
            let input: Vec<_> = (0..200).flat_map(|_| [0.25, -0.5]).collect();
            capture
                .push_native_interleaved_with_markers(0, &input, false, &[10, 30, 170, 190])
                .unwrap();
            session.capture = Some(capture);
        }
        let mut minimum = [0.0; 2];
        let mut maximum = [0.0; 2];
        let (_, _, _, visible_bars) = controller.render_waveforms(
            &[(0, WaveformView::Merged)],
            Some(20..40),
            &mut [(&mut minimum, &mut maximum)],
        );
        assert_eq!(visible_bars, [30]);
        let edit = controller.request_edit_snapshot().recv().unwrap().unwrap();
        assert_eq!(edit.generation, 7);
        assert_eq!(edit.bar_markers, [10, 30, 170, 190]);
        assert_eq!(edit.snapshots.len(), 2);
        assert!(
            edit.snapshots
                .iter()
                .all(|snapshot| snapshot.frame_range() == (0..200))
        );

        controller.set_retention(DurationChoice::Seconds10);
        let live = controller.snapshots(None).unwrap();
        assert_eq!(live[0].frame_range(), 100..200);
        assert_eq!(edit.bar_markers, [10, 30, 170, 190]);
        assert_eq!(edit.snapshots[0].frame_range(), 0..200);
        assert_eq!(edit.snapshots[0].snapshot().samples, vec![0.25; 200]);
        assert_eq!(edit.snapshots[1].snapshot().samples, vec![-0.5; 200]);
    }

    #[test]
    fn edit_snapshots_share_the_capture_pages_and_copy_only_the_one_being_written() {
        let controller = Controller::new().unwrap();
        {
            let mut session = lock(&controller.state);
            session.sources[1] = Some(SourceSettings::default());
            session.shape = Some((10, vec![1, 1]));
            let mut capture =
                SynchronizedCapture::new(10, 1, Some(1), DurationChoice::Seconds20).unwrap();
            let input: Vec<_> = (1..=95)
                .flat_map(|frame| [frame as f32, -(frame as f32)])
                .collect();
            capture
                .push_native_interleaved_with_markers(0, &input, false, &[])
                .unwrap();
            session.capture = Some(capture);
        }
        let first = controller.request_edit_snapshot().recv().unwrap().unwrap();
        let second = controller.request_edit_snapshot().recv().unwrap().unwrap();
        // 95 frames at 10 Hz are nine complete one-second pages and one still open.
        let view = first.snapshots[0].capture();
        assert_eq!(first.snapshots[0].frame_range(), 0..95);
        assert_eq!(view.page_count(), 10);
        // Both lanes read one view, and a second freeze reuses every complete page.
        assert_eq!(view.shared_pages(first.snapshots[1].capture()), 10);
        assert_eq!(view.shared_pages(second.snapshots[0].capture()), 9);
        {
            let session = lock(&controller.state);
            let live = session.capture.as_ref().unwrap().capture().freeze();
            assert_eq!(
                view.shared_pages(&live),
                9,
                "the edit copied the capture's pages"
            );
        }
        // A selection pins only the pages it touches, at its absolute frames.
        let selected = controller.snapshots(Some(28..41)).unwrap();
        assert_eq!(selected[0].frame_range(), 28..41);
        assert_eq!(selected[0].capture().page_count(), 3);
        assert_eq!(selected[0].capture().shared_pages(view), 3);
        assert_eq!(selected[1].snapshot().samples[0], -29.0);
        let expected: Vec<f32> = (1..=95).map(|frame| frame as f32).collect();
        assert_eq!(first.snapshots[0].snapshot().samples, expected);
        assert_eq!(second.snapshots[1].snapshot().samples[94], -95.0);
    }

    #[test]
    fn background_retention_and_snapshots_keep_a_and_b_on_the_same_frames() {
        let mut controller = Controller::new().unwrap();
        {
            let mut session = lock(&controller.state);
            session.sources[1] = Some(SourceSettings::default());
            session.shape = Some((10, vec![1, 1]));
            let mut capture =
                SynchronizedCapture::new(10, 1, Some(1), DurationChoice::Minutes5).unwrap();
            let input: Vec<_> = (1..=500)
                .flat_map(|frame| [frame as f32, -(frame as f32)])
                .collect();
            capture
                .push_native_interleaved_with_markers(0, &input, false, &[100, 300, 420])
                .unwrap();
            capture.capture_mut().pause();
            session.capture = Some(capture);
        }
        controller.set_retention(DurationChoice::Seconds30);
        let snapshots = controller.snapshots(None).unwrap();
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].frame_range(), 200..500);
        assert_eq!(snapshots[1].frame_range(), 200..500);
        assert_eq!(snapshots[0].snapshot().samples[0], 201.0);
        assert_eq!(snapshots[1].snapshot().samples[0], -201.0);
        let selected = controller.snapshots(Some(298..302)).unwrap();
        assert_eq!(selected[0].frame_range(), 298..302);
        assert_eq!(selected[0].snapshot().samples, [299.0, 300.0, 301.0, 302.0]);
        assert_eq!(
            selected[1].snapshot().samples,
            [-299.0, -300.0, -301.0, -302.0]
        );

        let mut low = [0.0; 2];
        let mut high = [0.0; 2];
        let (history, visible, rate, markers) = controller.render_waveforms(
            &[(1, WaveformView::Merged)],
            Some(300..400),
            &mut [(&mut low, &mut high)],
        );
        assert_eq!(history, 200..500);
        assert_eq!(visible, 300..400);
        assert_eq!(rate, 10);
        assert_eq!(markers, [300]);
        assert_eq!(low, [-350.0, -400.0]);
        assert_eq!(high, [-301.0, -351.0]);
    }

    fn waiting(change: impl FnOnce(&mut WorkerWait)) -> Option<Duration> {
        let mut state = WorkerWait {
            paused: false,
            sender_connected: false,
            since_sender_packet: None,
            mode_retry_in: None,
            source_retry_in: None,
            undo_clear_left: None,
        };
        change(&mut state);
        worker_wait(&state)
    }

    #[test]
    fn a_paused_or_fully_connected_worker_blocks_until_it_is_woken() {
        assert_eq!(waiting(|_| {}), None);
        assert_eq!(
            waiting(|state| {
                state.paused = true;
                state.sender_connected = true;
                state.mode_retry_in = Some(Duration::ZERO);
                state.source_retry_in = Some(Duration::ZERO);
            }),
            None,
        );
    }

    #[test]
    fn the_worker_lets_go_of_cleared_audio_in_time_even_while_paused() {
        let left = Duration::from_secs(4);
        for paused in [false, true] {
            assert_eq!(
                waiting(|state| {
                    state.paused = paused;
                    state.undo_clear_left = Some(left);
                }),
                Some(left)
            );
        }
    }

    #[test]
    fn the_worker_wakes_for_the_earliest_retry_it_owes() {
        let source = Duration::from_millis(1_500);
        let mode = Duration::from_millis(300);
        assert_eq!(
            waiting(|state| state.source_retry_in = Some(source)),
            Some(source)
        );
        assert_eq!(
            waiting(|state| {
                state.source_retry_in = Some(source);
                state.mode_retry_in = Some(mode);
            }),
            Some(mode),
        );
        assert_eq!(
            waiting(|state| state.mode_retry_in = Some(Duration::ZERO)),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn a_sender_source_is_read_quickly_only_while_its_packets_keep_arriving() {
        let sender = |since: Option<u64>| {
            waiting(|state| {
                state.sender_connected = true;
                state.since_sender_packet = since.map(Duration::from_millis);
                state.source_retry_in = Some(Duration::from_secs(2));
            })
        };
        assert_eq!(sender(None), Some(SENDER_IDLE_POLL));
        assert_eq!(sender(Some(0)), Some(SENDER_ACTIVE_POLL));
        assert_eq!(sender(Some(249)), Some(SENDER_ACTIVE_POLL));
        assert_eq!(sender(Some(250)), Some(SENDER_IDLE_POLL));
        // A lost connection stops the socket timer; reconnecting is the source retry.
        assert_eq!(
            waiting(|state| {
                state.since_sender_packet = Some(Duration::ZERO);
                state.source_retry_in = Some(Duration::from_secs(2));
            }),
            Some(Duration::from_secs(2)),
        );
    }

    #[test]
    fn a_missing_source_is_one_that_is_neither_open_nor_being_opened() {
        let mut session = CaptureSession::new();
        session.paused = false;
        session.next_retry = Instant::now() + Duration::from_secs(1);
        assert!(session.source_missing());
        let wait = session.next_wait(Instant::now()).unwrap();
        assert!(wait <= Duration::from_secs(1) && wait > Duration::from_millis(500));
        let (_sender, result) = mpsc::sync_channel(1);
        session.pending.push(PendingInput {
            source: CaptureSource::System,
            result,
        });
        assert!(!session.source_missing());
        // The open thread wakes the worker itself when it finishes.
        assert_eq!(session.next_wait(Instant::now()), None);
    }

    #[test]
    fn repaint_requests_go_out_at_once_then_once_per_interval_and_keep_the_last_change() {
        let start = Instant::now();
        let at = |milliseconds| start + Duration::from_millis(milliseconds);
        let mut throttle = RepaintThrottle::default();
        assert_eq!(throttle.update(false, at(0)), Notify::Idle);
        assert_eq!(throttle.update(true, at(0)), Notify::Now);
        // One second of a stream that delivers a packet every 10 ms.
        let mut requests = 0;
        for tick in 1..=100 {
            match throttle.update(true, at(tick * 10)) {
                Notify::Now => requests += 1,
                Notify::Later(delay) => assert!(!delay.is_zero() && delay < UI_NOTIFY_INTERVAL),
                Notify::Idle => panic!("a change was dropped"),
            }
        }
        assert_eq!(
            requests, 12,
            "no more repaints than the old 80 ms refresh timer"
        );
        // The stream stops. Its last change is still delivered, once.
        assert_eq!(
            throttle.update(false, at(1_000)),
            Notify::Later(Duration::from_millis(40))
        );
        assert_eq!(throttle.update(false, at(1_040)), Notify::Now);
        assert_eq!(throttle.update(false, at(1_041)), Notify::Idle);
        assert_eq!(throttle.update(true, at(9_000)), Notify::Now);
    }

    #[test]
    fn the_display_stamp_separates_status_changes_from_waveform_and_meter_data() {
        let mut session = CaptureSession::new();
        let idle = DisplayStamp::of(&session);
        assert!(!DisplayStamp::of(&session).differs(&idle, true));

        session.revision += 1;
        let data = DisplayStamp::of(&session);
        assert!(data.differs(&idle, true));
        assert!(!data.differs(&idle, false), "nothing displays the waveform");

        let mut meters = data.clone();
        meters.meters[0] = Some([-120, -200, -230]);
        assert!(meters.differs(&data, true));
        assert!(!meters.differs(&data, false));

        session.statuses[1] = Some("device lost".into());
        let status = DisplayStamp::of(&session);
        assert!(status.differs(&data, false));
        session.statuses[1] = None;
        assert!(!DisplayStamp::of(&session).differs(&data, false));
        session.error = Some("no source".into());
        assert!(DisplayStamp::of(&session).differs(&data, false));
        session.error = None;
        session.generation += 1;
        assert!(DisplayStamp::of(&session).differs(&data, false));
    }

    #[test]
    fn a_wake_reaches_the_blocked_worker_which_asks_for_a_repaint_only_on_a_change() {
        let controller = Controller::new().unwrap();
        let (requested, repaints) = mpsc::channel();
        controller.set_repaint(Arc::new(move || {
            let _ = requested.send(());
        }));
        let wake = Arc::clone(&lock(&controller.state).wake);
        let long = Duration::from_secs(5);
        let brief = Duration::from_millis(300);

        // The session is paused, so the worker is blocked without a timeout.
        lock(&controller.state).statuses[0] = Some("first".into());
        wake();
        assert!(repaints.recv_timeout(long).is_ok());
        wake();
        assert!(repaints.recv_timeout(brief).is_err(), "nothing changed");

        // Two changes in quick succession: the second one is held back, not lost.
        lock(&controller.state).statuses[0] = Some("second".into());
        wake();
        assert!(repaints.recv_timeout(long).is_ok());
        lock(&controller.state).statuses[0] = Some("third".into());
        wake();
        assert!(repaints.recv_timeout(long).is_ok());
        assert!(repaints.recv_timeout(brief).is_err());

        // While nothing displays the waveform, new audio alone asks for nothing.
        controller.set_watching(false);
        lock(&controller.state).revision += 1;
        wake();
        assert!(repaints.recv_timeout(brief).is_err());
        controller.set_watching(true);
        wake();
        assert!(repaints.recv_timeout(long).is_ok());
    }
}
