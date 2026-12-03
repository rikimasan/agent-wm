//! Native Rust opt-in setup (`agent-harness init`, `uninstall`, `status`):
//! links global AGENTS.md rules, wires native `harness-hook` for agy/claude/codex,
//! symlinks Pi extensions, and manages `~/.workbench/bin` wrappers.

use std::{
    env, fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
};

use serde_json::{json, Map, Value};

use crate::{home_dir, models::probe_runtimes};

const HOOK_SESSION_START: &str = "agent-harness-session-start";
const HOOK_PRE_INVOCATION: &str = "agent-harness-workbench-refresh";
const HOOK_POST_TOOL_USE: &str = "agent-harness-permission-audit";
const LEGACY_STOP_HOOK: &str = "agent-harness-stop-review";

const BIN_WRAPPERS: [(&str, &str); 3] = [
    ("agent-harness", "bin/agent-harness"),
    ("blind-check", "bin/blind-check"),
    ("data-probe", "bin/data-probe"),
];
const LEGACY_WRAPPERS: [&str; 5] = ["harness-sync", "agent-tree", "bench-cmd", "http-probe", "web-probe"];
const ALL_RUNTIMES: [&str; 6] = ["agy", "pi", "claude", "codex", "opencode", "gemini"];

fn quote_sh(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn resolve_harness_hook_bin(package_root: &Path) -> PathBuf {
    let release = package_root.join("target").join("release").join("harness-hook");
    if release.is_file() {
        return release;
    }
    package_root.join("bin").join("harness-hook")
}

fn runtime_paths(id: &str, home: &Path) -> (PathBuf, PathBuf) {
    match id {
        "agy" => (home.join(".gemini/config"), home.join(".gemini/config/AGENTS.md")),
        "pi" => (home.join(".pi/agent"), home.join(".pi/agent/AGENTS.md")),
        "claude" => (home.join(".claude"), home.join(".claude/CLAUDE.md")),
        "codex" => (home.join(".codex"), home.join(".codex/AGENTS.md")),
        "opencode" => (home.join(".config/opencode"), home.join(".config/opencode/AGENTS.md")),
        "gemini" => (home.join(".gemini"), home.join(".gemini/GEMINI.md")),
        _ => (home.join(format!(".{id}")), home.join(format!(".{id}/AGENTS.md"))),
    }
}

pub fn is_owned_session_start_cmd(cmd: &str) -> bool {
    if cmd.contains("harness-hook") && cmd.contains("session-start") {
        return true;
    }
    if cmd.contains("agy-session-start.js") {
        return cmd.contains("agent-harness")
            || cmd.contains("--format claude")
            || cmd.contains("--format codex")
            || cmd.contains("--format agy")
            || cmd.contains("--format=claude")
            || cmd.contains("--format=codex")
            || cmd.contains("--format=agy");
    }
    false
}

/// Any hook command `agent-harness init` owns (SessionStart or the per-turn pre-invocation refresh).
pub fn is_owned_hook_cmd(cmd: &str) -> bool {
    is_owned_session_start_cmd(cmd)
        || (cmd.contains("harness-hook") && cmd.contains("pre-invocation"))
}

/// A `~/.workbench/bin` entry is a removable legacy wrapper only if it is a tiny `exec` shim
/// pointing into this package — never a real tool an agent built there.
fn is_owned_legacy_wrapper(path: &Path, package_root: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else { return false };
    if meta.len() > 1024 {
        return false;
    }
    fs::read_to_string(path).is_ok_and(|body| {
        body.contains("exec ") && body.contains(&*package_root.to_string_lossy())
    })
}

fn read_json_object_or_empty(path: &Path) -> Result<Map<String, Value>, String> {
    if !path.exists() {
        return Ok(Map::new());
    }
    let raw = fs::read_to_string(path).map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
    let val: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("Malformed JSON in {}: {e}", path.display()))?;
    match val {
        Value::Object(m) => Ok(m),
        _ => Err(format!(
            "Malformed JSON in {}: expected a top-level JSON object",
            path.display()
        )),
    }
}

/// Replace `path` with `text` atomically: write a sibling temp file, then rename over it.
/// If `path` is a symlink (e.g. into a dotfiles repo) the link's target is replaced, so the
/// link itself survives. File permissions of an existing target are preserved.
fn write_config_atomic(path: &Path, text: &str) -> Result<(), String> {
    let target = if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        fs::canonicalize(path).map_err(|e| format!("Failed resolving symlink {}: {e}", path.display()))?
    } else {
        path.to_path_buf()
    };
    let name = target.file_name().and_then(|n| n.to_str()).unwrap_or("config");
    let tmp = target.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    fs::write(&tmp, text).map_err(|e| format!("Failed writing {}: {e}", tmp.display()))?;
    if let Ok(meta) = fs::metadata(&target) {
        let _ = fs::set_permissions(&tmp, meta.permissions());
    }
    fs::rename(&tmp, &target).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Failed replacing {}: {e}", target.display())
    })
}

fn write_json_config(path: &Path, obj: Map<String, Value>) -> Result<(), String> {
    let text = serde_json::to_string_pretty(&Value::Object(obj)).map_err(|e| e.to_string())? + "\n";
    write_config_atomic(path, &text)
}

/// Write back a config after stripping our entries; delete it if nothing of the user's remains.
fn write_or_remove_json_config(path: &Path, obj: Map<String, Value>) -> Result<(), String> {
    if obj.is_empty() {
        fs::remove_file(path).map_err(|e| format!("Failed removing {}: {e}", path.display()))
    } else {
        write_json_config(path, obj)
    }
}

/// A symlink at `link` is ours if it points at `<package root>/<rel>` for this or an earlier
/// checkout of the package (same package-relative suffix). Anything else is the user's.
fn is_owned_link(link: &Path, rel: &Path) -> bool {
    fs::read_link(link).is_ok_and(|t| t.ends_with(rel))
}

fn strip_owned_session_start(obj: &mut Map<String, Value>) -> bool {
    let a = strip_owned_event(obj, "SessionStart");
    let b = strip_owned_event(obj, "UserPromptSubmit");
    a || b
}

fn strip_owned_event(obj: &mut Map<String, Value>, event: &str) -> bool {
    let Some(Value::Object(hooks)) = obj.get_mut("hooks") else {
        return false;
    };
    let Some(Value::Array(entries)) = hooks.get_mut(event) else {
        return false;
    };
    let mut removed = false;
    let mut next = Vec::with_capacity(entries.len());
    for entry in entries.drain(..) {
        let Value::Object(mut rec) = entry else {
            next.push(entry);
            continue;
        };
        if rec
            .get("command")
            .and_then(|v| v.as_str())
            .is_some_and(is_owned_hook_cmd)
        {
            removed = true;
            continue;
        }
        if let Some(Value::Array(inner)) = rec.get_mut("hooks") {
            let orig_len = inner.len();
            inner.retain(|h| {
                let owned = h
                    .get("command")
                    .and_then(|v| v.as_str())
                    .is_some_and(is_owned_hook_cmd);
                if owned {
                    removed = true;
                }
                !owned
            });
            if inner.is_empty() && orig_len > 0 {
                continue;
            }
        }
        next.push(Value::Object(rec));
    }
    if !removed {
        *entries = next;
        return false;
    }
    if next.is_empty() {
        hooks.remove(event);
        if hooks.is_empty() {
            obj.remove("hooks");
        }
    } else {
        hooks.insert(event.into(), Value::Array(next));
    }
    true
}

fn upsert_session_start(obj: &mut Map<String, Value>, entry: Value) {
    upsert_owned_event(obj, "SessionStart", entry);
}

fn upsert_owned_event(obj: &mut Map<String, Value>, event: &str, entry: Value) {
    strip_owned_event(obj, event);
    let hooks = obj
        .entry("hooks".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !hooks.is_object() {
        *hooks = Value::Object(Map::new());
    }
    let arr = hooks
        .as_object_mut()
        .unwrap()
        .entry(event.to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !arr.is_array() {
        *arr = Value::Array(Vec::new());
    }
    arr.as_array_mut().unwrap().push(entry);
}

fn resolve_targets(runtimes_arg: &str, home: &Path) -> Result<Vec<String>, String> {
    if runtimes_arg == "all" {
        return Ok(ALL_RUNTIMES.iter().map(|s| s.to_string()).collect());
    }
    if runtimes_arg == "auto" {
        let probed = probe_runtimes();
        return Ok(probed
            .into_iter()
            .filter(|r| r.installed || runtime_paths(&r.id, home).0.exists())
            .map(|r| r.id)
            .collect());
    }
    let req: Vec<String> = runtimes_arg
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let invalid: Vec<&str> = req
        .iter()
        .filter(|id| !ALL_RUNTIMES.contains(&id.as_str()))
        .map(String::as_str)
        .collect();
    if !invalid.is_empty() {
        return Err(format!(
            "Unknown runtime(s): {}. Valid runtimes: {}",
            invalid.join(", "),
            ALL_RUNTIMES.join(", ")
        ));
    }
    Ok(req)
}

/// Absolute paths inside single quotes (how `init` writes hook commands), e.g. `'/x/harness-hook' session-start`.
fn quoted_abs_paths(cmd: &str) -> Vec<PathBuf> {
    cmd.split('\'')
        .skip(1)
        .step_by(2)
        .filter(|p| p.starts_with('/'))
        .map(PathBuf::from)
        .collect()
}

fn collect_hook_commands(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            if let Some(c) = m.get("command").and_then(|c| c.as_str()) {
                out.push(c.to_string());
            }
            m.values().for_each(|x| collect_hook_commands(x, out));
        }
        Value::Array(a) => a.iter().for_each(|x| collect_hook_commands(x, out)),
        _ => {}
    }
}

/// Behavioral health of what `init` installed: every harness-owned hook command must point at
/// files that exist, and every thin `~/.workbench/bin` shim must actually run (`--help` exits 0).
/// Returns human-readable problems; empty means healthy. Detects drift such as hooks still pointing
/// at deleted build outputs or wrappers invoking the wrong interpreter.
pub fn install_health() -> Vec<String> {
    let home = home_dir();
    let mut problems = Vec::new();
    for (rt, cfg) in [
        ("claude", home.join(".claude/settings.json")),
        ("agy", home.join(".gemini/config/hooks.json")),
        ("codex", home.join(".codex/hooks.json")),
    ] {
        let Ok(obj) = read_json_object_or_empty(&cfg) else {
            problems.push(format!("{rt}: {} is not valid JSON", cfg.display()));
            continue;
        };
        let mut cmds = Vec::new();
        collect_hook_commands(&Value::Object(obj), &mut cmds);
        for cmd in cmds.iter().filter(|c| c.contains("agent-harness") || c.contains("harness-hook")) {
            for p in quoted_abs_paths(cmd) {
                if !p.exists() {
                    problems.push(format!("{rt} hook points at missing {} (re-run `agent-harness init`)", p.display()));
                }
            }
        }
    }

    let wb_bin = env::var_os("WORKBENCH_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".workbench"))
        .join("bin");
    let shims: Vec<PathBuf> = fs::read_dir(&wb_bin)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() <= 1024))
                .filter(|p| fs::read_to_string(p).is_ok_and(|b| b.contains("exec ") && b.contains("agent-harness")))
                .collect()
        })
        .unwrap_or_default();
    let handles: Vec<_> = shims
        .into_iter()
        .map(|p| {
            std::thread::spawn(move || {
                let child = std::process::Command::new(&p)
                    .arg("--help")
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::piped())
                    .spawn();
                let Ok(mut child) = child else {
                    return Some(format!("workbench `{}` cannot be executed", p.display()));
                };
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
                loop {
                    match child.try_wait() {
                        Ok(Some(st)) if st.success() => return None,
                        Ok(Some(_)) => {
                            let mut err = String::new();
                            if let Some(mut e) = child.stderr.take() {
                                let _ = std::io::Read::read_to_string(&mut e, &mut err);
                            }
                            let first = err
                                .lines()
                                .find(|l| l.contains("Error") || l.contains("error"))
                                .or_else(|| err.lines().find(|l| !l.trim().is_empty()))
                                .unwrap_or("exited non-zero")
                                .trim();
                            let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
                            return Some(format!("workbench `{name} --help` fails: {first} (re-run `agent-harness init`)"));
                        }
                        Ok(None) if std::time::Instant::now() < deadline => {
                            std::thread::sleep(std::time::Duration::from_millis(10))
                        }
                        _ => {
                            let _ = child.kill();
                            return Some(format!("workbench `{}` --help timed out", p.display()));
                        }
                    }
                }
            })
        })
        .collect();
    problems.extend(handles.into_iter().filter_map(|h| h.join().ok().flatten()));
    problems.sort();
    problems
}

pub fn get_harness_status(package_root: &Path) -> Value {
    let home = home_dir();
    let expected = package_root.join("src/rules/live-global-agents.md");
    let expected_real = fs::canonicalize(&expected).unwrap_or_else(|_| expected.clone());
    let runtimes: Vec<Value> = probe_runtimes()
        .into_iter()
        .map(|rt| {
            let (_, instr) = runtime_paths(&rt.id, &home);
            let mut link_state = "absent".to_string();
            let mut link_target = String::new();
            if let Ok(meta) = fs::symlink_metadata(&instr) {
                if meta.file_type().is_symlink() {
                    if let Ok(t) = fs::read_link(&instr) {
                        link_target = t.to_string_lossy().into_owned();
                        let resolved = instr.parent().unwrap_or(Path::new("/")).join(&t);
                        let real = fs::canonicalize(&resolved).unwrap_or(resolved.clone());
                        // Same ownership rule init/uninstall use (see `is_owned_link`).
                        let owned = real == expected_real
                            || is_owned_link(&instr, Path::new("src/rules/live-global-agents.md"));
                        link_state = if owned {
                            "linked (agent-harness)".into()
                        } else {
                            "symlink (other)".into()
                        };
                    }
                } else {
                    link_state = "regular-file (user-managed)".into();
                }
            }
            let mut obj = json!({
                "id": rt.id,
                "installed": rt.installed,
                "authenticated": rt.ready,
                "ready": rt.ready,
                "bin": if rt.bin.is_empty() { Value::Null } else { json!(rt.bin) },
                "defaultModel": if rt.default_model.is_empty() { Value::Null } else { json!(rt.default_model) },
                "modelCount": rt.models.len(),
                "instructionsPath": instr,
                "instructionsState": link_state,
            });
            if !link_target.is_empty() {
                obj.as_object_mut()
                    .unwrap()
                    .insert("linkTarget".into(), json!(link_target));
            }
            obj
        })
        .collect();
    json!({
        "packageRoot": package_root,
        "platform": format!("{}/{}", env::consts::OS, env::consts::ARCH),
        "runtime": "native-rust",
        "runtimes": runtimes,
        "installProblems": install_health(),
    })
}

pub fn install_harness(
    package_root: &Path,
    runtimes_arg: &str,
    dry_run: bool,
    no_workbench_wrappers: bool,
) -> Result<(), String> {
    let home = home_dir();
    let wb_dir = env::var_os("WORKBENCH_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".workbench"));
    let prefix = if dry_run { "[dry-run] " } else { "" };
    let targets = resolve_targets(runtimes_arg, &home)?;

    // Atomic pre-validation of existing JSON configs before mutating anything
    if !dry_run {
        for id in &targets {
            let (cfg, _) = runtime_paths(id, &home);
            match id.as_str() {
                "agy" => {
                    read_json_object_or_empty(&cfg.join("hooks.json"))?;
                }
                "claude" => {
                    read_json_object_or_empty(&cfg.join("settings.json"))?;
                }
                "codex" => {
                    read_json_object_or_empty(&cfg.join("hooks.json"))?;
                }
                _ => {}
            }
        }
    }

    println!(
        "{prefix}=== Installing agent-harness ({}/{}, runtimes: {}) ===",
        env::consts::OS,
        env::consts::ARCH,
        if targets.is_empty() { "none".into() } else { targets.join(", ") }
    );

    let bin_dir = wb_dir.join("bin");
    if !dry_run {
        let _ = fs::create_dir_all(&bin_dir);
    }
    if !no_workbench_wrappers {
        for (name, rel) in BIN_WRAPPERS {
            let target = package_root.join(rel);
            if !target.exists() {
                continue;
            }
            let dst = bin_dir.join(name);
            let body = format!("#!/usr/bin/env bash\nexec \"{}\" \"$@\"\n", target.display());
            if !dry_run {
                fs::write(&dst, body).map_err(|e| format!("Failed writing {}: {e}", dst.display()))?;
                let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o755));
            }
            println!("{prefix}  installed wrapper {} -> {}", dst.display(), target.display());
        }
        for legacy in LEGACY_WRAPPERS {
            let dst = bin_dir.join(legacy);
            if !dst.exists() {
                continue;
            }
            if !is_owned_legacy_wrapper(&dst, package_root) {
                println!("{prefix}  kept {} (real workbench tool, not a harness wrapper)", dst.display());
                continue;
            }
            if !dry_run {
                let _ = fs::remove_file(&dst);
            }
            println!("{prefix}  removed deprecated wrapper {}", dst.display());
        }
    }

    let readme = wb_dir.join("README.md");
    if !readme.exists() {
        let content = "# Workbench (`~/.workbench`)\n\nReusable, portable tools on `$PATH` (`~/.workbench/bin`). Keep this top-level index under 2 KB.\n\n## Tools\n\n- **`data-probe <file...> [--json]`** — Full-file CSV/TSV/JSON/NDJSON/SQLite anomaly & schema-drift profiler.\n- **`blind-check <surface|user> ... [--json]`** — Zero-context behavioral trial & trace recorder.\n- **`agent-harness <open|profile|sessions|models|status|init|uninstall>`** — Unified workspace, profiler, and setup.\n";
        if !dry_run {
            let _ = fs::write(&readme, content);
        }
        println!("{prefix}  seeded {} ({} bytes)", readme.display(), content.len());
    }

    let global_agents = package_root.join("src/rules/live-global-agents.md");
    let hook_bin = resolve_harness_hook_bin(package_root);
    let hook_q = quote_sh(&hook_bin.to_string_lossy());

    // Link `link_path` -> `target`, but never replace something the user owns: a regular
    // file/dir, or a symlink pointing anywhere other than this package (e.g. a dotfiles link).
    let safe_symlink = |target: &Path, link_path: &Path| -> Result<(), String> {
        if let Ok(meta) = fs::symlink_metadata(link_path) {
            if !meta.file_type().is_symlink() {
                println!(
                    "{prefix}  SKIP {} (regular file/dir already exists; leaving untouched)",
                    link_path.display()
                );
                return Ok(());
            }
            let rel = target.strip_prefix(package_root).unwrap_or(target);
            if !is_owned_link(link_path, rel) {
                let cur = fs::read_link(link_path).map(|t| t.display().to_string()).unwrap_or_default();
                println!("{prefix}  SKIP {} (your symlink -> {cur}; leaving untouched)", link_path.display());
                return Ok(());
            }
            if !dry_run {
                fs::remove_file(link_path)
                    .map_err(|e| format!("Failed replacing {}: {e}", link_path.display()))?;
            }
        }
        if !dry_run {
            if let Some(p) = link_path.parent() {
                fs::create_dir_all(p).map_err(|e| format!("Failed creating {}: {e}", p.display()))?;
            }
            symlink(target, link_path).map_err(|e| format!("Failed linking {}: {e}", link_path.display()))?;
        }
        println!("{prefix}  linked {} -> {}", link_path.display(), target.display());
        Ok(())
    };

    for id in &targets {
        let (cfg_dir, instr) = runtime_paths(id, &home);
        safe_symlink(&global_agents, &instr)?;

        match id.as_str() {
            "agy" => {
                let hooks_path = cfg_dir.join("hooks.json");
                if !dry_run {
                    let _ = fs::create_dir_all(&cfg_dir);
                    let mut obj = read_json_object_or_empty(&hooks_path)?;
                    obj.insert(
                        HOOK_SESSION_START.into(),
                        json!({ "SessionStart": [{ "type": "command", "command": format!("{hook_q} session-start"), "timeout": 10 }] }),
                    );
                    obj.insert(
                        HOOK_PRE_INVOCATION.into(),
                        json!({ "PreInvocation": [{ "type": "command", "command": format!("{hook_q} pre-invocation"), "timeout": 5 }] }),
                    );
                    obj.insert(
                        HOOK_POST_TOOL_USE.into(),
                        json!({ "PostToolUse": [{ "matcher": "run_command", "hooks": [{ "type": "command", "command": format!("{hook_q} post-tool-use"), "timeout": 5 }] }] }),
                    );
                    obj.remove(LEGACY_STOP_HOOK);
                    write_json_config(&hooks_path, obj)?;
                }
                println!("{prefix}  configured {} (native harness-hook)", hooks_path.display());
            }
            "claude" => {
                let settings_path = cfg_dir.join("settings.json");
                if !dry_run {
                    let _ = fs::create_dir_all(&cfg_dir);
                    let mut obj = read_json_object_or_empty(&settings_path)?;
                    upsert_session_start(
                        &mut obj,
                        json!({ "hooks": [{ "type": "command", "command": format!("{hook_q} session-start --format claude"), "timeout": 10 }] }),
                    );
                    upsert_owned_event(
                        &mut obj,
                        "UserPromptSubmit",
                        json!({ "hooks": [{ "type": "command", "command": format!("{hook_q} pre-invocation --format claude"), "timeout": 5 }] }),
                    );
                    write_json_config(&settings_path, obj)?;
                }
                println!("{prefix}  configured {} (SessionStart, UserPromptSubmit)", settings_path.display());
            }
            "codex" => {
                let hooks_path = cfg_dir.join("hooks.json");
                if !dry_run {
                    let _ = fs::create_dir_all(&cfg_dir);
                    let mut obj = read_json_object_or_empty(&hooks_path)?;
                    upsert_session_start(
                        &mut obj,
                        json!({ "hooks": [{ "type": "command", "command": format!("{hook_q} session-start --format codex"), "timeout": 10 }] }),
                    );
                    write_json_config(&hooks_path, obj)?;
                }
                println!("{prefix}  configured {} (SessionStart)", hooks_path.display());
            }
            "pi" => {
                let ext_dir = cfg_dir.join("extensions");
                if !dry_run {
                    let _ = fs::create_dir_all(&ext_dir);
                }
                for ext in ["context-hygiene"] {
                    safe_symlink(&package_root.join("extensions").join(ext), &ext_dir.join(ext))?;
                }
            }
            _ => {}
        }
    }
    println!("{prefix}=== Done ===");
    Ok(())
}

pub fn uninstall_harness(runtimes_arg: &str, dry_run: bool) -> Result<(), String> {
    let home = home_dir();
    let prefix = if dry_run { "[dry-run] " } else { "" };
    let targets = resolve_targets(runtimes_arg, &home)?;
    let rules_rel = Path::new("src/rules/live-global-agents.md");

    for id in &targets {
        let (cfg_dir, instr) = runtime_paths(id, &home);
        if is_owned_link(&instr, rules_rel) {
            if !dry_run {
                fs::remove_file(&instr).map_err(|e| format!("Failed removing {}: {e}", instr.display()))?;
            }
            println!("{prefix}  removed symlink {}", instr.display());
        }
        match id.as_str() {
            "agy" => {
                let p = cfg_dir.join("hooks.json");
                if p.is_file() && !dry_run {
                    let mut obj = read_json_object_or_empty(&p)?;
                    for k in [HOOK_SESSION_START, HOOK_PRE_INVOCATION, HOOK_POST_TOOL_USE, LEGACY_STOP_HOOK] {
                        obj.remove(k);
                    }
                    write_or_remove_json_config(&p, obj)?;
                }
            }
            "claude" => {
                let p = cfg_dir.join("settings.json");
                if p.is_file() && !dry_run {
                    let mut obj = read_json_object_or_empty(&p)?;
                    if strip_owned_session_start(&mut obj) {
                        write_or_remove_json_config(&p, obj)?;
                    }
                }
            }
            "codex" => {
                let p = cfg_dir.join("hooks.json");
                if p.is_file() && !dry_run {
                    let mut obj = read_json_object_or_empty(&p)?;
                    if strip_owned_session_start(&mut obj) {
                        write_or_remove_json_config(&p, obj)?;
                    }
                }
            }
            "pi" => {
                for ext in ["context-hygiene"] {
                    let p = cfg_dir.join("extensions").join(ext);
                    if is_owned_link(&p, &Path::new("extensions").join(ext)) {
                        if !dry_run {
                            fs::remove_file(&p).map_err(|e| format!("Failed removing {}: {e}", p.display()))?;
                        }
                        println!("{prefix}  removed symlink {}", p.display());
                    }
                }
            }
            _ => {}
        }
    }
    println!("{prefix}=== Uninstall complete ===");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_owned_native_and_legacy_session_start_hooks() {
        assert!(is_owned_session_start_cmd("'/opt/ah/target/release/harness-hook' session-start --format claude"));
        assert!(is_owned_session_start_cmd("'/usr/bin/node' '/opt/agent-harness/dist/hooks/agy-session-start.js'"));
        assert!(!is_owned_session_start_cmd("echo user-start"));
        assert!(!is_owned_session_start_cmd("'/opt/custom/agy-session-start.js'"));
    }

    #[test]
    fn claude_upsert_replaces_stale_hooks_and_keeps_user_hooks() {
        let mut obj: Map<String, Value> = serde_json::from_value(json!({ "hooks": {
            "SessionStart": [
                { "hooks": [{ "type": "command", "command": "rex session-start" }] },
                { "matcher": "startup", "hooks": [{ "type": "command", "command": "'node' '/x/agent-harness/dist/hooks/agy-session-start.js' --format claude" }] }
            ],
            "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "'/x/harness-hook' pre-invocation --format claude" }] }]
        }})).unwrap();
        upsert_session_start(&mut obj, json!({ "hooks": [{ "command": "'/y/harness-hook' session-start --format claude" }] }));
        upsert_owned_event(&mut obj, "UserPromptSubmit", json!({ "hooks": [{ "command": "'/y/harness-hook' pre-invocation --format claude" }] }));
        let ss = obj["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(ss.len(), 2);
        assert!(ss[0].to_string().contains("rex session-start"));
        assert!(ss[1].to_string().contains("/y/harness-hook"));
        let ups = obj["hooks"]["UserPromptSubmit"].as_array().unwrap();
        assert_eq!(ups.len(), 1);
        assert!(strip_owned_session_start(&mut obj));
        assert_eq!(obj["hooks"]["SessionStart"].as_array().unwrap().len(), 1);
        assert!(obj["hooks"].get("UserPromptSubmit").is_none());
    }

    #[test]
    fn extracts_quoted_absolute_paths_from_hook_commands() {
        assert_eq!(
            quoted_abs_paths("'/usr/bin/node' '/x/dist/hooks/a.js' --format claude"),
            vec![PathBuf::from("/usr/bin/node"), PathBuf::from("/x/dist/hooks/a.js")]
        );
        assert!(quoted_abs_paths("/bin/sh -c 'rex session-start || true'").is_empty());
    }

    #[test]
    fn owned_links_are_only_those_into_the_package() {
        let dir = env::temp_dir().join(format!("ah-links-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let rel = Path::new("src/rules/live-global-agents.md");
        let (ours, moved, theirs) = (dir.join("ours"), dir.join("moved"), dir.join("theirs"));
        let _ = symlink("/opt/agent-harness/src/rules/live-global-agents.md", &ours);
        let _ = symlink("../old/checkout/src/rules/live-global-agents.md", &moved);
        let _ = symlink("/srv/dotfiles/CLAUDE.md", &theirs);
        assert!(is_owned_link(&ours, rel));
        assert!(is_owned_link(&moved, rel));
        assert!(!is_owned_link(&theirs, rel));
        assert!(!is_owned_link(&dir.join("missing"), rel));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_config_write_replaces_symlink_target_and_keeps_the_link() {
        let dir = env::temp_dir().join(format!("ah-atomic-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let real = dir.join("real.json");
        fs::write(&real, "{}\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("settings.json");
        symlink(&real, &link).unwrap();
        write_config_atomic(&link, "{\"a\":1}\n").unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&real).unwrap(), "{\"a\":1}\n");
        assert_eq!(fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o600);
        let tmp_left = fs::read_dir(&dir).unwrap().filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"));
        assert!(!tmp_left);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_cleanup_only_removes_thin_package_wrappers() {
        let dir = env::temp_dir().join(format!("ah-legacy-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let pkg = Path::new("/opt/agent-harness");
        let shim = dir.join("agent-tree");
        fs::write(&shim, "#!/usr/bin/env bash\nexec node \"/opt/agent-harness/bin/agent-tree\" \"$@\"\n").unwrap();
        let tool = dir.join("bench-cmd");
        fs::write(&tool, format!("#!/usr/bin/env bash\n# real tool\n{}", "x".repeat(2000))).unwrap();
        assert!(is_owned_legacy_wrapper(&shim, pkg));
        assert!(!is_owned_legacy_wrapper(&tool, pkg));
        let _ = fs::remove_dir_all(&dir);
    }
}
