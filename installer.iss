; ViceRecompile installer — Inno Setup script (maintainer-only).
;
; !!! END USERS: DO NOT COMPILE THIS FILE !!!
; Download the prebuilt installer from the Releases page instead:
;   https://github.com/ViceRecompile/ViceRecompile/releases/latest
; Compiling this .iss requires a staged `release/` folder with built
; binaries (Vice.exe, ViceRecompile.exe, etc.)
; which are build output and not shipped in the git repo.
;
; Maintainer build: run publish.ps1 in the RELEASE folder — it handles
; cargo build + stages the files + runs ISCC for you.
; Manual build: run `cargo build --release` in the launcher, copy the
; backend exes into `release/`, then: ISCC installer.iss
; Output: Output\ViceRecompile-setup.exe

#define AppName        "ViceRecompile"
#define AppVersion     "2.0.0"
#define AppExe         "ViceRecompile.exe"
#define AppPublisher   "ViceRecompile"
#define SourceDir      "release"

[Setup]
AppId={{B7F3E8AA-5C4E-4C9A-9E6B-8F5D7A3F1A2B}
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher={#AppPublisher}
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
OutputBaseFilename=ViceRecompile-setup
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
UninstallDisplayIcon={app}\{#AppExe}
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
; Upgrade safety: on an over-install, close the running launcher first and
; restart it after. AppMutex matches the launcher's single-instance mutex
; (see acquire_single_instance_lock in src/main.rs).
CloseApplications=yes
RestartApplications=yes
AppMutex=Local\ViceRecompile.SingleInstance

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Files]
Source: "{#SourceDir}\ViceRecompile.exe";                DestDir: "{app}"; Flags: ignoreversion
; The single compat backend: vice.exe (our Darner rebrand), renamed.
Source: "{#SourceDir}\Vice.exe";                         DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\ViceRecompile.ico";                DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\README.txt";                       DestDir: "{app}"; Flags: ignoreversion
; Stub DLLs the title imports but the compatibility layer doesn't provide.
; Launcher auto-copies these next to the game exe at launch if they're missing.
Source: "{#SourceDir}\XboxBvhBuilder.dll";               DestDir: "{app}\stubs"; Flags: ignoreversion
Source: "{#SourceDir}\amd_fidelityfx_loader_xbox.dll";   DestDir: "{app}\stubs"; Flags: ignoreversion

[Icons]
; One top-level Start Menu entry and one Desktop shortcut, both pointing at
; the launcher. No Uninstall shortcut (users remove via Settings -> Apps).
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"; IconFilename: "{app}\ViceRecompile.ico"
Name: "{autodesktop}\{#AppName}";  Filename: "{app}\{#AppExe}"; IconFilename: "{app}\ViceRecompile.ico"

[Run]
Filename: "{app}\{#AppExe}"; Description: "Launch {#AppName}"; Flags: nowait postinstall skipifsilent

[InstallDelete]
; Purge the old multi-backend layout (Vice-V1..V4 + V2's sidecar), replaced
; by the single Vice.exe.
Type: files; Name: "{app}\Vice-V*.exe"
Type: files; Name: "{app}\Vice-V*.exe.old_*"
Type: files; Name: "{app}\ViceCore.exe"
Type: files; Name: "{app}\Vice-Diag.exe"
Type: files; Name: "{app}\victory.exe"
; Stale launcher backups publish.ps1 leaves behind when swapping in-place.
Type: files; Name: "{app}\ViceRecompile.exe.old_*"
Type: files; Name: "{app}\ViceRecompile.exe.pending"

[UninstallDelete]
Type: filesandordirs; Name: "{userappdata}\ViceRecompile"
; shortcut: leaves %LOCALAPPDATA%\ViceRecompile\cache untouched so pre-cache
; survives a reinstall; upgrade to delete it too if users complain about size.
