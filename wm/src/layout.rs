use serde::{Deserialize, Serialize};

pub(crate) const TOP_BAR_HEIGHT: i32 = 32;
pub(crate) const ROW_HEADER_HEIGHT: i32 = 26;
pub(crate) const DRAWER_WIDTH: i32 = 520;

pub(crate) const WIDTH_PRESETS: [f32; 4] = [0.333, 0.5, 0.667, 1.0];

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkspaceSummary {
    pub id: u32,
    pub name: String,
    pub window_count: usize,
    pub active: bool,
    pub has_agent: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct RowBand {
    pub workspace_id: u32,
    pub name: String,
    pub window_count: usize,
    pub active: bool,
    pub has_agent: bool,
    pub outer: Rect,
    /// `Some(rect)` when `visible_rows > 1` (compact 26px header bar above the row's windows).
    pub header: Option<Rect>,
    /// Quick-action buttons inside `header` when zoomed out.
    pub focus_btn: Option<Rect>,
    pub term_btn: Option<Rect>,
    /// Content area where this row's horizontal strip of windows sits.
    pub content: Rect,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolbarItem {
    pub id: String,
    pub label: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub active: bool,
    pub accent: String,
}

fn current_clock_hhmm() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mins_today = (secs / 60) % (24 * 60);
    let h = mins_today / 60;
    let m = mins_today % 60;
    format!("{h:02}:{m:02}")
}

pub(crate) fn compute_toolbar(
    viewport: (u32, u32),
    visible_rows: u32,
    palette_open: bool,
    active_drawer: Option<&str>,
    workspaces: &[WorkspaceSummary],
    error_count: usize,
) -> Vec<ToolbarItem> {
    let vw = viewport.0 as i32;
    if vw < 320 {
        return Vec::new();
    }
    let mut items = Vec::with_capacity(18);
    let y = 4;
    let h = 24;
    let mut lx = 10;

    // 1. Universal Command Palette trigger: apps *and* window actions live here
    items.push(ToolbarItem {
        id: "palette".into(),
        label: "Menu".into(),
        x: lx,
        y,
        width: 54,
        height: h,
        active: palette_open,
        accent: "blue".into(),
    });
    lx += 54 + 10;

    // 2. Dynamic Row pills (`1`, `2`, ...)
    for ws in workspaces.iter().take(9) {
        let lbl = if ws.name.is_empty() || ws.name == format!("Row {}", ws.id) || ws.name == format!("Workspace {}", ws.id) {
            ws.id.to_string()
        } else {
            let short: String = ws.name.chars().take(10).collect();
            format!("{} {short}", ws.id)
        };
        let w = (lbl.len() as i32 * 7 + 16).clamp(28, 120);
        items.push(ToolbarItem {
            id: format!("ws-{}", ws.id),
            label: lbl,
            x: lx,
            y,
            width: w,
            height: h,
            active: ws.active,
            accent: if ws.has_agent { "purple".into() } else { "blue".into() },
        });
        lx += w + 4;
    }

    // 3. Add Row pill (`+ Row` — distinct from zoom controls)
    items.push(ToolbarItem {
        id: "ws-new".into(),
        label: "+ Row".into(),
        x: lx,
        y,
        width: 56,
        height: h,
        active: false,
        accent: "slate".into(),
    });
    lx += 56 + 12;

    // 4. Unified Row Zoom controls (`Out` | `1 Row` / `2 Rows` / `All` | `In`)
    items.push(ToolbarItem {
        id: "zoom-out".into(),
        label: "Out".into(),
        x: lx,
        y,
        width: 38,
        height: h,
        active: false,
        accent: "slate".into(),
    });
    lx += 38 + 3;

    let total_rows = workspaces.len().max(1) as u32;
    let shown = visible_rows.clamp(1, total_rows);
    let zoom_lbl = if shown == 1 {
        "1 Row".into()
    } else if shown >= total_rows {
        format!("All ({shown})")
    } else {
        format!("{shown} Rows")
    };
    let zoom_w = (zoom_lbl.len() as i32 * 7 + 16).clamp(58, 86);
    items.push(ToolbarItem {
        id: "zoom-toggle".into(),
        label: zoom_lbl,
        x: lx,
        y,
        width: zoom_w,
        height: h,
        active: shown > 1,
        accent: "blue".into(),
    });
    lx += zoom_w + 3;

    items.push(ToolbarItem {
        id: "zoom-in".into(),
        label: "In".into(),
        x: lx,
        y,
        width: 30,
        height: h,
        active: false,
        accent: "slate".into(),
    });
    lx += 30 + 8;

    // Right side: Clock + Quiet System Timeline pill
    let mut rx = vw - 10;
    let clock = current_clock_hhmm();
    let clock_w = 50;
    rx -= clock_w;
    if rx > lx + 8 {
        items.push(ToolbarItem {
            id: "clock".into(),
            label: clock,
            x: rx,
            y,
            width: clock_w,
            height: h,
            active: false,
            accent: "muted".into(),
        });
        rx -= 8;
    }

    let tl_label = if error_count > 0 {
        format!("Timeline · {error_count}")
    } else {
        "Timeline".into()
    };
    let tl_w = if error_count > 0 { 104 } else { 78 };
    rx -= tl_w;
    if rx > lx + 8 {
        items.push(ToolbarItem {
            id: "drawer-timeline".into(),
            label: tl_label,
            x: rx,
            y,
            width: tl_w,
            height: h,
            active: active_drawer.is_some(),
            accent: if error_count > 0 { "amber".into() } else { "slate".into() },
        });
    }
    items
}

/// Computes vertical stacked row bands for the active zoom level (`1` = focused single row,
/// `2` = two live interactive rows stacked vertically, `N` = all rows simultaneously).
/// Shortest a row band is ever drawn.
const MIN_ROW_HEIGHT: i32 = 80;
/// What a row's header takes from its band when several rows are shown.
const ROW_HEADER_SPACE: i32 = ROW_HEADER_HEIGHT + 4;

/// Splits `available` height between rows. Rows share it equally, except that a row whose
/// windows cannot be drawn in an equal share gets what it needs and the others share the rest.
/// When the rows' needs do not fit on the screen together, they all get an equal share: nothing
/// here scrolls vertically, so a row taller than its place would only be cut off elsewhere.
fn row_heights(available: i32, needs: &[i32]) -> Vec<i32> {
    let equal = vec![(available / needs.len() as i32).max(MIN_ROW_HEIGHT); needs.len()];
    let mut heights = equal.clone();
    let mut sharing: Vec<usize> = (0..needs.len()).collect();
    let mut left = available;
    loop {
        let share = left / sharing.len() as i32;
        let neediest = sharing.iter().copied().filter(|&i| needs[i] > share).max_by_key(|&i| needs[i]);
        let Some(row) = neediest else {
            for &i in &sharing {
                heights[i] = share;
            }
            return heights;
        };
        heights[row] = needs[row];
        left -= needs[row];
        sharing.retain(|&i| i != row);
        if sharing.is_empty() || left < MIN_ROW_HEIGHT * sharing.len() as i32 {
            return equal;
        }
    }
}

/// `min_heights` gives, for each workspace, the least height its windows can be drawn in.
pub(crate) fn compute_zoomed_rows(
    area: Rect,
    workspaces: &[WorkspaceSummary],
    min_heights: &[i32],
    active_workspace: u32,
    visible_rows: u32,
    gap: i32,
) -> Vec<RowBand> {
    if workspaces.is_empty() || area.width <= 0 || area.height <= 0 {
        return Vec::new();
    }
    let count = workspaces.len();
    let n = (visible_rows as usize).clamp(1, count);
    let active_idx = workspaces
        .iter()
        .position(|w| w.id == active_workspace)
        .unwrap_or(0);
    let start_idx = active_idx
        .saturating_sub(n / 2)
        .min(count.saturating_sub(n));
    let slice = &workspaces[start_idx..start_idx + n];

    let total_gap = gap * (n.saturating_sub(1) as i32);
    let header_space = if n > 1 { ROW_HEADER_SPACE } else { 0 };
    let needs: Vec<i32> = (start_idx..start_idx + n)
        .map(|i| min_heights.get(i).map_or(0, |min| min + header_space))
        .collect();
    let band_heights = row_heights(area.height - total_gap, &needs);
    let mut bands = Vec::with_capacity(n);
    let mut y = area.y;

    for (i, ws) in slice.iter().enumerate() {
        let h = if i + 1 == n {
            (area.y + area.height - y).max(MIN_ROW_HEIGHT)
        } else {
            band_heights[i]
        };
        let outer = Rect {
            x: area.x,
            y,
            width: area.width,
            height: h,
        };
        let (header, focus_btn, term_btn, content) = if n > 1 {
            let hdr = Rect {
                x: outer.x,
                y: outer.y,
                width: outer.width,
                height: ROW_HEADER_HEIGHT,
            };
            let focus = Rect {
                x: hdr.x + hdr.width - 66,
                y: hdr.y + 3,
                width: 60,
                height: ROW_HEADER_HEIGHT - 6,
            };
            let term = Rect {
                x: focus.x - 74,
                y: hdr.y + 3,
                width: 68,
                height: ROW_HEADER_HEIGHT - 6,
            };
            let body_y = hdr.y + ROW_HEADER_SPACE;
            let body = Rect {
                x: outer.x,
                y: body_y,
                width: outer.width,
                height: (outer.y + outer.height - body_y).max(48),
            };
            (Some(hdr), Some(focus), Some(term), body)
        } else {
            (None, None, None, outer)
        };
        bands.push(RowBand {
            workspace_id: ws.id,
            name: ws.name.clone(),
            window_count: ws.window_count,
            active: ws.active,
            has_agent: ws.has_agent,
            outer,
            header,
            focus_btn,
            term_btn,
            content,
        });
        y += h + gap;
    }
    bands
}

/// A window that did something other than fill the space it was given: it drew at another size,
/// or says it cannot be drawn that small. Neither breaks a protocol rule, and both are how a
/// layout fault shows up from the app's side (a dialog cut off at the screen edge, say).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SizeMismatch {
    /// The size the window acknowledged.
    pub given: (i32, i32),
    /// The size it then drew at.
    pub drawn: (i32, i32),
    /// The smallest it says it can be drawn, 0 where it sets no limit.
    pub min: (i32, i32),
}

impl SizeMismatch {
    pub(crate) fn of(given: (i32, i32), drawn: (i32, i32), min: (i32, i32)) -> Option<Self> {
        let found = Self { given, drawn, min };
        (drawn != given || found.below_min()).then_some(found)
    }

    fn below_min(&self) -> bool {
        self.min.0 > self.given.0 || self.min.1 > self.given.1
    }

    /// Whether part of the window cannot be seen: it is larger than its space, or its space is
    /// smaller than it can draw in. A window smaller than its space only leaves a gap.
    pub(crate) fn hides_content(&self) -> bool {
        self.drawn.0 > self.given.0 || self.drawn.1 > self.given.1 || self.below_min()
    }

    pub(crate) fn describe(&self) -> String {
        let mut text = String::new();
        if self.drawn != self.given {
            text = format!("drew {}x{} in the {}x{} it was given", self.drawn.0, self.drawn.1, self.given.0, self.given.1);
        }
        if self.below_min() {
            let sep = if text.is_empty() { "" } else { "; " };
            let given = if text.is_empty() { format!("given {}x{} but ", self.given.0, self.given.1) } else { String::new() };
            text.push_str(&format!("{sep}{given}needs at least {}x{}", self.min.0, self.min.1));
        }
        text
    }
}

/// One window's place in a row strip.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Column {
    /// Share of the row's width (`Window::width_fraction`: 0 = automatic, else a preset).
    pub fraction: f32,
    /// Narrowest the window says it can be drawn, 0 if it sets no limit. Its column is never
    /// narrower than this, even if that makes it wider than the row: the strip scrolls, so
    /// nothing is gained by cutting a window off.
    pub min_width: i32,
}

/// Computes horizontal Niri/PaperWM strip rects for windows within a single row band.
/// Returns `(window_rects, max_scroll_x)`.
pub(crate) fn compute_row_strip(
    content: Rect,
    columns: &[Column],
    scroll_x: i32,
    gap: i32,
) -> (Vec<Rect>, i32) {
    let width_fractions: Vec<f32> = columns.iter().map(|c| c.fraction).collect();
    let n = width_fractions.len();
    if n == 0 || content.width <= 0 || content.height <= 0 {
        return (Vec::new(), 0);
    }
    let mut widths: Vec<i32> = Vec::with_capacity(n);
    for &frac in &width_fractions {
        let eff = if frac <= 0.01 {
            if n == 1 { 1.0 } else { 0.5 }
        } else {
            frac.clamp(0.25, 1.0)
        };
        let w = if (eff - 1.0).abs() < 0.01 {
            content.width
        } else if (eff - 0.5).abs() < 0.01 {
            ((content.width - gap) / 2).max(160)
        } else {
            ((content.width as f32 * eff).round() as i32 - gap / 2).clamp(160, content.width)
        };
        widths.push(w);
    }
    // Absorb 1px rounding remainder when exactly 2 half-width windows sit cleanly in the row
    if n == 2 && (width_fractions[0] <= 0.01 || (width_fractions[0] - 0.5).abs() < 0.01)
        && (width_fractions[1] <= 0.01 || (width_fractions[1] - 0.5).abs() < 0.01)
    {
        widths[1] = (content.width - widths[0] - gap).max(160);
    }
    for (width, column) in widths.iter_mut().zip(columns) {
        *width = (*width).max(column.min_width);
    }
    let total_w: i32 = widths.iter().sum::<i32>() + gap * (n.saturating_sub(1) as i32);
    let max_scroll = (total_w - content.width).max(0);
    let clamped_scroll = scroll_x.clamp(0, max_scroll);
    let mut x = content.x - clamped_scroll;
    let mut rects = Vec::with_capacity(n);
    for w in widths {
        rects.push(Rect {
            x,
            y: content.y,
            width: w,
            height: content.height,
        });
        x += w + gap;
    }
    (rects, max_scroll)
}

#[derive(Clone, Copy, Default, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum LayoutMode {
    #[default]
    Tile,
    Stack,
}

/// Per-window annotations set at spawn time or via `set_window_meta` and shown in the
/// native toolbar (labels, agent badges).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WindowMeta {
    pub label: Option<String>,
    pub agent_id: Option<String>,
    pub status: Option<String>,
    pub docked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub(crate) fn full((width, height): (u32, u32)) -> Self {
        Self {
            x: 0,
            y: 0,
            width: width as i32,
            height: height as i32,
        }
    }

    pub(crate) fn contains(self, x: f64, y: f64) -> bool {
        x >= f64::from(self.x)
            && x < f64::from(self.x + self.width)
            && y >= f64::from(self.y)
            && y < f64::from(self.y + self.height)
    }
}

fn fit_gap(extent: i32, cells: i32, gap: i32) -> i32 {
    gap.clamp(
        0,
        extent.saturating_sub(cells).max(0) / cells.saturating_add(1),
    )
}

pub(crate) fn compute_rects(
    mode: LayoutMode,
    output: (u32, u32),
    count: usize,
    gap: i32,
) -> Vec<Rect> {
    compute_rects_in(mode, Rect::full(output), count, gap)
}

pub(crate) fn compute_rects_in(
    mode: LayoutMode,
    full: Rect,
    count: usize,
    gap: i32,
) -> Vec<Rect> {
    if count <= 1 || mode == LayoutMode::Stack || full.width <= 0 || full.height <= 0 {
        return vec![full; count];
    }

    let rows = (count - 1).min(i32::MAX as usize) as i32;
    let x_gap = fit_gap(full.width, 2, gap);
    let y_gap = fit_gap(full.height, rows, gap);
    let width = full.width - 3 * x_gap;
    let master_percent = if count == 2 { 50 } else { 55 };
    let master = ((i64::from(width) * master_percent / 100) as i32).clamp(1, (width - 1).max(1));
    let stack = width - master;
    let mut rects = Vec::with_capacity(count);
    rects.push(Rect {
        x: full.x + x_gap,
        y: full.y + y_gap,
        width: master,
        height: full.height - 2 * y_gap,
    });

    let available = full.height - y_gap.saturating_mul(rows.saturating_add(1));
    let mut y = full.y + y_gap;
    for row in 0..count - 1 {
        let height = available / rows + i32::from(row < (available % rows) as usize);
        rects.push(Rect {
            x: (full.x + master + 2 * x_gap).min(full.x + full.width - 1),
            y: y.min(full.y + full.height - 1),
            width: stack.max(1),
            height: height.max(1),
        });
        y = y.saturating_add(height + y_gap);
    }
    rects
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn a_window_that_fills_its_space_is_not_a_mismatch() {
        assert_eq!(SizeMismatch::of((706, 848), (706, 848), (500, 143)), None);
        assert_eq!(SizeMismatch::of((706, 848), (706, 848), (0, 0)), None);
    }

    #[test]
    fn a_window_drawn_larger_than_its_space_hides_content() {
        let found = SizeMismatch::of((728, 848), (1231, 949), (728, 374)).unwrap();
        assert!(found.hides_content());
        assert_eq!(found.describe(), "drew 1231x949 in the 728x848 it was given");
        let found = SizeMismatch::of((706, 389), (706, 1237), (400, 1237)).unwrap();
        assert_eq!(found.describe(), "drew 706x1237 in the 706x389 it was given; needs at least 400x1237");
    }

    #[test]
    fn a_window_drawn_smaller_than_its_space_only_leaves_a_gap() {
        let found = SizeMismatch::of((706, 848), (700, 840), (0, 0)).unwrap();
        assert!(!found.hides_content());
    }

    #[test]
    fn a_space_smaller_than_the_window_can_draw_in_hides_content() {
        let found = SizeMismatch::of((706, 300), (706, 300), (728, 374)).unwrap();
        assert!(found.hides_content());
        assert_eq!(found.describe(), "given 706x300 but needs at least 728x374");
    }

    #[test]
    fn rows_share_the_height_equally_when_each_fits() {
        assert_eq!(row_heights(840, &[0, 0, 0]), [280, 280, 280]);
        assert_eq!(row_heights(840, &[200, 280, 0]), [280, 280, 280]);
    }

    #[test]
    fn a_row_that_needs_more_than_its_share_takes_it_from_the_others() {
        assert_eq!(row_heights(840, &[0, 400, 0]), [220, 400, 220]);
        // Giving one row its need can leave another short of its own; it is then given too.
        assert_eq!(row_heights(840, &[0, 400, 250]), [190, 400, 250]);
    }

    #[test]
    fn rows_whose_needs_do_not_fit_together_share_equally() {
        assert_eq!(row_heights(840, &[400, 400, 0]), [280, 280, 280]);
        // A single row is never taller than the screen.
        assert_eq!(row_heights(840, &[1200]), [840]);
    }

    #[test]
    fn a_row_band_is_tall_enough_for_its_windows() {
        let rows: Vec<WorkspaceSummary> = (1..=3)
            .map(|id| WorkspaceSummary { id, name: String::new(), window_count: 1, active: id == 1, has_agent: false })
            .collect();
        let bands = compute_zoomed_rows(rect(10, 40, 1420, 860), &rows, &[0, 374, 0], 1, 3, 10);
        assert_eq!(bands.iter().map(|b| b.content.height).collect::<Vec<_>>(), [188, 374, 188]);
        assert_eq!(bands[2].outer.y + bands[2].outer.height, 900);
    }

    fn columns(min_widths: &[i32]) -> Vec<Column> {
        min_widths.iter().map(|&min_width| Column { fraction: 0.0, min_width }).collect()
    }

    #[test]
    fn two_windows_share_a_row_in_halves() {
        let (rects, max_scroll) = compute_row_strip(rect(10, 40, 1420, 800), &columns(&[0, 0]), 0, 8);
        assert_eq!(rects, [rect(10, 40, 706, 800), rect(724, 40, 706, 800)]);
        assert_eq!(max_scroll, 0);
    }

    #[test]
    fn a_column_is_never_narrower_than_its_window_can_be() {
        // A save dialog that cannot be drawn under 728 wide, beside a browser, on a 1420 row.
        let (rects, max_scroll) = compute_row_strip(rect(10, 40, 1420, 800), &columns(&[0, 728]), 0, 8);
        assert_eq!(rects, [rect(10, 40, 706, 800), rect(724, 40, 728, 800)]);
        // The row is now wider than the screen by the difference, and scrolls to show it.
        assert_eq!(max_scroll, 22);
        let (scrolled, _) = compute_row_strip(rect(10, 40, 1420, 800), &columns(&[0, 728]), 22, 8);
        assert_eq!(scrolled[1], rect(702, 40, 728, 800));
    }

    #[test]
    fn a_window_wider_than_the_row_gets_its_width() {
        let (rects, max_scroll) = compute_row_strip(rect(0, 0, 600, 400), &columns(&[900]), 0, 8);
        assert_eq!(rects, [rect(0, 0, 900, 400)]);
        assert_eq!(max_scroll, 300);
    }

    #[test]
    fn tile_splits_and_pads_in_creation_order() {
        let cases = [
            vec![],
            vec![rect(0, 0, 212, 107)],
            vec![rect(4, 4, 100, 99), rect(108, 4, 100, 99)],
            vec![
                rect(4, 4, 110, 99),
                rect(118, 4, 90, 48),
                rect(118, 56, 90, 47),
            ],
            vec![
                rect(4, 4, 110, 99),
                rect(118, 4, 90, 31),
                rect(118, 39, 90, 30),
                rect(118, 73, 90, 30),
            ],
        ];
        for (count, expected) in cases.into_iter().enumerate() {
            assert_eq!(
                compute_rects(LayoutMode::Tile, (212, 107), count, 4),
                expected
            );
        }
    }

    #[test]
    fn stack_uses_the_full_output_at_all_window_counts() {
        for count in 0..=4 {
            assert_eq!(
                compute_rects(LayoutMode::Stack, (212, 107), count, 4),
                vec![rect(0, 0, 212, 107); count]
            );
        }
    }

    #[test]
    fn tiny_outputs_keep_rects_inside_the_frame() {
        for rect in compute_rects(LayoutMode::Tile, (1, 1), 4, 4) {
            assert_eq!(rect, Rect::full((1, 1)));
        }
    }
}
