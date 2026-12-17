// Unclipped, unmasked plain gradient fill or span (`KIND_FILL` / `KIND_SPAN`):
// skips JointPlanes, shadow, convex, polyline, clip, mask, backdrop, and blend modes.
fn fs_full(fragment: VsOut) -> vec4<f32> {
    let in = device_quad_pixel(fragment);
    let i = in.instance;
    var cov: f32;
    if in.meta_.x == KIND_SPAN {
        cov = 1.0;
    } else {
        let s = Shape(in.shape_a.xy, in.shape_a.z, in.shape_a.w, in.shape_radii);
        let m = array<vec4<f32>, 2>(in.affine0, in.affine1);
        if all(s.radii <= vec4<f32>(0.0)) && m[0].y == 0.0 && m[0].z == 0.0 {
            // Exact analytical pixel-box overlap for an axis-aligned sharp
            // rectangle, matching `fs_simple`.
            let sc = abs(vec2<f32>(m[0].x, m[0].w));
            let h = s.half * sc;
            let a = abs(in.local) * sc;
            let ov = max(
                vec2<f32>(0.0),
                min(a + vec2<f32>(0.5), h) - max(a - vec2<f32>(0.5), -h),
            );
            cov = ov.x * ov.y;
        } else {
            cov = shape_coverage(s, in.local, m, false);
        }
    }
    cov = clamp(cov, 0.0, 1.0) * in.params.y;
    return move_space(
        color_coverage(paint(i, in.meta_, in.color, in.local, in.device), cov),
        SPACE_LINEAR,
        globals.space,
    );
}
