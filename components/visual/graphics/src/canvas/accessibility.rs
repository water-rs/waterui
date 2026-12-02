//! Child accessibility elements published by a [`Canvas`](super::Canvas).

use alloc::rc::{Rc, Weak};
use core::cell::RefCell;
use core::fmt;

use nami::signal::IntoComputed;
use nami::watcher::{BoxWatcherGuard, Context};
use nami::{Computed, Signal, SignalExt as _};
use waterui_accessibility::{
    AccessibilityLabel, AccessibilityRole, AccessibilityState, AccessibilityValue,
};
use waterui_core::layout::{Point, Rect, Size};
use waterui_core::{Environment, Str};
use waterui_text::Text;
use waterui_text::styled::StyledStr;

use crate::canvas::cx::Shared;
use crate::canvas::geometry::lower_rect;
use crate::canvas::operand::Operand;
use crate::draw::kurbo;

/// Activation callback invoked when an assistive technology activates a child
/// accessibility element.
pub type AccessibilityActionCallback = Rc<dyn Fn()>;

/// Marker for [`IntoAccessibilityText`] backed by [`Text`].
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct TextElementText;

/// Marker for [`IntoAccessibilityText`] backed by `Option<Text>`.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct OptionalTextElementText;

/// Marker for [`IntoAccessibilityText`] backed by [`StyledStr`].
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct StyledElementText;

/// Marker for [`IntoAccessibilityText`] backed by a [`Str`] signal.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct StrSignalElementText;

/// Marker for [`IntoAccessibilityText`] backed by an `Option<Str>` signal.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct OptionalStrSignalElementText;

/// Marker for [`IntoAccessibilityText`] backed by a [`Text`] signal.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct TextSignalElementText;

/// Marker for [`IntoAccessibilityText`] backed by an `Option<Text>` signal.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct OptionalTextSignalElementText;

/// Marker for [`IntoAccessibilityText`] backed by [`AccessibilityLabel`] or [`AccessibilityValue`].
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct MetadataElementText;

type ElementTextResolver = dyn Fn(&Environment) -> Computed<Option<Str>>;

#[derive(Clone)]
enum ElementTextInner {
    Signal(Computed<Option<Str>>),
    Resolved(Rc<ElementTextResolver>),
}

/// Opaque text payload produced by [`IntoAccessibilityText`].
#[doc(hidden)]
#[derive(Clone)]
pub struct ElementText(ElementTextInner);

impl fmt::Debug for ElementText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            ElementTextInner::Signal(_) => f.write_str("ElementText::Signal(..)"),
            ElementTextInner::Resolved(_) => f.write_str("ElementText::Resolved(..)"),
        }
    }
}

impl ElementText {
    const fn signal(signal: Computed<Option<Str>>) -> Self {
        Self(ElementTextInner::Signal(signal))
    }

    fn resolved(resolver: impl Fn(&Environment) -> Computed<Option<Str>> + 'static) -> Self {
        Self(ElementTextInner::Resolved(Rc::new(resolver)))
    }

    pub(crate) fn resolve(&self, env: &Environment) -> Computed<Option<Str>> {
        match &self.0 {
            ElementTextInner::Signal(signal) => signal.clone(),
            ElementTextInner::Resolved(resolver) => resolver(env),
        }
    }
}

struct CombinedGuard {
    _outer: BoxWatcherGuard,
    inner: Rc<RefCell<Option<BoxWatcherGuard>>>,
}

impl Drop for CombinedGuard {
    fn drop(&mut self) {
        drop(self.inner.borrow_mut().take());
    }
}

impl nami::watcher::WatcherGuard for CombinedGuard {}

/// Flattens a signal of `Option<Computed<Option<Str>>>` so both outer
/// replacement and inner updates notify watchers cleanly.
#[derive(Clone)]
struct SwitchOptionalStr {
    outer: Computed<Option<Computed<Option<Str>>>>,
}

impl Signal for SwitchOptionalStr {
    type Output = Option<Str>;
    type Guard = BoxWatcherGuard;

    fn snapshot(&self) -> Option<Str> {
        self.outer.snapshot().and_then(|inner| inner.snapshot())
    }

    fn watch(&self, watcher: impl Fn(Context<Option<Str>>) + 'static) -> BoxWatcherGuard {
        let watcher = Rc::new(watcher);
        let inner_guard: Rc<RefCell<Option<BoxWatcherGuard>>> = Rc::new(RefCell::new(None));

        let bind_inner = {
            let watcher = Rc::clone(&watcher);
            let inner_guard = Rc::clone(&inner_guard);
            Rc::new(move |inner: Option<Computed<Option<Str>>>| {
                // Drop any prior inner watch before attaching the new one.
                drop(inner_guard.borrow_mut().take());
                if let Some(inner) = inner {
                    let watcher = Rc::clone(&watcher);
                    let guard: BoxWatcherGuard = inner.watch(move |ctx| watcher(ctx));
                    *inner_guard.borrow_mut() = Some(guard);
                }
            })
        };

        bind_inner(self.outer.snapshot());

        let outer_guard: BoxWatcherGuard = {
            let watcher = Rc::clone(&watcher);
            let bind_inner = Rc::clone(&bind_inner);
            self.outer.watch(move |ctx| {
                let (next_inner, metadata) = ctx.into_parts();
                let next_value = next_inner.as_ref().and_then(Computed::snapshot);
                bind_inner(next_inner);
                watcher(Context::new(next_value, metadata));
            })
        };

        Box::new(CombinedGuard {
            _outer: outer_guard,
            inner: inner_guard,
        })
    }
}

fn resolve_text(text: &Text, env: &Environment) -> Computed<Option<Str>> {
    text.resolve(env)
        .content()
        .map(|styled| Some(styled.to_semantic()))
        .computed()
}

/// Inputs accepted by [`AccessibilityElement::label`] and
/// [`AccessibilityElement::value`].
///
/// Supports static and localized [`Text`] (including `text!(...)`),
/// [`StyledStr`], [`AccessibilityLabel`], [`AccessibilityValue`], and any
/// static or reactive signal of [`Str`], `Option<Str>`, [`Text`], or
/// `Option<Text>`.
pub trait IntoAccessibilityText<Marker> {
    #[doc(hidden)]
    fn into_element_text(self) -> ElementText;
}

impl IntoAccessibilityText<TextElementText> for Text {
    fn into_element_text(self) -> ElementText {
        ElementText::resolved(move |env| resolve_text(&self, env))
    }
}

impl IntoAccessibilityText<OptionalTextElementText> for Option<Text> {
    fn into_element_text(self) -> ElementText {
        self.map_or_else(
            || ElementText::signal(Computed::constant(None)),
            |text| ElementText::resolved(move |env| resolve_text(&text, env)),
        )
    }
}

impl IntoAccessibilityText<StyledElementText> for StyledStr {
    fn into_element_text(self) -> ElementText {
        ElementText::signal(Computed::constant(Some(self.to_semantic())))
    }
}

impl<T: IntoComputed<Str>> IntoAccessibilityText<StrSignalElementText> for T {
    fn into_element_text(self) -> ElementText {
        ElementText::signal(self.into_computed().map(Some).computed())
    }
}

impl<S: Signal<Output = Option<Str>> + 'static> IntoAccessibilityText<OptionalStrSignalElementText>
    for S
{
    fn into_element_text(self) -> ElementText {
        ElementText::signal(Computed::new(self))
    }
}

impl<S: Signal<Output = Text> + 'static> IntoAccessibilityText<TextSignalElementText> for S {
    fn into_element_text(self) -> ElementText {
        let computed = Computed::new(self);
        ElementText::resolved(move |env| {
            let text = Text::new(computed.clone());
            resolve_text(&text, env)
        })
    }
}

impl<S: Signal<Output = Option<Text>> + 'static>
    IntoAccessibilityText<OptionalTextSignalElementText> for S
{
    fn into_element_text(self) -> ElementText {
        let computed = Computed::new(self);
        ElementText::resolved(move |env| {
            let env = env.clone();
            let outer = computed
                .map(move |opt: Option<Text>| opt.map(|text| resolve_text(&text, &env)))
                .computed();
            Computed::new(SwitchOptionalStr { outer })
        })
    }
}

impl IntoAccessibilityText<MetadataElementText> for AccessibilityLabel {
    fn into_element_text(self) -> ElementText {
        ElementText::resolved(move |env| self.resolve(env).map(Some).computed())
    }
}

impl IntoAccessibilityText<MetadataElementText> for AccessibilityValue {
    fn into_element_text(self) -> ElementText {
        ElementText::resolved(move |env| self.resolve(env).map(Some).computed())
    }
}

/// A child accessibility element declared inside a [`Canvas`](super::Canvas)
/// closure via [`Cx::accessibility`](super::Cx::accessibility).
///
/// Each element carries a stable `id` within its canvas, logical `bounds` in the
/// active drawing coordinate space, a semantic [`AccessibilityRole`], optional
/// reactive label/value text, reactive [`AccessibilityState`], and an optional
/// activation callback.
pub struct AccessibilityElement {
    pub(crate) id: u64,
    pub(crate) bounds: Computed<Rect>,
    pub(crate) role: AccessibilityRole,
    pub(crate) label: Option<ElementText>,
    pub(crate) value: Option<ElementText>,
    pub(crate) state: Computed<AccessibilityState>,
    pub(crate) action: Option<AccessibilityActionCallback>,
}

impl fmt::Debug for AccessibilityElement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccessibilityElement")
            .field("id", &self.id)
            .field("role", &self.role)
            .field("has_label", &self.label.is_some())
            .field("has_value", &self.value.is_some())
            .field("has_action", &self.action.is_some())
            .finish_non_exhaustive()
    }
}

impl AccessibilityElement {
    /// Creates a child accessibility element with stable `id`, logical
    /// `bounds` in the current canvas coordinate space, and semantic `role`.
    pub fn new(id: u64, bounds: impl Into<Operand<Rect>>, role: AccessibilityRole) -> Self {
        Self {
            id,
            bounds: bounds.into().into_computed(),
            role,
            label: None,
            value: None,
            state: Computed::constant(AccessibilityState::new()),
            action: None,
        }
    }

    /// Sets the element's accessible label (static, localized [`Text`], or
    /// reactive signal).
    #[must_use]
    pub fn label<M>(mut self, label: impl IntoAccessibilityText<M>) -> Self {
        self.label = Some(label.into_element_text());
        self
    }

    /// Sets the element's accessible value announced beside its label (static,
    /// localized [`Text`], or reactive signal).
    #[must_use]
    pub fn value<M>(mut self, value: impl IntoAccessibilityText<M>) -> Self {
        self.value = Some(value.into_element_text());
        self
    }

    /// Sets the element's semantic [`AccessibilityState`] (static or reactive).
    #[must_use]
    pub fn state(mut self, state: impl Into<Operand<AccessibilityState>>) -> Self {
        self.state = state.into().into_computed();
        self
    }

    /// Registers a callback invoked when assistive technology activates this
    /// child element.
    #[must_use]
    pub fn on_activate(mut self, action: impl Fn() + 'static) -> Self {
        self.action = Some(Rc::new(action));
        self
    }
}

/// One resolved child accessibility element snapshot produced by
/// [`CanvasView::accessibility_children`](super::view::CanvasView::accessibility_children)
/// for backends to project into their native accessibility trees.
#[derive(Clone)]
pub struct CanvasAccessibilityElement {
    id: u64,
    bounds: Rect,
    role: AccessibilityRole,
    label: Option<Str>,
    value: Option<Str>,
    state: AccessibilityState,
    action: Option<AccessibilityActionCallback>,
}

impl fmt::Debug for CanvasAccessibilityElement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CanvasAccessibilityElement")
            .field("id", &self.id)
            .field("bounds", &self.bounds)
            .field("role", &self.role)
            .field("label", &self.label)
            .field("value", &self.value)
            .field("state", &self.state)
            .field("has_action", &self.action.is_some())
            .finish()
    }
}

impl CanvasAccessibilityElement {
    /// Stable child identifier within the owning canvas.
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// Logical bounds in canvas-local coordinates (with enclosing canvas
    /// transforms already applied).
    #[must_use]
    pub const fn bounds(&self) -> Rect {
        self.bounds
    }

    /// Semantic accessibility role.
    #[must_use]
    pub const fn role(&self) -> &AccessibilityRole {
        &self.role
    }

    /// Resolved accessible label, if any.
    #[must_use]
    pub const fn label(&self) -> Option<&Str> {
        self.label.as_ref()
    }

    /// Resolved accessible value, if any.
    #[must_use]
    pub const fn value(&self) -> Option<&Str> {
        self.value.as_ref()
    }

    /// Resolved semantic accessibility state.
    #[must_use]
    pub const fn state(&self) -> &AccessibilityState {
        &self.state
    }

    /// Optional activation callback.
    #[must_use]
    pub const fn action(&self) -> Option<&AccessibilityActionCallback> {
        self.action.as_ref()
    }

    /// Invokes the element's activation callback if present and not disabled,
    /// returning `true` when invoked.
    #[must_use]
    pub fn activate(&self) -> bool {
        if self.state.is_disabled() {
            return false;
        }
        self.action.as_ref().is_some_and(|action| {
            action();
            true
        })
    }
}

/// A mounted child accessibility element held inside a canvas [`Recording`](super::cx::Recording).
pub struct ResolvedAccessibilityElement {
    id: u64,
    bounds: Computed<Rect>,
    role: AccessibilityRole,
    label: Computed<Option<Str>>,
    value: Computed<Option<Str>>,
    state: Computed<AccessibilityState>,
    action: Option<AccessibilityActionCallback>,
    shared: Weak<Shared>,
    _watchers: [BoxWatcherGuard; 4],
}

impl Drop for ResolvedAccessibilityElement {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.upgrade() {
            shared.unregister_accessibility();
        }
    }
}

impl ResolvedAccessibilityElement {
    pub(crate) fn mount(element: AccessibilityElement, shared: &Rc<Shared>) -> Self {
        shared.register_accessibility();
        let label = element
            .label
            .map_or_else(|| Computed::constant(None), |t| t.resolve(&shared.env));
        let value = element
            .value
            .map_or_else(|| Computed::constant(None), |t| t.resolve(&shared.env));
        let bounds = element.bounds;
        let state = element.state;

        let watch = |weak: Weak<Shared>| {
            move || {
                if let Some(shared) = weak.upgrade() {
                    shared.mark_accessibility_dirty();
                }
            }
        };

        let on_bounds = watch(Rc::downgrade(shared));
        let on_label = watch(Rc::downgrade(shared));
        let on_value = watch(Rc::downgrade(shared));
        let on_state = watch(Rc::downgrade(shared));

        let watchers = [
            bounds.watch(move |_| on_bounds()),
            label.watch(move |_| on_label()),
            value.watch(move |_| on_value()),
            state.watch(move |_| on_state()),
        ];

        Self {
            id: element.id,
            bounds,
            role: element.role,
            label,
            value,
            state,
            action: element.action,
            shared: Rc::downgrade(shared),
            _watchers: watchers,
        }
    }

    pub(crate) fn snapshot(&self, transform: kurbo::Affine) -> CanvasAccessibilityElement {
        let raw_bounds = self.bounds.snapshot();
        let bounds = transform_rect(transform, raw_bounds);
        CanvasAccessibilityElement {
            id: self.id,
            bounds,
            role: self.role.clone(),
            label: self.label.snapshot(),
            value: self.value.snapshot(),
            state: self.state.snapshot(),
            action: self.action.clone(),
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "canvas coordinates are logical f32 points; kurbo operates in f64"
)]
fn transform_rect(transform: kurbo::Affine, rect: Rect) -> Rect {
    if transform == kurbo::Affine::IDENTITY {
        return rect;
    }
    let transformed = transform.transform_rect_bbox(lower_rect(rect));
    Rect::new(
        Point::new(transformed.x0 as f32, transformed.y0 as f32),
        Size::new(transformed.width() as f32, transformed.height() as f32),
    )
}
