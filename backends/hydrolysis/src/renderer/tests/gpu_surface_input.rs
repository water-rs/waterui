//! Input delivery to a `GpuSurface` whose view handles its own input, and to a
//! `SceneView` whose content does.
//!
//! These drive the real runner path — `push_input_event` →
//! `handle_input_events` → hit-test arbitration → sink — so what they observe
//! is what a browser engine or terminal embedded in a window would observe.
//! The one link they cannot reach is the winit translation itself: a
//! `winit::event::KeyEvent` cannot be constructed outside winit (its
//! `platform_specific` field is private), so the events injected here are the
//! platform-neutral `InputEvent`s the winit layer produces, and the
//! winit-specific quirks that layer depends on are pinned separately below.

use core::num::NonZeroU32;
use core::time::Duration;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

use nami::Signal as _;
use waterui::ViewExt as _;
use waterui::component::text;
use waterui_controls::button::button;
use waterui_core::AnyView;
use waterui_core::Binding;
use waterui_core::View;
use waterui_core::handler::AnyViewBuilder;
use waterui_graphics::canvas::Canvas;
use waterui_graphics::gpu::{
    Context as GpuContext, ExternalFrameSource, ExternalFrameView, Frame as GpuFrame, FrameOutput,
};
use waterui_graphics::input::{
    Code, GesturePhase, Key, Modifiers as W3cModifiers, NamedKey, ScrollPhase, ScrollUnit,
    SurfaceInputEvent, SurfacePointerButton,
};
use waterui_graphics::{GpuContent, GpuView};
use waterui_layout::scroll::scroll;
use waterui_layout::stack::{vstack, zstack};

use super::{MinimalTestTheme, pumped_test_environment, test_environment};
use crate::HeadlessRuntime;
use crate::platform::{
    InputConventions, InputEvent, KeyCode, KeyState, Modifiers, MultiClickConfig, PointerButton,
    PointerKind, ScrollPlatform, TouchPhase,
};
use crate::renderer::ClipboardRead;

const WINDOW_WIDTH: u32 = 400;
const WINDOW_HEIGHT: u32 = 640;
const HEADER_HEIGHT: f32 = 100.0;
const SURFACE_WIDTH: f32 = 200.0;
const SURFACE_HEIGHT: f32 = 150.0;

/// Where the surface lands, in window coordinates. The 200-wide surface is
/// centred across the 400-wide window (`(400 - 200) / 2`). The root column's
/// block — the 100-high header, the stack's 10-point default spacing and the
/// 150-high surface, 260 in all — is centred in the 640-high window
/// (`docs/layout-spec.md` §4.2), so it starts at `(640 - 260) / 2 = 190` and
/// the surface sits 110 below that.
const SURFACE_ORIGIN_X: f64 = 100.0;
const SURFACE_ORIGIN_Y: f64 = 300.0;

const POINTER_ID: u64 = 7;

/// Records every event its surface receives, so a test can read them after the
/// frame that delivered them.
#[derive(Clone, Default)]
struct ProbeLog(Rc<RefCell<Vec<SurfaceInputEvent>>>);

impl ProbeLog {
    fn drain(&self) -> Vec<SurfaceInputEvent> {
        core::mem::take(&mut *self.0.borrow_mut())
    }
}

struct InputProbe;

impl GpuContent for InputProbe {
    type Params = ();

    fn setup(&mut self, _gpu: &GpuContext<'_>) {}

    fn render(&mut self, _frame: &mut GpuFrame<'_>) {}
}

/// A GPU view that draws only: it must never be handed an input event, and
/// must never take focus away from the widgets around it.
struct SilentProbe;

impl GpuContent for SilentProbe {
    type Params = ();

    fn setup(&mut self, _gpu: &GpuContext<'_>) {}

    fn render(&mut self, _frame: &mut GpuFrame<'_>) {}
}

/// The input-receiving probe as a view: the `on_input` handler is what makes
/// the surface take focus and see events; the caret query places IME panels.
fn probe_view(log: ProbeLog, caret: Option<kurbo::Rect>) -> GpuView<InputProbe> {
    GpuView::new(InputProbe)
        .on_input(move |event| log.0.borrow_mut().push(event.clone()))
        .on_ime_caret(move || caret)
}

fn runtime_with(surface: impl View) -> HeadlessRuntime {
    runtime_in(surface, test_environment())
}

/// [`runtime_with`] in an environment whose spawned tasks run: the clipboard
/// read a paste starts is one.
fn runtime_with_running_tasks(surface: impl View) -> HeadlessRuntime {
    runtime_in(surface, pumped_test_environment())
}

fn runtime_in(surface: impl View, environment: waterui_core::Environment) -> HeadlessRuntime {
    let surface = RefCell::new(Some(surface));
    let builder = AnyViewBuilder::<AnyView>::new(move || {
        let surface = surface
            .borrow_mut()
            .take()
            .expect("the probe view is built once");
        AnyView::new(vstack((
            vstack((text("header"),))
                .size(crate::num_cast::u32_as_f32(WINDOW_WIDTH), HEADER_HEIGHT),
            surface.size(SURFACE_WIDTH, SURFACE_HEIGHT),
        )))
    });
    HeadlessRuntime::new_for_tests(
        environment,
        builder,
        WINDOW_WIDTH,
        WINDOW_HEIGHT,
        MinimalTestTheme::default(),
    )
}

/// Pumps until the surface has finished its async setup, so the events a test
/// injects have a view to reach.
fn settled(runtime: &mut HeadlessRuntime, start: Instant) {
    for frame in 0..4 {
        let _ = runtime.pump_at(false, start + Duration::from_millis(frame * 16));
    }
}

/// The size announcement every input-receiving surface gets before its first
/// frame: its laid-out size in logical points at the headless window's scale.
fn announced_size() -> SurfaceInputEvent {
    SurfaceInputEvent::Resize {
        size: kurbo::Size::new(f64::from(SURFACE_WIDTH), f64::from(SURFACE_HEIGHT)),
        scale: 1.0,
    }
}

/// A window point inside the surface, given surface-local coordinates.
fn window_point(local_x: f64, local_y: f64) -> (f32, f32) {
    (
        crate::num_cast::f64_as_f32(SURFACE_ORIGIN_X + local_x),
        crate::num_cast::f64_as_f32(SURFACE_ORIGIN_Y + local_y),
    )
}

fn press_at(runtime: &mut HeadlessRuntime, local_x: f64, local_y: f64) {
    let (x, y) = window_point(local_x, local_y);
    runtime.push_input_event(InputEvent::PointerDown {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x,
        y,
        button: PointerButton::Primary,
    });
}

fn key_event(character: &str, code: Code, state: KeyState) -> InputEvent {
    InputEvent::Key {
        key: KeyCode::Character(character.to_owned()),
        logical_key: Key::Character(character.to_owned()),
        physical_code: code,
        repeat: false,
        state,
        modifiers: Modifiers::default(),
    }
}

/// A Tab press+release — the pair the platform layer produces for one
/// keypress. `shift` carries the reverse-traversal modifier.
fn tab(runtime: &mut HeadlessRuntime, shift: bool) {
    for state in [KeyState::Pressed, KeyState::Released] {
        runtime.push_input_event(InputEvent::Key {
            key: KeyCode::Named("Tab".to_owned()),
            logical_key: Key::Named(NamedKey::Tab),
            physical_code: Code::Tab,
            repeat: false,
            state,
            modifiers: Modifiers {
                shift,
                ..Modifiers::default()
            },
        });
    }
}

/// A Ctrl+Tab press+release — the traversal chord a focused surface does
/// not consume. `shift` carries the reverse direction.
fn ctrl_tab(runtime: &mut HeadlessRuntime, shift: bool) {
    for state in [KeyState::Pressed, KeyState::Released] {
        runtime.push_input_event(InputEvent::Key {
            key: KeyCode::Named("Tab".to_owned()),
            logical_key: Key::Named(NamedKey::Tab),
            physical_code: Code::Tab,
            repeat: false,
            state,
            modifiers: Modifiers {
                shift,
                control: true,
                ..Modifiers::default()
            },
        });
    }
}

/// The pane a `.focused` binding names — one variant per surface, matching
/// how a form names its fields.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pane {
    Document,
    Canvas,
}

#[test]
fn pointer_events_arrive_in_logical_surface_local_coordinates() {
    let log = ProbeLog::default();
    let mut runtime = runtime_with(probe_view(log.clone(), None));
    let start = Instant::now();
    settled(&mut runtime, start);
    let _ = log.drain();

    let (x, y) = window_point(30.0, 20.0);
    runtime.push_input_event(InputEvent::PointerMove {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x,
        y,
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));

    assert_eq!(
        log.drain(),
        vec![SurfaceInputEvent::PointerMove {
            position: kurbo::Point::new(30.0, 20.0),
        }],
        "a pointer over the surface must arrive with the surface's own origin \
         subtracted, in logical units"
    );

    // Outside the surface, above it in the header, the view sees nothing.
    runtime.push_input_event(InputEvent::PointerMove {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x: 10.0,
        y: 10.0,
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(120));
    assert_eq!(
        log.drain(),
        Vec::new(),
        "a pointer outside the surface is not the surface's input"
    );
}

#[test]
fn a_press_focuses_the_surface_and_later_frames_keep_that_focus() {
    let log = ProbeLog::default();
    let mut runtime = runtime_with(probe_view(log.clone(), None));
    let start = Instant::now();
    settled(&mut runtime, start);
    let _ = log.drain();

    press_at(&mut runtime, 12.0, 34.0);
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));
    assert_eq!(
        log.drain(),
        vec![
            SurfaceInputEvent::Focus(true),
            SurfaceInputEvent::PointerMove {
                position: kurbo::Point::new(12.0, 34.0),
            },
            SurfaceInputEvent::PointerButton {
                pressed: true,
                button: SurfacePointerButton::Primary,
                position: kurbo::Point::new(12.0, 34.0),
                click_count: NonZeroU32::MIN,
            },
        ],
    );

    let (x, y) = window_point(12.0, 34.0);
    runtime.push_input_event(InputEvent::PointerUp {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x,
        y,
        button: PointerButton::Primary,
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(116));
    assert_eq!(
        log.drain(),
        vec![
            SurfaceInputEvent::PointerMove {
                position: kurbo::Point::new(12.0, 34.0),
            },
            SurfaceInputEvent::PointerButton {
                pressed: false,
                button: SurfacePointerButton::Primary,
                position: kurbo::Point::new(12.0, 34.0),
                click_count: NonZeroU32::MIN,
            },
        ],
    );

    // Several frames later — the targets have been re-emitted from scratch
    // every one of them — the keyboard still reaches the same surface. This is
    // the regression the sink's stable identity exists for: comparing the
    // per-frame sink allocations instead retires focus on the next frame and
    // silently swallows every keystroke.
    for frame in 8..12 {
        let _ = runtime.pump_at(false, start + Duration::from_millis(frame * 16));
    }
    let _ = log.drain();

    runtime.push_input_event(key_event("a", Code::KeyA, KeyState::Pressed));
    runtime.push_input_event(InputEvent::TextInput {
        text: "a".to_owned(),
    });
    runtime.push_input_event(key_event("a", Code::KeyA, KeyState::Released));
    let _ = runtime.pump_at(false, start + Duration::from_millis(300));

    assert_eq!(
        log.drain(),
        vec![
            SurfaceInputEvent::Key {
                pressed: true,
                key: Key::Character("a".to_owned()),
                code: Code::KeyA,
                modifiers: W3cModifiers::empty(),
                repeat: false,
            },
            SurfaceInputEvent::TextInput("a".into()),
            SurfaceInputEvent::Key {
                pressed: false,
                key: Key::Character("a".to_owned()),
                code: Code::KeyA,
                modifiers: W3cModifiers::empty(),
                repeat: false,
            },
        ],
    );
}

#[test]
fn modifiers_reach_the_focused_surface_with_its_keys() {
    let log = ProbeLog::default();
    let mut runtime = runtime_with(probe_view(log.clone(), None));
    let start = Instant::now();
    settled(&mut runtime, start);
    press_at(&mut runtime, 5.0, 5.0);
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));
    let _ = log.drain();

    let modifiers = Modifiers {
        shift: false,
        control: true,
        alt: false,
        super_key: false,
    };
    runtime.push_input_event(InputEvent::ModifiersChanged(modifiers));
    runtime.push_input_event(InputEvent::Key {
        key: KeyCode::Named("ArrowLeft".to_owned()),
        logical_key: Key::Named(NamedKey::ArrowLeft),
        physical_code: Code::ArrowLeft,
        repeat: true,
        state: KeyState::Pressed,
        modifiers,
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(120));

    assert_eq!(
        log.drain(),
        vec![
            SurfaceInputEvent::Modifiers(W3cModifiers::CONTROL),
            SurfaceInputEvent::Key {
                pressed: true,
                key: Key::Named(NamedKey::ArrowLeft),
                code: Code::ArrowLeft,
                modifiers: W3cModifiers::CONTROL,
                repeat: true,
            },
        ],
    );
}

#[test]
fn scrolls_carry_their_unit_and_the_end_of_the_gesture() {
    let log = ProbeLog::default();
    let mut runtime = runtime_with(probe_view(log.clone(), None));
    let start = Instant::now();
    settled(&mut runtime, start);
    let _ = log.drain();

    let (x, y) = window_point(60.0, 40.0);
    runtime.push_input_event(InputEvent::Scroll {
        x,
        y,
        dx: 0.0,
        dy: -3.0,
        is_line_delta: true,
    });
    for (dx, dy, phase) in [
        (0.0, 0.0, TouchPhase::Started),
        (1.0, -12.0, TouchPhase::Moved),
        (0.0, 0.0, TouchPhase::Ended),
        // A `Moved` with no gesture begun: winit's report of a precise-delta
        // wheel, which has no phase.
        (0.0, -2.0, TouchPhase::Moved),
    ] {
        runtime.push_input_event(InputEvent::TrackpadPan {
            x,
            y,
            dx,
            dy,
            phase,
        });
    }
    // A pixel delta from a platform that reports no phase (Android, the web).
    runtime.push_input_event(InputEvent::Scroll {
        x,
        y,
        dx: 0.0,
        dy: -5.0,
        is_line_delta: false,
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));

    let scroll = |delta_x, delta_y, unit, phase| SurfaceInputEvent::Scroll {
        position: kurbo::Point::new(60.0, 40.0),
        delta_x,
        delta_y,
        unit,
        phase,
    };
    assert_eq!(
        log.drain(),
        vec![
            scroll(0.0, 3.0, ScrollUnit::Line, ScrollPhase::Discrete),
            scroll(
                0.0,
                0.0,
                ScrollUnit::Pixel,
                ScrollPhase::Contact(GesturePhase::Started)
            ),
            scroll(
                -1.0,
                12.0,
                ScrollUnit::Pixel,
                ScrollPhase::Contact(GesturePhase::Moved)
            ),
            scroll(
                0.0,
                0.0,
                ScrollUnit::Pixel,
                ScrollPhase::Contact(GesturePhase::Ended)
            ),
            scroll(0.0, 2.0, ScrollUnit::Pixel, ScrollPhase::Discrete),
            scroll(0.0, 5.0, ScrollUnit::Pixel, ScrollPhase::Discrete),
        ],
        "a wheel notch and a phaseless pixel delta are complete on their own; \
         a trackpad pan is a contact gesture from its start to its end"
    );
}

#[test]
fn a_wheel_turned_down_or_right_scrolls_surface_content_up_or_left() {
    let log = ProbeLog::default();
    let mut runtime = runtime_with(probe_view(log.clone(), None));
    let start = Instant::now();
    settled(&mut runtime, start);
    let _ = log.drain();

    let (x, y) = window_point(60.0, 40.0);
    // With winit's positive-right/down convention, these wheel turns arrive negative.
    runtime.push_input_event(InputEvent::Scroll {
        x,
        y,
        dx: 0.0,
        dy: -1.0,
        is_line_delta: true,
    });
    runtime.push_input_event(InputEvent::Scroll {
        x,
        y,
        dx: -1.0,
        dy: 0.0,
        is_line_delta: true,
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));

    assert_eq!(
        log.drain(),
        vec![
            SurfaceInputEvent::Scroll {
                position: kurbo::Point::new(60.0, 40.0),
                delta_x: 0.0,
                delta_y: 1.0,
                unit: ScrollUnit::Line,
                phase: ScrollPhase::Discrete,
            },
            SurfaceInputEvent::Scroll {
                position: kurbo::Point::new(60.0, 40.0),
                delta_x: 1.0,
                delta_y: 0.0,
                unit: ScrollUnit::Line,
                phase: ScrollPhase::Discrete,
            },
        ],
        "surface deltas must follow the W3C WheelEvent sign"
    );
}

#[test]
fn composition_reaches_the_surface_as_a_session() {
    let log = ProbeLog::default();
    let mut runtime = runtime_with(probe_view(log.clone(), None));
    let start = Instant::now();
    settled(&mut runtime, start);
    press_at(&mut runtime, 5.0, 5.0);
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));
    let _ = log.drain();

    runtime.push_input_event(InputEvent::ImePreedit {
        text: "に".to_owned(),
        caret: Some(3),
    });
    runtime.push_input_event(InputEvent::ImePreedit {
        text: "にほ".to_owned(),
        caret: Some(6),
    });
    runtime.push_input_event(InputEvent::ImeCommit {
        text: "日本".to_owned(),
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(120));

    assert_eq!(
        log.drain(),
        vec![
            SurfaceInputEvent::CompositionStart,
            SurfaceInputEvent::CompositionUpdate {
                text: "に".into(),
                caret: Some(3),
            },
            SurfaceInputEvent::CompositionUpdate {
                text: "にほ".into(),
                caret: Some(6),
            },
            SurfaceInputEvent::CompositionCommit("日本".into()),
        ],
    );

    // An empty pre-edit is the platform abandoning the session.
    runtime.push_input_event(InputEvent::ImePreedit {
        text: "ま".to_owned(),
        caret: None,
    });
    runtime.push_input_event(InputEvent::ImePreedit {
        text: String::new(),
        caret: None,
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(140));
    assert_eq!(
        log.drain(),
        vec![
            SurfaceInputEvent::CompositionStart,
            SurfaceInputEvent::CompositionUpdate {
                text: "ま".into(),
                caret: None,
            },
            SurfaceInputEvent::CompositionCancel,
        ],
    );
}

#[test]
fn the_focused_surface_places_the_input_method_panel() {
    let log = ProbeLog::default();
    let mut runtime = runtime_with(probe_view(
        log,
        Some(kurbo::Rect::new(10.0, 20.0, 12.0, 38.0)),
    ));
    let start = Instant::now();
    settled(&mut runtime, start);

    assert!(
        runtime.focused_text_input_state().is_none(),
        "an unfocused surface has no caret to place a panel against"
    );

    press_at(&mut runtime, 5.0, 5.0);
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));

    let state = runtime
        .focused_text_input_state()
        .expect("a focused surface publishes its caret");
    assert!(
        (state.x() - (SURFACE_ORIGIN_X + 10.0)).abs() < 0.01
            && (state.y() - (SURFACE_ORIGIN_Y + 20.0)).abs() < 0.01,
        "the surface reports its caret in its own coordinates and the backend \
         projects it into the window (got {}, {})",
        state.x(),
        state.y()
    );
    assert!((state.width() - 2.0).abs() < 0.01 && (state.height() - 18.0).abs() < 0.01);
}

#[test]
fn a_view_that_does_not_want_input_receives_none() {
    let log = ProbeLog::default();
    let mut runtime = runtime_with(GpuView::new(SilentProbe));
    let start = Instant::now();
    settled(&mut runtime, start);
    let _ = log.drain();

    press_at(&mut runtime, 20.0, 20.0);
    let (x, y) = window_point(20.0, 20.0);
    runtime.push_input_event(InputEvent::PointerUp {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x,
        y,
        button: PointerButton::Primary,
    });
    runtime.push_input_event(key_event("a", Code::KeyA, KeyState::Pressed));
    runtime.push_input_event(InputEvent::Scroll {
        x,
        y,
        dx: 0.0,
        dy: -3.0,
        is_line_delta: true,
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));

    assert_eq!(
        log.drain(),
        Vec::new(),
        "a GPU view that only draws must not be handed input, and must not \
         claim the keyboard from the widgets around it"
    );
    assert!(runtime.focused_text_input_state().is_none());
}

/// Scene content that handles its own input, recording what reaches it and
/// redrawing through its invalidator on every key, the way a terminal redraws
/// the grid a keystroke changed.
fn scene_probe(log: ProbeLog, builds: Rc<RefCell<usize>>) -> Canvas {
    use waterui_core::layout::{Point as LPoint, Rect as LRect, Size as LSize};

    let tick = Binding::u64(0);
    Canvas::new({
        let tick = tick.clone();
        move |cx| {
            let builds = Rc::clone(&builds);
            cx.scope(tick, move |_cx, _| {
                *builds.borrow_mut() += 1;
            });
        }
    })
    .on_input(move |event| {
        log.0.borrow_mut().push(event.clone());
        if matches!(event, SurfaceInputEvent::Key { .. }) {
            tick.set(tick.snapshot() + 1);
        }
    })
    .on_ime_caret(|| Some(LRect::new(LPoint::new(10.0, 20.0), LSize::new(2.0, 18.0))))
}

#[test]
fn scene_content_that_wants_input_is_routed_like_a_surface() {
    let log = ProbeLog::default();
    let builds = Rc::new(RefCell::new(0));
    let mut runtime = runtime_with(scene_probe(log.clone(), Rc::clone(&builds)));
    let start = Instant::now();
    settled(&mut runtime, start);
    assert_eq!(
        log.drain(),
        vec![announced_size()],
        "nothing but its size reaches unfocused content"
    );

    press_at(&mut runtime, 12.0, 34.0);
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));
    assert_eq!(
        log.drain(),
        vec![
            SurfaceInputEvent::Focus(true),
            SurfaceInputEvent::PointerMove {
                position: kurbo::Point::new(12.0, 34.0),
            },
            SurfaceInputEvent::PointerButton {
                pressed: true,
                button: SurfacePointerButton::Primary,
                position: kurbo::Point::new(12.0, 34.0),
                click_count: NonZeroU32::MIN,
            },
        ],
        "a press lands on the content in its own logical coordinates and \
         focuses it"
    );
    let state = runtime
        .focused_text_input_state()
        .expect("focused content publishes its caret");
    assert!(
        (state.x() - (SURFACE_ORIGIN_X + 10.0)).abs() < 0.01
            && (state.y() - (SURFACE_ORIGIN_Y + 20.0)).abs() < 0.01,
        "the content's caret is projected into the window (got {}, {})",
        state.x(),
        state.y()
    );

    // Idle frames later — the targets re-emitted from scratch each time — the
    // keyboard still reaches the content, and the redraw its invalidator asks
    // for runs.
    for frame in 8..12 {
        let _ = runtime.pump_at(false, start + Duration::from_millis(frame * 16));
    }
    let builds_before = *builds.borrow();
    runtime.push_input_event(key_event("a", Code::KeyA, KeyState::Pressed));
    let _ = runtime.pump_at(false, start + Duration::from_millis(300));
    let _ = runtime.pump_at(false, start + Duration::from_millis(316));
    assert_eq!(
        log.drain(),
        vec![SurfaceInputEvent::Key {
            pressed: true,
            key: Key::Character("a".to_owned()),
            code: Code::KeyA,
            modifiers: W3cModifiers::empty(),
            repeat: false,
        }],
    );
    assert!(
        *builds.borrow() > builds_before,
        "content that invalidated on input is drawn again"
    );
}

/// A source that keeps every output it is started with, so a test reads
/// what the host reports back through it.
struct OutputProbe(Rc<RefCell<Vec<FrameOutput>>>);

impl ExternalFrameSource for OutputProbe {
    fn start(&mut self, output: FrameOutput) {
        self.0.borrow_mut().push(output);
    }
}

/// An `ExternalFrameView` with an input handler is an embedded input surface
/// exactly like a `GpuView`: a press focuses it and lands in its own
/// logical coordinates, the keyboard reaches it on later frames, it places
/// the input-method panel at its caret, its frame hook runs on every pass,
/// and its source learns the pixel extent the layer presents at.
#[test]
fn an_external_frame_view_is_routed_like_a_gpu_surface() {
    let log = ProbeLog::default();
    let outputs = Rc::new(RefCell::new(Vec::new()));
    let passes = Rc::new(core::cell::Cell::new(0_usize));
    let view = {
        let log = log.clone();
        let passes = Rc::clone(&passes);
        ExternalFrameView::new(OutputProbe(Rc::clone(&outputs)))
            .on_input(move |event| log.0.borrow_mut().push(event.clone()))
            .on_ime_caret(|| Some(kurbo::Rect::new(10.0, 20.0, 12.0, 38.0)))
            .on_frame(move || passes.set(passes.get() + 1))
    };
    let mut runtime = runtime_with(view);
    let start = Instant::now();
    settled(&mut runtime, start);
    assert_eq!(
        log.drain(),
        vec![announced_size()],
        "nothing but its size reaches an unfocused view"
    );
    assert!(passes.get() > 0, "the frame hook runs on the host's passes");

    let output = outputs
        .borrow()
        .last()
        .cloned()
        .expect("the host started the source");
    let presented = output
        .presented_size()
        .expect("the host reports its presented size every pass");
    assert_eq!(
        (presented.pixels.width(), presented.pixels.height()),
        (200, 150),
        "the layer presents at its laid-out extent in physical pixels"
    );
    assert!(
        (presented.scale - 1.0).abs() < f64::EPSILON,
        "the headless window's display scale reaches the source, got {}",
        presented.scale
    );

    press_at(&mut runtime, 12.0, 34.0);
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));
    assert_eq!(
        log.drain(),
        vec![
            SurfaceInputEvent::Focus(true),
            SurfaceInputEvent::PointerMove {
                position: kurbo::Point::new(12.0, 34.0),
            },
            SurfaceInputEvent::PointerButton {
                pressed: true,
                button: SurfacePointerButton::Primary,
                position: kurbo::Point::new(12.0, 34.0),
                click_count: NonZeroU32::MIN,
            },
        ],
        "a press lands on the view in its own logical coordinates and focuses it"
    );
    let state = runtime
        .focused_text_input_state()
        .expect("a focused view publishes its caret");
    assert!(
        (state.x() - (SURFACE_ORIGIN_X + 10.0)).abs() < 0.01
            && (state.y() - (SURFACE_ORIGIN_Y + 20.0)).abs() < 0.01,
        "the view's caret is projected into the window (got {}, {})",
        state.x(),
        state.y()
    );

    for frame in 8..12 {
        let _ = runtime.pump_at(false, start + Duration::from_millis(frame * 16));
    }
    let passes_before = passes.get();
    runtime.push_input_event(key_event("a", Code::KeyA, KeyState::Pressed));
    let _ = runtime.pump_at(false, start + Duration::from_millis(300));
    assert_eq!(
        log.drain(),
        vec![SurfaceInputEvent::Key {
            pressed: true,
            key: Key::Character("a".to_owned()),
            code: Code::KeyA,
            modifiers: W3cModifiers::empty(),
            repeat: false,
        }],
        "the keyboard still reaches the focused view frames later"
    );
    assert!(
        passes.get() > passes_before,
        "the frame hook keeps running while the view is shown"
    );
}

/// An input-wanting surface joins keyboard traversal like any focusable
/// control: Tab reaches it in tree order, `Focus(true)` opens the input
/// session — and once it holds focus it follows GTK's text-view convention,
/// taking plain Tab and Shift-Tab as input while Ctrl+Tab and
/// Ctrl+Shift+Tab move focus out again. The pointer press that used to be
/// the only way in lands in the same slot traversal owns.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the function drives one continuous scenario through the renderer; splitting it would obscure the sequence"
)]
fn tab_focuses_the_surface_and_ctrl_tab_leaves_it() {
    let log = ProbeLog::default();
    let view = vstack((
        probe_view(log.clone(), Some(kurbo::Rect::new(10.0, 20.0, 12.0, 38.0))),
        button("next").action(|| {}),
        button("last").action(|| {}),
    ));
    let mut runtime = runtime_with(view);
    let start = Instant::now();
    settled(&mut runtime, start);
    // The surface shares its 150-high slot with two buttons, so its height is
    // the stack's to decide; its width is the slot's.
    let heard = log.drain();
    assert!(
        matches!(
            heard.as_slice(),
            [SurfaceInputEvent::Resize { size, scale }]
                if (size.width - f64::from(SURFACE_WIDTH)).abs() < f64::EPSILON
                    && (*scale - 1.0).abs() < f32::EPSILON
        ),
        "nothing but its size reaches the surface before it is focused: {heard:?}"
    );

    // A pointer press still focuses, through the same keyboard-focus slot
    // traversal reads — so the very next Tab moves on instead of
    // re-focusing.
    press_at(&mut runtime, 10.0, 10.0);
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));
    assert_eq!(
        log.drain(),
        vec![
            SurfaceInputEvent::Focus(true),
            SurfaceInputEvent::PointerMove {
                position: kurbo::Point::new(10.0, 10.0),
            },
            SurfaceInputEvent::PointerButton {
                pressed: true,
                button: SurfacePointerButton::Primary,
                position: kurbo::Point::new(10.0, 10.0),
                click_count: NonZeroU32::MIN,
            },
        ],
        "a press focuses the surface through the same slot traversal uses"
    );
    let (x, y) = window_point(10.0, 10.0);
    runtime.push_input_event(InputEvent::PointerUp {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x,
        y,
        button: PointerButton::Primary,
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(116));
    let _ = log.drain();
    assert!(
        runtime.focused_text_input_state().is_some(),
        "a focused surface publishes its caret like a text field"
    );

    // Plain Tab and Shift-Tab are the surface's own input — a terminal's
    // completion and backtab — not traversal out of it.
    tab(&mut runtime, false);
    let _ = runtime.pump_at(false, start + Duration::from_millis(132));
    assert_eq!(
        log.drain(),
        vec![
            SurfaceInputEvent::Key {
                pressed: true,
                key: Key::Named(NamedKey::Tab),
                code: Code::Tab,
                modifiers: W3cModifiers::empty(),
                repeat: false,
            },
            SurfaceInputEvent::Key {
                pressed: false,
                key: Key::Named(NamedKey::Tab),
                code: Code::Tab,
                modifiers: W3cModifiers::empty(),
                repeat: false,
            },
        ],
        "a focused surface keeps Tab as input, not as traversal"
    );
    tab(&mut runtime, true);
    let _ = runtime.pump_at(false, start + Duration::from_millis(148));
    assert_eq!(
        log.drain(),
        vec![
            SurfaceInputEvent::Key {
                pressed: true,
                key: Key::Named(NamedKey::Tab),
                code: Code::Tab,
                modifiers: W3cModifiers::SHIFT,
                repeat: false,
            },
            SurfaceInputEvent::Key {
                pressed: false,
                key: Key::Named(NamedKey::Tab),
                code: Code::Tab,
                modifiers: W3cModifiers::SHIFT,
                repeat: false,
            },
        ],
        "and Shift-Tab likewise — focus does not move on either"
    );
    assert!(runtime.focused_text_input_state().is_some());

    // Ctrl+Tab moves keyboard focus out to the next focusable — the Focus
    // pair goes through the same transition the press used.
    ctrl_tab(&mut runtime, false);
    let _ = runtime.pump_at(false, start + Duration::from_millis(164));
    assert_eq!(
        log.drain(),
        vec![SurfaceInputEvent::Focus(false)],
        "Ctrl+Tab moves on to the next focusable"
    );
    assert!(runtime.focused_text_input_state().is_none());

    // Ctrl+Shift-Tab comes back to the surface and typing reaches it — no
    // pointer event involved at all.
    ctrl_tab(&mut runtime, true);
    let _ = runtime.pump_at(false, start + Duration::from_millis(180));
    assert_eq!(
        log.drain(),
        vec![SurfaceInputEvent::Focus(true)],
        "Ctrl+Shift-Tab returns to the surface"
    );
    runtime.push_input_event(key_event("a", Code::KeyA, KeyState::Pressed));
    runtime.push_input_event(InputEvent::TextInput {
        text: "a".to_owned(),
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(196));
    assert_eq!(
        log.drain(),
        vec![
            SurfaceInputEvent::Key {
                pressed: true,
                key: Key::Character("a".to_owned()),
                code: Code::KeyA,
                modifiers: W3cModifiers::empty(),
                repeat: false,
            },
            SurfaceInputEvent::TextInput("a".into()),
        ],
        "keys reach a surface focused by the keyboard"
    );
}

/// `.focused(binding)` — the same `Metadata<Focused>` wiring a `TextField`
/// honours — focuses an input-wanting surface without a `TextField` pointer press,
/// and a pointer press writes the binding back the way it does for a
/// field.
#[test]
fn the_focused_binding_focuses_the_surface_without_a_pointer() {
    let log = ProbeLog::default();
    let focus = Binding::container(None::<Pane>);
    let view = probe_view(log.clone(), None).focused(&focus, Pane::Document);
    let mut runtime = runtime_with(view);
    let start = Instant::now();
    settled(&mut runtime, start);
    assert_eq!(log.drain(), vec![announced_size()]);

    focus.set(Some(Pane::Document));
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));
    assert_eq!(
        log.drain(),
        vec![SurfaceInputEvent::Focus(true)],
        "setting the .focused source focuses the surface"
    );

    runtime.push_input_event(key_event("b", Code::KeyB, KeyState::Pressed));
    let _ = runtime.pump_at(false, start + Duration::from_millis(116));
    assert_eq!(
        log.drain(),
        vec![SurfaceInputEvent::Key {
            pressed: true,
            key: Key::Character("b".to_owned()),
            code: Code::KeyB,
            modifiers: W3cModifiers::empty(),
            repeat: false,
        }],
        "keys reach a programmatically focused surface"
    );

    focus.set(None);
    let _ = runtime.pump_at(false, start + Duration::from_millis(132));
    assert_eq!(
        log.drain(),
        vec![SurfaceInputEvent::Focus(false)],
        "clearing the source unfocuses the surface"
    );

    // A pointer press writes the binding back, so the app's own
    // what-is-focused state tracks the surface too.
    press_at(&mut runtime, 10.0, 10.0);
    let _ = runtime.pump_at(false, start + Duration::from_millis(148));
    assert_eq!(
        focus.snapshot(),
        Some(Pane::Document),
        "a press writes its focus back through the .focused binding"
    );
}

/// A structural rebuild that adds a pane keeps the `.focused` wiring live:
/// re-asserting the same source after the rebuild focuses the new pane
/// through the one transition point, and unfocuses the old one.
#[test]
fn a_structural_rebuild_re_focuses_the_surface_programmatically() {
    let log_document = ProbeLog::default();
    let log_canvas = ProbeLog::default();
    let focus = Binding::container(None::<Pane>);
    let show_canvas = Binding::container(false);
    let view = vstack((
        probe_view(log_document.clone(), None).focused(&focus, Pane::Document),
        probe_view(log_canvas.clone(), None)
            .focused(&focus, Pane::Canvas)
            .visible(show_canvas.clone()),
    ));
    let mut runtime = runtime_with(view);
    let start = Instant::now();
    settled(&mut runtime, start);
    let _ = (log_document.drain(), log_canvas.drain());

    focus.set(Some(Pane::Document));
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));
    assert_eq!(log_document.drain(), vec![SurfaceInputEvent::Focus(true)]);
    assert_eq!(log_canvas.drain(), Vec::new());

    // The new pane joins the tree mid-session; focus stays where it was
    // while the structure around it changes.
    show_canvas.set(true);
    let _ = runtime.pump_at(false, start + Duration::from_millis(116));
    let _ = runtime.pump_at(false, start + Duration::from_millis(132));
    assert_eq!(log_document.drain(), Vec::new());
    assert_eq!(log_canvas.drain(), Vec::new());

    focus.set(Some(Pane::Canvas));
    let _ = runtime.pump_at(false, start + Duration::from_millis(148));
    assert_eq!(
        log_document.drain(),
        vec![SurfaceInputEvent::Focus(false)],
        "programmatic focus moving on unfocuses the old pane"
    );
    assert_eq!(
        log_canvas.drain(),
        vec![SurfaceInputEvent::Focus(true)],
        "and focuses the pane it names"
    );

    runtime.push_input_event(key_event("c", Code::KeyC, KeyState::Pressed));
    let _ = runtime.pump_at(false, start + Duration::from_millis(164));
    assert_eq!(log_document.drain(), Vec::new());
    assert_eq!(
        log_canvas.drain(),
        vec![SurfaceInputEvent::Key {
            pressed: true,
            key: Key::Character("c".to_owned()),
            code: Code::KeyC,
            modifiers: W3cModifiers::empty(),
            repeat: false,
        }],
        "keys follow programmatic focus to the new pane"
    );
}

/// The pane a tab switch shows — each tab's surface stays mounted under
/// `.visible(selected.equal_to(...))` the way #103's app keeps every tab's
/// `SceneView` alive and only switches which is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Tab {
    One,
    Two,
}

/// Switching the selected tab hides the focused surface: the hidden surface
/// releases focus with `Focus(false)`, the newly shown tab takes it with
/// `Focus(true)` by the same move rule Tab traversal uses, and typing reaches
/// the shown tab without another pointer press. water-rs/hydrolysis#126.
#[test]
fn hiding_the_focused_tab_moves_focus_to_the_shown_tab() {
    let log_one = ProbeLog::default();
    let log_two = ProbeLog::default();
    let selected = Binding::container(Tab::One);
    let view = vstack((
        probe_view(log_one.clone(), None).visible(selected.equal_to(Tab::One)),
        probe_view(log_two.clone(), None).visible(selected.equal_to(Tab::Two)),
    ));
    let mut runtime = runtime_with(view);
    let start = Instant::now();
    settled(&mut runtime, start);
    let _ = log_one.drain();
    let _ = log_two.drain();

    press_at(&mut runtime, 10.0, 10.0);
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));
    assert_eq!(
        log_one.drain(),
        vec![
            SurfaceInputEvent::Focus(true),
            SurfaceInputEvent::PointerMove {
                position: kurbo::Point::new(10.0, 10.0),
            },
            SurfaceInputEvent::PointerButton {
                pressed: true,
                button: SurfacePointerButton::Primary,
                position: kurbo::Point::new(10.0, 10.0),
                click_count: NonZeroU32::MIN,
            },
        ],
        "the press focuses the visible tab's surface"
    );
    let (x, y) = window_point(10.0, 10.0);
    runtime.push_input_event(InputEvent::PointerUp {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x,
        y,
        button: PointerButton::Primary,
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(116));
    let _ = log_one.drain();

    // The user switches tabs: the focused surface is still mounted but no
    // longer visible — it must not keep keyboard focus. The freed focus
    // relocates to the next focusable in tree order — the tab the switch
    // just showed — the same move a Tab press would make.
    selected.set(Tab::Two);
    let _ = runtime.pump_at(false, start + Duration::from_millis(132));
    let _ = runtime.pump_at(false, start + Duration::from_millis(148));
    assert_eq!(
        log_one.drain(),
        vec![SurfaceInputEvent::Focus(false)],
        "hiding the focused surface releases focus and tells it so"
    );
    assert_eq!(
        log_two.drain(),
        vec![SurfaceInputEvent::Focus(true)],
        "the shown tab takes the relocated focus — not a click, the move rule"
    );

    // Typing right after the switch must reach the shown tab — and the
    // hidden tab must hear none of it.
    runtime.push_input_event(key_event("a", Code::KeyA, KeyState::Pressed));
    runtime.push_input_event(InputEvent::TextInput {
        text: "a".to_owned(),
    });
    runtime.push_input_event(key_event("a", Code::KeyA, KeyState::Released));
    let _ = runtime.pump_at(false, start + Duration::from_millis(164));
    assert_eq!(
        log_one.drain(),
        Vec::new(),
        "a hidden surface receives no keys — the bug #103 reports"
    );
    assert_eq!(
        log_two.drain(),
        vec![
            SurfaceInputEvent::Key {
                pressed: true,
                key: Key::Character("a".to_owned()),
                code: Code::KeyA,
                modifiers: W3cModifiers::empty(),
                repeat: false,
            },
            SurfaceInputEvent::TextInput("a".into()),
            SurfaceInputEvent::Key {
                pressed: false,
                key: Key::Character("a".to_owned()),
                code: Code::KeyA,
                modifiers: W3cModifiers::empty(),
                repeat: false,
            },
        ],
        "typing reaches the newly shown tab right after the switch"
    );
}

/// The window's own focus changes reach the surface holding keyboard focus:
/// blur reports `Focus(false)` and the refocus `Focus(true)`, while keyboard
/// focus inside the window is kept — as platforms report it. The winit arm
/// that produces [`InputEvent::Focused`] is the one link a headless test
/// cannot reach, so this drives the platform-neutral event the runner would
/// have drained. water-rs/hydrolysis#139.
#[test]
fn window_focus_changes_reach_the_focused_surface() {
    let log = ProbeLog::default();
    let mut runtime = runtime_with(probe_view(log.clone(), None));
    let start = Instant::now();
    settled(&mut runtime, start);
    press_at(&mut runtime, 10.0, 10.0);
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));
    let _ = log.drain();

    // The window losing focus tells the surface — without moving keyboard
    // focus off it.
    runtime.push_input_event(InputEvent::Focused(false));
    let _ = runtime.pump_at(false, start + Duration::from_millis(116));
    assert_eq!(
        log.drain(),
        vec![SurfaceInputEvent::Focus(false)],
        "window blur must reach the focused surface"
    );

    // Keyboard focus inside the window is kept: the surface still owns the
    // keys while the window is unfocused.
    runtime.push_input_event(key_event("a", Code::KeyA, KeyState::Pressed));
    let _ = runtime.pump_at(false, start + Duration::from_millis(132));
    assert_eq!(
        log.drain(),
        vec![SurfaceInputEvent::Key {
            pressed: true,
            key: Key::Character("a".to_owned()),
            code: Code::KeyA,
            modifiers: W3cModifiers::empty(),
            repeat: false,
        }],
        "keyboard focus inside the window is preserved across the blur"
    );

    // Regaining window focus restores the report — one Focus(true), to the
    // surface that kept the keyboard focus.
    runtime.push_input_event(InputEvent::Focused(true));
    let _ = runtime.pump_at(false, start + Duration::from_millis(148));
    assert_eq!(
        log.drain(),
        vec![SurfaceInputEvent::Focus(true)],
        "window refocus restores the focused surface's report"
    );
}

/// A secondary press into a `.context_menu`-wrapped surface still focuses it
/// — the menu's commands act on the focused content — but the enclosing menu
/// claims the button itself: the surface sees only the pointer move.
/// water-rs/hydrolysis#110.
#[cfg(all(feature = "accessibility", not(target_arch = "wasm32")))]
#[test]
fn context_menu_claims_the_secondary_button_over_an_input_surface() {
    use accesskit::Role;
    use waterui_controls::menu::CommandExt as _;

    let log = ProbeLog::default();
    let mut runtime = runtime_with(
        scene_probe(log.clone(), Rc::new(RefCell::new(0))).context_menu(vec!["Copy".action(|| {})]),
    );
    let start = Instant::now();
    settled(&mut runtime, start);
    let _ = log.drain();

    let (x, y) = window_point(12.0, 34.0);
    runtime.push_input_event(InputEvent::PointerDown {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x,
        y,
        button: PointerButton::Secondary,
    });
    let update = runtime
        .pump_at(false, start + Duration::from_millis(100))
        .into_tree_update()
        .expect("the click frame must publish an accessibility tree");
    assert!(
        super::popup_windows::find_by_label(&update, Role::Button, "Copy").is_some(),
        "the context menu must open over the input surface"
    );
    assert_eq!(
        log.drain(),
        vec![
            SurfaceInputEvent::Focus(true),
            SurfaceInputEvent::PointerMove {
                position: kurbo::Point::new(12.0, 34.0),
            },
        ],
        "the surface takes focus and the pointer move, not the secondary button"
    );
}

/// An empty `.context_menu` must behave the same in every build: nothing
/// mounts and the secondary press keeps going to the surface. A debug build
/// used to append "Inspect element" to the empty item list, growing a
/// one-item popup that swallowed the press — water-rs/hydrolysis#188.
#[cfg(all(feature = "accessibility", not(target_arch = "wasm32")))]
#[test]
fn an_empty_context_menu_mounts_no_popup_and_keeps_the_secondary_press() {
    use accesskit::Role;

    let log = ProbeLog::default();
    let mut runtime =
        runtime_with(scene_probe(log.clone(), Rc::new(RefCell::new(0))).context_menu(()));
    let start = Instant::now();
    settled(&mut runtime, start);
    let _ = log.drain();

    let (x, y) = window_point(12.0, 34.0);
    runtime.push_input_event(InputEvent::PointerDown {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x,
        y,
        button: PointerButton::Secondary,
    });
    let update = runtime
        .pump_at(false, start + Duration::from_millis(100))
        .into_tree_update()
        .expect("the click frame must publish an accessibility tree");
    assert!(
        super::popup_windows::find_by_label(&update, Role::Button, "Inspect element").is_none(),
        "an empty menu must not grow an Inspect element popup in a debug build"
    );
    assert_eq!(
        log.drain(),
        vec![
            SurfaceInputEvent::Focus(true),
            SurfaceInputEvent::PointerMove {
                position: kurbo::Point::new(12.0, 34.0),
            },
            SurfaceInputEvent::PointerButton {
                pressed: true,
                button: SurfacePointerButton::Secondary,
                position: kurbo::Point::new(12.0, 34.0),
                click_count: NonZeroU32::MIN,
            },
        ],
        "with no menu to open the secondary button must reach the surface, \
         exactly as it does in a release build"
    );
}

/// Without an enclosing context menu the surface keeps the secondary button.
#[test]
fn secondary_button_reaches_an_input_surface_without_a_context_menu() {
    let log = ProbeLog::default();
    let mut runtime = runtime_with(scene_probe(log.clone(), Rc::new(RefCell::new(0))));
    let start = Instant::now();
    settled(&mut runtime, start);
    let _ = log.drain();

    let (x, y) = window_point(12.0, 34.0);
    runtime.push_input_event(InputEvent::PointerDown {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x,
        y,
        button: PointerButton::Secondary,
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));
    assert_eq!(
        log.drain(),
        vec![
            SurfaceInputEvent::Focus(true),
            SurfaceInputEvent::PointerMove {
                position: kurbo::Point::new(12.0, 34.0),
            },
            SurfaceInputEvent::PointerButton {
                pressed: true,
                button: SurfacePointerButton::Secondary,
                position: kurbo::Point::new(12.0, 34.0),
                click_count: NonZeroU32::MIN,
            },
        ],
        "the secondary button reaches the surface when no menu claims it"
    );
}

/// water-rs/hydrolysis#249 — scroll targets carried no depth/order, so the
/// wheel handler consulted the embedded surface first and the topmost
/// overlay never saw the delta. A scroll view stacked above an
/// input-receiving surface must win the wheel and the trackpad pan.
#[test]
fn a_scroll_view_stacked_above_a_surface_receives_the_wheel_and_pan() {
    let log = ProbeLog::default();
    let mut runtime = runtime_with(zstack((
        probe_view(log.clone(), None),
        scroll(().size(SURFACE_WIDTH, 1_500.0)),
    )));
    let start = Instant::now();
    settled(&mut runtime, start);
    let _ = log.drain();

    let (x, y) = window_point(20.0, 20.0);
    runtime.push_input_event(InputEvent::Scroll {
        x,
        y,
        dx: 0.0,
        dy: -40.0,
        is_line_delta: false,
    });
    runtime.push_input_event(InputEvent::TrackpadPan {
        x,
        y,
        dx: 0.0,
        dy: -40.0,
        phase: TouchPhase::Moved,
    });
    runtime.push_input_event(InputEvent::TrackpadPan {
        x,
        y,
        dx: 0.0,
        dy: 0.0,
        phase: TouchPhase::Ended,
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));

    let metrics = runtime
        .renderer()
        .scroll_metrics_at(x, y)
        .expect("the overlay scroll registers a scroll target");
    assert!(
        metrics.offset_y > 0.0,
        "the topmost scroll view must scroll; before the fix the surface \
         swallowed the deltas: {metrics:?}"
    );
    assert!(
        !log.drain()
            .iter()
            .any(|event| matches!(event, SurfaceInputEvent::Scroll { .. })),
        "the surface beneath the scroll view must see none of its deltas"
    );
}

/// Double-click settings a test pins, so the runs below do not depend on the
/// machine's own.
fn pin_multi_click(runtime: &mut HeadlessRuntime) {
    let mut conventions = InputConventions::for_platform(ScrollPlatform::Apple);
    conventions.multi_click = MultiClickConfig {
        interval: Duration::from_millis(300),
        tolerance: kurbo::Vec2::new(4.0, 4.0),
    };
    runtime.set_input_conventions(conventions);
}

fn release_at(runtime: &mut HeadlessRuntime, local_x: f64, local_y: f64) {
    let (x, y) = window_point(local_x, local_y);
    runtime.push_input_event(InputEvent::PointerUp {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x,
        y,
        button: PointerButton::Primary,
    });
}

/// The click counts of the primary presses and releases in `events`.
fn click_counts(events: &[SurfaceInputEvent]) -> Vec<(bool, u32)> {
    events
        .iter()
        .filter_map(|event| match event {
            SurfaceInputEvent::PointerButton {
                pressed,
                click_count,
                ..
            } => Some((*pressed, click_count.get())),
            _ => None,
        })
        .collect()
}

#[test]
fn presses_count_into_runs_with_the_platforms_interval_and_distance() {
    let log = ProbeLog::default();
    let mut runtime = runtime_with(probe_view(log.clone(), None));
    pin_multi_click(&mut runtime);
    let start = Instant::now();
    settled(&mut runtime, start);
    let _ = log.drain();

    let mut at = 100;
    let mut click = |runtime: &mut HeadlessRuntime, gap: u64, x: f64| {
        at += gap;
        press_at(runtime, x, 20.0);
        release_at(runtime, x, 20.0);
        let _ = runtime.pump_at(false, start + Duration::from_millis(at));
    };

    click(&mut runtime, 0, 10.0);
    click(&mut runtime, 200, 12.0);
    click(&mut runtime, 200, 10.0);
    // A fourth click: embedded surfaces are not capped at a triple click.
    click(&mut runtime, 200, 11.0);
    // Past the interval, the run starts over.
    click(&mut runtime, 400, 10.0);
    // Inside the interval but outside the distance, too.
    click(&mut runtime, 100, 30.0);
    let events = log.drain();

    assert_eq!(
        click_counts(&events),
        vec![
            (true, 1),
            (false, 1),
            (true, 2),
            (false, 2),
            (true, 3),
            (false, 3),
            (true, 4),
            (false, 4),
            (true, 1),
            (false, 1),
            (true, 1),
            (false, 1),
        ],
        "a release carries the count of the press it ends"
    );
}

#[test]
fn the_surface_hears_its_size_once_before_anything_else() {
    let log = ProbeLog::default();
    let mut runtime = runtime_with(probe_view(log.clone(), None));
    let start = Instant::now();
    for frame in 0..4 {
        let _ = runtime.pump_at(false, start + Duration::from_millis(frame * 16));
    }
    assert_eq!(
        log.drain(),
        vec![announced_size()],
        "the size is announced exactly once, however many frames follow"
    );

    // What winit reports for a window moved onto a denser display: the scale
    // changes, and the physical size follows as a resize.
    runtime.set_scale_factor(2.0);
    runtime.push_input_event(InputEvent::Resize {
        width: WINDOW_WIDTH * 2,
        height: WINDOW_HEIGHT * 2,
    });
    for frame in 4..8 {
        let _ = runtime.pump_at(false, start + Duration::from_millis(frame * 16));
    }
    assert_eq!(
        log.drain(),
        vec![SurfaceInputEvent::Resize {
            size: kurbo::Size::new(f64::from(SURFACE_WIDTH), f64::from(SURFACE_HEIGHT)),
            scale: 2.0,
        }],
        "a new scale is announced once, on its own"
    );
}

/// A clipboard whose read finishes when the test says so.
#[derive(Clone, Default)]
struct GatedClipboard(Rc<RefCell<GateState>>);

#[derive(Default)]
struct GateState {
    /// What the clipboard holds once the read has finished; `None` while it
    /// is pending.
    text: Option<String>,
    waker: Option<core::task::Waker>,
    reads: usize,
}

impl GatedClipboard {
    fn reader(&self) -> ClipboardRead {
        let gate = self.clone();
        Rc::new(move || {
            gate.0.borrow_mut().reads += 1;
            let gate = gate.clone();
            Box::pin(core::future::poll_fn(move |cx| {
                let mut state = gate.0.borrow_mut();
                if let Some(text) = state.text.take() {
                    return core::task::Poll::Ready(Some(text));
                }
                state.waker = Some(cx.waker().clone());
                core::task::Poll::Pending
            }))
        })
    }

    fn finish(&self, text: &str) {
        let mut state = self.0.borrow_mut();
        state.text = Some(text.to_owned());
        if let Some(waker) = state.waker.take() {
            waker.wake();
        }
    }
}

/// Pumps frames, waiting on the local executor between them, until the
/// surface has been handed an event: a clipboard read that finishes off the
/// frame loop re-queues its task, and the next pump delivers what it holds.
fn pump_until_delivered(
    runtime: &mut HeadlessRuntime,
    log: &ProbeLog,
    start: Instant,
    from_millis: u64,
) {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut frame = from_millis;
    while log.0.borrow().is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "the clipboard read never completed");
        let _ = runtime.pump_at(false, start + Duration::from_millis(frame));
        frame += 16;
        if log.0.borrow().is_empty() {
            let _ = runtime.wait_for_local_work(remaining);
        }
    }
}

fn paste_chord(state: KeyState) -> InputEvent {
    let modifiers = Modifiers {
        super_key: true,
        ..Modifiers::default()
    };
    InputEvent::Key {
        key: KeyCode::Character("v".to_owned()),
        logical_key: Key::Character("v".to_owned()),
        physical_code: Code::KeyV,
        repeat: false,
        state,
        modifiers,
    }
}

#[test]
fn the_paste_shortcut_becomes_a_paste_event_in_order_behind_the_clipboard_read() {
    let log = ProbeLog::default();
    let mut runtime = runtime_with_running_tasks(probe_view(log.clone(), None));
    runtime.set_input_conventions(InputConventions::for_platform(ScrollPlatform::Apple));
    let clipboard = GatedClipboard::default();
    runtime
        .renderer_mut()
        .set_clipboard_read(clipboard.reader());
    let start = Instant::now();
    settled(&mut runtime, start);
    press_at(&mut runtime, 5.0, 5.0);
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));
    let _ = log.drain();

    runtime.push_input_event(paste_chord(KeyState::Pressed));
    runtime.push_input_event(paste_chord(KeyState::Released));
    // A key typed while the clipboard read is still pending.
    runtime.push_input_event(key_event("a", Code::KeyA, KeyState::Pressed));
    let _ = runtime.pump_at(false, start + Duration::from_millis(120));
    assert_eq!(clipboard.0.borrow().reads, 1);
    assert_eq!(
        log.drain(),
        vec![],
        "the chord's own key events are consumed, and what follows waits \
         behind the pending read"
    );

    clipboard.finish("pasted\ntext");
    pump_until_delivered(&mut runtime, &log, start, 140);
    assert_eq!(
        log.drain(),
        vec![
            SurfaceInputEvent::Paste("pasted\ntext".into()),
            SurfaceInputEvent::Key {
                pressed: true,
                key: Key::Character("a".to_owned()),
                code: Code::KeyA,
                modifiers: W3cModifiers::default(),
                repeat: false,
            },
        ],
    );
}

#[test]
fn an_empty_clipboard_delivers_no_paste() {
    let log = ProbeLog::default();
    let mut runtime = runtime_with_running_tasks(probe_view(log.clone(), None));
    runtime.set_input_conventions(InputConventions::for_platform(ScrollPlatform::Apple));
    let clipboard = GatedClipboard::default();
    runtime
        .renderer_mut()
        .set_clipboard_read(clipboard.reader());
    let start = Instant::now();
    settled(&mut runtime, start);
    press_at(&mut runtime, 5.0, 5.0);
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));
    let _ = log.drain();

    runtime.push_input_event(paste_chord(KeyState::Pressed));
    runtime.push_input_event(paste_chord(KeyState::Released));
    runtime.push_input_event(key_event("a", Code::KeyA, KeyState::Pressed));
    let _ = runtime.pump_at(false, start + Duration::from_millis(120));
    clipboard.finish("");
    pump_until_delivered(&mut runtime, &log, start, 140);
    assert_eq!(
        log.drain(),
        vec![SurfaceInputEvent::Key {
            pressed: true,
            key: Key::Character("a".to_owned()),
            code: Code::KeyA,
            modifiers: W3cModifiers::default(),
            repeat: false,
        }],
        "an empty clipboard pastes nothing, and releases what waited behind it"
    );
}

/// A `GpuView`'s `on_frame` hook must run on producer-requested redraws — both
/// an initial `frame.request_redraw()` after `setup` learns the viewport and an
/// external `RedrawHandle::request_redraw()` arriving while idle — without any
/// user input or layout dirtying (water-rs/waterui#5451).
#[test]
fn gpu_view_on_frame_runs_on_producer_redraw_requests() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use waterui_graphics::gpu::RedrawHandle;

    #[derive(Default)]
    struct WakeState {
        setup_done: AtomicBool,
        first_render: AtomicBool,
        post_setup_frames: AtomicUsize,
        redraw: Mutex<Option<RedrawHandle>>,
    }

    struct SelfWakingContent(Arc<WakeState>);

    impl GpuContent for SelfWakingContent {
        type Params = ();

        fn setup(&mut self, gpu: &GpuContext<'_>) {
            *self.0.redraw.lock().expect("redraw lock") = Some(gpu.redraw().clone());
            self.0.setup_done.store(true, Ordering::Release);
        }

        fn render(&mut self, frame: &mut GpuFrame<'_>) {
            if !self.0.first_render.swap(true, Ordering::AcqRel) {
                frame.request_redraw();
            }
        }
    }

    let state = Arc::new(WakeState::default());
    let view = GpuView::new(SelfWakingContent(Arc::clone(&state))).on_frame({
        let state = Arc::clone(&state);
        move || {
            if state.setup_done.load(Ordering::Acquire) {
                state.post_setup_frames.fetch_add(1, Ordering::AcqRel);
            }
        }
    });

    let mut runtime = runtime_with(view);
    let start = Instant::now();
    settled(&mut runtime, start);
    let after_initial = state.post_setup_frames.load(Ordering::Acquire);
    assert!(
        after_initial >= 1,
        "on_frame must run on the follow-up frame requested by render(), got {after_initial}"
    );

    let redraw = state
        .redraw
        .lock()
        .expect("redraw lock")
        .clone()
        .expect("setup stored a RedrawHandle");
    redraw.request_redraw();
    let _ = runtime.pump_at(false, start + Duration::from_millis(200));
    let after_external = state.post_setup_frames.load(Ordering::Acquire);
    assert!(
        after_external > after_initial,
        "on_frame must run after external RedrawHandle::request_redraw() ({after_external} <= {after_initial})"
    );
}

fn named_key_press_and_release(
    runtime: &mut HeadlessRuntime,
    name: &str,
    logical: NamedKey,
    code: Code,
) {
    for state in [KeyState::Pressed, KeyState::Released] {
        runtime.push_input_event(InputEvent::Key {
            key: KeyCode::Named(name.to_owned()),
            logical_key: Key::Named(logical),
            physical_code: code,
            repeat: false,
            state,
            modifiers: Modifiers::default(),
        });
    }
}

fn click_surface(runtime: &mut HeadlessRuntime, local_x: f64, local_y: f64) {
    let (x, y) = window_point(local_x, local_y);
    for event in [
        InputEvent::PointerDown {
            id: POINTER_ID,
            kind: PointerKind::Mouse,
            x,
            y,
            button: PointerButton::Primary,
        },
        InputEvent::PointerUp {
            id: POINTER_ID,
            kind: PointerKind::Mouse,
            x,
            y,
            button: PointerButton::Primary,
        },
    ] {
        runtime.push_input_event(event);
    }
}

fn push_modal_leak_probe_inputs(runtime: &mut HeadlessRuntime, start: Instant, wx: f32, wy: f32) {
    // Keep IME in its own batch so `ime_owned` does not suppress the key/text
    // events being tested.
    for event in [
        key_event("x", Code::KeyX, KeyState::Pressed),
        InputEvent::KeyText {
            text: "x".to_owned(),
        },
        key_event("x", Code::KeyX, KeyState::Released),
        InputEvent::TextInput {
            text: "typed".to_owned(),
        },
        paste_chord(KeyState::Pressed),
        paste_chord(KeyState::Released),
        InputEvent::Paste {
            text: "clipboard".to_owned(),
        },
        InputEvent::PointerMove {
            id: POINTER_ID,
            kind: PointerKind::Mouse,
            x: wx,
            y: wy,
        },
        InputEvent::Scroll {
            x: wx,
            y: wy,
            dx: 0.0,
            dy: -24.0,
            is_line_delta: false,
        },
    ] {
        runtime.push_input_event(event);
    }
    let _ = runtime.pump_at(false, start + Duration::from_millis(110));
    for event in [
        InputEvent::ImePreedit {
            text: "nihao".to_owned(),
            caret: Some(5),
        },
        InputEvent::ImeCommit {
            text: "中文日本語한국어".to_owned(),
        },
        InputEvent::ImeDisabled,
    ] {
        runtime.push_input_event(event);
    }
    let _ = runtime.pump_at(false, start + Duration::from_millis(120));
}

fn assert_character_key_delivered(events: &[SurfaceInputEvent], expected: &str, context: &str) {
    assert!(
        events.iter().any(|event| matches!(
            event,
            SurfaceInputEvent::Key {
                pressed: true,
                key: Key::Character(ch),
                ..
            } if ch == expected
        )),
        "{context}"
    );
}

/// Opening a modal `.dialog` over a focused embedded `GpuView` releases the
/// surface's focus and routes `Escape`, `Return`, text input, IME, paste, and
/// pointer/scroll events away from the background surface until the dialog
/// closes (water-rs/waterui#5891).
#[cfg(waterui_feature = "dialog")]
#[test]
fn dialog_over_focused_surface_takes_escape_return_and_blocks_leaked_input() {
    use waterui::dialog::{Dialog, DialogAction};

    let log = ProbeLog::default();
    let presented = Binding::bool(false);
    let confirmed = Binding::bool(false);
    let cancelled = Binding::bool(false);

    let view = probe_view(log.clone(), None).dialog({
        let confirmed = confirmed.clone();
        let cancelled = cancelled.clone();
        Dialog::new(&presented, "Confirm action")
            .action(DialogAction::new("Confirm", move || confirmed.set(true)))
            .action(DialogAction::cancel("Cancel", move || cancelled.set(true)))
    });

    let mut runtime = runtime_with_running_tasks(view);
    runtime.set_input_conventions(InputConventions::for_platform(ScrollPlatform::Apple));
    let clipboard = GatedClipboard::default();
    runtime
        .renderer_mut()
        .set_clipboard_read(clipboard.reader());
    let start = Instant::now();
    settled(&mut runtime, start);
    let _ = log.drain();

    // Focus the background embedded surface and verify it receives focus.
    click_surface(&mut runtime, 10.0, 10.0);
    let _ = runtime.pump_at(false, start + Duration::from_millis(80));
    assert!(
        log.drain()
            .iter()
            .any(|event| matches!(event, SurfaceInputEvent::Focus(true))),
        "clicking the surface must focus it"
    );

    // Present the dialog while the surface holds focus.
    presented.set(true);
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));
    assert_eq!(
        log.drain(),
        vec![SurfaceInputEvent::Focus(false)],
        "opening a modal dialog must blur the background embedded surface"
    );

    let (wx, wy) = window_point(10.0, 10.0);
    push_modal_leak_probe_inputs(&mut runtime, start, wx, wy);
    assert_eq!(
        log.drain(),
        vec![],
        "no keyboard, text, IME, paste, pointer, or scroll input may leak to the background surface while a dialog is open"
    );
    assert_eq!(
        clipboard.0.borrow().reads,
        0,
        "paste shortcut behind a modal dialog must not trigger a background surface paste"
    );

    // Escape cancels the dialog without leaking to the background surface.
    named_key_press_and_release(&mut runtime, "Escape", NamedKey::Escape, Code::Escape);
    let _ = runtime.pump_at(false, start + Duration::from_millis(140));
    assert!(
        cancelled.snapshot(),
        "Escape must invoke the dialog's cancel action"
    );
    assert!(
        !presented.snapshot(),
        "Escape must dismiss the modal dialog"
    );
    assert!(
        !log.drain()
            .iter()
            .any(|event| matches!(event, SurfaceInputEvent::Key { .. })),
        "Escape must not be forwarded to the background surface"
    );

    // After dismissal, the surface accepts focus and keyboard input again.
    let _ = runtime.pump_at(false, start + Duration::from_millis(160));
    click_surface(&mut runtime, 12.0, 12.0);
    let _ = runtime.pump_at(false, start + Duration::from_millis(180));
    let _ = log.drain();
    runtime.push_input_event(key_event("k", Code::KeyK, KeyState::Pressed));
    runtime.push_input_event(key_event("k", Code::KeyK, KeyState::Released));
    let _ = runtime.pump_at(false, start + Duration::from_millis(200));
    assert_character_key_delivered(
        &log.drain(),
        "k",
        "surface must receive keys again after the modal closes",
    );

    // Re-open the dialog while the surface is focused: Return confirms the primary action.
    presented.set(true);
    let _ = runtime.pump_at(false, start + Duration::from_millis(220));
    assert_eq!(log.drain(), vec![SurfaceInputEvent::Focus(false)]);

    named_key_press_and_release(&mut runtime, "Enter", NamedKey::Enter, Code::Enter);
    let _ = runtime.pump_at(false, start + Duration::from_millis(240));
    assert!(
        confirmed.snapshot(),
        "Return must invoke the dialog's primary action"
    );
    assert!(
        !presented.snapshot(),
        "Return must dismiss the modal dialog"
    );
    assert!(
        !log.drain()
            .iter()
            .any(|event| matches!(event, SurfaceInputEvent::Key { .. })),
        "Return must not be forwarded to the background surface"
    );
}

/// Opening a modal `.sheet` over a focused embedded `Canvas` releases the
/// canvas's focus, routes typing/IME to controls inside the sheet (never to
/// the background canvas), and lets `Escape` dismiss the sheet
/// (water-rs/waterui#5891).
#[cfg(feature = "text-field")]
#[test]
fn sheet_over_focused_canvas_takes_escape_and_routes_text_and_ime_to_sheet() {
    use waterui::sheet::Sheet;
    use waterui_controls::text_field::TextField;
    use waterui_core::Str;

    let log = ProbeLog::default();
    let sheet_open = Binding::bool(false);
    let field_value = Binding::container(Str::new());

    let canvas = Canvas::new(|_| {})
        .on_input({
            let log = log.clone();
            move |event| log.0.borrow_mut().push(event.clone())
        })
        .sheet(Sheet::new(&sheet_open, {
            let field_value = field_value.clone();
            move || vstack((TextField::new("Input", &field_value),))
        }));

    let mut runtime = runtime_with(canvas);
    let start = Instant::now();
    settled(&mut runtime, start);
    let _ = log.drain();

    // Focus the background canvas.
    click_surface(&mut runtime, 10.0, 10.0);
    let _ = runtime.pump_at(false, start + Duration::from_millis(80));
    assert!(
        log.drain()
            .iter()
            .any(|event| matches!(event, SurfaceInputEvent::Focus(true))),
        "clicking the canvas must focus it"
    );

    // Present the sheet: focus moves into the sheet's text field and leaves the canvas.
    sheet_open.set(true);
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));
    assert_eq!(
        log.drain(),
        vec![SurfaceInputEvent::Focus(false)],
        "opening a modal sheet must blur the background canvas"
    );

    // Typed text and IME commits must land in the sheet's text field, not the canvas.
    runtime.push_input_event(InputEvent::TextInput {
        text: "abc".to_owned(),
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(110));
    runtime.push_input_event(InputEvent::ImePreedit {
        text: "pre".to_owned(),
        caret: Some(3),
    });
    runtime.push_input_event(InputEvent::ImeCommit {
        text: "中文日本語한국어".to_owned(),
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(120));
    assert_eq!(
        log.drain(),
        vec![],
        "text and IME events must not leak to the background canvas while a sheet is open"
    );
    assert_eq!(
        field_value.snapshot().as_str(),
        "abc中文日本語한국어",
        "sheet's TextField must receive typed text and IME commits"
    );

    // Escape dismisses the sheet without reaching the background canvas.
    named_key_press_and_release(&mut runtime, "Escape", NamedKey::Escape, Code::Escape);
    let _ = runtime.pump_at(false, start + Duration::from_millis(140));
    assert!(
        !sheet_open.snapshot(),
        "Escape must dismiss a dismissible modal sheet"
    );
    assert!(
        !log.drain()
            .iter()
            .any(|event| matches!(event, SurfaceInputEvent::Key { .. })),
        "Escape must not leak to the background canvas"
    );

    // After closing the sheet, clicking and typing on the canvas works again.
    let _ = runtime.pump_at(false, start + Duration::from_millis(160));
    click_surface(&mut runtime, 14.0, 14.0);
    let _ = runtime.pump_at(false, start + Duration::from_millis(180));
    let _ = log.drain();
    runtime.push_input_event(key_event("z", Code::KeyZ, KeyState::Pressed));
    runtime.push_input_event(key_event("z", Code::KeyZ, KeyState::Released));
    let _ = runtime.pump_at(false, start + Duration::from_millis(200));
    assert_character_key_delivered(
        &log.drain(),
        "z",
        "canvas must receive keys again after the sheet closes",
    );
}

/// An embedded surface rendered *inside* a modal `.sheet` receives input while
/// that sheet is the active modal layer, and yields focus/Escape when a
/// `.dialog` opens above the sheet.
#[cfg(waterui_feature = "dialog")]
#[test]
fn surface_inside_sheet_receives_input_until_dialog_opens_above_it() {
    use waterui::dialog::{Dialog, DialogAction};
    use waterui::sheet::{Sheet, SheetDetent};

    let bg_log = ProbeLog::default();
    let sheet_log = ProbeLog::default();
    let sheet_open = Binding::bool(false);
    let dialog_open = Binding::bool(false);
    let dialog_cancelled = Binding::bool(false);

    let view = probe_view(bg_log.clone(), None)
        .sheet(
            Sheet::new(&sheet_open, {
                let sheet_log = sheet_log.clone();
                move || probe_view(sheet_log.clone(), None).size(SURFACE_WIDTH, SURFACE_HEIGHT)
            })
            .detents([SheetDetent::FullScreen]),
        )
        .dialog({
            let dialog_cancelled = dialog_cancelled.clone();
            Dialog::new(&dialog_open, "Overlay Dialog").action(DialogAction::cancel(
                "Cancel",
                move || {
                    dialog_cancelled.set(true);
                },
            ))
        });

    let mut runtime = runtime_with(view);
    let start = Instant::now();
    settled(&mut runtime, start);
    let _ = bg_log.drain();

    // Open the full-screen sheet and focus the surface inside it.
    sheet_open.set(true);
    let _ = runtime.pump_at(false, start + Duration::from_millis(80));
    let _ = sheet_log.drain();

    // Full-screen sheet scrolls top-aligned content, placing its 200x150
    // surface horizontally centered at y = 0..150 (center: 200, 75).
    let (sx, sy) = (200.0_f32, 75.0_f32);
    runtime.push_input_event(InputEvent::PointerDown {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x: sx,
        y: sy,
        button: PointerButton::Primary,
    });
    runtime.push_input_event(InputEvent::PointerUp {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x: sx,
        y: sy,
        button: PointerButton::Primary,
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));
    let _ = sheet_log.drain();

    runtime.push_input_event(key_event("m", Code::KeyM, KeyState::Pressed));
    runtime.push_input_event(key_event("m", Code::KeyM, KeyState::Released));
    let _ = runtime.pump_at(false, start + Duration::from_millis(120));
    assert!(
        sheet_log.drain().iter().any(|event| matches!(
            event,
            SurfaceInputEvent::Key {
                pressed: true,
                key: Key::Character(ch),
                ..
            } if ch == "m"
        )),
        "a surface inside the active modal sheet must receive keyboard input"
    );
    assert_eq!(
        bg_log.drain(),
        vec![],
        "background surface behind the sheet must not receive input"
    );

    // Open a dialog above the sheet: the sheet's surface must lose focus and
    // Escape must cancel the dialog rather than going to the sheet's surface.
    dialog_open.set(true);
    let _ = runtime.pump_at(false, start + Duration::from_millis(140));
    assert_eq!(
        sheet_log.drain(),
        vec![SurfaceInputEvent::Focus(false)],
        "opening a dialog above a sheet must blur the sheet's embedded surface"
    );

    named_key_press_and_release(&mut runtime, "Escape", NamedKey::Escape, Code::Escape);
    let _ = runtime.pump_at(false, start + Duration::from_millis(160));
    assert!(
        dialog_cancelled.snapshot(),
        "Escape must cancel the dialog stacked above the sheet"
    );
    assert!(!dialog_open.snapshot(), "dialog must close on Escape");
    assert!(
        sheet_open.snapshot(),
        "cancelling the dialog above a sheet must leave the sheet open"
    );
    assert!(
        !sheet_log
            .drain()
            .iter()
            .any(|event| matches!(event, SurfaceInputEvent::Key { .. })),
        "Escape must not leak into the sheet's embedded surface while the dialog is open"
    );
}

/// Confirming a dialog whose action unmounts the previously focused embedded
/// surface (such as closing a terminal tab) must close cleanly without
/// panicking while restoring modal return focus.
#[cfg(waterui_feature = "dialog")]
#[test]
fn closing_dialog_that_unmounts_previously_focused_surface_does_not_panic() {
    use waterui::dialog::{Dialog, DialogAction};
    use waterui_core::dynamic::watch;

    let log = ProbeLog::default();
    let show_surface = Binding::bool(true);
    let presented = Binding::bool(false);

    let builder = AnyViewBuilder::<AnyView>::new({
        let log = log.clone();
        let show_surface = show_surface.clone();
        let presented = presented.clone();
        move || {
            let log = log.clone();
            let close_surface = show_surface.clone();
            AnyView::new(
                vstack((
                    vstack((text("header"),))
                        .size(crate::num_cast::u32_as_f32(WINDOW_WIDTH), HEADER_HEIGHT),
                    watch(show_surface.clone(), move |visible| {
                        if visible {
                            AnyView::new(
                                probe_view(log.clone(), None).size(SURFACE_WIDTH, SURFACE_HEIGHT),
                            )
                        } else {
                            AnyView::new(text("closed").size(SURFACE_WIDTH, SURFACE_HEIGHT))
                        }
                    }),
                ))
                .dialog(Dialog::new(&presented, "Close tab?").action(
                    DialogAction::new("Close", move || {
                        close_surface.set(false);
                    }),
                )),
            )
        }
    });

    let mut runtime = HeadlessRuntime::new_for_tests(
        test_environment(),
        builder,
        WINDOW_WIDTH,
        WINDOW_HEIGHT,
        MinimalTestTheme::default(),
    );
    let start = Instant::now();
    settled(&mut runtime, start);
    let _ = log.drain();

    // Focus the surface, open the dialog, and confirm with Return.
    press_at(&mut runtime, 10.0, 10.0);
    let (wx, wy) = window_point(10.0, 10.0);
    runtime.push_input_event(InputEvent::PointerUp {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x: wx,
        y: wy,
        button: PointerButton::Primary,
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(80));
    let _ = log.drain();

    presented.set(true);
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));
    assert_eq!(log.drain(), vec![SurfaceInputEvent::Focus(false)]);

    named_key_press_and_release(&mut runtime, "Enter", NamedKey::Enter, Code::Enter);
    let _ = runtime.pump_at(false, start + Duration::from_millis(120));
    let _ = runtime.pump_at(false, start + Duration::from_millis(140));
    assert!(!presented.snapshot());
    assert!(!show_surface.snapshot());
}

#[test]
fn gpu_surface_cursor_style_updates_from_pointer_and_modifiers() {
    use core::cell::Cell;
    use waterui::cursor::CursorStyle;
    use waterui_graphics::input::Modifiers as W3cModifiers;

    let pointer = Rc::new(RefCell::new(kurbo::Point::ZERO));
    let ctrl_held = Rc::new(Cell::new(false));
    let view = GpuView::new(InputProbe)
        .on_input({
            let pointer = Rc::clone(&pointer);
            let ctrl_held = Rc::clone(&ctrl_held);
            move |event| match event {
                SurfaceInputEvent::PointerMove { position } => *pointer.borrow_mut() = *position,
                SurfaceInputEvent::Modifiers(modifiers) => {
                    ctrl_held.set(modifiers.contains(W3cModifiers::CONTROL));
                }
                _ => {}
            }
        })
        .on_cursor_style({
            let pointer = Rc::clone(&pointer);
            let ctrl_held = Rc::clone(&ctrl_held);
            move || {
                let pos = *pointer.borrow();
                if (20.0..=120.0).contains(&pos.x) && (20.0..=80.0).contains(&pos.y) {
                    Some(if ctrl_held.get() {
                        CursorStyle::PointingHand
                    } else {
                        CursorStyle::IBeam
                    })
                } else {
                    None
                }
            }
        })
        .cursor(CursorStyle::Crosshair);

    let mut runtime = runtime_with(view);
    let start = Instant::now();
    settled(&mut runtime, start);

    // Move over the surface cell region: surface cursor overrides the outer `.cursor(...)`.
    let (cell_wx, cell_wy) = window_point(50.0, 40.0);
    runtime.push_input_event(InputEvent::PointerMove {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x: cell_wx,
        y: cell_wy,
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(20));
    assert_eq!(
        runtime.renderer().cursor_style_at(cell_wx, cell_wy),
        CursorStyle::IBeam
    );

    // Holding Ctrl switches the link region cursor to PointingHand after modifier delivery.
    press_at(&mut runtime, 50.0, 40.0);
    let _ = runtime.pump_at(false, start + Duration::from_millis(40));
    runtime.push_input_event(InputEvent::ModifiersChanged(Modifiers {
        shift: false,
        control: true,
        alt: false,
        super_key: false,
    }));
    let _ = runtime.pump_at(false, start + Duration::from_millis(60));
    assert_eq!(
        runtime.renderer().cursor_style_at(cell_wx, cell_wy),
        CursorStyle::PointingHand
    );

    // Releasing Ctrl restores IBeam.
    runtime.push_input_event(InputEvent::ModifiersChanged(Modifiers::default()));
    let _ = runtime.pump_at(false, start + Duration::from_millis(80));
    assert_eq!(
        runtime.renderer().cursor_style_at(cell_wx, cell_wy),
        CursorStyle::IBeam
    );

    // Moving onto padding inside the surface where `on_cursor_style` returns `None` falls back to `.cursor(...)`.
    let (pad_wx, pad_wy) = window_point(5.0, 5.0);
    runtime.push_input_event(InputEvent::PointerMove {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x: pad_wx,
        y: pad_wy,
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(100));
    assert_eq!(
        runtime.renderer().cursor_style_at(pad_wx, pad_wy),
        CursorStyle::Crosshair
    );
}

#[test]
fn canvas_cursor_style_updates_from_pointer_and_falls_back_to_arrow() {
    use core::cell::Cell;
    use waterui::cursor::CursorStyle;
    use waterui_graphics::canvas::Canvas;
    use waterui_graphics::input::Modifiers;

    let pointer = Rc::new(RefCell::new(kurbo::Point::ZERO));
    let ctrl_held = Rc::new(Cell::new(false));
    let canvas = Canvas::new(|_cx| {})
        .on_input({
            let pointer = Rc::clone(&pointer);
            let ctrl_held = Rc::clone(&ctrl_held);
            move |event| match event {
                SurfaceInputEvent::PointerMove { position } => {
                    *pointer.borrow_mut() = kurbo::Point::new(position.x, position.y);
                }
                SurfaceInputEvent::Modifiers(modifiers) => {
                    ctrl_held.set(modifiers.contains(Modifiers::CONTROL));
                }
                _ => {}
            }
        })
        .on_cursor_style({
            let pointer = Rc::clone(&pointer);
            let ctrl_held = Rc::clone(&ctrl_held);
            move || {
                let pos = *pointer.borrow();
                if (20.0..=120.0).contains(&pos.x) && (20.0..=80.0).contains(&pos.y) {
                    Some(if ctrl_held.get() {
                        CursorStyle::PointingHand
                    } else {
                        CursorStyle::IBeam
                    })
                } else {
                    None
                }
            }
        });

    let mut runtime = runtime_with(canvas);
    let start = Instant::now();
    settled(&mut runtime, start);

    let (cell_wx, cell_wy) = window_point(50.0, 40.0);
    runtime.push_input_event(InputEvent::PointerMove {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x: cell_wx,
        y: cell_wy,
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(20));
    assert_eq!(
        runtime.renderer().cursor_style_at(cell_wx, cell_wy),
        CursorStyle::IBeam
    );

    let (pad_wx, pad_wy) = window_point(5.0, 5.0);
    runtime.push_input_event(InputEvent::PointerMove {
        id: POINTER_ID,
        kind: PointerKind::Mouse,
        x: pad_wx,
        y: pad_wy,
    });
    let _ = runtime.pump_at(false, start + Duration::from_millis(40));
    assert_eq!(
        runtime.renderer().cursor_style_at(pad_wx, pad_wy),
        CursorStyle::Arrow
    );
}
