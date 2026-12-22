use std::ffi::{c_char, CStr};
use std::slice;
use std::sync::atomic::Ordering;
use std::sync::PoisonError;

use super::{lane_queue, BtTracks};
use crate::lanes::{LaneChannel, NextLane};
use crate::SynchronizedCapture;

/// The channels in all that a capture can have, and so the length of the lists for them.
const CHANNELS: usize = 64;

unsafe fn text<'a>(text: *const c_char) -> Option<&'a str> {
    if text.is_null() {
        return None;
    }
    CStr::from_ptr(text).to_str().ok()
}

/// The channels of a lane, parted by tabs, each with its group before a unit separator.
fn channels(line: &str) -> Vec<LaneChannel> {
    let channel = |text: &str| {
        let (group, name) = text.split_once('\x1f').unwrap_or(("", text));
        LaneChannel {
            group: group.to_owned(),
            name: name.to_owned(),
        }
    };
    match line {
        "" => Vec::new(),
        line => line.split('\t').map(channel).collect(),
    }
}

/// Lets the history go on after sources came back with other channels. The header says what the
/// lists hold.
#[no_mangle]
unsafe extern "C" fn bt_tracks_continue(
    core: *const BtTracks,
    held: *const c_char,
    now: *const c_char,
    keeps: *mut u32,
    places: *mut u32,
    moved: *mut u32,
) -> u32 {
    let (Some(core), Some(held), Some(now)) = (core.as_ref(), text(held), text(now)) else {
        return 0;
    };
    let lanes = |text: &str| text.split('\n').map(channels).collect::<Vec<_>>();
    let (held, now) = (lanes(held), lanes(now));
    let count = core.queues.len();
    if [keeps, places, moved].iter().any(|list| list.is_null())
        || [held.len(), now.len()] != [count; 2]
    {
        return 0;
    }
    let Ok(mut reader) = core.reader.lock() else {
        return 0;
    };
    let enabled = core.enabled.load(Ordering::Acquire);
    core.drain(&mut reader, enabled, true);
    let widths: Vec<_> = now.iter().map(Vec::len).collect();
    let next: Vec<_> = held
        .into_iter()
        .zip(now)
        .enumerate()
        .map(|(lane, (held, source))| NextLane {
            earlier: (!held.is_empty()).then_some((lane, held)),
            source,
        })
        .collect();
    let (rate, history) = (reader.rate, reader.history);
    let budget = reader.synchronized.capture().max_buffer_samples();
    let continued =
        SynchronizedCapture::continuing(&mut reader.synchronized, &next, history, budget);
    let Ok(Some((mut capture, continued))) = continued else {
        return 0;
    };
    capture.set_retain_silence(reader.synchronized.retain_silence());
    if !enabled {
        capture.capture_mut().pause();
    }
    reader.synchronized = capture;
    for (queue, width) in core.queues.iter().zip(widths) {
        let mut queue = queue.write().unwrap_or_else(PoisonError::into_inner);
        if width > 0 && queue.channels() != width {
            *queue = lane_queue(rate, width);
        }
    }

    let keeps = slice::from_raw_parts_mut(keeps, count);
    let places = slice::from_raw_parts_mut(places, CHANNELS);
    let moved = slice::from_raw_parts_mut(moved, CHANNELS);
    places.fill(u32::MAX);
    moved.fill(u32::MAX);
    let code = |channel: &Option<usize>| channel.map_or(u32::MAX, |channel| channel as u32);
    let mut total = 0;
    for (lane, keeps) in continued.iter().zip(keeps) {
        *keeps = u32::from(lane.keeps_channels);
        let channels = total..total + lane.input.len();
        total = channels.end;
        let codes = lane.input.iter().zip(&lane.earlier);
        for ((place, from), (input, earlier)) in places[channels.clone()]
            .iter_mut()
            .zip(&mut moved[channels])
            .zip(codes)
        {
            *place = code(input);
            *from = code(earlier);
        }
    }
    total as u32
}

/// Whether a lane has channels left that nothing it holds needs any more. `bt_tracks_continue`
/// gives them up.
#[no_mangle]
unsafe extern "C" fn bt_tracks_has_outlived_channels(core: *const BtTracks) -> i32 {
    let reader = core.as_ref().and_then(|core| core.reader.lock().ok());
    i32::from(reader.is_some_and(|reader| reader.synchronized.has_outlived_channels()))
}

/// Gives the channels of a lane's source the names in the line `now`, while the source goes on.
#[no_mangle]
unsafe extern "C" fn bt_tracks_rename_source(core: *const BtTracks, lane: u32, now: *const c_char) {
    let reader = core.as_ref().and_then(|core| core.reader.lock().ok());
    if let Some((mut reader, now)) = reader.zip(text(now)) {
        reader
            .synchronized
            .rename_source(lane as usize, channels(now));
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;

    use super::super::*;
    use super::*;

    const NONE: u32 = u32::MAX;

    unsafe fn tracks(widths: &[u32]) -> *mut BtTracks {
        bt_tracks_new_lanes(48_000.0, widths.as_ptr(), widths.len(), 10, 1 << 30)
    }

    /// Pushes 10 ms of `frame` into `lane`, as `take` of a row of them.
    unsafe fn push(core: *const BtTracks, lane: u32, take: u64, frame: &[f32]) {
        let samples = frame.repeat(480);
        let time = 1_000_000_000 + take * 10_000_000;
        let taken = bt_tracks_push_interleaved(core, lane, samples.as_ptr(), 480, time, 48_000.0);
        assert_eq!(taken, 480);
    }

    unsafe fn go_on(
        core: *const BtTracks,
        held: &str,
        now: &str,
    ) -> Option<(Vec<u32>, Vec<u32>, Vec<u32>)> {
        let text = |lanes: &str| CString::new(lanes.replace(' ', "\t")).unwrap();
        let (held, now) = (text(held), text(now));
        let mut keeps = vec![9; (*core).queues.len()];
        let mut places = vec![9; CHANNELS];
        let mut moved = vec![9; CHANNELS];
        let total = bt_tracks_continue(
            core,
            held.as_ptr(),
            now.as_ptr(),
            keeps.as_mut_ptr(),
            places.as_mut_ptr(),
            moved.as_mut_ptr(),
        ) as usize;
        if total == 0 {
            return None;
        }
        assert!(places[total..]
            .iter()
            .chain(&moved[total..])
            .all(|&channel| channel == NONE));
        places.truncate(total);
        moved.truncate(total);
        Some((keeps, places, moved))
    }

    /// The channels that the packets of a lane have.
    unsafe fn source_channels(core: *const BtTracks, lane: u32) -> usize {
        (*core).queue(lane).unwrap().channels()
    }

    unsafe fn frame(core: *const BtTracks, lane: u32, take: usize) -> Vec<f32> {
        let reader = (*core).reader.lock().unwrap();
        let capture = reader.synchronized.capture();
        let snapshot = capture.track_snapshot(lane as usize).unwrap();
        let first = (take * 480 + 240) * snapshot.channels;
        snapshot.samples[first..first + snapshot.channels].to_vec()
    }

    #[test]
    fn a_handle_goes_on_when_its_sources_have_other_channels() {
        unsafe {
            // Lane A is the system's stereo, lane B a mono microphone.
            let core = tracks(&[2, 1]);
            bt_tracks_set_retain_silence(core, 1);
            push(core, 0, 0, &[0.5, -0.5]);
            push(core, 1, 0, &[0.25]);
            // B comes back in stereo, with a packet of the mono one still on its way.
            let (keeps, places, moved) = go_on(core, "L R\nMerged", "L R\nL R").unwrap();
            assert_eq!((keeps, places), (vec![0, 0], vec![0, 1, 0, 1]));
            assert_eq!(moved, [0, 1, 0, 0]);
            let late = [0.25; 480];
            let time = 1_010_000_000;
            assert_eq!(source_channels(core, 1), 2);
            assert_eq!(
                bt_tracks_push_packet(core, 1, 1, late.as_ptr(), 480, time, 48_000.0),
                0
            );
            push(core, 0, 1, &[0.5, -0.5]);
            push(core, 1, 1, &[0.75, -0.75]);
            // And in mono again, in the stereo lane it has now. A cannot record.
            let (keeps, places, moved) = go_on(core, "L R\nL R", "\nMerged").unwrap();
            assert_eq!((keeps, places), (vec![1, 1], vec![NONE, NONE, 0, 0]));
            assert_eq!(moved, [0, 1, 0, 1]);
            assert_eq!(
                [0, 1, 2].map(|lane| bt_tracks_channels(core, lane)),
                [2, 2, 0]
            );
            assert_eq!(source_channels(core, 1), 1);
            assert_eq!(bt_tracks_has_outlived_channels(core), 0);
            push(core, 0, 2, &[0.5, -0.5]);
            push(core, 1, 2, &[0.125]);
            bt_tracks_pause(core);
            let frames = [bt_tracks_first_frame(core), bt_tracks_end_frame(core)];
            assert_eq!(frames, [0, 1_440]);
            assert_eq!(
                [0, 1, 2].map(|take| frame(core, 0, take)),
                [[0.5, -0.5], [0.5, -0.5], [0.0, 0.0]]
            );
            assert_eq!(
                [0, 1, 2].map(|take| frame(core, 1, take)),
                [[0.25, 0.25], [0.75, -0.75], [0.125, 0.125]]
            );

            // While the capture is paused, and with nothing left that needs the stereo lane.
            bt_tracks_clear(core);
            assert_eq!(bt_tracks_has_outlived_channels(core), 1);
            let (keeps, places, _) = go_on(core, "L R\nL R", "L R\nMerged").unwrap();
            assert_eq!((keeps, places), (vec![0, 0], vec![0, 1, 0]));
            assert_eq!(bt_tracks_state(core), 2);
            assert!((*core).reader.lock().unwrap().synchronized.retain_silence());
            bt_tracks_resume(core);
            push(core, 1, 3, &[0.5]);
            bt_tracks_pause(core);
            assert_eq!(frame(core, 1, 0), [0.5]);
            bt_tracks_free(core);
        }
    }

    #[test]
    fn a_clear_is_undone_unless_the_lanes_take_other_channels_with_it() {
        unsafe {
            let core = tracks(&[1]);
            bt_tracks_set_retain_silence(core, 1);
            let frames = || {
                [
                    bt_tracks_first_held_frame(core),
                    bt_tracks_first_frame(core),
                    bt_tracks_end_frame(core),
                ]
            };
            push(core, 0, 0, &[0.5]);
            bt_tracks_pause(core);
            assert_eq!(bt_tracks_can_undo_clear(core), 0);
            bt_tracks_clear_with_undo(core);
            assert_eq!(
                (frames(), bt_tracks_can_undo_clear(core)),
                ([0, 480, 480], 1)
            );
            assert_eq!(bt_tracks_undo_clear(core), 1);
            assert_eq!((frames(), bt_tracks_can_undo_clear(core)), ([0, 0, 480], 0));
            assert_eq!(frame(core, 0, 0), [0.5]);
            assert_eq!(bt_tracks_undo_clear(core), 0);

            // The lane kept its stereo channels for the audio alone, so they go with it.
            let (keeps, ..) = go_on(core, "Merged", "L R").unwrap();
            assert_eq!(keeps, [0]);
            bt_tracks_resume(core);
            push(core, 0, 1, &[0.5, -0.5]);
            bt_tracks_pause(core);
            let (keeps, ..) = go_on(core, "L R", "Merged").unwrap();
            assert_eq!(keeps, [1]);
            bt_tracks_clear_with_undo(core);
            assert_eq!(bt_tracks_can_undo_clear(core), 0);
            assert_eq!(bt_tracks_has_outlived_channels(core), 1);
            assert_eq!(bt_tracks_first_held_frame(core), bt_tracks_end_frame(core));
            bt_tracks_free(core);
            assert_eq!(bt_tracks_can_undo_clear(std::ptr::null()), 0);
        }
    }

    #[test]
    fn a_lane_goes_on_beside_one_that_holds_nothing() {
        unsafe {
            // The macOS verification follows System audio through the same outputs.
            let core = tracks(&[6, 2]);
            let six = "FL FR FC LFE Ls Rs";
            let eight = "FL FR FC LFE Lb Rb Ls Rs";
            let on = |held: &str, now: &str| {
                let (keeps, places, moved) =
                    go_on(core, &format!("{held}\n"), &format!("{now}\nL R")).unwrap();
                let count = bt_tracks_channels(core, 0) as usize;
                assert_eq!((keeps[1], bt_tracks_channels(core, 1)), (0, 2));
                assert_eq!(
                    (&places[count..], &moved[count..]),
                    (&[0, 1][..], &[NONE; 2][..])
                );
                let sounding = bt_tracks_active_channels(core, 0);
                (
                    keeps[0],
                    places[..count].to_vec(),
                    moved[..count].to_vec(),
                    sounding,
                )
            };
            push(core, 0, 0, &[0.5; 6]);
            assert_eq!(
                on(six, eight),
                (
                    0,
                    (0..8).collect(),
                    vec![0, 1, 2, 3, NONE, NONE, 4, 5],
                    0xcf
                )
            );
            push(core, 0, 1, &[0.5; 8]);
            let stays: Vec<_> = (0..8).collect();
            let mut places = [NONE; 8];
            places[..2].copy_from_slice(&[0, 1]);
            assert_eq!(on(eight, "L R"), (1, places.to_vec(), stays.clone(), 0xff));
            push(core, 0, 2, &[0.5; 2]);
            assert_eq!(
                on(eight, six),
                (1, vec![0, 1, 2, 3, NONE, NONE, 4, 5], stays, 0xff)
            );
            push(core, 0, 3, &[0.5; 6]);
            bt_tracks_poll(core);
            assert_eq!(bt_tracks_first_frame(core), 0);
            assert!(bt_tracks_end_frame(core) >= 1_440);
            // Audio from after the clearing needs only the channels that the source has now.
            bt_tracks_clear(core);
            push(core, 0, 4, &[0.5; 6]);
            push(core, 0, 5, &[0.5; 6]);
            bt_tracks_poll(core);
            assert_eq!(bt_tracks_has_outlived_channels(core), 1);
            assert_eq!(
                on(eight, six),
                (0, (0..6).collect(), vec![0, 1, 2, 3, 6, 7], 0x3f)
            );
            bt_tracks_free(core);
        }
    }

    #[test]
    fn nothing_changes_when_nothing_can_go_on() {
        unsafe {
            let core = tracks(&[3]);
            push(core, 0, 0, &[0.5, -0.5, 0.25]);
            let six = "FL FR FC LFE Ls Rs";
            // Channels that match none, a list of another length, and a lane that is not as wide.
            for (held, now) in [
                ("FL FR BC", six),
                ("FL FR BC\nMerged", six),
                ("FL FR", six),
            ] {
                assert_eq!(go_on(core, held, now), None, "{held:?} then {now:?}");
            }
            assert_eq!(source_channels(core, 0), 3);
            push(core, 0, 1, &[0.5, -0.5, 0.25]);
            // Channels in groups go by both.
            let (keeps, places, _) = go_on(
                core,
                "bed\x1fL bed\x1fR voice\x1f1",
                "voice\x1f1 bed\x1fL bed\x1fR drums\x1f1 drums\x1f2 drums\x1f3",
            )
            .unwrap();
            assert_eq!((keeps, places), (vec![0], (0..6).collect()));
            assert_eq!(bt_tracks_end_frame(core), 960);
            assert_eq!(frame(core, 0, 1), [0.25, 0.5, -0.5, 0.0, 0.0, 0.0]);
            bt_tracks_free(core);
        }
    }

    #[test]
    fn a_source_that_only_changes_its_names_stays_in_its_places() {
        unsafe {
            let core = tracks(&[6]);
            push(core, 0, 0, &[0.5; 6]);
            let held = "L R C LFE Ls Rs";
            let (keeps, places, _) = go_on(core, held, "L C R").unwrap();
            assert_eq!(
                (keeps, places.as_slice()),
                (vec![1], &[0, 2, 1, NONE, NONE, NONE][..])
            );
            let renamed = CString::new("Left\tVocals\tRight").unwrap();
            bt_tracks_rename_source(core, 0, renamed.as_ptr());
            bt_tracks_clear(core);
            // The lane has no more than the renamed channels then, and knows them.
            let (keeps, _, moved) = go_on(core, held, "Left Vocals Right").unwrap();
            assert_eq!((keeps, moved), (vec![0], vec![0, 2, 1]));
            bt_tracks_free(core);
        }
    }
}
