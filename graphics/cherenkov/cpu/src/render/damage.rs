//! Retained output validity, committed only after successful rasterization.

use std::ops::Range;

use cherenkov::{LayerId, damage::Region};
use rustc_hash::FxHashMap;

use super::{
    bins,
    lower::{CaptureItem, Item},
    raster::BAND_H,
};

struct Dependency {
    input: Range<usize>,
    output: (usize, usize),
}

impl Dependency {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "capture grid rows are converted outward and clamped to surface rows"
    )]
    fn capture(item: &CaptureItem, h: usize) -> Self {
        let scale = f64::from(item.scale.get());
        let start = (f64::from(item.region.y0) / scale)
            .floor()
            .clamp(0.0, h as f64) as usize;
        let end = (f64::from(item.region.y1) / scale)
            .ceil()
            .clamp(0.0, h as f64) as usize;
        Self {
            input: start / BAND_H..end.div_ceil(BAND_H),
            output: (
                (item.union.y0.max(0) as usize).min(h),
                (item.union.y1.max(0) as usize).min(h),
            ),
        }
    }
}

pub struct Layer {
    pub id: LayerId,
    pub properties: u64,
    pub commands: Option<usize>,
    /// None means the command layout or a scope changed.
    pub changed_rows: Option<Range<usize>>,
    pub items: Range<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Footprint {
    properties: u64,
    commands: Option<usize>,
    rows: (usize, usize),
    generation: u64,
}

/// Per-band horizontal `[x0, x1)` dirty extent retained across `Output::F16`
/// frames sharing the same linear clear colour.
///
/// Outside `ranges[b]`, every pixel in band `b` of the retained `f16` surface
/// is guaranteed to hold `bg`, so the next frame only needs to clear the union
/// of `ranges[b]` and the new frame's active horizontal span.
#[derive(Default)]
pub struct BandDirtyX {
    /// Linear `f16` bit pattern of the clear colour stored in clean margins,
    /// or `None` when the retained `f16` surface must be cleared full-width.
    pub bg: Option<[u16; 4]>,
    /// Conservative `(x0, x1, row_mask)` active horizontal pixel extent and
    /// 16-bit band-local dirty row bitmask written per band on the last
    /// committed frame (`x0 >= x1` or `row_mask == 0` means the band is clean).
    pub ranges: Vec<(u16, u16, u16)>,
}

impl BandDirtyX {
    pub const fn invalidate(&mut self) {
        self.bg = None;
    }

    pub const fn heap_bytes(&self) -> u64 {
        (self.ranges.capacity() * size_of::<(u16, u16, u16)>()) as u64
    }
}

pub struct Damage {
    pub layers: Vec<Layer>,
    pub command_rows: Vec<(usize, usize)>,
    previous: FxHashMap<LayerId, Footprint>,
    generation: u64,
    stack: Vec<(Range<usize>, (usize, usize))>,
    bands: Region,
    filter_aprons: Vec<usize>,
    captures: Vec<Dependency>,
    /// The clear colour, the surface's storage space and the image
    /// replacement count the retained output was rendered with: any
    /// change repaints the whole surface.
    baseline: Option<([u32; 4], cherenkov::BlendSpace, u64)>,
    pending: ([u32; 4], cherenkov::BlendSpace, u64),
    /// Retained horizontal clean-margin bounds per band for `Output::F16`.
    pub band_dirty_x: BandDirtyX,
}

impl Default for Damage {
    fn default() -> Self {
        Self {
            layers: Vec::new(),
            command_rows: Vec::new(),
            previous: FxHashMap::default(),
            generation: 0,
            stack: Vec::new(),
            bands: Region::new((1, 0)),
            filter_aprons: Vec::new(),
            captures: Vec::new(),
            baseline: None,
            pending: ([0; 4], cherenkov::BlendSpace::Linear, 0),
            band_dirty_x: BandDirtyX::default(),
        }
    }
}

impl Damage {
    pub const fn forget(&mut self) {
        self.baseline = None;
        self.band_dirty_x.invalidate();
    }

    pub fn heap_bytes(&self) -> u64 {
        (self.layers.capacity() * size_of::<Layer>()
            + self.command_rows.capacity() * size_of::<(usize, usize)>()
            + self.previous.capacity() * size_of::<(LayerId, Footprint)>()
            + self.stack.capacity() * size_of::<(Range<usize>, (usize, usize))>()) as u64
            + self.bands.heap_bytes().0
            + (self.filter_aprons.capacity() * size_of::<usize>()) as u64
            + (self.captures.capacity() * size_of::<Dependency>()) as u64
            + self.band_dirty_x.heap_bytes()
    }

    pub fn prepare(
        &mut self,
        items: &[Item],
        h: usize,
        (clear, storage): ([f32; 4], cherenkov::BlendSpace),
        images: u64,
        animated: bool,
        has_scopes: bool,
    ) {
        self.pending = (clear.map(f32::to_bits), storage, images);
        // Footprints update in place. Until rasterization commits, neither
        // this metadata nor a partially written output is a valid baseline.
        let full = self.baseline.take() != Some(self.pending) || animated;
        let extent = (
            1,
            u32::try_from(h.div_ceil(BAND_H)).expect("surface band count fits u32"),
        );
        if self.bands.extent() != extent {
            self.bands = Region::new(extent);
        }
        self.bands.clear();
        if full {
            self.bands.mark_full();
        }
        self.generation += 1;
        self.stack.clear();
        let apron = if has_scopes {
            self.dependencies(items, h)
        } else {
            self.filter_aprons.clear();
            self.captures.clear();
            0
        };
        // Layers arrive in postorder. Consume child aggregates and only scan
        // the gaps between them: every item is visited once, regardless of
        // the tree's depth.
        for layer in &self.layers {
            let mut rows = (h, 0);
            let mut end = layer.items.end;
            while self
                .stack
                .last()
                .is_some_and(|(range, _)| range.start >= layer.items.start)
            {
                let (child, child_rows) = self.stack.pop().expect("child aggregate");
                extend_items(&mut rows, &items[child.end..end], h);
                union(&mut rows, child_rows);
                end = child.start;
            }
            extend_items(&mut rows, &items[layer.items.start..end], h);
            self.stack.push((layer.items.clone(), rows));
            let now = Footprint {
                properties: layer.properties,
                commands: layer.commands,
                rows,
                generation: self.generation,
            };
            let old = self.previous.insert(layer.id, now);
            if !full {
                let whole = old.is_none_or(|old| {
                    old.properties != now.properties || old.commands != now.commands
                }) || layer.changed_rows.is_none();
                if whole {
                    mark(&mut self.bands, now.rows, apron, h);
                    if let Some(old) = old {
                        mark(&mut self.bands, old.rows, apron, h);
                    }
                } else if let Some(rows) = &layer.changed_rows {
                    for &rows in &self.command_rows[rows.clone()] {
                        mark(&mut self.bands, rows, apron, h);
                    }
                }
            }
        }
        self.previous.retain(|_, old| {
            let retained = old.generation == self.generation;
            if !retained && !full {
                mark(&mut self.bands, old.rows, apron, h);
            }
            retained
        });
        if !full {
            // A capture can read an earlier capture's output. Propagate to
            // a fixed point; each iteration only adds selected bands.
            loop {
                let mut changed = false;
                for capture in &self.captures {
                    if self.bands().rectangles().iter().any(|rect| {
                        (rect.y0() as usize) < capture.input.end
                            && capture.input.start < rect.y1() as usize
                    }) {
                        changed |= mark(&mut self.bands, capture.output, apron, h);
                    }
                }
                if !changed {
                    break;
                }
            }
        }
    }

    fn dependencies(&mut self, items: &[Item], h: usize) -> usize {
        self.filter_aprons.clear();
        self.captures.clear();
        let (mut active, mut maximum) = (0, 0);
        for item in items {
            match item {
                Item::PushFilter { apron, .. } => {
                    self.filter_aprons.push(*apron);
                    active += apron;
                    maximum = maximum.max(active);
                }
                #[cfg(feature = "shaders")]
                Item::PushContentEffect { apron, .. } => {
                    self.filter_aprons.push(*apron);
                    active += apron;
                    maximum = maximum.max(active);
                }
                Item::PopFilter { .. } => {
                    active -= self.filter_aprons.pop().expect("paired filter scope");
                }
                #[cfg(feature = "shaders")]
                Item::PopContentEffect { .. } => {
                    active -= self
                        .filter_aprons
                        .pop()
                        .expect("paired content-effect scope");
                }
                Item::Capture(capture) => self.captures.push(Dependency::capture(capture, h)),
                _ => {}
            }
        }
        maximum.min(h)
    }

    /// Pixels in the selected full-width bands, clipping the final band.
    pub fn pixels(&self, (width, height): (u32, u32)) -> u64 {
        let height = u64::from(height);
        let rows: u64 = self
            .bands
            .rectangles()
            .iter()
            .map(|rect| {
                let start = (u64::from(rect.y0()) * BAND_H as u64).min(height);
                let end = (u64::from(rect.y1()) * BAND_H as u64).min(height);
                end - start
            })
            .sum();
        rows * u64::from(width)
    }

    pub const fn bands(&self) -> &Region {
        &self.bands
    }

    pub const fn bands_and_dirty_x_mut(&mut self) -> (&Region, &mut BandDirtyX) {
        (&self.bands, &mut self.band_dirty_x)
    }

    pub const fn commit(&mut self) {
        self.baseline = Some(self.pending);
    }
}

fn union(rows: &mut (usize, usize), other: (usize, usize)) {
    if other.0 < other.1 {
        rows.0 = rows.0.min(other.0);
        rows.1 = rows.1.max(other.1);
    }
}

pub(super) fn extend_items(rows: &mut (usize, usize), items: &[Item], h: usize) {
    for item in items {
        // Normal isolation only combines its child pixels. Destructive
        // blending and filters can write transparent source pixels too.
        match item {
            Item::PushIsolate { .. } => {}
            Item::PopIsolate { blend, .. } if !blend.0.is_destructive() => {}
            item => union(rows, bins::item_rows(item, h)),
        }
    }
}

fn mark(bands: &mut Region, (start, end): (usize, usize), apron: usize, h: usize) -> bool {
    if start >= end || bands.is_full() {
        return false;
    }
    let start = start.saturating_sub(apron) / BAND_H;
    let end = (end + apron).min(h).div_ceil(BAND_H);
    let before = bands.pixel_area();
    if start == 0 && end == h.div_ceil(BAND_H) {
        bands.mark_full();
    } else {
        bands.add(
            0,
            u32::try_from(start).expect("band start fits u32"),
            1,
            u32::try_from(end - start).expect("band count fits u32"),
        );
    }
    bands.pixel_area() != before
}

pub(super) fn record_rows(
    commands: &mut Vec<(usize, usize)>,
    span: &mut Option<Range<usize>>,
    items: &[Item],
    h: usize,
) {
    if let Some(span) = span {
        let mut rows = (h, 0);
        extend_items(&mut rows, items, h);
        if rows.0 < rows.1 {
            commands.push(rows);
            span.end = commands.len();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damage_pixels_clip_the_last_band_and_clear_on_idle() {
        let height = BAND_H + 3;
        let size = (37, u32::try_from(height).expect("test height fits u32"));
        let clear = ([0.0; 4], cherenkov::BlendSpace::Linear);
        let mut damage = Damage::default();
        damage.prepare(&[], height, clear, 0, false, false);
        assert_eq!(damage.pixels(size), u64::from(size.0) * u64::from(size.1));
        damage.commit();
        damage.prepare(&[], height, clear, 0, false, false);
        assert_eq!(damage.pixels(size), 0);
    }
}
