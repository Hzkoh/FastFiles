//! Window messages that have to be handled before egui sees them.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::DataExchange::AddClipboardFormatListener;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VK_CONTROL, VK_DELETE, VK_INSERT, VK_MENU, VK_SHIFT, VK_V,
};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{WM_CLIPBOARDUPDATE, WM_KEYDOWN};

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
        SetWindowSubclass(window as HWND, Some(procedure), 1, 0);
        AddClipboardFormatListener(window as HWND);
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
    let send = |shortcut| {
        if let Some(handler) = HANDLER.get() {
            handler(shortcut);
        }
    };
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
