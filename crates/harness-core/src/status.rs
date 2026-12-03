//! `agent-harness status`: a read-only view of what this machine offers the harness
//! (detected agent runtimes, the environment image, the shared tools folder).
//! The harness never writes global agent config; see `shared_tools_dir` in lib.rs.

use std::env;

use serde_json::{json, Value};

use crate::{
    agent_homes::{agents_root, credentials_dir, present_credentials},
    models::probe_runtimes,
    shared_tools_dir,
    wm_client::default_image,
};

pub fn get_harness_status() -> Value {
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
        "platform": format!("{}/{}", env::consts::OS, env::consts::ARCH),
        "image": default_image(),
        "sharedTools": shared_tools_dir(),
        "agentHomes": agents_root(),
        "credentialsDir": credentials_dir(),
        "credentials": present_credentials(),
        "runtimes": runtimes,
    })
}
