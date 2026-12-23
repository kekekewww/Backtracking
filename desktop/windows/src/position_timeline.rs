//! Joins position timestamps to received audio, including compressed gaps.

use std::collections::VecDeque;
use std::ops::Range;
use std::task::Poll;

use backtracking_addon::protocol::ChannelPosition;
use backtracking_core::{
    FrozenPositionTrack, Position, PositionKey, PositionTrack, SynchronizedCapture,
};

// Reserve two MiB of the lane budget for pending wire entries and clock spans.
const TRACK_BYTES: usize = 6 * 1024 * 1024;
const MAX_PENDING: usize = 256;

struct Pending {
    time: u64,
    channels: Vec<ChannelPosition>,
}

pub(crate) struct PositionTimeline {
    track: PositionTrack,
    pending: VecDeque<Pending>,
    clock_floor: u64,
    overflowed: bool,
    warned: bool,
}

impl Default for PositionTimeline {
    fn default() -> Self {
        Self {
            track: PositionTrack::with_memory_limit(TRACK_BYTES),
            pending: VecDeque::new(),
            clock_floor: 0,
            overflowed: false,
            warned: false,
        }
    }
}

impl PositionTimeline {
    /// Holds what a source said about `time` until [`Self::resolve_capture`] finds its audio.
    pub(crate) fn receive(&mut self, time: u64, channels: Vec<ChannelPosition>) {
        if self.pending.len() == MAX_PENDING {
            self.pending.pop_front();
            self.overflowed = true;
        }
        self.pending.push_back(Pending { time, channels });
    }

    fn insert(track: &mut PositionTrack, frame: u64, channels: Vec<ChannelPosition>) {
        for channel in channels {
            track.insert(
                channel.channel as usize,
                PositionKey {
                    frame,
                    position: Position {
                        x: channel.x,
                        y: channel.y,
                        z: channel.z,
                        size: channel.size.unwrap_or(0.0),
                        gain: channel.gain.unwrap_or(1.0),
                    },
                },
            );
        }
    }

    /// Puts what was received on the frames that `capture` keeps of its audio. What belongs to
    /// audio that is still to come waits. A time that passed without audio is a gap: its
    /// positions are dropped, not put on a guessed frame.
    pub(crate) fn resolve_capture(&mut self, capture: &SynchronizedCapture, lane: usize) {
        self.pending.retain_mut(
            |message| match capture.retained_frame_at(lane, message.time) {
                Poll::Ready(Some(frame)) => {
                    let mut channels = std::mem::take(&mut message.channels);
                    if let Some(places) = capture.lane_places(lane) {
                        channels = placed(&channels, places);
                    }
                    Self::insert(&mut self.track, frame, channels);
                    false
                }
                Poll::Ready(None) => false,
                Poll::Pending => true,
            },
        );
    }

    pub(crate) fn clock_evicted_before(&mut self, first: u64) {
        self.clock_floor = self.clock_floor.max(first);
        self.overflowed = true;
    }

    pub(crate) fn retain_frames(&mut self, frames: Range<u64>) {
        self.track
            .retain_frames(frames.start.max(self.clock_floor)..frames.end);
    }

    pub(crate) fn stop_pending(&mut self) {
        self.pending.clear();
    }

    /// A label change keeps future states; removing positioned channels drops
    /// only their pending entries. Already retained history remains unchanged.
    pub(crate) fn retain_channels(&mut self, allowed: &[usize]) {
        for pending in &mut self.pending {
            pending
                .channels
                .retain(|channel| allowed.contains(&(channel.channel as usize)));
        }
        self.pending.retain(|pending| !pending.channels.is_empty());
    }

    /// Moves what is known of channel `sources[c]` to channel `c`, as the audio of the lane was.
    pub(crate) fn place_channels(&mut self, sources: &[Option<usize>]) {
        self.track.place_channels(sources);
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn freeze(&self) -> FrozenPositionTrack {
        // Normal retention keeps a preceding key to interpolate across the window
        // edge. A clock eviction also drops that key from the exported view.
        if self.clock_floor > 0
            && (0..64).any(|ch| {
                !self
                    .track
                    .channel_positions(ch, 0..self.clock_floor)
                    .is_empty()
            })
        {
            let mut mapped = PositionTrack::with_memory_limit(TRACK_BYTES);
            for channel in 0..64 {
                for key in self
                    .track
                    .channel_positions(channel, self.clock_floor..u64::MAX)
                {
                    if key.frame >= self.clock_floor {
                        mapped.insert(channel, key);
                    }
                }
            }
            return mapped.freeze();
        }
        self.track.freeze()
    }

    pub(crate) fn take_overflowed(&mut self) -> bool {
        self.overflowed |= self.track.take_overflowed();
        if self.warned || !self.overflowed {
            return false;
        }
        self.warned = true;
        true
    }
}

/// `channels` of a source, on the channels that they fill in a lane that kept its own.
fn placed(channels: &[ChannelPosition], places: &[Option<usize>]) -> Vec<ChannelPosition> {
    let filled = |source: ChannelPosition| {
        (0u32..).zip(places).filter_map(move |(channel, place)| {
            (*place == Some(source.channel as usize))
                .then_some(ChannelPosition { channel, ..source })
        })
    };
    channels.iter().copied().flat_map(filled).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use backtracking_core::DurationChoice;

    fn update() -> Vec<ChannelPosition> {
        vec![ChannelPosition::new(2, -0.5, 0.5, 0.0)]
    }

    #[test]
    fn nine_minute_late_position_is_frozen_on_its_original_audio() {
        let mut capture = capture(1);
        for i in 0..54002 {
            let time = i * 10_000_000 + i % 2 * 250_000;
            capture
                .push_native_interleaved(time, &[0.2; 10], false)
                .unwrap();
        }
        let mut timeline = PositionTimeline::default();
        let channels = update();
        let channel = channels[0].channel as usize;
        timeline.receive(14_250_000, channels);
        timeline.resolve_capture(&capture, 0);
        assert_eq!(
            timeline.freeze().channel_positions(channel, 0..540020)[0].frame,
            14
        );
    }

    #[test]
    fn clock_eviction_drops_resolved_and_late_keys_and_warns_once() {
        let mut capture = capture(1);
        let mut timeline = PositionTimeline::default();
        for i in 0..64003 {
            let time = i * 1_000_000 + i % 2 * 125_000;
            capture
                .push_native_interleaved(time, &[0.25], false)
                .unwrap();
            if i == 0 || i == 5 {
                timeline.receive(time, update());
                timeline.resolve_capture(&capture, 0);
            }
        }
        let first = capture.take_frame_clock_eviction(0).unwrap();
        timeline.clock_evicted_before(first);
        timeline.receive(1_125_000, update());
        timeline.resolve_capture(&capture, 0);
        timeline.retain_frames(capture.capture().frame_range());
        assert!(timeline.pending.is_empty());
        let snapshot = timeline.freeze();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot.channel_positions(2, 0..64003)[0].frame, 5);
        assert!(timeline.take_overflowed());
        timeline.clock_evicted_before(first);
        assert!(!timeline.take_overflowed());
    }

    /// Audio at 1000 frames a second whose timestamps can be looked up, as the app records it.
    fn capture(channels: usize) -> SynchronizedCapture {
        let mut capture =
            SynchronizedCapture::new(1000, channels, None, DurationChoice::Minutes10).unwrap();
        capture.enable_frame_clock(0).unwrap();
        capture
    }

    #[test]
    fn future_positions_wait_and_missing_audio_positions_are_dropped() {
        let (mut audio, mut timeline) = (capture(1), PositionTimeline::default());
        timeline.receive(1_050_000_000, update());
        timeline.receive(2_500_000_000, update());
        timeline.resolve_capture(&audio, 0);
        assert!(timeline.freeze().is_empty());
        assert_eq!(timeline.pending.len(), 2);
        for (time, frame) in [(1_000_000_000, 50), (3_000_000_000, 50)] {
            audio
                .push_native_interleaved(time, &[0.25; 100], false)
                .unwrap();
            timeline.resolve_capture(&audio, 0);
            let keys = timeline.freeze().channel_positions(2, 0..1_000_000);
            assert_eq!(keys.len(), 1);
            assert_eq!(keys[0].frame, frame);
        }
        assert!(timeline.pending.is_empty());
    }

    #[test]
    fn frozen_positions_survive_ageing_clear_and_stopping_new_updates() {
        let (mut audio, mut timeline) = (capture(1), PositionTimeline::default());
        audio
            .push_native_interleaved(0, &[0.25; 100], false)
            .unwrap();
        timeline.receive(10_000_000, update());
        timeline.receive(60_000_000, update());
        timeline.resolve_capture(&audio, 0);
        let frozen = timeline.freeze();
        assert_eq!(frozen.len(), 2);
        timeline.receive(200_000_000, update());
        timeline.stop_pending();
        assert!(timeline.pending.is_empty());
        timeline.retain_frames(50..100);
        assert_eq!(timeline.freeze().channel_positions(2, 50..100).len(), 2);
        timeline.clear();
        assert!(timeline.freeze().is_empty());
        assert_eq!(frozen.len(), 2);
    }

    #[test]
    fn positions_for_quiet_pre_roll_wait_for_the_gate_to_keep_their_audio() {
        let (mut audio, mut timeline) = (capture(4), PositionTimeline::default());
        timeline.receive(80_000_000, update());
        timeline.receive(20_000_000, update());
        audio
            .push_native_interleaved(0, &[0.0; 400], false)
            .unwrap();
        timeline.resolve_capture(&audio, 0);
        assert!(timeline.freeze().is_empty());
        audio
            .push_native_interleaved(100_000_000, &[0.25; 40], false)
            .unwrap();
        timeline.resolve_capture(&audio, 0);
        let keys = timeline
            .freeze()
            .channel_positions(2, audio.capture().frame_range());
        assert_eq!(
            keys.len(),
            1,
            "position in discarded quiet audio must not be stored"
        );
        assert_eq!(
            keys[0].frame, 20,
            "80ms is 20 frames into retained 60..100ms pre-roll"
        );
    }

    #[test]
    fn real_capture_positions_reanchor_after_retained_and_compressed_gaps() {
        for keep_quiet in [false, true] {
            let mut audio = capture(4);
            audio.set_retain_silence(keep_quiet);
            let mut timeline = PositionTimeline::default();
            for packet in 0..20_u64 {
                let time = 1_000_000_000 + packet * 10_000_000;
                timeline.receive(time + 5_000_000, update());
                audio
                    .push_native_interleaved(time, &[0.25; 40], false)
                    .unwrap();
                timeline.resolve_capture(&audio, 0);
            }
            timeline.receive(5_005_000_000, update());
            audio
                .push_native_interleaved(5_000_000_000, &[0.25; 40], false)
                .unwrap();
            timeline.resolve_capture(&audio, 0);
            let keys = timeline
                .freeze()
                .channel_positions(2, audio.capture().frame_range());
            assert_eq!(keys[0].frame, 5);
            assert_eq!(keys[19].frame, 195);
            let expected = audio.capture().frame_range().end - 5;
            assert_eq!(keys[20].frame, expected, "keep quiet={keep_quiet}");
            if keep_quiet {
                assert_eq!(expected, 4005);
            }
        }
    }
}
