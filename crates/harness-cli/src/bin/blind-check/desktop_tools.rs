//! The actor's desktop as MCP tools: the same actions as the `wm-act` command, sent through the
//! same relay, but each result carries the screen as an image. With `wm-act` an actor has to act
//! and then open ./screen.png itself, and whether it does that in one step or two doubles what a
//! run costs; a tool result that already shows the screen makes acting and seeing one step.
//!
//! Speaks MCP over stdio (one JSON-RPC message per line) to the agent CLI that started it.

use std::{
    fs,
    io::{self, BufRead, Write},
    path::Path,
};

use base64::Engine;
use harness_core::wm_client::parse_action;
use serde_json::{json, Map, Value};

use super::{relay_request, RELAY_DIR};

/// Name the server is registered under with each agent CLI.
pub const SERVER_NAME: &str = "desktop";

#[derive(Clone, Copy)]
enum Arg {
    /// A number, passed on in the position it is listed.
    Number { required: bool },
    /// Text, passed on in the position it is listed.
    Text,
    /// `enter`: press Return after typing.
    Enter,
    /// `mods`: keys held during a click or drag.
    Mods,
}

struct Tool {
    name: &'static str,
    /// The relay action this tool performs.
    action: &'static str,
    about: &'static str,
    args: &'static [(&'static str, Arg, &'static str)],
}

const POINT: &str = "pixels in the latest screenshot";
const X: (&str, Arg, &str) = ("x", Arg::Number { required: true }, POINT);
const Y: (&str, Arg, &str) = ("y", Arg::Number { required: true }, POINT);
const MODS: (&str, Arg, &str) = ("mods", Arg::Mods, "keys held meanwhile");

const TOOLS: [Tool; 11] = [
    Tool { name: "look", action: "look", about: "See the screen as it is now.", args: &[] },
    Tool { name: "click", action: "click", about: "Click at a point.", args: &[X, Y, MODS] },
    Tool { name: "double_click", action: "double-click", about: "Double-click at a point.", args: &[X, Y, MODS] },
    Tool { name: "right_click", action: "right-click", about: "Right-click at a point.", args: &[X, Y, MODS] },
    Tool { name: "move", action: "move", about: "Move the pointer to a point without clicking.", args: &[X, Y] },
    Tool {
        name: "drag",
        action: "drag",
        about: "Press at one point, move to another and release.",
        args: &[
            ("x1", Arg::Number { required: true }, POINT),
            ("y1", Arg::Number { required: true }, POINT),
            ("x2", Arg::Number { required: true }, POINT),
            ("y2", Arg::Number { required: true }, POINT),
            MODS,
        ],
    },
    Tool {
        name: "scroll",
        action: "scroll",
        about: "Turn the scroll wheel with the pointer at a point.",
        args: &[
            X,
            Y,
            ("dy", Arg::Number { required: true }, "vertical amount"),
            ("dx", Arg::Number { required: false }, "horizontal amount"),
        ],
    },
    Tool {
        name: "type",
        action: "type",
        about: "Type text literally into whatever has keyboard focus.",
        args: &[("text", Arg::Text, "the text"), ("enter", Arg::Enter, "press Return afterwards")],
    },
    Tool {
        name: "key",
        action: "key",
        about: "Press a key or a combination.",
        args: &[("key", Arg::Text, "e.g. Return, Escape, ctrl+s, alt+Tab")],
    },
    Tool {
        name: "wait",
        action: "wait",
        about: "Wait, then see the screen.",
        args: &[("ms", Arg::Number { required: false }, "milliseconds")],
    },
    Tool {
        name: "zoom",
        action: "zoom",
        about: "Look closer: returns one region of the latest screenshot at full resolution. Changes nothing on screen.",
        args: &[
            X,
            Y,
            ("w", Arg::Number { required: true }, "width in screenshot pixels"),
            ("h", Arg::Number { required: true }, "height in screenshot pixels"),
        ],
    },
];

fn tools(zoom: bool) -> impl Iterator<Item = &'static Tool> {
    TOOLS.iter().filter(move |t| zoom || t.action != "zoom")
}

fn describe(tool: &Tool) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for &(name, arg, about) in tool.args {
        let schema = match arg {
            Arg::Number { .. } => json!({ "type": "number", "description": about }),
            Arg::Text => json!({ "type": "string", "description": about }),
            Arg::Enter => json!({ "type": "boolean", "description": about }),
            Arg::Mods => json!({
                "type": "array",
                "description": about,
                "items": { "type": "string", "enum": ["ctrl", "shift", "alt", "super"] },
            }),
        };
        properties.insert(name.into(), schema);
        if matches!(arg, Arg::Number { required: true } | Arg::Text) {
            required.push(name);
        }
    }
    let shows = if tool.action == "zoom" { "" } else { " Returns the screen as it is afterwards." };
    json!({
        "name": tool.name,
        "description": format!("{}{shows}", tool.about),
        "inputSchema": { "type": "object", "properties": properties, "required": required },
    })
}

/// The tool's arguments as the `wm-act` command line would give them, so both front ends are
/// parsed by the same `parse_action`.
fn command_line(tool: &Tool, given: &Value) -> Result<Vec<String>, String> {
    let mut line = Vec::new();
    let mut flags = Vec::new();
    for &(name, arg, _) in tool.args {
        let value = given.get(name).filter(|v| !v.is_null());
        match (arg, value) {
            (Arg::Number { .. }, Some(v)) => {
                let n = v.as_f64().ok_or_else(|| format!("{name} must be a number"))?;
                line.push(n.to_string());
            }
            (Arg::Number { required: true }, None) | (Arg::Text, None) => return Err(format!("{name} is required")),
            (Arg::Number { required: false }, None) => {}
            (Arg::Text, Some(v)) => line.push(v.as_str().ok_or_else(|| format!("{name} must be text"))?.to_string()),
            (Arg::Enter, v) => {
                if v.is_some_and(|v| v.as_bool() == Some(true)) {
                    flags.push("--enter".to_string());
                }
            }
            (Arg::Mods, v) => {
                let held: Vec<&str> = v.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
                if !held.is_empty() {
                    flags.push("--mods".to_string());
                    flags.push(held.join("+"));
                }
            }
        }
    }
    line.extend(flags);
    Ok(line)
}

/// One tool call: the relay's reply as text, and the screen (or the zoomed region) as an image.
fn call(iso_dir: &Path, zoom: bool, params: &Value) -> Result<Value, String> {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let tool = tools(zoom).find(|t| t.name == name).ok_or_else(|| format!("no tool named {name:?}"))?;
    let given = params.get("arguments").cloned().unwrap_or(json!({}));
    let action = parse_action(tool.action, &command_line(tool, &given)?)?;
    let mut reply = relay_request(&iso_dir.join(RELAY_DIR), tool.action, action)?;
    if reply.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(reply.get("error").and_then(Value::as_str).map_or_else(|| reply.to_string(), str::to_string));
    }
    // The relay names the file it wrote for the shell command; here the image itself follows.
    let shown = if tool.action == "zoom" { "zoom" } else { "screen" };
    let file = reply.as_object_mut().and_then(|o| o.remove(shown));
    let file = file.as_ref().and_then(Value::as_str).ok_or("the surface driver sent no image")?;
    let png = fs::read(iso_dir.join(file)).map_err(|e| format!("could not read {file}: {e}"))?;
    // An agent CLI that is handed a damaged image can lose every later one too, so a damaged
    // image is reported as a failed look rather than passed on.
    if !is_whole_png(&png) {
        return Err(format!("the image of the {shown} arrived damaged; look again"));
    }
    Ok(json!({
        "content": [
            { "type": "text", "text": reply.to_string() },
            { "type": "image", "mimeType": "image/png", "data": base64::engine::general_purpose::STANDARD.encode(png) },
        ],
    }))
}

/// A PNG is whole when it starts with the PNG signature and ends with its closing IEND chunk.
fn is_whole_png(bytes: &[u8]) -> bool {
    const END: &[u8] = &[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82];
    bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.ends_with(END)
}

fn answer(iso_dir: &Path, zoom: bool, method: &str, params: &Value) -> Result<Value, (i64, String)> {
    match method {
        "initialize" => Ok(json!({
            "protocolVersion": params.get("protocolVersion").cloned().unwrap_or(json!("2025-06-18")),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION") },
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools(zoom).map(describe).collect::<Vec<_>>() })),
        // A failed action is a result the actor reads and reacts to, not a protocol error.
        "tools/call" => Ok(call(iso_dir, zoom, params)
            .unwrap_or_else(|e| json!({ "isError": true, "content": [{ "type": "text", "text": e }] }))),
        other => Err((-32601, format!("method {other:?} is not supported"))),
    }
}

/// Serves the tools until the agent CLI closes stdin.
pub fn serve(iso_dir: &Path, zoom: bool) -> io::Result<()> {
    let mut out = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            writeln!(out, "{}", json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "not JSON" } }))?;
            out.flush()?;
            continue;
        };
        // Notifications carry no id and get no answer.
        let Some(id) = message.get("id").filter(|id| !id.is_null()) else { continue };
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let params = message.get("params").cloned().unwrap_or(json!({}));
        let reply = match answer(iso_dir, zoom, method, &params) {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }),
        };
        writeln!(out, "{reply}")?;
        out.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> &'static Tool {
        TOOLS.iter().find(|t| t.name == name).unwrap()
    }

    #[test]
    fn tool_arguments_parse_like_the_wm_act_command_line() {
        let line = command_line(tool("double_click"), &json!({ "x": 10, "y": 20.5, "mods": ["ctrl", "shift"] })).unwrap();
        assert_eq!(line, ["10", "20.5", "--mods", "ctrl+shift"]);
        let action = parse_action("double-click", &line).unwrap();
        assert_eq!(action["op"], "click");
        assert_eq!(action["count"], 2);
        assert_eq!(action["modifiers"], json!(["ctrl", "shift"]));

        let line = command_line(tool("type"), &json!({ "text": "ls -la ~", "enter": true })).unwrap();
        let action = parse_action("type", &line).unwrap();
        assert_eq!(action["text"], "ls -la ~");
        assert_eq!(action["submit"], true);

        assert!(parse_action("scroll", &command_line(tool("scroll"), &json!({ "x": 1, "y": 2, "dy": 3 })).unwrap()).is_ok());
        assert!(parse_action("wait", &command_line(tool("wait"), &json!({})).unwrap()).is_ok());
    }

    #[test]
    fn a_missing_or_mistyped_argument_is_named() {
        assert_eq!(command_line(tool("click"), &json!({ "x": 1 })).unwrap_err(), "y is required");
        assert_eq!(command_line(tool("click"), &json!({ "x": "1", "y": 2 })).unwrap_err(), "x must be a number");
        assert_eq!(command_line(tool("key"), &json!({})).unwrap_err(), "key is required");
    }

    #[test]
    fn a_png_cut_short_is_not_whole() {
        // The smallest PNG: a 1x1 transparent pixel.
        let png = base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==")
            .unwrap();
        assert!(is_whole_png(&png));
        assert!(!is_whole_png(&png[..png.len() - 21]));
        assert!(!is_whole_png(b"not an image"));
    }

    #[test]
    fn zoom_is_listed_only_when_the_trial_allows_it() {
        assert!(tools(true).any(|t| t.name == "zoom"));
        assert!(!tools(false).any(|t| t.name == "zoom"));
        assert_eq!(tools(false).count(), TOOLS.len() - 1);
    }
}
