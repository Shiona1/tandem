#Requires -Version 5.1
<#
.SYNOPSIS
    Manual code pairing with fingerprint pinning.

.DESCRIPTION
    Starts a primary and an idle secondary, probes the primary fingerprint,
    proves that a code is NOT sent to a different certificate, then pairs with
    the confirmed fingerprint and connects. Ports 24990-24994 must be free.
#>
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$exe = Join-Path $root "target\debug\tandem.exe"
if (-not (Test-Path $exe)) {
    Write-Host "==> building CLI" -ForegroundColor Cyan
    cargo build -q -p tandem-cli
}

$work = Join-Path ([System.IO.Path]::GetTempPath()) ("tandem-code-e2e-" + [guid]::NewGuid().ToString("N"))
$primaryRoot = Join-Path $work "primary"
$secondaryRoot = Join-Path $work "secondary"
New-Item -ItemType Directory -Force $primaryRoot, $secondaryRoot | Out-Null

function Write-Utf8([string]$Path, [string]$Text) {
    [System.IO.File]::WriteAllText($Path, $Text, (New-Object System.Text.UTF8Encoding($false)))
}

Write-Utf8 (Join-Path $work "primary.toml") @"
config_version = 2
device_name = "CODE-PRIMARY"
role = "primary"

[network]
bind = "127.0.0.1"
port = 24990

[control]
port = 24992

[discovery]
enabled = false
"@

Write-Utf8 (Join-Path $work "secondary.toml") @"
config_version = 2
device_name = "CODE-SECONDARY"
role = "secondary"

[client]
host = "127.0.0.1"
port = 24990

[control]
port = 24994

[discovery]
enabled = false
"@

$primary = $null
$secondary = $null

function Control([string]$DataDir, [string]$Json) {
    $port = [int](Get-Content (Join-Path $DataDir "control.port")).Trim()
    $token = (Get-Content (Join-Path $DataDir "daemon.token")).Trim()
    $body = ($Json.TrimEnd("}") + ',"token":"' + $token + '"}') + "`n"
    $client = New-Object System.Net.Sockets.TcpClient("127.0.0.1", $port)
    try {
        $stream = $client.GetStream()
        $bytes = [System.Text.Encoding]::UTF8.GetBytes($body)
        $stream.Write($bytes, 0, $bytes.Length)
        $reader = New-Object System.IO.StreamReader($stream, [System.Text.Encoding]::UTF8)
        return ($reader.ReadLine() | ConvertFrom-Json)
    }
    finally {
        $client.Close()
    }
}

function State([string]$DataDir) {
    $reply = Control $DataDir '{"cmd":"status"}'
    if ($null -eq $reply -or -not $reply.ok) { return $null }
    return $reply.state
}

function Wait-Control([string]$DataDir) {
    $deadline = (Get-Date).AddSeconds(10)
    while ((Get-Date) -lt $deadline) {
        if (Test-Path (Join-Path $DataDir "control.port")) { return }
        Start-Sleep -Milliseconds 100
    }
    throw "control API did not start"
}

try {
    $env:TANDEM_DATA_DIR = $primaryRoot
    $primary = Start-Process -FilePath $exe `
        -ArgumentList @("--config", (Join-Path $work "primary.toml"), "serve", "--mock") `
        -PassThru -RedirectStandardOutput (Join-Path $work "primary.out") `
        -RedirectStandardError (Join-Path $work "primary.err")
    Wait-Control $primaryRoot

    $env:TANDEM_DATA_DIR = $primaryRoot
    $codeOutput = & $exe --config (Join-Path $work "primary.toml") code 2>&1
    $code = [regex]::Match(($codeOutput | Out-String), "[A-Z2-9]{4}-[A-Z2-9]{4}").Value
    if ($code.Length -eq 0) { throw "cannot read pairing code" }

    $env:TANDEM_DATA_DIR = $secondaryRoot
    $secondary = Start-Process -FilePath $exe `
        -ArgumentList @("--config", (Join-Path $work "secondary.toml"), "connect", "--mock") `
        -PassThru -RedirectStandardOutput (Join-Path $work "secondary.out") `
        -RedirectStandardError (Join-Path $work "secondary.err")
    Wait-Control $secondaryRoot

    Write-Host "==> probing" -ForegroundColor Cyan
    $probe = Control $secondaryRoot '{"cmd":"probe","host":"127.0.0.1","port":24990}'
    if ($null -eq $probe -or -not $probe.ok) { throw "probe failed: $probe" }
    $fingerprint = $probe.fingerprint
    if ($fingerprint -notmatch '^SHA256:[0-9a-f]{64}$') { throw "bad fingerprint: $fingerprint" }

    Write-Host "==> code must not be sent to a different certificate" -ForegroundColor Cyan
    $wrong = Control $secondaryRoot ('{"cmd":"connect","host":"127.0.0.1","port":24990,"code":"' +
        $code + '","fingerprint":"SHA256:' + ('0' * 64) + '"}')
    if ($null -eq $wrong -or -not $wrong.ok) { throw "queued connect failed: $wrong" }
    Start-Sleep -Seconds 2
    $primaryState = State $primaryRoot
    if ($null -ne $primaryState.pending_pairing) {
        throw "the primary received a code despite the wrong fingerprint"
    }

    Write-Host "==> pairing with the confirmed fingerprint" -ForegroundColor Cyan
    $good = Control $secondaryRoot ('{"cmd":"connect","host":"127.0.0.1","port":24990,"code":"' +
        $code + '","fingerprint":"' + $fingerprint + '"}')
    if ($null -eq $good -or -not $good.ok) { throw "pinned connect failed: $good" }

    $deadline = (Get-Date).AddSeconds(15)
    $connected = $false
    while ((Get-Date) -lt $deadline) {
        $state = State $secondaryRoot
        if ($null -ne $state -and $null -ne $state.peer) { $connected = $true; break }
        Start-Sleep -Milliseconds 250
    }
    if (-not $connected) { throw "secondary did not connect after pinned pairing" }

    $credentials = Join-Path $secondaryRoot "identity\client.json"
    if (-not (Test-Path $credentials)) { throw "credentials were not saved" }

    Write-Host "`nCode pairing E2E passed (probe, wrong-pin refusal, pinned pairing)." -ForegroundColor Green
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
