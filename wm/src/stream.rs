use std::{
    collections::HashMap,
    io::{self, Write},
    net::TcpStream,
    sync::Arc,
    time::Duration,
};

use crate::{
    layout::Rect,
    viewer::{Scene, Shared},
};

pub(crate) const MSG_SCENE_JSON: u8 = 1;
pub(crate) const MSG_SURFACE_RGBA: u8 = 2;
pub(crate) const MSG_HEARTBEAT: u8 = 3;
pub(crate) const MSG_SURFACE_PATCH: u8 = 4;

#[derive(Clone)]
pub(crate) struct SurfaceTexture {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rev: u64,
    pub(crate) rgba: Arc<[u8]>,
    /// When this differs from an earlier revision only inside some rectangles: that revision
    /// and the rectangles. A viewer holding that revision needs only those pixels.
    pub(crate) changed: Option<(u64, Arc<[Rect]>)>,
}

pub(crate) fn write_frame(stream: &mut impl Write, msg_type: u8, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame exceeds u32::MAX"))?;
    let mut header = [0u8; 8];
    header[0] = msg_type;
    header[4..8].copy_from_slice(&len.to_le_bytes());
    stream.write_all(&header)?;
    if !payload.is_empty() {
        stream.write_all(payload)?;
    }
    Ok(())
}

pub(crate) fn write_surface_frame(
    stream: &mut impl Write,
    window_id: u64,
    surface: &SurfaceTexture,
) -> io::Result<()> {
    let payload_len = 24usize
        .checked_add(surface.rgba.len())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "surface overflow"))?;
    let len = u32::try_from(payload_len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "surface exceeds u32::MAX"))?;
    let mut header = [0u8; 32];
    header[0] = MSG_SURFACE_RGBA;
    header[4..8].copy_from_slice(&len.to_le_bytes());
    header[8..16].copy_from_slice(&window_id.to_le_bytes());
    header[16..24].copy_from_slice(&surface.rev.to_le_bytes());
    header[24..28].copy_from_slice(&surface.width.to_le_bytes());
    header[28..32].copy_from_slice(&surface.height.to_le_bytes());
    stream.write_all(&header)?;
    stream.write_all(&surface.rgba)
}

/// The pixels of `surface` inside `rect`, for a viewer that holds the revision before it:
/// id, revision (u64 each), then x, y, width, height (u32 each), then the rows of RGBA.
pub(crate) fn write_patch_frame(
    stream: &mut impl Write,
    window_id: u64,
    surface: &SurfaceTexture,
    rect: Rect,
) -> io::Result<()> {
    let x0 = rect.x.clamp(0, surface.width as i32) as usize;
    let y0 = rect.y.clamp(0, surface.height as i32) as usize;
    let x1 = (rect.x + rect.width).clamp(x0 as i32, surface.width as i32) as usize;
    let y1 = (rect.y + rect.height).clamp(y0 as i32, surface.height as i32) as usize;
    let (width, height) = (x1 - x0, y1 - y0);
    let len = u32::try_from(32 + width * height * 4)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "patch exceeds u32::MAX"))?;
    let mut header = [0u8; 40];
    header[0] = MSG_SURFACE_PATCH;
    header[4..8].copy_from_slice(&len.to_le_bytes());
    header[8..16].copy_from_slice(&window_id.to_le_bytes());
    header[16..24].copy_from_slice(&surface.rev.to_le_bytes());
    for (at, value) in [(24, x0), (28, y0), (32, width), (36, height)] {
        header[at..at + 4].copy_from_slice(&(value as u32).to_le_bytes());
    }
    stream.write_all(&header)?;
    for y in y0..y1 {
        let row = (y * surface.width as usize + x0) * 4;
        stream.write_all(&surface.rgba[row..row + width * 4])?;
    }
    Ok(())
}

pub(crate) fn serve_stream(stream: &mut TcpStream, shared: &Shared) -> io::Result<()> {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(None);
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/x-agent-wm-stream\r\nCache-Control: no-store\r\nX-Accel-Buffering: no\r\nConnection: close\r\n\r\n",
    )?;
    stream.flush()?;

    let mut seen_revision: Option<u64> = None;
    let mut sent_revs: HashMap<u64, u64> = HashMap::new();

    loop {
        let (scene, dirty_surfaces): (Option<Scene>, Vec<(u64, SurfaceTexture)>) = {
            let guard = shared.snapshot.lock().unwrap();
            let (guard, _) = shared
                .changed
                .wait_timeout_while(guard, Duration::from_secs(5), |snap| {
                    seen_revision == Some(snap.revision)
                })
                .unwrap();
            if seen_revision == Some(guard.revision) {
                (None, Vec::new())
            } else {
                seen_revision = Some(guard.revision);
                let scene = guard.scene.clone();
                // Each texture goes out once, and again only when it changes.
                let dirty = guard
                    .layers
                    .textures()
                    .filter(|(id, texture)| sent_revs.get(id).copied() != Some(texture.rev))
                    .map(|(id, texture)| (id, texture.clone()))
                    .collect();
                (scene, dirty)
            }
        };

        if let Some(scene) = scene {
            for (win_id, tex) in dirty_surfaces {
                match &tex.changed {
                    Some((from, parts)) if sent_revs.get(&win_id) == Some(from) => {
                        for part in parts.iter() {
                            write_patch_frame(stream, win_id, &tex, *part)?;
                        }
                    }
                    _ => write_surface_frame(stream, win_id, &tex)?,
                }
                sent_revs.insert(win_id, tex.rev);
            }
            let used: std::collections::HashSet<&str> = scene.layers.iter().filter_map(|layer| layer.texture.as_deref()).collect();
            sent_revs.retain(|id, _| used.contains(id.to_string().as_str()));
            let json_bytes = serde_json::to_vec(&scene)?;
            write_frame(stream, MSG_SCENE_JSON, &json_bytes)?;
            stream.flush()?;
        } else {
            write_frame(stream, MSG_HEARTBEAT, &[])?;
            stream.flush()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_frame_carries_only_the_changed_rows() {
        let tex = SurfaceTexture {
            changed: None,
            width: 3,
            height: 2,
            rev: 9,
            rgba: Arc::from((0u8..24).collect::<Vec<_>>()),
        };
        let mut buf = Vec::new();
        write_patch_frame(&mut buf, 5, &tex, Rect { x: 1, y: 1, width: 5, height: 5 }).unwrap();
        assert_eq!(buf[0], MSG_SURFACE_PATCH);
        assert_eq!(u32::from_le_bytes(buf[4..8].try_into().unwrap()), 32 + 8);
        let field = |at: usize| u32::from_le_bytes(buf[at..at + 4].try_into().unwrap());
        assert_eq!([field(24), field(28), field(32), field(36)], [1, 1, 2, 1]);
        assert_eq!(&buf[40..], &(16u8..24).collect::<Vec<_>>()[..]);
    }

    #[test]
    fn surface_frame_encodes_little_endian_header_and_rgba() {
        let tex = SurfaceTexture {
            changed: None,
            width: 2,
            height: 1,
            rev: 7,
            rgba: Arc::from([1u8, 2, 3, 255, 4, 5, 6, 255]),
        };
        let mut buf = Vec::new();
        write_surface_frame(&mut buf, 42, &tex).unwrap();
        assert_eq!(buf.len(), 32 + 8);
        assert_eq!(buf[0], MSG_SURFACE_RGBA);
        assert_eq!(u32::from_le_bytes(buf[4..8].try_into().unwrap()), 32);
        assert_eq!(u64::from_le_bytes(buf[8..16].try_into().unwrap()), 42);
        assert_eq!(u64::from_le_bytes(buf[16..24].try_into().unwrap()), 7);
        assert_eq!(u32::from_le_bytes(buf[24..28].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(buf[28..32].try_into().unwrap()), 1);
        assert_eq!(&buf[32..], &[1, 2, 3, 255, 4, 5, 6, 255]);
    }
}
