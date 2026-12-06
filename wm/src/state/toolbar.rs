use std::collections::BTreeSet;

use serde_json::{json, Value};
use smithay::reexports::{
    wayland_protocols::xdg::shell::server::xdg_toplevel,
    wayland_server::Resource,
};

use crate::{
    drawer::DrawerTab,
    layout::{
        compute_rects_in, compute_row_strip, Column, compute_toolbar, compute_zoomed_rows,
        LayoutMode, WindowMeta, Rect, RowBand, ToolbarItem, WorkspaceSummary, DRAWER_WIDTH,
        TOP_BAR_HEIGHT, WIDTH_PRESETS,
    },
    palette::PaletteAction,
};

use smithay::wayland::shell::xdg::ToplevelSurface;

use super::{PendingSpawn, State, Window};

/// Where the layout puts a window.
#[derive(Clone, Copy)]
struct Placement {
    /// The window's own geometry: the size it is told to be, and where it sits in its row's
    /// layout space.
    rect: Rect,
    /// Whether it has its row to itself.
    alone: bool,
    /// Where it appears on screen. Differs from `rect` only in a row drawn smaller.
    shown: Rect,
}

impl Placement {
    /// A window drawn at its own size.
    fn at(rect: Rect, alone: bool) -> Self {
        Self { rect, alone, shown: rect }
    }
}

/// xdg_wm_base version that introduced the tiled states.
const TILED_STATES_SINCE: u32 = 2;
const TILED_EDGES: [xdg_toplevel::State; 4] = [
    xdg_toplevel::State::TiledLeft,
    xdg_toplevel::State::TiledRight,
    xdg_toplevel::State::TiledTop,
    xdg_toplevel::State::TiledBottom,
];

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

/// Which way a key combination steps through the windows, if it is Alt+Tab or Alt+Shift+Tab.
pub(super) fn window_cycle_step(combo: &str) -> Option<isize> {
    match combo.trim().to_ascii_lowercase().as_str() {
        "alt+tab" => Some(1),
        "alt+shift+tab" | "shift+alt+tab" => Some(-1),
        _ => None,
    }
}

/// The order Alt+Tab walks: `recent` (most recently used first) without windows that have
/// closed, then any open window not in it yet.
fn cycle_order(mut recent: Vec<u64>, open: &[u64]) -> Vec<u64> {
    recent.retain(|id| open.contains(id));
    for id in open {
        if !recent.contains(id) {
            recent.push(*id);
        }
    }
    recent
}

/// The window `delta` steps from the current one, wrapping round; the first when none is current.
fn cycle_step(order: &[u64], current: Option<u64>, delta: isize) -> Option<u64> {
    let Some(at) = current.and_then(|id| order.iter().position(|o| *o == id)) else {
        return order.first().copied();
    };
    order.get((at as isize + delta).rem_euclid(order.len() as isize) as usize).copied()
}

#[cfg(test)]
mod window_cycle_tests {
    use super::*;

    #[test]
    fn alt_tab_walks_back_through_recent_windows_and_wraps() {
        // 3 is in use, 1 was used before it, 2 before that; 4 has opened but was never used.
        let order = cycle_order(vec![3, 1, 2], &[1, 2, 3, 4]);
        assert_eq!(order, [3, 1, 2, 4]);
        assert_eq!(cycle_step(&order, Some(3), 1), Some(1));
        assert_eq!(cycle_step(&order, Some(1), 1), Some(2));
        assert_eq!(cycle_step(&order, Some(4), 1), Some(3));
        assert_eq!(cycle_step(&order, Some(3), -1), Some(4));
    }

    #[test]
    fn closed_windows_drop_out_and_no_current_window_starts_at_the_most_recent() {
        let order = cycle_order(vec![3, 1, 2], &[1, 2]);
        assert_eq!(order, [1, 2]);
        assert_eq!(cycle_step(&order, None, 1), Some(1));
        assert_eq!(cycle_step(&[], None, 1), None);
    }

    #[test]
    fn only_alt_tab_steps_through_windows() {
        assert_eq!(window_cycle_step("alt+Tab"), Some(1));
        assert_eq!(window_cycle_step("alt+shift+Tab"), Some(-1));
        assert_eq!(window_cycle_step("alt+Up"), None);
        assert_eq!(window_cycle_step("super+Tab"), None);
    }
}

impl State {
    pub(super) fn has_workspace_chrome(&self) -> bool {
        self.workspace_chrome || self.dashboard_url.is_some()
    }

    pub(super) fn workspaces_summary(&self) -> Vec<WorkspaceSummary> {
        let mut ids: BTreeSet<u32> = BTreeSet::new();
        ids.insert(1);
        ids.insert(self.active_workspace);
        for &id in self.workspace_names.keys() {
            ids.insert(id);
        }
        for w in &self.windows {
            if !w.meta.docked && self.mapped(&w.surface) {
                ids.insert(w.workspace);
            }
        }
        ids.into_iter()
            .map(|id| {
                let mut count = 0usize;
                let mut has_agent = false;
                for w in &self.windows {
                    if !w.meta.docked && w.workspace == id && self.mapped(&w.surface) {
                        count += 1;
                        if w.meta.agent_id.is_some()
                            || w.meta.label.as_deref().is_some_and(|l| {
                                matches!(l, "Codex" | "Claude" | "Pi" | "Agy")
                            })
                        {
                            has_agent = true;
                        }
                    }
                }
                let name = self
                    .workspace_names
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| format!("Row {id}"));
                WorkspaceSummary {
                    id,
                    name,
                    window_count: count,
                    active: id == self.active_workspace,
                    has_agent,
                }
            })
            .collect()
    }

    pub(super) fn next_free_workspace(&self) -> u32 {
        let used: BTreeSet<u32> = self.workspaces_summary().into_iter().map(|w| w.id).collect();
        (1..=99).find(|id| !used.contains(id)).unwrap_or(1)
    }

    pub(super) fn switch_workspace(&mut self, ws: u32) {
        let ws = ws.max(1);
        self.active_workspace = ws;
        self.fullscreen_window = None;
        let next_focus = self
            .windows
            .iter()
            .rev()
            .find(|w| !w.meta.docked && w.workspace == ws && self.mapped(&w.surface))
            .map(|w| (w.id, w.surface.wl_surface().clone()));
        self.set_focus(next_focus);
        // After the focus moves: the row scrolls to whichever window has it.
        self.relayout();
        self.frame_changed();
    }

    /// Shows every row at a smaller size (the overview), or goes back to the active row alone.
    pub(super) fn set_overview(&mut self, on: bool) {
        self.overview = on;
        if on {
            self.fullscreen_window = None;
        }
        self.relayout();
    }

    pub(super) fn work_area(&self) -> Rect {
        let area = self.canvas_area();
        if self.has_workspace_chrome() && area.width > 40 && area.height > 40 {
            Rect {
                x: area.x + 10,
                y: area.y + 10,
                width: area.width - 20,
                height: area.height - 20,
            }
        } else {
            area
        }
    }

    pub(super) fn visible_row_bands(&self) -> Vec<RowBand> {
        compute_zoomed_rows(self.work_area(), &self.workspaces_summary(), self.active_workspace, self.overview, 10)
    }

    pub(super) fn toolbar(&self) -> Vec<ToolbarItem> {
        if !self.has_workspace_chrome() {
            return Vec::new();
        }
        let workspaces = self.workspaces_summary();
        let err_count = self.span_log.error_count();
        compute_toolbar(
            self.size,
            self.overview,
            self.palette.open,
            self.drawer.active_name(),
            &workspaces,
            err_count,
        )
    }

    pub(super) fn drawer_rect(&self) -> Rect {
        let top = if self.has_workspace_chrome() { TOP_BAR_HEIGHT } else { 0 };
        let w = (DRAWER_WIDTH + 20).min((self.size.0 as i32 - 200).max(380));
        Rect {
            x: (self.size.0 as i32 - w).max(0),
            y: top,
            width: w,
            height: (self.size.1 as i32 - top).max(200),
        }
    }

    pub(super) fn canvas_area(&self) -> Rect {
        let top = if self.has_workspace_chrome() { TOP_BAR_HEIGHT } else { 0 };
        let has_docked = self.drawer.is_open()
            || self
                .windows
                .iter()
                .any(|w| w.meta.docked && self.mapped(&w.surface));
        let right = if has_docked {
            self.drawer_rect().x
        } else {
            self.size.0 as i32
        };
        Rect {
            x: 0,
            y: top,
            width: right.max(200),
            height: (self.size.1 as i32 - top).max(200),
        }
    }

    /// Where every window goes: its rectangle and whether it has its row to itself, plus each
    /// row's horizontal scroll. `joining` is a window about to appear, placed as if it already
    /// had, so it can be told its size before it draws its first frame.
    fn plan_layout(&self, joining: Option<u64>) -> (std::collections::HashMap<u64, Placement>, Vec<(u32, i32)>) {
        let present = |w: &Window| self.mapped(&w.surface) || joining == Some(w.id);
        let mut scrolls = Vec::new();
        let gap = if self.has_workspace_chrome() { 8 } else { 4 };
        let mut rect_by_id: std::collections::HashMap<u64, Placement> = std::collections::HashMap::new();

        if self.has_workspace_chrome() {
            let bands = self.visible_row_bands();
            let mut band_of: std::collections::HashMap<u64, &RowBand> = std::collections::HashMap::new();
            for band in &bands {
                let row_wins: Vec<(u64, Column)> = self
                    .windows
                    .iter()
                    .filter(|w| {
                        !w.meta.docked
                            && w.surface.parent().is_none()
                            && w.workspace == band.workspace_id
                            && present(w)
                    })
                    .map(|w| {
                        let (min_width, _) = self.min_size(w.surface.wl_surface());
                        (w.id, Column { fraction: w.width_fraction, min_width })
                    })
                    .collect();
                if row_wins.is_empty() {
                    continue;
                }
                // Always the row's full-size area, however small the row is drawn.
                let space = band.full;
                if let Some(fs_id) = self.fullscreen_window {
                    if row_wins.iter().any(|(id, _)| *id == fs_id) {
                        rect_by_id.insert(fs_id, Placement { rect: space, alone: true, shown: band.on_screen(space) });
                        band_of.insert(fs_id, band);
                        continue;
                    }
                }
                let columns: Vec<Column> = row_wins.iter().map(|(_, column)| *column).collect();
                let mut scroll_x = self.row_scroll_x.get(&band.workspace_id).copied().unwrap_or(0);
                let view = band.view_width();
                let (mut rects, max_scroll) = compute_row_strip(space, view, &columns, scroll_x, gap);
                scroll_x = scroll_x.clamp(0, max_scroll);
                // Keep focused window framed cleanly inside its row strip (for a focused dialog,
                // its parent window).
                if let Some(fid) = self.focused.map(|f| self.dialog_parent(f).unwrap_or(f)) {
                    if let Some(pos) = row_wins.iter().position(|(id, _)| *id == fid) {
                        let r = rects[pos];
                        let left_bound = space.x;
                        let right_bound = space.x + view;
                        let mut delta = 0i32;
                        if r.x < left_bound {
                            delta = r.x - left_bound;
                        } else if r.x + r.width > right_bound {
                            delta = (r.x + r.width) - right_bound;
                        }
                        if delta != 0 {
                            scroll_x = (scroll_x + delta).clamp(0, max_scroll);
                            let (shifted, _) = compute_row_strip(space, view, &columns, scroll_x, gap);
                            rects = shifted;
                        }
                    }
                }
                scrolls.push((band.workspace_id, scroll_x));
                // Not whether other rows are on screen too: the overview changes nothing a window
                // is told.
                let is_single_full = row_wins.len() == 1;
                for ((id, _), rect) in row_wins.into_iter().zip(rects.into_iter()) {
                    rect_by_id.insert(id, Placement { rect, alone: is_single_full, shown: band.on_screen(rect) });
                    band_of.insert(id, band);
                }
            }
            // Dialogs float at their own size, centered over their parent, inside the work area.
            // Like their parent they are placed in its row's full-size layout, and drawn as
            // much smaller as that row is.
            let area = self.work_area();
            let dialogs: Vec<(u64, Option<u64>, (i32, i32))> = self
                .windows
                .iter()
                .filter(|w| !w.meta.docked && w.surface.parent().is_some() && present(w))
                .map(|w| {
                    let natural = self.natural_size(w.surface.wl_surface()).unwrap_or((640, 420));
                    (w.id, self.dialog_parent(w.id), natural)
                })
                .collect();
            for (id, parent, (nw, nh)) in dialogs {
                let width = nw.clamp(120, (area.width * 95 / 100).max(120));
                let height = nh.clamp(80, (area.height * 95 / 100).max(80));
                let anchor = parent.and_then(|p| rect_by_id.get(&p).map(|placed| placed.rect)).unwrap_or(area);
                let x = (anchor.x + (anchor.width - width) / 2).clamp(area.x, area.x + area.width - width);
                let y = (anchor.y + (anchor.height - height) / 2).clamp(area.y, area.y + area.height - height);
                let rect = Rect { x, y, width, height };
                let shown = parent.and_then(|p| band_of.get(&p)).map_or(rect, |band| band.on_screen(rect));
                rect_by_id.insert(id, Placement { rect, alone: false, shown });
            }
        } else {
            // Headless / chrome-less mode (e.g. single app `blind-check surface --url`): preserve classic tiling.
            let work_area = self.work_area();
            let active_ids: Vec<u64> = self
                .windows
                .iter()
                .filter(|w| !w.meta.docked && w.workspace == self.active_workspace && present(w))
                .map(|w| w.id)
                .collect();
            let effective_mode = if self.fullscreen_window.is_some() || self.layout == LayoutMode::Stack {
                LayoutMode::Stack
            } else {
                LayoutMode::Tile
            };
            let rects = compute_rects_in(effective_mode, work_area, active_ids.len(), gap);
            let maximized = effective_mode == LayoutMode::Stack || active_ids.len() <= 1;
            for (id, rect) in active_ids.into_iter().zip(rects.into_iter()) {
                rect_by_id.insert(id, Placement::at(rect, maximized));
            }
        }
        (rect_by_id, scrolls)
    }

    pub(super) fn relayout(&mut self) {
        let drawer = self.drawer_rect();
        let (rect_by_id, scrolls) = self.plan_layout(None);
        self.row_scroll_x.extend(scrolls);
        let naturals: std::collections::HashMap<u64, (i32, i32)> = self
            .windows
            .iter()
            .filter(|w| w.surface.parent().is_some())
            .filter_map(|w| self.natural_size(w.surface.wl_surface()).map(|n| (w.id, n)))
            .collect();
        for window in &mut self.windows {
            if !window.surface.alive() || !self.pixels.contains_key(&window.surface.wl_surface().id()) {
                continue;
            }
            let Placement { rect, alone: is_max, shown } = if window.meta.docked {
                Placement::at(drawer, true)
            } else if let Some(&placed) = rect_by_id.get(&window.id) {
                placed
            } else {
                continue;
            };
            window.shown = shown;
            let resized = window.rect.width != rect.width || window.rect.height != rect.height;
            window.rect = rect;
            if resized {
                window.surface_rev = window.surface_rev.saturating_add(1);
            }
            if window.surface.parent().is_some() {
                // Floating dialog: only shrink it if it doesn't fit; never force a tile size.
                let too_big = naturals.get(&window.id).is_some_and(|(w, h)| *w > rect.width || *h > rect.height);
                window.surface.with_pending_state(|state| {
                    state.size = too_big.then(|| (rect.width, rect.height).into());
                    state.states.unset(xdg_toplevel::State::Maximized);
                    for edge in TILED_EDGES {
                        state.states.unset(edge);
                    }
                });
                window.surface.send_pending_configure();
                continue;
            }
            fix_size(&window.surface, rect, is_max);
            window.surface.send_pending_configure();
        }
        self.frame_changed();
    }

    /// Gives a window that is about to appear the size its place in the layout will have, so its
    /// first frame is already the right size.
    pub(super) fn size_before_first_frame(&self, window_id: u64, surface: &ToplevelSurface) {
        if let Some(placed) = self.plan_layout(Some(window_id)).0.get(&window_id) {
            fix_size(surface, placed.rect, placed.alone);
        }
    }

    pub(super) fn spawn_terminal_in(&mut self, workspace: u32, extra_cmd: Option<&str>) -> crate::Result<u32> {
        let foot_font = "DejaVu Sans Mono:size=11";
        let mut cmd: Vec<String> = vec!["foot".into()];
        if extra_cmd.is_some() {
            cmd.push("-H".into());
        }
        cmd.push("-f".into());
        cmd.push(foot_font.into());
        if let Some(c) = extra_cmd {
            cmd.push("--".into());
            cmd.push("bash".into());
            cmd.push("-lc".into());
            cmd.push(c.into());
        } else if self.shell_hook_path.exists() {
            cmd.push("--".into());
            cmd.push("bash".into());
            cmd.push("--rcfile".into());
            cmd.push(self.shell_hook_path.to_string_lossy().into_owned());
        }
        let pid = self.spawn(&cmd, None, None)?;
        self.pending_spawns.push(PendingSpawn {
            pid,
            meta: WindowMeta {
                label: Some("Terminal".into()),
                status: Some("running".into()),
                ..WindowMeta::default()
            },
            workspace,
        });
        Ok(pid)
    }

    pub(super) fn spawn_agent_in(&mut self, runtime: &str, new_workspace: bool) -> crate::Result<u32> {
        let foot_font = "DejaVu Sans Mono:size=11";
        let label = match runtime {
            "codex" => "Codex",
            "claude" => "Claude",
            "pi" => "Pi",
            "agy" => "Agy",
            other => other,
        };
        let target_ws = if new_workspace {
            let ws = self.next_free_workspace();
            self.workspace_names.insert(ws, label.to_string());
            self.active_workspace = ws;
            ws
        } else {
            self.active_workspace
        };
        let mut cmd: Vec<String> = vec![
            "foot".into(),
            "-H".into(),
            "-f".into(),
            foot_font.into(),
            "--".into(),
            runtime.into(),
        ];
        if runtime == "codex" {
            // The workspace folder's trust comes from the harness-owned Codex home
            // (agent_homes::prepare); the WM never edits agent config.
            cmd.push("--no-daemon".into());
        }
        let pid = self.spawn(&cmd, None, None)?;
        self.pending_spawns.push(PendingSpawn {
            pid,
            meta: WindowMeta {
                label: Some(label.into()),
                status: Some("running".into()),
                ..WindowMeta::default()
            },
            workspace: target_ws,
        });
        self.frame_changed();
        Ok(pid)
    }

    pub(super) fn execute_palette_action(&mut self, action: PaletteAction) -> crate::Result<Value> {
        match action {
            PaletteAction::SpawnTerminal => {
                let pid = self.spawn_terminal_in(self.active_workspace, None)?;
                Ok(json!({ "action": "spawn-terminal", "pid": pid, "workspace": self.active_workspace }))
            }
            PaletteAction::SpawnBrowser => {
                // Launch the system browser as any launcher would; environment-specific flags
                // (e.g. the container's /etc/chromium.d) belong to the environment, not the WM.
                let cmd: Vec<String> = vec!["chromium".into()];
                let pid = self.spawn(&cmd, None, None)?;
                self.pending_spawns.push(PendingSpawn {
                    pid,
                    meta: WindowMeta {
                        label: Some("Browser".into()),
                        status: Some("running".into()),
                        ..WindowMeta::default()
                    },
                            workspace: self.active_workspace,
                });
                Ok(json!({ "action": "spawn-browser", "pid": pid }))
            }
            PaletteAction::SpawnAgent {
                runtime,
                new_workspace,
            } => {
                let pid = self.spawn_agent_in(&runtime, new_workspace)?;
                Ok(json!({ "action": "spawn-agent", "runtime": runtime, "pid": pid, "workspace": self.active_workspace }))
            }
            PaletteAction::SpawnCommand { label, cmd } => {
                let pid = self.spawn(&cmd, None, None)?;
                self.pending_spawns.push(PendingSpawn {
                    pid,
                    meta: WindowMeta {
                        label: Some(label),
                        status: Some("running".into()),
                        ..WindowMeta::default()
                    },
                            workspace: self.active_workspace,
                });
                Ok(json!({ "action": "spawn-command", "pid": pid }))
            }
            PaletteAction::RunInTerminal(command_str) => {
                let pid = self.spawn_terminal_in(self.active_workspace, Some(&command_str))?;
                Ok(json!({ "action": "run-in-terminal", "pid": pid }))
            }
            PaletteAction::NewWorkspace => {
                let ws = self.next_free_workspace();
                self.switch_workspace(ws);
                Ok(json!({ "action": "new-workspace", "workspace": ws }))
            }
            PaletteAction::ToggleOverview => {
                self.set_overview(!self.overview);
                Ok(json!({ "action": "toggle-overview", "overview": self.overview }))
            }
            PaletteAction::ToggleTimeline => {
                self.toggle_native_drawer(DrawerTab::Flamechart);
                Ok(json!({ "action": "toggle-timeline", "drawer": self.drawer.active_name() }))
            }
            PaletteAction::ToggleFullscreen => {
                self.fullscreen_window = if self.fullscreen_window.is_some() {
                    None
                } else {
                    self.focused
                };
                self.relayout();
                Ok(json!({ "action": "toggle-fullscreen", "fullscreen": self.fullscreen_window }))
            }
            PaletteAction::FocusWindow(id) => {
                self.overview = false;
                self.go_to_window(id);
                Ok(json!({ "action": "go-to-window", "window": id, "row": self.active_workspace }))
            }
            PaletteAction::CloseWindow => {
                let closed = self.focused;
                if let Some(wid) = closed {
                    if let Ok(win) = self.window(wid) {
                        win.surface.send_close();
                    }
                }
                Ok(json!({ "action": "close-window", "window": closed }))
            }
            PaletteAction::MoveWindowToNewRow => {
                let target = self.next_free_workspace();
                self.move_focused_to_row(target);
                Ok(json!({ "action": "move-window-new-row", "workspace": target }))
            }
            PaletteAction::MoveWindowRow(delta) => {
                let target = if delta < 0 {
                    self.active_workspace.saturating_sub(1).max(1)
                } else {
                    self.active_workspace + 1
                };
                self.move_focused_to_row(target);
                Ok(json!({ "action": "move-window-row", "workspace": target }))
            }
        }
    }

    pub(super) fn handle_toolbar_action(&mut self, id: &str) -> crate::Result<Value> {
        if let Some(ws_str) = id.strip_prefix("ws-") {
            if ws_str == "new" {
                return self.execute_palette_action(PaletteAction::NewWorkspace);
            }
            if let Ok(ws_id) = ws_str.parse::<u32>() {
                self.palette.close();
                if self.active_workspace == ws_id && self.overview {
                    self.overview = false;
                }
                self.switch_workspace(ws_id);
                return Ok(json!({ "toolbarAction": id, "workspace": ws_id, "overview": self.overview }));
            }
        }
        match id {
            "palette" => {
                if self.palette.open {
                    self.palette.close();
                } else {
                    self.open_palette();
                }
                self.frame_changed();
                Ok(json!({ "toolbarAction": id, "palette": self.palette.open }))
            }
            "overview" => {
                self.set_overview(!self.overview);
                Ok(json!({ "toolbarAction": id, "overview": self.overview }))
            }
            "drawer-timeline" | "drawer-telemetry" => {
                self.palette.close();
                self.toggle_native_drawer(DrawerTab::Flamechart);
                Ok(json!({ "toolbarAction": id, "drawer": self.drawer.active_name() }))
            }
            "drawer-models" => {
                self.palette.close();
                self.toggle_native_drawer(DrawerTab::Models);
                Ok(json!({ "toolbarAction": id, "drawer": self.drawer.active_name() }))
            }
            "spawn-term" => self.execute_palette_action(PaletteAction::SpawnTerminal),
            "spawn-codex" => self.execute_palette_action(PaletteAction::SpawnAgent {
                runtime: "codex".into(),
                new_workspace: true,
            }),
            "spawn-claude" => self.execute_palette_action(PaletteAction::SpawnAgent {
                runtime: "claude".into(),
                new_workspace: true,
            }),
            "spawn-pi" => self.execute_palette_action(PaletteAction::SpawnAgent {
                runtime: "pi".into(),
                new_workspace: true,
            }),
            "spawn-agy" => self.execute_palette_action(PaletteAction::SpawnAgent {
                runtime: "agy".into(),
                new_workspace: true,
            }),
            "clock" => Ok(json!({ "toolbarAction": "clock" })),
            _ => Ok(json!({ "toolbarAction": id, "ignored": true })),
        }
    }

    /// Opens the Menu, listing the open windows along with what can be started.
    pub(super) fn open_palette(&mut self) {
        let windows: Vec<crate::palette::OpenWindow> = self
            .windows()
            .into_iter()
            .filter(|w| !w.docked)
            .map(|w| crate::palette::OpenWindow {
                id: w.id,
                title: w.title.unwrap_or_default(),
                app: w.app_id.unwrap_or_default(),
                row: w.workspace,
            })
            .collect();
        self.palette.open(self.focused.is_some(), &windows);
    }

    /// Shows a window wherever it is: its row, scrolled to it, with the keyboard.
    pub(super) fn go_to_window(&mut self, id: u64) {
        let Some(row) = self.windows.iter().find(|w| w.id == id && self.mapped(&w.surface)).map(|w| w.workspace) else {
            return;
        };
        // Not `switch_workspace`: that focuses the row's last window on the way, which would
        // count as having used it.
        if row != self.active_workspace {
            self.active_workspace = row;
            self.fullscreen_window = None;
        }
        self.focus_mapped(id);
        self.relayout();
        self.frame_changed();
    }

    /// Alt+Tab: the window used before this one; pressed again, the one before that.
    pub(super) fn cycle_windows(&mut self, delta: isize) {
        let open: Vec<u64> = self
            .windows
            .iter()
            .filter(|w| !w.meta.docked && self.mapped(&w.surface))
            .map(|w| w.id)
            .collect();
        let recent = self.focus_history.iter().rev().copied();
        let order = cycle_order(self.window_cycle.take().unwrap_or_else(|| recent.collect()), &open);
        if let Some(next) = cycle_step(&order, self.focused, delta) {
            self.go_to_window(next);
        }
        self.window_cycle = Some(order);
    }

    /// Any other input ends a run of Alt+Tab: the window arrived at becomes the most recent,
    /// and the ones passed on the way keep their places.
    pub(super) fn end_window_cycle(&mut self) {
        if let Some(order) = self.window_cycle.take() {
            self.focus_history = order.into_iter().rev().filter(|id| Some(*id) != self.focused).collect();
            self.focus_history.extend(self.focused);
        }
    }

    pub(super) fn cycle_focus(&mut self, delta: isize) {
        let ids: Vec<u64> = self
            .windows
            .iter()
            .filter(|w| !w.meta.docked && w.workspace == self.active_workspace && self.mapped(&w.surface))
            .map(|w| w.id)
            .collect();
        if ids.is_empty() {
            return;
        }
        let cur = self
            .focused
            .and_then(|f| ids.iter().position(|&id| id == f))
            .unwrap_or(0);
        let next_idx = (cur as isize + delta).rem_euclid(ids.len() as isize) as usize;
        self.focus_mapped(ids[next_idx]);
        self.relayout();
    }

    pub(super) fn focus_adjacent_row(&mut self, delta: isize) {
        let rows: Vec<u32> = self.workspaces_summary().into_iter().map(|w| w.id).collect();
        if rows.len() <= 1 {
            return;
        }
        let cur = rows
            .iter()
            .position(|&id| id == self.active_workspace)
            .unwrap_or(0);
        let next_idx = (cur as isize + delta).clamp(0, rows.len() as isize - 1) as usize;
        self.switch_workspace(rows[next_idx]);
    }

    pub(super) fn swap_focused_in_row(&mut self, delta: isize) {
        let Some(fid) = self.focused else { return };
        let row_positions: Vec<usize> = self
            .windows
            .iter()
            .enumerate()
            .filter(|(_, w)| !w.meta.docked && w.workspace == self.active_workspace && self.mapped(&w.surface))
            .map(|(i, _)| i)
            .collect();
        let Some(pos) = row_positions.iter().position(|&i| self.windows[i].id == fid) else {
            return;
        };
        let target = (pos as isize + delta).clamp(0, row_positions.len() as isize - 1) as usize;
        if target != pos {
            self.windows.swap(row_positions[pos], row_positions[target]);
            self.relayout();
        }
    }

    pub(super) fn move_focused_to_row(&mut self, target_ws: u32) {
        let Some(fid) = self.focused else { return };
        let target_ws = target_ws.max(1);
        if let Some(w) = self.windows.iter_mut().find(|w| w.id == fid && !w.meta.docked) {
            w.workspace = target_ws;
            self.active_workspace = target_ws;
            self.relayout();
        }
    }

    pub(super) fn resize_focused_width(&mut self, delta: isize) {
        let Some(fid) = self.focused else { return };
        let row_count = self
            .windows
            .iter()
            .filter(|w| !w.meta.docked && w.workspace == self.active_workspace && self.mapped(&w.surface))
            .count();
        if let Some(w) = self.windows.iter_mut().find(|w| w.id == fid && !w.meta.docked) {
            let cur = if w.width_fraction <= 0.01 {
                if row_count <= 1 { 1.0 } else { 0.5 }
            } else {
                w.width_fraction
            };
            let cur_idx = WIDTH_PRESETS
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| (*a - cur).abs().total_cmp(&(*b - cur).abs()))
                .map(|(i, _)| i)
                .unwrap_or(1);
            let next_idx = if delta == 0 {
                (cur_idx + 1) % WIDTH_PRESETS.len()
            } else {
                (cur_idx as isize + delta).clamp(0, WIDTH_PRESETS.len() as isize - 1) as usize
            };
            w.width_fraction = WIDTH_PRESETS[next_idx];
            self.fullscreen_window = None;
            self.relayout();
        }
    }

    pub(super) fn toggle_native_drawer(&mut self, tab: DrawerTab) {
        if self.drawer.is_open() && (tab == DrawerTab::Flamechart || self.drawer.tab == Some(tab)) {
            self.drawer.close();
        } else {
            let live_spans = self.all_live_spans();
            self.drawer.open(tab, &live_spans);
        }
        self.relayout();
    }

    pub(super) fn try_wm_key_combo(&mut self, combo: &str) -> crate::Result<Option<Value>> {
        let lower = combo.trim().to_ascii_lowercase();

        // Alt belongs to the apps (Alt+F4, Alt+Up, menu letters). Alt+Tab alone is the desktop's.
        if let Some(delta) = window_cycle_step(&lower) {
            if !self.has_workspace_chrome() {
                return Ok(None);
            }
            self.palette.close();
            self.cycle_windows(delta);
            return Ok(Some(json!({ "shortcut": "switch-window", "focused": self.focused, "row": self.active_workspace })));
        }

        // Command Palette keyboard routing when open
        if self.palette.open {
            match lower.as_str() {
                "escape" | "esc" => {
                    self.palette.close();
                    self.frame_changed();
                    return Ok(Some(json!({ "palette": false })));
                }
                "enter" | "return" => {
                    if let Some(act) = self.palette.confirm() {
                        self.frame_changed();
                        return self.execute_palette_action(act).map(Some);
                    }
                    self.frame_changed();
                    return Ok(Some(json!({ "palette": false })));
                }
                "backspace" => {
                    self.palette.backspace();
                    self.frame_changed();
                    return Ok(Some(json!({ "paletteQuery": self.palette.query })));
                }
                "up" => {
                    self.palette.move_selection(-1);
                    self.frame_changed();
                    return Ok(Some(json!({ "paletteSelected": self.palette.selected })));
                }
                "down" => {
                    self.palette.move_selection(1);
                    self.frame_changed();
                    return Ok(Some(json!({ "paletteSelected": self.palette.selected })));
                }
                "ctrl+a" => {
                    self.palette.select_all();
                    self.frame_changed();
                    return Ok(Some(json!({ "paletteQuery": self.palette.query })));
                }
                "ctrl+backspace" => {
                    self.palette.delete_word();
                    self.frame_changed();
                    return Ok(Some(json!({ "paletteQuery": self.palette.query })));
                }
                // A single key types itself, as it does for a person typing in the box.
                k if k == "space" || combo.trim().chars().count() == 1 => {
                    let ch = if k == "space" { " ".to_string() } else { combo.trim().to_string() };
                    self.palette.push_text(&ch);
                    self.frame_changed();
                    return Ok(Some(json!({ "paletteQuery": self.palette.query })));
                }
                // Super shortcuts are handled below; any other key stays in the Menu instead of
                // reaching the window behind it.
                k if !(k.starts_with("super+") || k.starts_with("meta+")) => {
                    return Ok(Some(json!({ "paletteQuery": self.palette.query })));
                }
                _ => {}
            }
        }

        // Escape dismisses Timeline overlay
        if matches!(lower.as_str(), "escape" | "esc") && self.drawer.is_open() {
            self.drawer.close();
            self.relayout();
            return Ok(Some(json!({ "drawer": null })));
        }

        if !self.has_workspace_chrome() {
            return Ok(None);
        }

        // Desktop shortcuts are on Super (also called Meta).
        let key_part = lower.strip_prefix("super+").or_else(|| lower.strip_prefix("meta+"));
        let Some(k) = key_part else {
            return Ok(None);
        };
        match k {
            "space" => {
                if self.palette.open {
                    self.palette.close();
                } else {
                    self.open_palette();
                }
                self.frame_changed();
                Ok(Some(json!({ "shortcut": "palette", "open": self.palette.open })))
            }
            "return" | "enter" => self.execute_palette_action(PaletteAction::SpawnTerminal).map(Some),
            "tab" => self.execute_palette_action(PaletteAction::ToggleOverview).map(Some),
            "-" | "minus" => {
                self.set_overview(true);
                Ok(Some(json!({ "shortcut": "overview", "overview": true })))
            }
            "=" | "equal" | "+" | "plus" | "0" => {
                self.set_overview(false);
                Ok(Some(json!({ "shortcut": "overview", "overview": false })))
            }
            "p" => self.execute_palette_action(PaletteAction::ToggleTimeline).map(Some),
            "f" => self.execute_palette_action(PaletteAction::ToggleFullscreen).map(Some),
            "r" => {
                self.resize_focused_width(0);
                Ok(Some(json!({ "shortcut": "cycle-width" })))
            }
            "n" => self.execute_palette_action(PaletteAction::NewWorkspace).map(Some),
            "w" | "q" => {
                if let Some(wid) = self.focused {
                    if let Ok(win) = self.window(wid) {
                        win.surface.send_close();
                    }
                }
                Ok(Some(json!({ "shortcut": "close" })))
            }
            "h" | "left" => {
                self.cycle_focus(-1);
                Ok(Some(json!({ "shortcut": "focus-prev", "focused": self.focused })))
            }
            "l" | "right" => {
                self.cycle_focus(1);
                Ok(Some(json!({ "shortcut": "focus-next", "focused": self.focused })))
            }
            "j" | "down" => {
                self.focus_adjacent_row(1);
                Ok(Some(json!({ "shortcut": "row-down", "workspace": self.active_workspace })))
            }
            "k" | "up" => {
                self.focus_adjacent_row(-1);
                Ok(Some(json!({ "shortcut": "row-up", "workspace": self.active_workspace })))
            }
            "shift+h" | "shift+left" => {
                self.swap_focused_in_row(-1);
                Ok(Some(json!({ "shortcut": "swap-left" })))
            }
            "shift+l" | "shift+right" => {
                self.swap_focused_in_row(1);
                Ok(Some(json!({ "shortcut": "swap-right" })))
            }
            "shift+j" | "shift+down" => {
                let target = self.active_workspace + 1;
                self.move_focused_to_row(target);
                Ok(Some(json!({ "shortcut": "move-row-down", "workspace": target })))
            }
            "shift+k" | "shift+up" => {
                let target = self.active_workspace.saturating_sub(1).max(1);
                self.move_focused_to_row(target);
                Ok(Some(json!({ "shortcut": "move-row-up", "workspace": target })))
            }
            "ctrl+h" | "ctrl+left" => {
                self.resize_focused_width(-1);
                Ok(Some(json!({ "shortcut": "shrink-width" })))
            }
            "ctrl+l" | "ctrl+right" => {
                self.resize_focused_width(1);
                Ok(Some(json!({ "shortcut": "grow-width" })))
            }
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" => {
                let ws: u32 = k.parse().unwrap_or(1);
                self.switch_workspace(ws);
                Ok(Some(json!({ "shortcut": "workspace", "workspace": ws })))
            }
            s if s.starts_with("shift+") && s.len() == 7 => {
                if let Ok(ws) = s[6..].parse::<u32>() {
                    if (1..=9).contains(&ws) {
                        self.move_focused_to_row(ws);
                        return Ok(Some(json!({ "shortcut": "move-to-row", "workspace": ws })));
                    }
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    pub(super) fn try_wm_raw_key(&mut self, code: u32, pressed: bool) -> crate::Result<Option<Value>> {
        match code {
            125 | 126 => {
                self.mod_super = pressed;
                return Ok(None);
            }
            56 | 100 => {
                self.mod_alt = pressed;
                return Ok(None);
            }
            42 | 54 => {
                self.mod_shift = pressed;
                return Ok(None);
            }
            29 | 97 => {
                self.mod_ctrl = pressed;
                return Ok(None);
            }
            _ => {}
        }
        if !pressed {
            return Ok(if self.palette.open { Some(json!({ "palette": true })) } else { None });
        }

        if self.mod_alt && !self.mod_super && code == 15 {
            return self.try_wm_key_combo(if self.mod_shift { "alt+shift+tab" } else { "alt+tab" });
        }

        // Intercept Super shortcuts
        if self.has_workspace_chrome() && self.mod_super {
            let mapped = if self.mod_shift {
                match code {
                    35 | 105 => Some("super+shift+left"),
                    38 | 106 => Some("super+shift+right"),
                    36 | 108 => Some("super+shift+down"),
                    37 | 103 => Some("super+shift+up"),
                    2 => Some("super+shift+1"),
                    3 => Some("super+shift+2"),
                    4 => Some("super+shift+3"),
                    5 => Some("super+shift+4"),
                    6 => Some("super+shift+5"),
                    7 => Some("super+shift+6"),
                    8 => Some("super+shift+7"),
                    9 => Some("super+shift+8"),
                    10 => Some("super+shift+9"),
                    _ => None,
                }
            } else if self.mod_ctrl {
                match code {
                    35 | 105 => Some("super+ctrl+left"),
                    38 | 106 => Some("super+ctrl+right"),
                    _ => None,
                }
            } else {
                match code {
                    57 => Some("super+space"),
                    28 => Some("super+return"),
                    15 => Some("super+tab"),
                    12 => Some("super+-"),
                    13 => Some("super+="),
                    11 => Some("super+0"),
                    25 => Some("super+p"),
                    33 => Some("super+f"),
                    19 => Some("super+r"),
                    49 => Some("super+n"),
                    17 => Some("super+w"),
                    16 => Some("super+q"),
                    35 | 105 => Some("super+left"),
                    38 | 106 => Some("super+right"),
                    36 | 108 => Some("super+down"),
                    37 | 103 => Some("super+up"),
                    2 => Some("super+1"),
                    3 => Some("super+2"),
                    4 => Some("super+3"),
                    5 => Some("super+4"),
                    6 => Some("super+5"),
                    7 => Some("super+6"),
                    8 => Some("super+7"),
                    9 => Some("super+8"),
                    10 => Some("super+9"),
                    _ => None,
                }
            };
            if let Some(combo) = mapped {
                return self.try_wm_key_combo(combo);
            }
        }

        // Route raw evdev keys into Command Palette when open
        if self.palette.open {
            if self.mod_ctrl {
                return match code {
                    30 => self.try_wm_key_combo("ctrl+a"),
                    14 => self.try_wm_key_combo("ctrl+backspace"),
                    // Other Ctrl combos do nothing in the search box (and don't type a letter).
                    _ => Ok(Some(json!({ "paletteQuery": self.palette.query }))),
                };
            }
            match code {
                1 => return self.try_wm_key_combo("escape"),
                28 => return self.try_wm_key_combo("enter"),
                14 => return self.try_wm_key_combo("backspace"),
                103 => return self.try_wm_key_combo("up"),
                108 => return self.try_wm_key_combo("down"),
                _ => {
                    if let Some(ch) = evdev_to_ascii(code, self.mod_shift) {
                        let mut s = [0u8; 4];
                        self.palette.push_text(ch.encode_utf8(&mut s));
                        self.frame_changed();
                    }
                    return Ok(Some(json!({ "paletteQuery": self.palette.query })));
                }
            }
        }

        if code == 1 && self.drawer.is_open() {
            return self.try_wm_key_combo("escape");
        }
        Ok(None)
    }
}

fn evdev_to_ascii(code: u32, shift: bool) -> Option<char> {
    if code == 57 {
        return Some(' ');
    }
    for (start, plain, shifted) in [
        (2u32, "1234567890-=", "!@#$%^&*()_+"),
        (16, "qwertyuiop[]", "QWERTYUIOP{}"),
        (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
        (43, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
    ] {
        if code >= start && (code - start) < plain.len() as u32 {
            let idx = (code - start) as usize;
            return (if shift { shifted } else { plain }).chars().nth(idx);
        }
    }
    None
}
