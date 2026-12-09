// Cherenkov GPU slice: instanced coverage geometry for every primitive family.
//
// The painter path uses quads. Eligible solid passes first write opaque
// interiors (rectangles or inscribed octagons) with depth, then replay the
// original quads in painter order with depth tests and source-over blending.
// The vertex shader places the geometry; the fragment shader
// computes analytic coverage (an SDF, a Gaussian-blurred rounded box, or an
// atlas texel), multiplies by the instance's clip coverage and opacity, and
// evaluates the paint at the pixel centre in the instance's local space. The
// output is premultiplied linear Display P3 into an rgba16float target with
// fixed-function src-over blending.
//
// `shared.wgsl` precedes this file in every build: the consts, instance
// layout, vertex stage and coverage machinery live there.

// non-effect
// The Rust side prepends `const VARIANT: u32 = <n>u;` when building each
// module; the file stays compilable standalone.
const VARIANT_SIMPLE: u32 = 0u;
const VARIANT_SHADOW: u32 = 1u;
const VARIANT_FULL: u32 = 2u;
const VARIANT_UNION: u32 = 3u;
const VARIANT_LONG_GRADIENT: u32 = 4u;
// Every span but the union's: GPU-routed path draws (#2543).
const VARIANT_CELL: u32 = 5u;
const VARIANT_IMAGE: u32 = 6u;
const VARIANT_GLYPH: u32 = 7u;
const VARIANT_COMPOSITE: u32 = 8u;
// non-effect

@group(1) @binding(0) var source: texture_2d<f32>;
// The blend backdrop: a copy of the target's region, sampled like `source`.
@group(1) @binding(1) var backdrop: texture_2d<f32>;
// non-effect
@group(1) @binding(2) var image_tex: texture_2d<f32>;
// non-effect
// backdrop-only
// Linear mag/min, nearest mipmap, clamp-to-edge: the hardware bilinear
// fetches of `backdrop_sample_blur` read `source` through it.
@group(1) @binding(4) var backdrop_sampler: sampler;
// backdrop-only

// image-source
// The sRGB transfer decode of each 8-bit code (`image_storage::transfer_table`).
struct ImageDecode {
    linear: array<f32, 256>,
}
@group(0) @binding(5) var<storage, read> image_decode: ImageDecode;
// image-source

// backdrop-only
// Abramowitz & Stegun 7.1.26: `erf(x) ≈ 1 − erf_tail(t)·exp(−x²)` for
// `x ≥ 0` with `t = 1 / (1 + 0.3275911·x)`, `|error| < 1.5e-7`.
fn erf_tail(t: f32) -> f32 {
    return (((((1.061405429 * t - 1.453152027) * t) + 1.421413741) * t - 0.284496736) * t + 0.254829592) * t;
}
// backdrop-only

// non-effect
// Abramowitz & Stegun 7.1.28: `erf(x) ≈ 1 − 1 / P(x)^16` for `x ≥ 0`,
// `|error| < 3e-7` with pure FMA + reciprocal and zero `exp()` SFU calls.
fn erf(x: f32) -> f32 {
    let a = abs(x);
    if a >= 4.0 {
        return sign(x);
    }
    let p = (((((0.0000430638 * a + 0.0002765672) * a + 0.0001520143) * a
        + 0.0092705272) * a + 0.0422820123) * a + 0.0705230784) * a + 1.0;
    let p2 = p * p;
    let p4 = p2 * p2;
    let p8 = p4 * p4;
    let y = 1.0 - 1.0 / (p8 * p8);
    return sign(x) * y;
}

// Horizontal inset of a circular corner of radius `r` (squared `r2`) at
// distance `dy` past the start of the corner (`dy <= 0` means the straight
// part of the edge).
fn corner_inset_r2(r: f32, r2: f32, dy: f32) -> f32 {
    if dy <= 0.0 || r <= 0.0 {
        return 0.0;
    }
    let dd = min(dy, r);
    return r - sqrt(max(r2 - dd * dd, 0.0));
}

// Unscaled corner-band row of the shadow integrand: `(erf_r - erf_l) * exp(-dk^2)`.
// The band-constant factor `0.5 / (sqrt(2*pi) * sigma) * hw = 0.2820947918 * k * hw`
// is applied once after summing the Gauss–Legendre pairs.
fn corner_row(
    hx: f32,
    yl: f32,
    yr: f32,
    rl: f32,
    rr: f32,
    rl2: f32,
    rr2: f32,
    p: vec2<f32>,
    k: f32,
    far_left: bool,
    far_right: bool,
    top: bool,
    y: f32,
) -> f32 {
    let ay = select(y, -y, top);
    var erf_l: f32;
    var erf_r: f32;
    if far_left && far_right {
        erf_l = -1.0;
        erf_r = 1.0;
    } else if far_left {
        let xr = hx - corner_inset_r2(rr, rr2, ay - yr);
        erf_l = -1.0;
        erf_r = erf((xr - p.x) * k);
    } else if far_right {
        let xl = -hx + corner_inset_r2(rl, rl2, ay - yl);
        erf_l = erf((xl - p.x) * k);
        erf_r = 1.0;
    } else {
        let xl = -hx + corner_inset_r2(rl, rl2, ay - yl);
        let xr = hx - corner_inset_r2(rr, rr2, ay - yr);
        if xr <= xl {
            return 0.0;
        }
        erf_l = erf((xl - p.x) * k);
        erf_r = erf((xr - p.x) * k);
    }
    let dk = (y - p.y) * k;
    return (erf_r - erf_l) * exp(-(dk * dk));
}

// The symmetric pair of Gauss–Legendre nodes `mid ± hw * x` with weight `w`
// (without the band-constant `0.2820947918 * k * hw` factor).
fn corner_pair(
    hx: f32,
    yl: f32,
    yr: f32,
    rl: f32,
    rr: f32,
    rl2: f32,
    rr2: f32,
    p: vec2<f32>,
    k: f32,
    far_left: bool,
    far_right: bool,
    top: bool,
    mid: f32,
    hw: f32,
    x: f32,
    w: f32,
) -> f32 {
    let dx = hw * x;
    return (corner_row(hx, yl, yr, rl, rr, rl2, rr2, p, k, far_left, far_right, top, mid - dx)
        + corner_row(hx, yl, yr, rl, rr, rl2, rr2, p, k, far_left, far_right, top, mid + dx)) * w;
}

// Indicator of the rounded box `s` (circular corners), convolved with an
// isotropic Gaussian of standard deviation `sigma`, evaluated at `p`. The x
// integral of each row is analytic (erf); the y integral over the corner
// bands within ±3σ uses an adaptive 4-, 6- or 8-point Gauss–Legendre rule
// sized to the band half-width in units of `sigma`.
fn shadow(s: Shape, p: vec2<f32>, sigma: f32) -> f32 {
    let k = 1.0 / (sigma * 1.4142135624);
    let three_sigma = 3.0 * sigma;
    if abs(p.x) >= s.half.x + three_sigma {
        return 0.0;
    }
    // Rows within ±3σ of p that intersect the box.
    let lo_clamped = p.y - three_sigma > -s.half.y;
    let hi_clamped = p.y + three_sigma < s.half.y;
    let lo = select(-s.half.y, p.y - three_sigma, lo_clamped);
    let hi = select(s.half.y, p.y + three_sigma, hi_clamped);
    if hi <= lo {
        return 0.0;
    }
    let rmax = max(max(max(s.radii.x, s.radii.y), max(s.radii.z, s.radii.w)), 0.0);
    // Rows whose corner insets are beyond 3σ of p integrate like straight rows;
    // the entire integral is separable and both corner bands are empty.
    if abs(p.x) <= s.half.x - rmax - three_sigma {
        var row = 1.0;
        if (s.half.x - abs(p.x)) * k < 3.0 {
            row = 0.5 * (erf((s.half.x - p.x) * k) - erf((-s.half.x - p.x) * k));
        }
        // `erf(3 / sqrt(2)) = 0.9973002039` skips `erf()` on ±3σ-clamped bounds.
        // Use explicit branches because WGSL `select()` evaluates both arms.
        var erf_hi = 0.9973002039;
        if !hi_clamped {
            erf_hi = erf((hi - p.y) * k);
        }
        var erf_lo = -0.9973002039;
        if !lo_clamped {
            erf_lo = erf((lo - p.y) * k);
        }
        return clamp(row * 0.5 * (erf_hi - erf_lo), 0.0, 1.0);
    }
    // Rows |y| < band have straight sides: the integral is separable.
    let band = max(s.half.y - rmax, 0.0);
    var acc = 0.0;
    let ya = max(lo, -band);
    let yb = min(hi, band);
    if yb > ya {
        let row = 0.5 * (erf((s.half.x - p.x) * k) - erf((-s.half.x - p.x) * k));
        var erf_yb = 0.9973002039;
        if !(hi_clamped && yb == hi) {
            erf_yb = erf((yb - p.y) * k);
        }
        var erf_ya = -0.9973002039;
        if !(lo_clamped && ya == lo) {
            erf_ya = erf((ya - p.y) * k);
        }
        acc += row * 0.5 * (erf_yb - erf_ya);
    }
    // Corner bands: adaptive Gauss–Legendre over the rows still inside ±3σ.
    let hx = s.half.x;
    for (var side = 0; side < 2; side++) {
        let top = side == 0;
        let a = max(select(band, lo, top), lo);
        let b = min(select(hi, -band, top), hi);
        if b <= a {
            continue;
        }
        let rl = select(s.radii.w, s.radii.x, top);
        let rr = select(s.radii.z, s.radii.y, top);
        let yl = s.half.y - rl;
        let yr = s.half.y - rr;
        let rl2 = rl * rl;
        let rr2 = rr * rr;
        let valid_radii = rl + rr <= 2.0 * hx;
        let far_left = valid_radii && (-hx + rl - p.x) * k <= -3.0;
        let far_right = valid_radii && (hx - rr - p.x) * k >= 3.0;
        let mid = 0.5 * (a + b);
        let hw = 0.5 * (b - a);
        // Adaptive 2-, 4-, 6-, or 8-point Gauss–Legendre quadrature with
        // compile-time constants so mobile TBDR GPUs keep every node in
        // immediates instead of spilling a dynamically indexed `var` array.
        var sum = 0.0;
        if hw <= 0.6 * sigma {
            sum += corner_pair(hx, yl, yr, rl, rr, rl2, rr2, p, k, far_left, far_right, top, mid, hw, 0.5773502692, 1.0);
        } else if hw <= sigma {
            sum += corner_pair(hx, yl, yr, rl, rr, rl2, rr2, p, k, far_left, far_right, top, mid, hw, 0.3399810436, 0.6521451549);
            sum += corner_pair(hx, yl, yr, rl, rr, rl2, rr2, p, k, far_left, far_right, top, mid, hw, 0.8611363116, 0.3478548451);
        } else if hw <= 2.0 * sigma {
            sum += corner_pair(hx, yl, yr, rl, rr, rl2, rr2, p, k, far_left, far_right, top, mid, hw, 0.2386191861, 0.4679139346);
            sum += corner_pair(hx, yl, yr, rl, rr, rl2, rr2, p, k, far_left, far_right, top, mid, hw, 0.6612093865, 0.3607615730);
            sum += corner_pair(hx, yl, yr, rl, rr, rl2, rr2, p, k, far_left, far_right, top, mid, hw, 0.9324695142, 0.1713244924);
        } else {
            sum += corner_pair(hx, yl, yr, rl, rr, rl2, rr2, p, k, far_left, far_right, top, mid, hw, 0.1834346425, 0.3626837834);
            sum += corner_pair(hx, yl, yr, rl, rr, rl2, rr2, p, k, far_left, far_right, top, mid, hw, 0.5255324099, 0.3137066459);
            sum += corner_pair(hx, yl, yr, rl, rr, rl2, rr2, p, k, far_left, far_right, top, mid, hw, 0.7966664774, 0.2223810345);
            sum += corner_pair(hx, yl, yr, rl, rr, rl2, rr2, p, k, far_left, far_right, top, mid, hw, 0.9602898565, 0.1012285363);
        }
        // `0.5 / (sqrt(2*pi) * sigma) * hw = (0.5 / sqrt(pi)) * k * hw`.
        acc += sum * (0.2820947918 * k * hw);
    }
    return clamp(acc, 0.0, 1.0);
}

// Returns false when EXTEND_NONE leaves t outside [0,1] — the caller
// returns transparent. NaN fails the range test and is also rejected.
fn extend_ok(t: f32, mode: u32) -> bool {
    return mode != EXTEND_NONE || (t >= 0.0 && t <= 1.0);
}

fn extend_t(t: f32, mode: u32) -> f32 {
    switch mode {
        case EXTEND_REPEAT: {
            return t - floor(t);
        }
        case EXTEND_REFLECT: {
            let m = t - 2.0 * floor(t * 0.5);
            return 1.0 - abs(m - 1.0);
        }
        default: {
            return clamp(t, 0.0, 1.0);
        }
    }
}

// Premultiplied working-space colour of the gradient at parameter `t`.
fn eval_stops(first: u32, count: u32, interp: u32, t: f32) -> vec4<f32> {
    var c: vec4<f32>;
    if count == 0u {
        return vec4<f32>(0.0);
    }
    if t <= stops[first].offset || count == 1u {
        c = stops[first].color;
    } else if t >= stops[first + count - 1u].offset {
        c = stops[first + count - 1u].color;
    } else {
        var i = first;
        // long-gradient-stub
        if VARIANT == VARIANT_LONG_GRADIENT {
            var end = first + count - 1u;
            loop {
                if end - i <= 1u {
                    break;
                }
                let mid = i + (end - i) / 2u;
                if t < stops[mid].offset {
                    end = mid;
                } else {
                    i = mid;
                }
            }
        } else {
        // long-gradient-stub
        loop {
            if i + 1u >= first + count - 1u || t < stops[i + 1u].offset {
                break;
            }
            i += 1u;
        }
        // long-gradient-stub
        }
        // long-gradient-stub
        let s0 = stops[i];
        let s1 = stops[i + 1u];
        let span = s1.offset - s0.offset;
        let f = select((t - s0.offset) / span, 0.0, span <= 0.0);
        c = mix(s0.color, s1.color, f);
    }
    var rgb = c.rgb;
    if interp == INTERP_SRGB {
        rgb = SPACE_SRGB_TO_P3 * space_srgb_decode(rgb);
    }
    return vec4<f32>(rgb * c.a, c.a);
}

fn linear_t(i: u32, p: vec2<f32>) -> f32 {
    let g = inst_grad(i);
    let d = g.zw - g.xy;
    let dd = dot(d, d);
    if dd <= 0.0 {
        return 0.0;
    }
    return dot(p - g.xy, d) / dd;
}

// Two-point conical gradient parameter, a literal port of the oracle's
// radial_t: the largest root of |p - (c0 + t·dc)| = r0 + t·dr whose radius
// r0 + t·dr is non-negative; `valid` is false where there is none.
// Identical circles (grad2.z set by lowering) take t = -∞ inside r0 and
// +∞ outside. WGSL rejects non-finite constants, so `side` carries that
// sign (-1 or +1, 0 for a finite `value`); lowering rejects identical
// circles under repeat and reflect.
struct RadialParameter {
    value: f32,
    valid: bool,
    side: f32,
}
fn radial_t(i: u32, p: vec2<f32>) -> RadialParameter {
    let g = inst_grad(i);
    let g2 = inst_grad2(i);
    let c0 = g.xy;
    let c1 = g.zw;
    let r0 = g2.x;
    let r1 = g2.y;
    let pd = p - c0;
    if g2.z != 0.0 {
        return RadialParameter(0.0, true, select(1.0, -1.0, length(pd) <= r0));
    }
    let dc = c1 - c0;
    let dr = r1 - r0;
    let a = dot(dc, dc) - dr * dr;
    // b = -2·((p - c0)·dc + r0·dr)
    let b = -2.0 * (dot(pd, dc) + r0 * dr);
    let c = dot(pd, pd) - r0 * r0;
    if abs(a) < 1e-12 {
        if abs(b) < 1e-12 {
            return RadialParameter(0.0, false, 0.0);
        }
        let t = -c / b;
        return RadialParameter(t, r0 + t * dr >= 0.0, 0.0);
    }
    let disc = b * b - 4.0 * a * c;
    if disc < 0.0 {
        return RadialParameter(0.0, false, 0.0);
    }
    let sq = sqrt(disc);
    // When `a` is negative the larger root has the smaller numerator, so
    // compare the roots themselves.
    let q0 = (-b + sq) / (2.0 * a);
    let q1 = (-b - sq) / (2.0 * a);
    let hi = max(q0, q1);
    if r0 + hi * dr >= 0.0 {
        return RadialParameter(hi, true, 0.0);
    }
    let lo = min(q0, q1);
    return RadialParameter(lo, r0 + lo * dr >= 0.0, 0.0);
}

// Sweep (conic) parameter: the wrapped angle of p - center mapped into
// [start_angle, end_angle). A literal port of the oracle's sweep_t.
fn sweep_t(i: u32, p: vec2<f32>) -> f32 {
    let g2 = inst_grad2(i);
    let start = g2.x;
    var end = g2.y;
    let tau = 6.283185307179586;
    while end <= start {
        end += tau;
    }
    let span = end - start;
    let c = inst_grad(i).xy;
    var theta = angle_of(p.y - c.y, p.x - c.x);
    while theta < start {
        theta += tau;
    }
    while theta >= start + tau {
        theta -= tau;
    }
    return (theta - start) / span;
}

// A loaded image texel in the working representation. Only the image
// variant (and union, which carries everything) converts source texels:
// the `// image-source` spans are dropped from every other variant, whose
// image paints all sample working texels (flags 0).
fn image_working_texel(encoded: vec4<f32>, flags: u32) -> vec4<f32> {
    // image-source
    if (flags & 4096u) != 0u { return image_source_texel(encoded, flags); }
    // image-source
    return encoded;
}

// image-source
// Conversion happens separately at each tap, BEFORE interpolation. In
// particular neither straight alpha nor encoded premultiplied alpha may be
// hardware-filtered and subsequently converted to the working representation.
// Flag bits (`image_storage`): 12 source texels, 13 premultiplied, 14 the
// transfer function, 15 sRGB primaries, 16 the transfer table.
fn image_source_texel(encoded: vec4<f32>, flags: u32) -> vec4<f32> {
    let a = encoded.a;
    var rgb = encoded.rgb;
    if (flags & 65536u) != 0u {
        // A straight 8-bit code: its decode is a table entry.
        let code = vec3<u32>(round(rgb * 255.0));
        rgb = vec3<f32>(
            image_decode.linear[code.r],
            image_decode.linear[code.g],
            image_decode.linear[code.b],
        );
    } else {
        if (flags & 8192u) != 0u && a > 0.0 {
            rgb = min(rgb / a, vec3<f32>(1.0));
        }
        if (flags & 16384u) != 0u {
            rgb = select(pow(max((rgb + 0.055) / 1.055, vec3<f32>(0.0)), vec3<f32>(2.4)), rgb / 12.92, rgb <= vec3<f32>(0.04045));
        }
    }
    if (flags & 32768u) != 0u {
        rgb = mat3x3<f32>(
            vec3<f32>(0.822461969, 0.033194199, 0.017082631),
            vec3<f32>(0.177538031, 0.966805801, 0.072397441),
            vec3<f32>(0.0, 0.0, 0.910519929)
        ) * rgb;
    }
    let linear = vec4<f32>(rgb * a, a);
    // Match the previous upload's working-f16 rounding before interpolation.
    return quantizeToF16(linear);
}
// image-source

// Samples `tex` like the oracle's sample_image: texel centres at n + 0.5,
// coordinate already in image-pixel space after the per-axis extend.
fn sample_image_tex(tex: texture_2d<f32>, u: f32, v: f32, w: f32, h: f32, bilinear: bool, flags: u32) -> vec4<f32> {
    let dims = vec2<f32>(w, h);
    if bilinear {
        // Clamp the sample coordinate into texel-centre space before the
        // fraction: taps outside the border texels collapse onto the edge.
        let f = clamp(vec2<f32>(u, v) - 0.5, vec2<f32>(0.0), dims - 1.0);
        let lo = vec2<i32>(floor(f));
        let hi = min(lo + 1, vec2<i32>(dims) - 1);
        let t = f - floor(f);
        let c00 = image_working_texel(textureLoad(tex, vec2<i32>(lo.x, lo.y), 0), flags);
        let c10 = image_working_texel(textureLoad(tex, vec2<i32>(hi.x, lo.y), 0), flags);
        let c01 = image_working_texel(textureLoad(tex, vec2<i32>(lo.x, hi.y), 0), flags);
        let c11 = image_working_texel(textureLoad(tex, vec2<i32>(hi.x, hi.y), 0), flags);
        return mix(mix(c00, c10, t.x), mix(c01, c11, t.x), t.y);
    }
    let xy = clamp(round(vec2<f32>(u, v) - 0.5), vec2<f32>(0.0), dims - 1.0);
    return image_working_texel(textureLoad(tex, vec2<i32>(xy), 0), flags);
}

// Image paint: `grad`/`grad2` carry the local→image affine [a b c d e f]
// and the image size [w, h]; meta_.w packs extend_x | extend_y<<4 |
// sampling<<8 and source conversion flags in bits 12–16. The extends run in image-pixel space, like the oracle's
// eval_image_paint.
fn paint_image(i: u32, local: vec2<f32>) -> vec4<f32> {
    let g = inst_grad(i);
    let g2 = inst_grad2(i);
    let q = vec2<f32>(
        g.x * local.x + g.z * local.y + g2.x,
        g.y * local.x + g.w * local.y + g2.y,
    );
    let meta_w = instances[i].meta_.w;
    let ex = meta_w & 0xfu;
    let ey = (meta_w >> 4u) & 0xfu;
    let tu = q.x / g2.z;
    let tv = q.y / g2.w;
    if !extend_ok(tu, ex) || !extend_ok(tv, ey) {
        return vec4<f32>(0.0);
    }
    let u = extend_t(tu, ex) * g2.z;
    let v = extend_t(tv, ey) * g2.w;
    return sample_image_tex(image_tex, u, v, g2.z, g2.w, ((meta_w >> 8u) & 1u) != 0u, meta_w);
}

// Bilinear inverse in f32, solving for v. The f64 oracle solves for u.
fn mesh_cross(a: vec2<f32>, b: vec2<f32>) -> f32 {
    return a.x * b.y - a.y * b.x;
}

fn mesh_uv(point: vec2<f32>, top: vec4<f32>, bottom: vec4<f32>) -> vec3<f32> {
    let horizontal = top.zw - top.xy;
    let vertical = bottom.xy - top.xy;
    let bend = bottom.zw - bottom.xy - horizontal;
    let delta = point - top.xy;
    let qa = -mesh_cross(vertical, bend);
    let qb = mesh_cross(delta, bend) - mesh_cross(vertical, horizontal);
    let qc = mesh_cross(delta, horizontal);
    var roots = vec2<f32>(-1.0);
    if qa == 0.0 {
        if qb == 0.0 { return vec3<f32>(0.0); }
        roots = vec2<f32>(-qc / qb);
    } else {
        let discriminant = qb * qb - 4.0 * qa * qc;
        if discriminant < 0.0 { return vec3<f32>(0.0); }
        let signed_root = select(-sqrt(discriminant), sqrt(discriminant), qb >= 0.0);
        let numerator = -0.5 * (qb + signed_root);
        roots = vec2<f32>(numerator / qa);
        if numerator != 0.0 { roots.y = qc / numerator; }
    }
    var answer = vec3<f32>(0.0);
    for (var index = 0u; index < 2u; index += 1u) {
        let v = roots[index];
        if !(v >= 0.0 && v <= 1.0) { continue; }
        let direction = horizontal + v * bend;
        let remainder = delta - v * vertical;
        var u: f32;
        if abs(direction.x) >= abs(direction.y) {
            if direction.x == 0.0 { continue; }
            u = remainder.x / direction.x;
        } else {
            u = remainder.y / direction.y;
        }
        if !(u >= 0.0 && u <= 1.0) { continue; }
        if mesh_cross(direction, vertical + u * bend) == 0.0 { continue; }
        if answer.z == 0.0 || v > answer.y || (v == answer.y && u > answer.x) {
            answer = vec3<f32>(u, v, 1.0);
        }
    }
    return answer;
}

fn paint_mesh(first: u32, count: u32, point: vec2<f32>, smooth_color: bool) -> vec4<f32> {
    for (var remaining = count; remaining > 0u; remaining -= 1u) {
        let base = first + (remaining - 1u) * 6u;
        let uv = mesh_uv(point, stops[base].color, stops[base + 1u].color);
        if uv.z != 0.0 {
            var weight = uv.xy;
            if smooth_color { weight = weight * weight * (3.0 - 2.0 * weight); }
            let top = mix(stops[base + 2u].color, stops[base + 3u].color, weight.x);
            let bottom = mix(stops[base + 4u].color, stops[base + 5u].color, weight.x);
            return mix(top, bottom, weight.y);
        }
    }
    return vec4<f32>(0.0);
}

fn paint(i: u32, meta_: vec4<u32>, color: Color, local: vec2<f32>, device: vec2<f32>) -> vec4<f32> {
    let kind = meta_.y & 0xffffu;
    var point = local;
    if (meta_.y & 0x10000u) != 0u {
        let linear = stops[meta_.z - 2u].color;
        let offset = stops[meta_.z - 1u].color.xy;
        point = vec2<f32>(linear.x * local.x + linear.z * local.y,
                          linear.y * local.x + linear.w * local.y) + offset;
    }
    // non-gradient-paint
    switch kind {
        case PAINT_SOLID: {
            return vec4<f32>(color);
        }
        case PAINT_TEXTURE: {
            // `grad.xy` carries the source region's device-space origin.
            return textureLoad(source, vec2<i32>(floor(device - inst_grad(i).xy)), 0);
        }
        case PAINT_MESH: {
            return paint_mesh(meta_.z, meta_.w & 0x00ffffffu, point, (meta_.y & 0x20000u) != 0u);
        }
        case PAINT_IMAGE: {
            return paint_image(i, point);
        }
        default: {
    // non-gradient-paint
            let meta_w = meta_.w;
            let extend = (meta_w >> 20u) & 0xfu;
            var t: f32;
            if kind == PAINT_LINEAR {
                t = linear_t(i, point);
            } else if kind == PAINT_SWEEP {
                t = sweep_t(i, point);
            } else {
                let radial = radial_t(i, point);
                if !radial.valid {
                    return vec4<f32>(0.0);
                }
                if radial.side != 0.0 {
                    // t = ±∞ clamps to an end stop under pad and is outside
                    // the range of every other mode lowering accepts.
                    if extend != EXTEND_PAD {
                        return vec4<f32>(0.0);
                    }
                    t = max(radial.side, 0.0);
                } else {
                    t = radial.value;
                }
            }
            // NaN (exponent all-ones, nonzero mantissa) → transparent.
            // `t != t` is not reliable under every driver.
            let tbits = bitcast<u32>(t);
            if (tbits & 0x7f800000u) == 0x7f800000u && (tbits & 0x007fffffu) != 0u {
                return vec4<f32>(0.0);
            }
            let interp = (meta_w >> 16u) & 0xfu;
            let count = meta_w & 0xffffu;
            if !extend_ok(t, extend) {
                return vec4<f32>(0.0);
            }
            return eval_stops(instances[i].meta_.z, count, interp, extend_t(t, extend));
    // non-gradient-paint
        }
    }
    // non-gradient-paint
}
// non-effect

// Per-member effect capture state set per instance by paint_backdrop. The
// capture stores its group's working space (`backdrop_space`, from
// FLAG_TEX_SRGB): every read interpolates there and returns the linear
// working space.
var<private> backdrop_origin: vec2<f32>;
var<private> backdrop_size: vec2<f32>;
// backdrop-only
var<private> backdrop_scale: f32;
var<private> backdrop_levels: f32;
// backdrop-only
var<private> backdrop_space: u32;

// A read of the capture, interpolated in its group's working space, in
// the linear working space.
fn backdrop_read(raw: vec4<f32>) -> vec4<f32> {
    return move_space(raw, backdrop_space, SPACE_LINEAR);
}

// backdrop-only
// Bilinear sample of the bound capture's level `k` at device point `q`:
// on the level-k grid `q` is `q · scale / 2^k`, the four texels around
// it minus 0.5 (texel centres) are read at mip `k`, clamped to the
// level's extent `ceil(backdrop_size / 2^k)`, values unclamped. The
// region's texel origin is aligned to `2^k`, so the level-k origin is
// `backdrop_origin / 2^k` exactly.
fn backdrop_sample_at(q: vec2<f32>, k: u32) -> vec4<f32> {
    let div = f32(1u << k);
    let size = (vec2<u32>(backdrop_size) + vec2<u32>((1u << k) - 1u)) >> vec2<u32>(k);
    let f = clamp(
        (q * backdrop_scale - backdrop_origin) / div - 0.5,
        vec2<f32>(0.0),
        vec2<f32>(size) - 1.0,
    );
    let lo = vec2<i32>(floor(f));
    let hi = min(lo + 1, vec2<i32>(size) - 1);
    let t = f - floor(f);
    let c00 = textureLoad(source, lo, i32(k));
    let c10 = textureLoad(source, vec2<i32>(hi.x, lo.y), i32(k));
    let c01 = textureLoad(source, vec2<i32>(lo.x, hi.y), i32(k));
    let c11 = textureLoad(source, hi, i32(k));
    return mix(mix(c00, c10, t.x), mix(c01, c11, t.x), t.y);
}

// Bilinear sample of the bound capture at device point `q`: on the
// capture grid `q` is `q · scale`, and the four texels around it minus
// 0.5 (texel centres) are read, clamped to the capture region, values
// unclamped.
fn backdrop_sample(q: vec2<f32>) -> vec4<f32> {
    return backdrop_read(backdrop_sample_at(q, 0u));
}

// Trilinear sample of the capture pyramid at device point `q`: `level`
// clamps to `[0, backdrop_levels − 1]` and the read is bilinear at
// `floor(level)` and `ceil(level)`, mixed by `fract(level)`.
fn backdrop_sample_level(q: vec2<f32>, level: f32) -> vec4<f32> {
    let lc = clamp(level, 0.0, backdrop_levels - 1.0);
    let base = floor(lc);
    let k0 = u32(base);
    let lo = backdrop_sample_at(q, k0);
    let phase = lc - base;
    if phase == 0.0 { return backdrop_read(lo); }
    let k1 = min(k0 + 1u, u32(backdrop_levels) - 1u);
    let hi = backdrop_sample_at(q, k1);
    return backdrop_read(mix(lo, hi, phase));
}

// The variance, in texels², a bilinear read adds along each axis: the
// least residual a level is read at (`A = 1/6`).
const BLUR_BILINEAR_VARIANCE: f32 = 0.16666666666666666;
// The residual variance, in level texels², over which a level's read
// cross-fades in from the level below.
const BLUR_FADE: f32 = 0.25;
// The largest residual a level takes where it is the deepest:
// `5/4 + 4·A`, the residual at which the next level would begin.
const BLUR_CAP: f32 = 1.9166666666666667;

// `H(x) = x·Φ(x / s) + s·ϕ(x / s)` for `s > 0`, `Φ` the standard normal
// CDF and `ϕ` its density: the second antiderivative of the Gaussian of
// deviation `s`, whose second difference at unit spacing is the
// Gaussian's weight on a texel. `erf` is Abramowitz & Stegun 7.1.26
// (`erf_tail`), and the `exp(−u²)` it needs is the one `ϕ` needs.
fn backdrop_gaussian_h(x: f32, s: f32) -> f32 {
    let u = x / (s * 1.4142135623730951);
    let e = exp(-u * u);
    let t = 1.0 / (1.0 + 0.3275911 * abs(u));
    let cdf = 0.5 * (1.0 + sign(u) * (1.0 - erf_tail(t) * e));
    return x * cdf + s * 0.3989422804014327 * e;
}

// One axis of a level read: the normalised weights of the eight texels
// `c + n`, `n = −3 ..= 4`, around texel-index coordinate `p`
// (`c = floor(p)`, `φ = p − c`) under a Gaussian of deviation `s` level
// texels applied to the bilinearly interpolated level. At (near) zero
// `s`, `H(x) = max(x, 0)` and the weights are the bilinear `1 − φ` and
// `φ`.
fn backdrop_axis_weights(p: f32, s: f32) -> array<f32, 8> {
    let c = floor(p);
    let phi = p - c;
    var h: array<f32, 10>;
    for (var i = 0u; i < 10u; i++) {
        let x = f32(i) - 4.0 - phi;
        if s < 1e-3 {
            h[i] = max(x, 0.0);
        } else {
            h[i] = backdrop_gaussian_h(x, s);
        }
    }
    var w: array<f32, 8>;
    var total = 0.0;
    for (var i = 0u; i < 8u; i++) {
        let weight = h[i + 2u] - 2.0 * h[i + 1u] + h[i];
        w[i] = weight;
        total += weight;
    }
    for (var i = 0u; i < 8u; i++) {
        w[i] = w[i] / total;
    }
    return w;
}

// Level `k` of the capture, bilinearly interpolated and convolved with a
// Gaussian of per-axis variance `rv − 1/6` level-`k` texels² (the
// bilinear interpolation supplies the other 1/6; no Gaussian below it),
// at device point `q`: the exact separable 8×8 texel convolution on mip
// `k`. Each texel index is clamped to the level's extent
// `ceil(backdrop_size / 2^k)` as `backdrop_sample_at` clamps its reads,
// values unclamped. It touches level-0 texels up to `4.5·2^k` from `q`.
fn backdrop_level_read(q: vec2<f32>, k: u32, rv: f32) -> vec4<f32> {
    let size = vec2<f32>(
        (vec2<u32>(backdrop_size) + vec2<u32>((1u << k) - 1u)) >> vec2<u32>(k),
    );
    let p = (q * backdrop_scale - backdrop_origin) / f32(1u << k) - 0.5;
    let s = sqrt(max(rv - BLUR_BILINEAR_VARIANCE, 0.0));
    let wx = backdrop_axis_weights(p.x, s);
    let wy = backdrop_axis_weights(p.y, s);
    let cx = i32(floor(p.x)) - 3;
    let cy = i32(floor(p.y)) - 3;
    let extent = vec2<i32>(size) - 1;
    var sum = vec4<f32>(0.0);
    for (var j = 0u; j < 8u; j++) {
        var row = vec4<f32>(0.0);
        for (var i = 0u; i < 8u; i++) {
            let t = clamp(vec2<i32>(cx + i32(i), cy + i32(j)), vec2<i32>(0), extent);
            row += wx[i] * textureLoad(source, t, i32(k));
        }
        sum += wy[j] * row;
    }
    return sum;
}

// The capture, bilinearly interpolated, convolved with a Gaussian, at
// device point `q`: a kernel of mean `q` and variance `sigma²` level-0
// texels² per axis, read from a Gaussian pyramid (level `k` is the
// capture under variance `V(k) = 5·(4^k − 1) / 12`). Bilinear
// interpolation alone has variance 1/6, so the Gaussian's variance is
// `max(sigma² − 1/6, 0)` and at `sigma ≤ 1/√6` the read is
// `backdrop_sample`. With `v = sigma²` it reads the deepest level `k`
// with `V(k) + 4^k / 6 ≤ v` — the deepest whose bilinear read is not
// already wider than the kernel — at the residual `(v − V(k)) / 4^k`,
// and cross-fades from level `k − 1` over the first quarter texel² of
// that residual above `1/6`. `sigma` clamps to
// `sqrt(V(top) + (23/12)·4^top)` for the deepest level `top`;
// `sigma = 0` is `backdrop_sample`.
fn backdrop_sample_blur(q: vec2<f32>, sigma: f32) -> vec4<f32> {
    let v = sigma * sigma;
    if v == 0.0 {
        return backdrop_sample(q);
    }
    let top = u32(backdrop_levels) - 1u;
    let deepest = floor(0.5 * log2((12.0 * v + 5.0) / 7.0));
    let k = u32(clamp(deepest, 0.0, f32(top)));
    let texels = f32(1u << (2u * k));
    var rv = (v - 5.0 * (texels - 1.0) / 12.0) / texels;
    if k == top {
        rv = min(rv, BLUR_CAP);
    }
    let upper = backdrop_level_read(q, k, rv);
    if k > 0u {
        let t = (rv - BLUR_BILINEAR_VARIANCE) / BLUR_FADE;
        if t < 1.0 {
            let below = f32(1u << (2u * (k - 1u)));
            let lower = backdrop_level_read(q, k - 1u, (v - 5.0 * (below - 1.0) / 12.0) / below);
            return backdrop_read(mix(lower, upper, t));
        }
    }
    return backdrop_read(upper);
}

// The effect entry's pixel input: the device-space sample point, the
// signed distance of the field the member draws against — the group's
// union field when it has one, the member's own clip distance
// otherwise — the unit outward normal of that field, the member's own
// signed distance, the member's device size, the device pixels per
// logical pixel of the member's recording, and the sample point in the
// member layer's own coordinate space (the space its clip is declared
// in).
struct BackdropPixel {
    p: vec2<f32>,
    sdf: f32,
    normal: vec2<f32>,
    own_sdf: f32,
    size: vec2<f32>,
    scale: f32,
    local: vec2<f32>,
}

// The field a member draws against, read at any device point: its signed
// distance, the unit outward normal there and the member's ownership
// weight — its share of the point under a union, 1 otherwise.
struct BackdropField {
    sdf: f32,
    normal: vec2<f32>,
    weight: f32,
}

// The instance paint_backdrop is compositing: backdrop_field reads the
// member's clip or union record from it.
var<private> backdrop_member: u32;

// The member's field at device point `q`: the group's union field — the
// same fold and ownership the composite evaluates at its own pixel —
// for a union member, the member's own clip distance otherwise. At
// `q = px.p` it is exactly `px.sdf` and `px.normal`.
fn backdrop_field(q: vec2<f32>) -> BackdropField {
    let inst = instances[backdrop_member];
    // union-stub
    if ((inst.meta_.w >> 24u) & FLAG_UNION) != 0u {
        let u = union_field(bitcast<u32>(inst.uv.x), bitcast<u32>(inst.uv.y), q);
        return BackdropField(u.d, u.n, u.w_own);
    }
    // union-stub
    let own = device_sdf(inst_clip_inv(backdrop_member), inst_clip(backdrop_member), q);
    return BackdropField(own.x, own.yz, 1.0);
}

struct BackdropSibling {
    sdf: f32,
    normal: vec2<f32>,
    emission: vec4<f32>,
}

fn backdrop_sibling_count() -> u32 {
    // union-stub
    let inst = instances[backdrop_member];
    if ((inst.meta_.w >> 24u) & FLAG_UNION) != 0u {
        return union_sibling_count(bitcast<u32>(inst.uv.x));
    }
    // union-stub
    return 0u;
}

fn backdrop_sibling_index() -> u32 {
    // union-stub
    let inst = instances[backdrop_member];
    if ((inst.meta_.w >> 24u) & FLAG_UNION) != 0u {
        if union_sibling_count(bitcast<u32>(inst.uv.x)) != 0u {
            return bitcast<u32>(inst.uv.y);
        }
    }
    // union-stub
    return 0u;
}

fn backdrop_sibling(i: u32, q: vec2<f32>) -> BackdropSibling {
    // union-stub
    let inst = instances[backdrop_member];
    if ((inst.meta_.w >> 24u) & FLAG_UNION) != 0u {
        let u = union_sibling(bitcast<u32>(inst.uv.x), i, q);
        return BackdropSibling(u.sdf, u.normal, u.emission);
    }
    // union-stub
    return BackdropSibling(0.0, vec2<f32>(0.0), vec4<f32>(0.0));
}
// backdrop-only

// backdrop-effect-stub
fn backdrop_effect(px: BackdropPixel, params: array<vec4<f32>, 16>) -> vec4<f32> {
    return backdrop_sample(px.p);
}
// backdrop-effect-stub

// content-effect-only
struct ContentPixel {
    p: vec2<f32>,
    sdf: f32,
    normal: vec2<f32>,
    size: vec2<f32>,
    scale: f32,
    local: vec2<f32>,
}

fn content_texel(c: vec2<i32>, size: vec2<i32>) -> vec4<f32> {
    if c.x < 0 || c.y < 0 || c.x >= size.x || c.y >= size.y {
        return vec4<f32>(0.0);
    }
    return textureLoad(source, c, 0);
}

// Bilinear read of the layer's isolated content at device point `q`,
// returning premultiplied extended linear Display P3 and transparent
// outside the isolated content bounds.
fn content_sample(q: vec2<f32>) -> vec4<f32> {
    let f = q - backdrop_origin - vec2<f32>(0.5);
    let lo = vec2<i32>(floor(f));
    let t = f - vec2<f32>(lo);
    let hi = lo + vec2<i32>(1);
    let size = vec2<i32>(backdrop_size);
    let c00 = content_texel(lo, size);
    let c10 = content_texel(vec2<i32>(hi.x, lo.y), size);
    let c01 = content_texel(vec2<i32>(lo.x, hi.y), size);
    let c11 = content_texel(hi, size);
    return backdrop_read(mix(mix(c00, c10, t.x), mix(c01, c11, t.x), t.y));
}

// content-effect-stub
fn content_effect(px: ContentPixel, params: array<vec4<f32>, 16>) -> vec4<f32> {
    return content_sample(px.p);
}
// content-effect-stub
// content-effect-only

// The member composite for a PAINT_BACKDROP instance: the effect in
// meta_.w's low bits (`kind | stop count << 8`) evaluated at the device
// pixel centre `pixel`. grad.xy is the capture origin, grad.z the capture
// scale, grad.w its level count, grad2.xy its size, grad2.zw the member's
// device size, color.x the member's recording scale, the instance
// affine the member layer's local-to-device transform.
fn paint_backdrop(i: u32, pixel: vec2<f32>) -> vec4<f32> {
    let inst = instances[i];
    let bg = inst_grad(i);
    let bg2 = inst_grad2(i);
    // backdrop-only
    backdrop_member = i;
    // backdrop-only
    backdrop_origin = bg.xy;
    // backdrop-only
    backdrop_scale = bg.z;
    backdrop_levels = bg.w;
    // backdrop-only
    backdrop_size = bg2.xy;
    backdrop_space = select(
        SPACE_LINEAR,
        SPACE_SRGB,
        ((inst.meta_.w >> 24u) & FLAG_TEX_SRGB) != 0u,
    );
    let first = inst.meta_.z;
    // builtin-effects
    let kind = inst.meta_.w & 0xffu;
    if kind == EFFECT_SAMPLE {
        return backdrop_sample(pixel);
    }
    if kind == EFFECT_COLOR {
        // 3x4 premultiplied matrix, filtrate ColorMatrix layout:
        // dot(row, c) per channel, alpha passes through.
        let c = backdrop_sample(pixel);
        return vec4<f32>(
            dot(stops[first].color, c),
            dot(stops[first + 1u].color, c),
            dot(stops[first + 2u].color, c),
            c.a,
        );
    }
    // builtin-effects
    // Refraction and effect shaders need the member clip's SDF: signed
    // distance and unit outward normal in device space, the same
    // J^-T math the clip coverage block uses. A union member's own clip
    // lives in its union record — the instance clip then carries the
    // ancestors only — and the shared field replaces both `sdf` and
    // `normal` for every effect kind.
    let px_size = bg2.zw;
    let px_scale = inst.color.x;
    let px_local = apply_inverse(inst.affine, pixel);
    var px_own_sdf: f32;
    var px_sdf: f32;
    var px_normal: vec2<f32>;
    // union-stub
    if ((inst.meta_.w >> 24u) & FLAG_UNION) != 0u {
        let field = member_field;
        px_own_sdf = field.own;
        px_sdf = field.d;
        px_normal = field.n;
    } else
    // union-stub
    {
        let own = device_sdf(inst_clip_inv(i), inst_clip(i), pixel);
        px_own_sdf = own.x;
        px_sdf = own.x;
        px_normal = own.yz;
    }
    // builtin-effects
    let d = px_sdf;
    let n = px_normal;
    if kind == EFFECT_REFRACTION {
        // stops[first].color.xy = (depth, strength).
        let p0 = stops[first].color;
        let t = clamp(1.0 + d / p0.x, 0.0, 1.0);
        return backdrop_sample(pixel - n * p0.y * t * t);
    }
    if kind == EFFECT_RIM {
        // stops[first].color = (width, r, g, b); stops[first+1].color =
        // (a, gain). The rim is an additive term on the sampled colour
        // (alpha unchanged — gaining alpha would cancel under src-over).
        let p0 = stops[first].color;
        let p1 = stops[first + 1u].color;
        let t = clamp(1.0 + d / p0.x, 0.0, 1.0);
        let k = p1.x * p1.y * t * t;
        let c = backdrop_sample(pixel);
        return vec4<f32>(c.rgb + p0.yzw * k, c.a);
    }
    if kind == EFFECT_LEVEL {
        // stops[first].color = (depth, edge, interior): the pyramid
        // level ramps from `edge` at the clip's edge (t = 1) to
        // `interior` deep inside (t = 0).
        let p0 = stops[first].color;
        let t = clamp(1.0 + d / p0.x, 0.0, 1.0);
        return backdrop_sample_level(pixel, p0.z + (p0.y - p0.z) * t);
    }
    // builtin-effects
    // custom-effect-dispatch
    var params = array<vec4<f32>, 16>();
    let count = (inst.meta_.w >> 8u) & 0xffu;
    for (var j = 0u; j < count; j = j + 1u) {
        params[j] = stops[first + j].color;
    }
    // content-effect-branch
    // content-effect-guard
    if kind == EFFECT_CONTENT {
    // content-effect-guard
        return content_effect(
            ContentPixel(pixel, px_own_sdf, px_normal, px_size, px_scale, px_local),
            params,
        );
    // content-effect-guard
    }
    // content-effect-guard
    // content-effect-branch
    // backdrop-effect-branch
    return backdrop_effect(
        BackdropPixel(pixel, px_sdf, px_normal, px_own_sdf, px_size, px_scale, px_local),
        params,
    );
    // backdrop-effect-branch
    // custom-effect-dispatch
    // non-custom-effect-fallback
    return backdrop_sample(pixel);
    // non-custom-effect-fallback
}

// non-effect
// The tile build profile replaces these two interfaces with attachment
// inputs. Coverage, colour conversion and blend arithmetic remain shared.
fn read_composite_source(coord: vec2<i32>) -> vec4<f32> {
    return textureLoad(source, coord, 0);
}
// non-effect

fn read_composite_backdrop(coord: vec2<i32>) -> vec4<f32> {
    return textureLoad(backdrop, coord, 0);
}

// non-effect
// Evaluates a cached scale-invariant 1-quadrant `sqrt(cov)` R8 shadow mask
// packed into the coverage atlas. `shape_a.xy` holds `(fx_local, fy_local)`,
// `shape_a.z` holds `texels_per_sigma / sigma`, `shape_radii.xy` holds
// `(w - 1, h - 1)`, and `cell.zw` holds the atlas texel origin `(x, y)`.
fn shadow_mask_coverage(in: VsOut) -> f32 {
    let q = min(max(abs(in.local) - in.shape_a.xy, vec2<f32>(0.0)) * in.shape_a.z, in.shape_radii.xy);
    let uv = (in.cell.zw + vec2<f32>(0.5) + q) / vec2<f32>(textureDimensions(atlas));
    let s = textureSampleLevel(atlas, backdrop_sampler, uv, 0.0).r;
    return s * s;
}

// Solid fill/span/glyph coverage: no clip, mask, inner, or paint()
// evaluation, and no `instances` reads at all.
fn fs_simple(in: VsOut, classified: bool) -> vec4<f32> {
    let s = Shape(in.shape_a.xy, in.shape_a.z, in.shape_a.w, in.shape_radii);
    let m = array<vec4<f32>, 2>(in.affine0, in.affine1);
    var cov: f32;
    switch in.meta_.x {
        case KIND_SHADOW: {
            cov = shadow_mask_coverage(in);
        }
        case KIND_GLYPH: {
            // cell-buffer
            if (in.meta_.w & 0x80000000u) != 0u {
                var texel: vec2<i32>;
                if classified {
                    texel = vec2<i32>(floor(in.local));
                } else {
                    texel = vec2<i32>(floor(in.device - in.cell.xy)) + vec2<i32>(cell_texel_origin(in.cell.zw, in.meta_.w));
                }
                cov = path_cell_coverage(texel, in.cell.zw, in.cell_texel, in.shape_a.xy, in.meta_.w);
            } else {
            // cell-buffer
                let inv_scale = in.shape_a.z;
                let tex_pos = select((in.device - in.cell.xy - in.shape_a.xy) * inv_scale + in.cell.zw, in.local, classified);
                if in.shape_a.x == 0.0 && in.shape_a.y == 0.0 && inv_scale == 1.0 {
                    cov = textureLoad(atlas, vec2<i32>(floor(tex_pos)), 0).r;
                } else {
                    cov = textureSampleLevel(atlas, backdrop_sampler, tex_pos / vec2<f32>(textureDimensions(atlas)), 0.0).r;
                }
            // cell-buffer
            }
            // cell-buffer
        }
        case KIND_SPAN: {
            cov = 1.0;
        }
        default: {
            if all(s.radii <= vec4<f32>(0.0)) && m[0].y == 0.0 && m[0].z == 0.0 {
                // Exact analytical pixel-box overlap for an axis-aligned sharp rectangle:
                // overlap of [|p| - 0.5, |p| + 0.5] with [-h, +h] in device pixels.
                let sc = abs(vec2<f32>(m[0].x, m[0].w));
                let h = s.half * sc;
                let a = abs(in.local) * sc;
                let ov = max(vec2<f32>(0.0), min(a + vec2<f32>(0.5), h) - max(a - vec2<f32>(0.5), -h));
                cov = ov.x * ov.y;
            } else if classified && in.affine1.w > 0.0 {
                let r = vec2<f32>(s.half.x, s.half.x * s.aspect);
                let u = abs(in.local) / r;
                let rr = dot(u, u);
                if rr < in.affine1.z {
                    cov = 1.0;
                } else if rr > in.affine1.w {
                    cov = 0.0;
                } else {
                    cov = shape_coverage(s, in.local, m, classified);
                }
            } else {
                cov = shape_coverage(s, in.local, m, classified);
            }
        }
    }
    cov = clamp(cov, 0.0, 1.0) * in.params.y;
    if in.meta_.y == PAINT_TARGET_PREMULTIPLIED {
        // Carry the f32 clear colour through `in.shape_radii` (unused by
        // `KIND_SPAN`): the ordinary colour varying is half precision, and
        // reading `instances` directly would add a buffer argument to Metal
        // tile `fs_simple` callers.
        return in.shape_radii * cov;
    }
    return vec4<f32>(in.color * ColorScalar(cov));
}

struct ConvexEval {
    cov: f32,
    nplanes: u32,
    p0: vec3<f32>,
    p1: vec3<f32>,
}

// Bit-for-bit antisymmetric half-plane cut for shared internal edges between
// adjacent opaque stroke pieces. Sorting the two endpoints lexicographically
// ensures `v0 -> v1` and `v1 -> v0` evaluate the identical `lo`, `hi`, `cn`
// and `cd` in IEEE-754 f32, partitioning every pixel center with zero pinholes
// and zero double-blending.
fn hard_cut_reject(v0: vec2<f32>, v1: vec2<f32>, p: vec2<f32>) -> bool {
    let swap = v1.y < v0.y || (v1.y == v0.y && v1.x < v0.x);
    let lo = select(v0, v1, swap);
    let hi = select(v1, v0, swap);
    let ce = hi - lo;
    let cn = vec2<f32>(ce.y, -ce.x);
    let cd = dot(cn, p - lo);
    return select(cd >= 0.0, cd < 0.0, swap);
}

// Exact analytical pixel-area coverage of a convex polygon (`n = 3..=8`
// vertices oriented with positive signed area in device space), a half-plane-
// clipped round stroke cap (`n = 1`), or a wedge-clipped round stroke join
// (`n = 2`). Runs in one flat loop with zero local arrays and zero nested loops
// so `fs_partial_analytic` stays register-light. Bits 1..=8 of `uv.y` mark
// internal shared cut edges using `hard_cut_reject`.
fn convex_eval(inst_idx: u32, p: vec2<f32>) -> ConvexEval {
    let n = u32(instances[inst_idx].uv.x);
    let flags = u32(instances[inst_idx].uv.y);
    let hard_mask = (flags >> 1u) & 255u;
    var out = ConvexEval(0.0, 0u, vec3<f32>(0.0), vec3<f32>(0.0));
    var v0 = instances[inst_idx].shape.half;
    if n <= 2u {
        let r = get_vert(inst_idx, 1u).x;
        let v2 = get_vert(inst_idx, 2u);
        let v3 = get_vert(inst_idx, 3u);
        if hard_cut_reject(v2, v3, p) {
            return out;
        }
        let rel = p - v0;
        if n == 2u {
            let v4 = get_vert(inst_idx, 4u);
            if hard_cut_reject(v4, v2, p) {
                return out;
            }
            let bis = (v3 - v0) + (v4 - v0);
            if dot(rel, bis) <= 0.0 {
                out.cov = 1.0;
                return out;
            }
        }
        let dist = length(rel);
        let d = dist - r;
        let nor = select(vec2<f32>(1.0, 0.0), rel / dist, dist > 1e-6);
        var cov = coverage_dir(d, nor, 1.0, false, r);
        if n == 1u && r < 0.75 {
            cov = max(cov - coverage_dir(d + 2.0 * r, nor, 1.0, false, 0.0), 0.0);
        }
        out.cov = cov;
        out.nplanes = 3u;
        return out;
    }
    if n == 4u && (flags & 512u) != 0u && hard_mask == 10u && (flags & 6144u) == 0u {
        let s = instances[inst_idx].shape;
        let v1 = vec2<f32>(s.aspect, s.exponent);
        let v2 = s.radii.xy;
        let v3 = s.radii.zw;
        if hard_cut_reject(v1, v2, p) || hard_cut_reject(v3, s.half, p) {
            return out;
        }
        let e0 = v1 - s.half;
        let len2 = dot(e0, e0);
        if len2 <= 1e-12 {
            out.cov = 1.0;
            return out;
        }
        let n0 = vec2<f32>(e0.y, -e0.x) * inverseSqrt(len2);
        let h = 0.5 * (abs(n0.x) + abs(n0.y));
        let d0 = dot(n0, p - s.half);
        let d2 = dot(-n0, p - v2);
        if d0 >= h || d2 >= h {
            return out;
        }
        if d0 <= -h && d2 <= -h {
            out.cov = 1.0;
            return out;
        }
        if d0 > -h {
            out.p0 = vec3<f32>(d0, n0);
            out.nplanes = 1u;
        }
        if d2 > -h {
            if out.nplanes == 0u {
                out.p0 = vec3<f32>(d2, -n0);
            } else {
                out.p1 = vec3<f32>(d2, -n0);
            }
            out.nplanes = out.nplanes + 1u;
        }
        let c0 = select(coverage_dir(d0, n0, 1.0, false, 0.0), 1.0, d0 <= -h);
        let c2 = select(coverage_dir(d2, -n0, 1.0, false, 0.0), 1.0, d2 <= -h);
        out.cov = max(c0 + c2 - 1.0, 0.0);
        return out;
    }
    var cov_prod = 1.0;
    for (var k = 0u; k < n; k = k + 1u) {
        let v1 = get_vert(inst_idx, select(k + 1u, 0u, k + 1u == n));
        if (hard_mask & (1u << k)) != 0u {
            if hard_cut_reject(v0, v1, p) {
                if (k == 3u && (flags & 2048u) != 0u) || (k == 1u && (flags & 4096u) != 0u) {
                    let c = get_vert(inst_idx, select(6u, 4u, k == 3u));
                    let r = get_vert(inst_idx, 5u).x;
                    let rel = p - c;
                    let dist = length(rel);
                    let d = dist - r;
                    let nor = select(vec2<f32>(1.0, 0.0), rel / dist, dist > 1e-6);
                    var cov = coverage_dir(d, nor, 1.0, false, r);
                    if r < 0.75 {
                        cov = max(cov - coverage_dir(d + 2.0 * r, nor, 1.0, false, 0.0), 0.0);
                    }
                    out.cov = cov;
                    out.nplanes = 3u;
                    return out;
                }
                out.nplanes = 0u;
                out.cov = 0.0;
                return out;
            }
        } else {
            let e = v1 - v0;
            let len2 = dot(e, e);
            if len2 > 1e-12 {
                let normal = vec2<f32>(e.y, -e.x) * inverseSqrt(len2);
                let d = dot(normal, p - v0);
                let h = 0.5 * (abs(normal.x) + abs(normal.y));
                if d >= h {
                    out.nplanes = 0u;
                    out.cov = 0.0;
                    return out;
                }
                if d > -h {
                    let pl = vec3<f32>(d, normal);
                    if out.nplanes == 0u {
                        out.p0 = pl;
                    } else if out.nplanes == 1u {
                        out.p1 = pl;
                    } else {
                        if out.nplanes == 2u {
                            cov_prod = corner_coverage(
                                vec2<f32>(out.p0.x, out.p1.x),
                                out.p0.yz,
                                out.p1.yz,
                                1.0,
                            );
                        }
                        cov_prod = cov_prod * coverage_dir(d, normal, 1.0, false, 0.0);
                    }
                    out.nplanes = out.nplanes + 1u;
                }
            }
        }
        v0 = v1;
    }
    if out.nplanes == 0u {
        out.cov = 1.0;
    } else if out.nplanes == 1u {
        out.cov = coverage_dir(out.p0.x, out.p0.yz, 1.0, false, 0.0);
    } else if out.nplanes == 2u {
        out.cov = corner_coverage(
            vec2<f32>(out.p0.x, out.p1.x),
            out.p0.yz,
            out.p1.yz,
            1.0,
        );
    } else {
        out.cov = cov_prod;
    }
    return out;
}

// Exact analytical coverage of a stroked polyline (2..=8 device-space vertices,
// isotropic transform). Straight interior pixels away from joins/caps/crossings
// exit in O(1) with zero loops; join, cap, and crossing pixels evaluate the
// single-pass union signed distance with lowest-index segment ownership so every
// pixel is shaded once with zero seams and zero subpixel sampling loops.
fn polyline_coverage(inst_idx: u32, p: vec2<f32>) -> f32 {
    let hw = instances[inst_idx].params.x;
    let flags = u32(instances[inst_idx].uv.y);
    let n = flags & 15u;
    let is_seg_quad = (flags & 2048u) != 0u;
    let seg_k = (flags >> 12u) & 7u;
    const PX_RAD: f32 = 0.71;

    if (flags & 32768u) != 0u {
        let ak = get_vert(inst_idx, seg_k);
        let bk = get_vert(inst_idx, select(seg_k + 1u, 0u, seg_k + 1u == n));
        let abk = bk - ak;
        let len2_k = max(dot(abk, abk), 1e-12);
        let inv_lk = inverseSqrt(len2_k);
        let len_k = len2_k * inv_lk;
        let tk = abk * inv_lk;
        let pak = p - ak;
        let uk = dot(pak, tk);
        let pad_lo = f32(((flags >> 16u) & 15u) * 2u);
        let pad_hi = f32(((flags >> 20u) & 15u) * 2u);
        if uk >= pad_lo && uk <= len_k - pad_hi {
            let nk = vec2<f32>(-tk.y, tk.x);
            let vk = dot(pak, nk);
            if abs(vk) >= hw + PX_RAD {
                return 0.0;
            }
            if hw > PX_RAD && abs(vk) <= hw - PX_RAD {
                return 1.0;
            }
            let cov = coverage_dir(vk - hw, nk, 1.0, false, 0.0)
                - coverage_dir(vk + hw, nk, 1.0, false, 0.0);
            return clamp(cov, 0.0, 1.0);
        }
    }

    let miter_limit = instances[inst_idx].uv.x;
    let start_cap = (flags >> 4u) & 3u;
    let end_cap = (flags >> 6u) & 3u;
    let join_style = (flags >> 8u) & 3u;
    let closed = ((flags >> 10u) & 1u) != 0u;
    let num_segs = select(n - 1u, n, closed);
    let ml2 = miter_limit * miter_limit;
    let seg_reach = hw + PX_RAD;
    let seg_reach2 = seg_reach * seg_reach;
    let join_reach = hw * select(1.0, max(miter_limit, 1.0), join_style == 1u) + PX_RAD;
    let join_reach2 = join_reach * join_reach;

    var in_own_domain = !is_seg_quad;
    var d_min = 1e30;
    var a = instances[inst_idx].shape.half;
    for (var i = 0u; i < num_segs; i = i + 1u) {
        let b = get_vert(inst_idx, select(i + 1u, 0u, i + 1u == n));
        let ab = b - a;
        let len2 = max(dot(ab, ab), 1e-12);
        let pa = p - a;
        let lo_sq = !closed && i == 0u && start_cap == 2u;
        let hi_sq = !closed && i + 1u == num_segs && end_cap == 2u;
        var t = dot(pa, ab) / len2;
        if lo_sq || hi_sq {
            let ext_t = hw * inverseSqrt(len2);
            t = clamp(t, select(0.0, -ext_t, lo_sq), select(1.0, 1.0 + ext_t, hi_sq));
        } else {
            t = clamp(t, 0.0, 1.0);
        }
        let diff = pa - ab * t;
        let d2 = dot(diff, diff);
        if d2 <= seg_reach2 {
            let inv_len = inverseSqrt(len2);
            let len = len2 * inv_len;
            let tan = ab * inv_len;
            let proj = dot(pa, tan);
            let perp = abs(pa.x * (-tan.y) + pa.y * tan.x);
            let lo = select(0.0, -hw, lo_sq);
            let hi = select(len, len + hw, hi_sq);
            let q = vec2<f32>(max(lo - proj, proj - hi), perp - hw);
            var d_seg = length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0);
            if !closed && i == 0u && start_cap == 1u {
                d_seg = min(d_seg, length(pa) - hw);
            }
            if !closed && i + 1u == num_segs && end_cap == 1u {
                d_seg = min(d_seg, length(p - b) - hw);
            }
            if is_seg_quad && d_seg <= PX_RAD {
                if i < seg_k {
                    return 0.0;
                }
                if i == seg_k {
                    in_own_domain = true;
                }
            }
            d_min = min(d_min, d_seg);
        }
        a = b;
    }

    let first_j = select(1u, 0u, closed);
    let end_j = select(n - 1u, n, closed);
    for (var j = first_j; j < end_j; j = j + 1u) {
        let vj = get_vert(inst_idx, j);
        let rel = p - vj;
        let d2_j = dot(rel, rel);
        if d2_j <= join_reach2 {
            let owner_seg = select(j - 1u, num_segs - 1u, j == 0u);
            if join_style == 2u {
                let d_rnd = sqrt(d2_j) - hw;
                if is_seg_quad && d_rnd <= PX_RAD {
                    if owner_seg < seg_k {
                        return 0.0;
                    }
                    if owner_seg == seg_k {
                        in_own_domain = true;
                    }
                }
                d_min = min(d_min, d_rnd);
            } else {
                let e0 = vj - get_vert(inst_idx, select(j - 1u, n - 1u, j == 0u));
                let e1 = get_vert(inst_idx, select(j + 1u, 0u, j + 1u == n)) - vj;
                let l2_0 = max(dot(e0, e0), 1e-12);
                let l2_1 = max(dot(e1, e1), 1e-12);
                let il0 = inverseSqrt(l2_0);
                let il1 = inverseSqrt(l2_1);
                let len0 = l2_0 * il0;
                let len1 = l2_1 * il1;
                let t0 = e0 * il0;
                let t1 = e1 * il1;
                let cross = t0.x * t1.y - t0.y * t1.x;
                let r_seam = min(hw, min(len0, len1));
                if abs(cross) > 1e-5 {
                    let cos_a = dot(t0, t1);
                    let is_bevel = join_style == 0u || (2.0 > ml2 * (1.0 + cos_a));
                    let sgn = select(1.0, -1.0, cross > 0.0);
                    let o0 = vec2<f32>(-t0.y, t0.x) * sgn;
                    let o1 = vec2<f32>(-t1.y, t1.x) * sgn;
                    let bis = o0 + o1;
                    let inv_bis = inverseSqrt(max(dot(bis, bis), 1e-12));
                    let h0 = -dot(rel, t0);
                    let h1 = dot(rel, t1);
                    let h_in = -dot(rel, bis) * inv_bis;
                    let h2 = dot(rel, o0) - hw;
                    let h3 = dot(rel, o1) - hw;
                    let base_h = max(max(h0, h1), h_in);
                    var outer_join_d: f32;
                    if is_bevel {
                        let h4 = dot(rel, bis) * inv_bis - hw * sqrt(max(0.5 * (1.0 + cos_a), 0.0));
                        outer_join_d = max(max(h2, h3), h4);
                    } else {
                        let miter_tip = bis * (hw / max(1.0 + cos_a, 1e-6));
                        outer_join_d = select(max(h2, h3), length(rel - miter_tip), h2 > 0.0 && h3 > 0.0);
                    }
                    let d_j = max(base_h, outer_join_d);
                    let inner_d = min(-dot(rel, o0) - hw, -dot(rel, o1) - hw);
                    let d_seam = max(outer_join_d, max(inner_d, sqrt(d2_j) - r_seam));
                    let d_join = min(d_j, d_seam);
                    if is_seg_quad && d_join <= PX_RAD {
                        if owner_seg < seg_k {
                            return 0.0;
                        }
                        if owner_seg == seg_k {
                            in_own_domain = true;
                        }
                    }
                    d_min = min(d_min, d_join);
                } else if dot(t0, t1) > 0.0 {
                    let perp_j = abs(rel.x * (-t0.y) + rel.y * t0.x) - hw;
                    d_min = min(d_min, max(perp_j, sqrt(d2_j) - r_seam));
                }
            }
        }
    }

    if !in_own_domain || d_min >= 0.5 {
        return 0.0;
    }
    if d_min <= -0.5 {
        return 1.0;
    }
    return clamp(0.5 - d_min, 0.0, 1.0) - clamp(0.5 - (d_min + 2.0 * hw), 0.0, 1.0);
}

// Retained path spans already describe full coverage. Their opacity is
// uniform over the primitive, so the vertex stage can select them without
// fragment discard (which would prevent early hidden-surface removal).
fn opaque_span(inst: Instance) -> bool {
    return inst.meta_.x == KIND_SPAN && inst.color.a * inst.params.y == 1.0;
}

struct OpaqueOut {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) color: ColorRgb,
}

// Coverage replay needs only the original local/atlas coordinate, the
// instance identity, and the conservative ellipse bounds. Pull the uniform
// primitive fields in the fragment stage instead of duplicating them in
// every vertex's rasterizer payload.
struct PartialOut {
    @builtin(position) position: vec4<f32>,
    @location(0) local: vec2<f32>,
    @location(1) @interpolate(flat) instance: u32,
    @location(2) @interpolate(flat) coverage: vec2<f32>,
    // cell-buffer
    // Buffer-cell stamps joined in the vertex stage (water-rs/waterui#3081).
    @location(3) @interpolate(flat) cell: vec4<f32>,
    @location(4) @interpolate(flat) cell_texel: u32,
    @location(5) @interpolate(flat) interior: vec2<f32>,
    @location(6) @interpolate(flat) cell_meta: vec2<u32>,
    // cell-buffer
}

@vertex
fn vs_opaque(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> OpaqueOut {
    if vi < 8u {
        let raw_kind = instances[ii].meta_.x;
        if (raw_kind != KIND_SPAN && raw_kind != KIND_FILL && raw_kind != KIND_REGION && raw_kind != KIND_CONVEX && raw_kind != KIND_POLYGON)
            || instances[ii].color.a * instances[ii].params.y != 1.0
            || (raw_kind == KIND_CONVEX && (u32(instances[ii].uv.y) & 1u) == 0u)
            || (raw_kind == KIND_FILL && (instances[ii].meta_.w & 3u) != 0u) {
            return OpaqueOut(vec4<f32>(0.0, 0.0, 0.0, 1.0), Color(vec4<f32>(0.0)).rgb);
        }
    }
    var inst = instances[ii];
    var ellipse = false;
    var ellipse_half = vec2<f32>(0.0);
    var rounded_oct = false;
    var oct_half = vec2<f32>(0.0);
    var oct_cut = vec2<f32>(0.0);
    var inst_index = ii;
    var corner_vi = vi;
    // cell-buffer
    // A GPU draw's vertices decode its anchor and join the arena record.
    if vi >= 8u {
        let joined = join_gpu_instance(vi, ii);
        inst = joined.inst;
        inst_index = joined.anchor;
        corner_vi = joined.corner;
    }
    // cell-buffer
    var tier = 0u;
    var promoted = false;
    if inst.meta_.x == KIND_REGION {
        let x = inst.bounds.x;
        inst.bounds.x = x + f32(inst.meta_.z & 0xffffu);
        inst.bounds.z = x + f32(inst.meta_.z >> 16u);
    }
    if inst.meta_.x == KIND_POLYGON {
        // An appended interior tier: meta_.z holds the painter
        // index it stands for, meta_.w its polygon side count.
        inst_index = inst.meta_.z;
        tier = inst.meta_.w & 3u;
        inst.meta_.x = KIND_FILL;
    } else if inst.meta_.x == KIND_FILL {
        // meta_.w's low bits mark a fill whose interior an appended
        // polygon covers: the polygon contains the octagon's every
        // vertex, so this interior emits nothing.
        promoted = (inst.meta_.w & 3u) != 0u;
    }
    if inst.meta_.x == KIND_FILL {
        let m = inst.affine[0];
        let det = abs(m.x * m.w - m.y * m.z);
        let margin = vec2<f32>(abs(m.w) + abs(m.z), abs(m.y) + abs(m.x)) / det;
        let s = inst.shape;
        ellipse = s.exponent == 2.0 && all(s.radii == vec4<f32>(s.half.x));
        ellipse_half = s.half * max(1.0 - length(margin / s.half), 0.0);
        let radius = max(max(s.radii.x, s.radii.y), max(s.radii.z, s.radii.w));
        let full_half = s.half - margin;
        let cut = max(full_half - vec2<f32>(radius, radius * s.aspect), vec2<f32>(0.0));
        if !ellipse
            && radius > 0.0
            && all(full_half > vec2<f32>(0.0))
            && any(cut > vec2<f32>(0.0))
            && all(inst.bounds.xy <= -full_half)
            && all(inst.bounds.zw >= full_half)
        {
            // Chamfered octagon inscribed in every rounded corner (exponent >= 2)
            // keeps the full straight edges in the opaque pass up to the 1px AA margin.
            rounded_oct = true;
            oct_half = full_half;
            oct_cut = cut;
            inst.bounds = vec4<f32>(-full_half, full_half);
        } else {
            // The rectangle inscribed in the circular corners is inside every
            // supported Lamé corner (exponent >= 2). Inset one complete device
            // pixel on each local axis, beyond the analytic AA support.
            let half = s.half - radius * (1.0 - sqrt(0.5)) * vec2<f32>(1.0, s.aspect) - margin;
            inst.bounds = vec4<f32>(max(inst.bounds.xy, -half), min(inst.bounds.zw, half));
        }
    }
    let corner = array<u32, 4>(0u, 1u, 2u, 5u)[min(corner_vi, 3u)];
    var out = instance_vertex(corner, inst_index, inst);
    var convex_ok = false;
    if inst.meta_.x == KIND_CONVEX && inst.color.a * inst.params.y == 1.0 && (u32(inst.uv.y) & 1u) != 0u {
        let n = u32(inst.uv.x);
        let vi_c = min(corner_vi, n - 1u);
        let k = select((n - vi_c / 2u) % n, (vi_c + 1u) / 2u, (vi_c & 1u) == 1u);
        let prev = select(k - 1u, n - 1u, k == 0u);
        let next = select(k + 1u, 0u, k + 1u == n);
        let vp = get_vert(inst_index, prev);
        let vc = get_vert(inst_index, k);
        let vn = get_vert(inst_index, next);
        let e0 = vc - vp;
        let e1 = vn - vc;
        let n0 = vec2<f32>(e0.y, -e0.x) * inverseSqrt(dot(e0, e0));
        let n1 = vec2<f32>(e1.y, -e1.x) * inverseSqrt(dot(e1, e1));
        let r0 = dot(n0, vp) - (0.5 * (abs(n0.x) + abs(n0.y)) + 0.01);
        let r1 = dot(n1, vc) - (0.5 * (abs(n1.x) + abs(n1.y)) + 0.01);
        let det = n0.x * n1.y - n0.y * n1.x;
        let p_in = vec2<f32>(
            (r0 * n1.y - n0.y * r1) / det,
            (n0.x * r1 - r0 * n1.x) / det,
        );
        let ndc = (p_in - globals.origin) / globals.size * 2.0 - 1.0;
        out.position = vec4<f32>(ndc.x, -ndc.y, 0.0, 1.0);
        convex_ok = true;
    }
    if ellipse {
        var ndc: vec2<f32>;
        if tier == 0u {
            let d = sqrt(0.5);
            let polygon = array<vec2<f32>, 8>(
                vec2<f32>(1.0, 0.0), vec2<f32>(d, d),
                vec2<f32>(0.0, 1.0), vec2<f32>(-d, d),
                vec2<f32>(-1.0, 0.0), vec2<f32>(-d, -d),
                vec2<f32>(0.0, -1.0), vec2<f32>(d, -d),
            );
            let index = array<u32, 8>(0u, 1u, 7u, 2u, 6u, 3u, 5u, 4u)[corner_vi];
            let p = polygon[index] * max(ellipse_half, vec2<f32>(0.0));
            ndc = (apply(inst.affine, p) - globals.origin) / globals.size * 2.0 - 1.0;
        } else {
            // Zigzag order covers a regular n-gon as a strip.
            let n = 8u << tier;
            let k = select((n - vi / 2u) % n, (vi + 1u) / 2u, (vi & 1u) == 1u);
            let a = f32(k) * 6.283185307179586 / f32(n);
            let p = vec2<f32>(cos(a), sin(a)) * max(ellipse_half, vec2<f32>(0.0));
            ndc = (apply(inst.affine, p) - globals.origin) / globals.size * 2.0 - 1.0;
        }
        out.position = vec4<f32>(ndc.x, -ndc.y, 0.0, 1.0);
    }
    if rounded_oct {
        let hx = oct_half.x;
        let hy = oct_half.y;
        let cx = oct_cut.x;
        let cy = oct_cut.y;
        let polygon = array<vec2<f32>, 8>(
            vec2<f32>(cx, -hy), vec2<f32>(hx, -cy),
            vec2<f32>(hx, cy), vec2<f32>(cx, hy),
            vec2<f32>(-cx, hy), vec2<f32>(-hx, cy),
            vec2<f32>(-hx, -cy), vec2<f32>(-cx, -hy),
        );
        let index = array<u32, 8>(0u, 1u, 7u, 2u, 6u, 3u, 5u, 4u)[corner_vi];
        let ndc = (apply(inst.affine, polygon[index]) - globals.origin) / globals.size * 2.0 - 1.0;
        out.position = vec4<f32>(ndc.x, -ndc.y, 0.0, 1.0);
    }
    // Each index selects a distinct positive f32 depth starting at 0.125,
    // spaced eight ulps apart. GL's clip z runs [-1, 1]: naga remaps it as
    // z*2 - w in f32, where |z| near 0.75 quantises to 2^-24 — the index
    // spacing must exceed that quantum (here: 4 of them, landing on grid)
    // or neighbouring indices collapse and the replay's depth test fails.
    // Depths stay below 0.5 for 2^21 instances (below 1.0 for ~3.1M);
    // render/mod.rs's MAX_PASS_INSTANCES enforces the bound.
    out.position.z = bitcast<f32>(0x3e000000u + inst_index * 8u + select(0u, 4u, tier != 0u));
    if inst.color.a * inst.params.y != 1.0
        || (inst.meta_.x != KIND_SPAN && inst.meta_.x != KIND_FILL && inst.meta_.x != KIND_REGION && inst.meta_.x != KIND_CONVEX)
        || any(inst.bounds.xy >= inst.bounds.zw)
        || promoted
        || (inst.meta_.x == KIND_CONVEX && !convex_ok) {
        out.position = vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }
    return OpaqueOut(out.position, out.color.rgb);
}

fn partial_vertex_inner(vi: u32, ii: u32, skip_opaque_spans: bool) -> PartialOut {
    var out: VsOut;
    var inst: Instance;
    var depth_index = ii;
    // cell-buffer
    if vi >= 8u {
        let joined = join_gpu_instance(vi, ii);
        inst = joined.inst;
        depth_index = joined.anchor;
        out = instance_vertex(array<u32, 8>(0u, 1u, 2u, 5u, 5u, 5u, 5u, 5u)[joined.corner], joined.anchor, inst);
        out.cell_texel = joined.texel;
    } else {
    // cell-buffer
        out = quad_vertex(array<u32, 8>(0u, 1u, 2u, 5u, 5u, 5u, 5u, 5u)[vi], ii);
        inst = instances[ii];
    // cell-buffer
    }
    // cell-buffer
    out.position.z = select(0.0, bitcast<f32>(0x3e000000u + depth_index * 8u), skip_opaque_spans);
    let s = inst.shape;
    if inst.meta_.x == KIND_FILL && s.exponent == 2.0 && all(s.radii == vec4<f32>(s.half.x)) {
        let m = inst.affine[0];
        let r = vec2<f32>(s.half.x, s.half.x * s.aspect);
        let h = 0.5 * device_grad_scale(inst.affine) * vec2<f32>(abs(m.w) + abs(m.z), abs(m.y) + abs(m.x));
        // Bound the pixel in normalized ellipse space. Scaling each axis
        // by its own radius keeps the bound conservative without widening
        // the costly rim to the shortest radius on both axes.
        let margin = length(h / r);
        out.affine1.z = max(1.0 - margin, 0.0) * max(1.0 - margin, 0.0);
        out.affine1.w = (1.0 + margin) * (1.0 + margin);
    }
    if skip_opaque_spans && opaque_span(inst) {
        out.position = vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }
    var glyph_sub = out.shape_a.xy;
    var glyph_inv_scale = out.shape_a.z;
    var is_cell_buf = false;
    // cell-buffer
    if (out.meta_.w & 0x80000000u) != 0u {
        glyph_sub = vec2<f32>(0.0);
        glyph_inv_scale = 1.0;
        is_cell_buf = true;
    }
    // cell-buffer
    var partial_interior = out.shape_a.xy;
    if !is_cell_buf && out.meta_.x == KIND_GLYPH && glyph_inv_scale != 1.0 && glyph_sub.x == 0.0 && glyph_sub.y == 0.0 {
        partial_interior = vec2<f32>(1.0, 0.0);
    }
    let local = select(out.local, (out.device - out.cell.xy - glyph_sub) * glyph_inv_scale + cell_texel_origin(out.cell.zw, out.meta_.w), out.meta_.x == KIND_GLYPH);
    return PartialOut(
        out.position,
        local,
        out.instance,
        out.affine1.zw,
        // cell-buffer
        out.cell,
        out.cell_texel,
        partial_interior,
        vec2<u32>(out.meta_.x, out.meta_.w),
        // cell-buffer
    );
}

@vertex
fn vs_partial(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> PartialOut {
    return partial_vertex_inner(vi, ii, true);
}

fn partial_analytic_vertex(vi: u32, ii: u32, skip_opaque_spans: bool) -> PartialOut {
    if VARIANT != VARIANT_SHADOW && vi < 8u {
        let kind = instances[ii].meta_.x;
        if kind == KIND_CONVEX {
            let flags = u32(instances[ii].uv.y);
            var dev: vec2<f32>;
            if (flags & 1024u) != 0u {
                let n = u32(instances[ii].uv.x);
                let vi_c = min(vi, n - 1u);
                let k = select((n - vi_c / 2u) % n, (vi_c + 1u) / 2u, (vi_c & 1u) == 1u);
                let prev = select(k - 1u, n - 1u, k == 0u);
                let next = select(k + 1u, 0u, k + 1u == n);
                let vp = get_vert(ii, prev);
                let vc = get_vert(ii, k);
                let vn = get_vert(ii, next);
                let e0 = vc - vp;
                let e1 = vn - vc;
                let n0 = vec2<f32>(e0.y, -e0.x) * inverseSqrt(dot(e0, e0));
                let n1 = vec2<f32>(e1.y, -e1.x) * inverseSqrt(dot(e1, e1));
                let r0 = dot(n0, vp) + (0.5 * (abs(n0.x) + abs(n0.y)) + 0.02);
                let r1 = dot(n1, vc) + (0.5 * (abs(n1.x) + abs(n1.y)) + 0.02);
                let det = n0.x * n1.y - n0.y * n1.x;
                dev = vec2<f32>(
                    (r0 * n1.y - n0.y * r1) / det,
                    (n0.x * r1 - r0 * n1.x) / det,
                );
            } else {
                let corner = min(vi, 3u);
                let sx = f32(corner & 1u);
                let sy = f32(corner >> 1u);
                let b = instances[ii].bounds;
                let p = vec2<f32>(mix(b.x, b.z, sx), mix(b.y, b.w, sy));
                if (flags & 512u) != 0u {
                    let v0 = instances[ii].shape.half;
                    let v1 = vec2<f32>(instances[ii].shape.aspect, instances[ii].shape.exponent);
                    let e = v1 - v0;
                    let tan = e * inverseSqrt(max(dot(e, e), 1e-12));
                    let nor = vec2<f32>(-tan.y, tan.x);
                    dev = v0 + tan * p.x + nor * p.y;
                } else {
                    dev = p;
                }
            }
            let ndc = (dev - globals.origin) / globals.size * 2.0 - 1.0;
            let z = select(0.0, bitcast<f32>(0x3e000000u + ii * 8u), skip_opaque_spans);
            return PartialOut(
                vec4<f32>(ndc.x, -ndc.y, z, 1.0),
                vec2<f32>(0.0),
                ii,
                vec2<f32>(0.0),
                // cell-buffer
                vec4<f32>(0.0),
                0u,
                vec2<f32>(0.0),
                vec2<u32>(KIND_CONVEX, 0u),
                // cell-buffer
            );
        }
    }
    var out = partial_vertex_inner(vi, ii, skip_opaque_spans);
    if VARIANT == VARIANT_SHADOW || vi >= 8u {
        return out;
    }
    if instances[ii].meta_.x == KIND_FILL {
        let s = instances[ii].shape;
        if s.exponent == 2.0 && all(s.radii == vec4<f32>(s.half.x)) {
            let aff = instances[ii].affine;
            let m = aff[0];
            let det = abs(m.x * m.w - m.y * m.z);
            if det > 1e-12 {
                let margin = vec2<f32>(abs(m.w) + abs(m.z), abs(m.y) + abs(m.x)) / det + vec2<f32>(0.02);
                let t = 0.41421356; // tan(pi / 8) = sqrt(2) - 1
                let oct = array<vec2<f32>, 8>(
                    vec2<f32>(1.0, t), vec2<f32>(t, 1.0),
                    vec2<f32>(-t, 1.0), vec2<f32>(-1.0, t),
                    vec2<f32>(-1.0, -t), vec2<f32>(-t, -1.0),
                    vec2<f32>(t, -1.0), vec2<f32>(1.0, -t),
                );
                let index = array<u32, 8>(0u, 1u, 7u, 2u, 6u, 3u, 5u, 4u)[vi];
                let p = oct[index] * (s.half + margin);
                let ndc = (apply(aff, p) - globals.origin) / globals.size * 2.0 - 1.0;
                out.local = p;
                out.position = vec4<f32>(ndc.x, -ndc.y, out.position.z, 1.0);
            }
        }
    }
    return out;
}

// TriangleStrip (0..8) vertex stage for `CoveragePhase::PartialAnalytic`:
// emits a tight 1px-outset N-gon for analytic convex polygons (`uv.y & 1024`)
// and a circumscribed tangent octagon for ellipses, eliminating empty AABB
// corner fragments before `fs_partial_analytic`.
@vertex
fn vs_partial_analytic(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> PartialOut {
    return partial_analytic_vertex(vi, ii, true);
}

// Depth-free painter-order variant of `vs_partial_analytic` that keeps
// `KIND_SPAN` interiors active instead of delegating them to `vs_opaque`.
@vertex
fn vs_painter_analytic(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> PartialOut {
    return partial_analytic_vertex(vi, ii, false);
}

@fragment
fn fs_opaque(in: OpaqueOut) -> @location(0) vec4<f32> {
    return vec4<f32>(vec3<f32>(in.color), 1.0);
}

fn partial_body(in: PartialOut) -> vec4<f32> {
    let i = in.instance;
    var data: VsOut;
    data.local = in.local;
    var kind = instances[i].meta_.x;
    // cell-buffer
    // A buffer cell's origin, interior run and flag arrive as varyings:
    // `in.instance` is the draw's anchor, which carries none of the
    // stamps compute wrote per emitted instance (water-rs/waterui#3081).
    kind = in.cell_meta.x;
    data.cell = in.cell;
    data.cell_texel = in.cell_texel;
    data.shape_a = vec4<f32>(in.interior, 1.0, 0.0);
    data.meta_.w = in.cell_meta.y;
    // cell-buffer
    data.meta_.x = select(kind, KIND_GLYPH, kind == KIND_REGION);
    let paint_kind = instances[i].meta_.y;
    let raw_color = instances[i].color;
    data.meta_.y = paint_kind;
    if paint_kind == PAINT_TARGET_PREMULTIPLIED {
        data.color = Color(raw_color);
    } else {
        data.color = select(
            Color(vec4<f32>(0.0)),
            premultiplied_in_space(raw_color, globals.space),
            paint_kind == PAINT_SOLID,
        );
    }
    data.params.y = instances[i].params.y;
    if data.meta_.x != KIND_GLYPH && data.meta_.x != KIND_SPAN {
        let s = instances[i].shape;
        data.shape_a = vec4<f32>(s.half, s.aspect, s.exponent);
        data.shape_radii = s.radii;
        data.affine0 = instances[i].affine[0];
        if data.meta_.x == KIND_SHADOW {
            data.cell = vec4<f32>(0.0, 0.0, instances[i].uv.xy);
        }
    } else if paint_kind == PAINT_TARGET_PREMULTIPLIED {
        data.shape_radii = raw_color;
    }
    data.affine1 = vec4<f32>(0.0, 0.0, in.coverage);
    return fs_simple(data, true);
}

@fragment
fn fs_partial(in: PartialOut) -> @location(0) vec4<f32> {
    return partial_body(in);
}

// Register-light specialization of `fs_simple` for passes whose `KIND_FILL`
// instances are all axis-aligned sharp rectangles (`PASS_GENERAL_SHAPE == 0`):
// excludes `shape_coverage` / `sdf_sample` / `corner_coverage` (and its stack
// polygon array) so tile GPUs compile without register spill buffers.
fn fs_simple_rect_body(in: VsOut, classified: bool) -> vec4<f32> {
    var cov: f32;
    switch in.meta_.x {
        case KIND_SHADOW: {
            cov = shadow_mask_coverage(in);
        }
        case KIND_GLYPH: {
            // cell-buffer
            if (in.meta_.w & 0x80000000u) != 0u {
                var texel: vec2<i32>;
                if classified {
                    texel = vec2<i32>(floor(in.local));
                } else {
                    texel = vec2<i32>(floor(in.device - in.cell.xy)) + vec2<i32>(cell_texel_origin(in.cell.zw, in.meta_.w));
                }
                cov = path_cell_coverage(texel, in.cell.zw, in.cell_texel, in.shape_a.xy, in.meta_.w);
            } else {
            // cell-buffer
                let inv_scale = in.shape_a.z;
                let tex_pos = select((in.device - in.cell.xy - in.shape_a.xy) * inv_scale + in.cell.zw, in.local, classified);
                if in.shape_a.x == 0.0 && in.shape_a.y == 0.0 && inv_scale == 1.0 {
                    cov = textureLoad(atlas, vec2<i32>(floor(tex_pos)), 0).r;
                } else {
                    cov = textureSampleLevel(atlas, backdrop_sampler, tex_pos / vec2<f32>(textureDimensions(atlas)), 0.0).r;
                }
            // cell-buffer
            }
            // cell-buffer
        }
        case KIND_SPAN: {
            cov = 1.0;
        }
        default: {
            let sc = abs(vec2<f32>(in.affine0.x, in.affine0.w));
            let h = in.shape_a.xy * sc;
            let a = abs(in.local) * sc;
            let ov = max(vec2<f32>(0.0), min(a + vec2<f32>(0.5), h) - max(a - vec2<f32>(0.5), -h));
            cov = ov.x * ov.y;
        }
    }
    cov = clamp(cov, 0.0, 1.0) * in.params.y;
    if in.meta_.y == PAINT_TARGET_PREMULTIPLIED {
        return in.shape_radii * cov;
    }
    return vec4<f32>(in.color * ColorScalar(cov));
}

@fragment
fn fs_simple_rect(in: VsOut) -> @location(0) vec4<f32> {
    return fs_simple_rect_body(in, false);
}

// Register-light specialization of `fs_simple` for ranges whose `KIND_FILL`
// instances are axis-aligned sharp or circular rounded rectangles: excludes
// `lame_corner`, `corner_coverage`, and `ShapePlanes` so tile GPUs compile
// with high occupancy and no spill.
fn fs_simple_rrect(in: VsOut) -> vec4<f32> {
    var cov: f32;
    switch in.meta_.x {
        case KIND_SHADOW: {
            cov = shadow_mask_coverage(in);
        }
        case KIND_GLYPH: {
            // cell-buffer
            if (in.meta_.w & 0x80000000u) != 0u {
                let texel = vec2<i32>(floor(in.device - in.cell.xy)) + vec2<i32>(cell_texel_origin(in.cell.zw, in.meta_.w));
                cov = path_cell_coverage(texel, in.cell.zw, in.cell_texel, in.shape_a.xy, in.meta_.w);
            } else {
            // cell-buffer
                let inv_scale = in.shape_a.z;
                let tex_pos = (in.device - in.cell.xy - in.shape_a.xy) * inv_scale + in.cell.zw;
                if in.shape_a.x == 0.0 && in.shape_a.y == 0.0 && inv_scale == 1.0 {
                    cov = textureLoad(atlas, vec2<i32>(floor(tex_pos)), 0).r;
                } else {
                    cov = textureSampleLevel(atlas, backdrop_sampler, tex_pos / vec2<f32>(textureDimensions(atlas)), 0.0).r;
                }
            // cell-buffer
            }
            // cell-buffer
        }
        case KIND_SPAN: {
            cov = 1.0;
        }
        default: {
            let sc = abs(vec2<f32>(in.affine0.x, in.affine0.w));
            let a = abs(in.local) - in.shape_a.xy;
            let right = in.local.x > 0.0;
            let bottom = in.local.y > 0.0;
            let r = select(
                select(in.shape_radii.x, in.shape_radii.w, bottom),
                select(in.shape_radii.y, in.shape_radii.z, bottom),
                right,
            );
            let q = a + vec2<f32>(r);
            if r > 0.0 && q.x > 0.0 && q.y > 0.0 {
                let len = length(q);
                let normal = q / max(len, 1e-12);
                let det = sc.x * sc.y;
                let scale = select(1.0 / det, 0.0, det < 1e-12);
                cov = coverage_dir(len - r, vec2<f32>(sc.y * normal.x, sc.x * normal.y), scale, false, r);
            } else {
                let h = in.shape_a.xy * sc;
                let ap = abs(in.local) * sc;
                let ov = max(vec2<f32>(0.0), min(ap + vec2<f32>(0.5), h) - max(ap - vec2<f32>(0.5), -h));
                cov = ov.x * ov.y;
            }
        }
    }
    cov = clamp(cov, 0.0, 1.0) * in.params.y;
    if in.meta_.y == PAINT_TARGET_PREMULTIPLIED {
        return in.shape_radii * cov;
    }
    return vec4<f32>(in.color * ColorScalar(cov));
}

fn partial_body_rect(in: PartialOut) -> vec4<f32> {
    let i = in.instance;
    var data: VsOut;
    data.local = in.local;
    var kind = instances[i].meta_.x;
    // cell-buffer
    kind = in.cell_meta.x;
    data.cell = in.cell;
    data.cell_texel = in.cell_texel;
    data.shape_a = vec4<f32>(in.interior, 1.0, 0.0);
    data.meta_.w = in.cell_meta.y;
    // cell-buffer
    data.meta_.x = select(kind, KIND_GLYPH, kind == KIND_REGION);
    let paint_kind = instances[i].meta_.y;
    let raw_color = instances[i].color;
    data.meta_.y = paint_kind;
    if paint_kind == PAINT_TARGET_PREMULTIPLIED {
        data.color = Color(raw_color);
    } else {
        data.color = select(
            Color(vec4<f32>(0.0)),
            premultiplied_in_space(raw_color, globals.space),
            paint_kind == PAINT_SOLID,
        );
    }
    data.params.y = instances[i].params.y;
    if data.meta_.x != KIND_GLYPH && data.meta_.x != KIND_SPAN {
        let s = instances[i].shape;
        data.shape_a = vec4<f32>(s.half, s.aspect, s.exponent);
        data.affine0 = instances[i].affine[0];
        if data.meta_.x == KIND_SHADOW {
            data.shape_radii = s.radii;
            data.cell = vec4<f32>(0.0, 0.0, instances[i].uv.xy);
        }
    } else if paint_kind == PAINT_TARGET_PREMULTIPLIED {
        data.shape_radii = raw_color;
    }
    return fs_simple_rect_body(data, true);
}

@fragment
fn fs_partial_analytic_rect(in: PartialOut) -> @location(0) vec4<f32> {
    let i = in.instance;
    var kind = instances[i].meta_.x;
    // cell-buffer
    kind = in.cell_meta.x;
    // cell-buffer
    if kind == KIND_CONVEX {
        let p = in.position.xy + globals.attachment_origin;
        let cov = clamp(convex_eval(i, p).cov, 0.0, 1.0) * instances[i].params.y;
        return vec4<f32>(premultiplied_in_space(instances[i].color, globals.space) * ColorScalar(cov));
    }
    return partial_body_rect(in);
}

@fragment
fn fs_partial_analytic(in: PartialOut) -> @location(0) vec4<f32> {
    let i = in.instance;
    if VARIANT == VARIANT_SHADOW {
        let sigma = instances[i].params.x;
        let s = instances[i].shape;
        let cov = clamp(shadow(s, in.local, sigma), 0.0, 1.0) * instances[i].params.y;
        return vec4<f32>(premultiplied_in_space(instances[i].color, globals.space) * ColorScalar(cov));
    }
    var kind = instances[i].meta_.x;
    // cell-buffer
    kind = in.cell_meta.x;
    // cell-buffer
    if kind == KIND_CONVEX {
        let p = in.position.xy + globals.attachment_origin;
        let cov = clamp(convex_eval(i, p).cov, 0.0, 1.0) * instances[i].params.y;
        return vec4<f32>(premultiplied_in_space(instances[i].color, globals.space) * ColorScalar(cov));
    }
    return partial_body(in);
}

// The shadow kernel plus the same opacity/solid-colour tail.
fn fs_shadow(in: VsOut) -> vec4<f32> {
    let s = Shape(in.shape_a.xy, in.shape_a.z, in.shape_a.w, in.shape_radii);
    let cov = clamp(shadow(s, in.local, in.params.x), 0.0, 1.0) * in.params.y;
    return vec4<f32>(in.color * ColorScalar(cov));
}

fn glyph_coverage(in: VsOut) -> f32 {
    // cell-buffer
    if (in.meta_.w & 0x80000000u) != 0u {
        let texel = vec2<i32>(floor(in.device - in.cell.xy)) + vec2<i32>(cell_texel_origin(in.cell.zw, in.meta_.w));
        return path_cell_coverage(texel, in.cell.zw, in.cell_texel, in.shape_a.xy, in.meta_.w);
    }
    // cell-buffer
    let inv_scale = in.shape_a.z;
    let tex_pos = (in.device - in.cell.xy - in.shape_a.xy) * inv_scale + in.cell.zw;
    if in.shape_a.x == 0.0 && in.shape_a.y == 0.0 && inv_scale == 1.0 {
        return textureLoad(atlas, vec2<i32>(floor(tex_pos)), 0).r;
    }
    return textureSampleLevel(atlas, backdrop_sampler, tex_pos / vec2<f32>(textureDimensions(atlas)), 0.0).r;
}

fn plain_composite(in: VsOut, cov: f32) -> vec4<f32> {
    let flags = (in.meta_.w >> 24u) & 0xffu;
    let tspace = select(SPACE_LINEAR, SPACE_SRGB, (flags & FLAG_TEX_SRGB) != 0u);
    let coord = vec2<i32>(floor(in.device - inst_grad(in.instance).xy));
    return move_space(read_composite_source(coord), tspace, globals.space) * cov;
}
// non-effect

// full-fragment
fn fs_full(fragment: VsOut) -> vec4<f32> {
    // A device-space quad paints, clips and samples at its pixel, never at
    // a point interpolated across the quad.
    let in = device_quad_pixel(fragment);
    // The constants every fragment needs arrive as flat varyings; the
    // storage array is read only for kind-specific fields (inner, clip,
    // mask, gradient data).
    let i = in.instance;
    let s = Shape(in.shape_a.xy, in.shape_a.z, in.shape_a.w, in.shape_radii);
    let m = array<vec4<f32>, 2>(in.affine0, in.affine1);
    let flags = (in.meta_.w >> 24u) & 0xffu;
    var cov: f32;
    // Where the draw coverage is a signed-distance evaluation, its
    // boundary half-planes join the clip's and the joint draw∩clip pixel
    // area replaces the coverage product (#2933). Coverages without a
    // signed-distance edge — path cells, the shadow kernel — keep the
    // product.
    var planes: JointPlanes;
    var nplanes = 0u;
    var joint = true;
    // Share the outer distance graph across paint kinds so the driver
    // compiles it once instead of inlining it into each branch.
    var evaluate_shape = false;
    switch in.meta_.x {
        case KIND_STROKE_OFFSET: {
            evaluate_shape = true;
        }
        case KIND_STROKE_DIST: {
            let sample = sdf_sample(s, in.local, false);
            let d = sample.distance;
            let g = sample.gradient;
            let v = device_grad_vec(m, g.xy);
            let scale = device_grad_scale(m);
            let ramp = g.w > 0.0;
            let hw = in.params.x;
            cov = coverage_dir(d - hw, v, scale, ramp, select(g.z + hw, 0.0, g.z <= 0.0))
                - coverage_dir(d + hw, v, scale, ramp, select(max(g.z - hw, 0.0), 0.0, g.z <= 0.0));
            let det = m[0].x * m[0].w - m[0].y * m[0].z;
            let dv = v / det;
            planes[0] = vec3<f32>(d - hw, dv);
            planes[1] = vec3<f32>(-d - hw, -dv);
            nplanes = 2u;
        }
        case KIND_SHADOW: {
            let sigma = in.params.x;
            if sigma == 0.0 {
                cov = shadow_mask_coverage(in);
                joint = false;
            } else if sigma < 0.25 {
                evaluate_shape = true;
            } else {
                cov = shadow(s, in.local, sigma);
                joint = false;
            }
        }
        case KIND_GLYPH: {
            cov = glyph_coverage(in);
            joint = false;
        }
        case KIND_SPAN: {
            cov = 1.0;
        }
        case KIND_CONVEX: {
            let res = convex_eval(i, in.device);
            cov = res.cov;
            if res.nplanes == 0u && res.cov > 0.0 {
                nplanes = 0u;
            } else if res.nplanes == 1u {
                planes[0] = res.p0;
                nplanes = 1u;
            } else if res.nplanes == 2u {
                planes[0] = res.p0;
                planes[1] = res.p1;
                nplanes = 2u;
            } else {
                joint = false;
            }
        }
        case KIND_POLYLINE: {
            cov = polyline_coverage(i, in.device);
            joint = false;
        }
        default: {
            evaluate_shape = true;
        }
    }
    if evaluate_shape {
        let outer = shape_eval(s, in.local, m, false);
        cov = outer.cov;
        planes[nplanes] = outer.planes.p[0];
        nplanes += 1u;
        if outer.planes.n == 2u {
            planes[nplanes] = outer.planes.p[1];
            nplanes += 1u;
        }
        if in.meta_.x == KIND_STROKE_OFFSET && (flags & FLAG_HAS_INNER) != 0u {
            let inner = shape_eval(instances[i].inner, in.local, m, false);
            cov -= inner.cov;
            // Outside an inner corner is a union, not the intersection
            // this polygon clip expresses; only a single plane joins.
            if inner.planes.n == 1u {
                planes[nplanes] = -inner.planes.p[0];
                nplanes += 1u;
            } else {
                joint = false;
            }
        }
    }
    if joint && (flags & FLAG_HAS_CLIP) != 0u {
        let cp = clip_planes(in);
        for (var k = 0u; k < cp.n; k = k + 1u) {
            planes[nplanes + k] = cp.p[k];
        }
        cov = planes_coverage(planes, nplanes + cp.n) * mask_coverage(in);
    } else {
        cov *= clip_mask_coverage(in);
    }
    // union-stub
    if in.meta_.y == PAINT_BACKDROP && (flags & FLAG_UNION) != 0u {
        // A union member's instance clip carries the ancestors only; the
        // member's own coverage term is the ownership-weighted union
        // field `w_own · AA(field < outer)`, `outer` in params.x. The
        // record base and member index arrive bitcast in `uv.xy` — read
        // from `instances` storage, not a varying: the small u32s are
        // subnormals as f32 and could flush to zero.
        let base = bitcast<u32>(instances[i].uv.x);
        let ord = bitcast<u32>(instances[i].uv.y);
        member_field = union_field(base, ord, in.device);
        cov *= union_coverage(member_field, instances[i].params.x);
    }
    // union-stub
    // Coverage before the opacity multiply is the composite's clip coverage:
    // the destructive Porter-Duff branch antialiases the clip edge between
    // the backdrop and the blended result.
    let inside_cov = clamp(cov, 0.0, 1.0);
    cov = inside_cov * in.params.y;
    // generic-composite
    // A PAINT_TEXTURE instance samples a target texture: a plain member
    // sample (mode 0, no FLAG_BLEND_SRC) converts the texel into the
    // pass's space and blends over by fixed function; a composite blends
    // in the source texture's space — the mode in meta_.w bits 16-23,
    // Normal when FLAG_BLEND_SRC only marks a space crossing — reading
    // the backdrop explicitly (the pass runs the Replace pipeline).
    if in.meta_.y == PAINT_TEXTURE {
        let mode = (in.meta_.w >> 16u) & 0xffu;
        let tspace = select(SPACE_LINEAR, SPACE_SRGB, (flags & FLAG_TEX_SRGB) != 0u);
        let coord = vec2<i32>(floor(in.device - inst_grad(i).xy));
        if mode == 0u && (flags & FLAG_BLEND_SRC) == 0u {
            return plain_composite(in, cov);
        }
        if mode == 0u {
            let cs = read_composite_source(coord) * cov;
            if cs.a == 1.0 {
                return move_space(cs, tspace, globals.space);
            }
            let cb = read_composite_backdrop(coord);
            return composite_space(0u, tspace, cb, cs);
        }
        let cb = read_composite_backdrop(coord);
        if blend_is_destructive(mode) {
            // Destructive operators composite over the whole region: a
            // transparent source still writes over the backdrop.
            let cs = read_composite_source(coord) * in.params.y;
            return mix(cb, composite_space(mode, tspace, cb, cs), inside_cov);
        }
        let cs = read_composite_source(coord) * cov;
        return composite_space(mode, tspace, cb, cs);
    }
    if in.meta_.y == PAINT_BACKDROP {
        // The capture's reads return the linear working space whatever
        // space it stores: the effect evaluates there and the result
        // lands in globals.space.
        if (flags & FLAG_BLEND_SRC) != 0u {
            // The member blends in its group's space, unlike the pass's
            // storage (two spaces exist, so it is the other one): the
            // canvas comes from the backdrop copy at device origin
            // `color.yz`, the sample source-over in the member space,
            // the result written verbatim. An uncovered pixel keeps the
            // canvas untouched.
            let coord = vec2<i32>(floor(in.device - instances[i].color.yz));
            let cb = read_composite_backdrop(coord);
            if cov <= 0.0 {
                return cb;
            }
            let space = select(SPACE_SRGB, SPACE_LINEAR, globals.space == SPACE_SRGB);
            let cs = move_space(paint_backdrop(i, in.device) * cov, SPACE_LINEAR, space);
            let over = cs + move_space(cb, globals.space, space) * (1.0 - cs.a);
            return move_space(over, space, globals.space);
        }
        return move_space(paint_backdrop(i, in.device) * cov, SPACE_LINEAR, globals.space);
    }
    // generic-composite
    if in.meta_.y == PAINT_SOLID {
        return vec4<f32>(in.color * ColorScalar(cov));
    }
    return move_space(color_coverage(paint(i, in.meta_, in.color, in.local, in.device), cov), SPACE_LINEAR, globals.space);
}

// full-fragment
