#Requires -Version 5.1
<#
.SYNOPSIS
    Build the Tandem WinForms launcher (TandemApp.exe).
#>
param(
    [switch]$SkipCargo
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$csc = Join-Path $env:WINDIR "Microsoft.NET\Framework64\v4.0.30319\csc.exe"
if (-not (Test-Path $csc)) {
    throw "csc.exe not found: $csc"
}

if (-not $SkipCargo) {
    Write-Host "==> building tandem.exe" -ForegroundColor Cyan
    cargo build --release -p tandem-cli
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
}

$out = Join-Path $root "target\gui"
New-Item -ItemType Directory -Force $out | Out-Null
Copy-Item (Join-Path $root "target\release\tandem.exe") $out -Force

Write-Host "==> compiling TandemApp.exe" -ForegroundColor Cyan
$icon = Join-Path $root "gui\Tandem.ico"
$iconArg = @()
if (Test-Path $icon) { $iconArg = @("/win32icon:$icon") }

$sources = @(Get-ChildItem (Join-Path $root "gui") -Filter "*.cs" | ForEach-Object { $_.FullName })
if ($sources.Count -eq 0) { throw "no C# sources in gui\" }

& $csc /nologo /target:winexe /platform:anycpu /optimize+ `
    "/out:$out\TandemApp.exe" `
    "/win32manifest:$root\gui\app.manifest" `
    @iconArg `
    "/resource:$root\target\release\tandem.exe,TandemDaemon.exe" `
    /r:System.dll /r:System.Core.dll /r:System.Windows.Forms.dll /r:System.Drawing.dll `
    /r:System.Web.Extensions.dll $sources
if ($LASTEXITCODE -ne 0) { throw "csc failed" }

$app = Join-Path $out "TandemApp.exe"
if (-not (Test-Path $app)) { throw "TandemApp.exe was not produced" }
Write-Host "GUI built: $app" -ForegroundColor Green
