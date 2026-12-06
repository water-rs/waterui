// Three horizontal colour bands over a vertical ramp, for the
// `shader_paint` catalog case.
@fragment
fn main(@location(0) uv: vec2<f32>) -> @location(0) vec4<f32> {
    let band = floor(uv.x * 3.0);
    var color = vec3<f32>(0.86, 0.15, 0.15);
    if band == 1.0 {
        color = vec3<f32>(0.09, 0.64, 0.29);
    } else if band >= 2.0 {
        color = vec3<f32>(0.15, 0.39, 0.92);
    }
    return cherenkov_linear_srgb(color * (0.4 + 0.6 * (1.0 - uv.y))).xyzz;
}
