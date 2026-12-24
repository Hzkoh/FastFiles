//! Windows' own windows and menus for files. Each opens on a thread of its own,
//! so a slow shell extension never holds up FastFiles.

use std::cell::RefCell;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::ApplicationModel::DataTransfer::{DataRequestedEventArgs, DataTransferManager};
use windows::Foundation::TypedEventHandler;
use windows::Storage::{IStorageItem, StorageFile, StorageFolder};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Com::IDataObject;
use windows::Win32::UI::Shell::{
    BHID_DataObject, BHID_SFObject, BHID_SFUIObject, CMF_NORMAL, CMIC_MASK_PTINVOKE,
    CMINVOKECOMMANDINFOEX, DefSubclassProc, GCS_VERBW, IContextMenu, IContextMenu3,
    IDataTransferManagerInterop, IShellFolder, IShellItem, OAIF_ALLOW_REGISTRATION, OAIF_EXEC, OPENASINFO,
    RemoveWindowSubclass, SHCreateItemFromParsingName, SHMultiFileProperties, SHOP_FILEPATH,
    SHObjectProperties, SHOpenWithDialog, SetWindowSubclass,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, CreateWindowExW, DestroyMenu, DestroyWindow, DispatchMessageW, EnumThreadWindows,
    GetMenuItemCount, IsWindowVisible, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
    PeekMessageW, QS_ALLINPUT, SW_SHOWNORMAL, SetForegroundWindow, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenuEx, TranslateMessage, WINDOW_EX_STYLE, WM_DRAWITEM, WM_INITMENUPOPUP, WM_MEASUREITEM,
    WM_MENUCHAR, WS_POPUP,
};
use windows::core::{BOOL, HSTRING, Interface, PCSTR, PCWSTR, PSTR, w};

use crate::clipboard::{self, Ole};
use crate::winfs;

type Done = Result<(), String>;

fn message(error: windows::core::Error) -> String {
    error.message()
}

/// Some windows only live as long as the thread that opened them.
fn pump_while_open() {
    unsafe extern "system" fn find(window: HWND, found: LPARAM) -> BOOL {
        // SAFETY: `found` points to the bool below.
        unsafe {
            if IsWindowVisible(window).as_bool() {
                *(found.0 as *mut bool) = true;
                return false.into();
            }
        }
        true.into()
    }
    let start = Instant::now();
    loop {
        let mut open = false;
        // SAFETY: normal message loop of this thread.
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let thread = windows::Win32::System::Threading::GetCurrentThreadId();
            let _ = EnumThreadWindows(thread, Some(find), LPARAM(&raw mut open as isize));
            if !open && start.elapsed() > Duration::from_secs(3) {
                return;
            }
            MsgWaitForMultipleObjectsEx(None, 500, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        }
    }
}

/// The "How do you want to open this file?" window.
pub fn open_with(window: isize, file: &Path) -> Done {
    let _ole = Ole::new();
    let name = HSTRING::from(file);
    let info = OPENASINFO {
        pcszFile: PCWSTR(name.as_ptr()),
        pcszClass: PCWSTR::null(),
        oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_EXEC,
    };
    // SAFETY: `name` outlives the call.
    match unsafe { SHOpenWithDialog(Some(HWND(window as _)), &info) } {
        Ok(()) => {
            pump_while_open();
            Ok(())
        }
        // Closed without choosing.
        Err(e) if e.code().0 as u32 == 0x8007_04C7 => Ok(()),
        Err(e) => Err(message(e)),
    }
}

/// The Properties window for one or several files.
pub fn properties(files: &[PathBuf]) -> Done {
    let _ole = Ole::new();
    // SAFETY: the strings and objects outlive the calls.
    unsafe {
        if let [file] = files {
            SHObjectProperties(None, SHOP_FILEPATH, &HSTRING::from(file.as_path()), PCWSTR::null())
                .ok()
                .map_err(message)?;
        } else {
            let data: IDataObject =
                clipboard::shell_items(files)?.BindToHandler(None, &BHID_DataObject).map_err(message)?;
            SHMultiFileProperties(&data, 0).map_err(message)?;
        }
    }
    pump_while_open();
    Ok(())
}

/// Windows Terminal, or PowerShell where it is not installed.
pub fn terminal(dir: &Path) -> Done {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    const CREATE_NEW_CONSOLE: u32 = 0x10;
    // Terminal takes ";" for the start of its next command.
    let escaped = dir.to_string_lossy().replace(';', r"\;");
    if Command::new("wt.exe").args(["-d", &escaped]).spawn().is_ok() {
        return Ok(());
    }
    Command::new("powershell.exe")
        .args(["-NoLogo", "-NoExit"])
        .current_dir(dir)
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()
        .map(drop)
        .map_err(|e| e.to_string())
}

/// How far the Windows menu is.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// The menu is on screen.
    Loaded,
    /// The chosen command has been started. Its windows may stay open for long.
    Started,
}

/// What was chosen in the Windows menu.
pub enum Chosen {
    Nothing,
    Command,
    /// Has to happen in our own list.
    Rename,
}

thread_local! {
    /// The open menu, which draws some of its entries itself.
    static MENU: RefCell<Option<IContextMenu3>> = const { RefCell::new(None) };
}

unsafe extern "system" fn menu_messages(
    window: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if matches!(msg, WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR) {
        let menu = MENU.with(|m| m.borrow().clone());
        let mut result = LRESULT(0);
        // SAFETY: forwards the message to the menu it belongs to.
        if let Some(menu) = menu
            && unsafe { menu.HandleMenuMsg2(msg, wparam, lparam, Some(&mut result)) }.is_ok()
        {
            return result;
        }
    }
    // SAFETY: passes the message on unchanged.
    unsafe { DefSubclassProc(window, msg, wparam, lparam) }
}

/// The classic right-click menu of Windows with everything that programs have
/// added to it. Loading it can take seconds. Without files it is that of `dir`.
pub fn windows_menu(files: &[PathBuf], dir: &Path, at: (i32, i32), tell: &dyn Fn(Progress)) -> Result<Chosen, String> {
    let _ole = Ole::new();
    // SAFETY: COM objects and windows are created, used and destroyed on this thread.
    unsafe {
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0), w!("STATIC"), w!("FastFiles menu"), WS_POPUP, at.0, at.1, 0, 0, None, None, None, None,
        )
        .map_err(message)?;
        let result = show_menu(window, files, dir, at, tell);
        MENU.with(|m| m.replace(None));
        if matches!(result, Ok(Chosen::Command)) {
            tell(Progress::Started);
            pump_while_open();
        }
        let _ = DestroyWindow(window);
        result
    }
}

unsafe fn show_menu(
    window: HWND,
    files: &[PathBuf],
    dir: &Path,
    at: (i32, i32),
    tell: &dyn Fn(Progress),
) -> Result<Chosen, String> {
    const FIRST: u32 = 1;
    /// `lpVerbW` counts as well.
    const CMIC_MASK_UNICODE: u32 = 0x4000;
    // SAFETY: see `windows_menu`.
    unsafe {
        let menu: IContextMenu = if files.is_empty() {
            let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(dir), None).map_err(message)?;
            let folder: IShellFolder = item.BindToHandler(None, &BHID_SFObject).map_err(message)?;
            folder.CreateViewObject(window).map_err(message)?
        } else {
            clipboard::shell_items(files)?.BindToHandler(None, &BHID_SFUIObject).map_err(message)?
        };
        MENU.with(|m| m.replace(menu.cast().ok()));
        let popup = CreatePopupMenu().map_err(message)?;
        menu.QueryContextMenu(popup, 0, FIRST, 0x7FFF, CMF_NORMAL).ok().map_err(message)?;
        tell(Progress::Loaded);
        if GetMenuItemCount(Some(popup)) <= 0 {
            let _ = DestroyMenu(popup);
            return Err("Windows has no menu for this".into());
        }
        let _ = SetWindowSubclass(window, Some(menu_messages), 1, 0);
        // Without this the menu would not close on a click elsewhere.
        let _ = SetForegroundWindow(window);
        let flags = (TPM_RETURNCMD | TPM_RIGHTBUTTON).0;
        let picked = TrackPopupMenuEx(popup, flags, at.0, at.1, window, None).0 as u32;
        let _ = RemoveWindowSubclass(window, Some(menu_messages), 1);
        let result = if picked < FIRST {
            Ok(Chosen::Nothing)
        } else {
            let id = (picked - FIRST) as usize;
            let mut verb = [0u16; 128];
            let _ = menu.GetCommandString(id, GCS_VERBW, None, PSTR(verb.as_mut_ptr().cast()), verb.len() as u32);
            let end = verb.iter().position(|&c| c == 0).unwrap_or(0);
            if String::from_utf16_lossy(&verb[..end]).eq_ignore_ascii_case("rename") {
                Ok(Chosen::Rename)
            } else {
                let info = CMINVOKECOMMANDINFOEX {
                    cbSize: size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                    fMask: CMIC_MASK_UNICODE | CMIC_MASK_PTINVOKE,
                    hwnd: window,
                    // Command numbers travel in the place of a string pointer.
                    lpVerb: PCSTR(id as *const u8),
                    lpVerbW: PCWSTR(id as *const u16),
                    nShow: SW_SHOWNORMAL.0,
                    ptInvoke: POINT { x: at.0, y: at.1 },
                    ..Default::default()
                };
                match menu.InvokeCommand((&raw const info).cast()) {
                    Ok(()) => Ok(Chosen::Command),
                    Err(e) if e.code().0 as u32 == 0x8007_04C7 => Ok(Chosen::Nothing),
                    Err(e) => Err(message(e)),
                }
            }
        };
        let _ = DestroyMenu(popup);
        result
    }
}

/// Files that are ready to be shared.
pub struct Shared(Vec<IStorageItem>);

// SAFETY: storage items are agile WinRT objects, usable from every thread.
unsafe impl Send for Shared {}

/// Looks the files up for the share window. Slow, so not on the UI thread.
pub fn prepare_share(files: &[PathBuf]) -> Result<Shared, String> {
    let _ole = Ole::new();
    let find = |path: &PathBuf| -> windows::core::Result<IStorageItem> {
        let name = HSTRING::from(path.as_path());
        if winfs::is_folder(path) {
            StorageFolder::GetFolderFromPathAsync(&name)?.join()?.cast()
        } else {
            StorageFile::GetFileFromPathAsync(&name)?.join()?.cast()
        }
    };
    files.iter().map(find).collect::<windows::core::Result<_>>().map(Shared).map_err(message)
}

/// Opens the share window of Windows. Call from the thread that owns `window`.
pub struct Sharing {
    window: HWND,
    interop: IDataTransferManagerInterop,
    items: Arc<Mutex<Shared>>,
}

impl Sharing {
    pub fn new(window: isize) -> Result<Self, String> {
        let make = || -> windows::core::Result<Self> {
            let window = HWND(window as *mut c_void);
            let interop = windows::core::factory::<DataTransferManager, IDataTransferManagerInterop>()?;
            // SAFETY: the window belongs to this thread.
            let manager: DataTransferManager = unsafe { interop.GetForWindow(window)? };
            let items = Arc::new(Mutex::new(Shared(Vec::new())));
            let shared = items.clone();
            manager.DataRequested(&TypedEventHandler::new(
                move |_, args: windows::core::Ref<DataRequestedEventArgs>| {
                    let data = args.ok()?.Request()?.Data()?;
                    let items: Vec<Option<IStorageItem>> = shared.lock().unwrap().0.iter().cloned().map(Some).collect();
                    let title = match &items[..] {
                        [Some(item)] => item.Name()?,
                        items => HSTRING::from(format!("{} files", items.len())),
                    };
                    data.Properties()?.SetTitle(&title)?;
                    let list: windows_collections::IIterable<IStorageItem> = items.into();
                    data.SetStorageItemsReadOnly(&list)
                },
            ))?;
            Ok(Self { window, interop, items })
        };
        make().map_err(message)
    }

    pub fn show(&self, files: Shared) -> Done {
        *self.items.lock().unwrap() = files;
        // SAFETY: the window belongs to this thread.
        unsafe { self.interop.ShowShareUIForWindow(self.window) }.map_err(message)
    }
}
