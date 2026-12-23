//! Keeps the Windows input method away from the editor's window unless text is being edited.
//!
//! A Chinese, Japanese or Korean input method in its native mode claims keys such as Space as they
//! are read: they arrive as `VK_PROCESSKEY`, and neither the editor nor the host then knows them
//! for Space. The desktop app's window (winit) allows the input method only while egui edits text,
//! and this does the same for the editor's window. What the input method makes comes as characters.

use raw_window_handle::HasWindowHandle;
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::{DEFAULT_CHARSET, LOGFONTW},
    UI::Input::Ime::{
        CANDIDATEFORM, CFS_EXCLUDE, CFS_POINT, COMPOSITIONFORM, HIMC, IACE_CHILDREN, IACE_DEFAULT,
        ImmAssociateContextEx, ImmGetContext, ImmReleaseContext, ImmSetCandidateWindow,
        ImmSetCompositionFontW, ImmSetCompositionWindow,
    },
};

use super::win_drag::editor_hwnd;

/// What the editor last told Windows about its window.
#[derive(Default)]
pub(super) struct InputMethod {
    applied: Option<(usize, Option<RECT>)>,
}

impl InputMethod {
    /// Allows the input method for the editor's window while text is edited, with the text cursor
    /// at `cursor` in pixels, and keeps it off otherwise.
    pub(super) fn follow(&mut self, window: &impl HasWindowHandle, cursor: Option<egui::Rect>) {
        let Ok(hwnd) = editor_hwnd(window) else {
            return;
        };
        let cursor = cursor.map(|cursor| RECT {
            left: cursor.left().round() as i32,
            top: cursor.top().round() as i32,
            right: cursor.right().round() as i32,
            bottom: cursor.bottom().round() as i32,
        });
        let wanted = Some((hwnd.0 as usize, cursor));
        if self.applied == wanted {
            return;
        }
        let allowed = |applied: Option<(usize, Option<RECT>)>| {
            applied.map(|(window, cursor)| (window, cursor.is_some()))
        };
        if allowed(self.applied) != allowed(wanted) {
            // No context, for the window and its children, turns the input method off there;
            // IACE_DEFAULT gives the window back the context Windows made for it.
            let flags = if cursor.is_some() {
                IACE_DEFAULT
            } else {
                IACE_CHILDREN
            };
            // SAFETY: the handle names the editor's open window, and egui draws it on the thread
            // that owns that window.
            let _ = unsafe { ImmAssociateContextEx(hwnd, HIMC(std::ptr::null_mut()), flags) };
        }
        self.applied = wanted;
        if let Some(cursor) = cursor {
            compose_at(hwnd, cursor);
        }
    }
}

/// Has the input method write what is not finished over the text cursor, as large as the text,
/// and list its candidates beside it. By itself it does so in a corner of the window or the
/// screen.
fn compose_at(hwnd: HWND, cursor: RECT) {
    let position = POINT {
        x: cursor.left,
        y: cursor.top,
    };
    let composition = COMPOSITIONFORM {
        dwStyle: CFS_POINT,
        ptCurrentPos: position,
        ..Default::default()
    };
    let candidates = CANDIDATEFORM {
        dwStyle: CFS_EXCLUDE,
        ptCurrentPos: position,
        rcArea: cursor,
        ..Default::default()
    };
    let mut font = LOGFONTW {
        lfHeight: cursor.bottom - cursor.top,
        lfCharSet: DEFAULT_CHARSET,
        ..Default::default()
    };
    // Windows adds the Chinese, Japanese and Korean characters to this one from its other fonts.
    for (place, unit) in font.lfFaceName.iter_mut().zip("Segoe UI".encode_utf16()) {
        *place = unit;
    }
    // SAFETY: as above, and the context is given back.
    unsafe {
        let context = ImmGetContext(hwnd);
        if context.is_invalid() {
            return;
        }
        let _ = ImmSetCompositionFontW(context, &font);
        let _ = ImmSetCompositionWindow(context, &composition);
        let _ = ImmSetCandidateWindow(context, &candidates);
        let _ = ImmReleaseContext(hwnd, context);
    }
}
