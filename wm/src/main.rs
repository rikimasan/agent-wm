mod xwayland;
mod drawer;
mod rows;
mod input;
mod layers;
mod layout;
mod palette;
mod proctrace;
mod render;
mod rpc;
mod spanlog;
mod state;
mod stream;
mod text;
mod viewer;

use std::{
    env,
    error::Error,
    fs,
    io::{self, Write},
    net::{IpAddr, Ipv4Addr},
    os::{fd::AsFd, unix::fs::DirBuilderExt},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use serde_json::json;
use smithay::{
    reexports::{
        calloop::{generic::Generic, EventLoop, Interest, Mode, PostAction},
        wayland_server::Display,
    },
    wayland::socket::ListeningSocketSource,
};

use layout::LayoutMode;
use state::{ClientState, State};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const USAGE: &str = "Usage: agent-wm --socket <path> [--size <WxH>] [--wayland-socket <name>]\n\
                     \x20              [--view-port <port>] [--view-host <ip>] [--layout <tile|stack>]\n\
                     \x20              [--spawn <cmd>]... [--workspace] [--exit-on-last-window]\n\
                     \x20              [--token-file <path>]   (HTTP clients must send `Authorization: Bearer <token>`)";

struct Options {
    socket: PathBuf,
    size: (u32, u32),
    wayland_socket: Option<String>,
    view_port: u16,
    view_host: IpAddr,
    layout: LayoutMode,
    spawn: Vec<String>,
    workspace: bool,
    exit_on_last_window: bool,
    token: Option<String>,
}

impl Options {
    fn parse() -> Result<Option<Self>> {
        let mut args = env::args().skip(1);
        let mut socket = None;
        let mut size = (1280, 800);
        let mut wayland_socket = None;
        let mut view_port = 0;
        let mut view_host = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let mut layout = LayoutMode::default();
        let mut spawn = Vec::new();
        let mut workspace = false;
        let mut exit_on_last_window = false;
        let mut token = None;
        while let Some(flag) = args.next() {
            let mut value = || {
                args.next()
                    .ok_or_else(|| format!("{flag} requires a value"))
            };
            match flag.as_str() {
                "--help" | "-h" => return Ok(None),
                "--socket" => socket = Some(PathBuf::from(value()?)),
                "--size" => {
                    let dimensions = value()?;
                    let (width, height) = dimensions.split_once('x').ok_or("expected size WxH")?;
                    size = (width.parse()?, height.parse()?);
                    if !render::valid_size(size.0, size.1) {
                        return Err("invalid output dimensions".into());
                    }
                }
                "--wayland-socket" => {
                    let name = value()?;
                    if name.is_empty() || name.contains('/') || name == "." || name == ".." {
                        return Err("Wayland socket name must be a single filename".into());
                    }
                    wayland_socket = Some(name);
                }
                "--view-port" => view_port = value()?.parse()?,
                "--view-host" => view_host = value()?.parse()?,
                "--layout" => {
                    layout = match value()?.as_str() {
                        "tile" => LayoutMode::Tile,
                        "stack" => LayoutMode::Stack,
                        _ => return Err("--layout must be tile or stack".into()),
                    }
                }
                "--spawn" => spawn.push(value()?),
                "--workspace" => workspace = true,
                "--exit-on-last-window" => exit_on_last_window = true,
                "--token-file" => {
                    let path = value()?;
                    let t = fs::read_to_string(&path)
                        .map_err(|e| format!("--token-file {path}: {e}"))?
                        .trim()
                        .to_string();
                    if t.is_empty() {
                        return Err(format!("--token-file {path} is empty").into());
                    }
                    token = Some(t);
                }
                _ => return Err(format!("unknown option {flag}").into()),
            }
        }
        let socket = socket.ok_or("--socket is required")?;
        if socket.as_os_str().is_empty() {
            return Err("--socket cannot be empty".into());
        }
        Ok(Some(Self {
            socket,
            size,
            wayland_socket,
            view_port,
            view_host,
            layout,
            spawn,
            workspace,
            exit_on_last_window,
            token,
        }))
    }
}

struct RuntimeDir {
    path: PathBuf,
    owned: bool,
}

impl RuntimeDir {
    fn open() -> io::Result<Self> {
        match env::var_os("XDG_RUNTIME_DIR").filter(|path| !path.is_empty()) {
            Some(path) => {
                let path = PathBuf::from(path);
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&path)?;
                Ok(Self {
                    path: fs::canonicalize(path)?,
                    owned: false,
                })
            }
            None => {
                let path = PathBuf::from(format!("/tmp/agent-wm-{}", std::process::id()));
                fs::DirBuilder::new().mode(0o700).create(&path)?;
                env::set_var("XDG_RUNTIME_DIR", &path);
                Ok(Self { path, owned: true })
            }
        }
    }
}

impl Drop for RuntimeDir {
    fn drop(&mut self) {
        if self.owned {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

pub(crate) struct Runtime {
    display: Display<State>,
    pub(crate) state: State,
}

fn run(options: Options) -> Result<()> {
    let runtime_dir = RuntimeDir::open()?;
    let stop = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(libc::SIGINT, stop.clone())?;
    signal_hook::flag::register(libc::SIGTERM, stop.clone())?;

    let wayland = match options.wayland_socket.as_deref() {
        Some(name) => ListeningSocketSource::with_name(name)?,
        None => ListeningSocketSource::new_auto()?,
    };
    let wayland_display = wayland.socket_name().to_string_lossy().into_owned();
    let (control, listener) = rpc::ControlSocket::bind(&options.socket)?;

    let mut event_loop = EventLoop::<Runtime>::try_new()?;
    let handle = event_loop.handle();
    let display = Display::<State>::new()?;
    let fd = display.as_fd().try_clone_to_owned()?;
    handle.insert_source(
        Generic::new(fd, Interest::READ, Mode::Level),
        |_, _, runtime| {
            runtime.display.dispatch_clients(&mut runtime.state)?;
            Ok(PostAction::Continue)
        },
    )?;
    handle.insert_source(wayland, |stream, _, runtime| {
        if let Err(error) = runtime
            .display
            .handle()
            .insert_client(stream, Arc::new(ClientState::default()))
        {
            eprintln!("agent-wm: Wayland connection: {error}");
        }
    })?;
    let rpc_tx = rpc::register(&handle, listener)?;
    let span_log = spanlog::SpanLog::new();
    let viewer = viewer::Viewer::start(
        options.view_host,
        options.view_port,
        options.token.clone(),
        span_log.clone(),
        rpc_tx,
    )?;

    let mut runtime = Runtime {
        state: State::new(
            display.handle(),
            options.size,
            options.layout,
            wayland_display.clone(),
            runtime_dir.path.clone(),
            viewer,
            span_log,
            options.view_port,
            options.workspace,
            options.exit_on_last_window,
        )?,
        display,
    };
    runtime.state.refresh_viewer();
    runtime.state.loop_handle = Some(handle.clone());
    xwayland::start(&handle, &runtime.display.handle());

    let mut stdout = io::stdout().lock();
    writeln!(
        stdout,
        "{}",
        json!({
            "ready": true,
            "waylandDisplay": wayland_display,
            "xdgRuntimeDir": runtime_dir.path,
            "controlSocket": control.path(),
            "width": options.size.0,
            "height": options.size.1,
            "viewPort": options.view_port,
            "layout": options.layout,
        })
    )?;
    stdout.flush()?;
    drop(stdout);

    for command in options.spawn {
        runtime
            .state
            .spawn(&["sh".into(), "-c".into(), command], None, None)?;
    }

    while !stop.load(Ordering::Relaxed) && !runtime.state.should_exit() {
        event_loop.dispatch(
            runtime.state.next_tick().min(Duration::from_millis(100)),
            &mut runtime,
        )?;
        runtime.state.tick();
        runtime.display.flush_clients()?;
    }
    Ok(())
}

fn main() {
    let result = match Options::parse() {
        Ok(Some(options)) => run(options),
        Ok(None) => {
            println!("{USAGE}");
            Ok(())
        }
        Err(error) => {
            eprintln!("{USAGE}");
            Err(error)
        }
    };
    if let Err(error) = result {
        eprintln!("agent-wm: {error}");
        std::process::exit(1);
    }
}
