$ErrorActionPreference = "Stop"

$env:PATH = [Environment]::GetEnvironmentVariable("Path", "Machine") + ";" + [Environment]::GetEnvironmentVariable("Path", "User")
Set-Location $PSScriptRoot

Stop-Process -Name "LowSpecForge", "lowspec-launcher", "lowspec-demo" -Force -ErrorAction SilentlyContinue

Write-Host "[1/4] Running workspace unit tests..."
cargo test --workspace
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "[2/4] Building DX11 Proxy (d3d11.dll) and HLSL 3D Demo (lowspec-demo.exe)..."
cargo build -p dx11-proxy -p lowspec-demo --release
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "[3/4] Building standalone bundled LowSpecForge.exe..."
cargo build -p lowspec-launcher --release --features bundle
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "[4/4] Packaging dist\LowSpecForge.exe & dist\LowSpecForge-v1.0.0.exe..."
$distDir = Join-Path $PSScriptRoot "dist"
New-Item -ItemType Directory -Force -Path $distDir | Out-Null
$outExe = Join-Path $distDir "LowSpecForge.exe"
$verExe = Join-Path $distDir "LowSpecForge-v1.0.0.exe"
Copy-Item (Join-Path $PSScriptRoot "target\release\lowspec-launcher.exe") $outExe -Force
Copy-Item $outExe $verExe -Force

$item = Get-Item $verExe
Write-Host "Done: $($item.FullName) ($([math]::Round($item.Length / 1MB, 2)) MB)"
