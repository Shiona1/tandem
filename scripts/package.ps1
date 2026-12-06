#Requires -Version 5.1
<#
.SYNOPSIS
    Build a release archive without secrets.
.PARAMETER Version
    Version label used in the archive name. Defaults to the Cargo package version.
#>
param(
    [string]$Version = ""
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

if (-not $Version) {
    $Version = (Select-String -Path (Join-Path $root "Cargo.toml") -Pattern '^version = "([^"]+)"' |
        Select-Object -First 1).Matches[0].Groups[1].Value
    if (-not $Version) { throw "cannot read the workspace version from Cargo.toml" }
}

Write-Host "==> release build" -ForegroundColor Cyan
cargo build --release -p tandem-cli
if ($LASTEXITCODE -ne 0) { throw "release build failed" }

Write-Host "==> GUI" -ForegroundColor Cyan
& (Join-Path $root "scripts\build-gui.ps1") -SkipCargo
if ($LASTEXITCODE -ne 0) { throw "GUI build failed" }

$dist = Join-Path $root "dist"
$stage = Join-Path $dist "tandem-$Version-x64"
Remove-Item -Recurse -Force $stage -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $stage | Out-Null

Copy-Item (Join-Path $root "target\release\tandem.exe") $stage
Copy-Item (Join-Path $root "target\gui\TandemApp.exe") $stage
Copy-Item (Join-Path $root "README.md") $stage
Copy-Item (Join-Path $root "LICENSE") $stage
Copy-Item (Join-Path $root "config.example.toml") $stage
Copy-Item (Join-Path $root "Tandem.cmd") $stage

$images = Join-Path $stage "docs\images"
New-Item -ItemType Directory -Force $images | Out-Null
Copy-Item (Join-Path $root "docs\images\*.png") $images

$launcher = Join-Path $stage "scripts"
New-Item -ItemType Directory -Force $launcher | Out-Null
Copy-Item (Join-Path $root "scripts\tandem-launcher.ps1") $launcher

# Never ship identity, tokens, logs or local config.
Get-ChildItem $stage -Recurse -Include "*.pem","clients.json","client.json","device.json","*.log" |
    Remove-Item -Force -ErrorAction SilentlyContinue

$zip = Join-Path $dist "tandem-$Version-x64.zip"
Remove-Item -Force $zip -ErrorAction SilentlyContinue
Compress-Archive -Path $stage -DestinationPath $zip -CompressionLevel Optimal

$hash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
"$hash  tandem-$Version-x64.zip" | Set-Content "$zip.sha256" -Encoding ASCII

Write-Host "`nArchive: $zip" -ForegroundColor Green
Write-Host "SHA256:  $hash"
Write-Host "`nReminder: unsigned builds trigger SmartScreen. Sign before distribution." -ForegroundColor Yellow
