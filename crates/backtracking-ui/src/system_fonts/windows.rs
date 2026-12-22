//! The fonts of Windows.

use std::fs::File;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::ptr::null;

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READONLY,
    UnmapViewOfFile,
};

const SEGOE: &str = "segoeui.ttf";
const TRADITIONAL_CHINESE: &str = "msjh.ttc";
const SIMPLIFIED_CHINESE: &str = "msyh.ttc";
const JAPANESE: &str = "YuGothM.ttc";
const KOREAN: &str = "malgun.ttf";

/// The bold file Windows ships beside each fallback. The app's bold face covers Latin only,
/// so without these a heading in Chinese, Japanese or Korean is drawn in the regular weight.
pub(super) const BOLD: [(&str, &str); 5] = [
    (SEGOE, "segoeuib.ttf"),
    (TRADITIONAL_CHINESE, "msjhbd.ttc"),
    (SIMPLIFIED_CHINESE, "msyhbd.ttc"),
    (JAPANESE, "YuGothB.ttc"),
    (KOREAN, "malgunbd.ttf"),
];

/// Maps the whole of `file`, which is not empty.
pub(super) fn map(file: &File, _length: usize) -> Option<*const u8> {
    unsafe {
        let mapping = CreateFileMappingW(
            file.as_raw_handle().cast(),
            null(),
            PAGE_READONLY,
            0,
            0,
            null(),
        );
        if mapping.is_null() {
            return None;
        }
        let view = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0);
        // The view keeps the mapping alive, and the mapping keeps the file.
        CloseHandle(mapping);
        (!view.Value.is_null()).then(|| view.Value.cast_const().cast())
    }
}

/// # Safety
/// `view` came from [`map`], and nothing reads it afterwards.
pub(super) unsafe fn unmap(view: *const u8, _length: usize) {
    unsafe {
        UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
            Value: view.cast_mut().cast(),
        });
    }
}

pub(super) fn fonts_folder() -> PathBuf {
    ["WINDIR", "SystemRoot"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .find(|path| path.is_absolute())
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("Fonts")
}

/// The font files to fall back on, most wanted first.
pub(super) fn fallbacks() -> [&'static str; 5] {
    candidates(unsafe { GetUserDefaultUILanguage() })
}

/// Chinese, Japanese and Korean share many characters but draw them differently, so the
/// font of the user's own language (a Windows language identifier) goes first. Every other
/// one follows, because a device or a folder can be named in any of them.
fn candidates(language: u16) -> [&'static str; 5] {
    const CHINESE: u16 = 0x04;
    const JAPANESE_LANGUAGE: u16 = 0x11;
    const KOREAN_LANGUAGE: u16 = 0x12;
    // Mainland China and Singapore write simplified characters.
    const SIMPLIFIED_REGIONS: [u16; 2] = [0x02, 0x04];
    let (primary, region) = (language & 0x3ff, language >> 10);
    let cjk = match primary {
        CHINESE if SIMPLIFIED_REGIONS.contains(&region) => {
            [SIMPLIFIED_CHINESE, TRADITIONAL_CHINESE, JAPANESE, KOREAN]
        }
        JAPANESE_LANGUAGE => [JAPANESE, TRADITIONAL_CHINESE, SIMPLIFIED_CHINESE, KOREAN],
        KOREAN_LANGUAGE => [KOREAN, TRADITIONAL_CHINESE, SIMPLIFIED_CHINESE, JAPANESE],
        _ => [TRADITIONAL_CHINESE, SIMPLIFIED_CHINESE, JAPANESE, KOREAN],
    };
    // Segoe UI adds the rest of Latin, plus Arabic, Hebrew and more, and has no CJK.
    [SEGOE, cjk[0], cjk[1], cjk[2], cjk[3]]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_users_language_picks_which_cjk_font_draws_shared_characters() {
        let first_cjk = |language| candidates(language)[1];
        assert_eq!(first_cjk(0x0404), TRADITIONAL_CHINESE); // Taiwan
        assert_eq!(first_cjk(0x0c04), TRADITIONAL_CHINESE); // Hong Kong
        assert_eq!(first_cjk(0x0804), SIMPLIFIED_CHINESE); // Mainland China
        assert_eq!(first_cjk(0x1004), SIMPLIFIED_CHINESE); // Singapore
        assert_eq!(first_cjk(0x0411), JAPANESE);
        assert_eq!(first_cjk(0x0412), KOREAN);
        assert_eq!(first_cjk(0x0409), TRADITIONAL_CHINESE); // English (United States)

        // Whatever the language, Segoe UI leads and every font is offered once.
        for language in [0x0404, 0x0804, 0x0411, 0x0412, 0x0409, 0x0407] {
            let mut files = candidates(language);
            assert_eq!(files[0], SEGOE);
            files.sort_unstable();
            let mut all = [
                SEGOE,
                TRADITIONAL_CHINESE,
                SIMPLIFIED_CHINESE,
                JAPANESE,
                KOREAN,
            ];
            all.sort_unstable();
            assert_eq!(files, all);
        }
    }
}
