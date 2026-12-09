// Native stage interfaces around the build-time naga fragment bodies.
// The family's generated module (engine_tile.metal,
// engine_tile_long.metal or engine_tile_image.metal) arrives through
// the compiler's -include flag, not an #include.

struct TileInput {
    metal::float2 local [[user(loc0), center_perspective]];
    metal::float2 device_ [[user(loc1), center_perspective]];
    uint instance [[user(loc2), flat]];
    metal::uint4 meta [[user(loc3), flat]];
    decltype(VsOut{}.color) color [[user(loc4), flat]];
    metal::float4 params [[user(loc5), flat]];
    metal::float4 shape_a [[user(loc6), flat]];
    metal::float4 shape_radii [[user(loc7), flat]];
    metal::float4 affine0 [[user(loc8), flat]];
    metal::float4 affine1 [[user(loc9), flat]];
    metal::float4 cell [[user(loc10), flat]];
};

VsOut tile_input(TileInput v, metal::float4 position, constant Globals& globals) {
    VsOut result = {};
    result.position = position;
    result.local = v.local;
    // Translating a viewport changes interpolant rounding at clip edges.
    // Device coordinates are pixel centres in the physical attachment grid.
    result.device_ = position.xy + globals.attachment_origin;
    result.instance = v.instance;
    result.meta = v.meta;
    result.color = v.color;
    result.params = v.params;
    result.shape_a = v.shape_a;
    result.shape_radii = v.shape_radii;
    result.affine0_ = v.affine0;
    result.affine1_ = v.affine1;
    result.cell = v.cell;
    return result;
}

// The image-source family's `fs_full` also takes the transfer decode
// table; the build defines TILE_IMAGE_SOURCE for that family only, with
// TILE_IMAGE_DECODE_BUFFER the table's fragment buffer index.
#ifdef TILE_IMAGE_SOURCE
#define TILE_IMAGE_DECODE_PARAM , device ImageDecode const& image_decode [[buffer(TILE_IMAGE_DECODE_BUFFER)]]
#define TILE_IMAGE_DECODE_ARG image_decode,
#else
#define TILE_IMAGE_DECODE_PARAM
#define TILE_IMAGE_DECODE_ARG
#endif

#define TILE_RESOURCES \
    TileInput v [[stage_in]], metal::float4 position [[position]], \
    constant Globals& globals [[buffer(0)]], \
    device InstanceBuffer const& instances [[buffer(1)]], \
    device StopBuffer const& stops [[buffer(2)]], \
    metal::texture2d<float> atlas [[texture(0)]], \
    metal::texture2d<float> source [[texture(1)]], \
    metal::texture2d<float> image_tex [[texture(3)]], \
    metal::texture2d<float> mask_tex [[texture(4)]], \
    metal::sampler backdrop_sampler [[sampler(0)]] \
    TILE_IMAGE_DECODE_PARAM

#if defined(TILE_LONG_GRADIENT)
#define TILE_SHADE \
    return { metal::half4(fs_full(tile_input(v, position, globals), globals, instances, stops, atlas, mask_tex, backdrop_sampler)) };
#elif defined(TILE_GLYPH)
#define TILE_SHADE \
    return { metal::half4(fs_full(tile_input(v, position, globals), globals, instances, stops, atlas, mask_tex, backdrop_sampler)) };
#elif defined(TILE_COMPOSITE_SOURCE_OVER)
#define TILE_SHADE \
    metal::float4 source_pixel = metal::float4(src); \
    metal::float4 destination_pixel = metal::float4(dst); \
    return { metal::half4(fs_full(tile_input(v, position, globals), globals, instances, stops, source_pixel, destination_pixel)) };
#else
#define TILE_SHADE \
    metal::float2 backdrop_origin = {}, backdrop_size = {}; \
    float backdrop_scale = {}; \
    float backdrop_levels = {}; \
    uint backdrop_space = {}; \
    uint backdrop_member = {}; \
    metal::float4 source_pixel = metal::float4(src); \
    metal::float4 destination_pixel = metal::float4(dst); \
    return { metal::half4(fs_full(tile_input(v, position, globals), globals, instances, stops, \
        atlas, mask_tex, source, image_tex, backdrop_sampler, TILE_IMAGE_DECODE_ARG backdrop_origin, backdrop_size, \
        backdrop_scale, backdrop_levels, backdrop_space, backdrop_member, source_pixel, \
        destination_pixel)) };
#endif

#ifdef TILE_MAIN
struct TileRrectVertexOut {
    metal::float4 position [[position]];
    metal::float2 p [[user(loc0), center_perspective]];
    metal::half4 color [[user(loc1), flat]];
    metal::float4 geom [[user(loc2), flat]];
    metal::float4 extra [[user(loc3), flat]];
    uint kind [[user(loc4), flat]];
};

vertex TileRrectVertexOut tile_rrect_vertex(
    uint vi [[vertex_id]],
    uint ii [[instance_id]],
    constant Globals& globals [[buffer(0)]],
    device InstanceBuffer const& instances [[buffer(1)]]
) {
    const uint corners[6] = {0u, 1u, 2u, 2u, 1u, 3u};
    uint corner = corners[vi];
    float sx = float(corner & 1u);
    float sy = float(corner >> 1u);
    device Instance const& inst = instances.inner[ii];
    metal::float4 b = inst.bounds;
    metal::float2 local = metal::float2(metal::mix(b.x, b.z, sx), metal::mix(b.y, b.w, sy));
    metal::half4 color = premultiplied_in_space(inst.color, globals.space) * half(inst.params.y);
    uint kind = inst.meta.x;
    if (kind == KIND_SPAN) {
        metal::float2 ndc = (local - globals.origin) / globals.size * 2.0f - 1.0f;
        return TileRrectVertexOut {
            metal::float4(ndc.x, -ndc.y, 0.0f, 1.0f),
            metal::float2(0.0f),
            color,
            metal::float4(0.0f),
            metal::float4(0.0f),
            kind
        };
    }
    metal::float4 a0 = inst.affine.inner[0];
    metal::float4 a1 = inst.affine.inner[1];
    metal::float2 dev = metal::float2(
        metal::fma(a0.x, local.x, metal::fma(a0.z, local.y, a1.x)),
        metal::fma(a0.y, local.x, metal::fma(a0.w, local.y, a1.y))
    );
    metal::float2 ndc = (dev - globals.origin) / globals.size * 2.0f - 1.0f;
    if (kind == KIND_SHADOW) {
        return TileRrectVertexOut {
            metal::float4(ndc.x, -ndc.y, 0.0f, 1.0f),
            local,
            color,
            metal::float4(inst.shape.half_.x, inst.shape.half_.y, inst.shape.aspect, 0.0f),
            metal::float4(inst.shape.radii.x, inst.shape.radii.y, inst.uv.x + 0.5f, inst.uv.y + 0.5f),
            kind
        };
    }
    metal::float2 sc = metal::abs(metal::float2(a0.x, a0.w));
    return TileRrectVertexOut {
        metal::float4(ndc.x, -ndc.y, 0.0f, 1.0f),
        local * sc,
        color,
        metal::float4(inst.shape.half_ * sc, 0.0f, 0.0f),
        inst.shape.radii * sc.x,
        kind
    };
}

inline metal::half4 tile_rrect_fast_shade(
    TileRrectVertexOut v,
    metal::texture2d<float> atlas,
    metal::sampler backdrop_sampler
) {
    if (v.kind == KIND_SPAN) {
        return v.color;
    }
    if (v.kind == KIND_SHADOW) {
        metal::float2 q = metal::min(
            metal::max(metal::abs(v.p) - v.geom.xy, metal::float2(0.0f)) * v.geom.z,
            v.extra.xy
        );
        metal::float2 uv = (v.extra.zw + q) / metal::float2(float(atlas.get_width()), float(atlas.get_height()));
        half s = half(atlas.sample(backdrop_sampler, uv, metal::level(0.0f)).x);
        return v.color * (s * s);
    }
    metal::float2 ap = metal::abs(v.p);
    metal::float2 h = v.geom.xy;
    float r = v.p.x > 0.0f
        ? (v.p.y > 0.0f ? v.extra.z : v.extra.y)
        : (v.p.y > 0.0f ? v.extra.w : v.extra.x);
    metal::float2 q = ap - h + r;
    float cov;
    if (r > 0.0f && q.x > 0.0f && q.y > 0.0f) {
        float len = metal::length(q);
        float d = len - r;
        if (d >= 0.71f) {
            return metal::half4(0.0h);
        }
        if (d <= -0.71f) {
            return v.color;
        }
        metal::float2 normal = q / metal::max(len, 1e-12f);
        cov = coverage_dir(d, normal, 1.0f, false, r);
    } else {
        metal::float2 ov = metal::max(
            metal::float2(0.0f),
            metal::min(ap + 0.5f, h) - metal::max(ap - 0.5f, -h)
        );
        cov = ov.x * ov.y;
        if (cov >= 1.0f) {
            return v.color;
        }
    }
    return v.color * half(metal::clamp(cov, 0.0f, 1.0f));
}

#define TILE_OUTPUT_MAIN(D) \
    fragment TileOutput##D tile_##D##_simple( \
        TileInput v [[stage_in]], metal::float4 position [[position]], \
        constant Globals& globals [[buffer(0)]], metal::texture2d<float> atlas [[texture(0)]], \
        metal::sampler backdrop_sampler [[sampler(0)]]) { \
        return { metal::half4(fs_simple(tile_input(v, position, globals), false, atlas, backdrop_sampler)) }; \
    } \
    fragment TileOutput##D tile_##D##_rect( \
        TileInput v [[stage_in]], metal::float4 position [[position]], \
        constant Globals& globals [[buffer(0)]], metal::texture2d<float> atlas [[texture(0)]], \
        metal::sampler backdrop_sampler [[sampler(0)]]) { \
        return { metal::half4(fs_simple_rect_body(tile_input(v, position, globals), false, atlas, backdrop_sampler)) }; \
    } \
    fragment TileOutput##D tile_##D##_rrect( \
        TileInput v [[stage_in]], metal::float4 position [[position]], \
        constant Globals& globals [[buffer(0)]], metal::texture2d<float> atlas [[texture(0)]], \
        metal::sampler backdrop_sampler [[sampler(0)]]) { \
        return { metal::half4(fs_simple_rrect(tile_input(v, position, globals), atlas, backdrop_sampler)) }; \
    } \
    fragment TileOutput##D tile_##D##_rrect_fast( \
        TileRrectVertexOut v [[stage_in]], \
        metal::texture2d<float> atlas [[texture(0)]], \
        metal::sampler backdrop_sampler [[sampler(0)]]) { \
        return { tile_rrect_fast_shade(v, atlas, backdrop_sampler) }; \
    } \
    fragment TileOutput##D tile_##D##_shadow( \
        TileInput v [[stage_in]], metal::float4 position [[position]], \
        constant Globals& globals [[buffer(0)]]) { \
        return { metal::half4(fs_shadow(tile_input(v, position, globals))) }; \
    } \
    fragment TileOutput##D tile_##D##_clear() { return { metal::half4(0) }; }
#else
#define TILE_OUTPUT_MAIN(D)
#endif

#define TILE_OUTPUT(D) \
    struct TileOutput##D { \
        metal::half4 color [[color(D), raster_order_group(D)]]; \
    }; \
    TILE_OUTPUT_MAIN(D) \
    fragment TileOutput##D tile_##D##_##D(TILE_RESOURCES, \
        metal::half4 dst [[color(D), raster_order_group(D)]]) { \
        metal::half4 src = dst; \
        TILE_SHADE \
    }

#ifdef TILE_COMPOSITE_SOURCE_OVER
struct TileCompositeVertexOut {
    metal::float4 position [[position]];
    half opacity [[user(loc0), flat]];
};

vertex TileCompositeVertexOut tile_composite_vertex(
    uint vi [[vertex_id]],
    uint ii [[instance_id]],
    constant Globals& globals [[buffer(0)]],
    device InstanceBuffer const& instances [[buffer(1)]]
) {
    const uint corners[6] = {0u, 1u, 2u, 2u, 1u, 3u};
    uint corner = corners[vi];
    float sx = float(corner & 1u);
    float sy = float(corner >> 1u);
    metal::float4 b = instances.inner[ii].bounds;
    metal::float2 p = metal::float2(metal::mix(b.x, b.z, sx), metal::mix(b.y, b.w, sy));
    metal::float2 ndc = (p - globals.origin) / globals.size * 2.0f - 1.0f;
    return TileCompositeVertexOut {
        metal::float4(ndc.x, -ndc.y, 0.0f, 1.0f),
        half(instances.inner[ii].params.y)
    };
}

inline metal::float3 tile_srgb_encode_fast(metal::float3 linear) {
    metal::float3 m = metal::abs(linear);
    metal::float3 curve = metal::select(
        m * SPACE_SRGB_SLOPE,
        metal::fma(
            metal::float3(SPACE_SRGB_SCALE),
            metal::powr(metal::max(m, metal::float3(1e-30f)), metal::float3(SPACE_SRGB_INVERSE_GAMMA)),
            metal::float3(-SPACE_SRGB_OFFSET)
        ),
        m > metal::float3(SPACE_SRGB_LINEAR_BREAK)
    );
    return metal::copysign(curve, linear);
}

inline metal::float3 tile_srgb_decode_fast(metal::float3 encoded) {
    metal::float3 m = metal::abs(encoded);
    metal::float3 curve = metal::select(
        m * (1.0f / SPACE_SRGB_SLOPE),
        metal::powr(
            (m + metal::float3(SPACE_SRGB_OFFSET)) * (1.0f / SPACE_SRGB_SCALE),
            metal::float3(SPACE_SRGB_GAMMA)
        ),
        m > metal::float3(SPACE_SRGB_ENCODED_BREAK)
    );
    return metal::copysign(curve, encoded);
}

inline metal::half4 tile_srgb_over_pixel(metal::half4 dst, metal::half4 src, half opacity) {
    metal::float4 cs = metal::float4(src) * float(opacity);
    if (cs.w == 0.0f) {
        return dst;
    }
    if (cs.w == 1.0f) {
        return metal::half4(metal::float4(SPACE_SRGB_TO_P3_ * tile_srgb_decode_fast(cs.xyz), 1.0f));
    }
    if (dst.w == half(1.0h)) {
        metal::float3 cb_srgb = tile_srgb_encode_fast(SPACE_P3_TO_SRGB * metal::float3(dst.xyz));
        metal::float3 over_rgb = metal::fma(cb_srgb, metal::float3(1.0f - cs.w), cs.xyz);
        return metal::half4(metal::float4(SPACE_SRGB_TO_P3_ * tile_srgb_decode_fast(over_rgb), 1.0f));
    }
    if (dst.w == half(0.0h)) {
        metal::float3 straight = cs.xyz / cs.w;
        return metal::half4(metal::float4((SPACE_SRGB_TO_P3_ * tile_srgb_decode_fast(straight)) * cs.w, cs.w));
    }
    metal::float4 cb = metal::float4(dst);
    metal::float3 cb_srgb = tile_srgb_encode_fast(SPACE_P3_TO_SRGB * (cb.xyz / cb.w)) * cb.w;
    metal::float4 over = metal::fma(metal::float4(cb_srgb, cb.w), metal::float4(1.0f - cs.w), cs);
    if (over.w == 0.0f) {
        return metal::half4(0.0h);
    }
    metal::float3 straight = over.xyz / over.w;
    return metal::half4(metal::float4((SPACE_SRGB_TO_P3_ * tile_srgb_decode_fast(straight)) * over.w, over.w));
}

inline metal::half4 tile_to_srgb_pixel(metal::half4 px) {
    if (px.w == half(0.0h)) {
        return metal::half4(0.0h);
    }
    if (px.w == half(1.0h)) {
        return metal::half4(metal::float4(tile_srgb_encode_fast(SPACE_P3_TO_SRGB * metal::float3(px.xyz)), 1.0f));
    }
    metal::float4 c = metal::float4(px);
    return metal::half4(metal::float4(tile_srgb_encode_fast(SPACE_P3_TO_SRGB * (c.xyz / c.w)) * c.w, c.w));
}

inline metal::half4 tile_from_srgb_pixel(metal::half4 px) {
    if (px.w == half(0.0h)) {
        return metal::half4(0.0h);
    }
    if (px.w == half(1.0h)) {
        return metal::half4(metal::float4(SPACE_SRGB_TO_P3_ * tile_srgb_decode_fast(metal::float3(px.xyz)), 1.0f));
    }
    metal::float4 c = metal::float4(px);
    return metal::half4(metal::float4((SPACE_SRGB_TO_P3_ * tile_srgb_decode_fast(c.xyz / c.w)) * c.w, c.w));
}

#define TILE_OUTPUT_COMPOSITE(D) \
    fragment TileOutput##D tile_##D##_to_srgb( \
        metal::half4 dst [[color(D), raster_order_group(D)]] \
    ) { \
        return { tile_to_srgb_pixel(dst) }; \
    } \
    fragment TileOutput##D tile_##D##_from_srgb( \
        metal::half4 dst [[color(D), raster_order_group(D)]] \
    ) { \
        return { tile_from_srgb_pixel(dst) }; \
    }

#define TILE_COMPOSITE_OVER(D,S) \
    struct TileOutput##D##_Clear##S { \
        metal::half4 dst [[color(D), raster_order_group(D)]]; \
        metal::half4 clear [[color(S), raster_order_group(S)]]; \
    }; \
    fragment TileOutput##D tile_##D##_##S##_over( \
        TileCompositeVertexOut v [[stage_in]], \
        metal::half4 src [[color(S), raster_order_group(S)]] \
    ) { \
        return { src * v.opacity }; \
    } \
    fragment TileOutput##D##_Clear##S tile_##D##_##S##_over_clear( \
        TileCompositeVertexOut v [[stage_in]], \
        metal::half4 src [[color(S), raster_order_group(S)]] \
    ) { \
        return { src * v.opacity, metal::half4(0) }; \
    } \
    fragment TileOutput##D tile_##D##_##S##_srgb_over( \
        TileCompositeVertexOut v [[stage_in]], \
        metal::half4 dst [[color(D), raster_order_group(D)]], \
        metal::half4 src [[color(S), raster_order_group(S)]] \
    ) { \
        return { tile_srgb_over_pixel(dst, src, v.opacity) }; \
    } \
    fragment TileOutput##D##_Clear##S tile_##D##_##S##_srgb_over_clear( \
        TileCompositeVertexOut v [[stage_in]], \
        metal::half4 dst [[color(D), raster_order_group(D)]], \
        metal::half4 src [[color(S), raster_order_group(S)]] \
    ) { \
        return { tile_srgb_over_pixel(dst, src, v.opacity), metal::half4(0.0h) }; \
    }
#else
#define TILE_OUTPUT_COMPOSITE(D)
#define TILE_COMPOSITE_OVER(D,S)
#endif

#define TILE_COMPOSITE(D,S) \
    fragment TileOutput##D tile_##D##_##S(TILE_RESOURCES, \
        metal::half4 dst [[color(D), raster_order_group(D)]], \
        metal::half4 src [[color(S), raster_order_group(S)]]) { \
        TILE_SHADE \
    } \
    TILE_COMPOSITE_OVER(D,S)

TILE_OUTPUT(0)
TILE_OUTPUT(1)
TILE_OUTPUT(2)
TILE_OUTPUT(3)
TILE_OUTPUT_COMPOSITE(0)
TILE_OUTPUT_COMPOSITE(1)
TILE_OUTPUT_COMPOSITE(2)
TILE_OUTPUT_COMPOSITE(3)
TILE_COMPOSITE(0,1)
TILE_COMPOSITE(0,2)
TILE_COMPOSITE(0,3)
TILE_COMPOSITE(1,0)
TILE_COMPOSITE(1,2)
TILE_COMPOSITE(1,3)
TILE_COMPOSITE(2,0)
TILE_COMPOSITE(2,1)
TILE_COMPOSITE(2,3)
TILE_COMPOSITE(3,0)
TILE_COMPOSITE(3,1)
TILE_COMPOSITE(3,2)

#if defined(TILE_MAIN) || defined(TILE_COMPOSITE_SOURCE_OVER)
vertex metal::float4 tile_clear_vertex(uint index [[vertex_id]]) {
    const metal::float2 points[] = {
        metal::float2(-1, -1), metal::float2(3, -1), metal::float2(-1, 3)
    };
    return metal::float4(points[index], 0, 1);
}
#endif
