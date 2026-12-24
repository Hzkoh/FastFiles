//! Tells the app when a drive is plugged in or removed.
//!
//! Windows announces this to top-level windows only, so a hidden one waits for
//! it on its own thread.

use std::cell::RefCell;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, KillTimer, MSG,
    RegisterClassW, SetTimer, WM_DEVICECHANGE, WM_TIMER, WNDCLASSW,
};
use windows_sys::w;

/// Wait for the burst of messages to end, then look again once Windows has
/// had time to read the new drive's name.
const DELAYS_MS: [u32; 2] = [300, 2000];

thread_local! {
    static ON_CHANGE: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
}

pub fn watch(on_change: impl Fn() + Send + 'static) {
    std::thread::spawn(move || {
        ON_CHANGE.set(Some(Box::new(on_change)));
        // SAFETY: standard window creation and message loop, all on this thread.
        unsafe {
            let name = w!("FastFilesDeviceWatcher");
            let instance = GetModuleHandleW(std::ptr::null());
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: name,
                ..Default::default()
            };
            RegisterClassW(&class);
            let none = std::ptr::null_mut;
            let window =
                CreateWindowExW(0, name, name, 0, 0, 0, 0, 0, none(), none(), instance, none());
            if window.is_null() {
                return;
            }
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, none(), 0, 0) > 0 {
                DispatchMessageW(&msg);
            }
        }
    });
}

unsafe extern "system" fn window_proc(window: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_DEVICECHANGE => {
            for (i, delay) in DELAYS_MS.into_iter().enumerate() {
                // SAFETY: our own window. Setting a timer again restarts it.
                unsafe { SetTimer(window, i + 1, delay, None) };
            }
            1
        }
        WM_TIMER => {
            // SAFETY: our own window and timer.
            unsafe { KillTimer(window, w) };
            ON_CHANGE.with_borrow(|on_change| {
                if let Some(on_change) = on_change {
                    on_change();
                }
            });
            0
        }
        // SAFETY: default handling with unchanged arguments.
        _ => unsafe { DefWindowProcW(window, msg, w, l) },
    }
}
