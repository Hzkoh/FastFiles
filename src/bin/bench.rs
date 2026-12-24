//! bench gen <new folder> [count]   create a test folder
//! bench load <folder> [runs]       time loading, sorting and filtering, without a window
//! bench places [network]           print what the sidebar finds in Windows, and how long it takes

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use fastfiles::folder::{SortBy, ViewParams, compute_view, load};
use rayon::prelude::*;

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["gen", dir] => generate(Path::new(dir), 50_000),
        ["gen", dir, count] => generate(Path::new(dir), count.parse().expect("count")),
        ["load", dir] => measure(Path::new(dir), 30),
        ["load", dir, runs] => measure(Path::new(dir), runs.parse().expect("runs")),
        ["places"] => places_report(false),
        ["places", "network"] => places_report(true),
        _ => {
            eprintln!("usage: bench places [network] | bench gen <new folder> [count] | bench load <folder> [runs]");
            std::process::exit(2);
        }
    }
}

fn places_report(network: bool) -> std::io::Result<()> {
    use fastfiles::places;
    fn show(name: &str, find: impl FnOnce() -> Vec<places::Place>) -> Vec<places::Place> {
        let start = Instant::now();
        let found = find();
        println!("{name}: {} in {:.0} ms", found.len(), start.elapsed().as_secs_f64() * 1000.0);
        for place in &found {
            println!("    {:?}  {}  ->  {}", place.kind, place.label, place.path.display());
        }
        found
    }
    show("Top", places::top);
    show("Cloud", places::cloud);
    show("Windows pins", || places::windows_pins().expect("pins"));
    show("Music", || places::music().into_iter().collect());
    show("Linux", places::distros);
    for place in show("This PC", places::this_pc) {
        let start = Instant::now();
        let found = places::probe(&place);
        println!("    {} is {found:?} after {:.0} ms", place.label, start.elapsed().as_secs_f64() * 1000.0);
    }
    if network {
        println!("Media servers: {:?}", fastfiles::network::media_servers());
        let start = Instant::now();
        fastfiles::network::discover(|d| {
            println!("{:.1} s  {:?}  {}  {}  {:?}", start.elapsed().as_secs_f64(), d.group, d.name, d.ip, d.web);
        });
        println!("Search finished after {:.1} s", start.elapsed().as_secs_f64());
    }
    Ok(())
}

enum Kind {
    Frame(u32),
    Photo(u32),
    Other,
}

/// Real PNG frames in sequences with gaps, real JPEG photos, and small other files.
fn generate(dir: &Path, count: usize) -> std::io::Result<()> {
    if dir.exists() {
        eprintln!("{} already exists. Choose a new folder.", dir.display());
        std::process::exit(2);
    }
    std::fs::create_dir_all(dir)?;

    let mut files: Vec<(String, Kind)> = Vec::new();
    for n in (1..=291).filter(|n| ![12, 45, 46, 47].contains(n)) {
        files.push((format!("frame_{n:04}.png"), Kind::Frame(n)));
    }
    for shot in 1..=12 {
        for n in (1001..=3500).filter(|n| n % 97 != shot) {
            files.push((format!("shot{:03}_beauty.{n}.png", shot * 10), Kind::Frame(n)));
        }
    }
    for n in 0..600u32 {
        files.push((format!("photo {:07x}.jpg", n.wrapping_mul(2_654_435_761) >> 4), Kind::Photo(n)));
    }
    const EXTENSIONS: [&str; 8] = ["txt", "pdf", "docx", "mp4", "wav", "json", "zip", "blend"];
    const WORDS: [&str; 8] =
        ["Report", "notes", "Invoice", "render log", "Übersicht", "scene", "backup", "draft"];
    for n in 0.. {
        if files.len() >= count {
            break;
        }
        let name = format!("{} {n}.{}", WORDS[n % 8], EXTENSIONS[n / 8 % 8]);
        files.push((name, Kind::Other));
    }
    files.truncate(count);

    let start = Instant::now();
    files.par_iter().try_for_each(|(name, kind)| {
        let path = dir.join(name);
        match kind {
            Kind::Frame(n) => picture(320, 180, *n).save(path).map_err(std::io::Error::other),
            Kind::Photo(n) => picture(1600, 900, *n).save(path).map_err(std::io::Error::other),
            Kind::Other => std::fs::write(path, name.repeat(name.len() % 40)),
        }
    })?;
    println!("Created {} files in {:.1} s", files.len(), start.elapsed().as_secs_f32());
    Ok(())
}

fn picture(width: u32, height: u32, n: u32) -> image::RgbImage {
    let center = (width * (n % 100) / 100, height / 2);
    image::RgbImage::from_fn(width, height, |x, y| {
        let near = x.abs_diff(center.0) < height / 6 && y.abs_diff(center.1) < height / 6;
        if near {
            image::Rgb([250, 210, 90])
        } else {
            image::Rgb([(n * 7 % 200) as u8, (y * 160 / height) as u8, (x * 200 / width) as u8])
        }
    })
}

fn measure(dir: &Path, runs: usize) -> std::io::Result<()> {
    let dir: PathBuf = std::path::absolute(dir)?;
    let params = ViewParams::default();
    let cancel = AtomicBool::new(false);
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;

    let first = load(&dir, &params, &cancel, |_| ())?;
    println!(
        "{} files, {} sequences, {} rows shown",
        first.folder.entries.len(),
        first.folder.sequences.len(),
        first.view.order.len()
    );
    println!("First load: {:.2} ms", ms(first.stats.total()));

    let mut stats: Vec<_> = (0..runs)
        .map(|_| load(&dir, &params, &cancel, |_| ()).map(|l| l.stats))
        .collect::<Result<_, _>>()?;
    stats.sort_unstable_by_key(|s| s.total());
    let median = stats[runs / 2];
    println!(
        "Load, median of {runs}: {:.2} ms  (read folder {:.2}, sequences + sort keys {:.2}, sort {:.2})",
        ms(median.total()),
        ms(median.scan),
        ms(median.build),
        ms(median.view)
    );
    println!("Load, fastest {:.2} ms, slowest {:.2} ms", ms(stats[0].total()), ms(stats[runs - 1].total()));

    // For comparison: the usual way, one std::fs entry at a time.
    let mut std_times: Vec<Duration> = (0..runs)
        .map(|_| {
            let start = Instant::now();
            let list: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .filter_map(|e| Some((e.file_name(), e.metadata().ok()?.len())))
                .collect();
            assert_eq!(list.len(), first.folder.entries.len());
            start.elapsed()
        })
        .collect();
    std_times.sort_unstable();
    println!("Only listing with std::fs::read_dir, median: {:.2} ms", ms(std_times[runs / 2]));

    let time = |name: &str, params: ViewParams| {
        let mut times: Vec<Duration> = (0..runs)
            .map(|_| {
                let start = Instant::now();
                std::hint::black_box(compute_view(&first.folder, &params));
                start.elapsed()
            })
            .collect();
        times.sort_unstable();
        println!("{name:<44} {:>6.2} ms", ms(times[runs / 2]));
    };
    let flat = ViewParams { group_sequences: false, ..Default::default() };
    time("Sort all by name", flat.clone());
    time("Sort all by size", ViewParams { sort: SortBy::Size, ..flat.clone() });
    time("Sort all by date", ViewParams { sort: SortBy::Modified, ..flat.clone() });
    time("Filter \"port 1\"", ViewParams { filter: "port 1".into(), ..flat.clone() });
    time("Filter \"*.png\"", ViewParams { filter: "*.png".into(), ..flat });
    Ok(())
}
