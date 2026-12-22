//! Clips of the recording: what Space plays, and what a drag-out, the Save command and an
//! add-on's save write.
//!
//! The window knows a row by its logical lane. Here the rows are put together with the frozen
//! audio of those lanes and handed to [`backtracking_core::rows`], which says what follows from
//! them.

use std::io;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use backtracking_core::rows::{Clip, ClipLane, LaneRow, RowChoice};
use backtracking_core::{
    ChannelRoute, Fades, FrozenPositionTrack, FrozenTrack, WavExportProfile, WaveformView,
};

use super::text::{Language, Words};
use super::{FlagUpdate, RowSource, selection_unavailable};
use crate::addons::AddonHandle;
use crate::clip_export;
use crate::controller::{EditSnapshot, LaneGroup};
use crate::preferences::WideExportMode;

/// Frozen audio with what is known of its lanes. All but `tracks` and `lanes` goes by logical
/// lane, 0 for A, 1 for B and so on, and a lane past the end of a list has nothing there.
#[derive(Clone)]
pub(super) struct FrozenLanes {
    /// They hold the same frames.
    pub(super) tracks: Arc<[FrozenTrack]>,
    /// By track: its logical lane.
    pub(super) lanes: Vec<usize>,
    /// Every channel group, not only the one on show.
    pub(super) groups: Vec<Vec<LaneGroup>>,
    /// The id of the group on show.
    pub(super) shown_groups: Vec<Option<String>>,
    pub(super) positions: Vec<FrozenPositionTrack>,
}

impl From<EditSnapshot> for FrozenLanes {
    fn from(snapshot: EditSnapshot) -> Self {
        Self {
            tracks: snapshot.snapshots,
            lanes: snapshot.lanes,
            groups: snapshot.groups,
            shown_groups: snapshot.shown_groups,
            positions: snapshot.positions,
        }
    }
}

impl FrozenLanes {
    pub(super) fn track(&self, lane: usize) -> Option<&FrozenTrack> {
        self.lanes
            .iter()
            .position(|&logical| logical == lane)
            .and_then(|index| self.tracks.get(index))
    }

    pub(super) fn frames(&self) -> Range<u64> {
        self.tracks.first().map_or(0..0, FrozenTrack::frame_range)
    }

    /// `rows` over `frames`, or every row when there are none. A lane in `whole` is taken
    /// whole: `rows` held every row that it showed when they were chosen. `None` when these
    /// lanes do not have the rows.
    pub(super) fn clip<'a>(
        &'a self,
        rows: &[RowSource],
        whole: &[bool],
        frames: Range<u64>,
        fades: Fades,
        format: &'a ClipFormat,
    ) -> Option<Clip<'a>> {
        if self.lanes.len() != self.tracks.len()
            || rows.iter().any(|row| !self.lanes.contains(&row.lane()))
        {
            return None;
        }
        let lanes = self.tracks.iter().zip(&self.lanes).map(|(track, &lane)| {
            let of_lane = rows.iter().filter(|row| row.lane() == lane);
            let mut chosen = RowChoice::of(of_lane.map(|row| row.in_lane()));
            if rows.is_empty() || chosen.is_some() && whole.get(lane) == Some(&true) {
                chosen = Some(RowChoice::default());
            }
            if chosen
                .as_ref()
                .is_some_and(|rows| !rows.fits(track.channels()))
            {
                return None;
            }
            Some(ClipLane {
                lane,
                name: format.names.get(lane).map_or("", String::as_str),
                track,
                route: format
                    .routes
                    .get(lane)
                    .copied()
                    .unwrap_or(ChannelRoute::Merged),
                groups: self.groups.get(lane).map_or(&[], Vec::as_slice),
                shown: self.shown_groups.get(lane).and_then(Option::as_deref),
                rows: chosen,
                hides_silent: format.hide_silent.get(lane) == Some(&true),
                positions: self.positions.get(lane),
            })
        });
        Some(Clip {
            lanes: lanes.collect::<Option<_>>()?,
            frames,
            fades,
            force_mono: format.force_mono,
            pair_binaural: format.pair_binaural,
        })
    }
}

impl RowSource {
    /// Which row of its lane this is.
    fn in_lane(self) -> LaneRow {
        match self {
            Self::View(_, WaveformView::Merged) => LaneRow::Whole,
            Self::View(_, WaveformView::Left) => LaneRow::Channel(0),
            Self::View(_, WaveformView::Right) => LaneRow::Channel(1),
            Self::Channel(_, channel) => LaneRow::Channel(channel),
            Self::Pair(..) => LaneRow::Pair,
        }
    }
}

/// How a clip sounds and how its files are written. `routes`, `names` and `hide_silent` go by
/// logical lane. A lane past the end of a list is merged, has no name and hides nothing.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ClipFormat {
    pub(super) profile: WavExportProfile,
    pub(super) wide_mode: WideExportMode,
    pub(super) routes: Vec<ChannelRoute>,
    pub(super) force_mono: bool,
    /// What each lane's source is called in its file names.
    pub(super) names: Vec<String>,
    /// The L/R pair of a wide lane is binaural rather than the stereo fold-down.
    pub(super) pair_binaural: bool,
    /// The lane hides its silent rows, so written whole it writes only the channels active in
    /// its frozen audio, and the pair.
    pub(super) hide_silent: Vec<bool>,
}

/// What is asked for: a part of the recording, some of its rows, and files of them. It can wait
/// until the audio is frozen.
pub(super) struct ClipSpec {
    /// On the timeline of the retained audio, or `None` for everything held.
    pub(super) selection: Option<Range<u64>>,
    pub(super) fades: Fades,
    /// The rows taken, or none for every row.
    pub(super) rows: Vec<RowSource>,
    /// By logical lane: `rows` hold every row that the window drew of it, so it is taken whole.
    /// A lane past the end is not.
    pub(super) whole: Vec<bool>,
    pub(super) format: ClipFormat,
    pub(super) output: PathBuf,
    /// Those who hear of the files.
    pub(super) addons: Option<AddonHandle>,
    /// The flags that the window leaves on the waveform once the files are there. Their frames
    /// are those of the audio, whatever these say.
    pub(super) flags: Option<FlagUpdate>,
    /// Marks a save an add-on asked for, so its reply can list the files (`commands`).
    pub(super) tag: Option<u64>,
}

impl ClipSpec {
    /// This part of `audio`, or `None` when that does not have it.
    pub(super) fn of(mut self, audio: FrozenLanes) -> Option<WavClip> {
        let held = audio.frames();
        let frames = self.selection.clone().unwrap_or_else(|| held.clone());
        if frames.is_empty() || frames.start < held.start || frames.end > held.end {
            return None;
        }
        audio.clip(
            &self.rows,
            &self.whole,
            frames.clone(),
            self.fades,
            &self.format,
        )?;
        if let Some(flags) = &mut self.flags {
            flags.frames = held;
        }
        Some(WavClip {
            audio,
            frames,
            spec: self,
        })
    }
}

/// A clip that can be written.
pub(super) struct WavClip {
    audio: FrozenLanes,
    frames: Range<u64>,
    spec: ClipSpec,
}

impl WavClip {
    /// The save an add-on asked for, from [`ClipSpec::tag`].
    pub(super) fn tag(&self) -> Option<u64> {
        self.spec.tag
    }

    /// Writes the files. A lane that hides its silent rows reads all its audio for this, so it
    /// runs on a worker.
    pub(super) fn write(self, keep: bool) -> io::Result<ExportedWav> {
        let spec = self.spec;
        let clip = self
            .audio
            .clip(
                &spec.rows,
                &spec.whole,
                self.frames,
                spec.fades,
                &spec.format,
            )
            .ok_or_else(|| io::Error::other(selection_unavailable()))?;
        let files = clip_export::write(
            &clip,
            &spec.output,
            spec.format.profile,
            spec.format.wide_mode,
            spec.addons.as_ref(),
        )?;
        Ok(ExportedWav {
            paths: files.paths,
            lanes: files.lanes,
            objects_in_mono: files.objects_in_mono,
            keep,
            flags: spec.flags,
        })
    }
}

/// The files of a clip. They go away with it unless `keep` is set.
pub(super) struct ExportedWav {
    /// Every file written, the positions file included.
    pub(super) paths: Vec<PathBuf>,
    /// By path: the logical lane whose audio it holds.
    pub(super) lanes: Vec<usize>,
    /// Objects without positions had to be written in mono.
    pub(super) objects_in_mono: bool,
    pub(super) keep: bool,
    pub(super) flags: Option<FlagUpdate>,
}

type WavPayload = Arc<Mutex<Option<WavClip>>>;

fn wav_job(
    clip: WavClip,
    keep: bool,
) -> (
    WavPayload,
    impl FnOnce() -> io::Result<ExportedWav> + Send + 'static,
) {
    // The caller keeps a recovery reference until spawning succeeds. If the OS
    // rejects a new thread, dropping its closure cannot free the large audio on UI.
    let payload = Arc::new(Mutex::new(Some(clip)));
    let work = Arc::clone(&payload);
    (payload, move || {
        let clip = work
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
            .expect("one WAV writer owns the payload");
        clip.write(keep)
    })
}

// The error hands the clip back so it is dropped off this thread; it is rare and short-lived.
#[allow(clippy::result_large_err)]
pub(super) fn spawn_wav_write(
    name: &str,
    clip: WavClip,
    keep: bool,
) -> Result<JoinHandle<io::Result<ExportedWav>>, (io::Error, WavClip)> {
    let (payload, job) = wav_job(clip, keep);
    match thread::Builder::new().name(name.into()).spawn(job) {
        Ok(worker) => Ok(worker),
        Err(error) => {
            let clip = payload
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take()
                .expect("an unstarted WAV job still owns its payload");
            Err((error, clip))
        }
    }
}

impl ExportedWav {
    /// The status line after the files were saved: by the Save command (`snapshot`) or a
    /// drag. It counts the WAV files and the positions files apart, and says once when
    /// objects without positions were written in mono.
    pub(super) fn saved_message(&self, language: Language, snapshot: bool) -> String {
        let positions = self
            .paths
            .iter()
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
            })
            .count();
        let files = match self.paths.as_slice() {
            [file] => file.display().to_string(),
            [first, ..] => language.files_in(
                self.paths.len() - positions,
                positions,
                &first.parent().unwrap_or(first).display().to_string(),
            ),
            [] => String::new(),
        };
        let saved = language.saved(snapshot, &files);
        if self.objects_in_mono {
            language.tr_with(
                "Objects without positions were written in mono. {saved}",
                &[("saved", &saved)],
            )
        } else {
            saved
        }
    }
}

impl Drop for ExportedWav {
    fn drop(&mut self) {
        // Native file drags need a readable path, which must remain stable after acceptance.
        if !self.keep {
            for path in &self.paths {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::tests::{
        bed_group, objects_group, paired_plan, system_71, system_group, views_plan, wide_plan,
    };
    use super::super::{LanePlan, UiRetirement, rows_between};
    use super::*;
    use backtracking_core::waveform::PairSide;
    use std::time::{SystemTime, UNIX_EPOCH};

    impl ClipFormat {
        /// Every lane, with no source names.
        pub(in crate::ui) fn unnamed(
            routes: impl Into<Vec<ChannelRoute>>,
            force_mono: bool,
        ) -> Self {
            Self {
                profile: WavExportProfile::default(),
                wide_mode: WideExportMode::default(),
                routes: routes.into(),
                force_mono,
                names: Vec::new(),
                pair_binaural: false,
                hide_silent: Vec::new(),
            }
        }
    }

    /// `tracks` of these logical lanes, about whose channels nothing is known.
    pub(in crate::ui) fn frozen(
        tracks: impl IntoIterator<Item = FrozenTrack>,
        lanes: &[usize],
    ) -> FrozenLanes {
        FrozenLanes {
            tracks: tracks.into_iter().collect(),
            lanes: lanes.to_vec(),
            groups: Vec::new(),
            shown_groups: Vec::new(),
            positions: Vec::new(),
        }
    }

    /// Asks for everything held, in files below a new folder.
    pub(in crate::ui) fn everything(name: &str, format: ClipFormat) -> ClipSpec {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let folder = format!("Backtracking-{name}-{}-{nonce}", std::process::id());
        ClipSpec {
            selection: None,
            fades: Fades::NONE,
            rows: Vec::new(),
            whole: Vec::new(),
            format,
            output: std::env::temp_dir().join(folder),
            addons: None,
            flags: None,
            tag: None,
        }
    }

    /// A clip whose channel `n` holds `(n + 1) / 100` in every frame.
    pub(in crate::ui) fn numbered(channels: usize) -> FrozenTrack {
        FrozenTrack::from_interleaved(
            48_000,
            channels,
            100,
            &(0..8 * channels)
                .map(|sample| (sample % channels + 1) as f32 / 100.0)
                .collect::<Vec<_>>(),
        )
        .unwrap()
    }

    /// One file a clip wrote: its name, its channel count and its samples, frame by frame.
    #[derive(Debug)]
    pub(in crate::ui) struct Written {
        pub(in crate::ui) name: String,
        pub(in crate::ui) channels: usize,
        pub(in crate::ui) samples: Vec<f32>,
    }

    /// Writes frames 101..105 of `tracks` as a selection of `rows` and reads the files back.
    pub(in crate::ui) fn write_rows(
        tracks: &[FrozenTrack],
        lanes: &[usize],
        rows: &[RowSource],
        groups: &[Vec<LaneGroup>; 2],
        fades: Fades,
        wide_mode: WideExportMode,
    ) -> Vec<Written> {
        let format = ClipFormat {
            names: vec!["Tone".into(), "Music".into()],
            wide_mode,
            ..ClipFormat::unnamed([ChannelRoute::Merged; 2], false)
        };
        let spec = ClipSpec {
            selection: Some(101..105),
            fades,
            rows: rows.to_vec(),
            ..everything("row-clips", format)
        };
        let folder = spec.output.clone();
        let audio = FrozenLanes {
            groups: groups.to_vec(),
            ..frozen(tracks.to_vec(), lanes)
        };
        let files = spec.of(audio).unwrap().write(false).unwrap();
        let written = files
            .paths
            .iter()
            .map(|path| {
                let wav = std::fs::read(path).unwrap();
                let channels = usize::from(u16::from_le_bytes(wav[22..24].try_into().unwrap()));
                Written {
                    name: path.file_name().unwrap().to_string_lossy().into_owned(),
                    channels,
                    samples: wav[wav.len() - 4 * channels * 4..]
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|&bytes| f32::from_le_bytes(bytes))
                        .collect(),
                }
            })
            .collect();
        // Not kept, so dropping the result takes the files away again.
        drop(files);
        let _ = std::fs::remove_dir_all(folder);
        written
    }

    /// What a clip wrote: the file names, after the take name, and whether objects without
    /// positions were written in mono.
    pub(in crate::ui) fn written_names(clip: WavClip) -> (Vec<String>, bool) {
        let folder = clip.spec.output.clone();
        let files = clip.write(false).unwrap();
        let names = files
            .paths
            .iter()
            .map(|path| {
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                // From the length of the take on: `…_0s-Ch01_L.wav` reads `-Ch01_L.wav`.
                name.split_once("s-")
                    .map_or(name.clone(), |(_, rest)| format!("-{rest}"))
            })
            .collect();
        let mono = files.objects_in_mono;
        drop(files);
        let _ = std::fs::remove_dir_all(folder);
        (names, mono)
    }

    fn full_names(clip: WavClip) -> Vec<String> {
        let folder = clip.spec.output.clone();
        let files = clip.write(false).unwrap();
        let names = files
            .paths
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        drop(files);
        let _ = std::fs::remove_dir_all(folder);
        names
    }

    fn every_row(plan: &LanePlan) -> Vec<RowSource> {
        (0..plan.rows()).map(|row| plan.row(row)).collect()
    }

    #[test]
    fn a_clip_is_the_part_asked_for_of_the_lanes_that_are_held() {
        let merged = |lane| RowSource::View(lane, WaveformView::Merged);
        let level = |lane: usize| {
            FrozenTrack::from_interleaved(48_000, 1, 100, &[(lane + 1) as f32 / 10.0; 8]).unwrap()
        };
        let format = ClipFormat {
            names: ["Tone", "Music", "Voice"].map(String::from).to_vec(),
            hide_silent: vec![false, true],
            ..ClipFormat::unnamed(
                [ChannelRoute::Left, ChannelRoute::Right, ChannelRoute::Mid],
                true,
            )
        };
        // B and C record, and A does not.
        let audio = FrozenLanes {
            groups: vec![vec![bed_group()], Vec::new(), vec![system_group()]],
            shown_groups: vec![None, Some("b".into())],
            ..frozen([level(1), level(2)], &[1, 2])
        };
        let clip = |rows: &[RowSource], whole: &[bool]| {
            audio.clip(rows, whole, 102..104, Fades::new(1, 1), &format)
        };
        let both = clip(&[], &[]).unwrap();
        assert_eq!((both.frames, both.force_mono), (102..104, true));
        assert_eq!(both.fades, Fades::new(1, 1));
        let [b, c] = &both.lanes[..] else {
            panic!("two lanes are held");
        };
        // Each has what is its own, and nothing of A.
        assert_eq!((b.lane, b.name, b.route), (1, "Music", ChannelRoute::Right));
        assert_eq!(
            (b.groups, b.shown, b.hides_silent),
            (&[][..], Some("b"), true)
        );
        assert_eq!((c.lane, c.name, c.route), (2, "Voice", ChannelRoute::Mid));
        assert_eq!(c.groups, [system_group()]);
        assert_eq!((c.shown, c.hides_silent), (None, false));
        assert_eq!(c.track.snapshot().samples[0], 0.3);
        assert!(
            both.lanes
                .iter()
                .all(|lane| lane.rows == Some(RowChoice::default()))
        );
        // The rows of one lane leave the other out.
        let one = clip(&[merged(2)], &[]).unwrap();
        assert_eq!(one.lanes[0].rows, None);
        assert_eq!(one.lanes[1].rows, Some(RowChoice::default()));
        // Rows of a lane that is not held, or that a mono lane does not have.
        assert!(clip(&[merged(1), merged(0)], &[]).is_none());
        assert!(clip(&[RowSource::View(1, WaveformView::Right)], &[]).is_none());
        // A list of lanes that is not one of the tracks.
        let short = frozen([level(1)], &[1, 2]);
        assert!(
            short
                .clip(&[], &[], 102..104, Fades::NONE, &format)
                .is_none()
        );
        // Nothing was said of lane D.
        let fourth = frozen([level(3)], &[3]);
        let clip = fourth
            .clip(&[], &[], 102..104, Fades::NONE, &format)
            .unwrap();
        let d = &clip.lanes[0];
        assert_eq!((d.lane, d.name), (3, ""));
        assert_eq!((d.route, d.hides_silent), (ChannelRoute::Merged, false));
        // Frames that are not all held.
        let of = |selection| {
            ClipSpec {
                selection,
                ..everything("parts", format.clone())
            }
            .of(audio.clone())
            .map(|clip| clip.frames)
        };
        assert_eq!(of(None), Some(100..108));
        assert_eq!(of(Some(101..103)), Some(101..103));
        for outside in [99..103, 104..109, 104..104] {
            assert_eq!(of(Some(outside)), None);
        }
    }

    #[test]
    fn a_lane_chosen_with_every_row_it_showed_is_taken_whole() {
        let rows = [
            RowSource::Pair(1, PairSide::Left),
            RowSource::Channel(1, 5),
            RowSource::Channel(1, 3),
        ];
        let format = ClipFormat::unnamed([ChannelRoute::Merged; 2], false);
        let chosen = |audio: &FrozenLanes, whole: &[bool]| {
            let clip = audio
                .clip(&rows, whole, 100..108, Fades::NONE, &format)
                .unwrap();
            let rows: Vec<_> = clip.lanes.into_iter().map(|lane| lane.rows).collect();
            rows
        };
        let some = RowChoice::of([LaneRow::Pair, LaneRow::Channel(3), LaneRow::Channel(5)]);
        assert_ne!(some, Some(RowChoice::default()));
        // The first track is lane B's here, as it is when only B records.
        let only_b = frozen([numbered(8)], &[1]);
        assert_eq!(chosen(&only_b, &[]), std::slice::from_ref(&some));
        assert_eq!(
            chosen(&only_b, &[false, true]),
            [Some(RowChoice::default())]
        );
        let both = frozen([numbered(8), numbered(8)], &[0, 1]);
        assert_eq!(chosen(&both, &[]), [None, some]);
        // A stays out: none of its rows is chosen, whatever is said of it.
        assert_eq!(
            chosen(&both, &[true, true]),
            [None, Some(RowChoice::default())]
        );
    }

    #[test]
    fn an_unstarted_wav_job_keeps_its_audio_available_for_background_retirement() {
        let audio = frozen([numbered(1)], &[0]);
        let weak = Arc::downgrade(&audio.tracks);
        let format = ClipFormat::unnamed([ChannelRoute::Merged; 2], false);
        let clip = everything("unstarted", format).of(audio).unwrap();
        let (payload, job) = wav_job(clip, false);
        drop(job); // Thread creation failure drops the closure before it starts.
        let retained = payload.lock().unwrap().take().unwrap();
        drop(payload);
        assert!(weak.upgrade().is_some());
        let retirement = UiRetirement::new().unwrap();
        assert!(retirement.retire(retained).is_ok());
        drop(retirement);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn dual_drag_exports_selected_routes_and_cleans_up_canceled_files() {
        let audio = frozen(
            [
                FrozenTrack::from_interleaved(48_000, 1, 10, &[0.0, 0.5, 1.0]).unwrap(),
                FrozenTrack::from_interleaved(48_000, 1, 10, &[0.0, -0.5, -1.0]).unwrap(),
            ],
            &[0, 1],
        );
        let prepare = |force_mono| {
            let format = ClipFormat::unnamed([ChannelRoute::Left, ChannelRoute::Side], force_mono);
            let spec = ClipSpec {
                selection: Some(11..12),
                ..everything("dual-drag", format)
            };
            spec.of(audio.clone()).unwrap().write(false).unwrap()
        };
        let assert_samples = |paths: &[PathBuf], expected: [&[f32]; 2]| {
            assert_eq!(paths.len(), 2);
            for (path, samples) in paths.iter().zip(expected) {
                let wav = std::fs::read(path).unwrap();
                let channels = u16::from_le_bytes(wav[22..24].try_into().unwrap());
                assert_eq!(usize::from(channels), samples.len());
                let expected: Vec<_> = samples
                    .iter()
                    .flat_map(|sample| sample.to_le_bytes())
                    .collect();
                assert_eq!(&wav[wav.len() - expected.len()..], expected);
            }
        };
        let remove_folder = |paths: &[PathBuf]| {
            std::fs::remove_dir_all(paths[0].parent().unwrap()).unwrap();
        };

        let rejected = prepare(false);
        assert_samples(&rejected.paths, [&[0.5, 0.0], &[-0.5, 0.5]]);
        let rejected_paths = rejected.paths.clone();
        drop(rejected);
        assert!(rejected_paths.iter().all(|path| !path.exists()));
        remove_folder(&rejected_paths);

        let mut accepted = prepare(true);
        assert_samples(&accepted.paths, [&[0.5], &[-0.5]]);
        let accepted_paths = accepted.paths.clone();
        accepted.keep = true;
        drop(accepted);
        assert!(accepted_paths.iter().all(|path| path.is_file()));
        remove_folder(&accepted_paths);
    }

    #[test]
    fn snapshot_export_keeps_the_group_labels_frozen_with_its_audio() {
        let snapshot = EditSnapshot {
            snapshots: vec![
                FrozenTrack::from_interleaved(48_000, 6, 100, &[0.1, 0.2, 0.3, 0.4, 0.5, 0.6])
                    .unwrap(),
            ]
            .into(),
            generation: 1,
            lanes: vec![1],
            bar_markers: Vec::new(),
            groups: vec![
                Vec::new(),
                vec![
                    LaneGroup {
                        id: "bed".into(),
                        positioned: false,
                        label: "Bed".into(),
                        channels: 0..2,
                        labels: vec!["L".into(), "R".into()],
                    },
                    objects_group(2..6),
                ],
            ],
            shown_groups: vec![None, Some("objects".into())],
            positions: (0..2)
                .map(|_| backtracking_core::PositionTrack::new().freeze())
                .collect(),
        };
        let spec = ClipSpec {
            flags: Some(FlagUpdate {
                generation: 1,
                order: 1,
                frames: 0..0,
                rows: Vec::new(),
                whole: Vec::new(),
            }),
            tag: Some(7),
            ..everything(
                "frozen-group",
                ClipFormat::unnamed([ChannelRoute::Merged; 2], false),
            )
        };
        let clip = spec.of(snapshot.into()).unwrap();
        assert_eq!(clip.tag(), Some(7));
        let mut files = clip.write(false).unwrap();
        // The flags stand around the audio that was written.
        assert_eq!(files.flags.take().unwrap().frames, 100..101);
        // A control save's reply names each file's lane.
        assert_eq!(files.lanes, [1; 5]);
        // The objects on show, which have no positions and so are written in mono and say so,
        // then the pair, made from the bed frozen with them.
        assert_eq!(files.paths.len(), 5);
        assert!(files.objects_in_mono);
        assert!(
            files.paths[4].to_string_lossy().ends_with("-Stereo.wav"),
            "{:?}",
            files.paths
        );
        for (index, path) in files.paths[..4].iter().enumerate() {
            assert!(
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .contains(&format!("Object {}", index + 1))
            );
            let wav = std::fs::read(path).unwrap();
            assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1);
            let sample = f32::from_le_bytes(wav[wav.len() - 4..].try_into().unwrap());
            assert!((sample - [0.3, 0.4, 0.5, 0.6][index]).abs() < 0.000001);
        }
        let folder = files.paths[0].parent().unwrap().to_owned();
        drop(files);
        std::fs::remove_dir(folder).unwrap();
    }

    #[test]
    fn clips_name_their_files_after_each_lane_source() {
        let names = |lanes: &[usize]| {
            let format = ClipFormat {
                names: vec!["System audio".into(), "Vocal mic".into()],
                ..ClipFormat::unnamed([ChannelRoute::Merged; 2], false)
            };
            let audio = frozen(lanes.iter().map(|_| numbered(1)), lanes);
            full_names(everything("named-clips", format).of(audio).unwrap())
        };
        let both = names(&[0, 1]);
        assert_eq!(both.len(), 2);
        assert!(
            both[0].starts_with("Backtracking_System audio_A_2"),
            "{both:?}"
        );
        assert!(
            both[1].starts_with("Backtracking_Vocal mic_B_2"),
            "{both:?}"
        );
        // One source shows no letter.
        let one = names(&[1]);
        assert_eq!(one.len(), 1);
        assert!(one[0].starts_with("Backtracking_Vocal mic_2"), "{one:?}");
    }

    #[test]
    fn three_lanes_write_one_file_each_lettered_a_b_and_c() {
        // A mono lane, a stereo lane and a 6-channel lane, 4 frames each.
        let track = |channels: usize, value: f32| {
            FrozenTrack::from_interleaved(48_000, channels, 10, &vec![value; channels * 4]).unwrap()
        };
        let format = ClipFormat {
            names: vec!["Mic".into(), "Tone".into(), "Bed".into()],
            wide_mode: WideExportMode::Multichannel,
            ..ClipFormat::unnamed([ChannelRoute::Merged; 3], false)
        };
        let audio = frozen([track(1, 0.25), track(2, 0.5), track(6, 0.75)], &[0, 1, 2]);
        let clip = everything("three-lanes", format).of(audio).unwrap();
        let folder = clip.spec.output.clone();
        let written = clip.write(true).unwrap();
        let mut found: Vec<_> = written
            .paths
            .iter()
            .map(|path| {
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                let wav = std::fs::read(path).unwrap();
                let field = |at: usize| u16::from_le_bytes(wav[at..at + 2].try_into().unwrap());
                let (channels, bits) = (field(22), field(34));
                let data = wav.windows(4).position(|tag| tag == b"data").unwrap();
                let bytes = u32::from_le_bytes(wav[data + 4..data + 8].try_into().unwrap());
                (
                    name,
                    channels,
                    bytes / (u32::from(channels) * u32::from(bits) / 8),
                )
            })
            .collect();
        found.sort();
        // The wide lane C is written whole, with its stereo pair beside it.
        assert_eq!(found.len(), 4, "{found:?}");
        for ((name, channels, frames), (prefix, suffix, wanted)) in found.iter().zip([
            ("Backtracking_Bed_C_2", "s-Stereo.wav", 2),
            ("Backtracking_Bed_C_2", "s.wav", 6),
            ("Backtracking_Mic_A_2", "s.wav", 1),
            ("Backtracking_Tone_B_2", "s.wav", 2),
        ]) {
            assert!(
                name.starts_with(prefix) && name.ends_with(suffix),
                "{found:?}"
            );
            assert_eq!((*channels, *frames), (wanted, 4), "{name}");
        }
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn rows_chosen_in_some_of_many_lanes_write_only_those_lanes() {
        let write = |rows: &[RowSource]| {
            let format = ClipFormat {
                names: ["Tone", "Music", "Voice", "Room"]
                    .map(String::from)
                    .to_vec(),
                ..ClipFormat::unnamed([ChannelRoute::Merged; 4], false)
            };
            let spec = ClipSpec {
                selection: Some(101..105),
                rows: rows.to_vec(),
                ..everything("many-lanes", format)
            };
            let audio = frozen((0..4).map(|_| numbered(2)), &[0, 1, 2, 3]);
            let mut names = full_names(spec.of(audio).unwrap());
            names.sort();
            names
        };
        let merged = |lane| RowSource::View(lane, WaveformView::Merged);
        // Rows of B and D: A and C are left out, and each file keeps its lane's letter.
        let names = write(&[merged(1), merged(3)]);
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(names[0].starts_with("Backtracking_Music_B_"), "{names:?}");
        assert!(names[1].starts_with("Backtracking_Room_D_"), "{names:?}");
        // Rows of one lane write that lane, as before.
        let names = write(&[merged(2)]);
        assert_eq!(names.len(), 1);
        assert!(names[0].starts_with("Backtracking_Voice_C_"), "{names:?}");
        // No rows chosen: every lane.
        assert_eq!(write(&[]).len(), 4);
    }

    #[test]
    fn each_row_selection_writes_only_its_own_rows() {
        let none: [Vec<LaneGroup>; 2] = [Vec::new(), Vec::new()];
        let mono_files = WideExportMode::MonoFiles;
        let shape = |files: &[Written]| {
            files
                .iter()
                .map(|file| {
                    (
                        file.channels,
                        file.samples[file.channels..2 * file.channels].to_vec(),
                    )
                })
                .collect::<Vec<_>>()
        };

        // Two stereo sources, both split into L and R.
        let split = [
            views_plan(0, &[WaveformView::Left, WaveformView::Right]),
            views_plan(1, &[WaveformView::Left, WaveformView::Right]),
        ];
        let view = |lane, view| RowSource::View(lane, view);
        let stereo = [numbered(2), numbered(2)];
        let rows = |from, to| rows_between(&split, from, to);
        // R of A alone: one mono file, under A's own take name.
        let r = write_rows(
            &stereo,
            &[0, 1],
            &rows(view(0, WaveformView::Right), view(0, WaveformView::Right)),
            &none,
            Fades::NONE,
            mono_files,
        );
        assert_eq!(shape(&r), [(1, vec![0.02])]);
        assert!(
            r[0].name.starts_with("Backtracking_Tone_A_2") && !r[0].name.contains("-Ch"),
            "{r:?}"
        );
        // L and R of A: A's stereo file, as today.
        let a = write_rows(
            &stereo,
            &[0, 1],
            &rows(view(0, WaveformView::Left), view(0, WaveformView::Right)),
            &none,
            Fades::NONE,
            mono_files,
        );
        assert_eq!(shape(&a), [(2, vec![0.01, 0.02])]);
        assert!(a[0].name.starts_with("Backtracking_Tone_A_2"), "{a:?}");
        // From R of A to L of B: one side of each.
        let across = write_rows(
            &stereo,
            &[0, 1],
            &rows(view(0, WaveformView::Right), view(1, WaveformView::Left)),
            &none,
            Fades::NONE,
            mono_files,
        );
        assert_eq!(shape(&across), [(1, vec![0.02]), (1, vec![0.01])]);
        assert!(
            across[1].name.starts_with("Backtracking_Music_B_2"),
            "{across:?}"
        );
        // Every row, or none named: both stereo files, as today.
        let all = rows(view(0, WaveformView::Left), view(1, WaveformView::Right));
        assert_eq!(all.len(), 4);
        for rows in [&all[..], &[]] {
            let both = write_rows(&stereo, &[0, 1], rows, &none, Fades::NONE, mono_files);
            assert_eq!(shape(&both), [(2, vec![0.01, 0.02]), (2, vec![0.01, 0.02])]);
        }

        // One 7.1.4 lane: rows 3 to 5 write those three channels, in either wide mode.
        let bed = [vec![bed_group()], Vec::new()];
        let wide = [numbered(12)];
        let lanes = [wide_plan(0, bed_group())];
        let rows_3_to_5 = rows_between(&lanes, RowSource::Channel(0, 2), RowSource::Channel(0, 4));
        let files = write_rows(&wide, &[0], &rows_3_to_5, &bed, Fades::NONE, mono_files);
        assert_eq!(
            shape(&files),
            [(1, vec![0.03]), (1, vec![0.04]), (1, vec![0.05])]
        );
        for (file, label) in files
            .iter()
            .zip(["-Ch03_C.wav", "-Ch04_LFE.wav", "-Ch05_Ls.wav"])
        {
            assert!(file.name.starts_with("Backtracking_Tone_2"), "{files:?}");
            assert!(file.name.ends_with(label), "{files:?}");
        }
        let one = write_rows(
            &wide,
            &[0],
            &rows_3_to_5,
            &bed,
            Fades::NONE,
            WideExportMode::Multichannel,
        );
        assert_eq!(shape(&one), [(3, vec![0.03, 0.04, 0.05])]);
        assert!(!one[0].name.contains("-Ch"), "{one:?}");

        // 7.1.4 in A above stereo in B, from row 10 of A down into B.
        let lanes = [
            wide_plan(0, bed_group()),
            views_plan(1, &[WaveformView::Merged]),
        ];
        let pair = [numbered(12), numbered(2)];
        let crossing = rows_between(
            &lanes,
            RowSource::Channel(0, 9),
            view(1, WaveformView::Merged),
        );
        assert_eq!(crossing.len(), 4);
        let files = write_rows(&pair, &[0, 1], &crossing, &bed, Fades::NONE, mono_files);
        assert_eq!(
            shape(&files),
            [
                (1, vec![0.10]),
                (1, vec![0.11]),
                (1, vec![0.12]),
                (2, vec![0.01, 0.02])
            ]
        );
        for (file, label) in files
            .iter()
            .zip(["-Ch10_Rtf.wav", "-Ch11_Ltr.wav", "-Ch12_Rtr.wav"])
        {
            assert!(file.name.starts_with("Backtracking_Tone_A_2"), "{files:?}");
            assert!(file.name.ends_with(label), "{files:?}");
        }
        assert!(
            files[3].name.starts_with("Backtracking_Music_B_2") && !files[3].name.contains("-Ch"),
            "{files:?}"
        );
        // Rows of A alone leave B out; B alone leaves A out.
        let a_only = write_rows(
            &pair,
            &[0, 1],
            &crossing[..2],
            &bed,
            Fades::NONE,
            mono_files,
        );
        assert_eq!(shape(&a_only), [(1, vec![0.10]), (1, vec![0.11])]);
        let b_only = write_rows(
            &pair,
            &[0, 1],
            &crossing[3..],
            &bed,
            Fades::NONE,
            mono_files,
        );
        assert_eq!(shape(&b_only), [(2, vec![0.01, 0.02])]);
    }

    #[test]
    fn separate_lanes_export_every_channel_of_a_wide_lane_or_only_the_other_lane() {
        let lanes = [
            paired_plan(0, bed_group(), (0..12).collect()),
            views_plan(1, &[WaveformView::Merged]),
        ];
        let file_names = |rows: Vec<RowSource>, whole: &[bool]| {
            let format = ClipFormat {
                names: vec!["Test tone".into(), "System audio".into()],
                wide_mode: WideExportMode::MonoFiles,
                ..ClipFormat::unnamed([ChannelRoute::Merged; 2], false)
            };
            let spec = ClipSpec {
                selection: Some(101..105),
                fades: Fades::new(1, 1),
                rows,
                whole: whole.to_vec(),
                ..everything("wide-separate", format)
            };
            let audio = FrozenLanes {
                groups: vec![vec![bed_group()]],
                ..frozen([numbered(12), numbered(2)], &[0, 1])
            };
            full_names(spec.of(audio).unwrap())
        };
        // A selection of A covers all twelve of its rows: one file per channel, after A's
        // source and letter, then the channel; and last the lane's L/R file.
        let a = file_names(every_row(&lanes[0]), &[true, false]);
        assert_eq!(a.len(), 13, "{a:?}");
        assert!(a[12].ends_with("-Stereo.wav"), "{a:?}");
        for ((name, label), channel) in a.iter().zip(bed_group().labels).zip(1..) {
            assert!(name.starts_with("Backtracking_Test tone_A_2"), "{name}");
            assert!(
                name.ends_with(&format!("-Ch{channel:02}_{label}.wav")),
                "{name}"
            );
        }
        // A selection of B leaves A out.
        let b = file_names(every_row(&lanes[1]), &[false, true]);
        assert_eq!(b.len(), 1, "{b:?}");
        assert!(
            b[0].starts_with("Backtracking_System audio_B_2") && !b[0].contains("-Ch"),
            "{b:?}"
        );
        // Together, both lanes are written.
        assert_eq!(file_names(Vec::new(), &[]).len(), 14);
    }

    #[test]
    fn a_lane_b_save_and_swapped_lanes_write_lane_bs_rows_groups_and_positions() {
        let mut positions = backtracking_core::PositionTrack::new();
        for frame in [0, 200] {
            positions.insert(
                12,
                backtracking_core::PositionKey {
                    frame,
                    position: backtracking_core::Position {
                        x: 0.5,
                        y: 0.5,
                        z: 0.0,
                        size: 0.0,
                        gain: 1.0,
                    },
                },
            );
        }
        // By logical lane: only lane B, the wide one, has groups and positions.
        let positions = vec![
            backtracking_core::PositionTrack::new().freeze(),
            positions.freeze(),
        ];
        // Lane B's snapshot second, as captured, or first, as when lane A started later.
        for swapped in [false, true] {
            let audio = FrozenLanes {
                groups: vec![Vec::new(), vec![bed_group(), objects_group(12..14)]],
                positions: positions.clone(),
                ..if swapped {
                    frozen([numbered(14), numbered(2)], &[1, 0])
                } else {
                    frozen([numbered(2), numbered(14)], &[0, 1])
                }
            };
            let write = |rows: &[RowSource], whole: &[bool], wide_mode| {
                let format = ClipFormat {
                    names: vec!["Music".into(), "Tone".into()],
                    wide_mode,
                    ..ClipFormat::unnamed([ChannelRoute::Merged; 2], false)
                };
                let spec = ClipSpec {
                    selection: Some(101..105),
                    rows: rows.to_vec(),
                    whole: whole.to_vec(),
                    ..everything("lane-b-rows", format)
                };
                written_names(spec.of(audio.clone()).unwrap())
            };
            // The pair and C of lane B: B alone, its C and its pair.
            let (names, mono) = write(
                &[
                    RowSource::Pair(1, PairSide::Left),
                    RowSource::Pair(1, PairSide::Right),
                    RowSource::Channel(1, 2),
                ],
                &[],
                WideExportMode::MonoFiles,
            );
            assert_eq!(names, ["-Ch03_C.wav", "-Stereo.wav"], "{swapped} {names:?}");
            assert!(!mono);
            // Both objects of B: the moving one binaural with its positions, the other mono.
            let (names, mono) = write(
                &[RowSource::Channel(1, 12), RowSource::Channel(1, 13)],
                &[],
                WideExportMode::BinauralFiles,
            );
            assert_eq!(
                names,
                [
                    "-Ch13_Object 1_binaural.wav",
                    "-Ch14_Object 2.wav",
                    "-Positions.json"
                ],
                "{swapped} {names:?}"
            );
            assert!(mono);
            // Lane A alone: its stereo file only.
            let (names, _) = write(
                &[RowSource::View(0, WaveformView::Merged)],
                &[],
                WideExportMode::BinauralFiles,
            );
            assert_eq!(names.len(), 1, "{swapped} {names:?}");
            assert!(!names[0].contains("-Ch"), "{swapped} {names:?}");
            // Every row of B chosen is B written whole: the bed and the pair.
            let (names, _) = write(
                &[RowSource::Channel(1, 0)],
                &[false, true],
                WideExportMode::MonoFiles,
            );
            assert_eq!(names.len(), 13, "{swapped} {names:?}");
            assert_eq!(names[12], "-Stereo.wav");
        }
    }

    #[test]
    fn a_system_lane_that_hides_silent_rows_saves_what_it_shows() {
        let clip = |track: FrozenTrack, hiding: bool, wide_mode| {
            let format = ClipFormat {
                names: vec!["System audio".into()],
                hide_silent: vec![hiding],
                wide_mode,
                ..ClipFormat::unnamed([ChannelRoute::AllChannels; 2], false)
            };
            let audio = FrozenLanes {
                groups: vec![vec![system_group()]],
                ..frozen([track], &[0])
            };
            everything("hide-silent", format).of(audio).unwrap()
        };
        let names = |track, hiding, wide_mode| written_names(clip(track, hiding, wide_mode)).0;
        for mode in [WideExportMode::BinauralFiles, WideExportMode::Multichannel] {
            // Stereo content on a 7.1 device: the pair file alone.
            assert_eq!(
                names(system_71(&[0, 1]), true, mode),
                ["-Stereo.wav"],
                "{mode:?}"
            );
            // Every channel active: the mode's files of all eight, and the pair.
            let all = names(system_71(&(0..8).collect::<Vec<_>>()), true, mode);
            assert_eq!(
                all.len(),
                if mode == WideExportMode::Multichannel {
                    2
                } else {
                    9
                },
                "{all:?}"
            );
            assert_eq!(all.last().unwrap(), "-Stereo.wav");
            // With hiding off, as for an add-on, every channel is written, active or not.
            for active in [vec![0, 1], (0..8).collect()] {
                assert_eq!(
                    names(system_71(&active), false, mode),
                    all,
                    "{mode:?} {active:?}"
                );
            }
        }
        // Three active channels: those three, in native order, and the pair.
        assert_eq!(
            names(system_71(&[0, 1, 6]), true, WideExportMode::MonoFiles),
            [
                "-Ch01_FL.wav",
                "-Ch02_FR.wav",
                "-Ch07_Ls.wav",
                "-Stereo.wav"
            ]
        );
        // One multichannel file of a subset holds only those channels.
        let clip = clip(system_71(&[0, 1, 6]), true, WideExportMode::Multichannel);
        let folder = clip.spec.output.clone();
        let files = clip.write(false).unwrap();
        assert_eq!(files.paths.len(), 2);
        let wav = std::fs::read(&files.paths[0]).unwrap();
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 3);
        let last: Vec<f32> = wav[wav.len() - 12..]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&bytes| f32::from_le_bytes(bytes))
            .collect();
        assert_eq!(last, [0.25 / 8.0, 0.5 / 8.0, 0.25 * 7.0 / 8.0]);
        drop(files);
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn the_saved_message_counts_wav_and_positions_files_and_says_when_objects_are_mono() {
        let folder = PathBuf::from(r"D:\takes");
        let file = |names: &[&str], objects_in_mono| ExportedWav {
            paths: names.iter().map(|name| folder.join(name)).collect(),
            objects_in_mono,
            keep: true,
            flags: None,
            lanes: Vec::new(),
        };
        let english = Language::English;
        assert_eq!(
            file(&["a.wav"], false).saved_message(english, true),
            r"Saved snapshot D:\takes\a.wav"
        );
        assert_eq!(
            file(&["a.wav", "b.wav", "c-Positions.json"], false).saved_message(english, false),
            r"Saved 2 WAV files and a positions file in D:\takes"
        );
        assert_eq!(
            file(&["a.wav", "b.wav", "c-Positions.json"], true).saved_message(english, true),
            r"Objects without positions were written in mono. Saved snapshot 2 WAV files and a positions file in D:\takes"
        );
        assert_eq!(
            file(&["a.wav", "b.wav"], true).saved_message(Language::TraditionalChinese, true),
            r"沒有位置資料的物件已匯出為單聲道。已儲存快照：2 個 WAV 檔，位於 D:\takes"
        );
    }
}
