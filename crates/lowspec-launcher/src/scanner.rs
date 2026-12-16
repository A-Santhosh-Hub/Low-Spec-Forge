use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::collections::HashMap;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use serde::Serialize;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{FOLDERID_Documents, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

/// The user's real Documents folder. `%USERPROFILE%\Documents` is wrong whenever OneDrive
/// (or a moved library) redirects it, which is the default on most Windows 11 laptops.
pub fn documents_dir() -> Option<PathBuf> {
    unsafe {
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Documents, KF_FLAG_DEFAULT, None) {
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const _));
            if let Some(s) = s.filter(|s| !s.is_empty()) {
                return Some(PathBuf::from(s));
            }
        }
    }
    env::var("USERPROFILE").ok().map(|p| PathBuf::from(p).join("Documents"))
}

static STORAGE_CACHE: Mutex<Option<HashMap<char, String>>> = Mutex::new(None);

/// "SSD", "HDD" or "Unknown" for the drive holding `path` (cached per drive letter).
pub fn storage_kind(path: &Path) -> String {
    let Some(letter) = path
        .to_string_lossy()
        .chars()
        .next()
        .filter(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_uppercase())
    else {
        return "Unknown".into();
    };
    if let Ok(g) = STORAGE_CACHE.lock()
        && let Some(v) = g.as_ref().and_then(|m| m.get(&letter))
    {
        return v.clone();
    }
    let script = format!(
        "$n=(Get-Partition -DriveLetter {letter} -ErrorAction SilentlyContinue).DiskNumber; (Get-PhysicalDisk | Where-Object {{ $_.DeviceId -eq \"$n\" }}).MediaType"
    );
    let kind = Command::new("powershell")
        .creation_flags(0x0800_0000)
        .args(["-NoProfile", "-Command", &script])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .map(|s| match s.as_str() {
            "SSD" => "SSD".to_string(),
            "HDD" => "HDD".to_string(),
            _ => "Unknown".to_string(),
        })
        .unwrap_or_else(|| "Unknown".into());
    if let Ok(mut g) = STORAGE_CACHE.lock() {
        g.get_or_insert_with(HashMap::new).insert(letter, kind.clone());
    }
    kind
}

static WRITABLE_CACHE: Mutex<Option<HashMap<PathBuf, bool>>> = Mutex::new(None);

/// Can the current user create files in `dir`? (Folders installed by an elevated installer
/// or left over from an old Windows install often are read-only.) Cached per folder.
pub fn dir_writable(dir: &Path) -> bool {
    if let Ok(g) = WRITABLE_CACHE.lock()
        && let Some(&w) = g.as_ref().and_then(|m| m.get(dir))
    {
        return w;
    }
    let probe = dir.join(format!("lowspec_write_probe_{}.tmp", std::process::id()));
    let w = fs::write(&probe, b"x").is_ok();
    let _ = fs::remove_file(&probe);
    if let Ok(mut g) = WRITABLE_CACHE.lock() {
        g.get_or_insert_with(HashMap::new).insert(dir.to_path_buf(), w);
    }
    w
}

/// Where LowSpecForge keeps a game's ini / profile / stats / I/O profile / backups: the game
/// folder when writable, else `%LOCALAPPDATA%\LowSpecForge\gamedata\<folder>-<hash>`.
pub fn game_data_dir(game_dir: &Path) -> PathBuf {
    if dir_writable(game_dir) {
        return game_dir.to_path_buf();
    }
    let mut h: u32 = 0x811c_9dc5;
    for b in game_dir.to_string_lossy().to_ascii_lowercase().bytes() {
        h = (h ^ b as u32).wrapping_mul(0x0100_0193);
    }
    let name: String = game_dir
        .file_name()
        .map(|n| n.to_string_lossy().chars().filter(|c| c.is_ascii_alphanumeric()).take(32).collect())
        .unwrap_or_default();
    crate::optimizer::app_data_dir().join("gamedata").join(format!("{name}-{h:08x}"))
}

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
    /// Which name the LowSpecForge proxy is installed under for this game:
    /// "d3d11.dll" (DX11: sampler tweaks + upscaler + stats) or "dxgi.dll" (DX12: stats,
    /// limiter, DirectStorage HDD mode, I/O learning). Empty when not supported.
    pub proxy_dll: String,
    /// Folder for LowSpecForge's files for this game (see `game_data_dir`).
    pub data_dir: String,
    /// The game folder is read-only: the proxy is injected at launch instead of copied.
    pub inject_mode: bool,
    pub config_files: Vec<String>,
    pub proxy_installed: bool,
    pub backup_exists: bool,
    pub launch_hint: String,
    /// "SSD" / "HDD" / "Unknown" for the game's drive.
    pub storage: String,
    /// Plain-language problems found during analysis (HDD install, DX12-only, ...).
    pub warnings: Vec<String>,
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
    let mut header = vec![0u8; 4096];
    let n = file
        .read(&mut header)
        .map_err(|e| format!("Failed reading {}: {e}", exe_path.display()))?;
    header.truncate(n);

    if header.len() < 64 || &header[0..2] != b"MZ" {
        return Err("Selected file is not a valid Windows PE (.exe) executable.".to_string());
    }
    let pe_offset = read_u32_le(&header, 0x3C).unwrap_or(0) as usize;
    if pe_offset + 24 >= header.len() || &header[pe_offset..pe_offset + 4] != b"PE\0\0" {
        return Err("Missing PE header signature.".to_string());
    }

    let opt_magic = read_u16_le(&header, pe_offset + 24).unwrap_or(0);
    let arch = match opt_magic {
        0x020B => "x64 (64-bit)".to_string(),
        0x010B => "x86 (32-bit)".to_string(),
        _ => "Unknown PE".to_string(),
    };

    // Stream file in 4 MB chunks (with 64-byte overlap) so large 60-500 MB games still detect all DLL imports
    let mut found_apis = [false; 6];
    let api_patterns: [(&[u8], &str); 6] = [
        (b"d3d11.dll", "DirectX 11"),
        (b"d3d12.dll", "DirectX 12"),
        (b"dxgi.dll", "DXGI"),
        (b"d3d9.dll", "DirectX 9"),
        (b"vulkan-1.dll", "Vulkan"),
        (b"opengl32.dll", "OpenGL"),
    ];
    let mut is_ue = false;
    let mut is_unity = false;

    use std::io::Seek;
    let _ = file.seek(std::io::SeekFrom::Start(0));
    let mut buf = vec![0u8; 4 * 1024 * 1024 + 64];
    let mut carry = 0usize;
    let mut total_scanned = 0usize;
    const MAX_SCAN_BYTES: usize = 128 * 1024 * 1024;

    loop {
        if total_scanned >= MAX_SCAN_BYTES {
            break;
        }
        let read_n = file
            .read(&mut buf[carry..])
            .map_err(|e| format!("Failed reading {}: {e}", exe_path.display()))?;
        if read_n == 0 {
            break;
        }
        total_scanned += read_n;
        let slice_len = carry + read_n;
        let slice = &buf[..slice_len];

        for (idx, (dll, _)) in api_patterns.iter().enumerate() {
            if !found_apis[idx] && contains_ascii_icase(slice, dll) {
                found_apis[idx] = true;
            }
        }
        if !is_ue {
            is_ue = contains_ascii_icase(slice, b"UnrealEngine")
                || contains_ascii_icase(slice, b"UE4")
                || contains_ascii_icase(slice, b"UE5");
        }
        if !is_unity {
            is_unity = contains_ascii_icase(slice, b"UnityPlayer");
        }

        if slice_len > 64 {
            buf.copy_within(slice_len - 64..slice_len, 0);
            carry = 64;
        } else {
            carry = 0;
        }
    }

    let mut apis: Vec<String> = api_patterns
        .iter()
        .enumerate()
        .filter(|(idx, _)| found_apis[*idx])
        .map(|(_, (_, label))| (*label).to_string())
        .collect();
    if apis.is_empty() {
        apis.push("Win32 / Unknown Graphics API".to_string());
    }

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

    let docs = documents_dir();

    // Check Rockstar RDR2 Documents settings XML
    if exe_name.to_ascii_lowercase().contains("rdr2")
        && let Some(docs) = &docs
    {
        let rdr2_xml = docs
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

    // Check Assassin's Creed Rogue Documents settings INI
    if (exe_name.eq_ignore_ascii_case("ACC.exe")
        || game_dir.to_string_lossy().to_ascii_lowercase().contains("rogue"))
        && let Some(docs) = &docs
    {
        let ac_ini = docs
            .join("Assassin's Creed Rogue")
            .join("AssassinRogue.ini");
        if ac_ini.is_file() {
            let s = ac_ini.to_string_lossy().into_owned();
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }

    // Assassin's Creed Black Flag Resynced (DX12 remake)
    if exe_name.eq_ignore_ascii_case("ACBlackFlag.exe")
        && let Some(docs) = &docs
    {
        let ini = docs.join("Assassin's Creed Black Flag Resynced").join("ACBlackFlag.ini");
        if ini.is_file() {
            let s = ini.to_string_lossy().into_owned();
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
    } else if exe_name.eq_ignore_ascii_case("ACBlackFlag.exe") {
        "Ubisoft Anvil DX12 (Assassin's Creed Black Flag Resynced)".to_string()
    } else if exe_name.eq_ignore_ascii_case("ACC.exe")
        || config_files
            .iter()
            .any(|p| p.to_ascii_lowercase().ends_with("assassinrogue.ini"))
    {
        "Ubisoft AnvilNext (Assassin's Creed Rogue)".to_string()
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

    let has_dx11 = graphics_apis.iter().any(|a| a == "DirectX 11");
    let dx12_only = !has_dx11 && graphics_apis.iter().any(|a| a == "DirectX 12");
    let is_x64 = arch.starts_with("x64");
    let proxy_dll = if !is_x64 || !anti_cheat_detected.is_empty() {
        String::new()
    } else if has_dx11 {
        "d3d11.dll".to_string()
    } else if dx12_only {
        "dxgi.dll".to_string()
    } else {
        String::new()
    };
    let safe_for_proxy = !proxy_dll.is_empty();
    let has_builtin_upscaler = nearby_files.iter().any(|f| {
        let n = f.file_name().map(|s| s.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        n.contains("fidelityfx") || n.contains("xess") || n.starts_with("nvngx") || n.contains("sl.interposer")
    });

    let storage = storage_kind(&game_dir);
    let mut warnings = Vec::new();
    if storage == "HDD" {
        warnings.push(
            "Installed on a mechanical HDD: streaming seeks cause the big frame-time spikes. Enable HDD Booster: it learns the blocks the game reads and preloads them into RAM in disk order, and switches DirectStorage games to the RAM-cached HDD mode."
                .to_string(),
        );
    }
    if dx12_only {
        warnings.push(
            "DirectX 12 game: the proxy is installed as dxgi.dll (frame-time stats, F10 benchmark, FPS limiter, HDD mode). Sampler tweaks and the proxy upscaler are DX11-only; use the game's own FSR / XeSS."
                .to_string(),
        );
    }
    if has_builtin_upscaler {
        warnings.push(
            "Game ships FSR / XeSS: on GTX 16-series use FSR or XeSS (DLSS needs an RTX GPU). Frame generation roughly doubles displayed FPS when the base is >= 35-40 FPS."
                .to_string(),
        );
    }

    let launch_hint = if detected_engine.contains("Black Flag Resynced") {
        "DX12 + DirectStorage Anvil title: dxgi.dll proxy (stats, limiter, DirectStorage HDD buffered mode, block learning) + HDD Booster prefetch. Tune in-game: FSR/XeSS Performance, ray-traced GI off."
            .to_string()
    } else if detected_engine.contains("Assassin's Creed Rogue") {
        "Supports AssassinRogue.ini resolution scaling & shadow/postFX stripping + DX11 proxy & live FPS counter."
            .to_string()
    } else if detected_engine.contains("Unreal") {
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

    let data_dir = game_data_dir(&game_dir);
    let inject_mode = !proxy_dll.is_empty() && data_dir != game_dir;
    let proxy_installed = !proxy_dll.is_empty()
        && (inject_mode || game_dir.join(&proxy_dll).is_file())
        && data_dir.join("lowspec_proxy.ini").is_file();
    let backup_exists = data_dir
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
        proxy_dll,
        data_dir: data_dir.to_string_lossy().into_owned(),
        inject_mode,
        config_files,
        proxy_installed,
        backup_exists,
        launch_hint,
        storage,
        warnings,
    })
}

pub fn pick_exe_dialog() -> Option<String> {
    rfd::FileDialog::new()
        .set_title("Select Offline Game Executable (.exe)")
        .add_filter("Game Executables", &["exe"])
        .pick_file()
        .map(|p| p.to_string_lossy().into_owned())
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
