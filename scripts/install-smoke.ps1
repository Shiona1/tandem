#Requires -Version 5.1
<#
.SYNOPSIS
    Read-only smoke test of an installed Tandem.

.DESCRIPTION
    Answers one question: "I installed Tandem — is the installation actually
    intact and running?" Nothing is installed, started, stopped or killed, no
    administrator rights are needed and no file is modified. Every check prints
    [OK], [WARN] or [FAIL]; the exit code is 1 only when at least one check
    failed.

    Checked:
      - %LOCALAPPDATA%\Programs\Tandem\TandemApp.exe exists;
      - %LOCALAPPDATA%\Tandem\bin\tandem.exe exists;
      - `tandem --version` matches `[workspace.package].version` in Cargo.toml;
      - the engine hash matches the adjacent tandem.sha256 marker;
      - when the engine is running: control.port exists, the control API answers
        `ping` with the per-install token, and `tandem status --json` parses and
        reports ok;
      - Windows Firewall rules named Tandem* are listed, and a rule that allows
        the Public profile is reported (never changed).

.PARAMETER AppDir
    Installation directory of the GUI. Default: %LOCALAPPDATA%\Programs\Tandem.

.PARAMETER EngineDir
    Directory with the unpacked engine and its marker.
    Default: %LOCALAPPDATA%\Tandem\bin.

.PARAMETER DataDir
    Tandem data directory (control.port, daemon.token, config.toml).
    Default: %APPDATA%\Tandem.

.PARAMETER RepoRoot
    Repository root used to read the expected version. Default: the parent of
    this script's directory.

.EXAMPLE
    pwsh -File scripts\install-smoke.ps1

.EXAMPLE
    pwsh -File scripts\install-smoke.ps1 -DataDir "$env:LOCALAPPDATA\Tandem"
#>
[CmdletBinding()]
param(
    [string]$AppDir,
    [string]$EngineDir,
    [string]$DataDir,
    [string]$RepoRoot
)

$ErrorActionPreference = 'Continue'

if (-not $AppDir) { $AppDir = Join-Path $env:LOCALAPPDATA 'Programs\Tandem' }
if (-not $EngineDir) { $EngineDir = Join-Path $env:LOCALAPPDATA 'Tandem\bin' }
if (-not $DataDir) { $DataDir = Join-Path $env:APPDATA 'Tandem' }
if (-not $RepoRoot) { $RepoRoot = Split-Path -Parent $PSScriptRoot }

$script:OkCount = 0
$script:WarnCount = 0
$script:FailCount = 0

function Write-Ok([string]$Message) {
    $script:OkCount++
    Write-Host '[OK]   ' -NoNewline -ForegroundColor Green
    Write-Host $Message
}

function Write-Warn([string]$Message) {
    $script:WarnCount++
    Write-Host '[WARN] ' -NoNewline -ForegroundColor Yellow
    Write-Host $Message
}

function Write-Fail([string]$Message) {
    $script:FailCount++
    Write-Host '[FAIL] ' -NoNewline -ForegroundColor Red
    Write-Host $Message
}

function Write-Info([string]$Message) {
    Write-Host '       ' -NoNewline
    Write-Host $Message
}

function Get-CargoVersion([string]$Root) {
    $cargo = Join-Path $Root 'Cargo.toml'
    if (-not (Test-Path -LiteralPath $cargo)) { return $null }
    $inWorkspacePackage = $false
    foreach ($line in Get-Content -LiteralPath $cargo -Encoding UTF8) {
        if ($line -match '^\s*\[\s*workspace\.package\s*\]') {
            $inWorkspacePackage = $true
            continue
        }
        if ($line -match '^\s*\[') {
            if ($inWorkspacePackage) { break }
            continue
        }
        if ($inWorkspacePackage -and $line -match '^\s*version\s*=\s*"([^"]+)"') {
            return $Matches[1]
        }
    }
    return $null
}

# Read the first line the engine prints for `--version` and keep the version.
function Get-EngineVersion([string]$Engine) {
    $output = (& $Engine --version 2>$null | Out-String).Trim()
    if ($LASTEXITCODE -ne 0) { return $null }
    if ($output -match '(?m)^\s*\S+\s+(\S+)\s*$') { return $Matches[1] }
    return $output
}

function Invoke-ControlPing([int]$Port, [string]$Token) {
    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $connect = $client.ConnectAsync('127.0.0.1', $Port)
        if (-not $connect.Wait(3000)) {
            throw 'control API не принял соединение за 3 с'
        }
        $client.ReceiveTimeout = 3000
        $client.SendTimeout = 3000
        $stream = $client.GetStream()
        $request = @{ cmd = 'ping'; token = $Token } | ConvertTo-Json -Compress
        $bytes = [System.Text.Encoding]::UTF8.GetBytes($request + "`n")
        $stream.Write($bytes, 0, $bytes.Length)
        $stream.Flush()
        $reader = New-Object System.IO.StreamReader($stream, [System.Text.Encoding]::UTF8)
        $line = $reader.ReadLine()
        if ([string]::IsNullOrWhiteSpace($line)) {
            throw 'control API вернул пустой ответ'
        }
        return ($line | ConvertFrom-Json)
    } finally {
        $client.Dispose()
    }
}

function Invoke-EngineStatus([string]$Engine, [string]$Data) {
    $previous = $env:TANDEM_DATA_DIR
    try {
        $env:TANDEM_DATA_DIR = $Data
        # The console logging layer writes to stderr; only stdout is JSON.
        $raw = (& $Engine status --json 2>$null | Out-String).Trim()
        $exit = $LASTEXITCODE
    } finally {
        if ($null -eq $previous) {
            Remove-Item Env:\TANDEM_DATA_DIR -ErrorAction SilentlyContinue
        } else {
            $env:TANDEM_DATA_DIR = $previous
        }
    }
    if ($exit -ne 0) {
        throw "tandem status --json завершился с кодом $exit"
    }
    return ($raw | ConvertFrom-Json)
}

Write-Host ''
Write-Host 'Tandem install smoke test (read-only, без прав администратора)' -ForegroundColor Cyan
Write-Info "GUI:     $AppDir"
Write-Info "Движок:  $EngineDir"
Write-Info "Данные:  $DataDir"
Write-Host ''

# ---------------------------------------------------------------- files ----
$appExe = Join-Path $AppDir 'TandemApp.exe'
if (Test-Path -LiteralPath $appExe) {
    Write-Ok "TandemApp.exe найден: $appExe"
} else {
    Write-Fail "TandemApp.exe не найден в $AppDir. Установите Tandem (TandemSetup-*.exe) или укажите -AppDir."
    Write-Host ''
    Write-Host ("Итог: {0} OK, {1} WARN, {2} FAIL" -f $script:OkCount, $script:WarnCount, $script:FailCount)
    exit 1
}

$engineExe = Join-Path $EngineDir 'tandem.exe'
if (-not (Test-Path -LiteralPath $engineExe)) {
    Write-Fail "Движок не найден: $engineExe. Запустите TandemApp.exe один раз — он распаковывает движок."
    Write-Host ''
    Write-Host ("Итог: {0} OK, {1} WARN, {2} FAIL" -f $script:OkCount, $script:WarnCount, $script:FailCount)
    exit 1
}
Write-Ok "Движок найден: $engineExe"

# --------------------------------------------------------------- version ----
$expectedVersion = Get-CargoVersion $RepoRoot
$engineVersion = $null
try {
    $engineVersion = Get-EngineVersion $engineExe
} catch {
    Write-Fail "не удалось запустить ``tandem --version``: $($_.Exception.Message)"
}

if (-not $engineVersion) {
    Write-Fail "``tandem --version`` не вернул версию."
} elseif (-not $expectedVersion) {
    Write-Warn "версия движка $engineVersion; Cargo.toml не найден в $RepoRoot — сравнить не с чем (укажите -RepoRoot)."
} elseif ($engineVersion -eq $expectedVersion) {
    Write-Ok "версия движка $engineVersion совпадает с Cargo.toml"
} else {
    Write-Fail "версия движка $engineVersion не совпадает с Cargo.toml ($expectedVersion): установлен старый или чужой билд."
}

# ------------------------------------------------------------------ hash ----
$hashFile = Join-Path $EngineDir 'tandem.sha256'
if (-not (Test-Path -LiteralPath $hashFile)) {
    Write-Warn "нет ${hashFile}: целостность движка не проверить (создаётся TandemApp.exe при распаковке)."
} else {
    $expectedHash = (Get-Content -LiteralPath $hashFile -Raw).Trim().ToLowerInvariant()
    if ($expectedHash -match '^([0-9a-f]{64})') { $expectedHash = $Matches[1] }
    try {
        $actualHash = (Get-FileHash -LiteralPath $engineExe -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actualHash -eq $expectedHash) {
            Write-Ok "SHA-256 движка совпадает с tandem.sha256 ($($actualHash.Substring(0, 12))...)"
        } else {
            Write-Fail "SHA-256 движка $actualHash не совпадает с tandem.sha256 ($expectedHash): файл изменён или повреждён."
        }
    } catch {
        Write-Fail "не удалось посчитать SHA-256 движка: $($_.Exception.Message)"
    }
}

# --------------------------------------------------------------- control ----
$engineProcesses = @(Get-Process -Name 'tandem' -ErrorAction SilentlyContinue)
$guiProcesses = @(Get-Process -Name 'TandemApp' -ErrorAction SilentlyContinue)
if ($guiProcesses.Count -gt 0) {
    Write-Ok "TandemApp запущен (PID $($guiProcesses[0].Id))"
} else {
    Write-Warn 'TandemApp не запущен — это не ошибка установки, но UI сейчас не работает.'
}

if ($engineProcesses.Count -eq 0) {
    Write-Warn 'Движок не запущен: control API и `status --json` не проверены. Запустите Tandem и повторите.'
} else {
    Write-Ok "Движок запущен (PID $($engineProcesses[0].Id))"

    $portFile = Join-Path $DataDir 'control.port'
    $portText = $null
    for ($attempt = 0; $attempt -lt 15 -and -not $portText; $attempt++) {
        if (Test-Path -LiteralPath $portFile) {
            $portText = (Get-Content -LiteralPath $portFile -Raw).Trim()
        } else {
            Start-Sleep -Milliseconds 200
        }
    }

    $controlPort = 0
    $portOk = $false
    if (-not $portText) {
        Write-Fail "нет ${portFile}: движок не опубликовал control API (проверьте права на $DataDir)."
    } elseif (-not [int]::TryParse($portText, [ref]$controlPort) -or $controlPort -le 0 -or $controlPort -gt 65535) {
        Write-Fail "control.port содержит не порт: '$portText'."
    } else {
        $portOk = $true
        Write-Ok "control.port = $controlPort"
    }

    if ($portOk) {
        $tokenFile = Join-Path $DataDir 'daemon.token'
        $token = ''
        if (Test-Path -LiteralPath $tokenFile) {
            $token = (Get-Content -LiteralPath $tokenFile -Raw).Trim()
        }
        if (-not $token) {
            Write-Fail "нет ${tokenFile}: control API отклонит запросы. Укажите верный -DataDir."
        } else {
            try {
                $pong = Invoke-ControlPing -Port $controlPort -Token $token
                if ($pong.ok -eq $true -and $pong.pong -eq $true) {
                    Write-Ok "control API отвечает на ping (порт $controlPort)"
                } else {
                    Write-Fail "control API ответил без ok/pong: $($pong | ConvertTo-Json -Compress)"
                }
            } catch {
                Write-Fail "control API не ответил на ping: $($_.Exception.Message)"
            }

            try {
                $status = Invoke-EngineStatus -Engine $engineExe -Data $DataDir
                if ($status.ok -eq $true) {
                    $state = $status.state
                    Write-Ok "status --json разобран: роль=$($state.role), версия=$($state.version), статус=$($state.status)"
                    if ($state.version -and $expectedVersion -and $state.version -ne $expectedVersion) {
                        Write-Fail "движок сообщает версию $($state.version), ожидалась ${expectedVersion}: перезапустите Tandem после обновления."
                    }
                } else {
                    Write-Fail "status --json вернул ok=false: $($status | ConvertTo-Json -Compress)"
                }
            } catch {
                Write-Fail "status --json не выполнился: $($_.Exception.Message)"
            }
        }
    }
}

# -------------------------------------------------------------- firewall ----
try {
    $rules = @(Get-NetFirewallRule -DisplayName 'Tandem*' -ErrorAction Stop)
    if ($rules.Count -eq 0) {
        Write-Warn 'Правил брандмауэра Tandem* нет: входящие подключения могут блокироваться (scripts\fix-firewall.ps1).'
    } else {
        foreach ($rule in $rules) {
            $profile = [string]$rule.Profile
            $enabled = [string]$rule.Enabled
            $action = [string]$rule.Action
            $direction = [string]$rule.Direction
            Write-Info ("правило: {0} | {1} | {2} | профиль={3} | {4}" -f `
                    $rule.DisplayName, $direction, $action, $profile, $enabled)
        }
        $public = @($rules | Where-Object { ([string]$_.Profile) -match 'Public|Any' })
        if ($public.Count -gt 0) {
            Write-Warn ("{0} правило(й) Tandem* разрешают профиль Public. Порт доступен в публичной сети — " -f $public.Count +
                'закройте Public (scripts\fix-firewall.ps1). Скрипт правила не меняет.')
        } else {
            Write-Ok 'правила Tandem* не открывают профиль Public'
        }
    }
} catch {
    Write-Warn "не удалось прочитать правила брандмауэра: $($_.Exception.Message)"
}

# ---------------------------------------------------------------- summary ----
Write-Host ''
Write-Host ("Итог: {0} OK, {1} WARN, {2} FAIL" -f $script:OkCount, $script:WarnCount, $script:FailCount)
if ($script:FailCount -gt 0) {
    exit 1
}
exit 0
