//! The WGSL source translates through every naga backend wgpu uses, for
//! each `VARIANT` pipeline, so a Metal or D3D regression shows on Linux.

use cherenkov::__engine_test as split_test;
use cherenkov_gpu::{backdrop_effect_text, content_effect_text};
use cherenkov_shader::SPIRV_WRITER_FLAGS;
use naga::back::{hlsl, msl, spv};
use naga::valid::{Capabilities, ValidationFlags, Validator};
use naga::{Module, front::wgsl};

/// Both colour precisions of the thirteen engine modules exactly as `build.rs` composed, validated
/// and emitted them — read from `OUT_DIR` so the test exercises the
/// shipped source rather than a copy of its composition logic.
const ENGINE_SOURCES: [&str; 26] = [
    include_str!(concat!(env!("OUT_DIR"), "/engine0.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine1.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine2.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine3.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine4.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine5.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine6.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine7.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine8.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine9.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine10.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine11.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine12.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine0_f32.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine1_f32.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine2_f32.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine3_f32.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine4_f32.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine5_f32.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine6_f32.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine7_f32.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine8_f32.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine9_f32.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine10_f32.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine11_f32.wgsl")),
    include_str!(concat!(env!("OUT_DIR"), "/engine12_f32.wgsl")),
];
const SHARED: &str = include_str!(concat!(env!("OUT_DIR"), "/shared.wgsl"));
const BLEND: &str = include_str!("../src/render/blend.wgsl");
const PROJECTIVE: &str = include_str!("../src/render/projective.wgsl");
const MIP: &str = include_str!("../src/render/mip.wgsl");
const RESOLVE: &str = include_str!(concat!(env!("OUT_DIR"), "/resolve.wgsl"));

/// The Metal language version `build.rs` precompiles the engine modules
/// at: 2.3, the first to take `-ftexture-write-rounding-mode` (#2773).
const ENGINE_MSL_VERSION: (u8, u8) = (2, 3);

/// The oldest Metal language version wgpu selects on a supported macOS
/// (10.13 → 2.0) for the modules it compiles at run time, such as backdrop
/// effects, which is where `instance_id` and friends became legal.
const MSL_VERSION: (u8, u8) = (2, 0);

fn composed(variant: usize) -> (Module, naga::valid::ModuleInfo) {
    let source = ENGINE_SOURCES[variant];
    let module = wgsl::parse_str(source).unwrap_or_else(|e| panic!("variant {variant}: {e}"));
    // The capabilities `build.rs` validates every engine module with: the
    // image-source conversion rounds through `quantizeToF16`.
    let info = Validator::new(
        ValidationFlags::all(),
        Capabilities::SHADER_FLOAT16_IN_FLOAT32.union(Capabilities::SHADER_FLOAT16),
    )
    .validate(&module)
    .unwrap_or_else(|e| panic!("variant {variant}: {e:?}"));
    (module, info)
}

split_test! {
fn every_variant_emits_msl() {
    for variant in 0..ENGINE_SOURCES.len() {
        let (module, info) = composed(variant);
        let options = msl::Options {
            lang_version: ENGINE_MSL_VERSION,
            ..msl::Options::default()
        };
        msl::write_string(&module, &info, &options, &msl::PipelineOptions::default())
            .unwrap_or_else(|e| panic!("variant {variant}: msl: {e}"));
    }
}
}

split_test! {
fn every_variant_emits_spirv() {
    for variant in 0..ENGINE_SOURCES.len() {
        let (module, info) = composed(variant);
        let options = spv::Options {
            flags: SPIRV_WRITER_FLAGS,
            ..spv::Options::default()
        };
        let mut writer = spv::Writer::new(&options)
            .unwrap_or_else(|e| panic!("variant {variant}: spv: {e}"));
        let mut words = Vec::new();
        writer
            .write(&module, &info, None, &None, &mut words)
            .unwrap_or_else(|e| panic!("variant {variant}: spv: {e}"));
        assert_ne!(words, Vec::<u32>::new());
    }
}
}

split_test! {
fn every_variant_emits_hlsl() {
    for variant in 0..ENGINE_SOURCES.len() {
        let (module, info) = composed(variant);
        let options = hlsl::Options { shader_model: hlsl::ShaderModel::V6_2, ..hlsl::Options::default() };
        let mut out = String::new();
        let pipeline_options = hlsl::PipelineOptions::default();
        let mut writer = hlsl::Writer::new(&mut out, &options, &pipeline_options);
        writer
            .write(&module, &info, None)
            .unwrap_or_else(|e| panic!("variant {variant}: hlsl: {e}"));
        assert_ne!(out, "");
    }
}
}

/// Parses and validates an effect module's text, panicking on the first
/// naga diagnostic. `backdrop_effect_text` is the same composition the
/// renderer feeds `create_shader_module`, so an invalid module surfaces
/// here before any device exists.
fn effect_module(name: &str, user: &str) -> (Module, naga::valid::ModuleInfo) {
    // A member may draw under a union: the union-shape module validates
    // on the same user source before the plain one is emitted below.
    let union_text = cherenkov_gpu::backdrop_effect_text(user, true);
    let union_module =
        wgsl::parse_str(&union_text).unwrap_or_else(|e| panic!("{name} (union): {e}"));
    Validator::new(
        ValidationFlags::all(),
        Capabilities::SHADER_FLOAT16_IN_FLOAT32.union(Capabilities::SHADER_FLOAT16),
    )
    .validate(&union_module)
    .unwrap_or_else(|e| panic!("{name} (union): {e:?}"));
    let text = cherenkov_gpu::backdrop_effect_text(user, false);
    let module = wgsl::parse_str(&text).unwrap_or_else(|e| panic!("{name}: {e}"));
    let info = Validator::new(
        ValidationFlags::all(),
        Capabilities::SHADER_FLOAT16_IN_FLOAT32.union(Capabilities::SHADER_FLOAT16),
    )
    .validate(&module)
    .unwrap_or_else(|e| panic!("{name}: {e:?}"));
    (module, info)
}

/// Every backend the engine emits through, run on one effect module.
fn effect_emits(name: &str, module: &Module, info: &naga::valid::ModuleInfo) {
    let options = msl::Options {
        lang_version: MSL_VERSION,
        ..msl::Options::default()
    };
    msl::write_string(module, info, &options, &msl::PipelineOptions::default())
        .unwrap_or_else(|e| panic!("{name}: msl: {e}"));
    let spv_options = spv::Options {
        flags: SPIRV_WRITER_FLAGS,
        ..spv::Options::default()
    };
    let mut writer = spv::Writer::new(&spv_options).unwrap_or_else(|e| panic!("{name}: spv: {e}"));
    let mut words = Vec::new();
    writer
        .write(module, info, None, &None, &mut words)
        .unwrap_or_else(|e| panic!("{name}: spv: {e}"));
    assert_ne!(words, Vec::<u32>::new());
    let options = hlsl::Options {
        shader_model: hlsl::ShaderModel::V6_2,
        ..hlsl::Options::default()
    };
    let mut out = String::new();
    let pipeline_options = hlsl::PipelineOptions::default();
    let mut hlsl_writer = hlsl::Writer::new(&mut out, &options, &pipeline_options);
    hlsl_writer
        .write(module, info, None)
        .unwrap_or_else(|e| panic!("{name}: hlsl: {e}"));
    assert_ne!(out, "");
}

split_test! {
fn silhouette_shadow_emits() {
    let module = wgsl::parse_str(include_str!("../src/render/shadow.wgsl")).expect("silhouette WGSL");
    let info = Validator::new(ValidationFlags::all(), Capabilities::SHADER_FLOAT16_IN_FLOAT32.union(Capabilities::SHADER_FLOAT16))
        .validate(&module).expect("valid silhouette module");
    effect_emits("silhouette shadow", &module, &info);
}
}

split_test! {
/// The registered-effect module parses, validates and translates through
/// every naga backend — for each built-in effect kind's semantics as a
/// user source would use them (sample, SDF normal and displacement), and
/// for a representative `BackdropEffect::Shader` source.
fn backdrop_effect_text_emits() {
    // Each case is a `fn backdrop_effect` body exercising the member-
    // effect machinery the built-ins rely on.
    const CASES: &[(&str, &str)] = &[
        // BackdropEffect::Color: a premultiplied matrix multiply.
        (
            "color-matrix",
            "fn backdrop_effect(px: BackdropPixel, params: array<vec4<f32>, 16>) -> vec4<f32> {
                let c = backdrop_sample(px.p);
                return vec4<f32>(
                    c.rgb * params[0].xyz + params[1].xyz * c.a,
                    c.a
                );
            }",
        ),
        // BackdropEffect::Refraction: displaced sample along the normal.
        (
            "refraction-displace",
            "fn backdrop_effect(px: BackdropPixel, params: array<vec4<f32>, 16>) -> vec4<f32> {
                let t = clamp(1.0 + px.sdf / params[0].y, 0.0, 1.0);
                return backdrop_sample(px.p - px.normal * params[0].x * t * t);
            }",
        ),
        // BackdropEffect::Rim: a highlight scaled by the inside distance.
        (
            "rim-light",
            "fn backdrop_effect(px: BackdropPixel, params: array<vec4<f32>, 16>) -> vec4<f32> {
                let rim = clamp(1.0 + px.sdf / 4.0, 0.0, 1.0);
                return vec4<f32>(backdrop_sample(px.p).rgb * (1.0 + params[0].x * rim), backdrop_sample(px.p).a);
            }",
        ),
        // A representative BackdropEffect::Shader source.
        (
            "user-size",
            "fn backdrop_effect(px: BackdropPixel, params: array<vec4<f32>, 16>) -> vec4<f32> {
                return vec4<f32>(px.size.x / 256.0, px.size.y / 256.0, 0.0, 1.0);
            }",
        ),
    ];
    for (name, user) in CASES {
        let (module, info) = effect_module(name, user);
        effect_emits(name, &module, &info);
    }
}
}

split_test! {
/// The projective composite and mip modules (#84) and the backdrop
/// capture resolve module translate through every naga backend, composed
/// as in build.rs.
fn standalone_modules_emit() {
    for (name, source) in [
        ("projective", format!("{SHARED}\n{BLEND}\n{PROJECTIVE}")),
        ("mip", MIP.to_owned()),
        ("coverage", include_str!(concat!(env!("OUT_DIR"), "/coverage.wgsl")).to_owned()),
        ("resolve", RESOLVE.to_owned()),
    ] {
        let module = wgsl::parse_str(&source).unwrap_or_else(|e| panic!("{name}: {e}"));
        let info = Validator::new(ValidationFlags::all(), Capabilities::SHADER_FLOAT16_IN_FLOAT32.union(Capabilities::SHADER_FLOAT16))
            .validate(&module)
            .unwrap_or_else(|e| panic!("{name}: {e:?}"));
        effect_emits(name, &module, &info);
    }
}
}

split_test! {
/// Specialized backdrop and content effect modules strip each other's unused
/// stubs and dispatch branches, and translate through every naga backend.
fn specialized_effect_modules_strip_unused_stubs_and_emit() {
    let common_forbidden = [
        "paint_mesh",
        "paint_image",
        "eval_stops",
        "composite_space",
        "plain_composite",
        "glyph_coverage",
        "vs_opaque",
        "fs_opaque",
        "vs_partial",
        "fs_partial",
        "if kind == EFFECT_SAMPLE",
        "if kind == EFFECT_COLOR",
        "if kind == EFFECT_REFRACTION",
        "if kind == EFFECT_RIM",
        "if kind == EFFECT_LEVEL",
        "image_tex",
        "image_decode",
        "coverage_arena",
    ];
    let backdrop_user = "fn backdrop_effect(px: BackdropPixel, params: array<vec4<f32>, 16>) -> vec4<f32> {
        return backdrop_sample(px.p) + params[0];
    }";
    for union in [false, true] {
        let source = backdrop_effect_text(backdrop_user, union);
        for forbidden in common_forbidden.into_iter().chain([
            "ContentPixel",
            "content_texel",
            "content_sample",
            "content_effect",
            "if kind == EFFECT_CONTENT",
        ]) {
            assert!(
                !source.contains(forbidden),
                "backdrop_effect_text(union={union}) retained `{forbidden}`"
            );
        }
        let label = if union { "backdrop-union" } else { "backdrop-plain" };
        let module = wgsl::parse_str(&source).unwrap_or_else(|e| panic!("{label}: {e}"));
        let info = Validator::new(
            ValidationFlags::all(),
            Capabilities::SHADER_FLOAT16_IN_FLOAT32,
        )
        .validate(&module)
        .unwrap_or_else(|e| panic!("{label}: {e:?}"));
        effect_emits(label, &module, &info);
    }

    let content_user = "fn content_effect(px: ContentPixel, params: array<vec4<f32>, 16>) -> vec4<f32> {
        let t = clamp(1.0 + px.sdf / (12.0 * px.scale), 0.0, 1.0);
        return content_sample(px.p - px.normal * params[0].x * t * t);
    }";
    let source = content_effect_text(content_user);
    for forbidden in common_forbidden.into_iter().chain([
        "BackdropPixel",
        "BackdropField",
        "BackdropSibling",
        "UnionSibling",
        "backdrop_sampler",
        "backdrop_sample",
        "backdrop_sample_level",
        "backdrop_sample_blur",
        "backdrop_field",
        "backdrop_sibling_count",
        "backdrop_sibling_index",
        "backdrop_sibling",
        "backdrop_effect",
        "erf_tail",
        "union_field",
        "union_sibling_count",
        "union_sibling",
        "if kind == EFFECT_CONTENT",
    ]) {
        assert!(
            !source.contains(forbidden),
            "content_effect_text retained `{forbidden}`"
        );
    }
    let module = wgsl::parse_str(&source).unwrap_or_else(|e| panic!("content-effect: {e}"));
    let info = Validator::new(
        ValidationFlags::all(),
        Capabilities::SHADER_FLOAT16_IN_FLOAT32,
    )
    .validate(&module)
    .unwrap_or_else(|e| panic!("content-effect: {e:?}"));
    effect_emits("content-effect", &module, &info);
}
}
