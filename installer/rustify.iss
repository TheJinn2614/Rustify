; The setup file, made with Inno Setup. .github\workflows\release.yml builds it.
; It needs the version, and a folder with everything to install:
;   iscc /DVersion=0.6.0 /DFiles=..\target\setup rustify.iss

#ifndef Version
  #error Pass the version with /DVersion=
#endif
#ifndef Files
  #define Files "..\target\setup"
#endif

[Setup]
; Never change this, or updates would install next to the old version.
AppId={{6E0B3C52-8F0C-4B0E-9D57-2A61F5C7D614}
AppName=Rustify
AppVersion={#Version}
AppPublisher=TheJinn2614
AppPublisherURL=https://github.com/TheJinn2614/rustify
VersionInfoVersion={#Version}
; For this user only, so it needs no admin rights. Same folder as "--install" uses.
PrivilegesRequired=lowest
DefaultDirName={localappdata}\Programs\Rustify
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
MinVersion=10.0
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputBaseFilename=Rustify-Setup
SetupIconFile=..\ui\icon.ico
UninstallDisplayIcon={app}\rustify.exe
UninstallDisplayName=Rustify
WizardStyle=modern
WizardImageFile=side.bmp
WizardSmallImageFile=logo.bmp
Compression=lzma2/max
SolidCompression=yes

[Tasks]
Name: desktop; Description: "Put a shortcut on the desktop"; Flags: unchecked

[Files]
Source: "{#Files}\*"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
; The ID is the one in src\window.rs, which ties the running app to its shortcut.
Name: "{userprograms}\Rustify"; Filename: "{app}\rustify.exe"; Comment: "Music player"; AppUserModelID: "TheJinn2614.Rustify"
Name: "{userdesktop}\Rustify"; Filename: "{app}\rustify.exe"; Comment: "Music player"; AppUserModelID: "TheJinn2614.Rustify"; Tasks: desktop

[Run]
Filename: "{app}\rustify.exe"; Description: "Open Rustify"; Flags: nowait postinstall skipifsilent

[Code]
procedure CurUninstallStepChanged(Step: TUninstallStep);
var
  Data: String;
begin
  Data := ExpandConstant('{localappdata}\Rustify');
  if (Step = usPostUninstall) and DirExists(Data) and not UninstallSilent then
    if MsgBox('Also delete your playlists, likes, covers and settings?' + #13#10 + #13#10 +
      'Your music files are never touched. Choose No if you might install Rustify again.',
      mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
      DelTree(Data, True, True, True);
end;
