//! Native Rust zero-context behavioral trial & trace recorder (`blind-check`).
//!
//! Modes (strictly two non-overlapping surfaces):
//!   blind-check surface  --url <url> | --file <html|md> | --cmd "<cmd>" | --wm <url> --task "<goal>"
//!   blind-check user     --dir <repo-path> [--task <text>...]
//!
//! Internal helper invoked by isolated surface actors:
//!   blind-check wm-act <iso-dir> <action> [args...]

use std::{
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{self, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use harness_core::{
    fleet::BlindTraceRecord,
    harness_home, home_dir,
    http_client::{http_get_bytes, http_get_json, http_post_json, send_wm_rpc},
    models::probe_runtimes,
    now_ms,
    profile::{
        profile_session_unified_with_extra, render_profile_html, BreakdownMs, TokenBreakdown,
        UnifiedProfile,
    },
    spans::{AppSpan, TokenUsage},
    wm_client::{build_surface_launch_cmd, parse_action, rewrite_url_for_docker},
};
use serde_json::{json, Value};

const VALID_RUNTIMES: [&str; 6] = ["agy", "codex", "claude", "pi", "opencode", "gemini"];

fn default_consumer_model(rt: &str) -> &'static str {
    match rt {
        "agy" => "gemini-4-hydrogen-low",
        "codex" => "gpt-6.1-terra",
        _ => "",
    }
}

fn detect_caller_runtime() -> Option<String> {
    if let Ok(v) = env::var("AGENT_HARNESS_CALLER_RUNTIME") {
        let s = v.trim().to_ascii_lowercase();
        if VALID_RUNTIMES.contains(&s.as_str()) {
            return Some(s);
        }
    }
    if env::var("ANTIGRAVITY_CONVERSATION_ID").is_ok_and(|v| !v.is_empty())
        || env::var("ANTIGRAVITY_CLI").is_ok_and(|v| !v.is_empty())
    {
        return Some("agy".into());
    }
    if env::var("CODEX_THREAD_ID").is_ok_and(|v| !v.is_empty())
        || env::var("CODEX_SANDBOX_NETWORK_DISABLED").is_ok_and(|v| !v.is_empty())
        || env::var("CODEX_HOME").is_ok_and(|v| !v.is_empty())
    {
        return Some("codex".into());
    }
    if env::var("CLAUDECODE").is_ok_and(|v| !v.is_empty())
        || env::var("CLAUDE_CODE_ENTRYPOINT").is_ok_and(|v| !v.is_empty())
    {
        return Some("claude".into());
    }
    if env::var("PI_CODING_AGENT_DIR").is_ok_and(|v| !v.is_empty()) {
        return Some("pi".into());
    }
    None
}

fn select_consumer_runtime(
    requested_rt: Option<&str>,
    requested_model: Option<&str>,
) -> (String, String, Option<String>, &'static str) {
    let caller = detect_caller_runtime();
    let req_model = requested_model.unwrap_or("").trim();
    if let Some(rt) = requested_rt.map(str::trim).filter(|s| !s.is_empty()) {
        let m = if req_model.is_empty() {
            default_consumer_model(rt).to_string()
        } else {
            req_model.to_string()
        };
        return (rt.to_string(), m, caller, "explicit");
    }
    let probed = probe_runtimes();
    let is_ready = |id: &str| probed.iter().any(|r| r.id == id && r.ready);
    if !req_model.is_empty() {
        let lower = req_model.to_ascii_lowercase();
        let rt = if (lower.starts_with("gpt-") || lower.starts_with("o3") || lower.starts_with("o4"))
            && is_ready("codex")
        {
            "codex"
        } else {
            "agy"
        };
        return (rt.into(), req_model.into(), caller, "explicit-model");
    }
    let pick = |cands: &[(&str, &str)], fallback: (&str, &str), reason: &'static str| {
        for &(rt, m) in cands {
            if is_ready(rt) {
                return (rt.to_string(), m.to_string(), caller.clone(), reason);
            }
        }
        (fallback.0.to_string(), fallback.1.to_string(), caller.clone(), "auto-default")
    };
    match caller.as_deref() {
        Some("agy" | "gemini") => pick(
            &[("codex", "gpt-6.1-terra"), ("agy", "claude-sonnet-5-5-low"), ("claude", "")],
            ("agy", "gemini-4-hydrogen-low"),
            "auto-cross-family",
        ),
        Some("codex") => pick(
            &[("agy", "gemini-4-hydrogen-low"), ("claude", "")],
            ("codex", "gpt-6.1-terra"),
            "auto-cross-family",
        ),
        Some("claude") => pick(
            &[("codex", "gpt-6.1-terra"), ("agy", "gemini-4-hydrogen-low")],
            ("claude", ""),
            "auto-cross-family",
        ),
        _ => pick(
            &[("agy", "gemini-4-hydrogen-low"), ("codex", "gpt-6.1-terra"), ("claude", "")],
            ("agy", "gemini-4-hydrogen-low"),
            "auto-default",
        ),
    }
}

fn print_help() {
    println!(
        r#"blind-check — Zero-context behavioral trial & workflow trace recorder (native Rust)

Purpose:
  Drop an information-isolated actor (no author context, no git history) onto a
  real exposed surface and record objective behavioral telemetry.

Modes:
  blind-check surface  --url <http://...> | --file <path.html|md> | --cmd "<cmd>" | --wm <http://127.0.0.1:port> --task "<real user goal>"
                       Pixel-only Wayland WM trial (apps, web UIs, TUIs, rendered reports/dashboards)
  blind-check user     --dir <repo-path> [--task <text>...]
                       Interactive black-box trial against CLIs, libraries, or packages in a .git-free copy

Produces:
  Wall time, token breakdown (in/cache/out/reasoning), action/error/retry timeline,
  reasoning trace, standalone interactive HTML flamechart, and optional --verify-cmd result.

Not for:
  Subjective UX/code grading ("is this good?") or deterministic DOM/schema linting.
  Run zero-token senses first: `data-probe <file...>`, `agent-harness profile`.
  Diagnose UX from the recorded reasoning trace, token burn, retries, and flamechart.

Options:
  --runtime <id>        Agent CLI runtime: agy, claude, codex, pi, gemini, opencode (default: auto cross-family)
  --model <name>        Model ID (default: auto-selected for consumer runtime)
  --timeout <sec>       Max wall-clock seconds (default: 180)
  --viewport <WxH>      Viewport for surface mode (default: 1280x800)
  --terminal            Run the surface command inside the foot terminal
  --view-port <port>    Serve a live surface viewer on the requested port
  --verify-cmd <cmd>    Deterministic post-trial verification command (sets exit code 1 on failure)
  --optimal-steps <N>   Baseline step count for computing efficiencyRatio
  --cold-comprehension  Record Screen-0 comprehension before any action (enabled by default in surface mode)
  --json                Output strict JSON only
  --dry-run             Validate isolation setup without invoking an LLM
  -h, --help            Show help

Exit codes:
  0 = trial completed cleanly (and --verify-cmd passed if given)
  1 = harness crash, timeout, or --verify-cmd failure
  2 = invalid arguments or retired mode"#
    );
}

fn quote_sh(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

const COPY_SKIP: [&str; 7] = [".git", "node_modules", "target", "dist", ".venv", "__pycache__", ".next"];

fn copy_one_file(sp: &Path, dp: &Path) -> Result<(), String> {
    if let Some(parent) = dp.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    fs::copy(sp, dp).map_err(|e| format!("copy {}: {e}", sp.display()))?;
    Ok(())
}

/// Copy the project into the actor's workspace. In a git work tree only tracked files plus
/// untracked-but-not-ignored files are copied, so gitignored secrets (auth tokens, `.env`) and
/// local scratch never reach the actor. Outside git, fall back to a filtered directory copy.
fn copy_app_surface(src: &Path, dst: &Path) -> Result<(), String> {
    let listed = Command::new("git")
        .arg("-C")
        .arg(src)
        .args(["ls-files", "-z", "--cached", "--others", "--exclude-standard"])
        .stderr(Stdio::null())
        .output();
    let Some(out) = listed.ok().filter(|o| o.status.success()) else {
        return copy_dir_filtered(src, dst);
    };
    fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
    for rel in out.stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let rel = Path::new(std::str::from_utf8(rel).map_err(|e| format!("non-UTF-8 path from git: {e}"))?);
        if rel.components().any(|c| COPY_SKIP.contains(&c.as_os_str().to_string_lossy().as_ref())) {
            continue;
        }
        let sp = src.join(rel);
        // Tracked-but-deleted files are listed too; symlinks are never followed out of the tree.
        match fs::symlink_metadata(&sp) {
            Ok(m) if m.is_file() => copy_one_file(&sp, &dst.join(rel))?,
            _ => continue,
        }
    }
    Ok(())
}

fn copy_dir_filtered(src: &Path, dst: &Path) -> Result<(), String> {
    let skip = COPY_SKIP;
    fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
    for entry in fs::read_dir(src).map_err(|e| format!("readdir {}: {e}", src.display()))?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if skip.contains(&name.as_str()) {
            continue;
        }
        let sp = entry.path();
        let dp = dst.join(&name);
        let Ok(meta) = fs::symlink_metadata(&sp) else { continue };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            copy_dir_filtered(&sp, &dp)?;
        } else if meta.is_file() {
            copy_one_file(&sp, &dp)?;
        }
    }
    Ok(())
}

fn build_surface_brief_md(app_dir: &Path) -> String {
    let mut lines = vec!["# Exposed Public Surface (`./app`)".to_string()];
    if let Ok(raw) = fs::read_to_string(app_dir.join("package.json")) {
        if let Ok(pkg) = serde_json::from_str::<Value>(&raw) {
            if let Some(name) = pkg.get("name").and_then(|v| v.as_str()) {
                lines.push(format!("- Package: `{name}`"));
            }
            if let Some(bins) = pkg.get("bin").and_then(|v| v.as_object()) {
                let names: Vec<String> = bins.keys().cloned().collect();
                lines.push(format!("- CLI binaries: {}", names.join(", ")));
            }
        }
    }
    if app_dir.join("Cargo.toml").is_file() {
        lines.push("- Rust crate (`Cargo.toml` present)".into());
    }
    if app_dir.join("pyproject.toml").is_file() {
        lines.push("- Python package (`pyproject.toml` present)".into());
    }
    if let Ok(readme) = fs::read_to_string(app_dir.join("README.md")) {
        let snippet: String = readme.trim().chars().take(1200).collect();
        if !snippet.is_empty() {
            lines.push(String::new());
            lines.push("## README.md excerpt".into());
            lines.push(snippet);
        }
    }
    lines.join("\n")
}

fn esc_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn render_surface_file_html(file_path: &Path) -> Result<String, String> {
    let raw = fs::read_to_string(file_path).map_err(|e| format!("read {}: {e}", file_path.display()))?;
    let ext = file_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(ext.as_str(), "html" | "htm") {
        return Ok(raw);
    }
    let mut out = Vec::new();
    let mut in_code = false;
    let mut in_list = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            if in_list {
                out.push("</ul>".into());
                in_list = false;
            }
            out.push(if in_code { "</code></pre>" } else { "<pre><code>" }.into());
            in_code = !in_code;
            continue;
        }
        if in_code {
            out.push(format!("{}\n", esc_html(line)));
            continue;
        }
        if trimmed.is_empty() {
            if in_list {
                out.push("</ul>".into());
                in_list = false;
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("# ") {
            out.push(format!("<h1>{}</h1>", esc_html(rest)));
        } else if let Some(rest) = trimmed.strip_prefix("## ") {
            out.push(format!("<h2>{}</h2>", esc_html(rest)));
        } else if let Some(rest) = trimmed.strip_prefix("### ") {
            out.push(format!("<h3>{}</h3>", esc_html(rest)));
        } else if let Some(rest) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
            if !in_list {
                out.push("<ul>".into());
                in_list = true;
            }
            out.push(format!("<li>{}</li>", esc_html(rest)));
        } else {
            if in_list {
                out.push("</ul>".into());
                in_list = false;
            }
            out.push(format!("<p>{}</p>", esc_html(trimmed)));
        }
    }
    if in_code {
        out.push("</code></pre>".into());
    }
    if in_list {
        out.push("</ul>".into());
    }
    let title = esc_html(
        file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Surface"),
    );
    Ok(format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>{title}</title><style>:root{{color-scheme:dark;font:15px/1.55 system-ui,sans-serif;background:#0d1117;color:#e6edf3}}body{{max-width:1080px;margin:0 auto;padding:28px 32px}}pre{{background:#161b22;padding:12px;border-radius:8px;overflow:auto}}</style></head><body>{}</body></html>",
        out.join("\n")
    ))
}

/// 128-bit hex token from the OS CSPRNG, so the served URL can't be guessed.
fn random_token() -> Result<String, String> {
    let mut buf = [0u8; 16];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|e| format!("Failed reading /dev/urandom: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

struct FileServer {
    url: String,
    stop: Arc<AtomicBool>,
}

impl FileServer {
    fn start(file_path: &Path) -> Result<Self, String> {
        let abs = fs::canonicalize(file_path)
            .map_err(|e| format!("Cannot open {}: {e}", file_path.display()))?;
        let dir = abs.parent().unwrap_or(Path::new("/")).to_path_buf();
        let html = render_surface_file_html(&abs)?;
        let token = random_token()?;
        let prefix = format!("/{token}/");
        // Loopback only. The WM container reaches it as host.docker.internal, the same way it
        // reaches a `--url http://127.0.0.1:...` dev server (Docker Desktop forwards host loopback).
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| format!("Failed binding surface file server: {e}"))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let _ = listener.set_nonblocking(true);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let prefix_bg = prefix.clone();
        thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path_raw = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/")
                            .split('?')
                            .next()
                            .unwrap_or("/");
                        if let Some(rel) = path_raw.strip_prefix(&prefix_bg) {
                            if rel.is_empty() || rel == "index.html" {
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    html.len()
                                );
                                let _ = stream.write_all(resp.as_bytes());
                                let _ = stream.write_all(html.as_bytes());
                            } else {
                                // Sibling assets (css, images) of the file are served; canonicalize
                                // resolves `..` and symlinks so nothing outside its folder is.
                                let cand = fs::canonicalize(dir.join(rel)).ok()
                                    .filter(|c| c.starts_with(&dir) && c.is_file());
                                if let Some(cand) = cand {
                                    if let Ok(bytes) = fs::read(&cand) {
                                        let resp = format!(
                                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                            bytes.len()
                                        );
                                        let _ = stream.write_all(resp.as_bytes());
                                        let _ = stream.write_all(&bytes);
                                    }
                                } else {
                                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nNot found");
                                }
                            }
                        } else {
                            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nNot found");
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            url: format!("http://127.0.0.1:{port}{prefix}"),
            stop,
        })
    }
}

impl Drop for FileServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

const WM_ACT_USAGE: &str = "wm-act look | click <x> <y> | double-click <x> <y> | right-click <x> <y> | move <x> <y> | drag <x1> <y1> <x2> <y2> | type \"<text>\" [--enter] | key <combo> | scroll <x> <y> <dy> [dx] | wait [ms]   (clicks/drags take --mods ctrl|shift|alt|super, e.g. --mods ctrl; type enters text literally, use key Return for a new line)";

/// Ops the blind actor may use: only what a person at the screen can do (see, point, type).
/// Compositor introspection/control (`windows`, `status`, `focus`/`close`/`resize` by id,
/// `layout`, ...) would let the actor bypass the UI it is supposed to be testing.
const ACTOR_OPS: [&str; 10] = [
    "look", "click", "double-click", "right-click", "move", "drag", "scroll", "type", "key", "wait",
];

const SURFACE_FRAME_MAX_W: u32 = 960;

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() >= 24 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    None
}

fn scale_action_coords(p: &mut Value, scale_x: f64, scale_y: f64) {
    if (scale_x - 1.0).abs() < 0.001 && (scale_y - 1.0).abs() < 0.001 {
        return;
    }
    let Some(obj) = p.as_object_mut() else {
        return;
    };
    for key in ["x", "x1", "x2"] {
        if let Some(v) = obj.get(key).and_then(|v| v.as_f64()) {
            obj.insert(key.into(), json!((v * scale_x).round()));
        }
    }
    for key in ["y", "y1", "y2"] {
        if let Some(v) = obj.get(key).and_then(|v| v.as_f64()) {
            obj.insert(key.into(), json!((v * scale_y).round()));
        }
    }
}

fn run_wm_act_client(args: &[String]) -> ! {
    if args.len() < 2 {
        eprintln!("Usage: blind-check wm-act <iso-dir> <action> [args...]\n{WM_ACT_USAGE}");
        process::exit(2);
    }
    let iso_dir = PathBuf::from(&args[0]);
    let op = &args[1];
    let rest = &args[2..];
    if !ACTOR_OPS.contains(&op.as_str()) {
        eprintln!("Unknown action: {op}\n{WM_ACT_USAGE}");
        process::exit(2);
    }
    let action = match parse_action(op, rest) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}\n{WM_ACT_USAGE}");
            process::exit(2);
        }
    };
    let id = format!("act-{}-{}", std::process::id(), now_ms());
    let mut req = action;
    if let Some(obj) = req.as_object_mut() {
        obj.insert("id".into(), json!(id));
        obj.insert("rawOp".into(), json!(op));
    }
    let cmd_file = iso_dir.join("cmd.json");
    let res_file = iso_dir.join("res.json");
    let lock_file = iso_dir.join(".wm-act.lock");
    if fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_file)
        .is_err()
    {
        eprintln!("Another wm-act is in progress; retry after it finishes");
        process::exit(1);
    }
    let tmp_cmd = iso_dir.join("cmd.json.tmp");
    let _ = fs::write(&tmp_cmd, req.to_string());
    let _ = fs::rename(&tmp_cmd, &cmd_file);
    let wait_ms = req.get("ms").and_then(|v| v.as_u64()).unwrap_or(0);
    let deadline = Instant::now() + Duration::from_millis(60_000 + wait_ms);
    let mut exit_code = 1;
    loop {
        if let Ok(raw) = fs::read_to_string(&res_file) {
            if let Ok(reply) = serde_json::from_str::<Value>(&raw) {
                if reply.get("id").and_then(|v| v.as_str()) == Some(id.as_str()) {
                    let _ = fs::remove_file(&res_file);
                    println!("{}", reply);
                    exit_code = if reply.get("ok").and_then(|v| v.as_bool()) == Some(true) { 0 } else { 1 };
                    break;
                }
            }
        }
        if Instant::now() >= deadline {
            eprintln!("Timed out waiting for surface driver");
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    let _ = fs::remove_file(&lock_file);
    process::exit(exit_code);
}

fn write_wm_act_wrapper(bin_dir: &Path, iso_dir: &Path) -> Result<(), String> {
    let self_exe = env::current_exe().map_err(|e| e.to_string())?;
    let script = format!(
        "#!/usr/bin/env sh\nexec {} wm-act {} \"$@\"\n",
        quote_sh(&self_exe.to_string_lossy()),
        quote_sh(&iso_dir.to_string_lossy()),
    );
    let dst = bin_dir.join("wm-act");
    fs::write(&dst, script).map_err(|e| format!("write wm-act: {e}"))?;
    let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o755));
    Ok(())
}

struct SurfaceDriver {
    backend: String,
    view_url: Option<String>,
    stop: Arc<AtomicBool>,
    action_log: Arc<Mutex<Vec<Value>>>,
    spans: Arc<Mutex<Vec<AppSpan>>>,
    container_name: Option<String>,
    runtime_dir: Option<PathBuf>,
    _file_server: Option<FileServer>,
    /// Every frame the actor was shown (`000.png` = Screen 0, then one per action), kept outside
    /// the actor's workspace and moved next to the trace so the journey can be reviewed.
    frames_dir: PathBuf,
}

fn frames_dir_for_run() -> PathBuf {
    let d = env::temp_dir().join(format!("bc-frames-{}-{}", process::id(), now_ms()));
    let _ = fs::create_dir_all(&d);
    d
}

fn spawn_surface_action_relay(
    stop: Arc<AtomicBool>,
    action_log: Arc<Mutex<Vec<Value>>>,
    spans: Arc<Mutex<Vec<AppSpan>>>,
    iso_dir: PathBuf,
    base: String,
    force_human_actor: bool,
    initial_screen_size: (u32, u32),
    frames_dir: PathBuf,
) {
    thread::spawn(move || {
        let cmd_file = iso_dir.join("cmd.json");
        let res_file = iso_dir.join("res.json");
        let cap = iso_dir.join("screen.png");
        let mut seq = 0u64;
        let mut screen_size = initial_screen_size;
        while !stop.load(Ordering::Relaxed) {
            if let Ok(raw) = fs::read_to_string(&cmd_file) {
                let _ = fs::remove_file(&cmd_file);
                let req: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
                let id = req.get("id").cloned().unwrap_or(Value::Null);
                let op = req.get("op").and_then(|v| v.as_str()).unwrap_or("act").to_string();
                let req_detail: String = req.to_string().chars().take(1200).collect();
                action_log.lock().unwrap().push(req.clone());

                seq += 1;
                let parent_span_id = format!("surf-{}-{seq}", std::process::id());
                let act_start_ms = now_ms();
                let act_t0 = Instant::now();
                let mut child_spans: Vec<AppSpan> = Vec::new();
                let mut push_sub = |cat: &str, name: &str, detail: String, s_ms: u64, d_ms: u64, ok: bool| {
                    let sub_id = format!("{parent_span_id}-{}", child_spans.len() + 1);
                    child_spans.push(AppSpan {
                        id: sub_id,
                        parent_id: Some(parent_span_id.clone()),
                        source: "surface:wm".into(),
                        kind: "wm".into(),
                        category: cat.to_string(),
                        name: name.to_string(),
                        detail,
                        start_ms: s_ms,
                        end_ms: s_ms.saturating_add(d_ms),
                        dur_ms: d_ms,
                        ok,
                        pid: None,
                        tokens: None,
                    });
                };

                let reply = (|| -> Result<Value, String> {
                    if op == "windows" {
                        let st = http_get_json(&format!("{base}/state.json"), 8000)?;
                        return Ok(json!({ "ok": true, "windows": st.get("windows").cloned().unwrap_or(json!([])) }));
                    }
                    if op == "wait" {
                        let ms = req.get("ms").and_then(|v| v.as_u64()).unwrap_or(180);
                        thread::sleep(Duration::from_millis(ms));
                    } else if op != "look" {
                        let st = http_get_json(&format!("{base}/state.json"), 8000)?;
                        let frame_seq = st.get("frameSeq").and_then(|v| v.as_u64()).unwrap_or(0);
                        let wm_w = st.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                        let wm_h = st.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                        let mut p = req.clone();
                        let submit_enter = p.get("submit").and_then(|v| v.as_bool()).unwrap_or(false);
                        if let Some(o) = p.as_object_mut() {
                            o.remove("submit");
                            if force_human_actor {
                                o.insert("actor".into(), json!("human"));
                            }
                        }
                        if wm_w > 0 && wm_h > 0 && screen_size.0 > 0 && screen_size.1 > 0 {
                            scale_action_coords(
                                &mut p,
                                f64::from(wm_w) / f64::from(screen_size.0),
                                f64::from(wm_h) / f64::from(screen_size.1),
                            );
                        }
                        let d_start = now_ms();
                        let d_t0 = Instant::now();
                        // agent-wm reports action failures as HTTP 200 + {"ok":false,"error":...}; surface
                        // them to the actor and the trace instead of reporting success.
                        let act_res = http_post_json(&format!("{base}/act"), &p, 12_000).and_then(|v| {
                            if v.get("ok").and_then(|o| o.as_bool()) == Some(false) {
                                Err(v.get("error").and_then(|e| e.as_str()).unwrap_or("action failed").to_string())
                            } else {
                                Ok(v)
                            }
                        });
                        if act_res.is_ok() && submit_enter {
                            let mut enter_req = json!({ "op": "key", "key": "Return" });
                            if force_human_actor {
                                enter_req.as_object_mut().unwrap().insert("actor".into(), json!("human"));
                            }
                            let _ = http_post_json(&format!("{base}/act"), &enter_req, 8000);
                        }
                        push_sub(
                            &format!("wm:act:{op}"),
                            &op,
                            req_detail.clone(),
                            d_start,
                            d_t0.elapsed().as_millis() as u64,
                            act_res.is_ok(),
                        );
                        let act_val = act_res?;
                        let spawned_window = act_val.get("pid").is_some();

                        let w_start = now_ms();
                        let w_t0 = Instant::now();
                        let settle_req = if spawned_window {
                            json!({ "op": "wait_settle", "afterSeq": frame_seq + 1, "requireChange": true, "quietMs": 280, "timeoutMs": 3000 })
                        } else {
                            json!({ "op": "wait_settle", "afterSeq": frame_seq, "requireChange": true, "quietMs": 180, "timeoutMs": 1500 })
                        };
                        let settle_res = http_post_json(&format!("{base}/act"), &settle_req, 8000);
                        let settle_detail = settle_res
                            .as_ref()
                            .map(|v| format!("changed={} settled={}", v["changed"], v["settled"]))
                            .unwrap_or_else(|e| e.clone());
                        push_sub(
                            "wm:wait_settle",
                            "wait_settle",
                            settle_detail,
                            w_start,
                            w_t0.elapsed().as_millis() as u64,
                            settle_res.is_ok(),
                        );
                    }
                    let c_start = now_ms();
                    let c_t0 = Instant::now();
                    let png = http_get_bytes(
                        &format!("{base}/frame.png?max_w={SURFACE_FRAME_MAX_W}"),
                        12_000,
                    )?;
                    if let Some(dim) = png_dimensions(&png) {
                        screen_size = dim;
                    }
                    let bytes_len = png.len();
                    let frame_name = format!("{seq:03}.png");
                    let _ = fs::write(frames_dir.join(&frame_name), &png);
                    fs::write(&cap, png).map_err(|e| e.to_string())?;
                    push_sub(
                        "wm:capture",
                        "frame.png",
                        format!("frame={frame_name} {bytes_len} bytes ({}x{})", screen_size.0, screen_size.1),
                        c_start,
                        c_t0.elapsed().as_millis() as u64,
                        true,
                    );
                    let st = http_get_json(&format!("{base}/state.json"), 8000).unwrap_or(json!({}));
                    Ok(json!({ "ok": true, "screen": "./screen.png", "frameSeq": st.get("frameSeq").cloned().unwrap_or(json!(0)) }))
                })();

                let act_dur = act_t0.elapsed().as_millis() as u64;
                let ok = reply.is_ok();
                let mut out = match reply {
                    Ok(v) => v,
                    Err(e) => {
                        action_log.lock().unwrap().push(json!({ "op": "ERROR", "error": e }));
                        json!({ "ok": false, "error": e })
                    }
                };
                {
                    let mut guard = spans.lock().unwrap();
                    guard.push(AppSpan {
                        id: parent_span_id,
                        parent_id: None,
                        source: "surface:wm".into(),
                        kind: "wm".into(),
                        category: format!("surface:{op}"),
                        name: op,
                        detail: req_detail,
                        start_ms: act_start_ms,
                        end_ms: act_start_ms.saturating_add(act_dur),
                        dur_ms: act_dur,
                        ok,
                        pid: None,
                        tokens: None,
                    });
                    guard.extend(child_spans);
                }
                if let Some(o) = out.as_object_mut() {
                    o.insert("id".into(), id);
                }
                let tmp = iso_dir.join("res.json.tmp");
                let _ = fs::write(&tmp, out.to_string());
                let _ = fs::rename(&tmp, &res_file);
            }
            thread::sleep(Duration::from_millis(20));
        }
    });
}

impl SurfaceDriver {
    fn start(
        iso_dir: &Path,
        url: Option<&str>,
        file: Option<&str>,
        cmd: Option<&str>,
        wm_url: Option<&str>,
        viewport: &str,
        terminal: bool,
        view_port: u16,
    ) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let action_log = Arc::new(Mutex::new(Vec::<Value>::new()));
        let spans = Arc::new(Mutex::new(Vec::<AppSpan>::new()));

        // Mode A: attach directly to a running agent-wm HTTP endpoint (`--wm http://127.0.0.1:8088`)
        if let Some(base_raw) = wm_url {
            let base = base_raw.trim_end_matches('/').to_string();
            let capture_path = iso_dir.join("screen.png");
            let png = http_get_bytes(
                &format!("{base}/frame.png?max_w={SURFACE_FRAME_MAX_W}"),
                12_000,
            )?;
            let dim = png_dimensions(&png).unwrap_or((0, 0));
            let frames_dir = frames_dir_for_run();
            let _ = fs::write(frames_dir.join("000.png"), &png);
            fs::write(&capture_path, png).map_err(|e| format!("write screen.png: {e}"))?;
            spawn_surface_action_relay(
                stop.clone(),
                action_log.clone(),
                spans.clone(),
                iso_dir.to_path_buf(),
                base.clone(),
                true,
                dim,
                frames_dir.clone(),
            );
            return Ok(Self {
                frames_dir,
                backend: "attached".into(),
                view_url: Some(format!("{base}/")),
                stop,
                action_log,
                spans,
                container_name: None,
                runtime_dir: None,
                _file_server: None,
            });
        }

        // Mode B: launch dedicated native or Docker `agent-wm`
        let file_server = match file {
            Some(f) => Some(FileServer::start(Path::new(f))?),
            None => None,
        };
        let target_url = file_server.as_ref().map(|s| s.url.as_str()).or(url);
        let native_bin = env::var("AGENT_WM_BIN").ok().filter(|s| !s.is_empty());
        let effective_url = target_url.map(|u| {
            if native_bin.is_none() {
                rewrite_url_for_docker(u)
            } else {
                u.to_string()
            }
        });
        let launch_cmd = build_surface_launch_cmd(
            effective_url.as_deref(),
            None,
            cmd,
            None,
            viewport,
            terminal,
        )?;
        let use_port = if view_port > 0 {
            view_port
        } else {
            TcpListener::bind(("127.0.0.1", 0))
                .map_err(|e| e.to_string())?
                .local_addr()
                .map_err(|e| e.to_string())?
                .port()
        };

        let (backend, cname, rdir, sock_opt) = if let Some(bin) = native_bin {
            let rd = PathBuf::from(format!("/tmp/blind-wm-{}-{}", std::process::id(), now_ms()));
            fs::create_dir_all(&rd).map_err(|e| e.to_string())?;
            let sock = rd.join("wm.sock");
            let _child = Command::new(&bin)
                .args([
                    "--socket",
                    &sock.to_string_lossy(),
                    "--size",
                    viewport,
                    "--view-port",
                    &use_port.to_string(),
                ])
                .env("XDG_RUNTIME_DIR", &rd)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("spawn {bin}: {e}"))?;
            ("native".to_string(), None, Some(rd), Some(sock))
        } else {
            let cname = format!("blind-wm-{}-{}", std::process::id(), now_ms());
            let image = env::var("PI_SANDBOX_IMAGE")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "pi-sandbox:latest".into());
            let out = Command::new("docker")
                .args([
                    "run",
                    "-d",
                    "--rm",
                    "--name",
                    &cname,
                    "--add-host",
                    "host.docker.internal:host-gateway",
                    "-p",
                    &format!("127.0.0.1:{use_port}:{use_port}"),
                    &image,
                    "agent-wm",
                    "--socket",
                    "/tmp/agent-wm.sock",
                    "--size",
                    viewport,
                    "--view-port",
                    &use_port.to_string(),
                    "--view-host",
                    "0.0.0.0",
                ])
                .output()
                .map_err(|e| format!("docker run: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "docker run failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            ("docker".to_string(), Some(cname), None, None)
        };

        let base = format!("http://127.0.0.1:{use_port}");
        let deadline = Instant::now() + Duration::from_secs(12);
        let init_state = loop {
            if let Ok(st) = http_get_json(&format!("{base}/state.json"), 500) {
                break st;
            }
            if Instant::now() >= deadline {
                if let Some(c) = &cname {
                    let _ = Command::new("docker").args(["rm", "-f", c]).output();
                }
                return Err("Timed out waiting for agent-wm surface readiness".into());
            }
            thread::sleep(Duration::from_millis(100));
        };
        let init_seq = init_state.get("frameSeq").and_then(|v| v.as_u64()).unwrap_or(0);
        if let Some(sock) = &sock_opt {
            let _ = send_wm_rpc(sock, json!({ "op": "spawn", "cmd": launch_cmd }), 8000)?;
        } else {
            let _ = http_post_json(&format!("{base}/act"), &json!({ "op": "spawn", "cmd": launch_cmd }), 8000)?;
        }
        let _ = http_post_json(
            &format!("{base}/act"),
            &json!({ "op": "wait_settle", "afterSeq": init_seq, "requireChange": true, "timeoutMs": 8000 }),
            11_000,
        );
        let png = http_get_bytes(
            &format!("{base}/frame.png?max_w={SURFACE_FRAME_MAX_W}"),
            10_000,
        )?;
        let dim = png_dimensions(&png).unwrap_or((0, 0));
        let frames_dir = frames_dir_for_run();
        let _ = fs::write(frames_dir.join("000.png"), &png);
        fs::write(iso_dir.join("screen.png"), png).map_err(|e| e.to_string())?;

        // Background action relay
        spawn_surface_action_relay(
            stop.clone(),
            action_log.clone(),
            spans.clone(),
            iso_dir.to_path_buf(),
            base.clone(),
            false,
            dim,
            frames_dir.clone(),
        );

        Ok(Self {
            frames_dir,
            backend,
            view_url: (view_port > 0).then(|| format!("{base}/")),
            stop,
            action_log,
            spans,
            container_name: cname,
            runtime_dir: rdir,
            _file_server: file_server,
        })
    }
}

impl Drop for SurfaceDriver {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = fs::remove_dir_all(&self.frames_dir); // no-op once moved next to the trace
        if let Some(cname) = &self.container_name {
            let _ = Command::new("docker").args(["rm", "-f", cname]).output();
        }
        if let Some(rd) = &self.runtime_dir {
            let _ = fs::remove_dir_all(rd);
        }
    }
}

fn find_file_containing(dir: &Path, needle: &str, depth: usize) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let entries = fs::read_dir(dir).ok()?;
    for ent in entries.flatten() {
        let p = ent.path();
        if p.is_dir() {
            if let Some(found) = find_file_containing(&p, needle, depth - 1) {
                return Some(found);
            }
        } else if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
            if name.contains(needle) && name.ends_with(".jsonl") {
                return Some(p);
            }
        }
    }
    None
}

/// Private CODEX_HOME for the blind actor holding only credentials, so the user's global
/// AGENTS.md, skills, plugins, memories and hooks (incl. agent-harness's own SessionStart
/// snapshot) never leak into a "zero-context" trial. Lives outside the actor's workspace so
/// `auth.json` is not visible to it.
fn isolated_codex_home() -> Option<PathBuf> {
    let real = env::var("CODEX_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".codex"));
    let dir = env::temp_dir().join(format!("cx-home-{}-{}", process::id(), now_ms()));
    fs::create_dir_all(&dir).ok()?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    for f in ["auth.json", "models_cache.json"] {
        if real.join(f).is_file() {
            let _ = fs::copy(real.join(f), dir.join(f));
        }
    }
    let _ = fs::set_permissions(dir.join("auth.json"), fs::Permissions::from_mode(0o600));
    Some(dir)
}

/// Move the Claude Code transcript of a blind actor session out of the user's
/// `~/.claude/projects` (keeps their resume list clean) into `dest` for per-call profiling.
/// Only touches the project folder Claude derived from this trial's own workspace path.
fn harvest_claude_transcript(session_id: &str, iso_dir: &Path, dest: &Path) -> bool {
    if session_id.is_empty() {
        return false;
    }
    let cfg = env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".claude"));
    let Some(ws_name) = iso_dir.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return false;
    };
    let Ok(rd) = fs::read_dir(cfg.join("projects")) else { return false };
    for proj in rd.flatten().map(|e| e.path()) {
        if !proj.file_name().is_some_and(|n| n.to_string_lossy().ends_with(&ws_name)) {
            continue;
        }
        let src = proj.join(format!("{session_id}.jsonl"));
        if src.is_file() && fs::copy(&src, dest).is_ok() {
            let _ = fs::remove_dir_all(&proj);
            return true;
        }
    }
    false
}

/// Move a Codex rollout transcript for `thread_id` out of `$CODEX_HOME/sessions` into `dest`
/// so we capture lossless per-API-call `token_count` and `view_image` telemetry without
/// cluttering the user's interactive Codex history.
fn harvest_codex_rollout(thread_id: &str, dest: &Path, codex_home: &Path) -> bool {
    if thread_id.is_empty() {
        return false;
    }
    let sessions_dir = codex_home.join("sessions");
    let Some(src) = find_file_containing(&sessions_dir, thread_id, 5) else {
        return false;
    };
    if fs::copy(&src, dest).is_ok() {
        let _ = fs::remove_file(&src);
        return true;
    }
    false
}

fn build_headless_cmd(
    runtime: &str,
    model: &str,
    prompt: &str,
    initial_image: Option<&Path>,
) -> (String, Vec<String>) {
    match runtime {
        "codex" => {
            let mut args = vec![
                "exec".into(),
                "--json".into(),
                "--skip-git-repo-check".into(),
                "--ignore-user-config".into(),
                "-c".into(),
                "model_reasoning_effort=\"low\"".into(),
                "-c".into(),
                "model_reasoning_summary=\"detailed\"".into(),
                "--dangerously-bypass-approvals-and-sandbox".into(),
            ];
            if !model.is_empty() {
                args.push("-m".into());
                args.push(model.into());
            }
            if let Some(img) = initial_image {
                args.push("-i".into());
                args.push(img.to_string_lossy().into_owned());
            }
            args.push("--".into());
            args.push(prompt.into());
            ("codex".into(), args)
        }
        "claude" => {
            let mut args = vec![
                "-p".into(),
                prompt.into(),
                "--output-format".into(),
                "json".into(),
                "--dangerously-skip-permissions".into(),
                // Zero-context actor: no user/project/local settings (so no ~/.claude/CLAUDE.md,
                // no user hooks incl. agent-harness SessionStart) and no user/claude.ai MCP servers.
                // (--bare would also skip keychain reads and break OAuth logins.)
                "--setting-sources".into(),
                "".into(),
                "--strict-mcp-config".into(),
            ];
            if !model.is_empty() {
                args.push("--model".into());
                args.push(model.into());
            }
            ("claude".into(), args)
        }
        "pi" => {
            let mut args = vec!["--print".into(), "--json".into()];
            if !model.is_empty() {
                args.push("--model".into());
                args.push(model.into());
            }
            args.push(prompt.into());
            ("pi".into(), args)
        }
        "gemini" => ("gemini".into(), vec!["-p".into(), prompt.into()]),
        "opencode" => ("opencode".into(), vec!["run".into(), prompt.into()]),
        _ => {
            let mut args = vec![
                "-p".into(),
                prompt.into(),
                "--output-format".into(),
                "json".into(),
                "--dangerously-skip-permissions".into(),
            ];
            if !model.is_empty() {
                args.push("--model".into());
                args.push(model.into());
            }
            ("agy".into(), args)
        }
    }
}

fn extract_report_json(text: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
        if v.is_object() {
            return Some(v);
        }
    }
    // Scan fenced ```json blocks from last to first
    for part in text.rsplit("```json") {
        if let Some((block, _)) = part.split_once("```") {
            if let Ok(v) = serde_json::from_str::<Value>(block.trim()) {
                if v.is_object() {
                    return Some(v);
                }
            }
        }
    }
    // Fallback: balanced `{...}` scan from last `{`
    let bytes = text.as_bytes();
    for start in (0..bytes.len()).rev() {
        if bytes[start] != b'{' {
            continue;
        }
        let mut depth = 0i32;
        let mut in_str = false;
        let mut esc = false;
        for (i, &b) in bytes[start..].iter().enumerate() {
            if esc {
                esc = false;
                continue;
            }
            if b == b'\\' && in_str {
                esc = true;
                continue;
            }
            if b == b'"' {
                in_str = !in_str;
            } else if !in_str {
                if b == b'{' {
                    depth += 1;
                } else if b == b'}' {
                    depth -= 1;
                    if depth == 0 {
                        if let Ok(v) = serde_json::from_str::<Value>(&text[start..=start + i]) {
                            if v.is_object() {
                                return Some(v);
                            }
                        }
                        break;
                    }
                }
            }
        }
    }
    None
}

fn parse_headless_output(runtime: &str, stdout: &str) -> (String, String, TokenUsage, usize, usize, Vec<(u64, String)>) {
    let mut text = String::new();
    let mut session_id = String::new();
    let mut tokens = TokenUsage::default();
    let mut tool_calls = 0usize;
    let mut failed_cmds = 0usize;
    let mut reasoning: Vec<(u64, String)> = Vec::new();

    if runtime == "codex" {
        for line in stdout.lines() {
            let Ok(v) = serde_json::from_str::<Value>(line.trim()) else { continue };
            match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                "thread.started" => {
                    if let Some(tid) = v.get("thread_id").and_then(|s| s.as_str()) {
                        session_id = tid.to_string();
                    }
                }
                "item.completed" => {
                    if let Some(item) = v.get("item") {
                        match item.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                            "command_execution" => {
                                tool_calls += 1;
                                if item.get("exit_code").and_then(|c| c.as_i64()).unwrap_or(0) != 0 {
                                    failed_cmds += 1;
                                }
                            }
                            "reasoning" => {
                                if let Some(t) = item.get("text").and_then(|s| s.as_str()) {
                                    reasoning.push((0, t.to_string()));
                                }
                            }
                            "agent_message" => {
                                if let Some(t) = item.get("text").and_then(|s| s.as_str()) {
                                    text = t.to_string();
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "turn.completed" => {
                    if let Some(u) = v.get("usage") {
                        let norm = TokenUsage::from_openai_raw(
                            u.get("input_tokens").and_then(|n| n.as_u64()).unwrap_or(0),
                            u.get("cached_input_tokens").and_then(|n| n.as_u64()).unwrap_or(0),
                            u.get("output_tokens").and_then(|n| n.as_u64()).unwrap_or(0),
                            u.get("reasoning_output_tokens").and_then(|n| n.as_u64()).unwrap_or(0),
                        );
                        tokens.add_assign(&norm);
                    }
                }
                _ => {}
            }
        }
    } else if let Ok(v) = serde_json::from_str::<Value>(stdout.trim()) {
        text = v
            .get("response")
            .or_else(|| v.get("result"))
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        session_id = v
            .get("session_id")
            .or_else(|| v.get("sessionId"))
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        if let Some(u) = v.get("usage") {
            // Claude reports cache writes separately; they are fresh (uncached) input too.
            tokens.input = u.get("input_tokens").and_then(|n| n.as_u64()).unwrap_or(0)
                + u.get("cache_creation_input_tokens").and_then(|n| n.as_u64()).unwrap_or(0);
            tokens.cached = u.get("cache_read_input_tokens").and_then(|n| n.as_u64()).unwrap_or(0);
            tokens.output = u.get("output_tokens").and_then(|n| n.as_u64()).unwrap_or(0);
        }
    }
    if text.is_empty() {
        text = stdout.to_string();
    }
    (text, session_id, tokens, tool_calls, failed_cmds, reasoning)
}

fn main() {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    if raw_args.first().map(String::as_str) == Some("wm-act") {
        run_wm_act_client(&raw_args[1..]);
    }
    if raw_args.is_empty() || raw_args.iter().any(|a| a == "-h" || a == "--help") {
        print_help();
        process::exit(0);
    }

    let mode = raw_args[0].as_str();
    match mode {
        "ui" => {
            eprintln!("Mode \"ui\" was retired. Use `blind-check surface --url <url> --task \"...\"` for a pixel-only blind trial.");
            process::exit(2);
        }
        "repo" => {
            eprintln!("Mode \"repo\" was retired (subjective LLM code review is unreliable). Run deterministic tests (`npm test`) or `blind-check user --dir <repo>` for an interactive black-box trial.");
            process::exit(2);
        }
        "artifact" => {
            eprintln!("Mode \"artifact\" was retired (subjective LLM document critique is unreliable). Use `blind-check surface --file <path.html|md> --task \"...\"` to test a rendered deliverable as a zero-context user.");
            process::exit(2);
        }
        "surface" | "user" => {}
        other => {
            eprintln!("Unknown mode \"{other}\". Expected one of: surface, user. Run `blind-check --help`.");
            process::exit(2);
        }
    }

    let as_json_early = raw_args.iter().any(|a| a == "--json");
    let mut tasks: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    let mut cmd_path = String::new();
    let mut terminal = false;
    let mut view_port: u16 = 0;
    let mut fixtures_dir = String::new();
    let mut url = String::new();
    let mut wm_url = String::new();
    let mut repo_dir = String::new();
    let mut requested_rt = String::new();
    let mut requested_model = String::new();
    let mut timeout_sec: u64 = 180;
    let mut viewport = "1280x800".to_string();
    let mut verify_cmd = String::new();
    let mut optimal_steps: usize = 0;
    let mut as_json = false;
    let mut dry_run = false;

    let mut i = 1;
    while i < raw_args.len() {
        let a = raw_args[i].as_str();
        let next_val = |idx: &mut usize, flag: &str| -> String {
            *idx += 1;
            match raw_args.get(*idx) {
                Some(v) => v.clone(),
                None => {
                    eprintln!("Missing value for {flag}");
                    process::exit(2);
                }
            }
        };
        match a {
            "--cmd" => cmd_path = next_val(&mut i, a),
            "--terminal" => terminal = true,
            "--view-port" => {
                let v = next_val(&mut i, a);
                view_port = v.parse::<u16>().unwrap_or_else(|_| {
                    eprintln!("--view-port requires a port from 0 to 65535");
                    process::exit(2);
                });
            }
            "--fixtures" => fixtures_dir = next_val(&mut i, a),
            "--url" => url = next_val(&mut i, a),
            "--wm" => wm_url = next_val(&mut i, a),
            "--dir" => repo_dir = next_val(&mut i, a),
            "--file" => files.push(next_val(&mut i, a)),
            "--task" => tasks.push(next_val(&mut i, a)),
            "--tasks-file" => {
                let tf = next_val(&mut i, a);
                if !Path::new(&tf).is_file() {
                    let msg = format!("Tasks file not found: {tf}");
                    if as_json_early {
                        println!("{}", json!({ "ok": false, "error": msg }));
                    } else {
                        eprintln!("{msg}");
                    }
                    process::exit(2);
                }
                let raw = fs::read_to_string(&tf).unwrap_or_default();
                let spec: Value = serde_json::from_str(&raw).unwrap_or_else(|e| {
                    let msg = format!("Invalid JSON in tasks file \"{tf}\": {e}");
                    if as_json_early {
                        println!("{}", json!({ "ok": false, "error": msg }));
                    } else {
                        eprintln!("{msg}");
                    }
                    process::exit(2);
                });
                if let Some(arr) = spec.get("tasks").and_then(|v| v.as_array()) {
                    for t in arr {
                        if let Some(s) = t.as_str() {
                            tasks.push(s.to_string());
                        } else if let Some(s) = t.get("prompt").and_then(|p| p.as_str()) {
                            tasks.push(s.to_string());
                        }
                    }
                }
            }
            "--runtime" => requested_rt = next_val(&mut i, a),
            "--model" => requested_model = next_val(&mut i, a),
            "--timeout" => {
                timeout_sec = next_val(&mut i, a).parse::<u64>().unwrap_or(180).max(10);
            }
            "--viewport" => viewport = next_val(&mut i, a),
            "--verify-cmd" => verify_cmd = next_val(&mut i, a),
            "--optimal-steps" => {
                optimal_steps = next_val(&mut i, a).parse::<usize>().unwrap_or(0);
            }
            "--cold-comprehension" => {}
            "--json" => as_json = true,
            "--dry-run" => dry_run = true,
            other => {
                eprintln!("Unknown option: {other}");
                process::exit(2);
            }
        }
        i += 1;
    }

    if !requested_rt.is_empty() && !VALID_RUNTIMES.contains(&requested_rt.as_str()) {
        eprintln!("Unknown runtime \"{requested_rt}\". Available: {}", VALID_RUNTIMES.join(", "));
        process::exit(2);
    }

    let (runtime, model, caller_runtime, selection_reason) = select_consumer_runtime(
        (!requested_rt.is_empty()).then_some(requested_rt.as_str()),
        (!requested_model.is_empty()).then_some(requested_model.as_str()),
    );

    if mode == "surface" {
        if files.len() > 1 {
            eprintln!("surface mode accepts at most one --file <path>");
            process::exit(2);
        }
        if let Err(e) = build_surface_launch_cmd(
            (!url.is_empty()).then_some(url.as_str()),
            files.first().map(String::as_str),
            (!cmd_path.is_empty()).then_some(cmd_path.as_str()),
            (!wm_url.is_empty()).then_some(wm_url.as_str()),
            &viewport,
            terminal,
        ) {
            eprintln!("{e}");
            process::exit(2);
        }
        if tasks.is_empty() {
            eprintln!("surface mode requires --task \"<what a real user should accomplish using this>\" (or --tasks-file <json>)");
            process::exit(2);
        }
    } else {
        if repo_dir.is_empty() {
            repo_dir = env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| ".".into());
        }
        if !Path::new(&repo_dir).exists() {
            eprintln!("--dir not found: {repo_dir}");
            process::exit(2);
        }
        if tasks.is_empty() {
            tasks.push("Exercise the software in `./app` strictly through its public surface (CLI `--help` & commands, public library imports/calls, or HTTP endpoints) as a first-time user running 3–6 realistic workflows: happy path, messy/corrupt/boundary inputs, state persistence, and invalid-argument handling.".into());
            tasks.push("Report ONLY failures you ACTUALLY REPRODUCED by executing real commands against `./app` and observing broken output, data loss/corruption, crashes, or broken exit codes.".into());
        }
    }

    let iso_dir = env::temp_dir().join(format!("workspace-{}-{}", std::process::id(), now_ms()));
    let bin_dir = iso_dir.join("bin");
    if let Err(e) = fs::create_dir_all(&bin_dir) {
        eprintln!("blind-check error: {e}");
        process::exit(1);
    }

    let mut driver: Option<SurfaceDriver> = None;
    let surface_instructions = if mode == "user" {
        let app_dst = iso_dir.join("app");
        if let Err(e) = copy_app_surface(Path::new(&repo_dir), &app_dst) {
            let _ = fs::remove_dir_all(&iso_dir);
            eprintln!("blind-check error: {e}");
            process::exit(1);
        }
        if !fixtures_dir.is_empty() && Path::new(&fixtures_dir).exists() {
            let _ = copy_dir_filtered(Path::new(&fixtures_dir), &iso_dir.join("fixtures"));
        }
        let brief = build_surface_brief_md(&app_dst);
        format!(
            "Act as a real, zero-context external user trying out the software in `./app` for the first time.\n1. Interact ONLY through the public surface.\n2. Run 3–6 focused commands covering normal usage, boundary inputs, and invalid arguments.\n3. Record only failures you ACTUALLY REPRODUCED with exact `reproCommand` and `observed` output.\n4. Work ONLY inside `./app` and this workspace.\n\n--- BEGIN SURFACE_BRIEF.md ---\n{brief}\n--- END SURFACE_BRIEF.md ---"
        )
    } else {
        let _ = write_wm_act_wrapper(&bin_dir, &iso_dir);
        if !dry_run {
            match SurfaceDriver::start(
                &iso_dir,
                (!url.is_empty()).then_some(url.as_str()),
                files.first().map(String::as_str),
                (!cmd_path.is_empty()).then_some(cmd_path.as_str()),
                (!wm_url.is_empty()).then_some(wm_url.as_str()),
                &viewport,
                terminal,
                view_port,
            ) {
                Ok(d) => {
                    if let Some(vu) = &d.view_url {
                        eprintln!("Live surface viewer: {vu}");
                    }
                    driver = Some(d);
                }
                Err(e) => {
                    let _ = fs::remove_dir_all(&iso_dir);
                    eprintln!("blind-check error: {e}");
                    process::exit(1);
                }
            }
        }
        format!(
            "Screen 0 is attached (also saved at ./screen.png). Use only wm-act to interact.\n{WM_ACT_USAGE}\nRead ./screen.png again after actions to verify visual changes. Think aloud as in a usability test: before each action, say in one short sentence what you are looking for or expect to happen. Never inspect the DOM, source, git history, developer tools, or backend."
        )
    };

    let task_block: String = tasks
        .iter()
        .enumerate()
        .map(|(idx, t)| format!("{}. {t}", idx + 1))
        .collect::<Vec<_>>()
        .join("\n");
    let schema = if mode == "surface" {
        r#"{"coldComprehension":"what Screen 0 communicated before any action","outcomes":["what you observed on screen for each goal"],"blockers":["concrete errors, missing results, or broken states observed on screen, or []"]}"#
    } else {
        r#"{"surface":"cli|library|package","workflowsTried":[{"goal":"...","command":"...","outcome":"pass|fail"}],"reproducedFailures":[{"title":"short user-visible failure","severity":"blocking|minor","reproCommand":"exact command run in ./app","observed":"exact observed output/exit code/corrupted data","expected":"what a real user expects"}]}"#
    };
    let prompt = format!(
        "You are a first-time user using this for its intended purpose.\n{surface_instructions}\n\nWork toward every goal below using ONLY the exposed surface, then end with a single valid JSON block with exact keys:\n```json\n{schema}\n```\n\nGoals:\n{task_block}"
    );

    if dry_run {
        let mut out = json!({
            "ok": true,
            "dryRun": true,
            "mode": mode,
            "runtime": runtime,
            "model": model,
            "selectionReason": selection_reason,
            "tasksCount": tasks.len(),
            "isolatedWorkspace": iso_dir,
            "promptPreview": prompt.chars().take(420).collect::<String>(),
        });
        if let Some(cr) = caller_runtime {
            out.as_object_mut().unwrap().insert("callerRuntime".into(), json!(cr));
        }
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        let _ = fs::remove_dir_all(&iso_dir);
        process::exit(0);
    }

    let initial_image = (mode == "surface" && iso_dir.join("screen.png").is_file())
        .then(|| iso_dir.join("screen.png"));
    let (cmd_bin, cmd_args) =
        build_headless_cmd(&runtime, &model, &prompt, initial_image.as_deref());
    let t0_ms = now_ms();
    let t0 = Instant::now();
    let env_path = env::var("PATH").unwrap_or_default();
    let local_bin = home_dir().join(".local/bin");
    let full_path = format!("{}:{}:{}", bin_dir.display(), local_bin.display(), env_path);

    let actor_codex_home = (runtime == "codex").then(isolated_codex_home).flatten();
    let mut actor_cmd = Command::new(&cmd_bin);
    if let Some(h) = &actor_codex_home {
        actor_cmd.env("CODEX_HOME", h);
    }
    let mut child = match actor_cmd
        .args(&cmd_args)
        .current_dir(&iso_dir)
        .env("PATH", full_path)
        .env("AGENT_HARNESS_ROLE", format!("blind-check ({mode})"))
        .env("AGENT_HARNESS_SESSION_KIND", "verifier")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            drop(driver);
            let _ = fs::remove_dir_all(&iso_dir);
            if let Some(h) = &actor_codex_home {
                let _ = fs::remove_dir_all(h);
            }
            eprintln!("blind-check error: failed launching {cmd_bin}: {e}");
            process::exit(1);
        }
    };

    let stdout_pipe = child.stdout.take().unwrap();
    let stderr_pipe = child.stderr.take().unwrap();
    let streamed = Arc::new(Mutex::new(Vec::<(u64, String)>::new()));
    let streamed_bg = streamed.clone();
    let out_handle = thread::spawn(move || {
        let mut all = String::new();
        let reader = BufReader::new(stdout_pipe);
        for line in reader.lines().flatten() {
            streamed_bg.lock().unwrap().push((now_ms(), line.clone()));
            all.push_str(&line);
            all.push('\n');
        }
        all
    });
    let err_handle = thread::spawn(move || {
        let mut s = String::new();
        let mut r = stderr_pipe;
        let _ = r.read_to_string(&mut s);
        s
    });

    let deadline = Instant::now() + Duration::from_secs(timeout_sec);
    let mut timed_out = false;
    let exit_code = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code().unwrap_or(1),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break 124;
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break 1,
        }
    };
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    let elapsed_ms = t0.elapsed().as_millis() as u64;

    let (parsed_text, session_id, tokens, tool_calls, failed_cmds, reasoning) =
        parse_headless_output(&runtime, &stdout);
    let report = extract_report_json(&parsed_text);

    // Optional deterministic --verify-cmd
    let external_verify = if !verify_cmd.is_empty() {
        let v_out = Command::new("bash")
            .args(["-lc", &verify_cmd])
            .current_dir(&iso_dir)
            .env("BLIND_CHECK_ISO_DIR", &iso_dir)
            .output();
        match v_out {
            Ok(o) => {
                let code = o.status.code().unwrap_or(1);
                let combined = format!(
                    "{}{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                );
                Some((code == 0, code, combined.trim().to_string()))
            }
            Err(e) => Some((false, 1, e.to_string())),
        }
    } else {
        None
    };

    let action_log = driver
        .as_ref()
        .map(|d| d.action_log.lock().unwrap().clone())
        .unwrap_or_default();
    let failed_actions = if !action_log.is_empty() {
        action_log
            .iter()
            .filter(|a| a.get("op").and_then(|v| v.as_str()) == Some("ERROR"))
            .count()
    } else {
        failed_cmds
    };
    let total_actions = if !action_log.is_empty() {
        action_log
            .iter()
            .filter(|a| a.get("op").and_then(|v| v.as_str()) != Some("ERROR"))
            .count()
    } else {
        tool_calls
    };
    let mut repeated_actions = 0usize;
    for w in action_log.windows(2) {
        if w[0] == w[1] {
            repeated_actions += 1;
        }
    }

    // Persist objective trace JSONL + standalone HTML flamechart into ~/.agent-harness/blind-traces/
    let traces_dir = harness_home().join("blind-traces");
    let _ = fs::create_dir_all(&traces_dir);
    let trace_id = format!("{}-{}-{}", mode, runtime, now_ms());
    let trace_jsonl = traces_dir.join(format!("{trace_id}.jsonl"));
    let flame_html = traces_dir.join(format!("{trace_id}.html"));
    if let Some(d) = driver.as_ref() {
        let dest = traces_dir.join(&trace_id);
        if fs::rename(&d.frames_dir, &dest).is_err() {
            let _ = fs::create_dir_all(&dest);
            if let Ok(rd) = fs::read_dir(&d.frames_dir) {
                for e in rd.flatten() {
                    let _ = fs::copy(e.path(), dest.join(e.file_name()));
                }
            }
            let _ = fs::remove_dir_all(&d.frames_dir);
        }
    }
    let harvested_rollout = match runtime.as_str() {
        "codex" => actor_codex_home
            .as_deref()
            .is_some_and(|h| harvest_codex_rollout(&session_id, &trace_jsonl, h)),
        "claude" => harvest_claude_transcript(&session_id, &iso_dir, &trace_jsonl),
        _ => false,
    };
    if let Some(h) = &actor_codex_home {
        let _ = fs::remove_dir_all(h);
    }
    if !harvested_rollout {
        let evs = streamed.lock().unwrap();
        if let Ok(mut f) = fs::File::create(&trace_jsonl) {
            for (ts, line) in evs.iter() {
                if let Ok(mut v) = serde_json::from_str::<Value>(line) {
                    if let Some(o) = v.as_object_mut() {
                        o.entry("_ts".to_string()).or_insert_with(|| json!(ts));
                    }
                    let _ = writeln!(f, "{v}");
                }
            }
        }
    }
    let surface_spans = driver
        .as_ref()
        .map(|d| d.spans.lock().unwrap().clone())
        .unwrap_or_default();
    for s in &surface_spans {
        harness_core::spans::append_span(s);
    }
    let mut prof = if fs::metadata(&trace_jsonl).is_ok_and(|m| m.len() > 2) {
        profile_session_unified_with_extra(&trace_jsonl, &trace_id, &runtime, &surface_spans)
    } else {
        let mut fallback_spans = vec![AppSpan {
            id: format!("bc-run-{trace_id}"),
            parent_id: None,
            source: format!("agent:{runtime}"),
            kind: "llm".into(),
            category: if model.is_empty() { runtime.clone() } else { model.clone() },
            name: runtime.clone(),
            detail: tasks.first().cloned().unwrap_or_default().chars().take(180).collect(),
            start_ms: t0_ms,
            end_ms: t0_ms.saturating_add(elapsed_ms),
            dur_ms: elapsed_ms,
            ok: exit_code == 0,
            pid: None,
            tokens: (tokens.total() > 0).then_some(tokens.clone()),
        }];
        fallback_spans.extend(surface_spans.clone());
        let wm_ms: u64 = surface_spans
            .iter()
            .filter(|s| s.parent_id.is_none())
            .map(|s| s.dur_ms)
            .sum();
        UnifiedProfile {
            title: format!("blind-check ({mode}) [{runtime}]"),
            source_id: trace_id.clone(),
            runtime: runtime.clone(),
            start_ms: t0_ms,
            end_ms: t0_ms.saturating_add(elapsed_ms),
            wall_ms: elapsed_ms,
            total_tokens: tokens.clone(),
            token_breakdown: TokenBreakdown {
                api_calls: 1,
                fresh_input: tokens.input,
                cached_replay: tokens.cached,
                output: tokens.output,
                reasoning: tokens.reasoning,
                total: tokens.total(),
                ..TokenBreakdown::default()
            },
            error_count: failed_actions,
            breakdown_ms: BreakdownMs {
                llm: elapsed_ms.saturating_sub(wm_ms),
                wm: wm_ms,
                ..BreakdownMs::default()
            },
            journey: harness_core::profile::build_journey(&fallback_spans, t0_ms),
            spans: fallback_spans,
            top_slow_spans: Vec::new(),
        }
    };
    if prof.spans.is_empty() && elapsed_ms > 0 {
        // Non-streaming runtime (e.g. single JSON blob): synthesize outer LLM + surface spans
        let mut spans = vec![AppSpan {
            id: format!("bc-run-{trace_id}"),
            parent_id: None,
            source: format!("agent:{runtime}"),
            kind: "llm".into(),
            category: if model.is_empty() { runtime.clone() } else { model.clone() },
            name: runtime.clone(),
            detail: tasks.first().cloned().unwrap_or_default().chars().take(180).collect(),
            start_ms: t0_ms,
            end_ms: t0_ms.saturating_add(elapsed_ms),
            dur_ms: elapsed_ms,
            ok: exit_code == 0,
            pid: None,
            tokens: (tokens.total() > 0).then_some(tokens.clone()),
        }];
        spans.extend(surface_spans.clone());
        prof.start_ms = t0_ms;
        prof.end_ms = t0_ms.saturating_add(elapsed_ms);
        prof.wall_ms = elapsed_ms;
        prof.breakdown_ms.llm = elapsed_ms;
        prof.total_tokens = tokens.clone();
        prof.spans = spans;
        prof.journey = harness_core::profile::build_journey(&prof.spans, t0_ms);
    }
    let _ = fs::write(&flame_html, render_profile_html(&prof));

    let rec = BlindTraceRecord {
        session_id: if session_id.is_empty() { trace_id.clone() } else { session_id },
        runtime: runtime.clone(),
        model: model.clone(),
        mode: mode.into(),
        exit_code,
        elapsed_ms,
        actions: total_actions,
        failed_actions,
        repeated_actions,
        tokens_total: tokens.total(),
        task_preview: tasks.first().cloned().unwrap_or_default().chars().take(120).collect(),
        trace_jsonl_path: trace_jsonl.to_string_lossy().into_owned(),
        flamegraph_path: flame_html.to_string_lossy().into_owned(),
    };
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(traces_dir.join("index.jsonl"))
    {
        if let Ok(line) = serde_json::to_string(&rec) {
            let _ = writeln!(f, "{line}");
        }
    }

    let eff = if optimal_steps > 0 && total_actions > 0 {
        Some((optimal_steps as f64 / total_actions as f64).min(1.0))
    } else {
        None
    };
    let ext_ok = external_verify.as_ref().is_none_or(|(p, _, _)| *p);
    let exit_zero = exit_code == 0 && ext_ok;

    if as_json {
        let mut out = json!({
            "mode": mode,
            "runtime": runtime,
            "model": model,
            "selectionReason": selection_reason,
            "elapsedMs": elapsed_ms,
            "exitCode": exit_code,
            "timedOut": timed_out,
            "usage": tokens,
            "tokenBreakdown": prof.token_breakdown,
            // What the actor saw, said, did and caused, step by step (frames in `trace.framesDir`).
            "journey": prof.journey,
            "metrics": {
                "totalGoals": tasks.len(),
                "totalActions": total_actions,
                "failedActions": failed_actions,
                "repeatedActions": repeated_actions,
                "tokensTotal": tokens.total(),
                "efficiencyRatio": eff,
                "elapsedMs": elapsed_ms,
            },
            "trace": {
                "flamegraphPath": flame_html,
                "framesDir": traces_dir.join(&trace_id),
                "traceJsonlPath": trace_jsonl,
                "reasoningSteps": reasoning.len(),
            },
            "report": report,
        });
        if let Some(d) = &driver {
            out.as_object_mut().unwrap().insert(
                "surface".into(),
                json!({
                    "backend": d.backend,
                    "viewUrl": d.view_url,
                    "actionsCount": action_log.len(),
                    "actionLog": action_log,
                }),
            );
        }
        if let Some((passed, code, output)) = &external_verify {
            out.as_object_mut().unwrap().insert(
                "externalVerify".into(),
                json!({ "passed": passed, "exitCode": code, "output": output }),
            );
        }
        if report.is_none() {
            let tail: String = if !parsed_text.is_empty() { &parsed_text } else { &stderr }
                .chars()
                .rev()
                .take(1000)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            out.as_object_mut().unwrap().insert("rawTail".into(), json!(tail));
        }
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
    } else {
        println!(
            "blind-check ({mode}) | {:.1}s | tok={} | actions={} (err={}, repeat={}) | runtime={} model={}",
            elapsed_ms as f64 / 1000.0,
            tokens.total(),
            total_actions,
            failed_actions,
            repeated_actions,
            runtime,
            if model.is_empty() { "default" } else { &model }
        );
        println!("  Flamechart: {}", flame_html.display());
        if !prof.journey.is_empty() {
            println!("  Journey ({} steps; frames in {}):", prof.journey.len().saturating_sub(1), traces_dir.join(&trace_id).display());
            for st in &prof.journey {
                for t in &st.thoughts {
                    println!("    {:>6} 💭 {}", "", t.chars().take(160).collect::<String>());
                }
                println!("    {:>5.1}s ▶ {}", st.offset_ms as f64 / 1000.0, st.action.chars().take(140).collect::<String>());
                for r in &st.results {
                    println!("    {:>6} {} {}", "", if r.failed { "✗" } else { "↳" }, r.text.chars().take(140).collect::<String>());
                }
            }
        }
        if let Some((_, code, _)) = &external_verify {
            println!("  Verify (--verify-cmd): exited {code}");
        }
        for (_, r) in reasoning.iter().take(10) {
            println!("  [thought] {}", r.chars().take(200).collect::<String>());
        }
    }

    drop(driver);
    let _ = fs::remove_dir_all(&iso_dir);
    process::exit(if exit_zero { 0 } else { 1 });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_mode_copy_excludes_gitignored_files() {
        let root = env::temp_dir().join(format!("bc-copy-{}-{}", std::process::id(), now_ms()));
        let (src, dst) = (root.join("src"), root.join("dst"));
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join(".gitignore"), ".auth/\n*.env\n").unwrap();
        fs::write(src.join("main.py"), "print(1)\n").unwrap();
        fs::write(src.join("sub/wip.py"), "x = 1\n").unwrap(); // untracked, not ignored
        fs::create_dir_all(src.join(".auth")).unwrap();
        fs::write(src.join(".auth/token"), "secret").unwrap();
        fs::write(src.join("prod.env"), "KEY=secret").unwrap();
        let git = |args: &[&str]| Command::new("git").arg("-C").arg(&src).args(args).output().unwrap();
        git(&["init", "-q"]);
        git(&["add", ".gitignore", "main.py"]);
        copy_app_surface(&src, &dst).unwrap();
        assert!(dst.join("main.py").is_file());
        assert!(dst.join("sub/wip.py").is_file());
        assert!(dst.join(".gitignore").is_file());
        assert!(!dst.join(".auth").exists());
        assert!(!dst.join("prod.env").exists());
        assert!(!dst.join(".git").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn extracts_report_json_with_embedded_braces() {
        let sample = "Done.\n```json\n{\"completed\":[true],\"friction\":[\"Invalid \\\"deps\\\": [] (must be {})\"]}\n```";
        let v = extract_report_json(sample).unwrap();
        assert_eq!(v["completed"][0], true);
        assert!(v["friction"][0].as_str().unwrap().contains("{}"));
    }

    #[test]
    fn parses_codex_jsonl_stream_and_accumulates_usage() {
        let lines = [
            r#"{"type":"thread.started","thread_id":"th-1"}"#,
            r#"{"type":"item.completed","item":{"type":"command_execution","exit_code":0}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":1000,"cached_input_tokens":400,"output_tokens":50,"reasoning_output_tokens":20}}"#,
            r#"{"type":"item.completed","item":{"type":"command_execution","exit_code":1}}"#,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"final json"}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":1200,"cached_input_tokens":600,"output_tokens":70,"reasoning_output_tokens":30}}"#,
        ]
        .join("\n");
        let (text, sid, tok, calls, errs, _) = parse_headless_output("codex", &lines);
        assert_eq!(text, "final json");
        assert_eq!(sid, "th-1");
        // OpenAI inclusive usage: (1000-400) + (1200-600) = 1200 fresh, 1000 cached, (50-20)+(70-30)=70 visible out, 50 reasoning
        assert_eq!(tok.input, 1200);
        assert_eq!(tok.cached, 1000);
        assert_eq!(tok.output, 70);
        assert_eq!(tok.reasoning, 50);
        assert_eq!(tok.total(), 2320);
        assert_eq!(calls, 2);
        assert_eq!(errs, 1);
    }
}
