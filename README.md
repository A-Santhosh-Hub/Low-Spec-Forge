# LowSpecForge

Play heavy offline PC games more smoothly on low-spec Windows laptops and PCs — including games installed on a slow mechanical hard disk.

LowSpecForge is a Windows desktop optimizer and launcher written in **Rust** and **HLSL**. Pick a game's `.exe`, and it:

- lowers the game's graphics settings for you (reversible, with a backup);
- loads a DirectX 11 / DXGI proxy that measures frame times and fixes frame pacing;
- makes HDD-installed games load and stream with fewer freezes;
- frees CPU, disk and RAM from background apps while you play.

> Status: student project, work in progress. See **[Project status](#project-status)** for what works and what doesn't yet.

---

## Quick start

Requirements: Windows 10 or 11 (64-bit) and an internet connection for the first build.

1. Download the ZIP (or `git clone` the repository) and extract it.
2. Double-click **`setup.bat`**. It will:
   - read [`requirements.txt`](requirements.txt) and install anything missing with `winget`: the Rust toolchain and the Visual Studio 2022 C++ Build Tools with the Windows SDK (needed for `fxc.exe`, the HLSL compiler);
   - build everything; Cargo downloads the Rust libraries pinned in `Cargo.lock` automatically;
   - start `dist\LowSpecForge.exe`.
3. Next time, double-click **`run.bat`**.

The first build takes a few minutes. If the Build Tools were just installed, Windows may need a restart before running `setup.bat` again.

Options: `setup.ps1 -NoRun` (build only), `setup.ps1 -SkipTests` (skip unit tests).

### Using it
1. **Browse .exe...** and pick an offline, single-player game.
2. Pick a preset (**Max FPS**, **GTX 1650 Balanced** or **Quality**), adjust the sliders and checkboxes if you like, and click **Apply Compression**.
3. Click **Launch Compressed**.
   - Game on an HDD: keep **HDD Booster**, **Game Boost** and **Windows tweaks** ticked. The first session teaches the booster which parts of the game files are read; later launches preload them.
   - From a shortcut: `LowSpecForge.exe --launch "D:\Games\Game\game.exe"`.
4. **Restore Original** puts every changed file and setting back.

---

## Project status

### Completed
| Area | What it does |
| :--- | :--- |
| Game analysis | Reads the PE header (x86/x64, DX11/DX12/Vulkan/OpenGL imports), detects the engine (Unreal, Unity, RAGE, AnvilNext), anti-cheat files, HDD vs SSD, and the game's settings files (also in OneDrive-redirected Documents) |
| Settings optimizer (reversible) | Unreal Engine (`Engine.ini`, `Scalability.ini`, `GameUserSettings.ini`), RDR2 `system.xml`, AC Rogue `AssassinRogue.ini`, Unity launch flags. Originals are backed up to `.lowspec_backup/` |
| DX11 proxy (`d3d11.dll`) | Forwards to the system DLL; sampler LOD bias / anisotropy caps, MSAA removal, texture VRAM estimate, HLSL upscaler (Catmull-Rom + CAS), precise frame limiter, hot-reloaded `lowspec_proxy.ini` |
| DX12 proxy (`dxgi.dll`) | All 20 dxgi exports forwarded, `Present`/`Present1` hooks: frame-time stats, limiter, F10 benchmark |
| Injection launch | When the game folder is read-only, the proxy is injected into the suspended game process instead of copied (no game file modified, no admin rights) |
| Benchmark & telemetry | F10 in-game capture: avg FPS, 1% / 0.1% lows, p99, worst frame, stutters; history CSV; FPS timeline; time to first frame |
| HDD mode | DirectStorage switched to buffered (RAM-cached) reads on HDDs; block-level read learning; low-priority preload in disk order with back-off |
| Game Boost | Background apps get lower CPU / I-O / memory priority and their RAM trimmed while the game runs; restored on exit or after a crash |
| Windows tweaks | Game DVR background recording off, Game Mode on (old values restored) |
| Launcher extras | dGPU preference for Optimus laptops, High Performance power plan (OEM GUIDs found by name), safe display-mode fallback |
| Demo | `lowspec-demo.exe`: a DX11 + HLSL scene to compare native vs. low-res + CAS rendering |
| Tests | Unit tests for config parsing, ini patchers, profile merging, prefetch planning, DLL forwarding and injection |

### In progress
- **AC Black Flag Resynced settings patcher** (`patch_ac_black_flag_resynced_ini`). It switches to a custom lowest profile with **ray-traced GI off**, which the in-game Ultra Low preset keeps on (about 450 MB of VRAM). The game accepts the change; the FPS gain has **not been measured yet**.
- **Frame generation preset.** AMD FSR Frame Generation works on a GTX 1650 in this game (`frame_generation_type=2`, `frame_generation_interpolation_count=1`). It is not yet part of the preset.

### Not done yet
- Automatic tuning loop (benchmark → change one setting → keep what helps).
- A generic settings lowerer for engines without a dedicated patcher.
- Proxy upscaler and sampler tweaks for DX12 games (DX11 only today).
- Vulkan / OpenGL games (detected, not optimized).
- Signed release builds and an installer.

---

## Measured results

Test machine: i5-10300H, GTX 1650 4 GB laptop, 16 GB RAM, games on a 5400 rpm HDD.

**Assassin's Creed Rogue (DX11).** The engine is capped at 60 FPS.

| Setup | Avg FPS | 1% low | GPU load |
| :--- | ---: | ---: | ---: |
| Original, 1280x720 window | 59.3 | 28.3 | ~38% |
| Original, 1920x1080 | 60.1 | 45.3 | ~55% |
| LowSpecForge preset, 1920x1080, 60 FPS cap | 59.9 | 45.8 | ~37% |

Same FPS at full 1080p with about 30% less GPU load. The camera paths differed between the 1080p runs, so treat the GPU numbers as indicative.

**AC Black Flag Resynced (DX12 + DirectStorage)**, on the HDD, launched with injection.

The table below comes from 60-second gameplay runs on the same save.

| Setup | Load save | Avg FPS | 1% low | Worst frame | HDD read |
| :--- | ---: | ---: | ---: | ---: | ---: |
| Original | 114-121 s | 24.7-25.6 | 1.8-2.6 | 2075-2356 ms | 3.8-4.0 GB |
| DirectStorage buffered only | 104 s | 26.4 | 6.1 | 505 ms | 2.6 GB |
| Full HDD mode (best run) | 98 s | 28.0 | 6.7 | 227 ms | 3.0 GB |

- The multi-second freezes are gone, and loading is 15-30% faster.
- Average FPS barely moves. The game's built-in benchmark explains why (Ultra Low, 1600x900):
  - the CPU takes 39 ms per frame and the GPU 33 ms, so the CPU is the main limit;
  - VRAM is over budget (3514 MB used against a 3344 MB budget);
  - dynamic resolution with a 30 FPS target spends any freed GPU time on sharpness, not on frames.
- That is why ray-traced GI off (less VRAM) and frame generation (more displayed FPS when the CPU is the limit) are the next steps.
- Results vary run to run, so ranges are shown.

---

## Repository layout

```
crates/
  dx11-proxy/        Proxy DLL (d3d11.dll / dxgi.dll / injected): hooks, stats, limiter,
                     upscaler, DirectStorage + I/O learning (iohook.rs)
  lowspec-launcher/  Desktop app (egui): scanner, optimizer, HDD booster, game boost,
                     injection, GUI
  lowspec-demo/      DX11 + HLSL demo scene / pipeline benchmark
shaders/             HLSL: proxy upscaler, CAS upscaler, demo scene
build-exe.ps1        Tests + release build + packaging into dist\
setup.bat/.ps1       Installs requirements.txt prerequisites, builds, runs
run.bat              Starts the built app (builds it first if needed)
requirements.txt     System prerequisites (winget package IDs)
```

### Manual build
```powershell
.\build-exe.ps1
```
This runs the tests (`cargo test --workspace`), builds the proxy DLL and the demo in release mode, and builds the launcher with the `bundle` feature. That embeds the proxy and demo, so `dist\LowSpecForge.exe` is a single file. At runtime they are extracted to `%LOCALAPPDATA%\LowSpecForge\runtime\`.

### Where LowSpecForge writes
| What | Where |
| :--- | :--- |
| Settings backups | `<game folder>\.lowspec_backup\`, or the data folder below |
| Per-game data (proxy ini, stats, I/O profile) | The game folder, or `%LOCALAPPDATA%\LowSpecForge\gamedata\<game>-<hash>\` if it is read-only |
| Game library | `%LOCALAPPDATA%\LowSpecForge\lowspec_library.json` |
| Session log | `%LOCALAPPDATA%\LowSpecForge\session.log` |

---

## Safety notice
LowSpecForge is meant **only for offline, single-player games**. Do not load DLL proxies into online games with anti-cheat. LowSpecForge refuses to install the proxy when it finds common anti-cheat files (Easy Anti-Cheat, BattlEye, Vanguard, Ricochet, FairFight).

Game Boost changes the priority of your own background apps while a game runs, and restores them afterwards. Windows tweaks and settings changes are undone by **Restore Original**.
