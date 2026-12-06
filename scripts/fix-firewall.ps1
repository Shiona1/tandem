#Requires -RunAsAdministrator
<#
.SYNOPSIS
    Allow the installed Tandem engine through Windows Firewall.

.DESCRIPTION
    Windows creates "Block" rules when the firewall prompt is dismissed or
    cancelled. Block rules win over allow rules, so Tandem cannot listen on
    TCP 24800 or answer LAN discovery on UDP 24801.

    This script removes Tandem block rules that target the installed engine and
    creates explicit allow rules for it. The rules are limited to the Private
    profile on purpose: Tandem is a LAN tool, and an allow rule for Public would
    expose the port on untrusted networks (hotel, cafe, airport) where a paired
    peer could also drop files without asking.

    Run from an elevated PowerShell:
        powershell -ExecutionPolicy Bypass -File .\scripts\fix-firewall.ps1
#>
$ErrorActionPreference = "Continue"

$engine = Join-Path $env:LOCALAPPDATA "Tandem\bin\tandem.exe"
if (-not (Test-Path $engine)) {
    Write-Output "Tandem engine not found: $engine"
    exit 1
}

Write-Output "engine=$engine"

$blocked = @(Get-NetFirewallRule -Direction Inbound -Action Block -ErrorAction SilentlyContinue |
    ForEach-Object {
        $rule = $_
        $app = $rule | Get-NetFirewallApplicationFilter -ErrorAction SilentlyContinue
        if ($null -eq $app -or [string]::IsNullOrEmpty($app.Program)) { return }
        if (-not $app.Program.Equals($engine, [StringComparison]::OrdinalIgnoreCase)) { return }
        $rule
    })
foreach ($rule in $blocked) {
    Write-Output "remove_block=$($rule.DisplayName) [$($rule.Name)]"
    Remove-NetFirewallRule -Name $rule.Name -ErrorAction SilentlyContinue
}

# Allow rules created by the old installer cover the Public profile. Remove
# them for this engine before recreating the Private-only pair; otherwise the
# old public exposure survives the upgrade.
$public = @(Get-NetFirewallRule -Direction Inbound -Action Allow -ErrorAction SilentlyContinue |
    ForEach-Object {
        $rule = $_
        $app = $rule | Get-NetFirewallApplicationFilter -ErrorAction SilentlyContinue
        if ($null -eq $app -or [string]::IsNullOrEmpty($app.Program)) { return }
        if (-not $app.Program.Equals($engine, [StringComparison]::OrdinalIgnoreCase)) { return }
        if ($rule.Profile.ToString() -match 'Public') { $rule }
    })
foreach ($rule in $public) {
    Write-Output "remove_public=$($rule.DisplayName) [$($rule.Name)]"
    Remove-NetFirewallRule -Name $rule.Name -ErrorAction SilentlyContinue
}

# Older releases and the GUI's fallback copies (tandem-<hash>.exe) left allow
# rules behind. They keep stale Public permissions alive, so drop every inbound
# rule that points at a Tandem engine file other than the current one.
$engineDir = Split-Path -Parent $engine
$stale = @(Get-NetFirewallRule -Direction Inbound -ErrorAction SilentlyContinue |
    ForEach-Object {
        $rule = $_
        $app = $rule | Get-NetFirewallApplicationFilter -ErrorAction SilentlyContinue
        if ($null -eq $app -or [string]::IsNullOrEmpty($app.Program)) { return }
        if (-not $app.Program.StartsWith($engineDir + '\', [StringComparison]::OrdinalIgnoreCase)) { return }
        if (-not (Split-Path -Leaf $app.Program).StartsWith('tandem', [StringComparison]::OrdinalIgnoreCase)) { return }
        if ($app.Program.Equals($engine, [StringComparison]::OrdinalIgnoreCase)) { return }
        $rule
    })
foreach ($rule in $stale) {
    Write-Output "remove_stale=$($rule.DisplayName) [$($rule.Name)]"
    Remove-NetFirewallRule -Name $rule.Name -ErrorAction SilentlyContinue
}

$failed = 0
foreach ($spec in @(
    @{ Name = 'Tandem TCP 24800'; Protocol = 'TCP'; Port = 24800 },
    @{ Name = 'Tandem UDP 24801'; Protocol = 'UDP'; Port = 24801 }
)) {
    Get-NetFirewallRule -DisplayName $spec.Name -ErrorAction SilentlyContinue |
        Remove-NetFirewallRule -ErrorAction SilentlyContinue
    try {
        New-NetFirewallRule `
            -DisplayName $spec.Name `
            -Direction Inbound `
            -Action Allow `
            -Protocol $spec.Protocol `
            -LocalPort $spec.Port `
            -Program $engine `
            -Profile Private `
            -Enabled True -ErrorAction Stop | Out-Null
        Write-Output "allow=$($spec.Name) profile=Private"
    } catch {
        Write-Output "error=$($spec.Name): $($_.Exception.Message)"
        $failed++
    }
}

Write-Output "--- remaining tandem rules ---"
Get-NetFirewallRule -DisplayName 'Tandem *' -ErrorAction SilentlyContinue |
    Select-Object DisplayName, Enabled, Direction, Action, Profile |
    Format-Table -AutoSize | Out-String | Write-Output

if ($failed -gt 0) {
    Write-Output "failed=$failed"
    exit 1
}
exit 0
