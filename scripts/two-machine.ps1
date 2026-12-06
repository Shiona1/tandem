#Requires -Version 5.1
<#
.SYNOPSIS
    Prints the two-machine acceptance checklist.
#>
$lines = @(
    "Tandem — two-machine acceptance checklist",
    "",
    "Preparation",
    "  [ ] Both PCs on the same subnet, Private network profile",
    "  [ ] Windows Firewall allows tandem.exe (TCP 24800)",
    "  [ ] No other KVM running (Synergy, Deskflow, PowerToys MWB)",
    "",
    "Pairing and connection",
    "  [ ] primary: tandem serve, code visible",
    "  [ ] secondary: tandem pair --host <ip>, fingerprint matches",
    "  [ ] secondary: tandem connect, status shows the peer",
    "",
    "Input",
    "  [ ] Cursor crosses the configured edge instantly",
    "  [ ] Motion is 1:1, no acceleration or drift",
    "  [ ] Return edge brings the cursor back",
    "  [ ] Shift/Ctrl/Alt do not stick after switching",
    "  [ ] ScrollLock releases capture",
    "  [ ] Numpad Enter, arrows, right Ctrl/Alt behave correctly",
    "",
    "Clipboard and files",
    "  [ ] Text copy/paste works both ways, no loop",
    "  [ ] 512 KB text is transferred",
    "  [ ] tandem send of a folder preserves structure",
    "  [ ] Input stays smooth during a 100 MB transfer",
    "",
    "Resilience",
    "  [ ] Unplug network during drag: input released within 6 s",
    "  [ ] Sleep/wake the secondary: reconnect under 15 s",
    "  [ ] Restart primary: secondary reconnects with the same token",
    "",
    "Limits (expected)",
    "  [ ] UAC prompt does not receive input",
    "  [ ] Elevated app does not receive input (UIPI)",
    "  [ ] Lock screen does not receive input",
    "",
    "Record: date, OS builds, DPI scaling, network type, latency (Tandem window)."
)
$lines | ForEach-Object { Write-Host $_ }
