//! How a lane goes on when its source comes back with other channels, as when a headset takes over
//! from the speakers or an add-on opens another file.
//!
//! A lane that holds audio keeps its channels while those of its source have a place among them:
//! a mono microphone goes on in a stereo lane as two equal channels. Otherwise the lane takes the
//! channels of its source, and what it holds goes on in those. Either way nothing that has a
//! place is lost, and a lane whose channels have none starts over alone.

/// For each channel of a lane, the channel that fills it, or `None` where it stays silent.
pub type ChannelSources = Vec<Option<usize>>;

/// One channel of a lane: its name, such as `"FL"`, and the group that it belongs to, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaneChannel {
    pub group: String,
    pub name: String,
}

/// A lane of a capture that goes on with the audio of another.
#[derive(Clone, Debug)]
pub struct NextLane {
    /// The lane that goes on in it, by its place in the other capture, and the channels it has
    /// there. `None` for a lane that is new.
    pub earlier: Option<(usize, Vec<LaneChannel>)>,
    /// The channels its source has now. Empty while the lane cannot record, which then keeps
    /// what it holds.
    pub source: Vec<LaneChannel>,
}

/// How a lane goes on. See [`continue_lane`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContinuedLane {
    /// Whether the lane still has the channels it had, and not those of its source.
    pub keeps_channels: bool,
    /// For each channel of the lane from now on, the channel of its source that fills it.
    pub input: ChannelSources,
    /// For each channel of the lane from now on, the channel it had that goes on in it.
    pub earlier: ChannelSources,
}

impl ContinuedLane {
    /// A lane with the `channels` of its source, in which nothing goes on.
    pub(crate) fn new(channels: usize) -> Self {
        Self {
            keeps_channels: false,
            input: in_place(channels),
            earlier: vec![None; channels],
        }
    }
}

fn in_place(channels: usize) -> ChannelSources {
    (0..channels).map(Some).collect()
}

/// Whether each of `channels` channels goes on in its own place.
pub fn is_in_place(sources: &[Option<usize>], channels: usize) -> bool {
    sources.iter().copied().eq((0..channels).map(Some))
}

/// Puts whole frames of `samples`, `channels` wide, in the places that `sources` gives them.
pub(crate) fn place_channels(
    samples: &[f32],
    channels: usize,
    sources: &[Option<usize>],
    output: &mut Vec<f32>,
) {
    output.clear();
    output.reserve(samples.len() / channels * sources.len());
    for frame in samples.chunks_exact(channels) {
        output.extend(
            sources
                .iter()
                .map(|source| source.map_or(0.0, |channel| frame[channel])),
        );
    }
}

/// Whether the channels are only numbered, `"Channel 1"` and so on, which says nothing about them.
fn is_numbered(lane: &[LaneChannel]) -> bool {
    let number = |name: &str| name.strip_prefix("Channel ")?.parse().ok();
    (1..)
        .zip(lane)
        .all(|(place, channel)| number(&channel.name) == Some(place))
}

/// The other pair of surround channels, which a layout with only one pair may name them after.
fn other_surround(name: &str) -> Option<&'static str> {
    [("Ls", "Lb"), ("Rs", "Rb"), ("Lb", "Ls"), ("Rb", "Rs")]
        .iter()
        .find_map(|&(known, other)| (known == name).then_some(other))
}

/// Where the channels `from` go among the channels `to`, or `None` when one of them has no place
/// there. Mono fills left and right, and stereo stays left and right, whatever their names. More
/// channels go by their names, each of which must be there exactly once, or stay where they are
/// when one of the two has no names.
fn channel_sources(from: &[LaneChannel], to: &[LaneChannel]) -> Option<ChannelSources> {
    if from.is_empty() || from.len() > to.len() {
        return None;
    }
    if from == to {
        return Some(in_place(to.len()));
    }
    let grouped = |lane: &[LaneChannel]| lane.iter().any(|channel| channel.group != lane[0].group);
    // A name says which channel it is only within its group once a lane has several groups, such
    // as one for each instrument.
    let by_group = grouped(from) || grouped(to);
    let place = |group: Option<&str>, name: &str| {
        let is_it = |channel: &&LaneChannel| {
            channel.name == name && group.is_none_or(|group| channel.group == group)
        };
        let mut found = to.iter().filter(is_it);
        let channel = found.next().filter(|_| found.next().is_none())?;
        to.iter().position(|other| std::ptr::eq(other, channel))
    };
    let by_name = || {
        let mut sources = vec![None; to.len()];
        for (channel, LaneChannel { group, name }) in from.iter().enumerate() {
            let group = by_group.then_some(group.as_str());
            let place = place(group, name).or_else(|| place(group, other_surround(name)?))?;
            if sources[place].replace(channel).is_some() {
                return None;
            }
        }
        Some(sources)
    };
    if from.len() > 2 || grouped(from) {
        if !by_group && (is_numbered(from) || is_numbered(to)) {
            let in_order = |place| (place < from.len()).then_some(place);
            return Some((0..to.len()).map(in_order).collect());
        }
        return by_name();
    }
    if by_group {
        if let Some(sources) = by_name() {
            return Some(sources);
        }
    }
    let speaker = |name, short| place(None, name).or_else(|| place(None, short));
    let (left, right) = match speaker("FL", "L").zip(speaker("FR", "R")) {
        Some(places) => places,
        None if grouped(to) => return None,
        None => (0, 1),
    };
    let mut sources = vec![None; to.len()];
    sources[left] = Some(0);
    if let Some(right) = sources.get_mut(right) {
        *right = Some(from.len() - 1);
    }
    Some(sources)
}

/// How a lane goes on that has the channels `held` when its source now has the channels `source`,
/// or none while it cannot record. When neither has a place in the other, the lane takes those of
/// its source and is silent in the past.
pub fn continue_lane(held: &[LaneChannel], source: &[LaneChannel]) -> ContinuedLane {
    if source.is_empty() {
        return ContinuedLane {
            keeps_channels: true,
            input: vec![None; held.len()],
            earlier: in_place(held.len()),
        };
    }
    match channel_sources(source, held) {
        // The same channels, perhaps by other names, which are the ones to show from now on.
        Some(input) if is_in_place(&input, source.len()) => ContinuedLane {
            keeps_channels: false,
            earlier: input.clone(),
            input,
        },
        Some(input) => ContinuedLane {
            keeps_channels: true,
            input,
            earlier: in_place(held.len()),
        },
        None => take_source(held, source),
    }
}

/// A lane that takes the channels of its source, although those it holds may not all have a place.
pub(crate) fn take_source(held: &[LaneChannel], source: &[LaneChannel]) -> ContinuedLane {
    ContinuedLane {
        earlier: channel_sources(held, source)
            // Fewer channels than the lane has: each goes on from the one that it would fill.
            .or_else(|| Some(filled_from(&channel_sources(source, held)?, source.len())))
            .unwrap_or_else(|| vec![None; source.len()]),
        ..ContinuedLane::new(source.len())
    }
}

/// For each of `channels` channels of a source, the first channel of the lane it fills.
pub(crate) fn filled_from(input: &[Option<usize>], channels: usize) -> ChannelSources {
    (0..channels)
        .map(|channel| input.iter().position(|&source| source == Some(channel)))
        .collect()
}

/// Channels that go through one step after another: `first`, and then `next`.
pub(crate) fn chain(first: &[Option<usize>], next: &[Option<usize>]) -> ChannelSources {
    next.iter()
        .map(|source| source.and_then(|channel| first[channel]))
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const FIVE: [&str; 6] = ["FL", "FR", "FC", "LFE", "Ls", "Rs"];
    const SEVEN: [&str; 8] = ["FL", "FR", "FC", "LFE", "Lb", "Rb", "Ls", "Rs"];

    /// Channels by their names, in the group that stands before a `/`.
    pub(crate) fn lane(names: &[&str]) -> Vec<LaneChannel> {
        let channel = |name: &&str| {
            let (group, name) = name.split_once('/').unwrap_or(("", name));
            LaneChannel {
                group: group.into(),
                name: name.into(),
            }
        };
        names.iter().map(channel).collect()
    }

    fn sources(list: &[i32]) -> ChannelSources {
        list.iter()
            .map(|&channel| usize::try_from(channel).ok())
            .collect()
    }

    #[test]
    fn a_lane_keeps_its_channels_while_those_of_its_source_have_a_place() {
        for (held, now, input) in [
            (&["L", "R"][..], &["Merged"][..], &[0, 0][..]),
            (&FIVE, &["L", "R"], &[0, 1, -1, -1, -1, -1]),
            (&FIVE, &["Merged"], &[0, 0, -1, -1, -1, -1]),
            (&["FC", "FL", "FR"], &["L", "R"], &[-1, 0, 1]),
            (&SEVEN, &FIVE, &[0, 1, 2, 3, -1, -1, 4, 5]),
            // The one pair of surround channels has two names.
            (
                &["FL", "FR", "FC", "LFE", "Lb", "Rb"],
                &["FL", "FR", "FC", "Ls", "Rs"],
                &[0, 1, 2, -1, 3, 4],
            ),
            // The same channels in another order.
            (
                &FIVE,
                &["FL", "FR", "Ls", "Rs", "FC", "LFE"],
                &[0, 1, 4, 5, 2, 3],
            ),
            // Music after a film with a bed and objects, but not in the place of a singer.
            (
                &["bed/L", "bed/R", "bed/C", "objects/1"],
                &["L", "R"],
                &[0, 1, -1, -1],
            ),
            (
                &["voice/L", "voice/R", "drums/L", "drums/R"],
                &["drums/L", "drums/R"],
                &[-1, -1, 0, 1],
            ),
        ] {
            let continued = continue_lane(&lane(held), &lane(now));
            assert!(continued.keeps_channels, "{held:?} then {now:?}");
            assert_eq!(continued.input, sources(input), "{held:?} then {now:?}");
            assert!(is_in_place(&continued.earlier, held.len()));
        }
    }

    #[test]
    fn a_lane_takes_the_channels_of_its_source_and_goes_on_in_them() {
        for (held, now, earlier) in [
            (&["Merged"][..], &["L", "R"][..], &[0, 0][..]),
            (&["L", "R"], &FIVE, &[0, 1, -1, -1, -1, -1]),
            (&FIVE, &SEVEN, &[0, 1, 2, 3, -1, -1, 4, 5]),
            (
                &["Channel 1", "Channel 2", "Channel 3"],
                &FIVE,
                &[0, 1, 2, -1, -1, -1],
            ),
            (
                &["FL", "FR", "BC"],
                &["Channel 1", "Channel 2", "Channel 3"],
                &[0, 1, 2],
            ),
            // The same places by other names.
            (&["L", "R"], &["Left", "Right"], &[0, 1]),
            (&["Merged"], &["Channel 1"], &[0]),
            // One of the channels has no place in the other lane: the past of the lane is silent.
            (&["FL", "FR", "BC"], &FIVE, &[-1; 6]),
            (&FIVE, &["FL", "FR", "BC"], &[-1; 3]),
            (&["FL", "FL", "FR"], &FIVE, &[-1; 6]),
            (
                &["voice/L", "voice/R", "drums/L", "drums/R"],
                &["mix/L", "mix/R"],
                &[-1; 2],
            ),
        ] {
            let continued = continue_lane(&lane(held), &lane(now));
            assert!(!continued.keeps_channels, "{held:?} then {now:?}");
            assert_eq!(continued.earlier, sources(earlier), "{held:?} then {now:?}");
            assert!(is_in_place(&continued.input, now.len()));
        }
    }

    #[test]
    fn a_lane_that_cannot_record_keeps_what_it_holds() {
        let continued = continue_lane(&lane(&FIVE), &[]);
        assert!(continued.keeps_channels);
        assert_eq!(continued.input, sources(&[-1; 6]));
        assert!(is_in_place(&continued.earlier, 6));
    }

    #[test]
    fn a_lane_can_take_fewer_channels_than_it_holds() {
        let continued = take_source(&lane(&FIVE), &lane(&["L", "R"]));
        assert_eq!(continued.earlier, sources(&[0, 1]));
        let continued = take_source(&lane(&["FC", "FL", "FR"]), &lane(&["Merged"]));
        assert_eq!(continued.earlier, sources(&[1]));
        assert_eq!(
            chain(&sources(&[3, -1, 1]), &sources(&[2, 0, -1, 1])),
            sources(&[1, 3, -1, -1])
        );
    }

    #[test]
    fn placed_frames_are_silent_where_nothing_goes() {
        let mut output = vec![9.0];
        place_channels(&[0.1, 0.2, 0.3, 0.4], 2, &sources(&[1, -1, 0]), &mut output);
        assert_eq!(output, [0.2, 0.0, 0.1, 0.4, 0.0, 0.3]);
    }
}
