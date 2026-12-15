# LowSpecForge

Play high-graphics offline PC games smoothly on low- and mid-spec hardware.

**LowSpecForge** is a lightweight Windows game optimizer, launcher, and DirectX 11 + HLSL compression toolkit written in **Rust** and **HLSL**. Select any offline game `.exe`, apply reversible low-spec optimizations (render-scale reduction, texture mipmap compression, MSAA removal, and heavy shadow/fog stripping), and launch with one click.

---

## Features
- **Play High-End Games on Low-Spec GPUs:** Reduces GPU pixel shading load and VRAM pressure so demanding offline story-mode titles run smoothly.
- **Automatic Hardware & `.exe` Analysis:**
  - Probes your CPU, RAM, GPU, and dedicated VRAM via Windows DXGI.
  - Parses Windows PE32/PE64 headers to detect architecture (`x64`/`x86`), graphics APIs (`DirectX 11`, `DirectX 12`, `DXGI`, `Vulkan`, `OpenGL`), game engines (Unreal Engine 4/5, Unity, Rockstar RAGE, DirectX 11), and anti-cheat presence.
- **3-Layer Optimization Engine:**
  1. **Reversible Config Optimizer:** Backs up original configs to `.lowspec_backup/` before patching Unreal Engine (`Engine.ini`, `Scalability.ini`, `GameUserSettings.ini`), Rockstar RAGE (`system.xml`), or Unity launch flags (`-force-d3d11`, low-res width/height). Includes 1-click **Restore Original**.
  2. **Rust DirectX 11 Proxy (`d3d11.dll`):** Forwards DX11 calls to `System32\d3d11.dll`, shifts `MipLODBias` and caps `MaxAnisotropy` in `CreateSamplerState`, disables expensive MSAA in `CreateRasterizerState`, and tracks texture VRAM allocations live.
  3. **HLSL Spatial Upscaler (`upscale_cas.hlsl`) & Live 3D Benchmark:** Built-in DX11 + HLSL 3D benchmark (`lowspec-demo.exe`) comparing **High-Spec Native** vs. **Low-Spec Compressed + Contrast-Adaptive Sharpening (CAS)** in real time.
- **Single-File Portable `.exe`:** No installer or zip extraction required to run—just double-click `LowSpecForge.exe`.

---

## Executable (`LowSpecForge-v1.0.0.exe`) Details

| Property | Value |
| :--- | :--- |
| **File** | `LowSpecForge-v1.0.0.exe` |
| **Size** | ~1.42 MB (standalone) |
| **Platform** | Windows 10 / 11 (x64) |
| **Built With** | Rust (MSVC) + HLSL (`fxc` / `dxc`) + Windows DX11 / DXGI |
| **Bundled Runtime** | Embedded `d3d11.dll` proxy (~194 KB) & `lowspec-demo.exe` 3D benchmark (~270 KB), auto-extracted to `%LOCALAPPDATA%\LowSpecForge\runtime\` |
| **Saved Library Path** | `%LOCALAPPDATA%\LowSpecForge\lowspec_library.json` |
| **Per-Game Backups** | `<game_folder>\.lowspec_backup\` (100% reversible) |

---

## Quick Start (End Users)
1. Download **`LowSpecForge-v1.0.0.exe`** from the **Releases** page.
2. Double-click the `.exe` to open the **LowSpecForge** control panel.
3. Click **Browse .exe...** to select any offline story-mode game `.exe` (or test immediately with **Run Live GPU Benchmark** / **Open Live 3D Window**).
4. Pick a preset (**Ultra Low 50%**, **GTX 1650 4GB 60%**, or **Sharp Story 75%**), click **Apply Low-Spec Compression**, and click **Launch Game Compressed**.
5. Click **Restore Original** anytime to revert all game files back to default.

---

## Build from Source
### Prerequisites
- Rust (`rustc` + `cargo`, MSVC toolchain)
- Visual Studio C++ Build Tools + Windows 10/11 SDK (`fxc.exe`)
- *(Optional)* DirectX Shader Compiler (`dxc.exe`) for SM 6.0 validation

### Build Standalone `.exe`
```powershell
.\build-exe.ps1
```
This runs workspace tests (`cargo test --workspace`), builds `dx11-proxy` (`d3d11.dll`) and `lowspec-demo` (`lowspec-demo.exe`) in release mode, and packages the single standalone executable into `dist\LowSpecForge.exe`.

---

## Safety Notice
LowSpecForge is intended **strictly for offline, single-player games**. Do not deploy DLL proxies into online multiplayer games with anti-cheat systems; LowSpecForge automatically checks for common anti-cheat files and disables proxy installation when detected.




# Working 
combined project.


