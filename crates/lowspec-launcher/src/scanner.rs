use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredGame {
    pub name: String,
    pub exe_path: String,
    pub source: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct GameAnalysis {
    pub exe_path: String,
    pub exe_name: String,
    pub game_dir: String,
    pub size_mb: f64,
    pub arch: String,
    pub graphics_apis: Vec<String>,
    pub detected_engine: String,
    pub anti_cheat_detected: Vec<String>,
    pub safe_for_proxy: bool,
    pub config_files: Vec<String>,
    pub proxy_installed: bool,
    pub backup_exists: bool,
    pub launch_hint: String,
}

fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    buf.get(off..off + 2).map(|s| u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    buf.get(off..off + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn contains_ascii_icase(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn inspect_pe_and_markers(exe_path: &Path) -> Result<(String, Vec<String>, bool, bool), String> {
    let mut file =
        File::open(exe_path).map_err(|e| format!("Cannot open {}: {e}", exe_path.display()))?;
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    let n = file
        .read(&mut buf)
        .map_err(|e| format!("Failed reading {}: {e}", exe_path.display()))?;
    buf.truncate(n);

    if buf.len() < 64 || &buf[0..2] != b"MZ" {
        return Err("Selected file is not a valid Windows PE (.exe) executable.".to_string());
    }
    let pe_offset = read_u32_le(&buf, 0x3C).unwrap_or(0) as usize;
    if pe_offset + 24 >= buf.len() || &buf[pe_offset..pe_offset + 4] != b"PE\0\0" {
        return Err("Missing PE header signature.".to_string());
    }

    let opt_magic = read_u16_le(&buf, pe_offset + 24).unwrap_or(0);
    let arch = match opt_magic {
        0x020B => "x64 (64-bit)".to_string(),
        0x010B => "x86 (32-bit)".to_string(),
        _ => "Unknown PE".to_string(),
    };

    let mut apis = Vec::new();
    for (dll, label) in [
        (&b"d3d11.dll"[..], "DirectX 11"),
        (&b"d3d12.dll"[..], "DirectX 12"),
        (&b"dxgi.dll"[..], "DXGI"),
        (&b"d3d9.dll"[..], "DirectX 9"),
        (&b"vulkan-1.dll"[..], "Vulkan"),
        (&b"opengl32.dll"[..], "OpenGL"),
    ] {
        if contains_ascii_icase(&buf, dll) {
            apis.push(label.to_string());
        }
    }
    if apis.is_empty() {
        apis.push("Win32 / Unknown Graphics API".to_string());
    }

    let is_ue = contains_ascii_icase(&buf, b"UnrealEngine")
        || contains_ascii_icase(&buf, b"UE4")
        || contains_ascii_icase(&buf, b"UE5");
    let is_unity = contains_ascii_icase(&buf, b"UnityPlayer");

    Ok((arch, apis, is_ue, is_unity))
}

fn scan_dir_depth(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.is_dir() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name != ".lowspec_backup" && name != "target" {
                scan_dir_depth(&path, depth - 1, out);
            }
        } else if path.is_file() {
            out.push(path);
        }
    }
}

fn discover_user_configs(exe_name: &str, game_dir: &Path, out: &mut Vec<String>) {
    let stem = Path::new(exe_name)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let stripped_stem = stem
        .replace("-Win64-Shipping", "")
        .replace("-WinGDK-Shipping", "");

    // Check %LOCALAPPDATA%\<Game>\Saved\Config\WindowsNoEditor or Windows
    if let Ok(local_app) = env::var("LOCALAPPDATA") {
        let mut candidates = vec![stem.clone(), stripped_stem.clone()];
        if let Some(dir_name) = game_dir.file_name().map(|s| s.to_string_lossy().to_string()) {
            candidates.push(dir_name);
        }
        for folder in candidates {
            if folder.is_empty() {
                continue;
            }
            for sub in ["WindowsNoEditor", "Windows", "WindowsClient"] {
                let cfg_dir = PathBuf::from(&local_app)
                    .join(&folder)
                    .join("Saved")
                    .join("Config")
                    .join(sub);
                for file_name in ["Engine.ini", "Scalability.ini", "GameUserSettings.ini"] {
                    let p = cfg_dir.join(file_name);
                    if p.is_file() {
                        let s = p.to_string_lossy().into_owned();
                        if !out.contains(&s) {
                            out.push(s);
                        }
                    }
                }
            }
        }
    }

    // Check Rockstar RDR2 Documents settings XML
    if exe_name.to_ascii_lowercase().contains("rdr2")
        && let Ok(profile) = env::var("USERPROFILE")
    {
        let rdr2_xml = PathBuf::from(profile)
            .join("Documents")
            .join("Rockstar Games")
            .join("Red Dead Redemption 2")
            .join("Settings")
            .join("system.xml");
        if rdr2_xml.is_file() {
            let s = rdr2_xml.to_string_lossy().into_owned();
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
}

pub fn analyze_exe(exe_path_str: &str) -> Result<GameAnalysis, String> {
    let trimmed = exe_path_str.trim().trim_matches('"');
    let exe_path = PathBuf::from(trimmed);
    if !exe_path.is_file() {
        return Err(format!("Executable not found: {}", exe_path.display()));
    }

    let meta =
        fs::metadata(&exe_path).map_err(|e| format!("Failed reading file metadata: {e}"))?;
    let size_mb = (meta.len() as f64 / (1024.0 * 1024.0) * 100.0).round() / 100.0;

    let (arch, graphics_apis, pe_ue, pe_unity) = inspect_pe_and_markers(&exe_path)?;
    let exe_name = exe_path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let game_dir = exe_path
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));

    let mut nearby_files = Vec::new();
    scan_dir_depth(&game_dir, 2, &mut nearby_files);
    if let Some(parent) = game_dir.parent()
        && game_dir
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains("binaries")
    {
        scan_dir_depth(parent, 2, &mut nearby_files);
    }

    let mut anti_cheat_detected = Vec::new();
    let mut config_files = Vec::new();
    let mut has_unity_dll = pe_unity;
    let mut has_ue_folder = pe_ue;

    for f in &nearby_files {
        let lower = f.to_string_lossy().to_ascii_lowercase();
        let fname = f
            .file_name()
            .map(|s| s.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();

        if fname == "unityplayer.dll" || lower.contains("_data\\managed") {
            has_unity_dll = true;
        }
        if lower.contains("engine\\binaries")
            || fname == "engine.ini"
            || fname == "scalability.ini"
            || fname == "gameusersettings.ini"
        {
            has_ue_folder = true;
        }
        for (marker, label) in [
            ("easyanticheat", "Easy Anti-Cheat"),
            ("battleye", "BattlEye"),
            ("vgk", "Riot Vanguard"),
            ("ricochet", "COD Ricochet"),
            ("fairfight", "FairFight"),
        ] {
            if lower.contains(marker) && !anti_cheat_detected.contains(&label.to_string()) {
                anti_cheat_detected.push(label.to_string());
            }
        }
        if (fname.ends_with(".ini") || fname == "system.xml" || fname.ends_with(".cfg"))
            && config_files.len() < 16
        {
            config_files.push(f.to_string_lossy().into_owned());
        }
    }

    discover_user_configs(&exe_name, &game_dir, &mut config_files);

    let detected_engine = if exe_name.eq_ignore_ascii_case("lowspec-demo.exe") {
        "LowSpecForge DX11 + HLSL Engine".to_string()
    } else if has_ue_folder {
        "Unreal Engine (UE4 / UE5)".to_string()
    } else if has_unity_dll {
        "Unity Engine".to_string()
    } else if exe_name.to_ascii_lowercase().contains("rdr2") {
        "Rockstar RAGE Engine".to_string()
    } else if graphics_apis.iter().any(|a| a == "DirectX 11") {
        "Generic DirectX 11 Title".to_string()
    } else {
        "Standalone Windows Executable".to_string()
    };

    let is_dx11_x64 = arch.starts_with("x64") && graphics_apis.iter().any(|a| a == "DirectX 11");
    let safe_for_proxy = is_dx11_x64 && anti_cheat_detected.is_empty();

    let launch_hint = if detected_engine.contains("Unreal") {
        "Supports Unreal config compression + optional -dx11 / -USEALLAVAILABLECORES launch flags."
            .to_string()
    } else if detected_engine.contains("Unity") {
        "Supports Unity low-res launch flags (-force-d3d11 -screen-width/-screen-height) + DX11 proxy."
            .to_string()
    } else if detected_engine.contains("RAGE") {
        "Supports RDR2 system.xml shadow/volumetrics reduction + DX11/DX12 budget presets."
            .to_string()
    } else if safe_for_proxy {
        "64-bit DirectX 11 offline game: DX11 sampler/MSAA proxy & profile overrides supported."
            .to_string()
    } else {
        "Config & safe launch management only (DX11 proxy disabled for safety/compatibility)."
            .to_string()
    };

    let proxy_installed =
        game_dir.join("d3d11.dll").is_file() && game_dir.join("lowspec_proxy.ini").is_file();
    let backup_exists = game_dir
        .join(".lowspec_backup")
        .join("backup_manifest.json")
        .is_file();

    Ok(GameAnalysis {
        exe_path: exe_path.to_string_lossy().into_owned(),
        exe_name,
        game_dir: game_dir.to_string_lossy().into_owned(),
        size_mb,
        arch,
        graphics_apis,
        detected_engine,
        anti_cheat_detected,
        safe_for_proxy,
        config_files,
        proxy_installed,
        backup_exists,
        launch_hint,
    })
}

pub fn pick_exe_dialog() -> Result<Option<String>, String> {
    let script = r#"
Add-Type -AssemblyName System.Windows.Forms
$dlg = New-Object System.Windows.Forms.OpenFileDialog
$dlg.Title = 'Select Offline Game Executable (.exe)'
$dlg.Filter = 'Game Executables (*.exe)|*.exe|All files (*.*)|*.*'
$dlg.Multiselect = $false
if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {
    Write-Output $dlg.FileName
}
"#;
    let out = Command::new("powershell")
        .args(["-NoProfile", "-STA", "-Command", script])
        .output()
        .map_err(|e| format!("Failed opening Windows file dialog: {e}"))?;

    if !out.status.success() {
        return Err("File picker was unavailable or cancelled.".to_string());
    }
    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if path.is_empty() {
        Ok(None)
    } else {
        Ok(Some(path))
    }
}

pub fn discover_games(demo_exe: Option<&Path>) -> Vec<DiscoveredGame> {
    let mut found = Vec::new();
    if let Some(demo) = demo_exe
        && demo.is_file()
    {
        found.push(DiscoveredGame {
            name: "LowSpecForge 3D DX11 + HLSL Test Game".to_string(),
            exe_path: demo.to_string_lossy().into_owned(),
            source: "Built-in Benchmark".to_string(),
        });
    }

    let search_roots = [
        (r"C:\Games", "Local Games"),
        (r"D:\Games", "D: Games"),
        (r"E:\Games", "E: Games"),
        (r"C:\Program Files (x86)\Steam\steamapps\common", "Steam"),
        (r"D:\SteamLibrary\steamapps\common", "Steam (D:)"),
        (r"C:\Program Files\Epic Games", "Epic Games"),
        (r"D:\Epic Games", "Epic Games (D:)"),
    ];

    for (root, source) in search_roots {
        let root_path = Path::new(root);
        let Ok(game_dirs) = fs::read_dir(root_path) else {
            continue;
        };
        for game_dir in game_dirs.filter_map(|e| e.ok()).take(25) {
            let dir_path = game_dir.path();
            if !dir_path.is_dir() {
                continue;
            }
            let Ok(files) = fs::read_dir(&dir_path) else {
                continue;
            };
            for file in files.filter_map(|e| e.ok()) {
                let fp = file.path();
                if fp.is_file()
                    && fp.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"))
                {
                    let fname = file.file_name().to_string_lossy().into_owned();
                    let lower = fname.to_ascii_lowercase();
                    if !lower.contains("unins") && !lower.contains("crash") && !lower.contains("redist") {
                        found.push(DiscoveredGame {
                            name: game_dir.file_name().to_string_lossy().into_owned(),
                            exe_path: fp.to_string_lossy().into_owned(),
                            source: source.to_string(),
                        });
                        break;
                    }
                }
            }
        }
    }

    found
}
