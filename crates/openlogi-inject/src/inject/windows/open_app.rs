//! Open Application on Windows: bring an app that is already running to the
//! front instead of launching it again.
//!
//! Handing a running app's path to the shell starts a second instance, which
//! most apps turn into "open another window" (Firefox) or "follow this link"
//! (Discord), and Windows keeps that instance from taking the foreground,
//! because the agent did not receive the key press as input. So a target that
//! names an app — an `.exe`, or a bare `scheme://` naming the app registered
//! for it — is looked for among the open windows first and focused when
//! found. Anything else (a folder, a document, a URL with a path) opens as
//! before, with the launched app allowed to come to the front.

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::Shell::{ASSOCF_NONE, ASSOCSTR_EXECUTABLE, AssocQueryStringW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, EnumWindows, GW_OWNER, GWL_EXSTYLE, GetWindow,
    GetWindowLongW, GetWindowTextLengthW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    SW_RESTORE, SetForegroundWindow, ShowWindow, WS_EX_TOOLWINDOW,
};

/// What an Open Application target says about the program it runs.
#[derive(Debug, PartialEq, Eq)]
enum AppTarget<'a> {
    /// An executable file: this program.
    Exe(&'a str),
    /// A link scheme alone (`discord://`): the program registered for it.
    Scheme(&'a str),
}

/// The program `target` names, or `None` when it names something to open —
/// a folder, a document, a link to a page — which a running program would
/// not stand for.
fn app_target(target: &str) -> Option<AppTarget<'_>> {
    if Path::new(target)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return Some(AppTarget::Exe(target));
    }
    let (scheme, rest) = target.split_once(':')?;
    let bare = rest.is_empty() || rest == "//";
    // One letter is a drive (`C:`), not a scheme.
    let is_scheme = scheme.len() > 1
        && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    (bare && is_scheme).then_some(AppTarget::Scheme(scheme))
}

/// Bring the app `target` names to the front when one of its windows is
/// open or minimized. Answers whether it did, so the caller launches the
/// target only when nothing was focused.
pub(in crate::inject) fn focus_running(target: &str) -> bool {
    let Some(app) = app_target(target) else {
        return false;
    };
    let exe = match app {
        AppTarget::Exe(path) => path.to_owned(),
        AppTarget::Scheme(scheme) => match scheme_executable(scheme) {
            Some(exe) => exe,
            None => return false,
        },
    };
    let Some(window) = top_window_of(&exe) else {
        return false;
    };
    // SAFETY: `window` came from EnumWindows just now; a window closed since
    // makes these calls fail, which is harmless.
    unsafe {
        if IsIconic(window) != 0 {
            ShowWindow(window, SW_RESTORE);
        }
        gain_foreground_rights();
        if SetForegroundWindow(window) == 0 {
            tracing::debug!(exe, "Windows refused to bring the running app to the front");
        }
    }
    true
}

/// Let the app about to be launched take the foreground, which Windows
/// otherwise refuses it because the agent did not receive the key press.
pub(in crate::inject) fn allow_launched_foreground() {
    gain_foreground_rights();
    // SAFETY: no pointers; ASFW_ANY lets whichever process asks next.
    unsafe { AllowSetForegroundWindow(ASFW_ANY) };
}

/// Make this process the one that received the last input, which is what
/// Windows asks of a process that sets or hands over the foreground. An
/// empty mouse input moves and clicks nothing, and unlike a tapped Alt it
/// opens no app's menu bar.
fn gain_foreground_rights() {
    super::send_inputs(&[super::mouse_input(0, 0)]);
}

/// The program registered to open `scheme` links, as Windows resolves it.
fn scheme_executable(scheme: &str) -> Option<String> {
    let scheme = wide(scheme);
    let mut buffer = [0u16; 1024];
    let mut len = u32::try_from(buffer.len()).ok()?;
    // SAFETY: `scheme` is NUL-terminated, and `len` is `buffer`'s length in
    // characters, which the call writes within and updates.
    let hr = unsafe {
        AssocQueryStringW(
            ASSOCF_NONE,
            ASSOCSTR_EXECUTABLE,
            scheme.as_ptr(),
            std::ptr::null(),
            buffer.as_mut_ptr(),
            &raw mut len,
        )
    };
    (hr >= 0).then(|| from_wide(&buffer))
}

/// The open window of the program at `exe` nearest the top of the window
/// order — the one used last — among windows a user can switch to:
/// top-level, shown or minimized, titled, and not a tool window or one
/// another window owns.
fn top_window_of(exe: &str) -> Option<HWND> {
    struct Search<'a> {
        exe: &'a str,
        found: Option<HWND>,
    }

    unsafe extern "system" fn visit(window: HWND, search: LPARAM) -> i32 {
        // SAFETY: `search` is the `Search` `top_window_of` passed, which
        // outlives the EnumWindows call that invokes this.
        let search = unsafe { &mut *(search as *mut Search<'_>) };
        if is_switchable(window)
            && process_image(window).is_some_and(|image| image.eq_ignore_ascii_case(search.exe))
        {
            search.found = Some(window);
            return 0;
        }
        1
    }

    let mut search = Search { exe, found: None };
    // SAFETY: `visit` reads the `Search` only while EnumWindows runs, and
    // EnumWindows returns before `search` goes out of scope.
    unsafe { EnumWindows(Some(visit), (&raw mut search) as LPARAM) };
    search.found
}

/// Whether `window` is one the taskbar and Alt+Tab offer.
fn is_switchable(window: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: `window` comes from EnumWindows, and `cloaked` is the 4 bytes
    // DWMWA_CLOAKED writes.
    unsafe {
        let style = u32::from_ne_bytes(GetWindowLongW(window, GWL_EXSTYLE).to_ne_bytes());
        let is_cloaked = DwmGetWindowAttribute(
            window,
            u32::try_from(DWMWA_CLOAKED).unwrap_or_default(),
            (&raw mut cloaked).cast(),
            4,
        ) >= 0
            && cloaked != 0;
        (IsWindowVisible(window) != 0 || IsIconic(window) != 0)
            && GetWindow(window, GW_OWNER).is_null()
            && style & WS_EX_TOOLWINDOW == 0
            && GetWindowTextLengthW(window) > 0
            && !is_cloaked
    }
}

/// The full path of the program that owns `window`; `None` when its process
/// cannot be asked, as for one running elevated.
fn process_image(window: HWND) -> Option<String> {
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out pointer; the process handle opened here
    // is closed before returning, and `len` is `buffer`'s length in
    // characters, which the call writes within and updates.
    unsafe {
        GetWindowThreadProcessId(window, &raw mut pid);
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut buffer = [0u16; 1024];
        let mut len = u32::try_from(buffer.len()).unwrap_or_default();
        let ok = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            buffer.as_mut_ptr(),
            &raw mut len,
        );
        CloseHandle(process);
        (ok != 0).then(|| from_wide(&buffer))
    }
}

fn wide(text: &str) -> Vec<u16> {
    std::ffi::OsStr::new(text)
        .encode_wide()
        .chain(Some(0))
        .collect()
}

/// The text in `buffer` up to its first NUL.
fn from_wide(buffer: &[u16]) -> String {
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    OsString::from_wide(&buffer[..end])
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a program or a bare link scheme names an app to focus; a page,
    /// a folder, a drive or a document opens as before.
    #[test]
    fn only_programs_and_bare_schemes_name_an_app() {
        for (target, app) in [
            (
                r"C:\Program Files\Mozilla Firefox\firefox.EXE",
                Some(AppTarget::Exe(
                    r"C:\Program Files\Mozilla Firefox\firefox.EXE",
                )),
            ),
            ("discord://", Some(AppTarget::Scheme("discord"))),
            ("ms-settings:", Some(AppTarget::Scheme("ms-settings"))),
            ("https://example.com/", None),
            ("discord://-/channels/@me", None),
            ("ms-settings:display", None),
            (r"C:\Users\me\Downloads", None),
            ("C:", None),
            (r"C:\Users\me\notes.txt", None),
            (r"C:\tools\run.exe.txt", None),
        ] {
            assert_eq!(app_target(target), app, "{target}");
        }
    }
}
