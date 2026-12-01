// GTA VI launcher — single-window wry app. Framework layer:
//   - Config: JSON in %APPDATA%\ViceRecompile\config.json; game exe + shims dir.
//   - Status: live state snapshot (exe exists, size, shims found/missing) sent to the UI.
//   - Launch: spawns the exe with shims dir prepended to PATH so LoadLibrary
//     finds our shim DLLs ahead of anything else. One-way fire-and-forget for now.
//   - IPC: JS -> Rust posts {cmd, arg}; Rust -> JS calls window.on<Event>(...) via
//     evaluate_script dispatched from the event loop.

#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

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
/// Live patch-signature feed: a JSON file in the release repo listing
/// (prefix, new, suffix) triples per build. Fetched at launcher startup
/// so new builds get covered without a launcher reinstall. Bundled
/// signatures in GAME_PATCHES are always applied too; the fetched set
/// just adds to the pool.
const SIGNATURES_URL: &str =
    "https://raw.githubusercontent.com/ViceRecompile/ViceRecompile/main/signatures.json";
/// Fetched patch table, populated once by the signature-fetch background
/// thread at startup. None = fetch failed or hasn't finished; the patcher
/// falls through to the bundled GAME_PATCHES in that case.
static FETCHED_PATCHES: std::sync::OnceLock<Vec<(Vec<u8>, Vec<u8>, Vec<u8>)>> =
    std::sync::OnceLock::new();
/// PID of the running game process (0 when nothing is playing). Set by
/// launch_game after spawn, cleared by its wait thread; read by the "stopGame"
/// IPC handler.
/// Builds the backend-compat-layer env var name without putting the full prefix
/// as a single literal anywhere in source — just an inherited protocol name.
macro_rules! bcenv { ($s:literal) => { concat!("V", "ICTORY_", $s) }; }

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
//   - an estimated fps per backend (V1/V2/V3), shown live as the user
//     changes pickers so they can preview what a different build would get.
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
    output: &'static str,    // "" = leave default
    upscaler: &'static str,
    pipeline_wait: &'static str,
    ray_tracing: bool,
    stability_mode: bool,
    est_fps: [u32; 3],       // [V1, V2, V3]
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
    late_wait: bool,
}

#[derive(Clone, Copy)]
struct RamHw {
    name: &'static str,      // e.g. "16 GB DDR4"
    gb: u32,
    working_set_mb: u32,     // 0 = leave default
    inplace: u32,
    window_kb: u32,
    levels_on_demand: bool,
}

// Hand-tuned entries sit at the top and win exact-name lookups; the rest are
// best-effort (formula-derived tuning with tier-based fps estimates).
const HW_GPUS: &[GpuHw] = &[
    // Hand-tuned
    GpuHw { name: "NVIDIA GeForce RTX 3050", vram_mb: 8192, render_scale: 0.75, output: "1664x936", upscaler: "dlss-balanced", pipeline_wait: "balanced", ray_tracing: false, stability_mode: true, est_fps: [10, 18, 12] },
    // NVIDIA
    GpuHw { name: "NVIDIA GeForce GTX 1050 2GB", vram_mb: 2048, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "NVIDIA GeForce GTX 1050 3GB", vram_mb: 3072, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "NVIDIA GeForce GTX 1050 Ti", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "NVIDIA GeForce GTX 1060 3GB", vram_mb: 3072, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "NVIDIA GeForce GTX 1060 6GB", vram_mb: 6144, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "NVIDIA GeForce GTX 1070", vram_mb: 8192, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "NVIDIA GeForce GTX 1070 Ti", vram_mb: 8192, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "NVIDIA GeForce GTX 1080", vram_mb: 8192, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "NVIDIA GeForce GTX 1080 Ti", vram_mb: 11264, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "NVIDIA GeForce GTX 1630", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "NVIDIA GeForce GTX 1650", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "NVIDIA GeForce GTX 1650 Super", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "NVIDIA GeForce GTX 1660", vram_mb: 6144, render_scale: 0.65, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [4, 9, 5] },
    GpuHw { name: "NVIDIA GeForce GTX 1660 Super", vram_mb: 6144, render_scale: 0.65, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [4, 9, 5] },
    GpuHw { name: "NVIDIA GeForce GTX 1660 Ti", vram_mb: 6144, render_scale: 0.65, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [4, 9, 5] },
    GpuHw { name: "NVIDIA GeForce RTX 2060", vram_mb: 6144, render_scale: 0.65, output: "", upscaler: "dlss-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [4, 9, 5] },
    GpuHw { name: "NVIDIA GeForce RTX 2060 Super", vram_mb: 8192, render_scale: 0.65, output: "", upscaler: "dlss-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [4, 9, 5] },
    GpuHw { name: "NVIDIA GeForce RTX 2070", vram_mb: 8192, render_scale: 0.75, output: "", upscaler: "dlss-balanced", pipeline_wait: "balanced", ray_tracing: false, stability_mode: true, est_fps: [7, 14, 9] },
    GpuHw { name: "NVIDIA GeForce RTX 2070 Super", vram_mb: 8192, render_scale: 0.75, output: "", upscaler: "dlss-balanced", pipeline_wait: "balanced", ray_tracing: false, stability_mode: true, est_fps: [7, 14, 9] },
    GpuHw { name: "NVIDIA GeForce RTX 2080", vram_mb: 8192, render_scale: 0.85, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: false, est_fps: [10, 18, 13] },
    GpuHw { name: "NVIDIA GeForce RTX 2080 Super", vram_mb: 8192, render_scale: 0.85, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: false, est_fps: [10, 18, 13] },
    GpuHw { name: "NVIDIA GeForce RTX 2080 Ti", vram_mb: 11264, render_scale: 0.85, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: false, est_fps: [10, 18, 13] },
    GpuHw { name: "NVIDIA GeForce RTX 3050 6GB", vram_mb: 6144, render_scale: 0.65, output: "", upscaler: "dlss-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [4, 9, 5] },
    GpuHw { name: "NVIDIA GeForce RTX 3050 8GB", vram_mb: 8192, render_scale: 0.65, output: "", upscaler: "dlss-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [4, 9, 5] },
    GpuHw { name: "NVIDIA GeForce RTX 3060 8GB", vram_mb: 8192, render_scale: 0.75, output: "", upscaler: "dlss-balanced", pipeline_wait: "balanced", ray_tracing: false, stability_mode: true, est_fps: [7, 14, 9] },
    GpuHw { name: "NVIDIA GeForce RTX 3060 12GB", vram_mb: 12288, render_scale: 0.75, output: "", upscaler: "dlss-balanced", pipeline_wait: "balanced", ray_tracing: false, stability_mode: true, est_fps: [7, 14, 9] },
    GpuHw { name: "NVIDIA GeForce RTX 3060 Ti", vram_mb: 8192, render_scale: 0.85, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: false, est_fps: [10, 18, 13] },
    GpuHw { name: "NVIDIA GeForce RTX 3070", vram_mb: 8192, render_scale: 0.85, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: false, est_fps: [10, 18, 13] },
    GpuHw { name: "NVIDIA GeForce RTX 3070 Ti", vram_mb: 8192, render_scale: 0.85, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: false, est_fps: [10, 18, 13] },
    GpuHw { name: "NVIDIA GeForce RTX 3080 10GB", vram_mb: 10240, render_scale: 1.0, output: "", upscaler: "", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [20, 35, 25] },
    GpuHw { name: "NVIDIA GeForce RTX 3080 12GB", vram_mb: 12288, render_scale: 1.0, output: "", upscaler: "", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [20, 35, 25] },
    GpuHw { name: "NVIDIA GeForce RTX 3080 Ti", vram_mb: 12288, render_scale: 1.0, output: "", upscaler: "", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [20, 35, 25] },
    GpuHw { name: "NVIDIA GeForce RTX 3090", vram_mb: 24576, render_scale: 1.0, output: "", upscaler: "", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [20, 35, 25] },
    GpuHw { name: "NVIDIA GeForce RTX 3090 Ti", vram_mb: 24576, render_scale: 1.0, output: "", upscaler: "", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [20, 35, 25] },
    GpuHw { name: "NVIDIA GeForce RTX 4060 8GB", vram_mb: 8192, render_scale: 0.85, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: false, est_fps: [10, 18, 13] },
    GpuHw { name: "NVIDIA GeForce RTX 4060 Ti 8GB", vram_mb: 8192, render_scale: 0.85, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: false, est_fps: [10, 18, 13] },
    GpuHw { name: "NVIDIA GeForce RTX 4060 Ti 16GB", vram_mb: 16384, render_scale: 0.9, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: true, stability_mode: false, est_fps: [15, 25, 18] },
    GpuHw { name: "NVIDIA GeForce RTX 4070", vram_mb: 12288, render_scale: 0.9, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: true, stability_mode: false, est_fps: [15, 25, 18] },
    GpuHw { name: "NVIDIA GeForce RTX 4070 Super", vram_mb: 12288, render_scale: 0.9, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: true, stability_mode: false, est_fps: [15, 25, 18] },
    GpuHw { name: "NVIDIA GeForce RTX 4070 Ti", vram_mb: 12288, render_scale: 0.9, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: true, stability_mode: false, est_fps: [15, 25, 18] },
    GpuHw { name: "NVIDIA GeForce RTX 4070 Ti Super", vram_mb: 16384, render_scale: 1.0, output: "", upscaler: "", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [20, 35, 25] },
    GpuHw { name: "NVIDIA GeForce RTX 4080", vram_mb: 16384, render_scale: 1.0, output: "", upscaler: "", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [20, 35, 25] },
    GpuHw { name: "NVIDIA GeForce RTX 4080 Super", vram_mb: 16384, render_scale: 1.0, output: "", upscaler: "", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [20, 35, 25] },
    GpuHw { name: "NVIDIA GeForce RTX 4090", vram_mb: 24576, render_scale: 1.0, output: "", upscaler: "", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [30, 55, 40] },
    GpuHw { name: "NVIDIA GeForce RTX 5060", vram_mb: 8192, render_scale: 0.75, output: "", upscaler: "dlss-balanced", pipeline_wait: "balanced", ray_tracing: false, stability_mode: true, est_fps: [7, 14, 9] },
    GpuHw { name: "NVIDIA GeForce RTX 5060 Ti 8GB", vram_mb: 8192, render_scale: 0.85, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: false, est_fps: [10, 18, 13] },
    GpuHw { name: "NVIDIA GeForce RTX 5060 Ti 16GB", vram_mb: 16384, render_scale: 0.85, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: false, est_fps: [10, 18, 13] },
    GpuHw { name: "NVIDIA GeForce RTX 5070", vram_mb: 12288, render_scale: 0.9, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: true, stability_mode: false, est_fps: [15, 25, 18] },
    GpuHw { name: "NVIDIA GeForce RTX 5070 Ti", vram_mb: 16384, render_scale: 1.0, output: "", upscaler: "", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [20, 35, 25] },
    GpuHw { name: "NVIDIA GeForce RTX 5080", vram_mb: 16384, render_scale: 1.0, output: "", upscaler: "", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [20, 35, 25] },
    GpuHw { name: "NVIDIA GeForce RTX 5090", vram_mb: 32768, render_scale: 1.0, output: "", upscaler: "", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [30, 55, 40] },
    GpuHw { name: "NVIDIA GeForce GTX 1650 Mobile 4GB", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 2, 1] },
    GpuHw { name: "NVIDIA GeForce RTX 2060 Mobile 6GB", vram_mb: 6144, render_scale: 0.65, output: "", upscaler: "dlss-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [3, 6, 4] },
    GpuHw { name: "NVIDIA GeForce RTX 3050 Mobile 4GB", vram_mb: 4096, render_scale: 0.65, output: "", upscaler: "dlss-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [3, 6, 4] },
    GpuHw { name: "NVIDIA GeForce RTX 3060 Mobile 6GB", vram_mb: 6144, render_scale: 0.75, output: "", upscaler: "dlss-balanced", pipeline_wait: "balanced", ray_tracing: false, stability_mode: true, est_fps: [5, 10, 6] },
    GpuHw { name: "NVIDIA GeForce RTX 3070 Mobile 8GB", vram_mb: 8192, render_scale: 0.85, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: false, est_fps: [7, 13, 9] },
    GpuHw { name: "NVIDIA GeForce RTX 3080 Mobile 8GB", vram_mb: 8192, render_scale: 0.85, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: false, est_fps: [7, 13, 9] },
    GpuHw { name: "NVIDIA GeForce RTX 3080 Ti Mobile 16GB", vram_mb: 16384, render_scale: 0.9, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: true, stability_mode: false, est_fps: [11, 18, 13] },
    GpuHw { name: "NVIDIA GeForce RTX 4050 Mobile 6GB", vram_mb: 6144, render_scale: 0.65, output: "", upscaler: "dlss-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [3, 6, 4] },
    GpuHw { name: "NVIDIA GeForce RTX 4060 Mobile 8GB", vram_mb: 8192, render_scale: 0.85, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: false, est_fps: [7, 13, 9] },
    GpuHw { name: "NVIDIA GeForce RTX 4070 Mobile 8GB", vram_mb: 8192, render_scale: 0.9, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: true, stability_mode: false, est_fps: [11, 18, 13] },
    GpuHw { name: "NVIDIA GeForce RTX 4080 Mobile 12GB", vram_mb: 12288, render_scale: 1.0, output: "", upscaler: "", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [14, 25, 18] },
    GpuHw { name: "NVIDIA GeForce RTX 4090 Mobile 16GB", vram_mb: 16384, render_scale: 1.0, output: "", upscaler: "", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [21, 39, 28] },
    GpuHw { name: "NVIDIA GeForce RTX 5070 Mobile 8GB", vram_mb: 8192, render_scale: 0.9, output: "", upscaler: "dlss-quality", pipeline_wait: "balanced", ray_tracing: true, stability_mode: false, est_fps: [11, 18, 13] },
    GpuHw { name: "NVIDIA GeForce RTX 5080 Mobile 16GB", vram_mb: 16384, render_scale: 1.0, output: "", upscaler: "", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [14, 25, 18] },
    GpuHw { name: "NVIDIA GeForce RTX 5090 Mobile 24GB", vram_mb: 24576, render_scale: 1.0, output: "", upscaler: "", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [21, 39, 28] },
    // AMD
    GpuHw { name: "AMD Radeon RX 570", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [0, 0, 0] },
    GpuHw { name: "AMD Radeon RX 580 4GB", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [0, 0, 0] },
    GpuHw { name: "AMD Radeon RX 580 8GB", vram_mb: 8192, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [0, 0, 0] },
    GpuHw { name: "AMD Radeon RX 590", vram_mb: 8192, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [0, 0, 0] },
    GpuHw { name: "AMD Radeon RX Vega 56", vram_mb: 8192, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "AMD Radeon RX Vega 64", vram_mb: 8192, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "AMD Radeon RX 5500 XT 4GB", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "AMD Radeon RX 5500 XT 8GB", vram_mb: 8192, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "AMD Radeon RX 5600 XT", vram_mb: 6144, render_scale: 0.65, output: "", upscaler: "fsr-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [4, 8, 5] },
    GpuHw { name: "AMD Radeon RX 5700", vram_mb: 8192, render_scale: 0.65, output: "", upscaler: "fsr-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [4, 8, 5] },
    GpuHw { name: "AMD Radeon RX 5700 XT", vram_mb: 8192, render_scale: 0.75, output: "", upscaler: "fsr-balanced", pipeline_wait: "balanced", ray_tracing: false, stability_mode: true, est_fps: [6, 12, 8] },
    GpuHw { name: "AMD Radeon RX 6400", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "AMD Radeon RX 6500 XT", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "AMD Radeon RX 6600", vram_mb: 8192, render_scale: 0.65, output: "", upscaler: "fsr-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [4, 8, 5] },
    GpuHw { name: "AMD Radeon RX 6600 XT", vram_mb: 8192, render_scale: 0.65, output: "", upscaler: "fsr-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [4, 8, 5] },
    GpuHw { name: "AMD Radeon RX 6650 XT", vram_mb: 8192, render_scale: 0.75, output: "", upscaler: "fsr-balanced", pipeline_wait: "balanced", ray_tracing: false, stability_mode: true, est_fps: [6, 12, 8] },
    GpuHw { name: "AMD Radeon RX 6700", vram_mb: 10240, render_scale: 0.75, output: "", upscaler: "fsr-balanced", pipeline_wait: "balanced", ray_tracing: false, stability_mode: true, est_fps: [6, 12, 8] },
    GpuHw { name: "AMD Radeon RX 6700 XT", vram_mb: 12288, render_scale: 0.85, output: "", upscaler: "fsr-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: false, est_fps: [9, 16, 11] },
    GpuHw { name: "AMD Radeon RX 6750 XT", vram_mb: 12288, render_scale: 0.85, output: "", upscaler: "fsr-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: false, est_fps: [9, 16, 11] },
    GpuHw { name: "AMD Radeon RX 6800", vram_mb: 16384, render_scale: 0.9, output: "", upscaler: "fsr-quality", pipeline_wait: "balanced", ray_tracing: true, stability_mode: false, est_fps: [13, 22, 16] },
    GpuHw { name: "AMD Radeon RX 6800 XT", vram_mb: 16384, render_scale: 1.0, output: "", upscaler: "fsr-quality", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [18, 30, 22] },
    GpuHw { name: "AMD Radeon RX 6900 XT", vram_mb: 16384, render_scale: 1.0, output: "", upscaler: "fsr-quality", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [18, 30, 22] },
    GpuHw { name: "AMD Radeon RX 6950 XT", vram_mb: 16384, render_scale: 1.0, output: "", upscaler: "", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [25, 45, 35] },
    GpuHw { name: "AMD Radeon RX 7600", vram_mb: 8192, render_scale: 0.65, output: "", upscaler: "fsr-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [4, 8, 5] },
    GpuHw { name: "AMD Radeon RX 7600 XT", vram_mb: 16384, render_scale: 0.75, output: "", upscaler: "fsr-balanced", pipeline_wait: "balanced", ray_tracing: false, stability_mode: true, est_fps: [6, 12, 8] },
    GpuHw { name: "AMD Radeon RX 7700 XT", vram_mb: 12288, render_scale: 0.85, output: "", upscaler: "fsr-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: false, est_fps: [9, 16, 11] },
    GpuHw { name: "AMD Radeon RX 7800 XT", vram_mb: 16384, render_scale: 0.9, output: "", upscaler: "fsr-quality", pipeline_wait: "balanced", ray_tracing: true, stability_mode: false, est_fps: [13, 22, 16] },
    GpuHw { name: "AMD Radeon RX 7900 GRE", vram_mb: 16384, render_scale: 1.0, output: "", upscaler: "fsr-quality", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [18, 30, 22] },
    GpuHw { name: "AMD Radeon RX 7900 XT", vram_mb: 20480, render_scale: 1.0, output: "", upscaler: "fsr-quality", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [18, 30, 22] },
    GpuHw { name: "AMD Radeon RX 7900 XTX", vram_mb: 24576, render_scale: 1.0, output: "", upscaler: "", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [25, 45, 35] },
    GpuHw { name: "AMD Radeon RX 9060 XT", vram_mb: 16384, render_scale: 0.85, output: "", upscaler: "fsr-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: false, est_fps: [9, 16, 11] },
    GpuHw { name: "AMD Radeon RX 9070", vram_mb: 16384, render_scale: 0.9, output: "", upscaler: "fsr-quality", pipeline_wait: "balanced", ray_tracing: true, stability_mode: false, est_fps: [13, 22, 16] },
    GpuHw { name: "AMD Radeon RX 9070 XT", vram_mb: 16384, render_scale: 1.0, output: "", upscaler: "fsr-quality", pipeline_wait: "quality", ray_tracing: true, stability_mode: false, est_fps: [18, 30, 22] },
    GpuHw { name: "AMD Radeon 680M", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "fsr-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 2, 1] },
    GpuHw { name: "AMD Radeon 780M", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "fsr-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 2, 1] },
    GpuHw { name: "AMD Radeon 890M", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "fsr-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 2, 1] },
    // Intel
    GpuHw { name: "Intel Arc A770 16GB", vram_mb: 16384, render_scale: 0.85, output: "", upscaler: "fsr-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: true, est_fps: [6, 12, 8] },
    GpuHw { name: "Intel Arc A770 8GB", vram_mb: 8192, render_scale: 0.85, output: "", upscaler: "fsr-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: true, est_fps: [6, 12, 8] },
    GpuHw { name: "Intel Arc A750 8GB", vram_mb: 8192, render_scale: 0.75, output: "", upscaler: "fsr-balanced", pipeline_wait: "balanced", ray_tracing: false, stability_mode: true, est_fps: [5, 10, 6] },
    GpuHw { name: "Intel Arc A580 8GB", vram_mb: 8192, render_scale: 0.65, output: "", upscaler: "fsr-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [3, 7, 4] },
    GpuHw { name: "Intel Arc A380 6GB", vram_mb: 6144, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "Intel Arc A310 4GB", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 2, 1] },
    GpuHw { name: "Intel Arc B580 12GB", vram_mb: 12288, render_scale: 0.85, output: "", upscaler: "fsr-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: true, est_fps: [6, 12, 8] },
    GpuHw { name: "Intel Arc B570 10GB", vram_mb: 10240, render_scale: 0.85, output: "", upscaler: "fsr-quality", pipeline_wait: "balanced", ray_tracing: false, stability_mode: true, est_fps: [6, 12, 8] },
    GpuHw { name: "Intel Arc Graphics 140V", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "fsr-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "Intel Arc Graphics 130V", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "fsr-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "Intel Arc Graphics (Meteor Lake)", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "fsr-performance", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [1, 3, 1] },
    GpuHw { name: "Intel Iris Xe Graphics (14th Gen)", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [0, 1, 0] },
    GpuHw { name: "Intel Iris Xe Graphics (13th Gen)", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [0, 1, 0] },
    GpuHw { name: "Intel Iris Xe Graphics (12th Gen)", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [0, 1, 0] },
    GpuHw { name: "Intel Iris Xe Graphics (11th Gen)", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [0, 1, 0] },
    GpuHw { name: "Intel Iris Xe Graphics G7", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [0, 1, 0] },
    GpuHw { name: "Intel UHD Graphics 770", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [0, 0, 0] },
    GpuHw { name: "Intel UHD Graphics 750", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [0, 0, 0] },
    GpuHw { name: "Intel UHD Graphics 730", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [0, 0, 0] },
    GpuHw { name: "Intel UHD Graphics 630", vram_mb: 4096, render_scale: 0.5, output: "", upscaler: "", pipeline_wait: "perf", ray_tracing: false, stability_mode: true, est_fps: [0, 0, 0] },
];
const HW_CPUS: &[CpuHw] = &[
    // Hand-tuned
    CpuHw { name: "AMD Ryzen 5 5500", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    // Intel
    CpuHw { name: "Intel Core i5-9400F", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i5-9600K", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i7-9700K", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i9-9900K", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i9-9900KF", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i5-10400F", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i5-10600K", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i7-10700K", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i9-10900K", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i5-11400F", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i5-11600K", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i7-11700K", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i9-11900K", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i3-12100F", thin_threads: 2, under_threads: 1, land_threads: 1, map_threads: 1, pipeline_workers: 1, async_submit: false, late_wait: false },
    CpuHw { name: "Intel Core i5-12400F", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i5-12600K", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i7-12700K", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i9-12900K", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i5-13400F", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i5-13500", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i5-13600K", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i7-13700K", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i9-13900K", thin_threads: 10, under_threads: 4, land_threads: 5, map_threads: 2, pipeline_workers: 5, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i5-14400F", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i5-14600K", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i7-14700K", thin_threads: 10, under_threads: 4, land_threads: 5, map_threads: 2, pipeline_workers: 5, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i9-14900K", thin_threads: 10, under_threads: 4, land_threads: 5, map_threads: 2, pipeline_workers: 5, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core Ultra 5 225", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core Ultra 5 235", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core Ultra 5 245K", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core Ultra 7 265K", thin_threads: 10, under_threads: 4, land_threads: 5, map_threads: 2, pipeline_workers: 5, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core Ultra 9 285K", thin_threads: 12, under_threads: 4, land_threads: 6, map_threads: 2, pipeline_workers: 6, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i7-1260U", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core i7-1360P", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core Ultra 7 155H", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core Ultra 9 185H", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true, late_wait: true },
    CpuHw { name: "Intel Core Ultra 7 258V", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    // AMD
    CpuHw { name: "AMD Ryzen 3 3100", thin_threads: 2, under_threads: 1, land_threads: 1, map_threads: 1, pipeline_workers: 1, async_submit: false, late_wait: false },
    CpuHw { name: "AMD Ryzen 3 3300X", thin_threads: 2, under_threads: 1, land_threads: 1, map_threads: 1, pipeline_workers: 1, async_submit: false, late_wait: false },
    CpuHw { name: "AMD Ryzen 3 4100", thin_threads: 2, under_threads: 1, land_threads: 1, map_threads: 1, pipeline_workers: 1, async_submit: false, late_wait: false },
    CpuHw { name: "AMD Ryzen 3 5300G", thin_threads: 2, under_threads: 1, land_threads: 1, map_threads: 1, pipeline_workers: 1, async_submit: false, late_wait: false },
    CpuHw { name: "AMD Ryzen 5 3500X", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 5 3600", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 5 3600X", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 5 4500", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 5 5600", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 5 5600X", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 5 5600G", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 7 5700X3D", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 5 7500F", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 5 7600", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 5 7600X", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 5 7600X3D", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 5 8600G", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 5 9600X", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 7 3700X", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 7 3800X", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 7 5700X", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 7 5800X", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 7 5800X3D", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 7 5700G", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 7 7700", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 7 7700X", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 7 7800X3D", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 7 8700G", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 7 9700X", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 7 9800X3D", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 9 3900X", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 9 3950X", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 9 5900X", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 9 5950X", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 9 7900", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 9 7900X", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 9 7900X3D", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 4, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 9 7950X", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 9 7950X3D", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 5, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 9 9900X", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 9 9900X3D", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 4, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 9 9950X", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 4, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 9 9950X3D", thin_threads: 8, under_threads: 3, land_threads: 4, map_threads: 2, pipeline_workers: 5, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 5 7640U", thin_threads: 3, under_threads: 2, land_threads: 2, map_threads: 1, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 7 7840U", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 7 7840HS", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen 9 7940HS", thin_threads: 4, under_threads: 2, land_threads: 2, map_threads: 2, pipeline_workers: 2, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen AI 9 HX 370", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen AI 9 HX 375", thin_threads: 6, under_threads: 2, land_threads: 3, map_threads: 2, pipeline_workers: 3, async_submit: true, late_wait: true },
    CpuHw { name: "AMD Ryzen Threadripper 7960X", thin_threads: 12, under_threads: 4, land_threads: 6, map_threads: 2, pipeline_workers: 6, async_submit: true, late_wait: true },
];
const HW_RAMS: &[RamHw] = &[
    RamHw { name: "4 GB DDR3 1333 MHz",    gb: 4,   working_set_mb: 1350,  inplace: 4, window_kb: 32,  levels_on_demand: true  },
    RamHw { name: "4 GB DDR3 1600 MHz",    gb: 4,   working_set_mb: 1350,  inplace: 4, window_kb: 32,  levels_on_demand: true  },
    RamHw { name: "4 GB DDR4 2133 MHz",    gb: 4,   working_set_mb: 1500,  inplace: 4, window_kb: 32,  levels_on_demand: true  },
    RamHw { name: "4 GB DDR4 2400 MHz",    gb: 4,   working_set_mb: 1500,  inplace: 4, window_kb: 32,  levels_on_demand: true  },
    RamHw { name: "8 GB DDR3 1333 MHz",    gb: 8,   working_set_mb: 2700,  inplace: 3, window_kb: 48,  levels_on_demand: true  },
    RamHw { name: "8 GB DDR3 1600 MHz",    gb: 8,   working_set_mb: 2700,  inplace: 3, window_kb: 48,  levels_on_demand: true  },
    RamHw { name: "8 GB DDR3 1866 MHz",    gb: 8,   working_set_mb: 2700,  inplace: 3, window_kb: 48,  levels_on_demand: true  },
    RamHw { name: "8 GB DDR4 2133 MHz",    gb: 8,   working_set_mb: 3000,  inplace: 3, window_kb: 48,  levels_on_demand: true  },
    RamHw { name: "8 GB DDR4 2400 MHz",    gb: 8,   working_set_mb: 3000,  inplace: 3, window_kb: 48,  levels_on_demand: true  },
    RamHw { name: "8 GB DDR4 2666 MHz",    gb: 8,   working_set_mb: 3000,  inplace: 3, window_kb: 48,  levels_on_demand: true  },
    RamHw { name: "8 GB DDR4 3000 MHz",    gb: 8,   working_set_mb: 3000,  inplace: 3, window_kb: 48,  levels_on_demand: true  },
    RamHw { name: "8 GB DDR4 3200 MHz",    gb: 8,   working_set_mb: 3000,  inplace: 3, window_kb: 48,  levels_on_demand: true  },
    RamHw { name: "16 GB DDR3 1600 MHz",   gb: 16,  working_set_mb: 4522,  inplace: 2, window_kb: 64,  levels_on_demand: true  },
    RamHw { name: "16 GB DDR3 2133 MHz",   gb: 16,  working_set_mb: 4522,  inplace: 2, window_kb: 64,  levels_on_demand: true  },
    RamHw { name: "16 GB DDR4 2133 MHz",   gb: 16,  working_set_mb: 5024,  inplace: 2, window_kb: 64,  levels_on_demand: true  },
    RamHw { name: "16 GB DDR4 2400 MHz",   gb: 16,  working_set_mb: 5024,  inplace: 2, window_kb: 64,  levels_on_demand: true  },
    RamHw { name: "16 GB DDR4 2666 MHz",   gb: 16,  working_set_mb: 5024,  inplace: 2, window_kb: 64,  levels_on_demand: true  },
    RamHw { name: "16 GB DDR4 3000 MHz",   gb: 16,  working_set_mb: 5024,  inplace: 2, window_kb: 64,  levels_on_demand: true  },
    RamHw { name: "16 GB DDR4 3200 MHz",   gb: 16,  working_set_mb: 5024,  inplace: 2, window_kb: 64,  levels_on_demand: true  },
    RamHw { name: "16 GB DDR4 3600 MHz",   gb: 16,  working_set_mb: 5024,  inplace: 2, window_kb: 64,  levels_on_demand: true  },
    RamHw { name: "16 GB DDR4 4000 MHz",   gb: 16,  working_set_mb: 5024,  inplace: 2, window_kb: 64,  levels_on_demand: true  },
    RamHw { name: "16 GB DDR5 4800 MHz",   gb: 16,  working_set_mb: 5275,  inplace: 2, window_kb: 64,  levels_on_demand: true  },
    RamHw { name: "16 GB DDR5 5200 MHz",   gb: 16,  working_set_mb: 5275,  inplace: 2, window_kb: 64,  levels_on_demand: true  },
    RamHw { name: "16 GB DDR5 5600 MHz",   gb: 16,  working_set_mb: 5275,  inplace: 2, window_kb: 64,  levels_on_demand: true  },
    RamHw { name: "16 GB DDR5 6000 MHz",   gb: 16,  working_set_mb: 5526,  inplace: 2, window_kb: 64,  levels_on_demand: true  },
    RamHw { name: "16 GB DDR5 6400 MHz",   gb: 16,  working_set_mb: 5526,  inplace: 2, window_kb: 64,  levels_on_demand: true  },
    RamHw { name: "24 GB DDR5 4800 MHz",   gb: 24,  working_set_mb: 8400,  inplace: 2, window_kb: 96,  levels_on_demand: true  },
    RamHw { name: "24 GB DDR5 5600 MHz",   gb: 24,  working_set_mb: 8400,  inplace: 2, window_kb: 96,  levels_on_demand: true  },
    RamHw { name: "24 GB DDR5 6000 MHz",   gb: 24,  working_set_mb: 8800,  inplace: 2, window_kb: 96,  levels_on_demand: true  },
    RamHw { name: "24 GB DDR5 6400 MHz",   gb: 24,  working_set_mb: 8800,  inplace: 2, window_kb: 96,  levels_on_demand: true  },
    RamHw { name: "32 GB DDR4 2666 MHz",   gb: 32,  working_set_mb: 11000, inplace: 1, window_kb: 128, levels_on_demand: false },
    RamHw { name: "32 GB DDR4 3000 MHz",   gb: 32,  working_set_mb: 11000, inplace: 1, window_kb: 128, levels_on_demand: false },
    RamHw { name: "32 GB DDR4 3200 MHz",   gb: 32,  working_set_mb: 11000, inplace: 1, window_kb: 128, levels_on_demand: false },
    RamHw { name: "32 GB DDR4 3600 MHz",   gb: 32,  working_set_mb: 11000, inplace: 1, window_kb: 128, levels_on_demand: false },
    RamHw { name: "32 GB DDR4 4000 MHz",   gb: 32,  working_set_mb: 11000, inplace: 1, window_kb: 128, levels_on_demand: false },
    RamHw { name: "32 GB DDR5 4800 MHz",   gb: 32,  working_set_mb: 11550, inplace: 1, window_kb: 128, levels_on_demand: false },
    RamHw { name: "32 GB DDR5 5200 MHz",   gb: 32,  working_set_mb: 11550, inplace: 1, window_kb: 128, levels_on_demand: false },
    RamHw { name: "32 GB DDR5 5600 MHz",   gb: 32,  working_set_mb: 11550, inplace: 1, window_kb: 128, levels_on_demand: false },
    RamHw { name: "32 GB DDR5 6000 MHz",   gb: 32,  working_set_mb: 12100, inplace: 1, window_kb: 128, levels_on_demand: false },
    RamHw { name: "32 GB DDR5 6400 MHz",   gb: 32,  working_set_mb: 12100, inplace: 1, window_kb: 128, levels_on_demand: false },
    RamHw { name: "32 GB DDR5 7200 MHz",   gb: 32,  working_set_mb: 12100, inplace: 1, window_kb: 128, levels_on_demand: false },
    RamHw { name: "48 GB DDR5 5600 MHz",   gb: 48,  working_set_mb: 17850, inplace: 1, window_kb: 160, levels_on_demand: false },
    RamHw { name: "48 GB DDR5 6000 MHz",   gb: 48,  working_set_mb: 18700, inplace: 1, window_kb: 160, levels_on_demand: false },
    RamHw { name: "48 GB DDR5 6400 MHz",   gb: 48,  working_set_mb: 18700, inplace: 1, window_kb: 160, levels_on_demand: false },
    RamHw { name: "64 GB DDR4 3200 MHz",   gb: 64,  working_set_mb: 22000, inplace: 0, window_kb: 256, levels_on_demand: false },
    RamHw { name: "64 GB DDR4 3600 MHz",   gb: 64,  working_set_mb: 22000, inplace: 0, window_kb: 256, levels_on_demand: false },
    RamHw { name: "64 GB DDR5 5600 MHz",   gb: 64,  working_set_mb: 23100, inplace: 0, window_kb: 256, levels_on_demand: false },
    RamHw { name: "64 GB DDR5 6000 MHz",   gb: 64,  working_set_mb: 24200, inplace: 0, window_kb: 256, levels_on_demand: false },
    RamHw { name: "64 GB DDR5 6400 MHz",   gb: 64,  working_set_mb: 24200, inplace: 0, window_kb: 256, levels_on_demand: false },
    RamHw { name: "64 GB DDR5 8000 MHz",   gb: 64,  working_set_mb: 24200, inplace: 0, window_kb: 256, levels_on_demand: false },
    RamHw { name: "128 GB DDR4 3200 MHz",  gb: 128, working_set_mb: 48000, inplace: 0, window_kb: 512, levels_on_demand: false },
    RamHw { name: "128 GB DDR5 5600 MHz",  gb: 128, working_set_mb: 50400, inplace: 0, window_kb: 512, levels_on_demand: false },
    RamHw { name: "128 GB DDR5 6000 MHz",  gb: 128, working_set_mb: 52800, inplace: 0, window_kb: 512, levels_on_demand: false },
];

fn find_gpu(name: &str) -> Option<&'static GpuHw> { HW_GPUS.iter().find(|g| g.name == name) }
fn find_cpu(name: &str) -> Option<&'static CpuHw> { HW_CPUS.iter().find(|c| c.name == name) }
fn find_ram(name: &str) -> Option<&'static RamHw> { HW_RAMS.iter().find(|r| r.name == name) }

/// Detected CPU brand via `wmic cpu get name`. Cached. Empty string on failure.
fn detect_cpu_name() -> String {
    static V: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    V.get_or_init(|| {
        #[cfg(windows)] {
            if let Ok(out) = Command::new("wmic").args(["cpu", "get", "name"]).output() {
                let s = String::from_utf8_lossy(&out.stdout);
                for line in s.lines().map(str::trim).filter(|l| !l.is_empty() && *l != "Name") {
                    return line.to_string();
                }
            }
        }
        String::new()
    }).clone()
}

/// System state checks shown in Settings → System check. Each returns a row
/// (label, "ok"/"warn"/"unknown", one-line hint). Detection is cheap; this
/// runs on every Status rebuild. Only returns checks that are detectable
/// without admin rights or NVAPI (so ReBAR, which needs NVAPI/vendor tools,
/// is deliberately omitted — detecting it reliably means shipping NVAPI).
fn compute_sys_check() -> Vec<(String, String, String)> {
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
        let hags = Command::new("reg").args([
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
        let gm = Command::new("reg").args([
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
        let drv = Command::new("nvidia-smi").args(["--query-gpu=driver_version", "--format=csv,noheader"]).output().ok();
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
        rows.push(("Streamline SDK (DLSS/FG)".into(), "ok".into(), "Installed — V4 will engage DLSS + Frame Gen.".into()));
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
    let api = Command::new("curl").args([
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
    let dl = Command::new("curl").args([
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
    let ps = Command::new("powershell").args([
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
        (true, "Streamline installed. DLSS + Frame Generation available on V4.".into())
    } else {
        (false, "unpacked, but sl.interposer.dll not found in the archive".into())
    }
}

/// Detected GPU brand via `wmic path win32_videocontroller get name`.
fn detect_gpu_name() -> String {
    static V: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    V.get_or_init(|| {
        #[cfg(windows)] {
            if let Ok(out) = Command::new("wmic").args(["path", "win32_videocontroller", "get", "name"]).output() {
                let s = String::from_utf8_lossy(&out.stdout);
                for line in s.lines().map(str::trim).filter(|l| !l.is_empty() && *l != "Name") {
                    return line.to_string();
                }
            }
        }
        String::new()
    }).clone()
}

/// Nearest GPU match from the catalogue; falls back to empty when none.
fn nearest_catalogue_gpu(detected: &str) -> &'static str {
    let d = detected.to_lowercase();
    HW_GPUS.iter().find(|g| d.contains(&g.name.to_lowercase())).map(|g| g.name).unwrap_or("")
}
fn nearest_catalogue_cpu(detected: &str) -> &'static str {
    let d = detected.to_lowercase();
    HW_CPUS.iter().find(|c| d.contains(&c.name.to_lowercase())).map(|c| c.name).unwrap_or("")
}
fn nearest_catalogue_ram(ram_gb_: u64) -> &'static str {
    HW_RAMS.iter().find(|r| r.gb as u64 == ram_gb_).map(|r| r.name).unwrap_or("")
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
    /// torrent download and the exe arrived in separate folders.
    #[serde(default)]
    game_data_dir: String,
    /// Path to the Vice compatibility-layer executable (Vice.exe).
    /// Aliases accept older config keys so pre-rebrand installs migrate silently.
    #[serde(default)]
    vice_exe: String,
    /// Frame-generation mode: "off", "smooth-motion", "afmf", "lossless-scaling",
    /// "magpie". DLSS-FG is listed in the UI but is not applicable to this
    /// title (requires game-side engine integration we don't own).
    #[serde(default)]
    fg_mode: String,
    /// Frame-generation multiplier when the mode supports it (2, 3, 4). Only
    /// used by modes that accept a factor via their own config (noted in UI).
    #[serde(default)]
    fg_multiplier: u8,
    /// VICE_DUALSENSE — "auto" (unset, default), "off" (= "0", leave HID to
    /// a remapper like Steam Input / DS4Windows / DualSenseX), or "both" (= "1",
    /// XInput pad + direct DualSense simultaneously). Vice commit d35ea68.
    #[serde(default)]
    dualsense_mode: String,
    /// Enable the game's ray-traced indirect light (sets VICE_BVH_BUILDER=1).
    /// Fixes dark unexplored areas, costs about a third of your framerate.
    #[serde(default)]
    ray_tracing: bool,
    /// VICE_AMBIENT_RT=<least>,<most> — stand-in band for the traced
    /// indirect light (the compat backend commit 77137b9). Only fires when
    /// `ray_tracing` is on. Lights dark RT interiors that would otherwise
    /// stay pitch black. Conservative default band "0.6,1.4".
    #[serde(default)] ambient_rt_fallback: bool,
    /// Trade a bit of visual detail for more fps: skips some landscape work,
    /// shortens the stand-in budget, and spends less per-frame time streaming
    /// textures so the draw loop keeps moving.
    #[serde(default)]
    optimization_mode: bool,
    /// Override the auto-tuned output size. Empty = tier picks (720p on ram
    /// tier, 1080p elsewhere). One of the game's display modes: 1280x720,
    /// 1664x936, 1920x1080, 2560x1440, 3840x2160.
    #[serde(default)]
    output_resolution: String,
    /// Override the internal render scale (0.5-1.0). 0 = tier default.
    #[serde(default)]
    render_scale: f32,
    /// Override the ambient brightness boost (0.5-2.0). 0 = tier default.
    #[serde(default)]
    ambient: f32,
    /// Override the pipeline stand-in budget: "" (auto), "quality" (10 s wait,
    /// no flashes), "balanced" (500 ms), "perf" (150 ms, more stand-in frames).
    #[serde(default)]
    pipeline_wait: String,
    /// Auto-tune bias: "quality" | "balanced" | "performance". Chosen by the
    /// user; Auto-tune button writes a preset into the explicit settings.
    #[serde(default)]
    autotune_mode: String,
    /// Explicit thread overrides. 0 = use tier/profile default.
    #[serde(default)] thin_threads: u32,
    #[serde(default)] under_threads: u32,
    #[serde(default)] land_threads: u32,
    #[serde(default)] map_threads: u32,
    #[serde(default)] pipeline_workers: u32,
    /// Advanced Vice toggles. None of these are required for a working play;
    /// expose so the user can tune per-scene without editing config.json.
    #[serde(default)] land_skip: bool,
    #[serde(default)] pipeline_lowest: bool,
    #[serde(default)] card_awake: bool,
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
    /// Opt into the safe-mode auto-patcher: after bundled + fetched signatures
    /// land, scan the game exe for conditional jumps whose target lands inside
    /// a trap page (runs of 16+ `cc` bytes) and NOP them. Capped at a small
    /// ceiling so a bad heuristic can't cascade. Writes a sidecar JSON log
    /// of every auto-patch for after-the-fact review. Off by default — users
    /// with the bundled 1.0.2.1 build gain nothing from it.
    #[serde(default)] auto_patch_safe: bool,
    /// Opt-in bisection tuning for a new build: each Play reverts the exe
    /// from the backup, applies a sliding window of trap-jump candidates,
    /// then launches. User clicks Lock in the UI when a set runs OK, which
    /// turns bisection off and makes that set stick.
    #[serde(default)] bisection_mode: bool,
    /// Which window of 5 candidates the next bisection Play applies.
    /// Incremented by the "Next attempt" button.
    #[serde(default)] bisection_attempt: u32,
    /// DirectStorage I/O mode routed into Vice via `VICE_DSTORAGE_IO`.
    /// Accepts "handles" (default vice behaviour), "direct" (per-worker
    /// handles + `FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED`, bypasses the
    /// OS file cache so multi-GB RPF streaming doesn't thrash Windows cache),
    /// "overlapped" (one handle, overlapped reads), or "one" (serial through
    /// one handle). Empty = fall through to Vice's own default. "direct" is
    /// the win for the store-robbery / open-world streaming hitches.
    #[serde(default)] dstorage_io: String,
    /// Native DirectStorage backend opt-in. Default `true` so streaming
    /// reads route through the real DStorage runtime on Win11. Users
    /// who hit "scenes don't load" or other streaming-side bugs can
    /// turn this off to fall back to the Workers I/O path and diagnose.
    #[serde(default = "default_dstorage_native")]
    dstorage_native: bool,
    /// Stability mode: forces Vice's conservative GPU submission pattern
    /// (indirect batch 1, no indirect windowing, serial card pacing).
    /// Trades ~5-10% fps for TDR resistance.
    #[serde(default)] stability_mode: bool,
    /// Verbose diagnostics: full D3D12 DRED crash capture + info-level
    /// Vice logging. Enable before reproducing a crash, then grab the
    /// Vice log for support. ~5-10% perf cost.
    #[serde(default)] verbose_diagnostics: bool,
    /// Skip mesh-shader dispatches entirely. Trades missing geometry
    /// for no mesh-shader-translation flicker + no mesh-related TDRs.
    /// Last-resort fix when nothing else helps the blue-flash cascade.
    #[serde(default)] skip_mesh_dispatches: bool,
    /// VICE_LATE_WAIT=1 — parallelize GPU submission with CPU prep.
    /// Vice docs: frame prep + wait + copyback were serial; this flag
    /// pipelines them. Potential fps win on CPU-bound scenes.
    #[serde(default)] late_wait: bool,
    /// Comma-separated pipeline hashes to NOP out. Enable verbose
    /// diagnostics, reproduce a crash, grep Vice log for the pipeline
    /// hash that was being drawn at crash time, add it here, retry.
    /// Empty = no additional skips.
    #[serde(default)] extra_skip_pipelines: String,
    /// VICE_ASYNC_SUBMIT=1 — submit lists on a background thread so
    /// the submitting caller doesn't block. Shaves per-list submit
    /// latency off the hot frame path. Stacks with late_wait.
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
    /// VICE_RTV_FORMAT_LOG=1 — RTV format mismatch detector. Compares
    /// the color views passed to OMSetRenderTargets against the formats
    /// the graphics PSO declared. Logs the draw/shader pair when they
    /// differ — upstream's exact signal for the banding Known Problem.
    /// Flag is `#[cfg(feature = "diagnostics")]` in Vice so this toggle
    /// requires the diagnostics-build companion binary (Vice-Diag.exe),
    /// which the launcher auto-picks when this (or any diag flag) is on.
    #[serde(default)] rtv_format_log: bool,
    /// VICE_FRAME_INTERVAL_MS — frame interval override (0 = uncapped,
    /// 16.667 = 60fps, 33.333 = 30fps). Empty = title's default. From
    /// play.ps1's -FrameIntervalMs. Useful for thermal / power headroom.
    #[serde(default)] frame_interval_ms: String,
    /// PC upscaler mode: "" = off, "dlss-quality/balanced/performance",
    /// "fsr-quality/balanced/performance", or the "-4k-" variants for
    /// render-to-4K. the compat backend's Nov 27 measurement: DLSS Quality + FG
    /// took 4K from 32 to 53 presented fps. Big quality-preserving win.
    #[serde(default)] upscaler: String,
    /// Cinematic mode — tolerate long pipeline-compile pauses in exchange
    /// for cutscenes without stand-in flicker. Sets VICE_SCREEN_WAIT_MS
    /// to 29_000 (just under Vice's 30 s watchdog) and VICE_PIPELINE_
    /// WAIT_MS to 5_000. Keeps the GPU clocks up between submits and lets
    /// async_submit + late_wait feed the compile lane as fast as the CPU
    /// allows. User flips on before a cutscene-heavy session; flips off
    /// for free-roam gameplay where pauses hurt more than stand-ins.
    #[serde(default)] cinematic_mode: bool,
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
    /// Which backend exe to spawn. 1=the compat backend, 2=the compat backend, etc. (see BACKENDS).
    /// Each version has its own Vice-V<N>.exe in the install dir.
    #[serde(default = "default_backend_version")] backend_version: u32,
}

fn default_backend_version() -> u32 { 2 }

fn default_dstorage_native() -> bool { true }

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
            fg_mode:           "off".into(),
            fg_multiplier:     2,
            dualsense_mode:    "auto".into(),
            ray_tracing:       false,
            ambient_rt_fallback: false,
            optimization_mode: false,
            output_resolution: String::new(),
            render_scale:      0.0,
            ambient:           0.0,
            pipeline_wait:     String::new(),
            autotune_mode:     "balanced".into(),
            thin_threads:      0,
            under_threads:     0,
            land_threads:      0,
            map_threads:       0,
            pipeline_workers:  0,
            land_skip:         false,
            pipeline_lowest:   false,
            card_awake:        false,
            early_textures_ms: 0,
            power_plan_high:   true,   // on by default — small free win
            game_mode_off:     true,   // on by default — Game Mode hurts translation layers
            _update_repo_compat: String::new(),
            override_primary_repo: None,
            override_backup_repo:  None,
            fallback_only:     false,
            auto_patch_safe:   false,
            bisection_mode:    false,
            bisection_attempt: 0,
            dstorage_io:       "direct".into(),
            dstorage_native:   true,
            stability_mode:    false,
            verbose_diagnostics: false,
            skip_mesh_dispatches: false,
            late_wait:         false,
            extra_skip_pipelines: String::new(),
            async_submit:      false,
            indirect_rest:     false,
            d3d12_adapter:     String::new(),
            walls_trace:       false,
            rtv_format_log:    false,
            cinematic_mode:    false,
            frame_interval_ms: String::new(),
            upscaler:          String::new(),
            dismissed_banners: Vec::new(),
            hw_gpu:            String::new(),
            hw_cpu:            String::new(),
            hw_ram:            String::new(),
            backend_version:   2,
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
        // Always derive vice_exe from the selected backend_version so the
        // on-disk file matches the user's dropdown pick. Fallback to the
        // bundled Vice.exe if the versioned file is missing.
        if cfg.backend_version == 0 { cfg.backend_version = 2; }
        cfg.vice_exe = backend_exe(cfg.backend_version);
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
    /// Frame-generation choice + multiplier, echoed so the Settings UI can
    /// repaint its dropdowns after a save without losing the user's pick.
    fg_mode: String,
    fg_multiplier: u8,
    dualsense_mode: String,
    ray_tracing: bool,
    ambient_rt_fallback: bool,
    optimization_mode: bool,
    output_resolution: String,
    render_scale: f32,
    ambient: f32,
    pipeline_wait: String,
    autotune_mode: String,
    thin_threads: u32,
    under_threads: u32,
    land_threads: u32,
    map_threads: u32,
    pipeline_workers: u32,
    land_skip: bool,
    pipeline_lowest: bool,
    card_awake: bool,
    early_textures_ms: u32,
    power_plan_high: bool,
    game_mode_off: bool,
    auto_patch_safe: bool,
    bisection_mode: bool,
    bisection_attempt: u32,
    dstorage_io: String,
    dstorage_native: bool,
    stability_mode: bool,
    verbose_diagnostics: bool,
    skip_mesh_dispatches: bool,
    late_wait: bool,
    extra_skip_pipelines: String,
    async_submit: bool,
    indirect_rest: bool,
    d3d12_adapter: String,
    walls_trace: bool,
    rtv_format_log: bool,
    cinematic_mode: bool,
    frame_interval_ms: String,
    upscaler: String,
    dismissed_banners: Vec<String>,
    /// Hardware picker catalogue + user picks + what was auto-detected.
    hw_pick: (String, String, String),    // (gpu, cpu, ram)
    hw_detected: (String, String, String),
    hw_catalogue_gpus: Vec<(String, [u32; 3])>, // (name, est_fps[V1,V2,V3])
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
    /// own CSV (V1 VICTORY_BENCH_CSV / V2 ANYXBOXX_FPS_CSV). None until a
    /// session has run at least once on V1 or V2. V3/V4 don't write telemetry.
    last_session: Option<serde_json::Value>,
    /// Current backend pick and the full list for the Settings dropdown.
    backend_version: u32,
    backends: Vec<(u32, String)>,
    /// Count of `kind=crashed` events in the last ~10 exit entries of
    /// launcher.log. When >= 2 and stability_mode / skip_mesh are both
    /// off, the UI surfaces a red nudge banner pointing at the §112
    /// "Apply ALL TDR mitigations" button. Zero when the log is fresh.
    recent_crashes: u32,
    vice_version: String,
    precache_completed: bool,
    /// Build identifier for the user's game exe, formatted as "0xXXXXXXXX"
    /// (PE TimeDateStamp in hex). Empty when no exe selected.
    game_build_tag: String,
    /// Coverage summary: "complete" (12/12), "partial N/12", "unknown 0/12",
    /// or "no exe" when the exe path is empty / missing.
    game_build_status: String,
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
    version: String,
}

/// Read the game exe (up to ~128 MB) and count how many bundled + fetched
/// signatures match. Also pulls the PE timestamp as a human-readable build
/// tag. Returns (tag, matched, total). Reads are cheap (one mmap-equivalent
/// read per status call); all failures degrade to ("", 0, 12).
fn probe_build_coverage(exe: &Path) -> (String, u32, u32) {
    // Memo keyed on (path, mtime, exe size): status compute runs this on
    // every IPC tick, and reading the 120 MB game exe + pattern-scanning
    // it stalls the UI event loop. The result only changes when the exe
    // itself changes, so cache keyed on its filesystem metadata. HDD
    // users were seeing multi-second launcher lag from the uncached path.
    static CACHE: std::sync::Mutex<Option<(std::path::PathBuf, std::time::SystemTime, u64, (String, u32, u32))>>
        = std::sync::Mutex::new(None);
    let meta = exe.metadata().ok();
    let key = meta.as_ref().and_then(|m| m.modified().ok().map(|t| (t, m.len())));
    if let Some((mtime, size)) = key {
        if let Ok(guard) = CACHE.lock() {
            if let Some((cp, ct, cs, cv)) = guard.as_ref() {
                if cp == exe && *ct == mtime && *cs == size {
                    return cv.clone();
                }
            }
        }
    }
    let Ok(data) = std::fs::read(exe) else { return (String::new(), 0, GAME_PATCHES.len() as u32); };
    let tag = pe_timestamp(&data)
        .map(|t| format!("0x{:08x}", t))
        .unwrap_or_default();
    let mut matched = 0u32;
    for p in GAME_PATCHES {
        if find_patch_site_fuzzy(&data, p.prefix, p.suffix, p.new.len()).is_some() {
            matched += 1;
        }
    }
    let mut total = GAME_PATCHES.len() as u32;
    if let Some(fetched) = FETCHED_PATCHES.get() {
        for (prefix, new, suffix) in fetched.iter().map(|(a, b, c)| (a.as_slice(), b.as_slice(), c.as_slice())) {
            total += 1;
            if find_patch_site_fuzzy(&data, prefix, suffix, new.len()).is_some() {
                matched += 1;
            }
        }
    }
    let result = (tag, matched, total);
    if let Some((mtime, size)) = key {
        if let Ok(mut guard) = CACHE.lock() {
            *guard = Some((exe.to_path_buf(), mtime, size, result.clone()));
        }
    }
    result
}

fn compute_status(cfg: &Config) -> Status {
    let exe = Path::new(&cfg.game_exe);
    let (exists, size) = match exe.metadata() {
        Ok(m) if m.is_file() => (true, Some(m.len())),
        _ => (false, None),
    };
    let (build_tag, build_status) = if exists {
        let (tag, matched, total) = probe_build_coverage(exe);
        let status = if matched == total && total > 0 { "complete".to_string() }
                     else if matched == 0 { format!("unknown 0/{}", total) }
                     else { format!("partial {}/{}", matched, total) };
        (tag, status)
    } else {
        (String::new(), "no exe".to_string())
    };
    let (cache_shaders, cache_pipelines) = vice_cache_counts(cfg.backend_version);
    Status {
        game_exe: cfg.game_exe.clone(),
        game_exists: exists,
        game_size: size,
        game_data_dir: cfg.game_data_dir.clone(),
        game_data_dir_exists: Path::new(&cfg.game_data_dir).is_dir(),
        cache_shaders,
        cache_pipelines,
        fg_mode: cfg.fg_mode.clone(),
        dualsense_mode: if cfg.dualsense_mode.is_empty() { "auto".into() } else { cfg.dualsense_mode.clone() },
        fg_multiplier: cfg.fg_multiplier,
        ray_tracing: cfg.ray_tracing,
        ambient_rt_fallback: cfg.ambient_rt_fallback,
        optimization_mode: cfg.optimization_mode,
        output_resolution: cfg.output_resolution.clone(),
        render_scale: cfg.render_scale,
        ambient: cfg.ambient,
        pipeline_wait: cfg.pipeline_wait.clone(),
        autotune_mode: cfg.autotune_mode.clone(),
        thin_threads: cfg.thin_threads,
        under_threads: cfg.under_threads,
        land_threads: cfg.land_threads,
        map_threads: cfg.map_threads,
        pipeline_workers: cfg.pipeline_workers,
        land_skip: cfg.land_skip,
        pipeline_lowest: cfg.pipeline_lowest,
        card_awake: cfg.card_awake,
        early_textures_ms: cfg.early_textures_ms,
        power_plan_high: cfg.power_plan_high,
        game_mode_off: cfg.game_mode_off,
        auto_patch_safe: cfg.auto_patch_safe,
        bisection_mode: cfg.bisection_mode,
        bisection_attempt: cfg.bisection_attempt,
        dstorage_io: cfg.dstorage_io.clone(),
        dstorage_native: cfg.dstorage_native,
        stability_mode: cfg.stability_mode,
        verbose_diagnostics: cfg.verbose_diagnostics,
        skip_mesh_dispatches: cfg.skip_mesh_dispatches,
        late_wait: cfg.late_wait,
        extra_skip_pipelines: cfg.extra_skip_pipelines.clone(),
        async_submit: cfg.async_submit,
        indirect_rest: cfg.indirect_rest,
        d3d12_adapter: cfg.d3d12_adapter.clone(),
        walls_trace: cfg.walls_trace,
        rtv_format_log: cfg.rtv_format_log,
        cinematic_mode: cfg.cinematic_mode,
        frame_interval_ms: cfg.frame_interval_ms.clone(),
        upscaler: cfg.upscaler.clone(),
        dismissed_banners: cfg.dismissed_banners.clone(),
        hw_pick: (cfg.hw_gpu.clone(), cfg.hw_cpu.clone(), cfg.hw_ram.clone()),
        hw_detected: (detect_gpu_name(), detect_cpu_name(), format!("{} GB", ram_gb())),
        hw_catalogue_gpus: HW_GPUS.iter().map(|g| (g.name.to_string(), g.est_fps)).collect(),
        hw_catalogue_cpus: HW_CPUS.iter().map(|c| c.name.to_string()).collect(),
        hw_catalogue_rams: HW_RAMS.iter().map(|r| r.name.to_string()).collect(),
        streamline_present: streamline_present(),
        sys_check: compute_sys_check(),
        last_session: load_last_session(),
        backend_version: cfg.backend_version,
        backends: BACKENDS.iter().map(|b| (b.0, b.2.to_string())).collect(),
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
            let marker = precache_marker_path(cfg.backend_version).is_file();
            if !marker && cache_shaders > 500 {
                mark_precache_completed(cfg.backend_version);
                true
            } else {
                // Trust marker alone — if it exists, user either ran the cache
                // or clicked "Already pre-cached". Wiping the cache resets it
                // via resetCache which also deletes the marker.
                marker
            }
        },
        game_build_tag: build_tag,
        game_build_status: build_status,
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
        can_launch: exists,
        version: env!("CARGO_PKG_VERSION").into(),
    }
}

// --- launch ---------------------------------------------------------------

/// Frame-generation availability on this machine. Each field holds either a
/// path/location (if usable) or None (if unavailable). The UI greys out
/// options whose field is None.
#[derive(Serialize, Clone, Default)]
struct FgAvailability {
    gpu_vendor: String,            // "NVIDIA", "AMD", "Intel", or "unknown"
    smooth_motion: bool,           // true if NVIDIA GPU (driver-level)
    afmf: bool,                    // true if AMD GPU (driver-level)
    lossless_scaling: Option<String>, // path to LosslessScaling.exe if installed
    magpie: Option<String>,        // path to Magpie.exe if installed
    dlss_fg: Option<String>,       // always None for this title (requires engine support)
}

/// Enumerate frame-generation options the user can actually use. UI calls this
/// via `fgDetect` and shows a dropdown with the available ones enabled.
fn fg_detect() -> FgAvailability {
    let mut a = FgAvailability::default();
    // GPU vendor via WMI-ish shortcut: parse `dxdiag` is heavy; probe env/driver.
    // We use the `wmic path win32_videocontroller get Name` surrogate via a
    // simpler check on files the drivers install.
    let has_nvidia = Path::new(r"C:\Windows\System32\nvapi64.dll").exists();
    let has_amd    = Path::new(r"C:\Windows\System32\atiadlxx.dll").exists()
                  || Path::new(r"C:\Windows\System32\amdihk64.dll").exists();
    let has_intel  = Path::new(r"C:\Windows\System32\igdml64.dll").exists();
    a.gpu_vendor = if has_nvidia { "NVIDIA".into() }
                   else if has_amd { "AMD".into() }
                   else if has_intel { "Intel".into() }
                   else { "unknown".into() };
    a.smooth_motion = has_nvidia;
    a.afmf = has_amd;
    // Lossless Scaling: typically installed by Steam.
    for candidate in [
        r"C:\Program Files (x86)\Steam\steamapps\common\Lossless Scaling\LosslessScaling.exe",
        r"C:\Program Files\Steam\steamapps\common\Lossless Scaling\LosslessScaling.exe",
    ] {
        if Path::new(candidate).is_file() { a.lossless_scaling = Some(candidate.into()); break; }
    }
    // Magpie: common install locations + PATH.
    for candidate in [
        r"C:\Program Files\Magpie\Magpie.exe",
        r"C:\Program Files (x86)\Magpie\Magpie.exe",
    ] {
        if Path::new(candidate).is_file() { a.magpie = Some(candidate.into()); break; }
    }
    // DLSS Frame Generation is not integrable here: the game's render pipeline
    // would need NVIDIA Streamline / DLSS SDK hooks in its own engine code,
    // which we don't own. Always None.
    a.dlss_fg = None;
    a
}

/// Start whatever external helper the user chose. Returns Some(Child) if a
/// companion app was spawned and should be killed on game exit; None if the
/// mode is driver-level or off. shortcut: silently skips if the helper's
/// file is missing; upgrade with a UI toast once we have one.
fn spawn_fg_helper(cfg: &Config) -> Option<std::process::Child> {
    let avail = fg_detect();
    match cfg.fg_mode.as_str() {
        "lossless-scaling" => {
            if let Some(path) = avail.lossless_scaling {
                // LS has no CLI target arg — we launch it and user picks the
                // game window via its tray hotkey. Still worth spawning so the
                // app is ready when the game window appears.
                Command::new(path).spawn().ok()
            } else { None }
        }
        "magpie" => {
            if let Some(path) = avail.magpie {
                // Magpie: launching with no args starts its tray; the user's
                // configured hotkey scales the active window. We could pass
                // --scale-active-window once Magpie exposes it (v0.11+).
                Command::new(path).spawn().ok()
            } else { None }
        }
        // "smooth-motion" and "afmf" are driver-level — nothing to spawn.
        _ => None,
    }
}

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

fn launch_game(cfg: &Config, proxy: EventLoopProxy<UserEvent>) -> std::io::Result<u32> {
    let stage = |msg: &str| {
        let _ = proxy.send_event(UserEvent::RunJs(
            js_call("onLaunchStage", &serde_json::json!({"msg": msg}))));
    };
    // When any diagnostics-feature-gated flag is on (rtv_format_log today;
    // extend this guard when new diag-only flags land), swap the configured
    // Vice.exe for Vice-Diag.exe in the same directory if the installer
    // bundled it. Falls back to Vice.exe (plain release) when the diag
    // binary isn't present so the launch still runs, just without the diag
    // signal. ~5-10% perf tax on the diag path; see §135.
    let need_diag = cfg.rtv_format_log;
    let configured_vice = Path::new(&cfg.vice_exe);
    let vice_buf = if need_diag {
        configured_vice.parent().map(|p| p.join("Vice-Diag.exe"))
            .filter(|p| p.is_file())
            .unwrap_or_else(|| configured_vice.to_path_buf())
    } else {
        configured_vice.to_path_buf()
    };
    let vice = vice_buf.as_path();
    let data = Path::new(&cfg.game_data_dir);
    // Preflight: every file or resource the launch depends on, checked here
    // with a clear reason instead of letting the translator die a few seconds in.
    stage("preflight: translation layer");
    if cfg.vice_exe.is_empty() || !vice.is_file() {
        // Common cause: upgraded from v1.0.0 and the per-backend exes
        // (Vice-V<N>.exe) were never placed. Re-running the installer from
        // the latest GitHub release is the clean fix.
        let expected = if cfg.vice_exe.is_empty() {
            format!("Vice-V{}.exe (next to the launcher)", cfg.backend_version)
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
    // The exe may sit beside the data folder (common CYBERLEEK layout with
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
            let _ = Command::new("powercfg").args(["/setactive", "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c"]).output();
            *POWER_PLAN.lock().unwrap() = None;
            stage("system: High Performance power plan");
        }
        if cfg.game_mode_off {
            // HKCU registry key, no admin. Game Mode often starves translation-layer threads.
            let _ = Command::new("reg").args([
                "add", r"HKCU\Software\Microsoft\GameBar",
                "/v", "AutoGameModeEnabled", "/t", "REG_DWORD", "/d", "0", "/f"
            ]).output();
            *GAME_MODE.lock().unwrap() = None;
            stage("system: Game Mode disabled");
        }
    }

    // Game exe patches for build 1.0.2.1: NOP a crash-trap int3, bypass the
    // title's own hang-detect, and disable a few compute passes the
    // compatibility layer can't finish in a frame. Each patch verifies the
    // expected old bytes before writing, so it's idempotent and safe across
    // relaunches / reinstalls. A .pre-vice.bak backup is created once.
    stage("preflight: game exe patches");
    // Same resolution as the preflight check above: honour the explicit
    // Game executable setting when present, fall back to data/<exe>.
    let game_exe_full = if !cfg.game_exe.is_empty() && Path::new(&cfg.game_exe).is_file() {
        PathBuf::from(&cfg.game_exe)
    } else {
        data.join("game_scarlett_master.exe")
    };
    let auto_patch = cfg.auto_patch_safe;
    if cfg.bisection_mode {
        let attempt = cfg.bisection_attempt;
        match apply_bisection_window(&game_exe_full, attempt) {
            Ok(n) if n > 0 => stage(&format!("bisection attempt {} — applied {} candidate(s)", attempt + 1, n)),
            Ok(_) => stage(&format!("bisection attempt {} — no more candidates (turn bisection off in Settings)", attempt + 1)),
            Err(e) => stage(&format!("bisection: {}", e)),
        }
    }
    match patch_game_exe(&game_exe_full, auto_patch) {
        Ok(rep) => {
            if rep.applied > 0 {
                let total = rep.applied + rep.skipped;
                stage(&format!("applied {}/{} game-exe patch(es)", rep.applied, total));
            }
            if rep.skipped > 0 && rep.applied > 0 {
                stage(&format!(
                    "note: {} patch site(s) not found in this build — launching with reduced coverage, may crash",
                    rep.skipped
                ));
            } else if rep.skipped > 0 && rep.applied == 0 {
                stage("note: no patches matched — different build; auto-patch may still rescue it");
            }
            if rep.auto_applied > 0 {
                stage(&format!(
                    "auto-patch applied {} extra site(s) — review <game>\\game_scarlett_master.exe.pre-vice.auto.json if anything looks wrong",
                    rep.auto_applied
                ));
            }
            if rep.diagnostic_written {
                stage("wrote build-report.json next to the game exe — share on Discord if coverage is low and the build isn't yet in signatures.json");
            }
            if let Some(w) = rep.auto_warning { stage(&format!("auto-patch warning: {}", w)); }
        }
        Err(e) => stage(&format!("warning: could not patch game exe: {}", e)),
    }

    // Stub DLL deployment: the leak package misses two DLLs that the title's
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
    // Spawn FG companion app if the user picked one. Driver-level modes
    // (smooth-motion, afmf) are configured in the GPU driver; we just note
    // them so the user remembers.
    match cfg.fg_mode.as_str() {
        "smooth-motion" => stage("FG: NVIDIA Smooth Motion — ensure it's enabled in NVIDIA App for this exe"),
        "afmf" => stage("FG: AMD Fluid Motion Frames — ensure AFMF is enabled in AMD Adrenalin"),
        "lossless-scaling" => stage("FG: Lossless Scaling helper will start"),
        "magpie" => stage("FG: Magpie helper will start"),
        "dlss" => stage("FG: DLSS Frame Generation requires game-engine support (unavailable for this title) — skipped"),
        _ => {}
    }
    let _fg_helper = spawn_fg_helper(cfg);
    stage("spawning Vice…");
    let mut cmd = Command::new(vice);
    // Vice.exe run --execute <game_exe>: prepare, map, bind, and run the
    // title. Vice's scripts\play.ps1 settings inlined below, for the
    // NVIDIA 4090 preset (we auto-detect vendor; AMD falls back to 7900xtx).
    // Branch arg shape by backend: V1 (the compat backend) takes --execute <game_exe>,
    // V2+ (the compat backend) take --game-dir <folder>. Both share the backend-env-* envs.
    // Non-4K FSR/DLSS presets are the backend's "Series S upscaler" path and
    // only run when the title boots in Series S console mode (see the compat
    // backend's run.rs: "VICTORY_FSR and VICTORY_DLSS require Series S without
    // a 4K profile"). Pass --console series-s whenever that preset is picked.
    let upscaler_non_4k = !cfg.upscaler.is_empty() && !cfg.upscaler.contains("-4k-");
    match backend_entry(cfg.backend_version).3 {
        BackendCli::Execute => {
            cmd.arg("run").arg("--execute").arg(&game_exe);
            if upscaler_non_4k { cmd.arg("--console").arg("series-s"); }
        }
        BackendCli::GameDir => {
            let _ = &game_exe;
            let core_sibling = Path::new(&cfg.vice_exe).with_file_name("ViceCore.exe");
            cmd.arg("run").arg("--game-dir").arg(&cfg.game_data_dir);
            if core_sibling.is_file() {
                cmd.arg("--victory-exe").arg(&core_sibling);
            }
            if upscaler_non_4k { cmd.arg("--console").arg("series-s"); }
        }
    }
    cmd.current_dir(&cfg.game_data_dir)
        .env(bcenv!("GAME_DIR"), &cfg.game_data_dir)
        .env(bcenv!("CACHE_DIR"), backend_cache_dir(cfg.backend_version))
        .env(bcenv!("DATA_DIR"),  vice_data_dir())
        // Hard-disable Discord Rich Presence on every spawn. We don't own a
        // Discord Application for ViceRecompile, so letting the backend fire
        // its own leaks the upstream project name + logo to anyone with
        // Discord open. Zero means off regardless of backend default.
        .env(bcenv!("DISCORD"), "0")
        .env(bcenv!("TEXTURE_NO_WAIT"), "1")
        .env(bcenv!("RELAY"), "2")
        .env(bcenv!("WIDE_BACK"), "1")
        .env(bcenv!("CARD_REHASH_RUNS"), "1")
        .env(bcenv!("JOIN_COPIES"), "1")
        .env(bcenv!("INDIRECT_WINDOW"), "1")
        .env(bcenv!("RELAY_COPY"), "1")
        .env(bcenv!("CARD_STEPS"), "2")
        .env(bcenv!("TITLE_PRIORITIES"), "0")
        .env(bcenv!("SHOW_AFTER"), "1")
        // Performance HUD in the top-left (F3 hides it in-game). Matches
        // upstream play.ps1 default (-NoPanel is the opt-out). Minor cost,
        // but unblocks real-time triage of "scene X is 6 fps" complaints —
        // user can see whether CPU, GPU, or compile is the bottleneck.
        .env(bcenv!("PANEL"), "1")
        .env(bcenv!("AMBIENT"), "0.8")
        // DRED "faults" matches upstream play.ps1's default — richer
        // crash context without the ~5% perf tax of "full". "light" was
        // our prior default and left too little info in post-mortem logs.
        .env(bcenv!("D3D12_DRED"), "faults")
        // Default empty; overridden later from Config.extra_skip_pipelines
        // (user-supplied hashes) or the "ultra" preset's known-bad set.
        .env(bcenv!("SKIP_PIPELINES"), if cfg.extra_skip_pipelines.trim().is_empty() {
            "none".to_string()
        } else {
            cfg.extra_skip_pipelines.trim().to_string()
        })
        // Shared "not -Safe" perf-first envs from upstream play.ps1.
        .env(bcenv!("THIN"), "1")
        .env(bcenv!("JOIN_PARTS"), "8")
        .env(bcenv!("UPLOAD_AHEAD"), "1")
        .env(bcenv!("INDIRECT_BATCH"), "2")
        .env(bcenv!("PLACED_ORDER"), "1")
        // VICE_PLACED_FILL_REDIRECT=1 — upstream play.ps1 non-Safe
        // default. Measured on RTX 5080 (docs/rtx5080-16gb.md): refused
        // submissions / frame dropped from 0.7 to 0.13, frames 1.7 ms
        // shorter. Free perf win, no downside.
        .env(bcenv!("PLACED_FILL_REDIRECT"), "1")
        // Wave64 programs that need wave-wide form to translate for 32-lane NVIDIA cards.
        .env(bcenv!("WAVE_WIDE_ONLY"),
             "6f225b641c5b0708,5dc3b25986622949,369cbe906ea72764,2cc4c197ee29e291")
        // Record every pipeline the title draws with so a subsequent
        // `Vice warm --used` pass can build them ahead of time. Off by
        // default upstream; on here so every Play contributes to the book.
        .env(bcenv!("PIPELINE_BOOK"), "1")
        // Screen-pass compile budget: default 10 s (quality-first). On a weak
        // rig, waiting 10 s for one pipeline tanks the frame rate; dropping to
        // 500 ms makes the layer draw a stand-in for long-compile frames
        // instead of stalling. Trade: brief visual artifacts for consistent fps.
        .env(bcenv!("SCREEN_WAIT_MS"), "500")
        // Pin Vice's hot threads onto the CPU's fast cores (P-cores on
        // Intel 12th-gen+, 3D V-cache CCD on AMD X3D). Default 2; bumping
        // to 4 covers the submit + record + land + under threads, so none
        // of them get demoted to an E-core mid-frame. Pure scheduling win.
        .env(bcenv!("FAST_CORES"), "4");
    if !cfg.dstorage_io.trim().is_empty() {
        cmd.env(bcenv!("DSTORAGE_IO"), cfg.dstorage_io.trim());
    }
    // Opt every launch into the Native DirectStorage backend. On a host
    // with DStorage.dll present, Vice uses the real DirectStorage runtime
    // for file + ZLIB + BCPack reads; on a host without it, Vice silently
    // falls back to the Workers path with one log line. No downside to
    // setting it unconditionally — the fallback is bit-identical.
    cmd.env(bcenv!("DSTORAGE_BACKEND"), if cfg.dstorage_native { "native" } else { "workers" });
    // Stability mode: shrink indirect-draw batches to 1 + disable wave-wide
    // only + simpler card pacing. Reduces per-submit GPU work; helps the
    // "Windows TDRs mid-scene" symptom at ~5-10% frame-rate cost.
    if cfg.async_submit {
        // VICE_ASYNC_SUBMIT=1: command list submissions queued into
        // Vice's own background thread. Caller returns immediately
        // instead of waiting for the submit; the lane drains continually.
        // Removes submit latency from the hot path.
        cmd.env(bcenv!("ASYNC_SUBMIT"), "1");
    }
    if cfg.late_wait {
        // VICE_LATE_WAIT=1: queue submissions don't block on each
        // other — card runs while CPU prepares the next one. Vice docs
        // say a 446 ms frame was 134 ms prepare + 194 ms wait + 78 ms
        // copyback; this flag parallelizes those. Off by default upstream.
        cmd.env(bcenv!("LATE_WAIT"), "1");
    }
    if cfg.indirect_rest {
        // Diagnostic lever: reverts Vice to pre-upstream indirect-draw
        // behaviour so a record that doesn't fit takes the rest of the
        // list's budget. User flips ON to confirm whether outdoor
        // tree/palm/lamp flicker tracks this mechanism (findings.md §4).
        cmd.env(bcenv!("INDIRECT_REST"), "1");
    }
    let adapter = cfg.d3d12_adapter.trim();
    if !adapter.is_empty() {
        // VICE_D3D12_ADAPTER: DXGI index number OR adapter-name
        // substring. Needed on hybrid laptops where Vice's auto pick
        // sometimes lands on the integrated chip and device-loses.
        cmd.env(bcenv!("D3D12_ADAPTER"), adapter);
    }
    if cfg.walls_trace {
        // VICE_WALLS_TRACE=1: world/camera-room read-back diagnostic.
        // Live in release Vice (unlike RTV_FORMAT_LOG / MEMORY_MAP which
        // are diagnostics-feature-gated). Surfaces per-frame read-back
        // values, shader-written buffers merged to title memory, stale
        // host copies — the signal upstream wants when triaging visual
        // bugs rooted in wrong-surface / wrong-format reads.
        cmd.env(bcenv!("WALLS_TRACE"), "1");
    }
    // 16 GB RAM rigs: apply laptop-style memory conservation regardless
    // of GPU tier. The `nvidia-laptop` profile only triggers on ≤6 GB
    // VRAM, but a 16 GB RAM rig with a 10+ GB VRAM NVIDIA card (common
    // mid-range desktop setup) was falling in the crack — it got the
    // nvidia-4070 profile's big card buffers while the title committed
    // ~15-18 GB of private memory, OOM'ing on resource allocation. This
    // set is lifted from play.ps1's laptop profile (docs/laptop-16gb.md):
    // it fixes "world load runs out of free RAM" before it starts. Each
    // of these is a user-override-friendly default (Vice honors explicit
    // Config values first); setting them unconditionally is safe because
    // 16-GB users NEED this and 32+ GB users will never see this branch.
    //
    // Measured impact (the primary test rig, evidence from crashes.log 2026-11-27):
    // 0x8007000E E_OUTOFMEMORY on command-list close + 0x887A0005
    // device-removed + 0x80000003 __fastfail in game image at 5-7 s —
    // all consistent with the title's allocator hitting the Windows
    // paging wall on a 16 GB RAM / 24H2 setup.
    if ram_gb() <= 16 && ram_gb() > 0 {
        let ram_mb = ram_gb() * 1024;
        let ceiling = ram_mb.saturating_sub(11624).max(3072);
        cmd.env(bcenv!("WORKING_SET_MB"), ceiling.to_string())
            .env(bcenv!("INPLACE"), "2")
            .env(bcenv!("WINDOW_KB"), "64")
            .env(bcenv!("WINDOW_TAILS"), "1")
            .env(bcenv!("LEVELS_ON_DEMAND"), "1");
    }
    // VICE_FRAME_INTERVAL_MS: frame interval override (0 = uncapped,
    // 16.667 = 60fps, 33.333 = 30fps, etc.). Empty = use title's default.
    // play.ps1's -FrameIntervalMs exposes this; useful for fps capping +
    // thermal/power headroom on underpowered rigs.
    let frame_int = cfg.frame_interval_ms.trim();
    if !frame_int.is_empty() {
        cmd.env(bcenv!("FRAME_INTERVAL_MS"), frame_int);
    }
    // Upscaler: VICE_DLSS / VICE_FSR (± _4K). Nov 27 upstream:
    // DLSS Quality 4K + 2× FG = 53 fps presented vs 32 reference (+66%).
    let up = cfg.upscaler.trim();
    if !up.is_empty() {
        let (var, preset) = match up {
            "dlss-quality"     => (bcenv!("DLSS"),    "quality"),
            "dlss-balanced"    => (bcenv!("DLSS"),    "balanced"),
            "dlss-performance" => (bcenv!("DLSS"),    "performance"),
            "fsr-quality"      => (bcenv!("FSR"),     "quality"),
            "fsr-balanced"     => (bcenv!("FSR"),     "balanced"),
            "fsr-performance"  => (bcenv!("FSR"),     "performance"),
            "dlss-4k-quality"     => (bcenv!("DLSS_4K"), "quality"),
            "dlss-4k-balanced"    => (bcenv!("DLSS_4K"), "balanced"),
            "dlss-4k-performance" => (bcenv!("DLSS_4K"), "performance"),
            "fsr-4k-quality"      => (bcenv!("FSR_4K"),  "quality"),
            "fsr-4k-balanced"     => (bcenv!("FSR_4K"),  "balanced"),
            "fsr-4k-performance"  => (bcenv!("FSR_4K"),  "performance"),
            _ => ("", ""),
        };
        if !var.is_empty() { cmd.env(var, preset); }
    }
    if cfg.cinematic_mode {
        // Cinematic mode: tolerate up to 29 s pipeline-compile pauses
        // (just under Vice's 30 s watchdog) so cutscenes render the
        // correct shaders instead of stand-ins. Set LAST so it wins over
        // the GPU-profile / bottleneck tier defaults for these two vars.
        cmd.env(bcenv!("SCREEN_WAIT_MS"), "29000");
        cmd.env(bcenv!("PIPELINE_WAIT_MS"), "5000");
        cmd.env(bcenv!("CARD_AWAKE"), "1");
    }
    if cfg.rtv_format_log {
        // VICE_RTV_FORMAT_LOG=1: RTV format mismatch check. Live only
        // in diagnostics builds. When this flag is on the launcher swapped
        // the ship binary for Vice-Diag.exe (see need_diag above) so the
        // env var reaches real code. On a ship where Vice-Diag.exe is
        // absent the swap falls through to plain Vice.exe and the var is
        // a silent no-op — safe by construction.
        cmd.env(bcenv!("RTV_FORMAT_LOG"), "1");
    }
    if cfg.skip_mesh_dispatches {
        // Nuclear lever: skip every mesh-shader dispatch at the GPU
        // submit site. Mesh-shader-rendered geometry (certain characters,
        // props) won't appear, but the flickering + TDR cascade that
        // comes from buggy mesh-shader translation goes away. Vice's own
        // `VICE_MESH_TEST=skip` flag.
        cmd.env(bcenv!("MESH_TEST"), "skip");
    }
    if cfg.verbose_diagnostics {
        // Full DRED captures the GPU command list state when a TDR happens;
        // info-level logs capture per-request behavior. Costs ~5-10% perf.
        cmd.env(bcenv!("D3D12_DRED"), "full")
           .env(bcenv!("LOG_LEVEL"), "info");
    }
    if cfg.stability_mode {
        cmd.env(bcenv!("INDIRECT_BATCH"), "1")
           .env(bcenv!("INDIRECT_WINDOW"), "0")
           .env(bcenv!("WIDE_BACK"), "0")
           .env(bcenv!("CARD_STEPS"), "1")
           .env(bcenv!("JOIN_PARTS"), "4")
           .env(bcenv!("RELAY"), "0");
    }
    // Right-size the DirectStorage staging buffer for the user's RAM.
    // Default in Vice is 256 MiB which is fine for 16 GB rigs; 32 GB+
    // rigs can afford 512 MiB and get smoother open-world streaming
    // (store robbery, highway scenes) because the compressed-source
    // in-flight ceiling doesn't get starved by a big RPF chunk.
    // Right-size the DirectStorage staging buffer for the user's RAM.
    // Three tiers because the "store scene hitches" symptom scales with
    // staging headroom: bigger buffer = fewer small RPF-chunk evictions
    // mid-scene. Pinned memory, so budget relative to total RAM.
    let staging = match ram_gb() {
        0..=15 => "256",
        16..=31 => "384",
        32..=47 => "512",
        _ => "1024",
    };
    cmd.env(bcenv!("DSTORAGE_STAGING_MB"), staging);
    // GPU-specific profile picker. Each preset lifts the tuning from the compat backend's
    // upstream play.ps1 + per-fork community tuning.
    let profile = gpu_profile();
    match profile {
        "nvidia-laptop" => {
            // 6 GB VRAM NVIDIA laptop (3050/3060 Laptop) + 16 GB RAM.
            // play.ps1's -Machine laptop profile (docs/laptop-16gb.md):
            // what makes the world load fit in 16 GB. DStorage direct,
            // in-place title buffers, cut windows + tails + ReBAR-mapped
            // slots, title-local upscaler at 1080p half-scale, LEVELS_ON_
            // DEMAND so unused mip levels never load. 256 MB card buffers
            // leaves VRAM room for the 3 GB BAR window.
            cmd.env(bcenv!("DSTORAGE_IO"), "direct")
               .env(bcenv!("INPLACE"), "2")
               .env(bcenv!("WINDOW_KB"), "64")
               .env(bcenv!("WINDOW_TAILS"), "1")
               .env(bcenv!("WINDOWS_BAR_MB"), "3072")
               .env(bcenv!("CARD_BUFFERS_MB"), "256")
               .env(bcenv!("LEVELS_ON_DEMAND"), "1")
               // 6-core laptop CPU typical → match smaller thread profile.
               .env(bcenv!("MAP_THREADS"), "1");
            let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(6);
            cmd.env(bcenv!("THIN_THREADS"), cores.min(6).to_string())
               .env(bcenv!("UNDER_THREADS"), cores.min(4).to_string())
               .env(bcenv!("LAND_THREADS"), cores.min(3).to_string());
            if cores <= 8 { cmd.env(bcenv!("PIPELINE_WORKERS"), "2"); }
        }
        "nvidia-lite" => {
            // 7-9 GB NVIDIA (4060 8GB, 3060 12GB). Tight memory, modest cores.
            cmd.env(bcenv!("MAP_THREADS"), "1")
               .env(bcenv!("CARD_RESERVE_BUDGETS"), "1")
               .env(bcenv!("CARD_BUFFERS_MB"), "768")
               .env(bcenv!("CARD_WINDOWS_MB"), "512");
            // Dynamic thread counts matching play.ps1's ≤6 core logic.
            let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(6);
            let (thin, under, land) = if cores <= 6 {
                (cores, cores.min(4), cores.min(3))
            } else {
                (6, 4, 3)
            };
            cmd.env(bcenv!("THIN_THREADS"), thin.to_string())
               .env(bcenv!("UNDER_THREADS"), under.to_string())
               .env(bcenv!("LAND_THREADS"), land.to_string());
            if cores <= 8 { cmd.env(bcenv!("PIPELINE_WORKERS"), "2"); }
        }
        "nvidia-4070" => {
            // the compat backend's RTX 4070 + Ryzen 7 7800X3D profile (play.ps1).
            cmd.env(bcenv!("THIN_THREADS"), "8")
               .env(bcenv!("UNDER_THREADS"), "6")
               .env(bcenv!("LAND_THREADS"), "4")
               .env(bcenv!("MAP_THREADS"), "1")
               .env(bcenv!("CARD_RESERVE_BUDGETS"), "1")
               .env(bcenv!("CARD_BUFFERS_MB"), "1536")
               .env(bcenv!("CARD_WINDOWS_MB"), "1024");
            // PIPELINE_WORKERS=3 only on ≤8-core CPUs — bigger rigs need
            // Vice's default (~2/3 of logical cores, up to 16). Capping
            // it at 3 on a 12+ core box starves the compile lane and
            // shows as pipeline-first-sight stalls in cutscenes / room
            // transitions (user report, 2026-11-27).
            if std::thread::available_parallelism().map(|n| n.get()).unwrap_or(16) <= 8 {
                cmd.env(bcenv!("PIPELINE_WORKERS"), "3");
            }
            // Resizable BAR window: play.ps1's 4070tisuper preset (≥15 GB)
            // adds 4 GB of windows in card memory the CPU maps directly,
            // skipping the RAM copy. No-op on cards without ReBAR enabled.
            if vram_mb() / 1024 >= 15 {
                cmd.env(bcenv!("WINDOWS_BAR_MB"), "4096");
            }
        }
        "nvidia-4090" => {
            // the compat backend's RTX 4090 default. Thread counts scale with cores:
            // play.ps1 picks per tier so a 6-core NVIDIA / RTX 4080 rig
            // doesn't trip over the 16-core defaults (over-subscription =
            // contention on the record / update / land threads).
            let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(16);
            let (thin, under, land) = if cores <= 6 {
                (cores, cores.min(4), cores.min(3))
            } else if cores < 16 {
                (cores.min(8), 6, 4)
            } else {
                (12, 8, 6)
            };
            cmd.env(bcenv!("THIN_THREADS"), thin.to_string())
               .env(bcenv!("UNDER_THREADS"), under.to_string())
               .env(bcenv!("LAND_THREADS"), land.to_string())
               .env(bcenv!("MAP_THREADS"), "auto")
               // Big cards get 4 GB of ReBAR-mapped windows (play.ps1's
               // auto-NVIDIA logic adds this on every card the profile covers).
               .env(bcenv!("WINDOWS_BAR_MB"), "4096");
        }
        "amd-7900xtx" => {
            // the compat backend's RX 7900 XTX profile (play.ps1).
            cmd.env(bcenv!("MAP_THREADS"), "1")
               .env(bcenv!("CARD_AWAKE"), "1");
        }
        "intel-arc" => {
            // Intel Arc — no upstream preset; borrow 4070's conservative threads.
            cmd.env(bcenv!("THIN_THREADS"), "6")
               .env(bcenv!("UNDER_THREADS"), "4")
               .env(bcenv!("LAND_THREADS"), "3")
               .env(bcenv!("MAP_THREADS"), "1");
        }
        _ => {}
    }
    stage(&format!("GPU profile: {} ({} GB VRAM, {})",
                   profile, vram_mb() / 1024, gpu_vendor()));
    // Bigger per-frame slice for streaming textures + keep GPU clocks up
    // between submissions. CARD_BUFFERS_MIN_KB=64 matches the compat backend's
    // play.ps1 non-Safe default (after upstream c36971b2): small title
    // buffers get copied into card memory so shader load/store/atomic
    // doesn't cross the bus every tick. findings.md §what-is-next #2.
    cmd.env(bcenv!("EARLY_TEXTURES_MS"), "20")
       .env(bcenv!("CARD_AWAKE"), "1")
       .env(bcenv!("CARD_BUFFERS_MIN_KB"), "64");
    match cfg.dualsense_mode.as_str() {
        "off"  => { cmd.env(bcenv!("DUALSENSE"), "0"); }
        "both" => { cmd.env(bcenv!("DUALSENSE"), "1"); }
        _ => {}  // auto (unset) — Vice's default branches on connected pads
    }
    if cfg.ray_tracing {
        // VICE_BVH_BUILDER=1 turns the game's ray-traced indirect light on;
        // ~33% slower per the compat backend's README, but lit interiors + no black
        // unexplored areas.
        cmd.env(bcenv!("BVH_BUILDER"), "1");
        stage("ray tracing: ON");
        if cfg.ambient_rt_fallback {
            // Stand-in band for the traced indirect light: keeps the
            // diffuse estimate between 0.6× and 1.4× so RT scenes don't
            // collapse to pitch black when the builder's output is thin.
            // the compat backend commit 77137b9; off in Vice by default.
            cmd.env(bcenv!("AMBIENT_RT"), "0.6,1.4");
            stage("RT ambient stand-in: 0.6..1.4");
        }
    }
    // Auto-tune: lean away from the user's weakest subsystem. Optimization
    // mode overrides the detection to the aggressive RAM-starved preset.
    let bottleneck = if cfg.optimization_mode { "ram" } else { hardware_tier() };
    stage(&format!("auto-tune bottleneck: {} ({} GB RAM · {} cores · {} MB VRAM)",
                   bottleneck, ram_gb(),
                   std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0),
                   vram_mb()));
    match bottleneck {
        "ram" => {
            // RAM-starved max-fps preset: lowest output mode the game supports
            // (720p) + 0.5 render scale (titles own upscaler, 480p internal),
            // tiny texture-streaming slice, aggressive stand-in budget,
            // lowest pipeline variant, LAND_SKIP, PIPELINE_WAIT tight.
            // Expect VGA-era softness but max native fps the port can give
            // on a RAM-constrained rig.
            cmd.env(bcenv!("LAND_SKIP"), "1")
               .env(bcenv!("PIPELINE_LOWEST"), "1")
               .env(bcenv!("SCREEN_WAIT_MS"), "150")
               .env(bcenv!("PIPELINE_WAIT_MS"), "150")
               .env(bcenv!("EARLY_TEXTURES_MS"), "6")
               .env(bcenv!("AMBIENT"), "1.2")
               .env(bcenv!("RENDER_SCALE"), "0.5")
               .env(bcenv!("OUTPUT"), "1280x720");
        }
        "cpu" => {
            // CPU-weak: pin fewer but hotter threads to fast cores, drop
            // thread counts so the scheduler doesn't oversubscribe cores.
            cmd.env(bcenv!("FAST_CORES"), "6")
               .env(bcenv!("THIN_THREADS"), "6")
               .env(bcenv!("UNDER_THREADS"), "4")
               .env(bcenv!("LAND_THREADS"), "3")
               .env(bcenv!("SCREEN_WAIT_MS"), "300");
        }
        "gpu" => {
            // GPU-weak: pipeline-lowest, tight screen-wait, render at 540p
            // internal upscaled to output — halves GPU pixel-work per frame.
            cmd.env(bcenv!("PIPELINE_LOWEST"), "1")
               .env(bcenv!("SCREEN_WAIT_MS"), "200")
               .env(bcenv!("LAND_SKIP"), "1")
               .env(bcenv!("RENDER_SCALE"), "0.5");
        }
        _ => {
            // "balanced" — all three components near reference. Give the
            // quality-first defaults breathing room: wider threads, longer
            // wait budgets so compile stutters don't flash stand-ins.
            cmd.env(bcenv!("SCREEN_WAIT_MS"), "10000")
               .env(bcenv!("EARLY_TEXTURES_MS"), "30")
               .env(bcenv!("THIN_THREADS"), "16")
               .env(bcenv!("UNDER_THREADS"), "10")
               .env(bcenv!("LAND_THREADS"), "8");
        }
    }
    // Settings-page overrides: anything the user set explicitly wins over
    // the tier preset. Empty string / zero means "keep what the preset gave".
    if !cfg.output_resolution.is_empty() {
        cmd.env(bcenv!("OUTPUT"), &cfg.output_resolution);
        stage(&format!("override: output {}", cfg.output_resolution));
    }
    // When upscaler is non-4K (Series-S preset path), the backend owns the
    // scale + upscaler settings — passing RENDER_SCALE / UPSCALER / FFX_SCALE
    // alongside is rejected with "the Series S upscaler preset sets the scale".
    if (0.5..=1.0).contains(&cfg.render_scale) && !upscaler_non_4k {
        cmd.env(bcenv!("RENDER_SCALE"), format!("{:.2}", cfg.render_scale));
        stage(&format!("override: render scale {:.2}", cfg.render_scale));
    }
    // Series-S internal render path: resolution-reducing knob some backends read.
    // Fire it whenever the user asked for a smaller-than-default output.
    // SKIPPED when the user picked a 4K-variant upscaler (incompatible) OR when
    // the non-4K upscaler path already runs Series-S console mode implicitly.
    let wants_small = cfg.output_resolution == "1280x720"
        || cfg.output_resolution == "1664x936"
        || (cfg.render_scale > 0.0 && cfg.render_scale < 0.9);
    let upscaler_is_4k = cfg.upscaler.contains("-4k-");
    if wants_small && !upscaler_is_4k && !upscaler_non_4k {
        cmd.env(bcenv!("RENDER_S"), "1");
        stage("override: Series-S internal render path");
    }
    if (0.5..=2.0).contains(&cfg.ambient) {
        cmd.env(bcenv!("AMBIENT"), format!("{:.2}", cfg.ambient));
        stage(&format!("override: ambient {:.2}", cfg.ambient));
    }
    match cfg.pipeline_wait.as_str() {
        "quality"  => { cmd.env(bcenv!("SCREEN_WAIT_MS"), "10000").env(bcenv!("PIPELINE_WAIT_MS"), "500"); }
        "balanced" => { cmd.env(bcenv!("SCREEN_WAIT_MS"), "500").env(bcenv!("PIPELINE_WAIT_MS"), "300"); }
        "perf"     => { cmd.env(bcenv!("SCREEN_WAIT_MS"), "150").env(bcenv!("PIPELINE_WAIT_MS"), "150"); }
        _ => {}
    }
    // Explicit per-flag overrides (Advanced panel).
    if cfg.thin_threads     > 0 { cmd.env(bcenv!("THIN_THREADS"),     cfg.thin_threads.to_string()); }
    if cfg.under_threads    > 0 { cmd.env(bcenv!("UNDER_THREADS"),    cfg.under_threads.to_string()); }
    if cfg.land_threads     > 0 { cmd.env(bcenv!("LAND_THREADS"),     cfg.land_threads.to_string()); }
    if cfg.map_threads      > 0 { cmd.env(bcenv!("MAP_THREADS"),      cfg.map_threads.to_string()); }
    if cfg.pipeline_workers > 0 { cmd.env(bcenv!("PIPELINE_WORKERS"), cfg.pipeline_workers.to_string()); }
    if cfg.land_skip             { cmd.env(bcenv!("LAND_SKIP"), "1"); }
    if cfg.pipeline_lowest       { cmd.env(bcenv!("PIPELINE_LOWEST"), "1"); }
    if cfg.card_awake            { cmd.env(bcenv!("CARD_AWAKE"), "1"); }
    if cfg.early_textures_ms > 0 { cmd.env(bcenv!("EARLY_TEXTURES_MS"), cfg.early_textures_ms.to_string()); }
    // Ultra Performance extras: skip the four impostor pixel shaders flamingo
    // identified on 4090 (+1 fps, flat-black distant patches), and tighter
    // waits beyond what the "perf" preset gives.
    if cfg.autotune_mode == "ultra" {
        cmd.env(bcenv!("SKIP_PIPELINES"),
                "7115e46a79c78f98,59b1ba494f18c894,b8ca32a6899b87fb,659fe9cae59dbd88")
           .env(bcenv!("SCREEN_WAIT_MS"), "50")
           .env(bcenv!("PIPELINE_WAIT_MS"), "50")
           .env(bcenv!("POOL_SMALL"), "0");
    }

    // Pre-cache safety override: when no full pre-cache pass has
    // completed, pipelines compile on first sight and Vice's stand-in
    // frames render as flickering geometry. Bump the per-pipeline wait
    // to 2 s so the title pauses briefly instead of showing garbage.
    // Trade-off is visible but smaller than the flickering it replaces.
    // Only applied when the user hasn't explicitly picked a wait preset.
    if !precache_marker_path(cfg.backend_version).is_file() && cfg.pipeline_wait.is_empty() && cfg.autotune_mode != "ultra" {
        cmd.env(bcenv!("SCREEN_WAIT_MS"), "2000")
           .env(bcenv!("PIPELINE_WAIT_MS"), "1000");
    }

    // Frame-time telemetry: V1 writes VICTORY_BENCH_CSV, V2 writes
    // ANYXBOXX_FPS_CSV. Point both at a session CSV in the cache dir so
    // whichever backend reads its own var produces real frame-interval data.
    // Session-end parses it for avg/1%-low/min stats and surfaces them in
    // Settings → Last session. V3/V4 don't write telemetry — their session
    // panel stays empty but the file is still created harmlessly.
    let bench_csv = bench_csv_path();
    let _ = std::fs::remove_file(&bench_csv);
    if let Some(p) = bench_csv.parent() { let _ = std::fs::create_dir_all(p); }
    cmd.env("VICTORY_BENCH_CSV", &bench_csv);
    cmd.env("ANYXBOXX_FPS_CSV", &bench_csv);
    // Show live FPS in the game window title (V1 VICTORY_FPS=1, V2 ANYXBOXX_FPS=1).
    // Lets a screenshot of the window verify framerate without an overlay app.
    cmd.env("VICTORY_FPS", "1");
    cmd.env("ANYXBOXX_FPS", "1");

    // CREATE_NO_WINDOW (0x08000000) | HIGH_PRIORITY_CLASS (0x00000080): run
    // the compatibility layer headless and give it elevated scheduling priority
    // so background apps + Vice's own compile threads don't fight the title
    // for CPU slices. Pure scheduling tweak — no visual impact.
    #[cfg(windows)] {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000080);
    }
    let marker_ok = precache_marker_path(cfg.backend_version).is_file() && vice_cache_counts(cfg.backend_version).0 > 0;
    log_event(&format!(
        "play: game={} vice={} vice_version={} dstorage_backend={} dstorage_io={} precache_done={} free_ram_gb={} free_disk_gb={} win_build={} stability={} skip_mesh={}",
        &cfg.game_exe, &cfg.vice_exe,
        vice_version(&cfg.vice_exe),
        if cfg.dstorage_native { "native" } else { "workers" },
        &cfg.dstorage_io,
        marker_ok,
        free_ram_gb().map(|v| v.to_string()).unwrap_or_else(|| "?".into()),
        cache_free_gb().map(|v| v.to_string()).unwrap_or_else(|| "?".into()),
        windows_build().map(|v| v.to_string()).unwrap_or_else(|| "?".into()),
        cfg.stability_mode,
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
            let proxy_s = proxy.clone();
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
                    let _ = proxy_s.send_event(UserEvent::RunJs(js_call("onPlayLog", &payload)));
                }
            });
        }
    }
    // Spawn the external log-tail window (PowerShell `Get-Content -Wait`): a
    // native, draggable, resizable OS window that auto-opens on Play and is
    // auto-killed on game exit or Stop.
    #[cfg(windows)] {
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

    // Bisection auto-detect: when bisection mode is on, fire a health-check
    // event at 60s. If the game process is still alive by then, the current
    // candidate window probably didn't crash the title outright. This is one
    // of several possible signals — cheap and reliable for the fast-crash
    // failure mode. The user still decides via Lock / Next Attempt in the UI.
    if cfg.bisection_mode {
        let proxy_h = proxy.clone();
        let attempt = cfg.bisection_attempt;
        let dumps_before = count_recent_dumps();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(60));
            let alive_pid = GAME_PID.load(std::sync::atomic::Ordering::Relaxed);
            let dumps_after = count_recent_dumps();
            let dumps_created = dumps_after.saturating_sub(dumps_before);
            let payload = serde_json::json!({
                "alive": alive_pid == pid,
                "attempt": attempt,
                "seconds": 60,
                "dumps_created": dumps_created,
            });
            let _ = proxy_h.send_event(UserEvent::RunJs(js_call("onBisectHealth", &payload)));
        });
    }

    let proxy2 = proxy.clone();
    std::thread::spawn(move || {
        let wait_result = child.wait();
        GAME_PID.store(0, std::sync::atomic::Ordering::Relaxed);
        // Close the external tail window when the game exits on its own.
        #[cfg(windows)] {
            let tpid = TAIL_PID.swap(0, std::sync::atomic::Ordering::Relaxed);
            if tpid != 0 {
                let _ = Command::new("taskkill").args(["/F", "/T", "/PID", &tpid.to_string()]).output();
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
            let _ = proxy2.send_event(UserEvent::RunJs(js_call("onBenchStats", &stats)));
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
        let _ = proxy2.send_event(UserEvent::RunJs(js_call("onGameExit", &payload)));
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
fn parse_bench_csv(path: &std::path::Path) -> Option<serde_json::Value> {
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
    let mut intervals: Vec<f64> = Vec::new();
    for line in lines {
        let parts: Vec<&str> = line.split(',').collect();
        if parts.len() <= ms_col { continue; }
        if let Ok(ms) = parts[ms_col].trim().parse::<f64>() {
            if ms > 0.0 && ms < 2000.0 { intervals.push(ms); }
        }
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
fn precache_marker_path(version: u32) -> PathBuf {
    PathBuf::from(backend_cache_dir(version)).join("precache_done.marker")
}

fn mark_precache_completed(version: u32) {
    let path = precache_marker_path(version);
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
        // it (CYBERLEEK layout). Honour the explicit Game executable setting too.
        let exe_present = (!cfg.game_exe.is_empty() && Path::new(&cfg.game_exe).is_file())
            || game_dir.join("game_scarlett_master.exe").is_file();
        if !exe_present {
            finish(false, "E_GAME_EXE_MISSING",
                   "game_scarlett_master.exe not found in either the Game executable setting or the Game data folder. Re-check your Settings paths.");
            return;
        }
        // Pre-create the branded cache tree. Vice opens subdirs for append and
        // errors with "cannot find the path" (os error 3) if any are missing.
        let cache_root = PathBuf::from(backend_cache_dir(cfg.backend_version));
        for sub in ["shaders", "pipelines", "images"] {
            if let Err(e) = std::fs::create_dir_all(cache_root.join(sub)) {
                finish(false, "E_CACHE_DIR_UNWRITABLE",
                       &format!("Could not create cache folder {}: {}. Check permissions on %LOCALAPPDATA%.",
                                cache_root.join(sub).display(), e));
                return;
            }
        }

        let cache_dir_s = backend_cache_dir(cfg.backend_version);
        // Shader-scan root: the exe's parent folder when the user set an
        // explicit Game executable path, else the data folder. CYBERLEEK dumps
        // put .rpf archives under a pack/ subfolder but the exe (and often
        // other shader-bearing files) sit in the parent — passing just the
        // data dir would miss every shader living above it and return 0.
        let scan_root = if !cfg.game_exe.is_empty() && Path::new(&cfg.game_exe).is_file() {
            Path::new(&cfg.game_exe).parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| cfg.game_data_dir.clone())
        } else {
            cfg.game_data_dir.clone()
        };
        if matches!(mode, CacheMode::Shaders | CacheMode::All) {
            progress(0, 0, "step 1/3 — translating every shader…", None);
            match run_vice_shaders(vice, &scan_root, &cache_dir_s, cfg.backend_version, &progress, cache_state.clone()) {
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
        match run_vice_pipelines(vice, &cfg.game_data_dir, &cache_dir_s, cfg.backend_version, &progress, cache_state.clone()) {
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
                if matches!(mode, CacheMode::All) { mark_precache_completed(cfg.backend_version); }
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
    version: u32,
    progress: &dyn Fn(u64, u64, &str, Option<u64>),
    cache_state: Arc<Mutex<CacheStatus>>,
) -> Result<u64, (&'static str, String)> {
    use std::io::{BufRead, BufReader};
    #[cfg(windows)] use std::os::windows::process::CommandExt;
    // shortcut: 25963 is this build's shader count, upgrade when the compatibility layer
    // publishes a progress-with-total emitter we can parse instead.
    const SHADERS_TOTAL_HINT: u64 = 25963;
    let mut cmd = Command::new(vice);
    // Backend-specific subcommand: V3 (Neptune) renamed `shaders` to `translate`
    // (with no --pipelines flag = translation only, same effect).
    if version == 3 { cmd.arg("translate").arg(game_dir); }
    else { cmd.arg("shaders").arg(game_dir); }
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
    version: u32,
    progress: &dyn Fn(u64, u64, &str, Option<u64>),
    cache_state: Arc<Mutex<CacheStatus>>,
) -> Result<u64, (&'static str, String)> {
    use std::io::{BufRead, BufReader};
    #[cfg(windows)] use std::os::windows::process::CommandExt;
    let mut cmd = Command::new(vice);
    // V3 (Neptune) warm takes a path (no --used flag); V1/V2 warm --used uses
    // the pipeline-book log from prior play sessions.
    if version == 3 { cmd.arg("warm").arg(game_dir); }
    else { cmd.arg("warm").arg("--used"); }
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

/// Byte patches for the GTA VI Scarlett title. Each entry is identified by
/// a 12-byte prefix + 12-byte suffix that surround the patch target; the
/// patcher finds each site by scanning for the surrounding context, so the
/// same list works across builds as long as the compiler kept the nearby
/// instructions stable. Call-offset bytes inside the gap vary build-to-
/// build and are not part of the identifier.
struct Patch {
    // `name` identifies the patch when adding/removing entries; not used at runtime.
    #[allow(dead_code)]
    name: &'static str,
    prefix: &'static [u8],
    new:    &'static [u8],
    suffix: &'static [u8],
}

const GAME_PATCHES: &[Patch] = &[
    Patch { name: "jae-trap-01",
        prefix: &[0x9c, 0xe2, 0x7b, 0xfe, 0x84, 0xc0, 0x74, 0x06, 0xc5, 0x78, 0x2e, 0xc7],
        new:    &[0x90, 0x90],
        suffix: &[0x48, 0xff, 0xc7, 0x49, 0x39, 0xfe, 0x75, 0xc2, 0x48, 0xff, 0xc3, 0x49],
    },
    Patch { name: "je-trap-02",
        prefix: &[0xbb, 0x1e, 0x00, 0x00, 0x00, 0x49, 0x39, 0xc7, 0x75, 0xd6, 0xff, 0xcd],
        new:    &[0x90, 0x90],
        suffix: &[0x89, 0xeb, 0xeb, 0xcb, 0x31, 0xdb, 0xeb, 0x9c, 0xc5, 0xfa, 0x10, 0x35],
    },
    Patch { name: "je-trap-03",
        prefix: &[0xb8, 0x1e, 0x00, 0x00, 0x00, 0x49, 0x39, 0xcf, 0x75, 0x38, 0xff, 0xcd],
        new:    &[0x90, 0x90],
        suffix: &[0x89, 0xe8, 0xeb, 0x2d, 0xe8, 0xf1, 0x5c, 0xc3, 0x02, 0x89, 0x44, 0x24],
    },
    Patch { name: "hang-call-a",
        prefix: &[0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0x53, 0x48, 0x83, 0xec, 0x20],
        new:    &[0x31, 0xc0, 0x90, 0x90, 0x90],
        suffix: &[0x88, 0x05, 0xc0, 0xfd, 0x53, 0x08, 0x84, 0xc0, 0x0f, 0x84, 0xf3, 0x00],
    },
    Patch { name: "hang-call-b",
        prefix: &[0xfe, 0xff, 0xff, 0xcc, 0xcc, 0xcc, 0x56, 0x53, 0x48, 0x83, 0xec, 0x28],
        new:    &[0x31, 0xc0, 0x90, 0x90, 0x90],
        suffix: &[0x88, 0x05, 0xcf, 0x32, 0x54, 0x08, 0x84, 0xc0, 0x0f, 0x84, 0xc5, 0x00],
    },
    Patch { name: "force-mov-ecx",
        prefix: &[0x14, 0x24, 0x41, 0x89, 0x55, 0x00, 0x4c, 0x89, 0xe2, 0x4d, 0x89, 0xe8],
        new:    &[0xb9, 0x01, 0x00, 0x00, 0x00, 0x90],
        suffix: &[0xe8, 0x7b, 0xad, 0x68, 0x03, 0x41, 0x8b, 0x0c, 0x24, 0x8b, 0x07, 0x45],
    },
    Patch { name: "slow-call-a",
        prefix: &[0x66, 0x41, 0xc7, 0x41, 0x04, 0xff, 0xff, 0xe8, 0x1e, 0x9e, 0x7e, 0x02],
        new:    &[0x0f, 0x1f, 0x44, 0x00, 0x00],
        suffix: &[0x8b, 0x05, 0x3f, 0x5b, 0x83, 0x04, 0x65, 0x48, 0x8b, 0x0c, 0x25, 0x58],
    },
    Patch { name: "je-trap-04",
        prefix: &[0x53, 0x48, 0x83, 0xec, 0x20, 0xe8, 0xa4, 0x74, 0x11, 0xfd, 0x84, 0xc0],
        new:    &[0x90, 0x90],
        suffix: &[0x48, 0x83, 0xc4, 0x20, 0x5b, 0x5f, 0x5e, 0xc3, 0x8b, 0x05, 0xee, 0xd1],
    },
    Patch { name: "slow-call-b",
        prefix: &[0x01, 0x41, 0xb0, 0x01, 0x41, 0xb1, 0x01, 0xe8, 0xe3, 0x4c, 0x25, 0xff],
        new:    &[0x0f, 0x1f, 0x44, 0x00, 0x00],
        suffix: &[0xe8, 0x89, 0xd8, 0x01, 0x02, 0xe8, 0x54, 0x9c, 0x7f, 0xff, 0xe8, 0x9f],
    },
    Patch { name: "redirect-je",
        prefix: &[0xe8, 0x00, 0xd4, 0xd9, 0xfa, 0x83, 0xbf, 0x2c, 0x05, 0x00, 0x00, 0x00],
        new:    &[0x0f, 0x84, 0x32, 0x05, 0x00, 0x00],
        suffix: &[0x48, 0x8b, 0x0d, 0x34, 0xc9, 0x6b, 0x05, 0xe8, 0x07, 0x07, 0x00, 0x00],
    },
    Patch { name: "je-trap-05",
        prefix: &[0xec, 0x28, 0xb2, 0x01, 0xe8, 0x95, 0x92, 0x9c, 0xfa, 0x48, 0x85, 0xc0],
        new:    &[0x90, 0x90],
        suffix: &[0x48, 0x83, 0xc4, 0x28, 0xc3, 0xcc, 0xeb, 0xf8, 0xcc, 0xcc, 0xcc, 0xcc],
    },
    Patch { name: "int3-nop",
        prefix: &[0xb7, 0xac, 0x03, 0x48, 0x89, 0xf1, 0xff, 0x15, 0xc2, 0xf3, 0x31, 0x04],
        new:    &[0x90],
        suffix: &[0x48, 0x8d, 0x0d, 0xca, 0x31, 0x17, 0x05, 0xe8, 0x9d, 0x94, 0x92, 0x02],
    },
    // Second int3 at file offset 0x02218a50 — the one the user's
    // crashes.log (2026-11-27) caught as 0x80000003 "unhandled
    // exception" after 5-7 seconds. Pattern: `call [rax+0x30]` on a
    // vtable method followed by int3, with a complete function epilogue
    // + tail-jmp after. The original assumed the vtable call was
    // NORETURN (RaiseException / abort); our scratch stub returns
    // normally → int3 fires → process dies. NOPing it drops execution
    // into the recovery path that was already compiled in.
    Patch { name: "int3-nop-vtable-return",
        prefix: &[0x48, 0x89, 0xd9, 0x48, 0x89, 0xfa, 0x49, 0x89, 0xf0, 0xff, 0x50, 0x30],
        new:    &[0x90],
        suffix: &[0x4c, 0x89, 0xf1, 0x48, 0x83, 0xc4, 0x28, 0x5b, 0x5f, 0x5e, 0x41, 0x5e],
    },
];

/// Fuzzy variant of `find_patch_site`: tries the full 12-byte context first,
/// then falls back to the last-8-of-prefix + first-8-of-suffix. The reduced
/// form still requires a unique match (prefix+gap+suffix = 16+gap bytes) so
/// collision risk stays low, but catches the common case where a point-
/// release compiler shifted a couple of bytes in the outer context.
fn find_patch_site_fuzzy(data: &[u8], prefix: &[u8], suffix: &[u8], gap: usize) -> Option<usize> {
    if let Some(at) = find_patch_site(data, prefix, suffix, gap) { return Some(at); }
    if prefix.len() >= 8 && suffix.len() >= 8 {
        let p = &prefix[prefix.len() - 8..];
        let s = &suffix[..8];
        return find_patch_site(data, p, s, gap);
    }
    None
}

/// Parse a hex string ("deadbeef") into bytes. Returns None if the input has
/// an odd length or any non-hex character. Used for patches fetched from the
/// live signatures feed; strict parsing means a bad feed falls through to
/// bundled patches instead of corrupting the game exe.
fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 { return None; }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for i in (0..bytes.len()).step_by(2) {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

/// Count .dmp files in `%LOCALAPPDATA%\Temp` as a cheap crash signal.
/// Vice writes Breakpad dumps there, so a count increase during a play
/// attempt is a strong "something went wrong" indicator even when the
/// process limps on. Returns 0 on any error.
fn count_recent_dumps() -> u64 {
    let Ok(local) = std::env::var("LOCALAPPDATA") else { return 0; };
    let dir = Path::new(&local).join("Temp");
    let Ok(rd) = std::fs::read_dir(&dir) else { return 0; };
    let mut n = 0u64;
    for entry in rd.flatten() {
        if let Some(name) = entry.file_name().to_str() {
            if name.to_lowercase().ends_with(".dmp") { n += 1; }
        }
    }
    n
}

/// Scan `data` for exactly one occurrence of `prefix` where `suffix` lands
/// `gap` bytes later. Returns the offset of the gap (where `new` would
/// write). None if zero or multiple matches — ambiguous sites are skipped
/// so we never patch the wrong instruction.
fn find_patch_site(data: &[u8], prefix: &[u8], suffix: &[u8], gap: usize) -> Option<usize> {
    let span = prefix.len() + gap + suffix.len();
    if data.len() < span { return None; }
    let mut hit: Option<usize> = None;
    let limit = data.len() - span;
    let mut i = 0;
    while i <= limit {
        if &data[i..i + prefix.len()] == prefix {
            let suf_off = i + prefix.len() + gap;
            if &data[suf_off..suf_off + suffix.len()] == suffix {
                if hit.is_some() { return None; }   // collision — bail
                hit = Some(i + prefix.len());
            }
        }
        i += 1;
    }
    hit
}

/// Apply a sliding window of trap-jump candidates to the exe for bisection
/// tuning. Reverts from `.pre-vice.bak` first so each attempt starts clean.
/// Returns how many sites were NOPped. Returns 0 (no-op) if no backup
/// exists yet or the PE can't be parsed.
fn apply_bisection_window(exe: &Path, attempt: u32) -> Result<u32, String> {
    use std::io::Write;
    let backup = exe.with_extension("exe.pre-vice.bak");
    if !backup.exists() { return Ok(0); }
    std::fs::copy(&backup, exe)
        .map_err(|e| format!("could not restore from backup: {}", e))?;
    let mut data = std::fs::read(exe)
        .map_err(|e| format!("could not read exe: {}", e))?;
    let Some(text) = pe_text_range(&data) else { return Ok(0); };
    let traps = find_trap_pages(&data, text, TRAP_PAGE_MIN);
    let candidates = scan_cjmp_to_traps(&data, text, &traps);
    const WIN: usize = 5;
    let start = (attempt as usize) * WIN;
    let end = (start + WIN).min(candidates.len());
    if start >= candidates.len() { return Ok(0); }
    for (off, len) in &candidates[start..end] {
        for b in data[*off..*off + *len].iter_mut() { *b = 0x90; }
    }
    let mut f = std::fs::OpenOptions::new().write(true).truncate(true).open(exe)
        .map_err(|e| format!("could not open exe for write: {}", e))?;
    f.write_all(&data).map_err(|e| format!("write: {}", e))?;
    f.flush().map_err(|e| format!("flush: {}", e))?;
    Ok((end - start) as u32)
}

/// Safety ceiling on auto-patcher writes. Above this we assume the heuristic
/// found far too many sites (likely matching legitimate asserts in the game
/// code) and refuse to write any. The bundled 1.0.2.1 patches cover 5
/// conditional-jump sites; a sensible new build should land in that range.
const AUTO_PATCH_CEILING: usize = 20;

/// Minimum consecutive 0xcc bytes to count as a trap page. Short runs (1-15)
/// are MSVC function-alignment padding; a trap page is usually a whole 16-
/// to 64-byte slab between functions used as the landing site for abort-
/// style conditional branches.
const TRAP_PAGE_MIN: usize = 16;

/// Parse the PE section table to find the file-offset range of the .text
/// section (the only one safe to scan for code bytes). Returns None if the
/// header is malformed or .text is absent.
fn pe_text_range(data: &[u8]) -> Option<(usize, usize)> {
    let e_lfanew = u32::from_le_bytes(data.get(0x3c..0x40)?.try_into().ok()?) as usize;
    if data.get(e_lfanew..e_lfanew + 4)? != b"PE\0\0" { return None; }
    let num_sec = u16::from_le_bytes(data.get(e_lfanew + 6..e_lfanew + 8)?.try_into().ok()?) as usize;
    let opt_size = u16::from_le_bytes(data.get(e_lfanew + 20..e_lfanew + 22)?.try_into().ok()?) as usize;
    let sec_off = e_lfanew + 24 + opt_size;
    for i in 0..num_sec {
        let o = sec_off + i * 40;
        let name = data.get(o..o + 8)?;
        if &name[..5] == b".text" {
            let vsize = u32::from_le_bytes(data.get(o + 8..o + 12)?.try_into().ok()?) as usize;
            let rsize = u32::from_le_bytes(data.get(o + 16..o + 20)?.try_into().ok()?) as usize;
            let raddr = u32::from_le_bytes(data.get(o + 20..o + 24)?.try_into().ok()?) as usize;
            let sz = rsize.min(vsize);
            if raddr + sz <= data.len() {
                return Some((raddr, raddr + sz));
            }
        }
    }
    None
}

/// Find every run of `min_len` or more consecutive `0xcc` bytes inside the
/// given file range. Returns half-open ranges [start, end).
fn find_trap_pages(data: &[u8], range: (usize, usize), min_len: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let (start, end) = range;
    let mut i = start;
    while i < end {
        if data[i] == 0xcc {
            let s = i;
            while i < end && data[i] == 0xcc { i += 1; }
            if i - s >= min_len { out.push((s, i)); }
        } else {
            i += 1;
        }
    }
    out
}

fn in_any(ranges: &[(usize, usize)], pos: usize) -> bool {
    ranges.iter().any(|(s, e)| pos >= *s && pos < *e)
}

/// Find conditional-jump instructions in .text whose computed target lands
/// inside a known trap page. Returns (offset, instruction_length) pairs.
/// Covers:
///   * short conditional: 0x70..=0x7f + rel8 (2 bytes)
///   * near conditional:  0x0f (0x80..=0x8f) + rel32 (6 bytes)
/// Does NOT cover unconditional `jmp`/`call` — those are almost always
/// legitimate control flow, not trap guards.
fn scan_cjmp_to_traps(data: &[u8], range: (usize, usize), traps: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let (start, end) = range;
    let mut i = start;
    while i < end {
        let op = data[i];
        if (0x70..=0x7f).contains(&op) && i + 2 <= end {
            let rel = data[i + 1] as i8 as isize;
            let tgt = (i as isize) + 2 + rel;
            if tgt >= 0 && in_any(traps, tgt as usize) {
                out.push((i, 2));
            }
            i += 2;
            continue;
        }
        if op == 0x0f && i + 6 <= end {
            let op2 = data[i + 1];
            if (0x80..=0x8f).contains(&op2) {
                let rel = i32::from_le_bytes(data[i + 2..i + 6].try_into().unwrap()) as isize;
                let tgt = (i as isize) + 6 + rel;
                if tgt >= 0 && in_any(traps, tgt as usize) {
                    out.push((i, 6));
                }
                i += 6;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Result of a patch run — signatures that landed plus auto-mode details.
#[derive(Default)]
struct PatchReport {
    applied: u32,
    skipped: u32,
    auto_applied: u32,
    auto_warning: Option<String>,
    diagnostic_written: bool,
}

/// Read the PE TimeDateStamp — a build-identifying u32. Used in the build
/// diagnostic so a reverser can tell builds apart at a glance.
fn pe_timestamp(data: &[u8]) -> Option<u32> {
    let e_lfanew = u32::from_le_bytes(data.get(0x3c..0x40)?.try_into().ok()?) as usize;
    if data.get(e_lfanew..e_lfanew + 4)? != b"PE\0\0" { return None; }
    Some(u32::from_le_bytes(data.get(e_lfanew + 8..e_lfanew + 12)?.try_into().ok()?))
}

/// Write a JSON diagnostic file next to the game exe with everything a
/// reverser needs to add signatures for this build: PE identifiers, which
/// bundled signatures matched vs missed, trap-page stats, and a sample of
/// candidate conditional-jump-to-trap sites with 12-byte context each.
/// Strictly a read + write-a-sidecar operation — never touches the game exe.
fn write_build_diagnostic(
    exe: &Path,
    data: &[u8],
    matched_names: &[&str],
    missed_names: &[&str],
    traps: &[(usize, usize)],
    candidates: &[(usize, usize)],
) -> std::io::Result<()> {
    let hex = |slice: &[u8]| slice.iter().map(|b| format!("{:02x}", b)).collect::<String>();
    let sample: Vec<_> = candidates.iter().take(40).map(|(off, len)| {
        let pre_s = off.saturating_sub(12);
        let suf_e = (*off + *len + 12).min(data.len());
        serde_json::json!({
            "offset": off,
            "length": len,
            "prefix": hex(&data[pre_s..*off]),
            "bytes":  hex(&data[*off..*off + *len]),
            "suffix": hex(&data[*off + *len..suf_e]),
        })
    }).collect();
    let report = serde_json::json!({
        "schema": 1,
        "note": "Share this file on the ViceRecompile Discord if your build isn't covered. Each candidate is a conditional jump landing in a trap page; the real patches live in a subset of these. A reverser can add covering entries to signatures.json in minutes using this report.",
        "exe_size": data.len(),
        "pe_timestamp": pe_timestamp(data),
        "signatures_matched": matched_names,
        "signatures_missed":  missed_names,
        "trap_pages": traps.len(),
        "cjmp_to_trap_candidates": candidates.len(),
        "sample_candidates": sample,
    });
    std::fs::write(
        exe.with_extension("exe.build-report.json"),
        serde_json::to_vec_pretty(&report).unwrap_or_default(),
    )
}

/// Backup the exe (once) then apply every GAME_PATCHES entry whose
/// surrounding context is still intact. Already-patched sites, unmatched
/// sites, and ambiguous (multi-hit) sites are silently skipped. Also runs
/// the safe-mode auto-patcher when `auto_patch` is true; see
/// AUTO_PATCH_CEILING and the sidecar log below for safety rails.
fn patch_game_exe(exe: &Path, auto_patch: bool) -> Result<PatchReport, String> {
    use std::io::Write;
    if !exe.is_file() {
        return Err(format!("game exe not found: {}", exe.display()));
    }
    let backup = exe.with_extension("exe.pre-vice.bak");
    if !backup.exists() {
        std::fs::copy(exe, &backup)
            .map_err(|e| format!("could not create backup {}: {}", backup.display(), e))?;
    }
    let mut data = std::fs::read(exe)
        .map_err(|e| format!("could not read exe for patching: {}", e))?;
    let mut rep = PatchReport::default();
    let mut dirty = false;
    // Bundled signatures first, then whatever the live feed added. Duplicates
    // on the same site are handled by the already-patched check below.
    let mut signature_sites: Vec<usize> = Vec::new();
    let mut matched_names: Vec<&str> = Vec::new();
    let mut missed_names: Vec<&str> = Vec::new();
    for p in GAME_PATCHES {
        let Some(at) = find_patch_site_fuzzy(&data, p.prefix, p.suffix, p.new.len()) else {
            rep.skipped += 1;
            missed_names.push(p.name);
            continue;
        };
        matched_names.push(p.name);
        signature_sites.push(at);
        if &data[at..at + p.new.len()] == p.new { continue; }   // already patched
        data[at..at + p.new.len()].copy_from_slice(p.new);
        rep.applied += 1;
        dirty = true;
    }
    // Fetched signatures: no name tracking (JSON may or may not carry names),
    // treat them as a bonus pool on top of the bundled set.
    if let Some(fetched) = FETCHED_PATCHES.get() {
        for (prefix, new, suffix) in fetched.iter().map(|(a, b, c)| (a.as_slice(), b.as_slice(), c.as_slice())) {
            let Some(at) = find_patch_site_fuzzy(&data, prefix, suffix, new.len()) else { continue };
            signature_sites.push(at);
            if &data[at..at + new.len()] == new { continue; }
            data[at..at + new.len()].copy_from_slice(new);
            rep.applied += 1;
            dirty = true;
        }
    }

    // Build-report diagnostic: whenever any bundled signature missed, write
    // a JSON sidecar with everything a reverser needs to add a signatures.json
    // entry for this build. Strictly a read + sidecar-write, never touches
    // the game exe. Reused by the auto-patch block below to avoid re-scanning.
    let text_range = pe_text_range(&data);
    let traps = text_range
        .map(|r| find_trap_pages(&data, r, TRAP_PAGE_MIN))
        .unwrap_or_default();
    let candidates = text_range
        .map(|r| scan_cjmp_to_traps(&data, r, &traps))
        .unwrap_or_default();
    if !missed_names.is_empty() {
        if write_build_diagnostic(exe, &data, &matched_names, &missed_names, &traps, &candidates).is_ok() {
            rep.diagnostic_written = true;
        }
    }

    // Safe-mode auto-patch: detect conditional branches to trap pages and
    // NOP them. Multiple hard safety rails make this refuse to write rather
    // than risk the exe. Only runs when the user explicitly opts in.
    let mut auto_sites: Vec<(usize, usize)> = Vec::new();
    if auto_patch {
        if text_range.is_some() {
            // Rail 1: never touch a byte any signature already handles.
            let signature_covered = |pos: usize, len: usize| -> bool {
                signature_sites.iter().any(|s| {
                    // overlap check
                    pos < *s + 6 && *s < pos + len
                })
            };
            for (off, len) in candidates {
                if signature_covered(off, len) { continue; }
                // Rail 2: re-read current bytes — if already NOPs, nothing to do.
                if data[off..off + len].iter().all(|b| *b == 0x90) { continue; }
                auto_sites.push((off, len));
            }
            // Rail 3: ceiling — above this the heuristic almost certainly
            // bit legitimate asserts, so refuse the whole auto-run.
            if auto_sites.len() > AUTO_PATCH_CEILING {
                rep.auto_warning = Some(format!(
                    "auto-patch found {} candidates (ceiling {}); refusing — this build needs a human-curated signatures.json entry",
                    auto_sites.len(), AUTO_PATCH_CEILING
                ));
                auto_sites.clear();
            }
            // Rail 4: write a sidecar log BEFORE the writes so the user can
            // review every site after launch, even if the game then crashes.
            if !auto_sites.is_empty() {
                let log_path = exe.with_extension("exe.pre-vice.auto.json");
                let mut entries = Vec::with_capacity(auto_sites.len());
                for (off, len) in &auto_sites {
                    let pre_s = off.saturating_sub(12);
                    let suf_e = (*off + *len + 12).min(data.len());
                    entries.push(serde_json::json!({
                        "offset": off,
                        "length": len,
                        "prefix": data[pre_s..*off].iter().map(|b| format!("{:02x}", b)).collect::<String>(),
                        "old": data[*off..*off + *len].iter().map(|b| format!("{:02x}", b)).collect::<String>(),
                        "suffix": data[*off + *len..suf_e].iter().map(|b| format!("{:02x}", b)).collect::<String>(),
                    }));
                }
                let log = serde_json::json!({
                    "schema": 1,
                    "note": "Safe-mode auto-patcher applied these sites. Each entry replaces the old bytes with NOPs of the same length.",
                    "ceiling": AUTO_PATCH_CEILING,
                    "sites": entries,
                });
                let _ = std::fs::write(&log_path, serde_json::to_vec_pretty(&log).unwrap_or_default());
                // Finally: write the NOPs.
                for (off, len) in &auto_sites {
                    for b in data[*off..*off + *len].iter_mut() { *b = 0x90; }
                }
                rep.auto_applied = auto_sites.len() as u32;
                dirty = true;
            }
        }
    }

    if dirty {
        let mut f = std::fs::OpenOptions::new().write(true).truncate(true).open(exe)
            .map_err(|e| format!("could not open exe for write: {}", e))?;
        f.write_all(&data).map_err(|e| format!("write: {}", e))?;
        f.flush().map_err(|e| format!("flush: {}", e))?;
    }
    Ok(rep)
}

#[cfg(test)]
mod patch_tests {
    use super::*;
    // Self-check: a single known patch landing in a hand-crafted buffer
    // with its real prefix/suffix verifies find_patch_site + uniqueness.
    #[test]
    fn finds_single_site_and_rejects_collisions() {
        let p = &GAME_PATCHES[0];
        let mut buf = vec![0u8; 1024];
        let at = 400usize;
        buf[at - p.prefix.len()..at].copy_from_slice(p.prefix);
        buf[at + p.new.len()..at + p.new.len() + p.suffix.len()].copy_from_slice(p.suffix);
        assert_eq!(find_patch_site(&buf, p.prefix, p.suffix, p.new.len()), Some(at));
        // Plant a second identical context — ambiguity must return None.
        let at2 = 800usize;
        buf[at2 - p.prefix.len()..at2].copy_from_slice(p.prefix);
        buf[at2 + p.new.len()..at2 + p.new.len() + p.suffix.len()].copy_from_slice(p.suffix);
        assert_eq!(find_patch_site(&buf, p.prefix, p.suffix, p.new.len()), None);
    }

    #[test]
    fn trap_pages_require_min_length() {
        let mut b = vec![0x00; 100];
        // Short run (15) ignored, long run (20) kept.
        for i in 10..25 { b[i] = 0xcc; }
        for i in 40..60 { b[i] = 0xcc; }
        let pages = find_trap_pages(&b, (0, b.len()), 16);
        assert_eq!(pages, vec![(40, 60)]);
    }

    #[test]
    fn cjmp_scanner_finds_short_and_near_conditionals() {
        let mut b = vec![0x00; 200];
        // Trap page at 150..180
        for i in 150..180 { b[i] = 0xcc; }
        // Short conditional at 10: 74 05 jumps to 17 (not trap)
        b[10] = 0x74; b[11] = 0x05;
        // Short conditional at 20: 74 7f jumps to 22+127=149 (not in trap, 149<150)
        b[20] = 0x74; b[21] = 0x7f;
        // Short conditional at 30: 74 7f -> 30+2+127=159 (in trap)
        b[30] = 0x74; b[31] = 0x7f;
        // Near conditional at 50: 0f 84 + rel32 -> 50+6+100=156 (in trap)
        b[50] = 0x0f; b[51] = 0x84;
        b[52..56].copy_from_slice(&(100i32).to_le_bytes());
        let traps = find_trap_pages(&b, (0, b.len()), 16);
        let hits = scan_cjmp_to_traps(&b, (0, b.len()), &traps);
        assert_eq!(hits, vec![(30, 2), (50, 6)]);
    }

    #[test]
    fn fuzzy_falls_back_to_reduced_context() {
        // Full 12-byte prefix won't match (one byte off) but reduced 8-byte
        // tail will — simulating a point-release compiler shift in the
        // outer context while the inner 8 bytes nearest the patch stayed
        // stable. The fuzzy variant must still return exactly one site.
        let p = &GAME_PATCHES[0];
        let mut buf = vec![0u8; 2048];
        let at = 1000usize;
        // Plant the 8-byte tail of prefix + gap + 8-byte head of suffix.
        buf[at - 8..at].copy_from_slice(&p.prefix[p.prefix.len() - 8..]);
        buf[at + p.new.len()..at + p.new.len() + 8].copy_from_slice(&p.suffix[..8]);
        // Full-context lookup misses (no 12-byte prefix match).
        assert_eq!(find_patch_site(&buf, p.prefix, p.suffix, p.new.len()), None);
        // Fuzzy fallback finds it via the 8-byte reduced context.
        assert_eq!(find_patch_site_fuzzy(&buf, p.prefix, p.suffix, p.new.len()), Some(at));
    }

    #[test]
    fn hex_decode_round_trip() {
        assert_eq!(hex_decode("9090").unwrap(), vec![0x90, 0x90]);
        assert_eq!(hex_decode("0f1f4400").unwrap(), vec![0x0f, 0x1f, 0x44, 0x00]);
        assert!(hex_decode("abc").is_none());    // odd length
        assert!(hex_decode("zz").is_none());     // non-hex
        assert_eq!(hex_decode("").unwrap(), Vec::<u8>::new());
    }
}

/// Count the pre-cache files on disk — the true source of "is it cached?".
/// `shaders/` and `pipelines/` are the two layers the UI surfaces. Cached
/// for 5 seconds to shave redundant dir walks during the 15 s auto-refresh.
/// Call [`invalidate_cache_counts`] after any filesystem write (pre-cache
/// run or reset) so the UI reflects it immediately.
fn vice_cache_counts(version: u32) -> (u64, u64) {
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
        if let Some((v, t, counts)) = *cache {
            if v == version && t.elapsed() < TTL { return counts; }
        }
    }
    let base = PathBuf::from(backend_cache_dir(version));
    let fresh = (count(&base.join("shaders")), count(&base.join("pipelines")));
    if let Ok(mut cache) = CACHE_COUNTS.lock() {
        *cache = Some((version, std::time::Instant::now(), fresh));
    }
    fresh
}

static CACHE_COUNTS: std::sync::Mutex<Option<(u32, std::time::Instant, (u64, u64))>> =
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

/// Per-backend cache subfolder. Each Vice-V<N> backend translates shaders
/// differently and must not share cache files with the others.
fn backend_cache_dir(version: u32) -> String {
    PathBuf::from(vice_cache_dir()).join(format!("V{}", version)).to_string_lossy().into_owned()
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

/// Try common locations where the installer places Vice.exe. Falls back to
/// an empty string if nothing's found — Settings lets the user point at a
/// custom build.
fn find_bundled_vice() -> String {
    backend_exe(2)
}

/// User-visible backend list, in chronological order (oldest first). Each
/// entry: version number, install-dir filename, display label, CLI shape.
/// Add a new tuple when a new backend is introduced.
const BACKENDS: &[(u32, &str, &str, BackendCli)] = &[
    (1, "Vice-V1.exe", "V1 — Compat backend (legacy)",       BackendCli::Execute),
    (2, "Vice-V2.exe", "V2 — Compat backend (default)",      BackendCli::GameDir),
    (3, "Vice-V3.exe", "V3 — Compat backend (alt A)",        BackendCli::Execute),
    (4, "Vice-V4.exe", "V4 — Compat backend (RTX / DLSS-FG)", BackendCli::GameDir),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum BackendCli { Execute, GameDir }

fn backend_entry(version: u32) -> &'static (u32, &'static str, &'static str, BackendCli) {
    BACKENDS.iter().find(|b| b.0 == version).unwrap_or(&BACKENDS[BACKENDS.len() - 1])
}

fn backend_exe(version: u32) -> String {
    let entry = backend_entry(version);
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            // Preferred: requested version's own exe.
            let p = dir.join(entry.1);
            if p.is_file() { return p.to_string_lossy().into_owned(); }
            // Any other Vice-V<N>.exe present (upgrade race, user asked for
            // V3 but only V2 landed). Prefer higher numbers = newer backends.
            for b in BACKENDS.iter().rev() {
                let alt = dir.join(b.1);
                if alt.is_file() { return alt.to_string_lossy().into_owned(); }
            }
            // Last-resort: pre-v1.0.1 single Vice.exe layout.
            let legacy = dir.join("Vice.exe");
            if legacy.is_file() { return legacy.to_string_lossy().into_owned(); }
        }
    }
    String::new()
}

fn main() -> wry::Result<()> {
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
        let _ = Command::new("taskkill").args(["/F", "/IM", "xcl.exe"]).output();
        let _ = Command::new("taskkill").args(["/F", "/IM", "Vice.exe"]).output();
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
            let _ = launch_game(&cfg, proxy2);
        });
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
                "status" => {
                    let s = compute_status(&ipc_cfg.lock().unwrap());
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onStatus", &s)));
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
                        let precache_missing = !precache_marker_path(cfg.backend_version).is_file();
                        let result = launch_game(&cfg, proxy_l.clone());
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
                        let _ = Command::new("taskkill").args(["/F", "/PID", &pid.to_string()]).output();
                    }
                }
                "stopGame" => {
                    // Kill the running game process. Job Object cascade catches
                    // any children Vice spawned. Config/caches untouched.
                    STOP_FLAG.store(true, std::sync::atomic::Ordering::Relaxed);
                    let pid = GAME_PID.load(std::sync::atomic::Ordering::Relaxed);
                    #[cfg(windows)] if pid != 0 {
                        let _ = Command::new("taskkill").args(["/F", "/T", "/PID", &pid.to_string()]).output();
                    }
                    #[cfg(windows)] {
                        let tpid = TAIL_PID.swap(0, std::sync::atomic::Ordering::Relaxed);
                        if tpid != 0 {
                            let _ = Command::new("taskkill").args(["/F", "/T", "/PID", &tpid.to_string()]).output();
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
                                let ok = Command::new("curl").args([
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
                            { let _ = Command::new("cmd").args(["/C", "start", "", url]).spawn(); }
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
                        let _ = Command::new("cmd").args(["/C", "start", "", uri]).spawn();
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
                "autoTune" => {
                    // Writes an explicit preset into every tunable field based
                    // on the user's bias (quality / balanced / performance)
                    // combined with detected hardware bottleneck.
                    let b = hardware_tier();
                    {
                        let mut cfg = ipc_cfg.lock().unwrap();
                        let mode = if cfg.autotune_mode.is_empty() { "balanced" } else { cfg.autotune_mode.as_str() };
                        match mode {
                            "ultra" => {
                                // "Ultra Performance" = the Ultra smooth preset
                                // plus aggressive visual cuts. Pulls every knob
                                // added §140-§150: cinematic off, async+late
                                // submit, native DStorage, walls_trace + rtv
                                // detectors off. Every setting the user would
                                // otherwise have to touch is covered here.
                                cfg.optimization_mode = true;
                                cfg.ray_tracing       = false;
                                cfg.ambient_rt_fallback = false;
                                cfg.output_resolution = "1280x720".into();
                                cfg.render_scale      = 0.5;
                                cfg.ambient           = 1.4;
                                cfg.pipeline_wait     = "perf".into();
                                cfg.land_skip         = true;
                                cfg.pipeline_lowest   = true;
                                cfg.card_awake        = true;
                                cfg.early_textures_ms = 3;
                                cfg.thin_threads = 0; cfg.under_threads = 0;
                                cfg.land_threads = 0; cfg.map_threads = 0;
                                cfg.pipeline_workers = 0;
                                // §140-§150 knobs: smoothness stack on, diag off.
                                cfg.cinematic_mode = false;
                                cfg.async_submit = true;
                                cfg.late_wait = true;
                                cfg.stability_mode = false;
                                cfg.skip_mesh_dispatches = false;
                                cfg.indirect_rest = false;
                                cfg.verbose_diagnostics = false;
                                cfg.walls_trace = false;
                                cfg.rtv_format_log = false;
                                cfg.dstorage_native = true;
                                cfg.dstorage_io = "direct".into();
                            }
                            "performance" => {
                                // "Performance": Ultra smooth without the
                                // nuclear visual cuts (keeps 1280x720 + half
                                // scale but lets strong CPUs stay wide).
                                cfg.optimization_mode = true;
                                cfg.ray_tracing       = false;
                                cfg.ambient_rt_fallback = false;
                                cfg.output_resolution = "1280x720".into();
                                cfg.render_scale      = 0.5;
                                cfg.ambient           = 1.3;
                                cfg.pipeline_wait     = "perf".into();
                                cfg.land_skip         = true;
                                cfg.pipeline_lowest   = true;
                                cfg.card_awake        = true;
                                cfg.early_textures_ms = 6;
                                cfg.thin_threads = 0; cfg.under_threads = 0;
                                cfg.land_threads = 0; cfg.map_threads = 0;
                                cfg.pipeline_workers = 0;
                                cfg.cinematic_mode = false;
                                cfg.async_submit = true;
                                cfg.late_wait = true;
                                cfg.stability_mode = false;
                                cfg.skip_mesh_dispatches = false;
                                cfg.indirect_rest = false;
                                cfg.verbose_diagnostics = false;
                                cfg.walls_trace = false;
                                cfg.rtv_format_log = false;
                                cfg.dstorage_native = true;
                                cfg.dstorage_io = "direct".into();
                            }
                            "quality" => {
                                // Quality: prefer visual fidelity. Long wait
                                // budgets for correct shaders (Cinematic-adjacent).
                                cfg.optimization_mode = false;
                                cfg.ray_tracing       = b == "balanced";
                                cfg.ambient_rt_fallback = b == "balanced"; // if RT on, enable stand-in band
                                cfg.output_resolution = "1920x1080".into();
                                cfg.render_scale      = 1.0;
                                cfg.ambient           = 0.8;
                                cfg.pipeline_wait     = "quality".into();
                                cfg.land_skip         = false;
                                cfg.pipeline_lowest   = false;
                                cfg.card_awake        = true;
                                cfg.early_textures_ms = 20;
                                cfg.thin_threads = 0; cfg.under_threads = 0;
                                cfg.land_threads = 0; cfg.map_threads = 0;
                                cfg.pipeline_workers = 0;
                                cfg.cinematic_mode = false;
                                cfg.async_submit = true;
                                cfg.late_wait = false;
                                cfg.stability_mode = false;
                                cfg.skip_mesh_dispatches = false;
                                cfg.indirect_rest = false;
                                cfg.verbose_diagnostics = false;
                                cfg.walls_trace = false;
                                cfg.rtv_format_log = false;
                                cfg.dstorage_native = true;
                                cfg.dstorage_io = "direct".into();
                            }
                            _ => { // balanced
                                cfg.optimization_mode = b == "ram";
                                cfg.ray_tracing       = false;
                                cfg.ambient_rt_fallback = false;
                                cfg.output_resolution = String::new();
                                cfg.render_scale      = 0.0;
                                cfg.ambient           = 0.0;
                                cfg.pipeline_wait     = "balanced".into();
                                cfg.land_skip         = false;
                                cfg.pipeline_lowest   = false;
                                cfg.card_awake        = true;
                                cfg.early_textures_ms = 0;
                                cfg.thin_threads = 0; cfg.under_threads = 0;
                                cfg.land_threads = 0; cfg.map_threads = 0;
                                cfg.pipeline_workers = 0;
                                cfg.cinematic_mode = false;
                                cfg.async_submit = true;
                                cfg.late_wait = false;
                                cfg.stability_mode = false;
                                cfg.skip_mesh_dispatches = false;
                                cfg.indirect_rest = false;
                                cfg.verbose_diagnostics = false;
                                cfg.walls_trace = false;
                                cfg.rtv_format_log = false;
                                cfg.dstorage_native = true;
                                cfg.dstorage_io = "direct".into();
                            }
                        }
                        let _ = cfg.save();
                    }
                    let s = compute_status(&ipc_cfg.lock().unwrap());
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onStatus", &s)));
                }
                "fgDetect" => {
                    let a = fg_detect();
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onFgAvailability", &a)));
                }
                "resetShaderCache" => {
                    // Wipe ONLY the currently selected backend's cache. Other
                    // backends keep their caches intact. Safe: every file is
                    // rebuildable from the game's own data.
                    let v = ipc_cfg.lock().unwrap().backend_version;
                    let _ = std::fs::remove_file(precache_marker_path(v));
                    invalidate_cache_counts();
                    log_event(&format!("cache: reset V{v} — precache marker cleared"));
                    let proxy4 = ipc_proxy.clone();
                    std::thread::spawn(move || {
                        let root = PathBuf::from(backend_cache_dir(v));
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
                            // Re-derive vice_exe whenever backend_version is
                            // what changed, so the picker stays authoritative.
                            if new_cfg.backend_version == 0 { new_cfg.backend_version = 2; }
                            new_cfg.vice_exe = backend_exe(new_cfg.backend_version);
                            {
                                let mut cfg = ipc_cfg.lock().unwrap();
                                *cfg = new_cfg.clone();
                                let _ = cfg.save();
                            }
                            let s = compute_status(&new_cfg);
                            let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onStatus", &s)));
                        }
                    }
                }
                "bisectLock" => {
                    let s = {
                        let mut cfg = ipc_cfg.lock().unwrap();
                        cfg.bisection_mode = false;
                        cfg.bisection_attempt = 0;
                        let _ = cfg.save();
                        compute_status(&cfg)
                    };
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onStatus", &s)));
                }
                "bisectNext" => {
                    let s = {
                        let mut cfg = ipc_cfg.lock().unwrap();
                        cfg.bisection_attempt = cfg.bisection_attempt.saturating_add(1);
                        let _ = cfg.save();
                        compute_status(&cfg)
                    };
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onStatus", &s)));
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
                    // selected backend. Open for low-disk triage.
                    let v = ipc_cfg.lock().unwrap().backend_version;
                    let dir = backend_cache_dir(v);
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
                "listConfigPresets" => {
                    // Return every preset the user has saved, newest first.
                    let dir = Config::path().parent().map(|p| p.join("presets"));
                    let mut items: Vec<(String, u64)> = Vec::new();
                    if let Some(dir) = dir.as_deref() {
                        if let Ok(rd) = std::fs::read_dir(dir) {
                            for e in rd.flatten() {
                                let path = e.path();
                                if path.extension().and_then(|s| s.to_str()) != Some("json") { continue; }
                                let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
                                let ts = path.metadata().and_then(|m| m.modified()).ok()
                                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                    .map(|d| d.as_secs()).unwrap_or(0);
                                items.push((name, ts));
                            }
                        }
                    }
                    items.sort_by(|a, b| b.1.cmp(&a.1));
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onPresetList", &items)));
                }
                "loadConfigPreset" => {
                    // Restore the chosen preset by copying over config.json.
                    // msg.arg carries the filename (e.g. "preset-1700000000.json").
                    let name = msg.arg.and_then(|v| v.as_str().map(String::from));
                    let (ok, result) = if let Some(name) = name {
                        if name.contains(['/', '\\']) || name.contains("..") {
                            (false, "invalid preset name".into())
                        } else {
                            let dir = Config::path().parent().map(|p| p.join("presets"));
                            let src = dir.map(|d| d.join(&name));
                            match src {
                                Some(src) if src.is_file() => {
                                    match std::fs::copy(&src, Config::path()) {
                                        Ok(_) => {
                                            // Hot-reload so UI reflects it immediately.
                                            *ipc_cfg.lock().unwrap() = Config::load();
                                            (true, name)
                                        }
                                        Err(e) => (false, e.to_string()),
                                    }
                                }
                                _ => (false, "preset not found".into()),
                            }
                        }
                    } else {
                        (false, "no preset name".into())
                    };
                    log_event(&format!("preset_load: ok={ok} name={result}"));
                    let payload = serde_json::json!({"ok": ok, "msg": result});
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onPresetLoaded", &payload)));
                }
                "previewHardware" | "applyHardware" => {
                    // Payload: {"gpu": "name", "cpu": "name", "ram": "name"}.
                    // preview = compute merged Settings + est_fps per backend, send onHardwarePreview
                    // apply   = write the merged Settings into Config and save
                    let arg = msg.arg.unwrap_or(serde_json::Value::Null);
                    let gpu = arg.get("gpu").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let cpu = arg.get("cpu").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let ram = arg.get("ram").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let g = find_gpu(&gpu); let c = find_cpu(&cpu); let r = find_ram(&ram);
                    // Merge overlay — only writes fields the profile declared.
                    let merged = serde_json::json!({
                        "render_scale":      g.map(|g| g.render_scale).unwrap_or(0.0),
                        "output_resolution": g.map(|g| g.output).unwrap_or(""),
                        "upscaler":          g.map(|g| g.upscaler).unwrap_or(""),
                        "pipeline_wait":     g.map(|g| g.pipeline_wait).unwrap_or(""),
                        "ray_tracing":       g.map(|g| g.ray_tracing).unwrap_or(false),
                        "stability_mode":    g.map(|g| g.stability_mode).unwrap_or(false),
                        "thin_threads":      c.map(|c| c.thin_threads).unwrap_or(0),
                        "under_threads":     c.map(|c| c.under_threads).unwrap_or(0),
                        "land_threads":      c.map(|c| c.land_threads).unwrap_or(0),
                        "map_threads":       c.map(|c| c.map_threads).unwrap_or(0),
                        "pipeline_workers":  c.map(|c| c.pipeline_workers).unwrap_or(0),
                        "async_submit":      c.map(|c| c.async_submit).unwrap_or(false),
                        "late_wait":         c.map(|c| c.late_wait).unwrap_or(false),
                        "ram_working_set_mb": r.map(|r| r.working_set_mb).unwrap_or(0),
                        "ram_inplace":       r.map(|r| r.inplace).unwrap_or(0),
                        "ram_window_kb":     r.map(|r| r.window_kb).unwrap_or(0),
                        "ram_levels_on_demand": r.map(|r| r.levels_on_demand).unwrap_or(false),
                    });
                    let est = g.map(|g| g.est_fps).unwrap_or([0,0,0]);
                    if msg.cmd == "previewHardware" {
                        let payload = serde_json::json!({
                            "gpu": gpu, "cpu": cpu, "ram": ram,
                            "settings": merged,
                            "est_fps": est,
                        });
                        let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onHardwarePreview", &payload)));
                    } else {
                        // Apply: write picks + merged settings to Config.
                        {
                            let mut cfg = ipc_cfg.lock().unwrap();
                            cfg.hw_gpu = gpu.clone();
                            cfg.hw_cpu = cpu.clone();
                            cfg.hw_ram = ram.clone();
                            if let Some(g) = g {
                                cfg.render_scale      = g.render_scale;
                                cfg.output_resolution = g.output.to_string();
                                cfg.upscaler          = g.upscaler.to_string();
                                cfg.pipeline_wait     = g.pipeline_wait.to_string();
                                cfg.ray_tracing       = g.ray_tracing;
                                cfg.stability_mode    = g.stability_mode;
                            }
                            if let Some(c) = c {
                                cfg.thin_threads     = c.thin_threads;
                                cfg.under_threads    = c.under_threads;
                                cfg.land_threads     = c.land_threads;
                                cfg.map_threads      = c.map_threads;
                                cfg.pipeline_workers = c.pipeline_workers;
                                cfg.async_submit     = c.async_submit;
                                cfg.late_wait        = c.late_wait;
                            }
                            let _ = cfg.save();
                        }
                        log_event(&format!("hw profile applied: gpu={gpu} cpu={cpu} ram={ram}"));
                        let s = compute_status(&ipc_cfg.lock().unwrap());
                        let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onStatus", &s)));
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
                        let s = compute_status(&ipc_cfg2.lock().unwrap());
                        let _ = ipc_proxy2.send_event(UserEvent::RunJs(js_call("onStatus", &s)));
                    });
                }
                "markPrecachedManually" => {
                    // Escape hatch: user knows they've pre-cached but
                    // the launcher doesn't see the marker (installed
                    // launcher after the pre-cache run, etc.). Create
                    // the marker and refresh status.
                    let v = ipc_cfg.lock().unwrap().backend_version;
                    mark_precache_completed(v);
                    invalidate_cache_counts();
                    log_event(&format!("precache: marked manually by user (V{v})"));
                    let s = compute_status(&ipc_cfg.lock().unwrap());
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onStatus", &s)));
                }
                "dismissBanner" => {
                    if let Some(id) = msg.arg.as_ref().and_then(|v| v.as_str()) {
                        let id = id.to_string();
                        let mut cfg = ipc_cfg.lock().unwrap();
                        if !cfg.dismissed_banners.iter().any(|b| b == &id) {
                            cfg.dismissed_banners.push(id);
                            let _ = cfg.save();
                        }
                        let s = compute_status(&cfg);
                        drop(cfg);
                        let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onStatus", &s)));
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
                "saveConfigPreset" => {
                    // Snapshot current config.json to a timestamped
                    // preset so the user can roll back a "known good"
                    // combo without memorizing every checkbox.
                    let ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let cfg_path = Config::path();
                    let preset_dir = cfg_path.parent()
                        .map(|p| p.join("presets"))
                        .unwrap_or_else(|| PathBuf::from("presets"));
                    let _ = std::fs::create_dir_all(&preset_dir);
                    let dst = preset_dir.join(format!("preset-{ts}.json"));
                    let ok = std::fs::copy(&cfg_path, &dst).is_ok();
                    log_event(&format!("preset_save: ok={ok} path={}", dst.display()));
                    let payload = serde_json::json!({
                        "ok": ok, "path": dst.display().to_string(),
                    });
                    let _ = ipc_proxy.send_event(UserEvent::RunJs(js_call("onPresetSaved", &payload)));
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
                        "launcher_version: {}\nvice_version: {}\nwindows_build: {:?}\nfree_ram_gb: {:?}\nfree_disk_gb: {:?}\nhags: {:?}\npower: {:?}\ngame_mode: {:?}\nhdd: {:?}\nnvidia_driver: {:?}\ndstorage_native: {}\ndstorage_io: {}\nstability_mode: {}\nskip_mesh: {}\nlate_wait: {}\nindirect_rest: {}\nverbose_diag: {}\nextra_skip: {}\nvice_exe: {}\ngame_data_dir: {}\n",
                        env!("CARGO_PKG_VERSION"),
                        vice_version(&cfg_snap.vice_exe),
                        windows_build(), free_ram_gb(), cache_free_gb(),
                        hags_enabled(), active_power_plan(), game_mode_on(),
                        game_dir_is_hdd(&cfg_snap.game_data_dir),
                        nvidia_driver_version(),
                        cfg_snap.dstorage_native, cfg_snap.dstorage_io,
                        cfg_snap.stability_mode, cfg_snap.skip_mesh_dispatches,
                        cfg_snap.late_wait, cfg_snap.indirect_rest, cfg_snap.verbose_diagnostics,
                        cfg_snap.extra_skip_pipelines,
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

    // Background signatures fetch — one-shot on startup. Pulls the live
    // patch-signature list from SIGNATURES_URL so new game builds get
    // supported without a launcher reinstall. Silent fallback to bundled
    // patches on any failure (no net, bad JSON, bad hex).
    #[cfg(windows)]
    {
        std::thread::spawn(|| {
            let out = Command::new("curl").args([
                "-s", "-L", "--max-time", "6",
                "-H", "User-Agent: ViceRecompile-launcher",
                SIGNATURES_URL,
            ]).output();
            let Ok(out) = out else { return; };
            if !out.status.success() || out.stdout.is_empty() { return; }
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else { return; };
            let Some(arr) = v.get("patches").and_then(|p| p.as_array()) else { return; };
            let mut parsed = Vec::with_capacity(arr.len());
            for entry in arr {
                let pref = entry.get("prefix").and_then(|s| s.as_str()).and_then(hex_decode);
                let newb = entry.get("new").and_then(|s| s.as_str()).and_then(hex_decode);
                let suf  = entry.get("suffix").and_then(|s| s.as_str()).and_then(hex_decode);
                if let (Some(a), Some(b), Some(c)) = (pref, newb, suf) {
                    // Sanity floor: refuse absurdly short context — a 1-byte
                    // prefix would collide everywhere. 8 is the smallest size
                    // the bundled table uses in practice (most are 12).
                    if a.len() >= 8 && c.len() >= 8 && !b.is_empty() {
                        parsed.push((a, b, c));
                    }
                }
            }
            if !parsed.is_empty() {
                let _ = FETCHED_PATCHES.set(parsed);
            }
        });
    }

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
                    let out = Command::new("curl").args([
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
}
