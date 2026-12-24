//! Dragging files with the mouse: inside this window, out of it, and into it.
//!
//! Windows does the dragging itself. While a drag is over the window, egui gets no
//! mouse events, so each frame notes which places take files, and the drop target
//! looks up the one below the mouse.

use std::cell::Cell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use eframe::egui::{Context, Id, Pos2, Rect, Response, Stroke, StrokeKind, Ui, pos2, vec2};
use windows::Win32::Foundation::{HWND, POINT, POINTL};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, IDataObject};
use windows::Win32::System::Ole::{
    DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE, IDropSource,
    IDropTarget, IDropTarget_Impl, RegisterDragDrop,
};
use windows::Win32::System::SystemServices::{MK_CONTROL, MK_RBUTTON, MK_SHIFT, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::{CLSID_DragDropHelper, IDropTargetHelper, SHDoDragDrop};
use windows::core::{Ref, implement};
use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetCursorPos, GetSystemMetrics, MSG, MsgWaitForMultipleObjects, PM_REMOVE,
    PeekMessageW, PostMessageW, PostQuitMessage, PostThreadMessageW, QS_ALLINPUT, SM_SWAPBUTTON,
    TranslateMessage, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONUP, WM_MOUSEMOVE, WM_QUIT,
};

use crate::clipboard::{self, Ole};
use crate::pages::Page;
use crate::sidebar::is_inside;
use crate::{theme, winfs};

/// Files that were let go over a folder of this window.
pub struct Dropped {
    pub files: Vec<PathBuf>,
    pub to: PathBuf,
    pub copy: bool,
    /// Dropped once the files are where they belong.
    pub done: Sender<()>,
}

/// Where the files go if the mouse button is let go now.
#[derive(Clone, PartialEq, Debug)]
pub struct Target {
    pub to: PathBuf,
    pub copy: bool,
    rect: Rect,
}

/// The files being dragged, prepared for quick questions.
#[derive(Default)]
struct Files {
    paths: Vec<PathBuf>,
    keys: Vec<String>,
    parents: HashSet<String>,
    volumes: HashSet<String>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Keys {
    ctrl: bool,
    shift: bool,
}

/// The drive, or for a network path the server and the share.
fn volume(path: &Path) -> String {
    let trail = winfs::trail(path);
    let root = if path.to_string_lossy().starts_with(r"\\") { trail.get(1) } else { trail.first() };
    root.or(trail.first()).map(|root| winfs::path_key(root)).unwrap_or_default()
}

impl Files {
    fn new(paths: Vec<PathBuf>) -> Self {
        let parent = |path: &PathBuf| winfs::parent(path).map(|p| winfs::path_key(&p)).unwrap_or_default();
        Self {
            keys: paths.iter().map(|p| winfs::path_key(p)).collect(),
            parents: paths.iter().map(parent).collect(),
            volumes: paths.iter().map(|p| volume(p)).collect(),
            paths,
        }
    }

    /// Whether to copy (`true`) or to move, by the rules of File Explorer.
    /// `None`: these files cannot go there.
    fn copy_to(&self, to: &Path, keys: Keys, allowed: DROPEFFECT) -> Option<bool> {
        let target = winfs::path_key(to);
        let into_itself = self.keys.iter().any(|key| is_inside(&target, key));
        let there_already = self.parents.iter().all(|dir| *dir == target);
        if self.paths.is_empty() || into_itself || there_already && !keys.ctrl {
            return None;
        }
        let same_volume = || self.volumes.iter().all(|v| *v == volume(to));
        let copy = keys.ctrl || !keys.shift && !same_volume();
        let (can_copy, can_move) = (allowed.contains(DROPEFFECT_COPY), allowed.contains(DROPEFFECT_MOVE));
        match (copy, can_copy, can_move) {
            (true, true, _) => Some(true),
            (false, _, true) => Some(false),
            // Another program may only offer the other one. Moving is never a
            // surprise: asked to copy, it stays with nothing.
            (false, true, false) if !keys.shift => Some(true),
            _ => None,
        }
    }
}

#[derive(Default)]
struct State {
    /// Places that take files, as drawn in the last frame. The last one is on top.
    zones: Vec<(Rect, PathBuf)>,
    /// While a question is open, nothing takes files.
    closed: bool,
    files: Files,
    /// Of the drag above the window, in points.
    pos: Option<Pos2>,
    target: Option<Target>,
    keys: Keys,
    /// Files that are dragged out of this window.
    own: Option<Vec<PathBuf>>,
    /// The tab below the mouse, and since when.
    held: Option<(u64, Instant)>,
}

impl State {
    fn aim(&mut self, pos: Pos2, keys: Keys, allowed: DROPEFFECT) {
        let zone = self.zones.iter().rev().find(|(rect, _)| rect.contains(pos));
        let same = |t: &Target| self.keys == keys && zone.is_some_and(|(rect, to)| *rect == t.rect && *to == t.to);
        if !self.target.as_ref().is_some_and(same) {
            self.target = zone.and_then(|(rect, to)| {
                let copy = self.files.copy_to(to, keys, allowed)?;
                Some(Target { to: to.clone(), copy, rect: *rect })
            });
        }
        (self.pos, self.keys) = (Some(pos), keys);
    }

    fn leave(&mut self) {
        (self.files, self.pos, self.target, self.held) = Default::default();
    }
}

type Shared = Arc<Mutex<State>>;

fn shared(ctx: &Context) -> Shared {
    ctx.data_mut(|d| d.get_temp_mut_or_default::<Shared>(Id::NULL).clone())
}

/// Forgets the places of the last frame. `open`: whether files can be dropped at all.
pub fn begin_frame(ctx: &Context, open: bool) {
    let shared = shared(ctx);
    let mut state = shared.lock().unwrap();
    state.zones.clear();
    state.closed = !open;
}

/// Lets files be dropped on this widget to go into the folder `to`.
pub fn zone(widget: &Response, to: &Path) {
    let rect = widget.interact_rect;
    if !rect.is_positive() || Page::of(to).is_some() || winfs::server_of(to).is_some() {
        return;
    }
    let shared = shared(&widget.ctx);
    let mut state = shared.lock().unwrap();
    if state.closed {
        return;
    }
    state.zones.push((rect, to.to_path_buf()));
    if state.target.as_ref().is_some_and(|t| t.rect == rect && t.to == to) {
        let painter = widget.ctx.layer_painter(widget.layer_id).with_clip_rect(rect);
        painter.rect_stroke(rect.shrink(1.0), 6.0, Stroke::new(2.0, theme::PURPLE), StrokeKind::Inside);
    }
}

pub fn target(ctx: &Context) -> Option<Target> {
    shared(ctx).lock().unwrap().target.clone()
}

/// Whether files are held over a tab for long enough to open it.
pub fn held_over(ctx: &Context, rect: Rect, tab: u64) -> bool {
    const LONG: Duration = Duration::from_millis(600);
    let shared = shared(ctx);
    let mut state = shared.lock().unwrap();
    let over = state.pos.is_some_and(|pos| rect.contains(pos));
    match state.held {
        Some((held, since)) if held == tab && over => {
            ctx.request_repaint_after(LONG.saturating_sub(since.elapsed()));
            since.elapsed() >= LONG
        }
        Some((held, _)) if held == tab => {
            state.held = None;
            false
        }
        _ if over => {
            state.held = Some((tab, Instant::now()));
            ctx.request_repaint_after(LONG);
            false
        }
        _ => false,
    }
}

/// Scrolls while files are held near the top or bottom edge of the view.
pub fn scroll_at_edges(ui: &Ui) {
    const EDGE: f32 = 40.0;
    let view = ui.clip_rect();
    let Some(pos) = shared(ui.ctx()).lock().unwrap().pos.filter(|pos| view.contains(*pos)) else { return };
    let up = (EDGE - (pos.y - view.top())).max(0.0);
    let down = (EDGE - (view.bottom() - pos.y)).max(0.0);
    if up + down > 0.0 {
        let speed = 25.0 * ui.input(|i| i.stable_dt.min(0.05));
        ui.scroll_with_delta(vec2(0.0, (up - down) * speed));
        ui.ctx().request_repaint();
    }
}

/// The thread that drags files out of this window, or 0.
static DRAGGING: AtomicU32 = AtomicU32::new(0);

/// Hands the mouse and the keyboard to a running drag. Called for each message of
/// the window; `true` if the window must not see it.
pub fn forward(message: u32, wparam: usize, lparam: isize) -> bool {
    let thread = DRAGGING.load(Ordering::Relaxed);
    if thread == 0 || !matches!(message, WM_MOUSEMOVE | WM_LBUTTONUP | WM_KEYDOWN | WM_KEYUP) {
        return false;
    }
    // SAFETY: plain values. A thread that is gone only makes it fail.
    unsafe { PostThreadMessageW(thread, message, wparam, lparam) != 0 }
}

/// Whether files of this window are being dragged already.
pub fn is_dragging(ctx: &Context) -> bool {
    shared(ctx).lock().unwrap().own.is_some()
}

#[cfg(test)]
pub fn end_for_test(ctx: &Context) {
    shared(ctx).lock().unwrap().own = None;
}

#[cfg(test)]
pub fn dragged_files(ctx: &Context) -> Option<Vec<PathBuf>> {
    shared(ctx).lock().unwrap().own.clone()
}

fn main_button_down() -> bool {
    // SAFETY: plain queries.
    unsafe {
        let button = if GetSystemMetrics(SM_SWAPBUTTON) != 0 { VK_RBUTTON } else { VK_LBUTTON };
        GetAsyncKeyState(button.into()) < 0
    }
}

/// Starts to drag these files, while the mouse button is down in the window.
/// Call it from the UI thread. `gone` is called when another program has moved
/// some of them away.
pub fn start(ctx: &Context, files: Vec<PathBuf>, window: isize, gone: impl Fn() + Send + 'static) {
    let shared = shared(ctx);
    shared.lock().unwrap().own = Some(files.clone());
    if window == 0 {
        return;
    }
    // SAFETY: plain query.
    let ui_thread = unsafe { GetCurrentThreadId() };
    std::thread::spawn(move || {
        let _ole = Ole::new();
        // Asks the disk about each file, which is why this has its own thread.
        let data = clipboard::files_object(&files);
        // The button may be up again after a slow answer. A drop that late would
        // land wherever the mouse is by now.
        if let Ok(data) = data
            && main_button_down()
        {
            run(&data, window, ui_thread);
        }
        shared.lock().unwrap().own = None;
        watch(&files, gone);
    });
}

/// The other program does not say when it is done, or whether it moves the files.
fn watch(files: &[PathBuf], gone: impl Fn()) {
    let missing = || files.iter().take(50).filter(|f| !winfs::long_path(f).exists()).count();
    let mut before = 0;
    for _ in 0..60 {
        std::thread::sleep(Duration::from_millis(400));
        let now = missing();
        if now != before {
            gone();
            before = now;
        }
        if now == files.len().min(50) {
            return;
        }
    }
}

fn run(data: &IDataObject, window: isize, ui_thread: u32) {
    let offered = DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK;
    // SAFETY: plain calls with live objects; the threads are separated again, and
    // the message at the end only has plain values.
    unsafe {
        let me = GetCurrentThreadId();
        // Shares the state of the keys and of the mouse with the window.
        AttachThreadInput(me, ui_thread, 1);
        DRAGGING.store(me, Ordering::Relaxed);
        // The result says whether to delete the originals. That is always up to
        // the one who moves them, so nothing can get lost here.
        let _ = SHDoDragDrop(Some(HWND(window as *mut _)), data, None::<&IDropSource>, offered);
        DRAGGING.store(0, Ordering::Relaxed);
        AttachThreadInput(me, ui_thread, 0);
        // The window has not seen that the button is up.
        let mut at = windows_sys::Win32::Foundation::POINT::default();
        GetCursorPos(&mut at);
        ScreenToClient(window as _, &mut at);
        let lparam = (at.y << 16 | at.x & 0xFFFF) as isize;
        PostMessageW(window as _, WM_LBUTTONUP, 0, lparam);
    }
}

#[implement(IDropTarget)]
struct DropTarget {
    window: HWND,
    ctx: Context,
    shared: Shared,
    /// Draws the picture of the files below the mouse.
    helper: Option<IDropTargetHelper>,
    /// Dragged with the right button, which asks what to do in other programs.
    right: Cell<bool>,
    send: Box<dyn Fn(Dropped)>,
}

impl DropTarget_Impl {
    /// What would happen at this point. Changes `effect` from what is offered to that.
    fn aim(&self, keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> POINT {
        let mut at = windows_sys::Win32::Foundation::POINT { x: pt.x, y: pt.y };
        // SAFETY: live window and value; `effect` comes from Windows for this call.
        let offered = unsafe {
            ScreenToClient(self.window.0, &mut at);
            *effect
        };
        let scale = self.ctx.pixels_per_point();
        let pos = pos2(at.x as f32 / scale, at.y as f32 / scale);
        let keys = Keys { ctrl: keys.contains(MK_CONTROL), shift: keys.contains(MK_SHIFT) };
        let mut state = self.shared.lock().unwrap();
        let before = (state.pos, state.target.clone());
        state.aim(pos, keys, if self.right.get() { DROPEFFECT_NONE } else { offered });
        let now = match &state.target {
            Some(target) if target.copy => DROPEFFECT_COPY,
            Some(_) => DROPEFFECT_MOVE,
            None => DROPEFFECT_NONE,
        };
        if before != (state.pos, state.target.clone()) {
            self.ctx.request_repaint();
        }
        // SAFETY: as above.
        unsafe { *effect = now };
        POINT { x: pt.x, y: pt.y }
    }
}

impl IDropTarget_Impl for DropTarget_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        keys: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let files = data.as_ref().map(clipboard::dropped_files).unwrap_or_default();
        self.right.set(keys.contains(MK_RBUTTON));
        self.shared.lock().unwrap().files = Files::new(files);
        let at = self.aim(keys, pt, effect);
        if let Some(helper) = &self.helper {
            // SAFETY: live objects; `effect` as in `aim`.
            let _ = unsafe { helper.DragEnter(self.window, data.as_ref(), &at, *effect) };
        }
        Ok(())
    }

    fn DragOver(&self, keys: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> windows::core::Result<()> {
        let at = self.aim(keys, pt, effect);
        if let Some(helper) = &self.helper {
            // SAFETY: as above.
            let _ = unsafe { helper.DragOver(&at, *effect) };
        }
        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        self.shared.lock().unwrap().leave();
        self.ctx.request_repaint();
        if let Some(helper) = &self.helper {
            // SAFETY: plain COM call on a live object.
            let _ = unsafe { helper.DragLeave() };
        }
        Ok(())
    }

    fn Drop(
        &self,
        data: Ref<IDataObject>,
        keys: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let at = self.aim(keys, pt, effect);
        if let Some(helper) = &self.helper {
            // SAFETY: as above.
            let _ = unsafe { helper.Drop(data.as_ref(), &at, *effect) };
        }
        let (target, own) = {
            let mut state = self.shared.lock().unwrap();
            let target = state.target.take();
            state.leave();
            (target, state.own.is_some())
        };
        self.ctx.request_repaint();
        // Some programs only create the files now.
        let files = data.as_ref().map(clipboard::dropped_files).unwrap_or_default();
        let Some(target) = target.filter(|_| !files.is_empty()) else { return Ok(()) };
        if !target.copy {
            // "Moved" would tell the other program to delete the originals, which
            // may not even be moved yet.
            // SAFETY: as above.
            unsafe { *effect = DROPEFFECT_NONE };
        }
        // Zip programs unpack to a temporary folder, and clean up when this returns.
        let temporary = winfs::path_key(&std::env::temp_dir());
        let wait = !own && files.iter().any(|f| is_inside(&winfs::path_key(f), &temporary));
        let (done, finished) = crossbeam_channel::bounded(0);
        (self.send)(Dropped { files, to: target.to, copy: target.copy, done });
        if wait {
            keep_drawing_until(|| finished.try_recv() == Err(crossbeam_channel::TryRecvError::Disconnected));
        }
        Ok(())
    }
}

/// Waits like a dialog does: the window goes on as usual.
fn keep_drawing_until(done: impl Fn() -> bool) {
    while !done() {
        // SAFETY: the usual message loop, with a live message.
        unsafe {
            MsgWaitForMultipleObjects(0, std::ptr::null(), 0, 30, QS_ALLINPUT);
            let mut message = MSG::default();
            while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                if message.message == WM_QUIT {
                    PostQuitMessage(message.wParam as i32);
                    return;
                }
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
}

/// Lets files be dropped on the window. Call it from the UI thread.
pub fn accept(window: isize, ctx: &Context, send: impl Fn(Dropped) + 'static) {
    // Stays for as long as the window does, which is as long as the thread.
    std::mem::forget(Ole::new());
    // SAFETY: plain COM calls on the thread of the window.
    unsafe {
        let target = DropTarget {
            window: HWND(window as *mut _),
            ctx: ctx.clone(),
            shared: shared(ctx),
            helper: CoCreateInstance(&CLSID_DragDropHelper, None, CLSCTX_ALL).ok(),
            right: Cell::new(false),
            send: Box::new(send),
        };
        let target: IDropTarget = target.into();
        let _ = RegisterDragDrop(HWND(window as *mut _), &target);
    }
}

/// What the drop target does, for the tests, which have no window.
#[cfg(test)]
pub fn pretend(ctx: &Context, files: &[PathBuf], pos: Pos2, ctrl: bool) -> Option<Target> {
    let shared = shared(ctx);
    let mut state = shared.lock().unwrap();
    state.files = Files::new(files.to_vec());
    state.target = None;
    state.aim(pos, Keys { ctrl, shift: false }, DROPEFFECT_COPY | DROPEFFECT_MOVE);
    state.target.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_or_move() {
        let files = |list: &[&str]| Files::new(list.iter().map(PathBuf::from).collect());
        let both = DROPEFFECT_COPY | DROPEFFECT_MOVE;
        let none = Keys::default();
        let (ctrl, shift) = (Keys { ctrl: true, shift: false }, Keys { ctrl: false, shift: true });
        let on_c = files(&[r"C:\a\one.txt", r"C:\a\two"]);
        let to = |files: &Files, dir: &str, keys, allowed| files.copy_to(Path::new(dir), keys, allowed);
        assert_eq!(to(&on_c, r"C:\b", none, both), Some(false));
        assert_eq!(to(&on_c, r"D:\b", none, both), Some(true));
        assert_eq!(to(&on_c, r"C:\b", ctrl, both), Some(true));
        assert_eq!(to(&on_c, r"D:\b", shift, both), Some(false));
        // Not into itself, and nothing to do where the files are already.
        assert_eq!(to(&on_c, r"c:\A\TWO", none, both), None);
        assert_eq!(to(&on_c, r"C:\a\two\deeper", ctrl, both), None);
        assert_eq!(to(&on_c, r"C:\a\two and more", none, both), Some(false));
        assert_eq!(to(&on_c, r"C:\a", none, both), None);
        assert_eq!(to(&on_c, r"C:\a", ctrl, both), Some(true));
        // Only what the other program offers.
        assert_eq!(to(&on_c, r"C:\b", none, DROPEFFECT_COPY), Some(true));
        assert_eq!(to(&on_c, r"C:\b", shift, DROPEFFECT_COPY), None);
        assert_eq!(to(&on_c, r"C:\b", ctrl, DROPEFFECT_MOVE), None);
        assert_eq!(to(&on_c, r"C:\b", none, DROPEFFECT_NONE), None);
        assert_eq!(to(&files(&[]), r"C:\b", none, both), None);
        // Each share of a server is a drive of its own.
        let on_nas = files(&[r"\\nas\films\a.mkv"]);
        assert_eq!(to(&on_nas, r"\\NAS\films\old", none, both), Some(false));
        assert_eq!(to(&on_nas, r"\\nas\music", none, both), Some(true));
        assert_eq!(to(&files(&[r"C:\one"]), "C:\\", none, both), None);
    }
}
