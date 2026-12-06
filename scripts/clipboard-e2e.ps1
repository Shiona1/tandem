#Requires -Version 5.1
<#
.SYNOPSIS
    Real CF_HDROP clipboard end-to-end test.

.DESCRIPTION
    Starts a real Win32 primary and a mock secondary, pairs them with a code,
    then puts a file on the real Windows clipboard (CF_HDROP). The primary must
    notice it, transfer the file and the mock secondary must save it.

    This test REPLACES the current clipboard and briefly installs global hooks.
    Ports 24980-24984 must be free.
#>
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$exe = Join-Path $root "target\debug\tandem.exe"
if (-not (Test-Path $exe)) {
    Write-Host "==> building CLI" -ForegroundColor Cyan
    cargo build -q -p tandem-cli
}

$work = Join-Path ([System.IO.Path]::GetTempPath()) ("tandem-clipboard-e2e-" + [guid]::NewGuid().ToString("N"))
$primaryRoot = Join-Path $work "primary"
$secondaryRoot = Join-Path $work "secondary"
New-Item -ItemType Directory -Force $primaryRoot, $secondaryRoot | Out-Null

function Write-Utf8([string]$Path, [string]$Text) {
    [System.IO.File]::WriteAllText($Path, $Text, (New-Object System.Text.UTF8Encoding($false)))
}

Write-Utf8 (Join-Path $work "primary.toml") @"
config_version = 2
device_name = "CLIP-PRIMARY"
role = "primary"

[network]
bind = "127.0.0.1"
port = 24980

[control]
port = 24982

[discovery]
enabled = false
"@

Write-Utf8 (Join-Path $work "secondary.toml") @"
config_version = 2
device_name = "CLIP-SECONDARY"
role = "secondary"

[client]
host = "127.0.0.1"
port = 24980

[control]
port = 24984

[discovery]
enabled = false
"@

$primary = $null
$secondary = $null

function Invoke-Tandem([string]$Config, [string[]]$Arguments, [string]$DataDir) {
    $previous = $env:TANDEM_DATA_DIR
    $env:TANDEM_DATA_DIR = $DataDir
    try {
        $output = & $exe --config $Config @Arguments 2>&1
        if ($LASTEXITCODE -ne 0) {
            throw "tandem $($Arguments -join ' ') failed:`n$output"
        }
        return ($output | Out-String)
    }
    finally {
        $env:TANDEM_DATA_DIR = $previous
    }
}

try {
    Write-Host "==> starting real primary" -ForegroundColor Cyan
    $env:TANDEM_DATA_DIR = $primaryRoot
    $primary = Start-Process -FilePath $exe `
        -ArgumentList @("--config", (Join-Path $work "primary.toml"), "serve") `
        -PassThru -RedirectStandardOutput (Join-Path $work "primary.out") `
        -RedirectStandardError (Join-Path $work "primary.err")
    $deadline = (Get-Date).AddSeconds(15)
    while (-not (Test-Path (Join-Path $primaryRoot "control.port"))) {
        if ((Get-Date) -gt $deadline) { throw "primary did not start" }
        Start-Sleep -Milliseconds 200
    }

    $codeOutput = Invoke-Tandem (Join-Path $work "primary.toml") @("code") $primaryRoot
    $code = [regex]::Match($codeOutput, "[A-Z2-9]{4}-[A-Z2-9]{4}").Value
    $fingerprintOutput = Invoke-Tandem (Join-Path $work "primary.toml") @("fingerprint") $primaryRoot
    $fingerprint = [regex]::Match($fingerprintOutput, "SHA256:[0-9a-fA-F]+").Value
    if ($code.Length -eq 0 -or $fingerprint.Length -eq 0) { throw "cannot read code/fingerprint" }

    Invoke-Tandem (Join-Path $work "secondary.toml") `
        @("pair", "--host", "127.0.0.1", "--port", "24980", "--code", $code, "--fingerprint", $fingerprint) `
        $secondaryRoot | Out-Null

    Write-Host "==> starting mock secondary" -ForegroundColor Cyan
    $env:TANDEM_DATA_DIR = $secondaryRoot
    $secondary = Start-Process -FilePath $exe `
        -ArgumentList @("--config", (Join-Path $work "secondary.toml"), "connect", "--mock") `
        -PassThru -RedirectStandardOutput (Join-Path $work "secondary.out") `
        -RedirectStandardError (Join-Path $work "secondary.err")
    $deadline = (Get-Date).AddSeconds(15)
    while (-not (Test-Path (Join-Path $secondaryRoot "control.port"))) {
        if ((Get-Date) -gt $deadline) { throw "secondary did not start" }
        Start-Sleep -Milliseconds 200
    }

    $deadline = (Get-Date).AddSeconds(15)
    $connected = $false
    while ((Get-Date) -lt $deadline) {
        $json = Invoke-Tandem (Join-Path $work "secondary.toml") @("status", "--json") $secondaryRoot
        if ([string]$json -match '"peer"\s*:\s*\{') { $connected = $true; break }
        Start-Sleep -Milliseconds 300
    }
    if (-not $connected) { throw "session did not connect" }

    Write-Host "==> publishing CF_HDROP" -ForegroundColor Cyan
    $file = Join-Path $work "clip-test.txt"
    Write-Utf8 $file "clipboard file payload"
    Add-Type -AssemblyName System.Windows.Forms
    $paths = New-Object System.Collections.Specialized.StringCollection
    [void]$paths.Add($file)
    [System.Windows.Forms.Clipboard]::SetFileDropList($paths)

    $deadline = (Get-Date).AddSeconds(20)
    $found = $false
    while ((Get-Date) -lt $deadline) {
        if (Test-Path (Join-Path $secondaryRoot "transfers")) {
            $found = (Get-ChildItem -Recurse (Join-Path $secondaryRoot "transfers") -Filter "clip-test.txt" -File |
                Select-Object -First 1) -ne $null
            if ($found) { break }
        }
        Start-Sleep -Milliseconds 300
    }
    if (-not $found) {
        Write-Host "--- primary stderr ---" -ForegroundColor Yellow
        Get-Content (Join-Path $work "primary.err") -Encoding UTF8 -ErrorAction SilentlyContinue | Select-Object -Last 20
        throw "the file did not arrive through CF_HDROP"
    }

    Write-Host "`nClipboard E2E passed (real CF_HDROP -> transfer -> saved file)." -ForegroundColor Green
}
finally {
    foreach ($process in @($secondary, $primary)) {
        if ($null -ne $process -and -not $process.HasExited) {
            Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
        }
    }
    Start-Sleep -Milliseconds 300
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
