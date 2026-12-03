enable f16;

// One pass of a separable gaussian blur along `axis` ((1, 0) or (0, 1)).
// Tap weights integrate the gaussian over each pixel; the kernel radius is
// ceil(RADIUS_PER_SIGMA * sigma). Adjacent taps are paired into single
// hardware-bilinear samples, cutting texture fetches nearly in half while
// preserving the exact integrated weights (including clamped edges).

const RADIUS_PER_SIGMA: f32 = 4.0;

fn gaussian_erf(x: f32) -> f32 {
    let t = 1.0 / (1.0 + 0.3275911 * x);
    return 1.0 - (((((1.061405429 * t - 1.453152027) * t) + 1.421413741) * t - 0.284496736) * t + 0.254829592) * t * exp(-x * x);
}

struct Params {
    sigma: f32,
    axis: vec2<f32>,
}
fn apply(input: texture_2d<f32>, input_sampler: sampler, uv: vec2<f32>, size: vec2<f32>, params: Params) -> vec4<f16> {
    let pixel = floor(uv * size);
    let inv_size = 1.0 / size;
    let center_uv = (pixel + 0.5) * inv_size;
    let sigma = max(params.sigma, 0.001);
    let radius = max(i32(ceil(sigma * RADIUS_PER_SIGMA)), 0);
    if radius == 0 {
        return vec4<f16>(textureSampleLevel(input, input_sampler, center_uv, 0.0));
    }

    let k = 1.0 / (sigma * 1.4142135624);
    var e_prev = gaussian_erf(0.5 * k);

    let step_uv = params.axis * inv_size;
    var sum = textureSampleLevel(input, input_sampler, center_uv, 0.0) * e_prev;
    var weight_total = e_prev;
    let paired_end = radius - 1;
    var offset = 1;
    for (; offset <= paired_end; offset += 2) {
        let e1 = gaussian_erf((f32(offset) + 0.5) * k);
        let w1 = 0.5 * (e1 - e_prev);
        let e2 = gaussian_erf((f32(offset + 1) + 0.5) * k);
        let w2 = 0.5 * (e2 - e1);
        e_prev = e2;
        let w = w1 + w2;
        if w > 0.0 {
            let delta = step_uv * (f32(offset) + w2 / w);
            sum += (textureSampleLevel(input, input_sampler, center_uv - delta, 0.0)
                + textureSampleLevel(input, input_sampler, center_uv + delta, 0.0))
                * w;
            weight_total += 2.0 * w;
        }
    }
    if offset <= radius {
        let e = gaussian_erf((f32(offset) + 0.5) * k);
        let w = 0.5 * (e - e_prev);
        let delta = step_uv * f32(offset);
        sum += (textureSampleLevel(input, input_sampler, center_uv - delta, 0.0)
            + textureSampleLevel(input, input_sampler, center_uv + delta, 0.0))
            * w;
        weight_total += 2.0 * w;
    }
    return vec4<f16>(sum / weight_total);
}
