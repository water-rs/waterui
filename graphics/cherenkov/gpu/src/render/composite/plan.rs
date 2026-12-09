//! Image lifetimes derived from the completed canonical frame.
//!
//! A scratch depth is an allocation address, not an image identity. Every
//! clear starts a new generation; reads name that generation before any
//! physical attachment is assigned.
//!
//! Logical images exist independently of native tile execution. A backend
//! without an executor keeps the same lifetimes and records why every image
//! requires materialized storage.

use std::ops::Range;

use crate::render::present::ColorRange;

use super::super::composition::Materialization;
use super::super::instance::{
    FLAG_BLEND_SRC, KIND_GLYPH, PAINT_PROJECTIVE, PAINT_TEXTURE, composite_blend_code,
};
use super::super::lower::{
    DrawRange, Frame, ImageSource, PipelineKind, Source, Target, device_bbox,
};

/// How a tile executor orders two accesses to one pixel of one
/// attachment slot within a single pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ordering {
    /// Fragments covering the same pixel are ordered against each other,
    /// so a draw reads exactly what the epoch's earlier draws wrote into
    /// the slot — Apple's `raster_order_group(0)` or Vulkan's
    /// `VK_EXT_rasterization_order_attachment_access`.
    #[cfg_attr(
        not(any(unix, test)),
        expect(dead_code, reason = "constructed by unix tile executors")
    )]
    PerPixel,
    /// A draw can read a slot an earlier draw wrote, as an input
    /// attachment, when an explicit by-region barrier separates them;
    /// overlapping fragments within one draw that both read and write the
    /// same slot are unordered (`VK_KHR_dynamic_rendering_local_read`
    /// without rasterization-order attachment access, #2570).
    LocalReadByRegion,
    /// Accesses are ordered only at pass granularity: a draw that reads
    /// a slot an earlier draw of the same pass wrote is undefined, so no
    /// epoch can carry a destination or slot read.
    PerPass,
}

/// What a backend's tile executor can hold, as the planner must respect
/// it: how many attachment slots it binds at once (slot zero, the stored
/// output, included), the pixel format every slot carries, and the
/// ordering it guarantees within one pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Attachment slots the executor binds at once, slot zero included.
    /// Fewer than two slots cannot hold an intermediate beside the
    /// output, so no epoch forms.
    pub slots: u8,
    /// The format every attachment slot carries. An image stored in any
    /// other format cannot enter an epoch.
    pub format: wgpu::TextureFormat,
    /// The ordering the executor guarantees within one pass.
    pub ordering: Ordering,
}

/// The storage formats of a frame's images: a part's or plane's is the
/// surface's, a semantic isolation's the scratch format, a projected
/// image's the working format, and a capture's that of what it copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Formats {
    /// Select compact storage for eligible materialized images.
    pub content: bool,
    /// The surface target's format.
    pub surface: wgpu::TextureFormat,
    /// The isolation scratch format.
    pub scratch: wgpu::TextureFormat,
}

impl Formats {
    /// The format `frame` stores pass target `target` in.
    fn of(self, frame: &Frame, target: Target) -> wgpu::TextureFormat {
        match target {
            Target::Part(_) | Target::Plane(_) => self.surface,
            Target::Scratch(_) => self.scratch,
            Target::Projected(_) => super::super::WORKING_FORMAT,
            Target::Backdrop { .. } => {
                let copy_from = frame
                    .passes
                    .iter()
                    .find_map(|pass| pass.capture.filter(|_| pass.target == target))
                    .expect("a capture image is produced by its capture pass")
                    .copy_from;
                self.of(frame, copy_from)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogicalImageId(pub usize);

#[derive(Clone, Debug)]
pub struct LogicalImage {
    /// Physical texture slot for a materialized scratch image.
    pub backing: Option<usize>,
    pub color_range: ColorRange,
    pub target: Target,
    pub generation: usize,
    pub region: [u32; 4],
    pub space: cherenkov::BlendSpace,
    pub format: wgpu::TextureFormat,
    pub producer: Option<usize>,
    pub last_consumer: usize,
    pub storage: Storage,
}

/// Where a logical image's pixels live for the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Storage {
    /// The image never reaches device memory: it lives in a tile epoch's
    /// attachment slot and is read back through attachment fetch.
    OnChip,
    /// The image is written to a device-memory texture, for this reason.
    Materialized(Materialization),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadKind {
    CorrespondingPixel,
    FrozenSnapshot,
    Neighborhood,
    Opaque,
}

/// How a reading draw combines the image it samples with its
/// destination. It decides whether the image may take compact storage:
/// an image a [`Combine::Blend`] or [`Combine::SourceOverCrossSpace`]
/// reads keeps float storage (#3458).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Combine {
    /// Not a composite of the image over a destination: a load, a
    /// snapshot, or a capture.
    None,
    /// A `Normal` (source-over) composite in the destination's space.
    SourceOver,
    /// A `Normal` composite blended in the source's space because that
    /// space differs from the destination's. Its space conversion amplifies
    /// compact-storage quantisation rather than preserving the error at the
    /// destination's output precision.
    SourceOverCrossSpace,
    /// A composite under any non-`Normal` blend mode: an arithmetic blend
    /// (plus-lighter, multiply, …) or a Porter-Duff operator that reads
    /// the destination explicitly.
    Blend,
}

impl Combine {
    /// Whether compact storage would quantise an input this composite
    /// consumes at float precision.
    const fn keeps_float(self) -> bool {
        matches!(self, Self::SourceOverCrossSpace | Self::Blend)
    }
}

#[derive(Clone, Debug)]
pub struct Read {
    pub image: LogicalImageId,
    pub kind: ReadKind,
    /// How the reader combines the image with its destination.
    pub combine: Combine,
    /// The last pass before the reader that wrote `image`; `None` when
    /// no earlier pass did — the image entered the frame already written
    /// (a retained projected image), or the reader itself opens it.
    pub writer: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct TileOp {
    pub pass: usize,
    pub target: u8,
    pub sources: Vec<Option<u8>>,
    pub begin: bool,
    /// Where a `begin` whose slot still holds a dead image has to clear:
    /// every region this epoch writes that image over, and every region
    /// it reads the image from, so the slot reads transparent everywhere
    /// the image's own clear would have. Only `begin` consults it.
    pub clear_region: [u32; 4],
    pub backdrop: Option<ReadKind>,
}

/// Which attachment hazards a by-region barrier inside a dynamic rendering
/// pass must order under [`Ordering::LocalReadByRegion`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ByRegionBarrier {
    /// Prior colour-attachment writes (`COLOR_ATTACHMENT_OUTPUT`) become
    /// visible to subsequent input-attachment reads (`FRAGMENT_SHADER`).
    pub raw: bool,
    /// Prior input-attachment reads (`FRAGMENT_SHADER`) complete before
    /// subsequent colour-attachment writes (`COLOR_ATTACHMENT_OUTPUT`).
    pub war: bool,
}

impl ByRegionBarrier {
    /// No hazard between adjacent steps; both stay in the same run.
    #[cfg(any(
        all(unix, not(target_vendor = "apple"), not(target_arch = "wasm32")),
        test
    ))]
    pub const NONE: Self = Self {
        raw: false,
        war: false,
    };

    /// Whether any hazard requires a barrier before the step.
    #[must_use]
    pub const fn any(self) -> bool {
        self.raw || self.war
    }

    /// Combines two barriers so skipping a culled draw never drops the
    /// hazards that subsequent visible draws rely on.
    #[cfg(any(
        all(unix, not(target_vendor = "apple"), not(target_arch = "wasm32")),
        test
    ))]
    #[must_use]
    pub const fn merge(self, other: Self) -> Self {
        Self {
            raw: self.raw || other.raw,
            war: self.war || other.war,
        }
    }
}

/// One atomic draw or slot-reuse clear in a [`Ordering::LocalReadByRegion`]
/// schedule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TileStepKind {
    /// Reused-slot clear (`tile_clear` over `op.clear_region`).
    Clear,
    /// One contiguous sub-range of `pass.ranges[range]` whose instances are
    /// safe to issue in one draw without internal by-region barriers.
    Draw { range: usize, instances: Range<u32> },
}

/// One scheduled step of a [`Ordering::LocalReadByRegion`] epoch, in
/// submission order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TileStep {
    /// By-region barrier to record immediately before this step, if any.
    pub barrier: ByRegionBarrier,
    /// Index into [`TileEpoch::ops`].
    pub op: usize,
    /// The slot clear or instance sub-draw this step executes.
    pub kind: TileStepKind,
}

/// Explicit run/barrier schedule for a [`Ordering::LocalReadByRegion`] epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ByRegionSchedule {
    /// Ordered steps, with self-overlapping target-reading draws split and
    /// by-region barriers attached to the step that opens each dependent run.
    pub steps: Vec<TileStep>,
    /// Total by-region barrier commands emitted inside the rendering scope.
    pub barriers: u32,
    /// Number of barriers carrying a RAW (`COLOR_ATTACHMENT_OUTPUT` → `FRAGMENT_SHADER`) hazard.
    pub raw_barriers: u32,
    /// Number of barriers carrying a WAR (`FRAGMENT_SHADER` → `COLOR_ATTACHMENT_OUTPUT`) hazard.
    pub war_barriers: u32,
}

/// Slot zero is the persistent output. Other slots have no device-memory
/// backing and are cleared at each logical image's original begin point.
///
/// One epoch is one native pass. [`ExecutionPlan::partition`] coalesces
/// adjacent intervals that store into the same logical image into a
/// single epoch, so an epoch's ops can cover several intervals and the
/// output stays in tile memory across all of them.
#[derive(Clone, Debug)]
pub struct TileEpoch {
    pub passes: Range<usize>,
    pub output: LogicalImageId,
    pub region: [u32; 4],
    pub slots: u8,
    pub ops: Vec<TileOp>,
    /// Present only under [`Ordering::LocalReadByRegion`]; `None` under
    /// [`Ordering::PerPixel`], which orders fragments implicitly.
    pub by_region: Option<ByRegionSchedule>,
}

impl TileEpoch {
    /// Number of explicit in-pass by-region barriers this epoch records.
    #[must_use]
    pub fn barrier_count(&self) -> u32 {
        self.by_region.as_ref().map_or(0, |s| s.barriers)
    }
}

#[derive(Clone, Debug)]
pub enum Segment {
    Portable(Range<usize>),
    NativeEpoch(TileEpoch),
}

#[derive(Clone, Debug)]
pub struct ScratchSlot {
    pub format: wgpu::TextureFormat,
    pub size: (u32, u32),
    last_consumer: usize,
}

#[derive(Default)]
pub struct ExecutionPlan {
    pub scratch: Vec<ScratchSlot>,
    pub images: Vec<LogicalImage>,
    pub targets: Vec<LogicalImageId>,
    pub reads: Vec<Vec<Option<Read>>>,
    /// The target contents retained by each load pass, before its draws.
    /// A clear starts a new image and has no dependency on the old contents.
    pub loads: Vec<Option<Read>>,
    /// Destination snapshots copied before blended draws, including a clear pass.
    pub backdrops: Vec<Option<Read>>,
    /// Per pass, the read its capture performs: the source logical
    /// image, [`ReadKind::FrozenSnapshot`], and the last pass that
    /// wrote that image before the capture. `None` for a pass without
    /// a capture.
    pub captures: Vec<Option<Read>>,
    pub segments: Vec<Segment>,
    native: Vec<Option<usize>>,
    /// Whether this frame's logical images have been analyzed.
    planned: bool,
}

impl ExecutionPlan {
    pub fn bytes(&self) -> u64 {
        (self.scratch.capacity() * std::mem::size_of::<ScratchSlot>()
            + self.images.capacity() * std::mem::size_of::<LogicalImage>()
            + self.native.capacity() * std::mem::size_of::<Option<usize>>()
            + self.targets.capacity() * std::mem::size_of::<LogicalImageId>()
            + self.reads.capacity() * std::mem::size_of::<Vec<Option<Read>>>()
            + self
                .reads
                .iter()
                .map(|reads| reads.capacity() * std::mem::size_of::<Option<Read>>())
                .sum::<usize>()
            + self.captures.capacity() * std::mem::size_of::<Option<Read>>()
            + self.loads.capacity() * std::mem::size_of::<Option<Read>>()
            + self.backdrops.capacity() * std::mem::size_of::<Option<Read>>()
            + self.segments.capacity() * std::mem::size_of::<Segment>()
            + self
                .segments
                .iter()
                .map(|segment| match segment {
                    Segment::Portable(_) => 0,
                    Segment::NativeEpoch(epoch) => {
                        epoch.ops.capacity() * std::mem::size_of::<TileOp>()
                            + epoch
                                .ops
                                .iter()
                                .map(|op| op.sources.capacity() * std::mem::size_of::<Option<u8>>())
                                .sum::<usize>()
                            + epoch.by_region.as_ref().map_or(0, |schedule| {
                                schedule.steps.capacity() * std::mem::size_of::<TileStep>()
                            })
                    }
                })
                .sum::<usize>()) as u64
    }

    /// The plan for `frame`, where `formats` are what the frame's images
    /// are stored in and `limits` is what the
    /// backend's tile executor can hold.
    pub fn build(frame: &Frame, formats: Formats, limits: Result<Limits, Materialization>) -> Self {
        let mut plan = Self {
            planned: true,
            ..Self::default()
        };
        // The logical image each pass target currently names and the
        // last pass that wrote it. A clear opens a new generation with
        // no writer yet; a load continues the image and becomes its
        // latest writer; an image no pass produces — a retained
        // projected image — has none.
        let mut current: Vec<(Target, LogicalImageId, Option<usize>)> = Vec::new();
        for (index, pass) in frame.passes.iter().enumerate() {
            let previous = current
                .iter()
                .position(|(target, ..)| *target == pass.target);
            let prior = previous.map(|previous| Read {
                image: current[previous].1,
                kind: ReadKind::CorrespondingPixel,
                combine: Combine::None,
                writer: current[previous].2,
            });
            plan.loads
                .push(prior.clone().filter(|_| pass.clear.is_none()));
            plan.backdrops.push(
                prior
                    .filter(|_| pass.backdrop_copy.is_some())
                    .map(|read| Read {
                        kind: ReadKind::FrozenSnapshot,
                        ..read
                    }),
            );
            let image = if let Some(previous) = previous.filter(|_| pass.clear.is_none()) {
                current[previous].1
            } else {
                let generation = previous.map_or(0, |p| plan.images[current[p].1.0].generation + 1);
                let id = LogicalImageId(plan.images.len());
                plan.images.push(LogicalImage {
                    backing: None,
                    color_range: ColorRange::Standard,
                    target: pass.target,
                    generation,
                    region: pass.region,
                    space: pass.space,
                    format: formats.of(frame, pass.target),
                    producer: Some(index),
                    last_consumer: index,
                    storage: Storage::Materialized(initial(pass.target)),
                });
                if let Some(p) = previous {
                    current[p] = (pass.target, id, None);
                } else {
                    current.push((pass.target, id, None));
                }
                id
            };
            plan.images[image.0].last_consumer = index;
            plan.targets.push(image);
            // Reads resolve before this pass records itself as its
            // target's last writer, so a writer never names the reading
            // pass or a later one.
            let reads = pass
                .ranges
                .iter()
                .map(|range| plan.resolve_read(frame, formats, range, index, &mut current))
                .collect();
            plan.reads.push(reads);
            // A capture freezes its source: the image the pass names and
            // the last pass that wrote it before this one.
            plan.captures.push(pass.capture.map(|capture| {
                let (_, id, writer) = current
                    .iter()
                    .find(|(t, ..)| *t == capture.copy_from)
                    .expect("capture source exists");
                plan.images[id.0].last_consumer = index;
                Read {
                    image: *id,
                    kind: ReadKind::FrozenSnapshot,
                    combine: Combine::None,
                    writer: *writer,
                }
            }));
            // This pass writes its target — producing the image or
            // continuing it — so later reads name it as the last writer.
            current
                .iter_mut()
                .find(|(t, ..)| *t == pass.target)
                .expect("the pass's target was resolved above")
                .2 = Some(index);
        }
        plan.classify_ranges(frame);
        plan.partition(frame, formats, limits);
        plan.assign_backing(frame, formats);
        plan
    }

    fn resolve_read(
        &mut self,
        frame: &Frame,
        formats: Formats,
        range: &DrawRange,
        index: usize,
        current: &mut Vec<(Target, LogicalImageId, Option<usize>)>,
    ) -> Option<Read> {
        let target = source_target(range.source?)?;
        let (image, writer) =
            if let Some((_, id, writer)) = current.iter().find(|(t, ..)| *t == target) {
                (*id, *writer)
            } else {
                // Retained projected images can be sampled without a producer
                // in this frame. They enter already materialized.
                assert!(matches!(target, Target::Projected(_)));
                let id = LogicalImageId(self.images.len());
                self.images.push(LogicalImage {
                    backing: None,
                    color_range: ColorRange::HighDynamicRange,
                    target,
                    generation: 0,
                    region: [0; 4],
                    space: cherenkov::BlendSpace::Linear,
                    format: formats.of(frame, target),
                    producer: None,
                    last_consumer: index,
                    storage: Storage::Materialized(Materialization::Persistent),
                });
                current.push((target, id, None));
                (id, None)
            };
        self.images[image.0].last_consumer = index;
        Some(Read {
            image,
            kind: read_kind(frame, range),
            combine: combine(frame, range),
            writer,
        })
    }

    pub fn update_placement(
        &mut self,
        frame: &Frame,
        formats: Formats,
        limits: Result<Limits, Materialization>,
    ) {
        for (index, pass) in frame.passes.iter().enumerate() {
            let image = &mut self.images[self.targets[index].0];
            image.format = formats.of(frame, pass.target);
            image.region = pass.region;
            image.space = pass.space;
            image.storage = Storage::Materialized(initial(pass.target));
        }
        self.classify_ranges(frame);
        self.segments.clear();
        self.partition(frame, formats, limits);
        self.assign_backing(frame, formats);
    }

    /// Resolve a semantic target at this pass to its materialized image.
    pub fn scratch_slot(&self, pass: usize, target: Target) -> usize {
        let id = if self.images[self.targets[pass].0].target == target {
            self.targets[pass]
        } else if let Some(id) = self.captures[pass]
            .as_ref()
            .map(|read| read.image)
            .filter(|id| self.images[id.0].target == target)
        {
            id
        } else {
            self.reads[pass]
                .iter()
                .flatten()
                .find(|read| self.images[read.image.0].target == target)
                .expect("scratch source is a planned read")
                .image
        };
        self.images[id.0]
            .backing
            .expect("materialized scratch has backing")
    }

    fn assign_backing(&mut self, frame: &Frame, formats: Formats) {
        self.scratch.clear();
        for (index, image) in self.images.iter_mut().enumerate() {
            image.backing = None;
            if !matches!(image.target, Target::Scratch(_)) || image.storage == Storage::OnChip {
                continue;
            }
            let id = LogicalImageId(index);
            let native_output = self.segments.iter().any(
                |segment| matches!(segment, Segment::NativeEpoch(epoch) if epoch.output == id),
            );
            // Copy captures and pixel-processing scopes retain their existing
            // representation. Tile outputs must match their native attachments.
            //
            // Precision invariant (#3458) — a memory or performance
            // optimisation must not remove it: an image a non-`Normal`
            // blend composite reads keeps float storage. Such a blend
            // (plus-lighter, multiply, a destination-reading Porter-Duff
            // operator, …) combines the stored member values
            // arithmetically with the destination, so the 8-bit
            // quantisation of its input adds into a result stored at float
            // precision — about ten f16 steps off the oracle in
            // `blend-plus-lighter-solid-p3`. A cross-space `Normal`
            // composite keeps float storage too: its transfer-function
            // conversion amplifies the source's quantised alpha and colour
            // instead of preserving the error at the destination's output
            // precision. A same-space `Normal` composite's quantisation
            // stays within the precision of an 8-bit output of the same
            // content.
            let blended = self
                .reads
                .iter()
                .flatten()
                .flatten()
                .any(|read| read.image == id && read.combine.keeps_float());
            if formats.content
                && image.color_range != ColorRange::HighDynamicRange
                && image.space == cherenkov::BlendSpace::Linear
                && !native_output
                && !blended
                && !self.captures.iter().flatten().any(|read| read.image == id)
            {
                image.format = wgpu::TextureFormat::Rgba8UnormSrgb;
            }
            let producer = image.producer.expect("scratch has a producer");
            let slot = self
                .scratch
                .iter()
                .position(|slot| slot.format == image.format && slot.last_consumer < producer)
                .unwrap_or_else(|| {
                    self.scratch.push(ScratchSlot {
                        format: image.format,
                        size: (0, 0),
                        last_consumer: 0,
                    });
                    self.scratch.len() - 1
                });
            let backing = &mut self.scratch[slot];
            backing.size.0 = backing.size.0.max(image.region[2]);
            backing.size.1 = backing.size.1.max(image.region[3]);
            backing.last_consumer = image.last_consumer;
            image.backing = Some(slot);
        }
        for (index, (pass, id)) in frame.passes.iter().zip(&self.targets).enumerate() {
            if let Some(slot) = self.images[id.0].backing {
                let size = &mut self.scratch[slot].size;
                size.0 = size.0.max(pass.region[2]);
                size.1 = size.1.max(pass.region[3]);
                if let Some((out_w, out_h)) = frame.filter_output_size(index) {
                    size.0 = size.0.max(out_w);
                    size.1 = size.1.max(out_h);
                }
            }
        }
    }

    fn classify_ranges(&mut self, frame: &Frame) {
        for image in &mut self.images {
            image.color_range = if image.producer.is_some() {
                ColorRange::Standard
            } else {
                ColorRange::HighDynamicRange
            };
        }
        for (index, pass) in frame.passes.iter().enumerate() {
            let mut range = if requires_extended_range(frame, index) {
                ColorRange::HighDynamicRange
            } else {
                pass.color_range
            };
            for read in self.reads[index].iter().flatten() {
                range = range.max(self.images[read.image.0].color_range);
            }
            let image = &mut self.images[self.targets[index].0];
            image.color_range = image.color_range.max(range);
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "epoch admission, coalescing and portable fallback loop"
    )]
    fn partition(
        &mut self,
        frame: &Frame,
        formats: Formats,
        limits: Result<Limits, Materialization>,
    ) {
        let plan = self;
        plan.native.clear();
        plan.native.resize(frame.passes.len(), None);
        let limits = match limits {
            Ok(limits) => limits,
            Err(reason) => {
                for image in &mut plan.images {
                    image.storage = Storage::Materialized(reason);
                }
                if !frame.passes.is_empty() {
                    plan.segments.push(Segment::Portable(0..frame.passes.len()));
                }
                return;
            }
        };
        let mut index = 0;
        while index < frame.passes.len() {
            // An epoch's draws read slots earlier draws of the same pass
            // wrote, so an executor that orders accesses only between
            // passes can carry none of it.
            let attempt = if limits.ordering == Ordering::PerPass {
                Err(Materialization::Ordering)
            } else if limits.slots >= 2 {
                plan.epoch(frame, formats, index, limits)
            } else {
                Err(Materialization::SlotLimit)
            };
            match attempt {
                Ok(mut epoch) => {
                    for op in &epoch.ops {
                        let id = plan.targets[op.pass];
                        if id != epoch.output {
                            plan.images[id.0].storage = Storage::OnChip;
                        }
                    }
                    // An output the epoch itself produces is stored by this
                    // epoch and never visited as an interval of its own.
                    let output = &mut plan.images[epoch.output.0];
                    if output.producer.is_some_and(|p| epoch.passes.contains(&p)) {
                        output.storage =
                            Storage::Materialized(if matches!(output.target, Target::Scratch(_)) {
                                // Its consumers lie past the epoch's end.
                                Materialization::External
                            } else {
                                Materialization::Persistent
                            });
                    }
                    // Absorb eligible leading passes targeting `epoch.output`
                    // from the tail of the immediately preceding portable
                    // segment (#5428). This lets the epoch clear or populate
                    // slot zero directly instead of paying a full-surface DRAM
                    // store and reload across the pass boundary.
                    if let Some(Segment::Portable(range)) = plan.segments.last()
                        && range.end == epoch.passes.start
                    {
                        let mut lead_start = range.end;
                        while lead_start > range.start
                            && plan.admits_output_pass(frame, lead_start - 1, epoch.output, limits)
                        {
                            lead_start -= 1;
                        }
                        if lead_start < epoch.passes.start {
                            let mut combined_ops = Vec::with_capacity(
                                (epoch.passes.start - lead_start) + epoch.ops.len(),
                            );
                            for pass_idx in lead_start..epoch.passes.start {
                                combined_ops.push(plan.output_op(frame, pass_idx, epoch.output));
                            }
                            combined_ops.extend_from_slice(&epoch.ops);
                            let lead_schedule = if limits.ordering == Ordering::LocalReadByRegion {
                                plan.schedule_by_region(
                                    frame,
                                    formats,
                                    epoch.output,
                                    epoch.region,
                                    epoch.slots,
                                    &combined_ops,
                                )
                                .ok()
                            } else {
                                None
                            };
                            if limits.ordering != Ordering::LocalReadByRegion
                                || lead_schedule.is_some()
                            {
                                epoch.ops = combined_ops;
                                epoch.passes.start = lead_start;
                                if let Some(schedule) = lead_schedule {
                                    epoch.by_region = Some(schedule);
                                }
                                let Some(Segment::Portable(range)) = plan.segments.last_mut()
                                else {
                                    unreachable!("the segment just matched portable")
                                };
                                range.end = lead_start;
                                if range.start == range.end {
                                    plan.segments.pop();
                                }
                            }
                        }
                    }
                    // Adjacent intervals that store into the same logical
                    // image are one native pass: nothing between them
                    // touches that image — a gap would have opened a
                    // portable segment, and a clear would have started a
                    // new image — so its pixels need never leave the
                    // executor's slot zero between them. The interval's own
                    // slots are free again at its end (an image living past
                    // it is `External`), which is what lets the next one
                    // reuse them under the same attachment binding.
                    let can_coalesce = match plan.segments.last() {
                        Some(Segment::NativeEpoch(last)) => {
                            let stores_the_same_image = last.output == epoch.output;
                            let adjacent = last.passes.end == epoch.passes.start;
                            stores_the_same_image && adjacent
                        }
                        _ => false,
                    };
                    // Under `LocalReadByRegion`, coalescing re-schedules
                    // the combined ops so any WAR/RAW hazard across the
                    // seam gets its explicit by-region barrier and the
                    // combined barrier cost is checked before committing.
                    let combined_schedule = if can_coalesce
                        && limits.ordering == Ordering::LocalReadByRegion
                    {
                        let Some(Segment::NativeEpoch(last)) = plan.segments.last() else {
                            unreachable!("the segment just matched a native epoch")
                        };
                        let mut combined_ops = Vec::with_capacity(last.ops.len() + epoch.ops.len());
                        combined_ops.extend_from_slice(&last.ops);
                        combined_ops.extend_from_slice(&epoch.ops);
                        let combined_slots = last.slots.max(epoch.slots);
                        plan.schedule_by_region(
                            frame,
                            formats,
                            epoch.output,
                            last.region,
                            combined_slots,
                            &combined_ops,
                        )
                        .ok()
                    } else {
                        None
                    };
                    let coalesce = can_coalesce
                        && (limits.ordering != Ordering::LocalReadByRegion
                            || combined_schedule.is_some());
                    let passes = epoch.passes.clone();
                    index = passes.end;
                    if coalesce {
                        let Some(Segment::NativeEpoch(last)) = plan.segments.last_mut() else {
                            unreachable!("the segment just matched a native epoch")
                        };
                        debug_assert_eq!(
                            last.region, epoch.region,
                            "one logical image has one region"
                        );
                        last.passes.end = epoch.passes.end;
                        last.slots = last.slots.max(epoch.slots);
                        last.ops.extend(epoch.ops);
                        if let Some(schedule) = combined_schedule {
                            last.by_region = Some(schedule);
                        }
                    } else {
                        plan.segments.push(Segment::NativeEpoch(epoch));
                    }
                    let seg_index = plan.segments.len() - 1;
                    plan.native[passes].fill(Some(seg_index));

                    // Absorb eligible trailing passes targeting the same
                    // logical output image (#5428). When another epoch
                    // targeting the same output follows immediately after,
                    // coalescing on the next iteration fuses them into one
                    // render pass as well.
                    let (output_id, epoch_region, epoch_slots) = match plan.segments.last() {
                        Some(Segment::NativeEpoch(last)) => (last.output, last.region, last.slots),
                        _ => unreachable!("the segment just pushed or updated is a native epoch"),
                    };
                    let mut trail_end = index;
                    while trail_end < frame.passes.len()
                        && plan.admits_output_pass(frame, trail_end, output_id, limits)
                    {
                        trail_end += 1;
                    }
                    if trail_end > index {
                        let trail_ops: Vec<TileOp> = (index..trail_end)
                            .map(|pass_idx| plan.output_op(frame, pass_idx, output_id))
                            .collect();
                        let trail_schedule = if limits.ordering == Ordering::LocalReadByRegion {
                            let Some(Segment::NativeEpoch(last)) = plan.segments.last() else {
                                unreachable!("the segment is a native epoch")
                            };
                            let mut combined_ops =
                                Vec::with_capacity(last.ops.len() + trail_ops.len());
                            combined_ops.extend_from_slice(&last.ops);
                            combined_ops.extend_from_slice(&trail_ops);
                            plan.schedule_by_region(
                                frame,
                                formats,
                                output_id,
                                epoch_region,
                                epoch_slots,
                                &combined_ops,
                            )
                            .ok()
                        } else {
                            None
                        };
                        if limits.ordering != Ordering::LocalReadByRegion
                            || trail_schedule.is_some()
                        {
                            let Some(Segment::NativeEpoch(last)) = plan.segments.last_mut() else {
                                unreachable!("the segment is a native epoch")
                            };
                            last.passes.end = trail_end;
                            last.ops.extend(trail_ops);
                            if let Some(schedule) = trail_schedule {
                                last.by_region = Some(schedule);
                            }
                            plan.native[index..trail_end].fill(Some(seg_index));
                            index = trail_end;
                        }
                    }
                }
                Err(reason) => {
                    // The reason belongs to the attempt that opens the image;
                    // a pass continuing an earlier interval never revises it.
                    let image = &mut plan.images[plan.targets[index].0];
                    if image.producer == Some(index) {
                        image.storage = Storage::Materialized(reason);
                    }
                    if let Some(Segment::Portable(range)) = plan.segments.last_mut() {
                        range.end = index + 1;
                    } else {
                        plan.segments.push(Segment::Portable(index..index + 1));
                    }
                    index += 1;
                }
            }
        }
    }

    /// Whether `pass_idx` is an eligible pass writing the epoch's own logical
    /// `output` image that can be absorbed into slot zero of an adjacent
    /// [`TileEpoch`] without adding slots or sampling external intermediates
    /// (#5428).
    fn admits_output_pass(
        &self,
        frame: &Frame,
        pass_idx: usize,
        output: LogicalImageId,
        limits: Limits,
    ) -> bool {
        if self.targets[pass_idx] != output {
            return false;
        }
        if !self.reads[pass_idx].iter().all(Option::is_none) {
            return false;
        }
        let pass = &frame.passes[pass_idx];
        if dense_coverage_pass(pass) {
            return false;
        }
        self.admits(frame, pass_idx, &self.images[output.0], limits)
            .is_ok()
    }

    /// Builds the slot-zero [`TileOp`] for an absorbed output pass (#5428).
    fn output_op(&self, frame: &Frame, pass_idx: usize, output: LogicalImageId) -> TileOp {
        let pass = &frame.passes[pass_idx];
        let destination = &self.images[output.0];
        TileOp {
            pass: pass_idx,
            target: 0,
            sources: vec![None; pass.ranges.len()],
            begin: destination.producer == Some(pass_idx),
            clear_region: destination.region,
            backdrop: pass.backdrop_copy.map(|_| ReadKind::FrozenSnapshot),
        }
    }

    /// The interval an epoch rooted at `start` would cover: the image that
    /// pass produces, read until its last consumer, which stores the
    /// epoch's result. `Err` names why that interval does not exist.
    fn interval(&self, start: usize, limits: Limits) -> Result<usize, Materialization> {
        let first = &self.images[self.targets[start].0];
        if !matches!(first.target, Target::Scratch(_)) {
            return Err(Materialization::Persistent);
        }
        if first.producer != Some(start) {
            return Err(Materialization::NoInterval);
        }
        let end = first.last_consumer;
        if end == start {
            return Err(Materialization::NoInterval);
        }
        let output = self.targets[end];
        let destination = &self.images[output.0];
        if output == self.targets[start]
            || !matches!(destination.target, Target::Part(_) | Target::Scratch(_))
        {
            return Err(Materialization::OutputNotEligible);
        }
        if destination.format != limits.format {
            return Err(Materialization::Format);
        }
        Ok(end)
    }

    /// Whether pass `index` may run inside an epoch storing into
    /// `destination`, independently of the slots it would need: a
    /// filtered result, custom effect, retained image, external
    /// operation or snapshot with overlapping consumers cannot cross a
    /// tile epoch.
    fn admits(
        &self,
        frame: &Frame,
        index: usize,
        destination: &LogicalImage,
        limits: Limits,
    ) -> Result<(), Materialization> {
        let pass = &frame.passes[index];
        let image = &self.images[self.targets[index].0];
        if materialization_boundary(frame, index) {
            return Err(Materialization::UnsupportedOp);
        }
        if pass.capture.is_some() {
            return Err(Materialization::External);
        }
        if image.format != limits.format {
            return Err(Materialization::Format);
        }
        if image.space != pass.space {
            return Err(Materialization::BlendSpace);
        }
        if !contains(destination.region, image.region) {
            return Err(Materialization::Region);
        }
        if pass.ranges.iter().any(|range| {
            !matches!(
                range.pipeline,
                PipelineKind::SrcOver | PipelineKind::Replace
            ) || matches!(
                range.image,
                Some(ImageSource::Content(_) | ImageSource::Shader(_))
            )
        }) {
            return Err(Materialization::UnsupportedOp);
        }
        // A single canonical composite quad cannot observe its own earlier
        // fragments. Only that proof permits replacing a frozen snapshot
        // with the live destination; all other snapshots materialize.
        if pass.backdrop_copy.is_some()
            && (pass.ranges.len() != 1
                || pass.ranges[0].instances.len() != 1
                || self.reads[index][0]
                    .as_ref()
                    .is_none_or(|read| read.kind != ReadKind::CorrespondingPixel))
        {
            return Err(Materialization::FrozenSnapshot);
        }
        Ok(())
    }

    /// The epoch rooted at `start`, or why the image that pass produces is
    /// materialized instead.
    #[expect(
        clippy::too_many_lines,
        reason = "slot assignment, read validation and optional by-region scheduling"
    )]
    fn epoch(
        &self,
        frame: &Frame,
        formats: Formats,
        start: usize,
        limits: Limits,
    ) -> Result<TileEpoch, Materialization> {
        let end = self.interval(start, limits)?;
        let output = self.targets[end];
        let destination = &self.images[output.0];
        let mut assigned = vec![(output, 0u8)];
        let mut slots = 1;
        let mut ops = Vec::new();
        // Where each image this interval writes has to read transparent: a
        // slot it reuses still holds the previous occupant's pixels, which
        // a draw covers only inside its own region. Every region the
        // interval writes the image over counts, and so does the image's
        // own region, which `corresponds` proves bounds every read of it.
        let mut cleared: Vec<(LogicalImageId, [u32; 4])> = Vec::new();
        for index in start..=end {
            let id = self.targets[index];
            let region = frame.passes[index].region;
            match cleared.iter_mut().find(|(i, _)| *i == id) {
                Some((_, grown)) => *grown = cover(*grown, region),
                None => cleared.push((id, cover(self.images[id.0].region, region))),
            }
        }
        for index in start..=end {
            let pass = &frame.passes[index];
            let id = self.targets[index];
            let image = &self.images[id.0];
            self.admits(frame, index, destination, limits)?;
            let begin = image.producer == Some(index);
            let target = if let Some((_, slot)) = assigned.iter().find(|(i, _)| *i == id) {
                *slot
            } else {
                if !begin {
                    // Produced before this epoch opened: the interval that
                    // owns the image decides its storage, not this one.
                    return Err(Materialization::External);
                }
                if !matches!(image.target, Target::Scratch(_)) {
                    return Err(Materialization::OutputNotEligible);
                }
                if image.last_consumer > end {
                    return Err(Materialization::External);
                }
                if pass.clear != Some([0.0; 4]) {
                    return Err(Materialization::UnsupportedOp);
                }
                let slot = (1..limits.slots)
                    .find(|slot| {
                        assigned
                            .iter()
                            .all(|(i, s)| s != slot || self.images[i.0].last_consumer < index)
                    })
                    .ok_or(Materialization::SlotLimit)?;
                slots = slots.max(slot + 1);
                assigned.push((id, slot));
                slot
            };
            let mut sources = Vec::with_capacity(pass.ranges.len());
            for (read, range) in self.reads[index].iter().zip(&pass.ranges) {
                let slot = match read {
                    None => None,
                    Some(read) => match read.kind {
                        ReadKind::CorrespondingPixel => {
                            // Attachment fetch and texture fetch must identify
                            // the same pixel, the source's virtual extent
                            // included; a source outside the epoch has no slot.
                            let (_, slot) = assigned
                                .iter()
                                .find(|(i, _)| *i == read.image)
                                .ok_or(Materialization::External)?;
                            if !corresponds(frame, range, self.images[read.image.0].region) {
                                return Err(Materialization::NeighborhoodRead);
                            }
                            Some(*slot)
                        }
                        ReadKind::Neighborhood => return Err(Materialization::NeighborhoodRead),
                        ReadKind::FrozenSnapshot => return Err(Materialization::FrozenSnapshot),
                        ReadKind::Opaque => return Err(Materialization::UnsupportedOp),
                    },
                };
                sources.push(slot);
            }
            ops.push(TileOp {
                pass: index,
                target,
                sources,
                begin,
                clear_region: cleared
                    .iter()
                    .find(|(i, _)| *i == id)
                    .expect("every written image was covered")
                    .1,
                backdrop: pass.backdrop_copy.map(|_| ReadKind::FrozenSnapshot),
            });
        }
        let by_region = if limits.ordering == Ordering::LocalReadByRegion {
            Some(self.schedule_by_region(
                frame,
                formats,
                output,
                destination.region,
                slots,
                &ops,
            )?)
        } else {
            None
        };
        Ok(TileEpoch {
            passes: start..end + 1,
            output,
            region: destination.region,
            slots,
            ops,
            by_region,
        })
    }

    /// Batches `ops` into dependency-free runs separated by by-region
    /// barriers for [`Ordering::LocalReadByRegion`], splits any
    /// self-overlapping draw that reads its own target slot, and rejects
    /// epochs whose barrier cost exceeds the intermediate traffic and
    /// pass-switch overhead they save (#2570).
    #[expect(
        clippy::too_many_lines,
        reason = "one sequential hazard tracker and admission cost check"
    )]
    fn schedule_by_region(
        &self,
        frame: &Frame,
        formats: Formats,
        output: LogicalImageId,
        epoch_region: [u32; 4],
        slots: u8,
        ops: &[TileOp],
    ) -> Result<ByRegionSchedule, Materialization> {
        let slot_count = usize::from(slots);
        let mut written = vec![RegionSet::EMPTY; slot_count];
        let mut read = vec![RegionSet::EMPTY; slot_count];
        let mut used = vec![false; slot_count];
        let epoch_box = region_to_box(epoch_region);

        // `vkCmdBeginRendering`'s `loadOp = CLEAR` executes in
        // `COLOR_ATTACHMENT_OUTPUT` inside the rendering scope: every
        // transient slot opens with `CLEAR`, and slot zero does when the
        // first output op clears it. Tracking those initial writes ensures
        // even a direct input-attachment read of a freshly cleared slot
        // receives a RAW barrier.
        if let Some(first_output) = ops.iter().find(|op| op.target == 0)
            && frame.passes[first_output.pass].clear.is_some()
        {
            written[0].insert(epoch_box);
        }
        for slot in written.iter_mut().skip(1) {
            slot.insert(epoch_box);
        }

        let mut steps = Vec::new();
        let mut barriers = 0u32;
        let mut raw_barriers = 0u32;
        let mut war_barriers = 0u32;

        let record_barrier = |barrier: ByRegionBarrier,
                              written: &mut [RegionSet],
                              read: &mut [RegionSet],
                              barriers: &mut u32,
                              raw_barriers: &mut u32,
                              war_barriers: &mut u32| {
            if barrier.any() {
                *barriers += 1;
            }
            if barrier.raw {
                *raw_barriers += 1;
                for region in written.iter_mut() {
                    region.clear();
                }
            }
            if barrier.war {
                *war_barriers += 1;
                for region in read.iter_mut() {
                    region.clear();
                }
            }
        };

        for (op_idx, op) in ops.iter().enumerate() {
            let target = usize::from(op.target);
            if op.begin && used[target] {
                let clear_box = region_to_box(op.clear_region);
                let barrier = ByRegionBarrier {
                    raw: false,
                    war: read[target].overlaps_box(clear_box),
                };
                record_barrier(
                    barrier,
                    &mut written,
                    &mut read,
                    &mut barriers,
                    &mut raw_barriers,
                    &mut war_barriers,
                );
                steps.push(TileStep {
                    barrier,
                    op: op_idx,
                    kind: TileStepKind::Clear,
                });
                written[target].insert(clear_box);
            }
            used[target] = true;

            let pass = &frame.passes[op.pass];
            for (range_idx, (range, source)) in pass.ranges.iter().zip(&op.sources).enumerate() {
                let reads_target = *source == Some(op.target)
                    || op.backdrop.is_some()
                    || frame.instances
                        [range.instances.start as usize..range.instances.end as usize]
                        .iter()
                        .any(|inst| {
                            inst.meta[1] == PAINT_TEXTURE
                                && (composite_blend_code(inst.meta[3]) != 0
                                    || ((inst.meta[3] >> 24) & FLAG_BLEND_SRC) != 0)
                        });
                let src_slot = source.map(usize::from);

                if !reads_target {
                    // Fixed-function writes/blends to `target` are strictly
                    // rasterization-ordered by Vulkan, and reading a distinct
                    // `src_slot` is read-only, so instances within this draw
                    // never conflict with each other.
                    let mut draw_regions = RegionSet::EMPTY;
                    for inst in &frame.instances
                        [range.instances.start as usize..range.instances.end as usize]
                    {
                        if let Some(rect) = pixel_footprint(inst, pass.region) {
                            draw_regions.insert(rect);
                        }
                    }
                    let barrier = ByRegionBarrier {
                        raw: src_slot.is_some_and(|src| written[src].overlaps_set(&draw_regions)),
                        war: read[target].overlaps_set(&draw_regions),
                    };
                    record_barrier(
                        barrier,
                        &mut written,
                        &mut read,
                        &mut barriers,
                        &mut raw_barriers,
                        &mut war_barriers,
                    );
                    steps.push(TileStep {
                        barrier,
                        op: op_idx,
                        kind: TileStepKind::Draw {
                            range: range_idx,
                            instances: range.instances.clone(),
                        },
                    });
                    written[target].union_from(&draw_regions);
                    if let Some(src) = src_slot {
                        read[src].union_from(&draw_regions);
                    }
                    continue;
                }

                // This draw both reads `target` via input attachment and
                // writes `target`. Without rasterization-order attachment
                // access, two overlapping instances in the same draw are
                // unordered; split greedily in painter order whenever an
                // instance's conservative footprint overlaps the current
                // sub-draw's footprints.
                let mut batch_start = range.instances.start;
                let mut batch_regions = RegionSet::EMPTY;
                let flush = |batch: Range<u32>,
                             batch_regions: &RegionSet,
                             written: &mut [RegionSet],
                             read: &mut [RegionSet],
                             steps: &mut Vec<TileStep>,
                             barriers: &mut u32,
                             raw_barriers: &mut u32,
                             war_barriers: &mut u32| {
                    let barrier = ByRegionBarrier {
                        raw: written[target].overlaps_set(batch_regions)
                            || src_slot.is_some_and(|src| written[src].overlaps_set(batch_regions)),
                        war: read[target].overlaps_set(batch_regions),
                    };
                    record_barrier(barrier, written, read, barriers, raw_barriers, war_barriers);
                    steps.push(TileStep {
                        barrier,
                        op: op_idx,
                        kind: TileStepKind::Draw {
                            range: range_idx,
                            instances: batch,
                        },
                    });
                    written[target].union_from(batch_regions);
                    read[target].union_from(batch_regions);
                    if let Some(src) = src_slot {
                        read[src].union_from(batch_regions);
                    }
                };

                for inst_idx in range.instances.clone() {
                    let rect = pixel_footprint(&frame.instances[inst_idx as usize], pass.region);
                    if let Some(rect) = rect {
                        if inst_idx > batch_start && batch_regions.overlaps_box(rect) {
                            flush(
                                batch_start..inst_idx,
                                &batch_regions,
                                &mut written,
                                &mut read,
                                &mut steps,
                                &mut barriers,
                                &mut raw_barriers,
                                &mut war_barriers,
                            );
                            batch_start = inst_idx;
                            batch_regions.clear();
                        }
                        batch_regions.insert(rect);
                    }
                }
                if batch_start < range.instances.end {
                    flush(
                        batch_start..range.instances.end,
                        &batch_regions,
                        &mut written,
                        &mut read,
                        &mut steps,
                        &mut barriers,
                        &mut raw_barriers,
                        &mut war_barriers,
                    );
                }
            }
        }

        if self.by_region_cost_exceeds_savings(formats, output, ops, raw_barriers, war_barriers) {
            return Err(Materialization::BarrierCost);
        }

        Ok(ByRegionSchedule {
            steps,
            barriers,
            raw_barriers,
            war_barriers,
        })
    }

    /// Admission cost model (#2570): compares the epoch's in-pass by-region
    /// barriers against the DRAM traffic and off-chip render-pass switches
    /// the portable path would pay for its on-chip intermediates.
    fn by_region_cost_exceeds_savings(
        &self,
        formats: Formats,
        output: LogicalImageId,
        ops: &[TileOp],
        raw_barriers: u32,
        war_barriers: u32,
    ) -> bool {
        let mut on_chip_images: Vec<LogicalImageId> = Vec::new();
        for op in ops {
            let id = self.targets[op.pass];
            if id != output && !on_chip_images.contains(&id) {
                on_chip_images.push(id);
            }
        }
        let mut saved_bytes = 0u64;
        for &id in &on_chip_images {
            let image = &self.images[id.0];
            let blended = self
                .reads
                .iter()
                .flatten()
                .flatten()
                .any(|r| r.image == id && r.combine.keeps_float());
            let portable_format = if formats.content
                && image.color_range != ColorRange::HighDynamicRange
                && image.space == cherenkov::BlendSpace::Linear
                && !blended
                && !self.captures.iter().flatten().any(|r| r.image == id)
            {
                wgpu::TextureFormat::Rgba8UnormSrgb
            } else {
                image.format
            };
            let image_bytes = u64::from(image.region[2])
                * u64::from(image.region[3])
                * super::super::texel_bytes(portable_format);
            // One DRAM store when produced, plus one DRAM read per consumer
            // range inside the epoch.
            let reads_in_epoch = ops
                .iter()
                .map(|op| {
                    self.reads[op.pass]
                        .iter()
                        .flatten()
                        .filter(|r| r.image == id)
                        .count() as u64
                })
                .sum::<u64>();
            saved_bytes = saved_bytes
                .saturating_add(image_bytes.saturating_mul(1 + reads_in_epoch))
                .saturating_add(PASS_SWITCH_EQUIV_BYTES);
        }
        // Absorbed plain output passes (#5428) eliminate one full-output DRAM
        // store and one DRAM reload (`loadOp = LOAD`) plus one render-pass
        // boundary each.
        let absorbed_output_passes = ops
            .iter()
            .filter(|op| op.target == 0 && op.sources.iter().all(Option::is_none))
            .count() as u64;
        if absorbed_output_passes > 0 {
            let output_image = &self.images[output.0];
            let output_bytes = u64::from(output_image.region[2])
                * u64::from(output_image.region[3])
                * super::super::texel_bytes(output_image.format);
            saved_bytes = saved_bytes.saturating_add(
                absorbed_output_passes.saturating_mul(
                    output_bytes
                        .saturating_mul(2)
                        .saturating_add(PASS_SWITCH_EQUIV_BYTES),
                ),
            );
        }
        let barrier_cost = u64::from(raw_barriers)
            .saturating_mul(RAW_BARRIER_EQUIV_BYTES)
            .saturating_add(u64::from(war_barriers).saturating_mul(WAR_BARRIER_EQUIV_BYTES));
        barrier_cost > saved_bytes
    }

    /// Whether a dependency graph exists for this frame — logical
    /// images, reads and capture reads — built natively or portably.
    /// Only a planned frame has logical images to report on (issue
    /// #2547's attribution), and only a graph lets damage propagation
    /// walk image dependencies (#2558).
    pub const fn is_planned(&self) -> bool {
        self.planned
    }

    /// Why the image `pass` writes reaches device memory; `None` when an
    /// epoch keeps it on chip. The pass needs a backed scratch attachment
    /// exactly when this is `Some`.
    #[cfg(any(test, target_arch = "wasm32"))]
    pub fn materialization(&self, pass: usize) -> Option<Materialization> {
        if !self.planned {
            return Some(Materialization::NoExecutor);
        }
        match self.images[self.targets[pass].0].storage {
            Storage::OnChip => None,
            Storage::Materialized(reason) => Some(reason),
        }
    }

    /// The frame's tile epochs, in pass order.
    pub fn epochs(&self) -> impl Iterator<Item = &TileEpoch> {
        self.segments.iter().filter_map(|segment| match segment {
            Segment::Portable(_) => None,
            Segment::NativeEpoch(epoch) => Some(epoch),
        })
    }

    /// The segment index of the epoch covering `pass`, if one does. An
    /// unplanned frame has no entry for any pass.
    fn native_segment(&self, pass: usize) -> Option<usize> {
        self.native.get(pass).copied().flatten()
    }

    pub fn epoch_at(&self, pass: usize) -> Option<&TileEpoch> {
        self.native_segment(pass)
            .and_then(|index| match &self.segments[index] {
                Segment::NativeEpoch(epoch) if epoch.passes.start == pass => Some(epoch),
                _ => None,
            })
    }

    pub fn contains_native_pass(&self, pass: usize) -> bool {
        self.native_segment(pass).is_some()
    }

    pub fn attachment_origin(&self, pass: usize) -> Option<[u32; 2]> {
        self.native_segment(pass).map(|index| {
            let Segment::NativeEpoch(epoch) = &self.segments[index] else {
                unreachable!("native pass index names its epoch")
            };
            [epoch.region[0], epoch.region[1]]
        })
    }
}

pub fn read_kind(frame: &Frame, range: &DrawRange) -> ReadKind {
    if range.source.is_none()
        || matches!(
            range.pipeline,
            PipelineKind::Effect { .. } | PipelineKind::ContentEffect { .. }
        )
    {
        ReadKind::Opaque
    } else if frame.instances[range.instances.start as usize..range.instances.end as usize]
        .iter()
        .all(|instance| instance.meta[1] == PAINT_TEXTURE)
    {
        ReadKind::CorrespondingPixel
    } else {
        ReadKind::Neighborhood
    }
}

/// How `range` combines the image it samples with its destination: the
/// blend mode and space its composite (`PAINT_TEXTURE` / `PAINT_PROJECTIVE`)
/// instances carry. A range without a source combines nothing.
pub fn combine(frame: &Frame, range: &DrawRange) -> Combine {
    if range.source.is_none() {
        return Combine::None;
    }
    let mut cross_space = false;
    for instance in &frame.instances[range.instances.start as usize..range.instances.end as usize] {
        if !matches!(instance.meta[1], PAINT_TEXTURE | PAINT_PROJECTIVE) {
            continue;
        }
        if composite_blend_code(instance.meta[3]) != 0 {
            return Combine::Blend;
        }
        cross_space |= instance.meta[3] & (FLAG_BLEND_SRC << 24) != 0;
    }
    if cross_space {
        Combine::SourceOverCrossSpace
    } else {
        Combine::SourceOver
    }
}

/// The storage reason an image carries before the partition decides it:
/// a non-scratch target is persistent by construction, and a scratch has
/// no proven interval until an epoch attempt names one.
const fn initial(target: Target) -> Materialization {
    if matches!(target, Target::Scratch(_)) {
        Materialization::NoInterval
    } else {
        Materialization::Persistent
    }
}

pub(super) fn requires_extended_range(frame: &Frame, index: usize) -> bool {
    let pass = &frame.passes[index];
    // GPU coverage changes where geometry is evaluated, not the paint's range.
    frame.filters.iter().any(|(pass, _)| *pass == index)
        || frame.shadows.iter().any(|(pass, _)| *pass == index)
        || frame.mips.iter().any(|(pass, _)| *pass == index)
        || pass.capture.is_some()
        || pass.space != cherenkov::BlendSpace::Linear
        || pass.ranges.iter().any(|draw| {
            draw.pipeline != PipelineKind::SrcOver
                || matches!(
                    draw.image,
                    Some(ImageSource::Content(_) | ImageSource::Shader(_))
                )
        })
}

/// Maximum instance count for absorbing a plain `coverage_order`-eligible
/// surface pass into an adjacent tile epoch (#5428). Dense opaque surface
/// passes keep their early-Z coverage-order depth pass; empty clears and light
/// background/chrome passes fuse into slot zero to avoid a full-surface DRAM
/// store and reload.
const DENSE_COVERAGE_INSTANCE_THRESHOLD: usize = 64;

/// Whether `pass` is a dense opaque `coverage_order` pass whose early-Z depth
/// prepass should stay outside tile epochs (#5428).
pub(super) fn dense_coverage_pass(pass: &super::super::lower::Pass) -> bool {
    if !super::super::coverage_order(pass) {
        return false;
    }
    if pass.has_analytic_path || pass.tier_ranges.iter().any(|range| !range.is_empty()) {
        return true;
    }
    let instances: usize = pass.ranges.iter().map(|range| range.instances.len()).sum();
    instances > DENSE_COVERAGE_INSTANCE_THRESHOLD
}

pub fn materialization_boundary(frame: &Frame, index: usize) -> bool {
    frame.passes[index]
        .ranges
        .iter()
        .any(|range| range.gpu.is_some())
        || frame.filters.iter().any(|(i, _)| *i == index)
        || frame.shadows.iter().any(|(i, _)| *i == index)
        || frame.mips.iter().any(|(i, _)| *i == index)
}

/// The smallest region containing both.
fn cover(a: [u32; 4], b: [u32; 4]) -> [u32; 4] {
    let x = a[0].min(b[0]);
    let y = a[1].min(b[1]);
    [
        x,
        y,
        (a[0] + a[2]).max(b[0] + b[2]) - x,
        (a[1] + a[3]).max(b[1] + b[3]) - y,
    ]
}

const fn contains(outer: [u32; 4], inner: [u32; 4]) -> bool {
    let [outer_x, outer_y, outer_width, outer_height] = outer;
    let [inner_x, inner_y, inner_width, inner_height] = inner;
    inner_x >= outer_x
        && inner_y >= outer_y
        && inner_x + inner_width <= outer_x + outer_width
        && inner_y + inner_height <= outer_y + outer_height
}

#[expect(
    clippy::cast_precision_loss,
    reason = "device pixel coordinates fit f32"
)]
pub(super) fn corresponds(frame: &Frame, range: &DrawRange, region: [u32; 4]) -> bool {
    let [x, y, width, height] = region.map(|v| v as f32);
    frame.instances[range.instances.start as usize..range.instances.end as usize]
        .iter()
        .all(|instance| {
            let grad_xy = if crate::render::instance::has_grad_stop(instance.meta[1]) {
                frame
                    .stops
                    .get(instance.grad_stop() as usize)
                    .map_or([0.0, 0.0], |s| [s.color[0], s.color[1]])
            } else {
                [0.0, 0.0]
            };
            grad_xy[0].to_bits() == x.to_bits()
                && grad_xy[1].to_bits() == y.to_bits()
                && instance.bounds[0] >= x
                && instance.bounds[1] >= y
                && instance.bounds[2] <= x + width
                && instance.bounds[3] <= y + height
        })
}

const fn source_target(source: Source) -> Option<Target> {
    match source {
        Source::Scratch(i) => Some(Target::Scratch(i)),
        Source::Backdrop { group, region } => Some(Target::Backdrop { group, region }),
        Source::Projected(key) => Some(Target::Projected(key)),
        Source::Producer(_) => None,
    }
}

/// By-region barrier cost equivalents in DRAM bytes on mobile tile GPUs
/// (Adreno 740/750, Mali-G715, ~30–50 GB/s effective LPDDR5X, #2570):
/// - `RAW_BARRIER_EQUIV_BYTES`: tile-local `COLOR_ATTACHMENT_OUTPUT` → `FRAGMENT_SHADER`
///   drain across active tiles (~0.1–0.2 µs ≈ 4 KiB).
/// - `WAR_BARRIER_EQUIV_BYTES`: execution-only `FRAGMENT_SHADER` → `COLOR_ATTACHMENT_OUTPUT`
///   drain with no cache flush/invalidate (~half a RAW barrier ≈ 2 KiB).
/// - `PASS_SWITCH_EQUIV_BYTES`: off-chip render-pass binning/setup avoided per
///   eliminated intermediate pass (≥ 4 KiB).
const RAW_BARRIER_EQUIV_BYTES: u64 = 4096;
const WAR_BARRIER_EQUIV_BYTES: u64 = 2048;
const PASS_SWITCH_EQUIV_BYTES: u64 = 4096;

/// Converts `[x, y, w, h]` to a half-open `[x0, y0, x1, y1]` pixel box.
const fn region_to_box(region: [u32; 4]) -> [u32; 4] {
    [
        region[0],
        region[1],
        region[0].saturating_add(region[2]),
        region[1].saturating_add(region[3]),
    ]
}

/// Whether two half-open `[x0, y0, x1, y1]` integer pixel boxes overlap.
const fn box_overlaps(a: [u32; 4], b: [u32; 4]) -> bool {
    a[0] < a[2]
        && a[1] < a[3]
        && b[0] < b[2]
        && b[1] < b[3]
        && a[0] < b[2]
        && a[2] > b[0]
        && a[1] < b[3]
        && a[3] > b[1]
}

/// Conservative integer pixel box `[x0, y0, x1, y1]` covering every fragment
/// an instance can read or write, including a 1-pixel analytic AA guard band
/// for local-space shapes (`meta[0] < KIND_GLYPH`), clamped to `pass_region`.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "device pixel coordinates fit u32/f32 and are clamped to non-negative pass_region bounds"
)]
fn pixel_footprint(
    inst: &super::super::instance::Instance,
    pass_region: [u32; 4],
) -> Option<[u32; 4]> {
    let [rx, ry, rw, rh] = pass_region;
    if rw == 0 || rh == 0 {
        return None;
    }
    let pass_box = region_to_box(pass_region);
    let [x0, y0, x1, y1] = device_bbox(inst);
    if !x0.is_finite() || !y0.is_finite() || !x1.is_finite() || !y1.is_finite() {
        return Some(pass_box);
    }
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    // Analytic AA shapes (`FILL`, `STROKE_*`, `SHADOW`) add a 1 px conservative
    // halo around their transformed quad; device-space pixel quads (`GLYPH`,
    // `SPAN`, `REGION`) already carry exact rasterized pixel bounds, and
    // `floor`/`ceil` keeps a ≥0.5 px guard around pixel centres while keeping
    // integer-adjacent spans disjoint.
    let pad = if inst.meta[0] < KIND_GLYPH { 1.0 } else { 0.0 };
    let min_x = (x0.floor() - pad).max(rx as f32);
    let min_y = (y0.floor() - pad).max(ry as f32);
    let max_x = (x1.ceil() + pad).min(pass_box[2] as f32);
    let max_y = (y1.ceil() + pad).min(pass_box[3] as f32);
    if max_x <= min_x || max_y <= min_y {
        return None;
    }
    Some([min_x as u32, min_y as u32, max_x as u32, max_y as u32])
}

/// Inline set of up to 16 half-open `[x0, y0, x1, y1]` pixel boxes on one
/// attachment slot, collapsing to its bounding box only beyond 16 entries.
#[derive(Clone, Copy, Debug)]
struct RegionSet {
    rects: [[u32; 4]; 16],
    len: u8,
}

impl RegionSet {
    const EMPTY: Self = Self {
        rects: [[0; 4]; 16],
        len: 0,
    };

    const fn clear(&mut self) {
        self.len = 0;
    }

    fn slice(&self) -> &[[u32; 4]] {
        &self.rects[..usize::from(self.len)]
    }

    fn insert(&mut self, rect: [u32; 4]) {
        if rect[0] >= rect[2] || rect[1] >= rect[3] {
            return;
        }
        let len = usize::from(self.len);
        // Drop redundant boxes already covered by an existing entry.
        if self.rects[..len]
            .iter()
            .any(|r| r[0] <= rect[0] && r[1] <= rect[1] && r[2] >= rect[2] && r[3] >= rect[3])
        {
            return;
        }
        if len < self.rects.len() {
            self.rects[len] = rect;
            self.len += 1;
        } else {
            let mut merged = rect;
            for r in &self.rects[..len] {
                merged[0] = merged[0].min(r[0]);
                merged[1] = merged[1].min(r[1]);
                merged[2] = merged[2].max(r[2]);
                merged[3] = merged[3].max(r[3]);
            }
            self.rects[0] = merged;
            self.len = 1;
        }
    }

    fn union_from(&mut self, other: &Self) {
        for &rect in other.slice() {
            self.insert(rect);
        }
    }

    fn overlaps_box(&self, rect: [u32; 4]) -> bool {
        self.slice().iter().any(|&r| box_overlaps(r, rect))
    }

    fn overlaps_set(&self, other: &Self) -> bool {
        self.slice()
            .iter()
            .any(|&a| other.slice().iter().any(|&b| box_overlaps(a, b)))
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
