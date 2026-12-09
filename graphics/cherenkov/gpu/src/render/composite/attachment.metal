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
    }
#else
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

#ifdef TILE_MAIN
vertex metal::float4 tile_clear_vertex(uint index [[vertex_id]]) {
    const metal::float2 points[] = {
        metal::float2(-1, -1), metal::float2(3, -1), metal::float2(-1, 3)
    };
    return metal::float4(points[index], 0, 1);
}
#endif
