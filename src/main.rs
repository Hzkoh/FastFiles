#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;

use eframe::egui;
use eframe::wgpu::rwh::{HasWindowHandle, RawWindowHandle};
use fastfiles::app::{FastFiles, Options};
use fastfiles::{gui_bench::GuiBench, settings, winfs};

struct App {
    files: FastFiles,
    bench: Option<GuiBench>,
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if let Some(bench) = &mut self.bench {
            bench.before(&mut self.files, ui.ctx(), frame.info().cpu_usage);
        }
        self.files.draw(ui);
        if let Some(bench) = &mut self.bench {
            bench.after(&mut self.files);
        }
    }
}

fn window_handle(cc: &eframe::CreationContext<'_>) -> isize {
    match cc.window_handle().map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
        _ => 0,
    }
}

/// fastfiles [folder…]            one tab per folder, also ::ThisPC and ::Network
/// fastfiles --bench <folder>     measure loading and scrolling, print, and quit
/// fastfiles --settings <file> …  use another settings file, for trying things out
fn main() -> eframe::Result {
    winfs::disable_error_dialogs();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let bench = args.first().is_some_and(|a| a == "--bench");
    if bench {
        args.remove(0);
    }
    let mut settings_file = settings::default_file();
    if args.first().is_some_and(|a| a == "--settings") && args.len() > 1 {
        settings_file = Some(PathBuf::from(&args[1]));
        args.drain(..2);
    }
    let paths: Vec<PathBuf> = args.iter().filter_map(|a| winfs::parse_typed_path(a)).collect();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("FastFiles")
            // Empty, so eframe does not set its own logo. See `winfs::set_window_icon`.
            .with_icon(egui::IconData::default())
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([640.0, 360.0]),
        ..Default::default()
    };
    eframe::run_native(
        "FastFiles",
        options,
        Box::new(move |cc| {
            let window = window_handle(cc);
            // The icon embedded in the exe, for the title bar and the taskbar.
            winfs::set_window_icon(window);
            let (start, bench) = match (bench, paths.first()) {
                (true, Some(dir)) => {
                    (vec![PathBuf::from("C:\\")], Some(GuiBench::new(dir.clone())))
                }
                _ => (paths, None),
            };
            let options = Options { paths: start, settings_file, live_places: true, window };
            Ok(Box::new(App { files: FastFiles::new(&cc.egui_ctx, options), bench }))
        }),
    )
}
