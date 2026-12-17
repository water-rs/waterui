//! Within-window `Material` backdrop capture planning and recording for
//! [`Encoder`](super::Encoder) (water-rs/waterui#1899).

use std::collections::{BTreeMap, HashMap, HashSet};

use cherenkov_record::kurbo::{Affine, Rect, Vec2};
use cherenkov_record::{BackdropId, BackdropOuter, BlendMode, LayerId, ShapeData};

use super::super::HwuiError;
use super::super::backdrop::MaterialBackdropSpec;
use super::super::buffer::Field;
use super::super::geometry::{
    Matrix, affine_matrix, ceil_i32, floor_i32, homography_matrix, intersect, multiply, union,
};
use super::super::lower::{GroupNodes, Lower, Owned, blend_code, set_position};
use super::super::protocol::Op;
use super::{Content, Encoder, LayerState, Pending, Placement, affine_rows, flat_affine};

/// The retained capture `RenderNode` state owned by [`Encoder`] for one active
/// HWUI material backdrop group.
#[derive(Debug)]
pub(super) struct CaptureState {
    pub(super) node: u32,
    pub(super) effect: u32,
    size: Option<[i32; 2]>,
    owned: Owned,
    signature: Option<CaptureSignature>,
}

/// Snapshot of every input that affects a capture `RenderNode`'s display list.
/// When unchanged between frames, the capture node is not re-recorded.
#[derive(Debug, PartialEq)]
struct CaptureSignature {
    canvas: LayerId,
    stop: LayerId,
    cap_origin: [i32; 2],
    cap_size: [i32; 2],
    scale_bits: u64,
    clear: Option<[u32; 4]>,
    spine: Vec<SpineLevelSig>,
}

#[derive(Debug, PartialEq)]
struct SpineLevelSig {
    layer: LayerId,
    local_affine: Option<[u64; 6]>,
    scroll: [u64; 2],
    clip: Option<ShapeData>,
    opacity: u32,
    blend: BlendMode,
    content_version: u64,
    backdrop_draw: Option<(u32, [u32; 9])>,
    platform: Option<(u32, [u32; 9])>,
    preceding: Vec<(u32, Option<[u32; 9]>)>,
}

/// One resolved spine level along `canvas_root .. parent(stop_layer)` prepared
/// for capture recording.
struct SpineLevel {
    layer: LayerId,
    local_affine: Affine,
    canvas_affine: Affine,
    scroll: Vec2,
    clip: Option<ShapeData>,
    opacity: f32,
    blend: BlendMode,
    backdrop_draw: Option<(u32, Matrix)>,
    platform: Option<(u32, Matrix)>,
    preceding: Vec<(u32, Option<Matrix>)>,
}

struct ActiveGroup {
    wire: u32,
    spec: MaterialBackdropSpec,
    effect_wire: u32,
    canvas_root: LayerId,
    stop_layer: LayerId,
    stop_order: usize,
    members: Vec<LayerId>,
}

struct MemberTransform {
    layer: LayerId,
    affine: Affine,
    valid: bool,
}

impl Encoder {
    /// Validates `id`'s backdrop sample if present.
    pub(super) fn validate_backdrop(&self, id: LayerId) -> Result<(), HwuiError> {
        let raw = id.raw();
        let node = self.tree.layer(id);
        let Some(sample) = &node.backdrop else {
            return Ok(());
        };
        if sample.effect().is_some() {
            return Err(HwuiError::Unsupported {
                layer: raw,
                what: "uses a per-member backdrop effect or shader, which the HWUI target does not support"
                    .to_owned(),
            });
        }
        if sample.outer_extent() != BackdropOuter::ZERO {
            return Err(HwuiError::Unsupported {
                layer: raw,
                what:
                    "uses a non-zero backdrop outer extent, which the HWUI target does not support"
                        .to_owned(),
            });
        }
        if node.clip.is_none() {
            return Err(HwuiError::Unsupported {
                layer: raw,
                what: "samples a backdrop without a clip shape".to_owned(),
            });
        }
        Ok(())
    }

    /// Resolves every active within-window `Material` backdrop group, creates
    /// and records its quarter-resolution capture `RenderNode` in paint order,
    /// and updates each member layer's `backdrop_draw` binding (marking changed
    /// members `record_dirty` so the subsequent `record()` pass draws the new
    /// capture node).
    ///
    /// Returns the set of backdrop group wire ids that remain active this frame
    /// so [`release_unused_backdrops`](Self::release_unused_backdrops) can tear
    /// down stale captures once member display lists stop referencing them.
    pub(super) fn prepare_backdrops(
        &mut self,
        pending: &mut Pending,
    ) -> Result<HashSet<u32>, HwuiError> {
        let mut active_groups = HashSet::new();
        if !self.layers.values().any(|state| state.backdrop.is_some()) {
            for (&raw, state) in &mut self.layers {
                if state.backdrop_draw.take().is_some() {
                    state.record_dirty = true;
                    pending.touched.push(raw);
                }
            }
            return Ok(active_groups);
        }

        let root = self.tree.root();
        let mut paint_order = HashMap::new();
        self.collect_paint_order(root, &mut paint_order);

        let by_group = self.collect_backdrop_members(&paint_order, pending)?;
        let mut groups = self.resolve_active_groups(by_group, root, &paint_order)?;
        // Paint-order sort guarantees an outer material's capture is recorded
        // before any inner material whose spine passes through that outer layer.
        groups.sort_by_key(|group| (group.stop_order, group.wire));

        for group in groups {
            if self.prepare_one_backdrop(&group, pending)? {
                active_groups.insert(group.wire);
            }
        }
        Ok(active_groups)
    }

    fn collect_backdrop_members(
        &mut self,
        paint_order: &HashMap<LayerId, usize>,
        pending: &mut Pending,
    ) -> Result<BTreeMap<u64, Vec<LayerId>>, HwuiError> {
        let mut by_group: BTreeMap<u64, Vec<LayerId>> = BTreeMap::new();
        let mut stale_bindings = Vec::new();
        for (&raw, state) in &self.layers {
            let id = LayerId::new(raw);
            let Some(sample) = &state.backdrop else {
                if state.backdrop_draw.is_some() {
                    stale_bindings.push(raw);
                }
                continue;
            };
            if !paint_order.contains_key(&id) {
                if state.backdrop_draw.is_some() {
                    stale_bindings.push(raw);
                }
                continue;
            }
            if state.clip.is_none() {
                return Err(HwuiError::Unsupported {
                    layer: raw,
                    what: "samples a backdrop without a clip shape".to_owned(),
                });
            }
            by_group.entry(sample.group().raw()).or_default().push(id);
        }
        for raw in stale_bindings {
            if let Some(state) = self.layers.get_mut(&raw) {
                state.backdrop_draw = None;
                state.record_dirty = true;
                pending.touched.push(raw);
            }
        }
        Ok(by_group)
    }

    fn resolve_active_groups(
        &self,
        by_group: BTreeMap<u64, Vec<LayerId>>,
        root: LayerId,
        paint_order: &HashMap<LayerId, usize>,
    ) -> Result<Vec<ActiveGroup>, HwuiError> {
        let mut groups = Vec::with_capacity(by_group.len());
        for (raw_gid, mut members) in by_group {
            let gid = BackdropId::new(raw_gid);
            members.sort_by_key(|id| paint_order[id]);
            let first = members[0];
            let (wire, spec, effect_wire) = self.backdrops.resolve(gid, first.raw())?;
            let canvas_root = spec.canvas.unwrap_or(root);
            if !self.layers.contains_key(&canvas_root.raw())
                || !paint_order.contains_key(&canvas_root)
            {
                return Err(HwuiError::Unsupported {
                    layer: first.raw(),
                    what: format!(
                        "samples backdrop group {} under unmirrored canvas layer {}",
                        gid.raw(),
                        canvas_root.raw()
                    ),
                });
            }
            let stop_layer =
                self.resolve_stop_layer(gid, canvas_root, spec.anchor, &members, paint_order)?;
            groups.push(ActiveGroup {
                wire,
                spec,
                effect_wire,
                canvas_root,
                stop_layer,
                stop_order: paint_order[&stop_layer],
                members,
            });
        }
        Ok(groups)
    }

    fn resolve_stop_layer(
        &self,
        gid: BackdropId,
        canvas_root: LayerId,
        anchor: Option<LayerId>,
        members: &[LayerId],
        paint_order: &HashMap<LayerId, usize>,
    ) -> Result<LayerId, HwuiError> {
        let first = members[0];
        if let Some(anchor) = anchor {
            if anchor == canvas_root {
                return Err(HwuiError::Unsupported {
                    layer: first.raw(),
                    what: format!(
                        "anchors backdrop group {} at its own canvas root {}",
                        gid.raw(),
                        canvas_root.raw()
                    ),
                });
            }
            if !self.is_descendant(canvas_root, anchor) {
                return Err(HwuiError::Unsupported {
                    layer: first.raw(),
                    what: format!(
                        "anchors backdrop group {} at layer {}, which is outside canvas {}",
                        gid.raw(),
                        anchor.raw(),
                        canvas_root.raw()
                    ),
                });
            }
            let anchor_order = paint_order[&anchor];
            for &member in members {
                if !self.is_descendant(canvas_root, member) {
                    return Err(HwuiError::Unsupported {
                        layer: member.raw(),
                        what: format!(
                            "samples backdrop group {} outside its canvas {}",
                            gid.raw(),
                            canvas_root.raw()
                        ),
                    });
                }
                if paint_order[&member] <= anchor_order {
                    return Err(HwuiError::Unsupported {
                        layer: member.raw(),
                        what: format!(
                            "paints before its backdrop group {} anchor {}",
                            gid.raw(),
                            anchor.raw()
                        ),
                    });
                }
            }
            Ok(anchor)
        } else {
            for &member in members {
                if member != canvas_root && !self.is_descendant(canvas_root, member) {
                    return Err(HwuiError::Unsupported {
                        layer: member.raw(),
                        what: format!(
                            "samples backdrop group {} outside its canvas {}",
                            gid.raw(),
                            canvas_root.raw()
                        ),
                    });
                }
            }
            Ok(first)
        }
    }

    /// Releases capture `RenderNode`s for groups that are no longer active and
    /// recycles wire ids of dropped backdrop groups. Must run after member
    /// layers finish re-recording and before `registry.drain_releases` emits
    /// `ReleaseEffect`.
    pub(super) fn release_unused_backdrops(
        &mut self,
        active_groups: &HashSet<u32>,
    ) -> Result<(), HwuiError> {
        let stale: Vec<u32> = self
            .captures
            .keys()
            .copied()
            .filter(|wire| !active_groups.contains(wire))
            .collect();
        for wire in stale {
            if let Some(capture) = self.captures.remove(&wire) {
                let mut lower = self.lower(0);
                lower.release(capture.owned)?;
                lower.release_node(capture.node)?;
            }
        }
        self.backdrops.recycle_released();
        Ok(())
    }

    fn prepare_one_backdrop(
        &mut self,
        group: &ActiveGroup,
        pending: &mut Pending,
    ) -> Result<bool, HwuiError> {
        let density = self.platform_scale;
        let capture_px_per_pt = density * f64::from(group.spec.capture_scale);
        let (member_transforms, members_bbox) = self.member_canvas_transforms(group)?;
        let Some(members_bbox) = members_bbox else {
            for member in &member_transforms {
                if let Some(state) = self.layers.get_mut(&member.layer.raw())
                    && state.backdrop_draw.take().is_some()
                {
                    state.record_dirty = true;
                    pending.touched.push(member.layer.raw());
                }
            }
            return Ok(false);
        };

        let (cap_origin, cap_size) =
            self.capture_pixel_bounds(group, members_bbox, capture_px_per_pt);
        let (spine_levels, spine_sigs) = self.build_spine(group, density)?;
        let clear_here = (group.canvas_root == self.tree.root())
            .then_some(self.clear)
            .flatten();
        let signature = CaptureSignature {
            canvas: group.canvas_root,
            stop: group.stop_layer,
            cap_origin,
            cap_size,
            scale_bits: capture_px_per_pt.to_bits(),
            clear: clear_here.map(|c| c.components.map(f32::to_bits)),
            spine: spine_sigs,
        };

        let capture_node = self.ensure_capture_node(group, cap_size)?;
        if self.captures[&group.wire].signature.as_ref() != Some(&signature) {
            let owned = self.record_capture(
                capture_node,
                group.stop_layer.raw(),
                cap_origin,
                cap_size,
                capture_px_per_pt,
                clear_here,
                &spine_levels,
            )?;
            let capture = self.captures.get_mut(&group.wire).unwrap();
            let previous = std::mem::replace(&mut capture.owned, owned);
            capture.signature = Some(signature);
            self.lower(group.stop_layer.raw()).release(previous)?;
            self.stats.node_rerecorded();
        }

        let cap_to_canvas = Affine::scale(1.0 / capture_px_per_pt)
            * Affine::translate((f64::from(cap_origin[0]), f64::from(cap_origin[1])));
        for member in &member_transforms {
            let desired = member.valid.then(|| {
                let matrix = affine_matrix(member.affine.inverse() * cap_to_canvas);
                (capture_node, matrix)
            });
            let state = self.layers.get_mut(&member.layer.raw()).unwrap();
            if state.backdrop_draw != desired {
                state.backdrop_draw = desired;
                state.record_dirty = true;
                pending.touched.push(member.layer.raw());
            }
        }
        Ok(true)
    }

    fn member_canvas_transforms(
        &self,
        group: &ActiveGroup,
    ) -> Result<(Vec<MemberTransform>, Option<Rect>), HwuiError> {
        let mut member_transforms = Vec::with_capacity(group.members.len());
        let mut members_bbox: Option<Rect> = None;
        for &layer in &group.members {
            let affine = self.canvas_affine(group.canvas_root, layer)?;
            let clip_rect = self.layers[&layer.raw()]
                .clip
                .as_ref()
                .expect("validated above")
                .bounds();
            let valid = clip_rect.width() > 0.0
                && clip_rect.height() > 0.0
                && affine.determinant().is_finite()
                && affine.determinant() != 0.0;
            if valid {
                let mapped = affine.transform_rect_bbox(clip_rect);
                if mapped.width() > 0.0 && mapped.height() > 0.0 {
                    members_bbox = union(members_bbox, Some(mapped));
                }
            }
            member_transforms.push(MemberTransform {
                layer,
                affine,
                valid,
            });
        }
        Ok((member_transforms, members_bbox))
    }

    fn capture_pixel_bounds(
        &self,
        group: &ActiveGroup,
        members_bbox: Rect,
        capture_px_per_pt: f64,
    ) -> ([i32; 2], [i32; 2]) {
        let halo_pt = (3.0 * f64::from(group.spec.sigma_pt)).ceil();
        let expanded = members_bbox.inflate(halo_pt, halo_pt);
        let canvas_state = &self.layers[&group.canvas_root.raw()];
        let canvas_bounds = canvas_state
            .clip
            .as_ref()
            .map(ShapeData::bounds)
            .or(canvas_state.ink);
        let capture_rect = canvas_bounds
            .and_then(|bounds| intersect(Some(expanded), bounds))
            .map_or(expanded, |clamped| {
                union(Some(clamped), Some(members_bbox)).expect("members_bbox is Some")
            });

        let left = floor_i32(capture_rect.x0 * capture_px_per_pt);
        let top = floor_i32(capture_rect.y0 * capture_px_per_pt);
        let right = ceil_i32(capture_rect.x1 * capture_px_per_pt);
        let bottom = ceil_i32(capture_rect.y1 * capture_px_per_pt);
        ([left, top], [(right - left).max(1), (bottom - top).max(1)])
    }

    fn build_spine(
        &self,
        group: &ActiveGroup,
        density: f64,
    ) -> Result<(Vec<SpineLevel>, Vec<SpineLevelSig>), HwuiError> {
        let path = self.spine_path(group.canvas_root, group.stop_layer);
        let mut spine_levels = Vec::with_capacity(path.len().saturating_sub(1));
        let mut spine_sigs = Vec::with_capacity(path.len().saturating_sub(1));
        let mut running_canvas_affine = Affine::IDENTITY;
        for index in 0..path.len().saturating_sub(1) {
            let layer = path[index];
            let next_on_spine = path[index + 1];
            let state = &self.layers[&layer.raw()];
            let local_affine = if index == 0 {
                Affine::IDENTITY
            } else {
                let local = self.local_affine(layer)?;
                running_canvas_affine *= local;
                local
            };
            let level_canvas_affine = running_canvas_affine;
            let scroll = state.scroll;
            let clip = (index > 0).then(|| state.clip.clone()).flatten();
            let node = self.tree.layer(layer);
            let opacity = if index == 0 { 1.0 } else { node.opacity };
            let blend = if index == 0 {
                BlendMode::Normal
            } else {
                node.blend
            };
            let platform = state.platform.as_ref().map(|portal| {
                let matrix = affine_matrix(
                    Affine::translate(portal.binding.bounds.origin().to_vec2())
                        * Affine::scale(1.0 / density),
                );
                (portal.node, matrix)
            });
            let mut preceding = Vec::new();
            let mut preceding_sig = Vec::new();
            for &child in &state.children {
                if child == next_on_spine {
                    break;
                }
                let child_state = &self.layers[&child.raw()];
                let matrix = child_draw_matrix(child_state, density);
                preceding.push((child_state.outer, matrix));
                preceding_sig.push((child_state.outer, matrix.map(matrix_bits)));
            }
            spine_sigs.push(SpineLevelSig {
                layer,
                local_affine: (index > 0).then(|| local_affine.as_coeffs().map(f64::to_bits)),
                scroll: [scroll.x.to_bits(), scroll.y.to_bits()],
                clip: clip.clone(),
                opacity: opacity.to_bits(),
                blend,
                content_version: state.content_version,
                backdrop_draw: state
                    .backdrop_draw
                    .map(|(node, mat)| (node, matrix_bits(mat))),
                platform: platform.map(|(node, mat)| (node, matrix_bits(mat))),
                preceding: preceding_sig,
            });
            spine_levels.push(SpineLevel {
                layer,
                local_affine,
                canvas_affine: level_canvas_affine,
                scroll,
                clip,
                opacity,
                blend,
                backdrop_draw: state.backdrop_draw,
                platform,
                preceding,
            });
            running_canvas_affine *= Affine::translate(-scroll);
        }
        Ok((spine_levels, spine_sigs))
    }

    fn ensure_capture_node(
        &mut self,
        group: &ActiveGroup,
        cap_size: [i32; 2],
    ) -> Result<u32, HwuiError> {
        let capture_node = if let Some(capture) = self.captures.get_mut(&group.wire) {
            if capture.effect != group.effect_wire {
                let node = capture.node;
                self.buffer.op(
                    Op::SetEffect,
                    &[
                        Field::U("node", node),
                        Field::U("effect", group.effect_wire),
                    ],
                )?;
                capture.effect = group.effect_wire;
            }
            capture.node
        } else {
            let node = self.lower(group.stop_layer.raw()).create_node()?;
            self.buffer.op(
                Op::SetEffect,
                &[
                    Field::U("node", node),
                    Field::U("effect", group.effect_wire),
                ],
            )?;
            self.captures.insert(
                group.wire,
                CaptureState {
                    node,
                    effect: group.effect_wire,
                    size: None,
                    owned: Owned::default(),
                    signature: None,
                },
            );
            node
        };
        if self.captures[&group.wire].size != Some(cap_size) {
            set_position(
                &mut self.buffer,
                capture_node,
                [0, 0, cap_size[0], cap_size[1]],
                false,
            )?;
            self.captures.get_mut(&group.wire).unwrap().size = Some(cap_size);
        }
        Ok(capture_node)
    }

    /// Records `capture_node` (and any isolated helper nodes needed for spine
    /// ancestors with `opacity < 1.0` or non-`Normal` blend mode).
    #[expect(
        clippy::too_many_arguments,
        reason = "capture recording passes the resolved geometry, clear colour and spine levels once"
    )]
    fn record_capture(
        &mut self,
        capture_node: u32,
        layer_for_errors: u64,
        cap_origin: [i32; 2],
        cap_size: [i32; 2],
        capture_px_per_pt: f64,
        clear: Option<cherenkov_record::color::WorkingColor>,
        spine: &[SpineLevel],
    ) -> Result<Owned, HwuiError> {
        let mut owned = Owned::default();
        let canvas_to_cap =
            Affine::translate((-f64::from(cap_origin[0]), -f64::from(cap_origin[1])))
                * Affine::scale(capture_px_per_pt);

        // Identify spine ancestors requiring an isolated helper node (`opacity < 1` or blend).
        let isolated_indices: Vec<usize> = spine
            .iter()
            .enumerate()
            .skip(1)
            .filter_map(|(i, level)| {
                (level.opacity < 1.0 || level.blend != BlendMode::Normal).then_some(i)
            })
            .collect();

        // Create and configure helper nodes before opening any recording.
        let mut helpers: Vec<(usize, u32)> = Vec::with_capacity(isolated_indices.len());
        for &idx in &isolated_indices {
            let level = &spine[idx];
            let helper = self.lower(level.layer.raw()).create_node()?;
            owned.push_node(helper);
            set_position(
                &mut self.buffer,
                helper,
                [0, 0, cap_size[0], cap_size[1]],
                false,
            )?;
            if level.opacity < 1.0 {
                self.buffer.op(
                    Op::SetAlpha,
                    &[Field::U("node", helper), Field::F("alpha", level.opacity)],
                )?;
            }
            if level.blend != BlendMode::Normal {
                self.buffer.op(
                    Op::SetComposite,
                    &[
                        Field::U("node", helper),
                        Field::U("blend", blend_code(level.blend)),
                        Field::U("layer", 1),
                    ],
                )?;
            }
            helpers.push((idx, helper));
        }

        // Build segment boundaries: `(target_node, start_idx, end_idx, next_helper_node, is_root_capture)`.
        let mut segments: Vec<(u32, usize, usize, Option<u32>, bool)> =
            Vec::with_capacity(helpers.len() + 1);
        let first_end = helpers.first().map_or(spine.len(), |&(idx, _)| idx);
        let first_next = helpers.first().map(|&(_, node)| node);
        segments.push((capture_node, 0, first_end, first_next, true));
        for pos in 0..helpers.len() {
            let (start, node) = helpers[pos];
            let (end, next_node) = helpers
                .get(pos + 1)
                .map_or((spine.len(), None), |&(idx, n)| (idx, Some(n)));
            segments.push((node, start, end, next_node, false));
        }

        // Record segments from innermost helper out to `capture_node` so each
        // helper is ready before its parent segment draws it.
        for &(target_node, start, end, next_helper, is_root_capture) in segments.iter().rev() {
            self.record_capture_segment(
                target_node,
                layer_for_errors,
                cap_size,
                canvas_to_cap,
                if is_root_capture { clear } else { None },
                is_root_capture,
                &spine[start..end],
                start == 0,
                next_helper,
                &mut owned,
            )?;
        }

        Ok(owned)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "segment recording takes the target node, geometry, slice of spine levels and owned bag"
    )]
    fn record_capture_segment(
        &mut self,
        target_node: u32,
        layer_for_errors: u64,
        cap_size: [i32; 2],
        canvas_to_cap: Affine,
        clear: Option<cherenkov_record::color::WorkingColor>,
        clip_to_capture_bounds: bool,
        segment: &[SpineLevel],
        starts_at_canvas: bool,
        next_helper: Option<u32>,
        owned: &mut Owned,
    ) -> Result<(), HwuiError> {
        let Self {
            layers,
            buffer,
            pools,
            caches,
            registry,
            text_layouts,
            scratch,
            platform_scale,
            ..
        } = self;
        let density = *platform_scale;
        let mut lower = Lower {
            buffer,
            pools,
            caches,
            registry,
            text_layouts,
            scratch,
            layer: layer_for_errors,
            density,
        };

        // Pass 1: prepare any shared pictures and inline group nodes for spine content.
        let prepared = prepare_segment_content(&mut lower, layers, segment, owned)?;

        // Pass 2: record `target_node`.
        lower.open_at(target_node, [0, 0], cap_size)?;
        let cap_rect = Rect::new(0.0, 0.0, f64::from(cap_size[0]), f64::from(cap_size[1]));
        if clip_to_capture_bounds {
            lower.clip(&ShapeData::Rect(cap_rect), owned)?;
        }
        if let Some(clear) = clear {
            lower.fill_solid_rect(cap_rect, clear)?;
        }
        if !segment.is_empty() || next_helper.is_some() {
            lower.save()?;
            let mut current_matrix = if starts_at_canvas {
                canvas_to_cap
            } else {
                canvas_to_cap * segment[0].canvas_affine
            };
            lower.concat(&affine_matrix(current_matrix))?;

            for (idx, level) in segment.iter().enumerate() {
                if idx > 0 {
                    lower.concat(&affine_matrix(level.local_affine))?;
                    current_matrix *= level.local_affine;
                }
                current_matrix = emit_spine_level(
                    &mut lower,
                    layers,
                    level,
                    &prepared[idx],
                    current_matrix,
                    owned,
                )?;
            }

            if let Some(helper) = next_helper
                && current_matrix.determinant().is_finite()
                && current_matrix.determinant() != 0.0
            {
                let back_to_cap = affine_matrix(current_matrix.inverse());
                lower.draw_node(helper, Some(&back_to_cap))?;
            }
            lower.restore()?;
        }
        lower.close()
    }

    fn collect_paint_order(&self, id: LayerId, order: &mut HashMap<LayerId, usize>) {
        let Some(state) = self.layers.get(&id.raw()) else {
            return;
        };
        let next = order.len();
        order.insert(id, next);
        for &child in &state.children {
            self.collect_paint_order(child, order);
        }
    }

    fn is_descendant(&self, ancestor: LayerId, target: LayerId) -> bool {
        let mut cursor = self.layers.get(&target.raw()).and_then(|s| s.parent);
        while let Some(parent) = cursor {
            if parent == ancestor {
                return true;
            }
            cursor = self.layers.get(&parent.raw()).and_then(|s| s.parent);
        }
        false
    }

    fn spine_path(&self, canvas_root: LayerId, stop: LayerId) -> Vec<LayerId> {
        let mut path = vec![stop];
        let mut cursor = stop;
        while cursor != canvas_root {
            let parent = self.layers[&cursor.raw()]
                .parent
                .expect("validated that stop is a descendant of canvas_root");
            path.push(parent);
            cursor = parent;
        }
        path.reverse();
        path
    }

    fn local_affine(&self, id: LayerId) -> Result<Affine, HwuiError> {
        let rows = match self.tree.projective_pose(id) {
            Some(Ok(pose)) => pose.plane_homography(),
            Some(Err(source)) => {
                return Err(HwuiError::Projective {
                    layer: id.raw(),
                    source,
                });
            }
            None => affine_rows(self.tree.layer(id).transform),
        };
        flat_affine(rows).ok_or_else(|| HwuiError::Unsupported {
            layer: id.raw(),
            what: "samples a backdrop under a projective transform".to_owned(),
        })
    }

    /// Affine transform mapping `target`'s local coordinates into `canvas_root`'s
    /// local coordinates.
    fn canvas_affine(&self, canvas_root: LayerId, target: LayerId) -> Result<Affine, HwuiError> {
        if target == canvas_root {
            return Ok(Affine::IDENTITY);
        }
        let path = self.spine_path(canvas_root, target);
        let mut acc = Affine::IDENTITY;
        for index in 1..path.len() {
            let parent = path[index - 1];
            let child = path[index];
            let scroll = self.layers[&parent.raw()].scroll;
            if scroll != Vec2::ZERO {
                acc *= Affine::translate(-scroll);
            }
            acc *= self.local_affine(child)?;
        }
        Ok(acc)
    }
}

fn prepare_segment_content(
    lower: &mut Lower<'_>,
    layers: &BTreeMap<u64, LayerState>,
    segment: &[SpineLevel],
    owned: &mut Owned,
) -> Result<Vec<(Option<u32>, GroupNodes)>, HwuiError> {
    let mut prepared = Vec::with_capacity(segment.len());
    for level in segment {
        let mut groups = GroupNodes::new();
        let shared = match &layers[&level.layer.raw()].content {
            Content::None => None,
            Content::Live(picture) => {
                let list = picture.display_list();
                lower.prepare(list, 0..list.commands().len(), owned, &mut groups)?;
                None
            }
            Content::Shared(picture) => Some(lower.share(picture, owned)?),
        };
        prepared.push((shared, groups));
    }
    Ok(prepared)
}

fn emit_spine_level(
    lower: &mut Lower<'_>,
    layers: &BTreeMap<u64, LayerState>,
    level: &SpineLevel,
    prepared: &(Option<u32>, GroupNodes),
    mut current_matrix: Affine,
    owned: &mut Owned,
) -> Result<Affine, HwuiError> {
    if let Some(clip) = &level.clip {
        lower.clip(clip, owned)?;
    }
    if let Some((backdrop_node, matrix)) = level.backdrop_draw {
        lower.draw_node(backdrop_node, Some(&matrix))?;
    }
    if level.scroll != Vec2::ZERO {
        let scroll = Affine::translate(-level.scroll);
        lower.concat(&affine_matrix(scroll))?;
        current_matrix *= scroll;
    }
    let (shared, groups) = prepared;
    match (&layers[&level.layer.raw()].content, shared) {
        (Content::Live(picture), _) => {
            let list = picture.display_list();
            lower.emit(list, 0..list.commands().len(), groups, owned)?;
        }
        (_, Some(node)) => lower.draw_node(*node, None)?,
        _ => {}
    }
    if let Some((portal_node, matrix)) = level.platform {
        lower.draw_node(portal_node, Some(&matrix))?;
    }
    for &(child_node, ref matrix) in &level.preceding {
        lower.draw_node(child_node, matrix.as_ref())?;
    }
    Ok(current_matrix)
}

fn child_draw_matrix(child: &LayerState, density: f64) -> Option<Matrix> {
    match child.placement {
        Placement::Node(_) | Placement::Camera(_) => None,
        Placement::Concat(rows) => {
            let scale = child.device_scale(density);
            let [x, y] = child.origin.map(f64::from);
            let node_space = Affine::translate((x, y))
                * Affine::scale(1.0 / scale)
                * Affine::translate((-x, -y));
            let rows = multiply(rows, affine_rows(node_space));
            Some(homography_matrix(rows))
        }
    }
}

fn matrix_bits(matrix: Matrix) -> [u32; 9] {
    matrix.map(f32::to_bits)
}
