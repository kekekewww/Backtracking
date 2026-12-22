//! System fonts for the text the built-in typeface cannot draw.
//!
//! It covers Latin, Greek and Cyrillic. The Chinese windows need more, and device names, folder
//! paths and system error messages can be in any language: a character without a glyph shows as
//! an empty box. The fonts that Windows and macOS ship fill the gaps. They are mapped, not read:
//! a CJK font is tens of megabytes, and a mapping leaves it in the file cache and touches only
//! the pages a glyph needs.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use backtracking_core::waveform;

#[cfg_attr(windows, path = "system_fonts/windows.rs")]
#[cfg_attr(target_os = "macos", path = "system_fonts/macos.rs")]
mod platform;

/// A whole file mapped read-only for as long as this value lives.
struct MappedFile {
    view: *const u8,
    length: usize,
}

// The view is read-only and never remapped, so any thread may read it.
unsafe impl Send for MappedFile {}
unsafe impl Sync for MappedFile {}

impl MappedFile {
    fn open(path: &Path) -> Option<Self> {
        let file = File::open(path).ok()?;
        let length = usize::try_from(file.metadata().ok()?.len()).ok()?;
        // An empty file cannot be mapped, and is not a font either.
        if length == 0 {
            return None;
        }
        platform::map(&file, length).map(|view| Self { view, length })
    }
}

impl AsRef<[u8]> for MappedFile {
    fn as_ref(&self) -> &[u8] {
        // The view covers `length` bytes and stays mapped until `self` is dropped.
        unsafe { std::slice::from_raw_parts(self.view, self.length) }
    }
}

impl Drop for MappedFile {
    fn drop(&mut self) {
        // Nothing else holds the view that `map` returned.
        unsafe { platform::unmap(self.view, self.length) }
    }
}

/// Whether `bytes` begin as a font file does. egui ends the program over one that does not.
fn is_font(bytes: &[u8]) -> bool {
    const TRUE_TYPE: &[u8] = &[0, 1, 0, 0];
    [TRUE_TYPE, b"true", b"OTTO", b"ttcf"]
        .iter()
        .any(|kind| bytes.starts_with(kind))
}

/// Appends every installed fallback font to the end of every family in `fonts`, so the
/// app's own typefaces still draw whatever they can. The app's bold family gets each
/// font's bold file where the system has one.
pub fn add_system_font_fallbacks(fonts: &mut egui::FontDefinitions) {
    let folder = platform::fonts_folder();
    let bold_family = egui::FontFamily::Name(waveform::HINT_BOLD_FAMILY.into());
    let wants_bold = fonts.families.contains_key(&bold_family);
    let mut map = |file: &str| {
        let mapped = MappedFile::open(&folder.join(file)).filter(|file| is_font(file.as_ref()))?;
        let name = format!("system-{file}");
        fonts
            .font_data
            .insert(name.clone(), Arc::new(egui::FontData::from_blob(Arc::new(mapped), 0)));
        Some(name)
    };
    let mut added = Vec::new();
    for file in platform::fallbacks() {
        let Some(regular) = map(file) else {
            continue;
        };
        let bold = platform::BOLD
            .iter()
            .find(|(of, _)| *of == file)
            .filter(|_| wants_bold)
            .and_then(|(_, bold)| map(bold));
        added.push((regular, bold));
    }
    for (family, names) in &mut fonts.families {
        for (regular, bold) in &added {
            let name = match bold {
                Some(bold) if *family == bold_family => bold,
                _ => regular,
            };
            names.push(name.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use egui::epaint::text::{Fonts, TextOptions};

    use super::*;

    #[test]
    fn a_mapped_file_reads_back_its_bytes_and_bad_files_are_skipped() {
        let folder = std::env::temp_dir().join(format!("backtracking-fonts-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("bytes.bin");
        let bytes: Vec<u8> = (0..=255).cycle().take(70_000).collect();
        std::fs::write(&path, &bytes).unwrap();

        let mapped = MappedFile::open(&path).expect("map an ordinary file");
        assert_eq!(mapped.as_ref(), bytes.as_slice());
        assert!(!is_font(mapped.as_ref()));
        drop(mapped);

        let empty = folder.join("empty.bin");
        std::fs::write(&empty, []).unwrap();
        assert!(MappedFile::open(&empty).is_none());
        assert!(MappedFile::open(&folder.join("missing.bin")).is_none());
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn fallbacks_come_after_the_apps_own_fonts_in_every_family() {
        let mut fonts = egui::FontDefinitions::default();
        let own: Vec<_> = fonts
            .families
            .iter()
            .map(|(family, names)| (family.clone(), names.clone()))
            .collect();
        add_system_font_fallbacks(&mut fonts);

        // Every system the apps run on ships the first of them.
        let first = format!("system-{}", platform::fallbacks()[0]);
        assert!(fonts.font_data.contains_key(&first));
        for (family, before) in own {
            let after = &fonts.families[&family];
            assert_eq!(after[..before.len()], before[..], "{family:?}");
            assert!(after[before.len()..].contains(&first), "{family:?}");
            assert!(after[before.len()..].iter().all(|name| name.starts_with("system-")));
        }
    }

    #[test]
    fn the_bold_family_falls_back_on_bold_files_and_no_other_family_does() {
        let mut fonts = egui::FontDefinitions::default();
        let bold = egui::FontFamily::Name(waveform::HINT_BOLD_FAMILY.into());
        fonts.families.insert(bold.clone(), Vec::new());
        let own = fonts.families[&egui::FontFamily::Proportional].len();
        add_system_font_fallbacks(&mut fonts);

        let proportional = &fonts.families[&egui::FontFamily::Proportional][own..];
        let names = &fonts.families[&bold];
        // One fallback for each regular one, in the same order of languages.
        assert_eq!(names.len(), proportional.len());
        let installed = |file: &str| platform::fonts_folder().join(file).exists();
        for (name, regular) in names.iter().zip(proportional) {
            let file = &regular["system-".len()..];
            match platform::BOLD.iter().find(|(of, _)| *of == file) {
                Some((_, bold)) if installed(bold) => assert_eq!(name, &format!("system-{bold}")),
                _ => assert_eq!(name, regular),
            }
        }
        for (family, names) in &fonts.families {
            if *family != bold {
                let bold_names = platform::BOLD.map(|(_, file)| format!("system-{file}"));
                assert!(
                    names.iter().all(|name| !bold_names.contains(name)),
                    "{family:?}"
                );
            }
        }
    }

    /// The windows are in Chinese, and a folder or a track can be named in Japanese or Korean.
    #[test]
    fn the_system_fonts_draw_chinese_japanese_and_korean() {
        let mut definitions = egui::FontDefinitions::default();
        let bold = egui::FontFamily::Name(waveform::HINT_BOLD_FAMILY.into());
        let own = definitions.families[&egui::FontFamily::Proportional].clone();
        definitions.families.insert(bold.clone(), own);
        add_system_font_fallbacks(&mut definitions);
        // How much of the atlas is drawn on. A glyph adds to it once, if it has an outline.
        let ink = |fonts: &Fonts| {
            let image = fonts.image();
            image
                .pixels
                .iter()
                .map(|pixel| u64::from(pixel.a()))
                .sum::<u64>()
        };
        for family in [
            egui::FontFamily::Proportional,
            egui::FontFamily::Monospace,
            bold,
        ] {
            let mut fonts = Fonts::new(TextOptions::default(), definitions.clone());
            let font = egui::FontId::new(24.0, family);
            for letter in "暫停擷取儲存快照匯出插件設备录音録デバイス트랙".chars()
            {
                assert!(fonts.has_glyph(&font, letter), "{letter} in {font:?}");
                let before = ink(&fonts);
                fonts.with_pixels_per_point(1.0).layout_no_wrap(
                    letter.to_string(),
                    font.clone(),
                    egui::Color32::WHITE,
                );
                let drawn = ink(&fonts) - before;
                assert!(drawn > 40 * 255, "{letter} in {font:?}: {drawn}");
            }
        }
    }
}
