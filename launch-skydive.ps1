# Open Skydive — One-Click Windows Launcher
# Starts Qwen4-35B-A3B (Basalt) if not already serving on :8080, ensures
# release binaries exist, and opens the Open Skydive Control Center & Floating Pill.

param(
    [switch]$Autostart,
    [int]$Port = 9445
)

$ErrorActionPreference = 'Stop'
$RepoRoot = 'D:\cua-agent-kit\realtime-cua'
$TargetDir = 'D:\cargo-target-realtime-cua'
$RtdExe = Join-Path $TargetDir 'release\rtd.exe'
$HudExe = Join-Path $TargetDir 'release\rt-hud.exe'

# 1. Start local Qwen4-35B-A3B Basalt if :8080 is offline and launcher script exists
$llmUp = $false
try {
    $null = Invoke-RestMethod -Uri 'http://127.0.0.1:8080/v1/models' -TimeoutSec 1
    $llmUp = $true
} catch {}

if (-not $llmUp -and (Test-Path 'D:\inference-launchers\start-qwen4.ps1')) {
    Start-Process powershell.exe -ArgumentList @(
        '-NoProfile', '-ExecutionPolicy', 'Bypass',
        '-File', 'D:\inference-launchers\start-qwen4.ps1'
    ) -WindowStyle Minimized
}

# 2. Build release binaries once if missing
if (-not (Test-Path $RtdExe) -or -not (Test-Path $HudExe)) {
    $env:RUSTUP_TOOLCHAIN = 'stable'
    $env:CARGO_TARGET_DIR = $TargetDir
    Push-Location $RepoRoot
    try {
        cargo build --release -p rtd --features live-audio -p rt-hud -p rt-bench
    } finally {
        Pop-Location
    }
}

# 3. Launch Open Skydive Launcher Control Center (+ optional immediate floating pill)
$argsList = @('launcher', '--port', "$Port")
if ($Autostart) {
    $argsList += '--autostart'
}
& $RtdExe @argsList
