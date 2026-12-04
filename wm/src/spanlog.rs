//! This compositor session's own spans: WM operations, app frame timings, traced processes and
//! OpenTelemetry exports from apps it launched. Kept in memory and served at `GET /spans`, so a
//! client (blind-check) collects exactly this session's spans and never another session's.
//! Each span is also appended to the machine-wide `spans.jsonl` (when that folder is mounted)
//! for `agent-harness profile`.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use harness_core::spans::{append_span, AppSpan};
use serde::Serialize;

/// Spans kept in memory. A client that reads after every action never comes close; if one
/// falls behind, `missed` says how many it lost.
const CAPACITY: usize = 2000;

#[derive(Clone, Default)]
pub(crate) struct SpanLog(Arc<Mutex<Inner>>);

#[derive(Default)]
struct Inner {
    /// Prefixed to every span id, so ids stay unique when sessions are merged: WMs in containers
    /// all run as pid 1, and the ids they build (`wm-<pid>-<n>`, `proc-<pid>-<start>`) collide.
    session: String,
    spans: VecDeque<AppSpan>,
    /// Spans dropped from the front. The span at index `i` has sequence number `dropped + i + 1`.
    dropped: u64,
}

/// The spans recorded after a sequence number; pass `next` back to continue from here.
#[derive(Serialize)]
pub(crate) struct SpanPage {
    pub(crate) spans: Vec<AppSpan>,
    pub(crate) next: u64,
    pub(crate) missed: u64,
}

impl SpanLog {
    pub(crate) fn new() -> Self {
        let session = harness_core::random_hex_token()
            .map(|t| t[..8].to_string())
            .unwrap_or_else(|_| format!("{:x}", harness_core::now_ms()));
        Self(Arc::new(Mutex::new(Inner { session, ..Inner::default() })))
    }

    pub(crate) fn push(&self, mut span: AppSpan) {
        let mut inner = self.0.lock().unwrap();
        if !inner.session.is_empty() {
            span.id = format!("{}-{}", inner.session, span.id);
            if let Some(parent) = &mut span.parent_id {
                *parent = format!("{}-{parent}", inner.session);
            }
        }
        append_span(&span);
        inner.spans.push_back(span);
        if inner.spans.len() > CAPACITY {
            inner.spans.pop_front();
            inner.dropped += 1;
        }
    }

    pub(crate) fn after(&self, after: u64) -> SpanPage {
        let inner = self.0.lock().unwrap();
        let skip = (after.saturating_sub(inner.dropped) as usize).min(inner.spans.len());
        SpanPage {
            spans: inner.spans.iter().skip(skip).cloned().collect(),
            next: inner.dropped + inner.spans.len() as u64,
            missed: inner.dropped.saturating_sub(after),
        }
    }

    pub(crate) fn recent(&self) -> Vec<AppSpan> {
        self.0.lock().unwrap().spans.iter().cloned().collect()
    }

    pub(crate) fn error_count(&self) -> usize {
        self.0.lock().unwrap().spans.iter().filter(|s| !s.ok).count()
    }
}
