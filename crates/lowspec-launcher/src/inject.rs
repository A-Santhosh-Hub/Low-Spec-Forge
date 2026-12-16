//! Injection launch: run the proxy inside a game whose folder we may not write to.
//!
//! Many games are installed by an elevated installer (or carried over from an old Windows
//! install) so the folder is read-only for the normal user, and `dxgi.dll` / `d3d11.dll`
//! cannot be dropped next to the exe without admin rights. Instead we:
//! 1. start the game suspended (its main thread has not run a single instruction),
//! 2. make it `LoadLibraryW` our proxy from `%LOCALAPPDATA%\LowSpecForge\runtime`,
//! 3. resume it.
//!
//! The proxy sees it was loaded under its own name and redirects the exe's DXGI / D3D11 /
//! DirectStorage imports to itself. Its ini, stats and I/O profile live in
//! `LOWSPECFORGE_DATA_DIR`. No game file is modified and no admin rights are needed.

use std::ffi::c_void;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Diagnostics::Debug::WriteProcessMemory;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx, VirtualFreeEx};
use windows::Win32::System::Threading::{
    CreateRemoteThread, GetExitCodeThread, LPTHREAD_START_ROUTINE, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
    TerminateProcess, WaitForSingleObject,
};
use windows::core::{s, w};

const CREATE_SUSPENDED: u32 = 0x0000_0004;

/// Start `exe` suspended with `dll` loaded before its first instruction. Returns the pid.
pub fn launch_with_dll(
    exe: &Path,
    args: &[String],
    cwd: &Path,
    dll: &Path,
    env: &[(&str, String)],
    creation_flags: u32,
) -> Result<u32, String> {
    let mut cmd = Command::new(exe);
    cmd.args(args).current_dir(cwd).creation_flags(creation_flags | CREATE_SUSPENDED);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let child = cmd.spawn().map_err(|e| format!("Failed starting {}: {e}", exe.display()))?;
    let pid = child.id();
    let process = HANDLE(child.as_raw_handle());

    let result = unsafe { load_remote(process, dll) };
    if let Err(e) = result {
        let _ = unsafe { TerminateProcess(process, 1) };
        return Err(e);
    }
    resume_all_threads(pid)?;
    Ok(pid)
}

unsafe fn load_remote(process: HANDLE, dll: &Path) -> Result<(), String> {
    let wide: Vec<u16> = dll.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
    let bytes = wide.len() * 2;
    let remote = unsafe { VirtualAllocEx(process, None, bytes, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
    if remote.is_null() {
        return Err("VirtualAllocEx failed".into());
    }
    let free = || unsafe {
        let _ = VirtualFreeEx(process, remote, 0, MEM_RELEASE);
    };
    if unsafe { WriteProcessMemory(process, remote, wide.as_ptr() as *const c_void, bytes, None) }.is_err() {
        free();
        return Err("WriteProcessMemory failed".into());
    }
    // kernel32 is mapped at the same address in every process of this boot session.
    let k32 = unsafe { GetModuleHandleW(w!("kernel32.dll")) }.map_err(|e| e.to_string())?;
    let load_library = unsafe { GetProcAddress(k32, s!("LoadLibraryW")) }.ok_or("LoadLibraryW not found")?;
    let start: LPTHREAD_START_ROUTINE = Some(unsafe { core::mem::transmute(load_library) });
    let thread = unsafe { CreateRemoteThread(process, None, 0, start, Some(remote), 0, None) }
        .map_err(|e| format!("CreateRemoteThread failed: {e}"))?;
    let waited = unsafe { WaitForSingleObject(thread, 30_000) };
    let mut code = 0u32;
    let _ = unsafe { GetExitCodeThread(thread, &mut code) };
    let _ = unsafe { CloseHandle(thread) };
    free();
    if waited != WAIT_OBJECT_0 {
        return Err("proxy load timed out".into());
    }
    if code == 0 {
        return Err(format!("the game could not load {}", dll.display()));
    }
    Ok(())
}

fn resume_all_threads(pid: u32) -> Result<(), String> {
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }.map_err(|e| e.to_string())?;
    let mut te = THREADENTRY32 { dwSize: size_of::<THREADENTRY32>() as u32, ..Default::default() };
    let mut resumed = 0;
    if unsafe { Thread32First(snap, &mut te) }.is_ok() {
        loop {
            if te.th32OwnerProcessID == pid
                && let Ok(t) = unsafe { OpenThread(THREAD_SUSPEND_RESUME, false, te.th32ThreadID) }
            {
                // Only the suspended main thread has a non-zero suspend count.
                if unsafe { ResumeThread(t) } > 0 {
                    resumed += 1;
                }
                let _ = unsafe { CloseHandle(t) };
            }
            if unsafe { Thread32Next(snap, &mut te) }.is_err() {
                break;
            }
        }
    }
    let _ = unsafe { CloseHandle(snap) };
    if resumed == 0 {
        return Err("could not resume the game's main thread".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injects_proxy_into_suspended_process() {
        let src = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/release/d3d11.dll");
        if !src.is_file() {
            return; // proxy not built yet
        }
        let dir = std::env::temp_dir().join(format!("lsf_inject_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dll = dir.join("lowspec_inject.dll");
        std::fs::copy(&src, &dll).unwrap();
        let data = dir.join("data");
        let pid = launch_with_dll(
            Path::new(r"C:\Windows\System32\cmd.exe"),
            &["/c".into(), "exit".into()],
            &dir,
            &dll,
            &[("LOWSPECFORGE_DATA_DIR", data.to_string_lossy().into_owned())],
            0x0800_0000,
        )
        .expect("injection launch");
        assert!(pid > 0);
    }
}
