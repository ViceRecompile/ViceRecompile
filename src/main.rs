// GTA VI launcher — single-window wry app. Framework layer:
//   - Config: JSON in %APPDATA%\ViceRecompile\config.json; game exe + shims dir.
//   - Status: live state snapshot (exe exists, size, shims found/missing) sent to the UI.
//   - Launch: spawns the exe with shims dir prepended to PATH so LoadLibrary
//     finds our shim DLLs ahead of anything else. One-way fire-and-forget for now.
//   - IPC: JS -> Rust posts {cmd, arg}; Rust -> JS calls window.on<Event>(...) via
//     evaluate_script dispatched from the event loop.

#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

mod ai;

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
#[cfg(windows)]
static JOB: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
/// GitHub repo the launcher checks for updates (and that ships with the
/// installer). Empty string = auto-update disabled unless the user fills in
/// a repo in Settings. Set this to your Discord-hosted release repo before
/// building the public installer.
const DEFAULT_UPDATE_REPO: &str = "ViceRecompile/ViceRecompile";
/// Fallback repo used when the primary returns no usable release (deleted,
/// DMCA'd, rate-limited, offline).
const FALLBACK_UPDATE_REPO: &str = "ViceRecompile/ViceRecompileBackup";
/// PID of the running game process (0 when nothing is playing). Set by
/// launch_game after spawn, cleared by its wait thread; read by the "stopGame"
/// IPC handler.
/// Builds a Vice switch name: `bcenv!("X")` is `VICE_X`.
macro_rules! bcenv { ($s:literal) => { concat!("VICE_", $s) }; }

static GAME_PID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Set to true by the "stopGame" IPC; reader threads drop line-forwarding
/// events so a mis-behaving child (victory keeps writing after window close)
/// cannot flood the UI after Stop.
static STOP_FLAG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// PID of the external PowerShell tail window that shows live play log.
/// Spawned by launch_game, killed by stopGame + exit watcher.
static TAIL_PID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static PLAY_LOG_PATH: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Total installed system RAM in GB, probed once via Windows API. 0 on failure.
#[cfg(windows)]
fn ram_gb() -> u64 {
    static R: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *R.get_or_init(|| {
        extern "system" {
            fn GetPhysicallyInstalledSystemMemory(total_kb: *mut u64) -> i32;
        }
        let mut kb: u64 = 0;
        unsafe {
            if GetPhysicallyInstalledSystemMemory(&mut kb) != 0 {
                return kb / (1024 * 1024);
            }
        }
        0
    })
}
#[cfg(not(windows))]
fn ram_gb() -> u64 { 0 }

/// Identify the user's weakest subsystem so launch envs can lean away from it.
/// Returns "ram" | "cpu" | "gpu" | "balanced". Each is scored against a
/// reference ceiling (48 GB RAM, 16 cores, 16 GB VRAM — a mid-high rig);
/// the lowest score is the bottleneck.
/// Whether Windows Hardware-Accelerated GPU Scheduling is on. Reads the
/// `HKLM\SYSTEM\CurrentControlSet\Control\GraphicsDrivers\HwSchMode`
/// value: 2 = on, 1 = off, anything else = unknown. HAGS off adds
/// measurable CPU overhead on DX12 games like this one; off is a common
/// cause of the "~25 fps" ceiling on otherwise-capable rigs because
/// Vice's GPU submit thread spends time in kernel scheduler calls per
/// frame instead of the driver batching them.
/// `Command::new(name)` with CREATE_NO_WINDOW set on Windows so console
/// shell-outs from Status refresh (every 15 s) don't flash cmd windows.
#[cfg(windows)]
fn silent_cmd(name: &str) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new(name);
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    cmd
}
#[cfg(not(windows))]
fn silent_cmd(name: &str) -> std::process::Command { std::process::Command::new(name) }

#[cfg(windows)]
fn hags_enabled() -> Option<bool> {
    static R: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    *R.get_or_init(|| {
        let out = silent_cmd("reg")
            .args([
                "query",
                r"HKLM\SYSTEM\CurrentControlSet\Control\GraphicsDrivers",
                "/v",
                "HwSchMode",
            ])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        // Typical line: "    HwSchMode    REG_DWORD    0x2"
        let line = text.lines().find(|l| l.contains("HwSchMode"))?;
        let hex = line.split_whitespace().last()?;
        let val = hex.strip_prefix("0x").and_then(|h| u32::from_str_radix(h, 16).ok())?;
        Some(val == 2)
    })
}
#[cfg(not(windows))]
fn hags_enabled() -> Option<bool> { None }

/// Vice.exe --version output (e.g. "vice 0.1.0"). Empty when Vice
/// isn't runnable from the configured path. Probed once per process.
fn vice_version(vice_exe: &str) -> String {
    static R: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    R.get_or_init(|| {
        if vice_exe.is_empty() { return String::new(); }
        silent_cmd(vice_exe) // plain Command flashed a console window in release builds
            .arg("--version")
            .output()
            .ok()
            .and_then(|o| if o.status.success() { Some(o) } else { None })
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    }).clone()
}

/// Windows build number via `RtlGetVersion`. Users on < 22631 (Win 11
/// 23H2) have limited DirectStorage support; 26100+ (24H2) gets the
/// full feature set Vice's Native backend wants. Logged per-session so
/// support reports include the OS build.
#[cfg(windows)]
fn windows_build() -> Option<u32> {
    #[repr(C)]
    struct OsVersionInfo {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        csd: [u16; 128],
        sp_major: u16,
        sp_minor: u16,
        suite_mask: u16,
        product_type: u8,
        reserved: u8,
    }
    extern "system" {
        fn RtlGetVersion(info: *mut OsVersionInfo) -> i32;
    }
    let mut v = OsVersionInfo {
        size: std::mem::size_of::<OsVersionInfo>() as u32,
        major: 0, minor: 0, build: 0, platform: 0,
        csd: [0; 128], sp_major: 0, sp_minor: 0,
        suite_mask: 0, product_type: 0, reserved: 0,
    };
    // SAFETY: valid buffer with size set per Windows SDK.
    let s = unsafe { RtlGetVersion(&mut v) };
    if s == 0 { Some(v.build) } else { None }
}
#[cfg(not(windows))]
fn windows_build() -> Option<u32> { None }

/// Available physical RAM in GB right now. Vice + the title together
/// want 12-16 GB resident; users with <8 GB free will swap heavily and
/// see hitches even on a strong CPU/GPU. Probes `GlobalMemoryStatusEx`.
#[cfg(windows)]
fn free_ram_gb() -> Option<u64> {
    #[repr(C)]
    struct MemStatus {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page: u64,
        avail_page: u64,
        total_virt: u64,
        avail_virt: u64,
        avail_extended: u64,
    }
    extern "system" {
        fn GlobalMemoryStatusEx(buf: *mut MemStatus) -> i32;
    }
    let mut m = MemStatus {
        length: std::mem::size_of::<MemStatus>() as u32,
        memory_load: 0, total_phys: 0, avail_phys: 0, total_page: 0,
        avail_page: 0, total_virt: 0, avail_virt: 0, avail_extended: 0,
    };
    // SAFETY: valid struct with length set per MSDN.
    let ok = unsafe { GlobalMemoryStatusEx(&mut m) };
    if ok == 0 { None } else { Some(m.avail_phys / (1 << 30)) }
}
#[cfg(not(windows))]
fn free_ram_gb() -> Option<u64> { None }

/// NVIDIA driver version, if an NVIDIA GPU is present. Returned as the
/// (major, minor) pair from `nvidia-smi --query-gpu=driver_version` or
/// the registry fallback. Drivers older than 537.42 (July 2023) have
/// a known DirectX 12 translation regression that caps fps on this
/// title; the UI surfaces a warning below that cutoff.
#[cfg(windows)]
fn nvidia_driver_version() -> Option<(u32, u32)> {
    static R: std::sync::OnceLock<Option<(u32, u32)>> = std::sync::OnceLock::new();
    *R.get_or_init(|| {
        // nvidia-smi ships with every NVIDIA driver install and parses cleanly.
        let out = silent_cmd("nvidia-smi")
            .args(["--query-gpu=driver_version", "--format=csv,noheader"])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let mut parts = text.split('.');
        let major = parts.next()?.parse::<u32>().ok()?;
        let minor = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        Some((major, minor))
    })
}
#[cfg(not(windows))]
fn nvidia_driver_version() -> Option<(u32, u32)> { None }

/// Whether the drive hosting the game data folder is a spinning HDD (as
/// opposed to SSD/NVMe). An HDD cannot keep up with Vice's streaming
/// reads at all — users on HDDs will see constant hitches + flickering
/// regardless of other tuning. Checks the `MediaType` reported by
/// `Get-PhysicalDisk` for the volume containing the game data dir.
/// Returns Some(true) when confirmed HDD, Some(false) when confirmed
/// solid-state, None when the probe fails.
#[cfg(windows)]
fn game_dir_is_hdd(game_dir: &str) -> Option<bool> {
    if game_dir.is_empty() {
        return None;
    }
    let letter = game_dir.chars().next()?.to_ascii_uppercase();
    if !letter.is_ascii_alphabetic() {
        return None;
    }
    // Memo per drive letter: Status runs on the UI thread every 15 s, and an
    // uncached PowerShell spawn here froze the window for ~0.5 s each time.
    static MEMO: Mutex<Option<(char, Option<bool>)>> = Mutex::new(None);
    if let Some((l, v)) = *MEMO.lock().unwrap() {
        if l == letter { return v; }
    }
    let probe = || -> Option<bool> {
        let ps = format!(
            "$p = (Get-Partition -DriveLetter {} -EA 0 | Get-Disk | Get-PhysicalDisk -EA 0).MediaType; \
             if ($p) {{ $p }} else {{ 'unknown' }}",
            letter
        );
        let out = silent_cmd("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        match text.to_lowercase().as_str() {
            "hdd" => Some(true),
            "ssd" | "scm" => Some(false),
            _ => None,
        }
    };
    let v = probe();
    *MEMO.lock().unwrap() = Some((letter, v));
    v
}
#[cfg(not(windows))]
fn game_dir_is_hdd(_game_dir: &str) -> Option<bool> { None }

/// Windows Game Mode state. Some(true) = on, Some(false) = off, None
/// = couldn't tell. Launcher prefers it off for translation layers; the
/// readout confirms what Windows actually thinks.
// Resettable (not OnceLock): Play changes both, and the readouts stayed stale until restart.
#[cfg(windows)]
static GAME_MODE: Mutex<Option<Option<bool>>> = Mutex::new(None);
#[cfg(windows)]
static POWER_PLAN: Mutex<Option<Option<String>>> = Mutex::new(None);

#[cfg(windows)]
fn game_mode_on() -> Option<bool> {
    *GAME_MODE.lock().unwrap().get_or_insert_with(|| {
        let out = silent_cmd("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\GameBar",
                "/v",
                "AutoGameModeEnabled",
            ])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text.lines().find(|l| l.contains("AutoGameModeEnabled"))?;
        let hex = line.split_whitespace().last()?;
        let val = hex.strip_prefix("0x").and_then(|h| u32::from_str_radix(h, 16).ok())?;
        Some(val != 0)
    })
}
#[cfg(not(windows))]
fn game_mode_on() -> Option<bool> { None }

/// Windows active Power Plan. Returns the plan name ("High performance",
/// "Balanced", "Power saver", or the raw GUID if we can't parse). Used
/// to confirm the launcher's power-plan tweak stuck across reboots.
#[cfg(windows)]
fn active_power_plan() -> Option<String> {
    POWER_PLAN.lock().unwrap().get_or_insert_with(|| {
        let out = silent_cmd("powercfg")
            .args(["/getactivescheme"])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        // Line shape: "Power Scheme GUID: <guid>  (<name>)"
        let name = text.split('(').nth(1).and_then(|s| s.split(')').next())?;
        Some(name.trim().to_string())
    }).clone()
}
#[cfg(not(windows))]
fn active_power_plan() -> Option<String> { None }

/// Free bytes available on the drive hosting the Vice cache dir. Used
/// to warn users before they kick off a 20+ GB pre-cache run on a drive
/// that will fill up mid-flight. Returns None if the probe fails.
fn cache_free_gb() -> Option<u64> {
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        extern "system" {
            fn GetDiskFreeSpaceExW(
                path: *const u16,
                free_to_caller: *mut u64,
                total: *mut u64,
                total_free: *mut u64,
            ) -> i32;
        }
        let dir = vice_cache_dir();
        let wide: Vec<u16> = OsStr::new(&dir).encode_wide().chain([0]).collect();
        let (mut free, mut total, mut tfree) = (0u64, 0u64, 0u64);
        // SAFETY: args valid for the duration of the call.
        let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut tfree) };
        if ok == 0 { None } else { Some(free >> 30) }
    }
    #[cfg(not(windows))]
    { None }
}

fn hardware_tier() -> &'static str {
    let ram = ram_gb();
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4) as u64;
    let vram = vram_mb() / 1024;
    // Score 0-100 of how close each component is to a mid-high reference rig.
    let ram_score = (ram * 100 / 48).min(100);
    let cpu_score = (cores * 100 / 16).min(100);
    let gpu_score = (vram * 100 / 16).min(100);
    let min = ram_score.min(cpu_score).min(gpu_score);
    // Everything above 80% of the reference → no component is dragging.
    if min >= 80 { return "balanced"; }
    if ram_score == min { "ram" }
    else if cpu_score == min { "cpu" }
    else { "gpu" }
}

/// Identify which GPU vendor driver is installed. Used with VRAM to pick a
/// tuning profile. shortcut: file-presence check, upgrade to a real DXGI
/// adapter enumeration if iGPU+dGPU swap cases surface.
fn gpu_vendor() -> &'static str {
    if Path::new(r"C:\Windows\System32\nvapi64.dll").exists() { "nvidia" }
    else if Path::new(r"C:\Windows\System32\atiadlxx.dll").exists()
         || Path::new(r"C:\Windows\System32\amdihk64.dll").exists() { "amd" }
    else if Path::new(r"C:\Windows\System32\igdml64.dll").exists() { "intel" }
    else { "unknown" }
}

/// Match the user's GPU to one of the compat backend's documented tuning profiles.
// ──────────────────────────────────────────────────────────────────────────
// Hardware profile catalogue (v1.1.0)
//
// Three separate pickers in Settings — GPU / CPU / RAM — each with a tuned
// Settings override set. A hw profile knows:
//   - the Setting fields it writes (render_scale, output_resolution, threads,
//     upscaler, ram ceiling, stability flags, etc.)
// On "Apply" the merged overrides from the three picked profiles land in
// Config and the launcher writes them like any other Settings change.
// `name` is the UI label and the string persisted in Config.
// Add a new entry to grow the catalogue; empty fields = "leave default".
// ──────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
struct GpuHw {
    name: &'static str,
    vram_mb: u32,
    render_scale: f32,       // 0 = leave default
}

#[derive(Clone, Copy)]
struct CpuHw {
    name: &'static str,
    thin_threads: u32,
    under_threads: u32,
    land_threads: u32,
    map_threads: u32,
    pipeline_workers: u32,
    async_submit: bool,
}

#[derive(Clone, Copy)]
struct RamHw {
    name: &'static str,      // e.g. "16 GB DDR4"
    gb: u32,
}

// Hand-tuned entries sit at the top and win exact-name lookups; the rest are
// best-effort (formula-derived tuning).
const HW_GPUS: &[GpuHw] = &[
    // Hand-tuned
    GpuHw { name: "NVIDIA GeForce RTX 3050", vram_mb: 8192, render_scale: 0.75 },
    // NVIDIA
    GpuHw { name: "NVIDIA GeForce GTX 1050 2GB", vram_mb: 2048, render_scale: 0.5 },
    GpuHw { name: "NVIDIA GeForce GTX 1050 3GB", vram_mb: 3072, render_scale: 0.5 },
    GpuHw { name: "NVIDIA GeForce GTX 1050 Ti", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "NVIDIA GeForce GTX 1060 3GB", vram_mb: 3072, render_scale: 0.5 },
    GpuHw { name: "NVIDIA GeForce GTX 1060 6GB", vram_mb: 6144, render_scale: 0.5 },
    GpuHw { name: "NVIDIA GeForce GTX 1070", vram_mb: 8192, render_scale: 0.5 },
    GpuHw { name: "NVIDIA GeForce GTX 1070 Ti", vram_mb: 8192, render_scale: 0.5 },
    GpuHw { name: "NVIDIA GeForce GTX 1080", vram_mb: 8192, render_scale: 0.5 },
    GpuHw { name: "NVIDIA GeForce GTX 1080 Ti", vram_mb: 11264, render_scale: 0.5 },
    GpuHw { name: "NVIDIA GeForce GTX 1630", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "NVIDIA GeForce GTX 1650", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "NVIDIA GeForce GTX 1650 Super", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "NVIDIA GeForce GTX 1660", vram_mb: 6144, render_scale: 0.65 },
    GpuHw { name: "NVIDIA GeForce GTX 1660 Super", vram_mb: 6144, render_scale: 0.65 },
    GpuHw { name: "NVIDIA GeForce GTX 1660 Ti", vram_mb: 6144, render_scale: 0.65 },
    GpuHw { name: "NVIDIA GeForce RTX 2060", vram_mb: 6144, render_scale: 0.65 },
    GpuHw { name: "NVIDIA GeForce RTX 2060 Super", vram_mb: 8192, render_scale: 0.65 },
    GpuHw { name: "NVIDIA GeForce RTX 2070", vram_mb: 8192, render_scale: 0.75 },
    GpuHw { name: "NVIDIA GeForce RTX 2070 Super", vram_mb: 8192, render_scale: 0.75 },
    GpuHw { name: "NVIDIA GeForce RTX 2080", vram_mb: 8192, render_scale: 0.85 },
    GpuHw { name: "NVIDIA GeForce RTX 2080 Super", vram_mb: 8192, render_scale: 0.85 },
    GpuHw { name: "NVIDIA GeForce RTX 2080 Ti", vram_mb: 11264, render_scale: 0.85 },
    GpuHw { name: "NVIDIA GeForce RTX 3050 6GB", vram_mb: 6144, render_scale: 0.65 },
    GpuHw { name: "NVIDIA GeForce RTX 3050 8GB", vram_mb: 8192, render_scale: 0.65 },
    GpuHw { name: "NVIDIA GeForce RTX 3060 8GB", vram_mb: 8192, render_scale: 0.75 },
    GpuHw { name: "NVIDIA GeForce RTX 3060 12GB", vram_mb: 12288, render_scale: 0.75 },
    GpuHw { name: "NVIDIA GeForce RTX 3060 Ti", vram_mb: 8192, render_scale: 0.85 },
    GpuHw { name: "NVIDIA GeForce RTX 3070", vram_mb: 8192, render_scale: 0.85 },
    GpuHw { name: "NVIDIA GeForce RTX 3070 Ti", vram_mb: 8192, render_scale: 0.85 },
    GpuHw { name: "NVIDIA GeForce RTX 3080 10GB", vram_mb: 10240, render_scale: 1.0 },
    GpuHw { name: "NVIDIA GeForce RTX 3080 12GB", vram_mb: 12288, render_scale: 1.0 },
    GpuHw { name: "NVIDIA GeForce RTX 3080 Ti", vram_mb: 12288, render_scale: 1.0 },
    GpuHw { name: "NVIDIA GeForce RTX 3090", vram_mb: 24576, render_scale: 1.0 },
    GpuHw { name: "NVIDIA GeForce RTX 3090 Ti", vram_mb: 24576, render_scale: 1.0 },
    GpuHw { name: "NVIDIA GeForce RTX 4060 8GB", vram_mb: 8192, render_scale: 0.85 },
    GpuHw { name: "NVIDIA GeForce RTX 4060 Ti 8GB", vram_mb: 8192, render_scale: 0.85 },
    GpuHw { name: "NVIDIA GeForce RTX 4060 Ti 16GB", vram_mb: 16384, render_scale: 0.9 },
    GpuHw { name: "NVIDIA GeForce RTX 4070", vram_mb: 12288, render_scale: 0.9 },
    GpuHw { name: "NVIDIA GeForce RTX 4070 Super", vram_mb: 12288, render_scale: 0.9 },
    GpuHw { name: "NVIDIA GeForce RTX 4070 Ti", vram_mb: 12288, render_scale: 0.9 },
    GpuHw { name: "NVIDIA GeForce RTX 4070 Ti Super", vram_mb: 16384, render_scale: 1.0 },
    GpuHw { name: "NVIDIA GeForce RTX 4080", vram_mb: 16384, render_scale: 1.0 },
    GpuHw { name: "NVIDIA GeForce RTX 4080 Super", vram_mb: 16384, render_scale: 1.0 },
    GpuHw { name: "NVIDIA GeForce RTX 4090", vram_mb: 24576, render_scale: 1.0 },
    GpuHw { name: "NVIDIA GeForce RTX 5060", vram_mb: 8192, render_scale: 0.75 },
    GpuHw { name: "NVIDIA GeForce RTX 5060 Ti 8GB", vram_mb: 8192, render_scale: 0.85 },
    GpuHw { name: "NVIDIA GeForce RTX 5060 Ti 16GB", vram_mb: 16384, render_scale: 0.85 },
    GpuHw { name: "NVIDIA GeForce RTX 5070", vram_mb: 12288, render_scale: 0.9 },
    GpuHw { name: "NVIDIA GeForce RTX 5070 Ti", vram_mb: 16384, render_scale: 1.0 },
    GpuHw { name: "NVIDIA GeForce RTX 5080", vram_mb: 16384, render_scale: 1.0 },
    GpuHw { name: "NVIDIA GeForce RTX 5090", vram_mb: 32768, render_scale: 1.0 },
    GpuHw { name: "NVIDIA GeForce GTX 1650 Mobile 4GB", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "NVIDIA GeForce RTX 2060 Mobile 6GB", vram_mb: 6144, render_scale: 0.65 },
    GpuHw { name: "NVIDIA GeForce RTX 3050 Mobile 4GB", vram_mb: 4096, render_scale: 0.65 },
    GpuHw { name: "NVIDIA GeForce RTX 3060 Mobile 6GB", vram_mb: 6144, render_scale: 0.75 },
    GpuHw { name: "NVIDIA GeForce RTX 3070 Mobile 8GB", vram_mb: 8192, render_scale: 0.85 },
    GpuHw { name: "NVIDIA GeForce RTX 3080 Mobile 8GB", vram_mb: 8192, render_scale: 0.85 },
    GpuHw { name: "NVIDIA GeForce RTX 3080 Ti Mobile 16GB", vram_mb: 16384, render_scale: 0.9 },
    GpuHw { name: "NVIDIA GeForce RTX 4050 Mobile 6GB", vram_mb: 6144, render_scale: 0.65 },
    GpuHw { name: "NVIDIA GeForce RTX 4060 Mobile 8GB", vram_mb: 8192, render_scale: 0.85 },
    GpuHw { name: "NVIDIA GeForce RTX 4070 Mobile 8GB", vram_mb: 8192, render_scale: 0.9 },
    GpuHw { name: "NVIDIA GeForce RTX 4080 Mobile 12GB", vram_mb: 12288, render_scale: 1.0 },
    GpuHw { name: "NVIDIA GeForce RTX 4090 Mobile 16GB", vram_mb: 16384, render_scale: 1.0 },
    GpuHw { name: "NVIDIA GeForce RTX 5070 Mobile 8GB", vram_mb: 8192, render_scale: 0.9 },
    GpuHw { name: "NVIDIA GeForce RTX 5080 Mobile 16GB", vram_mb: 16384, render_scale: 1.0 },
    GpuHw { name: "NVIDIA GeForce RTX 5090 Mobile 24GB", vram_mb: 24576, render_scale: 1.0 },
    // AMD
    GpuHw { name: "AMD Radeon RX 570", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "AMD Radeon RX 580 4GB", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "AMD Radeon RX 580 8GB", vram_mb: 8192, render_scale: 0.5 },
    GpuHw { name: "AMD Radeon RX 590", vram_mb: 8192, render_scale: 0.5 },
    GpuHw { name: "AMD Radeon RX Vega 56", vram_mb: 8192, render_scale: 0.5 },
    GpuHw { name: "AMD Radeon RX Vega 64", vram_mb: 8192, render_scale: 0.5 },
    GpuHw { name: "AMD Radeon RX 5500 XT 4GB", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "AMD Radeon RX 5500 XT 8GB", vram_mb: 8192, render_scale: 0.5 },
    GpuHw { name: "AMD Radeon RX 5600 XT", vram_mb: 6144, render_scale: 0.65 },
    GpuHw { name: "AMD Radeon RX 5700", vram_mb: 8192, render_scale: 0.65 },
    GpuHw { name: "AMD Radeon RX 5700 XT", vram_mb: 8192, render_scale: 0.75 },
    GpuHw { name: "AMD Radeon RX 6400", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "AMD Radeon RX 6500 XT", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "AMD Radeon RX 6600", vram_mb: 8192, render_scale: 0.65 },
    GpuHw { name: "AMD Radeon RX 6600 XT", vram_mb: 8192, render_scale: 0.65 },
    GpuHw { name: "AMD Radeon RX 6650 XT", vram_mb: 8192, render_scale: 0.75 },
    GpuHw { name: "AMD Radeon RX 6700", vram_mb: 10240, render_scale: 0.75 },
    GpuHw { name: "AMD Radeon RX 6700 XT", vram_mb: 12288, render_scale: 0.85 },
    GpuHw { name: "AMD Radeon RX 6750 XT", vram_mb: 12288, render_scale: 0.85 },
    GpuHw { name: "AMD Radeon RX 6800", vram_mb: 16384, render_scale: 0.9 },
    GpuHw { name: "AMD Radeon RX 6800 XT", vram_mb: 16384, render_scale: 1.0 },
    GpuHw { name: "AMD Radeon RX 6900 XT", vram_mb: 16384, render_scale: 1.0 },
    GpuHw { name: "AMD Radeon RX 6950 XT", vram_mb: 16384, render_scale: 1.0 },
    GpuHw { name: "AMD Radeon RX 7600", vram_mb: 8192, render_scale: 0.65 },
    GpuHw { name: "AMD Radeon RX 7600 XT", vram_mb: 16384, render_scale: 0.75 },
    GpuHw { name: "AMD Radeon RX 7700 XT", vram_mb: 12288, render_scale: 0.85 },
    GpuHw { name: "AMD Radeon RX 7800 XT", vram_mb: 16384, render_scale: 0.9 },
    GpuHw { name: "AMD Radeon RX 7900 GRE", vram_mb: 16384, render_scale: 1.0 },
    GpuHw { name: "AMD Radeon RX 7900 XT", vram_mb: 20480, render_scale: 1.0 },
    GpuHw { name: "AMD Radeon RX 7900 XTX", vram_mb: 24576, render_scale: 1.0 },
    GpuHw { name: "AMD Radeon RX 9060 XT", vram_mb: 16384, render_scale: 0.85 },
    GpuHw { name: "AMD Radeon RX 9070", vram_mb: 16384, render_scale: 0.9 },
    GpuHw { name: "AMD Radeon RX 9070 XT", vram_mb: 16384, render_scale: 1.0 },
    GpuHw { name: "AMD Radeon 680M", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "AMD Radeon 780M", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "AMD Radeon 890M", vram_mb: 4096, render_scale: 0.5 },
    // Intel
    GpuHw { name: "Intel Arc A770 16GB", vram_mb: 16384, render_scale: 0.85 },
    GpuHw { name: "Intel Arc A770 8GB", vram_mb: 8192, render_scale: 0.85 },
    GpuHw { name: "Intel Arc A750 8GB", vram_mb: 8192, render_scale: 0.75 },
    GpuHw { name: "Intel Arc A580 8GB", vram_mb: 8192, render_scale: 0.65 },
    GpuHw { name: "Intel Arc A380 6GB", vram_mb: 6144, render_scale: 0.5 },
    GpuHw { name: "Intel Arc A310 4GB", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "Intel Arc B580 12GB", vram_mb: 12288, render_scale: 0.85 },
    GpuHw { name: "Intel Arc B570 10GB", vram_mb: 10240, render_scale: 0.85 },
    GpuHw { name: "Intel Arc Graphics 140V", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "Intel Arc Graphics 130V", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "Intel Arc Graphics (Meteor Lake)", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "Intel Iris Xe Graphics (14th Gen)", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "Intel Iris Xe Graphics (13th Gen)", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "Intel Iris Xe Graphics (12th Gen)", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "Intel Iris Xe Graphics (11th Gen)", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "Intel Iris Xe Graphics G7", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "Intel UHD Graphics 770", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "Intel UHD Graphics 750", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "Intel UHD Graphics 730", vram_mb: 4096, render_scale: 0.5 },
    GpuHw { name: "Intel UHD Graphics 630", vram_mb: 4096, render_scale: 0.5 },
];
const HW_CPUS: &[CpuHw] = &[
    // Hand-tuned
    CpuHw { name: "AMD Ryzen 5 5500", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    // Intel
    CpuHw { name: "Intel Core i5-9400F", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "Intel Core i5-9600K", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "Intel Core i7-9700K", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "Intel Core i9-9900K", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "Intel Core i9-9900KF", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "Intel Core i5-10400F", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "Intel Core i5-10600K", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "Intel Core i7-10700K", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "Intel Core i9-10900K", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "Intel Core i5-11400F", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "Intel Core i5-11600K", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "Intel Core i7-11700K", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "Intel Core i9-11900K", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "Intel Core i3-12100F", thin_threads: 2, under_threads: 1, land_threads: 1, map_threads: 1, pipeline_workers: 1, async_submit: false },
    CpuHw { name: "Intel Core i5-12400F", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "Intel Core i5-12600K", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "Intel Core i7-12700K", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "Intel Core i9-12900K", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true },
    CpuHw { name: "Intel Core i5-13400F", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "Intel Core i5-13500", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true },
    CpuHw { name: "Intel Core i5-13600K", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true },
    CpuHw { name: "Intel Core i7-13700K", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true },
    CpuHw { name: "Intel Core i9-13900K", thin_threads: 10, under_threads: 4, land_threads: 5, map_threads: 2, pipeline_workers: 5, async_submit: true },
    CpuHw { name: "Intel Core i5-14400F", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "Intel Core i5-14600K", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true },
    CpuHw { name: "Intel Core i7-14700K", thin_threads: 10, under_threads: 4, land_threads: 5, map_threads: 2, pipeline_workers: 5, async_submit: true },
    CpuHw { name: "Intel Core i9-14900K", thin_threads: 10, under_threads: 4, land_threads: 5, map_threads: 2, pipeline_workers: 5, async_submit: true },
    CpuHw { name: "Intel Core Ultra 5 225", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "Intel Core Ultra 5 235", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true },
    CpuHw { name: "Intel Core Ultra 5 245K", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true },
    CpuHw { name: "Intel Core Ultra 7 265K", thin_threads: 10, under_threads: 4, land_threads: 5, map_threads: 2, pipeline_workers: 5, async_submit: true },
    CpuHw { name: "Intel Core Ultra 9 285K", thin_threads: 12, under_threads: 4, land_threads: 6, map_threads: 2, pipeline_workers: 6, async_submit: true },
    CpuHw { name: "Intel Core i7-1260U", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "Intel Core i7-1360P", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "Intel Core Ultra 7 155H", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true },
    CpuHw { name: "Intel Core Ultra 9 185H", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true },
    CpuHw { name: "Intel Core Ultra 7 258V", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    // AMD
    CpuHw { name: "AMD Ryzen 3 3100", thin_threads: 2, under_threads: 1, land_threads: 1, map_threads: 1, pipeline_workers: 1, async_submit: false },
    CpuHw { name: "AMD Ryzen 3 3300X", thin_threads: 2, under_threads: 1, land_threads: 1, map_threads: 1, pipeline_workers: 1, async_submit: false },
    CpuHw { name: "AMD Ryzen 3 4100", thin_threads: 2, under_threads: 1, land_threads: 1, map_threads: 1, pipeline_workers: 1, async_submit: false },
    CpuHw { name: "AMD Ryzen 3 5300G", thin_threads: 2, under_threads: 1, land_threads: 1, map_threads: 1, pipeline_workers: 1, async_submit: false },
    CpuHw { name: "AMD Ryzen 5 3500X", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 5 3600", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 5 3600X", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 5 4500", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 5 5600", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 5 5600X", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 5 5600G", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 7 5700X3D", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "AMD Ryzen 5 7500F", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 5 7600", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 5 7600X", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 5 7600X3D", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "AMD Ryzen 5 8600G", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 5 9600X", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 7 3700X", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 7 3800X", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 7 5700X", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 7 5800X", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 7 5800X3D", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "AMD Ryzen 7 5700G", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 7 7700", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 7 7700X", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 7 7800X3D", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "AMD Ryzen 7 8700G", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 7 9700X", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 7 9800X3D", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "AMD Ryzen 9 3900X", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "AMD Ryzen 9 3950X", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true },
    CpuHw { name: "AMD Ryzen 9 5900X", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "AMD Ryzen 9 5950X", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true },
    CpuHw { name: "AMD Ryzen 9 7900", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "AMD Ryzen 9 7900X", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "AMD Ryzen 9 7900X3D", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 4, async_submit: true },
    CpuHw { name: "AMD Ryzen 9 7950X", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true },
    CpuHw { name: "AMD Ryzen 9 7950X3D", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 5, async_submit: true },
    CpuHw { name: "AMD Ryzen 9 9900X", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "AMD Ryzen 9 9900X3D", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 4, async_submit: true },
    CpuHw { name: "AMD Ryzen 9 9950X", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true },
    CpuHw { name: "AMD Ryzen 9 9950X3D", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 5, async_submit: true },
    CpuHw { name: "AMD Ryzen 5 7640U", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 7 7840U", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 7 7840HS", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen 9 7940HS", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true },
    CpuHw { name: "AMD Ryzen AI 9 HX 370", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "AMD Ryzen AI 9 HX 375", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true },
    CpuHw { name: "AMD Ryzen Threadripper 7960X", thin_threads: 12, under_threads: 4, land_threads: 6, map_threads: 2, pipeline_workers: 6, async_submit: true },
];
const HW_RAMS: &[RamHw] = &[
    RamHw { name: "4 GB DDR3 1333 MHz",    gb: 4 },
    RamHw { name: "4 GB DDR3 1600 MHz",    gb: 4 },
    RamHw { name: "4 GB DDR4 2133 MHz",    gb: 4 },
    RamHw { name: "4 GB DDR4 2400 MHz",    gb: 4 },
    RamHw { name: "8 GB DDR3 1333 MHz",    gb: 8 },
    RamHw { name: "8 GB DDR3 1600 MHz",    gb: 8 },
    RamHw { name: "8 GB DDR3 1866 MHz",    gb: 8 },
    RamHw { name: "8 GB DDR4 2133 MHz",    gb: 8 },
    RamHw { name: "8 GB DDR4 2400 MHz",    gb: 8 },
    RamHw { name: "8 GB DDR4 2666 MHz",    gb: 8 },
    RamHw { name: "8 GB DDR4 3000 MHz",    gb: 8 },
    RamHw { name: "8 GB DDR4 3200 MHz",    gb: 8 },
    RamHw { name: "16 GB DDR3 1600 MHz",   gb: 16 },
    RamHw { name: "16 GB DDR3 2133 MHz",   gb: 16 },
    RamHw { name: "16 GB DDR4 2133 MHz",   gb: 16 },
    RamHw { name: "16 GB DDR4 2400 MHz",   gb: 16 },
    RamHw { name: "16 GB DDR4 2666 MHz",   gb: 16 },
    RamHw { name: "16 GB DDR4 3000 MHz",   gb: 16 },
    RamHw { name: "16 GB DDR4 3200 MHz",   gb: 16 },
    RamHw { name: "16 GB DDR4 3600 MHz",   gb: 16 },
    RamHw { name: "16 GB DDR4 4000 MHz",   gb: 16 },
    RamHw { name: "16 GB DDR5 4800 MHz",   gb: 16 },
    RamHw { name: "16 GB DDR5 5200 MHz",   gb: 16 },
    RamHw { name: "16 GB DDR5 5600 MHz",   gb: 16 },
    RamHw { name: "16 GB DDR5 6000 MHz",   gb: 16 },
    RamHw { name: "16 GB DDR5 6400 MHz",   gb: 16 },
    RamHw { name: "24 GB DDR5 4800 MHz",   gb: 24 },
    RamHw { name: "24 GB DDR5 5600 MHz",   gb: 24 },
    RamHw { name: "24 GB DDR5 6000 MHz",   gb: 24 },
    RamHw { name: "24 GB DDR5 6400 MHz",   gb: 24 },
    RamHw { name: "32 GB DDR4 2666 MHz",   gb: 32 },
    RamHw { name: "32 GB DDR4 3000 MHz",   gb: 32 },
    RamHw { name: "32 GB DDR4 3200 MHz",   gb: 32 },
    RamHw { name: "32 GB DDR4 3600 MHz",   gb: 32 },
    RamHw { name: "32 GB DDR4 4000 MHz",   gb: 32 },
    RamHw { name: "32 GB DDR5 4800 MHz",   gb: 32 },
    RamHw { name: "32 GB DDR5 5200 MHz",   gb: 32 },
    RamHw { name: "32 GB DDR5 5600 MHz",   gb: 32 },
    RamHw { name: "32 GB DDR5 6000 MHz",   gb: 32 },
    RamHw { name: "32 GB DDR5 6400 MHz",   gb: 32 },
    RamHw { name: "32 GB DDR5 7200 MHz",   gb: 32 },
    RamHw { name: "48 GB DDR5 5600 MHz",   gb: 48 },
    RamHw { name: "48 GB DDR5 6000 MHz",   gb: 48 },
    RamHw { name: "48 GB DDR5 6400 MHz",   gb: 48 },
    RamHw { name: "64 GB DDR4 3200 MHz",   gb: 64 },
    RamHw { name: "64 GB DDR4 3600 MHz",   gb: 64 },
    RamHw { name: "64 GB DDR5 5600 MHz",   gb: 64 },
    RamHw { name: "64 GB DDR5 6000 MHz",   gb: 64 },
    RamHw { name: "64 GB DDR5 6400 MHz",   gb: 64 },
    RamHw { name: "64 GB DDR5 8000 MHz",   gb: 64 },
    RamHw { name: "128 GB DDR4 3200 MHz",  gb: 128 },
    RamHw { name: "128 GB DDR5 5600 MHz",  gb: 128 },
    RamHw { name: "128 GB DDR5 6000 MHz",  gb: 128 },
];

fn find_gpu(name: &str) -> Option<&'static GpuHw> { HW_GPUS.iter().find(|g| g.name == name) }
fn find_cpu(name: &str) -> Option<&'static CpuHw> { HW_CPUS.iter().find(|c| c.name == name) }
fn find_ram(name: &str) -> Option<&'static RamHw> { HW_RAMS.iter().find(|r| r.name == name) }

/// Detected CPU brand via `wmic cpu get name`. Cached. Empty string on failure.
fn detect_cpu_name() -> String {
    static V: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    V.get_or_init(|| {
        #[cfg(windows)] {
            if let Ok(out) = silent_cmd("wmic").args(["cpu", "get", "name"]).output() {
                let s = String::from_utf8_lossy(&out.stdout);
                for line in s.lines().map(str::trim).filter(|l| !l.is_empty() && *l != "Name") {
                    return line.to_string();
                }
            }
        }
        String::new()
    }).clone()
}

/// System state checks shown in Settings → System check, cached for a minute: each probe starts
/// `reg` or `nvidia-smi`, and running them on every Status rebuild (every 15 s and on every
/// click) cost about a second and flashed two console windows each time (user report,
/// 2026-12-08). A minute is short enough to see a Game Mode switch come back.
fn compute_sys_check() -> Vec<(String, String, String)> {
    static CACHE: Mutex<Option<(std::time::Instant, Vec<(String, String, String)>)>> = Mutex::new(None);
    const TTL: std::time::Duration = std::time::Duration::from_secs(60);
    if let Some((t, rows)) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if t.elapsed() < TTL { return rows.clone(); }
    }
    let rows = probe_sys_check();
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((std::time::Instant::now(), rows.clone()));
    rows
}

/// The checks themselves (label, "ok"/"warn"/"unknown", one-line hint). Only returns checks that are detectable
/// without admin rights or NVAPI (so ReBAR, which needs NVAPI/vendor tools,
/// is deliberately omitted — detecting it reliably means shipping NVAPI).
fn probe_sys_check() -> Vec<(String, String, String)> {
    let mut rows: Vec<(String, String, String)> = Vec::new();
    // Windows 11 22H2+ enables GPU Upload Heaps (D3D12 feature backends need).
    #[cfg(windows)]
    {
        let build = windows_build().unwrap_or(0);
        if build >= 22621 {
            rows.push(("Windows 11 22H2+".into(), "ok".into(), format!("Build {build} — GPU Upload Heaps available.")));
        } else if build >= 22000 {
            rows.push(("Windows 11 22H2+".into(), "warn".into(), format!("Build {build} — update Windows for GPU Upload Heap support (Settings → Windows Update).")));
        } else {
            rows.push(("Windows 11 22H2+".into(), "warn".into(), format!("Build {build} — not Windows 11; some backend features unavailable.")));
        }
        // Hardware Accelerated GPU Scheduling (HwSchMode = 2 means on).
        let hags = silent_cmd("reg").args([
            "query", r"HKLM\SYSTEM\CurrentControlSet\Control\GraphicsDrivers",
            "/v", "HwSchMode",
        ]).output().ok();
        let hags_on = hags.as_ref().map(|o| String::from_utf8_lossy(&o.stdout).contains("0x2")).unwrap_or(false);
        if hags_on {
            rows.push(("Hardware-Accelerated GPU Scheduling".into(), "ok".into(), "HAGS enabled — lower GPU submission latency.".into()));
        } else {
            rows.push(("Hardware-Accelerated GPU Scheduling".into(), "warn".into(), "HAGS off — enable in Settings → System → Display → Graphics → Change default graphics settings, then reboot.".into()));
        }
        // Windows Game Mode (AutoGameModeEnabled = 1).
        let gm = silent_cmd("reg").args([
            "query", r"HKCU\Software\Microsoft\GameBar",
            "/v", "AutoGameModeEnabled",
        ]).output().ok();
        let gm_on = gm.as_ref().map(|o| String::from_utf8_lossy(&o.stdout).contains("0x1")).unwrap_or(true);
        if gm_on {
            rows.push(("Windows Game Mode".into(), "ok".into(), "Game Mode on — Windows reserves scheduling for the title.".into()));
        } else {
            rows.push(("Windows Game Mode".into(), "warn".into(), "Game Mode off — enable in Settings → Gaming → Game Mode.".into()));
        }
        // NVIDIA driver version via nvidia-smi if present.
        let drv = silent_cmd("nvidia-smi").args(["--query-gpu=driver_version", "--format=csv,noheader"]).output().ok();
        let drv_ver = drv.and_then(|o| if o.status.success() {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s.is_empty() { None } else { Some(s) }
        } else { None });
        if let Some(v) = drv_ver {
            let major: u32 = v.split('.').next().and_then(|p| p.parse().ok()).unwrap_or(0);
            // 560+ (Oct 2024) added mature DLSS 3.7 + FG improvements. 570+ late 2025.
            if major >= 560 {
                rows.push(("NVIDIA driver".into(), "ok".into(), format!("v{v} — DLSS + Frame Gen features current.")));
            } else {
                rows.push(("NVIDIA driver".into(), "warn".into(), format!("v{v} — update to 560+ for DLSS 3 stability (GeForce Experience or nvidia.com/drivers).")));
            }
        } else {
            rows.push(("NVIDIA driver".into(), "unknown".into(), "nvidia-smi not found — install NVIDIA driver or you're on a non-NVIDIA GPU (DLSS/FG unavailable).".into()));
        }
    }
    // Streamline (duplicates the dedicated row but keeps a single-glance checklist).
    if streamline_present() {
        rows.push(("Streamline SDK (DLSS/FG)".into(), "ok".into(), "Installed — DLSS + Frame Gen available.".into()));
    } else {
        rows.push(("Streamline SDK (DLSS/FG)".into(), "warn".into(), "Not installed — click Install in DLSS/FG row above (or NVIDIA-RTX/Streamline on GitHub).".into()));
    }
    rows
}

/// True when NVIDIA Streamline (sl.interposer.dll) is installed beside the
/// launcher — either at `streamline\sl.interposer.dll` or the SDK's own
/// `streamline\bin\x64\sl.interposer.dll` layout. V4 (Foxhound) finds either.
fn streamline_present() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false; };
    let Some(dir) = exe.parent() else { return false; };
    dir.join("streamline").join("sl.interposer.dll").is_file()
        || dir.join("streamline").join("bin").join("x64").join("sl.interposer.dll").is_file()
        // Vice downloads it into its home and loads it from there when the launcher has none.
        || Path::new(&vice_home_dir()).join("nvidia-sdk").join("Streamline").join("bin").join("x64").join("sl.interposer.dll").is_file()
}

/// Download NVIDIA Streamline SDK's latest release from GitHub and unpack it
/// into `<install>\streamline\`. Returns (ok, message). Uses curl.exe for the
/// download and PowerShell Expand-Archive for the unzip — both ship with
/// Win10+, no new Rust deps. Called from the installStreamline IPC handler.
#[cfg(windows)]
fn install_streamline() -> (bool, String) {
    use std::io::Write;
    let Ok(exe) = std::env::current_exe() else { return (false, "no exe path".into()); };
    let Some(dir) = exe.parent() else { return (false, "no install dir".into()); };
    // Ask GitHub for the latest Streamline release and pick the first .zip asset.
    let api = silent_cmd("curl").args([
        "-s", "-L", "--max-time", "10",
        "-H", "User-Agent: ViceRecompile-launcher",
        "https://api.github.com/repos/NVIDIA-RTX/Streamline/releases/latest",
    ]).output();
    let body = match api {
        Ok(o) if o.status.success() => o.stdout,
        _ => return (false, "could not reach github.com (check network)".into()),
    };
    let v: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        _ => return (false, "unexpected github response".into()),
    };
    let zip_url = v.get("assets").and_then(|a| a.as_array())
        .and_then(|a| a.iter().find(|a|
            a.get("name").and_then(|n| n.as_str()).unwrap_or("").to_lowercase().ends_with(".zip")))
        .and_then(|a| a.get("browser_download_url").and_then(|u| u.as_str()))
        .unwrap_or("").to_string();
    if zip_url.is_empty() { return (false, "no .zip asset in latest Streamline release".into()); }
    // Download the zip to a temp file.
    let temp = std::env::temp_dir().join("streamline-sdk.zip");
    let dl = silent_cmd("curl").args([
        "-sSL", "--max-time", "120",
        "-H", "User-Agent: ViceRecompile-launcher",
        "-o", &temp.to_string_lossy(),
        &zip_url,
    ]).status();
    match dl {
        Ok(s) if s.success() => {},
        _ => return (false, format!("download failed from {zip_url}")),
    }
    // Clear any previous streamline folder so Expand-Archive doesn't error.
    let dest = dir.join("streamline");
    let _ = std::fs::remove_dir_all(&dest);
    // PowerShell Expand-Archive: ships with Win10+, no extra dep. Expand into
    // the target directly; the SDK zip's internal structure (bin/x64/...) is
    // preserved, which is what V4's auto-detect looks for.
    let ps = silent_cmd("powershell").args([
        "-NoProfile", "-NonInteractive", "-Command",
        &format!("Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
            temp.display(), dest.display()),
    ]).status();
    let _ = std::fs::remove_file(&temp);
    match ps {
        Ok(s) if s.success() => {},
        _ => return (false, "unzip failed (PowerShell Expand-Archive)".into()),
    }
    // Some releases unpack with a single top-level folder; flatten so
    // sl.interposer.dll lives somewhere streamline_present() finds.
    if !streamline_present() {
        if let Ok(entries) = std::fs::read_dir(&dest) {
            let subs: Vec<_> = entries.flatten().filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false)).collect();
            if subs.len() == 1 {
                let only = subs[0].path();
                if let Ok(inner) = std::fs::read_dir(&only) {
                    for e in inner.flatten() {
                        let from = e.path();
                        let to = dest.join(e.file_name());
                        let _ = std::fs::rename(&from, &to);
                    }
                    let _ = std::fs::remove_dir(&only);
                }
            }
        }
    }
    if streamline_present() {
        let _ = std::io::stderr().flush();
        (true, "Streamline installed. DLSS + Frame Generation available.".into())
    } else {
        (false, "unpacked, but sl.interposer.dll not found in the archive".into())
    }
}

/// Detected GPU brand via `wmic path win32_videocontroller get name`.
fn detect_gpu_name() -> String {
    static V: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    V.get_or_init(|| {
        #[cfg(windows)] {
            if let Ok(out) = silent_cmd("wmic").args(["path", "win32_videocontroller", "get", "name"]).output() {
                let s = String::from_utf8_lossy(&out.stdout);
                for line in s.lines().map(str::trim).filter(|l| !l.is_empty() && *l != "Name") {
                    return line.to_string();
                }
            }
        }
        String::new()
    }).clone()
}

/// Each profile is lifted from upstream `scripts/play.ps1`.
/// Covers NVIDIA RTX 30/40/50-series + AMD RDNA2/3 + Intel Arc.
fn gpu_profile() -> &'static str {
    let vram_g = vram_mb() / 1024;
    match (gpu_vendor(), vram_g) {
        ("nvidia", 0..=6)  => "nvidia-laptop", // 3050/3060 laptop 6GB (docs/laptop-16gb.md)
        ("nvidia", 7..=9)  => "nvidia-lite",   // 4060 8GB / 3060 12GB mid
        ("nvidia", 10..=16) => "nvidia-4070",  // 4070/4070Ti/4060Ti 16GB
        ("nvidia", _)      => "nvidia-4090",   // 4080/4090/5080/5090 (17+ GB)
        ("amd",    _)      => "amd-7900xtx",   // RDNA2/3, any VRAM tier
        ("intel",  _)      => "intel-arc",     // Arc A/B-series
        _                  => "nvidia-4070",   // safe default
    }
}

/// Primary GPU VRAM in MB, probed once via PowerShell CIM. 0 on failure.
/// Used to decide whether to set VICE_SPARSE_UNDER_TARGETS (required on <16 GB
/// cards, perf cost on larger ones).
fn vram_mb() -> u64 {
    static V: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        #[cfg(windows)] {
            // Win32_VideoController.AdapterRAM caps at 4 GiB (u32 bug). The display-driver
            // registry key stores the real 64-bit size. shortcut: probes adapter 0000 only,
            // upgrade to scan 0001/0002 if iGPU+dGPU swap affects which card hosts the game.
            let ps = r#"Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}\0000' -Name HardwareInformation.qwMemorySize -EA 0 | Select-Object -ExpandProperty 'HardwareInformation.qwMemorySize'"#;
            if let Ok(out) = silent_cmd("powershell")
                .args(["-NoProfile","-NonInteractive","-Command", ps]).output() {
                if let Ok(s) = std::str::from_utf8(&out.stdout) {
                    if let Ok(bytes) = s.trim().parse::<u64>() {
                        return bytes / (1024 * 1024);
                    }
                }
            }
        }
        0
    })
}

use serde::{Deserialize, Serialize};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop, EventLoopBuilder, EventLoopProxy};
use tao::window::WindowBuilder;
use wry::{http::Response, WebViewBuilder};
use tray_icon::{TrayIconBuilder, menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem}, TrayIconEvent};

// Embed the tray icon at compile time — same VR skyline the shortcuts use.
const TRAY_ICON_BYTES: &[u8] = include_bytes!("../ViceRecompile.ico");
const HERO_PNG_BYTES: &[u8]  = include_bytes!("../ViceRecompile_hero.png");
const BANNER_PNG_BYTES: &[u8] = include_bytes!("../ViceRecompile_banner.png");

fn load_tray_icon() -> tray_icon::Icon {
    // ICO format: decode with the image crate, pick largest frame, pass raw RGBA.
    let img = image::load_from_memory(TRAY_ICON_BYTES)
        .expect("tray icon embedded ico must decode");
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    tray_icon::Icon::from_rgba(rgba.into_raw(), w, h)
        .expect("tray icon raw rgba must build")
}

/// Last known state of a running or completed shader-cache run. Held in a
/// shared Mutex so the UI can call `getCacheStatus` whenever the window is
/// shown (e.g. restored from tray) to re-populate the progress panel.
#[derive(Clone, Default, Serialize, Deserialize)]
struct CacheStatus {
    running: bool,
    done: u64,
    total: u64,
    line: String,
    eta_secs: Option<u64>,
    last_result: Option<serde_json::Value>, // onCacheDone payload, if a run finished
    #[serde(default)]
    pid: u32,  // PID of the compatibility-layer process that owns this state; 0 if none
}

impl CacheStatus {
    fn path() -> PathBuf {
        let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
        PathBuf::from(base).join("ViceRecompile").join("cache_status.json")
    }
    fn load() -> Self {
        let s: Self = std::fs::read_to_string(Self::path()).ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        // No live run (PID dead or never set): old error banners are stale from a prior
        // launcher session and should not greet the user on a fresh start.
        if !s.running || s.pid == 0 || !pid_alive(s.pid) {
            return Self::default();
        }
        s
    }
    fn save(&self) {
        let p = Self::path();
        if let Some(dir) = p.parent() { let _ = std::fs::create_dir_all(dir); }
        // Atomic write: tmp + rename avoids a corrupt JSON if the writer crashes mid-save.
        if let Ok(s) = serde_json::to_string(self) {
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, s).is_ok() {
                let _ = std::fs::rename(&tmp, &p);
            }
        }
    }
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
        fn CloseHandle(h: isize) -> i32;
    }
    // PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
    unsafe {
        let h = OpenProcess(0x1000, 0, pid);
        if h == 0 { return false; }
        CloseHandle(h);
        true
    }
}
#[cfg(not(windows))]
fn pid_alive(_pid: u32) -> bool { false }

const INDEX_HTML: &str = include_str!("../gui/index.html");

// --- config ---------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone)]
struct Config {
    game_exe: String,
    /// Retained only so pre-rebrand config.json files load without complaint;
    /// no longer read by any live code.
    #[serde(default, skip_serializing)]
    #[allow(dead_code)]
    shims_dir: String,
    /// Where the game's .rpf assets live. Used as the process working directory
    /// so the engine finds them. Can differ from the exe folder because the
    /// game files and the exe arrived in separate folders.
    #[serde(default)]
    game_data_dir: String,
    /// Path to the Vice compatibility-layer executable (Vice.exe).
    /// Aliases accept older config keys so pre-rebrand installs migrate silently.
    #[serde(default)]
    vice_exe: String,
    /// VICE_DUALSENSE — "auto" (unset, default), "off" (= "0", leave HID to
    /// a remapper like Steam Input / DS4Windows / DualSenseX), or "both" (= "1",
    /// XInput pad + direct DualSense simultaneously). Vice commit d35ea68.
    #[serde(default)]
    dualsense_mode: String,
    /// Explicit thread overrides. 0 = use tier/profile default.
    #[serde(default)] thin_threads: u32,
    #[serde(default)] under_threads: u32,
    #[serde(default)] land_threads: u32,
    #[serde(default)] map_threads: u32,
    #[serde(default)] pipeline_workers: u32,
    /// Advanced Vice toggles. None of these are required for a working play;
    /// expose so the user can tune per-scene without editing config.json.
    #[serde(default)] land_skip: bool,
    #[serde(default)] card_awake: bool,
    /// Off (default): the narrow copy-back speed-up below; on: Vice copies every result back.
    #[serde(default)] copyback_full: bool,
    #[serde(default)] early_textures_ms: u32,  // 0 = auto
    /// System-level tweaks the launcher applies on Play. None require admin
    /// (Game Mode registry key is HKCU; Power Plan switch doesn't elevate).
    #[serde(default)] power_plan_high: bool,
    #[serde(default)] game_mode_off: bool,
    /// GitHub repo "owner/name" to poll for updates on startup. Empty = off.
    /// Launcher fetches /releases/latest and compares tag_name to this build.
    /// Alias of the legacy field above — kept for one more cycle so the serde
    /// aliases on existing config.json don't panic. Not read anywhere live.
    #[serde(default, rename = "update_repo", skip_serializing)]
    #[allow(dead_code)]
    _update_repo_compat: String,
    /// Dynamic repo overrides: either channel can tell the launcher that the
    /// real primary / backup has moved by shipping a release body containing
    /// "PRIMARY_REPO = owner/name" or "BACKUP_REPO = owner/name". Launcher
    /// persists the override, subsequent checks hit the new address directly.
    /// Reset with "RESET_PRIMARY_REPO" / "RESET_BACKUP_REPO" sentinels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    override_primary_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    override_backup_repo: Option<String>,
    /// Once true, the launcher stops probing the primary repo and queries the
    /// fallback only. Set automatically when the fallback's latest release body
    /// contains the sentinel `PRIMARY_REPO_DECOMMISSIONED`. Persisted so users
    /// don't keep hitting the dead primary.
    #[serde(default)] fallback_only: bool,
    /// DirectStorage I/O mode routed into Vice via `VICE_DSTORAGE_IO`.
    /// Accepts "handles" (default vice behaviour), "direct" (per-worker
    /// handles + `FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED`, bypasses the
    /// OS file cache so multi-GB RPF streaming doesn't thrash Windows cache),
    /// "overlapped" (one handle, overlapped reads), or "one" (serial through
    /// one handle). Empty = fall through to Vice's own default. "direct" is
    /// the win for the store-robbery / open-world streaming hitches.
    #[serde(default)] dstorage_io: String,
    /// Verbose diagnostics: full D3D12 DRED crash capture + info-level
    /// Vice logging. Enable before reproducing a crash, then grab the
    /// Vice log for support. ~5-10% perf cost.
    #[serde(default)] verbose_diagnostics: bool,
    /// Skip mesh-shader dispatches entirely. Trades missing geometry
    /// for no mesh-shader-translation flicker + no mesh-related TDRs.
    /// Last-resort fix when nothing else helps the blue-flash cascade.
    #[serde(default)] skip_mesh_dispatches: bool,
    /// VICE_ASYNC_SUBMIT=1 — submit lists on a background thread so
    /// the submitting caller doesn't block. Shaves per-list submit
    /// latency off the hot frame path. 
    #[serde(default)] async_submit: bool,
    /// VICE_INDIRECT_REST=1 — diagnostic revert to pre-upstream
    /// behaviour: an oversized indirect record consumes the list's
    /// remaining budget, so every later record in the submission runs
    /// empty. Default off (Vice default = 0); flip ON to see if outdoor
    /// tree/palm/lamp flicker gets WORSE — that confirms the mechanism
    /// findings.md §4 describes. Not a perf knob.
    #[serde(default)] indirect_rest: bool,
    /// VICE_D3D12_ADAPTER — DXGI index (e.g. "1") or adapter-name
    /// substring (e.g. "RTX 4070") picking which GPU Vice renders on.
    /// Empty = Vice's auto (prefers the high-performance SM 6.6 adapter).
    /// Required on iGPU + dGPU laptops where auto sometimes lands on the
    /// integrated chip and immediately device-loses.
    #[serde(default)] d3d12_adapter: String,
    /// VICE_WALLS_TRACE=1|2 — world/camera-room read-back diagnostic.
    /// Live in release builds (unlike RTV_FORMAT_LOG + MEMORY_MAP which
    /// are diag-feature-gated). Logs per-frame read-backs, main-pass
    /// scissors, shader-written buffers merged to title memory, and
    /// stale host copies. Useful for triaging banding / wrong-surface
    /// visual bugs by naming which read-back came back with what bytes.
    /// Level 2 is noisier (every request). Off by default.
    #[serde(default)] walls_trace: bool,
    /// VICE_MODS=1 — Vice's in-game mod menu (F5), off unless switched on in the Mod menu page.
    #[serde(default)] mods: bool,
    /// Banner ids the user has permanently dismissed via their X buttons.
    /// Excluded from pre-flight warning count and never re-shown.
    #[serde(default)] dismissed_banners: Vec<String>,
    /// Hardware profile picks (names from HW_GPUS / HW_CPUS / HW_RAMS). Written
    /// by the "Apply" button in Settings. Picking a profile applies its tuned
    /// Settings overrides; the picks themselves are kept so the UI can show
    /// what's currently applied.
    #[serde(default)] hw_gpu: String,
    #[serde(default)] hw_cpu: String,
    #[serde(default)] hw_ram: String,
    /// Vice (Darner) graphics preset: ultra, low, medium, high, veryhigh, max; empty = leave
    /// it to the in-game F1 menu. Set by the hardware picker, changeable in Settings.
    #[serde(default)] preset: String,
    /// Vice frame generation: 0 = off, 2..6 = frames shown per frame rendered.
    #[serde(default)] framegen: u32,
    /// auto, dlss, fsr, fsr4 (Vice `play --fg-type`).
    #[serde(default)] fg_type: String,
    /// "windows" (Vice.exe) or "linux" (ViceLinux's run.sh); empty = linux under Wine, else windows.
    #[serde(default)] platform: String,
    /// The ViceLinux checkout (set up once with its setup.sh), as `Z:\home\…` or `/home/…`.
    #[serde(default)] linux_dir: String,
}

impl Default for Config {
    fn default() -> Self {
        // Portable defaults: launcher looks for Vice.exe next to its own
        // binary (that's where the installer puts it). Game paths stay empty
        // — the user picks them in Settings on first launch.
        Self {
            game_exe:      String::new(),
            shims_dir:     String::new(),
            game_data_dir: String::new(),
            vice_exe:      find_bundled_vice(),
            dualsense_mode:    "auto".into(),
            thin_threads:      0,
            under_threads:     0,
            land_threads:      0,
            map_threads:       0,
            pipeline_workers:  0,
            land_skip:         false,
            card_awake:        false,
            copyback_full:     false,
            early_textures_ms: 0,
            power_plan_high:   true,   // on by default — small free win
            game_mode_off:     true,   // on by default — Game Mode hurts translation layers
            _update_repo_compat: String::new(),
            override_primary_repo: None,
            override_backup_repo:  None,
            fallback_only:     false,
            dstorage_io:       "direct".into(),
            verbose_diagnostics: false,
            skip_mesh_dispatches: false,
            async_submit:      false,
            indirect_rest:     false,
            d3d12_adapter:     String::new(),
            walls_trace:       false,
            mods:              false,
            dismissed_banners: Vec::new(),
            hw_gpu:            String::new(),
            hw_cpu:            String::new(),
            hw_ram:            String::new(),
            preset:            String::new(),
            framegen:          0,
            fg_type:           "auto".into(),
            platform:          String::new(),
            linux_dir:         String::new(),
        }
    }
}

impl Config {
    fn path() -> PathBuf {
        let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
        PathBuf::from(base).join("ViceRecompile").join("config.json")
    }
    fn load() -> Self {
        let mut cfg: Self = std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        // Single backend: always the Vice.exe next to the launcher, so a stale
        // Vice-V<N>.exe path from an older config can't win.
        cfg.vice_exe = find_bundled_vice();
        cfg
    }
    fn save(&self) -> std::io::Result<()> {
        let p = Self::path();
        if let Some(dir) = p.parent() { std::fs::create_dir_all(dir)?; }
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, &p)
    }
}

// --- status ---------------------------------------------------------------

#[derive(Serialize)]
struct Status {
    game_exe: String,
    game_exists: bool,
    game_size: Option<u64>,
    game_data_dir: String,
    game_data_dir_exists: bool,
    /// Actual on-disk count of the compatibility layer's shader-cache files.
    /// Each file holds many translated shaders packed together.
    cache_shaders: u64,
    /// On-disk count of pipeline-cache files (populated only after at least
    /// one real play session and a `warm --used` pass).
    cache_pipelines: u64,
    preset: String,
    framegen: u32,
    fg_type: String,
    dualsense_mode: String,
    thin_threads: u32,
    under_threads: u32,
    land_threads: u32,
    map_threads: u32,
    pipeline_workers: u32,
    land_skip: bool,
    card_awake: bool,
    copyback_full: bool,
    early_textures_ms: u32,
    power_plan_high: bool,
    game_mode_off: bool,
    dstorage_io: String,
    verbose_diagnostics: bool,
    skip_mesh_dispatches: bool,
    async_submit: bool,
    indirect_rest: bool,
    d3d12_adapter: String,
    walls_trace: bool,
    mods: bool,
    dismissed_banners: Vec<String>,
    /// Hardware picker catalogue + user picks + what was auto-detected.
    hw_pick: (String, String, String),    // (gpu, cpu, ram)
    hw_detected: (String, String, String),
    hw_catalogue_gpus: Vec<String>,
    hw_catalogue_cpus: Vec<String>,
    hw_catalogue_rams: Vec<String>,
    /// NVIDIA Streamline SDK (DLSS Super Resolution + Frame Generation) status
    /// for V4. True when sl.interposer.dll exists in `<install>\streamline\` or
    /// `<install>\streamline\bin\x64\`. V4 auto-detects the folder on launch;
    /// without it, DLSS/FG stays off and V4 falls back to the title's upscaler.
    streamline_present: bool,
    /// System-state checks surfaced in the Settings "System check" panel.
    /// Each is detected per Status rebuild (every launch, every settings open).
    /// Values are (label, "ok"/"warn"/"unknown", hint for user).
    sys_check: Vec<(String, String, String)>,
    /// Last playtest session's frame-time stats, parsed from the backend's
    /// BENCH_CSV. None until a session has run at least once.
    last_session: Option<serde_json::Value>,
    /// Count of `kind=crashed` events in the last ~10 exit entries of
    /// launcher.log. When >= 2 and stability_mode / skip_mesh are both
    /// off, the UI surfaces a red nudge banner pointing at the §112
    /// "Apply ALL TDR mitigations" button. Zero when the log is fresh.
    recent_crashes: u32,
    vice_version: String,
    precache_completed: bool,
    /// The auto-detected bottleneck ("ram" | "cpu" | "gpu" | "balanced").
    hw_tier: &'static str,
    /// Windows Hardware-Accelerated GPU Scheduling state. Some(true)
    /// = on (desired), Some(false) = off (flag to user: measurable fps
    /// cost), None = couldn't tell (don't warn, don't block).
    hags_enabled: Option<bool>,
    /// Free GiB on the drive hosting the Vice cache dir. Pre-cache
    /// needs ~15-25 GB headroom for a full pass; the UI warns if this
    /// drops below 20. None = couldn't probe (don't warn).
    cache_free_gb: Option<u64>,
    /// Windows Game Mode on/off. Launcher prefers off for translation.
    game_mode_on: Option<bool>,
    /// Windows active Power Plan name ("High performance", "Balanced", …).
    active_power_plan: Option<String>,
    /// Whether the game data folder sits on an HDD (Some(true) = HDD,
    /// which cannot sustain streaming), Some(false) = SSD/NVMe, None
    /// = couldn't probe.
    game_dir_is_hdd: Option<bool>,
    /// NVIDIA driver version as "MAJ.MIN" string, or empty if no NVIDIA
    /// GPU / probe failed. UI warns when the major is below 537.
    nvidia_driver: String,
    /// Available physical RAM in GB at status probe. Falls under the
    /// UI warning threshold when the system is heavily loaded.
    free_ram_gb: Option<u64>,
    /// Windows build number (26100 = 24H2, 22631 = 23H2, 19045 = 22H2).
    /// Surfaced in the strip so support reports can spot OS-correlated
    /// issues at a glance.
    windows_build: Option<u32>,
    /// True when `game_scarlett_master.exe` is present inside
    /// `game_data_dir`. A dir that exists but lacks this file is an
    /// incomplete install — common after partial downloads or wrong-
    /// folder picks. UI surfaces a red banner.
    game_master_exe_present: bool,
    /// Which GPU-specific tuning profile will apply on the next Play.
    gpu_profile: &'static str,
    can_launch: bool,
    /// "windows" or "linux", after the auto choice.
    platform: String,
    linux_dir: String,
    /// The ViceLinux folder has a run.sh and the launcher runs under Wine.
    linux_ready: bool,
    under_wine: bool,
    version: String,
}

/// The newest status request; an older build that finishes later is dropped, so a stale page
/// never overwrites a fresh one.
static STATUS_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Builds the status on a worker thread and sends it to the page. Built on the window thread,
/// its probes (wmic, reg, nvidia-smi, folder counts) froze the whole window on every tab click
/// and every 15 s refresh (user report, 2026-12-08).
fn push_status(proxy: &EventLoopProxy<UserEvent>, cfg: Config) {
    use std::sync::atomic::Ordering::Relaxed;
    let n = STATUS_SEQ.fetch_add(1, Relaxed) + 1;
    let p = proxy.clone();
    std::thread::spawn(move || {
        let s = compute_status(&cfg);
        if STATUS_SEQ.load(Relaxed) == n {
            let _ = p.send_event(UserEvent::RunJs(js_call("onStatus", &s)));
        }
    });
}

fn compute_status(cfg: &Config) -> Status {
    let exe = Path::new(&cfg.game_exe);
    let (exists, size) = match exe.metadata() {
        Ok(m) if m.is_file() => (true, Some(m.len())),
        _ => (false, None),
    };
    let (cache_shaders, cache_pipelines) = vice_cache_counts();
    Status {
        game_exe: cfg.game_exe.clone(),
        game_exists: exists,
        game_size: size,
        game_data_dir: cfg.game_data_dir.clone(),
        game_data_dir_exists: Path::new(&cfg.game_data_dir).is_dir(),
        cache_shaders,
        cache_pipelines,
        preset: cfg.preset.clone(),
        framegen: cfg.framegen,
        fg_type: cfg.fg_type.clone(),
        dualsense_mode: if cfg.dualsense_mode.is_empty() { "auto".into() } else { cfg.dualsense_mode.clone() },
        thin_threads: cfg.thin_threads,
        under_threads: cfg.under_threads,
        land_threads: cfg.land_threads,
        map_threads: cfg.map_threads,
        pipeline_workers: cfg.pipeline_workers,
        land_skip: cfg.land_skip,
        card_awake: cfg.card_awake,
        copyback_full: cfg.copyback_full,
        early_textures_ms: cfg.early_textures_ms,
        power_plan_high: cfg.power_plan_high,
        game_mode_off: cfg.game_mode_off,
        dstorage_io: cfg.dstorage_io.clone(),
        verbose_diagnostics: cfg.verbose_diagnostics,
        skip_mesh_dispatches: cfg.skip_mesh_dispatches,
        async_submit: cfg.async_submit,
        indirect_rest: cfg.indirect_rest,
        d3d12_adapter: cfg.d3d12_adapter.clone(),
        walls_trace: cfg.walls_trace,
        mods: cfg.mods,
        dismissed_banners: cfg.dismissed_banners.clone(),
        hw_pick: (cfg.hw_gpu.clone(), cfg.hw_cpu.clone(), cfg.hw_ram.clone()),
        hw_detected: (detect_gpu_name(), detect_cpu_name(), format!("{} GB", ram_gb())),
        hw_catalogue_gpus: HW_GPUS.iter().map(|g| g.name.to_string()).collect(),
        hw_catalogue_cpus: HW_CPUS.iter().map(|c| c.name.to_string()).collect(),
        hw_catalogue_rams: HW_RAMS.iter().map(|r| r.name.to_string()).collect(),
        streamline_present: streamline_present(),
        sys_check: compute_sys_check(),
        last_session: load_last_session(),
        recent_crashes: recent_crash_count(10) as u32,
        vice_version: vice_version(&cfg.vice_exe),
        // Marker alone isn't enough — a user who manually wiped the
        // cache folder would still see a stale "done" flag. Require the
        // marker AND at least one shader file on disk.
        // Marker alone isn't enough — wiping the cache dir would leave
        // a stale "done" flag. Require marker AND shaders on disk.
        // Back-fill case: installs that pre-cached before §61 shipped
        // (marker never written) still have the shader cache; if it's
        // substantial (>500 shaders, well past prologue level), write
        // the marker so the UI stops nagging.
        precache_completed: {
            let marker = precache_marker_path().is_file();
            if !marker && cache_shaders > 500 {
                mark_precache_completed();
                true
            } else {
                // Trust marker alone — if it exists, user either ran the cache
                // or clicked "Already pre-cached". Wiping the cache resets it
                // via resetCache which also deletes the marker.
                marker
            }
        },
        hw_tier: hardware_tier(),
        hags_enabled: hags_enabled(),
        cache_free_gb: cache_free_gb(),
        game_mode_on: game_mode_on(),
        active_power_plan: active_power_plan(),
        game_dir_is_hdd: game_dir_is_hdd(&cfg.game_data_dir),
        free_ram_gb: free_ram_gb(),
        windows_build: windows_build(),
        nvidia_driver: nvidia_driver_version()
            .map(|(a, b)| format!("{a}.{b:02}"))
            .unwrap_or_default(),
        game_master_exe_present: (!cfg.game_exe.is_empty() && Path::new(&cfg.game_exe).is_file())
            || Path::new(&cfg.game_data_dir)
                .join("game_scarlett_master.exe")
                .is_file(),
        gpu_profile: gpu_profile(),
        can_launch: exists && (platform_of(cfg) != "linux" || linux_ready(cfg)),
        platform: platform_of(cfg).into(),
        linux_dir: cfg.linux_dir.clone(),
        linux_ready: linux_ready(cfg),
        under_wine: under_wine(),
        version: env!("CARGO_PKG_VERSION").into(),
    }
}

// --- launch ---------------------------------------------------------------

/// Check free disk space on the drive that holds a path. Returns Ok(free_mb)
/// or Err with a human-readable reason. Used to bail out before launch if the
/// shader cache or crash dumps would fill the disk.
#[cfg(windows)]
fn free_disk_mb(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lpDirectoryName: *const u16,
            lpFreeBytesAvailableToCaller: *mut u64,
            lpTotalNumberOfBytes: *mut u64,
            lpTotalNumberOfFreeBytes: *mut u64,
        ) -> i32;
    }
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut free: u64 = 0;
    let mut total: u64 = 0;
    let mut total_free: u64 = 0;
    unsafe {
        if GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut total_free) != 0 {
            Some(free / (1024 * 1024))
        } else { None }
    }
}

/// `extra` goes on Vice's command line after the launcher's own arguments (the AI tool's
/// per-run `--set`/`--menu`); `notify` receives the UI's `js_call` strings.
fn launch_game(cfg: &Config, extra: &[String], notify: impl Fn(String) + Clone + Send + 'static) -> std::io::Result<u32> {
    let stage = |msg: &str| notify(js_call("onLaunchStage", &serde_json::json!({"msg": msg})));
    let vice = Path::new(&cfg.vice_exe);
    let data = Path::new(&cfg.game_data_dir);
    // Preflight: every file or resource the launch depends on, checked here
    // with a clear reason instead of letting the translator die a few seconds in.
    stage("preflight: translation layer");
    if cfg.vice_exe.is_empty() || !vice.is_file() {
        // Common cause: upgraded from a multi-backend install and Vice.exe was
        // never placed. Re-running the latest installer is the clean fix.
        let expected = if cfg.vice_exe.is_empty() {
            "Vice.exe (next to the launcher)".to_string()
        } else {
            cfg.vice_exe.clone()
        };
        let msg = format!(
            "Compat backend not found at: {}\n\n\
             This usually means the installer never dropped the backend \
             exe, or an upgrade left stale files. Re-run the latest \
             ViceRecompile installer from https://github.com/ViceRecompile/ViceRecompile/releases/latest",
            expected
        );
        stage(&msg);
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, msg));
    }
    stage("preflight: game data dir");
    if cfg.game_data_dir.is_empty() || !data.is_dir() {
        let msg = format!("Game data directory not found: {}. Open Settings.", cfg.game_data_dir);
        stage(&msg);
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, msg));
    }
    stage("preflight: game exe");
    // The exe may sit beside the data folder (common build layout with
    // .rpf archives under a pack/ subfolder) OR inside it. Honour an explicit
    // Game executable setting first, fall back to data/game_scarlett_master.exe.
    let game_exe = if !cfg.game_exe.is_empty() && Path::new(&cfg.game_exe).is_file() {
        PathBuf::from(&cfg.game_exe)
    } else {
        data.join("game_scarlett_master.exe")
    };
    if !game_exe.is_file() {
        let msg = format!(
            "game_scarlett_master.exe not found. Looked at:\n  - Game executable setting: {}\n  - {}\\game_scarlett_master.exe\nSet the Game executable path in Settings, or point Game data folder at the folder that contains it.",
            if cfg.game_exe.is_empty() { "(not set)" } else { cfg.game_exe.as_str() },
            data.display()
        );
        stage(&msg);
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, msg));
    }
    #[cfg(windows)]
    {
        stage("preflight: disk space");
        if let Some(free_mb) = free_disk_mb(data) {
            if free_mb < 2048 {
                let msg = format!("Low disk space on {}: {} MB free. Need at least 2 GB for shader cache + crash dumps.", data.display(), free_mb);
                stage(&msg);
                return Err(std::io::Error::new(std::io::ErrorKind::Other, msg));
            }
        }
    }
    // System tweaks the user opted into (non-admin, no reboot).
    #[cfg(windows)]
    {
        if cfg.power_plan_high {
            // Windows High Performance power plan GUID.
            let _ = silent_cmd("powercfg").args(["/setactive", "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c"]).output();
            *POWER_PLAN.lock().unwrap() = None;
            stage("system: High Performance power plan");
        }
        if cfg.game_mode_off {
            // HKCU registry key, no admin. Game Mode often starves translation-layer threads.
            let _ = silent_cmd("reg").args([
                "add", r"HKCU\Software\Microsoft\GameBar",
                "/v", "AutoGameModeEnabled", "/t", "REG_DWORD", "/d", "0", "/f"
            ]).output();
            *GAME_MODE.lock().unwrap() = None;
            stage("system: Game Mode disabled");
        }
    }

    // Earlier launchers patched bytes into the game exe for the old backends.
    // Vice applies its own patches and refuses a non-retail exe for them, so
    // put the untouched copy back once, keeping the patched one beside it.
    stage("preflight: game exe");
    restore_retail_exe(&game_exe, &stage);

    // Stub DLL deployment: the game package misses two DLLs that the title's
    // import table expects. We ship stubs alongside the launcher at
    // <install>\stubs\ and copy them in whenever they're missing from game_dir.
    stage("preflight: stub DLLs");
    if let Ok(exe) = std::env::current_exe() {
        if let Some(stubs) = exe.parent().map(|p| p.join("stubs")) {
            for dll in ["XboxBvhBuilder.dll", "amd_fidelityfx_loader_xbox.dll"] {
                let dst = data.join(dll);
                let src = stubs.join(dll);
                if !dst.exists() && src.is_file() {
                    if let Err(e) = std::fs::copy(&src, &dst) {
                        stage(&format!("warning: could not deploy {}: {}", dll, e));
                    } else {
                        stage(&format!("deployed {} → game folder", dll));
                    }
                }
            }
        }
    }
    stage(&format!("preflight OK · VRAM {} MB", vram_mb()));
    stage(&format!("launch mode: Vice · {}", vice.display()));
    stage(&format!("game dir: {}", data.display()));
    stage("spawning Vice…");
    // `Vice.exe play`: Vice's own front end reads the F1 menu's saved settings,
    // applies its tested defaults, preloads shaders on a first start, then runs
    // the title. It clears every VICE_ variable but a few paths (`KEPT` in
    // apps/vice/src/play.rs), so switches go in as `--set` and preset rows as
    // `--menu` (this start's menu choices, over the saved ones).
    let mut cmd = Command::new(vice);
    cmd.arg("play").arg(&game_exe);
    if cfg.framegen >= 2 {
        cmd.arg("--framegen").arg(cfg.framegen.min(6).to_string())
           .arg("--fg-type").arg(if cfg.fg_type.is_empty() { "auto" } else { cfg.fg_type.as_str() });
    }
    if let Some(rows) = preset_rows(&cfg.preset) {
        cmd.arg("--menu").arg(format!("{}={}", bcenv!("MENU_PRESET"), cfg.preset));
        for (k, v) in rows { cmd.arg("--menu").arg(format!("{k}={v}")); }
        // MAX's 4K DLAA overfilled a 12 GB card (device removed, 12.1 of 11.0 GB, 2026-12-03). At
        // 1440p DLSS Quality the same preset ran 19.5 fps against 13-15 and held, boat mission, 4070.
        if cfg.preset == "max" && vram_mb() < 16000 {
            for (k, v) in [(bcenv!("MENU_RES"), "1440"), (bcenv!("MENU_DLSS"), "quality")] {
                cmd.arg("--menu").arg(format!("{k}={v}"));
            }
        }
    }
    let bench_csv = bench_csv_path();
    // Vice refuses an existing bench file.
    let _ = std::fs::remove_file(&bench_csv);
    if let Some(p) = bench_csv.parent() { let _ = std::fs::create_dir_all(p); }
    // VICE_HW_RT=1 always: Vice then serves XboxBvhBuilder.dll itself (DXR). Without it the
    // title loads the DLL from the game folder, which here is only our stub, and stops at an
    // int3 in Game Init (image+0x56abfa5, measured 2026-12-03 on the 4070 rig).
    let mut switches: Vec<(&str, String)> = vec![(bcenv!("BENCH_CSV"), bench_csv.to_string_lossy().into_owned()),
                                                 (bcenv!("HW_RT"), "1".into())];
    // Only the narrow copy-back skip: write-combined copies of 1 MB or more stay on the card with
    // hardware RT (Vice #214: copying them back stretched skinned clothes). High + HW RT, cell,
    // 4070/16 GB, 2026-12-03: 16.5 -> 20.4 fps, hair and lighting clean. Not the wider set
    // (UNIFIED_BACK classes, WC_PIECES, WC_NO_BACK_PC, a 1 KB floor): it blinked the lighting black
    // and drew hair as cones.
    if !cfg.copyback_full {
        for (k, v) in [(bcenv!("WC_NO_BACK_RT"), "1"), (bcenv!("WC_NO_BACK_MIN_BYTES"), "1048576")] {
            switches.push((k, v.into()));
        }
    }
    // On PCs under 32 GB the game commits more than the RAM; keeping ~56% of it resident stops
    // Windows trimming it to the page file (9 GB on 16 GB: +1 fps, fewer long stalls). Not under
    // 24 GB, beside the commit ballast below: 16 GB, 2026-12-07, with the 9 GB pin 1 of 2 runs lost
    // the card (TDR at 400 MB free RAM), without it 3 of 3 held at the same fps (21.8 vs 21.5).
    let ram = ram_gb();
    if (24..32).contains(&ram) { switches.push((bcenv!("KEEP_RAM_GB"), (ram * 9 / 16).to_string())); }
    // The title's stream pool (6,236 MB, mapped twice) halved on 16 GB PCs: boat, high, 4070/16 GB,
    // 2026-12-07: 4 of 4 runs without it died at Windows' commit limit (45.7 GB) after ~4 min, both
    // builds; 2 of 2 with 3072 held at a 42 GB commit charge, same fps (22), picture unchanged.
    // shortcut: 24-31 GB PCs not measured, so left at the title's own pool.
    if ram < 24 { switches.push((bcenv!("STREAM_BUDGET_MB"), "3072".into())); }
    // Windows grows the pagefile only when a commit fails at the limit, and the title's (or the
    // driver's) failed first: Vice grows it to 52 GB before the title loads (16 GB RAM + 36 GB
    // pagefile, under a 64 GB custom maximum and Windows' own 3x RAM) and gives it back as needed.
    if ram < 24 { switches.push((bcenv!("COMMIT_LIMIT_MB"), "52000".into())); }
    // ULTRA caps the card at 6 GB; on a 12 GB card that overfilled it (7.2 of 6.1 GB). Giving it
    // the card less ~1.8 GB: 23.6 -> 27.7 fps, 1% low 6.6 -> 10.5 (same scene as above).
    let vram = vram_mb();
    if cfg.preset == "ultra" && vram >= 8000 {
        switches.push((bcenv!("VRAM_BUDGET_MB"), (vram - 1800).to_string()));
        // ULTRA's 1536 MB for RT-read copies sent them to PC memory; Vice's own default back.
        switches.push((bcenv!("MEMORY_CARD_MB"), "4096".into()));
    } else if !cfg.preset.is_empty() && cfg.preset != "ultra" && (8000..16000).contains(&vram) {
        // Vice overshoots its budget by ~1-2 GB (render targets, RT, frame generation): at Windows'
        // 11 GB budget MAX hit 12.1 GB and lost the card; at 9 GB it peaked at 11.1 and held.
        switches.push((bcenv!("VRAM_BUDGET_MB"), (vram - 3300).to_string()));
    }
    match cfg.dualsense_mode.as_str() {
        "off"  => switches.push((bcenv!("DUALSENSE"), "0".into())),
        "both" => switches.push((bcenv!("DUALSENSE"), "1".into())),
        _ => {}
    }
    for (k, n) in [(bcenv!("THIN_THREADS"), cfg.thin_threads), (bcenv!("UNDER_THREADS"), cfg.under_threads),
                   (bcenv!("LAND_THREADS"), cfg.land_threads), (bcenv!("MAP_THREADS"), cfg.map_threads),
                   (bcenv!("PIPELINE_WORKERS"), cfg.pipeline_workers), (bcenv!("EARLY_TEXTURES_MS"), cfg.early_textures_ms)] {
        if n > 0 { switches.push((k, n.to_string())); }
    }
    for (k, on, v) in [(bcenv!("LAND_SKIP"), cfg.land_skip, "1"), (bcenv!("CARD_AWAKE"), cfg.card_awake, "1"),
                       (bcenv!("ASYNC_SUBMIT"), cfg.async_submit, "1"), (bcenv!("MESH_TEST"), cfg.skip_mesh_dispatches, "skip"),
                       (bcenv!("D3D12_DRED"), cfg.verbose_diagnostics, "1"), (bcenv!("INDIRECT_REST"), cfg.indirect_rest, "1"),
                       (bcenv!("WALLS_TRACE"), cfg.walls_trace, "1"), (bcenv!("MODS"), cfg.mods, "1")] {
        if on { switches.push((k, v.into())); }
    }
    if !cfg.dstorage_io.trim().is_empty() { switches.push((bcenv!("DSTORAGE_IO"), cfg.dstorage_io.trim().into())); }
    for (k, v) in &switches { cmd.arg("--set").arg(format!("{k}={v}")); }
    cmd.args(extra);
    cmd.current_dir(&cfg.game_data_dir)
        .env(bcenv!("HOME"), vice_home_dir())
        .env(bcenv!("GAME_DIR"), &cfg.game_data_dir)
        .env(bcenv!("CACHE_DIR"), backend_cache_dir())
        .env(bcenv!("DATA_DIR"),  vice_data_dir())
        // Hidden: Vice's console questions only run on a terminal.
        .stdin(Stdio::null());
    if !cfg.d3d12_adapter.trim().is_empty() { cmd.env(bcenv!("ADAPTER"), cfg.d3d12_adapter.trim()); }
    if let Some(sl) = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("streamline"))).filter(|d| d.is_dir()) {
        cmd.env(bcenv!("STREAMLINE_DIR"), sl);
    }

    // CREATE_NO_WINDOW (0x08000000) | HIGH_PRIORITY_CLASS (0x00000080): run
    // the compatibility layer headless and give it elevated scheduling priority
    // so background apps + Vice's own compile threads don't fight the title
    // for CPU slices. Pure scheduling tweak — no visual impact.
    #[cfg(windows)] {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000080);
    }
    let marker_ok = precache_marker_path().is_file() && vice_cache_counts().0 > 0;
    log_event(&format!(
        "play: game={} vice={} vice_version={} preset={} dstorage_io={} precache_done={} free_ram_gb={} free_disk_gb={} win_build={} skip_mesh={}",
        &cfg.game_exe, &cfg.vice_exe,
        vice_version(&cfg.vice_exe),
        if cfg.preset.is_empty() { "f1" } else { cfg.preset.as_str() },
        &cfg.dstorage_io,
        marker_ok,
        free_ram_gb().map(|v| v.to_string()).unwrap_or_else(|| "?".into()),
        cache_free_gb().map(|v| v.to_string()).unwrap_or_else(|| "?".into()),
        windows_build().map(|v| v.to_string()).unwrap_or_else(|| "?".into()),
        cfg.skip_mesh_dispatches,
    ));
    let started = std::time::Instant::now();
    // Pipe Vice's stdout+stderr so the launcher's in-UI console can show them
    // live, and so a per-session log file survives if the game crashes (a
    // detached cmd window would vanish on crash).
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let pid = child.id();
    // Publish the pid before checking the flag so a Cancel can't fall between the two:
    // before this point stopGame had no pid to kill and the launch went ahead anyway.
    GAME_PID.store(pid, std::sync::atomic::Ordering::Relaxed);
    if STOP_FLAG.load(std::sync::atomic::Ordering::Relaxed) {
        let _ = child.kill();
        let _ = child.wait();
        GAME_PID.store(0, std::sync::atomic::Ordering::Relaxed);
        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "launch cancelled"));
    }
    let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let logs_dir = PathBuf::from(vice_data_dir()).join("logs");
    let _ = std::fs::create_dir_all(&logs_dir);
    let play_log_path = logs_dir.join(format!("play-{pid}-{ts}.log"));
    PLAY_LOG_PATH.lock().ok().map(|mut p| *p = Some(play_log_path.clone()));
    let play_log = std::sync::Arc::new(std::sync::Mutex::new(
        std::fs::OpenOptions::new().create(true).append(true).open(&play_log_path).ok()
    ));
    use std::io::{BufRead, BufReader, Write as _};
    for (stream_name, stream) in [("stdout", child.stdout.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>)),
                                   ("stderr", child.stderr.take().map(|s| Box::new(s) as Box<dyn std::io::Read + Send>))] {
        if let Some(s) = stream {
            let log_f = play_log.clone();
            let notify_s = notify.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(s).lines().flatten() {
                    if STOP_FLAG.load(std::sync::atomic::Ordering::Relaxed) { break; }
                    if let Ok(mut f) = log_f.lock() {
                        if let Some(ref mut file) = *f {
                            let _ = writeln!(file, "[{stream_name}] {line}");
                            let _ = file.flush();
                        }
                    }
                    let payload = serde_json::json!({"stream": stream_name, "line": line});
                    notify_s(js_call("onPlayLog", &payload));
                }
            });
        }
    }
    // Spawn the external log-tail window (PowerShell `Get-Content -Wait`): a
    // native, draggable, resizable OS window that auto-opens on Play and is
    // auto-killed on game exit or Stop.
    // The tool server (src/ai.rs) has no window, and the tail would inherit its stdout,
    // where JSON-RPC lives.
    #[cfg(windows)] if !ai::HEADLESS.load(std::sync::atomic::Ordering::Relaxed) {
        use std::os::windows::process::CommandExt;
        let log_s = play_log_path.display().to_string();
        let script = format!(
            "$Host.UI.RawUI.WindowTitle='Vice play log — {pid}'; Get-Content -Wait -Tail 50 -LiteralPath '{log_s}'"
        );
        if let Ok(tail_child) = Command::new("powershell")
            .args(["-NoProfile", "-NoLogo", "-NoExit", "-WindowStyle", "Normal", "-Command", &script])
            .creation_flags(0x00000010) // CREATE_NEW_CONSOLE
            .spawn()
        {
            TAIL_PID.store(tail_child.id(), std::sync::atomic::Ordering::Relaxed);
            // Detach: we don't wait on it; it ends when we taskkill its PID.
            std::mem::forget(tail_child);
        }
    }
    #[cfg(windows)] assign_to_job(JOB.load(std::sync::atomic::Ordering::Relaxed), pid);
    stage(&format!("process started pid={} — watching for exit", pid));

    let notify2 = notify.clone();
    std::thread::spawn(move || {
        let wait_result = child.wait();
        GAME_PID.store(0, std::sync::atomic::Ordering::Relaxed);
        // Close the external tail window when the game exits on its own.
        #[cfg(windows)] {
            let tpid = TAIL_PID.swap(0, std::sync::atomic::Ordering::Relaxed);
            if tpid != 0 {
                let _ = silent_cmd("taskkill").args(["/F", "/T", "/PID", &tpid.to_string()]).output();
            }
        }
        let elapsed = started.elapsed();
        let (code, reason) = match &wait_result {
            Ok(s) => (s.code(), None::<String>),
            Err(e) => (None, Some(e.to_string())),
        };
        // Stop is a taskkill (exit code 1): without this it was logged as a crash,
        // renamed the log to crashed-*, and auto-packaged a diagnostic bundle.
        let kind = if STOP_FLAG.load(std::sync::atomic::Ordering::Relaxed) {
            "stopped"
        } else if elapsed < std::time::Duration::from_secs(3) {
            "crashed_too_fast"
        } else if code.map(|c| c != 0).unwrap_or(true) {
            "crashed"
        } else {
            "exited"
        };
        log_event(&format!(
            "exit: pid={} kind={} seconds={} code={} err={}",
            pid,
            kind,
            elapsed.as_secs(),
            code.map(|c| c.to_string()).unwrap_or_else(|| "?".into()),
            reason.as_deref().unwrap_or("-"),
        ));
        // Self-healing: scavenge bad pipeline hashes from Vice's warm-bad.txt
        // and crashes.log, auto-merge into Config.extra_skip_pipelines so
        // the broken pipelines get NOPed on the next launch. Lets users
        // work around shader translation gaps (e.g. the user's "9 months ago"
        // cutscene renders wrong) without identifying the hash by hand.
        let added = scavenge_bad_pipelines();
        if added > 0 {
            log_event(&format!("skip_pipelines: auto-added {added} bad-pipeline hash(es) from Vice logs"));
        }
        // Rename the per-session play log so crashes keep a distinct name
        // the user can find in Settings → Open logs folder. Clean exits
        // keep the plain play-*.log name and get auto-pruned (14 days).
        let play_log = PLAY_LOG_PATH.lock().ok().and_then(|p| p.clone());
        if let Some(path) = play_log.as_ref() {
            if kind == "crashed" || kind == "crashed_too_fast" {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    let renamed = path.with_file_name(format!("crashed-{name}"));
                    let _ = std::fs::rename(path, &renamed);
                }
            }
            prune_old_play_logs();
        }
        // Parse the frame-time CSV the backend wrote and persist last-session
        // stats. V1 (Vice-Tay) writes 'frame,elapsed_ms,frame_ms,draws'; V2
        // (AnyXboxX) writes a different schema but with a frame-interval
        // column we also handle. Only runs when the file has rows beyond
        // the header, so V3/V4 sessions produce no stats (handled in UI).
        if let Some(stats) = parse_bench_csv(&bench_csv) {
            let _ = save_last_session(&stats);
            notify2(js_call("onBenchStats", &stats));
            log_event(&format!(
                "bench: avg_fps={:.1} p99_frame_ms={:.1} min_fps={:.1} frames={} duration_s={:.0}",
                stats.get("avg_fps").and_then(|v| v.as_f64()).unwrap_or(0.0),
                stats.get("p99_frame_ms").and_then(|v| v.as_f64()).unwrap_or(0.0),
                stats.get("min_fps").and_then(|v| v.as_f64()).unwrap_or(0.0),
                stats.get("frames").and_then(|v| v.as_u64()).unwrap_or(0),
                stats.get("duration_s").and_then(|v| v.as_f64()).unwrap_or(0.0),
            ));
        }
        let payload = serde_json::json!({
            "pid": pid,
            "exit_code": code,
            "ok": wait_result.is_ok(),
            "err": reason,
            "kind": kind,
            "seconds_alive": elapsed.as_secs(),
            "presents": serde_json::Value::Null,
            "crash_reason": serde_json::Value::Null,
        });
        notify2(js_call("onGameExit", &payload));
    });
    Ok(pid)
}

/// Path the frame-time CSV is written to during a session. Lives in the
/// launcher's cache dir so it survives a crash for post-mortem but is
/// overwritten every session. Both backend env vars point here.
fn bench_csv_path() -> PathBuf {
    let base = dirs_local_cache().unwrap_or_else(std::env::temp_dir);
    base.join("session-bench.csv")
}

/// Local cache base — %LOCALAPPDATA%\ViceRecompile\cache on Windows.
fn dirs_local_cache() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Ok(p) = std::env::var("LOCALAPPDATA") {
            return Some(PathBuf::from(p).join("ViceRecompile").join("cache"));
        }
    }
    None
}

/// Last-session stats file. Persists across launches so Settings can show
/// the most recent playtest result even after the launcher restarts.
fn last_session_path() -> PathBuf {
    let base = dirs_local_cache().unwrap_or_else(std::env::temp_dir);
    base.join("last-session.json")
}

fn save_last_session(stats: &serde_json::Value) -> std::io::Result<()> {
    let path = last_session_path();
    if let Some(p) = path.parent() { let _ = std::fs::create_dir_all(p); }
    std::fs::write(&path, serde_json::to_string_pretty(stats).unwrap_or_default())
}

fn load_last_session() -> Option<serde_json::Value> {
    let bytes = std::fs::read(last_session_path()).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Parse the frame-time CSV written by V1 (Vice-Tay) or V2 (AnyXboxX) and
/// return {frames, duration_s, avg_fps, min_fps, p99_frame_ms, one_pct_low_fps}.
/// Returns None if the file is missing, empty, or has no data rows.
///
/// shortcut: assumes the 'frame_ms' column is at a known offset; both
/// backends happen to put per-frame interval in the 3rd column today. If
/// that changes, header-sniff instead.
fn parse_bench_csv(path: &std::path::Path) -> Option<serde_json::Value> { parse_bench(path, 0.0, false) }

/// `tail_s` > 0 keeps only the last that many seconds of frames; `world_only` keeps rows
/// with at least `ai::WORLD_DRAWS` draws (in-world frames, not menus or load screens).
fn parse_bench(path: &std::path::Path, tail_s: f64, world_only: bool) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut lines = text.lines();
    let header = lines.next()?;
    // Find which column holds the per-frame interval in ms. V1: "frame_ms"
    // (index 2). V2's header may differ — sniff for anything with 'ms' in
    // the column name that isn't 'elapsed'.
    let cols: Vec<&str> = header.split(',').collect();
    let ms_col = cols.iter().position(|c| {
        let c = c.trim().to_ascii_lowercase();
        (c.contains("frame_ms") || c == "ms" || (c.contains("ms") && !c.contains("elapsed"))) && !c.contains("avg")
    })?;
    let draws_col = cols.iter().position(|c| c.trim() == "draws");
    let mut intervals: Vec<f64> = Vec::new();
    for line in lines {
        let parts: Vec<&str> = line.split(',').collect();
        if parts.len() <= ms_col { continue; }
        if world_only {
            let draws = draws_col.and_then(|i| parts.get(i)).and_then(|d| d.trim().parse::<u64>().ok()).unwrap_or(0);
            if draws < ai::WORLD_DRAWS { continue; }
        }
        if let Ok(ms) = parts[ms_col].trim().parse::<f64>() {
            if ms > 0.0 && ms < 2000.0 { intervals.push(ms); }
        }
    }
    if tail_s > 0.0 {
        let (mut kept_ms, mut first) = (0.0, intervals.len());
        while first > 0 && kept_ms < tail_s * 1000.0 { first -= 1; kept_ms += intervals[first]; }
        intervals.drain(..first);
    }
    if intervals.is_empty() { return None; }
    let frames = intervals.len() as u64;
    let total_ms: f64 = intervals.iter().sum();
    let duration_s = total_ms / 1000.0;
    let avg_frame_ms = total_ms / frames as f64;
    let avg_fps = 1000.0 / avg_frame_ms;
    let min_fps = 1000.0 / intervals.iter().cloned().fold(0.0_f64, f64::max).max(0.001);
    // p99 frame-time = slowest 1% of frames; used as "1% low fps" too.
    let mut sorted = intervals.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p99_idx = ((sorted.len() as f64) * 0.99) as usize;
    let p99_frame_ms = sorted.get(p99_idx.min(sorted.len() - 1)).copied().unwrap_or(0.0);
    let one_pct_low_fps = if p99_frame_ms > 0.0 { 1000.0 / p99_frame_ms } else { 0.0 };
    let median_frame_ms = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Some(serde_json::json!({
        "frames": frames,
        "duration_s": duration_s,
        "avg_fps": avg_fps,
        "min_fps": min_fps,
        "median_frame_ms": median_frame_ms,
        "p99_frame_ms": p99_frame_ms,
        "one_pct_low_fps": one_pct_low_fps,
        "when_unix": ts,
    }))
}

// --- ipc ------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum WinCmd { Min, Max, Close }

#[derive(Deserialize)]
struct Ipc { cmd: String, arg: Option<serde_json::Value> }

enum UserEvent { Min, Max, Close, RunJs(String) }

fn resolve(path: &str) -> Option<(Cow<'static, [u8]>, &'static str)> {
    // wry may hand us `/hero.png`, `localhost/hero.png`, or just `hero.png`
    // depending on the Windows WebView2 version. Match by suffix to survive
    // all of them.
    let p = path.trim_start_matches('/');
    if p.ends_with("hero.png") || p.ends_with("favicon.png") {
        return Some((Cow::Borrowed(HERO_PNG_BYTES), "image/png"));
    }
    if p.ends_with("banner.png") {
        return Some((Cow::Borrowed(BANNER_PNG_BYTES), "image/png"));
    }
    if p.is_empty() || p.ends_with("index.html") {
        return Some((Cow::Borrowed(INDEX_HTML.as_bytes()), "text/html; charset=utf-8"));
    }
    None
}

/// Serialize `value` to JSON, escape it for a single-arg JS call.
fn js_call(fn_name: &str, value: &impl Serialize) -> String {
    format!("window.{}({})", fn_name, serde_json::to_string(value).unwrap_or_else(|_| "null".into()))
}

/// Create a Win32 Job Object with KILL_ON_JOB_CLOSE so every child process we
/// spawn dies when the launcher process dies. Returned handle is stashed for
/// the launcher's lifetime; closing it kills the children.
#[cfg(windows)]
fn create_kill_on_close_job() -> isize {
    #[repr(C)] struct IoCounters { r: [u64; 6] }
    #[repr(C)] struct BasicLimitInfo { per_proc_user: i64, per_job_user: i64, flags: u32, min_ws: usize, max_ws: usize, active_proc_limit: u32, affinity: usize, priority: u32, sched: u32 }
    #[repr(C)] struct ExtendedLimitInfo { basic: BasicLimitInfo, io: IoCounters, proc_mem: usize, job_mem: usize, peak_proc_mem: usize, peak_job_mem: usize }
    extern "system" {
        fn CreateJobObjectW(sa: *const u8, name: *const u16) -> isize;
        fn SetInformationJobObject(job: isize, class: u32, info: *const u8, len: u32) -> i32;
    }
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job == 0 { return 0; }
        let mut info: ExtendedLimitInfo = std::mem::zeroed();
        info.basic.flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let _ = SetInformationJobObject(job, JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
            &info as *const _ as *const u8, std::mem::size_of::<ExtendedLimitInfo>() as u32);
        job
    }
}

#[cfg(windows)]
fn assign_to_job(job: isize, pid: u32) {
    if job == 0 { return; }
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
        fn AssignProcessToJobObject(job: isize, process: isize) -> i32;
        fn CloseHandle(h: isize) -> i32;
    }
    // PROCESS_SET_QUOTA | PROCESS_TERMINATE
    const ACCESS: u32 = 0x0100 | 0x0001;
    unsafe {
        let h = OpenProcess(ACCESS, 0, pid);
        if h == 0 { return; }
        let _ = AssignProcessToJobObject(job, h);
        CloseHandle(h);
    }
}

#[cfg(not(windows))]
fn create_kill_on_close_job() -> isize { 0 }
#[cfg(not(windows))]
fn assign_to_job(_job: isize, _pid: u32) {}

/// Single-instance guard via a named Win32 mutex. Returns Err(()) if another
/// launcher is already running (same user session). The mutex lives for the
/// lifetime of the returned handle; caller stashes it somewhere that outlives
/// main().
#[cfg(windows)]
fn acquire_single_instance_lock() -> Result<isize, ()> {
    use std::os::windows::ffi::OsStrExt;
    extern "system" {
        fn CreateMutexW(lpMutexAttributes: *const u8, bInitialOwner: i32, lpName: *const u16) -> isize;
        fn GetLastError() -> u32;
    }
    const ERROR_ALREADY_EXISTS: u32 = 183;
    let name: Vec<u16> = std::ffi::OsStr::new("Local\\ViceRecompile.SingleInstance")
        .encode_wide().chain(Some(0)).collect();
    unsafe {
        let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        if h == 0 { return Err(()); }
        if GetLastError() == ERROR_ALREADY_EXISTS { return Err(()); }
        Ok(h)
    }
}

/// Marker file written on pre-cache success. Status reads this to tell
/// the user (and future turns of the launcher) that a full Pre-cache
/// pass has been done at least once on this install. Playing without it
/// is the #1 cause of flickering geometry in complex scenes.
fn precache_marker_path() -> PathBuf {
    PathBuf::from(backend_cache_dir()).join("precache_done.marker")
}

fn mark_precache_completed() {
    let path = precache_marker_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, b"precache finished");
}

// --- vice pre-cache ----------------------------------------------------

/// Which layer of the cache we're building: shaders (RDNA2→DXIL translations),
/// pipelines (host D3D12 PSOs the game has already drawn with), or both.
#[derive(Clone, Copy)]
enum CacheMode { Shaders, Pipelines, All }

impl CacheMode {
    fn kind(self) -> &'static str {
        match self { Self::Shaders => "shaders", Self::Pipelines => "pipelines", Self::All => "all" }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Shaders   => "Pre-caching shaders",
            Self::Pipelines => "Pre-caching pipelines",
            Self::All       => "Pre-caching everything",
        }
    }
}

/// Spawn Vice.exe for a pre-cache pass, parse its stdout, publish progress
/// over IPC. Both shaders and warm subcommands are resumable by design (they
/// skip what's already cached) — nothing here tracks that explicitly.
fn run_vice_cache(mode: CacheMode, cfg: Config, cache_state: Arc<Mutex<CacheStatus>>, proxy: EventLoopProxy<UserEvent>) {
    {
        let mut st = cache_state.lock().unwrap();
        st.running = true; st.done = 0; st.total = 0;
        st.line = format!("{}…", mode.label());
        st.eta_secs = None; st.last_result = None; st.pid = 0;
        st.save();
    }
    std::thread::spawn(move || {
        let kind = mode.kind();
        let cs_p = cache_state.clone();
        let proxy_p = proxy.clone();
        let progress = move |done: u64, total: u64, line: &str, eta: Option<u64>| {
            {
                let mut st = cs_p.lock().unwrap();
                st.running = true; st.done = done; st.total = total;
                st.line = line.to_string(); st.eta_secs = eta;
                if done < 32 || done % 32 == 0 { st.save(); }
            }
            let _ = proxy_p.send_event(UserEvent::RunJs(js_call("onCacheProgress",
                &serde_json::json!({"done": done, "total": total, "line": line, "eta_secs": eta, "kind": kind}))));
        };
        let cs_f = cache_state.clone();
        let proxy_f = proxy.clone();
        let finish = move |ok: bool, code: &str, msg: &str| {
            let payload = serde_json::json!({"ok": ok, "code": code, "msg": msg, "kind": kind});
            {
                let mut st = cs_f.lock().unwrap();
                st.running = false; st.line = msg.to_string();
                st.last_result = Some(payload.clone()); st.pid = 0;
                st.save();
            }
            let _ = proxy_f.send_event(UserEvent::RunJs(js_call("onCacheDone", &payload)));
        };

        // Preflight.
        let vice = Path::new(&cfg.vice_exe);
        if cfg.vice_exe.is_empty() || !vice.is_file() {
            finish(false, "E_VICE_MISSING",
                   "Vice.exe not found. Open Settings and set its path. If this is a fresh install, re-run the installer so Vice.exe is placed next to the launcher.");
            return;
        }
        let game_dir = Path::new(&cfg.game_data_dir);
        if cfg.game_data_dir.is_empty() || !game_dir.is_dir() {
            finish(false, "E_GAME_DIR_MISSING",
                   "Game data directory not found. Open Settings and point it at the folder that contains the .rpf archives + game_scarlett_master.exe.");
            return;
        }
        // Pre-cache only needs the data dir; the exe may legitimately live beside
        // it (common split layout). Honour the explicit Game executable setting too.
        let exe_present = (!cfg.game_exe.is_empty() && Path::new(&cfg.game_exe).is_file())
            || game_dir.join("game_scarlett_master.exe").is_file();
        if !exe_present {
            finish(false, "E_GAME_EXE_MISSING",
                   "game_scarlett_master.exe not found in either the Game executable setting or the Game data folder. Re-check your Settings paths.");
            return;
        }
        // Pre-create the branded cache tree. Vice opens subdirs for append and
        // errors with "cannot find the path" (os error 3) if any are missing.
        let cache_root = PathBuf::from(backend_cache_dir());
        for sub in ["shaders", "pipelines", "images"] {
            if let Err(e) = std::fs::create_dir_all(cache_root.join(sub)) {
                finish(false, "E_CACHE_DIR_UNWRITABLE",
                       &format!("Could not create cache folder {}: {}. Check permissions on %LOCALAPPDATA%.",
                                cache_root.join(sub).display(), e));
                return;
            }
        }

        let cache_dir_s = backend_cache_dir();
        // Shader-scan root: the exe's parent folder when the user set an
        // explicit Game executable path, else the data folder. Some build
        // layouts put .rpf archives under a pack/ subfolder but the exe (and
        // often other shader-bearing files) sit in the parent — passing just
        // the data dir would miss every shader living above it and return 0.
        let scan_root = if !cfg.game_exe.is_empty() && Path::new(&cfg.game_exe).is_file() {
            Path::new(&cfg.game_exe).parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| cfg.game_data_dir.clone())
        } else {
            cfg.game_data_dir.clone()
        };
        if matches!(mode, CacheMode::Shaders | CacheMode::All) {
            progress(0, 0, "step 1/3 — translating every shader…", None);
            match run_vice_shaders(vice, &scan_root, &cache_dir_s, &progress, cache_state.clone()) {
                Ok(n) => progress(n, n, &format!("{} shaders translated", n), None),
                Err((code, msg)) => { finish(false, code, &msg); return; }
            }
            if matches!(mode, CacheMode::Shaders) {
                let n = cache_state.lock().unwrap().done;
                finish(true, "OK", &format!("Pre-cached {} shaders. Cache lives at %LOCALAPPDATA%\\ViceRecompile\\cache\\shaders and is reused on every launch.", n));
                return;
            }
        }

        // Whole-game sweep: build a basic D3D12 pipeline for every shader so
        // the NVIDIA driver caches its slow shader-compile step across the
        // whole game, not just scenes the player's reached.
        if matches!(mode, CacheMode::All) {
            progress(0, 0, "step 2/3 — pre-compiling every shader in the NVIDIA driver (longest step)…", None);
            if let Err((code, msg)) = run_vice_sweep(vice, &scan_root, &cache_dir_s, &progress, cache_state.clone()) {
                finish(false, code, &msg); return;
            }
        }

        progress(0, 0, "step 3/3 — warming pipelines from your play log…", None);
        match run_vice_pipelines(vice, &cfg.game_data_dir, &cache_dir_s, &progress, cache_state.clone()) {
            Ok(n) => {
                let msg = if n == 0 {
                    if matches!(mode, CacheMode::All) {
                        "Shaders translated + whole-game sweep done. No pipeline book yet — launch the game once and play; future Pre-cache runs warm what you drew with."
                    } else {
                        "No pipeline book to warm — launch the game once and play into the world first. The game records every pipeline it draws; this button then builds them up front."
                    }.to_string()
                } else if matches!(mode, CacheMode::All) {
                    format!("All done. {} pipelines warmed from your play log; whole-game shader sweep complete. Cache at %LOCALAPPDATA%\\ViceRecompile\\cache.", n)
                } else {
                    format!("{} pipelines warmed from your play log. Cache at %LOCALAPPDATA%\\ViceRecompile\\cache\\pipelines.", n)
                };
                if matches!(mode, CacheMode::All) { mark_precache_completed(); }
                invalidate_cache_counts();
                log_event(&format!("precache: completed ({})", mode.kind()));
                finish(true, "OK", &msg);
            }
            Err((code, msg)) => finish(false, code, &msg),
        }
    });
}

/// Run `Vice translate --pipelines <game_dir>`: for every shader in the game,
/// build a default D3D12 pipeline so the NVIDIA driver caches the slow
/// shader-compile step up front. No incremental progress: we show elapsed
/// seconds based on polling the shaders cache dir while the subprocess runs.
fn run_vice_sweep(
    vice: &Path,
    game_dir: &str,
    cache_dir: &str,
    progress: &dyn Fn(u64, u64, &str, Option<u64>),
    cache_state: Arc<Mutex<CacheStatus>>,
) -> Result<(), (&'static str, String)> {
    use std::io::{BufRead, BufReader};
    #[cfg(windows)] use std::os::windows::process::CommandExt;
    let mut cmd = Command::new(vice);
    cmd.arg("translate").arg("--pipelines").arg(game_dir)
        .env(bcenv!("GAME_DIR"), game_dir)
        .env(bcenv!("CACHE_DIR"), cache_dir)
        .env(bcenv!("DATA_DIR"),  vice_data_dir())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)] cmd.creation_flags(0x08000000);
    let mut child = cmd.spawn().map_err(|e| ("E_SPAWN_FAILED",
        format!("Could not start `Vice whole-game sweep`: {}. Antivirus may be blocking Vice.exe.", e)))?;
    #[cfg(windows)] assign_to_job(JOB.load(std::sync::atomic::Ordering::Relaxed), child.id());
    { let mut st = cache_state.lock().unwrap(); st.pid = child.id(); st.save(); }
    let started = std::time::Instant::now();
    let stderr_tail = Arc::new(Mutex::new(Vec::<String>::new()));
    let stail = stderr_tail.clone();
    if let Some(err) = child.stderr.take() {
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines().flatten() {
                let mut t = stail.lock().unwrap();
                t.push(line);
                let len = t.len();
                if len > 20 { t.drain(..len - 20); }
            }
        });
    }
    // Translate prints summaries at the end only, so drain stdout into the void
    // while polling shader-cache growth for user-facing progress. The sweep
    // runs ~10-30 min on an older rig, so give elapsed-seconds feedback every
    // few seconds by walking the shaders dir.
    let out_handle = child.stdout.take();
    let cs_poll = cache_state.clone();
    let stop_poll = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sp = stop_poll.clone();
    let shaders_dir = PathBuf::from(cache_dir).join("shaders");
    let poll_thread = std::thread::spawn(move || {
        let base = shaders_dir;
        let start = std::time::Instant::now();
        while !sp.load(std::sync::atomic::Ordering::Relaxed) {
            let n = std::fs::read_dir(&base).map(|rd| rd.flatten().filter(|e| e.path().is_file()).count() as u64).unwrap_or(0);
            let secs = start.elapsed().as_secs();
            let line = format!("whole-game sweep — {} shader file(s) touched, {}s elapsed", n, secs);
            { let mut st = cs_poll.lock().unwrap();
              st.running = true; st.done = n; st.total = 0;
              st.line = line.clone(); st.eta_secs = None;
              if secs % 8 == 0 { st.save(); }
            }
            let _ = &base; // silence unused warning in non-windows paths
            std::thread::sleep(std::time::Duration::from_millis(2000));
        }
    });
    if let Some(out) = out_handle {
        for _line in BufReader::new(out).lines().flatten() {}
    }
    let status = child.wait();
    stop_poll.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = poll_thread.join();
    let elapsed = started.elapsed();
    let code = status.as_ref().ok().and_then(|s| s.code()).unwrap_or(-1);
    let tail = stderr_tail.lock().unwrap().join(" | ");
    if status.is_err() {
        return Err(("E_WAIT_FAILED",
            format!("`Vice whole-game sweep` could not be waited on: {:?}", status.err())));
    }
    if code != 0 {
        return Err(("E_SWEEP_NONZERO",
            format!("`Vice whole-game sweep` exited with code {} after {}s. stderr: {}",
                    code, elapsed.as_secs(),
                    if tail.is_empty() { "<none>".into() } else { tail })));
    }
    progress(0, 0, &format!("whole-game sweep complete in {}s", elapsed.as_secs()), None);
    Ok(())
}

fn run_vice_shaders(
    vice: &Path,
    game_dir: &str,
    cache_dir: &str,
    progress: &dyn Fn(u64, u64, &str, Option<u64>),
    cache_state: Arc<Mutex<CacheStatus>>,
) -> Result<u64, (&'static str, String)> {
    use std::io::{BufRead, BufReader};
    #[cfg(windows)] use std::os::windows::process::CommandExt;
    // shortcut: 25963 is this build's shader count, upgrade when the compatibility layer
    // publishes a progress-with-total emitter we can parse instead.
    const SHADERS_TOTAL_HINT: u64 = 25963;
    let mut cmd = Command::new(vice);
    cmd.arg("shaders").arg(game_dir);
    cmd
        .env(bcenv!("GAME_DIR"), game_dir)
        .env(bcenv!("CACHE_DIR"), cache_dir)
        .env(bcenv!("DATA_DIR"),  vice_data_dir())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)] cmd.creation_flags(0x08000000);
    let mut child = cmd.spawn().map_err(|e| ("E_SPAWN_FAILED",
        format!("Could not start `Vice shader pass`: {}. Antivirus may be blocking Vice.exe.", e)))?;
    #[cfg(windows)] assign_to_job(JOB.load(std::sync::atomic::Ordering::Relaxed), child.id());
    { let mut st = cache_state.lock().unwrap(); st.pid = child.id(); st.save(); }
    let started = std::time::Instant::now();
    let stderr_tail = Arc::new(Mutex::new(Vec::<String>::new()));
    let stail = stderr_tail.clone();
    if let Some(err) = child.stderr.take() {
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines().flatten() {
                let mut t = stail.lock().unwrap();
                t.push(line);
                let len = t.len();
                if len > 20 { t.drain(..len - 20); }
            }
        });
    }
    let mut final_count: u64 = 0;
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines().flatten() {
            if let Some((n, s)) = parse_shader_line(&line) {
                final_count = n;
                let eta = if n > 0 && s > 0.5 && n < SHADERS_TOTAL_HINT {
                    Some(((s / n as f64) * (SHADERS_TOTAL_HINT - n) as f64) as u64)
                } else { None };
                progress(n, SHADERS_TOTAL_HINT.max(n), &line, eta);
            }
        }
    }
    let status = child.wait();
    let elapsed = started.elapsed();
    let code = status.as_ref().ok().and_then(|s| s.code()).unwrap_or(-1);
    let tail = stderr_tail.lock().unwrap().join(" | ");
    if status.is_err() {
        return Err(("E_WAIT_FAILED",
            format!("`Vice shader pass` could not be waited on: {:?}", status.err())));
    }
    if code != 0 {
        return Err(("E_SHADERS_NONZERO",
            format!("`Vice shader pass` exited with code {} after {}s. stderr: {}",
                    code, elapsed.as_secs(),
                    if tail.is_empty() { "<none>".into() } else { tail })));
    }
    if final_count == 0 && elapsed < std::time::Duration::from_secs(2) {
        return Err(("E_SHADERS_EMPTY",
            format!("`Vice shader pass` exited in {}ms without translating anything. stderr: {}",
                    elapsed.as_millis(),
                    if tail.is_empty() { "<none>".into() } else { tail })));
    }
    Ok(final_count)
}

/// Parse the compatibility layer's shader progress line.
/// Mid: "{n} shaders in the cache, {s:.0} s"
/// End: "{n} shaders in the cache, {fail} do not translate, {s:.0} s"
fn parse_shader_line(line: &str) -> Option<(u64, f64)> {
    let rest = line.strip_suffix(" s")?;
    let n_end = rest.find(' ')?;
    let n: u64 = rest[..n_end].parse().ok()?;
    let after_n = &rest[n_end..];
    let tail = after_n.strip_prefix(" shaders in the cache,")?.trim();
    let secs_str = tail.rsplit_once(',').map(|(_, t)| t.trim()).unwrap_or(tail);
    let s: f64 = secs_str.parse().ok()?;
    Some((n, s))
}

fn run_vice_pipelines(
    vice: &Path,
    game_dir: &str,
    cache_dir: &str,
    progress: &dyn Fn(u64, u64, &str, Option<u64>),
    cache_state: Arc<Mutex<CacheStatus>>,
) -> Result<u64, (&'static str, String)> {
    use std::io::{BufRead, BufReader};
    #[cfg(windows)] use std::os::windows::process::CommandExt;
    let mut cmd = Command::new(vice);
    // --used warms the pipeline book prior play sessions wrote.
    cmd.arg("warm").arg("--used");
    cmd
        .env(bcenv!("GAME_DIR"), game_dir)
        .env(bcenv!("CACHE_DIR"), cache_dir)
        .env(bcenv!("DATA_DIR"),  vice_data_dir())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)] cmd.creation_flags(0x08000000);
    let mut child = cmd.spawn().map_err(|e| ("E_SPAWN_FAILED",
        format!("Could not start `Vice pipeline pass`: {}. Antivirus may be blocking Vice.exe.", e)))?;
    #[cfg(windows)] assign_to_job(JOB.load(std::sync::atomic::Ordering::Relaxed), child.id());
    { let mut st = cache_state.lock().unwrap(); st.pid = child.id(); st.save(); }
    let started = std::time::Instant::now();
    let stderr_tail = Arc::new(Mutex::new(Vec::<String>::new()));
    let stail = stderr_tail.clone();
    if let Some(err) = child.stderr.take() {
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines().flatten() {
                let mut t = stail.lock().unwrap();
                t.push(line);
                let len = t.len();
                if len > 20 { t.drain(..len - 20); }
            }
        });
    }
    let mut total: u64 = 0;
    let mut last_count: u64 = 0;
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines().flatten() {
            if total == 0 {
                if let Some(n) = parse_pipeline_startup(&line) {
                    total = n;
                    if total == 0 {
                        progress(0, 0, "No pipeline book yet — launch the game once to record which pipelines it draws, then run this again.", None);
                    } else {
                        progress(0, total, &line, None);
                    }
                    continue;
                }
            }
            if let Some((count, _t, s)) = parse_pipeline_progress(&line) {
                last_count = count;
                let eta = if s > 0.5 && count > 0 && total > count {
                    Some(((s / count as f64) * (total - count) as f64) as u64)
                } else { None };
                progress(count, total.max(count), &line, eta);
            }
        }
    }
    let status = child.wait();
    let elapsed = started.elapsed();
    let code = status.as_ref().ok().and_then(|s| s.code()).unwrap_or(-1);
    let tail = stderr_tail.lock().unwrap().join(" | ");
    if status.is_err() {
        return Err(("E_WAIT_FAILED",
            format!("`Vice pipeline pass` could not be waited on: {:?}", status.err())));
    }
    if code != 0 {
        // No pipeline book yet: Vice parses "0 to make" from the empty log,
        // then errors as it tries to open the (missing) output files. We've
        // already told the user to play once; treat non-zero + total==0 as
        // the "no book" state, not a real failure.
        if total == 0 {
            return Ok(0);
        }
        return Err(("E_WARM_NONZERO",
            format!("`Vice pipeline pass` exited with code {} after {}s. stderr: {}",
                    code, elapsed.as_secs(),
                    if tail.is_empty() { "<none>".into() } else { tail })));
    }
    Ok(last_count)
}

/// First line of pipeline pass: "{N} pipelines known, ... ; {M} to make, {J} processes".
/// We want M (actual work to do). 0 means the pipeline book is empty.
fn parse_pipeline_startup(line: &str) -> Option<u64> {
    let (lhs, rhs) = line.split_once("; ")?;
    if !lhs.contains("pipelines known") { return None; }
    let make_end = rhs.find(" to make")?;
    rhs[..make_end].trim().parse().ok()
}

/// Progress line of pipeline pass: "{count} of {total}, {s:.0} s".
fn parse_pipeline_progress(line: &str) -> Option<(u64, u64, f64)> {
    let rest = line.strip_suffix(" s")?;
    let (count_s, after) = rest.split_once(" of ")?;
    let (total_s, secs_s) = after.split_once(", ")?;
    Some((count_s.parse().ok()?, total_s.parse().ok()?, secs_s.parse().ok()?))
}

/// Count the pre-cache files on disk — the true source of "is it cached?".
/// `shaders/` and `pipelines/` are the two layers the UI surfaces. Cached
/// for 5 seconds to shave redundant dir walks during the 15 s auto-refresh.
/// Call [`invalidate_cache_counts`] after any filesystem write (pre-cache
/// run or reset) so the UI reflects it immediately.
fn vice_cache_counts() -> (u64, u64) {
    fn count(dir: &Path) -> u64 {
        let mut n = 0u64;
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                if e.path().is_file() { n += 1; }
            }
        }
        n
    }
    const TTL: std::time::Duration = std::time::Duration::from_secs(5);
    if let Ok(cache) = CACHE_COUNTS.lock() {
        if let Some((t, counts)) = *cache {
            if t.elapsed() < TTL { return counts; }
        }
    }
    let base = PathBuf::from(backend_cache_dir());
    let fresh = (count(&base.join("shaders")), count(&base.join("pipelines")));
    if let Ok(mut cache) = CACHE_COUNTS.lock() {
        *cache = Some((std::time::Instant::now(), fresh));
    }
    fresh
}

static CACHE_COUNTS: std::sync::Mutex<Option<(std::time::Instant, (u64, u64))>> =
    std::sync::Mutex::new(None);

fn invalidate_cache_counts() {
    if let Ok(mut cache) = CACHE_COUNTS.lock() {
        *cache = None;
    }
}

/// ViceRecompile-branded on-disk cache root. Set as VICE_CACHE_DIR when
/// spawning the compatibility layer so the shader + pipeline caches land at
/// `%LOCALAPPDATA%\ViceRecompile\cache` instead of the upstream default.
fn vice_cache_dir() -> String {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| String::from("."));
    PathBuf::from(base).join("ViceRecompile").join("cache").to_string_lossy().into_owned()
}

/// The backend's own cache subfolder, kept apart from launcher files in the
/// cache root (input-replay.txt) so Reset cache can wipe it whole.
fn backend_cache_dir() -> String {
    PathBuf::from(vice_cache_dir()).join("backend").to_string_lossy().into_owned()
}

/// Launcher's own session log: `%LOCALAPPDATA%\ViceRecompile\launcher.log`.
/// Captures significant events (Play, pre-cache start/done, crash) with
/// ISO timestamps so support reports have more than ephemeral dock text.
fn launcher_log_path() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| String::from("."));
    PathBuf::from(base).join("ViceRecompile").join("launcher.log")
}

/// Scan Vice's `warm-bad.txt` + `crashes.log` for 16-hex-digit pipeline
/// hashes Vice couldn't translate or hit a hang on; merge the new ones
/// Delete clean-exit play logs older than 14 days. Crash logs (crashed-*
/// prefix) are never pruned — user keeps them until they manually delete.
fn prune_old_play_logs() {
    let dir = PathBuf::from(vice_data_dir()).join("logs");
    let now = std::time::SystemTime::now();
    let cutoff = std::time::Duration::from_secs(14 * 24 * 60 * 60);
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let path = e.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            if !name.starts_with("play-") || !name.ends_with(".log") { continue; }
            if let Ok(meta) = e.metadata() {
                if let Ok(modified) = meta.modified() {
                    if now.duration_since(modified).unwrap_or_default() > cutoff {
                        let _ = std::fs::remove_file(&path);
                    }
                }
            }
        }
    }
}

/// into Config.extra_skip_pipelines and save. Called from the game-exit
/// watcher so every session that uncovers a bad pipeline immediately
/// routes around it on the next launch. Returns count of newly-added
/// hashes (0 if nothing new or on any I/O failure — silent by design,
/// this is an optional healing path, not a hard dependency).
fn scavenge_bad_pipelines() -> usize {
    use std::collections::BTreeSet;
    let base = PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default());
    let warm_bad = base.join("ViceRecompile").join("cache").join("pipelines").join("warm-bad.txt");
    // warm-bad.txt is Vice's own sin-bin: one 16-hex hash per line, written
    // when the driver compiler hangs or crashes on that pipeline. Scoped to
    // this file only — crashes.log carries register dumps + DLL build hashes
    // that match the 16-hex shape but are NOT pipeline hashes (verified
    // 2026-11-27 on the primary test rig: crashes.log scan returned 4 false
    // positives including zero-registers + DLL-name hashes).
    let mut found: BTreeSet<String> = BTreeSet::new();
    if let Ok(text) = std::fs::read_to_string(&warm_bad) {
        for line in text.lines() {
            let t = line.trim();
            if t.len() == 16 && t.chars().all(|c| c.is_ascii_hexdigit()) {
                found.insert(t.to_ascii_lowercase());
            }
        }
    }
    if found.is_empty() { return 0; }
    // Read the live config, merge, save.
    let path = Config::path();
    let Ok(text) = std::fs::read_to_string(&path) else { return 0; };
    let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&text) else { return 0; };
    let current: BTreeSet<String> = json.get("extra_skip_pipelines")
        .and_then(|v| v.as_str())
        .map(|s| s.split(',').map(|t| t.trim().to_ascii_lowercase()).filter(|t| !t.is_empty()).collect())
        .unwrap_or_default();
    let new: Vec<String> = found.difference(&current).cloned().collect();
    if new.is_empty() { return 0; }
    let mut merged: Vec<String> = current.into_iter().collect();
    merged.extend(new.iter().cloned());
    merged.sort(); merged.dedup();
    json["extra_skip_pipelines"] = serde_json::Value::String(merged.join(","));
    let Ok(out) = serde_json::to_string_pretty(&json) else { return 0; };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, out).is_err() { return 0; }
    if std::fs::rename(&tmp, &path).is_err() { return 0; }
    new.len()
}

/// Count `kind=crashed` and `kind=crashed_too_fast` events in the last
/// `recent` exit lines of launcher.log. Used by the Status handler to
/// decide whether to nudge the user toward the TDR / Max Stability stack
/// when their recent play history shows a repeating crash pattern (most
/// commonly DXGI_ERROR_DEVICE_HUNG = TDR, fixed by §109 + §110 + §112).
/// shortcut: scans the last ~16 KB of the log; a longer-tail retrospect
/// isn't needed because the nudge is advisory and the §118 preset loader
/// handles intentional revert cases.
fn recent_crash_count(recent: usize) -> usize {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(launcher_log_path()) else { return 0; };
    let Ok(meta) = f.metadata() else { return 0; };
    let len = meta.len();
    let tail = len.min(16 * 1024);
    if f.seek(SeekFrom::Start(len - tail)).is_err() { return 0; }
    let mut buf = Vec::with_capacity(tail as usize);
    if f.read_to_end(&mut buf).is_err() { return 0; }
    let text = String::from_utf8_lossy(&buf);
    let mut exits: Vec<&str> = text.lines().filter(|l| l.contains("exit: ")).collect();
    if exits.len() > recent { exits = exits.split_off(exits.len() - recent); }
    exits.iter().filter(|l| l.contains("kind=crashed")).count()
}

/// Append one line to the launcher log, with a timestamp prefix. Silent
/// on failure (log not critical). First call per process writes a
/// session-start marker so support can cleanly separate Play attempts.
/// Rotates to `.old` when the file crosses 1 MiB so support can still
/// grab recent history without unbounded growth.
fn log_event(event: &str) {
    use std::io::Write;
    use std::sync::Once;
    static FIRST: Once = Once::new();
    const ROTATE_AT: u64 = 1 << 20;
    let path = launcher_log_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Rotate if over cap, then write the session-start marker. Both run
    // in the same `call_once` so a second call_once can't swallow one.
    FIRST.call_once(|| {
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.len() > ROTATE_AT {
                let old = path.with_extension("log.old");
                let _ = std::fs::rename(&path, &old);
            }
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "{ts}\t=== launcher session start (v{}) ===", env!("CARGO_PKG_VERSION"));
        }
    });
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut f| writeln!(f, "{ts}\t{event}"));
}

/// Per-title save-data root, kept separate from the rebuildable cache.
fn vice_data_dir() -> String {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| String::from("."));
    PathBuf::from(base).join("ViceRecompile").join("data").to_string_lossy().into_owned()
}

/// The single compat backend (Darner's `darner.exe`, shipped as Vice.exe)
/// next to the launcher. Empty when missing; launch preflight reports it.
fn find_bundled_vice() -> String {
    std::env::current_exe().ok()
        .and_then(|exe| exe.parent().map(|d| d.join("Vice.exe")))
        .filter(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Vice's home (`VICE_HOME`): its F1 settings file, logs and downloaded SDKs.
fn vice_home_dir() -> String {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| String::from("."));
    PathBuf::from(base).join("ViceRecompile").join("home").to_string_lossy().into_owned()
}

/// Puts back the game exe from before older launchers patched it (`.orig`,
/// else `.pre-vice.bak`), once; the patched one is kept as `.vice-patched`.
fn restore_retail_exe(exe: &Path, stage: &dyn Fn(&str)) {
    let with = |ext: &str| PathBuf::from(format!("{}{ext}", exe.display()));
    let kept = with(".vice-patched");
    if kept.exists() { return; }
    let Some(clean) = [".orig", ".pre-vice.bak"].into_iter().map(with).find(|p| p.is_file()) else { return };
    if let Err(e) = std::fs::rename(exe, &kept) {
        stage(&format!("warning: could not set the patched game exe aside: {e}"));
        return;
    }
    if let Err(e) = std::fs::copy(&clean, exe) {
        let _ = std::fs::rename(&kept, exe); // never leave the title without its exe
        stage(&format!("warning: could not restore the unpatched game exe: {e}"));
        return;
    }
    stage(&format!("restored the unpatched game exe from {} (patched copy kept as {})", clean.display(), kept.display()));
}

/// Graphics presets, lowest first, as Vice's F1 menu names them.
const PRESETS: [&str; 6] = ["ultra", "low", "medium", "high", "veryhigh", "max"];

/// The rows each Vice preset sets: a copy of `PRESETS` in
/// crates/vice-gpu/src/host/menu.rs (keep the two in step). An empty value
/// clears the row. None for no preset (the F1 menu's saved choice stands).
fn preset_rows(preset: &str) -> Option<[(&'static str, &'static str); 10]> {
    let (console, s_res, x_res, dlss, rt) = match preset {
        // RT is hardware in every preset: see the VICE_HW_RT note in launch_game.
        "ultra"    => ("series-s", "540", "1080to1440", "performance", "hardware"),
        "low"      => ("series-s", "540", "1080to1440", "performance", "hardware"),
        "medium"   => ("series-s", "720", "1080to1440", "quality",     "hardware"),
        "high"     => ("series-x", "720", "1080to1440", "quality",     "hardware"),
        "veryhigh" => ("series-x", "720", "1440",       "dlaa",        "hardware"),
        "max"      => ("series-x", "720", "4k",         "dlaa",        "hardware"),
        _ => return None,
    };
    let (ambient, on, painted, textures) = match preset {
        "ultra" => ("", "", "", "low"),
        "low" => ("0.8", "1", "", "half"),
        "medium" => ("0.8", "1", "", ""),
        "high" => ("0.8", "1", "", "medium"),
        "veryhigh" => ("0.8", "1", "", ""),
        _ => ("0.8", "1", "4", ""),
    };
    Some([
        (bcenv!("MENU_CONSOLE"), console), (bcenv!("MENU_S_RES"), s_res), (bcenv!("MENU_RES"), x_res),
        (bcenv!("MENU_DLSS"), dlss), (bcenv!("MENU_RT"), rt), (bcenv!("AMBIENT"), ambient),
        (bcenv!("AMBIENT_SPECULAR"), on), (bcenv!("AMBIENT_AIR"), on), (bcenv!("PAINTED_EVERY"), painted),
        (bcenv!("TEXTURE_QUALITY"), textures),
    ])
}

/// The preset the hardware picker recommends: from the GPU's tuned render
/// scale, capped by video memory and system RAM. Never MAX (4K with hardware
/// ray tracing is the user's own pick). A 0.9 card (RTX 4070 class) gets
/// MEDIUM, Series S with full textures: on an RTX 4070 no Series X setting
/// held 30 fps on the boat route (best 26.0, high with DLSS ultra
/// performance, 2026-12-07), and every lower preset cuts textures. MEDIUM
/// needs 10 GB of video memory for its full textures.
fn recommended_preset(g: Option<&GpuHw>, r: Option<&RamHw>) -> &'static str {
    let Some(g) = g else { return "medium" };
    let mut i: usize = match g.render_scale {
        s if s <= 0.5  => 0,
        s if s <= 0.65 => 1,
        s if s <= 0.75 => 2,
        s if s <= 0.9  => 2,
        _ => 4,
    };
    if g.vram_mb < 10240 { i = i.min(1); }
    if let Some(r) = r { if r.gb < 12 { i = i.min(1); } else if r.gb < 16 { i = i.min(2); } }
    PRESETS[i]
}

// --- Linux platform (ViceLinux: run.sh under Proton/Wine) -------------------
// The launcher itself runs under Wine there. Wine maps / to Z:, and runs a file
// starting with `#!` as a native program, so run.sh is started straight from here.
// Wine gives no process handle for a native child: the run is handed off, not watched.

/// The launcher runs under Wine (Linux): only there is Linux's /proc on Z:.
fn under_wine() -> bool {
    Path::new(r"Z:\proc\self\status").exists()
}

fn platform_of(cfg: &Config) -> &'static str {
    match cfg.platform.as_str() {
        "linux" => "linux",
        "windows" => "windows",
        _ if under_wine() => "linux",
        _ => "windows",
    }
}

/// A path as Linux sees it: `Z:\home\a` → `/home/a`; `/home/a` stays. None for other drives.
fn unix_path(p: &str) -> Option<String> {
    let p = p.trim().trim_end_matches(['\\', '/']);
    if p.starts_with('/') { return Some(p.to_string()); }
    let rest = p.strip_prefix("Z:").or_else(|| p.strip_prefix("z:"))?;
    Some(if rest.is_empty() { "/".into() } else { rest.replace('\\', "/") })
}

/// The same path as Wine's Windows side opens it: `/home/a` → `Z:\home\a`.
fn wine_path(p: &str) -> PathBuf {
    match unix_path(p) {
        Some(u) => PathBuf::from(format!("Z:{}", u.replace('/', "\\"))),
        None => PathBuf::from(p),
    }
}

fn linux_ready(cfg: &Config) -> bool {
    under_wine() && !cfg.linux_dir.trim().is_empty() && wine_path(&cfg.linux_dir).join("run.sh").is_file()
}

/// run.sh settings for one of our presets (run.sh takes `NAME=value` after the mode).
/// shortcut: picked by hand from ViceLinux's README (profile, output size, ray tracing);
/// revisit if ViceLinux grows presets of its own.
fn linux_preset_args(preset: &str) -> Vec<String> {
    let (console, output, rt) = match preset {
        "ultra"    => ("series-s", "1280x720",  "0"),
        "low"      => ("series-s", "1664x936",  "0"),
        "medium"   => ("series-s", "1920x1080", "0"),
        "high"     => ("series-x", "1920x1080", "0"),
        "veryhigh" => ("series-x", "2560x1440", "1"),
        "max"      => ("series-x", "3840x2160", "1"),
        _ => return Vec::new(),
    };
    vec![format!("CONSOLE={console}"), format!("{}={output}", bcenv!("OUTPUT")), format!("{}={rt}", bcenv!("BVH_BUILDER"))]
}

/// Points run.conf's `GAME=` at the game folder: run.sh reads it before its arguments.
fn set_run_conf_game(linux_dir: &Path, game: &str) -> std::io::Result<()> {
    let conf = linux_dir.join("run.conf");
    let line = format!("GAME='{}'", game.replace('\'', r"'\''"));
    let old = std::fs::read_to_string(&conf).unwrap_or_default();
    let mut done = false;
    let mut out: Vec<String> = old.lines().map(|l| {
        if !done && l.trim_start().starts_with("GAME=") { done = true; line.clone() } else { l.to_string() }
    }).collect();
    if !done { out.insert(0, line); }
    std::fs::write(&conf, out.join("\n") + "\n")
}

/// Starts `run.sh <mode>` (play, shaders or warm) in the ViceLinux folder.
fn spawn_linux(cfg: &Config, mode: &str) -> std::io::Result<()> {
    let fail = |m: String| Err(std::io::Error::new(std::io::ErrorKind::NotFound, m));
    if !under_wine() {
        return fail("The Linux platform only works when the launcher runs on Linux (under Proton or Wine). On Windows, pick Windows 10 / 11.".into());
    }
    if !linux_ready(cfg) {
        return fail(format!("No run.sh in the ViceLinux folder ({}). Pick the folder you ran ./setup.sh in.", cfg.linux_dir));
    }
    let Some(game) = unix_path(&cfg.game_data_dir) else {
        return fail(format!("The game folder must be on Linux's file system (a Z:\\ path): {}", cfg.game_data_dir));
    };
    let dir = wine_path(&cfg.linux_dir);
    set_run_conf_game(&dir, &game)?;
    let mut cmd = Command::new(dir.join("run.sh"));
    cmd.arg(mode).current_dir(&dir).stdin(Stdio::null());
    if mode == "play" { cmd.args(linux_preset_args(&cfg.preset)); }
    log_event(&format!("linux: run.sh {mode} dir={} game={game} preset={}", cfg.linux_dir, cfg.preset));
    cmd.spawn().map(drop)
}

fn main() -> wry::Result<()> {
    // The AI optimiser's halves that Claude Code starts (src/ai.rs); no window, no lock.
    match std::env::args().nth(1).as_deref() {
        Some("mcp") => { ai::mcp(); return Ok(()); }
        Some("ai-stop-hook") => { ai::stop_hook(); return Ok(()); }
        Some("benchmark") => {
            ai::HEADLESS.store(true, std::sync::atomic::Ordering::Relaxed);
            let r = ai::benchmark(30.0, |m| println!("{m}"));
            println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
            return Ok(());
        }
        _ => {}
    }
    // --autoplay fires the Play action right after the window and webview come
    // up; used for scripted end-to-end tests of the launcher -> translation
    // layer -> game chain without a human click.
    let autoplay = std::env::args().any(|a| a == "--autoplay");

    // Single-instance: another ViceRecompile is already running (likely minimized
    // to tray) — exit silently. shortcut: no IPC to raise the existing window;
    // upgrade to a named pipe `show` signal if users complain.
    #[cfg(windows)]
    let _single_instance_handle = match acquire_single_instance_lock() {
        Ok(h) => Some(h),
        Err(_) => {
            // Second launcher clicked — bail. User should look in the tray.
            return Ok(());
        }
    };

    // Orphan compatibility-layer cleanup: if the launcher crashed or was force-killed last run,
    // a compatibility-layer process may still be holding the game process and GPU resources. We're the
    // single instance, so anything running now is a leftover — reap it.
    #[cfg(windows)]
    {
        // Prior compatibility-layer orphans (users upgrading from older ViceRecompile builds) + current
        // translator orphan: both get reaped.
        let _ = silent_cmd("taskkill").args(["/F", "/IM", "xcl.exe"]).output();
        // An AI-driven run belongs to the tool server's process, not to a dead launcher.
        if !ai::ai_game_alive() {
            let _ = silent_cmd("taskkill").args(["/F", "/IM", "Vice.exe"]).output();
        }
    }

    // Job Object with KILL_ON_JOB_CLOSE: every compatibility-layer process we spawn gets assigned to this
    // job, so if the launcher dies (crash, force-kill) all children die with it
    // — no more silent orphans holding the GPU.
    #[cfg(windows)]
    let job_handle = create_kill_on_close_job();
    #[cfg(windows)]
    JOB.store(job_handle, std::sync::atomic::Ordering::Relaxed);

    let event_loop: EventLoop<UserEvent> = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy: EventLoopProxy<UserEvent> = event_loop.create_proxy();

    let window = WindowBuilder::new()
        .with_title("ViceRecompile")
        .with_inner_size(LogicalSize::new(1440.0, 860.0))
        .with_min_inner_size(LogicalSize::new(900.0, 560.0))
        .with_resizable(true)
        .build(&event_loop)
        .expect("window");
    let window = Arc::new(window);

    // Shared config: loaded from disk at startup, rewritten on settings changes.
    let config = Arc::new(Mutex::new(Config::load()));

    // Shared shader-cache state so the UI can resync when restored from tray.
    // Also loaded from disk so a previous run's progress survives launcher
    // restart; validate_running inside CacheStatus::load() handles orphans.
    let cache_status = Arc::new(Mutex::new(CacheStatus::load()));

    // Build the system tray with a Show + Quit menu. Closing the window hides
    // it to tray; the running cache process (if any) keeps going.
    let tray_menu = Menu::new();
    let mi_show = MenuItem::new("Show", true, None);
    let mi_hide = MenuItem::new("Hide", true, None);
    let mi_quit = MenuItem::new("Quit (stops cache)", true, None);
    let _ = tray_menu.append_items(&[&mi_show, &mi_hide, &PredefinedMenuItem::separator(), &mi_quit]);
    let tray = TrayIconBuilder::new()
        .with_tooltip("ViceRecompile")
        .with_icon(load_tray_icon())
        .with_menu(Box::new(tray_menu))
        .build();
    let show_id = mi_show.id().clone();
    let hide_id = mi_hide.id().clone();
    let quit_id = mi_quit.id().clone();
    // Tray event channels — polled on each event-loop tick.
    let menu_rx = MenuEvent::receiver();
    let tray_rx = TrayIconEvent::receiver();

    if autoplay {
        let cfg = config.lock().unwrap().clone();
        let proxy2 = proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(600));
            let _ = launch_game(&cfg, &[], move |js| { let _ = proxy2.send_event(UserEvent::RunJs(js)); });
        });
    }

    // Each hardware probe starts a slow tool (wmic, powershell, nvidia-smi, reg), and in turn
    // they made the first status wait for their sum; run at once they cost only the slowest.
    {
        let game_dir = config.lock().unwrap_or_else(|e| e.into_inner()).game_data_dir.clone();
        std::thread::spawn(move || { game_dir_is_hdd(&game_dir); });
        let probes: [fn(); 7] = [
            || { detect_gpu_name(); }, || { detect_cpu_name(); }, || { vram_mb(); },
            || { nvidia_driver_version(); }, || { compute_sys_check(); },
            || { active_power_plan(); game_mode_on(); }, || { hags_enabled(); },
        ];
        for probe in probes { std::thread::spawn(probe); }
    }

    let ipc_cfg = config.clone();
    let ipc_proxy = proxy.clone();
    let ipc_cache = cache_status.clone();
    let webview = WebViewBuilder::new()
        .with_custom_protocol("app".into(), |_id, request| {
            match resolve(request.uri().path()) {
                Some((bytes, mime)) => Response::builder()
                    .header("Content-Type", mime)
                    .header("Access-Control-Allow-Origin", "*")
                    .body(bytes).unwrap(),
                None => Response::builder().status(404)
                    .body(Cow::Borrowed(b"not found" as &[u8])).unwrap(),
            }
        })
        .with_background_color((10, 11, 13, 255)) // no white flash before the boot screen paints
        .with_url("app://localhost/index.html")
        .with_ipc_handler(move |req| {
            let Ok(msg) = serde_json::from_str::<Ipc>(req.body()) else { return; };
            match msg.cmd.as_str() {
                "status" => push_status(&ipc_proxy, ipc_cfg.lock().unwrap_or_else(|e| e.into_inner()).clone()),
                "play" if platform_of(&ipc_cfg.lock().unwrap()) == "linux" => {
                    let cfg = ipc_cfg.lock().unwrap().clone();
                    let payload = match spawn_linux(&cfg, "play") {
                        Ok(()) => serde_json::json!({"ok": true, "linux": true, "pid": 0}),
                        Err(e) => serde_json::json!({"ok": false, "err": e.to_string()}),
                    };
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onPlayResult", &payload)));
                }
                "cacheAll" | "cacheShaders" | "cachePipelines" if platform_of(&ipc_cfg.lock().unwrap()) == "linux" => {
                    // ViceLinux: `shaders` translates; pipelines are prepared by `warm` (and by the first play).
                    let (mode, kind) = if msg.cmd == "cachePipelines" { ("warm", "pipelines") } else { ("shaders", "shaders") };
                    let cfg = ipc_cfg.lock().unwrap().clone();
                    let payload = match spawn_linux(&cfg, mode) {
                        Ok(()) => serde_json::json!({"ok": true, "linux": true, "kind": kind,
                            "msg": format!("started on Linux: run.sh {mode}. Its output is in local/run/last.log in the ViceLinux folder.")}),
                        Err(e) => serde_json::json!({"ok": false, "code": "E_LINUX", "msg": e.to_string(), "kind": kind}),
                    };
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onCacheDone", &payload)));
                }
                "aiInfo" => {
                    let p = ipc_proxy.clone();
                    // `where claude` and the hardware probes shell out: keep them off the UI thread.
                    std::thread::spawn(move || { let _ = p.send_event(UserEvent::RunJs(js_call("onAiInfo", &ai::info()))); });
                }
                "aiStart" => {
                    let arg = msg.arg.clone().unwrap_or_default();
                    let r = match ai::start(&arg) { Ok(m) => serde_json::json!({"ok": true, "msg": m}), Err(e) => serde_json::json!({"ok": false, "err": e}) };
                    log_event(&format!("ai: start ok={}", r["ok"]));
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onAiStarted", &r)));
                }
                "benchmark" => {
                    let (p, c) = (ipc_proxy.clone(), ipc_cfg.clone());
                    std::thread::spawn(move || {
                        let say = |m: String| { let _ = p.send_event(UserEvent::RunJs(js_call("onBenchmarkProgress", &serde_json::json!(m)))); };
                        let r = ai::benchmark(30.0, say);
                        log_event(&format!("benchmark: picked {}", r["picked"]["preset"]));
                        *c.lock().unwrap_or_else(|e| e.into_inner()) = Config::load();
                        push_status(&p, c.lock().unwrap_or_else(|e| e.into_inner()).clone());
                        let _ = p.send_event(UserEvent::RunJs(js_call("onBenchmarkDone", &r)));
                    });
                }
                "aiStop" => {
                    let ok = ai::request_stop().is_ok();
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onAiStopped", &serde_json::json!({"ok": ok}))));
                }
                "aiPick" => {
                    let kind = msg.arg.as_ref().and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let picked = if kind == "claude" {
                        rfd::FileDialog::new().set_title("Pick claude.exe").add_filter("Claude Code", &["exe", "cmd"]).pick_file()
                    } else {
                        rfd::FileDialog::new().set_title("Pick the Vice source folder (with Cargo.toml)").pick_folder()
                    }.map(|p| p.display().to_string());
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onAiPicked", &serde_json::json!({"kind": kind, "path": picked}))));
                }
                "pickLinuxDir" => {
                    let picked = rfd::FileDialog::new()
                        .set_title("Pick your ViceLinux folder (the one with run.sh)")
                        .pick_folder()
                        .map(|p| p.display().to_string());
                    let payload = serde_json::json!({ "path": picked, "field": "linux_dir" });
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onPathPicked", &payload)));
                }
                "play" => {
                    // Refuse if pre-cache is still running: two compatibility-layer processes would
                    // race for the GPU and both crash. UI greys Play while bake is
                    // running, but the IPC guard prevents a race-click.
                    if ipc_cache.lock().unwrap().running {
                        let payload = serde_json::json!({"ok": false, "err": "Pre-cache is still running. Wait for it to finish, then press Play."});
                        let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onPlayResult", &payload)));
                        return;
                    }
                    static LAUNCHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                    if GAME_PID.load(std::sync::atomic::Ordering::Relaxed) != 0
                        || LAUNCHING.swap(true, std::sync::atomic::Ordering::Relaxed)
                    {
                        let payload = serde_json::json!({"ok": false, "err": "The game is already starting or running."});
                        let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onPlayResult", &payload)));
                        return;
                    }
                    // Reset here (not inside launch_game) so a Cancel during pre-flight survives until the spawn check.
                    STOP_FLAG.store(false, std::sync::atomic::Ordering::Relaxed);
                    let cfg = ipc_cfg.lock().unwrap().clone();
                    let proxy_l = ipc_proxy.clone();
                    // Off the UI thread: launch_game patches a ~120 MB exe and shells out. Run inline it
                    // froze the window, and every onLaunchStage arrived in one burst after it finished.
                    std::thread::spawn(move || {
                        let precache_missing = !precache_marker_path().is_file();
                        let p = proxy_l.clone();
                        let result = launch_game(&cfg, &[], move |js| { let _ = p.send_event(UserEvent::RunJs(js)); });
                        LAUNCHING.store(false, std::sync::atomic::Ordering::Relaxed);
                        let payload = match result {
                            Ok(pid) => serde_json::json!({
                                "ok": true,
                                "pid": pid,
                                "precache_warning": precache_missing.then_some(
                                    "No completed Pre-cache pass detected. Expect flickering geometry \
                                     and stutter in complex scenes (prison, store robbery). Run the \
                                     full Pre-cache + Play again for a clean session."
                                ),
                            }),
                            Err(e)  => serde_json::json!({"ok": false, "err": e.to_string()}),
                        };
                        let _ = proxy_l.send_event(UserEvent::RunJs(js_call("onPlayResult", &payload)));
                    });
                }
                "cancelCache" => {
                    // Force-kill the running compatibility-layer child. Vice's
                    // shaders + warm are resumable, so the half-done files on
                    // disk aren't a problem — next pre-cache run continues.
                    let pid = ipc_cache.lock().unwrap().pid;
                    #[cfg(windows)] if pid != 0 {
                        let _ = silent_cmd("taskkill").args(["/F", "/PID", &pid.to_string()]).output();
                    }
                }
                "stopGame" => {
                    // Kill the running game process. Job Object cascade catches
                    // any children Vice spawned. Config/caches untouched.
                    STOP_FLAG.store(true, std::sync::atomic::Ordering::Relaxed);
                    let pid = GAME_PID.load(std::sync::atomic::Ordering::Relaxed);
                    #[cfg(windows)] if pid != 0 {
                        let _ = silent_cmd("taskkill").args(["/F", "/T", "/PID", &pid.to_string()]).output();
                    }
                    #[cfg(windows)] {
                        let tpid = TAIL_PID.swap(0, std::sync::atomic::Ordering::Relaxed);
                        if tpid != 0 {
                            let _ = silent_cmd("taskkill").args(["/F", "/T", "/PID", &tpid.to_string()]).output();
                        }
                    }
                }
                "applyUpdate" => {
                    // Download the new installer and run it silently, then
                    // exit the launcher so the installer can replace in-use files.
                    if let Some(url) = msg.arg.as_ref().and_then(|v| v.as_str()) {
                        if url.starts_with("https://") {
                            let temp = std::env::var("TEMP").unwrap_or_else(|_| ".".into());
                            let dest = format!("{}\\ViceRecompile-update.exe", temp);
                            let proxy_u = ipc_proxy.clone();
                            let dest_c = dest.clone();
                            let url_c = url.to_string();
                            std::thread::spawn(move || {
                                let ok = silent_cmd("curl").args([
                                    "-sL", "--max-time", "120",
                                    "-H", "User-Agent: ViceRecompile-launcher",
                                    "-o", &dest_c, &url_c,
                                ]).status().map(|s| s.success()).unwrap_or(false);
                                if !ok {
                                    let _ = proxy_u.send_event(UserEvent::RunJs(js_call("onUpdateFailed",
                                        &serde_json::json!({"msg": "download failed"}))));
                                    return;
                                }
                                // Spawn the installer silently + close the launcher immediately.
                                #[cfg(windows)]
                                { let _ = Command::new(&dest_c).args([
                                    "/VERYSILENT", "/SUPPRESSMSGBOXES",
                                    "/CLOSEAPPLICATIONS", "/RESTARTAPPLICATIONS",
                                    "/CURRENTUSER",
                                ]).spawn(); }
                                std::process::exit(0);
                            });
                        }
                    }
                }
                "openUrl" => {
                    // Open an http/https URL in the user's default browser.
                    if let Some(url) = msg.arg.as_ref().and_then(|v| v.as_str()) {
                        if url.starts_with("http://") || url.starts_with("https://") {
                            #[cfg(windows)]
                            { let _ = silent_cmd("cmd").args(["/C", "start", "", url]).spawn(); }
                        }
                    }
                }
                "openWindowsSetting" => {
                    // Open the appropriate Windows Settings page. User toggles
                    // the system-level setting themselves (no admin needed by us).
                    let target = msg.arg.as_ref().and_then(|v| v.as_str()).unwrap_or("");
                    let uri = match target {
                        "hags"    => "ms-settings:display-advancedgraphics",
                        "gaming"  => "ms-settings:gaming-gamemode",
                        "defender"=> "ms-settings:windowsdefender",
                        "power"   => "ms-settings:powersleep",
                        _ => "",
                    };
                    if !uri.is_empty() {
                        let _ = silent_cmd("cmd").args(["/C", "start", "", uri]).spawn();
                    } else if target == "visual_effects" {
                        let _ = Command::new("sysdm.cpl").arg(",3").spawn();
                    } else if target == "nvidia_cpl" {
                        // NVIDIA Control Panel is in Program Files, find it.
                        for p in [r"C:\Program Files\NVIDIA Corporation\Control Panel Client\nvcplui.exe",
                                  r"C:\Windows\System32\nvcplui.exe"] {
                            if Path::new(p).is_file() { let _ = Command::new(p).spawn(); break; }
                        }
                    }
                }
                "resetShaderCache" => {
                    // Safe: every file is rebuildable from the game's own data.
                    let _ = std::fs::remove_file(precache_marker_path());
                    invalidate_cache_counts();
                    log_event("cache: reset — precache marker cleared");
                    let proxy4 = ipc_proxy.clone();
                    std::thread::spawn(move || {
                        let root = PathBuf::from(backend_cache_dir());
                        let dirs = [
                            root.join("shaders"),
                            root.join("pipelines"),
                            root.join("images"),
                        ];
                        let mut removed = 0u64;
                        let mut freed_mb = 0u64;
                        fn walk(p: &Path, removed: &mut u64, freed_mb: &mut u64) {
                            if let Ok(rd) = std::fs::read_dir(p) {
                                for e in rd.flatten() {
                                    let path = e.path();
                                    if path.is_dir() { walk(&path, removed, freed_mb); }
                                    else if let Ok(m) = path.metadata() {
                                        *freed_mb += m.len() / (1024 * 1024);
                                        if std::fs::remove_file(&path).is_ok() { *removed += 1; }
                                    }
                                }
                            }
                        }
                        for d in &dirs { if d.is_dir() { walk(d, &mut removed, &mut freed_mb); } }
                        let _ = std::fs::remove_file(CacheStatus::path());
                        // Second invalidation after the actual wipe: the
                        // first one (before the thread spawned) protects
                        // against pre-wipe reads; this one keeps the
                        // cache from re-reading pre-wipe state during the
                        // walk that just emptied the dir.
                        invalidate_cache_counts();
                        let payload = serde_json::json!({
                            "removed": removed,
                            "freed_mb": freed_mb,
                            "dir": dirs[0].display().to_string(),
                        });
                        let _ = proxy4.send_event(UserEvent::RunJs(
                            js_call("onShaderCacheReset", &payload)));
                    });
                }
                "listPlayLogs" => {
                    // Return every play log on disk, newest first, with crash status.
                    let dir = PathBuf::from(vice_data_dir()).join("logs");
                    let mut items: Vec<serde_json::Value> = Vec::new();
                    if let Ok(rd) = std::fs::read_dir(&dir) {
                        for e in rd.flatten() {
                            let name = e.file_name().to_string_lossy().into_owned();
                            if !name.ends_with(".log") { continue; }
                            let meta = e.metadata().ok();
                            let secs = meta.as_ref().and_then(|m| m.modified().ok())
                                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                .map(|d| d.as_secs()).unwrap_or(0);
                            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                            items.push(serde_json::json!({
                                "name": name,
                                "path": e.path().display().to_string(),
                                "crashed": name.starts_with("crashed-"),
                                "mtime": secs,
                                "bytes": size,
                            }));
                        }
                    }
                    items.sort_by(|a, b| b["mtime"].as_u64().cmp(&a["mtime"].as_u64()));
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(
                        js_call("onPlayLogsList", &serde_json::Value::Array(items))));
                }
                "openLogsFolder" => {
                    let dir = PathBuf::from(vice_data_dir()).join("logs");
                    let _ = std::fs::create_dir_all(&dir);
                    let _ = Command::new("explorer").arg(dir).spawn();
                }
                "readPlayLog" => {
                    // Return the tail of one play log by filename so the user
                    // can inspect a crash they didn't watch live.
                    let name = msg.arg.as_ref().and_then(|v| v.as_str()).unwrap_or("").to_string();
                    // Same guard as loadConfigPreset: a bare filename only, never a path out of logs\.
                    if name.contains(['/', '\\']) || name.contains("..") { return; }
                    let path = PathBuf::from(vice_data_dir()).join("logs").join(&name);
                    let text = std::fs::read_to_string(&path).unwrap_or_default();
                    let tail: String = text.lines().rev().take(500).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(
                        js_call("onPlayLogRead", &serde_json::json!({"name": name, "text": tail}))));
                }
                "getCacheStatus" => {
                    // Called when the window is shown (e.g. restored from tray)
                    // so the progress panel can resync with any in-flight run.
                    let st = ipc_cache.lock().unwrap().clone();
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(
                        js_call("onCacheStatus", &serde_json::json!(st))));
                }
                "cacheAll" | "cacheShaders" | "cachePipelines" => {
                    let (mode, kind) = match msg.cmd.as_str() {
                        "cacheShaders"   => (CacheMode::Shaders,   "shaders"),
                        "cachePipelines" => (CacheMode::Pipelines, "pipelines"),
                        _                => (CacheMode::All,       "all"),
                    };
                    if ipc_cache.lock().unwrap().running {
                        let payload = serde_json::json!({"ok": false, "code": "E_ALREADY_RUNNING", "msg": "A pre-cache pass is already running. Wait for it to finish.", "kind": kind});
                        let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onCacheDone", &payload)));
                    } else {
                        run_vice_cache(mode, ipc_cfg.lock().unwrap().clone(), ipc_cache.clone(), ipc_proxy.clone());
                    }
                }
                "setConfig" => {
                    // Merge-not-replace: deserialize incoming JSON into a
                    // serde_json::Value, then overlay only the keys the UI
                    // actually sent onto the current config. Lets the form
                    // omit fields (e.g. advanced paths) without wiping them.
                    if let Some(v) = msg.arg {
                        let merged: Option<Config> = (|| -> Option<Config> {
                            let cur = ipc_cfg.lock().unwrap().clone();
                            let mut base = serde_json::to_value(&cur).ok()?;
                            if let (Some(bm), Some(incoming)) = (base.as_object_mut(), v.as_object()) {
                                for (k, val) in incoming {
                                    // Guard: never wipe a configured path via an empty string from the UI.
                                    // Settings form submits `""` for exeInput/dataInput if they lost state
                                    // (e.g. after a folder reorg) — merging that over the live path leaves
                                    // the user with a broken install until they re-pick. Only honour empty
                                    // string for non-path fields. Explicit clear remains possible by
                                    // sending null or a sentinel from a dedicated "Clear" control.
                                    if (k == "game_exe" || k == "game_data_dir" || k == "vice_exe")
                                        && val.as_str().is_some_and(|s| s.is_empty())
                                    {
                                        continue;
                                    }
                                    bm.insert(k.clone(), val.clone());
                                }
                            }
                            serde_json::from_value(base).ok()
                        })();
                        if let Some(mut new_cfg) = merged {
                            new_cfg.vice_exe = find_bundled_vice();
                            {
                                let mut cfg = ipc_cfg.lock().unwrap();
                                *cfg = new_cfg.clone();
                                let _ = cfg.save();
                            }
                            push_status(&ipc_proxy, new_cfg);
                        }
                    }
                }
                "openLogs" => {
                    let exe = ipc_cfg.lock().unwrap().game_exe.clone();
                    if let Some(dir) = Path::new(&exe).parent() {
                        let _ = Command::new("explorer").arg(dir).spawn();
                    }
                }
                "openSaves" => {
                    // User-facing save-data folder: Vice puts per-title save
                    // files here. Separate from the rebuildable cache.
                    let _ = Command::new("explorer").arg(vice_data_dir()).spawn();
                }
                "openCache" => {
                    // Cache folder: pre-cached shaders + pipelines for the
                    // backend. Open for low-disk triage.
                    let dir = backend_cache_dir();
                    let _ = std::fs::create_dir_all(&dir);
                    let _ = Command::new("explorer").arg(&dir).spawn();
                }
                "writeTdrRegFile" => {
                    // Writes a .reg file to %LOCALAPPDATA%\ViceRecompile\data
                    // that the user opens + accepts UAC to bump Windows' GPU TDR
                    // (Timeout Detection and Recovery) delay from 2 s to
                    // 10 s. Fixes the "blue screen flashes during heavy
                    // flicker" cascade on complex scenes — Windows was
                    // killing the GPU context before Vice could recover.
                    let dst = PathBuf::from(vice_data_dir())
                        .join("ViceRecompile-GPU-TDR-fix.reg");
                    if let Some(p) = dst.parent() { let _ = std::fs::create_dir_all(p); }
                    let reg = "Windows Registry Editor Version 5.00\r\n\r\n\
[HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\GraphicsDrivers]\r\n\
\"TdrDelay\"=dword:0000000a\r\n\
\"TdrDdiDelay\"=dword:0000000a\r\n";
                    let ok = std::fs::write(&dst, reg).is_ok();
                    log_event(&format!("tdr_reg_write: ok={ok} path={}", dst.display()));
                    let payload = serde_json::json!({
                        "ok": ok,
                        "path": dst.display().to_string(),
                    });
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onTdrRegWritten", &payload)));
                }
                "previewHardware" | "applyHardware" => {
                    // Payload: {"gpu": "name", "cpu": "name", "ram": "name"}.
                    // preview = compute merged Settings, send onHardwarePreview
                    // apply   = write the merged Settings into Config and save
                    let arg = msg.arg.unwrap_or(serde_json::Value::Null);
                    let gpu = arg.get("gpu").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let cpu = arg.get("cpu").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let ram = arg.get("ram").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let g = find_gpu(&gpu); let c = find_cpu(&cpu); let r = find_ram(&ram);
                    let preset = recommended_preset(g, r);
                    // What Apply writes: the preset, and the CPU's thread counts (0 = Vice's own).
                    let merged = serde_json::json!({
                        "preset":           preset,
                        "thin_threads":     c.map(|c| c.thin_threads).unwrap_or(0),
                        "under_threads":    c.map(|c| c.under_threads).unwrap_or(0),
                        "land_threads":     c.map(|c| c.land_threads).unwrap_or(0),
                        "map_threads":      c.map(|c| c.map_threads).unwrap_or(0),
                        "pipeline_workers": c.map(|c| c.pipeline_workers).unwrap_or(0),
                        "async_submit":     c.map(|c| c.async_submit).unwrap_or(false),
                    });
                    if msg.cmd == "previewHardware" {
                        let payload = serde_json::json!({
                            "gpu": gpu, "cpu": cpu, "ram": ram,
                            "preset": preset,
                            "settings": merged,
                        });
                        let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onHardwarePreview", &payload)));
                    } else {
                        {
                            let mut cfg = ipc_cfg.lock().unwrap();
                            cfg.hw_gpu = gpu.clone();
                            cfg.hw_cpu = cpu.clone();
                            cfg.hw_ram = ram.clone();
                            cfg.preset = preset.to_string();
                            if let Some(c) = c {
                                cfg.thin_threads     = c.thin_threads;
                                cfg.under_threads    = c.under_threads;
                                cfg.land_threads     = c.land_threads;
                                cfg.map_threads      = c.map_threads;
                                cfg.pipeline_workers = c.pipeline_workers;
                                cfg.async_submit     = c.async_submit;
                            }
                            let _ = cfg.save();
                        }
                        log_event(&format!("hw profile applied: gpu={gpu} cpu={cpu} ram={ram} preset={preset}"));
                        push_status(&ipc_proxy, ipc_cfg.lock().unwrap_or_else(|e| e.into_inner()).clone());
                    }
                }
                "installStreamline" => {
                    // Download + unpack NVIDIA's Streamline SDK next to the
                    // launcher so V4 can engage DLSS + Frame Generation. Runs
                    // on a worker thread so the UI stays responsive during the
                    // download (10-50 MB over curl).
                    let ipc_proxy2 = ipc_proxy.clone();
                    let ipc_cfg2 = ipc_cfg.clone();
                    std::thread::spawn(move || {
                        #[cfg(windows)]
                        let (ok, msg) = install_streamline();
                        #[cfg(not(windows))]
                        let (ok, msg): (bool, String) = (false, "Windows only".into());
                        let payload = serde_json::json!({ "ok": ok, "message": msg });
                        let _ = ipc_proxy2.send_event(UserEvent::RunJs(js_call("onStreamlineInstall", &payload)));
                        // Push a fresh Status so the UI's "Installed / Not installed"
                        // dot re-reads from streamline_present().
                        push_status(&ipc_proxy2, ipc_cfg2.lock().unwrap_or_else(|e| e.into_inner()).clone());
                    });
                }
                "markPrecachedManually" => {
                    // Escape hatch: user knows they've pre-cached but
                    // the launcher doesn't see the marker (installed
                    // launcher after the pre-cache run, etc.). Create
                    // the marker and refresh status.
                    mark_precache_completed();
                    invalidate_cache_counts();
                    log_event("precache: marked manually by user");
                    push_status(&ipc_proxy, ipc_cfg.lock().unwrap_or_else(|e| e.into_inner()).clone());
                }
                "dismissBanner" => {
                    if let Some(id) = msg.arg.as_ref().and_then(|v| v.as_str()) {
                        let id = id.to_string();
                        let mut cfg = ipc_cfg.lock().unwrap();
                        if !cfg.dismissed_banners.iter().any(|b| b == &id) {
                            cfg.dismissed_banners.push(id);
                            let _ = cfg.save();
                        }
                        let snapshot = cfg.clone();
                        drop(cfg);
                        push_status(&ipc_proxy, snapshot);
                    }
                }
                "pickGameExe" => {
                    let picked = rfd::FileDialog::new()
                        .set_title("Pick game executable")
                        .add_filter("Executable", &["exe"])
                        .pick_file()
                        .map(|p| p.display().to_string());
                    let payload = serde_json::json!({ "path": picked, "field": "game_exe" });
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onPathPicked", &payload)));
                }
                "pickGameDataDir" => {
                    let picked = rfd::FileDialog::new()
                        .set_title("Pick game data folder")
                        .pick_folder()
                        .map(|p| p.display().to_string());
                    let payload = serde_json::json!({ "path": picked, "field": "game_data_dir" });
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onPathPicked", &payload)));
                }
                "packageDiagBundle" => {
                    // Zip the launcher log + Vice cache logs + a system
                    // info snapshot into a single zip under %LOCALAPPDATA%
                    // \ViceRecompile\data\diag\ the user can hand to support.
                    let ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let diag_dir = PathBuf::from(vice_data_dir()).join("diag");
                    let _ = std::fs::create_dir_all(&diag_dir);
                    let dst = diag_dir.join(format!("ViceRecompile-diag-{ts}.zip"));
                    // Build temp staging dir so Compress-Archive can zip
                    // multiple sources atomically.
                    let stage = std::env::temp_dir().join(format!("vr-diag-{ts}"));
                    let _ = std::fs::create_dir_all(&stage);
                    let launcher_log = launcher_log_path();
                    if launcher_log.is_file() {
                        let _ = std::fs::copy(&launcher_log, stage.join("launcher.log"));
                    }
                    let old_log = launcher_log.with_extension("log.old");
                    if old_log.is_file() {
                        let _ = std::fs::copy(&old_log, stage.join("launcher.log.old"));
                    }
                    // Vice's own crash log — where device-removed + OOM +
                    // __fastfail crashes dump their stack traces. Without
                    // this the bundle only shows that a crash happened,
                    // not what Vice saw on the way down. §146 diagnosis
                    // confirmed the primary test rig was crashing with 0x887A0005
                    // + 0x8007000E — invisible without crashes.log in the
                    // bundle.
                    let crashes_log = PathBuf::from(vice_data_dir())
                        .join("7952987A").join("crashes.log");
                    if crashes_log.is_file() {
                        let _ = std::fs::copy(&crashes_log, stage.join("vice-crashes.log"));
                    }
                    // System info snapshot.
                    let cfg_snap = ipc_cfg.lock().unwrap().clone();
                    let info = format!(
                        "launcher_version: {}\nvice_version: {}\nwindows_build: {:?}\nfree_ram_gb: {:?}\nfree_disk_gb: {:?}\nhags: {:?}\npower: {:?}\ngame_mode: {:?}\nhdd: {:?}\nnvidia_driver: {:?}\npreset: {}\nframegen: {}\ndstorage_io: {}\nskip_mesh: {}\nindirect_rest: {}\nverbose_diag: {}\nvice_exe: {}\ngame_data_dir: {}\n",
                        env!("CARGO_PKG_VERSION"),
                        vice_version(&cfg_snap.vice_exe),
                        windows_build(), free_ram_gb(), cache_free_gb(),
                        hags_enabled(), active_power_plan(), game_mode_on(),
                        game_dir_is_hdd(&cfg_snap.game_data_dir),
                        nvidia_driver_version(),
                        cfg_snap.preset, cfg_snap.framegen, cfg_snap.dstorage_io,
                        cfg_snap.skip_mesh_dispatches, cfg_snap.indirect_rest, cfg_snap.verbose_diagnostics,
                        cfg_snap.vice_exe, cfg_snap.game_data_dir,
                    );
                    let _ = std::fs::write(stage.join("system.txt"), info);
                    let stage_str = stage.display().to_string().replace('\'', "''");
                    let dst_str = dst.display().to_string().replace('\'', "''");
                    let ps = format!(
                        "Compress-Archive -Path '{stage_str}\\*' -DestinationPath '{dst_str}' -Force -EA Stop; Remove-Item -Recurse -Force '{stage_str}'; 'OK'",
                    );
                    let proxy_dg = ipc_proxy.clone();
                    std::thread::spawn(move || {
                        let out = silent_cmd("powershell")
                            .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
                            .output();
                        let (ok, msg) = match out {
                            Ok(o) if o.status.success() => (true, dst.display().to_string()),
                            Ok(o) => (false, String::from_utf8_lossy(&o.stderr).into_owned()),
                            Err(e) => (false, e.to_string()),
                        };
                        log_event(&format!("diag_bundle: ok={ok} msg={msg}"));
                        let payload = serde_json::json!({"ok": ok, "msg": msg});
                        let _ = proxy_dg.send_event(UserEvent::RunJs(js_call("onDiagBundle", &payload)));
                    });
                }
                "backupSaves" => {
                    // Zip up the Vice save folder to Desktop\viceRecompile-saves-<ts>.zip
                    // via PowerShell Compress-Archive — no new dep, works on
                    // every Win 10+ box out of the box.
                    let ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let userprof = std::env::var("USERPROFILE").unwrap_or_default();
                    let dst = PathBuf::from(&userprof)
                        .join("Desktop")
                        .join(format!("ViceRecompile-saves-{ts}.zip"));
                    let data = vice_data_dir();
                    let ps = format!(
                        "if (Test-Path -LiteralPath '{src}') {{ Compress-Archive -LiteralPath '{src}' -DestinationPath '{dst}' -Force -EA Stop; 'OK' }} else {{ 'NO_SAVES' }}",
                        src = data.replace('\'', "''"),
                        dst = dst.display().to_string().replace('\'', "''"),
                    );
                    let proxy_bs = ipc_proxy.clone();
                    std::thread::spawn(move || {
                        let out = silent_cmd("powershell")
                            .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
                            .output();
                        let (ok, msg) = match out {
                            Ok(o) if o.status.success() => {
                                let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
                                if s == "OK" { (true, dst.display().to_string()) }
                                else if s == "NO_SAVES" { (false, "No saves folder yet — launch the game at least once first.".into()) }
                                else { (false, format!("Unexpected output: {s}")) }
                            }
                            Ok(o) => (false, String::from_utf8_lossy(&o.stderr).into_owned()),
                            Err(e) => (false, e.to_string()),
                        };
                        log_event(&format!("backup_saves: ok={ok} msg={msg}"));
                        let payload = serde_json::json!({"ok": ok, "msg": msg});
                        let _ = proxy_bs.send_event(UserEvent::RunJs(js_call("onBackupSaves", &payload)));
                    });
                }
                "openLauncherLog" => {
                    // Opens Notepad on launcher.log directly so the user can
                    // skim session history. Falls back to explorer-select if
                    // Notepad is missing (embedded Windows editions).
                    let path = launcher_log_path();
                    if path.is_file() {
                        if Command::new("notepad").arg(&path).spawn().is_err() {
                            let _ = Command::new("explorer")
                                .arg(format!("/select,{}", path.display()))
                                .spawn();
                        }
                    } else if let Some(parent) = path.parent() {
                        let _ = Command::new("explorer").arg(parent).spawn();
                    }
                }
                "win" => {
                    let which = msg.arg.and_then(|v| serde_json::from_value::<WinCmd>(v).ok());
                    match which {
                        Some(WinCmd::Min)   => { let _ = ipc_proxy.send_event(UserEvent::Min); }
                        Some(WinCmd::Max)   => { let _ = ipc_proxy.send_event(UserEvent::Max); }
                        Some(WinCmd::Close) => { let _ = ipc_proxy.send_event(UserEvent::Close); }
                        None => {}
                    }
                }
                _ => {}
            }
        })
        .build(&window)?;

    // Keep the tray alive for the whole process lifetime.
    let _tray_keepalive = tray;


    // Background update check — one-shot on startup. Hits GitHub's public
    // releases API via curl.exe (ships with Win10+); no extra deps needed.
    // Fires onUpdateAvailable to the UI if the latest tag differs from this
    // build's CARGO_PKG_VERSION.
    #[cfg(windows)]
    {
        // Repo identities start as compile-time constants and can be redirected
        // at runtime only by a sentinel in a release body (PRIMARY_REPO = X/Y,
        // BACKUP_REPO = X/Y). Overrides persist to config.json.
        let (primary, backup, fallback_only_flag) = {
            let c = config.lock().unwrap();
            (
                c.override_primary_repo.clone().unwrap_or_else(|| DEFAULT_UPDATE_REPO.to_string()),
                c.override_backup_repo.clone().unwrap_or_else(|| FALLBACK_UPDATE_REPO.to_string()),
                c.fallback_only,
            )
        };
        {
            let update_proxy = proxy.clone();
            let config_for_save = config.clone();
            std::thread::spawn(move || {
                // Returns (tag, page, install_url, body). Body lets the fallback
                // signal the primary has been retired via PRIMARY_REPO_DECOMMISSIONED.
                let fetch = |repo: &str| -> Option<(String, String, String, String)> {
                    let url = format!("https://api.github.com/repos/{}/releases/latest", repo);
                    let out = silent_cmd("curl").args([
                        "-s", "-L", "--max-time", "6",
                        "-H", "User-Agent: ViceRecompile-launcher",
                        &url,
                    ]).output().ok()?;
                    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
                    let tag = v.get("tag_name").and_then(|t| t.as_str())?.trim_start_matches('v').to_string();
                    if tag.is_empty() { return None; }
                    let page = v.get("html_url").and_then(|t| t.as_str()).unwrap_or("").to_string();
                    let body = v.get("body").and_then(|b| b.as_str()).unwrap_or("").to_string();
                    let install = v.get("assets").and_then(|a| a.as_array())
                        .and_then(|a| a.iter().find(|a|
                            a.get("name").and_then(|n| n.as_str()).unwrap_or("").to_lowercase().ends_with(".exe")))
                        .and_then(|a| a.get("browser_download_url").and_then(|u| u.as_str()))
                        .unwrap_or("").to_string();
                    Some((tag, page, install, body))
                };
                // Compare semver-ish tag strings numerically; non-numeric parts
                // sort lexicographically after.
                let cmp = |a: &str, b: &str| -> std::cmp::Ordering {
                    let parts = |s: &str| s.split(|c: char| !c.is_ascii_digit())
                        .filter(|p| !p.is_empty())
                        .map(|p| p.parse::<u64>().unwrap_or(0))
                        .collect::<Vec<_>>();
                    parts(a).cmp(&parts(b))
                };
                // Pick whichever repo has the newer tag. Fallback can therefore
                // override an older primary just by shipping a higher version.
                // Scan a release-body for the override sentinels. Format:
                //   PRIMARY_REPO = owner/name   (backup announces new primary)
                //   BACKUP_REPO  = owner/name   (primary announces new backup)
                //   RESET_PRIMARY_REPO          (clear override, back to const)
                //   RESET_BACKUP_REPO           (clear override, back to const)
                //   PRIMARY_REPO_DECOMMISSIONED (lock to backup-only)
                let apply_sentinels = |body: &str| {
                    let mut c = config_for_save.lock().unwrap();
                    let mut dirty = false;
                    let find_sentinel = |key: &str| -> Option<String> {
                        for line in body.lines() {
                            let t = line.trim();
                            if let Some(rest) = t.strip_prefix(key) {
                                let r = rest.trim_start_matches(|c: char| c == '=' || c.is_whitespace());
                                let r = r.trim();
                                let valid = !r.is_empty() && r.contains('/') &&
                                    r.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c));
                                if valid { return Some(r.to_string()); }
                            }
                        }
                        None
                    };
                    if let Some(new_primary) = find_sentinel("PRIMARY_REPO") {
                        if c.override_primary_repo.as_deref() != Some(new_primary.as_str()) {
                            c.override_primary_repo = Some(new_primary); dirty = true;
                        }
                    }
                    if let Some(new_backup) = find_sentinel("BACKUP_REPO") {
                        if c.override_backup_repo.as_deref() != Some(new_backup.as_str()) {
                            c.override_backup_repo = Some(new_backup); dirty = true;
                        }
                    }
                    if body.contains("RESET_PRIMARY_REPO") && c.override_primary_repo.is_some() {
                        c.override_primary_repo = None; dirty = true;
                    }
                    if body.contains("RESET_BACKUP_REPO") && c.override_backup_repo.is_some() {
                        c.override_backup_repo = None; dirty = true;
                    }
                    if body.contains("PRIMARY_REPO_DECOMMISSIONED") && !c.fallback_only {
                        c.fallback_only = true; dirty = true;
                    }
                    if dirty { let _ = c.save(); }
                };
                let found = if fallback_only_flag {
                    let b = fetch(&backup);
                    if let Some(ref fb) = b { apply_sentinels(&fb.3); }
                    b
                } else {
                    let p = fetch(&primary);
                    let f = fetch(&backup);
                    if let Some(ref pr) = p { apply_sentinels(&pr.3); }
                    if let Some(ref fb) = f { apply_sentinels(&fb.3); }
                    match (p, f) {
                        (Some(p), Some(f)) => Some(if cmp(&f.0, &p.0) == std::cmp::Ordering::Greater { f } else { p }),
                        (p, f) => p.or(f),
                    }
                };
                if let Some((tag, page, install, _body)) = found {
                    // Newer only: "differs" also offered a downgrade as "a newer launcher".
                    if cmp(&tag, env!("CARGO_PKG_VERSION")) == std::cmp::Ordering::Greater {
                        let _ = update_proxy.send_event(UserEvent::RunJs(js_call("onUpdateAvailable",
                            &serde_json::json!({"tag": tag, "url": page, "install_url": install, "current": env!("CARGO_PKG_VERSION")}))));
                    }
                }
            });
        }
    }

    event_loop.run(move |event, _target, control_flow| {
        // Wait with a short timeout so the tray event channels get polled
        // reasonably often without burning CPU.
        *control_flow = ControlFlow::WaitUntil(
            std::time::Instant::now() + std::time::Duration::from_millis(100));

        // Tray menu & tray-icon events arrive through crossbeam channels;
        // drain them every tick.
        while let Ok(ev) = menu_rx.try_recv() {
            if ev.id == show_id {
                window.set_visible(true);
                let _ = window.set_focus();
            } else if ev.id == hide_id {
                window.set_visible(false);
            } else if ev.id == quit_id {
                *control_flow = ControlFlow::Exit;
            }
        }
        while let Ok(ev) = tray_rx.try_recv() {
            // Left-click the tray icon → toggle window visibility.
            if let TrayIconEvent::Click { button, button_state, .. } = ev {
                if button == tray_icon::MouseButton::Left
                    && button_state == tray_icon::MouseButtonState::Up {
                    window.set_visible(true);
                    let _ = window.set_focus();
                }
            }
        }

        match event {
            // Close with the X button hides to tray instead of quitting so
            // in-flight work (shader cache, game process) keeps running.
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                window.set_visible(false);
            }
            Event::UserEvent(UserEvent::Min) => window.set_minimized(true),
            // Ask the window: a private flag went out of sync with title-bar double-click / Win+Up.
            Event::UserEvent(UserEvent::Max) => window.set_maximized(!window.is_maximized()),
            // Explicit "quit" from the custom titlebar close button also only
            // hides — the tray's Quit menu is the only real exit.
            Event::UserEvent(UserEvent::Close) => { window.set_visible(false); }
            Event::UserEvent(UserEvent::RunJs(script)) => {
                let _ = webview.evaluate_script(&script);
            }
            _ => {}
        }
    })
}

// --- self-check -----------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_4070_with_16_gb_gets_series_s_with_full_textures() {
        let gpu = GpuHw { name: "NVIDIA GeForce RTX 4070", vram_mb: 12288, render_scale: 0.9 };
        let ram = RamHw { name: "16 GB DDR4", gb: 16 };
        assert_eq!(recommended_preset(Some(&gpu), Some(&ram)), "medium");
        assert_eq!(preset_rows("medium").unwrap()[0].1, "series-s");
        assert_eq!(preset_rows("medium").unwrap()[9].1, "");
        let eight = GpuHw { vram_mb: 8192, ..gpu };
        assert_eq!(recommended_preset(Some(&eight), Some(&ram)), "low");
    }

    #[test]
    fn html_is_self_contained() {
        assert!(INDEX_HTML.contains("<html"));
        assert!(!INDEX_HTML.contains("assets/"),
            "raw asset path in HTML — re-run gui/inline_assets.py");
    }

    #[test]
    fn status_without_game_is_safe() {
        let cfg = Config {
            game_exe: "Z:\\does_not_exist\\nope.exe".into(),
            game_data_dir: "Z:\\also_does_not_exist".into(),
            ..Config::default()
        };
        let s = compute_status(&cfg);
        assert!(!s.game_exists);
        assert_eq!(s.game_size, None);
        assert!(!s.can_launch);
    }

    #[test]
    fn config_roundtrip() {
        let cfg = Config::default();
        let json = serde_json::to_string(&cfg).unwrap();
        let back: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(back.game_exe, cfg.game_exe);
        assert_eq!(back.vice_exe, cfg.vice_exe);
    }

    #[test]
    fn js_call_escapes_cleanly() {
        let s = js_call("onStatus", &serde_json::json!({"n": 1, "s": "hi \"q\""}));
        assert!(s.starts_with("window.onStatus("));
        assert!(s.ends_with(")"));
    }

    #[test]
    fn linux_paths_convert_both_ways() {
        assert_eq!(unix_path(r"Z:\home\me\ViceLinux\").as_deref(), Some("/home/me/ViceLinux"));
        assert_eq!(unix_path("/home/me/game").as_deref(), Some("/home/me/game"));
        assert_eq!(unix_path(r"C:\Games"), None);
        assert_eq!(wine_path("/home/me/x"), PathBuf::from(r"Z:\home\me\x"));
    }

    #[test]
    fn linux_presets_set_profile_output_and_rt() {
        assert_eq!(linux_preset_args("max"), ["CONSOLE=series-x", "VICE_OUTPUT=3840x2160", "VICE_BVH_BUILDER=1"]);
        assert!(linux_preset_args("").is_empty());
        for p in PRESETS { assert_eq!(linux_preset_args(p).len(), 3, "{p}"); }
    }

    #[test]
    fn run_conf_game_line_is_replaced_once() {
        let dir = std::env::temp_dir().join(format!("vr-runconf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("run.conf"), "#GAME=old\nGAME=/old\nKEEP_FREE=4096\n").unwrap();
        set_run_conf_game(&dir, "/home/me/it's here").unwrap();
        let s = std::fs::read_to_string(dir.join("run.conf")).unwrap();
        assert_eq!(s, "#GAME=old\nGAME='/home/me/it'\\''s here'\nKEEP_FREE=4096\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
