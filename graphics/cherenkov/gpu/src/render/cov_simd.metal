#include <metal_stdlib>
#include <simd/simd.h>

using namespace metal;

constant uint FULL_RUN_MIN = 8u;
constant uint PARTIAL_GAP_MAX = 8u;
constant float F_INF = 3.4e38f;

constant uint NODE_WORDS = 4u;
constant uint ACTIVE_TILE_WORDS = 6u;
constant uint COMPLEX_PIX_WORDS = 4u;
constant uint COMPLEX_DIRECT_MAX = 16u;
constant uint SEG_MASK = 0x00ffffffu;
constant uint LEFT_IN_BIT = 0x01000000u;
constant uint LEFT_OUT_BIT = 0x02000000u;
constant uint HORIZ_BIT = 0x04000000u;
constant uint UP_BIT = 0x08000000u;
constant uint COMPLEX_TAG = 0xc0000000u;
constant uint PATCHED_BIT = 0x80000000u;

struct GpuPath {
    atomic_uint atom[8];
    uint elem_base;
    uint elem_count;
    uint seg_base;
    uint seg_count;
    uint grid_base;
    uint texel_base;
    uint inst_base;
    uint rule;
    uint grid_w;
    uint grid_h;
    uint row_base;
    uint strip_base;
    float4 affine;
    float2 translate;
    float2 clip_hi;
    uint tile_base;
    float bound_y;
    float rect_x;
    float rect_y;
    uint rect_w;
    uint rect_h;
    float2 clip_lo;
    uint stroke_base;
    float half_width;
    float miter_limit;
    uint cap_word;
    uint dash_base;
    uint dash_entries;
    uint2 dash_phase;
    uint stage_base;
    uint continues;
    float origin_x;
    float origin_y;
};

struct Params {
    uint element_total;
    uint row_total;
    uint strip_total;
    uint path_count;
    uint tile_total;
    uint nonempty_base;
    uint tile_delta_base;
    uint tile_head_base;
    uint complex_area_base;
    uint nodes_base;
    uint bin_base;
    uint active_tiles_base;
    uint complex_pix_base;
    uint _pad13;
    uint _pad14;
    uint _pad15;
    uint _pad16;
    uint _pad17;
    uint stroke_total;
    uint dash_total;
    uint dash_first;
    uint dash_blocks;
    uint scan_op;
    uint dash_words_base;
    uint scan_words_base;
    uint staging_base;
    uint list_base;
    uint seg_total;
};

struct Work {
    atomic_uint bin_count;
    atomic_uint fragment_count;
    atomic_uint active_tile_count;
    atomic_uint complex_pix_count;
    atomic_uint complex_edge_count;
    uint dash_fragments;
    atomic_uint words[1];
};

static_assert(sizeof(GpuPath) == 192, "GpuPath size must match coverage.wgsl (48 words)");
static_assert(sizeof(Params) == 112, "Params size must match coverage.wgsl (28 words)");

static inline float unordered_f32(uint value) {
    return as_type<float>(((value & 0x80000000u) != 0u) ? (value ^ 0x80000000u) : ~value);
}

static inline float4 grid_rect(uint pi, device GpuPath* paths) {
    float x0 = max(unordered_f32(atomic_load_explicit(&paths[pi].atom[0], memory_order_relaxed)) - 1.0f, paths[pi].clip_lo.x);
    float y0 = max(unordered_f32(atomic_load_explicit(&paths[pi].atom[1], memory_order_relaxed)) - 1.0f, paths[pi].clip_lo.y);
    float x1 = min(unordered_f32(atomic_load_explicit(&paths[pi].atom[2], memory_order_relaxed)) + 1.0f, paths[pi].clip_hi.x);
    float y1 = min(unordered_f32(atomic_load_explicit(&paths[pi].atom[3], memory_order_relaxed)) + 1.0f, paths[pi].clip_hi.y);
    float gx = floor(x0);
    float gy = floor(y0);
    float w = min(max(ceil(x1) - gx, 0.0f), float(paths[pi].grid_w));
    float h = min(max(ceil(y1) - gy, 0.0f), float(paths[pi].grid_h));
    return float4(gx, gy, w, h);
}

static inline uint path_for_seg(uint si, constant Params& params, device GpuPath* paths) {
    if (params.path_count == 1u) { return 0u; }
    uint lo = 0u;
    uint hi = params.path_count;
    while (lo + 1u < hi) {
        uint mid = (lo + hi) >> 1u;
        if (paths[mid].seg_base <= si) { lo = mid; } else { hi = mid; }
    }
    return lo;
}

static inline uint path_for_strip(uint si, constant Params& params, device GpuPath* paths) {
    if (params.path_count == 1u) { return 0u; }
    uint lo = 0u;
    uint hi = params.path_count;
    while (lo + 1u < hi) {
        uint mid = (lo + hi) >> 1u;
        if (paths[mid].strip_base <= si) { lo = mid; } else { hi = mid; }
    }
    return lo;
}

static inline uint path_for_tile(uint ti, constant Params& params, device GpuPath* paths) {
    if (params.path_count == 1u) { return 0u; }
    uint lo = 0u;
    uint hi = params.path_count;
    while (lo + 1u < hi) {
        uint mid = (lo + hi) >> 1u;
        if (paths[mid].tile_base <= ti) { lo = mid; } else { hi = mid; }
    }
    return lo;
}

static inline void emit_geometry(
    uint pi,
    uint slot,
    float4 bounds,
    uint texel,
    uint interior,
    device GpuPath* paths,
    device uint* arena
) {
    uint dst = paths[pi].inst_base + slot * 3u;
    uint x0 = uint(bounds.x - paths[pi].origin_x);
    uint x1 = uint(bounds.z - paths[pi].origin_x);
    uint y0 = uint(bounds.y - paths[pi].origin_y);
    uint sh = uint(bounds.w - bounds.y) - 1u;
    uint int_s = interior & 31u;
    uint int_e = (interior >> 16u) & 31u;
    arena[dst] = x0 | (x1 << 16u);
    arena[dst + 1u] = y0 | (sh << 16u) | (int_s << 18u) | (int_e << 23u);
    arena[dst + 2u] = texel;
}

// ---- Pass 2 (SIMD): emit_fragments_direct_simd (32x fewer fragment atomics) -

static inline float4 clip_forward(float4 s, float2 lo, float2 hi) {
    float2 a = s.xy;
    float2 d = s.zw - a;
    float t0 = 0.0f;
    float t1 = 1.0f;
    float ux = F_INF;
    float vx = F_INF;
    if (d.x == 0.0f) {
        if (a.x < lo.x || a.x > hi.x) { return float4(-2.0f); }
    } else {
        ux = (lo.x - a.x) / d.x;
        vx = (hi.x - a.x) / d.x;
        t0 = max(t0, min(ux, vx));
        t1 = min(t1, max(ux, vx));
    }
    float uy = F_INF;
    float vy = F_INF;
    if (d.y == 0.0f) {
        if (a.y < lo.y || a.y > hi.y) { return float4(-2.0f); }
    } else {
        uy = (lo.y - a.y) / d.y;
        vy = (hi.y - a.y) / d.y;
        t0 = max(t0, min(uy, vy));
        t1 = min(t1, max(uy, vy));
    }
    if (t1 <= t0) { return float4(-2.0f); }
    float2 p = clamp(a + d * t0, lo, hi);
    float2 q = clamp(a + d * t1, lo, hi);
    if (d.x != 0.0f) {
        if (t0 == ux) { p.x = lo.x; }
        if (t0 == vx) { p.x = hi.x; }
        if (t1 == ux) { q.x = lo.x; }
        if (t1 == vx) { q.x = hi.x; }
    }
    if (d.y != 0.0f) {
        if (t0 == uy) { p.y = lo.y; }
        if (t0 == vy) { p.y = hi.y; }
        if (t1 == uy) { q.y = lo.y; }
        if (t1 == vy) { q.y = hi.y; }
    }
    return float4(p, q);
}

static inline float4 clip_piece(float4 s, float2 lo, float2 hi) {
    bool rev = (s.x > s.z) || (s.x == s.z && s.y > s.w);
    float4 c = clip_forward(rev ? s.zwxy : s, lo, hi);
    return rev ? c.zwxy : c;
}

static inline uint2 row_col_range(float4 piece, uint max_col) {
    float x_lo = min(piece.x, piece.z);
    float x_hi = max(piece.x, piece.z);
    uint c0 = min(uint(floor(x_lo)), max_col);
    uint c1 = min(uint(floor(x_hi)), max_col);
    if (x_lo < x_hi && x_hi == float(c1) && c1 > c0) {
        c1 -= 1u;
    }
    return uint2(c0, c1);
}

struct TileRun {
    uint tile;
    uint first_slot;
    uint count;
};

static inline void flush_tile_run(
    thread TileRun& run,
    constant Params& params,
    device uint* coverage,
    device Work& work
) {
    if (run.count == 0u) { return; }
    uint old = atomic_exchange_explicit(
        &work.words[params.tile_head_base + run.tile],
        run.first_slot + run.count,
        memory_order_relaxed
    );
    coverage[params.nodes_base + run.first_slot * NODE_WORDS] = old;
    uint nw = params.nonempty_base + (run.tile >> 5u);
    uint nb = 1u << (run.tile & 31u);
    if ((atomic_load_explicit(&work.words[nw], memory_order_relaxed) & nb) == 0u) {
        atomic_fetch_or_explicit(&work.words[nw], nb, memory_order_relaxed);
    }
    run.count = 0u;
    run.tile = 0xffffffffu;
}

static inline uint pack_local_2x16(float2 v) {
    uint qx = (v.x <= 0.0f) ? 0u : max(1u, uint(rint(clamp(v.x, 0.0f, 1.0f) * 65535.0f)));
    uint qy = (v.y <= 0.0f) ? 0u : max(1u, uint(rint(clamp(v.y, 0.0f, 1.0f) * 65535.0f)));
    return qx | (qy << 16u);
}

static inline void push_batched_fragment(
    thread TileRun& run,
    uint slot,
    uint t,
    uint lc,
    uint si,
    uint row_bits,
    float4 local,
    bool owns,
    uint crossing,
    uint crossing_code,
    constant Params& params,
    device uint* coverage,
    device Work& work
) {
    if (t != run.tile) {
        flush_tile_run(run, params, coverage, work);
        run.tile = t;
        run.first_slot = slot;
        run.count = 0u;
    }
    uint dst = params.nodes_base + slot * NODE_WORDS;
    if (run.count > 0u) {
        coverage[dst] = slot;
    }
    uint packed = (si & SEG_MASK)
        | (lc << 24u)
        | (row_bits << 28u)
        | ((owns ? crossing_code : 0u) << 30u);
    coverage[dst + 1u] = packed;
    coverage[dst + 2u] = pack_local_2x16(local.xy);
    coverage[dst + 3u] = pack_local_2x16(local.zw);
    if (owns) {
        atomic_fetch_add_explicit(&work.words[params.tile_delta_base + t * 4u + row_bits], crossing, memory_order_relaxed);
    }
    run.count += 1u;
}

static inline uint2 emit_row_cols(
    thread TileRun& run,
    uint pi,
    uint si,
    uint tiles_per_strip,
    uint strip,
    uint row_bits,
    float y,
    float4 piece,
    uint2 rng,
    uint crossing,
    uint crossing_code,
    uint slot_in,
    bool claimed_in,
    constant Params& params,
    device GpuPath* paths,
    device uint* coverage,
    device Work& work
) {
    uint slot = slot_in;
    bool claimed = claimed_in;
    uint tile_row_base = paths[pi].tile_base + strip * tiles_per_strip;
    if (rng.x == rng.y) {
        uint col = rng.x;
        float2 origin = float2(float(col), y);
        float4 clipped;
        if (min(piece.x, piece.z) >= origin.x && max(piece.x, piece.z) <= origin.x + 1.0f) {
            clipped = piece;
        } else {
            clipped = clip_piece(piece, origin, origin + float2(1.0f));
        }
        if (clipped.x != -2.0f) {
            float4 local = clipped - float4(origin, origin);
            bool owns = !claimed && local.y != local.w && (local.y == 0.0f || local.w == 0.0f);
            claimed = claimed || owns;
            push_batched_fragment(
                run, slot, tile_row_base + (col >> 4u), col & 15u, si, row_bits,
                local, owns, crossing, crossing_code, params, coverage, work
            );
            slot += 1u;
        }
        return uint2(slot, uint(claimed));
    }
    bool rev = (piece.x > piece.z) || (piece.x == piece.z && piece.y > piece.w);
    float4 fwd = rev ? piece.zwxy : piece;
    float fdx = fwd.z - fwd.x;
    float fdy = fwd.w - fwd.y;
    float inv_fdx = 1.0f / fdx;
    float y_hi = y + 1.0f;
    for (uint col = rng.x; col <= rng.y; ++col) {
        float cx0 = float(col);
        float cx1 = cx0 + 1.0f;
        float x0 = max(fwd.x, cx0);
        float x1 = min(fwd.z, cx1);
        if (x1 <= x0) { continue; }
        float y0 = (x0 == fwd.x) ? fwd.y : clamp(fwd.y + fdy * ((x0 - fwd.x) * inv_fdx), y, y_hi);
        float y1 = (x1 == fwd.z) ? fwd.w : clamp(fwd.y + fdy * ((x1 - fwd.x) * inv_fdx), y, y_hi);
        float4 clipped = rev ? float4(x1, y1, x0, y0) : float4(x0, y0, x1, y1);
        float4 local = clipped - float4(cx0, y, cx0, y);
        bool owns = !claimed && local.y != local.w && (local.y == 0.0f || local.w == 0.0f);
        claimed = claimed || owns;
        push_batched_fragment(
            run, slot, tile_row_base + (col >> 4u), col & 15u, si, row_bits,
            local, owns, crossing, crossing_code, params, coverage, work
        );
        slot += 1u;
    }
    return uint2(slot, uint(claimed));
}

[[max_total_threads_per_threadgroup(64)]]
kernel void emit_fragments_direct_simd(
    uint3 gid [[thread_position_in_grid]],
    uint lid [[thread_index_in_threadgroup]],
    constant Params& params [[buffer(0)]],
    device GpuPath* paths [[buffer(2)]],
    device float4* segments [[buffer(3)]],
    device uint* coverage [[buffer(4)]],
    device Work& work [[buffer(6)]]
) {
    uint si = gid.x + gid.y * 16384u;
    if ((si & ~31u) >= params.seg_total) { return; }

    bool active = si < params.seg_total;
    uint pi = 0u;
    float4 rect = float4(0.0f);
    float4 ab = float4(0.0f);
    float min_y = 0.0f;
    float max_y = 0.0f;
    uint row_start = 0u;
    uint row_end = 0u;
    uint max_col = 0u;
    uint tiles_per_strip = 0u;
    uint total = 0u;
    float4 single_piece = float4(-2.0f);
    uint2 single_rng = uint2(0u);
    bool x_inside = false;
    float2 top_pt = float2(0.0f);
    float2 bot_pt = float2(0.0f);
    float slope_x = 0.0f;

    if (active) {
        pi = path_for_seg(si, params, paths);
        if (paths[pi].dash_entries != 0u || si >= paths[pi].seg_base + paths[pi].seg_count) {
            active = false;
        }
    }
    if (active) {
        rect = grid_rect(pi, paths);
        if (rect.z == 0.0f || rect.w == 0.0f) {
            active = false;
        }
    }
    if (active) {
        float4 s = segments[si];
        float lo = max(min(s.y, s.w) - rect.y, 0.0f);
        float hi = min(max(s.y, s.w) - rect.y, rect.w);
        if (hi < lo || lo >= rect.w || hi < 0.0f) {
            active = false;
        } else {
            row_start = uint(floor(lo));
            row_end = min(uint(floor(hi)) + 1u, uint(rect.w));
            ab = float4(s.xy - rect.xy, s.zw - rect.xy);
            min_y = min(ab.y, ab.w);
            max_y = max(ab.y, ab.w);
            max_col = uint(rect.z) - 1u;
            tiles_per_strip = (paths[pi].grid_w + 15u) >> 4u;
            if (row_start + 1u == row_end) {
                float y = float(row_start);
                if (max_y >= y && min_y < y + 1.0f) {
                    single_piece = clip_piece(ab, float2(0.0f, y), float2(rect.z, y + 1.0f));
                    if (single_piece.x != -2.0f) {
                        single_rng = row_col_range(single_piece, max_col);
                        total = single_rng.y - single_rng.x + 1u;
                    }
                }
            } else {
                x_inside = min(ab.x, ab.z) >= 0.0f && max(ab.x, ab.z) <= rect.z && (max_y > min_y);
                if (x_inside) {
                    bool rev_y = ab.y > ab.w;
                    top_pt = rev_y ? ab.zw : ab.xy;
                    bot_pt = rev_y ? ab.xy : ab.zw;
                    slope_x = (bot_pt.x - top_pt.x) / (bot_pt.y - top_pt.y);
                    for (uint row = row_start; row < row_end; ++row) {
                        float y = float(row);
                        float y_hi = y + 1.0f;
                        if (bot_pt.y <= y || top_pt.y >= y_hi) { continue; }
                        float py0 = max(top_pt.y, y);
                        float py1 = min(bot_pt.y, y_hi);
                        float px0 = (py0 == top_pt.y) ? top_pt.x : clamp(top_pt.x + (py0 - top_pt.y) * slope_x, 0.0f, rect.z);
                        float px1 = (py1 == bot_pt.y) ? bot_pt.x : clamp(top_pt.x + (py1 - top_pt.y) * slope_x, 0.0f, rect.z);
                        uint2 rng = row_col_range(float4(px0, py0, px1, py1), max_col);
                        total += rng.y - rng.x + 1u;
                    }
                } else {
                    for (uint row = row_start; row < row_end; ++row) {
                        float y = float(row);
                        if (max_y < y || min_y >= y + 1.0f) { continue; }
                        float4 piece = clip_piece(ab, float2(0.0f, y), float2(rect.z, y + 1.0f));
                        if (piece.x == -2.0f) { continue; }
                        uint2 rng = row_col_range(piece, max_col);
                        total += rng.y - rng.x + 1u;
                    }
                }
            }
        }
    }

    // 32-lane SIMD atomic coalescing on `work.fragment_count`.
    uint sum_total = simd_sum(total);
    uint base_slot = 0u;
    if (sum_total > 0u) {
        if ((lid & 31u) == 0u) {
            base_slot = atomic_fetch_add_explicit(&work.fragment_count, sum_total, memory_order_relaxed);
        }
        base_slot = simd_broadcast_first(base_slot);
    }
    uint slot = base_slot + simd_prefix_exclusive_sum(total);

    if (!active) { return; }

    float2 a = ab.xy;
    float2 b = ab.zw;
    float2 d = b - a;
    uint crossing = as_type<uint>((d.y > 0.0f) ? 1 : -1);
    uint crossing_code = (d.y > 0.0f) ? 1u : 2u;
    TileRun run = { 0xffffffffu, 0u, 0u };

    if (row_start + 1u == row_end) {
        uint row = row_start;
        float y = float(row);
        if (max_y < y || min_y >= y + 1.0f) { return; }
        bool crosses = (y >= min_y && y < max_y);
        bool claimed = !crosses;
        if (single_piece.x != -2.0f) {
            uint2 res = emit_row_cols(
                run, pi, si, tiles_per_strip, row >> 2u, row & 3u, y, single_piece, single_rng,
                crossing, crossing_code, slot, claimed, params, paths, coverage, work
            );
            claimed = res.y != 0u;
            flush_tile_run(run, params, coverage, work);
        }
        if (!claimed) {
            bool rev = (a.x > b.x) || (a.x == b.x && a.y > b.y);
            float2 origin = rev ? b : a;
            float2 direction = rev ? -d : d;
            float x = origin.x + direction.x * ((y - origin.y) / direction.y);
            if (x < 0.0f || (single_piece.x != -2.0f && min(single_piece.x, single_piece.z) == 0.0f)) {
                atomic_fetch_add_explicit(&work.words[paths[pi].row_base + row], crossing, memory_order_relaxed);
            }
        }
        return;
    }

    if (x_inside) {
        bool rev_y = ab.y > ab.w;
        for (uint row = row_start; row < row_end; ++row) {
            float y = float(row);
            float y_hi = y + 1.0f;
            if (bot_pt.y <= y || top_pt.y >= y_hi) { continue; }
            bool crosses = (y >= top_pt.y && y < bot_pt.y);
            bool claimed = !crosses;
            float py0 = max(top_pt.y, y);
            float py1 = min(bot_pt.y, y_hi);
            float px0 = (py0 == top_pt.y) ? top_pt.x : clamp(top_pt.x + (py0 - top_pt.y) * slope_x, 0.0f, rect.z);
            float px1 = (py1 == bot_pt.y) ? bot_pt.x : clamp(top_pt.x + (py1 - top_pt.y) * slope_x, 0.0f, rect.z);
            float4 piece = rev_y ? float4(px1, py1, px0, py0) : float4(px0, py0, px1, py1);
            uint2 rng = row_col_range(piece, max_col);
            uint2 res = emit_row_cols(
                run, pi, si, tiles_per_strip, row >> 2u, row & 3u, y, piece, rng,
                crossing, crossing_code, slot, claimed, params, paths, coverage, work
            );
            slot = res.x;
            claimed = res.y != 0u;
            if (!claimed && min(px0, px1) == 0.0f) {
                atomic_fetch_add_explicit(&work.words[paths[pi].row_base + row], crossing, memory_order_relaxed);
            }
        }
        flush_tile_run(run, params, coverage, work);
        return;
    }

    for (uint row = row_start; row < row_end; ++row) {
        float y = float(row);
        bool crosses = (y >= min_y && y < max_y);
        bool claimed = !crosses;
        if (max_y < y || min_y >= y + 1.0f) { continue; }
        float4 piece = float4(-2.0f);
        if (total > 0u) {
            piece = clip_piece(ab, float2(0.0f, y), float2(rect.z, y + 1.0f));
            if (piece.x != -2.0f) {
                uint2 rng = row_col_range(piece, max_col);
                uint2 res = emit_row_cols(
                    run, pi, si, tiles_per_strip, row >> 2u, row & 3u, y, piece, rng,
                    crossing, crossing_code, slot, claimed, params, paths, coverage, work
                );
                slot = res.x;
                claimed = res.y != 0u;
            }
        }
        if (!claimed) {
            bool rev = (a.x > b.x) || (a.x == b.x && a.y > b.y);
            float2 origin = rev ? b : a;
            float2 direction = rev ? -d : d;
            float x = origin.x + direction.x * ((y - origin.y) / direction.y);
            if (x < 0.0f || (piece.x != -2.0f && min(piece.x, piece.z) == 0.0f)) {
                atomic_fetch_add_explicit(&work.words[paths[pi].row_base + row], crossing, memory_order_relaxed);
            }
        }
    }
    flush_tile_run(run, params, coverage, work);
}

static inline float inside_f(int winding, uint rule) {
    if (rule == 0u) { return (winding != 0) ? 1.0f : 0.0f; }
    return float(uint(winding) & 1u);
}

static inline uint inside_bit(uint winding, uint rule) {
    if (rule == 0u) { return (winding != 0u) ? 1u : 0u; }
    return winding & 1u;
}

static inline uint pack_seed_cov(int4 seed, uint sh, uint rule) {
    uint p = (inside_f(seed.x, rule) != 0.0f) ? 255u : 0u;
    if (sh > 1u) { p |= ((inside_f(seed.y, rule) != 0.0f) ? 255u : 0u) << 8u; }
    if (sh > 2u) { p |= ((inside_f(seed.z, rule) != 0.0f) ? 255u : 0u) << 16u; }
    if (sh > 3u) { p |= ((inside_f(seed.w, rule) != 0.0f) ? 255u : 0u) << 24u; }
    return p;
}

static inline uint empty_inside_mask(uint w0, uint w1, uint w2, uint w3, uint sh, uint rule) {
    uint m = inside_bit(w0, rule);
    if (sh > 1u) { m |= inside_bit(w1, rule) << 1u; }
    if (sh > 2u) { m |= inside_bit(w2, rule) << 2u; }
    if (sh > 3u) { m |= inside_bit(w3, rule) << 3u; }
    return m;
}

static inline uint count_empty_spans(uint mask) {
    return popcount(mask & ~(mask << 1u));
}

static inline uint emit_empty_spans_at(
    uint pi,
    uint slot_in,
    float4 rect,
    uint x0,
    uint x1,
    uint sy,
    uint mask,
    device GpuPath* paths,
    device uint* arena
) {
    uint slot = slot_in;
    uint r = 0u;
    while (r < 4u) {
        if ((mask & (1u << r)) == 0u) {
            r += 1u;
            continue;
        }
        uint r_end = r + 1u;
        while (r_end < 4u && (mask & (1u << r_end)) != 0u) {
            r_end += 1u;
        }
        float4 b = float4(
            rect.x + float(x0),
            rect.y + float(sy + r),
            rect.x + float(x1),
            rect.y + float(sy + r_end)
        );
        emit_geometry(pi, slot, b, 0xffffffffu, 0u, paths, arena);
        slot += 1u;
        r = r_end;
    }
    return slot;
}

// ---- prefix_strips_simd: 32 lanes (1 SIMD group) per strip, 2 strips/TG ----

[[max_total_threads_per_threadgroup(64)]]
kernel void prefix_strips_simd(
    uint3 tgid [[threadgroup_position_in_grid]],
    uint lid [[thread_index_in_threadgroup]],
    constant Params& params [[buffer(0)]],
    device GpuPath* paths [[buffer(2)]],
    device uint* coverage [[buffer(4)]],
    device uint* arena [[buffer(5)]],
    device Work& work [[buffer(6)]]
) {
    uint tg_idx = tgid.x + tgid.y * 256u;
    uint sg = lid >> 5u;
    uint lane = lid & 31u;
    uint strip_global = tg_idx * 2u + sg;
    if (strip_global >= params.strip_total) { return; }

    uint pi = path_for_strip(strip_global, params, paths);
    uint strip = strip_global - paths[pi].strip_base;
    float4 rect = grid_rect(pi, paths);
    uint width = uint(rect.z);
    uint height = uint(rect.w);
    uint sy = strip * 4u;
    if (width == 0u || sy >= height) { return; }

    uint sh = min(4u, height - sy);
    uint rule = paths[pi].rule;
    uint tiles_per_strip = (paths[pi].grid_w + 15u) >> 4u;
    uint active_tiles_in_strip = (width + 15u) >> 4u;
    uint tile_row_base = paths[pi].tile_base + strip * tiles_per_strip;

    uint rbase = paths[pi].row_base + sy;
    uint w0 = atomic_load_explicit(&work.words[rbase], memory_order_relaxed);
    uint w1 = (sh > 1u) ? atomic_load_explicit(&work.words[rbase + 1u], memory_order_relaxed) : 0u;
    uint w2 = (sh > 2u) ? atomic_load_explicit(&work.words[rbase + 2u], memory_order_relaxed) : 0u;
    uint w3 = (sh > 3u) ? atomic_load_explicit(&work.words[rbase + 3u], memory_order_relaxed) : 0u;

    uint my_cnt = 0u;
    for (uint base = 0u; base < active_tiles_in_strip; base += 32u) {
        uint tc = base + lane;
        if (tc < active_tiles_in_strip) {
            uint t = tile_row_base + tc;
            uint word = atomic_load_explicit(&work.words[params.nonempty_base + (t >> 5u)], memory_order_relaxed);
            my_cnt += (word >> (t & 31u)) & 1u;
        }
    }
    uint active_cnt = simd_sum(my_cnt);
    if (active_cnt == 0u) {
        if (lane == 0u) {
            uint m = empty_inside_mask(w0, w1, w2, w3, sh, rule);
            if (m != 0u) {
                uint s = count_empty_spans(m);
                uint slot = atomic_fetch_add_explicit(&paths[pi].atom[4], s, memory_order_relaxed);
                emit_empty_spans_at(pi, slot, rect, 0u, width, sy, m, paths, arena);
            }
        }
        return;
    }

    uint tile_slot = 0u;
    if (lane == 0u) {
        tile_slot = atomic_fetch_add_explicit(&work.active_tile_count, active_cnt, memory_order_relaxed);
    }
    tile_slot = simd_broadcast_first(tile_slot);

    uint prev_end_tc = 0u;
    uint lower_mask = (1u << lane) - 1u;
    for (uint base = 0u; base < active_tiles_in_strip; base += 32u) {
        uint tc = base + lane;
        bool in_bounds = tc < active_tiles_in_strip;
        uint t = tile_row_base + tc;
        bool is_act = false;
        if (in_bounds) {
            uint word = atomic_load_explicit(&work.words[params.nonempty_base + (t >> 5u)], memory_order_relaxed);
            is_act = ((word >> (t & 31u)) & 1u) != 0u;
        }
        uint act_bits = uint(static_cast<uint64_t>(simd_ballot(is_act)));
        if (act_bits == 0u) { continue; }

        uint head = 0u;
        uint d0 = 0u, d1 = 0u, d2 = 0u, d3 = 0u;
        if (is_act) {
            head = atomic_load_explicit(&work.words[params.tile_head_base + t], memory_order_relaxed);
            atomic_store_explicit(&work.words[params.tile_head_base + t], 0u, memory_order_relaxed);
            uint dbase = params.tile_delta_base + t * 4u;
            d0 = atomic_load_explicit(&work.words[dbase], memory_order_relaxed);
            d1 = atomic_load_explicit(&work.words[dbase + 1u], memory_order_relaxed);
            d2 = atomic_load_explicit(&work.words[dbase + 2u], memory_order_relaxed);
            d3 = atomic_load_explicit(&work.words[dbase + 3u], memory_order_relaxed);
            atomic_store_explicit(&work.words[dbase], 0u, memory_order_relaxed);
            atomic_store_explicit(&work.words[dbase + 1u], 0u, memory_order_relaxed);
            atomic_store_explicit(&work.words[dbase + 2u], 0u, memory_order_relaxed);
            atomic_store_explicit(&work.words[dbase + 3u], 0u, memory_order_relaxed);
        }

        uint pre0 = w0 + simd_prefix_exclusive_sum(d0);
        uint pre1 = w1 + simd_prefix_exclusive_sum(d1);
        uint pre2 = w2 + simd_prefix_exclusive_sum(d2);
        uint pre3 = w3 + simd_prefix_exclusive_sum(d3);

        uint prev_act = act_bits & lower_mask;
        uint gap_spans = 0u;
        uint gap_x0 = 0u;
        uint gap_mask = 0u;
        if (is_act) {
            uint my_slot = tile_slot + popcount(prev_act);
            uint at_base = params.active_tiles_base + my_slot * ACTIVE_TILE_WORDS;
            coverage[at_base] = t;
            coverage[at_base + 1u] = head;
            coverage[at_base + 2u] = pre0;
            coverage[at_base + 3u] = pre1;
            coverage[at_base + 4u] = pre2;
            coverage[at_base + 5u] = pre3;

            uint gap_start_tc = (prev_act == 0u) ? prev_end_tc : (base + (31u - clz(prev_act)) + 1u);
            if (tc > gap_start_tc) {
                gap_mask = empty_inside_mask(pre0, pre1, pre2, pre3, sh, rule);
                if (gap_mask != 0u) {
                    gap_spans = count_empty_spans(gap_mask);
                    gap_x0 = gap_start_tc * 16u;
                }
            }
        }

        uint total_gap_spans = simd_sum(gap_spans);
        if (total_gap_spans != 0u) {
            uint base_slot = 0u;
            if (lane == 0u) {
                base_slot = atomic_fetch_add_explicit(&paths[pi].atom[4], total_gap_spans, memory_order_relaxed);
            }
            base_slot = simd_broadcast_first(base_slot);
            uint my_gap_off = simd_prefix_exclusive_sum(gap_spans);
            if (gap_spans != 0u) {
                emit_empty_spans_at(pi, base_slot + my_gap_off, rect, gap_x0, tc * 16u, sy, gap_mask, paths, arena);
            }
        }

        tile_slot += popcount(act_bits);
        prev_end_tc = base + (31u - clz(act_bits)) + 1u;
        w0 = simd_shuffle(pre0 + d0, 31u);
        w1 = simd_shuffle(pre1 + d1, 31u);
        w2 = simd_shuffle(pre2 + d2, 31u);
        w3 = simd_shuffle(pre3 + d3, 31u);
    }

    if (lane == 0u && prev_end_tc < active_tiles_in_strip) {
        uint m = empty_inside_mask(w0, w1, w2, w3, sh, rule);
        if (m != 0u) {
            uint s = count_empty_spans(m);
            uint slot = atomic_fetch_add_explicit(&paths[pi].atom[4], s, memory_order_relaxed);
            emit_empty_spans_at(pi, slot, rect, prev_end_tc * 16u, width, sy, m, paths, arena);
        }
    }
}

// ---- Analytic cell integration helpers (NODE_WORDS = 4 zero-preserving unorm2x16)

static inline float4 load_node_local(uint u, constant Params& params, device uint* coverage) {
    uint base = params.nodes_base + u * NODE_WORDS + 2u;
    return float4(
        unpack_unorm2x16_to_float(coverage[base]),
        unpack_unorm2x16_to_float(coverage[base + 1u])
    );
}

static inline float2 line_key(float4 s) {
    float slope = (s.z - s.x) / (s.w - s.y);
    return float2(s.x - s.y * slope, s.x + (1.0f - s.y) * slope);
}

struct Order {
    uint above;
    uint below;
    float swap;
};

static inline Order order_seg(uint seg, float2 key, uint other_seg, float2 other_key) {
    bool tie = other_seg < seg;
    bool top = (other_key.x == key.x)
        ? (other_key.y < key.y || (other_key.y == key.y && tie))
        : (other_key.x < key.x);
    bool bottom = (other_key.y == key.y)
        ? (other_key.x < key.x || (other_key.x == key.x && tie))
        : (other_key.y < key.y);
    float swap = F_INF;
    if (top != bottom) {
        float2 first = tie ? other_key : key;
        float2 second = tie ? key : other_key;
        float g0 = second.x - first.x;
        float g1 = second.y - first.y;
        swap = g0 / (g0 - g1);
    }
    return Order { top ? 1u : 0u, bottom ? 1u : 0u, swap };
}

static inline float cell_area_1(float4 e, int seed, uint rule) {
    bool has_in = (e.x == 0.0f && e.y > 0.0f);
    bool has_out = (e.z == 0.0f && e.w > 0.0f);
    float area;
    if (!has_in && !has_out) {
        area = inside_f(seed, rule);
    } else if (has_in && !has_out) {
        area = inside_f(seed, rule) * e.y + inside_f(seed - 1, rule) * (1.0f - e.y);
    } else if (!has_in && has_out) {
        area = inside_f(seed, rule) * e.w + inside_f(seed + 1, rule) * (1.0f - e.w);
    } else {
        float ya = min(e.y, e.w);
        float yb = max(e.y, e.w);
        int w_mid = seed + ((e.w < e.y) ? 1 : -1);
        area = inside_f(seed, rule) * (1.0f - (yb - ya)) + inside_f(w_mid, rule) * (yb - ya);
    }
    float dy = e.w - e.y;
    if (dy != 0.0f) {
        float mid_x = 0.5f * (e.x + e.z);
        float mid_y = 0.5f * (e.y + e.w);
        int w = seed;
        if (has_in && e.y <= mid_y) { w -= 1; }
        if (has_out && e.w <= mid_y) { w += 1; }
        int transition = (dy > 0.0f) ? 1 : -1;
        float change = inside_f(w + transition, rule) - inside_f(w, rule);
        area += change * (1.0f - mid_x) * abs(dy);
    }
    return clamp(area, 0.0f, 1.0f);
}

static inline float edge_contrib_2(
    float4 e,
    uint seg,
    float4 o,
    uint other_seg,
    int seed,
    uint rule
) {
    float2 a = e.xy;
    float2 d = e.zw - a;
    if (d.y == 0.0f) { return 0.0f; }
    float2 lkey = line_key(e);
    float e_min_y = min(a.y, e.w);
    float e_max_y = max(a.y, e.w);
    int transition = (d.y > 0.0f) ? 1 : -1;
    float o_min_y = min(o.y, o.w);
    float o_max_y = max(o.y, o.w);
    float split_t = 1.0f;
    bool has_ord = false;
    Order ord = Order { 0u, 0u, F_INF };
    if (o_max_y > e_min_y && o_min_y < e_max_y) {
        if (o.y == o.w) {
            float x = lkey.x + (lkey.y - lkey.x) * o.y;
            if (x >= min(o.x, o.z) && x <= max(o.x, o.z)) {
                float hit = (o.y - a.y) / d.y;
                if (hit > 0.0f && hit < 1.0f) { split_t = hit; }
            }
        } else {
            ord = order_seg(seg, lkey, other_seg, line_key(o));
            has_ord = true;
            if (ord.swap != F_INF) {
                float hit = (ord.swap - a.y) / d.y;
                if (hit > 0.0f && hit < 1.0f) { split_t = hit; }
            }
        }
    }
    int o_wind = (o.w > o.y) ? 1 : -1;
    float area = 0.0f;
    uint pieces = (split_t < 1.0f) ? 2u : 1u;
    for (uint pi_seg = 0u; pi_seg < pieces; ++pi_seg) {
        float t0 = (pi_seg == 0u) ? 0.0f : split_t;
        float t1 = (pi_seg == 0u) ? split_t : 1.0f;
        float2 mid = a + d * (0.5f * (t0 + t1));
        int w = seed;
        if (e.x == 0.0f && e.y > 0.0f && e.y <= mid.y) { w -= 1; }
        if (e.z == 0.0f && e.w > 0.0f && e.w <= mid.y) { w += 1; }
        if (o.x == 0.0f && o.y > 0.0f && o.y <= mid.y) { w -= 1; }
        if (o.z == 0.0f && o.w > 0.0f && o.w <= mid.y) { w += 1; }
        if (has_ord && mid.y >= o_min_y && mid.y < o_max_y) {
            if (((mid.y < ord.swap) ? ord.above : ord.below) != 0u) {
                w += o_wind;
            }
        }
        float change = inside_f(w + transition, rule) - inside_f(w, rule);
        area += change * (1.0f - mid.x) * abs(d.y) * (t1 - t0);
    }
    return area;
}

static inline float cell_area_2(float4 e0, uint seg0, float4 e1, uint seg1, int seed, uint rule) {
    float area;
    bool has_left = (e0.x == 0.0f && e0.y > 0.0f) || (e0.z == 0.0f && e0.w > 0.0f)
        || (e1.x == 0.0f && e1.y > 0.0f) || (e1.z == 0.0f && e1.w > 0.0f);
    if (!has_left) {
        area = inside_f(seed, rule);
    } else {
        area = 0.0f;
        float y = 0.0f;
        uint step = 0u;
        while (y < 1.0f && step < 6u) {
            step += 1u;
            float end = 1.0f;
            if (e0.x == 0.0f && e0.y > y) { end = min(end, e0.y); }
            if (e0.z == 0.0f && e0.w > y) { end = min(end, e0.w); }
            if (e1.x == 0.0f && e1.y > y) { end = min(end, e1.y); }
            if (e1.z == 0.0f && e1.w > y) { end = min(end, e1.w); }
            float mid_y = (y + end) * 0.5f;
            int w = seed;
            if (e0.x == 0.0f && e0.y > 0.0f && e0.y <= mid_y) { w -= 1; }
            if (e0.z == 0.0f && e0.w > 0.0f && e0.w <= mid_y) { w += 1; }
            if (e1.x == 0.0f && e1.y > 0.0f && e1.y <= mid_y) { w -= 1; }
            if (e1.z == 0.0f && e1.w > 0.0f && e1.w <= mid_y) { w += 1; }
            area += inside_f(w, rule) * (end - y);
            y = end;
        }
    }
    area += edge_contrib_2(e0, seg0, e1, seg1, seed, rule);
    area += edge_contrib_2(e1, seg1, e0, seg0, seed, rule);
    return clamp(area, 0.0f, 1.0f);
}

static inline void prepare_complex_pixel(
    uint pslot,
    uint phead,
    uint cnt,
    int seed,
    uint rule,
    uint tile_cx_head,
    uint col,
    uint row,
    constant Params& params,
    device uint* coverage,
    device Work& work
) {
    if (cnt > COMPLEX_DIRECT_MAX) {
        atomic_store_explicit(&work.complex_edge_count, 1u, memory_order_relaxed);
    }
    bool has_left = false;
    uint pcur = phead;
    while (pcur != 0u) {
        uint u = pcur - 1u;
        uint nbase = params.nodes_base + u * NODE_WORDS;
        uint next = coverage[nbase];
        uint seg = coverage[nbase + 1u] & SEG_MASK;
        float4 loc = load_node_local(u, params, coverage);
        uint flags = seg | COMPLEX_TAG;
        if (loc.x == 0.0f && loc.y > 0.0f) { flags |= LEFT_IN_BIT; has_left = true; }
        if (loc.z == 0.0f && loc.w > 0.0f) { flags |= LEFT_OUT_BIT; has_left = true; }
        if (loc.y == loc.w) {
            flags |= HORIZ_BIT;
        } else if (loc.w > loc.y) {
            flags |= UP_BIT;
        }
        if (next == 0u) {
            coverage[nbase] = 0x80000000u | pslot;
        }
        coverage[nbase + 1u] = flags;
        pcur = next;
    }
    uint pbase = params.complex_pix_base + pslot * COMPLEX_PIX_WORDS;
    coverage[pbase] = phead;
    coverage[pbase + 1u] = rule | (has_left ? 2u : 0u) | (cnt << 2u);
    coverage[pbase + 2u] = as_type<uint>(seed);
    coverage[pbase + 3u] = (tile_cx_head << 6u) | (col << 2u) | row;
}

// ---- tile_solve_and_emit_simd: 1 thread/tile + 32-lane SIMD atomic coalescing

[[max_total_threads_per_threadgroup(64)]]
kernel void tile_solve_and_emit_simd(
    uint3 gid [[thread_position_in_grid]],
    uint lid [[thread_index_in_threadgroup]],
    constant Params& params [[buffer(0)]],
    device GpuPath* paths [[buffer(2)]],
    device uint* coverage [[buffer(4)]],
    device uint* arena [[buffer(5)]],
    device Work& work [[buffer(6)]]
) {
    uint idx = gid.x + gid.y * 16384u;
    uint active_total = atomic_load_explicit(&work.active_tile_count, memory_order_relaxed);
    if ((idx & ~31u) >= active_total) { return; }

    bool valid = idx < active_total;
    uint pi = 0u;
    float4 rect = float4(0.0f);
    uint width = 0u;
    uint height = 0u;
    uint tile_x0 = 0u;
    uint sy = 0u;
    uint tile_w = 0u;
    uint sh = 0u;
    uint rule = 0u;

    // Keep per-tile 16-column scratch in bank-conflict-free on-chip threadgroup
    // SRAM (4 KiB per 64-thread workgroup) instead of a thread-local array, which
    // avoids Metal's 2 MiB permanent per-pipeline thread-memory stack allocation
    // and eliminates device-memory stack spills inside the column loop.
    threadgroup uint tg_buf[16 * 64];
    uint is_full = 0u;
    uint is_partial = 0u;
    uint empty_full_mask = 0u;
    uint tile_cx_head = 0u;
    uint cov_mask = 0u;
    uint active_cols = 0u;
    uint tile_insts = 0u;
    uint tile_words = 0u;

    if (valid) {
        uint at_base = params.active_tiles_base + idx * ACTIVE_TILE_WORDS;
        uint t = coverage[at_base];
        uint tile_head = coverage[at_base + 1u];
        int4 seed = int4(
            as_type<int>(coverage[at_base + 2u]),
            as_type<int>(coverage[at_base + 3u]),
            as_type<int>(coverage[at_base + 4u]),
            as_type<int>(coverage[at_base + 5u])
        );

        pi = path_for_tile(t, params, paths);
        rect = grid_rect(pi, paths);
        width = uint(rect.z);
        height = uint(rect.w);
        if (width == 0u || height == 0u) {
            valid = false;
        } else {
            uint tiles_per_strip = (paths[pi].grid_w + 15u) >> 4u;
            uint local_t = t - paths[pi].tile_base;
            uint strip = local_t / tiles_per_strip;
            uint tile_col = local_t - strip * tiles_per_strip;
            sy = strip * 4u;
            tile_x0 = tile_col * 16u;
            tile_w = min(16u, width - tile_x0);
            sh = min(4u, height - sy);
            rule = paths[pi].rule;

            uint col_mask = 0u;
            uint cur = tile_head;
            uint nodes_base = params.nodes_base;
            while (cur != 0u) {
                uint u = cur - 1u;
                uint nbase = nodes_base + u * NODE_WORDS;
                uint next = coverage[nbase];
                uint packed = coverage[nbase + 1u];
                uint lc = (packed >> 24u) & 15u;
                uint bit = 1u << lc;
                uint slot_idx = (lc << 6u) | lid;
                coverage[nbase] = ((col_mask & bit) != 0u) ? tg_buf[slot_idx] : 0u;
                tg_buf[slot_idx] = cur;
                col_mask |= bit;
                cur = next;
            }

            cov_mask = 0xffffffffu >> ((4u - sh) * 8u);
            uint tile_mask = (1u << tile_w) - 1u;
            uint seed_packed = pack_seed_cov(seed, sh, rule) & cov_mask;

            uint prev_c = 0u;
            uint rem_mask = col_mask & tile_mask;
            while (rem_mask != 0u) {
                uint c = ctz(rem_mask);
                rem_mask &= rem_mask - 1u;
                if (c > prev_c) {
                    uint gap_mask = ((1u << c) - 1u) & ~((1u << prev_c) - 1u);
                    if (seed_packed == cov_mask) {
                        is_full |= gap_mask;
                        empty_full_mask |= gap_mask;
                    } else if (seed_packed != 0u) {
                        is_partial |= gap_mask;
                        for (uint ec = prev_c; ec < c; ++ec) {
                            tg_buf[(ec << 6u) | lid] = seed_packed;
                        }
                    }
                }

                uint4 counts = uint4(0u);
                uint4 first_u = uint4(0u);
                uint4 second_u = uint4(0u);
                uint4 pix_head = uint4(0u);
                int4 delta = int4(0);
                uint col_cur = tg_buf[(c << 6u) | lid];
                while (col_cur != 0u) {
                    uint u = col_cur - 1u;
                    uint nbase = nodes_base + u * NODE_WORDS;
                    uint next = coverage[nbase];
                    uint packed = coverage[nbase + 1u];
                    uint r = (packed >> 28u) & 3u;
                    uint cc = packed >> 30u;
                    if (cc == 1u) {
                        delta[r] += 1;
                    } else if (cc == 2u) {
                        delta[r] -= 1;
                    }
                    uint cnt = counts[r];
                    if (cnt == 0u) {
                        first_u[r] = u;
                    } else if (cnt == 1u) {
                        second_u[r] = u;
                    } else if (cnt == 2u) {
                        uint u0 = first_u[r];
                        uint u1 = second_u[r];
                        coverage[nodes_base + u0 * NODE_WORDS] = 0u;
                        coverage[nodes_base + u1 * NODE_WORDS] = u0 + 1u;
                        coverage[nbase] = u1 + 1u;
                        pix_head[r] = col_cur;
                    } else {
                        coverage[nbase] = pix_head[r];
                        pix_head[r] = col_cur;
                    }
                    counts[r] = cnt + 1u;
                    col_cur = next;
                }

                uint out_packed = 0u;
                uint cx_row_mask = 0u;
                uint cx_in_col = 0u;
                for (uint r = 0u; r < sh; ++r) {
                    uint cnt = counts[r];
                    uint q = 0u;
                    if (cnt == 0u) {
                        q = (seed_packed >> (r * 8u)) & 0xffu;
                    } else if (cnt == 1u) {
                        float v = cell_area_1(load_node_local(first_u[r], params, coverage), seed[r], rule);
                        q = uint(clamp(v, 0.0f, 1.0f) * 255.0f + 0.5f);
                    } else if (cnt == 2u) {
                        uint u0 = first_u[r];
                        uint u1 = second_u[r];
                        uint seg0 = coverage[nodes_base + u0 * NODE_WORDS + 1u] & SEG_MASK;
                        uint seg1 = coverage[nodes_base + u1 * NODE_WORDS + 1u] & SEG_MASK;
                        float v = cell_area_2(load_node_local(u0, params, coverage), seg0, load_node_local(u1, params, coverage), seg1, seed[r], rule);
                        q = uint(clamp(v, 0.0f, 1.0f) * 255.0f + 0.5f);
                    } else {
                        cx_row_mask |= 1u << r;
                        cx_in_col += 1u;
                    }
                    out_packed |= q << (r * 8u);
                }

                tg_buf[(c << 6u) | lid] = out_packed;
                if (cx_row_mask != 0u) {
                    is_partial |= 1u << c;
                    uint pslot = atomic_fetch_add_explicit(&work.complex_pix_count, cx_in_col, memory_order_relaxed);
                    for (uint r = 0u; r < sh; ++r) {
                        if ((cx_row_mask & (1u << r)) == 0u) { continue; }
                        prepare_complex_pixel(pslot, pix_head[r], counts[r], seed[r], rule, tile_cx_head, c, r, params, coverage, work);
                        tile_cx_head = pslot + 1u;
                        pslot += 1u;
                    }
                } else {
                    uint p = out_packed & cov_mask;
                    if (p == cov_mask) {
                        is_full |= 1u << c;
                    } else if (p != 0u) {
                        is_partial |= 1u << c;
                    }
                }

                if (delta.x != 0 || delta.y != 0 || delta.z != 0 || delta.w != 0) {
                    seed += delta;
                    seed_packed = pack_seed_cov(seed, sh, rule) & cov_mask;
                }
                prev_c = c + 1u;
            }
            if (prev_c < tile_w) {
                uint gap_mask = tile_mask & ~((1u << prev_c) - 1u);
                if (seed_packed == cov_mask) {
                    is_full |= gap_mask;
                    empty_full_mask |= gap_mask;
                } else if (seed_packed != 0u) {
                    is_partial |= gap_mask;
                    for (uint ec = prev_c; ec < tile_w; ++ec) {
                        tg_buf[(ec << 6u) | lid] = seed_packed;
                    }
                }
            }

            uint fm = is_full;
            while (fm != 0u) {
                uint start = ctz(fm);
                uint run_len = ctz(~(fm >> start));
                uint run_mask = ((1u << run_len) - 1u) << start;
                if (run_len < FULL_RUN_MIN) {
                    is_full &= ~run_mask;
                    is_partial |= run_mask;
                }
                fm &= ~run_mask;
            }
            if (is_partial != 0u) {
                uint non_empty = is_full | is_partial;
                uint em = (~non_empty) & tile_mask;
                while (em != 0u) {
                    uint start = ctz(em);
                    uint gap_len = ctz(~(em >> start));
                    uint end = start + gap_len;
                    uint gap_mask = ((1u << gap_len) - 1u) << start;
                    if (start > 0u && end < tile_w
                        && (is_partial & (1u << (start - 1u))) != 0u
                        && (is_partial & (1u << end)) != 0u
                        && gap_len <= PARTIAL_GAP_MAX) {
                        for (uint gc = start; gc < end; ++gc) {
                            tg_buf[(gc << 6u) | lid] = 0u;
                        }
                        is_partial |= gap_mask;
                    }
                    em &= ~gap_mask;
                }
            }

            active_cols = is_full | is_partial;
            if (active_cols != 0u) {
                uint x = ctz(active_cols);
                while (x < tile_w) {
                    uint rem_active = active_cols >> x;
                    if (rem_active == 0u) { break; }
                    x += ctz(rem_active);
                    uint x0 = x;
                    if ((is_partial & (1u << x0)) == 0u) {
                        uint full_len = ctz(~(is_full >> x0));
                        uint full_end = x0 + full_len;
                        if (full_end < tile_w && (is_partial & (1u << full_end)) != 0u) {
                            uint p_len = ctz(~(is_partial >> full_end));
                            tile_insts += 1u;
                            tile_words += (p_len * sh + 3u) >> 2u;
                            x = full_end + p_len;
                        } else {
                            tile_insts += 1u;
                            x = full_end;
                        }
                        continue;
                    }
                    uint end = x0 + ctz(~(is_partial >> x0));
                    uint interior_len = 0u;
                    if (end < tile_w && (is_full & (1u << end)) != 0u) {
                        uint full_len = ctz(~(is_full >> end));
                        uint full_end = end + full_len;
                        interior_len = full_len;
                        if (full_end < tile_w && (is_partial & (1u << full_end)) != 0u) {
                            end = full_end + ctz(~(is_partial >> full_end));
                        } else {
                            end = full_end;
                        }
                    }
                    tile_insts += 1u;
                    uint stored_width = (end - x0) - interior_len;
                    tile_words += (stored_width * sh + 3u) >> 2u;
                    x = end;
                }
            }
        }
    }

    // 32-lane SIMD atomic coalescing on `paths[pi].atom[4]` and `atom[6]`.
    bool has_work = valid && tile_insts > 0u;
    uint pi0 = simd_broadcast_first(pi);
    bool all_same_pi = simd_all(!has_work || (pi == pi0)) && simd_any(has_work);
    uint slot = 0u;
    uint tex_off = 0u;
    if (all_same_pi) {
        uint inst_contrib = has_work ? tile_insts : 0u;
        uint word_contrib = has_work ? tile_words : 0u;
        uint sum_insts = simd_sum(inst_contrib);
        uint sum_words = simd_sum(word_contrib);
        uint base_slot = 0u;
        uint base_tex = 0u;
        if ((lid & 31u) == 0u) {
            base_slot = atomic_fetch_add_explicit(&paths[pi0].atom[4], sum_insts, memory_order_relaxed);
            if (sum_words > 0u) {
                base_tex = atomic_fetch_add_explicit(&paths[pi0].atom[6], sum_words, memory_order_relaxed);
            }
        }
        slot = simd_broadcast_first(base_slot) + simd_prefix_exclusive_sum(inst_contrib);
        tex_off = simd_broadcast_first(base_tex) + simd_prefix_exclusive_sum(word_contrib);
    } else if (has_work) {
        slot = atomic_fetch_add_explicit(&paths[pi].atom[4], tile_insts, memory_order_relaxed);
        if (tile_words > 0u) {
            tex_off = atomic_fetch_add_explicit(&paths[pi].atom[6], tile_words, memory_order_relaxed);
        }
    }

    if (!has_work) { return; }

    uint x = ctz(active_cols);
    while (x < tile_w) {
        uint rem_active = active_cols >> x;
        if (rem_active == 0u) { break; }
        x += ctz(rem_active);
        uint x0 = x;
        uint end = 0u;
        uint interior = 0u;
        uint interior_start = 0u;
        uint interior_len = 0u;
        if ((is_partial & (1u << x0)) == 0u) {
            uint full_len = ctz(~(is_full >> x0));
            uint full_end = x0 + full_len;
            if (full_end < tile_w && (is_partial & (1u << full_end)) != 0u) {
                interior_start = 0u;
                interior_len = full_len;
                interior = full_len << 16u;
                end = full_end + ctz(~(is_partial >> full_end));
            } else {
                float4 b = float4(
                    rect.x + float(tile_x0 + x0),
                    rect.y + float(sy),
                    rect.x + float(tile_x0 + full_end),
                    rect.y + float(sy + sh)
                );
                emit_geometry(pi, slot, b, 0xffffffffu, 0u, paths, arena);
                slot += 1u;
                x = full_end;
                continue;
            }
        } else {
            end = x0 + ctz(~(is_partial >> x0));
            if (end < tile_w && (is_full & (1u << end)) != 0u) {
                uint full_start = end;
                uint full_len = ctz(~(is_full >> full_start));
                uint full_end = full_start + full_len;
                interior_start = full_start - x0;
                interior_len = full_len;
                interior = interior_start | ((full_end - x0) << 16u);
                if (full_end < tile_w && (is_partial & (1u << full_end)) != 0u) {
                    end = full_end + ctz(~(is_partial >> full_end));
                } else {
                    end = full_end;
                }
            }
        }
        float4 b = float4(
            rect.x + float(tile_x0 + x0),
            rect.y + float(sy),
            rect.x + float(tile_x0 + end),
            rect.y + float(sy + sh)
        );
        emit_geometry(pi, slot, b, tex_off, interior, paths, arena);
        slot += 1u;

        uint stored_width = (end - x0) - interior_len;
        uint dst_base = paths[pi].texel_base + tex_off;
        uint out_w = 0u;
        if (sh == 4u && (stored_width & 3u) == 0u) {
            // Fast 4x4 byte-transpose path: reads each `buf[col]` once instead
            // of 4 times and emits plain coalesced word stores with zero branches.
            uint row_words = stored_width >> 2u;
            for (uint w4 = 0u; w4 < row_words; ++w4) {
                uint p0 = w4 * 4u;
                uint c0 = x0 + p0 + ((p0 >= interior_start) ? interior_len : 0u);
                uint c1 = x0 + p0 + 1u + ((p0 + 1u >= interior_start) ? interior_len : 0u);
                uint c2 = x0 + p0 + 2u + ((p0 + 2u >= interior_start) ? interior_len : 0u);
                uint c3 = x0 + p0 + 3u + ((p0 + 3u >= interior_start) ? interior_len : 0u);
                uint v0 = ((empty_full_mask & (1u << c0)) != 0u) ? cov_mask : tg_buf[(c0 << 6u) | lid];
                uint v1 = ((empty_full_mask & (1u << c1)) != 0u) ? cov_mask : tg_buf[(c1 << 6u) | lid];
                uint v2 = ((empty_full_mask & (1u << c2)) != 0u) ? cov_mask : tg_buf[(c2 << 6u) | lid];
                uint v3 = ((empty_full_mask & (1u << c3)) != 0u) ? cov_mask : tg_buf[(c3 << 6u) | lid];
                arena[dst_base + w4] =
                    (v0 & 0xffu) | ((v1 & 0xffu) << 8u) | ((v2 & 0xffu) << 16u) | ((v3 & 0xffu) << 24u);
                arena[dst_base + row_words + w4] =
                    ((v0 >> 8u) & 0xffu) | (((v1 >> 8u) & 0xffu) << 8u) | (((v2 >> 8u) & 0xffu) << 16u) | (((v3 >> 8u) & 0xffu) << 24u);
                arena[dst_base + row_words * 2u + w4] =
                    ((v0 >> 16u) & 0xffu) | (((v1 >> 16u) & 0xffu) << 8u) | (((v2 >> 16u) & 0xffu) << 16u) | (((v3 >> 16u) & 0xffu) << 24u);
                arena[dst_base + row_words * 3u + w4] =
                    (v0 >> 24u) | ((v1 >> 24u) << 8u) | ((v2 >> 24u) << 16u) | ((v3 >> 24u) << 24u);
            }
            out_w = stored_width;
        } else {
            uint cur_word = 0u;
            uint cur_byte = 0u;
            for (uint r = 0u; r < sh; ++r) {
                uint shift = r * 8u;
                for (uint pc = 0u; pc < stored_width; ++pc) {
                    uint col = x0 + pc + ((pc >= interior_start) ? interior_len : 0u);
                    uint col_val = ((empty_full_mask & (1u << col)) != 0u) ? cov_mask : tg_buf[(col << 6u) | lid];
                    uint q = (col_val >> shift) & 0xffu;
                    cur_word |= q << (cur_byte * 8u);
                    cur_byte += 1u;
                    if (cur_byte == 4u) {
                        arena[dst_base + out_w] = cur_word;
                        out_w += 1u;
                        cur_word = 0u;
                        cur_byte = 0u;
                    }
                }
            }
            if (cur_byte != 0u) {
                arena[dst_base + out_w] = cur_word;
                out_w += 1u;
            }
        }
        if (tile_cx_head != 0u) {
            uint rem_head = 0u;
            uint cx_cur = tile_cx_head;
            while (cx_cur != 0u) {
                uint pbase = params.complex_pix_base + (cx_cur - 1u) * COMPLEX_PIX_WORDS;
                uint w3 = coverage[pbase + 3u];
                uint next_cx = w3 >> 6u;
                uint cr = w3 & 63u;
                uint cc = cr >> 2u;
                if (cc >= x0 && cc < end) {
                    uint rr = cr & 3u;
                    uint pc = (cc - x0) - ((cc >= x0 + interior_start) ? interior_len : 0u);
                    uint byte_off = rr * stored_width + pc;
                    uint arena_word = dst_base + (byte_off >> 2u);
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

// ---- prepare_complex_and_headers_simd: fuses prepare_complex + finalize_headers

static inline void write_dispatch_args_at(device uint* args, uint base, uint count) {
    uint groups = (count + 63u) >> 6u;
    args[base] = min(groups, 256u);
    args[base + 1u] = (groups + 255u) >> 8u;
    args[base + 2u] = 1u;
}

[[max_total_threads_per_threadgroup(64)]]
kernel void prepare_complex_and_headers_simd(
    uint lid [[thread_index_in_threadgroup]],
    constant Params& params [[buffer(0)]],
    device GpuPath* paths [[buffer(2)]],
    device uint* arena [[buffer(5)]],
    device Work& work [[buffer(6)]],
    device uint* args [[buffer(8)]]
) {
    if (lid == 0u) {
        uint cx_pix = atomic_load_explicit(&work.complex_pix_count, memory_order_relaxed);
        uint has_huge = atomic_load_explicit(&work.complex_edge_count, memory_order_relaxed);
        uint edge_threads = (cx_pix > 0u && has_huge != 0u)
            ? atomic_load_explicit(&work.fragment_count, memory_order_relaxed)
            : 0u;
        write_dispatch_args_at(args, 0u, edge_threads);
        write_dispatch_args_at(args, 6u, cx_pix);
    }
    for (uint pi = lid; pi < params.path_count; pi += 64u) {
        uint count = atomic_load_explicit(&paths[pi].atom[4], memory_order_relaxed);
        uint hdr = paths[pi].inst_base - 3u;
        arena[hdr] = count;
        arena[hdr + 1u] = count;
        arena[hdr + 2u] = atomic_load_explicit(&paths[pi].atom[6], memory_order_relaxed);
    }
}
