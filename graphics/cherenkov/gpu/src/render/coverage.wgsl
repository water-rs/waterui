// Batched GPU fill coverage: flatten curves, bin into four-row strips,
// split only boundary cells, radix-sort their logical keys, and prefix
// winding across sparse columns. Integrate each local arrangement before
// applying the fill rule; integrated winding alone cannot represent area.
// Classify sparse runs and emit raster instances plus packed R8 coverage.
// Large full interiors remain implicit, so storage follows boundary size.

const STRIP_H: u32 = 4u;
const FULL_RUN_MIN: u32 = 8u;
const PARTIAL_GAP_MAX: u32 = 8u;
const SMALL_BBOX: f32 = 32.0;
const FLATTEN: f32 = 0.02;

const KIND_GLYPH: u32 = 4u;
const KIND_SPAN: u32 = 5u;

const F_INF: f32 = 3.4e38;
const F_NINF: f32 = -3.4e38;

const GROUP_WORDS: u32 = 6u;
const SEG_MASK: u32 = 0x3fffffffu;

// Encoded curve element, 3 vec4s per record:
//   head = (kind, n, path index, segment slot base relative to path)
//   lo   = (p0.x, p0.y, a.x, a.y)
//   hi   = (b.x, b.y, p1.x, p1.y)
// kind 0 line / 1 quad / 2 cubic; a quad pads b with a; a line's a/b are
// unused. n is the uniform subdivision count the bound pass chose.
struct Element {
    head: vec4<u32>,
    lo: vec4<f32>,
    hi: vec4<f32>,
}

// One GPU-routed path's dispatch record. atom[0..3] is the device bbox
// (seeded +/-inf by the uploader, reduced by `flatten`); atom[4] counts
// emitted instances, atom[5] is the first of them this record fills and
// atom[6] counts texel words; atom[7] is the packed work offset. A record
// generating one row slice of an entry an earlier batch began starts its
// three counters where the entry's block header left them, copied in by
// the host (water-rs/waterui#4108).
// `rect_*` is written by `finish` from the reduced bbox — the bound
// fields only size scratch. The stroke fields (from `stroke_base`) belong to
// the compute stroker (water-rs/waterui#2544) and are zero for a fill.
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
    _pad: u32,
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
    // Absolute index of the path's first stroke record.
    stroke_base: u32,
    half_width: f32,
    miter_limit: f32,
    // start cap | end cap << 2 | merge_start << 4 | round-cap chords << 8
    cap_word: u32,
    // Word offset of the path's dash table behind the stroke records,
    // 0xffffffff when the stroke is undashed.
    dash_base: u32,
    // Entries of the effective dash pattern.
    dash_entries: u32,
    // The initial dash phase, 2^-32 fixed point (integer part, fraction).
    dash_phase: vec2<u32>,
    // The path's first entry in the dash staging area.
    stage_base: u32,
    // Read by the host only: nonzero when the record continues an entry
    // an earlier batch began, so its counters are seeded from the header.
    continues: u32,
    _pad3b: u32,
    _pad3c: u32,
}

struct Params {
    element_total: u32,
    row_total: u32,
    strip_total: u32,
    path_count: u32,
    tile_total: u32,
    classify_width: u32,
    grid_total: u32,
    bin_base: u32,
    tile_prefix: u32,
    heavy_base: u32,
    fragment_cap: u32,
    sort_a: u32,
    sort_b: u32,
    histogram: u32,
    groups: u32,
    tokens: u32,
    sorted: u32,
    radix_pass: u32,
    // The compute stroker's frame totals and scratch regions.
    stroke_total: u32,
    dash_total: u32,
    // Absolute index of the first dashed record; dashed records end the range.
    dash_first: u32,
    dash_blocks: u32,
    // 0: arc-length prefix, 1: fragment and chord offsets.
    scan_op: u32,
    dash_words_base: u32,
    scan_words_base: u32,
    staging_base: u32,
    list_base: u32,
    // Total segment slots across all paths in the batch.
    seg_total: u32,
}

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read> elements: array<Element>;
@group(0) @binding(2) var<storage, read_write> paths: array<GpuPath>;
@group(0) @binding(3) var<storage, read_write> segments: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read_write> coverage: array<u32>;
// The coverage arena: one block per entry — a count header, the emitted
// 24-byte geometry records, then the packed R8 texels (water-rs/waterui#3081).
@group(0) @binding(5) var<storage, read_write> arena: array<u32>;
@group(0) @binding(8) var<storage, read_write> args: array<u32, 15>;
struct Work {
    bin_count: atomic<u32>,
    fragment_count: atomic<u32>,
    token_count: atomic<u32>,
    fragments: u32,
    // Dash fragments the compute stroker staged, written by `dash_args`.
    dash_fragments: u32,
    words: array<atomic<u32>>,
}
@group(0) @binding(6) var<storage, read_write> work: Work;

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

// The derivative of a cubic Bezier at `t`.
fn cubic_deriv(p0: vec2<f32>, c0: vec2<f32>, c1: vec2<f32>, p1: vec2<f32>, t: f32) -> vec2<f32> {
    let u = 1.0 - t;
    return 3.0 * (u * u * (c0 - p0) + 2.0 * u * t * (c1 - c0) + t * t * (p1 - c1));
}

// The coverage grid rect the CPU sweep derives: the segment bbox
// inflated by 1 px and clipped to the generation frame's clip —
// `[0, surface]` for a clipped path, the same rect shifted by -offset
// for a retained placement-relative one (water-rs/waterui#3081).
fn grid_rect(pi: u32) -> vec4<f32> {
    let x0 = max(unordered(atomicLoad(&paths[pi].atom[0])) - 1.0, paths[pi].clip_lo.x);
    let y0 = max(unordered(atomicLoad(&paths[pi].atom[1])) - 1.0, paths[pi].clip_lo.y);
    let x1 = min(unordered(atomicLoad(&paths[pi].atom[2])) + 1.0, paths[pi].clip_hi.x);
    let y1 = min(unordered(atomicLoad(&paths[pi].atom[3])) + 1.0, paths[pi].clip_hi.y);
    let gx = floor(x0);
    let gy = floor(y0);
    let w = max(ceil(x1) - gx, 0.0);
    let h = max(ceil(y1) - gy, 0.0);
    return vec4<f32>(gx, gy, w, h);
}

// ---- flatten ---------------------------------------------------------------

// Folds a device point into the path's reduced bounding box. Pre-checking
// with `atomicLoad` hits read-only L1 once the outer bounds converge,
// avoiding global atomic RMW contention on a single cache line.
fn reduce_bbox(pi: u32, p: vec2<f32>) {
    let ox = ordered(p.x);
    let oy = ordered(p.y);
    if ox < atomicLoad(&paths[pi].atom[0]) { atomicMin(&paths[pi].atom[0], ox); }
    if oy < atomicLoad(&paths[pi].atom[1]) { atomicMin(&paths[pi].atom[1], oy); }
    if ox > atomicLoad(&paths[pi].atom[2]) { atomicMax(&paths[pi].atom[2], ox); }
    if oy > atomicLoad(&paths[pi].atom[3]) { atomicMax(&paths[pi].atom[3], oy); }
}

@compute @workgroup_size(64)
fn flatten(@builtin(global_invocation_id) gid: vec3<u32>) {
    if invocation(gid) >= params.element_total {
        return;
    }
    let el = elements[invocation(gid)];
    let kind = u32(el.head.x);
    let n = u32(el.head.y);
    let pi = u32(el.head.z);
    let slot = u32(el.head.w);
    var prev = xf(pi, el.lo.xy);
    var bmin = prev;
    var bmax = prev;
    let seg_base = paths[pi].seg_base + slot;
    for (var i = 1u; i <= n; i = i + 1u) {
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

// ---- strip binning ---------------------------------------------------------

fn path_for_seg(si: u32) -> u32 {
    var lo = 0u;
    var hi = params.path_count;
    while lo + 1u < hi {
        let mid = (lo + hi) / 2u;
        if paths[mid].seg_base <= si { lo = mid; } else { hi = mid; }
    }
    return lo;
}

// Strip bins contain (path, segment, strip). Each invocation batches up to 8
// consecutive segments into a single global atomic reservation with zero
// workgroup memory or barriers (avoiding Mali-G715 barrier & zero-init stalls).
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

// Bin `count` segments of path `pi` starting at segment `first`. Called by
// `bin_dashes` (and `bin_strokes` if invoked): batches the invocation's
// strips into a single global atomic reservation.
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

// ---- clipping and fragment generation --------------------------------------

// Clip one segment to a closed unit cell. Horizontal edges are retained:
// their left-boundary crossing is an event in the backdrop winding.
fn clip_piece(s: vec4<f32>, lo: vec2<f32>, hi: vec2<f32>) -> vec4<f32> {
    // Identical reversed edges must produce identical clipped geometry.
    let reverse = s.x > s.z || (s.x == s.z && s.y > s.w);
    let result = clip_forward(select(s, s.zwxy, reverse), lo, hi);
    return select(result, result.zwxy, reverse);
}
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
    // Reconstructing a boundary by multiply/add may leave a tiny positive
    // residual. Preserve exact boundary identity for left-edge events.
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

// Reconstructs a fragment's unit-cell coordinates from its source segment
// with the exact same row-then-cell clip `fragment_bins` evaluated.
fn clip_cell(s: vec4<f32>, rect: vec4<f32>, col: u32, row: u32) -> vec4<f32> {
    let y = f32(row);
    let origin = vec2<f32>(f32(col), y);
    let ab = vec4<f32>(s.xy - rect.xy, s.zw - rect.xy);
    let piece = clip_piece(ab, vec2<f32>(0.0, y), vec2<f32>(rect.z, y + 1.0));
    let clipped = clip_piece(piece, origin, origin + vec2<f32>(1.0));
    return clipped - vec4<f32>(origin, origin);
}

var<workgroup> frag_scan: array<u32, 64>;
var<workgroup> frag_base: u32;

// Each fragment is stored solely as a (key, payload) sort pair (8 bytes):
//   key     = ((grid_base + strip * grid_w + col) << 2) | (row & 3)
//   payload = segment | (crossing_code << 30)  (0 = none, 1 = +1, 2 = -1)
// One invocation per bin loads its segment once and aggregates the workgroup's
// `work.fragment_count` reservation into a single global atomicAdd per 64 bins
// without private array spills.
@compute @workgroup_size(64)
fn fragment_bins(
    @builtin(global_invocation_id) gid: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
) {
    let bin_total = atomicLoad(&work.bin_count);
    let bin_idx = invocation(gid);
    let has_bin = bin_idx < bin_total;
    var pi = 0u;
    var segment = 0u;
    var strip = 0u;
    var rect = vec4<f32>(0.0);
    var ab = vec4<f32>(0.0);
    var row_end = 0u;
    var min_y = 0.0;
    var max_y = 0.0;
    var max_col = 0u;
    var total = 0u;
    if has_bin {
        let base = params.bin_base + bin_idx * 3u;
        pi = coverage[base];
        segment = coverage[base + 1u];
        strip = coverage[base + 2u];
        let s = segments[segment];
        rect = grid_rect(pi);
        ab = vec4<f32>(s.xy - rect.xy, s.zw - rect.xy);
        row_end = min(strip * 4u + 4u, u32(rect.w));
        min_y = min(ab.y, ab.w);
        max_y = max(ab.y, ab.w);
        max_col = u32(rect.z) - 1u;
        for (var row = strip * 4u; row < row_end; row += 1u) {
            let y = f32(row);
            if max_y < y || min_y >= y + 1.0 { continue; }
            let piece = clip_piece(ab, vec2<f32>(0.0, y), vec2<f32>(rect.z, y + 1.0));
            if piece.x != -2.0 {
                let first = min(u32(floor(min(piece.x, piece.z))), max_col);
                let last = min(u32(floor(max(piece.x, piece.z))), max_col);
                for (var col = first; col <= last; col += 1u) {
                    let origin = vec2<f32>(f32(col), y);
                    let clipped = clip_piece(piece, origin, origin + vec2<f32>(1.0));
                    if clipped.x != -2.0 {
                        total += 1u;
                    }
                }
            }
        }
    }
    frag_scan[lane] = total;
    workgroupBarrier();
    if lane == 0u {
        var acc = 0u;
        for (var k = 0u; k < 64u; k += 1u) {
            let c = frag_scan[k];
            frag_scan[k] = acc;
            acc += c;
        }
        if acc > 0u {
            frag_base = atomicAdd(&work.fragment_count, acc);
        } else {
            frag_base = 0u;
        }
    }
    workgroupBarrier();
    if !has_bin { return; }
    var node = frag_base + frag_scan[lane];
    let a = ab.xy;
    let b = ab.zw;
    let d = b - a;
    let strip_key_base = paths[pi].grid_base + strip * paths[pi].grid_w;
    let crossing = bitcast<u32>(select(-1i, 1i, d.y > 0.0));
    let crossing_code = select(2u, 1u, d.y > 0.0);

    for (var row = strip * 4u; row < row_end; row += 1u) {
        let y = f32(row);
        // The edge's directed crossing of this row's top boundary belongs
        // to the cell whose fragment leaves the boundary into the row
        // (water-rs/waterui#3158).
        let crosses = y >= min_y && y < max_y;
        var claimed = !crosses;
        if max_y < y || min_y >= y + 1.0 { continue; }
        let piece = clip_piece(ab, vec2<f32>(0.0, y), vec2<f32>(rect.z, y + 1.0));
        if piece.x != -2.0 {
            let first = min(u32(floor(min(piece.x, piece.z))), max_col);
            let last = min(u32(floor(max(piece.x, piece.z))), max_col);
            let row_bits = row & 3u;
            for (var col = first; col <= last; col += 1u) {
                let origin = vec2<f32>(f32(col), y);
                let clipped = clip_piece(piece, origin, origin + vec2<f32>(1.0));
                if clipped.x == -2.0 { continue; }
                let local = clipped - vec4<f32>(origin, origin);
                let owns = !claimed && local.y != local.w && (local.y == 0.0 || local.w == 0.0);
                claimed = claimed || owns;
                let key = ((strip_key_base + col) << 2u) | row_bits;
                let payload = segment | (select(0u, crossing_code, owns) << 30u);
                coverage[params.sort_a + node * 2u] = key;
                coverage[params.sort_a + node * 2u + 1u] = payload;
                node += 1u;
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

// ---- analytic cell integration ---------------------------------------------

fn inside(winding: i32, rule: u32) -> f32 {
    if rule == 0u { return select(0.0, 1.0, winding != 0i); }
    return f32(u32(winding) & 1u);
}

// A non-horizontal fragment's line at the cell's top and bottom edges: the
// key that orders it among the cell's other fragments.
fn line_key(s: vec4<f32>) -> vec2<f32> {
    let slope = (s.z - s.x) / (s.w - s.y);
    return vec2<f32>(s.x - s.y * slope, s.x + (1.0 - s.y) * slope);
}

// Integer predicates avoid mixed boolean/float aggregate casts, which crash
// Mali pipeline compilation even in a standalone validated shader (#3372).
struct Order {
    // `other` lies left of the edge above `swap`.
    above: u32,
    // `other` lies left of the edge below `swap`.
    below: u32,
    // The height where the order swaps, F_INF when it does not.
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

// Fast closed-form analytical integration for a 1-edge cell (zero loops).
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

fn store_local(index: u32, s: vec4<f32>) {
    let base = params.heavy_base + index * 4u;
    coverage[base] = bitcast<u32>(s.x);
    coverage[base + 1u] = bitcast<u32>(s.y);
    coverage[base + 2u] = bitcast<u32>(s.z);
    coverage[base + 3u] = bitcast<u32>(s.w);
}

fn load_local(index: u32) -> vec4<f32> {
    let base = params.heavy_base + index * 4u;
    return vec4<f32>(
        bitcast<f32>(coverage[base]),
        bitcast<f32>(coverage[base + 1u]),
        bitcast<f32>(coverage[base + 2u]),
        bitcast<f32>(coverage[base + 3u]),
    );
}

fn left_area_packed(r_start: u32, r_end: u32, seed: i32, rule: u32) -> f32 {
    var has_left = false;
    for (var j = r_start; j < r_end; j += 1u) {
        let s = load_local(j);
        if (s.x == 0.0 && s.y > 0.0) || (s.z == 0.0 && s.w > 0.0) {
            has_left = true;
            break;
        }
    }
    if !has_left { return inside(seed, rule); }
    var area = 0.0;
    var y = 0.0;
    while y < 1.0 {
        var end = 1.0;
        for (var j = r_start; j < r_end; j += 1u) {
            let s = load_local(j);
            if s.x == 0.0 && s.y > y { end = min(end, s.y); }
            if s.z == 0.0 && s.w > y { end = min(end, s.w); }
        }
        let mid_y = (y + end) * 0.5;
        var w = seed;
        for (var j = r_start; j < r_end; j += 1u) {
            let s = load_local(j);
            if s.x == 0.0 && s.y > 0.0 && s.y <= mid_y { w -= 1i; }
            if s.z == 0.0 && s.w > 0.0 && s.w <= mid_y { w += 1i; }
        }
        area += inside(w, rule) * (end - y);
        y = end;
    }
    return area;
}

// ---- sorted array helpers & dispatch args ----------------------------------

fn sort_key(index: u32) -> u32 { return coverage[params.sorted + index * 2u]; }
fn sort_strip_key(index: u32) -> u32 { return coverage[params.sorted + index * 2u] >> 2u; }
fn sort_payload(index: u32) -> u32 { return coverage[params.sorted + index * 2u + 1u]; }

fn lower_bound_in(strip_key: u32, lo_init: u32, hi_init: u32) -> u32 {
    let goal = strip_key << 2u;
    var lo = lo_init;
    var hi = hi_init;
    while lo < hi {
        let mid = (lo + hi) / 2u;
        if sort_key(mid) < goal { lo = mid + 1u; } else { hi = mid; }
    }
    return lo;
}

fn lower_bound(strip_key: u32) -> u32 {
    return lower_bound_in(strip_key, 0u, fragment_count());
}

fn invocation(gid: vec3<u32>) -> u32 { return gid.x + gid.y * 16384u; }

fn work_item(index: u32) -> vec2<u32> {
    let base = params.row_total + index * 2u;
    return vec2<u32>(atomicLoad(&work.words[base]), atomicLoad(&work.words[base + 1u]));
}

fn fragment_count() -> u32 { return work.fragments; }

// The (x, y, 1) indirect dispatch arguments for `groups` workgroups, at most
// 256 wide.
fn write_workgroup_args(base: u32, groups: u32) {
    args[base] = min(groups, 256u);
    args[base + 1u] = (groups + 255u) / 256u;
    args[base + 2u] = 1u;
}

// The (x, y, 1) indirect dispatch arguments of a workgroup-64 kernel over
// `count` invocations, at most 256 workgroups wide.
fn write_dispatch_args(base: u32, count: u32) {
    write_workgroup_args(base, (count + 63u) / 64u);
}

// The counters bound execution; reserved capacities only determine storage.
//   args[0..3]   (byte  0): fragment_bins (WG 64, 1 bin per invocation)
//   args[3..6]   (byte 12): radix_count / radix_scatter / link_groups /
//                           integrate_edges / integrate (WG 64 over fragments)
//   args[6..9]   (byte 24): radix_scan_blocks (4 blocks of 64 tiles per WG)
//   args[9..12]  (byte 36): fill_cells (written by prepare_cells, 16 instances/WG)
//   args[12..15] (byte 48): dash_emit / bin_dashes (written by dash_args)
@compute @workgroup_size(64)
fn prepare_dispatch(@builtin(local_invocation_index) lane: u32) {
    if lane >= 3u { return; }
    let fragments = atomicLoad(&work.fragment_count);
    if lane == 0u {
        write_dispatch_args(0u, atomicLoad(&work.bin_count));
    } else if lane == 1u {
        work.fragments = fragments;
        write_dispatch_args(3u, fragments);
    } else {
        let groups = (fragments + 63u) / 64u;
        let blocks = (groups + 63u) / 64u;
        write_workgroup_args(6u, (blocks + 3u) / 4u);
    }
}

// ---- key-bit-bounded 4-bit radix sort (128 B / 64 B / 0 B per kernel) ------

var<workgroup> radix_masks: array<atomic<u32>, 32>;
var<workgroup> radix_totals: array<u32, 16>;

@compute @workgroup_size(64)
fn radix_count(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(local_invocation_index) lane: u32) {
    let n = fragment_count();
    let i = invocation(gid);
    let group = i / 64u;
    let groups = (n + 63u) / 64u;
    let in_bounds = group < groups;
    if lane < 32u { atomicStore(&radix_masks[lane], 0u); }
    workgroupBarrier();
    if i < n {
        let shift = params.radix_pass * 4u;
        let digit = (coverage[params.sort_a + i * 2u] >> shift) & 15u;
        atomicOr(&radix_masks[digit * 2u + (lane >> 5u)], 1u << (lane & 31u));
    }
    workgroupBarrier();
    if !in_bounds { return; }
    if lane < 32u {
        coverage[params.histogram + group * 32u + lane] = atomicLoad(&radix_masks[lane]);
    }
    if lane < 16u {
        let lo = atomicLoad(&radix_masks[lane * 2u]);
        let hi = atomicLoad(&radix_masks[lane * 2u + 1u]);
        coverage[params.histogram + groups * 32u + group * 16u + lane] = countOneBits(lo) + countOneBits(hi);
    }
}

// Single-dispatch 16-lane scan for batches up to 512 radix tiles (32,768
// fragments): scans per-tile counts in coalesced 64-byte cache lines and
// writes global bucket starts in one workgroup.
@compute @workgroup_size(16)
fn radix_scan_single(@builtin(local_invocation_index) d: u32) {
    let n = fragment_count();
    let groups = (n + 63u) / 64u;
    let counts_base = params.histogram + groups * 32u;
    var sum = 0u;
    if n != 0u {
        for (var g = 0u; g < groups; g += 1u) {
            let index = counts_base + g * 16u + d;
            let count = coverage[index];
            coverage[index] = sum;
            sum += count;
        }
    }
    radix_totals[d] = sum;
    workgroupBarrier();
    if n != 0u {
        let blocks = (groups + 63u) / 64u;
        let block_base = counts_base + groups * 16u;
        for (var b = 0u; b < blocks; b += 1u) {
            coverage[block_base + b * 16u + d] = 0u;
        }
        var start = 0u;
        for (var k = 0u; k < d; k += 1u) { start += radix_totals[k]; }
        coverage[block_base + blocks * 16u + d] = start;
    }
}

// Zero workgroup memory and zero barriers: four 16-lane sub-warps per 64-lane
// workgroup each scan one 64-tile block across all 16 digits with coalesced
// 64-byte cache-line accesses.
@compute @workgroup_size(64)
fn radix_scan_blocks(@builtin(workgroup_id) wg: vec3<u32>, @builtin(local_invocation_index) lane: u32) {
    let n = fragment_count();
    let groups = (n + 63u) / 64u;
    let blocks = (groups + 63u) / 64u;
    let block = (wg.x + wg.y * 256u) * 4u + (lane >> 4u);
    if block >= blocks { return; }
    let d = lane & 15u;
    let counts_base = params.histogram + groups * 32u;
    let g_start = block * 64u;
    let g_end = min(g_start + 64u, groups);
    var sum = 0u;
    for (var g = g_start; g < g_end; g += 1u) {
        let index = counts_base + g * 16u + d;
        let count = coverage[index];
        coverage[index] = sum;
        sum += count;
    }
    let block_base = counts_base + groups * 16u;
    coverage[block_base + block * 16u + d] = sum;
}

@compute @workgroup_size(16)
fn radix_prefix(@builtin(local_invocation_index) d: u32) {
    let n = fragment_count();
    let groups = (n + 63u) / 64u;
    let blocks = (groups + 63u) / 64u;
    let block_base = params.histogram + groups * 48u;
    var sum = 0u;
    if n != 0u {
        for (var block = 0u; block < blocks; block += 1u) {
            let index = block_base + block * 16u + d;
            let count = coverage[index];
            coverage[index] = sum;
            sum += count;
        }
    }
    radix_totals[d] = sum;
    workgroupBarrier();
    if n != 0u {
        var start = 0u;
        for (var k = 0u; k < d; k += 1u) { start += radix_totals[k]; }
        coverage[block_base + blocks * 16u + d] = start;
    }
}

// Zero workgroup memory and zero barriers: scatters sorted (key, payload) pairs
// using the 64-bit per-workgroup digit bitmasks written by `radix_count`.
@compute @workgroup_size(64)
fn radix_scatter(@builtin(global_invocation_id) gid: vec3<u32>, @builtin(local_invocation_index) lane: u32) {
    let n = fragment_count();
    let i = invocation(gid);
    if i >= n { return; }
    let key = coverage[params.sort_a + i * 2u];
    let val = coverage[params.sort_a + i * 2u + 1u];
    let shift = params.radix_pass * 4u;
    let digit = (key >> shift) & 15u;
    let group = i / 64u;
    let groups = (n + 63u) / 64u;
    let blocks = (groups + 63u) / 64u;
    let mask_base = params.histogram + group * 32u + digit * 2u;
    let lo = coverage[mask_base];
    let bit = 1u << (lane & 31u);
    let before = bit - 1u;
    var rank: u32;
    if lane < 32u {
        rank = countOneBits(lo & before);
    } else {
        let hi = coverage[mask_base + 1u];
        rank = countOneBits(lo) + countOneBits(hi & before);
    }
    let counts_base = params.histogram + groups * 32u;
    let block_base = counts_base + groups * 16u;
    let bucket_base = block_base + blocks * 16u;
    let dst = coverage[bucket_base + digit]
        + coverage[block_base + (group / 64u) * 16u + digit]
        + coverage[counts_base + group * 16u + digit]
        + rank;
    coverage[params.sort_b + dst * 2u] = key;
    coverage[params.sort_b + dst * 2u + 1u] = val;
}

// ---- group reduction, prefix winding, and integration ----------------------

// Each group occupies 6 words (24 bytes):
//   +0:     `end` (index in `sorted` of the next group)
//   +1..+4: per-row `delta` -> tile-local `in_winding` -> final `out_winding`
//   +5:     packed 4xR8 coverage (rows 0..3 in bytes 0..3)
fn group_address(index: u32) -> u32 {
    var slot = index;
    if params.grid_total < params.fragment_cap { slot = sort_strip_key(index); }
    return params.groups + slot * GROUP_WORDS;
}

fn prev_group_address(index_before: u32) -> u32 {
    if params.grid_total < params.fragment_cap {
        return params.groups + sort_strip_key(index_before) * GROUP_WORDS;
    }
    return params.groups + lower_bound_in(sort_strip_key(index_before), 0u, index_before) * GROUP_WORDS;
}

// Zero workgroup memory and zero barriers: every fragment clips its local cell
// geometry once into coalesced f32x4 storage (`params.heavy_base`), and each
// unique (strip, col) group head records its group range and per-row deltas.
@compute @workgroup_size(64)
fn link_groups(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = invocation(gid);
    let n = fragment_count();
    if i >= n { return; }
    let key = sort_key(i);
    let strip_key = key >> 2u;
    let row = key & 3u;
    let seg = sort_payload(i) & SEG_MASK;
    let pi = path_for_key(strip_key);
    let rect = grid_rect(pi);
    let local_key = strip_key - paths[pi].grid_base;
    let strip = local_key / paths[pi].grid_w;
    let col = local_key % paths[pi].grid_w;
    let pl = clip_cell(segments[seg], rect, col, strip * 4u + row);
    store_local(i, pl);

    if i > 0u && sort_strip_key(i - 1u) == strip_key { return; }
    let group = group_address(i);
    var delta = vec4<u32>(0u);
    var end = i;
    while end < n && sort_strip_key(end) == strip_key {
        let r = sort_key(end) & 3u;
        let code = sort_payload(end) >> 30u;
        let crossing = bitcast<u32>(i32(code & 1u) - i32(code >> 1u));
        delta[r] += crossing;
        end += 1u;
    }
    coverage[group] = end;
    for (var r = 0u; r < 4u; r += 1u) {
        coverage[group + 1u + r] = delta[r];
    }
}

// Local winding scans run in parallel across column tiles: replaces each
// group's per-row delta with its tile-local incoming winding.
@compute @workgroup_size(64)
fn prefix_tiles(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = invocation(gid);
    if i >= params.tile_total { return; }
    let w = work_item(params.strip_total + i);
    let pi = w.x;
    let tiles = (paths[pi].grid_w + params.classify_width - 1u) / params.classify_width;
    let strip = w.y / tiles;
    let x = (w.y % tiles) * params.classify_width;
    let rect = grid_rect(pi);
    var winding = vec4<u32>(0u);
    if strip * 4u < u32(rect.w) && x < u32(rect.z) {
        let key0 = paths[pi].grid_base + strip * paths[pi].grid_w;
        let limit = lower_bound(key0 + min(x + params.classify_width, u32(rect.z)));
        var current = lower_bound_in(key0 + x, 0u, limit);
        while current < limit {
            let group = group_address(current);
            for (var r = 0u; r < 4u; r += 1u) {
                let d = coverage[group + 1u + r];
                coverage[group + 1u + r] = winding[r];
                winding[r] += d;
            }
            current = coverage[group];
        }
    }
    for (var r = 0u; r < 4u; r += 1u) {
        coverage[params.tile_prefix + i * 4u + r] = winding[r];
    }
}

// Only the short scan across tile totals remains serial per strip.
@compute @workgroup_size(64)
fn prefix(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = invocation(gid);
    if i >= params.strip_total { return; }
    let w = work_item(i);
    let pi = w.x;
    let rect = grid_rect(pi);
    let sy = w.y * 4u;
    if sy >= u32(rect.w) { return; }
    let tiles = (paths[pi].grid_w + params.classify_width - 1u) / params.classify_width;
    let base = paths[pi].tile_base + w.y * tiles;
    var winding = vec4<u32>(0u);
    for (var r = 0u; r < min(4u, u32(rect.w) - sy); r += 1u) {
        winding[r] = atomicLoad(&work.words[paths[pi].row_base + sy + r]);
    }
    for (var tile = 0u; tile < tiles; tile += 1u) {
        let offset = params.tile_prefix + (base + tile) * 4u;
        for (var r = 0u; r < 4u; r += 1u) {
            let delta = coverage[offset + r];
            coverage[offset + r] = winding[r];
            winding[r] += delta;
        }
    }
}

fn tile_carry_base(pi: u32, strip_key: u32) -> u32 {
    let local = strip_key - paths[pi].grid_base;
    let tiles = (paths[pi].grid_w + params.classify_width - 1u) / params.classify_width;
    let tile = paths[pi].tile_base + (local / paths[pi].grid_w) * tiles
        + (local % paths[pi].grid_w) / params.classify_width;
    return params.tile_prefix + tile * 4u;
}

fn path_for_key(strip_key: u32) -> u32 {
    var lo = 0u;
    var hi = params.path_count;
    while lo + 1u < hi {
        let mid = (lo + hi) / 2u;
        if paths[mid].grid_base <= strip_key { lo = mid; } else { hi = mid; }
    }
    return lo;
}

// One invocation per fragment (zero workgroup memory, zero barriers, zero
// clip_cell calls). Skips 1-edge cells (solved closed-form in `integrate`)
// and integrates each edge of multi-edge cells from coalesced f32 local storage.
@compute @workgroup_size(64)
fn integrate_edges(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = invocation(gid);
    let n = fragment_count();
    if i >= n { return; }
    let key = sort_key(i);
    let prev_same = i > 0u && sort_key(i - 1u) == key;
    let next_same = i + 1u < n && sort_key(i + 1u) == key;
    if !prev_same && !next_same { return; }

    let edge_area_base = params.heavy_base + params.fragment_cap * 4u;
    let edge = load_local(i);
    let a = edge.xy;
    let d = edge.zw - a;
    if d.y == 0.0 {
        coverage[edge_area_base + i] = 0u;
        return;
    }

    var r_start = i;
    while r_start > 0u && sort_key(r_start - 1u) == key { r_start -= 1u; }
    var r_end = i + 1u;
    while r_end < n && sort_key(r_end) == key { r_end += 1u; }

    let strip_key = key >> 2u;
    let row = key & 3u;
    let pi = path_for_key(strip_key);
    var group_slot = strip_key;
    if params.grid_total >= params.fragment_cap {
        group_slot = lower_bound_in(strip_key, 0u, r_start);
    }
    let group = params.groups + group_slot * GROUP_WORDS;
    let seed = bitcast<i32>(coverage[group + 1u + row] + coverage[tile_carry_base(pi, strip_key) + row]);
    let rule = paths[pi].rule;
    let seg = sort_payload(i) & SEG_MASK;
    let lkey = line_key(edge);
    let e_min_y = min(a.y, edge.w);
    let e_max_y = max(a.y, edge.w);
    let transition = select(-1i, 1i, d.y > 0.0);

    var area = 0.0;
    var t = 0.0;
    while t < 1.0 {
        var end = 1.0;
        for (var j = r_start; j < r_end; j += 1u) {
            if j == i { continue; }
            let s = load_local(j);
            if max(s.y, s.w) <= e_min_y || min(s.y, s.w) >= e_max_y { continue; }
            var hit = F_INF;
            if s.y == s.w {
                let x = lkey.x + (lkey.y - lkey.x) * s.y;
                if x >= min(s.x, s.z) && x <= max(s.x, s.z) {
                    hit = (s.y - a.y) / d.y;
                }
            } else {
                let other_seg = sort_payload(j) & SEG_MASK;
                let swap = order_seg(seg, lkey, other_seg, line_key(s)).swap;
                if swap != F_INF { hit = (swap - a.y) / d.y; }
            }
            if hit > t && hit < end { end = hit; }
        }
        let midpoint = a + d * ((t + end) * 0.5);
        var winding = seed;
        for (var j = r_start; j < r_end; j += 1u) {
            let s = load_local(j);
            if s.x == 0.0 && s.y > 0.0 && s.y <= midpoint.y { winding -= 1i; }
            if s.z == 0.0 && s.w > 0.0 && s.w <= midpoint.y { winding += 1i; }
            if j != i && midpoint.y >= min(s.y, s.w) && midpoint.y < max(s.y, s.w) {
                let other_seg = sort_payload(j) & SEG_MASK;
                let o = order_seg(seg, lkey, other_seg, line_key(s));
                if select(o.below, o.above, midpoint.y < o.swap) != 0u {
                    winding += select(-1i, 1i, s.w > s.y);
                }
            }
        }
        let change = inside(winding + transition, rule) - inside(winding, rule);
        area += change * (1.0 - midpoint.x) * abs(d.y) * (end - t);
        t = end;
    }
    coverage[edge_area_base + i] = bitcast<u32>(area);
}

// One invocation per unique (strip, col) group (zero workgroup memory, zero
// barriers, zero clip_cell calls): solves 0/1-edge cells directly and sums
// `integrate_edges` contributions for multi-edge cells, packing 4xR8 coverage
// into group+5 and updating group+1..+4 with outgoing winding.
@compute @workgroup_size(64)
fn integrate(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = invocation(gid);
    if i == 0u { atomicStore(&work.token_count, 0u); }
    let n = fragment_count();
    if i >= n { return; }
    let strip_key = sort_strip_key(i);
    if i > 0u && sort_strip_key(i - 1u) == strip_key { return; }
    let pi = path_for_key(strip_key);
    let group = group_address(i);
    let end = coverage[group];
    let carry_base = tile_carry_base(pi, strip_key);
    let edge_area_base = params.heavy_base + params.fragment_cap * 4u;
    let rule = paths[pi].rule;
    var cursor = i;
    var packed = 0u;

    for (var row = 0u; row < 4u; row += 1u) {
        let carry = coverage[carry_base + row];
        let seed_u = coverage[group + 1u + row] + carry;
        let seed = bitcast<i32>(seed_u);
        let r_start = cursor;
        var delta_r = 0u;
        while cursor < end && (sort_key(cursor) & 3u) == row {
            let code = sort_payload(cursor) >> 30u;
            delta_r += bitcast<u32>(i32(code & 1u) - i32(code >> 1u));
            cursor += 1u;
        }
        coverage[group + 1u + row] = seed_u + delta_r;
        let count = cursor - r_start;
        var value: f32;
        if count == 0u {
            value = inside(seed, rule);
        } else if count == 1u {
            value = cell_area_1(load_local(r_start), seed, rule);
        } else {
            value = left_area_packed(r_start, cursor, seed, rule);
            for (var j = r_start; j < cursor; j += 1u) {
                value += bitcast<f32>(coverage[edge_area_base + j]);
            }
        }
        let q = u32(clamp(value, 0.0, 1.0) * 255.0 + 0.5);
        packed |= q << (row * 8u);
    }
    coverage[group + 5u] = packed;
}

// ---- sparse run classification and emission --------------------------------

fn group_out_winding(group: u32) -> vec4<u32> {
    return vec4<u32>(
        coverage[group + 1u],
        coverage[group + 2u],
        coverage[group + 3u],
        coverage[group + 4u],
    );
}

fn winding_class(winding: vec4<u32>, rule: u32, sh: u32) -> u32 {
    var empty = true;
    var full = true;
    for (var r = 0u; r < sh; r += 1u) {
        let v = inside(bitcast<i32>(winding[r]), rule);
        empty = empty && v == 0.0;
        full = full && v == 1.0;
    }
    return select(select(2u, 1u, full), 0u, empty);
}

fn packed_coverage_class(packed: u32, sh: u32) -> u32 {
    let mask = 0xffffffffu >> ((4u - sh) * 8u);
    let masked = packed & mask;
    return select(select(2u, 1u, masked == mask), 0u, masked == 0u);
}

// Each token is packed into one u32 word:
//   bits  0..14: x0          (0 ..= 32767)
//   bits 15..29: x1 - x0 - 1 (0 ..= 32767)
//   bits 30..31: class       (0 empty, 1 full, 2 partial)
fn token_x0(base: u32, token: u32) -> u32 { return coverage[params.tokens + base + token] & 0x7fffu; }
fn token_x1(base: u32, token: u32) -> u32 {
    let w = coverage[params.tokens + base + token];
    return (w & 0x7fffu) + ((w >> 15u) & 0x7fffu) + 1u;
}
fn token_class(base: u32, token: u32) -> u32 { return coverage[params.tokens + base + token] >> 30u; }
fn append_token(base: u32, count: u32, x0: u32, x1: u32, class_: u32) {
    coverage[params.tokens + base + count] = x0 | ((x1 - x0 - 1u) << 15u) | (class_ << 30u);
}
fn set_token_class(base: u32, token: u32, class_: u32) {
    let addr = params.tokens + base + token;
    coverage[addr] = (coverage[addr] & 0x3fffffffu) | (class_ << 30u);
}

@compute @workgroup_size(64)
fn classify(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = invocation(gid);
    if i >= params.tile_total { return; }
    let w = work_item(params.strip_total + i);
    let pi = w.x;
    let tiles_per_strip = (paths[pi].grid_w + params.classify_width - 1u) / params.classify_width;
    let strip = w.y / tiles_per_strip;
    let tile = w.y % tiles_per_strip;
    let rect = grid_rect(pi);
    var width = u32(rect.z);
    let height = u32(rect.w);
    let sy = strip * 4u;
    if width == 0u || sy >= height || tile * params.classify_width >= width { return; }
    if width <= 32u && height <= 32u {
        if strip == 0u { emit_cell_atomic(pi, rect, 0u, width, 0u, height, 0u); }
        return;
    }
    let sh = min(4u, height - sy);
    let key0 = paths[pi].grid_base + strip * paths[pi].grid_w;
    let n = fragment_count();
    let start = lower_bound(key0 + tile * params.classify_width);
    let limit = lower_bound_in(key0 + min((tile + 1u) * params.classify_width, width), start, n);
    let has_later_in_strip = limit < n && sort_strip_key(limit) < key0 + width;
    if start == limit && (tile != 0u || has_later_in_strip) { return; }
    // A chunk owns its boundary columns and the following gap, so large
    // full interiors stay single spans even when they cross many tiles.
    if has_later_in_strip { width = sort_strip_key(limit) - key0; }
    var columns = 0u;
    var cursor = start;
    while cursor < limit {
        columns += 1u;
        cursor = coverage[group_address(cursor)];
    }
    let is_strip_start = start == 0u || sort_strip_key(start - 1u) < key0;
    let leading = u32(is_strip_start);
    let base = atomicAdd(&work.token_count, columns * 2u + leading);
    var count = 0u;
    var x = 0u;
    if !is_strip_start { x = sort_strip_key(start) - key0; }
    var index = start;
    var winding = vec4<u32>(0u);
    if is_strip_start {
        for (var r = 0u; r < sh; r += 1u) {
            winding[r] = atomicLoad(&work.words[paths[pi].row_base + sy + r]);
        }
    } else {
        winding = group_out_winding(prev_group_address(start - 1u));
    }
    let rule = paths[pi].rule;
    while index < limit {
        let col = sort_strip_key(index) - key0;
        if x < col {
            append_token(base, count, x, col, winding_class(winding, rule, sh));
            count += 1u;
        }
        let grp = group_address(index);
        append_token(base, count, col, col + 1u, packed_coverage_class(coverage[grp + 5u], sh));
        count += 1u;
        x = col + 1u;
        winding = group_out_winding(grp);
        index = coverage[grp];
    }
    if x < width {
        append_token(base, count, x, width, winding_class(winding, rule, sh));
        count += 1u;
    }
    // Demote short full runs, including runs spanning several tokens.
    var token = 0u;
    while token < count {
        if token_class(base, token) != 1u { token += 1u; continue; }
        var end = token + 1u;
        while end < count && token_class(base, end) == 1u { end += 1u; }
        if token_x1(base, end - 1u) - token_x0(base, token) < 8u {
            for (var j = token; j < end; j += 1u) { set_token_class(base, j, 2u); }
        }
        token = end;
    }
    token = 0u;
    while token < count {
        if token_class(base, token) != 0u { token += 1u; continue; }
        var end = token + 1u;
        while end < count && token_class(base, end) == 0u { end += 1u; }
        if token > 0u && end < count && token_class(base, token - 1u) == 2u && token_class(base, end) == 2u
            && token_x1(base, end - 1u) - token_x0(base, token) <= 8u {
            for (var j = token; j < end; j += 1u) { set_token_class(base, j, 2u); }
        }
        token = end;
    }
    // Pass 1: count this tile's emitted instances and texel words so we
    // reserve them with one atomic pair per tile instead of per instance.
    var tile_insts = 0u;
    var tile_words = 0u;
    token = 0u;
    while token < count {
        let class_ = token_class(base, token);
        if class_ == 0u { token += 1u; continue; }
        let x0 = token_x0(base, token);
        var end = token + 1u;
        while end < count && token_class(base, end) == class_ { end += 1u; }
        tile_insts += 1u;
        if class_ == 1u {
            token = end;
            continue;
        }
        var interior_len = 0u;
        if end < count && token_class(base, end) == 1u {
            let full_start = end;
            var full_end = end + 1u;
            while full_end < count && token_class(base, full_end) == 1u { full_end += 1u; }
            if full_end < count && token_class(base, full_end) == 2u {
                interior_len = token_x1(base, full_end - 1u) - token_x0(base, full_start);
                end = full_end + 1u;
                while end < count && token_class(base, end) == 2u { end += 1u; }
            }
        }
        let stored_width = (token_x1(base, end - 1u) - x0) - interior_len;
        tile_words += (stored_width * sh + 3u) / 4u;
        token = end;
    }
    if tile_insts == 0u { return; }
    var slot = atomicAdd(&paths[pi].atom[4], tile_insts);
    var tex_off = 0u;
    if tile_words > 0u {
        tex_off = atomicAdd(&paths[pi].atom[6], tile_words);
    }
    // Pass 2: emit geometry records directly into the reserved slots.
    token = 0u;
    while token < count {
        let class_ = token_class(base, token);
        if class_ == 0u { token += 1u; continue; }
        let x0 = token_x0(base, token);
        var end = token + 1u;
        while end < count && token_class(base, end) == class_ { end += 1u; }
        if class_ == 1u {
            let x1 = token_x1(base, end - 1u);
            let b = vec4<f32>(rect.x + f32(x0), rect.y + f32(sy), rect.x + f32(x1), rect.y + f32(sy + sh));
            emit_geometry(pi, slot, b, 0xffffffffu, 0u);
            slot += 1u;
            token = end;
            continue;
        }
        var interior = 0u;
        var interior_len = 0u;
        if end < count && token_class(base, end) == 1u {
            let full_start = end;
            var full_end = end + 1u;
            while full_end < count && token_class(base, full_end) == 1u { full_end += 1u; }
            if full_end < count && token_class(base, full_end) == 2u {
                let is0 = token_x0(base, full_start);
                let is1 = token_x1(base, full_end - 1u);
                interior = (is0 - x0) | ((is1 - x0) << 16u);
                interior_len = is1 - is0;
                end = full_end + 1u;
                while end < count && token_class(base, end) == 2u { end += 1u; }
            }
        }
        let x1 = token_x1(base, end - 1u);
        let stored_width = (x1 - x0) - interior_len;
        let words = (stored_width * sh + 3u) / 4u;
        let b = vec4<f32>(rect.x + f32(x0), rect.y + f32(sy), rect.x + f32(x1), rect.y + f32(sy + sh));
        emit_geometry(pi, slot, b, tex_off, interior);
        slot += 1u;
        tex_off += words;
        token = end;
    }
}

// Each 24-byte geometry record carries device bounds, a block-relative
// texel offset and the packed interior run. An all-ones offset denotes a
// full-coverage span; cell offsets fit the coverage buffer's 256 MiB cap.
fn emit_geometry(pi: u32, slot: u32, bounds: vec4<f32>, texel: u32, interior: u32) {
    let dst = paths[pi].inst_base + slot * 6u;
    arena[dst] = bitcast<u32>(bounds.x);
    arena[dst + 1u] = bitcast<u32>(bounds.y);
    arena[dst + 2u] = bitcast<u32>(bounds.z);
    arena[dst + 3u] = bitcast<u32>(bounds.w);
    arena[dst + 4u] = texel;
    arena[dst + 5u] = interior;
}

fn emit_cell_atomic(pi: u32, rect: vec4<f32>, x0: u32, x1: u32, y0: u32, y1: u32, interior: u32) {
    let slot = atomicAdd(&paths[pi].atom[4], 1u);
    let cw = x1 - x0;
    let stored_width = cw - ((interior >> 16u) - (interior & 65535u));
    let words = (stored_width * (y1 - y0) + 3u) / 4u;
    let tex_off = atomicAdd(&paths[pi].atom[6], words);
    let b = vec4<f32>(rect.x + f32(x0), rect.y + f32(y0), rect.x + f32(x1), rect.y + f32(y1));
    emit_geometry(pi, slot, b, tex_off, interior);
}

// Compact the per-path instance counts into a dispatch domain and finalize
// each path's block header words in the same pass. `fill_cells` runs 16
// instances per 64-lane workgroup (4 lanes per instance).
@compute @workgroup_size(64)
fn prepare_cells(@builtin(local_invocation_index) lane: u32) {
    if lane != 0u { return; }
    var total = 0u;
    for (var pi = 0u; pi < params.path_count; pi += 1u) {
        let count = atomicLoad(&paths[pi].atom[4]);
        let header = paths[pi].inst_base - 4u;
        arena[header] = count;
        arena[header + 1u] = count;
        arena[header + 2u] = atomicLoad(&paths[pi].atom[6]);
        atomicStore(&paths[pi].atom[7], total);
        total += count - atomicLoad(&paths[pi].atom[5]);
    }
    write_workgroup_args(9u, (total + 15u) / 16u);
}

// Sixteen emitted instances per 64-lane workgroup (4 lanes per instance):
// for every 4-row strip cell each lane fills roughly one row with one
// `lower_bound`, avoiding idle lanes on narrow cells and serialization on wide
// ones. Spans return without writing texels.
@compute @workgroup_size(64)
fn fill_cells(@builtin(workgroup_id) gid: vec3<u32>, @builtin(local_invocation_index) local_lane: u32) {
    let i = (gid.x + gid.y * 256u) * 16u + (local_lane >> 2u);
    let lane_index = local_lane & 3u;
    var lo = 0u;
    var hi = params.path_count;
    while lo + 1u < hi {
        let mid = (lo + hi) / 2u;
        if atomicLoad(&paths[mid].atom[7]) <= i { lo = mid; } else { hi = mid; }
    }
    let pi = lo;
    // A continuing slice fills only the instances it emitted.
    let local = atomicLoad(&paths[pi].atom[5]) + i - atomicLoad(&paths[pi].atom[7]);
    if local >= atomicLoad(&paths[pi].atom[4]) { return; }
    let dst = paths[pi].inst_base + local * 6u;
    if arena[dst + 4u] == 0xffffffffu { return; }
    let rect = grid_rect(pi);
    let bounds = vec4<f32>(
        bitcast<f32>(arena[dst]), bitcast<f32>(arena[dst + 1u]),
        bitcast<f32>(arena[dst + 2u]), bitcast<f32>(arena[dst + 3u]));
    let x0 = u32(bounds.x - rect.x);
    let y0 = u32(bounds.y - rect.y);
    let ch = u32(bounds.w - rect.y) - y0;
    let interior = vec2<u32>(arena[dst + 5u] & 0xffffu, arena[dst + 5u] >> 16u);
    let interior_start = interior.x;
    let interior_end = interior.y;
    let stored_width = u32(bounds.z - bounds.x) - (interior_end - interior_start);
    let tex = paths[pi].texel_base + arena[dst + 4u];
    let words = (stored_width * ch + 3u) / 4u;
    let n = fragment_count();
    let rule = paths[pi].rule;
    var previous_row = 0xffffffffu;
    var index = 0u;
    var winding = 0u;
    var key0 = 0u;
    let words_per_lane = (words + 3u) / 4u;
    let first_word = lane_index * words_per_lane;
    let last_word = min(first_word + words_per_lane, words);
    for (var word = first_word; word < last_word; word += 1u) {
        var packed = 0u;
        for (var lane = 0u; lane < 4u; lane += 1u) {
            let pixel = word * 4u + lane;
            if pixel < stored_width * ch {
                let row = pixel / stored_width;
                let packed_col = pixel % stored_width;
                let col = packed_col + select(0u, interior_end - interior_start, packed_col >= interior_start);
                let strip = (y0 + row) / 4u;
                let strip_row = (y0 + row) % 4u;
                if row != previous_row {
                    key0 = paths[pi].grid_base + strip * paths[pi].grid_w;
                    index = lower_bound(key0 + x0 + col);
                    winding = atomicLoad(&work.words[paths[pi].row_base + y0 + row]);
                    if index > 0u && sort_strip_key(index - 1u) >= key0 {
                        winding = coverage[prev_group_address(index - 1u) + 1u + strip_row];
                    }
                    previous_row = row;
                }
                let strip_key = key0 + x0 + col;
                while index < n && sort_strip_key(index) < strip_key {
                    let group = group_address(index);
                    winding = coverage[group + 1u + strip_row];
                    index = coverage[group];
                }
                var q: u32;
                if index < n && sort_strip_key(index) == strip_key {
                    q = (coverage[group_address(index) + 5u] >> (strip_row * 8u)) & 0xffu;
                } else {
                    q = select(0u, 255u, inside(bitcast<i32>(winding), rule) != 0.0);
                }
                packed |= q << (lane * 8u);
            }
        }
        arena[tex + word] = packed;
    }
}
