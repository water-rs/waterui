//! Self-drawn leaves: code, canvas, shader paint, GPU content and external
//! frames.

use waterui::canvas::{Canvas, Circle, StrokeStyle};
use waterui::graphics::gpu::interop::{ExternalFrame, FrameColor, RgbAlpha};
use waterui::graphics::gpu::wgpu;
use waterui::graphics::{
    Context, ExternalFrameSource, ExternalFrameView, Frame, FrameOutput, GpuContent, GpuView,
};
use waterui::prelude::*;
use waterui::preview;
use waterui::widget::Code;

/// The `code` case `rust`.
#[preview(component = waterui::catalog::code, variant = "rust")]
pub fn code_rust() -> impl View {
    Code::new(
        "rust",
        "fn greet(name: &str) -> String {\n    format!(\"こんにちは, {name}\")\n}",
    )
    .padding()
}

/// The `canvas` case `shapes`.
#[preview(component = waterui::catalog::canvas, variant = "shapes")]
pub fn canvas_shapes() -> impl View {
    Canvas::new(|cx| {
        cx.fill(
            Circle::new(waterui::layout::Point::new(40.0, 40.0), 28.0),
            Color::srgb(37, 99, 235),
        );
        cx.stroke(
            Circle::new(waterui::layout::Point::new(110.0, 40.0), 28.0),
            StrokeStyle::new(4.0),
            Color::srgb(220, 38, 38),
        );
    })
    .size(160.0, 80.0)
    .padding()
}

/// The `shader_paint` case `bands`.
#[preview(component = waterui::catalog::shader_paint, variant = "bands")]
pub fn shader_paint_bands() -> impl View {
    waterui::graphics::shader!("bands.wgsl").size(240.0, 120.0)
}

/// GPU content that clears its target to one colour.
struct Clear;

impl GpuContent for Clear {
    type Params = ();

    fn setup(&mut self, _gpu: &Context<'_>) {}

    fn render(&mut self, frame: &mut Frame<'_>) {
        let mut encoder = frame
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("catalog gpu clear"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: frame.view(),
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 0.09,
                        g: 0.64,
                        b: 0.29,
                        a: 1.0,
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        frame.queue().submit([encoder.finish()]);
    }
}

/// The `gpu` case `clear`.
#[preview(component = waterui::catalog::gpu, variant = "clear")]
pub fn gpu_clear() -> impl View {
    GpuView::new(Clear).size(160.0, 80.0).padding()
}

/// The external frame's size: a horizontal ramp, one pixel per column.
const RAMP: (u32, u32) = (256, 64);

/// A source that presents one RGBA ramp texture.
struct Ramp;

impl ExternalFrameSource for Ramp {
    fn start(&mut self, output: FrameOutput) {
        let device = output.device();
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("catalog external frame ramp"),
            size: wgpu::Extent3d {
                width: RAMP.0,
                height: RAMP.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let pixels: Vec<u8> = (0..RAMP.1)
            .flat_map(|_| {
                (0..RAMP.0).flat_map(|x| {
                    let level = u8::try_from(x).expect("the ramp is 256 columns wide");
                    [level, 64, 255 - level, 255]
                })
            })
            .collect();
        output.queue().write_texture(
            texture.as_image_copy(),
            &pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(RAMP.0 * 4),
                rows_per_image: Some(RAMP.1),
            },
            wgpu::Extent3d {
                width: RAMP.0,
                height: RAMP.1,
                depth_or_array_layers: 1,
            },
        );
        let frame = ExternalFrame::rgb(texture, RgbAlpha::Opaque, FrameColor::SRGB)
            .expect("the ramp texture meets the frame contract");
        output
            .present(frame)
            .expect("the output is live when it is started");
    }

    fn is_opaque(&self) -> bool {
        true
    }
}

/// The `external_frame` case `ramp`.
#[preview(component = waterui::catalog::external_frame, variant = "ramp")]
pub fn external_frame_ramp() -> impl View {
    ExternalFrameView::new(Ramp).size(256.0, 64.0).padding()
}
