//! Computers and devices on the network, as found by Windows network discovery
//! and read through the shell. FastFiles never scans the network itself.
//!
//! The functions at the bottom may block for a long time: use their own threads.

use std::net::IpAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::UI::Shell::{
    IShellItem, IShellItem2, SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_NORMALDISPLAY,
};
use windows::core::{GUID, Interface};

use crate::icons::Icon;
use crate::places::{self, Com, Kind, Place};
use crate::winfs;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Group {
    Computers,
    Media,
    Infrastructure,
    Other,
}

impl Group {
    pub const ALL: [Self; 4] = [Self::Computers, Self::Media, Self::Infrastructure, Self::Other];

    pub fn title(self) -> &'static str {
        match self {
            Self::Computers => "Computers",
            Self::Media => "Media devices",
            Self::Infrastructure => "Network infrastructure",
            Self::Other => "Other",
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct Device {
    /// How Windows tells devices apart. Stays the same between searches.
    pub id: String,
    pub name: String,
    pub group: Group,
    pub icon: Icon,
    /// `\\name`, for computers that can share folders.
    pub path: Option<PathBuf>,
    /// The device's own web page, only if Windows provides one.
    pub web: Option<String>,
    pub ip: String,
    /// What else Windows knows, for the details pane.
    pub facts: Vec<(&'static str, String)>,
    /// This PC uses it already, so it is listed even while it is off.
    pub known: bool,
}

struct Found {
    device: Device,
    /// The last search that found it.
    run: u64,
}

/// Everything found since the app was started.
#[derive(Default)]
pub struct Network {
    found: Vec<Found>,
    run: u64,
    searching: bool,
    finished: Option<Instant>,
}

impl Network {
    pub fn begin(&mut self) {
        self.run += 1;
        self.searching = true;
    }

    pub fn finish(&mut self) {
        self.searching = false;
        self.finished = Some(Instant::now());
    }

    pub fn searching(&self) -> bool {
        self.searching
    }

    /// Whether opening the page should start a new search.
    pub fn is_old(&self) -> bool {
        !self.searching && self.finished.is_none_or(|at| at.elapsed() > Duration::from_secs(60))
    }

    pub fn add(&mut self, new: Device) {
        let run = self.run;
        // One device can answer several times: through two protocols, or as a
        // server this PC uses by address and as a computer with a name.
        let same = self.found.iter_mut().find(|f| {
            let old = &f.device;
            let computers = old.path.is_some() && new.path.is_some();
            let address = computers && (is_at(old, &new.ip) || is_at(&new, &old.ip));
            let twice = !new.ip.is_empty() && old.ip == new.ip && old.name == new.name;
            old.id == new.id || address || twice && old.group == new.group
        });
        let Some(same) = same else {
            self.found.push(Found { device: new, run });
            return self.mark_nas();
        };
        same.run = run;
        let old = &mut same.device;
        if new.known && !old.known && old.path.is_some() {
            // Keep the found name, with the address that already works here.
            old.known = true;
            old.path = new.path;
        } else if old.known && !new.known {
            *old = Device { path: old.path.take(), known: true, ..new };
        } else if old.id == new.id {
            *old = new;
        } else if old.web.is_none() && new.web.is_some() {
            // Remember the first id, or the two would take turns.
            *old = Device { id: std::mem::take(&mut old.id), ..new };
        }
        self.mark_nas();
    }

    /// A computer that shares folders and also announces itself as a device
    /// with a web page is a NAS. Windows has no category for that.
    fn mark_nas(&mut self) {
        let pages: Vec<String> = self
            .found
            .iter()
            .filter(|f| f.device.path.is_none() && f.device.web.is_some() && !f.device.ip.is_empty())
            .map(|f| f.device.ip.clone())
            .collect();
        let computers: Vec<String> =
            self.found.iter().filter(|f| f.device.path.is_some()).map(|f| f.device.ip.clone()).collect();
        for Found { device, .. } in &mut self.found {
            if pages.contains(&device.ip) && computers.contains(&device.ip) {
                device.icon = Icon::NasServer;
            }
        }
    }

    /// Devices by name, each with whether it is offline: it was found before,
    /// but not by the last complete search.
    pub fn devices(&self, group: Group) -> Vec<(&Device, bool)> {
        let mut devices: Vec<_> = self
            .found
            .iter()
            .filter(|f| f.device.group == group && self.is_shown(f))
            .map(|f| (&f.device, self.is_gone(f)))
            .collect();
        devices.sort_by_key(|(d, _)| (d.name.to_lowercase(), d.id.clone()));
        devices
    }

    /// A NAS announces itself twice: as a computer, and as a device with a web
    /// page. Once it is known as a computer, the other one only repeats it.
    fn is_shown(&self, found: &Found) -> bool {
        let device = &found.device;
        let repeats = device.group == Group::Other && device.path.is_none() && !device.ip.is_empty();
        !repeats || !self.found.iter().any(|f| f.device.path.is_some() && f.device.ip == device.ip)
    }

    /// The web page of a computer, which may be known from the device it also is.
    pub fn web_page<'a>(&'a self, device: &'a Device) -> Option<&'a str> {
        let same = |f: &&Found| !device.ip.is_empty() && f.device.ip == device.ip && f.device.web.is_some();
        let twin = || self.found.iter().filter(|_| device.path.is_some()).find(same);
        device.web.as_deref().or_else(|| twin()?.device.web.as_deref())
    }

    fn is_gone(&self, found: &Found) -> bool {
        let last_complete = self.run - u64::from(self.searching && self.run > 0);
        // Servers in use are checked directly, whether or not they announce themselves.
        !found.device.known && found.run < last_complete
    }

    pub fn get(&self, id: &str) -> Option<(&Device, bool)> {
        self.found.iter().find(|f| f.device.id == id).map(|f| (&f.device, self.is_gone(f)))
    }

    /// The same device as a media server from This PC, which knows less about it.
    pub fn like(&self, media: &Device) -> Option<&Device> {
        let uuid = |id: &str| id.rsplit_once("uuid:").map(|(_, uuid)| uuid.to_lowercase());
        let wanted = uuid(&media.id)?;
        self.found
            .iter()
            .map(|f| &f.device)
            .find(|d| uuid(&d.id).is_some_and(|uuid| !uuid.is_empty() && wanted.starts_with(&uuid)))
    }

    /// For the sidebar.
    pub fn computers(&self) -> Vec<Place> {
        self.devices(Group::Computers)
            .into_iter()
            .filter_map(|(d, _)| {
                Some(Place { icon: d.icon, ..Place::new(&d.name, d.path.clone()?, Kind::Computer) })
            })
            .collect()
    }

    pub fn count(&self) -> usize {
        self.found.iter().filter(|f| self.is_shown(f)).count()
    }
}

fn server(device: &Device) -> String {
    let path = device.path.as_ref().map(|p| p.to_string_lossy().to_lowercase());
    path.unwrap_or_default().trim_matches('\\').to_owned()
}

/// Whether the device is used through this address.
fn is_at(device: &Device, ip: &str) -> bool {
    !ip.is_empty() && server(device) == ip.to_lowercase()
}

const DEVICE: GUID = GUID::from_u128(0x656a3bb3_ecc0_43fd_8477_4ae0404a96cd);
const MANUFACTURER: u32 = 8192;
const MODEL: u32 = 8194;
const WEB_PAGE: u32 = 8198;
/// The category as a fixed word. The one shown in Explorer is translated.
const CATEGORY: u32 = 12292;
const MAC_ADDRESS: u32 = 12294;
const IP_ADDRESS: u32 = 12297;

fn property(item: &IShellItem, pid: u32) -> String {
    let key = PROPERTYKEY { fmtid: DEVICE, pid };
    let text = item.cast::<IShellItem2>().and_then(|item| {
        // SAFETY: plain COM call; the result is freed by `take`.
        unsafe { item.GetString(&key) }
    });
    text.map(|t| places::take(t).to_string_lossy().trim().to_owned()).unwrap_or_default()
}

fn device(item: &IShellItem) -> Option<Device> {
    let id = places::name(item, SIGDN_DESKTOPABSOLUTEPARSING)?;
    let full_name = places::name(item, SIGDN_NORMALDISPLAY)?;
    let group = group_of(&id, &property(item, CATEGORY));
    let ip = property(item, IP_ADDRESS);
    let web = winfs::web_address(&property(item, WEB_PAGE));
    let name = short_name(&full_name, &id);
    let mut facts = vec![
        ("Group", group.title().to_owned()),
        ("Maker", property(item, MANUFACTURER)),
        ("Model", property(item, MODEL)),
        ("IP address", ip.clone()),
        ("MAC address", property(item, MAC_ADDRESS)),
        ("Web page", web.clone().unwrap_or_default()),
    ];
    if name != full_name {
        facts.push(("Full name", full_name));
    }
    facts.retain(|(_, value)| !value.is_empty());
    let path = id.starts_with(r"\\").then(|| PathBuf::from(&id));
    Some(Device { icon: icon_of(group, &name), id, name, group, path, web, ip, facts, known: false })
}

fn group_of(id: &str, category: &str) -> Group {
    match category {
        _ if id.starts_with(r"\\") => Group::Computers,
        c if c.contains("MediaDevices") => Group::Media,
        c if c.contains("NetworkInfrastructure") => Group::Infrastructure,
        _ => Group::Other,
    }
}

/// Windows does not say whether something is a TV or a speaker, so common words
/// in the name decide the picture. Nothing else depends on this.
fn icon_of(group: Group, name: &str) -> Icon {
    let name = name.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| name.contains(word));
    let tv = name.split(|c: char| !c.is_alphanumeric()).any(|word| word == "tv")
        || has(&["televi", "télévi", "fernseh", "bravia", "chromecast", "smarttv", "roku"]);
    match group {
        Group::Computers => Icon::Computer,
        Group::Infrastructure => Icon::Router,
        _ if tv => Icon::Tv,
        Group::Media => Icon::Speaker,
        Group::Other if has(&["speaker", "soundbar", "sonos", "homepod"]) => Icon::Speaker,
        Group::Other => Icon::Network,
    }
}

/// Some devices put their address and serial number in their name. Both are in
/// the details, so "192.168.1.5 - Kitchen - ID123" is shown as "Kitchen".
fn short_name(name: &str, id: &str) -> String {
    let id = id.to_lowercase();
    let useful = |part: &&str| {
        part.parse::<IpAddr>().is_err() && !(part.len() > 8 && id.contains(&part.to_lowercase()))
    };
    let parts: Vec<&str> = name.split(" - ").map(str::trim).filter(useful).collect();
    if parts.is_empty() { name.to_owned() } else { parts.join(" - ") }
}

/// Servers this PC already uses, then everything Windows discovers. Windows can
/// search for half a minute, so each device is reported as soon as it is found.
pub fn discover(mut on_device: impl FnMut(Device)) {
    let _com = Com::new();
    for server in places::known_servers() {
        on_device(Device {
            id: format!(r"\\{server}"),
            path: Some(format!(r"\\{server}").into()),
            group: Group::Computers,
            icon: Icon::NasServer,
            web: None,
            ip: if server.parse::<IpAddr>().is_ok() { server.clone() } else { String::new() },
            facts: Vec::new(),
            known: true,
            name: server,
        });
    }
    let _ = places::shell_children("shell:::{F02C1A0D-BE21-4350-88B0-7367FC96EF3C}", |item| {
        if let Some(device) = device(&item) {
            on_device(device);
        }
    });
}

/// The media servers that File Explorer lists under This PC.
pub fn media_servers() -> Vec<Device> {
    let _com = Com::new();
    let mut found = Vec::new();
    let _ = places::shell_children("shell:MyComputerFolder", |item| {
        // Drives have a path, and system folders a class id. These have a device id.
        if let Some(mut device) = device(&item)
            && device.id.contains(r"\uuid:")
        {
            device.group = Group::Media;
            device.icon = icon_of(Group::Media, &device.name);
            if let Some((_, group)) = device.facts.iter_mut().find(|(name, _)| *name == "Group") {
                *group = Group::Media.title().into();
            }
            found.push(device);
        }
    });
    found.sort_by_key(|d| d.name.to_lowercase());
    found
}

#[cfg(test)]
pub fn test_device(id: &str, name: &str, group: Group, ip: &str, web: Option<&str>) -> Device {
    Device {
        id: id.into(),
        name: name.into(),
        group,
        icon: icon_of(group, name),
        path: id.starts_with(r"\\").then(|| id.into()),
        web: web.map(Into::into),
        ip: ip.into(),
        facts: vec![("IP address", ip.into())],
        known: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_and_names() {
        assert_eq!(group_of(r"\\pc", ""), Group::Computers);
        assert_eq!(group_of("x", "MediaDevices"), Group::Media);
        assert_eq!(group_of("x", "NetworkInfrastructure"), Group::Infrastructure);
        assert_eq!(group_of("x", "Printers"), Group::Other);
        let id = r"::{X}\Provider//uuid:SERIAL_C4387";
        assert_eq!(short_name("10.0.0.5 - Kitchen - SERIAL_C4387", id), "Kitchen");
        assert_eq!(short_name("Living room - TV", id), "Living room - TV");
        assert_eq!(short_name("10.0.0.5", id), "10.0.0.5");
        assert_eq!(icon_of(Group::Other, "Samsung TV"), Icon::Tv);
        assert_eq!(icon_of(Group::Other, "ATV200"), Icon::Network);
        assert_eq!(icon_of(Group::Media, "Kitchen"), Icon::Speaker);
    }

    #[test]
    fn one_nas_in_three_forms() {
        let mut network = Network::default();
        network.begin();
        let known = test_device(r"\\10.0.0.8", "10.0.0.8", Group::Computers, "10.0.0.8", None);
        network.add(Device { known: true, ..known.clone() });
        network.add(test_device(r"\\Attic", "Attic", Group::Computers, "10.0.0.8", None));
        network.add(test_device("u1", "Attic (X1)", Group::Other, "10.0.0.8", Some("http://10.0.0.8/")));
        let computers = network.devices(Group::Computers);
        assert_eq!(computers.len(), 1);
        // The name comes from Windows, and the address is the one in use.
        assert_eq!(computers[0].0.name, "Attic");
        assert_eq!(computers[0].0.path, Some(r"\\10.0.0.8".into()));
        assert_eq!(computers[0].0.icon, Icon::NasServer);
        // Shown once, with the web page of its other form.
        assert_eq!((network.devices(Group::Other).len(), network.count()), (0, 1));
        assert_eq!(network.web_page(computers[0].0), Some("http://10.0.0.8/"));
        // Searching again changes nothing.
        network.finish();
        network.begin();
        network.add(Device { known: true, ..known });
        network.add(test_device(r"\\Attic", "Attic", Group::Computers, "10.0.0.8", None));
        let computers = network.devices(Group::Computers);
        assert_eq!((computers.len(), computers[0].0.name.as_str()), (1, "Attic"));
    }

    #[test]
    fn gone_after_a_complete_search() {
        let mut network = Network::default();
        let tv = || test_device("u:tv", "TV", Group::Other, "10.0.0.3", None);
        network.begin();
        network.add(tv());
        network.finish();
        assert!(!network.devices(Group::Other)[0].1);
        network.begin();
        // Not found yet does not mean gone.
        assert!(!network.devices(Group::Other)[0].1);
        network.finish();
        assert!(network.devices(Group::Other)[0].1);
        network.begin();
        network.add(tv());
        assert!(!network.devices(Group::Other)[0].1);
    }
}
