//! The fonts of macOS.
//!
//! PingFang, which macOS itself shows Chinese in, is left out: it is not in the fonts folder, and
//! its newer files hold outlines that egui cannot draw.

use std::ffi::{c_int, c_void};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::ptr::null_mut;

/// The first face in each of these is Heiti TC, the one for Traditional Chinese.
const TRADITIONAL_CHINESE: &str = "STHeiti Light.ttc";
const SIMPLIFIED_CHINESE_AND_JAPANESE: &str = "Hiragino Sans GB.ttc";
const KOREAN: &str = "AppleSDGothicNeo.ttc";
const ALL_OTHERS: &str = "Supplemental/Arial Unicode.ttf";

/// The app's bold face covers Latin only, so without this a heading in Chinese is drawn light.
pub(super) const BOLD: [(&str, &str); 1] = [(TRADITIONAL_CHINESE, "STHeiti Medium.ttc")];

unsafe extern "C" {
    fn mmap(
        address: *mut c_void,
        length: usize,
        protection: c_int,
        flags: c_int,
        file: c_int,
        offset: i64,
    ) -> *mut c_void;
    fn munmap(address: *mut c_void, length: usize) -> c_int;
}

/// Maps the whole of `file`, which is `length` bytes long and not empty.
pub(super) fn map(file: &File, length: usize) -> Option<*const u8> {
    const PROT_READ: c_int = 1;
    const MAP_PRIVATE: c_int = 2;
    // The mapping keeps the file.
    let view = unsafe {
        mmap(
            null_mut(),
            length,
            PROT_READ,
            MAP_PRIVATE,
            file.as_raw_fd(),
            0,
        )
    };
    // MAP_FAILED is -1.
    (view.addr() != usize::MAX).then(|| view.cast_const().cast())
}

/// # Safety
/// `view` came from [`map`] with this `length`, and nothing reads it afterwards.
pub(super) unsafe fn unmap(view: *const u8, length: usize) {
    unsafe { munmap(view.cast_mut().cast(), length) };
}

pub(super) fn fonts_folder() -> PathBuf {
    PathBuf::from("/System/Library/Fonts")
}

/// The font files to fall back on, most wanted first.
pub(super) fn fallbacks() -> [&'static str; 4] {
    [
        TRADITIONAL_CHINESE,
        SIMPLIFIED_CHINESE_AND_JAPANESE,
        KOREAN,
        ALL_OTHERS,
    ]
}
