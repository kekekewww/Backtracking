//! What a selection of rows means: which rows a lane shows, which channels a preview plays and
//! which files a clip writes.
//!
//! Both desktop apps keep a selection as rows of lanes and hand it over as a [`Clip`]. What
//! follows from it is decided here, so that Space plays what a drag-out writes, and the same
//! rows give the same files in both apps.

use std::borrow::Cow;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::{
    export::{export_channel_range_with_profile, export_routed_track_refs},
    spatial::HeadModel,
    waveform::{PairGroup, PreviewLane},
    wide_export::{export_wide_track, WideExportGroup, WideExportMode, WideRowExport},
    ChannelExportMode, ChannelRoute, Fades, FrozenPositionTrack, FrozenTrack, Lane, LocalTime,
    Preview, TakeLabel, WavExportProfile, MAX_LANES,
};

/// Channels of a lane wider than stereo that belong together, such as the speakers of a film
/// mix or its objects. The groups of a lane follow one another from its first channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaneGroup {
    pub id: String,
    pub label: String,
    /// Counted from the first channel of the lane.
    pub channels: Range<usize>,
    /// One name for each of `channels`, in order.
    pub labels: Vec<String>,
    /// Whether these are objects, which positions move, and not speakers.
    pub positioned: bool,
}

impl LaneGroup {
    /// The channels of a lane that has no names for them: "Channel 1" and so on.
    pub fn numbered(id: impl Into<String>, label: impl Into<String>, channels: usize) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            channels: 0..channels,
            labels: (1..=channels)
                .map(|channel| format!("Channel {channel}"))
                .collect(),
            positioned: false,
        }
    }

    fn fits(&self, width: usize) -> bool {
        !self.channels.is_empty()
            && self.channels.end <= width
            && self.channels.len() == self.labels.len()
    }

    fn holds_any(&self, channels: &[usize]) -> bool {
        channels
            .iter()
            .any(|channel| self.channels.contains(channel))
    }

    /// The channels that get a row. `active` has a bit for each channel of the lane that has
    /// sound, the lowest for its first; without it every channel gets a row. No channel gets
    /// one while nothing but the front left and right has sound, since the L/R pair above the
    /// channels shows that already.
    pub fn visible_channels(&self, active: Option<u64>) -> Vec<usize> {
        let Some(active) = active else {
            return self.channels.clone().collect();
        };
        let sounding: Vec<usize> = self
            .channels
            .clone()
            .filter(|&channel| channel < 64 && active & (1 << channel) != 0)
            .collect();
        let front = |channel: usize| {
            self.labels
                .get(channel - self.channels.start)
                .is_some_and(|label| ["FL", "FR", "L", "R"].contains(&label.as_str()))
        };
        if sounding.iter().all(|&channel| front(channel)) {
            return Vec::new();
        }
        sounding
    }

    /// What a stereo render of the whole group is made from. `None` past 64 channels.
    pub fn pair(&self) -> Option<PairGroup> {
        PairGroup::new(self.channels.start, &self.labels)
    }

    fn for_export(&self) -> WideExportGroup<'_> {
        WideExportGroup {
            channels: self.channels.clone(),
            labels: &self.labels,
            positioned: self.positioned,
        }
    }
}

/// Which of `groups` a lane `width` channels wide shows: the one with the id `asked`, or else
/// the first, of those that fit it. `None` when none does. Such a lane shows all its channels
/// by their numbers.
pub fn shown_index(groups: &[LaneGroup], asked: Option<&str>, width: usize) -> Option<usize> {
    let fitting = || (0..groups.len()).filter(|&index| groups[index].fits(width));
    fitting()
        .find(|&index| asked == Some(groups[index].id.as_str()))
        .or_else(|| fitting().next())
}

/// Which of `groups` the L/R pair of a lane `width` channels wide is made from: the first that
/// holds speakers, of those that fit it. `None` when none does. The pair is then made from
/// every channel.
pub fn pair_index(groups: &[LaneGroup], width: usize) -> Option<usize> {
    groups
        .iter()
        .position(|group| !group.positioned && group.fits(width))
}

/// The group that [`shown_index`] finds, or every channel by its number.
pub fn group_on_show<'a>(
    groups: &'a [LaneGroup],
    asked: Option<&str>,
    width: usize,
) -> Cow<'a, LaneGroup> {
    group_or_every_channel(groups, shown_index(groups, asked, width), width)
}

/// The group that [`pair_index`] finds, or every channel by its number.
pub fn group_of_pair(groups: &[LaneGroup], width: usize) -> Cow<'_, LaneGroup> {
    group_or_every_channel(groups, pair_index(groups, width), width)
}

fn group_or_every_channel(
    groups: &[LaneGroup],
    index: Option<usize>,
    width: usize,
) -> Cow<'_, LaneGroup> {
    index.map_or_else(
        || Cow::Owned(LaneGroup::numbered("", "", width)),
        |index| Cow::Borrowed(&groups[index]),
    )
}

/// One row of a lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaneRow {
    /// The lane in one row, or a lane that is chosen whole, whatever rows it shows.
    Whole,
    /// A channel, or a side of a stereo lane, counted from the first.
    Channel(usize),
    /// A side of the L/R pair above the channels of a lane wider than stereo. Either stands for
    /// both.
    Pair,
}

/// The rows chosen of one lane. By default that is the whole lane.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowChoice {
    /// In order and each once. `None` is the whole lane.
    channels: Option<Vec<usize>>,
    pair: bool,
}

impl RowChoice {
    /// What `rows` of one lane choose, or `None` when there are none, which leaves it out.
    pub fn of(rows: impl IntoIterator<Item = LaneRow>) -> Option<Self> {
        let mut rows = rows.into_iter().peekable();
        rows.peek()?;
        let mut channels = Vec::new();
        let mut pair = false;
        for row in rows {
            match row {
                LaneRow::Whole => return Some(Self::default()),
                LaneRow::Channel(channel) => channels.push(channel),
                LaneRow::Pair => pair = true,
            }
        }
        channels.sort_unstable();
        channels.dedup();
        Some(Self {
            channels: Some(channels),
            pair,
        })
    }

    /// Whether these can be rows of a lane `width` channels wide.
    pub fn fits(&self, width: usize) -> bool {
        if width <= 2 {
            self.side(width).is_some()
        } else {
            self.channels(width).is_some()
        }
    }

    /// The side of a mono or stereo lane that is chosen alone, or `Some(None)` for all of it.
    /// `None` when these are not rows of such a lane.
    fn side(&self, width: usize) -> Option<Option<usize>> {
        match self.channels.as_deref() {
            None => Some(None),
            Some(_) if self.pair => None,
            Some([0]) if width == 1 => Some(None),
            Some([0, 1]) if width == 2 => Some(None),
            Some(&[side]) if side < width => Some(Some(side)),
            Some(_) => None,
        }
    }

    /// The channels chosen of a lane wider than stereo, or `Some(None)` for the whole lane.
    /// `None` when these are not rows of such a lane.
    fn channels(&self, width: usize) -> Option<Option<&[usize]>> {
        match self.channels.as_deref() {
            None => Some(None),
            Some([]) if !self.pair => None,
            Some(channels) if channels.iter().any(|&channel| channel >= width) => None,
            Some(channels) => Some(Some(channels)),
        }
    }
}

/// One lane of a recording, as a clip takes it.
pub struct ClipLane<'a> {
    /// Its place among the lanes, 0 for A, which gives its files their letter.
    pub lane: usize,
    /// What its source is called in file names.
    pub name: &'a str,
    pub track: &'a FrozenTrack,
    pub route: ChannelRoute,
    /// The groups of a lane wider than stereo. Without any, its channels go by their numbers.
    pub groups: &'a [LaneGroup],
    /// The id of the group on show.
    pub shown: Option<&'a str>,
    /// The rows chosen, or `None` to leave the lane out.
    pub rows: Option<RowChoice>,
    /// Whether the lane hides the rows of silent channels. A whole lane then writes the
    /// channels that it shows, and the pair.
    pub hides_silent: bool,
    /// The positions frozen with its audio.
    pub positions: Option<&'a FrozenPositionTrack>,
}

/// One thing that a preview plays: a mono or stereo lane, or channels of one group of a wider
/// one.
#[derive(Clone, Debug, PartialEq)]
pub struct HeardRows {
    /// The place of the lane in [`Clip::lanes`].
    pub lane: usize,
    /// The group of the channels. `None` for a mono or stereo lane.
    pub group: Option<PairGroup>,
    /// The channels, or `None` for the whole group, or the whole mono or stereo lane.
    pub channels: Option<Vec<usize>>,
    /// Whether the positions held with them move them: in all but an L/R pair in stereo.
    pub moves: bool,
}

/// What one lane of a clip writes. There is one for each lane while the clip is written.
#[allow(clippy::large_enum_variant)]
enum LaneFiles<'a> {
    /// One file of a mono or stereo lane, as its route says.
    Whole,
    /// One mono file of this side of a stereo lane.
    Side(usize),
    /// Files of a lane wider than stereo.
    Wide {
        /// `None` for every channel of `named_by`.
        channels: Option<Vec<usize>>,
        pair: bool,
        /// The group that names the channels, and whose objects may move.
        named_by: Cow<'a, LaneGroup>,
        /// The group the pair is made from.
        speakers: Option<Cow<'a, LaneGroup>>,
    },
}

impl ClipLane<'_> {
    /// What a preview plays of this lane, which is at `place` in the clip.
    fn heard(&self, place: usize, pair_binaural: bool) -> Option<Vec<HeardRows>> {
        let Some(rows) = &self.rows else {
            return Some(Vec::new());
        };
        let width = self.track.channels();
        if width <= 2 {
            return Some(vec![HeardRows {
                lane: place,
                group: None,
                channels: rows.side(width)?.map(|side| vec![side]),
                moves: false,
            }]);
        }
        let part = |group: &LaneGroup, channels: Option<Vec<usize>>, moves: bool| {
            Some(HeardRows {
                lane: place,
                group: Some(group.pair()?),
                channels,
                moves,
            })
        };
        let speakers = group_of_pair(self.groups, width);
        let mut parts = Vec::new();
        let Some(chosen) = rows.channels(width)? else {
            // The pair too, unless it is made from the channels on show.
            let shown = group_on_show(self.groups, self.shown, width);
            let mut on_show = shown.channels.clone();
            if !on_show.any(|channel| speakers.channels.contains(&channel)) {
                parts.push(part(&speakers, None, pair_binaural)?);
            }
            parts.push(part(&shown, None, true)?);
            return Some(parts);
        };
        let mut left = chosen.to_vec();
        if rows.pair {
            // The pair sounds all the channels it is made from, those chosen with it too.
            left.retain(|channel| !speakers.channels.contains(channel));
            parts.push(part(&speakers, None, pair_binaural)?);
        }
        let every_channel = LaneGroup::numbered("", "", width);
        let fitting = self.groups.iter().filter(|group| group.fits(width));
        for group in fitting.chain([&every_channel]) {
            let (held, rest): (Vec<_>, Vec<_>) = left
                .into_iter()
                .partition(|channel| group.channels.contains(channel));
            left = rest;
            if !held.is_empty() {
                parts.push(part(group, Some(held), true)?);
            }
        }
        Some(parts)
    }

    /// What this lane writes with `rows` chosen. A lane that hides silent rows reads its audio
    /// for this.
    fn files(&self, rows: &RowChoice) -> Option<LaneFiles<'_>> {
        let width = self.track.channels();
        if width <= 2 {
            return Some(rows.side(width)?.map_or(LaneFiles::Whole, LaneFiles::Side));
        }
        let shown = group_on_show(self.groups, self.shown, width);
        let (channels, pair, named_by) = match rows.channels(width)? {
            None => {
                let channels = self
                    .hides_silent
                    .then(|| shown.visible_channels(Some(self.track.active_channels())));
                (channels, true, shown)
            }
            Some(chosen) => {
                // The group of the channels names them, whatever is on show: the objects when
                // any of them is one, or else the speakers.
                let holding = |positioned: bool| {
                    self.groups.iter().find(|group| {
                        group.positioned == positioned
                            && group.fits(width)
                            && group.holds_any(chosen)
                    })
                };
                let named_by = holding(true)
                    .or_else(|| holding(false))
                    .map_or(shown, Cow::Borrowed);
                (Some(chosen.to_vec()), rows.pair, named_by)
            }
        };
        let speakers = match pair_index(self.groups, width) {
            Some(index) => Some(Cow::Borrowed(&self.groups[index])),
            // A lane of objects only makes its pair from every channel.
            None => pair.then(|| Cow::Owned(LaneGroup::numbered("", "", width))),
        };
        Some(LaneFiles::Wide {
            channels,
            pair,
            named_by,
            speakers,
        })
    }

    /// `frames` of the timeline, counted from the first that this lane holds.
    fn held(&self, frames: &Range<u64>) -> Option<Range<usize>> {
        let held = self.track.frame_range();
        if frames.is_empty() || frames.start < held.start || frames.end > held.end {
            return None;
        }
        let place = |frame: u64| usize::try_from(frame - held.start).ok();
        Some(place(frames.start)?..place(frames.end)?)
    }
}

/// Rows of a frozen recording, to play or to write.
pub struct Clip<'a> {
    /// Every lane of the recording. Those left out are here too, for the files of one lane of
    /// several say which it is.
    pub lanes: Vec<ClipLane<'a>>,
    /// On the timeline of the retained audio.
    pub frames: Range<u64>,
    pub fades: Fades,
    /// Whether stereo lanes are mixed to mono.
    pub force_mono: bool,
    /// Whether the L/R pair of a lane wider than stereo is binaural.
    pub pair_binaural: bool,
}

/// The files that a clip wrote.
#[derive(Debug, Default)]
pub struct ClipFiles {
    /// In order of their lanes, with the positions of its objects after the WAVs of a lane.
    pub paths: Vec<PathBuf>,
    /// By path: the lane it is of, as [`ClipLane::lane`] counts.
    pub lanes: Vec<usize>,
    /// Whether objects without a position were written in mono.
    pub objects_in_mono: bool,
}

impl Clip<'_> {
    /// What [`Self::preview`] plays, lane by lane. `None` when that is nothing, or when the
    /// rows are not rows of these lanes.
    pub fn heard(&self) -> Option<Vec<HeardRows>> {
        let mut heard = Vec::new();
        for (place, lane) in self.lanes.iter().enumerate() {
            heard.extend(lane.heard(place, self.pair_binaural)?);
        }
        (!heard.is_empty()).then_some(heard)
    }

    /// Plays the rows as they sound when they are written. A mono or stereo lane goes where
    /// its route puts it. The L/R pair of a wider lane plays all the speakers, and any other row
    /// its own channel. A lane chosen whole plays the pair and the group on show, which are one
    /// when the pair is made from that group. Channels sound from their speakers, and objects
    /// from their positions, in binaural.
    ///
    /// `None` when there is nothing to play or the lanes do not hold it.
    pub fn preview(&self) -> Option<Preview> {
        let heard = self.heard()?;
        let lanes: Vec<PreviewLane<'_>> = heard
            .iter()
            .map(|part| PreviewLane {
                track: self.lanes[part.lane].track,
                route: self.lanes[part.lane].route,
                group: part.group.as_ref(),
                selected: part.channels.as_deref(),
            })
            .collect();
        let positions: Vec<Option<&FrozenPositionTrack>> = heard
            .iter()
            .map(|part| self.lanes[part.lane].positions.filter(|_| part.moves))
            .collect();
        let wide = lanes.iter().find(|lane| lane.group.is_some());
        let model = match wide.filter(|_| self.pair_binaural) {
            Some(lane) => Some(HeadModel::shared(lane.track.sample_rate()).ok()?),
            None => None,
        };
        Preview::with_lane_positions(
            &lanes,
            self.frames.clone(),
            model,
            self.force_mono,
            self.fades,
            &positions,
        )
    }

    /// Writes the rows below `output`, lane by lane. When a file cannot be written, none of
    /// them stays.
    ///
    /// A mono or stereo lane writes one file as its route says, and one side of a stereo lane a
    /// mono file. A wider lane that is chosen whole writes the group on show as `wide_mode`
    /// says, and its L/R pair. Otherwise it writes the channels chosen, and the pair if that is
    /// chosen too.
    pub fn write(
        &self,
        output: &Path,
        profile: WavExportProfile,
        wide_mode: WideExportMode,
    ) -> io::Result<ClipFiles> {
        self.write_taken_at(LocalTime::now(), output, profile, wide_mode)
    }

    /// One time stands in all names. The next lane may be written seconds after a wide one.
    fn write_taken_at(
        &self,
        taken: LocalTime,
        output: &Path,
        profile: WavExportProfile,
        wide_mode: WideExportMode,
    ) -> io::Result<ClipFiles> {
        let mut chosen = Vec::new();
        for lane in &self.lanes {
            let Some(rows) = &lane.rows else {
                continue;
            };
            let frames = lane
                .held(&self.frames)
                .ok_or_else(|| refused("The selected audio is unavailable."))?;
            let files = lane
                .files(rows)
                .ok_or_else(|| refused("The selected rows do not match this capture"))?;
            let letter = match self.lanes.len() {
                0 | 1 => None,
                _ => Lane::from_index(lane.lane),
            };
            let label = TakeLabel::new(lane.name, letter).taken_at(taken);
            chosen.push((lane, files, frames, label));
        }
        if !(1..=MAX_LANES).contains(&chosen.len()) {
            return Err(refused("Invalid capture lanes"));
        }
        let narrow =
            |tracks: &[&FrozenTrack], frames, routes: &[ChannelRoute], labels: &[TakeLabel]| {
                export_routed_track_refs(
                    output,
                    tracks,
                    frames,
                    profile,
                    routes,
                    self.force_mono,
                    // The desktop apps capture system audio and know no tempo.
                    None,
                    self.fades,
                    labels,
                )
            };
        if chosen
            .iter()
            .all(|(_, files, ..)| matches!(files, LaneFiles::Whole))
        {
            // Together, so that they get one take name, also when the first is taken already.
            let tracks: Vec<_> = chosen.iter().map(|(lane, ..)| lane.track).collect();
            let routes: Vec<_> = chosen.iter().map(|(lane, ..)| lane.route).collect();
            let labels: Vec<_> = chosen.iter().map(|(.., label)| label.clone()).collect();
            return Ok(ClipFiles {
                paths: narrow(&tracks, chosen[0].2.clone(), &routes, &labels)?,
                lanes: chosen.iter().map(|(lane, ..)| lane.lane).collect(),
                objects_in_mono: false,
            });
        }
        let mut written = ClipFiles::default();
        for (lane, files, frames, label) in &chosen {
            let paths = match files {
                LaneFiles::Whole => narrow(
                    &[lane.track],
                    frames.clone(),
                    &[lane.route],
                    std::slice::from_ref(label),
                ),
                LaneFiles::Side(side) => export_channel_range_with_profile(
                    output,
                    lane.track,
                    frames.clone(),
                    *side..side + 1,
                    &[],
                    profile,
                    ChannelExportMode::Multichannel,
                    self.fades,
                    label,
                ),
                LaneFiles::Wide {
                    channels,
                    pair,
                    named_by,
                    speakers,
                } => export_wide_track(
                    output,
                    lane.track,
                    frames.clone(),
                    self.fades,
                    profile,
                    label,
                    None,
                    Some(&named_by.for_export()),
                    wide_mode,
                    &WideRowExport {
                        channels: channels.as_deref(),
                        pair: *pair,
                        pair_binaural: self.pair_binaural,
                        bed: speakers.as_ref().map(|group| group.for_export()).as_ref(),
                        positions: lane.positions,
                    },
                )
                .map(|result| {
                    written.objects_in_mono |= result.objects_in_mono;
                    result.paths
                }),
            };
            match paths {
                Ok(paths) => {
                    written
                        .lanes
                        .extend(std::iter::repeat_n(lane.lane, paths.len()));
                    written.paths.extend(paths);
                }
                Err(error) => {
                    written.remove();
                    return Err(error);
                }
            }
        }
        Ok(written)
    }
}

impl ClipFiles {
    /// Takes the files away again.
    pub fn remove(self) {
        for path in self.paths {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn refused(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Position, PositionKey, PositionTrack};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn group(id: &str, positioned: bool, channels: Range<usize>, labels: &[&str]) -> LaneGroup {
        LaneGroup {
            id: id.into(),
            label: id.to_uppercase(),
            channels,
            labels: labels.iter().map(|&label| label.to_owned()).collect(),
            positioned,
        }
    }

    fn speakers() -> LaneGroup {
        group("speakers", false, 0..3, &["FL", "FC", "FR"])
    }

    fn objects() -> LaneGroup {
        group("objects", true, 3..5, &["Object 1", "Object 2"])
    }

    /// Frames 100 to 300, in which channel `n` holds `(n + 1) / 16`.
    fn track(width: usize) -> FrozenTrack {
        let frame: Vec<f32> = (1..=width).map(|n| n as f32 / 16.0).collect();
        FrozenTrack::from_interleaved(48_000, width, 100, &frame.repeat(200)).unwrap()
    }

    /// Object 1 goes from the left to the right. Object 2 has no position.
    fn moving() -> FrozenPositionTrack {
        let mut positions = PositionTrack::new();
        for (frame, x) in [(0, -1.0), (400, 1.0)] {
            let position = Position {
                x,
                y: 0.5,
                z: 0.0,
                size: 0.0,
                gain: 1.0,
            };
            positions.insert(3, PositionKey { frame, position });
        }
        positions.freeze()
    }

    fn lane<'a>(track: &'a FrozenTrack, groups: &'a [LaneGroup]) -> ClipLane<'a> {
        ClipLane {
            lane: 0,
            name: "Tone",
            track,
            route: ChannelRoute::Merged,
            groups,
            shown: None,
            rows: Some(RowChoice::default()),
            hides_silent: false,
            positions: None,
        }
    }

    fn clip(lanes: Vec<ClipLane<'_>>) -> Clip<'_> {
        Clip {
            lanes,
            frames: 110..290,
            fades: Fades::NONE,
            force_mono: false,
            pair_binaural: false,
        }
    }

    use LaneRow::{Channel, Pair, Whole};

    fn rows(rows: &[LaneRow]) -> Option<RowChoice> {
        RowChoice::of(rows.iter().copied())
    }

    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let name = format!("backtracking-rows-{}-{nonce}", std::process::id());
            Self(std::env::temp_dir().join(name))
        }

        fn count(&self) -> usize {
            std::fs::read_dir(&self.0).map_or(0, |files| files.count())
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The channels of a WAV and its samples.
    fn read(path: &Path) -> (usize, Vec<f32>) {
        let wav = std::fs::read(path).unwrap();
        let data = wav.windows(4).position(|tag| tag == b"data").unwrap() + 8;
        let samples = wav[data..]
            .chunks_exact(4)
            .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
            .collect();
        (usize::from(wav[22]), samples)
    }

    /// What `clip` writes in `mode`: the end of each name, from the length of the take on, its
    /// channels and its first frame.
    fn written(clip: &Clip<'_>, mode: WideExportMode) -> Vec<(String, usize, Vec<f32>)> {
        let folder = Folder::new();
        let files = clip
            .write(&folder.0, WavExportProfile::default(), mode)
            .unwrap();
        assert_eq!(files.paths.len(), folder.count());
        assert_eq!(files.paths.len(), files.lanes.len());
        files
            .paths
            .iter()
            .map(|path| {
                let name = path.file_name().unwrap().to_str().unwrap();
                assert!(crate::is_export_file_name(name), "{name}");
                let end = name[name.find("_0.0s").unwrap() + 5..].to_owned();
                if end.ends_with(".json") {
                    return (end, 0, Vec::new());
                }
                let (channels, samples) = read(path);
                assert_eq!(samples.len(), channels * 180);
                (end, channels, samples[..channels].to_vec())
            })
            .collect()
    }

    fn ends(clip: &Clip<'_>, mode: WideExportMode) -> Vec<String> {
        written(clip, mode).into_iter().map(|file| file.0).collect()
    }

    fn played(clip: &Clip<'_>) -> Option<Vec<f32>> {
        let preview = clip.preview()?;
        let mut samples = vec![0.0; 2 * 180];
        assert_eq!(preview.render_interleaved(&mut samples, 2), 180);
        Some(samples)
    }

    fn close(left: &[f32], right: &[f32]) -> bool {
        left.len() == right.len()
            && left
                .iter()
                .zip(right)
                .all(|(left, right)| (left - right).abs() < 1e-6)
    }

    #[test]
    fn a_lane_shows_the_group_asked_for_or_the_first_of_those_that_fit_it() {
        let groups = [speakers(), objects()];
        assert_eq!(shown_index(&groups, Some("objects"), 5), Some(1));
        assert_eq!(shown_index(&groups, Some("gone"), 5), Some(0));
        assert_eq!(shown_index(&groups, None, 5), Some(0));
        // A lane without the channels of the objects.
        assert_eq!(shown_index(&groups, Some("objects"), 4), Some(0));
        assert_eq!(shown_index(&groups[1..], Some("objects"), 4), None);
        // A group must have channels, and a name for each.
        let odd = [
            group("empty", false, 0..0, &[]),
            group("unnamed", false, 0..3, &["FL"]),
            group("good", false, 3..5, &["L", "R"]),
        ];
        assert_eq!(shown_index(&odd, Some("empty"), 5), Some(2));
        assert_eq!(pair_index(&odd, 5), Some(2));
        // The pair is made from speakers, wherever they are.
        assert_eq!(pair_index(&groups, 5), Some(0));
        assert_eq!(pair_index(&[objects(), speakers()], 5), Some(1));
        assert_eq!(pair_index(&[objects()], 5), None);
        assert_eq!(*group_of_pair(&groups, 5), speakers());
        assert_eq!(*group_on_show(&groups, Some("objects"), 5), objects());
        // Without a group a lane has its channels by number.
        for every in [group_on_show(&[], None, 4), group_of_pair(&[objects()], 4)] {
            assert_eq!(every.channels, 0..4);
            assert_eq!(every.labels[3], "Channel 4");
            assert!(!every.positioned);
        }
        // A pair is made from up to 64 channels.
        assert!(group_of_pair(&[], 64).pair().is_some());
        assert!(group_of_pair(&[], 65).pair().is_none());
    }

    #[test]
    fn rows_of_silent_channels_hide_and_front_left_and_right_alone_need_none() {
        const NONE: [usize; 0] = [];
        let surround = group(
            "",
            false,
            0..8,
            &["FL", "FR", "FC", "LFE", "Lb", "Rb", "Ls", "Rs"],
        );
        let every: Vec<usize> = (0..8).collect();
        assert_eq!(surround.visible_channels(None), every);
        for only_the_pair in [0, 0b01, 0b11, 1 << 40] {
            assert_eq!(surround.visible_channels(Some(only_the_pair)), NONE);
        }
        assert_eq!(surround.visible_channels(Some(0xff)), every);
        assert_eq!(surround.visible_channels(Some(0b101)), [0, 2]);
        assert_eq!(surround.visible_channels(Some(0b1000)), [3]);
        assert_eq!(surround.visible_channels(Some(0b1100_0011)), [0, 1, 6, 7]);
        // Channels with numbers have no front left and right.
        let numbered = LaneGroup::numbered("", "", 3);
        assert_eq!(numbered.visible_channels(Some(0b11)), [0, 1]);
        // The bits count from the first channel of the lane, not of the group.
        assert_eq!(objects().visible_channels(Some(1 << 4)), [4]);
        assert_eq!(objects().visible_channels(Some(0b11)), NONE);
    }

    #[test]
    fn chosen_rows_are_channels_and_the_pair_or_the_whole_lane() {
        assert_eq!(rows(&[]), None);
        assert_eq!(rows(&[Whole]), Some(RowChoice::default()));
        assert_eq!(rows(&[Channel(1), Pair, Whole]), Some(RowChoice::default()));
        let choice = rows(&[Pair, Channel(4), Pair, Channel(2), Channel(4)]).unwrap();
        assert_eq!((&choice.channels, choice.pair), (&Some(vec![2, 4]), true));
        // Only a lane wider than stereo has a pair, and none has more channels than it is wide.
        let fits = |choice: &RowChoice| [1, 2, 5].map(|width| choice.fits(width));
        assert_eq!(fits(&choice), [false, false, true]);
        assert_eq!(fits(&RowChoice::default()), [true; 3]);
        assert_eq!(fits(&rows(&[Channel(1)]).unwrap()), [false, true, true]);
        assert_eq!(fits(&rows(&[Channel(5)]).unwrap()), [false; 3]);
        let pair = rows(&[Pair]).unwrap();
        assert_eq!(fits(&pair), [false, false, true]);
        assert_eq!((pair.channels, pair.pair), (Some(vec![]), true));
    }

    #[test]
    fn a_preview_plays_the_rows_chosen_and_nothing_else() {
        let (wide, stereo) = (track(5), track(2));
        let groups = [speakers(), objects()];
        let heard = |wide_rows, shown, stereo_rows| {
            let clip = clip(vec![
                ClipLane {
                    rows: wide_rows,
                    shown,
                    ..lane(&wide, &groups)
                },
                ClipLane {
                    lane: 1,
                    rows: stereo_rows,
                    ..lane(&stereo, &[])
                },
            ]);
            let heard = clip.heard();
            // All that is heard can be played.
            assert_eq!(heard.is_some(), clip.preview().is_some());
            heard
        };
        let part = |group: LaneGroup, channels: Option<Vec<usize>>| HeardRows {
            lane: 0,
            group: group.pair(),
            channels,
            moves: true,
        };
        let pair = || HeardRows {
            moves: false,
            ..part(speakers(), None)
        };
        let side = |channels| HeardRows {
            lane: 1,
            group: None,
            channels,
            moves: false,
        };
        // A whole lane plays the group on show, and its pair when that is made from another.
        assert_eq!(
            heard(rows(&[Whole]), None, rows(&[Whole])).unwrap(),
            [part(speakers(), None), side(None)]
        );
        assert_eq!(
            heard(rows(&[Whole]), Some("objects"), None).unwrap(),
            [pair(), part(objects(), None)]
        );
        // Channels play from their own group, whatever is on show.
        for shown in [None, Some("objects")] {
            assert_eq!(
                heard(rows(&[Channel(2), Channel(0)]), shown, None).unwrap(),
                [part(speakers(), Some(vec![0, 2]))]
            );
            assert_eq!(
                heard(rows(&[Channel(4)]), shown, None).unwrap(),
                [part(objects(), Some(vec![4]))]
            );
        }
        assert_eq!(
            heard(rows(&[Channel(2), Channel(3)]), None, None).unwrap(),
            [
                part(speakers(), Some(vec![2])),
                part(objects(), Some(vec![3]))
            ]
        );
        // The pair is every speaker, so a speaker chosen with it does not sound twice. An
        // object is not in it.
        assert_eq!(
            heard(rows(&[Pair]), Some("objects"), None).unwrap(),
            [pair()]
        );
        assert_eq!(
            heard(rows(&[Pair, Channel(1), Channel(3)]), Some("objects"), None).unwrap(),
            [pair(), part(objects(), Some(vec![3]))]
        );
        // One side of a stereo lane, or both.
        assert_eq!(
            heard(None, None, rows(&[Channel(1)])).unwrap(),
            [side(Some(vec![1]))]
        );
        assert_eq!(
            heard(None, None, rows(&[Channel(1), Channel(0)])).unwrap(),
            [side(None)]
        );
        // Nothing, or rows that these lanes do not have.
        assert_eq!(heard(None, None, None), None);
        assert_eq!(heard(rows(&[Channel(5)]), None, None), None);
        assert_eq!(heard(None, None, rows(&[Channel(2)])), None);
        assert_eq!(heard(None, None, rows(&[Pair])), None);
    }

    #[test]
    fn channels_without_a_group_play_by_their_numbers() {
        let wide = track(5);
        let play = |groups: &[LaneGroup], chosen: &[LaneRow]| {
            let clip = clip(vec![ClipLane {
                rows: rows(chosen),
                ..lane(&wide, groups)
            }]);
            clip.heard().unwrap()
        };
        let every = LaneGroup::numbered("", "", 5).pair();
        for (chosen, channels) in [
            (&[Channel(1), Channel(4)][..], Some(vec![1, 4])),
            (&[Pair], None),
            (&[Whole], None),
        ] {
            let heard = play(&[], chosen);
            assert_eq!(heard.len(), 1, "{chosen:?}");
            assert_eq!((&heard[0].group, &heard[0].channels), (&every, &channels));
        }
        // A channel after the last group.
        let heard = play(&[speakers()], &[Channel(0), Channel(4)]);
        assert_eq!(heard[0].group, speakers().pair());
        assert_eq!(
            (&heard[1].group, &heard[1].channels),
            (&every, &Some(vec![4]))
        );
        // The pair of a lane of objects only is made from all of them.
        assert_eq!(play(&[objects()], &[Pair, Channel(3)]).len(), 1);
        let heard = play(&[objects()], &[Whole]);
        assert_eq!(heard.len(), 1);
        assert_eq!((&heard[0].group, heard[0].moves), (&objects().pair(), true));
    }

    #[test]
    fn a_whole_lane_sounds_as_all_its_files_together() {
        let wide = track(4);
        let groups = [speakers(), group("objects", true, 3..4, &["Object 1"])];
        let positions = moving();
        for (shown, pair_binaural, count) in [
            ("objects", false, 2),
            ("objects", true, 2),
            // The files of the speakers and their pair hold the same sound twice.
            ("speakers", false, 1),
            ("speakers", true, 1),
        ] {
            let clip = Clip {
                pair_binaural,
                ..clip(vec![ClipLane {
                    shown: Some(shown),
                    positions: Some(&positions),
                    ..lane(&wide, &groups)
                }])
            };
            let folder = Folder::new();
            let profile = WavExportProfile::default();
            let files = clip
                .write(&folder.0, profile, WideExportMode::BinauralFiles)
                .unwrap();
            let wavs: Vec<_> = files
                .paths
                .iter()
                .filter(|path| path.extension().is_some_and(|kind| kind == "wav"))
                .collect();
            let mut sum = vec![0.0; 360];
            for path in &wavs[wavs.len() - count..] {
                let (channels, samples) = read(path);
                assert_eq!((channels, samples.len()), (2, 360));
                for (sum, sample) in sum.iter_mut().zip(samples) {
                    *sum += sample;
                }
            }
            assert!(close(&sum, &played(&clip).unwrap()), "{shown} {wavs:?}");
        }
    }

    #[test]
    fn every_lane_of_a_full_capture_plays_its_pair_and_its_objects() {
        let wide = track(5);
        let groups = [speakers(), objects()];
        let clip = clip(
            (0..MAX_LANES)
                .map(|place| ClipLane {
                    lane: place,
                    shown: Some("objects"),
                    ..lane(&wide, &groups)
                })
                .collect(),
        );
        assert_eq!(clip.heard().unwrap().len(), 2 * MAX_LANES);
        assert!(clip.preview().is_some());
    }

    #[test]
    fn lanes_play_together_as_each_plays_alone() {
        let (wide, stereo, mono) = (track(5), track(2), track(1));
        let groups = [speakers(), objects()];
        let positions = moving();
        let lanes = |chosen: [bool; 4]| {
            let mut lanes = vec![
                lane(&stereo, &[]),
                lane(&wide, &groups),
                ClipLane {
                    route: ChannelRoute::Right,
                    ..lane(&mono, &[])
                },
                ClipLane {
                    shown: Some("objects"),
                    positions: Some(&positions),
                    ..lane(&wide, &groups)
                },
            ];
            for (lane, chosen) in lanes.iter_mut().zip(chosen) {
                if !chosen {
                    lane.rows = None;
                }
            }
            clip(lanes)
        };
        let alone =
            |place: usize| played(&lanes([0, 1, 2, 3].map(|other| other == place))).unwrap();
        let sum = |places: &[usize]| {
            places.iter().fold(vec![0.0; 360], |mut sum, &place| {
                for (sum, sample) in sum.iter_mut().zip(alone(place)) {
                    *sum += sample;
                }
                sum
            })
        };
        // Those next to each other or not.
        for places in [&[0, 1][..], &[0, 2], &[1, 3], &[0, 1, 2, 3]] {
            let chosen = [0, 1, 2, 3].map(|place| places.contains(&place));
            let together = played(&lanes(chosen)).unwrap();
            assert!(close(&together, &sum(places)), "{places:?}");
        }
        // Objects that move are binaural. The speakers of another lane stay as they are set.
        let folded = |gain: [f32; 2]| gain.repeat(180);
        let weights = crate::spatial::stereo_weights(&["FL", "FC", "FR"]);
        let fold = |side: usize| {
            (1..=3)
                .map(|n| n as f32 / 16.0 * weights[n - 1][side])
                .sum::<f32>()
        };
        assert!(close(&alone(1), &folded([fold(0), fold(1)])));
        assert!(close(&alone(2), &folded([0.0, 1.0 / 16.0])));
        let mut binaural = lanes([false, true, false, false]);
        binaural.pair_binaural = true;
        assert!(!close(&alone(1), &played(&binaural).unwrap()));
    }

    #[test]
    fn a_preview_sounds_as_the_files_do() {
        let (wide, stereo) = (track(5), track(2));
        let groups = [speakers(), objects()];
        // An add-on can send no speakers, and can stop calling channels objects while the
        // positions that it sent are still held.
        let objects_only = [group(
            "objects",
            true,
            0..5,
            &["A", "B", "C", "Object 1", "E"],
        )];
        let mut once_objects = groups.clone();
        once_objects[1].positioned = false;
        let positions = moving();
        for (groups, chosen, pair_binaural, end) in [
            (&groups[..], &[Pair][..], false, "-Stereo.wav"),
            (&groups, &[Pair], true, "-Binaural.wav"),
            (&groups, &[Channel(1)], true, "-Ch02_FC_binaural.wav"),
            (&groups, &[Channel(3)], false, "-Ch04_Object 1_binaural.wav"),
            (&objects_only, &[Pair], false, "-Stereo.wav"),
            (&objects_only, &[Pair], true, "-Binaural.wav"),
            (
                &once_objects,
                &[Channel(3)],
                false,
                "-Ch04_Object 1_binaural.wav",
            ),
        ] {
            let clip = Clip {
                pair_binaural,
                fades: Fades::new(20, 30),
                ..clip(vec![ClipLane {
                    rows: rows(chosen),
                    positions: Some(&positions),
                    ..lane(&wide, groups)
                }])
            };
            let folder = Folder::new();
            let files = clip
                .write(
                    &folder.0,
                    WavExportProfile::default(),
                    WideExportMode::BinauralFiles,
                )
                .unwrap();
            let (channels, samples) = read(&files.paths[0]);
            assert!(files.paths[0].to_str().unwrap().ends_with(end), "{files:?}");
            assert_eq!(channels, 2);
            assert!(close(&samples, &played(&clip).unwrap()), "{end}");
            // It fades in and out.
            assert_eq!((samples[0], samples[359]), (0.0, 0.0));
            assert!(samples[180] > 0.0);
        }
        for (route, width) in [
            (ChannelRoute::Merged, 2),
            (ChannelRoute::Left, 1),
            (ChannelRoute::Side, 1),
        ] {
            let mono = track(1);
            let source = if width == 2 { &stereo } else { &mono };
            let clip = clip(vec![ClipLane {
                route,
                ..lane(source, &[])
            }]);
            let files = written(&clip, WideExportMode::BinauralFiles);
            assert_eq!(files[0].2, played(&clip).unwrap()[..2], "{route:?}");
        }
    }

    #[test]
    fn a_whole_lane_writes_the_group_on_show_and_its_pair() {
        let wide = track(5);
        let groups = [speakers(), objects()];
        let positions = moving();
        let whole = |shown| {
            clip(vec![ClipLane {
                shown,
                positions: Some(&positions),
                ..lane(&wide, &groups)
            }])
        };
        assert_eq!(
            ends(&whole(None), WideExportMode::MonoFiles),
            [
                "-Ch01_FL.wav",
                "-Ch02_FC.wav",
                "-Ch03_FR.wav",
                "-Stereo.wav"
            ]
        );
        let files = written(&whole(None), WideExportMode::Multichannel);
        assert_eq!(files[0], (".wav".into(), 3, vec![0.0625, 0.125, 0.1875]));
        assert_eq!(files[1].0, "-Stereo.wav");
        // The pair of the speakers, whatever is on show. Object 2 has no position, so it is
        // written in mono.
        let folder = Folder::new();
        let result = whole(Some("objects"))
            .write(
                &folder.0,
                WavExportProfile::default(),
                WideExportMode::BinauralFiles,
            )
            .unwrap();
        assert!(result.objects_in_mono);
        let ends = ends(&whole(Some("objects")), WideExportMode::BinauralFiles);
        assert_eq!(
            ends,
            [
                "-Ch04_Object 1_binaural.wav",
                "-Ch05_Object 2.wav",
                "-Stereo.wav",
                "-Positions.json"
            ]
        );
        let stereo = |clip: &Clip<'_>| {
            let files = written(clip, WideExportMode::MonoFiles);
            files
                .into_iter()
                .find(|file| file.0 == "-Stereo.wav")
                .unwrap()
        };
        assert_eq!(stereo(&whole(Some("objects"))), stereo(&whole(None)));
        // A lane of objects only makes its pair from every channel.
        let only = [group("objects", true, 0..5, &["1", "2", "3", "4", "5"])];
        let files = written(&clip(vec![lane(&wide, &only)]), WideExportMode::MonoFiles);
        assert_eq!(files.len(), 6);
        assert_eq!((files[0].0.as_str(), files[5].1), ("-Ch01_1.wav", 2));
        let every = clip(vec![lane(&wide, &[])]);
        assert_eq!(files[5], stereo(&every));
    }

    #[test]
    fn chosen_rows_write_their_channels_named_by_their_own_group() {
        let (wide, stereo) = (track(5), track(2));
        let groups = [speakers(), objects()];
        for shown in [None, Some("objects")] {
            let ends = |chosen: &[LaneRow]| {
                let clip = clip(vec![ClipLane {
                    shown,
                    rows: rows(chosen),
                    ..lane(&wide, &groups)
                }]);
                ends(&clip, WideExportMode::MonoFiles)
            };
            assert_eq!(ends(&[Channel(1)]), ["-Ch02_FC.wav"]);
            assert_eq!(ends(&[Pair]), ["-Stereo.wav"]);
            assert_eq!(
                ends(&[Channel(4), Pair, Channel(0)]),
                ["-Ch01_FL.wav", "-Ch05_Object 2.wav", "-Stereo.wav"]
            );
        }
        // One side of a stereo lane is a mono file, and both are the lane.
        let sides = |chosen: &[LaneRow]| {
            let clip = clip(vec![ClipLane {
                rows: rows(chosen),
                ..lane(&stereo, &[])
            }]);
            written(&clip, WideExportMode::MonoFiles)
        };
        assert_eq!(sides(&[Channel(1)]), [(".wav".into(), 1, vec![0.125])]);
        assert_eq!(
            sides(&[Channel(1), Channel(0)]),
            [(".wav".into(), 2, vec![0.0625, 0.125])]
        );
    }

    #[test]
    fn a_lane_that_hides_silent_rows_writes_what_it_shows() {
        let labels = ["FL", "FR", "FC", "LFE", "Lb", "Rb", "Ls", "Rs"];
        let surround = [group("", false, 0..8, &labels)];
        let ends = |sounding: &[usize], hides_silent, chosen: &[LaneRow]| {
            let frame: Vec<f32> = (0..8)
                .map(|channel| f32::from(u8::from(sounding.contains(&channel))) / 4.0)
                .collect();
            let track = FrozenTrack::from_interleaved(48_000, 8, 100, &frame.repeat(200)).unwrap();
            let clip = clip(vec![ClipLane {
                hides_silent,
                rows: rows(chosen),
                ..lane(&track, &surround)
            }]);
            ends(&clip, WideExportMode::MonoFiles)
        };
        assert_eq!(ends(&[0, 1], true, &[Whole]), ["-Stereo.wav"]);
        assert_eq!(ends(&[0, 1], false, &[Whole]).len(), 9);
        assert_eq!(
            ends(&[0, 6], true, &[Whole]),
            ["-Ch01_FL.wav", "-Ch07_Ls.wav", "-Stereo.wav"]
        );
        // A silent channel that is chosen is written.
        assert_eq!(ends(&[0, 1], true, &[Channel(3)]), ["-Ch04_LFE.wav"]);
    }

    #[test]
    fn files_say_their_source_and_which_of_several_lanes_they_are() {
        let (wide, stereo, mono) = (track(3), track(2), track(1));
        let names = |chosen: [bool; 3]| {
            let mut lanes = vec![
                lane(&wide, &[]),
                ClipLane {
                    lane: 1,
                    name: "Music",
                    ..lane(&stereo, &[])
                },
                ClipLane {
                    lane: 2,
                    name: "",
                    ..lane(&mono, &[])
                },
            ];
            for (lane, chosen) in lanes.iter_mut().zip(chosen) {
                if !chosen {
                    lane.rows = None;
                }
            }
            let folder = Folder::new();
            let files = clip(lanes)
                .write(
                    &folder.0,
                    WavExportProfile::default(),
                    WideExportMode::Multichannel,
                )
                .unwrap();
            let names: Vec<_> = files
                .paths
                .iter()
                .map(|path| path.file_name().unwrap().to_str().unwrap().to_owned())
                .collect();
            (names, files.lanes)
        };
        // A lane of several keeps its letter when it is written alone.
        let (music, lanes) = names([false, true, false]);
        assert_eq!((music.len(), lanes), (1, vec![1]));
        assert!(music[0].starts_with("Backtracking_Music_B_2"), "{music:?}");
        // Mono and stereo lanes share one take name.
        let (narrow, lanes) = names([false, true, true]);
        assert_eq!(lanes, [1, 2]);
        assert!(narrow[1].ends_with("s-C.wav"), "{narrow:?}");
        assert_eq!(narrow[0][21..40], narrow[1][13..32], "{narrow:?}");
        let (every, lanes) = names([true; 3]);
        assert_eq!(lanes, [0, 0, 1, 2]);
        assert!(every[0].starts_with("Backtracking_Tone_A_2"), "{every:?}");
        assert!(every[1].ends_with("s-Stereo.wav"), "{every:?}");
        // One lane has no letter.
        let folder = Folder::new();
        let files = clip(vec![lane(&stereo, &[])])
            .write(
                &folder.0,
                WavExportProfile::default(),
                WideExportMode::Multichannel,
            )
            .unwrap();
        let name = files.paths[0].file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("Backtracking_Tone_2"), "{name}");
    }

    #[test]
    fn all_files_of_a_clip_carry_one_time() {
        let (wide, stereo) = (track(3), track(2));
        let taken = LocalTime {
            year: 2026,
            month: 11,
            day: 14,
            hour: 23,
            minute: 59,
            second: 59,
        };
        // Each of these lanes is written in its own way.
        let lanes = vec![
            lane(&wide, &[]),
            ClipLane {
                lane: 1,
                rows: rows(&[Channel(1)]),
                ..lane(&stereo, &[])
            },
            ClipLane {
                lane: 2,
                name: "",
                ..lane(&stereo, &[])
            },
        ];
        let folder = Folder::new();
        let files = clip(lanes)
            .write_taken_at(
                taken,
                &folder.0,
                WavExportProfile::default(),
                WideExportMode::Multichannel,
            )
            .unwrap();
        assert_eq!(files.lanes, [0, 0, 1, 2]);
        for path in &files.paths {
            let name = path.file_name().unwrap().to_str().unwrap();
            assert!(name.contains("_2026-11-14_23-59-59_"), "{name}");
        }
    }

    #[test]
    fn a_clip_that_cannot_be_written_leaves_no_files() {
        let (wide, stereo) = (track(5), track(2));
        let groups = [speakers()];
        let folder = Folder::new();
        let error = |lanes: Vec<ClipLane<'_>>, frames| {
            let clip = Clip {
                frames,
                ..clip(lanes)
            };
            let error = clip
                .write(
                    &folder.0,
                    WavExportProfile::default(),
                    WideExportMode::MonoFiles,
                )
                .unwrap_err();
            assert_eq!(folder.count(), 0, "{error}");
            error.to_string()
        };
        // The second lane cannot be written: its route is of a mono lane.
        let routed = ClipLane {
            route: ChannelRoute::Left,
            ..lane(&stereo, &[])
        };
        let reason = error(vec![lane(&wide, &groups), routed], 110..290);
        assert!(reason.contains("route"), "{reason}");
        let mismatch = "The selected rows do not match this capture";
        for (track, chosen) in [
            (&wide, &[Channel(0), Channel(5)][..]),
            (&stereo, &[Channel(2)]),
            (&stereo, &[Pair]),
        ] {
            let lane = ClipLane {
                rows: rows(chosen),
                ..lane(track, &groups)
            };
            assert_eq!(error(vec![lane], 110..290), mismatch);
        }
        let unavailable = "The selected audio is unavailable.";
        for frames in [99..200, 200..301, 200..200] {
            assert_eq!(error(vec![lane(&stereo, &[])], frames), unavailable);
        }
        let left_out = ClipLane {
            rows: None,
            ..lane(&stereo, &[])
        };
        assert_eq!(error(vec![left_out], 110..290), "Invalid capture lanes");
        assert_eq!(error(Vec::new(), 110..290), "Invalid capture lanes");
    }
}
