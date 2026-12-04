// One pass of a separable box blur: averages the `2 * radius + 1` texels
// along `axis` ((1, 0) or (0, 1)), clamped at the edges. Adjacent taps are
// paired at exact half-texel midpoints through the filtering sampler, cutting
// texture fetches in half.

struct Params {
    radius: f32,
    axis: vec2<f32>,
}
fn apply(input: texture_2d<f32>, input_sampler: sampler, uv: vec2<f32>, size: vec2<f32>, params: Params) -> vec4<f32> {
    let pixel = floor(uv * size);
    let inv_size = 1.0 / size;
    let center_uv = (pixel + 0.5) * inv_size;
    let step_uv = params.axis * inv_size;
    let radius = max(i32(round(params.radius)), 0);
    var sum = textureSampleLevel(input, input_sampler, center_uv, 0.0);
    let paired_end = radius - 1;
    var offset = 1;
    for (; offset <= paired_end; offset += 2) {
        let delta = step_uv * (f32(offset) + 0.5);
        sum += (textureSampleLevel(input, input_sampler, center_uv - delta, 0.0)
            + textureSampleLevel(input, input_sampler, center_uv + delta, 0.0))
            * 2.0;
    }
    if offset <= radius {
        let delta = step_uv * f32(offset);
        sum += textureSampleLevel(input, input_sampler, center_uv - delta, 0.0)
            + textureSampleLevel(input, input_sampler, center_uv + delta, 0.0);
    }
    return sum / f32(2 * radius + 1);
}
