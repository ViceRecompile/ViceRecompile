//! The AI optimiser: a Claude Code tool server (`ViceRecompile.exe mcp`), the Stop hook
//! that keeps a session working until the user's FPS goal is met
//! (`ViceRecompile.exe ai-stop-hook`), and the workspace the launcher's AI window writes.
//!
//! Why (asked for on 2026-12-03): the user wants their own Claude Code chat to tune the
//! game for their PC, unattended, until it reaches an FPS they pick. Claude Code's
//! computer use needs an "Allow" click per app, which an AFK user can't give. This server
//! needs no click: the workspace's `.claude/settings.json` allows exactly this server's
//! tools (`mcp__vice`), plus `cargo` builds only when the user ticks "may change Vice's
//! code". Nothing wider, and never the bypass mode.
//!
//! Controller presses and screenshots go through Vice's remote block (`VICE_REMOTE`,
//! `Vice/crates/vice-gpu/src/remote.rs`, compiled in with the `bench-remote` feature):
//! pad records at 0x400, the screenshot path at 0x608 and its request at 0x600. The
//! launcher turns the block on only for runs this server starts.
//!
//! The goal counts only rows of Vice's bench CSV with at least `WORLD_DRAWS` draws, the
//! layer's own "first world frame" mark (`VICE_CAPTURE_WORLD`). Menus and boot screens
//! run at a locked ~30 fps on the user's rig, and they would otherwise "meet" a 30 fps goal.

use super::*;
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) const WORLD_DRAWS: u64 = 500;
/// Set in `mcp`: stdout is the JSON-RPC channel, so launch_game opens no log window.
pub(crate) static HEADLESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const REMOTE_NAME: &str = "ViceRecompileAI";
/// The goal needs this many seconds of in-world frames in one window.
const GOAL_WINDOW_S: f64 = 60.0;

pub(crate) fn ai_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("ViceRecompile").join("ai")
}

fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) }

#[derive(Serialize, Deserialize, Default, Clone)]
pub(crate) struct Goal {
    pub target_fps: f64,
    pub keep_going: bool,
    /// Unix seconds; 0 = no time limit.
    pub deadline_unix: u64,
    pub best_world_fps: f64,
    pub met: bool,
}

impl Goal {
    fn path() -> PathBuf { ai_dir().join("goal.json") }
    pub fn load() -> Option<Self> { serde_json::from_slice(&std::fs::read(Self::path()).ok()?).ok() }
    pub fn save(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(ai_dir())?;
        std::fs::write(Self::path(), serde_json::to_vec_pretty(self).unwrap_or_default())
    }
}

// --- measuring --------------------------------------------------------------

/// Stats of the running (or last) session; a full in-world window is scored against the goal.
fn measure(tail_s: f64) -> Value {
    let csv = bench_csv_path();
    let window = parse_bench(&csv, GOAL_WINDOW_S, true);
    let mut goal = Goal::load();
    if let (Some(g), Some(w)) = (goal.as_mut(), window.as_ref()) {
        let fps = w["avg_fps"].as_f64().unwrap_or(0.0);
        if w["duration_s"].as_f64().unwrap_or(0.0) >= GOAL_WINDOW_S * 0.9 {
            g.best_world_fps = g.best_world_fps.max(fps);
            g.met |= fps >= g.target_fps;
            let _ = g.save();
        }
    }
    json!({
        "all_frames": parse_bench(&csv, tail_s, false),
        "world_frames": parse_bench(&csv, tail_s, true),
        "goal_window_world_frames": window,
        "goal": goal,
        "game_running": game_running(),
        "note": format!("world_frames = frames with >= {WORLD_DRAWS} draws (in the open world, not menus). \
                         The goal is scored on the last {GOAL_WINDOW_S:.0}s of world frames."),
    })
}

fn game_running() -> bool {
    let pid = GAME_PID.load(Relaxed);
    if pid != 0 { return true; }
    silent_cmd("tasklist").args(["/FI", "IMAGENAME eq Vice.exe", "/NH"]).output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("Vice.exe")).unwrap_or(false)
}

// --- Vice's remote block ----------------------------------------------------

struct Block(*mut u8);
// SAFETY: the view lives for the whole process and every access is a volatile 4-byte or
// 1-byte read/write at an offset inside the 0x2000-byte mapping.
unsafe impl Send for Block {}
unsafe impl Sync for Block {}

impl Block {
    fn rd(&self, off: usize) -> u32 {
        // SAFETY: see `Block`; offsets are 4-aligned and < 0x2000.
        unsafe { self.0.add(off).cast::<u32>().read_volatile() }
    }
    fn wr(&self, off: usize, v: u32) {
        // SAFETY: as `rd`.
        unsafe { self.0.add(off).cast::<u32>().write_volatile(v) }
    }
    /// The game has opened the block and is still running.
    fn live(&self) -> bool { self.rd(0) == 0x314D_5256 && pid_alive(self.rd(8)) }
}

#[cfg(windows)]
fn block() -> Option<&'static Block> {
    static B: std::sync::OnceLock<Option<Block>> = std::sync::OnceLock::new();
    B.get_or_init(|| {
        extern "system" {
            fn CreateFileMappingW(file: isize, sa: *const u8, protect: u32, hi: u32, lo: u32, name: *const u16) -> isize;
            fn MapViewOfFile(map: isize, access: u32, hi: u32, lo: u32, len: usize) -> *mut u8;
        }
        let name: Vec<u16> = REMOTE_NAME.encode_utf16().chain([0]).collect();
        // SAFETY: page-file mapping (INVALID_HANDLE_VALUE), PAGE_READWRITE, 0x2000 bytes,
        // FILE_MAP_ALL_ACCESS; the handle is kept open for the process so the block outlives runs.
        unsafe {
            let h = CreateFileMappingW(-1, std::ptr::null(), 0x04, 0, 0x2000, name.as_ptr());
            if h == 0 { return None; }
            let p = MapViewOfFile(h, 0xF001F, 0, 0, 0x2000);
            (!p.is_null()).then_some(Block(p))
        }
    }).as_ref()
}
#[cfg(not(windows))]
fn block() -> Option<&'static Block> { None }

fn live_block() -> Result<&'static Block, String> {
    block().filter(|b| b.live()).ok_or_else(|| "The game isn't running with the AI link on. Start it with the vice launch tool \
        (a game started from the launcher's Play button has no link).".into())
}

/// Writes pad slot 0 under its seqlock; returns the new (even) seq.
fn write_pad(b: &Block, mode: u32, buttons: u32, axes: [f32; 6]) -> u32 {
    use std::sync::atomic::{fence, Ordering::SeqCst};
    let seq = b.rd(0x400);
    let odd = seq.wrapping_add(if seq % 2 == 0 { 1 } else { 2 });
    b.wr(0x400, odd);
    fence(SeqCst);
    b.wr(0x404, mode);
    b.wr(0x408, buttons);
    for (i, v) in axes.iter().enumerate() { b.wr(0x40C + 4 * i, v.to_bits()); }
    fence(SeqCst);
    b.wr(0x400, odd.wrapping_add(1));
    odd.wrapping_add(1)
}

/// `gameinput`'s button bits (remote.rs); triggers come back as the second value.
fn button_bits(names: &[Value]) -> Result<(u32, f32, f32), String> {
    let (mut bits, mut lt, mut rt) = (0u32, 0.0f32, 0.0f32);
    for n in names {
        let n = n.as_str().unwrap_or("").to_ascii_uppercase();
        bits |= match n.as_str() {
            "MENU" | "START" | "OPTIONS" => 1, "VIEW" | "BACK" | "SELECT" => 2,
            "A" => 4, "B" => 8, "X" => 0x10, "Y" => 0x20,
            "UP" => 0x40, "DOWN" => 0x80, "LEFT" => 0x100, "RIGHT" => 0x200,
            "LB" => 0x400, "RB" => 0x800, "LS" => 0x1000, "RS" => 0x2000,
            "LT" => { lt = 1.0; 0 } "RT" => { rt = 1.0; 0 }
            other => return Err(format!("unknown button {other:?}")),
        };
    }
    Ok((bits, lt, rt))
}

fn press(a: &Value) -> Result<String, String> {
    let b = live_block()?;
    let one = [a.clone()];
    let steps = a["steps"].as_array().map(|v| v.as_slice()).unwrap_or(&one);
    if steps.len() > 200 { return Err("at most 200 steps per call".into()); }
    let f = |s: &Value, k: &str| s[k].as_f64().unwrap_or(0.0).clamp(-1.0, 1.0) as f32;
    let mut seen = 0;
    for s in steps {
        let (bits, lt, rt) = button_bits(s["buttons"].as_array().map(|v| v.as_slice()).unwrap_or(&[]))?;
        let lt = lt.max(f(s, "lt")); let rt = rt.max(f(s, "rt"));
        let seq = write_pad(b, 1, bits, [lt, rt, f(s, "lx"), f(s, "ly"), f(s, "rx"), f(s, "ry")]);
        let t = Instant::now();
        while b.rd(0x040) != seq && t.elapsed() < Duration::from_millis(250) { std::thread::sleep(Duration::from_millis(2)); }
        if b.rd(0x040) == seq { seen += 1; }
        std::thread::sleep(Duration::from_millis(s["hold_ms"].as_u64().unwrap_or(120).min(30_000)));
        write_pad(b, 1, 0, [0.0; 6]);
        std::thread::sleep(Duration::from_millis(s["after_ms"].as_u64().unwrap_or(150).min(30_000)));
    }
    // Hand the pad back to the real controller.
    write_pad(b, 0, 0, [0.0; 6]);
    Ok(format!("{} step(s) sent, {seen} taken by the game", steps.len()))
}

fn screenshot(a: &Value) -> Result<Value, String> {
    let b = live_block()?;
    let dir = ai_dir().join("shots");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("shot-{}.png", SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)));
    let mut bytes = path.to_string_lossy().into_owned().into_bytes();
    bytes.push(0);
    if bytes.len() > 1016 { return Err("screenshot path too long".into()); }
    for (i, c) in bytes.iter().enumerate() {
        // SAFETY: 0x608 + i < 0x608 + 1016 = 0xA00, inside the mapping.
        unsafe { b.0.add(0x608 + i).write_volatile(*c) }
    }
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    let req = b.rd(0x600).wrapping_add(1);
    b.wr(0x600, req);
    let t = Instant::now();
    while b.rd(0x038) != req {
        if t.elapsed() > Duration::from_secs(10) { return Err("the game didn't present a frame within 10 s (loading or hung?)".into()); }
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut last = 0;
    loop {
        let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if len > 0 && len == last { break; }
        if t.elapsed() > Duration::from_secs(20) { return Err(format!("no picture written to {}", path.display())); }
        last = len;
        std::thread::sleep(Duration::from_millis(150));
    }
    // Shrink so a 4K frame doesn't cost thousands of tokens per look.
    let max_w = a["max_width"].as_u64().unwrap_or(1280).clamp(320, 3840) as u32;
    let img = image::open(&path).map_err(|e| e.to_string())?;
    let img = if img.width() > max_w { img.resize(max_w, u32::MAX, image::imageops::FilterType::Triangle) } else { img };
    let mut png = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).map_err(|e| e.to_string())?;
    Ok(json!([
        {"type": "image", "data": base64(&png), "mimeType": "image/png"},
        {"type": "text", "text": format!("saved full size at {}", path.display())},
    ]))
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

// --- running the game -------------------------------------------------------

fn launch(a: &Value) -> Result<Value, String> {
    if game_running() { return Err("The game is already running. Call stop first.".into()); }
    let mut cfg = Config::load();
    if let Some(p) = a["preset"].as_str() {
        if !p.is_empty() && preset_rows(p).is_none() { return Err(format!("unknown preset {p:?}")); }
        cfg.preset = p.into();
    }
    if let Some(v) = a["vice_exe"].as_str().filter(|v| !v.is_empty()) {
        if !Path::new(v).is_file() { return Err(format!("no file at {v}")); }
        cfg.vice_exe = v.into();
    }
    let mut extra = vec!["--set".to_string(), format!("VICE_REMOTE={REMOTE_NAME}")];
    for (flag, key) in [("--set", "set"), ("--menu", "menu")] {
        for s in a[key].as_array().into_iter().flatten() {
            let s = s.as_str().unwrap_or("");
            if !s.starts_with("VICE_") || !s.contains('=') { return Err(format!("{key} entries look like VICE_NAME=value, got {s:?}")); }
            extra.extend([flag.to_string(), s.to_string()]);
        }
    }
    block();
    STOP_FLAG.store(false, Relaxed);
    let pid = launch_game(&cfg, &extra, |_| {}).map_err(|e| e.to_string())?;
    let _ = std::fs::write(ai_dir().join("game.pid"), pid.to_string());
    match a["seconds"].as_f64() {
        Some(s) if s > 0.0 => {
            wait_running(s.min(1800.0), false);
            let stats = measure(0.0);
            stop_game();
            Ok(json!({"pid": pid, "ran_seconds": s, "stats": stats}))
        }
        _ => Ok(json!({"pid": pid, "started": true, "hint": "Use wait / fps to measure, screenshot to look, press to drive, stop when done."})),
    }
}

/// Waits up to `secs` while the game runs; with `until_world`, returns once 2 s of
/// in-world frames have arrived (no blind waits through menus and loading).
fn wait_running(secs: f64, until_world: bool) -> &'static str {
    let end = Instant::now() + Duration::from_secs_f64(secs);
    let mut tick = 0u32;
    while Instant::now() < end {
        std::thread::sleep(Duration::from_millis(500));
        tick += 1;
        // tasklist costs ~100 ms, so the exit check runs every 2 s; covers games this server didn't start.
        if tick % 4 == 0 && !game_running() { return "the game exited"; }
        if until_world && parse_bench(&bench_csv_path(), 2.0, true).is_some_and(|w| w["duration_s"].as_f64().unwrap_or(0.0) >= 1.5) {
            return "in the world";
        }
    }
    "time up"
}

fn stop_game() -> Value {
    STOP_FLAG.store(true, Relaxed);
    let pid = GAME_PID.load(Relaxed);
    let tpid = TAIL_PID.swap(0, Relaxed);
    for p in [pid, tpid].into_iter().filter(|p| *p != 0) {
        let _ = silent_cmd("taskkill").args(["/F", "/T", "/PID", &p.to_string()]).output();
    }
    let t = Instant::now();
    while GAME_PID.load(Relaxed) != 0 && t.elapsed() < Duration::from_secs(15) { std::thread::sleep(Duration::from_millis(100)); }
    let _ = std::fs::remove_file(ai_dir().join("game.pid"));
    measure(0.0)
}

/// The AI's game run is still alive (the launcher window must not reap it on start).
pub(crate) fn ai_game_alive() -> bool {
    std::fs::read_to_string(ai_dir().join("game.pid")).ok()
        .and_then(|s| s.trim().parse::<u32>().ok()).is_some_and(pid_alive)
}

fn newest_log() -> Option<PathBuf> {
    std::fs::read_dir(PathBuf::from(vice_data_dir()).join("logs")).ok()?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".log"))
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
        .map(|e| e.path())
}

fn log_tail(a: &Value) -> Result<String, String> {
    let path = newest_log().ok_or("no play log yet")?;
    let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let filter = a["grep"].as_str().unwrap_or("").to_ascii_lowercase();
    let n = a["lines"].as_u64().unwrap_or(80).clamp(1, 400) as usize;
    let lines: Vec<&str> = text.lines().filter(|l| filter.is_empty() || l.to_ascii_lowercase().contains(&filter)).collect();
    Ok(format!("{}\n{}", path.display(), lines[lines.len().saturating_sub(n)..].join("\n")))
}

fn set_config(a: &Value) -> Result<Value, String> {
    let key = a["key"].as_str().ok_or("key is required")?;
    let mut cfg = serde_json::to_value(Config::load()).map_err(|e| e.to_string())?;
    let slot = cfg.get_mut(key).ok_or_else(|| format!("no launcher setting called {key:?} (see get_config)"))?;
    *slot = a["value"].clone();
    let new: Config = serde_json::from_value(cfg).map_err(|e| format!("bad value for {key}: {e}"))?;
    new.save().map_err(|e| e.to_string())?;
    Ok(serde_json::to_value(&new).unwrap_or_default())
}

// --- the MCP server ---------------------------------------------------------

fn tools() -> Value {
    let obj = |props: Value| json!({"type": "object", "properties": props});
    let btn = json!({"type": "array", "items": {"type": "string"}, "description": "A B X Y LB RB LT RT LS RS UP DOWN LEFT RIGHT MENU VIEW"});
    json!([
        {"name": "status", "description": "Launcher config summary, hardware, whether the game is running, the FPS goal and the last session.", "inputSchema": obj(json!({}))},
        {"name": "launch", "description": "Start the game with the AI link on (screenshots + controller). Optional per-run Vice switches (--set) and F1 menu choices (--menu) that are not saved. With seconds, runs that long, measures, stops and returns the stats.",
         "inputSchema": obj(json!({
            "preset": {"type": "string", "description": "ultra|low|medium|high|veryhigh|max, or empty for the F1 menu's own"},
            "set": {"type": "array", "items": {"type": "string"}, "description": "VICE_NAME=value switches for this run (Vice/README.md lists them)"},
            "menu": {"type": "array", "items": {"type": "string"}, "description": "VICE_MENU_*=value F1 menu choices for this run"},
            "vice_exe": {"type": "string", "description": "a Vice.exe to run instead of the installed one (e.g. your own build)"},
            "seconds": {"type": "number"}}))},
        {"name": "stop", "description": "Stop the game and return the session's frame stats.", "inputSchema": obj(json!({}))},
        {"name": "wait", "description": "Let the game run for some seconds (max 1800), then return live frame stats. Returns early if the game exits, or with until_world once in-world frames arrive.",
         "inputSchema": obj(json!({"seconds": {"type": "number"}, "until_world": {"type": "boolean"}, "tail_seconds": {"type": "number", "description": "only the last N seconds of frames (default: whole session)"}}))},
        {"name": "fps", "description": "Frame stats of the running or last session: all frames and in-world frames, plus the goal's progress.",
         "inputSchema": obj(json!({"tail_seconds": {"type": "number"}}))},
        {"name": "screenshot", "description": "Picture of the game's next frame.", "inputSchema": obj(json!({"max_width": {"type": "number"}}))},
        {"name": "press", "description": "Press controller buttons / move sticks in the running game. Either one press (buttons, hold_ms, lx, ly, rx, ry, lt, rt; sticks -1..1, up positive) or steps: a list of such presses, each with after_ms.",
         "inputSchema": obj(json!({"buttons": btn, "hold_ms": {"type": "number"}, "after_ms": {"type": "number"},
            "lx": {"type": "number"}, "ly": {"type": "number"}, "rx": {"type": "number"}, "ry": {"type": "number"},
            "lt": {"type": "number"}, "rt": {"type": "number"}, "steps": {"type": "array", "items": {"type": "object"}}}))},
        {"name": "log", "description": "Tail of the newest play log (Vice's output).", "inputSchema": obj(json!({"lines": {"type": "number"}, "grep": {"type": "string"}}))},
        {"name": "get_config", "description": "The launcher's saved settings (config.json).", "inputSchema": obj(json!({}))},
        {"name": "set_config", "description": "Change one saved launcher setting (used on every later launch).", "inputSchema": obj(json!({"key": {"type": "string"}, "value": {}}))},
    ])
}

fn call_tool(name: &str, a: &Value) -> Result<Value, String> {
    let text = |v: Value| json!([{"type": "text", "text": if let Value::String(s) = &v { s.clone() } else { serde_json::to_string_pretty(&v).unwrap_or_default() }}]);
    Ok(match name {
        "status" => {
            let cfg = Config::load();
            text(json!({"status": serde_json::to_value(compute_status(&cfg)).unwrap_or_default(), "game_running": game_running(),
                        "goal": Goal::load(), "last_session": load_last_session(),
                        "newest_log": newest_log().map(|p| p.display().to_string())}))
        }
        "launch" => text(launch(a)?),
        "stop" => text(stop_game()),
        "wait" => {
            let why = wait_running(a["seconds"].as_f64().unwrap_or(30.0).clamp(0.0, 1800.0), a["until_world"].as_bool().unwrap_or(false));
            let mut m = measure(a["tail_seconds"].as_f64().unwrap_or(0.0));
            m["stopped_waiting"] = json!(why);
            text(m)
        }
        "fps" => text(measure(a["tail_seconds"].as_f64().unwrap_or(0.0))),
        "screenshot" => screenshot(a)?,
        "press" => text(Value::String(press(a)?)),
        "log" => text(Value::String(log_tail(a)?)),
        "get_config" => text(serde_json::to_value(Config::load()).unwrap_or_default()),
        "set_config" => text(set_config(a)?),
        other => return Err(format!("unknown tool {other}")),
    })
}

/// `ViceRecompile.exe mcp`: newline-delimited JSON-RPC on stdin/stdout (MCP stdio transport).
pub(crate) fn mcp() {
    HEADLESS.store(true, Relaxed);
    let mut out = std::io::stdout();
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(id) = msg.get("id").cloned() else { continue }; // notifications need no answer
        let p = &msg["params"];
        let reply = match msg["method"].as_str().unwrap_or("") {
            "initialize" => json!({"result": {
                "protocolVersion": p["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "vice", "version": env!("CARGO_PKG_VERSION")},
                "instructions": "Drives ViceRecompile: launch/stop the game, measure FPS, screenshot, press controller buttons, change launcher settings."}}),
            "ping" => json!({"result": {}}),
            "tools/list" => json!({"result": {"tools": tools()}}),
            "tools/call" => match call_tool(p["name"].as_str().unwrap_or(""), &p["arguments"]) {
                Ok(content) => json!({"result": {"content": content, "isError": false}}),
                Err(e) => json!({"result": {"content": [{"type": "text", "text": e}], "isError": true}}),
            },
            m => json!({"error": {"code": -32601, "message": format!("no method {m}")}}),
        };
        let mut reply = reply;
        reply["jsonrpc"] = json!("2.0");
        reply["id"] = id;
        let _ = writeln!(out, "{reply}");
        let _ = out.flush();
    }
    if GAME_PID.load(Relaxed) != 0 { stop_game(); }
}

// --- the Stop hook ----------------------------------------------------------

/// What the Stop hook says: None lets Claude stop.
fn stop_reason(g: &Goal, stop_file: bool, now: u64) -> Option<String> {
    if stop_file || (g.deadline_unix != 0 && now >= g.deadline_unix) || (g.met && !g.keep_going) { return None; }
    Some(if g.met {
        format!("Keep-improving mode is on and there is time left. Best in-world FPS so far: {:.1} (target {:.0} met). \
                 Find the next gain: change one thing, measure a full minute in the world, keep it only if it helps. Log it in NOTES.md.",
                g.best_world_fps, g.target_fps)
    } else {
        format!("The goal isn't met yet: best in-world FPS {:.1} of {:.0} (scored on a full {GOAL_WINDOW_S:.0}s of in-world frames by the vice fps/wait tools). \
                 Don't stop. Take the next idea from NOTES.md or a new one, test it, and keep going.",
                g.best_world_fps, g.target_fps)
    })
}

/// `ViceRecompile.exe ai-stop-hook`: Claude Code's Stop hook for the AI workspace.
pub(crate) fn stop_hook() {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let Some(g) = Goal::load() else { return };
    if let Some(reason) = stop_reason(&g, ai_dir().join("STOP").exists(), now()) {
        println!("{}", json!({"decision": "block", "reason": reason}));
    }
}

// --- the launcher window's side ----------------------------------------------

pub(crate) fn claude_path() -> Option<String> {
    let o = silent_cmd("where").arg("claude").output().ok()?;
    let text = String::from_utf8_lossy(&o.stdout).into_owned();
    // Prefer the .exe / .cmd over an extensionless shim `where` also lists.
    let mut found: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    found.sort_by_key(|l| !(l.ends_with(".exe") || l.ends_with(".cmd")));
    found.first().map(|s| s.to_string())
}

/// What the AI window can fill in by itself.
pub(crate) fn info() -> Value {
    let cfg = Config::load();
    let last: Value = std::fs::read(ai_dir().join("form.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    let src_guess = std::env::current_exe().ok()
        .and_then(|e| e.ancestors().map(|a| a.join("Vice")).find(|d| d.join("Cargo.toml").is_file()))
        .map(|d| d.display().to_string());
    json!({
        "claude": claude_path(), "game_exe": cfg.game_exe, "game_data_dir": cfg.game_data_dir, "vice_exe": cfg.vice_exe,
        "vice_src_guess": src_guess, "preset": cfg.preset, "gpu": detect_gpu_name(), "cpu": detect_cpu_name(), "ram_gb": ram_gb(),
        "goal": Goal::load(), "running": ai_game_alive() || Goal::load().is_some_and(|g| stop_reason(&g, ai_dir().join("STOP").exists(), now()).is_some()),
        "workspace": ai_dir().display().to_string(), "last": last,
    })
}

/// Writes the workspace (brief, tool server, permissions, Stop hook) and opens Claude Code in it.
pub(crate) fn start(a: &Value) -> Result<String, String> {
    let prompt = a["prompt"].as_str().filter(|p| !p.trim().is_empty()).ok_or("empty brief")?;
    let claude = a["claude"].as_str().filter(|c| !c.is_empty()).map(String::from).or_else(claude_path)
        .ok_or("Claude Code wasn't found. Install it (claude.ai/code) or pick claude.exe.")?;
    let code = a["allow_code"].as_bool().unwrap_or(false);
    let src = a["vice_src"].as_str().unwrap_or("");
    if code && !Path::new(src).join("Cargo.toml").is_file() {
        return Err("Pick the Vice source folder (the one with Cargo.toml), or untick code changes.".into());
    }
    let dir = ai_dir();
    std::fs::create_dir_all(dir.join(".claude")).map_err(|e| e.to_string())?;
    let hours = a["hours"].as_f64().unwrap_or(0.0).max(0.0);
    if a["no_goal"].as_bool().unwrap_or(false) {
        // Report-only jobs: no goal file, so the Stop hook lets the session end.
        let _ = std::fs::remove_file(Goal::path());
    } else { Goal {
        target_fps: a["target_fps"].as_f64().unwrap_or(30.0).clamp(1.0, 1000.0),
        keep_going: a["keep_going"].as_bool().unwrap_or(false),
        deadline_unix: if hours > 0.0 { now() + (hours * 3600.0) as u64 } else { 0 },
        ..Goal::default()
    }.save().map_err(|e| e.to_string())?; }
    let _ = std::fs::remove_file(dir.join("STOP"));
    let exe = std::env::current_exe().map_err(|e| e.to_string())?.display().to_string();
    let mut allow = vec!["mcp__vice".to_string()];
    if code {
        allow.extend(["cargo build", "cargo test", "cargo clippy", "cargo check", "git status", "git diff", "git log"].map(|c| format!("Bash({c}:*)")));
    }
    let mut settings = json!({
        "permissions": {"allow": allow},
        "hooks": {"Stop": [{"hooks": [{"type": "command", "command": format!("\"{}\" ai-stop-hook", exe.replace('\\', "/"))}]}]},
    });
    if code {
        settings["permissions"]["additionalDirectories"] = json!([src]);
        settings["permissions"]["defaultMode"] = json!("acceptEdits");
    }
    let write = |name: &str, body: String| std::fs::write(dir.join(name), body).map_err(|e| format!("{name}: {e}"));
    write(".claude/settings.json", serde_json::to_string_pretty(&settings).unwrap_or_default())?;
    // Given with --mcp-config: a project .mcp.json waits for an approval click in the terminal.
    write("vice-mcp.json", serde_json::to_string_pretty(&json!({"mcpServers": {"vice": {"command": exe, "args": ["mcp"]}}})).unwrap_or_default())?;
    write("GOAL.md", prompt.to_string())?;
    if !dir.join("NOTES.md").exists() { write("NOTES.md", "# Notes\n\nWhat was tried, what it measured, and what was kept.\n".into())?; }
    write("form.json", serde_json::to_string_pretty(a).unwrap_or_default())?;
    #[cfg(windows)] {
        use std::os::windows::process::CommandExt;
        let script = format!("$Host.UI.RawUI.WindowTitle='ViceRecompile AI'; & '{}' 'Read GOAL.md and follow it. Start now.' --mcp-config vice-mcp.json", claude.replace('\'', "''"));
        Command::new("powershell").args(["-NoProfile", "-NoExit", "-Command", &script])
            .current_dir(&dir).creation_flags(0x0000_0010) // CREATE_NEW_CONSOLE
            .spawn().map_err(|e| format!("couldn't start Claude Code: {e}"))?;
    }
    Ok(format!("Claude Code is starting in {}", dir.display()))
}

// --- benchmark and pick ----------------------------------------------------
// Asked for on 2026-12-05: instead of a hand table, test-drive this PC and keep the best
// preset that holds the user's 30 fps standard with the game inside the card's own memory.
// Boat mission, 4070/16 GB, 2026-12-05: the card sat at 99% load and full clock but drew
// 106 of 200 W while 10.9 GB of its 11.2 GB was in use; spilling to PC memory stalls it.

/// One test drive.
#[derive(Serialize, Clone, Debug)]
pub(crate) struct Trial { pub preset: String, pub avg_fps: f64, pub low_fps: f64, pub card_mb: u64, pub budget_mb: u64, pub reached_world: bool }

impl Trial {
    fn fits(&self) -> bool { self.budget_mb == 0 || self.card_mb <= self.budget_mb }
    /// Holds the target on average with a 1% low no worse than two thirds of it, inside the card's memory.
    fn passes(&self, target: f64) -> bool { self.reached_world && self.fits() && self.avg_fps >= target && self.low_fps >= target * 2.0 / 3.0 }
}

/// Trials run best picture first, so the first that passes wins; else the fastest that fits, else the fastest.
fn pick(trials: &[Trial], target: f64) -> Option<&Trial> {
    let fastest = |ok: &dyn Fn(&Trial) -> bool| trials.iter().filter(|t| t.reached_world && ok(t)).max_by(|a, b| a.avg_fps.total_cmp(&b.avg_fps));
    trials.iter().find(|t| t.passes(target)).or_else(|| fastest(&|t| t.fits())).or_else(|| fastest(&|_| true))
}

/// Peak "card's own N MB in use of a budget of M MB" in a play log, with that line's budget.
fn card_memory(log: &str) -> (u64, u64) {
    let num = |s: &str| s.split(' ').next().and_then(|n| n.parse::<u64>().ok());
    log.lines().filter_map(|l| {
        let (_, rest) = l.split_once("card's own ")?;
        let (_, budget) = rest.split_once("budget of ")?;
        Some((num(rest)?, num(budget)?))
    }).max().unwrap_or((0, 0))
}

fn trial(preset: &str) -> Trial {
    let mut t = Trial { preset: preset.into(), avg_fps: 0.0, low_fps: 0.0, card_mb: 0, budget_mb: 0, reached_world: false };
    if launch(&json!({"preset": preset})).is_err() { return t; }
    // Same drive as the boat runs: A past the title (loads the save), then 60 s of throttle and steering.
    wait_running(70.0, false);
    let _ = press(&json!({"buttons": ["A"], "hold_ms": 150}));
    if wait_running(300.0, true) == "in the world" {
        let steps: Vec<Value> = (0..20).map(|i| json!({"rt": 1, "lx": if i % 2 == 0 { 0.3 } else { -0.3 }, "hold_ms": 3000, "after_ms": 0})).collect();
        let _ = press(&json!({"steps": steps}));
        if let Some(w) = parse_bench(&bench_csv_path(), 60.0, true) {
            t.reached_world = true;
            t.avg_fps = w["avg_fps"].as_f64().unwrap_or(0.0);
            t.low_fps = w["one_pct_low_fps"].as_f64().unwrap_or(0.0);
        }
    }
    (t.card_mb, t.budget_mb) = newest_log().and_then(|p| std::fs::read_to_string(p).ok()).map(|s| card_memory(&s)).unwrap_or((0, 0));
    stop_game();
    t
}

/// Test-drives each preset from MAX down until one holds `target`; saves the pick as the preset.
/// shortcut: no cancel between drives (up to ~6 x 6 min); add one if people need to stop it midway.
pub(crate) fn benchmark(target: f64, notify: impl Fn(String)) -> Value {
    let mut trials = Vec::new();
    for p in PRESETS.iter().rev() {
        notify(format!("test drive at {p} ({} of up to {})…", trials.len() + 1, PRESETS.len()));
        let t = trial(p);
        notify(format!("{p}: {:.1} fps, 1% low {:.1}, card memory {} of {} MB", t.avg_fps, t.low_fps, t.card_mb, t.budget_mb));
        let done = t.passes(target);
        trials.push(t);
        if done { break; }
    }
    let best = pick(&trials, target).cloned();
    if let Some(b) = &best {
        let mut cfg = Config::load();
        cfg.preset = b.preset.clone();
        let _ = cfg.save();
    }
    let report = json!({"target_fps": target, "picked": best, "met": best.as_ref().is_some_and(|b| b.passes(target)), "trials": trials, "when_unix": now()});
    let _ = std::fs::create_dir_all(ai_dir());
    let _ = std::fs::write(ai_dir().join("benchmark.json"), serde_json::to_vec_pretty(&report).unwrap_or_default());
    report
}

/// The launcher's "Stop the AI" button: the Stop hook lets the session end at its next stop.
pub(crate) fn request_stop() -> std::io::Result<()> {
    std::fs::create_dir_all(ai_dir())?;
    std::fs::write(ai_dir().join("STOP"), "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn stop_hook_blocks_until_goal_or_deadline() {
        let g = Goal { target_fps: 30.0, keep_going: false, deadline_unix: 0, best_world_fps: 20.0, met: false };
        assert!(stop_reason(&g, false, 100).is_some());
        assert!(stop_reason(&g, true, 100).is_none(), "STOP file ends it");
        assert!(stop_reason(&Goal { met: true, ..g.clone() }, false, 100).is_none());
        assert!(stop_reason(&Goal { met: true, keep_going: true, ..g.clone() }, false, 100).is_some());
        assert!(stop_reason(&Goal { keep_going: true, deadline_unix: 50, ..g }, false, 100).is_none(), "deadline ends it");
    }

    #[test]
    fn benchmark_keeps_best_picture_that_holds_target_in_card_memory() {
        let t = |p: &str, avg, low, card, world| Trial { preset: p.into(), avg_fps: avg, low_fps: low, card_mb: card, budget_mb: 10000, reached_world: world };
        let runs = [t("max", 35.0, 25.0, 12000, true), t("veryhigh", 31.0, 22.0, 9000, true), t("high", 40.0, 30.0, 8000, true)];
        assert_eq!(pick(&runs, 30.0).unwrap().preset, "veryhigh", "max spills out of card memory");
        let slow = [t("max", 20.0, 10.0, 12000, true), t("high", 25.0, 15.0, 9000, true), t("ultra", 0.0, 0.0, 0, false)];
        assert_eq!(pick(&slow, 30.0).unwrap().preset, "high", "none passes: fastest that fits");
        assert_eq!(card_memory("x the card's own 9620 MB in use of a budget of 8982 MB, y\nthe card's own 10944 MB in use of a budget of 11229 MB"), (10944, 11229));
    }

    #[test]
    fn buttons_map_to_gameinput_bits() {
        let (bits, lt, rt) = button_bits(&[json!("a"), json!("START"), json!("RT")]).unwrap();
        assert_eq!((bits, lt, rt), (4 | 1, 0.0, 1.0));
        assert!(button_bits(&[json!("Z")]).is_err());
    }
}
