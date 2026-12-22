use std::mem::size_of;
use std::ptr::{null, null_mut};

use windows_sys::Win32::UI::Controls::{
    TASKDIALOG_BUTTON, TASKDIALOGCONFIG, TDCBF_OK_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION,
    TDF_EXPAND_FOOTER_AREA, TaskDialogIndirect,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONINFORMATION, MB_OK, MessageBoxW};

use semver::Version;

use super::Available;
use crate::messages::{chinese, pick};

const ENABLE: i32 = 101;
const DEFER: i32 = 102;

pub(super) enum Consent {
    Enable,
    Defer,
    Never,
}

fn wide(value: &str) -> Vec<u16> {
    value
        .encode_utf16()
        .map(|unit| if unit == 0 { 0xfffd } else { unit })
        .chain([0])
        .collect()
}

fn available(version: &Version) -> String {
    if chinese() {
        format!("有新版本 v{version}")
    } else {
        format!("Backtracking v{version} is available")
    }
}

/// The two labels of the switch that shows and hides the release notes.
fn notes_switch() -> (Vec<u16>, Vec<u16>) {
    (
        wide(pick(
            "Show the GitHub Release notes",
            "顯示 GitHub Release 更新內容",
        )),
        wide(pick(
            "Hide the GitHub Release notes",
            "收合 GitHub Release 更新內容",
        )),
    )
}

pub(super) fn ask(update: &Available) -> Consent {
    let title = wide(pick("Backtracking update", "Backtracking 更新"));
    let heading = available(&update.version);
    let question = wide(&heading);
    let message = wide(&format!(
        "{}\n\n{}",
        pick(
            "Backtracking will then check for verified updates and install them each time it starts.",
            "同意後，Backtracking 會在每次啟動時自動檢查並安裝已驗證的更新。",
        ),
        preview(&update.notes)
    ));
    let enable = wide(pick(
        "Update and turn on automatic updates",
        "更新並啟用自動更新",
    ));
    let defer = wide(pick("Ask again for the next version", "下個版本再提示"));
    let never = wide(pick("Stop asking", "不再顯示更新詢問"));
    let details = wide(&update.notes);
    let (expand, collapse) = notes_switch();
    let buttons = [
        TASKDIALOG_BUTTON {
            nButtonID: ENABLE,
            pszButtonText: enable.as_ptr(),
        },
        TASKDIALOG_BUTTON {
            nButtonID: DEFER,
            pszButtonText: defer.as_ptr(),
        },
    ];
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION | TDF_EXPAND_FOOTER_AREA,
        pszWindowTitle: title.as_ptr(),
        pszMainInstruction: question.as_ptr(),
        pszContent: message.as_ptr(),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        nDefaultButton: DEFER,
        pszVerificationText: never.as_ptr(),
        pszExpandedInformation: details.as_ptr(),
        pszExpandedControlText: expand.as_ptr(),
        pszCollapsedControlText: collapse.as_ptr(),
        cxWidth: 390,
        ..Default::default()
    };
    let mut chosen = 0;
    let mut checked = 0;
    let status = unsafe { TaskDialogIndirect(&config, &mut chosen, null_mut(), &mut checked) };
    if status < 0 {
        let message = wide(&format!(
            "{heading}\n{}\n\n{}",
            pick(
                "Update now and turn on automatic updates?",
                "是否更新並啟用自動更新？",
            ),
            update.notes.chars().take(1200).collect::<String>()
        ));
        let action = unsafe {
            MessageBoxW(
                null_mut(),
                message.as_ptr(),
                title.as_ptr(),
                windows_sys::Win32::UI::WindowsAndMessaging::MB_YESNO | MB_ICONINFORMATION,
            )
        };
        return if action == IDYES {
            Consent::Enable
        } else {
            Consent::Defer
        };
    }
    if chosen == ENABLE {
        Consent::Enable
    } else if checked != 0 {
        Consent::Never
    } else {
        Consent::Defer
    }
}

pub(super) fn completed(version: &str, notes: &str) {
    let heading = format!(
        "{} v{version}",
        pick("Updated to Backtracking", "已更新至 Backtracking")
    );
    let content = format!(
        "{}\n\n{}",
        pick(
            "The new version started successfully.",
            "Backtracking 已成功啟動新版。",
        ),
        preview(notes)
    );
    notice(&heading, &content, Some(notes));
}

pub(super) fn recovered(message: &str) {
    notice(
        pick("The update was not completed", "更新未完成"),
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
    let title = wide(pick("Backtracking update", "Backtracking 更新"));
    let heading = wide(heading);
    let content = wide(content);
    let notes = notes.map(wide);
    let (expand, collapse) = notes_switch();
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION | TDF_EXPAND_FOOTER_AREA,
        dwCommonButtons: TDCBF_OK_BUTTON,
        pszWindowTitle: title.as_ptr(),
        pszMainInstruction: heading.as_ptr(),
        pszContent: content.as_ptr(),
        pszExpandedInformation: notes.as_ref().map_or(null(), |value| value.as_ptr()),
        pszExpandedControlText: expand.as_ptr(),
        pszCollapsedControlText: collapse.as_ptr(),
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
