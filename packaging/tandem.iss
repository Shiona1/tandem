#define MyAppName "Tandem"
#define MyAppVersion "0.3.1"
#define MyAppPublisher "Tandem Contributors"
#define MyAppExeName "TandemApp.exe"

[Setup]
AppId={{7D4E2B1A-9C3F-4A6E-8B2D-5F1C0A9E7D31}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={localappdata}\Programs\Tandem
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
OutputDir=..\dist
OutputBaseFilename=TandemSetup-{#MyAppVersion}
SetupIconFile=..\gui\Tandem.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
LicenseFile=..\LICENSE
AppMutex=TandemApp.SingleInstance
CloseApplications=yes
CloseApplicationsFilter=TandemApp.exe
RestartApplications=no

[Languages]
Name: "russian"; MessagesFile: "compiler:Languages\Russian.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Создать ярлык на рабочем столе"; GroupDescription: "Ярлыки:"; Flags: checkedonce
Name: "startup"; Description: "Запускать Tandem при входе в Windows"; GroupDescription: "Автозапуск:"; Flags: unchecked

[Files]
Source: "..\target\gui\TandemApp.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\config.example.toml"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\scripts\fix-firewall.ps1"; DestDir: "{app}\scripts"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Comment: "Открыть Tandem"
Name: "{group}\{#MyAppName} — главный ПК"; Filename: "{app}\{#MyAppExeName}"; Parameters: "--primary"; Comment: "Запустить как главный компьютер"
Name: "{group}\{#MyAppName} — второй ПК"; Filename: "{app}\{#MyAppExeName}"; Parameters: "--secondary"; Comment: "Подключиться к главному компьютеру"
Name: "{group}\Удалить {#MyAppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "Tandem"; ValueData: """{app}\{#MyAppExeName}"" --hidden"; Flags: uninsdeletevalue; Tasks: startup

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "Запустить Tandem"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
Type: filesandordirs; Name: "{localappdata}\Tandem\bin"

[Code]
{ A PowerShell single-quoted literal. Usernames can contain an apostrophe, and
  the app directory is user-selectable, so quote instead of concatenating. }
function PsQuote(Value: String): String;
var
  Escaped: String;
begin
  Escaped := Value;
  StringChangeEx(Escaped, '''', '''''', True);
  Result := '''' + Escaped + '''';
end;

{ The engine is not installed into the application directory: the GUI unpacks it to
  %LOCALAPPDATA%\Tandem\bin so firewall rules survive upgrades. An update over
  a running engine would leave the old binary adopted by the new GUI, so stop
  only our own processes, matched by path. A foreign tandem.exe is never
  touched. The installer runs per-user and cannot call the control API (it has
  no token), so Stop-Process is the only available path. After the stop request
  the helper waits up to 5 s for the processes to disappear and reports the
  result through its exit code: 0 means nothing is left. }
procedure StopInstalledEngines(WarnUser: Boolean);
var
  ResultCode: Integer;
  Command: String;
begin
  Command :=
    '-NoProfile -ExecutionPolicy Bypass -Command "' +
    '$base=[Environment]::GetFolderPath(''LocalApplicationData''); ' +
    '$roots=@($base+''\Tandem\bin\'', $base+''\Programs\Tandem\'', ' +
    PsQuote(ExpandConstant('{app}') + '\') + '); ' +
    'function Ours($p) { if (-not $p) { return $false }; foreach ($r in $roots) { ' +
    'if ($p.StartsWith($r, [System.StringComparison]::OrdinalIgnoreCase)) { return $true } }; ' +
    'return $false }; ' +
    'Get-Process -Name tandem,tandemapp -ErrorAction SilentlyContinue | ForEach-Object { ' +
    '$p=$_.Path; if (Ours $p) { Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue } }; ' +
    '$deadline=(Get-Date).AddSeconds(5); ' +
    'do { $left=@(Get-Process -Name tandem,tandemapp -ErrorAction SilentlyContinue | ForEach-Object { ' +
    '$p=$_.Path; if (Ours $p) { $_.Id } }); ' +
    'if ($left.Count -eq 0) { exit 0 }; Start-Sleep -Milliseconds 250 } while ((Get-Date) -lt $deadline); ' +
    'exit 1"';
  Log('Tandem: stopping our GUI and engine processes in the install roots');
  if not Exec('powershell.exe', Command, '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
  begin
    Log('Tandem: could not start the engine stop helper');
    if WarnUser then
      SuppressibleMsgBox('Не удалось запустить остановку движка Tandem. ' +
        'Если он ещё работает, завершите tandem.exe вручную перед удалением.',
        mbError, MB_OK, IDOK);
  end
  else if ResultCode <> 0 then
  begin
    Log('Tandem: engine processes were still running 5 s after the stop request');
    if WarnUser then
      SuppressibleMsgBox('Движок Tandem не завершился за 5 секунд. ' +
        'Завершите tandem.exe вручную, чтобы удаление прошло полностью.',
        mbError, MB_OK, IDOK);
  end
  else
    Log('Tandem: engine stop confirmed, no Tandem process is left');
end;

{ Rules created by the GUI are named "Tandem TCP 24800" and "Tandem UDP 24801"
  and are bound to the engine path. Only those exact names are removed: a
  foreign Block rule with "tandem" in its name is left alone. The elevated
  helper re-reads the rules after removal and exits non-zero if any survived,
  so the uninstaller never claims a deletion that did not happen. }
procedure RemoveFirewallRules();
var
  ResultCode: Integer;
  Command: String;
begin
  Command :=
    '-NoProfile -ExecutionPolicy Bypass -Command "' +
    '$names=@(''Tandem TCP 24800'',''Tandem UDP 24801''); ' +
    '$rules=@(Get-NetFirewallRule -ErrorAction SilentlyContinue | ' +
    'Where-Object { $names -contains $_.DisplayName }); ' +
    'if ($rules.Count -eq 0) { exit 0 }; ' +
    '$rules | Remove-NetFirewallRule -ErrorAction SilentlyContinue; ' +
    '$left=@(Get-NetFirewallRule -ErrorAction SilentlyContinue | ' +
    'Where-Object { $names -contains $_.DisplayName }); ' +
    'if ($left.Count -eq 0) { exit 0 }; exit 1"';
  if not ShellExec('runas', 'powershell.exe', Command, '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
  begin
    Log('Tandem: firewall cleanup was cancelled; the rules were left in place');
    SuppressibleMsgBox('Правила брандмауэра Tandem не удалены: запрос администратора отменён ' +
      'или недоступен. Они останутся в системе. При необходимости удалите правила вручную: ' +
      '"Tandem TCP 24800" и "Tandem UDP 24801".', mbInformation, MB_OK, IDOK);
  end
  else if ResultCode <> 0 then
  begin
    Log('Tandem: firewall cleanup finished with code ' + IntToStr(ResultCode) + '; rules may remain');
    SuppressibleMsgBox('Правила брандмауэра Tandem не удалены. ' +
      'Удалите правила вручную: "Tandem TCP 24800" и "Tandem UDP 24801".',
      mbInformation, MB_OK, IDOK);
  end
  else
    Log('Tandem: firewall rules removed');
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopInstalledEngines(False);
  Result := '';
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
  begin
    StopInstalledEngines(True);
    RemoveFirewallRules();
  end;
end;
