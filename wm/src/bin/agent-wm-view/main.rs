//! Native Linux Wayland viewport client (`agent-wm-view`) for `agent-wm`.
//!
//! Connects to an `agent-wm` HTTP/stream endpoint (`--host`, `--port`, `--title`),
//! composes the layers agent-wm sends, with OpenGL, into a native Wayland `xdg_toplevel`
//! window, and forwards pointer (click/drag/scroll) and lossless raw Linux evdev keyboard events
//! back to `POST /act`.
//!
//! Enables both native Linux desktop usage AND true recursive harness-in-harness testing
//! (`agent-harness open --isolated` running inside an outer `agent-wm` compositor).

mod gl;
mod scene;

use std::{
    env,
    ffi::c_void,
    io::{Read, Write},
    net::TcpStream,
    os::fd::AsRawFd,
    process,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use wayland_client::{
    protocol::{wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_surface},
    Connection, Dispatch, QueueHandle, WEnum,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
/// `Authorization` header line for agent-wm, from `AGENT_WM_TOKEN` (set by agent-harness when
/// it launches the viewer).
fn auth_header() -> String {
    env::var("AGENT_WM_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default()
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

/// Follow `/stream` and pass on what agent-wm sends, in order. A new connection starts with
/// every texture in use and the scene, so a reconnect needs nothing from the last one.
/// `closed` is set when agent-wm cannot be reached any more.
fn start_stream_thread(host: String, port: u16, events: mpsc::Sender<scene::Event>, closed: Arc<AtomicBool>, stop: Arc<AtomicBool>) {
    thread::Builder::new()
        .name("agent-wm-view-stream".into())
        .spawn(move || {
            let mut consecutive_failures = 0u32;
            while !stop.load(Ordering::Relaxed) {
                let Ok(mut stream) = TcpStream::connect((host.as_str(), port)) else {
                    consecutive_failures += 1;
                    if consecutive_failures >= 15 {
                        closed.store(true, Ordering::Release);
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
                    let len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
                    if len > 64 * 1024 * 1024 {
                        break;
                    }
                    let mut payload = vec![0u8; len];
                    if len > 0 && stream.read_exact(&mut payload).is_err() {
                        break;
                    }
                    if let Some(event) = scene::parse(hdr[0], payload) {
                        if events.send(event).is_err() {
                            return;
                        }
                    }
                }
                thread::sleep(Duration::from_millis(120));
            }
        })
        .expect("spawn stream thread");
}

struct AppState {
    compositor: Option<wl_compositor::WlCompositor>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    surface: Option<wl_surface::WlSurface>,
    xdg_surface: Option<xdg_surface::XdgSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,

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

impl Dispatch<wl_surface::WlSurface, ()> for AppState {
    fn event(_: &mut Self, _: &wl_surface::WlSurface, _: wl_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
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

/// Compose what agent-wm shows, without a window, and write it to `path` as a PNG: the first
/// scene, or the one current `after` that.
fn write_snapshot(events: &mpsc::Receiver<scene::Event>, closed: &AtomicBool, path: &str, after: Duration) -> Result<(), String> {
    let context = gl::Context::offscreen()?;
    let mut renderer = gl::Renderer::new(context.gl())?;
    let mut due: Option<Instant> = None;
    while due.is_none_or(|due| Instant::now() < due) {
        if closed.load(Ordering::Acquire) {
            return Err("agent-wm cannot be reached".into());
        }
        match events.recv_timeout(Duration::from_millis(20)) {
            Ok(event) => {
                if renderer.take(event)? && due.is_none() {
                    due = Some(Instant::now() + after);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("the stream from agent-wm ended".into()),
        }
    }
    let (width, height, rgba) = renderer.snapshot()?.ok_or("no scene to draw")?;
    let file = std::fs::File::create(path).map_err(|e| format!("creating {path}: {e}"))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| format!("writing {path}: {e}"))?;
    writer.write_image_data(&rgba).map_err(|e| format!("writing {path}: {e}"))
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut host = "127.0.0.1".to_string();
    let mut port: u16 = 8088;
    let mut title = "Agent WM".to_string();
    // Write the scene as a PNG and quit, in place of opening a window on it: at once, or
    // `--after` seconds past the first scene so it shows the changes that followed.
    let mut snapshot: Option<String> = None;
    let mut snapshot_after = 0.0f64;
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
            "--snapshot" if i + 1 < args.len() => {
                i += 1;
                snapshot = Some(args[i].clone());
            }
            "--after" if i + 1 < args.len() => {
                i += 1;
                snapshot_after = args[i].parse().unwrap_or(0.0);
            }
            "-h" | "--help" => {
                println!("Usage: agent-wm-view [--host 127.0.0.1] [--port 8088] [--title \"Agent WM\"] [--snapshot out.png [--after seconds]]");
                return;
            }
            _ => {}
        }
        i += 1;
    }

    let (events_tx, events) = mpsc::channel::<scene::Event>();
    let closed = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    start_stream_thread(host.clone(), port, events_tx, closed.clone(), stop.clone());

    if let Some(path) = snapshot {
        match write_snapshot(&events, &closed, &path, Duration::from_secs_f64(snapshot_after.max(0.0))) {
            Ok(()) => return,
            Err(error) => {
                eprintln!("agent-wm-view: {error}");
                process::exit(1);
            }
        }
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

    let mut state = AppState {
        compositor: None,
        wm_base: None,
        seat: None,
        pointer: None,
        keyboard: None,
        surface: None,
        xdg_surface: None,
        toplevel: None,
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

    let wl_display = conn.backend().display_ptr() as *mut c_void;
    let opened = gl::Context::on_window(wl_display, state.surface.as_ref().unwrap(), state.win_w, state.win_h)
        .and_then(|context| gl::Renderer::new(context.gl()).map(|renderer| (context, renderer)));
    let (context, mut renderer) = match opened {
        Ok(opened) => opened,
        Err(error) => {
            eprintln!("agent-wm-view: OpenGL: {error}");
            process::exit(1);
        }
    };

    let mut drawn_size = (0, 0);
    while !state.exit && !closed.load(Ordering::Acquire) {
        if event_queue.dispatch_pending(&mut state).is_err() {
            break;
        }
        for event in events.try_iter() {
            match renderer.take(event) {
                Ok(new_scene) => state.needs_redraw |= new_scene,
                Err(error) => eprintln!("agent-wm-view: OpenGL: {error}"),
            }
        }
        if let Some((width, height)) = renderer.scene_size() {
            (state.src_w, state.src_h) = (width, height);
        }
        if state.configured && state.needs_redraw {
            let size = (state.win_w.max(1), state.win_h.max(1));
            if size != drawn_size {
                context.resize(size.0, size.1);
                drawn_size = size;
            }
            if let Err(error) = renderer.draw(size.0, size.1).and_then(|()| context.present()) {
                eprintln!("agent-wm-view: OpenGL: {error}");
                break;
            }
            state.needs_redraw = false;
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
