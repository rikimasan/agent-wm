//! Universal Command Palette (`Super+Space` / `Apps` pill) — searches and launches
//! desktop apps, terminals, browsers, WM actions, workspaces, and installed agent runtimes
//! from one calm, keyboard- and mouse-friendly overlay shared by humans and agents.

use std::{env, fs, path::Path};

use crate::{
    layout::Rect,
    render::Frame,
    text::{dim_rect, draw_rounded_card, fill_rounded_rect, TextCache},
};

const MODAL_BG: [u8; 4] = [0x14, 0x1a, 0x26, 0xff];
const MODAL_BORDER: [u8; 4] = [0x33, 0x42, 0x5c, 0xff];
const INPUT_BG: [u8; 4] = [0x0c, 0x10, 0x17, 0xff];
const ROW_SEL_BG: [u8; 4] = [0x1f, 0x2f, 0x4a, 0xff];
const ROW_SEL_BORDER: [u8; 4] = [0x60, 0xa5, 0xfa, 0xff];
const TEXT_PRI: [u8; 4] = [0xf0, 0xf6, 0xfc, 0xff];
const TEXT_MUTED: [u8; 4] = [0xa4, 0xb4, 0xc9, 0xff];
const TAG_BG: [u8; 4] = [0x1d, 0x26, 0x36, 0xff];
const ACCENT: [u8; 4] = [0x60, 0xa5, 0xfa, 0xff];

#[derive(Clone, Debug)]
pub(crate) enum PaletteAction {
    SpawnTerminal,
    SpawnBrowser,
    SpawnAgent { runtime: String, new_workspace: bool },
    SpawnCommand { label: String, cmd: Vec<String> },
    RunInTerminal(String),
    NewWorkspace,
    ToggleOverview,
    ToggleTimeline,
    ToggleFullscreen,
    CloseWindow,
    MoveWindowToNewRow,
    MoveWindowRow(i32),
    /// Go to a window that is already open.
    FocusWindow(u64),
}

/// A window that is open, as the Menu lists it.
pub(crate) struct OpenWindow {
    pub id: u64,
    pub title: String,
    pub app: String,
    pub row: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct PaletteItem {
    pub title: String,
    pub subtitle: String,
    pub tag: String,
    /// Hidden search terms (e.g. a desktop entry's GenericName/Keywords) so people can find an
    /// app by what it does ("files", "pdf", "photos"), not only by its program name.
    pub keywords: String,
    pub action: PaletteAction,
}

pub(crate) struct CommandPalette {
    pub open: bool,
    pub query: String,
    /// The whole query is selected (Ctrl+A): typing replaces it, Backspace clears it.
    query_selected: bool,
    pub selected: usize,
    items: Vec<PaletteItem>,
    row_rects: Vec<(Rect, usize)>,
    modal_rect: Rect,
}

impl Default for CommandPalette {
    fn default() -> Self {
        Self {
            open: false,
            query: String::new(),
            query_selected: false,
            selected: 0,
            items: Vec::new(),
            row_rects: Vec::new(),
            modal_rect: Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
        }
    }
}

fn bin_exists(name: &str) -> bool {
    let Some(path_var) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&path_var).any(|d| d.join(name).is_file())
}

fn discover_desktop_apps() -> Vec<PaletteItem> {
    let mut out = Vec::new();
    let mut dirs = vec![std::path::PathBuf::from("/usr/share/applications")];
    if let Some(home) = env::var_os("HOME") {
        dirs.push(Path::new(&home).join(".local/share/applications"));
    }
    let mut seen = std::collections::HashSet::new();
    for dir in dirs {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&p) else { continue };
            let mut in_entry = false;
            let mut name = String::new();
            let mut exec = String::new();
            let mut generic = String::new();
            let mut comment = String::new();
            let mut keywords = String::new();
            let mut categories = String::new();
            let mut no_display = false;
            for line in text.lines() {
                let l = line.trim();
                if l.starts_with('[') {
                    in_entry = l == "[Desktop Entry]";
                    continue;
                }
                if !in_entry {
                    continue;
                }
                if let Some(v) = l.strip_prefix("Name=") {
                    if name.is_empty() {
                        name = v.trim().to_string();
                    }
                } else if let Some(v) = l.strip_prefix("Exec=") {
                    exec = v.trim().to_string();
                } else if let Some(v) = l.strip_prefix("GenericName=") {
                    generic = v.trim().to_string();
                } else if let Some(v) = l.strip_prefix("Comment=") {
                    comment = v.trim().to_string();
                } else if let Some(v) = l.strip_prefix("Keywords=") {
                    keywords = v.trim().replace(';', " ");
                } else if let Some(v) = l.strip_prefix("Categories=") {
                    categories = v.trim().to_string();

                } else if l == "NoDisplay=true" || l == "Hidden=true" {
                    no_display = true;
                }
            }
            if no_display || name.is_empty() || exec.is_empty() {
                continue;
            }
            let lower = name.to_ascii_lowercase();
            if lower.contains("foot") || lower.contains("chromium") || !seen.insert(lower) {
                continue;
            }
            let cmd: Vec<String> = exec
                .split_whitespace()
                .filter(|tok| !tok.starts_with('%'))
                .map(String::from)
                .collect();
            if let Some(bin) = cmd.first() {
                if bin_exists(bin) || Path::new(bin).is_file() {
                    let subtitle = [generic.as_str(), comment.as_str()]
                        .iter()
                        .filter(|x| !x.is_empty())
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(" — ");
                    out.push(PaletteItem {
                        title: name.clone(),
                        subtitle: if subtitle.is_empty() { cmd.join(" ") } else { subtitle },
                        tag: "App".into(),
                        keywords: format!("{keywords} {}", cmd.join(" ")),
                        action: PaletteAction::SpawnCommand { label: name, cmd },
                    });
                }
            }
            if out.len() >= 16 {
                break;
            }
        }
    }
    out
}

/// Every query word must appear in the item's name, description (desktop GenericName/Comment),
/// tag or the desktop entry's own Keywords — the fields the Desktop Entry spec defines for search.
fn item_matches(it: &PaletteItem, q: &str) -> bool {
    let hay = format!("{} {} {} {}", it.title, it.subtitle, it.tag, it.keywords).to_ascii_lowercase();
    q.split_whitespace().all(|w| hay.contains(w))
}

fn open_window_item(window: &OpenWindow) -> PaletteItem {
    PaletteItem {
        title: if window.title.is_empty() { window.app.clone() } else { window.title.clone() },
        subtitle: format!("Go to this open window in row {}", window.row),
        tag: "Open".into(),
        keywords: window.app.clone(),
        action: PaletteAction::FocusWindow(window.id),
    }
}

impl CommandPalette {
    /// `window_focused`: list actions for the focused window first, where they are visible
    /// without scrolling (blind trials showed people miss them below the app launchers).
    pub(crate) fn open(&mut self, window_focused: bool, windows: &[OpenWindow]) {
        self.open = true;
        self.query.clear();
        self.query_selected = false;
        self.selected = 0;
        self.rebuild_items();
        // After the apps: searching for a window by name finds it, and the list shows what is
        // open without pushing the launchers down.
        let at = self.items.iter().position(|it| it.tag != "App").unwrap_or(self.items.len());
        self.items.splice(at..at, windows.iter().map(open_window_item));
        if window_focused {
            self.items.sort_by_key(|it| match it.action {
                PaletteAction::CloseWindow
                | PaletteAction::ToggleFullscreen
                | PaletteAction::MoveWindowToNewRow
                | PaletteAction::MoveWindowRow(_) => 0,
                _ => 1,
            });
        }
    }

    pub(crate) fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.query_selected = false;
        self.selected = 0;
    }

    fn rebuild_items(&mut self) {
        let mut items = vec![
            PaletteItem {
                title: "Terminal".into(),
                subtitle: "Open a shell window in the active row (Super+Enter)".into(),
                tag: "App".into(),
                keywords: String::new(),
                action: PaletteAction::SpawnTerminal,
            },
            PaletteItem {
                title: "Browser".into(),
                subtitle: "Open Chromium in the active row".into(),
                tag: "App".into(),
                keywords: "chromium".into(),
                action: PaletteAction::SpawnBrowser,
            },
            PaletteItem {
                title: "New Row".into(),
                subtitle: "Create a new horizontal window strip (Super+N)".into(),
                tag: "WM".into(),
                keywords: String::new(),
                action: PaletteAction::NewWorkspace,
            },
            PaletteItem {
                title: "Zoom Rows (1 / All)".into(),
                subtitle: "Toggle between single row and all live rows (Super+Tab / Super+-)".into(),
                tag: "WM".into(),
                keywords: String::new(),
                action: PaletteAction::ToggleOverview,
            },
            PaletteItem {
                title: "System Timeline".into(),
                subtitle: "Inspect live builds, processes, UI latency & token spend (Super+P)".into(),
                tag: "WM".into(),
                keywords: String::new(),
                action: PaletteAction::ToggleTimeline,
            },
            PaletteItem {
                title: "Toggle Fullscreen".into(),
                subtitle: "Expand or restore the focused window in its row (Super+F)".into(),
                tag: "Window".into(),
                keywords: String::new(),
                action: PaletteAction::ToggleFullscreen,
            },
            PaletteItem {
                title: "Close Window".into(),
                subtitle: "Close the focused window (Super+W)".into(),
                tag: "Window".into(),
                keywords: String::new(),
                action: PaletteAction::CloseWindow,
            },
            PaletteItem {
                title: "Move Window to New Row".into(),
                subtitle: "Give the focused window a row of its own".into(),
                tag: "Window".into(),
                keywords: String::new(),
                action: PaletteAction::MoveWindowToNewRow,
            },
            PaletteItem {
                title: "Move Window Down a Row".into(),
                subtitle: "Send the focused window to the next row (Super+Shift+J)".into(),
                tag: "Window".into(),
                keywords: String::new(),
                action: PaletteAction::MoveWindowRow(1),
            },
            PaletteItem {
                title: "Move Window Up a Row".into(),
                subtitle: "Send the focused window to the previous row (Super+Shift+K)".into(),
                tag: "Window".into(),
                keywords: String::new(),
                action: PaletteAction::MoveWindowRow(-1),
            },
        ];

        for (id, label) in [
            ("codex", "Codex"),
            ("claude", "Claude"),
            ("pi", "Pi"),
            ("agy", "Antigravity (agy)"),
        ] {
            if bin_exists(id) {
                items.push(PaletteItem {
                    title: format!("{label} — New Workspace"),
                    subtitle: format!("Launch {id} in its own workspace group without disturbing yours"),
                    tag: "Agent".into(),
                    keywords: String::new(),
                    action: PaletteAction::SpawnAgent {
                        runtime: id.into(),
                        new_workspace: true,
                    },
                });
                items.push(PaletteItem {
                    title: format!("{label} — Here"),
                    subtitle: format!("Pair with {id} in the current tiled workspace"),
                    tag: "Agent".into(),
                    keywords: String::new(),
                    action: PaletteAction::SpawnAgent {
                        runtime: id.into(),
                        new_workspace: false,
                    },
                });
            }
        }

        items.extend(discover_desktop_apps());
        // Everyday apps first (what people open a launcher for), then places, WM controls, agents.
        items.sort_by_key(|it| match it.tag.as_str() {
            "App" => 0,
            "WM" | "Window" => 1,
            _ => 2,
        });
        self.items = items;
    }

    pub(crate) fn filtered(&self) -> Vec<PaletteItem> {
        let q = self.query.trim().to_ascii_lowercase();
        let mut out: Vec<PaletteItem> = if q.is_empty() {
            self.items.clone()
        } else {
            self.items.iter().filter(|it| item_matches(it, &q)).cloned().collect()
        };
        if !q.is_empty() {
            out.push(PaletteItem {
                title: format!("Run `{}`", self.query.trim()),
                subtitle: "Execute command in a new terminal tile".into(),
                tag: "Run".into(),
                keywords: String::new(),
                action: PaletteAction::RunInTerminal(self.query.trim().to_string()),
            });
        }
        out
    }

    pub(crate) fn push_text(&mut self, text: &str) {
        if self.query_selected {
            self.query.clear();
            self.query_selected = false;
        }
        for ch in text.chars() {
            if !ch.is_control() {
                self.query.push(ch);
            }
        }
        self.selected = 0;
    }

    pub(crate) fn backspace(&mut self) {
        if std::mem::take(&mut self.query_selected) {
            self.query.clear();
        } else {
            self.query.pop();
        }
        self.selected = 0;
    }

    /// Ctrl+A, as in any text field.
    pub(crate) fn select_all(&mut self) {
        self.query_selected = !self.query.is_empty();
    }

    /// Ctrl+Backspace: delete the last word (and the spaces before it).
    pub(crate) fn delete_word(&mut self) {
        if std::mem::take(&mut self.query_selected) {
            self.query.clear();
        } else {
            let kept = self.query.trim_end().trim_end_matches(|c: char| !c.is_whitespace()).len();
            self.query.truncate(kept);
        }
        self.selected = 0;
    }

    pub(crate) fn move_selection(&mut self, delta: isize) {
        let len = self.filtered().len();
        if len == 0 {
            self.selected = 0;
            return;
        }
        let next = (self.selected as isize + delta).rem_euclid(len as isize) as usize;
        self.selected = next;
    }

    pub(crate) fn confirm(&mut self) -> Option<PaletteAction> {
        let list = self.filtered();
        let item = list.get(self.selected).or_else(|| list.first())?.clone();
        self.close();
        Some(item.action)
    }

    pub(crate) fn handle_click(&mut self, x: f64, y: f64) -> Option<Option<PaletteAction>> {
        if !self.open {
            return None;
        }
        if !self.modal_rect.contains(x, y) {
            self.close();
            return Some(None);
        }
        for &(rect, idx) in &self.row_rects {
            if rect.contains(x, y) {
                self.selected = idx;
                return Some(self.confirm());
            }
        }
        Some(None)
    }

    pub(crate) fn paint(&mut self, frame: &mut Frame, text: &mut TextCache) {
        if !self.open {
            return;
        }
        let vw = frame.width as i32;
        let vh = frame.height as i32;
        dim_rect(frame, Rect::full((frame.width, frame.height)), 145);

        let mw = 560.min(vw - 48).max(320);
        let mh = 420.min(vh - 96).max(240);
        let mx = (vw - mw) / 2;
        let my = ((vh - mh) / 3).max(52);
        self.modal_rect = Rect {
            x: mx,
            y: my,
            width: mw,
            height: mh,
        };
        draw_rounded_card(frame, self.modal_rect, 12, MODAL_BG, MODAL_BORDER);

        // Search input box
        let input_rect = Rect {
            x: mx + 14,
            y: my + 14,
            width: mw - 28,
            height: 40,
        };
        draw_rounded_card(frame, input_rect, 8, INPUT_BG, MODAL_BORDER);
        if self.query.is_empty() {
            text.draw(
                frame,
                input_rect.x + 14,
                input_rect.y + 12,
                "Search apps, workspaces, agents, or type a command...",
                13.5,
                false,
                input_rect.width - 28,
                TEXT_MUTED,
            );
        } else {
            if self.query_selected {
                let w = text.measure(&self.query, 14.0, false).min(input_rect.width - 28);
                let sel = Rect { x: input_rect.x + 12, y: input_rect.y + 9, width: w + 4, height: 22 };
                crate::text::fill_rounded_rect(frame, sel, 3, ROW_SEL_BG);
            }
            let shown = if self.query_selected { self.query.clone() } else { format!("{}|", self.query) };
            text.draw(
                frame,
                input_rect.x + 14,
                input_rect.y + 12,
                &shown,
                14.0,
                false,
                input_rect.width - 28,
                TEXT_PRI,
            );
        }

        // Filtered rows
        let list = self.filtered();
        if self.selected >= list.len() && !list.is_empty() {
            self.selected = list.len() - 1;
        }
        self.row_rects.clear();
        let mut ry = input_rect.y + input_rect.height + 12;
        let row_h = 46;
        let max_rows = ((my + mh - 36 - ry) / (row_h + 4)).max(1) as usize;
        let scroll = self.selected.saturating_sub(max_rows.saturating_sub(1));

        for (idx, item) in list.iter().enumerate().skip(scroll).take(max_rows) {
            let r = Rect {
                x: mx + 14,
                y: ry,
                width: mw - 28,
                height: row_h,
            };
            let sel = idx == self.selected;
            if sel {
                draw_rounded_card(frame, r, 8, ROW_SEL_BG, ROW_SEL_BORDER);
            } else {
                fill_rounded_rect(frame, r, 8, [0x16, 0x1b, 0x26, 0xff]);
            }
            let tag_w = text.measure(&item.tag, 11.0, false) + 16;
            let tag_r = Rect {
                x: r.x + r.width - tag_w - 10,
                y: r.y + (row_h - 22) / 2,
                width: tag_w,
                height: 22,
            };
            fill_rounded_rect(frame, tag_r, 6, TAG_BG);
            text.draw(
                frame,
                tag_r.x + 8,
                tag_r.y + 4,
                &item.tag,
                11.0,
                false,
                tag_w - 8,
                if sel { ACCENT } else { TEXT_MUTED },
            );

            let text_w = r.width - tag_w - 30;
            text.draw_bold(frame, r.x + 12, r.y + 7, &item.title, 13.0, text_w, TEXT_PRI);
            text.draw(frame, r.x + 12, r.y + 25, &item.subtitle, 11.5, false, text_w, TEXT_MUTED);
            self.row_rects.push((r, idx));
            ry += row_h + 4;
        }

        // Subtle footer hint
        text.draw(
            frame,
            mx + 16,
            my + mh - 24,
            "Enter to launch  ·  Up/Down to navigate  ·  Esc to close",
            11.0,
            false,
            mw - 32,
            TEXT_MUTED,
        );
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;

    fn app(title: &str, subtitle: &str, keywords: &str) -> PaletteItem {
        PaletteItem { title: title.into(), subtitle: subtitle.into(), tag: "App".into(), keywords: keywords.into(), action: PaletteAction::SpawnTerminal }
    }

    #[test]
    fn matches_desktop_entry_search_fields() {
        let thunar = app("Thunar File Manager", "File Manager — Browse the filesystem", "folder explorer thunar");
        assert!(item_matches(&thunar, "file manager"));
        assert!(item_matches(&thunar, "explorer"));
        assert!(!item_matches(&thunar, "pdf"));
    }

    #[test]
    fn an_open_window_is_found_by_its_title_or_app() {
        let window = OpenWindow { id: 4, title: "~/Documents/shopping.txt - Mousepad".into(), app: "org.xfce.mousepad".into(), row: 2 };
        let item = open_window_item(&window);
        assert!(item_matches(&item, "shopping"));
        assert!(item_matches(&item, "mousepad"));
        assert!(matches!(item.action, PaletteAction::FocusWindow(4)));
        assert_eq!(item.subtitle, "Go to this open window in row 2");
    }
}
