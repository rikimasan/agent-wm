use std::{
    fs::File,
    io::{self, Write},
    os::fd::{AsRawFd, OwnedFd},
    sync::Arc,
    thread,
    time::Instant,
};

use smithay::{
    delegate_compositor, delegate_data_device, delegate_output, delegate_seat, delegate_shm,
    delegate_xdg_decoration, delegate_xdg_shell,
    desktop::{find_popup_root_surface, PopupKeyboardGrab, PopupKind, PopupPointerGrab},
    input::{pointer::Focus, Seat, SeatHandler, SeatState},
    reexports::{
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1, shell::server::xdg_toplevel,
        },
        wayland_server::{
            protocol::{wl_buffer::WlBuffer, wl_output, wl_seat::WlSeat, wl_surface::WlSurface},
            Client, Resource,
        },
    },
    utils::{Point, Serial, Transform},
    wayland::{
        buffer::BufferHandler,
        compositor::{
            with_states, BufferAssignment, CompositorClientState, CompositorHandler,
            CompositorState, Damage, SurfaceAttributes,
        },
        output::OutputHandler,
        selection::{
            data_device::{
                set_data_device_focus, ClientDndGrabHandler, DataDeviceHandler, DataDeviceState,
                ServerDndGrabHandler,
            },
            SelectionHandler, SelectionTarget,
        },
        shell::xdg::{
            decoration::XdgDecorationHandler, PopupSurface, PositionerState, ToplevelSurface,
            XdgShellHandler, XdgShellState,
        },
        shm::{ShmHandler, ShmState},
    },
};

use crate::{
    layout::{Rect, SizeMismatch, WindowMeta},
    render::Pixels,
    rows, rpc,
};

use super::surface::WindowSurface;
use super::HeldClipboard;
use smithay::wayland::selection::SelectionSource;
use super::{add_points, ClientState, Stale, State, SurfacePixels, Window};

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        if let Some(xwayland) = client.get_data::<smithay::xwayland::XWaylandClientData>() {
            return &xwayland.compositor_state;
        }
        &client.get_data::<ClientState>().unwrap().compositor
    }

    fn commit(&mut self, surface: &WlSurface) {
        self.popups.commit(surface);
        if Self::is_xwayland_surface(surface) {
            self.x11_surface_seen(surface);
        }
        let id = surface.id();
        let previously_mapped = self.pixels.contains_key(&id);
        let top = self
            .windows
            .iter()
            .find(|window| window.surface.wl_surface() == surface)
            .map(|window| (window.id, window.surface.clone()));
        let popup = self
            .shell
            .popup_surfaces()
            .iter()
            .find(|popup| popup.wl_surface() == surface)
            .cloned();

        let (damage, assignment, scale, transform, delta, callbacks) = with_states(surface, |states| {
            let mut cache = states.cached_state.get::<SurfaceAttributes>();
            let attrs = cache.current();
            (
                std::mem::take(&mut attrs.damage),
                attrs.buffer.take(),
                attrs.buffer_scale.max(1),
                Transform::from(attrs.buffer_transform),
                attrs.buffer_delta.take().unwrap_or_default(),
                std::mem::take(&mut attrs.frame_callbacks),
            )
        });
        let removed = matches!(assignment, Some(BufferAssignment::Removed));
        let previous_offset = self
            .pixels
            .get(&id)
            .map_or_else(Point::default, |pixels| pixels.offset);
        let offset = add_points(previous_offset, delta);
        // The part of the surface (its own coordinates) that was redrawn, when only a part was.
        let mut redrawn: Option<Vec<Rect>> = None;
        match assignment {
            Some(BufferAssignment::NewBuffer(buffer)) => {
                let configured = top.as_ref().is_none_or(|(_, top)| top.ensure_configured())
                    && popup.as_ref().is_none_or(PopupSurface::ensure_configured);
                // A buffer that differs from the last only where the app says: take just that.
                let parts = damaged_parts(&damage, scale).filter(|_| configured && delta == Point::default());
                if let (Some(parts), Some(known)) = (parts, self.pixels.get_mut(&id)) {
                    let same_kind = known.scale == scale && known.transform == transform && transform == Transform::Normal;
                    let taken: Option<Vec<Rect>> =
                        same_kind.then(|| parts.iter().map(|part| known.pixels.update_from(&buffer, *part)).collect()).flatten();
                    if let Some(taken) = taken {
                        if check_damage() && Pixels::copy_from(&buffer).is_some_and(|whole| !whole.same_as(&known.pixels)) {
                            eprintln!("agent-wm: damage check: surface {id} changed outside its damage {taken:?}");
                        }
                        let down = |v: i32| v.div_euclid(scale);
                        let up = |v: i32| (v + scale - 1).div_euclid(scale);
                        redrawn = Some(
                            taken
                                .iter()
                                .map(|p| Rect { x: down(p.x), y: down(p.y), width: up(p.x + p.width) - down(p.x), height: up(p.y + p.height) - down(p.y) })
                                .collect(),
                        );
                    }
                }
                let copied = (configured && redrawn.is_none()).then(|| Pixels::copy_from(&buffer)).flatten();
                buffer.release();
                if redrawn.is_some() {
                } else if let Some(pixels) = copied.filter(|pixels| {
                    let size = pixels.logical_size(scale, transform);
                    size.w > 0 && size.h > 0
                }) {
                    self.pixels.insert(
                        id.clone(),
                        SurfacePixels {
                            pixels,
                            scale,
                            transform,
                            offset,
                        },
                    );
                }
            }
            Some(BufferAssignment::Removed) => {
                self.pixels.remove(&id);
            }
            None => {
                if let Some(pixels) = self.pixels.get_mut(&id) {
                    let size = pixels.pixels.logical_size(scale, transform);
                    if size.w > 0 && size.h > 0 {
                        pixels.scale = scale;
                        pixels.transform = transform;
                        pixels.offset = offset;
                    }
                }
            }
        }
        let mapped = self.pixels.contains_key(&id);
        if mapped && !previously_mapped {
            self.output.enter(surface);
        } else if previously_mapped && !mapped {
            self.output.leave(surface);
        }

        if let Some((window_id, top)) = top {
            let mut win_label = String::new();
            let stale = self.window_damage(window_id, surface, redrawn.as_deref());
            if let Some(window) = self.windows.iter_mut().find(|w| w.id == window_id) {
                window.changed(stale);
                win_label = window.meta.label.clone().unwrap_or_else(|| format!("win-{window_id}"));
            }
            if let Some((start_ms, started, op_name)) = self.pending_input.remove(&window_id) {
                let dur_ms = started.elapsed().as_millis() as u64;
                if (1..=30_000).contains(&dur_ms) {
                    self.span_seq = self.span_seq.saturating_add(1);
                    let span = harness_core::spans::AppSpan {
                        id: format!("ui-{}-{}", window_id, self.span_seq),
                        parent_id: None,
                        source: format!("ui:{win_label}"),
                        kind: "app".into(),
                        category: format!("ui:respond:{op_name}"),
                        name: format!("{win_label} frame"),
                        detail: format!("{op_name} -> Wayland commit in {dur_ms}ms"),
                        start_ms,
                        end_ms: start_ms.saturating_add(dur_ms),
                        dur_ms,
                        ok: true,
                        pid: None,
                        tokens: None,
                    };
                    self.span_log.push(span);
                }
            }
            // Focus first, then lay out: relayout scrolls the *focused* window into view, so the
            // other order left newly opened windows (e.g. an editor launched from the Menu)
            // off-screen while they had keyboard focus.
            if removed && previously_mapped {
                top.unmapped();
                self.restore_focus();
                self.relayout();
            } else if top.awaits_first_size() {
                // Dialogs (Save As, confirmations) pick their natural size; they float.
                let place = if top.is_dialog() { None } else { self.first_place(window_id) };
                top.send_first_size(place);
            }
            // A floating dialog that resized itself (GTK often commits a larger first buffer,
            // then its natural size) must be re-placed, or it keeps a stale, oversized frame.
            if mapped && previously_mapped && top.is_dialog() {
                let rect = self.windows.iter().find(|w| w.id == window_id).map(|w| w.rect);
                let size = self.natural_size(surface);
                if let (Some(r), Some(sz)) = (rect, size) {
                    if sz != (r.width, r.height) {
                        self.relayout();
                    }
                }
            }
            // A window in a row that changes the least size it can be drawn at may need more room,
            // or free some (apps often state their minimum only after their first frame).
            if mapped && previously_mapped && !top.is_dialog() {
                let min = top.min_size();
                let known = self.windows.iter_mut().find(|w| w.id == window_id).map(|w| std::mem::replace(&mut w.min_size, min));
                if known.is_some_and(|known| known != min) {
                    self.relayout();
                }
            }
            if mapped && !previously_mapped {
                self.ever_mapped = true;
                self.focus_mapped(window_id);
                self.relayout();
            }
            if mapped {
                self.note_size_mismatch(window_id, &top);
            }
        } else if let Some(popup) = popup {
            if let Some(root) = popup.get_parent_surface() {
                if let Some(window) = self
                    .windows
                    .iter_mut()
                    .find(|w| w.surface.wl_surface() == &root)
                {
                    window.changed(Stale::Nothing);
                }
            }
            if removed && previously_mapped {
                popup.reset_initial_configure_sent();
            } else if !popup.is_initial_configure_sent() {
                let _ = popup.send_configure();
            }
        } else {
            // Subsurface commit (e.g. Chromium compositor subsurfaces) -> bump owning window rev
            // and settle any pending input-to-commit responsiveness span.
            let mut cur = Some(surface.clone());
            let mut owner: Option<(u64, String)> = None;
            while let Some(s) = cur {
                let owner_id = self.windows.iter().find(|w| w.surface.wl_surface() == &s).map(|w| w.id);
                let stale = owner_id.map_or(Stale::All, |id| self.window_damage(id, surface, redrawn.as_deref()));
                if let Some(window) = self.windows.iter_mut().find(|w| w.surface.wl_surface() == &s) {
                    window.changed(stale);
                    let lbl = window.meta.label.clone().unwrap_or_else(|| format!("win-{}", window.id));
                    owner = Some((window.id, lbl));
                    break;
                }
                cur = smithay::wayland::compositor::get_parent(&s);
            }
            if let Some((window_id, win_label)) = owner {
                if let Some((start_ms, started, op_name)) = self.pending_input.remove(&window_id) {
                    let dur_ms = started.elapsed().as_millis() as u64;
                    if (1..=30_000).contains(&dur_ms) {
                        self.span_seq = self.span_seq.saturating_add(1);
                        let span = harness_core::spans::AppSpan {
                            id: format!("ui-{}-{}", window_id, self.span_seq),
                            parent_id: None,
                            source: format!("ui:{win_label}"),
                            kind: "app".into(),
                            category: format!("ui:respond:{op_name}"),
                            name: format!("{win_label} frame"),
                            detail: format!("{op_name} -> Wayland subsurface commit in {dur_ms}ms"),
                            start_ms,
                            end_ms: start_ms.saturating_add(dur_ms),
                            dur_ms,
                            ok: true,
                            pid: None,
                            tokens: None,
                        };
                        self.span_log.push(span);
                    }
                }
            }
        }

        self.frame_changed();
        self.last_commit = Instant::now();
        let time = self.time();
        for callback in callbacks {
            callback.done(time);
        }
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        if self.pixels.remove(&surface.id()).is_some() {
            self.output.leave(surface);
            self.frame_changed();
            if self
                .windows
                .iter()
                .any(|window| window.surface.wl_surface() == surface)
            {
                self.relayout();
                self.restore_focus();
            }
        }
    }
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _: &WlBuffer) {}
}

impl OutputHandler for State {}

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.shell
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let client_pid = surface
            .wl_surface()
            .client()
            .and_then(|c| c.get_credentials(&self.display).ok())
            .map(|cred| cred.pid as u32);

        // Its size is decided when it asks for its first configure (see `commit`): only then is
        // it known whether it is a dialog, which picks its own size.
        surface.with_pending_state(|pending| {
            pending.states.set(xdg_toplevel::State::Activated);
        });
        self.add_window(WindowSurface::Xdg(surface), client_pid);
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        surface.with_pending_state(|state| {
            state.positioner = positioner;
            state.geometry = positioner.get_geometry();
        });
        self.popup_order
            .insert(surface.wl_surface().id(), self.next_popup_id);
        self.next_popup_id += 1;
        let _ = self.popups.track_popup(surface.into());
    }

    fn grab(&mut self, surface: PopupSurface, seat: WlSeat, serial: Serial) {
        if Seat::from_resource(&seat).as_ref() != Some(&self.seat) {
            return;
        }
        let kind = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        let Ok(grab) = self.popups.grab_popup(root, kind, &self.seat, serial) else {
            return;
        };
        let keyboard = self.keyboard.clone();
        let pointer = self.pointer.clone();
        keyboard.set_focus(self, grab.current_grab(), serial);
        keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        self.popup_grab = Some(grab);
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        surface.with_pending_state(|state| {
            state.positioner = positioner;
            state.geometry = positioner.get_geometry();
        });
        surface.send_repositioned(token);
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        self.set_mode(surface, xdg_toplevel::State::Maximized, true, None);
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        self.set_mode(surface, xdg_toplevel::State::Maximized, false, None);
    }

    fn fullscreen_request(
        &mut self,
        surface: ToplevelSurface,
        output: Option<wl_output::WlOutput>,
    ) {
        self.set_mode(surface, xdg_toplevel::State::Fullscreen, true, output);
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        self.set_mode(surface, xdg_toplevel::State::Fullscreen, false, None);
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        let wl = surface.wl_surface();
        let was_mapped = self.pixels.remove(&wl.id()).is_some();
        self.output.leave(wl);
        let gone = WindowSurface::Xdg(surface.clone());
        self.windows.retain(|window| window.surface != gone);
        if was_mapped {
            self.relayout();
        }
        self.restore_focus();
    }

    fn popup_destroyed(&mut self, surface: PopupSurface) {
        let wl = surface.wl_surface();
        self.pixels.remove(&wl.id());
        self.popup_order.remove(&wl.id());
        self.output.leave(wl);
        self.refresh_popup_focus();
        self.frame_changed();
    }

    fn app_id_changed(&mut self, _: ToplevelSurface) {
        self.viewer_dirty = true;
    }
    fn title_changed(&mut self, _: ToplevelSurface) {
        self.viewer_dirty = true;
    }
}

impl State {
    /// Starts tracking a new window of either kind, in the row of the spawn it came from.
    pub(super) fn add_window(&mut self, surface: WindowSurface, client_pid: Option<u32>) -> u64 {
        // Match against pending spawns by PID ancestry (falls back to first pending spawn).
        let pending_idx = client_pid.and_then(|cpid| {
            self.pending_spawns
                .iter()
                .position(|p| rows::pid_descends_from(cpid, p.pid))
        });
        let (meta, workspace) = if let Some(idx) = pending_idx {
            let p = self.pending_spawns.remove(idx);
            (p.meta, p.workspace)
        } else {
            (WindowMeta::default(), self.active_workspace)
        };

        let rect = Rect::full(self.size);
        let id = self.next_window_id;
        self.next_window_id += 1;
        self.windows.push(Window {
            id,
            surface,
            rect,
            shown: rect,
            surface_rev: 1,
            stale: Stale::All,
            meta,
            pid: client_pid,
            workspace,
            width_fraction: 0.0,
            size_mismatch: None,
            size_mismatch_since: None,
            min_size: (0, 0),
            off_screen: false,
        });
        id
    }

    /// Records when a window stops filling the space it was given, or starts again differently.
    /// Compares what the window drew with the size it had acknowledged by then, so one that is
    /// still catching up with a new size is not counted.
    fn note_size_mismatch(&mut self, window_id: u64, top: &WindowSurface) {
        // A window given no size (a floating dialog) chooses its own. And while a different
        // size is on its way to the window, what it drew at the old one says nothing about
        // where it will end up.
        let Some(given) = top.settled_size() else { return };
        let surface = top.wl_surface();
        let Some(drawn) = self.natural_size(surface) else { return };
        let found = SizeMismatch::of(given, drawn, top.min_size());
        let Some(window) = self.windows.iter_mut().find(|w| w.id == window_id) else { return };
        if window.size_mismatch == found {
            return;
        }
        window.size_mismatch = found;
        let now = harness_core::now_ms();
        let label = window.meta.label.clone().unwrap_or_else(|| format!("win-{window_id}"));
        let Some(found) = found else {
            // It fits again. Saying so, and after how long, tells a frame drawn late (an app
            // catching up with a new size) from a window left cut off.
            let since = window.size_mismatch_since.take().unwrap_or(now);
            self.record_wm_span("wm:size-mismatch-end", &label, String::new(), since, now.saturating_sub(since), true);
            return;
        };
        window.size_mismatch_since.get_or_insert(now);
        let title = top.title_and_app().0;
        let detail = format!("{}: {}", title.unwrap_or_default(), found.describe());
        self.record_wm_span("wm:size-mismatch", &label, detail, now, 0, !found.hides_content());
    }

    fn set_mode(
        &self,
        surface: ToplevelSurface,
        mode: xdg_toplevel::State,
        enable: bool,
        output: Option<wl_output::WlOutput>,
    ) {
        let shown = WindowSurface::Xdg(surface.clone());
        let Some(window) = self.windows.iter().find(|window| window.surface == shown) else {
            return;
        };
        let enable = enable && !self.is_tiled();
        surface.with_pending_state(|state| {
            if enable {
                state.states.set(mode);
            } else {
                state.states.unset(mode);
            }
            if mode == xdg_toplevel::State::Fullscreen {
                state.fullscreen_output = if enable { output } else { None };
            }
            state.size = Some((window.rect.width, window.rect.height).into());
        });
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }
}

impl XdgDecorationHandler for State {
    fn new_decoration(&mut self, surface: ToplevelSurface) {
        self.unset_mode(surface);
    }
    fn request_mode(&mut self, surface: ToplevelSurface, _: zxdg_toplevel_decoration_v1::Mode) {
        self.unset_mode(surface);
    }
    fn unset_mode(&mut self, surface: ToplevelSurface) {
        surface.with_pending_state(|state| {
            state.decoration_mode = Some(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        });
        if surface.is_initial_configure_sent() {
            surface.send_pending_configure();
        }
    }
}

impl SeatHandler for State {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        set_data_device_focus(&self.display, seat, focused.and_then(Resource::client));
    }
}

impl SelectionHandler for State {
    type SelectionUserData = HeldClipboard;

    /// A Wayland app copied something: X11 apps are told it is there to paste.
    fn new_selection(&mut self, target: SelectionTarget, source: Option<SelectionSource>, _: Seat<Self>) {
        self.x11_offer_selection(target, source.map(|source| source.mime_types()));
    }

    /// A Wayland app pastes what the desktop holds.
    fn send_selection(&mut self, target: SelectionTarget, mime_type: String, fd: OwnedFd, _: Seat<Self>, held: &HeldClipboard) {
        match held {
            HeldClipboard::Text(text) => send_text(text.clone(), fd),
            HeldClipboard::X11 => self.x11_fetch_selection(target, mime_type, fd),
        }
    }
}

/// Writes held text to whoever is pasting, off the main thread: the reader sets the pace.
pub(super) fn send_text(text: Arc<str>, fd: OwnedFd) {
    let _ = thread::Builder::new()
        .name("agent-wm-clipboard".into())
        .spawn(move || {
            let _ = write_selection(File::from(fd), text.as_bytes());
        });
}

fn write_selection(mut file: File, mut bytes: &[u8]) -> io::Result<()> {
    let fd = file.as_raw_fd();
    // A client is responsible for reading its end of the transfer before the deadline.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let deadline = Instant::now() + rpc::CLIPBOARD_TIMEOUT;
    let mut ready = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    while !bytes.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "clipboard reader timed out",
            ));
        }
        match file.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => bytes = &bytes[count..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                // The descriptor is owned by this thread and the pollfd is valid for one entry.
                if unsafe { libc::poll(&mut ready, 1, remaining.as_millis().max(1) as i32) } < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

impl DataDeviceHandler for State {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device
    }
}

impl ClientDndGrabHandler for State {}
impl ServerDndGrabHandler for State {}

delegate_compositor!(State);
delegate_data_device!(State);
delegate_output!(State);
delegate_seat!(State);
delegate_shm!(State);
delegate_xdg_decoration!(State);
delegate_xdg_shell!(State);

/// The rectangles (buffer pixels) an app says it redrew, if it said.
fn damaged_parts(damage: &[Damage], scale: i32) -> Option<Vec<Rect>> {
    let parts: Vec<Rect> = damage
        .iter()
        .map(|item| match item {
            Damage::Buffer(r) => Rect { x: r.loc.x, y: r.loc.y, width: r.size.w, height: r.size.h },
            Damage::Surface(r) => Rect {
                x: r.loc.x.saturating_mul(scale),
                y: r.loc.y.saturating_mul(scale),
                width: r.size.w.saturating_mul(scale),
                height: r.size.h.saturating_mul(scale),
            },
        })
        .collect();
    (!parts.is_empty()).then_some(parts)
}

/// Whether to check every partial update against a full one (`AGENT_WM_CHECK_DAMAGE=1`), and
/// say on stderr when they differ. For finding apps or code that get damage wrong.
pub(super) fn check_damage() -> bool {
    static CHECK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CHECK.get_or_init(|| std::env::var_os("AGENT_WM_CHECK_DAMAGE").is_some())
}
