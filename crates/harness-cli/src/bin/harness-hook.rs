use std::{
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::Command,
    time::UNIX_EPOCH,
};

use harness_core::{
    harness_home,
    models::probe_runtimes,
    now_ms,
    spans::{append_span, AppSpan, SpanGuard},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

fn read_stdin_json() -> Value {
    let mut raw = String::new();
    let _ = io::stdin().read_to_string(&mut raw);
    serde_json::from_str(raw.trim()).unwrap_or(Value::Null)
}

fn format_arg(args: &[String]) -> String {
    for (i, a) in args.iter().enumerate() {
        if a == "--format" {
            if let Some(v) = args.get(i + 1) {
                return v.clone();
            }
        } else if let Some(v) = a.strip_prefix("--format=") {
            return v.to_string();
        }
    }
    "agy".into()
}

fn write_hook_output(fmt: &str, msg: &str) {
    match fmt {
        "claude" => {
            if msg.is_empty() {
                println!("{{}}");
            } else {
                println!(
                    "{}",
                    json!({
                        "hookSpecificOutput": {
                            "hookEventName": "SessionStart",
                            "additionalContext": msg,
                        }
                    })
                );
            }
        }
        "codex" => {
            if !msg.is_empty() {
                println!("{msg}");
            }
        }
        _ => {
            if msg.is_empty() {
                println!("{}", json!({ "injectSteps": [] }));
            } else {
                println!(
                    "{}",
                    json!({ "injectSteps": [{ "systemMessage": { "systemMessage": msg } }] })
                );
            }
        }
    }
}

fn which_exists(bin: &str) -> bool {
    let path_var = env::var_os("PATH").unwrap_or_default();
    for dir in env::split_paths(&path_var) {
        let cand = dir.join(bin);
        if cand.is_file() {
            return true;
        }
    }
    false
}

fn git_summary(cwd: &Path) -> Option<String> {
    let branch = Command::new("git")
        .args(["-C", &cwd.to_string_lossy(), "rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())?;
    let dirty = Command::new("git")
        .args(["-C", &cwd.to_string_lossy(), "status", "--porcelain"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().count())
        .unwrap_or(0);
    Some(if dirty == 0 {
        format!("{branch} (clean)")
    } else {
        format!("{branch} ({dirty} dirty)")
    })
}


fn shared_tool_bins(wb: &Path) -> Vec<String> {
    let mut bins: Vec<String> = fs::read_dir(wb.join("bin"))
        .ok()
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| !n.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    bins.sort();
    bins
}

fn render_shared_tools_index(wb: &Path, heading: Option<&str>) -> String {
    let bins = shared_tool_bins(wb);
    let readme = fs::read_to_string(wb.join("README.md")).unwrap_or_default();
    let trimmed: String = readme.trim().chars().take(1800).collect();
    if bins.is_empty() && trimmed.is_empty() {
        return String::new();
    }
    let title = heading.unwrap_or("## Shared tools");
    let mut out = format!(
        "{title}\n- `bin/`: {}",
        if bins.is_empty() {
            "none".into()
        } else {
            bins.join(", ")
        }
    );
    if !trimmed.is_empty() {
        out.push_str("\n\n");
        out.push_str(&trimmed);
    }
    out
}

fn shared_tools_fingerprint(wb: &Path) -> String {
    let mut parts = Vec::new();
    if let Ok(meta) = fs::metadata(wb.join("README.md")) {
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis())
            .unwrap_or(0);
        parts.push(format!("readme:{}:{}", meta.len(), mtime));
    }
    for name in shared_tool_bins(wb) {
        let mtime = fs::metadata(wb.join("bin").join(&name))
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis())
            .unwrap_or(0);
        parts.push(format!("bin:{name}:{mtime}"));
    }
    parts.join("|")
}

fn run_session_start(args: &[String]) {
    let _guard = SpanGuard::start("hook:SessionStart", "hook", "hook:session_start", "session-start", "");
    let fmt = format_arg(args);
    let payload = read_stdin_json();
    let cwd = payload
        .get("cwd")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let conv_id = payload
        .get("conversation_id")
        .or_else(|| payload.get("conversationId"))
        .or_else(|| payload.get("session_id"))
        .and_then(|v| v.as_str())
        .map(String::from)
        .or_else(|| env::var("ANTIGRAVITY_CONVERSATION_ID").ok())
        .unwrap_or_default();

    // Persist parent -> child linkage for subagent profiling
    if let Ok(parent) = env::var("AGENT_HARNESS_PARENT_SESSION") {
        let parent = parent.trim();
        if !parent.is_empty() && !conv_id.is_empty() && parent != conv_id {
            let links = harness_home().join("session-links");
            let _ = fs::create_dir_all(&links);
            let _ = fs::write(
                links.join(format!("{conv_id}.json")),
                json!({
                    "conversationId": conv_id,
                    "parentId": parent,
                    "role": env::var("AGENT_HARNESS_ROLE").unwrap_or_else(|_| "subagent".into()),
                    "kind": env::var("AGENT_HARNESS_SESSION_KIND").unwrap_or_else(|_| "subprocess".into()),
                    "cwd": cwd,
                    "createdAtMs": now_ms(),
                })
                .to_string(),
            );
        }
    }

    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let runtimes = probe_runtimes();
    let ready: Vec<String> = runtimes
        .iter()
        .filter(|r| r.ready)
        .map(|r| r.id.clone())
        .collect();
    let toolchains: Vec<&str> = ["git", "node", "python3", "cargo", "rustc", "docker", "sqlite3", "gh"]
        .into_iter()
        .filter(|b| which_exists(b))
        .collect();
    let wb = harness_core::shared_tools_dir();
    let wb_bin = wb.join("bin");
    let senses: Vec<&str> = ["data-probe", "blind-check", "agent-harness"]
        .into_iter()
        .filter(|b| which_exists(b) || wb_bin.join(b).is_file())
        .collect();
    let git = git_summary(&cwd).unwrap_or_else(|| "no-git".into());

    let mut lines = vec![
        "## Live Environment Snapshot".to_string(),
        format!(
            "- Host: {}/{} | CPUs: {} | CWD: {} | Git: {}",
            env::consts::OS,
            env::consts::ARCH,
            cpus,
            cwd.display(),
            git
        ),
        format!(
            "- Toolchains: {}",
            if toolchains.is_empty() { "none".into() } else { toolchains.join(", ") }
        ),
        format!(
            "- Senses: {} | Ready runtimes: {}",
            if senses.is_empty() { "none".into() } else { senses.join(", ") },
            if ready.is_empty() { "none".into() } else { ready.join(", ") }
        ),
    ];
    // Probed, not assumed: true in the harness image, false on most hosts.
    let can_install = which_exists("apt-get")
        && std::process::Command::new("sudo")
            .args(["-n", "true"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
    if can_install {
        let store = if which_exists("gnome-software") { "the Software app or " } else { "" };
        lines.push(format!("- Installing software is allowed: {store}`sudo apt install <package>` (no password)"));
    }
    let wb_snap = render_shared_tools_index(&wb, None);
    if !wb_snap.is_empty() {
        lines.push(String::new());
        lines.push(wb_snap);
    }
    write_hook_output(&fmt, &lines.join("\n"));
}

fn strip_quoted_strings(cmd: &str) -> String {
    let mut out = String::with_capacity(cmd.len());
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == '\\' && q == '"' {
                let _ = chars.next();
                continue;
            }
            if ch == q {
                quote = None;
            } else {
                out.push(' ');
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
        } else {
            out.push(ch);
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BypassEvent {
    ts: u64,
    step_idx: Option<i64>,
    preview: String,
    prefix_matchable: bool,
    reasons: Vec<String>,
    had_error: bool,
}

fn analyze_command_shape(command_line: &str) -> (bool, Vec<String>, String) {
    let cmd = command_line.trim();
    let mut reasons = Vec::new();
    if cmd.is_empty() {
        return (true, reasons, String::new());
    }
    let unquoted = strip_quoted_strings(cmd);

    if unquoted.contains('\n') {
        reasons.push("multi-line shell script".into());
    }
    if unquoted.contains("&&") || unquoted.contains("||") || unquoted.contains(';') {
        reasons.push("compound chain (&& / || / ;)".into());
    }
    if cmd.contains("$(") || cmd.contains('`') {
        reasons.push("command substitution ($(...) or backticks)".into());
    }
    if unquoted
        .split_whitespace()
        .any(|tok| tok == "for" || tok == "while")
    {
        reasons.push("inline shell loop (for/while)".into());
    }
    // Single pipe `|` not part of `||`
    {
        let bytes = unquoted.as_bytes();
        let has_single_pipe = bytes.iter().enumerate().any(|(i, &b)| {
            b == b'|'
                && (i == 0 || bytes[i - 1] != b'|')
                && bytes.get(i + 1) != Some(&b'|')
        });
        if has_single_pipe {
            reasons.push("shell pipe (|)".into());
        }
    }
    // `$VAR` or `${VAR}`
    {
        let bytes = unquoted.as_bytes();
        let has_var = bytes.iter().enumerate().any(|(i, &b)| {
            b == b'$'
                && bytes.get(i + 1).is_some_and(|&n| {
                    n.is_ascii_alphabetic() || n == b'_' || n == b'{'
                })
        });
        if has_var {
            reasons.push("shell variable expansion ($VAR)".into());
        }
    }
    // Wrapper / eval binaries or `bash -c` / `sh -c`
    let mut words = cmd.split_whitespace();
    let first = words.next().unwrap_or("");
    let second = words.next().unwrap_or("");
    let first_base = first.rsplit('/').next().unwrap_or(first);
    if matches!(first, "env" | "sudo" | "timeout" | "xargs" | "eval")
        || (matches!(first, "bash" | "sh")
            && second.starts_with('-')
            && second.ends_with('c'))
    {
        reasons.push("wrapper/eval binary".into());
    }
    if !second.is_empty() && matches!(first_base, "node" | "python" | "python3" | "ssh") {
        reasons.push(format!(
            "broad interpreter/transport (`{first_base}`) instead of a dedicated prefix-approvable CLI"
        ));
    }

    let preview: String = cmd
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect();
    (reasons.is_empty(), reasons, preview)
}

fn safe_conv_id(raw: &str) -> String {
    let s = if raw.is_empty() { "default" } else { raw };
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn perm_state_paths(conv_id: &str) -> (PathBuf, PathBuf) {
    let dir = env::temp_dir().join("agent-harness-perm");
    let _ = fs::create_dir_all(&dir);
    let safe = safe_conv_id(conv_id);
    (dir.join(format!("{safe}.jsonl")), dir.join(format!("{safe}.cursor")))
}

fn run_post_tool_use() {
    let _guard = SpanGuard::start("hook:PostToolUse", "hook", "hook:post_tool_use", "post-tool-use", "");
    let payload = read_stdin_json();
    let args = payload
        .pointer("/toolCall/args")
        .or_else(|| payload.pointer("/tool_input"))
        .or_else(|| payload.pointer("/toolInput"));
    if let Some(args) = args {
        let bypass = args.get("BypassSandbox").and_then(|v| v.as_bool()).unwrap_or(false);
        if bypass {
            if let Some(cmd) = args.get("CommandLine").and_then(|v| v.as_str()) {
                let conv_id = payload
                    .get("conversationId")
                    .or_else(|| payload.get("conversation_id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("default");
                let step_idx = payload.get("stepIdx").and_then(|v| v.as_i64());
                let had_error = payload
                    .get("error")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.is_empty());
                let (prefix_matchable, reasons, preview) = analyze_command_shape(cmd);
                let ev = BypassEvent {
                    ts: now_ms(),
                    step_idx,
                    preview,
                    prefix_matchable,
                    reasons,
                    had_error,
                };
                let (log_file, _) = perm_state_paths(conv_id);
                if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(log_file) {
                    if let Ok(line) = serde_json::to_string(&ev) {
                        let _ = writeln!(f, "{line}");
                    }
                }
            }
        }
    }
    println!("{{}}");
}

fn consume_permission_feedback(conv_id: &str) -> String {
    let (log_file, cursor_file) = perm_state_paths(conv_id);
    let Ok(raw) = fs::read_to_string(&log_file) else {
        return String::new();
    };
    let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
    let cursor: usize = fs::read_to_string(&cursor_file)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    if lines.len() <= cursor {
        return String::new();
    }
    let _ = fs::write(&cursor_file, lines.len().to_string());
    let fresh: Vec<BypassEvent> = lines[cursor..]
        .iter()
        .filter_map(|l| serde_json::from_str::<BypassEvent>(l).ok())
        .collect();
    if fresh.is_empty() {
        return String::new();
    }
    let total = lines.len();
    let non_prefix: Vec<&BypassEvent> = fresh.iter().filter(|e| !e.prefix_matchable).collect();
    if non_prefix.is_empty() && total < 3 {
        return String::new();
    }
    let mut out = vec![format!(
        "## Permission Escalation Feedback (Session BypassSandbox Calls: {total})"
    )];
    if !non_prefix.is_empty() {
        out.push("Recent `BypassSandbox: true` command(s) used constructs that disable prefix auto-approval (causing a manual approval pause every time):".into());
        for e in non_prefix.iter().rev().take(3).rev() {
            out.push(format!("- `{}` — {}", e.preview, e.reasons.join("; ")));
        }
        out.push("Next time: split chains into single flat commands, avoid `&&`/`for`/`$(...)`/`$VAR`, or wrap recurring workflows in a named tool in the shared tools `bin/` so one approval covers future runs.".into());
    } else {
        out.push(format!(
            "{} more `BypassSandbox: true` call(s) ran ({total} total this session). Keep work inside the sandbox wherever possible to avoid approval pauses.",
            fresh.len()
        ));
    }
    out.join("\n")
}

fn run_pre_invocation(args: &[String]) {
    let _guard = SpanGuard::start("hook:PreInvocation", "hook", "hook:pre_invocation", "pre-invocation", "");
    let fmt = format_arg(args);
    let payload = read_stdin_json();
    let conv_id = payload
        .get("conversationId")
        .or_else(|| payload.get("conversation_id"))
        .or_else(|| payload.get("session_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("default");
    let mut inject_steps: Vec<Value> = Vec::new();

    // 1. Mid-session shared-tools drift check
    let wb = harness_core::shared_tools_dir();
    let fp = shared_tools_fingerprint(&wb);
    let fp_dir = env::temp_dir().join("agent-harness-wb-fp");
    let _ = fs::create_dir_all(&fp_dir);
    let fp_file = fp_dir.join(format!("{}.fp", safe_conv_id(conv_id)));
    let prev_fp = fs::read_to_string(&fp_file).unwrap_or_default().trim().to_string();
    if prev_fp.is_empty() {
        if !fp.is_empty() {
            let _ = fs::write(&fp_file, &fp);
        }
    } else if !fp.is_empty() && fp != prev_fp {
        let _ = fs::write(&fp_file, &fp);
        let snap = render_shared_tools_index(&wb, Some("## Shared tools (changed mid-session)"));
        if !snap.is_empty() {
            inject_steps.push(json!({ "systemMessage": { "systemMessage": snap } }));
        }
    }

    // 2. Permission escalation shape feedback
    let perm_note = consume_permission_feedback(conv_id);
    if !perm_note.is_empty() {
        inject_steps.push(json!({ "systemMessage": { "systemMessage": perm_note } }));
    }

    if fmt == "claude" {
        // Claude Code UserPromptSubmit: same notes, delivered as additionalContext.
        let notes: Vec<&str> = inject_steps
            .iter()
            .filter_map(|s| s.pointer("/systemMessage/systemMessage").and_then(|v| v.as_str()))
            .collect();
        if notes.is_empty() {
            println!("{{}}");
        } else {
            println!(
                "{}",
                json!({ "hookSpecificOutput": { "hookEventName": "UserPromptSubmit", "additionalContext": notes.join("\n\n") } })
            );
        }
        return;
    }
    println!("{}", json!({ "injectSteps": inject_steps }));
}

fn run_emit_span(args: &[String]) {
    if args.len() < 5 {
        eprintln!("Usage: harness-hook emit-span <source> <kind> <category> <name> <dur_ms> [--ok true|false] [--detail <text>]");
        std::process::exit(2);
    }
    let dur_ms: u64 = args[4].parse().unwrap_or(0);
    let end_ms = now_ms();
    let mut ok = true;
    let mut detail = String::new();
    let mut i = 5;
    while i < args.len() {
        if args[i] == "--ok" && i + 1 < args.len() {
            ok = args[i + 1] != "false" && args[i + 1] != "0";
            i += 2;
        } else if args[i] == "--detail" && i + 1 < args.len() {
            detail = args[i + 1].clone();
            i += 2;
        } else {
            i += 1;
        }
    }
    let span = AppSpan {
        id: format!("ext-{}-{}", std::process::id(), end_ms),
        parent_id: None,
        source: args[0].clone(),
        kind: args[1].clone(),
        category: args[2].clone(),
        name: args[3].clone(),
        detail,
        start_ms: end_ms.saturating_sub(dur_ms),
        end_ms,
        dur_ms,
        ok,
        pid: Some(std::process::id()),
        tokens: None,
    };
    append_span(&span);
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("session-start") => run_session_start(&args[1..]),
        Some("pre-invocation") => run_pre_invocation(&args[1..]),
        Some("post-tool-use") => run_post_tool_use(),
        Some("emit-span") => run_emit_span(&args[1..]),
        _ => {
            eprintln!("harness-hook — Native Rust sub-5ms hooks & span emitter\n\nUsage:\n  harness-hook session-start [--format agy|claude|codex]\n  harness-hook pre-invocation [--format agy|claude]\n  harness-hook post-tool-use\n  harness-hook emit-span <source> <kind> <category> <name> <dur_ms> [--ok true|false] [--detail <text>]");
            std::process::exit(if args.first().is_some_and(|a| a == "-h" || a == "--help") { 0 } else { 2 });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_compound_bypass_chains_and_ignores_quotes() {
        let (ok1, _, _) = analyze_command_shape("/opt/tools/bin/agent-harness status");
        assert!(ok1);
        let (ok2, _, _) = analyze_command_shape("git commit -m \"fix: use buffer && drop viewer\"");
        assert!(ok2);
        let (ok3, reasons, _) = analyze_command_shape("git add . && git commit -m 'msg'");
        assert!(!ok3);
        assert!(reasons.iter().any(|r| r.contains("compound chain")));
        let (ok4, reasons4, _) = analyze_command_shape("python3 script.py");
        assert!(!ok4);
        assert!(reasons4.iter().any(|r| r.contains("broad interpreter")));
    }
}
