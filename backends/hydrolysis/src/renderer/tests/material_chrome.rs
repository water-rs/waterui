//! `Recorder::backdrop_material` → `ChromeMaterial` member layers
//! (water-rs/waterui#1788): `draw_context` records layered, splits the
//! recording at each material into scene segments, and mounts the material
//! as a member layer between them — with its ancestry wrappers, the chrome
//! transform, the live clip and the live backdrop sample — keyed into
//! `(scope, class, canvas)` groups for `Solo` and `Shared` classes. The
//! group is built on its first visible member, rebuilt on a display-scale
//! change, and released at the commit of the first frame with no member.
//! An unregistered key panics at install; a CPU engine panics on attach
//! with a non-empty registry; a rejected source panics naming the key.

use std::rc::{Rc, Weak};
use std::time::Duration;

use waterui_core::Binding;

use cherenkov_record::{
    BackdropEffect, BackdropSample, BackdropShaderSource, CaptureClass, CaptureLevels,
    CaptureScale, ContainerRecipe, GroupMember, Live, MaterialCapture, MaterialEffect,
    MaterialGrouping, MaterialRegistry, MaterialShader, OuterExtent, ShapeData, UnionSmoothing,
};
use kurbo::{Affine, Rect, RoundedRect, Shape as _};
use nami::SignalExt as _;
use waterui::FilterViewExt as _;
use waterui::ViewExt as _;
use waterui::gesture::{TapEvent, TapGesture};
use waterui::graphics::Color;
use waterui::interaction::InteractionState;
use waterui_core::handler::AnyViewBuilder;
use waterui_core::{AnyView, Environment};

use super::mirror::{mirror_engine, no_shader_mount};
use super::{
    ChromeDraw, ChromePlan, MinimalTestTheme, pumped_test_environment, swap_host_surface,
    test_renderer_with_theme,
};
use crate::HeadlessRuntime;
use crate::platform::{InputEvent, PointerButton, PointerKind};
use crate::renderer::mount::backdrop::{BackdropScope, Unbound};
use crate::renderer::mount::target::{attach_material_shaders, recording_scale_of};
use crate::theme::{
    Backdrop, Chrome, CornerShape, Corners, Custom, Driven, FocusIndicator, Inputs, PressFeedback,
    Surface,
};

/// The window, in points.
pub(super) const WIDTH: u32 = 160;
pub(super) const HEIGHT: u32 = 120;
/// Device pixels per point.
const DISPLAY_SCALE: f64 = 2.0;

pub(super) const GLASS_SHADER: MaterialShader = MaterialShader::new(0);
const OTHER_SHADER: MaterialShader = MaterialShader::new(1);
pub(super) const GLASS: CaptureClass = CaptureClass::new(0);
const FLAT: CaptureClass = CaptureClass::new(1);
const UNION_GLASS: CaptureClass = CaptureClass::new(2);
/// `UNION_GLASS`'s logical smoothing, in points.
const UNION_SMOOTHING: f32 = 12.0;

/// A tint shader that samples the backdrop — the smallest valid
/// `backdrop_effect` for an engine registration.
const TINT_WGSL: &str = "fn backdrop_effect(px: BackdropPixel, params: array<vec4<f32>, 16>) -> vec4<f32> { return backdrop_sample(px.p) + params[0]; }\n";

/// The chrome test plan: `GLASS` groups `Shared`, `FLAT` is `Solo`, and two
/// registered shaders.
pub(super) fn glass_plan(draws: Vec<ChromeDraw>) -> ChromePlan {
    ChromePlan {
        shaders: vec![
            (GLASS_SHADER, BackdropShaderSource::wgsl(TINT_WGSL)),
            (OTHER_SHADER, BackdropShaderSource::wgsl(TINT_WGSL)),
        ],
        containers: Vec::new(),
        captures: vec![
            (
                GLASS,
                MaterialCapture {
                    scale: CaptureScale::new(0.5).expect("0.5 is a valid capture scale"),
                    levels: CaptureLevels::new(2).expect("2 is a valid level count"),
                    pyramid: cherenkov::CapturePyramid::Box,
                    grouping: MaterialGrouping::Shared,
                    blend_space: cherenkov::BlendSpace::Linear,
                },
            ),
            (
                FLAT,
                MaterialCapture {
                    scale: CaptureScale::new(0.5).expect("0.5 is a valid capture scale"),
                    levels: CaptureLevels::ONE,
                    pyramid: cherenkov::CapturePyramid::Box,
                    grouping: MaterialGrouping::Solo,
                    blend_space: cherenkov::BlendSpace::Linear,
                },
            ),
        ],
        draws,
        fills: Vec::new(),
    }
}

/// The chrome test plan with `UNION_GLASS` — a `Union { smoothing }` class —
/// registered beside `GLASS` and `FLAT`.
fn union_plan(draws: Vec<ChromeDraw>) -> ChromePlan {
    let mut plan = glass_plan(draws);
    plan.captures.push((
        UNION_GLASS,
        MaterialCapture {
            scale: CaptureScale::new(0.5).expect("0.5 is a valid capture scale"),
            levels: CaptureLevels::ONE,
            pyramid: cherenkov::CapturePyramid::Box,
            grouping: MaterialGrouping::Union {
                smoothing: UnionSmoothing::new(UNION_SMOOTHING)
                    .expect("the test smoothing is valid"),
            },
            blend_space: cherenkov::BlendSpace::Linear,
        },
    ));
    plan
}

/// The rect every fixed-shape material in this file draws.
fn chrome_rect() -> RoundedRect {
    RoundedRect::from_rect(Rect::new(2.0, 3.0, 10.0, 11.0), 4.0)
}

/// A fixed rounded-rect material of `class` under `shader`, with `uniforms`.
fn chrome_draw(class: CaptureClass, shader: MaterialShader, uniforms: Vec<f32>) -> ChromeDraw {
    ChromeDraw {
        shape: Live::from(chrome_rect()).into_shared(),
        shader,
        capture: class,
        effect: Live::from(MaterialEffect::new(uniforms)).into_shared(),
    }
}

/// A tappable colour: the plan's chrome realizes on it, so its custom part
/// records the plan's materials.
fn tap_color(hex: &str) -> AnyView {
    AnyView::new(Color::srgb_hex(hex).gesture(TapGesture::new(), |_: TapEvent| {}))
}

fn tap_view() -> AnyView {
    tap_color("#3F3F46")
}

/// A tappable view that paints nothing itself, so the chrome beneath its
/// content is what a pixel test sees.
fn clear_tap() -> AnyView {
    AnyView::new(Color::transparent().gesture(TapGesture::new(), |_: TapEvent| {}))
}

/// An environment presenting every tappable view with `plan`'s chrome.
fn chrome_env(plan: &ChromePlan) -> Environment {
    let mut env = pumped_test_environment();
    env.install(plan.chrome());
    env
}

/// `view` pumped once at `scale` under `theme`'s chrome plan — the GPU mount.
fn rendered(
    view: impl Fn() -> waterui_core::AnyView + 'static,
    theme: MinimalTestTheme,
    scale: f64,
) -> HeadlessRuntime {
    let builder = AnyViewBuilder::<waterui_core::AnyView>::new(view);
    let env = chrome_env(&theme.chrome);
    let mut runtime =
        HeadlessRuntime::new_for_tests(env, builder, WIDTH, HEIGHT, theme).with_scale_factor(scale);
    let _ = runtime.pump_snapshot();
    runtime
}

/// The chrome member layers the window mounted, in `visit` order.
pub(super) fn chrome_layers(runtime: &HeadlessRuntime) -> Vec<cherenkov::LayerId> {
    use crate::renderer::mount::layers::{LayerVisitor, visit};
    struct Members(Vec<cherenkov::LayerId>);
    impl<E: crate::text::TextEngine> LayerVisitor<E> for Members {
        fn node(
            &mut self,
            layers: &crate::renderer::mount::layers::NodeLayers<E>,
            _world: kurbo::Affine,
            _alphas: &[f32],
        ) {
            self.0
                .extend(layers.chrome_members().into_iter().map(|(_, id)| id));
        }
    }
    let mut members = Members(Vec::new());
    visit(&runtime.renderer().mount_roots(), &mut members);
    members.0
}

/// The same walk over the mirror mount.
pub(super) fn mirror_chrome_layers<E: crate::text::TextEngine>(
    renderer: &crate::renderer::HydrolysisRenderer<E>,
) -> Vec<cherenkov::LayerId> {
    use crate::renderer::mount::layers::{LayerVisitor, visit};
    struct Members(Vec<cherenkov::LayerId>);
    impl<E: crate::text::TextEngine> LayerVisitor<E> for Members {
        fn node(
            &mut self,
            layers: &crate::renderer::mount::layers::NodeLayers<E>,
            _world: kurbo::Affine,
            _alphas: &[f32],
        ) {
            self.0
                .extend(layers.chrome_members().into_iter().map(|(_, id)| id));
        }
    }
    let mut members = Members(Vec::new());
    visit(&renderer.mount_roots(), &mut members);
    members.0
}

/// The mount's cells whose staged program records chrome members, in
/// mount order — the cells a partial commit can stage independently.
fn chrome_cells<E: crate::text::TextEngine>(
    renderer: &crate::renderer::HydrolysisRenderer<E>,
) -> Vec<Rc<crate::renderer::NodeCell<E>>> {
    fn has_chrome<E: crate::text::TextEngine>(
        items: &[crate::renderer::mount::program::Item<E>],
    ) -> bool {
        items.iter().any(|item| match item {
            crate::renderer::mount::program::Item::Chrome(_) => true,
            crate::renderer::mount::program::Item::Scope { items, .. } => has_chrome(items),
            _ => false,
        })
    }
    fn walk<E: crate::text::TextEngine>(
        cell: &Rc<crate::renderer::NodeCell<E>>,
        out: &mut Vec<Rc<crate::renderer::NodeCell<E>>>,
    ) {
        let retained = cell.retained();
        if retained
            .pending
            .borrow()
            .as_ref()
            .is_some_and(|program| has_chrome(&program.items))
        {
            out.push(Rc::clone(cell));
        }
        let mut children = Vec::new();
        cell.children(&mut children);
        for child in children {
            walk(&child, out);
        }
    }
    let mut cells = Vec::new();
    for root in renderer.mount_roots() {
        walk(&root, &mut cells);
    }
    cells
}

/// The window's chrome group table on the GPU mount.
pub(super) fn chrome_mount(
    runtime: &HeadlessRuntime,
) -> &crate::renderer::mount::backdrop::ChromeBackdropGroups<
    cherenkov::BackdropGroup,
    cherenkov::BackdropShader,
    crate::text::ParleyEngine,
> {
    super::window_mount(runtime).chrome_groups()
}

/// The shared group `member` samples — `None` while it holds no membership.
pub(super) fn member_group(
    runtime: &HeadlessRuntime,
    member: cherenkov::LayerId,
) -> cherenkov::BackdropId {
    chrome_mount(runtime)
        .chrome_group(member)
        .expect("the member holds a group membership")
        .id()
}

/// One frame through the mirror mount under `plan`'s chrome — `view` only
/// matters on the first.
fn mirror_frame(
    renderer: &mut crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine>,
    plan: &ChromePlan,
    view: waterui_core::AnyView,
) {
    mirror_frame_in(renderer, &chrome_env(plan), view);
}

/// One frame through the mirror mount in `env`.
pub(super) fn mirror_frame_in(
    renderer: &mut crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine>,
    env: &Environment,
    view: waterui_core::AnyView,
) {
    renderer.reset_scene();
    renderer.begin_rebuild_frame();
    renderer.capture_window_tree(
        view,
        env,
        Rect::new(0.0, 0.0, f64::from(WIDTH), f64::from(HEIGHT)),
        Affine::IDENTITY,
        Affine::IDENTITY,
    );
    renderer.finish_rebuild_frame();
    renderer.commit_mirror();
}

/// One frame through the mirror mount at `scale` device pixels per point.
fn mirror_frame_at(
    renderer: &mut crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine>,
    plan: &ChromePlan,
    view: waterui_core::AnyView,
    scale: f64,
) {
    let env = chrome_env(plan);
    renderer.reset_scene();
    renderer.begin_rebuild_frame();
    renderer.capture_window_tree(
        view,
        &env,
        Rect::new(0.0, 0.0, f64::from(WIDTH), f64::from(HEIGHT)),
        Affine::IDENTITY,
        Affine::IDENTITY,
    );
    renderer.finish_rebuild_frame();
    renderer.commit_mirror_at(scale);
}

/// `view` mirrored under `theme`'s chrome plan.
fn mirrored(
    view: impl waterui_core::View,
    theme: MinimalTestTheme,
) -> crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine> {
    let plan = theme.chrome.clone();
    let mut renderer = test_renderer_with_theme(theme);
    mirror_frame(&mut renderer, &plan, waterui_core::AnyView::new(view));
    renderer
}

/// The layer `id`'s committed node in the mirror.
pub(super) fn mirrored_node(
    renderer: &crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine>,
    id: cherenkov::LayerId,
) -> std::cell::Ref<'_, cherenkov::LayerNode> {
    renderer
        .mirror()
        .ancestry(id)
        .pop()
        .expect("the member is mounted")
}

/// Two `GLASS` members at the same bounds inside `.material_group()`.
fn grouped_pair() -> impl Fn() -> waterui_core::AnyView {
    move || {
        waterui_core::AnyView::new(
            waterui_layout::stack::zstack((tap_color("#18181B"), tap_color("#27272A")))
                .material_group(),
        )
    }
}

/// Two `GLASS` members at the same bounds with no group.
fn ungrouped_pair() -> impl Fn() -> waterui_core::AnyView {
    move || {
        waterui_core::AnyView::new(waterui_layout::stack::zstack((
            tap_color("#18181B"),
            tap_color("#27272A"),
        )))
    }
}

/// The member layers commit as children of their node's frame layer, in
/// the order the layered recording split the node's scene — a member's
/// ordinal is its material's position in the node's own paint sequence.
#[test]
fn a_chrome_member_mounts_between_the_scene_segments_it_split() {
    let theme = MinimalTestTheme {
        chrome: ChromePlan {
            draws: vec![
                chrome_draw(GLASS, GLASS_SHADER, vec![]),
                chrome_draw(FLAT, GLASS_SHADER, vec![]),
            ],
            ..glass_plan(vec![])
        },
        ..Default::default()
    };
    let renderer = mirrored(tap_view, theme);
    let members = mirror_chrome_layers(&renderer);
    assert_eq!(members.len(), 2, "each material mounts its member layer");
    let siblings = renderer.mirror().siblings(members[0]);
    assert!(
        siblings.contains(&members[1]),
        "both members are children of the node's frame layer",
    );
    let first = siblings
        .iter()
        .position(|child| *child == members[0])
        .expect("the first member is committed");
    let second = siblings
        .iter()
        .position(|child| *child == members[1])
        .expect("the second member is committed");
    assert!(
        first < second,
        "the members mount in the order their materials split the scene",
    );
    assert_eq!(
        renderer.mirror().ancestry(members[0]).len(),
        renderer.mirror().ancestry(members[1]).len(),
        "siblings share their node's frame layer",
    );
}

/// The member binds the recorded clip, the chrome transform and the live
/// backdrop sample — the group's id and the effect's shader + uniforms.
#[test]
fn a_member_binds_clip_transform_shader_and_uniforms() {
    let uniforms = vec![0.25, 0.5, 0.75, 1.0];
    let renderer = mirrored(
        tap_view(),
        MinimalTestTheme {
            chrome: glass_plan(vec![chrome_draw(GLASS, GLASS_SHADER, uniforms.clone())]),
            ..Default::default()
        },
    );
    let member = mirror_chrome_layers(&renderer)[0];
    let node = mirrored_node(&renderer, member);
    assert_eq!(
        node.clip.as_ref().map(ShapeData::bounds),
        Some(chrome_rect().bounding_box()),
        "the member's clip is the recorded shape",
    );
    let sample = node
        .backdrop
        .as_ref()
        .expect("the member binds a backdrop sample");
    let Some(BackdropEffect::Shader(effect)) = sample.effect() else {
        panic!("the member's effect is the shader effect it recorded")
    };
    assert_eq!(
        effect.uniforms, uniforms,
        "the member binds the live effect"
    );
    let shader = renderer
        .mirror()
        .materials()
        .shaders
        .get(&GLASS_SHADER)
        .expect("the mirror's terms carry the registered shader");
    assert_eq!(
        effect.shader,
        shader.id(),
        "the effect names the shader's engine handle",
    );
}

/// The recorded `GLASS` backdrop material the scope-space tests mount
/// inside their scopes.
fn glass_material() -> cherenkov_record::BackdropMaterial {
    let draw = chrome_draw(GLASS, GLASS_SHADER, Vec::new());
    cherenkov_record::Content::record_layered(
        &cherenkov_record::LayoutSize::new(),
        cherenkov_record::MaterialScope::SOLO,
        |recorder| {
            recorder.backdrop_material(
                draw.shape.clone(),
                draw.shader,
                draw.capture,
                draw.effect.clone(),
            );
        },
    )
    .runs
    .into_iter()
    .next()
    .expect("the layered record carries the one material")
    .material
}

/// A fresh program builder bound to `clock`'s placements.
fn scope_program_builder(
    clock: &Rc<crate::renderer::mount::PlacementClock>,
) -> crate::renderer::mount::ProgramBuilder<crate::text::ParleyEngine> {
    use crate::renderer::FrameSignals;
    use crate::renderer::mount::{NodeCell, Placement, ProgramBuilder};

    ProgramBuilder::new(NodeCell::new(
        FrameSignals::new(std::time::Instant::now()),
        Placement::new(clock),
    ))
}

/// A member recorded inside a transformed scope draws in the scope layer's
/// space: `close_scope` re-expresses the member's transform through
/// `origin.inverse()`, the same conversion runs and live items get —
/// otherwise the member mounts under the scope layer with the node's space
/// still in its transform and the scope transform reaches it twice
/// (water-rs/waterui#2894).
#[test]
fn a_member_in_a_transformed_scope_draws_in_the_scopes_space() {
    use crate::renderer::mount::program::Item;
    use crate::renderer::mount::{Placement, PlacementClock, ScopeKey, ScopeLive, ScopeProps};

    let clock = PlacementClock::new();
    let mut builder = scope_program_builder(&clock);
    builder.open_scope(
        ScopeKey {
            role: "transition",
            item: 0,
        },
        ScopeProps {
            transform: Affine::translate((30.0, 40.0)),
            clip: None,
            alpha: 1.0,
            blend: cherenkov_record::BlendMode::Normal,
            blend_space: None,
            live: ScopeLive::NONE,
        },
        Placement::new(&clock),
    );
    builder.push_chrome(glass_material(), Affine::translate((5.0, 6.0)), true);
    builder.close_scope();
    let program = builder.finish();
    let [Item::Scope { items, .. }] = program.items.as_slice() else {
        panic!("the record is the one scope")
    };
    let [Item::Chrome(chrome)] = items.as_slice() else {
        panic!("the scope holds the one member")
    };
    assert_eq!(
        chrome.transform,
        Affine::translate((-25.0, -34.0)),
        "the member's transform is in the scope layer's space — the scope transform applies once"
    );
}

/// A scope nested inside a transformed scope mounts correctly without
/// `close_scope` touching it. `open_scope` callers supply
/// `props.transform` in the *enclosing* scope's space (the contract
/// `open_scope_with` documents — unlike `Run`/`Live`/`Chrome` items,
/// which record in the node's space), and `props.clip` in the scope's
/// own space, so the nested `Item::Scope` is already re-expressed at
/// open time. The assertions mount the way `lower_scope` does — the
/// inner layer's transform applied under the outer layer — and the
/// composed result must land the content at its recorded position, each
/// transform applied once.
#[test]
fn a_nested_scope_mounts_with_each_transform_applied_once() {
    use crate::renderer::mount::program::Item;
    use crate::renderer::mount::{Placement, PlacementClock, ScopeKey, ScopeLive, ScopeProps};

    let outer = Affine::translate((30.0, 40.0));
    let inner = Affine::translate((5.0, 6.0));
    let recorded = Affine::translate((2.0, 3.0));
    // What `open_scope_with` stores: the clip converted into the scope's
    // own space at open time.
    let clip = ShapeData::Rect(kurbo::Rect::new(0.0, 0.0, 10.0, 10.0));

    let clock = PlacementClock::new();
    let mut builder = scope_program_builder(&clock);
    builder.open_scope(
        ScopeKey {
            role: "outer",
            item: 0,
        },
        ScopeProps {
            transform: outer,
            clip: None,
            alpha: 1.0,
            blend: cherenkov_record::BlendMode::Normal,
            blend_space: None,
            live: ScopeLive::NONE,
        },
        Placement::new(&clock),
    );
    builder.open_scope(
        ScopeKey {
            role: "inner",
            item: 1,
        },
        ScopeProps {
            transform: inner,
            clip: Some(clip.clone()),
            alpha: 1.0,
            blend: cherenkov_record::BlendMode::Normal,
            blend_space: None,
            live: ScopeLive::NONE,
        },
        Placement::new(&clock),
    );
    builder.push_chrome(glass_material(), recorded, true);
    builder.close_scope();
    builder.close_scope();
    let program = builder.finish();

    let [
        Item::Scope {
            props: outer_props,
            items,
            ..
        },
    ] = program.items.as_slice()
    else {
        panic!("the record is the one outer scope")
    };
    assert_eq!(outer_props.transform, outer);
    let [
        Item::Scope {
            props: inner_props,
            items,
            ..
        },
    ] = items.as_slice()
    else {
        panic!("the outer scope holds the one inner scope")
    };
    assert_eq!(
        inner_props.transform, inner,
        "the nested scope's transform is already in the enclosing scope's space —          converting it through `into_scope` would apply the outer transform twice"
    );
    assert_eq!(
        inner_props.clip.as_ref(),
        Some(&clip),
        "the nested scope's clip is already in its own space"
    );
    let [Item::Chrome(chrome)] = items.as_slice() else {
        panic!("the inner scope holds the one member")
    };
    // The inner `close_scope` converted the member by the composed
    // origin's inverse, (outer * inner)^-1.
    assert_eq!(
        chrome.transform,
        (outer * inner).inverse() * recorded,
        "items inside the nested scope land in the inner layer's space"
    );
    // Mounted: the inner layer's transform applies under the outer
    // layer — every transform applied exactly once.
    assert_eq!(
        outer * inner_props.transform * chrome.transform,
        recorded,
        "the composed mount lands the member at its recorded position"
    );
}

/// A re-flush of the same program rebinds the recorded terms onto the same
/// member layer and the same group — no new layer, group or capture.
#[test]
fn a_reflush_reuses_the_member_and_its_group() {
    let plan = glass_plan(vec![chrome_draw(GLASS, GLASS_SHADER, vec![])]);
    let mut renderer = test_renderer_with_theme(MinimalTestTheme {
        chrome: plan.clone(),
        ..Default::default()
    });
    mirror_frame(&mut renderer, &plan, tap_view());
    let before = mirror_chrome_layers(&renderer);
    let group_before = mirrored_node(&renderer, before[0])
        .backdrop
        .as_ref()
        .expect("the member binds a sample")
        .group();
    mirror_frame(&mut renderer, &plan, tap_view());
    let after = mirror_chrome_layers(&renderer);
    assert_eq!(before, after, "the re-flush reuses the member layer");
    let group_after = mirrored_node(&renderer, after[0])
        .backdrop
        .as_ref()
        .expect("the member binds a sample")
        .group();
    assert_eq!(group_before, group_after, "the re-flush reuses the group");
}

/// A signal-driven shape rebinds the member's clip with no flush — the
/// member layer and its group stay.
#[test]
fn a_signal_shape_change_needs_no_flush() {
    let shape = nami::binding(chrome_rect());
    let renderer = mirrored(
        tap_view(),
        MinimalTestTheme {
            chrome: glass_plan(vec![ChromeDraw {
                shape: Live::from(shape.map(|rect| rect)).into_shared(),
                shader: GLASS_SHADER,
                capture: GLASS,
                effect: Live::from(MaterialEffect::new(vec![])).into_shared(),
            }]),
            ..Default::default()
        },
    );
    let member = mirror_chrome_layers(&renderer)[0];
    let group_before = mirrored_node(&renderer, member)
        .backdrop
        .as_ref()
        .expect("the member binds a sample")
        .group();
    shape.set(RoundedRect::from_rect(
        Rect::new(0.0, 0.0, 40.0, 40.0),
        12.0,
    ));
    let node = mirrored_node(&renderer, member);
    assert_eq!(
        node.clip.as_ref().map(ShapeData::bounds),
        Some(Rect::new(0.0, 0.0, 40.0, 40.0)),
        "the signal's new shape reaches the member's clip with no flush",
    );
    assert_eq!(
        node.backdrop
            .as_ref()
            .expect("the member binds a sample")
            .group(),
        group_before,
        "the shape change kept the group",
    );
}

/// A remount re-lowers the cached program: the member's clip rebinds
/// from the shape signal's value now, not the value the recording stored
/// (water-rs/waterui#1788).
#[test]
fn a_remount_rebinds_the_clip_from_the_shapes_value_now() {
    let shape = nami::binding(chrome_rect());
    let mut renderer = mirrored(
        tap_view(),
        MinimalTestTheme {
            chrome: glass_plan(vec![ChromeDraw {
                shape: Live::from(shape.map(|rect| rect)).into_shared(),
                shader: GLASS_SHADER,
                capture: GLASS,
                effect: Live::from(MaterialEffect::new(vec![])).into_shared(),
            }]),
            ..Default::default()
        },
    );
    let moved = Rect::new(0.0, 0.0, 40.0, 40.0);
    shape.set(RoundedRect::from_rect(moved, 12.0));

    renderer.remount_mirror();
    renderer.commit_mirror();
    let member = mirror_chrome_layers(&renderer)[0];
    assert_eq!(
        mirrored_node(&renderer, member)
            .clip
            .as_ref()
            .map(ShapeData::bounds),
        Some(moved),
        "the remounted member's clip starts from the shape's value now",
    );
}

/// A press keeps the chrome's member on the same layer and the same group —
/// no new layer, group or capture.
#[test]
fn a_press_keeps_the_same_member_and_group() {
    let runtime_theme = MinimalTestTheme {
        chrome: glass_plan(vec![chrome_draw(
            GLASS,
            GLASS_SHADER,
            vec![0.5, 0.0, 0.0, 0.0],
        )]),
        ..Default::default()
    };
    let mut runtime = rendered(tap_view, runtime_theme, DISPLAY_SCALE);
    let before = chrome_layers(&runtime);
    let group_before = member_group(&runtime, before[0]);
    runtime.push_input_event(InputEvent::PointerDown {
        id: 9,
        kind: PointerKind::Mouse,
        x: 80.0, // WIDTH / 2
        y: 60.0, // HEIGHT / 2
        button: PointerButton::Primary,
    });
    let _ = runtime.pump(false);
    let after = chrome_layers(&runtime);
    assert_eq!(before, after, "the press rebinds the same member layer");
    assert_eq!(
        member_group(&runtime, after[0]),
        group_before,
        "the press rebinds the same group",
    );
}

/// `Shared` members under one `.material_group()` scope share one capture.
#[test]
fn shared_members_in_one_scope_share_a_group() {
    let runtime = rendered(
        grouped_pair(),
        MinimalTestTheme {
            chrome: glass_plan(vec![chrome_draw(GLASS, GLASS_SHADER, vec![])]),
            ..Default::default()
        },
        DISPLAY_SCALE,
    );
    let members = chrome_layers(&runtime);
    assert_eq!(members.len(), 2, "the pair mounts a member each");
    assert_eq!(
        member_group(&runtime, members[0]),
        member_group(&runtime, members[1]),
        "the scope's members share one group",
    );
    assert!(
        matches!(
            chrome_mount(&runtime).chrome_scope(members[0]),
            Some(BackdropScope::Scoped(_)),
        ),
        "the members key under the enclosing material scope",
    );
}

/// `Solo` members never share — each is a group of its own, keyed by its
/// own layer, even inside one scope.
#[test]
fn solo_members_never_share() {
    let runtime = rendered(
        grouped_pair(),
        MinimalTestTheme {
            chrome: glass_plan(vec![chrome_draw(FLAT, GLASS_SHADER, vec![])]),
            ..Default::default()
        },
        DISPLAY_SCALE,
    );
    let members = chrome_layers(&runtime);
    assert_eq!(members.len(), 2);
    assert!(
        member_group(&runtime, members[0]) != member_group(&runtime, members[1]),
        "a Solo class keys each member by its own layer",
    );
    assert!(
        matches!(
            chrome_mount(&runtime).chrome_scope(members[0]),
            Some(BackdropScope::Solo(id)) if id == members[0],
        ),
        "the solo key carries the member's own layer",
    );
}

/// Members outside every scope never share — `SOLO` records a group of
/// their own even for a `Shared` class.
#[test]
fn members_outside_every_scope_never_share() {
    let runtime = rendered(
        ungrouped_pair(),
        MinimalTestTheme {
            chrome: glass_plan(vec![chrome_draw(GLASS, GLASS_SHADER, vec![])]),
            ..Default::default()
        },
        DISPLAY_SCALE,
    );
    let members = chrome_layers(&runtime);
    assert_eq!(members.len(), 2);
    assert_ne!(
        member_group(&runtime, members[0]),
        member_group(&runtime, members[1]),
        "scope-less members are groups of their own",
    );
}

/// The nearest enclosing scope is the key — members inside different
/// nested groups never share, even in the same class.
#[test]
fn members_in_different_scopes_never_share() {
    let view = || {
        waterui_core::AnyView::new(waterui_layout::stack::vstack((
            waterui_core::AnyView::new(tap_color("#18181B").material_group()),
            waterui_core::AnyView::new(tap_color("#27272A").material_group()),
        )))
    };
    let runtime = rendered(
        view,
        MinimalTestTheme {
            chrome: glass_plan(vec![chrome_draw(GLASS, GLASS_SHADER, vec![])]),
            ..Default::default()
        },
        DISPLAY_SCALE,
    );
    let members = chrome_layers(&runtime);
    assert_eq!(members.len(), 2);
    assert_ne!(
        member_group(&runtime, members[0]),
        member_group(&runtime, members[1]),
        "each member's nearest scope is a different group",
    );
}

/// Members naming different capture classes never share a group.
#[test]
fn members_of_different_classes_never_share() {
    let theme = MinimalTestTheme {
        chrome: ChromePlan {
            draws: vec![
                chrome_draw(GLASS, GLASS_SHADER, vec![]),
                chrome_draw(FLAT, GLASS_SHADER, vec![]),
            ],
            ..glass_plan(vec![])
        },
        ..Default::default()
    };
    let runtime = rendered(grouped_pair(), theme, DISPLAY_SCALE);
    let members = chrome_layers(&runtime);
    assert_eq!(members.len(), 4, "each member draws both materials");
    assert_ne!(
        member_group(&runtime, members[0]),
        member_group(&runtime, members[1]),
        "the GLASS member never shares the FLAT member's group",
    );
}

/// A second `Shared` class: in one scope its group is a different group
/// from `GLASS`'s, yet both capture beneath the same scope anchor.
const LATER_GLASS: CaptureClass = CaptureClass::new(3);

/// Every chrome group a `.material_group()` scope keys captures beneath
/// the scope's anchor layer (water-rs/waterui#2097), whatever its class:
/// a `GLASS` member and then a `LATER_GLASS` member at the same bounds
/// sample what lay behind the scope, so the later member's capture never
/// holds the earlier one. The earlier member's tint is the probe — it
/// reaches the later member's output only through the later capture.
#[test]
fn a_scopes_chrome_classes_capture_beneath_its_anchor() {
    let theme = |earlier_tint: f32| {
        let mut plan = glass_plan(vec![
            chrome_draw(GLASS, GLASS_SHADER, vec![0.0, earlier_tint, 0.0, 0.0]),
            chrome_draw(LATER_GLASS, GLASS_SHADER, vec![0.0, 0.0, 0.0, 0.0]),
        ]);
        plan.captures.push((
            LATER_GLASS,
            MaterialCapture {
                scale: CaptureScale::FULL,
                levels: CaptureLevels::ONE,
                pyramid: cherenkov::CapturePyramid::Box,
                grouping: MaterialGrouping::Shared,
                blend_space: cherenkov::BlendSpace::Linear,
            },
        ));
        MinimalTestTheme {
            chrome: plan,
            ..Default::default()
        }
    };
    let scoped = || waterui_core::AnyView::new(clear_tap().material_group());
    // The later member covers the earlier one's whole shape, so a pixel
    // at the shape's centre is the later member's own output.
    let centre = |runtime: &mut HeadlessRuntime| {
        let snap = runtime.pump_snapshot().into_snapshot().expect("a snapshot");
        let device = snap.width() / WIDTH;
        let (x, y) = (6 * device, 7 * device);
        let i = ((y * snap.width() + x) * 4) as usize;
        <[u8; 4]>::try_from(&snap.rgba8()[i..i + 4]).expect("one pixel")
    };

    let mut tinted = rendered(scoped, theme(0.6), DISPLAY_SCALE);
    let members = chrome_layers(&tinted);
    assert_eq!(members.len(), 2, "the view draws one member per class");
    assert_ne!(
        member_group(&tinted, members[0]),
        member_group(&tinted, members[1]),
        "the two classes are two groups",
    );
    let anchor = |member| {
        chrome_mount(&tinted)
            .chrome_group(member)
            .expect("the member holds a group membership")
            .spec()
            .anchor_layer()
    };
    assert!(
        anchor(members[0]).is_some(),
        "a scoped chrome group anchors"
    );
    assert_eq!(
        anchor(members[0]),
        anchor(members[1]),
        "both classes' groups anchor at the scope's one anchor layer",
    );
    let tinted_centre = centre(&mut tinted);
    let mut plain = rendered(scoped, theme(0.0), DISPLAY_SCALE);
    assert_eq!(
        tinted_centre,
        centre(&mut plain),
        "the earlier member's tint never enters the later member's capture",
    );

    // Outside every scope each member captures at itself, so the earlier
    // member's tint does reach the later capture: the probe is live.
    let unscoped = clear_tap;
    let mut tinted = rendered(unscoped, theme(0.6), DISPLAY_SCALE);
    assert_eq!(
        chrome_mount(&tinted)
            .chrome_group(chrome_layers(&tinted)[1])
            .map(|group| group.spec().anchor_layer()),
        Some(None)
    );
    let tinted_centre = centre(&mut tinted);
    let mut plain = rendered(unscoped, theme(0.0), DISPLAY_SCALE);
    assert_ne!(
        tinted_centre,
        centre(&mut plain),
        "a first-member capture holds the earlier member",
    );
}

/// Members under different install canvases — one inside a filtered
/// node's frame layer, one at the surface root — never share a group.
#[test]
fn members_under_different_canvases_never_share() {
    let view = || {
        waterui_core::AnyView::new(waterui_layout::stack::zstack((
            waterui_core::AnyView::new(tap_color("#18181B").material_group()),
            waterui_core::AnyView::new(tap_color("#27272A").blur(2.0f32).material_group()),
        )))
    };
    let runtime = rendered(
        view,
        MinimalTestTheme {
            chrome: glass_plan(vec![chrome_draw(GLASS, GLASS_SHADER, vec![])]),
            ..Default::default()
        },
        DISPLAY_SCALE,
    );
    let members = chrome_layers(&runtime);
    assert_eq!(members.len(), 2);
    assert_ne!(
        member_group(&runtime, members[0]),
        member_group(&runtime, members[1]),
        "the filtered member's canvas keys it away from the root's",
    );
}

/// A commit that carries no program re-keys a filtered node's members
/// under the canvas their lowering keyed them with — the node's own
/// filtered frame — so an idle commit neither moves them to the parent's
/// canvas nor rebuilds their group (water-rs/waterui#1788).
#[test]
fn a_no_program_commit_keeps_a_filtered_members_canvas() {
    let mut renderer = mirrored(
        tap_color("#27272A").blur(2.0f32),
        MinimalTestTheme {
            chrome: glass_plan(vec![chrome_draw(GLASS, GLASS_SHADER, vec![])]),
            ..Default::default()
        },
    );
    let member = mirror_chrome_layers(&renderer)[0];
    let group = |renderer: &crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine>| {
        *renderer
            .mirror()
            .chrome_groups()
            .chrome_group(member)
            .expect("the member holds a group membership")
    };
    let before = group(&renderer);
    assert_eq!(renderer.mirror().union_log().len(), 1);

    renderer.commit_mirror();
    assert_eq!(
        group(&renderer),
        before,
        "the member stays keyed under its filtered canvas",
    );
    assert_eq!(
        renderer.mirror().union_log().len(),
        1,
        "the idle commit built no group",
    );
    assert_eq!(renderer.mirror().chrome_groups().chrome_group_count(), 1);
}

/// A capture class's member blend space reaches its group's spec, so an
/// `SrgbEncoded` class's members composite in encoded space.
#[test]
fn a_capture_classes_blend_space_reaches_its_group() {
    const ENCODED_GLASS: CaptureClass = CaptureClass::new(4);
    let mut plan = glass_plan(vec![chrome_draw(ENCODED_GLASS, GLASS_SHADER, vec![])]);
    plan.captures.push((
        ENCODED_GLASS,
        MaterialCapture {
            scale: CaptureScale::FULL,
            levels: CaptureLevels::ONE,
            pyramid: cherenkov::CapturePyramid::Box,
            grouping: MaterialGrouping::Solo,
            blend_space: cherenkov::BlendSpace::SrgbEncoded,
        },
    ));
    let renderer = mirrored(
        tap_color("#27272A"),
        MinimalTestTheme {
            chrome: plan,
            ..Default::default()
        },
    );
    let specs = renderer.mirror().spec_log();
    assert_eq!(specs.len(), 1, "one group for the one member");
    assert_eq!(
        specs[0].member_blend_space(),
        cherenkov::BlendSpace::SrgbEncoded,
    );
}

/// A display-scale change rebuilds the group: the capture terms are in
/// capture texels, so the members re-key under a fresh group for the new
/// scale.
#[test]
fn a_display_scale_change_rebuilds_the_group() {
    let theme = MinimalTestTheme {
        chrome: glass_plan(vec![chrome_draw(GLASS, GLASS_SHADER, vec![])]),
        ..Default::default()
    };
    let mut runtime = rendered(tap_view, theme, DISPLAY_SCALE);
    let member = chrome_layers(&runtime)[0];
    let group_before = member_group(&runtime, member);
    assert_eq!(
        chrome_mount(&runtime).chrome_display_scale(member),
        Some(DISPLAY_SCALE),
    );
    runtime.set_scale_factor(4.0);
    let _ = runtime.pump(false);
    assert_eq!(
        chrome_mount(&runtime).chrome_display_scale(member),
        Some(4.0),
        "the member re-keys under a group built for the new scale",
    );
    assert_ne!(
        member_group(&runtime, member),
        group_before,
        "the group was rebuilt for the new scale",
    );
}

/// The group is released at the commit of the first frame with no member.
#[test]
fn the_group_releases_when_its_members_leave() {
    let theme = MinimalTestTheme {
        chrome: glass_plan(vec![chrome_draw(GLASS, GLASS_SHADER, vec![])]),
        ..Default::default()
    };
    let flag = Binding::container(true);
    let shown = flag.clone();
    let builder = AnyViewBuilder::<waterui_core::AnyView>::new(move || {
        waterui_core::AnyView::new(waterui_layout::stack::zstack((
            Color::srgb_hex("#000000"),
            waterui::widget::condition::when(shown.clone(), tap_view),
        )))
    });
    let env = chrome_env(&theme.chrome);
    let mut runtime = HeadlessRuntime::new_for_tests(env, builder, WIDTH, HEIGHT, theme)
        .with_scale_factor(DISPLAY_SCALE);
    let _ = runtime.pump_snapshot();
    assert_eq!(chrome_mount(&runtime).chrome_group_count(), 1);
    flag.set(false);
    let _ = runtime.pump(false);
    assert_eq!(
        chrome_mount(&runtime).chrome_group_count(),
        0,
        "the first memberless commit releases the group",
    );
}

/// A member whose ancestry is fully transparent mounts no group: the group
/// belongs to the frame's visible members.
#[test]
fn a_fully_transparent_member_mounts_no_group() {
    let view = || waterui_core::AnyView::new(tap_view().opacity(0.0));
    let runtime = rendered(
        view,
        MinimalTestTheme {
            chrome: glass_plan(vec![chrome_draw(GLASS, GLASS_SHADER, vec![])]),
            ..Default::default()
        },
        DISPLAY_SCALE,
    );
    assert_eq!(
        chrome_mount(&runtime).chrome_group_count(),
        0,
        "no visible member: no group is built",
    );
}

/// Attaching an engine registers every shader in the registry: the
/// per-engine table the chrome members' groups bind.
#[test]
fn engine_attach_registers_each_shader() {
    let registry = {
        let mut registry = MaterialRegistry::new();
        for (key, source) in glass_plan(vec![]).shaders {
            registry.register_shader(key, source);
        }
        Rc::new(registry)
    };
    let first = mirror_engine(|engine| attach_material_shaders(engine, &registry));
    let second = mirror_engine(|engine| attach_material_shaders(engine, &registry));
    assert_eq!(first.len(), 2);
    assert_ne!(
        first[&GLASS_SHADER].id(),
        second[&GLASS_SHADER].id(),
        "each attach registers a fresh engine handle",
    );
}

/// A source the engine rejects is reported at attach, naming the key, and
/// stays out of the attached table.
#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(expected = "backdrop shader MaterialShader(9) failed to register")
)]
fn a_rejected_source_is_reported_at_attach_naming_the_key() {
    let mut registry = MaterialRegistry::new();
    registry.register_shader(
        MaterialShader::new(9),
        BackdropShaderSource::wgsl("fn backdrop_effect( { this is not wgsl"),
    );
    let attached = mirror_engine(|engine| attach_material_shaders(engine, &registry));
    assert!(!attached.contains_key(&MaterialShader::new(9)));
}

/// A material naming a capture class the registry lacks is reported at
/// install, naming the key, and draws no chrome.
#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(expected = "capture class CaptureClass(7) is not registered")
)]
fn an_unregistered_class_is_reported_at_install() {
    let runtime = rendered(
        tap_view,
        MinimalTestTheme {
            chrome: ChromePlan {
                draws: vec![chrome_draw(CaptureClass::new(7), GLASS_SHADER, vec![])],
                ..glass_plan(vec![])
            },
            ..Default::default()
        },
        DISPLAY_SCALE,
    );
    assert_eq!(chrome_mount(&runtime).chrome_group_count(), 0);
}

/// A layer target with no backdrop shaders — the HWUI target's case —
/// reports on attach when the theme's registry is not empty, and the mount
/// holds no chrome.
#[test]
#[cfg_attr(debug_assertions, should_panic(expected = "no backdrop shaders"))]
fn a_target_without_backdrop_shaders_reports_on_attach_with_a_nonempty_registry() {
    let mut registry = MaterialRegistry::new();
    for (key, source) in glass_plan(vec![]).shaders {
        registry.register_shader(key, source);
    }
    let mount = no_shader_mount(&registry);
    assert_eq!(mount.chrome_groups().backdrop_group_count(), 0);
}

/// …but an empty registry mounts on it fine — a theme with no materials
/// draws none.
#[test]
fn a_target_without_backdrop_shaders_accepts_an_empty_registry() {
    let _mount = no_shader_mount(&MaterialRegistry::new());
}

/// A material naming a shader the registry lacks is reported at install and
/// draws no chrome.
#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(expected = "backdrop shader MaterialShader(7) is not registered")
)]
fn an_unregistered_shader_is_reported_at_install() {
    let runtime = rendered(
        tap_view,
        MinimalTestTheme {
            chrome: ChromePlan {
                draws: vec![chrome_draw(GLASS, MaterialShader::new(7), vec![])],
                ..glass_plan(vec![])
            },
            ..Default::default()
        },
        DISPLAY_SCALE,
    );
    assert_eq!(chrome_mount(&runtime).chrome_group_count(), 0);
}

/// A `Union` class's members share one group under one scope — like
/// `Shared` — and the group carries the class's union field, its logical
/// smoothing converted to device pixels at the group's display scale.
#[test]
fn union_members_share_one_group_on_one_union_field() {
    let theme = MinimalTestTheme {
        chrome: union_plan(vec![chrome_draw(UNION_GLASS, GLASS_SHADER, vec![])]),
        ..Default::default()
    };
    let plan = theme.chrome.clone();
    let mut renderer = test_renderer_with_theme(theme);
    mirror_frame_at(
        &mut renderer,
        &plan,
        waterui_core::AnyView::new(
            waterui_layout::stack::zstack((tap_color("#18181B"), tap_color("#27272A")))
                .material_group(),
        ),
        DISPLAY_SCALE,
    );
    let members = mirror_chrome_layers(&renderer);
    assert_eq!(members.len(), 2, "the pair mounts a member each");
    let groups = renderer.mirror().chrome_groups();
    assert_eq!(
        groups.chrome_group(members[0]).copied(),
        groups.chrome_group(members[1]).copied(),
        "the scope's union members share one group",
    );
    assert!(
        matches!(
            groups.chrome_scope(members[0]),
            Some(BackdropScope::Scoped(_)),
        ),
        "a Union class keys under the enclosing material scope",
    );
    assert_eq!(
        renderer.mirror().union_log().as_slice(),
        &[Some(
            cherenkov::BackdropUnion::new(
                UNION_SMOOTHING * crate::num_cast::f64_as_f32(DISPLAY_SCALE)
            )
            .expect("in range")
        )],
        "one group, its field built from the smoothing in device pixels",
    );
}

/// A `Union` class under no scope solos — each member is a group of its
/// own, its own union field, even inside one class.
#[test]
fn union_members_outside_every_scope_never_share() {
    let theme = MinimalTestTheme {
        chrome: union_plan(vec![chrome_draw(UNION_GLASS, GLASS_SHADER, vec![])]),
        ..Default::default()
    };
    let plan = theme.chrome.clone();
    let mut renderer = test_renderer_with_theme(theme);
    mirror_frame_at(&mut renderer, &plan, ungrouped_pair()(), DISPLAY_SCALE);
    let members = mirror_chrome_layers(&renderer);
    assert_eq!(members.len(), 2);
    let groups = renderer.mirror().chrome_groups();
    assert_ne!(
        groups.chrome_group(members[0]).copied(),
        groups.chrome_group(members[1]).copied(),
        "scope-less union members are groups of their own",
    );
    assert_eq!(
        renderer.mirror().union_log().len(),
        2,
        "each solo member builds its own union field",
    );
}

/// A display-scale change rebuilds the union field's smoothing and every
/// member's outer extent and recording scale at the new scale — the
/// conversions run at the scale the group is built for.
#[test]
fn a_scale_change_rebuilds_union_smoothing_and_member_outer() {
    let theme = MinimalTestTheme {
        chrome: union_plan(vec![ChromeDraw {
            effect: Live::from(
                MaterialEffect::new(vec![0.5]).outer(OuterExtent::new(3.0).expect("non-negative")),
            )
            .into_shared(),
            ..chrome_draw(UNION_GLASS, GLASS_SHADER, vec![])
        }]),
        ..Default::default()
    };
    let plan = theme.chrome.clone();
    let mut renderer = test_renderer_with_theme(theme);
    mirror_frame_at(&mut renderer, &plan, tap_view(), DISPLAY_SCALE);
    let member = mirror_chrome_layers(&renderer)[0];
    let sample = mirrored_node(&renderer, member)
        .backdrop
        .clone()
        .expect("the member binds a sample");
    assert_eq!(
        sample.outer_extent(),
        cherenkov::BackdropOuter::new(6.0).expect("in range"),
        "3 logical px at display scale 2 binds as 6 device px",
    );
    assert_eq!(
        sample.recording_scale(),
        cherenkov::RecordingScale::new(2.0).expect("in range"),
        "the member's shader reads the display scale as `px.scale`",
    );
    drop(sample);

    mirror_frame_at(&mut renderer, &plan, tap_view(), 4.0);
    assert_eq!(
        mirror_chrome_layers(&renderer)[0],
        member,
        "the re-keyed member reuses its layer",
    );
    assert_eq!(
        renderer.mirror().union_log().as_slice(),
        &[
            Some(cherenkov::BackdropUnion::new(24.0).expect("in range")),
            Some(cherenkov::BackdropUnion::new(48.0).expect("in range")),
        ],
        "the rebuild re-converts the smoothing at the new scale",
    );
    let sample = mirrored_node(&renderer, member)
        .backdrop
        .clone()
        .expect("the member rebinds its sample");
    assert_eq!(
        sample.outer_extent(),
        cherenkov::BackdropOuter::new(12.0).expect("in range"),
        "the member's outer extent is re-bound at the new scale",
    );
    assert_eq!(
        sample.recording_scale(),
        cherenkov::RecordingScale::new(4.0).expect("in range"),
        "the member's recording scale is re-bound at the new scale",
    );
}

/// A union smoothing that is not finite or not positive is rejected by
/// `UnionSmoothing` itself — an invalid value cannot reach a
/// `MaterialGrouping::Union` registration.
#[test]
fn an_invalid_union_smoothing_is_rejected_by_the_logical_type() {
    assert_eq!(
        UnionSmoothing::new(0.0),
        Err(cherenkov_record::UnionSmoothingError::OutOfRange)
    );
    assert_eq!(
        UnionSmoothing::new(f32::NAN),
        Err(cherenkov_record::UnionSmoothingError::NonFinite)
    );
    assert_eq!(
        UnionSmoothing::new(f32::INFINITY),
        Err(cherenkov_record::UnionSmoothingError::NonFinite)
    );
}

/// A valid logical union smoothing whose device-pixel conversion fails —
/// here, overflowing `f32` — is reported at group build inside the mounted
/// commit, naming the class and the scale. The error is surfaced, never
/// clamped: the group is not built, so the member keeps its membership but
/// binds no sample, and a later frame at a scale the smoothing converts at
/// builds the group and binds it.
#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(expected = "invalid at display scale 4: the union smoothing is not finite")
)]
fn a_union_smoothing_that_overflows_device_pixels_leaves_the_member_unbound() {
    let theme = MinimalTestTheme {
        chrome: {
            let mut plan = glass_plan(vec![chrome_draw(UNION_GLASS, GLASS_SHADER, vec![])]);
            plan.captures.push((
                UNION_GLASS,
                MaterialCapture {
                    scale: CaptureScale::FULL,
                    levels: CaptureLevels::ONE,
                    pyramid: cherenkov::CapturePyramid::Box,
                    grouping: MaterialGrouping::Union {
                        smoothing: UnionSmoothing::new(1e38).expect("finite and positive"),
                    },
                    blend_space: cherenkov::BlendSpace::Linear,
                },
            ));
            plan
        },
        ..Default::default()
    };
    let plan = theme.chrome.clone();
    let mut renderer = test_renderer_with_theme(theme);
    mirror_frame_at(&mut renderer, &plan, tap_view(), 4.0);
    let member = mirror_chrome_layers(&renderer)[0];
    assert!(
        mirrored_node(&renderer, member).backdrop.is_none(),
        "the member binds no sample",
    );
    assert_eq!(
        renderer.mirror().chrome_groups().chrome_group(member),
        None,
        "no group object was built",
    );
    assert_eq!(
        renderer
            .mirror()
            .chrome_groups()
            .chrome_display_scale(member),
        Some(4.0),
        "the member keeps its membership for the next rebuild",
    );
    assert_eq!(
        renderer.mirror().union_log(),
        Vec::new(),
        "the failed build logs no spec",
    );

    mirror_frame_at(&mut renderer, &plan, tap_view(), 1.0);
    assert_eq!(
        renderer.mirror().union_log().as_slice(),
        &[Some(cherenkov::BackdropUnion::new(1e38).expect("in range"))],
        "the rebuild at a convertible scale builds the group",
    );
    assert!(
        mirrored_node(&renderer, member).backdrop.is_some(),
        "the member binds once its group is built",
    );
}

/// A non-finite or negative logical outer extent is rejected by
/// `OuterExtent` itself — the same rule [`BackdropOuter`] enforces on the
/// device-pixel value — so `MaterialEffect::outer` only takes valid ones.
#[test]
fn an_invalid_outer_extent_is_rejected_by_the_logical_type() {
    assert_eq!(
        OuterExtent::new(-2.0),
        Err(cherenkov_record::OuterExtentError::Negative)
    );
    assert_eq!(
        OuterExtent::new(f32::NAN),
        Err(cherenkov_record::OuterExtentError::NonFinite)
    );
    assert_eq!(
        OuterExtent::new(f32::INFINITY),
        Err(cherenkov_record::OuterExtentError::NonFinite)
    );
}

/// A finite logical outer extent whose device-pixel conversion overflows
/// `f32` is reported at the member's bind inside the mounted commit,
/// naming the extent and the scale. The error is surfaced, never clamped:
/// the member keeps its group membership but binds no sample.
#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(
        expected = "outer extent 340282350000000000000000000000000000000 is invalid at display scale 2: the outer extent is not finite"
    )
)]
fn an_outer_extent_that_overflows_device_pixels_leaves_the_member_unbound() {
    let theme = MinimalTestTheme {
        chrome: glass_plan(vec![ChromeDraw {
            effect: Live::from(
                MaterialEffect::new(vec![]).outer(OuterExtent::new(f32::MAX).expect("finite")),
            )
            .into_shared(),
            ..chrome_draw(GLASS, GLASS_SHADER, vec![])
        }]),
        ..Default::default()
    };
    let plan = theme.chrome.clone();
    let mut renderer = test_renderer_with_theme(theme);
    mirror_frame_at(&mut renderer, &plan, tap_view(), DISPLAY_SCALE);
    let member = mirror_chrome_layers(&renderer)[0];
    assert!(
        mirrored_node(&renderer, member).backdrop.is_none(),
        "the member binds no sample",
    );
    assert!(
        renderer
            .mirror()
            .chrome_groups()
            .chrome_group(member)
            .is_some(),
        "the member keeps its group membership",
    );

    mirror_frame_at(&mut renderer, &plan, tap_view(), 1.0);
    assert_eq!(
        mirrored_node(&renderer, member)
            .backdrop
            .as_ref()
            .map(cherenkov::BackdropSample::outer_extent),
        Some(cherenkov::BackdropOuter::new(f32::MAX).expect("finite")),
        "at a scale the extent converts at, the member binds",
    );
}

/// A bound member's live effect changing to an outer extent that overflows
/// device pixels is reported from the binding; the sample cannot unbind
/// its layer from inside the signal, so the member keeps the last sample
/// it bound — the change is rejected, never clamped.
#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(
        expected = "outer extent 340282350000000000000000000000000000000 is invalid at display scale 2: the outer extent is not finite"
    )
)]
fn a_live_outer_extent_that_overflows_keeps_the_last_bound_sample() {
    let extent = nami::binding(3.0_f32);
    let effect = Live::from(extent.clone())
        .map(|px: f32| MaterialEffect::new(vec![px]).outer(OuterExtent::new(px).expect("finite")))
        .into_shared();
    let plan = glass_plan(vec![ChromeDraw {
        effect,
        ..chrome_draw(GLASS, GLASS_SHADER, vec![])
    }]);
    let mut renderer = test_renderer_with_theme(MinimalTestTheme {
        chrome: plan.clone(),
        ..Default::default()
    });
    mirror_frame_at(&mut renderer, &plan, tap_view(), DISPLAY_SCALE);
    let member = mirror_chrome_layers(&renderer)[0];
    let bound = |renderer: &crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine>| {
        mirrored_node(renderer, member)
            .backdrop
            .clone()
            .expect("the member binds a sample")
    };
    let before = bound(&renderer);
    assert_eq!(
        before.outer_extent(),
        cherenkov::BackdropOuter::new(6.0).expect("in range"),
    );

    extent.set(f32::MAX);
    assert_eq!(
        bound(&renderer),
        before,
        "the rejected change leaves the last bound sample in place",
    );
}

/// A display scale that is not a recording scale is reported and binds
/// nothing: the helper hands back [`Unbound`] rather than a clamped scale.
#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(expected = "display scale 0 is not a recording scale")
)]
fn an_invalid_recording_scale_is_reported_and_unbound() {
    assert_eq!(recording_scale_of(0.0), Err(Unbound));
}

/// A chrome member whose commit finds the engine surface dropped reports
/// the contract violation and joins no group — its membership ends and the
/// emptied group releases rather than outliving its surface; once the
/// surface is back, the member's next commit joins again.
#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(expected = "the engine surface was dropped during its commit")
)]
fn a_dropped_surface_leaves_the_chrome_member_unbound() {
    let theme = MinimalTestTheme {
        chrome: glass_plan(vec![chrome_draw(GLASS, GLASS_SHADER, vec![])]),
        ..Default::default()
    };
    let mut runtime = rendered(tap_view, theme, DISPLAY_SCALE);
    let member = chrome_layers(&runtime)[0];
    assert!(chrome_mount(&runtime).chrome_group(member).is_some());

    let surface = swap_host_surface(&mut runtime, Weak::new());
    runtime.set_scale_factor(4.0);
    let _ = runtime.pump(false);
    assert!(
        chrome_mount(&runtime).chrome_group(member).is_none(),
        "the member joins no group without the surface",
    );
    assert_eq!(chrome_mount(&runtime).chrome_group_count(), 0);

    swap_host_surface(&mut runtime, surface);
    runtime.set_scale_factor(DISPLAY_SCALE);
    let _ = runtime.pump(false);
    assert_eq!(
        chrome_mount(&runtime).chrome_display_scale(member),
        Some(DISPLAY_SCALE),
        "the member joins again with the surface back",
    );
}

/// Two members of one shared group carry different uniforms; a display-scale
/// Two members of one shared group carry different uniforms; a commit at
/// the new display scale that re-lowers neither member — the members of
/// one group live in the one program cell their `record_layered` wrote,
/// so a no-new-program commit is the partial commit where neither
/// member's fresh payload reaches `join` — rebuilds the group and
/// rebinds each member's own stored payload, never the joiner's
/// (water-rs/waterui#1788).
#[test]
fn a_scale_rebuild_keeps_each_members_own_effect() {
    let plan = glass_plan(vec![
        chrome_draw(GLASS, GLASS_SHADER, vec![1.0, 0.0]),
        chrome_draw(GLASS, GLASS_SHADER, vec![0.0, 1.0]),
    ]);
    let mut renderer = test_renderer_with_theme(MinimalTestTheme {
        chrome: plan.clone(),
        ..Default::default()
    });
    mirror_frame_at(&mut renderer, &plan, grouped_pair()(), DISPLAY_SCALE);
    let members = mirror_chrome_layers(&renderer);
    assert_eq!(members.len(), 4, "the pair mounts both draws per member");

    // Re-capture stages a fresh program on every cell; unstaging the
    // chrome cell's leaves it COMMIT-marked with no program, so the
    // new-scale commit joins the members without re-lowering any — the
    // rebuild itself is what rebinds each member.
    let env = chrome_env(&plan);
    renderer.reset_scene();
    renderer.begin_rebuild_frame();
    renderer.capture_window_tree(
        grouped_pair()(),
        &env,
        Rect::new(0.0, 0.0, f64::from(WIDTH), f64::from(HEIGHT)),
        Affine::IDENTITY,
        Affine::IDENTITY,
    );
    renderer.finish_rebuild_frame();
    let cells = chrome_cells(&renderer);
    assert_eq!(cells.len(), 1, "the group's members share one program cell");
    *cells[0].retained().pending.borrow_mut() = None;
    // The mirror's group id is stable across rebuilds, so the union log
    // — one entry per group `create` — is what proves the rebuild ran:
    // the install's one entry, plus one from the scale-change rebuild.
    assert_eq!(renderer.mirror().union_log().len(), 1);
    renderer.commit_mirror_at(DISPLAY_SCALE * 2.0);
    assert_eq!(
        renderer.mirror().union_log().len(),
        2,
        "the scale change rebuilt the shared group",
    );

    let rebuilt = mirror_chrome_layers(&renderer);
    let uniforms: Vec<Vec<f32>> = rebuilt
        .iter()
        .map(|member| {
            let node = mirrored_node(&renderer, *member);
            let sample = node.backdrop.as_ref().expect("the member binds a sample");
            let Some(BackdropEffect::Shader(effect)) = sample.effect() else {
                panic!("the member's effect is its shader effect")
            };
            effect.uniforms.clone()
        })
        .collect();
    assert_eq!(
        uniforms,
        [
            vec![1.0, 0.0],
            vec![0.0, 1.0],
            vec![1.0, 0.0],
            vec![0.0, 1.0]
        ],
        "each member kept its own uniforms across the rebuild",
    );
}

/// A display-scale rebuild re-points members whose cells the commit does
/// not have open: two cells under one `.material_group()` scope and one
/// canvas, each holding both of the plan's members. A commit at a new
/// scale with no program staged anywhere joins no member with a fresh
/// payload, so the first joiner's rebuild is the only bind the other
/// cell's members get — and each must keep its own uniforms, never the
/// joiner's (water-rs/waterui#1788).
#[test]
fn a_scale_rebuild_rebinds_members_of_other_cells_with_their_own_effect() {
    let plan = glass_plan(vec![
        chrome_draw(GLASS, GLASS_SHADER, vec![1.0, 0.0]),
        chrome_draw(GLASS, GLASS_SHADER, vec![0.0, 1.0]),
    ]);
    let mut renderer = test_renderer_with_theme(MinimalTestTheme {
        chrome: plan.clone(),
        ..Default::default()
    });
    let view = || {
        waterui_core::AnyView::new(
            waterui_layout::stack::zstack((
                waterui_core::AnyView::new(tap_color("#18181B").opacity(0.5)),
                waterui_core::AnyView::new(tap_color("#27272A").opacity(0.5)),
            ))
            .material_group(),
        )
    };
    let env = chrome_env(&plan);
    renderer.reset_scene();
    renderer.begin_rebuild_frame();
    renderer.capture_window_tree(
        view(),
        &env,
        Rect::new(0.0, 0.0, f64::from(WIDTH), f64::from(HEIGHT)),
        Affine::IDENTITY,
        Affine::IDENTITY,
    );
    renderer.finish_rebuild_frame();
    assert_eq!(
        chrome_cells(&renderer).len(),
        2,
        "each member records into a cell of its own",
    );
    renderer.commit_mirror_at(DISPLAY_SCALE);
    let members = mirror_chrome_layers(&renderer);
    assert_eq!(members.len(), 4, "each cell mounts both draws");
    let groups = renderer.mirror().chrome_groups();
    assert_eq!(
        groups.chrome_group_count(),
        1,
        "one scope, one class, one canvas: one group",
    );
    assert_eq!(renderer.mirror().union_log().len(), 1);
    let group = |renderer: &crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine>| {
        *renderer
            .mirror()
            .chrome_groups()
            .chrome_group(members[0])
            .expect("the member holds a group membership")
    };
    let before = group(&renderer);

    // Nothing is staged: every cell commits with no program.
    renderer.commit_mirror_at(DISPLAY_SCALE * 2.0);
    assert_eq!(
        renderer.mirror().union_log().len(),
        2,
        "the scale change rebuilt the shared group",
    );
    let rebuilt = group(&renderer);
    assert_ne!(rebuilt, before, "the rebuilt group has a new id");
    let (groups, uniforms): (Vec<cherenkov::BackdropId>, Vec<Vec<f32>>) =
        mirror_chrome_layers(&renderer)
            .iter()
            .map(|member| {
                let node = mirrored_node(&renderer, *member);
                let sample = node.backdrop.as_ref().expect("the member binds a sample");
                let Some(BackdropEffect::Shader(effect)) = sample.effect() else {
                    panic!("the member's effect is its shader effect")
                };
                (sample.group(), effect.uniforms.clone())
            })
            .unzip();
    assert_eq!(
        groups, [rebuilt; 4],
        "every member samples the rebuilt group, none the released one",
    );
    assert_eq!(
        uniforms,
        [
            vec![1.0, 0.0],
            vec![0.0, 1.0],
            vec![1.0, 0.0],
            vec![0.0, 1.0]
        ],
        "each member kept its own uniforms across the rebuild",
    );
}

/// A signal-driven effect changed after recording: the next commit with
/// no new program, and a commit at a new display scale, must both leave
/// the member bound to the signal's current value — the rebind reads a
/// fresh snapshot (`Live::rebound`), never the recording's
/// (water-rs/waterui#1788).
#[test]
fn a_rebound_member_tracks_the_signals_value_after_recording() {
    let signal = nami::binding(1.0_f32);
    let effect = Live::from(signal.clone())
        .map(|v: f32| MaterialEffect::new(vec![v]))
        .into_shared();
    let plan = glass_plan(vec![ChromeDraw {
        effect,
        ..chrome_draw(GLASS, GLASS_SHADER, vec![])
    }]);
    let mut renderer = test_renderer_with_theme(MinimalTestTheme {
        chrome: plan.clone(),
        ..Default::default()
    });
    mirror_frame(&mut renderer, &plan, tap_view());
    let member = mirror_chrome_layers(&renderer)[0];
    let bound = |renderer: &crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine>| {
        let node = mirrored_node(renderer, member);
        let Some(BackdropEffect::Shader(effect)) = node
            .backdrop
            .as_ref()
            .expect("the member binds a sample")
            .effect()
        else {
            panic!("the member's effect is its shader effect")
        };
        effect.uniforms.clone()
    };
    assert_eq!(bound(&renderer), [1.0]);

    // The change after recording: already delivered once — a rebind must
    // not restart from 1.
    signal.set(2.0);
    assert_eq!(bound(&renderer), [2.0], "the live binding landed it");

    // A commit with no new program: membership is unchanged, no rebind —
    // and the kept binding still reads 2.
    renderer.commit_mirror();
    assert_eq!(
        bound(&renderer),
        [2.0],
        "an unchanged commit keeps the current value",
    );

    // A display-scale rebuild: the member's stored payload rebinds from
    // the signal's value now.
    renderer.commit_mirror_at(DISPLAY_SCALE * 2.0);
    assert_eq!(
        bound(&renderer),
        [2.0],
        "the rebuild's rebind starts from the signal's value now",
    );
}

/// Presents the mirror along the chrome's 15 ms press motion a press or a
/// release just started — at its start, 5 ms in and at its end — and
/// returns what `read` saw 5 ms in, once its progress (`uniform`, 0 at one
/// end of the motion and 1 at the other) is seen strictly between: the
/// member's sample moves with the press motion instead of jumping.
pub(super) fn along_press<T>(
    renderer: &crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine>,
    read: impl Fn(&crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine>) -> T,
    uniform: impl Fn(&T) -> f32,
) -> T {
    let start = crate::time::Instant::now();
    renderer.mirror().present(start);
    renderer.mirror().present(start + Duration::from_millis(5));
    let moving = read(renderer);
    let value = uniform(&moving);
    assert!(
        value > 0.0 && value < 1.0,
        "the effect moves with the press motion: {value}"
    );
    renderer.mirror().present(start + Duration::from_millis(15));
    moving
}

/// A custom part whose uniforms are a `Driven` over the interaction state:
/// a press moves the realized operand, and the member's live sample
/// carries the pressed uniforms with no re-recording and no frame
/// (water-rs/waterui#1788, water-rs/waterui#2006). The mirror mount has no
/// runtime window to dispatch an `InputEvent` through, so the test calls
/// the renderer entry that dispatch calls for `InputEvent::PointerDown`;
/// `a_press_keeps_the_same_member_and_group` covers the dispatched event
/// on a runtime.
#[test]
fn a_press_moves_the_members_effect_live() {
    let mut renderer = test_renderer_with_theme(MinimalTestTheme {
        chrome: glass_plan(vec![]),
        ..Default::default()
    });
    let effect = Driven::new(|inputs: &Inputs<'_, ()>| {
        MaterialEffect::new(vec![if inputs.state.contains(InteractionState::PRESSED) {
            1.0
        } else {
            0.0
        }])
    });
    let mut env = pumped_test_environment();
    env.install(super::invisible_chrome().custom(Custom::new(
        (effect,),
        |recorder, _frame, (effect,)| {
            recorder.backdrop_material(chrome_rect(), GLASS_SHADER, GLASS, effect);
        },
    )));
    mirror_frame_in(&mut renderer, &env, tap_view());
    let member = mirror_chrome_layers(&renderer)[0];
    let chrome = {
        let chromes = renderer.hit_test.interaction.live_chromes();
        let [chrome] = <[_; 1]>::try_from(chromes).expect("the tap binds one live chrome");
        chrome
    };
    let recordings = chrome.recordings();
    let bound = |renderer: &crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine>| {
        let node = mirrored_node(renderer, member);
        let Some(BackdropEffect::Shader(effect)) = node
            .backdrop
            .as_ref()
            .expect("the member binds a sample")
            .effect()
        else {
            panic!("the member's effect is its shader effect")
        };
        effect.uniforms.clone()
    };
    assert_eq!(bound(&renderer), [0.0]);

    // What the window's dispatch calls for an `InputEvent::PointerDown`
    // with these fields.
    renderer.handle_pointer_down_with_source(
        9,
        PointerKind::Mouse,
        80.0,
        60.0,
        PointerButton::Primary,
        &env,
    );
    along_press(&renderer, bound, |uniforms| uniforms[0]);
    assert_eq!(
        bound(&renderer),
        [1.0],
        "the press moved the member's effect through its live operand",
    );
    mirror_frame_in(&mut renderer, &env, tap_view());
    assert_eq!(
        bound(&renderer),
        [1.0],
        "the next frame keeps the pressed effect"
    );
    assert_eq!(
        mirror_chrome_layers(&renderer),
        [member],
        "the press kept the member layer",
    );
    assert_eq!(
        chrome.recordings(),
        recordings,
        "the press recorded no chrome"
    );
}

/// A button whose look fills its surface with a backdrop material: a press
/// moves the member's clip to the pressed corners and its effect to the
/// pressed uniforms through live operands — the same member, no re-recording
/// (water-rs/waterui#2006).
#[test]
fn a_backdrop_button_press_moves_shape_and_effect_live() {
    let effect = Driven::new(|inputs: &Inputs<'_, ()>| {
        MaterialEffect::new(vec![if inputs.state.contains(InteractionState::PRESSED) {
            1.0
        } else {
            0.0
        }])
    });
    let base = super::invisible_chrome();
    let chrome = Chrome::new(
        Surface::new(
            CornerShape::full().pressed(Corners::from(4.0)),
            Backdrop::new(GLASS_SHADER, GLASS, effect),
        ),
        base.state_layer().clone(),
        PressFeedback::new(),
        FocusIndicator::Tint,
        base.motion().clone(),
    );
    let mut renderer = test_renderer_with_theme(
        MinimalTestTheme {
            chrome: glass_plan(vec![]),
            ..Default::default()
        }
        .with_button_chrome(chrome),
    );
    let env = pumped_test_environment();
    let view =
        || waterui_core::AnyView::new(waterui_controls::button::button("Glass").action(|| {}));
    mirror_frame_in(&mut renderer, &env, view());
    let [member] = <[_; 1]>::try_from(mirror_chrome_layers(&renderer))
        .expect("the button's backdrop fill mounts one member");
    let live = {
        let chromes = renderer.hit_test.interaction.live_chromes();
        let [chrome] = <[_; 1]>::try_from(chromes).expect("the button binds one live chrome");
        chrome
    };
    let recordings = live.recordings();
    let bound = |renderer: &crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine>| {
        let node = mirrored_node(renderer, member);
        let Some(BackdropEffect::Shader(effect)) = node
            .backdrop
            .as_ref()
            .expect("the member binds a sample")
            .effect()
        else {
            panic!("the member's effect is its shader effect")
        };
        (node.clip.clone(), effect.uniforms.clone())
    };
    let (rest_clip, rest_uniforms) = bound(&renderer);
    assert_eq!(rest_uniforms, [0.0]);

    let target = renderer
        .hit_test
        .pointer_targets
        .first()
        .expect("the button registers a pointer target")
        .bounds
        .center();
    renderer.handle_pointer_down_with_source(
        9,
        PointerKind::Mouse,
        crate::num_cast::f64_as_f32(target.x),
        crate::num_cast::f64_as_f32(target.y),
        PointerButton::Primary,
        &env,
    );
    let (moving_clip, _) = along_press(&renderer, bound, |(_, uniforms)| uniforms[0]);
    assert_ne!(moving_clip, rest_clip, "the clip moves with the effect");
    let (pressed_clip, pressed_uniforms) = bound(&renderer);
    assert_ne!(
        pressed_clip, moving_clip,
        "the clip reaches the pressed corners at the motion's end"
    );
    assert_eq!(
        pressed_uniforms,
        [1.0],
        "the press moved the effect through its operand"
    );
    assert_ne!(
        pressed_clip, rest_clip,
        "the press moved the clip to the pressed corners"
    );
    assert_eq!(
        mirror_chrome_layers(&renderer),
        [member],
        "the press kept the member"
    );
    assert_eq!(
        live.recordings(),
        recordings,
        "the press recorded no chrome"
    );
}

/// A `Shared` class whose capture is coarser than `GLASS`'s, so a group's
/// spec shows which class it was built from.
const WIDE: CaptureClass = CaptureClass::new(5);

/// What a container recipe returns for `members`: the capture class of the
/// largest member, and for each member an effect tagged with the class
/// the group resolved, the class the member recorded and the member's
/// position in the slice. Depends on the set of members, never their
/// order, except for the position tag the tests read as a set.
#[derive(Debug)]
struct LargestRecipe;

fn area(shape: &ShapeData) -> f64 {
    let bounds = shape.bounds();
    bounds.width() * bounds.height()
}

impl ContainerRecipe for LargestRecipe {
    fn capture(&self, members: &[GroupMember<'_>]) -> CaptureClass {
        members
            .iter()
            .max_by(|a, b| area(a.shape).total_cmp(&area(b.shape)))
            .expect("a group has members")
            .capture
    }

    fn effects(&self, members: &[GroupMember<'_>]) -> Vec<MaterialEffect> {
        let class = self.capture(members);
        members
            .iter()
            .enumerate()
            .map(|(index, member)| {
                MaterialEffect::new(vec![
                    tag(class.raw()),
                    tag(member.capture.raw()),
                    tag(u32::try_from(index).expect("a few members")),
                ])
            })
            .collect()
    }
}

/// A small integer as an effect uniform, exact in `f32`.
fn tag(value: u32) -> f32 {
    f32::from(u16::try_from(value).expect("test tags are small"))
}

/// `glass_plan` with `WIDE` registered and `LargestRecipe` the container
/// recipe of `GLASS_SHADER` — `OTHER_SHADER` has none.
fn container_plan(draws: Vec<ChromeDraw>) -> ChromePlan {
    let mut plan = glass_plan(draws);
    plan.captures.push((
        WIDE,
        MaterialCapture {
            scale: CaptureScale::new(0.25).expect("0.25 is a valid capture scale"),
            levels: CaptureLevels::ONE,
            pyramid: cherenkov::CapturePyramid::Box,
            grouping: MaterialGrouping::Shared,
            blend_space: cherenkov::BlendSpace::Linear,
        },
    ));
    plan.containers.push((GLASS_SHADER, Rc::new(LargestRecipe)));
    plan
}

const SMALL: Rect = Rect::new(0.0, 0.0, 8.0, 8.0);
const LARGE: Rect = Rect::new(0.0, 0.0, 40.0, 40.0);

/// A `class` material of `shader` over `shape`, whose own effect is
/// `[99]` — never a value the recipe returns.
fn sized_draw(
    class: CaptureClass,
    shader: MaterialShader,
    shape: impl Into<Live<RoundedRect>>,
) -> ChromeDraw {
    ChromeDraw {
        shape: shape.into().into_shared(),
        shader,
        capture: class,
        effect: Live::from(MaterialEffect::new(vec![99.0])).into_shared(),
    }
}

fn rounded(rect: Rect) -> RoundedRect {
    RoundedRect::from_rect(rect, 2.0)
}

/// The uniforms the mirror's member `layer` binds.
fn bound_uniforms(
    renderer: &crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine>,
    layer: cherenkov::LayerId,
) -> Vec<f32> {
    let node = mirrored_node(renderer, layer);
    let Some(BackdropEffect::Shader(effect)) = node
        .backdrop
        .as_ref()
        .expect("the member binds a sample")
        .effect()
    else {
        panic!("the member's effect is its shader effect")
    };
    effect.uniforms.clone()
}

/// The member whose clip is `rect`.
fn member_clipped_to(
    renderer: &crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine>,
    rect: Rect,
) -> cherenkov::LayerId {
    let [member] = <[_; 1]>::try_from(
        mirror_chrome_layers(renderer)
            .into_iter()
            .filter(|&member| {
                mirrored_node(renderer, member)
                    .clip
                    .as_ref()
                    .map(ShapeData::bounds)
                    == Some(rect)
            })
            .collect::<Vec<_>>(),
    )
    .expect("one member is clipped to the rect");
    member
}

/// Members of different classes under one scope whose shader has a
/// container recipe share one group built from the class the recipe
/// resolves, and each binds the effect the recipe returned for it
/// (water-rs/waterui#2834).
#[test]
fn a_containers_members_share_one_group_at_the_resolved_class() {
    let renderer = mirrored(
        tap_color("#27272A").material_group(),
        MinimalTestTheme {
            chrome: container_plan(vec![
                sized_draw(GLASS, GLASS_SHADER, rounded(SMALL)),
                sized_draw(WIDE, GLASS_SHADER, rounded(LARGE)),
            ]),
            ..Default::default()
        },
    );
    assert_eq!(mirror_chrome_layers(&renderer).len(), 2);
    assert_eq!(
        renderer.mirror().chrome_groups().chrome_group_count(),
        1,
        "one container group holds both members whatever their classes",
    );
    let small = member_clipped_to(&renderer, rounded(SMALL).bounding_box());
    let large = member_clipped_to(&renderer, rounded(LARGE).bounding_box());
    let group = |member| {
        mirrored_node(&renderer, member)
            .backdrop
            .as_ref()
            .expect("the member binds a sample")
            .group()
    };
    assert_eq!(group(small), group(large), "both sample one group");
    let specs = renderer.mirror().spec_log();
    assert_eq!(
        specs.last().map(|spec| spec.scale()),
        CaptureScale::new(0.25).ok(),
        "the group stands at the class the recipe resolved, the largest member's",
    );
    let (small, large) = (
        bound_uniforms(&renderer, small),
        bound_uniforms(&renderer, large),
    );
    assert_eq!(
        (small[..2].to_vec(), large[..2].to_vec()),
        (
            vec![tag(WIDE.raw()), tag(GLASS.raw())],
            vec![tag(WIDE.raw()), tag(WIDE.raw())],
        ),
        "each member binds the recipe's effect for it, tagged with the resolved class",
    );
    let mut positions = [small[2], large[2]];
    positions.sort_by(f32::total_cmp);
    assert_eq!(positions, [0.0, 1.0], "the recipe saw both members at once");
}

/// A live shape change of one member runs the recipe's `effects` over both
/// members again with no flush — the recipe now names the other member
/// largest.
#[test]
fn a_live_shape_change_re_resolves_every_members_effect() {
    let small = nami::binding(rounded(SMALL));
    let renderer = mirrored(
        tap_color("#27272A").material_group(),
        MinimalTestTheme {
            chrome: container_plan(vec![
                sized_draw(GLASS, GLASS_SHADER, small.map(|shape| shape)),
                sized_draw(WIDE, GLASS_SHADER, rounded(LARGE)),
            ]),
            ..Default::default()
        },
    );
    let wide_member = member_clipped_to(&renderer, rounded(LARGE).bounding_box());
    let glass_member = member_clipped_to(&renderer, rounded(SMALL).bounding_box());
    assert_eq!(bound_uniforms(&renderer, glass_member)[0], tag(WIDE.raw()));
    let group = mirrored_node(&renderer, wide_member)
        .backdrop
        .as_ref()
        .expect("the member binds a sample")
        .group();

    small.set(rounded(Rect::new(0.0, 0.0, 80.0, 80.0)));

    for member in [glass_member, wide_member] {
        assert_eq!(
            bound_uniforms(&renderer, member)[0],
            tag(GLASS.raw()),
            "the recipe re-resolved both members with no flush",
        );
    }
    assert_eq!(
        mirrored_node(&renderer, wide_member)
            .backdrop
            .as_ref()
            .expect("the member binds a sample")
            .group(),
        group,
        "a shape change keeps the group",
    );
}

/// Outside any scope a member is a group of its own and binds its own
/// effect; a shader with no recipe keeps class keying inside a scope.
#[test]
fn members_outside_a_scope_or_without_a_recipe_keep_their_own_terms() {
    let alone = mirrored(
        tap_view(),
        MinimalTestTheme {
            chrome: container_plan(vec![
                sized_draw(GLASS, GLASS_SHADER, rounded(SMALL)),
                sized_draw(WIDE, GLASS_SHADER, rounded(LARGE)),
            ]),
            ..Default::default()
        },
    );
    assert_eq!(
        alone.mirror().chrome_groups().chrome_group_count(),
        2,
        "members outside every scope are groups of their own",
    );
    for member in mirror_chrome_layers(&alone) {
        assert_eq!(
            bound_uniforms(&alone, member),
            [99.0],
            "a member outside every scope keeps the effect it recorded",
        );
    }

    let classes = mirrored(
        tap_color("#27272A").material_group(),
        MinimalTestTheme {
            chrome: container_plan(vec![
                sized_draw(GLASS, OTHER_SHADER, rounded(SMALL)),
                sized_draw(WIDE, OTHER_SHADER, rounded(LARGE)),
            ]),
            ..Default::default()
        },
    );
    assert_eq!(
        classes.mirror().chrome_groups().chrome_group_count(),
        2,
        "a shader without a recipe keys its members by class",
    );
    for member in mirror_chrome_layers(&classes) {
        assert_eq!(
            bound_uniforms(&classes, member),
            [99.0],
            "a member keeps the effect it recorded",
        );
    }
}

/// A recipe that breaks its contract: `capture` names `class`, and
/// `effects` is one short for a group of two or more when `short`.
#[derive(Debug)]
struct BrokenRecipe {
    class: CaptureClass,
    short: bool,
}

impl ContainerRecipe for BrokenRecipe {
    fn capture(&self, _: &[GroupMember<'_>]) -> CaptureClass {
        self.class
    }

    fn effects(&self, members: &[GroupMember<'_>]) -> Vec<MaterialEffect> {
        let count = if self.short && members.len() > 1 {
            members.len() - 1
        } else {
            members.len()
        };
        vec![MaterialEffect::new(vec![7.0]); count]
    }
}

/// A container scene of two `GLASS` members under `recipe`.
fn broken_container(
    recipe: BrokenRecipe,
) -> crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine> {
    let mut plan = glass_plan(vec![
        sized_draw(GLASS, GLASS_SHADER, rounded(SMALL)),
        sized_draw(GLASS, GLASS_SHADER, rounded(LARGE)),
    ]);
    plan.containers.push((GLASS_SHADER, Rc::new(recipe)));
    mirrored(
        tap_color("#27272A").material_group(),
        MinimalTestTheme {
            chrome: plan,
            ..Default::default()
        },
    )
}

/// An `effects` of the wrong length is a contract violation, and every
/// member keeps the value it last had.
#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(expected = "returned 1 effects for 2 members")
)]
fn a_recipe_returning_the_wrong_number_of_effects_is_reported() {
    let renderer = broken_container(BrokenRecipe {
        class: GLASS,
        short: true,
    });
    for member in mirror_chrome_layers(&renderer) {
        assert_eq!(
            bound_uniforms(&renderer, member),
            [7.0],
            "every member keeps the effect of its one-off resolution",
        );
    }
}

/// A recipe naming a class that is not registered is a contract
/// violation, and the group is left unbound.
#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(expected = "capture class CaptureClass(77), which is not registered")
)]
fn a_recipe_naming_an_unregistered_class_is_reported() {
    let renderer = broken_container(BrokenRecipe {
        class: CaptureClass::new(77),
        short: false,
    });
    for member in mirror_chrome_layers(&renderer) {
        assert!(mirrored_node(&renderer, member).backdrop.is_none());
    }
}

/// A recipe naming a class that groups `Solo` is a contract violation, and
/// the group is left unbound.
#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(expected = "capture class CaptureClass(1), which groups Solo")
)]
fn a_recipe_naming_a_solo_class_is_reported() {
    let renderer = broken_container(BrokenRecipe {
        class: FLAT,
        short: false,
    });
    for member in mirror_chrome_layers(&renderer) {
        assert!(mirrored_node(&renderer, member).backdrop.is_none());
    }
}

/// A `MaterialEffect`'s `emission` is forwarded to the bound
/// `BackdropSample` on mount and updates live when the signal changes.
#[test]
fn material_effect_emission_reaches_mounted_backdrop_sample_and_updates_reactively() {
    use crate::renderer::HydrolysisRenderer;
    use crate::text::ParleyEngine;
    use nami::binding;

    let emission = binding([0.25_f32, 0.5, 0.75, 1.0]);
    let effect = Live::from(emission.clone())
        .map(|emit| MaterialEffect::new(vec![0.5]).emission(emit))
        .into_shared();
    let plan = glass_plan(vec![ChromeDraw {
        effect,
        ..chrome_draw(GLASS, GLASS_SHADER, vec![])
    }]);
    let mut renderer = test_renderer_with_theme(MinimalTestTheme {
        chrome: plan.clone(),
        ..Default::default()
    });
    mirror_frame_at(&mut renderer, &plan, tap_view(), DISPLAY_SCALE);
    let member = mirror_chrome_layers(&renderer)[0];
    let sample_emission = |renderer: &HydrolysisRenderer<ParleyEngine>| {
        mirrored_node(renderer, member)
            .backdrop
            .as_ref()
            .map(BackdropSample::member_emission)
    };
    assert_eq!(sample_emission(&renderer), Some([0.25, 0.5, 0.75, 1.0]));

    let updated = [0.6_f32, 0.4, 0.2, 0.8];
    emission.set(updated);
    assert_eq!(sample_emission(&renderer), Some(updated));
}

/// An `.anchored_overlay` is its own install scope: a widget theme's backdrop
/// chrome material recorded inside an overlay mounts as a `ChromeMaterial`
/// member layer, samples the window content behind the overlay, and tears down
/// its backdrop group when the overlay closes (water-rs/waterui#2003).
#[test]
fn anchored_overlay_hosts_backdrop_chrome_material_samples_background_and_cleans_up() {
    use waterui::metadata::anchored_overlay::{AnchorEdge, AnchoredOverlay};
    use waterui_layout::stack::{vstack, zstack};

    let open = Binding::container(true);
    let open_for_view = open.clone();
    let plan = glass_plan(vec![ChromeDraw {
        shape: Live::from(RoundedRect::from_rect(Rect::new(0.0, 0.0, 60.0, 36.0), 4.0))
            .into_shared(),
        shader: GLASS_SHADER,
        capture: GLASS,
        effect: Live::from(MaterialEffect::new(vec![0.0, 0.4, 0.0, 0.0])).into_shared(),
    }]);
    let theme = MinimalTestTheme {
        chrome: plan,
        ..Default::default()
    };

    let env = chrome_env(&theme.chrome);
    let mut runtime = HeadlessRuntime::new_for_tests(
        env,
        AnyViewBuilder::<AnyView>::new(move || {
            let open = open_for_view.clone();
            AnyView::new(zstack((
                Color::srgb(204, 38, 38),
                vstack((Color::transparent().size(40.0, 20.0).anchored_overlay(
                    AnchoredOverlay::new(&open, move || AnyView::new(clear_tap().size(60.0, 36.0)))
                        .edge(AnchorEdge::Bottom),
                ),)),
            )))
        }),
        WIDTH,
        HEIGHT,
        theme,
    )
    .with_scale_factor(DISPLAY_SCALE);

    let snap = runtime
        .pump_snapshot()
        .into_snapshot()
        .expect("anchored overlay with backdrop chrome material renders");
    let members = chrome_layers(&runtime);
    assert_eq!(
        members.len(),
        1,
        "the overlay's backdrop chrome material mounts one member layer"
    );
    assert_eq!(
        chrome_mount(&runtime).chrome_group_count(),
        1,
        "the overlay's member owns one backdrop group"
    );
    let overlay_frame = runtime.anchored_overlay_frames()[0];
    let center_x = crate::num_cast::f64_as_u32(overlay_frame.center().x * DISPLAY_SCALE);
    let center_y = crate::num_cast::f64_as_u32(overlay_frame.center().y * DISPLAY_SCALE);
    let idx = ((center_y * snap.width() + center_x) * 4) as usize;
    let pixel = <[u8; 4]>::try_from(&snap.rgba8()[idx..idx + 4]).expect("one RGBA pixel");
    assert!(
        pixel[0] >= 160 && pixel[1] >= 120,
        "overlay backdrop chrome must sample the red window behind it and add its green tint; got {pixel:?} at {overlay_frame:?}"
    );

    open.set(false);
    let _ = runtime.pump_snapshot();
    assert!(
        chrome_layers(&runtime).is_empty(),
        "closing the overlay unmounts its chrome material member"
    );
    assert_eq!(
        chrome_mount(&runtime).chrome_group_count(),
        0,
        "closing the overlay releases its backdrop group"
    );
    assert_eq!(
        super::capture_bytes(&runtime),
        0,
        "closing the overlay frees its backdrop capture memory"
    );
}

/// An anchored overlay starts with no enclosing `.material_group()` scope: a
/// `Shared` chrome material inside it never joins an outer group around the
/// anchor, while an inner `.material_group()` inside the overlay shares one
/// group among its own members (water-rs/waterui#2003).
#[test]
fn anchored_overlay_chrome_material_isolates_from_outer_group_and_supports_inner_group() {
    use waterui::metadata::anchored_overlay::{AnchorEdge, AnchoredOverlay};
    use waterui_layout::stack::{hstack, vstack, zstack};

    let open = Binding::container(true);
    let plan = glass_plan(vec![chrome_draw(
        GLASS,
        GLASS_SHADER,
        vec![0.0, 0.2, 0.0, 0.0],
    )]);
    let theme = MinimalTestTheme {
        chrome: plan,
        ..Default::default()
    };

    let env = chrome_env(&theme.chrome);
    let mut runtime = HeadlessRuntime::new_for_tests(
        env,
        AnyViewBuilder::<AnyView>::new(move || {
            let open = open.clone();
            AnyView::new(zstack((
                Color::srgb(204, 38, 38),
                vstack((
                    clear_tap().size(20.0, 20.0),
                    Color::transparent().size(20.0, 20.0).anchored_overlay(
                        AnchoredOverlay::new(&open, move || {
                            AnyView::new(vstack((
                                clear_tap().size(20.0, 20.0),
                                hstack((
                                    clear_tap().size(20.0, 20.0),
                                    clear_tap().size(20.0, 20.0),
                                ))
                                .material_group(),
                            )))
                        })
                        .edge(AnchorEdge::Bottom),
                    ),
                ))
                .material_group(),
            )))
        }),
        WIDTH,
        HEIGHT,
        theme,
    )
    .with_scale_factor(DISPLAY_SCALE);

    let _ = runtime.pump_snapshot();
    let members = chrome_layers(&runtime);
    assert_eq!(
        members.len(),
        4,
        "outer member + ungrouped overlay member + two grouped overlay members"
    );
    // 1 outer group + 1 solo/ungrouped overlay member + 1 inner overlay group = 3 groups.
    assert_eq!(
        chrome_mount(&runtime).chrome_group_count(),
        3,
        "outer group, ungrouped overlay member, and inner overlay group must stay distinct"
    );
    let outer_group = member_group(&runtime, members[0]);
    let overlay_solo_group = member_group(&runtime, members[1]);
    let overlay_inner_a = member_group(&runtime, members[2]);
    let overlay_inner_b = member_group(&runtime, members[3]);
    assert_ne!(
        outer_group, overlay_solo_group,
        "an ungrouped overlay member must not join the anchor's outer material group"
    );
    assert_ne!(
        outer_group, overlay_inner_a,
        "an overlay's inner material group must not join the anchor's outer material group"
    );
    assert_eq!(
        overlay_inner_a, overlay_inner_b,
        "members inside an overlay's own .material_group() share one backdrop group"
    );
}

#[cfg(feature = "menu")]
fn open_text_field_context_menu(runtime: &mut HeadlessRuntime) {
    use crate::platform::{KeyCode, KeyState, Modifiers};
    use waterui_graphics::input::{Code, Key};

    let _ = runtime.pump_snapshot();
    let field_bounds = runtime.renderer().text_editing.text_input_targets[0].bounds;
    let cx = crate::num_cast::f64_as_f32(field_bounds.center().x);
    let cy = crate::num_cast::f64_as_f32(field_bounds.center().y);
    for event in [
        InputEvent::PointerDown {
            id: 1,
            x: cx,
            y: cy,
            button: PointerButton::Primary,
            kind: PointerKind::Mouse,
        },
        InputEvent::PointerUp {
            id: 1,
            x: cx,
            y: cy,
            button: PointerButton::Primary,
            kind: PointerKind::Mouse,
        },
        InputEvent::Key {
            key: KeyCode::Character("a".to_string()),
            logical_key: Key::Character("a".into()),
            physical_code: Code::KeyA,
            repeat: false,
            state: KeyState::Pressed,
            modifiers: Modifiers {
                super_key: true,
                ..Modifiers::default()
            },
        },
    ] {
        runtime.push_input_event(event);
    }
    let _ = runtime.pump_snapshot();

    let rx = crate::num_cast::f64_as_f32(field_bounds.x0 + 8.0);
    runtime.push_input_event(InputEvent::PointerDown {
        id: 1,
        x: rx,
        y: cy,
        button: PointerButton::Secondary,
        kind: PointerKind::Mouse,
    });
    runtime.push_input_event(InputEvent::PointerUp {
        id: 1,
        x: rx,
        y: cy,
        button: PointerButton::Secondary,
        kind: PointerKind::Mouse,
    });
}

/// The text context menu overlay (`render_active_text_context_menu_overlay`)
/// records its `MenuLook` panel and separators layered through `draw_context`
/// rather than `record_picture`, so a theme emitting `backdrop_material` for
/// menu surfaces renders and samples the backdrop behind the menu without
/// panicking (water-rs/waterui#2003).
#[cfg(feature = "menu")]
#[test]
fn text_context_menu_overlay_hosts_backdrop_chrome_material() {
    use crate::renderer::input::ActiveTextContextMenu;
    use waterui_controls::text_field::field;
    use waterui_layout::stack::zstack;

    let value = Binding::container(waterui_core::Str::from("hello"));
    let look = MinimalTestTheme::menu_look().presentation_panel(|recorder, sample| {
        recorder.backdrop_material(
            RoundedRect::from_rect(sample.surface, 8.0),
            GLASS_SHADER,
            GLASS,
            MaterialEffect::new(vec![0.45, 0.0, 0.0, 0.0]),
        );
    });
    let theme = MinimalTestTheme {
        chrome: glass_plan(Vec::new()),
        ..Default::default()
    }
    .with_menu_look(look);

    let mut runtime = HeadlessRuntime::new_for_tests(
        pumped_test_environment(),
        AnyViewBuilder::<AnyView>::new(move || {
            AnyView::new(zstack((
                Color::srgb(30, 58, 138),
                field("Name", &value).width(120.0).height(28.0),
            )))
        }),
        WIDTH,
        HEIGHT,
        theme,
    )
    .with_scale_factor(DISPLAY_SCALE);

    open_text_field_context_menu(&mut runtime);

    let snap = runtime
        .pump_snapshot()
        .into_snapshot()
        .expect("text context menu overlay with backdrop chrome material renders");
    let menu_bounds = match runtime
        .renderer()
        .text_editing
        .active_text_context_menu
        .as_ref()
        .expect("text context menu overlay must be open")
    {
        ActiveTextContextMenu::Overlay { overlay, .. } => overlay.bounds,
        ActiveTextContextMenu::NativeWindow { .. } => {
            panic!("headless text context menu must be a drawn overlay")
        }
    };
    assert_eq!(
        chrome_layers(&runtime).len(),
        1,
        "text context menu overlay must mount one backdrop chrome material layer"
    );
    assert_eq!(
        chrome_mount(&runtime).chrome_group_count(),
        1,
        "text context menu overlay must own one backdrop group"
    );
    let px_x = crate::num_cast::f64_as_u32(
        (menu_bounds.x1 - 4.0).max(menu_bounds.x0 + 2.0) * DISPLAY_SCALE,
    )
    .min(snap.width().saturating_sub(1));
    let px_y = crate::num_cast::f64_as_u32(
        (menu_bounds.y1 - 4.0).max(menu_bounds.y0 + 2.0) * DISPLAY_SCALE,
    )
    .min(snap.height().saturating_sub(1));
    let idx = ((px_y * snap.width() + px_x) * 4) as usize;
    let pixel = <[u8; 4]>::try_from(&snap.rgba8()[idx..idx + 4]).expect("one RGBA pixel");
    assert!(
        pixel[0] >= 120 && pixel[2] >= 100,
        "text context menu backdrop chrome must sample the blue window behind it and add its red tint; got {pixel:?} at {menu_bounds:?}"
    );
}
