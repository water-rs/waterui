struct ImageDecode {
    rows: array<vec4<f32>, 64>,
}
@group(0) @binding(5) var<uniform> image_decode: ImageDecode;

fn load_image_decode(code: u32) -> f32 {
    return image_decode.rows[code >> 2u][code & 3u];
}
