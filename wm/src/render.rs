use std::{
    fs::OpenOptions,
    io::{self, Write},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

use smithay::{
    reexports::wayland_server::protocol::{wl_buffer::WlBuffer, wl_shm},
    utils::{Buffer, Logical, Point, Size, Transform},
    wayland::shm::with_buffer_contents,
};

use crate::{layout::Rect, rpc::Actor};

pub(crate) const BACKGROUND: [u8; 4] = [0x11, 0x13, 0x18, 0xff];
const MAX_PIXELS: usize = 16 * 1024 * 1024;

pub(crate) fn valid_size(width: u32, height: u32) -> bool {
    width > 0 && height > 0 && u64::from(width) * u64::from(height) <= MAX_PIXELS as u64
}

/// RGB components are premultiplied, as supplied by wl_shm.
pub(crate) struct Pixels {
    rgba: Vec<u8>,
    size: Size<i32, Buffer>,
}

impl Pixels {
    pub(crate) fn copy_from(buffer: &WlBuffer) -> Option<Self> {
        with_buffer_contents(buffer, |pool, len, data| {
            let width = usize::try_from(data.width).ok()?;
            let height = usize::try_from(data.height).ok()?;
            if !valid_size(width as u32, height as u32) {
                return None;
            }
            let opaque = match data.format {
                wl_shm::Format::Argb8888 => false,
                wl_shm::Format::Xrgb8888 => true,
                _ => return None,
            };
            let offset = usize::try_from(data.offset).ok()?;
            let stride = usize::try_from(data.stride).ok()?;
            let row = width * 4;
            let end = offset
                .checked_add((height - 1).checked_mul(stride)?)?
                .checked_add(row)?;
            if stride < row || end > len {
                return None;
            }

            let mut rgba = vec![0; row * height];
            for (y, dest) in rgba.chunks_exact_mut(row).enumerate() {
                // Smithay guards the mapping for this callback. Copy from the shared
                // address without ever creating a Rust reference to client memory.
                unsafe {
                    std::ptr::copy_nonoverlapping(pool.add(offset + y * stride), dest.as_mut_ptr(), row);
                }
                for pixel in dest.chunks_exact_mut(4) {
                    native_to_rgba(pixel, opaque);
                }
            }
            Some(Self {
                rgba,
                size: (data.width, data.height).into(),
            })
        })
        .ok()
        .flatten()
    }

    /// Take the pixels inside `rect` (buffer pixels) from `buffer`, which holds the same image
    /// as this except there. Gives the part taken (`rect` within the image), or nothing, with
    /// nothing changed, when the buffer is another size or format, or cannot be read.
    pub(crate) fn update_from(&mut self, buffer: &WlBuffer, rect: Rect) -> Option<Rect> {
        with_buffer_contents(buffer, |pool, len, data| {
            if (data.width, data.height) != (self.size.w, self.size.h) {
                return None;
            }
            let opaque = match data.format {
                wl_shm::Format::Argb8888 => false,
                wl_shm::Format::Xrgb8888 => true,
                _ => return None,
            };
            let (width, height) = (data.width as usize, data.height as usize);
            let (Ok(offset), Ok(stride)) = (usize::try_from(data.offset), usize::try_from(data.stride)) else {
                return None;
            };
            let fits = (height - 1).checked_mul(stride).and_then(|rows| rows.checked_add(offset)?.checked_add(width * 4));
            if stride < width * 4 || fits.is_none_or(|end| end > len) {
                return None;
            }
            let x0 = rect.x.clamp(0, data.width) as usize;
            let y0 = rect.y.clamp(0, data.height) as usize;
            let x1 = rect.x.saturating_add(rect.width).clamp(x0 as i32, data.width) as usize;
            let y1 = rect.y.saturating_add(rect.height).clamp(y0 as i32, data.height) as usize;
            for y in y0..y1 {
                let dest = &mut self.rgba[(y * width + x0) * 4..(y * width + x1) * 4];
                // As in `copy_from`: copy out of the client's memory without a reference to it.
                unsafe {
                    std::ptr::copy_nonoverlapping(pool.add(offset + y * stride + x0 * 4), dest.as_mut_ptr(), dest.len());
                }
                for pixel in dest.chunks_exact_mut(4) {
                    native_to_rgba(pixel, opaque);
                }
            }
            Some(Rect { x: x0 as i32, y: y0 as i32, width: (x1 - x0) as i32, height: (y1 - y0) as i32 })
        })
        .ok()
        .flatten()
    }

    pub(crate) fn same_as(&self, other: &Self) -> bool {
        self.size == other.size && self.rgba == other.rgba
    }

    pub(crate) fn logical_size(&self, scale: i32, transform: Transform) -> Size<i32, Logical> {
        let size = transform.transform_size(self.size);
        (size.w / scale, size.h / scale).into()
    }
}

fn native_to_rgba(pixel: &mut [u8], opaque: bool) {
    let argb = u32::from_ne_bytes(pixel.try_into().unwrap());
    pixel.copy_from_slice(&[
        (argb >> 16) as u8,
        (argb >> 8) as u8,
        argb as u8,
        if opaque { 255 } else { (argb >> 24) as u8 },
    ]);
}

fn blend(dest: &mut [u8], src: &[u8]) {
    match src[3] {
        0 => {}
        255 => dest.copy_from_slice(src),
        alpha => {
            let inverse = 255 - u16::from(alpha);
            for (dest, src) in dest[..3].iter_mut().zip(src) {
                *dest = src.saturating_add(((u16::from(*dest) * inverse + 127) / 255) as u8);
            }
        }
    }
}

/// The border colour of the window with the keyboard: one for an agent, one for a person.
pub(crate) fn focus_color(actor: Option<Actor>) -> [u8; 4] {
    if actor == Some(Actor::Agent) {
        [0xa8, 0x55, 0xf7, 0xff]
    } else {
        [0x38, 0xbd, 0xf8, 0xff]
    }
}

pub(crate) struct Frame {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgba: Vec<u8>,
}

impl Frame {
    pub(crate) fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            rgba: BACKGROUND.repeat(width as usize * height as usize),
        }
    }

    pub(crate) fn filled(width: u32, height: u32, color: [u8; 4]) -> Self {
        Self { width, height, rgba: color.repeat(width as usize * height as usize) }
    }

    pub(crate) fn into_rgba(self) -> Vec<u8> {
        self.rgba
    }

    pub(crate) fn set_pixel(&mut self, x: i32, y: i32, color: [u8; 4]) {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let idx = (y as usize * self.width as usize + x as usize) * 4;
        blend(&mut self.rgba[idx..idx + 4], &color);
    }

    pub(crate) fn fill_rect(&mut self, rect: Rect, color: [u8; 4]) {
        let x0 = rect.x.max(0);
        let y0 = rect.y.max(0);
        let x1 = rect.x.saturating_add(rect.width).min(self.width as i32);
        let y1 = rect.y.saturating_add(rect.height).min(self.height as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for y in y0..y1 {
            let row = y as usize * self.width as usize;
            for x in x0..x1 {
                let idx = (row + x as usize) * 4;
                blend(&mut self.rgba[idx..idx + 4], &color);
            }
        }
    }

    pub(crate) fn blit_rgba_scaled(&mut self, src: &[u8], src_w: u32, src_h: u32, dst: Rect) {
        self.blit_rgba_clipped(src, src_w, src_h, dst, Rect::full((self.width, self.height)));
    }

    /// Like `blit_rgba_clipped`, but an image drawn smaller than it is has each pixel averaged
    /// from all the source pixels it covers. Picking one source pixel per output pixel drops
    /// most of the strokes of small text; averaging keeps it legible in the row overview.
    pub(crate) fn blit_rgba_smooth(&mut self, src: &[u8], src_w: u32, src_h: u32, dst: Rect, clip: Rect) {
        if dst.width >= src_w as i32 && dst.height >= src_h as i32 {
            return self.blit_rgba_clipped(src, src_w, src_h, dst, clip);
        }
        if src_w == 0 || src_h == 0 || dst.width <= 0 || dst.height <= 0 {
            return;
        }
        let x0 = dst.x.max(clip.x).max(0);
        let y0 = dst.y.max(clip.y).max(0);
        let x1 = dst.x.saturating_add(dst.width).min(clip.x.saturating_add(clip.width)).min(self.width as i32);
        let y1 = dst.y.saturating_add(dst.height).min(clip.y.saturating_add(clip.height)).min(self.height as i32);
        // The source pixels one output pixel covers along an axis: at least one.
        let span = |at: i32, out: i32, source: u32| {
            let from = (at as u64 * u64::from(source) / out as u64) as usize;
            let to = ((at as u64 + 1) * u64::from(source) / out as u64) as usize;
            from..to.max(from + 1).min(source as usize)
        };
        for y in y0..y1 {
            let rows = span(y - dst.y, dst.height, src_h);
            let dst_row = y as usize * self.width as usize;
            for x in x0..x1 {
                let columns = span(x - dst.x, dst.width, src_w);
                let mut sum = [0u32; 4];
                for sy in rows.clone() {
                    let row = sy * src_w as usize;
                    for sx in columns.clone() {
                        let si = (row + sx) * 4;
                        for (total, value) in sum.iter_mut().zip(&src[si..si + 4]) {
                            *total += u32::from(*value);
                        }
                    }
                }
                let count = (rows.len() * columns.len()) as u32;
                let pixel = sum.map(|total| (total / count) as u8);
                let di = (dst_row + x as usize) * 4;
                blend(&mut self.rgba[di..di + 4], &pixel);
            }
        }
    }

    pub(crate) fn blit_rgba_clipped(
        &mut self,
        src: &[u8],
        src_w: u32,
        src_h: u32,
        dst: Rect,
        clip: Rect,
    ) {
        if src_w == 0 || src_h == 0 || dst.width <= 0 || dst.height <= 0 {
            return;
        }
        let x0 = dst.x.max(clip.x).max(0);
        let y0 = dst.y.max(clip.y).max(0);
        let x1 = dst
            .x
            .saturating_add(dst.width)
            .min(clip.x.saturating_add(clip.width))
            .min(self.width as i32);
        let y1 = dst
            .y
            .saturating_add(dst.height)
            .min(clip.y.saturating_add(clip.height))
            .min(self.height as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let dw = f64::from(dst.width);
        let dh = f64::from(dst.height);
        let sw = f64::from(src_w);
        let sh = f64::from(src_h);
        for y in y0..y1 {
            let sy = (((f64::from(y - dst.y) + 0.5) * sh / dh).floor() as i64)
                .clamp(0, src_h as i64 - 1) as usize;
            let src_row = sy * src_w as usize;
            let dst_row = y as usize * self.width as usize;
            for x in x0..x1 {
                let sx = (((f64::from(x - dst.x) + 0.5) * sw / dw).floor() as i64)
                    .clamp(0, src_w as i64 - 1) as usize;
                let si = (src_row + sx) * 4;
                let di = (dst_row + x as usize) * 4;
                blend(&mut self.rgba[di..di + 4], &src[si..si + 4]);
            }
        }
    }

    pub(crate) fn draw(
        &mut self,
        pixels: &Pixels,
        origin: Point<i32, Logical>,
        scale: i32,
        transform: Transform,
        clip: Option<Rect>,
    ) {
        let size = pixels.logical_size(scale, transform);
        let clip = clip.unwrap_or_else(|| Rect::full((self.width, self.height)));
        let start_x = origin.x.max(clip.x).max(0);
        let start_y = origin.y.max(clip.y).max(0);
        let end_x = origin
            .x
            .saturating_add(size.w)
            .min(clip.x + clip.width)
            .min(self.width as i32);
        let end_y = origin
            .y
            .saturating_add(size.h)
            .min(clip.y + clip.height)
            .min(self.height as i32);
        if start_x >= end_x || start_y >= end_y {
            return;
        }

        let transformed = transform.transform_size(pixels.size);
        let area = (transformed.w - 1, transformed.h - 1).into();
        for y in start_y..end_y {
            let dest_row = y as usize * self.width as usize;
            for x in start_x..end_x {
                let position = (
                    (x - origin.x) * scale + scale / 2,
                    (y - origin.y) * scale + scale / 2,
                );
                let source: Point<i32, Buffer> = transform.transform_point_in(position.into(), &area);
                let src = (source.y as usize * pixels.size.w as usize + source.x as usize) * 4;
                let dest = (dest_row + x as usize) * 4;
                blend(&mut self.rgba[dest..dest + 4], &pixels.rgba[src..src + 4]);
            }
        }
    }

    pub(crate) fn focus_border(&mut self, rect: Option<Rect>, actor: Option<Actor>) {
        let Some(Rect { x, y, width, height }) = rect else {
            return;
        };
        let color = focus_color(actor);
        // A 2px border inside `rect`, drawn as four strips. The rect may lie partly or wholly
        // off-screen (windows scrolled out of view, a client-chosen position), so every strip
        // is clipped by `set_rect`.
        const T: i32 = 2;
        if width <= 2 * T || height <= 2 * T {
            self.set_rect(Rect { x, y, width, height }, color);
            return;
        }
        self.set_rect(Rect { x, y, width, height: T }, color);
        self.set_rect(Rect { x, y: y.saturating_add(height - T), width, height: T }, color);
        self.set_rect(Rect { x, y: y.saturating_add(T), width: T, height: height - 2 * T }, color);
        self.set_rect(Rect { x: x.saturating_add(width - T), y: y.saturating_add(T), width: T, height: height - 2 * T }, color);
    }

    /// Opaque fill clipped to the frame (like `fill_rect`, without blending).
    pub(crate) fn set_rect(&mut self, rect: Rect, color: [u8; 4]) {
        let x0 = rect.x.max(0);
        let y0 = rect.y.max(0);
        let x1 = rect.x.saturating_add(rect.width).min(self.width as i32);
        let y1 = rect.y.saturating_add(rect.height).min(self.height as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for y in y0..y1 {
            let row = y as usize * self.width as usize;
            for px in self.rgba[(row + x0 as usize) * 4..(row + x1 as usize) * 4].chunks_exact_mut(4) {
                px.copy_from_slice(&color);
            }
        }
    }

    pub(crate) fn png(&self) -> Result<Vec<u8>, png::EncodingError> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, self.width, self.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&self.rgba)?;
        writer.finish()?;
        Ok(bytes)
    }
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let (mut file, temp) = loop {
        let temp = parent.join(format!(
            ".agent-wm-{}-{}.tmp",
            std::process::id(),
            NEXT_FILE.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => break (file, temp),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let result = (|| {
        file.write_all(bytes)?;
        drop(file);
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_border_is_clipped_for_any_rect() {
        let mut f = Frame::new(64, 48);
        for r in [
            Rect { x: -50, y: 0, width: 80, height: 40 },
            Rect { x: 40, y: 30, width: 80, height: 80 },
            Rect { x: -500, y: -500, width: 10, height: 10 },
            Rect { x: 1000, y: 1000, width: 10, height: 10 },
            Rect { x: i32::MAX - 1, y: i32::MIN, width: i32::MAX, height: i32::MAX },
            Rect { x: 3, y: 3, width: 3, height: 3 },
        ] {
            f.focus_border(Some(r), None);
        }
        let mut g = Frame::new(20, 20);
        g.focus_border(Some(Rect { x: 2, y: 2, width: 10, height: 10 }), None);
        let px = |x: usize, y: usize| g.rgba[(y * 20 + x) * 4..(y * 20 + x) * 4 + 4].to_vec();
        let c = vec![0x38, 0xbd, 0xf8, 0xff];
        assert_eq!(px(2, 2), c); // top-left corner
        assert_eq!(px(11, 11), c); // bottom-right corner
        assert_eq!(px(3, 6), c); // left edge, 2nd column
        assert_ne!(px(6, 6), c); // interior untouched
        assert_ne!(px(12, 6), c); // just outside
    }

    #[test]
    fn argb_and_xrgb_blend_in_rgba_order() {
        let mut argb = 0x80802010u32.to_ne_bytes();
        native_to_rgba(&mut argb, false);
        assert_eq!(argb, [128, 32, 16, 128]);

        let mut xrgb = 0x00010203u32.to_ne_bytes();
        native_to_rgba(&mut xrgb, true);
        let mut dest = BACKGROUND;
        blend(&mut dest, &argb);
        assert_eq!(dest, [136, 41, 28, 255]);
        blend(&mut dest, &xrgb);
        assert_eq!(dest, [1, 2, 3, 255]);
    }

    #[test]
    fn png_round_trips_clipped_pixels() {
        let mut frame = Frame::new(2, 2);
        let pixels = Pixels {
            size: (2, 1).into(),
            rgba: vec![0, 0, 0, 0, 6, 5, 4, 255],
        };
        frame.draw(&pixels, (-1, 1).into(), 1, Transform::Normal, None);
        let png = frame.png().unwrap();
        let mut reader = png::Decoder::new(png.as_slice()).read_info().unwrap();
        let mut decoded = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut decoded).unwrap();
        assert_eq!((info.width, info.height), (2, 2));
        assert_eq!(&decoded[8..12], &[6, 5, 4, 255]);
        assert_eq!(&decoded[12..], &BACKGROUND);
    }

    #[test]
    fn buffer_transform_maps_the_logical_frame_to_source_pixels() {
        let mut frame = Frame::new(2, 1);
        let pixels = Pixels {
            size: (1, 2).into(),
            rgba: vec![255, 0, 0, 255, 0, 0, 255, 255],
        };
        frame.draw(&pixels, (0, 0).into(), 1, Transform::_90, None);
        assert_eq!(frame.rgba, pixels.rgba);
    }

    #[test]
    fn an_image_drawn_smaller_averages_the_pixels_it_covers() {
        // Black and white columns alternate: at half size every pixel covers one of each.
        let stripes: Vec<u8> = (0..4 * 2).flat_map(|i| if i % 2 == 0 { [0, 0, 0, 255] } else { [255, 255, 255, 255] }).collect();
        let mut frame = Frame::new(2, 1);
        frame.blit_rgba_smooth(&stripes, 4, 2, Rect { x: 0, y: 0, width: 2, height: 1 }, Rect::full((2, 1)));
        assert_eq!(frame.rgba, [127, 127, 127, 255, 127, 127, 127, 255]);
        // At its own size it is copied as it is.
        let mut same = Frame::new(4, 2);
        same.blit_rgba_smooth(&stripes, 4, 2, Rect::full((4, 2)), Rect::full((4, 2)));
        assert_eq!(same.rgba, stripes);
    }

    #[test]
    fn focus_border_is_two_pixels_inside_the_window() {
        let rect = Rect {
            x: 1,
            y: 1,
            width: 5,
            height: 5,
        };
        let mut frame = Frame::new(7, 7);
        for (actor, expected) in [
            (Actor::Human, [0x38, 0xbd, 0xf8, 255]),
            (Actor::Agent, [0xa8, 0x55, 0xf7, 255]),
        ] {
            frame.focus_border(Some(rect), Some(actor));
            let pixel = |x: usize, y: usize| &frame.rgba[(y * 7 + x) * 4..(y * 7 + x + 1) * 4];
            assert_eq!(pixel(0, 3), BACKGROUND);
            assert_eq!(pixel(1, 3), expected);
            assert_eq!(pixel(2, 3), expected);
            assert_eq!(pixel(3, 3), BACKGROUND);
        }
    }
}
