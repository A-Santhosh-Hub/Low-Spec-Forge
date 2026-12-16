//! HDD Booster: learned block prefetch.
//!
//! A 5400 rpm laptop HDD reads ~80-100 MB/s sequentially but only a few MB/s when a game
//! streams small blocks from all over a 24 GB archive (each seek ~15 ms). The proxy records
//! which 1 MiB blocks of which files the game really reads (`lowspec_io_profile.txt`, merged
//! across sessions). Before launch we read exactly those blocks back **sorted by file and
//! offset**, so the disk does one sweep instead of thousands of seeks, and the data lands in
//! the Windows standby cache (RAM). When the game asks for it later, it is a RAM hit.
//!
//! Blocks first touched early in a session (boot, menus, the area you saved in) are chosen
//! first when the profile is bigger than the RAM budget.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use std::os::windows::io::AsRawHandle;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    FILE_IO_PRIORITY_HINT_INFO, FileIoPriorityHintInfo, IoPriorityHintLow, SetFileInformationByHandle,
};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

pub const PROFILE_NAME: &str = "lowspec_io_profile.txt";
const CHUNK: u64 = 1 << 20;
/// Read through gaps up to this many chunks: one 2 MiB over-read is cheaper than a seek.
const MAX_GAP_CHUNKS: u32 = 2;
const READ_BLOCK: usize = 8 << 20;
/// Alongside the game: small reads, so a game request never waits long behind ours.
const BG_READ_BLOCK: usize = 2 << 20;
/// A 2 MiB sequential read on an idle laptop HDD takes ~25-35 ms. Much slower means the game
/// is using the disk: back off and let it.
const BG_BUSY_MS: u128 = 70;
/// Alongside the game, skip blocks it reads in its first 30 s: it is reading those itself
/// right now, and fighting it for the disk head would slow its startup.
pub const BG_SKIP_BOOT_DS: u32 = 300;
/// After this grace period (the game's own boot burst), a low prefetch throughput over the
/// last `BG_WINDOW` means the game is streaming continuously (loading screen / gameplay): the
/// prefetch steps aside for good, because from then on every read we make delays the game's.
/// On an idle laptop HDD the prefetch streams 50-70 MB/s.
const BG_GRACE: std::time::Duration = std::time::Duration::from_secs(40);
const BG_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);
const BG_MIN_BYTES_PER_WINDOW: u64 = 200 << 20; // 20 MB/s

#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    pub file: PathBuf,
    pub offset: u64,
    pub len: u64,
}

#[derive(Debug, Clone, Default)]
pub struct PrefetchPlan {
    pub runs: Vec<Run>,
    pub total_bytes: u64,
    pub files: usize,
    /// Size of the whole learned profile (may exceed the budget).
    pub learned_bytes: u64,
}

#[derive(Debug, Clone, Default)]
pub struct PrefetchReport {
    pub bytes: u64,
    pub seconds: f64,
    pub mb_per_s: f64,
    pub cancelled: bool,
    /// Background mode stopped because the game kept the disk busy.
    pub stepped_aside: bool,
}

#[derive(Debug, Default)]
struct LearnedFile {
    rel: String,
    /// chunk -> first-touch deciseconds
    chunks: HashMap<u32, u32>,
}

fn parse_profile(text: &str) -> Vec<LearnedFile> {
    let mut files: Vec<LearnedFile> = Vec::new();
    for line in text.lines() {
        let mut parts = line.split('\t');
        match parts.next() {
            Some("F") => {
                if let Some(rel) = parts.next().filter(|r| !r.is_empty()) {
                    files.push(LearnedFile { rel: rel.to_string(), chunks: HashMap::new() });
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

/// RAM we can fill without pushing the game into the page file: what is available now
/// (free + standby, which includes what Game Boost just trimmed from background apps) minus
/// a reserve for the game itself, capped by the user's limit.
pub fn default_budget_bytes(user_cap_mb: u64) -> u64 {
    let mut st = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    let avail = if unsafe { GlobalMemoryStatusEx(&mut st) }.is_ok() { st.ullAvailPhys } else { 0 };
    let reserve: u64 = 5 << 30;
    avail.saturating_sub(reserve).min(user_cap_mb << 20)
}

/// Build the read plan for `game_dir` within `budget` bytes (profile read from `data_dir`).
/// `skip_before_ds`: ignore blocks first read before this time (deciseconds after start).
pub fn plan(game_dir: &Path, data_dir: &Path, budget: u64, skip_before_ds: u32) -> Option<PrefetchPlan> {
    let text = fs::read_to_string(data_dir.join(PROFILE_NAME)).ok()?;
    Some(plan_from_text(game_dir, &text, budget, skip_before_ds))
}

pub fn plan_from_text(game_dir: &Path, text: &str, budget: u64, skip_before_ds: u32) -> PrefetchPlan {
    let files = parse_profile(text);
    // (first_touch, file index, chunk)
    let mut all: Vec<(u32, usize, u32)> = Vec::new();
    for (fi, f) in files.iter().enumerate() {
        if !game_dir.join(&f.rel).is_file() {
            continue;
        }
        all.extend(f.chunks.iter().filter(|&(_, &t)| t >= skip_before_ds).map(|(&c, &t)| (t, fi, c)));
    }
    let learned_bytes = all.len() as u64 * CHUNK;
    all.sort_unstable();
    let take = ((budget / CHUNK) as usize).min(all.len());
    let mut chosen: Vec<(usize, u32)> = all[..take].iter().map(|&(_, f, c)| (f, c)).collect();
    // Disk order: by file, then offset.
    chosen.sort_unstable();

    let mut runs: Vec<Run> = Vec::new();
    let mut cur: Option<(usize, u32, u32)> = None; // (file, first chunk, last chunk)
    let flush = |cur: (usize, u32, u32), runs: &mut Vec<Run>| {
        let (f, a, b) = cur;
        runs.push(Run {
            file: game_dir.join(&files[f].rel),
            offset: a as u64 * CHUNK,
            len: (b - a + 1) as u64 * CHUNK,
        });
    };
    for (f, c) in chosen {
        cur = match cur {
            Some((cf, a, b)) if cf == f && c <= b + 1 + MAX_GAP_CHUNKS => Some((cf, a, c.max(b))),
            Some(prev) => {
                flush(prev, &mut runs);
                Some((f, c, c))
            }
            None => Some((f, c, c)),
        };
    }
    if let Some(prev) = cur {
        flush(prev, &mut runs);
    }
    let total_bytes = runs.iter().map(|r| r.len).sum();
    let mut distinct: Vec<&PathBuf> = runs.iter().map(|r| &r.file).collect();
    distinct.dedup();
    PrefetchPlan { files: distinct.len(), runs, total_bytes, learned_bytes }
}

/// Mark a handle's I/O as low priority: the disk serves the game's reads first and gives us
/// the idle time in between. (Memory priority of the cached pages stays normal.)
fn set_low_io_priority(f: &File) {
    let hint = FILE_IO_PRIORITY_HINT_INFO { PriorityHint: IoPriorityHintLow };
    let _ = unsafe {
        SetFileInformationByHandle(
            HANDLE(f.as_raw_handle()),
            FileIoPriorityHintInfo,
            &hint as *const _ as *const core::ffi::c_void,
            size_of::<FILE_IO_PRIORITY_HINT_INFO>() as u32,
        )
    };
}

/// Read the plan through the normal (cached) file path. Progress gets (done, total) bytes.
/// `background`: low I/O priority, for running alongside the game.
pub fn run(
    plan: &PrefetchPlan,
    cancel: &AtomicBool,
    background: bool,
    mut progress: impl FnMut(u64, u64),
) -> PrefetchReport {
    let start = Instant::now();
    let mut buf = vec![0u8; READ_BLOCK];
    let mut done = 0u64;
    let mut open: Option<(PathBuf, File)> = None;
    let mut cancelled = false;
    let mut stepped_aside = false;
    let mut window: std::collections::VecDeque<(Instant, u64)> = std::collections::VecDeque::new();
    'runs: for r in &plan.runs {
        if open.as_ref().map(|(p, _)| p) != Some(&r.file) {
            open = File::open(&r.file).ok().map(|f| {
                if background {
                    set_low_io_priority(&f);
                }
                (r.file.clone(), f)
            });
        }
        let Some((_, file)) = open.as_mut() else {
            continue;
        };
        if file.seek(SeekFrom::Start(r.offset)).is_err() {
            continue;
        }
        let mut left = r.len;
        while left > 0 {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break 'runs;
            }
            let block = if background { BG_READ_BLOCK } else { READ_BLOCK };
            let want = left.min(block as u64) as usize;
            let t = Instant::now();
            match file.read(&mut buf[..want]) {
                Ok(0) | Err(_) => break, // end of file (last chunk is partial)
                Ok(n) => {
                    left -= n as u64;
                    done += n as u64;
                }
            }
            let took = t.elapsed();
            if background {
                if took.as_millis() > BG_BUSY_MS {
                    std::thread::sleep((took * 3).min(std::time::Duration::from_millis(1500)));
                }
                let now = Instant::now();
                window.push_back((now, done));
                while window.front().is_some_and(|(t0, _)| now - *t0 > BG_WINDOW) {
                    window.pop_front();
                }
                let span = window.front().map(|(t0, d0)| (now - *t0, done - d0));
                if start.elapsed() > BG_GRACE + BG_WINDOW
                    && let Some((dt, bytes)) = span
                    && dt + std::time::Duration::from_secs(1) >= BG_WINDOW
                    && bytes < BG_MIN_BYTES_PER_WINDOW
                {
                    stepped_aside = true;
                    break 'runs;
                }
            }
            progress(done, plan.total_bytes);
        }
    }
    let seconds = start.elapsed().as_secs_f64();
    PrefetchReport {
        bytes: done,
        seconds,
        mb_per_s: if seconds > 0.0 { done as f64 / 1_048_576.0 / seconds } else { 0.0 },
        cancelled,
        stepped_aside,
    }
}

/// One-line description of what has been learned for a game folder.
pub fn profile_summary(data_dir: &Path) -> Option<String> {
    let text = fs::read_to_string(data_dir.join(PROFILE_NAME)).ok()?;
    let files = parse_profile(&text);
    let mib: usize = files.iter().map(|f| f.chunks.len()).sum();
    Some(format!("{} MB learned across {} files", mib, files.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_game(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lsf_hdd_test_{tag}_{}", std::process::id()));
        let _ = fs::create_dir_all(&d);
        fs::write(d.join("a.forge"), vec![7u8; 6 << 20]).unwrap();
        fs::write(d.join("b.forge"), vec![9u8; 2 << 20]).unwrap();
        d
    }

    const PROFILE: &str = "# v1\nF\ta.forge\t6291456\nR\t0\t1\t50\nR\t2\t1\t10\nR\t5\t1\t90\nF\tb.forge\t2097152\nR\t0\t2\t1\nF\tmissing.forge\t1\nR\t0\t9\t0\n";

    #[test]
    fn plan_merges_small_gaps_and_sorts_by_disk_order() {
        let d = temp_game("merge");
        let p = plan_from_text(&d, PROFILE, u64::MAX, 0);
        // a.forge chunks 0,2,5: 0..2 merge (gap 1), 5 is within gap 2 of 2 -> one run 0..=5
        assert_eq!(p.runs[0], Run { file: d.join("a.forge"), offset: 0, len: 6 << 20 });
        assert_eq!(p.runs[1], Run { file: d.join("b.forge"), offset: 0, len: 2 << 20 });
        assert_eq!(p.files, 2);
        assert_eq!(p.learned_bytes, 5 << 20, "missing files are ignored");
    }

    #[test]
    fn budget_keeps_earliest_touched_blocks() {
        let d = temp_game("budget");
        // 3 MiB budget: first-touch order is b0(1), b1(1), a2(10) -> a0(50), a5(90) dropped
        let p = plan_from_text(&d, PROFILE, 3 << 20, 0);
        assert_eq!(p.total_bytes, 3 << 20);
        assert!(p.runs.iter().any(|r| r.file.ends_with("a.forge") && r.offset == 2 << 20));
        let cancel = AtomicBool::new(false);
        let rep = run(&p, &cancel, true, |_, _| {});
        assert_eq!(rep.bytes, 3 << 20);
    }

    #[test]
    fn background_plan_skips_boot_blocks() {
        let d = temp_game("skip");
        // first-touch 1 and 10 (< 50) dropped: only a0 (50) and a5 (90) remain
        let p = plan_from_text(&d, PROFILE, u64::MAX, 50);
        assert_eq!(p.learned_bytes, 2 << 20);
        assert!(p.runs.iter().all(|r| r.file.ends_with("a.forge")));
    }
}
