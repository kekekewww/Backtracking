use std::mem::size_of;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows_sys::Win32::UI::Controls::{
    TASKDIALOG_BUTTON, TASKDIALOGCONFIG, TDCBF_OK_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION,
    TDF_EXPAND_FOOTER_AREA, TDF_USE_COMMAND_LINKS, TDN_CREATED, TaskDialogIndirect,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    HWND_TOPMOST, IDYES, MB_DEFBUTTON2, MB_ICONINFORMATION, MB_OK, MB_YESNO, MessageBoxW,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
};
use windows_sys::core::HRESULT;

use backtracking_ui::text::{tr, tr_with};

use super::Available;
use crate::preferences::Preferences;
use crate::update_protocol::{Answer, Mode};

const ONCE: i32 = 101;
const ALWAYS: i32 = 102;
const LATER: i32 = 103;

/// What a click on `button` means, with "Stop asking" ticked or not. Closing the dialog is "later".
fn answer(button: i32, stop_asking: bool) -> Answer {
    Answer {
        install: matches!(button, ONCE | ALWAYS),
        mode: match button {
            ALWAYS => Some(Mode::Automatic),
            _ => stop_asking.then_some(Mode::Manual),
        },
    }
}

/// Where these dialogs belong: above Backtracking's window, also while that is kept on top.
fn on_top() -> isize {
    isize::from(Preferences::for_current_user().load().pinned)
}

unsafe extern "system" fn raise(
    dialog: HWND,
    message: u32,
    _: WPARAM,
    _: LPARAM,
    on_top: isize,
) -> HRESULT {
    if message == TDN_CREATED as u32 && on_top != 0 {
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        unsafe { SetWindowPos(dialog, HWND_TOPMOST, 0, 0, 0, 0, flags) };
    }
    0
}

fn wide(value: &str) -> Vec<u16> {
    value
        .encode_utf16()
        .map(|unit| if unit == 0 { 0xfffd } else { unit })
        .chain([0])
        .collect()
}

/// The two labels of the switch that shows and hides the release notes.
fn notes_switch() -> (Vec<u16>, Vec<u16>) {
    (
        wide(tr("Show the GitHub Release notes")),
        wide(tr("Hide the GitHub Release notes")),
    )
}

/// Asks what to do with an update while Backtracking goes on recording behind the dialog.
pub(super) fn ask(update: &Available) -> Answer {
    let title = wide(tr("Backtracking update"));
    let heading = tr_with(
        "Backtracking v{version} is available",
        &[("version", &update.version)],
    );
    let restarts = tr(
        "Backtracking restarts when the update is downloaded, and begins a new capture history.",
    );
    let question = wide(&heading);
    let message = wide(&format!("{restarts}\n\n{}", preview(&update.notes)));
    let once = wide(tr("Update now"));
    // The words after the line break are the smaller note of a command link.
    let always = wide(&format!(
        "{}\n{}",
        tr("Update and turn on automatic updates"),
        tr("New versions are then downloaded in the background and installed at the next start.")
    ));
    let later = wide(tr("Ask again for the next version"));
    let never = wide(tr("Stop asking"));
    let details = wide(&update.notes);
    let (show, hide) = notes_switch();
    let buttons =
        [(ONCE, &once), (ALWAYS, &always), (LATER, &later)].map(|(id, text)| TASKDIALOG_BUTTON {
            nButtonID: id,
            pszButtonText: text.as_ptr(),
        });
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION | TDF_EXPAND_FOOTER_AREA | TDF_USE_COMMAND_LINKS,
        pszWindowTitle: title.as_ptr(),
        pszMainInstruction: question.as_ptr(),
        pszContent: message.as_ptr(),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        // The dialog can appear while the user types, so Enter must not restart the app.
        nDefaultButton: LATER,
        pfCallback: Some(raise),
        lpCallbackData: on_top(),
        pszVerificationText: never.as_ptr(),
        pszExpandedInformation: details.as_ptr(),
        // Each names what a click does while the notes are open or closed.
        pszExpandedControlText: hide.as_ptr(),
        pszCollapsedControlText: show.as_ptr(),
        cxWidth: 390,
        ..Default::default()
    };
    let mut chosen = 0;
    let mut checked = 0;
    let status = unsafe { TaskDialogIndirect(&config, &mut chosen, null_mut(), &mut checked) };
    if status < 0 {
        let message = wide(&format!(
            "{heading}\n{restarts}\n\n{}\n\n{}",
            tr("Update now?"),
            update.notes.chars().take(1200).collect::<String>()
        ));
        let action = unsafe {
            MessageBoxW(
                null_mut(),
                message.as_ptr(),
                title.as_ptr(),
                MB_YESNO | MB_DEFBUTTON2 | MB_ICONINFORMATION,
            )
        };
        chosen = if action == IDYES { ONCE } else { LATER };
    }
    answer(chosen, checked != 0)
}

pub(super) fn completed(version: &str, notes: &str) {
    let heading = tr_with(
        "Updated to Backtracking v{version}",
        &[("version", &version)],
    );
    let content = format!(
        "{}\n\n{}",
        tr("The new version started successfully."),
        preview(notes)
    );
    notice(&heading, &content, Some(notes));
}

pub(super) fn recovered(message: &str) {
    notice(
        tr("The update was not completed"),
        message,
        None,
    );
}

fn preview(notes: &str) -> String {
    let mut text = notes.chars();
    let mut preview = text.by_ref().take(360).collect::<String>();
    if text.next().is_some() {
        preview.push('…');
    }
    preview
}

fn notice(heading: &str, content: &str, notes: Option<&str>) {
    let title = wide(tr("Backtracking update"));
    let heading = wide(heading);
    let content = wide(content);
    let notes = notes.map(wide);
    let (show, hide) = notes_switch();
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION | TDF_EXPAND_FOOTER_AREA,
        dwCommonButtons: TDCBF_OK_BUTTON,
        pszWindowTitle: title.as_ptr(),
        pszMainInstruction: heading.as_ptr(),
        pszContent: content.as_ptr(),
        pfCallback: Some(raise),
        lpCallbackData: on_top(),
        pszExpandedInformation: notes.as_ref().map_or(null(), |value| value.as_ptr()),
        // Each names what a click does while the notes are open or closed.
        pszExpandedControlText: hide.as_ptr(),
        pszCollapsedControlText: show.as_ptr(),
        cxWidth: 390,
        ..Default::default()
    };
    if unsafe { TaskDialogIndirect(&config, null_mut(), null_mut(), null_mut()) } < 0 {
        unsafe {
            MessageBoxW(
                null_mut(),
                content.as_ptr(),
                heading.as_ptr(),
                MB_OK | MB_ICONINFORMATION,
            )
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_buttons_that_say_so_install_or_change_the_mode() {
        let said = |button, stop_asking| {
            let Answer { install, mode } = answer(button, stop_asking);
            (install, mode)
        };
        assert_eq!(said(ONCE, false), (true, None));
        assert_eq!(said(ONCE, true), (true, Some(Mode::Manual)));
        assert_eq!(said(ALWAYS, false), (true, Some(Mode::Automatic)));
        assert_eq!(said(ALWAYS, true), (true, Some(Mode::Automatic)));
        // Closing the dialog gives another number and is the same as "later".
        for button in [LATER, 2] {
            assert_eq!(said(button, false), (false, None));
            assert_eq!(said(button, true), (false, Some(Mode::Manual)));
        }
    }
}
