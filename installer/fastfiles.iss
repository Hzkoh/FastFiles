; Started by scripts/release.ps1, which passes Version and Exe.
#ifndef Version
  #error Run scripts/release.ps1 instead
#endif

[Setup]
AppId={{6E0C4B7A-52D3-4F0B-9B1E-7C1D3A8F2E54}
AppName=FastFiles
AppVersion={#Version}
AppVerName=FastFiles {#Version}
AppPublisher=Hzkoh
AppPublisherURL=https://github.com/Hzkoh/FastFiles
VersionInfoVersion=1.0.0
; For the current user only, so no administrator rights are needed.
PrivilegesRequired=lowest
DefaultDirName={autopf}\FastFiles
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
SetupIconFile=..\assets\fastfiles_bolt.ico
UninstallDisplayIcon={app}\fastfiles.exe
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
OutputDir=..\dist
OutputBaseFilename=FastFiles-{#Version}-windows-x64-setup

[Tasks]
Name: desktopicon; Description: "{cm:CreateDesktopIcon}"; Flags: unchecked

[Files]
Source: "{#Exe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "..\THIRD-PARTY-LICENSES.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\FastFiles"; Filename: "{app}\fastfiles.exe"
Name: "{autodesktop}\FastFiles"; Filename: "{app}\fastfiles.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\fastfiles.exe"; Description: "{cm:LaunchProgram,FastFiles}"; Flags: nowait postinstall skipifsilent
