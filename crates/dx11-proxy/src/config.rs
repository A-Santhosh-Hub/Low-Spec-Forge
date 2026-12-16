//! `lowspec_proxy.ini` parsing.
//!
//! Every feature is opt-in. With no ini file the proxy is a pure pass-through that only
//! measures frame times, so "before" benchmarks are not polluted by any optimization.

use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct ProxyConfig {
    /// Master switch for the sampler / texture tweaks.
    pub enabled: bool,
    pub mip_lod_bias: f32,
    pub min_mip_lod: f32,
    pub max_anisotropy: u32,
    /// 0 = keep game filter, 1 = anisotropic -> trilinear/bilinear, 2 = point (ugly, max speed)
    pub fast_filter: u32,
    pub disable_msaa: bool,
    /// Force Present(SyncInterval = 0).
    pub unlock_vsync: bool,
    /// Frame limiter target (0 = off). A stable cap below the GPU's ceiling gives even frame
    /// pacing (no micro-stutter) and keeps a laptop GPU out of thermal throttling.
    pub fps_cap: f32,

    /// Render-scale upscaler: when the game's back buffer is smaller than its window, the proxy
    /// owns the real (window-sized) buffers and upscales with an HLSL bicubic + CAS pass
    /// instead of DXGI's blurry bilinear stretch. The game's own resolution setting decides
    /// the internal render size.
    pub upscale: bool,
    /// With the upscaler: stretch a borderless game window to cover its monitor and keep the
    /// game's back buffer at its original size. EXPERIMENTAL: only works for engines that size
    /// rendering from the swap-chain desc. AnvilNext (AC Rogue) sizes from the window and shows
    /// a cropped image, so this stays off by default.
    pub fit_window: bool,
    /// 0.0 .. 1.0 sharpening strength for the upscaler.
    pub sharpness: f32,

    /// Automatic benchmark: wait `bench_delay` seconds after the first frame, then record
    /// `bench_duration` seconds. 0 = only manual (F10 key or `lowspec_bench.start` file).
    pub bench_delay: f32,
    pub bench_duration: f32,
    pub bench_label: String,

    /// DirectStorage games (DX12): ask the runtime for buffered I/O
    /// (`DSTORAGE_CONFIGURATION1::ForceFileBuffering`). DirectStorage reads unbuffered by
    /// default, bypassing the Windows RAM file cache; on a mechanical HDD every re-read then
    /// costs a seek. Microsoft documents this switch as the HDD option. Applied once at startup.
    pub dstorage_buffered: bool,
    /// Record which 1 MiB blocks of which game files are read (`lowspec_io_profile.txt`).
    /// The launcher's HDD booster pre-reads exactly those blocks, in disk order, before launch.
    /// Applied once at startup.
    pub io_learn: bool,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mip_lod_bias: 0.0,
            min_mip_lod: 0.0,
            max_anisotropy: 16,
            fast_filter: 0,
            disable_msaa: false,
            unlock_vsync: false,
            fps_cap: 0.0,
            upscale: false,
            fit_window: false,
            sharpness: 0.5,
            bench_delay: 0.0,
            bench_duration: 30.0,
            bench_label: "run".to_string(),
            dstorage_buffered: false,
            io_learn: false,
        }
    }
}

fn parse_bool(v: &str) -> bool {
    v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on")
}

pub fn parse(contents: &str) -> ProxyConfig {
    let mut cfg = ProxyConfig::default();
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let val = v.trim();
        let f = || val.parse::<f32>().ok();
        match k.trim() {
            "enabled" => cfg.enabled = parse_bool(val),
            "mip_lod_bias" => cfg.mip_lod_bias = f().map_or(cfg.mip_lod_bias, |x| x.clamp(-4.0, 8.0)),
            "min_mip_lod" => cfg.min_mip_lod = f().map_or(cfg.min_mip_lod, |x| x.clamp(0.0, 6.0)),
            "max_anisotropy" => {
                if let Ok(x) = val.parse::<u32>() {
                    cfg.max_anisotropy = x.clamp(1, 16);
                }
            }
            "fast_filter" => {
                if let Ok(x) = val.parse::<u32>() {
                    cfg.fast_filter = x.min(2);
                }
            }
            "disable_msaa" => cfg.disable_msaa = parse_bool(val),
            "unlock_vsync" => cfg.unlock_vsync = parse_bool(val),
            "fps_cap" => cfg.fps_cap = f().map_or(0.0, |x| if x < 20.0 { 0.0 } else { x.min(500.0) }),
            "upscale" => cfg.upscale = parse_bool(val),
            "fit_window" => cfg.fit_window = parse_bool(val),
            "sharpness" => cfg.sharpness = f().map_or(cfg.sharpness, |x| x.clamp(0.0, 1.0)),
            "bench_delay" => cfg.bench_delay = f().map_or(0.0, |x| x.clamp(0.0, 3600.0)),
            "bench_duration" => cfg.bench_duration = f().map_or(30.0, |x| x.clamp(3.0, 600.0)),
            "bench_label" => cfg.bench_label = val.chars().filter(|c| c.is_ascii_graphic()).take(40).collect(),
            "dstorage_buffered" => cfg.dstorage_buffered = parse_bool(val),
            "io_learn" => cfg.io_learn = parse_bool(val),
            _ => {}
        }
    }
    cfg
}

pub fn load(dir: Option<&Path>) -> ProxyConfig {
    dir.map(|d| d.join("lowspec_proxy.ini"))
        .and_then(|p: PathBuf| fs::read_to_string(p).ok())
        .map(|s| parse(&s))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_ini_is_pure_passthrough() {
        let c = parse("");
        assert!(!c.enabled && !c.unlock_vsync && !c.upscale);
        assert!(!c.dstorage_buffered && !c.io_learn);
        assert_eq!(c.fps_cap, 0.0);
    }

    #[test]
    fn parses_and_clamps() {
        let c = parse("enabled=1\nfps_cap=10\nsharpness=3\nupscale=true\nmax_anisotropy=99\nbench_label=after opt");
        assert!(c.enabled && c.upscale);
        assert_eq!(c.fps_cap, 0.0, "caps below 20 fps are rejected");
        assert_eq!(c.sharpness, 1.0);
        assert_eq!(c.max_anisotropy, 16);
        assert_eq!(c.bench_label, "afteropt");
    }
}
