; Inno Setup script: one installer for the UA-101 panel, the command-line
; tool and the USB driver binding. Built by .github/workflows/release.yml:
;
;   iscc /DAppVersion=0.2.0 /DSrc=dist\win packaging\windows\ua101.iss
;
; Src holds ua101-panel.exe, ua101.exe, ua101-winusb.exe, README.md and the
; licences.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef Src
  #define Src "dist\win"
#endif

[Setup]
AppId={{6F1D3C2A-8B7E-4E55-9A1F-0A101D5E0001}
AppName=UA-101 Panel
AppVersion={#AppVersion}
AppPublisher=devfrp
AppPublisherURL=https://github.com/devfrp/ua101-rs
AppSupportURL=https://github.com/devfrp/ua101-rs/issues
DefaultDirName={autopf}\UA-101
DefaultGroupName=UA-101
DisableProgramGroupPage=yes
; Installing a device driver needs administrator rights.
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputBaseFilename=ua101-setup-windows-x86_64
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
UninstallDisplayIcon={app}\ua101-panel.exe
LicenseFile={#Src}\LICENSE-MIT

[Files]
Source: "{#Src}\ua101-panel.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\ua101.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\ua101-winusb.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\LICENSE-MIT"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\LICENSE-APACHE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\UA-101 Panel"; Filename: "{app}\ua101-panel.exe"
Name: "{group}\UA-101: install the USB driver"; Filename: "{app}\ua101-winusb.exe"
Name: "{group}\UA-101: remove the USB driver"; Filename: "{app}\ua101-winusb.exe"; Parameters: "--unbind"
Name: "{group}\Uninstall UA-101 Panel"; Filename: "{uninstallexe}"
Name: "{autodesktop}\UA-101 Panel"; Filename: "{app}\ua101-panel.exe"; Tasks: desktopicon

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; Flags: unchecked

[Run]
; Binds Windows' own WinUSB driver to the UA-101 if it is plugged in;
; otherwise it says how to do it later from the Start menu.
Filename: "{app}\ua101-winusb.exe"; Parameters: "--quiet"; StatusMsg: "Installing the USB driver for the UA-101..."; Flags: waituntilterminated
Filename: "{app}\ua101-panel.exe"; Description: "Start the UA-101 Panel"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\ua101-winusb.exe"; Parameters: "--unbind --quiet"; RunOnceId: "UnbindUA101"; Flags: waituntilterminated
