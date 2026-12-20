//! The entry a generated Hydrolysis preview binary calls.

use std::rc::Rc;
use std::str::FromStr as _;

use waterui_backend_core::offscreen::OffscreenMount as _;
use waterui_capture::view_renderer::RenderError;
use waterui_core::Environment;
use waterui_core::handler::ViewBuilder;
use waterui_layout::AutomaticLayoutDirection;
use waterui_layout::padding::EdgeInsets;
use waterui_locale::{Locale, layout_direction_computed, regional};
use waterui_preview_host::PreviewHostError;
use waterui_preview_protocol::run::PreviewRunConfig;

use crate::offscreen_session::HydrolysisSession;
use crate::platform::WindowSafeArea;
use crate::view_renderer::HydrolysisOffscreenRenderer;
use crate::{CaptureFailure, FontFamilyResolution, RuntimeStyle, Style};

/// The mounted offscreen session a Hydrolysis preview binary drives.
pub type PreviewSession = HydrolysisSession;

/// Why a Hydrolysis preview run failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PreviewError {
    /// The session could not mount the view.
    #[error(transparent)]
    Mount(#[from] RenderError),
    /// The preview host failed to settle, capture or write the run.
    #[error(transparent)]
    Host(#[from] PreviewHostError<CaptureFailure>),
    /// The preview's locale override was not a valid BCP 47 tag.
    #[error("invalid preview locale `{tag}`: {reason}")]
    InvalidLocale {
        /// Requested locale tag.
        tag: String,
        /// Reason the tag failed validation.
        reason: String,
    },
}

/// Mounts the tree `view` builds under `env` and runs `config` on it.
///
/// The session draws with the `RuntimeStyle` the application installed in
/// `env`, or with `style` when it installed none. A preview host is an
/// application, so an uninstalled named font family resolves as it does under
/// `water run`.
///
/// # Errors
/// [`PreviewError`] when the view cannot be mounted, or the run cannot settle,
/// capture or write its output.
pub fn run(
    env: Environment,
    style: impl Style,
    view: impl ViewBuilder,
    config: &PreviewRunConfig,
) -> Result<(), PreviewError> {
    run_session(env, style, view, config, |mut session, config| {
        waterui_preview_host::drive(&mut session, config.mode(), config.content_deadline())
    })
}

fn install_preview_overrides(
    env: &mut Environment,
    config: &PreviewRunConfig,
) -> Result<(), PreviewError> {
    if let Some(tag) = config.locale() {
        let locale = Locale::from_str(tag).map_err(|error| PreviewError::InvalidLocale {
            tag: tag.to_owned(),
            reason: error.to_string(),
        })?;
        regional::set_locale_tag(locale.canonical_tag()).map_err(|error| {
            PreviewError::InvalidLocale {
                tag: tag.to_owned(),
                reason: error.to_string(),
            }
        })?;
        let context = regional::current_settings().with_locale(&locale);
        if let Some(binding) = env.get::<nami::Binding<Locale>>() {
            binding.set(locale.clone());
        } else {
            env.insert(nami::binding::<Locale>(locale.clone()));
        }
        env.insert(locale);
        env.insert(context);
        env.insert(AutomaticLayoutDirection(layout_direction_computed(env)));
    }
    if let Some(insets) = config.safe_area() {
        let edge_insets = EdgeInsets::new(
            insets.top(),
            insets.leading(),
            insets.bottom(),
            insets.trailing(),
        );
        if let Some(existing) = env.get::<WindowSafeArea>() {
            existing.0.set(edge_insets);
        } else {
            env.insert(WindowSafeArea(nami::binding(edge_insets)));
        }
    }
    Ok(())
}

/// Mounts the tree `view` builds under `env` and hands the live
/// [`PreviewSession`] to `drive`.
///
/// # Errors
/// [`PreviewError`] when environment overrides fail validation, the view cannot
/// be mounted, or `drive` fails.
pub fn run_session(
    mut env: Environment,
    style: impl Style,
    view: impl ViewBuilder,
    config: &PreviewRunConfig,
    drive: impl FnOnce(
        PreviewSession,
        &PreviewRunConfig,
    ) -> Result<(), PreviewHostError<CaptureFailure>>,
) -> Result<(), PreviewError> {
    install_preview_overrides(&mut env, config)?;
    let style: Rc<dyn Style> = Rc::new(style);
    if env.get::<RuntimeStyle>().is_none() {
        env.insert(RuntimeStyle::from_rc(Rc::clone(&style)));
    }
    let renderer = HydrolysisOffscreenRenderer::new(style, FontFamilyResolution::Lenient);
    let session = renderer.mount(view, &env, waterui_preview_host::mount_request(config))?;
    Ok(drive(session, config)?)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use nami::Signal as _;
    use waterui_backend_core::offscreen::OffscreenSession as _;
    use waterui_core::layout::{
        LayoutDirection, LayoutError, PlacementInput, ProposalSize, Rect, Size, SubView,
        SubviewPlacement,
    };
    use waterui_core::{AnyView, Environment, View};
    use waterui_layout::{layout_direction, spacer};
    use waterui_locale::locale_binding;
    use waterui_preview_protocol::run::{
        DEFAULT_CONTENT_DEADLINE, PreviewEdgeInsets, PreviewRunConfig, PreviewRunMode,
    };

    use super::{PreviewError, run_session};
    use crate::testing::{TestStyle, install_theme};

    #[derive(Clone)]
    struct ProbeView {
        seen_locale: Rc<RefCell<Option<String>>>,
        seen_direction: Rc<RefCell<Option<LayoutDirection>>>,
        placed_bounds: Rc<RefCell<Option<Rect>>>,
    }

    impl View for ProbeView {
        fn body(self, env: &Environment) -> impl View {
            *self.seen_locale.borrow_mut() = Some(locale_binding(env).snapshot().canonical_tag());
            *self.seen_direction.borrow_mut() = Some(layout_direction(env).snapshot());
            let layout = ProbeLayout {
                placed_bounds: Rc::clone(&self.placed_bounds),
            };
            waterui_layout::container::FixedContainer::new(layout, vec![AnyView::new(spacer())])
        }
    }

    #[derive(Debug)]
    struct ProbeLayout {
        placed_bounds: Rc<RefCell<Option<Rect>>>,
    }

    impl waterui_core::layout::Layout for ProbeLayout {
        fn size_that_fits(&self, proposal: ProposalSize, _children: &[&dyn SubView]) -> Size {
            Size::new(
                proposal.width.unwrap_or(0.0),
                proposal.height.unwrap_or(0.0),
            )
        }

        fn resolve_extent(
            &self,
            input: PlacementInput,
            _children: &[&dyn SubView],
        ) -> Result<Rect, LayoutError> {
            Ok(input.bounds)
        }

        fn place(
            &self,
            bounds: Rect,
            _proposal: ProposalSize,
            _children: &[&dyn SubView],
        ) -> Vec<SubviewPlacement> {
            *self.placed_bounds.borrow_mut() = Some(bounds);
            vec![SubviewPlacement::new(
                bounds,
                ProposalSize::new(Some(bounds.width()), Some(bounds.height())),
            )]
        }
    }

    #[test]
    fn locale_and_safe_area_overrides_apply_in_preview_session() {
        let mut env = Environment::new();
        install_theme(&mut env);
        let seen_locale = Rc::new(RefCell::new(None));
        let seen_direction = Rc::new(RefCell::new(None));
        let placed_bounds = Rc::new(RefCell::new(None));

        let temp = tempfile::tempdir().expect("tempdir");
        let output = temp.path().join("preview.png");
        let config = PreviewRunConfig::new(
            200.0,
            100.0,
            PreviewRunMode::Image { output },
            DEFAULT_CONTENT_DEADLINE,
        )
        .with_locale("ar")
        .with_safe_area(PreviewEdgeInsets::new(10.0, 20.0, 30.0, 40.0));

        let view = ProbeView {
            seen_locale: Rc::clone(&seen_locale),
            seen_direction: Rc::clone(&seen_direction),
            placed_bounds: Rc::clone(&placed_bounds),
        };

        run_session(
            env,
            TestStyle::new(),
            move || view.clone(),
            &config,
            |mut session, _| {
                session.pump_at(std::time::Instant::now(), false);
                Ok(())
            },
        )
        .expect("preview session should succeed");

        assert_eq!(seen_locale.borrow().as_deref(), Some("ar"));
        assert_eq!(*seen_direction.borrow(), Some(LayoutDirection::RightToLeft));
        // Under RTL, leading (20) sits on the right edge and trailing (40) on the left edge,
        // so content rect spans width 140 (200 - 20 - 40) and height 60 (100 - 10 - 30).
        let rect = placed_bounds
            .borrow()
            .expect("root view should be laid out");
        assert!((rect.width() - 140.0).abs() < 0.5, "got rect {rect:?}");
        assert!((rect.height() - 60.0).abs() < 0.5, "got rect {rect:?}");
    }

    #[test]
    fn invalid_locale_fails_loudly_in_preview_session() {
        let mut env = Environment::new();
        install_theme(&mut env);
        let temp = tempfile::tempdir().expect("tempdir");
        let config = PreviewRunConfig::new(
            100.0,
            100.0,
            PreviewRunMode::Image {
                output: temp.path().join("out.png"),
            },
            DEFAULT_CONTENT_DEADLINE,
        )
        .with_locale("not a valid locale!");

        let err = run_session(env, TestStyle::new(), || (), &config, |_, _| Ok(()))
            .expect_err("invalid locale must fail");
        assert!(
            matches!(err, PreviewError::InvalidLocale { .. }),
            "unexpected error: {err}"
        );
    }
}
