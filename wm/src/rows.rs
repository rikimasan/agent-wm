use std::collections::HashMap;

use crate::{
    layout::{Rect, RowBand, ToolbarItem, TOP_BAR_HEIGHT},
    render::Frame,
    rpc::Actor,
    state::WindowInfo,
    stream::SurfaceTexture,
    text::{draw_rounded_card, fill_rounded_rect, TextCache},
};

const BG_WORK: [u8; 4] = [0x0c, 0x10, 0x17, 0xff];
const BAR_BG: [u8; 4] = [0x12, 0x17, 0x22, 0xff];
const BAR_BORDER: [u8; 4] = [0x26, 0x31, 0x44, 0xff];
const PILL_BG: [u8; 4] = [0x1a, 0x22, 0x31, 0xff];
const PILL_ACTIVE_BG: [u8; 4] = [0x23, 0x33, 0x4d, 0xff];
const PILL_BORDER: [u8; 4] = [0x32, 0x40, 0x58, 0xff];
const CARD_BG: [u8; 4] = [0x14, 0x1a, 0x26, 0xff];
const CARD_BORDER: [u8; 4] = [0x2e, 0x3b, 0x50, 0xff];
const FOCUS_HUMAN: [u8; 4] = [0x60, 0xa5, 0xfa, 0xff];
const FOCUS_AGENT: [u8; 4] = [0xc0, 0x84, 0xfc, 0xff];
const AMBER: [u8; 4] = [0xf5, 0x9e, 0x0b, 0xff];
const GREEN: [u8; 4] = [0x34, 0xd3, 0x99, 0xff];
const TEXT_PRI: [u8; 4] = [0xf0, 0xf6, 0xfc, 0xff];
const TEXT_SEC: [u8; 4] = [0xb8, 0xc4, 0xd6, 0xff];
const TEXT_MUTED: [u8; 4] = [0x8b, 0x9b, 0xb4, 0xff];

/// Width of the marker at a row's edge that counts the windows beyond it.
const MORE_WIDTH: i32 = 40;

/// How many of a row's windows (`(x, width)` each) lie mostly beyond its left and right edges.
/// A window with at least half in view shows itself and is not counted.
fn hidden_each_side(windows: impl Iterator<Item = (i32, i32)>, left: i32, right: i32) -> (usize, usize) {
    windows.fold((0, 0), |(l, r), (x, width)| {
        let centre = x + width / 2;
        (l + usize::from(centre < left), r + usize::from(centre > right))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_windows_mostly_beyond_each_edge() {
        // A row 10..1430 wide: two windows scrolled off to the left, two in view, one mostly
        // off to the right and one wholly off.
        let windows = [(-1418, 706), (-704, 706), (10, 706), (724, 706), (1200, 706), (2152, 706)];
        assert_eq!(hidden_each_side(windows.into_iter(), 10, 1430), (2, 2));
        assert_eq!(hidden_each_side([(10, 706), (724, 706)].into_iter(), 10, 1430), (0, 0));
    }
}

pub(crate) struct EmptyStateButtons {
    pub launcher: Rect,
    pub terminal: Rect,
}

pub(crate) fn empty_state_buttons(area: Rect) -> EmptyStateButtons {
    let cx = area.x + area.width / 2;
    let cy = area.y + area.height / 2 + 24;
    EmptyStateButtons {
        launcher: Rect {
            x: cx - 154,
            y: cy,
            width: 146,
            height: 36,
        },
        terminal: Rect {
            x: cx + 8,
            y: cy,
            width: 146,
            height: 36,
        },
    }
}

/// Paints the crisp 32px top status bar using antialiased TrueType fonts and high-contrast pills.
pub(crate) fn paint_top_bar(
    frame: &mut Frame,
    text: &mut TextCache,
    toolbar: &[ToolbarItem],
    focused_title: Option<&str>,
) {
    let w = frame.width as i32;
    frame.fill_rect(
        Rect {
            x: 0,
            y: 0,
            width: w,
            height: TOP_BAR_HEIGHT,
        },
        BAR_BG,
    );
    frame.fill_rect(
        Rect {
            x: 0,
            y: TOP_BAR_HEIGHT - 1,
            width: w,
            height: 1,
        },
        BAR_BORDER,
    );

    let mut left_max = 0i32;
    let mut right_min = w;

    for item in toolbar {
        let r = Rect {
            x: item.x,
            y: item.y,
            width: item.width,
            height: item.height,
        };
        if item.x < w / 2 {
            left_max = left_max.max(item.x + item.width);
        } else {
            right_min = right_min.min(item.x);
        }

        if item.id == "clock" {
            let tw = text.measure(&item.label, 12.0, true);
            let tx = r.x + ((r.width - tw) / 2).max(2);
            text.draw(frame, tx, r.y + 6, &item.label, 12.0, true, r.width, TEXT_SEC);
            continue;
        }

        let accent = match item.accent.as_str() {
            "purple" => FOCUS_AGENT,
            "amber" => AMBER,
            "green" => GREEN,
            "blue" => FOCUS_HUMAN,
            _ => PILL_BORDER,
        };

        if item.active {
            draw_rounded_card(frame, r, 6, PILL_ACTIVE_BG, accent);
        } else {
            draw_rounded_card(frame, r, 6, PILL_BG, PILL_BORDER);
        }

        let fg = if item.active {
            TEXT_PRI
        } else if item.accent == "amber" {
            AMBER
        } else {
            TEXT_SEC
        };
        let tw = text.measure(&item.label, 12.0, false);
        let tx = r.x + ((r.width - tw) / 2).max(4);
        text.draw(frame, tx, r.y + 5, &item.label, 12.0, false, r.width - 6, fg);
    }

    if let Some(title) = focused_title.filter(|t| !t.trim().is_empty()) {
        let avail = right_min - left_max - 28;
        if avail >= 110 {
            let max_w = avail.min(420);
            let tw = text.measure(title, 12.0, false).min(max_w);
            let cx = ((w - tw) / 2).max(left_max + 14).min(right_min - tw - 14);
            text.draw(frame, cx, 9, title, 12.0, false, max_w, TEXT_SEC);
        }
    }
}

/// Paints the unified Zoomable Rows view:
/// - `bands.len() == 1`: focused Niri horizontal strip filling 100% of canvas height.
/// - `bands.len() >= 2`: live interactive multi-row grid (each row gets a crisp 26px header +
///   its own horizontally scrollable strip of live Wayland windows).
pub(crate) fn paint_rows_view(
    viewport: (u32, u32),
    bands: &[RowBand],
    windows: &[WindowInfo],
    surfaces: &HashMap<u64, SurfaceTexture>,
    last_actor: Option<Actor>,
    toolbar: &[ToolbarItem],
    has_chrome: bool,
    text: &mut TextCache,
) -> Frame {
    let mut frame = Frame::new(viewport.0, viewport.1);
    frame.fill_rect(Rect::full(viewport), BG_WORK);

    let mut focused_title: Option<&str> = None;
    // In the overview a row is drawn smaller than it is.
    let overview = bands.iter().any(|band| band.scale < 1.0);

    for band in bands {
        let row_wins: Vec<&WindowInfo> = windows
            .iter()
            .filter(|w| !w.docked && !w.floating && w.workspace == band.workspace_id)
            .collect();

        if row_wins.is_empty() && has_chrome {
            if overview {
                let border = if band.active { FOCUS_HUMAN } else { CARD_BORDER };
                draw_rounded_card(&mut frame, band.content, 8, CARD_BG, border);
                let hint = format!("Row {} is empty", band.workspace_id);
                let hw = text.measure(&hint, 12.5, false);
                let cx = band.content.x + (band.content.width - hw) / 2;
                let cy = band.content.y + (band.content.height / 2) - 8;
                text.draw(&mut frame, cx, cy, &hint, 12.5, false, band.content.width - 24, TEXT_MUTED);
            } else {
                let heading = if band.name.is_empty()
                    || band.name == format!("Workspace {}", band.workspace_id)
                {
                    format!("Row {}", band.workspace_id)
                } else {
                    band.name.clone()
                };
                let sub = "Super+Space Menu   ·   Super+Enter Terminal   ·   Super+- Overview";
                let cx = band.content.x + band.content.width / 2;
                let cy = band.content.y + band.content.height / 2 - 44;

                let hw = text.measure_bold(&heading, 21.0);
                text.draw_bold(&mut frame, cx - hw / 2, cy, &heading, 21.0, band.content.width - 40, TEXT_PRI);

                let sw = text.measure(sub, 13.0, false);
                text.draw(
                    &mut frame,
                    cx - sw / 2,
                    cy + 34,
                    sub,
                    13.0,
                    false,
                    band.content.width - 40,
                    TEXT_SEC,
                );

                let btns = empty_state_buttons(band.content);
                draw_rounded_card(&mut frame, btns.launcher, 8, PILL_ACTIVE_BG, FOCUS_HUMAN);
                let l1 = "Open Menu";
                let l1w = text.measure(l1, 13.5, false);
                text.draw(
                    &mut frame,
                    btns.launcher.x + (btns.launcher.width - l1w) / 2,
                    btns.launcher.y + 10,
                    l1,
                    13.5,
                    false,
                    btns.launcher.width - 12,
                    TEXT_PRI,
                );

                draw_rounded_card(&mut frame, btns.terminal, 8, PILL_BG, PILL_BORDER);
                let l2 = "New Terminal";
                let l2w = text.measure(l2, 13.5, false);
                text.draw(
                    &mut frame,
                    btns.terminal.x + (btns.terminal.width - l2w) / 2,
                    btns.terminal.y + 10,
                    l2,
                    13.5,
                    false,
                    btns.terminal.width - 12,
                    TEXT_PRI,
                );
            }
            continue;
        }

        // Paint live Wayland windows along this row's horizontal strip (clipped cleanly to `band.content`)
        let clip_l = band.content.x;
        let clip_r = band.content.x + band.content.width;
        let (hidden_left, hidden_right) = hidden_each_side(row_wins.iter().map(|w| (w.x, w.width)), clip_l, clip_r);
        for win in &row_wins {
            if win.focused {
                focused_title = win
                    .label
                    .as_deref()
                    .or(win.title.as_deref())
                    .or(win.app_id.as_deref());
            }
            if win.x + win.width <= clip_l || win.x >= clip_r {
                continue;
            }
            let vis_x = win.x.max(clip_l);
            let vis_r = (win.x + win.width).min(clip_r);
            let vis_w = (vis_r - vis_x).max(0);
            if vis_w <= 2 {
                continue;
            }
            let border = if win.focused {
                if last_actor == Some(Actor::Agent) {
                    FOCUS_AGENT
                } else {
                    FOCUS_HUMAN
                }
            } else {
                CARD_BORDER
            };
            let bw = if win.focused { 2 } else { 1 };
            let outer = Rect {
                x: (vis_x - bw).max(clip_l - 2),
                y: win.y - bw,
                width: vis_w + bw * 2,
                height: win.height + bw * 2,
            };
            fill_rounded_rect(&mut frame, outer, 6, border);
            frame.fill_rect(
                Rect {
                    x: vis_x,
                    y: win.y,
                    width: vis_w,
                    height: win.height,
                },
                [0x0e, 0x13, 0x1c, 0xff],
            );
            if let Some(tex) = surfaces.get(&win.id) {
                frame.blit_rgba_smooth(
                    &tex.rgba,
                    tex.width,
                    tex.height,
                    Rect {
                        x: win.x,
                        y: win.y,
                        width: win.width,
                        height: win.height,
                    },
                    band.content,
                );
            }
        }
        // Say on which side the row continues, and by how many windows.
        let mid = band.content.y + band.content.height / 2;
        for (count, label, x) in [
            (hidden_left, format!("\u{2039} {hidden_left}"), clip_l + 4),
            (hidden_right, format!("{hidden_right} \u{203a}"), clip_r - 4 - MORE_WIDTH),
        ] {
            if count == 0 {
                continue;
            }
            let pill = Rect { x, y: mid - 15, width: MORE_WIDTH, height: 30 };
            draw_rounded_card(&mut frame, pill, 8, PILL_ACTIVE_BG, FOCUS_HUMAN);
            let lw = text.measure_bold(&label, 14.0);
            text.draw_bold(&mut frame, pill.x + (pill.width - lw) / 2, pill.y + 6, &label, 14.0, pill.width - 4, TEXT_PRI);
        }
    }

    // Docked overlay (System Timeline drawer) painted on top so horizontal row scroll never bleeds over it
    for win in windows.iter().filter(|w| w.docked) {
        frame.fill_rect(
            Rect {
                x: win.x - 1,
                y: win.y,
                width: 1,
                height: win.height,
            },
            BAR_BORDER,
        );
        if let Some(tex) = surfaces.get(&win.id) {
            frame.blit_rgba_scaled(
                &tex.rgba,
                tex.width,
                tex.height,
                Rect {
                    x: win.x,
                    y: win.y,
                    width: win.width,
                    height: win.height,
                },
            );
        }
    }

    if has_chrome && !toolbar.is_empty() {
        paint_top_bar(&mut frame, text, toolbar, focused_title);
    }
    frame
}

/// Checks Linux `/proc/<pid>/stat` ancestry so child Wayland clients automatically inherit
/// metadata/workspace from the spawn that launched them.
pub(crate) fn pid_descends_from(mut pid: u32, ancestor: u32) -> bool {
    if pid == ancestor {
        return true;
    }
    for _ in 0..16 {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let Some(rparen) = stat.rfind(')') else {
            return false;
        };
        let ppid = stat[rparen + 1..]
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        if ppid == 0 || ppid == pid {
            return false;
        }
        if ppid == ancestor {
            return true;
        }
        pid = ppid;
    }
    false
}
