//! Sets the capture up for the lanes and the channels that their sources have now. Audio that is
//! held goes on in it where its channels still have a place, so that a change of device, or an
//! add-on that opens another file, does not cost the history.

use backtracking_core::lanes::{LaneChannel, NextLane, is_in_place};

use super::*;

/// The channels of a lane, by the names that say where each of them goes on.
pub(super) fn lane_channels(groups: &[LaneGroup]) -> Vec<LaneChannel> {
    let channel = |group: &LaneGroup, name: &String| LaneChannel {
        group: group.id.clone(),
        name: name.clone(),
    };
    groups
        .iter()
        .flat_map(|group| group.labels.iter().map(move |name| channel(group, name)))
        .collect()
}

/// Numbers the lanes that `present` picks, in order.
fn numbered(lanes: usize, present: impl Fn(usize) -> bool) -> Vec<Option<usize>> {
    let mut next = 0..;
    (0..lanes)
        .map(|lane| present(lane).then(|| next.next()).flatten())
        .collect()
}

impl CaptureSession {
    pub(super) fn configure_capture(&mut self) {
        let lanes = self.lane_count();
        let channels = |lane: usize| {
            let source = self.sources[lane].as_ref()?;
            capture_channels(&source.source, self.formats[lane].as_ref()?, source.route)
        };
        let mut widths: Vec<_> = (0..lanes).map(channels).collect();
        for (lane, source) in self.sources.iter().enumerate() {
            if let Some(source) = source
                && let Some(format) = &self.formats[lane]
            {
                let missing = missing_capture_channel(&source.source, format, source.route);
                if missing.is_some()
                    || self.layout_blocked[lane]
                    || self
                        .inputs
                        .iter()
                        .any(|input| input.source.same_source(&source.source))
                {
                    self.statuses[lane] = missing;
                }
            }
        }
        self.layout_blocked = vec![false; lanes];
        let mut groups = vec![Vec::new(); lanes];
        for lane in 0..lanes {
            if widths[lane].is_none() {
                continue;
            }
            match self.groups_for_lane(lane) {
                Ok(source) => groups[lane] = source,
                Err(reason) => {
                    self.statuses[lane] = Some(reason);
                    self.layout_blocked[lane] = true;
                    widths[lane] = None;
                }
            }
        }
        // A lane that cannot record now keeps what it holds, and so its channels.
        let held: Vec<usize> = (0..lanes)
            .map(|lane| {
                let capture = self.capture.as_ref().filter(|_| self.holds_audio());
                let physical = self.capture_lanes[lane];
                capture
                    .zip(physical)
                    .and_then(|(capture, lane)| capture.capture().track_channels(lane))
                    .unwrap_or(0)
            })
            .collect();
        let mut waiting: Vec<bool> = (0..lanes)
            .map(|lane| widths[lane].is_none() && held[lane] > 0)
            .collect();
        // Lanes start in order while their channels fit in 64; a lane that would pass the
        // limit does not start and says so, and the lanes after it may still fit.
        let mut total: usize = (0..lanes)
            .filter(|&lane| waiting[lane])
            .map(|lane| held[lane])
            .sum();
        for lane in 0..lanes {
            let Some(width) = widths[lane] else {
                continue;
            };
            match lane_fits(lane, total, width) {
                Ok(()) => total += width,
                Err(reason) => {
                    self.statuses[lane] = Some(reason);
                    self.layout_blocked[lane] = true;
                    widths[lane] = None;
                    waiting[lane] = held[lane] > 0 && total + held[lane] <= 64;
                    if waiting[lane] {
                        total += held[lane];
                    }
                }
            }
        }
        let held_audio = self.holds_audio();
        let previous_lanes = std::mem::take(&mut self.capture_lanes);
        self.capture_lanes = numbered(lanes, |lane| widths[lane].is_some() || waiting[lane]);
        self.waiting = waiting;
        if !self.continue_capture(&previous_lanes, &groups) {
            self.capture_lanes = numbered(lanes, |lane| widths[lane].is_some());
            self.waiting = vec![false; lanes];
            self.start_capture(&previous_lanes, &widths, groups);
            if held_audio {
                let started = self.capture_lanes.iter().map(|lane| lane.map(|_| 0));
                self.started_over = started.collect();
            }
        }
        self.enable_frame_clocks();
    }

    /// Lets the audio that is held go on, in lanes whose sources have the channels `groups` now.
    /// Returns false when nothing is held that can go on.
    fn continue_capture(
        &mut self,
        previous_lanes: &[Option<usize>],
        groups: &[Vec<LaneGroup>],
    ) -> bool {
        if !self.holds_audio() {
            return false;
        }
        let (Some((rate, _)), Some(mut capture)) = (self.shape.clone(), self.capture.take()) else {
            return false;
        };
        // The device that took over from another may run at another rate. What is held stays, at
        // the rate it was recorded at, and `drain` converts the new packets to it.
        let recording = (0..self.lane_count()).find(|&lane| self.records(lane));
        if recording.is_some_and(|lane| rate < self.source_rate(lane).min(LEAST_KEPT_RATE)) {
            self.capture = Some(capture);
            return false;
        }
        let sources: Vec<_> = (0..self.lane_count())
            .map(|lane| {
                self.capture_lanes[lane]?;
                Some(if self.waiting[lane] {
                    Vec::new()
                } else {
                    lane_channels(&groups[lane])
                })
            })
            .collect();
        if previous_lanes == self.capture_lanes
            && sources == self.source_channels
            && !capture.has_outlived_channels()
        {
            for (lane, groups) in groups.iter().enumerate() {
                let physical = self.capture_lanes[lane].filter(|_| self.records(lane));
                if physical.is_some_and(|lane| capture.lane_places(lane).is_none()) {
                    self.groups[lane] = groups.clone();
                    self.source_groups[lane] = groups.clone();
                }
            }
            self.capture = Some(capture);
            return true;
        }

        // Positions that wait for audio which was recorded before the change are settled first.
        capture.drain(true);
        let previous = |lane: usize| previous_lanes.get(lane).copied().flatten();
        for (lane, positions) in self.positions.iter_mut().enumerate() {
            if let Some(physical) = previous(lane) {
                positions.resolve_capture(&capture, physical);
            }
        }
        let next: Vec<_> = (0..self.lane_count())
            .filter_map(|lane| {
                let earlier = previous(lane).map(|physical| {
                    let mut channels = lane_channels(&self.groups[lane]);
                    let width = capture.capture().track_channels(physical).unwrap_or(0);
                    if channels.len() != width {
                        channels = lane_channels(&lane_groups(None, width).unwrap_or_default());
                    }
                    (physical, channels)
                });
                let source = sources[lane].clone()?;
                Some(NextLane { earlier, source })
            })
            .collect();
        let continued = SynchronizedCapture::continuing(
            &mut capture,
            &next,
            self.retention,
            self.history_budget_samples,
        );
        let Ok(Some((mut next, continued))) = continued else {
            self.capture = Some(capture);
            return false;
        };
        next.set_retain_silence(self.retain_silence);
        if self.paused {
            next.capture_mut().pause();
        }
        let end = next.capture().frame_range().end;
        for (lane, groups) in groups.iter().enumerate() {
            let Some(physical) = self.capture_lanes[lane] else {
                self.positions[lane].clear();
                continue;
            };
            let continued = &continued[physical];
            if !continued.keeps_channels {
                self.groups[lane] = groups.clone();
            }
            if !self.waiting[lane] {
                self.source_groups[lane] = groups.clone();
            }
            if previous(lane).is_none() {
                self.positions[lane].clear();
            } else if continued.earlier.iter().all(Option::is_none) {
                self.positions[lane].clear();
                self.started_over[lane] = Some(end);
            } else if !is_in_place(&continued.earlier, continued.earlier.len()) {
                self.positions[lane].place_channels(&continued.earlier);
            }
        }
        let widths = continued.iter().map(|lane| lane.earlier.len()).collect();
        self.shape = Some((rate, widths));
        self.source_channels = sources;
        self.capture = Some(next);
        self.bump_generation();
        true
    }

    /// Makes a capture that holds nothing, unless the one there is does not and fits already.
    fn start_capture(
        &mut self,
        previous_lanes: &[Option<usize>],
        widths: &[Option<usize>],
        groups: Vec<Vec<LaneGroup>>,
    ) {
        let Some(first_lane) = widths.iter().position(Option::is_some) else {
            self.reset_capture();
            return;
        };
        for (lane, groups) in groups.into_iter().enumerate() {
            if widths[lane].is_some() {
                self.groups[lane] = groups.clone();
                self.source_groups[lane] = groups;
            }
        }
        self.source_channels = (0..self.lane_count())
            .map(|lane| self.capture_lanes[lane].map(|_| lane_channels(&self.groups[lane])))
            .collect();
        let mut shape = (
            self.source_rate(first_lane),
            widths.iter().copied().flatten().collect::<Vec<_>>(),
        );
        let fits =
            previous_lanes == self.capture_lanes && !self.holds_audio() && !self.keeps_channels();
        if fits && self.shape.as_ref() == Some(&shape) {
            return;
        }
        let mut capture = SynchronizedCapture::new_lanes_with_budget(
            shape.0,
            &shape.1,
            self.retention,
            self.history_budget_samples,
        );
        if matches!(
            capture,
            Err(CaptureError::BufferTooLarge | CaptureError::AllocationFailed)
        ) && shape.0 != COMMON_RATE
        {
            // Very high native rates can exceed the maximum history allocation.
            shape.0 = COMMON_RATE;
            if fits && self.shape.as_ref() == Some(&shape) {
                return;
            }
            capture = SynchronizedCapture::new_lanes_with_budget(
                shape.0,
                &shape.1,
                self.retention,
                self.history_budget_samples,
            );
        }
        match capture {
            Ok(mut capture) => {
                capture.set_retain_silence(self.retain_silence);
                if self.paused {
                    capture.capture_mut().pause();
                }
                self.capture = Some(capture);
                self.clear_positions();
                self.started_over = vec![None; self.lane_count()];
                self.shape = Some(shape);
                self.bump_generation();
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn enable_frame_clocks(&mut self) {
        for physical in self.positioned_lanes().into_iter().flatten() {
            if let Some(capture) = &mut self.capture
                && let Err(error) = capture.enable_frame_clock(physical)
            {
                self.error = Some(error.to_string());
            }
        }
    }

    pub(super) fn positioned_lanes(&self) -> Vec<Option<usize>> {
        (0..self.lane_count())
            .map(|lane| {
                let settings = self.sources[lane].as_ref()?;
                let source = self.addon_source(&settings.source)?;
                source
                    .groups
                    .as_ref()?
                    .iter()
                    .any(|group| group.positioned)
                    .then_some(self.capture_lanes[lane])
                    .flatten()
            })
            .collect()
    }

    /// Whether the capture takes the packets of `lane`'s source.
    pub(super) fn records(&self, lane: usize) -> bool {
        self.capture_lanes[lane].is_some() && !self.waiting[lane]
    }

    /// Whether a lane has kept channels that its source does not have.
    pub(super) fn keeps_channels(&self) -> bool {
        self.capture.as_ref().is_some_and(|capture| {
            (0..capture.lane_count()).any(|lane| capture.lane_places(lane).is_some())
        })
    }

    /// The rate a new capture runs at: that of the source every lane records, `first_lane`
    /// being one of them, or `COMMON_RATE` when they record two or more.
    pub(super) fn source_rate(&self, first_lane: usize) -> u32 {
        if self.shared_source_routes(&mut Vec::new()) {
            self.formats[first_lane]
                .as_ref()
                .map_or(COMMON_RATE, |format| format.sample_rate)
        } else {
            COMMON_RATE
        }
    }

    pub(super) fn holds_audio(&self) -> bool {
        self.capture
            .as_ref()
            .is_some_and(|capture| !capture.capture().frame_range().is_empty())
    }
}
