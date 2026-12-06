#Requires -Version 5.1
<#
.SYNOPSIS
    Build the per-user Tandem installer (TandemSetup-<version>.exe).
#>
param(
    [string]$Version = "",
    [switch]$SkipGui
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

if (-not $Version) {
    $Version = (Select-String -Path (Join-Path $root "Cargo.toml") -Pattern '^version = "([^"]+)"' |
        Select-Object -First 1).Matches[0].Groups[1].Value
    if (-not $Version) { throw "cannot read the workspace version from Cargo.toml" }
}

$isccCandidates = @(
    (Join-Path $env:LOCALAPPDATA "Programs\Inno Setup 6\ISCC.exe"),
    "C:\Program Files (x86)\Inno Setup 6\ISCC.exe",
    "C:\Program Files\Inno Setup 6\ISCC.exe"
)
$iscc = $isccCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) {
    throw "ISCC.exe not found. Install Inno Setup 6: winget install JRSoftware.InnoSetup"
}

if (-not $SkipGui) {
    & (Join-Path $root "scripts\build-gui.ps1")
    if ($LASTEXITCODE -ne 0) { throw "GUI build failed" }
}

Write-Host "==> compiling installer" -ForegroundColor Cyan
& $iscc "/DMyAppVersion=$Version" (Join-Path $root "packaging\tandem.iss")
if ($LASTEXITCODE -ne 0) { throw "ISCC failed" }

$setup = Join-Path $root "dist\TandemSetup-$Version.exe"
if (-not (Test-Path $setup)) { throw "installer was not produced" }
$hash = (Get-FileHash $setup -Algorithm SHA256).Hash.ToLower()
"$hash  TandemSetup-$Version.exe" | Set-Content "$setup.sha256" -Encoding ASCII

Write-Host ""
Write-Host "Installer: $setup" -ForegroundColor Green
Write-Host "SHA256:    $hash"
Write-Host ""
Write-Host "Run it like a normal Windows app. SmartScreen will warn because it is unsigned." -ForegroundColor Yellow
