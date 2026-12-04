use std::{
    collections::HashMap,
    fs::{self, File},
    io::Read,
    path::Path,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    now_ms,
    spans::{read_app_spans, AppSpan, TokenUsage},
};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakdownMs {
    pub llm: u64,
    pub tool: u64,
    pub wm: u64,
    pub app: u64,
    pub hook: u64,
    pub proc: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenCause {
    pub cause: String,
    pub events: usize,
    /// Fresh tokens directly added/emitted by this cause.
    pub direct_tokens: u64,
    /// Extra cached replay tokens incurred on subsequent API calls because these tokens stayed in context.
    pub replay_impact_tokens: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmCallTokens {
    pub call_index: usize,
    pub span_id: String,
    pub offset_ms: u64,
    pub dur_ms: u64,
    pub context_size: u64,
    pub fresh_input: u64,
    pub cached_input: u64,
    pub output: u64,
    pub reasoning: u64,
    pub context_delta: u64,
    pub cause: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenBreakdown {
    pub api_calls: usize,
    pub per_call_measured: bool,
    pub baseline_context: u64,
    pub peak_context: u64,
    pub fresh_input: u64,
    pub cached_replay: u64,
    pub output: u64,
    pub reasoning: u64,
    pub total: u64,
    pub image_reads: usize,
    pub causes: Vec<TokenCause>,
    pub per_call: Vec<LlmCallTokens>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnifiedProfile {
    pub title: String,
    pub source_id: String,
    pub runtime: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub wall_ms: u64,
    pub total_tokens: TokenUsage,
    #[serde(default)]
    pub token_breakdown: TokenBreakdown,
    pub error_count: usize,
    pub breakdown_ms: BreakdownMs,
    pub spans: Vec<AppSpan>,
    pub top_slow_spans: Vec<AppSpan>,
    /// Step-by-step user journey for surface trials (empty otherwise): the shared primitive
    /// behind the HTML Journey tab and `blind-check --json`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub journey: Vec<JourneyStep>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JourneyStep {
    /// 0 = Screen 0 (before any action).
    pub step: usize,
    pub offset_ms: u64,
    /// What the actor said/reasoned since the previous action.
    pub thoughts: Vec<String>,
    pub action: String,
    /// Frame file (relative to the trace's frames folder) showing the screen after the action.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame: Option<String>,
    /// Commands/app events this action caused, and action errors.
    pub results: Vec<JourneyResult>,
    pub tokens_to_decide: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JourneyResult {
    pub text: String,
    pub failed: bool,
}

fn action_text(s: &AppSpan) -> String {
    let Ok(a) = serde_json::from_str::<Value>(&s.detail) else {
        return format!("{} {}", s.name, s.detail).trim().to_string();
    };
    let raw_op = a.get("rawOp").or_else(|| a.get("op")).and_then(|v| v.as_str()).unwrap_or(&s.name);
    let mods: Vec<&str> = a
        .get("modifiers")
        .and_then(|m| m.as_array())
        .map(|m| m.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default();
    let op_owned = if mods.is_empty() { raw_op.to_string() } else { format!("{}+{raw_op}", mods.join("+")) };
    let op = op_owned.as_str();
    if let Some(t) = a.get("text").and_then(|v| v.as_str()) {
        let enter = if a.get("submit").and_then(|v| v.as_bool()) == Some(true) { " ⏎" } else { "" };
        format!("{op} \"{t}\"{enter}")
    } else if let Some(k) = a.get("key").and_then(|v| v.as_str()) {
        format!("{op} {k}")
    } else if let (Some(x), Some(y)) = (a.get("x"), a.get("y")) {
        format!("{op} ({x},{y})")
    } else if let Some(ms) = a.get("ms") {
        format!("{op} {ms}ms")
    } else {
        op.to_string()
    }
}

/// Build the journey from surface action spans (`surface:*`, no parent), the actor's thought /
/// message spans, window process spans (commands + exit codes) and failed sub-spans.
pub fn build_journey(spans: &[AppSpan], start_ms: u64) -> Vec<JourneyStep> {
    let mut all: Vec<&AppSpan> = spans.iter().collect();
    all.sort_by_key(|s| s.start_ms);
    let steps: Vec<&AppSpan> = all
        .iter()
        .copied()
        .filter(|s| s.source.starts_with("surface:") && s.parent_id.is_none())
        .collect();
    if steps.is_empty() {
        return Vec::new();
    }
    let said = |a: Option<u64>, b: u64| -> Vec<String> {
        all.iter()
            .filter(|s| a.is_none_or(|a| s.start_ms > a) && s.start_ms <= b)
            .filter(|s| s.kind == "thought" || (s.kind == "llm" && !s.detail.is_empty() && !s.detail.starts_with('{')))
            .map(|s| s.detail.replace("**", ""))
            .collect()
    };
    let tok = |a: Option<u64>, b: u64| -> u64 {
        all.iter()
            .filter(|s| s.kind == "llm" && a.is_none_or(|a| s.start_ms > a) && s.start_ms <= b)
            .filter_map(|s| s.tokens.as_ref())
            .map(|t| t.input + t.cached + t.output + t.reasoning)
            .sum()
    };
    let exit_fail = |d: &str| {
        d.find("(exit ").and_then(|i| d[i + 6..].split(')').next()).is_some_and(|c| c.trim() != "0")
    };
    let mut out = vec![JourneyStep {
        step: 0,
        offset_ms: 0,
        action: "Screen 0 (before any action)".into(),
        frame: Some("000.png".into()),
        ..Default::default()
    }];
    for (i, st) in steps.iter().enumerate() {
        let end = steps.get(i + 1).map(|n| n.start_ms).unwrap_or(u64::MAX);
        let prev = i.checked_sub(1).map(|j| steps[j].start_ms);
        let kids: Vec<&&AppSpan> = all.iter().filter(|s| s.parent_id.as_deref() == Some(st.id.as_str())).collect();
        let frame = kids
            .iter()
            .find(|k| k.name == "frame.png")
            .and_then(|k| k.detail.split_whitespace().find_map(|w| w.strip_prefix("frame=")))
            .map(String::from);
        let mut results: Vec<JourneyResult> = all
            .iter()
            .filter(|s| s.start_ms >= st.start_ms && s.start_ms < end)
            .filter(|s| (s.source.starts_with("win:") || s.source.starts_with("ui:")) && (s.kind == "proc" || !s.ok))
            .filter(|s| s.detail.contains("exit") || s.detail.to_ascii_lowercase().contains("error") || !s.ok)
            .map(|s| JourneyResult {
                text: format!("{}: {}", s.source.trim_start_matches("win:").trim_start_matches("ui:"), s.detail),
                failed: !s.ok || exit_fail(&s.detail),
            })
            .collect();
        for k in kids.iter().filter(|k| !k.ok) {
            results.push(JourneyResult { text: format!("{}: {}", k.name, k.detail), failed: true });
        }
        if !st.ok {
            results.push(JourneyResult { text: format!("action failed: {}", st.detail), failed: true });
        }
        out.push(JourneyStep {
            step: i + 1,
            offset_ms: st.start_ms.saturating_sub(start_ms),
            thoughts: said(prev, st.start_ms),
            action: action_text(st),
            frame,
            results,
            tokens_to_decide: tok(prev, st.start_ms),
        });
    }
    let last = steps.last().map(|s| s.start_ms).unwrap_or(0);
    let tail = said(Some(last), u64::MAX);
    if !tail.is_empty() {
        out.push(JourneyStep {
            step: steps.len() + 1,
            offset_ms: all.last().map(|s| s.start_ms.saturating_sub(start_ms)).unwrap_or(0),
            thoughts: tail,
            action: "(finished)".into(),
            ..Default::default()
        });
    }
    out
}

fn parse_iso_ms(raw: &Value) -> Option<u64> {
    if let Some(n) = raw.as_u64() {
        return Some(if n < 10_000_000_000 { n.saturating_mul(1000) } else { n });
    }
    if let Some(f) = raw.as_f64() {
        if f.is_finite() && f >= 0.0 {
            let ms = if f < 10_000_000_000.0 { f * 1000.0 } else { f };
            return Some(ms.round() as u64);
        }
    }
    let s = raw.as_str()?.trim();
    if let Ok(n) = s.parse::<u64>() {
        return Some(if n < 10_000_000_000 { n.saturating_mul(1000) } else { n });
    }
    parse_rfc3339_ms(s)
}

fn extract_ts_ms(row: &Value) -> Option<u64> {
    row.get("_ts")
        .or_else(|| row.get("ts"))
        .or_else(|| row.get("created_at"))
        .or_else(|| row.get("timestamp"))
        .or_else(|| row.get("message").and_then(|m| m.get("timestamp")))
        .or_else(|| row.get("payload").and_then(|p| p.get("timestamp")))
        .and_then(parse_iso_ms)
}

/// Minimal dependency-free RFC-3339 UTC timestamp parser (`YYYY-MM-DDTHH:MM:SS(.fff)Z` or `+HH:MM`).
pub fn parse_rfc3339_ms(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() < 19 || (b[10] != b'T' && b[10] != b' ') {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: i64 = s.get(5..7)?.parse().ok()?;
    let day: i64 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let min: i64 = s.get(14..16)?.parse().ok()?;
    let sec: i64 = s.get(17..19)?.parse().ok()?;

    let mut idx = 19;
    let mut ms: i64 = 0;
    if b.get(idx) == Some(&b'.') {
        idx += 1;
        let frac_start = idx;
        while idx < b.len() && b[idx].is_ascii_digit() {
            idx += 1;
        }
        let frac = &s[frac_start..idx];
        let mut mul = 100i64;
        for ch in frac.bytes().take(3) {
            ms += i64::from(ch - b'0') * mul;
            mul /= 10;
        }
    }
    let mut tz_offset_sec: i64 = 0;
    if let Some(&sign) = b.get(idx) {
        if sign == b'+' || sign == b'-' {
            let th: i64 = s.get(idx + 1..idx + 3)?.parse().ok()?;
            let tm: i64 = s.get(idx + 4..idx + 6).and_then(|x| x.parse().ok()).unwrap_or(0);
            let off = th * 3600 + tm * 60;
            tz_offset_sec = if sign == b'+' { off } else { -off };
        }
    }
    let days = days_from_civil(year, month, day);
    let total_sec = days * 86_400 + hour * 3_600 + min * 60 + sec - tz_offset_sec;
    if total_sec < 0 {
        return None;
    }
    Some((total_sec as u64) * 1000 + (ms as u64))
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn read_transcript_lines(path: &Path) -> Vec<Value> {
    let text = if path.extension().and_then(|e| e.to_str()) == Some("zst") {
        let Ok(file) = File::open(path) else {
            return Vec::new();
        };
        let Ok(mut dec) = ruzstd::StreamingDecoder::new(file) else {
            return Vec::new();
        };
        let mut out = String::new();
        let _ = dec.read_to_string(&mut out);
        out
    } else {
        fs::read_to_string(path).unwrap_or_default()
    };
    text.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect()
}

fn first_bin(cmd: &str) -> String {
    let cleaned = cmd
        .trim()
        .trim_start_matches("/bin/zsh -lc ")
        .trim_start_matches("/bin/bash -lc ")
        .trim_matches('\'')
        .trim_matches('"');
    let first = cleaned.split_whitespace().next().unwrap_or("shell");
    Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("shell")
        .to_string()
}

fn unwrap_tool_arg(args_raw: &str) -> String {
    let trimmed = args_raw.trim();
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if let Some(s) = v
                .get("cmd")
                .or_else(|| v.get("command"))
                .or_else(|| v.get("path"))
                .or_else(|| v.get("file_path"))
                .and_then(|x| x.as_str())
            {
                return s.to_string();
            }
            if let Some(arr) = v.get("command").and_then(|x| x.as_array()) {
                let parts: Vec<&str> = arr.iter().filter_map(|x| x.as_str()).collect();
                if !parts.is_empty() {
                    return parts.join(" ");
                }
            }
        }
    }
    trimmed.to_string()
}

fn is_image_path(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".webp")
        || lower.ends_with(".gif")
        || lower.contains("screen.png")
}

fn classify_tool_category(name: &str, detail: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if lower == "view_image"
        || lower == "read_image"
        || ((lower == "read_file" || lower == "read") && is_image_path(detail))
    {
        return format!("vision:{name}");
    }
    if matches!(
        lower.as_str(),
        "run_command" | "shell" | "exec_command" | "shell_command" | "bash"
    ) {
        return format!("cmd:{}", first_bin(detail));
    }
    name.to_string()
}

fn parse_agent_spans(path: &Path, runtime_hint: &str) -> (String, String, Vec<AppSpan>) {
    let rows = read_transcript_lines(path);
    let mut spans: Vec<AppSpan> = Vec::new();
    let mut seq = 0u64;
    let mut title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("session")
        .to_string();

    // Detect runtime if unspecified
    let mut runtime = runtime_hint.to_string();
    if runtime.is_empty() || runtime == "unknown" {
        runtime.clear();
        for r in &rows {
            let ty = r.get("type").and_then(|x| x.as_str()).unwrap_or("");
            if ty == "PLANNER_RESPONSE" || ty == "USER_INPUT" {
                runtime = "agy".into();
                break;
            }
            if matches!(
                ty,
                "session_meta"
                    | "thread.started"
                    | "turn.started"
                    | "item.started"
                    | "item.completed"
                    | "response_item"
                    | "event_msg"
            ) {
                runtime = "codex".into();
                break;
            }
            if ty == "assistant" || r.get("message").and_then(|m| m.get("role")).is_some() {
                runtime = "claude".into();
                break;
            }
        }
    }
    if runtime.is_empty() {
        runtime = "agent".into();
    }

    let mut cursor: u64 = rows
        .iter()
        .find_map(extract_ts_ms)
        .unwrap_or_else(now_ms);
    let mut model = runtime.clone();
    let mut pending: HashMap<String, usize> = HashMap::new();
    let mut last_llm_idx: Option<usize> = None;
    // Claude Code writes one transcript row per content block of the same API response,
    // each repeating `message.id` and `usage`; they are one LLM call, not several.
    let mut last_assistant_msg_id = String::new();
    let mut llm_emitted_since_output = false;
    let mut last_seen_total_tokens: u64 = 0;

    for row in &rows {
        let ty = row.get("type").and_then(|x| x.as_str()).unwrap_or("");
        let ts = extract_ts_ms(row).unwrap_or(cursor);

        if runtime == "agy" {
            if ty == "USER_INPUT" {
                cursor = ts;
                if let Some(c) = row.get("content").and_then(|x| x.as_str()) {
                    let s = c.split("<USER_REQUEST>").nth(1).and_then(|x| x.split("</USER_REQUEST>").next()).unwrap_or(c);
                    let t: String = s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect();
                    if !t.is_empty() {
                        title = t;
                    }
                }
            } else if ty == "PLANNER_RESPONSE" {
                if let Some(m) = row.get("model").and_then(|x| x.as_str()) {
                    if !m.is_empty() {
                        model = m.to_string();
                    }
                }
                let tok = TokenUsage {
                    input: row.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
                    cached: row.get("cache_read_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
                    output: row.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
                    reasoning: row
                        .get("reasoning_tokens")
                        .or_else(|| row.get("thinking_tokens"))
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0),
                };
                let start = cursor.min(ts);
                let dur = ts.saturating_sub(start);
                let thought = row
                    .get("thought")
                    .or_else(|| row.get("thinking"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .chars()
                    .take(180)
                    .collect();
                seq += 1;
                spans.push(AppSpan {
                    id: format!("agy-{seq}"),
                    parent_id: None,
                    source: "agent:agy".into(),
                    kind: "llm".into(),
                    category: model.clone(),
                    name: model.clone(),
                    detail: thought,
                    start_ms: start,
                    end_ms: ts,
                    dur_ms: dur,
                    ok: true,
                    pid: None,
                    tokens: (tok.total() > 0).then_some(tok),
                });
                last_llm_idx = Some(spans.len() - 1);
                // What agy says it's doing ("I am going to click ...") is in `content`; `thinking`
                // (kept above) is only on some rows. Without this, agy journeys had no narration.
                if let Some(said) = row.get("content").and_then(|x| x.as_str()).filter(|c| !c.trim().is_empty()) {
                    spans.push(thought_span(format!("agy-said-{seq}"), "agy", "message", said, ts));
                }
                cursor = ts;
                if let Some(tcs) = row.get("tool_calls").and_then(|x| x.as_array()) {
                    for tc in tcs {
                        let name = tc.get("name").and_then(|x| x.as_str()).unwrap_or("tool").to_string();
                        let cid = tc
                            .get("id")
                            .or_else(|| tc.get("call_id"))
                            .and_then(|x| x.as_str())
                            .map(String::from)
                            .unwrap_or_else(|| format!("tc-{seq}-{}", pending.len()));
                        let detail = tc
                            .get("args")
                            .and_then(|a| a.get("CommandLine").or_else(|| a.get("Path")).and_then(|v| v.as_str()))
                            .unwrap_or("")
                            .chars()
                            .take(180)
                            .collect::<String>();
                        let cat = classify_tool_category(&name, &detail);
                        seq += 1;
                        spans.push(AppSpan {
                            id: format!("agy-{seq}"),
                            parent_id: None,
                            source: "agent:agy".into(),
                            kind: "tool".into(),
                            category: cat,
                            name,
                            detail,
                            start_ms: ts,
                            end_ms: ts,
                            dur_ms: 0,
                            ok: true,
                            pid: None,
                            tokens: None,
                        });
                        pending.insert(cid, spans.len() - 1);
                    }
                }
            } else if ty == "GENERIC" {
                let out = row.get("content").and_then(|x| x.as_str()).unwrap_or("");
                let failed = row.get("error").is_some()
                    || out.contains("Command exited with code ")
                        && !out.contains("Command exited with code 0");
                let key = row
                    .get("tool_call_id")
                    .or_else(|| row.get("call_id"))
                    .and_then(|x| x.as_str())
                    .map(String::from)
                    .or_else(|| pending.keys().next().cloned());
                if let Some(k) = key {
                    if let Some(idx) = pending.remove(&k) {
                        spans[idx].end_ms = ts.max(spans[idx].start_ms);
                        spans[idx].dur_ms = spans[idx].end_ms.saturating_sub(spans[idx].start_ms);
                        spans[idx].ok = !failed;
                    }
                }
                cursor = cursor.max(ts);
            }
        } else {
            // Codex exec JSONL & rollout JSONL + Claude / Pi JSONL
            if let Some(m) = row.get("model").and_then(|x| x.as_str()) {
                if !m.is_empty() {
                    model = m.to_string();
                }
            }
            if ty == "turn.started" || ty == "thread.started" {
                cursor = ts;
            } else if ty == "item.started" || ty == "item.completed" {
                let item = row.get("item").unwrap_or(row);
                let ity = item.get("type").and_then(|x| x.as_str()).unwrap_or("");
                let iid = item.get("id").and_then(|x| x.as_str()).unwrap_or(ity).to_string();
                if ity == "reasoning" && ty == "item.completed" {
                    if let Some(txt) = item.get("text").and_then(|x| x.as_str()) {
                        if let Some(li) = last_llm_idx {
                            spans[li].detail = txt.chars().take(200).collect();
                        }
                    }
                } else if ity == "agent_message" && ty == "item.completed" {
                    let start = cursor.min(ts);
                    let detail = item
                        .get("text")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .chars()
                        .take(180)
                        .collect();
                    seq += 1;
                    spans.push(AppSpan {
                        id: format!("cx-{seq}"),
                        parent_id: None,
                        source: format!("agent:{runtime}"),
                        kind: "llm".into(),
                        category: model.clone(),
                        name: model.clone(),
                        detail,
                        start_ms: start,
                        end_ms: ts,
                        dur_ms: ts.saturating_sub(start),
                        ok: true,
                        pid: None,
                        tokens: None,
                    });
                    last_llm_idx = Some(spans.len() - 1);
                    cursor = ts;
                } else if matches!(ity, "command_execution" | "mcp_tool_call" | "web_search" | "file_change") {
                    if !pending.contains_key(&iid) {
                        let start = cursor.min(ts);
                        seq += 1;
                        spans.push(AppSpan {
                            id: format!("cx-{seq}"),
                            parent_id: None,
                            source: format!("agent:{runtime}"),
                            kind: "llm".into(),
                            category: model.clone(),
                            name: model.clone(),
                            detail: String::new(),
                            start_ms: start,
                            end_ms: ts,
                            dur_ms: ts.saturating_sub(start),
                            ok: true,
                            pid: None,
                            tokens: None,
                        });
                        last_llm_idx = Some(spans.len() - 1);
                        let cmd = item.get("command").and_then(|x| x.as_str()).unwrap_or(ity);
                        let cat = if ity == "command_execution" {
                            format!("cmd:{}", first_bin(cmd))
                        } else {
                            ity.to_string()
                        };
                        seq += 1;
                        spans.push(AppSpan {
                            id: format!("cx-{seq}"),
                            parent_id: None,
                            source: format!("agent:{runtime}"),
                            kind: "tool".into(),
                            category: cat,
                            name: ity.to_string(),
                            detail: cmd.chars().take(180).collect(),
                            start_ms: ts,
                            end_ms: ts,
                            dur_ms: 0,
                            ok: true,
                            pid: None,
                            tokens: None,
                        });
                        pending.insert(iid.clone(), spans.len() - 1);
                    }
                    if ty == "item.completed" {
                        if let Some(idx) = pending.remove(&iid) {
                            spans[idx].end_ms = ts.max(spans[idx].start_ms);
                            spans[idx].dur_ms = spans[idx].end_ms.saturating_sub(spans[idx].start_ms);
                            let exit_code = item.get("exit_code").and_then(|x| x.as_i64()).unwrap_or(0);
                            spans[idx].ok = exit_code == 0 && item.get("status").and_then(|x| x.as_str()) != Some("failed");
                        }
                        cursor = cursor.max(ts);
                    }
                }
            } else if ty == "turn.completed" {
                if let Some(u) = row.get("usage") {
                    let tok = TokenUsage::from_openai_raw(
                        u.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
                        u.get("cached_input_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
                        u.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
                        u.get("reasoning_output_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
                    );
                    if let Some(li) = last_llm_idx {
                        spans[li].tokens = Some(tok);
                    }
                }
                cursor = cursor.max(ts);
            } else if ty == "turn_context" {
                if let Some(m) = row
                    .get("payload")
                    .and_then(|p| p.get("model"))
                    .and_then(|x| x.as_str())
                {
                    if !m.is_empty() {
                        model = m.to_string();
                    }
                }
                cursor = cursor.max(ts);
            } else if ty == "event_msg" || ty == "response_item" {
                // Codex rollout JSONL (`~/.codex/sessions/.../rollout-*.jsonl`)
                let p = row.get("payload").unwrap_or(row);
                let pt = p.get("type").and_then(|x| x.as_str()).unwrap_or("");
                if let Some(m) = p.get("model").and_then(|x| x.as_str()) {
                    if !m.is_empty() {
                        model = m.to_string();
                    }
                }
                if pt == "user_message" {
                    cursor = ts;
                    llm_emitted_since_output = false;
                    if let Some(msg) = p.get("message").and_then(|x| x.as_str()) {
                        let t: String = msg.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect();
                        if !t.is_empty() && title == path.file_stem().and_then(|s| s.to_str()).unwrap_or("") {
                            title = t;
                        }
                    }
                } else if pt == "function_call" || pt == "custom_tool_call" {
                    if !llm_emitted_since_output {
                        let start = cursor.min(ts);
                        seq += 1;
                        spans.push(AppSpan {
                            id: format!("cx-{seq}"),
                            parent_id: None,
                            source: format!("agent:{runtime}"),
                            kind: "llm".into(),
                            category: model.clone(),
                            name: model.clone(),
                            detail: String::new(),
                            start_ms: start,
                            end_ms: ts,
                            dur_ms: ts.saturating_sub(start),
                            ok: true,
                            pid: None,
                            tokens: None,
                        });
                        last_llm_idx = Some(spans.len() - 1);
                        llm_emitted_since_output = true;
                    }
                    let name = p.get("name").and_then(|x| x.as_str()).unwrap_or("tool").to_string();
                    let cid = p
                        .get("call_id")
                        .or_else(|| p.get("id"))
                        .and_then(|x| x.as_str())
                        .map(String::from)
                        .unwrap_or_else(|| format!("fc-{seq}"));
                    let args_raw = p
                        .get("arguments")
                        .or_else(|| p.get("input"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("");
                    let unwrapped = unwrap_tool_arg(args_raw);
                    let detail: String = unwrapped.chars().take(180).collect();
                    let cat = classify_tool_category(&name, &unwrapped);
                    seq += 1;
                    spans.push(AppSpan {
                        id: format!("cx-{seq}"),
                        parent_id: None,
                        source: format!("agent:{runtime}"),
                        kind: "tool".into(),
                        category: cat,
                        name,
                        detail,
                        start_ms: ts,
                        end_ms: ts,
                        dur_ms: 0,
                        ok: true,
                        pid: None,
                        tokens: None,
                    });
                    pending.insert(cid, spans.len() - 1);
                } else if pt == "function_call_output" || pt == "custom_tool_call_output" {
                    let cid = p
                        .get("call_id")
                        .or_else(|| p.get("id"))
                        .and_then(|x| x.as_str())
                        .map(String::from)
                        .or_else(|| pending.keys().next().cloned());
                    if let Some(k) = cid {
                        if let Some(idx) = pending.remove(&k) {
                            spans[idx].end_ms = ts.max(spans[idx].start_ms);
                            spans[idx].dur_ms = spans[idx].end_ms.saturating_sub(spans[idx].start_ms);
                            let out = p.get("output").and_then(|x| x.as_str()).unwrap_or("");
                            spans[idx].ok = !out.contains("Process exited with code ")
                                || out.contains("Process exited with code 0");
                        }
                    }
                    llm_emitted_since_output = false;
                    cursor = cursor.max(ts);
                } else if pt == "agent_message"
                    || (pt == "message" && p.get("role").and_then(|x| x.as_str()) == Some("assistant"))
                {
                    let msg_txt: String = p
                        .get("message")
                        .and_then(|x| x.as_str())
                        .or_else(|| {
                            p.get("content")
                                .and_then(|c| c.as_array())
                                .and_then(|arr| arr.iter().find_map(|b| b.get("text").and_then(|t| t.as_str())))
                        })
                        .unwrap_or("")
                        .chars()
                        .take(180)
                        .collect();
                    if !llm_emitted_since_output {
                        let start = cursor.min(ts);
                        seq += 1;
                        spans.push(AppSpan {
                            id: format!("cx-{seq}"),
                            parent_id: None,
                            source: format!("agent:{runtime}"),
                            kind: "llm".into(),
                            category: model.clone(),
                            name: model.clone(),
                            detail: msg_txt,
                            start_ms: start,
                            end_ms: ts,
                            dur_ms: ts.saturating_sub(start),
                            ok: true,
                            pid: None,
                            tokens: None,
                        });
                        last_llm_idx = Some(spans.len() - 1);
                        llm_emitted_since_output = true;
                    } else if let Some(li) = last_llm_idx {
                        if spans[li].detail.is_empty() && !msg_txt.is_empty() {
                            spans[li].detail = msg_txt;
                        }
                    }
                    cursor = cursor.max(ts);
                } else if pt == "reasoning" {
                    // The actor's own account of why it acts: needed to read a journey, not just time it.
                    let txt: String = p
                        .get("summary")
                        .and_then(|x| x.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|s| s.get("text").and_then(|t| t.as_str()))
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .unwrap_or_default();
                    if !txt.trim().is_empty() {
                        seq += 1;
                        spans.push(thought_span(format!("cx-{seq}"), &runtime, "reasoning", &txt, ts));
                    }
                } else if pt == "token_count" {
                    if let Some(info) = p.get("info") {
                        let tot_marker = info
                            .get("total_token_usage")
                            .and_then(|t| t.get("total_tokens"))
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0);
                        // Deduplicate repeated token_count heartbeats for the same API call
                        if tot_marker == 0 || tot_marker != last_seen_total_tokens {
                            if let Some(u) = info.get("last_token_usage") {
                                let tok = TokenUsage::from_openai_raw(
                                    u.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
                                    u.get("cached_input_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
                                    u.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
                                    u.get("reasoning_output_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
                                );
                                if tok.total() > 0 {
                                    if tot_marker > 0 {
                                        last_seen_total_tokens = tot_marker;
                                    }
                                    if let Some(li) = last_llm_idx {
                                        if spans[li].tokens.is_none() {
                                            spans[li].tokens = Some(tok);
                                        } else {
                                            // Back-to-back API call without intermediate tool output
                                            let start = cursor.min(ts);
                                            seq += 1;
                                            spans.push(AppSpan {
                                                id: format!("cx-{seq}"),
                                                parent_id: None,
                                                source: format!("agent:{runtime}"),
                                                kind: "llm".into(),
                                                category: model.clone(),
                                                name: model.clone(),
                                                detail: String::new(),
                                                start_ms: start,
                                                end_ms: ts,
                                                dur_ms: ts.saturating_sub(start),
                                                ok: true,
                                                pid: None,
                                                tokens: Some(tok),
                                            });
                                            last_llm_idx = Some(spans.len() - 1);
                                            cursor = cursor.max(ts);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                // Claude Code / Pi JSONL (`message.role` = "user" | "assistant" | "toolResult")
                let msg = row.get("message").unwrap_or(row);
                if let Some(m) = msg.get("model").and_then(|x| x.as_str()) {
                    if !m.is_empty() {
                        model = m.to_string();
                    }
                }
                let role = msg
                    .get("role")
                    .or_else(|| row.get("type"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                if role == "assistant" {
                    let start = cursor.min(ts);
                    let tok = msg.get("usage").or_else(|| row.get("usage")).map(|u| TokenUsage {
                        // Cache writes are fresh (uncached) context too; without them the first
                        // call's baseline is under-counted and the gap is blamed on the next tool.
                        input: u.get("input_tokens").or_else(|| u.get("input")).and_then(|x| x.as_u64()).unwrap_or(0)
                            + u.get("cache_creation_input_tokens")
                                .or_else(|| u.get("cacheWrite"))
                                .and_then(|x| x.as_u64())
                                .unwrap_or(0),
                        cached: u
                            .get("cache_read_input_tokens")
                            .or_else(|| u.get("cacheRead"))
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0),
                        output: u.get("output_tokens").or_else(|| u.get("output")).and_then(|x| x.as_u64()).unwrap_or(0),
                        reasoning: u.get("reasoning_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
                    });
                    let msg_id = msg.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let same_call = !msg_id.is_empty() && msg_id == last_assistant_msg_id;
                    last_assistant_msg_id = msg_id;
                    if same_call {
                        if let Some(sp) = last_llm_idx.and_then(|i| spans.get_mut(i)) {
                            sp.end_ms = sp.end_ms.max(ts);
                            sp.dur_ms = sp.end_ms.saturating_sub(sp.start_ms);
                            if let (Some(prev), Some(t)) = (sp.tokens.as_mut(), tok.as_ref()) {
                                prev.output = prev.output.max(t.output);
                            }
                        }
                    } else {
                        seq += 1;
                        spans.push(AppSpan {
                            id: format!("cl-{seq}"),
                            parent_id: None,
                            source: format!("agent:{runtime}"),
                            kind: "llm".into(),
                            category: model.clone(),
                            name: model.clone(),
                            detail: String::new(),
                            start_ms: start,
                            end_ms: ts,
                            dur_ms: ts.saturating_sub(start),
                            ok: true,
                            pid: None,
                            tokens: tok.filter(|t| t.total() > 0),
                        });
                        last_llm_idx = Some(spans.len() - 1);
                    }
                    if let Some(arr) = msg.get("content").and_then(|c| c.as_array()) {
                        for b in arr {
                            let bt = b.get("type").and_then(|x| x.as_str()).unwrap_or("");
                            if matches!(bt, "text" | "thinking") {
                                let txt = b
                                    .get("text")
                                    .or_else(|| b.get("thinking"))
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("");
                                if !txt.trim().is_empty() {
                                    seq += 1;
                                    spans.push(thought_span(format!("cl-{seq}"), &runtime, bt, txt, ts));
                                }
                            }
                            if matches!(bt, "tool_use" | "toolCall" | "toolUse") {
                                let name = b.get("name").and_then(|x| x.as_str()).unwrap_or("tool").to_string();
                                let cid = b
                                    .get("id")
                                    .and_then(|x| x.as_str())
                                    .map(String::from)
                                    .unwrap_or_else(|| format!("tu-{seq}-{}", pending.len()));
                                let detail = b
                                    .get("input")
                                    .and_then(|inp| {
                                        inp.get("command")
                                            .or_else(|| inp.get("file_path"))
                                            .or_else(|| inp.get("path"))
                                            .and_then(|v| v.as_str())
                                    })
                                    .unwrap_or("")
                                    .chars()
                                    .take(180)
                                    .collect::<String>();
                                let cat = classify_tool_category(&name, &detail);
                                seq += 1;
                                spans.push(AppSpan {
                                    id: format!("cl-{seq}"),
                                    parent_id: None,
                                    source: format!("agent:{runtime}"),
                                    kind: "tool".into(),
                                    category: cat,
                                    name,
                                    detail,
                                    start_ms: ts,
                                    end_ms: ts,
                                    dur_ms: 0,
                                    ok: true,
                                    pid: None,
                                    tokens: None,
                                });
                                pending.insert(cid, spans.len() - 1);
                            }
                        }
                    }
                    cursor = cursor.max(ts);
                } else if role == "user" || role == "toolResult" {
                    let mut matched_tool = false;
                    if let Some(arr) = msg.get("content").and_then(|c| c.as_array()) {
                        for b in arr {
                            if b.get("type").and_then(|x| x.as_str()) == Some("tool_result") {
                                if let Some(tid) = b.get("tool_use_id").and_then(|x| x.as_str()) {
                                    if let Some(idx) = pending.remove(tid) {
                                        spans[idx].end_ms = ts.max(spans[idx].start_ms);
                                        spans[idx].dur_ms = spans[idx].end_ms.saturating_sub(spans[idx].start_ms);
                                        spans[idx].ok = b.get("is_error").and_then(|x| x.as_bool()) != Some(true);
                                        matched_tool = true;
                                    }
                                }
                            }
                        }
                    } else if role == "toolResult" {
                        if let Some(tid) = msg
                            .get("toolCallId")
                            .or_else(|| msg.get("tool_use_id"))
                            .and_then(|x| x.as_str())
                        {
                            if let Some(idx) = pending.remove(tid) {
                                spans[idx].end_ms = ts.max(spans[idx].start_ms);
                                spans[idx].dur_ms = spans[idx].end_ms.saturating_sub(spans[idx].start_ms);
                                spans[idx].ok = msg.get("isError").and_then(|x| x.as_bool()) != Some(true);
                                matched_tool = true;
                            }
                        }
                    }
                    if matched_tool {
                        cursor = cursor.max(ts);
                    } else {
                        cursor = ts;
                    }
                }
            }
        }
    }

    (title, runtime, spans)
}

fn compute_token_breakdown(spans: &[AppSpan], start_ms: u64, total_tokens: &TokenUsage) -> TokenBreakdown {
    let llm_all: Vec<&AppSpan> = spans.iter().filter(|s| s.kind == "llm").collect();
    let llm_with_tok: Vec<&AppSpan> = llm_all.iter().copied().filter(|s| s.tokens.is_some()).collect();
    let tool_spans: Vec<&AppSpan> = spans.iter().filter(|s| s.kind == "tool").collect();
    let image_reads = tool_spans
        .iter()
        .filter(|s| s.category.starts_with("vision:") || is_image_path(&s.detail))
        .count();

    let per_call_measured = llm_with_tok.len() >= 2
        || (llm_with_tok.len() == 1 && llm_all.len() <= 1);
    let mut per_call: Vec<LlmCallTokens> = Vec::new();
    let mut cause_map: HashMap<String, TokenCause> = HashMap::new();
    let mut baseline_context: u64 = 0;
    let mut peak_context: u64 = 0;

    if per_call_measured && !llm_with_tok.is_empty() {
        let total_calls = llm_with_tok.len();
        let mut prev_ctx: u64 = 0;
        let mut prev_end_ms: u64 = 0;
        for (idx, s) in llm_with_tok.iter().enumerate() {
            let tok = s.tokens.as_ref().unwrap();
            let ctx = tok.context_size();
            peak_context = peak_context.max(ctx);
            let remaining_calls = (total_calls.saturating_sub(idx + 1)) as u64;

            let (delta, cause) = if idx == 0 {
                baseline_context = ctx;
                (ctx, "baseline (system+tools+prompt)".to_string())
            } else {
                let d = ctx.saturating_sub(prev_ctx);
                // Inspect tool/vision spans that COMPLETED between the previous LLM call and this one.
                let between: Vec<&AppSpan> = tool_spans
                    .iter()
                    .copied()
                    .filter(|t| {
                        t.start_ms >= prev_end_ms.saturating_sub(25)
                            && t.end_ms <= s.start_ms.saturating_add(25)
                            && t.start_ms < s.end_ms
                    })
                    .collect();
                let vision_in_step = between
                    .iter()
                    .any(|t| t.category.starts_with("vision:") || is_image_path(&t.detail));
                let cause = if vision_in_step {
                    "vision (screenshots/images)".to_string()
                } else if let Some(first) = between.first() {
                    if between.len() == 1 {
                        format!("tool:{}", first.category)
                    } else {
                        let uniq: Vec<&str> = between.iter().map(|t| t.category.as_str()).take(2).collect();
                        format!("tools:{}", uniq.join("+"))
                    }
                } else {
                    "turn overhead / prompt".to_string()
                };
                (d, cause)
            };

            let entry = cause_map.entry(cause.clone()).or_insert_with(|| TokenCause {
                cause: cause.clone(),
                events: 0,
                direct_tokens: 0,
                replay_impact_tokens: 0,
            });
            entry.events += 1;
            entry.direct_tokens = entry.direct_tokens.saturating_add(delta);
            entry.replay_impact_tokens = entry
                .replay_impact_tokens
                .saturating_add(delta.saturating_mul(remaining_calls));

            per_call.push(LlmCallTokens {
                call_index: idx + 1,
                span_id: s.id.clone(),
                offset_ms: s.start_ms.saturating_sub(start_ms),
                dur_ms: s.dur_ms,
                context_size: ctx,
                fresh_input: tok.input,
                cached_input: tok.cached,
                output: tok.output,
                reasoning: tok.reasoning,
                context_delta: delta,
                cause,
            });
            prev_ctx = ctx;
            prev_end_ms = s.end_ms;
        }
    } else if total_tokens.total() > 0 {
        // Aggregate-only runtime (e.g. `codex exec --json` without rollout file)
        if total_tokens.input > 0 {
            cause_map.insert(
                "fresh input (aggregate; run rollout for per-step)".into(),
                TokenCause {
                    cause: "fresh input (aggregate; run rollout for per-step)".into(),
                    events: llm_all.len().max(1),
                    direct_tokens: total_tokens.input,
                    replay_impact_tokens: total_tokens.cached,
                },
            );
        }
    }

    if total_tokens.output + total_tokens.reasoning > 0 {
        cause_map.insert(
            "assistant output + reasoning".into(),
            TokenCause {
                cause: "assistant output + reasoning".into(),
                events: llm_all.len().max(1),
                direct_tokens: total_tokens.output.saturating_add(total_tokens.reasoning),
                replay_impact_tokens: 0,
            },
        );
    }

    let mut causes: Vec<TokenCause> = cause_map.into_values().collect();
    causes.sort_by(|a, b| {
        (b.direct_tokens + b.replay_impact_tokens)
            .cmp(&(a.direct_tokens + a.replay_impact_tokens))
            .then_with(|| b.direct_tokens.cmp(&a.direct_tokens))
    });

    TokenBreakdown {
        api_calls: llm_all.len().max(llm_with_tok.len()),
        per_call_measured,
        baseline_context,
        peak_context,
        fresh_input: total_tokens.input,
        cached_replay: total_tokens.cached,
        output: total_tokens.output,
        reasoning: total_tokens.reasoning,
        total: total_tokens.total(),
        image_reads,
        causes,
        per_call,
    }
}

fn finalize_profile(title: String, source_id: String, runtime: String, mut spans: Vec<AppSpan>) -> UnifiedProfile {
    spans.sort_by_key(|s| (s.start_ms, s.end_ms));
    let start_ms = spans.first().map(|s| s.start_ms).unwrap_or(0);
    let end_ms = spans.iter().map(|s| s.end_ms).max().unwrap_or(start_ms);
    let wall_ms = end_ms.saturating_sub(start_ms);
    let mut breakdown = BreakdownMs::default();
    let mut total_tokens = TokenUsage::default();
    let mut error_count = 0usize;

    for s in &spans {
        let has_same_kind_parent = s
            .parent_id
            .as_ref()
            .is_some_and(|pid| spans.iter().any(|p| &p.id == pid && p.kind == s.kind));
        if !has_same_kind_parent {
            match s.kind.as_str() {
                "llm" => breakdown.llm += s.dur_ms,
                "tool" | "subagent" => breakdown.tool += s.dur_ms,
                "wm" => breakdown.wm += s.dur_ms,
                "hook" => breakdown.hook += s.dur_ms,
                "proc" => breakdown.proc += s.dur_ms,
                _ => breakdown.app += s.dur_ms,
            }
        }
        if let Some(t) = &s.tokens {
            total_tokens.add_assign(t);
        }
        if !s.ok {
            error_count += 1;
        }
    }

    let token_breakdown = compute_token_breakdown(&spans, start_ms, &total_tokens);
    let mut top_slow = spans.clone();
    top_slow.sort_by(|a, b| b.dur_ms.cmp(&a.dur_ms));
    top_slow.truncate(12);

    UnifiedProfile {
        title,
        source_id,
        runtime,
        start_ms,
        end_ms,
        wall_ms,
        total_tokens,
        token_breakdown,
        error_count,
        breakdown_ms: breakdown,
        journey: build_journey(&spans, start_ms),
        spans,
        top_slow_spans: top_slow,
    }
}

/// Profile an agent session transcript AND automatically merge all overlapping
/// application/WM/hook/subprocess spans from `~/.agent-harness/traces/spans.jsonl`.
/// That file is machine-wide, so anything else active at the same time is merged too.
pub fn profile_session_unified(file: &Path, source_id: &str, runtime_hint: &str) -> UnifiedProfile {
    let (title, runtime, mut spans) = parse_agent_spans(file, runtime_hint);
    if let (Some(min_t), Some(max_t)) = (
        spans.iter().map(|s| s.start_ms).min(),
        spans.iter().map(|s| s.end_ms).max(),
    ) {
        let win_start = min_t.saturating_sub(2_000);
        let win_end = max_t.saturating_add(2_000);
        for s in read_app_spans(win_start, win_end, 500) {
            // Keep spans that occurred within this session window; exclude unrelated
            // long-lived background shells/daemons that started way before or ended way after.
            if s.start_ms < win_start || s.end_ms > win_end {
                continue;
            }
            if !spans.iter().any(|x| x.id == s.id) {
                spans.push(s);
            }
        }
    }
    finalize_profile(title, source_id.to_string(), runtime, spans)
}

/// Profile a transcript together with exactly the spans the caller collected (a blind-check
/// trial's driver and its own WM), never the machine-wide span file.
pub fn profile_session_with_spans(
    file: &Path,
    source_id: &str,
    runtime_hint: &str,
    collected: &[AppSpan],
) -> UnifiedProfile {
    let (title, runtime, mut spans) = parse_agent_spans(file, runtime_hint);
    for s in collected {
        if !spans.iter().any(|x| x.id == s.id) {
            spans.push(s.clone());
        }
    }
    finalize_profile(title, source_id.to_string(), runtime, spans)
}

/// Build a live unified flamechart of recent application + compositor + hook spans
/// (for immediate workspace inspection even without choosing a specific LLM transcript).
pub fn profile_live_application(window_ms: u64, extra_spans: &[AppSpan]) -> UnifiedProfile {
    let now = now_ms();
    let since = now.saturating_sub(window_ms);
    let mut spans = read_app_spans(since, 0, 400);
    for s in extra_spans {
        if s.end_ms >= since && !spans.iter().any(|x| x.id == s.id) {
            spans.push(s.clone());
        }
    }
    // Keep the live timeline window focused on recent activity instead of letting
    // an hour-old idle shell squash the last 5 minutes into a 1% sliver.
    for s in &mut spans {
        if s.start_ms < since {
            s.start_ms = since;
            s.dur_ms = s.end_ms.saturating_sub(s.start_ms);
        }
    }
    finalize_profile(
        "Live Workspace & Application Timeline".into(),
        "live-app".into(),
        "app+wm".into(),
        spans,
    )
}

pub fn resolve_session_by_id(id_or_latest: &str) -> Result<(std::path::PathBuf, String, String), String> {
    let p = Path::new(id_or_latest);
    if p.is_file() {
        let sid = p
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
            .to_string();
        return Ok((p.to_path_buf(), sid, "unknown".into()));
    }
    let sessions = crate::sessions::discover_live_sessions(200);
    if sessions.is_empty() {
        return Err(format!("No sessions found matching \"{id_or_latest}\""));
    }
    let chosen = if id_or_latest.is_empty() || id_or_latest == "latest" {
        sessions.into_iter().next()
    } else {
        sessions
            .into_iter()
            .find(|s| s.id == id_or_latest || s.id.starts_with(id_or_latest))
    };
    let Some(s) = chosen else {
        return Err(format!("Session not found: {id_or_latest}"));
    };
    Ok((std::path::PathBuf::from(s.file_path), s.id, s.runtime))
}

pub fn to_chrome_trace_json(profile: &UnifiedProfile) -> Value {
    let mut lane_tids: HashMap<&str, usize> = HashMap::new();
    let mut events: Vec<Value> = Vec::new();
    for s in &profile.spans {
        let next_tid = lane_tids.len() + 1;
        let tid = *lane_tids.entry(s.source.as_str()).or_insert(next_tid);
        events.push(serde_json::json!({
            "name": s.name,
            "cat": s.category,
            "ph": "X",
            "ts": s.start_ms.saturating_sub(profile.start_ms) * 1000,
            "dur": s.dur_ms.max(1) * 1000,
            "pid": 1,
            "tid": tid,
            "args": {
                "source": s.source,
                "kind": s.kind,
                "ok": s.ok,
                "detail": s.detail,
            }
        }));
    }
    for (name, tid) in lane_tids {
        events.push(serde_json::json!({
            "name": "thread_name",
            "ph": "M",
            "pid": 1,
            "tid": tid,
            "args": { "name": name }
        }));
    }
    serde_json::json!({
        "displayTimeUnit": "ms",
        "traceEvents": events,
    })
}

pub fn fmt_ms_short(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else {
        format!("{:.1}m", ms as f64 / 60_000.0)
    }
}

fn fmt_tok_short(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

pub fn format_profile_text(p: &UnifiedProfile) -> String {
    let b = &p.breakdown_ms;
    let tb = &p.token_breakdown;
    let mut lines = vec![
        format!("Profile: {} [{}] ({})", p.title, p.runtime, p.source_id),
        format!(
            "  Wall: {} | LLM: {} | Tool: {} | WM: {} | App: {} | Proc/Hook: {} | Errors: {}",
            fmt_ms_short(p.wall_ms),
            fmt_ms_short(b.llm),
            fmt_ms_short(b.tool),
            fmt_ms_short(b.wm),
            fmt_ms_short(b.app),
            fmt_ms_short(b.hook + b.proc),
            p.error_count,
        ),
    ];
    if tb.total > 0 {
        lines.push(format!(
            "  Tokens: {} total (fresh {} | cached replay {} | out {} | rsn {}) | {} LLM calls | baseline {} -> peak {} | {} images",
            fmt_tok_short(tb.total),
            fmt_tok_short(tb.fresh_input),
            fmt_tok_short(tb.cached_replay),
            fmt_tok_short(tb.output),
            fmt_tok_short(tb.reasoning),
            tb.api_calls,
            fmt_tok_short(tb.baseline_context),
            fmt_tok_short(tb.peak_context),
            tb.image_reads,
        ));
        if !tb.causes.is_empty() {
            lines.push("  Token spend by cause:".into());
            for c in tb.causes.iter().take(8) {
                lines.push(format!(
                    "    - {:34} direct {:>7} | replay tax {:>7} | total impact {:>7} ({}x)",
                    c.cause,
                    fmt_tok_short(c.direct_tokens),
                    fmt_tok_short(c.replay_impact_tokens),
                    fmt_tok_short(c.direct_tokens + c.replay_impact_tokens),
                    c.events,
                ));
            }
        }
        if !tb.per_call.is_empty() {
            lines.push("  Per-call context growth:".into());
            for c in tb.per_call.iter().take(12) {
                lines.push(format!(
                    "    - #{:<2} +{:7} ctx {:>7} (+{:>6}) | fresh {:>6} cached {:>6} out {:>4} rsn {:>4} | {}",
                    c.call_index,
                    fmt_ms_short(c.offset_ms),
                    fmt_tok_short(c.context_size),
                    fmt_tok_short(c.context_delta),
                    fmt_tok_short(c.fresh_input),
                    fmt_tok_short(c.cached_input),
                    c.output,
                    c.reasoning,
                    c.cause,
                ));
            }
        }
    }
    if !p.top_slow_spans.is_empty() {
        lines.push("  Slowest spans:".into());
        for s in p.top_slow_spans.iter().take(8) {
            let err = if s.ok { "" } else { " [ERR]" };
            lines.push(format!(
                "    - {:8} {:16} {:24} {}{}",
                fmt_ms_short(s.dur_ms),
                s.source,
                s.category,
                s.detail.chars().take(72).collect::<String>(),
                err
            ));
        }
    }
    lines.join("\n")
}

/// Zero-duration span carrying what the agent said/reasoned at `ts` (journey narration).
fn thought_span(id: String, runtime: &str, category: &str, text: &str, ts: u64) -> AppSpan {
    AppSpan {
        id,
        parent_id: None,
        source: format!("agent:{runtime}"),
        kind: "thought".into(),
        category: category.into(),
        name: category.into(),
        detail: text.chars().take(600).collect(),
        start_ms: ts,
        end_ms: ts,
        dur_ms: 0,
        ok: true,
        pid: None,
        tokens: None,
    }
}

pub fn render_profile_html(profile: &UnifiedProfile) -> String {
    let raw_json = serde_json::to_string(profile).unwrap_or_else(|_| "{}".into());
    // Safe embedding inside <script type="application/json"> (neutralize closing tags & line separators)
    let safe_json = raw_json
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let esc_title = profile
        .title
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><title>{esc_title} — Flamechart</title>
<style>
:root{{color-scheme:dark;font:13px/1.45 ui-monospace,SFMono-Regular,Menlo,monospace;background:#0a0e14;color:#e6edf3}}
body{{margin:0;padding:18px 22px}}h1{{font-size:16px;margin:0 0 8px;color:#f0f6fc}}
.meta{{color:#79c0ff;margin-bottom:6px;font-size:12px}}
.tok-meta{{color:#d2a8ff;margin-bottom:10px;font-size:12px}}
.tabs{{display:flex;gap:8px;margin-bottom:10px}}
.tab{{background:#141c28;border:1px solid #2a3648;color:#9fb0c7;padding:5px 12px;border-radius:5px;cursor:pointer;font:12px inherit}}
.tab.active{{background:#1f324d;border-color:#58a6ff;color:#f0f6fc;font-weight:600}}
.legend{{display:flex;gap:12px;flex-wrap:wrap;margin-bottom:10px;font-size:11px;color:#8b949e}}
.legend span{{display:inline-flex;align-items:center;gap:5px}}.swatch{{width:10px;height:10px;border-radius:2px;display:inline-block}}
.bar-wrap{{border:1px solid #263241;background:#0f1621;border-radius:8px;padding:12px;overflow-x:auto}}
.ruler{{display:flex;justify-content:space-between;font-size:10px;color:#6e7681;border-bottom:1px solid #212b38;padding-bottom:6px;margin-bottom:10px}}
.lane{{margin-bottom:12px}}.lane-lbl{{font-size:11px;color:#8b949e;margin-bottom:4px}}
.row{{position:relative;height:22px;margin-bottom:3px;background:#0b111a;border-radius:3px}}
.span{{position:absolute;top:1px;height:20px;border-radius:3px;padding:0 5px;box-sizing:border-box;overflow:hidden;white-space:nowrap;text-overflow:ellipsis;font-size:11px;line-height:20px;color:#0a0e14;font-weight:600;cursor:pointer}}
.k-llm{{background:#58a6ff}}.k-tool,.k-subagent{{background:#bc8cff}}.k-wm{{background:#3fb950}}.k-app{{background:#d29922}}.k-hook,.k-proc{{background:#7c8cff}}.k-err{{background:#f85149;color:#fff}}
.t-cached{{background:#2f4b7c;color:#dbeafe}}.t-fresh{{background:#f59e0b;color:#0a0e14}}.t-out{{background:#a78bfa;color:#0a0e14}}
table{{width:100%;border-collapse:collapse;font-size:12px;margin-top:8px}}
th,td{{text-align:left;padding:5px 8px;border-bottom:1px solid #1e2938}}th{{color:#8b949e;font-weight:600}}
.tok-row{{display:flex;align-items:center;gap:8px;margin-bottom:5px;font-size:11px}}
.tok-idx{{width:34px;color:#8b949e}}.tok-bar-bg{{flex:1;height:18px;background:#0b111a;border-radius:3px;display:flex;overflow:hidden}}
.tok-seg{{height:100%;display:inline-block}}.tok-lbl{{width:280px;color:#c9d1d9;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}}
.jr{{display:grid;grid-template-columns:330px 1fr;gap:14px;padding:10px;border:1px solid #1e2938;border-radius:8px;margin-bottom:10px;background:#0f1621}}
.jr.err{{border-color:#f85149}}.jr img{{width:320px;border-radius:4px;border:1px solid #263241;cursor:zoom-in}}
.jr-h{{color:#8b949e;font-size:11px;margin-bottom:4px}}.jr-act{{color:#7ee787;font-weight:600;margin:4px 0}}
.jr-say{{color:#d2a8ff;margin:3px 0;white-space:pre-wrap}}.jr-res{{color:#c9d1d9;margin:2px 0}}.jr-res.bad{{color:#ff7b72;font-weight:600}}
#insp{{margin-top:12px;padding:10px 12px;border:1px solid #263241;background:#111926;border-radius:6px;white-space:pre-wrap;min-height:48px}}
.hidden{{display:none}}
</style></head><body>
<h1>{esc_title}</h1>
<div id="meta" class="meta"></div>
<div id="tok-meta" class="tok-meta"></div>
<div class="tabs">
  <button id="btn-journey" class="tab active" onclick="setMode('journey')">Journey</button>
  <button id="btn-time" class="tab" onclick="setMode('time')">Time Flamechart</button>
  <button id="btn-tok" class="tab" onclick="setMode('tokens')">Token Spend &amp; Context</button>
</div>
<div id="legend-time" class="legend hidden">
  <span><i class="swatch k-llm"></i>LLM / network</span>
  <span><i class="swatch k-tool"></i>Tool</span>
  <span><i class="swatch k-wm"></i>WM / surface</span>
  <span><i class="swatch k-app"></i>App / UI commit</span>
  <span><i class="swatch k-proc"></i>Proc / hook</span>
  <span><i class="swatch k-err"></i>Error</span>
</div>
<div id="legend-tok" class="legend hidden">
  <span><i class="swatch t-cached"></i>Cached replay (O(N^2) tax)</span>
  <span><i class="swatch t-fresh"></i>Fresh uncached input</span>
  <span><i class="swatch t-out"></i>Output + reasoning</span>
</div>
<div id="journey"></div>
<div id="chart" class="bar-wrap hidden"></div>
<div id="tok-panel" class="bar-wrap hidden"></div>
<div id="insp">Click any span to inspect details.</div>
<script id="profile-data" type="application/json">{safe_json}</script>
<script>
const p = JSON.parse(document.getElementById("profile-data").textContent);
const fmt = ms => ms < 1000 ? Math.round(ms) + "ms" : ms < 60000 ? (ms/1000).toFixed(2) + "s" : (ms/60000).toFixed(1) + "m";
const fmtK = n => n >= 1e6 ? (n/1e6).toFixed(2)+"M" : n >= 1e3 ? (n/1e3).toFixed(1)+"k" : String(n||0);
const b = p.breakdownMs || {{}};
const tb = p.tokenBreakdown || {{}};
const tokTot = tb.total || (p.totalTokens ? (p.totalTokens.input + p.totalTokens.cached + p.totalTokens.output + p.totalTokens.reasoning) : 0);
document.getElementById("meta").textContent =
  `wall ${{fmt(p.wallMs||0)}} | llm ${{fmt(b.llm||0)}} | tool ${{fmt(b.tool||0)}} | wm ${{fmt(b.wm||0)}} | app ${{fmt(b.app||0)}} | proc ${{fmt((b.hook||0)+(b.proc||0))}} | err ${{p.errorCount||0}} | spans ${{(p.spans||[]).length}}`;
document.getElementById("tok-meta").textContent = tokTot > 0
  ? `tokens ${{fmtK(tokTot)}} total | fresh in ${{fmtK(tb.freshInput||0)}} | cached replay ${{fmtK(tb.cachedReplay||0)}} | out ${{fmtK(tb.output||0)}} | rsn ${{fmtK(tb.reasoning||0)}} | ${{tb.apiCalls||0}} LLM calls | baseline ${{fmtK(tb.baselineContext||0)}} -> peak ${{fmtK(tb.peakContext||0)}} | ${{tb.imageReads||0}} images`
  : "no token telemetry recorded in this trace";

function setMode(m) {{
  document.getElementById("journey").classList.toggle("hidden", m !== "journey");
  document.getElementById("btn-journey").classList.toggle("active", m === "journey");
  document.getElementById("chart").classList.toggle("hidden", m !== "time");
  document.getElementById("legend-time").classList.toggle("hidden", m !== "time");
  document.getElementById("tok-panel").classList.toggle("hidden", m !== "tokens");
  document.getElementById("legend-tok").classList.toggle("hidden", m !== "tokens");
  document.getElementById("btn-time").classList.toggle("active", m === "time");
  document.getElementById("btn-tok").classList.toggle("active", m === "tokens");
}}

// Journey: what the actor saw, said and did, step by step (built in Rust: p.journey).
(function renderJourney() {{
  const el = document.getElementById("journey");
  const J = p.journey || [];
  if (!J.length) {{ el.innerHTML = '<div class="jr-h">No surface actions in this profile.</div>'; setMode("time"); return; }}
  const esc = t => String(t || "").replace(/[&<>]/g, c => ({{"&":"&amp;","<":"&lt;",">":"&gt;"}})[c]);
  const frameSrc = f => encodeURIComponent(p.sourceId || "") + "/" + f;
  el.innerHTML = J.map(s => {{
    const bad = (s.results || []).some(r => r.failed);
    const img = s.frame ? `<a href="${{frameSrc(s.frame)}}" target="_blank"><img loading="lazy" src="${{frameSrc(s.frame)}}" alt="screen after step ${{s.step}}"></a>` : '<div class="jr-h">(no frame)</div>';
    return `<div class="jr${{bad ? " err" : ""}}"><div>${{img}}</div><div>
      <div class="jr-h">step ${{s.step}} · +${{fmt(s.offsetMs)}}${{s.tokensToDecide ? " · " + fmtK(s.tokensToDecide) + " tokens to decide" : ""}}</div>
      ${{(s.thoughts || []).map(x => `<div class="jr-say">💭 ${{esc(x)}}</div>`).join("")}}
      <div class="jr-act">▶ ${{esc(s.action)}}</div>
      ${{(s.results || []).map(r => `<div class="jr-res${{r.failed ? " bad" : ""}}">${{r.failed ? "✗" : "↳"}} ${{esc(r.text)}}</div>`).join("")}}
    </div></div>`;
  }}).join("");
}})();

const lanes = new Map();
for (const s of (p.spans || [])) {{
  if (!lanes.has(s.source)) lanes.set(s.source, []);
  lanes.get(s.source).push(s);
}}
const laneRank = src => src.startsWith("agent:") ? 0 : src.startsWith("surface:") ? 1 : src.startsWith("agent-wm") ? 2 : src.startsWith("ui:") ? 3 : 4;
const sortedLanes = [...lanes.entries()].sort((a, b) => laneRank(a[0]) - laneRank(b[0]) || a[0].localeCompare(b[0]));
const total = Math.max(1, p.wallMs || 1);
const chart = document.getElementById("chart");
const ruler = document.createElement("div"); ruler.className = "ruler";
for (let i = 0; i <= 4; i++) {{
  const t = document.createElement("span");
  t.textContent = "+" + fmt((total * i) / 4);
  ruler.appendChild(t);
}}
chart.appendChild(ruler);
for (const [src, items] of sortedLanes) {{
  items.sort((a, b) => a.startMs - b.startMs || b.durMs - a.durMs);
  const lane = document.createElement("div"); lane.className = "lane";
  const lbl = document.createElement("div"); lbl.className = "lane-lbl"; lbl.textContent = "LANE: " + src;
  lane.appendChild(lbl);
  const rows = [];
  for (const s of items) {{
    let lv = rows.findIndex(r => r.end <= s.startMs);
    if (lv < 0) {{ lv = rows.length; const el = document.createElement("div"); el.className = "row"; rows.push({{ end: 0, el }}); lane.appendChild(el); }}
    rows[lv].end = Math.max(s.endMs, s.startMs + 1);
    const bar = document.createElement("div");
    bar.className = "span " + (s.ok === false ? "k-err" : ("k-" + (s.kind || "app")));
    const left = Math.max(0, Math.min(99.5, ((s.startMs - p.startMs) / total) * 100));
    const width = Math.max(0.45, (Math.max(1, s.durMs) / total) * 100);
    bar.style.left = left.toFixed(3) + "%";
    bar.style.width = Math.min(100 - left, width).toFixed(3) + "%";
    const tokTag = s.tokens ? ` · ${{fmtK(s.tokens.input + s.tokens.cached + s.tokens.output + s.tokens.reasoning)}}t` : "";
    bar.textContent = s.category + " (" + fmt(s.durMs) + tokTag + ")";
    bar.title = `${{s.category}} | ${{fmt(s.durMs)}} | +${{fmt(s.startMs - p.startMs)}}${{tokTag}}${{s.detail ? " | " + s.detail : ""}}`;
    bar.onclick = () => {{ document.getElementById("insp").textContent = JSON.stringify(s, null, 2); }};
    rows[lv].el.appendChild(bar);
  }}
  chart.appendChild(lane);
}}

// Token Spend & Context Growth panel
const tokPanel = document.getElementById("tok-panel");
const causes = tb.causes || [];
const perCall = tb.perCall || [];
if (causes.length === 0 && perCall.length === 0) {{
  tokPanel.textContent = "No per-call or aggregate token telemetry found in this trace.";
}} else {{
  if (perCall.length > 0) {{
    const h = document.createElement("div"); h.className = "lane-lbl"; h.textContent = "PER-CALL CONTEXT & TOKEN SPEND (each bar = 1 LLM API call)";
    tokPanel.appendChild(h);
    const maxCall = Math.max(1, ...perCall.map(c => c.contextSize + c.output + c.reasoning));
    for (const c of perCall) {{
      const row = document.createElement("div"); row.className = "tok-row";
      row.innerHTML = `<span class="tok-idx">#${{c.callIndex}}</span>`;
      const bg = document.createElement("div"); bg.className = "tok-bar-bg";
      const seg = (cls, val) => {{
        if (!val) return;
        const el = document.createElement("span");
        el.className = "tok-seg " + cls;
        el.style.width = ((val / maxCall) * 100).toFixed(2) + "%";
        bg.appendChild(el);
      }};
      seg("t-cached", c.cachedInput);
      seg("t-fresh", c.freshInput);
      seg("t-out", c.output + c.reasoning);
      row.appendChild(bg);
      const lbl = document.createElement("span"); lbl.className = "tok-lbl";
      lbl.textContent = `ctx ${{fmtK(c.contextSize)}} (+${{fmtK(c.contextDelta)}}) · fresh ${{fmtK(c.freshInput)}} · ${{c.cause}}`;
      row.appendChild(lbl);
      row.style.cursor = "pointer";
      row.onclick = () => {{ document.getElementById("insp").textContent = JSON.stringify(c, null, 2); }};
      tokPanel.appendChild(row);
    }}
  }}
  if (causes.length > 0) {{
    const h2 = document.createElement("div"); h2.className = "lane-lbl"; h2.style.marginTop = "14px";
    h2.textContent = "TOKEN SPEND BY CAUSE (direct added + downstream O(N^2) cached replay tax)";
    tokPanel.appendChild(h2);
    const tbl = document.createElement("table");
    tbl.innerHTML = "<thead><tr><th>Cause</th><th>Events</th><th>Direct Fresh</th><th>Replay Impact</th><th>Total Impact</th></tr></thead><tbody></tbody>";
    const tbEl = tbl.querySelector("tbody");
    for (const c of causes) {{
      const tr = document.createElement("tr");
      tr.innerHTML = `<td>${{c.cause}}</td><td>${{c.events}}</td><td>${{fmtK(c.directTokens)}}</td><td>${{fmtK(c.replayImpactTokens)}}</td><td><b>${{fmtK(c.directTokens + c.replayImpactTokens)}}</b></td>`;
      tbEl.appendChild(tr);
    }}
    tokPanel.appendChild(tbl);
  }}
}}
</script></body></html>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rfc3339_timestamps_accurately() {
        let ms = parse_rfc3339_ms("2026-11-30T05:55:01.557Z").unwrap();
        assert_eq!(ms % 1000, 557);
        let ms2 = parse_rfc3339_ms("2026-11-30T05:55:02.557Z").unwrap();
        assert_eq!(ms2 - ms, 1000);
    }

    #[test]
    fn merges_codex_stream_spans_and_computes_breakdown() {
        let dir = std::env::temp_dir().join(format!("hc-prof-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let file = dir.join("codex.jsonl");
        let lines = [
            r#"{"type":"turn.started","timestamp":"2026-11-30T05:55:00.000Z","model":"gpt-test"}"#,
            r#"{"type":"item.started","timestamp":"2026-11-30T05:55:01.000Z","item":{"id":"c1","type":"command_execution","command":"wm-act click 40 20"}}"#,
            r#"{"type":"item.completed","timestamp":"2026-11-30T05:55:02.500Z","item":{"id":"c1","type":"command_execution","command":"wm-act click 40 20","exit_code":0}}"#,
            r#"{"type":"turn.completed","timestamp":"2026-11-30T05:55:03.000Z","usage":{"input_tokens":1000,"cached_input_tokens":200,"output_tokens":100,"reasoning_output_tokens":50}}"#,
        ];
        fs::write(&file, lines.join("\n") + "\n").unwrap();
        let prof = profile_session_unified(&file, "cx-1", "codex");
        assert_eq!(prof.breakdown_ms.llm, 1000);
        assert_eq!(prof.breakdown_ms.tool, 1500);
        // OpenAI inclusive usage: 1000 input (800 fresh + 200 cached) + 100 output (50 visible + 50 reasoning) = 1100
        assert_eq!(prof.total_tokens.input, 800);
        assert_eq!(prof.total_tokens.cached, 200);
        assert_eq!(prof.total_tokens.output, 50);
        assert_eq!(prof.total_tokens.reasoning, 50);
        assert_eq!(prof.total_tokens.total(), 1100);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_blind_check_codex_underscore_ts_and_merges_surface_spans() {
        let dir = std::env::temp_dir().join(format!("hc-prof-ts-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let file = dir.join("surface-codex.jsonl");
        let lines = [
            r#"{"type":"thread.started","thread_id":"t1","_ts":1700000000000}"#,
            r#"{"type":"turn.started","_ts":1700000000016}"#,
            r#"{"type":"item.started","item":{"id":"item_0","type":"command_execution","command":"/bin/zsh -lc 'wm-act click 795 510'"},"_ts":1700000007138}"#,
            r#"{"type":"item.completed","item":{"id":"item_0","type":"command_execution","command":"/bin/zsh -lc 'wm-act click 795 510'","exit_code":0,"status":"completed"},"_ts":1700000007457}"#,
            r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"Done"},"_ts":1700000011265}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":500,"cached_input_tokens":100,"output_tokens":50,"reasoning_output_tokens":0},"_ts":1700000011275}"#,
        ];
        fs::write(&file, lines.join("\n") + "\n").unwrap();
        let extra = vec![
            AppSpan {
                id: "surf-1".into(),
                parent_id: None,
                source: "surface:wm".into(),
                kind: "wm".into(),
                category: "surface:click".into(),
                name: "click".into(),
                detail: "x=795 y=510".into(),
                start_ms: 1700000007145,
                end_ms: 1700000007445,
                dur_ms: 300,
                ok: true,
                pid: None,
                tokens: None,
            },
            AppSpan {
                id: "surf-1-1".into(),
                parent_id: Some("surf-1".into()),
                source: "surface:wm".into(),
                kind: "wm".into(),
                category: "wm:wait_settle".into(),
                name: "wait_settle".into(),
                detail: "changed=true settled=true".into(),
                start_ms: 1700000007160,
                end_ms: 1700000007380,
                dur_ms: 220,
                ok: true,
                pid: None,
                tokens: None,
            },
        ];
        let prof = profile_session_with_spans(&file, "surf-cx", "codex", &extra);
        // LLM: (7138 - 16 = 7122) + (11265 - 7457 = 3808) = 10930ms
        assert_eq!(prof.breakdown_ms.llm, 10_930);
        // Tool: 7457 - 7138 = 319ms
        assert_eq!(prof.breakdown_ms.tool, 319);
        // Surface WM: 300ms (child wait_settle of 220ms must NOT double-count)
        assert_eq!(prof.breakdown_ms.wm, 300);
        assert_eq!(prof.wall_ms, 1700000011265 - 1700000000016);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn journey_groups_thoughts_actions_frames_and_failures() {
        let sp = |id: &str, parent: Option<&str>, source: &str, kind: &str, name: &str, detail: &str, t: u64, ok: bool| AppSpan {
            id: id.into(), parent_id: parent.map(String::from), source: source.into(), kind: kind.into(),
            category: name.into(), name: name.into(), detail: detail.into(), start_ms: t, end_ms: t, dur_ms: 0, ok, pid: None, tokens: None,
        };
        let spans = vec![
            sp("t1", None, "agent:codex", "thought", "reasoning", "Open a terminal", 1000, true),
            sp("s1", None, "surface:wm", "wm", "type", r#"{"op":"type","text":"pdftotext x.pdf","submit":true,"rawOp":"type"}"#, 2000, true),
            sp("s1-3", Some("s1"), "surface:wm", "wm", "frame.png", "frame=001.png 100 bytes (960x600)", 2100, true),
            sp("p1", None, "win:Terminal", "proc", "pdftotext", "pdftotext x.pdf (exit 127)", 2050, false),
        ];
        let j = build_journey(&spans, 0);
        assert_eq!(j.len(), 2);
        assert_eq!(j[1].thoughts, vec!["Open a terminal".to_string()]);
        assert_eq!(j[1].action, "type \"pdftotext x.pdf\" ⏎");
        assert_eq!(j[1].frame.as_deref(), Some("001.png"));
        assert!(j[1].results.iter().any(|r| r.failed && r.text.contains("exit 127")));
        let click = sp("s2", None, "surface:wm", "wm", "click", r#"{"op":"click","x":3,"y":4,"modifiers":["ctrl"],"rawOp":"click"}"#, 3000, true);
        assert_eq!(action_text(&click), "ctrl+click (3,4)");
    }

    #[test]
    fn claude_content_block_rows_are_one_call_and_cache_writes_count_as_input() {
        let dir = std::env::temp_dir().join(format!("ah-prof-dedupe-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let f = dir.join("claude.jsonl");
        let u = r#""usage":{"input_tokens":2,"cache_read_input_tokens":100,"cache_creation_input_tokens":50,"output_tokens":7}"#;
        let lines = [
            format!(r#"{{"type":"assistant","timestamp":"2026-11-30T06:00:01.000Z","message":{{"id":"m1","role":"assistant","model":"claude-test",{u},"content":[{{"type":"thinking","thinking":"x"}}]}}}}"#),
            format!(r#"{{"type":"assistant","timestamp":"2026-11-30T06:00:02.000Z","message":{{"id":"m1","role":"assistant","model":"claude-test",{u},"content":[{{"type":"tool_use","id":"t1","name":"Bash","input":{{"command":"ls"}}}}]}}}}"#),
        ];
        fs::write(&f, lines.join("\n") + "\n").unwrap();
        let prof = profile_session_unified(&f, "cl-d", "");
        let llm: Vec<_> = prof.spans.iter().filter(|s| s.kind == "llm").collect();
        assert_eq!(llm.len(), 1);
        let t = llm[0].tokens.as_ref().unwrap();
        assert_eq!((t.input, t.cached), (52, 100));
        assert_eq!(prof.spans.iter().filter(|s| s.kind == "tool").count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_codex_rollout_and_claude_jsonl_spans() {
        let dir = std::env::temp_dir().join(format!("hc-prof-multi-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let claude = dir.join("claude.jsonl");
        let claude_lines = [
            r#"{"type":"user","timestamp":"2026-11-30T06:00:00.000Z","message":{"role":"user","content":"run tests"}}"#,
            r#"{"type":"assistant","timestamp":"2026-11-30T06:00:02.000Z","message":{"role":"assistant","model":"claude-test","usage":{"input_tokens":100,"output_tokens":20},"content":[{"type":"tool_use","id":"tu1","name":"Bash","input":{"command":"npm test"}}]}}"#,
            r#"{"type":"user","timestamp":"2026-11-30T06:00:05.500Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu1","is_error":false}]}}"#,
        ];
        fs::write(&claude, claude_lines.join("\n") + "\n").unwrap();
        let prof = profile_session_unified(&claude, "cl-1", "");
        assert_eq!(prof.runtime, "claude");
        assert_eq!(prof.breakdown_ms.llm, 2000);
        assert_eq!(prof.breakdown_ms.tool, 3500);

        let rollout = dir.join("rollout.jsonl");
        let rollout_lines = [
            r#"{"type":"session_meta","timestamp":"2026-11-30T06:00:00.000Z","payload":{"id":"r1"}}"#,
            r#"{"type":"event_msg","timestamp":"2026-11-30T06:00:01.000Z","payload":{"type":"user_message","message":"hi"}}"#,
            r#"{"type":"response_item","timestamp":"2026-11-30T06:00:03.200Z","payload":{"type":"function_call","call_id":"fc1","name":"shell","arguments":"cargo test"}}"#,
            r#"{"type":"response_item","timestamp":"2026-11-30T06:00:06.000Z","payload":{"type":"function_call_output","call_id":"fc1","output":"Process exited with code 0"}}"#,
        ];
        fs::write(&rollout, rollout_lines.join("\n") + "\n").unwrap();
        let prof_r = profile_session_unified(&rollout, "cx-r1", "");
        assert_eq!(prof_r.runtime, "codex");
        assert_eq!(prof_r.breakdown_ms.llm, 2200);
        assert_eq!(prof_r.breakdown_ms.tool, 2800);

        // Per-call Codex rollout token breakdown with vision (view_image) + replay impact
        let vision_rollout = dir.join("rollout-vision.jsonl");
        let v_lines = [
            r#"{"type":"session_meta","timestamp":"2026-11-30T06:00:00.000Z","payload":{"id":"rv1"}}"#,
            r#"{"type":"turn_context","timestamp":"2026-11-30T06:00:00.100Z","payload":{"model":"gpt-6.1-terra"}}"#,
            r#"{"type":"event_msg","timestamp":"2026-11-30T06:00:01.000Z","payload":{"type":"user_message","message":"click button"}}"#,
            r#"{"type":"response_item","timestamp":"2026-11-30T06:00:03.000Z","payload":{"type":"function_call","call_id":"v1","name":"view_image","arguments":"{\"path\":\"./screen.png\"}"}}"#,
            r#"{"type":"event_msg","timestamp":"2026-11-30T06:00:03.010Z","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":12100},"last_token_usage":{"input_tokens":12000,"cached_input_tokens":0,"output_tokens":100,"reasoning_output_tokens":40}}}}"#,
            r#"{"type":"response_item","timestamp":"2026-11-30T06:00:03.200Z","payload":{"type":"function_call_output","call_id":"v1","output":"ok"}}"#,
            r#"{"type":"response_item","timestamp":"2026-11-30T06:00:06.000Z","payload":{"type":"function_call","call_id":"c1","name":"exec_command","arguments":"{\"cmd\":\"wm-act click 10 20\"}"}}"#,
            r#"{"type":"event_msg","timestamp":"2026-11-30T06:00:06.010Z","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":27200},"last_token_usage":{"input_tokens":15000,"cached_input_tokens":12000,"output_tokens":100,"reasoning_output_tokens":30}}}}"#,
            r#"{"type":"response_item","timestamp":"2026-11-30T06:00:06.300Z","payload":{"type":"function_call_output","call_id":"c1","output":"ok"}}"#,
            r#"{"type":"event_msg","timestamp":"2026-11-30T06:00:08.000Z","payload":{"type":"agent_message","message":"done"}}"#,
            r#"{"type":"event_msg","timestamp":"2026-11-30T06:00:08.010Z","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":42700},"last_token_usage":{"input_tokens":15400,"cached_input_tokens":15000,"output_tokens":100,"reasoning_output_tokens":20}}}}"#,
        ];
        fs::write(&vision_rollout, v_lines.join("\n") + "\n").unwrap();
        let pv = profile_session_unified(&vision_rollout, "cx-rv1", "codex");
        assert_eq!(pv.token_breakdown.api_calls, 3);
        assert!(pv.token_breakdown.per_call_measured);
        assert_eq!(pv.token_breakdown.baseline_context, 12_000);
        assert_eq!(pv.token_breakdown.peak_context, 15_400);
        assert_eq!(pv.token_breakdown.image_reads, 1);
        let vis = pv
            .token_breakdown
            .causes
            .iter()
            .find(|c| c.cause.starts_with("vision"))
            .expect("vision cause attributed");
        assert_eq!(vis.direct_tokens, 3000);
        assert_eq!(vis.replay_impact_tokens, 3000);
        let _ = fs::remove_dir_all(&dir);
    }
}
