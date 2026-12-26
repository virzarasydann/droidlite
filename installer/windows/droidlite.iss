#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif

#define AppName "DroidLite"
#define AppPublisher "virzarasydann"
#define AppURL "https://github.com/virzarasydann/droidlite"
#define AppExeName "droidlite.exe"

[Setup]
AppId={{8F6D7C3E-2B51-4A9E-9F14-7D2C6E8B4A10}}
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}/issues
AppUpdatesURL={#AppURL}/releases
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ChangesEnvironment=yes
OutputDir=output
OutputBaseFilename=DroidLite-Setup-{#AppVersion}-x64
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
UninstallDisplayIcon={app}\{#AppExeName}

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "addtopath"; Description: "Add DroidLite to PATH (for CLI usage)"; GroupDescription: "Additional tasks:"

[Files]
Source: "..\..\app\target\x86_64-pc-windows-msvc\release\{#AppExeName}"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExeName}"
Name: "{group}\Uninstall {#AppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(AppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[Code]
procedure GetEnvKey(var RootKey: Integer; var SubKey: String);
begin
  if IsAdminInstallMode then
  begin
    RootKey := HKEY_LOCAL_MACHINE;
    SubKey := 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';
  end
  else
  begin
    RootKey := HKEY_CURRENT_USER;
    SubKey := 'Environment';
  end;
end;

procedure AddToPath(DirPath: String);
var
  RootKey: Integer;
  SubKey, Paths: String;
begin
  GetEnvKey(RootKey, SubKey);
  if not RegQueryStringValue(RootKey, SubKey, 'Path', Paths) then
    Paths := '';
  if Pos(';' + Uppercase(DirPath) + ';', ';' + Uppercase(Paths) + ';') = 0 then
  begin
    if (Length(Paths) > 0) and (Paths[Length(Paths)] <> ';') then
      Paths := Paths + ';';
    Paths := Paths + DirPath;
    RegWriteExpandStringValue(RootKey, SubKey, 'Path', Paths);
  end;
end;

procedure RemoveFromPath(DirPath: String);
var
  RootKey: Integer;
  SubKey, Paths, UpperPaths, UpperTarget, NewPaths: String;
  P: Integer;
begin
  GetEnvKey(RootKey, SubKey);
  if not RegQueryStringValue(RootKey, SubKey, 'Path', Paths) then
    Exit;
  UpperPaths := ';' + Uppercase(Paths) + ';';
  UpperTarget := ';' + Uppercase(DirPath) + ';';
  P := Pos(UpperTarget, UpperPaths);
  if P = 0 then
    Exit;
  NewPaths := Copy(Paths, 1, P - 1) + Copy(Paths, P + Length(DirPath) + 1, MaxInt);
  while (Length(NewPaths) > 0) and (NewPaths[1] = ';') do
    Delete(NewPaths, 1, 1);
  while (Length(NewPaths) > 0) and (NewPaths[Length(NewPaths)] = ';') do
    Delete(NewPaths, Length(NewPaths), 1);
  StringChangeEx(NewPaths, ';;', ';', True);
  RegWriteExpandStringValue(RootKey, SubKey, 'Path', NewPaths);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('addtopath') then
    AddToPath(ExpandConstant('{app}'));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
    RemoveFromPath(ExpandConstant('{app}'));
end;
