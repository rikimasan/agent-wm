//! Native Linux Wayland viewport client (`agent-wm-view`) for `agent-wm`.
//!
//! Connects to an `agent-wm` HTTP/stream endpoint (`--host`, `--port`, `--title`),
//! renders the live composited workspace into a native Wayland `xdg_toplevel` window,
//! and forwards pointer (click/drag/scroll) and lossless raw Linux evdev keyboard events
//! back to `POST /act`.
//!
//! Enables both native Linux desktop usage AND true recursive harness-in-harness testing
//! (`agent-harness open --isolated` running inside an outer `agent-wm` compositor).

use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    net::TcpStream,
    os::fd::{AsFd, AsRawFd},
    path::PathBuf,
    process,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::Duration,
};

use serde_json::{json, Value};
use wayland_client::{
    protocol::{
        wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface,
    },
    Connection, Dispatch, QueueHandle, WEnum,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const MSG_SCENE_JSON: u8 = 1;

#[derive(Default)]
struct RemoteFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

struct SharedFrame {
    frame: Mutex<RemoteFrame>,
    revision: AtomicU64,
    closed: AtomicBool,
}

/// `Authorization` header line for agent-wm, from `AGENT_WM_TOKEN` (set by agent-harness when
/// it launches the viewer).
fn auth_header() -> String {
    env::var("AGENT_WM_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default()
}

fn fetch_frame_rgba(host: &str, port: u16) -> Option<(u32, u32, Vec<u8>)> {
    let mut stream = TcpStream::connect((host, port)).ok()?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let req = format!("GET /frame.rgba HTTP/1.1\r\nHost: {host}:{port}\r\n{}Connection: close\r\n\r\n", auth_header());
    stream.write_all(req.as_bytes()).ok()?;
    let mut raw = Vec::with_capacity(4 * 1024 * 1024);
    stream.read_to_end(&mut raw).ok()?;
    let hdr_end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let hdr = String::from_utf8_lossy(&raw[..hdr_end]);
    let status: u16 = hdr.lines().next()?.split_whitespace().nth(1)?.parse().ok()?;
    if status != 200 {
        return None;
    }
    let mut w = 0u32;
    let mut h = 0u32;
    for line in hdr.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            match k.trim().to_ascii_lowercase().as_str() {
                "x-width" => w = v.trim().parse().unwrap_or(0),
                "x-height" => h = v.trim().parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    let body = raw[hdr_end + 4..].to_vec();
    if w == 0 || h == 0 || body.len() < (w as usize) * (h as usize) * 4 {
        return None;
    }
    Some((w, h, body))
}

fn post_act(host: &str, port: u16, payload: &Value) {
    let Ok(mut stream) = TcpStream::connect((host, port)) else {
        return;
    };
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let body = serde_json::to_vec(payload).unwrap_or_default();
    let req = format!(
        "POST /act HTTP/1.1\r\nHost: {host}:{port}\r\n{}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        auth_header(),
        body.len()
    );
    if stream.write_all(req.as_bytes()).is_ok() && stream.write_all(&body).is_ok() {
        let mut sink = [0u8; 512];
        let _ = stream.read(&mut sink);
    }
}

fn start_stream_thread(host: String, port: u16, shared: Arc<SharedFrame>, stop: Arc<AtomicBool>) {
    thread::Builder::new()
        .name("agent-wm-view-stream".into())
        .spawn(move || {
            let pull_once = || {
                if let Some((w, h, rgba)) = fetch_frame_rgba(&host, port) {
                    let mut g = shared.frame.lock().unwrap();
                    g.width = w;
                    g.height = h;
                    g.rgba = rgba;
                    drop(g);
                    shared.revision.fetch_add(1, Ordering::Release);
                    true
                } else {
                    false
                }
            };

            let mut consecutive_failures = 0u32;
            while !stop.load(Ordering::Relaxed) {
                if pull_once() {
                    consecutive_failures = 0;
                }
                let Ok(mut stream) = TcpStream::connect((host.as_str(), port)) else {
                    consecutive_failures += 1;
                    if consecutive_failures >= 15 {
                        shared.closed.store(true, Ordering::Release);
                        return;
                    }
                    thread::sleep(Duration::from_millis(120));
                    continue;
                };
                consecutive_failures = 0;
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let req = format!(
                    "GET /stream HTTP/1.1\r\nHost: {host}:{port}\r\n{}Connection: close\r\n\r\n",
                    auth_header()
                );
                if stream.write_all(req.as_bytes()).is_err() {
                    thread::sleep(Duration::from_millis(120));
                    continue;
                }
                // Consume HTTP response headers
                let mut hdr_buf = Vec::with_capacity(512);
                let mut byte = [0u8; 1];
                while hdr_buf.len() < 4096 {
                    if stream.read_exact(&mut byte).is_err() {
                        break;
                    }
                    hdr_buf.push(byte[0]);
                    if hdr_buf.ends_with(b"\r\n\r\n") {
                        break;
                    }
                }
                if !hdr_buf.ends_with(b"\r\n\r\n") {
                    thread::sleep(Duration::from_millis(120));
                    continue;
                }
                // Read framed stream messages
                let mut hdr = [0u8; 8];
                while !stop.load(Ordering::Relaxed) {
                    if stream.read_exact(&mut hdr).is_err() {
                        break;
                    }
                    let msg_type = hdr[0];
                    let len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
                    if len > 64 * 1024 * 1024 {
                        break;
                    }
                    let mut discard = vec![0u8; len];
                    if len > 0 && stream.read_exact(&mut discard).is_err() {
                        break;
                    }
                    if msg_type == MSG_SCENE_JSON {
                        let _ = pull_once();
                    }
                }
                thread::sleep(Duration::from_millis(120));
            }
        })
        .expect("spawn stream thread");
}

struct ShmSlot {
    file: File,
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
    width: u32,
    height: u32,
    busy: bool,
}

impl Drop for ShmSlot {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

fn create_shm_file(byte_len: usize) -> std::io::Result<File> {
    let dir = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|d| d.is_dir())
        .unwrap_or_else(env::temp_dir);
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!(".agent-wm-view-shm-{}-{n}", process::id()));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    let _ = fs::remove_file(&path);
    file.set_len(byte_len as u64)?;
    Ok(file)
}

struct AppState {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    surface: Option<wl_surface::WlSurface>,
    xdg_surface: Option<xdg_surface::XdgSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,

    slots: [Option<ShmSlot>; 2],
    next_slot: usize,
    scratch_argb: Vec<u8>,

    win_w: u32,
    win_h: u32,
    src_w: u32,
    src_h: u32,
    configured: bool,
    needs_redraw: bool,
    exit: bool,

    // Pointer state
    ptr_x: f64,
    ptr_y: f64,
    ptr_moved: bool,
    buttons_down: u32,
    /// Whether this window has the keyboard, i.e. is the one being used.
    focused: bool,
    scroll_dx: f64,
    scroll_dy: f64,

    act_tx: mpsc::Sender<Value>,
}

impl AppState {
    fn map_coords(&self, wx: f64, wy: f64) -> (f64, f64) {
        let sx = if self.win_w > 0 && self.src_w > 0 {
            wx * (self.src_w as f64) / (self.win_w as f64)
        } else {
            wx
        };
        let sy = if self.win_h > 0 && self.src_h > 0 {
            wy * (self.src_h as f64) / (self.win_h as f64)
        } else {
            wy
        };
        (sx, sy)
    }

    fn draw_frame(&mut self, shared: &SharedFrame, qh: &QueueHandle<Self>) {
        if !self.configured {
            return;
        }
        let (Some(shm), Some(surface)) = (self.shm.as_ref(), self.surface.as_ref()) else {
            return;
        };
        let (src_w, src_h, src_rgba) = {
            let g = shared.frame.lock().unwrap();
            (g.width, g.height, g.rgba.clone())
        };
        if src_w > 0 && src_h > 0 {
            self.src_w = src_w;
            self.src_h = src_h;
        }
        let dst_w = self.win_w.max(1);
        let dst_h = self.win_h.max(1);
        let byte_len = (dst_w as usize) * (dst_h as usize) * 4;
        self.scratch_argb.resize(byte_len, 0);

        if src_w > 0 && src_h > 0 && src_rgba.len() >= (src_w as usize) * (src_h as usize) * 4 {
            if src_w == dst_w && src_h == dst_h {
                for (dst_px, src_px) in self
                    .scratch_argb
                    .chunks_exact_mut(4)
                    .zip(src_rgba.chunks_exact(4))
                {
                    // RGBA -> little-endian ARGB8888 (B, G, R, A)
                    dst_px[0] = src_px[2];
                    dst_px[1] = src_px[1];
                    dst_px[2] = src_px[0];
                    dst_px[3] = 255;
                }
            } else {
                for y in 0..dst_h {
                    let sy = ((y as u64) * (src_h as u64) / (dst_h as u64)) as usize;
                    let src_row = sy * (src_w as usize) * 4;
                    let dst_row = (y as usize) * (dst_w as usize) * 4;
                    for x in 0..dst_w {
                        let sx = ((x as u64) * (src_w as u64) / (dst_w as u64)) as usize;
                        let si = src_row + sx * 4;
                        let di = dst_row + (x as usize) * 4;
                        self.scratch_argb[di] = src_rgba[si + 2];
                        self.scratch_argb[di + 1] = src_rgba[si + 1];
                        self.scratch_argb[di + 2] = src_rgba[si];
                        self.scratch_argb[di + 3] = 255;
                    }
                }
            }
        } else {
            // Solid dark background while waiting for first inner frame
            for px in self.scratch_argb.chunks_exact_mut(4) {
                px[0] = 0x16;
                px[1] = 0x10;
                px[2] = 0x0c;
                px[3] = 0xff;
            }
        }

        // Pick a free ping-pong buffer slot
        let slot_idx = if self.slots[self.next_slot].as_ref().is_none_or(|s| !s.busy) {
            self.next_slot
        } else {
            1 - self.next_slot
        };
        self.next_slot = 1 - slot_idx;

        let needs_alloc = self.slots[slot_idx]
            .as_ref()
            .is_none_or(|s| s.width != dst_w || s.height != dst_h);
        if needs_alloc {
            if let Ok(file) = create_shm_file(byte_len) {
                let pool = shm.create_pool(file.as_fd(), byte_len as i32, qh, ());
                let buffer = pool.create_buffer(
                    0,
                    dst_w as i32,
                    dst_h as i32,
                    (dst_w * 4) as i32,
                    wl_shm::Format::Argb8888,
                    qh,
                    slot_idx,
                );
                self.slots[slot_idx] = Some(ShmSlot {
                    file,
                    pool,
                    buffer,
                    width: dst_w,
                    height: dst_h,
                    busy: false,
                });
            }
        }

        if let Some(slot) = self.slots[slot_idx].as_mut() {
            if slot.file.seek(SeekFrom::Start(0)).is_ok()
                && slot.file.write_all(&self.scratch_argb).is_ok()
            {
                slot.busy = true;
                surface.attach(Some(&slot.buffer), 0, 0);
                surface.damage_buffer(0, 0, dst_w as i32, dst_h as i32);
                surface.commit();
                self.needs_redraw = false;
            }
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for AppState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, 1, qh, ()));
                }
                "xdg_wm_base" => {
                    state.wm_base = Some(registry.bind(name, version.min(2), qh, ()));
                }
                "wl_seat" => {
                    state.seat = Some(registry.bind(name, version.min(5), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for AppState {
    fn event(_: &mut Self, _: &wl_compositor::WlCompositor, _: wl_compositor::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_shm::WlShm, ()> for AppState {
    fn event(_: &mut Self, _: &wl_shm::WlShm, _: wl_shm::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for AppState {
    fn event(_: &mut Self, _: &wl_shm_pool::WlShmPool, _: wl_shm_pool::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_surface::WlSurface, ()> for AppState {
    fn event(_: &mut Self, _: &wl_surface::WlSurface, _: wl_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_buffer::WlBuffer, usize> for AppState {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        slot_idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release) {
            if let Some(slot) = state.slots.get_mut(*slot_idx).and_then(|s| s.as_mut()) {
                slot.busy = false;
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for AppState {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for AppState {
    fn event(
        state: &mut Self,
        xdg_surf: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surf.ack_configure(serial);
            state.configured = true;
            state.needs_redraw = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for AppState {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                if width > 0 && height > 0 {
                    state.win_w = width as u32;
                    state.win_h = height as u32;
                    state.needs_redraw = true;
                }
            }
            xdg_toplevel::Event::Close => {
                state.exit = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for AppState {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for AppState {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            }
            | wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.ptr_x = surface_x;
                state.ptr_y = surface_y;
                state.ptr_moved = true;
            }
            // A button goes down and comes back up as two events, exactly as the mouse sent
            // them; what they add up to (a click, a double click, a drag) is for agent-wm and
            // its apps to decide.
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(btn_state),
                ..
            } => {
                let pressed = matches!(btn_state, wl_pointer::ButtonState::Pressed);
                state.buttons_down = if pressed { state.buttons_down + 1 } else { state.buttons_down.saturating_sub(1) };
                let (x, y) = state.map_coords(state.ptr_x, state.ptr_y);
                state.ptr_moved = false;
                let _ = state.act_tx.send(json!({
                    "op": if pressed { "pointer_down" } else { "pointer_up" },
                    "x": x, "y": y,
                    "button": match button {
                        BTN_RIGHT => "right",
                        BTN_MIDDLE => "middle",
                        _ => "left",
                    },
                    "actor": "human",
                }));
            }
            wl_pointer::Event::Axis {
                axis: WEnum::Value(axis),
                value,
                ..
            } => match axis {
                wl_pointer::Axis::VerticalScroll => state.scroll_dy += value,
                wl_pointer::Axis::HorizontalScroll => state.scroll_dx += value,
                _ => {}
            },
            wl_pointer::Event::Frame => {
                // The pointer moves in agent-wm while this window is the one being used, so
                // hovering and dragging feel live; a window that is only being watched does
                // not move a pointer an agent may be using.
                if std::mem::take(&mut state.ptr_moved) && (state.focused || state.buttons_down > 0) {
                    let (x, y) = state.map_coords(state.ptr_x, state.ptr_y);
                    let _ = state.act_tx.send(json!({ "op": "move", "x": x, "y": y, "actor": "human" }));
                }
                if state.scroll_dx != 0.0 || state.scroll_dy != 0.0 {
                    let (x, y) = state.map_coords(state.ptr_x, state.ptr_y);
                    let _ = state.act_tx.send(json!({
                        "op": "scroll",
                        "x": x, "y": y,
                        "dx": state.scroll_dx, "dy": state.scroll_dy,
                        "actor": "human",
                    }));
                    state.scroll_dx = 0.0;
                    state.scroll_dy = 0.0;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for AppState {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { .. } => state.focused = true,
            wl_keyboard::Event::Leave { .. } => state.focused = false,
            _ => {}
        }
        if let wl_keyboard::Event::Key {
            key,
            state: WEnum::Value(ks),
            ..
        } = event
        {
            let pressed = matches!(ks, wl_keyboard::KeyState::Pressed);
            let _ = state.act_tx.send(json!({
                "op": "raw_key",
                "code": key,
                "pressed": pressed,
                "actor": "human",
            }));
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut host = "127.0.0.1".to_string();
    let mut port: u16 = 8088;
    let mut title = "Agent WM".to_string();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--host" if i + 1 < args.len() => {
                i += 1;
                host = args[i].clone();
            }
            "--port" if i + 1 < args.len() => {
                i += 1;
                port = args[i].parse().unwrap_or(8088);
            }
            "--title" if i + 1 < args.len() => {
                i += 1;
                title = args[i].clone();
            }
            "-h" | "--help" => {
                println!("Usage: agent-wm-view [--host 127.0.0.1] [--port 8088] [--title \"Agent WM\"]");
                return;
            }
            _ => {}
        }
        i += 1;
    }

    let conn = match Connection::connect_to_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("agent-wm-view: failed connecting to Wayland display: {e}");
            process::exit(1);
        }
    };
    let mut event_queue = conn.new_event_queue::<AppState>();
    let qh = event_queue.handle();

    let (act_tx, act_rx) = mpsc::channel::<Value>();
    let act_host = host.clone();
    thread::Builder::new()
        .name("agent-wm-view-act".into())
        .spawn(move || {
            let is_move = |payload: &Value| payload["op"] == "move";
            let mut next = act_rx.recv().ok();
            while let Some(payload) = next.take() {
                // Only the newest of a run of pointer moves matters.
                next = act_rx.try_recv().ok();
                if is_move(&payload) && next.as_ref().is_some_and(is_move) {
                    continue;
                }
                post_act(&act_host, port, &payload);
                if next.is_none() {
                    next = act_rx.recv().ok();
                }
            }
        })
        .expect("spawn act thread");

    let shared = Arc::new(SharedFrame {
        frame: Mutex::new(RemoteFrame::default()),
        revision: AtomicU64::new(0),
        closed: AtomicBool::new(false),
    });
    let stop = Arc::new(AtomicBool::new(false));
    start_stream_thread(host, port, shared.clone(), stop.clone());

    let mut state = AppState {
        compositor: None,
        shm: None,
        wm_base: None,
        seat: None,
        pointer: None,
        keyboard: None,
        surface: None,
        xdg_surface: None,
        toplevel: None,
        slots: [None, None],
        next_slot: 0,
        scratch_argb: Vec::new(),
        win_w: 1280,
        win_h: 800,
        src_w: 1440,
        src_h: 900,
        configured: false,
        needs_redraw: true,
        exit: false,
        ptr_x: 0.0,
        ptr_y: 0.0,
        ptr_moved: false,
        buttons_down: 0,
        focused: false,
        scroll_dx: 0.0,
        scroll_dy: 0.0,
        act_tx,
    };

    let display = conn.display();
    let _registry = display.get_registry(&qh, ());
    if let Err(e) = event_queue.roundtrip(&mut state) {
        eprintln!("agent-wm-view: Wayland roundtrip failed: {e}");
        process::exit(1);
    }

    let Some(compositor) = state.compositor.clone() else {
        eprintln!("agent-wm-view: compositor did not advertise wl_compositor");
        process::exit(1);
    };
    let Some(wm_base) = state.wm_base.clone() else {
        eprintln!("agent-wm-view: compositor did not advertise xdg_wm_base");
        process::exit(1);
    };

    let surface = compositor.create_surface(&qh, ());
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    toplevel.set_title(title);
    toplevel.set_app_id("agent-wm-view".into());
    surface.commit();

    state.surface = Some(surface);
    state.xdg_surface = Some(xdg_surface);
    state.toplevel = Some(toplevel);
    let _ = event_queue.roundtrip(&mut state);

    let mut drawn_rev = 0u64;
    while !state.exit && !shared.closed.load(Ordering::Acquire) {
        if event_queue.dispatch_pending(&mut state).is_err() {
            break;
        }
        let latest_rev = shared.revision.load(Ordering::Acquire);
        if state.configured && (state.needs_redraw || latest_rev != drawn_rev) {
            state.draw_frame(&shared, &qh);
            drawn_rev = latest_rev;
        }
        if conn.flush().is_err() {
            break;
        }
        if let Some(guard) = event_queue.prepare_read() {
            let mut pfd = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, 16) };
            if ready > 0 {
                if guard.read().is_err() {
                    break;
                }
            }
        }
    }

    stop.store(true, Ordering::Release);
}
