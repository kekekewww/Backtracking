use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicUsize, Ordering};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{
    DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, HMODULE, HWND, LPARAM,
    LRESULT, POINT, RECT, S_OK, WPARAM,
};
use windows::Win32::System::Com::{CoTaskMemFree, IDataObject};
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW,
};
use windows::Win32::System::Ole::{
    DROPEFFECT, DROPEFFECT_COPY, DoDragDrop, IDropSource, IDropSource_Impl, OleInitialize,
    OleUninitialize,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetCapture, VK_LBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::Shell::{
    BHID_DataObject, DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, GetWindowRect, PostMessageW, SM_SWAPBUTTON, SendMessageW,
    WM_APP, WM_LBUTTONUP, WM_NCDESTROY,
};
use windows::core::{BOOL, HRESULT, PCWSTR, implement};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{SHCreateShellItemArrayFromIDLists, SHParseDisplayName};

use super::{ActiveDrag, tr};

/// Runs the job [`after_draw`] posted.
const RUN_JOB: u32 = WM_APP + 0x425;
static NEXT_JOB_ID: AtomicUsize = AtomicUsize::new(1);

type Job = Box<dyn FnOnce(HWND)>;

pub(super) fn editor_hwnd(window: &impl HasWindowHandle) -> Result<HWND, String> {
    let RawWindowHandle::Win32(handle) =
        window.window_handle().map_err(|e| e.to_string())?.as_raw()
    else {
        return Err(tr("The editor window is not available").into());
    };
    Ok(HWND(handle.hwnd.get() as _))
}

pub(super) fn pointer_outside_editor(window: &impl HasWindowHandle) -> bool {
    editor_hwnd(window).is_ok_and(pointer_outside)
}

fn pointer_outside(hwnd: HWND) -> bool {
    let mut cursor = POINT::default();
    let mut bounds = RECT::default();
    unsafe {
        if GetCursorPos(&mut cursor).is_err() || GetWindowRect(hwnd, &mut bounds).is_err() {
            return false;
        }
    }
    cursor.x < bounds.left
        || cursor.x >= bounds.right
        || cursor.y < bounds.top
        || cursor.y >= bounds.bottom
}

pub(super) fn primary_button_pressed() -> bool {
    let button = unsafe {
        if GetSystemMetrics(SM_SWAPBUTTON) == 0 {
            VK_LBUTTON
        } else {
            VK_RBUTTON
        }
    };
    unsafe { GetAsyncKeyState(i32::from(button.0)) < 0 }
}

pub(super) fn schedule(window: &impl HasWindowHandle, mut drag: ActiveDrag) -> Result<(), String> {
    after_draw(window, move |hwnd| {
        match drag_files(hwnd, &drag.file.wav.paths) {
            Ok(true) => drag.accept(),
            Ok(false) => {}
            Err(error) => {
                let _ = drag.results.send(Err(error.to_string()));
            }
        }
    })
}

/// Runs `job` on this thread once the editor's current draw is over, or drops it if the window
/// goes first.
///
/// OLE and the shell dispatch window messages while they work, this editor's own among them. A
/// frame drawn from there would begin inside the current one, and that ends the host: egui's
/// mutable borrows are still held, and the panic cannot unwind through the window procedure.
pub(super) fn after_draw(
    window: &impl HasWindowHandle,
    job: impl FnOnce(HWND) + 'static,
) -> Result<(), String> {
    let hwnd = editor_hwnd(window)?;
    let id = NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed);
    let data = Box::into_raw(Box::new(Box::new(job) as Job));
    unsafe {
        if !SetWindowSubclass(hwnd, Some(job_message), id, data as usize).as_bool() {
            drop(Box::from_raw(data));
            return Err(tr("The editor window is not available").into());
        }
        if let Err(error) = PostMessageW(Some(hwnd), RUN_JOB, WPARAM(id), LPARAM(0)) {
            if RemoveWindowSubclass(hwnd, Some(job_message), id).as_bool() {
                drop(Box::from_raw(data));
            }
            return Err(error.to_string());
        }
    }
    Ok(())
}

/// Keeps the plug-in's code in memory until the host ends, for a thread that can neither be waited
/// for nor ended. A host may unload the code with the last instance, and such a thread would then
/// return to nothing.
pub(super) fn stay_loaded() {
    let address = job_message as *const () as *const u16;
    let mut module = HMODULE::default();
    let _ = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
            PCWSTR(address),
            &mut module,
        )
    };
}

unsafe extern "system" fn job_message(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    if message == RUN_JOB && wparam.0 == id {
        // Detach before the job enters its nested message loop. It owns its state even if the
        // host closes the editor while it is running.
        if unsafe { RemoveWindowSubclass(hwnd, Some(job_message), id) }.as_bool() {
            let job = unsafe { Box::from_raw(data as *mut Job) };
            job(hwnd);
        }
        return LRESULT(0);
    }
    if message == WM_NCDESTROY {
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(job_message), id);
            drop(Box::from_raw(data as *mut Job));
        }
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

struct OleApartment;

impl Drop for OleApartment {
    fn drop(&mut self) {
        unsafe { OleUninitialize() };
    }
}

struct ShellId(*mut ITEMIDLIST);

impl ShellId {
    fn from_path(path: &Path) -> windows::core::Result<Self> {
        let wide_path: Vec<_> = dunce::simplified(path)
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        let mut id = Self(null_mut());
        unsafe { SHParseDisplayName(PCWSTR(wide_path.as_ptr()), None, &mut id.0, 0, None)? };
        Ok(id)
    }
}

impl Drop for ShellId {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.cast())) };
    }
}

fn drag_files(hwnd: HWND, paths: &[PathBuf]) -> windows::core::Result<bool> {
    unsafe {
        if paths.is_empty() || !primary_button_pressed() || !pointer_outside(hwnd) {
            return Ok(false);
        }
        OleInitialize(None)?;
        let _ole = OleApartment;
        let ids = paths
            .iter()
            .map(|path| ShellId::from_path(path))
            .collect::<windows::core::Result<Vec<_>>>()?;
        let pointers: Vec<_> = ids.iter().map(|id| id.0.cast_const()).collect();
        let items = SHCreateShellItemArrayFromIDLists(&pointers)?;
        let data: IDataObject = items.BindToHandler(None, &BHID_DataObject)?;
        if !primary_button_pressed() || !pointer_outside(hwnd) {
            return Ok(false);
        }
        if GetCapture() == hwnd {
            // Finish the editor's local mouse gesture and release its capture before OLE
            // takes over. OLE reads the physical button state independently of this message.
            SendMessageW(hwnd, WM_LBUTTONUP, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        let source: IDropSource = DropSource {
            hwnd: hwnd.0 as usize,
        }
        .into();
        let mut effect = DROPEFFECT::default();
        let result = DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect);
        result.ok()?;
        Ok(result == DRAGDROP_S_DROP && effect.contains(DROPEFFECT_COPY))
    }
}

#[implement(IDropSource)]
struct DropSource {
    hwnd: usize,
}

#[allow(non_snake_case)]
impl IDropSource_Impl for DropSource_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() {
            DRAGDROP_S_CANCEL
        } else if !keys.contains(MK_LBUTTON) {
            if pointer_outside(HWND(self.hwnd as _)) {
                DRAGDROP_S_DROP
            } else {
                DRAGDROP_S_CANCEL
            }
        } else {
            S_OK
        }
    }

    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::num::NonZeroIsize;
    use std::rc::Rc;

    use raw_window_handle::{HandleError, Win32WindowHandle, WindowHandle};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, HWND_MESSAGE, MSG, PM_REMOVE,
        PeekMessageW, WINDOW_EX_STYLE, WINDOW_STYLE,
    };
    use windows::core::w;

    use super::*;

    /// A window that shows nothing, in place of the editor's.
    struct TestWindow(HWND);

    impl TestWindow {
        fn new() -> Self {
            let window = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("STATIC"),
                    None,
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                )
            };
            Self(window.unwrap())
        }

        fn pump(&self) {
            let mut message = MSG::default();
            unsafe {
                while PeekMessageW(&mut message, Some(self.0), 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&message);
                }
            }
        }
    }

    impl HasWindowHandle for TestWindow {
        fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
            let handle = Win32WindowHandle::new(NonZeroIsize::new(self.0.0 as isize).unwrap());
            Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::Win32(handle)) })
        }
    }

    #[test]
    fn a_job_that_pumps_messages_starts_after_the_draw_that_asked_for_it() {
        let window = Rc::new(TestWindow::new());
        let ran = Rc::new(RefCell::new(Vec::new()));
        // What egui holds while it draws a frame.
        let frame = Rc::new(RefCell::new(()));
        let drawing = frame.borrow_mut();
        for name in ["first", "second"] {
            let (ran, frame, pumped) = (ran.clone(), frame.clone(), window.clone());
            after_draw(&*window, move |hwnd| {
                assert_eq!(hwnd, pumped.0);
                assert!(frame.try_borrow_mut().is_ok(), "{name} ran inside the draw");
                ran.borrow_mut().push(name);
                // A dialog's own message loop, which reaches the other job from inside this one.
                pumped.pump();
            })
            .unwrap();
        }
        assert!(ran.borrow().is_empty());
        drop(drawing);
        window.pump();
        assert_eq!(*ran.borrow(), ["first", "second"]);
        unsafe { DestroyWindow(window.0).unwrap() };
    }

    #[test]
    fn a_window_that_closes_first_drops_its_job() {
        let window = TestWindow::new();
        let held = Rc::new(());
        let job = held.clone();
        after_draw(&window, move |_| {
            let _job = job;
            panic!("the job outlived its window");
        })
        .unwrap();
        assert_eq!(Rc::strong_count(&held), 2);
        unsafe { DestroyWindow(window.0).unwrap() };
        assert_eq!(Rc::strong_count(&held), 1);
    }
}
