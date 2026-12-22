; Inno Setup script for rtmp-relay-setup.exe
;
; Installs rtmp-relay.exe to Program Files, keeps settings in C:\ProgramData\RTMP Relay, and installs + starts the
; "RTMP Relay" Windows service (auto-start). Adds an uninstaller to Apps & features.
;
; Build (done by GitHub Actions):  ISCC.exe /DAppVersion=0.0.20 windows\installer.iss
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
VersionInfoVersion={#AppVersion}
AppPublisher=meowserkat
DefaultDirName={autopf}\RTMP Relay
DefaultGroupName=RTMP Relay
; One question (the admin password), then it installs. /DIR= still works for another folder.
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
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
; Off, because the log would contain /ADMINPASSWORD=. Add /LOG=file to a command line to get one.
SetupLogging=no
CloseApplications=no

[Files]
Source: "..\target\release\rtmp-relay.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\ADVANCED.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\CHANGELOG.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\config.example.toml"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\RTMP Relay admin panel"; Filename: "{code:AdminUrl}"
Name: "{group}\RTMP Relay settings folder"; Filename: "{commonappdata}\RTMP Relay"
Name: "{group}\RTMP Relay README"; Filename: "{app}\README.md"
Name: "{group}\Uninstall RTMP Relay"; Filename: "{uninstallexe}"

[Run]
Filename: "{code:AdminUrl}"; Description: "Open the admin panel now (the browser warns once: choose Advanced, then Continue)"; Flags: postinstall shellexec nowait skipifsilent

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

{ Text between double quotes on a config.toml line like: admin_bind = "0.0.0.0:8091" }
function Quoted(Line: String): String;
var
  P: Integer;
begin
  Result := '';
  P := Pos('"', Line);
  if P = 0 then
    Exit;
  Result := Copy(Line, P + 1, Length(Line));
  P := Pos('"', Result);
  Result := Copy(Result, 1, P - 1);
end;

{ Address of the admin panel on this computer, following the settings kept from an earlier version. }
function AdminUrl(Param: String): String;
var
  Lines: TArrayOfString;
  I, P: Integer;
  Line, Bind, Host, Port, Scheme: String;
begin
  Scheme := 'https';
  Host := '127.0.0.1';
  Port := '8091';
  if LoadStringsFromFile(ConfigFile, Lines) then
    for I := 0 to GetArrayLength(Lines) - 1 do
    begin
      Line := Trim(Lines[I]);
      if Pos('admin_bind', Line) = 1 then
      begin
        Bind := Quoted(Line);
        P := Length(Bind);
        while (P > 0) and (Bind[P] <> ':') do
          P := P - 1;
        if P > 1 then
        begin
          Port := Copy(Bind, P + 1, Length(Bind));
          if (Copy(Bind, 1, P - 1) <> '0.0.0.0') and (Copy(Bind, 1, P - 1) <> '[::]') then
            Host := Copy(Bind, 1, P - 1);
        end;
      end
      else if (Pos('https', Line) = 1) and (Pos('false', Line) > 0) then
        Scheme := 'http';
    end;
  Result := Scheme + '://' + Host + ':' + Port + '/';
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
    'You will sign in with the user name "admin" and this password. Use at least 8 characters and write it down.');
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

procedure Icacls(Params: String);
var
  Code: Integer;
begin
  if not Exec(ExpandConstant('{sys}\icacls.exe'), Params, '', SW_HIDE, ewWaitUntilTerminated, Code) then
    Code := -1;
  Log('icacls ' + Params + ' -> ' + IntToStr(Code));
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Pw, LogFile: String;
  Code: Integer;
  Output: AnsiString;
  Lines: TArrayOfString;
begin
  if CurStep <> ssPostInstall then
    Exit;

  ForceDirectories(DataDir);
  { Settings folder: only Administrators, SYSTEM and the service account (Local Service) may access it,
    because config.toml holds stream keys and the viewer password.
    Any Windows user may create folders in ProgramData, so take it over first, and on a first install drop
    whatever permissions it already had. }
  Icacls('"' + DataDir + '" /setowner *S-1-5-32-544 /T /L /C /Q');
  if not FileExists(ConfigFile) then
    Icacls('"' + DataDir + '" /reset /Q');
  Icacls('"' + DataDir + '" /inheritance:r /grant:r *S-1-5-32-544:(OI)(CI)F *S-1-5-18:(OI)(CI)F *S-1-5-19:(OI)(CI)M /Q');
  { What is already inside inherits from the folder. Don't use /T on the line above instead: (OI)(CI) only works on
    folders, and would leave the files of an earlier version with no permissions at all. }
  Icacls('"' + DataDir + '\*" /reset /T /L /C /Q');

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
