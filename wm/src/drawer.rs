use std::{collections::BTreeMap, path::Path, sync::Arc};

use harness_core::{
    fleet::{collect_fleet_snapshot, FleetSnapshot},
    models::{probe_runtimes, RuntimeReadiness},
    profile::{profile_live_application, profile_session_unified, UnifiedProfile},
    spans::AppSpan,
};

use crate::{
    layout::Rect,
    render::Frame,
    stream::SurfaceTexture,
    text::{draw_bordered_rect, TextCache},
};

pub(crate) const NATIVE_DRAWER_ID: u64 = 900_001;

const BG: [u8; 4] = [0x0f, 0x13, 0x1b, 0xff];
const PANEL: [u8; 4] = [0x14, 0x19, 0x24, 0xff];
const CARD: [u8; 4] = [0x19, 0x20, 0x2e, 0xff];
const BORDER: [u8; 4] = [0x25, 0x2e, 0x40, 0xff];
const TEXT: [u8; 4] = [0xe6, 0xed, 0xf6, 0xff];
const MUTED: [u8; 4] = [0x87, 0x95, 0xab, 0xff];
const CYAN: [u8; 4] = [0x5b, 0x9c, 0xf6, 0xff];
const GREEN: [u8; 4] = [0x34, 0xd3, 0x99, 0xff];
const PURPLE: [u8; 4] = [0xa7, 0x8b, 0xfa, 0xff];
const AMBER: [u8; 4] = [0xf5, 0x9e, 0x0b, 0xff];
const INDIGO: [u8; 4] = [0x81, 0x8c, 0xf8, 0xff];
const RED: [u8; 4] = [0xf8, 0x71, 0x71, 0xff];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DrawerTab {
    Telemetry,
    Flamechart,
    Models,
}

impl DrawerTab {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Telemetry => "telemetry",
            Self::Flamechart => "flamechart",
            Self::Models => "models",
        }
    }

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Telemetry => "Telemetry & Traces",
            Self::Flamechart => "Unified Flamechart",
            Self::Models => "Models & Runtimes",
        }
    }
}

#[derive(Clone)]
enum HitAction {
    SwitchTab(DrawerTab),
    Refresh,
    Close,
    OpenLiveFlame,
    OpenSessionFlame(usize),
    OpenBlindFlame(usize),
    SelectSpan(usize),
    ToggleTokenMode,
    ZoomIn,
    ZoomOut,
    ZoomReset,
}

struct HitBox {
    rect: Rect,
    action: HitAction,
}

pub(crate) struct NativeDrawer {
    pub(crate) tab: Option<DrawerTab>,
    pub(crate) rev: u64,
    width: u32,
    height: u32,
    scroll_y: i32,
    zoom: f64,
    token_mode: bool,
    fleet: Option<FleetSnapshot>,
    runtimes: Vec<RuntimeReadiness>,
    profile: Option<UnifiedProfile>,
    selected_span: Option<usize>,
    hitboxes: Vec<HitBox>,
    texture: Option<SurfaceTexture>,
    dirty: bool,
    text: TextCache,
}

impl Default for NativeDrawer {
    fn default() -> Self {
        Self {
            tab: None,
            rev: 1,
            width: 560,
            height: 856,
            scroll_y: 0,
            zoom: 1.0,
            token_mode: false,
            fleet: None,
            runtimes: Vec::new(),
            profile: None,
            selected_span: None,
            hitboxes: Vec::new(),
            texture: None,
            dirty: true,
            text: TextCache::default(),
        }
    }
}

impl NativeDrawer {
    pub(crate) fn is_open(&self) -> bool {
        self.tab.is_some()
    }

    pub(crate) fn active_name(&self) -> Option<&'static str> {
        self.tab.map(|t| match t {
            DrawerTab::Models => "models",
            DrawerTab::Telemetry | DrawerTab::Flamechart => "telemetry",
        })
    }

    pub(crate) fn open(&mut self, tab: DrawerTab, live_spans: &[AppSpan]) {
        self.tab = Some(tab);
        self.scroll_y = 0;
        if tab == DrawerTab::Flamechart {
            let p = profile_live_application(5 * 60 * 1000, live_spans);
            self.profile = Some(if p.spans.is_empty() {
                profile_live_application(30 * 60 * 1000, live_spans)
            } else {
                p
            });
            self.selected_span = None;
            self.zoom = 1.0;
        }
        self.refresh_data(live_spans);
        self.dirty = true;
    }

    pub(crate) fn close(&mut self) {
        self.tab = None;
        self.texture = None;
        self.hitboxes.clear();
        self.dirty = true;
    }

    pub(crate) fn toggle(&mut self, tab: DrawerTab, live_spans: &[AppSpan]) -> bool {
        let same = matches!(
            (self.tab, tab),
            (Some(DrawerTab::Models), DrawerTab::Models)
                | (Some(DrawerTab::Telemetry | DrawerTab::Flamechart), DrawerTab::Telemetry)
        );
        if same {
            self.close();
            false
        } else {
            self.open(tab, live_spans);
            true
        }
    }

    pub(crate) fn refresh_data(&mut self, live_spans: &[AppSpan]) {
        match self.tab {
            Some(DrawerTab::Telemetry) => {
                self.fleet = Some(collect_fleet_snapshot(live_spans));
            }
            Some(DrawerTab::Models) => {
                self.runtimes = probe_runtimes();
            }
            Some(DrawerTab::Flamechart) => {
                if self.profile.is_none() || self.profile.as_ref().is_some_and(|p| p.source_id == "live-app") {
                    self.profile = Some(profile_live_application(30 * 60 * 1000, live_spans));
                }
            }
            None => {}
        }
        self.dirty = true;
    }

    pub(crate) fn handle_scroll(&mut self, dy: f64) -> bool {
        if !self.is_open() {
            return false;
        }
        let delta = (dy * 3.0).round() as i32;
        self.scroll_y = (self.scroll_y + delta).clamp(0, 1800);
        self.dirty = true;
        true
    }

    /// Handle a click in drawer-local coordinates `(lx, ly)`. Returns `true` if drawer state changed.
    pub(crate) fn handle_click(&mut self, lx: f64, ly: f64, live_spans: &[AppSpan]) -> bool {
        let action = self
            .hitboxes
            .iter()
            .rev()
            .find(|h| h.rect.contains(lx, ly))
            .map(|h| h.action.clone());
        let Some(action) = action else {
            return false;
        };
        match action {
            HitAction::Close => {
                self.close();
            }
            HitAction::Refresh => {
                self.refresh_data(live_spans);
            }
            HitAction::SwitchTab(tab) => {
                self.tab = Some(tab);
                self.scroll_y = 0;
                if tab == DrawerTab::Flamechart && self.profile.is_none() {
                    let p = profile_live_application(5 * 60 * 1000, live_spans);
                    self.profile = Some(if p.spans.is_empty() {
                        profile_live_application(30 * 60 * 1000, live_spans)
                    } else {
                        p
                    });
                }
                self.refresh_data(live_spans);
            }
            HitAction::OpenLiveFlame => {
                self.tab = Some(DrawerTab::Flamechart);
                let p = profile_live_application(5 * 60 * 1000, live_spans);
                self.profile = Some(if p.spans.is_empty() {
                    profile_live_application(30 * 60 * 1000, live_spans)
                } else {
                    p
                });
                self.selected_span = None;
                self.zoom = 1.0;
                self.scroll_y = 0;
                self.dirty = true;
            }
            HitAction::OpenSessionFlame(idx) => {
                if let Some(sess) = self.fleet.as_ref().and_then(|f| f.recent_sessions.get(idx)).cloned() {
                    let p = profile_session_unified(Path::new(&sess.file_path), &sess.id, &sess.runtime);
                    self.profile = Some(p);
                    self.selected_span = None;
                    self.zoom = 1.0;
                    self.scroll_y = 0;
                    self.tab = Some(DrawerTab::Flamechart);
                    self.dirty = true;
                }
            }
            HitAction::OpenBlindFlame(idx) => {
                if let Some(tr) = self.fleet.as_ref().and_then(|f| f.blind_traces.get(idx)).cloned() {
                    let resolved = if !tr.trace_jsonl_path.is_empty() && Path::new(&tr.trace_jsonl_path).exists() {
                        Some(std::path::PathBuf::from(&tr.trace_jsonl_path))
                    } else {
                        Path::new(&tr.trace_jsonl_path)
                            .file_name()
                            .map(|f| harness_core::harness_home().join("blind-traces").join(f))
                            .filter(|p| p.exists())
                    };
                    let p = if let Some(path) = resolved {
                        profile_session_unified(&path, &tr.session_id, &tr.runtime)
                    } else {
                        profile_live_application(30 * 60 * 1000, live_spans)
                    };
                    self.profile = Some(p);
                    self.selected_span = None;
                    self.zoom = 1.0;
                    self.scroll_y = 0;
                    self.tab = Some(DrawerTab::Flamechart);
                    self.dirty = true;
                }
            }
            HitAction::SelectSpan(idx) => {
                self.selected_span = Some(idx);
                self.dirty = true;
            }
            HitAction::ToggleTokenMode => {
                self.token_mode = !self.token_mode;
                self.scroll_y = 0;
                self.dirty = true;
            }
            HitAction::ZoomIn => {
                self.zoom = (self.zoom * 1.6).min(16.0);
                self.dirty = true;
            }
            HitAction::ZoomOut => {
                self.zoom = (self.zoom / 1.6).max(1.0);
                self.dirty = true;
            }
            HitAction::ZoomReset => {
                self.zoom = 1.0;
                self.dirty = true;
            }
        }
        true
    }

    pub(crate) fn ensure_texture(&mut self, rect: Rect) -> Option<SurfaceTexture> {
        let tab = self.tab?;
        let w = rect.width.max(320) as u32;
        let h = rect.height.max(240) as u32;
        if self.width != w || self.height != h {
            self.width = w;
            self.height = h;
            self.dirty = true;
        }
        if !self.dirty {
            return self.texture.clone();
        }
        let mut frame = Frame::new(w, h);
        frame.fill_rect(Rect::full((w, h)), BG);
        self.hitboxes.clear();

        // Header bar (y = 0..46)
        self.render_header(&mut frame, w as i32, tab);

        // Body area (y >= 46)
        match tab {
            DrawerTab::Telemetry => self.render_telemetry(&mut frame, w as i32, h as i32),
            DrawerTab::Flamechart => self.render_flamechart(&mut frame, w as i32, h as i32),
            DrawerTab::Models => self.render_models(&mut frame, w as i32, h as i32),
        }

        self.rev = self.rev.saturating_add(1);
        let tex = SurfaceTexture {
            changed: None,
            width: w,
            height: h,
            rev: self.rev,
            rgba: Arc::from(frame.into_rgba()),
        };
        self.texture = Some(tex.clone());
        self.dirty = false;
        Some(tex)
    }

    fn push_btn(&mut self, frame: &mut Frame, rect: Rect, label: &str, active: bool, accent: [u8; 4], action: HitAction) {
        let fill = if active { [0x1c, 0x2e, 0x4a, 0xff] } else { CARD };
        let border = if active { accent } else { BORDER };
        draw_bordered_rect(frame, rect, fill, border);
        let tw = self.text.measure(label, 12.0, false);
        let tx = rect.x + ((rect.width - tw) / 2).max(6);
        let ty = rect.y + ((rect.height - 13) / 2).max(4);
        self.text.draw(frame, tx, ty, label, 12.0, false, rect.width - 8, if active { accent } else { TEXT });
        self.hitboxes.push(HitBox { rect, action });
    }

    fn render_header(&mut self, frame: &mut Frame, w: i32, tab: DrawerTab) {
        frame.fill_rect(Rect { x: 0, y: 0, width: w, height: 46 }, PANEL);
        frame.fill_rect(Rect { x: 0, y: 45, width: w, height: 1 }, BORDER);

        let tabs = [
            (DrawerTab::Flamechart, "Timeline", 84),
            (DrawerTab::Telemetry, "Activity", 80),
            (DrawerTab::Models, "Runtimes", 86),
        ];
        let mut x = 12;
        for (t, label, bw) in tabs {
            self.push_btn(
                frame,
                Rect { x, y: 9, width: bw, height: 28 },
                label,
                tab == t,
                CYAN,
                HitAction::SwitchTab(t),
            );
            x += bw + 6;
        }
        self.push_btn(
            frame,
            Rect { x: w - 154, y: 9, width: 68, height: 28 },
            "Refresh",
            false,
            CYAN,
            HitAction::Refresh,
        );
        self.push_btn(
            frame,
            Rect { x: w - 80, y: 9, width: 68, height: 28 },
            "x Close",
            false,
            RED,
            HitAction::Close,
        );
    }

    fn render_telemetry(&mut self, frame: &mut Frame, w: i32, h: i32) {
        let Some(fleet) = self.fleet.clone() else {
            self.text.draw(frame, 16, 68, "Loading telemetry...", 14.0, false, w - 32, MUTED);
            return;
        };
        let mut y = 58 - self.scroll_y;
        let pad = 14;
        let inner_w = w - pad * 2;

        // 4 KPI cards
        let card_w = (inner_w - 24) / 4;
        let kpis = [
            ("Sessions", fleet.sessions_count.to_string(), CYAN),
            ("Events", fleet.app_spans_count.to_string(), GREEN),
            ("Active Time", fmt_ms(fleet.total_app_ms), AMBER),
            ("Errors", fleet.total_errors.to_string(), if fleet.total_errors > 0 { RED } else { TEXT }),
        ];
        if y + 54 > 46 && y < h {
            for (i, (lbl, val, col)) in kpis.iter().enumerate() {
                let cx = pad + (i as i32) * (card_w + 8);
                draw_bordered_rect(frame, Rect { x: cx, y, width: card_w, height: 52 }, CARD, BORDER);
                self.text.draw(frame, cx + 10, y + 8, lbl, 11.0, false, card_w - 16, MUTED);
                self.text.draw(frame, cx + 10, y + 25, val, 16.5, true, card_w - 16, *col);
            }
        }
        y += 64;

        // Primary action: Live Unified Timeline
        if y + 32 > 46 && y < h {
            self.push_btn(
                frame,
                Rect { x: pad, y, width: inner_w, height: 30 },
                "Open Live System Timeline",
                true,
                CYAN,
                HitAction::OpenLiveFlame,
            );
        }
        y += 42;

        // Slowest Operations
        if y > 40 && y < h {
            self.text.draw_bold(frame, pad, y, "Slowest Recent Operations", 12.0, inner_w, TEXT);
        }
        y += 20;
        if fleet.top_operations.is_empty() {
            if y > 46 && y < h {
                self.text.draw(frame, pad, y, "Run commands or open apps to record activity.", 12.0, false, inner_w, MUTED);
            }
            y += 24;
        } else {
            for op in fleet.top_operations.iter().take(6) {
                if y + 24 > 46 && y < h {
                    draw_bordered_rect(frame, Rect { x: pad, y, width: inner_w, height: 24 }, PANEL, BORDER);
                    let col = kind_color(&op.kind, op.errors == 0);
                    frame.fill_rect(Rect { x: pad + 2, y: y + 3, width: 3, height: 18 }, col);
                    self.text.draw(frame, pad + 10, y + 5, &op.key, 12.0, true, 190, TEXT);
                    let stats = format!(
                        "{} calls · {} tot · p95 {} · {} err",
                        op.calls,
                        fmt_ms(op.total_ms),
                        fmt_ms(op.p95_ms),
                        op.errors
                    );
                    self.text.draw(frame, pad + 206, y + 5, &stats, 11.5, false, inner_w - 214, MUTED);
                }
                y += 28;
            }
        }
        y += 10;

        // Recent Traces (only shown when non-empty)
        if !fleet.blind_traces.is_empty() {
            if y > 40 && y < h {
                self.text.draw_bold(frame, pad, y, "Recorded Trials", 12.0, inner_w, TEXT);
            }
            y += 20;
            for (idx, tr) in fleet.blind_traces.iter().take(4).enumerate() {
                if y + 36 > 46 && y < h {
                    draw_bordered_rect(frame, Rect { x: pad, y, width: inner_w, height: 36 }, PANEL, BORDER);
                    let head = format!(
                        "{}/{} · {} · {} tok · {} steps",
                        tr.mode,
                        tr.runtime,
                        fmt_ms(tr.elapsed_ms),
                        fmt_k(tr.tokens_total),
                        tr.actions
                    );
                    self.text.draw(frame, pad + 8, y + 4, &head, 11.5, true, inner_w - 84, CYAN);
                    self.text.draw(frame, pad + 8, y + 19, &tr.task_preview, 11.5, false, inner_w - 84, MUTED);
                    self.push_btn(
                        frame,
                        Rect { x: pad + inner_w - 68, y: y + 5, width: 62, height: 26 },
                        "View",
                        false,
                        PURPLE,
                        HitAction::OpenBlindFlame(idx),
                    );
                }
                y += 40;
            }
            y += 10;
        }

        // Recent Sessions
        if !fleet.recent_sessions.is_empty() {
            if y > 40 && y < h {
                self.text.draw_bold(frame, pad, y, "Recent Sessions", 12.0, inner_w, TEXT);
            }
            y += 20;
            for (idx, s) in fleet.recent_sessions.iter().take(8).enumerate() {
                if y + 36 > 46 && y < h {
                    draw_bordered_rect(frame, Rect { x: pad, y, width: inner_w, height: 36 }, PANEL, BORDER);
                    let meta = format!(
                        "{} · {} · {} tools · {} tok",
                        s.runtime,
                        s.model.as_deref().unwrap_or("-"),
                        s.tool_calls,
                        fmt_k(s.tokens)
                    );
                    self.text.draw(frame, pad + 8, y + 4, &s.label, 12.0, false, inner_w - 84, TEXT);
                    self.text.draw(frame, pad + 8, y + 19, &meta, 11.0, false, inner_w - 84, MUTED);
                    self.push_btn(
                        frame,
                        Rect { x: pad + inner_w - 68, y: y + 5, width: 62, height: 26 },
                        "Timeline",
                        false,
                        CYAN,
                        HitAction::OpenSessionFlame(idx),
                    );
                }
                y += 40;
            }
        }
    }

    fn render_flamechart(&mut self, frame: &mut Frame, w: i32, h: i32) {
        let Some(prof) = self.profile.clone() else {
            self.text.draw(frame, 16, 68, "No trace loaded yet.", 13.0, false, w - 32, MUTED);
            return;
        };
        let pad = 14;
        let inner_w = w - pad * 2;
        let mut y = 56;

        // Title + Time/Tokens toggle + Zoom controls
        let has_tokens = prof.token_breakdown.total > 0;
        self.text.draw(frame, pad, y + 4, &prof.title, 13.5, false, inner_w - 238, TEXT);
        if has_tokens {
            self.push_btn(
                frame,
                Rect { x: w - 236, y, width: 64, height: 24 },
                if self.token_mode { "Time" } else { "Tokens" },
                self.token_mode,
                PURPLE,
                HitAction::ToggleTokenMode,
            );
        }
        self.push_btn(frame, Rect { x: w - 166, y, width: 32, height: 24 }, "+", false, CYAN, HitAction::ZoomIn);
        self.push_btn(frame, Rect { x: w - 130, y, width: 32, height: 24 }, "-", false, CYAN, HitAction::ZoomOut);
        self.push_btn(frame, Rect { x: w - 94, y, width: 80, height: 24 }, "Reset 1x", false, MUTED, HitAction::ZoomReset);
        y += 30;

        // Breakdown strip (non-zero buckets + wall + errors so it never clips)
        let b = &prof.breakdown_ms;
        let tb = &prof.token_breakdown;
        let summary = if self.token_mode && has_tokens {
            format!(
                "tok {} (fresh {} | cached {} | out {} | rsn {}) | {} calls | base {} -> peak {}",
                fmt_k(tb.total),
                fmt_k(tb.fresh_input),
                fmt_k(tb.cached_replay),
                fmt_k(tb.output),
                fmt_k(tb.reasoning),
                tb.api_calls,
                fmt_k(tb.baseline_context),
                fmt_k(tb.peak_context),
            )
        } else {
            let mut parts = vec![format!("wall {}", fmt_ms(prof.wall_ms))];
            if b.llm > 0 {
                parts.push(format!("llm {}", fmt_ms(b.llm)));
            }
            if b.tool > 0 {
                parts.push(format!("tool {}", fmt_ms(b.tool)));
            }
            if b.wm > 0 {
                parts.push(format!("wm {}", fmt_ms(b.wm)));
            }
            if b.app > 0 {
                parts.push(format!("app {}", fmt_ms(b.app)));
            }
            if b.hook + b.proc > 0 {
                parts.push(format!("proc {}", fmt_ms(b.hook + b.proc)));
            }
            if tb.total > 0 {
                parts.push(format!("{} tok ({} fresh)", fmt_k(tb.total), fmt_k(tb.fresh_input)));
            }
            parts.push(format!("{} err", prof.error_count));
            parts.join(" | ")
        };
        self.text.draw(frame, pad, y, &summary, 11.0, true, inner_w, if self.token_mode { PURPLE } else { CYAN });
        y += 20;

        if self.token_mode && has_tokens {
            let legend = [("CACHED REPLAY", [0x2f, 0x4b, 0x7c, 0xff]), ("FRESH INPUT", AMBER), ("OUTPUT+RSN", PURPLE)];
            let mut lx = pad;
            for (lbl, col) in legend {
                frame.fill_rect(Rect { x: lx, y: y + 3, width: 10, height: 10 }, col);
                self.text.draw(frame, lx + 14, y, lbl, 10.5, true, 120, MUTED);
                lx += 14 + self.text.measure(lbl, 10.5, true) + 12;
            }
            y += 20;
            let chart_h = (h - y - 16).max(200);
            draw_bordered_rect(frame, Rect { x: pad, y, width: inner_w, height: chart_h }, PANEL, BORDER);
            let mut cy = y + 10 - self.scroll_y;
            let bar_x0 = pad + 10;
            let max_w = (inner_w - 20).max(120);
            if !tb.per_call.is_empty() {
                if cy > y && cy < y + chart_h - 14 {
                    self.text.draw(frame, bar_x0, cy, "PER-CALL CONTEXT & TOKEN SPEND", 11.0, true, max_w, MUTED);
                }
                cy += 18;
                let max_call = tb
                    .per_call
                    .iter()
                    .map(|c| c.context_size + c.output + c.reasoning)
                    .max()
                    .unwrap_or(1)
                    .max(1) as f64;
                let bar_w = (max_w - 220).max(100) as f64;
                for c in &tb.per_call {
                    if cy + 18 > y && cy < y + chart_h - 4 {
                        let idx_lbl = format!("#{}", c.call_index);
                        self.text.draw(frame, bar_x0, cy + 2, &idx_lbl, 11.0, true, 28, MUTED);
                        let bx = bar_x0 + 30;
                        frame.fill_rect(Rect { x: bx, y: cy + 1, width: bar_w as i32, height: 16 }, BG);
                        let cw = ((c.cached_input as f64 / max_call) * bar_w).round() as i32;
                        let fw = ((c.fresh_input as f64 / max_call) * bar_w).round() as i32;
                        let ow = (((c.output + c.reasoning) as f64 / max_call) * bar_w).round().max(if c.output + c.reasoning > 0 { 2.0 } else { 0.0 }) as i32;
                        if cw > 0 {
                            frame.fill_rect(Rect { x: bx, y: cy + 1, width: cw, height: 16 }, [0x2f, 0x4b, 0x7c, 0xff]);
                        }
                        if fw > 0 {
                            frame.fill_rect(Rect { x: bx + cw, y: cy + 1, width: fw, height: 16 }, AMBER);
                        }
                        if ow > 0 {
                            frame.fill_rect(Rect { x: bx + cw + fw, y: cy + 1, width: ow, height: 16 }, PURPLE);
                        }
                        let meta = format!("{} (+{}) {}", fmt_k(c.context_size), fmt_k(c.context_delta), c.cause);
                        self.text.draw(frame, bx + bar_w as i32 + 8, cy + 2, &meta, 10.5, true, 182, TEXT);
                    }
                    cy += 22;
                }
                cy += 8;
            }
            if !tb.causes.is_empty() {
                if cy > y && cy < y + chart_h - 14 {
                    self.text.draw(frame, bar_x0, cy, "TOKEN SPEND BY CAUSE (DIRECT + REPLAY TAX)", 11.0, true, max_w, MUTED);
                }
                cy += 18;
                for c in &tb.causes {
                    if cy + 22 > y && cy < y + chart_h - 4 {
                        draw_bordered_rect(frame, Rect { x: bar_x0, y: cy, width: max_w, height: 22 }, CARD, BORDER);
                        let line = format!(
                            "{} ({}x)  direct {}  replay {}  tot {}",
                            c.cause,
                            c.events,
                            fmt_k(c.direct_tokens),
                            fmt_k(c.replay_impact_tokens),
                            fmt_k(c.direct_tokens + c.replay_impact_tokens),
                        );
                        self.text.draw(frame, bar_x0 + 8, cy + 4, &line, 11.0, true, max_w - 16, TEXT);
                    }
                    cy += 26;
                }
            }
            return;
        }

        // Legend
        let legend = [("LLM", CYAN), ("TOOL", PURPLE), ("WM", GREEN), ("APP", AMBER), ("HOOK/PROC", INDIGO), ("ERR", RED)];
        let mut lx = pad;
        for (lbl, col) in legend {
            frame.fill_rect(Rect { x: lx, y: y + 3, width: 10, height: 10 }, col);
            self.text.draw(frame, lx + 14, y, lbl, 10.5, true, 80, MUTED);
            lx += 14 + self.text.measure(lbl, 10.5, true) + 12;
        }
        y += 20;

        // Timeline Flamechart viewport (leaves 135px at bottom for Span Inspector)
        let inspector_h = 132;
        let chart_h = (h - y - inspector_h - 14).max(160);
        draw_bordered_rect(frame, Rect { x: pad, y, width: inner_w, height: chart_h }, PANEL, BORDER);

        if prof.spans.is_empty() {
            self.text.draw(frame, pad + 14, y + 20, "No spans recorded in this window yet.", 12.5, false, inner_w - 28, MUTED);
        } else {
            // Group spans by `source` (lane) and sort outer/parent spans before inner children
            // so parent processes (e.g. `cargo`, `npm`) stack cleanly above nested children (`rustc`, `tsc`).
            let mut lanes: BTreeMap<String, Vec<(usize, &AppSpan)>> = BTreeMap::new();
            for (idx, s) in prof.spans.iter().enumerate() {
                lanes.entry(s.source.clone()).or_default().push((idx, s));
            }
            for items in lanes.values_mut() {
                items.sort_by(|(_, a), (_, b)| {
                    a.start_ms
                        .cmp(&b.start_ms)
                        .then_with(|| b.dur_ms.cmp(&a.dur_ms))
                });
            }
            let total_ms = prof.wall_ms.max(1) as f64;
            let bar_x0 = pad + 8;
            let bar_w = (inner_w - 16) as f64;
            let mut ly = y + 8 - self.scroll_y;
            let row_h = 20;

            for (source, items) in lanes {
                if ly + 16 > y && ly < y + chart_h - 4 {
                    self.text.draw(frame, bar_x0, ly, &format!("LANE: {source}"), 11.0, true, inner_w - 20, MUTED);
                }
                ly += 17;
                // Greedy row packing for overlapping spans within the lane
                let mut row_ends: Vec<u64> = Vec::new();
                for (span_idx, s) in items {
                    let level = row_ends
                        .iter()
                        .position(|&end| end <= s.start_ms)
                        .unwrap_or_else(|| {
                            row_ends.push(0);
                            row_ends.len() - 1
                        });
                    row_ends[level] = s.end_ms.max(s.start_ms + 1);
                    let sy = ly + (level as i32) * (row_h + 3);
                    if sy < y + 2 || sy + row_h > y + chart_h - 2 {
                        continue;
                    }
                    let rel_start = s.start_ms.saturating_sub(prof.start_ms) as f64;
                    let rel_dur = s.dur_ms.max(1) as f64;
                    let sx = bar_x0 + ((rel_start / total_ms) * bar_w * self.zoom).round() as i32;
                    let sw = ((rel_dur / total_ms) * bar_w * self.zoom).round().max(6.0) as i32;
                    if sx >= pad + inner_w - 4 || sx + sw <= bar_x0 {
                        continue;
                    }
                    let clipped_x = sx.max(bar_x0);
                    let clipped_r = (sx + sw).min(pad + inner_w - 6);
                    let clipped_w = (clipped_r - clipped_x).max(4);
                    let col = kind_color(&s.kind, s.ok);
                    let selected = self.selected_span == Some(span_idx);
                    let rect = Rect { x: clipped_x, y: sy, width: clipped_w, height: row_h };
                    draw_bordered_rect(frame, rect, col, if selected { TEXT } else { BG });
                    if clipped_w >= 40 {
                        let lbl = format!("{} ({})", s.category, fmt_ms(s.dur_ms));
                        self.text.draw(frame, clipped_x + 4, sy + 4, &lbl, 10.5, true, clipped_w - 8, BG);
                    }
                    self.hitboxes.push(HitBox {
                        rect,
                        action: HitAction::SelectSpan(span_idx),
                    });
                }
                ly += (row_ends.len().max(1) as i32) * (row_h + 3) + 10;
            }
        }

        // Span Inspector panel at bottom
        let iy = y + chart_h + 10;
        draw_bordered_rect(frame, Rect { x: pad, y: iy, width: inner_w, height: inspector_h - 6 }, CARD, BORDER);
        let sel = self
            .selected_span
            .and_then(|i| prof.spans.get(i))
            .or_else(|| prof.top_slow_spans.first());
        if let Some(s) = sel {
            let head = format!(
                "{} [{} / {}]  dur={}  offset=+{}  ok={}",
                s.name,
                s.kind,
                s.source,
                fmt_ms(s.dur_ms),
                fmt_ms(s.start_ms.saturating_sub(prof.start_ms)),
                s.ok
            );
            self.text.draw(frame, pad + 10, iy + 8, &head, 12.0, true, inner_w - 20, kind_color(&s.kind, s.ok));
            let cat_tok = format!(
                "category={}  tokens={}",
                s.category,
                s.tokens.as_ref().map(|t| format!("{} (in {} cache {} out {} rsn {})", fmt_k(t.total()), fmt_k(t.input), fmt_k(t.cached), fmt_k(t.output), fmt_k(t.reasoning))).unwrap_or_else(|| "-".into())
            );
            self.text.draw(frame, pad + 10, iy + 28, &cat_tok, 11.5, true, inner_w - 20, MUTED);
            let detail = if s.detail.is_empty() { "(click any bar above to inspect its detail/reasoning)" } else { &s.detail };
            // Wrap detail across 3 lines
            let chars_per_line = ((inner_w - 20) / 7).max(40) as usize;
            for (li, chunk) in wrap_lines(detail, chars_per_line, 3).iter().enumerate() {
                self.text.draw(frame, pad + 10, iy + 50 + (li as i32) * 18, chunk, 11.5, true, inner_w - 20, TEXT);
            }
        } else {
            self.text.draw(frame, pad + 10, iy + 14, "Click any span bar in the flamechart to inspect timing, tokens, and details.", 12.0, false, inner_w - 20, MUTED);
        }
    }

    fn render_models(&mut self, frame: &mut Frame, w: i32, h: i32) {
        let pad = 14;
        let inner_w = w - pad * 2;
        let mut y = 58 - self.scroll_y;
        self.text.draw(frame, pad, y, "MEASURED AI RUNTIMES & AUTH READINESS (NATIVE RUST PROBE)", 11.0, true, inner_w, MUTED);
        y += 22;
        for rt in self.runtimes.clone() {
            if y + 54 > 46 && y < h {
                draw_bordered_rect(frame, Rect { x: pad, y, width: inner_w, height: 50 }, PANEL, BORDER);
                let (st, col) = if rt.ready {
                    ("READY", GREEN)
                } else if rt.installed {
                    ("AUTH NEEDED", AMBER)
                } else {
                    ("MISSING", RED)
                };
                self.text.draw(frame, pad + 10, y + 7, &format!("{} ({})", rt.display_name, rt.id), 13.0, false, 280, TEXT);
                let pill = Rect { x: pad + inner_w - 104, y: y + 7, width: 94, height: 20 };
                draw_bordered_rect(frame, pill, BG, col);
                self.text.draw(frame, pill.x + 8, pill.y + 4, st, 10.5, true, pill.width - 12, col);
                let sub = format!(
                    "auth: {} | default: {} | models: {}",
                    rt.auth_detail,
                    if rt.default_model.is_empty() { "-" } else { &rt.default_model },
                    if rt.models.is_empty() { "-".into() } else { rt.models.join(", ") }
                );
                self.text.draw(frame, pad + 10, y + 28, &sub, 11.0, true, inner_w - 20, MUTED);
            }
            y += 58;
        }
    }
}

fn kind_color(kind: &str, ok: bool) -> [u8; 4] {
    if !ok {
        return RED;
    }
    match kind {
        "llm" => CYAN,
        "tool" | "subagent" => PURPLE,
        "wm" => GREEN,
        "app" => AMBER,
        "hook" | "proc" => INDIGO,
        _ => MUTED,
    }
}

fn fmt_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{:.1}m", ms as f64 / 60_000.0)
    }
}

fn fmt_k(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1000 {
        format!("{}k", n / 1000)
    } else {
        n.to_string()
    }
}

fn wrap_lines(s: &str, max_chars: usize, max_lines: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        let c = if ch == '\n' || ch == '\r' { ' ' } else { ch };
        cur.push(c);
        if cur.chars().count() >= max_chars {
            out.push(std::mem::take(&mut cur));
            if out.len() >= max_lines {
                break;
            }
        }
    }
    if !cur.is_empty() && out.len() < max_lines {
        out.push(cur);
    }
    out
}
