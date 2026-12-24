//! Copying files the way File Explorer does: the clipboard holds the files
//! themselves, and for a single image also the picture.
//!
//! Everything here can block (a file on a sleeping NAS), so call it from a
//! background thread.

use std::path::{Path, PathBuf};
use std::time::Duration;

use image::{DynamicImage, ImageEncoder};
use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::System::Com::{
    DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows::Win32::System::DataExchange::{
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, RegisterClipboardFormatW,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{
    CF_DIB, CF_HDROP, OleFlushClipboard, OleGetClipboard, OleInitialize, OleSetClipboard,
    OleUninitialize, ReleaseStgMedium,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    BHID_DataObject, ILFree, IShellItemArray, SHCreateShellItemArrayFromDataObject,
    SHCreateShellItemArrayFromIDLists, SHParseDisplayName, SIGDN_FILESYSPATH,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::{places, thumbs};

/// Bigger pictures are copied as a file only.
const MAX_PICTURE_PIXELS: u64 = 80_000_000;
const DROP_COPY: u32 = 1;
const DROP_MOVE: u32 = 2;
const DROP_LINK: u32 = 4;

/// OLE for the current thread, which the clipboard and drag and drop need.
pub struct Ole(bool);

impl Ole {
    pub fn new() -> Self {
        // SAFETY: balanced by OleUninitialize in Drop, on the same thread.
        Self(unsafe { OleInitialize(None) }.is_ok())
    }
}

impl Default for Ole {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Ole {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: matches the successful OleInitialize in `new`.
            unsafe { OleUninitialize() };
        }
    }
}

struct IdList(*mut ITEMIDLIST);

impl Drop for IdList {
    fn drop(&mut self) {
        // SAFETY: allocated by SHParseDisplayName and freed once.
        unsafe { ILFree(Some(self.0)) };
    }
}

/// The shell's own list of these files, as every shell function wants it.
pub fn shell_items(paths: &[PathBuf]) -> Result<IShellItemArray, String> {
    let mut lists = Vec::with_capacity(paths.len());
    for path in paths {
        let mut list = std::ptr::null_mut();
        // SAFETY: valid string and output pointer.
        unsafe { SHParseDisplayName(&HSTRING::from(path.as_path()), None, &mut list, 0, None) }
            .map_err(|e| format!("{}: {}", crate::tab::folder_label(path), e.message()))?;
        lists.push(IdList(list));
    }
    let raw: Vec<*const ITEMIDLIST> = lists.iter().map(|list| list.0.cast_const()).collect();
    // SAFETY: the lists stay alive until after the call, which copies them.
    unsafe { SHCreateShellItemArrayFromIDLists(&raw) }.map_err(|e| e.message())
}

/// The paths behind shell items. Things that are not files are left out.
pub fn paths_of(items: &IShellItemArray) -> Vec<PathBuf> {
    // SAFETY: plain COM calls on a live object.
    let count = unsafe { items.GetCount() }.unwrap_or(0);
    (0..count)
        .filter_map(|i| unsafe { items.GetItemAt(i) }.ok())
        .filter_map(|item| places::name(&item, SIGDN_FILESYSPATH))
        .map(PathBuf::from)
        .collect()
}

fn format_of(cf: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: cf,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

fn registered(name: PCWSTR) -> u16 {
    // SAFETY: a valid static string.
    unsafe { RegisterClipboardFormatW(name) as u16 }
}

fn set_bytes(data: &IDataObject, cf: u16, bytes: &[u8]) -> windows::core::Result<()> {
    // SAFETY: the block has the size of `bytes`; with `true` the data object
    // takes ownership of it.
    unsafe {
        let block = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        let to = GlobalLock(block).cast::<u8>();
        if to.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), to, bytes.len());
        let _ = GlobalUnlock(block);
        let medium = STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: block },
            pUnkForRelease: std::mem::ManuallyDrop::new(None),
        };
        data.SetData(&format_of(cf), &medium, true)
    }
}

fn get_bytes(data: &IDataObject, cf: u16) -> Option<Vec<u8>> {
    // SAFETY: the block is only read while locked, within its size, and released once.
    unsafe {
        let mut medium = data.GetData(&format_of(cf)).ok()?;
        let block: HGLOBAL = medium.u.hGlobal;
        let from = GlobalLock(block).cast::<u8>();
        let bytes = (!from.is_null()).then(|| std::slice::from_raw_parts(from, GlobalSize(block)).to_vec());
        let _ = GlobalUnlock(block);
        ReleaseStgMedium(&mut medium);
        bytes
    }
}

fn drop_effect() -> u16 {
    registered(w!("Preferred DropEffect"))
}

/// The files as the shell offers them: CF_HDROP and its other file formats.
/// No text, so nothing ever pastes the path.
pub fn files_object(paths: &[PathBuf]) -> Result<IDataObject, String> {
    let items = shell_items(paths)?;
    // SAFETY: plain COM call on a live object.
    unsafe { items.BindToHandler(None, &BHID_DataObject) }.map_err(|e| e.message())
}

/// The paths in a CF_HDROP. Does not touch the disk.
pub fn dropped_files(data: &IDataObject) -> Vec<PathBuf> {
    get_bytes(data, CF_HDROP.0).map(|bytes| parse_drop(&bytes)).unwrap_or_default()
}

/// A header (its size first, "wide" at byte 16), and then names that end with a
/// zero each. An empty name ends the list.
fn parse_drop(bytes: &[u8]) -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let number = |at: usize| bytes.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
    let (Some(start), Some(1..)) = (number(0), number(16)) else { return Vec::new() };
    let text = bytes.get(start as usize..).unwrap_or_default();
    let units: Vec<u16> = text.as_chunks().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
    units
        .split(|&unit| unit == 0)
        .take_while(|name| !name.is_empty())
        .map(|name| std::ffi::OsString::from_wide(name).into())
        .collect()
}

fn data_object(paths: &[PathBuf], cut: bool) -> Result<IDataObject, String> {
    let data = files_object(paths)?;
    let effect = if cut { DROP_MOVE } else { DROP_COPY | DROP_LINK };
    set_bytes(&data, drop_effect(), &effect.to_le_bytes()).map_err(|e| e.message())?;
    Ok(data)
}

struct Picture {
    png: Vec<u8>,
    dib: Vec<u8>,
}

fn picture_of(path: &Path) -> Option<Picture> {
    let ext = path.extension()?.to_string_lossy().to_lowercase();
    if !thumbs::can_decode(&ext) || thumbs::pixel_count(path)? > MAX_PICTURE_PIXELS {
        return None;
    }
    let image = thumbs::read_image(path, None)?;
    let png = match ext.as_str() {
        // Already one. This also keeps every detail of it.
        "png" => std::fs::read(crate::winfs::long_path(path)).ok()?,
        _ => encode_png(&image)?,
    };
    Some(Picture { png, dib: encode_dib(&image) })
}

fn encode_png(image: &DynamicImage) -> Option<Vec<u8>> {
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let rgba = image.to_rgba8();
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Adaptive)
        .write_image(rgba.as_raw(), rgba.width(), rgba.height(), image::ExtendedColorType::Rgba8)
        .ok()?;
    Some(out)
}

/// A bitmap for older programs. It cannot be transparent, so that becomes white.
fn encode_dib(image: &DynamicImage) -> Vec<u8> {
    let rgba = image.to_rgba8();
    let (width, height) = (rgba.width() as usize, rgba.height() as usize);
    let stride = (width * 3).next_multiple_of(4);
    let mut out = Vec::with_capacity(40 + stride * height);
    out.extend(40u32.to_le_bytes());
    out.extend((width as i32).to_le_bytes());
    out.extend((height as i32).to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(24u16.to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out.extend(((stride * height) as u32).to_le_bytes());
    out.extend([0; 16]);
    // The first row is the bottom one, and blue comes first.
    for row in rgba.as_raw().chunks_exact(width * 4).rev() {
        for &[r, g, b, a] in row.as_chunks::<4>().0 {
            let on_white = |c: u8| ((c as u32 * a as u32 + 255 * (255 - a as u32) + 127) / 255) as u8;
            out.extend([on_white(b), on_white(g), on_white(r)]);
        }
        out.resize(out.len().next_multiple_of(4), 0);
    }
    out
}

/// Changes whenever any program changes the clipboard.
pub fn number() -> u32 {
    // SAFETY: no parameters.
    unsafe { GetClipboardSequenceNumber() }
}

/// Whether there are files to paste. Quick enough to ask while drawing.
pub fn has_files() -> bool {
    // SAFETY: no pointers.
    unsafe { IsClipboardFormatAvailable(CF_HDROP.0 as u32) }.is_ok()
}

/// Puts the data on the clipboard and leaves it there when FastFiles closes.
fn place(data: &IDataObject) -> Result<u32, String> {
    let mut tries = 0;
    loop {
        // SAFETY: OLE runs on this thread and the object is alive.
        match unsafe { OleSetClipboard(data).and_then(|()| OleFlushClipboard()) } {
            Ok(()) => return Ok(number()),
            // Another program has the clipboard open for a moment.
            Err(_) if tries < 20 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => return Err(error.message()),
        }
    }
}

/// Copies or cuts files. Returns the clipboard number of the result.
pub fn put_files(paths: &[PathBuf], cut: bool, cloud_only: bool) -> Result<u32, String> {
    let _ole = Ole::new();
    let data = data_object(paths, cut)?;
    // The files first, since decoding a big picture takes a moment.
    let placed = place(&data)?;
    if let ([path], false, false) = (paths, cut, cloud_only)
        && let Some(picture) = picture_of(path)
        // Something newer on the clipboard must stay.
        && number() == placed
    {
        add_picture(&data, &picture).map_err(|e| e.message())?;
        return place(&data);
    }
    Ok(placed)
}

fn add_picture(data: &IDataObject, picture: &Picture) -> windows::core::Result<()> {
    set_bytes(data, registered(w!("PNG")), &picture.png)?;
    set_bytes(data, CF_DIB.0, &picture.dib)
}

/// The files on the clipboard, and whether they were cut.
pub fn get_files() -> Result<(Vec<PathBuf>, bool), String> {
    // SAFETY: OLE runs on this thread (see the callers).
    let data = unsafe { OleGetClipboard() }.map_err(|e| e.message())?;
    // SAFETY: the object is alive.
    let items: IShellItemArray = unsafe { SHCreateShellItemArrayFromDataObject(&data) }
        .map_err(|_| "There are no files on the clipboard".to_owned())?;
    let effect = get_bytes(&data, drop_effect())
        .and_then(|b| Some(u32::from_le_bytes(*b.first_chunk()?)))
        .unwrap_or(DROP_COPY);
    Ok((paths_of(&items), effect & (DROP_MOVE | DROP_COPY) == DROP_MOVE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Ole::{CF_TEXT, CF_UNICODETEXT};

    fn offers(data: &IDataObject, cf: u16) -> bool {
        let answer = unsafe { data.QueryGetData(&format_of(cf)) };
        // "No" is S_FALSE, which also counts as a success.
        answer == windows::Win32::Foundation::S_OK
    }

    /// Checks the data itself. The real clipboard belongs to the user of this PC.
    #[test]
    fn files_and_picture_but_no_text() {
        let dir = std::env::temp_dir().join(format!("fastfiles-clip-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let (photo, other) = (dir.join("photo é.jpg"), dir.join("sub").join("other.txt"));
        image::RgbImage::from_pixel(7, 3, image::Rgb([200, 40, 10])).save(&photo).unwrap();
        std::fs::write(&other, "x").unwrap();

        let _ole = Ole::new();
        // Files from two folders, like in the Gallery.
        let paths = [photo.clone(), other];
        let data = data_object(&paths, true).unwrap();
        assert!(offers(&data, CF_HDROP.0));
        assert!(!offers(&data, CF_UNICODETEXT.0) && !offers(&data, CF_TEXT.0));
        assert_eq!(get_bytes(&data, drop_effect()).unwrap()[..4], [2, 0, 0, 0]);
        let items: IShellItemArray = unsafe { SHCreateShellItemArrayFromDataObject(&data) }.unwrap();
        assert_eq!(paths_of(&items), paths);

        let data = data_object(&paths[..1], false).unwrap();
        add_picture(&data, &picture_of(&photo).unwrap()).unwrap();
        assert!(offers(&data, CF_HDROP.0) && offers(&data, CF_DIB.0));
        assert!(!offers(&data, CF_UNICODETEXT.0));
        let png = get_bytes(&data, registered(w!("PNG"))).unwrap();
        let png = image::load_from_memory(&png).unwrap().to_rgb8();
        assert_eq!((png.width(), png.height()), (7, 3));
        let dib = get_bytes(&data, CF_DIB.0).unwrap();
        assert!(dib.len() >= 40 + 24 * 3);
        let (b, r) = (dib[40], dib[42]);
        assert!(r > 180 && b < 40, "blue {b}, red {r}");

        assert!(data_object(&[dir.join("gone.txt")], false).is_err());
        assert!(picture_of(&paths[1]).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn transparent_becomes_white() {
        let clear = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(1, 1, image::Rgba([0, 0, 0, 0])));
        assert_eq!(encode_dib(&clear)[40..43], [255, 255, 255]);
    }
}
