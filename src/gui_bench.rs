//! Drives the real window through loading, scrolling and filtering, and prints
//! what a user would experience. Started with `fastfiles --bench <folder>`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::app::{Action, FastFiles};
use crate::views::format_count;
use crate::winfs;

const LOADS: usize = 15;
const SCROLL_FRAMES: usize = 300;
/// Repeated to see whether memory levels off.
const GRID_PASSES: usize = 6;
const FILTER: &str = "frame_01";

enum Phase {
    WarmUp(usize),
    /// Waiting for the folder. `drawn` once its rows were part of a frame.
    Load { since: Instant, drawn: bool },
    Leave,
    Scroll { grid: bool, frame: usize },
    Filter { typed: usize, since: Instant, waiting: bool },
    Done,
}

pub struct GuiBench {
    dir: PathBuf,
    phase: Phase,
    last_frame: Instant,
    click_to_screen: Vec<Duration>,
    background: Vec<Duration>,
    load_gaps: Vec<Duration>,
    list_cpu: Vec<Duration>,
    grid_cpu: Vec<Duration>,
    grid_gaps: Vec<Duration>,
    grid_passes: usize,
    filter: Vec<Duration>,
    memory: Vec<(&'static str, usize)>,
}

fn line(name: &str, samples: &mut [Duration]) {
    samples.sort_unstable();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let at = |q: f64| ms(samples[((samples.len() - 1) as f64 * q).round() as usize]);
    println!(
        "{name:<44} median {:>7.2} ms   p95 {:>7.2} ms   worst {:>7.2} ms   (n={})",
        at(0.5),
        at(0.95),
        at(1.0),
        samples.len()
    );
}

impl GuiBench {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            phase: Phase::WarmUp(0),
            last_frame: Instant::now(),
            click_to_screen: Vec::new(),
            background: Vec::new(),
            load_gaps: Vec::new(),
            list_cpu: Vec::new(),
            grid_cpu: Vec::new(),
            grid_gaps: Vec::new(),
            grid_passes: 0,
            filter: Vec::new(),
            memory: Vec::new(),
        }
    }

    /// Runs at the start of a frame, when the previous one has been presented.
    pub fn before(&mut self, app: &mut FastFiles, ctx: &egui::Context, cpu: Option<f32>) {
        ctx.request_repaint();
        let now = Instant::now();
        let gap = now - std::mem::replace(&mut self.last_frame, now);
        let cpu = Duration::from_secs_f32(cpu.unwrap_or(0.0));
        let env = app.env.clone();

        match &mut self.phase {
            Phase::WarmUp(frames) => {
                *frames += 1;
                if *frames > 60 {
                    self.memory.push(("empty window", winfs::memory_usage().0));
                    self.phase = Phase::Leave;
                }
            }
            Phase::Leave => {
                app.act(Action::Navigate(self.dir.clone()));
                self.phase = Phase::Load { since: now, drawn: false };
            }
            Phase::Load { since, drawn } => {
                self.load_gaps.push(gap);
                if *drawn {
                    self.click_to_screen.push(now - *since);
                    if self.click_to_screen.len() < LOADS {
                        app.act(Action::Navigate(PathBuf::from("C:\\")));
                        self.phase = Phase::Leave;
                    } else {
                        self.memory.push(("after loading", winfs::memory_usage().0));
                        // Scroll through all files, not just the few sequence rows.
                        app.tab().params.group_sequences = false;
                        app.tab().update_view(&env);
                        self.phase = Phase::Scroll { grid: false, frame: 0 };
                    }
                }
            }
            Phase::Scroll { grid, frame } => {
                // The first frames still belong to the previous phase.
                if *frame > 3 {
                    if *grid {
                        self.grid_cpu.push(cpu);
                        self.grid_gaps.push(gap);
                    } else {
                        self.list_cpu.push(cpu);
                    }
                }
                *frame += 1;
                let tab = app.tab();
                tab.grid = *grid;
                tab.force_scroll = Some(*frame as f32 / SCROLL_FRAMES as f32);
                if *frame >= SCROLL_FRAMES {
                    tab.force_scroll = None;
                    let name = if *grid { "after grid pass" } else { "after list scroll" };
                    self.memory.push((name, winfs::memory_usage().0));
                    if *grid {
                        self.grid_passes += 1;
                    }
                    self.phase = if self.grid_passes == GRID_PASSES {
                        tab.grid = false;
                        tab.params.group_sequences = true;
                        Phase::Filter { typed: 0, since: now, waiting: false }
                    } else {
                        Phase::Scroll { grid: true, frame: 0 }
                    };
                }
            }
            Phase::Filter { typed, since, waiting } => {
                if *waiting {
                    return;
                }
                if *typed > 0 {
                    self.filter.push(now - *since);
                }
                if *typed == FILTER.len() {
                    self.phase = Phase::Done;
                    self.report(app);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
                *typed += 1;
                *since = now;
                *waiting = true;
                app.tab().params.filter = FILTER[..*typed].into();
                app.tab().update_view(&env);
            }
            Phase::Done => {}
        }
    }

    /// Runs after the app has drawn its frame.
    pub fn after(&mut self, app: &mut FastFiles) {
        let tab = app.tab();
        match &mut self.phase {
            Phase::Load { drawn, .. } if !*drawn && !tab.loading => {
                *drawn = true;
                self.background.push(tab.stats.map(|s| s.total()).unwrap_or_default());
            }
            Phase::Filter { waiting, .. } => *waiting = tab.view_pending(),
            _ => {}
        }
    }

    fn report(&mut self, app: &mut FastFiles) {
        let thumbs = app.thumbs.ready_count();
        let folder = &app.tab().folder;
        println!("Window benchmark: {} files", format_count(folder.entries.len()));
        line("Click to files on screen", &mut self.click_to_screen);
        line("  of which background loading", &mut self.background);
        line("Time between frames while loading", &mut self.load_gaps);
        line("List scroll, CPU per frame", &mut self.list_cpu);
        line("Grid scroll with thumbnails, CPU per frame", &mut self.grid_cpu);
        line("Grid scroll, time between frames", &mut self.grid_gaps);
        line("Filter keystroke to result on screen", &mut self.filter);
        println!("Thumbnails in cache: {thumbs}");
        for (name, bytes) in &self.memory {
            println!("Memory, {name}: {} MB", bytes >> 20);
        }
        println!("Memory, peak: {} MB", winfs::memory_usage().1 >> 20);
    }
}
