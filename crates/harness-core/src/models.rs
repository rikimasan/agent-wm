use std::{
    env,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::home_dir;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeReadiness {
    pub id: String,
    pub display_name: String,
    pub installed: bool,
    pub ready: bool,
    pub bin: String,
    pub auth_detail: String,
    pub default_model: String,
    pub models: Vec<String>,
}

fn find_executable(bin: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|p| env::split_paths(&p).collect())
        .unwrap_or_default();
    let local_bin = home_dir().join(".local").join("bin");
    if !dirs.contains(&local_bin) {
        dirs.push(local_bin);
    }
    for dir in dirs {
        let candidate = dir.join(bin);
        if let Ok(meta) = fs::metadata(&candidate) {
            if meta.is_file() && (meta.permissions().mode() & 0o111 != 0) {
                return Some(candidate);
            }
        }
    }
    None
}

fn file_non_empty(p: &Path) -> bool {
    fs::metadata(p).map(|m| m.is_file() && m.len() > 2).unwrap_or(false)
}

fn dir_exists(p: &Path) -> bool {
    fs::metadata(p).map(|m| m.is_dir()).unwrap_or(false)
}

fn parse_codex_default_model(home: &Path) -> String {
    let cfg = fs::read_to_string(home.join(".codex").join("config.toml")).unwrap_or_default();
    for line in cfg.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("model") {
            let rest = rest.trim_start();
            if let Some(val) = rest.strip_prefix('=') {
                let m = val.trim().trim_matches('"').trim_matches('\'');
                if !m.is_empty() {
                    return m.to_string();
                }
            }
        }
    }
    String::new()
}

fn parse_codex_cached_models(home: &Path) -> Vec<String> {
    let raw = fs::read_to_string(home.join(".codex").join("models_cache.json")).unwrap_or_default();
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Vec::new();
    };
    val.get("models")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|m| m.get("visibility").and_then(|v| v.as_str()) != Some("hidden"))
                .filter_map(|m| m.get("slug").or_else(|| m.get("id")).and_then(|s| s.as_str()))
                .take(5)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

pub fn probe_runtimes() -> Vec<RuntimeReadiness> {
    let home = home_dir();
    let specs: [(&str, &str, &str); 6] = [
        ("codex", "Codex CLI", "codex"),
        ("agy", "Antigravity CLI", "agy"),
        ("claude", "Claude Code", "claude"),
        ("pi", "Pi Coding Agent", "pi"),
        ("opencode", "OpenCode CLI", "opencode"),
        ("gemini", "Gemini CLI", "gemini"),
    ];

    specs
        .iter()
        .map(|&(id, display, bin_name)| {
            let bin = find_executable(bin_name)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let installed = !bin.is_empty();
            let (authed, auth_detail, default_model, models) = match id {
                "codex" => {
                    let has_key = env::var("OPENAI_API_KEY").map(|v| !v.is_empty()).unwrap_or(false)
                        || file_non_empty(&home.join(".codex").join("auth.json"));
                    let dm = parse_codex_default_model(&home);
                    let ms = parse_codex_cached_models(&home);
                    (has_key, if has_key { "auth.json / key" } else { "auth needed" }, dm, ms)
                }
                "agy" => {
                    let has = dir_exists(&home.join(".gemini").join("antigravity-cli"));
                    (has, if has { "oauth ready" } else { "login needed" }, String::new(), Vec::new())
                }
                "claude" => {
                    let has = env::var("ANTHROPIC_API_KEY").map(|v| !v.is_empty()).unwrap_or(false)
                        || file_non_empty(&home.join(".claude.json"))
                        || dir_exists(&home.join(".claude"));
                    (has, if has { "session / key" } else { "login needed" }, String::new(), Vec::new())
                }
                "pi" => {
                    let has = file_non_empty(&home.join(".pi").join("agent").join("auth.json"))
                        || dir_exists(&home.join(".pi").join("agent"));
                    (has, if has { "auth.json" } else { "login needed" }, String::new(), Vec::new())
                }
                "opencode" => {
                    let has = env::var("OPENAI_API_KEY").is_ok()
                        || env::var("ANTHROPIC_API_KEY").is_ok()
                        || dir_exists(&home.join(".local").join("share").join("opencode"));
                    (has, if has { "configured" } else { "auth needed" }, String::new(), Vec::new())
                }
                "gemini" => {
                    let has = env::var("GEMINI_API_KEY").map(|v| !v.is_empty()).unwrap_or(false)
                        || file_non_empty(&home.join(".gemini").join("oauth_creds.json"));
                    (has, if has { "oauth / key" } else { "login needed" }, String::new(), Vec::new())
                }
                _ => (false, "unknown", String::new(), Vec::new()),
            };
            let ready = installed && authed;
            RuntimeReadiness {
                id: id.into(),
                display_name: display.into(),
                installed,
                ready,
                bin,
                auth_detail: if !installed {
                    "not installed".into()
                } else {
                    auth_detail.into()
                },
                default_model,
                models,
            }
        })
        .collect()
}
