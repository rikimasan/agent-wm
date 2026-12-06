//! What agent-wm sends down `/stream`: textures, patches to them, and the scene that places
//! them. See `wm/src/stream.rs` for the sending side.

use serde_json::Value;

pub(crate) const MSG_SCENE_JSON: u8 = 1;
pub(crate) const MSG_TEXTURE: u8 = 2;
pub(crate) const MSG_PATCH: u8 = 4;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Rect {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Content {
    Texture(u64),
    /// One premultiplied colour.
    Fill([f32; 4]),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Layer {
    pub(crate) content: Content,
    pub(crate) dst: Rect,
    pub(crate) clip: Rect,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Scene {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) layers: Vec<Layer>,
}

/// One thing agent-wm sent. A scene always comes after the textures it uses.
#[derive(Debug, PartialEq)]
pub(crate) enum Event {
    Texture { id: u64, width: u32, height: u32, rgba: Vec<u8> },
    /// The one rectangle of a texture that differs from what the viewer holds.
    Patch { id: u64, x: u32, y: u32, width: u32, height: u32, rgba: Vec<u8> },
    Scene(Scene),
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

/// The event in one stream frame, or nothing for a frame this viewer has no use for or that
/// is not what it says it is.
pub(crate) fn parse(kind: u8, payload: Vec<u8>) -> Option<Event> {
    match kind {
        MSG_TEXTURE if payload.len() >= 24 => {
            let (id, width, height) = (u64_at(&payload, 0), u32_at(&payload, 16), u32_at(&payload, 20));
            let rgba = payload[24..].to_vec();
            (width > 0 && height > 0 && rgba.len() == width as usize * height as usize * 4)
                .then_some(Event::Texture { id, width, height, rgba })
        }
        MSG_PATCH if payload.len() >= 32 => {
            let id = u64_at(&payload, 0);
            let [x, y, width, height] = [16, 20, 24, 28].map(|at| u32_at(&payload, at));
            let rgba = payload[32..].to_vec();
            (rgba.len() == width as usize * height as usize * 4).then_some(Event::Patch { id, x, y, width, height, rgba })
        }
        MSG_SCENE_JSON => parse_scene(&payload).map(Event::Scene),
        _ => None,
    }
}

fn parse_scene(payload: &[u8]) -> Option<Scene> {
    let json: Value = serde_json::from_slice(payload).ok()?;
    let width = u32::try_from(json["width"].as_u64()?).ok().filter(|w| *w > 0)?;
    let height = u32::try_from(json["height"].as_u64()?).ok().filter(|h| *h > 0)?;
    let rect = |value: &Value| {
        let n: Vec<i32> = value.as_array()?.iter().filter_map(|v| v.as_i64().and_then(|v| i32::try_from(v).ok())).collect();
        (n.len() == 4).then(|| Rect { x: n[0], y: n[1], width: n[2], height: n[3] })
    };
    let layers = json["layers"]
        .as_array()?
        .iter()
        .map(|layer| {
            let content = match (layer["texture"].as_str(), layer["color"].as_array()) {
                (Some(id), _) => Content::Texture(id.parse().ok()?),
                (None, Some(color)) if color.len() == 4 => {
                    let mut rgba = [0.0; 4];
                    for (channel, value) in rgba.iter_mut().zip(color) {
                        *channel = value.as_u64()? as f32 / 255.0;
                    }
                    Content::Fill(rgba)
                }
                _ => return None,
            };
            Some(Layer { content, dst: rect(&layer["dst"])?, clip: rect(&layer["clip"])? })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Scene { width, height, layers })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_texture_frame_must_hold_exactly_its_pixels() {
        let mut payload = Vec::new();
        payload.extend(7u64.to_le_bytes());
        payload.extend(3u64.to_le_bytes());
        payload.extend(2u32.to_le_bytes());
        payload.extend(1u32.to_le_bytes());
        payload.extend([1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(
            parse(MSG_TEXTURE, payload.clone()),
            Some(Event::Texture { id: 7, width: 2, height: 1, rgba: vec![1, 2, 3, 4, 5, 6, 7, 8] })
        );
        payload.pop();
        assert_eq!(parse(MSG_TEXTURE, payload), None);
    }

    #[test]
    fn a_patch_frame_says_where_its_pixels_go() {
        let mut payload = Vec::new();
        payload.extend(7u64.to_le_bytes());
        payload.extend(4u64.to_le_bytes());
        for n in [5u32, 6, 1, 1] {
            payload.extend(n.to_le_bytes());
        }
        payload.extend([9, 9, 9, 255]);
        assert_eq!(
            parse(MSG_PATCH, payload),
            Some(Event::Patch { id: 7, x: 5, y: 6, width: 1, height: 1, rgba: vec![9, 9, 9, 255] })
        );
    }

    #[test]
    fn a_scene_lists_textures_and_fills_in_order() {
        let json = br#"{"width":4,"height":2,"layers":[
            {"texture":"18446744073709551614","rev":"1","dst":[0,0,4,2],"clip":[0,0,4,2]},
            {"color":[255,0,0,255],"dst":[1,0,1,2],"clip":[0,0,4,2]}]}"#;
        let Some(Event::Scene(scene)) = parse(MSG_SCENE_JSON, json.to_vec()) else { panic!("no scene") };
        assert_eq!((scene.width, scene.height, scene.layers.len()), (4, 2, 2));
        assert_eq!(scene.layers[0].content, Content::Texture(u64::MAX - 1));
        assert_eq!(scene.layers[1].content, Content::Fill([1.0, 0.0, 0.0, 1.0]));
        assert_eq!(scene.layers[1].dst, Rect { x: 1, y: 0, width: 1, height: 2 });
    }
}
