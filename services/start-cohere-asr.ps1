# Start Cohere Transcribe 2 Nano (INT8 ONNX on CPU — 0 MB GPU VRAM) on 127.0.0.1:8091
param(
    [int]$Port = 8091,
    [int]$Threads = 8
)
$ErrorActionPreference = 'Stop'
$Script = Join-Path $PSScriptRoot 'cohere_asr_server.py'
python $Script --host 127.0.0.1 --port $Port --threads $Threads
