//! Zero-dependency synchronous HTTP/1.1 loopback client and Unix-socket JSON-line RPC client
//! for talking to `agent-wm`.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    os::unix::net::UnixStream,
    path::Path,
    time::Duration,
};

use serde_json::Value;

pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

fn parse_url_host_port_path(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("Unsupported URL scheme (expected http://): {url}"))?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h.to_string(),
            p.parse::<u16>()
                .map_err(|_| format!("Invalid port in URL: {url}"))?,
        ),
        None => (authority.to_string(), 80),
    };
    Ok((host, port, path.to_string()))
}

fn decode_chunked(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = data.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_str = std::str::from_utf8(&data[..pos]).unwrap_or("").trim();
        let size_hex = size_str.split(';').next().unwrap_or("");
        let Ok(chunk_len) = usize::from_str_radix(size_hex, 16) else {
            break;
        };
        data = &data[pos + 2..];
        if chunk_len == 0 || data.len() < chunk_len {
            break;
        }
        out.extend_from_slice(&data[..chunk_len]);
        data = &data[chunk_len..];
        if data.starts_with(b"\r\n") {
            data = &data[2..];
        }
    }
    out
}

pub fn http_request(
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    content_type: Option<&str>,
    bearer: Option<&str>,
    timeout_ms: u64,
) -> Result<HttpResponse, String> {
    let (host, port, path) = parse_url_host_port_path(url)?;
    let timeout = Duration::from_millis(timeout_ms.max(100));
    let addr: SocketAddr = format!("{}:{port}", if host == "localhost" { "127.0.0.1" } else { &host })
        .parse()
        .map_err(|e| format!("{url}: invalid address: {e}"))?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("{url}: connect failed: {e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let payload = body.unwrap_or(&[]);
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n"
    );
    if let Some(ct) = content_type {
        req.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    if let Some(token) = bearer {
        req.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if !payload.is_empty() || method == "POST" {
        req.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("{url}: write failed: {e}"))?;
    if !payload.is_empty() {
        stream
            .write_all(payload)
            .map_err(|e| format!("{url}: write body failed: {e}"))?;
    }
    let _ = stream.flush();

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("{url}: read failed: {e}"))?;
    let Some(hdr_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(format!("{url}: malformed HTTP response"));
    };
    let hdr_text = String::from_utf8_lossy(&raw[..hdr_end]);
    let mut lines = hdr_text.lines();
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("{url}: invalid HTTP status line: {status_line}"))?;
    let mut chunked = false;
    let mut content_len: Option<usize> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vl = v.trim().to_ascii_lowercase();
            if kl == "transfer-encoding" && vl.contains("chunked") {
                chunked = true;
            } else if kl == "content-length" {
                content_len = v.trim().parse().ok();
            }
        }
    }
    let body_slice = &raw[hdr_end + 4..];
    let body_bytes = if chunked {
        decode_chunked(body_slice)
    } else if let Some(n) = content_len {
        body_slice[..body_slice.len().min(n)].to_vec()
    } else {
        body_slice.to_vec()
    };
    Ok(HttpResponse {
        status,
        body: body_bytes,
    })
}

pub fn http_get_json(url: &str, timeout_ms: u64) -> Result<Value, String> {
    http_get_json_auth(url, None, timeout_ms)
}

pub fn http_get_json_auth(url: &str, bearer: Option<&str>, timeout_ms: u64) -> Result<Value, String> {
    let resp = http_request("GET", url, None, None, bearer, timeout_ms)?;
    if !(200..300).contains(&resp.status) {
        return Err(format!(
            "{url}: HTTP {}: {}",
            resp.status,
            String::from_utf8_lossy(&resp.body)
        ));
    }
    serde_json::from_slice(&resp.body).map_err(|e| format!("{url}: invalid JSON: {e}"))
}

pub fn http_get_bytes(url: &str, timeout_ms: u64) -> Result<Vec<u8>, String> {
    http_get_bytes_auth(url, None, timeout_ms)
}

pub fn http_get_bytes_auth(url: &str, bearer: Option<&str>, timeout_ms: u64) -> Result<Vec<u8>, String> {
    let resp = http_request("GET", url, None, None, bearer, timeout_ms)?;
    if !(200..300).contains(&resp.status) {
        return Err(format!(
            "{url}: HTTP {}: {}",
            resp.status,
            String::from_utf8_lossy(&resp.body)
        ));
    }
    Ok(resp.body)
}

pub fn http_post_json(url: &str, payload: &Value, timeout_ms: u64) -> Result<Value, String> {
    http_post_json_auth(url, payload, None, timeout_ms)
}

pub fn http_post_json_auth(
    url: &str,
    payload: &Value,
    bearer: Option<&str>,
    timeout_ms: u64,
) -> Result<Value, String> {
    let bytes = serde_json::to_vec(payload).map_err(|e| format!("JSON encode error: {e}"))?;
    let resp = http_request("POST", url, Some(&bytes), Some("application/json"), bearer, timeout_ms)?;
    let parsed: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
    if !(200..300).contains(&resp.status) {
        let msg = parsed
            .get("error")
            .and_then(|v| v.as_str())
            .map(String::from)
            .unwrap_or_else(|| String::from_utf8_lossy(&resp.body).into_owned());
        return Err(format!("{url}: HTTP {}: {msg}", resp.status));
    }
    Ok(parsed)
}

/// Send one newline-delimited JSON RPC frame over a Unix domain socket and read the matching reply.
pub fn send_wm_rpc(socket_path: &Path, mut payload: Value, timeout_ms: u64) -> Result<Value, String> {
    let id = match payload.get("id").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => {
            let gen = format!("rpc-{}-{}", std::process::id(), crate::now_ms());
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("id".into(), Value::String(gen.clone()));
            }
            gen
        }
    };
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|e| format!("agent-wm socket {}: {e}", socket_path.display()))?;
    let timeout = Duration::from_millis(timeout_ms.max(100));
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let mut line = serde_json::to_string(&payload).map_err(|e| format!("JSON encode: {e}"))?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .map_err(|e| format!("agent-wm socket write failed: {e}"))?;
    let _ = stream.flush();

    let mut reader = BufReader::new(stream);
    let mut reply_line = String::new();
    let n = reader
        .read_line(&mut reply_line)
        .map_err(|e| format!("agent-wm RPC timed out or failed: {e}"))?;
    if n == 0 {
        return Err("agent-wm closed the socket before replying".into());
    }
    let reply: Value = serde_json::from_str(reply_line.trim())
        .map_err(|e| format!("Invalid agent-wm JSON reply: {e}"))?;
    if reply.get("id").and_then(|v| v.as_str()) != Some(id.as_str()) {
        return Err("Unexpected agent-wm response id".into());
    }
    if reply.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let msg = reply
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("agent-wm RPC failed");
        return Err(msg.to_string());
    }
    Ok(reply)
}
