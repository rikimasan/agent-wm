//! Agent homes the harness owns.
//!
//! Agents that run inside the workspace never see the user's own config folders. Each runtime
//! gets a persistent home under `~/.agent-harness/agents/`, laid out exactly like the user's
//! (`.claude`, `.codex`, `.pi`, `.gemini`), mounted as that runtime's folder in the container.
//! The harness rewrites its config there on every launch; agents may write their own state
//! (sessions, caches), but nothing on the host ever loads config from these folders.
//!
//! Credentials live separately in `~/.agent-harness/credentials/`, one file per environment
//! variable, mounted read-only and exported only by the agent's launch script in the container.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde_json::json;

use crate::{harness_home, home_dir};

/// The rules every harness-launched agent gets (shipped in the binary).
pub const AGENT_RULES: &str = include_str!("../../../src/rules/agent-rules.md");
const PI_CONTEXT_HYGIENE: &str = include_str!("../../../extensions/context-hygiene/index.ts");

/// Where `harness-hook` lives inside the environment image.
const HOOK_IN_IMAGE: &str = "/usr/local/bin/harness-hook";
/// The workspace folder inside the container (see `build_docker_workspace_mounts`).
pub const CONTAINER_WORKSPACE: &str = "projects/workspace";
/// Where the credentials folder is mounted inside the container.
pub const CONTAINER_CREDENTIALS: &str = "/run/agent-credentials";

/// Credential files the harness knows how to use. Each file's name is the environment
/// variable it becomes; its content is the value.
pub const KNOWN_CREDENTIALS: [&str; 4] = [
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
];

/// The per-runtime config folders of one "home". `ConfigDirs::user()` is the user's own;
/// `ConfigDirs::harness(root)` mirrors it under a harness-owned root.
#[derive(Clone, Debug)]
pub struct ConfigDirs {
    pub claude: PathBuf,
    pub codex: PathBuf,
    pub pi: PathBuf,
    pub gemini: PathBuf,
}

impl ConfigDirs {
    pub fn user() -> Self {
        Self::under(&home_dir())
    }

    /// The harness's persistent agent homes (`~/.agent-harness/agents`).
    pub fn harness() -> Self {
        Self::under(&agents_root())
    }

    pub fn under(base: &Path) -> Self {
        Self {
            claude: base.join(".claude"),
            codex: base.join(".codex"),
            pi: base.join(".pi"),
            gemini: base.join(".gemini"),
        }
    }

    /// `(host folder, folder name under the container's $HOME)` for each runtime.
    pub fn mounts(&self) -> [(&Path, &'static str); 4] {
        [
            (&self.claude, ".claude"),
            (&self.codex, ".codex"),
            (&self.pi, ".pi"),
            (&self.gemini, ".gemini"),
        ]
    }
}

pub fn agents_root() -> PathBuf {
    harness_home().join("agents")
}

pub fn credentials_dir() -> PathBuf {
    harness_home().join("credentials")
}

/// Names of the credential files that exist (and are non-empty), never their contents.
pub fn present_credentials() -> Vec<String> {
    KNOWN_CREDENTIALS
        .iter()
        .filter(|name| fs::metadata(credentials_dir().join(name)).is_ok_and(|m| m.len() > 0))
        .map(|s| s.to_string())
        .collect()
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("Failed creating {}: {e}", dir.display()))?;
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&tmp, text).map_err(|e| format!("Failed writing {}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Failed writing {}: {e}", path.display())
    })
}

fn pretty(v: serde_json::Value) -> String {
    serde_json::to_string_pretty(&v).unwrap_or_default() + "\n"
}

fn command_hook(args: &str, timeout: u32) -> serde_json::Value {
    json!({ "type": "command", "command": format!("{HOOK_IN_IMAGE} {args}"), "timeout": timeout })
}

/// Write the harness's config into a set of agent homes: rules, session hooks, Codex's trust
/// for the workspace folder, pi's context-hygiene extension. Called on every launch, so these
/// files always match this build of the harness. Agent-written state is left alone.
pub fn prepare(dirs: &ConfigDirs, container_home: &str) -> Result<(), String> {
    // Claude Code (CLAUDE_CONFIG_DIR points here, so its .claude.json lives here too).
    write(&dirs.claude.join("CLAUDE.md"), AGENT_RULES)?;
    write(
        &dirs.claude.join("settings.json"),
        &pretty(json!({ "hooks": {
            "SessionStart": [{ "hooks": [command_hook("session-start --format claude", 10)] }],
            "UserPromptSubmit": [{ "hooks": [command_hook("pre-invocation --format claude", 5)] }],
        }})),
    )?;

    // Codex.
    write(&dirs.codex.join("AGENTS.md"), AGENT_RULES)?;
    write(
        &dirs.codex.join("hooks.json"),
        &pretty(json!({ "hooks": {
            "SessionStart": [{ "hooks": [command_hook("session-start --format codex", 10)] }],
        }})),
    )?;
    write(
        &dirs.codex.join("config.toml"),
        &format!(
            "[projects.\"{container_home}/{CONTAINER_WORKSPACE}\"]\ntrust_level = \"trusted\"\n"
        ),
    )?;

    // pi.
    write(&dirs.pi.join("agent").join("AGENTS.md"), AGENT_RULES)?;
    write(
        &dirs
            .pi
            .join("agent")
            .join("extensions")
            .join("context-hygiene")
            .join("index.ts"),
        PI_CONTEXT_HYGIENE,
    )?;

    // agy (its Linux login lives in .gemini/antigravity-cli and is left as is).
    write(&dirs.gemini.join("config").join("AGENTS.md"), AGENT_RULES)?;
    write(
        &dirs.gemini.join("config").join("hooks.json"),
        &pretty(json!({
            "agent-harness-session-start": { "SessionStart": [command_hook("session-start", 10)] },
            "agent-harness-shared-tools-refresh": { "PreInvocation": [command_hook("pre-invocation", 5)] },
            "agent-harness-permission-audit": {
                "PostToolUse": [{ "matcher": "run_command", "hooks": [command_hook("post-tool-use", 5)] }]
            },
        })),
    )?;
    // agy keeps its login and settings here; add the workspace to its trusted folders without
    // touching anything else agy stored in the file.
    let agy_settings = dirs.gemini.join("antigravity-cli").join("settings.json");
    let mut settings: serde_json::Map<String, serde_json::Value> = fs::read_to_string(&agy_settings)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let workspace = format!("{container_home}/{CONTAINER_WORKSPACE}");
    let trusted = settings.entry("trustedWorkspaces").or_insert_with(|| json!([]));
    if let Some(list) = trusted.as_array_mut() {
        if !list.iter().any(|v| v.as_str() == Some(workspace.as_str())) {
            list.push(json!(workspace));
        }
    }
    write(&agy_settings, &pretty(serde_json::Value::Object(settings)))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_writes_harness_config_and_keeps_agent_state() {
        let root = std::env::temp_dir().join(format!("ah-homes-{}", std::process::id()));
        let dirs = ConfigDirs::under(&root);
        fs::create_dir_all(dirs.claude.join("projects")).unwrap();
        fs::write(dirs.claude.join("projects").join("session.jsonl"), "{}\n").unwrap();
        fs::create_dir_all(&dirs.codex).unwrap();
        fs::write(dirs.codex.join("config.toml"), "model = \"agent-picked\"\n").unwrap();

        prepare(&dirs, "/home/agent").unwrap();

        assert_eq!(
            fs::read_to_string(dirs.claude.join("CLAUDE.md")).unwrap(),
            AGENT_RULES
        );
        let claude: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(dirs.claude.join("settings.json")).unwrap())
                .unwrap();
        assert!(claude["hooks"]["SessionStart"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .starts_with("/usr/local/bin/harness-hook session-start --format claude"));
        // The harness owns config.toml: rewritten to its trust entry for the workspace.
        assert_eq!(
            fs::read_to_string(dirs.codex.join("config.toml")).unwrap(),
            "[projects.\"/home/agent/projects/workspace\"]\ntrust_level = \"trusted\"\n"
        );
        // Agent-written state survives.
        assert!(dirs.claude.join("projects").join("session.jsonl").is_file());
        assert!(dirs
            .pi
            .join("agent/extensions/context-hygiene/index.ts")
            .is_file());
        let agy: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(dirs.gemini.join("antigravity-cli/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(agy["trustedWorkspaces"], json!(["/home/agent/projects/workspace"]));
        let leftovers = fs::read_dir(&dirs.claude)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"));
        assert!(!leftovers);
        let _ = fs::remove_dir_all(&root);
    }
}
