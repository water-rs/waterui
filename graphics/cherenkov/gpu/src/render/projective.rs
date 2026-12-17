//! Projective layers on the GPU (#84).
//!
//! A projective layer's subtree renders into a retained, layer-local
//! premultiplied linear-P3 RGBA16F texture at the planner's density, gets a
//! full area-average mip chain, and composes into its parent raster with
//! one quad drawn by the projective pipeline (`projective.wgsl`). A warm
//! layer whose content, density and layout are unchanged draws only that
//! quad: no local passes and no mip builds.

mod memory;
pub(super) mod tiles;
pub(super) use memory::Memory;

use cherenkov::LayerId;
use cherenkov::lowering::projective::{Homography, Limits, LocalImage};
use rustc_hash::{FxHashMap, FxHashSet};

use super::filter::FilterKey;
use super::instance::Stop;
use super::lower::ImageSource;

/// A retained local image: the projective layer and its density bucket,
/// Half-octave exponent of the texels per layer unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LocalKey {
    /// The projective layer.
    pub layer: LayerId,
    /// Retained picture allocation, or the entire projective layer.
    pub picture: Option<PictureId>,
    /// `2 * log2(density)`.
    pub bucket: i32,
}

/// A cell allocation owned by the grid and its retained image snapshots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PictureId(std::num::NonZeroUsize);

impl PictureId {
    /// A cell keeps its allocation across picture replacements. The prepared
    /// grid and every image snapshot own the allocation while its key is live.
    #[must_use]
    pub fn cell(cell: &std::sync::Arc<[i32; 2]>) -> Self {
        Self(std::ptr::NonNull::from(cell.as_ref()).addr())
    }
}

/// The signed half-octave exponent of the raster density.
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    reason = "a finite positive raster density has an exponent within i32"
)]
pub fn bucket(density: f64) -> i32 {
    (density.log2() * 2.0).round() as i32
}

/// How a planned layer composes into its parent raster this frame.
#[derive(Clone, Copy, Debug)]
pub struct Placement {
    /// The local image it samples.
    pub key: LocalKey,
    /// Parent raster pixels to base texels, front half-space at `w > 0`.
    pub inverse: Homography,
    /// Layer space to parent raster pixels.
    pub to_parent: Homography,
    /// The parent-raster pixels to shade, `[x0, y0, x1, y1)`.
    pub bounds: [u32; 4],
    /// Texels per layer unit.
    pub density: f64,
    /// Picture-texel ownership and texture origin. With a tile, `inverse`
    /// maps absolute parent pixels to the common picture texel grid.
    pub tile: Option<TilePlacement>,
}

/// The interior owns samples; the texture also holds its filtering apron.
#[derive(Clone, Copy, Debug)]
pub struct TilePlacement {
    pub interior: kurbo::Rect,
    pub origin: kurbo::Point,
}

impl Placement {
    /// The placement of `image`, stored under `key`.
    #[must_use]
    pub const fn new(key: LocalKey, image: &LocalImage) -> Self {
        Self {
            key,
            inverse: image.inverse,
            to_parent: image.to_parent,
            bounds: image.bounds,
            density: image.density,
            tile: None,
        }
    }

    /// The inverse homography rows for the composite, evaluated relative
    /// to the region origin (so the shader's device offsets stay small and
    /// exact in `f32`) and scaled by a positive power of two that brings
    /// the largest coefficient into `[0.5, 1)` — a positive scale keeps
    /// the front half-space.
    #[must_use]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "conditioned coefficients are stored as f32 instance data"
    )]
    pub fn record(&self) -> [Stop; 3] {
        let m = self.inverse.0;
        let (ox, oy) = if self.tile.is_some() {
            // Every tile evaluates the same rounded coefficients at the
            // same absolute point, so adjacent half-open cells cannot
            // disagree on ownership through independent origin rounding.
            (0.0, 0.0)
        } else {
            (f64::from(self.bounds[0]), f64::from(self.bounds[1]))
        };
        let rows = m.map(|r| [r[0], r[1], r[2] + r[0].mul_add(ox, r[1] * oy)]);
        let max = rows
            .iter()
            .flatten()
            .fold(0.0_f64, |acc, v| acc.max(v.abs()));
        let scale = if max > 0.0 {
            (-(max.log2().floor() + 1.0)).exp2()
        } else {
            1.0
        };
        let mut records = rows.map(|r| Stop {
            color: [
                (r[0] * scale) as f32,
                (r[1] * scale) as f32,
                (r[2] * scale) as f32,
                0.0,
            ],
            offset: 0.0,
            pad: [0.0; 3],
        });
        if let Some(tile) = self.tile {
            records[0].offset = tile.interior.x0 as f32;
            records[0].pad = [
                tile.interior.y0 as f32,
                tile.interior.x1 as f32,
                tile.interior.y1 as f32,
            ];
            records[1].offset = tile.origin.x as f32;
            records[1].pad[0] = tile.origin.y as f32;
        }
        // When the inverse homography is a 2D affine transform (constant `w > 0`),
        // its Jacobian is uniform across the entire quad. Precomputing the
        // isotropic 1-tap case here lets `projective.wgsl` skip the per-pixel
        // SVD, `atan2`/`cos`/`sin`, `log2`, and tap loop.
        if records[2].color[0] == 0.0 && records[2].color[1] == 0.0 && records[2].color[2] > 0.0 {
            const MAX_TAPS: f32 = 16.0;
            const TAP_SLACK: f32 = 1.0 / 256.0;
            let inv_z = 1.0_f32 / records[2].color[2];
            let jx = records[0].color[0] * inv_z;
            let jy = records[0].color[1] * inv_z;
            let jz = records[1].color[0] * inv_z;
            let jw = records[1].color[1] * inv_z;
            let xx = jy.mul_add(jy, jx * jx);
            let xy = jy.mul_add(jw, jx * jz);
            let yy = jw.mul_add(jw, jz * jz);
            let root = (0.5 * (xx - yy)).hypot(xy);
            let mean = f32::midpoint(xx, yy);
            let a = (mean + root).sqrt();
            let b = (mean - root).max(0.0).sqrt();
            let b_eff = b.max(1.0).max(a / MAX_TAPS);
            let taps = (a / b_eff - TAP_SLACK).ceil().clamp(1.0, MAX_TAPS);
            if taps <= 1.0 && inv_z.is_finite() && b_eff.is_finite() {
                records[2].offset = b_eff.log2();
                records[2].pad[0] = 1.0;
                records[2].pad[1] = inv_z;
            }
        }
        records
    }
}

/// What a retained local image was realized from. The layer's pose,
/// opacity and blend are absent: changing them only moves the sample.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Key {
    /// Layer space to base texels (density and the stable texel-grid
    /// origin).
    local_to_texel: [f64; 6],
    /// The base level size in texels.
    pub size: (u32, u32),
    /// [`cherenkov::SurfaceTree::content_stamp`] of the layer.
    stamp: u64,
    /// The renderer's image-replacement count.
    replacements: u64,
    /// The space the image stores its pixels in: linear for a projective
    /// layer's local image, the realizing level's for a retained picture.
    pub space: cherenkov::BlendSpace,
}

impl Key {
    /// The key of `image`, stored in `space`, at content stamp `stamp`
    /// after `replacements` image replacements.
    #[must_use]
    pub const fn new(
        image: &LocalImage,
        space: cherenkov::BlendSpace,
        stamp: u64,
        replacements: u64,
    ) -> Self {
        Self {
            local_to_texel: image.local_to_texel.as_coeffs(),
            size: image.size,
            stamp,
            replacements,
            space,
        }
    }

    /// Whether the image was realized from the layer's content at
    /// `stamp` after `replacements` image replacements. Stamps and the
    /// count only grow, so an image that is not current can never be
    /// composed again.
    #[must_use]
    pub const fn is_current(&self, stamp: u64, replacements: u64) -> bool {
        self.stamp == stamp && self.replacements == replacements
    }
}

/// Renderer-side inputs a realization read that the content stamp does
/// not cover: they decide whether a retained image is still current.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Deps {
    /// Filter chains its passes ran (layer filters and backdrop groups).
    pub filters: Vec<FilterKey>,
    /// Textures its instances sampled whose pixels change without a tree
    /// edit: GPU content, external frames and shader paints.
    pub images: Vec<ImageSource>,
    /// The surface's interop generation when it sampled GPU content or an
    /// external frame, bumped whenever either is installed or resized.
    pub interop: Option<u64>,
}

impl Deps {
    /// What the realization lowered into `frame` from filter entry
    /// `filters` and pass `passes` on reads, on a surface at interop
    /// generation `interop`.
    #[must_use]
    pub fn of(frame: &super::lower::Frame, filters: usize, passes: usize, interop: u64) -> Self {
        let mut deps = Self::default();
        for (_, key) in &frame.filters[filters..] {
            if !deps.filters.contains(key) {
                deps.filters.push(*key);
            }
        }
        for image in frame.passes[passes..]
            .iter()
            .flat_map(|pass| &pass.ranges)
            .filter_map(|range| range.image.as_ref())
        {
            let interop_source = matches!(image, ImageSource::Content(_));
            if interop_source {
                deps.interop = Some(interop);
            }
            if (interop_source || matches!(image, ImageSource::Shader(_)))
                && !deps.images.contains(image)
            {
                deps.images.push(image.clone());
            }
        }
        deps
    }
}

/// A local image this frame renders: allocated before encoding, and
/// current once the frame's encode succeeded.
#[derive(Clone, Debug)]
pub struct Realize {
    /// Keeps picture identity alive until its pixels are retired.
    pub picture: Option<PictureImage>,
    /// Where it is stored.
    pub key: LocalKey,
    /// What it is realized from.
    pub cache: Key,
    /// Every level's size, base first.
    pub levels: Vec<(u32, u32)>,
    /// What its rendering read.
    pub deps: Deps,
    /// The bytes its texture holds: what the driver commits for a picture
    /// image, which the picture share admits, and texel storage for a
    /// projective layer, which the core planner admits.
    pub bytes: u64,
}

/// Texel storage for an image's complete mip chain.
pub fn mip_bytes(levels: &[(u32, u32)]) -> u64 {
    levels
        .iter()
        .map(|&(w, h)| super::texel_bytes(super::WORKING_FORMAT) * u64::from(w) * u64::from(h))
        .sum()
}

/// The texture a local image with mip `levels` is created as.
///
/// Every local image, a retained picture's included, stores the working
/// format whatever its content's range: a compact 8-bit store moves each
/// colour by up to half a code, which bands a gradient and shifts a solid
/// fill visibly away from what the same commands draw unretained
/// (water-rs/waterui#4235).
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    reason = "a mip chain has at most 32 levels"
)]
pub fn descriptor(levels: &[(u32, u32)]) -> wgpu::TextureDescriptor<'static> {
    let (width, height) = levels[0];
    wgpu::TextureDescriptor {
        label: Some("projective image"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: levels.len() as u32,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: super::WORKING_FORMAT,
        // A capture inside the local image copies out of it; a
        // blended composite inside it copies it aside.
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    }
}

impl Realize {
    pub const fn bytes(&self) -> u64 {
        self.bytes
    }
}

/// What one surface's lowering needs to plan and reuse local images.
pub struct Inputs {
    /// The admitted image dimension and bytes.
    pub limits: Limits,
    /// The renderer's image-replacement count.
    pub replacements: u64,
    /// The surface's interop generation.
    pub interop: u64,
    /// Retained images whose renderer-side inputs changed since they were
    /// realized.
    pub stale: FxHashSet<LocalKey>,
    /// Optional picture storage admitted beside this frame's raster resources.
    pub picture_bytes: u64,
}

/// Immutable source and raster bounds of a retained picture.
#[derive(Clone, Debug)]
pub struct PictureImage {
    pub source: cherenkov::Picture,
    pub grid: tiles::Grid,
    pub anchor: kurbo::Vec2,
    pub cell: std::sync::Arc<[i32; 2]>,
}

impl PictureImage {
    pub fn identity(&self) -> PictureId {
        PictureId::cell(&self.cell)
    }
}

/// One retained local image and its mip chain.
pub struct Entry {
    /// Snapshot and local raster domain for a nested picture.
    pub picture: Option<PictureImage>,
    /// Its density bucket.
    pub bucket: i32,
    /// What the texture holds; `None` until a realization completed.
    pub key: Option<Key>,
    /// The inputs its realization read.
    pub deps: Deps,
    /// The RGBA16F texture with every level.
    pub texture: wgpu::Texture,
    /// A view of every level, sampled by the composite.
    pub view: wgpu::TextureView,
    /// One view per level: level 0 is the render target, every level is
    /// a mip source or destination.
    pub levels: Vec<wgpu::TextureView>,
    /// Bind groups reading level `i` for building level `i + 1`.
    pub mips: Vec<wgpu::BindGroup>,
    /// Composite bind groups by `(blend backdrop slot, mask texture)`,
    /// valid under `binds_stamp`.
    pub binds: FxHashMap<(Option<usize>, Option<u64>), wgpu::BindGroup>,
    /// The `(surface bind generation, mask texture generation)` `binds`
    /// were built under.
    pub binds_stamp: (u64, u64),
    /// The renderer frame count that last composed it.
    pub last_used: u64,
    /// The bytes its texture holds, as its [`Realize::bytes`] admitted.
    bytes: u64,
}

impl Entry {
    pub fn matches(&self, key: LocalKey) -> bool {
        self.bucket == key.bucket
            && self.picture.as_ref().map(PictureImage::identity) == key.picture
    }

    pub fn local_key(&self, layer: LayerId) -> LocalKey {
        LocalKey {
            layer,
            picture: self.picture.as_ref().map(PictureImage::identity),
            bucket: self.bucket,
        }
    }

    /// CPU allocations retained by an image, counting shared sources once.
    pub fn cpu_bytes(&self, shared: &mut Memory) -> u64 {
        (std::mem::size_of::<Self>()
            + self.levels.capacity() * std::mem::size_of::<wgpu::TextureView>()
            + self.mips.capacity() * std::mem::size_of::<wgpu::BindGroup>()
            + self.binds.capacity()
                * std::mem::size_of::<((Option<usize>, Option<u64>), wgpu::BindGroup)>())
            as u64
            + self.picture.as_ref().map_or(0, |picture| {
                shared.source(&picture.source) + shared.cell(&picture.cell)
            })
    }

    /// The bytes its texture holds, every mip level included.
    #[must_use]
    pub const fn bytes(&self) -> u64 {
        self.bytes
    }
}

impl Entry {
    /// A cleared entry for bucket `bucket` holding a new `levels`-level
    /// texture of `bytes`, its views and its mip bind groups.
    #[must_use]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a mip chain has at most 32 levels"
    )]
    pub fn new(
        device: &wgpu::Device,
        pipelines: &Pipelines,
        bucket: i32,
        levels: &[(u32, u32)],
        bytes: u64,
    ) -> Self {
        let texture = device.create_texture(&descriptor(levels));
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let views: Vec<wgpu::TextureView> = (0..levels.len() as u32)
            .map(|level| {
                texture.create_view(&wgpu::TextureViewDescriptor {
                    label: Some("projective level"),
                    base_mip_level: level,
                    mip_level_count: Some(1),
                    ..wgpu::TextureViewDescriptor::default()
                })
            })
            .collect();
        let mips = views[..views.len() - 1]
            .iter()
            .map(|previous| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("projective mip"),
                    layout: &pipelines.mip_layout,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(previous),
                    }],
                })
            })
            .collect();
        Self {
            bucket,
            picture: None,
            key: None,
            deps: Deps::default(),
            texture,
            view,
            levels: views,
            mips,
            binds: FxHashMap::default(),
            binds_stamp: (u64::MAX, u64::MAX),
            last_used: 0,
            bytes,
        }
    }

    /// Whether the texture has the requested base size and mip chain.
    #[must_use]
    pub fn fits(&self, levels: &[(u32, u32)]) -> bool {
        let s = self.texture.size();
        (s.width, s.height) == levels[0] && self.levels.len() == levels.len()
    }

    /// Release obsolete texture views even while this cached image is undrawn.
    pub fn retire_binds(&mut self, stamp: (u64, u64)) {
        if self.binds_stamp != stamp {
            self.binds.clear();
            self.binds_stamp = stamp;
        }
    }

    /// The composite bind group reading this image with the blend backdrop
    /// `(slot, view)` and the mask texture `(key, view)`, rebuilt when the
    /// `(surface bind generation, mask texture generation)` stamp moved.
    pub fn bind(
        &mut self,
        device: &wgpu::Device,
        pipelines: &Pipelines,
        (slot, backdrop): (Option<usize>, Option<&wgpu::TextureView>),
        (mask_key, mask): (Option<u64>, Option<&wgpu::TextureView>),
        stamp: (u64, u64),
        dummy: &wgpu::TextureView,
    ) -> &wgpu::BindGroup {
        self.retire_binds(stamp);
        let view = &self.view;
        self.binds.entry((slot, mask_key)).or_insert_with(|| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("projective composite"),
                layout: &pipelines.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&pipelines.sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(backdrop.unwrap_or(dummy)),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::TextureView(mask.unwrap_or(dummy)),
                    },
                ],
            })
        })
    }

    /// Encodes one pass per mip level, each the area average of the level
    /// above it.
    pub fn build_mips(&self, encoder: &mut wgpu::CommandEncoder, pipelines: &Pipelines) {
        for (bind, level) in self.mips.iter().zip(&self.levels[1..]) {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("projective mip"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: level,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(
                pipelines.mip[super::format_slot(self.texture.format())]
                    .as_ref()
                    .expect("mip format prepared"),
            );
            pass.set_bind_group(0, bind, &[]);
            pass.draw(0..3, 0..1);
        }
    }
}

/// The projective pipelines and their layouts, built on the first frame
/// that composes a projective layer.
pub struct Pipelines {
    cache: super::PipelineCache,
    /// The composite's group-1 layout.
    pub layout: wgpu::BindGroupLayout,
    /// The composite's pipeline layout and module, kept for the formats
    /// a later surface draws into.
    composite_layout: wgpu::PipelineLayout,
    programs: [super::shaders::RenderProgram; 2],
    /// `[format slot][variant]` composite pipelines (`0` source-over,
    /// `1` replace, `2` unclipped isotropic 2D-affine source-over), built
    /// for each format a projective composite lands in.
    composite: super::FormatCells<Option<[wgpu::RenderPipeline; 3]>>,
    /// Linear/linear/linear clamp-to-edge sampling without hardware
    /// anisotropy: the shader integrates the anisotropic footprint.
    pub sampler: wgpu::Sampler,
    /// The mip level pipeline's layout.
    pub mip_layout: wgpu::BindGroupLayout,
    /// The mip level pipeline.
    mip: super::FormatCells<Option<wgpu::RenderPipeline>>,
    mip_program: super::shaders::RenderProgram,
    mip_pipeline_layout: wgpu::PipelineLayout,
}

impl Pipelines {
    /// Builds the composite's layouts over the engine's group-0
    /// `layout0`, and the mip pipeline; [`Self::prepare`] builds the
    /// composite for each target format.
    pub fn new(
        device: &wgpu::Device,
        delivery: super::shaders::ShaderDelivery,
        layout0: &wgpu::BindGroupLayout,
        cache: super::PipelineCache,
    ) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("cherenkov projective 1"),
            entries: &super::layout_entries(super::bindings::PROJECTIVE_GROUP1),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("cherenkov projective"),
            bind_group_layouts: &[Some(layout0), Some(&layout)],
            immediate_size: 0,
        });
        let programs = delivery.projective_programs(device);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("projective image"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            anisotropy_clamp: 1,
            ..wgpu::SamplerDescriptor::default()
        });
        let mip_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("cherenkov mip"),
            entries: &super::layout_entries(super::bindings::MIP_GROUP0),
        });
        let mip_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("cherenkov mip"),
            bind_group_layouts: &[Some(&mip_layout)],
            immediate_size: 0,
        });
        let mip_program = delivery.mip_program(device);
        Self {
            cache,
            layout,
            composite_layout: pipeline_layout,
            programs,
            composite: Default::default(),
            sampler,
            mip_layout,
            mip: Default::default(),
            mip_program,
            mip_pipeline_layout,
        }
    }

    /// Whether the composite into `format` is built.
    pub const fn has(&self, format: wgpu::TextureFormat) -> bool {
        self.composite[super::format_slot(format)].is_some()
    }

    /// Builds the source-over and replace composites into `format`,
    /// unless they exist.
    pub fn prepare(&mut self, device: &wgpu::Device, format: wgpu::TextureFormat) {
        self.mip[super::format_slot(format)].get_or_insert_with(|| {
            quad_pipeline(
                device,
                &self.mip_pipeline_layout,
                &self.mip_program,
                format,
                None,
                &self.cache,
            )
        });
        let cell = &mut self.composite[super::format_slot(format)];
        if cell.is_some() {
            return;
        }
        *cell = Some(
            [(false, 0usize), (true, 0), (false, 1)].map(|(replace, prog)| {
                let component = wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::One,
                    dst_factor: if replace {
                        wgpu::BlendFactor::Zero
                    } else {
                        wgpu::BlendFactor::OneMinusSrcAlpha
                    },
                    operation: wgpu::BlendOperation::Add,
                };
                quad_pipeline(
                    device,
                    &self.composite_layout,
                    &self.programs[prog],
                    format,
                    Some(wgpu::BlendState {
                        color: component,
                        alpha: component,
                    }),
                    &self.cache,
                )
            }),
        );
    }

    /// The composite into format slot `slot`: general source-over, `replace`,
    /// or the unclipped isotropic 2D-affine specialization (`affine && !replace`).
    ///
    /// # Panics
    /// When [`Self::prepare`] has not built that format's composite.
    pub const fn composite(
        &self,
        slot: usize,
        replace: bool,
        affine: bool,
    ) -> &wgpu::RenderPipeline {
        let index = if replace {
            1
        } else if affine {
            2
        } else {
            0
        };
        &self.composite[slot]
            .as_ref()
            .expect("projective composite prepared for the target format")[index]
    }
}

/// A triangle-list pipeline over `vs_main` and `fragment` of `module`,
/// without vertex buffers, writing `format` through `blend`.
pub(super) fn quad_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    program: &super::shaders::RenderProgram,
    format: wgpu::TextureFormat,
    blend: Option<wgpu::BlendState>,
    cache: &super::PipelineCache,
) -> wgpu::RenderPipeline {
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(program.fragment_entry),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: &program.vertex,
            entry_point: Some(program.vertex_entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &program.fragment,
            entry_point: Some(program.fragment_entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: None,
            ..wgpu::PrimitiveState::default()
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: cache.handle.as_ref(),
    });
    cache.persist();
    pipeline
}

#[cfg(test)]
mod tests {
    use super::*;
    use cherenkov::kurbo::Affine;

    #[test]
    fn neighboring_tiles_share_ownership_coordinates() {
        let inverse = Homography::affine(Affine::new([1.1, 0.2, -0.3, 0.9, 0.25, -0.75]));
        let mut placement = Placement {
            key: LocalKey {
                layer: LayerId::new(1),
                picture: None,
                bucket: 0,
            },
            inverse,
            to_parent: Homography::affine(Affine::IDENTITY),
            bounds: [0, 0, 90, 60],
            density: 1.0,
            tile: Some(TilePlacement {
                interior: kurbo::Rect::new(0.0, 0.0, 64.0, 64.0),
                origin: (-2.0, -2.0).into(),
            }),
        };
        let left = placement.record();
        placement.bounds = [40, 24, 150, 100];
        placement.tile = Some(TilePlacement {
            interior: kurbo::Rect::new(64.0, 0.0, 128.0, 64.0),
            origin: (62.0, -2.0).into(),
        });
        let right = placement.record();
        // These are classifier coefficients, not rendered pixels: both
        // draws must evaluate precisely the same point at a shared edge.
        for (left, right) in left.iter().zip(&right) {
            assert_eq!(left.color.map(f32::to_bits), right.color.map(f32::to_bits));
        }
        assert_eq!(left[0].pad[1].to_bits(), right[0].offset.to_bits());
        assert_eq!(left[1].offset.to_bits(), (-2.0_f32).to_bits());
        assert_eq!(right[1].offset.to_bits(), 62.0_f32.to_bits());
    }

    #[test]
    fn records_evaluate_relative_to_the_region_origin_with_a_positive_scale() {
        let inverse = Homography([[2.0, 0.5, -30.0], [0.25, 3.0, 12.0], [0.001, 0.0, 1.5]]);
        let placement = Placement {
            key: LocalKey {
                layer: LayerId::new(1),
                picture: None,
                bucket: 0,
            },
            inverse,
            to_parent: Homography::affine(Affine::IDENTITY),
            bounds: [40, 24, 90, 60],
            density: 1.0,
            tile: None,
        };
        let rows = placement.record();
        let (x, y) = (57.5, 31.5);
        let want = inverse.map(x, y);
        let d = [x - 40.0, y - 24.0];
        let got: Vec<f64> = rows
            .iter()
            .map(|r| {
                f64::from(r.color[2])
                    + f64::from(r.color[0]).mul_add(d[0], f64::from(r.color[1]) * d[1])
            })
            .collect();
        // Same projective point, positive homogeneous scale.
        let s = got[2] / want[2];
        assert!(s > 0.0);
        for (g, w) in got.iter().zip(want) {
            assert!(
                (g - w * s).abs() < 1e-5 * (w * s).abs().max(1.0),
                "{g} vs {}",
                w * s
            );
        }
        let max = rows
            .iter()
            .flat_map(|r| &r.color[..3])
            .fold(0.0_f32, |m, v| m.max(v.abs()));
        assert!((0.5..1.0).contains(&max), "{max}");
        assert_eq!(
            rows[2].pad[0], 0.0,
            "perspective homography must not use the isotropic affine fast path"
        );
    }

    #[test]
    fn isotropic_affine_sets_fast_path_record_fields_and_anisotropic_does_not() {
        let mk = |inverse: Homography| Placement {
            key: LocalKey {
                layer: LayerId::new(1),
                picture: None,
                bucket: 0,
            },
            inverse,
            to_parent: Homography::affine(Affine::IDENTITY),
            bounds: [0, 0, 128, 128],
            density: 1.0,
            tile: None,
        };
        let translated = mk(Homography::affine(Affine::translate((12.5, -7.25)))).record();
        assert_eq!(translated[2].pad[0], 1.0);
        assert!(
            translated[2].pad[1]
                .mul_add(translated[2].color[2], -1.0)
                .abs()
                < 1e-6
        );
        assert!(translated[2].offset <= 0.0);

        let minified = mk(Homography::affine(Affine::scale(2.0))).record();
        assert_eq!(minified[2].pad[0], 1.0);
        assert!((minified[2].offset - 1.0).abs() < 1e-5);

        let anisotropic = mk(Homography::affine(Affine::scale_non_uniform(4.0, 1.0))).record();
        assert_eq!(anisotropic[2].pad[0], 0.0);
    }
}
