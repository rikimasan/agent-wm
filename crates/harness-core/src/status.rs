//! `agent-harness status`: a read-only view of what this machine offers the harness
//! (detected agent runtimes, the environment image, the shared tools folder).
//! The harness never writes global agent config; see `shared_tools_dir` in lib.rs.

use std::{env, path::Path};

use serde_json::{json, Value};

use crate::{models::probe_runtimes, shared_tools_dir, wm_client::default_image};

pub fn get_harness_status(package_root: &Path) -> Value {
    let runtimes: Vec<Value> = probe_runtimes()
        .into_iter()
        .map(|rt| {
            json!({
                "id": rt.id,
                "installed": rt.installed,
                "ready": rt.ready,
                "bin": if rt.bin.is_empty() { Value::Null } else { json!(rt.bin) },
                "defaultModel": if rt.default_model.is_empty() { Value::Null } else { json!(rt.default_model) },
                "modelCount": rt.models.len(),
            })
        })
        .collect();
    json!({
        "packageRoot": package_root,
        "platform": format!("{}/{}", env::consts::OS, env::consts::ARCH),
        "image": default_image(),
        "sharedTools": shared_tools_dir(),
        "runtimes": runtimes,
    })
}
