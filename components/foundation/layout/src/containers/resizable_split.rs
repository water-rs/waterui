//! User-resizable split containers with draggable dividers.
//!
//! [`ResizableSplit`] arranges two or more panes along a horizontal or
//! vertical axis with a draggable divider between each adjacent pair. Divider
//! positions are held in a two-way [`Binding`] as normalized fractions in
//! `0.0..=1.0`, so applications can read, persist, and restore layouts.
//!
//! Divider appearance ([`SplitDividerStyle::Thin`] or
//! [`SplitDividerStyle::Thick`]) is an attribute on [`ResizableSplit`] rather
//! than a separate container type.

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use nami::Binding;
use waterui_core::layout::StretchAxis;
use waterui_core::{AnyView, Environment, Native, NativeView, View};

/// The axis along which [`ResizableSplit`] arranges its panes.
#[expect(
    clippy::exhaustive_enums,
    reason = "2D layout splits have exactly two orthogonal axes"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SplitOrientation {
    /// Panes sit side by side, separated by vertical draggable dividers.
    #[default]
    Horizontal,
    /// Panes stack top to bottom, separated by horizontal draggable dividers.
    Vertical,
}

/// Visual presentation of the draggable dividers in a [`ResizableSplit`].
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SplitDividerStyle {
    /// A slim hairline divider (matching `NSSplitViewDividerStyle::Thin`).
    #[default]
    Thin,
    /// A wider divider with a prominent grip affordance (matching
    /// `NSSplitViewDividerStyle::Thick`).
    Thick,
}

/// One pane inside a [`ResizableSplit`], carrying its view and minimum extent
/// along the split axis in logical points.
#[derive(Debug)]
pub struct SplitPane<V> {
    content: V,
    min_size: f32,
}

impl<V: View> SplitPane<V> {
    /// Wraps `content` as a resizable split pane with a zero minimum size.
    #[must_use]
    pub const fn new(content: V) -> Self {
        Self {
            content,
            min_size: 0.0,
        }
    }

    /// Sets the minimum extent along the split axis, in logical points.
    ///
    /// Negative or non-finite values are clamped to `0.0`.
    #[must_use]
    pub const fn min_size(mut self, min_size: f32) -> Self {
        self.min_size = if min_size.is_finite() && min_size > 0.0 {
            min_size
        } else {
            0.0
        };
        self
    }

    /// Returns the pane's minimum extent along the split axis in logical points.
    #[must_use]
    pub const fn min_extent(&self) -> f32 {
        self.min_size
    }

    /// Consumes the pane and returns its content view and minimum extent.
    #[must_use]
    pub fn into_parts(self) -> (V, f32) {
        (self.content, self.min_size)
    }
}

/// Converts a view or [`SplitPane`] into a type-erased [`SplitPaneSlot`].
pub trait IntoSplitPane {
    /// Converts `self` into a [`SplitPaneSlot<AnyView>`].
    fn into_split_pane(self) -> SplitPaneSlot<AnyView>;
}

impl<V: View> IntoSplitPane for V {
    fn into_split_pane(self) -> SplitPaneSlot<AnyView> {
        SplitPaneSlot {
            content: AnyView::new(self),
            min_size: 0.0,
        }
    }
}

impl<V: View> IntoSplitPane for SplitPane<V> {
    fn into_split_pane(self) -> SplitPaneSlot<AnyView> {
        SplitPaneSlot {
            content: AnyView::new(self.content),
            min_size: self.min_size,
        }
    }
}

/// Converts a collection or tuple of two or more panes into pane slots.
pub trait SplitPanes {
    /// Converts `self` into the ordered list of [`SplitPaneSlot<AnyView>`].
    fn into_split_panes(self) -> Vec<SplitPaneSlot<AnyView>>;
}

impl SplitPanes for Vec<SplitPaneSlot<AnyView>> {
    fn into_split_panes(self) -> Vec<SplitPaneSlot<AnyView>> {
        self
    }
}

impl<V: View> SplitPanes for Vec<SplitPane<V>> {
    fn into_split_panes(self) -> Vec<SplitPaneSlot<AnyView>> {
        self.into_iter()
            .map(IntoSplitPane::into_split_pane)
            .collect()
    }
}

macro_rules! impl_split_panes_tuple {
    ($(($($name:ident : $idx:tt),+)),+ $(,)?) => {
        $(
            impl<$($name: IntoSplitPane),+> SplitPanes for ($($name,)+) {
                fn into_split_panes(self) -> Vec<SplitPaneSlot<AnyView>> {
                    vec![$(self.$idx.into_split_pane()),+]
                }
            }
        )+
    };
}

impl_split_panes_tuple!(
    (P0: 0, P1: 1),
    (P0: 0, P1: 1, P2: 2),
    (P0: 0, P1: 1, P2: 2, P3: 3),
    (P0: 0, P1: 1, P2: 2, P3: 3, P4: 4),
    (P0: 0, P1: 1, P2: 2, P3: 3, P4: 4, P5: 5),
    (P0: 0, P1: 1, P2: 2, P3: 3, P4: 4, P5: 5, P6: 6),
    (P0: 0, P1: 1, P2: 2, P3: 3, P4: 4, P5: 5, P6: 6, P7: 7),
);

/// A single pane slot stored inside [`ResizableSplitConfig`].
#[derive(Debug)]
pub struct SplitPaneSlot<S = AnyView> {
    /// The pane's child view slot.
    pub content: S,
    /// Minimum extent along the split axis in logical points.
    pub min_size: f32,
}

impl<S> SplitPaneSlot<S> {
    /// Maps the stored child slot type while preserving `min_size`.
    pub fn map_content<T>(self, f: impl FnOnce(S) -> T) -> SplitPaneSlot<T> {
        SplitPaneSlot {
            content: f(self.content),
            min_size: self.min_size,
        }
    }
}

/// Backend configuration for [`ResizableSplit`].
pub struct ResizableSplitConfig<S = AnyView> {
    orientation: SplitOrientation,
    divider_style: SplitDividerStyle,
    dividers: Binding<Vec<f32>>,
    panes: Vec<SplitPaneSlot<S>>,
}

impl<S> fmt::Debug for ResizableSplitConfig<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResizableSplitConfig")
            .field("orientation", &self.orientation)
            .field("divider_style", &self.divider_style)
            .field("pane_count", &self.panes.len())
            .finish_non_exhaustive()
    }
}

impl<S> ResizableSplitConfig<S> {
    /// Creates a configuration from its parts.
    #[must_use]
    pub const fn new(
        orientation: SplitOrientation,
        divider_style: SplitDividerStyle,
        dividers: Binding<Vec<f32>>,
        panes: Vec<SplitPaneSlot<S>>,
    ) -> Self {
        Self {
            orientation,
            divider_style,
            dividers,
            panes,
        }
    }

    /// Returns the split axis orientation.
    #[must_use]
    pub const fn orientation(&self) -> SplitOrientation {
        self.orientation
    }

    /// Returns the divider visual style.
    #[must_use]
    pub const fn divider_style(&self) -> SplitDividerStyle {
        self.divider_style
    }

    /// Returns the two-way divider positions binding.
    #[must_use]
    pub const fn dividers(&self) -> &Binding<Vec<f32>> {
        &self.dividers
    }

    /// Returns the configured panes.
    #[must_use]
    pub fn panes(&self) -> &[SplitPaneSlot<S>] {
        &self.panes
    }

    /// Consumes the configuration into `(orientation, divider_style, dividers, panes)`.
    #[must_use]
    pub fn into_parts(
        self,
    ) -> (
        SplitOrientation,
        SplitDividerStyle,
        Binding<Vec<f32>>,
        Vec<SplitPaneSlot<S>>,
    ) {
        (
            self.orientation,
            self.divider_style,
            self.dividers,
            self.panes,
        )
    }

    /// Maps every pane's view slot into `T`.
    pub fn map_slots<T>(self, mut f: impl FnMut(S) -> T) -> ResizableSplitConfig<T> {
        ResizableSplitConfig {
            orientation: self.orientation,
            divider_style: self.divider_style,
            dividers: self.dividers,
            panes: self
                .panes
                .into_iter()
                .map(|pane| pane.map_content(&mut f))
                .collect(),
        }
    }
}

impl<S: 'static> NativeView for ResizableSplitConfig<S> {
    fn stretch_axis(&self) -> StretchAxis {
        StretchAxis::Both
    }
}

impl<S: 'static> waterui_core::backend::MapSlots<S> for ResizableSplitConfig<S> {
    type With<T: 'static> = ResizableSplitConfig<T>;

    fn map_slots<T: 'static>(
        self,
        f: impl Fn(S) -> T + Clone + 'static,
    ) -> ResizableSplitConfig<T> {
        Self::map_slots(self, f)
    }
}

/// Computes normalized per-pane minimum fractions in `0.0..=1.0`.
///
/// When the sum of requested minimum sizes exceeds `available_extent`, the
/// minimums are scaled down proportionally so their sum equals `1.0`.
#[must_use]
pub fn normalized_min_fractions(min_sizes: &[f32], available_extent: f32) -> Vec<f32> {
    if min_sizes.is_empty() {
        return Vec::new();
    }
    if !available_extent.is_finite() || available_extent <= 0.0 {
        return vec![0.0; min_sizes.len()];
    }
    let mut fractions: Vec<f32> = min_sizes
        .iter()
        .map(|&min| {
            if min.is_finite() && min > 0.0 {
                (min / available_extent).clamp(0.0, 1.0)
            } else {
                0.0
            }
        })
        .collect();
    let total: f32 = fractions.iter().sum();
    if total > 1.0 {
        for fraction in &mut fractions {
            *fraction /= total;
        }
    }
    fractions
}

/// Resolves `dividers` into `min_sizes.len().saturating_sub(1)` monotonic
/// normalized divider positions in `0.0..=1.0`, honoring each pane's minimum
/// size within `available_extent`.
///
/// When `dividers` does not have `pane_count - 1` finite entries, equal pane
/// shares are used as the starting baseline before clamping to minimums.
#[must_use]
pub fn resolve_split_fractions(
    dividers: &[f32],
    min_sizes: &[f32],
    available_extent: f32,
) -> Vec<f32> {
    let pane_count = min_sizes.len();
    if pane_count <= 1 {
        return Vec::new();
    }
    let divider_count = pane_count - 1;
    let min_f = normalized_min_fractions(min_sizes, available_extent);

    let mut suffix_min = vec![0.0_f32; pane_count + 1];
    for i in (0..pane_count).rev() {
        suffix_min[i] = suffix_min[i + 1] + min_f[i];
    }

    let valid_input = dividers.len() == divider_count && dividers.iter().all(|v| v.is_finite());
    let mut resolved = Vec::with_capacity(divider_count);
    let mut prev = 0.0_f32;
    #[allow(clippy::cast_precision_loss)]
    let denom = pane_count as f32;
    for k in 0..divider_count {
        #[allow(clippy::cast_precision_loss)]
        let raw = if valid_input {
            dividers[k]
        } else {
            ((k + 1) as f32) / denom
        };
        let lower = (prev + min_f[k]).clamp(0.0, 1.0);
        let upper = (1.0 - suffix_min[k + 1]).clamp(lower, 1.0);
        let clamped = raw.clamp(lower, upper);
        resolved.push(clamped);
        prev = clamped;
    }
    resolved
}

/// Computes `(pane_extents, resolved_fractions)` in logical points for a split
/// container of `total_extent` with `divider_thickness` between each adjacent
/// pair of panes.
#[must_use]
pub fn resolve_pane_extents(
    dividers: &[f32],
    min_sizes: &[f32],
    total_extent: f32,
    divider_thickness: f32,
) -> (Vec<f32>, Vec<f32>) {
    let pane_count = min_sizes.len();
    if pane_count == 0 {
        return (Vec::new(), Vec::new());
    }
    if pane_count == 1 {
        return (vec![total_extent.max(0.0)], Vec::new());
    }
    let divider_count = pane_count - 1;
    #[allow(clippy::cast_precision_loss)]
    let total_dividers = (divider_count as f32) * divider_thickness.max(0.0);
    let available = (total_extent - total_dividers).max(0.0);
    let fractions = resolve_split_fractions(dividers, min_sizes, available);
    let mut extents = Vec::with_capacity(pane_count);
    let mut prev = 0.0_f32;
    for &frac in &fractions {
        extents.push(((frac - prev).max(0.0)) * available);
        prev = frac;
    }
    extents.push(((1.0 - prev).max(0.0)) * available);
    (extents, fractions)
}

/// Computes updated divider positions when dragging `divider_index` toward
/// `proposed_fraction`, clamped strictly between its two neighboring panes'
/// minimum bounds so non-adjacent dividers remain stationary.
#[must_use]
pub fn drag_split_divider(
    dividers: &[f32],
    min_sizes: &[f32],
    divider_index: usize,
    proposed_fraction: f32,
    available_extent: f32,
) -> Vec<f32> {
    let mut resolved = resolve_split_fractions(dividers, min_sizes, available_extent);
    if divider_index >= resolved.len() || !proposed_fraction.is_finite() {
        return resolved;
    }
    let min_f = normalized_min_fractions(min_sizes, available_extent);
    let left_edge = if divider_index == 0 {
        0.0
    } else {
        resolved[divider_index - 1]
    };
    let right_edge = if divider_index + 1 < resolved.len() {
        resolved[divider_index + 1]
    } else {
        1.0
    };
    let lower = (left_edge + min_f[divider_index]).min(right_edge);
    let upper = (right_edge - min_f[divider_index + 1]).max(lower);
    resolved[divider_index] = proposed_fraction.clamp(lower, upper);
    resolved
}

/// A container that divides space across two or more panes separated by
/// user-draggable dividers.
///
/// # Examples
///
/// ```rust,no_run
/// use waterui::prelude::*;
///
/// fn editor_workspace() -> impl View {
///     let split = binding(0.35_f32);
///     ResizableSplit::horizontal(
///         &split,
///         (
///             SplitPane::new(text("Sidebar")).min_size(160.0),
///             SplitPane::new(text("Editor")).min_size(240.0),
///         ),
///     )
///     .divider_style(SplitDividerStyle::Thin)
/// }
/// ```
pub struct ResizableSplit<P> {
    orientation: SplitOrientation,
    divider_style: SplitDividerStyle,
    dividers: Binding<Vec<f32>>,
    panes: P,
}

impl<P> fmt::Debug for ResizableSplit<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResizableSplit")
            .field("orientation", &self.orientation)
            .field("divider_style", &self.divider_style)
            .finish_non_exhaustive()
    }
}

impl<A, B> ResizableSplit<(A, B)>
where
    A: IntoSplitPane,
    B: IntoSplitPane,
{
    /// Creates a two-pane resizable split along `orientation` whose single
    /// divider position is bound to `fraction` in `0.0..=1.0`.
    #[must_use]
    pub fn new(orientation: SplitOrientation, fraction: &Binding<f32>, panes: (A, B)) -> Self {
        let dividers = Binding::mapping(
            fraction,
            |value| vec![value],
            |binding, values: Vec<f32>| {
                if let Some(&first) = values.first() {
                    binding.set(first);
                }
            },
        );
        Self {
            orientation,
            divider_style: SplitDividerStyle::default(),
            dividers,
            panes,
        }
    }

    /// Creates a two-pane horizontal resizable split (side-by-side panes with a
    /// vertical divider) bound to `fraction` in `0.0..=1.0`.
    #[must_use]
    pub fn horizontal(fraction: &Binding<f32>, panes: (A, B)) -> Self {
        Self::new(SplitOrientation::Horizontal, fraction, panes)
    }

    /// Creates a two-pane vertical resizable split (top-to-bottom panes with a
    /// horizontal divider) bound to `fraction` in `0.0..=1.0`.
    #[must_use]
    pub fn vertical(fraction: &Binding<f32>, panes: (A, B)) -> Self {
        Self::new(SplitOrientation::Vertical, fraction, panes)
    }
}

impl<P: SplitPanes> ResizableSplit<P> {
    /// Creates a resizable split over two or more panes whose `panes.len() - 1`
    /// divider positions are bound to `dividers` (each in `0.0..=1.0`).
    #[must_use]
    pub fn panes(orientation: SplitOrientation, dividers: &Binding<Vec<f32>>, panes: P) -> Self {
        Self {
            orientation,
            divider_style: SplitDividerStyle::default(),
            dividers: dividers.clone(),
            panes,
        }
    }

    /// Sets the visual style of the dividers (thin or thick).
    #[must_use]
    pub const fn divider_style(mut self, style: SplitDividerStyle) -> Self {
        self.divider_style = style;
        self
    }

    /// Converts this view into its backend configuration.
    #[must_use]
    pub fn into_config(self) -> ResizableSplitConfig<AnyView> {
        let panes = self.panes.into_split_panes();
        debug_assert!(
            panes.len() >= 2,
            "ResizableSplit requires at least two panes"
        );
        ResizableSplitConfig::new(self.orientation, self.divider_style, self.dividers, panes)
    }
}

impl<P: SplitPanes + 'static> View for ResizableSplit<P> {
    fn body(self, _env: &Environment) -> impl View {
        Native::new(self.into_config())
    }

    fn dispatch<B: waterui_core::backend::Backend>(
        self,
        backend: &mut B,
        env: &Environment,
        ctx: B::Ctx,
    ) -> B::Output {
        Native::new(self.into_config()).dispatch(backend, env, ctx)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use nami::Signal as _;
    use waterui_core::reactive::binding;

    use super::{
        ResizableSplit, SplitDividerStyle, SplitOrientation, SplitPane, drag_split_divider,
        resolve_pane_extents, resolve_split_fractions,
    };

    #[test]
    fn resolve_fractions_defaults_to_equal_shares_and_clamps_to_min_sizes() {
        let equal = resolve_split_fractions(&[], &[0.0, 0.0, 0.0], 300.0);
        assert_eq!(equal.len(), 2);
        assert!((equal[0] - (1.0 / 3.0)).abs() < 1e-5);
        assert!((equal[1] - (2.0 / 3.0)).abs() < 1e-5);

        let clamped = resolve_split_fractions(&[0.05], &[100.0, 100.0], 400.0);
        assert_eq!(clamped, vec![0.25]);

        let upper_clamped = resolve_split_fractions(&[0.95], &[100.0, 120.0], 400.0);
        assert!((upper_clamped[0] - 0.7).abs() < 1e-5);
    }

    #[test]
    fn resolve_pane_extents_subtracts_divider_thickness() {
        let (extents, fractions) =
            resolve_pane_extents(&[0.25, 0.75], &[50.0, 50.0, 50.0], 404.0, 2.0);
        assert_eq!(fractions, vec![0.25, 0.75]);
        assert_eq!(extents, vec![100.0, 200.0, 100.0]);
    }

    #[test]
    fn drag_divider_respects_adjacent_pane_minimums_and_keeps_other_dividers_fixed() {
        let moved = drag_split_divider(&[0.25, 0.75], &[80.0, 80.0, 80.0], 0, 0.9, 400.0);
        assert!((moved[0] - 0.55).abs() < 1e-5);
        assert!((moved[1] - 0.75).abs() < 1e-5);

        let moved_min = drag_split_divider(&[0.25, 0.75], &[80.0, 80.0, 80.0], 0, 0.0, 400.0);
        assert!((moved_min[0] - 0.2).abs() < 1e-5);
        assert!((moved_min[1] - 0.75).abs() < 1e-5);
    }

    #[test]
    fn two_pane_binding_projects_two_way() {
        let split = binding(0.4_f32);
        let config = ResizableSplit::horizontal(
            &split,
            (
                SplitPane::new(()).min_size(120.0),
                SplitPane::new(()).min_size(200.0),
            ),
        )
        .divider_style(SplitDividerStyle::Thick)
        .into_config();

        assert_eq!(config.orientation(), SplitOrientation::Horizontal);
        assert_eq!(config.divider_style(), SplitDividerStyle::Thick);
        assert_eq!(config.panes().len(), 2);
        assert_eq!(config.panes()[0].min_size, 120.0);
        assert_eq!(config.panes()[1].min_size, 200.0);
        assert_eq!(config.dividers().snapshot(), vec![0.4]);

        config.dividers().set(vec![0.6]);
        assert_eq!(split.snapshot(), 0.6);

        split.set(0.25);
        assert_eq!(config.dividers().snapshot(), vec![0.25]);
    }
}
