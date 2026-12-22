# Open Skydive — Zero-Config One-Click Windows Launcher
# Automatically ensures:
#   1. Qwen4-35B-A3B (Basalt) is serving on 127.0.0.1:8080
#   2. Cohere Transcribe 2 Nano (INT8 ONNX on CPU, 0 MB VRAM) is serving on 127.0.0.1:8091
#   3. Open Skydive Companion + Floating Capsule + Click-Through Overlay launch automatically.

param(
    [int]$Port = 9445
)

$ErrorActionPreference = 'Stop'
$RepoRoot = 'D:\cua-agent-kit\realtime-cua'
$TargetDir = 'D:\cargo-target-realtime-cua'
$RtdExe = Join-Path $TargetDir 'release\rtd.exe'
$HudExe = Join-Path $TargetDir 'release\rt-hud.exe'
$AsrScript = 'D:\cua-agent-kit\services\cohere_asr_server.py'

# 1. Start local Qwen4-35B-A3B Basalt if :8080 is offline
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

# 2. Start Cohere Transcribe 2 Nano INT8 CPU ASR (0 MB VRAM) if :8091 is offline
$asrUp = $false
try {
    $null = Invoke-RestMethod -Uri 'http://127.0.0.1:8091/health' -TimeoutSec 1
    $asrUp = $true
} catch {}

if (-not $asrUp -and (Test-Path $AsrScript)) {
    Start-Process python.exe -ArgumentList @(
        $AsrScript, '--host', '127.0.0.1', '--port', '8091', '--threads', '8'
    ) -WindowStyle Hidden
}

# 3. Build release binaries once if missing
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

# 4. Launch Open Skydive (autostarts floating capsule + overlay + live Cohere voice + auto Act/Guide!)
& $RtdExe launcher --port "$Port"
