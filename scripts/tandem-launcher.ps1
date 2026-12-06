param(
    [ValidateSet("menu", "serve", "pair", "connect", "status", "doctor", "version")]
    [string]$Action = "menu",
    [string]$HostName,
    [int]$Port = 24800,
    [switch]$Mock
)

$ErrorActionPreference = "Stop"
try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch { }
$root = Split-Path -Parent $PSScriptRoot

$candidates = @(
    (Join-Path $root "tandem.exe"),
    (Join-Path $root "target\release\tandem.exe"),
    (Join-Path $PSScriptRoot "tandem.exe")
)
$exe = $candidates | Where-Object { Test-Path $_ } | Select-Object -First 1

if (-not $exe) {
    Write-Host "Не найден tandem.exe." -ForegroundColor Red
    Write-Host "Соберите проект: cargo build --release -p tandem-cli" -ForegroundColor Yellow
    Read-Host "Нажмите Enter"
    exit 1
}

function Invoke-Tandem([string[]]$Arguments) {
    & $exe @Arguments
    $code = $LASTEXITCODE
    Write-Host ""
    if ($code -ne 0) {
        Write-Host "Команда завершилась с кодом $code." -ForegroundColor Yellow
    }
}

function Get-MockArgs {
    if ($Mock) { return @("--mock") }
    return @()
}

function Start-Primary {
    Write-Host "Запускаю главный ПК (primary)…" -ForegroundColor Cyan
    Write-Host "Оставьте это окно открытым. Ctrl+C — остановить." -ForegroundColor DarkGray
    Write-Host ""
    Invoke-Tandem (@("serve") + (Get-MockArgs))
}

function Connect-Secondary {
    Write-Host "Запускаю второй ПК (secondary)…" -ForegroundColor Cyan
    Write-Host "Если ПК ещё не сопряжён, сначала выберите пункт 2." -ForegroundColor DarkGray
    Write-Host ""
    Invoke-Tandem (@("connect") + (Get-MockArgs))
}

function Pair-Secondary {
    if (-not $HostName) {
        $HostName = Read-Host "IP или имя главного ПК"
    }
    if (-not $HostName) { return }
    $portText = Read-Host "Порт [$Port]"
    if ($portText) { $Port = [int]$portText }
    Write-Host ""
    Write-Host "Сейчас будет показан отпечаток сертификата." -ForegroundColor Yellow
    Write-Host "Сверьте его с выводом 'tandem fingerprint' на главном ПК." -ForegroundColor Yellow
    Write-Host ""
    Invoke-Tandem @("pair", "--host", $HostName, "--port", "$Port")
}

function Show-Status {
    Invoke-Tandem @("status")
}

function Show-Doctor {
    $args = @("doctor")
    if ($Mock) { $args += "--mock" }
    Invoke-Tandem $args
}

switch ($Action) {
    "serve"   { Start-Primary }
    "connect" { Connect-Secondary }
    "pair"    { Pair-Secondary }
    "status"  { Show-Status }
    "doctor"  { Show-Doctor }
    "version" { Invoke-Tandem @("--version") }
    default {
        while ($true) {
            Clear-Host
            Write-Host "  Tandem — два компьютера, один рабочий стол" -ForegroundColor Green
            Write-Host "  ===========================================" -ForegroundColor DarkGray
            Write-Host ""
            Write-Host "  1  Запустить главный ПК (primary)" -ForegroundColor White
            Write-Host "  2  Сопрячь этот ПК с главным (pair)" -ForegroundColor White
            Write-Host "  3  Запустить второй ПК (secondary)" -ForegroundColor White
            Write-Host "  4  Статус" -ForegroundColor White
            Write-Host "  5  Диагностика" -ForegroundColor White
            Write-Host "  0  Выход" -ForegroundColor White
            Write-Host ""
            $choice = Read-Host "Выберите пункт"
            switch ($choice) {
                "1" { Start-Primary; Read-Host "Нажмите Enter" }
                "2" { Pair-Secondary; Read-Host "Нажмите Enter" }
                "3" { Connect-Secondary; Read-Host "Нажмите Enter" }
                "4" { Show-Status; Read-Host "Нажмите Enter" }
                "5" { Show-Doctor; Read-Host "Нажмите Enter" }
                "0" { return }
                default { }
            }
        }
    }
}

