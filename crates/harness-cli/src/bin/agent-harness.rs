//! Native Rust unified CLI for `agent-harness`:
//!   open | wm | profile | sessions | models | status

use std::{env, fs, path::Path, process};

use harness_core::{
    fleet::collect_fleet_snapshot,
    models::probe_runtimes,
    profile::{
        fmt_ms_short, format_profile_text, profile_session_unified, render_profile_html,
        resolve_session_by_id, to_chrome_trace_json,
    },
    sessions::{discover_live_sessions, LiveSession},
    status::get_harness_status,
    wm_client::{
        act_in_wm_session, get_wm_status, open_agent_harness_workspace, open_wm_viewer,
        spawn_in_wm_session, start_wm_session, stop_wm_session,
        StartWmOptions, WmTarget,
    },
};

fn print_help() {
    println!(
        r#"agent-harness — Unified visual workspace & workflow profiler (native Rust)

Purpose:
  Run a shared Wayland workspace for humans, agents, and blind trials, and inspect
  measured session traces, token burn, retries, and model readiness.

Primary commands:
  agent-harness [project-dir]          Open the unified Agent Harness workspace (Launch Codex/Agy/Pi/Claude, Telemetry, Models)
  agent-harness open [dir] [--name default] [--port <port>] [--isolated] [--no-host-data] [--wait] [--no-open] [--json]
  agent-harness profile [latest|<id>|fleet] [--days 14] [--json] [--trace-out <file.json>] [--html <file.html>] [--include-waits]
                                       Execution flamechart (single session) or cross-session usage & friction telemetry (fleet)
  agent-harness vm start|stop|load-image
                                       macOS, experimental: the Linux system desktops run in when AGENT_HARNESS_VM=1
  agent-harness sessions [--all] [--json]
                                       Inspect passive live coordinator -> subagent trees (agy/codex/claude/pi)
  agent-harness models [--runtime <id>] [--all] [--live] [--stats] [--json]
                                       Inspect measured model catalogs, context windows, efforts & usage
  agent-harness status [--json]        Show detected runtimes, the environment image, and the shared tools folder (read-only)

Low-level workspace compositor plumbing:
  agent-harness wm --help              Inspect direct compositor commands (up, open, spawn, act, status, down)

Not for:
  Structured data profiling (use `data-probe`),
  or zero-context blind user trials (use `blind-check surface|user`).

"#
    );
}

fn print_wm_help() {
    println!(
        r#"agent-harness wm — Low-level agent-wm compositor commands

Usage:
  agent-harness wm up [--name default] [--port 8088] [--size 1440x900] [--layout tile|stack]
                      [--url <http://...>] [--cmd "<cmd>"] [--terminal] [--open]
  agent-harness wm open [--name default]
  agent-harness wm spawn [--name default] [--url <http://...>] [--cmd "<cmd>"] [--terminal]
                         [--label <name>] [--status <state>]
  agent-harness wm act [--name default] [--out <screen.png>] [--actor agent|human] <action> ...
  agent-harness wm status|down [--name default] [--json]
  agent-harness wm exec [--name default] [-i] -- <command> ...   Run a command inside the desktop
  agent-harness wm put [--name default] <folder> <folder inside> Copy a folder's contents into it"#
    );
}

/// `wm exec [--name N] [-i] -- <command>...` and `wm put [--name N] <folder> <folder inside>`:
/// reaching into a desktop to set it up or check it, wherever it runs.
fn run_wm_reach(action: &str, args: &[String]) -> Result<(), String> {
    use harness_core::wm_client::{exec_in_desktop, put_in_desktop};
    use std::io::{Read, Write};
    let mut name = "default".to_string();
    let mut input = false;
    let mut i = 0;
    while i < args.len() && args[i] != "--" {
        match args[i].as_str() {
            "--name" if i + 1 < args.len() => {
                name = args[i + 1].clone();
                i += 1;
            }
            "-i" if action == "exec" => input = true,
            a if a.starts_with('-') => return Err(format!("Unknown option: {a}")),
            _ => break,
        }
        i += 1;
    }
    let rest = if args.get(i).is_some_and(|a| a == "--") { &args[i + 1..] } else { &args[i..] };
    if action == "put" {
        let [from, to] = rest else { return Err("Usage: agent-harness wm put [--name default] <folder> <folder inside the desktop>".into()) };
        return put_in_desktop(&name, Path::new(from), to);
    }
    if rest.is_empty() {
        return Err("Usage: agent-harness wm exec [--name default] [-i] -- <command> ...".into());
    }
    let mut stdin = Vec::new();
    if input {
        std::io::stdin().read_to_end(&mut stdin).map_err(|e| format!("reading input: {e}"))?;
    }
    let out = exec_in_desktop(&name, rest, input.then_some(stdin.as_slice()))?;
    let _ = std::io::stdout().write_all(&out.stdout);
    let _ = std::io::stderr().write_all(&out.stderr);
    process::exit(out.code);
}

fn run_wm(args: &[String]) -> Result<(), String> {
    let Some(action) = args.first().map(String::as_str) else {
        print_wm_help();
        return Ok(());
    };
    if matches!(action, "-h" | "--help") {
        print_wm_help();
        return Ok(());
    }
    if matches!(action, "exec" | "put") {
        return run_wm_reach(action, &args[1..]);
    }
    let allowed: &[&str] = match action {
        "up" => &["port", "size", "layout", "url", "cmd", "terminal", "open", "label", "status"],
        "open" | "down" | "status" => &[],
        "spawn" => &["url", "cmd", "terminal", "label", "status"],
        "act" => &["out", "actor"],
        _ => return Err("Usage: agent-harness wm up|open|status|down|spawn|act|exec|put".into()),
    };
    let mut as_json = false;
    let mut flags = std::collections::HashMap::<String, String>::new();
    let mut words: Vec<String> = Vec::new();
    let tokens = &args[1..];
    let mut i = 0;
    while i < tokens.len() {
        let tok = &tokens[i];
        if tok == "--" {
            words.extend(tokens[i + 1..].iter().cloned());
            break;
        }
        if !tok.starts_with("--") {
            words.push(tok.clone());
            i += 1;
            continue;
        }
        let flag = &tok[2..];
        // Action flags understood by the shared action parser (same as the blind actor's wm-act).
        if action == "act" && matches!(flag, "enter" | "mods") {
            words.push(tok.clone());
            if flag == "mods" {
                if let Some(v) = tokens.get(i + 1) {
                    words.push(v.clone());
                    i += 1;
                }
            }
            i += 1;
            continue;
        }
        if flag == "json" {
            as_json = true;
            i += 1;
            continue;
        }
        if flag != "name" && !allowed.contains(&flag) {
            return Err(format!("Unknown option for wm {action}: {tok}"));
        }
        if matches!(flag, "open" | "terminal" | "all" | "watch") {
            flags.insert(flag.into(), "true".into());
            i += 1;
            continue;
        }
        i += 1;
        let Some(val) = tokens.get(i).filter(|v| !v.starts_with("--")) else {
            return Err(format!("Expected a value after {tok}"));
        };
        flags.insert(flag.into(), val.clone());
        i += 1;
    }
    if action != "act" && !words.is_empty() {
        return Err(format!("Unexpected argument for wm {action}: {}", words[0]));
    }

    let name = flags.get("name").map(String::as_str).unwrap_or("default");
    if let Some(l) = flags.get("layout") {
        if !matches!(l.as_str(), "tile" | "stack") {
            return Err("--layout requires tile or stack".into());
        }
    }
    if let Some(a) = flags.get("actor") {
        if !matches!(a.as_str(), "agent" | "human") {
            return Err("--actor requires agent or human".into());
        }
    }
    let target = WmTarget {
        url: flags.get("url").cloned(),
        cmd: flags.get("cmd").cloned(),
        terminal: flags.contains_key("terminal"),
        label: flags.get("label").cloned(),
        status: flags.get("status").cloned(),
    };

    let result = match action {
        "up" => {
            let port = match flags.get("port") {
                Some(p) => Some(
                    p.parse::<u16>()
                        .ok()
                        .filter(|&v| v >= 1)
                        .ok_or_else(|| "Expected a port from 1 to 65535".to_string())?,
                ),
                None => None,
            };
            start_wm_session(
                &StartWmOptions {
                    name: Some(name.into()),
                    port,
                    size: flags.get("size").cloned(),
                    layout: flags.get("layout").cloned(),
                    open_viewer: flags.contains_key("open"),
                    isolated: false,
                    no_host_data: false,
                    docker_image: None,
                    project_dir: None,
                    target,
                },
            )?
        }
        "open" => open_wm_viewer(name)?,
        "spawn" => spawn_in_wm_session(name, &target)?,
        "act" => act_in_wm_session(
            name,
            words.first().map(String::as_str).unwrap_or(""),
            if words.len() > 1 { &words[1..] } else { &[] },
            flags.get("out").map(String::as_str),
            flags.get("actor").map(String::as_str).unwrap_or("agent"),
        )?,
        "status" => get_wm_status(name)?,
        "down" => stop_wm_session(name)?,
        _ => unreachable!(),
    };

    if !as_json && result.get("reused").is_some() {
        let verb = if result["reused"].as_bool() == Some(true) { "Reused" } else { "Started" };
        println!(
            "{verb} workspace {} at {}",
            result["name"].as_str().unwrap_or(name),
            result["url"].as_str().unwrap_or("")
        );
    } else {
        println!("{}", serde_json::to_string_pretty(&result).unwrap_or_else(|_| "{}".into()));
    }
    Ok(())
}

fn run_profile(args: &[String]) -> Result<(), String> {
    let mut as_json = false;
    let mut trace_out = String::new();
    let mut html_out = String::new();
    let mut pos: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--json" {
            as_json = true;
        } else if a == "--include-waits" {
            // Accepted for compatibility
        } else if a == "--days" || a == "--limit" {
            i += 1;
            let ok = args
                .get(i)
                .and_then(|s| s.parse::<u64>().ok())
                .is_some_and(|n| n >= 1);
            if !ok {
                return Err(format!("Expected a positive integer after {a}"));
            }
        } else if a == "--trace-out" || a == "--html" {
            i += 1;
            let Some(dest) = args.get(i).filter(|d| !d.starts_with("--")) else {
                return Err(format!("Expected a file path after {a}"));
            };
            if a == "--html" {
                html_out = dest.clone();
            } else {
                trace_out = dest.clone();
            }
        } else {
            pos.push(a.clone());
        }
        i += 1;
    }

    if pos.first().map(String::as_str) == Some("fleet") {
        let snap = collect_fleet_snapshot(&[]);
        if as_json {
            println!("{}", serde_json::to_string_pretty(&snap).unwrap());
        } else {
            println!(
                "Fleet Telemetry | sessions={} | app/wm spans={} ({}) | errors={}",
                snap.sessions_count,
                snap.app_spans_count,
                fmt_ms_short(snap.total_app_ms),
                snap.total_errors
            );
            for op in snap.top_operations.iter().take(10) {
                println!(
                    "  - {:28} {:5} calls | {:8} tot | p95 {:8} | {} err",
                    op.key,
                    op.calls,
                    fmt_ms_short(op.total_ms),
                    fmt_ms_short(op.p95_ms),
                    op.errors
                );
            }
        }
        return Ok(());
    }

    let query = pos.first().map(String::as_str).unwrap_or("latest");
    let (file, sid, runtime) = resolve_session_by_id(query)?;
    let prof = profile_session_unified(&file, &sid, &runtime);

    if !trace_out.is_empty() {
        let p = Path::new(&trace_out);
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(p, serde_json::to_string(&to_chrome_trace_json(&prof)).unwrap())
            .map_err(|e| format!("Failed writing trace {trace_out}: {e}"))?;
        if !as_json {
            eprintln!("Wrote Perfetto trace: {trace_out}");
        }
    }
    if !html_out.is_empty() {
        let p = Path::new(&html_out);
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(p, render_profile_html(&prof))
            .map_err(|e| format!("Failed writing HTML {html_out}: {e}"))?;
        if !as_json {
            eprintln!("Wrote HTML flamegraph: {html_out}");
        }
    }
    if as_json {
        println!("{}", serde_json::to_string_pretty(&prof).unwrap());
    } else {
        println!("{}", format_profile_text(&prof));
    }
    Ok(())
}

fn format_sessions_tree(sessions: &[LiveSession]) -> String {
    if sessions.is_empty() {
        return "No live sessions found.".into();
    }
    let mut lines = Vec::new();
    for s in sessions {
        let short_id: String = s.id.chars().take(8).collect();
        let model = match s.model.as_deref().filter(|m| !m.is_empty()) {
            Some(m) => format!(" · {m}"),
            None => String::new(),
        };
        let title: String = s.label.chars().take(68).collect();
        lines.push(format!("[{}] {:7} {short_id}{model} — {title}", s.runtime, s.status));
    }
    lines.join("\n")
}

fn run_launch_workspace(args: &[String], initial_dir: Option<&str>) -> Result<(), String> {
    let mut dir = initial_dir.map(String::from).unwrap_or_default();
    let mut name = "default".to_string();
    let mut port: Option<u16> = None;
    let mut no_open = false;
    let mut isolated = false;
    let mut no_host_data = false;
    let mut wait_viewer = false;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--no-open" {
            no_open = true;
        } else if tok == "--isolated" {
            isolated = true;
        } else if tok == "--no-host-data" {
            no_host_data = true;
        } else if tok == "--wait" {
            wait_viewer = true;
        } else if tok == "--json" {
            as_json = true;
        } else if tok == "--name" && i + 1 < args.len() {
            i += 1;
            name = args[i].clone();
        } else if tok == "--port" && i + 1 < args.len() {
            i += 1;
            port = Some(
                args[i]
                    .parse::<u16>()
                    .map_err(|_| format!("Invalid port: {}", args[i]))?,
            );
        } else if !tok.starts_with('-') && dir.is_empty() {
            dir = tok.clone();
        } else {
            return Err(format!("Unknown option: {tok}"));
        }
        i += 1;
    }
    if isolated && name == "default" {
        name = format!("iso-{}", std::process::id());
    }
    let cwd = env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".into());
    let proj = if dir.is_empty() { cwd } else { dir };
    let res = open_agent_harness_workspace(&proj, &name, port, no_open, isolated, no_host_data, wait_viewer, None)?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&res).unwrap());
    } else {
        println!(
            "Agent Harness workspace \"{}\" ready ({})",
            res["name"].as_str().unwrap_or(&name),
            res["backend"].as_str().unwrap_or("docker")
        );
        println!("  Project:    {}", res["projectDir"].as_str().unwrap_or(&proj));
        println!("  Compositor: {}", res["url"].as_str().unwrap_or(""));
        if let Some(pid) = res.pointer("/viewer/pid").and_then(|v| v.as_u64()) {
            let kind = res.pointer("/viewer/viewer").and_then(|v| v.as_str()).unwrap_or("native");
            println!("  Viewer:     {kind} (pid {pid})");
        }
    }
    Ok(())
}

/// On a Mac whose desktops run in the Linux system, starting and stopping a desktop is that
/// system's work: the command is run there, and the desktop's port is then made reachable here.
/// Returns None for every command this Mac runs itself.
fn run_in_vm(args: &[String]) -> Option<Result<(), String>> {
    use harness_core::{guest, vm, wm_client};
    let starts = match (args.first().map(String::as_str), args.get(1).map(String::as_str)) {
        (Some("open"), _) | (Some("wm"), Some("up")) => true,
        (Some("wm"), Some("down" | "exec" | "put")) => false,
        _ => return None,
    };
    let reach = args.get(1).filter(|a| matches!(a.as_str(), "exec" | "put")).cloned();
    let name = args
        .iter()
        .position(|a| a == "--name")
        .and_then(|i| args.get(i + 1))
        .map_or("default", String::as_str);
    let was_here = wm_client::vm_desktop_port(name);
    if guest::in_guest() || !(was_here.is_some() || (starts && vm::wanted())) {
        return None;
    }
    Some((|| {
        let mut argv = args.to_vec();
        let view = args[0] == "open" && !args.iter().any(|a| a == "--no-open");
        let mut folder = None;
        if args[0] == "open" {
            // The folder is named by its full path, which is where the system will have it too.
            let at = (1..argv.len()).find(|&i| !argv[i].starts_with('-') && !matches!(argv[i - 1].as_str(), "--name" | "--port"));
            let dir = match at {
                Some(i) => argv[i].clone(),
                None => env::current_dir().map_err(|e| e.to_string())?.to_string_lossy().into_owned(),
            };
            let dir = std::fs::canonicalize(&dir).map_err(|e| format!("{dir}: {e}"))?;
            match at {
                Some(i) => argv[i] = dir.to_string_lossy().into_owned(),
                None => argv.insert(1, dir.to_string_lossy().into_owned()),
            }
            if view {
                argv.push("--no-open".into());
            }
            folder = Some(dir);
        }
        argv.retain(|a| a != "--open");
        if starts && was_here.is_none() {
            // A desktop of this name running on this Mac itself moves: one name, one desktop.
            wm_client::stop_wm_session(name)?;
        }
        vm::ensure_running()?;
        // A new desktop's port has to be free on this Mac, where it will be reached, which the
        // system cannot see. A desktop that is already there keeps the port it has.
        let fresh = starts && wm_client::vm_desktop_port(name).is_none();
        if fresh {
            let at = argv.iter().position(|a| a == "--port");
            let wanted = match at.and_then(|i| argv.get(i + 1)) {
                Some(p) => Some(p.parse::<u16>().map_err(|_| format!("Invalid port: {p}"))?),
                None => None,
            };
            let port = wm_client::port_for_new_desktop(wanted)?;
            if at.is_none() {
                argv.extend(["--port".into(), port.to_string()]);
            }
        } else if let Some(port) = was_here.filter(|_| starts && !argv.iter().any(|a| a == "--port")) {
            // Should the system start it afresh, it stays where this Mac already reaches it.
            argv.extend(["--port".into(), port.to_string()]);
        }
        if let Some(dir) = &folder {
            vm::share(dir, name)?;
        }
        if let Some(reach) = reach.as_deref() {
            return reach_in_vm(reach, name, argv);
        }
        let out = vm::run(&argv, std::time::Duration::from_secs(180))?;
        print!("{}", out.stdout);
        if out.code != 0 {
            return Err(out.stderr.trim().trim_start_matches("Error: ").to_string());
        }
        eprint!("{}", out.stderr);
        if let Some(port) = was_here.filter(|_| !starts) {
            vm::unshare(name)?;
            return vm::unexpose(port);
        }
        let port = wm_client::vm_desktop_port(name).ok_or("the desktop started but left no record")?;
        if let Err(e) = vm::expose(port) {
            if fresh {
                // Not reachable, so not left running.
                let _ = vm::run(&["wm".into(), "down".into(), "--name".into(), name.into()], std::time::Duration::from_secs(60));
            }
            return Err(e);
        }
        if fresh {
            wm_client::forget_others_on_port(name, port);
        }
        if view {
            open_wm_viewer(name)?;
        }
        Ok(())
    })())
}

/// `wm exec` and `wm put` for a desktop in the Linux system: the same command, run there. What
/// `put` copies is shared with the system first; what `exec` reads is sent along as text.
fn reach_in_vm(reach: &str, name: &str, mut argv: Vec<String>) -> Result<(), String> {
    use harness_core::vm;
    use std::io::Read;
    let limit = std::time::Duration::from_secs(600);
    if reach == "put" {
        // The folder to copy is the last but one word: `wm put [--name N] <folder> <folder inside>`.
        let at = argv.len().checked_sub(2).filter(|&i| i >= 2).ok_or("wm put takes a folder and a folder inside the desktop")?;
        let from = std::fs::canonicalize(&argv[at]).map_err(|e| format!("{}: {e}", argv[at]))?;
        vm::share(&from, name)?;
        argv[at] = from.to_string_lossy().into_owned();
        let out = vm::run(&argv, limit)?;
        return if out.code == 0 { Ok(()) } else { Err(out.stderr.trim().trim_start_matches("Error: ").to_string()) };
    }
    let before_command = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
    let input = argv[..before_command].iter().any(|a| a == "-i");
    let mut text = String::new();
    if input {
        std::io::stdin().read_to_string(&mut text).map_err(|e| format!("reading input (it must be text): {e}"))?;
    }
    let out = vm::run_with_input(&argv, input.then_some(text.as_str()), limit)?;
    print!("{}", out.stdout);
    eprint!("{}", out.stderr);
    process::exit(out.code);
}

/// `agent-harness guest control|link`: what the Linux system runs for each connection from the
/// Mac (see `harness_core::guest`).
fn run_guest(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("control") => harness_core::guest::serve_control(std::io::stdin(), std::io::stdout()),
        Some("link") => harness_core::guest::serve_links(),
        _ => Err("Usage: agent-harness guest control|link (run by the Linux system, not by hand)".into()),
    }
}

/// `agent-harness vm start|stop|load-image`: the Linux system a Mac's desktops run in.
fn run_vm(args: &[String]) -> Result<(), String> {
    use harness_core::vm;
    match args.first().map(String::as_str) {
        Some("start") => vm::ensure_running(),
        Some("stop") => vm::stop(),
        Some("load-image") => {
            // Until the system pulls its image itself: copy this Mac's Docker image into it.
            let image = harness_core::wm_client::default_image();
            let tar = vm::vm_dir().join("image.tar");
            vm::ensure_running()?;
            let saved = process::Command::new("docker")
                .args(["save", &image, "-o"])
                .arg(&tar)
                .status()
                .map_err(|e| format!("docker save: {e}"))?;
            if !saved.success() {
                return Err(format!("docker save {image} failed"));
            }
            let out = vm::run(&["load-image".into(), tar.to_string_lossy().into_owned()], std::time::Duration::from_secs(900));
            let _ = std::fs::remove_file(&tar);
            let out = out?;
            print!("{}", out.stdout);
            if out.code == 0 { Ok(()) } else { Err(out.stderr.trim().to_string()) }
        }
        _ => Err("Usage: agent-harness vm start|stop|load-image".into()),
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let sub = args.first().map(String::as_str);
    let rest = if args.len() > 1 { &args[1..] } else { &[] };

    if matches!(sub, Some("-h" | "--help" | "help")) {
        print_help();
        process::exit(0);
    }

    let has_flag = |f: &str| rest.iter().any(|a| a == f);
    let get_arg = |k: &str, d: &str| -> String {
        for (i, a) in rest.iter().enumerate() {
            if a == k {
                if let Some(v) = rest.get(i + 1) {
                    return v.clone();
                }
            }
        }
        d.to_string()
    };

    let outcome: Result<(), String> = match sub {
        _ if let Some(done) = run_in_vm(&args) => done,
        Some("guest") => run_guest(rest),
        Some("vm") => run_vm(rest),
        None => run_launch_workspace(&[], None),
        Some("open") => run_launch_workspace(rest, None),
        Some("wm") => run_wm(rest),
        Some("profile") => run_profile(rest),
        Some("sessions") => {
            let as_json = has_flag("--json");
            let all_flag = has_flag("--all");
            let all = discover_live_sessions(64);
            let active: Vec<LiveSession> = all
                .iter()
                .filter(|s| s.status == "running" || s.status == "blocked")
                .cloned()
                .collect();
            let list: Vec<LiveSession> = if all_flag {
                all
            } else if !active.is_empty() {
                active
            } else {
                all.into_iter().take(15).collect()
            };
            if as_json {
                println!("{}", serde_json::to_string_pretty(&list).unwrap());
            } else {
                println!("{}", format_sessions_tree(&list));
            }
            Ok(())
        }
        Some("models") => {
            let as_json = has_flag("--json");
            let rt_filter = get_arg("--runtime", "");
            let mut runtimes = probe_runtimes();
            if !rt_filter.is_empty() {
                runtimes.retain(|r| r.id == rt_filter);
            }
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "runtimes": runtimes })).unwrap()
                );
            } else {
                for r in &runtimes {
                    let st = if r.ready { "ready" } else if r.installed { "installed" } else { "absent" };
                    let dm = if r.default_model.is_empty() { "-" } else { &r.default_model };
                    println!("  - {:9} {:9} | default={dm} | {}", r.id, st, r.auth_detail);
                }
            }
            Ok(())
        }
        Some("status") => {
            let summary = get_harness_status();
            if has_flag("--json") {
                println!("{}", serde_json::to_string_pretty(&summary).unwrap());
            } else {
                println!(
                    "agent-harness ({}, native Rust)",
                    summary["platform"].as_str().unwrap_or("")
                );
                println!("Environment image: {}", summary["image"].as_str().unwrap_or(""));
                println!("Shared tools: {}", summary["sharedTools"].as_str().unwrap_or(""));
                println!("Agent homes: {}", summary["agentHomes"].as_str().unwrap_or(""));
                let creds: Vec<&str> = summary["credentials"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                    .unwrap_or_default();
                println!(
                    "Credentials ({}): {}\n",
                    summary["credentialsDir"].as_str().unwrap_or(""),
                    if creds.is_empty() { "none".into() } else { creds.join(", ") }
                );
                println!("Runtimes:");
                if let Some(arr) = summary["runtimes"].as_array() {
                    for r in arr {
                        let id = r["id"].as_str().unwrap_or("");
                        let st = if r["ready"].as_bool() == Some(true) {
                            format!("ready ({})", r["bin"].as_str().unwrap_or(""))
                        } else if r["installed"].as_bool() == Some(true) {
                            format!("installed ({})", r["bin"].as_str().unwrap_or(""))
                        } else {
                            "not installed".into()
                        };
                        println!("  - {:9} {}", id, st);
                    }
                }
            }
            Ok(())
        }
        Some(dir) if !dir.starts_with('-') && Path::new(dir).is_dir() => {
            run_launch_workspace(rest, Some(dir))
        }
        Some(other) => {
            eprintln!("Unknown subcommand: {other}\n");
            print_help();
            process::exit(2);
        }
    };

    if let Err(err) = outcome {
        eprintln!("{err}");
        process::exit(1);
    }
}
