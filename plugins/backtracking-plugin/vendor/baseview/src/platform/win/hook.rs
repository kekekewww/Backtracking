#![expect(clippy::unwrap_used, reason = "To be refactored later")]

use std::{
    cell::Cell,
    collections::HashSet,
    ffi::c_int,
    ptr,
    sync::{LazyLock, RwLock},
};

use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, POINT, WPARAM},
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::WindowsAndMessaging::{
        CallNextHookEx, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HC_ACTION, HHOOK,
        MSG, PM_REMOVE, WH_GETMESSAGE, WM_CHAR, WM_KEYDOWN, WM_KEYUP, WM_SYSCHAR, WM_SYSKEYDOWN,
        WM_SYSKEYUP, WM_USER,
    },
};

use super::*;
use crate::wrappers::win32::window::wnd_proc;

// track all windows opened by this instance of baseview
// we use an RwLock here since the vast majority of uses (event interceptions)
// will only need to read from the HashSet
static HOOK_STATE: LazyLock<RwLock<KeyboardHookState>> = LazyLock::new(RwLock::default);

pub(crate) struct KeyboardHookHandle(HWNDWrapper);

#[derive(Default)]
struct KeyboardHookState {
    hook: Option<HHOOK>,
    open_windows: HashSet<HWNDWrapper>,
}

#[derive(Hash, PartialEq, Eq, Clone, Copy)]
struct HWNDWrapper(HWND);

// SAFETY: it's a pointer behind an RwLock. we'll live
unsafe impl Send for KeyboardHookState {}
unsafe impl Sync for KeyboardHookState {}

// SAFETY: we never access the underlying HWND ourselves, just use it as a HashSet entry
unsafe impl Send for HWNDWrapper {}
unsafe impl Sync for HWNDWrapper {}

impl Drop for KeyboardHookHandle {
    fn drop(&mut self) {
        deinit_keyboard_hook(self.0);
    }
}

// initialize keyboard hook
// some DAWs (particularly Ableton) intercept incoming keyboard messages,
// but we're naughty so we intercept them right back
pub(crate) fn init_keyboard_hook(hwnd: HWND) -> KeyboardHookHandle {
    let state = &mut *HOOK_STATE.write().unwrap();

    // register hwnd to global window set
    state.open_windows.insert(HWNDWrapper(hwnd));

    if state.hook.is_some() {
        // keyboard hook already exists, just return handle
        KeyboardHookHandle(HWNDWrapper(hwnd))
    } else {
        // keyboard hook doesn't exist (no windows open before this), create it
        let new_hook = unsafe {
            SetWindowsHookExW(
                WH_GETMESSAGE,
                Some(keyboard_hook_callback),
                GetModuleHandleW(ptr::null()),
                GetCurrentThreadId(),
            )
        };

        state.hook = Some(new_hook);

        KeyboardHookHandle(HWNDWrapper(hwnd))
    }
}

fn deinit_keyboard_hook(hwnd: HWNDWrapper) {
    let state = &mut *HOOK_STATE.write().unwrap();

    state.open_windows.remove(&hwnd);

    if state.open_windows.is_empty() {
        if let Some(hhook) = state.hook {
            unsafe {
                UnhookWindowsHookEx(hhook);
            }

            state.hook = None;
        }
    }
}

unsafe extern "system" fn keyboard_hook_callback(
    n_code: c_int, wparam: WPARAM, lparam: LPARAM,
) -> isize {
    let msg = lparam as *mut MSG;

    if n_code == HC_ACTION as i32 && wparam == PM_REMOVE as usize && offer_message_to_baseview(msg)
    {
        *msg = MSG {
            hwnd: ptr::null_mut(),
            message: WM_USER,
            wParam: 0,
            lParam: 0,
            time: 0,
            pt: POINT { x: 0, y: 0 },
        };

        0
    } else {
        CallNextHookEx(ptr::null_mut(), n_code, wparam, lparam)
    }
}

/// Bits 16 to 24 of a key message's `lParam`: the key's scan code and whether it is an extended one.
const KEY_BITS: LPARAM = 0x1ff_0000;
/// Bit 30 of a press's `lParam`: the key was down before, so this is a repeat.
const REPEAT_BIT: LPARAM = 0x4000_0000;

type KeyMessage = (HWND, u32, WPARAM, LPARAM);

// Backtracking: a window without a use for a key leaves it to the host.
thread_local! {
    /// While a window is asked about a key message: whether it keeps the message.
    static KEPT: Cell<Option<bool>> = const { Cell::new(None) };
    /// That message.
    static ASKED: Cell<*const MSG> = const { Cell::new(ptr::null()) };
    /// The last press, if it was left to the host: its window and its key's bits of `lParam`.
    static LEFT_PRESS: Cell<Option<(HWND, LPARAM)>> = const { Cell::new(None) };
    /// The message last left to the host, until the host lets the window have it.
    static LEFT_MESSAGE: Cell<Option<KeyMessage>> = const { Cell::new(None) };
}

/// Whether the hook is asking a window about the message that this handles.
pub(crate) fn is_asking() -> bool {
    KEPT.get().is_some()
}

/// The window's answer to the hook: it leaves the message to the host.
pub(crate) fn leave_to_host() {
    if is_asking() {
        KEPT.set(Some(false));
    }
}

/// Does for the message that the window keeps what the host's loop would have done with it: an
/// input method and accents only work on a translated press, and the characters follow as
/// messages of their own. Nothing happens for a message that the host has dispatched.
pub(crate) fn translate() {
    if is_asking() {
        // SAFETY: the message outlives the question about it.
        unsafe { TranslateMessage(ASKED.get()) };
    }
}

/// Whether the host had this message and let the window have it after all.
pub(crate) fn take_left_message(message: KeyMessage) -> bool {
    let left = LEFT_MESSAGE.get() == Some(message);
    if left {
        LEFT_MESSAGE.set(None);
    }
    left
}

// check if `msg` is a keyboard message addressed to a window
// in KeyboardHookState::open_windows, and intercept it if so
unsafe fn offer_message_to_baseview(msg: *mut MSG) -> bool {
    let msg = &*msg;

    // if this isn't a keyboard message, ignore it
    match msg.message {
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP | WM_CHAR | WM_SYSCHAR => {}

        _ => return false,
    }

    // check if this is one of our windows. if so, intercept it
    if !HOOK_STATE.read().unwrap().open_windows.contains(&HWNDWrapper(msg.hwnd)) {
        return false;
    }

    // Backtracking: unless the window has no use for the key. The host's message loop then gets
    // the message, for its transport and shortcut keys, and dispatches it to the window if it has
    // none for it either. The window passes it on to its parent then.
    let key = (msg.hwnd, msg.lParam & KEY_BITS);
    let is_press = matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN);
    // The host's `TranslateMessage` makes the characters of a press that is the host's.
    let follows = matches!(msg.message, WM_CHAR | WM_SYSCHAR)
        || (is_press && msg.lParam & REPEAT_BIT != 0);
    let kept = if follows && LEFT_PRESS.get() == Some(key) {
        false
    } else {
        ASKED.set(msg);
        KEPT.set(Some(true));
        let _ = wnd_proc::<BaseviewWindow>(msg.hwnd, msg.message, msg.wParam, msg.lParam);
        KEPT.take().unwrap_or(true)
    };
    if is_press {
        LEFT_PRESS.set((!kept).then_some(key));
    }
    LEFT_MESSAGE.set((!kept).then_some((msg.hwnd, msg.message, msg.wParam, msg.lParam)));

    kept
}
