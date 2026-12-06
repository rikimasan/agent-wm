use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{IpAddr, TcpListener, TcpStream},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::Duration,
};

use serde::Serialize;
use serde_json::Value;

use crate::{
    layers::{Content, Layer, LayerList},
    layout::{LayoutMode, Rect, ToolbarItem},
    rpc::{self, Actor},
    state::WindowInfo,
    stream,
};

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Scene {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) frame_seq: u64,
    pub(crate) layout: LayoutMode,
    pub(crate) windows: Vec<WindowInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) toolbar: Vec<ToolbarItem>,
    pub(crate) cursor: Option<Cursor>,
    pub(crate) last_actor: Option<String>,
    pub(crate) last_click: Option<Click>,
    /// The screen, back to front. Whoever shows it places these and draws nothing else.
    pub(crate) layers: Vec<SceneLayer>,
}

/// One layer as a viewer is told of it: a texture it has been sent (`texture` and `rev`) or a
/// plain colour, where it goes (`dst`) and what it may cover (`clip`), both `[x, y, width, height]`.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SceneLayer {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) texture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) rev: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) color: Option<[u8; 4]>,
    pub(crate) dst: [i32; 4],
    pub(crate) clip: [i32; 4],
}

impl From<&Layer> for SceneLayer {
    fn from(layer: &Layer) -> Self {
        let rect = |r: Rect| [r.x, r.y, r.width, r.height];
        // Ids and revisions use all 64 bits, more than a JSON number keeps exactly.
        let (texture, rev, color) = match &layer.content {
            Content::Texture { id, texture } => (Some(id.to_string()), Some(texture.rev.to_string()), None),
            Content::Fill(color) => (None, None, Some(*color)),
        };
        Self { texture, rev, color, dst: rect(layer.dst), clip: rect(layer.clip) }
    }
}

#[derive(Clone, Copy, Serialize)]
pub(crate) struct Cursor {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) actor: Actor,
}

#[derive(Clone, Copy, Serialize)]
pub(crate) struct Click {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) actor: Actor,
    pub(crate) seq: u64,
}

#[derive(Default)]
pub(crate) struct Snapshot {
    pub(crate) layers: LayerList,
    /// Counts changes to `layers` alone.
    layers_revision: u64,
    pub(crate) scene: Option<Scene>,
    /// Counts every change, the pointer's included.
    pub(crate) revision: u64,
    /// The screen as one image, made when someone asks for it and kept until it changes.
    composed: Option<Composed>,
}

#[derive(Clone)]
struct Composed {
    layers_revision: u64,
    width: u32,
    height: u32,
    rgba: Arc<[u8]>,
    png: Option<Arc<[u8]>>,
}

impl Shared {
    /// The screen as one image. Composing happens here, on the asking thread, and not at all
    /// when nobody asks.
    fn composed(&self, with_png: bool) -> Option<Composed> {
        let (layers, revision) = {
            let snapshot = self.snapshot.lock().unwrap();
            snapshot.scene.as_ref()?;
            match &snapshot.composed {
                Some(known) if known.layers_revision == snapshot.layers_revision && (known.png.is_some() || !with_png) => {
                    return Some(known.clone());
                }
                _ => (snapshot.layers.clone(), snapshot.layers_revision),
            }
        };
        let frame = layers.compose();
        let png = if with_png { Some(Arc::from(frame.png().ok()?)) } else { None };
        let composed = Composed { layers_revision: revision, width: frame.width, height: frame.height, rgba: frame.into_rgba().into(), png };
        let mut snapshot = self.snapshot.lock().unwrap();
        if snapshot.layers_revision == revision {
            snapshot.composed = Some(composed.clone());
        }
        Some(composed)
    }
}

#[derive(Default)]
pub(crate) struct Shared {
    pub(crate) snapshot: Mutex<Snapshot>,
    pub(crate) changed: Condvar,
    /// When set, every HTTP request must carry `Authorization: Bearer <token>`.
    pub(crate) token: Option<String>,
    pub(crate) spans: crate::spanlog::SpanLog,
}

pub(crate) struct Viewer(Arc<Shared>);

impl Viewer {
    pub(crate) fn start(
        host: IpAddr,
        port: u16,
        token: Option<String>,
        spans: crate::spanlog::SpanLog,
        rpc_tx: rpc::Sender,
    ) -> io::Result<Option<Self>> {
        if port == 0 {
            return Ok(None);
        }
        let listener = TcpListener::bind((host, port))?;
        let shared = Arc::new(Shared { token, spans, ..Shared::default() });
        let viewer = Self(shared.clone());
        thread::Builder::new().name("agent-wm-viewer".into()).spawn(move || {
            for stream in listener.incoming() {
                let stream = match stream {
                    Ok(stream) => stream,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                let (shared, tx) = (shared.clone(), rpc_tx.clone());
                let _ = thread::Builder::new().name("agent-wm-http".into()).spawn(move || {
                    let _ = serve(stream, &shared, &tx);
                });
            }
        })?;
        Ok(Some(viewer))
    }

    fn update(&self, update: impl FnOnce(&mut Snapshot)) {
        let mut snapshot = self.0.snapshot.lock().unwrap();
        update(&mut snapshot);
        snapshot.revision += 1;
        self.0.changed.notify_all();
    }

    pub(crate) fn publish(&self, layers: LayerList, scene: Scene) {
        self.update(|snapshot| {
            snapshot.layers = layers;
            snapshot.layers_revision += 1;
            snapshot.scene = Some(scene);
        });
    }

    pub(crate) fn move_cursor(&self, cursor: Cursor, click: Option<Click>) {
        self.update(|snapshot| {
            if let Some(scene) = &mut snapshot.scene {
                scene.cursor = Some(cursor);
                scene.last_click = click;
            }
        });
    }

    pub(crate) fn set_actor(&self, actor: Actor) {
        self.update(|snapshot| {
            if let Some(scene) = &mut snapshot.scene {
                scene.last_actor = Some(actor.as_str().into());
            }
        });
    }
}

fn serve(mut stream: TcpStream, shared: &Shared, tx: &rpc::Sender) -> io::Result<()> {
    let _ = stream.set_nodelay(true);
    stream.set_read_timeout(Some(Duration::from_secs(120)))?;
    stream.set_write_timeout(Some(Duration::from_secs(4)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    loop {
        let (mut request, mut header) = (String::new(), String::new());
        let (mut length, mut host, mut origin, mut conn_header) =
            (None, String::new(), String::new(), String::new());
        let mut authorization = String::new();
        let mut valid = true;
        let mut headers = (&mut reader).take(16 * 1024);
        match headers.read_line(&mut request) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => {
                return Ok(());
            }
            Err(e) => return Err(e),
        }
        loop {
            header.clear();
            headers.read_line(&mut header)?;
            if header == "\r\n" || header == "\n" || header.is_empty() {
                break;
            }
            let Some((name, value)) = header.split_once(':') else {
                valid = false;
                break;
            };
            match name.to_ascii_lowercase().as_str() {
                "content-length" if length.is_none() => {
                    length = value.trim().parse::<u64>().ok();
                    valid &= length.is_some();
                }
                "content-length" | "transfer-encoding" => valid = false,
                "host" => host = value.trim().into(),
                "origin" => origin = value.trim().into(),
                "connection" => conn_header = value.trim().to_ascii_lowercase(),
                "authorization" => authorization = value.trim().into(),
                _ => {}
            }
        }
        drop(headers);
        let mut words = request.split_whitespace();
        let method = words.next();
        let raw_target = words.next();
        let (path, query) = match raw_target {
            Some(t) => match t.split_once('?') {
                Some((p, q)) => (Some(p), Some(q)),
                None => (Some(t), None),
            },
            None => (None, None),
        };
        let keep_alive = conn_header == "keep-alive";
        if !valid {
            return bad_request(&mut stream, "invalid HTTP headers", false);
        }
        if let Some(token) = &shared.token {
            let presented = authorization.strip_prefix("Bearer ").unwrap_or("");
            if !constant_time_eq(presented.as_bytes(), token.as_bytes()) {
                return respond_json(
                    &mut stream,
                    "401 Unauthorized",
                    &rpc::failure(Value::Null, "missing or wrong bearer token"),
                    false,
                );
            }
        }
        match (method, path) {
            (Some("GET"), Some("/frame.png")) => {
                let max_w: Option<u32> = query.and_then(|q| {
                    q.split('&')
                        .find_map(|kv| kv.strip_prefix("max_w="))
                        .and_then(|v| v.parse::<u32>().ok())
                        .filter(|&w| w >= 160)
                });
                // `crop=x,y,w,h` (frame pixels): that region at full resolution, for a closer look
                // than a downscaled screenshot gives.
                let crop: Option<[u32; 4]> = query
                    .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("crop=")))
                    .and_then(|v| {
                        let n: Vec<u32> = v.split(',').filter_map(|x| x.parse().ok()).collect();
                        (n.len() == 4 && n[2] > 0 && n[3] > 0).then(|| [n[0], n[1], n[2], n[3]])
                    });
                let png: Arc<[u8]> = match shared.composed(true) {
                    None => Arc::from(Vec::new()),
                    Some(s) => {
                        let whole = s.png.clone().unwrap_or_else(|| Arc::from(Vec::new()));
                        if let Some([cx, cy, cw, ch]) = crop {
                            let (x0, y0) = (cx.min(s.width - 1), cy.min(s.height - 1));
                            let (w, h) = (cw.min(s.width - x0), ch.min(s.height - y0));
                            let mut rgba = Vec::with_capacity((w * h * 4) as usize);
                            for row in y0..y0 + h {
                                let start = ((row * s.width + x0) * 4) as usize;
                                rgba.extend_from_slice(&s.rgba[start..start + (w * 4) as usize]);
                            }
                            crate::render::Frame { width: w, height: h, rgba }.png().map(Arc::from).unwrap_or(whole)
                        } else if let Some(mw) = max_w.filter(|&mw| s.width > mw) {
                            let out_h = ((u64::from(s.height) * u64::from(mw) + u64::from(s.width) / 2) / u64::from(s.width)).max(1) as u32;
                            let mut scaled = crate::render::Frame::new(mw, out_h);
                            scaled.blit_rgba_scaled(&s.rgba, s.width, s.height, Rect { x: 0, y: 0, width: mw as i32, height: out_h as i32 });
                            scaled.png().map(Arc::from).unwrap_or(whole)
                        } else {
                            whole
                        }
                    }
                };
                if png.is_empty() {
                    respond(&mut stream, "503 Service Unavailable", "text/plain", b"Waiting for first frame", keep_alive)?;
                } else {
                    respond(&mut stream, "200 OK", "image/png", &png, keep_alive)?;
                }
            }
            (Some("GET"), Some("/frame.rgba")) => {
                let rev = shared.snapshot.lock().unwrap().revision;
                let (rgba, w, h) = shared.composed(false).map_or((Arc::from(Vec::new()), 0, 0), |c| (c.rgba, c.width, c.height));
                if rgba.is_empty() || w == 0 || h == 0 {
                    respond(&mut stream, "503 Service Unavailable", "text/plain", b"Waiting for first frame", keep_alive)?;
                } else {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nX-Width: {}\r\nX-Height: {}\r\nX-Revision: {}\r\nCache-Control: no-store\r\nConnection: {}\r\n\r\n",
                        rgba.len(),
                        w,
                        h,
                        rev,
                        if keep_alive { "keep-alive" } else { "close" }
                    )?;
                    stream.write_all(&rgba)?;
                }
            }
            (Some("GET"), Some("/state.json")) => {
                let scene = shared.snapshot.lock().unwrap().scene.clone();
                respond_json(&mut stream, "200 OK", &scene, keep_alive)?;
            }
            (Some("GET"), Some("/spans")) => {
                let after = query
                    .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("after=")))
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
                respond_json(&mut stream, "200 OK", &shared.spans.after(after), keep_alive)?;
            }
            (Some("GET"), Some("/stream")) => return stream::serve_stream(&mut stream, shared),
            (Some("GET"), Some(p)) if p.starts_with("/surfaces/") && p.ends_with(".rgba") => {
                let id_str = &p["/surfaces/".len()..p.len() - ".rgba".len()];
                let Some(id) = id_str.parse::<u64>().ok() else {
                    respond(&mut stream, "400 Bad Request", "text/plain", b"Invalid surface id", keep_alive)?;
                    if !keep_alive { return Ok(()); }
                    continue;
                };
                let surface = shared.snapshot.lock().unwrap().layers.textures().find(|(texture, _)| *texture == id).map(|(_, texture)| texture.clone());
                if let Some(tex) = surface {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nX-Width: {}\r\nX-Height: {}\r\nX-Surface-Rev: {}\r\nCache-Control: no-store\r\nConnection: {}\r\n\r\n",
                        tex.rgba.len(),
                        tex.width,
                        tex.height,
                        tex.rev,
                        if keep_alive { "keep-alive" } else { "close" }
                    )?;
                    stream.write_all(&tex.rgba)?;
                } else {
                    respond(&mut stream, "404 Not Found", "text/plain", b"Surface not found", keep_alive)?;
                }
            }
            (Some("POST"), Some("/v1/traces")) => {
                let Some(length) = length.filter(|length| *length <= rpc::MAX_REQUEST_BYTES * 4) else {
                    return bad_request(&mut stream, "expected an OTLP JSON body of at most 4 MB", false);
                };
                let mut body = vec![0; length as usize];
                if reader.read_exact(&mut body).is_err() {
                    return bad_request(&mut stream, "incomplete request body", false);
                }
                let spans = harness_core::spans::parse_otlp_json(&body);
                let accepted = spans.len();
                for span in spans {
                    shared.spans.push(span);
                }
                respond_json(
                    &mut stream,
                    "200 OK",
                    &serde_json::json!({ "partialSuccess": {}, "acceptedSpans": accepted }),
                    keep_alive,
                )?;
            }
            (Some("POST"), Some("/act")) => {
                if !origin.is_empty()
                    && !origin
                        .strip_prefix("http://")
                        .or_else(|| origin.strip_prefix("https://"))
                        .is_some_and(|origin| origin.eq_ignore_ascii_case(&host))
                {
                    return bad_request(&mut stream, "origin does not match the viewer", false);
                }
                let Some(length) = length.filter(|length| *length <= rpc::MAX_REQUEST_BYTES) else {
                    return bad_request(&mut stream, "expected a JSON body of at most 1 MB", false);
                };
                let mut body = vec![0; length as usize];
                if reader.read_exact(&mut body).is_err() {
                    return bad_request(&mut stream, "incomplete request body", false);
                }
                let request = match rpc::parse_request(&body, true) {
                    Ok(request) => request,
                    Err(value) => {
                        respond_json(&mut stream, "400 Bad Request", &value, keep_alive)?;
                        if !keep_alive { return Ok(()); }
                        continue;
                    }
                };
                let (reply, shutdown) = rpc::dispatch(request, tx);
                respond_json(&mut stream, "200 OK", &reply, keep_alive && !shutdown)?;
                if shutdown {
                    let _ = tx.send(rpc::Event::ShutdownDelivered);
                    return Ok(());
                }
            }
            (Some("GET" | "POST"), _) => {
                respond(&mut stream, "404 Not Found", "text/plain", b"Not found", keep_alive)?;
            }
            _ => {
                respond(&mut stream, "405 Method Not Allowed", "text/plain", b"Method not allowed", false)?;
                return Ok(());
            }
        }
        if !keep_alive {
            return Ok(());
        }
    }
}

/// Compares without stopping at the first differing byte, so response timing doesn't reveal
/// how much of a guessed token was right.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn bad_request(stream: &mut TcpStream, message: &str, keep_alive: bool) -> io::Result<()> {
    respond_json(stream, "400 Bad Request", &rpc::failure(Value::Null, message), keep_alive)
}

fn respond_json(
    stream: &mut TcpStream,
    status: &str,
    value: &impl Serialize,
    keep_alive: bool,
) -> io::Result<()> {
    respond(stream, status, "application/json", &serde_json::to_vec(value)?, keep_alive)
}

fn respond(
    stream: &mut TcpStream,
    status: &str,
    mime: &str,
    body: &[u8],
    keep_alive: bool,
) -> io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: {conn}\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use serde_json::json;
    use smithay::reexports::calloop::{channel, EventLoop};

    fn post(tx: rpc::Sender, body: &[u8]) -> (String, Value) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let handler = thread::spawn(move || {
            serve(listener.accept().unwrap().0, &Shared::default(), &tx).unwrap();
        });
        write!(client, "POST /act HTTP/1.1\r\nContent-Length: {}\r\n\r\n", body.len()).unwrap();
        client.write_all(body).unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        handler.join().unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(head.contains("Content-Type: application/json"));
        (head.lines().next().unwrap().into(), serde_json::from_str(body).unwrap())
    }

    /// Sends `GET /state.json` with an optional Authorization header to a token-protected
    /// handler and returns the status line.
    fn get_state_with(auth: Option<&str>) -> String {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let (tx, _rx) = channel::channel();
        let handler = thread::spawn(move || {
            let shared = Shared { token: Some("s3cret".into()), ..Shared::default() };
            serve(listener.accept().unwrap().0, &shared, &tx).unwrap();
        });
        let auth = auth.map(|a| format!("Authorization: {a}\r\n")).unwrap_or_default();
        write!(client, "GET /state.json HTTP/1.1\r\n{auth}\r\n").unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        handler.join().unwrap();
        response.lines().next().unwrap().to_string()
    }

    #[test]
    fn token_protected_endpoints_reject_missing_or_wrong_tokens() {
        assert!(get_state_with(None).contains("401"));
        assert!(get_state_with(Some("Bearer wrong!")).contains("401"));
        assert!(get_state_with(Some("s3cret")).contains("401"), "scheme is required");
        assert!(get_state_with(Some("Bearer s3cret")).contains("200"));
        assert!(constant_time_eq(b"abc", b"abc") && !constant_time_eq(b"abc", b"abd") && !constant_time_eq(b"ab", b"abc"));
    }

    #[test]
    fn post_act_dispatches_layout_with_http_defaults() {
        let (tx, rx) = channel::channel();
        let mut event_loop = EventLoop::<bool>::try_new().unwrap();
        event_loop
            .handle()
            .insert_source(rx, |event, _, handled| {
                let channel::Event::Msg(rpc::Event::Request(request, reply)) = event else { return };
                assert_eq!(request.id, "http");
                assert_eq!(request.actor, Actor::Human);
                let rpc::Operation::Layout { mode } = request.op else { panic!("expected layout") };
                reply.send(rpc::Reply::Value(rpc::success(request.id, json!({ "layout": mode })))).unwrap();
                *handled = true;
            })
            .unwrap();
        let http = tx.clone();
        let client = thread::spawn(move || post(http, br#"{"op":"layout","mode":"stack"}"#));
        let mut handled = false;
        event_loop.dispatch(Duration::from_secs(2), &mut handled).unwrap();
        assert!(handled);
        assert_eq!(client.join().unwrap(), ("HTTP/1.1 200 OK".into(), json!({"id":"http","ok":true,"layout":"stack"})));
        let (status, reply) = post(tx, br#"{"id":2,"op":"layout","mode":"grid"}"#);
        assert_eq!(status, "HTTP/1.1 400 Bad Request");
        assert_eq!(reply["id"], 2);
    }
}
