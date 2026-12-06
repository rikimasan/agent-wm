//! Runs Xwayland beside the desktop, so apps that only speak X11 can open windows on it.
//! What happens to those windows is in `state::xwayland`.

use std::{os::unix::io::OwnedFd, process::Stdio};

use smithay::{
    reexports::{
        calloop::LoopHandle,
        wayland_server::{protocol::wl_surface::WlSurface, DisplayHandle},
    },
    utils::{Logical, Rectangle},
    wayland::{
        selection::SelectionTarget,
        xwayland_shell::{XWaylandShellHandler, XWaylandShellState},
    },
    xwayland::{
        xwm::{Reorder, ResizeEdge, XwmId},
        X11Surface, X11Wm, XWayland, XWaylandEvent, XwmHandler,
    },
};

use crate::Runtime;

/// Starts Xwayland. A desktop without it installed carries on, and X11 apps fail to start
/// there as they would on any Wayland-only system.
pub(crate) fn start(handle: &LoopHandle<'static, Runtime>, display: &DisplayHandle) {
    // X servers put their sockets here. A full system creates it at boot, world-writable and
    // sticky like /tmp; a bare container may not have it.
    let sockets = std::path::Path::new("/tmp/.X11-unix");
    if !sockets.exists() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let made = std::fs::DirBuilder::new()
            .mode(0o1777)
            .create(sockets)
            .and_then(|()| std::fs::set_permissions(sockets, std::fs::Permissions::from_mode(0o1777)));
        if let Err(error) = made {
            eprintln!("agent-wm: X11 apps are unavailable, cannot create {}: {error}", sockets.display());
            return;
        }
    }
    let spawned = XWayland::spawn(
        display,
        None,
        std::iter::empty::<(String, String)>(),
        true,
        Stdio::null(),
        Stdio::null(),
        |_| (),
    );
    let (xwayland, client) = match spawned {
        Ok(started) => started,
        Err(error) => {
            eprintln!("agent-wm: X11 apps are unavailable, Xwayland did not start: {error}");
            return;
        }
    };
    let wm_handle = handle.clone();
    let inserted = handle.insert_source(xwayland, move |event, _, runtime| match event {
        XWaylandEvent::Ready { x11_socket, display_number } => {
            match X11Wm::start_wm(wm_handle.clone(), x11_socket, client.clone()) {
                Ok(wm) => runtime.state.xwayland_ready(wm, display_number),
                Err(error) => eprintln!("agent-wm: X11 apps are unavailable, cannot manage their windows: {error}"),
            }
        }
        XWaylandEvent::Error => {
            eprintln!("agent-wm: X11 apps are unavailable, Xwayland failed to start");
            runtime.state.xwayland_stopped();
        }
    });
    if let Err(error) = inserted {
        eprintln!("agent-wm: X11 apps are unavailable: {error}");
    }
}

// The X11 connection is served by the event loop, whose data is the whole runtime; everything
// it reports is the desktop state's to handle.
impl XWaylandShellHandler for Runtime {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        self.state.xwayland_shell_state()
    }
    fn surface_associated(&mut self, xwm: XwmId, surface: WlSurface, window: X11Surface) {
        self.state.surface_associated(xwm, surface, window);
    }
}

impl XwmHandler for Runtime {
    fn xwm_state(&mut self, xwm: XwmId) -> &mut X11Wm {
        self.state.xwm_state(xwm)
    }
    fn new_window(&mut self, xwm: XwmId, window: X11Surface) {
        self.state.new_window(xwm, window);
    }
    fn new_override_redirect_window(&mut self, xwm: XwmId, window: X11Surface) {
        self.state.new_override_redirect_window(xwm, window);
    }
    fn map_window_request(&mut self, xwm: XwmId, window: X11Surface) {
        self.state.map_window_request(xwm, window);
    }
    fn map_window_notify(&mut self, xwm: XwmId, window: X11Surface) {
        self.state.map_window_notify(xwm, window);
    }
    fn mapped_override_redirect_window(&mut self, xwm: XwmId, window: X11Surface) {
        self.state.mapped_override_redirect_window(xwm, window);
    }
    fn unmapped_window(&mut self, xwm: XwmId, window: X11Surface) {
        self.state.unmapped_window(xwm, window);
    }
    fn destroyed_window(&mut self, xwm: XwmId, window: X11Surface) {
        self.state.destroyed_window(xwm, window);
    }
    fn configure_request(
        &mut self,
        xwm: XwmId,
        window: X11Surface,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        reorder: Option<Reorder>,
    ) {
        self.state.configure_request(xwm, window, x, y, w, h, reorder);
    }
    fn configure_notify(&mut self, xwm: XwmId, window: X11Surface, geometry: Rectangle<i32, Logical>, above: Option<u32>) {
        self.state.configure_notify(xwm, window, geometry, above);
    }
    fn resize_request(&mut self, xwm: XwmId, window: X11Surface, button: u32, edge: ResizeEdge) {
        self.state.resize_request(xwm, window, button, edge);
    }
    fn move_request(&mut self, xwm: XwmId, window: X11Surface, button: u32) {
        self.state.move_request(xwm, window, button);
    }
    fn send_selection(&mut self, xwm: XwmId, selection: SelectionTarget, mime_type: String, fd: OwnedFd) {
        self.state.send_selection(xwm, selection, mime_type, fd);
    }
    fn allow_selection_access(&mut self, xwm: XwmId, selection: SelectionTarget) -> bool {
        self.state.allow_selection_access(xwm, selection)
    }
    fn new_selection(&mut self, xwm: XwmId, selection: SelectionTarget, mime_types: Vec<String>) {
        self.state.new_selection(xwm, selection, mime_types);
    }
    fn cleared_selection(&mut self, xwm: XwmId, selection: SelectionTarget) {
        self.state.cleared_selection(xwm, selection);
    }
    fn disconnected(&mut self, xwm: XwmId) {
        self.state.disconnected(xwm);
    }
}
