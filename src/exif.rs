//! What cameras store in their files: when a photo was taken, which way up it is,
//! and the finished pictures inside RAW files.
//!
//! Only headers are read, and nothing in them is trusted: any file can be damaged.

use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use eframe::egui::ColorImage;
use image::metadata::Orientation;
use image::{DynamicImage, ImageFormat, ImageReader};

use crate::{dates, thumbs, winfs};

/// RAW files from which a preview can be taken.
pub fn is_raw(ext_lower: &str) -> bool {
    matches!(
        ext_lower,
        "cr2" | "cr3" | "nef" | "nrw" | "arw" | "srw" | "pef" | "dng" | "orf" | "rw2" | "raf"
    )
}

/// Bigger than the full-size JPEG of any camera.
const MAX_JPEG: u64 = 64 << 20;
/// Metadata sits near the start of the formats that have to be searched.
const SEARCH: u64 = 1 << 20;

#[derive(Default, Debug)]
struct Found {
    orientation: Option<u16>,
    /// "2024:05:31 12:34:56", in the local time of the camera.
    taken: Option<String>,
    digitized: Option<String>,
    /// JPEGs inside: where they start in the file, and how long they are.
    pictures: Vec<(u64, u64)>,
}

impl Found {
    /// In the time format of Windows.
    fn time(&self) -> Option<u64> {
        [&self.taken, &self.digitized].into_iter().flatten().find_map(|text| parse_time(text))
    }
}

fn parse_time(text: &str) -> Option<u64> {
    let mut parts = text.split([':', ' ', '-', 'T']).map(|part| part.get(..2.max(part.len().min(4))));
    let mut next = || parts.next()??.trim().parse::<u16>().ok();
    let (year, month, day) = (next()?, next()?, next()?);
    let (hour, minute, second) = (next().unwrap_or(0), next().unwrap_or(0), next().unwrap_or(0));
    let valid = (1900..2200).contains(&year) && (1..=12).contains(&month) && (1..=31).contains(&day);
    valid.then(|| dates::from_local(year, month, day, hour, minute, second)).filter(|&time| time != 0)
}

trait Source: Read + Seek {}
impl<T: Read + Seek> Source for T {}

fn read_at(from: &mut dyn Source, at: u64, length: usize) -> Option<Vec<u8>> {
    from.seek(SeekFrom::Start(at)).ok()?;
    let mut out = vec![0; length];
    from.read_exact(&mut out).ok()?;
    Some(out)
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// The structure of TIFF files, which EXIF and most RAW formats share.
struct Tiff<'a> {
    from: &'a mut dyn Source,
    /// Where it starts in the file. Its positions count from here.
    base: u64,
    little: bool,
}

struct Entry {
    tag: u16,
    kind: u16,
    count: u32,
    value: [u8; 4],
}

impl<'a> Tiff<'a> {
    /// Also returns where the first directory is.
    fn open(from: &'a mut dyn Source, base: u64) -> Option<(Self, u32)> {
        let head = read_at(from, base, 8)?;
        let little = match &head[..2] {
            b"II" => true,
            b"MM" => false,
            _ => return None,
        };
        let tiff = Self { from, base, little };
        // 42 for TIFF. Olympus and Panasonic have their own numbers.
        let known = matches!(tiff.u16(&head[2..]), 42 | 0x4F52 | 0x5352 | 0x55);
        let first = tiff.u32(&head[4..]);
        known.then_some((tiff, first))
    }

    fn u16(&self, bytes: &[u8]) -> u16 {
        let bytes = [bytes[0], bytes[1]];
        if self.little { u16::from_le_bytes(bytes) } else { u16::from_be_bytes(bytes) }
    }

    fn u32(&self, bytes: &[u8]) -> u32 {
        let bytes = [bytes[0], bytes[1], bytes[2], bytes[3]];
        if self.little { u32::from_le_bytes(bytes) } else { u32::from_be_bytes(bytes) }
    }

    fn directory(&mut self, at: u32) -> Option<(Vec<Entry>, u32)> {
        let start = self.base + u64::from(at);
        let count = read_at(self.from, start, 2).map(|b| self.u16(&b))?;
        if count == 0 || count > 2000 {
            return None;
        }
        let bytes = read_at(self.from, start + 2, count as usize * 12)?;
        let entry = |b: &[u8]| Entry {
            tag: self.u16(b),
            kind: self.u16(&b[2..]),
            count: self.u32(&b[4..]),
            value: [b[8], b[9], b[10], b[11]],
        };
        let entries = bytes.chunks(12).map(entry).collect();
        let next = read_at(self.from, start + 2 + u64::from(count) * 12, 4).map_or(0, |b| self.u32(&b));
        Some((entries, next))
    }

    /// The bytes of a value, which is stored elsewhere if it is longer than four.
    fn bytes(&mut self, entry: &Entry, most: usize) -> Option<Vec<u8>> {
        let size = match entry.kind {
            1 | 2 | 6 | 7 => 1,
            3 | 8 => 2,
            4 | 9 | 13 => 4,
            _ => return None,
        };
        let length = (entry.count as usize).checked_mul(size)?.min(most);
        if length <= 4 && entry.count as usize * size <= 4 {
            return Some(entry.value[..length].to_vec());
        }
        let at = self.base + u64::from(self.u32(&entry.value));
        read_at(self.from, at, length)
    }

    fn numbers(&mut self, entry: &Entry) -> Vec<u32> {
        let bytes = self.bytes(entry, 256).unwrap_or_default();
        match entry.kind {
            3 => bytes.as_chunks::<2>().0.iter().map(|b| u32::from(self.u16(b))).collect(),
            4 | 13 => bytes.as_chunks::<4>().0.iter().map(|b| self.u32(b)).collect(),
            _ => Vec::new(),
        }
    }

    fn number(&mut self, entry: &Entry) -> Option<u32> {
        self.numbers(entry).first().copied()
    }

    fn text(&mut self, entry: &Entry) -> Option<String> {
        let bytes = self.bytes(entry, 40)?;
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        Some(String::from_utf8_lossy(&bytes[..end]).into_owned())
    }

    /// Looks through all directories, starting with this one.
    fn search(&mut self, first: u32, found: &mut Found) {
        let mut waiting = vec![first];
        let mut seen = Vec::new();
        while let Some(at) = waiting.pop() {
            if at == 0 || seen.contains(&at) || seen.len() > 40 {
                continue;
            }
            seen.push(at);
            let Some((entries, next)) = self.directory(at) else { continue };
            waiting.push(next);
            let mut jpeg = (None, None);
            let mut strip = (None, None);
            let (mut compression, mut sensor_data) = (0, false);
            for entry in &entries {
                match entry.tag {
                    0x0112 if found.orientation.is_none() => {
                        found.orientation = self.number(entry).map(|n| n as u16);
                    }
                    0x9003 => found.taken = found.taken.take().or_else(|| self.text(entry)),
                    0x9004 => found.digitized = found.digitized.take().or_else(|| self.text(entry)),
                    // More directories: smaller versions, and the EXIF data.
                    0x014A | 0x8769 => waiting.extend(self.numbers(entry)),
                    0x0103 => compression = self.number(entry).unwrap_or(0),
                    // The colour filter of the sensor, or raw values: not a picture yet.
                    0x0106 => sensor_data = matches!(self.number(entry), Some(32803 | 34892)),
                    0x0201 => jpeg.0 = self.number(entry),
                    0x0202 => jpeg.1 = self.number(entry),
                    0x0111 if entry.count == 1 => strip.0 = self.number(entry),
                    0x0117 if entry.count == 1 => strip.1 = self.number(entry),
                    // Panasonic keeps the whole JPEG in one value.
                    0x002E if entry.kind == 7 && entry.count > 1000 => {
                        let at = self.u32(&entry.value);
                        found.pictures.push((self.base + u64::from(at), entry.count.into()));
                    }
                    _ => {}
                }
            }
            let strip = strip.0.zip(strip.1).filter(|_| matches!(compression, 6 | 7) && !sensor_data);
            for (at, length) in [jpeg.0.zip(jpeg.1), strip].into_iter().flatten() {
                found.pictures.push((self.base + u64::from(at), length.into()));
            }
        }
    }
}

fn read_tiff(from: &mut dyn Source, base: u64, found: &mut Found) {
    if let Some((mut tiff, first)) = Tiff::open(from, base) {
        tiff.search(first, found);
    }
}

/// EXIF data comes before the picture itself, in a segment of its own.
fn read_jpeg(from: &mut dyn Source, base: u64, found: &mut Found) {
    let mut at = base + 2;
    for _ in 0..64 {
        let Some(head) = read_at(from, at, 10) else { return };
        // The picture starts, or this is no JPEG.
        if head[0] != 0xFF || head[1] == 0xDA {
            return;
        }
        if head[1] == 0xE1 && &head[4..10] == b"Exif\0\0" {
            return read_tiff(from, at + 10, found);
        }
        at += 2 + u64::from(u16::from_be_bytes([head[2], head[3]]));
    }
}

/// The boxes of MP4, HEIC and Canon's CR3: name, where the contents are, how long.
fn boxes(from: &mut dyn Source, start: u64, end: u64) -> Vec<([u8; 4], u64, u64)> {
    let mut out = Vec::new();
    let mut at = start;
    while at + 8 <= end && out.len() < 200 {
        let Some(head) = read_at(from, at, 8) else { break };
        let mut length = u64::from(be32(&head, 0).unwrap());
        let mut skip = 8;
        if length == 1 {
            // The real length follows.
            let Some(long) = read_at(from, at + 8, 8) else { break };
            length = u64::from_be_bytes(long.try_into().unwrap());
            skip = 16;
        } else if length == 0 {
            length = end - at;
        }
        if length < skip || length > end - at {
            break;
        }
        out.push(([head[4], head[5], head[6], head[7]], at + skip, length - skip));
        at += length;
    }
    out
}

fn inside(from: &mut dyn Source, outer: &[([u8; 4], u64, u64)], name: &[u8; 4]) -> Vec<([u8; 4], u64, u64)> {
    match outer.iter().find(|b| b.0 == *name) {
        Some(&(_, at, length)) => boxes(from, at, at + length),
        None => Vec::new(),
    }
}

/// When a video was recorded, which it keeps in seconds since 1904.
fn read_video(from: &mut dyn Source, length: u64) -> Option<u64> {
    const FROM_1601_TO_1904: u64 = 9_561_628_800;
    let top = boxes(from, 0, length);
    let movie = inside(from, &top, b"moov");
    let &(_, at, _) = movie.iter().find(|b| b.0 == *b"mvhd")?;
    let head = read_at(from, at, 12)?;
    let seconds = match head[0] {
        1 => u64::from_be_bytes(head[4..12].try_into().unwrap()),
        _ => be32(&head, 4)?.into(),
    };
    // Many programs write zero, or seconds since 1970.
    const YEAR_1990: u64 = 86 * 31_557_600;
    (seconds > YEAR_1990 && seconds < 3 * YEAR_1990).then(|| (seconds + FROM_1601_TO_1904) * 10_000_000)
}

/// Canon CR3: the metadata as small TIFF files, and a JPEG next to them.
fn read_cr3(from: &mut dyn Source, length: u64, found: &mut Found) {
    let top = boxes(from, 0, length);
    let movie = inside(from, &top, b"moov");
    // A box named "uuid" starts with the 16 bytes that say what it is.
    let canon: Vec<_> = movie.iter().filter(|b| b.0 == *b"uuid" && b.2 > 16).copied().collect();
    for (_, at, size) in canon {
        for (name, at, _) in boxes(from, at + 16, at + size) {
            if matches!(&name, b"CMT1" | b"CMT2") {
                read_tiff(from, at, found);
            }
        }
    }
    for (_, at, size) in top.into_iter().filter(|b| b.0 == *b"uuid" && b.2 > 24) {
        for (name, at, size) in boxes(from, at + 24, at + size) {
            if &name == b"PRVW"
                && size > 16
                && let Some(jpeg) = read_at(from, at + 12, 4).and_then(|b| be32(&b, 0))
            {
                found.pictures.push((at + 16, u64::from(jpeg).min(size - 16)));
            }
        }
    }
}

/// Finds EXIF data by its first bytes.
fn read_by_search(from: &mut dyn Source, found: &mut Found) {
    let mut bytes = Vec::new();
    if from.seek(SeekFrom::Start(0)).is_err() || from.take(SEARCH).read_to_end(&mut bytes).is_err() {
        return;
    }
    let start = |mark: &[u8]| bytes.windows(mark.len()).position(|w| w == mark);
    if let Some(at) = start(b"Exif\0\0MM\0*").or_else(|| start(b"Exif\0\0II*\0")) {
        read_tiff(from, at as u64 + 6, found);
    }
}

/// PNG and WebP: a list of chunks, one of them with the EXIF data.
fn read_chunks(from: &mut dyn Source, png: bool, found: &mut Found) {
    let mut at = if png { 8 } else { 12 };
    for _ in 0..10_000 {
        let Some(head) = read_at(from, at, 8) else { return };
        let (length, name) = if png {
            (be32(&head, 0).unwrap(), &head[4..8])
        } else {
            let length = u32::from_le_bytes(head[4..8].try_into().unwrap());
            (length.next_multiple_of(2), &head[..4])
        };
        match name {
            b"eXIf" => return read_tiff(from, at + 8, found),
            b"EXIF" => {
                let start = read_at(from, at + 8, 6).unwrap_or_default();
                let skip = if start == b"Exif\0\0" { 6 } else { 0 };
                return read_tiff(from, at + 8 + skip, found);
            }
            _ => at += 8 + u64::from(length) + if png { 4 } else { 0 },
        }
    }
}

fn read(from: &mut dyn Source, length: u64) -> Found {
    let mut found = Found::default();
    let Some(head) = read_at(from, 0, 12) else { return found };
    match &head[..] {
        [0xFF, 0xD8, ..] => read_jpeg(from, 0, &mut found),
        [0x89, b'P', b'N', b'G', ..] => read_chunks(from, true, &mut found),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P'] => read_chunks(from, false, &mut found),
        [b'I', b'I', ..] | [b'M', b'M', ..] => read_tiff(from, 0, &mut found),
        [b'F', b'U', b'J', b'I', b'F', b'I', b'L', b'M', ..] => {
            // Two numbers in the header point to the JPEG, which has the rest.
            if let Some(at) = read_at(from, 84, 8) {
                let (at, length) = (be32(&at, 0).unwrap().into(), be32(&at, 4).unwrap().into());
                read_jpeg(from, at, &mut found);
                found.pictures = vec![(at, length)];
            }
        }
        [_, _, _, _, b'f', b't', b'y', b'p', b'c', b'r', b'x', b' '] => read_cr3(from, length, &mut found),
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => read_by_search(from, &mut found),
        _ => {}
    }
    found
}

fn open(path: &Path) -> Option<(BufReader<File>, u64)> {
    let file = File::open(winfs::long_path(path)).ok()?;
    let length = file.metadata().ok()?.len();
    Some((BufReader::new(file), length))
}

/// When a photo or video was taken, if the file says so.
pub fn taken(path: &Path) -> Option<u64> {
    let ext = path.extension()?.to_string_lossy().to_lowercase();
    let (mut file, length) = open(path)?;
    match ext.as_str() {
        "mp4" | "mov" | "m4v" | "3gp" => read_video(&mut file, length),
        _ => read(&mut file, length).time(),
    }
}

/// The picture that the camera made of a RAW file.
pub fn preview(path: &Path) -> Option<ColorImage> {
    let (mut file, length) = open(path)?;
    let mut found = read(&mut file, length);
    found.pictures.retain(|&(at, size)| size > 100 && size <= MAX_JPEG && at < length);
    found.pictures.sort_by_key(|p| p.1);
    // The smallest one that is large enough is the quickest.
    let mut best: Option<(u32, Vec<u8>)> = None;
    for (at, size) in found.pictures {
        let Some(bytes) = read_at(&mut file, at, size.min(length - at) as usize) else { continue };
        let reader = ImageReader::with_format(Cursor::new(&bytes), ImageFormat::Jpeg);
        let Ok((width, height)) = reader.into_dimensions() else { continue };
        let side = width.max(height);
        if best.as_ref().is_none_or(|(known, _)| side > *known) {
            best = Some((side, bytes));
        }
        if side >= thumbs::MAX_SIDE {
            break;
        }
    }
    let image = image::load_from_memory_with_format(&best?.1, ImageFormat::Jpeg).ok()?;
    let turn = found.orientation.and_then(|n| Orientation::from_exif(n as u8));
    Some(finish(image, turn.unwrap_or(Orientation::NoTransforms)))
}

/// Makes a picture small enough for a thumbnail, and the right way up.
pub fn finish(mut image: DynamicImage, turn: Orientation) -> ColorImage {
    let side = thumbs::MAX_SIDE;
    if image.width() > side || image.height() > side {
        image = image.thumbnail(side, side);
    }
    image.apply_orientation(turn);
    let rgba = image.into_rgba8();
    ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A TIFF with one directory for each list. A value is a number, or bytes that
    /// are stored at the end.
    enum Value {
        Number(u32),
        Bytes(Vec<u8>),
        /// Where the directory with this number is.
        Directory(usize),
        /// Bytes at the end that this only points to.
        Place(Vec<u8>),
    }
    use Value::{Bytes, Directory, Number, Place};

    fn tiff(little: bool, magic: u16, directories: &[Vec<(u16, Value)>]) -> Vec<u8> {
        let n16 = |n: u16| if little { n.to_le_bytes() } else { n.to_be_bytes() };
        let n32 = |n: u32| if little { n.to_le_bytes() } else { n.to_be_bytes() };
        let mut starts = vec![8u32];
        for directory in directories {
            starts.push(starts.last().unwrap() + 6 + 12 * directory.len() as u32);
        }
        let end = *starts.last().unwrap();
        let mut out = if little { b"II".to_vec() } else { b"MM".to_vec() };
        out.extend(n16(magic));
        out.extend(n32(8));
        let mut extra: Vec<u8> = Vec::new();
        for directory in directories {
            out.extend(n16(directory.len() as u16));
            for (tag, value) in directory {
                let place = n32(end + extra.len() as u32);
                if let Bytes(bytes) | Place(bytes) = value {
                    extra.extend(bytes);
                }
                let (kind, count, value) = match value {
                    Number(n) => (4, 1, n32(*n)),
                    Directory(i) => (4, 1, n32(starts[*i])),
                    Bytes(bytes) => (7, bytes.len() as u32, place),
                    Place(_) => (4, 1, place),
                };
                out.extend(n16(*tag));
                out.extend(n16(kind));
                out.extend(n32(count));
                out.extend(value);
            }
            out.extend(n32(0));
        }
        out.extend(extra);
        out
    }

    fn jpeg(width: u32, height: u32) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        // The left half is red.
        let paint = |x, _| image::Rgb(if x < width / 2 { [220, 20, 20] } else { [20, 20, 220] });
        image::RgbImage::from_fn(width, height, paint).write_to(&mut out, ImageFormat::Jpeg).unwrap();
        out.into_inner()
    }

    fn date(text: &str) -> Value {
        Bytes([text.as_bytes(), b"\0"].concat())
    }

    fn time_in(bytes: Vec<u8>) -> Option<String> {
        let length = bytes.len() as u64;
        read(&mut Cursor::new(bytes), length).time().map(winfs::format_time)
    }

    const DAY: &str = "2021:07:04 09:30:15";
    const SHOWN: &str = "2021-07-04 09:30";

    fn exif(little: bool) -> Vec<u8> {
        tiff(little, 42, &[vec![(0x112, Number(6)), (0x8769, Directory(1))], vec![(0x9003, date(DAY))]])
    }

    #[test]
    fn dates_in_photos() {
        for little in [true, false] {
            assert_eq!(time_in(exif(little)).as_deref(), Some(SHOWN));
        }
        // JPEG: right after the start, behind another segment.
        let data = [b"Exif\0\0".to_vec(), exif(true)].concat();
        let segment = |kind: u8, data: &[u8]| {
            [&[0xFF, kind][..], &(data.len() as u16 + 2).to_be_bytes(), data].concat()
        };
        let photo = jpeg(20, 10);
        let photo = [&photo[..2], &segment(0xE0, b"JFIF\0....."), &segment(0xE1, &data), &photo[2..]].concat();
        assert_eq!(time_in(photo.clone()).as_deref(), Some(SHOWN));
        assert_eq!(time_in(jpeg(20, 10)), None);
        // PNG, WebP and HEIC.
        let chunk = |name: &[u8], data: &[u8]| [&(data.len() as u32).to_be_bytes(), name, data, &[0; 4]].concat();
        let png = [b"\x89PNG\r\n\x1a\n".to_vec(), chunk(b"IHDR", &[0; 13]), chunk(b"eXIf", &exif(false))].concat();
        assert_eq!(time_in(png).as_deref(), Some(SHOWN));
        let chunk = |name: &[u8], data: &[u8]| [name, &(data.len() as u32).to_le_bytes(), data].concat();
        let webp = [b"RIFF....WEBP".to_vec(), chunk(b"VP8 ", &[0; 10]), chunk(b"EXIF", &exif(true))].concat();
        assert_eq!(time_in(webp).as_deref(), Some(SHOWN));
        let heic = [b"\0\0\0\x18ftypheic".to_vec(), vec![7; 5000], data].concat();
        assert_eq!(time_in(heic).as_deref(), Some(SHOWN));

        for bad in ["0000:00:00 00:00:00", "    :  :     :  :  ", "2021", "", "2021:13:01 00:00:00", "äöü:äö:äö"] {
            assert_eq!(parse_time(bad), None, "{bad:?}");
        }
        assert_eq!(parse_time("2021:07:04").map(winfs::format_time).as_deref(), Some("2021-07-04 00:00"));
    }

    #[test]
    fn dates_in_videos() {
        let atom = |name: &[u8], data: &[u8]| [&(data.len() as u32 + 8).to_be_bytes(), name, data].concat();
        // 2021-07-04 09:30:15 UTC.
        let seconds = 1_625_391_015u32 + 2_082_844_800;
        let video = |seconds: u32| {
            let head = [&[0; 4][..], &seconds.to_be_bytes(), &[0; 90]].concat();
            let movie = atom(b"moov", &atom(b"mvhd", &head));
            [atom(b"ftyp", b"isom"), atom(b"mdat", &[1; 500]), movie].concat()
        };
        let read = |bytes: Vec<u8>| read_video(&mut Cursor::new(&bytes), bytes.len() as u64);
        assert_eq!(read(video(seconds)), Some(132_698_646_150_000_000));
        assert_eq!(read(video(0)), None);
        assert_eq!(read(b"no video at all, just text".to_vec()), None);
    }

    #[test]
    fn previews_in_raw_files() {
        let dir = std::env::temp_dir().join(format!("fastfiles-raw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (small, large) = (jpeg(160, 120), jpeg(1200, 800));
        let length = |bytes: &[u8]| Number(bytes.len() as u32);
        // Like Nikon and Sony: a tiny picture, a large one, and the sensor data,
        // which is a kind of JPEG too.
        let nef = tiff(true, 42, &[
            vec![(0x112, Number(6)), (0x14A, Directory(1)), (0x201, Place(small.clone())), (0x202, length(&small))],
            vec![(0x14A, Directory(2)), (0x201, Place(large.clone())), (0x202, length(&large))],
            vec![(0x103, Number(7)), (0x106, Number(32803)), (0x111, Place(vec![9; 90_000])), (0x117, Number(90_000))],
        ]);
        // Like Canon and Adobe: as a strip.
        let dng = tiff(false, 42, &[vec![
            (0x103, Number(7)), (0x106, Number(6)), (0x111, Place(large.clone())), (0x117, length(&large)),
        ]]);
        let rw2 = tiff(true, 0x55, &[vec![(0x2E, Bytes(large.clone()))]]);
        let mut raf = b"FUJIFILMCCD-RAW ".to_vec();
        raf.resize(84, 0);
        raf.extend([100u32.to_be_bytes(), (large.len() as u32).to_be_bytes()].concat());
        raf.resize(100, 0);
        raf.extend(&large);
        let atom = |name: &[u8], data: &[u8]| [&(data.len() as u32 + 8).to_be_bytes(), name, data].concat();
        let picture = [&[0; 12][..], &(large.len() as u32).to_be_bytes(), &large].concat();
        let turned = tiff(true, 42, &[vec![(0x112, Number(6))]]);
        let canon = [&[1; 16][..], &atom(b"CMT1", &turned), &atom(b"CMT2", &exif(true))].concat();
        let cr3 = [
            atom(b"ftyp", b"crx \0\0\0\x01"),
            atom(b"moov", &atom(b"uuid", &canon)),
            atom(b"uuid", &[&[2; 24][..], &atom(b"PRVW", &picture)].concat()),
        ]
        .concat();
        assert_eq!(time_in(cr3.clone()).as_deref(), Some(SHOWN));

        for (name, bytes, turned) in
            [("a.nef", nef, true), ("a.dng", dng, false), ("a.rw2", rw2, false), ("a.raf", raf, false), ("a.cr3", cr3, true)]
        {
            let path = dir.join(name);
            std::fs::write(&path, &bytes).unwrap();
            let image = preview(&path).unwrap_or_else(|| panic!("no preview in {name}"));
            let size = if turned { [171, 256] } else { [256, 171] };
            assert_eq!(image.resolution().map(|n| n as i32 / 2), size.map(|n| n / 2), "{name}");
            // Turned to the right, the left side is on top.
            let corner = image.pixels()[0];
            assert!(corner.r() > 180 && corner.b() < 60, "{name}: {corner:?}");
            // Damaged anywhere, it may have no preview, but it must not crash.
            for cut in [0, 5, 11, 60, 99, 300, bytes.len() / 2] {
                std::fs::write(&path, &bytes[..cut.min(bytes.len())]).unwrap();
                let _ = (preview(&path), taken(&path));
            }
            for at in (0..bytes.len().min(400)).step_by(3) {
                let mut broken = bytes.clone();
                broken[at] ^= 0xFF;
                let length = broken.len() as u64;
                read(&mut Cursor::new(broken), length);
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
