#define MyAppName "cam_adb"
#define MyAppVersion "0.1.0"
#define MyAppExeName "cam_adb.exe"

[Setup]
AppId={{8F3B4A7E-9C1D-4E2B-8D6A-5F0E2B7C1A93}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppName}
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\dist_installer
OutputBaseFilename=cam_adb_setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "startup"; Description: "Run at startup"; GroupDescription: "Additional options:"; Flags: unchecked

[InstallDelete]
Type: files; Name: "{app}\UnityCaptureFilter32.dll"
Type: files; Name: "{app}\UnityCaptureFilter64.dll"

[Files]
Source: "..\dist\cam_adb.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\adb.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\AdbWinApi.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\AdbWinUsbApi.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\scrcpy-server"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\CamAdbFilter32.dll"; DestDir: "{app}"; Flags: ignoreversion restartreplace uninsrestartdelete
Source: "..\dist\CamAdbFilter64.dll"; DestDir: "{app}"; Flags: ignoreversion restartreplace uninsrestartdelete
Source: "..\dist\README.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{autoprograms}\Uninstall {#MyAppName}"; Filename: "{uninstallexe}"

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "{#MyAppName}"; ValueData: """{app}\{#MyAppExeName}"""; Flags: uninsdeletevalue; Tasks: startup

[Run]
Filename: "{syswow64}\regsvr32.exe"; Parameters: "/s ""{app}\CamAdbFilter32.dll"""; StatusMsg: "Registering CamAdbFilter32.dll..."; Flags: runhidden waituntilterminated
Filename: "{sys}\regsvr32.exe"; Parameters: "/s ""{app}\CamAdbFilter64.dll"""; StatusMsg: "Registering CamAdbFilter64.dll..."; Flags: runhidden waituntilterminated
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent runasoriginaluser

[UninstallRun]
Filename: "{syswow64}\regsvr32.exe"; Parameters: "/u /s ""{app}\CamAdbFilter32.dll"""; Flags: runhidden waituntilterminated; RunOnceId: "UnregCamAdb32"
Filename: "{sys}\regsvr32.exe"; Parameters: "/u /s ""{app}\CamAdbFilter64.dll"""; Flags: runhidden waituntilterminated; RunOnceId: "UnregCamAdb64"
