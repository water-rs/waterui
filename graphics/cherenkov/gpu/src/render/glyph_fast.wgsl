// Specialized compact glyph pass shader: 32-byte per-glyph records with
// straight working-space f32 colour, zero fragment storage reads, and direct
// texel loads (exact integer origins) or hardware bilinear sampling (fractional
// subpixel origins packed into `pos`) from the glyph atlas. Colour precision
// matches `shared.wgsl` (`f16` on `SHADER_F16` non-`Rgba32Float` targets, `f32`
// otherwise).

alias Color = vec4<f32>;
alias ColorScalar = f32;

struct Globals {
    size: vec2<f32>,
    origin: vec2<f32>,
    space: u32,
    pad0: u32,
    attachment_origin: vec2<f32>,
}

struct CompactGlyph {
    pos: vec2<f32>,
    atlas_xy: u32,
    atlas_wh: u32,
    color: vec4<f32>,
}

@group(0) @binding(0) var<uniform> globals: Globals;
@group(0) @binding(1) var<storage, read> glyphs: array<CompactGlyph>;
@group(0) @binding(2) var atlas: texture_2d<f32>;
@group(0) @binding(3) var atlas_sampler: sampler;

struct GlyphOut {
    @builtin(position) position: vec4<f32>,
    @location(0) tex_pos: vec2<f32>,
    @location(1) @interpolate(flat) color: Color,
    @location(2) @interpolate(flat) mode: u32,
}

@vertex
fn vs_main(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> GlyphOut {
    let g = glyphs[ii];
    let ax = f32(g.atlas_xy & 0xffffu);
    let ay = f32(g.atlas_xy >> 16u);
    let aw = f32(g.atlas_wh & 0xffffu);
    let ah = f32(g.atlas_wh >> 16u);
    let origin = floor(g.pos);
    let sub = g.pos - origin;
    let is_bilinear = sub.x != 0.0 || sub.y != 0.0;
    let quad_w = aw + select(0.0, 1.0, sub.x > 0.0);
    let quad_h = ah + select(0.0, 1.0, sub.y > 0.0);
    let sx = f32(vi & 1u);
    let sy = f32(vi >> 1u);
    let offset = vec2<f32>(sx * quad_w, sy * quad_h);
    let dev = origin + offset;
    let ndc = (dev - globals.origin) / globals.size * 2.0 - 1.0;
    var out: GlyphOut;
    out.position = vec4<f32>(ndc.x, -ndc.y, 0.0, 1.0);
    let tex = vec2<f32>(ax, ay) + offset - sub;
    if is_bilinear {
        out.tex_pos = tex / vec2<f32>(textureDimensions(atlas));
        out.mode = 1u;
    } else {
        out.tex_pos = tex;
        out.mode = 0u;
    }
    if g.color.a == 0.0 {
        out.color = Color(vec4<f32>(0.0));
    } else {
        out.color = Color(vec4<f32>(g.color.rgb * g.color.a, g.color.a));
    }
    return out;
}

@fragment
fn fs_main(in: GlyphOut) -> @location(0) vec4<f32> {
    var cov: f32;
    if in.mode == 0u {
        cov = textureLoad(atlas, vec2<i32>(floor(in.tex_pos)), 0).r;
    } else {
        cov = textureSampleLevel(atlas, atlas_sampler, in.tex_pos, 0.0).r;
    }
    return vec4<f32>(in.color * ColorScalar(cov));
}
