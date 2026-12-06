use std::{path::Path, time::Instant};

use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use smithay::{
    desktop::{PopupKind, PopupManager},
    reexports::wayland_server::{backend::ObjectId, protocol::wl_surface::WlSurface, Resource},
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
    layers::{self, LayerList},
    layout::Rect,
    rows,
    render::{self, Frame},
    stream::SurfaceTexture,
    viewer::{Cursor, Scene, SceneLayer},
};

use super::{add_points, Hit, Layer, Stale, State, Window};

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
        // X11 menus and tooltips place themselves, in the same coordinates the row layout gave
        // their app's window.
        for (menu, surface) in &self.x11_menus {
            if self.pixels.contains_key(&surface.id()) && self.x11_menu_owner(menu) == Some(window.id) {
                let at = menu.geometry().loc;
                self.add_tree(surface, (at.x, at.y).into(), &mut layers);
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
                } else if window.surface.is_dialog() {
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
        for (window, layer, popup) in self.scene_layers(None).into_iter().rev() {
            // A row in the overview is only looked at; a click there goes to the row itself.
            if window.shrunk() {
                continue;
            }
            if !popup && !window.rect.contains(x, y) {
                continue;
            }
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
                });
            }
        }
        None
    }

    /// Where a window's own surfaces (not its menus) lie in its picture, back to front.
    fn window_layout(&self, window: &Window) -> Vec<(ObjectId, Rect)> {
        let (layers, first_popup) = self.layers(window);
        layers[..first_popup]
            .iter()
            .map(|layer| {
                let pixels = &self.pixels[&layer.surface.id()];
                let (at, size) = (add_points(layer.origin, pixels.offset), pixels.size());
                (layer.surface.id(), Rect { x: at.x - window.rect.x, y: at.y - window.rect.y, width: size.w, height: size.h })
            })
            .collect()
    }

    /// What a commit to `surface` makes stale in its window's picture, given the part of the
    /// surface that were redrawn (its own coordinates) when only parts were.
    pub(super) fn window_damage(&self, window_id: u64, surface: &WlSurface, redrawn: Option<&[Rect]>) -> Stale {
        let (Some(parts), Ok(window)) = (redrawn, self.window(window_id)) else {
            return Stale::All;
        };
        match self.window_layout(window).into_iter().find(|(id, _)| *id == surface.id()) {
            Some((_, at)) => Stale::Parts(parts.iter().map(|part| Rect { x: at.x + part.x, y: at.y + part.y, ..*part }).collect()),
            None => Stale::All,
        }
    }

    /// Draw again the part of a window's picture inside `part`.
    fn repaint_window(&self, window: &Window, frame: &mut Frame, part: Rect) {
        frame.set_rect(part, render::BACKGROUND);
        let (layers, first_popup) = self.layers(window);
        for layer in &layers[..first_popup] {
            let pixels = &self.pixels[&layer.surface.id()];
            let loc = add_points(layer.origin, pixels.offset);
            frame.draw(&pixels.pixels, (loc.x - window.rect.x, loc.y - window.rect.y).into(), pixels.scale, pixels.transform, Some(part));
        }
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

    /// Bring every window's picture up to date, drawing again only what is stale.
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
                stale.push(window.id);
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
        self.drawn_layouts.retain(|id, _| alive.contains(id));
        for id in stale {
            let Ok(window) = self.window(id) else { continue };
            let (rev, size) = (window.surface_rev, (window.rect.width as u32, window.rect.height as u32));
            let layout = self.window_layout(window);
            // A part can be drawn alone only onto the picture as it was, with every surface
            // still where it was.
            let known = self.surface_cache.get(&id).filter(|known| {
                (known.width, known.height) == size && self.drawn_layouts.get(&id) == Some(&layout)
            });
            let texture = match (&window.stale, known) {
                (Stale::Nothing, Some(known)) => SurfaceTexture { rev, changed: Some((known.rev, Vec::new().into())), ..known.clone() },
                (Stale::Parts(parts), Some(known)) => {
                    let mut frame = Frame { width: known.width, height: known.height, rgba: known.rgba.to_vec() };
                    for part in parts {
                        self.repaint_window(window, &mut frame, *part);
                    }
                    if super::wayland::check_damage() && frame.rgba != self.paint(Some(window)).rgba {
                        eprintln!("agent-wm: damage check: window {id} differs outside {parts:?}");
                    }
                    let changed = Some((known.rev, parts.clone().into()));
                    SurfaceTexture { width: known.width, height: known.height, rev, rgba: frame.into_rgba().into(), changed }
                }
                _ => {
                    let frame = self.paint(Some(window));
                    SurfaceTexture { width: frame.width, height: frame.height, rev, rgba: frame.into_rgba().into(), changed: None }
                }
            };
            self.surface_cache.insert(id, texture);
            self.drawn_layouts.insert(id, layout);
            if let Some(window) = self.windows.iter_mut().find(|w| w.id == id) {
                window.stale = Stale::Nothing;
            }
        }
    }

    /// The screen as layers, back to front (see `crate::layers`). Only what changed since the
    /// last call is drawn again: a window that committed, or the desktop's own parts when
    /// what they show is different.
    pub(super) fn layer_list(&mut self) -> LayerList {
        self.sync_surface_cache();
        let mut list = LayerList::new(self.size);
        let screen = Rect::full(self.size);
        if self.has_workspace_chrome() {
            self.rows_layers(&mut list);
        } else {
            // A single app without the desktop around it: one image, drawn afresh.
            let frame = self.paint(None);
            let texture = self.next_chrome_texture(frame.width, frame.height, frame.into_rgba());
            list.texture(layers::BASE_TEXTURE, &texture, screen, None);
        }
        if self.palette.open {
            let (palette, text) = (&mut self.palette, &mut self.ui_text);
            let rgba = layers::overlay_rgba(self.size.0, self.size.1, |frame| palette.paint(frame, text));
            let rev = content_hash(&rgba);
            if self.menu_texture.as_ref().is_none_or(|texture| texture.rev != rev) {
                self.menu_texture = Some(SurfaceTexture { changed: None, width: self.size.0, height: self.size.1, rev, rgba: rgba.into() });
            }
            list.texture(layers::MENU_TEXTURE, self.menu_texture.as_ref().unwrap(), screen, None);
        } else {
            self.menu_texture = None;
        }
        list
    }

    fn next_chrome_texture(&mut self, width: u32, height: u32, rgba: Vec<u8>) -> SurfaceTexture {
        self.chrome_rev += 1;
        SurfaceTexture { changed: None, width, height, rev: self.chrome_rev, rgba: rgba.into() }
    }

    fn rows_layers(&mut self, list: &mut LayerList) {
        let bands = self.visible_row_bands();
        let windows = self.windows();
        let toolbar = self.toolbar();

        // Beneath the windows. It is a function of exactly these inputs, so it is painted
        // again only when one of them differs.
        let shown: Vec<_> = windows.iter().map(|w| (w.id, w.x, w.y, w.width, w.height, w.focused, w.workspace, w.docked, w.floating, &w.title, &w.app_id, &w.label)).collect();
        let key = format!("{:?}{bands:?}{toolbar:?}{:?}{shown:?}", self.size, self.last_actor);
        if self.base_layer.as_ref().is_none_or(|(known, _)| *known != key) {
            let frame = rows::paint_rows_base(self.size, &bands, &windows, self.last_actor, &toolbar, true, &mut self.ui_text);
            let texture = self.next_chrome_texture(frame.width, frame.height, frame.into_rgba());
            self.base_layer = Some((key, texture));
        }
        list.texture(layers::BASE_TEXTURE, &self.base_layer.as_ref().unwrap().1, Rect::full(self.size), None);

        for band in &bands {
            for win in rows::row_windows(band, &windows) {
                if let Some(texture) = self.surface_cache.get(&win.id) {
                    let at = Rect { x: win.x, y: win.y, width: win.width, height: win.height };
                    list.texture(win.id, texture, at, Some(band.content));
                }
            }
        }
        let mut slot = 0;
        for band in &bands {
            for (pill, label) in rows::row_markers(band, &windows) {
                let text = &mut self.ui_text;
                let texture = self.marker_textures.entry(label.clone()).or_insert_with(|| {
                    let at = Rect { x: 0, y: 0, ..pill };
                    let rgba = layers::overlay_rgba(pill.width as u32, pill.height as u32, |frame| rows::paint_marker(frame, at, &label, text));
                    SurfaceTexture { changed: None, width: pill.width as u32, height: pill.height as u32, rev: content_hash(label.as_bytes()), rgba: rgba.into() }
                });
                list.texture(layers::MARKER_TEXTURES - slot, texture, pill, None);
                slot += 1;
            }
        }
        // The docked timeline sits over the rows, so a row scrolled sideways never shows through.
        for win in windows.iter().filter(|w| w.docked) {
            list.fill(rows::DOCK_EDGE, Rect { x: win.x - 1, y: win.y, width: 1, height: win.height });
            if let Some(texture) = self.surface_cache.get(&win.id) {
                list.texture(win.id, texture, Rect { x: win.x, y: win.y, width: win.width, height: win.height }, None);
            }
        }
        // Floating dialogs, each with a border when it has the keyboard.
        for window in self.windows.iter().filter(|w| w.surface.is_dialog() && self.mapped(&w.surface) && !w.meta.docked) {
            if let Some(texture) = self.surface_cache.get(&window.id) {
                list.texture(window.id, texture, window.shown, None);
            }
            if self.focused == Some(window.id) {
                list.border(render::focus_color(self.last_actor), window.shown, 2);
            }
        }
        self.popup_layers(list, &bands);
    }

    /// Menus and tooltips, above everything and clipped only by the screen.
    fn popup_layers(&mut self, list: &mut LayerList, bands: &[crate::layout::RowBand]) {
        let mut drawn = Vec::new();
        for window in self.windows.iter().filter(|w| {
            self.mapped(&w.surface) && (w.meta.docked || bands.iter().any(|band| band.workspace_id == w.workspace))
        }) {
            // A menu of a window in the overview cannot be used there, and is left out.
            if window.shrunk() {
                continue;
            }
            for (_, layer, popup) in self.scene_layers(Some(window.id)) {
                if popup {
                    drawn.push((layer.surface.id(), add_points(layer.origin, self.pixels[&layer.surface.id()].offset), window.surface_rev));
                }
            }
        }
        self.popup_textures.retain(|surface, _| drawn.iter().any(|(id, _, _)| id == surface));
        for (surface, at, rev) in drawn {
            let pixels = &self.pixels[&surface];
            let size = pixels.size();
            if size.w <= 0 || size.h <= 0 {
                continue;
            }
            let (width, height) = (size.w as u32, size.h as u32);
            let next_id = &mut self.next_popup_texture;
            let (id, texture) = self.popup_textures.entry(surface).or_insert_with(|| {
                *next_id += 1;
                (layers::POPUP_TEXTURES + *next_id, SurfaceTexture { changed: None, width: 0, height: 0, rev: u64::MAX, rgba: Vec::new().into() })
            });
            if texture.rev != rev || texture.width != width || texture.height != height {
                let rgba = layers::overlay_rgba(width, height, |frame| {
                    frame.draw(&pixels.pixels, (0, 0).into(), pixels.scale, pixels.transform, None);
                });
                *texture = SurfaceTexture { changed: None, width, height, rev, rgba: rgba.into() };
            }
            list.texture(*id, texture, Rect { x: at.x, y: at.y, width: size.w, height: size.h }, None);
        }
    }

    /// The whole screen as one image, as screenshots show it.
    fn paint_output(&mut self) -> Frame {
        self.layer_list().compose()
    }

    /// Hand viewers the screen as it is now. Nothing is composed here: whoever shows it does that.
    pub(crate) fn refresh_viewer(&mut self) {
        if self.viewer.is_none() {
            return;
        }
        let layers = self.layer_list();
        self.published_seq = self.frame_seq;
        let scene = Scene {
            width: self.size.0,
            height: self.size.1,
            frame_seq: self.frame_seq,
            layout: self.layout,
            windows: self.windows(),
            toolbar: self.toolbar(),
            cursor: self.cursor,
            last_actor: self.last_actor.map(|actor| actor.as_str().into()),
            last_click: self.last_click,
            layers: layers.layers.iter().map(SceneLayer::from).collect(),
        };
        if let Some(viewer) = &self.viewer {
            viewer.publish(layers, scene);
        }
        self.viewer_dirty = false;
        self.viewer_updated = Instant::now();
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
            self.refresh_viewer();
        }
        Ok(response)
    }
}

/// A number that differs when the bytes do.
fn content_hash(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}
