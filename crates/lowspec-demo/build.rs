use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn find_fxc() -> PathBuf {
    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(entries) = fs::read_dir(kits_bin) {
        let mut versions: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.path().join("x64").join("fxc.exe"))
            .filter(|p| p.is_file())
            .collect();
        versions.sort();
        if let Some(latest) = versions.pop() {
            return latest;
        }
    }
    PathBuf::from("fxc.exe")
}

fn compile_fxc(fxc: &Path, src: &Path, entry: &str, profile: &str, out: &Path) {
    let status = Command::new(fxc)
        .arg("/T")
        .arg(profile)
        .arg("/E")
        .arg(entry)
        .arg("/O3")
        .arg("/Fo")
        .arg(out)
        .arg(src)
        .status()
        .unwrap_or_else(|e| panic!("Failed to launch {}: {e}", fxc.display()));

    if !status.success() {
        panic!(
            "fxc failed compiling {} ({}:{})",
            src.display(),
            entry,
            profile
        );
    }
}

fn validate_dxc(src: &Path, entry: &str, profile: &str, out_dir: &Path) {
    let probe = Command::new("dxc").arg("--version").output();
    if probe.is_err() {
        return;
    }
    let dummy_out = out_dir.join(format!("{entry}_{profile}.dxil"));
    let output = Command::new("dxc")
        .arg("-T")
        .arg(profile)
        .arg("-E")
        .arg(entry)
        .arg("-Fo")
        .arg(&dummy_out)
        .arg(src)
        .output();
    if let Ok(out) = output
        && !out.status.success()
    {
        panic!(
            "dxc validation failed for {} ({}): {}",
            src.display(),
            entry,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let shader_dir = manifest_dir.join("..").join("..").join("shaders");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    println!("cargo:rustc-link-arg-bins=/EXPORT:NvOptimusEnablement,DATA");
    println!("cargo:rustc-link-arg-bins=/EXPORT:AmdPowerXpressRequestHighPerformance,DATA");

    let scene_hlsl = shader_dir.join("scene.hlsl");
    let upscale_hlsl = shader_dir.join("upscale_cas.hlsl");

    println!("cargo:rerun-if-changed={}", scene_hlsl.display());
    println!("cargo:rerun-if-changed={}", upscale_hlsl.display());

    let fxc = find_fxc();

    compile_fxc(&fxc, &scene_hlsl, "vs_main", "vs_5_0", &out_dir.join("scene_vs.cso"));
    compile_fxc(&fxc, &scene_hlsl, "ps_main", "ps_5_0", &out_dir.join("scene_ps.cso"));
    compile_fxc(&fxc, &upscale_hlsl, "vs_main", "vs_5_0", &out_dir.join("upscale_vs.cso"));
    compile_fxc(&fxc, &upscale_hlsl, "ps_main", "ps_5_0", &out_dir.join("upscale_ps.cso"));

    // Also validate HLSL with modern Shader Model 6.0 via dxc
    validate_dxc(&scene_hlsl, "vs_main", "vs_6_0", &out_dir);
    validate_dxc(&scene_hlsl, "ps_main", "ps_6_0", &out_dir);
    validate_dxc(&upscale_hlsl, "vs_main", "vs_6_0", &out_dir);
    validate_dxc(&upscale_hlsl, "ps_main", "ps_6_0", &out_dir);
}
