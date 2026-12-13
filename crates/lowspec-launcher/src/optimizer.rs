use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::scanner;

#[derive(Debug, Clone, Deserialize)]
pub struct CompressionOptions {
    pub exe_path: String,
    pub render_scale: f32,
    pub mip_lod_bias: f32,
    pub disable_shadows: bool,
    pub cas_sharpen: bool,
    pub install_dx11_proxy: bool,
    #[serde(default = "default_true")]
    pub disable_msaa: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupEntry {
    target_path: String,
    backup_file: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupManifest {
    entries: Vec<BackupEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryEntry {
    pub name: String,
    pub exe_path: String,
    pub engine: String,
    pub compressed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApplyResult {
    pub message: String,
    pub actions: Vec<String>,
    pub proxy_installed: bool,
    pub backup_exists: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct BenchmarkRun {
    pub high_fps: f64,
    pub high_frame_ms: f64,
    pub high_res: String,
    pub compressed_fps: f64,
    pub compressed_frame_ms: f64,
    pub compressed_res: String,
    pub speedup_percent: f64,
    pub proxy_samplers_compressed: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LiveTelemetry {
    pub demo_stats: Option<serde_json::Value>,
    pub proxy_stats: Option<serde_json::Value>,
}

#[cfg(feature = "bundle")]
const BUNDLED_D3D11_DLL: &[u8] = include_bytes!("../../../target/release/d3d11.dll");
#[cfg(feature = "bundle")]
const BUNDLED_DEMO_EXE: &[u8] = include_bytes!("../../../target/release/lowspec-demo.exe");

pub fn app_data_dir() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA")
        && !local.trim().is_empty()
    {
        return PathBuf::from(local).join("LowSpecForge");
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn runtime_dir() -> PathBuf {
    app_data_dir().join("runtime")
}

pub fn ensure_runtime_extracted() -> Result<(), String> {
    #[cfg(feature = "bundle")]
    {
        let dir = runtime_dir();
        fs::create_dir_all(&dir)
            .map_err(|e| format!("Failed creating runtime dir {}: {e}", dir.display()))?;
        for (name, bytes) in [
            ("d3d11.dll", BUNDLED_D3D11_DLL),
            ("lowspec-demo.exe", BUNDLED_DEMO_EXE),
        ] {
            let target = dir.join(name);
            let needs_write = match fs::read(&target) {
                Ok(existing) => existing != bytes,
                Err(_) => true,
            };
            if needs_write {
                let _ = fs::write(&target, bytes);
            }
        }
    }
    Ok(())
}

pub fn sibling_tool(filename: &str) -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let candidate = dir.join(filename);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let runtime_candidate = runtime_dir().join(filename);
    if runtime_candidate.is_file() {
        return Some(runtime_candidate);
    }
    None
}

fn library_path() -> PathBuf {
    let dir = app_data_dir();
    let _ = fs::create_dir_all(&dir);
    dir.join("lowspec_library.json")
}

pub fn load_library() -> Vec<LibraryEntry> {
    let path = library_path();
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn upsert_library(exe_path: &str, engine: &str, compressed: bool) {
    let path = library_path();
    let mut entries = load_library();
    let name = Path::new(exe_path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| exe_path.to_string());

    if let Some(existing) = entries
        .iter_mut()
        .find(|e| e.exe_path.eq_ignore_ascii_case(exe_path))
    {
        existing.engine = engine.to_string();
        existing.compressed = compressed;
    } else {
        entries.push(LibraryEntry {
            name,
            exe_path: exe_path.to_string(),
            engine: engine.to_string(),
            compressed,
        });
    }
    if let Ok(json) = serde_json::to_string_pretty(&entries) {
        let _ = fs::write(path, json);
    }
}

fn ensure_backup(
    backup_dir: &Path,
    manifest: &mut BackupManifest,
    target: &Path,
    tag: &str,
) -> Result<(), String> {
    let target_str = target.to_string_lossy().into_owned();
    if manifest.entries.iter().any(|e| e.target_path == target_str) {
        return Ok(());
    }
    fs::create_dir_all(backup_dir)
        .map_err(|e| format!("Failed creating backup folder {}: {e}", backup_dir.display()))?;

    let backup_file = if target.is_file() {
        let bpath = backup_dir.join(format!("{tag}.bak"));
        fs::copy(target, &bpath)
            .map_err(|e| format!("Failed backing up {}: {e}", target.display()))?;
        Some(bpath.to_string_lossy().into_owned())
    } else {
        None
    };

    manifest.entries.push(BackupEntry {
        target_path: target_str,
        backup_file,
    });
    Ok(())
}

fn load_manifest(backup_dir: &Path) -> BackupManifest {
    let path = backup_dir.join("backup_manifest.json");
    if let Ok(text) = fs::read_to_string(path)
        && let Ok(parsed) = serde_json::from_str::<BackupManifest>(&text)
    {
        return parsed;
    }
    BackupManifest {
        entries: Vec::new(),
    }
}

fn save_manifest(backup_dir: &Path, manifest: &BackupManifest) -> Result<(), String> {
    let path = backup_dir.join("backup_manifest.json");
    let json = serde_json::to_string_pretty(manifest)
        .map_err(|e| format!("Failed serializing backup manifest: {e}"))?;
    fs::write(path, json).map_err(|e| format!("Failed writing backup manifest: {e}"))
}

pub fn replace_xml_tag_value(xml: &str, tag: &str, new_value: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let Some(start) = xml.find(&open) else {
        return xml.to_string();
    };
    let val_start = start + open.len();
    let Some(rel_end) = xml[val_start..].find(&close) else {
        return xml.to_string();
    };
    let val_end = val_start + rel_end;
    format!("{}{new_value}{}", &xml[..val_start], &xml[val_end..])
}

pub fn build_unreal_scalability_block(scale: f32, mip_bias: f32, disable_shadows: bool) -> String {
    let pct = (scale * 100.0).round() as u32;
    format!(
        "\n; --- LowSpecForge Low-Spec Override ---\n[SystemSettings]\nr.ScreenPercentage={pct}\nr.ShadowQuality={}\nr.VolumetricFog=0\nr.BloomQuality=0\nr.MotionBlurQuality=0\nr.AmbientOcclusionLevels=0\nr.DepthOfFieldQuality=0\nr.TextureStreaming=1\nr.MipMapLODBias={mip_bias:.1}\n[ScalabilityGroups]\nsg.ResolutionQuality={pct}\nsg.ShadowQuality={}\nsg.EffectsQuality=0\nsg.PostProcessQuality=0\nsg.FoliageQuality=0\n",
        if disable_shadows { 0 } else { 1 },
        if disable_shadows { 0 } else { 1 }
    )
}

pub fn apply_compression(opts: &CompressionOptions) -> Result<ApplyResult, String> {
    let analysis = scanner::analyze_exe(&opts.exe_path)?;
    let game_dir = PathBuf::from(&analysis.game_dir);
    let backup_dir = game_dir.join(".lowspec_backup");
    let mut manifest = load_manifest(&backup_dir);
    let mut actions = Vec::new();

    let scale = opts.render_scale.clamp(0.35, 1.0);
    let mip_bias = opts.mip_lod_bias.clamp(0.0, 4.0);

    // 1. Demo engine config
    if analysis.exe_name.eq_ignore_ascii_case("lowspec-demo.exe") {
        let demo_ini = game_dir.join("lowspec_demo.ini");
        ensure_backup(&backup_dir, &mut manifest, &demo_ini, "lowspec_demo_ini")?;
        let ini_text = format!(
            "# Generated by LowSpecForge\ncompressed=1\nrender_scale={scale:.2}\ncas_sharpen={}\nsharpness=0.85\n",
            if opts.cas_sharpen { 1 } else { 0 }
        );
        fs::write(&demo_ini, ini_text)
            .map_err(|e| format!("Failed writing {}: {e}", demo_ini.display()))?;
        actions.push(format!(
            "Configured lowspec_demo.ini (render_scale={:.0}%, HLSL CAS={})",
            scale * 100.0,
            if opts.cas_sharpen { "ON" } else { "OFF" }
        ));
    }

    // 2. Unreal Engine config patching (game dir + AppData configs)
    let mut extra_launch_args: Vec<String> = Vec::new();
    if analysis.detected_engine.contains("Unreal Engine") {
        let ue_override_block = build_unreal_scalability_block(scale, mip_bias, opts.disable_shadows);
        let ue_ini = game_dir.join("lowspec_unreal_scalability.ini");
        ensure_backup(&backup_dir, &mut manifest, &ue_ini, "ue_scalability_ini")?;
        fs::write(&ue_ini, &ue_override_block)
            .map_err(|e| format!("Failed writing UE override: {e}"))?;
        actions.push(format!(
            "Generated Unreal Engine low-spec scalability override (r.ScreenPercentage={:.0}%)",
            scale * 100.0
        ));

        for (idx, cfg_str) in analysis.config_files.iter().enumerate() {
            let cfg_path = PathBuf::from(cfg_str);
            let fname = cfg_path
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if fname == "scalability.ini" || fname == "engine.ini" || fname == "gameusersettings.ini" {
                ensure_backup(&backup_dir, &mut manifest, &cfg_path, &format!("ue_cfg_{idx}"))?;
                let existing = fs::read_to_string(&cfg_path).unwrap_or_default();
                if !existing.contains("LowSpecForge Low-Spec Override") {
                    let patched = format!("{existing}\n{ue_override_block}");
                    fs::write(&cfg_path, patched)
                        .map_err(|e| format!("Failed patching {}: {e}", cfg_path.display()))?;
                    actions.push(format!("Patched Unreal config {}", cfg_path.display()));
                }
            }
        }
        extra_launch_args.push("-USEALLAVAILABLECORES".to_string());
    }

    // 3. Rockstar RDR2 system.xml low-spec tuning
    if analysis.detected_engine.contains("RAGE") {
        for (idx, cfg_str) in analysis.config_files.iter().enumerate() {
            let cfg_path = PathBuf::from(cfg_str);
            if cfg_path
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("system.xml"))
            {
                ensure_backup(&backup_dir, &mut manifest, &cfg_path, &format!("rdr2_xml_{idx}"))?;
                let mut xml = fs::read_to_string(&cfg_path).unwrap_or_default();
                for (tag, val) in [
                    ("shadowQuality", "kSettingLevel_Low"),
                    ("farShadowQuality", "kSettingLevel_Low"),
                    ("volumetricsQuality", "kSettingLevel_Low"),
                    ("lightingQuality", "kSettingLevel_Low"),
                    ("reflectionQuality", "kSettingLevel_Low"),
                    ("waterQuality", "kSettingLevel_Low"),
                    ("tessellation", "kSettingLevel_Off"),
                    ("msaa", "0"),
                ] {
                    xml = replace_xml_tag_value(&xml, tag, val);
                }
                fs::write(&cfg_path, xml)
                    .map_err(|e| format!("Failed updating {}: {e}", cfg_path.display()))?;
                actions.push(format!("Compressed Rockstar system.xml ({})", cfg_path.display()));
            }
        }
    }

    // 4. Unity Engine launch resolution scaling flags
    if analysis.detected_engine.contains("Unity") {
        let w = ((1920.0 * scale).round() as u32).max(640);
        let h = ((1080.0 * scale).round() as u32).max(360);
        extra_launch_args.push("-force-d3d11".to_string());
        extra_launch_args.push("-screen-width".to_string());
        extra_launch_args.push(w.to_string());
        extra_launch_args.push("-screen-height".to_string());
        extra_launch_args.push(h.to_string());
        actions.push(format!(
            "Prepared Unity DX11 low-resolution launch flags ({w}x{h})"
        ));
    }

    // 5. Write profile summary
    let profile_path = game_dir.join("lowspec_profile.json");
    ensure_backup(&backup_dir, &mut manifest, &profile_path, "lowspec_profile")?;
    let profile_json = serde_json::json!({
        "exe": analysis.exe_name,
        "engine": analysis.detected_engine,
        "render_scale": scale,
        "mip_lod_bias": mip_bias,
        "disable_shadows": opts.disable_shadows,
        "disable_msaa": opts.disable_msaa,
        "cas_sharpen": opts.cas_sharpen,
        "launch_args": extra_launch_args,
    });
    fs::write(
        &profile_path,
        serde_json::to_string_pretty(&profile_json).unwrap_or_default(),
    )
    .map_err(|e| format!("Failed writing lowspec_profile.json: {e}"))?;
    actions.push("Saved lowspec_profile.json preset".to_string());

    // 6. Install DX11 proxy DLL (d3d11.dll) if requested and safe
    let mut proxy_installed = false;
    if opts.install_dx11_proxy {
        if !analysis.anti_cheat_detected.is_empty() {
            actions.push(format!(
                "Skipped DX11 proxy DLL for safety: anti-cheat detected ({})",
                analysis.anti_cheat_detected.join(", ")
            ));
        } else if !analysis.safe_for_proxy {
            actions.push(
                "Skipped DX11 proxy DLL: executable is not detected as 64-bit DirectX 11."
                    .to_string(),
            );
        } else if let Some(proxy_src) = sibling_tool("d3d11.dll") {
            let proxy_dst = game_dir.join("d3d11.dll");
            let proxy_ini = game_dir.join("lowspec_proxy.ini");

            if fs::canonicalize(&proxy_src).ok() != fs::canonicalize(&proxy_dst).ok() {
                ensure_backup(&backup_dir, &mut manifest, &proxy_dst, "d3d11_dll")?;
                fs::copy(&proxy_src, &proxy_dst).map_err(|e| {
                    format!("Failed copying DX11 proxy to {}: {e}", proxy_dst.display())
                })?;
            }
            ensure_backup(&backup_dir, &mut manifest, &proxy_ini, "lowspec_proxy_ini")?;
            let proxy_cfg = format!(
                "enabled=1\nmip_lod_bias={mip_bias:.2}\nmax_anisotropy=1\ndisable_msaa={}\n",
                if opts.disable_msaa { 1 } else { 0 }
            );
            fs::write(&proxy_ini, proxy_cfg)
                .map_err(|e| format!("Failed writing {}: {e}", proxy_ini.display()))?;
            proxy_installed = true;
            actions.push(format!(
                "Installed Rust DX11 proxy (d3d11.dll) [MipLODBias=+{mip_bias:.1}, MaxAnisotropy=1, DisableMSAA={}]",
                if opts.disable_msaa { "ON" } else { "OFF" }
            ));
        } else {
            actions.push("Warning: d3d11.dll proxy artifact not found next to launcher.".to_string());
        }
    }

    save_manifest(&backup_dir, &manifest)?;
    upsert_library(&analysis.exe_path, &analysis.detected_engine, true);

    Ok(ApplyResult {
        message: format!("Low-spec compression applied for {}", analysis.exe_name),
        actions,
        proxy_installed,
        backup_exists: true,
    })
}

pub fn restore_original(exe_path: &str) -> Result<ApplyResult, String> {
    let analysis = scanner::analyze_exe(exe_path)?;
    let game_dir = PathBuf::from(&analysis.game_dir);
    let backup_dir = game_dir.join(".lowspec_backup");
    let manifest_path = backup_dir.join("backup_manifest.json");
    let mut actions = Vec::new();

    if manifest_path.is_file() {
        let manifest = load_manifest(&backup_dir);
        for entry in manifest.entries {
            let target = PathBuf::from(&entry.target_path);
            if let Some(bak) = entry.backup_file {
                let bak_path = PathBuf::from(&bak);
                if bak_path.is_file() {
                    fs::copy(&bak_path, &target)
                        .map_err(|e| format!("Failed restoring {}: {e}", target.display()))?;
                    actions.push(format!("Restored original {}", target.display()));
                }
            } else if target.is_file() {
                let is_self_artifact = sibling_tool("d3d11.dll")
                    .and_then(|s| fs::canonicalize(s).ok())
                    == fs::canonicalize(&target).ok();
                if !is_self_artifact {
                    let _ = fs::remove_file(&target);
                    actions.push(format!("Removed {}", target.display()));
                }
            }
        }
        let _ = fs::remove_dir_all(&backup_dir);
    }

    let _ = fs::remove_file(game_dir.join("lowspec_proxy_stats.json"));
    let _ = fs::remove_file(game_dir.join("lowspec_demo_stats.json"));
    upsert_library(&analysis.exe_path, &analysis.detected_engine, false);

    if actions.is_empty() {
        actions.push("No LowSpecForge changes were pending restoration.".to_string());
    }

    Ok(ApplyResult {
        message: format!("Restored original configuration for {}", analysis.exe_name),
        actions,
        proxy_installed: false,
        backup_exists: false,
    })
}

pub fn launch_game(exe_path: &str, mode_arg: Option<&str>) -> Result<String, String> {
    let analysis = scanner::analyze_exe(exe_path)?;
    let mut cmd = Command::new(&analysis.exe_path);
    cmd.current_dir(&analysis.game_dir);

    if let Some(arg) = mode_arg
        && !arg.trim().is_empty()
    {
        cmd.arg(arg.trim());
    } else if let Ok(profile_txt) =
        fs::read_to_string(Path::new(&analysis.game_dir).join("lowspec_profile.json"))
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&profile_txt)
        && let Some(arr) = val.get("launch_args").and_then(|v| v.as_array())
    {
        for a in arr {
            if let Some(s) = a.as_str() {
                cmd.arg(s);
            }
        }
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("Failed launching {}: {e}", analysis.exe_path))?;
    Ok(format!(
        "Launched {} (PID {})",
        analysis.exe_name,
        child.id()
    ))
}

fn parse_benchmark_line(stdout: &str) -> Option<(f64, f64, String)> {
    for line in stdout.lines() {
        if line.starts_with("BENCHMARK ") {
            let mut fps = None;
            let mut ms = None;
            let mut res = None;
            for part in line.split_whitespace() {
                if let Some(v) = part.strip_prefix("avg_fps=") {
                    fps = v.parse::<f64>().ok();
                } else if let Some(v) = part.strip_prefix("frame_ms=") {
                    ms = v.parse::<f64>().ok();
                } else if let Some(v) = part.strip_prefix("res=") {
                    res = Some(v.to_string());
                }
            }
            if let (Some(f), Some(m), Some(r)) = (fps, ms, res) {
                return Some((f, m, r));
            }
        }
    }
    None
}

pub fn run_benchmark(scale: f32) -> Result<BenchmarkRun, String> {
    let demo_exe = sibling_tool("lowspec-demo.exe")
        .ok_or_else(|| "lowspec-demo.exe was not found next to the launcher.".to_string())?;
    let demo_dir = demo_exe
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));

    let proxy_ini = demo_dir.join("lowspec_proxy.ini");
    let _ = fs::write(
        &proxy_ini,
        "enabled=0\nmip_lod_bias=0.0\nmax_anisotropy=16\ndisable_msaa=0\n",
    );

    let high_out = Command::new(&demo_exe)
        .current_dir(&demo_dir)
        .args(["--high", "--benchmark", "2.5"])
        .output()
        .map_err(|e| format!("Failed running high-spec benchmark: {e}"))?;
    let high_stdout = String::from_utf8_lossy(&high_out.stdout);
    let (high_fps, high_ms, high_res) = parse_benchmark_line(&high_stdout).ok_or_else(|| {
        format!(
            "High-spec benchmark did not emit metrics. stdout='{}' stderr='{}'",
            high_stdout,
            String::from_utf8_lossy(&high_out.stderr)
        )
    })?;

    let _ = fs::write(
        &proxy_ini,
        "enabled=1\nmip_lod_bias=2.0\nmax_anisotropy=1\ndisable_msaa=1\n",
    );

    let scale_str = format!("{:.2}", scale.clamp(0.35, 1.0));
    let comp_out = Command::new(&demo_exe)
        .current_dir(&demo_dir)
        .args(["--compressed", "--scale", &scale_str, "--benchmark", "2.5"])
        .output()
        .map_err(|e| format!("Failed running compressed benchmark: {e}"))?;
    let comp_stdout = String::from_utf8_lossy(&comp_out.stdout);
    let (comp_fps, comp_ms, comp_res) = parse_benchmark_line(&comp_stdout).ok_or_else(|| {
        format!(
            "Compressed benchmark did not emit metrics. stdout='{}' stderr='{}'",
            comp_stdout,
            String::from_utf8_lossy(&comp_out.stderr)
        )
    })?;

    let proxy_samplers_compressed = fs::read_to_string(demo_dir.join("lowspec_proxy_stats.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("samplers_compressed")?.as_u64())
        .unwrap_or(0);

    let speedup_percent = if high_fps > 0.0 {
        ((comp_fps - high_fps) / high_fps) * 100.0
    } else {
        0.0
    };

    Ok(BenchmarkRun {
        high_fps: (high_fps * 10.0).round() / 10.0,
        high_frame_ms: (high_ms * 100.0).round() / 100.0,
        high_res,
        compressed_fps: (comp_fps * 10.0).round() / 10.0,
        compressed_frame_ms: (comp_ms * 100.0).round() / 100.0,
        compressed_res: comp_res,
        speedup_percent: (speedup_percent * 10.0).round() / 10.0,
        proxy_samplers_compressed,
    })
}

pub fn read_telemetry(exe_path: Option<&str>) -> LiveTelemetry {
    let mut dir = sibling_tool("lowspec-demo.exe")
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));

    if let Some(p) = exe_path
        && !p.trim().is_empty()
        && let Some(parent) = Path::new(p.trim()).parent()
        && parent.is_dir()
    {
        dir = parent.to_path_buf();
    }

    let demo_stats = fs::read_to_string(dir.join("lowspec_demo_stats.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    let proxy_stats = fs::read_to_string(dir.join("lowspec_proxy_stats.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());

    LiveTelemetry {
        demo_stats,
        proxy_stats,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_rdr2_xml_lowers_heavy_settings() {
        let sample = "<settings><shadowQuality>kSettingLevel_High</shadowQuality><msaa>4</msaa></settings>";
        let out = replace_xml_tag_value(sample, "shadowQuality", "kSettingLevel_Low");
        let out = replace_xml_tag_value(&out, "msaa", "0");
        assert!(out.contains("<shadowQuality>kSettingLevel_Low</shadowQuality>"));
        assert!(out.contains("<msaa>0</msaa>"));
    }

    #[test]
    fn builds_unreal_scalability_ini() {
        let block = build_unreal_scalability_block(0.60, 1.5, true);
        assert!(block.contains("r.ScreenPercentage=60"));
        assert!(block.contains("r.ShadowQuality=0"));
        assert!(block.contains("r.MipMapLODBias=1.5"));
        assert!(block.contains("sg.ResolutionQuality=60"));
    }
}
