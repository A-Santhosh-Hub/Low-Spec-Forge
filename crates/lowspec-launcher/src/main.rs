#![windows_subsystem = "windows"]

mod game_boost;
mod gui;
mod hdd_boost;
mod hud;
mod inject;
mod optimizer;
mod scanner;
mod sysinfo;

use std::io::Write as _;

use eframe::egui;

/// Headless log for the command-line modes (this is a GUI-subsystem exe: no console).
fn cli_log(line: String) {
    let path = optimizer::app_data_dir().join("session.log");
    let _ = std::fs::create_dir_all(optimizer::app_data_dir());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "[{t}] {line}");
    }
}

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    let _ = optimizer::ensure_runtime_extracted();
    // `LowSpecForge.exe --launch "C:\Games\Game.exe"`: boosted launch without the window
    // (HDD prefetch -> start game -> background demotion until the game exits). Handy as a
    // desktop shortcut.
    if args.len() >= 3 && args[1] == "--launch" {
        match optimizer::boosted_launch(&args[2], cli_log) {
            Ok((msg, watcher)) => {
                cli_log(msg);
                let _ = watcher.join();
            }
            Err(e) => cli_log(format!("Launch failed: {e}")),
        }
        return Ok(());
    }

    // A previous session whose launcher was closed mid-game: undo its background demotions.
    let _ = game_boost::restore_background();
    hud::spawn_hud_thread();
    let initial_exe = args.get(1).cloned();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("LowSpecForge — Offline Game Compressor & Launcher")
            .with_inner_size([1180.0, 780.0])
            .with_min_inner_size([900.0, 620.0]),
        ..Default::default()
    };

    eframe::run_native(
        "LowSpecForge",
        options,
        Box::new(move |cc| Ok(Box::new(gui::LowSpecApp::new(cc, initial_exe)))),
    )
}
