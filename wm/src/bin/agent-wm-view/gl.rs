//! Composes the screen agent-wm describes, with OpenGL. agent-wm sends the layers (textures
//! and plain colours, each with a place and a clip); this only places them. It draws nothing
//! of its own, so what a person sees here is what an agent sees in a screenshot.

use std::{collections::HashMap, ffi::c_void};

use glow::HasContext;
use khronos_egl as egl;

use crate::scene::{Content, Event, Scene};

type Egl = egl::DynamicInstance<egl::EGL1_5>;

const PLATFORM_WAYLAND: egl::Enum = 0x31D8;
const PLATFORM_SURFACELESS: egl::Enum = 0x31DD;
/// agent-wm's own background, beneath every layer (`render::BACKGROUND`).
const BACKGROUND: [f32; 3] = [0x11 as f32 / 255.0, 0x13 as f32 / 255.0, 0x18 as f32 / 255.0];

/// An OpenGL context: on a Wayland window, or on nothing at all for a snapshot.
pub(crate) struct Context {
    egl: Egl,
    display: egl::Display,
    context: egl::Context,
    window: Option<(wayland_egl::WlEglSurface, egl::Surface)>,
}

impl Context {
    fn open(platform: egl::Enum, native_display: *mut c_void, surface_bit: egl::Int) -> Result<(Self, egl::Config), String> {
        let lib = unsafe { Egl::load_required() }.map_err(|e| format!("loading libEGL (1.5 or newer): {e}"))?;
        let display = unsafe { lib.get_platform_display(platform, native_display, &[egl::ATTRIB_NONE]) }
            .map_err(|e| format!("no EGL display: {e}"))?;
        lib.initialize(display).map_err(|e| format!("EGL would not start: {e}"))?;
        lib.bind_api(egl::OPENGL_ES_API).map_err(|e| format!("no OpenGL ES: {e}"))?;
        #[rustfmt::skip]
        let wanted = [
            egl::RED_SIZE, 8, egl::GREEN_SIZE, 8, egl::BLUE_SIZE, 8, egl::ALPHA_SIZE, 8,
            egl::RENDERABLE_TYPE, egl::OPENGL_ES3_BIT, egl::SURFACE_TYPE, surface_bit, egl::NONE,
        ];
        let config = lib
            .choose_first_config(display, &wanted)
            .map_err(|e| format!("choosing an EGL config: {e}"))?
            .ok_or("no EGL config with 8-bit RGBA and OpenGL ES 3")?;
        let context = lib
            .create_context(display, config, None, &[egl::CONTEXT_MAJOR_VERSION, 3, egl::NONE])
            .map_err(|e| format!("no OpenGL ES 3 context: {e}"))?;
        Ok((Self { egl: lib, display, context, window: None }, config))
    }

    /// A context that draws to no window: enough to compose a scene and read it back.
    pub(crate) fn offscreen() -> Result<Self, String> {
        let (this, _) = Self::open(PLATFORM_SURFACELESS, std::ptr::null_mut(), egl::PBUFFER_BIT)?;
        this.egl
            .make_current(this.display, None, None, Some(this.context))
            .map_err(|e| format!("EGL context without a surface: {e}"))?;
        Ok(this)
    }

    /// A context that draws to `surface`, a Wayland surface of `width` by `height` pixels.
    pub(crate) fn on_window(
        wl_display: *mut c_void,
        surface: &wayland_client::protocol::wl_surface::WlSurface,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        use wayland_client::Proxy;
        let (mut this, config) = Self::open(PLATFORM_WAYLAND, wl_display, egl::WINDOW_BIT)?;
        let window = wayland_egl::WlEglSurface::new(surface.id(), width.max(1) as i32, height.max(1) as i32)
            .map_err(|e| format!("no EGL window: {e}"))?;
        let target = unsafe { this.egl.create_platform_window_surface(this.display, config, window.ptr() as *mut c_void, &[egl::ATTRIB_NONE]) }
            .map_err(|e| format!("no EGL surface on the window: {e}"))?;
        this.egl
            .make_current(this.display, Some(target), Some(target), Some(this.context))
            .map_err(|e| format!("EGL context on the window: {e}"))?;
        // The viewer draws when agent-wm sends something, not on the display's clock.
        let _ = this.egl.swap_interval(this.display, 0);
        this.window = Some((window, target));
        Ok(this)
    }

    pub(crate) fn gl(&self) -> glow::Context {
        unsafe {
            glow::Context::from_loader_function(|name| self.egl.get_proc_address(name).map_or(std::ptr::null(), |f| f as *const c_void))
        }
    }

    pub(crate) fn resize(&self, width: u32, height: u32) {
        if let Some((window, _)) = &self.window {
            window.resize(width.max(1) as i32, height.max(1) as i32, 0, 0);
        }
    }

    pub(crate) fn present(&self) -> Result<(), String> {
        match &self.window {
            Some((_, target)) => self.egl.swap_buffers(self.display, *target).map_err(|e| format!("showing the frame: {e}")),
            None => Ok(()),
        }
    }
}

const VERTEX: &str = r#"#version 300 es
uniform vec4 u_rect;
uniform vec2 u_screen;
// 1 draws the screen's top row into row 0 of the target, -1 at the top of a window.
uniform float u_up;
out vec2 v_pixel;
out vec2 v_unit;
void main() {
    vec2 unit = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
    v_pixel = u_rect.xy + unit * u_rect.zw;
    v_unit = unit;
    gl_Position = vec4(v_pixel.x / u_screen.x * 2.0 - 1.0, (v_pixel.y / u_screen.y * 2.0 - 1.0) * u_up, 0.0, 1.0);
}
"#;

/// An image placed as agent-wm places it (`Frame::blit_rgba_smooth`): at its own size or
/// larger, each pixel takes the one texel under its centre; smaller, the average of every
/// texel it covers.
const TEXTURE_FRAGMENT: &str = r#"#version 300 es
precision highp float;
precision highp int;
uniform sampler2D u_image;
uniform vec4 u_rect;
in vec2 v_pixel;
out vec4 color;
void main() {
    ivec2 size = textureSize(u_image, 0);
    ivec2 shown = ivec2(u_rect.zw);
    ivec2 at = clamp(ivec2(floor(v_pixel - u_rect.xy)), ivec2(0), shown - 1);
    if (shown.x >= size.x && shown.y >= size.y) {
        color = texelFetch(u_image, min(ivec2((vec2(at) + 0.5) * vec2(size) / vec2(shown)), size - 1), 0);
        return;
    }
    ivec2 from = at * size / shown;
    ivec2 to = min(max((at + 1) * size / shown, from + 1), size);
    ivec4 sum = ivec4(0);
    for (int y = from.y; y < to.y; y++) {
        for (int x = from.x; x < to.x; x++) {
            sum += ivec4(round(texelFetch(u_image, ivec2(x, y), 0) * 255.0));
        }
    }
    color = vec4(sum / ((to.x - from.x) * (to.y - from.y))) / 255.0;
}
"#;

const FILL_FRAGMENT: &str = r#"#version 300 es
precision highp float;
uniform vec4 u_color;
out vec4 color;
void main() {
    color = u_color;
}
"#;

/// The composed screen stretched over the window.
const PRESENT_FRAGMENT: &str = r#"#version 300 es
precision highp float;
uniform sampler2D u_image;
in vec2 v_unit;
out vec4 color;
void main() {
    color = texture(u_image, v_unit);
}
"#;

struct Program {
    id: glow::Program,
    rect: Option<glow::UniformLocation>,
    screen: Option<glow::UniformLocation>,
    up: Option<glow::UniformLocation>,
    color: Option<glow::UniformLocation>,
}

impl Program {
    unsafe fn new(gl: &glow::Context, fragment: &str) -> Result<Self, String> {
        let id = gl.create_program()?;
        for (kind, source) in [(glow::VERTEX_SHADER, VERTEX), (glow::FRAGMENT_SHADER, fragment)] {
            let shader = gl.create_shader(kind)?;
            gl.shader_source(shader, source);
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                return Err(format!("shader: {}", gl.get_shader_info_log(shader)));
            }
            gl.attach_shader(id, shader);
            gl.delete_shader(shader);
        }
        gl.link_program(id);
        if !gl.get_program_link_status(id) {
            return Err(format!("shader program: {}", gl.get_program_info_log(id)));
        }
        let at = |name| gl.get_uniform_location(id, name);
        Ok(Self { id, rect: at("u_rect"), screen: at("u_screen"), up: at("u_up"), color: at("u_color") })
    }

    /// Use this program for a quad at `rect` on a target of `screen` pixels.
    unsafe fn place(&self, gl: &glow::Context, rect: [f32; 4], screen: (u32, u32), up: f32) {
        gl.use_program(Some(self.id));
        gl.uniform_4_f32(self.rect.as_ref(), rect[0], rect[1], rect[2], rect[3]);
        gl.uniform_2_f32(self.screen.as_ref(), screen.0 as f32, screen.1 as f32);
        gl.uniform_1_f32(self.up.as_ref(), up);
    }
}

struct Texture {
    id: glow::Texture,
    width: u32,
    height: u32,
}

pub(crate) struct Renderer {
    gl: glow::Context,
    texture: Program,
    fill: Program,
    present: Program,
    textures: HashMap<u64, Texture>,
    /// The composed screen, at agent-wm's own size: the image and the framebuffer that draws to it.
    screen: Option<(Texture, glow::Framebuffer)>,
    scene: Option<Scene>,
}

impl Renderer {
    pub(crate) fn new(gl: glow::Context) -> Result<Self, String> {
        unsafe {
            let vertices = gl.create_vertex_array()?;
            gl.bind_vertex_array(Some(vertices));
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            gl.pixel_store_i32(glow::PACK_ALIGNMENT, 1);
            // Layers carry premultiplied alpha.
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            Ok(Self {
                texture: Program::new(&gl, TEXTURE_FRAGMENT)?,
                fill: Program::new(&gl, FILL_FRAGMENT)?,
                present: Program::new(&gl, PRESENT_FRAGMENT)?,
                gl,
                textures: HashMap::new(),
                screen: None,
                scene: None,
            })
        }
    }

    pub(crate) fn scene_size(&self) -> Option<(u32, u32)> {
        self.scene.as_ref().map(|scene| (scene.width, scene.height))
    }

    unsafe fn new_texture(&self, width: u32, height: u32, rgba: Option<&[u8]>, filter: u32) -> Result<Texture, String> {
        let gl = &self.gl;
        let id = gl.create_texture()?;
        gl.bind_texture(glow::TEXTURE_2D, Some(id));
        for (name, value) in [
            (glow::TEXTURE_MIN_FILTER, filter),
            (glow::TEXTURE_MAG_FILTER, filter),
            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, name, value as i32);
        }
        gl.tex_image_2d(glow::TEXTURE_2D, 0, glow::RGBA8 as i32, width as i32, height as i32, 0, glow::RGBA, glow::UNSIGNED_BYTE, rgba);
        Ok(Texture { id, width, height })
    }

    /// Take in one thing agent-wm sent. True when it was a scene, so there is something new to show.
    pub(crate) fn take(&mut self, event: Event) -> Result<bool, String> {
        unsafe {
            match event {
                Event::Texture { id, width, height, rgba } => {
                    let texture = self.new_texture(width, height, Some(&rgba), glow::NEAREST)?;
                    if let Some(old) = self.textures.insert(id, texture) {
                        self.gl.delete_texture(old.id);
                    }
                    Ok(false)
                }
                Event::Patch { id, x, y, width, height, rgba } => {
                    if let Some(texture) = self.textures.get(&id).filter(|t| x + width <= t.width && y + height <= t.height) {
                        if width > 0 && height > 0 {
                            self.gl.bind_texture(glow::TEXTURE_2D, Some(texture.id));
                            self.gl.tex_sub_image_2d(
                                glow::TEXTURE_2D, 0, x as i32, y as i32, width as i32, height as i32,
                                glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(&rgba),
                            );
                        }
                    }
                    Ok(false)
                }
                Event::Scene(scene) => {
                    // Textures the scene no longer uses are let go.
                    let used = |id: &u64| scene.layers.iter().any(|layer| layer.content == Content::Texture(*id));
                    let gone: Vec<u64> = self.textures.keys().copied().filter(|id| !used(id)).collect();
                    for id in gone {
                        if let Some(texture) = self.textures.remove(&id) {
                            self.gl.delete_texture(texture.id);
                        }
                    }
                    self.scene = Some(scene);
                    Ok(true)
                }
            }
        }
    }

    /// Compose the scene at agent-wm's own size. Row 0 of the result is the top of the screen.
    unsafe fn compose(&mut self) -> Result<Option<(u32, u32)>, String> {
        let Some((width, height)) = self.scene_size() else { return Ok(None) };
        if self.screen.as_ref().is_none_or(|(image, _)| (image.width, image.height) != (width, height)) {
            if let Some((image, framebuffer)) = self.screen.take() {
                self.gl.delete_texture(image.id);
                self.gl.delete_framebuffer(framebuffer);
            }
            let image = self.new_texture(width, height, None, glow::LINEAR)?;
            let framebuffer = self.gl.create_framebuffer()?;
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
            self.gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(image.id), 0);
            if self.gl.check_framebuffer_status(glow::FRAMEBUFFER) != glow::FRAMEBUFFER_COMPLETE {
                return Err("the screen's framebuffer is incomplete".into());
            }
            self.screen = Some((image, framebuffer));
        }
        let gl = &self.gl;
        let scene = self.scene.as_ref().unwrap();
        gl.bind_framebuffer(glow::FRAMEBUFFER, self.screen.as_ref().map(|(_, framebuffer)| *framebuffer));
        gl.viewport(0, 0, width as i32, height as i32);
        gl.disable(glow::SCISSOR_TEST);
        gl.clear_color(BACKGROUND[0], BACKGROUND[1], BACKGROUND[2], 1.0);
        gl.clear(glow::COLOR_BUFFER_BIT);
        gl.enable(glow::SCISSOR_TEST);
        gl.enable(glow::BLEND);
        gl.active_texture(glow::TEXTURE0);
        for layer in &scene.layers {
            let (x0, y0) = (layer.clip.x.max(0), layer.clip.y.max(0));
            let x1 = (layer.clip.x + layer.clip.width).min(width as i32);
            let y1 = (layer.clip.y + layer.clip.height).min(height as i32);
            if x1 <= x0 || y1 <= y0 || layer.dst.width < 1 || layer.dst.height < 1 {
                continue;
            }
            gl.scissor(x0, y0, x1 - x0, y1 - y0);
            let rect = [layer.dst.x as f32, layer.dst.y as f32, layer.dst.width as f32, layer.dst.height as f32];
            match layer.content {
                Content::Texture(id) => {
                    let Some(texture) = self.textures.get(&id) else { continue };
                    self.texture.place(gl, rect, (width, height), 1.0);
                    gl.bind_texture(glow::TEXTURE_2D, Some(texture.id));
                }
                Content::Fill(color) => {
                    self.fill.place(gl, rect, (width, height), 1.0);
                    gl.uniform_4_f32(self.fill.color.as_ref(), color[0], color[1], color[2], color[3]);
                }
            }
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        }
        gl.disable(glow::SCISSOR_TEST);
        gl.disable(glow::BLEND);
        Ok(Some((width, height)))
    }

    /// Compose the scene and stretch it over a window of `width` by `height` pixels.
    pub(crate) fn draw(&mut self, width: u32, height: u32) -> Result<(), String> {
        unsafe {
            let composed = self.compose()?;
            let gl = &self.gl;
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.viewport(0, 0, width as i32, height as i32);
            let (Some(_), Some((image, _))) = (composed, &self.screen) else {
                gl.clear_color(BACKGROUND[0], BACKGROUND[1], BACKGROUND[2], 1.0);
                gl.clear(glow::COLOR_BUFFER_BIT);
                return Ok(());
            };
            self.present.place(gl, [0.0, 0.0, width as f32, height as f32], (width, height), -1.0);
            gl.bind_texture(glow::TEXTURE_2D, Some(image.id));
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            Ok(())
        }
    }

    /// Compose the scene and give it back as rows of RGBA, top row first: the picture this
    /// viewer would show, for comparing with agent-wm's own screenshot.
    pub(crate) fn snapshot(&mut self) -> Result<Option<(u32, u32, Vec<u8>)>, String> {
        unsafe {
            let Some((width, height)) = self.compose()? else { return Ok(None) };
            let mut rgba = vec![0u8; width as usize * height as usize * 4];
            self.gl.read_pixels(0, 0, width as i32, height as i32, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelPackData::Slice(&mut rgba));
            Ok(Some((width, height, rgba)))
        }
    }
}
