use std::cell::Cell;
use std::io;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::time::{Duration, Instant};

use backtracking_ui::text::Language;
use eframe::egui::Context;
use windows::core::w;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::core::BOOL;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Shell::{
    DefSubclassProc, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_NOSOUND,
    NIIF_RESPECT_QUIET_TIME, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETFOCUS, NIM_SETVERSION,
    NIN_BALLOONUSERCLICK, NIN_SELECT, NINF_KEY, NOTIFYICON_VERSION_4, NOTIFYICONDATAW,
    NOTIFYICONIDENTIFIER, RemoveWindowSubclass, SetWindowSubclass, Shell_NotifyIconGetRect,
    Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CopyIcon, DestroyIcon, EnumThreadWindows, GWL_EXSTYLE, GetCursorPos, GetSystemMetrics,
    GetWindowLongPtrW, GetWindowTextW, HICON, IDI_APPLICATION, IMAGE_ICON, IsIconic,
    IsWindowVisible, LR_DEFAULTCOLOR, LoadIconW, LoadImageW, RegisterWindowMessageW, SM_CXSMICON,
    SM_CYSMICON, STYLESTRUCT, SW_HIDE, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, WM_APP, WM_CONTEXTMENU, WM_LBUTTONUP, WM_NCDESTROY, WM_RBUTTONUP, WM_SHOWWINDOW,
    WM_STYLECHANGING, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};
use winit::platform::windows::WindowExtWindows;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::context_menu::{self, Line, Transport};
use crate::startup;

const CALLBACK: u32 = WM_APP + 0x42a;
const ICON_ID: u32 = 1;
const SUBCLASS_ID: usize = 1;
const RETRY: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Show,
    Hide,
    ToggleCapture,
    SaveSnapshot,
    Options,
    ToggleStartup,
    Quit,
}

/// What the menu says of the capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Capture {
    pub(crate) transport: Transport,
    /// False while a waveform gesture owns the capture, as for the toolbar buttons.
    pub(crate) controls: bool,
}

pub(crate) struct Tray {
    hwnd: HWND,
    state: Rc<TrayState>,
}

struct TrayState {
    icon: HICON,
    ctx: Context,
    action: Cell<Option<Action>>,
    capture: Cell<Capture>,
    attached: Cell<bool>,
    registered: Cell<bool>,
    version_four: Cell<bool>,
    next_registration: Cell<Instant>,
    taskbar_created: u32,
    taskbar_button_created: u32,
    recheck_taskbar: Cell<bool>,
    show_existing: u32,
    primary: bool,
}

impl Tray {
    pub(crate) fn attach(window: &Window, ctx: &Context, primary: bool) -> io::Result<Self> {
        let handle = window
            .window_handle()
            .map_err(|error| io::Error::other(error.to_string()))?;
        let RawWindowHandle::Win32(handle) = handle.as_raw() else {
            return Err(io::Error::other("Windows window handle unavailable"));
        };
        let hwnd = handle.hwnd.get() as HWND;
        let icon = unsafe {
            let module = GetModuleHandleW(null());
            if module.is_null() {
                return Err(io::Error::last_os_error());
            }
            let icon = LoadImageW(
                module,
                // Win32 encodes the resource identifier in the low word of this argument.
                std::ptr::without_provenance(1),
                IMAGE_ICON,
                GetSystemMetrics(SM_CXSMICON),
                GetSystemMetrics(SM_CYSMICON),
                LR_DEFAULTCOLOR,
            );
            let icon = if icon.is_null() {
                CopyIcon(LoadIconW(null_mut(), IDI_APPLICATION))
            } else {
                icon
            };
            if icon.is_null() {
                return Err(io::Error::last_os_error());
            }
            icon
        };
        let state = Rc::new(TrayState {
            icon,
            ctx: ctx.clone(),
            action: Cell::new(None),
            capture: Cell::new(Capture {
                transport: Transport::Pause,
                controls: false,
            }),
            attached: Cell::new(true),
            registered: Cell::new(false),
            version_four: Cell::new(false),
            next_registration: Cell::new(Instant::now()),
            taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated").as_ptr()) },
            taskbar_button_created: unsafe {
                RegisterWindowMessageW(w!("TaskbarButtonCreated").as_ptr())
            },
            recheck_taskbar: Cell::new(false),
            show_existing: if primary { startup::show_message() } else { 0 },
            primary,
        });
        // The subclass owns a strong reference until it is removed or the HWND is destroyed.
        let data = Rc::into_raw(Rc::clone(&state));
        if unsafe { SetWindowSubclass(hwnd, Some(tray_message), SUBCLASS_ID, data as usize) } == 0 {
            drop(unsafe { Rc::from_raw(data) });
            return Err(io::Error::other("Could not attach the tray to the window"));
        }
        let tray = Self { hwnd, state };
        tray.refresh();
        Ok(tray)
    }

    pub(crate) fn refresh(&self) {
        if self.state.attached.get()
            && !self.state.registered.get()
            && Instant::now() >= self.state.next_registration.get()
        {
            self.state.next_registration.set(Instant::now() + RETRY);
            let mut data = self.state.icon_data(self.hwnd);
            data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
            data.uCallbackMessage = CALLBACK;
            data.hIcon = self.state.icon;
            let name = if self.state.primary { "Backtracking" } else { "Backtracking Capture" };
            write_text(&mut data.szTip, name);
            if unsafe { Shell_NotifyIconW(NIM_ADD, &data) } != 0 {
                self.state.registered.set(true);
                data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                self.state
                    .version_four
                    .set(unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data) } != 0);
            }
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.state.registered.get()
    }

    /// Time until `refresh` should try to add the icon again, while it is missing.
    pub(crate) fn retry_in(&self) -> Option<Duration> {
        (self.state.attached.get() && !self.state.registered.get()).then(|| {
            self.state
                .next_registration
                .get()
                .saturating_duration_since(Instant::now())
        })
    }

    pub(crate) fn take_taskbar_recheck(&self) -> bool {
        self.state.recheck_taskbar.replace(false)
    }

    pub(crate) fn take_action(&self) -> Option<Action> {
        self.state.action.take()
    }

    /// What the menu shows when it opens next.
    pub(crate) fn set_capture(&self, capture: Capture) {
        self.state.capture.set(capture);
    }

    /// A silent notification beside the icon. A click on it shows the window. False without an
    /// icon to show it at.
    pub(crate) fn notify(&self, title: &str, text: &str) -> bool {
        let mut data = self.state.icon_data(self.hwnd);
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_NOSOUND | NIIF_RESPECT_QUIET_TIME;
        write_text(&mut data.szInfoTitle, title);
        write_text(&mut data.szInfo, text);
        self.is_active() && unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) != 0 }
    }

    /// [`Self::notify`] while there is no window to read it in.
    pub(crate) fn notify_while_hidden(&self, title: &str, text: &str) {
        if !is_shown(self.hwnd) {
            self.notify(title, text);
        }
    }
}

/// Writes `text` and its end into `field`, cut short with an ellipsis where it does not fit.
fn write_text(field: &mut [u16], text: &str) {
    const ELLIPSIS: u16 = 0x2026;
    let room = field.len() - 1;
    let mut units: Vec<u16> = text.encode_utf16().collect();
    if units.len() > room {
        units.truncate(room - 1);
        // A letter of two units is not cut in half.
        if units
            .last()
            .is_some_and(|unit| (0xd800..0xdc00).contains(unit))
        {
            units.pop();
        }
        units.push(ELLIPSIS);
    }
    units.push(0);
    field[..units.len()].copy_from_slice(&units);
}

fn is_shown(hwnd: HWND) -> bool {
    unsafe { IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 }
}

pub(crate) fn suppress_taskbar(window: &Window) {
    if let Ok(handle) = window.window_handle()
        && let RawWindowHandle::Win32(handle) = handle.as_raw()
    {
        set_tool_window(handle.hwnd.get() as HWND);
    }
    window.set_skip_taskbar(true);
}

/// This thread's window called `title`. eframe exposes the root window only. The Options
/// window has been created before its viewport is drawn, and is hidden until that is done.
pub(crate) fn window_titled(title: &str) -> Option<HWND> {
    struct Search {
        title: Vec<u16>,
        found: HWND,
    }
    unsafe extern "system" fn compare(hwnd: HWND, search: LPARAM) -> BOOL {
        let search = unsafe { &mut *(search as *mut Search) };
        // One more than the title and its end, so a longer title does not pass for it.
        let mut text = vec![0; search.title.len() + 2];
        let length = unsafe { GetWindowTextW(hwnd, text.as_mut_ptr(), text.len() as i32) };
        if text[..length as usize] != search.title {
            return 1;
        }
        search.found = hwnd;
        0
    }
    let mut search = Search {
        title: title.encode_utf16().collect(),
        found: null_mut(),
    };
    let pointer = &raw mut search as LPARAM;
    unsafe { EnumThreadWindows(GetCurrentThreadId(), Some(compare), pointer) };
    (!search.found.is_null()).then_some(search.found)
}

pub(crate) fn prepare_options_window(hwnd: HWND) {
    // This callback keeps the style when winit subsequently updates the visible window.
    let _ = unsafe { SetWindowSubclass(hwnd, Some(options_window_message), SUBCLASS_ID, 0) };
    set_tool_window(hwnd);
}

fn set_tool_window(hwnd: HWND) {
    unsafe {
        let current = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let next = tool_window_style(current);
        if current == next {
            return;
        }
        let visible = IsWindowVisible(hwnd) != 0;
        let minimized = IsIconic(hwnd) != 0;
        // Explorer can keep an existing taskbar button if the window stays visible
        // while its taskbar eligibility changes.
        if visible {
            ShowWindow(hwnd, SW_HIDE);
        }
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next as isize);
        SetWindowPos(
            hwnd,
            null_mut(),
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
        );
        if visible {
            let show = if minimized {
                SW_SHOWMINNOACTIVE
            } else {
                SW_SHOWNOACTIVATE
            };
            ShowWindow(hwnd, show);
        }
    }
}

fn tool_window_style(style: u32) -> u32 {
    (style & !WS_EX_APPWINDOW) | WS_EX_TOOLWINDOW
}

unsafe extern "system" fn options_window_message(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    if message == WM_NCDESTROY {
        let _ = unsafe { RemoveWindowSubclass(hwnd, Some(options_window_message), id) };
    } else if message == WM_STYLECHANGING && wparam as i32 == GWL_EXSTYLE && lparam != 0 {
        let style = unsafe { &mut *(lparam as *mut STYLESTRUCT) };
        style.styleNew = tool_window_style(style.styleNew);
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

impl Drop for Tray {
    fn drop(&mut self) {
        if self.state.attached.get()
            && unsafe { RemoveWindowSubclass(self.hwnd, Some(tray_message), SUBCLASS_ID) } != 0
        {
            self.state.detach(self.hwnd);
            drop(unsafe { Rc::from_raw(Rc::as_ptr(&self.state)) });
        }
    }
}

impl TrayState {
    fn icon_data(&self, hwnd: HWND) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: ICON_ID,
            ..Default::default()
        }
    }

    fn detach(&self, hwnd: HWND) {
        self.attached.set(false);
        if self.registered.replace(false) {
            unsafe { Shell_NotifyIconW(NIM_DELETE, &self.icon_data(hwnd)) };
        }
    }

    fn dispatch(&self, action: Action) {
        self.action.set(Some(action));
        self.ctx.request_repaint();
    }
}

impl Drop for TrayState {
    fn drop(&mut self) {
        let _ = unsafe { DestroyIcon(self.icon) };
    }
}

unsafe extern "system" fn tray_message(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    // Keep the state alive if a native menu dispatches a nested window destruction.
    let data = data as *const TrayState;
    let state = unsafe {
        Rc::increment_strong_count(data);
        Rc::from_raw(data)
    };
    if message == WM_NCDESTROY {
        state.detach(hwnd);
        let _ = unsafe { RemoveWindowSubclass(hwnd, Some(tray_message), id) };
        drop(unsafe { Rc::from_raw(data) });
    } else if message == WM_STYLECHANGING && wparam as i32 == GWL_EXSTYLE && lparam != 0 {
        // Winit rebuilds extended styles on state changes, including when showing the window.
        let style = unsafe { &mut *(lparam as *mut STYLESTRUCT) };
        style.styleNew = tool_window_style(style.styleNew);
    } else if message == CALLBACK {
        const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
        let notification = (lparam as u32) & 0xffff;
        let action = match (state.version_four.get(), notification) {
            (true, NIN_SELECT | NIN_KEYSELECT)
            | (false, WM_LBUTTONUP)
            | (_, NIN_BALLOONUSERCLICK) => Some(Action::Show),
            (true, WM_CONTEXTMENU) | (false, WM_RBUTTONUP) => tray_menu(hwnd, &state),
            _ => None,
        };
        if let Some(action) = action.filter(|_| state.attached.get()) {
            state.dispatch(action);
        }
        return 0;
    } else if message != 0 && message == state.taskbar_created {
        // Explorer lost all icons during restart. Keep processing the original Winit message
        // so its taskbar visibility is restored too.
        state.registered.set(false);
        state.next_registration.set(Instant::now());
        state.recheck_taskbar.set(true);
        state.ctx.request_repaint();
    } else if (message == WM_SHOWWINDOW && wparam != 0)
        || (message != 0 && message == state.taskbar_button_created)
    {
        state.recheck_taskbar.set(true);
        state.ctx.request_repaint();
    } else if message != 0 && message == state.show_existing {
        state.dispatch(Action::Show);
        return 0;
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

/// The menu of the icon: its lines, and what each does. `startup` says whether Backtracking starts
/// with Windows; an extra capture window has none, because it never does.
fn menu(
    language: Language,
    shown: bool,
    capture: Capture,
    startup: Option<bool>,
) -> Vec<(Line, Option<Action>)> {
    let item = |text: &str, checked, enabled, action| {
        let text = text.to_owned();
        let line = Line::Item {
            text,
            checked,
            enabled,
        };
        (line, Some(action))
    };
    let separator = || (Line::Separator, None);
    let mut lines = vec![
        if shown {
            item(language.tr("Hide Backtracking"), false, true, Action::Hide)
        } else {
            item(language.tr("Show Backtracking"), false, true, Action::Show)
        },
        separator(),
        item(
            capture.transport.label(language),
            false,
            capture.controls,
            Action::ToggleCapture,
        ),
        item(
            language.tr("Save snapshot"),
            false,
            capture.controls,
            Action::SaveSnapshot,
        ),
        separator(),
        item(language.tr("Options…"), false, true, Action::Options),
    ];
    lines.extend(startup.map(|on| {
        item(
            language.tr("Start with Windows"),
            on,
            true,
            Action::ToggleStartup,
        )
    }));
    lines.extend([
        separator(),
        item(language.tr("Quit"), false, true, Action::Quit),
    ]);
    lines
}

fn tray_menu(hwnd: HWND, state: &TrayState) -> Option<Action> {
    let id = NOTIFYICONIDENTIFIER {
        cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        ..Default::default()
    };
    let mut rect = RECT::default();
    let mut position = POINT::default();
    if unsafe { Shell_NotifyIconGetRect(&id, &mut rect) } >= 0 {
        position.x = rect.left + (rect.right - rect.left) / 2;
        position.y = rect.top;
    } else if unsafe { GetCursorPos(&mut position) } == 0 {
        return None;
    }
    let (lines, actions): (Vec<_>, Vec<_>) = menu(
        Language::current(),
        is_shown(hwnd),
        state.capture.get(),
        state
            .primary
            .then(|| startup::enabled().unwrap_or_default()),
    )
    .into_iter()
    .unzip();
    let chosen = context_menu::popup(hwnd, position, &lines);
    if chosen.is_none() && state.attached.get() {
        // The keyboard goes back to where the icons are.
        let _ = unsafe { Shell_NotifyIconW(NIM_SETFOCUS, &state.icon_data(hwnd)) };
    }
    actions[chosen?]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(lines: &[(Line, Option<Action>)]) -> Vec<String> {
        lines
            .iter()
            .map(|(line, _)| match line {
                Line::Separator => "-".into(),
                Line::Item {
                    text,
                    checked,
                    enabled,
                } => format!(
                    "{text}{}{}",
                    if *checked { " ✓" } else { "" },
                    if *enabled { "" } else { " (off)" }
                ),
            })
            .collect()
    }

    #[test]
    fn the_menu_controls_the_capture_with_the_window_shown_or_hidden() {
        let running = Capture {
            transport: Transport::Pause,
            controls: true,
        };
        let shown = menu(Language::English, true, running, Some(true));
        assert_eq!(
            texts(&shown),
            [
                "Hide Backtracking",
                "-",
                "Pause capture",
                "Save snapshot",
                "-",
                "Options…",
                "Start with Windows ✓",
                "-",
                "Quit",
            ]
        );
        // A line without an action could not be chosen, and a separator needs none.
        for (line, action) in &shown {
            assert_eq!(*line == Line::Separator, action.is_none());
        }
        assert_eq!(shown[2].1, Some(Action::ToggleCapture));
        assert_eq!(shown[3].1, Some(Action::SaveSnapshot));

        let paused = Capture {
            transport: Transport::Resume,
            controls: false,
        };
        // An extra capture window has no startup entry.
        assert_eq!(
            texts(&menu(Language::TraditionalChinese, false, paused, None)),
            [
                "顯示 Backtracking",
                "-",
                "繼續擷取 (off)",
                "儲存快照 (off)",
                "-",
                "選項…",
                "-",
                "結束",
            ]
        );
    }

    #[test]
    fn a_text_that_does_not_fit_its_field_ends_in_an_ellipsis() {
        let read = |size: usize, text: &str| {
            let mut field = vec![0xffff; size];
            write_text(&mut field, text);
            let end = field.iter().position(|unit| *unit == 0).unwrap();
            String::from_utf16(&field[..end]).unwrap()
        };
        assert_eq!(read(8, "快照"), "快照");
        assert_eq!(read(5, "快照完成"), "快照完成");
        assert_eq!(read(5, "快照已完成"), "快照已…");
        // A letter of two units is written whole or not at all.
        assert_eq!(read(4, "a😀"), "a😀");
        assert_eq!(read(4, "ab😀"), "ab…");
        assert_eq!(read(4, ""), "");
    }
}
