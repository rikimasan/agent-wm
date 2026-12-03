use std::{collections::HashMap, fs, sync::OnceLock};

use fontdue::{Font, FontSettings};

use crate::{layout::Rect, render::Frame};

struct FontPair {
    sans: Option<Font>,
    sans_bold: Option<Font>,
    mono: Option<Font>,
}

static FONTS: OnceLock<FontPair> = OnceLock::new();

fn load_font(candidates: &[&str]) -> Option<Font> {
    for p in candidates {
        if let Ok(bytes) = fs::read(p) {
            if let Ok(font) = Font::from_bytes(bytes, FontSettings::default()) {
                return Some(font);
            }
        }
    }
    None
}

fn fonts() -> &'static FontPair {
    FONTS.get_or_init(|| FontPair {
        sans: load_font(&[
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
        ]),
        sans_bold: load_font(&[
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
        ]),
        mono: load_font(&[
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/System/Library/Fonts/Menlo.ttc",
        ]),
    })
}

pub(crate) struct TextCache {
    glyphs: HashMap<(u8, u32, char), (fontdue::Metrics, Vec<u8>)>,
}

impl Default for TextCache {
    fn default() -> Self {
        Self {
            glyphs: HashMap::new(),
        }
    }
}

impl TextCache {
    fn pick_font(style: u8) -> Option<&'static Font> {
        let pair = fonts();
        match style {
            1 => pair.mono.as_ref().or(pair.sans.as_ref()),
            2 => pair.sans_bold.as_ref().or(pair.sans.as_ref()),
            _ => pair.sans.as_ref().or(pair.mono.as_ref()),
        }
    }

    pub(crate) fn draw(
        &mut self,
        frame: &mut Frame,
        x: i32,
        y: i32,
        text: &str,
        size: f32,
        mono: bool,
        max_w: i32,
        color: [u8; 4],
    ) {
        self.draw_styled(frame, x, y, text, size, if mono { 1 } else { 0 }, max_w, color);
    }

    pub(crate) fn draw_bold(
        &mut self,
        frame: &mut Frame,
        x: i32,
        y: i32,
        text: &str,
        size: f32,
        max_w: i32,
        color: [u8; 4],
    ) {
        self.draw_styled(frame, x, y, text, size, 2, max_w, color);
    }

    fn draw_styled(
        &mut self,
        frame: &mut Frame,
        x: i32,
        y: i32,
        text: &str,
        size: f32,
        style: u8,
        max_w: i32,
        color: [u8; 4],
    ) {
        if max_w <= 4 || text.is_empty() {
            return;
        }
        let Some(font) = Self::pick_font(style) else {
            return;
        };
        let size_key = (size * 10.0).round() as u32;
        let baseline = y + (size * 0.82).round() as i32;
        let mut pen_x = x as f32;
        let limit_x = (x + max_w) as f32;

        for ch in text.chars() {
            let (metrics, bitmap) = self
                .glyphs
                .entry((style, size_key, ch))
                .or_insert_with(|| font.rasterize(ch, size));
            if pen_x + metrics.advance_width > limit_x {
                break;
            }
            let gx = pen_x.round() as i32 + metrics.xmin;
            let gy = baseline - metrics.height as i32 - metrics.ymin;
            for row in 0..metrics.height {
                let py = gy + row as i32;
                if py < 0 || py >= frame.height as i32 {
                    continue;
                }
                for col in 0..metrics.width {
                    let cov = bitmap[row * metrics.width + col];
                    if cov == 0 {
                        continue;
                    }
                    let px = gx + col as i32;
                    if px < 0 || px >= frame.width as i32 {
                        continue;
                    }
                    let alpha = ((u16::from(cov) * u16::from(color[3]) + 127) / 255) as u8;
                    let pre = [
                        ((u16::from(color[0]) * u16::from(alpha) + 127) / 255) as u8,
                        ((u16::from(color[1]) * u16::from(alpha) + 127) / 255) as u8,
                        ((u16::from(color[2]) * u16::from(alpha) + 127) / 255) as u8,
                        alpha,
                    ];
                    frame.set_pixel(px, py, pre);
                }
            }
            pen_x += metrics.advance_width;
        }
    }

    pub(crate) fn measure(&self, text: &str, size: f32, mono: bool) -> i32 {
        self.measure_styled(text, size, if mono { 1 } else { 0 })
    }

    pub(crate) fn measure_bold(&self, text: &str, size: f32) -> i32 {
        self.measure_styled(text, size, 2)
    }

    fn measure_styled(&self, text: &str, size: f32, style: u8) -> i32 {
        let Some(font) = Self::pick_font(style) else {
            return (text.len() as f32 * size * 0.6) as i32;
        };
        text.chars()
            .map(|c| font.metrics(c, size).advance_width)
            .sum::<f32>()
            .ceil() as i32
    }
}

pub(crate) fn draw_bordered_rect(
    frame: &mut Frame,
    rect: Rect,
    fill: [u8; 4],
    border: [u8; 4],
) {
    draw_rounded_card(frame, rect, 4, fill, border);
}

/// Fill an antialiased rounded rectangle (premultiplied-alpha safe).
pub(crate) fn fill_rounded_rect(frame: &mut Frame, rect: Rect, radius: i32, color: [u8; 4]) {
    if rect.width <= 0 || rect.height <= 0 || color[3] == 0 {
        return;
    }
    let r = radius.clamp(0, (rect.width / 2).min(rect.height / 2));
    if r == 0 {
        frame.fill_rect(rect, premul(color));
        return;
    }
    let rf = r as f32;
    let x0 = rect.x.max(0);
    let y0 = rect.y.max(0);
    let x1 = (rect.x + rect.width).min(frame.width as i32);
    let y1 = (rect.y + rect.height).min(frame.height as i32);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let solid = premul(color);
    let inner_left = rect.x + r;
    let inner_right = rect.x + rect.width - r;
    let inner_top = rect.y + r;
    let inner_bot = rect.y + rect.height - r;

    // Fast path for middle band
    if inner_top < inner_bot {
        let mt = inner_top.max(y0);
        let mb = inner_bot.min(y1);
        if mt < mb {
            frame.fill_rect(
                Rect {
                    x: x0,
                    y: mt,
                    width: x1 - x0,
                    height: mb - mt,
                },
                solid,
            );
        }
    }

    for py in y0..y1 {
        if py >= inner_top && py < inner_bot {
            continue;
        }
        let cy = if py < inner_top {
            inner_top as f32 - 0.5
        } else {
            inner_bot as f32 - 0.5
        };
        let dy = (py as f32 + 0.5) - cy;
        // Fast span for horizontal interior
        if inner_left < inner_right {
            let ml = inner_left.max(x0);
            let mr = inner_right.min(x1);
            if ml < mr {
                frame.fill_rect(
                    Rect {
                        x: ml,
                        y: py,
                        width: mr - ml,
                        height: 1,
                    },
                    solid,
                );
            }
        }
        // Left & right rounded corners
        for px in (x0..inner_left.min(x1)).chain(inner_right.max(x0)..x1) {
            let cx = if px < inner_left {
                inner_left as f32 - 0.5
            } else {
                inner_right as f32 - 0.5
            };
            let dx = (px as f32 + 0.5) - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (rf + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.01 {
                let a = ((cov * f32::from(color[3])).round() as u8).min(color[3]);
                let c = premul([color[0], color[1], color[2], a]);
                frame.set_pixel(px, py, c);
            }
        }
    }
}

pub(crate) fn draw_rounded_card(
    frame: &mut Frame,
    rect: Rect,
    radius: i32,
    fill: [u8; 4],
    border: [u8; 4],
) {
    fill_rounded_rect(frame, rect, radius, border);
    if rect.width > 2 && rect.height > 2 {
        fill_rounded_rect(
            frame,
            Rect {
                x: rect.x + 1,
                y: rect.y + 1,
                width: rect.width - 2,
                height: rect.height - 2,
            },
            (radius - 1).max(0),
            fill,
        );
    }
}

pub(crate) fn dim_rect(frame: &mut Frame, rect: Rect, alpha: u8) {
    let pre = [0, 0, 0, alpha];
    let x0 = rect.x.max(0);
    let y0 = rect.y.max(0);
    let x1 = (rect.x + rect.width).min(frame.width as i32);
    let y1 = (rect.y + rect.height).min(frame.height as i32);
    for py in y0..y1 {
        for px in x0..x1 {
            frame.set_pixel(px, py, pre);
        }
    }
}

fn premul(c: [u8; 4]) -> [u8; 4] {
    if c[3] == 255 {
        return c;
    }
    let a = u16::from(c[3]);
    [
        ((u16::from(c[0]) * a + 127) / 255) as u8,
        ((u16::from(c[1]) * a + 127) / 255) as u8,
        ((u16::from(c[2]) * a + 127) / 255) as u8,
        c[3],
    ]
}
