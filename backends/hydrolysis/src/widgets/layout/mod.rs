pub mod badge;
pub mod card;
#[cfg(waterui_feature = "highlight")]
pub mod code;
pub mod container;
pub mod divider;
pub mod dynamic;
#[cfg(feature = "list")]
pub mod list;
#[cfg(feature = "list")]
mod list_motion;
#[cfg(feature = "list")]
pub mod list_row;
pub mod pager;
pub mod resizable_split;
pub mod scroll;
#[cfg(waterui_feature = "snackbar")]
pub mod snackbar;
pub mod spacer;
#[cfg(feature = "table")]
pub mod table;
pub mod tooltip;

#[cfg(any(feature = "list", feature = "table"))]
pub(super) enum AccessibilityHost<'a, E: crate::text::TextEngine> {
    Rendered(&'a mut crate::renderer::HydrolysisRenderer<E>),
    #[cfg(all(feature = "accessibility", hydrolysis_cherenkov))]
    Semantic(&'a mut crate::renderer::SemanticCore<E>),
}

#[cfg(any(feature = "list", feature = "table"))]
impl<E: crate::text::TextEngine> core::ops::Deref for AccessibilityHost<'_, E> {
    type Target = crate::renderer::SemanticCore<E>;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Rendered(renderer) => renderer,
            #[cfg(all(feature = "accessibility", hydrolysis_cherenkov))]
            Self::Semantic(core) => core,
        }
    }
}

#[cfg(any(feature = "list", feature = "table"))]
impl<E: crate::text::TextEngine> core::ops::DerefMut for AccessibilityHost<'_, E> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Rendered(renderer) => renderer,
            #[cfg(all(feature = "accessibility", hydrolysis_cherenkov))]
            Self::Semantic(core) => core,
        }
    }
}

#[cfg(any(feature = "list", feature = "table"))]
impl<E: crate::text::TextEngine> AccessibilityHost<'_, E> {
    #[cfg(any(feature = "accessibility", feature = "table"))]
    pub(super) const fn rendered_mut(
        &mut self,
    ) -> Option<&mut crate::renderer::HydrolysisRenderer<E>> {
        match self {
            Self::Rendered(renderer) => Some(renderer),
            #[cfg(all(feature = "accessibility", hydrolysis_cherenkov))]
            Self::Semantic(_) => None,
        }
    }
}
