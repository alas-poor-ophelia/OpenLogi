//! Key badges: a red dot or count in the corner of a keypad key, read from
//! another app's state ([`KeyBadge`]). The live-key watcher reads them off
//! the orchestrator's lock and hands them over with
//! [`Orchestrator::set_badges`](crate::orchestrator::Orchestrator::set_badges).

use std::collections::{BTreeMap, BTreeSet};

use openlogi_core::config::KeyBadge;

/// What a key's badge shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Badge {
    /// Something is waiting, with no number to it.
    Dot,
    /// This many things are waiting; never zero.
    Count(u32),
}

/// The badge each of `sources` shows now. A source that shows none, or that
/// cannot be read here, is left out. Blocking: run it off the async threads
/// and outside the orchestrator's lock.
#[must_use]
pub fn read(sources: &BTreeSet<KeyBadge>) -> BTreeMap<KeyBadge, Badge> {
    let buttons = taskbar::buttons(
        sources
            .iter()
            .map(|KeyBadge::Taskbar(app_id)| app_id.as_str()),
    );
    sources
        .iter()
        .filter_map(|source| {
            let KeyBadge::Taskbar(app_id) = source;
            let button = buttons.get(app_id.as_str())?;
            let badge =
                parse_taskbar_text(&button.text).or_else(|| button.drawn.then_some(Badge::Dot))?;
            Some((source.clone(), badge))
        })
        .collect()
}

/// What an app's taskbar button says and shows.
#[derive(Debug)]
struct TaskbarButton {
    /// Its help text: the description the app gave its overlay icon.
    text: String,
    /// Whether a red badge is drawn on it on screen. The description and the
    /// drawn overlay can disagree: Discord has drawn a 1 for a reply that
    /// mentions the user while describing it as `0 notifications`.
    drawn: bool,
}

/// Fewest red pixels on a taskbar button that make a badge. Discord's 1 on
/// a 44×48 button is about 80; its logo and the taskbar have none.
#[cfg(any(target_os = "windows", test))]
const MIN_BADGE_PIXELS: usize = 20;

/// Whether `bgra` pixels, as a screen capture returns them, hold a red
/// badge: enough strongly red pixels, which an app's own icon rarely has.
#[cfg(any(target_os = "windows", test))]
fn has_red_badge(bgra: &[[u8; 4]]) -> bool {
    bgra.iter()
        .filter(|&&[b, g, r, _]| r > 200 && g < 90 && b < 90)
        .count()
        >= MIN_BADGE_PIXELS
}

/// The badge a taskbar button's overlay description stands for: its first
/// number as a count (none at zero), else a dot when it says "unread". So
/// `Attention requested, 3 notifications` is 3, `Unread messages` a dot, and
/// `No Notifications` or `0 Unread Notifications` nothing.
#[must_use]
pub fn parse_taskbar_text(text: &str) -> Option<Badge> {
    let digits: String = text
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect();
    if digits.is_empty() {
        return text.to_lowercase().contains("unread").then_some(Badge::Dot);
    }
    let count = digits.parse().unwrap_or(u32::MAX);
    (count > 0).then_some(Badge::Count(count))
}

#[cfg(not(target_os = "windows"))]
mod taskbar {
    use std::collections::BTreeMap;

    use super::TaskbarButton;

    /// No taskbar to read outside Windows: every app is left out.
    pub(super) fn buttons<'a>(
        app_ids: impl IntoIterator<Item = &'a str>,
    ) -> BTreeMap<&'a str, TaskbarButton> {
        app_ids
            .into_iter()
            .filter(|_| false)
            .map(|app_id| {
                let none = TaskbarButton {
                    text: String::new(),
                    drawn: false,
                };
                (app_id, none)
            })
            .collect()
    }
}

#[cfg(target_os = "windows")]
#[expect(
    unsafe_code,
    reason = "COM, UI Automation and GDI calls that read the taskbar"
)]
mod taskbar {
    use std::collections::BTreeMap;

    use tracing::debug;
    use windows::Win32::Foundation::{HWND, POINT, RECT};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, SRCCOPY, SelectObject,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, TreeScope_Descendants, UIA_AutomationIdPropertyId,
        UIA_BoundingRectanglePropertyId, UIA_ClassNamePropertyId, UIA_HelpTextPropertyId,
    };
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowExW, GA_ROOT, GetAncestor, WindowFromPoint,
    };
    use windows::core::{PCWSTR, w};

    use super::{TaskbarButton, has_red_badge};

    /// The UI Automation class of an app's button on the Windows 11 taskbar.
    const BUTTON_CLASS: &str = "Taskbar.TaskListButtonAutomationPeer";
    /// What a taskbar button's automation id puts before the app's
    /// AppUserModelID.
    const APP_ID_PREFIX: &str = "Appid: ";
    /// Largest button side captured, in pixels: a button is about 48 at 100%
    /// scale, so this leaves room for 400% and refuses anything absurd.
    const MAX_BUTTON_SIDE: i32 = 256;

    /// What each of `app_ids`' taskbar buttons says and shows: the help text,
    /// where Explorer puts the description of the button's overlay icon, and
    /// whether a red badge is drawn on it. Searches the taskbar of every
    /// display; an app without a button is left out.
    pub(super) fn buttons<'a>(
        app_ids: impl IntoIterator<Item = &'a str>,
    ) -> BTreeMap<&'a str, TaskbarButton> {
        // Declared first so it drops last, after every interface below.
        let _apartment = Apartment::enter();
        // Button rectangles and the screen capture in the same physical
        // pixels, whatever DPI awareness the agent process has.
        let _dpi = PhysicalPixels::enter();
        read(app_ids).unwrap_or_else(|error| {
            debug!(%error, "taskbar could not be read for key badges");
            BTreeMap::new()
        })
    }

    fn read<'a>(
        app_ids: impl IntoIterator<Item = &'a str>,
    ) -> windows::core::Result<BTreeMap<&'a str, TaskbarButton>> {
        // Each wanted app's text, and where its buttons are with the taskbar
        // each is on.
        let mut found: BTreeMap<String, (String, Vec<(RECT, HWND)>)> = BTreeMap::new();
        // SAFETY: the calls below run inside the apartment `buttons` entered
        // on this thread, pass only values this function owns, and every
        // interface they return is released before it leaves.
        unsafe {
            let automation: IUIAutomation =
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
            // Every app button with its id, text and place, in one search and
            // one round trip to Explorer per taskbar: the main one and each
            // other display's. Found by window class, which costs nothing,
            // where a UI Automation search of the desktop walks every window.
            let buttons = automation
                .CreatePropertyCondition(UIA_ClassNamePropertyId, &VARIANT::from(BUTTON_CLASS))?;
            let cache = automation.CreateCacheRequest()?;
            cache.AddProperty(UIA_AutomationIdPropertyId)?;
            cache.AddProperty(UIA_HelpTextPropertyId)?;
            cache.AddProperty(UIA_BoundingRectanglePropertyId)?;
            for class in [w!("Shell_TrayWnd"), w!("Shell_SecondaryTrayWnd")] {
                let mut after = None;
                while let Ok(taskbar) = FindWindowExW(None, after, class, PCWSTR::null()) {
                    after = Some(taskbar);
                    // A taskbar or button that cannot be read (Explorer
                    // restarting, a button closing) is skipped: the others
                    // still count.
                    let Ok(within) = automation.ElementFromHandle(taskbar).and_then(|element| {
                        element.FindAllBuildCache(TreeScope_Descendants, &buttons, &cache)
                    }) else {
                        continue;
                    };
                    for button in 0..within.Length().unwrap_or(0) {
                        let Ok(button) = within.GetElement(button) else {
                            continue;
                        };
                        let (Ok(id), Ok(text)) =
                            (button.CachedAutomationId(), button.CachedHelpText())
                        else {
                            continue;
                        };
                        let Some(app_id) = id
                            .to_string()
                            .strip_prefix(APP_ID_PREFIX)
                            .map(str::to_owned)
                        else {
                            continue;
                        };
                        let (kept, places) = found.entry(app_id).or_default();
                        // One app may have a button on several displays'
                        // taskbars; the one that says something wins.
                        if kept.is_empty() {
                            *kept = text.to_string();
                        }
                        if let Ok(rect) = button.CachedBoundingRectangle() {
                            places.push((rect, taskbar));
                        }
                    }
                }
            }
        }
        Ok(app_ids
            .into_iter()
            .filter_map(|app_id| {
                let (text, places) = found.remove(app_id)?;
                let drawn = places
                    .iter()
                    .any(|&(rect, taskbar)| badge_drawn(rect, taskbar));
                Some((app_id, TaskbarButton { text, drawn }))
            })
            .collect())
    }

    /// Whether a red badge is drawn on the button at `rect` of `taskbar`, as
    /// the screen shows it now. False when the button is not on screen: a
    /// window in front of the taskbar, such as a full-screen game, would be
    /// read instead.
    fn badge_drawn(rect: RECT, taskbar: HWND) -> bool {
        let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
        if !(1..=MAX_BUTTON_SIDE).contains(&width) || !(1..=MAX_BUTTON_SIDE).contains(&height) {
            return false;
        }
        let centre = POINT {
            x: rect.left + width / 2,
            y: rect.top + height / 2,
        };
        // SAFETY: plain window lookups by value; a stale handle answers a
        // null window, which compares unequal.
        let on_top = unsafe { GetAncestor(WindowFromPoint(centre), GA_ROOT) } == taskbar;
        on_top && capture(rect.left, rect.top, width, height).is_some_and(|px| has_red_badge(&px))
    }

    /// The screen's pixels in the rectangle at (`x`, `y`) of `width` by
    /// `height`, top row first, as BGRA.
    fn capture(x: i32, y: i32, width: i32, height: i32) -> Option<Vec<[u8; 4]>> {
        #[expect(
            clippy::cast_sign_loss,
            reason = "badge_drawn bounds both sides to 1..=MAX_BUTTON_SIDE"
        )]
        let mut pixels = vec![[0u8; 4]; (width * height) as usize];
        // SAFETY: every GDI object made here is released before returning:
        // the bitmap is selected out before it is deleted, and the screen DC
        // is released to the desktop it came from. `pixels` holds exactly
        // `width * height` 32-bit pixels, the size `info` asks GetDIBits for.
        unsafe {
            let screen = GetDC(None);
            if screen.is_invalid() {
                return None;
            }
            let memory = CreateCompatibleDC(Some(screen));
            let bitmap = CreateCompatibleBitmap(screen, width, height);
            let previous = SelectObject(memory, bitmap.into());
            let copied = BitBlt(memory, 0, 0, width, height, Some(screen), x, y, SRCCOPY).is_ok();
            SelectObject(memory, previous);
            let mut info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    #[expect(clippy::cast_possible_truncation, reason = "a 40-byte header")]
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    // Negative: rows top-down.
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            #[expect(clippy::cast_sign_loss, reason = "height is positive")]
            let lines = GetDIBits(
                memory,
                bitmap,
                0,
                height as u32,
                Some(pixels.as_mut_ptr().cast()),
                &raw mut info,
                DIB_RGB_COLORS,
            );
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(memory);
            ReleaseDC(None, screen);
            (copied && lines == height).then_some(pixels)
        }
    }

    /// Physical-pixel DPI awareness on this thread for as long as the guard
    /// lives; the thread's own awareness comes back on drop.
    struct PhysicalPixels(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT);

    impl PhysicalPixels {
        fn enter() -> Self {
            // SAFETY: changes only this thread's awareness, and returns the
            // previous one, which drop restores.
            Self(unsafe {
                SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
            })
        }
    }

    impl Drop for PhysicalPixels {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: restores the awareness `enter` replaced, on the
                // same thread: the guard lives in one stack frame.
                unsafe { SetThreadDpiAwarenessContext(self.0) };
            }
        }
    }

    /// The multithreaded COM apartment, entered on this thread for as long as
    /// the guard lives.
    struct Apartment {
        /// Whether entering added to the thread's count, which then owes a
        /// `CoUninitialize`: true for `S_OK` and `S_FALSE`.
        owned: bool,
    }

    impl Apartment {
        fn enter() -> Self {
            // SAFETY: no reserved parameter, and a single concurrency flag.
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            Self { owned: hr.is_ok() }
        }
    }

    impl Drop for Apartment {
        fn drop(&mut self) {
            if self.owned {
                // SAFETY: pairs the successful `CoInitializeEx` of `enter`,
                // on the same thread: the guard lives in one stack frame.
                unsafe { CoUninitialize() };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Discord's blurple and white, the dark taskbar, and reds too orange or
    /// too few to be a badge are not one; enough badge red is.
    #[test]
    fn only_enough_strong_red_is_a_badge() {
        let blurple = [0xf2, 0x65, 0x58, 0xff];
        let taskbar = [0x20, 0x20, 0x20, 0xff];
        let badge = [0x45, 0x42, 0xed, 0xff];
        let orange = [0x28, 0x8c, 0xf2, 0xff];
        let mut icon = vec![blurple; 1000];
        icon.extend([[0xff; 4]; 200]);
        icon.extend([taskbar; 900]);
        assert!(!has_red_badge(&icon));
        icon.extend([orange; 200]);
        assert!(!has_red_badge(&icon), "orange is not a badge");
        icon.extend([badge; MIN_BADGE_PIXELS - 1]);
        assert!(
            !has_red_badge(&icon),
            "a few stray red pixels are not a badge"
        );
        icon.push(badge);
        assert!(has_red_badge(&icon));
    }

    /// The texts are those Windows 11 showed for Discord, Slack and Signal.
    #[test]
    fn taskbar_text_is_a_count_a_dot_or_nothing() {
        for (text, badge) in [
            (
                "Attention requested, 3 notifications",
                Some(Badge::Count(3)),
            ),
            ("12 notifications", Some(Badge::Count(12))),
            ("Unread messages", Some(Badge::Dot)),
            ("You have unread messages", Some(Badge::Dot)),
            ("No Notifications", None),
            ("Attention requested, 0 notifications", None),
            ("0 Unread Notifications", None),
            ("Attention requested", None),
            ("", None),
        ] {
            assert_eq!(parse_taskbar_text(text), badge, "{text:?}");
        }
    }
}
