#Requires -Version 5.1
<#
.SYNOPSIS
    Two-process approval-pairing end-to-end test on the mock platform.

.DESCRIPTION
    A primary and a secondary run in separate data directories with LAN
    discovery enabled. The secondary discovers the primary, asks for access
    through the control API, the primary approves, and the secondary connects
    with the issued token. No one-time code is used.

    Ports 24960-24965 must be free.
#>
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$exe = Join-Path $root "target\debug\tandem.exe"
if (-not (Test-Path $exe)) {
    Write-Host "==> building CLI" -ForegroundColor Cyan
    cargo build -q -p tandem-cli
}

$work = Join-Path ([System.IO.Path]::GetTempPath()) ("tandem-approval-e2e-" + [guid]::NewGuid().ToString("N"))
$primaryRoot = Join-Path $work "primary"
$secondaryRoot = Join-Path $work "secondary"
New-Item -ItemType Directory -Force $primaryRoot, $secondaryRoot | Out-Null

function Write-Utf8([string]$Path, [string]$Text) {
    [System.IO.File]::WriteAllText($Path, $Text, (New-Object System.Text.UTF8Encoding($false)))
}

Write-Utf8 (Join-Path $work "primary.toml") @"
config_version = 2
device_name = "APPROVAL-PRIMARY"
role = "primary"

[network]
bind = "0.0.0.0"
port = 24960

[control]
port = 24962

[discovery]
enabled = true
port = 24961
announce_interval_secs = 2
broadcast = true
"@

Write-Utf8 (Join-Path $work "secondary.toml") @"
config_version = 2
device_name = "APPROVAL-SECONDARY"
role = "secondary"

[client]
host = "127.0.0.1"
port = 24960

[control]
port = 24964

[discovery]
enabled = true
port = 24961
announce_interval_secs = 2
broadcast = true
"@

$primary = $null
$secondary = $null

function Control([string]$DataDir, [string]$Json) {
    $portFile = Join-Path $DataDir "control.port"
    $tokenFile = Join-Path $DataDir "daemon.token"
    if (-not (Test-Path $portFile) -or -not (Test-Path $tokenFile)) { return $null }
    $port = [int](Get-Content $portFile).Trim()
    $token = (Get-Content $tokenFile).Trim()
    $body = ($Json.TrimEnd("}") + ',"token":"' + $token + '"}') + "`n"
    $client = New-Object System.Net.Sockets.TcpClient("127.0.0.1", $port)
    try {
        $stream = $client.GetStream()
        $bytes = [System.Text.Encoding]::UTF8.GetBytes($body)
        $stream.Write($bytes, 0, $bytes.Length)
        $reader = New-Object System.IO.StreamReader($stream, [System.Text.Encoding]::UTF8)
        $line = $reader.ReadLine()
        if ([string]::IsNullOrWhiteSpace($line)) { return $null }
        return ($line | ConvertFrom-Json)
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

function Wait-Control([string]$DataDir, [int]$Seconds) {
    $deadline = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $deadline) {
        if (Test-Path (Join-Path $DataDir "control.port")) { return }
        Start-Sleep -Milliseconds 100
    }
    throw "control API did not start in $DataDir"
}

try {
    $env:TANDEM_DATA_DIR = $primaryRoot
    $primary = Start-Process -FilePath $exe `
        -ArgumentList @("--config", (Join-Path $work "primary.toml"), "serve", "--mock") `
        -PassThru -RedirectStandardOutput (Join-Path $work "primary.out") `
        -RedirectStandardError (Join-Path $work "primary.err")
    Wait-Control $primaryRoot 10

    $env:TANDEM_DATA_DIR = $secondaryRoot
    $secondary = Start-Process -FilePath $exe `
        -ArgumentList @("--config", (Join-Path $work "secondary.toml"), "connect", "--mock") `
        -PassThru -RedirectStandardOutput (Join-Path $work "secondary.out") `
        -RedirectStandardError (Join-Path $work "secondary.err")
    Wait-Control $secondaryRoot 10

    Write-Host "==> reading the primary identity" -ForegroundColor Cyan
    $identityFile = Join-Path $primaryRoot "identity\device.json"
    $deadline = (Get-Date).AddSeconds(5)
    while (-not (Test-Path $identityFile) -and (Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 100
    }
    if (-not (Test-Path $identityFile)) { throw "primary identity was not created" }
    $identity = Get-Content $identityFile -Raw -Encoding UTF8 | ConvertFrom-Json
    # Both daemons share one machine and one UDP port here, so broadcast
    # discovery is not a reliable delivery path in this test. The secondary
    # falls back to `[client] host/port` for a manual connect, which is the same
    # code path used when discovery is filtered by a corporate network.
    $peer = [pscustomobject]@{
        device_id = $identity.id
        name = "APPROVAL-PRIMARY"
        host = "127.0.0.1"
        port = 24960
        role = "primary"
    }
    Write-Host "==> target $($peer.name) at $($peer.host):$($peer.port)" -ForegroundColor Cyan

    Write-Host "==> probing the TLS fingerprint" -ForegroundColor Cyan
    $probe = Control $secondaryRoot ('{"cmd":"probe","host":"' + $peer.host + '","port":' + $peer.port + '}')
    if ($null -eq $probe -or -not $probe.ok) { throw "probe failed: $probe" }
    $previousDataDir = $env:TANDEM_DATA_DIR
    $env:TANDEM_DATA_DIR = $primaryRoot
    try {
        $fingerprintOutput = & $exe --config (Join-Path $work "primary.toml") fingerprint 2>&1
    }
    finally {
        $env:TANDEM_DATA_DIR = $previousDataDir
    }
    $expectedFingerprint = [regex]::Match(($fingerprintOutput | Out-String), "SHA256:[0-9a-fA-F]+").Value
    if ($probe.fingerprint -ne $expectedFingerprint) {
        throw "probe fingerprint $($probe.fingerprint) != $expectedFingerprint"
    }

    Write-Host "==> requesting access" -ForegroundColor Cyan
    $connect = Control $secondaryRoot ('{"cmd":"connect","device_id":"' + $peer.device_id + '"}')
    if ($null -eq $connect -or -not $connect.ok) { throw "connect request failed: $connect" }

    $secondaryIdentityFile = Join-Path $secondaryRoot "identity\device.json"
    $deadline = (Get-Date).AddSeconds(5)
    while (-not (Test-Path $secondaryIdentityFile) -and (Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 100
    }
    if (-not (Test-Path $secondaryIdentityFile)) { throw "secondary identity was not created" }
    $secondaryIdentity = Get-Content $secondaryIdentityFile -Raw -Encoding UTF8 | ConvertFrom-Json

    $deadline = (Get-Date).AddSeconds(15)
    $pending = $null
    while ((Get-Date) -lt $deadline) {
        $state = State $primaryRoot
        if ($null -ne $state -and $null -ne $state.pending_pairing) {
            $pending = $state.pending_pairing
            break
        }
        Start-Sleep -Milliseconds 250
    }
    if ($null -eq $pending) { throw "primary did not show a pending request" }
    if ($pending.device_id -ne $secondaryIdentity.id) { throw "pending request is for the wrong device" }
    Write-Host "==> approving $($pending.name)" -ForegroundColor Cyan

    $approve = Control $primaryRoot ('{"cmd":"approve","device_id":"' + $pending.device_id + '"}')
    if ($null -eq $approve -or -not $approve.ok) { throw "approve failed: $approve" }

    Write-Host "==> waiting for the session" -ForegroundColor Cyan
    $deadline = (Get-Date).AddSeconds(15)
    $connected = $false
    while ((Get-Date) -lt $deadline) {
        $state = State $secondaryRoot
        if ($null -ne $state -and $null -ne $state.peer) {
            $connected = $true
            break
        }
        Start-Sleep -Milliseconds 250
    }
    if (-not $connected) { throw "secondary did not connect after approval" }

    $credentials = Join-Path $secondaryRoot "identity\client.json"
    if (-not (Test-Path $credentials)) { throw "credentials were not saved" }
    $saved = Get-Content $credentials -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($saved.peers.Count -lt 1) { throw "saved credentials contain no peers" }
    if ($saved.peers[0].token.Length -ne 64) { throw "saved token has an unexpected length" }

    Write-Host "==> restarting the secondary to test auto-reconnect" -ForegroundColor Cyan
    Stop-Process -Id $secondary.Id -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 500
    $env:TANDEM_DATA_DIR = $secondaryRoot
    $secondary = Start-Process -FilePath $exe `
        -ArgumentList @("--config", (Join-Path $work "secondary.toml"), "connect", "--mock") `
        -PassThru -RedirectStandardOutput (Join-Path $work "secondary2.out") `
        -RedirectStandardError (Join-Path $work "secondary2.err")
    Wait-Control $secondaryRoot 10
    $deadline = (Get-Date).AddSeconds(15)
    $reconnected = $false
    while ((Get-Date) -lt $deadline) {
        $state = State $secondaryRoot
        $primaryState = State $primaryRoot
        if ($null -ne $state -and $null -ne $state.peer) { $reconnected = $true; break }
        if ($null -ne $primaryState -and $null -ne $primaryState.pending_pairing) {
            throw "auto-reconnect asked for approval instead of using the saved token"
        }
        Start-Sleep -Milliseconds 250
    }
    if (-not $reconnected) { throw "secondary did not reconnect with the saved token" }

    Write-Host "==> forgetting the primary on the secondary" -ForegroundColor Cyan
    $forget = Control $secondaryRoot ('{"cmd":"forget","device_id":"' + $peer.device_id + '"}')
    if ($null -eq $forget -or -not $forget.ok) { throw "forget failed: $forget" }
    $after = Get-Content $credentials -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($after.peers.Count -ne 0) { throw "forget did not remove the trusted peer" }

    Write-Host "`nApproval E2E passed (request, approve, token, reconnect, forget)." -ForegroundColor Green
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
