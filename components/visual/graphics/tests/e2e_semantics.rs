//! Accessibility semantics coverage for graphics views.

use waterui::Binding;
use waterui::Str;
use waterui::ViewExt as _;
use waterui::accessibility::{AccessibilityRole, AccessibilityState};
use waterui::graphics::color::{Color, Working, WorkingColor};
use waterui::layout::{Point, Rect, Size, UnitPoint};
use waterui::reactive::SignalExt as _;
use waterui::text::Text;
use waterui_graphics::canvas::{AccessibilityElement, Canvas, Drawing};
use waterui_graphics::{
    AnimatedMeshGradient, AnimatedMeshGradientConfig, Gradient, MeshGradient, ShaderPaintView,
};
use waterui_testing::{Role, SemanticApp};

fn linear_gradient_view() -> impl waterui::View {
    Gradient::linear(
        [Color::srgb_hex("#0F172A"), Color::srgb_hex("#38BDF8")],
        UnitPoint::TOP_LEADING,
        UnitPoint::BOTTOM_TRAILING,
    )
    .size(180.0, 120.0)
    .a11y_role(AccessibilityRole::Image)
    .a11y_label("Linear gradient")
}

fn mesh_gradient_view() -> impl waterui::View {
    let colors = Binding::container(vec![
        Color::new(Working(WorkingColor::BLACK)),
        Color::new(Working(WorkingColor::WHITE)),
        Color::new(Working(WorkingColor::WHITE)),
        Color::new(Working(WorkingColor::BLACK)),
    ]);
    MeshGradient::new(2, 2, colors)
        .size(180.0, 120.0)
        .a11y_role(AccessibilityRole::Image)
        .a11y_label("Mesh gradient")
}

fn animated_mesh_gradient_view() -> impl waterui::View {
    AnimatedMeshGradient::new(AnimatedMeshGradientConfig::soft_blush())
        .size(180.0, 120.0)
        .a11y_role(AccessibilityRole::Image)
        .a11y_label("Animated mesh gradient")
}

fn shader_paint_view() -> impl waterui::View {
    ShaderPaintView::new(include_str!("fixtures/two_tone.wgsl"))
        .expect("fixture two_tone.wgsl is valid")
        .size(180.0, 120.0)
        .a11y_role(AccessibilityRole::Image)
        .a11y_label("Shader paint")
}

/// A drawing that names itself, the way an SVG with a `<title>` does.
fn labeled_drawing_view() -> impl waterui::View {
    let drawing = Drawing::record(Size::new(24.0, 24.0), |cx| {
        cx.fill(
            Rect::from_size(Size::new(24.0, 24.0)),
            WorkingColor::new([0.0, 0.0, 0.0, 1.0]),
        );
    });
    Canvas::from(drawing).offered_label(Str::from("Warning sign"))
}

/// The same drawing, named by the application instead.
fn renamed_drawing_view() -> impl waterui::View {
    labeled_drawing_view().a11y_label("Severe weather")
}

fn assert_image_node(app: &mut SemanticApp, case: &str, label: &str) {
    assert!(
        app.query().role(Role::IMAGE).label(label).exists(),
        "{case}: an image node named {label} must be present"
    );
}

#[waterui::test(linear_gradient_view)]
fn linear_gradient_exposes_accessibility_image(app: &mut SemanticApp) {
    assert_image_node(
        app,
        "linear-gradient-exposes-accessibility-image",
        "Linear gradient",
    );
}

#[waterui::test(mesh_gradient_view)]
fn mesh_gradient_exposes_accessibility_image(app: &mut SemanticApp) {
    assert_image_node(
        app,
        "mesh-gradient-exposes-accessibility-image",
        "Mesh gradient",
    );
}

#[waterui::test(animated_mesh_gradient_view)]
fn animated_mesh_gradient_exposes_accessibility_image(app: &mut SemanticApp) {
    assert_image_node(
        app,
        "animated-mesh-gradient-exposes-accessibility-image",
        "Animated mesh gradient",
    );
}

#[waterui::test(shader_paint_view)]
fn shader_paint_exposes_accessibility_image(app: &mut SemanticApp) {
    assert_image_node(
        app,
        "shader-paint-exposes-accessibility-image",
        "Shader paint",
    );
}

#[waterui::test(labeled_drawing_view)]
fn a_drawing_canvas_offers_its_own_name(app: &mut SemanticApp) {
    assert_image_node(app, "a-drawing-canvas-offers-its-own-name", "Warning sign");
}

#[waterui::test(renamed_drawing_view)]
fn the_application_label_wins_over_the_drawings_own(app: &mut SemanticApp) {
    assert_image_node(
        app,
        "the-application-label-wins-over-the-drawings-own",
        "Severe weather",
    );
    assert!(
        !app.query().label("Warning sign").exists(),
        "the drawing's own name must not reach the tree once the application named it"
    );
}

#[test]
fn canvas_child_accessibility_elements_are_queryable_and_activatable() {
    use waterui::reactive::{Signal as _, binding};

    let selected = binding(1_u64);
    let mut app =
        waterui_testing::ui().mount({
            let selected = selected.clone();
            move || {
                let selected = selected.clone();
                Canvas::new(move |cx| {
                    for (id, label, value, x) in
                        [(1_u64, "Jan", "$120", 0.0_f32), (2, "Feb", "$180", 40.0)]
                    {
                        let selected_for_state = selected.clone();
                        let selected_for_action = selected.clone();
                        cx.accessibility(
                            AccessibilityElement::new(
                                id,
                                Rect::new(Point::new(x, 0.0), Size::new(32.0, 60.0)),
                                AccessibilityRole::Button,
                            )
                            .label(Text::verbatim(label))
                            .value(value)
                            .state(selected_for_state.map(move |current| {
                                AccessibilityState::new().selected(current == id)
                            }))
                            .on_activate(move || selected_for_action.set(id)),
                        );
                    }
                })
                .offered_label(Str::from("Monthly revenue"))
                .offered_value(Str::from("2 bars"))
            }
        });

    app.query()
        .role(Role::GROUP)
        .label("Monthly revenue")
        .value("2 bars")
        .assert_exists();
    app.query()
        .role(Role::BUTTON)
        .label("Jan")
        .value("$120")
        .selected(true)
        .assert_exists();
    app.query()
        .role(Role::BUTTON)
        .label("Feb")
        .value("$180")
        .selected(false)
        .assert_exists();

    app.query().role(Role::BUTTON).label("Feb").tap();
    assert_eq!(selected.snapshot(), 2);
    app.query()
        .role(Role::BUTTON)
        .label("Feb")
        .selected(true)
        .assert_exists();
    app.query()
        .role(Role::BUTTON)
        .label("Jan")
        .selected(false)
        .assert_exists();
}
