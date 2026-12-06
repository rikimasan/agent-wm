//! What the desktop asks of a window, whichever protocol the app speaks. Layout, rows, focus
//! and input go through this and never ask which kind a window is.

use smithay::{
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::{protocol::wl_surface::WlSurface, Resource},
    },
    wayland::{
        compositor::with_states,
        shell::xdg::{ToplevelSurface, XdgToplevelSurfaceData},
    },
};

use smithay::{utils::Rectangle, xwayland::X11Surface};

use crate::layout::Rect;

/// xdg_wm_base version that introduced the tiled states.
const TILED_STATES_SINCE: u32 = 2;
const TILED_EDGES: [xdg_toplevel::State; 4] = [
    xdg_toplevel::State::TiledLeft,
    xdg_toplevel::State::TiledRight,
    xdg_toplevel::State::TiledTop,
    xdg_toplevel::State::TiledBottom,
];

#[derive(Clone, PartialEq)]
pub(super) enum WindowSurface {
    /// A Wayland app's window.
    Xdg(ToplevelSurface),
    /// An X11 app's window, and the surface Xwayland draws it on.
    X11 { window: X11Surface, surface: WlSurface },
}

impl WindowSurface {
    pub(super) fn wl_surface(&self) -> &WlSurface {
        match self {
            Self::Xdg(top) => top.wl_surface(),
            Self::X11 { surface, .. } => surface,
        }
    }

    pub(super) fn alive(&self) -> bool {
        match self {
            Self::Xdg(top) => top.alive(),
            Self::X11 { window, surface } => window.alive() && surface.is_alive(),
        }
    }

    /// Whether this is a dialog of another window. Dialogs float over their parent at their
    /// own size and are not given a place in a row.
    pub(super) fn is_dialog(&self) -> bool {
        match self {
            Self::Xdg(top) => top.parent().is_some(),
            Self::X11 { window, .. } => window.is_transient_for().is_some(),
        }
    }

    /// Whether this is a dialog of `other`.
    pub(super) fn is_dialog_of(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Xdg(top), _) => top.parent().is_some_and(|parent| &parent == other.wl_surface()),
            (Self::X11 { window, .. }, Self::X11 { window: parent, .. }) => {
                window.is_transient_for() == Some(parent.window_id())
            }
            (Self::X11 { .. }, Self::Xdg(_)) => false,
        }
    }

    pub(super) fn is_x11(&self, other: &X11Surface) -> bool {
        matches!(self, Self::X11 { window, .. } if window == other)
    }

    pub(super) fn title_and_app(&self) -> (Option<String>, Option<String>) {
        match self {
            Self::Xdg(top) => with_states(top.wl_surface(), |states| {
                let attributes = states.data_map.get::<XdgToplevelSurfaceData>().unwrap().lock().unwrap();
                (attributes.title.clone(), attributes.app_id.clone())
            }),
            Self::X11 { window, .. } => (Some(window.title()), Some(window.class())),
        }
    }

    pub(super) fn send_close(&self) {
        match self {
            Self::Xdg(top) => top.send_close(),
            Self::X11 { window, .. } => drop(window.close()),
        }
    }

    /// Tells the window whether it has the keyboard, so it draws itself as active or not.
    pub(super) fn set_activated(&self, active: bool) {
        match self {
            Self::Xdg(top) => {
                top.with_pending_state(|state| {
                    if active {
                        state.states.set(xdg_toplevel::State::Activated);
                    } else {
                        state.states.unset(xdg_toplevel::State::Activated);
                    }
                });
                top.send_pending_configure();
            }
            Self::X11 { window, .. } => drop(window.set_activated(active)),
        }
    }

    /// Whether what the window has just drawn may be shown: a Wayland app must first have been
    /// told its size.
    pub(super) fn ensure_configured(&self) -> bool {
        match self {
            Self::Xdg(top) => top.ensure_configured(),
            Self::X11 { .. } => true,
        }
    }

    /// The window is waiting to be told its first size.
    pub(super) fn awaits_first_size(&self) -> bool {
        match self {
            Self::Xdg(top) => !top.is_initial_configure_sent(),
            // An X11 window is sized when it is paired with its surface, without asking.
            Self::X11 { .. } => false,
        }
    }

    /// Answers `awaits_first_size`: the place it will have in its row, or `None` for a dialog,
    /// which picks its own size.
    pub(super) fn send_first_size(&self, place: Option<(Rect, bool)>) {
        match self {
            Self::Xdg(top) => {
                match place {
                    Some((rect, alone)) => fix_size(top, rect, alone),
                    None => top.with_pending_state(|state| {
                        state.size = None;
                        state.bounds = None;
                        state.states.unset(xdg_toplevel::State::Maximized);
                    }),
                }
                top.send_configure();
            }
            Self::X11 { .. } => {}
        }
    }

    /// The window stopped being shown; it will ask for its size again before it reappears.
    pub(super) fn unmapped(&self) {
        match self {
            Self::Xdg(top) => top.reset_initial_configure_sent(),
            Self::X11 { .. } => {}
        }
    }

    /// Gives the window its place in a row. `alone`: it has the whole row to itself.
    pub(super) fn place_tiled(&self, rect: Rect, alone: bool) {
        match self {
            Self::Xdg(top) => {
                fix_size(top, rect, alone);
                top.send_pending_configure();
            }
            Self::X11 { window, .. } => {
                // "Maximized" tells an X11 app its size is not its own to change.
                let _ = window.set_maximized(true);
                let _ = window.configure(Rectangle::new((rect.x, rect.y).into(), (rect.width, rect.height).into()));
            }
        }
    }

    /// A floating dialog keeps the size it chose, unless that does not fit in `rect`.
    pub(super) fn place_floating(&self, rect: Rect, too_big: bool) {
        match self {
            Self::Xdg(top) => {
                top.with_pending_state(|state| {
                    state.size = too_big.then(|| (rect.width, rect.height).into());
                    state.states.unset(xdg_toplevel::State::Maximized);
                    for edge in TILED_EDGES {
                        state.states.unset(edge);
                    }
                });
                top.send_pending_configure();
            }
            Self::X11 { window, .. } => {
                let own = window.geometry().size;
                let size = if too_big { (rect.width, rect.height).into() } else { own };
                let _ = window.configure(Rectangle::new((rect.x, rect.y).into(), size));
            }
        }
    }

    /// Asks for an exact size, outside any row layout.
    pub(super) fn resize_to(&self, width: i32, height: i32) {
        match self {
            Self::Xdg(top) => {
                top.with_pending_state(|state| {
                    state.size = Some((width, height).into());
                    state.fullscreen_output = None;
                    state.states.unset(xdg_toplevel::State::Maximized);
                    state.states.unset(xdg_toplevel::State::Fullscreen);
                });
                top.send_configure();
            }
            Self::X11 { window, .. } => {
                let at = window.geometry().loc;
                let _ = window.configure(Rectangle::new(at, (width, height).into()));
            }
        }
    }

    /// Smallest the window says it can be drawn, 0 where it sets no limit.
    pub(super) fn min_size(&self) -> (i32, i32) {
        let min = match self {
            Self::Xdg(toplevel) => {
                with_states(toplevel.wl_surface(), |states| states.cached_state.get::<smithay::wayland::shell::xdg::SurfaceCachedState>().current().min_size)
            }
            Self::X11 { window, .. } => window.min_size().unwrap_or_default(),
        };
        (min.w.max(0), min.h.max(0))
    }

    /// The size the window was given and has acknowledged, when no newer one is on its way to
    /// it. `None` while it is catching up, or if it was left to choose its own size.
    pub(super) fn settled_size(&self) -> Option<(i32, i32)> {
        match self {
            Self::Xdg(top) => {
                let given = top.current_state().size?;
                (top.with_pending_state(|latest| latest.size) == Some(given)).then_some((given.w, given.h))
            }
            // X11 has no acknowledgement: the size last sent is the one it should be drawing.
            Self::X11 { window, .. } => {
                let size = window.geometry().size;
                Some((size.w, size.h))
            }
        }
    }
}

/// Queues the size of a window's place in a row (sent with the next configure).
fn fix_size(surface: &ToplevelSurface, rect: Rect, alone: bool) {
    let knows_tiled = surface.version() >= TILED_STATES_SINCE;
    surface.with_pending_state(|state| {
        let size = (rect.width, rect.height).into();
        state.size = Some(size);
        state.bounds = Some(size);
        // The compositor chose this size, so the window is tiled on every side. Without that an
        // app may treat the size as a suggestion: GTK returns to the size it prefers when it
        // leaves the maximized state, and draws wider than its column.
        for edge in TILED_EDGES {
            state.states.set(edge);
        }
        // Apps on a protocol version older than the tiled states (GTK 3) are never sent them;
        // "maximized" is the one state that tells those the size is fixed.
        if alone || !knows_tiled {
            state.states.set(xdg_toplevel::State::Maximized);
        } else {
            state.states.unset(xdg_toplevel::State::Maximized);
            state.states.unset(xdg_toplevel::State::Fullscreen);
            state.fullscreen_output = None;
        }
    });
}
