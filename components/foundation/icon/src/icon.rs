//! Unified [`Icon`] view and shared [`IconSize`] environment channel.

use waterui_accessibility::{
    AccessibilityChildren, AccessibilityHidden, AccessibilityLabel, AccessibilityRole, default_role,
};
use waterui_core::layout::LayoutDirection;
use waterui_core::plugin::Plugin;
use waterui_core::{Computed, Environment, IntoSignal, Metadata, OneOf2, SignalExt as _, View};
#[cfg(feature = "svg")]
use waterui_core::{OneOf3, Str};
#[cfg(feature = "svg")]
use waterui_layout::frame::Frame;
use waterui_layout::layout_direction;
use waterui_shape::style::Scale;
use waterui_signal::IntoSignalF32;
#[cfg(feature = "svg")]
use waterui_svg::Svg;

use crate::IconGlyph;

/// Controls whether an icon mirrors horizontally under right-to-left layout.
#[derive(Debug, Clone)]
pub enum AutoMirror {
    /// Fixed compile-time or constant mirroring flag.
    Static(bool),
    /// Reactive mirroring signal.
    Reactive(Computed<bool>),
}

/// Hides an unnamed icon's internal glyph/SVG geometry from assistive technology
/// (decorative by default), and exposes a single [`AccessibilityRole::Image`]
/// leaf with suppressed internal descendants when an explicit `.a11y_label(...)`
/// is present in `env`.
pub fn wrap_icon_accessibility<V: View>(view: V, env: &Environment) -> impl View {
    if env.get::<AccessibilityLabel>().is_some() {
        OneOf2::A(default_role(
            env,
            Metadata::new(view, AccessibilityChildren::ExcludeDescendants),
            AccessibilityRole::Image,
        ))
    } else {
        OneOf2::B(Metadata::new(view, AccessibilityHidden::new(true)))
    }
}

/// Applies RTL horizontal mirroring before wrapping `view` in icon accessibility metadata.
pub fn wrap_icon_with_mirror<V: View>(
    view: V,
    auto_mirror: AutoMirror,
    env: &Environment,
) -> impl View {
    let direction = layout_direction(env);
    let mirrored = match auto_mirror {
        AutoMirror::Static(false) => OneOf2::A(view),
        AutoMirror::Static(true) => {
            let scale_x = direction.map(|dir| match dir {
                LayoutDirection::RightToLeft => -1.0_f32,
                LayoutDirection::LeftToRight => 1.0_f32,
            });
            OneOf2::B(Metadata::new(view, Scale::xy(scale_x, 1.0)))
        }
        AutoMirror::Reactive(mirror) => {
            let scale_x = mirror.zip(&direction).map(|(mirror, dir)| {
                if mirror && matches!(dir, LayoutDirection::RightToLeft) {
                    -1.0_f32
                } else {
                    1.0_f32
                }
            });
            OneOf2::B(Metadata::new(view, Scale::xy(scale_x, 1.0)))
        }
    };
    wrap_icon_accessibility(mirrored, env)
}

/// Default logical icon size in points when no [`IconSize`] plugin is installed.
pub const DEFAULT_ICON_SIZE: f32 = 24.0;

/// Shared icon-size channel installed in the [`Environment`].
///
/// Icons resolve their size from the nearest enclosing [`IconSize`] in the
/// environment, falling back to [`DEFAULT_ICON_SIZE`] (24 pt) when none is
/// installed.
#[derive(Debug, Clone)]
pub struct IconSize(Computed<f32>);

impl IconSize {
    /// Creates an [`IconSize`] channel from a constant or reactive `f32` signal.
    #[must_use]
    pub fn new(size: impl IntoSignalF32) -> Self {
        Self(size.into_signal_f32().computed())
    }

    /// Returns the reactive icon size signal in points.
    #[must_use]
    pub const fn size(&self) -> &Computed<f32> {
        &self.0
    }
}

impl Default for IconSize {
    fn default() -> Self {
        Self::new(DEFAULT_ICON_SIZE)
    }
}

impl Plugin for IconSize {}

#[derive(Debug, Clone)]
enum IconBacking {
    Glyph(IconGlyph),
    #[cfg(feature = "svg")]
    Svg {
        svg: Svg,
        viewbox: Option<(f32, f32)>,
    },
}

/// A portable UI icon returned by icon pack crates.
///
/// Every icon pack returns `Icon` from its `snake_case` constructor functions;
/// whether an icon draws from an SVG path or a webfont [`IconGlyph`] is
/// controlled by pack Cargo features rather than by distinct public types.
///
/// Colour comes from `.foreground(...)`, and size comes from [`IconSize`]
/// (or `.icon_size(...)`).
#[derive(Debug, Clone)]
#[must_use = "an `Icon` does nothing unless it is rendered as part of a view"]
pub struct Icon {
    backing: IconBacking,
    auto_mirror: AutoMirror,
}

impl Icon {
    /// Creates an [`Icon`] backed by a webfont [`IconGlyph`].
    pub const fn from_glyph(glyph: IconGlyph) -> Self {
        let auto_mirror = glyph.auto_mirror();
        Self {
            backing: IconBacking::Glyph(glyph),
            auto_mirror: AutoMirror::Static(auto_mirror),
        }
    }

    /// Creates an [`Icon`] wrapping an [`Svg`].
    #[cfg(feature = "svg")]
    pub const fn from_svg(svg: Svg) -> Self {
        Self {
            backing: IconBacking::Svg { svg, viewbox: None },
            auto_mirror: AutoMirror::Static(false),
        }
    }

    /// Creates an [`Icon`] from filled SVG path data and its viewbox dimensions.
    #[cfg(feature = "svg")]
    pub fn from_path(path_data: impl Into<Str>, width: f32, height: f32) -> Self {
        Self {
            backing: IconBacking::Svg {
                svg: Svg::from_path(path_data, width, height),
                viewbox: Some((width, height)),
            },
            auto_mirror: AutoMirror::Static(false),
        }
    }

    /// Renders a path-backed [`Icon`] as strokes instead of filled shapes.
    #[cfg(feature = "svg")]
    pub fn stroked(self) -> Self {
        Self {
            backing: match self.backing {
                IconBacking::Glyph(glyph) => IconBacking::Glyph(glyph),
                IconBacking::Svg { svg, viewbox } => IconBacking::Svg {
                    svg: svg.stroked(),
                    viewbox,
                },
            },
            auto_mirror: self.auto_mirror,
        }
    }

    /// Controls whether this icon mirrors horizontally under right-to-left layout.
    ///
    /// Directional icon-pack constructors default this to `true`; non-directional
    /// icons default to `false`. Accepts either a plain `bool` or a reactive
    /// boolean signal.
    pub fn auto_mirror(self, auto_mirror: impl IntoSignal<bool>) -> Self {
        Self {
            backing: self.backing,
            auto_mirror: AutoMirror::Reactive(auto_mirror.into_signal().computed()),
        }
    }
}

impl From<IconGlyph> for Icon {
    fn from(glyph: IconGlyph) -> Self {
        Self::from_glyph(glyph)
    }
}

#[cfg(feature = "svg")]
impl From<Svg> for Icon {
    fn from(svg: Svg) -> Self {
        Self::from_svg(svg)
    }
}

#[cfg(feature = "svg")]
fn fit_viewbox(viewbox: Option<(f32, f32)>, size: f32) -> (f32, f32) {
    let Some((vw, vh)) = viewbox else {
        return (size, size);
    };
    let longest = vw.max(vh);
    if longest <= 0.0 || !longest.is_finite() {
        return (size, size);
    }
    let scale = size / longest;
    (vw * scale, vh * scale)
}

#[cfg(feature = "svg")]
impl View for Icon {
    fn body(self, env: &Environment) -> impl View {
        let auto_mirror = self.auto_mirror;
        match self.backing {
            IconBacking::Glyph(glyph) => OneOf2::A(wrap_icon_with_mirror(
                glyph.into_styled_str(env),
                auto_mirror,
                env,
            )),
            IconBacking::Svg { svg, viewbox } => {
                let svg_view = if let Some(icon_size) = env.get::<IconSize>() {
                    let width = icon_size.size().map(move |s| fit_viewbox(viewbox, s).0);
                    let height = icon_size.size().map(move |s| fit_viewbox(viewbox, s).1);
                    OneOf3::A(Frame::new(svg).width(width).height(height))
                } else if let Some((vw, vh)) = viewbox
                    && (vw > DEFAULT_ICON_SIZE || vh > DEFAULT_ICON_SIZE)
                {
                    let (w, h) = fit_viewbox(Some((vw, vh)), DEFAULT_ICON_SIZE);
                    OneOf3::B(Frame::new(svg).ideal_width(w).ideal_height(h))
                } else {
                    OneOf3::C(svg)
                };
                OneOf2::B(wrap_icon_with_mirror(svg_view, auto_mirror, env))
            }
        }
    }
}

#[cfg(not(feature = "svg"))]
impl View for Icon {
    fn body(self, env: &Environment) -> impl View {
        let auto_mirror = self.auto_mirror;
        match self.backing {
            IconBacking::Glyph(glyph) => {
                wrap_icon_with_mirror(glyph.into_styled_str(env), auto_mirror, env)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::boxed::Box;
    use alloc::vec::Vec;
    use core::any::TypeId;

    use waterui_core::backend::{Backend, ChildSlot, cast};
    #[cfg(feature = "erased-dispatch")]
    use waterui_core::backend::{DynBackend, ErasedPayload};
    use waterui_core::layout::LayoutDirection;
    use waterui_core::metadata::MetadataKey;
    #[cfg(feature = "svg")]
    use waterui_core::plugin::Plugin;
    #[cfg(feature = "erased-dispatch")]
    use waterui_core::view::hook::{ComposeErased, ErasedHooks};
    use waterui_core::view::hook::{HookList, HookableView};
    use waterui_core::{
        AnyView, Binding, Computed, Environment, Metadata, NativeView, Signal as _, View,
    };
    use waterui_layout::container::FixedContainer;
    use waterui_shape::style::Scale;
    #[cfg(feature = "svg")]
    use waterui_svg::Svg;

    #[cfg(feature = "svg")]
    use crate::IconSize;
    use crate::{Icon, IconGlyph};

    type StaticDispatch = Box<dyn FnOnce(&mut StaticOnlyBackend, &Environment)>;

    struct RecordedSlot {
        type_id: TypeId,
        dispatch: StaticDispatch,
    }

    impl ChildSlot for RecordedSlot {
        fn from_view<V: View>(view: V) -> Self {
            let mut view = Some(view);
            let type_id = (&mut view as &mut dyn core::any::Any)
                .downcast_mut::<Option<AnyView>>()
                .and_then(|slot| slot.as_ref().map(AnyView::type_id))
                .unwrap_or_else(TypeId::of::<V>);
            let view = view.expect("type probe leaves view intact");
            Self {
                type_id,
                dispatch: Box::new(move |backend, env| {
                    view.dispatch(backend, env, ());
                }),
            }
        }
    }

    struct StaticOnlyBackend {
        reached: usize,
        child_types: Vec<TypeId>,
        scales: Vec<(Computed<f32>, Computed<f32>)>,
    }

    impl StaticOnlyBackend {
        const fn new() -> Self {
            Self {
                reached: 0,
                child_types: Vec::new(),
                scales: Vec::new(),
            }
        }
    }

    impl Backend for StaticOnlyBackend {
        type Output = ();
        type Ctx = ();
        type Slot = RecordedSlot;

        fn native<T: NativeView + 'static>(&mut self, native: T, _env: &Environment, (): ()) {
            self.reached += 1;
            if let Ok(container) = cast::<T, FixedContainer<Vec<RecordedSlot>>>(native) {
                let (_, children) = container.into_inner();
                self.child_types
                    .extend(children.into_iter().map(|slot| slot.type_id));
            }
        }

        fn metadata<K: MetadataKey>(
            &mut self,
            metadata: Metadata<K, Self::Slot>,
            env: &Environment,
            (): (),
        ) {
            self.reached += 1;
            let Metadata { content, value } = metadata;
            if let Ok(scale) = cast::<K, Scale>(value) {
                self.scales.push((scale.x().clone(), scale.y().clone()));
            }
            (content.dispatch)(self, env);
        }

        #[cfg(not(feature = "erased-dispatch"))]
        fn erased(&mut self, _view: AnyView, _env: &Environment, (): ()) {
            panic!("Icon must dispatch statically without AnyView erasure");
        }

        #[cfg(feature = "erased-dispatch")]
        fn erased(&mut self, view: AnyView, env: &Environment, (): ()) {
            let _ = view.dispatch_dyn(self, env, Box::new(()));
        }

        fn scoped<H: HookList, V: View>(&mut self, _hooks: H, view: V, env: &Environment, (): ()) {
            view.dispatch(self, env, ());
        }

        fn hookable<T: HookableView>(&mut self, view: T, env: &Environment, (): ()) {
            self.native(view, env, ());
        }
    }

    #[cfg(feature = "erased-dispatch")]
    impl DynBackend for StaticOnlyBackend {
        fn native_dyn(
            &mut self,
            mut native: ErasedPayload<'_>,
            _env: &Environment,
            _cx: Box<dyn core::any::Any>,
        ) -> Box<dyn core::any::Any> {
            self.reached += 1;
            if let Some(container) = native.take::<FixedContainer<Vec<AnyView>>>() {
                let (_, children) = container.into_inner();
                self.child_types
                    .extend(children.iter().map(AnyView::type_id));
            }
            #[cfg(feature = "svg")]
            if native.take::<Svg>().is_some() {
                self.child_types.push(TypeId::of::<Svg>());
            }
            Box::new(())
        }

        fn metadata_dyn(
            &mut self,
            mut metadata: ErasedPayload<'_>,
            env: &Environment,
            _cx: Box<dyn core::any::Any>,
        ) -> Box<dyn core::any::Any> {
            self.reached += 1;
            if let Some(Metadata { content, value }) = metadata.take::<Metadata<Scale, AnyView>>() {
                self.scales.push((value.x().clone(), value.y().clone()));
                self.erased(content, env, ());
            }
            Box::new(())
        }

        fn erased_dyn(
            &mut self,
            view: AnyView,
            env: &Environment,
            _cx: Box<dyn core::any::Any>,
        ) -> Box<dyn core::any::Any> {
            self.erased(view, env, ());
            Box::new(())
        }

        fn scoped_dyn(
            &mut self,
            _hooks: ErasedHooks,
            view: AnyView,
            env: &Environment,
            _cx: Box<dyn core::any::Any>,
        ) -> Box<dyn core::any::Any> {
            self.erased(view, env, ());
            Box::new(())
        }

        fn hookable_dyn(
            &mut self,
            _view: ErasedPayload<'_>,
            _compose: ComposeErased,
            _env: &Environment,
            _cx: Box<dyn core::any::Any>,
        ) -> Box<dyn core::any::Any> {
            self.reached += 1;
            Box::new(())
        }
    }

    #[cfg(feature = "svg")]
    #[test]
    fn icon_dispatches_glyph_and_framed_svg_without_anyview() {
        let plain_env = Environment::new();
        let mut sized_env = Environment::new();
        IconSize::new(32.0).install(&mut sized_env);

        let glyph = Icon::from_glyph(IconGlyph::new('\u{e5c4}', "TestIcons"));
        let mut backend = StaticOnlyBackend::new();
        glyph.dispatch(&mut backend, &plain_env, ());
        assert!(backend.reached > 0);
        assert!(backend.scales.is_empty());

        let sized_svg = Icon::from_path("M0 0h24v24H0z", 24.0, 24.0);
        let mut backend = StaticOnlyBackend::new();
        sized_svg.dispatch(&mut backend, &sized_env, ());
        assert_eq!(backend.child_types, [TypeId::of::<Svg>()]);
        assert!(backend.scales.is_empty());

        let oversized_svg = Icon::from_path("M0 0h48v48H0z", 48.0, 48.0);
        let mut backend = StaticOnlyBackend::new();
        oversized_svg.dispatch(&mut backend, &plain_env, ());
        assert_eq!(backend.child_types, [TypeId::of::<Svg>()]);
        assert!(backend.scales.is_empty());
    }

    #[test]
    fn glyph_icon_mirrors_only_when_auto_mirror_and_rtl_agree() {
        let mut ltr_env = Environment::new();
        ltr_env.insert(LayoutDirection::LeftToRight);
        let mut rtl_env = Environment::new();
        rtl_env.insert(LayoutDirection::RightToLeft);

        let non_directional = Icon::from_glyph(IconGlyph::new('\u{e5c4}', "TestIcons"));
        let mut backend = StaticOnlyBackend::new();
        non_directional.dispatch(&mut backend, &rtl_env, ());
        assert!(
            backend.scales.is_empty(),
            "non-directional glyph should not emit Scale metadata"
        );

        let directional = const {
            Icon::from_glyph(IconGlyph::new('\u{e5c4}', "TestIcons").with_auto_mirror(true))
        };

        let mut ltr_backend = StaticOnlyBackend::new();
        directional.clone().dispatch(&mut ltr_backend, &ltr_env, ());
        assert_eq!(ltr_backend.scales.len(), 1);
        assert!((ltr_backend.scales[0].0.snapshot() - 1.0).abs() < f32::EPSILON);
        assert!((ltr_backend.scales[0].1.snapshot() - 1.0).abs() < f32::EPSILON);

        let mut rtl_backend = StaticOnlyBackend::new();
        directional.clone().dispatch(&mut rtl_backend, &rtl_env, ());
        assert_eq!(rtl_backend.scales.len(), 1);
        assert!((rtl_backend.scales[0].0.snapshot() - (-1.0)).abs() < f32::EPSILON);
        assert!((rtl_backend.scales[0].1.snapshot() - 1.0).abs() < f32::EPSILON);

        let mut disabled_backend = StaticOnlyBackend::new();
        directional
            .auto_mirror(false)
            .dispatch(&mut disabled_backend, &rtl_env, ());
        assert_eq!(disabled_backend.scales.len(), 1);
        assert!((disabled_backend.scales[0].0.snapshot() - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn glyph_icon_reacts_to_binding_auto_mirror_and_layout_direction() {
        let direction = Binding::container(LayoutDirection::LeftToRight);
        let mut env = Environment::new();
        env.insert(direction.clone());

        let mirror = Binding::bool(true);
        let icon =
            Icon::from_glyph(IconGlyph::new('\u{e5c4}', "TestIcons")).auto_mirror(mirror.clone());

        let mut backend = StaticOnlyBackend::new();
        icon.dispatch(&mut backend, &env, ());
        assert_eq!(backend.scales.len(), 1);
        let (scale_x, scale_y) = &backend.scales[0];
        assert!((scale_x.snapshot() - 1.0).abs() < f32::EPSILON);
        assert!((scale_y.snapshot() - 1.0).abs() < f32::EPSILON);

        direction.set(LayoutDirection::RightToLeft);
        assert!((scale_x.snapshot() - (-1.0)).abs() < f32::EPSILON);

        mirror.set(false);
        assert!((scale_x.snapshot() - 1.0).abs() < f32::EPSILON);

        mirror.set(true);
        assert!((scale_x.snapshot() - (-1.0)).abs() < f32::EPSILON);
    }

    #[cfg(feature = "svg")]
    #[test]
    fn svg_icon_mirrors_horizontally_in_rtl_and_tracks_reactive_override() {
        let direction = Binding::container(LayoutDirection::LeftToRight);
        let mut env = Environment::new();
        env.insert(direction.clone());
        IconSize::new(24.0).install(&mut env);

        let mirror = Binding::bool(true);
        let icon = Icon::from_path("M4 4L20 12L4 20Z", 24.0, 24.0).auto_mirror(mirror.clone());

        let mut backend = StaticOnlyBackend::new();
        icon.dispatch(&mut backend, &env, ());
        assert_eq!(backend.child_types, [TypeId::of::<Svg>()]);
        assert_eq!(backend.scales.len(), 1);
        let (scale_x, scale_y) = &backend.scales[0];
        assert!((scale_x.snapshot() - 1.0).abs() < f32::EPSILON);
        assert!((scale_y.snapshot() - 1.0).abs() < f32::EPSILON);

        direction.set(LayoutDirection::RightToLeft);
        assert!((scale_x.snapshot() - (-1.0)).abs() < f32::EPSILON);

        mirror.set(false);
        assert!((scale_x.snapshot() - 1.0).abs() < f32::EPSILON);
    }
}
