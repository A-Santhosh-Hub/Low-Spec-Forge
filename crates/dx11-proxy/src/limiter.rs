//! Precise frame limiter.
//!
//! `std::thread::sleep` on Windows uses a high-resolution waitable timer, but it can still
//! oversleep by ~0.5-1 ms, so we sleep until 1.5 ms before the deadline and spin the rest.
//! The deadline advances by a fixed period (not "now + period"), which is what produces
//! evenly spaced frames instead of a jittery average.

use std::sync::Mutex;
use std::time::{Duration, Instant};

static NEXT_DEADLINE: Mutex<Option<Instant>> = Mutex::new(None);

pub fn wait(fps_cap: f32) {
    if fps_cap <= 0.0 {
        return;
    }
    let period = Duration::from_secs_f64(1.0 / fps_cap as f64);
    let Ok(mut next) = NEXT_DEADLINE.lock() else {
        return;
    };
    let now = Instant::now();
    let deadline = match *next {
        Some(d) => d,
        None => now,
    };
    if deadline > now {
        sleep_until(deadline);
    }
    let after = Instant::now();
    // If the game is slower than the cap we never accumulate "debt" (no burst of fast frames).
    let scheduled = deadline + period;
    *next = Some(if scheduled < after { after } else { scheduled });
}

fn sleep_until(deadline: Instant) {
    const SPIN: Duration = Duration::from_micros(1500);
    let now = Instant::now();
    if deadline > now + SPIN {
        std::thread::sleep(deadline - now - SPIN);
    }
    while Instant::now() < deadline {
        std::hint::spin_loop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_to_target_rate() {
        let start = Instant::now();
        for _ in 0..30 {
            wait(120.0);
        }
        let secs = start.elapsed().as_secs_f64();
        // 29 periods at 120 fps = 0.2417 s
        assert!(secs > 0.23 && secs < 0.30, "took {secs}");
    }
}
