// Compact TriangleStrip (4-vertex) shader for single-draw solid GPU coverage
// (`ARGS_OPAQUE`): carries only position and one flat `vec4<u32>` of packed
// cell metadata (32 B/vertex vs 160 B/vertex in `VsOut`), cutting TBDR
// parameter-buffer footprint by ~7.5x on Apple Silicon while avoiding any
// per-pixel `coverage_arena` header reads in the fragment shader.

alias Color = vec4<f32>;
alias ColorScalar = f32;

const PAINT_SOLID: u32 = 0u;
const PAINT_TARGET_PREMULTIPLIED: u32 = 9u;
const SPACE_SRGB: u32 = 1u;

struct Shape {
    half: vec2<f32>,
    aspect: f32,
    exponent: f32,
    radii: vec4<f32>,
}

struct Instance {
    affine: array<vec4<f32>, 2>,
    bounds: vec4<f32>,
    shape: Shape,
    inner: Shape,
    color: vec4<f32>,
    uv: vec4<f32>,
    params: vec4<f32>,
    meta_: vec4<u32>,
}

struct Globals {
    size: vec2<f32>,
    origin: vec2<f32>,
    space: u32,
    pad0: u32,
    attachment_origin: vec2<f32>,
}

@group(0) @binding(0) var<uniform> globals: Globals;
@group(0) @binding(1) var<storage, read> instances: array<Instance>;
@group(0) @binding(2) var<storage, read> coverage_arena: array<u32>;

struct CellFastOut {
    @builtin(position) position: vec4<f32>,
    // x = pack_i16x2(ox, oy), y = width | (int_s << 16) | (int_e << 21),
    // z = texel_base (0xffffffffu for solid span), w = unused.
    @location(0) @interpolate(flat) cell: vec4<u32>,
    @location(1) @interpolate(flat) color: Color,
}

fn premultiplied_in_space(color: vec4<f32>, dst: u32) -> Color {
    if color.a == 0.0 {
        return Color(vec4<f32>(0.0));
    }
    var rgb = color.rgb;
    if dst == SPACE_SRGB {
        rgb = space_srgb_encode(SPACE_P3_TO_SRGB * rgb);
    }
    return Color(vec4<f32>(rgb * color.a, color.a));
}

@vertex
fn vs_main(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> CellFastOut {
    let a = (vi >> 3u) - 1u;
    let corner = vi & 3u;
    let shift = instances[a].shape.half;
    let base = ii * 3u + 3u;
    let w0 = coverage_arena[base];
    let w1 = coverage_arena[base + 1u];
    let offset = coverage_arena[base + 2u];
    let ix0 = w0 & 0xffffu;
    let ix1 = w0 >> 16u;
    let x0 = f32(ix0);
    let x1 = f32(ix1);
    let y0 = f32(w1 & 0xffffu);
    let sh = f32(((w1 >> 16u) & 3u) + 1u);
    let int_s = (w1 >> 18u) & 31u;
    let int_e = (w1 >> 23u) & 31u;
    let ox = x0 + shift.x;
    let oy = y0 + shift.y;
    let sx = f32(corner & 1u);
    let sy = f32(corner >> 1u);
    let p = vec2<f32>(mix(ox, x1 + shift.x, sx), mix(oy, oy + sh, sy));
    let ndc = (p - globals.origin) / globals.size * 2.0 - 1.0;
    let width = ix1 - ix0;
    let texel_base = select(bitcast<u32>(instances[a].uv.x) + offset, 0xffffffffu, offset == 0xffffffffu);
    let packed_xy = (u32(i32(ox)) & 0xffffu) | ((u32(i32(oy)) & 0xffffu) << 16u);
    let packed_meta = (width & 0xffffu) | (int_s << 16u) | (int_e << 21u);
    let paint_kind = instances[a].meta_.y;
    let raw_color = instances[a].color;
    var col = Color(vec4<f32>(0.0));
    if paint_kind == PAINT_TARGET_PREMULTIPLIED {
        col = Color(raw_color);
    } else if paint_kind == PAINT_SOLID {
        col = premultiplied_in_space(raw_color, globals.space);
    }
    col = col * ColorScalar(instances[a].params.y);
    return CellFastOut(
        vec4<f32>(ndc.x, -ndc.y, 0.0, 1.0),
        vec4<u32>(packed_xy, packed_meta, texel_base, 0u),
        col,
    );
}

@fragment
fn fs_main(in: CellFastOut) -> @location(0) vec4<f32> {
    let col = in.color;
    let texel_base = in.cell.z;
    if texel_base == 0xffffffffu {
        return vec4<f32>(col);
    }
    let ox = f32(bitcast<i32>(in.cell.x << 16u) >> 16u);
    let oy = f32(bitcast<i32>(in.cell.x) >> 16u);
    let packed_meta = in.cell.y;
    let width = packed_meta & 0xffffu;
    let int_s = (packed_meta >> 16u) & 31u;
    let int_e = (packed_meta >> 21u) & 31u;
    let local = vec2<u32>(vec2<i32>(floor(in.position.xy + globals.attachment_origin - vec2<f32>(ox, oy))));
    var cov = 1.0;
    if local.x < int_s || local.x >= int_e {
        let omitted = int_e - int_s;
        let column = local.x - select(0u, omitted, local.x >= int_e);
        let pixel = local.y * (width - omitted) + column;
        let word = coverage_arena[texel_base + (pixel >> 2u)];
        cov = f32((word >> ((pixel & 3u) << 3u)) & 255u) / 255.0;
    }
    return vec4<f32>(col) * cov;
}
