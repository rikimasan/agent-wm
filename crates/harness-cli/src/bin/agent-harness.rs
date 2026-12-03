//! Native Rust unified CLI for `agent-harness`:
//!   open | wm | profile | sessions | models | status | init | uninstall

use std::{env, fs, path::Path, process};

use harness_core::{
    fleet::collect_fleet_snapshot,
    models::probe_runtimes,
    profile::{
        fmt_ms_short, format_profile_text, profile_session_unified, render_profile_html,
        resolve_session_by_id, to_chrome_trace_json,
    },
    sessions::{discover_live_sessions, LiveSession},
    setup::{get_harness_status, install_harness, uninstall_harness},
    wm_client::{
        act_in_wm_session, get_wm_status, open_agent_harness_workspace, open_wm_viewer,
        package_root_from_exe, spawn_in_wm_session, start_wm_session, stop_wm_session,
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
  agent-harness sessions [--all] [--json]
                                       Inspect passive live coordinator -> subagent trees (agy/codex/claude/pi)
  agent-harness models [--runtime <id>] [--all] [--live] [--stats] [--json]
                                       Inspect measured model catalogs, context windows, efforts & usage
  agent-harness status [--json]        Show detected runtimes, defaults, and rule links (read-only)
  agent-harness init [options]         Opt-in: link global AGENTS.md, native hooks, and ~/.workbench
  agent-harness uninstall [--dry-run]  Remove symlinks & hooks created by agent-harness init

Low-level workspace compositor plumbing:
  agent-harness wm --help              Inspect direct compositor commands (up, open, spawn, act, status, down)

Not for:
  Structured data profiling (use `data-probe`),
  or zero-context blind user trials (use `blind-check surface|user`).

Init options:
  --dry-run                    Preview changes without touching any files
  --runtimes auto|all|a,b      Target runtimes (default: auto-detected)
  --no-workbench-wrappers      Skip ~/.workbench/bin wrappers"#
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
  agent-harness wm status|down [--name default] [--json]"#
    );
}

fn run_wm(args: &[String], package_root: &Path) -> Result<(), String> {
    let Some(action) = args.first().map(String::as_str) else {
        print_wm_help();
        return Ok(());
    };
    if matches!(action, "-h" | "--help") {
        print_wm_help();
        return Ok(());
    }
    let allowed: &[&str] = match action {
        "up" => &["port", "size", "layout", "url", "cmd", "terminal", "open", "label", "status"],
        "open" | "down" | "status" => &[],
        "spawn" => &["url", "cmd", "terminal", "label", "status"],
        "act" => &["out", "actor"],
        _ => return Err("Usage: agent-harness wm up|open|status|down|spawn|act".into()),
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
                package_root,
            )?
        }
        "open" => open_wm_viewer(name, package_root)?,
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

fn run_launch_workspace(args: &[String], initial_dir: Option<&str>, package_root: &Path) -> Result<(), String> {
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
    let res = open_agent_harness_workspace(&proj, &name, port, no_open, isolated, no_host_data, wait_viewer, None, package_root)?;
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

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let package_root = package_root_from_exe();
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
        None => run_launch_workspace(&[], None, &package_root),
        Some("open") => run_launch_workspace(rest, None, &package_root),
        Some("wm") => run_wm(rest, &package_root),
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
            let summary = get_harness_status(&package_root);
            if has_flag("--json") {
                println!("{}", serde_json::to_string_pretty(&summary).unwrap());
            } else {
                println!(
                    "agent-harness ({}, native Rust)",
                    summary["platform"].as_str().unwrap_or("")
                );
                println!("Package root: {}\n", summary["packageRoot"].as_str().unwrap_or(""));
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
                        let rules = r["instructionsState"].as_str().unwrap_or("absent");
                        println!("  - {:9} {} | rules: {}", id, st, rules);
                    }
                }
                match summary["installProblems"].as_array() {
                    Some(p) if !p.is_empty() => {
                        println!("\nInstall problems:");
                        for x in p {
                            println!("  ! {}", x.as_str().unwrap_or(""));
                        }
                    }
                    _ => println!("\nInstall: healthy (hooks resolve, workbench wrappers run)"),
                }
            }
            Ok(())
        }
        Some("init") => install_harness(
            &package_root,
            &get_arg("--runtimes", "auto"),
            has_flag("--dry-run"),
            has_flag("--no-workbench-wrappers"),
        ),
        Some("uninstall") => uninstall_harness(
            &get_arg("--runtimes", "auto"),
            has_flag("--dry-run"),
        ),
        Some(dir) if !dir.starts_with('-') && Path::new(dir).is_dir() => {
            run_launch_workspace(rest, Some(dir), &package_root)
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
