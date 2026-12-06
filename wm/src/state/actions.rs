use std::{
    os::unix::net::UnixStream,
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use smithay::{
    backend::input::KeyState,
    desktop::{PopupGrab, PopupUngrabStrategy},
    reexports::{
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::SERIAL_COUNTER,
    wayland::selection::data_device::{
        current_data_device_selection_userdata, request_data_device_client_selection,
        set_data_device_selection, SelectionRequestError,
    },
};

use harness_core::now_ms;

use crate::{
    drawer::NATIVE_DRAWER_ID,
    input::{self, Button, KeyOutcome},
    layout::{LayoutMode, Rect, WindowMeta, TOP_BAR_HEIGHT},
    render,
    rpc::{self, Actor, Operation, Reply, ReplySender, Request},
    viewer::Click,
};

use smithay::wayland::selection::SelectionTarget;
use super::HeldClipboard;
use super::{
    signal_group, DragRest, DragScript, KeyScript, DRAG_STEP, PendingSpawn, Settle, State, CLIPBOARD_MIMES, VIEW_INTERVAL,
};

impl State {
    pub(super) fn is_tiled(&self) -> bool {
        self.layout == LayoutMode::Tile
            && self
                .windows
                .iter()
                .filter(|window| self.mapped(&window.surface))
                .nth(1)
                .is_some()
    }

    pub(super) fn frame_changed(&mut self) {
        self.frame_seq += 1;
        self.viewer_dirty = true;
    }

    fn resolve_point(&self, window_id: Option<u64>, x: f64, y: f64) -> Result<(f64, f64), String> {
        if let Some(id) = window_id {
            let win = self.window(id)?;
            let on_screen = win.on_screen(Rect { x: win.rect.x + x.round() as i32, y: win.rect.y + y.round() as i32, width: 0, height: 0 });
            return Ok((f64::from(on_screen.x), f64::from(on_screen.y)));
        }
        Ok((x, y))
    }

    pub(super) fn set_layout(&mut self, mode: LayoutMode) {
        if self.layout == mode {
            return;
        }
        self.layout = mode;
        if mode == LayoutMode::Tile {
            self.windows.sort_by_key(|window| window.id);
        } else if mode == LayoutMode::Stack {
            if let Some(index) = self.windows.iter().position(|w| Some(w.id) == self.focused) {
                let window = self.windows.remove(index);
                self.windows.push(window);
            }
        }
        self.relayout();
    }

    pub(crate) fn focus_mapped(&mut self, id: u64) {
        if self.focused == Some(id) {
            return;
        }
        let Some(index) = self
            .windows
            .iter()
            .position(|window| window.id == id && self.mapped(&window.surface))
        else {
            return;
        };
        let surface = self.windows[index].surface.wl_surface().clone();
        if self.layout == LayoutMode::Stack {
            let window = self.windows.remove(index);
            self.windows.push(window);
        }
        self.set_focus(Some((id, surface)));
    }

    pub(super) fn set_focus(&mut self, focus: Option<(u64, WlSurface)>) {
        if let Some(mut grab) = self.popup_grab.take() {
            let _ = grab.ungrab(PopupUngrabStrategy::All);
            self.clear_popup_grab(&grab);
        }
        self.focused = focus.as_ref().map(|(id, _)| *id);
        if let Some(id) = self.focused {
            self.focus_history.retain(|h| *h != id);
            self.focus_history.push(id);
            if self.focus_history.len() > 64 {
                self.focus_history.remove(0);
            }
        }
        for window in self
            .windows
            .iter()
            .filter(|window| self.mapped(&window.surface))
        {
            window.surface.set_activated(self.focused == Some(window.id));
        }
        self.keyboard.clone().set_focus(
            self,
            focus.map(|(_, surface)| surface),
            SERIAL_COUNTER.next_serial(),
        );
        self.focus_x11(self.focused);
        self.frame_changed();
    }

    pub(crate) fn has_popup_grab(&self) -> bool {
        self.popup_grab.is_some()
    }

    pub(super) fn clear_popup_grab(&mut self, grab: &PopupGrab<Self>) {
        let serial = grab.serial();
        if self.keyboard.has_grab(serial) {
            self.keyboard.clone().unset_grab(self);
        }
        if self.pointer.has_grab(serial) {
            self.pointer
                .clone()
                .unset_grab(self, SERIAL_COUNTER.next_serial(), self.time());
        }
    }

    pub(super) fn refresh_popup_focus(&mut self) {
        self.popups.cleanup();
        let Some(grab) = self.popup_grab.as_ref() else {
            return;
        };
        let focus = grab.current_grab();
        if grab.has_ended() {
            let grab = self.popup_grab.take().unwrap();
            self.clear_popup_grab(&grab);
        }
        if focus != self.keyboard.current_focus() {
            self.keyboard
                .clone()
                .set_focus(self, focus, SERIAL_COUNTER.next_serial());
        }
    }

    pub(super) fn restore_focus(&mut self) {
        if self.focused.is_some_and(|id| self.window(id).is_ok()) {
            return;
        }
        let recent = self.focus_history.iter().rev().find_map(|id| {
            self.windows
                .iter()
                .find(|w| w.id == *id && self.mapped(&w.surface))
                .map(|w| (w.id, w.surface.wl_surface().clone()))
        });
        let next = recent.or_else(|| {
            self.windows
                .iter()
                .rev()
                .find(|window| self.mapped(&window.surface))
                .map(|window| (window.id, window.surface.wl_surface().clone()))
        });
        if next.is_some() || self.focused.is_some() {
            self.set_focus(next);
        }
    }

    fn resize(&mut self, id: u64, width: u32, height: u32) -> Result<(), String> {
        if !render::valid_size(width, height) {
            return Err("invalid window dimensions".into());
        }
        self.window(id)?;
        let window = self
            .windows
            .iter_mut()
            .find(|window| window.id == id)
            .unwrap();
        if self.layout != LayoutMode::Tile {
            window.rect.width = width as i32;
            window.rect.height = height as i32;
            window.surface_rev = window.surface_rev.saturating_add(1);
        }
        window.surface.resize_to(width as i32, height as i32);
        self.frame_changed();
        Ok(())
    }

    fn clipboard_get(&mut self) -> crate::Result<Reply> {
        let held = current_data_device_selection_userdata(&self.seat).map(|held| held.clone());
        match held {
            Some(HeldClipboard::Text(text)) => return Ok(Reply::Value(json!({ "text": &*text }))),
            Some(HeldClipboard::X11) => {
                let (stream, writer) = UnixStream::pair()?;
                self.x11_fetch_selection(SelectionTarget::Clipboard, "text/plain;charset=utf-8".into(), writer.into());
                return Ok(Reply::Clipboard { stream, latin1: false });
            }
            None => {}
        }
        for mime in CLIPBOARD_MIMES {
            let (stream, writer) = UnixStream::pair()?;
            match request_data_device_client_selection(&self.seat, mime.into(), writer.into()) {
                Ok(()) => {
                    return Ok(Reply::Clipboard {
                        stream,
                        latin1: mime == "STRING",
                    })
                }
                Err(SelectionRequestError::InvalidMimetype) => continue,
                Err(SelectionRequestError::NoSelection) => {
                    return Ok(Reply::Value(json!({ "text": "" })))
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err("clipboard does not offer text".into())
    }

    pub(crate) fn request(&mut self, request: Request, response: ReplySender) {
        let Request { id, actor, op } = request;
        if self.shutdown_started.is_some() {
            let _ = response.send(Reply::Value(rpc::failure(
                id,
                "compositor is shutting down",
            )));
            return;
        }
        if self.last_actor.replace(actor) != Some(actor) {
            if self.is_tiled() && self.focused.is_some() {
                self.frame_changed();
            }
            if let Some(viewer) = &self.viewer {
                viewer.set_actor(actor);
            }
        }
        // A run of Alt+Tab lasts until something else is done; the keyboard ends it for keys.
        if matches!(op, Operation::Click { .. } | Operation::PointerDown { .. } | Operation::Drag { .. } | Operation::Scroll { .. }) {
            self.end_window_cycle();
        }
        let result = match op {
            Operation::WaitSettle {
                after_seq,
                require_change,
                quiet_ms,
                timeout_ms,
            } => {
                self.waiters.push(Settle {
                    id,
                    response,
                    after_seq: after_seq.unwrap_or(self.frame_seq),
                    require_change,
                    started: Instant::now(),
                    quiet: Duration::from_millis(quiet_ms),
                    timeout: Duration::from_millis(timeout_ms),
                });
                return;
            }
            Operation::ClipboardGet => match self.clipboard_get() {
                Ok(Reply::Value(payload)) => Ok(payload),
                Ok(reply) => {
                    let _ = response.send(reply);
                    return;
                }
                Err(error) => Err(error),
            },
            op @ (Operation::Type { .. } | Operation::Key { .. }) => {
                let span = if matches!(op, Operation::Type { .. }) { "type" } else { "key" };
                let start_ms = now_ms();
                match self.plan_keys(op) {
                    Ok((steps, payload)) => {
                        self.key_scripts.push_back(KeyScript {
                            id,
                            response,
                            steps: steps.into(),
                            started: None,
                            start_ms,
                            span,
                            payload,
                        });
                        self.drive_keys();
                        return;
                    }
                    Err(error) => {
                        self.record_wm_span(&format!("wm:{span}"), span, error.to_string(), start_ms, 0, false);
                        Err(error)
                    }
                }
            }
            Operation::Drag { x1, y1, x2, y2, window_id, steps, button, modifiers } => {
                let start_ms = now_ms();
                match self.begin_drag(x1, y1, x2, y2, window_id, steps, button, modifiers) {
                    // The desktop took the press itself; there is nothing to drag.
                    Ok(Err(done)) => Ok(done),
                    Ok(Ok(rest)) => {
                        self.drags.push_back(DragScript { id, response, start_ms, started: Instant::now(), sent: 0, rest });
                        return;
                    }
                    Err(error) => {
                        self.record_wm_span("wm:drag", "drag", error.to_string(), start_ms, 0, false);
                        Err(error)
                    }
                }
            }
            Operation::Shutdown => {
                self.shutdown_started = Some(Instant::now());
                self.shutdown_delivered = response.send(Reply::Shutdown).is_err();
                return;
            }
            op => {
                let op_label = op_span_name(&op);
                let start_ms = now_ms();
                let t0 = Instant::now();
                let res = self.execute(op);
                if let Some((cat, name)) = op_label {
                    let dur_ms = t0.elapsed().as_millis() as u64;
                    let ok = res.is_ok();
                    let is_lifecycle = matches!(
                        cat,
                        "wm:spawn" | "wm:close" | "wm:capture" | "wm:layout" | "wm:resize"
                    );
                    if !ok || dur_ms >= 1 || is_lifecycle {
                        let detail = match &res {
                            Ok(v) => v.to_string().chars().take(160).collect(),
                            Err(e) => e.to_string(),
                        };
                        self.record_wm_span(cat, name, detail, start_ms, dur_ms, ok);
                    }
                }
                res
            }
        };
        let payload = match result {
            Ok(payload) => rpc::success(id, payload),
            Err(error) => rpc::failure(id, error),
        };
        let _ = response.send(Reply::Value(payload));
    }

    fn execute(&mut self, op: Operation) -> crate::Result<Value> {
        match op {
            Operation::Status => {
                return Ok(json!({
                    "width": self.size.0, "height": self.size.1, "frameSeq": self.frame_seq,
                    "waylandDisplay": self.wayland_display, "layout": self.layout,
                    "windows": self.windows(),
                }))
            }
            Operation::Layout { mode } => {
                self.set_layout(mode);
                return Ok(json!({
                    "layout": self.layout, "windows": self.windows(),
                }));
            }
            Operation::Spawn {
                cmd,
                cwd,
                env,
                label,
                agent_id,
                status,
                docked,
            } => {
                let pid = self.spawn(&cmd, cwd.as_deref(), env.as_ref())?;
                let is_docked = docked.unwrap_or(false);
                if label.is_some() || agent_id.is_some() || status.is_some() || is_docked {
                    self.pending_spawns.push(PendingSpawn {
                        pid,
                        meta: WindowMeta { label, agent_id, status, docked: is_docked },
                        workspace: self.active_workspace,
                    });
                }
                return Ok(json!({ "pid": pid }));
            }
            Operation::SetDashboardUrl { url } => {
                self.workspace_chrome = !url.trim().is_empty();
                self.dashboard_url = (!url.trim().is_empty()).then_some(url);
                self.relayout();
                return Ok(json!({ "dashboardUrl": self.dashboard_url, "toolbar": self.toolbar() }));
            }
            Operation::Capture {
                out_path,
                window_id,
                base64,
            } => {
                return self.capture(window_id, out_path.as_deref(), base64);
            }
            Operation::Click {
                x,
                y,
                window_id,
                button,
                count,
                modifiers,
            } => {
                if !(1..=64).contains(&count) {
                    return Err("click count must be between 1 and 64".into());
                }
                self.resolve_point(window_id, x, y)?;
                self.hold_modifiers(&modifiers, true)?;
                let mut done = None;
                for _ in 0..count {
                    done = self.pointer_down(x, y, window_id, button)?;
                    self.pointer_up(x, y, window_id, button)?;
                    // The desktop acts on a click once, however many times it was pressed.
                    if done.is_some() {
                        break;
                    }
                }
                self.hold_modifiers(&modifiers, false)?;
                let (wx, wy) = self.resolve_point(window_id, x, y)?;
                return Ok(done.unwrap_or_else(|| json!({ "x": wx, "y": wy, "focusedWindowId": self.focused })));
            }
            Operation::PointerDown { x, y, button } => {
                if let Some(done) = self.pointer_down(x, y, None, button)? {
                    return Ok(done);
                }
            }
            Operation::PointerUp { x, y, button } => self.pointer_up(x, y, None, button)?,
            Operation::Move { x, y, window_id } => {
                let (wx, wy) = self.resolve_point(window_id, x, y)?;
                self.move_pointer(wx, wy);
                return Ok(json!({ "x": wx, "y": wy }));
            }
            Operation::Scroll {
                x,
                y,
                window_id,
                dx,
                dy,
            } => {
                if self.drawer.is_open()
                    && (window_id == Some(NATIVE_DRAWER_ID)
                        || (window_id.is_none() && self.drawer_rect().contains(x, y)))
                {
                    self.drawer.handle_scroll(dy);
                    self.frame_changed();
                    return Ok(json!({ "drawerScroll": dy }));
                }
                // In the overview the wheel moves between rows; nothing under it takes scrolling.
                if window_id.is_none() && self.overview && dy.abs() > dx.abs() && dy.abs() >= 1.0 {
                    let rows: Vec<u32> = self.workspaces_summary().into_iter().map(|w| w.id).collect();
                    let at = rows.iter().position(|id| *id == self.active_workspace).unwrap_or(0);
                    let next = if dy > 0.0 { (at + 1).min(rows.len().saturating_sub(1)) } else { at.saturating_sub(1) };
                    if let Some(row) = rows.get(next).copied() {
                        self.switch_workspace(row);
                    }
                    return Ok(json!({ "activeRow": self.active_workspace }));
                }
                if window_id.is_none() && self.has_workspace_chrome() && dx.abs() > dy.abs() && dx.abs() >= 1.0 {
                    if let Some(band) = self
                        .visible_row_bands()
                        .into_iter()
                        .find(|b| b.outer.contains(x, y))
                    {
                        let entry = self.row_scroll_x.entry(band.workspace_id).or_insert(0);
                        *entry = (*entry + (dx * 3.0).round() as i32).max(0);
                        self.relayout();
                        return Ok(json!({ "row": band.workspace_id, "scrollX": self.row_scroll_x.get(&band.workspace_id).copied().unwrap_or(0) }));
                    }
                }
                let (wx, wy) = self.resolve_point(window_id, x, y)?;
                self.scroll(wx, wy, dx, dy);
            }
            Operation::RawKey { code, pressed } => {
                let state = if pressed { KeyState::Pressed } else { KeyState::Released };
                let outcome = self.key_event(code, state)?;
                self.flush_input();
                match outcome {
                    KeyOutcome::Kept(done) => return Ok(done.unwrap_or_else(|| json!({}))),
                    KeyOutcome::ToApp if pressed => self.note_input_to_focused("key"),
                    KeyOutcome::ToApp => {}
                }
            }
            Operation::Focus { window_id } => {
                self.window(window_id)?;
                self.focus_mapped(window_id);
            }
            Operation::Resize {
                window_id,
                width,
                height,
            } => self.resize(window_id, width, height)?,
            Operation::SetWindowMeta {
                window_id,
                label,
                agent_id,
                status,
            } => {
                self.window(window_id)?;
                if let Some(win) = self.windows.iter_mut().find(|w| w.id == window_id) {
                    if let Some(l) = label {
                        win.meta.label = (!l.is_empty()).then_some(l);
                    }
                    if let Some(a) = agent_id {
                        win.meta.agent_id = (!a.is_empty()).then_some(a);
                    }
                    if let Some(s) = status {
                        win.meta.status = (!s.is_empty()).then_some(s);
                    }
                }
                self.frame_changed();
                return Ok(json!({ "windows": self.windows() }));
            }
            Operation::Close { window_id } => {
                if window_id == NATIVE_DRAWER_ID {
                    self.drawer.close();
                    self.frame_changed();
                } else {
                    self.window(window_id)?.surface.send_close();
                }
            }
            Operation::ClipboardSet { text } => {
                let mime_types: Vec<String> = CLIPBOARD_MIMES[..4].iter().map(|mime| (*mime).into()).collect();
                set_data_device_selection(&self.display, &self.seat, mime_types.clone(), HeldClipboard::Text(Arc::from(text)));
                self.x11_offer_selection(SelectionTarget::Clipboard, Some(mime_types));
            }
            Operation::WaitSettle { .. }
            | Operation::ClipboardGet
            | Operation::Shutdown
            | Operation::Type { .. }
            | Operation::Drag { .. }
            | Operation::Key { .. } => {
                unreachable!()
            }
        }
        Ok(json!({}))
    }

    /// A mouse button going down, from anyone: half of an agent's click or drag, or a person
    /// pressing it in a viewer. The desktop's own controls act on the press and keep it;
    /// anything else goes to the window under the pointer. Returns what the desktop did, if
    /// it kept the press.
    fn pointer_down(&mut self, x: f64, y: f64, window_id: Option<u64>, button: Button) -> crate::Result<Option<Value>> {
        if let Some(done) = self.desktop_click(x, y, window_id)? {
            self.kept_buttons.insert(button);
            return Ok(Some(done));
        }
        let (wx, wy) = self.resolve_point(window_id, x, y)?;
        self.last_click = Some(Click {
            x: wx,
            y: wy,
            actor: self.last_actor.unwrap_or(Actor::Agent),
            seq: self.last_click.map_or(1, |click| click.seq + 1),
        });
        self.press(wx, wy, button);
        Ok(None)
    }

    /// The button coming back up. The release of a press the desktop kept is kept too.
    fn pointer_up(&mut self, x: f64, y: f64, window_id: Option<u64>, button: Button) -> crate::Result<()> {
        if self.kept_buttons.remove(&button) {
            return Ok(());
        }
        let (wx, wy) = self.resolve_point(window_id, x, y)?;
        self.release(wx, wy, button);
        if let Some(wid) = self.focused {
            let row = self.windows.iter().find(|w| w.id == wid && !w.meta.docked).map(|w| w.workspace);
            if row.is_some_and(|row| row != self.active_workspace) {
                self.active_workspace = row.unwrap();
                self.frame_changed();
            }
        }
        self.note_input_to_focused("click");
        Ok(())
    }

    /// A press on one of the desktop's own controls: the Menu, the bar, the timeline, the
    /// overview, an empty row's buttons. `None` when the point belongs to a window.
    fn desktop_click(&mut self, x: f64, y: f64, window_id: Option<u64>) -> crate::Result<Option<Value>> {
        // 1. Command Palette overlay captures clicks when open
        if window_id.is_none() && self.palette.open {
            if let Some(maybe_action) = self.palette.handle_click(x, y) {
                self.frame_changed();
                if let Some(act) = maybe_action {
                    return self.execute_palette_action(act).map(Some);
                }
                return Ok(Some(json!({ "x": x, "y": y, "palette": self.palette.open })));
            }
        }
        // 2. Top status bar
        if window_id.is_none() && self.has_workspace_chrome() && y < f64::from(TOP_BAR_HEIGHT) {
            if let Some(item) = self.toolbar().into_iter().find(|it| {
                x >= f64::from(it.x)
                    && x < f64::from(it.x + it.width)
                    && y >= f64::from(it.y)
                    && y < f64::from(it.y + it.height)
            }) {
                return self.handle_toolbar_action(&item.id).map(Some);
            }
            return Ok(Some(json!({ "x": x, "y": y, "toolbar": true })));
        }
        // 3. System Timeline drawer overlay
        if self.drawer.is_open() {
            if window_id == Some(NATIVE_DRAWER_ID) {
                let spans = self.all_live_spans();
                self.drawer.handle_click(x, y, &spans);
                self.frame_changed();
                return Ok(Some(json!({ "x": x, "y": y, "drawer": self.drawer.tab.map(|t| t.as_str()) })));
            }
            let dr = self.drawer_rect();
            if window_id.is_none() && dr.contains(x, y) {
                let spans = self.all_live_spans();
                self.drawer.handle_click(x - f64::from(dr.x), y - f64::from(dr.y), &spans);
                self.frame_changed();
                return Ok(Some(json!({ "x": x, "y": y, "drawer": self.drawer.tab.map(|t| t.as_str()) })));
            }
        }
        // 4. Rows: a click in the overview, and an empty row's buttons
        if window_id.is_none() && self.has_workspace_chrome() {
            let bands = self.visible_row_bands();
            for band in &bands {
                if !band.content.contains(x, y) {
                    continue;
                }
                // The overview is for finding a window and going to it: clicking a row
                // shows it alone at full size, on the window that was clicked.
                if self.overview {
                    let clicked = self
                        .windows
                        .iter()
                        .rev()
                        .find(|w| w.workspace == band.workspace_id && self.mapped(&w.surface) && w.shown.contains(x, y))
                        .map(|w| w.id);
                    self.overview = false;
                    match clicked {
                        Some(id) => self.go_to_window(id),
                        None => self.switch_workspace(band.workspace_id),
                    }
                    return Ok(Some(json!({ "focusedRow": band.workspace_id, "overview": false, "window": clicked })));
                }
                if band.window_count == 0 {
                    let btns = crate::rows::empty_state_buttons(band.content);
                    if btns.launcher.contains(x, y) {
                        self.open_palette();
                        self.frame_changed();
                        return Ok(Some(json!({ "palette": true })));
                    }
                    if btns.terminal.contains(x, y) {
                        return self.execute_palette_action(crate::palette::PaletteAction::SpawnTerminal).map(Some);
                    }
                }
            }
        }
        Ok(None)
    }

    /// Press the button where a drag starts. The rest of the drag plays out over the next
    /// moments (`drive_drags`), because the app under the pointer has to answer the press
    /// before the button comes back up: a file manager starts moving a file only then.
    #[allow(clippy::too_many_arguments)]
    fn begin_drag(
        &mut self,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        window_id: Option<u64>,
        steps: u16,
        button: Button,
        modifiers: Vec<String>,
    ) -> crate::Result<Result<DragRest, Value>> {
        if !(1..=1024).contains(&steps) {
            return Err("drag steps must be between 1 and 1024".into());
        }
        let from = self.resolve_point(window_id, x1, y1)?;
        let to = self.resolve_point(window_id, x2, y2)?;
        self.hold_modifiers(&modifiers, true)?;
        if let Some(done) = self.pointer_down(x1, y1, window_id, button)? {
            self.pointer_up(x2, y2, window_id, button)?;
            self.hold_modifiers(&modifiers, false)?;
            return Ok(Err(done));
        }
        let path = (1..=steps)
            .map(|step| {
                let t = f64::from(step) / f64::from(steps);
                (from.0 * (1.0 - t) + to.0 * t, from.1 * (1.0 - t) + to.1 * t)
            })
            .collect();
        Ok(Ok(DragRest { path, end: (x2, y2, window_id), button, modifiers }))
    }

    /// Move each drag in progress as far as it is due, and let go at the end of its path.
    pub(super) fn drive_drags(&mut self) {
        let exiting = self.shutdown_started.is_some();
        while let Some(drag) = self.drags.front_mut() {
            // One more step than the path has: the release comes a moment after the last move.
            let due = if exiting { u32::MAX } else { (drag.started.elapsed().as_micros() / DRAG_STEP.as_micros()) as u32 };
            let moves: Vec<(f64, f64)> = (0..due.saturating_sub(drag.sent)).map_while(|_| drag.rest.path.pop_front()).collect();
            drag.sent += moves.len() as u32;
            let finished = drag.rest.path.is_empty() && due > drag.sent;
            for (x, y) in moves {
                self.move_pointer(x, y);
                self.flush_input();
            }
            if !finished {
                return;
            }
            let drag = self.drags.pop_front().unwrap();
            let (x, y, window_id) = drag.rest.end;
            let result = self
                .pointer_up(x, y, window_id, drag.rest.button)
                .and_then(|()| self.hold_modifiers(&drag.rest.modifiers, false).map_err(Into::into));
            let dur_ms = now_ms().saturating_sub(drag.start_ms);
            let detail = result.as_ref().err().map(ToString::to_string).unwrap_or_default();
            self.record_wm_span("wm:drag", "drag", detail, drag.start_ms, dur_ms, result.is_ok());
            let reply = match result {
                Ok(()) => rpc::success(drag.id, json!({})),
                Err(error) => rpc::failure(drag.id, error),
            };
            let _ = drag.response.send(Reply::Value(reply));
        }
    }

    /// Time until a drag in progress is due its next step.
    fn next_drag_due(&self) -> Duration {
        self.drags.front().map_or(Duration::MAX, |drag| {
            (DRAG_STEP * (drag.sent + 1)).saturating_sub(drag.started.elapsed())
        })
    }

    /// `type` and `key` become timed keystrokes, like a person's. The keyboard decides what
    /// each one does when it is pressed.
    fn plan_keys(&mut self, op: Operation) -> crate::Result<(Vec<input::KeyStep>, Value)> {
        Ok(match op {
            Operation::Type { text } => (input::plan_text(&text)?, json!({ "chars": text.chars().count() })),
            Operation::Key { key } => (input::plan_key(&key)?, json!({})),
            _ => unreachable!(),
        })
    }

    /// Start timing how long the focused window takes to answer input.
    fn note_input_to_focused(&mut self, label: &'static str) {
        if let Some(wid) = self.focused {
            self.pending_input.insert(wid, (now_ms(), Instant::now(), label));
        }
    }

    /// Send the keystrokes that are due, one batch per moment, and reply to each finished
    /// `type`/`key` request. Requests play one after another, in arrival order.
    pub(super) fn drive_keys(&mut self) {
        let exiting = self.shutdown_started.is_some();
        while let Some(script) = self.key_scripts.front_mut() {
            let elapsed = script.started.get_or_insert_with(Instant::now).elapsed();
            let mut due = Vec::new();
            while let Some(step) = script.steps.front() {
                if step.at > elapsed && !exiting {
                    break;
                }
                due.push(*step);
                script.steps.pop_front();
            }
            let finished = script.steps.is_empty();
            let label = script.span;
            let mut outcome = Ok(None);
            for step in &due {
                let state = if step.pressed { KeyState::Pressed } else { KeyState::Released };
                match self.key_event(step.code, state) {
                    Ok(KeyOutcome::Kept(Some(done))) => outcome = Ok(Some(done)),
                    Ok(KeyOutcome::Kept(None)) => {}
                    Ok(KeyOutcome::ToApp) if step.pressed => self.note_input_to_focused(label),
                    Ok(KeyOutcome::ToApp) => {}
                    Err(error) => outcome = Err(error),
                }
            }
            if !due.is_empty() {
                self.flush_input();
            }
            let script = self.key_scripts.front_mut().unwrap();
            match outcome {
                // What the desktop did with the keys is the request's answer.
                Ok(Some(done)) => script.payload = done,
                Ok(None) => {}
                Err(error) => {
                    // The desktop could not do what the keys asked. Let go of whatever is held.
                    let script = self.key_scripts.pop_front().unwrap();
                    for step in script.steps.iter().filter(|step| !step.pressed) {
                        let _ = self.key_event(step.code, KeyState::Released);
                    }
                    self.flush_input();
                    self.record_wm_span(&format!("wm:{}", script.span), script.span, error.to_string(), script.start_ms, 0, false);
                    let _ = script.response.send(Reply::Value(rpc::failure(script.id, error)));
                    continue;
                }
            }
            if !finished {
                return;
            }
            let script = self.key_scripts.pop_front().unwrap();
            let dur_ms = now_ms().saturating_sub(script.start_ms);
            let detail = script.payload.to_string();
            self.record_wm_span(&format!("wm:{}", script.span), script.span, detail, script.start_ms, dur_ms, true);
            let _ = script
                .response
                .send(Reply::Value(rpc::success(script.id, script.payload)));
        }
    }

    /// Time until the next keystroke is due.
    fn next_key_due(&self) -> Duration {
        self.key_scripts.front().map_or(Duration::MAX, |script| {
            let (Some(started), Some(step)) = (script.started, script.steps.front()) else {
                return Duration::ZERO;
            };
            step.at.saturating_sub(started.elapsed())
        })
    }

    pub(crate) fn shutdown_delivered(&mut self) {
        self.shutdown_delivered = true;
    }

    pub(crate) fn should_exit(&self) -> bool {
        if let Some(start) = self.shutdown_started {
            return self.shutdown_delivered || start.elapsed() >= Duration::from_secs(1);
        }
        self.exit_on_last_window
            && self.ever_mapped
            && !self.windows.iter().any(|win| self.mapped(&win.surface))
    }

    pub(crate) fn next_tick(&self) -> Duration {
        let now = Instant::now();
        let mut due = if self.viewer_dirty && self.viewer.is_some() {
            VIEW_INTERVAL.saturating_sub(now.duration_since(self.viewer_updated))
        } else {
            Duration::MAX
        };
        due = due.min(self.next_key_due()).min(self.next_drag_due());
        // A waiter can't settle before the latest frame is published; the viewer refresh above
        // already wakes the loop for that.
        let published = self.viewer.is_none() || self.published_seq == self.frame_seq;
        for waiter in &self.waiters {
            due = due.min(
                waiter
                    .timeout
                    .saturating_sub(now.duration_since(waiter.started)),
            );
            if published && (!waiter.require_change || self.frame_seq > waiter.after_seq) {
                due = due.min(
                    waiter
                        .quiet
                        .saturating_sub(now.duration_since(self.last_commit)),
                );
            }
        }
        due
    }

    pub(crate) fn tick(&mut self) {
        self.drive_keys();
        self.drive_drags();
        let now = Instant::now();
        let quiet_for = now.duration_since(self.last_commit);
        // What screenshots show: the published frame, or with no viewer, the state itself.
        let shown = if self.viewer.is_some() { self.published_seq } else { self.frame_seq };
        for waiter in std::mem::take(&mut self.waiters) {
            let changed = shown > waiter.after_seq;
            let settled = quiet_for >= waiter.quiet
                && (changed || !waiter.require_change)
                && shown == self.frame_seq;
            let elapsed = now.duration_since(waiter.started);
            if settled || elapsed >= waiter.timeout || self.should_exit() {
                let _ = waiter.response.send(Reply::Value(rpc::success(
                    waiter.id,
                    json!({
                        "frameSeq": self.frame_seq, "changed": changed, "settled": settled,
                        "elapsedMs": elapsed.as_millis() as u64, "windows": self.windows(),
                    }),
                )));
            } else {
                self.waiters.push(waiter);
            }
        }
        if self.viewer_dirty && now.duration_since(self.viewer_updated) >= VIEW_INTERVAL {
            if let Err(error) = self.refresh_viewer() {
                eprintln!("agent-wm: viewer frame: {error}");
                self.viewer_updated = Instant::now();
            }
        }
        self.children.retain_mut(|(group, child)| {
            !matches!(child.try_wait(), Ok(Some(_))) || signal_group(*group, 0)
        });
        self.drain_proc_spans();
        self.refresh_popup_focus();
    }
}

fn op_span_name(op: &Operation) -> Option<(&'static str, &'static str)> {
    match op {
        Operation::Spawn { .. } => Some(("wm:spawn", "spawn")),
        Operation::Click { .. } => Some(("wm:click", "click")),
        Operation::PointerDown { .. } => Some(("wm:click", "press")),
        Operation::Scroll { .. } => Some(("wm:scroll", "scroll")),
        Operation::Type { .. } => Some(("wm:type", "type")),
        Operation::Key { .. } => Some(("wm:key", "key")),
        Operation::RawKey { .. } => None,
        Operation::Capture { .. } => Some(("wm:capture", "capture")),
        Operation::Layout { .. } => Some(("wm:layout", "layout")),
        Operation::Focus { .. } => Some(("wm:focus", "focus")),
        Operation::Resize { .. } => Some(("wm:resize", "resize")),
        Operation::Close { .. } => Some(("wm:close", "close")),
        _ => None,
    }
}
