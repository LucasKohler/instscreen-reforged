; instScreen Windows installer (Inno Setup 6+).
; Per-user, non-administrative install; the executable is distributed unsigned.
; Registers instscreen:// for the current user in HKCU and bundles the MIT notice.

#ifndef AppVersion
  #define AppVersion "0.10.1"
#endif

[Setup]
AppId={{5E7C2B2E-7D0F-4A63-9C0B-9F0B6F5C2A11}
AppName=instScreen
AppVersion={#AppVersion}
AppVerName=instScreen {#AppVersion}
AppPublisher=instScreen
DefaultDirName={localappdata}\Programs\instScreen
DefaultGroupName=instScreen
DisableProgramGroupPage=yes
DisableDirPage=no
PrivilegesRequired=lowest
ChangesAssociations=yes
CloseApplications=yes
RestartApplications=no
LicenseFile=..\..\LICENSE
OutputDir=..\..\dist
OutputBaseFilename=instscreen-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64
ArchitecturesInstallIn64BitMode=x64
UninstallDisplayIcon={app}\instscreen.exe

[Languages]
Name: "brazilianportuguese"; MessagesFile: "compiler:Languages\BrazilianPortuguese.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\..\target\release\instscreen.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\instScreen"; Filename: "{app}\instscreen.exe"
Name: "{userdesktop}\instScreen"; Filename: "{app}\instscreen.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\instscreen.exe"; Description: "{cm:LaunchProgram,instScreen}"; Flags: nowait postinstall skipifsilent

[Registry]
Root: HKCU; Subkey: "Software\Classes\instscreen"; ValueType: string; ValueName: ""; ValueData: "URL:instScreen Protocol"
Root: HKCU; Subkey: "Software\Classes\instscreen"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\instscreen\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: """{app}\instscreen.exe"",0"
Root: HKCU; Subkey: "Software\Classes\instscreen\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\instscreen.exe"" ""%1"""

[Code]
function InstalledProtocolCommand: String;
begin
  Result := '"' + ExpandConstant('{app}\instscreen.exe') + '" "%1"';
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  RegisteredCommand: String;
begin
  if CurUninstallStep = usUninstall then
  begin
    if RegQueryStringValue(HKCU, 'Software\Classes\instscreen\shell\open\command', '', RegisteredCommand) and
       (CompareText(RegisteredCommand, InstalledProtocolCommand) = 0) then
      RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\instscreen');
  end;
end;
