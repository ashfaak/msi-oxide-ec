; Inno Setup 6 script for MSI Oxide EC (msi-oxide-ec).
;
; Build (from the repository root, after `cargo build --release --workspace`):
;   & "C:\Program Files (x86)\Inno Setup 6\ISCC.exe" "/DAppVersion=0.1.0" `
;       "/DSourceDir=..\target\release" "/DOutputDir=..\dist" installer/msi-oxide-ec.iss
;
; Relative SourceDir / OutputDir paths are resolved against this script's folder.
;
; User data in %ProgramData%\msi-oxide-ec (config.toml, state\, logs\, boards\, boards\drafts\)
; is never written or deleted by this installer, so it survives upgrades and
; uninstalls. There is intentionally no [UninstallDelete] entry for it.
;
; AppMutex is intentionally NOT set: the tray's single-instance mutex lives in
; the per-session Local\ namespace, so Setup would not see trays running in other
; sessions anyway. Instead PrepareToInstall / [UninstallRun] ask the tray to quit
; (`msi-ec-tray.exe --quit`) and fall back to `taskkill /F`.

#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif
#ifndef SourceDir
  #define SourceDir "..\target\release"
#endif
#ifndef OutputDir
  #define OutputDir "..\dist"
#endif

[Setup]
AppId={{B5E7D2A1-4F3C-4E9B-8A12-7C9D3F1E5B24}
AppName=MSI Oxide EC
AppVersion={#AppVersion}
AppPublisher=Ashfaak
AppPublisherURL=https://github.com/Ashfaak/msi-oxide-ec
AppSupportURL=https://github.com/Ashfaak/msi-oxide-ec/issues
DefaultDirName={autopf}\msi-oxide-ec
DefaultGroupName=MSI Oxide EC
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=admin
OutputDir={#OutputDir}
OutputBaseFilename=msi-oxide-ec-{#AppVersion}-x64-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ChangesEnvironment=yes
UninstallDisplayIcon={app}\msi-ec-tray.exe
; Keep the Apps & Features name stable across versions (matches the winget
; AppsAndFeaturesEntries DisplayName); Inno's default would append the version.
UninstallDisplayName=MSI Oxide EC

[Tasks]
Name: "startup"; Description: "Start Oxide EC tray minimized when Windows starts"
Name: "addtopath"; Description: "Add msi-ec CLI to the system PATH"

[Files]
Source: "{#SourceDir}\msi-ec-daemon.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\msi-ec.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\msi-ec-tray.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\boards\*.toml"; DestDir: "{app}\boards"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE-MIT"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE-APACHE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\Oxide EC"; Filename: "{app}\msi-ec-tray.exe"
Name: "{group}\Uninstall Oxide EC"; Filename: "{uninstallexe}"

[Run]
; Register (or update in place) the LocalSystem service + SCM recovery actions.
Filename: "{app}\msi-ec-daemon.exe"; Parameters: "install"; StatusMsg: "Registering the msi-oxide-ec service..."; Flags: runhidden waituntilterminated
Filename: "{sys}\sc.exe"; Parameters: "start msi-oxide-ec"; StatusMsg: "Starting the msi-oxide-ec service..."; Flags: runhidden waituntilterminated
; Writes HKCU\...\Run\OxideEC for the user who launched Setup (not the elevated admin).
Filename: "{app}\msi-ec-tray.exe"; Parameters: "--enable-startup"; Tasks: startup; Flags: runasoriginaluser runhidden waituntilterminated
Filename: "{app}\msi-ec-tray.exe"; Parameters: "--minimized"; Description: "Start Oxide EC tray"; Flags: runasoriginaluser nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\msi-ec-tray.exe"; Parameters: "--quit"; RunOnceId: "QuitTray"; Flags: runasoriginaluser runhidden waituntilterminated
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM msi-ec-tray.exe"; RunOnceId: "KillTray"; Flags: runhidden waituntilterminated
Filename: "{app}\msi-ec-daemon.exe"; Parameters: "uninstall"; RunOnceId: "UninstallService"; Flags: runhidden waituntilterminated
; Runs after the service is gone so nothing races it: reverts any active
; top-up, removes state.json and hands the fan back to firmware Auto (safe
; no-op when the daemon was running in Standby Mode).
Filename: "{app}\msi-ec-daemon.exe"; Parameters: "reset-ec"; RunOnceId: "ResetEc"; Flags: runhidden waituntilterminated

[Code]
const
  ServiceName = 'msi-oxide-ec';
  TrayExeName = 'msi-ec-tray.exe';
  DaemonExeName = 'msi-ec-daemon.exe';
  EnvironmentKey = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';
  RunKey = 'Software\Microsoft\Windows\CurrentVersion\Run';
  RunValueName = 'OxideEC';
  ErrorServiceDoesNotExist = 1060;
  ServiceStopTimeoutMs = 15000;

{ ---------------------------------------------------------------------------
  Process / service helpers
  --------------------------------------------------------------------------- }

procedure StopTray();
var
  TrayPath: String;
  ResultCode: Integer;
begin
  TrayPath := ExpandConstant('{app}\' + TrayExeName);
  if FileExists(TrayPath) then
  begin
    { --quit signals the running tray and waits up to 1.5 s for it to exit.
      Run it as the original user so it sees that user's session objects. }
    ExecAsOriginalUser(TrayPath, '--quit', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  end;
  { Catch trays in other sessions / older builds without --quit. }
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM ' + TrayExeName, '',
    SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

{ True when the service is STOPPED or not installed at all. }
function IsServiceStopped(): Boolean;
var
  TmpFile: String;
  Output: AnsiString;
  ResultCode: Integer;
begin
  Result := False;
  TmpFile := ExpandConstant('{tmp}\sc-query.txt');
  DeleteFile(TmpFile);
  { cmd /C strips the outer quote pair, leaving: "sc.exe" query name > "file" }
  if not Exec(ExpandConstant('{cmd}'),
    '/C ""' + ExpandConstant('{sys}\sc.exe') + '" query ' + ServiceName +
    ' > "' + TmpFile + '""', '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
    Exit;
  if ResultCode = ErrorServiceDoesNotExist then
  begin
    Result := True;
    Exit;
  end;
  if LoadStringFromFile(TmpFile, Output) then
    Result := Pos('STOPPED', String(Output)) > 0;
end;

procedure StopDaemon();
var
  ResultCode: Integer;
  ElapsedMs: Integer;
begin
  if IsServiceStopped() then
    Exit;

  Exec(ExpandConstant('{sys}\sc.exe'), 'stop ' + ServiceName, '',
    SW_HIDE, ewWaitUntilTerminated, ResultCode);

  ElapsedMs := 0;
  while ElapsedMs < ServiceStopTimeoutMs do
  begin
    if IsServiceStopped() then
      Exit;
    Sleep(500);
    ElapsedMs := ElapsedMs + 500;
  end;

  Log('Service did not stop within 15 s; force-killing ' + DaemonExeName);
  { A forced kill counts as a crash, so clear SCM recovery first or it would
    restart the old binary 5 s later and re-lock it. `msi-ec-daemon install`
    in [Run] re-applies the recovery actions afterwards. }
  Exec(ExpandConstant('{sys}\sc.exe'), 'failure ' + ServiceName + ' reset= 0 actions= ""', '',
    SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM ' + DaemonExeName, '',
    SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(1000);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopTray();
  StopDaemon();
  Result := '';
end;

{ ---------------------------------------------------------------------------
  System PATH helpers (HKLM, REG_EXPAND_SZ preserved, no duplicates)
  --------------------------------------------------------------------------- }

function NormalizePathEntry(const S: String): String;
begin
  Result := Trim(S);
  { Strip surrounding quotes and any trailing backslashes before comparing. }
  if (Length(Result) >= 2) and (Result[1] = '"') and (Result[Length(Result)] = '"') then
    Result := Copy(Result, 2, Length(Result) - 2);
  while (Length(Result) > 3) and (Result[Length(Result)] = '\') do
    Delete(Result, Length(Result), 1);
  Result := Uppercase(Result);
end;

function PathContainsDir(const PathValue, Dir: String): Boolean;
var
  Rest, Entry, Target: String;
  P: Integer;
begin
  Result := False;
  Target := NormalizePathEntry(Dir);
  Rest := PathValue + ';';
  while Rest <> '' do
  begin
    P := Pos(';', Rest);
    Entry := Copy(Rest, 1, P - 1);
    Delete(Rest, 1, P);
    if NormalizePathEntry(Entry) = Target then
    begin
      Result := True;
      Exit;
    end;
  end;
end;

procedure AddDirToSystemPath(const Dir: String);
var
  PathValue: String;
begin
  if not RegQueryStringValue(HKEY_LOCAL_MACHINE, EnvironmentKey, 'Path', PathValue) then
  begin
    { Never create/overwrite PATH from scratch if it could not be read. }
    Log('Could not read system PATH; not adding ' + Dir);
    Exit;
  end;
  if PathContainsDir(PathValue, Dir) then
    Exit;
  if (PathValue <> '') and (PathValue[Length(PathValue)] <> ';') then
    PathValue := PathValue + ';';
  PathValue := PathValue + Dir;
  if not RegWriteExpandStringValue(HKEY_LOCAL_MACHINE, EnvironmentKey, 'Path', PathValue) then
    Log('Failed to update system PATH');
end;

procedure RemoveDirFromSystemPath(const Dir: String);
var
  PathValue, Rest, Entry, NewValue, Target: String;
  P: Integer;
  Found: Boolean;
begin
  if not RegQueryStringValue(HKEY_LOCAL_MACHINE, EnvironmentKey, 'Path', PathValue) then
    Exit;
  Target := NormalizePathEntry(Dir);
  Found := False;
  NewValue := '';
  Rest := PathValue + ';';
  while Rest <> '' do
  begin
    P := Pos(';', Rest);
    Entry := Copy(Rest, 1, P - 1);
    Delete(Rest, 1, P);
    if NormalizePathEntry(Entry) = Target then
      Found := True
    else if Entry <> '' then
    begin
      if NewValue <> '' then
        NewValue := NewValue + ';';
      NewValue := NewValue + Entry;
    end;
  end;
  { Only rewrite PATH when our entry was actually present. }
  if Found then
    if not RegWriteExpandStringValue(HKEY_LOCAL_MACHINE, EnvironmentKey, 'Path', NewValue) then
      Log('Failed to update system PATH');
end;

{ ---------------------------------------------------------------------------
  Install / uninstall steps
  --------------------------------------------------------------------------- }

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
  begin
    if WizardIsTaskSelected('addtopath') then
      AddDirToSystemPath(ExpandConstant('{app}'))
    else
      { Upgrade with the task now unticked: drop a previously added entry. }
      RemoveDirFromSystemPath(ExpandConstant('{app}'));
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
  begin
    { Best effort: only reaches the HKCU of the account running the
      uninstaller. A stale entry elsewhere is harmless once the exe is gone. }
    RegDeleteValue(HKEY_CURRENT_USER, RunKey, RunValueName);
  end
  else if CurUninstallStep = usPostUninstall then
  begin
    RemoveDirFromSystemPath(ExpandConstant('{app}'));
  end;
end;
