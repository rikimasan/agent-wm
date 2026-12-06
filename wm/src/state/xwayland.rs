//! Apps that speak X11, the protocol before Wayland (GIMP 2, xterm, most older software).
//! Xwayland runs them and draws each of their windows on a Wayland surface; this makes the
//! desktop their window manager, so those windows take a place in a row like any other.

use std::os::unix::io::OwnedFd;

use smithay::{
    reexports::wayland_server::{protocol::wl_surface::WlSurface, Resource},
    utils::{Logical, Rectangle},
    wayland::{
        selection::{
            data_device::{
                clear_data_device_selection, current_data_device_selection_userdata,
                request_data_device_client_selection, set_data_device_selection,
            },
            SelectionTarget,
        },
        xwayland_shell::{XWaylandShellHandler, XWaylandShellState},
    },
    xwayland::{
        xwm::{Reorder, ResizeEdge, XwmId},
        X11Surface, X11Wm, XWaylandClientData, XwmHandler,
    },
};

use super::{surface::WindowSurface, wayland::send_text, HeldClipboard, State};

impl State {
    /// Xwayland is up on X display `display`: apps started from now on can reach it.
    pub(crate) fn xwayland_ready(&mut self, wm: X11Wm, display: u32) {
        self.xwm = Some(wm);
        self.x_display = Some(display);
    }

    /// Xwayland is gone, and every window it was showing with it.
    pub(crate) fn xwayland_stopped(&mut self) {
        self.xwm = None;
        self.x_display = None;
        self.x11_waiting.clear();
        self.x11_unowned.clear();
        self.x11_menus.clear();
        let before = self.windows.len();
        self.windows.retain(|window| !matches!(window.surface, WindowSurface::X11 { .. }));
        if self.windows.len() != before {
            self.relayout();
            self.restore_focus();
        }
    }

    pub(super) fn is_xwayland_surface(surface: &WlSurface) -> bool {
        surface.client().is_some_and(|client| client.get_data::<XWaylandClientData>().is_some())
    }

    /// Notes a surface Xwayland drew on that no window owns yet, then pairs what can be paired.
    pub(super) fn x11_surface_seen(&mut self, surface: &WlSurface) {
        if let Some(menu) = self.x11_menus.iter().find(|(_, drawn_on)| drawn_on == surface).map(|(menu, _)| menu.clone()) {
            // A menu redrew: its app's window is what viewers watch for changes.
            let owner = self.x11_menu_owner(&menu);
            if let Some(window) = self.windows.iter_mut().find(|w| Some(w.id) == owner) {
                window.surface_rev = window.surface_rev.saturating_add(1);
            }
            self.frame_changed();
            return;
        }
        let owned = self.windows.iter().any(|window| window.surface.wl_surface() == surface);
        if !owned && !self.x11_unowned.contains(surface) {
            self.x11_unowned.push(surface.clone());
        }
        self.pair_x11_windows();
    }

    /// Gives each X11 window that asked to be shown the surface Xwayland draws it on, once
    /// both are known. They arrive on different connections, in either order.
    pub(super) fn pair_x11_windows(&mut self) {
        self.x11_unowned.retain(|surface| surface.is_alive());
        self.x11_waiting.retain(X11Surface::alive);
        let pairs: Vec<(X11Surface, WlSurface)> = self
            .x11_waiting
            .iter()
            .filter_map(|window| {
                // Xwayland 23.1 and later pair through a Wayland protocol, and smithay then
                // knows the surface. Older ones only name the surface's id over X11.
                let surface = window.wl_surface().or_else(|| {
                    let id = window.wl_surface_id()?;
                    self.x11_unowned.iter().find(|surface| surface.id().protocol_id() == id).cloned()
                })?;
                Some((window.clone(), surface))
            })
            .collect();
        for (window, surface) in pairs {
            self.x11_window_paired(window, surface);
        }
    }

    fn x11_window_paired(&mut self, window: X11Surface, surface: WlSurface) {
        self.x11_waiting.retain(|waiting| waiting != &window);
        self.x11_unowned.retain(|unowned| unowned != &surface);
        if self.windows.iter().any(|known| known.surface.wl_surface() == &surface) {
            return;
        }
        if window.is_override_redirect() {
            self.x11_menus.push((window, surface));
            self.frame_changed();
            return;
        }
        let pid = window.pid();
        let already_drawn = self.pixels.contains_key(&surface.id());
        let id = self.add_window(WindowSurface::X11 { window, surface }, pid);
        // Its size is decided now, before it draws: X11 has no step where a window asks first.
        if let Some((rect, alone)) = self.first_place(id) {
            if let Some(added) = self.windows.iter().find(|w| w.id == id) {
                added.surface.place_tiled(rect, alone);
            }
        }
        if already_drawn {
            self.ever_mapped = true;
            self.focus_mapped(id);
            self.relayout();
        }
    }

    /// The app window a menu belongs to: the one it names, else one of the same program, else
    /// the X11 window in use.
    pub(super) fn x11_menu_owner(&self, menu: &X11Surface) -> Option<u64> {
        let x11 = |pick: &dyn Fn(&X11Surface, u64) -> bool| {
            self.windows.iter().find_map(|w| match &w.surface {
                WindowSurface::X11 { window, .. } if pick(window, w.id) => Some(w.id),
                _ => None,
            })
        };
        let named = menu.is_transient_for();
        x11(&|window, _| named == Some(window.window_id()))
            .or_else(|| x11(&|window, id| self.focused == Some(id) && window.pid() == menu.pid()))
            .or_else(|| x11(&|window, _| menu.pid().is_some() && window.pid() == menu.pid()))
            .or_else(|| x11(&|_, id| self.focused == Some(id)))
    }

    fn x11_window_gone(&mut self, window: &X11Surface) {
        self.x11_waiting.retain(|waiting| waiting != window);
        if let Some(index) = self.x11_menus.iter().position(|(menu, _)| menu == window) {
            let (_, surface) = self.x11_menus.remove(index);
            if self.pixels.remove(&surface.id()).is_some() {
                self.output.leave(&surface);
            }
            self.frame_changed();
            return;
        }
        let Some(index) = self.windows.iter().position(|known| known.surface.is_x11(window)) else {
            return;
        };
        let gone = self.windows.remove(index);
        let surface = gone.surface.wl_surface();
        if self.pixels.remove(&surface.id()).is_some() {
            self.output.leave(surface);
        }
        self.relayout();
        self.restore_focus();
    }

    /// Tells X11 apps what is on the clipboard to paste (`None`: nothing any more).
    pub(super) fn x11_offer_selection(&mut self, target: SelectionTarget, mime_types: Option<Vec<String>>) {
        if let Some(wm) = self.xwm.as_mut() {
            let _ = wm.new_selection(target, mime_types);
        }
    }

    /// Asks the X11 app that copied something to write it to `fd`.
    pub(super) fn x11_fetch_selection(&mut self, target: SelectionTarget, mime_type: String, fd: OwnedFd) {
        if let (Some(wm), Some(handle)) = (self.xwm.as_mut(), self.loop_handle.clone()) {
            let _ = wm.send_selection(target, mime_type, fd, handle);
        }
    }

    /// X11 keeps its own idea of which window has the keyboard, apart from the Wayland one.
    pub(super) fn focus_x11(&mut self, id: Option<u64>) {
        let Some(WindowSurface::X11 { window, .. }) =
            id.and_then(|id| self.windows.iter().find(|w| w.id == id)).map(|w| w.surface.clone())
        else {
            return;
        };
        if let Some(wm) = self.xwm.as_mut() {
            let _ = wm.raise_window(&window);
        }
        let seat = self.seat.clone();
        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
        smithay::input::keyboard::KeyboardTarget::enter(&window, &seat, self, Vec::new(), serial);
    }
}

impl XWaylandShellHandler for State {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell
    }

    fn surface_associated(&mut self, _: XwmId, _: WlSurface, _: X11Surface) {
        self.pair_x11_windows();
    }
}

impl XwmHandler for State {
    fn xwm_state(&mut self, _: XwmId) -> &mut X11Wm {
        self.xwm.as_mut().expect("an X11 event while Xwayland is not running")
    }

    fn new_window(&mut self, _: XwmId, _: X11Surface) {}

    fn new_override_redirect_window(&mut self, _: XwmId, _: X11Surface) {}

    fn map_window_request(&mut self, _: XwmId, window: X11Surface) {
        if window.set_mapped(true).is_ok() {
            self.x11_waiting.push(window);
            self.pair_x11_windows();
        }
    }

    fn map_window_notify(&mut self, _: XwmId, _: X11Surface) {
        self.pair_x11_windows();
    }

    fn mapped_override_redirect_window(&mut self, _: XwmId, window: X11Surface) {
        self.x11_waiting.push(window);
        self.pair_x11_windows();
    }

    fn unmapped_window(&mut self, _: XwmId, window: X11Surface) {
        self.x11_window_gone(&window);
    }

    fn destroyed_window(&mut self, _: XwmId, window: X11Surface) {
        self.x11_window_gone(&window);
    }

    fn configure_request(
        &mut self,
        _: XwmId,
        window: X11Surface,
        _x: Option<i32>,
        _y: Option<i32>,
        width: Option<u32>,
        height: Option<u32>,
        _: Option<Reorder>,
    ) {
        // A window with a place in a row keeps it, whatever it asks for; it is told so again.
        // One not shown yet may choose its size.
        let placed = self.windows.iter().find(|known| known.surface.is_x11(&window)).map(|known| known.rect);
        let mut geometry = window.geometry();
        match placed {
            Some(rect) => geometry = Rectangle::new((rect.x, rect.y).into(), (rect.width, rect.height).into()),
            None => {
                geometry.size.w = width.map_or(geometry.size.w, |w| w as i32);
                geometry.size.h = height.map_or(geometry.size.h, |h| h as i32);
            }
        }
        let _ = window.configure(geometry);
    }

    fn configure_notify(&mut self, _: XwmId, window: X11Surface, _: Rectangle<i32, Logical>, _: Option<u32>) {
        self.pair_x11_windows();
        // A menu that moved (a submenu sliding, a tooltip following the pointer).
        if self.x11_menus.iter().any(|(menu, _)| menu == &window) {
            self.frame_changed();
        }
    }

    // Windows are placed by the row layout, not dragged or resized by their own title bars.
    fn resize_request(&mut self, _: XwmId, _: X11Surface, _: u32, _: ResizeEdge) {}
    fn move_request(&mut self, _: XwmId, _: X11Surface, _: u32) {}

    // The clipboard is shared with X11 apps. The X11 "primary" selection (paste what is
    // highlighted with the middle button) has no counterpart on this desktop.
    fn allow_selection_access(&mut self, _: XwmId, target: SelectionTarget) -> bool {
        target == SelectionTarget::Clipboard
    }

    /// An X11 app pastes.
    fn send_selection(&mut self, _: XwmId, target: SelectionTarget, mime_type: String, fd: OwnedFd) {
        if target != SelectionTarget::Clipboard {
            return;
        }
        let held = current_data_device_selection_userdata(&self.seat).map(|held| held.clone());
        match held {
            Some(HeldClipboard::Text(text)) => send_text(text, fd),
            // Its own copy: X11 apps hand that to each other without the desktop.
            Some(HeldClipboard::X11) => {}
            // A Wayland app holds it.
            None => drop(request_data_device_client_selection(&self.seat, mime_type, fd)),
        }
    }

    /// An X11 app copied something: the desktop holds it on that app's behalf.
    fn new_selection(&mut self, _: XwmId, target: SelectionTarget, mime_types: Vec<String>) {
        if target == SelectionTarget::Clipboard {
            set_data_device_selection(&self.display, &self.seat, mime_types, HeldClipboard::X11);
        }
    }

    fn cleared_selection(&mut self, _: XwmId, target: SelectionTarget) {
        let held_for_x11 = matches!(
            current_data_device_selection_userdata(&self.seat).as_deref(),
            Some(HeldClipboard::X11)
        );
        if target == SelectionTarget::Clipboard && held_for_x11 {
            clear_data_device_selection(&self.display, &self.seat);
        }
    }

    fn disconnected(&mut self, _: XwmId) {
        self.xwayland_stopped();
    }
}

smithay::delegate_xwayland_shell!(State);
