//! Window messages that have to be handled before egui sees them.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use eframe::egui;
use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    PtInRect, ScreenToClient,
};
use windows_sys::Win32::System::DataExchange::AddClipboardFormatListener;
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent, VK_CONTROL, VK_DELETE, VK_INSERT, VK_MENU, VK_SHIFT, VK_V,
};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetClassNameW, GetClientRect, GetCursorPos, GetWindowPlacement, GetWindowRect, HTCAPTION, HTCLIENT, HTMAXBUTTON, HTTOP, HTTOPLEFT,
    HTTOPRIGHT, IsWindowVisible, IsZoomed, NCCALCSIZE_PARAMS, SM_CXPADDEDBORDER, SM_CYFRAME, SW_HIDE, SW_MAXIMIZE, SW_RESTORE,
    SW_SHOWMAXIMIZED, SW_SHOWMINIMIZED, SetWindowPlacement, WINDOWPLACEMENT, WPF_RESTORETOMAXIMIZED,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, ShowWindow,
    WM_CLIPBOARDUPDATE, WM_KEYDOWN, WM_NCCALCSIZE, WM_NCHITTEST, WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN,
    WM_NCLBUTTONUP, WM_NCMOUSELEAVE, WM_NCMOUSEMOVE,
};

/// What egui would swallow or misread.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Shortcut {
    /// egui only reports a paste of text or of a picture, never one of files, and
    /// decodes the picture on the UI thread.
    Paste,
    /// egui takes Shift+Delete for "cut".
    DeleteForever,
    /// Another program changed the clipboard, or this one did.
    ClipboardChanged,
    /// The mouse came to or left the maximize button.
    Redraw,
}

/// Where the parts of our own title bar are, in screen pixels inside the window.
#[derive(Clone, Default)]
pub struct TitleBar {
    height: i32,
    /// Tabs and buttons. The rest moves the window.
    controls: Vec<RECT>,
    maximize: RECT,
}

impl TitleBar {
    pub fn new(height: f32, controls: &[egui::Rect], maximize: egui::Rect, scale: f32) -> Self {
        let pixels = |r: &egui::Rect| RECT {
            left: (r.left() * scale) as i32,
            top: (r.top() * scale) as i32,
            right: (r.right() * scale) as i32,
            bottom: (r.bottom() * scale) as i32,
        };
        Self {
            height: (height * scale) as i32,
            controls: controls.iter().map(pixels).collect(),
            maximize: pixels(&maximize),
        }
    }

    fn part_at(&self, point: POINT) -> u32 {
        // SAFETY: plain values.
        let inside = |rect: &RECT| unsafe { PtInRect(rect, point) != 0 };
        if inside(&self.maximize) {
            // Windows 11 shows its snap layouts for this.
            HTMAXBUTTON
        } else if point.y < self.height && !self.controls.iter().any(inside) {
            HTCAPTION
        } else {
            HTCLIENT
        }
    }
}

static TITLE_BAR: Mutex<Option<TitleBar>> = Mutex::new(None);
static OVER_MAXIMIZE: AtomicBool = AtomicBool::new(false);

/// Call in every frame, with the places the title bar was just drawn at.
pub fn set_title_bar(bar: TitleBar) {
    *TITLE_BAR.lock().unwrap() = Some(bar);
}

/// Windows keeps the mouse over this button to itself, so egui cannot tell.
pub fn over_maximize() -> bool {
    OVER_MAXIMIZE.load(Ordering::Relaxed)
}

/// The mouse, in pixels of the whole desktop.
pub fn cursor() -> (i32, i32) {
    let mut point = POINT { x: 0, y: 0 };
    // SAFETY: live output.
    unsafe { GetCursorPos(&mut point) };
    (point.x, point.y)
}

/// Where a window is while it is not maximized, in screen pixels.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Placement {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub maximized: bool,
}

fn placement_of(window: HWND) -> Option<WINDOWPLACEMENT> {
    let mut place = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
    // SAFETY: live output. A closed window only makes it fail.
    (unsafe { GetWindowPlacement(window, &mut place) } != 0).then_some(place)
}

/// Quick enough for every frame.
pub fn placement(window: isize) -> Option<Placement> {
    let place = placement_of(window as HWND)?;
    let RECT { left, top, right, bottom } = place.rcNormalPosition;
    // A minimized window remembers whether it comes back maximized.
    let maximized = place.showCmd == SW_SHOWMAXIMIZED as u32
        || place.showCmd == SW_SHOWMINIMIZED as u32 && place.flags & WPF_RESTORETOMAXIMIZED != 0;
    Some(Placement { left, top, right, bottom, maximized })
}

/// Puts a window that is not visible yet back where it was. Maximizing is up to
/// the caller.
pub fn place(window: isize, to: Placement) {
    let window = window as HWND;
    if to.right - to.left < 200 || to.bottom - to.top < 150 {
        return;
    }
    let Placement { left, top, right, bottom, .. } = within_reach(to, &screens());
    let rect = RECT { left, top, right, bottom };
    // SAFETY: plain values and a live window of this thread.
    unsafe {
        let Some(mut place) = placement_of(window) else { return };
        place.rcNormalPosition = rect;
        place.showCmd = SW_HIDE as u32;
        place.flags = 0;
        // Twice: a screen with another scale changes the size the first time.
        SetWindowPlacement(window, &place);
        SetWindowPlacement(window, &place);
    }
}

/// A screen, without the taskbar.
#[derive(Clone, Copy, Debug)]
struct Screen {
    handle: isize,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    dpi: u32,
}

fn screens() -> Vec<Screen> {
    unsafe extern "system" fn add(screen: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> i32 {
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let (mut dpi, mut same) = (96, 96);
        // SAFETY: live outputs, and `list` is the vector below.
        unsafe {
            if GetMonitorInfoW(screen, &mut info) != 0 {
                GetDpiForMonitor(screen, 0, &mut dpi, &mut same);
                let RECT { left, top, right, bottom } = info.rcWork;
                (*(list as *mut Vec<Screen>)).push(Screen { handle: screen as isize, left, top, right, bottom, dpi });
            }
        }
        1
    }
    let mut list: Vec<Screen> = Vec::new();
    // SAFETY: the callback only runs during the call.
    unsafe { EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(add), &raw mut list as LPARAM) };
    list
}

/// Moves a window that is mostly outside of all screens onto the nearest one, for
/// example if its screen is gone. It keeps its size if that fits.
fn within_reach(place: Placement, screens: &[Screen]) -> Placement {
    let shared = |s: &Screen, left: i32, top: i32, right: i32, bottom: i32| {
        let width = i64::from(s.right.min(right)) - i64::from(s.left.max(left));
        let height = i64::from(s.bottom.min(bottom)) - i64::from(s.top.max(top));
        width.max(0) * height.max(0)
    };
    let Placement { left, top, right, bottom, .. } = place;
    let (width, height) = (right - left, bottom - top);
    let seen: i64 = screens.iter().map(|s| shared(s, left, top, right, bottom)).sum();
    // Enough of the title bar must be on a screen to get hold of it.
    let handle = screens.iter().any(|s| shared(s, left + 40, top, right - 40, top + 40) > 0);
    if handle && seen * 2 >= i64::from(width) * i64::from(height) {
        return place;
    }
    let far = |s: &Screen| {
        let outside = |low: i32, high: i32, from: i32, to: i32| i64::from((from - high).max(low - to).max(0));
        let (x, y) = (outside(left, right, s.left, s.right), outside(top, bottom, s.top, s.bottom));
        (x * x + y * y, -shared(s, left, top, right, bottom))
    };
    let Some(near) = screens.iter().min_by_key(|s| far(s)) else { return place };
    let (width, height) = (width.min(near.right - near.left), height.min(near.bottom - near.top));
    let left = left.clamp(near.left, near.right - width);
    let top = top.clamp(near.top, near.bottom - height);
    Placement { left, top, right: left + width, bottom: top + height, ..place }
}

/// A good place for another window: the same one on the next screen, or a bit
/// further down if there is only one.
pub fn beside(window: isize) -> Option<Placement> {
    // SAFETY: a closed window only gives the nearest screen of nothing.
    let screen = unsafe { MonitorFromWindow(window as HWND, MONITOR_DEFAULTTONEAREST) } as isize;
    let screens = screens();
    let here = screens.iter().position(|s| s.handle == screen)?;
    Some(next_to(placement(window)?, &screens, here))
}

fn next_to(place: Placement, screens: &[Screen], here: usize) -> Placement {
    let (from, to) = (screens[here], screens[(here + 1) % screens.len()]);
    let scale = |pixels: i32| (i64::from(pixels) * i64::from(to.dpi) / i64::from(from.dpi)) as i32;
    let width = scale(place.right - place.left).min(to.right - to.left);
    let height = scale(place.bottom - place.top).min(to.bottom - to.top);
    const STEP: i32 = 32;
    let step = if screens.len() == 1 { STEP } else { 0 };
    let left = (to.left + scale(place.left - from.left) + step).clamp(to.left, to.right - width);
    let top = (to.top + scale(place.top - from.top) + step).clamp(to.top, to.bottom - height);
    let moved = Placement { left, top, right: left + width, bottom: top + height, ..place };
    if moved == place {
        // In the last corner already.
        return Placement { left: to.left, top: to.top, right: to.left + width, bottom: to.top + height, ..place };
    }
    moved
}

/// Where a new window can go, if another one of FastFiles is exactly at `wanted`.
pub fn uncovered(window: isize, wanted: Placement) -> Placement {
    let mut class = [0u16; 128];
    let title: Vec<u16> = "FastFiles\0".encode_utf16().collect();
    let mut result = wanted;
    // Once for each window that can be in the way.
    for _ in 0..8 {
        let mut other = std::ptr::null_mut();
        let mut covered = None;
        // SAFETY: zero-terminated strings, and only queries.
        unsafe {
            GetClassNameW(window as HWND, class.as_mut_ptr(), class.len() as i32 - 1);
            loop {
                other = FindWindowExW(std::ptr::null_mut(), other, class.as_ptr(), title.as_ptr());
                if other.is_null() {
                    break;
                }
                let theirs = placement(other as isize).filter(|_| other != window as HWND && IsWindowVisible(other) != 0);
                if theirs == Some(result) {
                    covered = Some(other as isize);
                    break;
                }
            }
        }
        match covered.and_then(beside) {
            Some(free) => result = free,
            None => return result,
        }
    }
    result
}

type Handler = Box<dyn Fn(Shortcut) + Send + Sync>;

static HANDLER: OnceLock<Handler> = OnceLock::new();
static TYPING: AtomicBool = AtomicBool::new(false);

/// While a text field has the focus, these keys belong to it.
pub fn set_typing(typing: bool) {
    TYPING.store(typing, Ordering::Relaxed);
}

/// Call once, from the thread that owns the window.
pub fn attach(window: isize, handler: impl Fn(Shortcut) + Send + Sync + 'static) {
    if window == 0 || HANDLER.set(Box::new(handler)).is_err() {
        return;
    }
    // SAFETY: the window belongs to this thread, and `procedure` lives forever.
    unsafe {
        let window = window as HWND;
        // For the thin border and the menus that Windows still draws.
        let dark = 1i32;
        DwmSetWindowAttribute(window, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, (&raw const dark).cast(), 4);
        let (mut before, mut outer) = (RECT::default(), RECT::default());
        GetClientRect(window, &mut before);
        GetWindowRect(window, &mut outer);
        SetWindowSubclass(window, Some(procedure), 1, 0);
        AddClipboardFormatListener(window);
        // Takes the title bar of Windows away, and keeps the size of the inside.
        let flags = SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOACTIVATE;
        SetWindowPos(window, std::ptr::null_mut(), 0, 0, 0, 0, flags | SWP_NOMOVE | SWP_NOSIZE);
        let mut after = RECT::default();
        GetClientRect(window, &mut after);
        let height = outer.bottom - outer.top - (after.bottom - before.bottom);
        SetWindowPos(window, std::ptr::null_mut(), 0, 0, outer.right - outer.left, height, flags | SWP_NOMOVE);
    }
}

/// How far a window reaches over the screen when it is maximized.
unsafe fn frame_height(window: HWND) -> i32 {
    // SAFETY: plain queries about a live window.
    unsafe {
        let dpi = GetDpiForWindow(window);
        GetSystemMetricsForDpi(SM_CYFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
    }
}

/// Everything about the title bar that Windows asks for. `None`: not our business.
unsafe fn title_bar(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    let on_maximize = wparam == HTMAXBUTTON as usize;
    // SAFETY: called from the window procedure with the arguments of the message.
    unsafe {
        match message {
            WM_NCCALCSIZE if wparam != 0 => {
                let params = &mut *(lparam as *mut NCCALCSIZE_PARAMS);
                let top = params.rgrc[0].top;
                let result = DefSubclassProc(window, message, wparam, lparam);
                let params = &mut *(lparam as *mut NCCALCSIZE_PARAMS);
                params.rgrc[0].top = top + if IsZoomed(window) != 0 { frame_height(window) } else { 0 };
                Some(result)
            }
            WM_NCHITTEST => {
                let part = DefSubclassProc(window, message, wparam, lparam);
                if part != HTCLIENT as isize {
                    return Some(part);
                }
                let mut point = POINT { x: lparam as i16 as i32, y: (lparam >> 16) as i16 as i32 };
                ScreenToClient(window, &mut point);
                let edge = frame_height(window);
                if point.y < edge && IsZoomed(window) == 0 {
                    let mut inside = RECT::default();
                    GetClientRect(window, &mut inside);
                    return Some(match point.x {
                        x if x < edge => HTTOPLEFT,
                        x if x >= inside.right - edge => HTTOPRIGHT,
                        _ => HTTOP,
                    } as isize);
                }
                let bar = TITLE_BAR.lock().unwrap();
                Some(bar.as_ref().map_or(HTCLIENT, |bar| bar.part_at(point)) as isize)
            }
            WM_NCMOUSEMOVE | WM_NCMOUSELEAVE => {
                let over = message == WM_NCMOUSEMOVE && on_maximize;
                if OVER_MAXIMIZE.swap(over, Ordering::Relaxed) != over {
                    if over {
                        let mut track = TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE | TME_NONCLIENT,
                            hwndTrack: window,
                            dwHoverTime: 0,
                        };
                        TrackMouseEvent(&mut track);
                    }
                    send(Shortcut::Redraw);
                }
                None
            }
            // Windows would draw an old-fashioned button.
            WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if on_maximize => Some(0),
            WM_NCLBUTTONUP if on_maximize => {
                ShowWindow(window, if IsZoomed(window) != 0 { SW_RESTORE } else { SW_MAXIMIZE });
                Some(0)
            }
            _ => None,
        }
    }
}

fn send(shortcut: Shortcut) {
    if let Some(handler) = HANDLER.get() {
        handler(shortcut);
    }
}

fn is_down(key: u16) -> bool {
    // SAFETY: no pointers.
    unsafe { GetKeyState(key as i32) < 0 }
}

fn shortcut(key: u16) -> Option<Shortcut> {
    match (is_down(VK_CONTROL), is_down(VK_SHIFT), is_down(VK_MENU), key) {
        (true, false, false, VK_V) | (false, true, false, VK_INSERT) => Some(Shortcut::Paste),
        (false, true, false, VK_DELETE) => Some(Shortcut::DeleteForever),
        _ => None,
    }
}

unsafe extern "system" fn procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if crate::drag::forward(message, wparam, lparam) {
        return 0;
    }
    // SAFETY: the arguments of this very message.
    if let Some(result) = unsafe { title_bar(window, message, wparam, lparam) } {
        return result;
    }
    match message {
        WM_CLIPBOARDUPDATE => send(Shortcut::ClipboardChanged),
        WM_KEYDOWN if !TYPING.load(Ordering::Relaxed) => {
            if let Some(shortcut) = shortcut(wparam as u16) {
                // Bit 30: the key is being held down.
                if lparam & (1 << 30) == 0 {
                    send(shortcut);
                }
                return 0;
            }
        }
        _ => {}
    }
    // SAFETY: passes the message on unchanged.
    unsafe { DefSubclassProc(window, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Rect, pos2};

    #[test]
    fn screens_that_are_gone() {
        let screen = |left, top, right, bottom| Screen { handle: 0, left, top, right, bottom, dpi: 96 };
        let place = |left, top, right, bottom| Placement { left, top, right, bottom, maximized: true };
        let two = [screen(0, 0, 2560, 1400), screen(-1920, 0, 0, 1040)];
        for fine in [
            place(100, 100, 1300, 900),
            place(-1800, 50, -600, 750),
            // On both screens, with the frame a bit outside, and partly outside.
            place(-600, 100, 600, 800),
            place(-8, 0, 1288, 1408),
            place(1900, 900, 3000, 1500),
        ] {
            assert_eq!(within_reach(fine, &two), fine);
        }
        assert_eq!(within_reach(place(4000, 3000, 5200, 3700), &two), place(1360, 700, 2560, 1400));
        assert_eq!(within_reach(place(-1800, 50, -600, 750), &two[..1]), place(0, 50, 1200, 750));
        assert_eq!(within_reach(place(2000, 1300, 3200, 2000), &two), place(1360, 700, 2560, 1400));
        assert_eq!(within_reach(place(100, -900, 1300, -200), &two), place(100, 0, 1300, 700));
        // Larger than what is left.
        assert_eq!(within_reach(place(3000, 0, 6800, 2100), &two), place(0, 0, 2560, 1400));
        assert_eq!(within_reach(place(1, 2, 300, 400), &[]), place(1, 2, 300, 400));
    }

    #[test]
    fn next_window() {
        let screen = |left, top, right, bottom, dpi| Screen { handle: 0, left, top, right, bottom, dpi };
        let place = |left, top, right, bottom| Placement { left, top, right, bottom, maximized: false };
        let main = screen(0, 0, 2560, 1400, 96);
        let two = [main, screen(-1920, 0, 0, 1040, 96)];
        let window = place(100, 100, 1300, 900);
        let other = next_to(window, &two, 0);
        assert_eq!(other, place(-1820, 100, -620, 900));
        assert_eq!(next_to(other, &two, 1), window);
        // Larger than the other screen, and at its edge.
        assert_eq!(next_to(place(500, 300, 2560, 1400), &two, 0), place(-1920, 0, 0, 1040));
        // Another scale keeps the size that is seen.
        let sharp = [main, screen(2560, 0, 6400, 2100, 192)];
        assert_eq!(next_to(window, &sharp, 0), place(2760, 200, 5160, 1800));
        // One screen only.
        assert_eq!(next_to(window, &[main], 0), place(132, 132, 1332, 932));
        assert_eq!(next_to(place(1360, 600, 2560, 1400), &[main], 0), place(0, 0, 1200, 800));
    }

    #[test]
    fn title_bar_parts() {
        let tabs = Rect::from_min_max(pos2(47.0, 9.0), pos2(300.0, 46.0));
        let buttons = Rect::from_min_max(pos2(868.0, 0.0), pos2(1000.0, 46.0));
        let maximize = Rect::from_min_max(pos2(912.0, 0.0), pos2(956.0, 46.0));
        let bar = TitleBar::new(46.0, &[tabs, buttons], maximize, 1.5);
        let at = |x: f32, y: f32| bar.part_at(POINT { x: (x * 1.5) as i32, y: (y * 1.5) as i32 });
        assert_eq!(at(100.0, 20.0), HTCLIENT);
        assert_eq!(at(100.0, 4.0), HTCAPTION);
        assert_eq!(at(600.0, 20.0), HTCAPTION);
        assert_eq!(at(890.0, 20.0), HTCLIENT);
        assert_eq!(at(930.0, 20.0), HTMAXBUTTON);
        assert_eq!(at(600.0, 60.0), HTCLIENT);
    }
}
