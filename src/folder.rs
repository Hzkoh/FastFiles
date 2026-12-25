//! A loaded folder, and the sorted + filtered view of it.
//!
//! A `Folder` never changes after it is built, so background threads and the UI
//! share it through an `Arc` without locks.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::dates::{self, Dates};
use crate::icons::{self, Icon};
use crate::sequence::{self, Found};
use crate::winfs::{self, ATTR_CLOUD_ONLY, ATTR_DIRECTORY, ATTR_HIDDEN, RawEntry};

#[derive(Debug)]
pub struct Entry {
    pub name: String,
    pub lower: String,
    /// Compares bytewise in natural order: "a2" before "a10".
    key: Box<[u8]>,
    pub size: u64,
    pub modified: u64,
    /// What sorting and grouping by date use: when a photo was taken, when a recent
    /// file was opened, and otherwise `modified`.
    pub date: u64,
    pub attrs: u32,
    /// Which of `Folder::dirs` it is in.
    dir: u32,
}

impl Entry {
    fn new(raw: RawEntry) -> Self {
        let lower = raw.name.to_lowercase();
        Self {
            key: natural_key(&lower),
            lower,
            name: raw.name,
            size: raw.size,
            modified: raw.modified,
            date: raw.modified,
            attrs: raw.attrs,
            dir: 0,
        }
    }

    pub fn is_dir(&self) -> bool {
        self.attrs & ATTR_DIRECTORY != 0
    }

    pub fn is_hidden(&self) -> bool {
        is_hidden(&self.name, self.attrs)
    }

    pub fn is_cloud_only(&self) -> bool {
        self.attrs & ATTR_CLOUD_ONLY != 0
    }

    /// Lowercase, without the dot. Empty for folders.
    pub fn ext(&self) -> &str {
        match self.lower.rfind('.') {
            Some(dot) if dot > 0 && !self.is_dir() => &self.lower[dot + 1..],
            _ => "",
        }
    }
}

/// Hidden in Windows, or a folder like ".git", which programs keep for themselves.
pub fn is_hidden(name: &str, attrs: u32) -> bool {
    attrs & ATTR_HIDDEN != 0 || attrs & ATTR_DIRECTORY != 0 && name.starts_with('.')
}

/// Digit runs become '0', their length, then the digits, so that byte order
/// equals numeric order.
fn natural_key(lower: &str) -> Box<[u8]> {
    let bytes = lower.as_bytes();
    let mut key = Vec::with_capacity(bytes.len() + 4);
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            key.push(bytes[i]);
            i += 1;
            continue;
        }
        let end = bytes[i..].iter().position(|b| !b.is_ascii_digit()).map_or(bytes.len(), |n| i + n);
        let zeros = bytes[i..end].iter().take_while(|&&b| b == b'0').count();
        let digits = &bytes[i + zeros..end];
        key.push(b'0');
        key.push(digits.len().min(255) as u8);
        key.extend_from_slice(digits);
        i = end;
    }
    key.into_boxed_slice()
}

/// A sequence, plus an `Entry` so it can be sorted and drawn like a file.
#[derive(Debug)]
pub struct Sequence {
    pub entry: Entry,
    pub found: Found,
}

/// Identifies one row: a plain entry, or a sequence when `>= entries.len()`.
pub type ItemId = u32;

#[derive(Debug, Default)]
pub struct Folder {
    pub path: PathBuf,
    /// For lists from many places, such as the Gallery: the folders the files are in.
    dirs: Vec<PathBuf>,
    /// This many entries at the start are favorites, on the Home page.
    favorites: usize,
    pub entries: Vec<Entry>,
    pub sequences: Vec<Sequence>,
    /// For each entry, whether a sequence contains it.
    in_sequence: Vec<bool>,
    pub hidden: usize,
}

impl Folder {
    pub fn build(path: PathBuf, raw: Vec<RawEntry>) -> Self {
        let entries: Vec<Entry> =
            raw.into_par_iter().with_min_len(1024).map(Entry::new).collect();
        let found = sequence::detect(
            entries
                .iter()
                .enumerate()
                .filter(|(_, e)| !e.is_dir() && !e.is_hidden())
                .map(|(i, e)| (i as u32, e.name.as_str())),
        );
        let mut in_sequence = vec![false; entries.len()];
        let sequences = found
            .into_iter()
            .map(|found| {
                let (mut size, mut modified) = (0, 0);
                for &file in &found.files {
                    let entry = &entries[file as usize];
                    in_sequence[file as usize] = true;
                    size += entry.size;
                    modified = modified.max(entry.modified);
                }
                let raw = RawEntry { name: found.name.clone(), size, modified, attrs: 0 };
                Sequence { entry: Entry::new(raw), found }
            })
            .collect();
        let hidden = entries.iter().filter(|e| e.is_hidden()).count();
        Self { path, dirs: Vec::new(), favorites: 0, entries, sequences, in_sequence, hidden }
    }

    /// Files from many folders in one list.
    pub fn collect(path: PathBuf, found: Vec<(PathBuf, Vec<RawEntry>)>) -> Self {
        let (mut dirs, mut raw) = (Vec::new(), Vec::new());
        for (dir, files) in found {
            raw.extend(files.into_iter().map(|file| (dirs.len() as u32, file)));
            dirs.push(dir);
        }
        let entries: Vec<Entry> = raw
            .into_par_iter()
            .with_min_len(1024)
            .map(|(dir, raw)| Entry { dir, ..Entry::new(raw) })
            .collect();
        Self { path, dirs, in_sequence: vec![false; entries.len()], entries, ..Self::default() }
    }

    /// One date for each entry, see `Entry::date`.
    pub fn set_dates(&mut self, dates: impl Iterator<Item = u64>) {
        for (entry, date) in self.entries.iter_mut().zip(dates) {
            entry.date = date;
        }
    }

    pub fn set_favorites(&mut self, count: usize) {
        self.favorites = count;
    }

    /// Whether the files come from many folders.
    pub fn is_collection(&self) -> bool {
        !self.dirs.is_empty()
    }

    /// The folder that really holds this entry.
    pub fn dir_of(&self, entry: &Entry) -> &Path {
        self.dirs.get(entry.dir as usize).unwrap_or(&self.path)
    }

    pub fn path_of(&self, entry: &Entry) -> PathBuf {
        self.dir_of(entry).join(&entry.name)
    }

    /// Every real file behind a row: all frames of a sequence.
    pub fn files(&self, id: ItemId) -> Vec<PathBuf> {
        match self.sequence(id) {
            Some(sequence) => {
                sequence.found.files.iter().map(|&f| self.path_of(&self.entries[f as usize])).collect()
            }
            None => vec![self.path_of(self.entry(id))],
        }
    }

    /// The frames of a sequence, or the entry itself.
    pub fn frames(&self, id: ItemId) -> Vec<&Entry> {
        match self.sequence(id) {
            Some(sequence) => sequence.found.files.iter().map(|&f| &self.entries[f as usize]).collect(),
            None => vec![self.entry(id)],
        }
    }

    pub fn sequence(&self, id: ItemId) -> Option<&Sequence> {
        self.sequences.get((id as usize).checked_sub(self.entries.len())?)
    }

    pub fn entry(&self, id: ItemId) -> &Entry {
        match self.sequence(id) {
            Some(sequence) => &sequence.entry,
            None => &self.entries[id as usize],
        }
    }

    /// The real file behind a row. For a sequence that is `pick(its files)`.
    fn file(&self, id: ItemId, pick: impl Fn(&[u32]) -> u32) -> &Entry {
        match self.sequence(id) {
            Some(sequence) => &self.entries[pick(&sequence.found.files) as usize],
            None => &self.entries[id as usize],
        }
    }

    /// What opens on double-click. For a sequence, its first frame.
    pub fn open_path(&self, id: ItemId) -> PathBuf {
        self.path_of(self.file(id, |files| files[0]))
    }

    /// The file used as thumbnail. For a sequence the middle frame, since the
    /// first one is often black.
    pub fn thumbnail_file(&self, id: ItemId) -> &Entry {
        self.file(id, |files| files[files.len() / 2])
    }

    /// Names an item so that it can be found again after loading.
    pub fn key(&self, id: ItemId) -> Cow<'_, str> {
        let entry = self.entry(id);
        if self.dirs.is_empty() {
            return Cow::Borrowed(&entry.name);
        }
        Cow::Owned(self.path_of(entry).to_string_lossy().into_owned())
    }

    pub fn find(&self, keys: &HashSet<String>) -> HashSet<ItemId> {
        if keys.is_empty() {
            return HashSet::new();
        }
        self.all_ids().filter(|&id| keys.contains(self.key(id).as_ref())).collect()
    }

    fn all_ids(&self) -> std::ops::Range<ItemId> {
        0..(self.entries.len() + self.sequences.len()) as ItemId
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum SortBy {
    Name,
    Type,
    Size,
    Modified,
}

impl SortBy {
    pub const ALL: [Self; 4] = [Self::Name, Self::Type, Self::Size, Self::Modified];

    pub fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Type => "Type",
            Self::Size => "Size",
            Self::Modified => "Modified",
        }
    }
}

/// Headings between the items.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum GroupBy {
    None,
    /// "Today", "Yesterday", "Last week"…
    Date,
    Month,
    /// "Favorites" and "Recent", only on the Home page.
    Home,
}

impl GroupBy {
    pub const ALL: [Self; 3] = [Self::None, Self::Date, Self::Month];

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "No groups",
            Self::Date => "Date modified",
            Self::Month => "Month",
            Self::Home => "Favorites and recent",
        }
    }
}

/// For the filter menu.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FileKind {
    Folders,
    Images,
    Videos,
    Audio,
    Documents,
    Archives,
    Models,
}

impl FileKind {
    pub const ALL: [Self; 7] =
        [Self::Folders, Self::Images, Self::Videos, Self::Audio, Self::Documents, Self::Archives, Self::Models];

    pub fn label(self) -> &'static str {
        match self {
            Self::Folders => "Folders",
            Self::Images => "Images",
            Self::Videos => "Videos",
            Self::Audio => "Audio",
            Self::Documents => "Documents",
            Self::Archives => "Archives",
            Self::Models => "3D files",
        }
    }

    fn contains(self, entry: &Entry) -> bool {
        let icon = || icons::file(entry.ext(), false);
        if entry.is_dir() {
            return self == Self::Folders;
        }
        match self {
            Self::Folders => false,
            Self::Images => icon() == Icon::FileImage,
            Self::Videos => icon() == Icon::FileVideo,
            Self::Audio => icon() == Icon::FileAudio,
            Self::Archives => icon() == Icon::FileZip,
            Self::Models => icon() == Icon::File3d,
            Self::Documents => matches!(
                entry.ext(),
                "pdf" | "doc" | "docx" | "odt" | "rtf" | "txt" | "md" | "xls" | "xlsx" | "ods" | "csv" | "ppt"
                    | "pptx" | "odp" | "epub"
            ),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ViewParams {
    pub sort: SortBy,
    pub descending: bool,
    pub group: GroupBy,
    /// Groups that show only their heading.
    pub closed: BTreeSet<u32>,
    pub filter: String,
    pub kind: Option<FileKind>,
    pub group_sequences: bool,
    pub show_hidden: bool,
}

impl Default for ViewParams {
    fn default() -> Self {
        Self {
            sort: SortBy::Name,
            descending: false,
            group: GroupBy::None,
            closed: BTreeSet::new(),
            filter: String::new(),
            kind: None,
            group_sequences: true,
            show_hidden: false,
        }
    }
}

impl ViewParams {
    pub fn is_filtered(&self) -> bool {
        !self.filter.is_empty() || self.kind.is_some()
    }
}

/// Space separated words must all match. A word with `*` or `?` must match the whole name.
pub struct Filter(Vec<String>);

impl Filter {
    pub fn new(text: &str) -> Self {
        Self(text.to_lowercase().split_whitespace().map(String::from).collect())
    }

    pub fn matches(&self, lower_name: &str) -> bool {
        self.0.iter().all(|word| {
            if word.contains(['*', '?']) {
                glob(word.as_bytes(), lower_name.as_bytes())
            } else {
                lower_name.contains(word.as_str())
            }
        })
    }
}

fn glob(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut retry: Option<(usize, usize)> = None;
    while t < text.len() {
        match pattern.get(p) {
            Some(b'*') => {
                retry = Some((p, t));
                p += 1;
            }
            Some(&c) if c == b'?' || c == text[t] => {
                p += 1;
                t += 1;
            }
            _ => match &mut retry {
                Some((star, from)) => {
                    *from += 1;
                    p = *star + 1;
                    t = *from;
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == b'*')
}

/// Rows that belong together, up to the start of the next group.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Group {
    /// A higher number is newer.
    pub key: u32,
    pub title: String,
    pub start: usize,
    /// How many items it has, also while it is closed and shows none.
    pub count: usize,
    pub open: bool,
}

/// What is shown of a folder.
#[derive(Default)]
pub struct View {
    pub order: Vec<ItemId>,
    /// Empty when there are no groups.
    pub groups: Vec<Group>,
}

/// The group of every item, by its number. Empty without groups.
fn group_keys(folder: &Folder, group: GroupBy) -> Vec<u32> {
    let keys = |key: &(dyn Fn(u64) -> u32 + Sync)| {
        folder.all_ids().into_par_iter().with_min_len(1024).map(|id| key(folder.entry(id).date)).collect()
    };
    match group {
        GroupBy::None => Vec::new(),
        GroupBy::Home => folder.all_ids().map(|id| u32::from((id as usize) < folder.favorites)).collect(),
        GroupBy::Date => {
            let dates = Dates::now();
            keys(&|time| dates.group(time))
        }
        GroupBy::Month => keys(&|time| {
            let (year, month) = winfs::month_of(time);
            u32::from(year) * 12 + u32::from(month)
        }),
    }
}

fn group_title(group: GroupBy, key: u32) -> String {
    match (group, key) {
        (GroupBy::Home, 0) => "Recent".into(),
        (GroupBy::Home, _) => "Favorites".into(),
        (GroupBy::Month, 0) => winfs::month_title((0, 0)),
        (GroupBy::Month, _) => winfs::month_title((((key - 1) / 12) as u16, ((key - 1) % 12 + 1) as u16)),
        _ => dates::title(key).into(),
    }
}

/// Cuts the sorted items into groups and leaves out what is in closed ones.
fn make_groups(ids: Vec<ItemId>, keys: &[u32], params: &ViewParams) -> View {
    if keys.is_empty() {
        return View { order: ids, groups: Vec::new() };
    }
    let (mut order, mut groups) = (Vec::with_capacity(ids.len()), Vec::new());
    for items in ids.chunk_by(|&a, &b| keys[a as usize] == keys[b as usize]) {
        let key = keys[items[0] as usize];
        let open = !params.closed.contains(&key);
        let title = group_title(params.group, key);
        groups.push(Group { key, title, start: order.len(), count: items.len(), open });
        if open {
            order.extend_from_slice(items);
        }
    }
    View { order, groups }
}

/// Filters and sorts. Runs in the background; uses all cores for big folders.
pub fn compute_view(folder: &Folder, params: &ViewParams) -> View {
    let filter = Filter::new(&params.filter);
    let visible = |&id: &ItemId| {
        let entry = folder.entry(id);
        if entry.is_hidden() && !params.show_hidden {
            return false;
        }
        if params.kind.is_some_and(|kind| !kind.contains(entry)) {
            return false;
        }
        match folder.sequence(id) {
            Some(sequence) => {
                params.group_sequences
                    && (filter.matches(&entry.lower)
                        || sequence
                            .found
                            .files
                            .iter()
                            .any(|&f| filter.matches(&folder.entries[f as usize].lower)))
            }
            None => {
                !(params.group_sequences && folder.in_sequence[id as usize])
                    && filter.matches(&entry.lower)
            }
        }
    };
    let mut ids: Vec<ItemId> =
        folder.all_ids().into_par_iter().with_min_len(1024).filter(visible).collect();

    let keys = group_keys(folder, params.group);
    // The newest group is on top, unless the oldest files are wanted first.
    let oldest_first = params.sort == SortBy::Modified && !params.descending && params.group != GroupBy::Home;
    ids.par_sort_unstable_by(|&a, &b| {
        let by_group = match keys.is_empty() {
            true => Ordering::Equal,
            false if oldest_first => keys[a as usize].cmp(&keys[b as usize]),
            false => keys[b as usize].cmp(&keys[a as usize]),
        };
        let (a, b) = (folder.entry(a), folder.entry(b));
        let by_name = || a.key.cmp(&b.key).then_with(|| a.name.cmp(&b.name));
        let by_column = match params.sort {
            SortBy::Name => by_name(),
            SortBy::Type => a.ext().cmp(b.ext()),
            SortBy::Size => a.size.cmp(&b.size),
            SortBy::Modified => a.date.cmp(&b.date),
        };
        let by_column = if params.descending { by_column.reverse() } else { by_column };
        // Folders stay on top in every order, or on top of their group.
        by_group.then(b.is_dir().cmp(&a.is_dir())).then(by_column).then_with(|| match params.sort {
            SortBy::Name => Ordering::Equal,
            _ => by_name(),
        })
    });
    make_groups(ids, &keys, params)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LoadStats {
    /// Reading the directory from Windows.
    pub scan: Duration,
    /// Sort keys and sequence detection.
    pub build: Duration,
    /// First filter + sort.
    pub view: Duration,
}

impl LoadStats {
    pub fn total(&self) -> Duration {
        self.scan + self.build + self.view
    }
}

pub struct Loaded {
    pub folder: Arc<Folder>,
    pub view: View,
    pub stats: LoadStats,
    /// False for the partial results sent while a slow folder is still loading.
    pub complete: bool,
}

/// Loads a folder. Slow folders also report partial results, at growing
/// intervals so the repeated work stays small.
pub fn load(
    path: &Path,
    params: &ViewParams,
    cancel: &AtomicBool,
    mut on_partial: impl FnMut(Loaded),
) -> io::Result<Loaded> {
    let start = Instant::now();
    let finish = |raw: Vec<RawEntry>, scan: Duration, complete: bool| {
        let build_start = Instant::now();
        let folder = Folder::build(path.to_path_buf(), raw);
        let view_start = Instant::now();
        let view = compute_view(&folder, params);
        let stats =
            LoadStats { scan, build: view_start - build_start, view: view_start.elapsed() };
        Loaded { folder: Arc::new(folder), view, stats, complete }
    };
    let mut next = Duration::from_millis(250);
    let raw = winfs::scan(path, cancel, |so_far| {
        if start.elapsed() >= next {
            on_partial(finish(so_far.to_vec(), start.elapsed(), false));
            next = start.elapsed() * 2;
        }
    })?;
    Ok(finish(raw, start.elapsed(), true))
}

/// Subfolders for the tree, in natural order.
pub fn subfolders(path: &Path) -> io::Result<Vec<String>> {
    let raw = winfs::scan(path, &AtomicBool::new(false), |_| ())?;
    let mut dirs: Vec<Entry> =
        raw.into_iter().map(Entry::new).filter(|e| e.is_dir() && !e.is_hidden()).collect();
    dirs.sort_unstable_by(|a, b| a.key.cmp(&b.key));
    Ok(dirs.into_iter().map(|e| e.name).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(names: &[&str]) -> Folder {
        let raw = names
            .iter()
            .enumerate()
            .map(|(i, name)| RawEntry {
                name: name.trim_end_matches('/').into(),
                size: 100 - i as u64,
                modified: i as u64,
                attrs: if name.ends_with('/') { ATTR_DIRECTORY } else { 0 },
            })
            .collect();
        Folder::build(PathBuf::from(r"C:\t"), raw)
    }

    fn view(folder: &Folder, params: ViewParams) -> Vec<&str> {
        compute_view(folder, &params).order.iter().map(|&id| folder.entry(id).name.as_str()).collect()
    }

    #[test]
    fn natural_order_with_folders_first() {
        let f = folder(&["a10.txt", "b/", "A2.txt", "a1.txt", "a/", "a.txt"]);
        assert_eq!(
            view(&f, ViewParams::default()),
            ["a", "b", "a.txt", "a1.txt", "A2.txt", "a10.txt"]
        );
        let down = ViewParams { descending: true, ..Default::default() };
        assert_eq!(view(&f, down), ["b", "a", "a10.txt", "A2.txt", "a1.txt", "a.txt"]);
    }

    #[test]
    fn sorts_by_other_columns() {
        let f = folder(&["b.png", "a.txt", "c.jpg"]);
        let by = |sort| view(&f, ViewParams { sort, ..Default::default() });
        assert_eq!(by(SortBy::Type), ["c.jpg", "b.png", "a.txt"]);
        assert_eq!(by(SortBy::Size), ["c.jpg", "a.txt", "b.png"]);
        assert_eq!(by(SortBy::Modified), ["b.png", "a.txt", "c.jpg"]);
    }

    #[test]
    fn filter_words_globs_and_sequences() {
        let f = folder(&["Red Car.png", "red.txt", "f_01.png", "f_02.png", "f_04.png"]);
        let filter = |text: &str| view(&f, ViewParams { filter: text.into(), ..Default::default() });
        assert_eq!(filter("RED"), ["Red Car.png", "red.txt"]);
        assert_eq!(filter("car red"), ["Red Car.png"]);
        assert_eq!(filter("*.txt"), ["red.txt"]);
        assert_eq!(filter("*.png"), ["f_01-04.png", "Red Car.png"]);
        // Searching for one frame finds the sequence that holds it.
        assert_eq!(filter("f_02"), ["f_01-04.png"]);
        assert_eq!(filter("f_03"), Vec::<&str>::new());
        let flat = ViewParams { group_sequences: false, ..Default::default() };
        assert_eq!(view(&f, flat).len(), 5);
    }

    #[test]
    fn glob_backtracks() {
        assert!(glob(b"*a*b", b"xaab"));
        assert!(glob(b"a?c*", b"abc"));
        assert!(!glob(b"a?c", b"abcd"));
        assert!(!glob(b"*b", b"abc"));
    }
}
