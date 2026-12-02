//! water-rs/hydrolysis#177 + water-rs/waterui#1292 — the action environment
//! contract is **order-independent within a modifier chain**: a
//! `.gesture`/`.action`/`on_hover_*` handler sees the environment its modified
//! view resolves in, so `.state(&v)` extracts whether it is applied before or
//! after the handler modifier in the chain.
//!
//! The contract is decided on two fronts:
//!
//! - `extract`'s panic names the requirement: "install the value with
//!   `.state(&value)` on the handler's view or one of its ancestors"
//!   (waterui `core/src/foundation/extract.rs`) — position inside the chain no
//!   longer matters;
//! - every dispatch path in this backend resolves the handler against the env
//!   the observer's content resolved in — the wrapper node stores the
//!   environment walked down through the content's leading env-only wrappers
//!   (`With`/a11y scope installs and nested handler layers), and
//!   `apply_gesture_observer`, `emit_gesture_observer_accessibility`,
//!   `apply_on_event`, the press path and keyboard activation invoke
//!   `captured_env.layered_on(runtime_env)` with it.
//!
//! What regressed in 1ec6cd4d..4332751c (#177) was dispatch order, not
//! environment resolution, and what #1292 adds is that installs *between* the
//! view and its handler are part of the resolved environment too — the handler
//! wrapper peels the content's leading `With`/handler layers once at build and
//! keeps the resolved env.
//!
//! Each test below pins one dispatch path on one runtime against both
//! modifier orders.

use std::cell::RefCell;
use std::rc::Rc;

use accesskit::{Action, ActionRequest, NodeId, Role, TreeId, TreeUpdate};
use waterui::accessibility::AccessibilityRole;
use waterui::gesture::{DragEvent, DragGesture, TapEvent, TapGesture};
use waterui::layout::Point;
use waterui::style::Anchor;
use waterui::{AnyView, Binding, Color, ViewExt as _};
use waterui_core::Environment;
use waterui_core::extract::State;
use waterui_core::handler::AnyViewBuilder;
use waterui_interaction::event::{HoverEvent, HoverMove};
use waterui_layout::stack::hstack;

use super::{MinimalTestTheme, test_environment};
use crate::FontFamilyResolution;
use crate::platform::{InputEvent, KeyCode, KeyState, Modifiers, PointerButton, PointerKind};
use crate::runner::SemanticRuntime;
use crate::{HeadlessRuntime, keyboard_types};

const POINTER_ID: u64 = 9;
const WINDOW_WIDTH: u32 = 800;
const WINDOW_HEIGHT: u32 = 600;
const HANDLE_WIDTH: f32 = 20.0;

/// What the action records per fire: `(sizes[0], grab)`. `None` entries mark a
/// fire that ran but could not extract the `State` — the `Option` keeps the
/// action alive on builds where the env cannot satisfy the extractor so a
/// missing install is a wrong answer, not a panic.
type Fired = Rc<RefCell<Vec<(Option<f32>, Option<f32>)>>>;

type OptState<T> = Option<State<Binding<T>>>;

fn fired_sink() -> Fired {
    Rc::new(RefCell::new(Vec::new()))
}

fn runtime_with(view: AnyView) -> HeadlessRuntime {
    runtime_with_env(test_environment(), view)
}

fn runtime_with_env(env: Environment, view: AnyView) -> HeadlessRuntime {
    let view = RefCell::new(Some(view));
    let builder = AnyViewBuilder::<AnyView>::new(move || {
        view.borrow_mut()
            .take()
            .expect("the test view is built once")
    });
    let mut runtime = HeadlessRuntime::new_for_tests(
        env,
        builder,
        WINDOW_WIDTH,
        WINDOW_HEIGHT,
        MinimalTestTheme::default(),
    );
    for _ in 0..4 {
        let _ = runtime.pump(false);
    }
    runtime
}

fn pointer_down(runtime: &mut HeadlessRuntime, x: f32, y: f32) {
    runtime.push_input_event(InputEvent::PointerDown {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x,
        y,
        button: PointerButton::Primary,
    });
    let _ = runtime.pump(false);
}

fn pointer_move(runtime: &mut HeadlessRuntime, x: f32, y: f32) {
    runtime.push_input_event(InputEvent::PointerMove {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x,
        y,
    });
    let _ = runtime.pump(false);
}

fn pointer_up(runtime: &mut HeadlessRuntime, x: f32, y: f32) {
    runtime.push_input_event(InputEvent::PointerUp {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x,
        y,
        button: PointerButton::Primary,
    });
    let _ = runtime.pump(false);
}

fn key(runtime: &mut HeadlessRuntime, key: KeyCode, state: KeyState) {
    runtime.push_input_event(InputEvent::Key {
        logical_key: key.to_w3c_key(),
        physical_code: keyboard_types::Code::Unidentified,
        repeat: false,
        key,
        state,
        modifiers: Modifiers::default(),
    });
    let _ = runtime.pump(false);
}

/// The issue's shape verbatim: a 20-point handle between two plain panes. The
/// handle view is where the modifier order under test is applied.
fn split(handle: AnyView) -> AnyView {
    AnyView::new(
        hstack((
            AnyView::new(Color::srgb_hex("#18181B")),
            handle,
            AnyView::new(Color::srgb_hex("#27272A")),
        ))
        .spacing(0.0),
    )
}

/// The drag action body both orders share: extract `State` optionally so the
/// action still runs when the environment cannot satisfy the extractor —
/// which is what a regression to the old contract produces.
fn record_fired(fired: &Fired, sizes: OptState<Vec<f32>>, grab: OptState<f32>) {
    fired.borrow_mut().push((
        sizes.map(|State(s)| s.get_mut()[0]),
        grab.map(|State(g)| *g.get_mut()),
    ));
}

fn drag_action(fired: Fired) -> impl Fn(DragEvent, OptState<Vec<f32>>, OptState<f32>) {
    move |_drag: DragEvent, sizes: OptState<Vec<f32>>, grab: OptState<f32>| {
        record_fired(&fired, sizes, grab);
    }
}

fn tap_action(fired: Fired) -> impl Fn(TapEvent, OptState<Vec<f32>>, OptState<f32>) {
    move |_tap: TapEvent, sizes: OptState<Vec<f32>>, grab: OptState<f32>| {
        record_fired(&fired, sizes, grab);
    }
}

fn state_action(fired: Fired) -> impl Fn(OptState<Vec<f32>>, OptState<f32>) {
    move |sizes: OptState<Vec<f32>>, grab: OptState<f32>| {
        record_fired(&fired, sizes, grab);
    }
}

fn state_bindings() -> (Binding<Vec<f32>>, Binding<f32>) {
    (nami::binding(vec![400.0, 393.0]), nami::binding(0.0_f32))
}

fn handle() -> AnyView {
    AnyView::new(Color::srgb_hex("#3F3F46").width(HANDLE_WIDTH))
}

#[expect(
    clippy::similar_names,
    reason = "the names follow the fixture domain vocabulary; renaming would obscure rather than clarify"
)]
fn assert_all_extracted(fired: &Fired, path: &str) {
    let fires = fired.borrow();
    assert!(
        !fires.is_empty(),
        "{path}: the action never fired — it must run and extract"
    );
    assert!(
        fires.iter().all(|fire| *fire == (Some(400.0), Some(0.0))),
        "{path}: every fire must extract the `.state` values, got {fires:?}"
    );
}

// ---------------------------------------------------------------------------
// Rendered runtime — `KeyboardActivation::PressRelease` (hit_test.rs:166-178).
// ---------------------------------------------------------------------------

/// `.state` between the view and `.gesture` — the #1292 order: the installs
/// sit inside the observer's own modifier chain and must extract identically.
#[test]
fn drag_gesture_extracts_state_installed_between_view_and_gesture() {
    let fired = fired_sink();
    let (sizes, grab) = state_bindings();
    let fired_for_view = Rc::clone(&fired);
    let view = handle()
        .state(&sizes)
        .state(&grab)
        .gesture(DragGesture::new(0.0), drag_action(fired_for_view));
    let mut runtime = runtime_with(split(AnyView::new(view)));

    pointer_down(&mut runtime, 400.0, 300.0);
    pointer_move(&mut runtime, 430.0, 300.0);

    assert_all_extracted(&fired, "drag gesture, state-then-handler order");
}

/// `.gesture` first, `.state` after — the installs land on an ancestor of the
/// handler's view and every fire extracts them.
#[test]
fn drag_gesture_extracts_state_installed_on_an_ancestor() {
    let fired = fired_sink();
    let (sizes, grab) = state_bindings();
    let view = handle()
        .gesture(DragGesture::new(0.0), drag_action(Rc::clone(&fired)))
        .state(&sizes)
        .state(&grab);
    let mut runtime = runtime_with(split(AnyView::new(view)));

    pointer_down(&mut runtime, 400.0, 300.0);
    pointer_move(&mut runtime, 430.0, 300.0);

    assert_all_extracted(&fired, "drag gesture, handler-then-state order");
}

/// Tap resolves through the same captured-env `layered_action` (metadata.rs).
#[test]
fn tap_gesture_extracts_state_installed_on_an_ancestor() {
    let fired = fired_sink();
    let (sizes, grab) = state_bindings();
    let view = handle()
        .gesture(TapGesture::new(), tap_action(Rc::clone(&fired)))
        .state(&sizes)
        .state(&grab);
    let mut runtime = runtime_with(split(AnyView::new(view)));

    pointer_down(&mut runtime, 400.0, 300.0);
    pointer_up(&mut runtime, 400.0, 300.0);

    assert_all_extracted(&fired, "tap gesture, handler-then-state order");
}

/// Tap with the installs between the view and `.gesture` — same action env as
/// the ancestor order.
#[test]
fn tap_gesture_extracts_state_installed_between_view_and_gesture() {
    let fired = fired_sink();
    let (sizes, grab) = state_bindings();
    let view = handle()
        .state(&sizes)
        .state(&grab)
        .gesture(TapGesture::new(), tap_action(Rc::clone(&fired)));
    let mut runtime = runtime_with(split(AnyView::new(view)));

    pointer_down(&mut runtime, 400.0, 300.0);
    pointer_up(&mut runtime, 400.0, 300.0);

    assert_all_extracted(&fired, "tap gesture, state-then-handler order");
}

/// `on_tap` is a `TapGesture` observer spelled without the gesture argument —
/// the state-then-handler order extracts identically here too.
#[test]
fn on_tap_extracts_state_installed_between_view_and_handler() {
    let fired = fired_sink();
    let (sizes, grab) = state_bindings();
    let view = handle().state(&sizes).state(&grab).on_tap({
        let fired = Rc::clone(&fired);
        move |sizes: OptState<Vec<f32>>, grab: OptState<f32>| {
            fired.borrow_mut().push((
                sizes.map(|State(s)| s.get_mut()[0]),
                grab.map(|State(g)| *g.get_mut()),
            ));
        }
    });
    let mut runtime = runtime_with(split(AnyView::new(view)));

    pointer_down(&mut runtime, 400.0, 300.0);
    pointer_up(&mut runtime, 400.0, 300.0);

    assert_all_extracted(&fired, "on_tap, state-then-handler order");
}

/// Press/keyboard: with a `Chrome` installed, a tap activates
/// through `register_interactive_pointer_target_with_keyboard` rather than the
/// recognizer — still `captured_env.layered_on(runtime_env)` (metadata.rs).
#[test]
fn press_activation_extracts_state_installed_on_an_ancestor() {
    let mut env = test_environment();
    env.install(super::invisible_chrome());
    let fired = fired_sink();
    let (sizes, grab) = state_bindings();
    let view = handle()
        .gesture(TapGesture::new(), tap_action(Rc::clone(&fired)))
        .state(&sizes)
        .state(&grab);
    let mut runtime = runtime_with_env(env, split(AnyView::new(view)));

    pointer_down(&mut runtime, 400.0, 300.0);
    pointer_up(&mut runtime, 400.0, 300.0);

    assert_all_extracted(&fired, "press activation, handler-then-state order");
}

/// Press activation with the installs between the view and `.gesture`.
#[test]
fn press_activation_extracts_state_installed_between_view_and_gesture() {
    let mut env = test_environment();
    env.install(super::invisible_chrome());
    let fired = fired_sink();
    let (sizes, grab) = state_bindings();
    let view = handle()
        .state(&sizes)
        .state(&grab)
        .gesture(TapGesture::new(), tap_action(Rc::clone(&fired)));
    let mut runtime = runtime_with_env(env, split(AnyView::new(view)));

    pointer_down(&mut runtime, 400.0, 300.0);
    pointer_up(&mut runtime, 400.0, 300.0);

    assert_all_extracted(&fired, "press activation, state-then-handler order");
}

/// Keyboard: the pointer-down focus handoff (`hit_test.rs`) then Enter re-fires `(target.action)(self, point, env)` with the captured env.
#[test]
fn keyboard_activation_extracts_state_installed_on_an_ancestor() {
    let mut env = test_environment();
    env.install(super::invisible_chrome());
    let fired = fired_sink();
    let (sizes, grab) = state_bindings();
    let view = handle()
        .gesture(TapGesture::new(), tap_action(Rc::clone(&fired)))
        .state(&sizes)
        .state(&grab);
    let mut runtime = runtime_with_env(env, split(AnyView::new(view)));

    // Focus lands on the interactive target on press; Enter release fires it.
    pointer_down(&mut runtime, 400.0, 300.0);
    key(
        &mut runtime,
        KeyCode::Named("Enter".into()),
        KeyState::Pressed,
    );
    key(
        &mut runtime,
        KeyCode::Named("Enter".into()),
        KeyState::Released,
    );
    pointer_up(&mut runtime, 400.0, 300.0);

    assert_all_extracted(&fired, "keyboard activation, handler-then-state order");
}

/// `on_hover_enter` is `Metadata<OnEvent>` — a different observer type than
/// `GestureObserver`, same captured-env resolution (`apply_on_event`).
#[test]
fn hover_enter_extracts_state_installed_on_an_ancestor() {
    let fired = fired_sink();
    let (sizes, grab) = state_bindings();
    let view = handle()
        .on_hover_enter(state_action(Rc::clone(&fired)))
        .state(&sizes)
        .state(&grab);
    let mut runtime = runtime_with(split(AnyView::new(view)));

    pointer_move(&mut runtime, 400.0, 300.0);

    assert_all_extracted(&fired, "hover enter, handler-then-state order");
}

/// `on_hover_enter` with the installs between the view and the handler.
#[test]
fn hover_enter_extracts_state_installed_between_view_and_handler() {
    let fired = fired_sink();
    let (sizes, grab) = state_bindings();
    let view = handle()
        .state(&sizes)
        .state(&grab)
        .on_hover_enter(state_action(Rc::clone(&fired)));
    let mut runtime = runtime_with(split(AnyView::new(view)));

    pointer_move(&mut runtime, 400.0, 300.0);

    assert_all_extracted(&fired, "hover enter, state-then-handler order");
}

/// water-rs/waterui#1292's exact repro: `v.state(&b).on_hover_exit(h)` —
/// exiting the handle must deliver `b`, not panic in `extract_or_panic`.
/// The handler extracts `State` non-optionally, so the old contract panics on
/// dispatch instead of recording a missing extraction.
#[test]
fn hover_exit_delivers_state_installed_between_view_and_handler() {
    let fired: Rc<RefCell<Vec<i32>>> = Rc::new(RefCell::new(Vec::new()));
    let hovered: Binding<i32> = nami::binding(0_i32);
    let fired_for_view = Rc::clone(&fired);
    let view = handle()
        .state(&hovered)
        .on_hover_exit(move |State(count): State<Binding<i32>>| {
            fired_for_view.borrow_mut().push(*count.get_mut());
        });
    let mut runtime = runtime_with(split(AnyView::new(view)));

    pointer_move(&mut runtime, 400.0, 300.0);
    pointer_move(&mut runtime, 10.0, 10.0);

    assert_eq!(
        *fired.borrow(),
        vec![0],
        "hover exit must deliver the `.state` value installed between the view and the handler"
    );
}

/// water-rs/waterui#3701: the mouse leaving the window arrives as a
/// `PointerCancel` with no button held; it must end the hover and run the
/// exit handler.
#[test]
fn mouse_cancel_without_a_press_runs_hover_exit() {
    let exits = Rc::new(RefCell::new(0_u32));
    let exits_for_view = Rc::clone(&exits);
    let view = handle().on_hover_exit(move || *exits_for_view.borrow_mut() += 1);
    let mut runtime = runtime_with(split(AnyView::new(view)));

    pointer_move(&mut runtime, 400.0, 300.0);
    assert_eq!(*exits.borrow(), 0, "hovering does not exit");
    runtime.push_input_event(InputEvent::PointerCancel {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
    });
    let _ = runtime.pump(false);

    assert_eq!(*exits.borrow(), 1, "leaving the window ends the hover");
}

/// The reverse spelling — `v.on_hover_exit(h).state(&b)` — resolves to the
/// same environment.
#[test]
fn hover_exit_delivers_state_installed_on_an_ancestor() {
    let fired: Rc<RefCell<Vec<i32>>> = Rc::new(RefCell::new(Vec::new()));
    let hovered: Binding<i32> = nami::binding(0_i32);
    let fired_for_view = Rc::clone(&fired);
    let view = handle()
        .on_hover_exit(move |State(count): State<Binding<i32>>| {
            fired_for_view.borrow_mut().push(*count.get_mut());
        })
        .state(&hovered);
    let mut runtime = runtime_with(split(AnyView::new(view)));

    pointer_move(&mut runtime, 400.0, 300.0);
    pointer_move(&mut runtime, 10.0, 10.0);

    assert_eq!(
        *fired.borrow(),
        vec![0],
        "hover exit must deliver the ancestor `.state` value"
    );
}

#[test]
fn on_hover_tracks_enter_and_exit_with_state_in_both_placements() {
    for state_after in [false, true] {
        let hovered: Binding<bool> = nami::binding(false);
        let transitions: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&transitions);
        let handler = move |is_hovered: bool, State(flag): State<Binding<bool>>| {
            sink.borrow_mut().push(is_hovered);
            flag.set(is_hovered);
        };
        let view = if state_after {
            AnyView::new(handle().on_hover(handler).state(&hovered))
        } else {
            AnyView::new(handle().state(&hovered).on_hover(handler))
        };
        let mut runtime = runtime_with(split(view));

        pointer_move(&mut runtime, 400.0, 300.0);
        assert!(*hovered.get_mut(), "enter must set hovered state to true");
        assert_eq!(*transitions.borrow(), vec![true]);

        pointer_move(&mut runtime, 10.0, 10.0);
        assert!(!*hovered.get_mut(), "exit must set hovered state to false");
        assert_eq!(*transitions.borrow(), vec![true, false]);
    }
}

#[test]
fn on_hover_delivers_false_on_pointer_cancel() {
    let transitions: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&transitions);
    let hovered: Binding<bool> = nami::binding(false);
    let view = handle()
        .on_hover(move |is_hovered: bool, State(flag): State<Binding<bool>>| {
            sink.borrow_mut().push(is_hovered);
            flag.set(is_hovered);
        })
        .state(&hovered);
    let mut runtime = runtime_with(split(AnyView::new(view)));

    pointer_move(&mut runtime, 400.0, 300.0);
    assert!(*hovered.get_mut());
    runtime.push_input_event(InputEvent::PointerCancel {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
    });
    let _ = runtime.pump(false);

    assert!(!*hovered.get_mut());
    assert_eq!(*transitions.borrow(), vec![true, false]);
}

/// Repeated `.state` of the same type binds positionally — `.state(&a)` feeds
/// the first `State<Binding<i32>>` parameter, `.state(&b)` the second — and the
/// order is identical whether the installs sit inside or outside the handler.
#[test]
#[expect(
    clippy::similar_names,
    reason = "the names follow the fixture domain vocabulary; renaming would obscure rather than clarify"
)]
fn repeated_state_binding_order_is_identical_in_both_placements() {
    let first: Binding<i32> = nami::binding(1_i32);
    let second: Binding<i32> = nami::binding(2_i32);
    let record = |sink: Rc<RefCell<Vec<(i32, i32)>>>| {
        move |State(a): State<Binding<i32>>, State(b): State<Binding<i32>>| {
            sink.borrow_mut().push((*a.get_mut(), *b.get_mut()));
        }
    };

    let inside_fired: Rc<RefCell<Vec<(i32, i32)>>> = Rc::new(RefCell::new(Vec::new()));
    let inside = handle()
        .state(&first)
        .state(&second)
        .on_hover_exit(record(Rc::clone(&inside_fired)));
    let mut runtime = runtime_with(split(AnyView::new(inside)));
    pointer_move(&mut runtime, 400.0, 300.0);
    pointer_move(&mut runtime, 10.0, 10.0);

    let outside_fired: Rc<RefCell<Vec<(i32, i32)>>> = Rc::new(RefCell::new(Vec::new()));
    let outside = handle()
        .on_hover_exit(record(Rc::clone(&outside_fired)))
        .state(&first)
        .state(&second);
    let mut runtime = runtime_with(split(AnyView::new(outside)));
    pointer_move(&mut runtime, 400.0, 300.0);
    pointer_move(&mut runtime, 10.0, 10.0);

    let inside_fires = inside_fired.borrow().clone();
    let outside_fires = outside_fired.borrow().clone();
    assert_eq!(
        inside_fires, outside_fires,
        "positional `State<Binding<i32>>` binding order must not depend on placement"
    );
    assert_eq!(
        inside_fires,
        vec![(1, 2)],
        "the first `.state` call feeds the first parameter in both spellings"
    );
}

/// water-rs/waterui#2743 — a `HoverMove` handler reads `HoverEvent::location`
/// in its own view's space. Registrations are node-local and the pointer
/// arrives in window space, so the dispatcher maps the point through the
/// region's inverse hit transform: a translated view and a scaled one both
/// see local coordinates.
#[test]
fn hover_move_location_is_view_local() {
    let record = |sink: Rc<RefCell<Vec<(f32, f32)>>>| {
        move |event: HoverEvent| {
            sink.borrow_mut()
                .push((event.location().x, event.location().y));
        }
    };

    // The handle sits at x = 390 between two 390-point panes.
    let translated_fired = Rc::new(RefCell::new(Vec::new()));
    let translated = handle().event(HoverMove, record(Rc::clone(&translated_fired)));
    let mut runtime = runtime_with(split(AnyView::new(translated)));
    pointer_move(&mut runtime, 400.0, 300.0);
    assert_eq!(
        translated_fired.borrow().last().copied(),
        Some((10.0, 300.0)),
        "a translated view's hover location must be relative to its own origin"
    );

    // Doubled from its top-left corner: window (400, 300) is local (5, 150).
    let scaled_fired = Rc::new(RefCell::new(Vec::new()));
    let scaled = handle()
        .event(HoverMove, record(Rc::clone(&scaled_fired)))
        .scale_from(2.0, Anchor::TOP_LEFT);
    let mut runtime = runtime_with(split(AnyView::new(scaled)));
    pointer_move(&mut runtime, 400.0, 300.0);
    assert_eq!(
        scaled_fired.borrow().last().copied(),
        Some((5.0, 150.0)),
        "a scaled view's hover location must be mapped through the inverse transform"
    );
}

/// water-rs/waterui#2749 — gesture events are delivered in their view's own
/// space through the region's inverse hit transform, not as an offset from
/// the window bounding box: on a handle doubled from its top-left corner at
/// window x = 390, a tap at window (410, 20) is local (10, 10) and a drag's
/// 40-point window translation is 20 local points.
#[test]
fn gesture_event_locations_are_view_local_under_scale() {
    let taps = Rc::new(RefCell::new(Vec::new()));
    let tapped = handle()
        .gesture(TapGesture::new(), {
            let taps = Rc::clone(&taps);
            move |event: TapEvent| taps.borrow_mut().push(event.location())
        })
        .scale_from(2.0, Anchor::TOP_LEFT);
    let mut runtime = runtime_with(split(AnyView::new(tapped)));
    pointer_down(&mut runtime, 410.0, 20.0);
    pointer_up(&mut runtime, 410.0, 20.0);
    assert_eq!(
        taps.borrow().as_slice(),
        [Point::new(10.0, 10.0)],
        "a scaled view's tap location must be mapped through the inverse transform"
    );

    let drags = Rc::new(RefCell::new(Vec::new()));
    let dragged = handle()
        .gesture(DragGesture::new(0.0), {
            let drags = Rc::clone(&drags);
            move |event: DragEvent| {
                drags
                    .borrow_mut()
                    .push((event.location(), event.translation()));
            }
        })
        .scale_from(2.0, Anchor::TOP_LEFT);
    let mut runtime = runtime_with(split(AnyView::new(dragged)));
    pointer_down(&mut runtime, 410.0, 20.0);
    pointer_move(&mut runtime, 450.0, 20.0);
    assert_eq!(
        drags.borrow().last().copied(),
        Some((Point::new(30.0, 10.0), Point::new(20.0, 0.0))),
        "a scaled view's drag location maps as a point and its translation as a vector"
    );
}

// ---------------------------------------------------------------------------
// Semantic runtime — `KeyboardActivation::Semantic` (hit_test.rs:166-178):
// dispatch goes through the accessibility tree's Activate action.
// ---------------------------------------------------------------------------

fn semantic_runtime_with(view: AnyView) -> SemanticRuntime {
    let view = RefCell::new(Some(view));
    SemanticRuntime::new(
        Environment::new(),
        AnyViewBuilder::<AnyView>::new(move || {
            view.borrow_mut()
                .take()
                .expect("the test view is built once")
        }),
        WINDOW_WIDTH,
        WINDOW_HEIGHT,
        FontFamilyResolution::Strict,
    )
}

fn semantic_update(runtime: &mut SemanticRuntime) -> TreeUpdate {
    for _ in 0..64 {
        let _ = runtime.pump();
        if runtime.is_settled() {
            break;
        }
    }
    assert!(
        !runtime.has_pending_semantic_update(),
        "semantic runtime never settled"
    );
    runtime
        .accessibility_tree()
        .expect("the pump emitted no tree update")
}

fn first_of_role(update: &TreeUpdate, role: Role) -> NodeId {
    update
        .nodes
        .iter()
        .find_map(|(id, node)| (node.role() == role).then_some(*id))
        .unwrap_or_else(|| panic!("no {role:?} node in the semantic tree"))
}

fn semantic_action(runtime: &mut SemanticRuntime, action: Action, target: NodeId) {
    assert!(
        runtime.perform_accessibility_action(ActionRequest {
            action,
            target_node: target,
            target_tree: TreeId::ROOT,
            data: None,
        }),
        "the accessibility {action:?} changed nothing"
    );
    let _ = semantic_update(runtime);
}

fn semantic_key(runtime: &mut SemanticRuntime, key: KeyCode) {
    runtime.push_input_event(InputEvent::Key {
        logical_key: key.to_w3c_key(),
        physical_code: keyboard_types::Code::Unidentified,
        repeat: false,
        key,
        state: KeyState::Pressed,
        modifiers: Modifiers::default(),
    });
    let _ = semantic_update(runtime);
}

/// The Tap observer emits a Button node when `AccessibilityRole` is in the
/// apply-time env; Activate resolves through the same captured env
/// (`emit_gesture_observer_accessibility`).
#[test]
fn semantic_activate_extracts_state_installed_on_an_ancestor() {
    let fired = fired_sink();
    let (sizes, grab) = state_bindings();
    let view = handle()
        .gesture(TapGesture::new(), tap_action(Rc::clone(&fired)))
        .a11y_role(AccessibilityRole::Button)
        .state(&sizes)
        .state(&grab);
    let mut runtime = semantic_runtime_with(split(AnyView::new(view)));

    let update = semantic_update(&mut runtime);
    let node = first_of_role(&update, Role::Button);
    semantic_action(&mut runtime, Action::Click, node);

    assert_all_extracted(&fired, "semantic activate, handler-then-state order");
}

/// The #1292 order on the semantic path: installs between the view and
/// `.gesture` reach the Activate action's captured env too.
#[test]
fn semantic_activate_extracts_state_installed_between_view_and_gesture() {
    let fired = fired_sink();
    let (sizes, grab) = state_bindings();
    let view = handle()
        .state(&sizes)
        .state(&grab)
        .gesture(TapGesture::new(), tap_action(Rc::clone(&fired)))
        .a11y_role(AccessibilityRole::Button);
    let mut runtime = semantic_runtime_with(split(AnyView::new(view)));

    let update = semantic_update(&mut runtime);
    let node = first_of_role(&update, Role::Button);
    semantic_action(&mut runtime, Action::Click, node);

    assert_all_extracted(&fired, "semantic activate, state-then-handler order");
}

/// Semantic keyboard dispatch: Enter on the focused node goes through the same
/// semantic Activate target `Action::Click` uses (hit_test.rs:166-178).
#[test]
fn semantic_keyboard_activate_extracts_state_installed_on_an_ancestor() {
    let fired = fired_sink();
    let (sizes, grab) = state_bindings();
    let view = handle()
        .gesture(TapGesture::new(), tap_action(Rc::clone(&fired)))
        .a11y_role(AccessibilityRole::Button)
        .state(&sizes)
        .state(&grab);
    let mut runtime = semantic_runtime_with(split(AnyView::new(view)));

    let update = semantic_update(&mut runtime);
    let node = first_of_role(&update, Role::Button);
    semantic_action(&mut runtime, Action::Focus, node);
    semantic_key(&mut runtime, KeyCode::Named("Enter".into()));

    assert_all_extracted(
        &fired,
        "semantic keyboard activate, handler-then-state order",
    );
}
