use std::{
    collections::HashMap,
    fs,
};

use serde::{Deserialize, Serialize};

use crate::{
    harness_home, now_ms,
    sessions::{discover_live_sessions, LiveSession},
    spans::{read_app_spans, AppSpan},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationStat {
    pub key: String,
    pub kind: String,
    pub calls: usize,
    pub total_ms: u64,
    pub p95_ms: u64,
    pub errors: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlindTraceRecord {
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub runtime: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub exit_code: i32,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub actions: usize,
    #[serde(default)]
    pub failed_actions: usize,
    #[serde(default)]
    pub repeated_actions: usize,
    #[serde(default)]
    pub tokens_total: u64,
    #[serde(default)]
    pub task_preview: String,
    #[serde(default)]
    pub trace_jsonl_path: String,
    #[serde(default)]
    pub flamegraph_path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetSnapshot {
    pub sessions_count: usize,
    pub app_spans_count: usize,
    pub total_app_ms: u64,
    pub total_errors: usize,
    pub top_operations: Vec<OperationStat>,
    pub blind_traces: Vec<BlindTraceRecord>,
    pub recent_sessions: Vec<LiveSession>,
}

pub fn read_recent_blind_traces(limit: usize) -> Vec<BlindTraceRecord> {
    let file = harness_home().join("blind-traces").join("index.jsonl");
    let Ok(raw) = fs::read_to_string(file) else {
        return Vec::new();
    };
    let mut out: Vec<BlindTraceRecord> = raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<BlindTraceRecord>(l).ok())
        .collect();
    out.reverse();
    out.truncate(limit);
    out
}

pub fn collect_fleet_snapshot(extra_app_spans: &[AppSpan]) -> FleetSnapshot {
    let recent_sessions = discover_live_sessions(12);
    let since = now_ms().saturating_sub(14 * 24 * 3600 * 1000);
    let mut app_spans = read_app_spans(since, 0, 2000);
    for s in extra_app_spans {
        if !app_spans.iter().any(|x| x.id == s.id) {
            app_spans.push(s.clone());
        }
    }

    let mut groups: HashMap<(String, String), (Vec<u64>, usize)> = HashMap::new();
    let mut total_app_ms = 0u64;
    let mut total_errors = 0usize;
    for s in &app_spans {
        total_app_ms = total_app_ms.saturating_add(s.dur_ms);
        if !s.ok {
            total_errors += 1;
        }
        let entry = groups
            .entry((s.category.clone(), s.kind.clone()))
            .or_insert_with(|| (Vec::new(), 0));
        entry.0.push(s.dur_ms);
        if !s.ok {
            entry.1 += 1;
        }
    }

    let mut top_operations: Vec<OperationStat> = groups
        .into_iter()
        .map(|((key, kind), (mut durs, errors))| {
            durs.sort_unstable();
            let calls = durs.len();
            let total_ms: u64 = durs.iter().sum();
            let p95_idx = ((calls.saturating_sub(1)) * 95) / 100;
            let p95_ms = durs.get(p95_idx).copied().unwrap_or(0);
            OperationStat {
                key,
                kind,
                calls,
                total_ms,
                p95_ms,
                errors,
            }
        })
        .collect();
    top_operations.sort_by(|a, b| b.total_ms.cmp(&a.total_ms));
    top_operations.truncate(12);

    let blind_traces = read_recent_blind_traces(8);

    FleetSnapshot {
        sessions_count: recent_sessions.len(),
        app_spans_count: app_spans.len(),
        total_app_ms,
        total_errors,
        top_operations,
        blind_traces,
        recent_sessions,
    }
}
