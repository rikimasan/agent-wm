import CoreGraphics
import Foundation
import ImageIO
import Metal
import QuartzCore
import UniformTypeIdentifiers

// Composes the screen agent-wm describes, on the GPU. agent-wm sends the layers (textures and
// plain colours, each with a place and a clip); this only places them. It draws nothing of its
// own, so what a person sees here is what an agent sees in a screenshot.

struct SceneLayer {
    enum Content {
        case texture(id: UInt64, rev: UInt64)
        case fill(SIMD4<Float>)
    }
    let content: Content
    /// x, y, width, height in screen pixels.
    let dst: SIMD4<Float>
    let clip: (x: Int, y: Int, width: Int, height: Int)
}

struct Scene {
    let width: Int
    let height: Int
    let layers: [SceneLayer]
}

/// Mirrors `Quad` in the shader below.
private struct Quad {
    var rect: SIMD4<Float>
    var color: SIMD4<Float>
    var screen: SIMD4<Float>
}

private let shaderSource = """
#include <metal_stdlib>
using namespace metal;
struct Quad { float4 rect; float4 color; float4 screen; };
struct Corner { float4 position [[position]]; float2 uv; };
vertex Corner quad_vertex(uint vid [[vertex_id]], constant Quad &q [[buffer(0)]]) {
    float2 unit = float2(vid & 1, vid >> 1);
    float2 pixel = q.rect.xy + unit * q.rect.zw;
    Corner out;
    out.position = float4(pixel.x / q.screen.x * 2 - 1, 1 - pixel.y / q.screen.y * 2, 0, 1);
    out.uv = unit;
    return out;
}
// An image placed as agent-wm places it (`Frame::blit_rgba_smooth`): at its own size or larger,
// each pixel takes the one texel under its centre; smaller, the average of every texel it covers.
fragment float4 texture_fragment(Corner in [[stage_in]], constant Quad &q [[buffer(0)]], texture2d<float> image [[texture(0)]]) {
    uint2 size = uint2(image.get_width(), image.get_height());
    uint2 shown = uint2(q.rect.zw);
    uint2 at = min(uint2(floor(in.position.xy - q.rect.xy)), shown - 1);
    if (shown.x >= size.x && shown.y >= size.y) {
        return image.read(min(uint2((float2(at) + 0.5) * float2(size) / float2(shown)), size - 1));
    }
    uint2 from = at * size / shown;
    uint2 to = min(max((at + 1) * size / shown, from + 1), size);
    uint4 sum = uint4(0);
    for (uint y = from.y; y < to.y; y++) {
        for (uint x = from.x; x < to.x; x++) {
            sum += uint4(round(image.read(uint2(x, y)) * 255.0));
        }
    }
    return float4(sum / ((to.x - from.x) * (to.y - from.y))) / 255.0;
}
// The composed screen stretched over the window.
fragment float4 present_fragment(Corner in [[stage_in]], texture2d<float> image [[texture(0)]], sampler how [[sampler(0)]]) {
    return image.sample(how, in.uv);
}
fragment float4 fill_fragment(Corner in [[stage_in]], constant Quad &q [[buffer(0)]]) {
    return q.color;
}
"""

enum RendererError: Error, CustomStringConvertible {
    case noGpu
    case setup(String)

    var description: String {
        switch self {
        case .noGpu: return "this Mac has no Metal device"
        case .setup(let what): return "Metal setup failed: \(what)"
        }
    }
}

final class Renderer {
    let device: MTLDevice
    private let queue: MTLCommandQueue
    private let texturePipeline: MTLRenderPipelineState
    private let fillPipeline: MTLRenderPipelineState
    private let presentPipeline: MTLRenderPipelineState
    /// For the window at the screen's own size, and at any other size.
    private let exact: MTLSamplerState
    private let smooth: MTLSamplerState
    private var textures: [UInt64: (rev: UInt64, texture: MTLTexture)] = [:]
    private var screen: MTLTexture?
    private(set) var scene: Scene?

    static let pixelFormat = MTLPixelFormat.bgra8Unorm

    init() throws {
        guard let device = MTLCreateSystemDefaultDevice() else { throw RendererError.noGpu }
        guard let queue = device.makeCommandQueue() else { throw RendererError.setup("command queue") }
        self.device = device
        self.queue = queue
        let library = try device.makeLibrary(source: shaderSource, options: nil)
        func pipeline(_ fragment: String) throws -> MTLRenderPipelineState {
            let d = MTLRenderPipelineDescriptor()
            d.vertexFunction = library.makeFunction(name: "quad_vertex")
            d.fragmentFunction = library.makeFunction(name: fragment)
            let color = d.colorAttachments[0]!
            color.pixelFormat = Renderer.pixelFormat
            // Layers carry premultiplied alpha.
            color.isBlendingEnabled = true
            color.sourceRGBBlendFactor = .one
            color.destinationRGBBlendFactor = .oneMinusSourceAlpha
            color.sourceAlphaBlendFactor = .one
            color.destinationAlphaBlendFactor = .oneMinusSourceAlpha
            return try device.makeRenderPipelineState(descriptor: d)
        }
        texturePipeline = try pipeline("texture_fragment")
        fillPipeline = try pipeline("fill_fragment")
        presentPipeline = try pipeline("present_fragment")
        func sampler(_ filter: MTLSamplerMinMagFilter) throws -> MTLSamplerState {
            let d = MTLSamplerDescriptor()
            d.minFilter = filter
            d.magFilter = filter
            guard let s = device.makeSamplerState(descriptor: d) else { throw RendererError.setup("sampler") }
            return s
        }
        exact = try sampler(.nearest)
        smooth = try sampler(.linear)
    }

    /// Keep a texture agent-wm sent: `rgba` is `width * height` premultiplied RGBA pixels.
    func setTexture(id: UInt64, rev: UInt64, width: Int, height: Int, rgba: Data) {
        guard width > 0, height > 0, rgba.count >= width * height * 4 else { return }
        var texture = textures[id]?.texture
        if texture == nil || texture!.width != width || texture!.height != height {
            let d = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .rgba8Unorm, width: width, height: height, mipmapped: false)
            texture = device.makeTexture(descriptor: d)
        }
        guard let texture else { return }
        rgba.withUnsafeBytes { raw in
            texture.replace(
                region: MTLRegionMake2D(0, 0, width, height), mipmapLevel: 0,
                withBytes: raw.baseAddress!, bytesPerRow: width * 4)
        }
        textures[id] = (rev, texture)
    }

    /// Put the pixels agent-wm sent for one rectangle of a texture already held.
    func patchTexture(id: UInt64, rev: UInt64, x: Int, y: Int, width: Int, height: Int, rgba: Data) {
        guard let texture = textures[id]?.texture, x + width <= texture.width, y + height <= texture.height else { return }
        if width > 0, height > 0 {
            rgba.withUnsafeBytes { raw in
                texture.replace(
                    region: MTLRegionMake2D(x, y, width, height), mipmapLevel: 0,
                    withBytes: raw.baseAddress!, bytesPerRow: width * 4)
            }
        }
        textures[id] = (rev, texture)
    }

    /// The scene to draw from now on. Textures it no longer uses are let go.
    func setScene(_ scene: Scene) {
        self.scene = scene
        var used = Set<UInt64>()
        for layer in scene.layers {
            if case .texture(let id, _) = layer.content { used.insert(id) }
        }
        textures = textures.filter { used.contains($0.key) }
    }

    /// Compose the scene at agent-wm's own size.
    private func compose(_ scene: Scene, _ commands: MTLCommandBuffer) -> MTLTexture? {
        if screen == nil || screen!.width != scene.width || screen!.height != scene.height {
            let d = MTLTextureDescriptor.texture2DDescriptor(
                pixelFormat: Renderer.pixelFormat, width: scene.width, height: scene.height, mipmapped: false)
            d.usage = [.shaderRead, .renderTarget]
            d.storageMode = .shared
            screen = device.makeTexture(descriptor: d)
        }
        guard let screen else { return nil }
        let pass = MTLRenderPassDescriptor()
        pass.colorAttachments[0].texture = screen
        pass.colorAttachments[0].loadAction = .clear
        pass.colorAttachments[0].storeAction = .store
        // agent-wm's own background, beneath every layer.
        pass.colorAttachments[0].clearColor = MTLClearColor(red: 0x11 / 255.0, green: 0x13 / 255.0, blue: 0x18 / 255.0, alpha: 1)
        guard let encoder = commands.makeRenderCommandEncoder(descriptor: pass) else { return nil }
        let size = SIMD4<Float>(Float(scene.width), Float(scene.height), 0, 0)
        for layer in scene.layers {
            let x0 = max(layer.clip.x, 0), y0 = max(layer.clip.y, 0)
            let x1 = min(layer.clip.x + layer.clip.width, scene.width), y1 = min(layer.clip.y + layer.clip.height, scene.height)
            guard x1 > x0, y1 > y0 else { continue }
            encoder.setScissorRect(MTLScissorRect(x: x0, y: y0, width: x1 - x0, height: y1 - y0))
            var quad = Quad(rect: layer.dst, color: .zero, screen: size)
            switch layer.content {
            case .texture(let id, _):
                guard let texture = textures[id]?.texture else { continue }
                guard layer.dst.z >= 1, layer.dst.w >= 1 else { continue }
                encoder.setRenderPipelineState(texturePipeline)
                encoder.setFragmentTexture(texture, index: 0)
            case .fill(let color):
                quad.color = color
                encoder.setRenderPipelineState(fillPipeline)
            }
            encoder.setVertexBytes(&quad, length: MemoryLayout<Quad>.stride, index: 0)
            encoder.setFragmentBytes(&quad, length: MemoryLayout<Quad>.stride, index: 0)
            encoder.drawPrimitives(type: .triangleStrip, vertexStart: 0, vertexCount: 4)
        }
        encoder.endEncoding()
        return screen
    }

    /// Compose the scene and show it, stretched over the whole drawable.
    func draw(to layer: CAMetalLayer) {
        guard let scene, let commands = queue.makeCommandBuffer(), let composed = compose(scene, commands),
              let drawable = layer.nextDrawable()
        else { return }
        let pass = MTLRenderPassDescriptor()
        pass.colorAttachments[0].texture = drawable.texture
        pass.colorAttachments[0].loadAction = .dontCare
        pass.colorAttachments[0].storeAction = .store
        guard let encoder = commands.makeRenderCommandEncoder(descriptor: pass) else { return }
        let (w, h) = (drawable.texture.width, drawable.texture.height)
        var quad = Quad(rect: SIMD4(0, 0, Float(w), Float(h)), color: .zero, screen: SIMD4(Float(w), Float(h), 0, 0))
        encoder.setRenderPipelineState(presentPipeline)
        encoder.setFragmentTexture(composed, index: 0)
        encoder.setFragmentSamplerState(w == composed.width && h == composed.height ? exact : smooth, index: 0)
        encoder.setVertexBytes(&quad, length: MemoryLayout<Quad>.stride, index: 0)
        encoder.drawPrimitives(type: .triangleStrip, vertexStart: 0, vertexCount: 4)
        encoder.endEncoding()
        commands.present(drawable)
        commands.commit()
    }

    /// Compose the scene and write it as a PNG: the picture this viewer would show, for
    /// comparing with agent-wm's own screenshot.
    func writeSnapshot(to path: String) -> Bool {
        guard let scene, let commands = queue.makeCommandBuffer(), let composed = compose(scene, commands) else { return false }
        commands.commit()
        commands.waitUntilCompleted()
        let (w, h) = (composed.width, composed.height)
        var bgra = [UInt8](repeating: 0, count: w * h * 4)
        composed.getBytes(&bgra, bytesPerRow: w * 4, from: MTLRegionMake2D(0, 0, w, h), mipmapLevel: 0)
        let info = CGBitmapInfo(rawValue: CGImageAlphaInfo.noneSkipFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue)
        guard let provider = CGDataProvider(data: Data(bgra) as CFData),
              let image = CGImage(
                  width: w, height: h, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: w * 4,
                  space: CGColorSpace(name: CGColorSpace.sRGB)!, bitmapInfo: info,
                  provider: provider, decode: nil, shouldInterpolate: false, intent: .defaultIntent),
              let out = CGImageDestinationCreateWithURL(
                  URL(fileURLWithPath: path) as CFURL, UTType.png.identifier as CFString, 1, nil)
        else { return false }
        CGImageDestinationAddImage(out, image, nil)
        return CGImageDestinationFinalize(out)
    }
}
