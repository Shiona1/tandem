#Requires -Version 5.1
<#
.SYNOPSIS
    Full local verification for Tandem.
#>
$ErrorActionPreference = "Stop"
Set-Location (Split-Path -Parent $PSScriptRoot)

Write-Host "==> cargo fmt" -ForegroundColor Cyan
cargo fmt --all -- --check

Write-Host "==> cargo clippy" -ForegroundColor Cyan
cargo clippy --workspace --all-targets -- -D warnings

Write-Host "==> cargo test" -ForegroundColor Cyan
cargo test --workspace

Write-Host "`nAll checks passed." -ForegroundColor Green
