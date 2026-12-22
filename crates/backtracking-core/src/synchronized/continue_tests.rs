//! Captures that go on with the audio of another when their sources change.

use super::*;
use crate::lanes::tests::{lane, FIVE};
use std::task::Poll;

const RATE: u32 = 1_000;
const BUDGET: usize = 1_000_000;

fn capture(widths: &[usize]) -> SynchronizedCapture {
    let mut capture =
        SynchronizedCapture::new_lanes(RATE, widths, DurationChoice::Seconds10).unwrap();
    capture.set_retain_silence(true);
    capture
}

/// The lanes of a capture that go on in the same order: what each has, and its source now.
fn next(lanes: &[(&[&str], &[&str])]) -> Vec<NextLane> {
    let next = |(index, (held, source)): (usize, &(&[&str], &[&str]))| NextLane {
        earlier: (!held.is_empty()).then(|| (index, lane(held))),
        source: lane(source),
    };
    lanes.iter().enumerate().map(next).collect()
}

fn go_on(
    earlier: &mut SynchronizedCapture,
    lanes: &[NextLane],
) -> (SynchronizedCapture, Vec<ContinuedLane>) {
    let history = DurationChoice::Seconds10;
    let (mut next, continued) = SynchronizedCapture::continuing(earlier, lanes, history, BUDGET)
        .unwrap()
        .unwrap();
    next.set_retain_silence(true);
    (next, continued)
}

/// One second of `frame` over and over, as each lane's own packets from `second` on.
fn push(capture: &mut SynchronizedCapture, second: u64, lanes: &[&[f32]]) {
    for packet in 0..10 {
        let time = second * 1_000_000_000 + packet * 100_000_000;
        for (lane, frame) in lanes.iter().enumerate() {
            capture.push(lane, time, RATE, &frame.repeat(100)).unwrap();
        }
    }
    capture.drain(true);
}

/// The frame in the middle of the second that begins at `first`, for every channel of all lanes.
fn frame(capture: &SynchronizedCapture, first: u64) -> Vec<f32> {
    let snapshot = capture.capture().snapshot();
    let index = (first + 500 - snapshot.first_frame) as usize * snapshot.channels;
    snapshot.samples[index..index + snapshot.channels].to_vec()
}

#[test]
fn a_mono_source_goes_on_in_a_stereo_lane_beside_an_unchanged_one() {
    let mut old = capture(&[2, 1]);
    old.enable_frame_clock(1).unwrap();
    push(&mut old, 1, &[&[0.5, -0.5], &[0.25]]);
    let lanes = next(&[(&["L", "R"], &["Merged"]), (&["Merged"], &["Merged"])]);
    let (mut capture, continued) = go_on(&mut old, &lanes);
    assert!(continued[0].keeps_channels && !continued[1].keeps_channels);
    assert_eq!(capture.lane_places(0), Some(&[Some(0), Some(0)][..]));
    assert_eq!(capture.lane_places(1), None);
    assert_eq!(capture.capture().frame_range(), 0..1_000);

    push(&mut capture, 2, &[&[0.75], &[0.125]]);
    assert_eq!(capture.capture().frame_range(), 0..2_000);
    assert_eq!(frame(&capture, 0), [0.5, -0.5, 0.25]);
    assert_eq!(frame(&capture, 1_000), [0.75, 0.75, 0.125]);
    // A position of the lane beside it is found on both sides of the change.
    for (time, frame) in [(1_250_000_000, 250), (2_250_000_000, 1_250)] {
        assert_eq!(capture.retained_frame_at(1, time), Poll::Ready(Some(frame)));
    }

    // Packets that hold all lanes on one clock have the channels of the sources too.
    capture.reset_input();
    capture
        .push_native_interleaved(3_000_000_000, &[0.375, 0.0625].repeat(1_000), false)
        .unwrap();
    assert_eq!(frame(&capture, 2_000), [0.375, 0.375, 0.0625]);
    let uneven = capture.push_native_interleaved(4_000_000_000, &[0.0; 3], false);
    assert_eq!(uneven, Err(CaptureError::IncompleteFrame));

    // Back in stereo, the lane has the channels of its source again.
    let lanes = next(&[(&["L", "R"], &["L", "R"]), (&["Merged"], &["Merged"])]);
    let (mut capture, continued) = go_on(&mut capture, &lanes);
    assert!(!continued[0].keeps_channels);
    push(&mut capture, 5, &[&[0.5, -0.5], &[0.25]]);
    assert_eq!(capture.lane_places(0), None);
    assert_eq!(frame(&capture, 1_000), [0.75, 0.75, 0.125]);
    assert_eq!(frame(&capture, 3_000), [0.5, -0.5, 0.25]);
}

#[test]
fn lanes_grow_start_and_wait_without_touching_the_others() {
    let mut old = capture(&[2, 1, 1]);
    push(&mut old, 1, &[&[0.5, -0.5], &[0.25], &[0.125]]);
    // Lane A opens a surround file, B cannot record, C became stereo, and D is new.
    let lanes = next(&[
        (&["L", "R"], &FIVE),
        (&["Merged"], &[]),
        (&["Merged"], &["L", "R"]),
        (&[], &["Merged"]),
    ]);
    let (mut capture, continued) = go_on(&mut old, &lanes);
    let widths: Vec<_> = (0..4)
        .map(|lane| capture.capture().track_channels(lane))
        .collect();
    assert_eq!(widths, [Some(6), Some(1), Some(2), Some(1)]);
    assert!(continued[1].keeps_channels);
    let surround = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6];
    push(&mut capture, 2, &[&surround, &[0.9], &[0.7, -0.7], &[0.8]]);
    let past = [0.5, -0.5, 0.0, 0.0, 0.0, 0.0, 0.25, 0.125, 0.125, 0.0];
    assert_eq!(frame(&capture, 0), past);
    let now = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.0, 0.7, -0.7, 0.8];
    assert_eq!(frame(&capture, 1_000), now);
    // The waiting lane has no channels in packets that hold all lanes on one clock.
    capture.reset_input();
    let block = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, -0.7, 0.8].repeat(1_000);
    capture
        .push_native_interleaved(3_000_000_000, &block, false)
        .unwrap();
    assert_eq!(frame(&capture, 2_000), now);
}

#[test]
fn channels_that_nothing_needs_any_more_are_given_up() {
    let mut old = capture(&[6]);
    push(&mut old, 1, &[&[0.1, 0.2, 0.3, 0.4, 0.5, 0.6]]);
    let (mut capture, _) = go_on(&mut old, &next(&[(&FIVE, &["L", "R"])]));
    for second in 2..11 {
        push(&mut capture, second, &[&[0.5, -0.5]]);
    }
    // Another change beside it does not make the lane need them for longer.
    let lanes = next(&[(&FIVE, &["L", "R"]), (&[], &["Merged"])]);
    let (mut capture, _) = go_on(&mut capture, &lanes);
    assert_eq!(capture.capture().frame_range(), 0..10_000);
    assert!(!capture.has_outlived_channels());
    push(&mut capture, 11, &[&[0.5, -0.5], &[0.25]]);
    assert_eq!(capture.capture().frame_range(), 1_000..11_000);
    assert!(capture.has_outlived_channels());

    // They stay while the next source has a place among those of the one that is held.
    let lanes = next(&[(&FIVE, &["Merged"]), (&["Merged"], &["Merged"])]);
    let (mut capture, continued) = go_on(&mut capture, &lanes);
    assert!(continued[0].keeps_channels && !capture.has_outlived_channels());
    let both = [Some(0), Some(0), None, None, None, None];
    assert_eq!(capture.lane_places(0), Some(&both[..]));
    assert_eq!(capture.capture().track_channels(0), Some(6));
    for second in 12..22 {
        push(&mut capture, second, &[&[0.75], &[0.25]]);
    }
    let silent = [0.0; 4];
    assert_eq!(
        frame(&capture, 11_000),
        [&[0.75, 0.75][..], &silent, &[0.25]].concat()
    );
    assert!(capture.has_outlived_channels());

    let lanes = next(&[(&FIVE, &["Merged"]), (&["Merged"], &["Merged"])]);
    let (capture, continued) = go_on(&mut capture, &lanes);
    assert!(!continued[0].keeps_channels && !capture.has_outlived_channels());
    assert_eq!(continued[0].earlier, [Some(0)]);
    assert_eq!(capture.capture().track_channels(0), Some(1));
    assert_eq!(frame(&capture, 11_000), [0.75, 0.25]);
}

#[test]
fn a_lane_gives_up_the_channels_it_kept_for_those_of_another_source() {
    let mut old = capture(&[3]);
    push(&mut old, 1, &[&[0.1, 0.2, 0.3]]);
    let held = ["FL", "FR", "BC"];
    let (mut capture, _) = go_on(&mut old, &next(&[(&held, &["L", "R"])]));
    for second in 2..12 {
        push(&mut capture, second, &[&[0.5, -0.5]]);
    }
    assert!(capture.has_outlived_channels());
    // Its own channels have no place in these, but those of the stereo audio it holds do.
    let (capture, continued) = go_on(&mut capture, &next(&[(&held, &FIVE)]));
    assert!(!continued[0].keeps_channels);
    assert_eq!(continued[0].earlier[..3], [Some(0), Some(1), None]);
    assert_eq!(frame(&capture, 5_000), [0.5, -0.5, 0.0, 0.0, 0.0, 0.0]);
}

#[test]
fn kept_channels_give_way_when_all_of_them_are_too_many() {
    let names: Vec<String> = (1..=60).map(|channel| channel.to_string()).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut old = capture(&[2, 60]);
    let wide: Vec<f32> = (0..60)
        .map(|channel| 0.1 + channel as f32 / 100.0)
        .collect();
    push(&mut old, 1, &[&[0.5, -0.5], &wide]);
    let lanes = next(&[(&["L", "R"], &FIVE), (&names, &["L", "R"])]);
    let (capture, continued) = go_on(&mut old, &lanes);
    assert!(!continued[1].keeps_channels);
    assert_eq!(
        frame(&capture, 0),
        [0.5, -0.5, 0.0, 0.0, 0.0, 0.0, wide[0], wide[1]]
    );
}

#[test]
fn a_change_that_cannot_be_made_leaves_the_audio_where_it_is() {
    let mut old = capture(&[2]);
    push(&mut old, 1, &[&[0.5, -0.5]]);
    let history = DurationChoice::Seconds10;
    for lanes in [
        next(&[(&["Merged"], &["L", "R"])]),
        next(&[(&["L", "R"], &["L", "R"]), (&["Merged"], &["Merged"])]),
    ] {
        let refused = SynchronizedCapture::continuing(&mut old, &lanes, history, BUDGET);
        assert_eq!(refused.err(), Some(CaptureError::InvalidChannelCount));
    }
    let lanes = next(&[(&["L", "R"], &FIVE)]);
    let refused = SynchronizedCapture::continuing(&mut old, &lanes, history, 5);
    assert_eq!(refused.err(), Some(CaptureError::BufferTooLarge));
    assert_eq!(frame(&old, 0), [0.5, -0.5]);

    // Nor is anything moved when no lane goes on in the new channels.
    let mut old = capture(&[3]);
    push(&mut old, 1, &[&[0.5, -0.5, 0.25]]);
    let lanes = next(&[(&["FL", "FR", "BC"], &FIVE), (&[], &["Merged"])]);
    let nothing = SynchronizedCapture::continuing(&mut old, &lanes, history, BUDGET);
    assert!(nothing.unwrap().is_none());
    assert_eq!(frame(&old, 0), [0.5, -0.5, 0.25]);
}
