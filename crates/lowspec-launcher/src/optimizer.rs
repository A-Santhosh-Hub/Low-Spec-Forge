use std::fs;
use std::mem::size_of;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use windows::Win32::Graphics::Gdi::{
    CDS_FULLSCREEN, CDS_TYPE, ChangeDisplaySettingsW, DEVMODEW, DISP_CHANGE_SUCCESSFUL,
    ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_MODE, EnumDisplaySettingsW,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// ABOVE_NORMAL, not HIGH: HIGH starves audio / driver / streaming threads and *adds* stutter.
const ABOVE_NORMAL_PRIORITY_CLASS: u32 = 0x0000_8000;
const HIGH_PERF_GUID: &str = "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c";
const ULTIMATE_PERF_GUID: &str = "e9a42b02-d5df-448d-aa00-03f14749eb61";

use crate::{game_boost, hdd_boost, inject, scanner};

#[derive(Debug, Clone, Deserialize)]
pub struct CompressionOptions {
    pub exe_path: String,
    pub render_scale: f32,
    pub mip_lod_bias: f32,
    #[serde(default)]
    pub min_mip_lod: f32,
    #[serde(default = "default_one")]
    pub fast_filter: u32,
    pub disable_shadows: bool,
    pub cas_sharpen: bool,
    pub install_dx11_proxy: bool,
    #[serde(default = "default_true")]
    pub disable_msaa: bool,
    #[serde(default = "default_true")]
    pub unlock_vsync: bool,
    #[serde(default = "default_true")]
    pub high_gpu_priority: bool,
    #[serde(default)]
    pub high_power_plan: bool,
    #[serde(default)]
    pub force_display_res: bool,
    /// Proxy frame limiter (0 = off). Even pacing beats a higher-but-jittery average.
    #[serde(default)]
    pub fps_cap: f32,
    /// Proxy HLSL upscaler (DX11, windowed games whose back buffer is smaller than the window).
    #[serde(default)]
    pub proxy_upscale: bool,
    #[serde(default = "default_sharpness")]
    pub sharpness: f32,
    /// HDD Booster: proxy learns the blocks the game reads; Launch pre-reads them into RAM in
    /// disk order. On an HDD it also switches DirectStorage to buffered (RAM-cached) I/O.
    #[serde(default)]
    pub hdd_boost: bool,
    /// Upper limit for the prefetch (the real budget is also capped by free RAM - 6 GB).
    #[serde(default = "default_prefetch_cap")]
    pub prefetch_cap_mb: u64,
    /// Background apps -> low CPU / I-O / memory priority while the game runs (auto-restored).
    #[serde(default)]
    pub session_boost: bool,
    /// Preload before starting the game (wait) instead of alongside it at low disk priority.
    #[serde(default)]
    pub prefetch_before_launch: bool,
    /// Per-user Windows switches: Game DVR background recording off, Game Mode on.
    #[serde(default)]
    pub system_tweaks: bool,
}

fn default_prefetch_cap() -> u64 {
    4096
}

fn default_sharpness() -> f32 {
    0.5
}

fn default_one() -> u32 {
    1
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

fn is_our_proxy_dll(path: &Path) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let needle = b"LOWSPECFORGE_DX11_PROXY_V1";
    bytes.windows(needle.len()).any(|w| w == needle)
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

pub fn pick_valid_display_mode(scale: f32) -> (u32, u32) {
    let mut current = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let ok = unsafe { EnumDisplaySettingsW(None, ENUM_CURRENT_SETTINGS, &mut current) };
    let cur_w = if ok.as_bool() && current.dmPelsWidth >= 640 {
        current.dmPelsWidth
    } else {
        1920
    };
    let cur_h = if ok.as_bool() && current.dmPelsHeight >= 480 {
        current.dmPelsHeight
    } else {
        1080
    };

    let target_w = ((cur_w as f32) * scale.clamp(0.35, 1.0)).round() as i64;
    let target_h = ((cur_h as f32) * scale.clamp(0.35, 1.0)).round() as i64;
    let desktop_aspect = cur_w as f64 / cur_h as f64;

    // Prefer modes with the desktop's aspect ratio: 1024x768 on a 16:9 panel is stretched.
    let mut best: Option<(u32, u32, i64)> = None;
    let mut best_any: Option<(u32, u32, i64)> = None;
    let mut mode_idx = 0u32;
    loop {
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if !unsafe { EnumDisplaySettingsW(None, ENUM_DISPLAY_SETTINGS_MODE(mode_idx), &mut dm) }
            .as_bool()
        {
            break;
        }
        mode_idx += 1;
        if dm.dmBitsPerPel == 32 && dm.dmDisplayFrequency >= 59 && dm.dmPelsWidth >= 640 {
            let dw = dm.dmPelsWidth as i64 - target_w;
            let dh = dm.dmPelsHeight as i64 - target_h;
            let dist = dw * dw + dh * dh;
            let aspect = dm.dmPelsWidth as f64 / dm.dmPelsHeight as f64;
            if (aspect - desktop_aspect).abs() / desktop_aspect < 0.02
                && best.is_none_or(|(_, _, b)| dist < b)
            {
                best = Some((dm.dmPelsWidth, dm.dmPelsHeight, dist));
            }
            if best_any.is_none_or(|(_, _, b)| dist < b) {
                best_any = Some((dm.dmPelsWidth, dm.dmPelsHeight, dist));
            }
        }
    }

    best.or(best_any).map(|(w, h, _)| (w, h)).unwrap_or((cur_w, cur_h))
}

pub fn apply_temp_display_mode(target_w: u32, target_h: u32) -> bool {
    let mut mode_idx = 0u32;
    let mut chosen: Option<DEVMODEW> = None;
    loop {
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if !unsafe { EnumDisplaySettingsW(None, ENUM_DISPLAY_SETTINGS_MODE(mode_idx), &mut dm) }
            .as_bool()
        {
            break;
        }
        mode_idx += 1;
        if dm.dmBitsPerPel == 32 && dm.dmPelsWidth == target_w && dm.dmPelsHeight == target_h {
            let better = chosen.is_none_or(|c| dm.dmDisplayFrequency > c.dmDisplayFrequency);
            if better {
                chosen = Some(dm);
            }
        }
    }
    let Some(mut mode) = chosen else {
        return false;
    };
    unsafe { ChangeDisplaySettingsW(Some(&mut mode), CDS_FULLSCREEN) == DISP_CHANGE_SUCCESSFUL }
}

pub fn restore_desktop_display_mode() {
    let _ = unsafe { ChangeDisplaySettingsW(None, CDS_TYPE(0)) };
}

/// AC Rogue (AnvilNext) preset, validated on a GTX 1650 laptop (see README "Test results").
///
/// Only settings that actually cost GPU time are lowered. Textures, character detail and
/// anisotropic filtering are left alone: they fit in 4 GB VRAM and cost ~0 FPS, while
/// dropping them to 0 makes the game look far worse for nothing. VSync goes off because the
/// proxy frame limiter paces frames evenly (the engine is hard-capped at 60 anyway).
pub fn patch_ac_rogue_ini(ini: &str, target_w: u32, target_h: u32, disable_shadows: bool) -> String {
    let new_w = target_w.max(640);
    let new_h = target_h.max(480);

    let mut out = Vec::new();
    for line in ini.lines() {
        let trimmed = line.trim();
        if let Some((k, _)) = trimmed.split_once('=') {
            let key = k.trim();
            let replacement = match key {
                "DisplayWidth" => Some(new_w.to_string()),
                "DisplayHeight" => Some(new_h.to_string()),
                "ShadowQuality" => Some(if disable_shadows { "0" } else { "1" }.to_string()),
                "BorderlessWindow" => Some("1".to_string()),
                "SSAO" | "EnvironmentQuality" | "ReflectionQuality" | "OceanQuality" => Some("1".to_string()),
                "VSync" | "UseGodRays" | "MotionBlur" | "UseVolumetricFog" | "MultiSampleType" => {
                    Some("0".to_string())
                }
                _ => None,
            };
            if let Some(val) = replacement {
                out.push(format!("{key}={val}"));
                continue;
            }
        }
        out.push(line.to_string());
    }
    out.join("\r\n") + "\r\n"
}

/// AC Black Flag Resynced (Anvil DX12) settings file: Documents\...\ACBlackFlag.ini.
///
/// The in-game "Ultra Low" preset (`Profile=pc_ultra_low`) still renders ray-traced global
/// illumination in software ("Diffuse", `raytracing_gi=1`), which the game's own
/// vram_prediction_stats.ini prices at ~450 MB of VRAM at 1080p - on a 4 GB card that is the
/// difference between fitting and thrashing. The menu cannot turn it off on that preset, but the
/// custom profile can: `Profile=pc_custom` + `[Scalability_Custom] raytracing_gi=0` (Off).
/// Every other custom group goes to its lowest level, the output resolution only ever goes
/// down, and VSync goes off when requested (a 60 Hz VSync on a 25-35 FPS game quantises
/// frame pacing to 33/50 ms steps).
pub fn patch_ac_black_flag_resynced_ini(
    ini: &str,
    target_w: u32,
    target_h: u32,
    disable_shadows: bool,
    unlock_vsync: bool,
) -> String {
    // Groups that are pure GPU cost. Textures stay at the user's level unless they already are 0:
    // they live in VRAM, cost ~0 FPS while they fit, and the GI change frees the room.
    const LOWEST: &[&str] = &[
        "character_hairstrands",
        "effects_particlequality",
        "effects_physicsimulation",
        "effects_posteffects",
        "effects_waterquality",
        "geometry_drawingdistance",
        "geometry_micropolygon",
        "lighting_lightquality",
        "lighting_screenspaceeffects",
        "raytracing_bvhquality",
        "raytracing_gi",
        "raytracing_giquality",
        "terrain_deformation",
        "terrain_quality",
        "terrain_scatterdensity",
        "volumetriceffects_fogquality",
        "volumetriceffects_cloudquality",
    ];
    let cur = |key: &str| -> Option<u32> {
        ini.lines()
            .filter_map(|l| l.trim().split_once('='))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(key))
            .and_then(|(_, v)| v.trim().parse().ok())
    };
    let (cur_w, cur_h) = (cur("FullscreenWidth").unwrap_or(0), cur("FullscreenHeight").unwrap_or(0));
    // Only lower the resolution, never raise it above what the player picked.
    let (new_w, new_h) = if cur_w >= 640 && cur_h >= 480 && target_w * target_h >= cur_w * cur_h {
        (cur_w, cur_h)
    } else {
        (target_w.max(640), target_h.max(480))
    };

    let mut section = String::new();
    let mut seen_custom = Vec::new();
    let mut out = Vec::new();
    for line in ini.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if section.eq_ignore_ascii_case("Scalability_Custom") {
                push_missing_custom(&mut out, &seen_custom, LOWEST);
            }
            section = trimmed[1..trimmed.len() - 1].to_string();
            out.push(line.to_string());
            continue;
        }
        let Some((k, _)) = trimmed.split_once('=') else {
            out.push(line.to_string());
            continue;
        };
        let key = k.trim();
        let lower = key.to_ascii_lowercase();
        let replacement: Option<String> = match (section.as_str(), lower.as_str()) {
            ("Display", "fullscreenwidth") if new_w != cur_w => Some(new_w.to_string()),
            ("Display", "fullscreenheight") if new_h != cur_h => Some(new_h.to_string()),
            ("Display", "vsyncmode") if unlock_vsync => Some("0".into()),
            ("Scalability", "profile") => Some("pc_custom".into()),
            ("Scalability_Custom", k) => {
                seen_custom.push(k.to_string());
                if LOWEST.contains(&k) || (k == "lighting_shadowquality" && disable_shadows) {
                    Some("0".into())
                } else {
                    None
                }
            }
            _ => None,
        };
        match replacement {
            Some(v) => out.push(format!("{key}={v}")),
            None => out.push(line.to_string()),
        }
    }
    if section.eq_ignore_ascii_case("Scalability_Custom") {
        push_missing_custom(&mut out, &seen_custom, LOWEST);
    } else if !out.iter().any(|l| l.trim().eq_ignore_ascii_case("[Scalability_Custom]")) {
        out.push("[Scalability_Custom]".into());
        push_missing_custom(&mut out, &seen_custom, LOWEST);
    }
    out.join("\r\n") + "\r\n"
}

fn push_missing_custom(out: &mut Vec<String>, seen: &[String], keys: &[&str]) {
    for k in keys {
        if !seen.iter().any(|s| s == k) {
            out.push(format!("{k}=0"));
        }
    }
}

pub fn apply_compression(opts: &CompressionOptions) -> Result<ApplyResult, String> {
    let analysis = scanner::analyze_exe(&opts.exe_path)?;
    let game_dir = PathBuf::from(&analysis.game_dir);
    let data_dir = PathBuf::from(&analysis.data_dir);
    fs::create_dir_all(&data_dir).map_err(|e| format!("Failed creating {}: {e}", data_dir.display()))?;
    let backup_dir = data_dir.join(".lowspec_backup");
    let mut manifest = load_manifest(&backup_dir);
    let mut actions = Vec::new();
    if analysis.inject_mode {
        actions.push(format!(
            "Game folder is read-only for this user: settings live in {} and the proxy is injected at launch (no game files modified, no admin needed)",
            data_dir.display()
        ));
    }

    let scale = opts.render_scale.clamp(0.35, 1.0);
    let mip_bias = opts.mip_lod_bias.clamp(0.0, 4.0);
    let (target_w, target_h) = pick_valid_display_mode(scale);
    for w in &analysis.warnings {
        actions.push(format!("Note: {w}"));
    }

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
        let ue_ini = data_dir.join("lowspec_unreal_scalability.ini");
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

    // 3b. Ubisoft Assassin's Creed Rogue (AssassinRogue.ini) tuning
    if analysis.detected_engine.contains("Assassin's Creed Rogue") {
        for (idx, cfg_str) in analysis.config_files.iter().enumerate() {
            let cfg_path = PathBuf::from(cfg_str);
            if cfg_path
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("AssassinRogue.ini"))
            {
                ensure_backup(&backup_dir, &mut manifest, &cfg_path, &format!("ac_rogue_ini_{idx}"))?;
                let existing = fs::read_to_string(&cfg_path).unwrap_or_default();
                let patched = patch_ac_rogue_ini(&existing, target_w, target_h, opts.disable_shadows);
                fs::write(&cfg_path, &patched)
                    .map_err(|e| format!("Failed updating {}: {e}", cfg_path.display()))?;
                actions.push(format!(
                    "Compressed AssassinRogue.ini ({target_w}x{target_h}, shadows/fog/AA/SSAO stripped)"
                ));
            }
        }
    }

    // 3c. Assassin's Creed Black Flag Resynced (ACBlackFlag.ini, Anvil DX12)
    if analysis.detected_engine.contains("Black Flag Resynced") {
        for (idx, cfg_str) in analysis.config_files.iter().enumerate() {
            let cfg_path = PathBuf::from(cfg_str);
            if cfg_path
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("ACBlackFlag.ini"))
            {
                ensure_backup(&backup_dir, &mut manifest, &cfg_path, &format!("ac_bf_ini_{idx}"))?;
                let existing = fs::read_to_string(&cfg_path).unwrap_or_default();
                let patched = patch_ac_black_flag_resynced_ini(
                    &existing,
                    target_w,
                    target_h,
                    opts.disable_shadows,
                    opts.unlock_vsync,
                );
                fs::write(&cfg_path, &patched)
                    .map_err(|e| format!("Failed updating {}: {e}", cfg_path.display()))?;
                let res = patched
                    .lines()
                    .filter_map(|l| l.split_once('='))
                    .filter(|(k, _)| k.starts_with("Fullscreen"))
                    .map(|(_, v)| v.to_string())
                    .collect::<Vec<_>>()
                    .join("x");
                actions.push(format!(
                    "Compressed ACBlackFlag.ini: custom low profile, ray-traced GI OFF (the Ultra Low preset keeps it on), {res}, shadows {}, VSync {}",
                    if opts.disable_shadows { "lowest" } else { "kept" },
                    if opts.unlock_vsync { "off" } else { "kept" },
                ));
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

    // 5. Windows High-Performance GPU Preference, FSO Disable & Power Plan boost
    let mut prev_power_guid: Option<String> = None;
    if opts.high_gpu_priority {
        let _ = Command::new("reg")
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "add",
                r"HKCU\Software\Microsoft\DirectX\UserGpuPreferences",
                "/v",
                &analysis.exe_path,
                "/t",
                "REG_SZ",
                "/d",
                "GpuPreference=2;",
                "/f",
            ])
            .output();
        let _ = Command::new("reg")
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "add",
                r"HKCU\Software\Microsoft\Windows NT\CurrentVersion\AppCompatFlags\Layers",
                "/v",
                &analysis.exe_path,
                "/t",
                "REG_SZ",
                "/d",
                "~ DISABLEDXMAXIMIZEDWINDOWEDMODE HIGHDPIAWARE",
                "/f",
            ])
            .output();
        actions.push("Enabled Windows High-Performance GPU (dGPU) & disabled Fullscreen Optimizations".to_string());
    }

    // Per-user Windows switches; remember the original values (first apply wins).
    let profile_path_early = data_dir.join("lowspec_profile.json");
    let earlier_profile = fs::read_to_string(&profile_path_early)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
    let mut reg_backup = earlier_profile
        .as_ref()
        .and_then(|v| v.get("reg_backup").cloned())
        .unwrap_or(serde_json::Value::Null);
    if opts.system_tweaks {
        if reg_backup.is_null() {
            reg_backup = serde_json::Value::Array(
                game_boost::REG_TWEAKS
                    .iter()
                    .map(|(k, v, _)| serde_json::json!({"key": k, "value": v, "prev": game_boost::reg_query_dword(k, v)}))
                    .collect(),
            );
        }
        let ok = game_boost::REG_TWEAKS.iter().filter(|(k, v, d)| game_boost::reg_set_dword(k, v, *d)).count();
        actions.push(format!("Windows: Game DVR background recording OFF, Game Mode ON ({ok}/{} switches)", game_boost::REG_TWEAKS.len()));
    }
    if opts.session_boost {
        actions.push("Game Boost: background apps get low CPU / disk / memory priority while the game runs (restored on exit)".to_string());
    }
    if opts.hdd_boost {
        let saved = saved_io_profile_path(&analysis.exe_path);
        let live = data_dir.join(hdd_boost::PROFILE_NAME);
        if !live.is_file() && saved.is_file() {
            let _ = fs::copy(&saved, &live);
        }
        actions.push(match hdd_boost::profile_summary(&data_dir) {
            Some(s) => format!("HDD Booster: {s}; Launch preloads it into RAM in disk order"),
            None => "HDD Booster: play once with the proxy installed so it can learn which blocks the game reads".to_string(),
        });
        if analysis.storage != "HDD" {
            actions.push("HDD Booster: game is not on an HDD, DirectStorage buffered mode left off".to_string());
        }
    }

    // Keep the *first* recorded plan: applying twice must not make "High performance" the
    // plan that Restore goes back to.
    let profile_path = data_dir.join("lowspec_profile.json");
    let earlier_prev_guid = fs::read_to_string(&profile_path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get("prev_power_guid")?.as_str().map(str::to_string));
    if opts.high_power_plan {
        let current = active_power_scheme();
        match find_high_performance_scheme() {
            Some(target) => {
                prev_power_guid = earlier_prev_guid.clone().or(current.clone());
                if current.as_deref() != Some(target.as_str()) {
                    let set_out = Command::new("powercfg")
                        .creation_flags(CREATE_NO_WINDOW)
                        .args(["/setactive", &target])
                        .output();
                    if set_out.is_ok_and(|o| o.status.success()) {
                        actions.push(format!("Switched Windows Power Plan to High Performance ({target})"));
                    } else {
                        actions.push("Warning: could not switch the Windows power plan".to_string());
                    }
                }
            }
            None => actions.push("Warning: no High Performance power plan found".to_string()),
        }
    } else {
        prev_power_guid = earlier_prev_guid;
    }

    // 6. Write profile summary
    ensure_backup(&backup_dir, &mut manifest, &profile_path, "lowspec_profile")?;
    let profile_json = serde_json::json!({
        "exe": analysis.exe_name,
        "engine": analysis.detected_engine,
        "render_scale": scale,
        "target_width": target_w,
        "target_height": target_h,
        "force_display_res": opts.force_display_res,
        "mip_lod_bias": mip_bias,
        "min_mip_lod": opts.min_mip_lod,
        "fast_filter": opts.fast_filter,
        "disable_shadows": opts.disable_shadows,
        "disable_msaa": opts.disable_msaa,
        "unlock_vsync": opts.unlock_vsync,
        "high_gpu_priority": opts.high_gpu_priority,
        "prev_power_guid": prev_power_guid,
        "cas_sharpen": opts.cas_sharpen,
        "fps_cap": opts.fps_cap,
        "proxy_upscale": opts.proxy_upscale,
        "hdd_boost": opts.hdd_boost,
        "prefetch_cap_mb": opts.prefetch_cap_mb,
        "session_boost": opts.session_boost,
        "prefetch_before_launch": opts.prefetch_before_launch,
        "system_tweaks": opts.system_tweaks,
        "reg_backup": reg_backup,
        "inject": analysis.inject_mode && opts.install_dx11_proxy && analysis.safe_for_proxy,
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
                "Skipped proxy DLL: executable is not detected as 64-bit DirectX 11 / 12."
                    .to_string(),
            );
        } else if let Some(proxy_src) = sibling_tool("d3d11.dll") {
            let proxy_name = analysis.proxy_dll.clone();
            let proxy_dst = game_dir.join(&proxy_name);
            let proxy_ini = data_dir.join("lowspec_proxy.ini");

            if !analysis.inject_mode && fs::canonicalize(&proxy_src).ok() != fs::canonicalize(&proxy_dst).ok() {
                if is_our_proxy_dll(&proxy_dst) {
                    // Record that d3d11.dll belongs to LowSpecForge so Restore Original removes it cleanly
                    let dst_str = proxy_dst.to_string_lossy().into_owned();
                    if !manifest.entries.iter().any(|e| e.target_path == dst_str) {
                        manifest.entries.push(BackupEntry {
                            target_path: dst_str,
                            backup_file: None,
                        });
                    }
                } else {
                    ensure_backup(&backup_dir, &mut manifest, &proxy_dst, &proxy_name.replace('.', "_"))?;
                }
                fs::copy(&proxy_src, &proxy_dst).map_err(|e| {
                    format!("Failed copying DX11 proxy to {}: {e}", proxy_dst.display())
                })?;
            }
            ensure_backup(&backup_dir, &mut manifest, &proxy_ini, "lowspec_proxy_ini")?;
            let proxy_cfg = build_proxy_ini(opts, mip_bias, analysis.storage == "HDD");
            fs::write(&proxy_ini, proxy_cfg)
                .map_err(|e| format!("Failed writing {}: {e}", proxy_ini.display()))?;
            proxy_installed = true;
            actions.push(format!(
                "{} [MipBias=+{mip_bias:.1}, Filter={}, FPS cap={}, Upscaler={}, VSyncUnlock={}] - press F10 in-game for a 30 s benchmark",
                if analysis.inject_mode { "Rust proxy set up for injection at launch".to_string() } else { format!("Installed Rust proxy as {proxy_name}") },
                match opts.fast_filter { 2 => "Point", 1 => "Bilinear", _ => "Default" },
                if opts.fps_cap > 0.0 { format!("{:.0}", opts.fps_cap) } else { "off".into() },
                if opts.proxy_upscale { "ON" } else { "OFF" },
                if opts.unlock_vsync { "ON" } else { "OFF" },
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
    restore_desktop_display_mode();
    let analysis = scanner::analyze_exe(exe_path)?;
    let data_dir = PathBuf::from(&analysis.data_dir);
    let backup_dir = data_dir.join(".lowspec_backup");
    let manifest_path = backup_dir.join("backup_manifest.json");
    let mut actions = Vec::new();

    if let Ok(profile_txt) = fs::read_to_string(data_dir.join("lowspec_profile.json"))
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&profile_txt)
        && let Some(prev_guid) = val.get("prev_power_guid").and_then(|v| v.as_str())
    {
        let _ = Command::new("powercfg")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["/setactive", prev_guid])
            .output();
        actions.push("Restored previous Windows Power Plan".to_string());
    }

    let restored = game_boost::restore_background();
    if restored > 0 {
        actions.push(format!("Restored priority of {restored} background processes"));
    }
    if let Ok(profile_txt) = fs::read_to_string(data_dir.join("lowspec_profile.json"))
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&profile_txt)
        && let Some(list) = val.get("reg_backup").and_then(|v| v.as_array())
    {
        for e in list {
            let (Some(k), Some(v)) = (e.get("key").and_then(|x| x.as_str()), e.get("value").and_then(|x| x.as_str())) else {
                continue;
            };
            match e.get("prev").and_then(|x| x.as_u64()) {
                Some(prev) => {
                    game_boost::reg_set_dword(k, v, prev as u32);
                }
                None => game_boost::reg_delete_value(k, v),
            }
        }
        actions.push("Restored Windows Game DVR / Game Mode settings".to_string());
    }
    // Keep what the HDD booster learned: it is moved out of the game folder, not lost.
    let live_profile = data_dir.join(hdd_boost::PROFILE_NAME);
    if live_profile.is_file() {
        let saved = saved_io_profile_path(&analysis.exe_path);
        if let Some(parent) = saved.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if fs::copy(&live_profile, &saved).is_ok() {
            let _ = fs::remove_file(&live_profile);
            actions.push(format!("Saved HDD Booster profile to {}", saved.display()));
        }
    }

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

    for f in [
        "lowspec_proxy_stats.json",
        "lowspec_demo_stats.json",
        "lowspec_bench_result.json",
        "lowspec_bench_frametimes.txt",
        "lowspec_proxy.log",
        "lowspec_bench.start",
        "lowspec_proxy_stats.json.tmp",
        "lowspec_io_profile.txt.tmp",
    ] {
        let _ = fs::remove_file(data_dir.join(f));
    }

    // Restore registry GPU/FSO overrides & power plan if previously saved
    let _ = Command::new("reg")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "delete",
            r"HKCU\Software\Microsoft\DirectX\UserGpuPreferences",
            "/v",
            &analysis.exe_path,
            "/f",
        ])
        .output();
    let _ = Command::new("reg")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "delete",
            r"HKCU\Software\Microsoft\Windows NT\CurrentVersion\AppCompatFlags\Layers",
            "/v",
            &analysis.exe_path,
            "/f",
        ])
        .output();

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
    let data_dir = PathBuf::from(&analysis.data_dir);
    let mut args: Vec<String> = Vec::new();

    let mut use_high_prio = false;
    let mut inject = false;
    let mut display_switched = false;
    let mut switched_res = (0u32, 0u32);
    if let Ok(profile_txt) = fs::read_to_string(data_dir.join("lowspec_profile.json"))
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&profile_txt)
    {
        use_high_prio = val.get("high_gpu_priority").and_then(|v| v.as_bool()).unwrap_or(false);
        inject = mode_arg.is_none() && val.get("inject").and_then(|v| v.as_bool()).unwrap_or(false);
        if mode_arg.is_none()
            && val.get("force_display_res").and_then(|v| v.as_bool()).unwrap_or(false)
            && let (Some(w), Some(h)) = (
                val.get("target_width").and_then(|v| v.as_u64()),
                val.get("target_height").and_then(|v| v.as_u64()),
            )
            && w >= 640
            && h >= 480
        {
            display_switched = apply_temp_display_mode(w as u32, h as u32);
            if display_switched {
                switched_res = (w as u32, h as u32);
            }
        }
        if mode_arg.is_none()
            && let Some(arr) = val.get("launch_args").and_then(|v| v.as_array())
        {
            args.extend(arr.iter().filter_map(|a| a.as_str().map(str::to_string)));
        }
    }
    if let Some(arg) = mode_arg
        && !arg.trim().is_empty()
    {
        args.push(arg.trim().to_string());
    }
    let flags = if use_high_prio { ABOVE_NORMAL_PRIORITY_CLASS } else { 0 };
    let fail = |e: String| {
        if display_switched {
            restore_desktop_display_mode();
        }
        e
    };

    let pid = if inject {
        let dll = injectable_proxy().map_err(fail)?;
        let env = [("LOWSPECFORGE_DATA_DIR", data_dir.to_string_lossy().into_owned())];
        let pid = inject::launch_with_dll(Path::new(&analysis.exe_path), &args, Path::new(&analysis.game_dir), &dll, &env, flags)
            .map_err(fail)?;
        if display_switched {
            std::thread::spawn(move || {
                game_boost::wait_pid(pid);
                restore_desktop_display_mode();
            });
        }
        pid
    } else {
        let mut cmd = Command::new(&analysis.exe_path);
        cmd.current_dir(&analysis.game_dir).args(&args).creation_flags(flags);
        let mut child = cmd
            .spawn()
            .map_err(|e| fail(format!("Failed launching {}: {e}", analysis.exe_path)))?;
        let pid = child.id();
        if display_switched {
            std::thread::spawn(move || {
                let _ = child.wait();
                restore_desktop_display_mode();
            });
        }
        pid
    };

    Ok(format!(
        "Launched {} (PID {}{}{}{})",
        analysis.exe_name,
        pid,
        if inject { ", proxy injected - no game files modified" } else { "" },
        if display_switched {
            format!(", Scaled Display {}x{}", switched_res.0, switched_res.1)
        } else {
            String::new()
        },
        if use_high_prio { ", Above-Normal CPU Priority" } else { "" }
    ))
}

/// The proxy under a neutral name for injection (as `d3d11.dll` it would also capture later
/// `LoadLibrary("d3d11.dll")` calls by name).
fn injectable_proxy() -> Result<PathBuf, String> {
    let src = sibling_tool("d3d11.dll").ok_or("proxy DLL not found next to the launcher")?;
    let dst = runtime_dir().join("lowspec_inject.dll");
    let same = fs::metadata(&src).ok().map(|m| m.len()) == fs::metadata(&dst).ok().map(|m| m.len())
        && fs::read(&src).ok() == fs::read(&dst).ok();
    if !same {
        fs::create_dir_all(runtime_dir()).map_err(|e| e.to_string())?;
        fs::copy(&src, &dst).map_err(|e| format!("Failed preparing {}: {e}", dst.display()))?;
    }
    Ok(dst)
}

/// `lowspec_proxy.ini` for the DX11 proxy. Sampler tweaks are only enabled when they do
/// something; every key is documented in the proxy's `config.rs`.
pub fn build_proxy_ini(opts: &CompressionOptions, mip_bias: f32, on_hdd: bool) -> String {
    let sampler_tweaks = mip_bias > 0.0 || opts.min_mip_lod > 0.0 || opts.fast_filter > 0;
    format!(
        "# Generated by LowSpecForge. Edits are picked up live while the game runs\n\
         # (dstorage_buffered / io_learn apply at the next game start).\n\
         enabled={}\nmip_lod_bias={mip_bias:.2}\nmin_mip_lod={:.2}\nmax_anisotropy={}\nfast_filter={}\n\
         disable_msaa={}\nunlock_vsync={}\nfps_cap={:.0}\nupscale={}\nsharpness={:.2}\n\
         bench_duration=30\nbench_label=lowspec\ndstorage_buffered={}\nio_learn={}\n",
        sampler_tweaks as u8,
        opts.min_mip_lod.clamp(0.0, 4.0),
        if opts.fast_filter > 0 { 4 } else { 16 },
        opts.fast_filter.min(2),
        opts.disable_msaa as u8,
        opts.unlock_vsync as u8,
        opts.fps_cap.clamp(0.0, 500.0),
        opts.proxy_upscale as u8,
        opts.sharpness.clamp(0.0, 1.0),
        (opts.hdd_boost && on_hdd) as u8,
        opts.hdd_boost as u8,
    )
}

/// Where a game's learned I/O profile is kept while the game folder is restored to stock.
fn saved_io_profile_path(exe_path: &str) -> PathBuf {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in exe_path.to_ascii_lowercase().bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
    }
    app_data_dir().join("io_profiles").join(format!("{h:016x}.txt"))
}

/// Settings `launch_game` needs, read from lowspec_profile.json.
#[derive(Debug, Clone, Default)]
pub struct LaunchSettings {
    pub hdd_boost: bool,
    pub session_boost: bool,
    pub prefetch_cap_mb: u64,
    pub prefetch_before_launch: bool,
    pub game_dir: PathBuf,
    pub data_dir: PathBuf,
}

pub fn launch_settings(exe_path: &str) -> LaunchSettings {
    let game_dir = Path::new(exe_path).parent().map(PathBuf::from).unwrap_or_default();
    let data_dir = scanner::game_data_dir(&game_dir);
    let v = fs::read_to_string(data_dir.join("lowspec_profile.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .unwrap_or_default();
    LaunchSettings {
        hdd_boost: v.get("hdd_boost").and_then(|x| x.as_bool()).unwrap_or(false),
        session_boost: v.get("session_boost").and_then(|x| x.as_bool()).unwrap_or(false),
        prefetch_cap_mb: v.get("prefetch_cap_mb").and_then(|x| x.as_u64()).unwrap_or(default_prefetch_cap()),
        prefetch_before_launch: v.get("prefetch_before_launch").and_then(|x| x.as_bool()).unwrap_or(false),
        game_dir,
        data_dir,
    }
}

/// Build the prefetch plan for a launch, logging what will happen.
pub fn prefetch_plan_for(ls: &LaunchSettings, log: &dyn Fn(String)) -> Option<hdd_boost::PrefetchPlan> {
    let budget = hdd_boost::default_budget_bytes(ls.prefetch_cap_mb);
    let skip = if ls.prefetch_before_launch { 0 } else { hdd_boost::BG_SKIP_BOOT_DS };
    let plan = hdd_boost::plan(&ls.game_dir, &ls.data_dir, budget, skip).filter(|p| p.total_bytes > 0);
    match &plan {
        Some(p) => log(format!(
            "HDD Booster: preloading {} MB from {} files {} ({} MB learned, RAM budget {} MB)",
            p.total_bytes >> 20,
            p.files,
            if ls.prefetch_before_launch { "before launch" } else { "alongside the game at low disk priority" },
            p.learned_bytes >> 20,
            budget >> 20
        )),
        None if budget < 256 << 20 => log("HDD Booster: not enough free RAM for a preload right now".into()),
        None => log("HDD Booster: nothing learned yet - this session teaches it which blocks to preload".into()),
    }
    plan
}

/// Full boosted launch (used by the `--launch` command line): HDD prefetch (alongside the
/// game at low disk priority, or before it), start the game, session boost watcher.
pub fn boosted_launch(
    exe_path: &str,
    log: impl Fn(String) + Send + Clone + 'static,
) -> Result<(String, std::thread::JoinHandle<()>), String> {
    let ls = launch_settings(exe_path);
    let report = |r: hdd_boost::PrefetchReport, log: &dyn Fn(String)| {
        log(format!(
            "HDD Booster: {} MB preloaded in {:.1} s ({:.0} MB/s){}",
            r.bytes >> 20,
            r.seconds,
            r.mb_per_s,
            if r.stepped_aside { " - stopped: the game is streaming, the disk is all its own now" } else { "" }
        ));
    };
    if ls.hdd_boost
        && ls.prefetch_before_launch
        && let Some(p) = prefetch_plan_for(&ls, &log)
    {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        report(hdd_boost::run(&p, &cancel, false, |_, _| {}), &log);
    }
    let msg = launch_game(exe_path, None)?;
    let watcher = game_boost::spawn_session_watcher(PathBuf::from(exe_path), ls.session_boost, log.clone());
    if ls.hdd_boost && !ls.prefetch_before_launch {
        // Let the session boost trim background apps first: that RAM becomes cache budget.
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(4));
            if let Some(p) = prefetch_plan_for(&ls, &log) {
                let cancel = std::sync::atomic::AtomicBool::new(false);
                report(hdd_boost::run(&p, &cancel, true, |_, _| {}), &log);
            }
        });
    }
    Ok((msg, watcher))
}

fn active_power_scheme() -> Option<String> {
    let out = Command::new("powercfg")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["/getactivescheme"])
        .output()
        .ok()?;
    parse_guids(&String::from_utf8_lossy(&out.stdout)).into_iter().next()
}

fn parse_guids(text: &str) -> Vec<String> {
    text.split_whitespace()
        .filter(|s| s.len() == 36 && s.chars().filter(|&c| c == '-').count() == 4)
        .map(|s| s.to_ascii_lowercase())
        .collect()
}

/// Pick the High/Ultimate performance scheme that actually exists on this PC. OEM images
/// (ASUS, Lenovo...) often ship it under a non-standard GUID, so `setactive 8c5e7fda...`
/// silently fails there. Falls back to duplicating the built-in template.
pub fn find_high_performance_scheme() -> Option<String> {
    let list = Command::new("powercfg")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["/list"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    pick_performance_scheme(&list).or_else(|| {
        let out = Command::new("powercfg")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["/duplicatescheme", HIGH_PERF_GUID])
            .output()
            .ok()?;
        parse_guids(&String::from_utf8_lossy(&out.stdout)).into_iter().next()
    })
}

pub fn pick_performance_scheme(powercfg_list: &str) -> Option<String> {
    let mut high = None;
    for line in powercfg_list.lines() {
        let lower = line.to_ascii_lowercase();
        let Some(guid) = parse_guids(line).into_iter().next() else {
            continue;
        };
        if lower.contains("ultimate performance") || guid == ULTIMATE_PERF_GUID {
            return Some(guid);
        }
        if high.is_none() && (lower.contains("high performance") || guid == HIGH_PERF_GUID) {
            high = Some(guid);
        }
    }
    high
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

fn read_json_safe(path: &Path) -> Option<serde_json::Value> {
    for attempt in 0..2 {
        if let Ok(s) = fs::read_to_string(path)
            && let Ok(v) = serde_json::from_str(&s)
        {
            return Some(v);
        }
        if attempt == 0 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    None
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
        dir = scanner::game_data_dir(parent);
    }

    let demo_stats = read_json_safe(&dir.join("lowspec_demo_stats.json"));
    let proxy_stats = read_json_safe(&dir.join("lowspec_proxy_stats.json"));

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

    #[test]
    fn patches_ac_rogue_ini_cleanly() {
        let ini = "[Graphics_DX11]\r\nDisplayWidth=1680\r\nDisplayHeight=1050\r\nShadowQuality=3\r\nCharacterQuality=2\r\nTextureQuality=1\r\nSSAO=3\r\nVSync=1\r\nUseGodRays=1\r\n";
        let out = patch_ac_rogue_ini(ini, 1920, 1080, false);
        assert!(out.contains("DisplayWidth=1920"));
        assert!(out.contains("DisplayHeight=1080"));
        assert!(out.contains("ShadowQuality=1"));
        assert!(out.contains("SSAO=1"));
        assert!(out.contains("VSync=0"));
        assert!(out.contains("UseGodRays=0"));
        // cheap-but-pretty settings are preserved
        assert!(out.contains("CharacterQuality=2"));
        assert!(out.contains("TextureQuality=1"));
    }

    #[test]
    fn patches_black_flag_resynced_ini() {
        let ini = "[Display]\r\nFullscreenWidth=1600\r\nFullscreenHeight=900\r\nVSyncMode=1\r\n[Scalability]\r\nProfile=pc_ultra_low\r\n[Input]\r\nInputSourcesSelectorMode=1\r\n[Scalability_Custom]\r\nlighting_shadowquality=2\r\nraytracing_gi=1\r\ntextures_texturequality=2\r\nvolumetriceffects_fogquality=3\r\n";
        // 1280x720 target is lower than the player's 1600x900 -> lowered
        let out = patch_ac_black_flag_resynced_ini(ini, 1280, 720, true, true);
        for want in [
            "FullscreenWidth=1280", "FullscreenHeight=720", "VSyncMode=0", "Profile=pc_custom",
            "raytracing_gi=0", "lighting_shadowquality=0", "volumetriceffects_fogquality=0",
            "textures_texturequality=2", "InputSourcesSelectorMode=1", "terrain_quality=0",
        ] {
            assert!(out.contains(want), "missing {want}:\n{out}");
        }
        assert_eq!(out.matches("raytracing_gi=").count(), 1);
        assert!(out.ends_with("\r\n"));
        // Never raises the resolution; keeps shadows / VSync when not asked.
        let out = patch_ac_black_flag_resynced_ini(ini, 1920, 1080, false, false);
        assert!(out.contains("FullscreenWidth=1600") && out.contains("VSyncMode=1"));
        assert!(out.contains("lighting_shadowquality=2") && out.contains("raytracing_gi=0"));
    }

    #[test]
    fn finds_oem_high_performance_plan() {
        // Real output from an ASUS TUF laptop: High performance is NOT the stock GUID.
        let list = "Existing Power Schemes (* Active)\n-----------------------------------\n\
            Power Scheme GUID: 381b4222-f694-41f0-9685-ff5bb260df2e  (Balanced)\n\
            Power Scheme GUID: 64a64f24-65b9-4b56-befd-5ec1eaced9b3  (Power saver) *\n\
            Power Scheme GUID: 6fecc5ae-f350-48a5-b669-b472cb895ccf  (High performance)\n\
            Power Scheme GUID: 7613b488-6b8d-4d81-9663-891aa55dee38  (ASUS Recommended)\n";
        assert_eq!(pick_performance_scheme(list).as_deref(), Some("6fecc5ae-f350-48a5-b669-b472cb895ccf"));
        let with_ultimate = format!("{list}Power Scheme GUID: e9a42b02-d5df-448d-aa00-03f14749eb61  (Ultimate Performance)\n");
        assert_eq!(pick_performance_scheme(&with_ultimate).as_deref(), Some(ULTIMATE_PERF_GUID));
    }

    #[test]
    fn proxy_ini_has_no_sampler_tweaks_by_default() {
        let opts = CompressionOptions {
            exe_path: String::new(),
            render_scale: 1.0,
            mip_lod_bias: 0.0,
            min_mip_lod: 0.0,
            fast_filter: 0,
            disable_shadows: false,
            cas_sharpen: false,
            install_dx11_proxy: true,
            disable_msaa: false,
            unlock_vsync: false,
            high_gpu_priority: false,
            high_power_plan: false,
            force_display_res: false,
            fps_cap: 60.0,
            proxy_upscale: false,
            sharpness: 0.5,
            hdd_boost: true,
            prefetch_cap_mb: 4096,
            session_boost: false,
            prefetch_before_launch: false,
            system_tweaks: false,
        };
        let ini = build_proxy_ini(&opts, 0.0, false);
        assert!(ini.contains("enabled=0"));
        assert!(ini.contains("io_learn=1"));
        assert!(ini.contains("dstorage_buffered=0"), "buffered DirectStorage only on HDD");
        assert!(build_proxy_ini(&opts, 0.0, true).contains("dstorage_buffered=1"));
        assert!(ini.contains("fps_cap=60"));
        assert!(ini.contains("upscale=0"));
    }
}
