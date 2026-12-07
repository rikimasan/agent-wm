//! Native Rust `agent-wm` workspace lifecycle, action client, Docker/native launcher,
//! and macOS viewer builder (`macos/*.swift`, compiled on first use).

use std::{
    env, fs,
    io::Write,
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::{
    agent_homes::{self, agents_root, credentials_dir, ConfigDirs, CONTAINER_CREDENTIALS, CONTAINER_WORKSPACE},
    harness_home, home_dir, random_hex_token, shared_tools_dir,
    http_client::{http_get_bytes_auth, http_get_json_auth, http_post_json_auth},
    now_ms,
};

/// The macOS viewer's Swift sources, compiled into this binary so an installed `agent-harness`
/// can build its viewer from any directory without a checkout of the repo.
const MACOS_VIEWER_SOURCES: [(&str, &str); 5] = [
    ("Desktop.swift", include_str!("../../../macos/Desktop.swift")),
    ("KeyMap.swift", include_str!("../../../macos/KeyMap.swift")),
    ("Renderer.swift", include_str!("../../../macos/Renderer.swift")),
    ("Protocol.swift", include_str!("../../../macos/Protocol.swift")),
    ("App.swift", include_str!("../../../macos/App.swift")),
];
const MACOS_VIEWER_SWIFTC_ARGS: [&str; 6] =
    ["-O", "-parse-as-library", "-module-cache-path", "/tmp/swift-module-cache", "-framework", "AppKit"];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WmSessionRecord {
    pub name: String,
    pub backend: String,
    pub port: u16,
    pub url: String,
    pub size: String,
    pub layout: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_dir: Option<String>,
    pub created_at: String,
    /// Bearer token agent-wm requires on every HTTP request (see `WmEndpoint`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// True for a desktop in the Linux system a Mac runs its desktops in (see `vm`): starting
    /// and stopping it is that system's job.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub vm: bool,
}

impl WmSessionRecord {
    pub fn endpoint(&self) -> Result<WmEndpoint, String> {
        Ok(WmEndpoint { base: wm_base_url(self.port)?, token: self.token.clone() })
    }
}

/// An agent-wm HTTP endpoint and the bearer token it requires. Every request to agent-wm goes
/// through this, so none can be sent without the token.
#[derive(Clone, Debug)]
pub struct WmEndpoint {
    pub base: String,
    pub token: Option<String>,
}

impl WmEndpoint {
    pub fn get_json(&self, path: &str, timeout_ms: u64) -> Result<Value, String> {
        http_get_json_auth(&format!("{}{path}", self.base), self.token.as_deref(), timeout_ms)
    }
    pub fn get_bytes(&self, path: &str, timeout_ms: u64) -> Result<Vec<u8>, String> {
        http_get_bytes_auth(&format!("{}{path}", self.base), self.token.as_deref(), timeout_ms)
    }
    pub fn post_json(&self, path: &str, payload: &Value, timeout_ms: u64) -> Result<Value, String> {
        http_post_json_auth(&format!("{}{path}", self.base), payload, self.token.as_deref(), timeout_ms)
    }
}

/// Where agent-wm reads its token inside the container.
const CONTAINER_TOKEN_FILE: &str = "/run/agent-wm/token";

#[derive(Clone, Debug, Default)]
pub struct WmTarget {
    pub url: Option<String>,
    pub cmd: Option<String>,
    pub terminal: bool,
    pub label: Option<String>,
    pub status: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct StartWmOptions {
    pub name: Option<String>,
    pub port: Option<u16>,
    pub size: Option<String>,
    pub layout: Option<String>,
    pub open_viewer: bool,
    pub isolated: bool,
    /// Blind-trial WM: mount only the workspace folder — no agent session history, credentials,
    /// harness data or API keys from the host (implies `isolated`).
    pub no_host_data: bool,
    pub docker_image: Option<String>,
    pub project_dir: Option<String>,
    pub target: WmTarget,
}

pub fn split_command_args(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if ch == '\\' && q == '"' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else {
                cur.push(ch);
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
        } else if ch.is_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub fn rewrite_url_for_docker(url: &str) -> String {
    let lower = url.to_ascii_lowercase();
    let scheme_len = if lower.starts_with("http://") {
        7
    } else if lower.starts_with("https://") {
        8
    } else {
        return url.to_string();
    };
    let rest = &url[scheme_len..];
    for loopback in ["localhost", "127.0.0.1"] {
        if rest.len() >= loopback.len() && rest[..loopback.len()].eq_ignore_ascii_case(loopback) {
            let after = rest.as_bytes().get(loopback.len()).copied();
            if matches!(after, None | Some(b':') | Some(b'/') | Some(b'?') | Some(b'#')) {
                return format!(
                    "{}host.docker.internal{}",
                    &url[..scheme_len],
                    &rest[loopback.len()..]
                );
            }
        }
    }
    url.to_string()
}

pub fn valid_viewport(vp: &str) -> bool {
    let Some((w, h)) = vp.split_once('x') else {
        return false;
    };
    w.parse::<u32>().is_ok_and(|n| n > 0) && h.parse::<u32>().is_ok_and(|n| n > 0)
}

pub fn build_surface_launch_cmd(
    url: Option<&str>,
    file: Option<&str>,
    cmd: Option<&str>,
    wm_url: Option<&str>,
    viewport: &str,
    terminal: bool,
) -> Result<Vec<String>, String> {
    if !valid_viewport(viewport) {
        return Err("--viewport requires a positive WxH".into());
    }
    let chosen = [url.is_some(), file.is_some(), cmd.is_some(), wm_url.is_some()]
        .into_iter()
        .filter(|&b| b)
        .count();
    if chosen > 1 {
        return Err("Choose only one of --url, --file, --cmd, or --wm".into());
    }
    if let Some(w) = wm_url {
        let lower = w.to_ascii_lowercase();
        if !lower.starts_with("http://") && !lower.starts_with("https://") {
            return Err("--wm requires a valid HTTP(S) URL (e.g. http://127.0.0.1:8088)".into());
        }
        if terminal {
            return Err("--terminal requires --cmd".into());
        }
        return Ok(Vec::new());
    }
    if let Some(f) = file {
        if terminal {
            return Err("--terminal requires --cmd".into());
        }
        if !Path::new(f).is_file() {
            return Err(format!("Surface file not found: {f}"));
        }
        return Ok(vec![
            "chromium".into(),
            "--ozone-platform=wayland".into(),
            "--disable-gpu".into(),
            "--no-sandbox".into(),
            "--test-type".into(),
            "--disable-dev-shm-usage".into(),
            "--no-first-run".into(),
            "--no-default-browser-check".into(),
            format!("--window-size={}", viewport.replace('x', ",")),
            "http://127.0.0.1/".into(),
        ]);
    }
    if let Some(u) = url {
        let lower = u.to_ascii_lowercase();
        if !lower.starts_with("http://") && !lower.starts_with("https://") {
            return Err("Choose one HTTP(S) --url, --file, or --cmd".into());
        }
        if terminal {
            return Err("--terminal requires --cmd".into());
        }
        return Ok(vec![
            "chromium".into(),
            "--ozone-platform=wayland".into(),
            "--disable-gpu".into(),
            "--no-sandbox".into(),
            "--test-type".into(),
            "--disable-dev-shm-usage".into(),
            "--no-first-run".into(),
            "--no-default-browser-check".into(),
            format!("--window-size={}", viewport.replace('x', ",")),
            u.to_string(),
        ]);
    }
    let args = split_command_args(cmd.unwrap_or(""));
    if args.is_empty() {
        return Err(
            "surface mode requires --url http(s)://..., --file <path>, --cmd \"<command>\", or --wm http://127.0.0.1:<port>"
                .into(),
        );
    }
    if terminal {
        let mut v = vec!["foot".into(), "--".into()];
        v.extend(args);
        Ok(v)
    } else {
        Ok(args)
    }
}

pub fn wm_base_url(port: u16) -> Result<String, String> {
    if port == 0 {
        return Err("Expected a port from 1 to 65535".into());
    }
    Ok(format!("http://127.0.0.1:{port}"))
}

pub fn wm_request(ep: &WmEndpoint, mut payload: Value, timeout_ms: u64) -> Result<Value, String> {
    if let Some(obj) = payload.as_object_mut() {
        obj.entry("actor".to_string())
            .or_insert_with(|| Value::String("agent".into()));
    }
    let body = ep.post_json("/act", &payload, timeout_ms)?;
    if body.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let op = payload.get("op").and_then(|v| v.as_str()).unwrap_or("act");
        let err = body
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("invalid action reply");
        return Err(format!("agent-wm {op}: {err}"));
    }
    Ok(body)
}

pub fn wm_fetch_state(ep: &WmEndpoint, timeout_ms: u64) -> Result<Value, String> {
    let state = ep.get_json("/state.json", timeout_ms)?;
    if !state.get("windows").is_some_and(|w| w.is_array())
        || !state.get("frameSeq").is_some_and(|f| f.is_u64())
    {
        return Err("Invalid agent-wm state".into());
    }
    Ok(state)
}

pub fn wm_fetch_png(ep: &WmEndpoint, timeout_ms: u64) -> Result<Vec<u8>, String> {
    ep.get_bytes("/frame.png", timeout_ms)
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn record_path(name: &str) -> Result<PathBuf, String> {
    if !valid_name(name) {
        return Err("Invalid workspace name (use letters, digits, dot, underscore or hyphen)".into());
    }
    Ok(harness_home().join("wm").join(format!("{name}.json")))
}

fn load_record(name: &str) -> Result<Option<WmSessionRecord>, String> {
    let path = record_path(name)?;
    match fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw)
            .map(Some)
            .map_err(|e| format!("Invalid session record {}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("Failed reading {}: {e}", path.display())),
    }
}

/// The recorded port of a desktop that runs in the Mac's Linux system, if `name` is one.
pub fn vm_desktop_port(name: &str) -> Option<u16> {
    load_record(name).ok().flatten().filter(|rec| rec.vm).map(|rec| rec.port)
}

/// A port on this machine a new desktop can have: `wanted` if it is free, or else an error; with
/// none wanted, the first free one from the usual start.
pub fn port_for_new_desktop(wanted: Option<u16>) -> Result<u16, String> {
    match wanted {
        Some(port) => check_port(port).map(|()| port),
        None => pick_available_port(8088),
    }
}

/// Forgets every other desktop recorded on `port`. Called when a desktop has just started there:
/// the port was free, so whatever else claims it stopped without its record being removed, and
/// would otherwise be found by anything looking a desktop up by its port.
pub fn forget_others_on_port(name: &str, port: u16) {
    for stale in list_records().into_iter().filter(|rec| rec.port == port && rec.name != name) {
        if let Ok(file) = record_path(&stale.name) {
            remove_record_files(&file);
        }
    }
}

/// Forgets every desktop recorded in the Mac's Linux system. Called when that system starts or
/// stops: none of its desktops outlives it.
pub fn forget_vm_desktops() {
    for gone in list_records().into_iter().filter(|rec| rec.vm) {
        if let Ok(file) = record_path(&gone.name) {
            remove_record_files(&file);
        }
    }
}

/// What a command run inside a desktop printed and returned.
pub struct DesktopOutput {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

fn desktop_container(name: &str) -> Result<String, String> {
    required_record(name)?
        .container_name
        .ok_or_else(|| format!("desktop \"{name}\" does not run in a container, so there is nothing to reach into"))
}

/// Runs a command inside a desktop's container, as the desktop's user, giving it `stdin` if any.
/// For setting a desktop up and checking it afterwards; an actor never needs it.
pub fn exec_in_desktop(name: &str, command: &[String], stdin: Option<&[u8]>) -> Result<DesktopOutput, String> {
    use std::io::Write;
    let container = desktop_container(name)?;
    let mut cmd = Command::new("docker");
    cmd.arg("exec");
    if stdin.is_some() {
        cmd.arg("-i");
    }
    let mut child = cmd
        .arg(container)
        .args(command)
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("docker exec: {e}"))?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        // A command that stops reading early is not a failure of this one.
        let _ = pipe.write_all(bytes);
    }
    let out = child.wait_with_output().map_err(|e| format!("docker exec: {e}"))?;
    Ok(DesktopOutput { code: out.status.code().unwrap_or(1), stdout: out.stdout, stderr: out.stderr })
}

/// Copies what is in the folder `from` into the folder `to` inside a desktop's container.
pub fn put_in_desktop(name: &str, from: &Path, to: &str) -> Result<(), String> {
    let container = desktop_container(name)?;
    let out = Command::new("docker")
        .arg("cp")
        .arg(format!("{}/.", from.display()))
        .arg(format!("{container}:{to}"))
        .output()
        .map_err(|e| format!("docker cp: {e}"))?;
    if out.status.success() { Ok(()) } else { Err(format!("docker cp failed: {}", String::from_utf8_lossy(&out.stderr).trim())) }
}

/// All recorded workspace sessions (unreadable records are skipped).
pub fn list_records() -> Vec<WmSessionRecord> {
    let Ok(rd) = fs::read_dir(harness_home().join("wm")) else { return Vec::new() };
    rd.flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_str(&fs::read_to_string(e.path()).ok()?).ok())
        .collect()
}

fn required_record(name: &str) -> Result<WmSessionRecord, String> {
    load_record(name)?
        .ok_or_else(|| format!("No workspace named {name}. Start it with agent-harness wm up"))
}

fn persist_record(file: &Path, rec: &WmSessionRecord) -> Result<(), String> {
    if let Some(parent) = file.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = file.with_extension(format!("json.{}.{}.tmp", std::process::id(), now_ms()));
    let body = serde_json::to_string_pretty(rec).map_err(|e| e.to_string())? + "\n";
    fs::write(&tmp, body).map_err(|e| format!("Failed writing {}: {e}", tmp.display()))?;
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    fs::rename(&tmp, file).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Failed renaming {}: {e}", file.display())
    })
}

/// Runs a workspace's startup or shutdown while holding that workspace's lock, so two commands
/// never start or stop the same workspace at once. Other workspaces aren't blocked, and a second
/// command for the same one waits for the first. The OS releases the lock if the holder dies.
fn with_lifecycle<T>(name: &str, f: impl FnOnce(&Path) -> Result<T, String>) -> Result<T, String> {
    let file = record_path(name)?;
    let dir = file.parent().unwrap_or(Path::new("/tmp"));
    let _ = fs::create_dir_all(dir);
    let lock_path = dir.join(format!(".lifecycle-{name}.lock"));
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("Failed opening workspace lock {}: {e}", lock_path.display()))?;
    lock.lock()
        .map_err(|e| format!("Failed acquiring workspace lock {}: {e}", lock_path.display()))?;
    let result = f(&file);
    let _ = lock.unlock();
    result
}

pub fn get_wm_status(name: &str) -> Result<Value, String> {
    let session = load_record(name)?;
    let state = session
        .as_ref()
        .and_then(|s| s.endpoint().and_then(|ep| wm_fetch_state(&ep, 3000)).ok());
    Ok(json!({
        "active": state.is_some(),
        "session": session,
        "state": state,
    }))
}

fn native_wm_binary() -> Option<String> {
    if let Ok(b) = env::var("AGENT_WM_BIN") {
        if !b.is_empty() {
            return Some(b);
        }
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let cand = dir.join("agent-wm");
        if let Ok(meta) = fs::metadata(&cand) {
            if meta.is_file() && (meta.permissions().mode() & 0o111 != 0) {
                return Some(cand.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn check_port(port: u16) -> Result<(), String> {
    TcpListener::bind(("127.0.0.1", port))
        .map(|_| ())
        .map_err(|e| format!("Port {port} unavailable: {e}"))
}

fn pick_available_port(preferred: u16) -> Result<u16, String> {
    if check_port(preferred).is_ok() {
        return Ok(preferred);
    }
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("Failed picking free port: {e}"))?;
    listener
        .local_addr()
        .map(|a| a.port())
        .map_err(|e| e.to_string())
}

fn runtime_dir_of(rec: &WmSessionRecord) -> Option<PathBuf> {
    if rec.backend == "native" {
        if let Some(sock) = &rec.socket_path {
            if sock.starts_with("/tmp/agent-wm-session-") && sock.ends_with("/wm.sock") {
                return Path::new(sock).parent().map(Path::to_path_buf);
            }
        }
    }
    None
}

fn native_owner(rec: &WmSessionRecord) -> bool {
    let (Some(pid), Some(sock)) = (rec.pid, rec.socket_path.as_deref()) else {
        return false;
    };
    Command::new("ps")
        .args(["-ww", "-p", &pid.to_string(), "-o", "command="])
        .output()
        .ok()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split_whitespace()
                .any(|tok| tok == sock)
        })
        .unwrap_or(false)
}

fn owns_endpoint(rec: &WmSessionRecord) -> bool {
    if rec.backend == "native" && rec.pid.is_some() && rec.socket_path.is_some() {
        return native_owner(rec);
    }
    if rec.backend == "docker" {
        if let Some(cname) = &rec.container_name {
            let expected = format!("127.0.0.1:{}", rec.port);
            return Command::new("docker")
                .args(["port", cname, &format!("{}/tcp", rec.port)])
                .output()
                .ok()
                .map(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .split_whitespace()
                        .any(|tok| tok == expected)
                })
                .unwrap_or(false);
        }
    }
    true
}

fn remove_backend(rec: &WmSessionRecord) -> Result<(), String> {
    if let Some(cname) = &rec.container_name {
        let out = Command::new("docker")
            .args(["rm", "-f", cname])
            .output()
            .map_err(|e| format!("docker rm failed: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            if !err.contains("No such container") && !err.contains("already in progress") {
                return Err(format!("docker rm -f {cname}: {err}"));
            }
        }
        // Docker gives up the container's host port a moment after `rm` returns (and a removal
        // "already in progress" has not even finished). Stopping is done when the port is free:
        // otherwise starting again on the same port fails.
        let deadline = Instant::now() + Duration::from_secs(20);
        while let Err(held) = check_port(rec.port) {
            if Instant::now() >= deadline {
                return Err(format!("{cname} was removed but its port was not released: {held}"));
            }
            thread::sleep(Duration::from_millis(50));
        }
    } else if let Some(pid) = rec.pid {
        if native_owner(rec) {
            let _ = Command::new("kill").args(["-TERM", &pid.to_string()]).status();
            let deadline = Instant::now() + Duration::from_millis(1500);
            while native_owner(rec) {
                if Instant::now() >= deadline {
                    let _ = Command::new("kill").args(["-KILL", &pid.to_string()]).status();
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
    if let Some(dir) = runtime_dir_of(rec) {
        let _ = fs::remove_dir_all(dir);
    }
    Ok(())
}

/// The portable environment image (`sandbox/Dockerfile`): `$AGENT_HARNESS_IMAGE`, else
/// `agent-harness:latest`. The one place this default is decided.
pub fn default_image() -> String {
    env::var("AGENT_HARNESS_IMAGE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "agent-harness:latest".into())
}

/// The host's IANA timezone (`TZ`, else the `/etc/localtime` link target), so clocks inside the
/// workspace match the person using it. The image itself carries no timezone (UTC).
fn host_timezone() -> Option<String> {
    if let Ok(tz) = env::var("TZ") {
        let tz = tz.trim_start_matches(':');
        if !tz.is_empty() {
            return Some(tz.to_string());
        }
    }
    let link = fs::read_link("/etc/localtime").ok()?;
    let s = link.to_string_lossy();
    s.split_once("zoneinfo/").map(|(_, z)| z.to_string()).filter(|z| !z.is_empty())
}

fn detect_container_home(image: &str) -> String {
    if let Ok(h) = env::var("AGENT_WM_CONTAINER_HOME") {
        if !h.is_empty() {
            return h;
        }
    }
    if let Ok(out) = Command::new("docker")
        .args([
            "image",
            "inspect",
            "--format",
            "{{range .Config.Env}}{{println .}}{{end}}",
            image,
        ])
        .output()
    {
        if out.status.success() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if let Some(v) = line.strip_prefix("HOME=") {
                    let v = v.trim();
                    if !v.is_empty() {
                        return v.to_string();
                    }
                }
            }
        }
    }
    "/tmp/agent-home".into()
}

/// Docker arguments that give the container its workspace folder and, unless `no_host_data`,
/// the harness-owned agent homes, shared tools and credentials. The user's own agent config
/// folders are never mounted (see `agent_homes`).
fn build_docker_workspace_mounts(
    image: &str,
    project_dir: Option<&str>,
    isolated: bool,
    no_host_data: bool,
) -> Result<Vec<String>, String> {
    let Some(proj) = project_dir else {
        return Ok(Vec::new());
    };
    let container_home = detect_container_home(image);
    let mut out = Vec::new();
    let mut mount = |host: &Path, container: String, read_only: bool| {
        out.push("-v".into());
        out.push(format!("{}:{container}{}", host.display(), if read_only { ":ro" } else { "" }));
    };
    let abs_proj = fs::canonicalize(proj).unwrap_or_else(|_| PathBuf::from(proj));
    if abs_proj.exists() {
        mount(&abs_proj, format!("{container_home}/{CONTAINER_WORKSPACE}"), false);
    }
    if no_host_data {
        return Ok(with_workdir(out, &container_home, abs_proj.exists()));
    }
    // An isolated workspace gets fresh agent homes and shared tools, not the persistent ones.
    let (agents_base, shared_tools) = if isolated {
        let iso = env::temp_dir().join(format!("ah-isolated-{}-{}", std::process::id(), now_ms()));
        (iso.join("agents"), iso.join("shared-tools"))
    } else {
        (agents_root(), shared_tools_dir())
    };
    let dirs = ConfigDirs::under(&agents_base);
    agent_homes::prepare(&dirs, &container_home)?;
    for (host, name) in dirs.mounts() {
        mount(host, format!("{container_home}/{name}"), false);
    }
    // Codex's login: one file, read-only (a token refresh in the container must not rotate
    // the host's login out from under it).
    let codex_auth = home_dir().join(".codex/auth.json");
    if codex_auth.is_file() {
        mount(&codex_auth, format!("{container_home}/.codex/auth.json"), true);
    }
    fs::create_dir_all(shared_tools.join("bin")).map_err(|e| format!("Failed creating shared tools: {e}"))?;
    mount(&shared_tools, format!("{container_home}/.agent-harness/shared-tools"), false);
    if !isolated {
        let traces = harness_home().join("traces");
        let _ = fs::create_dir_all(&traces);
        mount(&traces, format!("{container_home}/.agent-harness/traces"), false);
        let blind = harness_home().join("blind-traces");
        if blind.is_dir() {
            mount(&blind, format!("{container_home}/.agent-harness/blind-traces"), true);
        }
    }
    let creds = credentials_dir();
    if creds.is_dir() {
        mount(&creds, CONTAINER_CREDENTIALS.to_string(), true);
    }
    Ok(with_workdir(out, &container_home, abs_proj.exists()))
}

fn with_workdir(mut args: Vec<String>, container_home: &str, has_workspace: bool) -> Vec<String> {
    if has_workspace {
        args.push("-w".into());
        args.push(format!("{container_home}/{CONTAINER_WORKSPACE}"));
    }
    args
}

fn launch_commands(session: &WmSessionRecord, target: &WmTarget) -> Result<Vec<Vec<String>>, String> {
    let mut cmds = Vec::new();
    if let Some(cmd) = &target.cmd {
        cmds.push(build_surface_launch_cmd(
            None,
            None,
            Some(cmd),
            None,
            &session.size,
            target.terminal,
        )?);
    } else if target.terminal {
        cmds.push(vec!["foot".into()]);
    }
    if let Some(url) = &target.url {
        let u = if session.backend == "docker" {
            rewrite_url_for_docker(url)
        } else {
            url.clone()
        };
        cmds.push(build_surface_launch_cmd(
            Some(&u),
            None,
            None,
            None,
            &session.size,
            false,
        )?);
    }
    Ok(cmds)
}

fn settle(ep: &WmEndpoint, after_seq: u64, actor: &str, require_change: bool) -> Result<Value, String> {
    wm_request(
        ep,
        json!({
            "op": "wait_settle",
            "actor": actor,
            "afterSeq": after_seq,
            "requireChange": require_change,
            "quietMs": 180,
            "timeoutMs": 2500,
        }),
        8000,
    )
}

fn spawn_window(
    session: &WmSessionRecord,
    cmd: &[String],
    state: &Value,
    target: &WmTarget,
) -> Result<Value, String> {
    let mut payload = Map::new();
    payload.insert("op".into(), json!("spawn"));
    payload.insert("cmd".into(), json!(cmd));
    if cmd.first().map(String::as_str) == Some("chromium") {
        if let Some(dir) = runtime_dir_of(session) {
            let d = dir.to_string_lossy().into_owned();
            payload.insert("env".into(), json!({ "XDG_CONFIG_HOME": d, "XDG_CACHE_HOME": d }));
        }
    }
    if let Some(lbl) = &target.label {
        payload.insert("label".into(), json!(lbl));
    }
    if let Some(st) = &target.status {
        payload.insert("status".into(), json!(st));
    }
    let reply = wm_request(&session.endpoint()?, Value::Object(payload), 8000)?;
    let frame_seq = state.get("frameSeq").and_then(|v| v.as_u64()).unwrap_or(0);
    let settled = settle(&session.endpoint()?, frame_seq, "agent", true)?;
    let windows = settled
        .get("windows")
        .cloned()
        .unwrap_or_else(|| session.endpoint().and_then(|ep| wm_fetch_state(&ep, 3000)).ok().and_then(|s| s.get("windows").cloned()).unwrap_or(json!([])));
    Ok(json!({ "pid": reply.get("pid"), "windows": windows }))
}

pub fn spawn_in_wm_session(name: &str, target: &WmTarget) -> Result<Value, String> {
    let session = required_record(name)?;
    let cmds = launch_commands(&session, target)?;
    if cmds.is_empty() {
        return Err("spawn requires --terminal, --url http(s)://..., or --cmd \"<command>\"".into());
    }
    let mut last = Value::Null;
    for cmd in &cmds {
        let st = wm_fetch_state(&session.endpoint()?, 3000)?;
        last = spawn_window(&session, cmd, &st, target)?;
    }
    Ok(last)
}

/// 64-bit FNV-1a: a stable content hash (unlike `DefaultHasher`, it never changes between Rust
/// releases), used to name the viewer build so a changed source always means a new build.
fn fnv1a64(parts: &[&[u8]]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for b in part.iter().chain(&[0u8]) {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

fn mac_viewer_build_key() -> String {
    let mut parts: Vec<&[u8]> = Vec::new();
    for (name, src) in &MACOS_VIEWER_SOURCES {
        parts.push(name.as_bytes());
        parts.push(src.as_bytes());
    }
    for a in &MACOS_VIEWER_SWIFTC_ARGS {
        parts.push(a.as_bytes());
    }
    format!("{:016x}", fnv1a64(&parts))
}

/// Builds the macOS viewer from the embedded sources into
/// `~/.agent-harness/viewer/<content-hash>/agent-wm-view`, reusing it while the sources are
/// unchanged. Older builds are removed.
pub fn ensure_mac_viewer_binary() -> Result<PathBuf, String> {
    let root = harness_home().join("viewer");
    let key = mac_viewer_build_key();
    let dir = root.join(&key);
    let bin = dir.join("agent-wm-view");
    if !bin.is_file() {
        let src_dir = dir.join("src");
        fs::create_dir_all(&src_dir).map_err(|e| format!("Failed creating {}: {e}", src_dir.display()))?;
        let mut args: Vec<String> = MACOS_VIEWER_SWIFTC_ARGS.iter().map(|a| a.to_string()).collect();
        for (name, src) in &MACOS_VIEWER_SOURCES {
            let p = src_dir.join(name);
            fs::write(&p, src).map_err(|e| format!("Failed writing {}: {e}", p.display()))?;
            args.push(p.to_string_lossy().into_owned());
        }
        let tmp = dir.join(format!("agent-wm-view.{}.tmp", std::process::id()));
        args.push("-o".into());
        args.push(tmp.to_string_lossy().into_owned());
        let out = Command::new("swiftc")
            .args(&args)
            .output()
            .map_err(|e| format!("Failed invoking swiftc (install Xcode command-line tools): {e}"))?;
        if !out.status.success() {
            let _ = fs::remove_file(&tmp);
            return Err(format!("swiftc failed: {}", String::from_utf8_lossy(&out.stderr)));
        }
        fs::rename(&tmp, &bin).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("Failed installing macOS viewer binary: {e}")
        })?;
    }
    if let Ok(entries) = fs::read_dir(&root) {
        for e in entries.flatten() {
            if e.file_name() != key.as_str() && e.path().is_dir() {
                let _ = fs::remove_dir_all(e.path());
            }
        }
    }
    Ok(bin)
}

/// `agent-wm-view` on Linux: `$AGENT_WM_VIEW_BIN`, else the first one on PATH
/// (`cargo install --path wm --bin agent-wm-view`).
fn find_linux_viewer_binary() -> Option<PathBuf> {
    if let Ok(b) = env::var("AGENT_WM_VIEW_BIN") {
        let p = PathBuf::from(b);
        if p.is_file() {
            return Some(p);
        }
    }
    let mut cands = Vec::new();
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            cands.push(dir.join("agent-wm-view"));
        }
    }
    cands.into_iter().find(|p| {
        fs::metadata(p)
            .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
            .unwrap_or(false)
    })
}

pub fn open_wm_viewer(name: &str) -> Result<Value, String> {
    let (viewer_kind, bin, child) = spawn_wm_viewer_child(name)?;
    Ok(json!({
        "viewer": viewer_kind,
        "bin": bin,
        "pid": child.id(),
        "url": required_record(name)?.url,
    }))
}

fn spawn_wm_viewer_child(
    name: &str,
) -> Result<(&'static str, PathBuf, std::process::Child), String> {
    let session = required_record(name)?;
    let (viewer_kind, bin) = if env::consts::OS == "macos" {
        ("native-macos", ensure_mac_viewer_binary()?)
    } else if env::consts::OS == "linux" {
        if env::var("WAYLAND_DISPLAY").unwrap_or_default().is_empty() {
            return Err("No WAYLAND_DISPLAY set for Linux `agent-wm-view`; use headless `wm act look --out <png>`".into());
        }
        let b = find_linux_viewer_binary()
            .ok_or_else(|| "Linux viewer `agent-wm-view` not found: install it with `cargo install --path wm --bin agent-wm-view` or set AGENT_WM_VIEW_BIN".to_string())?;
        ("native-wayland", b)
    } else {
        return Err("Native viewport requires macOS or Linux Wayland".into());
    };
    let child = Command::new(&bin)
        .env("AGENT_WM_TOKEN", session.token.clone().unwrap_or_default())
        .args([
            "--host",
            "127.0.0.1",
            "--port",
            &session.port.to_string(),
            "--title",
            &format!("Agent WM — {}", session.name),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed launching {}: {e}", bin.display()))?;
    Ok((viewer_kind, bin, child))
}

fn remove_record_files(record_file: &Path) {
    let _ = fs::remove_file(record_file);
    let _ = fs::remove_file(record_file.with_extension("token"));
}

/// Writes the session's bearer token next to its record (mode 0600) for agent-wm to read with
/// `--token-file`; the token never appears on a command line or in `docker inspect`.
fn write_token_file(record_file: &Path, rec: &WmSessionRecord) -> Result<Option<PathBuf>, String> {
    let Some(token) = &rec.token else {
        return Ok(None);
    };
    let path = record_file.with_extension("token");
    let tmp = path.with_extension(format!("token.{}.tmp", std::process::id()));
    fs::write(&tmp, token).map_err(|e| format!("Failed writing {}: {e}", tmp.display()))?;
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    fs::rename(&tmp, &path).map_err(|e| format!("Failed writing {}: {e}", path.display()))?;
    Ok(Some(path))
}

fn launch_backend(
    rec: &mut WmSessionRecord,
    native_bin: Option<&str>,
    image: &str,
    file: &Path,
    project_dir: Option<&str>,
    isolated: bool,
    no_host_data: bool,
) -> Result<Value, String> {
    let isolated = isolated || no_host_data;
    let dir = if native_bin.is_some() {
        let d = PathBuf::from(format!("/tmp/agent-wm-session-{}-{}", std::process::id(), now_ms()));
        fs::create_dir_all(&d).map_err(|e| format!("Failed creating runtime dir: {e}"))?;
        Some(d)
    } else {
        None
    };
    let sock = dir
        .as_ref()
        .map(|d| d.join("wm.sock").to_string_lossy().into_owned())
        .unwrap_or_else(|| "/tmp/agent-wm.sock".into());
    rec.socket_path = Some(sock.clone());
    let mut args = vec![
        "--socket".into(),
        sock,
        "--size".into(),
        rec.size.clone(),
        "--layout".into(),
        rec.layout.clone(),
        "--view-port".into(),
        rec.port.to_string(),
    ];
    if native_bin.is_none() {
        args.push("--view-host".into());
        args.push("0.0.0.0".into());
    }
    let token_file = write_token_file(file, rec)?;
    args.push("--token-file".into());
    args.push(match (native_bin, &token_file) {
        (Some(_), Some(host_path)) => host_path.to_string_lossy().into_owned(),
        _ => CONTAINER_TOKEN_FILE.into(),
    });
    let mut child: Option<std::process::Child> = None;
    let res = (|| -> Result<Value, String> {
        if let Some(bin) = native_bin {
            let mut cmd = Command::new(bin);
            cmd.args(&args)
                .env_remove("WAYLAND_DISPLAY")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if let Some(d) = &dir {
                cmd.env("XDG_RUNTIME_DIR", d);
            }
            if isolated {
                let iso_home = dir
                    .as_ref()
                    .map(|d| d.join("isolated-home"))
                    .unwrap_or_else(|| env::temp_dir().join(format!("ah-iso-{}", now_ms())));
                let _ = fs::create_dir_all(&iso_home);
                cmd.env("AGENT_HARNESS_HOME", iso_home.join(".agent-harness"));
                cmd.env("AGENT_HARNESS_LIVE_HOME", &iso_home);
            }
            if let Some(p) = project_dir {
                if Path::new(p).is_dir() {
                    cmd.current_dir(p);
                }
            }
            let spawned = cmd.spawn().map_err(|e| format!("Failed spawning {bin}: {e}"))?;
            rec.pid = Some(spawned.id());
            child = Some(spawned);
            persist_record(file, rec)?;
        } else {
            persist_record(file, rec)?;
            let cname = rec.container_name.clone().unwrap_or_else(|| "agent-wm".into());
            let mut dargs = vec!["run".into(), "-d".into(), "--rm".into()];
            dargs.extend(build_docker_workspace_mounts(image, project_dir, isolated, no_host_data)?);
            if let Some(tf) = &token_file {
                dargs.push("-v".into());
                dargs.push(format!("{}:{CONTAINER_TOKEN_FILE}:ro", tf.display()));
            }
            if !no_host_data {
                if let Some(tz) = host_timezone() {
                    dargs.push("-e".into());
                    dargs.push(format!("TZ={tz}"));
                }
            }
            dargs.extend([
                "--name".into(),
                cname,
                "--add-host".into(),
                "host.docker.internal:host-gateway".into(),
                "-p".into(),
                format!("127.0.0.1:{}:{}", rec.port, rec.port),
                image.into(),
                // Starts a D-Bus session bus for the desktop, then agent-wm.
                "agent-wm-session".into(),
            ]);
            dargs.extend(args);
            let out = Command::new("docker")
                .args(&dargs)
                .output()
                .map_err(|e| format!("Failed spawning docker: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "docker run failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
        }
        let deadline = Instant::now() + Duration::from_secs(if native_bin.is_some() { 10 } else { 15 });
        loop {
            if let Some(c) = child.as_mut() {
                if let Ok(Some(st)) = c.try_wait() {
                    return Err(format!("agent-wm exited ({st})"));
                }
            }
            let rem = deadline.saturating_duration_since(Instant::now()).as_millis() as u64;
            match wm_fetch_state(&rec.endpoint()?, rem.clamp(100, 500)) {
                Ok(state) => return Ok(state),
                Err(e) => {
                    if Instant::now() >= deadline {
                        return Err(format!("Workspace failed to become ready at {}: {e}", rec.url));
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
        }
    })();

    if let Err(err) = res {
        if let Some(cname) = &rec.container_name {
            if let Ok(logs) = Command::new("docker")
                .args(["logs", "--tail", "50", cname])
                .output()
            {
                let out = format!(
                    "{}{}",
                    String::from_utf8_lossy(&logs.stdout),
                    String::from_utf8_lossy(&logs.stderr)
                );
                let trimmed = out.trim();
                if !trimmed.is_empty() {
                    return Err(format!("{err}\n{trimmed}"));
                }
            }
        }
        return Err(err);
    }
    res
}

pub fn start_wm_session(opts: &StartWmOptions) -> Result<Value, String> {
    let name = opts.name.as_deref().unwrap_or("default");
    with_lifecycle(name, |file| {
        let existing = load_record(name)?;
        let existing_state = existing
            .as_ref()
            .and_then(|s| s.endpoint().and_then(|ep| wm_fetch_state(&ep, 3000)).ok());
        let (session, mut state, reused) = if let (Some(sess), Some(mut st)) = (existing.clone(), existing_state) {
            for cmd in launch_commands(&sess, &opts.target)? {
                spawn_window(&sess, &cmd, &st, &opts.target)?;
                st = wm_fetch_state(&sess.endpoint()?, 3000)?;
            }
            (sess, st, true)
        } else {
            let size = opts.size.as_deref().unwrap_or("1440x900");
            let layout = opts.layout.as_deref().unwrap_or("tile");
            if !valid_viewport(size) {
                return Err("--size requires a positive WxH".into());
            }
            if !matches!(layout, "tile" | "stack") {
                return Err("--layout requires tile or stack".into());
            }
            if let Some(stale) = existing {
                let _ = remove_backend(&stale);
                remove_record_files(file);
            }
            let port = match opts.port {
                Some(p) => {
                    check_port(p)?;
                    p
                }
                None => pick_available_port(8088)?,
            };
            let url = wm_base_url(port)?;
            let bin = native_wm_binary();
            let image = opts
                .docker_image
                .clone()
                .unwrap_or_else(default_image);
            let mut fresh = WmSessionRecord {
                name: name.to_string(),
                backend: if bin.is_some() { "native".into() } else { "docker".into() },
                port,
                url,
                size: size.to_string(),
                layout: layout.to_string(),
                pid: None,
                container_name: bin
                    .is_none()
                    .then(|| format!("agent-wm-{name}-{}-{}", std::process::id(), now_ms())),
                socket_path: None,
                token: Some(random_hex_token()?),
                vm: crate::guest::in_guest(),
                project_dir: opts.project_dir.as_deref().map(|p| {
                    fs::canonicalize(p)
                        .unwrap_or_else(|_| PathBuf::from(p))
                        .to_string_lossy()
                        .into_owned()
                }),
                created_at: format!("{}", now_ms()),
            };
            let cmds = launch_commands(&fresh, &opts.target)?;
            match launch_backend(&mut fresh, bin.as_deref(), &image, file, opts.project_dir.as_deref(), opts.isolated, opts.no_host_data) {
                Ok(mut st) => {
                    // In the Mac's Linux system the port is the Mac's to judge (see `vm`).
                    if !crate::guest::in_guest() {
                        forget_others_on_port(name, port);
                    }
                    for cmd in &cmds {
                        spawn_window(&fresh, cmd, &st, &opts.target)?;
                        st = wm_fetch_state(&fresh.endpoint()?, 3000)?;
                    }
                    (fresh, st, false)
                }
                Err(e) => {
                    let _ = remove_backend(&fresh);
                    remove_record_files(file);
                    return Err(e);
                }
            }
        };
        if opts.open_viewer {
            let _ = open_wm_viewer(&session.name)?;
        }
        let mut out = serde_json::to_value(&session).unwrap_or(json!({}));
        if let Some(obj) = out.as_object_mut() {
            obj.insert("reused".into(), json!(reused));
            obj.insert("state".into(), std::mem::take(&mut state));
        }
        Ok(out)
    })
}

pub fn stop_wm_session(name: &str) -> Result<Value, String> {
    with_lifecycle(name, |file| {
        let Some(rec) = load_record(name)? else {
            return Ok(json!({ "stopped": false }));
        };
        if owns_endpoint(&rec) {
            if let Ok(ep) = rec.endpoint() {
                let _ = wm_request(&ep, json!({ "op": "shutdown" }), 1500);
            }
        }
        remove_backend(&rec)?;
        remove_record_files(file);
        Ok(json!({ "stopped": true }))
    })
}

pub fn parse_action(action: &str, args: &[String]) -> Result<Value, String> {
    let keys: &[&str] = match action {
        "look" | "windows" | "status" | "clipboard-get" => &[],
        "click" | "double-click" | "right-click" | "move" => &["x", "y"],
        "drag" => &["x1", "y1", "x2", "y2"],
        "scroll" => &["x", "y", "dy", "dx"],
        "type" | "clipboard-set" => &["text"],
        "key" => &["key"],
        "focus" | "close" => &["windowId"],
        "resize" => &["windowId", "width", "height"],
        "layout" => &["mode"],
        "wait" => &["ms"],
        "zoom" => &["x", "y", "w", "h"],
        _ => return Err(format!("Unknown workspace action: {action}")),
    };
    let mut submit_enter = false;
    // `--mods ctrl+shift` on pointer actions: keys held during the click/drag.
    let mut modifiers: Vec<String> = Vec::new();
    let mut args: Vec<String> = args.to_vec();
    if matches!(action, "click" | "double-click" | "right-click" | "drag") {
        if let Some(i) = args.iter().position(|a| a == "--mods") {
            let spec = args.get(i + 1).cloned().ok_or("--mods needs e.g. ctrl or ctrl+shift")?;
            args.drain(i..=i + 1);
            for m in spec.split('+').filter(|m| !m.is_empty()) {
                let m = m.to_ascii_lowercase();
                if !matches!(m.as_str(), "ctrl" | "control" | "shift" | "alt" | "super" | "meta") {
                    return Err(format!("Unknown modifier {m:?} (use ctrl, shift, alt, super)"));
                }
                modifiers.push(m);
            }
        }
    }
    let args: &[String] = &args;
    let effective: Vec<String> = if keys.first() == Some(&"text") && !args.is_empty() {
        let mut parts: Vec<&str> = args.iter().map(String::as_str).collect();
        if action == "type" && parts.last() == Some(&"--enter") {
            submit_enter = true;
            parts.pop();
        }
        if parts.is_empty() {
            Vec::new()
        } else {
            vec![parts.join(" ")]
        }
    } else {
        args.to_vec()
    };
    let optional = usize::from(matches!(action, "wait" | "scroll"));
    if effective.len() < keys.len().saturating_sub(optional) || effective.len() > keys.len() {
        return Err(format!("Expected: {action} {}", keys.join(" ")));
    }
    let mut payload = Map::new();
    payload.insert("op".into(), json!(action.replace('-', "_")));
    if action == "double-click" {
        payload.insert("op".into(), json!("click"));
        payload.insert("count".into(), json!(2));
    } else if action == "right-click" {
        payload.insert("op".into(), json!("click"));
        payload.insert("button".into(), json!("right"));
    }
    for (i, arg) in effective.iter().enumerate() {
        let key = keys[i];
        if key == "mode" && !matches!(arg.as_str(), "tile" | "stack") {
            return Err("Expected layout tile or stack".into());
        }
        if matches!(key, "text" | "key" | "mode") {
            payload.insert(key.into(), json!(arg));
            continue;
        }
        let n: f64 = arg
            .trim()
            .parse()
            .map_err(|_| format!("Expected numeric {key}"))?;
        if !n.is_finite() {
            return Err(format!("Expected numeric {key}"));
        }
        if matches!(key, "width" | "height" | "windowId") && (n.fract() != 0.0 || n < 1.0) {
            return Err(format!("Expected positive integer {key}"));
        }
        if key == "ms" && (n.fract() != 0.0 || !(0.0..=2_147_483_647.0).contains(&n)) {
            return Err("Invalid wait duration".into());
        }
        if n.fract() == 0.0 && n >= i64::MIN as f64 && n <= i64::MAX as f64 {
            payload.insert(key.into(), json!(n as i64));
        } else {
            payload.insert(key.into(), json!(n));
        }
    }
    if submit_enter {
        payload.insert("submit".into(), json!(true));
    }
    if !modifiers.is_empty() {
        payload.insert("modifiers".into(), json!(modifiers));
    }
    Ok(Value::Object(payload))
}

fn record_wm_telemetry(op: &str, ok: bool, actor: &str) {
    let dir = harness_home().join("wm");
    let _ = fs::create_dir_all(&dir);
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("telemetry.jsonl"))
    {
        let _ = writeln!(
            f,
            "{}",
            json!({ "ts": now_ms(), "op": op, "ok": ok, "actor": actor })
        );
    }
}

pub fn act_in_wm_session(
    name: &str,
    action: &str,
    args: &[String],
    out_path: Option<&str>,
    actor: &str,
) -> Result<Value, String> {
    if !matches!(actor, "agent" | "human") {
        return Err("--actor requires agent or human".into());
    }
    let mut payload = parse_action(action, args)?;
    let session = required_record(name)?;
    if action == "wait" {
        let ms = payload.get("ms").and_then(|v| v.as_u64()).unwrap_or(180);
        thread::sleep(Duration::from_millis(ms));
    }
    let state = wm_fetch_state(&session.endpoint()?, 3000)?;
    if matches!(action, "windows" | "status") {
        record_wm_telemetry(action, true, actor);
        return Ok(state);
    }
    let frame_seq = state.get("frameSeq").and_then(|v| v.as_u64()).unwrap_or(0);
    let mut result = json!({
        "frameSeq": frame_seq,
        "windows": state.get("windows").cloned().unwrap_or(json!([])),
        "layout": state.get("layout").cloned().unwrap_or(json!("tile")),
    });
    if !matches!(action, "look" | "wait") {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("actor".into(), json!(actor));
        }
        match wm_request(&session.endpoint()?, payload, 8000) {
            Ok(r) => {
                result = r;
                record_wm_telemetry(action, true, actor);
            }
            Err(e) => {
                record_wm_telemetry(action, false, actor);
                return Err(e);
            }
        }
        if action != "clipboard-get" {
            let _ = settle(&session.endpoint()?, frame_seq, actor, action != "clipboard-set");
        }
    } else {
        record_wm_telemetry(action, true, actor);
    }
    if let Some(p) = out_path {
        let png = wm_fetch_png(&session.endpoint()?, 5000)?;
        fs::write(p, png).map_err(|e| format!("Failed writing {p}: {e}"))?;
        if let Some(obj) = result.as_object_mut() {
            obj.insert("path".into(), json!(p));
        }
    }
    Ok(result)
}

fn is_workspace_stale(session: &WmSessionRecord, state: &Value, project_dir: &str, image: &str) -> bool {
    let has_toolbar = state
        .get("toolbar")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty());
    if !has_toolbar {
        return true;
    }
    if let Some(sp) = &session.project_dir {
        let a = fs::canonicalize(sp).unwrap_or_else(|_| PathBuf::from(sp));
        let b = fs::canonicalize(project_dir).unwrap_or_else(|_| PathBuf::from(project_dir));
        if a != b {
            return true;
        }
    }
    if session.backend == "docker" {
        if session.project_dir.is_none() {
            return true;
        }
        if let Some(cname) = &session.container_name {
            let cur = Command::new("docker")
                .args(["inspect", "--format", "{{.Image}}", cname])
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            let want = Command::new("docker")
                .args(["image", "inspect", "--format", "{{.Id}}", image])
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            if !cur.is_empty() && !want.is_empty() && cur != want {
                return true;
            }
        }
    }
    false
}

pub fn open_agent_harness_workspace(
    project_dir: &str,
    name: &str,
    port: Option<u16>,
    no_open: bool,
    isolated: bool,
    no_host_data: bool,
    wait_viewer: bool,
    docker_image: Option<&str>,
) -> Result<Value, String> {
    let isolated = isolated || no_host_data;
    let abs_proj = fs::canonicalize(project_dir)
        .unwrap_or_else(|_| PathBuf::from(project_dir))
        .to_string_lossy()
        .into_owned();
    let image = docker_image
        .map(String::from)
        .unwrap_or_else(default_image);
    if isolated {
        let _ = stop_wm_session(name);
    } else if let Ok(Some(existing)) = load_record(name) {
        if let Ok(st) = existing.endpoint().and_then(|ep| wm_fetch_state(&ep, 3000)) {
            if is_workspace_stale(&existing, &st, &abs_proj, &image) {
                let _ = stop_wm_session(name);
            }
        }
    }
    let mut started = start_wm_session(
        &StartWmOptions {
            name: Some(name.into()),
            port,
            size: Some("1440x900".into()),
            layout: Some("tile".into()),
            open_viewer: false,
            isolated,
            no_host_data,
            docker_image: Some(image),
            project_dir: Some(abs_proj.clone()),
            target: WmTarget::default(),
        },
    )?;
    let has_toolbar = started
        .pointer("/state/toolbar")
        .and_then(|v| v.as_array())
        .is_some_and(|a| !a.is_empty());
    if !has_toolbar {
        let ep = required_record(name)?.endpoint()?;
        let _ = wm_request(&ep, json!({ "op": "set_dashboard_url", "url": "native" }), 8000);
        if let Ok(st) = wm_fetch_state(&ep, 3000) {
            if let Some(obj) = started.as_object_mut() {
                obj.insert("state".into(), st);
            }
        }
    }
    let can_open_viewer = !no_open
        && (env::consts::OS == "macos"
            || (env::consts::OS == "linux"
                && !env::var("WAYLAND_DISPLAY").unwrap_or_default().is_empty()));
    let viewer = if can_open_viewer {
        let (kind, bin, mut child) = spawn_wm_viewer_child(name)?;
        let pid = child.id();
        if wait_viewer {
            let _ = child.wait();
            let _ = stop_wm_session(name);
        }
        Some(json!({ "viewer": kind, "bin": bin, "pid": pid, "url": started["url"] }))
    } else {
        None
    };
    if let Some(obj) = started.as_object_mut() {
        obj.insert("projectDir".into(), json!(abs_proj));
        obj.insert("isolated".into(), json!(isolated));
        obj.insert("viewer".into(), viewer.unwrap_or(Value::Null));
    }
    Ok(started)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_mounts_use_harness_homes_never_user_config() {
        let root = env::temp_dir().join(format!("ah-mounts-{}", std::process::id()));
        let user_home = root.join("home");
        let harness = root.join("harness");
        let project = root.join("project");
        for d in [user_home.join(".claude"), user_home.join(".codex"), project.clone(), harness.join("credentials")] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(user_home.join(".codex/auth.json"), "{}").unwrap();
        fs::write(harness.join("credentials/CLAUDE_CODE_OAUTH_TOKEN"), "secret-token").unwrap();
        // Only this test sets these variables.
        env::set_var("AGENT_HARNESS_LIVE_HOME", &user_home);
        env::set_var("AGENT_HARNESS_HOME", &harness);
        env::set_var("AGENT_WM_CONTAINER_HOME", "/home/agent");

        let args = build_docker_workspace_mounts("img", project.to_str(), false, false).unwrap();
        let joined = args.join(" ");
        let user = user_home.to_string_lossy().to_string();
        // The only thing taken from the user's home is Codex's login file, read-only.
        let user_mounts: Vec<&String> = args.iter().filter(|a| a.starts_with(&user)).collect();
        assert_eq!(user_mounts.len(), 1, "{joined}");
        assert!(user_mounts[0].ends_with(".codex/auth.json:/home/agent/.codex/auth.json:ro"));
        assert!(joined.contains(&format!("{}:/home/agent/.claude", harness.join("agents/.claude").display())));
        assert!(joined.contains(&format!("{}:/run/agent-credentials:ro", harness.join("credentials").display())));
        assert!(!joined.contains("secret-token"), "credential values never appear in docker args");
        assert!(harness.join("agents/.claude/settings.json").is_file());

        let none = build_docker_workspace_mounts("img", project.to_str(), false, true).unwrap();
        assert_eq!(none.iter().filter(|a| a.as_str() == "-v").count(), 1, "no-host-data mounts only the workspace");

        for k in ["AGENT_HARNESS_LIVE_HOME", "AGENT_HARNESS_HOME", "AGENT_WM_CONTAINER_HOME"] {
            env::remove_var(k);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn viewer_build_key_is_content_addressed() {
        // Part boundaries count, so moving text between files changes the key.
        assert_ne!(fnv1a64(&[b"ab"]), fnv1a64(&[b"a", b"b"]));
        assert_ne!(fnv1a64(&[b"a"]), fnv1a64(&[b"b"]));
        assert_eq!(fnv1a64(&[b"same"]), fnv1a64(&[b"same"]));
        let key = mac_viewer_build_key();
        assert_eq!(key.len(), 16);
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(MACOS_VIEWER_SOURCES.iter().all(|(_, src)| src.contains("import")));
    }

    #[test]
    fn rewrites_loopback_urls_for_docker_preserving_scheme_and_query() {
        assert_eq!(
            rewrite_url_for_docker("http://127.0.0.1:4173/app?a=1#h"),
            "http://host.docker.internal:4173/app?a=1#h"
        );
        assert_eq!(
            rewrite_url_for_docker("https://localhost:8443/x"),
            "https://host.docker.internal:8443/x"
        );
        assert_eq!(
            rewrite_url_for_docker("https://example.com:8443/x"),
            "https://example.com:8443/x"
        );
    }

    #[test]
    fn parses_actions_and_builds_surface_launch_commands() {
        let act = parse_action("double-click", &["100".into(), "200".into()]).unwrap();
        assert_eq!(act["op"], "click");
        assert_eq!(act["count"], 2);
        assert_eq!(act["x"], 100);
        let cmd = build_surface_launch_cmd(None, None, Some("top -b"), None, "1280x800", true).unwrap();
        assert_eq!(cmd, vec!["foot", "--", "top", "-b"]);
        assert!(parse_action("resize", &["0".into(), "100".into(), "100".into()]).is_err());
    }
}
