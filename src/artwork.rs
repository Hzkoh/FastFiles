//! Previews of Photoshop and DPX files. Both can be huge, so only as many rows are
//! read as a thumbnail needs.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use eframe::egui::ColorImage;
use image::metadata::Orientation;
use image::{DynamicImage, ImageFormat, RgbaImage};

use crate::exif::finish;
use crate::winfs;

/// Which rows or columns to take.
fn samples(length: u32, step: u32) -> impl Iterator<Item = u32> + Clone {
    (0..length / step).map(move |i| i * step + step / 2)
}

/// Rows and columns are skipped down to about `enough`. That is twice the wanted
/// size, so that shrinking the rest still smooths it.
fn step_for(width: u32, height: u32, enough: u32) -> u32 {
    let short = width.min(height).max(1);
    (width.max(height) / enough).clamp(1, short)
}

fn bytes(from: &mut impl Read, count: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    from.take(count as u64).read_to_end(&mut out).ok()?;
    (out.len() == count).then_some(out)
}

fn be16(from: &mut impl Read) -> Option<u16> {
    Some(u16::from_be_bytes(bytes(from, 2)?.try_into().ok()?))
}

fn be32(from: &mut impl Read) -> Option<u32> {
    Some(u32::from_be_bytes(bytes(from, 4)?.try_into().ok()?))
}

/// Lengths take twice as much space in PSB, the format for large files.
fn length(from: &mut impl Read, large: bool) -> Option<u64> {
    let high = if large { u64::from(be32(from)?) << 32 } else { 0 };
    Some(high | u64::from(be32(from)?))
}

pub fn photoshop(path: &Path, side: u32) -> Option<ColorImage> {
    let mut file = BufReader::new(File::open(winfs::long_path(path)).ok()?);
    let picture = read_photoshop(&mut file, 2 * side)?;
    Some(finish(picture, Orientation::NoTransforms, side))
}

fn read_photoshop(from: &mut (impl Read + Seek), enough: u32) -> Option<DynamicImage> {
    let head = bytes(from, 26)?;
    let word = |at: usize| u16::from_be_bytes([head[at], head[at + 1]]);
    let long = |at: usize| u32::from(word(at)) << 16 | u32::from(word(at + 2));
    let large = match (&head[..4], word(4)) {
        (b"8BPS", 1) => false,
        (b"8BPS", 2) => true,
        _ => return None,
    };
    let (channels, height, width, depth, mode) = (word(12), long(14), long(18), word(22), word(24));

    let palette = be32(from)?;
    let palette = if mode == 2 && palette == 768 {
        bytes(from, 768)?
    } else {
        from.seek_relative(palette.into()).ok()?;
        Vec::new()
    };

    // Named blocks: the thumbnail of Photoshop, and whether the finished picture
    // at the end of the file is real.
    let end = u64::from(be32(from)?) + from.stream_position().ok()?;
    let (mut small, mut has_picture) = (None, true);
    while from.stream_position().ok()? + 12 <= end {
        if bytes(from, 4)? != b"8BIM" {
            break;
        }
        let id = be16(from)?;
        let name = bytes(from, 1)?[0];
        // The name and the data are both filled up to an even length.
        from.seek_relative(i64::from(name | 1)).ok()?;
        let size = be32(from)?;
        let next = from.stream_position().ok()? + u64::from(size.next_multiple_of(2));
        match id {
            1036 if (28..8 << 20).contains(&size) => {
                small = Some(bytes(from, size as usize)?.split_off(28));
            }
            1057 if size >= 5 => has_picture = bytes(from, 5)?[4] != 0,
            _ => {}
        }
        from.seek(SeekFrom::Start(next)).ok()?;
    }
    from.seek(SeekFrom::Start(end)).ok()?;

    // A negative number of layers says that the first extra channel is transparency.
    let layers = length(from, large)?;
    let start = from.stream_position().ok()?;
    let mut see_through = false;
    if layers > 10 {
        let _ = length(from, large)?;
        see_through = (be16(from)? as i16) < 0;
    }
    from.seek(SeekFrom::Start(start.checked_add(layers)?)).ok()?;

    let picture = Composite { channels, width, height, depth, mode, large, palette, see_through };
    let picture = if has_picture { picture.read(from, enough) } else { None };
    picture.or_else(|| image::load_from_memory_with_format(&small?, ImageFormat::Jpeg).ok())
}

/// The finished picture: all rows of the first channel, then of the second, ...
struct Composite {
    channels: u16,
    width: u32,
    height: u32,
    depth: u16,
    mode: u16,
    large: bool,
    palette: Vec<u8>,
    see_through: bool,
}

impl Composite {
    fn read(&self, from: &mut (impl Read + Seek), enough: u32) -> Option<DynamicImage> {
        const LARGEST: u32 = 300_000;
        let &Self { channels, width, height, depth, mode, .. } = self;
        let colours = match mode {
            1 | 2 | 8 => 1,
            3 => 3,
            4 => 4,
            _ => return None,
        };
        let valid = (1..=LARGEST).contains(&width) && (1..=LARGEST).contains(&height) && channels <= 56;
        if !valid || channels < colours || !matches!(depth, 8 | 16 | 32) {
            return None;
        }
        let used = if self.see_through && channels > colours && mode != 2 { colours + 1 } else { colours };
        let row_bytes = width as usize * depth as usize / 8;
        let packed = match be16(from)? {
            0 => None,
            1 => {
                // First the length of each packed row.
                let one = if self.large { 4 } else { 2 };
                let table = bytes(from, channels as usize * height as usize * one)?;
                Some(table.chunks(one).map(|b| b.iter().fold(0, |n, &b| n << 8 | u64::from(b))).collect::<Vec<_>>())
            }
            _ => return None,
        };

        let step = step_for(width, height, enough);
        let columns = samples(width, step);
        let rows = samples(height, step);
        let (out_width, out_height) = (width / step, height / step);
        let mut planes = vec![Vec::with_capacity((out_width * out_height) as usize); used as usize];
        let start = from.stream_position().ok()?;
        let (mut at, mut row) = (start, 0);
        for (channel, plane) in planes.iter_mut().enumerate() {
            for y in rows.clone() {
                let wanted = channel * height as usize + y as usize;
                let line = match &packed {
                    None => {
                        from.seek(SeekFrom::Start(start + wanted as u64 * row_bytes as u64)).ok()?;
                        bytes(from, row_bytes)?
                    }
                    Some(lengths) => {
                        at += lengths[row..wanted].iter().sum::<u64>();
                        row = wanted;
                        from.seek(SeekFrom::Start(at)).ok()?;
                        unpack(&bytes(from, lengths[wanted].min(row_bytes as u64 * 2 + 1000) as usize)?, row_bytes)
                    }
                };
                plane.extend(columns.clone().map(|x| level(&line, x as usize, depth)));
            }
        }

        let mut image = RgbaImage::new(out_width, out_height);
        for (i, pixel) in image.pixels_mut().enumerate() {
            let value = |channel: usize| planes[channel][i];
            let mut rgb = match mode {
                2 => {
                    let n = value(0) as usize;
                    [0, 256, 512].map(|plane| self.palette.get(plane + n).copied().unwrap_or(0))
                }
                3 => [value(0), value(1), value(2)],
                // Ink is stored upside down: 255 is none.
                4 => [0, 1, 2].map(|c| (u32::from(value(c)) * u32::from(value(3)) / 255) as u8),
                _ => [value(0); 3],
            };
            let alpha = if used > colours { value(colours as usize) } else { 255 };
            if alpha > 0 && alpha < 255 {
                // Photoshop has put white behind it already.
                let white = 255 - i32::from(alpha);
                rgb = rgb.map(|c| ((i32::from(c) - white) * 255 / i32::from(alpha)).clamp(0, 255) as u8);
            }
            pixel.0 = [rgb[0], rgb[1], rgb[2], alpha];
        }
        Some(image.into())
    }
}

/// One value of a row, as 0 to 255.
fn level(line: &[u8], x: usize, depth: u16) -> u8 {
    match depth {
        8 => line[x],
        16 => line[x * 2],
        _ => {
            let bytes = [line[x * 4], line[x * 4 + 1], line[x * 4 + 2], line[x * 4 + 3]];
            to_screen(f32::from_be_bytes(bytes))
        }
    }
}

/// Linear light looks far too dark if it is shown as is.
fn to_screen(light: f32) -> u8 {
    (light.clamp(0.0, 1.0).powf(1.0 / 2.2) * 255.0).round() as u8
}

/// PackBits: a count, followed by that many bytes or by one that repeats.
fn unpack(packed: &[u8], length: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(length);
    let mut at = 0;
    while at < packed.len() && out.len() < length {
        let count = packed[at] as i8;
        at += 1;
        if count >= 0 {
            let end = (at + count as usize + 1).min(packed.len());
            out.extend(&packed[at..end]);
            at = end;
        } else if count != -128 && at < packed.len() {
            out.extend(std::iter::repeat_n(packed[at], 1 + usize::from(count.unsigned_abs())));
            at += 1;
        }
    }
    out.resize(length, 0);
    out
}

/// DPX, the format of film scanners and of many render programs.
pub fn dpx(path: &Path, side: u32) -> Option<ColorImage> {
    let mut file = BufReader::new(File::open(winfs::long_path(path)).ok()?);
    let (picture, turn) = read_dpx(&mut file, 2 * side)?;
    Some(finish(picture, turn, side))
}

fn read_dpx(from: &mut (impl Read + Seek), enough: u32) -> Option<(DynamicImage, Orientation)> {
    let head = bytes(from, 2048)?;
    let little = match &head[..4] {
        b"SDPX" => false,
        b"XPDS" => true,
        _ => return None,
    };
    let word = |at: usize| {
        let bytes = [head[at], head[at + 1]];
        if little { u16::from_le_bytes(bytes) } else { u16::from_be_bytes(bytes) }
    };
    let number = |bytes: &[u8]| {
        let bytes = [bytes[0], bytes[1], bytes[2], bytes[3]];
        if little { u32::from_le_bytes(bytes) } else { u32::from_be_bytes(bytes) }
    };
    let long = |at: usize| number(&head[at..]);
    // Unused fields are filled with ones.
    let or = |value: u32, other: u32| if value == u32::MAX { other } else { value };

    let (width, height) = (long(772), long(776));
    let (kind, transfer, depth) = (head[800], head[801], head[803]);
    let (packing, encoding, padding) = (word(804), word(806), or(long(812), 0));
    let channels = match kind {
        6 => 1,
        50 => 3,
        51 | 52 => 4,
        _ => return None,
    };
    if width == 0 || height == 0 || width > 100_000 || height > 100_000 || padding > 1 << 20 || encoding == 1 {
        return None;
    }
    let values = u64::from(width) * channels;
    let row_bytes = match (depth, packing) {
        (8, _) => values,
        // Three values in four bytes.
        (10, 1 | 2) => values.div_ceil(3) * 4,
        (12, 1 | 2) | (16, _) => values * 2,
        _ => return None,
    }
    .next_multiple_of(4)
        + u64::from(padding);
    let start = u64::from(match or(long(808), 0) {
        0 => long(4),
        at => at,
    });

    let value = |line: &[u8], i: usize| -> f32 {
        let short = |at: usize| {
            let bytes = [line[at], line[at + 1]];
            f32::from(if little { u16::from_le_bytes(bytes) } else { u16::from_be_bytes(bytes) })
        };
        match depth {
            8 => f32::from(line[i]) / 255.0,
            10 => {
                let spare = if packing == 1 { 2 } else { 0 };
                let shift = spare + 10 * (2 - i as u32 % 3);
                (number(&line[i / 3 * 4..]) >> shift & 1023) as f32 / 1023.0
            }
            12 if packing == 1 => (short(i * 2) / 16.0).floor() / 4095.0,
            12 => short(i * 2).min(4095.0) / 4095.0,
            _ => short(i * 2) / 65535.0,
        }
    };
    let show = |value: f32| match transfer {
        // Film density, where 685 of 1023 is white and 95 is black.
        1 | 3 => {
            let light = |code: f32| 10f32.powf((code - 685.0) * 0.002 / 0.6);
            to_screen((light(value * 1023.0) - light(95.0)) / (1.0 - light(95.0)))
        }
        2 => to_screen(value),
        _ => (value * 255.0).round() as u8,
    };

    let step = step_for(width, height, enough);
    let mut image = RgbaImage::new(width / step, height / step);
    for (out, y) in samples(height, step).enumerate() {
        from.seek(SeekFrom::Start(start + u64::from(y) * row_bytes)).ok()?;
        let line = bytes(from, row_bytes as usize - padding as usize)?;
        for (x, column) in samples(width, step).enumerate() {
            let first = column as usize * channels as usize;
            let at = |channel: usize| value(&line, first + channel);
            let alpha = |channel: usize| (at(channel) * 255.0).round() as u8;
            let pixel = match kind {
                6 => [show(at(0)), show(at(0)), show(at(0)), 255],
                52 => [show(at(3)), show(at(2)), show(at(1)), alpha(0)],
                51 => [show(at(0)), show(at(1)), show(at(2)), alpha(3)],
                _ => [show(at(0)), show(at(1)), show(at(2)), 255],
            };
            image.put_pixel(x as u32, out as u32, image::Rgba(pixel));
        }
    }
    let turn = match word(768) {
        1 => Orientation::FlipHorizontal,
        2 => Orientation::FlipVertical,
        3 => Orientation::Rotate180,
        _ => Orientation::NoTransforms,
    };
    Some((image.into(), turn))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    const RED: [u8; 3] = [220, 30, 20];
    const BLUE: [u8; 3] = [10, 40, 200];

    /// Red on the left, blue on the right.
    fn colour(x: u32, width: u32) -> [u8; 3] {
        if x < width / 2 { RED } else { BLUE }
    }

    fn close(pixel: [u8; 4], to: [u8; 3]) -> bool {
        pixel[3] == 255 && (0..3).all(|i| pixel[i].abs_diff(to[i]) <= 3)
    }

    fn check(name: &str, image: &DynamicImage) {
        let image = image.to_rgba8();
        let (width, height) = image.dimensions();
        assert!(close(image.get_pixel(1, 1).0, RED), "{name}: {:?}", image.get_pixel(1, 1));
        assert!(close(image.get_pixel(width - 2, height - 2).0, BLUE), "{name}: {:?}", image.get_pixel(width - 2, 1));
    }

    struct Psd {
        large: bool,
        depth: u16,
        mode: u16,
        packed: bool,
        layers: i16,
        blocks: Vec<(u16, Vec<u8>)>,
    }

    fn psd(p: &Psd, width: u32, height: u32, planes: &[&dyn Fn(u32) -> u8]) -> Vec<u8> {
        let mut out = b"8BPS".to_vec();
        out.extend(if p.large { [0, 2] } else { [0, 1] });
        out.extend([0; 6]);
        out.extend((planes.len() as u16).to_be_bytes());
        out.extend([height.to_be_bytes(), width.to_be_bytes()].concat());
        out.extend([p.depth.to_be_bytes(), p.mode.to_be_bytes()].concat());
        out.extend([0; 4]);
        let blocks: Vec<u8> = p.blocks.iter().flat_map(|(id, data)| {
            let mut block = [&b"8BIM"[..], &id.to_be_bytes(), &[3], b"abc", &(data.len() as u32).to_be_bytes(), data].concat();
            block.resize(block.len().next_multiple_of(2), 0);
            block
        }).collect();
        out.extend((blocks.len() as u32).to_be_bytes());
        out.extend(blocks);
        let size = |n: u32| if p.large { u64::from(n).to_be_bytes().to_vec() } else { n.to_be_bytes().to_vec() };
        let layers = [size(20), p.layers.to_be_bytes().to_vec(), vec![0; 18]].concat();
        out.extend(size(layers.len() as u32));
        out.extend(layers);
        let row = |plane: &dyn Fn(u32) -> u8| -> Vec<u8> {
            (0..width).flat_map(|x| match p.depth {
                8 => vec![plane(x)],
                16 => vec![plane(x), 77],
                _ => (f32::from(plane(x)) / 255.0).powf(2.2).to_be_bytes().to_vec(),
            }).collect()
        };
        // Alternates between repeated and plain bytes.
        let pack = |row: Vec<u8>| -> Vec<u8> {
            row.chunks(100).enumerate().flat_map(|(i, part)| {
                if i % 2 == 0 && part.iter().all(|b| *b == part[0]) && part.len() > 1 {
                    vec![(1 - part.len() as i32) as i8 as u8, part[0]]
                } else {
                    [&[part.len() as u8 - 1], part].concat()
                }
            }).collect()
        };
        out.extend([0, u8::from(p.packed)]);
        let rows: Vec<Vec<u8>> = planes.iter().flat_map(|plane| (0..height).map(|_| {
            let row = row(plane);
            if p.packed { pack(row) } else { row }
        })).collect();
        if p.packed {
            for row in &rows {
                let n = row.len() as u32;
                out.extend(if p.large { n.to_be_bytes().to_vec() } else { (n as u16).to_be_bytes().to_vec() });
            }
        }
        out.extend(rows.concat());
        out
    }

    #[test]
    fn photoshop_files() {
        let (width, height) = (1300, 700);
        let rgb = [0, 1, 2].map(|c| move |x| colour(x, width)[c]);
        let planes: [&dyn Fn(u32) -> u8; 3] = [&rgb[0], &rgb[1], &rgb[2]];
        let basic = || Psd { large: false, depth: 8, mode: 3, packed: true, layers: 1, blocks: Vec::new() };
        let read = |bytes: &[u8]| read_photoshop(&mut Cursor::new(bytes), 512);
        for (name, kind) in [
            ("packed", basic()),
            ("plain", Psd { packed: false, ..basic() }),
            ("16 bits", Psd { depth: 16, ..basic() }),
            ("32 bits", Psd { depth: 32, packed: false, ..basic() }),
            ("psb", Psd { large: true, ..basic() }),
        ] {
            let bytes = psd(&kind, width, height, &planes);
            let image = read(&bytes).unwrap_or_else(|| panic!("{name}"));
            assert_eq!((image.width(), image.height()), (650, 350), "{name}");
            check(name, &image);
            for cut in [0, 3, 30, 60, 100, bytes.len() / 2, bytes.len() - 1] {
                read(&bytes[..cut]);
            }
            for at in 0..80 {
                let mut broken = bytes.clone();
                broken[at] ^= 0xFF;
                read(&broken);
            }
        }

        // CMYK: no black, and the ink that swallows the rest of each colour.
        let ink = [0, 1, 2, 3].map(|c| move |x| if c == 3 { 255 } else { colour(x, width)[c] });
        let cmyk = psd(&Psd { mode: 4, ..basic() }, width, height, &[&ink[0], &ink[1], &ink[2], &ink[3]]);
        check("cmyk", &read(&cmyk).unwrap());

        // Transparent on the right, only if the number of layers is negative.
        let alpha = |x| if x < width / 2 { 255 } else { 0 };
        let four: [&dyn Fn(u32) -> u8; 4] = [planes[0], planes[1], planes[2], &alpha];
        let clear = read(&psd(&Psd { layers: -1, ..basic() }, width, height, &four)).unwrap().to_rgba8();
        assert_eq!((clear.get_pixel(1, 1)[3], clear.get_pixel(640, 1)[3]), (255, 0));
        check("mask", &read(&psd(&basic(), width, height, &four)).unwrap());

        // Saved without the finished picture: the thumbnail is all there is.
        let small = image::RgbImage::from_pixel(160, 90, image::Rgb([20, 200, 30]));
        let mut encoded = Cursor::new(Vec::new());
        small.write_to(&mut encoded, ImageFormat::Jpeg).unwrap();
        let block = [vec![0; 28], encoded.into_inner()].concat();
        let blocks = vec![(1036, block), (1057, vec![0, 0, 0, 1, 0])];
        let image = read(&psd(&Psd { blocks, ..basic() }, width, height, &planes)).unwrap();
        assert_eq!((image.width(), image.to_rgb8().get_pixel(5, 5)[1] > 180), (160, true));
        // Text that is not Photoshop.
        assert!(read(b"hello there, this is no picture at all").is_none());
    }

    #[test]
    fn dpx_files() {
        let (width, height) = (1100u32, 600u32);
        let make = |little: bool, depth: u8, packing: u16, kind: u8, transfer: u8| {
            let n16 = |n: u16| if little { n.to_le_bytes() } else { n.to_be_bytes() };
            let n32 = |n: u32| if little { n.to_le_bytes() } else { n.to_be_bytes() };
            let mut head = vec![0u8; 2048];
            head[..4].copy_from_slice(if little { b"XPDS" } else { b"SDPX" });
            head[4..8].copy_from_slice(&n32(2048));
            head[772..776].copy_from_slice(&n32(width));
            head[776..780].copy_from_slice(&n32(height));
            (head[800], head[801], head[803]) = (kind, transfer, depth);
            head[804..806].copy_from_slice(&n16(packing));
            head[808..812].copy_from_slice(&n32(2048));
            head[812..816].copy_from_slice(&n32(u32::MAX));
            let most = (1u32 << depth) - 1;
            let scale = |c: u8| {
                let shown = f32::from(c) / 255.0;
                let value = match transfer {
                    1 => {
                        let black = 10f32.powf((95.0 - 685.0) * 0.002 / 0.6);
                        (685.0 + ((shown.powf(2.2) * (1.0 - black)) + black).log10() * 0.6 / 0.002) / 1023.0
                    }
                    2 => shown.powf(2.2),
                    _ => shown,
                };
                (value * most as f32).round() as u32
            };
            let row: Vec<u32> = (0..width).flat_map(|x| {
                let [r, g, b] = colour(x, width);
                match kind {
                    52 => vec![255, b, g, r],
                    51 => vec![r, g, b, 255],
                    _ => vec![r, g, b],
                }
            }).enumerate().map(|(i, c)| {
                // Transparency is never logarithmic.
                let alpha = kind == 52 && i % 4 == 0 || kind == 51 && i % 4 == 3;
                if alpha { most } else { scale(c) }
            }).collect();
            let mut line: Vec<u8> = match depth {
                8 => row.iter().map(|&v| v as u8).collect(),
                10 => row.chunks(3).flat_map(|v| {
                    let all = v.iter().enumerate().fold(0, |n, (i, v)| n | v << (20 - 10 * i));
                    n32(if packing == 1 { all << 2 } else { all })
                }).collect(),
                12 if packing == 1 => row.iter().flat_map(|&v| n16((v << 4) as u16)).collect(),
                _ => row.iter().flat_map(|&v| n16(v as u16)).collect(),
            };
            line.resize(line.len().next_multiple_of(4), 0);
            [head, line.repeat(height as usize)].concat()
        };
        for (little, depth, packing, kind, transfer) in [
            (false, 10, 1, 50, 0), (true, 10, 1, 50, 0), (false, 10, 2, 50, 0), (false, 10, 1, 50, 1),
            (false, 8, 0, 50, 0), (false, 8, 0, 51, 0), (false, 8, 0, 52, 0), (true, 12, 1, 50, 0),
            (false, 12, 2, 50, 0), (false, 16, 0, 50, 2), (true, 16, 0, 51, 0), (false, 10, 1, 51, 0),
        ] {
            let name = format!("little {little}, {depth} bits, packing {packing}, kind {kind}, transfer {transfer}");
            let bytes = make(little, depth, packing, kind, transfer);
            let (image, _) = read_dpx(&mut Cursor::new(&bytes), 512).unwrap_or_else(|| panic!("{name}"));
            assert_eq!((image.width(), image.height()), (550, 300), "{name}");
            check(&name, &image);
            for cut in [0, 100, 2047, 2048, bytes.len() - 1] {
                read_dpx(&mut Cursor::new(&bytes[..cut]), 512);
            }
        }
        // Upside down, and the numbers of a damaged file.
        let mut turned = make(false, 8, 0, 50, 0);
        turned[769] = 2;
        assert_eq!(read_dpx(&mut Cursor::new(&turned), 512).unwrap().1, Orientation::FlipVertical);
        for at in 768..820 {
            let mut broken = make(false, 10, 1, 50, 0);
            broken[at] ^= 0xFF;
            read_dpx(&mut Cursor::new(&broken), 512);
        }
    }
}
