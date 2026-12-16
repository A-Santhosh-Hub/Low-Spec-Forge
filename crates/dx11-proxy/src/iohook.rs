//! HDD support inside the game process.
//!
//! 1. **DirectStorage buffered I/O.** DirectStorage opens game archives with
//!    `FILE_FLAG_NO_BUFFERING`, so every read bypasses the Windows RAM file cache. That is
//!    right for NVMe but terrible for a 5400 rpm HDD: a block that is streamed out and back in
//!    costs another ~15 ms seek. DirectStorage 1.2 has an official switch for slow HDDs
//!    (`DSTORAGE_CONFIGURATION1::ForceFileBuffering`, which also requires `DisableBypassIO`).
//!    We call `DStorageSetConfiguration1` right before the game's first `DStorageGetFactory`.
//!
//! 2. **Block-level read learning.** `ReadFile` and `BuildIoRingReadFile` calls made by the
//!    game exe and by `dstoragecore.dll` are recorded as 1 MiB chunks per game file. The set
//!    is merged across sessions into `lowspec_io_profile.txt`; the launcher's HDD booster
//!    then pre-reads exactly those chunks, in on-disk order (sequential = fast on an HDD),
//!    into the standby cache before the game starts.
//!
//! Hooks are plain IAT patches of the exe and dstoragecore.dll (normal and delay-load
//! imports), so nothing system-wide is touched. With both options off nothing is patched.

use std::collections::HashMap;
use std::ffi::c_void;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, Once, OnceLock};
use std::time::Instant;

use windows::Win32::Foundation::{E_FAIL, HANDLE, HMODULE};
use windows::Win32::Storage::FileSystem::{
    FILE_CURRENT, FILE_NAME_NORMALIZED, FILE_TYPE_DISK, GetFileSizeEx, GetFileType,
    GetFinalPathNameByHandleW, SetFilePointerEx,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect};
use windows::core::{BOOL, GUID, HRESULT, PCSTR, PCWSTR, w};

pub const CHUNK_SHIFT: u32 = 20; // 1 MiB
pub const PROFILE_NAME: &str = "lowspec_io_profile.txt";

pub(crate) static PROCESS_START: OnceLock<Instant> = OnceLock::new();

static WANT_BUFFERED: AtomicBool = AtomicBool::new(false);
static WANT_LEARN: AtomicBool = AtomicBool::new(false);
/// Result of DStorageSetConfiguration1: 0 = not attempted, 1 = applied, 2 = failed.
pub(crate) static DSTORAGE_BUFFERED_STATE: AtomicU64 = AtomicU64::new(0);
static DSTORAGE_CONFIG_HR: AtomicU64 = AtomicU64::new(0);
pub(crate) static READS_TRACED: AtomicU64 = AtomicU64::new(0);
static DS_OPENS_UNBUFFERED: AtomicU64 = AtomicU64::new(0);
static DS_OPENS_BUFFERED: AtomicU64 = AtomicU64::new(0);
static EXE_HOOK_ONCE: Once = Once::new();
static DSCORE_HOOK_ONCE: Once = Once::new();
static DS_CONFIG_ONCE: Once = Once::new();

// ---------------------------------------------------------------------------------------------
// IAT patching
// ---------------------------------------------------------------------------------------------

unsafe fn rd_u16(p: *const u8) -> u16 {
    unsafe { (p as *const u16).read_unaligned() }
}
unsafe fn rd_u32(p: *const u8) -> u32 {
    unsafe { (p as *const u32).read_unaligned() }
}
unsafe fn rd_u64(p: *const u8) -> u64 {
    unsafe { (p as *const u64).read_unaligned() }
}

unsafe fn cstr_eq(p: *const u8, name: &[u8]) -> bool {
    for (i, &b) in name.iter().enumerate() {
        if unsafe { *p.add(i) } != b {
            return false;
        }
    }
    unsafe { *p.add(name.len()) == 0 }
}

unsafe fn write_slot(slot: *mut usize, value: usize) -> bool {
    if unsafe { slot.read_volatile() } == value {
        return true;
    }
    let mut old = PAGE_PROTECTION_FLAGS(0);
    if unsafe { VirtualProtect(slot.cast(), 8, PAGE_READWRITE, &mut old) }.is_err() {
        return false;
    }
    unsafe { slot.write_volatile(value) };
    let mut dummy = PAGE_PROTECTION_FLAGS(0);
    let _ = unsafe { VirtualProtect(slot.cast(), 8, old, &mut dummy) };
    true
}

/// Patch every import of `func` (any DLL, normal or delay-load) in `module` to `hook`.
/// Returns how many IAT slots now point at the hook. x64 PE only.
pub unsafe fn patch_iat(module: HMODULE, func: &[u8], hook: usize) -> usize {
    let base = module.0 as *const u8;
    if base.is_null() || unsafe { rd_u16(base) } != 0x5A4D {
        return 0;
    }
    let nt = unsafe { base.add(rd_u32(base.add(0x3C)) as usize) };
    if unsafe { rd_u32(nt) } != 0x0000_4550 {
        return 0;
    }
    let opt = unsafe { nt.add(24) };
    if unsafe { rd_u16(opt) } != 0x20B {
        return 0;
    }
    let dir = |i: usize| unsafe {
        let d = opt.add(112 + i * 8);
        (rd_u32(d) as usize, rd_u32(d.add(4)) as usize)
    };
    let mut patched = 0;

    // Normal imports: IMAGE_IMPORT_DESCRIPTOR (20 bytes)
    let (imp_rva, imp_size) = dir(1);
    if imp_rva != 0 && imp_size != 0 {
        let mut desc = unsafe { base.add(imp_rva) };
        loop {
            let (int_rva, name_rva, iat_rva) =
                unsafe { (rd_u32(desc) as usize, rd_u32(desc.add(12)), rd_u32(desc.add(16)) as usize) };
            if name_rva == 0 {
                break;
            }
            if int_rva != 0 && iat_rva != 0 {
                patched += unsafe { patch_thunks(base, int_rva, iat_rva, func, hook) };
            }
            desc = unsafe { desc.add(20) };
        }
    }

    // Delay-load imports: ImgDelayDescr (32 bytes, RVA based)
    let (dly_rva, dly_size) = dir(13);
    if dly_rva != 0 && dly_size != 0 {
        let mut desc = unsafe { base.add(dly_rva) };
        loop {
            let (attrs, name_rva, iat_rva, int_rva) = unsafe {
                (rd_u32(desc), rd_u32(desc.add(4)), rd_u32(desc.add(12)) as usize, rd_u32(desc.add(16)) as usize)
            };
            if name_rva == 0 {
                break;
            }
            if attrs & 1 == 1 && int_rva != 0 && iat_rva != 0 {
                patched += unsafe { patch_thunks(base, int_rva, iat_rva, func, hook) };
            }
            desc = unsafe { desc.add(32) };
        }
    }
    patched
}

unsafe fn patch_thunks(base: *const u8, int_rva: usize, iat_rva: usize, func: &[u8], hook: usize) -> usize {
    let mut n = 0;
    let mut i = 0usize;
    loop {
        let entry = unsafe { rd_u64(base.add(int_rva + i * 8)) };
        if entry == 0 {
            break;
        }
        if entry & (1 << 63) == 0 {
            let name = unsafe { base.add((entry as usize & 0x7FFF_FFFF) + 2) };
            if unsafe { cstr_eq(name, func) } {
                let slot = unsafe { base.add(iat_rva + i * 8) } as *mut usize;
                if unsafe { write_slot(slot, hook) } {
                    n += 1;
                }
            }
        }
        i += 1;
        if i > 100_000 {
            break;
        }
    }
    n
}

fn proc_in(module: PCWSTR, name: &[u8]) -> usize {
    let Ok(m) = (unsafe { GetModuleHandleW(module) }) else {
        return 0;
    };
    unsafe { GetProcAddress(m, PCSTR(name.as_ptr())) }.map_or(0, |f| f as usize)
}

// ---------------------------------------------------------------------------------------------
// Install
// ---------------------------------------------------------------------------------------------

/// Called from DllMain (PROCESS_ATTACH) and again on the first DXGI/D3D call: it only reads
/// the ini and patches the exe's IAT (no LoadLibrary, no threads).
pub fn install_exe_hooks() {
    let _ = PROCESS_START.get_or_init(Instant::now);
    EXE_HOOK_ONCE.call_once(|| {
        let cfg = crate::config();
        WANT_BUFFERED.store(cfg.dstorage_buffered, Ordering::Relaxed);
        WANT_LEARN.store(cfg.io_learn, Ordering::Relaxed);
    });
    let buffered = WANT_BUFFERED.load(Ordering::Relaxed);
    let learn = WANT_LEARN.load(Ordering::Relaxed);
    if !buffered && !learn {
        return;
    }
    let Ok(exe) = (unsafe { GetModuleHandleW(PCWSTR::null()) }) else {
        return;
    };
    unsafe {
        patch_iat(exe, b"DStorageGetFactory", hooked_dstorage_get_factory as *const () as usize);
        if learn {
            patch_iat(exe, b"ReadFile", hooked_read_file as *const () as usize);
            patch_iat(exe, b"CloseHandle", hooked_close_handle as *const () as usize);
        }
    }
}

fn install_dstoragecore_hooks() {
    DSCORE_HOOK_ONCE.call_once(|| {
        let Ok(core) = (unsafe { GetModuleHandleW(w!("dstoragecore.dll")) }) else {
            crate::log_event("dstoragecore.dll not loaded yet: DirectStorage reads not traced");
            return;
        };
        let mut n = unsafe { patch_iat(core, b"CreateFileW", hooked_create_file_w as *const () as usize) };
        if WANT_LEARN.load(Ordering::Relaxed) {
            n += unsafe { patch_iat(core, b"ReadFile", hooked_read_file as *const () as usize) };
            n += unsafe { patch_iat(core, b"BuildIoRingReadFile", hooked_build_ioring_read_file as *const () as usize) };
            n += unsafe { patch_iat(core, b"CloseHandle", hooked_close_handle as *const () as usize) };
        }
        crate::log_event(&format!("dstoragecore.dll hooked ({n} IAT slots)"));
    });
}

// ---------------------------------------------------------------------------------------------
// DirectStorage
// ---------------------------------------------------------------------------------------------

/// `DSTORAGE_CONFIGURATION1` (dstorage.h, DirectStorage 1.2). Zero = runtime defaults.
#[repr(C)]
#[derive(Default)]
struct DStorageConfiguration1 {
    num_submit_threads: u32,
    num_builtin_cpu_decompression_threads: i32,
    force_mapping_layer: BOOL,
    disable_bypass_io: BOOL,
    disable_telemetry: BOOL,
    disable_gpu_decompression_metacommand: BOOL,
    disable_gpu_decompression: BOOL,
    force_file_buffering: BOOL,
}

type FnDStorageGetFactory = unsafe extern "system" fn(*const GUID, *mut *mut c_void) -> HRESULT;
type FnDStorageSetConfiguration1 = unsafe extern "system" fn(*const DStorageConfiguration1) -> HRESULT;

unsafe extern "system" fn hooked_dstorage_get_factory(riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    let real = proc_in(w!("dstorage.dll"), b"DStorageGetFactory\0");
    if real == 0 {
        return E_FAIL;
    }
    configure_dstorage();
    let f: FnDStorageGetFactory = unsafe { core::mem::transmute(real) };
    let hr = unsafe { f(riid, ppv) };
    install_dstoragecore_hooks();
    if WANT_LEARN.load(Ordering::Relaxed) {
        crate::start_writer_thread();
    }
    hr
}

/// Apply ForceFileBuffering once, before the game's first DStorageGetFactory.
fn configure_dstorage() {
    DS_CONFIG_ONCE.call_once(|| {
        if !WANT_BUFFERED.load(Ordering::Relaxed) {
            return;
        }
        let set = proc_in(w!("dstorage.dll"), b"DStorageSetConfiguration1\0");
        if set == 0 {
            DSTORAGE_BUFFERED_STATE.store(2, Ordering::Relaxed);
            crate::log_event("DirectStorage < 1.2: DStorageSetConfiguration1 missing, buffered I/O unavailable");
            return;
        }
        let cfg = DStorageConfiguration1 {
            disable_bypass_io: BOOL(1), // required by ForceFileBuffering
            force_file_buffering: BOOL(1),
            ..Default::default()
        };
        let f: FnDStorageSetConfiguration1 = unsafe { core::mem::transmute(set) };
        let hr = unsafe { f(&cfg) };
        DSTORAGE_CONFIG_HR.store(hr.0 as u32 as u64, Ordering::Relaxed);
        DSTORAGE_BUFFERED_STATE.store(if hr.is_ok() { 1 } else { 2 }, Ordering::Relaxed);
        crate::log_event(&format!("DirectStorage ForceFileBuffering hr=0x{:08x}", hr.0));
    });
}

/// Load `name` from the folder `beside` was loaded from (same file the game would load).
fn load_beside(beside: PCWSTR, name: &str) -> bool {
    let Ok(m) = (unsafe { GetModuleHandleW(beside) }) else {
        return false;
    };
    let mut buf = vec![0u16; 1024];
    let len = unsafe { windows::Win32::System::LibraryLoader::GetModuleFileNameW(Some(m), &mut buf) } as usize;
    let path = String::from_utf16_lossy(&buf[..len]);
    let Some((dir, _)) = path.rsplit_once('\\') else {
        return false;
    };
    let full = format!("{dir}\\{name}");
    if !Path::new(&full).is_file() {
        return false;
    }
    let wide: Vec<u16> = full.encode_utf16().chain(Some(0)).collect();
    unsafe { windows::Win32::System::LibraryLoader::LoadLibraryW(PCWSTR(wide.as_ptr())) }.is_ok()
}

/// Does the exe's import table name `dll` (case-insensitive)? Works on protected exes too:
/// the directory is intact even when the protector resolves the IAT itself.
pub fn exe_imports(dll: &str) -> bool {
    let Ok(exe) = (unsafe { GetModuleHandleW(PCWSTR::null()) }) else {
        return false;
    };
    let base = exe.0 as *const u8;
    unsafe {
        let nt = base.add(rd_u32(base.add(0x3C)) as usize);
        let opt = nt.add(24);
        if rd_u16(opt) != 0x20B {
            return false;
        }
        let rva = rd_u32(opt.add(112 + 8)) as usize;
        if rva == 0 {
            return false;
        }
        let mut desc = base.add(rva);
        loop {
            let name_rva = rd_u32(desc.add(12)) as usize;
            if name_rva == 0 {
                return false;
            }
            let mut n = String::new();
            let mut p = base.add(name_rva);
            while *p != 0 && n.len() < 64 {
                n.push(*p as char);
                p = p.add(1);
            }
            if n.eq_ignore_ascii_case(dll) {
                return true;
            }
            desc = desc.add(20);
        }
    }
}

/// Started from DllMain; runs once the loader lock is released, i.e. while the game's main
/// thread is still in early startup. Protected executables (Denuvo-style stubs) rebuild their
/// own import table after we patched it, so everything that must not be missed is done here
/// at a level the protector does not touch:
/// * DirectStorage HDD config is set directly in dstorage.dll (before the game's factory),
/// * dstoragecore.dll is loaded early and its (unprotected) imports are traced,
/// * in injected mode, the DXGI / D3D11 classes are hooked through their shared vtables.
pub fn spawn_early_init(injected: bool) {
    let buffered = WANT_BUFFERED.load(Ordering::Relaxed);
    let learn = WANT_LEARN.load(Ordering::Relaxed);
    if !injected && !buffered && !learn {
        return;
    }
    let _ = std::thread::Builder::new().name("lowspec-init".into()).spawn(move || {
        let has_ds = unsafe { GetModuleHandleW(w!("dstorage.dll")) }.is_ok()
            || (exe_imports("dstorage.dll") && crate::game_dir().is_some_and(|d| {
                let p = d.join("dstorage.dll");
                let wide: Vec<u16> = p.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
                p.is_file() && unsafe { windows::Win32::System::LibraryLoader::LoadLibraryW(PCWSTR(wide.as_ptr())) }.is_ok()
            }));
        if has_ds && buffered {
            configure_dstorage();
        }
        if injected {
            crate::hook_graphics_classes(exe_imports("d3d11.dll"));
        }
        if has_ds && (buffered || learn) {
            if unsafe { GetModuleHandleW(w!("dstoragecore.dll")) }.is_err() {
                load_beside(w!("dstorage.dll"), "dstoragecore.dll");
            }
            install_dstoragecore_hooks();
        }
        if learn {
            crate::start_writer_thread();
        }
        crate::log_event(&format!("early init done (injected={injected}, directstorage={has_ds})"));
    });
}

type FnCreateFileW =
    unsafe extern "system" fn(PCWSTR, u32, u32, *const c_void, u32, u32, HANDLE) -> HANDLE;

unsafe extern "system" fn hooked_create_file_w(
    name: PCWSTR,
    access: u32,
    share: u32,
    sa: *const c_void,
    disposition: u32,
    flags: u32,
    template: HANDLE,
) -> HANDLE {
    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    if flags & FILE_FLAG_NO_BUFFERING != 0 {
        DS_OPENS_UNBUFFERED.fetch_add(1, Ordering::Relaxed);
    } else {
        DS_OPENS_BUFFERED.fetch_add(1, Ordering::Relaxed);
    }
    let real = proc_in(w!("kernel32.dll"), b"CreateFileW\0");
    if real == 0 {
        return HANDLE(-1isize as *mut c_void);
    }
    let f: FnCreateFileW = unsafe { core::mem::transmute(real) };
    unsafe { f(name, access, share, sa, disposition, flags, template) }
}

// ---------------------------------------------------------------------------------------------
// Read tracing
// ---------------------------------------------------------------------------------------------

#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    h_event: *mut c_void,
}

/// `IORING_HANDLE_REF`: 16 bytes, so the x64 ABI passes it by pointer.
#[repr(C)]
struct IoRingHandleRef {
    kind: u32, // 0 = raw handle, 1 = registered index
    handle: usize,
}

type FnReadFile = unsafe extern "system" fn(HANDLE, *mut c_void, u32, *mut u32, *mut Overlapped) -> BOOL;
type FnCloseHandle = unsafe extern "system" fn(HANDLE) -> BOOL;
type FnBuildIoRingReadFile = unsafe extern "system" fn(
    *mut c_void,
    *const IoRingHandleRef,
    *const c_void,
    u32,
    u64,
    usize,
    u32,
) -> HRESULT;

static REAL_READ_FILE: OnceLock<usize> = OnceLock::new();
static REAL_CLOSE_HANDLE: OnceLock<usize> = OnceLock::new();
static REAL_IORING_READ: OnceLock<usize> = OnceLock::new();

unsafe extern "system" fn hooked_read_file(
    h: HANDLE,
    buf: *mut c_void,
    n: u32,
    read: *mut u32,
    ov: *mut Overlapped,
) -> BOOL {
    if let Some(idx) = file_index(h) {
        let offset = if ov.is_null() {
            let mut pos = 0i64;
            unsafe { SetFilePointerEx(h, 0, Some(&mut pos), FILE_CURRENT) }.map_or(None, |_| Some(pos as u64))
        } else {
            let o = unsafe { &*ov };
            Some(o.offset as u64 | ((o.offset_high as u64) << 32))
        };
        if let Some(off) = offset {
            record(idx, off, n as u64);
        }
    }
    let real = *REAL_READ_FILE.get_or_init(|| proc_in(w!("kernel32.dll"), b"ReadFile\0"));
    if real == 0 {
        return BOOL(0);
    }
    let f: FnReadFile = unsafe { core::mem::transmute(real) };
    unsafe { f(h, buf, n, read, ov) }
}

unsafe extern "system" fn hooked_build_ioring_read_file(
    ring: *mut c_void,
    file_ref: *const IoRingHandleRef,
    data_ref: *const c_void,
    n: u32,
    offset: u64,
    user: usize,
    flags: u32,
) -> HRESULT {
    if let Some(r) = unsafe { file_ref.as_ref() }
        && r.kind == 0
        && let Some(idx) = file_index(HANDLE(r.handle as *mut c_void))
    {
        record(idx, offset, n as u64);
    }
    let real = *REAL_IORING_READ.get_or_init(|| proc_in(w!("kernelbase.dll"), b"BuildIoRingReadFile\0"));
    if real == 0 {
        return E_FAIL;
    }
    let f: FnBuildIoRingReadFile = unsafe { core::mem::transmute(real) };
    unsafe { f(ring, file_ref, data_ref, n, offset, user, flags) }
}

unsafe extern "system" fn hooked_close_handle(h: HANDLE) -> BOOL {
    if TRACKING.load(Ordering::Relaxed)
        && let Ok(mut g) = IO.lock()
        && let Some(st) = g.as_mut()
    {
        st.handles.remove(&(h.0 as usize));
    }
    let real = *REAL_CLOSE_HANDLE.get_or_init(|| proc_in(w!("kernel32.dll"), b"CloseHandle\0"));
    if real == 0 {
        return BOOL(0);
    }
    let f: FnCloseHandle = unsafe { core::mem::transmute(real) };
    unsafe { f(h) }
}

#[derive(Default)]
pub struct FileRec {
    pub rel: String,
    pub size: u64,
    /// chunk index -> first time it was read in any session (deciseconds after process start)
    pub chunks: HashMap<u32, u32>,
}

struct IoState {
    handles: HashMap<usize, Option<u32>>,
    files: Vec<FileRec>,
    by_path: HashMap<String, u32>,
    dirty: bool,
}

static IO: Mutex<Option<IoState>> = Mutex::new(None);
static TRACKING: AtomicBool = AtomicBool::new(false);

fn with_state<R>(f: impl FnOnce(&mut IoState) -> R) -> Option<R> {
    let mut g = IO.lock().ok()?;
    let st = g.get_or_insert_with(|| {
        TRACKING.store(true, Ordering::Relaxed);
        let mut st = IoState { handles: HashMap::new(), files: Vec::new(), by_path: HashMap::new(), dirty: false };
        if let Some(dir) = crate::data_dir()
            && let Ok(text) = fs::read_to_string(dir.join(PROFILE_NAME))
        {
            st.files = parse_profile(&text);
            for (i, f) in st.files.iter().enumerate() {
                st.by_path.insert(f.rel.to_ascii_lowercase(), i as u32);
            }
        }
        st
    });
    Some(f(st))
}

/// Map a handle to a game-file index (cached per handle). Non-disk handles and files outside
/// the game folder map to None.
fn file_index(h: HANDLE) -> Option<u32> {
    if h.0.is_null() || h.0 as isize == -1 {
        return None;
    }
    let key = h.0 as usize;
    if let Some(Some(cached)) = with_state(|st| st.handles.get(&key).copied()) {
        return cached;
    }
    // Resolve outside the lock: these are syscalls.
    let resolved = resolve_rel_path(h).map(|(rel, size)| (rel, size));
    with_state(|st| {
        let idx = resolved.map(|(rel, size)| {
            let lower = rel.to_ascii_lowercase();
            if let Some(&i) = st.by_path.get(&lower) {
                st.files[i as usize].size = size;
                i
            } else {
                let i = st.files.len() as u32;
                st.files.push(FileRec { rel, size, chunks: HashMap::new() });
                st.by_path.insert(lower, i);
                i
            }
        });
        st.handles.insert(key, idx);
        idx
    })
    .flatten()
}

fn resolve_rel_path(h: HANDLE) -> Option<(String, u64)> {
    if unsafe { GetFileType(h) } != FILE_TYPE_DISK {
        return None;
    }
    let mut buf = vec![0u16; 1024];
    let len = unsafe { GetFinalPathNameByHandleW(h, &mut buf, FILE_NAME_NORMALIZED) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..len]);
    let full = full.strip_prefix(r"\\?\").unwrap_or(&full).to_string();
    let rel = rel_to_game_dir(&full, crate::game_dir()?)?;
    if rel.to_ascii_lowercase().starts_with("lowspec_") {
        return None;
    }
    let mut size = 0i64;
    let _ = unsafe { GetFileSizeEx(h, &mut size) };
    Some((rel, size.max(0) as u64))
}

fn rel_to_game_dir(full: &str, dir: &Path) -> Option<String> {
    let dir = dir.to_string_lossy();
    let dir = dir.strip_prefix(r"\\?\").unwrap_or(&dir).trim_end_matches('\\');
    if full.len() <= dir.len() + 1 || !full[..dir.len()].eq_ignore_ascii_case(dir) {
        return None;
    }
    let rest = &full[dir.len()..];
    rest.strip_prefix('\\').map(str::to_string)
}

fn record(idx: u32, offset: u64, len: u64) {
    if len == 0 {
        return;
    }
    READS_TRACED.fetch_add(1, Ordering::Relaxed);
    let t_ds = PROCESS_START.get().map_or(0, |s| (s.elapsed().as_millis() / 100) as u32);
    let first = (offset >> CHUNK_SHIFT) as u32;
    let last = ((offset + len - 1) >> CHUNK_SHIFT) as u32;
    with_state(|st| {
        let f = &mut st.files[idx as usize];
        for c in first..=last {
            if let std::collections::hash_map::Entry::Vacant(e) = f.chunks.entry(c) {
                e.insert(t_ds);
                st.dirty = true;
            }
        }
    });
}

// ---------------------------------------------------------------------------------------------
// Profile file
// ---------------------------------------------------------------------------------------------

/// Text format (merged across sessions):
/// ```text
/// F <tab> relative\path.forge <tab> file_size
/// R <tab> first_chunk <tab> chunk_count <tab> first_touch_deciseconds
/// ```
pub fn serialize_profile(files: &[FileRec]) -> String {
    let mut out = String::from("# LowSpecForge I/O profile v1 (chunk = 1 MiB)\n");
    for f in files.iter().filter(|f| !f.chunks.is_empty()) {
        let _ = writeln!(out, "F\t{}\t{}", f.rel, f.size);
        let mut keys: Vec<u32> = f.chunks.keys().copied().collect();
        keys.sort_unstable();
        let mut i = 0;
        while i < keys.len() {
            let start = keys[i];
            let mut j = i;
            let mut first = f.chunks[&start];
            while j + 1 < keys.len() && keys[j + 1] == keys[j] + 1 {
                j += 1;
                first = first.min(f.chunks[&keys[j]]);
            }
            let _ = writeln!(out, "R\t{}\t{}\t{}", start, j - i + 1, first);
            i = j + 1;
        }
    }
    out
}

pub fn parse_profile(text: &str) -> Vec<FileRec> {
    let mut files: Vec<FileRec> = Vec::new();
    for line in text.lines() {
        let mut parts = line.split('\t');
        match parts.next() {
            Some("F") => {
                let rel = parts.next().unwrap_or("").to_string();
                let size = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                if !rel.is_empty() {
                    files.push(FileRec { rel, size, chunks: HashMap::new() });
                }
            }
            Some("R") => {
                let nums: Vec<u32> = parts.filter_map(|s| s.parse().ok()).collect();
                if let (Some(f), [start, count, first]) = (files.last_mut(), nums.as_slice()) {
                    for c in *start..start.saturating_add((*count).min(1 << 20)) {
                        f.chunks.insert(c, *first);
                    }
                }
            }
            _ => {}
        }
    }
    files
}

/// Called by the telemetry thread every few seconds.
pub fn flush_if_dirty() {
    if !TRACKING.load(Ordering::Relaxed) {
        return;
    }
    let payload = with_state(|st| {
        if !st.dirty {
            return None;
        }
        st.dirty = false;
        Some(serialize_profile(&st.files))
    })
    .flatten();
    if let Some(p) = payload {
        crate::write_atomic(PROFILE_NAME, &p);
    }
}

pub fn learned_mib() -> u64 {
    if !TRACKING.load(Ordering::Relaxed) {
        return 0;
    }
    with_state(|st| st.files.iter().map(|f| f.chunks.len() as u64).sum()).unwrap_or(0)
}

pub fn status_json() -> String {
    format!(
        "\"dstorage_buffered\": {}, \"dstorage_config_hr\": \"0x{:08x}\", \"dstorage_opens_unbuffered\": {}, \"dstorage_opens_buffered\": {}, \"io_learn\": {}, \"io_reads_traced\": {}, \"io_learned_mib\": {}",
        match DSTORAGE_BUFFERED_STATE.load(Ordering::Relaxed) {
            1 => "\"on\"",
            2 => "\"failed\"",
            _ => if WANT_BUFFERED.load(Ordering::Relaxed) { "\"pending\"" } else { "\"off\"" },
        },
        DSTORAGE_CONFIG_HR.load(Ordering::Relaxed),
        DS_OPENS_UNBUFFERED.load(Ordering::Relaxed),
        DS_OPENS_BUFFERED.load(Ordering::Relaxed),
        WANT_LEARN.load(Ordering::Relaxed),
        READS_TRACED.load(Ordering::Relaxed),
        learned_mib(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_roundtrip_merges_runs() {
        let mut f = FileRec { rel: r"data\a.forge".into(), size: 10 << 20, chunks: HashMap::new() };
        for (c, t) in [(0, 5), (1, 3), (2, 9), (7, 1)] {
            f.chunks.insert(c, t);
        }
        let text = serialize_profile(&[f]);
        assert!(text.contains("R\t0\t3\t3"), "{text}");
        assert!(text.contains("R\t7\t1\t1"), "{text}");
        let back = parse_profile(&text);
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].chunks.len(), 4);
        assert_eq!(back[0].size, 10 << 20);
    }

    #[test]
    fn relative_path_inside_game_dir_only() {
        let dir = Path::new(r"D:\GAMES\Game");
        assert_eq!(rel_to_game_dir(r"D:\games\game\Data\x.forge", dir).as_deref(), Some(r"Data\x.forge"));
        assert_eq!(rel_to_game_dir(r"D:\GAMES\Game2\x.forge", dir), None);
        assert_eq!(rel_to_game_dir(r"C:\Windows\x.dll", dir), None);
    }
}
