// Unclipped source-over composition; the source retains its recorded space.
// When `FLAG_BLEND_SRC` is set, the composite blends in the source's space
// against the backdrop and converts back to `globals.space`.
fn fs_full(fragment: VsOut) -> vec4<f32> {
    let in = device_quad_pixel(fragment);
    let flags = (in.meta_.w >> 24u) & 0xffu;
    if (flags & FLAG_BLEND_SRC) == 0u {
        return plain_composite(in, in.params.y);
    }
    let tspace = select(SPACE_LINEAR, SPACE_SRGB, (flags & FLAG_TEX_SRGB) != 0u);
    let coord = vec2<i32>(floor(in.device - inst_grad(in.instance).xy));
    let cs = read_composite_source(coord) * in.params.y;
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
