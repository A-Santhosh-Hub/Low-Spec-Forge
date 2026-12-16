//! Game session boost: what "game booster" tools do, done carefully and undone on exit.
//!
//! While the game runs, the user's own background apps (browser, OneDrive, launchers,
//! updaters, chat clients ...) get:
//! * CPU priority BELOW_NORMAL: the game's threads win every contended time slice,
//! * I/O priority LOW: on an HDD their disk reads queue *behind* the game's streaming,
//! * memory priority LOW, plus a one-off working-set trim: their pages are the first the
//!   memory manager reuses, so the game's data (and the HDD booster's prefetched blocks)
//!   stays in RAM.
//! System services and other users' processes cannot be opened without admin and are never
//! touched. Every change is recorded (pid + creation time) and reverted when the game exits,
//! or on the next launcher start if the launcher was closed first.

use std::ffi::c_void;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::ProcessStatus::{K32EmptyWorkingSet, K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, GetPriorityClass, GetProcessTimes, IDLE_PRIORITY_CLASS,
    MEMORY_PRIORITY_INFORMATION, MEMORY_PRIORITY_LOW, MEMORY_PRIORITY_NORMAL, OpenProcess,
    PROCESS_CREATION_FLAGS, PROCESS_NAME_WIN32, PROCESS_QUERY_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_SET_QUOTA, PROCESS_SYNCHRONIZE,
    ProcessMemoryPriority, QueryFullProcessImageNameW, SetPriorityClass, SetProcessInformation,
    WaitForSingleObject,
};
use windows::core::PWSTR;

use crate::optimizer::app_data_dir;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const PROCESS_IO_PRIORITY: u32 = 33;
const IO_PRIORITY_LOW: u32 = 1;
const IO_PRIORITY_NORMAL: u32 = 2;

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtSetInformationProcess(process: HANDLE, class: u32, info: *const c_void, len: u32) -> i32;
}

/// Never demoted: shell/desktop, input, audio, voice chat / streaming / overlays, GPU driver
/// helpers. Demoting these causes audio crackle, input lag or a frozen taskbar.
const KEEP: &[&str] = &[
    "explorer.exe", "dwm.exe", "csrss.exe", "winlogon.exe", "ctfmon.exe", "textinputhost.exe",
    "sihost.exe", "fontdrvhost.exe", "audiodg.exe", "startmenuexperiencehost.exe",
    "shellexperiencehost.exe", "shellhost.exe", "applicationframehost.exe", "taskmgr.exe",
    "discord.exe", "discordptb.exe", "discordcanary.exe", "teamspeak.exe", "ts3client_win64.exe",
    "obs64.exe", "obs32.exe", "streamlabs obs.exe", "nvcontainer.exe", "nvidia share.exe",
    "nvidia overlay.exe", "nvsphelper64.exe", "gamebar.exe", "gamebarftserver.exe",
    "gameinputsvc.exe", "rtkaudueservice64.exe", "msiafterburner.exe", "rtss.exe",
    "lowspecforge.exe", "lowspecforge-v1.0.0.exe", "lowspec-launcher.exe", "conhost.exe",
    "openconsole.exe", "windowsterminal.exe", "securityhealthsystray.exe", "lockapp.exe",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Demoted {
    pid: u32,
    creation: u64,
    prev_class: u32,
    name: String,
}

#[derive(Debug, Clone, Default)]
pub struct BoostReport {
    pub demoted: usize,
    pub trimmed_mb: u64,
    pub names: Vec<String>,
}

fn state_path() -> PathBuf {
    app_data_dir().join("session_boost.json")
}

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn creation_time(h: HANDLE) -> u64 {
    let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    if unsafe { GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) }.is_ok() {
        ((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64
    } else {
        0
    }
}

fn image_path(h: HANDLE) -> Option<PathBuf> {
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    unsafe { QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) }.ok()?;
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
}

fn working_set_bytes(h: HANDLE) -> u64 {
    let mut pmc = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    if unsafe { K32GetProcessMemoryInfo(h, &mut pmc, pmc.cb) }.as_bool() {
        pmc.WorkingSetSize as u64
    } else {
        0
    }
}

fn set_io_priority(h: HANDLE, prio: u32) {
    let _ = unsafe { NtSetInformationProcess(h, PROCESS_IO_PRIORITY, &prio as *const u32 as *const c_void, 4) };
}

fn set_memory_priority(h: HANDLE, prio: windows::Win32::System::Threading::MEMORY_PRIORITY) {
    let info = MEMORY_PRIORITY_INFORMATION { MemoryPriority: prio };
    let _ = unsafe {
        SetProcessInformation(
            h,
            ProcessMemoryPriority,
            &info as *const _ as *const c_void,
            size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
        )
    };
}

/// (pid, exe name) for every process.
fn list_processes() -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return out;
    };
    let snap = OwnedHandle(snap);
    let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    if unsafe { Process32FirstW(snap.0, &mut e) }.is_ok() {
        loop {
            let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            out.push((e.th32ProcessID, String::from_utf16_lossy(&e.szExeFile[..len])));
            if unsafe { Process32NextW(snap.0, &mut e) }.is_err() {
                break;
            }
        }
    }
    out
}

/// Find a running process by its full image path.
pub fn find_process_by_path(exe: &Path) -> Option<u32> {
    let name = exe.file_name()?.to_string_lossy().to_ascii_lowercase();
    let want = exe.to_string_lossy().to_ascii_lowercase();
    list_processes()
        .into_iter()
        .filter(|(_, n)| n.to_ascii_lowercase() == name)
        .find(|(pid, _)| {
            let Ok(h) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, *pid) }) else {
                return false;
            };
            let h = OwnedHandle(h);
            image_path(h.0).is_some_and(|p| p.to_string_lossy().to_ascii_lowercase() == want)
        })
        .map(|(pid, _)| pid)
}

/// Demote the user's background processes. `game_dir`: helpers living in the game folder
/// (crash reporters, launch stubs) are left alone.
pub fn boost_background(game_pid: u32, game_dir: &Path) -> BoostReport {
    restore_background(); // never stack two sessions
    let me = std::process::id();
    let game_dir_lc = game_dir.to_string_lossy().to_ascii_lowercase();
    let mut report = BoostReport::default();
    let mut record: Vec<Demoted> = Vec::new();
    let access = PROCESS_SET_INFORMATION | PROCESS_QUERY_INFORMATION | PROCESS_SET_QUOTA;

    for (pid, name) in list_processes() {
        let lname = name.to_ascii_lowercase();
        if pid <= 4 || pid == me || pid == game_pid || KEEP.contains(&lname.as_str()) {
            continue;
        }
        // Fails (access denied) for services, elevated and other users' processes: good.
        let Ok(h) = (unsafe { OpenProcess(access, false, pid) }) else {
            continue;
        };
        let h = OwnedHandle(h);
        if image_path(h.0).is_some_and(|p| p.to_string_lossy().to_ascii_lowercase().starts_with(&game_dir_lc)) {
            continue;
        }
        let prev = unsafe { GetPriorityClass(h.0) };
        if prev == 0 || prev == IDLE_PRIORITY_CLASS.0 || prev == BELOW_NORMAL_PRIORITY_CLASS.0 {
            continue; // already background-friendly, or unreadable
        }
        if unsafe { SetPriorityClass(h.0, BELOW_NORMAL_PRIORITY_CLASS) }.is_err() {
            continue;
        }
        set_io_priority(h.0, IO_PRIORITY_LOW);
        set_memory_priority(h.0, MEMORY_PRIORITY_LOW);
        let before = working_set_bytes(h.0);
        let _ = unsafe { K32EmptyWorkingSet(h.0) };
        report.trimmed_mb += before.saturating_sub(working_set_bytes(h.0)) >> 20;
        record.push(Demoted { pid, creation: creation_time(h.0), prev_class: prev, name: name.clone() });
        report.names.push(name);
    }
    report.demoted = record.len();
    report.names.sort_unstable();
    report.names.dedup();
    if let Ok(json) = serde_json::to_string_pretty(&record) {
        let _ = fs::create_dir_all(app_data_dir());
        let _ = fs::write(state_path(), json);
    }
    report
}

/// Undo `boost_background`. Safe to call any time; returns how many processes were restored.
pub fn restore_background() -> usize {
    let Ok(text) = fs::read_to_string(state_path()) else {
        return 0;
    };
    let list: Vec<Demoted> = serde_json::from_str(&text).unwrap_or_default();
    let mut restored = 0;
    for d in list {
        let Ok(h) = (unsafe { OpenProcess(PROCESS_SET_INFORMATION | PROCESS_QUERY_INFORMATION, false, d.pid) }) else {
            continue; // exited
        };
        let h = OwnedHandle(h);
        if creation_time(h.0) != d.creation {
            continue; // pid reused by another process
        }
        let _ = unsafe { SetPriorityClass(h.0, PROCESS_CREATION_FLAGS(d.prev_class)) };
        set_io_priority(h.0, IO_PRIORITY_NORMAL);
        set_memory_priority(h.0, MEMORY_PRIORITY_NORMAL);
        restored += 1;
    }
    let _ = fs::remove_file(state_path());
    restored
}

/// Block until process `pid` exits.
pub fn wait_pid(pid: u32) {
    if let Ok(h) = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
        let h = OwnedHandle(h);
        let _ = unsafe { WaitForSingleObject(h.0, u32::MAX) };
    }
}

/// Wait for the game (by full path) to appear, boost while it runs, restore when it exits.
/// Launch stubs that re-spawn the real exe are handled because we look the process up by path.
pub fn spawn_session_watcher(
    exe: PathBuf,
    boost: bool,
    log: impl Fn(String) + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let game_dir = exe.parent().map(PathBuf::from).unwrap_or_default();
        let deadline = Instant::now() + Duration::from_secs(180);
        let pid = loop {
            if let Some(pid) = find_process_by_path(&exe) {
                break pid;
            }
            if Instant::now() > deadline {
                log("Session watcher: game process not found within 3 minutes".into());
                return;
            }
            std::thread::sleep(Duration::from_millis(700));
        };
        let start = Instant::now();
        if boost {
            let r = boost_background(pid, &game_dir);
            log(format!(
                "Game Boost ON (PID {pid}): {} background processes -> low CPU/I-O/memory priority, {} MB of their RAM trimmed",
                r.demoted, r.trimmed_mb
            ));
        }
        // Wait for this pid, then for any re-spawned instance with the same path.
        let mut current = pid;
        loop {
            if let Ok(h) = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, current) } {
                let h = OwnedHandle(h);
                let _ = unsafe { WaitForSingleObject(h.0, u32::MAX) };
            }
            std::thread::sleep(Duration::from_secs(2));
            match find_process_by_path(&exe) {
                Some(next) if next != current => current = next,
                _ => break,
            }
        }
        if boost {
            let n = restore_background();
            log(format!(
                "Game exited after {:.0} min: restored priority of {n} background processes",
                start.elapsed().as_secs_f64() / 60.0
            ));
        }
    })
}

// ---------------------------------------------------------------------------------------------
// Registry switches (per-user, no admin): Game DVR background recording off, Game Mode on.
// ---------------------------------------------------------------------------------------------

pub const REG_TWEAKS: &[(&str, &str, u32)] = &[
    // Background recording ("record what happened") encodes video constantly: costs FPS + VRAM.
    (r"HKCU\System\GameConfigStore", "GameDVR_Enabled", 0),
    (r"HKCU\Software\Microsoft\Windows\CurrentVersion\GameDVR", "AppCaptureEnabled", 0),
    // Game Mode: Windows deprioritises Update / background work while a game is in front.
    (r"HKCU\Software\Microsoft\GameBar", "AutoGameModeEnabled", 1),
];

pub fn reg_query_dword(key: &str, value: &str) -> Option<u32> {
    let out = Command::new("reg")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["query", key, "/v", value])
        .output()
        .ok()?;
    parse_reg_dword(&String::from_utf8_lossy(&out.stdout), value)
}

pub fn parse_reg_dword(text: &str, value: &str) -> Option<u32> {
    text.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        (it.next()? == value && it.next()? == "REG_DWORD")
            .then(|| it.next())
            .flatten()
            .and_then(|v| u32::from_str_radix(v.trim_start_matches("0x"), 16).ok())
    })
}

pub fn reg_set_dword(key: &str, value: &str, data: u32) -> bool {
    Command::new("reg")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["add", key, "/v", value, "/t", "REG_DWORD", "/d", &data.to_string(), "/f"])
        .output()
        .is_ok_and(|o| o.status.success())
}

pub fn reg_delete_value(key: &str, value: &str) {
    let _ = Command::new("reg")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["delete", key, "/v", value, "/f"])
        .output();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_reg_query_output() {
        let out = "\r\nHKEY_CURRENT_USER\\System\\GameConfigStore\r\n    GameDVR_Enabled    REG_DWORD    0x1\r\n\r\n";
        assert_eq!(parse_reg_dword(out, "GameDVR_Enabled"), Some(1));
        assert_eq!(parse_reg_dword(out, "Other"), None);
    }

    #[test]
    fn finds_own_process_by_path() {
        let me = std::env::current_exe().unwrap();
        assert_eq!(find_process_by_path(&me), Some(std::process::id()));
    }
}
