@group(0) @binding(1) var instances_tex: texture_2d<u32>;
@group(0) @binding(2) var stops_tex: texture_2d<u32>;

fn load_inst_u(i: u32, k: u32) -> vec4<u32> {
    let v = i * 17u + k;
    return textureLoad(instances_tex, vec2<i32>(i32(v & 1023u), i32(v >> 10u)), 0);
}

fn load_inst_f(i: u32, k: u32) -> vec4<f32> {
    return bitcast<vec4<f32>>(load_inst_u(i, k));
}

fn load_inst_affine(i: u32, base: u32) -> array<vec4<f32>, 2> {
    return array<vec4<f32>, 2>(load_inst_f(i, base), load_inst_f(i, base + 1u));
}

fn load_inst_shape(i: u32, base: u32) -> Shape {
    let a = load_inst_f(i, base);
    let r = load_inst_f(i, base + 1u);
    return Shape(a.xy, a.z, a.w, r);
}

fn load_instance(i: u32) -> Instance {
    return Instance(
        load_inst_affine(i, 0u),
        load_inst_f(i, 2u),
        load_inst_shape(i, 3u),
        load_inst_shape(i, 5u),
        load_inst_affine(i, 7u),
        load_inst_shape(i, 9u),
        load_inst_f(i, 11u),
        load_inst_f(i, 12u),
        load_inst_f(i, 13u),
        load_inst_f(i, 14u),
        load_inst_f(i, 15u),
        load_inst_u(i, 16u),
    );
}

fn load_stop_v0(i: u32) -> vec4<f32> {
    let v = i * 2u;
    return bitcast<vec4<f32>>(textureLoad(stops_tex, vec2<i32>(i32(v & 1023u), i32(v >> 10u)), 0));
}

fn load_stop_v1(i: u32) -> vec4<f32> {
    let v = i * 2u + 1u;
    return bitcast<vec4<f32>>(textureLoad(stops_tex, vec2<i32>(i32(v & 1023u), i32(v >> 10u)), 0));
}

fn load_stop(i: u32) -> Stop {
    let c = load_stop_v0(i);
    let r = load_stop_v1(i);
    return Stop(c, r.x, r.y, r.z, r.w);
}
