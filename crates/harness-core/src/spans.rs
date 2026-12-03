use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

use serde::{Deserialize, Serialize};

use crate::{harness_home, now_ms};

static SPAN_SEQ: AtomicU64 = AtomicU64::new(1);

/// Canonical, disjoint token accounting across all LLM providers:
/// - `input`: fresh (uncached) input tokens
/// - `cached`: cache-read input tokens (disjoint from `input`)
/// - `output`: visible output tokens (disjoint from `reasoning`)
/// - `reasoning`: reasoning/thinking output tokens (disjoint from `output`)
/// Thus `context_size() = input + cached` and `total() = input + cached + output + reasoning`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub cached: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub reasoning: u64,
}

impl TokenUsage {
    /// Normalize OpenAI/Codex inclusive usage fields (`input_tokens` includes `cached_input_tokens`;
    /// `output_tokens` includes `reasoning_output_tokens`) into canonical disjoint buckets.
    pub fn from_openai_raw(
        input_total: u64,
        cached_input: u64,
        output_total: u64,
        reasoning_output: u64,
    ) -> Self {
        Self {
            input: input_total.saturating_sub(cached_input),
            cached: cached_input,
            output: output_total.saturating_sub(reasoning_output),
            reasoning: reasoning_output,
        }
    }

    /// Build from Anthropic/Agy disjoint usage fields (`input_tokens` excludes `cache_read_tokens`).
    pub fn from_anthropic_raw(
        fresh_input: u64,
        cached_input: u64,
        output: u64,
        reasoning: u64,
    ) -> Self {
        Self {
            input: fresh_input,
            cached: cached_input,
            output,
            reasoning,
        }
    }

    /// Total prompt context tokens sent on this call (`fresh_input + cached`).
    pub fn context_size(&self) -> u64 {
        self.input.saturating_add(self.cached)
    }

    pub fn total(&self) -> u64 {
        self.input
            .saturating_add(self.cached)
            .saturating_add(self.output)
            .saturating_add(self.reasoning)
    }

    pub fn add_assign(&mut self, other: &Self) {
        self.input = self.input.saturating_add(other.input);
        self.cached = self.cached.saturating_add(other.cached);
        self.output = self.output.saturating_add(other.output);
        self.reasoning = self.reasoning.saturating_add(other.reasoning);
    }
}

/// Unified span emitted by applications, `agent-wm`, hooks, subprocesses, and agents.
/// Stored as one JSON object per line in `~/.agent-harness/traces/spans.jsonl`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSpan {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Lane / source identifier (e.g. "agent-wm", "hook:SessionStart", "app:server", or agent session id).
    pub source: String,
    /// Span kind: "llm" | "tool" | "wm" | "app" | "hook" | "proc" | "subagent" | "wait_human"
    pub kind: String,
    pub category: String,
    pub name: String,
    #[serde(default)]
    pub detail: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub dur_ms: u64,
    #[serde(default = "default_true")]
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<TokenUsage>,
}

fn default_true() -> bool {
    true
}

pub fn trace_file_path() -> PathBuf {
    if let Ok(p) = std::env::var("AGENT_HARNESS_TRACE_FILE") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    harness_home().join("traces").join("spans.jsonl")
}

pub fn append_span(span: &AppSpan) {
    append_span_to(&trace_file_path(), span);
}

pub fn append_span_to(path: &Path, span: &AppSpan) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        if let Ok(mut line) = serde_json::to_string(span) {
            line.push('\n');
            let _ = file.write_all(line.as_bytes());
        }
    }
}

/// RAII timer that records an application/compositor/hook span on drop.
pub struct SpanGuard {
    source: String,
    kind: String,
    category: String,
    name: String,
    detail: String,
    start_ms: u64,
    started: Instant,
    ok: bool,
    path: PathBuf,
}

impl SpanGuard {
    pub fn start(
        source: impl Into<String>,
        kind: impl Into<String>,
        category: impl Into<String>,
        name: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            source: source.into(),
            kind: kind.into(),
            category: category.into(),
            name: name.into(),
            detail: detail.into(),
            start_ms: now_ms(),
            started: Instant::now(),
            ok: true,
            path: trace_file_path(),
        }
    }

    pub fn set_ok(&mut self, ok: bool) {
        self.ok = ok;
    }

    pub fn set_detail(&mut self, detail: impl Into<String>) {
        self.detail = detail.into();
    }

    pub fn finish(mut self) -> AppSpan {
        let span = self.build_span();
        append_span_to(&self.path, &span);
        // Prevent double-emit in Drop
        self.path = PathBuf::new();
        span
    }

    fn build_span(&self) -> AppSpan {
        let dur_ms = self.started.elapsed().as_millis() as u64;
        let end_ms = self.start_ms.saturating_add(dur_ms);
        let seq = SPAN_SEQ.fetch_add(1, Ordering::Relaxed);
        AppSpan {
            id: format!("sp-{}-{seq}", std::process::id()),
            parent_id: None,
            source: self.source.clone(),
            kind: self.kind.clone(),
            category: self.category.clone(),
            name: self.name.clone(),
            detail: self.detail.chars().take(240).collect(),
            start_ms: self.start_ms,
            end_ms,
            dur_ms,
            ok: self.ok,
            pid: Some(std::process::id()),
            tokens: None,
        }
    }
}

impl Drop for SpanGuard {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let span = self.build_span();
            append_span_to(&self.path, &span);
        }
    }
}

/// Read recent application spans from `spans.jsonl` (bounded tail read up to 4 MB so it stays <5ms).
pub fn read_app_spans(since_ms: u64, until_ms: u64, max_items: usize) -> Vec<AppSpan> {
    read_app_spans_from(&trace_file_path(), since_ms, until_ms, max_items)
}

pub fn read_app_spans_from(
    path: &Path,
    since_ms: u64,
    until_ms: u64,
    max_items: usize,
) -> Vec<AppSpan> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    const MAX_TAIL_BYTES: u64 = 4 * 1024 * 1024;
    let skipped_head = len > MAX_TAIL_BYTES;
    if skipped_head {
        let _ = file.seek(SeekFrom::Start(len - MAX_TAIL_BYTES));
    }
    let mut reader = BufReader::new(file);
    let mut first = skipped_head;
    let mut out = Vec::new();
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap_or(0) > 0 {
        if first {
            first = false;
            line.clear();
            continue;
        }
        if let Ok(span) = serde_json::from_str::<AppSpan>(line.trim()) {
            let in_window = (since_ms == 0 || span.end_ms >= since_ms)
                && (until_ms == 0 || span.start_ms <= until_ms);
            if in_window {
                out.push(span);
            }
        }
        line.clear();
    }
    if out.len() > max_items {
        let drop_n = out.len() - max_items;
        out.drain(0..drop_n);
    }
    out
}

/// Parse standard OpenTelemetry OTLP/HTTP JSON (`POST /v1/traces`) into unified `AppSpan`s.
pub fn parse_otlp_json(body: &[u8]) -> Vec<AppSpan> {
    let Ok(root) = serde_json::from_slice::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let Some(res_spans) = root.get("resourceSpans").and_then(|v| v.as_array()) else {
        return out;
    };
    for rs in res_spans {
        let service = rs
            .pointer("/resource/attributes")
            .and_then(|v| v.as_array())
            .and_then(|attrs| {
                attrs.iter().find_map(|a| {
                    if a.get("key").and_then(|k| k.as_str()) == Some("service.name") {
                        a.pointer("/value/stringValue")
                            .and_then(|s| s.as_str())
                            .map(String::from)
                    } else {
                        None
                    }
                })
            })
            .unwrap_or_else(|| "app".into());

        let Some(scope_spans) = rs.get("scopeSpans").and_then(|v| v.as_array()) else {
            continue;
        };
        for ss in scope_spans {
            let Some(spans) = ss.get("spans").and_then(|v| v.as_array()) else {
                continue;
            };
            for sp in spans {
                let name = sp
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("span")
                    .to_string();
                let parse_ns = |k: &str| -> u64 {
                    sp.get(k)
                        .and_then(|v| {
                            v.as_u64()
                                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
                        })
                        .unwrap_or(0)
                        / 1_000_000
                };
                let start_ms = parse_ns("startTimeUnixNano");
                let end_ms = parse_ns("endTimeUnixNano").max(start_ms);
                let dur_ms = end_ms.saturating_sub(start_ms);
                let span_id = sp
                    .get("spanId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("otel-{s}"))
                    .unwrap_or_else(|| format!("otel-{}-{}", now_ms(), out.len()));
                let parent_id = sp
                    .get("parentSpanId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("otel-{s}"));
                let status_code = sp
                    .pointer("/status/code")
                    .and_then(|v| v.as_i64().or_else(|| if v.as_str() == Some("STATUS_CODE_ERROR") { Some(2) } else { Some(0) }))
                    .unwrap_or(0);
                let ok = status_code != 2;
                let attrs_summary: Vec<String> = sp
                    .get("attributes")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .take(5)
                            .filter_map(|a| {
                                let k = a.get("key")?.as_str()?;
                                let val = a.get("value")?;
                                let v_str = val
                                    .get("stringValue")
                                    .and_then(|s| s.as_str())
                                    .map(String::from)
                                    .or_else(|| val.get("intValue").and_then(|i| i.as_str().map(String::from).or_else(|| i.as_i64().map(|n| n.to_string()))))
                                    .or_else(|| val.get("boolValue").and_then(|b| b.as_bool()).map(|b| b.to_string()))?;
                                Some(format!("{k}={v_str}"))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let status_msg = sp
                    .pointer("/status/message")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty());
                let mut detail_parts: Vec<String> = Vec::new();
                if let Some(msg) = status_msg {
                    detail_parts.push(msg.to_string());
                }
                detail_parts.extend(attrs_summary);
                let detail = detail_parts.join(" | ").chars().take(200).collect();

                out.push(AppSpan {
                    id: span_id,
                    parent_id,
                    source: format!("otel:{service}"),
                    kind: "app".into(),
                    category: format!("otel:{name}"),
                    name,
                    detail,
                    start_ms,
                    end_ms,
                    dur_ms,
                    ok,
                    pid: None,
                    tokens: None,
                });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_otlp_http_json_spans() {
        let payload = br#"{
          "resourceSpans": [{
            "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "checkout-api" } }] },
            "scopeSpans": [{
              "spans": [{
                "spanId": "abc123",
                "parentSpanId": "root01",
                "name": "POST /pay",
                "startTimeUnixNano": "1764500000000000000",
                "endTimeUnixNano": "1764500000250000000",
                "status": { "code": 2 },
                "attributes": [{ "key": "http.status_code", "value": { "intValue": "500" } }]
              }]
            }]
          }]
        }"#;
        let spans = parse_otlp_json(payload);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].source, "otel:checkout-api");
        assert_eq!(spans[0].dur_ms, 250);
        assert_eq!(spans[0].ok, false);
        assert_eq!(spans[0].parent_id.as_deref(), Some("otel-root01"));
        assert!(spans[0].detail.contains("http.status_code=500"));
    }

    #[test]
    fn round_trips_application_spans_and_filters_by_time_window() {
        let dir = std::env::temp_dir().join(format!("hc-spans-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = dir.join("spans.jsonl");

        let s1 = AppSpan {
            id: "1".into(),
            parent_id: None,
            source: "agent-wm".into(),
            kind: "wm".into(),
            category: "wm:click".into(),
            name: "click".into(),
            detail: "x=40 y=20".into(),
            start_ms: 1000,
            end_ms: 1025,
            dur_ms: 25,
            ok: true,
            pid: Some(42),
            tokens: None,
        };
        let s2 = AppSpan {
            id: "2".into(),
            parent_id: None,
            source: "app:api".into(),
            kind: "app".into(),
            category: "http:GET".into(),
            name: "GET /orders".into(),
            detail: "200".into(),
            start_ms: 5000,
            end_ms: 5300,
            dur_ms: 300,
            ok: true,
            pid: Some(43),
            tokens: None,
        };
        append_span_to(&file, &s1);
        append_span_to(&file, &s2);

        let all = read_app_spans_from(&file, 0, 0, 100);
        assert_eq!(all.len(), 2);
        let win = read_app_spans_from(&file, 4000, 6000, 100);
        assert_eq!(win.len(), 1);
        assert_eq!(win[0].category, "http:GET");
        let _ = fs::remove_dir_all(&dir);
    }
}
