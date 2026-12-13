use std::io::Read;

use serde::Deserialize;
use serde_json::json;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::{optimizer, scanner, sysinfo};

const INDEX_HTML: &str = include_str!("ui.html");

#[derive(Debug, Deserialize)]
struct ExeRequest {
    exe_path: String,
}

#[derive(Debug, Deserialize)]
struct LaunchRequest {
    exe_path: String,
    mode_arg: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BenchmarkRequest {
    scale: f32,
}

fn content_type(value: &str) -> Header {
    Header::from_bytes("Content-Type", value).expect("valid header")
}

fn respond_json(req: Request, status: u16, body: &str) {
    let resp = Response::from_string(body)
        .with_status_code(StatusCode(status))
        .with_header(content_type("application/json; charset=utf-8"));
    let _ = req.respond(resp);
}

fn read_json_body<T: for<'de> Deserialize<'de>>(req: &mut Request) -> Result<T, String> {
    let mut body = String::new();
    req.as_reader()
        .take(32768)
        .read_to_string(&mut body)
        .map_err(|e| format!("Failed reading request body: {e}"))?;
    serde_json::from_str(&body).map_err(|e| format!("Invalid JSON payload: {e}"))
}

fn handle_request(mut req: Request) {
    let raw_url = req.url().to_string();
    let (path, query) = raw_url.split_once('?').unwrap_or((&raw_url, ""));

    match (req.method(), path) {
        (&Method::Get, "/") => {
            let resp = Response::from_string(INDEX_HTML)
                .with_header(content_type("text/html; charset=utf-8"));
            let _ = req.respond(resp);
        }
        (&Method::Get, "/api/hardware") => {
            let hw = sysinfo::probe_hardware();
            respond_json(req, 200, &serde_json::to_string(&hw).unwrap_or_default());
        }
        (&Method::Get, "/api/scan") => {
            let demo = optimizer::sibling_tool("lowspec-demo.exe");
            let games = scanner::discover_games(demo.as_deref());
            respond_json(req, 200, &serde_json::to_string(&games).unwrap_or_default());
        }
        (&Method::Get, "/api/library") => {
            let lib = optimizer::load_library();
            respond_json(req, 200, &serde_json::to_string(&lib).unwrap_or_default());
        }
        (&Method::Post, "/api/browse") => match scanner::pick_exe_dialog() {
            Ok(path) => respond_json(req, 200, &json!({ "path": path }).to_string()),
            Err(e) => respond_json(req, 400, &json!({ "error": e }).to_string()),
        },
        (&Method::Post, "/api/analyze") => match read_json_body::<ExeRequest>(&mut req) {
            Ok(body) => match scanner::analyze_exe(&body.exe_path) {
                Ok(a) => respond_json(req, 200, &serde_json::to_string(&a).unwrap_or_default()),
                Err(e) => respond_json(req, 400, &json!({ "error": e }).to_string()),
            },
            Err(e) => respond_json(req, 400, &json!({ "error": e }).to_string()),
        },
        (&Method::Post, "/api/apply") => {
            match read_json_body::<optimizer::CompressionOptions>(&mut req) {
                Ok(opts) => match optimizer::apply_compression(&opts) {
                    Ok(res) => respond_json(req, 200, &serde_json::to_string(&res).unwrap_or_default()),
                    Err(e) => respond_json(req, 400, &json!({ "error": e }).to_string()),
                },
                Err(e) => respond_json(req, 400, &json!({ "error": e }).to_string()),
            }
        }
        (&Method::Post, "/api/restore") => match read_json_body::<ExeRequest>(&mut req) {
            Ok(body) => match optimizer::restore_original(&body.exe_path) {
                Ok(res) => respond_json(req, 200, &serde_json::to_string(&res).unwrap_or_default()),
                Err(e) => respond_json(req, 400, &json!({ "error": e }).to_string()),
            },
            Err(e) => respond_json(req, 400, &json!({ "error": e }).to_string()),
        },
        (&Method::Post, "/api/launch") => match read_json_body::<LaunchRequest>(&mut req) {
            Ok(body) => match optimizer::launch_game(&body.exe_path, body.mode_arg.as_deref()) {
                Ok(msg) => respond_json(req, 200, &json!({ "message": msg }).to_string()),
                Err(e) => respond_json(req, 400, &json!({ "error": e }).to_string()),
            },
            Err(e) => respond_json(req, 400, &json!({ "error": e }).to_string()),
        },
        (&Method::Post, "/api/benchmark") => match read_json_body::<BenchmarkRequest>(&mut req) {
            Ok(body) => match optimizer::run_benchmark(body.scale) {
                Ok(res) => respond_json(req, 200, &serde_json::to_string(&res).unwrap_or_default()),
                Err(e) => respond_json(req, 400, &json!({ "error": e }).to_string()),
            },
            Err(e) => respond_json(req, 400, &json!({ "error": e }).to_string()),
        },
        (&Method::Get, "/api/telemetry") => {
            let exe = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("exe="))
                .map(percent_decode);
            let telemetry = optimizer::read_telemetry(exe.as_deref());
            respond_json(req, 200, &serde_json::to_string(&telemetry).unwrap_or_default());
        }
        _ => respond_json(req, 404, &json!({ "error": "Not found" }).to_string()),
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn serve(preferred_port: u16, open_window: bool) -> Result<(), String> {
    let mut bound = None;
    for port in preferred_port..=preferred_port.saturating_add(20) {
        let addr = format!("127.0.0.1:{port}");
        if let Ok(server) = Server::http(&addr) {
            bound = Some((addr, server));
            break;
        }
    }
    let (addr, server) = bound.ok_or_else(|| {
        format!("Failed starting LowSpecForge server on ports {preferred_port}..={}", preferred_port.saturating_add(20))
    })?;

    let url = format!("http://{addr}");
    println!("LowSpecForge Launcher running at {url}");

    if open_window {
        let edge = r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe";
        if std::path::Path::new(edge).is_file() {
            let _ = std::process::Command::new(edge)
                .arg(format!("--app={url}"))
                .spawn();
        } else {
            let _ = std::process::Command::new("cmd")
                .args(["/C", "start", "", &url])
                .spawn();
        }
    }

    for req in server.incoming_requests() {
        handle_request(req);
    }

    Ok(())
}
