//! A clear that can be undone for a while.

use std::time::Instant;

use super::*;

/// One second of `level` at 1 kHz, on `channels` channels.
fn second(level: f32, channels: usize) -> Vec<f32> {
    vec![level; 1_000 * channels]
}

fn capture(channels: usize) -> Capture {
    let mut capture = Capture::new(1_000, channels, DurationChoice::Seconds10).unwrap();
    capture.set_retain_silence(true);
    capture
}

/// The first and last sample of channel zero in `frames`, away from the fades at its ends.
fn level(capture: &Capture, frames: Range<u64>) -> (f32, f32) {
    let view = capture.freeze_range(frames).unwrap().snapshot();
    let inner = &view.samples[10 * view.channels..view.samples.len() - 10 * view.channels];
    (inner[0], *inner.last().unwrap())
}

/// Makes the last clear older than the time to undo it.
fn wait_out(capture: &mut Capture) {
    capture.cleared_at = Some(Instant::now().checked_sub(UNDO_CLEAR).unwrap());
}

#[test]
fn a_clear_empties_the_capture_and_its_undo_brings_everything_back() {
    let mut capture = capture(2);
    capture
        .push_interleaved_with_markers(&second(0.5, 2), &[0, 400])
        .unwrap();
    let (range, revision) = (capture.frame_range(), capture.revision());

    capture.clear_with_undo();
    assert!(capture.frame_range().is_empty());
    assert_eq!(capture.held_range(), range);
    assert_eq!(capture.snapshot().samples, []);
    assert!(capture.freeze_range(range.clone()).is_none());
    assert!(capture.bar_markers(0..u64::MAX).is_empty());
    assert_eq!(capture.meter_readings(), MeterReadings::default());
    assert_ne!(capture.revision(), revision);
    let mut bins = ([1.0; 4], [1.0; 4]);
    assert_eq!(capture.waveform(&mut bins.0, &mut bins.1), 0);

    // Recording goes on in the meantime, and only that is there.
    capture
        .push_interleaved_with_markers(&second(0.25, 2), &[100])
        .unwrap();
    assert_eq!(capture.frame_range(), 1_000..2_000);
    assert_eq!(capture.bar_markers(0..u64::MAX), [1_100]);
    assert_eq!(capture.waveform(&mut bins.0, &mut bins.1), 1_000);
    assert_eq!(bins.1[1], 0.25);

    let revision = capture.revision();
    assert!(capture.undo_clear());
    assert_ne!(capture.revision(), revision);
    assert_eq!(capture.frame_range(), 0..2_000);
    assert_eq!(capture.bar_markers(0..u64::MAX), [0, 400, 1_100]);
    assert_eq!(level(&capture, 0..1_000), (0.5, 0.5));
    assert_eq!(level(&capture, 1_000..2_000), (0.25, 0.25));
    assert!(!capture.undo_clear(), "there is nothing more to bring back");
}

#[test]
fn the_audio_joins_without_a_click_and_frozen_views_keep_theirs() {
    let mut capture = capture(1);
    capture.push_interleaved(&second(0.5, 1)).unwrap();
    let before = capture.freeze();
    capture.clear_with_undo();
    capture.push_interleaved(&second(-0.5, 1)).unwrap();
    assert!(capture.undo_clear());
    let samples = capture.snapshot().samples;
    let step = samples
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).abs())
        .fold(0.0, f32::max);
    assert!(step <= 0.5, "a jump of {step} at the join");
    assert_eq!(samples[999], 0.0);
    assert_eq!(before.snapshot().samples, second(0.5, 1));
}

#[test]
fn cleared_audio_stays_within_the_limits_and_gives_way_to_newer_audio() {
    let mut capture = capture(1);
    for _ in 0..10 {
        capture.push_interleaved(&second(0.5, 1)).unwrap();
    }
    capture.clear_with_undo();
    let allocated = capture.history.allocated_frames();
    for _ in 0..4 {
        capture.push_interleaved(&second(0.25, 1)).unwrap();
    }
    assert_eq!(capture.held_range(), 4_000..14_000);
    assert_eq!(capture.history.allocated_frames(), allocated);
    // A second clear within the time takes nothing from the first.
    capture.clear_with_undo();
    capture.push_interleaved(&second(0.125, 1)).unwrap();
    assert!(capture.undo_clear());
    assert_eq!(capture.frame_range(), 5_000..15_000);
    assert_eq!(level(&capture, 5_000..10_000), (0.5, 0.5));
    assert_eq!(level(&capture, 10_000..14_000), (0.25, 0.25));

    capture.clear_with_undo();
    for _ in 0..10 {
        capture.push_interleaved(&second(0.25, 1)).unwrap();
    }
    assert_eq!(capture.held_range(), capture.frame_range());
    assert!(!capture.undo_clear(), "newer audio took all the room");
}

#[test]
fn after_a_while_the_audio_is_gone() {
    let mut capture = capture(1);
    for _ in 0..3 {
        capture.push_interleaved(&second(0.5, 1)).unwrap();
    }
    let addresses = capture.history.sealed_page_addresses().len();
    assert_eq!(addresses, 2);
    capture.clear_with_undo();
    let left = capture.undo_clear_left(Instant::now()).unwrap();
    assert!(left <= UNDO_CLEAR);
    capture.expire_cleared(Instant::now());
    assert_eq!(capture.held_range(), 0..3_000, "not yet");
    // A paused capture gets no audio that would let go of it.
    capture.pause();
    wait_out(&mut capture);
    assert_eq!(capture.undo_clear_left(Instant::now()), None);
    assert!(!capture.undo_clear());
    capture.expire_cleared(Instant::now());
    assert_eq!(capture.held_range(), 3_000..3_000);
    assert!(capture.history.sealed_page_addresses().is_empty());

    capture.resume();
    capture.push_interleaved(&second(0.25, 1)).unwrap();
    capture.clear_with_undo();
    wait_out(&mut capture);
    capture.push_interleaved(&second(0.125, 1)).unwrap();
    assert_eq!(capture.held_range(), 4_000..5_000);
    assert_eq!(level(&capture, 4_000..5_000), (0.125, 0.125));
}

#[test]
fn a_plain_clear_and_a_change_of_lanes_leave_nothing_to_undo() {
    let mut old = capture(1);
    old.push_interleaved(&second(0.5, 1)).unwrap();
    old.clear_with_undo();
    old.clear();
    assert!(!old.undo_clear());
    old.clear_with_undo();
    assert!(!old.undo_clear(), "nothing was recorded");

    old.push_interleaved(&second(0.5, 1)).unwrap();
    old.clear_with_undo();
    old.push_interleaved(&second(0.25, 1)).unwrap();
    let mut new = capture(2);
    new.continue_from(&mut old, &[Some(0), None]).unwrap();
    assert_eq!(new.held_range(), 2_000..3_000);
    assert!(!new.undo_clear() && !old.undo_clear());
}

#[test]
fn a_long_known_silence_takes_the_room_of_cleared_audio() {
    let mut capture = capture(1);
    capture.push_interleaved(&second(0.5, 1)).unwrap();
    capture.clear_with_undo();
    capture.append_known_silence(4_000).unwrap();
    assert_eq!(capture.held_range(), 0..5_000);
    capture.append_known_silence(60_000).unwrap();
    assert_eq!(capture.held_range(), 55_000..65_000);
    assert!(!capture.undo_clear());
}
