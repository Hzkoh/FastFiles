//! Finds the places shown in the sidebar: cloud folders, Quick access pins,
//! drives, network locations, computers and WSL distros.
//!
//! Everything is read from Windows. All functions may block for a long time
//! (a sleeping NAS, for example), so call them from their own threads.

use std::collections::HashMap;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::PSGetPropertyKeyFromName;
use windows::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_CameraRoll, FOLDERID_PicturesLibrary, FOLDERID_Screenshots, FOLDERID_VideosLibrary, IShellItemArray, IShellLibrary, LFF_FORCEFILESYSTEM, ShellLibrary, FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music,
    FOLDERID_NetHood, FOLDERID_Pictures, FOLDERID_SavedGames, FOLDERID_Videos,
    IEnumShellItems, IShellItem, IShellItem2, IShellLinkW, KF_FLAG_DEFAULT, KF_FLAG_DONT_VERIFY, SHCreateItemFromParsingName,
    SHGetKnownFolderPath, SHGetNameFromIDList, SIGDN, SIGDN_DESKTOPABSOLUTEPARSING,
    SIGDN_FILESYSPATH, SIGDN_NORMALDISPLAY, SLGP_RAWPATH, ShellLink,
};
use windows::Win32::System::SystemServices::{SFGAO_FOLDER, SFGAO_STREAM};
use windows::core::{GUID, HSTRING, Interface, PCWSTR, PWSTR, w};
use windows_registry::{CURRENT_USER, Key};

use crate::home::Recent;
use crate::icons::Icon;
use crate::pages::Page;
use crate::winfs::{self, DriveKind, Space};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Home,
    Gallery,
    Cloud,
    Folder,
    Drive,
    /// A share on another computer, with or without a drive letter.
    Network,
    Computer,
    Linux,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Place {
    pub label: String,
    pub path: PathBuf,
    pub kind: Kind,
    pub icon: Icon,
}

impl Place {
    pub fn new(label: impl Into<String>, path: impl Into<PathBuf>, kind: Kind) -> Self {
        let icon = match kind {
            Kind::Home => Icon::Home,
            Kind::Gallery => Icon::Gallery,
            Kind::Cloud => Icon::Cloud,
            Kind::Folder => Icon::Folder,
            Kind::Drive => Icon::Drive,
            Kind::Network => Icon::NasServer,
            Kind::Computer => Icon::Computer,
            Kind::Linux => Icon::Linux,
        };
        Self { label: label.into(), path: path.into(), kind, icon }
    }
}

/// Whether a drive or share answers.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Status {
    /// With its real name, such as the volume label, when it has one.
    Online(Option<String>),
    Offline,
    /// A card reader or optical drive with nothing in it.
    NoMedia,
}

/// What a check found out about a drive or share.
#[derive(Clone, PartialEq, Debug)]
pub struct Probe {
    pub status: Status,
    pub space: Option<Space>,
    /// USB disks often call themselves fixed, so this is asked separately.
    pub usb: bool,
}

impl From<Status> for Probe {
    fn from(status: Status) -> Self {
        Self { status, space: None, usb: false }
    }
}

/// COM for the current thread, for as long as this value lives.
pub(crate) struct Com(bool);

impl Com {
    pub(crate) fn new() -> Self {
        // SAFETY: balanced by CoUninitialize in Drop, on the same thread.
        Self(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: matches the successful CoInitializeEx in `new`.
            unsafe { CoUninitialize() };
        }
    }
}

/// Takes ownership of a string that Windows allocated.
pub(crate) fn take(text: PWSTR) -> OsString {
    // SAFETY: callers pass a valid null-terminated string from a shell function.
    unsafe {
        let copy = OsString::from_wide(text.as_wide());
        CoTaskMemFree(Some(text.0.cast()));
        copy
    }
}

/// The Downloads folder, without checking whether it is there, which could take
/// long if it was moved to a NAS.
pub fn downloads() -> Option<PathBuf> {
    // SAFETY: as in `known`.
    unsafe { SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DONT_VERIFY, None) }.ok().map(|p| take(p).into())
}

fn known(id: &GUID) -> Option<PathBuf> {
    // SAFETY: `id` is valid; the result is freed by `take`.
    unsafe { SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) }.ok().map(|p| take(p).into())
}

pub(crate) fn name(item: &IShellItem, form: SIGDN) -> Option<String> {
    // SAFETY: plain COM call; the result is freed by `take`.
    let text = unsafe { item.GetDisplayName(form) }.ok()?;
    Some(take(text).to_string_lossy().into_owned())
}

fn shell_item(parsing_name: &str) -> windows::core::Result<IShellItem> {
    // SAFETY: the string outlives the call.
    unsafe { SHCreateItemFromParsingName(&HSTRING::from(parsing_name), None) }
}

pub(crate) fn shell_children(parsing_name: &str, mut each: impl FnMut(IShellItem)) -> windows::core::Result<()> {
    // SAFETY: plain COM calls on live objects.
    unsafe {
        let items: IEnumShellItems = shell_item(parsing_name)?.BindToHandler(None, &BHID_EnumItems)?;
        loop {
            let mut next = [None];
            let mut count = 0;
            items.Next(&mut next, Some(&mut count))?;
            match next {
                [Some(item)] if count == 1 => each(item),
                _ => return Ok(()),
            }
        }
    }
}

/// Home and Gallery.
pub fn top() -> Vec<Place> {
    let page = |page: Page, kind| Place::new(page.title(), page.path(), kind);
    vec![page(Page::Home, Kind::Home), page(Page::Gallery, Kind::Gallery)]
}

/// Where photos and videos are kept: the folders that the Pictures and Videos
/// libraries of Windows include, and the usual ones next to them.
pub fn gallery_folders() -> Vec<PathBuf> {
    let _com = Com::new();
    let library = |id: &GUID| -> windows::core::Result<Vec<PathBuf>> {
        // SAFETY: plain COM calls on live objects.
        unsafe {
            let library: IShellLibrary = CoCreateInstance(&ShellLibrary, None, CLSCTX_INPROC_SERVER)?;
            library.LoadLibraryFromKnownFolder(id, STGM_READ.0)?;
            let folders: IShellItemArray = library.GetFolders(LFF_FORCEFILESYSTEM)?;
            Ok(crate::clipboard::paths_of(&folders))
        }
    };
    let libraries = [&FOLDERID_PicturesLibrary, &FOLDERID_VideosLibrary];
    let mut folders: Vec<PathBuf> = libraries.into_iter().filter_map(|id| library(id).ok()).flatten().collect();
    let usual = [&FOLDERID_Pictures, &FOLDERID_Videos, &FOLDERID_CameraRoll, &FOLDERID_Screenshots];
    folders.extend(usual.into_iter().filter_map(known));
    folders
}

/// Sync folders such as OneDrive and Synology Drive. Sync programs register
/// them under the desktop, marked to be shown in the navigation pane.
pub fn cloud() -> Vec<Place> {
    const ROOTS: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace";
    let _com = Com::new();
    let Ok(roots) = CURRENT_USER.open(ROOTS) else { return Vec::new() };
    let Ok(ids) = roots.keys() else { return Vec::new() };
    let mut places: Vec<Place> = ids
        .filter(|id| {
            CURRENT_USER
                .open(format!(r"Software\Classes\CLSID\{id}"))
                .and_then(|class| class.get_u32("System.IsPinnedToNameSpaceTree"))
                .is_ok_and(|pinned| pinned == 1)
        })
        .filter_map(|id| {
            let item = shell_item(&format!("shell:::{id}")).ok()?;
            let path = name(&item, SIGDN_FILESYSPATH)?;
            let label = name(&item, SIGDN_NORMALDISPLAY)?;
            // Synology Drive syncs with a NAS rather than a cloud service.
            let nas = label.to_lowercase().contains("synology");
            let icon = if nas { Icon::CloudNas } else { Icon::Cloud };
            Some(Place { icon, ..Place::new(label, path, Kind::Cloud) })
        })
        .collect();
    places.sort_by_key(|p| p.label.to_lowercase());
    places
}

/// Pins, recent folders, recent files and favorites, as File Explorer lists them.
const QUICK_ACCESS: &str = "shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}";

fn property_key(name: PCWSTR) -> windows::core::Result<PROPERTYKEY> {
    let mut key = PROPERTYKEY::default();
    // SAFETY: callers pass a literal; valid output pointer.
    unsafe { PSGetPropertyKeyFromName(name, &mut key)? };
    Ok(key)
}

/// A real folder, not an archive such as .zip, which the shell can open like one.
fn is_shell_folder(item: &IShellItem) -> bool {
    // SAFETY: plain COM call on a live object.
    unsafe { item.GetAttributes(SFGAO_FOLDER | SFGAO_STREAM) }.is_ok_and(|a| a == SFGAO_FOLDER)
}

/// The folders pinned in File Explorer. Recently used folders, which Windows
/// keeps in the same list, are left out.
pub fn windows_pins() -> Result<Vec<Place>, String> {
    let _com = Com::new();
    let read = || -> windows::core::Result<Vec<Place>> {
        let pinned = property_key(w!("System.Home.IsPinned"))?;
        let mut items = Vec::new();
        shell_children(QUICK_ACCESS, |item| items.push(item))?;
        Ok(items
            .iter()
            .filter(|item| {
                // SAFETY: plain COM call on a live object.
                item.cast::<IShellItem2>()
                    .and_then(|item| unsafe { item.GetBool(&pinned) })
                    .is_ok_and(|pinned| pinned.as_bool())
            })
            // Pinned files are the favorites of the Home page.
            .filter(|item| is_shell_folder(item))
            .filter_map(|item| {
                let path = name(item, SIGDN_FILESYSPATH)?;
                Some(Place::new(name(item, SIGDN_NORMALDISPLAY)?, path, Kind::Folder))
            })
            .collect())
    };
    read().map_err(|e| e.message())
}

/// The favorites and the recently used files of File Explorer.
pub fn recent_files() -> Result<Vec<Recent>, String> {
    /// `System.Home.Grouping` of the recent files.
    const RECENT: u32 = 3;
    let _com = Com::new();
    let read = || -> windows::core::Result<Vec<Recent>> {
        let (pinned, group) = (property_key(w!("System.Home.IsPinned"))?, property_key(w!("System.Home.Grouping"))?);
        let accessed = property_key(w!("System.DateAccessed"))?;
        let mut files = Vec::new();
        shell_children(QUICK_ACCESS, |item| {
            let Ok(more) = item.cast::<IShellItem2>() else { return };
            // SAFETY: plain COM calls on a live object.
            let (favorite, group, opened) = unsafe {
                let time = more.GetFileTime(&accessed).unwrap_or_default();
                (
                    more.GetBool(&pinned).is_ok_and(|p| p.as_bool()),
                    more.GetUInt32(&group).unwrap_or(0),
                    u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime),
                )
            };
            if (favorite || group == RECENT)
                && !is_shell_folder(&item)
                && let Some(path) = name(&item, SIGDN_FILESYSPATH)
            {
                files.push(Recent { path: path.into(), opened, favorite });
            }
        })?;
        Ok(files)
    };
    read().map_err(|e| e.message())
}

pub fn music() -> Option<Place> {
    known(&FOLDERID_Music).map(|p| Place::new(crate::tab::folder_label(&p), p, Kind::Folder))
}

/// Drives, then mapped drives that are not connected, then network locations.
/// Labels are provisional; `probe` finds the real ones.
pub fn this_pc() -> Vec<Place> {
    // Windows sets this for every program.
    let system = std::env::var("SystemDrive").unwrap_or_default();
    let mut places: Vec<Place> = winfs::drive_letters()
        .into_iter()
        .map(|(letter, kind)| {
            let (label, kind, icon) = match kind {
                DriveKind::Local if system.starts_with(letter) => {
                    ("Local Disk", Kind::Drive, Icon::DriveSystem)
                }
                DriveKind::Local => ("Local Disk", Kind::Drive, Icon::Drive),
                DriveKind::Removable => ("USB Drive", Kind::Drive, Icon::DriveUsb),
                DriveKind::Optical => ("Optical Drive", Kind::Drive, Icon::Drive),
                DriveKind::Network => ("Network Drive", Kind::Network, Icon::NasServer),
            };
            let label = format!("{label} ({letter}:)");
            Place { icon, ..Place::new(label, format!("{letter}:\\"), kind) }
        })
        .collect();

    // Windows forgets the letter of a mapped drive while its server is away.
    for (letter, share) in remembered_drives() {
        let path = PathBuf::from(format!("{letter}:\\"));
        if !places.iter().any(|p| p.path == path) {
            places.push(Place::new(share_label(&share, Some(letter)), path, Kind::Network));
        }
    }
    places.extend(network_locations());
    places
}

fn remembered_drives() -> Vec<(char, String)> {
    let read = |key: Key| -> Vec<(char, String)> {
        let Ok(names) = key.keys() else { return Vec::new() };
        names
            .filter_map(|name| {
                let letter = name.chars().next()?.to_ascii_uppercase();
                let share = key.open(&name).ok()?.get_string("RemotePath").ok()?;
                (name.len() == 1 && letter.is_ascii_uppercase()).then_some((letter, share))
            })
            .collect()
    };
    CURRENT_USER.open("Network").map(read).unwrap_or_default()
}

/// `\\nas\media` on Z: becomes "media (\\nas) (Z:)", like in File Explorer.
fn share_label(share: &str, letter: Option<char>) -> String {
    let mut label = match share.trim_start_matches('\\').split_once('\\') {
        Some((server, name)) => format!(r"{name} (\\{server})"),
        None => share.to_owned(),
    };
    if let Some(letter) = letter {
        label += &format!(" ({letter}:)");
    }
    label
}

/// "Add a network location" in File Explorer stores folders with a shortcut inside.
fn network_locations() -> Vec<Place> {
    let _com = Com::new();
    let Some(Ok(entries)) = known(&FOLDERID_NetHood).map(std::fs::read_dir) else {
        return Vec::new();
    };
    let mut places: Vec<Place> = entries
        .flatten()
        .filter_map(|entry| {
            let target = shortcut_target(&entry.path().join("target.lnk"))?;
            // FTP and web locations cannot be listed like a folder.
            target.starts_with(r"\\").then(|| {
                let path = target.trim_end_matches('\\');
                Place::new(entry.file_name().to_string_lossy(), path, Kind::Network)
            })
        })
        .collect();
    places.sort_by_key(|p| p.label.to_lowercase());
    places
}

/// The folder behind a shortcut (.lnk) or a link, such as `/bin` in Linux.
/// Nothing for normal files, which open in their own program.
pub fn linked_folder(path: &Path) -> Option<PathBuf> {
    if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("lnk")) {
        let _com = Com::new();
        let target = winfs::parse_typed_path(&shortcut_target(path)?)?;
        return winfs::is_folder(&target).then_some(target);
    }
    winfs::is_folder(path).then(|| path.to_path_buf())
}

/// Where a .lnk points, without checking that the target exists.
fn shortcut_target(link: &Path) -> Option<String> {
    // SAFETY: plain COM calls; the item list is freed once, after its last use.
    unsafe {
        let shortcut: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let file: IPersistFile = shortcut.cast().ok()?;
        file.Load(&HSTRING::from(link), STGM_READ).ok()?;
        let mut buffer = [0u16; 1024];
        if shortcut.GetPath(&mut buffer, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32).is_ok() {
            let len = buffer.iter().position(|&c| c == 0).unwrap_or(0);
            if len > 0 {
                return Some(String::from_utf16_lossy(&buffer[..len]));
            }
        }
        // Shortcuts to a server or share only hold an item list.
        let list = shortcut.GetIDList().ok()?;
        let target = SHGetNameFromIDList(list, SIGDN_DESKTOPABSOLUTEPARSING).ok().map(take);
        CoTaskMemFree(Some(list.cast_const().cast()));
        target.map(|t| t.to_string_lossy().into_owned())
    }
}

/// Servers behind the mapped drives and network locations of this PC.
pub fn known_servers() -> Vec<String> {
    let drives = remembered_drives().into_iter().map(|(_, share)| share);
    let locations = network_locations().into_iter().map(|p| p.path.to_string_lossy().into_owned());
    let mut servers: Vec<String> = Vec::new();
    for share in drives.chain(locations) {
        let server = share.strip_prefix(r"\\").and_then(|rest| rest.split('\\').next());
        let Some(server) = server.filter(|s| !s.is_empty()) else { continue };
        let listed = servers.iter().any(|s| s.eq_ignore_ascii_case(server));
        if !listed && !winfs::is_wsl(Path::new(&share)) {
            servers.push(server.to_owned());
        }
    }
    servers
}

/// Folders with their own icon, wherever Windows or OneDrive has put them.
pub fn known_folders() -> HashMap<String, Icon> {
    [
        (&FOLDERID_Desktop, Icon::Desktop),
        (&FOLDERID_Documents, Icon::Documents),
        (&FOLDERID_Downloads, Icon::Downloads),
        (&FOLDERID_Music, Icon::Music),
        (&FOLDERID_Pictures, Icon::Pictures),
        (&FOLDERID_Videos, Icon::Videos),
        (&FOLDERID_SavedGames, Icon::FolderGames),
    ]
    .into_iter()
    .filter_map(|(id, icon)| Some((winfs::path_key(&known(id)?), icon)))
    .collect()
}

/// Installed WSL distros, from the registry. This does not start WSL.
pub fn distros() -> Vec<Place> {
    const INSTALLED: u32 = 1;
    let Ok(root) = CURRENT_USER.open(r"Software\Microsoft\Windows\CurrentVersion\Lxss") else {
        return Vec::new();
    };
    let Ok(ids) = root.keys() else { return Vec::new() };
    let mut places: Vec<Place> = ids
        .filter_map(|id| root.open(id).ok())
        .filter(|distro| distro.get_u32("State").is_ok_and(|s| s == INSTALLED))
        .filter_map(|distro| distro.get_string("DistributionName").ok())
        .map(|name| Place::new(name.clone(), format!(r"\\wsl.localhost\{name}"), Kind::Linux))
        .collect();
    places.sort_by_key(|p| p.label.to_lowercase());
    places
}

/// Checks a drive or share. Never called for WSL.
pub fn probe(place: &Place) -> Probe {
    let status = status(place);
    let online = matches!(status, Status::Online(_));
    let letter = place.path.to_str().and_then(|p| p.chars().next());
    Probe {
        space: if online { winfs::space(&place.path) } else { None },
        usb: online && place.kind == Kind::Drive && letter.is_some_and(winfs::is_usb),
        status,
    }
}

/// Whether it answers, and its real name.
fn status(place: &Place) -> Status {
    let text = place.path.to_string_lossy();
    let letter = text.chars().next().filter(|_| text.as_bytes().get(1) == Some(&b':'));
    match (place.kind, letter) {
        (Kind::Drive, Some(letter)) => match winfs::volume_label(letter) {
            Ok(label) => Status::Online((!label.is_empty()).then(|| format!("{label} ({letter}:)"))),
            Err(21) => Status::NoMedia,
            Err(code) if winfs::is_offline_error(code) => Status::Offline,
            // A locked or unformatted disk is still there.
            Err(_) => Status::Online(None),
        },
        _ => {
            let label = letter.and_then(|letter| {
                let share = winfs::mapped_share(letter)?;
                Some(custom_share_name(&share, letter).unwrap_or_else(|| share_label(&share, Some(letter))))
            });
            if winfs::answers(&place.path) { Status::Online(label) } else { Status::Offline }
        }
    }
}

/// The name given to a mapped drive with "Rename" in File Explorer.
fn custom_share_name(share: &str, letter: char) -> Option<String> {
    let key = share.replace('\\', "#");
    let name = CURRENT_USER
        .open(format!(
            r"Software\Microsoft\Windows\CurrentVersion\Explorer\MountPoints2\{key}"
        ))
        .ok()?
        .get_string("_LabelFromReg")
        .ok()?;
    (!name.is_empty()).then(|| format!("{name} ({letter}:)"))
}

#[cfg(test)]
pub fn make_shortcut(link: &Path, target: &Path) {
    let _com = Com::new();
    // SAFETY: plain COM calls with strings that outlive them.
    unsafe {
        let shortcut: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
        shortcut.SetPath(&HSTRING::from(target)).unwrap();
        shortcut.cast::<IPersistFile>().unwrap().Save(&HSTRING::from(link), true).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_labels() {
        assert_eq!(share_label(r"\\nas\media", Some('Z')), r"media (\\nas) (Z:)");
        assert_eq!(share_label(r"\\nas\a\b", None), r"a\b (\\nas)");
    }

    #[test]
    fn system_drive_is_listed_and_online() {
        let root = std::env::var("SystemDrive").unwrap() + "\\";
        let places = this_pc();
        let system = places.iter().find(|p| p.path == Path::new(&root)).unwrap();
        let found = probe(system);
        assert!(matches!(found.status, Status::Online(_)));
        let space = found.space.unwrap();
        assert!(space.free > 0 && space.free < space.total);
        assert_eq!(system.icon, Icon::DriveSystem);
    }

    #[test]
    fn unreachable_share_is_offline() {
        // The .invalid domain is reserved and never exists.
        let place = Place::new("x", r"\\fastfiles-test.invalid\share", Kind::Network);
        assert_eq!(probe(&place), Status::Offline.into());
    }
}
