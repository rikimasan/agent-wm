use std::{
    collections::BTreeMap,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::mpsc::{self, SyncSender},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use smithay::reexports::calloop::{
    channel, generic::Generic, Interest, LoopHandle, Mode, PostAction,
};

use crate::{
    input::Button,
    layout::LayoutMode,
    Runtime,
};

pub(crate) const MAX_REQUEST_BYTES: u64 = 1024 * 1024;
pub(crate) const MAX_CLIPBOARD_BYTES: u64 = 4 * 1024 * 1024;
pub(crate) const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Actor {
    Human,
    #[default]
    Agent,
}

impl Actor {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Agent => "agent",
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct Request {
    pub(crate) id: Value,
    pub(crate) actor: Actor,
    #[serde(flatten)]
    pub(crate) op: Operation,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub(crate) enum Operation {
    Status,
    Layout {
        mode: LayoutMode,
    },
    Spawn {
        cmd: Vec<String>,
        cwd: Option<PathBuf>,
        env: Option<BTreeMap<String, String>>,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        agent_id: Option<String>,
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        docked: Option<bool>,
    },
    SetDashboardUrl {
        url: String,
    },
    Capture {
        out_path: Option<PathBuf>,
        window_id: Option<u64>,
        #[serde(default)]
        base64: bool,
    },
    WaitSettle {
        after_seq: Option<u64>,
        #[serde(default)]
        require_change: bool,
        #[serde(default = "quiet_ms")]
        quiet_ms: u64,
        #[serde(default = "timeout_ms")]
        timeout_ms: u64,
    },
    Click {
        x: f64,
        y: f64,
        #[serde(default)]
        window_id: Option<u64>,
        #[serde(default)]
        button: Button,
        #[serde(default = "one")]
        count: u16,
        /// Keys held during the click, e.g. ["ctrl"] for Ctrl+click multi-select.
        #[serde(default)]
        modifiers: Vec<String>,
    },
    Move {
        x: f64,
        y: f64,
        #[serde(default)]
        window_id: Option<u64>,
    },
    /// A button going down and coming back up as two events, as a mouse sends them. `click`
    /// and `drag` are the same two events with nothing or a movement in between.
    PointerDown {
        x: f64,
        y: f64,
        #[serde(default)]
        button: Button,
    },
    PointerUp {
        x: f64,
        y: f64,
        #[serde(default)]
        button: Button,
    },
    Drag {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        #[serde(default)]
        window_id: Option<u64>,
        #[serde(default = "drag_steps")]
        steps: u16,
        #[serde(default)]
        button: Button,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    Scroll {
        x: f64,
        y: f64,
        #[serde(default)]
        window_id: Option<u64>,
        #[serde(default)]
        dx: f64,
        #[serde(default)]
        dy: f64,
    },
    Type {
        text: String,
    },
    Key {
        key: String,
    },
    RawKey {
        code: u32,
        pressed: bool,
    },
    Focus {
        window_id: u64,
    },
    Resize {
        window_id: u64,
        width: u32,
        height: u32,
    },
    SetWindowMeta {
        window_id: u64,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        agent_id: Option<String>,
        #[serde(default)]
        status: Option<String>,
    },
    Close {
        window_id: u64,
    },
    ClipboardGet,
    ClipboardSet {
        text: String,
    },
    Shutdown,
}

fn quiet_ms() -> u64 {
    180
}
fn timeout_ms() -> u64 {
    4000
}
fn one() -> u16 {
    1
}
fn drag_steps() -> u16 {
    12
}

pub(crate) enum Reply {
    Value(Value),
    Clipboard { stream: UnixStream, latin1: bool },
    Shutdown,
}

pub(crate) type ReplySender = SyncSender<Reply>;

pub(crate) type Sender = channel::Sender<Event>;

pub(crate) enum Event {
    Request(Request, ReplySender),
    ShutdownDelivered,
}

pub(crate) fn success(id: Value, mut payload: Value) -> Value {
    let fields = payload
        .as_object_mut()
        .expect("RPC payload must be an object");
    fields.insert("id".into(), id);
    fields.insert("ok".into(), Value::Bool(true));
    payload
}

pub(crate) fn failure(id: Value, error: impl ToString) -> Value {
    json!({ "id": id, "ok": false, "error": error.to_string() })
}

pub(crate) fn parse_request(line: &[u8], http: bool) -> Result<Request, Value> {
    let mut value: Value =
        serde_json::from_slice(line).map_err(|error| failure(Value::Null, error))?;
    if let Some(fields) = value.as_object_mut() {
        if http {
            fields.entry("id").or_insert_with(|| json!("http"));
        }
        fields
            .entry("actor")
            .or_insert_with(|| json!(if http { Actor::Human } else { Actor::Agent }));
    }
    let id = value.get("id").cloned().unwrap_or(Value::Null);
    serde_json::from_value(value).map_err(|error| failure(id, error))
}

fn write_reply(stream: &mut UnixStream, value: &Value) -> io::Result<()> {
    serde_json::to_writer(&mut *stream, value)?;
    stream.write_all(b"\n")
}

fn read_clipboard(mut stream: UnixStream, latin1: bool) -> io::Result<String> {
    let deadline = Instant::now() + CLIPBOARD_TIMEOUT;
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "clipboard offer timed out",
            ));
        }
        stream.set_read_timeout(Some(remaining))?;
        let len = match stream.read(&mut chunk) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "clipboard offer timed out",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if len == 0 {
            break;
        }
        if bytes.len() as u64 + len as u64 > MAX_CLIPBOARD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "clipboard offer is too large",
            ));
        }
        bytes.extend_from_slice(&chunk[..len]);
    }
    if latin1 {
        Ok(bytes.into_iter().map(char::from).collect())
    } else {
        String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }
}

pub(crate) fn dispatch(request: Request, tx: &Sender) -> (Value, bool) {
    let id = request.id.clone();
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    if tx.send(Event::Request(request, reply_tx)).is_err() {
        return (failure(id, "compositor is shutting down"), false);
    }
    let value = match reply_rx.recv() {
        Ok(Reply::Value(value)) => value,
        Ok(Reply::Clipboard { stream, latin1 }) => match read_clipboard(stream, latin1) {
            Ok(text) => success(id, json!({ "text": text })),
            Err(error) => failure(id, error),
        },
        Ok(Reply::Shutdown) => return (success(id, json!({})), true),
        Err(_) => failure(id, "compositor is shutting down"),
    };
    (value, false)
}

fn serve(mut stream: UnixStream, tx: Sender) -> io::Result<()> {
    stream.set_write_timeout(Some(Duration::from_secs(4)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = Vec::new();
    loop {
        line.clear();
        if (&mut reader)
            .take(MAX_REQUEST_BYTES + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        if line.len() as u64 > MAX_REQUEST_BYTES {
            return write_reply(
                &mut stream,
                &failure(Value::Null, "request line is too large"),
            );
        }
        let request = match parse_request(&line, false) {
            Ok(request) => request,
            Err(response) => {
                write_reply(&mut stream, &response)?;
                continue;
            }
        };
        let (value, shutdown) = dispatch(request, &tx);
        let result = write_reply(&mut stream, &value);
        if shutdown {
            let _ = tx.send(Event::ShutdownDelivered);
            return result;
        }
        result?;
    }
}

pub(crate) fn register(
    handle: &LoopHandle<'_, Runtime>,
    listener: UnixListener,
) -> crate::Result<Sender> {
    let (tx, rx) = channel::channel();
    handle.insert_source(rx, |event, _, runtime| {
        if let channel::Event::Msg(event) = event {
            match event {
                Event::Request(request, response) => runtime.state.request(request, response),
                Event::ShutdownDelivered => runtime.state.shutdown_delivered(),
            }
        }
    })?;
    let unix_tx = tx.clone();
    handle.insert_source(
        Generic::new(listener, Interest::READ, Mode::Level),
        move |_, listener, _| {
            while let Some(stream) = accept(listener)? {
                let tx = unix_tx.clone();
                std::thread::Builder::new()
                    .name("agent-wm-rpc".into())
                    .spawn(move || {
                        let _ = serve(stream, tx);
                    })?;
            }
            Ok(PostAction::Continue)
        },
    )?;
    Ok(tx)
}

fn accept(listener: &UnixListener) -> io::Result<Option<UnixStream>> {
    loop {
        match listener.accept() {
            Ok((stream, _)) => return Ok(Some(stream)),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

pub(crate) struct ControlSocket {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl ControlSocket {
    pub(crate) fn bind(path: &Path) -> io::Result<(Self, UnixListener)> {
        let listener = match UnixListener::bind(path) {
            Ok(listener) => listener,
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                let old = fs::symlink_metadata(path)?;
                if !old.file_type().is_socket() {
                    return Err(error);
                }
                match UnixStream::connect(path) {
                    Err(probe) if probe.kind() == io::ErrorKind::ConnectionRefused => {}
                    _ => return Err(error),
                }
                let current = fs::symlink_metadata(path)?;
                if (current.dev(), current.ino()) != (old.dev(), old.ino()) {
                    return Err(error);
                }
                fs::remove_file(path)?;
                UnixListener::bind(path)?
            }
            Err(error) => return Err(error),
        };
        let metadata = fs::symlink_metadata(path)?;
        let socket = Self {
            path: path.to_owned(),
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok((socket, listener))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ControlSocket {
    fn drop(&mut self) {
        if let Ok(metadata) = fs::symlink_metadata(&self.path) {
            if (metadata.dev(), metadata.ino()) == (self.device, self.inode) {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &[u8]) -> Result<Request, Value> {
        parse_request(line, false)
    }

    #[test]
    fn parses_layout_and_actor_defaults_and_overrides() {
        let wire = br#"{"id":9,"op":"layout","mode":"stack","actor":"human"}"#;
        let request = parse(wire).unwrap();
        assert_eq!(request.actor, Actor::Human);
        assert!(matches!(
            request.op,
            Operation::Layout {
                mode: LayoutMode::Stack
            }
        ));
        assert_eq!(
            parse(br#"{"id":9,"op":"status"}"#).unwrap().actor,
            Actor::Agent
        );
        assert!(parse(br#"{"id":9,"op":"layout","mode":"grid"}"#).is_err());
        assert!(parse(br#"{"id":9,"op":"status","actor":"bot"}"#).is_err());
    }

    #[test]
    fn parses_camel_case_options_and_defaults() {
        let request = parse(br#"{"id":"abc","op":"wait_settle","afterSeq":12}"#).unwrap();
        assert_eq!(request.id, "abc");
        assert!(matches!(
            request.op,
            Operation::WaitSettle {
                after_seq: Some(12),
                require_change: false,
                quiet_ms: 180,
                timeout_ms: 4000,
            }
        ));
        let request =
            parse(br#"{"id":9,"op":"capture","outPath":"shot.png","windowId":6,"base64":true}"#)
                .unwrap();
        assert!(matches!(request.op, Operation::Capture {
            out_path: Some(path), window_id: Some(6), base64: true,
        } if path == Path::new("shot.png")));
    }

    #[test]
    fn removed_graph_ops_are_rejected_not_ignored() {
        for line in [
            &br#"{"id":1,"op":"move_node","windowId":1,"x":0,"y":0}"#[..],
            &br#"{"id":1,"op":"set_camera","x":0,"y":0,"zoom":1}"#[..],
            &br#"{"id":1,"op":"fit_graph"}"#[..],
            &br#"{"id":1,"op":"sync_agents","agents":[]}"#[..],
            &br#"{"id":1,"op":"move_agent","agentId":"a","x":0,"y":0}"#[..],
            &br#"{"id":1,"op":"set_node","windowId":1}"#[..],
            &br#"{"id":1,"op":"layout","mode":"graph"}"#[..],
        ] {
            assert!(parse(line).is_err(), "{}", String::from_utf8_lossy(line));
        }
        assert!(parse(br#"{"id":1,"op":"set_window_meta","windowId":1,"label":"x"}"#).is_ok());
    }

    #[test]
    fn preserves_id_in_request_errors() {
        for line in [
            &br#"{"id":3,"op":"move","x":2}"#[..],
            &br#"{"id":3,"op":"invalid"}"#[..],
            &br#"{"id":3,"op":"click","x":0,"y":0,"button":"unknown"}"#[..],
        ] {
            assert_eq!(parse(line).err().unwrap()["id"], 3);
        }
        assert_eq!(parse(b"{oops").err().unwrap()["id"], Value::Null);
        assert!(parse(br#"{"op":"status"}"#).is_err());
    }
}
