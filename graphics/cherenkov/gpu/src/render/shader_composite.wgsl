// Source-over composition with an optional sharp rectangular clip; the
// source retains its recorded space.
// When `FLAG_BLEND_SRC` is set, the composite blends in the source's space
// against the backdrop and converts back to `globals.space`.
fn fs_full(fragment: VsOut) -> vec4<f32> {
    let in = device_quad_pixel(fragment);
    let flags = (in.meta_.w >> 24u) & 0xffu;
    var cov = in.params.y;
    if (flags & FLAG_HAS_CLIP) != 0u {
        let pc = apply(inst_clip_inv(in.instance), in.device);
        let sample = rect_sample(inst_clip(in.instance).half, pc);
        cov *= clamp(sharp_span_coverage(in, pc, sample), 0.0, 1.0);
    }
    if (flags & FLAG_BLEND_SRC) == 0u {
        return plain_composite(in, cov);
    }
    let tspace = select(SPACE_LINEAR, SPACE_SRGB, (flags & FLAG_TEX_SRGB) != 0u);
    let coord = vec2<i32>(floor(in.device - inst_grad(in.instance).xy));
    let cs = read_composite_source(coord) * cov;
    if cs.a == 1.0 {
        return move_space(cs, tspace, globals.space);
    }
    let cb = read_composite_backdrop(coord);
    if cs.a == 0.0 {
        return cb;
    }
    let over = cs + move_space(cb, globals.space, tspace) * (1.0 - cs.a);
    return move_space(over, tspace, globals.space);
}
