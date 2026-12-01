; ViceRecompile installer — Inno Setup script (maintainer-only).
;
; !!! END USERS: DO NOT COMPILE THIS FILE !!!
; Download the prebuilt installer from the Releases page instead:
;   https://github.com/ViceRecompile/ViceRecompile/releases/latest
; Compiling this .iss requires a staged `release/` folder with built
; binaries (Vice-V1/V2/V3.exe, ViceCore.exe, ViceRecompile.exe, etc.)
; which are build output and not shipped in the git repo.
;
; Maintainer build: run publish.ps1 in the RELEASE folder — it handles
; cargo build + stages the files + runs ISCC for you.
; Manual build: run `cargo build --release` in the launcher, copy the
; backend exes into `release/`, then: ISCC installer.iss
; Output: Output\ViceRecompile-setup.exe

#define AppName        "ViceRecompile"
#define AppVersion     "1.3.0"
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
; Four compat backends, selectable from the launcher's Backend dropdown.
Source: "{#SourceDir}\Vice-V1.exe";                      DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\Vice-V2.exe";                      DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\Vice-V3.exe";                      DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\Vice-V4.exe";                      DestDir: "{app}"; Flags: ignoreversion
; V2 engine sidecar (--victory-exe arg).
Source: "{#SourceDir}\ViceCore.exe";                     DestDir: "{app}"; Flags: ignoreversion
; Vice-Diag.exe: Vice built with --features diagnostics, enables the real
; code paths behind the diag format-log switch + other diag-only switches. The
; launcher auto-swaps to this binary when rtv_format_log is on; costs ~5-10%
; fps while in use. Shipped so the detector that catches the banding Known
; Problem (and other diag-gated bugs) actually runs.
Source: "{#SourceDir}\Vice-Diag.exe";                    DestDir: "{app}"; Flags: ignoreversion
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
; Purge pre-v1.0.1 stale backends from users upgrading from v1.0.0:
; single Vice.exe layout (replaced by Vice-V<N>.exe). Keeps the install
; dir tidy and stops the launcher's legacy fallback from picking an
; obsolete exe. (V4 returned in v1.3.0 as Foxhound — no longer purged.)
Type: files; Name: "{app}\Vice.exe"
Type: files; Name: "{app}\victory.exe"
; Stale launcher backups publish.ps1 leaves behind when swapping in-place.
Type: files; Name: "{app}\ViceRecompile.exe.old_*"
Type: files; Name: "{app}\ViceRecompile.exe.pending"

[UninstallDelete]
Type: filesandordirs; Name: "{userappdata}\ViceRecompile"
; shortcut: leaves %LOCALAPPDATA%\ViceRecompile\cache untouched so pre-cache
; survives a reinstall; upgrade to delete it too if users complain about size.
