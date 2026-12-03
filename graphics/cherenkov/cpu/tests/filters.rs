//! CPU filter execution and rendering tests.

#![cfg(not(target_arch = "wasm32"))]
use std::sync::{
    Arc, Barrier,
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use cherenkov::kurbo::Rect;
use cherenkov::{
    BlendMode, Draw, Engine, FrameRate, FrameTime, Group, Next, Offscreen, OffscreenFormat,
    Visibility, WorkingColor,
};
use cherenkov_cpu::{BandPixels, Bands, Raster, RasterConfig};
use cherenkov_oracle::F32Image;
use cherenkov_oracle::metrics::{assert_close, assert_images_match};
use filtrate::{
    AnimatedCallback, AnimatedTarget, AuxData, AuxImage, AuxSource, CpuFilter, CpuFilterError,
    CpuImage, Filter, FilterExt, FilterImage, FilterParam, Footprint, ImageVisitor, Interpolator,
    OperatingSpace, Placed, SpatialFilter, SpatialStage, StageCollector, WatchGuard, WorkingSpace,
    filters,
};

#[path = "support/visual.rs"]
mod visual;

fn engine() -> Engine<Raster> {
    Engine::<Raster>::new(RasterConfig::default()).expect("engine")
}

#[test]
fn colour_chains_run_on_layers_and_recorded_groups() {
    let engine = engine();
    let filter =
        engine.filter(filters::Brightness(-0.125_f32).then(filters::Brightness(-0.125_f32)));
    let color = WorkingColor::new([0.25, 0.5, 0.75, 1.0]);
    let layer_surface = engine
        .surface(Offscreen::new((8, 8), OffscreenFormat::LinearF32), || {})
        .expect("layer surface");
    let layer = layer_surface.layer();
    layer_surface.update(|tx| {
        tx[layer_surface.root()].push(&layer);
        tx[&layer]
            .filter(filter.id())
            .content(layer_surface.record(|r| {
                r.fill(Rect::new(0.0, 0.0, 8.0, 8.0), color);
            }));
    });

    let group_surface = engine
        .surface(Offscreen::new((8, 8), OffscreenFormat::LinearF32), || {})
        .expect("group surface");
    let group_color = nami::binding(color);
    group_surface.update(|tx| {
        tx[group_surface.root()].content(group_surface.record(|r| {
            r.group(Group::new().opacity(0.5), |r| {
                r.group(Group::new().filter(filter.id()), |r| {
                    r.fill(Rect::new(0.0, 0.0, 8.0, 8.0), group_color.clone());
                });
            });
        }));
    });
    engine.render(FrameTime::now()).expect("render");

    let layer_pixel = layer_surface.readback().expect("layer readback").pixels[4 * 8 + 4];
    assert_close(&layer_pixel, &[0.0_f32, 0.25, 0.5, 1.0]);
    let group_pixel = group_surface.readback().expect("group readback").pixels[4 * 8 + 4];
    for (actual, expected) in group_pixel.into_iter().zip([0.0, 0.125, 0.25, 0.5]) {
        assert!(
            (actual - expected).abs() < 1.0e-6,
            "filtered group pixel: {group_pixel:?}"
        );
    }

    group_color.set(WorkingColor::new([0.75, 0.5, 0.25, 1.0]));
    engine.render(FrameTime::now()).expect("live patch");
    assert_eq!(engine.stats().commands_lowered, 1);
    let patched = group_surface.readback().expect("patched readback").pixels[4 * 8 + 4];
    for (actual, expected) in patched.into_iter().zip([0.25, 0.125, 0.0, 0.5]) {
        assert!(
            (actual - expected).abs() < 1.0e-6,
            "patched filtered group pixel: {patched:?}"
        );
    }
}

#[test]
fn filtered_group_isolates_blended_descendant_inside_pass_through_group() {
    let engine = engine();
    let identity = engine.filter(filters::ColorMatrix([
        1.0_f32, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0,
    ]));
    let surface = engine
        .surface(Offscreen::new((8, 40), OffscreenFormat::LinearF32), || {})
        .expect("surface");
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|r| {
            r.fill(
                Rect::new(0.0, 0.0, 8.0, 40.0),
                WorkingColor::new([1.0, 0.0, 0.0, 1.0]),
            );
            r.group(Group::new().filter(identity.id()), |r| {
                r.fill(
                    Rect::new(0.0, 0.0, 8.0, 40.0),
                    WorkingColor::new([0.0, 0.0, 1.0, 1.0]),
                );
                r.group(Group::new(), |r| {
                    r.fill(
                        Rect::new(0.0, 0.0, 8.0, 40.0),
                        WorkingColor::new([0.0, 1.0, 0.0, 1.0]),
                    );
                    r.group(Group::new().blend(BlendMode::DestOut), |r| {
                        r.fill(Rect::new(0.0, 12.0, 8.0, 28.0), WorkingColor::WHITE);
                    });
                });
            });
        }));
    });
    engine.render(FrameTime::now()).expect("render");
    let pixels = surface.readback().expect("readback").pixels;
    for y in 0..40 {
        let expected = if (12..28).contains(&y) {
            [0.0, 0.0, 1.0, 1.0]
        } else {
            [0.0, 1.0, 0.0, 1.0]
        };
        for x in 0..8 {
            let pixel = pixels[y * 8 + x];
            for (actual, expected) in pixel.into_iter().zip(expected) {
                assert!(
                    (actual - expected).abs() <= 1.0e-6,
                    "pixel ({x}, {y}): {pixel:?}, expected {expected}"
                );
            }
        }
    }
}

#[test]
fn filtered_group_contains_direct_blended_descendant() {
    let engine = engine();
    let identity = engine.filter(filters::ColorMatrix([
        1.0_f32, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0,
    ]));
    let surface = engine
        .surface(Offscreen::new((8, 40), OffscreenFormat::LinearF32), || {})
        .expect("surface");
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|r| {
            r.fill(
                Rect::new(0.0, 0.0, 8.0, 40.0),
                WorkingColor::new([1.0, 0.0, 0.0, 1.0]),
            );
            r.group(Group::new().filter(identity.id()), |r| {
                r.fill(
                    Rect::new(0.0, 0.0, 8.0, 40.0),
                    WorkingColor::new([0.0, 0.0, 1.0, 1.0]),
                );
                r.group(Group::new().blend(BlendMode::DestOut), |r| {
                    r.fill(Rect::new(0.0, 12.0, 8.0, 28.0), WorkingColor::WHITE);
                });
            });
        }));
    });
    engine.render(FrameTime::now()).expect("render");
    let pixels = surface.readback().expect("readback").pixels;
    for y in 0..40 {
        let expected = if (12..28).contains(&y) {
            [1.0, 0.0, 0.0, 1.0]
        } else {
            [0.0, 0.0, 1.0, 1.0]
        };
        for x in 0..8 {
            let pixel = pixels[y * 8 + x];
            for (actual, expected) in pixel.into_iter().zip(expected) {
                assert!(
                    (actual - expected).abs() <= 1.0e-6,
                    "pixel ({x}, {y}): {pixel:?}, expected {expected}"
                );
            }
        }
    }
}

#[test]
fn nested_spatial_filters_match_full_surface_application_at_band_edges() {
    let engine = engine();
    let unfiltered = engine
        .surface(Offscreen::new((32, 96), OffscreenFormat::LinearF32), || {})
        .expect("unfiltered surface");
    let filtered = engine
        .surface(Offscreen::new((32, 96), OffscreenFormat::LinearF32), || {})
        .expect("filtered surface");
    let gaussian_kernel = filters::GaussianBlur::new(3.0_f32);
    let box_kernel = filters::Blur(5.0_f32);
    let gaussian = engine.filter(gaussian_kernel);
    let box_blur = engine.filter(box_kernel);
    let content = |surface: &cherenkov::Surface<Raster>| {
        surface.record(|r| {
            for y in [15.0, 16.0, 31.0, 32.0, 47.0, 48.0, 63.0, 64.0, 79.0, 80.0] {
                r.fill(
                    Rect::new(0.0, y, 32.0, y + 1.0),
                    WorkingColor::new([0.8, 0.3, 0.1, 0.75]),
                );
            }
        })
    };
    unfiltered.update(|tx| {
        tx[unfiltered.root()].content(content(&unfiltered));
    });
    let outer = filtered.layer();
    let inner = filtered.layer();
    filtered.update(|tx| {
        tx[filtered.root()].push(&outer);
        tx[&outer].push(&inner).filter(gaussian.id());
        tx[&inner].filter(box_blur.id()).content(content(&filtered));
    });
    engine.render(FrameTime::now()).expect("render");

    let size = (32, 96);
    let source = unfiltered.readback().expect("source readback").pixels;
    let mut expected = source;
    let mut image = CpuImage {
        pixels: &mut expected,
        top: 0,
        size,
    };
    box_kernel
        .apply_cpu_image(
            &box_kernel.params(),
            &WorkingSpace::LINEAR_DISPLAY_P3,
            &mut image,
        )
        .expect("CPU box blur");
    gaussian_kernel
        .apply_cpu_image(
            &gaussian_kernel.params(),
            &WorkingSpace::LINEAR_DISPLAY_P3,
            &mut image,
        )
        .expect("CPU gaussian blur");
    let actual = filtered.readback().expect("filtered readback");
    let expected = F32Image {
        width: actual.width,
        height: actual.height,
        pixels: expected,
    };
    assert_images_match(&expected, &visual::image(&actual));
}

#[test]
fn band_streamed_filtered_groups_match_offscreen_linear_f32() {
    let engine = engine();
    let size = (32, 64);
    let width = usize::try_from(size.0).expect("width fits usize");
    let height = usize::try_from(size.1).expect("height fits usize");
    let filter = engine.filter(filters::GaussianBlur::new(3.0_f32));
    let (sink, streamed_bands) = mpsc::channel();
    let bands = engine
        .surface(
            Bands::new(size, OffscreenFormat::LinearF32, move |band| {
                let pixels = match band.pixels {
                    BandPixels::F32(pixels) => pixels,
                    BandPixels::F16(_) => panic!("expected LinearF32 bands"),
                };
                sink.send((band.y, pixels.to_vec()))
                    .expect("stream pixels channel open");
            }),
            || {},
        )
        .expect("bands surface");
    let offscreen = engine
        .surface(Offscreen::new(size, OffscreenFormat::LinearF32), || {})
        .expect("offscreen surface");
    let content = |surface: &cherenkov::Surface<Raster>| {
        surface.record(|r| {
            r.group(Group::new().filter(filter.id()), |r| {
                for y in [14.0, 15.0, 16.0, 31.0, 32.0, 33.0, 47.0, 48.0] {
                    r.fill(
                        Rect::new(6.0, y, 26.0, y + 1.0),
                        WorkingColor::new([0.8, 0.3, 0.1, 0.75]),
                    );
                }
            });
        })
    };
    bands.update(|tx| {
        tx[bands.root()].content(content(&bands));
    });
    offscreen.update(|tx| {
        tx[offscreen.root()].content(content(&offscreen));
    });
    engine.render(FrameTime::now()).expect("render");
    let pixels = u64::from(size.0) * u64::from(size.1);
    assert_eq!(engine.stats().surface_pixels, 2 * pixels);
    assert_eq!(engine.stats().damaged_surface_pixels, 2 * pixels);

    let mut streamed = Vec::with_capacity(width * height);
    let mut next_y = 0_u32;
    for (y, band) in streamed_bands.try_iter() {
        assert_eq!(y, next_y);
        assert_eq!(band.len() % width, 0);
        next_y += u32::try_from(band.len() / width).expect("band rows");
        streamed.extend_from_slice(&band);
    }
    assert_eq!(next_y, size.1);
    let expected = offscreen.readback().expect("readback").pixels;
    assert_images_match(
        &F32Image {
            width: size.0,
            height: size.1,
            pixels: expected,
        },
        &F32Image {
            width: size.0,
            height: size.1,
            pixels: streamed,
        },
    );
    bands.update(|tx| {
        tx[bands.root()].content(bands.record(|r| {
            r.fill(Rect::new(1.0, 1.0, 2.0, 2.0), WorkingColor::WHITE);
        }));
    });
    engine
        .render(FrameTime::now())
        .expect("stream a changed frame");
    assert_eq!(engine.stats().surface_pixels, pixels);
    assert_eq!(engine.stats().damaged_surface_pixels, pixels);
}

#[test]
fn rgba8_filter_images_blend_on_the_cpu() {
    let engine = engine();
    let image = FilterImage::from_rgba8(1, 1, vec![128, 64, 32, 9]);
    let filter = engine.filter(filters::BlendWithImage {
        image,
        amount: 1.0_f32,
        mode: filters::BlendMode::Multiply,
    });
    let surface = engine
        .surface(Offscreen::new((4, 4), OffscreenFormat::LinearF32), || {})
        .expect("surface");
    surface.update(|tx| {
        tx[surface.root()]
            .filter(filter.id())
            .content(surface.record(|r| {
                r.fill(
                    Rect::new(0.0, 0.0, 4.0, 4.0),
                    WorkingColor::new([0.5, 0.4, 0.3, 1.0]),
                );
            }));
    });
    engine.render(FrameTime::now()).expect("render");
    let pixel = surface.readback().expect("readback").pixels[2 * 4 + 2];
    for (actual, expected) in pixel.into_iter().zip([
        0.5 * (128.0 / 255.0),
        0.4 * (64.0 / 255.0),
        0.3 * (32.0 / 255.0),
        1.0,
    ]) {
        assert!(
            (actual - expected).abs() < 1.0e-6,
            "blended image pixel: {pixel:?}"
        );
    }
}

struct ScriptedParam {
    initial: f32,
    callback: mpsc::Sender<AnimatedCallback>,
}

impl ScriptedParam {
    fn new(initial: f32) -> (Self, mpsc::Receiver<AnimatedCallback>) {
        let (callback, installed) = mpsc::channel();
        (Self { initial, callback }, installed)
    }
}

fn fire(
    installed: &mpsc::Receiver<AnimatedCallback>,
    callback: &mut Option<AnimatedCallback>,
    value: f32,
    interpolator: Option<Box<dyn Interpolator>>,
) {
    if let Some(new) = installed.try_iter().last() {
        *callback = Some(new);
    }
    callback.as_ref().expect("filter watcher installed")(AnimatedTarget {
        value,
        interpolator,
    });
}

impl FilterParam for ScriptedParam {
    fn snapshot(&self) -> f32 {
        self.initial
    }

    fn watch_animated(&self, callback: AnimatedCallback) -> WatchGuard {
        self.callback
            .send(callback)
            .expect("parameter callback channel open");
        WatchGuard::new(())
    }
}

struct LinearRamp(Duration);

impl Interpolator for LinearRamp {
    fn duration(&self) -> Duration {
        self.0
    }

    fn interpolate(&self, from: f32, to: f32, elapsed: Duration) -> f32 {
        let progress = (elapsed.as_secs_f32() / self.0.as_secs_f32()).min(1.0);
        (to - from).mul_add(progress, from)
    }
}

/// A host wake callback that counts its calls into `wakes`.
fn counting(wakes: &Arc<AtomicUsize>) -> impl Fn() + Send + Sync + 'static {
    let wakes = Arc::clone(wakes);
    move || {
        wakes.fetch_add(1, Ordering::Relaxed);
    }
}

/// A parameter change re-renders the filter and wakes the host of each
/// surface running it, through that surface's own wake.
#[test]
fn animated_parameters_rerender_and_request_frames() {
    let wakes = Arc::new(AtomicUsize::new(0));
    let engine = Engine::<Raster>::new(RasterConfig::default()).expect("engine");
    let surface = engine
        .surface(
            Offscreen::new((4, 4), OffscreenFormat::LinearF32)
                .rate(FrameRate::range(30.0..=60.0, 60.0)),
            counting(&wakes),
        )
        .expect("surface");
    let other_surface = engine
        .surface(
            Offscreen::new((4, 4), OffscreenFormat::LinearF32)
                .rate(FrameRate::range(45.0..=90.0, 90.0)),
            counting(&wakes),
        )
        .expect("other surface");
    let (parameter, installed) = ScriptedParam::new(0.0);
    let mut callback = None;
    let filter = engine.filter(filters::Brightness(parameter));
    for filtered_surface in [&surface, &other_surface] {
        filtered_surface.update(|tx| {
            tx[filtered_surface.root()]
                .filter(filter.id())
                .content(filtered_surface.record(|r| {
                    r.fill(
                        Rect::new(0.0, 0.0, 4.0, 4.0),
                        WorkingColor::new([0.1, 0.1, 0.1, 1.0]),
                    );
                }));
        });
    }
    let start = Instant::now();
    assert_eq!(
        engine
            .render(FrameTime::unpresented_at(start))
            .expect("initial frame"),
        Next::Idle
    );
    // Count only the filter's wakes: installing it woke both hosts.
    wakes.store(0, Ordering::Relaxed);

    fire(&installed, &mut callback, 0.2, None);
    assert_eq!(
        wakes.load(Ordering::Relaxed),
        2,
        "each surface running the filter wakes its host"
    );
    assert_eq!(
        engine
            .render(FrameTime::unpresented_at(start + Duration::from_millis(10)))
            .expect("snap frame"),
        Next::Idle
    );
    assert_eq!(engine.stats().commands_lowered, 0);
    let snapped = surface.readback().expect("snap readback").pixels[2 * 4 + 2];
    assert!((snapped[0] - 0.3).abs() < 1.0e-6);

    fire(
        &installed,
        &mut callback,
        0.8,
        Some(Box::new(LinearRamp(Duration::from_millis(100)))),
    );
    assert_eq!(
        wakes.load(Ordering::Relaxed),
        4,
        "a render re-arms each surface's wake"
    );
    let mid_time = start + Duration::from_millis(60);
    let next = engine
        .render(FrameTime::unpresented_at(mid_time))
        .expect("animated frame");
    assert!(matches!(next, Next::At { .. }));
    if let Next::At { rate, .. } = next {
        assert_eq!(rate, FrameRate::range(45.0..=90.0, 90.0));
    }
    let mid = surface.readback().expect("mid readback").pixels[2 * 4 + 2];
    assert!((mid[0] - 0.6).abs() < 1.0e-6, "mid pixel: {mid:?}");

    let repeated = engine
        .render(FrameTime::unpresented_at(mid_time))
        .expect("repeated frame");
    assert!(matches!(repeated, Next::At { .. }));
    let unchanged = surface.readback().expect("repeated readback").pixels[2 * 4 + 2];
    assert_close(&mid, &unchanged);

    assert_eq!(
        engine
            .render(FrameTime::unpresented_at(
                start + Duration::from_millis(120)
            ))
            .expect("settled frame"),
        Next::Idle
    );
    let settled = surface.readback().expect("settled readback").pixels[2 * 4 + 2];
    assert!((settled[0] - 0.9).abs() < 1.0e-6);
}

/// A filter parameter whose watcher installation parks the render thread:
/// it meets the test at `parked`, then waits at `release`, so a message
/// queued in between is not applied until the test releases it.
struct ParkingParam {
    parked: Arc<Barrier>,
    release: Arc<Barrier>,
}

impl FilterParam for ParkingParam {
    fn snapshot(&self) -> f32 {
        0.0
    }

    fn watch_animated(&self, _callback: AnimatedCallback) -> WatchGuard {
        self.parked.wait();
        self.release.wait();
        WatchGuard::new(())
    }
}

/// A hidden surface's filters wake no host and ask for no frame. The wakes
/// stop the moment the host hides the surface, before the render thread
/// has applied the change; showing the surface draws the parameter's
/// latest value, and the filter wakes the host again (#204).
#[test]
fn hidden_surface_filters_wake_nothing_and_ask_no_frame() {
    let wakes = Arc::new(AtomicUsize::new(0));
    let engine = Engine::<Raster>::new(RasterConfig::default()).expect("engine");
    let hidden = engine
        .surface(
            Offscreen::new((4, 4), OffscreenFormat::LinearF32),
            counting(&wakes),
        )
        .expect("surface");
    let visible = engine
        .surface(Offscreen::new((4, 4), OffscreenFormat::LinearF32), || {})
        .expect("other surface");
    let (parameter, installed) = ScriptedParam::new(0.0);
    let mut callback = None;
    let filter = engine.filter(filters::Brightness(parameter));
    let fill = |r: &mut cherenkov::Recorder| {
        r.fill(
            Rect::new(0.0, 0.0, 4.0, 4.0),
            WorkingColor::new([0.1, 0.1, 0.1, 1.0]),
        );
    };
    hidden.update(|tx| {
        tx[hidden.root()]
            .filter(filter.id())
            .content(hidden.record(fill));
    });
    visible.update(|tx| {
        tx[visible.root()].content(visible.record(fill));
    });
    let start = Instant::now();
    assert_eq!(
        engine
            .render(FrameTime::unpresented_at(start))
            .expect("initial frame"),
        Next::Idle
    );
    // Count only the filter's wakes: installing it woke the host.
    wakes.store(0, Ordering::Relaxed);

    let parked = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let _parking = engine.filter(filters::Brightness(ParkingParam {
        parked: Arc::clone(&parked),
        release: Arc::clone(&release),
    }));
    parked.wait();
    hidden.visibility(Visibility::Hidden).expect("hide");
    fire(&installed, &mut callback, 0.2, None);
    let woke = wakes.load(Ordering::Relaxed);
    // Released before asserting, so a failure does not leave the render
    // thread parked under the engine's drop.
    release.wait();
    assert_eq!(
        woke, 0,
        "a hidden surface's filter woke the host before the render thread applied the hide"
    );
    fire(
        &installed,
        &mut callback,
        0.8,
        Some(Box::new(LinearRamp(Duration::from_millis(100)))),
    );
    assert_eq!(
        wakes.load(Ordering::Relaxed),
        0,
        "a hidden surface's filter woke the host"
    );
    assert_eq!(
        engine
            .render(FrameTime::unpresented_at(start + Duration::from_millis(10)))
            .expect("visible frame"),
        Next::Idle,
        "a hidden surface's animating filter asks for no frame"
    );

    hidden.visibility(Visibility::Visible).expect("show");
    assert_eq!(
        wakes.load(Ordering::Relaxed),
        1,
        "showing the surface asks its host for the frame that shows it"
    );
    assert_eq!(
        engine
            .render(FrameTime::unpresented_at(
                start + Duration::from_millis(500)
            ))
            .expect("shown frame"),
        Next::Idle,
        "the filter's animation is sampled at the frame time, past its end"
    );
    let shown = hidden.readback().expect("shown readback").pixels[2 * 4 + 2];
    assert!(
        (shown[0] - 0.9).abs() < 1.0e-6,
        "the shown frame draws the parameter's latest value: {shown:?}"
    );
    fire(&installed, &mut callback, 0.4, None);
    assert_eq!(
        wakes.load(Ordering::Relaxed),
        2,
        "a shown surface's filter wakes the host again"
    );
}

struct GpuOnlyImage;

impl AuxImage for GpuOnlyImage {
    fn width(&self) -> u32 {
        1
    }

    fn height(&self) -> u32 {
        1
    }

    fn data(&self) -> Option<AuxData<'_>> {
        None
    }
}

struct GpuOnlyFilter {
    image: GpuOnlyImage,
}

impl Filter for GpuOnlyFilter {
    type Kind = filtrate::kind::Spatial;
    type Params = [f32; 0];

    fn params(&self) -> Self::Params {
        []
    }

    fn collect_stages<C: StageCollector>(&self, collector: &mut C) {
        const STAGE: SpatialStage = SpatialStage {
            name: "gpu_only_test",
            source: "",
            source_f16: None,
            params: &[],
            space: OperatingSpace::Working,
            shape: None,
            aux: &[AuxSource::Image(0)],
        };
        collector.spatial(Placed::new(&STAGE));
    }

    fn visit_images<V: ImageVisitor>(&self, visitor: &mut V) {
        visitor.visit(0, &self.image);
    }
}

impl SpatialFilter for GpuOnlyFilter {
    fn footprint_of(_params: &Self::Params) -> Footprint {
        Footprint::ZERO
    }
}

impl CpuFilter for GpuOnlyFilter {
    fn cpu_footprint(_params: &Self::Params) -> Footprint {
        Footprint::ZERO
    }

    fn apply_cpu_image(
        &self,
        _params: &Self::Params,
        _space: &WorkingSpace,
        _image: &mut CpuImage<'_>,
    ) -> Result<(), CpuFilterError> {
        let _data = self
            .image
            .data()
            .ok_or(CpuFilterError::GpuImage { index: 0 })?;
        Ok(())
    }
}

#[test]
fn gpu_only_auxiliary_images_return_an_explicit_unsupported_error() {
    let engine = engine();
    let filter = engine.filter(GpuOnlyFilter {
        image: GpuOnlyImage,
    });
    let surface = engine
        .surface(Offscreen::new((4, 4), OffscreenFormat::LinearF32), || {})
        .expect("surface");
    surface.update(|tx| {
        tx[surface.root()]
            .filter(filter.id())
            .content(surface.record(|r| {
                r.fill(Rect::new(0.0, 0.0, 4.0, 4.0), WorkingColor::WHITE);
            }));
    });
    assert!(matches!(
        engine.render(FrameTime::now()),
        Err(cherenkov::RenderError::Unsupported("filter-gpu-image"))
    ));
}

#[test]
fn removing_a_registered_filter_does_not_silently_fallback() {
    let engine = engine();
    let filter = engine.filter(filters::Brightness(0.0_f32));
    let surface = engine
        .surface(Offscreen::new((4, 4), OffscreenFormat::LinearF32), || {})
        .expect("surface");
    let layer = surface.layer();
    surface.update(|tx| {
        tx[surface.root()].push(&layer);
        tx[&layer].filter(filter.id()).content(surface.record(|r| {
            r.fill(Rect::new(0.0, 0.0, 4.0, 4.0), WorkingColor::WHITE);
        }));
    });
    engine.render(FrameTime::now()).expect("initial render");
    drop(filter);
    surface.update(|tx| {
        tx[&layer].opacity(0.5_f32);
    });
    let error = engine
        .render(FrameTime::now())
        .expect_err("stale filter id");
    assert!(
        matches!(error, cherenkov::RenderError::Render(ref message) if message.contains("unregistered filter")),
        "stale filter error: {error}"
    );
}

#[test]
fn deeply_nested_filtered_groups_render_without_stack_overflow() {
    let engine = engine();
    let filter = engine.filter(filters::Brightness(0.05_f32));
    let surface = engine
        .surface(Offscreen::new((32, 32), OffscreenFormat::LinearF32), || {})
        .expect("surface");
    surface.update(|tx| {
        tx[surface.root()].content(surface.record(|r| {
            r.group(Group::new().filter(filter.id()), |r| {
                r.group(Group::new().filter(filter.id()), |r| {
                    r.group(Group::new().filter(filter.id()), |r| {
                        r.group(Group::new().filter(filter.id()), |r| {
                            r.fill(
                                Rect::new(0.0, 0.0, 32.0, 32.0),
                                WorkingColor::new([0.2, 0.4, 0.6, 1.0]),
                            );
                        });
                    });
                });
            });
        }));
    });
    engine.render(FrameTime::now()).expect("render");
    let pixel = surface.readback().expect("readback").pixels[16 * 32 + 16];
    assert_close(&pixel, &[0.4_f32, 0.6, 0.8, 1.0]);
}

#[test]
#[expect(
    clippy::cast_possible_truncation,
    reason = "small exact test coordinates fit in f32"
)]
fn local_filter_space_matches_precomposed_device_frame() {
    use cherenkov::kurbo::{Affine, Vec2};
    use cherenkov::{Display, FilterSpace};

    let engine = engine();
    let size = (128_u32, 128_u32);
    let scale = 2.0_f64;
    let offset = Vec2::new(10.0, 6.0);
    let viewport = Rect::new(4.0, 6.0, 36.0, 54.0);
    let stretch = [0.0_f32, 0.35_f32];

    let local_filter = engine.filter(filters::OverscrollStretch {
        frame: [
            1.0_f32,
            0.0,
            0.0,
            1.0,
            viewport.x0 as f32,
            viewport.y0 as f32,
        ],
        size: [viewport.width() as f32, viewport.height() as f32],
        stretch,
    });
    let world = Affine::scale(scale) * Affine::translate(offset);
    let device_frame = (world * Affine::translate(viewport.origin().to_vec2()))
        .as_coeffs()
        .map(|c| c as f32);
    let device_filter = engine.filter(filters::OverscrollStretch {
        frame: device_frame,
        size: [viewport.width() as f32, viewport.height() as f32],
        stretch,
    });

    let draw_stripes = |surface: &cherenkov::Surface<Raster>| {
        surface.record(|r| {
            for row in 0..8 {
                let y0 = f64::mul_add(f64::from(row), 6.0, viewport.y0);
                let color = if row % 2 == 0 {
                    WorkingColor::new([0.9, 0.2, 0.1, 1.0])
                } else {
                    WorkingColor::new([0.1, 0.4, 0.9, 1.0])
                };
                r.fill(Rect::new(viewport.x0, y0, viewport.x1, y0 + 6.0), color);
            }
        })
    };

    let surface_local = engine
        .surface(Offscreen::new(size, OffscreenFormat::LinearF32), || {})
        .expect("local surface");
    surface_local
        .display(Display {
            scale,
            ..Display::default()
        })
        .expect("local display");
    let ancestor = surface_local.layer();
    let child = surface_local.layer();
    surface_local.update(|tx| {
        tx[surface_local.root()]
            .transform(Affine::scale(scale))
            .push(&ancestor);
        tx[&ancestor].translation(offset).push(&child);
        tx[&child]
            .clip(viewport)
            .filter(local_filter.id())
            .filter_space(FilterSpace::Local)
            .content(draw_stripes(&surface_local));
    });

    let surface_ref = engine
        .surface(Offscreen::new(size, OffscreenFormat::LinearF32), || {})
        .expect("ref surface");
    surface_ref
        .display(Display {
            scale,
            ..Display::default()
        })
        .expect("ref display");
    let ref_ancestor = surface_ref.layer();
    let ref_child = surface_ref.layer();
    surface_ref.update(|tx| {
        tx[surface_ref.root()]
            .transform(Affine::scale(scale))
            .push(&ref_ancestor);
        tx[&ref_ancestor].translation(offset).push(&ref_child);
        tx[&ref_child]
            .clip(viewport)
            .filter(device_filter.id())
            .content(draw_stripes(&surface_ref));
    });

    engine.render(FrameTime::now()).expect("render");
    let actual = surface_local.readback().expect("local readback");
    let expected = surface_ref.readback().expect("ref readback");
    assert_images_match(&visual::image(&expected), &visual::image(&actual));
}
