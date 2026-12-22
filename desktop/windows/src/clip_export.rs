//! Writes the files of a clip, for a drag-out and for every save.

use std::io;
use std::path::{Path, PathBuf};

use backtracking_core::WavExportProfile;
use backtracking_core::rows::{Clip, ClipFiles};

use crate::addons::AddonHandle;
use crate::preferences::WideExportMode;

/// Writes `clip` below `output` and tells the add-ons of its files. When one cannot be written,
/// none of them stays.
pub(crate) fn write(
    clip: &Clip<'_>,
    output: &Path,
    profile: WavExportProfile,
    wide_mode: WideExportMode,
    addons: Option<&AddonHandle>,
) -> io::Result<ClipFiles> {
    let mut files = clip.write(output, profile, wide_mode.into())?;
    // Add-ons and native file drags need absolute paths.
    let absolute: io::Result<Vec<PathBuf>> = files.paths.iter().map(dunce::canonicalize).collect();
    match absolute {
        Ok(paths) => files.paths = paths,
        Err(error) => {
            files.remove();
            return Err(error);
        }
    }
    if let (Some(addons), Some(lane)) = (addons, clip.lanes.first()) {
        let rate = u128::from(lane.track.sample_rate());
        let source_frames = u128::from(clip.frames.end - clip.frames.start);
        let output_frames = ((source_frames * u128::from(profile.sample_rate) + rate / 2) / rate)
            .max(u128::from(source_frames != 0)) as u64;
        let _ = addons.clip_exported(files.paths.clone(), profile.sample_rate, output_frames);
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use backtracking_core::rows::{ClipLane, RowChoice};
    use backtracking_core::wide_export::{WideExportGroup, WideRowExport, export_wide_track};
    use backtracking_core::{
        ChannelRoute, Fades, FrozenPositionTrack, FrozenTrack, TakeLabel, TrackAudio,
    };
    use std::ops::Range;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let name = format!("backtracking-wide-export-{}-{nonce}", std::process::id());
            Self(std::env::temp_dir().join(name))
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    // A virtual frozen lane repeats the same 500 Hz tone. It makes the exporter's
    // memory visible separately from the recorder's ten minutes of retained audio.
    struct Tone {
        width: usize,
        frames: usize,
        cycle: Vec<f32>,
    }
    impl Tone {
        fn new(width: usize, frames: usize) -> Self {
            let cycle = (0..96)
                .flat_map(|i| {
                    std::iter::repeat_n(
                        (std::f64::consts::TAU * (i as f64 + 0.25) / 96.).sin() as f32 * 0.02,
                        width,
                    )
                })
                .collect();
            Self {
                width,
                frames,
                cycle,
            }
        }
    }
    impl TrackAudio for Tone {
        fn channels(&self) -> usize {
            self.width
        }
        fn sample_rate(&self) -> u32 {
            48000
        }
        fn frame_range(&self) -> Range<u64> {
            0..self.frames as u64
        }
        fn read_frames(&self, first: usize, mut output: &mut [f32]) -> bool {
            if first + output.len() / self.width > self.frames {
                return false;
            }
            let mut start = (first % 96) * self.width;
            while !output.is_empty() {
                let count = output.len().min(self.cycle.len() - start);
                output[..count].copy_from_slice(&self.cycle[start..start + count]);
                output = &mut output[count..];
                start = 0;
            }
            true
        }
    }

    fn moving_positions(channels: Range<usize>, frames: usize) -> FrozenPositionTrack {
        let mut positions = backtracking_core::PositionTrack::new();
        for c in channels {
            for frame in (0..=frames + 960).step_by(960) {
                let angle = std::f64::consts::TAU * frame as f64 / 192000.;
                positions.insert(
                    c,
                    backtracking_core::PositionKey {
                        frame: frame as u64,
                        position: backtracking_core::Position {
                            x: angle.sin(),
                            y: angle.cos(),
                            z: 0.,
                            size: 0.,
                            gain: 1.,
                        },
                    },
                );
            }
        }
        positions.freeze()
    }

    fn wav_window(path: &Path, offset: usize, count: usize) -> (usize, Vec<f32>) {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(path).unwrap();
        file.seek(SeekFrom::Start(22)).unwrap();
        let mut width = [0; 2];
        file.read_exact(&mut width).unwrap();
        let width = u16::from_le_bytes(width) as usize;
        file.seek(SeekFrom::Start(12)).unwrap();
        loop {
            let mut header = [0; 8];
            file.read_exact(&mut header).unwrap();
            let bytes = u32::from_le_bytes(header[4..].try_into().unwrap());
            if &header[..4] == b"data" {
                assert!(offset + count <= bytes as usize / (4 * width));
                break;
            }
            file.seek(SeekFrom::Current(i64::from(bytes + bytes % 2)))
                .unwrap();
        }
        file.seek(SeekFrom::Current((offset * width * 4) as i64))
            .unwrap();
        let mut data = vec![0; count * width * 4];
        file.read_exact(&mut data).unwrap();
        (
            width,
            data.as_chunks::<4>()
                .0
                .iter()
                .map(|&bytes| f32::from_le_bytes(bytes))
                .collect(),
        )
    }

    #[test]
    #[ignore = "run each release workload in its own process to measure peak working set"]
    fn export_benchmark() {
        let seconds = std::env::var("W3B_SECONDS")
            .unwrap()
            .parse::<usize>()
            .unwrap();
        let moving = std::env::var("W3B_MOVING").as_deref() == Ok("1");
        let mode = WideExportMode::ALL
            .into_iter()
            .find(|m| m.preference() == std::env::var("W3B_MODE").unwrap())
            .unwrap();
        let folder = Folder::new();
        let width = std::env::var("W3B_WIDTH")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(if moving { 16 } else { 12 });
        let tone = Tone::new(width, seconds * 48000);
        let names = [
            "FL", "FR", "FC", "LFE", "Ls", "Rs", "Lb", "Rb", "Ltf", "Rtf", "Ltr", "Rtr",
        ];
        let labels: Vec<String> = (0..width)
            .map(|i| {
                if moving {
                    format!("Object {}", i + 1)
                } else {
                    names[i % names.len()].into()
                }
            })
            .collect();
        let group = WideExportGroup {
            channels: 0..width,
            labels: &labels,
            positioned: moving,
        };
        let positions = moving.then(|| moving_positions(0..width, tone.frames));
        let start = std::time::Instant::now();
        let result = export_wide_track(
            &folder.0,
            &tone,
            0..tone.frames,
            Fades::NONE,
            WavExportProfile::default(),
            &TakeLabel::default(),
            None,
            Some(&group),
            mode.into(),
            &WideRowExport {
                channels: None,
                pair: !moving,
                pair_binaural: false,
                bed: None,
                positions: positions.as_ref(),
            },
        )
        .unwrap();
        let elapsed = start.elapsed();
        let mut worst = 0f64;
        let mut zeros = 0;
        let mut crossings = (usize::MAX, 0usize);
        for path in result
            .paths
            .iter()
            .filter(|p| p.extension().unwrap() == "wav")
        {
            for first in [4096, tone.frames / 2, tone.frames - 960] {
                let (channels, samples) = wav_window(path, first, 960);
                for side in 0..channels {
                    let mut sq = 0.;
                    let mut peak = 0f64;
                    let mut last = None;
                    let mut previous = samples[side];
                    for (i, &x) in samples[side..].iter().step_by(channels).enumerate() {
                        assert!(x.is_finite());
                        zeros += usize::from(x == 0.);
                        peak = peak.max(x.abs() as f64);
                        sq += f64::from(x).powi(2);
                        if x.is_sign_negative() != previous.is_sign_negative() {
                            if let Some(old) = last {
                                crossings = (crossings.0.min(i - old), crossings.1.max(i - old));
                            }
                            last = Some(i);
                        }
                        previous = x;
                    }
                    worst = worst
                        .max(((sq / 960.).sqrt() / peak - std::f64::consts::FRAC_1_SQRT_2).abs());
                }
            }
        }
        println!(
            "BENCH {seconds} {width} {mode:?} seconds={:.6} files={} max_rms_peak_error={worst:.8} zeros={zeros} crossing_spacing={crossings:?}",
            elapsed.as_secs_f64(),
            result.paths.len()
        );
        if !moving {
            assert!(worst < 0.001 && zeros == 0 && crossings == (48, 48));
        }
    }

    #[test]
    fn positions_match_memory_preview_and_sum_to_the_mix() {
        use backtracking_core::{
            Preview,
            waveform::{PairGroup, PreviewLane},
        };
        let folder = Folder::new();
        let tone = Tone::new(4, 192100);
        let mut samples = vec![0.; 4 * tone.frames];
        assert!(tone.read_frames(0, &mut samples));
        let track = FrozenTrack::from_interleaved(48000, 4, 0, &samples).unwrap();
        let positions = moving_positions(1..3, tone.frames);
        let labels = ["Moving 1", "Moving 2", "Unknown"].map(String::from);
        let group = WideExportGroup {
            channels: 1..4,
            labels: &labels,
            positioned: true,
        };
        let frames = 503..191773;
        let fades = Fades::new(93, 109);
        let row = WideRowExport {
            channels: None,
            pair: false,
            pair_binaural: false,
            bed: None,
            positions: Some(&positions),
        };
        let export = |mode: WideExportMode| {
            export_wide_track(
                &folder.0,
                &track,
                frames.clone(),
                fades,
                WavExportProfile::default(),
                &TakeLabel::default(),
                None,
                Some(&group),
                mode.into(),
                &row,
            )
            .unwrap()
        };
        let files = export(WideExportMode::BinauralFiles);
        assert!(files.objects_in_mono);
        let names = file_names(&files.paths);
        assert!(names[0].ends_with("-Ch02_Moving 1_binaural.wav"));
        assert!(names[2].ends_with("-Ch04_Unknown.wav"));
        assert!(
            names
                .iter()
                .all(|n| backtracking_core::is_export_file_name(n))
        );
        let mix = export(WideExportMode::BinauralMix);
        assert!(mix.objects_in_mono);
        assert!(file_names(&mix.paths)[1].ends_with("-Mix-Binaural.wav"));
        let json: serde_json::Value =
            serde_json::from_reader(std::fs::File::open(files.paths.last().unwrap()).unwrap())
                .unwrap();
        assert_eq!(json["frames"], frames.len());
        assert_eq!(json["sample_rate"], 48000);
        let channels = json["channels"].as_array().unwrap();
        assert_eq!(channels.len(), 2);
        for (i, channel) in channels.iter().enumerate() {
            assert_eq!(channel["file"], names[i]);
            assert_eq!(channel["channel"], i + 2);
            let keys = channel["keys"].as_array().unwrap();
            assert_eq!(keys[0]["frame"], 0);
            assert_eq!(keys.last().unwrap()["frame"], frames.len() - 1);
            for key in keys {
                let frame = frames.start + key["frame"].as_u64().unwrap() as usize;
                let angle = std::f64::consts::TAU * frame as f64 / 192000.;
                assert!((key["x"].as_f64().unwrap() - angle.sin()).abs() < 0.0002);
                assert!((key["y"].as_f64().unwrap() - angle.cos()).abs() < 0.0002);
            }
        }
        let (width, actual) = wav_window(&mix.paths[1], 0, frames.len());
        assert_eq!(width, 2);
        let group = PairGroup::new(1, &labels).unwrap();
        let lanes = [PreviewLane {
            track: &track,
            route: ChannelRoute::Merged,
            group: Some(&group),
            selected: Some(&[1, 2]),
        }];
        let preview = Preview::with_positions(
            &lanes,
            frames.start as u64..frames.end as u64,
            None,
            false,
            fades,
            &[Some(&positions), None],
        )
        .unwrap();
        let mut rendered = vec![0.; actual.len()];
        assert_eq!(preview.render_interleaved(&mut rendered, 2), frames.len());
        assert_eq!(rendered, actual);
        let (_, a) = wav_window(&files.paths[0], 0, frames.len());
        let (_, b) = wav_window(&files.paths[1], 0, frames.len());
        assert!(
            a.iter()
                .zip(&b)
                .zip(&actual)
                .all(|((&a, &b), &mix)| (mix - a - b).abs() < 1e-6)
        );
        for (frame, ear) in [(48000, 1), (144000, 0)] {
            let mut power = [0.; 2];
            for pair in a[(frame - frames.start) * 2..][..1920].as_chunks::<2>().0 {
                for i in 0..2 {
                    power[i] += pair[i] * pair[i];
                }
            }
            assert!(power[ear] > power[1 - ear]);
        }
        for path in files.paths.iter().take(3).chain(mix.paths.iter().take(2)) {
            for offset in [0, frames.len() - 1] {
                assert!(wav_window(path, offset, 1).1.iter().all(|&x| x == 0.));
            }
        }
    }

    fn file_names(paths: &[PathBuf]) -> Vec<String> {
        paths
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn the_files_of_a_clip_are_named_by_their_absolute_paths() {
        let folder = Folder::new();
        let track = FrozenTrack::from_interleaved(48_000, 2, 0, &[0.5; 200]).unwrap();
        let clip = Clip {
            lanes: vec![ClipLane {
                lane: 0,
                name: "",
                track: &track,
                route: ChannelRoute::Merged,
                groups: &[],
                shown: None,
                rows: Some(RowChoice::default()),
                hides_silent: false,
                positions: None,
            }],
            frames: 0..100,
            fades: Fades::NONE,
            force_mono: false,
            pair_binaural: false,
        };
        std::fs::create_dir_all(folder.0.join("inner")).unwrap();
        let files = write(
            &clip,
            &folder.0.join("inner").join("..").join("takes"),
            WavExportProfile::default(),
            WideExportMode::MonoFiles,
            None,
        )
        .unwrap();
        let takes = dunce::canonicalize(folder.0.join("takes")).unwrap();
        assert_eq!(files.paths.len(), 1);
        assert_eq!(files.paths[0].parent(), Some(takes.as_path()));
        assert!(files.paths[0].is_file());
    }
}
