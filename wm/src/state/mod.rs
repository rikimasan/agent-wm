mod actions;
mod scene;
mod surface;
pub(crate) mod shortcuts;
mod toolbar;
mod wayland;
mod xwayland;

use std::{
    collections::{BTreeMap, HashMap},
    io,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde::Serialize;
use serde_json::Value;
use smithay::{
    desktop::{PopupGrab, PopupManager},
    input::{
        keyboard::{KeyboardHandle, XkbConfig},
        pointer::PointerHandle,
        Seat, SeatState,
    },
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::{
            backend::{ClientData, ObjectId},
            protocol::wl_surface::WlSurface,
            DisplayHandle, Resource,
        },
    },
    utils::{Logical, Point, Size, Transform},
    wayland::{
        compositor::{CompositorClientState, CompositorState},
        output::OutputManagerState,
        selection::data_device::DataDeviceState,
        shell::xdg::{
            decoration::XdgDecorationState, XdgShellState,
        },
        shm::ShmState,
    },
};

use harness_core::spans::AppSpan;

use crate::{
    drawer::{NativeDrawer, NATIVE_DRAWER_ID},
    layout::{LayoutMode, Rect, SizeMismatch, WindowMeta},
    palette::CommandPalette,
    proctrace::ProcTracer,
    render::Pixels,
    rpc::{Actor, ReplySender},
    stream::SurfaceTexture,
    text::TextCache,
    viewer::{Click, Cursor, Viewer},
};

pub(super) const VIEW_INTERVAL: Duration = Duration::from_millis(16);
pub(super) const UTF8_MIME: &str = "text/plain;charset=utf-8";
pub(super) const CLIPBOARD_MIMES: [&str; 5] = [
    UTF8_MIME,
    "text/plain;charset=UTF-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
];

/// What the clipboard holds when no Wayland app owns it.
#[derive(Clone)]
pub(crate) enum HeldClipboard {
    /// Text put there through the control socket.
    Text(std::sync::Arc<str>),
    /// Whatever an X11 app copied; fetched from it when pasted.
    X11,
}

#[derive(Default)]
pub(crate) struct ClientState {
    pub(super) compositor: CompositorClientState,
}

impl ClientData for ClientState {}

pub(super) struct Window {
    pub(super) id: u64,
    pub(super) surface: surface::WindowSurface,
    /// The window's own geometry: its real size, and its position in its row's layout space.
    pub(super) rect: Rect,
    /// Where it appears on screen: `rect`, except in a row drawn smaller than its windows.
    pub(super) shown: Rect,
    pub(super) surface_rev: u64,
    /// How much of the window's picture is out of date since it was last drawn.
    pub(super) stale: Stale,
    pub(super) meta: WindowMeta,
    pub(super) pid: Option<u32>,
    pub(super) workspace: u32,
    /// Horizontal width fraction inside its row (`0.0` = auto: 100% if alone, 50% if 2+;
    /// or explicit user preset `0.333 / 0.5 / 0.667 / 1.0`).
    pub(super) width_fraction: f32,
    /// The mismatch last recorded for this window, so each is recorded once and not per frame.
    pub(super) size_mismatch: Option<SizeMismatch>,
    /// When the window stopped fitting what it was given, while it still does not.
    pub(super) size_mismatch_since: Option<u64>,
    /// The minimum size the layout last saw this window declare.
    pub(super) min_size: (i32, i32),
    /// In a row that is not on screen, so `shown` is only where it last was.
    pub(super) off_screen: bool,
}

pub(super) struct PendingSpawn {
    pub(super) pid: u32,
    pub(super) meta: WindowMeta,
    pub(super) workspace: u32,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WindowInfo {
    pub(crate) id: u64,
    pub(crate) title: Option<String>,
    pub(crate) app_id: Option<String>,
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
    pub(crate) focused: bool,
    pub(crate) surface_rev: u64,
    pub(crate) workspace: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) status: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) docked: bool,
    /// Transient dialog (xdg parent set): floats centered over its parent instead of tiling.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) floating: bool,
    /// In a row that is not on screen; its position is where it last was shown.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) off_screen: bool,
}

/// How much of a window's picture needs drawing again.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum Stale {
    /// Nothing in the window itself (a menu of it changed, say).
    #[default]
    Nothing,
    /// These rectangles, in the window's own coordinates.
    Parts(Vec<Rect>),
    All,
}

impl Stale {
    /// More rectangles than this are not worth telling apart: one around them all stands in.
    const MOST_PARTS: usize = 16;

    pub(super) fn and(self, more: Stale) -> Stale {
        match (self, more) {
            (Stale::All, _) | (_, Stale::All) => Stale::All,
            (Stale::Nothing, other) | (other, Stale::Nothing) => other,
            (Stale::Parts(mut parts), Stale::Parts(more)) => {
                for part in more {
                    // An app often reports the same area again, or one inside another.
                    if !parts.iter().any(|known| known.holds(part)) {
                        parts.retain(|known| !part.holds(*known));
                        parts.push(part);
                    }
                }
                if parts.len() > Self::MOST_PARTS {
                    parts = vec![Rect::around(&parts)];
                }
                Stale::Parts(parts)
            }
        }
    }
}

impl Window {
    /// The window, or something of it, looks different now.
    pub(super) fn changed(&mut self, stale: Stale) {
        self.surface_rev = self.surface_rev.saturating_add(1);
        self.stale = std::mem::take(&mut self.stale).and(stale);
    }
}

pub(super) struct SurfacePixels {
    pub(super) pixels: Pixels,
    pub(super) scale: i32,
    pub(super) transform: Transform,
    pub(super) offset: Point<i32, Logical>,
}

impl SurfacePixels {
    pub(super) fn size(&self) -> Size<i32, Logical> {
        self.pixels.logical_size(self.scale, self.transform)
    }
}

pub(super) struct Layer {
    pub(super) surface: WlSurface,
    pub(super) origin: Point<i32, Logical>,
}

pub(crate) struct Hit {
    pub(crate) window_id: u64,
    pub(crate) surface: WlSurface,
    pub(crate) origin: Point<i32, Logical>,
}

impl Window {
    /// Whether the window is drawn smaller than it really is: its row is in the overview.
    pub(super) fn shrunk(&self) -> bool {
        self.shown != self.rect
    }

    /// Where a rectangle of the window's own space appears on screen.
    pub(super) fn on_screen(&self, rect: Rect) -> Rect {
        if !self.shrunk() {
            return rect;
        }
        let scale = f64::from(self.shown.width) / f64::from(self.rect.width.max(1));
        let scaled = |v: i32| (f64::from(v) * scale).round() as i32;
        Rect {
            x: self.shown.x + scaled(rect.x - self.rect.x),
            y: self.shown.y + scaled(rect.y - self.rect.y),
            width: scaled(rect.width),
            height: scaled(rect.height),
        }
    }
}

pub(super) struct Settle {
    pub(super) id: Value,
    pub(super) response: ReplySender,
    pub(super) after_seq: u64,
    pub(super) require_change: bool,
    pub(super) started: Instant,
    pub(super) quiet: Duration,
    pub(super) timeout: Duration,
}

/// A `key` or `type` request being played out over time (see `input::plan_strokes`); its reply
/// is sent once the last key is up.
pub(super) struct KeyScript {
    pub(super) id: Value,
    pub(super) response: ReplySender,
    pub(super) steps: std::collections::VecDeque<crate::input::KeyStep>,
    pub(super) started: Option<Instant>,
    pub(super) start_ms: u64,
    pub(super) span: &'static str,
    pub(super) payload: Value,
}

/// How long between the steps of an agent's drag: about a display frame, as a hand-moved
/// mouse reports.
pub(super) const DRAG_STEP: Duration = Duration::from_millis(8);

/// An agent's drag in progress: the button is down, and the pointer still has `path` to cover.
pub(super) struct DragScript {
    pub(super) id: Value,
    pub(super) response: ReplySender,
    pub(super) start_ms: u64,
    pub(super) started: Instant,
    /// Steps of the path already taken.
    pub(super) sent: u32,
    pub(super) rest: DragRest,
}

/// What is left of a drag once its button is down.
pub(super) struct DragRest {
    pub(super) path: std::collections::VecDeque<(f64, f64)>,
    /// Where the button comes up, as the request gave it.
    pub(super) end: (f64, f64, Option<u64>),
    pub(super) button: crate::input::Button,
    pub(super) modifiers: Vec<String>,
}

pub(crate) struct State {
    pub(super) display: DisplayHandle,
    pub(super) compositor: CompositorState,
    pub(super) shm: ShmState,
    pub(super) shell: XdgShellState,
    pub(super) seat_state: SeatState<Self>,
    pub(super) seat: Seat<Self>,
    pub(super) data_device: DataDeviceState,
    pub(super) output: Output,
    pub(crate) keyboard: KeyboardHandle<Self>,
    pub(crate) pointer: PointerHandle<Self>,
    pub(super) size: (u32, u32),
    pub(super) layout: LayoutMode,
    pub(super) wayland_display: String,
    pub(super) runtime_dir: PathBuf,
    pub(super) windows: Vec<Window>,
    pub(super) next_window_id: u64,
    pub(super) pending_spawns: Vec<PendingSpawn>,
    pub(super) surface_cache: HashMap<u64, SurfaceTexture>,
    /// Where each window's surfaces lay when its picture was last drawn.
    pub(super) drawn_layouts: HashMap<u64, Vec<(ObjectId, Rect)>>,
    /// The layer beneath the windows, with what it was painted from.
    pub(super) base_layer: Option<(String, SurfaceTexture)>,
    /// Counts the desktop's own textures, so each new one is told apart from the last.
    pub(super) chrome_rev: u64,
    pub(super) marker_textures: HashMap<String, SurfaceTexture>,
    pub(super) menu_texture: Option<SurfaceTexture>,
    pub(super) popup_textures: HashMap<ObjectId, (u64, SurfaceTexture)>,
    pub(super) next_popup_texture: u64,
    pub(super) popups: PopupManager,
    pub(super) popup_grab: Option<PopupGrab<Self>>,
    pub(super) popup_order: HashMap<ObjectId, u64>,
    pub(super) next_popup_id: u64,
    pub(super) pixels: HashMap<ObjectId, SurfacePixels>,
    pub(super) focused: Option<u64>,
    pub(super) start: Instant,
    pub(super) last_commit: Instant,
    pub(super) frame_seq: u64,
    /// The `frame_seq` of the frame viewers and screenshots currently get. Settling waits for it
    /// to catch up, so a screenshot after an action shows that action.
    pub(super) published_seq: u64,
    pub(super) waiters: Vec<Settle>,
    /// Keys whose press the desktop kept, so their release is kept from the apps too.
    pub(super) kept_keys: std::collections::HashSet<u32>,
    /// Buttons whose press the desktop kept.
    pub(super) kept_buttons: std::collections::HashSet<crate::input::Button>,
    pub(super) drags: std::collections::VecDeque<DragScript>,
    pub(super) key_scripts: std::collections::VecDeque<KeyScript>,
    pub(super) viewer: Option<Viewer>,
    pub(super) cursor: Option<Cursor>,
    pub(super) last_actor: Option<Actor>,
    pub(super) last_click: Option<Click>,
    pub(super) viewer_dirty: bool,
    pub(super) viewer_updated: Instant,
    pub(super) children: Vec<(i32, Child)>,
    pub(super) ever_mapped: bool,
    pub(super) view_port: u16,
    pub(super) shell_hook_path: PathBuf,
    pub(super) workspace_chrome: bool,
    pub(super) exit_on_last_window: bool,
    pub(super) dashboard_url: Option<String>,
    pub(super) active_workspace: u32,
    pub(super) workspace_names: BTreeMap<u32, String>,
    /// Whether every row is shown at a smaller size, not the active row alone.
    pub(super) overview: bool,
    pub(super) row_scroll_x: BTreeMap<u32, i32>,
    /// Most-recently-focused window ids (last = most recent); closing a window or dialog
    /// returns focus to where the person was, not to whatever was created last.
    pub(super) focus_history: Vec<u64>,
    /// While Alt+Tab is being pressed repeatedly: the windows in the order it walks them, most
    /// recently used first. The order only changes once a window is used, so pressing again
    /// goes further back and does not bounce between two windows.
    pub(super) window_cycle: Option<Vec<u64>>,
    pub(super) xwayland_shell: smithay::wayland::xwayland_shell::XWaylandShellState,
    /// The X11 window manager connection, while Xwayland is running.
    pub(super) xwm: Option<smithay::xwayland::X11Wm>,
    /// The X display apps are pointed at (`DISPLAY=:N`), while Xwayland is running.
    pub(super) x_display: Option<u32>,
    /// X11 windows that asked to be shown and are not yet paired with a surface.
    pub(super) x11_waiting: Vec<smithay::xwayland::X11Surface>,
    /// Surfaces Xwayland has drawn on that no window owns yet.
    pub(super) x11_unowned: Vec<WlSurface>,
    /// Menus, tooltips and other X11 windows that place themselves ("override-redirect"), each
    /// with the surface it is drawn on. They are drawn where they ask, over their app's window.
    pub(super) x11_menus: Vec<(smithay::xwayland::X11Surface, WlSurface)>,
    /// The event loop, which carries clipboard transfers to and from X11 apps.
    pub(crate) loop_handle: Option<smithay::reexports::calloop::LoopHandle<'static, crate::Runtime>>,
    pub(super) fullscreen_window: Option<u64>,
    pub(super) palette: CommandPalette,
    pub(super) ui_text: TextCache,
    pub(super) drawer: NativeDrawer,
    pub(super) span_log: crate::spanlog::SpanLog,
    pub(super) span_seq: u64,
    pub(super) proc_tracer: ProcTracer,
    pub(super) pending_input: HashMap<u64, (u64, Instant, &'static str)>,
    pub(super) shutdown_started: Option<Instant>,
    pub(super) shutdown_delivered: bool,
}

impl State {
    pub(crate) fn new(
        display: DisplayHandle,
        size: (u32, u32),
        layout: LayoutMode,
        wayland_display: String,
        runtime_dir: PathBuf,
        viewer: Option<Viewer>,
        span_log: crate::spanlog::SpanLog,
        view_port: u16,
        workspace_chrome: bool,
        exit_on_last_window: bool,
    ) -> crate::Result<Self> {
        let compositor = CompositorState::new::<Self>(&display);
        let shm = ShmState::new::<Self>(&display, []);
        let shell = XdgShellState::new_with_capabilities::<Self>(
            &display,
            [
                xdg_toplevel::WmCapabilities::Maximize,
                xdg_toplevel::WmCapabilities::Fullscreen,
            ],
        );
        XdgDecorationState::new::<Self>(&display);
        let data_device = DataDeviceState::new::<Self>(&display);
        let xwayland_shell = smithay::wayland::xwayland_shell::XWaylandShellState::new::<Self>(&display);
        OutputManagerState::new_with_xdg_output::<Self>(&display);
        let output = Output::new(
            "AGENT-1".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "Agent WM".into(),
                model: "Virtual output".into(),
            },
        );
        let mode = Mode {
            size: (size.0 as i32, size.1 as i32).into(),
            refresh: 60_000,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(Scale::Integer(1)),
            Some((0, 0).into()),
        );
        output.set_preferred(mode);
        output.create_global::<Self>(&display);

        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(&display, "seat0");
        let keyboard = seat.add_keyboard(
            XkbConfig {
                rules: "evdev",
                layout: "us",
                ..XkbConfig::default()
            },
            400,
            25,
        )?;
        let pointer = seat.add_pointer();
        let now = Instant::now();
        let shell_hook_path = write_shell_hook_rc(&runtime_dir);
        Ok(Self {
            display,
            compositor,
            shm,
            shell,
            seat_state,
            seat,
            data_device,
            output,
            keyboard,
            pointer,
            size,
            layout,
            wayland_display,
            runtime_dir,
            windows: Vec::new(),
            next_window_id: 1,
            pending_spawns: Vec::new(),
            surface_cache: HashMap::new(),
            drawn_layouts: HashMap::new(),
            base_layer: None,
            chrome_rev: 0,
            marker_textures: HashMap::new(),
            menu_texture: None,
            popup_textures: HashMap::new(),
            next_popup_texture: 0,
            popups: PopupManager::default(),
            popup_grab: None,
            popup_order: HashMap::new(),
            next_popup_id: 1,
            pixels: HashMap::new(),
            focused: None,
            start: now,
            last_commit: now,
            frame_seq: 0,
            published_seq: 0,
            waiters: Vec::new(),
            kept_keys: Default::default(),
            kept_buttons: Default::default(),
            drags: Default::default(),
            key_scripts: Default::default(),
            viewer,
            cursor: None,
            last_actor: None,
            last_click: None,
            viewer_dirty: true,
            viewer_updated: now,
            children: Vec::new(),
            ever_mapped: false,
            view_port,
            shell_hook_path,
            workspace_chrome,
            exit_on_last_window,
            dashboard_url: None,
            active_workspace: 1,
            workspace_names: BTreeMap::new(),
            overview: false,
            row_scroll_x: BTreeMap::new(),
            focus_history: Vec::new(),
            window_cycle: None,
            xwayland_shell,
            xwm: None,
            x_display: None,
            x11_waiting: Vec::new(),
            x11_unowned: Vec::new(),
            x11_menus: Vec::new(),
            loop_handle: None,
            fullscreen_window: None,
            palette: CommandPalette::default(),
            ui_text: TextCache::default(),
            drawer: NativeDrawer::default(),
            span_log,
            span_seq: 1,
            proc_tracer: ProcTracer::start(),
            pending_input: HashMap::new(),
            shutdown_started: None,
            shutdown_delivered: false,
        })
    }

    pub(super) fn record_wm_span(
        &mut self,
        category: &str,
        name: &str,
        detail: String,
        start_ms: u64,
        dur_ms: u64,
        ok: bool,
    ) {
        self.span_seq = self.span_seq.saturating_add(1);
        let span = AppSpan {
            id: format!("wm-{}-{}", std::process::id(), self.span_seq),
            parent_id: None,
            source: "agent-wm".into(),
            kind: "wm".into(),
            category: category.into(),
            name: name.into(),
            detail: detail.chars().take(200).collect(),
            start_ms,
            end_ms: start_ms.saturating_add(dur_ms),
            dur_ms,
            ok,
            pid: Some(std::process::id()),
            tokens: None,
        };
        self.span_log.push(span);
    }

    pub(super) fn drain_proc_spans(&mut self) {
        // Keep root window PID -> label mapping fresh for process-tree attribution
        let mut roots = HashMap::new();
        for w in &self.windows {
            if let Some(pid) = w.pid {
                let lbl = w
                    .meta
                    .label
                    .clone()
                    .unwrap_or_else(|| format!("win-{}", w.id));
                roots.insert(pid, lbl);
            }
        }
        self.proc_tracer.sync_window_roots(roots);

        let mut received = false;
        while let Ok(span) = self.proc_tracer.rx.try_recv() {
            self.span_log.push(span);
            received = true;
        }
        if received && self.drawer.is_open() {
            let all = self.all_live_spans();
            self.drawer.refresh_data(&all);
            self.frame_changed();
        }
    }

    pub(super) fn all_live_spans(&self) -> Vec<AppSpan> {
        let mut all = self.span_log.recent();
        all.extend(self.proc_tracer.active_spans());
        all
    }

    pub(crate) fn spawn(
        &mut self,
        argv: &[String],
        cwd: Option<&Path>,
        env: Option<&BTreeMap<String, String>>,
    ) -> io::Result<u32> {
        let (program, args) = argv
            .split_first()
            .filter(|(program, _)| !program.is_empty())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "cmd must include an executable")
            })?;
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::from(io::stderr()))
            .stderr(Stdio::inherit())
            .process_group(0);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        if let Some(env) = env {
            command.envs(env);
        }
        // A pre-opened Wayland connection or X11 display would bypass our isolated socket.
        command
            .env_remove("WAYLAND_SOCKET")
            .env_remove("DISPLAY")
            .env("WAYLAND_DISPLAY", &self.wayland_display)
            .env("XDG_RUNTIME_DIR", &self.runtime_dir);
        // X11 apps find Xwayland through DISPLAY. Without it they must not inherit one that
        // points somewhere else.
        match self.x_display {
            Some(display) => command.env("DISPLAY", format!(":{display}")),
            None => command.env_remove("DISPLAY"),
        };
        // Auto-wire standard OpenTelemetry OTLP/HTTP endpoint into every workspace child
        // so any OTel-instrumented app/server/test runner streams spans straight to the WM flamechart.
        if self.view_port > 0 {
            let endpoint = format!("http://127.0.0.1:{}/v1/traces", self.view_port);
            command
                .env("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", &endpoint)
                .env("OTEL_EXPORTER_OTLP_ENDPOINT", format!("http://127.0.0.1:{}", self.view_port))
                .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json");
        }
        if std::env::var("LANG").map_or(true, |v| v.is_empty() || v == "C" || v == "POSIX") {
            command.env("LANG", "C.UTF-8");
        }
        let child = command.spawn()?;
        let pid = child.id();
        self.children.push((pid as i32, child));
        Ok(pid)
    }

    pub(crate) fn time(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    pub(crate) fn flush_input(&mut self) {
        let _ = self.display.flush_clients();
    }

    /// For a transient dialog window, the id of the window it belongs to (its xdg parent).
    pub(super) fn dialog_parent(&self, id: u64) -> Option<u64> {
        let dialog = &self.windows.iter().find(|w| w.id == id)?.surface;
        self.windows.iter().find(|w| dialog.is_dialog_of(&w.surface)).map(|w| w.id)
    }

    pub(super) fn mapped(&self, surface: &surface::WindowSurface) -> bool {
        surface.alive() && self.pixels.contains_key(&surface.wl_surface().id())
    }

    pub(super) fn window(&self, id: u64) -> Result<&Window, String> {
        self.windows
            .iter()
            .find(|window| window.id == id && self.mapped(&window.surface))
            .ok_or_else(|| format!("window {id} is not mapped"))
    }

    pub(super) fn windows(&self) -> Vec<WindowInfo> {
        let mut out: Vec<WindowInfo> = self
            .windows
            .iter()
            .filter(|window| self.mapped(&window.surface))
            .map(|window| {
                let (title, app_id) = window.surface.title_and_app();
                let Rect { x, y, width, height } = window.shown;
                WindowInfo {
                    id: window.id,
                    title,
                    app_id,
                    x,
                    y,
                    width,
                    height,
                    focused: self.focused == Some(window.id),
                    surface_rev: window.surface_rev,
                    workspace: window.workspace,
                    label: window.meta.label.clone(),
                    agent_id: window.meta.agent_id.clone(),
                    status: window.meta.status.clone(),
                    docked: window.meta.docked,
                    floating: window.surface.is_dialog(),
                    off_screen: window.off_screen,
                }
            })
            .collect();
        if let Some(tab) = self.drawer.tab {
            let dr = self.drawer_rect();
            out.push(WindowInfo {
                id: NATIVE_DRAWER_ID,
                title: Some(tab.title().into()),
                app_id: Some("agent-wm-drawer".into()),
                x: dr.x,
                y: dr.y,
                width: dr.width,
                height: dr.height,
                focused: false,
                surface_rev: self.drawer.rev,
                workspace: self.active_workspace,
                label: Some(tab.title().into()),
                agent_id: None,
                status: Some("running".into()),
                docked: true,
                floating: false,
                off_screen: false,
            });
        }
        out
    }
}

pub(super) fn add_points(a: Point<i32, Logical>, b: Point<i32, Logical>) -> Point<i32, Logical> {
    (a.x.saturating_add(b.x), a.y.saturating_add(b.y)).into()
}

fn write_shell_hook_rc(runtime_dir: &Path) -> PathBuf {
    let path = runtime_dir.join("harness-shell-hook.sh");
    let script = r#"[ -f "$HOME/.bashrc" ] && source "$HOME/.bashrc"
__AH_CMD=""
__AH_START_MS=0
__ah_preexec() {
  case "$BASH_COMMAND" in
    __ah_precmd*|__ah_preexec*) return ;;
  esac
  if [ -z "$__AH_CMD" ]; then
    __AH_CMD="$BASH_COMMAND"
    __AH_START_MS=$(date +%s%3N 2>/dev/null || echo 0)
  fi
}
__ah_precmd() {
  local rc=$?
  if [ -n "$__AH_CMD" ] && [ "${__AH_START_MS:-0}" -gt 0 ]; then
    local end_ms
    end_ms=$(date +%s%3N 2>/dev/null || echo 0)
    local dur=$(( end_ms - __AH_START_MS ))
    [ "$dur" -lt 0 ] && dur=0
    local ok="true"
    [ "$rc" -ne 0 ] && ok="false"
    local bin="${__AH_CMD%% *}"
    bin="${bin##*/}"
    [ -z "$bin" ] && bin="cmd"
    if command -v harness-hook >/dev/null 2>&1; then
      ( harness-hook emit-span "win:Terminal" "proc" "cmd:${bin}" "$bin" "$dur" --ok "$ok" --detail "${__AH_CMD} (exit ${rc})" >/dev/null 2>&1 & )
    fi
  fi
  __AH_CMD=""
  __AH_START_MS=0
}
PROMPT_COMMAND="__ah_precmd${PROMPT_COMMAND:+; $PROMPT_COMMAND}"
trap '__ah_preexec' DEBUG
"#;
    let _ = std::fs::write(&path, script);
    path
}

pub(super) fn signal_group(group: i32, signal: i32) -> bool {
    // Every group was created by Command::process_group and has a positive ID.
    (unsafe { libc::kill(-group, signal) }) == 0
        || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

impl Drop for State {
    fn drop(&mut self) {
        for (group, _) in &self.children {
            signal_group(*group, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        while !self.children.is_empty() && Instant::now() < deadline {
            self.children.retain_mut(|(group, child)| {
                !matches!(child.try_wait(), Ok(Some(_))) || signal_group(*group, 0)
            });
            if !self.children.is_empty() {
                thread::sleep(Duration::from_millis(10));
            }
        }
        for (group, child) in &mut self.children {
            signal_group(*group, libc::SIGKILL);
            let _ = child.wait();
        }
    }
}
