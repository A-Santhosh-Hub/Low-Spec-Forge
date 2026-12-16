//! Frame-time capture.
//!
//! The render thread only pushes one `f32` per frame into a short-held mutex; every
//! file write and every sort happens on the background writer thread. The old proxy wrote
//! a JSON file *inside* `Present` and inside every `CreateSamplerState`, which is a
//! guaranteed hitch on an HDD install.

use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Summary {
    pub frames: usize,
    pub seconds: f64,
    pub avg_fps: f64,
    pub avg_ms: f64,
    /// Average FPS of the slowest 1% / 0.1% frames: what you *feel* as stutter.
    pub low1_fps: f64,
    pub low01_fps: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    /// Frames that took more than 2x the median (and at least +8 ms): visible hitches.
    pub stutters: usize,
}

pub fn summarize(frame_ms: &[f32]) -> Option<Summary> {
    let n = frame_ms.len();
    if n < 2 {
        return None;
    }
    let total_ms: f64 = frame_ms.iter().map(|&x| x as f64).sum();
    if total_ms <= 0.0 {
        return None;
    }
    let mut sorted: Vec<f32> = frame_ms.to_vec();
    sorted.sort_unstable_by(|a, b| b.total_cmp(a)); // slowest first

    let worst_avg = |frac: f64| -> f64 {
        let k = ((n as f64 * frac).ceil() as usize).clamp(1, n);
        sorted[..k].iter().map(|&x| x as f64).sum::<f64>() / k as f64
    };
    let median = sorted[n / 2] as f64;
    let threshold = (median * 2.0).max(median + 8.0);
    let avg_ms = total_ms / n as f64;

    Some(Summary {
        frames: n,
        seconds: total_ms / 1000.0,
        avg_fps: 1000.0 / avg_ms,
        avg_ms,
        low1_fps: 1000.0 / worst_avg(0.01),
        low01_fps: 1000.0 / worst_avg(0.001),
        p99_ms: sorted[((n as f64) * 0.01) as usize] as f64,
        max_ms: sorted[0] as f64,
        stutters: frame_ms.iter().filter(|&&x| x as f64 > threshold).count(),
    })
}

struct FrameState {
    last: Option<Instant>,
    first: Option<Instant>,
    window: Vec<f32>,
    bench: Vec<f32>,
    bench_until: Option<Instant>,
    bench_done: bool,
    total_frames: u64,
    /// Session-wide: frames slower than 100 ms (streaming / loading hitches) and their total
    /// time. On an HDD install these are the number that the HDD booster should shrink.
    hitches: u64,
    hitch_ms: f64,
    worst_ms: f32,
}

static STATE: Mutex<FrameState> = Mutex::new(FrameState {
    last: None,
    first: None,
    window: Vec::new(),
    bench: Vec::new(),
    bench_until: None,
    bench_done: false,
    total_frames: 0,
    hitches: 0,
    hitch_ms: 0.0,
    worst_ms: 0.0,
});

const WINDOW_CAP: usize = 32_768;
const BENCH_CAP: usize = 600 * 1000;

/// Called from the game's render thread once per Present.
#[inline]
pub fn on_present() {
    let now = Instant::now();
    let Ok(mut s) = STATE.lock() else {
        return;
    };
    s.total_frames += 1;
    if s.first.is_none() {
        s.first = Some(now);
    }
    if let Some(prev) = s.last {
        let dt = (now - prev).as_secs_f32() * 1000.0;
        if dt > 100.0 {
            s.hitches += 1;
            s.hitch_ms += dt as f64;
        }
        if dt > s.worst_ms {
            s.worst_ms = dt;
        }
        if s.window.len() < WINDOW_CAP {
            s.window.push(dt);
        }
        if let Some(until) = s.bench_until {
            if now <= until {
                if s.bench.len() < BENCH_CAP {
                    s.bench.push(dt);
                }
            } else {
                s.bench_until = None;
                s.bench_done = true;
            }
        }
    }
    s.last = Some(now);
}

pub fn take_window() -> Vec<f32> {
    STATE
        .lock()
        .map(|mut s| std::mem::take(&mut s.window))
        .unwrap_or_default()
}

pub fn seconds_since_first_frame() -> Option<f32> {
    STATE
        .lock()
        .ok()
        .and_then(|s| s.first.map(|f| f.elapsed().as_secs_f32()))
}

/// (frames > 100 ms, seconds spent in them, worst frame ms) over the whole session.
pub fn session_hitches() -> (u64, f64, f32) {
    STATE
        .lock()
        .map(|s| (s.hitches, s.hitch_ms / 1000.0, s.worst_ms))
        .unwrap_or((0, 0.0, 0.0))
}

pub fn total_frames() -> u64 {
    STATE.lock().map(|s| s.total_frames).unwrap_or(0)
}

/// Returns false if a benchmark is already running.
pub fn start_bench(duration: Duration) -> bool {
    let Ok(mut s) = STATE.lock() else {
        return false;
    };
    if s.bench_until.is_some() {
        return false;
    }
    s.bench.clear();
    s.bench_done = false;
    s.bench_until = Some(Instant::now() + duration);
    true
}

pub fn bench_running() -> bool {
    STATE.lock().map(|s| s.bench_until.is_some()).unwrap_or(false)
}

pub fn take_finished_bench() -> Option<Vec<f32>> {
    let mut s = STATE.lock().ok()?;
    if !s.bench_done {
        return None;
    }
    s.bench_done = false;
    Some(std::mem::take(&mut s.bench))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_60fps() {
        let ft = vec![16.666_f32; 600];
        let s = summarize(&ft).unwrap();
        assert!((s.avg_fps - 60.0).abs() < 0.1);
        assert!((s.low1_fps - 60.0).abs() < 0.1);
        assert_eq!(s.stutters, 0);
    }

    #[test]
    fn detects_stutter_and_low_1pct() {
        let mut ft = vec![10.0_f32; 990];
        ft.extend(std::iter::repeat_n(50.0_f32, 10));
        let s = summarize(&ft).unwrap();
        assert_eq!(s.stutters, 10);
        assert!((s.low1_fps - 20.0).abs() < 0.01, "worst 1% = 50ms frames = 20 fps");
        assert!(s.avg_fps > 90.0 && s.avg_fps < 100.0);
        assert_eq!(s.max_ms, 50.0);
    }
}
