# LowSpecForge one-step setup: install missing requirements, build, run.
#   setup.bat            (double-click)  -> install + build + start LowSpecForge
#   setup.ps1 -NoRun     build only
#   setup.ps1 -SkipTests build without running the unit tests
param(
    [switch]$NoRun,
    [switch]$SkipTests
)
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

function Update-SessionPath {
    $env:PATH = [Environment]::GetEnvironmentVariable("Path", "Machine") + ";" +
                [Environment]::GetEnvironmentVariable("Path", "User") + ";" +
                (Join-Path $env:USERPROFILE ".cargo\bin")
}

function Test-Rust {
    Update-SessionPath
    return [bool](Get-Command cargo -ErrorAction SilentlyContinue)
}

function Test-MsvcAndSdk {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
    $hasMsvc = $false
    if (Test-Path $vswhere) {
        $path = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
        $hasMsvc = [bool]$path
    }
    $fxc = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\fxc.exe" -ErrorAction SilentlyContinue
    return ($hasMsvc -and [bool]$fxc)
}

function Install-Requirement([string]$line) {
    if (-not (Get-Command winget -ErrorAction SilentlyContinue)) {
        throw "winget is not available. Install 'App Installer' from the Microsoft Store, or install the packages in requirements.txt by hand."
    }
    $spec = $line.Substring($line.IndexOf(":") + 1).Trim()
    $id = ($spec -split "\s+", 2)[0]
    $extra = if ($spec.Contains(" ")) { ($spec -split "\s+", 2)[1] } else { "" }
    Write-Host "    winget install $id" -ForegroundColor Cyan
    $cmd = "winget install --id $id -e --accept-package-agreements --accept-source-agreements $extra"
    cmd /c $cmd
    if ($LASTEXITCODE -ne 0 -and $LASTEXITCODE -ne -1978335189) {  # -1978335189 = already installed
        throw "winget failed installing $id (exit $LASTEXITCODE)"
    }
}

Write-Host "== LowSpecForge setup ==" -ForegroundColor Green
$reqs = Get-Content (Join-Path $PSScriptRoot "requirements.txt") | Where-Object { $_ -match "^\s*winget:" }

Write-Host "[1/3] Checking requirements (requirements.txt)..."
if (Test-Rust) {
    Write-Host "    Rust: $(rustc --version)"
} else {
    Write-Host "    Rust not found - installing"
    Install-Requirement ($reqs | Where-Object { $_ -match "Rustup" })
    Update-SessionPath
    cmd /c "rustup default stable-x86_64-pc-windows-msvc 2>&1"
    if (-not (Test-Rust)) { throw "Rust installed but cargo is not on PATH yet: open a new terminal and run setup.bat again." }
}

if (Test-MsvcAndSdk) {
    Write-Host "    MSVC build tools + Windows SDK (fxc.exe): found"
} else {
    Write-Host "    MSVC build tools / Windows SDK not found - installing (large download, several minutes)"
    Install-Requirement ($reqs | Where-Object { $_ -match "BuildTools" })
    if (-not (Test-MsvcAndSdk)) { throw "Build tools installed but not detected yet: restart Windows and run setup.bat again." }
}

Write-Host "[2/3] Building (Cargo downloads the Rust libraries from Cargo.lock on the first run)..."
if ($SkipTests) {
    cargo build -p dx11-proxy -p lowspec-demo --release
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    cargo build -p lowspec-launcher --release --features bundle
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    New-Item -ItemType Directory -Force -Path (Join-Path $PSScriptRoot "dist") | Out-Null
    Copy-Item (Join-Path $PSScriptRoot "target\release\lowspec-launcher.exe") (Join-Path $PSScriptRoot "dist\LowSpecForge.exe") -Force
} else {
    & (Join-Path $PSScriptRoot "build-exe.ps1")
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

$exe = Join-Path $PSScriptRoot "dist\LowSpecForge.exe"
Write-Host "[3/3] Built $exe" -ForegroundColor Green
if (-not $NoRun) {
    Start-Process $exe
}
