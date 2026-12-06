#Requires -Version 5.1
<#
.SYNOPSIS
    Fast smoke test that does not touch the real desktop.
#>
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$data = Join-Path ([System.IO.Path]::GetTempPath()) ("tandem-smoke-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force $data | Out-Null
$env:TANDEM_DATA_DIR = $data

try {
    Write-Host "==> E2E loopback (mock platform)" -ForegroundColor Cyan
    cargo test -p tandem-daemon --test loopback -- --nocapture
    if ($LASTEXITCODE -ne 0) { throw "loopback test failed" }

    Write-Host "==> build CLI" -ForegroundColor Cyan
    cargo build -q -p tandem-cli
    $exe = Join-Path $root "target\debug\tandem.exe"

    Write-Host "==> doctor (mock)" -ForegroundColor Cyan
    & $exe doctor --mock
    if ($LASTEXITCODE -ne 0) { throw "doctor failed" }

    Write-Host "==> help" -ForegroundColor Cyan
    & $exe --help | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "help failed" }

    Write-Host "`nSmoke test passed. Data: $data" -ForegroundColor Green
}
finally {
    Remove-Item -Recurse -Force $data -ErrorAction SilentlyContinue
}
