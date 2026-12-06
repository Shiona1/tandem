#Requires -Version 5.1
<#
.SYNOPSIS
    Two-process CLI end-to-end test on the mock platform.

.DESCRIPTION
    Starts a primary and a secondary with separate data directories, pairs them
    with a real one-time code, opens a live session, sends a file through the
    real control API, and checks the new status/trusted state. No global hooks
    are installed.

    Ports 24940-24945 must be free. Use scripts/smoke.ps1 for the faster
    in-process Rust E2E test.
#>
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$exe = Join-Path $root "target\debug\tandem.exe"
if (-not (Test-Path $exe)) {
    Write-Host "==> building CLI" -ForegroundColor Cyan
    cargo build -q -p tandem-cli
}

$work = Join-Path ([System.IO.Path]::GetTempPath()) ("tandem-cli-e2e-" + [guid]::NewGuid().ToString("N"))
$primaryRoot = Join-Path $work "primary"
$secondaryRoot = Join-Path $work "secondary"
New-Item -ItemType Directory -Force $primaryRoot, $secondaryRoot | Out-Null

function Write-Utf8([string]$Path, [string]$Text) {
    [System.IO.File]::WriteAllText($Path, $Text, (New-Object System.Text.UTF8Encoding($false)))
}

Write-Utf8 (Join-Path $work "primary.toml") @"
device_name = "PRIMARY-CLI-E2E"
role = "primary"

[network]
bind = "127.0.0.1"
port = 24940

[control]
port = 24942

[discovery]
enabled = false
"@

Write-Utf8 (Join-Path $work "secondary.toml") @"
device_name = "SECONDARY-CLI-E2E"
role = "secondary"

[client]
host = "127.0.0.1"
port = 24940

[control]
port = 24944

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
    Write-Host "==> starting primary" -ForegroundColor Cyan
    $env:TANDEM_DATA_DIR = $primaryRoot
    $primary = Start-Process -FilePath $exe `
        -ArgumentList @("--config", (Join-Path $work "primary.toml"), "serve", "--mock") `
        -PassThru -RedirectStandardOutput (Join-Path $work "primary.out") `
        -RedirectStandardError (Join-Path $work "primary.err")

    $deadline = (Get-Date).AddSeconds(10)
    while (-not (Test-Path (Join-Path $primaryRoot "control.port"))) {
        if ((Get-Date) -gt $deadline) { throw "primary did not start" }
        Start-Sleep -Milliseconds 100
    }

    Write-Host "==> generating pairing code" -ForegroundColor Cyan
    $codeOutput = Invoke-Tandem (Join-Path $work "primary.toml") @("code") $primaryRoot
    $match = [regex]::Match($codeOutput, "[A-Z2-9]{4}-[A-Z2-9]{4}")
    if (-not $match.Success) { throw "cannot parse pairing code from: $codeOutput" }
    $code = $match.Value

    Write-Host "==> pairing secondary ($code)" -ForegroundColor Cyan
    $fingerprintOutput = Invoke-Tandem (Join-Path $work "primary.toml") @("fingerprint") $primaryRoot
    $fingerprintMatch = [regex]::Match($fingerprintOutput, "SHA256:[0-9a-fA-F]+")
    if (-not $fingerprintMatch.Success) { throw "cannot parse primary fingerprint: $fingerprintOutput" }
    $fingerprint = $fingerprintMatch.Value
    $probeOutput = Invoke-Tandem (Join-Path $work "secondary.toml") `
        @("probe", "--host", "127.0.0.1", "--port", "24940") $secondaryRoot
    $probeMatch = [regex]::Match($probeOutput, '"fingerprint"\s*:\s*"([^"]+)"')
    if (-not $probeMatch.Success) { throw "probe did not return a fingerprint: $probeOutput" }
    if ($probeMatch.Groups[1].Value -ne $fingerprint) { throw "probe fingerprint mismatch" }
    Invoke-Tandem (Join-Path $work "secondary.toml") `
        @("pair", "--host", "127.0.0.1", "--port", "24940", "--code", $code, "--fingerprint", $fingerprint) $secondaryRoot | Out-Null

    Write-Host "==> starting secondary" -ForegroundColor Cyan
    $env:TANDEM_DATA_DIR = $secondaryRoot
    $secondary = Start-Process -FilePath $exe `
        -ArgumentList @("--config", (Join-Path $work "secondary.toml"), "connect", "--mock") `
        -PassThru -RedirectStandardOutput (Join-Path $work "secondary.out") `
        -RedirectStandardError (Join-Path $work "secondary.err")

    $deadline = (Get-Date).AddSeconds(15)
    while (-not (Test-Path (Join-Path $secondaryRoot "control.port"))) {
        if ((Get-Date) -gt $deadline) { throw "secondary did not start" }
        Start-Sleep -Milliseconds 100
    }

    $deadline = (Get-Date).AddSeconds(15)
    $connected = $false
    $lastState = $null
    while ((Get-Date) -lt $deadline) {
        $json = Invoke-Tandem (Join-Path $work "secondary.toml") @("status", "--json") $secondaryRoot
        $text = [string]$json
        $first = $text.IndexOf("{")
        $last = $text.LastIndexOf("}")
        if ($first -ge 0 -and $last -gt $first) {
            $state = ($text.Substring($first, $last - $first + 1) | ConvertFrom-Json).state
        } else {
            $state = $null
        }
        $lastState = $state
        if ($null -ne $state -and $null -ne $state.peer) {
            $connected = $true
            break
        }
        Start-Sleep -Milliseconds 250
    }
    if (-not $connected) {
        Write-Host "--- secondary stdout ---" -ForegroundColor Yellow
        Get-Content (Join-Path $work "secondary.out") -Encoding UTF8 -ErrorAction SilentlyContinue
        Write-Host "--- secondary stderr ---" -ForegroundColor Yellow
        Get-Content (Join-Path $work "secondary.err") -Encoding UTF8 -ErrorAction SilentlyContinue
        Write-Host "--- last state ---" -ForegroundColor Yellow
        $lastState | ConvertTo-Json -Depth 5
        Write-Host "--- process ---" -ForegroundColor Yellow
        Write-Host "exited=$($secondary.HasExited) code=$($secondary.ExitCode)"
        Write-Host "control.port=$(Get-Content (Join-Path $secondaryRoot 'control.port') -ErrorAction SilentlyContinue)"
        Write-Host "json=$json"
        throw "secondary did not connect"
    }

    Write-Host "==> status and trusted peers" -ForegroundColor Cyan
    $primaryJson = Invoke-Tandem (Join-Path $work "primary.toml") @("status", "--json") $primaryRoot
    $primaryText = [string]$primaryJson
    $first = $primaryText.IndexOf("{")
    $last = $primaryText.LastIndexOf("}")
    if ($first -lt 0 -or $last -le $first) { throw "primary status is not JSON: $primaryText" }
    $primaryState = ($primaryText.Substring($first, $last - $first + 1) | ConvertFrom-Json).state
    if ($primaryState.role -ne "primary") { throw "primary status has wrong role" }
    if ($null -eq $primaryState.trusted -or $primaryState.trusted.Count -lt 1) {
        throw "primary did not remember the paired client"
    }
    $fields = @($primaryState.PSObject.Properties.Name)
    foreach ($required in @("discovered", "trusted", "pending_pairing", "transfers", "layout_side")) {
        if ($fields -notcontains $required) {
            throw "primary status is missing field: $required"
        }
    }

    Write-Host "==> file transfer" -ForegroundColor Cyan
    $payload = Join-Path $work "hello.txt"
    Write-Utf8 $payload "hello from the cli e2e test"
    Invoke-Tandem (Join-Path $work "primary.toml") @("send", $payload) $primaryRoot | Out-Null

    $deadline = (Get-Date).AddSeconds(10)
    $found = $false
    while ((Get-Date) -lt $deadline) {
        if (Test-Path (Join-Path $secondaryRoot "transfers")) {
            $found = (Get-ChildItem -Recurse (Join-Path $secondaryRoot "transfers") -Filter "hello.txt" -File | Select-Object -First 1) -ne $null
            if ($found) { break }
        }
        Start-Sleep -Milliseconds 250
    }
    if (-not $found) { throw "file did not arrive" }

    Write-Host "`nCLI E2E passed (pairing, session, status, trusted, file)." -ForegroundColor Green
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
