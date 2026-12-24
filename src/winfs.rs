//! Thin, read-only wrappers over the Win32 file APIs.
//!
//! Everything here may block (slow disks, dead network shares), so it must only
//! be called from background threads, except where a function says otherwise.

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_FILES, FILETIME, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, SYSTEMTIME,
};
use windows_sys::Win32::NetworkManagement::NetManagement::NetApiBufferFree;
use windows_sys::Win32::NetworkManagement::WNet::WNetGetConnectionW;
use windows_sys::Win32::Storage::FileSystem::{
    FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic, FindExSearchNameMatch,
    FindFirstFileExW, FindNextFileW, GetDiskFreeSpaceExW, GetDriveTypeW, GetFileAttributesW, GetLogicalDrives, GetLongPathNameW,
    GetVolumeInformationW, INVALID_FILE_ATTRIBUTES, NetShareEnum, SHARE_INFO_1, WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

pub const ATTR_HIDDEN: u32 = 0x2;
pub const ATTR_DIRECTORY: u32 = 0x10;
/// Offline / recall-on-open / recall-on-data-access: reading the contents would
/// make OneDrive (or similar) download the file.
pub const ATTR_CLOUD_ONLY: u32 = 0x1000 | 0x4_0000 | 0x40_0000;

#[derive(Clone, Debug)]
pub struct RawEntry {
    pub name: String,
    pub size: u64,
    /// Last write time as a FILETIME (100 ns ticks since 1601, UTC).
    pub modified: u64,
    pub attrs: u32,
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// Adds the `\\?\` prefix so paths longer than 260 characters work.
/// Expects an absolute path with backslashes.
pub fn long_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if text.starts_with(r"\\?\") || text.starts_with(r"\\.\") {
        path.to_path_buf()
    } else if let Some(share) = text.strip_prefix(r"\\") {
        PathBuf::from(format!(r"\\?\UNC\{share}"))
    } else {
        PathBuf::from(format!(r"\\?\{text}"))
    }
}

/// The full path of an existing file that is given with short names like
/// `FOLDER~1` or with the `\\?\` prefix. None if there is nothing to change.
pub fn full_name(path: &Path) -> Option<PathBuf> {
    let text = path.to_string_lossy();
    if !text.contains('~') && !text.starts_with(r"\\?\") {
        return None;
    }
    let wide = wide(&long_path(path));
    let mut buffer = vec![0u16; 32_768];
    // SAFETY: a zero-terminated string and a buffer of the given size.
    let length = unsafe { GetLongPathNameW(wide.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    let full = match buffer.get(..length) {
        Some(full) if length > 0 => String::from_utf16_lossy(full),
        _ => text.into_owned(),
    };
    let full = match full.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => full.strip_prefix(r"\\?\").unwrap_or(&full).to_owned(),
    };
    Some(full.into())
}

/// Turns typed text into an absolute path. Does not touch the disk.
pub fn parse_typed_path(text: &str) -> Option<PathBuf> {
    let text = expand_env(text.trim().trim_matches('"').trim());
    if crate::pages::Page::of(Path::new(&text)).is_some() {
        return Some(text.into());
    }
    if text.is_empty() {
        return None;
    }
    // "C:" alone means "current directory on C", which is never what is wanted.
    let text = if text.len() == 2 && text.ends_with(':') { text + "\\" } else { text };
    let mut path = std::path::absolute(&text).ok()?.to_string_lossy().into_owned();
    if path.as_bytes().get(1) == Some(&b':') {
        path[..1].make_ascii_uppercase();
    }
    while path.len() > 3 && path.ends_with('\\') {
        path.pop();
    }
    Some(PathBuf::from(path))
}

fn expand_env(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        let after = &rest[start + 1..];
        match after.find('%').and_then(|end| Some((end, std::env::var(&after[..end]).ok()?))) {
            Some((end, value)) => {
                out.push_str(&rest[..start]);
                out.push_str(&value);
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[..=start]);
                rest = after;
            }
        }
    }
    out + rest
}

struct FindHandle(HANDLE);

impl Drop for FindHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from FindFirstFileExW and is closed only here.
        unsafe { FindClose(self.0) };
    }
}

/// Lists a folder. One call per file is avoided: sizes and dates come with the
/// directory listing itself, and `LARGE_FETCH` pulls them in big blocks.
///
/// `on_progress` is called now and then with everything found so far.
pub fn scan(
    path: &Path,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(&[RawEntry]),
) -> io::Result<Vec<RawEntry>> {
    if let Some(server) = server_of(path) {
        // Servers are not folders: list what they share. For WSL, asking the
        // server would start it, so its distros come from the registry.
        let names = if is_wsl(path) {
            crate::places::distros().into_iter().map(|p| p.label).collect()
        } else {
            shares(&server).map_err(|code| io::Error::from_raw_os_error(code as i32))?
        };
        let entry = |name| RawEntry { name, size: 0, modified: 0, attrs: ATTR_DIRECTORY };
        return Ok(names.into_iter().map(entry).collect());
    }
    let pattern = wide(&long_path(&path.join("*")));
    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: `pattern` is null terminated and `data` outlives the call.
    let handle = unsafe {
        FindFirstFileExW(
            pattern.as_ptr(),
            FindExInfoBasic,
            (&raw mut data).cast(),
            FindExSearchNameMatch,
            std::ptr::null(),
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        // SAFETY: plain thread-local read.
        let code = unsafe { GetLastError() };
        // An empty drive root has no "." entry, so "nothing found" is a valid answer.
        if code == ERROR_FILE_NOT_FOUND {
            return Ok(Vec::new());
        }
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    let handle = FindHandle(handle);

    let mut out = Vec::new();
    loop {
        let len = data.cFileName.iter().position(|&c| c == 0).unwrap_or(data.cFileName.len());
        let name = &data.cFileName[..len];
        const DOT: u16 = b'.' as u16;
        if name != [DOT] && name != [DOT, DOT] {
            out.push(RawEntry {
                name: String::from_utf16_lossy(name),
                size: u64::from(data.nFileSizeHigh) << 32 | u64::from(data.nFileSizeLow),
                modified: u64::from(data.ftLastWriteTime.dwHighDateTime) << 32
                    | u64::from(data.ftLastWriteTime.dwLowDateTime),
                attrs: data.dwFileAttributes,
            });
            if out.len() % 256 == 0 {
                if cancel.load(Ordering::Relaxed) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                on_progress(&out);
            }
        }
        // SAFETY: valid handle and buffer.
        if unsafe { FindNextFileW(handle.0, &mut data) } == 0 {
            // SAFETY: plain thread-local read.
            let code = unsafe { GetLastError() };
            if code == ERROR_NO_MORE_FILES {
                return Ok(out);
            }
            return Err(io::Error::from_raw_os_error(code as i32));
        }
    }
}

/// "2026-12-24 14:37" in local time. Fast and non-blocking; safe on the UI thread.
pub fn format_time(filetime: u64) -> String {
    if filetime == 0 {
        return String::new();
    }
    let ft = FILETIME { dwLowDateTime: filetime as u32, dwHighDateTime: (filetime >> 32) as u32 };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    // SAFETY: all pointers are to live stack values; null means the current time zone.
    let ok = unsafe {
        FileTimeToSystemTime(&ft, &mut utc) != 0
            && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) != 0
    };
    if !ok {
        return String::new();
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute
    )
}

/// Year and month in local time.
pub fn month_of(filetime: u64) -> (u16, u16) {
    let ft = FILETIME { dwLowDateTime: filetime as u32, dwHighDateTime: (filetime >> 32) as u32 };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    // SAFETY: valid pointers to values that outlive the calls.
    let ok = unsafe {
        FileTimeToSystemTime(&ft, &mut utc) != 0
            && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) != 0
    };
    if ok && filetime != 0 { (local.wYear, local.wMonth) } else { (0, 0) }
}

pub fn month_title((year, month): (u16, u16)) -> String {
    const MONTHS: [&str; 12] = [
        "January", "February", "March", "April", "May", "June", "July", "August", "September", "October",
        "November", "December",
    ];
    match MONTHS.get((month as usize).wrapping_sub(1)) {
        Some(name) => format!("{name} {year}"),
        None => "No date".into(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DriveKind {
    Local,
    Removable,
    Optical,
    Network,
}

pub fn drive_kind(letter: char) -> DriveKind {
    let root = wide(Path::new(&format!("{letter}:\\")));
    // SAFETY: `root` is a valid null-terminated string.
    match unsafe { GetDriveTypeW(root.as_ptr()) } {
        2 => DriveKind::Removable,
        4 => DriveKind::Network,
        5 => DriveKind::Optical,
        _ => DriveKind::Local,
    }
}

/// Drive letters in use, and what they stand for. Does not touch the drives.
pub fn drive_letters() -> Vec<(char, DriveKind)> {
    // SAFETY: no parameters.
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|bit| mask & (1 << bit) != 0)
        .map(|bit| (b'A' + bit) as char)
        .map(|letter| (letter, drive_kind(letter)))
        .collect()
}

/// The volume label, or the Windows error code.
pub fn volume_label(letter: char) -> Result<String, u32> {
    let root = wide(Path::new(&format!("{letter}:\\")));
    let mut label = [0u16; 261];
    let none = std::ptr::null_mut::<u32>;
    // SAFETY: null-terminated root, buffer length passed, other outputs optional.
    unsafe {
        let (buffer, len) = (label.as_mut_ptr(), label.len() as u32);
        if GetVolumeInformationW(root.as_ptr(), buffer, len, none(), none(), none(), std::ptr::null_mut(), 0) == 0
        {
            return Err(GetLastError());
        }
    }
    let len = label.iter().position(|&c| c == 0).unwrap_or(0);
    Ok(String::from_utf16_lossy(&label[..len]))
}

/// Free and total bytes of a drive or share.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Space {
    pub free: u64,
    pub total: u64,
}

impl Space {
    pub fn used_share(self) -> f32 {
        1.0 - (self.free as f64 / self.total.max(1) as f64) as f32
    }

    /// Less than 10% free.
    pub fn is_low(self) -> bool {
        self.free < self.total / 10
    }

    pub fn text(self) -> String {
        format!("{} free of {}", three_digits(self.free), three_digits(self.total))
    }
}

/// "56.9 GB", "930 GB", "1.81 TB": three digits, cut off like in File Explorer.
fn three_digits(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = "bytes";
    for next in ["KB", "MB", "GB", "TB", "PB"] {
        if value < 1000.0 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    let digits = if unit == "bytes" || value >= 100.0 {
        0
    } else if value >= 10.0 {
        1
    } else {
        2
    };
    let step = 10f64.powi(digits);
    format!("{:.*} {unit}", digits as usize, (value * step).floor() / step)
}

pub fn space(path: &Path) -> Option<Space> {
    let mut name = path.as_os_str().to_owned();
    if !path.to_string_lossy().ends_with('\\') {
        // Required for network shares.
        name.push("\\");
    }
    let name = wide(Path::new(&name));
    let (mut free, mut total) = (0, 0);
    // SAFETY: null-terminated string and live outputs; the last one is optional.
    let ok = unsafe {
        GetDiskFreeSpaceExW(name.as_ptr(), &mut free, &mut total, std::ptr::null_mut()) != 0
    };
    (ok && total > 0).then_some(Space { free, total })
}

/// Whether a drive is connected by USB. Needs no special rights.
pub fn is_usb(letter: char) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BusTypeUsb, CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery, STORAGE_DEVICE_DESCRIPTOR,
        STORAGE_PROPERTY_QUERY, StorageDeviceProperty,
    };
    let name = wide(Path::new(&format!(r"\\.\{letter}:")));
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceProperty,
        QueryType: PropertyStandardQuery,
        ..Default::default()
    };
    let mut found = STORAGE_DEVICE_DESCRIPTOR::default();
    let mut read = 0;
    let null = std::ptr::null_mut();
    // SAFETY: no access rights are requested, buffers match the sizes passed,
    // and the handle is closed.
    unsafe {
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
        let drive = CreateFileW(name.as_ptr(), 0, share, std::ptr::null(), OPEN_EXISTING, 0, null);
        if drive == INVALID_HANDLE_VALUE {
            return false;
        }
        let ok = DeviceIoControl(
            drive,
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const query).cast(),
            size_of_val(&query) as u32,
            (&raw mut found).cast(),
            size_of_val(&found) as u32,
            &mut read,
            std::ptr::null_mut(),
        );
        CloseHandle(drive);
        ok != 0 && found.BusType == BusTypeUsb
    }
}

/// Errors that a user name and password can solve.
pub fn needs_login(code: u32) -> bool {
    matches!(code, 86 | 1244 | 1312 | 1326 | 1327 | 1331 | 1907)
}

/// `\\nas\media` for anything inside it: logins are per share, not per folder.
fn share_root(path: &Path) -> Option<String> {
    let text = path.to_string_lossy();
    let mut parts = text.strip_prefix(r"\\")?.split('\\').filter(|p| !p.is_empty());
    let server = parts.next()?;
    // Every server has this one, for listing the others.
    Some(format!(r"\\{server}\{}", parts.next().unwrap_or("IPC$")))
}

/// Connects to a share through the normal Windows login window, which belongs
/// to `window`. The password stays between the user and Windows.
/// Waits for the user, so never call it on the UI thread.
pub fn sign_in(window: isize, path: &Path) -> Result<(), u32> {
    use windows_sys::Win32::NetworkManagement::WNet::{
        CONNECT_INTERACTIVE, CONNECT_PROMPT, NETRESOURCEW, RESOURCETYPE_ANY, WNetAddConnection3W,
    };
    // A mapped drive logs in to the share behind it.
    let text = path.to_string_lossy();
    let letter = text.chars().next().filter(|_| text.as_bytes().get(1) == Some(&b':'));
    let mapped = letter.and_then(mapped_share).map(PathBuf::from);
    let share = share_root(mapped.as_deref().unwrap_or(path)).ok_or(67u32)?;
    let mut share = wide(Path::new(&share));
    let resource = NETRESOURCEW {
        dwType: RESOURCETYPE_ANY,
        lpRemoteName: share.as_mut_ptr(),
        ..Default::default()
    };
    // SAFETY: the name outlives the call. No user name or password is passed.
    let code = unsafe {
        let flags = CONNECT_INTERACTIVE | CONNECT_PROMPT;
        WNetAddConnection3W(window as _, &resource, std::ptr::null(), std::ptr::null(), flags)
    };
    if code == 0 { Ok(()) } else { Err(code) }
}

/// A web address that is safe to hand to the browser. Devices choose this text
/// themselves, so anything other than a plain web page is refused.
pub fn web_address(text: &str) -> Option<String> {
    let (scheme, rest) = text.split_once("://")?;
    let web = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
    let plain = text.chars().all(|c| c.is_ascii_graphic() && !matches!(c, '"' | '<' | '>' | '\\'));
    (web && plain && rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '['))
        .then(|| text.to_owned())
}

/// The share behind a mapped drive, such as `\\nas\media`.
pub fn mapped_share(letter: char) -> Option<String> {
    let drive = wide(Path::new(&format!("{letter}:")));
    let mut share = [0u16; 1024];
    let mut len = share.len() as u32;
    // SAFETY: null-terminated name, buffer with its length.
    let code = unsafe { WNetGetConnectionW(drive.as_ptr(), share.as_mut_ptr(), &mut len) };
    // 1201: the drive is remembered but not connected right now.
    (code == 0 || code == 1201).then(|| {
        let len = share.iter().position(|&c| c == 0).unwrap_or(0);
        String::from_utf16_lossy(&share[..len])
    })
}

/// Errors that mean the other side does not answer, rather than "no such folder".
pub fn is_offline_error(code: u32) -> bool {
    matches!(
        code,
        51 | 52 | 53 | 54 | 55 | 59 | 64 | 67 | 71 | 121 | 1167 | 1201 | 1203 | 1222 | 1225 | 1231 | 1232 | 1236 | 1256
    )
}

/// Whether a folder or server can be reached. "Access denied" counts as reached.
pub fn answers(path: &Path) -> bool {
    if let Some(server) = server_of(path) {
        return !matches!(shares(&server), Err(code) if is_offline_error(code));
    }
    let name = wide(&long_path(path));
    // SAFETY: null-terminated string.
    unsafe {
        GetFileAttributesW(name.as_ptr()) != INVALID_FILE_ATTRIBUTES
            || !is_offline_error(GetLastError())
    }
}

/// Follows links. A server counts as a folder too.
pub fn is_folder(path: &Path) -> bool {
    server_of(path).is_some() || std::fs::metadata(long_path(path)).is_ok_and(|m| m.is_dir())
}

/// `nas` for exactly `\\nas`, and nothing for shares below it.
pub fn server_of(path: &Path) -> Option<String> {
    let text = path.to_string_lossy();
    let server = text.strip_prefix(r"\\")?.trim_end_matches('\\');
    let plain = !server.is_empty() && !server.contains('\\') && !matches!(server, "?" | ".");
    plain.then(|| server.to_owned())
}

/// Folders inside a WSL distro. Reading one starts WSL.
pub fn is_wsl(path: &Path) -> bool {
    let text = path.to_string_lossy().to_lowercase();
    let server = text.strip_prefix(r"\\").and_then(|t| t.split('\\').next());
    matches!(server, Some("wsl.localhost" | "wsl$"))
}

pub fn is_network(path: &Path) -> bool {
    path.to_string_lossy().starts_with(r"\\") && !is_wsl(path)
}

/// The disk shares of a server, without the hidden ones ending in `$`.
fn shares(server: &str) -> Result<Vec<String>, u32> {
    let name = wide(Path::new(&format!(r"\\{server}")));
    let mut out = Vec::new();
    let mut resume = 0u32;
    loop {
        let mut buffer: *mut u8 = std::ptr::null_mut();
        let (mut read, mut total) = (0u32, 0u32);
        // SAFETY: on success the buffer holds `read` SHARE_INFO_1 records, whose
        // strings live inside the buffer. It is freed after they are copied.
        unsafe {
            let code = NetShareEnum(
                name.as_ptr(), 1, &mut buffer, u32::MAX, &mut read, &mut total, &mut resume,
            );
            if (code == 0 || code == ERROR_MORE_DATA) && !buffer.is_null() {
                let records = std::slice::from_raw_parts(buffer.cast::<SHARE_INFO_1>(), read as usize);
                for share in records {
                    // The low bits are the type; 0 is a disk. The top bit marks special shares.
                    if share.shi1_type == 0 {
                        let len = (0..).take_while(|&i| *share.shi1_netname.add(i) != 0).count();
                        let text = std::slice::from_raw_parts(share.shi1_netname, len);
                        let text = String::from_utf16_lossy(text);
                        if !text.ends_with('$') {
                            out.push(text);
                        }
                    }
                }
            }
            NetApiBufferFree(buffer.cast());
            match code {
                0 => return Ok(out),
                ERROR_MORE_DATA => {}
                _ => return Err(code),
            }
        }
    }
}

/// Whether a folder only points to another one, which could lead in circles.
/// Folders of OneDrive have the same mark, but are no links.
pub fn is_link(path: &Path, attrs: u32) -> bool {
    const REPARSE: u32 = 0x400;
    attrs & REPARSE != 0 && std::fs::symlink_metadata(long_path(path)).map_or(true, |m| m.is_symlink())
}

/// The folder above, which for `\\nas\media` is the server `\\nas`.
pub fn parent(path: &Path) -> Option<PathBuf> {
    let text = path.to_string_lossy();
    let text = text.trim_end_matches('\\');
    let (above, _) = text.rsplit_once('\\')?;
    match above.strip_prefix(r"\\") {
        Some(_) => Some(above.into()),
        // `\\nas` itself: what is left is a lone backslash.
        None if above.is_empty() || above == "\\" => None,
        None if above.ends_with(':') => Some(format!("{above}\\").into()),
        None => Some(above.into()),
    }
}

/// The path and everything above it, from the outside in.
pub fn trail(path: &Path) -> Vec<PathBuf> {
    let mut trail: Vec<_> =
        std::iter::successors(Some(path.to_path_buf()), |p| parent(p)).collect();
    trail.reverse();
    trail
}

/// Windows paths ignore case, so compare these instead.
pub fn path_key(path: &Path) -> String {
    let text = path.to_string_lossy().to_lowercase();
    let trimmed = text.trim_end_matches('\\');
    if trimmed.ends_with(':') { format!("{trimmed}\\") } else { trimmed.to_owned() }
}

/// Opens a file, or a `web_address`, in its default program.
pub fn open_file(path: &Path) -> Result<(), String> {
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let file = wide(path);
    // Programs start in the folder of their file. Web pages have none.
    let dir = path.is_absolute().then(|| wide(path.parent().unwrap_or(path)));
    // SAFETY: strings are null terminated and outlive the call; COM is balanced.
    let code = unsafe {
        let com = CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        );
        let code = ShellExecuteW(
            std::ptr::null_mut(),
            std::ptr::null(),
            file.as_ptr(),
            std::ptr::null(),
            dir.as_ref().map_or(std::ptr::null(), |dir| dir.as_ptr()),
            SW_SHOWNORMAL,
        ) as usize;
        if com >= 0 {
            CoUninitialize();
        }
        code
    };
    match code {
        33.. => Ok(()),
        31 => Err("No program is set to open this type of file".into()),
        _ => Err(format!("Windows could not open the file (code {code})")),
    }
}

/// Stops Windows from showing "insert a disk" dialogs for empty drives.
pub fn disable_error_dialogs() {
    use windows_sys::Win32::System::Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SetErrorMode};
    // SAFETY: only sets a process flag.
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS) };
}

/// Gives a window the icon that `build.rs` embedded in the exe, picking the
/// images drawn for the title bar and taskbar sizes. Call on the UI thread.
pub fn set_window_icon(hwnd: isize) {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        ICON_BIG, ICON_SMALL, IMAGE_ICON, LoadImageW, SM_CXICON, SM_CXSMICON, SendMessageW,
        WM_SETICON,
    };
    const ICON_ID: usize = 1;
    let hwnd = hwnd as *mut std::ffi::c_void;
    for (kind, metric) in [(ICON_BIG, SM_CXICON), (ICON_SMALL, SM_CXSMICON)] {
        // SAFETY: `hwnd` is our own live window. A small integer in place of the
        // name selects a resource by number. The icon lives as long as the window.
        unsafe {
            let size = GetSystemMetricsForDpi(metric, GetDpiForWindow(hwnd));
            let exe = GetModuleHandleW(std::ptr::null());
            let icon = LoadImageW(exe, ICON_ID as *const u16, IMAGE_ICON, size, size, 0);
            if !icon.is_null() {
                SendMessageW(hwnd, WM_SETICON, kind as usize, icon as isize);
            }
        }
    }
}

/// Lets the UI thread win when the CPU is busy decoding thumbnails.
pub fn lower_thread_priority() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    // SAFETY: acts on the current thread's pseudo handle.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
}

/// Current and peak working set of this process in bytes.
pub fn memory_usage() -> (usize, usize) {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut info = PROCESS_MEMORY_COUNTERS::default();
    let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: buffer and its size match.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut info, size) };
    (info.WorkingSetSize, info.PeakWorkingSetSize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_path_prefixes() {
        assert_eq!(long_path(Path::new(r"C:\a")), Path::new(r"\\?\C:\a"));
        assert_eq!(long_path(Path::new(r"\\srv\share\a")), Path::new(r"\\?\UNC\srv\share\a"));
        assert_eq!(long_path(Path::new(r"\\?\C:\a")), Path::new(r"\\?\C:\a"));
    }

    #[test]
    fn typed_paths() {
        assert_eq!(parse_typed_path("c:"), Some(PathBuf::from("C:\\")));
        assert_eq!(parse_typed_path(r#" "c:/Users/" "#), Some(PathBuf::from(r"C:\Users")));
        assert_eq!(parse_typed_path("  "), None);
        assert_eq!(parse_typed_path(r"C:\100% done"), Some(PathBuf::from(r"C:\100% done")));
        let root = std::env::var("SystemRoot").unwrap().to_lowercase();
        let parsed = parse_typed_path("%SystemRoot%").unwrap();
        assert_eq!(parsed.to_string_lossy().to_lowercase(), root);
    }

    #[test]
    fn parents_and_servers() {
        let up = |p: &str| parent(Path::new(p)).map(|p| p.to_string_lossy().into_owned());
        assert_eq!(up(r"C:\a\b").as_deref(), Some(r"C:\a"));
        assert_eq!(up(r"C:\a").as_deref(), Some("C:\\"));
        assert_eq!(up("C:\\"), None);
        assert_eq!(up(r"\\nas\media\x").as_deref(), Some(r"\\nas\media"));
        assert_eq!(up(r"\\nas\media").as_deref(), Some(r"\\nas"));
        assert_eq!(up(r"\\nas"), None);
        assert_eq!(server_of(Path::new(r"\\nas")).as_deref(), Some("nas"));
        assert_eq!(server_of(Path::new(r"\\nas\media")), None);
        assert_eq!(server_of(Path::new("C:\\")), None);
        assert_eq!(trail(Path::new(r"\\nas\media")).len(), 2);
        assert_eq!(parse_typed_path(r"\\nas").as_deref(), Some(Path::new(r"\\nas")));
        assert_eq!(path_key(Path::new(r"\\NAS\Media\")), r"\\nas\media");
        assert_eq!(path_key(Path::new("C:\\")), "c:\\");
    }

    #[test]
    fn space_like_in_explorer() {
        const GB: u64 = 1 << 30;
        assert_eq!(three_digits(56 * GB + GB * 98 / 100), "56.9 GB");
        assert_eq!(three_digits(930 * GB + GB / 2), "930 GB");
        assert_eq!(three_digits(1862 * GB), "1.81 TB");
        assert_eq!(three_digits(512), "512 bytes");
        let space = |free, total| Space { free: free * GB, total: total * GB };
        assert_eq!(space(500, 930).text(), "500 GB free of 930 GB");
        assert!(space(92, 930).is_low() && !space(93, 930).is_low());
        assert!((space(25, 100).used_share() - 0.75).abs() < 0.001);
    }

    #[test]
    fn logins_are_for_shares() {
        assert_eq!(share_root(Path::new(r"\\nas\media\a\b")).as_deref(), Some(r"\\nas\media"));
        assert_eq!(share_root(Path::new(r"\\nas")).as_deref(), Some(r"\\nas\IPC$"));
        assert_eq!(share_root(Path::new(r"C:\a")), None);
        assert!(needs_login(1326) && !needs_login(53));
    }

    #[test]
    fn only_plain_web_pages() {
        assert!(web_address("http://192.168.0.1/").is_some());
        assert!(web_address("HTTPS://[fe80::1]:5000/a?b=c").is_some());
        for bad in ["", "file://c/x.exe", "calc.exe", "http://", "http://a\" b", "http://a b", "javascript://x", r"http://a\b"] {
            assert_eq!(web_address(bad), None, "{bad}");
        }
    }

    #[test]
    fn wsl_is_not_the_network() {
        assert!(is_wsl(Path::new(r"\\wsl.localhost\Ubuntu\home")));
        assert!(is_wsl(Path::new(r"\\WSL$\Ubuntu")));
        assert!(!is_wsl(Path::new(r"\\nas\wsl$")));
        assert!(is_network(Path::new(r"\\nas\media")));
        assert!(!is_network(Path::new(r"C:\nas")));
    }

    #[test]
    fn missing_folder_is_an_error() {
        assert!(scan(Path::new(r"C:\no such folder 81723"), &AtomicBool::new(false), |_| ()).is_err());
    }
}
