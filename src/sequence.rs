//! Finds numbered image sequences such as `frame_0001.png … frame_0291.png`.

use std::collections::HashMap;

/// Fewer files than this are shown as normal files.
const MIN_FRAMES: usize = 3;
/// Longer numbers are dates, timestamps or ids, not frame numbers.
const MAX_DIGITS: usize = 7;
/// A sequence must have at least 1 in this many of its frames on disk.
/// Sparser groups are split at their largest gap.
const MAX_SPARSENESS: u64 = 10;

const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "jpe", "exr", "dpx", "cin", "tif", "tiff", "tga", "bmp", "webp", "hdr",
    "gif", "psd", "sgi", "rgb", "rgba", "iff", "pic", "jp2", "j2k", "avif", "heic", "dng", "cr2",
    "cr3", "nef", "arw", "ppm", "pgm", "pbm", "qoi", "jxl",
];

pub fn is_image_extension(ext_lower: &str) -> bool {
    IMAGE_EXTENSIONS.contains(&ext_lower)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// `frame_0001-0291.png`
    pub name: String,
    /// Indices into the input, ordered by frame number.
    pub files: Vec<u32>,
    pub first: u32,
    pub last: u32,
    /// Number of digits frame numbers are padded to.
    pub pad: usize,
    /// Inclusive ranges of frames that are not on disk.
    pub missing: Vec<(u32, u32)>,
}

impl Found {
    /// Whether these are rather photos that a phone or camera has numbered, or
    /// pictures that were collected, than the frames of something that moves.
    pub fn is_photos(&self) -> bool {
        const EXTENSIONS: &[&str] = &["jpg", "jpeg", "jpe", "heic", "avif", "webp", "gif", "dng", "cr2", "cr3", "nef", "arw"];
        const NAMES: &[&str] = &[
            "img", "dsc", "pxl", "mvimg", "cimg", "gopr", "dji", "sam_", "wp_", "photo", "screenshot", "scan",
        ];
        let name = self.name.to_lowercase();
        let ext = name.rsplit_once('.').map_or("", |(_, ext)| ext);
        // Programs that render write 0001, or start at a number such as 1000.
        let loose = self.pad < 2 && self.first < 100;
        loose || EXTENSIONS.contains(&ext) || NAMES.iter().any(|start| name.starts_with(start))
    }

    pub fn missing_count(&self) -> u32 {
        self.missing.iter().map(|(a, b)| b - a + 1).sum()
    }

    pub fn format_range(&self, (a, b): (u32, u32)) -> String {
        let pad = self.pad;
        if a == b { format!("{a:0pad$}") } else { format!("{a:0pad$}-{b:0pad$}") }
    }

    /// `0012, 0045-0047`
    pub fn missing_text(&self) -> String {
        self.missing.iter().map(|&r| self.format_range(r)).collect::<Vec<_>>().join(", ")
    }
}

#[derive(Clone, Copy)]
struct Frame {
    file: u32,
    number: u32,
    width: usize,
    zero_led: bool,
}

/// Splits a name around its `skip`-th digit run from the end (extension excluded).
fn split_number(name: &str, skip: usize) -> Option<(&str, &str, &str)> {
    let stem_len = name.rfind('.')?;
    let bytes = name.as_bytes();
    let mut end = stem_len;
    for attempt in 0..=skip {
        while end > 0 && !bytes[end - 1].is_ascii_digit() {
            end -= 1;
        }
        let mut start = end;
        while start > 0 && bytes[start - 1].is_ascii_digit() {
            start -= 1;
        }
        if start == end {
            return None;
        }
        if attempt == skip {
            return Some((&name[..start], &name[start..end], &name[end..]));
        }
        end = start;
    }
    None
}

/// `names` yields (index, file name). Only files with an image extension count.
pub fn detect<'a>(names: impl Iterator<Item = (u32, &'a str)>) -> Vec<Found> {
    let mut left: Vec<(u32, &str)> = names
        .filter(|(_, name)| {
            name.rsplit_once('.')
                .is_some_and(|(_, ext)| is_image_extension(&ext.to_ascii_lowercase()))
        })
        .collect();

    let mut found = Vec::new();
    // The frame number is usually the last number in the name. What is left over is
    // tried with the one before it, for names like "frame_0001_v2.png".
    for skip in 0..2 {
        let mut groups: HashMap<(&str, &str), Vec<Frame>> = HashMap::new();
        for &(file, name) in &left {
            let Some((prefix, digits, suffix)) = split_number(name, skip) else { continue };
            if digits.len() > MAX_DIGITS {
                continue;
            }
            groups.entry((prefix, suffix)).or_default().push(Frame {
                file,
                number: digits.parse().expect("at most 7 ASCII digits"),
                width: digits.len(),
                zero_led: digits.len() > 1 && digits.starts_with('0'),
            });
        }

        let before = found.len();
        for ((prefix, suffix), frames) in groups {
            if frames.len() >= MIN_FRAMES {
                for (pad, frames) in split_by_padding(frames) {
                    split_sparse(prefix, suffix, pad, frames, &mut found);
                }
            }
        }

        let mut used: Vec<u32> =
            found[before..].iter().flat_map(|f: &Found| f.files.iter().copied()).collect();
        used.sort_unstable();
        left.retain(|(file, _)| used.binary_search(file).is_err());
    }
    found
}

/// `a_1.png` and `a_0001.png` belong to different sequences, while `a_0999.png` and
/// `a_1000.png` belong together, as do `a_9999.png` and `a_10000.png`.
fn split_by_padding(frames: Vec<Frame>) -> Vec<(usize, Vec<Frame>)> {
    let mut pads: Vec<usize> = frames.iter().filter(|f| f.zero_led).map(|f| f.width).collect();
    pads.sort_unstable();
    pads.dedup();
    let mut groups: HashMap<usize, Vec<Frame>> = HashMap::new();
    for frame in frames {
        let pad = if frame.zero_led {
            frame.width
        } else {
            // The widest padding this number can be written in without zeros.
            pads.iter().rev().find(|&&p| p <= frame.width).copied().unwrap_or(1)
        };
        groups.entry(pad).or_default().push(frame);
    }
    groups.into_iter().collect()
}

fn split_sparse(
    prefix: &str,
    suffix: &str,
    pad: usize,
    mut frames: Vec<Frame>,
    out: &mut Vec<Found>,
) {
    frames.sort_unstable_by_key(|f| f.number);
    let mut stack: Vec<&[Frame]> = vec![&frames];
    while let Some(run) = stack.pop() {
        if run.len() < MIN_FRAMES {
            continue;
        }
        let (first, last) = (run[0].number, run[run.len() - 1].number);
        let span = u64::from(last - first) + 1;
        if span > run.len() as u64 * MAX_SPARSENESS {
            let cut = (1..run.len())
                .max_by_key(|&i| run[i].number - run[i - 1].number)
                .expect("at least MIN_FRAMES frames");
            let (a, b) = run.split_at(cut);
            stack.extend([a, b]);
            continue;
        }
        let missing = run
            .windows(2)
            .filter(|w| w[1].number > w[0].number + 1)
            .map(|w| (w[0].number + 1, w[1].number - 1))
            .collect();
        out.push(Found {
            name: format!("{prefix}{first:0pad$}-{last:0pad$}{suffix}"),
            files: run.iter().map(|f| f.file).collect(),
            first,
            last,
            pad,
            missing,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(names: &[String]) -> Vec<Found> {
        let mut found = detect(names.iter().enumerate().map(|(i, n)| (i as u32, n.as_str())));
        found.sort_by(|a, b| a.name.cmp(&b.name));
        found
    }

    #[test]
    fn groups_and_lists_missing() {
        let names: Vec<_> = (1..=291)
            .filter(|n| ![12, 45, 46, 47].contains(n))
            .map(|n| format!("frame_{n:04}.png"))
            .collect();
        let found = run(&names);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "frame_0001-0291.png");
        assert_eq!(found[0].files.len(), 287);
        assert_eq!(found[0].missing, [(12, 12), (45, 47)]);
        assert_eq!(found[0].missing_count(), 4);
        assert_eq!(found[0].missing_text(), "0012, 0045-0047");
    }

    #[test]
    fn photos_are_not_frames() {
        let photos = |name: &str, first, pad| {
            Found { name: name.into(), files: vec![], first, last: first + 9, pad, missing: vec![] }.is_photos()
        };
        assert!(photos("IMG_1234-1243.JPG", 1234, 4));
        assert!(photos("IMG_1234-1243.png", 1234, 4));
        assert!(photos("holiday 1-10.png", 1, 1));
        assert!(photos("shot_0001-0010.jpg", 1, 4));
        assert!(!photos("0001-0010.png", 1, 4));
        assert!(!photos("render_1000-1009.exr", 1000, 1));
    }

    #[test]
    fn padding_rolls_over() {
        let names: Vec<_> = (9990..=10010).map(|n| format!("a.{n:04}.exr")).collect();
        assert_eq!(run(&names)[0].name, "a.9990-10010.exr");
        let names: Vec<_> = (990..=1010).map(|n| format!("a.{n:04}.exr")).collect();
        assert_eq!(run(&names)[0].name, "a.0990-1010.exr");
        let names: Vec<_> = (0..=12).map(|n| format!("a{n}.exr")).collect();
        let found = run(&names);
        assert_eq!((found.len(), found[0].name.as_str()), (1, "a0-12.exr"));
    }

    #[test]
    fn different_padding_stays_apart() {
        let names: Vec<_> =
            (1..=5).flat_map(|n| [format!("a_{n}.png"), format!("a_{n:03}.png")]).collect();
        let found: Vec<_> = run(&names).into_iter().map(|f| f.name).collect();
        assert_eq!(found, ["a_001-005.png", "a_1-5.png"]);
    }

    #[test]
    fn number_before_a_suffix() {
        let names: Vec<_> = (1..=5).map(|n| format!("frame_{n:04}_v2.png")).collect();
        assert_eq!(run(&names)[0].name, "frame_0001-0005_v2.png");
    }

    #[test]
    fn shots_and_layers_are_separate() {
        let names: Vec<_> = (1..=4)
            .flat_map(|n| [format!("sh010_bg.{n:04}.exr"), format!("sh020_bg.{n:04}.exr")])
            .collect();
        let found: Vec<_> = run(&names).into_iter().map(|f| f.name).collect();
        assert_eq!(found, ["sh010_bg.0001-0004.exr", "sh020_bg.0001-0004.exr"]);
    }

    #[test]
    fn ignores_non_sequences() {
        let names = [
            "a_1.png", "a_2.png", // too few
            "log_1.txt", "log_2.txt", "log_3.txt", // not images
            "x_20240101.png", "x_20240102.png", "x_20240103.png", // dates
            "y_1.png", "y_5000.png", "y_90000.png", // unrelated numbers
            "plain.png", "1", ".png", "é.png",
        ]
        .map(String::from);
        assert_eq!(run(&names), []);
    }

    #[test]
    fn stray_far_frame_is_split_off() {
        let mut names: Vec<_> = (1..=50).map(|n| format!("f{n:05}.png")).collect();
        names.push("f90000.png".into());
        let found = run(&names);
        assert_eq!((found.len(), found[0].name.as_str()), (1, "f00001-00050.png"));
    }
}
