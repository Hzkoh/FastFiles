//! Everything that changes files, done by `IFileOperation`: the same engine,
//! questions and progress window as File Explorer.
//!
//! `run` blocks until Windows is done, so call it from a background thread.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::{E_ABORT, HWND};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::System::Ole::OleSetClipboard;
use windows::Win32::UI::Shell::{
    COPYENGINE_E_CANCELLED, COPYENGINE_E_USER_CANCELLED, FILEOPERATION_FLAGS, FOF_ALLOWUNDO,
    FOF_NOCONFIRMATION, FOF_NOCONFIRMMKDIR, FOF_NOERRORUI, FOF_RENAMEONCOLLISION, FOF_SILENT,
    FOF_WANTNUKEWARNING, FOFX_RECYCLEONDELETE, FileOperation, IFileOperation,
    IFileOperationProgressSink, IFileOperationProgressSink_Impl, IShellItem,
    SHCreateItemFromParsingName, SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_FILESYSPATH,
    TSF_DELETE_RECYCLE_IF_POSSIBLE,
};
use windows::core::{HRESULT, HSTRING, PCWSTR, Ref, implement};

use crate::clipboard::{self, Ole};
use crate::places;
use crate::tab::folder_label;
use crate::winfs::{self, DriveKind, path_key};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NewKind {
    Folder,
    Text,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Job {
    /// Whatever files are on the clipboard.
    Paste { to: PathBuf },
    Copy { files: Vec<PathBuf>, to: PathBuf },
    Move { files: Vec<PathBuf>, to: PathBuf },
    /// `forever` only after the user has agreed to it.
    Delete { files: Vec<PathBuf>, forever: bool },
    Rename { file: PathBuf, name: String },
    New { dir: PathBuf, kind: NewKind },
    Undo(Undo),
}

/// How to take a finished job back.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Undo {
    /// Where each item is now, and where it was. Also for items in the Recycle Bin.
    PutBack(Vec<(PathBuf, PathBuf)>),
    /// Items that did not exist before.
    Remove(Vec<PathBuf>),
}

#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct Outcome {
    /// For the status bar.
    pub text: String,
    pub undo: Option<Undo>,
    /// Folders whose contents changed.
    pub touched: Vec<PathBuf>,
    /// New or moved items, to select them.
    pub results: Vec<PathBuf>,
    /// These have no Recycle Bin. Nothing happened to them yet: ask first.
    pub ask_forever: Vec<PathBuf>,
}

/// Why something cannot go to the Recycle Bin.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NoBin {
    Network,
    Linux,
    Removable,
    /// Windows refused, for example because the bin is turned off for this drive.
    Refused,
}

impl NoBin {
    pub fn explain(self) -> &'static str {
        match self {
            Self::Network => "This is on a network location, which has no Recycle Bin.",
            Self::Linux => "This is inside Linux, which has no Recycle Bin.",
            Self::Removable => "This is on a removable drive, which has no Recycle Bin.",
            Self::Refused => "Windows cannot put this in the Recycle Bin.",
        }
    }
}

/// Places where Windows deletes for good. Quick enough for the UI thread.
pub fn no_bin(path: &Path) -> Option<NoBin> {
    if winfs::is_wsl(path) {
        return Some(NoBin::Linux);
    }
    if winfs::is_network(path) {
        return Some(NoBin::Network);
    }
    let letter = path.to_str()?.chars().next()?.to_ascii_uppercase();
    match winfs::drive_kind(letter) {
        DriveKind::Network => Some(NoBin::Network),
        DriveKind::Removable | DriveKind::Optical => Some(NoBin::Removable),
        DriveKind::Local => None,
    }
}

/// What is wrong with a file name, if anything.
pub fn name_problem(name: &str) -> Option<&'static str> {
    const DEVICES: [&str; 4] = ["con", "prn", "aux", "nul"];
    let base = name.split('.').next().unwrap_or("").trim_end().to_lowercase();
    let port = |prefix| base.strip_prefix(prefix).is_some_and(|n: &str| n.len() == 1 && matches!(n.as_bytes()[0], b'1'..=b'9'));
    if name.trim().is_empty() {
        Some("Type a name")
    } else if name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) || name.chars().any(|c| (c as u32) < 32) {
        Some("A name can't contain \\ / : * ? \" < > |")
    } else if name.ends_with(['.', ' ']) {
        Some("A name can't end with a dot or a space")
    } else if DEVICES.contains(&base.as_str()) || port("com") || port("lpt") {
        Some("Windows reserves this name")
    } else {
        None
    }
}

/// One finished step, reported by Windows.
struct Step {
    old: PathBuf,
    new: Option<PathBuf>,
}

#[derive(Default)]
struct Report {
    steps: RefCell<Vec<Step>>,
    /// Stop instead of deleting something for good.
    must_recycle: Cell<bool>,
    refused: Cell<bool>,
    /// The full paths of files that Windows calls by their short names.
    full: RefCell<HashMap<PathBuf, PathBuf>>,
}

#[implement(IFileOperationProgressSink)]
struct Sink(Rc<Report>);

fn path_of(item: Ref<IShellItem>) -> Option<PathBuf> {
    let item = item.as_ref()?;
    let name = places::name(item, SIGDN_FILESYSPATH)
        .or_else(|| places::name(item, SIGDN_DESKTOPABSOLUTEPARSING))?;
    Some(name.into())
}

impl Sink_Impl {
    /// Windows reports very long paths with short names like `FOLDER~1`. The full
    /// name can only be asked for while the file is still there.
    fn learn(&self, item: Ref<IShellItem>) {
        if let Some(path) = path_of(item)
            && let Some(full) = winfs::full_name(&path)
        {
            self.0.full.borrow_mut().insert(path, full);
        }
    }

    fn note(&self, result: HRESULT, old: Ref<IShellItem>, new: Ref<IShellItem>) {
        if result.is_ok()
            && let Some(old) = path_of(old)
        {
            let old = self.0.full.borrow_mut().remove(&old).unwrap_or(old);
            let new = path_of(new).map(|new| winfs::full_name(&new).unwrap_or(new));
            self.0.steps.borrow_mut().push(Step { old, new });
        }
    }
}

type Done = windows::core::Result<()>;

impl IFileOperationProgressSink_Impl for Sink_Impl {
    fn StartOperations(&self) -> Done {
        Ok(())
    }
    fn FinishOperations(&self, _: HRESULT) -> Done {
        Ok(())
    }
    fn PreRenameItem(&self, _: u32, item: Ref<IShellItem>, _: &PCWSTR) -> Done {
        self.learn(item);
        Ok(())
    }
    fn PostRenameItem(&self, _: u32, item: Ref<IShellItem>, _: &PCWSTR, result: HRESULT, new: Ref<IShellItem>) -> Done {
        self.note(result, item, new);
        Ok(())
    }
    fn PreMoveItem(&self, _: u32, item: Ref<IShellItem>, _: Ref<IShellItem>, _: &PCWSTR) -> Done {
        self.learn(item);
        Ok(())
    }
    fn PostMoveItem(&self, _: u32, item: Ref<IShellItem>, _: Ref<IShellItem>, _: &PCWSTR, result: HRESULT, new: Ref<IShellItem>) -> Done {
        self.note(result, item, new);
        Ok(())
    }
    fn PreCopyItem(&self, _: u32, item: Ref<IShellItem>, _: Ref<IShellItem>, _: &PCWSTR) -> Done {
        self.learn(item);
        Ok(())
    }
    fn PostCopyItem(&self, _: u32, item: Ref<IShellItem>, _: Ref<IShellItem>, _: &PCWSTR, result: HRESULT, new: Ref<IShellItem>) -> Done {
        self.note(result, item, new);
        Ok(())
    }
    /// The last check before anything is deleted.
    fn PreDeleteItem(&self, flags: u32, item: Ref<IShellItem>) -> Done {
        self.learn(item);
        if self.0.must_recycle.get() && flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 == 0 {
            self.0.refused.set(true);
            return Err(E_ABORT.into());
        }
        Ok(())
    }
    fn PostDeleteItem(&self, _: u32, item: Ref<IShellItem>, result: HRESULT, new: Ref<IShellItem>) -> Done {
        self.note(result, item, new);
        Ok(())
    }
    fn PreNewItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Done {
        Ok(())
    }
    fn PostNewItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR, _: &PCWSTR, _: u32, result: HRESULT, new: Ref<IShellItem>) -> Done {
        if result.is_ok()
            && let Some(new) = path_of(new)
        {
            self.0.steps.borrow_mut().push(Step { old: new.clone(), new: Some(new) });
        }
        Ok(())
    }
    fn UpdateProgress(&self, _: u32, _: u32) -> Done {
        Ok(())
    }
    fn ResetTimer(&self) -> Done {
        Ok(())
    }
    fn PauseTimer(&self) -> Done {
        Ok(())
    }
    fn ResumeTimer(&self) -> Done {
        Ok(())
    }
}

fn item(path: &Path) -> Result<IShellItem, String> {
    // SAFETY: the string outlives the call.
    unsafe { SHCreateItemFromParsingName(&HSTRING::from(path), None) }
        .map_err(|e: windows::core::Error| format!("{}: {}", folder_label(path), e.message()))
}

struct Operation {
    com: IFileOperation,
    report: Rc<Report>,
}

impl Operation {
    fn new(window: isize, flags: FILEOPERATION_FLAGS) -> Result<Self, String> {
        // Tests must never open a window and wait for an answer.
        let quiet = FOF_SILENT | FOF_NOERRORUI | FOF_NOCONFIRMATION;
        let flags = if cfg!(test) { flags | quiet } else { flags };
        let report = Rc::new(Report::default());
        // SAFETY: plain COM calls; the sink is kept alive by the operation.
        let com = unsafe {
            CoCreateInstance(&FileOperation, None, CLSCTX_ALL).and_then(|com: IFileOperation| {
                com.SetOperationFlags(flags)?;
                if window != 0 {
                    com.SetOwnerWindow(HWND(window as _))?;
                }
                com.Advise(&IFileOperationProgressSink::from(Sink(report.clone())))?;
                Ok(com)
            })
        };
        Ok(Self { com: com.map_err(|e| e.message())?, report })
    }

    /// Runs what was added. Returns the finished steps and whether it was cancelled.
    fn perform(self) -> Result<(Vec<Step>, bool), String> {
        // SAFETY: plain COM calls on a live object.
        let result = unsafe { self.com.PerformOperations() };
        let aborted = unsafe { self.com.GetAnyOperationsAborted() }.unwrap_or_default().as_bool();
        drop(self.com);
        let steps = self.report.steps.take();
        match result {
            Err(e) if !aborted && !self.report.refused.get() && !is_cancel(e.code()) && steps.is_empty() => {
                Err(e.message())
            }
            Err(_) => Ok((steps, true)),
            Ok(()) => Ok((steps, aborted)),
        }
    }
}

fn is_cancel(code: HRESULT) -> bool {
    const ERROR_CANCELLED: HRESULT = HRESULT(0x8007_04C7_u32 as i32);
    [E_ABORT, ERROR_CANCELLED, COPYENGINE_E_CANCELLED, COPYENGINE_E_USER_CANCELLED].contains(&code)
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(winfs::long_path(path)).is_ok()
}

fn count(n: usize) -> String {
    if n == 1 { "1 item".into() } else { format!("{} items", crate::views::format_count(n)) }
}

fn parents<'a>(paths: impl IntoIterator<Item = &'a PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    paths.into_iter().filter_map(|p| winfs::parent(p)).filter(|p| seen.insert(path_key(p))).collect()
}

static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// Waits until no job is running any more.
pub fn wait() {
    while RUNNING.load(Ordering::SeqCst) > 0 {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Counts a job as running until it is dropped, even if the job panics.
pub struct Running(());

impl Running {
    #[expect(clippy::new_without_default)]
    pub fn new() -> Self {
        RUNNING.fetch_add(1, Ordering::SeqCst);
        Self(())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Does the job. `window` owns the dialogs of Windows, 0 for none.
pub fn run(job: Job, window: isize) -> Result<Outcome, String> {
    let _ole = Ole::new();
    match job {
        Job::Paste { to } => {
            let number = clipboard::number();
            let (files, cut) = clipboard::get_files()?;
            let outcome = transfer(files, to, cut, window)?;
            if cut && !outcome.results.is_empty() && clipboard::number() == number {
                // Cut files can be pasted once, like in File Explorer.
                // SAFETY: OLE runs on this thread.
                let _ = unsafe { OleSetClipboard(None) };
            }
            Ok(outcome)
        }
        Job::Copy { files, to } => transfer(files, to, false, window),
        Job::Move { files, to } => transfer(files, to, true, window),
        Job::Delete { files, forever } => delete(files, forever, window),
        Job::Rename { file, name } => rename(&file, &name, window),
        Job::New { dir, kind } => create(&dir, kind, window),
        Job::Undo(undo) => take_back(undo, window),
    }
}

fn transfer(files: Vec<PathBuf>, to: PathBuf, moving: bool, window: isize) -> Result<Outcome, String> {
    let target = path_key(&to);
    let same_folder = |file: &PathBuf| winfs::parent(file).is_some_and(|dir| path_key(&dir) == target);
    let mut files = files;
    if moving {
        // Already there.
        files.retain(|file| !same_folder(file));
    }
    if files.is_empty() {
        return Ok(Outcome { text: "Nothing to move".into(), ..Default::default() });
    }
    let mut flags = FOF_ALLOWUNDO | FOF_NOCONFIRMMKDIR;
    if !moving && files.iter().all(same_folder) {
        // A copy next to the original gets a new name.
        flags |= FOF_RENAMEONCOLLISION;
    }
    // What is replaced or merged cannot be taken back by removing the copy.
    let there: HashSet<String> =
        files.iter().map(|f| to.join(folder_label(f))).filter(|p| exists(p)).map(|p| path_key(&p)).collect();
    let sources: HashMap<String, &PathBuf> = files.iter().map(|f| (path_key(f), f)).collect();

    let operation = Operation::new(window, flags)?;
    let items = clipboard::shell_items(&files)?;
    let folder = item(&to)?;
    // SAFETY: plain COM calls on live objects.
    unsafe {
        if moving { operation.com.MoveItems(&items, &folder) } else { operation.com.CopyItems(&items, &folder) }
    }
    .map_err(|e| e.message())?;
    let (steps, cancelled) = operation.perform()?;

    let mut results = Vec::new();
    let mut undo = Vec::new();
    for step in steps {
        // Files inside a copied folder are reported too.
        let (Some(&from), Some(new)) = (sources.get(&path_key(&step.old)), step.new) else { continue };
        if !there.contains(&path_key(&new)) {
            undo.push((new.clone(), from.clone()));
        }
        results.push(new);
    }
    let mut touched = vec![to];
    if moving {
        touched.extend(parents(&files));
    }
    let undo = match (undo.is_empty(), moving) {
        (true, _) => None,
        (_, true) => Some(Undo::PutBack(undo)),
        (_, false) => Some(Undo::Remove(undo.into_iter().map(|(new, _)| new).collect())),
    };
    let verb = if moving { "Moved" } else { "Copied" };
    let mut text = format!("{verb} {}", count(results.len()));
    if cancelled {
        text = if results.is_empty() { "Cancelled".into() } else { text + ", then stopped" };
    }
    Ok(Outcome { text, undo, touched, results, ask_forever: Vec::new() })
}

fn delete(files: Vec<PathBuf>, forever: bool, window: isize) -> Result<Outcome, String> {
    if !forever && files.iter().any(|f| no_bin(f).is_some()) {
        return Ok(Outcome { ask_forever: files, ..Default::default() });
    }
    let flags = if forever {
        // The user has answered this question already.
        FOF_NOCONFIRMATION
    } else {
        FOF_ALLOWUNDO | FOFX_RECYCLEONDELETE | FOF_WANTNUKEWARNING
    };
    let operation = Operation::new(window, flags)?;
    operation.report.must_recycle.set(!forever);
    let items = clipboard::shell_items(&files)?;
    // SAFETY: plain COM call on live objects.
    unsafe { operation.com.DeleteItems(&items) }.map_err(|e| e.message())?;
    let report = operation.report.clone();
    let (steps, cancelled) = operation.perform()?;

    let touched = parents(&files);
    let sources: HashSet<String> = files.iter().map(|f| path_key(f)).collect();
    let steps: Vec<Step> = steps.into_iter().filter(|s| sources.contains(&path_key(&s.old))).collect();
    let deleted = steps.len();
    let recycled: Vec<_> = steps.into_iter().filter_map(|s| Some((s.new?, s.old))).collect();
    let ask_forever = if report.refused.get() { files.into_iter().filter(|f| exists(f)).collect() } else { Vec::new() };
    let text = match (deleted, forever) {
        (0, _) if cancelled => "Nothing was deleted".into(),
        (n, true) => format!("Permanently deleted {}", count(n)),
        (n, false) => format!("Moved {} to the Recycle Bin", count(n)),
    };
    let undo = (!recycled.is_empty()).then_some(Undo::PutBack(recycled));
    Ok(Outcome { text, undo, touched, results: Vec::new(), ask_forever })
}

fn rename(file: &Path, name: &str, window: isize) -> Result<Outcome, String> {
    if let Some(problem) = name_problem(name) {
        return Err(problem.into());
    }
    let dir = winfs::parent(file).ok_or("This cannot be renamed")?;
    let target = dir.join(name);
    // A different case of the same name is fine.
    if path_key(&target) != path_key(file) && exists(&target) {
        return Err(format!("“{name}” already exists here"));
    }
    let operation = Operation::new(window, FOF_ALLOWUNDO)?;
    // SAFETY: plain COM call; the string outlives it.
    unsafe { operation.com.RenameItem(&item(file)?, &HSTRING::from(name), None) }.map_err(|e| e.message())?;
    let (steps, _) = operation.perform()?;
    let Some(new) = steps.into_iter().next().map(|s| s.new.unwrap_or(target)) else {
        return Ok(Outcome { text: "Not renamed".into(), ..Default::default() });
    };
    Ok(Outcome {
        text: format!("Renamed to {name}"),
        undo: Some(Undo::PutBack(vec![(new.clone(), file.to_path_buf())])),
        touched: vec![dir],
        results: vec![new],
        ask_forever: Vec::new(),
    })
}

/// IFileOperation cannot create folders with a longer path.
const LONGEST_FOR_WINDOWS: usize = 248;

fn create(dir: &Path, kind: NewKind, window: isize) -> Result<Outcome, String> {
    let (stem, ext, attributes) = match kind {
        NewKind::Folder => ("New folder", "", FILE_ATTRIBUTE_DIRECTORY),
        NewKind::Text => ("New Text Document", ".txt", FILE_ATTRIBUTE_NORMAL),
    };
    let name = (1..)
        .map(|n| if n == 1 { format!("{stem}{ext}") } else { format!("{stem} ({n}){ext}") })
        .find(|name| !exists(&dir.join(name)))
        .expect("endless");
    let path = dir.join(&name);
    let results: Vec<PathBuf> = if path.as_os_str().len() >= LONGEST_FOR_WINDOWS {
        let path = winfs::long_path(&path);
        match kind {
            NewKind::Folder => std::fs::create_dir(path),
            NewKind::Text => std::fs::File::create_new(path).map(drop),
        }
        .map_err(|e| e.to_string())?;
        vec![dir.join(&name)]
    } else {
        let operation = Operation::new(window, FOF_ALLOWUNDO | FOF_RENAMEONCOLLISION)?;
        // SAFETY: plain COM call; the strings outlive it.
        unsafe { operation.com.NewItem(&item(dir)?, attributes.0, &HSTRING::from(name), PCWSTR::null(), None) }
            .map_err(|e| e.message())?;
        let (steps, _) = operation.perform()?;
        steps.into_iter().filter_map(|s| s.new).collect()
    };
    let Some(new) = results.first() else {
        return Ok(Outcome { text: "Nothing was created".into(), ..Default::default() });
    };
    Ok(Outcome {
        text: format!("Created {}", folder_label(new)),
        undo: Some(Undo::Remove(results.clone())),
        touched: vec![dir.to_path_buf()],
        results,
        ask_forever: Vec::new(),
    })
}

fn take_back(undo: Undo, window: isize) -> Result<Outcome, String> {
    let moves = match undo {
        // To the Recycle Bin, in case something was added to them since.
        Undo::Remove(files) => {
            let files: Vec<PathBuf> = files.into_iter().filter(|f| exists(f)).collect();
            if files.is_empty() {
                return Err("There is nothing left to undo".into());
            }
            let outcome = delete(files, false, window)?;
            return Ok(Outcome { text: format!("Undone. {}", outcome.text), undo: None, ..outcome });
        }
        Undo::PutBack(moves) => moves,
    };
    let operation = Operation::new(window, FOF_ALLOWUNDO | FOF_NOCONFIRMMKDIR)?;
    let mut touched = parents(moves.iter().flat_map(|(now, was)| [now, was]));
    let mut any = false;
    for (now, was) in &moves {
        let (Ok(from), Some(dir)) = (item(now), winfs::parent(was)) else { continue };
        let name = HSTRING::from(folder_label(was));
        // SAFETY: plain COM calls; the strings outlive them.
        let added = unsafe {
            if winfs::parent(now).is_some_and(|d| path_key(&d) == path_key(&dir)) {
                operation.com.RenameItem(&from, &name, None)
            } else {
                match item(&dir) {
                    Ok(dir) => operation.com.MoveItem(&from, &dir, &name, None),
                    // The old folder is gone.
                    Err(_) => continue,
                }
            }
        };
        any |= added.is_ok();
    }
    if !any {
        return Err("There is nothing left to undo".into());
    }
    let (steps, _) = operation.perform()?;
    for (now, was) in &moves {
        if exists(was) && !exists(now) {
            forget_in_bin(now);
        }
    }
    touched.retain(|dir| !dir.to_string_lossy().to_lowercase().contains(r"\$recycle.bin"));
    let results: Vec<PathBuf> = moves.into_iter().map(|(_, was)| was).filter(|was| exists(was)).collect();
    let text = if steps.is_empty() { "Not undone".into() } else { format!("Undone. Put back {}", count(steps.len())) };
    Ok(Outcome { text, undo: None, touched, results, ask_forever: Vec::new() })
}

/// The bin keeps a note `$Iname` for each `$Rname`. Once the item has left, the
/// note is of no use to anyone.
fn forget_in_bin(item: &Path) {
    let name = folder_label(item);
    if let (Some(rest), Some(dir)) = (name.strip_prefix("$R"), winfs::parent(item))
        && dir.to_string_lossy().to_lowercase().contains(r"\$recycle.bin")
    {
        let _ = std::fs::remove_file(dir.join(format!("$I{rest}")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Always inside a new folder below the temp folder.
    struct Area(PathBuf);

    impl Area {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("fastfiles-ops-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("a").join("sub")).unwrap();
            std::fs::create_dir_all(dir.join("b")).unwrap();
            for (file, text) in [("a/one.txt", "1"), ("a/two é.txt", "2"), ("a/sub/deep.txt", "3")] {
                std::fs::write(dir.join(file), text).unwrap();
            }
            Self(dir)
        }

        fn at(&self, name: &str) -> PathBuf {
            self.0.join(name.replace('/', "\\"))
        }

        fn text(&self, name: &str) -> Option<String> {
            std::fs::read_to_string(self.at(name)).ok()
        }

        fn undo(&self, outcome: &Outcome) -> Outcome {
            run(Job::Undo(outcome.undo.clone().expect("no undo")), 0).unwrap()
        }
    }

    impl Drop for Area {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(winfs::long_path(&self.0));
        }
    }

    #[test]
    fn copy_and_undo() {
        let area = Area::new("copy");
        let files = vec![area.at("a/one.txt"), area.at("a/sub")];
        let done = run(Job::Copy { files, to: area.at("b") }, 0).unwrap();
        assert_eq!(area.text("b/sub/deep.txt").as_deref(), Some("3"));
        assert_eq!(done.text, "Copied 2 items");
        // Only what was asked for, not every file inside.
        assert_eq!(done.undo, Some(Undo::Remove(vec![area.at("b/one.txt"), area.at("b/sub")])));
        area.undo(&done);
        assert!(!area.at("b/one.txt").exists() && !area.at("b/sub").exists());
        assert_eq!(area.text("a/sub/deep.txt").as_deref(), Some("3"));

        // Next to the original it gets another name.
        let files = vec![area.at("a/one.txt")];
        let done = run(Job::Copy { files, to: area.at("a") }, 0).unwrap();
        assert_ne!(done.results, [area.at("a/one.txt")]);
        assert_eq!(std::fs::read_to_string(&done.results[0]).unwrap(), "1");
        area.undo(&done);
        assert_eq!(area.text("a/one.txt").as_deref(), Some("1"));
    }

    #[test]
    fn very_long_paths() {
        let area = Area::new("long");
        let dir = (0..8).fold(area.at("a"), |dir, n| dir.join(format!("{n} a folder with quite a long name indeed")));
        std::fs::create_dir_all(winfs::long_path(&dir)).unwrap();
        let (file, renamed) = (dir.join("a long name of a file.txt"), dir.join("another long name.txt"));
        assert!(file.as_os_str().len() > 350);
        std::fs::write(winfs::long_path(&file), "x").unwrap();

        let done = run(Job::Rename { file: file.clone(), name: "another long name.txt".into() }, 0).unwrap();
        assert_eq!(done.results, std::slice::from_ref(&renamed));
        area.undo(&done);
        assert!(exists(&file) && !exists(&renamed));

        let done = run(Job::Copy { files: vec![file.clone()], to: area.at("b") }, 0).unwrap();
        assert_eq!((done.text.as_str(), done.results.len()), ("Copied 1 item", 1));
        area.undo(&done);
        assert!(exists(&file) && !area.at("b/a long name of a file.txt").exists());

        let done = run(Job::Move { files: vec![file.clone()], to: area.at("b") }, 0).unwrap();
        assert!(!exists(&file));
        area.undo(&done);
        assert!(exists(&file));

        let done = run(Job::Delete { files: vec![file.clone()], forever: false }, 0).unwrap();
        assert_eq!((done.text.as_str(), exists(&file)), ("Moved 1 item to the Recycle Bin", false));
        area.undo(&done);
        assert!(exists(&file));

        for kind in [NewKind::Folder, NewKind::Text] {
            let done = run(Job::New { dir: dir.clone(), kind }, 0).unwrap();
            assert!(exists(&done.results[0]));
            area.undo(&done);
            assert!(!exists(&done.results[0]));
        }
    }

    #[test]
    fn undo_never_removes_what_was_there_before() {
        let area = Area::new("merge");
        std::fs::create_dir_all(area.at("b/sub")).unwrap();
        std::fs::write(area.at("b/sub/mine.txt"), "keep").unwrap();
        // In tests all questions are answered with yes, so the folders merge.
        let files = vec![area.at("a/sub"), area.at("a/one.txt")];
        let done = run(Job::Copy { files, to: area.at("b") }, 0).unwrap();
        assert_eq!(area.text("b/sub/deep.txt").as_deref(), Some("3"));
        assert_eq!(done.undo, Some(Undo::Remove(vec![area.at("b/one.txt")])));
        area.undo(&done);
        assert_eq!(area.text("b/sub/mine.txt").as_deref(), Some("keep"));
    }

    #[test]
    fn move_rename_new_and_undo() {
        let area = Area::new("move");
        let files = vec![area.at("a/two é.txt"), area.at("a/sub")];
        let done = run(Job::Move { files, to: area.at("b") }, 0).unwrap();
        assert!(area.at("b/two é.txt").exists() && !area.at("a/sub").exists());
        area.undo(&done);
        assert!(area.at("a/two é.txt").exists() && !area.at("b/two é.txt").exists());
        assert_eq!(area.text("a/sub/deep.txt").as_deref(), Some("3"));

        let rename = |from: &str, name: &str| run(Job::Rename { file: area.at(from), name: name.into() }, 0);
        let done = rename("a/one.txt", "ONE.md").unwrap();
        assert_eq!((area.text("a/ONE.md").as_deref(), done.results), (Some("1"), vec![area.at("a/ONE.md")]));
        assert!(rename("a/ONE.md", "two é.txt").unwrap_err().contains("already exists"));
        assert!(rename("a/ONE.md", "x/y").is_err());
        assert_eq!(area.text("a/two é.txt").as_deref(), Some("2"));
        run(Job::Undo(done.undo.unwrap()), 0).unwrap();
        assert_eq!(area.text("a/one.txt").as_deref(), Some("1"));

        let new = |kind| run(Job::New { dir: area.at("b"), kind }, 0).unwrap();
        assert_eq!(new(NewKind::Folder).results, [area.at("b/New folder")]);
        let second = new(NewKind::Folder);
        assert_eq!(second.results, [area.at("b/New folder (2)")]);
        assert_eq!(new(NewKind::Text).results, [area.at("b/New Text Document.txt")]);
        area.undo(&second);
        assert!(!area.at("b/New folder (2)").exists() && area.at("b/New folder").exists());
    }

    #[test]
    fn delete_goes_to_the_bin_and_back() {
        let area = Area::new("bin");
        let files = vec![area.at("a/one.txt"), area.at("a/sub")];
        let done = run(Job::Delete { files, forever: false }, 0).unwrap();
        assert!(!area.at("a/one.txt").exists() && !area.at("a/sub").exists());
        assert_eq!(done.text, "Moved 2 items to the Recycle Bin");
        let Some(Undo::PutBack(moves)) = &done.undo else { panic!("{done:?}") };
        let bin = |p: &Path| p.to_string_lossy().to_lowercase().contains(r"\$recycle.bin\");
        assert!(moves.iter().all(|(now, _)| bin(now) && exists(now)), "{moves:?}");
        let notes: Vec<PathBuf> =
            moves.iter().map(|(now, _)| PathBuf::from(now.to_string_lossy().replace("\\$R", "\\$I").replace("\\$Iecycle", "\\$Recycle"))).collect();
        area.undo(&done);
        assert_eq!(area.text("a/one.txt").as_deref(), Some("1"));
        assert_eq!(area.text("a/sub/deep.txt").as_deref(), Some("3"));
        assert!(notes.iter().all(|n| !exists(n)), "left in the bin: {notes:?}");
    }

    #[test]
    fn forever_only_when_asked() {
        let area = Area::new("forever");
        let file = area.at("a/one.txt");
        // The same file through the network: no Recycle Bin there.
        let text = file.to_string_lossy();
        let share = PathBuf::from(format!(r"\\localhost\{}$\{}", &text[..1], &text[3..]));
        let done = run(Job::Delete { files: vec![share.clone()], forever: false }, 0).unwrap();
        assert_eq!(done.ask_forever, [share]);
        assert!(file.exists() && done.undo.is_none());

        let done = run(Job::Delete { files: vec![file.clone()], forever: true }, 0).unwrap();
        assert!(!file.exists() && done.undo.is_none());
        assert_eq!(done.text, "Permanently deleted 1 item");
    }

    #[test]
    fn bins_and_names() {
        assert_eq!(no_bin(Path::new(r"\\nas\media\x")), Some(NoBin::Network));
        assert_eq!(no_bin(Path::new(r"\\wsl.localhost\Ubuntu\x")), Some(NoBin::Linux));
        assert_eq!(no_bin(&std::env::temp_dir()), None);
        for good in ["a", "a.txt", ".gitignore", "com10", "New folder (2)", "é"] {
            assert_eq!(name_problem(good), None, "{good}");
        }
        for bad in ["", "  ", "a/b", "a:b", "a?", "a.", "a ", "CON", "nul.txt", "Com1"] {
            assert!(name_problem(bad).is_some(), "{bad}");
        }
    }
}
