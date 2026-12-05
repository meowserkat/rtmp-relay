; Inno Setup script for rtmp-relay-setup.exe
;
; Installs rtmp-relay.exe to Program Files, keeps settings in C:\ProgramData\RTMP Relay, and installs + starts the
; "RTMP Relay" Windows service (auto-start). Adds an uninstaller to Apps & features.
;
; Build (done by GitHub Actions):  ISCC.exe /DAppVersion=0.0.19 windows\installer.iss
; Silent install:   rtmp-relay-setup.exe /VERYSILENT /SUPPRESSMSGBOXES /ADMINPASSWORD=your-password
;                   (/ADMINPASSWORD is required for a first silent install; upgrades keep the existing settings)
; Silent uninstall: "C:\Program Files\RTMP Relay\unins000.exe" /VERYSILENT /SUPPRESSMSGBOXES   (settings are kept)

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif

[Setup]
AppId={{8F3B5C2A-6D41-4E8B-9B7A-2C5E1F0A9D34}
AppName=RTMP Relay
AppVersion={#AppVersion}
AppVerName=RTMP Relay {#AppVersion}
AppPublisher=meowserkat
DefaultDirName={autopf}\RTMP Relay
DefaultGroupName=RTMP Relay
DisableProgramGroupPage=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir=..\target\installer
OutputBaseFilename=rtmp-relay-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
UninstallDisplayName=RTMP Relay
UninstallDisplayIcon={app}\rtmp-relay.exe
SetupLogging=yes
CloseApplications=no

[Files]
Source: "..\target\release\rtmp-relay.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\CHANGELOG.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\config.example.toml"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\RTMP Relay settings folder"; Filename: "{commonappdata}\RTMP Relay"
Name: "{group}\RTMP Relay README"; Filename: "{app}\README.md"
Name: "{group}\Uninstall RTMP Relay"; Filename: "{uninstallexe}"

[Run]
Filename: "https://127.0.0.1:8091/"; Description: "Open the admin panel (your browser will warn about the self-signed certificate once)"; Flags: postinstall shellexec nowait skipifsilent unchecked

[Code]
var
  PwPage: TInputQueryWizardPage;

function DataDir: String;
begin
  Result := ExpandConstant('{commonappdata}\RTMP Relay');
end;

function ConfigFile: String;
begin
  Result := DataDir + '\config.toml';
end;

function PasswordParam: String;
begin
  Result := ExpandConstant('{param:ADMINPASSWORD|}');
end;

{ Run rtmp-relay.exe with stdin from NUL (so it never waits for Enter) and its output saved to LogFile. }
function RunRelay(Params, LogFile: String): Integer;
var
  Code: Integer;
begin
  if not Exec(ExpandConstant('{cmd}'),
      '/C ""' + ExpandConstant('{app}\rtmp-relay.exe') + '" ' + Params + ' <NUL >"' + LogFile + '" 2>&1"',
      '', SW_HIDE, ewWaitUntilTerminated, Code) then
    Code := -1;
  Result := Code;
end;

function TomlEscape(S: String): String;
begin
  StringChangeEx(S, '\', '\\', True);
  StringChangeEx(S, '"', '\"', True);
  Result := S;
end;

function InitializeSetup: Boolean;
begin
  Result := True;
  if WizardSilent and (not FileExists(ConfigFile)) and (Length(PasswordParam) < 8) then
  begin
    Log('First install in silent mode needs /ADMINPASSWORD= with at least 8 characters.');
    SuppressibleMsgBox('A first install in silent mode needs /ADMINPASSWORD=<password> (at least 8 characters).', mbError, MB_OK, IDOK);
    Result := False;
  end;
end;

procedure InitializeWizard;
begin
  PwPage := CreateInputQueryPage(wpSelectDir,
    'Admin password',
    'Choose the password for the RTMP Relay admin panel.',
    'The admin user name is "admin". Use at least 8 characters; you can change it later in the admin panel''s Settings menu.');
  PwPage.Add('Password:', True);
  PwPage.Add('Confirm password:', True);
  { /ADMINPASSWORD= fills the page (used by silent installs). }
  PwPage.Values[0] := PasswordParam;
  PwPage.Values[1] := PasswordParam;
end;

function ShouldSkipPage(PageID: Integer): Boolean;
begin
  { Upgrades keep the existing settings and password. }
  Result := (PageID = PwPage.ID) and FileExists(ConfigFile);
end;

function NextButtonClick(CurPageID: Integer): Boolean;
begin
  Result := True;
  { Silent installs are validated in InitializeSetup; Inno still calls this for each page then. }
  if WizardSilent then
    Exit;
  if CurPageID = PwPage.ID then
  begin
    if Length(PwPage.Values[0]) < 8 then
    begin
      MsgBox('The password must be at least 8 characters.', mbError, MB_OK);
      Result := False;
    end
    else if PwPage.Values[0] <> PwPage.Values[1] then
    begin
      MsgBox('The passwords do not match.', mbError, MB_OK);
      Result := False;
    end;
  end;
end;

{ Upgrade: remove the old service (settings are kept) so the program file can be replaced. }
function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  if FileExists(ExpandConstant('{app}\rtmp-relay.exe')) then
    RunRelay('uninstall', ExpandConstant('{tmp}\rtmp-relay-upgrade.log'));
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Pw, LogFile: String;
  Code, Ignored: Integer;
  Output: AnsiString;
  Lines: TArrayOfString;
begin
  if CurStep <> ssPostInstall then
    Exit;

  ForceDirectories(DataDir);
  { Settings folder: only Administrators, SYSTEM and the service account (Local Service) may access it,
    because config.toml holds stream keys and the viewer password. }
  Exec(ExpandConstant('{sys}\icacls.exe'),
    '"' + DataDir + '" /inheritance:r /grant:r *S-1-5-32-544:(OI)(CI)F *S-1-5-18:(OI)(CI)F *S-1-5-19:(OI)(CI)M /T /Q',
    '', SW_HIDE, ewWaitUntilTerminated, Ignored);

  { New install: write the chosen password; rtmp-relay replaces it with a hash on first start. }
  if not FileExists(ConfigFile) then
  begin
    Pw := PasswordParam;
    if Pw = '' then
      Pw := PwPage.Values[0];
    if Pw <> '' then
    begin
      SetArrayLength(Lines, 1);
      Lines[0] := 'admin_password = "' + TomlEscape(Pw) + '"';
      SaveStringsToUTF8File(ConfigFile, Lines, False);
    end;
  end;

  LogFile := DataDir + '\install.log';
  Code := RunRelay('install "' + ConfigFile + '"', LogFile);
  Log('rtmp-relay install exit code: ' + IntToStr(Code));
  if (Code = 0) and LoadStringFromFile(LogFile, Output) then
    Log('rtmp-relay install output: ' + String(Output));
  if Code <> 0 then
  begin
    if not LoadStringFromFile(LogFile, Output) then
      Output := '(no output)';
    Log('rtmp-relay install output: ' + String(Output));
    SuppressibleMsgBox('The RTMP Relay service could not be installed or started:' + #13#10#13#10 + String(Output) + #13#10 +
      'Details: ' + LogFile, mbError, MB_OK, IDOK);
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
    RunRelay('uninstall', ExpandConstant('{tmp}\rtmp-relay-uninstall.log'));
  if (CurUninstallStep = usPostUninstall) and DirExists(DataDir) and (not UninstallSilent) then
    if MsgBox('Also delete the RTMP Relay settings, stream keys, certificate and logs?' + #13#10#13#10 + DataDir + #13#10#13#10 +
        'Choose No to keep them for a later reinstall.', mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
      DelTree(DataDir, True, True, True);
end;
