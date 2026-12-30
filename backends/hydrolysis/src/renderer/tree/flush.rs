//! Per-frame flush: [`RenderNode::flush`] records the laid-out subtree
//! into the nodes' programs using the cached placements.

#[cfg(feature = "accessibility")]
use super::layout::accessibility_rect;
#[cfg(all(feature = "accessibility", hydrolysis_cherenkov))]
use super::layout::apply_scroll_node_controller;
use super::layout::kurbo_rect;
use crate::renderer::metadata::resolve_shadow_shape;
use crate::text::TextEngine;
#[cfg(all(
    feature = "accessibility",
    hydrolysis_cherenkov,
    waterui_feature = "dialog"
))]
use crate::theme::DialogLook;
use crate::theme::ModalInteraction;
#[cfg(all(feature = "accessibility", hydrolysis_cherenkov))]
use crate::theme::SheetLook;
use kurbo::Affine;
#[cfg(hydrolysis_cherenkov)]
use waterui_core::resolve::Resolvable as _;
// glob import of the module vocabulary — the renderer internals are designed to be used wholesale
#[allow(clippy::wildcard_imports)]
use super::*;

fn with_caster_clip<E: TextEngine, R>(
    node: &RenderNode<E>,
    f: impl FnOnce(Option<&ClipShape>) -> R,
) -> R {
    match node {
        RenderNode::Wrapper(wrapper) => match &wrapper.effect {
            WrapperEffect::Clip(shape) => f(Some(shape)),
            WrapperEffect::Border(_)
            | WrapperEffect::Shadow(_)
            | WrapperEffect::Cursor(_)
            | WrapperEffect::Draggable(_)
            | WrapperEffect::DropDestination(_)
            | WrapperEffect::Hittable(_)
            | WrapperEffect::WindowDragRegion
            | WrapperEffect::OnEvent(_)
            | WrapperEffect::OnKeyPress(_)
            | WrapperEffect::GestureObserver(_)
            | WrapperEffect::Focused(_)
            | WrapperEffect::FrameRate(_)
            | WrapperEffect::AnimationFrame(_)
            | WrapperEffect::LifeCycle(_)
            | WrapperEffect::ReportSize(_)
            | WrapperEffect::MaterialGroup
            | WrapperEffect::Transition(_)
            | WrapperEffect::Tooltip(_)
            | WrapperEffect::AnchoredOverlay(_) => with_caster_clip(&wrapper.child, f),
            #[cfg(feature = "menu")]
            WrapperEffect::ContextMenu(_) => with_caster_clip(&wrapper.child, f),
            #[cfg(waterui_feature = "dialog")]
            WrapperEffect::Dialog(_) => with_caster_clip(&wrapper.child, f),
            #[cfg(waterui_feature = "snackbar")]
            WrapperEffect::SnackbarHost(_) => with_caster_clip(&wrapper.child, f),
            _ => f(None),
        },
        RenderNode::Opacity(opacity) => with_caster_clip(&opacity.child, f),
        RenderNode::Retain(retain) => with_caster_clip(&retain.child, f),
        RenderNode::Env(env_node) => with_caster_clip(&env_node.child, f),
        RenderNode::Dynamic(dynamic) => with_caster_clip(&dynamic.child.borrow(), f),
        _ => f(None),
    }
}

impl<E: crate::text::TextEngine> RenderNode<E> {
    /// Records this subtree into the nodes' programs using the cached
    /// placements. Runs every frame.
    // `_focus_node` is bound only for the accessibility surface-input path; on
    // builds without the feature the bindings stay dormant, which is why they keep
    // the underscore marker.
    /// Records this node into its program. `placement_delta` is the transform
    /// from the enclosing placement's frame to this node's own — the value a
    /// matching [`RenderContext::child`] composed into `ctx.local`. The node
    /// links its [`crate::renderer::Placement`] to the current placement
    /// (the innermost open scope, or the caller's own) and writes the delta
    /// before recording.
    pub(crate) fn flush(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        ctx: RenderContext,
        env: &Environment,
        placement_delta: kurbo::Affine,
    ) {
        renderer.link_placement(self.core(), placement_delta);
        self.record_linked(renderer, ctx, env);
    }

    /// Records the node once its placement is linked: a layer node (§A.1)
    /// into its own program, recording in its local space, a pass-through
    /// node into the enclosing node's program at `ctx`.
    fn record_linked(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        ctx: RenderContext,
        env: &Environment,
    ) {
        #[cfg(feature = "navigation")]
        if let Self::Wrapper(node) = self
            && let WrapperEffect::NavigationTransitionSource(id)
            | WrapperEffect::NavigationTransitionDestination(id) = &node.effect
        {
            let source = matches!(node.effect, WrapperEffect::NavigationTransitionSource(_));
            // A matched element paints under its transition's scope; its
            // page lists it again once the transition ends.
            let matched = renderer.navigation_element_matched(source, *id);
            if !matched {
                self.core().cell.placement().set_paint_parent(None);
            }
            renderer.record_layer_node_in(
                self.core(),
                ctx.bounds(),
                !matched,
                |renderer, local| {
                    self.flush_inner(renderer, local, env);
                },
            );
            return;
        }
        if self.is_layer_node() {
            renderer.record_layer_node(self.core(), ctx.bounds(), |renderer, local| {
                self.flush_inner(renderer, local, env);
            });
        } else {
            renderer.with_reader(self.core(), ReaderPhase::Record, |renderer| {
                self.flush_inner(renderer, ctx, env);
            });
        }
    }

    /// Whether the node owns a layer frame (§A.1) rather than recording
    /// into its nearest layer ancestor's program.
    const fn is_layer_node(&self) -> bool {
        match self {
            Self::Color(_)
            | Self::Text(_)
            | Self::Container(_)
            | Self::Opacity(_)
            | Self::Scale(_)
            | Self::Rotation(_)
            | Self::Offset(_)
            | Self::Scroll(_)
            | Self::LazyStack(_)
            | Self::Collection(_)
            | Self::Widget(_) => true,
            #[cfg(hydrolysis_canvas)]
            Self::Canvas(_) => true,
            #[cfg(hydrolysis_shader_paint)]
            Self::ShaderPaint(_) => true,
            #[cfg(waterui_feature = "effects")]
            Self::Filtered(_) => true,
            #[cfg(hydrolysis_gpu)]
            Self::GpuContent(_) | Self::ExternalFrame(_) => true,
            Self::Wrapper(node) => match node.effect {
                WrapperEffect::Clip(_)
                | WrapperEffect::Mask(_)
                | WrapperEffect::Border(_)
                | WrapperEffect::Shadow(_)
                | WrapperEffect::Material(_)
                | WrapperEffect::Floating(_) => true,
                #[cfg(feature = "menu")]
                WrapperEffect::PopupMenuSurface(_) => true,
                #[cfg(feature = "navigation")]
                WrapperEffect::NavigationTransitionSource(_)
                | WrapperEffect::NavigationTransitionDestination(_) => true,
                _ => false,
            },
            _ => false,
        }
    }

    /// [`flush`](Self::flush) anchored at an explicit placement instead of
    /// the current one — the entry point for subtrees recorded outside the
    /// walk they display in (context menus, anchored overlays, navigation
    /// pages), whose hit space the caller supplies as the delta.
    /// `index` is the position the grafted subtree claims among the
    /// anchor's items — the caller's `anchor.take_item()` or an explicit
    /// stack slot.
    pub(crate) fn flush_anchored(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        ctx: RenderContext,
        env: &Environment,
        anchor: Option<std::rc::Rc<crate::renderer::Placement>>,
        placement_delta: kurbo::Affine,
        index: u32,
    ) {
        renderer.link_placement_to(self.core(), anchor, placement_delta, index);
        self.record_linked(renderer, ctx, env);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the function drives one continuous scenario through the renderer; splitting it would obscure the sequence"
    )]
    fn flush_inner(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        ctx: RenderContext,
        env: &Environment,
    ) {
        match self {
            Self::Color(node) => {
                renderer.state.counters.recorded_view_contents += 1;
                if nami::Signal::snapshot(&node.bounds) != ctx.bounds() {
                    node.bounds.set(ctx.bounds());
                }
                renderer.scene_mut().live_rect(
                    ctx.local(),
                    node.bounds.clone().into(),
                    node.color.clone(),
                );
            }
            // §7.1's fill rule, paint side: the extension layout recorded
            // grows the child's paint rect — nothing else moves.
            Self::Fill(node) => {
                let ctx = node
                    .extension
                    .get()
                    .map_or(ctx, |extension| safe_area::fill_paint_ctx(ctx, extension));
                node.child
                    .flush(renderer, ctx, env, kurbo::Affine::IDENTITY);
            }
            Self::Text(text) => {
                // The glyphs draw in the response rectangle, centred in an
                // allocation larger than the text's answer.
                let geometry = text
                    .geometry
                    .expect("hydrolysis text flushed before its layout");
                let ctx = RenderContext::new(ctx.local(), kurbo_rect(geometry.response_rect));
                // The answer's own f32 width breaks lines; the rectangle only
                // positions the text.
                let max_width = geometry.response_rect.width();
                renderer.state.counters.recorded_view_contents += 1;
                renderer.push_render_owner(&text.accessibility_identity);
                // Read the content/alignment signals through `read_signal` so a change
                // re-subscribes this frame and schedules a window refresh — the same
                // cheap pump every other reactive leaf uses. (A bare reactive `Text`
                // has no surrounding widget to watch it, so the node must do so itself.)
                let styled = renderer.read_signal(&text.content);
                let alignment = renderer.read_signal(&text.alignment);
                let line_limit = renderer.read_signal(&text.line_limit);
                let selectable = renderer.read_signal(&text.selectable);
                if !selectable {
                    let mut slot = text.selection_slot.borrow_mut();
                    slot.anchor = 0;
                    slot.focus = 0;
                    slot.initialized = false;
                }
                #[cfg(feature = "accessibility")]
                let text_node_id = TextNode::emit_accessibility(
                    renderer,
                    Some(RenderContext::new(
                        ctx.local(),
                        accessibility_rect(env, &geometry),
                    )),
                    &styled,
                    selectable,
                    &text.selection_slot,
                    env,
                );
                renderer.pop_render_owner();
                let tail =
                    line_limit.map_or(TailMark::None, |limit| TailMark::Ellipsis(limit.get()));
                // A widget label placed under a live label paint draws its
                // default-coloured runs in it.
                let paint = env
                    .get::<crate::renderer::chrome::LabelPaint>()
                    .map(|paint| paint.0.clone());
                let needs_layout = selectable || !styled.tap_spans().is_empty();
                if needs_layout {
                    let layout = renderer.render_styled_text_with_layout(
                        ctx,
                        max_width,
                        &styled,
                        alignment,
                        env,
                        tail,
                        paint.as_ref(),
                    );
                    if styled.tap_spans().is_empty() {
                        text.tap_span_targets.borrow_mut().clear();
                    } else {
                        // Span targets and `Link` children belong to this leaf:
                        // register them under its render owner so their ancestry
                        // matches the node that emitted them.
                        renderer.push_render_owner(&text.accessibility_identity);
                        text.flush_tap_spans(
                            renderer,
                            ctx,
                            &layout,
                            &styled,
                            env,
                            #[cfg(feature = "accessibility")]
                            text_node_id,
                        );
                        renderer.pop_render_owner();
                    }
                    if selectable {
                        let plain = styled.to_plain();
                        let text_rect = ctx.bounds();
                        #[cfg(hydrolysis_cherenkov)]
                        let paints = {
                            let selection_color = renderer.read_signal(
                                &waterui_controls::theme::color::SelectionContainer.resolve(env),
                            );
                            let highlight_alpha = selection_color.components[3].min(0.35);
                            let selection_paint = cherenkov_record::Paint::Solid(
                                selection_color.with_alpha(highlight_alpha),
                            );
                            Some(crate::renderer::text_editing::CaretPaints::selection_only(
                                selection_paint,
                            ))
                        };
                        #[cfg(not(hydrolysis_cherenkov))]
                        let paints = None;
                        let interaction_key = crate::renderer::InteractionKey::for_rc(
                            &text.accessibility_identity,
                            0,
                        );
                        {
                            let mut slot = text.selection_slot.borrow_mut();
                            let anchor = crate::renderer::clamp_to_char_boundary(
                                plain.as_str(),
                                slot.anchor,
                            );
                            let focus =
                                crate::renderer::clamp_to_char_boundary(plain.as_str(), slot.focus);
                            slot.anchor = anchor;
                            slot.focus = focus;
                            slot.initialized = true;
                        }
                        let content_alpha = renderer.record_alpha();
                        renderer.register_cursor_target(
                            text_rect,
                            waterui_interaction::cursor::CursorStyle::IBeam,
                        );
                        renderer.register_text_input_target(
                            crate::renderer::TextInputTargetRegistration {
                                interaction_key,
                                modal: env
                                    .get::<ModalInteraction>()
                                    .is_some_and(ModalInteraction::is_active),
                                bounds: text_rect,
                                cursor_area: text_rect,
                                text_bounds: text_rect,
                                text_clip_bounds: text_rect,
                                content_alpha,
                                paints,
                                layout: layout.clone(),
                                display_text: plain.clone(),
                                display_layout: layout,
                                purpose: crate::platform::TextInputPurpose::Normal,
                                model: crate::renderer::TextInputModel::SelectableText {
                                    value: plain,
                                },
                                selection: Rc::clone(&text.selection_slot),
                                env: env.clone(),
                                #[cfg(feature = "menu")]
                                show_context_menu:
                                    HydrolysisRenderer::<E>::show_selectable_text_context_menu,
                            },
                        );
                    }
                } else {
                    // Content that lost its spans drops their retained targets.
                    text.tap_span_targets.borrow_mut().clear();
                    renderer.render_styled_text_limited(
                        ctx,
                        max_width,
                        styled,
                        alignment,
                        env,
                        tail,
                        paint.as_ref(),
                    );
                }
            }
            Self::Container(container) => {
                renderer.push_render_owner(&container.accessibility_identity);
                // The claim is resolved against the env the flush actually
                // sees: an enclosing claim (e.g. a tap gesture's own node)
                // hands its children a stripped environment where this
                // container no longer carries semantics to claim.
                #[cfg(feature = "accessibility")]
                let container_scope = accessibility_container_child_environment(env).map(|_| {
                    let geometry = container
                        .geometry
                        .expect("hydrolysis container flushed before its layout");
                    renderer.begin_accessibility_container(accessibility_rect(env, &geometry), env)
                });
                #[cfg(feature = "accessibility")]
                let child_env = container.accessibility_child_env.as_ref().unwrap_or(env);
                #[cfg(not(feature = "accessibility"))]
                let child_env = env;
                renderer.pop_render_owner();
                for (index, (child, rect)) in container
                    .children
                    .iter()
                    .zip(container.placed.iter())
                    .enumerate()
                {
                    let delta =
                        kurbo::Affine::translate((f64::from(rect.x()), f64::from(rect.y())));
                    let child_ctx = ctx.child(
                        delta,
                        kurbo::Rect::new(
                            0.0,
                            0.0,
                            f64::from(rect.width()),
                            f64::from(rect.height()),
                        ),
                    );
                    let index = u32::try_from(index)
                        .expect("hydrolysis container: child index exceeds placement order range");
                    child.core().cell.placement().set_index(index);
                    child.flush(renderer, child_ctx, child_env, delta);
                }
                #[cfg(feature = "accessibility")]
                if let Some(container_scope) = container_scope {
                    renderer.push_accessibility_owner(&container.accessibility_identity);
                    renderer.end_accessibility_container(container_scope);
                    renderer.pop_accessibility_owner();
                }
            }
            // The four wrappers hand their layer engine-run motion: the
            // engine samples it on the render thread, the children record
            // at rest, and placement evaluates the same tracks at event
            // time (water-rs/waterui#2203).
            Self::Opacity(node) => {
                renderer.bind_motion(&node.motion, &node.core.cell, OPACITY_ANIMATION_KEY);
                let reach = node.motion.reach(renderer.frame_instant());
                let program = renderer.program().program_mut();
                // What the record can show over the whole track; the layer
                // itself follows the motion.
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "an opacity's f64 lane holds an f32 value"
                )]
                let alpha = reach as f32;
                program.opacity = alpha;
                program.opacity_motion = Some(node.motion.clone());
                program.clip = Some(cherenkov_record::ShapeData::of(&ctx.bounds()));
                renderer.push_placement_scope(
                    crate::renderer::ScopeDelta::RECORD_SPACE,
                    Some(ctx.bounds()),
                );
                let invisible = reach <= 0.0;
                if invisible {
                    renderer.zero_opacity_depth += 1;
                }
                node.child
                    .flush(renderer, ctx, env, kurbo::Affine::IDENTITY);
                if invisible {
                    renderer.zero_opacity_depth -= 1;
                }
                renderer.pop_placement_scope();
            }
            Self::Scale(node) => {
                flush_transform_wrapper(
                    renderer,
                    ctx,
                    env,
                    &node.core,
                    &node.motion,
                    Some(node.anchor),
                    &node.child,
                    [SCALE_X_ANIMATION_KEY, SCALE_Y_ANIMATION_KEY],
                );
            }
            Self::Rotation(node) => {
                flush_transform_wrapper(
                    renderer,
                    ctx,
                    env,
                    &node.core,
                    &node.motion,
                    Some(node.anchor),
                    &node.child,
                    [ROTATION_ANIMATION_KEY],
                );
            }
            Self::Offset(node) => {
                flush_transform_wrapper(
                    renderer,
                    ctx,
                    env,
                    &node.core,
                    &node.motion,
                    None,
                    &node.child,
                    [OFFSET_X_ANIMATION_KEY, OFFSET_Y_ANIMATION_KEY],
                );
            }
            Self::Dynamic(node) => {
                if node.apply_pending_mid_pass(renderer) {
                    // The parent placed this host before the pending existed,
                    // so the new child has no placements yet: prepare and lay
                    // it out inside the host's assigned rect so it encodes a
                    // self-consistent subtree this frame.
                    // `apply_pending_mid_pass` already marked the host
                    // layout-dirty, so the enclosing retained sub-view re-lays
                    // out (re-placing this host) before its next flush.
                    #[allow(clippy::cast_possible_truncation)]
                    let size = Size::new(ctx.bounds().width() as f32, ctx.bounds().height() as f32);
                    let proposal = ProposalSize::new(Some(size.width), Some(size.height));
                    let safe_area = node.safe_area.as_deref().cloned();
                    let mut child = node.child.borrow_mut();
                    child.prepare_for_measure(renderer);
                    child.layout(renderer, &node.env, safe_area, proposal, size);
                }
                node.flush_content(renderer, ctx, env);
            }
            Self::Retain(node) => {
                #[cfg(hydrolysis_video_plane)]
                if let Some(plane) = &node.plane {
                    let (table, placement) = plane.placement();
                    renderer.register_platform_view_placement(ctx.bounds(), table, placement);
                }
                node.child
                    .flush(renderer, ctx, env, kurbo::Affine::IDENTITY);
            }
            Self::Env(node) => {
                renderer.register_modal_scope(&node.env);
                #[cfg(feature = "accessibility")]
                let walk_env = renderer.accessibility_scope_walk_env(&node.env);
                #[cfg(feature = "accessibility")]
                let env: &Environment = &walk_env;
                #[cfg(not(feature = "accessibility"))]
                let env = &node.env;
                node.child
                    .flush(renderer, ctx, env, kurbo::Affine::IDENTITY);
            }
            Self::Wrapper(node) => {
                renderer.push_render_owner(&node.accessibility_identity);
                // Each effect re-applies through the shared `apply_*` helper, with
                // a closure that flushes the child node under the wrapper's scoped
                // environment — so reactive descendants reach their own nodes and
                // keep updating, instead of being frozen by a one-shot capture.
                let child_env = &node.env;
                match &node.effect {
                    #[cfg(feature = "navigation")]
                    WrapperEffect::NavigationTransitionSource(id) => {
                        flush_navigation_transition_element(
                            renderer,
                            ctx,
                            child_env,
                            &node.child,
                            true,
                            *id,
                        );
                    }
                    #[cfg(feature = "navigation")]
                    WrapperEffect::NavigationTransitionDestination(id) => {
                        flush_navigation_transition_element(
                            renderer,
                            ctx,
                            child_env,
                            &node.child,
                            false,
                            *id,
                        );
                    }
                    WrapperEffect::Clip(value) => {
                        HydrolysisRenderer::apply_clip_shape(renderer, ctx, value, |r| {
                            node.child.flush(r, ctx, child_env, kurbo::Affine::IDENTITY);
                        });
                    }
                    WrapperEffect::Mask(mask) => {
                        node.child
                            .flush(renderer, ctx, child_env, kurbo::Affine::IDENTITY);
                        let mask_frame = mask.mask_frame.get();
                        renderer.open_mask_scope(mount::ScopeKey {
                            role: "mask",
                            item: 0,
                        });
                        if mask_frame.width() > 0.0 && mask_frame.height() > 0.0 {
                            let offset = kurbo::Affine::translate(mask_frame.origin().to_vec2());
                            let mask_ctx = RenderContext::new(
                                ctx.local() * offset,
                                kurbo::Rect::from_origin_size(
                                    kurbo::Point::ZERO,
                                    mask_frame.size(),
                                ),
                            );
                            mask.mask.flush(renderer, mask_ctx, child_env, offset);
                        }
                        renderer.close_scope();
                    }
                    WrapperEffect::Border(value) => {
                        HydrolysisRenderer::apply_border(renderer, ctx, child_env, value, |r| {
                            node.child.flush(r, ctx, child_env, kurbo::Affine::IDENTITY);
                        });
                    }
                    WrapperEffect::Shadow(value) => {
                        let shape = if value.get_silhouette().is_some() {
                            resolve_shadow_shape(ctx.bounds(), value, None)
                        } else {
                            with_caster_clip(&node.child, |clip| {
                                resolve_shadow_shape(ctx.bounds(), value, clip)
                            })
                        };
                        HydrolysisRenderer::apply_shadow(
                            renderer,
                            ctx,
                            child_env,
                            value,
                            shape,
                            |r| {
                                node.child.flush(r, ctx, child_env, kurbo::Affine::IDENTITY);
                            },
                        );
                    }
                    WrapperEffect::Material(level) => {
                        // Everything painted so far is the material's
                        // backdrop. The member's scope is the stack's top —
                        // the nearest enclosing `.material_group()` — or
                        // none; the resolved scheme keys the backdrop group
                        // — a subtree-installed appearance must not share a
                        // capture. `read_signal` subscribes the flush, so an
                        // appearance flip requests a refresh and re-keys the
                        // member.
                        let scheme = renderer
                            .read_signal(&waterui_controls::theme::current_color_scheme(child_env));
                        let visible = renderer.record_alpha() != 0.0;
                        let scope = renderer
                            .material_group_scopes
                            .last()
                            .map(|cell| mount::backdrop::scope_id(cell));
                        // Scope membership must never depend on where a flush
                        // starts: a member with a `.material_group()` cell on
                        // its ancestry that reads an empty stack is a partial
                        // descent that did not replay the enclosing scopes
                        // (#2268) — a bug, not a solo group.
                        assert!(
                            scope.is_some()
                                || node.core.cell.enclosing_material_group_scopes().is_empty(),
                            "hydrolysis renderer: a material member under a `.material_group()` scope re-recorded with an empty scope stack — the partial descent did not establish the enclosing scopes"
                        );
                        let program = renderer.program().program_mut();
                        program.clip = Some(cherenkov_record::ShapeData::of(&ctx.bounds()));
                        program.material = Some(mount::MaterialRequest {
                            scope,
                            level: *level,
                            scheme,
                            bounds: ctx.bounds(),
                            visible,
                        });
                        node.child
                            .flush(renderer, ctx, child_env, kurbo::Affine::IDENTITY);
                    }
                    WrapperEffect::Glass(effect) => {
                        HydrolysisRenderer::apply_glass(renderer, ctx, child_env, effect, |r| {
                            node.child.flush(r, ctx, child_env, kurbo::Affine::IDENTITY);
                        });
                    }
                    WrapperEffect::Floating(effect) => {
                        HydrolysisRenderer::apply_floating(renderer, ctx, child_env, effect, |r| {
                            node.child.flush(r, ctx, child_env, kurbo::Affine::IDENTITY);
                        });
                    }
                    WrapperEffect::MaterialGroup => {
                        // The scope's anchor is an item at its position:
                        // the pass-through wrapper mounts a plain, empty
                        // layer there that the members inside capture
                        // beneath (water-rs/waterui#2097). The node's
                        // cell is the group scope: hold it while the
                        // child flushes so the members join its groups.
                        renderer.program().push_anchor(Rc::clone(&node.core.cell));
                        renderer
                            .material_group_scopes
                            .push(Rc::clone(&node.core.cell));
                        node.child
                            .flush(renderer, ctx, child_env, kurbo::Affine::IDENTITY);
                        renderer.material_group_scopes.pop();
                    }
                    #[cfg(feature = "menu")]
                    WrapperEffect::PopupMenuSurface(selected_row) => {
                        HydrolysisRenderer::apply_popup_menu_surface(
                            renderer,
                            ctx,
                            child_env,
                            *selected_row,
                            |r, content_ctx| {
                                node.child.flush(
                                    r,
                                    content_ctx,
                                    child_env,
                                    kurbo::Affine::IDENTITY,
                                );
                            },
                        );
                    }
                    WrapperEffect::AnchoredOverlay(value) => {
                        HydrolysisRenderer::apply_anchored_overlay(
                            renderer,
                            ctx,
                            child_env,
                            value,
                            |r| {
                                node.child.flush(r, ctx, child_env, kurbo::Affine::IDENTITY);
                            },
                        );
                    }
                    WrapperEffect::Sheet(value) => {
                        HydrolysisRenderer::apply_sheet(renderer, child_env, value, |r| {
                            node.child.flush(r, ctx, child_env, Affine::IDENTITY);
                        });
                    }
                    #[cfg(waterui_feature = "dialog")]
                    WrapperEffect::Dialog(value) => {
                        HydrolysisRenderer::apply_dialog(renderer, child_env, value, |r| {
                            node.child.flush(r, ctx, child_env, kurbo::Affine::IDENTITY);
                        });
                    }
                    #[cfg(waterui_feature = "snackbar")]
                    WrapperEffect::SnackbarHost(value) => {
                        node.child
                            .flush(renderer, ctx, child_env, kurbo::Affine::IDENTITY);
                        value.flush(renderer, ctx, child_env);
                    }
                    WrapperEffect::Tooltip(value) => {
                        value.flush(renderer, ctx, child_env);
                        node.child
                            .flush(renderer, ctx, child_env, kurbo::Affine::IDENTITY);
                    }
                    WrapperEffect::LayoutPriority(_) | WrapperEffect::ReportSize(_) => {
                        // Layout-only: nothing to apply while drawing.
                        node.child
                            .flush(renderer, ctx, child_env, kurbo::Affine::IDENTITY);
                    }
                    WrapperEffect::Transition(declaration) => {
                        // The owning site paints the transition around its
                        // whole instance; the declaration itself draws through.
                        declaration.report_unowned();
                        node.child
                            .flush(renderer, ctx, child_env, kurbo::Affine::IDENTITY);
                    }
                    WrapperEffect::IgnoreSafeArea(_) => {
                        // The mirror of the layout arm: the release layout
                        // computed lands the child where the grown frame
                        // put it — the transform carries the leading/top
                        // overhang so descendants place from the shifted
                        // origin too.
                        let released = node.released_offsets.get();
                        node.child.flush(
                            renderer,
                            safe_area::released_ctx(ctx, released),
                            child_env,
                            kurbo::Affine::translate((-released.leading, -released.top)),
                        );
                    }
                    WrapperEffect::Cursor(value) => {
                        HydrolysisRenderer::apply_cursor(renderer, ctx, value, |r| {
                            node.child.flush(r, ctx, child_env, kurbo::Affine::IDENTITY);
                        });
                    }
                    WrapperEffect::Draggable(value) => {
                        HydrolysisRenderer::apply_draggable(renderer, ctx, value, |r| {
                            node.child.flush(r, ctx, child_env, kurbo::Affine::IDENTITY);
                        });
                    }
                    WrapperEffect::DropDestination(handles) => {
                        HydrolysisRenderer::apply_drop_destination(
                            renderer,
                            ctx,
                            child_env,
                            handles,
                            |r| {
                                node.child.flush(r, ctx, child_env, kurbo::Affine::IDENTITY);
                            },
                        );
                    }
                    #[cfg(feature = "menu")]
                    WrapperEffect::ContextMenu(value) => {
                        HydrolysisRenderer::apply_context_menu(
                            renderer,
                            ctx,
                            child_env,
                            value,
                            |r| {
                                node.child.flush(r, ctx, child_env, kurbo::Affine::IDENTITY);
                            },
                        );
                    }
                    WrapperEffect::Hittable(value) => {
                        HydrolysisRenderer::apply_hittable(renderer, value, |r| {
                            node.child.flush(r, ctx, child_env, kurbo::Affine::IDENTITY);
                        });
                    }
                    WrapperEffect::WindowDragRegion => {
                        renderer.register_window_drag_region(ctx.bounds(), child_env);
                        node.child
                            .flush(renderer, ctx, child_env, kurbo::Affine::IDENTITY);
                    }
                    WrapperEffect::OnEvent(handler) => {
                        HydrolysisRenderer::apply_on_event(
                            renderer,
                            ctx,
                            child_env,
                            Rc::clone(handler),
                            |r| {
                                node.child.flush(r, ctx, child_env, kurbo::Affine::IDENTITY);
                            },
                        );
                    }
                    WrapperEffect::OnKeyPress(handler) => {
                        renderer.push_key_handler_scope(child_env.clone(), Rc::clone(handler));
                        node.child
                            .flush(renderer, ctx, child_env, kurbo::Affine::IDENTITY);
                        renderer.pop_key_handler_scope();
                    }
                    WrapperEffect::GestureObserver(effect) => {
                        HydrolysisRenderer::apply_gesture_observer(
                            renderer,
                            ctx,
                            child_env,
                            effect,
                            &node.child,
                            |r, walk_env| {
                                node.child.flush(r, ctx, walk_env, kurbo::Affine::IDENTITY);
                            },
                        );
                    }
                    WrapperEffect::Focused(value) => {
                        HydrolysisRenderer::apply_focused(renderer, value, |r| {
                            node.child.flush(r, ctx, child_env, kurbo::Affine::IDENTITY);
                        });
                    }
                    WrapperEffect::AnimationFrame(observer) => {
                        let geometry = (renderer.current_placement(), ctx.bounds());
                        renderer.update_animation_observer(observer, child_env, Some(geometry));
                        node.child
                            .flush(renderer, ctx, child_env, kurbo::Affine::IDENTITY);
                    }
                    WrapperEffect::FrameRate(value) => {
                        let vote = renderer.read_signal(value.signal());
                        if let Some(rate) = vote
                            && !ctx.bounds().is_zero_area()
                            && renderer.is_frame_rate_vote_visible(child_env)
                        {
                            renderer.record_app_frame_rate_vote(rate);
                        }
                        node.child
                            .flush(renderer, ctx, child_env, kurbo::Affine::IDENTITY);
                    }
                    WrapperEffect::LifeCycle(effect) => {
                        // Flush the child first so reactive animation handles bind
                        // their initial values before an appear callback changes the
                        // target. Consuming the hook makes this a one-time event on
                        // the retained node; disappear still fires from `Drop`.
                        node.child
                            .flush(renderer, ctx, child_env, kurbo::Affine::IDENTITY);
                        if let Some(hook) = effect.appear.take() {
                            hook.call();
                        }
                    }
                    WrapperEffect::Task(effect) => {
                        node.child
                            .flush(renderer, ctx, child_env, kurbo::Affine::IDENTITY);
                        effect.start_if_pending();
                    }
                }
                renderer.pop_render_owner();
            }
            #[cfg(hydrolysis_canvas)]
            Self::Canvas(node) => {
                renderer.state.counters.recorded_view_contents += 1;
                let (content_label, content_value, wants_input) = {
                    let rt = node.runtime.borrow();
                    (
                        rt.view.label().snapshot().map(|s| s.to_string()),
                        rt.view.value().snapshot().map(|s| s.to_string()),
                        rt.view.wants_input_events(),
                    )
                };
                renderer.push_render_owner(&node.accessibility_identity);
                #[cfg(feature = "accessibility")]
                let focus_node = {
                    let rt = node.runtime.borrow();
                    emit_canvas_accessibility(
                        renderer,
                        Some(ctx),
                        env,
                        &rt.view,
                        content_label,
                        content_value,
                        wants_input,
                    )
                };
                #[cfg(not(feature = "accessibility"))]
                {
                    let rt = node.runtime.borrow();
                    emit_canvas_accessibility(
                        renderer,
                        Some(ctx),
                        env,
                        &rt.view,
                        content_label,
                        content_value,
                        wants_input,
                    );
                }
                renderer.pop_render_owner();
                renderer.program().program_mut().producer =
                    Some(mount::ProducerContent::Canvas(mount::CanvasSource {
                        runtime: Rc::clone(&node.runtime),
                        bounds: ctx.bounds(),
                        time: renderer.frame_instant(),
                    }));
                if wants_input {
                    renderer.register_surface_input_target(
                        ctx.bounds(),
                        env,
                        Rc::clone(&node.runtime),
                        #[cfg(feature = "accessibility")]
                        focus_node,
                    );
                }
            }
            #[cfg(hydrolysis_shader_paint)]
            Self::ShaderPaint(node) => {
                renderer.state.counters.recorded_view_contents += 1;
                let (content_label, content_value) = {
                    let rt = node.runtime.borrow();
                    (
                        rt.scene.label().snapshot().map(|s| s.to_string()),
                        rt.scene.value().snapshot().map(|s| s.to_string()),
                    )
                };
                renderer.push_render_owner(&node.accessibility_identity);
                #[cfg(feature = "accessibility")]
                let _ = emit_graphics_image_accessibility(
                    renderer,
                    Some(ctx),
                    env,
                    content_label,
                    content_value,
                    false,
                );
                #[cfg(not(feature = "accessibility"))]
                emit_graphics_image_accessibility(
                    renderer,
                    Some(ctx),
                    env,
                    content_label,
                    content_value,
                    false,
                );
                renderer.pop_render_owner();
                renderer.program().program_mut().producer = Some(
                    mount::ProducerContent::ShaderPaint(mount::ShaderPaintSource {
                        runtime: Rc::clone(&node.runtime),
                        bounds: ctx.bounds(),
                        time: renderer.frame_instant(),
                    }),
                );
            }
            #[cfg(hydrolysis_gpu)]
            Self::GpuContent(node) => {
                record_hosted_gpu(
                    renderer,
                    ctx,
                    env,
                    &node.accessibility_identity,
                    &node.runtime,
                );
                let visible = renderer.record_alpha() != 0.0;
                renderer.program().program_mut().producer = Some(mount::ProducerContent::Gpu {
                    runtime: Rc::clone(&node.runtime),
                    bounds: ctx.bounds(),
                    visible,
                });
            }
            #[cfg(hydrolysis_gpu)]
            Self::ExternalFrame(node) => {
                record_hosted_gpu(
                    renderer,
                    ctx,
                    env,
                    &node.accessibility_identity,
                    &node.runtime,
                );
                let visible = renderer.record_alpha() != 0.0;
                renderer.program().program_mut().producer =
                    Some(mount::ProducerContent::External {
                        runtime: Rc::clone(&node.runtime),
                        bounds: ctx.bounds(),
                        visible,
                    });
            }
            #[cfg(waterui_feature = "effects")]
            Self::Filtered(node) => {
                // Ancestor clips and opacity belong on the filtered mount
                // itself — the engine's `Filter` covers the mount's whole
                // subtree — so the children's scene segments must not bake
                // them in a second time. Drain the ops above the filter, then
                // unwind the paint stack for the child flush and re-open the
                // scopes for what flushes after.
                renderer.program().program_mut().filter = Some(Rc::clone(&node.runtime));
                // Members of the innermost `.material_group()` scope that
                // mount inside this node's filtered canvas anchor on it:
                // an anchor item at the start of the filtered program for
                // that scope, so its `(scope, canvas)` groups capture the
                // canvas at the anchor's paint position
                // (water-rs/waterui#2097).
                if let Some(cell) = renderer.material_group_scopes.last().cloned() {
                    renderer.program().push_anchor(cell);
                }
                node.child
                    .flush(renderer, ctx, &node.env, kurbo::Affine::IDENTITY);
            }
            Self::Scroll(node) => {
                // §7.1's scroll surface: the viewport is the laid-out frame
                // grown by the extension layout computed — the surface
                // paints through the bands its frame touched, clips its
                // content there, and its own subtree owns the inset.
                let viewport_rect = safe_area::grow_rect(ctx.bounds(), node.surface.extension());
                let Some(handle) = node.handle.borrow().clone() else {
                    return;
                };
                // The keyboard-moving clearance runs before the content
                // paints and before metrics are read: while the host's
                // keyboard animation is in flight the offset follows it
                // frame by frame, so this flush paints the field already
                // clear — `begin_flush` first, metrics after (the order
                // `List`/`Table` use).
                #[cfg(any(feature = "text-field", feature = "secure-field"))]
                node.surface.begin_flush(renderer, &handle);
                let metrics = handle.metrics();
                {
                    {
                        // The content scrolls as the inner layer's
                        // `ScrollOffset` (decision 1); the viewport placement
                        // carries the same offset so the content's hit
                        // regions follow it without a re-record.
                        let offset = kurbo::Vec2::new(metrics.offset_x, metrics.offset_y);
                        let content_bounds = kurbo::Rect::new(
                            0.0,
                            0.0,
                            f64::from(node.content_size.width),
                            f64::from(node.content_size.height),
                        );
                        let content_ctx = RenderContext::new(ctx.local(), content_bounds);
                        // Publish the visible window (in content coordinates) —
                        // the viewport window grown by the same extension —
                        // so a virtualized `LazyStack` child builds the rows
                        // painted inside the extended clip, not just the ones
                        // inside the laid-out frame.
                        let horizontal =
                            node.surface.visible_span(&metrics, ScrollAxis::Horizontal);
                        let vertical = node.surface.visible_span(&metrics, ScrollAxis::Vertical);
                        let lazy_viewport = kurbo::Rect::new(
                            horizontal.start,
                            vertical.start,
                            horizontal.end,
                            vertical.end,
                        );
                        // Registered before the content so the content can be parented
                        // to it: a scroll region owns what it scrolls, and a label on
                        // the scroll view must reach the node carrying the scroll
                        // actions rather than a group beside it.
                        #[cfg(feature = "accessibility")]
                        let scroll_accessibility_node = {
                            renderer.push_accessibility_owner(&node.accessibility_identity);
                            let scroll_accessibility_node =
                                crate::widgets::scroll::register_scroll_accessibility_node(
                                    renderer,
                                    &node.env,
                                    Some(viewport_rect),
                                    &handle,
                                    metrics,
                                    node.axis,
                                );
                            renderer.pop_accessibility_owner();
                            if let Some(scroll_accessibility_node) = scroll_accessibility_node {
                                renderer.push_accessibility_parent(scroll_accessibility_node);
                            }
                            scroll_accessibility_node
                        };
                        // The wheel/trackpad target registers before the content
                        // flushes: dispatch walks the frame's targets newest-first, so
                        // a scroll region nested inside this one — registered by the
                        // child below — wins the delta until it hits its own edge.
                        crate::widgets::scroll::register_scroll_wheel_target(
                            renderer,
                            viewport_rect,
                            &handle,
                        );
                        // The scroll view's own registrations sit in its
                        // frame; only the content scrolls with the offset.
                        renderer.push_placement_scope(
                            crate::renderer::ScopeDelta::RECORD_SPACE,
                            Some(viewport_rect),
                        );
                        let viewport = renderer.current_placement();
                        viewport.set_content_offset(-offset);
                        let stretch = renderer.scroll_stretch(&handle);
                        renderer.program().begin_inner(
                            viewport_rect,
                            offset,
                            stretch,
                            Rc::clone(&viewport),
                        );
                        let world = renderer.record_world(content_ctx.local());
                        renderer.push_lazy_viewport(crate::renderer::lifecycle::LazyViewport {
                            bounds: lazy_viewport,
                            transform: world * kurbo::Affine::translate(-offset),
                        });
                        node.child
                            .flush(renderer, content_ctx, env, kurbo::Affine::IDENTITY);
                        renderer.pop_lazy_viewport("hydrolysis render tree ScrollNode");
                        #[cfg(feature = "accessibility")]
                        if scroll_accessibility_node.is_some() {
                            renderer.pop_accessibility_parent();
                        }
                        renderer.program().end_inner();
                        renderer.pop_placement_scope();
                    }
                }
                // The focused-field clearance runs after recording, over
                // the retained input targets.
                #[cfg(any(feature = "text-field", feature = "secure-field"))]
                node.surface.register_clearance(renderer, &handle);
                // The indicators ride the surface's own frame, not the
                // extended clip: they stay visible at the avoided edge.
                let mut widget_ctx = WidgetRenderContext::new(renderer, ctx, None);
                crate::widgets::draw_scroll_indicators(
                    &mut widget_ctx,
                    &node.env,
                    ctx.bounds(),
                    metrics,
                    node.axis,
                    &handle,
                    node.surface.extension(),
                );
            }
            Self::LazyStack(node) => node.flush(renderer, ctx, env),
            Self::Collection(node) => node.flush(renderer, ctx),
            Self::Widget(node) => {
                renderer.state.counters.recorded_view_contents += 1;
                renderer.push_render_owner(&node.accessibility_identity);
                // Re-render the leaf widget from its retained config so its handler
                // re-reads live signals and re-emits interaction targets + a11y at the
                // current bounds. A leaf render starts a fresh recursion depth.
                renderer.render_depth = 0;
                // The node's stored environment keeps precedence for the keys it
                // scoped at build time; the live flush environment supplies any
                // keys injected since — a compact split's leading reserve is one.
                let merged;
                let env = if node.env.identity() == env.identity() {
                    &node.env
                } else {
                    merged = node.env.layered_on(env);
                    &merged
                };
                let safe_area = node.safe_area.as_deref().cloned();
                Rc::clone(&node.behavior).render(renderer, ctx, env, safe_area);
                renderer.pop_render_owner();
            }
        }
    }
}

impl<E: crate::text::TextEngine> RenderNode<E> {
    /// Emits this subtree's accessibility nodes for the semantic walk — the
    /// same tree `flush` produces under a `RenderContext`, with no bounds, no
    /// scene writes, no layers, and no pointer/hit targets. This is the
    /// semantic runtime's pump: it walks the retained tree exactly as a flush
    /// does so the emitted structure cannot drift from what a frame would
    /// produce, and every registration goes through the no-bounds semantic
    /// path.
    #[cfg(feature = "accessibility")]
    #[cfg(hydrolysis_cherenkov)]
    pub(crate) fn emit_accessibility(&self, renderer: &mut SemanticCore<E>, env: &Environment) {
        renderer.with_reader(self.core(), ReaderPhase::Record, |renderer| {
            self.emit_accessibility_inner(renderer, env);
        });
    }

    #[cfg(feature = "accessibility")]
    #[expect(
        clippy::too_many_lines,
        reason = "the function drives one continuous scenario through the renderer; splitting it would obscure the sequence"
    )]
    #[expect(
        clippy::option_if_let_else,
        reason = "the if-let/else mirrors the control flow more clearly than the combinator chain here"
    )]
    #[cfg(hydrolysis_cherenkov)]
    fn emit_accessibility_inner(&self, renderer: &mut SemanticCore<E>, env: &Environment) {
        match self {
            // A color fill carries no semantics.
            Self::Color(_) => {}
            Self::Text(text) => {
                renderer.push_accessibility_owner(&text.accessibility_identity);
                let styled = renderer.read_signal(&text.content);
                let selectable = renderer.read_signal(&text.selectable);
                if !selectable {
                    let mut slot = text.selection_slot.borrow_mut();
                    slot.anchor = 0;
                    slot.focus = 0;
                    slot.initialized = false;
                }
                let text_node_id = TextNode::emit_accessibility(
                    renderer,
                    None,
                    &styled,
                    selectable,
                    &text.selection_slot,
                    env,
                );
                let tap_spans = styled.tap_spans();
                if !tap_spans.is_empty() {
                    let plain = styled.to_plain();
                    TextNode::emit_tap_span_accessibility(
                        renderer,
                        None,
                        tap_spans,
                        &plain,
                        env,
                        text_node_id,
                    );
                }
                renderer.pop_accessibility_owner();
            }
            Self::Container(container) => {
                renderer.push_accessibility_owner(&container.accessibility_identity);
                // As in `flush`: the claim is resolved on the env this walk
                // actually sees — an enclosing claim strips the naming
                // metadata before it reaches here.
                let container_scope = accessibility_container_child_environment(env)
                    .map(|_| renderer.begin_accessibility_container_semantic(env));
                let child_env = container.accessibility_child_env.as_ref().unwrap_or(env);
                renderer.pop_accessibility_owner();
                for child in &container.children {
                    child.emit_accessibility(renderer, child_env);
                }
                if let Some(container_scope) = container_scope {
                    renderer.push_accessibility_owner(&container.accessibility_identity);
                    renderer.end_accessibility_container(container_scope);
                    renderer.pop_accessibility_owner();
                }
            }
            // Transforms are presentation: the semantic tree keeps the child.
            Self::Opacity(node) => node.child.emit_accessibility(renderer, env),
            Self::Scale(node) => node.child.emit_accessibility(renderer, env),
            Self::Rotation(node) => node.child.emit_accessibility(renderer, env),
            Self::Offset(node) => node.child.emit_accessibility(renderer, env),
            Self::Dynamic(node) => {
                node.apply_pending_mid_pass(renderer);
                node.child.borrow().emit_accessibility(renderer, env);
            }
            Self::Retain(node) => node.child.emit_accessibility(renderer, env),
            Self::Env(node) => {
                renderer.register_modal_scope(&node.env);
                let env = renderer.accessibility_scope_walk_env(&node.env);
                node.child.emit_accessibility(renderer, &env);
            }
            Self::Wrapper(node) => {
                renderer.push_accessibility_owner(&node.accessibility_identity);
                let child_env = &node.env;
                match &node.effect {
                    WrapperEffect::GestureObserver(effect) => {
                        let claim = HydrolysisRenderer::emit_gesture_observer_accessibility(
                            renderer,
                            child_env,
                            effect,
                            &node.child,
                        );
                        // The gesture's node claimed the naming scope: the
                        // content walks under the same shielded environment a
                        // naming container hands its children, so a leaf cannot
                        // repeat the claim's role and label as a second node.
                        // A *synthesized* claim (a bare `.on_tap` with no
                        // naming scope of its own) drops the
                        // name-from-contents marker instead: the wrapped
                        // content keeps its own nodes and the claim collapses
                        // onto a lone one below, so the action lands on the
                        // node the gesture wraps rather than on a swallowed
                        // composite (water-rs/waterui#1070).
                        let content_env;
                        let walk_env = if let Some(claim) = &claim {
                            content_env = accessibility_container_child_environment(&claim.env)
                                .map_or_else(
                                    || claim.env.clone(),
                                    |mut walk_env| {
                                        if claim.synthesized {
                                            walk_env.remove::<AccessibilityNameFromContents>();
                                        }
                                        walk_env
                                    },
                                );
                            &content_env
                        } else {
                            child_env
                        };
                        // `ExcludeDescendants` belongs to the element that
                        // claims this naming scope — an observer that registers
                        // no node (a long-press, or a silenced tap) must not
                        // consume the flag, or it suppresses the inner element
                        // the flag names (water-rs/hydrolysis#266). The claim
                        // parents the content's nodes for the walk — without it
                        // they register beside the claim and the synthesized
                        // claim's single-child collapse has nothing to merge.
                        if let Some(claim) = &claim {
                            renderer.push_accessibility_parent(claim.node_id);
                        }
                        if claim.is_some()
                            && child_env
                                .get::<AccessibilityChildren>()
                                .is_some_and(AccessibilityChildren::excludes_descendants)
                        {
                            renderer.push_accessibility_suppression();
                            node.child.emit_accessibility(renderer, walk_env);
                            renderer.pop_accessibility_suppression();
                        } else {
                            node.child.emit_accessibility(renderer, walk_env);
                        }
                        if claim.is_some() {
                            renderer.pop_accessibility_parent();
                        }
                        if let Some(claim) = claim {
                            renderer.drain_claim_scope(claim.node_id, &claim.env);
                            if claim
                                .env
                                .get::<AccessibilityChildren>()
                                .is_some_and(AccessibilityChildren::combines_descendants)
                            {
                                renderer.combine_accessibility_descendants(claim.node_id);
                            } else if claim.synthesized {
                                renderer.collapse_synthesized_claim(claim.node_id);
                            }
                        }
                    }
                    WrapperEffect::Focused(value) => {
                        HydrolysisRenderer::apply_focused_semantic(renderer, value, |r| {
                            node.child.emit_accessibility(r, child_env);
                        });
                    }
                    WrapperEffect::AnimationFrame(observer) => {
                        renderer.update_animation_observer(observer, child_env, None);
                        node.child.emit_accessibility(renderer, child_env);
                    }
                    WrapperEffect::FrameRate(value) => {
                        let vote = renderer.read_signal(value.signal());
                        if let Some(rate) = vote
                            && renderer.is_frame_rate_vote_visible(child_env)
                        {
                            renderer.record_app_frame_rate_vote(rate);
                        }
                        node.child.emit_accessibility(renderer, child_env);
                    }
                    WrapperEffect::OnKeyPress(handler) => {
                        renderer.push_key_handler_scope(child_env.clone(), Rc::clone(handler));
                        node.child.emit_accessibility(renderer, child_env);
                        renderer.pop_key_handler_scope();
                    }
                    WrapperEffect::LifeCycle(effect) => {
                        // The semantic pump is this tree's frame: an appear hook
                        // fires on the first walk exactly as on the first flush.
                        node.child.emit_accessibility(renderer, child_env);
                        if let Some(hook) = effect.appear.take() {
                            hook.call();
                        }
                    }
                    WrapperEffect::Task(effect) => {
                        node.child.emit_accessibility(renderer, child_env);
                        effect.start_if_pending();
                    }
                    WrapperEffect::Sheet(effect) => {
                        let presented = renderer.read_signal(effect.sheet.is_presented());
                        let focus = renderer.hit_test.keyboard_focus.clone();
                        if renderer.popup_menu.sheet_stack.report(
                            &effect.marker,
                            &effect.sheet,
                            presented,
                            focus,
                        ) {
                            let env = sheet_modal_environment(child_env, &effect.sheet);
                            renderer.register_modal_scope(&env);
                            let mut slot = effect.content.borrow_mut();
                            let layer = slot
                                .get_or_insert_with(|| (effect.build_layer)(SheetLook::default()));
                            layer.emit_accessibility(renderer, &env);
                        } else {
                            *effect.content.borrow_mut() = None;
                            node.child.emit_accessibility(renderer, child_env);
                        }
                    }
                    #[cfg(waterui_feature = "dialog")]
                    WrapperEffect::Dialog(effect) => {
                        // The walk reports to the same dialog stack the
                        // rendered flush does. The dialog on screen emits its
                        // modal layer in place of the child; publication then
                        // keeps that layer's modal node alone under the
                        // window, so everything beneath is inert.
                        let presented = renderer.read_signal(effect.dialog.is_presented());
                        let focus = renderer.hit_test.keyboard_focus.clone();
                        if renderer.popup_menu.dialog_stack.report(
                            &effect.marker,
                            &effect.dialog,
                            presented,
                            focus,
                        ) {
                            let env = dialog_modal_environment(child_env, &effect.dialog);
                            renderer.register_modal_scope(&env);
                            let mut slot = effect.content.borrow_mut();
                            let layer = slot
                                .get_or_insert_with(|| (effect.build_layer)(DialogLook::default()));
                            layer.emit_accessibility(renderer, &env);
                        } else {
                            node.child.emit_accessibility(renderer, child_env);
                        }
                    }
                    #[cfg(waterui_feature = "snackbar")]
                    WrapperEffect::SnackbarHost(effect) => {
                        node.child.emit_accessibility(renderer, child_env);
                        effect.emit_accessibility(renderer, child_env);
                    }
                    WrapperEffect::Transition(declaration) => {
                        declaration.report_unowned();
                        node.child.emit_accessibility(renderer, child_env);
                    }
                    _ => node.child.emit_accessibility(renderer, child_env),
                }
                renderer.pop_accessibility_owner();
            }
            #[cfg(hydrolysis_canvas)]
            Self::Canvas(node) => {
                let (content_label, content_value, wants_input) = {
                    let rt = node.runtime.borrow();
                    (
                        rt.view.label().snapshot().map(|s| s.to_string()),
                        rt.view.value().snapshot().map(|s| s.to_string()),
                        rt.view.wants_input_events(),
                    )
                };
                renderer.push_accessibility_owner(&node.accessibility_identity);
                let focus_node = {
                    let rt = node.runtime.borrow();
                    emit_canvas_accessibility(
                        renderer,
                        None,
                        env,
                        &rt.view,
                        content_label,
                        content_value,
                        wants_input,
                    )
                };
                renderer.pop_accessibility_owner();
                if wants_input {
                    renderer.register_surface_input_target(
                        kurbo::Rect::ZERO,
                        env,
                        Rc::clone(&node.runtime),
                        focus_node,
                    );
                }
            }
            #[cfg(hydrolysis_shader_paint)]
            Self::ShaderPaint(node) => {
                let (content_label, content_value) = {
                    let rt = node.runtime.borrow();
                    (
                        rt.scene.label().snapshot().map(|s| s.to_string()),
                        rt.scene.value().snapshot().map(|s| s.to_string()),
                    )
                };
                renderer.push_accessibility_owner(&node.accessibility_identity);
                let _ = emit_graphics_image_accessibility(
                    renderer,
                    None,
                    env,
                    content_label,
                    content_value,
                    false,
                );
                renderer.pop_accessibility_owner();
            }
            #[cfg(hydrolysis_gpu)]
            Self::GpuContent(node) => {
                emit_hosted_gpu_accessibility(
                    renderer,
                    env,
                    &node.accessibility_identity,
                    &node.runtime,
                );
            }
            #[cfg(hydrolysis_gpu)]
            Self::ExternalFrame(node) => {
                emit_hosted_gpu_accessibility(
                    renderer,
                    env,
                    &node.accessibility_identity,
                    &node.runtime,
                );
            }
            // The filter is a paint concern: the semantic tree keeps the
            // child exactly as it emits on its own.
            #[cfg(waterui_feature = "effects")]
            Self::Filtered(node) => {
                node.child.emit_accessibility(renderer, &node.env);
            }
            // The slot fill is a paint marker: the semantic tree keeps the child.
            Self::Fill(node) => node.child.emit_accessibility(renderer, env),
            Self::Scroll(node) => {
                // The semantic scroll domain is unbounded — there is no layout
                // to measure content against — so scroll actions move the
                // bound offset freely and `scroll_y_max` reports infinity.
                let handle = {
                    let mut slot = node.handle.borrow_mut();
                    let handle = if let Some(handle) = slot.as_mut() {
                        handle.rebind(
                            node.axis,
                            0.0,
                            0.0,
                            f64::INFINITY,
                            f64::INFINITY,
                            (0.0, 0.0),
                            // The semantic domain is not real geometry: the
                            // painted pass's position report stays attached
                            // and is reported against its own extents.
                            None,
                        )
                    } else {
                        ScrollHandle::new(
                            node.axis,
                            0.0,
                            0.0,
                            f64::INFINITY,
                            f64::INFINITY,
                            node.offset.clone(),
                        )
                    };
                    *slot = Some(handle.clone());
                    handle
                };
                let metrics = handle.metrics();
                apply_scroll_node_controller(node, renderer, &handle, false);
                renderer.push_accessibility_owner(&node.accessibility_identity);
                let scroll_accessibility_node =
                    crate::widgets::scroll::register_scroll_accessibility_node(
                        renderer, &node.env, None, &handle, metrics, node.axis,
                    );
                renderer.pop_accessibility_owner();
                if let Some(scroll_accessibility_node) = scroll_accessibility_node {
                    renderer.push_accessibility_parent(scroll_accessibility_node);
                }
                node.child.emit_accessibility(renderer, env);
                if scroll_accessibility_node.is_some() {
                    renderer.pop_accessibility_parent();
                }
            }
            Self::LazyStack(node) => node.emit_accessibility(renderer),
            Self::Collection(node) => node.emit_accessibility(renderer),
            Self::Widget(node) => {
                renderer.push_accessibility_owner(&node.accessibility_identity);
                let merged;
                let env = if node.env.identity() == env.identity() {
                    &node.env
                } else {
                    merged = node.env.layered_on(env);
                    &merged
                };
                Rc::clone(&node.behavior).emit_accessibility(renderer, env);
                renderer.pop_accessibility_owner();
            }
        }
    }
}

/// Records a transform wrapper: its frame layer follows `motion` — about
/// `anchor`'s point in the wrapper's bounds, when the motion turns or
/// scales — and the child records at rest in the frame. `slots` names each
/// of the motion's axes for the animation controller, in
/// [`LayerMotion::motions`] order.
#[expect(
    clippy::too_many_arguments,
    reason = "a wrapper's context, environment, core, motion, anchor, child and slots are independent inputs"
)]
fn flush_transform_wrapper<E: crate::text::TextEngine, const SLOTS: usize>(
    renderer: &mut HydrolysisRenderer<E>,
    ctx: RenderContext,
    env: &Environment,
    core: &NodeCore<E>,
    motion: &Rc<mount::motion::LayerMotion>,
    anchor: Option<waterui_shape::style::Anchor>,
    child: &RenderNode<E>,
    slots: [usize; SLOTS],
) {
    if let Some(anchor) = anchor {
        let pivot = anchor_point(ctx.bounds(), anchor);
        motion.set_pivot(kurbo::Vec2::new(pivot.x, pivot.y));
    }
    for (axis, slot) in motion.motions().zip(slots) {
        renderer.bind_motion(axis, &core.cell, slot);
    }
    renderer.program().program_mut().motion = Some(Rc::clone(motion));
    child.flush(renderer, ctx, env, kurbo::Affine::IDENTITY);
}

#[cfg(feature = "navigation")]
fn flush_navigation_transition_element<E: crate::text::TextEngine>(
    renderer: &mut HydrolysisRenderer<E>,
    ctx: RenderContext,
    env: &Environment,
    child: &RenderNode<E>,
    source: bool,
    id: RawId,
) {
    renderer.note_navigation_element(source, id, ctx.bounds());
    child.flush(renderer, ctx, env, kurbo::Affine::IDENTITY);
}

/// Records a GPU-backed leaf's per-flush semantics — a `GpuView`'s
/// or an `ExternalFrameView`'s: the accessibility node, read off the view
/// every flush, and, when the view takes input, the input target that
/// routes pointer, keyboard and IME events landing on its bounds to it.
#[cfg(hydrolysis_gpu)]
fn record_hosted_gpu<E, R>(
    renderer: &mut HydrolysisRenderer<E>,
    ctx: RenderContext,
    env: &Environment,
    identity: &Rc<()>,
    runtime: &Rc<core::cell::RefCell<R>>,
) where
    E: crate::text::TextEngine,
    R: crate::gpu_view::HostedGpuView + crate::renderer::SurfaceInputReceiver + 'static,
{
    renderer.state.counters.recorded_view_contents += 1;
    let (label, value, wants_input) = runtime.borrow().semantics();
    renderer.push_render_owner(identity);
    #[cfg(feature = "accessibility")]
    let focus_node =
        emit_graphics_image_accessibility(renderer, Some(ctx), env, label, value, wants_input);
    #[cfg(not(feature = "accessibility"))]
    emit_graphics_image_accessibility(renderer, Some(ctx), env, label, value, wants_input);
    renderer.pop_render_owner();
    // The HWUI painter hosts the view in a platform surface of its own,
    // placed like any other platform view.
    #[cfg(hydrolysis_hwui_gpu)]
    {
        let (table, placement) = runtime.borrow().placement();
        renderer.register_platform_view_placement(ctx.bounds(), table, placement);
    }
    if wants_input {
        renderer.register_surface_input_target(
            ctx.bounds(),
            env,
            Rc::clone(runtime),
            #[cfg(feature = "accessibility")]
            focus_node,
        );
    }
}

/// The semantic walk's counterpart of [`record_hosted_gpu`]: the same
/// accessibility node, and the same input target as a focus-bookkeeping
/// slot — there is no layout to bound it, so it is not a hit rect.
#[cfg(all(hydrolysis_cherenkov, hydrolysis_gpu, feature = "accessibility"))]
fn emit_hosted_gpu_accessibility<E, R>(
    renderer: &mut SemanticCore<E>,
    env: &Environment,
    identity: &Rc<()>,
    runtime: &Rc<core::cell::RefCell<R>>,
) where
    E: crate::text::TextEngine,
    R: crate::gpu_view::HostedGpuView + crate::renderer::SurfaceInputReceiver + 'static,
{
    let (label, value, wants_input) = runtime.borrow().semantics();
    renderer.push_accessibility_owner(identity);
    let focus_node =
        emit_graphics_image_accessibility(renderer, None, env, label, value, wants_input);
    renderer.pop_accessibility_owner();
    if wants_input {
        renderer.register_surface_input_target(
            kurbo::Rect::ZERO,
            env,
            Rc::clone(runtime),
            focus_node,
        );
    }
}
