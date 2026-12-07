//! The Mac's side of the Linux system its desktops run in. A helper process owns that system
//! (`agent-wm-vm`, built from `macos/vm-helper`); the harness asks it, over a socket in the
//! harness's folder, to run a command inside or to make one of the system's ports reachable on
//! this Mac. The system mounts the harness's folder at the same path, so a desktop's record is
//! one file both sides read.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::harness_home;

/// How long the system may take to start and answer.
const START_TIMEOUT: Duration = Duration::from_secs(90);

/// What a command run inside printed and returned.
pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// True when this Mac's desktops are to run in the Linux system instead of Docker.
pub fn wanted() -> bool {
    !crate::guest::in_guest() && std::env::var("AGENT_HARNESS_VM").is_ok_and(|v| v == "1")
}

/// The folder holding the system's disks, its console log and the helper's socket.
pub fn vm_dir() -> PathBuf {
    harness_home().join("vm")
}

fn ask(request: &Value, timeout: Duration) -> Result<Value, String> {
    let path = vm_dir().join("control.sock");
    let mut conn = UnixStream::connect(&path).map_err(|e| format!("the desktops' system is not running ({e})"))?;
    conn.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
    writeln!(conn, "{request}").map_err(|e| format!("asking the desktops' system: {e}"))?;
    let mut line = String::new();
    BufReader::new(conn).read_line(&mut line).map_err(|e| format!("no answer from the desktops' system: {e}"))?;
    let reply: Value = serde_json::from_str(&line).map_err(|e| format!("unreadable answer from the desktops' system: {e}"))?;
    match reply["error"].as_str() {
        Some(e) => Err(e.to_string()),
        None => Ok(reply),
    }
}

fn helper_binary() -> Result<PathBuf, String> {
    if let Some(p) = std::env::var_os("AGENT_WM_VM_BIN").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    let beside = std::env::current_exe().map_err(|e| e.to_string())?.with_file_name("agent-wm-vm");
    if beside.exists() {
        return Ok(beside);
    }
    Err("agent-wm-vm was not found beside agent-harness (build it with vm/build-helper.sh, or set AGENT_WM_VM_BIN)".into())
}

/// Starts the system if it is not running, and waits until it answers.
pub fn ensure_running() -> Result<(), String> {
    let ping = json!({ "op": "run", "argv": ["ping"] });
    if ask(&ping, Duration::from_secs(5)).is_ok() {
        return Ok(());
    }
    let dir = vm_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    let log = std::fs::File::create(dir.join("helper.log")).map_err(|e| format!("creating the helper's log: {e}"))?;
    let mut helper = Command::new(helper_binary()?)
        .arg("--home")
        .arg(harness_home())
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        // Its own process group: it outlives this command and is not stopped by its Ctrl-C.
        .process_group(0)
        .spawn()
        .map_err(|e| format!("starting agent-wm-vm: {e}"))?;
    // A system that is only now starting has no desktops, whatever was recorded before.
    crate::wm_client::forget_vm_desktops();
    let started = Instant::now();
    while started.elapsed() < START_TIMEOUT {
        if ask(&ping, Duration::from_secs(5)).is_ok() {
            return Ok(());
        }
        if let Ok(Some(status)) = helper.try_wait() {
            let said = std::fs::read_to_string(dir.join("helper.log")).unwrap_or_default();
            return Err(format!("agent-wm-vm stopped ({status}): {}", said.trim()));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(format!("the desktops' system did not answer within {} s (see {})", START_TIMEOUT.as_secs(), dir.join("console.log").display()))
}

/// Runs a harness command inside the system.
pub fn run(argv: &[String], timeout: Duration) -> Result<Output, String> {
    run_with_input(argv, None, timeout)
}

/// Runs a harness command inside the system, giving it `stdin` to read.
pub fn run_with_input(argv: &[String], stdin: Option<&str>, timeout: Duration) -> Result<Output, String> {
    let mut request = json!({ "op": "run", "argv": argv });
    if let Some(text) = stdin {
        request["stdin"] = json!(text);
    }
    let reply = ask(&request, timeout)?;
    Ok(Output {
        code: reply["code"].as_i64().unwrap_or(1) as i32,
        stdout: reply["stdout"].as_str().unwrap_or_default().to_string(),
        stderr: reply["stderr"].as_str().unwrap_or_default().to_string(),
    })
}

/// Makes a port of the system reachable at the same port on this Mac's loopback address.
pub fn expose(port: u16) -> Result<(), String> {
    ask(&json!({ "op": "expose", "port": port }), Duration::from_secs(5)).map(|_| ())
}

/// Gives the system a folder of this Mac, at the path it has here, for as long as `desktop`
/// wants it. Folders inside the harness's own folder are there already.
pub fn share(dir: &std::path::Path, desktop: &str) -> Result<(), String> {
    let home = std::fs::canonicalize(harness_home()).unwrap_or_else(|_| harness_home());
    if dir.starts_with(&home) || dir.starts_with(harness_home()) {
        return Ok(());
    }
    let path = dir.to_str().ok_or_else(|| format!("{} is not a path the system can be given", dir.display()))?;
    let tag = ask(&json!({ "op": "share", "path": path, "for": desktop }), Duration::from_secs(10))?["tag"]
        .as_str()
        .ok_or("the helper did not say where the shared folder is")?
        .to_string();
    let out = run(&["mount-shared".into(), tag, path.into()], Duration::from_secs(20))?;
    if out.code == 0 { Ok(()) } else { Err(format!("sharing {path}: {}", out.stderr.trim())) }
}

/// Takes back the folders only `desktop` wanted.
pub fn unshare(desktop: &str) -> Result<(), String> {
    let reply = ask(&json!({ "op": "unshare", "for": desktop }), Duration::from_secs(10))?;
    for path in reply["freed"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        let out = run(&["unmount-shared".into(), path.into()], Duration::from_secs(20))?;
        if out.code != 0 {
            return Err(format!("letting go of {path}: {}", out.stderr.trim()));
        }
    }
    Ok(())
}

/// Stops listening for a port made reachable with `expose`.
pub fn unexpose(port: u16) -> Result<(), String> {
    ask(&json!({ "op": "unexpose", "port": port }), Duration::from_secs(5)).map(|_| ())
}

/// Shuts the system down. Desktops stop; what they installed and saved stays on its disk.
pub fn stop() -> Result<(), String> {
    ask(&json!({ "op": "stop" }), Duration::from_secs(30))?;
    crate::wm_client::forget_vm_desktops();
    Ok(())
}
