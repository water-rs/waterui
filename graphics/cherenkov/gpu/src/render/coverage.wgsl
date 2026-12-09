// Batched GPU fill/stroke coverage — batched 16x4 tile-list + fused tile solver
// + linked per-pixel complex-edge integrator + per-pixel complex finalizer:
//   1. flatten / stroke_emit -> device segments + bbox
//   2. emit_fragments_direct (or bin + fragment_bins) -> batched per-16x4-tile linked list
//   3. prefix_strips -> single-pass word-bitscan active_tiles + tile seeds, self-cleans
//      tile_head/tile_delta, empty-tile solid spans
//   4. tile_solve_and_emit -> 1 thread/active 16x4 tile, solves k<=2 in place,
//      emits geometry & texels directly to arena, and rewrites k>=3 nodes in place with precomputed
//      line_key + tail-encoded pslot into 4-word complex_pix records
//   5. integrate_complex_edges -> 1 thread/fragment (exits immediately for k<=2), 0/1-split fast paths
//   6. finalize_complex_pixels -> 1 thread/complex pixel, computes left-wall once, patches arena atomically
//   7. finalize_headers -> arena block headers
// Zero var<workgroup> in all undashed fill/stroke kernels (full Metal passthrough).

const STRIP_H: u32 = 4u;
const TILE_W: u32 = 16u;
const FULL_RUN_MIN: u32 = 8u;
const PARTIAL_GAP_MAX: u32 = 8u;
const FLATTEN: f32 = 0.02;

const F_INF: f32 = 3.4e38;
const F_NINF: f32 = -3.4e38;

const NODE_WORDS: u32 = 6u;
const ACTIVE_TILE_WORDS: u32 = 6u;
const COMPLEX_PIX_WORDS: u32 = 4u;
const SEG_MASK: u32 = 0x00ffffffu;
// Complex-node flags (bits 24..31). Unmodified k<=2 nodes carry crossing_code
// in bits 30..31 (0, 1, or 2 — never 3), so `COMPLEX_TAG` uniquely identifies
// complex nodes with zero extra writes for k<=2 pixels.
const LEFT_IN_BIT: u32 = 0x01000000u;
const LEFT_OUT_BIT: u32 = 0x02000000u;
const HORIZ_BIT: u32 = 0x04000000u;
const UP_BIT: u32 = 0x08000000u;
const COMPLEX_TAG: u32 = 0xc0000000u;
const PATCHED_BIT: u32 = 0x80000000u;
const AREA_SCALE: f32 = 1048576.0;
const AREA_INV_SCALE: f32 = 9.5367431640625e-7; // 2^-20

struct Element {
    head: vec4<u32>,
    lo: vec4<f32>,
    hi: vec4<f32>,
}

struct GpuPath {
    atom: array<atomic<u32>, 8>,
    elem_base: u32,
    elem_count: u32,
    seg_base: u32,
    seg_count: u32,
    grid_base: u32,
    texel_base: u32,
    inst_base: u32,
    rule: u32,
    grid_w: u32,
    grid_h: u32,
    row_base: u32,
    strip_base: u32,
    affine: vec4<f32>,
    translate: vec2<f32>,
    clip_hi: vec2<f32>,
    tile_base: u32,
    bound_y: f32,
    rect_x: f32,
    rect_y: f32,
    rect_w: u32,
    rect_h: u32,
    clip_lo: vec2<f32>,
    stroke_base: u32,
    half_width: f32,
    miter_limit: f32,
    cap_word: u32,
    dash_base: u32,
    dash_entries: u32,
    dash_phase: vec2<u32>,
    stage_base: u32,
    continues: u32,
    origin_x: f32,
    origin_y: f32,
}

// 28 u32 words (112 bytes), matching `bindings::COVERAGE_GROUP0` binding 0.
struct Params {
    element_total: u32,
    row_total: u32,
    strip_total: u32,
    path_count: u32,
    tile_total: u32,
    // `work.words` offsets:
    nonempty_base: u32,
    tile_delta_base: u32,
    tile_head_base: u32,
    complex_area_base: u32,
    // `coverage` offsets:
    nodes_base: u32,
    bin_base: u32,
    active_tiles_base: u32,
    complex_pix_base: u32,
    _pad13: u32,
    _pad14: u32,
    _pad15: u32,
    _pad16: u32,
    _pad17: u32,
    // Compute stroker parameters:
    stroke_total: u32,
    dash_total: u32,
    dash_first: u32,
    dash_blocks: u32,
    scan_op: u32,
    dash_words_base: u32,
    scan_words_base: u32,
    staging_base: u32,
    list_base: u32,
    seg_total: u32,
}

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read> elements: array<Element>;
@group(0) @binding(2) var<storage, read_write> paths: array<GpuPath>;
@group(0) @binding(3) var<storage, read_write> segments: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read_write> coverage: array<u32>;
@group(0) @binding(5) var<storage, read_write> arena: array<atomic<u32>>;
@group(0) @binding(8) var<storage, read_write> args: array<u32, 15>;
struct Work {
    bin_count: atomic<u32>,
    fragment_count: atomic<u32>,
    active_tile_count: atomic<u32>,
    complex_pix_count: atomic<u32>,
    complex_edge_count: atomic<u32>,
    dash_fragments: u32,
    words: array<atomic<u32>>,
}
@group(0) @binding(6) var<storage, read_write> work: Work;

fn invocation(gid: vec3<u32>) -> u32 { return gid.x + gid.y * 16384u; }

fn ordered(value: f32) -> u32 {
    let bits = bitcast<u32>(value);
    return select(~bits, bits ^ 0x80000000u, (bits & 0x80000000u) == 0u);
}

fn unordered(value: u32) -> f32 {
    return bitcast<f32>(select(~value, value ^ 0x80000000u, (value & 0x80000000u) != 0u));
}

fn xf(pi: u32, pt: vec2<f32>) -> vec2<f32> {
    return vec2<f32>(
        paths[pi].affine.x * pt.x + paths[pi].affine.y * pt.y + paths[pi].translate.x,
        paths[pi].affine.z * pt.x + paths[pi].affine.w * pt.y + paths[pi].translate.y,
    );
}

fn cubic_at(p0: vec2<f32>, c0: vec2<f32>, c1: vec2<f32>, p1: vec2<f32>, t: f32) -> vec2<f32> {
    let u = 1.0 - t;
    return p0 * (u * u * u) + c0 * (3.0 * u * u * t) + c1 * (3.0 * u * t * t) + p1 * (t * t * t);
}

fn cubic_deriv(p0: vec2<f32>, c0: vec2<f32>, c1: vec2<f32>, p1: vec2<f32>, t: f32) -> vec2<f32> {
    let u = 1.0 - t;
    return 3.0 * (u * u * (c0 - p0) + 2.0 * u * t * (c1 - c0) + t * t * (p1 - c1));
}

fn grid_rect(pi: u32) -> vec4<f32> {
    let x0 = max(unordered(atomicLoad(&paths[pi].atom[0])) - 1.0, paths[pi].clip_lo.x);
    let y0 = max(unordered(atomicLoad(&paths[pi].atom[1])) - 1.0, paths[pi].clip_lo.y);
    let x1 = min(unordered(atomicLoad(&paths[pi].atom[2])) + 1.0, paths[pi].clip_hi.x);
    let y1 = min(unordered(atomicLoad(&paths[pi].atom[3])) + 1.0, paths[pi].clip_hi.y);
    let gx = floor(x0);
    let gy = floor(y0);
    // Clamp to the host-allocated grid dimensions: a 1-ULP f32 rounding overshoot
    // on an inflated integer bound (e.g. round-join trig) must not step past
    // `row_winding` or `tile_nonempty` in `work.words`.
    let w = min(max(ceil(x1) - gx, 0.0), f32(paths[pi].grid_w));
    let h = min(max(ceil(y1) - gy, 0.0), f32(paths[pi].grid_h));
    return vec4<f32>(gx, gy, w, h);
}

fn reduce_bbox(pi: u32, p: vec2<f32>) {
    let ox = ordered(p.x);
    let oy = ordered(p.y);
    if ox < atomicLoad(&paths[pi].atom[0]) { atomicMin(&paths[pi].atom[0], ox); }
    if oy < atomicLoad(&paths[pi].atom[1]) { atomicMin(&paths[pi].atom[1], oy); }
    if ox > atomicLoad(&paths[pi].atom[2]) { atomicMax(&paths[pi].atom[2], ox); }
    if oy > atomicLoad(&paths[pi].atom[3]) { atomicMax(&paths[pi].atom[3], oy); }
}

fn path_for_seg(si: u32) -> u32 {
    if params.path_count == 1u { return 0u; }
    var lo = 0u;
    var hi = params.path_count;
    while lo + 1u < hi {
        let mid = (lo + hi) >> 1u;
        if paths[mid].seg_base <= si { lo = mid; } else { hi = mid; }
    }
    return lo;
}

fn path_for_strip(si: u32) -> u32 {
    if params.path_count == 1u { return 0u; }
    var lo = 0u;
    var hi = params.path_count;
    while lo + 1u < hi {
        let mid = (lo + hi) >> 1u;
        if paths[mid].strip_base <= si { lo = mid; } else { hi = mid; }
    }
    return lo;
}

fn path_for_tile(ti: u32) -> u32 {
    if params.path_count == 1u { return 0u; }
    var lo = 0u;
    var hi = params.path_count;
    while lo + 1u < hi {
        let mid = (lo + hi) >> 1u;
        if paths[mid].tile_base <= ti { lo = mid; } else { hi = mid; }
    }
    return lo;
}

// ---- flatten ---------------------------------------------------------------

@compute @workgroup_size(64)
fn flatten(@builtin(global_invocation_id) gid: vec3<u32>) {
    let idx = invocation(gid);
    if idx >= params.element_total { return; }
    let el = elements[idx];
    let kind = el.head.x;
    let n = el.head.y;
    let pi = el.head.z;
    let slot = el.head.w;
    var prev = xf(pi, el.lo.xy);
    var bmin = prev;
    var bmax = prev;
    let seg_base = paths[pi].seg_base + slot;
    for (var i = 1u; i <= n; i += 1u) {
        let t = f32(i) / f32(n);
        var lp: vec2<f32>;
        if kind == 0u {
            lp = mix(el.lo.xy, el.hi.zw, t);
        } else if kind == 1u {
            let u = 1.0 - t;
            lp = el.lo.xy * (u * u) + el.lo.zw * (2.0 * u * t) + el.hi.zw * (t * t);
        } else {
            lp = cubic_at(el.lo.xy, el.lo.zw, el.hi.xy, el.hi.zw, t);
        }
        let pt = xf(pi, lp);
        segments[seg_base + i - 1u] = vec4<f32>(prev, pt);
        bmin = min(bmin, pt);
        bmax = max(bmax, pt);
        prev = pt;
    }
    reduce_bbox(pi, bmin);
    reduce_bbox(pi, bmax);
}

// ---- clipping --------------------------------------------------------------

fn clip_forward(s: vec4<f32>, lo: vec2<f32>, hi: vec2<f32>) -> vec4<f32> {
    let a = s.xy;
    let d = s.zw - a;
    var t0 = 0.0;
    var t1 = 1.0;
    var ux = F_INF;
    var vx = F_INF;
    if d.x == 0.0 {
        if a.x < lo.x || a.x > hi.x { return vec4<f32>(-2.0); }
    } else {
        ux = (lo.x - a.x) / d.x;
        vx = (hi.x - a.x) / d.x;
        t0 = max(t0, min(ux, vx));
        t1 = min(t1, max(ux, vx));
    }
    var uy = F_INF;
    var vy = F_INF;
    if d.y == 0.0 {
        if a.y < lo.y || a.y > hi.y { return vec4<f32>(-2.0); }
    } else {
        uy = (lo.y - a.y) / d.y;
        vy = (hi.y - a.y) / d.y;
        t0 = max(t0, min(uy, vy));
        t1 = min(t1, max(uy, vy));
    }
    if t1 <= t0 { return vec4<f32>(-2.0); }
    var start = clamp(a + d * t0, lo, hi);
    var end = clamp(a + d * t1, lo, hi);
    if d.x != 0.0 {
        if t0 == ux { start.x = lo.x; }
        if t0 == vx { start.x = hi.x; }
        if t1 == ux { end.x = lo.x; }
        if t1 == vx { end.x = hi.x; }
    }
    if d.y != 0.0 {
        if t0 == uy { start.y = lo.y; }
        if t0 == vy { start.y = hi.y; }
        if t1 == uy { end.y = lo.y; }
        if t1 == vy { end.y = hi.y; }
    }
    return vec4<f32>(start, end);
}

fn clip_piece(s: vec4<f32>, lo: vec2<f32>, hi: vec2<f32>) -> vec4<f32> {
    let reverse = s.x > s.z || (s.x == s.z && s.y > s.w);
    let result = clip_forward(select(s, s.zwxy, reverse), lo, hi);
    return select(result, result.zwxy, reverse);
}

fn row_col_range(piece: vec4<f32>, max_col: u32) -> vec2<u32> {
    let px_lo = min(piece.x, piece.z);
    let px_hi = max(piece.x, piece.z);
    let first = min(u32(floor(px_lo)), max_col);
    var last = min(u32(floor(px_hi)), max_col);
    if px_lo < px_hi && px_hi == f32(last) && last > first {
        last -= 1u;
    }
    return vec2<u32>(first, last);
}

// ---- Pass 2: batched per-16x4-tile linked-list fragment emission -----------

fn push_tile_fragment(
    slot: u32,
    pi: u32,
    tiles_per_strip: u32,
    si: u32,
    strip: u32,
    row_bits: u32,
    col: u32,
    local: vec4<f32>,
    owns: bool,
    crossing: u32,
    crossing_code: u32,
) {
    let tile_col = col >> 4u;
    let lc = col & 15u;
    let t = paths[pi].tile_base + strip * tiles_per_strip + tile_col;
    let old = atomicExchange(&work.words[params.tile_head_base + t], slot + 1u);
    let dst = params.nodes_base + slot * NODE_WORDS;
    let packed = (si & SEG_MASK)
        | (lc << 24u)
        | (row_bits << 28u)
        | (select(0u, crossing_code, owns) << 30u);
    coverage[dst] = old;
    coverage[dst + 1u] = packed;
    coverage[dst + 2u] = bitcast<u32>(local.x);
    coverage[dst + 3u] = bitcast<u32>(local.y);
    coverage[dst + 4u] = bitcast<u32>(local.z);
    coverage[dst + 5u] = bitcast<u32>(local.w);
    if owns {
        atomicAdd(&work.words[params.tile_delta_base + t * 4u + row_bits], crossing);
    }
    let nw = params.nonempty_base + (t >> 5u);
    let nb = 1u << (t & 31u);
    if (atomicLoad(&work.words[nw]) & nb) == 0u {
        atomicOr(&work.words[nw], nb);
    }
}

fn emit_segment_rows(pi: u32, si: u32, rect: vec4<f32>, row_start: u32, row_end: u32) {
    let s = segments[si];
    let ab = vec4<f32>(s.xy - rect.xy, s.zw - rect.xy);
    let min_y = min(ab.y, ab.w);
    let max_y = max(ab.y, ab.w);
    let max_col = u32(rect.z) - 1u;
    let tiles_per_strip = (paths[pi].grid_w + 15u) >> 4u;
    let a = ab.xy;
    let b = ab.zw;
    let d = b - a;
    let crossing = bitcast<u32>(select(-1i, 1i, d.y > 0.0));
    let crossing_code = select(2u, 1u, d.y > 0.0);

    // Fast path: segment spans a single row (common for short stroke chords).
    if row_start + 1u == row_end {
        let row = row_start;
        let y = f32(row);
        if max_y < y || min_y >= y + 1.0 { return; }
        let crosses = y >= min_y && y < max_y;
        var claimed = !crosses;
        let piece = clip_piece(ab, vec2<f32>(0.0, y), vec2<f32>(rect.z, y + 1.0));
        if piece.x != -2.0 {
            let rng = row_col_range(piece, max_col);
            let strip = row >> 2u;
            let row_bits = row & 3u;
            if rng.x == rng.y {
                let col = rng.x;
                let origin = vec2<f32>(f32(col), y);
                var clipped: vec4<f32>;
                if min(piece.x, piece.z) >= origin.x && max(piece.x, piece.z) <= origin.x + 1.0 {
                    clipped = piece;
                } else {
                    clipped = clip_piece(piece, origin, origin + vec2<f32>(1.0));
                }
                if clipped.x != -2.0 {
                    let local = clipped - vec4<f32>(origin, origin);
                    let owns = !claimed && local.y != local.w && (local.y == 0.0 || local.w == 0.0);
                    claimed = claimed || owns;
                    let slot = atomicAdd(&work.fragment_count, 1u);
                    push_tile_fragment(slot, pi, tiles_per_strip, si, strip, row_bits, col, local, owns, crossing, crossing_code);
                }
            } else {
                var n = 0u;
                for (var col = rng.x; col <= rng.y; col += 1u) {
                    let origin = vec2<f32>(f32(col), y);
                    if clip_piece(piece, origin, origin + vec2<f32>(1.0)).x != -2.0 {
                        n += 1u;
                    }
                }
                if n > 0u {
                    var slot = atomicAdd(&work.fragment_count, n);
                    for (var col = rng.x; col <= rng.y; col += 1u) {
                        let origin = vec2<f32>(f32(col), y);
                        let clipped = clip_piece(piece, origin, origin + vec2<f32>(1.0));
                        if clipped.x == -2.0 { continue; }
                        let local = clipped - vec4<f32>(origin, origin);
                        let owns = !claimed && local.y != local.w && (local.y == 0.0 || local.w == 0.0);
                        claimed = claimed || owns;
                        push_tile_fragment(slot, pi, tiles_per_strip, si, strip, row_bits, col, local, owns, crossing, crossing_code);
                        slot += 1u;
                    }
                }
            }
        }
        if !claimed {
            let reverse = a.x > b.x || (a.x == b.x && a.y > b.y);
            let origin = select(a, b, reverse);
            let direction = select(d, -d, reverse);
            let x = origin.x + direction.x * ((y - origin.y) / direction.y);
            if x < 0.0 || (piece.x != -2.0 && min(piece.x, piece.z) == 0.0) {
                atomicAdd(&work.words[paths[pi].row_base + row], crossing);
            }
        }
        return;
    }

    // Multi-row path: batch one `atomicAdd(&work.fragment_count, total)` per segment.
    var total = 0u;
    for (var row = row_start; row < row_end; row += 1u) {
        let y = f32(row);
        if max_y < y || min_y >= y + 1.0 { continue; }
        let piece = clip_piece(ab, vec2<f32>(0.0, y), vec2<f32>(rect.z, y + 1.0));
        if piece.x == -2.0 { continue; }
        let rng = row_col_range(piece, max_col);
        if rng.x == rng.y {
            let origin = vec2<f32>(f32(rng.x), y);
            if (min(piece.x, piece.z) >= origin.x && max(piece.x, piece.z) <= origin.x + 1.0)
                || clip_piece(piece, origin, origin + vec2<f32>(1.0)).x != -2.0 {
                total += 1u;
            }
        } else {
            for (var col = rng.x; col <= rng.y; col += 1u) {
                let origin = vec2<f32>(f32(col), y);
                if clip_piece(piece, origin, origin + vec2<f32>(1.0)).x != -2.0 {
                    total += 1u;
                }
            }
        }
    }

    var slot = 0u;
    if total > 0u {
        slot = atomicAdd(&work.fragment_count, total);
    }

    for (var row = row_start; row < row_end; row += 1u) {
        let y = f32(row);
        let crosses = y >= min_y && y < max_y;
        var claimed = !crosses;
        if max_y < y || min_y >= y + 1.0 { continue; }
        var piece = vec4<f32>(-2.0);
        if total > 0u {
            piece = clip_piece(ab, vec2<f32>(0.0, y), vec2<f32>(rect.z, y + 1.0));
            if piece.x != -2.0 {
                let rng = row_col_range(piece, max_col);
                let strip = row >> 2u;
                let row_bits = row & 3u;
                if rng.x == rng.y {
                    let col = rng.x;
                    let origin = vec2<f32>(f32(col), y);
                    var clipped: vec4<f32>;
                    if min(piece.x, piece.z) >= origin.x && max(piece.x, piece.z) <= origin.x + 1.0 {
                        clipped = piece;
                    } else {
                        clipped = clip_piece(piece, origin, origin + vec2<f32>(1.0));
                    }
                    if clipped.x != -2.0 {
                        let local = clipped - vec4<f32>(origin, origin);
                        let owns = !claimed && local.y != local.w && (local.y == 0.0 || local.w == 0.0);
                        claimed = claimed || owns;
                        push_tile_fragment(slot, pi, tiles_per_strip, si, strip, row_bits, col, local, owns, crossing, crossing_code);
                        slot += 1u;
                    }
                } else {
                    for (var col = rng.x; col <= rng.y; col += 1u) {
                        let origin = vec2<f32>(f32(col), y);
                        let clipped = clip_piece(piece, origin, origin + vec2<f32>(1.0));
                        if clipped.x == -2.0 { continue; }
                        let local = clipped - vec4<f32>(origin, origin);
                        let owns = !claimed && local.y != local.w && (local.y == 0.0 || local.w == 0.0);
                        claimed = claimed || owns;
                        push_tile_fragment(slot, pi, tiles_per_strip, si, strip, row_bits, col, local, owns, crossing, crossing_code);
                        slot += 1u;
                    }
                }
            }
        }
        if !claimed {
            let reverse = a.x > b.x || (a.x == b.x && a.y > b.y);
            let origin = select(a, b, reverse);
            let direction = select(d, -d, reverse);
            let x = origin.x + direction.x * ((y - origin.y) / direction.y);
            if x < 0.0 || (piece.x != -2.0 && min(piece.x, piece.z) == 0.0) {
                atomicAdd(&work.words[paths[pi].row_base + row], crossing);
            }
        }
    }
}

@compute @workgroup_size(64)
fn emit_fragments_direct(@builtin(global_invocation_id) gid: vec3<u32>) {
    let si = invocation(gid);
    if si >= params.seg_total { return; }
    let pi = path_for_seg(si);
    if paths[pi].dash_entries != 0u || si >= paths[pi].seg_base + paths[pi].seg_count { return; }
    let rect = grid_rect(pi);
    if rect.z == 0.0 || rect.w == 0.0 { return; }
    let s = segments[si];
    let lo = max(min(s.y, s.w) - rect.y, 0.0);
    let hi = min(max(s.y, s.w) - rect.y, rect.w);
    if hi < lo || lo >= rect.w || hi < 0.0 { return; }
    let row_start = u32(floor(lo));
    let row_end = min(u32(floor(hi)) + 1u, u32(rect.w));
    emit_segment_rows(pi, si, rect, row_start, row_end);
}

// ---- strip binning fallback for tall segments and dashed strokes -----------

@compute @workgroup_size(64)
fn bin(@builtin(global_invocation_id) gid: vec3<u32>) {
    let base_si = invocation(gid) * 8u;
    if base_si >= params.seg_total { return; }
    let end_si = min(base_si + 8u, params.seg_total);
    var total = 0u;
    for (var si = base_si; si < end_si; si += 1u) {
        let pi = path_for_seg(si);
        if paths[pi].dash_entries != 0u || si >= paths[pi].seg_base + paths[pi].seg_count { continue; }
        let rect = grid_rect(pi);
        if rect.z == 0.0 || rect.w == 0.0 { continue; }
        let s = segments[si];
        let lo = max(min(s.y, s.w) - rect.y, 0.0);
        let hi = min(max(s.y, s.w) - rect.y, rect.w);
        if hi < lo || lo >= rect.w || hi < 0.0 { continue; }
        let first_strip = u32(floor(lo / 4.0));
        let last_strip = min(u32(floor(hi / 4.0)), (u32(rect.w) - 1u) / 4u);
        total += last_strip - first_strip + 1u;
    }
    if total == 0u { return; }
    var slot = atomicAdd(&work.bin_count, total);
    for (var si = base_si; si < end_si; si += 1u) {
        let pi = path_for_seg(si);
        if paths[pi].dash_entries != 0u || si >= paths[pi].seg_base + paths[pi].seg_count { continue; }
        let rect = grid_rect(pi);
        if rect.z == 0.0 || rect.w == 0.0 { continue; }
        let s = segments[si];
        let lo = max(min(s.y, s.w) - rect.y, 0.0);
        let hi = min(max(s.y, s.w) - rect.y, rect.w);
        if hi < lo || lo >= rect.w || hi < 0.0 { continue; }
        let first_strip = u32(floor(lo / 4.0));
        let last_strip = min(u32(floor(hi / 4.0)), (u32(rect.w) - 1u) / 4u);
        for (var strip = first_strip; strip <= last_strip; strip += 1u) {
            let base = params.bin_base + slot * 3u;
            coverage[base] = pi;
            coverage[base + 1u] = si;
            coverage[base + 2u] = strip;
            slot += 1u;
        }
    }
}

fn bin_segments(pi: u32, first: u32, count: u32) {
    let rect = grid_rect(pi);
    if rect.z == 0.0 || rect.w == 0.0 { return; }
    let max_strip = (u32(rect.w) - 1u) / 4u;
    var total = 0u;
    for (var k = 0u; k < count; k += 1u) {
        let s = segments[first + k];
        let lo = max(min(s.y, s.w) - rect.y, 0.0);
        let hi = min(max(s.y, s.w) - rect.y, rect.w);
        if hi < lo || lo >= rect.w || hi < 0.0 { continue; }
        let first_strip = u32(floor(lo / 4.0));
        let last_strip = min(u32(floor(hi / 4.0)), max_strip);
        total += last_strip - first_strip + 1u;
    }
    if total == 0u { return; }
    var slot = atomicAdd(&work.bin_count, total);
    for (var k = 0u; k < count; k += 1u) {
        let si = first + k;
        let s = segments[si];
        let lo = max(min(s.y, s.w) - rect.y, 0.0);
        let hi = min(max(s.y, s.w) - rect.y, rect.w);
        if hi < lo || lo >= rect.w || hi < 0.0 { continue; }
        let first_strip = u32(floor(lo / 4.0));
        let last_strip = min(u32(floor(hi / 4.0)), max_strip);
        for (var strip = first_strip; strip <= last_strip; strip += 1u) {
            let base = params.bin_base + slot * 3u;
            coverage[base] = pi;
            coverage[base + 1u] = si;
            coverage[base + 2u] = strip;
            slot += 1u;
        }
    }
}

@compute @workgroup_size(64)
fn fragment_bins(@builtin(global_invocation_id) gid: vec3<u32>) {
    let bin_idx = invocation(gid);
    if bin_idx >= atomicLoad(&work.bin_count) { return; }
    let base = params.bin_base + bin_idx * 3u;
    let pi = coverage[base];
    let si = coverage[base + 1u];
    let strip = coverage[base + 2u];
    let rect = grid_rect(pi);
    let row_start = strip * 4u;
    let row_end = min(row_start + 4u, u32(rect.w));
    emit_segment_rows(pi, si, rect, row_start, row_end);
}

// ---- indirect dispatch helpers ---------------------------------------------

fn write_workgroup_args(base: u32, groups: u32) {
    args[base] = min(groups, 256u);
    args[base + 1u] = (groups + 255u) / 256u;
    args[base + 2u] = 1u;
}

fn write_dispatch_args(base: u32, count: u32) {
    write_workgroup_args(base, (count + 63u) / 64u);
}

@compute @workgroup_size(64)
fn prepare_dispatch(@builtin(local_invocation_index) lane: u32) {
    if lane != 0u { return; }
    write_dispatch_args(0u, atomicLoad(&work.bin_count));
}

@compute @workgroup_size(64)
fn prepare_tiles(@builtin(local_invocation_index) lane: u32) {
    if lane != 0u { return; }
    write_dispatch_args(3u, atomicLoad(&work.active_tile_count));
}

@compute @workgroup_size(64)
fn prepare_complex(@builtin(local_invocation_index) lane: u32) {
    if lane != 0u { return; }
    let cx_pix = atomicLoad(&work.complex_pix_count);
    let edge_threads = select(0u, atomicLoad(&work.fragment_count), cx_pix > 0u);
    write_dispatch_args(0u, edge_threads);
    write_dispatch_args(6u, cx_pix);
}

// ---- geometry emission helpers ---------------------------------------------

fn emit_geometry(pi: u32, slot: u32, bounds: vec4<f32>, texel: u32, interior: u32) {
    let dst = paths[pi].inst_base + slot * 3u;
    let x0 = u32(bounds.x - paths[pi].origin_x);
    let x1 = u32(bounds.z - paths[pi].origin_x);
    let y0 = u32(bounds.y - paths[pi].origin_y);
    let sh = u32(bounds.w - bounds.y) - 1u;
    let int_s = interior & 31u;
    let int_e = (interior >> 16u) & 31u;
    atomicStore(&arena[dst], x0 | (x1 << 16u));
    atomicStore(&arena[dst + 1u], y0 | (sh << 16u) | (int_s << 18u) | (int_e << 23u));
    atomicStore(&arena[dst + 2u], texel);
}

fn inside(winding: i32, rule: u32) -> f32 {
    if rule == 0u { return select(0.0, 1.0, winding != 0i); }
    return f32(u32(winding) & 1u);
}

fn inside_bit(winding: u32, rule: u32) -> u32 {
    if rule == 0u { return select(0u, 1u, winding != 0u); }
    return winding & 1u;
}

fn pack_seed_cov(seed: vec4<i32>, sh: u32, rule: u32) -> u32 {
    var p = select(0u, 255u, inside(seed.x, rule) != 0.0);
    if sh > 1u { p |= select(0u, 255u, inside(seed.y, rule) != 0.0) << 8u; }
    if sh > 2u { p |= select(0u, 255u, inside(seed.z, rule) != 0.0) << 16u; }
    if sh > 3u { p |= select(0u, 255u, inside(seed.w, rule) != 0.0) << 24u; }
    return p;
}

fn empty_inside_mask(w0: u32, w1: u32, w2: u32, w3: u32, sh: u32, rule: u32) -> u32 {
    var m = inside_bit(w0, rule);
    if sh > 1u { m |= inside_bit(w1, rule) << 1u; }
    if sh > 2u { m |= inside_bit(w2, rule) << 2u; }
    if sh > 3u { m |= inside_bit(w3, rule) << 3u; }
    return m;
}

fn count_empty_spans(mask: u32) -> u32 {
    return countOneBits(mask & ~(mask << 1u));
}

fn emit_empty_spans_at(
    pi: u32,
    slot_in: u32,
    rect: vec4<f32>,
    x0: u32,
    x1: u32,
    sy: u32,
    mask: u32,
) -> u32 {
    var slot = slot_in;
    var r = 0u;
    while r < 4u {
        if (mask & (1u << r)) == 0u {
            r += 1u;
            continue;
        }
        var r_end = r + 1u;
        while r_end < 4u && (mask & (1u << r_end)) != 0u {
            r_end += 1u;
        }
        let b = vec4<f32>(
            rect.x + f32(x0),
            rect.y + f32(sy + r),
            rect.x + f32(x1),
            rect.y + f32(sy + r_end),
        );
        emit_geometry(pi, slot, b, 0xffffffffu, 0u);
        slot += 1u;
        r = r_end;
    }
    return slot;
}

// ---- Pass 3: prefix 16x4 tiles per strip (self-cleans tile_delta & tile_head) ---

@compute @workgroup_size(32)
fn prefix_strips(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.x + gid.y * 8192u;
    if i >= params.strip_total { return; }
    let pi = path_for_strip(i);
    let strip = i - paths[pi].strip_base;
    let rect = grid_rect(pi);
    let width = u32(rect.z);
    let height = u32(rect.w);
    let sy = strip * 4u;
    if width == 0u || sy >= height { return; }

    let sh = min(4u, height - sy);
    let rule = paths[pi].rule;
    let tiles_per_strip = (paths[pi].grid_w + 15u) >> 4u;
    let active_tiles_in_strip = (width + 15u) >> 4u;
    let tile_row_base = paths[pi].tile_base + strip * tiles_per_strip;

    let rbase = paths[pi].row_base + sy;
    var w0 = atomicLoad(&work.words[rbase]);
    var w1 = 0u;
    var w2 = 0u;
    var w3 = 0u;
    if sh > 1u { w1 = atomicLoad(&work.words[rbase + 1u]); }
    if sh > 2u { w2 = atomicLoad(&work.words[rbase + 2u]); }
    if sh > 3u { w3 = atomicLoad(&work.words[rbase + 3u]); }

    // Count active tiles from the nonempty bitset alone (1 atomicLoad per 32
    // tiles, zero tile_delta reads).
    var active_cnt = 0u;
    var tc = 0u;
    while tc < active_tiles_in_strip {
        let t = tile_row_base + tc;
        let bit_off = t & 31u;
        let avail = min(32u - bit_off, active_tiles_in_strip - tc);
        let word = atomicLoad(&work.words[params.nonempty_base + (t >> 5u)]);
        let mask = 0xffffffffu >> (32u - avail);
        active_cnt += countOneBits((word >> bit_off) & mask);
        tc += avail;
    }

    if active_cnt == 0u {
        let m = empty_inside_mask(w0, w1, w2, w3, sh, rule);
        if m != 0u {
            let s = count_empty_spans(m);
            let slot = atomicAdd(&paths[pi].atom[4], s);
            _ = emit_empty_spans_at(pi, slot, rect, 0u, width, sy, m);
        }
        return;
    }

    var tile_slot = atomicAdd(&work.active_tile_count, active_cnt);

    // Single pass: jump directly between active tiles via countTrailingZeros,
    // self-clean tile_head & tile_delta once, and emit interior empty spans inline.
    // Keep row windings in scalars rather than dynamically indexed `vec4<u32>`
    // locals (Mali-G715 Vulkan miscompiles dynamic vector access + copy).
    var prev_end_tc = 0u;
    tc = 0u;
    while tc < active_tiles_in_strip {
        let t0 = tile_row_base + tc;
        let bit_off = t0 & 31u;
        let avail = min(32u - bit_off, active_tiles_in_strip - tc);
        let word = atomicLoad(&work.words[params.nonempty_base + (t0 >> 5u)]);
        let mask = 0xffffffffu >> (32u - avail);
        var bits = (word >> bit_off) & mask;
        while bits != 0u {
            let step = countTrailingZeros(bits);
            bits &= bits - 1u;
            let cur_tc = tc + step;
            if cur_tc > prev_end_tc {
                let m = empty_inside_mask(w0, w1, w2, w3, sh, rule);
                if m != 0u {
                    let s = count_empty_spans(m);
                    let slot = atomicAdd(&paths[pi].atom[4], s);
                    _ = emit_empty_spans_at(pi, slot, rect, prev_end_tc * 16u, cur_tc * 16u, sy, m);
                }
            }
            let t = tile_row_base + cur_tc;
            let head = atomicExchange(&work.words[params.tile_head_base + t], 0u);
            let at_base = params.active_tiles_base + tile_slot * ACTIVE_TILE_WORDS;
            coverage[at_base] = t;
            coverage[at_base + 1u] = head;
            let dbase = params.tile_delta_base + t * 4u;
            coverage[at_base + 2u] = w0;
            coverage[at_base + 3u] = w1;
            coverage[at_base + 4u] = w2;
            coverage[at_base + 5u] = w3;
            w0 += atomicExchange(&work.words[dbase], 0u);
            w1 += atomicExchange(&work.words[dbase + 1u], 0u);
            w2 += atomicExchange(&work.words[dbase + 2u], 0u);
            w3 += atomicExchange(&work.words[dbase + 3u], 0u);
            tile_slot += 1u;
            prev_end_tc = cur_tc + 1u;
        }
        tc += avail;
    }
    if prev_end_tc < active_tiles_in_strip {
        let m = empty_inside_mask(w0, w1, w2, w3, sh, rule);
        if m != 0u {
            let s = count_empty_spans(m);
            let slot = atomicAdd(&paths[pi].atom[4], s);
            _ = emit_empty_spans_at(pi, slot, rect, prev_end_tc * 16u, width, sy, m);
        }
    }
}

// ---- analytic cell integration ---------------------------------------------

fn load_node_local(u: u32) -> vec4<f32> {
    let base = params.nodes_base + u * NODE_WORDS + 2u;
    return vec4<f32>(
        bitcast<f32>(coverage[base]),
        bitcast<f32>(coverage[base + 1u]),
        bitcast<f32>(coverage[base + 2u]),
        bitcast<f32>(coverage[base + 3u]),
    );
}

fn line_key(s: vec4<f32>) -> vec2<f32> {
    let slope = (s.z - s.x) / (s.w - s.y);
    return vec2<f32>(s.x - s.y * slope, s.x + (1.0 - s.y) * slope);
}

struct Order {
    above: u32,
    below: u32,
    swap: f32,
}

fn order_seg(seg: u32, key: vec2<f32>, other_seg: u32, other_key: vec2<f32>) -> Order {
    let tie = other_seg < seg;
    let top = select(
        other_key.x < key.x,
        other_key.y < key.y || (other_key.y == key.y && tie),
        other_key.x == key.x,
    );
    let bottom = select(
        other_key.y < key.y,
        other_key.x < key.x || (other_key.x == key.x && tie),
        other_key.y == key.y,
    );
    var swap = F_INF;
    if top != bottom {
        let first = select(key, other_key, tie);
        let second = select(other_key, key, tie);
        let g0 = second.x - first.x;
        let g1 = second.y - first.y;
        swap = g0 / (g0 - g1);
    }
    return Order(select(0u, 1u, top), select(0u, 1u, bottom), swap);
}

fn cell_area_1(e: vec4<f32>, seed: i32, rule: u32) -> f32 {
    let has_in = e.x == 0.0 && e.y > 0.0;
    let has_out = e.z == 0.0 && e.w > 0.0;
    var area: f32;
    if !has_in && !has_out {
        area = inside(seed, rule);
    } else if has_in && !has_out {
        area = inside(seed, rule) * e.y + inside(seed - 1i, rule) * (1.0 - e.y);
    } else if !has_in && has_out {
        area = inside(seed, rule) * e.w + inside(seed + 1i, rule) * (1.0 - e.w);
    } else {
        let ya = min(e.y, e.w);
        let yb = max(e.y, e.w);
        let w_mid = seed + select(-1i, 1i, e.w < e.y);
        area = inside(seed, rule) * (1.0 - (yb - ya)) + inside(w_mid, rule) * (yb - ya);
    }
    let dy = e.w - e.y;
    if dy != 0.0 {
        let mid_x = 0.5 * (e.x + e.z);
        let mid_y = 0.5 * (e.y + e.w);
        var w = seed;
        if has_in && e.y <= mid_y { w -= 1i; }
        if has_out && e.w <= mid_y { w += 1i; }
        let transition = select(-1i, 1i, dy > 0.0);
        let change = inside(w + transition, rule) - inside(w, rule);
        area += change * (1.0 - mid_x) * abs(dy);
    }
    return clamp(area, 0.0, 1.0);
}

fn edge_contrib_2(
    e: vec4<f32>,
    seg: u32,
    o: vec4<f32>,
    other_seg: u32,
    seed: i32,
    rule: u32,
) -> f32 {
    let a = e.xy;
    let d = e.zw - a;
    if d.y == 0.0 { return 0.0; }
    let lkey = line_key(e);
    let e_min_y = min(a.y, e.w);
    let e_max_y = max(a.y, e.w);
    let transition = select(-1i, 1i, d.y > 0.0);
    let o_min_y = min(o.y, o.w);
    let o_max_y = max(o.y, o.w);
    var split_t = 1.0;
    var has_ord = false;
    var ord = Order(0u, 0u, F_INF);
    if o_max_y > e_min_y && o_min_y < e_max_y {
        if o.y == o.w {
            let x = lkey.x + (lkey.y - lkey.x) * o.y;
            if x >= min(o.x, o.z) && x <= max(o.x, o.z) {
                let hit = (o.y - a.y) / d.y;
                if hit > 0.0 && hit < 1.0 { split_t = hit; }
            }
        } else {
            ord = order_seg(seg, lkey, other_seg, line_key(o));
            has_ord = true;
            if ord.swap != F_INF {
                let hit = (ord.swap - a.y) / d.y;
                if hit > 0.0 && hit < 1.0 { split_t = hit; }
            }
        }
    }
    let o_wind = select(-1i, 1i, o.w > o.y);
    var area = 0.0;
    {
        let mid = a + d * (0.5 * split_t);
        var w = seed;
        if e.x == 0.0 && e.y > 0.0 && e.y <= mid.y { w -= 1i; }
        if e.z == 0.0 && e.w > 0.0 && e.w <= mid.y { w += 1i; }
        if o.x == 0.0 && o.y > 0.0 && o.y <= mid.y { w -= 1i; }
        if o.z == 0.0 && o.w > 0.0 && o.w <= mid.y { w += 1i; }
        if has_ord && mid.y >= o_min_y && mid.y < o_max_y {
            if select(ord.below, ord.above, mid.y < ord.swap) != 0u {
                w += o_wind;
            }
        }
        let change = inside(w + transition, rule) - inside(w, rule);
        area += change * (1.0 - mid.x) * abs(d.y) * split_t;
    }
    if split_t < 1.0 {
        let mid = a + d * (0.5 * (split_t + 1.0));
        var w = seed;
        if e.x == 0.0 && e.y > 0.0 && e.y <= mid.y { w -= 1i; }
        if e.z == 0.0 && e.w > 0.0 && e.w <= mid.y { w += 1i; }
        if o.x == 0.0 && o.y > 0.0 && o.y <= mid.y { w -= 1i; }
        if o.z == 0.0 && o.w > 0.0 && o.w <= mid.y { w += 1i; }
        if has_ord && mid.y >= o_min_y && mid.y < o_max_y {
            if select(ord.below, ord.above, mid.y < ord.swap) != 0u {
                w += o_wind;
            }
        }
        let change = inside(w + transition, rule) - inside(w, rule);
        area += change * (1.0 - mid.x) * abs(d.y) * (1.0 - split_t);
    }
    return area;
}

fn cell_area_2(e0: vec4<f32>, seg0: u32, e1: vec4<f32>, seg1: u32, seed: i32, rule: u32) -> f32 {
    var area: f32;
    let has_left = (e0.x == 0.0 && e0.y > 0.0) || (e0.z == 0.0 && e0.w > 0.0)
        || (e1.x == 0.0 && e1.y > 0.0) || (e1.z == 0.0 && e1.w > 0.0);
    if !has_left {
        area = inside(seed, rule);
    } else {
        area = 0.0;
        var y = 0.0;
        var step = 0u;
        while y < 1.0 && step < 6u {
            step += 1u;
            var end = 1.0;
            if e0.x == 0.0 && e0.y > y { end = min(end, e0.y); }
            if e0.z == 0.0 && e0.w > y { end = min(end, e0.w); }
            if e1.x == 0.0 && e1.y > y { end = min(end, e1.y); }
            if e1.z == 0.0 && e1.w > y { end = min(end, e1.w); }
            let mid_y = (y + end) * 0.5;
            var w = seed;
            if e0.x == 0.0 && e0.y > 0.0 && e0.y <= mid_y { w -= 1i; }
            if e0.z == 0.0 && e0.w > 0.0 && e0.w <= mid_y { w += 1i; }
            if e1.x == 0.0 && e1.y > 0.0 && e1.y <= mid_y { w -= 1i; }
            if e1.z == 0.0 && e1.w > 0.0 && e1.w <= mid_y { w += 1i; }
            area += inside(w, rule) * (end - y);
            y = end;
        }
    }
    area += edge_contrib_2(e0, seg0, e1, seg1, seed, rule);
    area += edge_contrib_2(e1, seg1, e0, seg0, seed, rule);
    return clamp(area, 0.0, 1.0);
}

// ---- Pass 5: Fused 16x4 tile solve + geometry/texel emission ---------------

@compute @workgroup_size(64)
fn tile_solve_and_emit(@builtin(global_invocation_id) gid: vec3<u32>) {
    let idx = invocation(gid);
    if idx >= atomicLoad(&work.active_tile_count) { return; }

    let at_base = params.active_tiles_base + idx * ACTIVE_TILE_WORDS;
    let t = coverage[at_base];
    let tile_head = coverage[at_base + 1u];
    var seed = vec4<i32>(
        bitcast<i32>(coverage[at_base + 2u]),
        bitcast<i32>(coverage[at_base + 3u]),
        bitcast<i32>(coverage[at_base + 4u]),
        bitcast<i32>(coverage[at_base + 5u]),
    );

    let pi = path_for_tile(t);
    let rect = grid_rect(pi);
    let width = u32(rect.z);
    let height = u32(rect.w);
    if width == 0u || height == 0u { return; }

    let tiles_per_strip = (paths[pi].grid_w + 15u) >> 4u;
    let local_t = t - paths[pi].tile_base;
    let strip = local_t / tiles_per_strip;
    let tile_col = local_t % tiles_per_strip;
    let sy = strip * 4u;
    let tile_x0 = tile_col * 16u;
    let tile_w = min(16u, width - tile_x0);
    let sh = min(4u, height - sy);
    let rule = paths[pi].rule;

    // Single 16-word local buffer: first holds per-column linked-list heads,
    // then holds packed 4xR8 column coverage for active & mixed-seed columns.
    var buf = array<u32, 16>(0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u);
    var col_mask = 0u;
    var cur = tile_head;
    while cur != 0u {
        let u = cur - 1u;
        let nbase = params.nodes_base + u * NODE_WORDS;
        let next = coverage[nbase];
        let packed = coverage[nbase + 1u];
        let lc = (packed >> 24u) & 15u;
        coverage[nbase] = buf[lc];
        buf[lc] = cur;
        col_mask |= 1u << lc;
        cur = next;
    }

    let cov_mask = 0xffffffffu >> ((4u - sh) * 8u);
    let tile_mask = (1u << tile_w) - 1u;
    var is_full = 0u;
    var is_partial = 0u;
    var empty_full_mask = 0u;
    var tile_cx_head = 0u;
    var seed_packed = pack_seed_cov(seed, sh, rule) & cov_mask;

    // Jump directly over empty columns using countTrailingZeros(col_mask).
    var prev_c = 0u;
    var rem_mask = col_mask & tile_mask;
    while rem_mask != 0u {
        let c = countTrailingZeros(rem_mask);
        rem_mask &= rem_mask - 1u;
        if c > prev_c {
            let gap_mask = ((1u << c) - 1u) & ~((1u << prev_c) - 1u);
            if seed_packed == cov_mask {
                is_full |= gap_mask;
                empty_full_mask |= gap_mask;
            } else if seed_packed != 0u {
                is_partial |= gap_mask;
                for (var ec = prev_c; ec < c; ec += 1u) {
                    buf[ec] = seed_packed;
                }
            }
        }

        var counts = vec4<u32>(0u);
        var first_u = vec4<u32>(0u);
        var second_u = vec4<u32>(0u);
        var pix_head = vec4<u32>(0u);
        var delta = vec4<i32>(0i);
        var col_cur = buf[c];
        while col_cur != 0u {
            let u = col_cur - 1u;
            let nbase = params.nodes_base + u * NODE_WORDS;
            let next = coverage[nbase];
            let packed = coverage[nbase + 1u];
            let r = (packed >> 28u) & 3u;
            let cc = packed >> 30u;
            if cc == 1u {
                delta[r] += 1i;
            } else if cc == 2u {
                delta[r] -= 1i;
            }
            let cnt = counts[r];
            if cnt == 0u {
                first_u[r] = u;
            } else if cnt == 1u {
                second_u[r] = u;
            } else if cnt == 2u {
                let u0 = first_u[r];
                let u1 = second_u[r];
                coverage[params.nodes_base + u0 * NODE_WORDS] = 0u;
                coverage[params.nodes_base + u1 * NODE_WORDS] = u0 + 1u;
                coverage[nbase] = u1 + 1u;
                pix_head[r] = col_cur;
            } else {
                coverage[nbase] = pix_head[r];
                pix_head[r] = col_cur;
            }
            counts[r] = cnt + 1u;
            col_cur = next;
        }

        var out_packed = 0u;
        var cx_row_mask = 0u;
        var cx_in_col = 0u;
        for (var r = 0u; r < sh; r += 1u) {
            let cnt = counts[r];
            var q = 0u;
            if cnt == 0u {
                q = (seed_packed >> (r * 8u)) & 0xffu;
            } else if cnt == 1u {
                let v = cell_area_1(load_node_local(first_u[r]), seed[r], rule);
                q = u32(clamp(v, 0.0, 1.0) * 255.0 + 0.5);
            } else if cnt == 2u {
                let u0 = first_u[r];
                let u1 = second_u[r];
                let seg0 = coverage[params.nodes_base + u0 * NODE_WORDS + 1u] & SEG_MASK;
                let seg1 = coverage[params.nodes_base + u1 * NODE_WORDS + 1u] & SEG_MASK;
                let v = cell_area_2(load_node_local(u0), seg0, load_node_local(u1), seg1, seed[r], rule);
                q = u32(clamp(v, 0.0, 1.0) * 255.0 + 0.5);
            } else {
                cx_row_mask |= 1u << r;
                cx_in_col += 1u;
            }
            out_packed |= q << (r * 8u);
        }

        buf[c] = out_packed;
        if cx_row_mask != 0u {
            is_partial |= 1u << c;
            var pslot = atomicAdd(&work.complex_pix_count, cx_in_col);
            for (var r = 0u; r < sh; r += 1u) {
                if (cx_row_mask & (1u << r)) == 0u { continue; }
                let cnt = counts[r];
                var has_left = false;
                var pcur = pix_head[r];
                while pcur != 0u {
                    let u = pcur - 1u;
                    let nbase = params.nodes_base + u * NODE_WORDS;
                    let next = coverage[nbase];
                    let seg = coverage[nbase + 1u] & SEG_MASK;
                    let loc = vec4<f32>(
                        bitcast<f32>(coverage[nbase + 2u]),
                        bitcast<f32>(coverage[nbase + 3u]),
                        bitcast<f32>(coverage[nbase + 4u]),
                        bitcast<f32>(coverage[nbase + 5u]),
                    );
                    var flags = seg | COMPLEX_TAG;
                    let li = loc.x == 0.0 && loc.y > 0.0;
                    let lo = loc.z == 0.0 && loc.w > 0.0;
                    if li { flags |= LEFT_IN_BIT; has_left = true; }
                    if lo { flags |= LEFT_OUT_BIT; has_left = true; }
                    var kx: f32;
                    var ky: f32;
                    if loc.y == loc.w {
                        flags |= HORIZ_BIT;
                        kx = min(loc.x, loc.z);
                        ky = max(loc.x, loc.z);
                    } else {
                        if loc.w > loc.y { flags |= UP_BIT; }
                        let lk = line_key(loc);
                        kx = lk.x;
                        ky = lk.y;
                    }
                    if next == 0u {
                        coverage[nbase] = 0x80000000u | pslot;
                    }
                    coverage[nbase + 1u] = flags;
                    coverage[nbase + 2u] = bitcast<u32>(loc.y);
                    coverage[nbase + 3u] = bitcast<u32>(loc.w);
                    coverage[nbase + 4u] = bitcast<u32>(kx);
                    coverage[nbase + 5u] = bitcast<u32>(ky);
                    pcur = next;
                }

                let pbase = params.complex_pix_base + pslot * COMPLEX_PIX_WORDS;
                coverage[pbase] = pix_head[r];
                coverage[pbase + 1u] = rule | select(0u, 2u, has_left) | (cnt << 2u);
                coverage[pbase + 2u] = bitcast<u32>(seed[r]);
                coverage[pbase + 3u] = (tile_cx_head << 6u) | (c << 2u) | r;
                tile_cx_head = pslot + 1u;
                pslot += 1u;
            }
        } else {
            let p = out_packed & cov_mask;
            if p == cov_mask {
                is_full |= 1u << c;
            } else if p != 0u {
                is_partial |= 1u << c;
            }
        }

        if delta.x != 0i || delta.y != 0i || delta.z != 0i || delta.w != 0i {
            seed += delta;
            seed_packed = pack_seed_cov(seed, sh, rule) & cov_mask;
        }
        prev_c = c + 1u;
    }
    if prev_c < tile_w {
        let gap_mask = tile_mask & ~((1u << prev_c) - 1u);
        if seed_packed == cov_mask {
            is_full |= gap_mask;
            empty_full_mask |= gap_mask;
        } else if seed_packed != 0u {
            is_partial |= gap_mask;
            for (var ec = prev_c; ec < tile_w; ec += 1u) {
                buf[ec] = seed_packed;
            }
        }
    }

    // Demote full runs shorter than FULL_RUN_MIN (8) to partial (bitmask ctz).
    var fm = is_full;
    while fm != 0u {
        let start = countTrailingZeros(fm);
        let run_len = countTrailingZeros(~(fm >> start));
        let run_mask = ((1u << run_len) - 1u) << start;
        if run_len < FULL_RUN_MIN {
            is_full &= ~run_mask;
            is_partial |= run_mask;
        }
        fm &= ~run_mask;
    }
    // Bridge short empty gaps (<= PARTIAL_GAP_MAX = 8) between partial runs.
    if is_partial != 0u {
        let non_empty = is_full | is_partial;
        var em = (~non_empty) & tile_mask;
        while em != 0u {
            let start = countTrailingZeros(em);
            let gap_len = countTrailingZeros(~(em >> start));
            let end = start + gap_len;
            let gap_mask = ((1u << gap_len) - 1u) << start;
            if start > 0u && end < tile_w
                && (is_partial & (1u << (start - 1u))) != 0u
                && (is_partial & (1u << end)) != 0u
                && gap_len <= PARTIAL_GAP_MAX {
                is_partial |= gap_mask;
            }
            em &= ~gap_mask;
        }
    }

    // Pass 1: count instances and texel words -> 1 atomicAdd pair per active tile.
    let active_cols = is_full | is_partial;
    if active_cols == 0u { return; }
    var tile_insts = 0u;
    var tile_words = 0u;
    var x = countTrailingZeros(active_cols);
    while x < tile_w {
        let rem_active = active_cols >> x;
        if rem_active == 0u { break; }
        x += countTrailingZeros(rem_active);
        let x0 = x;
        if (is_partial & (1u << x0)) == 0u {
            // Full run.
            let run_len = countTrailingZeros(~(is_full >> x0));
            tile_insts += 1u;
            x = x0 + run_len;
            continue;
        }
        // Partial run (possibly absorbing a middle full run between two partials).
        var end = x0 + countTrailingZeros(~(is_partial >> x0));
        var interior_len = 0u;
        if end < tile_w && (is_full & (1u << end)) != 0u {
            let full_len = countTrailingZeros(~(is_full >> end));
            let full_end = end + full_len;
            if full_end < tile_w && (is_partial & (1u << full_end)) != 0u {
                interior_len = full_len;
                end = full_end + countTrailingZeros(~(is_partial >> full_end));
            }
        }
        tile_insts += 1u;
        let stored_width = (end - x0) - interior_len;
        tile_words += (stored_width * sh + 3u) >> 2u;
        x = end;
    }

    var slot = atomicAdd(&paths[pi].atom[4], tile_insts);
    var tex_off = 0u;
    if tile_words > 0u {
        tex_off = atomicAdd(&paths[pi].atom[6], tile_words);
    }

    // Pass 2: emit geometry records and pack row-major R8 texels directly to arena.
    x = countTrailingZeros(active_cols);
    while x < tile_w {
        let rem_active = active_cols >> x;
        if rem_active == 0u { break; }
        x += countTrailingZeros(rem_active);
        let x0 = x;
        if (is_partial & (1u << x0)) == 0u {
            let end = x0 + countTrailingZeros(~(is_full >> x0));
            let b = vec4<f32>(
                rect.x + f32(tile_x0 + x0),
                rect.y + f32(sy),
                rect.x + f32(tile_x0 + end),
                rect.y + f32(sy + sh),
            );
            emit_geometry(pi, slot, b, 0xffffffffu, 0u);
            slot += 1u;
            x = end;
            continue;
        }
        var end = x0 + countTrailingZeros(~(is_partial >> x0));
        var interior = 0u;
        var interior_start = 0u;
        var interior_len = 0u;
        if end < tile_w && (is_full & (1u << end)) != 0u {
            let full_start = end;
            let full_len = countTrailingZeros(~(is_full >> full_start));
            let full_end = full_start + full_len;
            if full_end < tile_w && (is_partial & (1u << full_end)) != 0u {
                interior_start = full_start - x0;
                interior_len = full_len;
                interior = interior_start | ((full_end - x0) << 16u);
                end = full_end + countTrailingZeros(~(is_partial >> full_end));
            }
        }
        let b = vec4<f32>(
            rect.x + f32(tile_x0 + x0),
            rect.y + f32(sy),
            rect.x + f32(tile_x0 + end),
            rect.y + f32(sy + sh),
        );
        emit_geometry(pi, slot, b, tex_off, interior);
        slot += 1u;

        let stored_width = (end - x0) - interior_len;
        let dst_base = paths[pi].texel_base + tex_off;
        var cur_word = 0u;
        var cur_byte = 0u;
        var out_w = 0u;
        for (var r = 0u; r < sh; r += 1u) {
            let shift = r * 8u;
            for (var pc = 0u; pc < stored_width; pc += 1u) {
                let col = x0 + pc + select(0u, interior_len, pc >= interior_start);
                let col_val = select(buf[col], cov_mask, (empty_full_mask & (1u << col)) != 0u);
                let q = (col_val >> shift) & 0xffu;
                cur_word |= q << (cur_byte * 8u);
                cur_byte += 1u;
                if cur_byte == 4u {
                    atomicStore(&arena[dst_base + out_w], cur_word);
                    out_w += 1u;
                    cur_word = 0u;
                    cur_byte = 0u;
                }
            }
        }
        if cur_byte != 0u {
            atomicStore(&arena[dst_base + out_w], cur_word);
            out_w += 1u;
        }
        // Patch arena word & byte lane for any complex pixels belonging to this partial run.
        if tile_cx_head != 0u {
            var rem_head = 0u;
            var cx_cur = tile_cx_head;
            while cx_cur != 0u {
                let pbase = params.complex_pix_base + (cx_cur - 1u) * COMPLEX_PIX_WORDS;
                let w3 = coverage[pbase + 3u];
                let next_cx = w3 >> 6u;
                let cr = w3 & 63u;
                let cc = cr >> 2u;
                if cc >= x0 && cc < end {
                    let rr = cr & 3u;
                    let pc = (cc - x0) - select(0u, interior_len, cc >= x0 + interior_start);
                    let byte_off = rr * stored_width + pc;
                    let arena_word = dst_base + (byte_off >> 2u);
                    coverage[pbase + 3u] = PATCHED_BIT | (arena_word << 2u) | (byte_off & 3u);
                } else {
                    coverage[pbase + 3u] = (rem_head << 6u) | cr;
                    rem_head = cx_cur;
                }
                cx_cur = next_cx;
            }
            tile_cx_head = rem_head;
        }
        tex_off += out_w;
        x = end;
    }
}

// Integrates a single prepared complex edge `u` against the pixel's edge list.
fn integrate_one_edge(u: u32, head: u32, edge_count: u32, seed: i32, rule: u32) -> f32 {
    let nbase = params.nodes_base + u * NODE_WORDS;
    let flags = coverage[nbase + 1u];
    if (flags & HORIZ_BIT) != 0u { return 0.0; }

    let y0 = bitcast<f32>(coverage[nbase + 2u]);
    let y1 = bitcast<f32>(coverage[nbase + 3u]);
    let lkey = vec2<f32>(
        bitcast<f32>(coverage[nbase + 4u]),
        bitcast<f32>(coverage[nbase + 5u]),
    );
    let dy = y1 - y0;
    let inv_dy = 1.0 / dy;
    let abs_dy = abs(dy);
    let e_min_y = min(y0, y1);
    let e_max_y = max(y0, y1);
    let seg = flags & SEG_MASK;
    let transition = select(-1i, 1i, (flags & UP_BIT) != 0u);

    let mid_half_y = y0 + dy * 0.5;
    var w_half = seed;
    if (flags & LEFT_IN_BIT) != 0u && y0 <= mid_half_y { w_half -= 1i; }
    if (flags & LEFT_OUT_BIT) != 0u && y1 <= mid_half_y { w_half += 1i; }
    var split_count = 0u;
    var first_hit = 1.0;

    var cur = head;
    var seen = 0u;
    while (cur & 0x80000000u) == 0u && seen < edge_count {
        seen += 1u;
        let v = cur - 1u;
        let vbase = params.nodes_base + v * NODE_WORDS;
        cur = coverage[vbase];
        if v == u { continue; }
        let vfl = coverage[vbase + 1u];
        let vy0 = bitcast<f32>(coverage[vbase + 2u]);
        let vy1 = bitcast<f32>(coverage[vbase + 3u]);
        if (vfl & LEFT_IN_BIT) != 0u && vy0 <= mid_half_y { w_half -= 1i; }
        if (vfl & LEFT_OUT_BIT) != 0u && vy1 <= mid_half_y { w_half += 1i; }
        let v_lo = min(vy0, vy1);
        let v_hi = max(vy0, vy1);
        if v_hi <= e_min_y || v_lo >= e_max_y { continue; }
        let vkey = vec2<f32>(
            bitcast<f32>(coverage[vbase + 4u]),
            bitcast<f32>(coverage[vbase + 5u]),
        );
        if (vfl & HORIZ_BIT) != 0u {
            let x = lkey.x + (lkey.y - lkey.x) * vy0;
            if x >= vkey.x && x <= vkey.y {
                let hit = (vy0 - y0) * inv_dy;
                if hit > 0.0 && hit < 1.0 {
                    if split_count == 0u {
                        first_hit = hit;
                        split_count = 1u;
                    } else if hit != first_hit {
                        split_count = 2u;
                        break;
                    }
                }
            }
        } else {
            let o = order_seg(seg, lkey, vfl & SEG_MASK, vkey);
            if o.swap != F_INF {
                let hit = (o.swap - y0) * inv_dy;
                if hit > 0.0 && hit < 1.0 {
                    if split_count == 0u {
                        first_hit = hit;
                        split_count = 1u;
                    } else if hit != first_hit {
                        split_count = 2u;
                        break;
                    }
                }
            }
            if split_count == 0u && mid_half_y >= v_lo && mid_half_y < v_hi {
                if select(o.below, o.above, mid_half_y < o.swap) != 0u {
                    w_half += select(-1i, 1i, (vfl & UP_BIT) != 0u);
                }
            }
        }
    }

    if split_count == 0u {
        let mid_x = clamp(lkey.x + (lkey.y - lkey.x) * mid_half_y, 0.0, 1.0);
        let change = inside(w_half + transition, rule) - inside(w_half, rule);
        return change * (1.0 - mid_x) * abs_dy;
    }
    if split_count == 1u {
        let mid0_y = y0 + dy * (0.5 * first_hit);
        let mid1_y = y0 + dy * (0.5 * (first_hit + 1.0));
        var w0 = seed;
        var w1 = seed;
        cur = head;
        seen = 0u;
        while (cur & 0x80000000u) == 0u && seen < edge_count {
            seen += 1u;
            let v = cur - 1u;
            let vbase = params.nodes_base + v * NODE_WORDS;
            cur = coverage[vbase];
            let vfl = coverage[vbase + 1u];
            let vy0 = bitcast<f32>(coverage[vbase + 2u]);
            let vy1 = bitcast<f32>(coverage[vbase + 3u]);
            if (vfl & LEFT_IN_BIT) != 0u {
                if vy0 <= mid0_y { w0 -= 1i; }
                if vy0 <= mid1_y { w1 -= 1i; }
            }
            if (vfl & LEFT_OUT_BIT) != 0u {
                if vy1 <= mid0_y { w0 += 1i; }
                if vy1 <= mid1_y { w1 += 1i; }
            }
            if v != u && (vfl & HORIZ_BIT) == 0u {
                let v_lo = min(vy0, vy1);
                let v_hi = max(vy0, vy1);
                let in0 = mid0_y >= v_lo && mid0_y < v_hi;
                let in1 = mid1_y >= v_lo && mid1_y < v_hi;
                if in0 || in1 {
                    let vkey = vec2<f32>(
                        bitcast<f32>(coverage[vbase + 4u]),
                        bitcast<f32>(coverage[vbase + 5u]),
                    );
                    let o = order_seg(seg, lkey, vfl & SEG_MASK, vkey);
                    let vw = select(-1i, 1i, (vfl & UP_BIT) != 0u);
                    if in0 && select(o.below, o.above, mid0_y < o.swap) != 0u { w0 += vw; }
                    if in1 && select(o.below, o.above, mid1_y < o.swap) != 0u { w1 += vw; }
                }
            }
        }
        let mid0_x = clamp(lkey.x + (lkey.y - lkey.x) * mid0_y, 0.0, 1.0);
        let mid1_x = clamp(lkey.x + (lkey.y - lkey.x) * mid1_y, 0.0, 1.0);
        return (inside(w0 + transition, rule) - inside(w0, rule)) * (1.0 - mid0_x) * abs_dy * first_hit
            + (inside(w1 + transition, rule) - inside(w1, rule)) * (1.0 - mid1_x) * abs_dy * (1.0 - first_hit);
    }
    var contrib = 0.0;
    var t = 0.0;
    var steps = 0u;
    let max_steps = edge_count + 1u;
    while t < 1.0 && steps < max_steps {
        steps += 1u;
        var t_end = 1.0;
        cur = head;
        seen = 0u;
        while (cur & 0x80000000u) == 0u && seen < edge_count {
            seen += 1u;
            let v = cur - 1u;
            let vbase = params.nodes_base + v * NODE_WORDS;
            cur = coverage[vbase];
            if v == u { continue; }
            let vfl = coverage[vbase + 1u];
            let vy0 = bitcast<f32>(coverage[vbase + 2u]);
            let vy1 = bitcast<f32>(coverage[vbase + 3u]);
            if max(vy0, vy1) <= e_min_y || min(vy0, vy1) >= e_max_y { continue; }
            let vkey = vec2<f32>(
                bitcast<f32>(coverage[vbase + 4u]),
                bitcast<f32>(coverage[vbase + 5u]),
            );
            var hit = F_INF;
            if (vfl & HORIZ_BIT) != 0u {
                let x = lkey.x + (lkey.y - lkey.x) * vy0;
                if x >= vkey.x && x <= vkey.y {
                    hit = (vy0 - y0) * inv_dy;
                }
            } else {
                let swap = order_seg(seg, lkey, vfl & SEG_MASK, vkey).swap;
                if swap != F_INF { hit = (swap - y0) * inv_dy; }
            }
            if hit > t && hit < t_end { t_end = hit; }
        }
        let mid_y = y0 + dy * ((t + t_end) * 0.5);
        var winding = seed;
        cur = head;
        seen = 0u;
        while (cur & 0x80000000u) == 0u && seen < edge_count {
            seen += 1u;
            let v = cur - 1u;
            let vbase = params.nodes_base + v * NODE_WORDS;
            cur = coverage[vbase];
            let vfl = coverage[vbase + 1u];
            let vy0 = bitcast<f32>(coverage[vbase + 2u]);
            let vy1 = bitcast<f32>(coverage[vbase + 3u]);
            if (vfl & LEFT_IN_BIT) != 0u && vy0 <= mid_y { winding -= 1i; }
            if (vfl & LEFT_OUT_BIT) != 0u && vy1 <= mid_y { winding += 1i; }
            if v != u && (vfl & HORIZ_BIT) == 0u && mid_y >= min(vy0, vy1) && mid_y < max(vy0, vy1) {
                let vkey = vec2<f32>(
                    bitcast<f32>(coverage[vbase + 4u]),
                    bitcast<f32>(coverage[vbase + 5u]),
                );
                let o = order_seg(seg, lkey, vfl & SEG_MASK, vkey);
                if select(o.below, o.above, mid_y < o.swap) != 0u {
                    winding += select(-1i, 1i, (vfl & UP_BIT) != 0u);
                }
            }
        }
        let mid_x = clamp(lkey.x + (lkey.y - lkey.x) * mid_y, 0.0, 1.0);
        let change = inside(winding + transition, rule) - inside(winding, rule);
        contrib += change * (1.0 - mid_x) * abs_dy * (t_end - t);
        t = t_end;
    }
    return contrib;
}

// ---- Pass 6: 1 thread per fragment (only dispatched when any pixel has k>16) ---

@compute @workgroup_size(64)
fn integrate_complex_edges(@builtin(global_invocation_id) gid: vec3<u32>) {
    let u = invocation(gid);
    let frag_total = atomicLoad(&work.fragment_count);
    if u >= frag_total { return; }

    let nbase = params.nodes_base + u * NODE_WORDS;
    let flags = coverage[nbase + 1u];
    if (flags & COMPLEX_TAG) != COMPLEX_TAG || (flags & HORIZ_BIT) != 0u { return; }

    var tail = coverage[nbase];
    var guard = 0u;
    while (tail & 0x80000000u) == 0u && guard < frag_total {
        guard += 1u;
        tail = coverage[params.nodes_base + (tail - 1u) * NODE_WORDS];
    }
    let pslot = tail & 0x7fffffffu;
    let pbase = params.complex_pix_base + pslot * COMPLEX_PIX_WORDS;
    let head = coverage[pbase];
    let rmeta = coverage[pbase + 1u];
    let seed = bitcast<i32>(coverage[pbase + 2u]);
    let rule = rmeta & 1u;
    let edge_count = rmeta >> 2u;

    let contrib = integrate_one_edge(u, head, edge_count, seed, rule);
    let fixed = i32(round(contrib * AREA_SCALE));
    if fixed != 0i {
        atomicAdd(&work.words[params.complex_area_base + pslot], bitcast<u32>(fixed));
    }
}

// ---- Pass 7: 1 thread per complex PIXEL — direct k<=16 + atomicOr arena patch ---

@compute @workgroup_size(64)
fn finalize_complex_pixels(@builtin(global_invocation_id) gid: vec3<u32>) {
    let pslot = invocation(gid);
    if pslot >= atomicLoad(&work.complex_pix_count) { return; }

    let pbase = params.complex_pix_base + pslot * COMPLEX_PIX_WORDS;
    let head = coverage[pbase];
    let rmeta = coverage[pbase + 1u];
    let pix_seed = bitcast<i32>(coverage[pbase + 2u]);
    let dst_raw = coverage[pbase + 3u];

    let rule = rmeta & 1u;
    let edge_count = rmeta >> 2u;
    var left_area = 0.0;
    if (rmeta & 2u) == 0u {
        left_area = inside(pix_seed, rule);
    } else {
        var y = 0.0;
        var steps = 0u;
        let max_steps = edge_count * 2u + 2u;
        while y < 1.0 && steps < max_steps {
            steps += 1u;
            var y_end = 1.0;
            var cur = head;
            var seen = 0u;
            while (cur & 0x80000000u) == 0u && seen < edge_count {
                seen += 1u;
                let u = cur - 1u;
                let nbase = params.nodes_base + u * NODE_WORDS;
                cur = coverage[nbase];
                let fl = coverage[nbase + 1u];
                if (fl & (LEFT_IN_BIT | LEFT_OUT_BIT)) == 0u { continue; }
                let y0 = bitcast<f32>(coverage[nbase + 2u]);
                let y1 = bitcast<f32>(coverage[nbase + 3u]);
                if (fl & LEFT_IN_BIT) != 0u && y0 > y { y_end = min(y_end, y0); }
                if (fl & LEFT_OUT_BIT) != 0u && y1 > y { y_end = min(y_end, y1); }
            }
            let mid_y = (y + y_end) * 0.5;
            var w = pix_seed;
            cur = head;
            seen = 0u;
            while (cur & 0x80000000u) == 0u && seen < edge_count {
                seen += 1u;
                let u = cur - 1u;
                let nbase = params.nodes_base + u * NODE_WORDS;
                cur = coverage[nbase];
                let fl = coverage[nbase + 1u];
                if (fl & (LEFT_IN_BIT | LEFT_OUT_BIT)) == 0u { continue; }
                let y0 = bitcast<f32>(coverage[nbase + 2u]);
                let y1 = bitcast<f32>(coverage[nbase + 3u]);
                if (fl & LEFT_IN_BIT) != 0u && y0 <= mid_y { w -= 1i; }
                if (fl & LEFT_OUT_BIT) != 0u && y1 <= mid_y { w += 1i; }
            }
            left_area += inside(w, rule) * (y_end - y);
            y = y_end;
        }
    }

    let fixed = bitcast<i32>(atomicExchange(&work.words[params.complex_area_base + pslot], 0u));
    let area = left_area + f32(fixed) * AREA_INV_SCALE;
    let q = u32(clamp(area, 0.0, 1.0) * 255.0 + 0.5);
    if q != 0u && (dst_raw & PATCHED_BIT) != 0u {
        let dst_packed = dst_raw & 0x7fffffffu;
        let arena_word = dst_packed >> 2u;
        let byte_shift = (dst_packed & 3u) * 8u;
        atomicOr(&arena[arena_word], q << byte_shift);
    }
}

// ---- block header finalization ---------------------------------------------

@compute @workgroup_size(64)
fn finalize_headers(@builtin(global_invocation_id) gid: vec3<u32>) {
    let pi = invocation(gid);
    if pi >= params.path_count { return; }
    let count = atomicLoad(&paths[pi].atom[4]);
    let header = paths[pi].inst_base - 3u;
    atomicStore(&arena[header], count);
    atomicStore(&arena[header + 1u], count);
    atomicStore(&arena[header + 2u], atomicLoad(&paths[pi].atom[6]));
}
