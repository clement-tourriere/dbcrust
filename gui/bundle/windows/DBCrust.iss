; Inno Setup script for DBCrust (per-user install, no admin required).
; Built by gui/bundle/windows/bundle.ps1:
;   ISCC.exe /DMyAppVersion=1.0.0 /DMyBinary=C:\path\to\dbcrust-gui.exe /OC:\out DBCrust.iss

#ifndef MyAppVersion
  #define MyAppVersion "0.0.0"
#endif
#ifndef MyBinary
  #define MyBinary "..\..\target\x86_64-pc-windows-msvc\gui-release\dbcrust-gui.exe"
#endif

[Setup]
; Fixed GUID — never change after release, or upgrades will install side-by-side.
AppId={{8F6D5A92-4E3B-4A1E-9B7A-3C2D1E0F8A7B}
AppName=DBCrust
AppVersion={#MyAppVersion}
AppVerName=DBCrust {#MyAppVersion}
AppPublisher=DBCrust Authors
AppPublisherURL=https://clement-tourriere.github.io/dbcrust/
AppSupportURL=https://github.com/clement-tourriere/dbcrust/issues
AppUpdatesURL=https://github.com/clement-tourriere/dbcrust/releases
; Not "DBCrust": the CLI installer uses %LOCALAPPDATA%\Programs\dbcrust, the same
; folder on Windows, and its dbcrust.exe the same file name as our DBCrust.exe.
DefaultDirName={autopf}\DBCrust Desktop
DefaultGroupName=DBCrust
AllowNoIcons=yes
LicenseFile=..\..\..\LICENSE
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputBaseFilename=DBCrust-windows-x86_64-setup
SetupIconFile=..\..\assets\brand\dbcrust.ico
UninstallDisplayIcon={app}\DBCrust.exe
UninstallDisplayName=DBCrust
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
CloseApplicationsFilter=DBCrust.exe

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#MyBinary}"; DestDir: "{app}"; DestName: "DBCrust.exe"; Flags: ignoreversion
Source: "..\..\..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\DBCrust"; Filename: "{app}\DBCrust.exe"; AppUserModelID: "dev.dbcrust.DBCrust"
Name: "{autodesktop}\DBCrust"; Filename: "{app}\DBCrust.exe"; Tasks: desktopicon; AppUserModelID: "dev.dbcrust.DBCrust"

[Run]
Filename: "{app}\DBCrust.exe"; Description: "{cm:LaunchProgram,DBCrust}"; Flags: nowait postinstall skipifsilent
