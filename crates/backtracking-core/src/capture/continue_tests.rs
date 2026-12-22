//! Audio that goes on in a capture with other channels.

use super::*;

/// Three channels of a ramp: a mono lane, then a stereo lane.
fn ramp(frames: Range<u64>) -> Vec<f32> {
    frames
        .flat_map(|frame| {
            let value = 0.1 + (frame % 97) as f32 / 200.0;
            [value, -value, value / 2.0]
        })
        .collect()
}

/// A lane that turns from mono to stereo has its audio in both channels, and the lane beside it
/// keeps its own, at the same positions and with the same bar markers.
#[test]
fn a_capture_goes_on_with_the_audio_of_one_with_other_channels() {
    let mut old = Capture::new_lanes(1_000, &[1, 2], DurationChoice::Seconds10).unwrap();
    for second in 0..12 {
        let samples = ramp(second * 1_000..(second + 1) * 1_000);
        old.push_interleaved_with_markers(&samples, &[500]).unwrap();
    }
    old.push_interleaved(&ramp(12_000..12_345)).unwrap();
    let (range, bars) = (old.frame_range(), old.bar_markers(0..u64::MAX));
    let (frozen, revision) = (old.freeze(), old.revision());
    assert_eq!((range.clone(), bars.len()), (2_345..12_345, 10));

    let mut new = Capture::new_lanes(1_000, &[2, 2], DurationChoice::Seconds10).unwrap();
    new.continue_from(&mut old, &[Some(0), Some(0), Some(1), Some(2)])
        .unwrap();
    assert!(old.frame_range().is_empty());
    assert_ne!(new.revision(), revision);
    assert_eq!(
        (new.frame_range(), new.bar_markers(0..u64::MAX)),
        (range.clone(), bars)
    );
    let held = ramp(range.clone());
    let wanted: Vec<f32> = held
        .chunks_exact(3)
        .flat_map(|frame| [frame[0], frame[0], frame[1], frame[2]])
        .collect();
    assert_eq!(new.snapshot().samples, wanted);

    // The peaks are those of the new channels.
    let frames = range.start + 7..range.end - 5;
    for (lane, view, gain) in [
        (0, WaveformView::Right, 1.0),
        (1, WaveformView::Left, -1.0),
        (1, WaveformView::Right, 0.5),
    ] {
        let (mut low, mut high) = ([0.0], [0.0]);
        new.track_waveform_range(lane, view, frames.clone(), &mut low, &mut high);
        let values = ramp(frames.clone())
            .into_iter()
            .step_by(3)
            .map(|value| value * gain);
        let peaks = values.fold((f32::INFINITY, f32::NEG_INFINITY), |(low, high), value| {
            (low.min(value), high.max(value))
        });
        assert_eq!((low[0], high[0]), peaks);
    }

    // What was frozen before stays as it was.
    let lane = frozen.track(0).unwrap().snapshot().samples;
    assert!(lane.into_iter().eq(held.into_iter().step_by(3)));

    // New audio follows at the next position, with a short fade over the join.
    new.push_interleaved(&[0.5; 4 * 100]).unwrap();
    assert_eq!(new.frame_range().end, range.end + 100);
    let joined = new.snapshot().samples;
    let join = joined.len() - 4 * 100;
    assert_eq!(
        (joined[join - 4], joined[join], joined[joined.len() - 1]),
        (0.0, 0.0, 0.5)
    );
}

#[test]
fn a_wider_capture_keeps_the_newest_audio_its_budget_holds() {
    let mut old = Capture::new_with_budget(100, 1, DurationChoice::Seconds10, 1_000).unwrap();
    let samples: Vec<f32> = (0..900).map(|frame| 0.1 + frame as f32 / 1_000.0).collect();
    old.push_interleaved(&samples).unwrap();
    let mut new = Capture::new_with_budget(100, 4, DurationChoice::Seconds10, 1_000).unwrap();
    new.continue_from(&mut old, &[Some(0), None, None, Some(0)])
        .unwrap();
    assert_eq!(new.frame_range(), 650..900);
    assert_eq!(
        new.snapshot().samples[..4],
        [samples[650], 0.0, 0.0, samples[650]]
    );

    // Refused where the frames cannot go on: another rate, a channel that is not there, or a
    // capture that has begun already.
    let same = [Some(0), Some(1), Some(2), Some(3)];
    let mut other = Capture::new(200, 4, DurationChoice::Seconds10).unwrap();
    let refused = other.continue_from(&mut new, &same);
    assert_eq!(refused, Err(CaptureError::InvalidSampleRate));
    let mut fresh = Capture::new(100, 1, DurationChoice::Seconds10).unwrap();
    for sources in [&same[..], &[Some(4)]] {
        let refused = fresh.continue_from(&mut new, sources);
        assert_eq!(refused, Err(CaptureError::InvalidChannelCount));
    }
    fresh.push_interleaved(&[0.5; 10]).unwrap();
    assert!(fresh.continue_from(&mut new, &[Some(0)]).is_err());
    assert_eq!(new.frame_range(), 650..900);
}

/// Prints how long the longest history takes to change its channels.
#[test]
#[ignore = "a measurement; run with --release -- --ignored --nocapture"]
fn continue_from_cost() {
    let capture = |lanes: &[usize]| {
        let budget = DEFAULT_MAX_BUFFER_SAMPLES;
        Capture::new_lanes_with_budget(48_000, lanes, DurationChoice::Minutes10, budget).unwrap()
    };
    let mut old = capture(&[2, 1]);
    let second = vec![0.25; 48_000 * 3];
    while old.frame_range().start == 0 {
        old.push_interleaved(&second).unwrap();
    }
    let mut new = capture(&[2, 2]);
    let started = Instant::now();
    new.continue_from(&mut old, &[Some(0), Some(1), Some(2), Some(2)])
        .unwrap();
    let frames = new.frame_range();
    println!(
        "{} frames in {:?}",
        frames.end - frames.start,
        started.elapsed()
    );
}
