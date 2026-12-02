//! Retained/full equivalence on the CPU raster backend.

#![cfg(not(target_arch = "wasm32"))]
use cherenkov::Backend;

#[test]
fn randomized_incremental_matches_full_lowering() {
    let (mut renderer, _) =
        cherenkov_cpu::Raster::init(cherenkov_cpu::RasterConfig::default()).expect("CPU renderer");
    let font = cherenkov::FontData {
        data: std::fs::read("../scenes/fonts/NotoSans.ttf")
            .expect("scenes/fonts/NotoSans.ttf")
            .into(),
        index: 0,
    };
    cherenkov::testing::incremental::equivalence(&mut renderer, font, |expected, actual| {
        let to_image = |readback: &cherenkov::Readback| cherenkov_oracle::F32Image {
            width: readback.width,
            height: readback.height,
            pixels: readback.pixels.clone(),
        };
        cherenkov_oracle::metrics::assert_images_match(&to_image(expected), &to_image(actual));
    });
}
