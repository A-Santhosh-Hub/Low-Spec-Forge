mod optimizer;
mod scanner;
mod sysinfo;
mod web;

use std::env;
use std::process;

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut port: u16 = 8899;
    let mut open_window = true;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--no-open" => open_window = false,
            "--port" if i + 1 < args.len() => {
                port = args[i + 1].parse::<u16>().unwrap_or(8899);
                i += 1;
            }
            "--help" | "-h" => {
                println!("LowSpecForge — Offline Low-Spec Game Launcher & Optimizer");
                println!("Usage: lowspec-launcher [--port <PORT>] [--no-open]");
                return;
            }
            _ => {}
        }
        i += 1;
    }

    if let Err(err) = optimizer::ensure_runtime_extracted() {
        eprintln!("Warning: {err}");
    }

    if let Err(err) = web::serve(port, open_window) {
        eprintln!("Error: {err}");
        process::exit(1);
    }
}
