use std::mem::{size_of, zeroed};
use std::os::windows::process::CommandExt;
use std::process::Command;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

use serde::Serialize;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1};
use windows::Win32::System::SystemInformation::{
    GetSystemInfo, GlobalMemoryStatusEx, MEMORYSTATUSEX, SYSTEM_INFO,
};

#[derive(Debug, Clone, Serialize)]
pub struct RamConsumer {
    pub name: String,
    pub mb: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct HardwareProfile {
    pub cpu_name: String,
    pub logical_cores: u32,
    pub total_ram_gb: f64,
    pub available_ram_gb: f64,
    pub gpu_name: String,
    pub vram_mb: u64,
    pub recommended_preset: String,
    pub recommended_scale: f32,
    pub recommended_mip_bias: f32,
    pub bottleneck_note: String,
    pub top_ram_processes: Vec<RamConsumer>,
    pub power_plan: String,
}

fn query_power_plan() -> String {
    Command::new("powercfg")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["/getactivescheme"])
        .output()
        .ok()
        .and_then(|o| {
            let t = String::from_utf8_lossy(&o.stdout).into_owned();
            let start = t.find('(')?;
            let end = t.rfind(')')?;
            (end > start).then(|| t[start + 1..end].to_string())
        })
        .unwrap_or_else(|| "Unknown".to_string())
}

fn query_cpu_name() -> String {
    let out = Command::new("powershell")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "-NoProfile",
            "-Command",
            "(Get-CimInstance Win32_Processor | Select-Object -First 1 -ExpandProperty Name)",
        ])
        .output();
    if let Ok(o) = out
        && o.status.success()
    {
        let name = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if !name.is_empty() {
            return name;
        }
    }
    std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_else(|_| "x86_64 Processor".to_string())
}

fn query_top_ram_processes() -> Vec<RamConsumer> {
    let out = Command::new("powershell")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "-NoProfile",
            "-Command",
            "Get-Process | Group-Object ProcessName | ForEach-Object { [PSCustomObject]@{ Name=$_.Name; MB=[math]::Round(($_.Group | Measure-Object WorkingSet64 -Sum).Sum / 1MB) } } | Sort-Object MB -Descending | Select-Object -First 5 | ForEach-Object { \"$($_.Name)|$($_.MB)\" }",
        ])
        .output();

    let Ok(o) = out else {
        return Vec::new();
    };
    if !o.status.success() {
        return Vec::new();
    }

    String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter_map(|line| {
            let (name, mb_str) = line.trim().split_once('|')?;
            let mb = mb_str.parse::<u64>().ok()?;
            Some(RamConsumer {
                name: name.to_string(),
                mb,
            })
        })
        .collect()
}

fn query_primary_gpu() -> (String, u64) {
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return ("Unknown DirectX GPU".to_string(), 0);
    };

    let mut best_name = String::from("Unknown DirectX GPU");
    let mut best_vram_mb: u64 = 0;

    let mut idx = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
        idx += 1;
        if let Ok(desc) = unsafe { adapter.GetDesc1() } {
            let is_software = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
            let vram_mb = (desc.DedicatedVideoMemory as u64) / (1024 * 1024);
            let end = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            let name = String::from_utf16_lossy(&desc.Description[..end]).trim().to_string();

            if !is_software && (vram_mb >= best_vram_mb || best_name == "Unknown DirectX GPU") {
                best_name = name;
                best_vram_mb = vram_mb;
            }
        }
    }

    (best_name, best_vram_mb)
}

pub fn probe_hardware() -> HardwareProfile {
    let mut sys_info = SYSTEM_INFO::default();
    unsafe { GetSystemInfo(&mut sys_info) };

    let mut mem = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..unsafe { zeroed() }
    };
    let (total_ram_gb, available_ram_gb) = if unsafe { GlobalMemoryStatusEx(&mut mem).is_ok() } {
        (
            mem.ullTotalPhys as f64 / (1024.0 * 1024.0 * 1024.0),
            mem.ullAvailPhys as f64 / (1024.0 * 1024.0 * 1024.0),
        )
    } else {
        (0.0, 0.0)
    };

    let cpu_name = query_cpu_name();
    let (gpu_name, vram_mb) = query_primary_gpu();
    let top_ram_processes = query_top_ram_processes();
    let power_plan = query_power_plan();

    let (recommended_preset, recommended_scale, recommended_mip_bias, bottleneck_note) =
        if vram_mb <= 2200 {
            (
                "Ultra Low (50% Scale + Mip Bias +2.5)".to_string(),
                0.50,
                2.5,
                "<=2 GB VRAM detected: aggressive resolution scaling and texture mip reduction recommended.".to_string(),
            )
        } else if vram_mb <= 4500 {
            (
                "Low-Spec 4GB Preset (60% Scale + HLSL CAS + Mip Bias +1.5)".to_string(),
                0.60,
                1.5,
                "4 GB VRAM class GPU (like GTX 1650): keep textures at the highest level that fits, cut shadows / AO / volumetrics first, cap FPS for even pacing.".to_string(),
            )
        } else {
            (
                "Balanced Performance (75% Scale + HLSL CAS)".to_string(),
                0.75,
                0.5,
                ">4 GB VRAM detected: moderate spatial upscaling and shadow optimization available.".to_string(),
            )
        };

    let bottleneck_note = if power_plan.to_ascii_lowercase().contains("saver") {
        format!("POWER SAVER PLAN ACTIVE: CPU/GPU are throttled - enable the power option before gaming. {bottleneck_note}")
    } else {
        bottleneck_note
    };

    HardwareProfile {
        power_plan,
        cpu_name,
        logical_cores: sys_info.dwNumberOfProcessors,
        total_ram_gb: (total_ram_gb * 10.0).round() / 10.0,
        available_ram_gb: (available_ram_gb * 10.0).round() / 10.0,
        gpu_name,
        vram_mb,
        recommended_preset,
        recommended_scale,
        recommended_mip_bias,
        bottleneck_note,
        top_ram_processes,
    }
}
