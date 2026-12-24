//! The small picture that Blender saves inside a .blend file.
//!
//! It sits near the start, so only the first part of the file is read and
//! unpacked, however big the file is.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use eframe::egui::ColorImage;

use crate::winfs;

/// Blender itself saves 128 or 256 pixels.
const MAX_SIDE: usize = 1024;
/// Anything before the picture is far smaller than this.
const MAX_BLOCK: u64 = 8 << 20;
const MAX_BLOCKS: usize = 64;

pub fn preview(path: &Path) -> Option<ColorImage> {
    let mut file = File::open(winfs::long_path(path)).ok()?;
    let mut magic = [0; 4];
    file.read_exact(&mut magic).ok()?;
    file.seek(SeekFrom::Start(0)).ok()?;
    let file = BufReader::new(file);
    match magic {
        [0x28, 0xB5, 0x2F, 0xFD] => find(Frames::new(file)),
        [0x1F, 0x8B, ..] => find(flate2::read::GzDecoder::new(file)),
        _ => find(file),
    }
}

/// Blender packs a file as many Zstandard frames, one after the other.
struct Frames<R: Read>(Option<ruzstd::decoding::StreamingDecoder<R, ruzstd::decoding::FrameDecoder>>);

impl<R: Read> Frames<R> {
    fn new(from: R) -> Self {
        Self(ruzstd::decoding::StreamingDecoder::new(from).ok())
    }
}

impl<R: Read> Read for Frames<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while let Some(frame) = &mut self.0 {
            let n = frame.read(out)?;
            if n > 0 || out.is_empty() {
                return Ok(n);
            }
            let rest = self.0.take().map(|frame| frame.into_inner());
            self.0 = rest.and_then(|rest| ruzstd::decoding::StreamingDecoder::new(rest).ok());
        }
        Ok(0)
    }
}

/// How the blocks of a file are described.
struct Format {
    /// Blender 5 and later.
    large: bool,
    wide_pointers: bool,
    little: bool,
}

fn format(from: &mut impl Read) -> Option<Format> {
    let mut head = [0; 12];
    from.read_exact(&mut head).ok()?;
    let rest = head.strip_prefix(b"BLENDER")?;
    match rest[0] {
        // "BLENDER-v405" and the like. "_" means 32 bits, "V" means big endian.
        b'-' | b'_' => Some(Format { large: false, wide_pointers: rest[0] == b'-', little: rest[1] == b'v' }),
        // "BLENDER17-01v0500", which starts with its own length.
        b'0'..=b'9' => {
            let length: usize = std::str::from_utf8(&rest[..2]).ok()?.parse().ok()?;
            skip(from, length.checked_sub(head.len())? as u64)?;
            Some(Format { large: true, wide_pointers: true, little: true })
        }
        _ => None,
    }
}

fn skip(from: &mut impl Read, bytes: u64) -> Option<()> {
    let skipped = io::copy(&mut from.take(bytes), &mut io::sink()).ok()?;
    (skipped == bytes).then_some(())
}

fn find(mut from: impl Read) -> Option<ColorImage> {
    let format = format(&mut from)?;
    let int = |bytes: &[u8]| {
        let bytes = bytes.try_into().unwrap();
        if format.little { i32::from_le_bytes(bytes) } else { i32::from_be_bytes(bytes) }
    };
    for _ in 0..MAX_BLOCKS {
        // Code, struct number, old address, length, count. Before Blender 5:
        // code, length, old address, struct number, count.
        let mut head = [0; 32];
        let head = &mut head[..if format.large { 32 } else if format.wide_pointers { 24 } else { 20 }];
        from.read_exact(head).ok()?;
        let length = if format.large {
            i64::from_le_bytes(head[16..24].try_into().unwrap())
        } else {
            int(&head[4..8]).into()
        };
        let length = u64::try_from(length).ok().filter(|&n| n <= MAX_BLOCK)?;
        match &head[..4] {
            b"TEST" => {
                let mut size = [0; 8];
                from.read_exact(&mut size).ok()?;
                let side = |bytes| usize::try_from(int(bytes)).ok().filter(|n| (1..=MAX_SIDE).contains(n));
                let (width, height) = (side(&size[..4])?, side(&size[4..])?);
                if length < 8 + (width * height * 4) as u64 {
                    return None;
                }
                let mut pixels = vec![0; width * height * 4];
                from.read_exact(&mut pixels).ok()?;
                if pixels.as_chunks::<4>().0.iter().all(|p| p[3] == 0) {
                    return None;
                }
                // The first row is the lowest one.
                let rows: Vec<u8> = pixels.rchunks(width * 4).flatten().copied().collect();
                return Some(ColorImage::from_rgba_unmultiplied([width, height], &rows));
            }
            // The scene itself starts here, so there is no picture.
            b"GLOB" | b"DNA1" | b"ENDB" => return None,
            _ => skip(&mut from, length)?,
        }
    }
    None
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::Write;

    /// A file with a picture that is red on top and blue at the bottom.
    pub fn sample(large: bool, picture: bool) -> Vec<u8> {
        let mut out: Vec<u8> = if large { b"BLENDER17-01v0500".to_vec() } else { b"BLENDER-v405".to_vec() };
        let mut block = |code: &[u8; 4], data: &[u8]| {
            out.extend(code);
            if large {
                out.extend([0; 12]);
                out.extend((data.len() as i64).to_le_bytes());
                out.extend(1i64.to_le_bytes());
            } else {
                out.extend((data.len() as i32).to_le_bytes());
                out.extend([0; 16]);
            }
            out.extend(data);
        };
        block(b"REND", &[7; 72]);
        if picture {
            let mut data = Vec::new();
            data.extend(4i32.to_le_bytes());
            data.extend(2i32.to_le_bytes());
            data.extend([0, 0, 255, 255].repeat(4));
            data.extend([255, 0, 0, 255].repeat(4));
            block(b"TEST", &data);
        }
        block(b"GLOB", &[1; 40]);
        out
    }

    #[test]
    fn finds_the_picture() {
        for large in [false, true] {
            let file = sample(large, true);
            let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            gzip.write_all(&file).unwrap();
            // Several frames, cut in the middle of the picture.
            let mut zstd = Vec::new();
            for part in file.chunks(130) {
                zstd.extend(ruzstd::encoding::compress_to_vec(part, ruzstd::encoding::CompressionLevel::Fastest));
            }
            let dir = std::env::temp_dir().join(format!("fastfiles-blend-{large}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            for data in [file, gzip.finish().unwrap(), zstd] {
                let path = dir.join("a.blend");
                std::fs::write(&path, &data).unwrap();
                let image = preview(&path).unwrap();
                assert_eq!(image.resolution(), [4, 2]);
                assert_eq!((image.pixels()[0].r(), image.pixels()[7].b()), (255, 255));
                // Damaged files give nothing, and no crash.
                for cut in [0, 3, 11, 20, data.len() / 2] {
                    std::fs::write(&path, &data[..cut]).unwrap();
                    assert!(preview(&path).is_none());
                }
            }
            std::fs::write(dir.join("b.blend"), sample(large, false)).unwrap();
            assert!(preview(&dir.join("b.blend")).is_none());
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}
