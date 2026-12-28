; Inno Setup 6 script. Build the app first, then compile this:
;   cargo build --release
;   iscc installer\openclipstore.iss
; To package an .exe from another folder, add /DExeDir=<absolute path>.

#define Name "OpenClipStore"
#define Exe "openclipstore.exe"
#ifndef ExeDir
  #define ExeDir "..\target\release"
#endif
; The version comes from Cargo.toml, by way of the .exe.
#define Version GetStringFileInfo(AddBackslash(ExeDir) + Exe, "ProductVersion")
#if Version == ""
  #error The .exe is missing or has no version. Run "cargo build --release" first.
#endif

[Setup]
; Identifies the app to Windows. Never change it, or updates install twice.
AppId={{6E0B6C0B-6C0A-4B0F-9C57-3D1B7C0E5A42}
AppName={#Name}
AppVersion={#Version}
AppPublisher=flashfennec22
VersionInfoVersion={#Version}
; Installs for the current user, so it needs no administrator rights.
PrivilegesRequired=lowest
DefaultDirName={autopf}\{#Name}
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\{#Exe}
WizardStyle=modern
SolidCompression=yes
OutputDir=..\target\installer
OutputBaseFilename={#Name}-{#Version}-setup

[Tasks]
Name: desktopicon; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#AddBackslash(ExeDir)}{#Exe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "..\THIRD-PARTY-LICENSES.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#Name}"; Filename: "{app}\{#Exe}"
Name: "{autodesktop}\{#Name}"; Filename: "{app}\{#Exe}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#Exe}"; Description: "{cm:LaunchProgram,{#Name}}"; Flags: nowait postinstall skipifsilent

[Code]
{ Windows doesn't allow opening a running program for writing. }
function AppIsRunning: Boolean;
var
  Path: String;
begin
  Path := ExpandConstant('{app}\{#Exe}');
  Result := False;
  if FileExists(Path) then
    try
      TFileStream.Create(Path, fmOpenReadWrite).Free;
    except
      Result := True;
    end;
end;

function InitializeUninstall: Boolean;
begin
  Result := True;
  while Result and AppIsRunning do
    Result := SuppressibleMsgBox('{#Name} is still running. Close it, then choose Retry.',
      mbError, MB_RETRYCANCEL, IDCANCEL) = IDRETRY;
end;

{ Stored items are kept unless the user asks, and always in silent mode. }
procedure CurUninstallStepChanged(Step: TUninstallStep);
var
  Data: String;
begin
  Data := ExpandConstant('{localappdata}\{#Name}');
  if (Step <> usPostUninstall) or not DirExists(Data) then
    Exit;
  if UninstallSilent then
    Exit;
  if SuppressibleMsgBox('Do you also want to permanently delete everything stored in {#Name}?'
    + #13#10#13#10 + 'Choose No to keep it for a later installation.',
    mbConfirmation, MB_YESNO or MB_DEFBUTTON2, IDNO) = IDYES then
  begin
    DelTree(Data + '\clip', True, True, True);
    DelTree(Data + '\store.*', False, True, False);
    DeleteFile(Data + '\lock');
    RemoveDir(Data);
  end;
end;
