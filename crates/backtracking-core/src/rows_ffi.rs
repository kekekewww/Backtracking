//! The C side of [`crate::rows`], and the waveforms of its rows. `include/backtracking.h`
//! declares what is here.

use std::borrow::Cow;
use std::ffi::{c_char, CStr, CString};
use std::path::{Path, PathBuf};
use std::{ptr, slice};

use crate::rows::{
    group_of_pair, shown_index, Clip, ClipFiles, ClipLane, LaneGroup, LaneRow, RowChoice,
};
use crate::waveform::{PairGroup, PairSide, SpectrumRow, SPECTRUM_BANDS};
use crate::wide_export::WideExportMode;
use crate::{
    ChannelRoute, Fades, FrozenCapture, FrozenPositionTrack, FrozenTrack, PreviewSlot,
    WavExportProfile, WavSampleFormat, WaveformView,
};

#[repr(C)]
struct BtChannelGroup {
    id: *const c_char,
    channels: u32,
    positioned: u32,
}

#[repr(C)]
struct BtLane {
    route: u32,
    source_name: *const c_char,
    channel_labels: *const c_char,
    groups: *const BtChannelGroup,
    group_count: usize,
    shown_group: *const c_char,
    hides_silent: u32,
    positions: *const FrozenPositionTrack,
}

#[repr(C)]
struct BtRow {
    lane: u32,
    view: u32,
}

#[repr(C)]
struct BtClip {
    frozen: *const FrozenCapture,
    lanes: *const BtLane,
    lane_count: usize,
    rows: *const BtRow,
    row_count: usize,
    first: u64,
    end: u64,
    fades: Fades,
    force_mono: u32,
    pair_binaural: u32,
}

/// What [`bt_clip_write`] wrote.
struct BtClipFiles {
    paths: Vec<CString>,
    /// By path.
    lanes: Vec<usize>,
    objects_in_mono: bool,
}

/// `count` values that C holds. A null pointer has none.
unsafe fn list<'a, T>(values: *const T, count: usize) -> &'a [T] {
    if values.is_null() {
        &[]
    } else {
        slice::from_raw_parts(values, count)
    }
}

/// A text that C holds. A null pointer is no text.
unsafe fn text<'a>(text: *const c_char) -> Option<Cow<'a, str>> {
    (!text.is_null()).then(|| CStr::from_ptr(text).to_string_lossy())
}

/// The names of a lane's channels, or their numbers when there is not a name for each.
unsafe fn channel_names(labels: *const c_char, width: usize) -> Vec<String> {
    let names: Vec<String> = text(labels)
        .iter()
        .flat_map(|labels| labels.split('\t'))
        .map(str::to_owned)
        .collect();
    if names.len() == width {
        names
    } else {
        LaneGroup::numbered("", "", width).labels
    }
}

/// The groups of a lane whose channels have these names. One without any is a group itself.
unsafe fn lane_groups(groups: &[BtChannelGroup], names: Vec<String>) -> Vec<LaneGroup> {
    let group = |id, channels, labels, positioned| LaneGroup {
        id,
        label: String::new(),
        channels,
        labels,
        positioned,
    };
    if groups.is_empty() {
        return vec![group(String::new(), 0..names.len(), names, false)];
    }
    let mut start = 0;
    let mut read = Vec::with_capacity(groups.len());
    for next in groups {
        let channels = start..start + next.channels as usize;
        start = channels.end;
        read.push(group(
            text(next.id).unwrap_or_default().into_owned(),
            channels.clone(),
            // None for a group that does not fit the lane, which is passed over for that.
            names.get(channels).unwrap_or_default().to_vec(),
            next.positioned != 0,
        ));
    }
    read
}

#[no_mangle]
unsafe extern "C" fn bt_group_on_show(
    groups: *const BtChannelGroup,
    count: usize,
    width: u32,
    asked: *const c_char,
) -> i32 {
    let groups = list(groups, count);
    if groups.is_empty() {
        return -1;
    }
    let groups = lane_groups(groups, channel_names(ptr::null(), width as usize));
    shown_index(&groups, text(asked).as_deref(), width as usize).map_or(-1, |index| index as i32)
}

#[no_mangle]
unsafe extern "C" fn bt_channels_on_show(labels: *const c_char, width: u32, active: u64) -> u64 {
    let every = lane_groups(&[], channel_names(labels, width as usize));
    every[0]
        .visible_channels(Some(active))
        .into_iter()
        .fold(0, |shown, channel| shown | 1 << channel)
}

/// What the L/R pair of a lane is made from.
unsafe fn lane_pair(lane: *const BtLane, width: usize) -> Option<PairGroup> {
    let (labels, groups) = lane.as_ref().map_or((ptr::null(), &[][..]), |lane| {
        (lane.channel_labels, list(lane.groups, lane.group_count))
    });
    group_of_pair(&lane_groups(groups, channel_names(labels, width)), width).pair()
}

fn pair_side(view: u32) -> Option<PairSide> {
    match view {
        67 => Some(PairSide::Left),
        68 => Some(PairSide::Right),
        _ => None,
    }
}

/// The row of a lane `width` channels wide that `view` stands for.
fn lane_row(view: u32, width: usize) -> Option<LaneRow> {
    match view {
        0 => Some(LaneRow::Whole),
        1 | 2 if width == 2 => Some(LaneRow::Channel(view as usize - 1)),
        _ if width <= 2 => None,
        3..=66 => Some(LaneRow::Channel(view as usize - 3)),
        _ => pair_side(view).map(|_| LaneRow::Pair),
    }
}

#[no_mangle]
unsafe extern "C" fn bt_frozen_waveform(
    frozen: *const FrozenCapture,
    row: BtRow,
    lane: *const BtLane,
    first: u64,
    end: u64,
    minimum: *mut f32,
    maximum: *mut f32,
    bins: u32,
) {
    let track = frozen
        .as_ref()
        .and_then(|frozen| frozen.track(row.lane as usize));
    let Some(track) = track.filter(|_| !minimum.is_null() && !maximum.is_null() && first < end)
    else {
        return;
    };
    let minimum = slice::from_raw_parts_mut(minimum, bins as usize);
    let maximum = slice::from_raw_parts_mut(maximum, bins as usize);
    if let Some(view) = WaveformView::from_code(row.view) {
        track.waveform(view, first..end, minimum, maximum);
    } else if let Some(side) = pair_side(row.view) {
        if let Some(pair) = lane_pair(lane, track.channels()) {
            track.pair_waveform(&pair, side, first..end, minimum, maximum);
        }
    } else {
        track.channel_waveform(row.view as usize - 3, first..end, minimum, maximum);
    }
}

#[no_mangle]
unsafe extern "C" fn bt_frozen_spectrum(
    frozen: *const FrozenCapture,
    row: BtRow,
    lane: *const BtLane,
    first: u64,
    end: u64,
    energies: *mut [f32; SPECTRUM_BANDS],
    bins: u32,
) {
    let track = frozen
        .as_ref()
        .and_then(|frozen| frozen.track(row.lane as usize));
    let Some(track) = track.filter(|_| !energies.is_null() && first < end) else {
        return;
    };
    let pair;
    let drawn = if let Some(view) = WaveformView::from_code(row.view) {
        SpectrumRow::View(view)
    } else if let Some(side) = pair_side(row.view) {
        let Some(group) = lane_pair(lane, track.channels()) else {
            return;
        };
        pair = group;
        SpectrumRow::Pair(&pair, side)
    } else {
        SpectrumRow::Channel(row.view as usize - 3)
    };
    let mut results = vec![None; bins as usize];
    track.spectrum(drawn, first..end, &mut results);
    let energies = slice::from_raw_parts_mut(energies, bins as usize);
    for (energy, result) in energies.iter_mut().zip(results) {
        *energy = result.unwrap_or_default();
    }
}

/// Hands the clip that C describes to `read`.
unsafe fn with_clip<T>(
    clip: *const BtClip,
    read: impl FnOnce(&Clip<'_>) -> T,
) -> Result<T, &'static str> {
    const LANES: &str = "Invalid capture lanes";
    const ROWS: &str = "The selected rows do not match this capture";
    let clip = clip.as_ref().ok_or(LANES)?;
    let frozen = clip.frozen.as_ref().ok_or(LANES)?;
    let lanes = list(clip.lanes, clip.lane_count);
    if lanes.len() != frozen.track_count() {
        return Err(LANES);
    }
    let tracks: Vec<FrozenTrack> = frozen.tracks();
    let mut chosen = vec![Vec::new(); lanes.len()];
    let rows = list(clip.rows, clip.row_count);
    for row in rows {
        let lane = row.lane as usize;
        let width = tracks.get(lane).ok_or(ROWS)?.channels();
        chosen[lane].push(lane_row(row.view, width).ok_or(ROWS)?);
    }
    let groups: Vec<Vec<LaneGroup>> = lanes
        .iter()
        .zip(&tracks)
        .map(|(lane, track)| {
            let names = channel_names(lane.channel_labels, track.channels());
            lane_groups(list(lane.groups, lane.group_count), names)
        })
        .collect();
    let texts: Vec<_> = lanes
        .iter()
        .map(|lane| {
            let name = text(lane.source_name).unwrap_or_default();
            (name, text(lane.shown_group))
        })
        .collect();
    let mut described = Vec::with_capacity(lanes.len());
    for (index, lane) in lanes.iter().enumerate() {
        described.push(ClipLane {
            lane: index,
            name: &texts[index].0,
            track: &tracks[index],
            route: ChannelRoute::from_code(lane.route)
                .ok_or("channel route does not match the captured audio")?,
            groups: &groups[index],
            shown: texts[index].1.as_deref(),
            rows: if rows.is_empty() {
                Some(RowChoice::default())
            } else {
                RowChoice::of(chosen[index].iter().copied())
            },
            hides_silent: lane.hides_silent != 0,
            positions: lane.positions.as_ref(),
        });
    }
    Ok(read(&Clip {
        lanes: described,
        frames: clip.first..clip.end,
        fades: clip.fades,
        force_mono: clip.force_mono != 0,
        pair_binaural: clip.pair_binaural != 0,
    }))
}

#[no_mangle]
unsafe extern "C" fn bt_clip_play(clip: *const BtClip, slot: *const PreviewSlot) -> i32 {
    let Some(slot) = slot.as_ref() else {
        return 0;
    };
    let Ok(Some(preview)) = with_clip(clip, |clip| clip.preview()) else {
        return 0;
    };
    slot.play(preview);
    1
}

unsafe fn copy_list(values: &[u32], out: *mut u32, capacity: usize) -> usize {
    if !out.is_null() {
        ptr::copy_nonoverlapping(values.as_ptr(), out, values.len().min(capacity));
    }
    values.len()
}

#[no_mangle]
unsafe extern "C" fn bt_export_sample_rates(rates: *mut u32, capacity: usize) -> usize {
    copy_list(&WavExportProfile::SAMPLE_RATES, rates, capacity)
}

#[no_mangle]
unsafe extern "C" fn bt_export_bit_depths(bits: *mut u32, capacity: usize) -> usize {
    let every = WavSampleFormat::ALL.map(|format| u32::from(format.bits_per_sample()));
    copy_list(&every, bits, capacity)
}

unsafe fn folder<'a>(directory: *const c_char) -> Option<&'a Path> {
    if directory.is_null() {
        return None;
    }
    let directory = CStr::from_ptr(directory).to_str().ok()?;
    (!directory.is_empty()).then(|| Path::new(directory))
}

/// The paths as C reads them. Without the files when one of them cannot be told to C.
fn for_c(paths: Vec<PathBuf>) -> Option<Vec<CString>> {
    let told: Option<_> = paths
        .iter()
        .map(|path| CString::new(path.to_str()?).ok())
        .collect();
    if told.is_none() {
        for path in &paths {
            let _ = std::fs::remove_file(path);
        }
    }
    told
}

#[no_mangle]
unsafe extern "C" fn bt_clip_write(
    clip: *const BtClip,
    directory: *const c_char,
    sample_rate: u32,
    bits_per_sample: u32,
    wide_mode: u32,
    error_out: *mut *mut c_char,
) -> *mut BtClipFiles {
    let write = || -> Result<BtClipFiles, String> {
        let output = folder(directory).ok_or("Invalid export folder")?;
        let sample_format =
            WavSampleFormat::from_bits_per_sample(bits_per_sample).ok_or("Invalid WAV encoding")?;
        let wide_mode = match wide_mode {
            0 => WideExportMode::BinauralFiles,
            1 => WideExportMode::MonoFiles,
            2 => WideExportMode::Multichannel,
            3 => WideExportMode::BinauralMix,
            _ => return Err("Invalid multichannel export mode".into()),
        };
        let profile = WavExportProfile {
            sample_rate,
            sample_format,
        };
        let ClipFiles {
            paths,
            lanes,
            objects_in_mono,
        } = with_clip(clip, |clip| clip.write(output, profile, wide_mode))?
            .map_err(|error| error.to_string())?;
        Ok(BtClipFiles {
            paths: for_c(paths).ok_or("Export path is not valid UTF-8")?,
            lanes,
            objects_in_mono,
        })
    };
    let (files, reason) = match write() {
        Ok(files) => (Box::into_raw(Box::new(files)), ptr::null_mut()),
        Err(reason) => {
            let reason = CString::new(reason.replace('\0', " "));
            (
                ptr::null_mut(),
                reason.map_or(ptr::null_mut(), CString::into_raw),
            )
        }
    };
    if let Some(error_out) = error_out.as_mut() {
        *error_out = reason;
    } else if !reason.is_null() {
        drop(CString::from_raw(reason));
    }
    files
}

#[no_mangle]
unsafe extern "C" fn bt_clip_files_count(files: *const BtClipFiles) -> usize {
    files.as_ref().map_or(0, |files| files.paths.len())
}

#[no_mangle]
unsafe extern "C" fn bt_clip_file(files: *const BtClipFiles, index: usize) -> *const c_char {
    files
        .as_ref()
        .and_then(|files| files.paths.get(index))
        .map_or(ptr::null(), |path| path.as_ptr())
}

#[no_mangle]
unsafe extern "C" fn bt_clip_file_lane(files: *const BtClipFiles, index: usize) -> u32 {
    files
        .as_ref()
        .and_then(|files| files.lanes.get(index))
        .map_or(u32::MAX, |&lane| lane as u32)
}

#[no_mangle]
unsafe extern "C" fn bt_clip_files_objects_in_mono(files: *const BtClipFiles) -> u32 {
    files
        .as_ref()
        .map_or(0, |files| u32::from(files.objects_in_mono))
}

#[no_mangle]
unsafe extern "C" fn bt_clip_files_free(files: *mut BtClipFiles) {
    if !files.is_null() {
        drop(Box::from_raw(files));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Capture, DurationChoice, Position, PositionKey, PositionTrack};
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A lane of one channel, one of two, and one of three speakers and two objects. Channel
    /// `n` of a lane holds `(n + 1) / 16`.
    fn capture() -> FrozenCapture {
        holding([1.0, 1.0, 2.0, 1.0, 2.0, 3.0, 4.0, 5.0])
    }

    /// The same lanes with these sixteenths in them.
    fn holding(frame: [f32; 8]) -> FrozenCapture {
        let mut capture =
            Capture::new_lanes(48_000, &[1, 2, 5], DurationChoice::Seconds10).unwrap();
        let frame = frame.map(|sample| sample / 16.0);
        capture.push_interleaved(&frame.repeat(480)).unwrap();
        capture.freeze()
    }

    fn group(id: &CStr, channels: u32, positioned: u32) -> BtChannelGroup {
        BtChannelGroup {
            id: id.as_ptr(),
            channels,
            positioned,
        }
    }

    fn groups() -> [BtChannelGroup; 2] {
        [group(c"speakers", 3, 0), group(c"objects", 2, 1)]
    }

    /// The lanes of [`capture`], the last with these groups.
    fn lanes(groups: &[BtChannelGroup]) -> [BtLane; 3] {
        let lane = |route, name: &CStr| BtLane {
            route,
            source_name: name.as_ptr(),
            channel_labels: ptr::null(),
            groups: ptr::null(),
            group_count: 0,
            shown_group: ptr::null(),
            hides_silent: 0,
            positions: ptr::null(),
        };
        let wide = BtLane {
            channel_labels: c"FL\tFC\tFR\tVoice\tRain".as_ptr(),
            groups: groups.as_ptr(),
            group_count: groups.len(),
            ..lane(7, c"Film")
        };
        [lane(2, c"Mic"), lane(5, c"Music"), wide]
    }

    fn clip(frozen: &FrozenCapture, lanes: &[BtLane], rows: &[BtRow]) -> BtClip {
        let held = frozen.frame_range();
        BtClip {
            frozen,
            lanes: lanes.as_ptr(),
            lane_count: lanes.len(),
            rows: rows.as_ptr(),
            row_count: rows.len(),
            first: held.start + 10,
            end: held.end - 10,
            fades: Fades::NONE,
            force_mono: 0,
            pair_binaural: 0,
        }
    }

    fn row(lane: u32, view: u32) -> BtRow {
        BtRow { lane, view }
    }

    /// The names that a clip writes without their dates and lengths, each with its lane, and
    /// whether objects were written in mono. Or why it writes nothing.
    fn write(clip: *const BtClip, wide_mode: u32) -> Result<(Vec<(String, u32)>, u32), String> {
        static FOLDERS: AtomicU32 = AtomicU32::new(0);
        let folder = std::env::temp_dir().join(format!(
            "backtracking-rows-ffi-{}-{}",
            std::process::id(),
            FOLDERS.fetch_add(1, Ordering::Relaxed)
        ));
        let directory = CString::new(folder.to_str().unwrap()).unwrap();
        let mut reason = ptr::null_mut();
        let written = unsafe {
            let files = bt_clip_write(clip, directory.as_ptr(), 48_000, 32, wide_mode, &mut reason);
            if files.is_null() {
                Err(CString::from_raw(reason).into_string().unwrap())
            } else {
                assert!(reason.is_null());
                let count = bt_clip_files_count(files);
                let named: Vec<_> = (0..count)
                    .map(|index| {
                        let path =
                            Path::new(CStr::from_ptr(bt_clip_file(files, index)).to_str().unwrap());
                        assert!(path.starts_with(&folder) && path.is_file(), "{path:?}");
                        let name = path.file_name().unwrap().to_str().unwrap();
                        let (source, taken) = name.split_once("_20").unwrap();
                        let end = &taken[taken.find('s').unwrap() + 1..];
                        (format!("{source}{end}"), bt_clip_file_lane(files, index))
                    })
                    .collect();
                assert!(bt_clip_file(files, count).is_null());
                assert_eq!(bt_clip_file_lane(files, count), u32::MAX);
                let in_mono = bt_clip_files_objects_in_mono(files);
                bt_clip_files_free(files);
                Ok((named, in_mono))
            }
        };
        let left = std::fs::read_dir(&folder).map_or(0, |files| files.count());
        assert_eq!(left, written.as_ref().map_or(0, |(files, _)| files.len()));
        let _ = std::fs::remove_dir_all(folder);
        written
    }

    /// The first frame that a clip plays.
    fn play(clip: *const BtClip) -> Option<[f32; 2]> {
        let slot = PreviewSlot::with_gate(crate::preview_ffi::local_gate());
        let playing = unsafe { bt_clip_play(clip, &slot) };
        // The slot is asked, and not rendered, so that no other Backtracking falls silent.
        let heard = slot.with_current(|preview| {
            let mut frame = [0.0; 2];
            assert_eq!(preview.render_interleaved(&mut frame, 2), 1);
            frame
        });
        assert_eq!(playing, i32::from(heard.is_some()));
        heard
    }

    fn near(heard: Option<[f32; 2]>, expected: [f32; 2]) -> bool {
        let near = |side: usize| heard.is_some_and(|h| (h[side] - expected[side]).abs() < 1e-6);
        near(0) && near(1)
    }

    #[test]
    fn rows_go_by_their_view_numbers() {
        for width in [1, 2, 5] {
            assert_eq!(lane_row(0, width), Some(LaneRow::Whole));
            let sides = (width == 2).then_some([LaneRow::Channel(0), LaneRow::Channel(1)]);
            assert_eq!(lane_row(1, width), sides.map(|sides| sides[0]));
            assert_eq!(lane_row(2, width), sides.map(|sides| sides[1]));
            let wide = width > 2;
            assert_eq!(lane_row(3, width), wide.then_some(LaneRow::Channel(0)));
            assert_eq!(lane_row(66, width), wide.then_some(LaneRow::Channel(63)));
            assert_eq!(lane_row(67, width), wide.then_some(LaneRow::Pair));
            assert_eq!(lane_row(68, width), wide.then_some(LaneRow::Pair));
            assert_eq!(lane_row(69, width), None);
        }
    }

    #[test]
    fn a_lane_shows_what_the_core_says() {
        let on_show = |groups: &[BtChannelGroup], width, asked: Option<&CStr>| unsafe {
            let asked = asked.map_or(ptr::null(), CStr::as_ptr);
            bt_group_on_show(groups.as_ptr(), groups.len(), width, asked)
        };
        let groups = groups();
        assert_eq!(on_show(&groups, 5, Some(c"objects")), 1);
        assert_eq!(on_show(&groups, 5, Some(c"gone")), 0);
        assert_eq!(on_show(&groups, 5, None), 0);
        assert_eq!(on_show(&groups, 4, Some(c"objects")), 0);
        assert_eq!(on_show(&groups, 2, None), -1);
        assert_eq!(on_show(&[], 5, None), -1);

        let shown =
            |labels: *const c_char, active| unsafe { bt_channels_on_show(labels, 6, active) };
        let labels = c"FL\tFR\tFC\tLFE\tLs\tRs".as_ptr();
        assert_eq!(shown(labels, 0b10_0111), 0b10_0111);
        assert_eq!(shown(labels, 0b00_0011), 0);
        // Channels without names are no front pair.
        assert_eq!(shown(ptr::null(), 0b00_0011), 0b00_0011);
        assert_eq!(shown(c"FL\tFR".as_ptr(), 0b00_0011), 0b00_0011);
    }

    #[test]
    fn a_clip_from_c_writes_the_rows_it_names() {
        let frozen = capture();
        let groups = groups();
        let mut lanes = lanes(&groups);
        let names = |lanes: &[BtLane], rows: &[BtRow], wide_mode| {
            let (files, _) = write(&clip(&frozen, lanes, rows), wide_mode).unwrap();
            files
        };
        let film = |end: &str| (format!("Backtracking_Film_C{end}"), 2);
        let [mic, music] = ["Backtracking_Mic_A.wav", "Backtracking_Music_B.wav"];
        // Without rows every lane is whole.
        let every = [
            (mic.to_owned(), 0),
            (music.to_owned(), 1),
            film(".wav"),
            film("-Stereo.wav"),
        ];
        assert_eq!(names(&lanes, &[], 2), every);
        assert_eq!(names(&lanes, &[row(1, 0)], 2), every[1..2]);
        assert_eq!(names(&lanes, &[row(1, 2)], 2), every[1..2]);
        assert_eq!(
            names(&lanes, &[row(2, 67), row(2, 6), row(2, 3), row(0, 0)], 1),
            [
                every[0].clone(),
                film("-Ch01_FL.wav"),
                film("-Ch04_Voice.wav"),
                film("-Stereo.wav")
            ]
        );
        // A lane held whole writes the group on show.
        lanes[2].shown_group = c"objects".as_ptr();
        let whole = [row(2, 0)];
        let shown = ["-Ch04_Voice.wav", "-Ch05_Rain.wav", "-Stereo.wav"].map(film);
        assert_eq!(names(&lanes, &whole, 1), shown);
        assert_eq!(names(&lanes, &whole, 0)[0], shown[0]);
        assert_eq!(names(&lanes, &whole, 3)[..2], shown[..2]);
        // Of those that sound, when it hides the others.
        lanes[2].hides_silent = 1;
        let quiet = holding([1.0, 1.0, 1.0, 1.0, 0.0, 0.0, 4.0, 0.0]);
        let (files, _) = write(&clip(&quiet, &lanes, &whole), 1).unwrap();
        assert_eq!(files, ["-Ch04_Voice.wav", "-Stereo.wav"].map(film));
        // Channels without a name for each go by their numbers.
        lanes[2].channel_labels = c"FL\tFC".as_ptr();
        assert_eq!(names(&lanes, &whole, 1)[0], film("-Ch04_Channel 4.wav"));
    }

    #[test]
    fn positions_and_settings_reach_the_core() {
        let frozen = capture();
        let held = frozen.frame_range();
        let mut positions = PositionTrack::new();
        for (frame, x) in [(held.start, -0.8), (held.end, 0.8)] {
            let position = Position {
                x,
                y: 0.5,
                z: 0.0,
                size: 0.0,
                gain: 1.0,
            };
            positions.insert(3, PositionKey { frame, position });
        }
        let positions = positions.freeze();
        let groups = groups();
        let mut lanes = lanes(&groups);
        let rows = [row(2, 6), row(2, 7)];
        assert_eq!(write(&clip(&frozen, &lanes, &rows), 0).unwrap().1, 1);
        lanes[2].positions = &positions;
        let (files, in_mono) = write(&clip(&frozen, &lanes, &rows), 0).unwrap();
        let ends = [
            "-Ch04_Voice_binaural.wav",
            "-Ch05_Rain.wav",
            "-Positions.json",
        ];
        assert_eq!(files.len(), 3);
        for (file, end) in files.iter().zip(ends) {
            assert_eq!(*file, (format!("Backtracking_Film_C{end}"), 2));
        }
        assert_eq!(in_mono, 1, "Rain has no position");
        assert_eq!(write(&clip(&frozen, &lanes, &rows[..1]), 0).unwrap().1, 0);

        let pair = [row(2, 68)];
        let mut asked = clip(&frozen, &lanes, &pair);
        assert!(write(&asked, 1).unwrap().0[0].0.ends_with("-Stereo.wav"));
        asked.pair_binaural = 1;
        assert!(write(&asked, 1).unwrap().0[0].0.ends_with("-Binaural.wav"));

        let stereo = [row(1, 0)];
        let mut asked = clip(&frozen, &lanes, &stereo);
        assert!(near(play(&asked), [1.0 / 16.0, 2.0 / 16.0]));
        asked.force_mono = 1;
        assert!(near(play(&asked), [1.5 / 16.0; 2]));
        asked.fades = Fades::new(100, 0);
        assert!(near(play(&asked), [0.0; 2]));
    }

    #[test]
    fn a_clip_from_c_plays_the_rows_it_names() {
        let frozen = capture();
        let groups = groups();
        let lanes = lanes(&groups);
        let heard = |rows: &[BtRow]| play(&clip(&frozen, &lanes, rows));
        let sum = |parts: &[[BtRow; 1]]| {
            parts.iter().fold([0.0; 2], |sum, part| {
                let part = heard(part).unwrap();
                [sum[0] + part[0], sum[1] + part[1]]
            })
        };
        assert!(near(heard(&[row(1, 1)]), [1.0 / 16.0, 0.0]));
        assert!(near(heard(&[row(1, 2)]), [0.0, 2.0 / 16.0]));
        let left = heard(&[row(2, 3)]).unwrap();
        assert!(left[0] > 0.03 && left[1] == 0.0, "{left:?}");
        // The lanes at both ends without the one between them, and the pair with an object.
        let ends = sum(&[[row(0, 0)], [row(2, 67)]]);
        assert!(near(heard(&[row(0, 0), row(2, 67)]), ends));
        let both = sum(&[[row(2, 67)], [row(2, 6)]]);
        assert!(near(heard(&[row(2, 67), row(2, 6)]), both));
        let every = sum(&[[row(0, 0)], [row(1, 0)], [row(2, 0)]]);
        assert!(near(heard(&[]), every));
    }

    #[test]
    fn the_export_lists_are_copied_as_far_as_they_fit() {
        unsafe {
            let count = bt_export_sample_rates(ptr::null_mut(), 0);
            let mut rates = vec![0; count + 1];
            assert_eq!(
                bt_export_sample_rates(rates.as_mut_ptr(), rates.len()),
                count
            );
            assert_eq!(rates.pop(), Some(0));
            assert_eq!(rates, WavExportProfile::SAMPLE_RATES);

            let mut bits = [0; 4];
            assert_eq!(bt_export_bit_depths(bits.as_mut_ptr(), 2), 3);
            assert_eq!(bits, [16, 24, 0, 0]);
            assert_eq!(bt_export_bit_depths(bits.as_mut_ptr(), 4), 3);
            assert_eq!(bits, [16, 24, 32, 0]);
        }
    }

    #[test]
    fn what_cannot_be_a_clip_gives_a_reason_and_no_file() {
        let frozen = capture();
        let groups = groups();
        let lanes = lanes(&groups);
        let reason = |clip: &BtClip| {
            assert_eq!(play(clip), None);
            write(clip, 1).unwrap_err()
        };
        let rows = "The selected rows do not match this capture";
        for wrong in [
            row(3, 0),
            row(0, 1),
            row(1, 3),
            row(2, 1),
            row(2, 8),
            row(2, 69),
        ] {
            let wrong = [row(1, 0), wrong];
            assert_eq!(reason(&clip(&frozen, &lanes, &wrong)), rows);
        }
        assert_eq!(
            reason(&clip(&frozen, &lanes[..2], &[])),
            "Invalid capture lanes"
        );
        let mut early = clip(&frozen, &lanes, &[]);
        early.end = frozen.frame_range().end + 1;
        assert_eq!(reason(&early), "The selected audio is unavailable.");
        let mut gone = clip(&frozen, &lanes, &[]);
        gone.frozen = ptr::null();
        assert_eq!(reason(&gone), "Invalid capture lanes");
        assert_eq!(write(ptr::null(), 1).unwrap_err(), "Invalid capture lanes");

        let good = clip(&frozen, &lanes, &[]);
        assert_eq!(
            write(&good, 4).unwrap_err(),
            "Invalid multichannel export mode"
        );
        unsafe {
            assert_eq!(bt_clip_play(&good, ptr::null()), 0);
            // Nobody has to take the reason.
            let nowhere = ptr::null_mut();
            assert!(bt_clip_write(&good, c"".as_ptr(), 48_000, 32, 1, nowhere).is_null());
            assert!(bt_clip_write(&good, c"x".as_ptr(), 48_000, 8, 1, nowhere).is_null());
            assert_eq!(bt_clip_files_count(ptr::null()), 0);
            assert!(bt_clip_file(ptr::null(), 0).is_null());
            assert_eq!(bt_clip_files_objects_in_mono(ptr::null()), 0);
            bt_clip_files_free(ptr::null_mut());
        }
    }

    #[test]
    fn rows_are_drawn_from_their_channels() {
        let frozen = capture();
        let groups = groups();
        let lanes = lanes(&groups);
        let held = frozen.frame_range();
        let drawn = |row: (u32, u32), lane: *const BtLane| unsafe {
            let (mut low, mut high) = ([9.0; 2], [9.0; 2]);
            let row = BtRow {
                lane: row.0,
                view: row.1,
            };
            let (low_out, high_out) = (low.as_mut_ptr(), high.as_mut_ptr());
            bt_frozen_waveform(
                &frozen, row, lane, held.start, held.end, low_out, high_out, 2,
            );
            assert_eq!(low, high);
            assert_eq!(low[0], low[1]);
            low[0]
        };
        for (view, channel) in [(3, 1.0), (7, 5.0)] {
            assert_eq!(drawn((2, view), &lanes[2]), channel / 16.0);
        }
        assert_eq!(drawn((1, 2), ptr::null()), 2.0 / 16.0);
        // The pair is of the speakers, and without groups of every channel.
        let pair = play(&clip(&frozen, &lanes, &[row(2, 67)])).unwrap();
        assert!((drawn((2, 67), &lanes[2]) - pair[0]).abs() < 1e-6);
        assert!((drawn((2, 68), &lanes[2]) - pair[1]).abs() < 1e-6);
        assert!((drawn((2, 67), ptr::null()) - pair[0]).abs() > 0.01);
        // Nothing is drawn of what is not there.
        assert_eq!(drawn((3, 0), ptr::null()), 9.0);
    }

    #[test]
    fn rows_are_coloured_by_their_channels() {
        // Only the last channel of lane C sounds, which is an object.
        let mut capture =
            Capture::new_lanes(48_000, &[1, 2, 5], DurationChoice::Seconds10).unwrap();
        let samples: Vec<f32> = (0..4_800)
            .flat_map(|frame| {
                [
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    (frame as f32 * 0.13).sin(),
                ]
            })
            .collect();
        capture.push_interleaved(&samples).unwrap();
        let frozen = capture.freeze();
        let groups = groups();
        let lanes = lanes(&groups);
        let held = frozen.frame_range();
        let sounds = |row, lane: *const BtLane| unsafe {
            let mut energies = [[9.0; SPECTRUM_BANDS]; 2];
            let out = energies.as_mut_ptr();
            bt_frozen_spectrum(&frozen, row, lane, held.start, held.end, out, 2);
            energies.iter().flatten().any(|&energy| energy > 0.0)
        };
        assert!(sounds(row(2, 7), &lanes[2]));
        assert!(!sounds(row(2, 6), &lanes[2]));
        assert!(!sounds(row(1, 1), ptr::null()));
        // The pair is of the speakers, and without groups of every channel.
        assert!(!sounds(row(2, 67), &lanes[2]));
        assert!(sounds(row(2, 67), ptr::null()));
    }
}
