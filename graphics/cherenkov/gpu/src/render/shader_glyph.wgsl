// Solid atlas cells, spans and sharp fills under rectangular clips.
fn fs_full(fragment: VsOut) -> vec4<f32> {
    let in = device_quad_pixel(fragment);
    let i = in.instance;
    let flags = (in.meta_.w >> 24u) & 0xffu;
    var cov = 1.0;
    if in.meta_.x == KIND_GLYPH {
        cov = glyph_coverage(in);
    }
    if (flags & FLAG_HAS_CLIP) != 0u {
        let pc = apply(inst_clip_inv(i), in.device);
        let sample = rect_sample(inst_clip(i).half, pc);
        if in.meta_.x == KIND_SPAN {
            cov = sharp_span_coverage(in, pc, sample);
        } else if in.meta_.x == KIND_FILL {
            cov = sharp_fill_coverage(in, pc, sample);
        } else {
            cov *= clip_sample_coverage(in, sample);
        }
    }
    cov = clamp(cov * mask_coverage(in), 0.0, 1.0) * in.params.y;
    return vec4<f32>(in.color * ColorScalar(cov));
}
