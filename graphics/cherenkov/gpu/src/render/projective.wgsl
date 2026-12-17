// The projective composite (#84): one quad over a projective layer's
// destination region samples the layer's completed local image through
// the inverse homography, reconstructs it with the bounded 16-tap
// anisotropic trilinear filter, and composites the result under the
// ancestor clip with the layer's opacity and blend mode.
//
// `shared.wgsl` and `blend.wgsl` precede this file in the build. The
// instance is an ordinary `KIND_SPAN` quad:
//
// - `bounds` is the device region to shade;
// - `grad.xy` is the region's integer origin: the point the inverse
//   homography is evaluated relative to, and the blend backdrop's texel
//   origin;
// - `params.y` is the layer opacity;
// - the clip fields are the ancestor clip, or for a destructive blend the
//   operator domain (the ancestor clip intersected with the projected
//   layer clip);
// - `meta_.z` indexes three stop-buffer rows holding the inverse
//   homography, destination offsets to base texels, row by row in `.xyz`;
// - `meta_.w` bits 16-23 carry the blend code (0 = source-over).

@group(1) @binding(0) var image: texture_2d<f32>;
// Linear magnification, minification and mip filtering, clamp to edge,
// no hardware anisotropy.
@group(1) @binding(1) var image_sampler: sampler;
// The blend backdrop: a copy of the target over the instance's region.
@group(1) @binding(2) var backdrop: texture_2d<f32>;
// Binding 3, the clip mask texture, is declared in `shared.wgsl`.

// The largest tap count of the anisotropic filter.
const MAX_TAPS: f32 = 16.0;
// How far the anisotropy ratio may exceed an integer and still take that
// many taps (`TAP_SLACK` in `lowering::projective`): rounding must not turn
// an isotropic footprint into two taps.
const TAP_SLACK: f32 = 1.0 / 256.0;

// The weight of a bilinear footprint at level coordinate `u` (texel
// centres at n + 0.5) that falls on texels inside `0..n`.
fn in_domain(u: f32, n: f32) -> f32 {
    let x = u - 0.5;
    let i0 = floor(x);
    let f = x - i0;
    var w = 0.0;
    if i0 >= 0.0 && i0 < n {
        w += 1.0 - f;
    }
    if i0 + 1.0 >= 0.0 && i0 + 1.0 < n {
        w += f;
    }
    return w;
}

// The bilinear sample of mip `level` at base-texel point `at`: texels
// outside the level are transparent. The clamp-to-edge sample repeats the
// edge texel for an outside tap, so scaling it by the inside weight of
// each axis gives exactly the sum over inside taps.
fn level_sample(at: vec2<f32>, base: vec2<f32>, level: u32) -> vec4<f32> {
    let size = vec2<f32>(textureDimensions(image, level));
    let u = at * size / base;
    let w = in_domain(u.x, size.x) * in_domain(u.y, size.y);
    return textureSampleLevel(image, image_sampler, at / base, f32(level)) * w;
}

fn image_top_level() -> f32 {
    let top = f32(textureNumLevels(image) - 1u);
    return top;
}

// The anisotropic reconstruction at device pixel centre `pixel`,
// premultiplied; transparent without a front-facing preimage.
fn projected(i: u32, pixel: vec2<f32>) -> vec4<f32> {
    let first = instances[i].meta_.z;
    let s0 = stops[first];
    let s1 = stops[first + 1u];
    let s2 = stops[first + 2u];
    let r0 = s0.color.xyz;
    let r1 = s1.color.xyz;
    let r2 = s2.color.xyz;
    let tiled = (instances[i].meta_.w & (FLAG_PICTURE_TILE << 24u)) != 0u;
    let d = vec3<f32>(select(pixel - inst_grad(i).xy, pixel, tiled), 1.0);
    // Isotropic 2D affine fast path: CPU verified `r2 == (0, 0, z > 0)` and
    // `taps == 1`, storing `inv_z` in `s2.pad1` and `log2(b_eff)` in `s2.offset`.
    if s2.pad0 != 0.0 {
        var center = vec2<f32>(dot(r0, d), dot(r1, d)) * s2.pad1;
        if tiled {
            let cell = vec4<f32>(s0.offset, s0.pad0, s0.pad1, s0.pad2);
            if any(center < cell.xy) || any(center >= cell.zw) {
                return vec4<f32>(0.0);
            }
            center -= vec2<f32>(s1.offset, s1.pad0);
        }
        let base = vec2<f32>(textureDimensions(image, 0u));
        if s2.offset <= 0.0 {
            let w = in_domain(center.x, base.x) * in_domain(center.y, base.y);
            return textureSampleLevel(image, image_sampler, center / base, 0.0) * w;
        }
        let top = image_top_level();
        let lod = min(s2.offset, top);
        let fine = floor(lod);
        let blend = lod - fine;
        let near = level_sample(center, base, u32(fine));
        if blend > 0.0 && fine < top {
            return mix(near, level_sample(center, base, u32(fine + 1.0)), blend);
        }
        return near;
    }
    let q = vec3<f32>(dot(r0, d), dot(r1, d), dot(r2, d));
    // The front half-space is exactly w > 0; nothing is clamped.
    if !(q.z > 0.0) {
        return vec4<f32>(0.0);
    }
    var center = q.xy / q.z;
    if tiled {
        // The common inverse gives every neighboring draw the same point.
        // Aprons may overlap, but cell interiors own each sample once.
        let cell = vec4<f32>(s0.offset, s0.pad0, s0.pad1, s0.pad2);
        if any(center < cell.xy) || any(center >= cell.zw) {
            return vec4<f32>(0.0);
        }
        center -= vec2<f32>(s1.offset, s1.pad0);
    }
    // Jacobian of the division with respect to the device point.
    let w2 = q.z * q.z;
    let j = vec4<f32>(
        (r0.x * q.z - q.x * r2.x) / w2,
        (r0.y * q.z - q.x * r2.y) / w2,
        (r1.x * q.z - q.y * r2.x) / w2,
        (r1.y * q.z - q.y * r2.y) / w2,
    );
    // Singular values a >= b of J and the major axis e in texel space.
    let xx = j.x * j.x + j.y * j.y;
    let xy = j.x * j.z + j.y * j.w;
    let yy = j.z * j.z + j.w * j.w;
    let root = length(vec2<f32>(0.5 * (xx - yy), xy));
    let mean = 0.5 * (xx + yy);
    let a = sqrt(mean + root);
    let b = sqrt(max(mean - root, 0.0));
    // An isotropic footprint has no major axis and takes one tap; its
    // direction is irrelevant but must stay finite (`angle_of` of the zero
    // vector is 0).
    let angle = 0.5 * angle_of(2.0 * xy, xx - yy);
    let e = vec2<f32>(cos(angle), sin(angle));
    let b_eff = max(max(1.0, b), a / MAX_TAPS);
    let taps = clamp(ceil(a / b_eff - TAP_SLACK), 1.0, MAX_TAPS);
    let step = e * (a / taps);
    let top = image_top_level();
    let lod = clamp(log2(b_eff), 0.0, top);
    let fine = floor(lod);
    let blend = lod - fine;
    let coarse = min(fine + 1.0, top);
    let base = vec2<f32>(textureDimensions(image, 0u));
    let n = u32(taps);
    var acc = vec4<f32>(0.0);
    for (var t = 0u; t < n; t += 1u) {
        // Centres of `taps` equal parts of the major axis.
        let at = center + step * (f32(t) + 0.5 - 0.5 * taps);
        let near = level_sample(at, base, u32(fine));
        if blend > 0.0 && coarse != fine {
            acc += mix(near, level_sample(at, base, u32(coarse)), blend);
        } else {
            acc += near;
        }
    }
    return acc / taps;
}

@fragment
fn fs_projective(fragment: VsOut) -> @location(0) vec4<f32> {
    let in = device_quad_pixel(fragment);
    let i = in.instance;
    let sample = projected(i, in.device);
    let inside = clamp(clip_mask_coverage(in), 0.0, 1.0);
    let mode = (in.meta_.w >> 16u) & 0xffu;
    // The space the image stores: linear for a projective layer's local
    // image, encoded for a retained picture realized in an encoded pass.
    let flags = (in.meta_.w >> 24u) & 0xffu;
    let sspace = select(SPACE_LINEAR, SPACE_SRGB, (flags & FLAG_TEX_SRGB) != 0u);
    if mode == 0u {
        return move_space(sample * (inside * in.params.y), sspace, globals.space);
    }
    // A blended composite reads the target's prior contents from the
    // backdrop copy of the region and writes the result verbatim.
    let cb = textureLoad(backdrop, vec2<i32>(floor(in.device - inst_grad(i).xy)), 0);
    if blend_is_destructive(mode) {
        // The operator applies over its whole domain: a transparent
        // source still replaces the destination there.
        return mix(cb, composite_space(mode, sspace, cb, sample * in.params.y), inside);
    }
    return composite_space(mode, sspace, cb, sample * (inside * in.params.y));
}

// Compact flat varyings for unclipped, normal-blend, isotropic 2D-affine
// projective/picture quads. Computing scaled affine rows once per vertex keeps
// the fragment stage free of `instances`/`stops` storage reads while preserving
// identical per-pixel evaluation across shared tile edges.
struct ProjectiveAffineOut {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) r0: vec3<f32>,
    @location(1) @interpolate(flat) r1: vec3<f32>,
    @location(2) @interpolate(flat) cell: vec4<f32>,
    @location(3) @interpolate(flat) origin_lod_op: vec4<f32>,
    @location(4) @interpolate(flat) flags: u32,
}

@vertex
fn vs_projective_affine(
    @builtin(vertex_index) vi: u32,
    @builtin(instance_index) ii: u32,
) -> ProjectiveAffineOut {
    let corner = array<u32, 6>(0u, 1u, 2u, 2u, 1u, 3u)[vi];
    let sx = f32(corner & 1u);
    let sy = f32(corner >> 1u);
    let bounds = instances[ii].bounds;
    let p = vec2<f32>(mix(bounds.x, bounds.z, sx), mix(bounds.y, bounds.w, sy));
    let ndc = (p - globals.origin) / globals.size * 2.0 - 1.0;
    let flags = (instances[ii].meta_.w >> 24u) & 0xffu;
    let a0 = instances[ii].affine[0];
    let a1 = instances[ii].affine[1];
    let r0 = a0.xyz;
    let r1 = vec3<f32>(a0.w, a1.x, a1.y);
    let cell = instances[ii].color;
    let origin = instances[ii].uv.xy;
    return ProjectiveAffineOut(
        vec4<f32>(ndc.x, -ndc.y, 0.0, 1.0),
        r0,
        r1,
        cell,
        vec4<f32>(origin, a1.z, instances[ii].params.y),
        flags,
    );
}

// Register-light fragment specialization for unclipped, normal-blend, isotropic
// 2D-affine projective/picture quads (`s2.pad0 != 0.0`, `mode == 0`, no clip or
// mask). Excludes `clip_mask_coverage` (`shape_coverage`/`corner_coverage`),
// `blend_color`, storage loads, and the anisotropic EWA loop so mobile tile
// GPUs compile without register spills.
@fragment
fn fs_projective_affine(in: ProjectiveAffineOut) -> @location(0) vec4<f32> {
    let pixel = in.position.xy + globals.attachment_origin;
    var center = vec2<f32>(dot(in.r0.xy, pixel) + in.r0.z, dot(in.r1.xy, pixel) + in.r1.z);
    if (in.flags & FLAG_PICTURE_TILE) != 0u {
        if any(center < in.cell.xy) || any(center >= in.cell.zw) {
            return vec4<f32>(0.0);
        }
        center -= in.origin_lod_op.xy;
    }
    let base = vec2<f32>(textureDimensions(image, 0u));
    var sample: vec4<f32>;
    if in.origin_lod_op.z <= 0.0 {
        let w = in_domain(center.x, base.x) * in_domain(center.y, base.y);
        sample = textureSampleLevel(image, image_sampler, center / base, 0.0) * w;
    } else {
        let top = image_top_level();
        let lod = min(in.origin_lod_op.z, top);
        let fine = floor(lod);
        let blend = lod - fine;
        let near = level_sample(center, base, u32(fine));
        if blend > 0.0 && fine < top {
            sample = mix(near, level_sample(center, base, u32(fine + 1.0)), blend);
        } else {
            sample = near;
        }
    }
    let sspace = select(SPACE_LINEAR, SPACE_SRGB, (in.flags & FLAG_TEX_SRGB) != 0u);
    return move_space(sample * in.origin_lod_op.w, sspace, globals.space);
}
