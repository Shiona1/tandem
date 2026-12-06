#Requires -Version 5.1
<#
.SYNOPSIS
    Real OLE drag-and-drop end-to-end test for the Tandem drag bridge.

.DESCRIPTION
    Starts a primary with the real Win32 backend (global hooks, edge OLE drop
    target) and a secondary on the mock platform, pairs them with a one-time
    code, then drives a genuine OLE drag from a small WinForms window
    (scripts/drag-probe/DragProbe.cs) onto the primary's screen-edge drop
    target. Success means:

      1. DoDragDrop returns DROPEFFECT_COPY (effect=1),
      2. drag-probe.txt arrives under the secondary's transfers/ directory,
      3. the primary reports no active drag once the transfer finishes.

    The test runs on the real desktop: it briefly moves the mouse pointer,
    presses and releases the left button, and restores the original cursor
    position when it is done. It is safe to run unattended but should not be
    run while the machine is in active use.

    Windows can show a system-modal firewall prompt for the debug tandem.exe
    the first time it listens. The script cancels that prompt (Escape = Cancel,
    no rule granted) because it blocks synthetic input; if any other system
    dialog has the foreground, the test fails with a clear message instead of
    starting a doomed drag.

    Ports 24970 (network) and 24972/24974 (control) must be free.

.NOTES
    This script deliberately does not skip when the OLE target is missed: it
    prints the primary status observed during the drag, the probe result, and
    both daemons' stderr so a missing DragEnter can be diagnosed.
#>
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$exe = Join-Path $root "target\debug\tandem.exe"
if (-not (Test-Path $exe)) {
    Write-Host "==> building CLI" -ForegroundColor Cyan
    cargo build -q -p tandem-cli
    if ($LASTEXITCODE -ne 0) { throw "cargo build -p tandem-cli failed" }
}

# ---------------------------------------------------------------------------
# Build the OLE drag probe with the in-box .NET Framework compiler.
# ---------------------------------------------------------------------------
$csc = Join-Path $env:WINDIR "Microsoft.NET\Framework64\v4.0.30319\csc.exe"
if (-not (Test-Path $csc)) { throw "csc.exe not found at $csc (need .NET Framework 4.x)" }
$probeSource = Join-Path $PSScriptRoot "drag-probe\DragProbe.cs"
if (-not (Test-Path $probeSource)) { throw "probe source is missing: $probeSource" }
$probeExeDir = Join-Path $root "target\drag-probe"
$probeExe = Join-Path $probeExeDir "DragProbe.exe"
New-Item -ItemType Directory -Force $probeExeDir | Out-Null
$probeStale = -not (Test-Path $probeExe) -or
    ((Get-Item $probeSource).LastWriteTimeUtc -gt (Get-Item $probeExe).LastWriteTimeUtc)
if ($probeStale) {
    Write-Host "==> building drag probe" -ForegroundColor Cyan
    & $csc /nologo /target:exe "/out:$probeExe" $probeSource
    if ($LASTEXITCODE -ne 0) { throw "csc failed to build $probeSource" }
}

# ---------------------------------------------------------------------------
# Cursor save/restore for the script itself (best effort).
# ---------------------------------------------------------------------------
$cursorType = "TandemDragE2E.CursorApi" -as [type]
if ($null -eq $cursorType) {
    try {
        Add-Type -Namespace TandemDragE2E -Name CursorApi -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool GetCursorPos(out POINT p);
[DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
[StructLayout(LayoutKind.Sequential)] public struct POINT { public int X; public int Y; }
'@ -ErrorAction Stop
        $cursorType = "TandemDragE2E.CursorApi" -as [type]
    }
    catch {
        Write-Warning "cursor save/restore is unavailable: $($_.Exception.Message)"
    }
}
$savedCursor = $null
if ($null -ne $cursorType) {
    $point = New-Object TandemDragE2E.CursorApi+POINT
    if ([TandemDragE2E.CursorApi]::GetCursorPos([ref]$point)) {
        $savedCursor = @($point.X, $point.Y)
    }
}

Add-Type -AssemblyName System.Windows.Forms
$virtualScreen = [System.Windows.Forms.SystemInformation]::VirtualScreen

# ---------------------------------------------------------------------------
# Detect and cancel the Windows Firewall prompt that a freshly built debug
# tandem.exe can trigger when it starts listening. The prompt is system-modal:
# it dims the desktop and blocks synthetic mouse input, so the drag probe
# cannot run while it is up. Escape is the dialog's Cancel action: no firewall
# rule is granted and the prompt is simply dismissed.
# ---------------------------------------------------------------------------
$foregroundType = "TandemDragE2E.ForegroundApi" -as [type]
if ($null -eq $foregroundType) {
    try {
        Add-Type -Namespace TandemDragE2E -Name ForegroundApi -MemberDefinition @'
[DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
[DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetClassName(IntPtr h, System.Text.StringBuilder b, int n);
[DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, System.Text.StringBuilder b, int n);
[DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
[DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
'@ -ErrorAction Stop
        $foregroundType = "TandemDragE2E.ForegroundApi" -as [type]
    }
    catch {
        Write-Warning "foreground-window inspection is unavailable: $($_.Exception.Message)"
    }
}

function Get-ForegroundInfo {
    if ($null -eq $foregroundType) { return $null }
    $window = [TandemDragE2E.ForegroundApi]::GetForegroundWindow()
    if ($window -eq [IntPtr]::Zero) { return $null }
    $class = New-Object System.Text.StringBuilder 256
    $title = New-Object System.Text.StringBuilder 512
    [void][TandemDragE2E.ForegroundApi]::GetClassName($window, $class, 256)
    [void][TandemDragE2E.ForegroundApi]::GetWindowText($window, $title, 512)
    $windowPid = 0
    [void][TandemDragE2E.ForegroundApi]::GetWindowThreadProcessId($window, [ref]$windowPid)
    $processName = ""
    $commandLine = ""
    try {
        $info = Get-CimInstance Win32_Process -Filter "ProcessId=$windowPid" -ErrorAction Stop
        $processName = [string]$info.Name
        $commandLine = [string]$info.CommandLine
    }
    catch {
        try { $processName = (Get-Process -Id $windowPid -ErrorAction Stop).ProcessName } catch { }
    }
    return [pscustomobject]@{
        Window = $window
        Class = $class.ToString()
        Title = $title.ToString()
        Pid = $windowPid
        ProcessName = $processName
        CommandLine = $commandLine
    }
}

function Dismiss-FirewallPrompt([int]$Attempts = 4) {
    if ($null -eq $foregroundType) { return $false }
    for ($attempt = 0; $attempt -lt $Attempts; $attempt++) {
        $info = Get-ForegroundInfo
        if ($null -eq $info -or $info.Class -ne "Shell_SystemDialog") { return $false }
        if ($info.ProcessName -ne "PickerHost.exe" -or
            $info.CommandLine -notlike "*FirewallNotificationDialogServer*") {
            Write-Warning "a system dialog is in the foreground (pid $($info.Pid), $($info.ProcessName)); not dismissing it"
            return $false
        }
        Write-Warning "dismissing the Windows Firewall prompt for the debug tandem.exe (Cancel: no rule is granted)"
        [TandemDragE2E.ForegroundApi]::keybd_event(0x1B, 0, 0, [UIntPtr]::Zero)
        Start-Sleep -Milliseconds 60
        [TandemDragE2E.ForegroundApi]::keybd_event(0x1B, 0, 2, [UIntPtr]::Zero)
        Start-Sleep -Milliseconds 900
        $after = Get-ForegroundInfo
        if ($null -eq $after -or $after.Window -ne $info.Window) { return $true }
    }
    return $false
}

# ---------------------------------------------------------------------------
# Ports must be free: never fight a real Tandem instance.
# ---------------------------------------------------------------------------
foreach ($port in @(24970, 24972, 24974)) {
    $listener = $null
    try {
        $listener = New-Object System.Net.Sockets.TcpListener([System.Net.IPAddress]::Loopback, $port)
        $listener.Start()
    }
    catch {
        throw "port $port is already in use; stop the other Tandem instance first"
    }
    finally {
        if ($null -ne $listener) { $listener.Stop() }
    }
}

$work = Join-Path ([System.IO.Path]::GetTempPath()) ("tandem-drag-e2e-" + [guid]::NewGuid().ToString("N"))
$primaryRoot = Join-Path $work "primary"
$secondaryRoot = Join-Path $work "secondary"
New-Item -ItemType Directory -Force $primaryRoot, $secondaryRoot | Out-Null

function Write-Utf8([string]$Path, [string]$Text) {
    [System.IO.File]::WriteAllText($Path, $Text, (New-Object System.Text.UTF8Encoding($false)))
}

$primaryConfig = Join-Path $work "primary.toml"
$secondaryConfig = Join-Path $work "secondary.toml"

Write-Utf8 $primaryConfig @"
config_version = 2
device_name = "DRAG-PRIMARY-E2E"
role = "primary"

[network]
bind = "127.0.0.1"
port = 24970

[control]
port = 24972

[layout]
side = "right"

[discovery]
enabled = false

[files]
enabled = true

[clipboard]
enabled = true
"@

Write-Utf8 $secondaryConfig @"
config_version = 2
device_name = "DRAG-SECONDARY-E2E"
role = "secondary"

[client]
host = "127.0.0.1"
port = 24970

[control]
port = 24974

[discovery]
enabled = false

[files]
enabled = true
"@

$primary = $null
$secondary = $null
$probe = $null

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

function Get-State([string]$Config, [string]$DataDir) {
    try {
        $output = Invoke-Tandem $Config @("status", "--json") $DataDir
    }
    catch {
        return $null
    }
    $text = [string]$output
    $first = $text.IndexOf("{")
    $last = $text.LastIndexOf("}")
    if ($first -lt 0 -or $last -le $first) { return $null }
    try {
        return ($text.Substring($first, $last - $first + 1) | ConvertFrom-Json).state
    }
    catch {
        return $null
    }
}

function Wait-Control([string]$DataDir, [int]$Seconds) {
    $deadline = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $deadline) {
        if (Test-Path (Join-Path $DataDir "control.port")) { return }
        Start-Sleep -Milliseconds 100
    }
    throw "control API did not start in $DataDir"
}

function Show-Tail([string]$Path, [string]$Label) {
    Write-Host "--- $Label ---" -ForegroundColor Yellow
    if (Test-Path $Path) {
        Get-Content $Path -Tail 40 -Encoding UTF8 -ErrorAction SilentlyContinue
    }
    else {
        Write-Host "(missing: $Path)"
    }
}

$observedDrag = $null
$probeText = ""
$probeOutputFile = Join-Path $work "probe.result"

try {
    Write-Host "==> starting primary (real Win32 backend)" -ForegroundColor Cyan
    $env:TANDEM_DATA_DIR = $primaryRoot
    $primary = Start-Process -FilePath $exe `
        -ArgumentList @("--config", $primaryConfig, "serve") `
        -PassThru -NoNewWindow `
        -RedirectStandardOutput (Join-Path $work "primary.out") `
        -RedirectStandardError (Join-Path $work "primary.err")
    Wait-Control $primaryRoot 15
    Start-Sleep -Milliseconds 700
    if (Dismiss-FirewallPrompt) {
        Start-Sleep -Milliseconds 400
        $null = Dismiss-FirewallPrompt
    }

    Write-Host "==> generating pairing code" -ForegroundColor Cyan
    $codeOutput = Invoke-Tandem $primaryConfig @("code") $primaryRoot
    $match = [regex]::Match($codeOutput, "[A-Z2-9]{4}-[A-Z2-9]{4}")
    if (-not $match.Success) { throw "cannot parse pairing code from: $codeOutput" }
    $code = $match.Value

    Write-Host "==> pairing secondary ($code)" -ForegroundColor Cyan
    $fingerprintOutput = Invoke-Tandem $primaryConfig @("fingerprint") $primaryRoot
    $fingerprintMatch = [regex]::Match($fingerprintOutput, "SHA256:[0-9a-fA-F]+")
    if (-not $fingerprintMatch.Success) { throw "cannot parse primary fingerprint: $fingerprintOutput" }
    $fingerprint = $fingerprintMatch.Value
    Invoke-Tandem $secondaryConfig `
        @("pair", "--host", "127.0.0.1", "--port", "24970", "--code", $code, "--fingerprint", $fingerprint) $secondaryRoot | Out-Null

    Write-Host "==> starting secondary (mock)" -ForegroundColor Cyan
    $env:TANDEM_DATA_DIR = $secondaryRoot
    $secondary = Start-Process -FilePath $exe `
        -ArgumentList @("--config", $secondaryConfig, "connect", "--mock") `
        -PassThru -NoNewWindow `
        -RedirectStandardOutput (Join-Path $work "secondary.out") `
        -RedirectStandardError (Join-Path $work "secondary.err")
    Wait-Control $secondaryRoot 15

    Write-Host "==> waiting for the session" -ForegroundColor Cyan
    $deadline = (Get-Date).AddSeconds(20)
    $connected = $false
    $primaryState = $null
    $secondaryState = $null
    while ((Get-Date) -lt $deadline) {
        $primaryState = Get-State $primaryConfig $primaryRoot
        $secondaryState = Get-State $secondaryConfig $secondaryRoot
        if ($null -ne $primaryState -and $null -ne $primaryState.peer -and
            $null -ne $secondaryState -and $null -ne $secondaryState.peer) {
            $connected = $true
            break
        }
        Start-Sleep -Milliseconds 250
    }
    if (-not $connected) { throw "primary and secondary did not establish a session" }

    # Give the primary's input thread a moment to register the OLE edge target
    # after the session handshake.
    Start-Sleep -Milliseconds 500
    $null = Dismiss-FirewallPrompt
    Start-Sleep -Milliseconds 300

    $blocking = Get-ForegroundInfo
    if ($null -ne $blocking -and $blocking.Class -eq "Shell_SystemDialog") {
        throw ("a system-modal dialog is blocking synthetic input: class=$($blocking.Class) " +
            "pid=$($blocking.Pid) process=$($blocking.ProcessName) title='$($blocking.Title)'")
    }

    $desktop = [string]$primaryState.desktop
    $sizeMatch = [regex]::Match($desktop, '^\s*(\d+)\s*[^0-9]+\s*(\d+)\s*$')
    if (-not $sizeMatch.Success) {
        throw "cannot parse the primary desktop size from '$desktop'"
    }
    $width = [int]$sizeMatch.Groups[1].Value
    $height = [int]$sizeMatch.Groups[2].Value

    # `desktop` reports the virtual desktop *size*, not its origin. When the
    # monitors have negative coordinates (a display left of the primary), the
    # right edge is virtualScreen.Right - 1, not width - 1. Both processes run
    # on the same desktop, so the local virtual screen resolves the origin.
    $x = $width - 1
    $y = [int]($height / 2)
    if ($virtualScreen.Width -eq $width -and $virtualScreen.Height -eq $height) {
        $x = $virtualScreen.Right - 1
        $y = $virtualScreen.Top + [int]($height / 2)
    }
    Write-Host "==> primary desktop $desktop, edge target ($x,$y)" -ForegroundColor Cyan

    $payload = Join-Path $work "drag-probe.txt"
    Write-Utf8 $payload "tandem drag probe payload $(Get-Date -Format o)`r`n"

    Write-Host "==> dragging $payload to the right screen edge" -ForegroundColor Cyan
    $probeStdout = Join-Path $work "probe.out"
    $probeStderr = Join-Path $work "probe.err"
    $probe = Start-Process -FilePath $probeExe `
        -ArgumentList @($payload, $x, $y, $probeOutputFile) `
        -PassThru -NoNewWindow `
        -RedirectStandardOutput $probeStdout `
        -RedirectStandardError $probeStderr

    # Observe the primary while the drag is (or should be) in flight. This is
    # the diagnostic that separates "OLE never reached the target" from "the
    # transfer failed later".
    $probeDeadline = (Get-Date).AddSeconds(15)
    $nextCheck = (Get-Date).AddMilliseconds(700)
    $seenPhases = New-Object System.Collections.Generic.List[string]
    while (-not $probe.HasExited -and (Get-Date) -lt $probeDeadline) {
        if ((Get-Date) -ge $nextCheck) {
            $state = Get-State $primaryConfig $primaryRoot
            if ($null -ne $state -and $null -ne $state.drag) {
                $dragJson = $state.drag | ConvertTo-Json -Compress
                if ($null -eq $observedDrag) { $observedDrag = $state.drag }
                if (-not $seenPhases.Contains($dragJson)) { $seenPhases.Add($dragJson) }
            }
            $nextCheck = (Get-Date).AddMilliseconds(250)
        }
        Start-Sleep -Milliseconds 50
    }
    if (-not $probe.HasExited) {
        Write-Host "probe did not exit in 15 s; killing it" -ForegroundColor Yellow
        Stop-Process -Id $probe.Id -Force -ErrorAction SilentlyContinue
    }
    $probe.WaitForExit()
    $probeText = ""
    if (Test-Path $probeOutputFile) { $probeText = Get-Content $probeOutputFile -Raw -Encoding UTF8 }
    Write-Host "--- DragProbe result ---" -ForegroundColor Cyan
    Write-Host $probeText.Trim()

    if ($null -ne $observedDrag) {
        Write-Host "--- drag state observed during the probe ---" -ForegroundColor Cyan
        foreach ($phase in $seenPhases) { Write-Host $phase }
    }
    else {
        Write-Host "--- drag state observed during the probe ---" -ForegroundColor Yellow
        Write-Host "none: the primary never reported DragEntered for this drag"
    }

    # 1. The OLE source must get DROPEFFECT_COPY from the edge target.
    if ($probeText -notmatch "effect=1(\s|$)") {
        if ($probeText -match "effect=-2") {
            throw "the probe refused to start: a system-modal window covered the probe form (see DragProbe output)"
        }
        if ($probeText -match "effect=-1") {
            throw "the OLE drag loop never returned; the drop target did not complete the drag (see DragProbe output)"
        }
        throw "OLE drop target did not return DROPEFFECT_COPY; probe result: $($probeText.Trim())"
    }

    # 2. The file must arrive on the secondary.
    $transfersRoot = Join-Path $secondaryRoot "transfers"
    $deadline = (Get-Date).AddSeconds(10)
    $received = $null
    while ((Get-Date) -lt $deadline) {
        if (Test-Path $transfersRoot) {
            $received = Get-ChildItem -Recurse $transfersRoot -Filter "drag-probe.txt" -File |
                Select-Object -First 1
            if ($null -ne $received) { break }
        }
        Start-Sleep -Milliseconds 250
    }
    if ($null -eq $received) { throw "drag-probe.txt did not arrive under $transfersRoot" }
    Write-Host "==> received: $($received.FullName) ($($received.Length) bytes)" -ForegroundColor Green

    # 3. The primary must clear the drag once the transfer finishes.
    $deadline = (Get-Date).AddSeconds(10)
    $cleared = $false
    while ((Get-Date) -lt $deadline) {
        $state = Get-State $primaryConfig $primaryRoot
        if ($null -ne $state -and $null -eq $state.drag) { $cleared = $true; break }
        Start-Sleep -Milliseconds 250
    }
    if (-not $cleared) { throw "primary still reports an active drag after the transfer, or its status is unavailable" }

    Write-Host "`nDrag E2E passed (OLE target hit, file relayed, drag cleared)." -ForegroundColor Green
}
catch {
    $failure = $_
    Write-Host "`nDrag E2E FAILED: $($failure.Exception.Message)" -ForegroundColor Red
    Write-Host "`n--- primary status ---" -ForegroundColor Yellow
    $statusJson = $null
    try {
        $statusJson = Invoke-Tandem $primaryConfig @("status", "--json") $primaryRoot
        Write-Host $statusJson
    }
    catch {
        Write-Host "(primary status unavailable: $($_.Exception.Message))"
    }
    Write-Host "`n--- primary stdout (tail) ---" -ForegroundColor Yellow
    Show-Tail (Join-Path $work "primary.out") "primary.out"
    Write-Host "`n--- primary stderr (tail) ---" -ForegroundColor Yellow
    Show-Tail (Join-Path $work "primary.err") "primary.err"
    Write-Host "`n--- secondary stdout (tail) ---" -ForegroundColor Yellow
    Show-Tail (Join-Path $work "secondary.out") "secondary.out"
    Write-Host "`n--- secondary stderr (tail) ---" -ForegroundColor Yellow
    Show-Tail (Join-Path $work "secondary.err") "secondary.err"
    Write-Host "`n--- DragProbe stdout ---" -ForegroundColor Yellow
    Show-Tail (Join-Path $work "probe.out") "probe.out"
    Write-Host "`n--- DragProbe stderr ---" -ForegroundColor Yellow
    Show-Tail (Join-Path $work "probe.err") "probe.err"
    if ($probeText.Length -gt 0) {
        Write-Host "`n--- DragProbe result file ---" -ForegroundColor Yellow
        Write-Host $probeText.Trim()
    }
    if ((Test-Path (Join-Path $secondaryRoot "transfers"))) {
        Write-Host "`n--- secondary transfers ---" -ForegroundColor Yellow
        Get-ChildItem -Recurse (Join-Path $secondaryRoot "transfers") -File -ErrorAction SilentlyContinue |
            Select-Object FullName, Length
    }
    throw
}
finally {
    foreach ($process in @($probe, $secondary, $primary)) {
        if ($null -ne $process -and -not $process.HasExited) {
            Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
        }
    }
    if ($null -ne $savedCursor -and $null -ne $cursorType) {
        [TandemDragE2E.CursorApi]::SetCursorPos([int]$savedCursor[0], [int]$savedCursor[1]) | Out-Null
    }
    Start-Sleep -Milliseconds 300
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
