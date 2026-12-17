//! A hosted renderer renders frames directly on the owning UI/main thread,
//! returning a [`RenderedFrame`] whose context generation matches the
//! renderer's, keeping its producer alive across discarded presentations, and
//! asking for no extra redraws once settled.
#![cfg(all(feature = "gpu", not(target_arch = "wasm32")))]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use cherenkov::{Display, FrameTime, Next};
use waterui_graphics::backend::GpuContentLeaf;
use waterui_graphics::gpu::interop::GpuContentBox;
use waterui_graphics::gpu::{
    Context, Frame, GpuContentRenderer, GpuRuntime, RedrawHandle, RenderedFrame, wgpu,
};
use waterui_graphics::offscreen::OffscreenSize;
use waterui_graphics::{GpuContent, GpuView};

const SDR: Display = Display {
    scale: 1.0,
    headroom: 1.0,
};

fn runtime() -> GpuRuntime {
    pollster::block_on(GpuRuntime::new()).expect("a GPU adapter is required on test hardware")
}

const fn size() -> OffscreenSize {
    OffscreenSize::try_from_pixels(16, 16).expect("a nonempty size")
}

#[derive(Default)]
struct Seen {
    setups: AtomicUsize,
    renders: AtomicUsize,
}

struct CountingContent {
    seen: Arc<Seen>,
    request_next: Arc<AtomicBool>,
}

impl GpuContent for CountingContent {
    type Params = ();

    fn setup(&mut self, _gpu: &Context<'_>) {
        self.seen.setups.fetch_add(1, Ordering::SeqCst);
    }

    fn render(&mut self, frame: &mut Frame<'_>) {
        self.seen.renders.fetch_add(1, Ordering::SeqCst);
        if self.request_next.swap(false, Ordering::AcqRel) {
            frame.request_redraw();
        }
    }
}

struct Fixture {
    runtime: GpuRuntime,
    renderer: GpuContentRenderer,
    seen: Arc<Seen>,
    request_next: Arc<AtomicBool>,
    redraws: Arc<AtomicUsize>,
}

impl Fixture {
    fn new() -> Self {
        let runtime = runtime();
        let seen = Arc::new(Seen::default());
        let request_next = Arc::new(AtomicBool::new(false));
        let redraws = Arc::new(AtomicUsize::new(0));
        let content = GpuContentBox::new(
            GpuContentLeaf::from(GpuView::new(CountingContent {
                seen: Arc::clone(&seen),
                request_next: Arc::clone(&request_next),
            }))
            .engine_content(),
        );
        let counted = Arc::clone(&redraws);
        let renderer = pollster::block_on(GpuContentRenderer::new(
            &runtime,
            runtime.context(),
            content,
            size(),
            RedrawHandle::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
            }),
        ))
        .expect("the hosted renderer is created");
        Self {
            runtime,
            renderer,
            seen,
            request_next,
            redraws,
        }
    }

    fn render_frame(&mut self) -> RenderedFrame {
        self.renderer
            .render_frame(size(), SDR, FrameTime::now())
            .expect("the frame renders")
    }

    fn target(&self) -> wgpu::Texture {
        self.runtime
            .context()
            .device()
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("hosted frame test target"),
                size: wgpu::Extent3d {
                    width: 16,
                    height: 16,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba16Float,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
    }
}

#[test]
fn render_frame_composites_and_reports_redraw_demand() {
    let mut fixture = Fixture::new();
    fixture.request_next.store(true, Ordering::Release);
    let rendered = fixture.render_frame();
    assert!(matches!(rendered.next(), Next::At { .. }));
    let target = fixture.target();
    fixture.renderer.composite(&rendered, &target, SDR);
}

#[test]
fn discarding_a_rendered_frame_keeps_the_producer() {
    let mut fixture = Fixture::new();
    fixture.request_next.store(true, Ordering::Release);
    let _discarded = fixture.render_frame();

    let rendered = fixture.render_frame();
    let target = fixture.target();
    fixture.renderer.composite(&rendered, &target, SDR);
    assert_eq!(
        fixture.seen.setups.load(Ordering::SeqCst),
        1,
        "the producer is never recreated"
    );
    assert_eq!(
        fixture.seen.renders.load(Ordering::SeqCst),
        2,
        "the same producer renders both frames"
    );
}

#[test]
fn rendered_frame_keeps_its_renderer_generation_across_device_loss() {
    let mut fixture = Fixture::new();
    let submitted = fixture.renderer.generation();
    let rendered = fixture.render_frame();
    fixture
        .runtime
        .context()
        .mark_device_lost_for_testing("test device loss");
    let fresh = pollster::block_on(fixture.runtime.context_after(submitted))
        .expect("a lost context within the rebuild budget recovers");
    assert!(fresh.generation() > submitted);
    assert_eq!(rendered.generation(), submitted);
    assert_eq!(fixture.renderer.generation(), submitted);
}

#[test]
fn an_idle_host_receives_no_frame_requests() {
    let mut fixture = Fixture::new();
    let first = fixture.render_frame();
    assert_eq!(*first.next(), Next::Idle);
    let settled = fixture.redraws.load(Ordering::SeqCst);
    let second = fixture.render_frame();
    assert_eq!(*second.next(), Next::Idle);
    assert_eq!(
        fixture.redraws.load(Ordering::SeqCst),
        settled,
        "an idle renderer asks its host for no frame"
    );
}
