use std::{path::Path, time::Instant};

use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use smithay::{
    desktop::{PopupKind, PopupManager},
    reexports::wayland_server::{protocol::wl_surface::WlSurface, Resource},
    utils::{Logical, Point},
    wayland::{
        compositor::{
            with_states, with_surface_tree_downward, SubsurfaceCachedState, SurfaceAttributes,
            TraversalAction,
        },
        shell::xdg::{PopupSurface, SurfaceCachedState},
    },
};

use crate::{
    drawer::NATIVE_DRAWER_ID,
    layout::Rect,
    rows,
    render::{self, Frame},
    stream::SurfaceTexture,
    viewer::{Cursor, Scene},
};

use super::{add_points, Hit, Layer, State, Window};

impl State {
    pub(super) fn window_origin(surface: &WlSurface) -> Point<i32, Logical> {
        with_states(surface, |states| {
            let origin = states.cached_state.get::<SurfaceCachedState>().current().geometry;
            origin.map_or_else(Point::default, |geometry| {
                (geometry.loc.x.saturating_neg(), geometry.loc.y.saturating_neg()).into()
            })
        })
    }

    /// The window's own size: its xdg window geometry (excludes client-side shadows/resize
    /// margins), else its buffer size.
    pub(super) fn natural_size(&self, surface: &WlSurface) -> Option<(i32, i32)> {
        let geo = with_states(surface, |states| states.cached_state.get::<SurfaceCachedState>().current().geometry);
        geo.map(|g| (g.size.w, g.size.h))
            .filter(|(w, h)| *w > 0 && *h > 0)
            .or_else(|| self.pixels.get(&surface.id()).map(|p| { let s = p.size(); (s.w, s.h) }))
    }

    /// Smallest the window says it can be drawn (xdg_toplevel min size), 0 where it sets no limit.
    pub(super) fn min_size(&self, surface: &WlSurface) -> (i32, i32) {
        let min = with_states(surface, |states| states.cached_state.get::<SurfaceCachedState>().current().min_size);
        (min.w.max(0), min.h.max(0))
    }

    fn layers(&self, window: &Window) -> (Vec<Layer>, usize) {
        let root = window.surface.wl_surface();
        let mut layers = Vec::new();
        let loc = (window.rect.x, window.rect.y).into();
        self.add_tree(root, add_points(loc, Self::window_origin(root)), &mut layers);
        let first_popup = layers.len();

        let mut popups: Vec<_> = PopupManager::popups_for_surface(root).collect();
        popups.sort_by_key(|(popup, _)| self.popup_order.get(&popup.wl_surface().id()).copied());
        for (popup, location) in popups {
            let PopupKind::Xdg(popup) = popup else {
                continue;
            };
            let mut parent = popup.get_parent_surface();
            while let Some(surface) = parent.as_ref().filter(|surface| *surface != root) {
                if !self.pixels.contains_key(&surface.id()) {
                    break;
                }
                parent = self
                    .shell
                    .popup_surfaces()
                    .iter()
                    .find(|popup| popup.wl_surface() == surface)
                    .and_then(PopupSurface::get_parent_surface);
            }
            if parent.as_ref() == Some(root) {
                let origin = Self::window_origin(popup.wl_surface());
                self.add_tree(
                    popup.wl_surface(),
                    add_points(loc, add_points(location, origin)),
                    &mut layers,
                );
            }
        }
        (layers, first_popup)
    }

    fn scene_layers(&self, only: Option<u64>) -> Vec<(&Window, Layer, bool)> {
        let mut scene = Vec::new();
        let mut docked_layers = Vec::new();
        let mut dialog_layers = Vec::new();
        let mut focused_popups = Vec::new();
        let visible_rows: Vec<u32> = if only.is_none() {
            self.visible_row_bands()
                .into_iter()
                .map(|b| b.workspace_id)
                .collect()
        } else {
            Vec::new()
        };
        for window in self.windows.iter().filter(|window| {
            only.map_or(
                window.meta.docked
                    || visible_rows.contains(&window.workspace)
                    || (!self.has_workspace_chrome() && window.workspace == self.active_workspace),
                |id| id == window.id,
            ) && self.mapped(&window.surface)
        }) {
            let (layers, first_popup) = self.layers(window);
            for (index, layer) in layers.into_iter().enumerate() {
                let popup = index >= first_popup;
                if popup && self.focused == Some(window.id) {
                    focused_popups.push((window, layer, popup));
                } else if window.meta.docked {
                    docked_layers.push((window, layer, popup));
                } else if window.surface.parent().is_some() {
                    dialog_layers.push((window, layer, popup));
                } else {
                    scene.push((window, layer, popup));
                }
            }
        }
        scene.extend(docked_layers);
        scene.extend(dialog_layers);
        scene.extend(focused_popups);
        scene
    }

    fn add_tree(&self, root: &WlSurface, origin: Point<i32, Logical>, layers: &mut Vec<Layer>) {
        let first = layers.len();
        let position =
            |surface: &WlSurface, states: &smithay::wayland::compositor::SurfaceData, parent| {
                if surface == root {
                    parent
                } else {
                    let offset = states
                        .cached_state
                        .get::<SubsurfaceCachedState>()
                        .current()
                        .location;
                    add_points(parent, offset)
                }
            };
        with_surface_tree_downward(
            root,
            origin,
            |surface, states, parent| {
                if !self.pixels.contains_key(&surface.id()) {
                    return TraversalAction::SkipChildren;
                }
                TraversalAction::DoChildren(position(surface, states, *parent))
            },
            |surface, states, parent| {
                if self.pixels.contains_key(&surface.id()) {
                    layers.push(Layer {
                        surface: surface.clone(),
                        origin: position(surface, states, *parent),
                    });
                }
            },
            |_, _, _| true,
        );
        // The downward walk starts with the nearest surface. Paint back to front.
        layers[first..].reverse();
    }

    pub(crate) fn hit_test(&self, x: f64, y: f64) -> Option<Hit> {
        if x < 0.0 || y < 0.0 || x >= f64::from(self.size.0) || y >= f64::from(self.size.1) {
            return None;
        }
        let (screen_x, screen_y) = (x, y);
        for (window, layer, popup) in self.scene_layers(None).into_iter().rev() {
            // A row drawn smaller is only looked at, unless such rows take input.
            if window.shrunk() && !self.row_policy.shrunk_input {
                continue;
            }
            if !popup && !window.shown.contains(screen_x, screen_y) {
                continue;
            }
            let (x, y) = window.own_point(screen_x, screen_y);
            let pixels = &self.pixels[&layer.surface.id()];
            let size = pixels.size();
            let local_x = x - f64::from(layer.origin.x);
            let local_y = y - f64::from(layer.origin.y);
            let buffer_x = local_x - f64::from(pixels.offset.x);
            let buffer_y = local_y - f64::from(pixels.offset.y);
            if buffer_x < 0.0
                || buffer_y < 0.0
                || buffer_x >= f64::from(size.w)
                || buffer_y >= f64::from(size.h)
            {
                continue;
            }
            let accepts_input = with_states(&layer.surface, |states| {
                states
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .current()
                    .input_region
                    .as_ref()
                    .is_none_or(|region| {
                        region.contains((local_x.floor() as i32, local_y.floor() as i32))
                    })
            });
            if accepts_input {
                return Some(Hit {
                    window_id: window.id,
                    surface: layer.surface,
                    origin: layer.origin,
                    at: (x, y),
                });
            }
        }
        None
    }

    fn paint(&self, window: Option<&Window>) -> Frame {
        let bounds = window.map_or_else(|| Rect::full(self.size), |window| window.rect);
        let mut frame = Frame::new(bounds.width as u32, bounds.height as u32);
        let mut border = if window.is_none() && self.is_tiled() {
            self.focused
                .and_then(|id| self.window(id).ok())
                .map(|window| window.rect)
        } else {
            None
        };
        for (owner, layer, popup) in self.scene_layers(window.map(|window| window.id)) {
            if popup && window.is_some() {
                // Per-window textures are clipped to the window; popups (menus, submenus) are
                // drawn over the composed screen instead so they can extend past it.
                continue;
            }
            if popup && self.focused == Some(owner.id) {
                frame.focus_border(border.take(), self.last_actor);
            }
            let pixels = &self.pixels[&layer.surface.id()];
            let loc = add_points(layer.origin, pixels.offset);
            frame.draw(
                &pixels.pixels,
                (loc.x.saturating_sub(bounds.x), loc.y.saturating_sub(bounds.y)).into(),
                pixels.scale,
                pixels.transform,
                (window.is_none() && !popup).then_some(owner.rect),
            );
        }
        frame.focus_border(border, self.last_actor);
        frame
    }

    pub(super) fn sync_surface_cache(&mut self) {
        let mut alive = Vec::with_capacity(self.windows.len());
        let mut stale = Vec::new();
        for window in &self.windows {
            if !self.mapped(&window.surface) {
                continue;
            }
            alive.push(window.id);
            let cached_rev = self.surface_cache.get(&window.id).map(|t| t.rev);
            if cached_rev != Some(window.surface_rev) {
                stale.push((window.id, window.surface_rev));
            }
        }
        if self.drawer.is_open() {
            alive.push(NATIVE_DRAWER_ID);
            let dr = self.drawer_rect();
            if let Some(tex) = self.drawer.ensure_texture(dr) {
                self.surface_cache.insert(NATIVE_DRAWER_ID, tex);
            }
        }
        self.surface_cache.retain(|id, _| alive.contains(id));
        for (id, rev) in stale {
            if let Ok(window) = self.window(id) {
                let frame = self.paint(Some(window));
                let (width, height) = (frame.width, frame.height);
                self.surface_cache.insert(
                    id,
                    SurfaceTexture {
                        width,
                        height,
                        rev,
                        rgba: frame.into_rgba().into(),
                    },
                );
            }
        }
    }

    /// Row mode composes cached per-window textures; draw what must sit above them: floating
    /// dialogs (with a focus border) and every popup, clipped only by the screen.
    fn paint_overlays(&self, frame: &mut Frame) {
        let visible: Vec<u32> = self.visible_row_bands().into_iter().map(|b| b.workspace_id).collect();
        for window in self.windows.iter().filter(|w| {
            w.surface.parent().is_some() && self.mapped(&w.surface) && !w.meta.docked
        }) {
            if let Some(tex) = self.surface_cache.get(&window.id) {
                frame.blit_rgba_clipped(&tex.rgba, tex.width, tex.height, window.shown, Rect::full(self.size));
            }
            if self.focused == Some(window.id) {
                frame.focus_border(Some(window.shown), self.last_actor);
            }
        }
        for window in self
            .windows
            .iter()
            .filter(|w| self.mapped(&w.surface) && (w.meta.docked || visible.contains(&w.workspace)))
        {
            for (_, layer, popup) in self.scene_layers(Some(window.id)) {
                if !popup {
                    continue;
                }
                let pixels = &self.pixels[&layer.surface.id()];
                let loc = add_points(layer.origin, pixels.offset);
                if window.shrunk() {
                    // A menu of a window drawn smaller is drawn as much smaller, where input
                    // reaches it; where it does not, the menu could not be used and is left out.
                    if self.row_policy.shrunk_input {
                        let size = pixels.size();
                        let mut own = Frame::new(size.w.max(1) as u32, size.h.max(1) as u32);
                        own.draw(&pixels.pixels, (0, 0).into(), pixels.scale, pixels.transform, None);
                        let place = window.on_screen(Rect { x: loc.x, y: loc.y, width: size.w, height: size.h });
                        frame.blit_rgba_scaled(&own.rgba, own.width, own.height, place);
                    }
                    continue;
                }
                frame.draw(&pixels.pixels, loc, pixels.scale, pixels.transform, None);
            }
        }
    }

    fn paint_output(&mut self) -> Frame {
        self.sync_surface_cache();
        let toolbar = self.toolbar();
        let windows = self.windows();
        let mut frame = if self.has_workspace_chrome() {
            let bands = self.visible_row_bands();
            rows::paint_rows_view(
                self.size,
                &bands,
                &windows,
                &self.surface_cache,
                self.last_actor,
                &toolbar,
                true,
                &mut self.ui_text,
            )
        } else {
            self.paint(None)
        };
        if self.has_workspace_chrome() {
            self.paint_overlays(&mut frame);
        }
        self.palette.paint(&mut frame, &mut self.ui_text);
        frame
    }

    fn publish_viewer(&mut self, png: Vec<u8>, width: u32, height: u32, rgba: Vec<u8>) {
        self.published_seq = self.frame_seq;
        self.sync_surface_cache();
        if let Some(viewer) = &self.viewer {
            viewer.publish(
                png,
                width,
                height,
                rgba,
                Scene {
                    width: self.size.0,
                    height: self.size.1,
                    frame_seq: self.frame_seq,
                    layout: self.layout,
                    windows: self.windows(),
                    toolbar: self.toolbar(),
                    cursor: self.cursor,
                    last_actor: self.last_actor.map(|actor| actor.as_str().into()),
                    last_click: self.last_click,
                },
                self.surface_cache.clone(),
            );
            self.viewer_dirty = false;
            self.viewer_updated = Instant::now();
        }
    }

    pub(crate) fn refresh_viewer(&mut self) -> Result<(), png::EncodingError> {
        if self.viewer.is_some() {
            let frame = self.paint_output();
            let png = frame.png()?;
            let (w, h) = (frame.width, frame.height);
            self.publish_viewer(png, w, h, frame.into_rgba());
        }
        Ok(())
    }

    pub(crate) fn update_viewer_cursor(&mut self, x: f64, y: f64) {
        let cursor = Cursor {
            x,
            y,
            actor: self.last_actor.unwrap_or_default(),
        };
        self.cursor = Some(cursor);
        if let Some(viewer) = &self.viewer {
            viewer.move_cursor(cursor, self.last_click);
        }
    }

    pub(super) fn capture(
        &mut self,
        window_id: Option<u64>,
        path: Option<&Path>,
        base64: bool,
    ) -> crate::Result<Value> {
        let frame = match window_id {
            Some(id) => self.paint(Some(self.window(id)?)),
            None => self.paint_output(),
        };
        let png = frame.png()?;
        let mut response = json!({
            "width": frame.width, "height": frame.height, "frameSeq": self.frame_seq, "windows": self.windows(),
        });
        if let Some(path) = path {
            render::write_atomic(path, &png)?;
            response["path"] = json!(path);
        }
        if base64 {
            response["base64"] = json!(STANDARD.encode(&png));
        }
        if window_id.is_none() {
            let (w, h) = (frame.width, frame.height);
            self.publish_viewer(png, w, h, frame.into_rgba());
        }
        Ok(response)
    }
}
