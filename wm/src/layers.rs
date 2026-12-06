//! What is on screen, as a list of layers from back to front. The compositor describes the
//! screen this way and leaves composing it to whoever shows it: a viewer with a GPU places the
//! layers itself, and `compose` does the same on the CPU for screenshots. Every pixel's content
//! comes from here; a consumer only places it.

use crate::{layout::Rect, render::Frame, stream::SurfaceTexture};

/// Texture ids for the desktop's own layers. Windows use their window id.
pub(crate) const BASE_TEXTURE: u64 = u64::MAX - 1;
pub(crate) const MENU_TEXTURE: u64 = u64::MAX - 2;
/// The markers at a row's edges count down from here, two per row on screen.
pub(crate) const MARKER_TEXTURES: u64 = u64::MAX - 64;
/// Menus and tooltips of apps count up from here.
pub(crate) const POPUP_TEXTURES: u64 = 1 << 40;

#[derive(Clone)]
pub(crate) enum Content {
    /// An image with premultiplied alpha, drawn to fill `dst` (smaller, in the overview).
    Texture { id: u64, texture: SurfaceTexture },
    /// One premultiplied colour.
    Fill([u8; 4]),
}

#[derive(Clone)]
pub(crate) struct Layer {
    pub(crate) content: Content,
    /// Where it goes on screen.
    pub(crate) dst: Rect,
    /// Nothing is drawn outside this.
    pub(crate) clip: Rect,
}

#[derive(Clone, Default)]
pub(crate) struct LayerList {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) layers: Vec<Layer>,
}

impl LayerList {
    pub(crate) fn new(size: (u32, u32)) -> Self {
        Self { width: size.0, height: size.1, layers: Vec::new() }
    }

    fn screen(&self) -> Rect {
        Rect::full((self.width, self.height))
    }

    pub(crate) fn texture(&mut self, id: u64, texture: &SurfaceTexture, dst: Rect, clip: Option<Rect>) {
        let clip = clip.unwrap_or(self.screen());
        self.layers.push(Layer { content: Content::Texture { id, texture: texture.clone() }, dst, clip });
    }

    pub(crate) fn fill(&mut self, color: [u8; 4], dst: Rect) {
        let clip = self.screen();
        self.layers.push(Layer { content: Content::Fill(color), dst, clip });
    }

    /// A border `thickness` wide just inside `rect`, as four strips.
    pub(crate) fn border(&mut self, color: [u8; 4], rect: Rect, thickness: i32) {
        let Rect { x, y, width, height } = rect;
        let t = thickness;
        if width <= 2 * t || height <= 2 * t {
            return self.fill(color, rect);
        }
        self.fill(color, Rect { x, y, width, height: t });
        self.fill(color, Rect { x, y: y + height - t, width, height: t });
        self.fill(color, Rect { x, y: y + t, width: t, height: height - 2 * t });
        self.fill(color, Rect { x: x + width - t, y: y + t, width: t, height: height - 2 * t });
    }

    /// The screen as one image, composed on the CPU.
    pub(crate) fn compose(&self) -> Frame {
        let mut frame = Frame::new(self.width, self.height);
        for layer in &self.layers {
            match &layer.content {
                Content::Texture { texture, .. } => {
                    frame.blit_rgba_smooth(&texture.rgba, texture.width, texture.height, layer.dst, layer.clip);
                }
                Content::Fill(color) => {
                    if let Some(rect) = intersect(layer.dst, layer.clip) {
                        frame.fill_rect(rect, *color);
                    }
                }
            }
        }
        frame
    }

    /// Every texture the list uses, once each.
    pub(crate) fn textures(&self) -> impl Iterator<Item = (u64, &SurfaceTexture)> {
        let mut seen = std::collections::HashSet::new();
        self.layers.iter().filter_map(move |layer| match &layer.content {
            Content::Texture { id, texture } if seen.insert(*id) => Some((*id, texture)),
            _ => None,
        })
    }
}

fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right = (a.x + a.width).min(b.x + b.width);
    let bottom = (a.y + a.height).min(b.y + b.height);
    (right > x && bottom > y).then_some(Rect { x, y, width: right - x, height: bottom - y })
}

/// Something painted over whatever is beneath it (rounded corners, text, a dimmed screen), as
/// premultiplied pixels with the transparency it really has. The painters only know how to
/// draw onto an opaque frame, so it is painted twice, on black and on white: what differs
/// between the two is what shows through.
pub(crate) fn overlay_rgba(width: u32, height: u32, mut paint: impl FnMut(&mut Frame)) -> Vec<u8> {
    let mut on_black = Frame::filled(width, height, [0, 0, 0, 255]);
    let mut on_white = Frame::filled(width, height, [255, 255, 255, 255]);
    paint(&mut on_black);
    paint(&mut on_white);
    let mut rgba = on_black.rgba;
    for (pixel, white) in rgba.chunks_exact_mut(4).zip(on_white.rgba.chunks_exact(4)) {
        // Each channel shows through by the same amount; take the middle one against rounding.
        let mut through = [white[0] - pixel[0].min(white[0]), white[1] - pixel[1].min(white[1]), white[2] - pixel[2].min(white[2])];
        through.sort_unstable();
        pixel[3] = 255 - through[1];
    }
    rgba
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn texture(width: u32, height: u32, pixel: [u8; 4]) -> SurfaceTexture {
        SurfaceTexture { changed: None, width, height, rev: 1, rgba: Arc::from(pixel.repeat((width * height) as usize)) }
    }

    fn pixel(frame: &Frame, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * frame.width + x) * 4) as usize;
        frame.rgba[i..i + 4].try_into().unwrap()
    }

    #[test]
    fn later_layers_cover_earlier_ones_inside_their_clip() {
        let mut list = LayerList::new((8, 4));
        list.fill([10, 10, 10, 255], Rect { x: 0, y: 0, width: 8, height: 4 });
        list.texture(1, &texture(4, 4, [200, 0, 0, 255]), Rect { x: 2, y: 0, width: 4, height: 4 }, Some(Rect { x: 0, y: 0, width: 4, height: 4 }));
        let frame = list.compose();
        assert_eq!(pixel(&frame, 1, 1), [10, 10, 10, 255]);
        assert_eq!(pixel(&frame, 3, 1), [200, 0, 0, 255]);
        // Inside the texture's place, outside its clip.
        assert_eq!(pixel(&frame, 5, 1), [10, 10, 10, 255]);
    }

    #[test]
    fn an_overlay_keeps_the_transparency_it_was_painted_with() {
        let rgba = overlay_rgba(3, 1, |frame| {
            frame.fill_rect(Rect { x: 0, y: 0, width: 1, height: 1 }, [40, 80, 120, 255]);
            // Half-transparent, premultiplied.
            frame.fill_rect(Rect { x: 1, y: 0, width: 1, height: 1 }, [60, 0, 0, 128]);
        });
        assert_eq!(&rgba[0..4], &[40, 80, 120, 255]);
        assert_eq!(&rgba[4..8], &[60, 0, 0, 128]);
        assert_eq!(&rgba[8..12], &[0, 0, 0, 0]);
    }

    #[test]
    fn composing_an_overlay_matches_painting_it_directly() {
        let paint = |frame: &mut Frame| frame.fill_rect(Rect { x: 0, y: 0, width: 2, height: 2 }, [60, 20, 0, 128]);
        let mut direct = Frame::filled(2, 2, [90, 90, 90, 255]);
        paint(&mut direct);
        let mut list = LayerList::new((2, 2));
        list.fill([90, 90, 90, 255], Rect { x: 0, y: 0, width: 2, height: 2 });
        let overlay = SurfaceTexture { changed: None, width: 2, height: 2, rev: 1, rgba: Arc::from(overlay_rgba(2, 2, paint)) };
        list.texture(2, &overlay, Rect { x: 0, y: 0, width: 2, height: 2 }, None);
        assert_eq!(list.compose().rgba, direct.rgba);
    }
}
