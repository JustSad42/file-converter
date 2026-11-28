; File Converter installer (Inno Setup 6). Built by build.ps1, which passes /DAppVersion=x.y.z
; Installs per user (no admin prompt) to %LOCALAPPDATA%\Programs\File Converter.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef SourceDir
  #define SourceDir "dist\FileConverter"
#endif
#define AppName "File Converter"
#define AppExe "FileConverter.exe"

[Setup]
AppId={{8F3C2A51-6B7E-4E2D-9C1A-FC0A2B7D5E11}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppName}
AppComments=Convert and compress images, videos and audio
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
DisableDirPage=auto
PrivilegesRequired=lowest
OutputDir=dist
OutputBaseFilename=FileConverter-Setup-{#AppVersion}
SetupIconFile=assets\icon.ico
WizardImageFile=assets\wizard-side.bmp,assets\wizard-side@2x.bmp
WizardSmallImageFile=assets\wizard-small.bmp,assets\wizard-small@2x.bmp
WizardStyle=modern
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
Compression=lzma2/ultra64
SolidCompression=yes
LZMAUseSeparateProcess=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Windows 10 1809 or newer (Windows' HEIF/PDF components the app uses)
MinVersion=10.0.17763
AppMutex=FileConverterAppMutex
CloseApplications=yes
RestartApplications=no
VersionInfoVersion={#AppVersion}
VersionInfoProductName={#AppName}
VersionInfoDescription={#AppName} Setup

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Messages]
WelcomeLabel2=This will install [name/ver] on your computer.%n%nConvert and compress images, videos and audio: drag files in, pick a format, done. Videos are converted without losing quality.%n%nNo administrator rights are needed.
FinishedLabel=[name] is installed. Find it in the Start menu, or right-click any image, video or audio file and choose Show more options → File Converter.

[Tasks]
Name: "contextmenu"; Description: "Add File Converter to the Explorer right-click menu"; GroupDescription: "Extras:"
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "Extras:"; Flags: unchecked

[Files]
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[InstallDelete]
; clean out files from an older version before copying the new one
Type: filesandordirs; Name: "{app}\_internal"

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"; Comment: "Convert and compress images, videos and audio"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExe}"; Parameters: "--register"; Flags: runhidden; Tasks: contextmenu; StatusMsg: "Adding the right-click menu..."
Filename: "{app}\{#AppExe}"; Parameters: "--unregister"; Flags: runhidden; Tasks: not contextmenu
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent
; after an in-app update (installer started with /RELAUNCH=1), start the new version again
Filename: "{app}\{#AppExe}"; Flags: nowait runasoriginaluser; Check: ShouldRelaunch

[UninstallRun]
Filename: "{app}\{#AppExe}"; Parameters: "--unregister"; Flags: runhidden; RunOnceId: "Unregister"

[Registry]
; remove "start with Windows" (set from the app's settings) when uninstalling
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "FileConverter"; Flags: uninsdeletevalue dontcreatekey
; the notification name/icon and the fileconverter: link the app registers for its notification buttons
Root: HKCU; Subkey: "Software\Classes\AppUserModelId\JustSad42.FileConverter"; Flags: uninsdeletekey dontcreatekey
Root: HKCU; Subkey: "Software\Classes\fileconverter"; Flags: uninsdeletekey dontcreatekey

[UninstallDelete]
; FFmpeg that the app downloaded on first use. Settings in %APPDATA%\FileConverter are kept.
Type: filesandordirs; Name: "{localappdata}\FileConverter\ffmpeg"
Type: filesandordirs; Name: "{localappdata}\FileConverter\jxl"

[Code]
function ShouldRelaunch: Boolean;
begin
  Result := ExpandConstant('{param:RELAUNCH|0}') = '1';
end;
