mod continuing;

use std::ffi::{c_char, CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant};

use crate::{
    cleanup, discover_senders, discover_snapshot_targets, request_sender_snapshot, ChannelRoute,
    DurationChoice, FrozenCapture, Lane, MeterReadings, PreviewGate, SenderInfo, SenderReceiver,
    SynchronizedCapture, TakeLabel, TimedAudioQueue, WaveformView, DEFAULT_MAX_BUFFER_SAMPLES,
    MAX_LANES,
};

struct TrackSender {
    id: String,
    receiver: Option<SenderReceiver>,
    route: ChannelRoute,
    weights: Vec<[f32; 2]>,
    retry_at: Instant,
}

impl TrackSender {
    fn connect(&mut self, channels: usize) {
        if self.receiver.is_some() || Instant::now() < self.retry_at {
            return;
        }
        self.retry_at = Instant::now() + Duration::from_secs(2);
        if let Ok(receiver) = SenderReceiver::connect(&self.id) {
            self.bind(receiver, channels);
        }
    }

    fn bind(&mut self, receiver: SenderReceiver, channels: usize) -> bool {
        let width = receiver.info.channels;
        if self.route.output_channels(width, None) != Some(channels) {
            return false;
        }
        self.weights = if self.route == ChannelRoute::Merged && width > 2 {
            let labels = receiver.labels().map_or_else(|| vec![""; width], |labels| {
                labels.iter().map(String::as_str).collect()
            });
            crate::spatial::stereo_weights(&labels)
        } else {
            Vec::new()
        };
        self.receiver = Some(receiver);
        true
    }

}

struct TrackReader {
    rate: u32,
    history: DurationChoice,
    senders: Vec<Option<TrackSender>>,
    sender_audio: Vec<f32>,
    sender_bars: Vec<usize>,
    synchronized: SynchronizedCapture,
    scratch: Vec<f32>,
}

struct BtTracks {
    /// Only written to exchange the queue of a lane whose source has other channels from now on.
    queues: Vec<RwLock<Arc<TimedAudioQueue>>>,
    reader: Mutex<TrackReader>,
    enabled: AtomicBool,
    /// Lanes that record System playback, where audio captured while a Backtracking preview may
    /// have been heard is silenced, so the preview never enters the history.
    preview_silence: Vec<AtomicBool>,
    gate: &'static PreviewGate,
}

impl BtTracks {
    fn queue(&self, lane: u32) -> Option<RwLockReadGuard<'_, Arc<TimedAudioQueue>>> {
        self.queues.get(lane as usize)?.read().ok()
    }

    fn drain(&self, reader: &mut TrackReader, ingest: bool, flush: bool) {
        // Alternate lanes so bursts cannot advance one clock ahead of queued input from the other.
        let TrackReader { synchronized, senders, sender_audio, sender_bars, scratch, .. } = reader;
        for _ in 0..512 {
            let mut progressed = false;
            for (lane, queue) in self.queues.iter().enumerate() {
                let Ok(queue) = queue.read() else { continue };
                if let Some(sender) = &mut senders[lane] {
                    sender.connect(queue.channels());
                    let Some(receiver) = &mut sender.receiver else { continue };
                    match receiver.packet(sender_audio, sender_bars) {
                        Ok(Some(packet)) => {
                            progressed = true;
                            if ingest {
                                let routed = if sender.weights.is_empty() {
                                    sender.route.route_interleaved(sender_audio, receiver.info.channels, None, scratch).is_ok()
                                } else {
                                    scratch.resize(packet.frames * 2, 0.0);
                                    crate::spatial::fold_down(sender_audio, &sender.weights, scratch).is_ok()
                                };
                                if routed {
                                    let _ = synchronized.push_with_markers(
                                        lane, packet.timestamp_ns, packet.sample_rate, scratch, false, sender_bars,
                                    );
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(_) => {
                            sender.receiver = None;
                            sender.retry_at = Instant::now() + Duration::from_secs(2);
                        }
                    }
                } else if let Some(packet) = queue.pop(scratch) {
                    progressed = true;
                    if ingest {
                        if self.preview_silence[lane].load(Ordering::Relaxed) {
                            self.gate.silence(
                                packet.timestamp_ns, scratch, queue.channels(), packet.sample_rate,
                            );
                        }
                        let _ = synchronized.push_with_discontinuity(
                            lane, packet.timestamp_ns, packet.sample_rate, scratch, packet.discontinuity,
                        );
                    }
                }
            }
            if !progressed { break; }
        }
        if ingest {
            reader.synchronized.drain(flush);
        }
    }
}

/// A queue with room for a delayed UI poll at high source rates.
fn lane_queue(rate: u32, channels: usize) -> Arc<TimedAudioQueue> {
    TimedAudioQueue::new(96_000.max(rate as usize / 4), 512, channels)
}

fn sample_rate(rate: f64) -> Option<u32> {
    (1.0..=384_000.0)
        .contains(&rate)
        .then(|| rate.round() as u32)
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_new_lanes(
    rate: f64, widths: *const u32, count: usize, history_secs: u32, physical_memory: u64,
) -> *mut BtTracks {
    if widths.is_null() || !(1..=MAX_LANES).contains(&count) {
        return ptr::null_mut();
    }
    let budget = (physical_memory / 8 / size_of::<f32>() as u64)
        .clamp(DEFAULT_MAX_BUFFER_SAMPLES as u64, 512 * 1024 * 1024) as usize;
    new_tracks(rate, slice::from_raw_parts(widths, count), history_secs, budget)
}

fn new_tracks(rate: f64, widths: &[u32], history_secs: u32, budget: usize) -> *mut BtTracks {
    let (Some(rate), Some(history)) = (
        sample_rate(rate),
        DurationChoice::from_seconds(history_secs),
    ) else {
        return ptr::null_mut();
    };
    let widths: Vec<_> = widths.iter().map(|&width| width as usize).collect();
    let Ok(synchronized) = SynchronizedCapture::new_lanes_with_budget(rate, &widths, history, budget)
    else {
        return ptr::null_mut();
    };
    Box::into_raw(Box::new(BtTracks {
        queues: widths
            .iter()
            .map(|&width| RwLock::new(lane_queue(rate, width)))
            .collect(),
        reader: Mutex::new(TrackReader {
            rate,
            history,
            synchronized,
            senders: widths.iter().map(|_| None).collect(),
            sender_audio: Vec::new(),
            sender_bars: Vec::new(),
            scratch: Vec::new(),
        }),
        enabled: AtomicBool::new(true),
        preview_silence: widths.iter().map(|_| AtomicBool::new(false)).collect(),
        gate: PreviewGate::shared(),
    }))
}

/// Marks `lane` as recording System playback (nonzero `enabled`), so that what it captures
/// while a Backtracking preview may be heard is kept as silence.
#[no_mangle]
unsafe extern "C" fn bt_tracks_set_preview_silence(core: *const BtTracks, lane: u32, enabled: u32) {
    if let Some(flag) = core.as_ref().and_then(|core| core.preview_silence.get(lane as usize)) {
        flag.store(enabled != 0, Ordering::Relaxed);
    }
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_free(core: *mut BtTracks) {
    if !core.is_null() {
        drop(Box::from_raw(core));
    }
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_push_interleaved(
    core: *const BtTracks,
    lane: u32,
    data: *const f32,
    frames: u32,
    timestamp_ns: u64,
    source_rate: f64,
) -> u32 {
    let queue = core.as_ref().and_then(|core| core.queue(lane));
    let channels = queue.map_or(0, |queue| queue.channels() as u32);
    bt_tracks_push_packet(
        core,
        lane,
        channels,
        data,
        frames,
        timestamp_ns,
        source_rate,
    )
}

/// Takes no packet from a producer that was made for another number of channels, which can still
/// have one on its way when `bt_tracks_continue` changes the channels of its lane.
#[no_mangle]
unsafe extern "C" fn bt_tracks_push_packet(
    core: *const BtTracks,
    lane: u32,
    channels: u32,
    data: *const f32,
    frames: u32,
    timestamp_ns: u64,
    source_rate: f64,
) -> u32 {
    let Some(core) = core.as_ref() else { return 0 };
    let (Some(queue), Some(rate)) = (core.queue(lane), sample_rate(source_rate)) else {
        return 0;
    };
    if data.is_null()
        || queue.channels() != channels as usize
        || !core.enabled.load(Ordering::Acquire)
    {
        return 0;
    }
    let Some(samples) = (frames as usize).checked_mul(queue.channels()) else {
        return 0;
    };
    queue.push_interleaved(timestamp_ns, rate, slice::from_raw_parts(data, samples)) as u32
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_push_planar_stereo(
    core: *const BtTracks,
    lane: u32,
    left: *const f32,
    right: *const f32,
    frames: u32,
    timestamp_ns: u64,
    source_rate: f64,
) -> u32 {
    let Some(core) = core.as_ref() else { return 0 };
    let (Some(queue), Some(rate)) = (core.queue(lane), sample_rate(source_rate)) else {
        return 0;
    };
    if left.is_null() || right.is_null() || !core.enabled.load(Ordering::Acquire) {
        return 0;
    }
    let left = slice::from_raw_parts(left, frames as usize);
    let right = slice::from_raw_parts(right, frames as usize);
    queue.push_planar(timestamp_ns, rate, left, Some(right)) as u32
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_poll(core: *const BtTracks) {
    if let Some(core) = core.as_ref() {
        if let Ok(mut reader) = core.reader.lock() {
            core.drain(&mut reader, core.enabled.load(Ordering::Acquire), false);
        }
    }
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_pause(core: *const BtTracks) {
    if let Some(core) = core.as_ref() {
        if let Ok(mut reader) = core.reader.lock() {
            if core.enabled.swap(false, Ordering::AcqRel) {
                core.drain(&mut reader, true, true);
                reader.synchronized.capture_mut().pause();
            }
        }
    }
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_resume(core: *const BtTracks) {
    if let Some(core) = core.as_ref() {
        if let Ok(mut reader) = core.reader.lock() {
            if !core.enabled.load(Ordering::Acquire) {
                core.drain(&mut reader, false, false);
                reader.synchronized.reset_input();
                reader.synchronized.capture_mut().resume();
                core.enabled.store(true, Ordering::Release);
            }
        }
    }
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_clear(core: *const BtTracks) {
    if let Some(core) = core.as_ref() {
        if let Ok(mut reader) = core.reader.lock() {
            core.drain(&mut reader, false, false);
            reader.synchronized.reset_input();
            reader.synchronized.capture_mut().clear();
        }
    }
}

/// As `bt_tracks_clear`, but for a while `bt_tracks_undo_clear` brings the audio back. Where a
/// lane has channels left that only the cleared audio needed, they go with it, and it is final.
#[no_mangle]
unsafe extern "C" fn bt_tracks_clear_with_undo(core: *const BtTracks) {
    if let Some(core) = core.as_ref() {
        if let Ok(mut reader) = core.reader.lock() {
            core.drain(&mut reader, false, false);
            reader.synchronized.reset_input();
            reader.synchronized.capture_mut().clear_with_undo();
            if reader.synchronized.has_outlived_channels() {
                reader.synchronized.capture_mut().clear();
            }
        }
    }
}

/// Whether the last clear can still be undone. Lets go of its audio once it cannot, which new
/// audio does as well, but a paused capture gets none.
#[no_mangle]
unsafe extern "C" fn bt_tracks_can_undo_clear(core: *const BtTracks) -> i32 {
    let reader = core.as_ref().and_then(|core| core.reader.lock().ok());
    i32::from(reader.is_some_and(|mut reader| {
        let (capture, now) = (reader.synchronized.capture_mut(), Instant::now());
        capture.expire_cleared(now);
        capture.undo_clear_left(now).is_some()
    }))
}

/// Brings back the audio of the last clear, before all that was recorded since. 0 when it was
/// too late.
#[no_mangle]
unsafe extern "C" fn bt_tracks_undo_clear(core: *const BtTracks) -> i32 {
    let reader = core.as_ref().and_then(|core| core.reader.lock().ok());
    i32::from(reader.is_some_and(|mut reader| reader.synchronized.capture_mut().undo_clear()))
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_state(core: *const BtTracks) -> u32 {
    use crate::CaptureState;
    let Some(core) = core.as_ref() else { return 2 };
    let Ok(reader) = core.reader.lock() else {
        return 2;
    };
    match reader.synchronized.capture().state() {
        CaptureState::Waiting => 0,
        CaptureState::Recording => 1,
        CaptureState::Paused => 2,
    }
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_revision(core: *const BtTracks) -> u64 {
    core.as_ref()
        .and_then(|core| core.reader.lock().ok())
        .map_or(0, |reader| reader.synchronized.capture().revision())
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_set_history(core: *const BtTracks, seconds: u32) -> i32 {
    let (Some(core), Some(history)) = (core.as_ref(), DurationChoice::from_seconds(seconds)) else {
        return 0;
    };
    let Ok(mut reader) = core.reader.lock() else {
        return 0;
    };
    reader.history = history;
    reader.synchronized.capture_mut().set_retention(history);
    1
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_retention_frames(core: *const BtTracks) -> u64 {
    core.as_ref()
        .and_then(|core| core.reader.lock().ok())
        .map_or(0, |reader| reader.synchronized.capture().effective_retention_frames() as u64)
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_set_retain_silence(core: *const BtTracks, enabled: u32) {
    let Some(core) = core.as_ref() else { return };
    let Ok(mut reader) = core.reader.lock() else { return };
    if reader.synchronized.retain_silence() == (enabled != 0) { return; }
    core.drain(&mut reader, core.enabled.load(Ordering::Acquire), true);
    reader.synchronized.set_retain_silence(enabled != 0);
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_meter_readings(core: *const BtTracks, lane: u32) -> MeterReadings {
    core.as_ref()
        .and_then(|core| core.reader.lock().ok())
        .and_then(|reader| {
            reader
                .synchronized
                .capture()
                .track_meter_readings(lane as usize)
        })
        .unwrap_or_default()
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_sample_rate(core: *const BtTracks) -> u32 {
    core.as_ref().and_then(|core| core.reader.lock().ok()).map_or(0, |reader| reader.rate)
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_waveform_range(
    core: *const BtTracks, lane: u32, view: u32, first: u64, end: u64,
    minimum: *mut f32, maximum: *mut f32, bins: u32,
) -> u64 {
    let Some(core) = core.as_ref() else { return 0; };
    if minimum.is_null() || maximum.is_null() || first >= end { return 0; }
    let Ok(reader) = core.reader.lock() else { return 0; };
    let minimum = slice::from_raw_parts_mut(minimum, bins as usize);
    let maximum = slice::from_raw_parts_mut(maximum, bins as usize);
    let capture = reader.synchronized.capture();
    (match WaveformView::from_code(view) {
        Some(view) => capture.track_waveform_range(lane as usize, view, first..end, minimum, maximum),
        None => capture.track_channel_waveform_range(
            lane as usize, (view - 3) as usize, first..end, minimum, maximum,
        ),
    }) as u64
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_copy_bar_markers(
    core: *const BtTracks, first: u64, end: u64, markers: *mut u64, capacity: usize,
) -> usize {
    let Some(core) = core.as_ref() else { return 0 };
    let Ok(reader) = core.reader.lock() else { return 0 };
    let bars = reader.synchronized.capture().bar_markers(first..end);
    if !markers.is_null() {
        ptr::copy_nonoverlapping(bars.as_ptr(), markers, bars.len().min(capacity));
    }
    bars.len()
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_attach_sender(
    core: *const BtTracks, lane: u32, id: *const c_char, route: u32,
) -> i32 {
    let (Some(core), Some(route)) = (core.as_ref(), ChannelRoute::from_code(route)) else { return 0 };
    if id.is_null() { return 0; }
    let Ok(id) = CStr::from_ptr(id).to_str() else { return 0 };
    let Some(channels) = core.queue(lane).map(|queue| queue.channels()) else { return 0 };
    let Ok(receiver) = SenderReceiver::connect(id) else { return 0 };
    let mut sender = TrackSender {
        id: id.to_owned(),
        receiver: None,
        route,
        weights: Vec::new(),
        retry_at: Instant::now(),
    };
    if !sender.bind(receiver, channels) { return 0; }
    let Ok(mut reader) = core.reader.lock() else { return 0 };
    reader.senders[lane as usize] = Some(sender);
    1
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_detach_sender(core: *const BtTracks, lane: u32) {
    if let Some(mut reader) = core.as_ref().and_then(|core| core.reader.lock().ok()) {
        if let Some(slot) = reader.senders.get_mut(lane as usize) { *slot = None; }
    }
}

#[no_mangle]
extern "C" fn bt_senders_new(audio_only: i32) -> *mut Vec<SenderInfo> {
    let senders = if audio_only != 0 { discover_senders() } else { discover_snapshot_targets() };
    Box::into_raw(Box::new(senders))
}

#[no_mangle]
unsafe extern "C" fn bt_senders_free(senders: *mut Vec<SenderInfo>) {
    if !senders.is_null() { drop(Box::from_raw(senders)); }
}

#[no_mangle]
unsafe extern "C" fn bt_senders_count(senders: *const Vec<SenderInfo>) -> usize {
    senders.as_ref().map_or(0, Vec::len)
}

#[no_mangle]
unsafe extern "C" fn bt_senders_string(senders: *const Vec<SenderInfo>, index: usize, name: i32) -> *mut c_char {
    let Some(sender) = senders.as_ref().and_then(|entries| entries.get(index)) else { return ptr::null_mut() };
    let value = if name != 0 { &sender.name } else { &sender.id };
    CString::new(value.as_bytes()).map_or(ptr::null_mut(), CString::into_raw)
}

#[no_mangle]
unsafe extern "C" fn bt_senders_format(senders: *const Vec<SenderInfo>, index: usize, channels: *mut u32) -> u32 {
    let Some(sender) = senders.as_ref().and_then(|entries| entries.get(index)) else { return 0 };
    if let Some(channels) = channels.as_mut() { *channels = sender.channels as u32; }
    sender.sample_rate
}

#[no_mangle]
unsafe extern "C" fn bt_sender_request_snapshot(id: *const c_char) -> i32 {
    if id.is_null() { return 0; }
    i32::from(CStr::from_ptr(id).to_str().is_ok_and(|id| request_sender_snapshot(id).is_ok()))
}

#[no_mangle]
unsafe extern "C" fn bt_sender_channel_labels(id: *const c_char) -> *mut c_char {
    if id.is_null() { return ptr::null_mut(); }
    let Ok(id) = CStr::from_ptr(id).to_str() else { return ptr::null_mut(); };
    crate::sender::sender_channel_labels(id)
        .and_then(|labels| CString::new(labels.join("\t")).ok())
        .map_or(ptr::null_mut(), CString::into_raw)
}

/// The housekeeping schedule for the drag-and-drop folder. `days` is 0 for Off; a number the
/// Options form does not offer also means Off.
#[no_mangle]
extern "C" fn bt_cleanup_new(days: u32) -> *mut cleanup::Schedule {
    Box::into_raw(Box::new(cleanup::Schedule::new(cleanup_age(days), Instant::now())))
}

fn cleanup_age(days: u32) -> Option<u16> {
    u16::try_from(days).ok().and_then(cleanup::age_from_days)
}

/// Waits for a pass that is still running.
#[no_mangle]
unsafe extern "C" fn bt_cleanup_free(schedule: *mut cleanup::Schedule) {
    if !schedule.is_null() { drop(Box::from_raw(schedule)); }
}

#[no_mangle]
unsafe extern "C" fn bt_cleanup_days(schedule: *const cleanup::Schedule) -> u32 {
    schedule.as_ref().and_then(cleanup::Schedule::age).map_or(0, u32::from)
}

#[no_mangle]
unsafe extern "C" fn bt_cleanup_set_days(schedule: *mut cleanup::Schedule, days: u32) {
    if let Some(schedule) = schedule.as_mut() { schedule.set_age(cleanup_age(days), Instant::now()); }
}

/// Puts the next pass off. Call it when either folder setting changes.
#[no_mangle]
unsafe extern "C" fn bt_cleanup_restart(schedule: *mut cleanup::Schedule) {
    if let Some(schedule) = schedule.as_mut() { schedule.restart(Instant::now()); }
}

#[no_mangle]
unsafe extern "C" fn bt_cleanup_due(schedule: *const cleanup::Schedule) -> i32 {
    i32::from(schedule.as_ref().is_some_and(|schedule| schedule.due(Instant::now())))
}

/// Starts a pass over `folder` when one is due. A null `folder` means it must not be cleaned
/// now. `keep` lists files that stay whatever their age. Returns the number of files a
/// finished pass deleted, -1 when that pass failed and -2 when no pass has finished.
#[no_mangle]
unsafe extern "C" fn bt_cleanup_poll(
    schedule: *mut cleanup::Schedule, folder: *const c_char, keep: *const *const c_char, keep_count: usize,
) -> i64 {
    let Some(schedule) = schedule.as_mut() else { return -2 };
    let path = |text: *const c_char| -> Option<PathBuf> {
        if text.is_null() { return None; }
        CStr::from_ptr(text).to_str().ok().map(PathBuf::from)
    };
    let keep: Vec<PathBuf> = if keep.is_null() { Vec::new() } else {
        slice::from_raw_parts(keep, keep_count).iter().filter_map(|&file| path(file)).collect()
    };
    match schedule.poll(path(folder).as_deref(), &keep, Instant::now()) {
        None => -2,
        Some(Ok(removed)) => i64::try_from(removed).unwrap_or(i64::MAX),
        Some(Err(_)) => -1,
    }
}

/// Whether two folder settings name the same folder on disk.
#[no_mangle]
unsafe extern "C" fn bt_same_folder(a: *const c_char, b: *const c_char) -> i32 {
    if a.is_null() || b.is_null() { return 0; }
    let (Ok(a), Ok(b)) = (CStr::from_ptr(a).to_str(), CStr::from_ptr(b).to_str()) else { return 0 };
    i32::from(cleanup::same_folder(Path::new(a), Path::new(b)))
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_first_frame(core: *const BtTracks) -> u64 {
    core.as_ref()
        .and_then(|core| core.reader.lock().ok())
        .map_or(0, |reader| {
            reader.synchronized.capture().frame_range().start
        })
}

/// The first frame that is held: `bt_tracks_first_frame`, or an earlier one while a clear can
/// be undone. What is known of these frames beside their audio must be kept as long.
#[no_mangle]
unsafe extern "C" fn bt_tracks_first_held_frame(core: *const BtTracks) -> u64 {
    core.as_ref()
        .and_then(|core| core.reader.lock().ok())
        .map_or(0, |reader| reader.synchronized.capture().held_range().start)
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_end_frame(core: *const BtTracks) -> u64 {
    core.as_ref()
        .and_then(|core| core.reader.lock().ok())
        .map_or(0, |reader| reader.synchronized.capture().frame_range().end)
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_channels(core: *const BtTracks, lane: u32) -> u32 {
    core.as_ref()
        .and_then(|core| core.reader.lock().ok())
        .and_then(|reader| reader.synchronized.capture().track_channels(lane as usize))
        .map_or(0, |channels| channels as u32)
}

/// How the files of a source and lane are named, up to the date, for showing in settings.
/// `source_name` may be null for a source without a name, and `lane` is 0 for none, or 1 for A
/// through 64 for BL. Free the result with `bt_string_free`. Null for another lane, or a name
/// that is not UTF-8.
#[no_mangle]
unsafe extern "C" fn bt_take_file_prefix(source_name: *const c_char, lane: u32) -> *mut c_char {
    let source = match source_name.is_null() {
        true => Some(""),
        false => CStr::from_ptr(source_name).to_str().ok(),
    };
    let lane = match lane {
        0 => Some(None),
        lane => Lane::from_index(lane as usize - 1).map(Some),
    };
    let (Some(source), Some(lane)) = (source, lane) else {
        return ptr::null_mut();
    };
    CString::new(TakeLabel::new(source, lane).file_prefix())
        .map_or(ptr::null_mut(), CString::into_raw)
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_freeze(
    core: *const BtTracks, first: u64, end: u64,
) -> *mut FrozenCapture {
    let frozen = core.as_ref()
        .and_then(|core| core.reader.lock().ok())
        .and_then(|reader| reader.synchronized.capture().freeze_range(first..end));
    frozen.map_or(ptr::null_mut(), |value| Box::into_raw(Box::new(value)))
}

#[no_mangle]
unsafe extern "C" fn bt_frozen_free(frozen: *mut FrozenCapture) {
    if !frozen.is_null() {
        drop(Box::from_raw(frozen));
    }
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_active_channels(core: *const BtTracks, lane: u32) -> u64 {
    core.as_ref()
        .and_then(|core| core.reader.lock().ok())
        .map_or(0, |reader| reader.synchronized.capture().active_channels(lane as usize))
}

#[no_mangle]
unsafe extern "C" fn bt_frozen_active_channels(frozen: *const FrozenCapture, lane: u32) -> u64 {
    frozen
        .as_ref()
        .and_then(|frozen| frozen.track(lane as usize))
        .map_or(0, |track| track.active_channels())
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_enable_frame_clock(core: *const BtTracks, lane: u32) -> i32 {
    let Some(core) = core.as_ref() else { return 0 };
    let Ok(mut reader) = core.reader.lock() else { return 0 };
    i32::from(reader.synchronized.enable_frame_clock(lane as usize).is_ok())
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_take_frame_clock_eviction(
    core: *const BtTracks,
    lane: u32,
    first_out: *mut u64,
) -> i32 {
    let Some(core) = core.as_ref() else { return 0 };
    let Ok(mut reader) = core.reader.lock() else { return 0 };
    if let Some(first) = reader.synchronized.take_frame_clock_eviction(lane as usize) {
        if let Some(out) = first_out.as_mut() {
            *out = first;
        }
        1
    } else {
        0
    }
}

#[no_mangle]
unsafe extern "C" fn bt_tracks_retained_frame_at(
    core: *const BtTracks,
    lane: u32,
    time_ns: u64,
    frame_out: *mut u64,
) -> i32 {
    let Some(core) = core.as_ref() else { return 0 };
    let Ok(reader) = core.reader.lock() else { return 0 };
    match reader.synchronized.retained_frame_at(lane as usize, time_ns) {
        std::task::Poll::Ready(Some(frame)) => {
            if let Some(out) = frame_out.as_mut() {
                *out = frame;
            }
            1
        }
        std::task::Poll::Ready(None) => 0,
        std::task::Poll::Pending => -1,
    }
}

#[no_mangle]
extern "C" fn bt_lane_letter(index: u32) -> *mut c_char {
    Lane::from_index(index as usize)
        .and_then(|lane| CString::new(lane.letter()).ok())
        .map_or(ptr::null_mut(), CString::into_raw)
}

#[cfg(test)]
mod display_tests {
    use super::*;

    /// The frames that a lane holds, and their audio.
    unsafe fn held(core: *const BtTracks, lane: usize) -> (std::ops::Range<u64>, Vec<f32>) {
        let reader = (*core).reader.lock().unwrap();
        let snapshot = reader.synchronized.capture().track_snapshot(lane).unwrap();
        (snapshot.frame_range(), snapshot.samples)
    }

    #[test]
    fn settings_show_how_the_files_of_a_lane_are_named() {
        let prefix = |name: *const c_char, lane| unsafe {
            let text = bt_take_file_prefix(name, lane);
            (!text.is_null()).then(|| CString::from_raw(text).into_string().unwrap())
        };
        let spotify = c"Spotify".as_ptr();
        assert_eq!(
            prefix(c"系統 mic".as_ptr(), 2).as_deref(),
            Some("Backtracking_系統 mic_B_")
        );
        assert_eq!(prefix(spotify, 0).as_deref(), Some("Backtracking_Spotify_"));
        // Without a source name the lane follows the take, so the beginning is the same.
        assert_eq!(prefix(ptr::null(), 1).as_deref(), Some("Backtracking_"));
        assert_eq!(
            prefix(spotify, 64).as_deref(),
            Some("Backtracking_Spotify_BL_")
        );
        // A lane that there is not, and a name that is not UTF-8.
        assert_eq!(prefix(spotify, 65), None);
        assert_eq!(prefix(c"\xff".as_ptr(), 1), None);
    }

    #[test]
    fn cleanup_ffi_is_off_unless_an_offered_age_is_chosen_and_never_cleans_a_withheld_folder() {
        unsafe {
            let schedule = bt_cleanup_new(15);
            assert_eq!(bt_cleanup_days(schedule), 0);
            assert_eq!(bt_cleanup_due(schedule), 0);
            assert_eq!(bt_cleanup_poll(schedule, ptr::null(), ptr::null(), 0), -2);

            bt_cleanup_set_days(schedule, 30);
            assert_eq!(bt_cleanup_days(schedule), 30);
            // A new choice waits before its first pass, so nothing is due or running yet.
            assert_eq!(bt_cleanup_due(schedule), 0);
            let folder = CString::new(std::env::temp_dir().to_str().unwrap()).unwrap();
            assert_eq!(bt_cleanup_poll(schedule, folder.as_ptr(), ptr::null(), 0), -2);
            bt_cleanup_set_days(schedule, 0);
            assert_eq!(bt_cleanup_days(schedule), 0);
            bt_cleanup_free(schedule);

            assert_eq!(bt_same_folder(folder.as_ptr(), folder.as_ptr()), 1);
            let other = CString::new(std::env::temp_dir().join("bt-other").to_str().unwrap()).unwrap();
            assert_eq!(bt_same_folder(folder.as_ptr(), other.as_ptr()), 0);
            assert_eq!(bt_same_folder(ptr::null(), folder.as_ptr()), 0);
        }
    }

    #[test]
    fn tracks_silence_mode_ffi_flushes_old_policy_and_keeps_aligned_quiet_samples() {
        unsafe {
            bt_tracks_set_retain_silence(ptr::null(), 1);
            let core = new_tracks(1_000., &[1, 1], 10, DEFAULT_MAX_BUFFER_SAMPLES);
            assert!(!core.is_null());
            let a = [0.000_1; 100];
            let b = [-0.000_2; 100];
            assert_eq!(bt_tracks_push_interleaved(core, 0, a.as_ptr(), 100, 0, 1_000.), 100);
            assert_eq!(bt_tracks_push_interleaved(core, 1, b.as_ptr(), 100, 0, 1_000.), 100);
            bt_tracks_set_retain_silence(core, 1);
            assert_eq!(bt_tracks_end_frame(core), 0);
            assert_eq!(bt_tracks_push_interleaved(core, 0, a.as_ptr(), 100, 10_000_000_000, 1_000.), 100);
            assert_eq!(bt_tracks_push_interleaved(core, 1, b.as_ptr(), 100, 10_000_000_000, 1_000.), 100);
            bt_tracks_set_retain_silence(core, 0);
            assert_eq!(
                [held(core, 0), held(core, 1)],
                [(0..100, a.to_vec()), (0..100, b.to_vec())]
            );
            assert_eq!(bt_tracks_state(core), 0);
            assert_eq!(bt_tracks_push_interleaved(core, 0, a.as_ptr(), 100, 10_100_000_000, 1_000.), 100);
            assert_eq!(bt_tracks_push_interleaved(core, 1, b.as_ptr(), 100, 10_100_000_000, 1_000.), 100);
            bt_tracks_set_retain_silence(core, 1);
            assert_eq!(bt_tracks_end_frame(core), 100);
            bt_tracks_pause(core);
            bt_tracks_set_retain_silence(core, 0);
            assert_eq!(bt_tracks_state(core), 2);
            assert_eq!(bt_tracks_end_frame(core), 100);
            bt_tracks_free(core);
        }
    }

    #[test]
    fn system_lanes_record_silence_where_a_preview_may_have_been_heard() {
        unsafe {
            let core = new_tracks(1_000., &[1, 1], 10, DEFAULT_MAX_BUFFER_SAMPLES);
            // Never the gate of a Backtracking that is recording on this computer.
            let gate: &'static PreviewGate = Box::leak(Box::new(PreviewGate::local()));
            (*core).gate = gate;
            bt_tracks_set_retain_silence(core, 1);
            bt_tracks_set_preview_silence(core, 0, 1);
            bt_tracks_set_preview_silence(core, 7, 1);
            // A preview was heard from 50 ms to 80 ms into packets captured at one second.
            gate.hold(1_050_000_000, 1_080_000_000);
            let a = [0.5; 100];
            let b = [0.25; 100];
            assert_eq!(bt_tracks_push_interleaved(core, 0, a.as_ptr(), 100, 1_000_000_000, 1_000.), 100);
            assert_eq!(bt_tracks_push_interleaved(core, 1, b.as_ptr(), 100, 1_000_000_000, 1_000.), 100);
            bt_tracks_pause(core);
            let expected: Vec<f32> =
                (0..100).map(|frame| if (50..80).contains(&frame) { 0.0 } else { 0.5 }).collect();
            assert_eq!(held(core, 0).1, expected);
            // Lane B records something else, so it keeps all of it.
            assert_eq!(held(core, 1).1, b);
            bt_tracks_free(core);
        }
    }

    #[test]
    fn setting_the_same_silence_mode_does_not_force_flush_a_late_lane() {
        unsafe {
            let core = new_tracks(1_000., &[1, 1], 10, DEFAULT_MAX_BUFFER_SAMPLES);
            bt_tracks_set_retain_silence(core, 1);
            let a = [0.000_1; 10];
            let b = [-0.000_2; 10];
            assert_eq!(bt_tracks_push_interleaved(core, 0, a.as_ptr(), 10, 0, 1_000.), 10);
            bt_tracks_poll(core);
            assert_eq!(bt_tracks_end_frame(core), 0);
            bt_tracks_set_retain_silence(core, 1);
            assert_eq!(bt_tracks_end_frame(core), 0);
            assert_eq!(bt_tracks_push_interleaved(core, 1, b.as_ptr(), 10, 0, 1_000.), 10);
            bt_tracks_pause(core);
            assert_eq!(
                [held(core, 0), held(core, 1)],
                [(0..10, a.to_vec()), (0..10, b.to_vec())]
            );
            bt_tracks_free(core);
        }
    }

    #[test]
    fn channels_with_sound_are_told_of_a_capture_and_its_frozen_copy() {
        let widths = [6u32, 2];
        unsafe {
            let core = bt_tracks_new_lanes(48_000.0, widths.as_ptr(), widths.len(), 10, 1 << 30);
            bt_tracks_set_retain_silence(core, 1);
            let wide = [0.25f32, -0.25, 0.0, 0.0, 0.15, 0.0].repeat(480);
            let stereo = [0.2f32; 960];
            for (lane, samples) in [(0, &wide[..]), (1, &stereo)] {
                let pushed = bt_tracks_push_interleaved(
                    core,
                    lane,
                    samples.as_ptr(),
                    480,
                    1_000_000_000,
                    48_000.0,
                );
                assert_eq!(pushed, 480);
            }
            bt_tracks_pause(core);
            let frozen =
                bt_tracks_freeze(core, bt_tracks_first_frame(core), bt_tracks_end_frame(core));
            for (lane, active) in [(0, 0b1_0011), (1, 0), (2, 0)] {
                assert_eq!(bt_tracks_active_channels(core, lane), active);
                assert_eq!(bt_frozen_active_channels(frozen, lane), active);
            }
            bt_frozen_free(frozen);
            bt_tracks_free(core);
        }
    }

    #[test]
    fn a_frame_clock_finds_the_frame_of_a_time() {
        let widths = [5u32];
        unsafe {
            let core = bt_tracks_new_lanes(48_000.0, widths.as_ptr(), widths.len(), 10, 1 << 30);
            bt_tracks_set_retain_silence(core, 1);
            assert_eq!(bt_tracks_enable_frame_clock(core, 0), 1);
            assert_eq!(bt_tracks_enable_frame_clock(core, 9), 0);
            let samples = [0.2f32; 960 * 5];
            assert_eq!(
                bt_tracks_push_interleaved(core, 0, samples.as_ptr(), 960, 1_000_000_000, 48_000.0),
                960
            );
            bt_tracks_pause(core);
            let (first, end) = (bt_tracks_first_frame(core), bt_tracks_end_frame(core));
            assert_eq!(end - first, 960);

            let mut frame = 0u64;
            assert_eq!(
                bt_tracks_retained_frame_at(core, 0, 1_010_000_000, &mut frame),
                1
            );
            assert!(
                (first..end).contains(&frame),
                "{frame} is not in {first}..{end}"
            );
            // A time that is still to come.
            assert_eq!(
                bt_tracks_retained_frame_at(core, 0, 2_000_000_000, &mut frame),
                -1
            );
            assert_eq!(bt_tracks_take_frame_clock_eviction(core, 0, &mut frame), 0);
            bt_tracks_free(core);
        }
    }
}
