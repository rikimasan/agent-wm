pub mod agent_homes;
pub mod fleet;
pub mod http_client;
pub mod models;
pub mod profile;
pub mod sessions;
pub mod spans;
pub mod status;
pub mod wm_client;

use std::path::PathBuf;

pub fn home_dir() -> PathBuf {
    if let Ok(h) = std::env::var("AGENT_HARNESS_LIVE_HOME") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

pub fn harness_home() -> PathBuf {
    if let Ok(h) = std::env::var("AGENT_HARNESS_HOME") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    home_dir().join(".agent-harness")
}

/// Tools agents build for reuse across projects. Put on PATH only for agents the harness
/// launches (never on the user's own shell PATH). `$AGENT_HARNESS_SHARED_TOOLS` overrides.
pub fn shared_tools_dir() -> PathBuf {
    if let Ok(d) = std::env::var("AGENT_HARNESS_SHARED_TOOLS") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    harness_home().join("shared-tools")
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
