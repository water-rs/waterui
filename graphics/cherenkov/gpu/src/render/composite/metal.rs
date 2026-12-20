//! A tile epoch is one tracked wgpu pass on the engine's Metal queue.

use std::borrow::Cow;

use cherenkov::FrameStats;
use objc2_metal::{MTLResource, MTLStorageMode};
use rustc_hash::FxHashMap;

use super::demand::is_persistent;
use super::plan::TileOp;
use crate::render::composition as report;
use crate::render::instance::{
    FLAG_BLEND_SRC, FLAG_TEX_SRGB, Instance, KIND_FILL, KIND_SHADOW, KIND_SPAN, PAINT_SOLID,
};
use crate::render::lower::{PASS_GENERAL_SHAPE, PipelineKind, ShaderVariant, Target};
use crate::render::repaint::intersection as intersect_region;
use crate::render::{Bind1Key, ScratchTarget, SurfaceState, create_target, make_bind1};

/// Attachment slots this executor binds at once, slot zero — the
/// epoch's stored output — included.
///
/// `attachment.metal` declares the closed set this names:
/// `TILE_OUTPUT(D)` for every `D` below `SLOTS`, giving each target its
/// simple, shadow, clear and self-sourced fragment, plus
/// `TILE_COMPOSITE(D,S)` for every other pair. Every target and source
/// slot the planner can assign within [`crate::render::composite::plan::Limits::slots`]
/// therefore has an entry point.
pub const SLOTS: u8 = 4;

#[derive(Default)]
pub struct Attachments {
    textures: FxHashMap<(u32, u32), AttachmentSet>,
}

#[derive(Default)]
struct AttachmentSet {
    targets: Vec<ScratchTarget>,
    used: bool,
}

impl Attachments {
    fn get(&mut self, device: &wgpu::Device, size: (u32, u32), count: u8) -> &[ScratchTarget] {
        let entry = self.textures.entry(size).or_default();
        entry.used = true;
        let textures = &mut entry.targets;
        while textures.len() < usize::from(count) {
            let (texture, view) = create_target(
                device,
                "tile intermediate",
                size,
                wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TRANSIENT_ATTACHMENT,
                wgpu::TextureFormat::Rgba16Float,
            );
            // SAFETY: the guard retains the texture and only reads its storage mode.
            let native = unsafe { texture.as_hal::<wgpu::hal::metal::Api>() }
                .expect("Metal attachment executor requires a Metal texture");
            assert_eq!(
                native.raw_handle().storageMode(),
                MTLStorageMode::Memoryless,
                "the Apple tile executor requires memoryless attachment storage"
            );
            drop(native);
            textures.push(ScratchTarget {
                texture,
                view,
                width: size.0,
                height: size.1,
            });
        }
        &textures[..usize::from(count)]
    }

    pub fn clear(&mut self) {
        self.textures.clear();
    }

    /// The bytes of memoryless attachment storage this frame's epochs
    /// bound: what the same attachments would have cost in device memory
    /// had the hardware not kept them in tile memory (#2547). Sizes the
    /// frame did not use are excluded, so it is this frame's live set.
    pub fn memoryless_bytes(&self) -> u64 {
        self.textures
            .iter()
            .filter(|(_, entry)| entry.used)
            .map(|((width, height), entry)| {
                u64::from(*width)
                    * u64::from(*height)
                    * crate::render::texel_bytes(wgpu::TextureFormat::Rgba16Float)
                    * u64::try_from(entry.targets.len()).unwrap_or(u64::MAX)
            })
            .sum()
    }

    /// Every live memoryless attachment's bytes, this frame's and the
    /// sizes a previous frame left allocated.
    ///
    /// This is the steady-state figure `Engine::memory` reports, so
    /// unlike [`Self::memoryless_bytes`] it cannot be scoped to a
    /// frame: between frames nothing is "used", and the textures are
    /// still there.
    pub fn reserved_bytes(&self) -> u64 {
        self.textures
            .iter()
            .map(|((width, height), entry)| {
                u64::from(*width)
                    * u64::from(*height)
                    * crate::render::texel_bytes(wgpu::TextureFormat::Rgba16Float)
                    * u64::try_from(entry.targets.len()).unwrap_or(u64::MAX)
            })
            .sum()
    }

    /// Animated bounds must not retain every historical attachment size.
    pub fn finish_frame(&mut self) {
        self.textures
            .retain(|_, entry| std::mem::take(&mut entry.used));
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    target: u8,
    source: u8,
    variant: u8,
    replace: bool,
    slots: u8,
}

/// `engine_tile.metallib` — the short-gradient tile module.
const TILE_METALLIB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/engine_tile.metallib"));
/// `engine_tile_long.metallib` — the variant-4 tile module.
const LONG_TILE_METALLIB: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/engine_tile_long.metallib"));
/// `engine_tile_image.metallib` — the variant-6 (image source) tile module.
const IMAGE_TILE_METALLIB: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/engine_tile_image.metallib"));
/// Solid clipped glyph tile module.
const GLYPH_TILE_METALLIB: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/engine_tile_glyph.metallib"));
/// Span composite tile module.
const COMPOSITE_TILE_METALLIB: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/engine_tile_composite.metallib"));

#[derive(Clone, Copy)]
enum TileFamily {
    Main,
    Long,
    Image,
    Glyph,
    Composite,
}

/// The passthrough module for one tile family: entry points match the
/// compile-time defines `build.rs` sets for each family's `.metallib`.
fn tile_module(
    device: &wgpu::Device,
    metallib: &'static [u8],
    family: TileFamily,
) -> wgpu::ShaderModule {
    let mut entries: Vec<wgpu::PassthroughShaderEntryPoint<'static>> =
        vec![wgpu::PassthroughShaderEntryPoint {
            name: Cow::Borrowed("vs_main"),
            workgroup_size: (0, 0, 0),
        }];
    if matches!(family, TileFamily::Main) {
        entries.push(wgpu::PassthroughShaderEntryPoint {
            name: Cow::Borrowed("tile_clear_vertex"),
            workgroup_size: (0, 0, 0),
        });
        entries.push(wgpu::PassthroughShaderEntryPoint {
            name: Cow::Borrowed("tile_rrect_vertex"),
            workgroup_size: (0, 0, 0),
        });
    } else if matches!(family, TileFamily::Composite) {
        entries.push(wgpu::PassthroughShaderEntryPoint {
            name: Cow::Borrowed("tile_clear_vertex"),
            workgroup_size: (0, 0, 0),
        });
        entries.push(wgpu::PassthroughShaderEntryPoint {
            name: Cow::Borrowed("tile_composite_vertex"),
            workgroup_size: (0, 0, 0),
        });
    }
    for target in 0..SLOTS {
        if matches!(family, TileFamily::Main) {
            for suffix in ["simple", "rect", "rrect", "rrect_fast", "shadow", "clear"] {
                entries.push(wgpu::PassthroughShaderEntryPoint {
                    name: Cow::Owned(format!("tile_{target}_{suffix}")),
                    workgroup_size: (0, 0, 0),
                });
            }
        } else if matches!(family, TileFamily::Composite) {
            for suffix in ["to_srgb", "from_srgb"] {
                entries.push(wgpu::PassthroughShaderEntryPoint {
                    name: Cow::Owned(format!("tile_{target}_{suffix}")),
                    workgroup_size: (0, 0, 0),
                });
            }
        }
        for source in 0..SLOTS {
            entries.push(wgpu::PassthroughShaderEntryPoint {
                name: Cow::Owned(format!("tile_{target}_{source}")),
                workgroup_size: (0, 0, 0),
            });
            if matches!(family, TileFamily::Composite) && source != target {
                for suffix in ["over", "over_clear", "srgb_over", "srgb_over_clear"] {
                    entries.push(wgpu::PassthroughShaderEntryPoint {
                        name: Cow::Owned(format!("tile_{target}_{source}_{suffix}")),
                        workgroup_size: (0, 0, 0),
                    });
                }
            }
        }
    }
    // SAFETY: build.rs validates the shared WGSL and compiles the
    // native interfaces against it. Bindings and colour slots match
    // this executor's fixed layout and pipeline key.
    unsafe {
        device.create_shader_module_passthrough(wgpu::ShaderModuleDescriptorPassthrough {
            label: Some("tile composition"),
            metallib: Some(Cow::Borrowed(metallib)),
            entry_points: Cow::Owned(entries),
            ..Default::default()
        })
    }
}

#[derive(Default)]
pub struct Executor {
    /// The short tile module, created on its family's first pipeline.
    module: Option<wgpu::ShaderModule>,
    /// The long-gradient tile module, created on its family's first
    /// pipeline.
    module_long: Option<wgpu::ShaderModule>,
    /// The image-source tile module, created on its family's first
    /// pipeline.
    module_image: Option<wgpu::ShaderModule>,
    /// Solid clipped glyph module.
    module_glyph: Option<wgpu::ShaderModule>,
    /// Span composite module.
    module_composite: Option<wgpu::ShaderModule>,
    pipelines: FxHashMap<Key, wgpu::RenderPipeline>,
}

impl Executor {
    /// The pipeline for `key`, created on first use. `created` is set
    /// when this call built it — the attribution report's first-use
    /// event (#2547); the flag costs one store, so the hot path pays
    /// nothing for it.
    fn pipeline(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        key: Key,
        created: &mut bool,
    ) -> &wgpu::RenderPipeline {
        let module = match key.variant {
            4 => self
                .module_long
                .get_or_insert_with(|| tile_module(device, LONG_TILE_METALLIB, TileFamily::Long)),
            6 => self
                .module_image
                .get_or_insert_with(|| tile_module(device, IMAGE_TILE_METALLIB, TileFamily::Image)),
            7 => self
                .module_glyph
                .get_or_insert_with(|| tile_module(device, GLYPH_TILE_METALLIB, TileFamily::Glyph)),
            8..=10 | 13..=16 => self.module_composite.get_or_insert_with(|| {
                tile_module(device, COMPOSITE_TILE_METALLIB, TileFamily::Composite)
            }),
            _ => self
                .module
                .get_or_insert_with(|| tile_module(device, TILE_METALLIB, TileFamily::Main)),
        };
        self.pipelines.entry(key).or_insert_with(|| {
            *created = true;
            let entry = match key.variant {
                0 => format!("tile_{}_simple", key.target),
                1 => format!("tile_{}_shadow", key.target),
                2 | 4 | 5 | 6 | 7 | 8 => format!("tile_{}_{}", key.target, key.source),
                3 => format!("tile_{}_clear", key.target),
                9 => format!("tile_{}_{}_over", key.target, key.source),
                10 => format!("tile_{}_{}_over_clear", key.target, key.source),
                11 => format!("tile_{}_rrect", key.target),
                12 => format!("tile_{}_rect", key.target),
                13 => format!("tile_{}_{}_srgb_over", key.target, key.source),
                14 => format!("tile_{}_{}_srgb_over_clear", key.target, key.source),
                15 => format!("tile_{}_to_srgb", key.target),
                16 => format!("tile_{}_from_srgb", key.target),
                17 => format!("tile_{}_rrect_fast", key.target),
                _ => unreachable!("closed tile shader set"),
            };
            let targets: Vec<_> = (0..key.slots)
                .map(|slot| {
                    let clear_source = matches!(key.variant, 10 | 14) && slot == key.source;
                    Some(wgpu::ColorTargetState {
                        format: wgpu::TextureFormat::Rgba16Float,
                        blend: (!key.replace && slot == key.target)
                            .then_some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                        write_mask: if slot == key.target || clear_source {
                            wgpu::ColorWrites::ALL
                        } else {
                            wgpu::ColorWrites::empty()
                        },
                    })
                })
                .collect();
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(&entry),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module,
                    entry_point: Some(match key.variant {
                        3 | 15 | 16 => "tile_clear_vertex",
                        9 | 10 | 13 | 14 => "tile_composite_vertex",
                        17 => "tile_rrect_vertex",
                        _ => "vs_main",
                    }),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module,
                    entry_point: Some(&entry),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &targets,
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        })
    }
}

/// Records a first-use pipeline creation when the attribution report is
/// collecting; with no report this is one `Option` test (#2547).
fn note(
    pipelines: &mut Option<&mut Vec<report::PipelineCreated>>,
    created: bool,
    pass: usize,
    key: Key,
) {
    if !created {
        return;
    }
    if let Some(pipelines) = pipelines {
        pipelines.push(report::PipelineCreated {
            pass,
            target: key.target,
            source: key.source,
            variant: match key.variant {
                0 | 11 | 12 | 17 => report::Variant::Simple,
                1 => report::Variant::Shadow,
                2 | 4 | 6 | 7 | 8 | 9 | 10 | 13..=16 => report::Variant::Source,
                3 => report::Variant::Clear,
                _ => unreachable!("closed tile shader set"),
            },
            replace: key.replace,
            slots: key.slots,
        });
    }
}

/// Borrowed resources shared with the materialized encoder; attachment
/// textures are never installed in sampled bind groups.
pub struct Resources<'a> {
    pub device: &'a wgpu::Device,
    pub layout: &'a wgpu::PipelineLayout,
    pub group1: &'a crate::render::Group1,
    pub dummy: &'a wgpu::TextureView,
    pub bind0: &'a wgpu::BindGroup,
    pub images: &'a FxHashMap<u64, crate::render::GpuImage>,
    pub bitmaps: &'a FxHashMap<crate::render::bitmap::BitmapKey, crate::render::GpuBitmap>,
    pub atlas: &'a crate::render::glyph::Atlas,
}

/// Where one epoch's encode records: the command encoder it is written
/// to, that pass's timestamp writes, the frame statistics it counts into,
/// and the attribution collector when a report is being built (#2547).
pub struct Recording<'a, 'b> {
    /// The encoder the epoch's single render pass is recorded on.
    pub encoder: &'a mut wgpu::CommandEncoder,
    /// Timestamp writes bracketing the pass, when the engine times it.
    pub timestamps: Option<wgpu::RenderPassTimestampWrites<'b>>,
    /// The frame's statistics.
    pub stats: &'a mut FrameStats,
    /// First-use tile pipeline creations, when a report is collecting.
    pub pipelines: Option<&'a mut Vec<report::PipelineCreated>>,
}

#[expect(
    clippy::too_many_lines,
    reason = "one tracked render pass for one planned tile epoch"
)]
#[expect(
    clippy::cast_precision_loss,
    reason = "texture coordinates fit exactly in f32"
)]
pub fn encode(
    executor: &mut Executor,
    resources: &Resources<'_>,
    surf: &mut SurfaceState,
    first_pass: usize,
    recording: Recording<'_, '_>,
) {
    let Recording {
        encoder,
        timestamps,
        stats,
        mut pipelines,
    } = recording;
    let epoch = surf
        .composition
        .epoch_at(first_pass)
        .expect("planned tile epoch");
    let output = &surf.composition.images[epoch.output.0];
    let (view, texture) = match output.target {
        Target::Part(part) => surf.part(part),
        Target::Scratch(_) => {
            let slot = output.backing.expect("tile output has backing");
            (&surf.scratch[&slot].view, &surf.scratch[&slot].texture)
        }
        _ => unreachable!("planner restricts persistent tile outputs"),
    };
    let view = view.clone();
    let size = (texture.width(), texture.height());
    let first_output = epoch
        .ops
        .iter()
        .find(|op| op.target == 0)
        .expect("epoch writes its output");
    let partial_clear = surf.repaint_clears.instance(first_output.pass);
    if let Some(instance) = partial_clear {
        let bind = surf
            .binds1
            .entry((None, None, None, None))
            .or_insert_with(|| {
                stats.bind_groups_created += 1;
                make_bind1(
                    resources.device,
                    resources.group1,
                    resources.dummy,
                    None,
                    None,
                    None,
                    None,
                )
            });
        let key = Key {
            target: 0,
            source: 0,
            variant: 0,
            replace: true,
            slots: 1,
        };
        let mut created = false;
        crate::render::repaint::ClearDraw {
            timestamps: timestamps
                .as_ref()
                .map(|writes| wgpu::RenderPassTimestampWrites {
                    query_set: writes.query_set,
                    beginning_of_pass_write_index: writes.beginning_of_pass_write_index,
                    end_of_pass_write_index: None,
                }),
            pipeline: executor.pipeline(resources.device, resources.layout, key, &mut created),
            bind0: resources.bind0,
            bind1: bind,
            offset: (surf.globals_base + u32::try_from(first_output.pass).expect("pass index"))
                * 256,
            instance: surf.inst_base + instance,
        }
        .encode(
            encoder,
            &view,
            &crate::render::repaint::Scissors::new(
                surf.draw_demand.pass(first_output.pass),
                epoch.region,
            ),
        );
        note(&mut pipelines, created, first_output.pass, key);
        stats.passes += 1;
        stats.draws += u32::try_from(surf.draw_demand.pass(first_output.pass).rectangles().len())
            .expect("damage rectangle count");
    }
    let persistent = is_persistent(output.target);
    let clear_color = surf.frame.passes[first_output.pass].clear.filter(|_| {
        partial_clear.is_none()
            && (!persistent || !surf.draw_demand.pass(first_output.pass).is_empty())
    });
    let prehosted_srgb_clear = clear_color.is_some()
        && surf.frame.passes[first_output.pass].space == cherenkov::BlendSpace::Linear
        && initial_srgb_run_covers_most_of_epoch(surf, epoch);
    let load = clear_color.map_or(wgpu::LoadOp::Load, |c| {
        let [r, g, b, a] = if prehosted_srgb_clear {
            linear_p3_premul_to_srgb(c)
        } else {
            [
                f64::from(c[0]),
                f64::from(c[1]),
                f64::from(c[2]),
                f64::from(c[3]),
            ]
        };
        wgpu::LoadOp::Clear(wgpu::Color { r, g, b, a })
    });
    let timestamps = timestamps.map(|mut writes| {
        if partial_clear.is_some() {
            writes.beginning_of_pass_write_index = None;
        }
        writes
    });
    let temporaries = surf
        .tile_targets
        .get(resources.device, size, epoch.slots - 1);
    let mut attachments = [None, None, None, None];
    attachments[0] = Some(wgpu::RenderPassColorAttachment {
        view: &view,
        depth_slice: None,
        resolve_target: None,
        ops: wgpu::Operations {
            load,
            store: wgpu::StoreOp::Store,
        },
    });
    for (slot, target) in temporaries.iter().enumerate() {
        attachments[slot + 1] = Some(wgpu::RenderPassColorAttachment {
            view: &target.view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                store: wgpu::StoreOp::Discard,
            },
        });
    }
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("tile composition"),
        color_attachments: &attachments[..usize::from(epoch.slots)],
        depth_stencil_attachment: None,
        timestamp_writes: timestamps,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    let mut dirty: [Option<[u32; 4]>; SLOTS as usize] = [None; SLOTS as usize];
    let mut srgb_hosted: [Option<[u32; 4]>; SLOTS as usize] = [None; SLOTS as usize];
    if prehosted_srgb_clear {
        srgb_hosted[0] = Some(epoch.region);
    }
    // The state the pass has already been given. An epoch spans many
    // canonical passes that share a region, a pipeline or a sampled
    // binding, and rebinding what is already bound is the executor's own
    // host cost (#2549).
    let mut viewport: Option<[u32; 4]> = None;
    let mut bound: Option<(Option<crate::render::lower::ImageSource>, Option<u64>)> = None;
    let mut last_pipeline: Option<Key> = None;
    let origin = |region: [u32; 4]| {
        [
            region[0] - epoch.region[0],
            region[1] - epoch.region[1],
            region[2],
            region[3],
        ]
    };
    let place = |pass: &mut wgpu::RenderPass<'_>, viewport: &mut Option<[u32; 4]>, region| {
        let region = origin(region);
        if *viewport == Some(region) {
            return;
        }
        *viewport = Some(region);
        let [x, y, width, height] = region;
        pass.set_viewport(x as f32, y as f32, width as f32, height as f32, 0.0, 1.0);
        pass.set_scissor_rect(x, y, width, height);
    };
    let emit_space_convert = |executor: &mut Executor,
                              pass: &mut wgpu::RenderPass<'_>,
                              viewport: &mut Option<[u32; 4]>,
                              last_pipeline: &mut Option<Key>,
                              pipelines: &mut Option<&mut Vec<report::PipelineCreated>>,
                              stats: &mut FrameStats,
                              slot: u8,
                              region: [u32; 4],
                              variant: u8,
                              pass_idx: usize| {
        place(pass, viewport, region);
        let [sx, sy, sw, sh] = origin(region);
        pass.set_scissor_rect(sx, sy, sw, sh);
        let key = Key {
            target: slot,
            source: slot,
            variant,
            replace: true,
            slots: epoch.slots,
        };
        if *last_pipeline != Some(key) {
            let mut created = false;
            pass.set_pipeline(executor.pipeline(
                resources.device,
                resources.layout,
                key,
                &mut created,
            ));
            note(pipelines, created, pass_idx, key);
            *last_pipeline = Some(key);
            stats.pipeline_switches += 1;
        }
        pass.draw(0..3, 0..1);
        stats.draws += 1;
    };
    for (op_idx, op) in epoch.ops.iter().enumerate() {
        tracing::trace!(pass = op.pass, target = op.target, backdrop = ?op.backdrop, "tile operation");
        let canonical = &surf.frame.passes[op.pass];
        if op.begin
            && (op.target != 0 || op.pass != first_output.pass)
            && let Some(hosted) = srgb_hosted[usize::from(op.target)].take()
        {
            emit_space_convert(
                executor,
                &mut pass,
                &mut viewport,
                &mut last_pipeline,
                &mut pipelines,
                stats,
                op.target,
                hosted,
                16,
                op.pass,
            );
        }
        for src in op.sources.iter().flatten().copied() {
            if let Some(hosted) = srgb_hosted[usize::from(src)].take() {
                emit_space_convert(
                    executor,
                    &mut pass,
                    &mut viewport,
                    &mut last_pipeline,
                    &mut pipelines,
                    stats,
                    src,
                    hosted,
                    16,
                    op.pass,
                );
            }
        }
        if op.begin
            && let Some(prev_dirty) = dirty[usize::from(op.target)]
        {
            // The slot still holds an image this epoch has finished with,
            // over a region this draw need not cover. Only the intersection
            // of the previously dirtied region with `op.clear_region` can
            // hold non-zero pixels inside the new image's bounds.
            if let Some(overlap) = intersect_region(prev_dirty, op.clear_region) {
                place(&mut pass, &mut viewport, overlap);
                let [sx, sy, sw, sh] = origin(overlap);
                pass.set_scissor_rect(sx, sy, sw, sh);
                let key = Key {
                    target: op.target,
                    source: op.target,
                    variant: 3,
                    replace: true,
                    slots: epoch.slots,
                };
                if last_pipeline != Some(key) {
                    let mut created = false;
                    pass.set_pipeline(executor.pipeline(
                        resources.device,
                        resources.layout,
                        key,
                        &mut created,
                    ));
                    note(&mut pipelines, created, op.pass, key);
                    last_pipeline = Some(key);
                    stats.pipeline_switches += 1;
                }
                pass.draw(0..3, 0..1);
                stats.draws += 1;
                if contains_region(op.clear_region, prev_dirty) {
                    dirty[usize::from(op.target)] = None;
                }
            }
        }
        if canonical.ranges.is_empty() {
            continue;
        }
        let srgb_op_region = srgb_over_op_region(surf, epoch.region, op);
        if let Some(hosted) = srgb_hosted[usize::from(op.target)]
            && !srgb_op_region.is_some_and(|r| contains_region(hosted, r))
        {
            srgb_hosted[usize::from(op.target)] = None;
            emit_space_convert(
                executor,
                &mut pass,
                &mut viewport,
                &mut last_pipeline,
                &mut pipelines,
                stats,
                op.target,
                hosted,
                16,
                op.pass,
            );
        }
        if srgb_hosted[usize::from(op.target)].is_none()
            && let Some(first_region) = srgb_op_region
            && let Some(run_region) = srgb_run_region(surf, epoch, op_idx, first_region, op.target)
        {
            emit_space_convert(
                executor,
                &mut pass,
                &mut viewport,
                &mut last_pipeline,
                &mut pipelines,
                stats,
                op.target,
                run_region,
                15,
                op.pass,
            );
            srgb_hosted[usize::from(op.target)] = Some(run_region);
        }
        dirty[usize::from(op.target)] = Some(
            dirty[usize::from(op.target)].map_or(canonical.region, |prev| {
                cover_region(prev, canonical.region)
            }),
        );
        place(&mut pass, &mut viewport, canonical.region);
        pass.set_bind_group(
            0,
            resources.bind0,
            &[(surf.globals_base + u32::try_from(op.pass).expect("pass index")) * 256],
        );
        let dst_is_srgb = canonical.space == cherenkov::BlendSpace::SrgbEncoded;
        let target_hosted_srgb = srgb_hosted[usize::from(op.target)].is_some();
        for (range_idx, (range, source)) in canonical.ranges.iter().zip(&op.sources).enumerate() {
            let scissors =
                crate::render::repaint::Scissors::new(surf.draw_demand.pass(op.pass), epoch.region)
                    .within(canonical.region);
            let source_slot = source.unwrap_or(op.target);
            let mut cleared_source = None;
            let variant = match range.variant {
                ShaderVariant::Simple => {
                    let instances = &surf.frame.instances
                        [range.instances.start as usize..range.instances.end as usize];
                    if !instances.is_empty() && instances.iter().all(is_rrect_fast_instance) {
                        17
                    } else if (canonical.vertex_flags & PASS_GENERAL_SHAPE) == 0 {
                        12
                    } else if !instances.iter().any(is_non_rrect_fill) {
                        11
                    } else {
                        0
                    }
                }
                ShaderVariant::Shadow => 1,
                ShaderVariant::Full => 2,
                // A union member is `PAINT_BACKDROP` sampling its group's
                // capture: a neighbourhood (or effect) read that
                // `ExecutionPlan::epoch` never admits into a tile epoch.
                // `Cell` is a draw module (`DrawRange::module`), never a
                // range's lowered variant.
                ShaderVariant::Cell
                | ShaderVariant::CellSimple
                | ShaderVariant::CellGlyph
                | ShaderVariant::CellFull => {
                    unreachable!("no range is lowered with the cell module")
                }
                ShaderVariant::Union => {
                    unreachable!("a union sample reads its capture; no tile epoch admits it")
                }
                ShaderVariant::LongGradient | ShaderVariant::Gradient => 4,
                ShaderVariant::Image => 6,
                ShaderVariant::Glyph => 7,
                ShaderVariant::ClippedComposite => 8,
                ShaderVariant::Composite => {
                    let instances = &surf.frame.instances
                        [range.instances.start as usize..range.instances.end as usize];
                    let can_fuse_clear = || {
                        source_slot != 0
                            && instances.len() == 1
                            && dirty[usize::from(source_slot)].is_some_and(|src_dirty| {
                                single_scissor_covers(
                                    scissors.rectangles(),
                                    epoch.region,
                                    src_dirty,
                                ) && bounds_cover_region(instances[0].bounds, src_dirty)
                                    && is_last_consumer_before_reuse(
                                        &epoch.ops,
                                        op_idx,
                                        range_idx,
                                        source_slot,
                                    )
                            })
                    };
                    let same_space_over = range.pipeline != PipelineKind::Replace
                        && source_slot != op.target
                        && instances.iter().all(|inst| {
                            let flags = (inst.meta[3] >> 24) & 0xff;
                            (flags & FLAG_BLEND_SRC) == 0
                                && ((flags & FLAG_TEX_SRGB) != 0) == dst_is_srgb
                        });
                    if same_space_over {
                        if can_fuse_clear() {
                            cleared_source = Some(source_slot);
                            10
                        } else {
                            9
                        }
                    } else if range.pipeline == PipelineKind::Replace
                        && source_slot != op.target
                        && !dst_is_srgb
                        && instances.iter().all(|inst| {
                            let flags = (inst.meta[3] >> 24) & 0xff;
                            (flags & FLAG_BLEND_SRC) != 0 && (flags & FLAG_TEX_SRGB) != 0
                        })
                    {
                        if target_hosted_srgb {
                            if can_fuse_clear() {
                                cleared_source = Some(source_slot);
                                10
                            } else {
                                9
                            }
                        } else if can_fuse_clear() {
                            cleared_source = Some(source_slot);
                            14
                        } else {
                            13
                        }
                    } else {
                        8
                    }
                }
            };
            let key = Key {
                target: op.target,
                source: source_slot,
                variant,
                replace: if matches!(variant, 9 | 10) {
                    false
                } else {
                    range.pipeline == PipelineKind::Replace
                },
                slots: epoch.slots,
            };
            if last_pipeline != Some(key) {
                let mut created = false;
                pass.set_pipeline(executor.pipeline(
                    resources.device,
                    resources.layout,
                    key,
                    &mut created,
                ));
                note(&mut pipelines, created, op.pass, key);
                last_pipeline = Some(key);
                stats.pipeline_switches += 1;
            }
            // A tile epoch's draws sample nothing but their own image and
            // mask, and a run of them shares both — most of an epoch's
            // draws want the group already bound, so neither the key nor
            // the lookup is built for them.
            if !bound
                .as_ref()
                .is_some_and(|(image, mask)| *image == range.image && *mask == range.mask)
            {
                bound = Some((range.image.clone(), range.mask));
                let key: Bind1Key = (None, None, range.image.clone(), range.mask);
                let bind = surf.binds1.entry(key).or_insert_with(|| {
                    stats.bind_groups_created += 1;
                    make_bind1(
                        resources.device,
                        resources.group1,
                        resources.dummy,
                        None,
                        None,
                        range.image.as_ref().map(|image| {
                            crate::render::image_view(
                                image,
                                resources.images,
                                resources.bitmaps,
                                &surf.shader_textures,
                            )
                        }),
                        range.mask.map(|key| {
                            resources
                                .atlas
                                .mask_texture_view(key)
                                .expect("prepared mask")
                        }),
                    )
                });
                pass.set_bind_group(1, &*bind, &[]);
            }
            scissors.draw(&mut pass, |pass| {
                pass.draw(
                    0..6,
                    surf.inst_base + range.instances.start..surf.inst_base + range.instances.end,
                );
            });
            if let Some(slot) = cleared_source {
                dirty[usize::from(slot)] = None;
            }
            stats.draws += scissors.draw_count();
        }
    }
    let last_pass = epoch.ops.last().map_or(first_pass, |op| op.pass);
    for slot in 0..SLOTS {
        if let Some(hosted) = srgb_hosted[usize::from(slot)].take() {
            emit_space_convert(
                executor,
                &mut pass,
                &mut viewport,
                &mut last_pipeline,
                &mut pipelines,
                stats,
                slot,
                hosted,
                16,
                last_pass,
            );
        }
    }
}

/// Converts a premultiplied linear Display P3 clear colour into premultiplied
/// sRGB-encoded space so an epoch opening with a hoisted sRGB-encoded run can
/// load slot zero directly without running a full-screen `tile_0_to_srgb` draw.
fn linear_p3_premul_to_srgb(c: [f32; 4]) -> [f64; 4] {
    let a = c[3];
    if a == 0.0 {
        return [0.0; 4];
    }
    let straight = [c[0] / a, c[1] / a, c[2] / a];
    let srgb = filtrate_core::space::transform(&filtrate_core::space::P3_TO_SRGB, straight)
        .map(filtrate_core::space::srgb_encode);
    [
        f64::from(srgb[0] * a),
        f64::from(srgb[1] * a),
        f64::from(srgb[2] * a),
        f64::from(a),
    ]
}

/// Whether slot zero's first non-empty operation in `epoch` opens a hoisted
/// sRGB-encoded `SrcOver` run covering at least half of `epoch.region`.
fn initial_srgb_run_covers_most_of_epoch(
    surf: &SurfaceState,
    epoch: &super::plan::TileEpoch,
) -> bool {
    let epoch_area = u64::from(epoch.region[2]) * u64::from(epoch.region[3]);
    if epoch_area == 0 {
        return false;
    }
    for (op_idx, op) in epoch.ops.iter().enumerate() {
        if op.sources.contains(&Some(0)) {
            return false;
        }
        let canonical = &surf.frame.passes[op.pass];
        if canonical.ranges.is_empty() || op.target != 0 {
            continue;
        }
        let Some(first_region) = srgb_over_op_region(surf, epoch.region, op) else {
            return false;
        };
        let Some(run_region) = srgb_run_region(surf, epoch, op_idx, first_region, 0) else {
            return false;
        };
        let run_area = u64::from(run_region[2]) * u64::from(run_region[3]);
        return run_area.saturating_mul(2) >= epoch_area;
    }
    false
}

/// Returns `Some(device_scissor)` when `op` is a single-range, single-scissor
/// `srgb-encoded` `SrcOver` cross-space composite onto a `Linear` slot.
fn srgb_over_op_region(
    surf: &SurfaceState,
    epoch_region: [u32; 4],
    op: &TileOp,
) -> Option<[u32; 4]> {
    let canonical = &surf.frame.passes[op.pass];
    if canonical.space != cherenkov::BlendSpace::Linear || canonical.ranges.len() != 1 {
        return None;
    }
    let range = &canonical.ranges[0];
    let source_slot = op.sources.first().copied().flatten()?;
    if source_slot == op.target
        || range.variant != ShaderVariant::Composite
        || range.pipeline != PipelineKind::Replace
    {
        return None;
    }
    let instances =
        &surf.frame.instances[range.instances.start as usize..range.instances.end as usize];
    if instances.is_empty()
        || !instances.iter().all(|inst| {
            let flags = (inst.meta[3] >> 24) & 0xff;
            (flags & FLAG_BLEND_SRC) != 0 && (flags & FLAG_TEX_SRGB) != 0
        })
    {
        return None;
    }
    let scissors =
        crate::render::repaint::Scissors::new(surf.draw_demand.pass(op.pass), epoch_region)
            .within(canonical.region);
    let mut rects = scissors.rectangles();
    let first = rects.next()?;
    if rects.next().is_some() {
        return None;
    }
    Some([
        first[0] + epoch_region[0],
        first[1] + epoch_region[1],
        first[2],
        first[3],
    ])
}

/// Scans forward from `start_idx` (a confirmed `srgb_over_op_region` targeting
/// `target`) for consecutive `srgb-encoded` `SrcOver` composites targeting
/// `target` before any other op writes or reads `target`. Returns the union
/// region when at least two such composites form a run so the executor can
/// hoist the Linear <-> sRGB conversion once around the run.
fn srgb_run_region(
    surf: &SurfaceState,
    epoch: &super::plan::TileEpoch,
    start_idx: usize,
    first_region: [u32; 4],
    target: u8,
) -> Option<[u32; 4]> {
    let mut count = 1usize;
    let mut union = first_region;
    for op in &epoch.ops[start_idx + 1..] {
        if op.begin && op.target == target {
            break;
        }
        if op.sources.contains(&Some(target)) {
            break;
        }
        let canonical = &surf.frame.passes[op.pass];
        if canonical.ranges.is_empty() {
            continue;
        }
        if op.target != target {
            continue;
        }
        if let Some(region) = srgb_over_op_region(surf, epoch.region, op) {
            count += 1;
            union = cover_region(union, region);
        } else {
            break;
        }
    }
    (count >= 2).then_some(union)
}

/// Whether an instance in a `ShaderVariant::Simple` range qualifies for the
/// compact `tile_rrect_vertex` / `tile_*_rrect_fast` pipeline (solid axis-aligned
/// sharp/circular rounded rectangles at uniform scale, or cached atlas shadows).
#[expect(
    clippy::float_cmp,
    reason = "exact zero-skew, uniform-scale, quadratic-exponent and unit-aspect fast-path check"
)]
fn is_rrect_fast_instance(inst: &Instance) -> bool {
    if inst.meta[1] != PAINT_SOLID {
        return false;
    }
    match inst.meta[0] {
        KIND_SPAN => true,
        KIND_SHADOW => inst.params[0] == 0.0,
        KIND_FILL => {
            if ((inst.affine[1].to_bits() | inst.affine[2].to_bits()) & 0x7fff_ffff) != 0 {
                return false;
            }
            let sx = inst.affine[0].abs();
            let sy = inst.affine[3].abs();
            if sx <= 1e-6 || sy <= 1e-6 {
                return false;
            }
            let has_radius = ((inst.shape.radii[0].to_bits()
                | inst.shape.radii[1].to_bits()
                | inst.shape.radii[2].to_bits()
                | inst.shape.radii[3].to_bits())
                & 0x7fff_ffff)
                != 0;
            !has_radius || (sx == sy && inst.shape.exponent == 2.0 && inst.shape.aspect == 1.0)
        }
        _ => false,
    }
}

/// Whether a `KIND_FILL` instance requires full `shape_coverage` rather than
/// the register-light axis-aligned circular rounded-rectangle path.
#[expect(
    clippy::float_cmp,
    reason = "exact zero-skew, quadratic-exponent and unit-aspect fast-path check"
)]
fn is_non_rrect_fill(inst: &Instance) -> bool {
    if inst.meta[0] != KIND_FILL {
        return false;
    }
    if ((inst.affine[1].to_bits() | inst.affine[2].to_bits()) & 0x7fff_ffff) != 0 {
        return true;
    }
    let has_radius = ((inst.shape.radii[0].to_bits()
        | inst.shape.radii[1].to_bits()
        | inst.shape.radii[2].to_bits()
        | inst.shape.radii[3].to_bits())
        & 0x7fff_ffff)
        != 0;
    has_radius && (inst.shape.exponent != 2.0 || inst.shape.aspect != 1.0)
}

const fn contains_region(outer: [u32; 4], inner: [u32; 4]) -> bool {
    let [ox, oy, ow, oh] = outer;
    let [ix, iy, iw, ih] = inner;
    ix >= ox && iy >= oy && ix + iw <= ox + ow && iy + ih <= oy + oh
}

fn cover_region(a: [u32; 4], b: [u32; 4]) -> [u32; 4] {
    let x = a[0].min(b[0]);
    let y = a[1].min(b[1]);
    let right = (a[0] + a[2]).max(b[0] + b[2]);
    let bottom = (a[1] + a[3]).max(b[1] + b[3]);
    [x, y, right - x, bottom - y]
}

#[expect(
    clippy::cast_precision_loss,
    reason = "device pixel coordinates fit exactly in f32"
)]
fn bounds_cover_region(bounds: [f32; 4], region: [u32; 4]) -> bool {
    bounds[0] <= region[0] as f32
        && bounds[1] <= region[1] as f32
        && bounds[2] >= (region[0] + region[2]) as f32
        && bounds[3] >= (region[1] + region[3]) as f32
}

fn single_scissor_covers(
    mut scissors: impl Iterator<Item = [u32; 4]>,
    epoch_region: [u32; 4],
    required: [u32; 4],
) -> bool {
    let Some(first) = scissors.next() else {
        return false;
    };
    if scissors.next().is_some() {
        return false;
    }
    let device_scissor = [
        first[0] + epoch_region[0],
        first[1] + epoch_region[1],
        first[2],
        first[3],
    ];
    contains_region(device_scissor, required)
}

/// Whether `(op_idx, range_idx)` is the last consumer of `slot`'s current
/// image and `slot` is reused by a subsequent `begin` in this epoch.
fn is_last_consumer_before_reuse(
    ops: &[TileOp],
    op_idx: usize,
    range_idx: usize,
    slot: u8,
) -> bool {
    if ops[op_idx].sources[range_idx + 1..].contains(&Some(slot)) {
        return false;
    }
    for future in &ops[op_idx + 1..] {
        if future.sources.contains(&Some(slot)) {
            return false;
        }
        if future.target == slot {
            return future.begin;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(target: u8, sources: &[Option<u8>], begin: bool) -> TileOp {
        TileOp {
            pass: 0,
            target,
            sources: sources.to_vec(),
            begin,
            clear_region: [0, 0, 100, 100],
            backdrop: None,
        }
    }

    #[test]
    fn fused_clear_only_on_last_consumer_before_reuse() {
        let ops = vec![
            op(1, &[None], true),
            op(0, &[Some(1)], false),
            op(1, &[None], true),
            op(0, &[Some(1)], false),
        ];
        assert!(is_last_consumer_before_reuse(&ops, 1, 0, 1));
        assert!(!is_last_consumer_before_reuse(&ops, 3, 0, 1));

        let multi_read = vec![
            op(1, &[None], true),
            op(0, &[Some(1), Some(1)], false),
            op(1, &[None], true),
        ];
        assert!(!is_last_consumer_before_reuse(&multi_read, 1, 0, 1));
        assert!(is_last_consumer_before_reuse(&multi_read, 1, 1, 1));

        let continued_write = vec![
            op(1, &[None], true),
            op(0, &[Some(1)], false),
            op(1, &[None], false),
            op(0, &[Some(1)], false),
            op(1, &[None], true),
        ];
        assert!(!is_last_consumer_before_reuse(&continued_write, 1, 0, 1));
        assert!(is_last_consumer_before_reuse(&continued_write, 3, 0, 1));
    }

    #[test]
    fn fused_clear_requires_full_single_scissor_and_quad_coverage() {
        let epoch = [10, 20, 200, 200];
        let dirty = [30, 40, 50, 60];
        assert!(single_scissor_covers(
            [[20, 20, 50, 60]].into_iter(),
            epoch,
            dirty
        ));
        assert!(!single_scissor_covers(
            [[20, 20, 49, 60]].into_iter(),
            epoch,
            dirty
        ));
        assert!(!single_scissor_covers(
            [[20, 20, 50, 60], [80, 20, 10, 10]].into_iter(),
            epoch,
            dirty
        ));
        assert!(bounds_cover_region([30.0, 40.0, 80.0, 100.0], dirty));
        assert!(!bounds_cover_region([30.5, 40.0, 80.0, 100.0], dirty));
    }

    #[test]
    fn rrect_fast_instance_admits_solid_spans_cached_shadows_and_uniform_rrects() {
        let mut span = Instance::new(KIND_SPAN);
        span.meta[1] = PAINT_SOLID;
        assert!(is_rrect_fast_instance(&span));

        let mut cached_shadow = Instance::new(KIND_SHADOW);
        cached_shadow.meta[1] = PAINT_SOLID;
        cached_shadow.params[0] = 0.0;
        assert!(is_rrect_fast_instance(&cached_shadow));

        let mut analytic_shadow = cached_shadow;
        analytic_shadow.params[0] = 12.0;
        assert!(!is_rrect_fast_instance(&analytic_shadow));

        let mut rrect = Instance::new(KIND_FILL);
        rrect.meta[1] = PAINT_SOLID;
        rrect.affine = [2.5, 0.0, 0.0, 2.5, 0.0, 0.0, 0.0, 0.0];
        rrect.shape.aspect = 1.0;
        rrect.shape.exponent = 2.0;
        rrect.shape.radii = [12.0; 4];
        assert!(is_rrect_fast_instance(&rrect));

        let mut aniso_rrect = rrect;
        aniso_rrect.affine[3] = 3.0;
        assert!(!is_rrect_fast_instance(&aniso_rrect));

        let mut aniso_sharp = aniso_rrect;
        aniso_sharp.shape.radii = [0.0; 4];
        assert!(is_rrect_fast_instance(&aniso_sharp));

        let mut skewed = rrect;
        skewed.affine[1] = 0.25;
        assert!(!is_rrect_fast_instance(&skewed));

        let mut non_solid = rrect;
        non_solid.meta[1] = crate::render::instance::PAINT_TARGET_PREMULTIPLIED;
        assert!(!is_rrect_fast_instance(&non_solid));
    }

    #[test]
    fn linear_p3_premul_to_srgb_preserves_transparent_and_opaque_grey() {
        assert_eq!(linear_p3_premul_to_srgb([0.0; 4]), [0.0; 4]);
        let white = linear_p3_premul_to_srgb([1.0, 1.0, 1.0, 1.0]);
        for c in white {
            assert!((c - 1.0).abs() < 1e-5, "expected ~1.0, got {c}");
        }
        let half = linear_p3_premul_to_srgb([0.25, 0.25, 0.25, 0.5]);
        assert!((half[3] - 0.5).abs() < 1e-6);
        assert!(half[0] > 0.35 && half[0] < 0.40);
    }
}
