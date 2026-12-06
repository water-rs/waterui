//! Backdrop capture levels: the reduce pipeline (`reduce.wgsl`) that
//! halves a pyramid level into the next — level `k` texel `(i, j)` is the
//! mean of level `k − 1` texels `(2i..=2i+1, 2j..=2j+1)`, a partial box
//! at the spec edge averaging the texels present, or for a Gaussian
//! pyramid the `[1, 5, 10, 10, 5, 1] / 32` kernel centred on it — and the
//! parameters it reads.

use bytemuck::{Pod, Zeroable};

/// The tail of a pass's uniform slot after its `Globals`: the parameters
/// `reduce.wgsl`'s `Reduce` reads.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct Params {
    /// The source level's spec extent, in its own texels.
    pub source_extent: [f32; 2],
    /// The reduction kernel: [`KERNEL_BOX`] or [`KERNEL_GAUSSIAN`].
    pub kernel: u32,
    /// Padding to the uniform alignment.
    pub pad0: u32,
    /// Padding to the uniform alignment.
    pub pad1: [f32; 4],
}

/// The exact 2×2 box mean.
const KERNEL_BOX: u32 = 0;
/// The `[1, 5, 10, 10, 5, 1] / 32` binomial kernel (`KERNEL_GAUSSIAN` in
/// `reduce.wgsl`).
const KERNEL_GAUSSIAN: u32 = 1;

/// The reduce parameters of one pyramid step: `source` is the spec
/// extent of the level being reduced, `pyramid` the group's kernel.
#[expect(
    clippy::cast_precision_loss,
    reason = "capture extents are well within f32"
)]
pub fn params(source: (u32, u32), pyramid: cherenkov::CapturePyramid) -> Params {
    Params {
        source_extent: [source.0 as f32, source.1 as f32],
        kernel: match pyramid {
            cherenkov::CapturePyramid::Box => KERNEL_BOX,
            cherenkov::CapturePyramid::Gaussian => KERNEL_GAUSSIAN,
        },
        ..Params::default()
    }
}

/// One reduce step's cached bind group, valid while the source view
/// matches; caches up to two globals buffers for a 2-slot direct ring.
pub struct Bind {
    source: wgpu::TextureView,
    groups: [Option<(wgpu::Buffer, wgpu::BindGroup)>; 2],
    next_evict: usize,
}

/// The reduce pipeline's layout and its pipelines by target format,
/// built on the first frame that reduces a levelled capture.
pub struct Pipelines {
    cache: super::PipelineCache,
    layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    program: super::shaders::RenderProgram,
    /// `(format, pipeline)`: a level stores its capture's format, the
    /// surface's or the scratch format.
    by_format: Vec<(wgpu::TextureFormat, wgpu::RenderPipeline)>,
}

impl Pipelines {
    /// The layout and module; pipelines are built per format on demand.
    pub fn new(
        device: &wgpu::Device,
        delivery: super::shaders::ShaderDelivery,
        cache: super::PipelineCache,
    ) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("cherenkov reduce"),
            entries: &super::layout_entries(super::bindings::REDUCE_GROUP0),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("cherenkov reduce"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        Self {
            cache,
            layout,
            pipeline_layout,
            program: delivery.reduce_program(device),
            by_format: Vec::new(),
        }
    }

    /// The reduce pipeline writing `format`.
    pub fn pipeline(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) -> &wgpu::RenderPipeline {
        let index = if let Some(index) = self.by_format.iter().position(|(f, _)| *f == format) {
            index
        } else {
            let pipeline = super::projective::quad_pipeline(
                device,
                &self.pipeline_layout,
                &self.program,
                format,
                None,
                &self.cache,
            );
            self.by_format.push((format, pipeline));
            self.by_format.len() - 1
        };
        &self.by_format[index].1
    }

    /// The bind group reading `source` with the parameters in `globals`,
    /// reusing `cache` while it binds the same buffer and view.
    pub fn bind<'a>(
        &self,
        device: &wgpu::Device,
        cache: &'a mut Option<Bind>,
        globals: &wgpu::Buffer,
        source: &wgpu::TextureView,
    ) -> &'a wgpu::BindGroup {
        if cache.as_ref().is_none_or(|bind| bind.source != *source) {
            *cache = Some(Bind {
                source: source.clone(),
                groups: [None, None],
                next_evict: 0,
            });
        }
        let bind = cache.as_mut().expect("filled above");
        let slot = if let Some(idx) = bind
            .groups
            .iter()
            .position(|entry| entry.as_ref().is_some_and(|(buf, _)| buf == globals))
        {
            idx
        } else {
            let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("cherenkov reduce"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: globals,
                            offset: 0,
                            size: wgpu::BufferSize::new(super::bindings::REDUCE_PARAMS_SIZE),
                        }),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(source),
                    },
                ],
            });
            let idx = bind
                .groups
                .iter()
                .position(Option::is_none)
                .unwrap_or_else(|| {
                    let i = bind.next_evict;
                    bind.next_evict = 1 - i;
                    i
                });
            bind.groups[idx] = Some((globals.clone(), group));
            idx
        };
        &bind.groups[slot].as_ref().expect("filled above").1
    }
}

/// Draws the reduce into the open `pass` over a `size` viewport: one
/// triangle, the uniform slot at `offset`.
#[expect(
    clippy::cast_precision_loss,
    reason = "capture sizes are well within f32"
)]
pub fn draw(
    pass: &mut wgpu::RenderPass<'_>,
    pipeline: &wgpu::RenderPipeline,
    bind: &wgpu::BindGroup,
    offset: u32,
    size: (u32, u32),
) {
    pass.set_viewport(0.0, 0.0, size.0 as f32, size.1 as f32, 0.0, 1.0);
    pass.set_scissor_rect(0, 0, size.0, size.1);
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, bind, &[offset]);
    pass.draw(0..3, 0..1);
}
