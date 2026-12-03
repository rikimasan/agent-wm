use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::UNIX_EPOCH,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{agent_homes::ConfigDirs, harness_home, now_ms};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveSession {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub runtime: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub tokens: u64,
    pub tool_calls: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub updated_at_ms: u64,
    pub file_path: String,
}

fn mtime_ms(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn read_head_tail(path: &Path, max_head: usize, max_tail: usize) -> (String, String) {
    let Ok(mut file) = File::open(path) else {
        return (String::new(), String::new());
    };
    let len = file.metadata().map(|m| m.len() as usize).unwrap_or(0);
    if len <= max_head + max_tail {
        let mut buf = String::new();
        let _ = file.read_to_string(&mut buf);
        return (buf, String::new());
    }
    let mut head_buf = vec![0u8; max_head];
    let n1 = file.read(&mut head_buf).unwrap_or(0);
    head_buf.truncate(n1);

    let mut tail_buf = vec![0u8; max_tail];
    let _ = file.seek(SeekFrom::Start((len - max_tail) as u64));
    let n2 = file.read(&mut tail_buf).unwrap_or(0);
    tail_buf.truncate(n2);

    (
        String::from_utf8_lossy(&head_buf).into_owned(),
        String::from_utf8_lossy(&tail_buf).into_owned(),
    )
}

fn compact(s: &str, max_chars: usize) -> String {
    let joined: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(max_chars).collect()
}

fn parse_agy_session(id: &str, file: &Path, mtime: u64, now: u64, links: &HashMap<String, (String, String)>) -> Option<LiveSession> {
    let (head, tail) = read_head_tail(file, 32 * 1024, 64 * 1024);
    let mut model = None;
    let mut label = String::new();
    let mut active_tool = None;
    let mut summary = None;
    let mut tokens: u64 = 0;
    let mut tool_calls: u32 = 0;
    let mut last_type = String::new();

    for chunk in [&head, &tail] {
        for line in chunk.lines() {
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
            if !ty.is_empty() {
                last_type = ty.to_string();
            }
            if ty == "USER_INPUT" && label.is_empty() {
                if let Some(txt) = v.get("content").and_then(|c| c.as_str()) {
                    let cleaned = txt
                        .split("<USER_REQUEST>")
                        .nth(1)
                        .and_then(|s| s.split("</USER_REQUEST>").next())
                        .unwrap_or(txt);
                    label = compact(cleaned, 64);
                }
            } else if ty == "PLANNER_RESPONSE" {
                if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
                    if !m.is_empty() {
                        model = Some(m.to_string());
                    }
                }
                let in_t = v.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                let ca_t = v.get("cache_read_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                let ou_t = v.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                let th_t = v
                    .get("reasoning_tokens")
                    .or_else(|| v.get("thinking_tokens"))
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                tokens = tokens.saturating_add(in_t + ca_t + ou_t + th_t);
                if let Some(tcs) = v.get("tool_calls").and_then(|x| x.as_array()) {
                    tool_calls = tool_calls.saturating_add(tcs.len() as u32);
                    if let Some(last) = tcs.last().and_then(|t| t.get("name")).and_then(|n| n.as_str()) {
                        active_tool = Some(last.to_string());
                    }
                }
                if let Some(txt) = v.get("content").and_then(|c| c.as_str()) {
                    if !txt.trim().is_empty() {
                        summary = Some(compact(txt, 100));
                    }
                }
            }
        }
    }

    let (parent_id, role_label) = links
        .get(id)
        .map(|(p, r)| (Some(p.clone()), Some(r.clone())))
        .unwrap_or((None, None));
    if label.is_empty() {
        label = role_label.unwrap_or_else(|| id.chars().take(12).collect());
    }
    let active = now.saturating_sub(mtime) < 45_000;
    let status = if active {
        "running"
    } else if last_type == "PLANNER_RESPONSE" {
        "done"
    } else {
        "idle"
    };

    Some(LiveSession {
        id: id.to_string(),
        parent_id,
        runtime: "agy".into(),
        label,
        model,
        status: status.into(),
        active_tool,
        summary,
        tokens,
        tool_calls,
        cwd: None,
        updated_at_ms: mtime,
        file_path: file.to_string_lossy().into_owned(),
    })
}

fn parse_jsonl_session(runtime: &str, file: &Path, mtime: u64, now: u64) -> Option<LiveSession> {
    if file.extension().and_then(|e| e.to_str()) == Some("zst") {
        return None;
    }
    let (head, tail) = read_head_tail(file, 24 * 1024, 48 * 1024);
    let stem = file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("session")
        .to_string();
    let mut id = stem.clone();
    let mut model = None;
    let mut label = String::new();
    let mut cwd = None;
    let mut active_tool = None;
    let mut tokens: u64 = 0;
    let mut tool_calls: u32 = 0;

    for chunk in [&head, &tail] {
        for line in chunk.lines() {
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
            if runtime == "codex" {
                if ty == "session_meta" {
                    if let Some(p) = v.get("payload") {
                        if let Some(sid) = p.get("id").and_then(|x| x.as_str()) {
                            id = sid.to_string();
                        }
                        if let Some(c) = p.get("cwd").and_then(|x| x.as_str()) {
                            cwd = Some(c.to_string());
                        }
                    }
                } else if ty == "thread.started" {
                    if let Some(tid) = v.get("thread_id").and_then(|x| x.as_str()) {
                        id = tid.to_string();
                    }
                } else if ty == "event_msg" || ty == "response_item" {
                    let p = v.get("payload").unwrap_or(&v);
                    let pt = p.get("type").and_then(|x| x.as_str()).unwrap_or("");
                    if let Some(m) = p.get("model").and_then(|x| x.as_str()) {
                        model = Some(m.to_string());
                    }
                    if pt == "user_message" && label.is_empty() {
                        if let Some(msg) = p.get("message").and_then(|x| x.as_str()) {
                            label = compact(msg, 64);
                        }
                    } else if pt == "function_call" || pt == "custom_tool_call" {
                        tool_calls += 1;
                        if let Some(n) = p.get("name").and_then(|x| x.as_str()) {
                            active_tool = Some(n.to_string());
                        }
                    } else if pt == "token_count" {
                        if let Some(u) = p.get("info").and_then(|i| i.get("total_token_usage")) {
                            let tot = u.get("total_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                            if tot > tokens {
                                tokens = tot;
                            }
                        }
                    }
                }
            } else {
                // claude / pi
                if let Some(sid) = v.get("sessionId").and_then(|x| x.as_str()) {
                    id = sid.to_string();
                }
                if let Some(c) = v.get("cwd").and_then(|x| x.as_str()) {
                    cwd = Some(c.to_string());
                }
                let msg = v.get("message").unwrap_or(&v);
                if let Some(m) = msg.get("model").and_then(|x| x.as_str()) {
                    model = Some(m.to_string());
                }
                let role = msg.get("role").or_else(|| v.get("type")).and_then(|x| x.as_str()).unwrap_or("");
                if role == "user" && label.is_empty() {
                    if let Some(txt) = msg.get("content").and_then(|c| c.as_str()) {
                        label = compact(txt, 64);
                    }
                } else if role == "assistant" {
                    if let Some(arr) = msg.get("content").and_then(|c| c.as_array()) {
                        for b in arr {
                            let bt = b.get("type").and_then(|x| x.as_str()).unwrap_or("");
                            if bt == "tool_use" || bt == "toolCall" || bt == "toolUse" {
                                tool_calls += 1;
                                if let Some(n) = b.get("name").and_then(|x| x.as_str()) {
                                    active_tool = Some(n.to_string());
                                }
                            }
                        }
                    }
                    if let Some(u) = msg.get("usage").or_else(|| v.get("usage")) {
                        let sum = u.get("input_tokens").or_else(|| u.get("input")).and_then(|x| x.as_u64()).unwrap_or(0)
                            + u.get("cache_read_input_tokens").or_else(|| u.get("cacheRead")).and_then(|x| x.as_u64()).unwrap_or(0)
                            + u.get("output_tokens").or_else(|| u.get("output")).and_then(|x| x.as_u64()).unwrap_or(0);
                        tokens = tokens.saturating_add(sum);
                    }
                }
            }
        }
    }

    if label.is_empty() {
        label = id.chars().take(16).collect();
    }
    let status = if now.saturating_sub(mtime) < 45_000 { "running" } else { "done" };
    Some(LiveSession {
        id,
        parent_id: None,
        runtime: runtime.into(),
        label,
        model,
        status: status.into(),
        active_tool,
        summary: None,
        tokens,
        tool_calls,
        cwd,
        updated_at_ms: mtime,
        file_path: file.to_string_lossy().into_owned(),
    })
}

fn load_session_links() -> HashMap<String, (String, String)> {
    let mut map = HashMap::new();
    let dir = harness_home().join("session-links");
    let Ok(entries) = fs::read_dir(dir) else {
        return map;
    };
    for ent in entries.flatten() {
        let p = ent.path();
        if p.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&p) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                let child = v
                    .get("conversationId")
                    .and_then(|x| x.as_str())
                    .map(String::from)
                    .or_else(|| p.file_stem().and_then(|s| s.to_str()).map(String::from));
                let parent = v.get("parentId").and_then(|x| x.as_str()).map(String::from);
                let role = v
                    .get("role")
                    .and_then(|x| x.as_str())
                    .unwrap_or("subagent")
                    .to_string();
                if let (Some(c), Some(par)) = (child, parent) {
                    map.insert(c, (par, role));
                }
            }
        }
    }
    map
}

fn walk_jsonl(dir: &Path, out: &mut Vec<(PathBuf, u64, u64)>, depth: usize) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for ent in entries.flatten() {
        let name = ent.file_name();
        let name_s = name.to_string_lossy();
        if name_s.starts_with('.') {
            continue;
        }
        let path = ent.path();
        if let Ok(meta) = ent.metadata() {
            if meta.is_dir() {
                walk_jsonl(&path, out, depth + 1);
            } else if meta.is_file() && name_s.ends_with(".jsonl") && meta.len() > 0 {
                out.push((path, mtime_ms(&meta), meta.len()));
            }
        }
    }
}

type SessionCacheMap = HashMap<PathBuf, (u64, u64, LiveSession)>;

fn session_cache() -> &'static Mutex<SessionCacheMap> {
    static CACHE: OnceLock<Mutex<SessionCacheMap>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cached_session(path: &Path, mtime: u64, len: u64, now: u64) -> Option<LiveSession> {
    let guard = session_cache().lock().ok()?;
    let (cm, cl, sess) = guard.get(path)?;
    if *cm == mtime && *cl == len {
        let mut cloned = sess.clone();
        if now.saturating_sub(mtime) >= 45_000 && cloned.status == "running" {
            cloned.status = "done".into();
        }
        return Some(cloned);
    }
    None
}

fn store_cached_session(path: PathBuf, mtime: u64, len: u64, sess: &LiveSession) {
    if let Ok(mut guard) = session_cache().lock() {
        if guard.len() > 256 {
            guard.clear();
        }
        guard.insert(path, (mtime, len, sess.clone()));
    }
}

/// Discover recent sessions natively across `agy`, `codex`, `claude`, and `pi`,
/// using `(mtime, size)` caching so unchanged transcripts cost ~0 I/O.
pub fn discover_live_sessions(limit: usize) -> Vec<LiveSession> {
    let now = now_ms();
    let links = load_session_links();
    let mut results = Vec::new();

    // The user's own runtime folders and the harness's agent homes (workspace agents) share
    // one layout, so both are scanned the same way.
    let homes = [ConfigDirs::user(), ConfigDirs::harness()];

    // 1. Antigravity brain sessions
    for brain in homes.iter().map(|h| h.gemini.join("antigravity-cli").join("brain")) {
        if let Ok(entries) = fs::read_dir(&brain) {
            let mut agy_files: Vec<(String, PathBuf, u64, u64)> = Vec::new();
            for ent in entries.flatten() {
                let id = ent.file_name().to_string_lossy().into_owned();
                if id.starts_with('.') {
                    continue;
                }
                let tr = ent.path().join(".system_generated").join("logs").join("transcript.jsonl");
                if let Ok(meta) = fs::metadata(&tr) {
                    if meta.is_file() && meta.len() > 0 {
                        agy_files.push((id, tr, mtime_ms(&meta), meta.len()));
                    }
                }
            }
            agy_files.sort_by(|a, b| b.2.cmp(&a.2));
            for (id, tr, mt, len) in agy_files.into_iter().take(limit) {
                if let Some(s) = cached_session(&tr, mt, len, now) {
                    results.push(s);
                } else if let Some(s) = parse_agy_session(&id, &tr, mt, now, &links) {
                    store_cached_session(tr, mt, len, &s);
                    results.push(s);
                }
            }
        }
    }

    // 2. Codex / Claude / Pi JSONL sessions
    let sources: Vec<(&str, PathBuf)> = homes
        .iter()
        .flat_map(|h| {
            [
                ("codex", h.codex.join("sessions")),
                ("claude", h.claude.join("projects")),
                ("pi", h.pi.join("agent").join("sessions")),
            ]
        })
        .collect();
    for (rt, root) in sources {
        let mut files = Vec::new();
        walk_jsonl(&root, &mut files, 0);
        files.sort_by(|a, b| b.1.cmp(&a.1));
        for (file, mt, len) in files.into_iter().take(limit) {
            if let Some(s) = cached_session(&file, mt, len, now) {
                results.push(s);
            } else if let Some(s) = parse_jsonl_session(rt, &file, mt, now) {
                store_cached_session(file, mt, len, &s);
                results.push(s);
            }
        }
    }

    results.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
    results.truncate(limit);
    results
}
