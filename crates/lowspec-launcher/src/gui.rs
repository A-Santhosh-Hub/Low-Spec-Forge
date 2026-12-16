use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Color32, CornerRadius, FontId, Frame, Pos2, RichText, ScrollArea, Stroke, Vec2,
};

use crate::optimizer::{
    self, BenchmarkRun, CompressionOptions, LibraryEntry, LiveTelemetry,
};
use crate::scanner::{self, DiscoveredGame, GameAnalysis};
use crate::{game_boost, hdd_boost};
use crate::sysinfo::{self, HardwareProfile};

enum BgEvent {
    Hardware(HardwareProfile),
    Benchmark(Result<BenchmarkRun, String>),
    Log(String),
    PrefetchProgress(u64, u64),
    /// Prefetch finished (message, start the game now?).
    PrefetchDone(Option<String>, bool),
}

pub struct LowSpecApp {
    hardware: HardwareProfile,
    discovered: Vec<DiscoveredGame>,
    library: Vec<LibraryEntry>,
    exe_path: String,
    analysis: Option<GameAnalysis>,
    analysis_error: Option<String>,

    render_scale_pct: u32,
    mip_lod_bias_tenths: u32,
    min_mip_lod_tenths: u32,
    point_filter: bool,
    cas_sharpen: bool,
    disable_shadows: bool,
    disable_msaa: bool,
    unlock_vsync: bool,
    high_gpu_priority: bool,
    high_power_plan: bool,
    force_display_res: bool,
    install_dx11_proxy: bool,
    show_fps_overlay: bool,
    fps_cap: u32,
    proxy_upscale: bool,
    sharpness_pct: u32,
    hdd_boost: bool,
    prefetch_cap_gb: u32,
    session_boost: bool,
    prefetch_before_launch: bool,
    system_tweaks: bool,
    /// (done, total) bytes while the HDD booster preloads before a launch.
    prefetch: Option<(u64, u64)>,
    prefetch_cancel: Arc<AtomicBool>,
    pending_launch_arg: Option<String>,

    benchmark: Option<BenchmarkRun>,
    benchmark_running: bool,
    fps_history: Vec<f64>,
    telemetry: LiveTelemetry,
    last_telemetry_poll: Instant,

    logs: Vec<String>,
    tx: Sender<BgEvent>,
    rx: Receiver<BgEvent>,
}

impl LowSpecApp {
    pub fn new(cc: &eframe::CreationContext<'_>, initial_exe: Option<String>) -> Self {
        configure_dark_theme(&cc.egui_ctx);

        let (tx, rx) = mpsc::channel();
        let hardware = sysinfo::probe_hardware();
        let demo = optimizer::sibling_tool("lowspec-demo.exe");
        let discovered = scanner::discover_games(demo.as_deref());
        let library = optimizer::load_library();

        let mut app = Self {
            render_scale_pct: 100,
            mip_lod_bias_tenths: 0,
            min_mip_lod_tenths: 0,
            point_filter: false,
            hardware,
            discovered,
            library,
            exe_path: String::new(),
            analysis: None,
            analysis_error: None,
            cas_sharpen: true,
            disable_shadows: true,
            disable_msaa: true,
            unlock_vsync: true,
            high_gpu_priority: true,
            high_power_plan: true,
            // Changing the desktop resolution is a last resort (blurry, moves windows around).
            force_display_res: false,
            install_dx11_proxy: true,
            // A topmost overlay window over a game can knock it out of independent flip.
            show_fps_overlay: false,
            fps_cap: 60,
            proxy_upscale: false,
            sharpness_pct: 50,
            hdd_boost: true,
            prefetch_cap_gb: 4,
            session_boost: true,
            prefetch_before_launch: false,
            system_tweaks: true,
            prefetch: None,
            prefetch_cancel: Arc::new(AtomicBool::new(false)),
            pending_launch_arg: None,
            benchmark: None,
            benchmark_running: false,
            fps_history: Vec::new(),
            telemetry: LiveTelemetry {
                demo_stats: None,
                proxy_stats: None,
            },
            last_telemetry_poll: Instant::now() - Duration::from_secs(5),
            logs: Vec::new(),
            tx,
            rx,
        };

        app.push_log(format!(
            "LowSpecForge initialized | GPU: {} ({} MB VRAM) | RAM: {:.1} / {:.1} GB free",
            app.hardware.gpu_name,
            app.hardware.vram_mb,
            app.hardware.available_ram_gb,
            app.hardware.total_ram_gb
        ));

        if let Some(arg_exe) = initial_exe.filter(|s| !s.trim().is_empty()) {
            app.exe_path = arg_exe;
            app.run_analyze();
        } else if let Some(saved) = app
            .library
            .iter()
            .rev()
            .find(|e| std::path::Path::new(&e.exe_path).is_file())
        {
            app.exe_path = saved.exe_path.clone();
            app.run_analyze();
        } else if let Some(first) = app.discovered.first() {
            app.exe_path = first.exe_path.clone();
            app.run_analyze();
        }
        crate::hud::update_hud_target(app.show_fps_overlay, Some(app.exe_path.clone()));

        app
    }

    fn push_log(&mut self, msg: impl Into<String>) {
        let entry = format!("[#{}] {}", self.logs.len() + 1, msg.into());
        self.logs.push(entry);
        if self.logs.len() > 200 {
            self.logs.remove(0);
        }
    }

    fn run_analyze(&mut self) {
        let target = self.exe_path.trim().to_string();
        if target.is_empty() {
            return;
        }
        match scanner::analyze_exe(&target) {
            Ok(a) => {
                self.push_log(format!(
                    "Analyzed {} ({}, {}) — Engine: {}",
                    a.exe_name, a.arch, a.size_mb, a.detected_engine
                ));
                self.analysis = Some(a);
                self.analysis_error = None;
                crate::hud::update_hud_target(self.show_fps_overlay, Some(target));
            }
            Err(e) => {
                self.push_log(format!("Analyze error: {e}"));
                self.analysis = None;
                self.analysis_error = Some(e);
            }
        }
    }

    fn set_preset(
        &mut self,
        scale: u32,
        mip_tenths: u32,
        min_lod_tenths: u32,
        point_filter: bool,
        cas: bool,
        shadows: bool,
        msaa: bool,
        power_plan: bool,
    ) {
        self.render_scale_pct = scale;
        self.mip_lod_bias_tenths = mip_tenths;
        self.min_mip_lod_tenths = min_lod_tenths;
        self.point_filter = point_filter;
        self.cas_sharpen = cas;
        self.disable_shadows = shadows;
        self.disable_msaa = msaa;
        self.high_power_plan = power_plan;
        self.push_log(format!(
            "Selected preset: {scale}% scale, MipLOD +{:.1}, MinLOD {:.1}, PointFilter={point_filter}, PowerBoost={power_plan}",
            mip_tenths as f32 / 10.0,
            min_lod_tenths as f32 / 10.0,
        ));
    }

    fn apply_compression(&mut self) {
        let opts = CompressionOptions {
            exe_path: self.exe_path.clone(),
            render_scale: self.render_scale_pct as f32 / 100.0,
            mip_lod_bias: self.mip_lod_bias_tenths as f32 / 10.0,
            min_mip_lod: self.min_mip_lod_tenths as f32 / 10.0,
            fast_filter: if self.point_filter { 2 } else { 0 },
            disable_shadows: self.disable_shadows,
            cas_sharpen: self.cas_sharpen,
            install_dx11_proxy: self.install_dx11_proxy,
            disable_msaa: self.disable_msaa,
            unlock_vsync: self.unlock_vsync,
            high_gpu_priority: self.high_gpu_priority,
            high_power_plan: self.high_power_plan,
            force_display_res: self.force_display_res,
            fps_cap: self.fps_cap as f32,
            proxy_upscale: self.proxy_upscale,
            sharpness: self.sharpness_pct as f32 / 100.0,
            hdd_boost: self.hdd_boost,
            prefetch_cap_mb: self.prefetch_cap_gb as u64 * 1024,
            session_boost: self.session_boost,
            prefetch_before_launch: self.prefetch_before_launch,
            system_tweaks: self.system_tweaks,
        };
        match optimizer::apply_compression(&opts) {
            Ok(res) => {
                self.push_log(res.message);
                for act in res.actions {
                    self.push_log(format!("  • {act}"));
                }
                self.library = optimizer::load_library();
                self.run_analyze();
            }
            Err(e) => self.push_log(format!("Compression failed: {e}")),
        }
    }

    fn restore_original(&mut self) {
        match optimizer::restore_original(&self.exe_path) {
            Ok(res) => {
                self.push_log(res.message);
                for act in res.actions {
                    self.push_log(format!("  • {act}"));
                }
                self.library = optimizer::load_library();
                self.run_analyze();
            }
            Err(e) => self.push_log(format!("Restore failed: {e}")),
        }
    }

    /// Launch = HDD prefetch (before, or alongside at low disk priority) -> start the game ->
    /// session boost watcher.
    fn launch_selected(&mut self, mode_arg: Option<&str>) {
        if self.prefetch.is_some() {
            return;
        }
        let ls = optimizer::launch_settings(&self.exe_path);
        if !ls.hdd_boost || mode_arg.is_some() {
            self.start_game(mode_arg.map(str::to_string));
            return;
        }
        let before = ls.prefetch_before_launch;
        if before {
            self.pending_launch_arg = mode_arg.map(str::to_string);
        } else {
            self.start_game(mode_arg.map(str::to_string));
        }
        self.prefetch = Some((0, 0));
        self.prefetch_cancel.store(false, Ordering::Relaxed);
        let cancel = self.prefetch_cancel.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            if !before {
                // Let Game Boost trim background apps first: that RAM becomes cache budget.
                thread::sleep(Duration::from_secs(4));
            }
            let log_tx = tx.clone();
            let plan = optimizer::prefetch_plan_for(&ls, &move |m| {
                let _ = log_tx.send(BgEvent::Log(m));
            });
            let msg = plan.map(|plan| {
                let mut last = Instant::now();
                let r = hdd_boost::run(&plan, &cancel, !before, |done, total| {
                    if last.elapsed() > Duration::from_millis(200) {
                        last = Instant::now();
                        let _ = tx.send(BgEvent::PrefetchProgress(done, total));
                    }
                });
                format!(
                    "HDD Booster: {} {} MB in {:.1} s ({:.0} MB/s)",
                    if r.cancelled {
                        "stopped after"
                    } else if r.stepped_aside {
                        "game started streaming; stepped aside after"
                    } else {
                        "preloaded"
                    },
                    r.bytes >> 20,
                    r.seconds,
                    r.mb_per_s
                )
            });
            let _ = tx.send(BgEvent::PrefetchDone(msg, before));
        });
    }

    fn start_game(&mut self, mode_arg: Option<String>) {
        match optimizer::launch_game(&self.exe_path, mode_arg.as_deref()) {
            Ok(msg) => {
                self.push_log(msg);
                let ls = optimizer::launch_settings(&self.exe_path);
                if mode_arg.is_none() {
                    let tx = self.tx.clone();
                    game_boost::spawn_session_watcher(self.exe_path.clone().into(), ls.session_boost, move |m| {
                        let _ = tx.send(BgEvent::Log(m));
                    });
                }
            }
            Err(e) => self.push_log(format!("Launch error: {e}")),
        }
    }

    fn start_benchmark(&mut self, ctx: &egui::Context) {
        if self.benchmark_running {
            return;
        }
        self.benchmark_running = true;
        let scale = self.render_scale_pct as f32 / 100.0;
        self.push_log(format!(
            "Starting live GPU benchmark (High-Spec 100% vs Compressed {:.0}% + HLSL CAS)...",
            scale * 100.0
        ));
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let res = optimizer::run_benchmark(scale);
            let _ = tx.send(BgEvent::Benchmark(res));
            ctx.request_repaint();
        });
    }

    fn refresh_hardware(&mut self, ctx: &egui::Context) {
        self.push_log("Refreshing hardware & background RAM usage...");
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let hw = sysinfo::probe_hardware();
            let _ = tx.send(BgEvent::Hardware(hw));
            ctx.request_repaint();
        });
    }

    fn poll_background(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                BgEvent::Hardware(hw) => {
                    self.push_log(format!(
                        "Hardware refreshed | Free RAM: {:.1} / {:.1} GB",
                        hw.available_ram_gb, hw.total_ram_gb
                    ));
                    self.hardware = hw;
                }
                BgEvent::Log(m) => self.push_log(m),
                BgEvent::PrefetchProgress(done, total) => self.prefetch = Some((done, total)),
                BgEvent::PrefetchDone(msg, launch) => {
                    self.prefetch = None;
                    if let Some(m) = msg {
                        self.push_log(m);
                    }
                    if launch {
                        let arg = self.pending_launch_arg.take();
                        self.start_game(arg);
                    }
                }
                BgEvent::Benchmark(res) => {
                    self.benchmark_running = false;
                    match res {
                        Ok(b) => {
                            self.push_log(format!(
                                "Benchmark done | High: {:.1} FPS ({}, {:.2} ms) -> Compressed: {:.1} FPS ({}, {:.2} ms) | Gain: {:+.1}% | DX11 Samplers: {}",
                                b.high_fps,
                                b.high_res,
                                b.high_frame_ms,
                                b.compressed_fps,
                                b.compressed_res,
                                b.compressed_frame_ms,
                                b.speedup_percent,
                                b.proxy_samplers_compressed
                            ));
                            self.push_fps_sample(b.high_fps);
                            self.push_fps_sample(b.compressed_fps);
                            self.benchmark = Some(b);
                        }
                        Err(e) => self.push_log(format!("Benchmark error: {e}")),
                    }
                }
            }
        }

        if self.last_telemetry_poll.elapsed() >= Duration::from_millis(500) {
            self.last_telemetry_poll = Instant::now();
            let exe_opt = if self.exe_path.trim().is_empty() {
                None
            } else {
                Some(self.exe_path.as_str())
            };
            self.telemetry = optimizer::read_telemetry(exe_opt);
            let live_fps = self
                .telemetry
                .proxy_stats
                .as_ref()
                .and_then(|v| v.get("fps"))
                .and_then(|v| v.as_f64())
                .filter(|&f| f > 0.0)
                .or_else(|| {
                    self.telemetry
                        .demo_stats
                        .as_ref()
                        .and_then(|v| v.get("fps"))
                        .and_then(|v| v.as_f64())
                        .filter(|&f| f > 0.0)
                });
            if let Some(fps) = live_fps
                && self.fps_history.last().copied() != Some(fps)
            {
                self.push_fps_sample(fps);
            }
        }
    }

    fn push_fps_sample(&mut self, fps: f64) {
        if fps <= 0.0 {
            return;
        }
        self.fps_history.push(fps);
        if self.fps_history.len() > 36 {
            self.fps_history.remove(0);
        }
    }
}

impl Drop for LowSpecApp {
    fn drop(&mut self) {
        optimizer::restore_desktop_display_mode();
    }
}

impl eframe::App for LowSpecApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_background();
        ui.ctx().request_repaint_after(Duration::from_millis(450));
        let hud_target = if self.exe_path.trim().is_empty() {
            None
        } else {
            Some(self.exe_path.clone())
        };
        crate::hud::update_hud_target(self.show_fps_overlay, hud_target);

        egui::CentralPanel::default()
            .frame(
                Frame::central_panel(ui.style())
                    .fill(Color32::from_rgb(10, 14, 22))
                    .inner_margin(16.0),
            )
            .show(ui, |ui| {
                // Header
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("LowSpecForge — Offline Game Compressor & Launcher")
                                .size(21.0)
                                .strong()
                                .color(Color32::from_rgb(241, 245, 249)),
                        );
                        ui.label(
                            RichText::new("Rust + HLSL + DirectX 11 Proxy | Native Desktop Application (No CMD / No Browser)")
                                .size(12.0)
                                .color(Color32::from_rgb(148, 163, 184)),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Refresh Hardware").clicked() {
                            self.refresh_hardware(ui.ctx());
                        }
                        badge(ui, "Offline Story-Mode Engine", Color32::from_rgb(249, 115, 22));
                    });
                });

                ui.add_space(10.0);

                // Hardware Strip
                ui.columns(4, |cols| {
                    stat_card(
                        &mut cols[0],
                        "GPU & VRAM",
                        &self.hardware.gpu_name,
                        &format!("{} MB Dedicated VRAM", self.hardware.vram_mb),
                    );
                    stat_card(
                        &mut cols[1],
                        "PROCESSOR",
                        &self.hardware.cpu_name,
                        &format!("{} Logical Cores", self.hardware.logical_cores),
                    );
                    stat_card(
                        &mut cols[2],
                        "SYSTEM RAM",
                        &format!("{:.1} GB Total", self.hardware.total_ram_gb),
                        &format!("{:.1} GB Free Now", self.hardware.available_ram_gb),
                    );
                    stat_card(
                        &mut cols[3],
                        "AUTO RECOMMENDATION",
                        &self.hardware.recommended_preset,
                        &self.hardware.bottleneck_note,
                    );
                });

                ui.add_space(10.0);

                // Main 2-column content
                ScrollArea::vertical().show(ui, |ui| {
                    ui.columns(2, |cols| {
                        self.draw_left_column(&mut cols[0]);
                        self.draw_right_column(&mut cols[1]);
                    });
                });
            });
    }
}

impl LowSpecApp {
    fn draw_left_column(&mut self, ui: &mut egui::Ui) {
        panel_card(ui, "1. Select Game Executable (.exe)", |ui| {
            ui.horizontal(|ui| {
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.exe_path)
                        .desired_width(ui.available_width() - 165.0)
                        .hint_text("Select or paste offline game .exe path..."),
                );
                if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    self.run_analyze();
                }
                if ui.button("Browse .exe...").clicked()
                    && let Some(path) = scanner::pick_exe_dialog()
                {
                    self.exe_path = path;
                    self.run_analyze();
                }
                if ui.button("Analyze").clicked() {
                    self.run_analyze();
                }
            });

            if !self.discovered.is_empty() {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Discovered:").size(11.5).color(Color32::GRAY));
                    let items = self.discovered.clone();
                    for g in items {
                        if ui.small_button(format!("{} ({})", g.name, g.source)).clicked() {
                            self.exe_path = g.exe_path;
                            self.run_analyze();
                        }
                    }
                });
            }

            if !self.library.is_empty() {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Library:").size(11.5).color(Color32::GRAY));
                    let items = self.library.clone();
                    for item in items {
                        let status = if item.compressed { "Compressed" } else { "Original" };
                        if ui.small_button(format!("{} [{}]", item.name, status)).clicked() {
                            self.exe_path = item.exe_path;
                            self.run_analyze();
                        }
                    }
                });
            }

            ui.add_space(8.0);
            inner_box(ui, |ui| {
                if let Some(a) = &self.analysis {
                    ui.label(
                        RichText::new(format!("{} ({}, {:.2} MB)", a.exe_name, a.arch, a.size_mb))
                            .strong()
                            .color(Color32::WHITE),
                    );
                    ui.label(format!("Engine: {}", a.detected_engine));
                    ui.horizontal_wrapped(|ui| {
                        for api in &a.graphics_apis {
                            badge(ui, api, Color32::from_rgb(56, 189, 248));
                        }
                        if a.anti_cheat_detected.is_empty() {
                            badge(ui, "Offline Safe", Color32::from_rgb(34, 197, 94));
                        } else {
                            badge(
                                ui,
                                &format!("Anti-Cheat: {}", a.anti_cheat_detected.join(", ")),
                                Color32::from_rgb(234, 179, 8),
                            );
                        }
                        if a.proxy_installed {
                            badge(ui, &format!("Proxy Active ({})", a.proxy_dll), Color32::from_rgb(34, 197, 94));
                        }
                    });
                    ui.label(
                        RichText::new(&a.launch_hint)
                            .size(11.5)
                            .color(Color32::from_rgb(125, 211, 252)),
                    );
                    ui.label(
                        RichText::new(format!("Install drive: {}", a.storage))
                            .size(11.5)
                            .color(if a.storage == "HDD" {
                                Color32::from_rgb(248, 113, 113)
                            } else {
                                Color32::from_rgb(134, 239, 172)
                            }),
                    );
                    if let Some(sum) = hdd_boost::profile_summary(std::path::Path::new(&a.data_dir)) {
                        ui.label(
                            RichText::new(format!("HDD Booster profile: {sum}"))
                                .size(11.5)
                                .color(Color32::from_rgb(134, 239, 172)),
                        );
                    }
                    for w in &a.warnings {
                        ui.label(
                            RichText::new(format!("⚠ {w}"))
                                .size(11.0)
                                .color(Color32::from_rgb(250, 204, 21)),
                        );
                    }
                    if !a.config_files.is_empty() {
                        ui.label(
                            RichText::new(format!(
                                "Configs ({}): {}",
                                a.config_files.len(),
                                a.config_files.iter().take(2).cloned().collect::<Vec<_>>().join(" | ")
                            ))
                            .size(11.0)
                            .color(Color32::from_rgb(148, 163, 184)),
                        );
                    }
                } else if let Some(err) = &self.analysis_error {
                    ui.label(RichText::new(err).color(Color32::from_rgb(248, 113, 113)));
                } else {
                    ui.label("Select any offline game .exe to inspect PE headers, engine, and configs.");
                }
            });
        });

        ui.add_space(10.0);

        panel_card(ui, "2. Compression & HLSL Upscaling Profile", |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Presets:").size(12.0).color(Color32::GRAY));
                if ui.small_button("Max FPS (67% res, shadows off, mip +1)").clicked() {
                    self.set_preset(67, 10, 0, false, true, true, true, true);
                }
                if ui.small_button("GTX 1650 Balanced (native, heavy FX off)").clicked() {
                    self.set_preset(100, 0, 0, false, true, false, true, true);
                }
                if ui.small_button("Quality (native, only VSync/pacing)").clicked() {
                    self.set_preset(100, 0, 0, false, false, false, false, false);
                }
            });

            let (picked_w, picked_h) = optimizer::pick_valid_display_mode(self.render_scale_pct as f32 / 100.0);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("Internal Render Scale:");
                ui.add(egui::Slider::new(&mut self.render_scale_pct, 35..=100).suffix("%"));
                ui.label(
                    RichText::new(format!("({picked_w}x{picked_h})"))
                        .size(12.0)
                        .color(Color32::from_rgb(56, 189, 248)),
                );
            });
            ui.horizontal(|ui| {
                ui.label("DX11 MipLOD Bias:   ");
                let mut bias = self.mip_lod_bias_tenths as f32 / 10.0;
                if ui
                    .add(egui::Slider::new(&mut bias, 0.0..=4.0).step_by(0.1).prefix("+"))
                    .changed()
                {
                    self.mip_lod_bias_tenths = (bias * 10.0).round() as u32;
                }
            });
            ui.horizontal(|ui| {
                ui.label("DX11 MinLOD Clamp:  ");
                let mut min_lod = self.min_mip_lod_tenths as f32 / 10.0;
                if ui
                    .add(egui::Slider::new(&mut min_lod, 0.0..=3.0).step_by(0.5))
                    .changed()
                {
                    self.min_mip_lod_tenths = (min_lod * 10.0).round() as u32;
                }
            });

            ui.horizontal(|ui| {
                ui.label("Frame Limiter (proxy):");
                ui.add(egui::Slider::new(&mut self.fps_cap, 0..=165).suffix(" fps"));
                ui.label(
                    RichText::new(if self.fps_cap == 0 { "off" } else { "even frame pacing" })
                        .size(11.5)
                        .color(Color32::GRAY),
                );
            });
            ui.checkbox(
                &mut self.proxy_upscale,
                "DX11 Proxy HLSL Upscaler (bicubic + CAS when the game renders below window size)",
            );
            if self.proxy_upscale {
                ui.horizontal(|ui| {
                    ui.label("Upscaler sharpness:");
                    ui.add(egui::Slider::new(&mut self.sharpness_pct, 0..=100).suffix("%"));
                });
            }
            ui.checkbox(&mut self.cas_sharpen, "HLSL CAS in the built-in demo benchmark");
            ui.checkbox(&mut self.disable_shadows, "Strip Heavy Shadows, Volumetric Fog & Bloom");
            ui.checkbox(&mut self.disable_msaa, "Disable MSAA & Unlock VSync in DX11 Proxy");
            ui.checkbox(&mut self.point_filter, "Force Fast Point Texture Filtering (Max FPS)");
            ui.checkbox(&mut self.force_display_res, "Force Game Resolution via Display Scaler (Boosts FPS, Restores on Exit)");
            ui.checkbox(&mut self.high_gpu_priority, "Force High-Perf dGPU + Disable FSO + High CPU Priority");
            ui.checkbox(&mut self.high_power_plan, "Switch Windows Power Plan to High Performance");
            ui.checkbox(&mut self.install_dx11_proxy, "Deploy Rust Proxy (d3d11.dll for DX11, dxgi.dll for DX12)");
            ui.checkbox(
                &mut self.hdd_boost,
                "HDD Booster: learn the blocks the game reads, preload them into RAM before launch",
            );
            if self.hdd_boost {
                ui.horizontal(|ui| {
                    ui.label("Preload up to:");
                    ui.add(egui::Slider::new(&mut self.prefetch_cap_gb, 1..=10).suffix(" GB"));
                    ui.label(
                        RichText::new(format!(
                            "(now {:.1} GB usable: free RAM - 6 GB for the game)",
                            hdd_boost::default_budget_bytes(u64::MAX >> 20) as f64 / 1_073_741_824.0
                        ))
                        .size(11.5)
                        .color(Color32::GRAY),
                    );
                });
                ui.checkbox(
                    &mut self.prefetch_before_launch,
                    "Wait for the preload before starting the game (default: preload alongside it at low disk priority)",
                );
            }
            ui.checkbox(
                &mut self.session_boost,
                "Game Boost: background apps -> low CPU / disk / RAM priority while playing (auto-restored)",
            );
            ui.checkbox(&mut self.system_tweaks, "Windows: Game DVR background recording OFF, Game Mode ON");
            ui.checkbox(&mut self.show_fps_overlay, "Show Live On-Screen FPS HUD Overlay (Always-on-Top)");

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Apply Compression").strong().color(Color32::BLACK),
                        )
                        .fill(Color32::from_rgb(249, 115, 22)),
                    )
                    .clicked()
                {
                    self.apply_compression();
                }
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Launch Compressed").strong().color(Color32::BLACK),
                        )
                        .fill(Color32::from_rgb(34, 197, 94)),
                    )
                    .clicked()
                {
                    self.launch_selected(None);
                }
                if ui.button("Restore Original").clicked() {
                    self.restore_original();
                }
            });
            if let Some((done, total)) = self.prefetch {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let frac = if total > 0 { done as f32 / total as f32 } else { 0.0 };
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .desired_width(320.0)
                            .text(format!("Preloading {} / {} MB", done >> 20, total >> 20)),
                    );
                    if ui.button(if self.pending_launch_arg.is_some() || self.prefetch_before_launch { "Skip & launch now" } else { "Stop preloading" }).clicked() {
                        self.prefetch_cancel.store(true, Ordering::Relaxed);
                    }
                });
            }
        });
    }

    fn draw_right_column(&mut self, ui: &mut egui::Ui) {
        panel_card(ui, "3. Live GPU Proof (High-Spec vs Low-Spec + HLSL CAS)", |ui| {
            ui.horizontal_wrapped(|ui| {
                let bench_label = if self.benchmark_running {
                    "Running GPU Benchmark..."
                } else {
                    "Run Live GPU Benchmark (~5s)"
                };
                if ui
                    .add_enabled(
                        !self.benchmark_running,
                        egui::Button::new(RichText::new(bench_label).strong().color(Color32::BLACK))
                            .fill(Color32::from_rgb(249, 115, 22)),
                    )
                    .clicked()
                {
                    self.start_benchmark(ui.ctx());
                }

                if ui.button("Open Live 3D Window").clicked()
                    && let Some(demo) = optimizer::sibling_tool("lowspec-demo.exe")
                {
                    self.exe_path = demo.to_string_lossy().into_owned();
                    self.apply_compression();
                    self.launch_selected(Some("--compressed"));
                    self.push_log("Tip: Press SPACE inside the 3D window to toggle High vs Compressed live!");
                }
            });

            if let Some(b) = &self.benchmark {
                ui.add_space(8.0);
                ui.columns(3, |cols| {
                    stat_card(
                        &mut cols[0],
                        "HIGH-SPEC NATIVE",
                        &format!("{:.1} FPS", b.high_fps),
                        &format!("{} ({:.2} ms)", b.high_res, b.high_frame_ms),
                    );
                    stat_card(
                        &mut cols[1],
                        "LOW-SPEC + CAS",
                        &format!("{:.1} FPS", b.compressed_fps),
                        &format!("{} ({:.2} ms)", b.compressed_res, b.compressed_frame_ms),
                    );
                    stat_card(
                        &mut cols[2],
                        "FPS GAIN",
                        &format!("{:+.1}%", b.speedup_percent),
                        &format!("DX11 Samplers: {}", b.proxy_samplers_compressed),
                    );
                });
            }

            ui.add_space(8.0);
            draw_fps_chart(ui, &self.fps_history);

            if !self.hardware.top_ram_processes.is_empty() {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Top RAM:").size(11.5).color(Color32::GRAY));
                    for p in &self.hardware.top_ram_processes {
                        badge(
                            ui,
                            &format!("{}: {} MB", p.name, p.mb),
                            Color32::from_rgb(100, 116, 139),
                        );
                    }
                });
            }
        });

        ui.add_space(10.0);

        panel_card(ui, "4. Live Activity Log & DX11 Telemetry (Inside App)", |ui| {
            inner_box(ui, |ui| {
                ScrollArea::vertical()
                    .id_salt("log_scroll")
                    .max_height(145.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for line in &self.logs {
                            ui.label(
                                RichText::new(line)
                                    .font(FontId::monospace(11.5))
                                    .color(Color32::from_rgb(203, 213, 225)),
                            );
                        }
                    });
            });

            if self.telemetry.demo_stats.is_some() || self.telemetry.proxy_stats.is_some() {
                ui.add_space(6.0);
                let json = serde_json::to_string_pretty(&self.telemetry).unwrap_or_default();
                inner_box(ui, |ui| {
                    ScrollArea::vertical()
                        .id_salt("tele_scroll")
                        .max_height(105.0)
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(json)
                                    .font(FontId::monospace(11.0))
                                    .color(Color32::from_rgb(134, 239, 172)),
                            );
                        });
                });
            }
        });
    }
}

fn configure_dark_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = Color32::from_rgb(10, 14, 22);
    visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(17, 24, 39);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(24, 34, 53);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(35, 48, 74);
    ctx.set_visuals(visuals);
}

fn panel_card(ui: &mut egui::Ui, title: &str, add_contents: impl FnOnce(&mut egui::Ui)) {
    Frame::NONE
        .fill(Color32::from_rgb(17, 24, 39))
        .stroke(Stroke::new(1.0, Color32::from_rgb(38, 50, 72)))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(12.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new(title)
                    .size(14.5)
                    .strong()
                    .color(Color32::from_rgb(241, 245, 249)),
            );
            ui.add_space(6.0);
            add_contents(ui);
        });
}

fn inner_box(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    Frame::NONE
        .fill(Color32::from_rgb(8, 12, 20))
        .stroke(Stroke::new(1.0, Color32::from_rgb(38, 50, 72)))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(8.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui);
        });
}

fn stat_card(ui: &mut egui::Ui, label: &str, value: &str, sub: &str) {
    Frame::NONE
        .fill(Color32::from_rgb(17, 24, 39))
        .stroke(Stroke::new(1.0, Color32::from_rgb(38, 50, 72)))
        .corner_radius(CornerRadius::same(9))
        .inner_margin(10.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new(label)
                    .size(10.5)
                    .color(Color32::from_rgb(148, 163, 184)),
            );
            ui.label(
                RichText::new(value)
                    .size(13.5)
                    .strong()
                    .color(Color32::from_rgb(248, 250, 252)),
            );
            ui.label(
                RichText::new(sub)
                    .size(11.0)
                    .color(Color32::from_rgb(56, 189, 248)),
            );
        });
}

fn badge(ui: &mut egui::Ui, text: &str, color: Color32) {
    Frame::NONE
        .fill(Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 32))
        .stroke(Stroke::new(
            1.0,
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 110),
        ))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(7, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.0).strong().color(color));
        });
}

fn draw_fps_chart(ui: &mut egui::Ui, samples: &[f64]) {
    inner_box(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Live FPS Telemetry Trend")
                    .size(11.5)
                    .color(Color32::from_rgb(148, 163, 184)),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let txt = samples
                    .last()
                    .map(|f| format!("{f:.1} FPS"))
                    .unwrap_or_else(|| "Waiting for samples...".to_string());
                ui.label(
                    RichText::new(txt)
                        .size(11.5)
                        .strong()
                        .color(Color32::from_rgb(34, 197, 94)),
                );
            });
        });
        let desired = Vec2::new(ui.available_width(), 72.0);
        let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
        let painter = ui.painter_at(rect);
        if samples.len() >= 2 {
            let max_fps = samples.iter().copied().fold(60.0_f64, f64::max);
            let pts: Vec<Pos2> = samples
                .iter()
                .enumerate()
                .map(|(i, &v)| {
                    let t = i as f32 / (samples.len() - 1) as f32;
                    let x = rect.left() + 4.0 + t * (rect.width() - 8.0);
                    let y = rect.bottom() - 6.0 - ((v / max_fps) as f32) * (rect.height() - 12.0);
                    Pos2::new(x, y)
                })
                .collect();
            painter.line(pts, Stroke::new(2.2, Color32::from_rgb(34, 197, 94)));
        }
    });
}
