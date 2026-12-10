# ViceRecompile

## Just want to play?

**Download the installer from the Releases page:**
https://github.com/ViceRecompile/ViceRecompile/releases/latest

Run `ViceRecompile-setup.exe` and follow the prompts. That's it.
Do **not** download this source and try to compile the installer
yourself — the `.iss` file needs built backend binaries that aren't
in git. If you see an Inno Setup error like `Source file ... Vice-V1.exe
does not exist`, you downloaded the wrong thing. Grab the setup.

---

# Launcher Source (maintainers)

The Rust launcher that wraps the Vice compatibility layer. Builds into
`ViceRecompile.exe` plus the Inno Setup installer.

## Build requirements

- Rust 1.98+ (install via https://rustup.rs)
- Visual Studio Build Tools with the "Desktop development with C++" workload
- Inno Setup 6 (https://jrsoftware.org/isinfo.php) for packaging the installer
- A pre-built `Vice.exe` compatibility layer binary (from a Vice fork of your
  choice — the launcher does not include it)

## Build the launcher binary

```
cargo build --release
```

Output lands at `target/release/ViceRecompile.exe`.

## Build the installer

1. Drop these files into `release/` next to the project root:
   - `ViceRecompile.exe` from `target/release/`
   - `Vice.exe` from your compatibility-layer build
   - `ViceRecompile.ico` (same icon that lives in the project root)
   - `README.txt` (end-user readme — anything you want)
   - `XboxBvhBuilder.dll` and `amd_fidelityfx_loader_xbox.dll` from `shims/*/`
2. Run Inno Setup:
   ```
   ISCC installer.iss
   ```
3. Output lands at `Output/ViceRecompile-setup.exe`.

## Project layout

- `src/main.rs` — the whole launcher: config, IPC, pre-cache orchestration,
  Vice process spawn, auto-update, tray integration
- `gui/index.html` — the inline UI (CSS and JS embedded in one HTML file)
- `shims/` — minimal stub DLLs the title imports but the compatibility layer
  does not provide; the launcher auto-copies these next to the game exe
- `installer.iss` — Inno Setup script
- `.cargo/config.toml` — build config. Empty by default. Add your own
  `--remap-path-prefix` rustflags here if you want to strip dev-machine
  paths from embedded panic messages.
- `Cargo.toml` + `Cargo.lock` — Rust package manifest and dep lock

## How it works

On launch the user points Settings at their copy of the game's executable and
asset folder. The Play button spawns `Vice.exe` with a set of environment
variables tuned for the detected GPU and RAM tier, after a preflight that:

- Backs up and patches the game executable using a byte-signature scanner
  that identifies each patch site by its surrounding instructions
- Deploys stub DLLs the game imports if the game folder is missing them
- Optionally activates the Windows High Performance power plan and disables
  Game Mode for the session

Pre-cache runs the compatibility layer in headless modes to translate every
shader and build every pipeline ahead of time, so the first play session
has fewer compile stutters.

## License

Source is released as-is for review. No warranty. The compatibility layer
and game assets are the responsibility of the user.
