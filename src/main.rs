#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use eframe::egui;
use eframe::egui_wgpu::{SurfaceErrorAction, WgpuConfiguration};
use eframe::wgpu::rwh::{HasWindowHandle, RawWindowHandle};
use fastfiles::app::{FastFiles, Options};
use fastfiles::window::Placement;
use fastfiles::{fileops, gallery, gui_bench::GuiBench, settings, theme, window, winfs};

struct App {
    files: FastFiles,
    bench: Option<GuiBench>,
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        self.files.before_frame(ctx, input);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if let Some(bench) = &mut self.bench {
            bench.before(&mut self.files, ui.ctx(), frame.info().cpu_usage);
        }
        self.files.draw(ui);
        if let Some(bench) = &mut self.bench {
            bench.after(&mut self.files);
        }
    }

    /// Solid. The default of eframe is slightly transparent.
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        theme::colors().background.to_normalized_gamma_f32()
    }
}

fn window_handle(cc: &eframe::CreationContext<'_>) -> isize {
    match cc.window_handle().map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
        _ => 0,
    }
}

static CONTEXT: OnceLock<egui::Context> = OnceLock::new();

/// OpenGL goes through the normal desktop surface. Vulkan and DirectX windows get
/// moved in and out of a hardware overlay by Windows, and AMD's driver keeps a
/// thread spinning for them at 100% of a core.
fn native_options(renderer: eframe::Renderer) -> eframe::NativeOptions {
    let mut wgpu = WgpuConfiguration::default();
    let usual = wgpu.on_surface_status.clone();
    // Only for the fallback: a frame that could not be shown is drawn again.
    wgpu.on_surface_status = Arc::new(move |status| {
        let action = usual(status);
        if matches!(action, SurfaceErrorAction::SkipFrame)
            && let Some(ctx) = CONTEXT.get()
        {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }
        action
    });
    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("FastFiles")
            // Empty, so eframe does not set its own logo. See `winfs::set_window_icon`.
            .with_icon(egui::IconData::default())
            .with_transparent(false)
            // Not that of winit, see `drag`.
            .with_drag_and_drop(false)
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([640.0, 360.0]),
        renderer,
        wgpu_options: wgpu,
        ..Default::default()
    };
    options.glow_options.vsync = true;
    options
}

/// fastfiles [folder…]            one tab per folder, also ::ThisPC and ::Network
/// fastfiles <photo>              open its folder, with the photo in the viewer
/// fastfiles --bench <folder>     measure loading and scrolling, print, and quit
/// fastfiles --settings <file> …  use another settings file, for trying things out
/// fastfiles --dx12 …             draw with DirectX 12 instead of OpenGL
fn main() -> eframe::Result {
    winfs::disable_error_dialogs();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut flag = |name: &str| {
        let at = args.iter().position(|a| a == name);
        at.map(|at| args.remove(at)).is_some()
    };
    let (bench, dx12) = (flag("--bench"), flag("--dx12"));
    let mut settings_file = settings::default_file();
    if args.first().is_some_and(|a| a == "--settings") && args.len() > 1 {
        settings_file = Some(PathBuf::from(&args[1]));
        args.drain(..2);
    }
    let mut at: Option<Placement> = None;
    if args.first().is_some_and(|a| a == "--window") && args.len() > 1 {
        at = serde_json::from_str(&args[1]).ok();
        args.drain(..2);
    }
    let paths: Vec<PathBuf> = args.iter().filter_map(|a| winfs::parse_typed_path(a)).collect();

    let run = |renderer: eframe::Renderer| {
        let (paths, settings_file) = (paths.clone(), settings_file.clone());
        let create = move |cc: &eframe::CreationContext<'_>| {
            let window = window_handle(cc);
            let _ = CONTEXT.set(cc.egui_ctx.clone());
            // The icon embedded in the exe, for the title bar and the taskbar.
            winfs::set_window_icon(window);
            let (start, bench) = match (bench, paths.first()) {
                (true, Some(dir)) => {
                    (vec![PathBuf::from("C:\\")], Some(GuiBench::new(dir.clone())))
                }
                _ => (paths, None),
            };
            let options = Options {
                paths: start,
                settings_file,
                live_places: true,
                window,
                restore: true,
                at,
                read_only: bench.is_some(),
            };
            if let Some(file) = &options.settings_file {
                gallery::remember_dates_in(file.with_file_name("photo-dates.bin"));
            }
            let files = FastFiles::new(&cc.egui_ctx, options);
            window::attach(window, files.shortcuts());
            files.accept_drops();
            files.place_window();
            Ok(Box::new(App { files, bench }) as Box<dyn eframe::App>)
        };
        eframe::run_native("FastFiles", native_options(renderer), Box::new(create))
    };
    let result = match run(if dx12 { eframe::Renderer::Wgpu } else { eframe::Renderer::Glow }) {
        // Without a working OpenGL driver the window never opened.
        Err(eframe::Error::Glutin(_) | eframe::Error::NoGlutinConfigs(..) | eframe::Error::OpenGL(_)) => {
            run(eframe::Renderer::Wgpu)
        }
        result => result,
    };
    // Closing the window must not cut off a copy halfway.
    fileops::wait();
    result
}
