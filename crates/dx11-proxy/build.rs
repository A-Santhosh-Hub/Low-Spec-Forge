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

fn compile(fxc: &Path, src: &Path, entry: &str, profile: &str, out: &Path) {
    let output = Command::new(fxc)
        .args(["/nologo", "/T", profile, "/E", entry, "/O3", "/WX", "/Fo"])
        .arg(out)
        .arg(src)
        .output()
        .unwrap_or_else(|e| panic!("Failed to launch {}: {e}", fxc.display()));
    if !output.status.success() {
        panic!(
            "fxc failed compiling {} ({entry}:{profile}):\n{}{}",
            src.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let shader = manifest_dir.join("..").join("..").join("shaders").join("proxy_upscale.hlsl");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    println!("cargo:rerun-if-changed={}", shader.display());

    let fxc = find_fxc();
    compile(&fxc, &shader, "vs_main", "vs_5_0", &out_dir.join("proxy_upscale_vs.cso"));
    compile(&fxc, &shader, "ps_main", "ps_5_0", &out_dir.join("proxy_upscale_ps.cso"));
}
