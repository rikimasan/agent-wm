pub mod fleet;
pub mod http_client;
pub mod models;
pub mod profile;
pub mod sessions;
pub mod setup;
pub mod spans;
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

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
