#[cfg(feature = "harness")]
use core::cell::OnceCell;
#[cfg(feature = "harness")]
use std::path::Path;
#[cfg(feature = "harness")]
use std::rc::Rc;
use std::time::{Duration, Instant};

use accesskit::{
    Action as AccessibilityAction, ActionData as AccessibilityActionData,
    ActionRequest as AccessibilityActionRequest, TreeId as AccessibilityTreeId,
};
#[cfg(feature = "harness")]
use hydrolysis::draw::{BlendSpace, MaterialRegistry};
#[cfg(feature = "harness")]
use hydrolysis::theme::{
    AvatarLook, BadgeLook, ButtonLook, ButtonSpec, CardLook, CheckboxLook, CodeLook, DialogLook,
    DisclosureLook, DisclosureSpec, FloatingLook, GlassLook, IndicatorLook, LinearProgressLook,
    ListLook, ListRowLayoutMetrics, ListSpec, MenuLook, MenuPickerLook, MenuSpec,
    NavigationBarLook, NavigationSpec, PickerSpec, ProgressSpec, RadioGroupLook,
    ScrollIndicatorLook, SegmentedLook, SegmentedSpec, SheetLook, SliderLook, SliderSpec,
    SnackbarLook, StepperLook, StepperSpec, SwitchLook, TableLook, TabsLook, TabsSpec,
    TextFieldLook, TextFieldSpec, ToggleSpec, WheelPickerLook, WidgetTheme,
};
#[cfg(feature = "harness")]
use hydrolysis::{
    AccessibilityActivationPointError, FontFamilyResolution, HeadlessColorFormat, HeadlessRuntime,
    OffscreenPainter, PainterUnavailable, PreparedHeadlessState, SemanticRuntime, Style,
};
#[cfg(feature = "harness")]
use waterui::app::{App, AppMenuBar, WindowSink, Windows};
#[cfg(feature = "harness")]
use waterui::background::Glass;
#[cfg(feature = "harness")]
use waterui::widget::CardStyle;
#[cfg(feature = "harness")]
use waterui::window::{Window, WindowChannel, WindowState, WindowToolbar};
#[cfg(feature = "harness")]
use waterui::{Plugin, ViewExt as _};
#[cfg(feature = "harness")]
use waterui_backend_core::input::PointerKind;
use waterui_backend_core::input::{KeyCode, Modifiers};
use waterui_backend_core::offscreen::OffscreenSession;
use waterui_capture::ContentLedger;
#[cfg(feature = "harness")]
use waterui_core::handler::{AnyViewBuilder, ViewBuilder};
#[cfg(feature = "harness")]
use waterui_core::{AnyView, Environment, View};

#[cfg(feature = "harness")]
use crate::artifacts::CapturedSnapshot;
use crate::artifacts::TestArtifacts;
use crate::driver::{self, DriverPumpResult, VIRTUAL_FRAME};
#[cfg(feature = "harness")]
use crate::driver::{FrameTiming, ResourceSampler};
#[cfg(feature = "harness")]
use crate::perf::{PerfApp, PerfConfig, PerfReport};
use crate::query::Query;
use crate::selector::{ElementAnchor, ElementRef, ElementSet, Selector};
use crate::semantics::{NodeId, TreeSnapshot};
use crate::snapshot::{HdrSnapshot, Snapshot};
use crate::wait::{Expectation, ExpectationKind, WaitOptions, WaitResult};

#[cfg(feature = "harness")]
fn drain_local_work() -> usize {
    crate::executor::drain_parked_local_work()
}

#[cfg(not(feature = "harness"))]
const fn drain_local_work() -> usize {
    0
}

#[cfg(feature = "harness")]
fn wait_local_work(timeout: Duration) -> Option<bool> {
    crate::executor::wait_parked_local_work(timeout)
}

#[cfg(not(feature = "harness"))]
const fn wait_local_work(_timeout: Duration) -> Option<bool> {
    None
}

/// Type-erased `hydrolysis` [`Style`] held by [`UiBuilder`] so every test
/// signature stays a plain `UiBuilder` regardless of which theme it mounts.
#[cfg(feature = "harness")]
#[derive(Clone)]
struct ErasedStyle(Rc<dyn Style>);

#[cfg(feature = "harness")]
impl WidgetTheme for ErasedStyle {
    fn register_backdrop_shaders(&self, registry: &mut MaterialRegistry) {
        self.0.register_backdrop_shaders(registry);
    }

    fn blend_space(&self) -> BlendSpace {
        self.0.blend_space()
    }

    fn glass_background(&self, glass: &Glass, env: &Environment) -> Option<GlassLook> {
        self.0.glass_background(glass, env)
    }

    fn button(&self, spec: &ButtonSpec, env: &Environment) -> ButtonLook {
        self.0.button(spec, env)
    }

    fn switch(&self, spec: &ToggleSpec, env: &Environment) -> SwitchLook {
        self.0.switch(spec, env)
    }

    fn checkbox(&self, spec: &ToggleSpec, env: &Environment) -> CheckboxLook {
        self.0.checkbox(spec, env)
    }

    fn stepper(&self, spec: &StepperSpec, env: &Environment) -> StepperLook {
        self.0.stepper(spec, env)
    }

    fn text_field(&self, spec: &TextFieldSpec, env: &Environment) -> TextFieldLook {
        self.0.text_field(spec, env)
    }

    fn menu(&self, spec: &MenuSpec, env: &Environment) -> MenuLook {
        self.0.menu(spec, env)
    }

    fn menu_picker(&self, spec: &PickerSpec, env: &Environment) -> MenuPickerLook {
        self.0.menu_picker(spec, env)
    }

    fn radio_group(&self, spec: &PickerSpec, env: &Environment) -> RadioGroupLook {
        self.0.radio_group(spec, env)
    }

    fn segmented_picker(&self, spec: &SegmentedSpec, env: &Environment) -> SegmentedLook {
        self.0.segmented_picker(spec, env)
    }

    fn wheel_picker(&self, spec: &PickerSpec, env: &Environment) -> WheelPickerLook {
        self.0.wheel_picker(spec, env)
    }

    fn slider(&self, spec: &SliderSpec, env: &Environment) -> SliderLook {
        self.0.slider(spec, env)
    }

    fn linear_progress(&self, spec: &ProgressSpec, env: &Environment) -> LinearProgressLook {
        self.0.linear_progress(spec, env)
    }

    fn circular_progress(&self, spec: &ProgressSpec, env: &Environment) -> IndicatorLook {
        self.0.circular_progress(spec, env)
    }

    fn loading_indicator(&self, spec: &ProgressSpec, env: &Environment) -> IndicatorLook {
        self.0.loading_indicator(spec, env)
    }

    fn navigation_bar(&self, spec: &NavigationSpec, env: &Environment) -> NavigationBarLook {
        self.0.navigation_bar(spec, env)
    }

    fn tabs(&self, spec: &TabsSpec, env: &Environment) -> TabsLook {
        self.0.tabs(spec, env)
    }

    fn scroll_indicator(&self, env: &Environment) -> ScrollIndicatorLook {
        self.0.scroll_indicator(env)
    }

    fn badge(&self, env: &Environment) -> BadgeLook {
        self.0.badge(env)
    }

    fn list(&self, spec: &ListSpec, env: &Environment) -> ListLook {
        self.0.list(spec, env)
    }

    fn list_row_metrics(&self, env: &Environment) -> ListRowLayoutMetrics {
        self.0.list_row_metrics(env)
    }

    fn table(&self, env: &Environment) -> TableLook {
        self.0.table(env)
    }

    fn disclosure(&self, spec: &DisclosureSpec, env: &Environment) -> DisclosureLook {
        self.0.disclosure(spec, env)
    }

    fn card(&self, style: CardStyle, env: &Environment) -> CardLook {
        self.0.card(style, env)
    }

    fn snackbar(&self, env: &Environment) -> SnackbarLook {
        self.0.snackbar(env)
    }

    fn floating(&self, env: &Environment) -> FloatingLook {
        self.0.floating(env)
    }

    fn dialog(&self, env: &Environment) -> DialogLook {
        self.0.dialog(env)
    }

    fn sheet(&self, env: &Environment) -> SheetLook {
        self.0.sheet(env)
    }

    fn avatar(&self, env: &Environment) -> AvatarLook {
        self.0.avatar(env)
    }

    fn code(&self, env: &Environment) -> CodeLook {
        self.0.code(env)
    }
}

#[cfg(feature = "harness")]
impl Style for ErasedStyle {
    fn install_tokens(&self, env: &mut Environment) {
        self.0.install_tokens(env);
    }
}

/// Creates a semantic UI test builder.
///
/// The returned [`UiBuilder`] mounts views on `hydrolysis`'s semantic
/// runtime through [`UiBuilder::mount`] — no style package is involved, so a
/// test cannot read geometry, dispatch pointer gestures or capture snapshots.
/// [`UiBuilder::theme`] attaches a [`Style`] for rendered mounts.
#[cfg(feature = "harness")]
#[must_use]
pub fn ui() -> UiBuilder {
    UiBuilder::new()
}

/// Mounts a whole [`App`] on the rendered runtime and returns the offscreen
/// session, taking `style` the way `hydrolysis::run(app, env, style)` does.
///
/// The session mounts at the window's declared frame on the default builder
/// configuration — scale factor 1. When the
/// session needs its own viewport or scale factor, mount
/// through the styled builder instead:
/// `ui().theme(style).viewport(w, h).mount_app(app)`.
///
/// Only the app's first window is mounted: the headless runtime hosts a single
/// window, so the app's menu bar and any further windows are not mounted.
/// Popup windows the app opens at runtime (context menus, pickers) are still
/// merged into the accessibility tree by Hydrolysis.
///
/// # Panics
///
/// Panics if the app declares no window, or if the initial Hydrolysis
/// offscreen frame does not produce an accessibility tree.
#[cfg(feature = "harness")]
#[must_use]
#[track_caller]
pub fn mount_app<W: Windows, M: AppMenuBar>(
    app: impl FnOnce(Environment) -> App<W, M>,
    style: impl Style,
) -> OffscreenApp {
    ui().theme(style)
        .mount_first_window(app, Viewport::FromWindow)
}

/// Converts a window's declared frame extent — positive logical points —
/// into the pixel count the headless runtime takes.
#[cfg(feature = "harness")]
#[expect(
    clippy::cast_possible_truncation,
    reason = "a window frame is a small positive logical size; the clamp keeps the value inside u32 range"
)]
fn frame_points_as_u32(points: f32) -> u32 {
    u32::try_from(points.max(1.0).round() as i32).expect("clamped frame size is positive")
}

/// Runtime test host and configuration.
///
/// [`ui()`] starts without a style and mounts the GPU-free
/// [`SemanticRuntime`]. Calling [`UiBuilder::theme`] attaches a [`Style`]
/// (erased inside the builder so every test parameter stays a plain
/// `UiBuilder`): [`Self::mount`] then applies `Style::install_tokens` to the
/// mounted view's environment, while [`Self::mount_offscreen`],
/// [`Self::mount_app`], [`Self::perf`] and [`Self::perf_with`] run the
/// rendered [`HeadlessRuntime`]. Cloned builders share one lazily selected
/// offscreen painter (GPU device or CPU engine) across mounts, so mounting
/// multiple views from one configured builder avoids creating a new device
/// per view.
///
/// Framework tokens are installed by the runtimes themselves; the builder's
/// environment carries only what the test installs into it.
#[cfg(feature = "harness")]
#[derive(Clone)]
pub struct UiBuilder {
    env: Environment,
    width: u32,
    height: u32,
    style: Option<ErasedStyle>,
    perf_config: PerfConfig,
    scale_factor: f64,
    hdr: bool,
    pub(crate) painter: Rc<OnceCell<OffscreenPainter>>,
}

#[cfg(feature = "harness")]
impl core::fmt::Debug for UiBuilder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UiBuilder")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("has_theme", &self.style.is_some())
            .field("has_painter", &self.painter.get().is_some())
            .field("perf_config", &self.perf_config)
            .field("scale_factor", &self.scale_factor)
            .field("hdr", &self.hdr)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "harness")]
impl Default for UiBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "harness")]
impl UiBuilder {
    /// Creates a default semantic UI test builder (390x844 viewport).
    #[must_use]
    pub fn new() -> Self {
        Self {
            env: Environment::new(),
            width: 390,
            height: 844,
            style: None,
            perf_config: PerfConfig::default(),
            scale_factor: 1.0,
            hdr: false,
            painter: Rc::new(OnceCell::new()),
        }
    }

    fn shared_painter(&self) -> Result<OffscreenPainter, PainterUnavailable> {
        if let Some(painter) = self.painter.get() {
            return Ok(painter.clone());
        }
        let painter = OffscreenPainter::select()?;
        let _ = self.painter.set(painter.clone());
        Ok(painter)
    }

    /// Attaches a `hydrolysis` style to the builder.
    ///
    /// [`Self::mount`] stays on the semantic runtime — still semantic, but
    /// with the style's tokens installed into the mounted view's environment —
    /// and [`Self::mount_offscreen`], [`Self::mount_app`], [`Self::perf`] and
    /// [`Self::perf_with`] mount the rendered runtime constructed with `style`.
    #[must_use]
    pub fn theme(mut self, style: impl Style) -> Self {
        self.style = Some(ErasedStyle(Rc::new(style)));
        self
    }

    /// Mounts a no-arg view builder on the semantic runtime.
    ///
    /// When no style was attached via [`UiBuilder::theme`], the accessibility
    /// tree is a product of the view tree and the widgets' semantics using
    /// only framework default tokens. When a style is attached, its
    /// [`Style::install_tokens`] step runs over those framework defaults on the
    /// mounted view's environment, matching the rendered runtime's ordering so
    /// components whose bodies read style tokens see them in a semantic test.
    /// Geometry, pointer gestures and capture remain on
    /// [`UiBuilder::mount_offscreen`].
    ///
    /// # Panics
    ///
    /// Panics if the initial Hydrolysis semantic pass does not produce an
    /// accessibility tree.
    #[track_caller]
    pub fn mount<V, F>(mut self, view_fn: F) -> SemanticApp
    where
        V: View + 'static,
        F: Fn() -> V + 'static,
    {
        match self.style.take() {
            Some(style) => self.mount_semantic(
                AnyViewBuilder::new(move || {
                    // The style's tokens go on outside the runtime install, so a
                    // module reads the colours this session's style package
                    // resolves rather than only the framework defaults.
                    AnyView::new(
                        Self::with_session_runtime(view_fn()).install(StyleTokens(style.clone())),
                    )
                }),
                FontFamilyResolution::Strict,
            ),
            None => self.mount_semantic(
                AnyViewBuilder::new(move || Self::with_session_runtime(view_fn())),
                FontFamilyResolution::Lenient,
            ),
        }
    }

    /// Adds a value to the builder's environment, preserving earlier values
    /// and plugins.
    ///
    /// If a value of the same type was already added, it is replaced. The
    /// runtime still installs its framework tokens on top at mount time — and a
    /// styled builder's `mount` applies the style's tokens above them.
    #[must_use]
    pub fn with<T: 'static>(mut self, value: T) -> Self {
        self.env.insert(value);
        self
    }

    /// Installs a plugin into the builder's environment, preserving earlier
    /// values and plugins.
    ///
    /// The runtime still installs its framework tokens on top at mount time —
    /// and a styled builder's `mount` applies the style's tokens above them.
    #[must_use]
    pub fn install(mut self, plugin: impl Plugin) -> Self {
        self.env.install(plugin);
        self
    }

    /// Overrides the logical viewport size used by the mounted app.
    #[must_use]
    pub const fn viewport(mut self, width: u32, height: u32) -> Self {
        self.width = width;
        self.height = height;
        self
    }

    /// Configures repeated offscreen performance measurement defaults.
    #[must_use]
    pub const fn perf_config(mut self, config: PerfConfig) -> Self {
        self.perf_config = config;
        self
    }

    /// Renders captures at `scale_factor` physical pixels per logical pixel.
    ///
    /// Layout stays in logical units — a `200x100` viewport captured at `2.0`
    /// produces a `400x200` snapshot. Defaults to `1.0`. Applies only to the
    /// rendered mounts.
    ///
    /// # Panics
    ///
    /// Panics at render-mount time if `scale_factor` is not finite or not
    /// positive.
    #[must_use]
    pub const fn scale_factor(mut self, scale_factor: f64) -> Self {
        self.scale_factor = scale_factor;
        self
    }

    /// Configures whether rendered mounts capture extended linear Display P3
    /// HDR (`Rgba16Float`) frames instead of 8-bit SDR sRGB.
    ///
    /// Defaults to `false`. When enabled, [`OffscreenApp::snapshot_hdr`] and
    /// [`OffscreenApp::start_hdr_frame_recording`] return unclamped
    /// [`HdrSnapshot`] frames. Applies only to rendered mounts.
    #[must_use]
    pub const fn hdr(mut self, hdr: bool) -> Self {
        self.hdr = hdr;
        self
    }

    fn mount_env(&self) -> Environment {
        let mut env = self.env.clone();
        // An application's declared fonts are staged by the `water` CLI; a
        // test binary resolves the package under test's crate-local ones
        // itself, styled or not, as the application path loads them. A host
        // that staged them itself — a CLI-launched runtime binary, which
        // installs an empty `DeclaredFonts` — needs no cargo resolution here.
        crate::declared_fonts::install_declared_fonts(&mut env);
        env
    }

    /// `view` with the session's TypeScript runtime installed for its
    /// subtree, so a view that reaches a `tsx!` mount finds the runtime
    /// loaded from the bundle `WATERUI_TS_BUNDLE` names.
    ///
    /// The install is scoped to the mounted view, not to
    /// [`Self::mount_env`]: a module reads the host's theme out of the
    /// environment its runtime was created in, and the theme is installed by
    /// the Hydrolysis runtime and the builder's style, both of which sit
    /// above the builder environment.
    fn with_session_runtime(view: impl View + 'static) -> AnyView {
        #[cfg(feature = "ts")]
        let view = crate::ts::with_configured_runtime(view);
        AnyView::new(view)
    }

    /// Mounts `content` on the semantic runtime — the construction shared by
    /// both builders' `mount`, whose difference is only how the view builder
    /// is assembled. `family_resolution` is [`FontFamilyResolution::Lenient`]
    /// for a style-free mount and [`FontFamilyResolution::Strict`] for a
    /// styled one: the style package's families must be installed.
    #[track_caller]
    fn mount_semantic(
        self,
        content: AnyViewBuilder<AnyView>,
        family_resolution: FontFamilyResolution,
    ) -> SemanticApp {
        let ledger = ContentLedger::new();
        let env = self.mount_env().extending(ledger.clone());
        let runtime =
            SemanticRuntime::new(env, content, self.width, self.height, family_resolution);
        SemanticApp::new(runtime, (self.width, self.height), ledger)
    }
}

/// Applies a style's environment tokens to a mounted view's environment
/// scope.
///
/// [`SemanticRuntime`] installs the framework default tokens into an
/// environment layered on top of the one it is constructed with, so tokens
/// written into the builder environment beforehand would lose to the
/// defaults on every slot they carry. Scoping the install to the mounted
/// view reproduces the rendered runtime's ordering — framework defaults
/// first, then [`Style::install_tokens`] — on the environment the view tree
/// actually resolves.
#[cfg(feature = "harness")]
struct StyleTokens(ErasedStyle);

#[cfg(feature = "harness")]
impl Plugin for StyleTokens {
    fn install(self, env: &mut Environment) {
        self.0.install_tokens(env);
    }
}

/// Where the viewport of a mounted app's window comes from.
#[cfg(feature = "harness")]
#[derive(Debug, Clone, Copy)]
enum Viewport {
    /// The builder's configured viewport.
    Configured,
    /// The window's declared frame.
    FromWindow,
}

/// Mounts the first window an app declares and drops the rest.
#[cfg(feature = "harness")]
struct FirstWindow {
    builder: Option<UiBuilder>,
    env: Option<Environment>,
    prepared: Option<PreparedHeadlessState>,
    viewport: Viewport,
    mounted: Option<OffscreenApp>,
}

#[cfg(feature = "harness")]
impl WindowSink for FirstWindow {
    fn window<C: ViewBuilder, T: WindowToolbar>(&mut self, window: Window<C, T>) {
        if window.current_state() == WindowState::Closed {
            return;
        }
        let Some(mut builder) = self.builder.take() else {
            return;
        };
        if matches!(self.viewport, Viewport::FromWindow) {
            let size = *window.current_frame().size();
            builder = builder.viewport(
                frame_points_as_u32(size.width),
                frame_points_as_u32(size.height),
            );
        }
        let env = self
            .env
            .take()
            .expect("the first window takes the environment once");
        let prepared = self
            .prepared
            .take()
            .expect("the first window takes the prepared state once");
        self.mounted = Some(builder.mount_rendered_window(env, prepared, window));
    }

    fn channel<C: ViewBuilder, T: WindowToolbar>(&mut self, channel: WindowChannel<C, T>) {
        let mut queued = channel.drain().into_iter();
        if self.builder.is_some()
            && let Some(first) = queued.next()
        {
            self.window(first);
        }
    }
}

#[cfg(feature = "harness")]
impl UiBuilder {
    #[track_caller]
    fn require_style(&self, method: &str) {
        assert!(
            self.style.is_some(),
            "waterui-testing: `{method}` requires a style — call `.theme(style)` first"
        );
    }

    /// Mounts a no-arg view builder on the rendered runtime and returns the
    /// offscreen session, constructed with the builder's style.
    ///
    /// # Panics
    ///
    /// Panics if no style was configured via [`UiBuilder::theme`], if
    /// [`UiBuilder::scale_factor`] was configured with a non-finite or
    /// non-positive value, or if the initial Hydrolysis offscreen frame does
    /// not produce an accessibility tree.
    #[track_caller]
    pub fn mount_offscreen<V, F>(self, view_fn: F) -> OffscreenApp
    where
        V: View + 'static,
        F: Fn() -> V + 'static,
    {
        self.require_style("mount_offscreen");
        let env = self.mount_env();
        self.mount_rendered(
            env,
            AnyViewBuilder::new(move || Self::with_session_runtime(view_fn())),
        )
    }

    /// Mounts a whole [`App`] on the rendered runtime and returns the
    /// offscreen session, constructed with the builder's style.
    ///
    /// This is the application path: host services, `SystemColorScheme`,
    /// framework baseline tokens, the builder's style tokens, and the
    /// builder's own environment entries are assembled before invoking
    /// `app(env)`, matching `hydrolysis::run(app, env, style)`. The builder's
    /// [`Self::viewport`] and [`Self::scale_factor`] apply;
    /// [`mount_app`](crate::mount_app) is this method with the viewport sized
    /// from the window's declared frame.
    ///
    /// Only the app's first window is mounted: the headless runtime hosts a
    /// single window, so the app's menu bar and any further windows are not
    /// mounted. Popup windows the app opens at runtime (context menus,
    /// pickers) are still merged into the accessibility tree by Hydrolysis.
    ///
    /// # Panics
    ///
    /// Panics if no style was configured via [`UiBuilder::theme`], if the app
    /// declares no window, if [`UiBuilder::scale_factor`] was configured with a
    /// non-finite or non-positive value, or if the initial Hydrolysis offscreen
    /// frame does not produce an accessibility tree.
    #[must_use]
    #[track_caller]
    pub fn mount_app<W: Windows, M: AppMenuBar>(
        self,
        app: impl FnOnce(Environment) -> App<W, M>,
    ) -> OffscreenApp {
        self.require_style("mount_app");
        self.mount_first_window(app, Viewport::Configured)
    }

    /// Mounts `app`'s first window, see [`Self::mount_app`].
    #[track_caller]
    fn mount_first_window<W: Windows, M: AppMenuBar>(
        self,
        app: impl FnOnce(Environment) -> App<W, M>,
        viewport: Viewport,
    ) -> OffscreenApp {
        let style = self
            .style
            .clone()
            .expect("waterui-testing: `mount_app` requires a style — call `.theme(style)` first");
        let mut caller_env = self.env.clone();
        // As on `mount_env`, the package under test's crate-local declared
        // fonts resolve here unless the builder's environment already carries
        // a `DeclaredFonts`, as a CLI-launched runtime binary's does.
        crate::declared_fonts::install_declared_fonts(&mut caller_env);
        let (env, prepared) = HeadlessRuntime::prepare_app_env(&caller_env, &style);
        let (windows, mut parts) = app(env).into_parts().take_windows();
        let mut app_env = parts.take_env();
        crate::declared_fonts::install_declared_fonts(&mut app_env);
        let mut first = FirstWindow {
            builder: Some(self),
            env: Some(app_env),
            prepared: Some(prepared),
            viewport,
            mounted: None,
        };
        windows.for_each(&mut first);
        first
            .mounted
            .expect("mount_app mounts the app's first window, and the app declares none")
    }

    /// Mounts `content` on the rendered runtime — the mount a view-only
    /// `mount_offscreen` performs, wrapped in the runtime's synthetic
    /// default window.
    #[track_caller]
    fn mount_rendered(
        self,
        mut env: Environment,
        content: AnyViewBuilder<AnyView>,
    ) -> OffscreenApp {
        let painter = self
            .shared_painter()
            .unwrap_or_else(|error| no_painter(error));
        let Self {
            width,
            height,
            style,
            scale_factor,
            hdr,
            ..
        } = self;
        let style = style.expect(
            "waterui-testing: `mount_offscreen` requires a style — call `.theme(style)` first",
        );
        let ledger = ContentLedger::new();
        env.insert(ledger.clone());
        let color_format = if hdr {
            HeadlessColorFormat::HdrLinearDisplayP3
        } else {
            HeadlessColorFormat::SdrSrgb
        };
        let runtime = HeadlessRuntime::new_on_painter_with_format(
            painter,
            env,
            content,
            width,
            height,
            style,
            FontFamilyResolution::Strict,
            color_format,
        );
        Self::wrap_rendered(runtime, width, height, scale_factor, ledger)
    }

    /// Mounts the app's own [`Window`] — the mount the window runner
    /// performs — so the viewport writes [`Window::frame`] on the app's
    /// binding at mount and on every move/resize, and window events land on
    /// [`Window::state`]. Mounting only the window's content would leave the
    /// app's `frame` binding at its initial value, so every signal derived
    /// from it — a `max_width` computed from the frame, a `when()` keyed on
    /// width — would resolve against a size the mounted viewport never had.
    #[track_caller]
    fn mount_rendered_window<C: ViewBuilder, T: WindowToolbar>(
        self,
        mut env: Environment,
        prepared: PreparedHeadlessState,
        window: Window<C, T>,
    ) -> OffscreenApp {
        let painter = self
            .shared_painter()
            .unwrap_or_else(|error| no_painter(error));
        let Self {
            width,
            height,
            style,
            scale_factor,
            hdr,
            ..
        } = self;
        let style = style
            .expect("waterui-testing: `mount_app` requires a style — call `.theme(style)` first");
        let ledger = ContentLedger::new();
        env.insert(ledger.clone());
        let color_format = if hdr {
            HeadlessColorFormat::HdrLinearDisplayP3
        } else {
            HeadlessColorFormat::SdrSrgb
        };
        let runtime = HeadlessRuntime::new_with_prepared_window_on_painter_and_format(
            painter,
            env,
            prepared,
            window,
            width,
            height,
            style,
            FontFamilyResolution::Strict,
            color_format,
        );
        Self::wrap_rendered(runtime, width, height, scale_factor, ledger)
    }

    /// Wraps a rendered runtime in the offscreen session — the tail shared by
    /// `mount_rendered` and `mount_rendered_window`.
    #[track_caller]
    fn wrap_rendered(
        runtime: HeadlessRuntime,
        width: u32,
        height: u32,
        scale_factor: f64,
        ledger: ContentLedger,
    ) -> OffscreenApp {
        assert!(
            scale_factor.is_finite() && scale_factor > 0.0,
            "waterui-testing scale_factor must be finite and greater than zero, got {scale_factor}"
        );
        OffscreenApp {
            app: SemanticApp::new(
                runtime.with_scale_factor(scale_factor),
                (width, height),
                ledger,
            ),
        }
    }

    /// Measures steady-state offscreen frames for a view with the default
    /// `steady-redraw` scenario.
    ///
    /// # Panics
    ///
    /// Panics if no style was configured via [`UiBuilder::theme`].
    #[track_caller]
    pub fn perf<V, F>(self, view_fn: F) -> PerfReport
    where
        V: View + 'static,
        F: Fn() -> V + 'static,
    {
        self.require_style("perf");
        self.perf_with(view_fn, |perf| {
            perf.measure("steady-redraw", |run| {
                run.redraw();
            });
        })
    }

    /// Measures custom offscreen scenarios using a closure-driven automation
    /// API.
    ///
    /// # Panics
    ///
    /// Panics if no style was configured via [`UiBuilder::theme`].
    #[track_caller]
    pub fn perf_with<V, F, A>(self, view_fn: F, automation: A) -> PerfReport
    where
        V: View + 'static,
        F: Fn() -> V + 'static,
        A: FnOnce(&mut PerfApp),
    {
        self.require_style("perf_with");
        let config = self.perf_config;
        let mut app = PerfApp::new(self, view_fn, config);
        automation(&mut app);
        app.finish()
    }
}

/// Options controlling synthetic drag gestures.
#[cfg(feature = "harness")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DragOptions {
    /// Number of intermediate pointer-move samples (at least 1).
    steps: u16,
    /// Pump one virtual frame between samples so each move lands on its own
    /// frame: gesture recognizers then observe a real motion timeline
    /// (velocity, glide) instead of every sample arriving at once.
    frame_per_step: bool,
    /// The pointer kind the drag dispatches. `PointerKind::Touch` is what a
    /// real device's finger produces: the scroll claim, the touch slop and
    /// the fling all key on the pointer kind, which `PointerKind::Mouse`
    /// never reaches. The runtime reports no touch-scroll configuration
    /// until [`SemanticApp::set_touch_scroll_config`] supplies it — on a
    /// host without one a touch drag still dispatches but claims nothing.
    pointer: PointerKind,
}

#[cfg(feature = "harness")]
impl DragOptions {
    /// Number of intermediate pointer-move samples (at least 1).
    #[must_use]
    pub const fn steps(&self) -> u16 {
        self.steps
    }

    /// Pump one virtual frame between samples so each move lands on its own
    /// frame: gesture recognizers then observe a real motion timeline
    /// (velocity, glide) instead of every sample arriving at once.
    #[must_use]
    pub const fn frame_per_step(&self) -> bool {
        self.frame_per_step
    }

    /// The pointer kind the drag dispatches. `PointerKind::Touch` is what a
    /// real device's finger produces: the scroll claim, the touch slop and
    /// the fling all key on the pointer kind, which `PointerKind::Mouse`
    /// never reaches. The runtime reports no touch-scroll configuration
    /// until [`SemanticApp::set_touch_scroll_config`] supplies it — on a
    /// host without one a touch drag still dispatches but claims nothing.
    #[must_use]
    pub const fn pointer(&self) -> PointerKind {
        self.pointer
    }
}

#[cfg(feature = "harness")]
impl Default for DragOptions {
    fn default() -> Self {
        Self {
            steps: 6,
            frame_per_step: false,
            pointer: PointerKind::Mouse,
        }
    }
}

#[cfg(feature = "harness")]
impl DragOptions {
    /// Replaces the number of intermediate pointer-move samples.
    #[must_use]
    pub const fn with_steps(mut self, steps: u16) -> Self {
        self.steps = steps;
        self
    }

    /// Sets whether one virtual frame is pumped between samples.
    #[must_use]
    pub const fn with_frame_per_step(mut self, frame_per_step: bool) -> Self {
        self.frame_per_step = frame_per_step;
        self
    }

    /// Replaces the pointer kind the drag dispatches.
    #[must_use]
    pub const fn with_pointer(mut self, pointer: PointerKind) -> Self {
        self.pointer = pointer;
        self
    }
}

/// Offscreen GPU-backed app session with snapshot and performance hooks.
///
/// Wraps the [`SemanticApp`] mounted on [`HeadlessRuntime`]: the semantic
/// surface (queries, assertions, accessibility actions, waits, key and text
/// input) is shared with the style-free session, and this wrapper adds what
/// only a rendered runtime can answer — geometry queries, pointer gestures,
/// magnification, and framebuffer snapshots.
#[cfg(feature = "harness")]
#[derive(Debug)]
pub struct OffscreenApp {
    pub(crate) app: SemanticApp<HeadlessRuntime>,
}

#[cfg(feature = "harness")]
impl OffscreenApp {
    /// Returns the semantic app API shared with non-rendering tests.
    #[must_use]
    pub const fn semantic(&self) -> &SemanticApp<HeadlessRuntime> {
        &self.app
    }

    /// Returns the mutable semantic app API shared with non-rendering tests.
    #[must_use]
    pub const fn semantic_mut(&mut self) -> &mut SemanticApp<HeadlessRuntime> {
        &mut self.app
    }

    /// Advances the animation clock by exactly `duration`, pumping one frame
    /// per virtual display interval.
    pub fn pump_for(&mut self, duration: Duration) {
        self.app.pump_for(duration);
    }

    /// Starts recording rendered snapshots at a fixed `fps` across subsequent
    /// virtual-clock pumps, emitting the initial settled frame immediately at
    /// `Duration::ZERO`.
    ///
    /// # Panics
    ///
    /// Panics if `fps` is zero.
    #[track_caller]
    pub fn start_frame_recording(
        &mut self,
        fps: u32,
        sink: impl FnMut(Snapshot, Duration) + 'static,
    ) {
        self.app.start_frame_recording(fps, sink);
    }

    /// Starts recording unclamped extended linear Display P3 HDR snapshots at a
    /// fixed `fps` across subsequent virtual-clock pumps, emitting the initial
    /// settled frame immediately at `Duration::ZERO`.
    ///
    /// # Panics
    ///
    /// Panics if `fps` is zero or if this session was not mounted with
    /// [`UiBuilder::hdr`] enabled.
    #[track_caller]
    pub fn start_hdr_frame_recording(
        &mut self,
        fps: u32,
        sink: impl FnMut(HdrSnapshot, Duration) + 'static,
    ) {
        self.app.start_hdr_frame_recording(fps, sink);
    }

    /// Stops active fixed-FPS frame recording and drops the frame sink.
    pub fn finish_frame_recording(&mut self) {
        self.app.finish_frame_recording();
    }

    /// Pumps frames, running work `spawn_local` parked, until `ready`
    /// reports the app has what it needs or `timeout` elapses.
    ///
    /// [`Self::pump_for`] advances a virtual clock, which is right for
    /// animation but cannot let real I/O finish: a component that loads over
    /// the network progresses only when its fetch wakes it. This drives both:
    /// once the runtime is quiescent it blocks on the local executor's wake
    /// edge until the fetch re-queues its task, so an offscreen visual test
    /// can cover a component that has to fetch something first.
    ///
    /// Returns whether `ready` became true before the timeout.
    pub fn pump_until(&mut self, timeout: Duration, mut ready: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            self.app.pump_step(VIRTUAL_FRAME);

            if ready() {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            if self.app.runtime.is_settled() {
                let _ = self.app.wait_for_local_work(deadline - now);
            }
        }
    }

    /// Captures the latest RGBA snapshot from the offscreen renderer.
    ///
    /// A frame the GPU device was lost under is rendered again at the same
    /// frame instant once the runtime has recovered the device.
    ///
    /// # Panics
    ///
    /// Panics if a capture frame carries no snapshot and no device loss
    /// skipped it, or the device is lost past the runtime's recovery budget.
    #[track_caller]
    pub fn snapshot(&mut self) -> Snapshot {
        self.app.capture_frame()
    }

    /// Captures the latest RGBA snapshot from the offscreen renderer,
    /// expanding the image bounds when open popup windows extend beyond the
    /// main window.
    ///
    /// When no popup overflows the main window, the returned snapshot matches
    /// [`Self::snapshot`] exactly. Areas outside the main window and all open
    /// popups are transparent (`rgba(0, 0, 0, 0)`).
    ///
    /// # Panics
    ///
    /// Panics if a capture frame carries no snapshot and no device loss
    /// skipped it, or the device is lost past the runtime's recovery budget.
    #[track_caller]
    pub fn snapshot_with_popups(&mut self) -> Snapshot {
        let prev = self.app.runtime.expand_snapshot_for_popups();
        self.app.runtime.set_expand_snapshot_for_popups(true);
        let snapshot = self.app.capture_frame();
        self.app.runtime.set_expand_snapshot_for_popups(prev);
        snapshot
    }

    /// Captures the latest extended linear Display P3 HDR snapshot from the
    /// offscreen renderer.
    ///
    /// # Panics
    ///
    /// Panics if this session was not mounted with [`UiBuilder::hdr`] enabled,
    /// if a capture frame carries no snapshot and no device loss skipped it, or
    /// if the device is lost past the runtime's recovery budget.
    #[track_caller]
    pub fn snapshot_hdr(&mut self) -> HdrSnapshot {
        self.app.capture_hdr_frame()
    }

    /// Captures a snapshot and stores it in `WaterUI`'s canonical artifact layout.
    #[track_caller]
    pub fn capture_snapshot(
        &mut self,
        suite: impl AsRef<str>,
        case: impl AsRef<str>,
        stage: impl AsRef<str>,
    ) -> CapturedSnapshot {
        let artifacts = self.app.artifacts(suite);
        artifacts.capture_snapshot(case, stage, self.snapshot())
    }

    /// Queues a primary pointer-down without the semantic settle used by
    /// [`SemanticApp::pointer_down_at`]. The event is processed by the next
    /// pump (e.g. [`Self::snapshot`]), so visual stage tests can capture
    /// animation phases that begin at the event — the settle would otherwise
    /// pump frames for its full timeout and skip past short transients such
    /// as the Material ripple growth.
    pub fn queue_pointer_down(&mut self, x: f32, y: f32) {
        self.app.queue_pointer_down_at(x, y);
    }

    /// Queues a primary pointer-up without the semantic settle; see
    /// [`Self::queue_pointer_down`].
    pub fn queue_pointer_up(&mut self, x: f32, y: f32) {
        self.app.queue_pointer_up_at(x, y);
    }

    /// Queues a pointer move without the semantic settle; see
    /// [`Self::queue_pointer_down`]. Visual stage tests use this to park the
    /// pointer away from a widget so idle captures are free of hover state.
    pub fn queue_pointer_move(&mut self, x: f32, y: f32) {
        self.app
            .runtime
            .push_input_event(driver::pointer_move_event(PointerKind::Mouse, x, y));
    }
}

#[cfg(feature = "harness")]
impl core::ops::Deref for OffscreenApp {
    type Target = SemanticApp<HeadlessRuntime>;

    fn deref(&self) -> &Self::Target {
        &self.app
    }
}

#[cfg(feature = "harness")]
impl core::ops::DerefMut for OffscreenApp {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.app
    }
}

#[derive(Clone)]
enum CapturedFrame {
    Sdr(Snapshot),
    Hdr(HdrSnapshot),
}

impl CapturedFrame {
    fn into_sdr(self) -> Snapshot {
        match self {
            Self::Sdr(snapshot) => snapshot,
            Self::Hdr(hdr) => hdr.to_sdr_snapshot(),
        }
    }

    #[track_caller]
    fn into_hdr(self) -> HdrSnapshot {
        match self {
            Self::Hdr(hdr) => hdr,
            Self::Sdr(_) => {
                panic!("waterui-testing HDR capture requires mounting with `UiBuilder::hdr(true)`")
            }
        }
    }
}

enum FrameSink {
    Sdr(Box<dyn FnMut(Snapshot, Duration)>),
    Hdr(Box<dyn FnMut(HdrSnapshot, Duration)>),
}

pub struct FrameRecorder {
    fps: u32,
    origin: Instant,
    next_frame_index: u64,
    sink: FrameSink,
}

impl FrameRecorder {
    fn slot_nanos(fps: u32, frame_index: u64) -> u128 {
        (u128::from(frame_index) * 1_000_000_000) / u128::from(fps)
    }

    fn needs_capture(&self, at: Instant) -> bool {
        let elapsed_ns = at.saturating_duration_since(self.origin).as_nanos();
        elapsed_ns >= Self::slot_nanos(self.fps, self.next_frame_index)
    }

    fn record(&mut self, at: Instant, frame: CapturedFrame) {
        let fps = self.fps;
        let elapsed_ns = at.saturating_duration_since(self.origin).as_nanos();
        let mut last_index = self.next_frame_index;
        while Self::slot_nanos(fps, last_index + 1) <= elapsed_ns {
            last_index += 1;
        }
        let range = self.next_frame_index..last_index;
        match &mut self.sink {
            FrameSink::Sdr(sink) => {
                let snapshot = frame.into_sdr();
                for index in range {
                    let ts = Duration::from_nanos(
                        u64::try_from(Self::slot_nanos(fps, index))
                            .expect("recorded frame timestamp fits u64 nanoseconds"),
                    );
                    sink(snapshot.clone(), ts);
                }
                let ts = Duration::from_nanos(
                    u64::try_from(Self::slot_nanos(fps, last_index))
                        .expect("recorded frame timestamp fits u64 nanoseconds"),
                );
                sink(snapshot, ts);
            }
            FrameSink::Hdr(sink) => {
                let snapshot = frame.into_hdr();
                for index in range {
                    let ts = Duration::from_nanos(
                        u64::try_from(Self::slot_nanos(fps, index))
                            .expect("recorded frame timestamp fits u64 nanoseconds"),
                    );
                    sink(snapshot.clone(), ts);
                }
                let ts = Duration::from_nanos(
                    u64::try_from(Self::slot_nanos(fps, last_index))
                        .expect("recorded frame timestamp fits u64 nanoseconds"),
                );
                sink(snapshot, ts);
            }
        }
        self.next_frame_index = last_index + 1;
    }

    fn frame_interval(&self) -> Duration {
        Duration::from_nanos((1_000_000_000 / u64::from(self.fps)).max(1))
    }
}

/// Mounted semantic app session used in `#[waterui::test(...)]`.
///
/// `R` is the mounted runtime: [`SemanticRuntime`] for the style-free
/// pipeline `UiBuilder::mount` returns (the default parameter), or
/// [`HeadlessRuntime`] underneath [`OffscreenApp`]. The parameter is what
/// carries the split — a semantic query has no `bounds()` method because the
/// semantic session's element handles and pointer entry points exist only on
/// `SemanticApp<HeadlessRuntime>`.
pub struct SessionApp<R> {
    pub(crate) runtime: R,
    pub(crate) tree: TreeSnapshot,
    pub(crate) ui_focus: Option<NodeId>,
    pub(crate) revision: u64,
    pub(crate) viewport: (u32, u32),
    /// Virtual frame clock: starts at the first pump's wall time and advances
    /// by a fixed step per pump, decoupling animation sampling from host
    /// scheduling. Perf pumps overwrite it so interleaved clocks stay
    /// monotone.
    pub(crate) clock: Option<Instant>,
    #[cfg(feature = "harness")]
    pub(crate) resources: ResourceSampler,
    /// The content the mounted views owe: settling waits on it.
    pub(crate) ledger: ContentLedger,
    /// Optional fixed-FPS frame recorder attached by `start_frame_recording`.
    pub(crate) frame_recorder: Option<FrameRecorder>,
}

/// Mounted semantic app session used in `#[waterui::test(...)]` and preview tests.
#[cfg(feature = "harness")]
pub type SemanticApp<R = SemanticRuntime> = SessionApp<R>;
/// Mounted semantic app session used in preview tests.
#[cfg(not(feature = "harness"))]
pub type SemanticApp<R> = SessionApp<R>;

impl<R> core::fmt::Debug for SessionApp<R> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SemanticApp")
            .field("revision", &self.tree.revision())
            .field("nodes", &self.tree.nodes().len())
            .finish_non_exhaustive()
    }
}

/// Snapshot reads every session exposes, whatever its runtime.
impl<R> SessionApp<R> {
    /// Returns the latest accessibility tree snapshot.
    #[must_use]
    pub const fn tree(&self) -> &TreeSnapshot {
        &self.tree
    }

    /// Returns the latest UI focus target tracked by Hydrolysis.
    #[must_use]
    pub const fn ui_focus(&self) -> Option<NodeId> {
        self.ui_focus
    }

    /// Creates a canonical artifact helper rooted at the provided suite.
    #[must_use]
    #[expect(
        clippy::unused_self,
        reason = "keeps artifact helper creation ergonomic directly on mounted app handles"
    )]
    pub fn artifacts(&self, suite: impl AsRef<str>) -> TestArtifacts {
        TestArtifacts::new(suite.as_ref())
    }

    /// The viewport size this session was mounted with, in logical pixels.
    #[must_use]
    pub const fn viewport(&self) -> (u32, u32) {
        self.viewport
    }
}

#[allow(
    clippy::missing_panics_doc,
    reason = "assertion helpers intentionally panic with WaterUI-specific diagnostics"
)]
impl<R: OffscreenSession> SessionApp<R> {
    /// Wraps an already-mounted [`OffscreenSession`] in a [`SemanticApp`],
    /// pumping and settling it before returning.
    ///
    /// # Panics
    ///
    /// Panics if the initial pump does not produce a semantic tree.
    #[track_caller]
    pub fn from_session(runtime: R, viewport: (u32, u32)) -> Self {
        Self::new(runtime, viewport, ContentLedger::new())
    }

    /// Mounts `runtime` and settles to quiescence so async-mounted content
    /// (spawned setup tasks, chrome that appears once a controller reports
    /// ready) is part of the initial tree, mirroring `XCUITest`'s
    /// launch-waits-for-idle semantics.
    ///
    /// # Panics
    ///
    /// Panics if the initial pump does not produce a semantic tree.
    #[track_caller]
    pub(crate) fn new(runtime: R, viewport: (u32, u32), ledger: ContentLedger) -> Self {
        let mut app = Self {
            runtime,
            tree: TreeSnapshot::empty(),
            ui_focus: None,
            revision: 1,
            viewport,
            clock: None,
            #[cfg(feature = "harness")]
            resources: ResourceSampler::new(),
            ledger,
            frame_recorder: None,
        };
        let rebuilt = app.pump_once();
        assert!(
            rebuilt,
            "waterui-testing initial mount did not produce a semantic tree"
        );
        app.settle();
        app
    }

    /// Advances the virtual animation clock by `duration`, pumping one frame
    /// per virtual display interval.
    pub fn pump_for(&mut self, duration: Duration) {
        let step_cap = self.recording_step_cap();
        let mut remaining = duration;
        while !remaining.is_zero() {
            let step = step_cap.min(remaining);
            remaining -= step;
            self.pump_step(step);
        }
    }

    /// Starts recording rendered SDR snapshots at a fixed `fps` across
    /// subsequent virtual-clock pumps, emitting the initial settled frame
    /// immediately at `Duration::ZERO`.
    ///
    /// # Panics
    ///
    /// Panics if `fps` is zero.
    #[track_caller]
    pub fn start_frame_recording(
        &mut self,
        fps: u32,
        mut sink: impl FnMut(Snapshot, Duration) + 'static,
    ) {
        assert!(
            fps > 0,
            "waterui-testing frame recording fps must be greater than zero"
        );
        let origin = self.clock.unwrap_or_else(Instant::now);
        self.clock = Some(origin);
        let initial = self.capture_frame_at(origin);
        sink(initial, Duration::ZERO);
        self.frame_recorder = Some(FrameRecorder {
            fps,
            origin,
            next_frame_index: 1,
            sink: FrameSink::Sdr(Box::new(sink)),
        });
    }

    /// Starts recording extended linear Display P3 HDR snapshots at a fixed
    /// `fps` across subsequent virtual-clock pumps, emitting the initial
    /// settled frame immediately at `Duration::ZERO`.
    ///
    /// # Panics
    ///
    /// Panics if `fps` is zero or if the session does not capture HDR frames.
    #[track_caller]
    pub fn start_hdr_frame_recording(
        &mut self,
        fps: u32,
        mut sink: impl FnMut(HdrSnapshot, Duration) + 'static,
    ) {
        assert!(
            fps > 0,
            "waterui-testing frame recording fps must be greater than zero"
        );
        let origin = self.clock.unwrap_or_else(Instant::now);
        self.clock = Some(origin);
        let initial = self.capture_hdr_frame_at(origin);
        sink(initial, Duration::ZERO);
        self.frame_recorder = Some(FrameRecorder {
            fps,
            origin,
            next_frame_index: 1,
            sink: FrameSink::Hdr(Box::new(sink)),
        });
    }

    /// Stops active fixed-FPS frame recording and drops the frame sink.
    pub fn finish_frame_recording(&mut self) {
        self.frame_recorder = None;
    }

    /// Captures the latest RGBA snapshot from the mounted session.
    ///
    /// # Panics
    ///
    /// Panics if the session does not produce frames on capture pumps.
    #[track_caller]
    pub fn snapshot(&mut self) -> Snapshot {
        self.capture_frame()
    }

    /// Captures the latest extended linear Display P3 HDR snapshot from the
    /// mounted session.
    ///
    /// # Panics
    ///
    /// Panics if the session does not produce HDR frames on capture pumps.
    #[track_caller]
    pub fn snapshot_hdr(&mut self) -> HdrSnapshot {
        self.capture_hdr_frame()
    }

    /// Starts a chainable semantic query.
    pub fn query(&mut self) -> Query<'_, R> {
        Query::settled(self)
    }

    /// Convenience existence assertion.
    #[track_caller]
    pub fn assert_exists(&mut self, selector: &Selector) {
        let results = self.resolve_elements(selector);
        self.assert_exists_results(&results, selector);
    }

    #[track_caller]
    pub(crate) fn assert_exists_unsynced(&self, selector: &Selector) {
        let results = self.resolve_elements_unsynced(selector);
        self.assert_exists_results(&results, selector);
    }

    #[track_caller]
    fn assert_exists_results(&self, results: &ElementSet<R>, selector: &Selector) {
        if results.is_empty() {
            let nearest = self.tree.closest_candidates(selector, 3);
            panic!(
                "waterui-testing assertion failed: selector {} expected to exist but matched 0 nodes on revision {}; nearest: {nearest}",
                selector.describe(),
                self.tree.revision()
            );
        }
    }

    /// Convenience non-existence assertion.
    #[track_caller]
    pub fn assert_not_exists(&mut self, selector: &Selector) {
        let results = self.resolve_elements(selector);
        Self::assert_not_exists_results(&results, selector);
    }

    #[track_caller]
    pub(crate) fn assert_not_exists_unsynced(&self, selector: &Selector) {
        let results = self.resolve_elements_unsynced(selector);
        Self::assert_not_exists_results(&results, selector);
    }

    #[track_caller]
    fn assert_not_exists_results(results: &ElementSet<R>, selector: &Selector) {
        let count = results.len();
        assert!(
            (count == 0),
            "waterui-testing assertion failed: selector {} expected to be absent but matched {count} nodes; candidates: {}",
            selector.describe(),
            results.debug_summary(3)
        );
    }

    /// Asserts that the selector resolves to the current UI-focused element.
    #[track_caller]
    pub fn assert_ui_focus(&mut self, selector: &Selector) {
        let element = self.resolve_single(selector);
        self.assert_ui_focus_element(&element, selector);
    }

    #[track_caller]
    pub(crate) fn assert_ui_focus_unsynced(&self, selector: &Selector) {
        let element = self.resolve_single_unsynced(selector);
        self.assert_ui_focus_element(&element, selector);
    }

    #[track_caller]
    fn assert_ui_focus_element(&self, element: &ElementRef<R>, selector: &Selector) {
        if self.ui_focus == Some(element.id()) {
            return;
        }
        let actual = self.ui_focus.map_or_else(
            || String::from("none"),
            |id| {
                self.tree.node(id).map_or_else(
                    || format!("id={} (no longer in tree)", id.as_u64()),
                    |node| {
                        ElementAnchor::new(id, node.clone(), self.tree.revision()).debug_summary()
                    },
                )
            },
        );
        panic!(
            "waterui-testing assertion failed: selector {} resolved ({}) but UI focus is on {actual}",
            selector.describe(),
            element.debug_summary()
        );
    }

    /// Asserts that the selector resolves to exactly one node with the expected value.
    #[track_caller]
    pub fn assert_value_eq(&mut self, selector: &Selector, value: impl Into<String>) {
        let expected = value.into();
        let diag_selector = selector.clone().with_expected_value(expected.clone());
        let element = self.resolve_single(selector);
        let actual = element.node().value();
        if actual != Some(expected.as_str()) {
            let nearest = self.tree.closest_candidates(&diag_selector, 3);
            panic!(
                "waterui-testing assertion failed: selector {} value mismatch on {} (expected {expected:?}, got {actual:?}); nearest: {nearest}",
                diag_selector.describe(),
                element.debug_summary()
            );
        }
    }

    /// Resolves a node id to an [`ElementRef`] bound to the current tree, or
    /// `None` when the id is absent.
    ///
    /// External drivers hold node ids rather than query results; this is the
    /// entry point that turns one into a handle usable for scoped queries
    /// ([`Selector::within`], [`Selector::children_of`]) and element-relative
    /// pointer work.
    pub fn element(&mut self, id: NodeId) -> Option<ElementRef<R>> {
        self.sync_tree();
        let node = self.tree.node(id)?.clone();
        Some(ElementRef::new(id, node, self.tree.revision()))
    }

    /// Waits for expectations using XCTest-like semantics.
    #[track_caller]
    pub fn wait_for(&mut self, expectations: &[Expectation], options: WaitOptions) -> WaitResult {
        self.wait_for_with_stats(expectations, options).result
    }

    /// Waits for expectations using XCTest-like semantics, bounded in pumped
    /// frames rather than wall-clock time.
    ///
    /// Use this for readiness produced entirely inside the runtime — a
    /// gesture deadline, a mount, a rebuild — where the number of frames the
    /// cascade needs is fixed by the semantics under test, not by how fast
    /// the host runs each pump. A wall-clock bound makes that wait load
    /// dependent: under load the same fixed number of pumps costs more real
    /// time than the budget allowed, and the wait gives up on work still in
    /// flight. A frame bound counts the work itself, so host speed changes
    /// only how long the wait takes, never whether it completes
    /// (water-rs/waterui#2501).
    ///
    /// The wait ends early when the runtime settles with an expectation still
    /// unfulfilled: nothing remains in flight that could produce it, so more
    /// pumping can only delay the failure report. Readiness that arrives from
    /// outside the runtime — a decoder worker, a network fetch — is not
    /// visible to a frame bound while the runtime idles; those need
    /// [`Self::wait_for`]'s wall-clock deadline.
    ///
    /// [`WaitOptions::enforce_order`] does not apply; frame-bounded waits
    /// observe one cascade, not an ordered sequence.
    #[track_caller]
    pub fn wait_for_frames(
        &mut self,
        expectations: &[Expectation],
        frame_budget: usize,
    ) -> WaitResult {
        self.wait_for_frames_with_stats(expectations, frame_budget)
            .result
    }

    #[track_caller]
    pub(crate) fn wait_for_with_stats(
        &mut self,
        expectations: &[Expectation],
        options: WaitOptions,
    ) -> WaitStats {
        self.wait_bounded_with_stats(
            expectations,
            options.get_enforce_order(),
            WaitBound::WallClock(Instant::now() + options.timeout()),
        )
    }

    #[track_caller]
    pub(crate) fn wait_for_frames_with_stats(
        &mut self,
        expectations: &[Expectation],
        frame_budget: usize,
    ) -> WaitStats {
        self.wait_bounded_with_stats(expectations, false, WaitBound::Frames(frame_budget))
    }

    /// The shared [`Self::wait_for`] loop, bounded by either a wall-clock
    /// deadline or a count of frames the runtime may still pump.
    #[track_caller]
    fn wait_bounded_with_stats(
        &mut self,
        expectations: &[Expectation],
        enforce_order: bool,
        bound: WaitBound,
    ) -> WaitStats {
        const MIN_IDLE_BACKOFF: Duration = Duration::from_millis(1);
        const MAX_IDLE_BACKOFF: Duration = Duration::from_millis(16);

        assert!(
            !(expectations.is_empty()),
            "waterui-testing wait_for requires at least one expectation"
        );

        let started_at = Instant::now();
        let mut frames = 0usize;
        let has_inverted = expectations.iter().any(|e| e.inverted);
        let mut progress = WaitProgress::new(expectations);
        let mut bound = bound;
        let mut idle_backoff = Duration::ZERO;

        loop {
            if let Some(result) = self.poll_expectations(expectations, enforce_order, &mut progress)
            {
                return WaitStats {
                    result,
                    frames,
                    elapsed: started_at.elapsed(),
                };
            }

            let all_non_inverted = progress.all_non_inverted(expectations);
            if all_non_inverted && !has_inverted {
                return WaitStats {
                    result: WaitResult::Completed,
                    frames,
                    elapsed: started_at.elapsed(),
                };
            }

            let bound_spent = match &bound {
                WaitBound::WallClock(deadline) => Instant::now() >= *deadline,
                WaitBound::Frames(remaining) => *remaining == 0,
            };
            if bound_spent {
                return WaitStats {
                    result: wait_bound_outcome(all_non_inverted),
                    frames,
                    elapsed: started_at.elapsed(),
                };
            }

            let _ = self.pump_once();
            frames += 1;
            if let WaitBound::Frames(remaining) = &mut bound {
                *remaining = remaining.saturating_sub(1);
            }
            if !self.runtime.is_settled() {
                // Scheduled work remains (animations, patches, queued input):
                // keep pumping virtual frames without wall-clock sleeps.
                idle_backoff = Duration::ZERO;
                continue;
            }

            // Quiescent but unfulfilled: what happens next depends on which
            // bound the wait runs under.
            match bound {
                WaitBound::WallClock(deadline) => {
                    // The awaited change can only arrive from outside the
                    // runtime (a worker thread, wall-clock async), so yield
                    // real time with exponential backoff.
                    let next_backoff = if idle_backoff.is_zero() {
                        MIN_IDLE_BACKOFF
                    } else {
                        idle_backoff.saturating_mul(2).min(MAX_IDLE_BACKOFF)
                    };
                    idle_backoff = next_backoff;

                    let now = Instant::now();
                    if now >= deadline {
                        continue;
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    let sleep_for = next_backoff.min(remaining);
                    if !sleep_for.is_zero() {
                        std::thread::sleep(sleep_for);
                    }
                }
                WaitBound::Frames(_) => {
                    // A quiescent runtime has nothing in flight that could
                    // still produce a missing expectation, so the frames
                    // left buy nothing. Take one more pass through the
                    // evaluation above before reporting it, though: the pump
                    // that just settled may itself have landed the awaited
                    // change, and `all_non_inverted` predates that pump.
                    bound = WaitBound::Frames(0);
                }
            }
        }
    }

    /// Runs one evaluation pass over `expectations`, marking landed
    /// non-inverted expectations in `progress`, and returns the terminal
    /// result when an inverted expectation fulfilled or enforced order was
    /// violated.
    #[track_caller]
    fn poll_expectations(
        &mut self,
        expectations: &[Expectation],
        enforce_order: bool,
        progress: &mut WaitProgress,
    ) -> Option<WaitResult> {
        for (idx, expectation) in expectations.iter().enumerate() {
            let condition = self.evaluate_expectation(expectation);
            if expectation.inverted {
                if condition {
                    return Some(WaitResult::InvertedFulfillment);
                }
                continue;
            }

            if progress.fulfilled[idx] || !condition {
                continue;
            }

            if enforce_order {
                let rank = progress.order_ranks[idx]
                    .expect("non-inverted expectation must carry an order rank");
                if rank != progress.next_order_rank {
                    return Some(WaitResult::IncorrectOrder);
                }
                progress.next_order_rank += 1;
            }
            progress.fulfilled[idx] = true;
        }
        None
    }

    /// Convenience API mirroring `XCTest` `waitForExistence`.
    #[track_caller]
    pub fn wait_for_existence(&mut self, selector: &Selector, timeout: Duration) -> bool {
        self.wait_for(
            &[Expectation::exists(selector.clone())],
            WaitOptions::new(timeout),
        ) == WaitResult::Completed
    }

    /// Convenience API mirroring `XCTest` `waitForNonexistence`.
    #[track_caller]
    pub fn wait_for_nonexistence(&mut self, selector: &Selector, timeout: Duration) -> bool {
        self.wait_for(
            &[Expectation::not_exists(selector.clone())],
            WaitOptions::new(timeout),
        ) == WaitResult::Completed
    }

    /// Waits for one node's value to equal the expected value.
    #[track_caller]
    pub fn wait_for_value_eq(
        &mut self,
        selector: &Selector,
        value: impl Into<String>,
        timeout: Duration,
    ) -> bool {
        self.wait_for(
            &[Expectation::value_eq(selector.clone(), value)],
            WaitOptions::new(timeout),
        ) == WaitResult::Completed
    }

    /// Waits until the selector resolves to the current UI-focused element.
    #[track_caller]
    pub fn wait_for_ui_focus(&mut self, selector: &Selector, timeout: Duration) -> bool {
        self.wait_for(
            &[Expectation::ui_focus(selector.clone())],
            WaitOptions::new(timeout),
        ) == WaitResult::Completed
    }

    #[track_caller]
    fn evaluate_expectation(&mut self, expectation: &Expectation) -> bool {
        match &expectation.kind {
            ExpectationKind::Exists(selector) => !self.matching_ids(selector).is_empty(),
            ExpectationKind::NotExists(selector) => self.matching_ids(selector).is_empty(),
            ExpectationKind::ValueEquals { selector, value } => {
                let ids = self.matching_ids(selector);
                if ids.len() != 1 {
                    return false;
                }
                self.tree[ids[0]].value() == Some(value.as_str())
            }
            ExpectationKind::UiFocus(selector) => self.matches_ui_focus(selector),
        }
    }

    /// Brings the held tree up to date with any state change that has already
    /// been requested but not yet flushed.
    ///
    /// Every *input* path settles after dispatching, so a tap's consequences
    /// are in the tree by the time the call returns. A test that changes state
    /// directly — setting a `Binding` it owns — goes through no such path, and
    /// without this the next query would answer from the tree as it was before
    /// the change, reporting the old label and passing assertions that should
    /// fail. Reading the tree is therefore what pulls the update through.
    ///
    /// This waits on unapplied work only, never on work that continues by
    /// itself: an app with a running animation is never settled, so settling
    /// here would spend the full pump budget on every query.
    ///
    /// Reading the tree never advances time: every pump here is held at the
    /// current virtual instant. Animations and glides sample the same instant
    /// to the same values, so the update lands in the phase the clock already
    /// shows, and only [`OffscreenApp::pump_for`] and the other explicit
    /// pumping paths move the clock.
    fn sync_tree(&mut self) {
        /// Enough pumps for a change to cascade (a patch that schedules the
        /// next), far below anything a real update needs. Exceeding it means
        /// the app re-dirties itself every frame, which the settle path — with
        /// its own budget — is the right tool for.
        const MAX_SYNC_PUMPS: usize = 8;

        for _ in 0..MAX_SYNC_PUMPS {
            if !self.runtime.has_pending_semantic_update() {
                return;
            }
            self.pump_held();
        }
    }

    #[track_caller]
    fn matching_ids(&mut self, selector: &Selector) -> Vec<NodeId> {
        self.sync_tree();
        self.matching_ids_unsynced(selector)
    }

    #[track_caller]
    fn matching_ids_unsynced(&self, selector: &Selector) -> Vec<NodeId> {
        self.validate_selector_scope(selector);
        self.tree.matching(selector)
    }

    #[track_caller]
    fn elements_from_ids(&self, ids: Vec<NodeId>) -> ElementSet<R> {
        // Callers that synced first get handles with the post-sync revision.
        let revision = self.tree.revision();
        let elements = ids
            .into_iter()
            .map(|id| ElementRef::new(id, self.tree[id].clone(), revision))
            .collect();
        ElementSet::new(elements)
    }

    /// Resolves every element matching `selector` against the current tree.
    #[track_caller]
    pub fn resolve_elements(&mut self, selector: &Selector) -> ElementSet<R> {
        let ids = self.matching_ids(selector);
        self.elements_from_ids(ids)
    }

    #[track_caller]
    pub(crate) fn resolve_elements_unsynced(&self, selector: &Selector) -> ElementSet<R> {
        self.elements_from_ids(self.matching_ids_unsynced(selector))
    }

    #[track_caller]
    pub(crate) fn resolve_single(&mut self, selector: &Selector) -> ElementRef<R> {
        let results = self.resolve_elements(selector);
        self.expect_single_result(&results, selector)
    }

    #[track_caller]
    pub(crate) fn resolve_single_unsynced(&self, selector: &Selector) -> ElementRef<R> {
        let results = self.resolve_elements_unsynced(selector);
        self.expect_single_result(&results, selector)
    }

    #[track_caller]
    fn expect_single_result(&self, results: &ElementSet<R>, selector: &Selector) -> ElementRef<R> {
        match results.len() {
            1 => results[0].clone(),
            0 => {
                let nearest = self.tree.closest_candidates(selector, 3);
                panic!(
                    "waterui-testing selector {} resolved 0 nodes, expected exactly 1 on revision {}; nearest: {nearest}",
                    selector.describe(),
                    self.tree.revision()
                )
            }
            n => panic!(
                "waterui-testing selector {} resolved {n} nodes, expected exactly 1; candidates: {}",
                selector.describe(),
                results.debug_summary(3)
            ),
        }
    }

    /// Performs an accessibility action on a node, then settles the resulting
    /// updates.
    ///
    /// Returns whether the runtime handled the action. Unknown node ids and
    /// actions the node does not support report `false` — they never panic,
    /// which makes this the entry point for external drivers that must surface
    /// failures as data rather than aborting the session. [`Query`] and
    /// [`ElementRef`] use the same path through `perform_action_expect`, which
    /// keeps the panicking test semantics.
    pub fn perform_action(
        &mut self,
        node_id: NodeId,
        action: AccessibilityAction,
        data: Option<AccessibilityActionData>,
    ) -> bool {
        let handled = self.queue_action(node_id, action, data);
        self.settle();
        handled
    }

    /// Performs an accessibility action on a node without the semantic settle
    /// used by [`Self::perform_action`].
    ///
    /// The request is processed by the next pump, so a caller stepping the
    /// virtual clock frame by frame — [`OffscreenApp::pump_for`] followed by
    /// [`OffscreenApp::snapshot`] — observes the transient the action
    /// triggers. Returns whether the runtime handled the action, with the
    /// same failure semantics as [`Self::perform_action`].
    pub fn queue_action(
        &mut self,
        node_id: NodeId,
        action: AccessibilityAction,
        data: Option<AccessibilityActionData>,
    ) -> bool {
        let request = AccessibilityActionRequest {
            target_tree: AccessibilityTreeId::ROOT,
            target_node: node_id.as_accesskit(),
            action,
            data,
        };
        self.runtime.perform_accessibility_action(request)
    }

    /// Performs an accessibility scroll-down action on `node_id` and settles.
    pub fn scroll_down(&mut self, node_id: NodeId) -> bool {
        self.perform_action(node_id, AccessibilityAction::ScrollDown, None)
    }

    /// Queues an accessibility scroll-down action on `node_id` without settling.
    pub fn queue_scroll_down(&mut self, node_id: NodeId) -> bool {
        self.queue_action(node_id, AccessibilityAction::ScrollDown, None)
    }

    /// Performs an accessibility scroll-up action on `node_id` and settles.
    pub fn scroll_up(&mut self, node_id: NodeId) -> bool {
        self.perform_action(node_id, AccessibilityAction::ScrollUp, None)
    }

    /// Queues an accessibility scroll-up action on `node_id` without settling.
    pub fn queue_scroll_up(&mut self, node_id: NodeId) -> bool {
        self.queue_action(node_id, AccessibilityAction::ScrollUp, None)
    }

    /// Performs an accessibility scroll-left action on `node_id` and settles.
    pub fn scroll_left(&mut self, node_id: NodeId) -> bool {
        self.perform_action(node_id, AccessibilityAction::ScrollLeft, None)
    }

    /// Queues an accessibility scroll-left action on `node_id` without settling.
    pub fn queue_scroll_left(&mut self, node_id: NodeId) -> bool {
        self.queue_action(node_id, AccessibilityAction::ScrollLeft, None)
    }

    /// Performs an accessibility scroll-right action on `node_id` and settles.
    pub fn scroll_right(&mut self, node_id: NodeId) -> bool {
        self.perform_action(node_id, AccessibilityAction::ScrollRight, None)
    }

    /// Queues an accessibility scroll-right action on `node_id` without settling.
    pub fn queue_scroll_right(&mut self, node_id: NodeId) -> bool {
        self.queue_action(node_id, AccessibilityAction::ScrollRight, None)
    }

    /// Performs an accessibility scroll-into-view action on `node_id` and settles.
    pub fn scroll_into_view(&mut self, node_id: NodeId) -> bool {
        self.perform_action(node_id, AccessibilityAction::ScrollIntoView, None)
    }

    /// Queues an accessibility scroll-into-view action on `node_id` without settling.
    pub fn queue_scroll_into_view(&mut self, node_id: NodeId) -> bool {
        self.queue_action(node_id, AccessibilityAction::ScrollIntoView, None)
    }

    #[track_caller]
    pub(crate) fn perform_action_expect(
        &mut self,
        node_id: NodeId,
        action: AccessibilityAction,
        data: Option<AccessibilityActionData>,
    ) {
        self.sync_tree();
        if self
            .tree
            .node(node_id)
            .is_some_and(|node| !node.actions().contains(&action))
        {
            self.panic_unhandled_action(node_id, action);
        }
        if !self.perform_action(node_id, action, data) {
            self.panic_unhandled_action(node_id, action);
        }
    }

    #[track_caller]
    pub(crate) fn queue_action_expect(
        &mut self,
        node_id: NodeId,
        action: AccessibilityAction,
        data: Option<AccessibilityActionData>,
    ) {
        if self
            .tree
            .node(node_id)
            .is_some_and(|node| !node.actions().contains(&action))
        {
            self.panic_unhandled_action(node_id, action);
        }
        if !self.queue_action(node_id, action, data) {
            self.panic_unhandled_action(node_id, action);
        }
    }

    #[track_caller]
    fn panic_unhandled_action(&self, node_id: NodeId, action: AccessibilityAction) -> ! {
        panic!(
            "waterui-testing: accessibility action {action:?} on {} was not handled by the runtime — the target does not support this action",
            self.describe_node(node_id),
        );
    }

    fn describe_node(&self, node_id: NodeId) -> String {
        self.tree.node(node_id).map_or_else(
            || format!("node id={} (no longer in tree)", node_id.as_u64()),
            |node| ElementAnchor::new(node_id, node.clone(), self.tree.revision()).debug_summary(),
        )
    }

    /// Clears the latest Hydrolysis-managed UI focus target, then settles
    /// resulting updates.
    ///
    /// A no-op when nothing holds UI focus.
    pub fn clear_ui_focus(&mut self) {
        if self.queue_clear_ui_focus() {
            self.settle();
        }
    }

    /// Clears the latest Hydrolysis-managed UI focus target without the
    /// semantic settle used by [`Self::clear_ui_focus`]. Returns whether a
    /// focus target was released.
    pub fn queue_clear_ui_focus(&mut self) -> bool {
        self.runtime.clear_ui_focus()
    }

    /// Dispatches committed text through the Hydrolysis text input path.
    pub fn text_input(&mut self, text: impl Into<String>) {
        self.queue_text_input(text);
        self.settle();
    }

    /// Dispatches committed text through the Hydrolysis text input path
    /// without the semantic settle used by [`Self::text_input`].
    pub fn queue_text_input(&mut self, text: impl Into<String>) {
        self.runtime
            .push_input_event(driver::text_input_event(text.into()));
    }

    /// Dispatches a named keyboard key stroke — press, then release — such as
    /// `Backspace`, `Delete`, or `ArrowLeft`.
    pub fn press_named_key(&mut self, key: impl Into<String>) {
        self.press_named_key_with(key, Modifiers::default());
    }

    /// Dispatches a named keyboard key stroke — press, then release — with
    /// explicit modifiers held.
    pub fn press_named_key_with(&mut self, key: impl Into<String>, modifiers: Modifiers) {
        let key = KeyCode::Named(key.into());
        self.queue_key_press(key.clone(), modifiers);
        self.queue_key_release(key, modifiers);
        self.settle();
    }

    /// Dispatches a character keyboard key stroke — press, then release —
    /// without text-input synthesis.
    pub fn press_character_key(&mut self, key: impl Into<String>) {
        self.press_character_key_with(key, Modifiers::default());
    }

    /// Dispatches a character keyboard key stroke — press, then release —
    /// with explicit modifiers held.
    pub fn press_character_key_with(&mut self, key: impl Into<String>, modifiers: Modifiers) {
        let key = KeyCode::Character(key.into());
        self.queue_key_press(key.clone(), modifiers);
        self.queue_key_release(key, modifiers);
        self.settle();
    }

    /// Presses a keyboard key and leaves it held, settling after the key-down.
    /// Pair with [`Self::key_up`] to hold a key across calls.
    pub fn key_down(&mut self, key: KeyCode, modifiers: Modifiers) {
        self.queue_key_press(key, modifiers);
        self.settle();
    }

    /// Releases a keyboard key held by [`Self::key_down`], settling after the
    /// key-up.
    pub fn key_up(&mut self, key: KeyCode, modifiers: Modifiers) {
        self.queue_key_release(key, modifiers);
        self.settle();
    }

    /// Queues a keyboard key-down with explicit modifiers held, without the
    /// semantic settle used by [`Self::key_down`]. The event is processed by
    /// the next pump, so a key-triggered transient — a focus ring appearing
    /// on `Tab`, a sheet dismissing on `Escape` — stays observable to
    /// [`OffscreenApp::pump_for`] and [`OffscreenApp::snapshot`].
    pub fn queue_key_press(&mut self, key: KeyCode, modifiers: Modifiers) {
        self.runtime
            .push_input_event(driver::key_press_event(key, modifiers));
    }

    /// Queues a keyboard key-up matching [`Self::queue_key_press`], without a
    /// settle — the release half of the stroke [`Self::press_named_key_with`]
    /// and [`Self::key_up`] dispatch.
    pub fn queue_key_release(&mut self, key: KeyCode, modifiers: Modifiers) {
        self.runtime
            .push_input_event(driver::key_release_event(key, modifiers));
    }

    /// Pumps virtual frames until the runtime reports quiescence — no queued
    /// input, no spawned work awaiting a drain, and no renderer-scheduled
    /// semantic work. Finite work runs to its end however long it lasts: a
    /// physical spring settles on its own clock, and returning before it
    /// lands would hand the test an in-flight value.
    ///
    /// Quiescence alone is not the whole story: a view whose content arrives
    /// through a load — a `Photo` fetch or decode, a `Suspense` future — holds
    /// no queued runnable while the load is in flight, so the runtime cannot
    /// see it. While the session's [`ContentLedger`] reports content still
    /// owed, settling blocks on the local executor's wake edge — the load
    /// re-queues its task when it completes — and pumps what arrived, until
    /// the ledger is empty or the wall-clock cap elapses. This is what lets a
    /// `Photo` fetch or an `avatar` image that completes after real I/O reach
    /// the tree. A load that fails resolves its entry too; the failure shows
    /// in the tree, not as a settle error.
    ///
    /// Waiting holds the virtual clock still. The scene is quiescent at that
    /// point, so nothing it schedules needs a frame, and moving the clock
    /// while a test waits on the outside world would run gestures, timers and
    /// playback ahead of the assertions that follow: a long press held while
    /// an image decodes would activate, play, and finish inside one settle.
    /// Once a paced pump changes the tree, settling returns to advancing
    /// frames so whatever the change scheduled can run.
    ///
    /// Only owed content is waited for: a playback task or a stream that
    /// owes the ledger nothing does not hold settling, and a test that has to
    /// observe such a transient — motion that plays while a press is held —
    /// dispatches the press with [`Self::queue_pointer_down_at`] and waits on
    /// the tree instead of settling.
    ///
    /// Repeat-forever animations (an indeterminate progress spinner, a
    /// repeating morph) do not hold settling: a scene whose only remaining
    /// activity is one settles at once. Each pump advances the virtual clock
    /// one frame, so finite work costs pump work, never wall-clock sleeps.
    ///
    /// Public because a test that drives non-visual work — a handler that spawns
    /// onto the local executor, a coalesced push that lands on the next tick —
    /// has to be able to say "let queued work finish" without inventing an
    /// accessibility node to wait on.
    ///
    /// # Panics
    ///
    /// Panics when the runtime still reports finite work after a minute of
    /// virtual time: work the runtime counts as finite that never ends is a
    /// runtime defect, and returning would hand the test a scene still in
    /// motion. A test that samples a transition mid-flight steps it with
    /// [`OffscreenApp::pump_for`] instead of settling.
    pub fn settle(&mut self) {
        /// Guard against finite work that never ends, not a budget for work
        /// that does: a minute of virtual time outlasts any transition a UI
        /// schedules, and pumping it at one frame per pump costs a few
        /// seconds of wall clock on the path that is already a defect.
        const SETTLE_CAP: Duration = Duration::from_secs(60);
        /// Wall-clock budget for content still owed once the scene is
        /// quiescent. Long enough for a remote fetch on a slow link; bounded
        /// so a load that never completes cannot hang the caller forever.
        const SETTLE_WALL_CAP: Duration = Duration::from_secs(5);

        let mut remaining = SETTLE_CAP;
        let wall_deadline = Instant::now() + SETTLE_WALL_CAP;
        loop {
            let _ = self.pump_once();
            if !self.runtime.is_settled_except_perpetual() {
                remaining = remaining.saturating_sub(VIRTUAL_FRAME);
                assert!(
                    !remaining.is_zero(),
                    "settle: the runtime still reports finite work after {SETTLE_CAP:?} of \
                     virtual time; finite work that never ends is a runtime defect"
                );
                continue;
            }
            // Quiescent but a view may still owe content its load has not
            // delivered: block until the load re-queues its task, then run it
            // at the same virtual instant.
            loop {
                let now = Instant::now();
                if self.ledger.outstanding().is_empty() || now >= wall_deadline {
                    return;
                }
                let _ = self.wait_for_local_work(wall_deadline - now);
                if self.pump_held() || !self.runtime.is_settled_except_perpetual() {
                    break;
                }
            }
        }
    }

    /// Blocks until a task parked on an external wake re-queues on this
    /// thread's local executor — the parked test queue when
    /// [`crate::install_test_executor`] installed it, the runtime's own
    /// executor otherwise — returning whether one arrived within `timeout`.
    fn wait_for_local_work(&self, timeout: Duration) -> bool {
        wait_local_work(timeout).unwrap_or_else(|| self.runtime.wait_for_local_work(timeout))
    }

    /// Pumps one frame without advancing the virtual clock, returning whether
    /// the tree changed.
    fn pump_held(&mut self) -> bool {
        self.pump_step(Duration::ZERO)
    }

    /// Whether the runtime is quiescent: no queued input, no spawned work
    /// awaiting a drain, and no renderer-scheduled semantic work.
    ///
    /// A running animation counts as scheduled work — an app that never comes
    /// to rest never reports settled, which is what lets a caller stepping
    /// [`OffscreenApp::pump_for`] tell "still animating" apart from "idle".
    #[must_use]
    pub fn is_settled(&self) -> bool {
        self.runtime.is_settled()
    }

    /// Advances the virtual clock by `step` and returns the new frame instant.
    fn tick(&mut self, step: Duration) -> Instant {
        let next = self
            .clock
            .map_or_else(Instant::now, |current| current + step);
        self.clock = Some(next);
        next
    }

    fn recording_step_cap(&self) -> Duration {
        self.frame_recorder
            .as_ref()
            .map_or(VIRTUAL_FRAME, |recorder| {
                VIRTUAL_FRAME.min(recorder.frame_interval())
            })
    }

    fn pump_once(&mut self) -> bool {
        self.pump_step(self.recording_step_cap())
    }

    /// Advances the virtual clock by `step`, pumps one frame at the landed
    /// instant, and applies the produced tree update. Returns whether the
    /// frame rebuilt the tree.
    fn pump_step(&mut self, step: Duration) -> bool {
        let _ = drain_local_work();
        let at = self.tick(step);
        let should_capture = self
            .frame_recorder
            .as_ref()
            .is_some_and(|recorder| recorder.needs_capture(at));
        if !should_capture {
            let outcome = driver::pump(&mut self.runtime, at, false);
            let rebuilt = outcome.rebuilt;
            let _ = self.apply_pump_result(outcome);
            return rebuilt;
        }
        let (rebuilt, snapshot) = self.pump_capture_at(at);
        if let Some(recorder) = &mut self.frame_recorder {
            recorder.record(at, snapshot);
        }
        rebuilt
    }

    /// Advances the virtual clock one frame and captures it.
    ///
    /// A frame whose GPU device was lost under it carries no snapshot; the
    /// runtime recovers the device on its next pump, so the capture renders
    /// again at the same instant — a mid-animation capture lands on the
    /// phase it asked for — until one carries a snapshot. A device that keeps
    /// dying runs out the runtime's recovery budget, and the pump reporting
    /// that terminal failure panics in the driver, so the loop ends there.
    ///
    /// # Panics
    ///
    /// Panics when a capture frame carries no snapshot and no device loss
    /// skipped it.
    #[track_caller]
    pub(crate) fn capture_frame(&mut self) -> Snapshot {
        let _ = drain_local_work();
        let at = self.tick(self.recording_step_cap());
        let (_rebuilt, frame) = self.pump_capture_at(at);
        if let Some(recorder) = &mut self.frame_recorder
            && recorder.needs_capture(at)
        {
            recorder.record(at, frame.clone());
        }
        frame.into_sdr()
    }

    #[track_caller]
    pub(crate) fn capture_hdr_frame(&mut self) -> HdrSnapshot {
        let _ = drain_local_work();
        let at = self.tick(self.recording_step_cap());
        let (_rebuilt, frame) = self.pump_capture_at(at);
        if let Some(recorder) = &mut self.frame_recorder
            && recorder.needs_capture(at)
        {
            recorder.record(at, frame.clone());
        }
        frame.into_hdr()
    }

    #[track_caller]
    pub(crate) fn capture_frame_at(&mut self, at: Instant) -> Snapshot {
        let _ = drain_local_work();
        let (_rebuilt, frame) = self.pump_capture_at(at);
        frame.into_sdr()
    }

    #[track_caller]
    pub(crate) fn capture_hdr_frame_at(&mut self, at: Instant) -> HdrSnapshot {
        let _ = drain_local_work();
        let (_rebuilt, frame) = self.pump_capture_at(at);
        frame.into_hdr()
    }

    #[track_caller]
    fn pump_capture_at(&mut self, at: Instant) -> (bool, CapturedFrame) {
        let mut any_rebuilt = false;
        loop {
            let outcome = driver::pump(&mut self.runtime, at, true);
            any_rebuilt |= outcome.rebuilt;
            let device_lost = outcome.device_lost;
            if let Some(frame) = self.apply_pump_result(outcome) {
                return (any_rebuilt, frame);
            }
            assert!(
                device_lost,
                "waterui-testing driver did not produce a snapshot: the capture frame carried none, and no device loss skipped it"
            );
        }
    }

    #[track_caller]
    fn apply_pump_result(
        &mut self,
        outcome: DriverPumpResult<R::Profile>,
    ) -> Option<CapturedFrame> {
        self.ui_focus = outcome.ui_focus;
        if let Some(update) = outcome.tree_update {
            self.tree = self
                .tree
                .apply(self.revision, update, &outcome.content_types);
            self.revision = self
                .revision
                .checked_add(1)
                .expect("waterui-testing tree revision overflow");
        } else {
            assert!(
                !self.tree.nodes().is_empty(),
                "waterui-testing did not receive an accessibility tree update after mount"
            );
        }
        if let Some(hdr) = outcome.hdr_snapshot {
            Some(CapturedFrame::Hdr(hdr))
        } else {
            outcome.snapshot.map(CapturedFrame::Sdr)
        }
    }

    #[track_caller]
    fn matches_ui_focus(&mut self, selector: &Selector) -> bool {
        let ids = self.matching_ids(selector);
        ids.len() == 1 && self.ui_focus == Some(ids[0])
    }

    #[track_caller]
    pub(crate) fn assert_current_element(&mut self, element: &ElementRef<R>, context: &str) {
        self.sync_tree();
        self.assert_current_anchor(&element.anchor(), context);
    }

    #[track_caller]
    pub(crate) fn assert_current_anchor(&self, anchor: &ElementAnchor, context: &str) {
        assert!(
            self.tree.node(anchor.id()).is_some(),
            "waterui-testing element node no longer exists in tree during {context}: handle={} is not present in revision {}",
            anchor.debug_summary(),
            self.tree.revision()
        );
    }

    #[track_caller]
    fn validate_selector_scope(&self, selector: &Selector) {
        if let Some(scope) = selector.scope() {
            self.assert_current_anchor(scope.handle(), "scoped query");
        }
    }
}

/// Geometry and pointer surface, available only on the rendered runtime: the
/// semantic pipeline's accessibility tree is a product of the view tree and
/// widgets' semantics and carries no layout, so none of this exists on
/// `SemanticApp<SemanticRuntime>`.
#[cfg(feature = "harness")]
#[allow(
    clippy::missing_panics_doc,
    reason = "assertion helpers intentionally panic with WaterUI-specific diagnostics"
)]
impl SemanticApp<HeadlessRuntime> {
    /// Moves the pointer to viewport coordinates without pressing a button,
    /// then settles resulting updates.
    pub fn hover_at(&mut self, x: f32, y: f32) {
        self.queue_hover_at(x, y);
        self.settle();
    }

    /// Moves the pointer to viewport coordinates without the semantic settle
    /// used by [`Self::hover_at`]. The event is processed by the next pump,
    /// so a hover-triggered transient stays observable to
    /// [`OffscreenApp::pump_for`] and [`OffscreenApp::snapshot`].
    pub fn queue_hover_at(&mut self, x: f32, y: f32) {
        self.runtime
            .push_input_event(driver::pointer_move_event(PointerKind::Mouse, x, y));
    }

    /// Resolves the viewport point a pointer can activate on `node_id`'s
    /// interaction owner, at the normalized position inside the owner's
    /// region.
    ///
    /// The point is projected through the owner's clip chain and the window
    /// bounds, so a partly visible element's point lands inside its visible
    /// fragment — never in the clipped region where a press would hit
    /// whatever lies beneath the clip, or nothing at all.
    ///
    /// # Errors
    ///
    /// Returns [`AccessibilityActivationPointError`] when the node is absent
    /// from the runtime's accessibility state, carries no bounds, or the
    /// clip chain and the window leave no visible fragment — a fully
    /// clipped target has no point a pointer can reach.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "waterui-testing exposes f32 logical coordinates for pointer synthesis"
    )]
    pub fn activation_point(
        &self,
        node_id: NodeId,
        normalized_x: f32,
        normalized_y: f32,
    ) -> Result<(f32, f32), AccessibilityActivationPointError> {
        self.runtime
            .accessibility_activation_point(
                node_id.as_accesskit(),
                f64::from(normalized_x),
                f64::from(normalized_y),
            )
            .map(|point| (point.x as f32, point.y as f32))
    }

    /// Dispatches a pointer tap at viewport coordinates and settles resulting updates.
    pub fn tap_at(&mut self, x: f32, y: f32) {
        self.queue_tap_at(x, y);
        self.settle();
    }

    /// Dispatches a pointer tap at viewport coordinates without the semantic
    /// settle used by [`Self::tap_at`]. The press and release are processed by
    /// the next pump.
    pub fn queue_tap_at(&mut self, x: f32, y: f32) {
        self.runtime
            .push_input_event(driver::pointer_down_event(PointerKind::Mouse, x, y));
        self.runtime
            .push_input_event(driver::pointer_up_event(PointerKind::Mouse, x, y));
    }

    /// Dispatches a primary pointer press, holds it on the virtual clock for
    /// `duration`, releases it, and settles resulting updates.
    pub fn long_press_at(&mut self, x: f32, y: f32, duration: Duration) {
        self.dispatch_long_press(x, y, duration);
        self.settle();
    }

    /// Dispatches a primary pointer press held for `duration` and released
    /// without the final semantic settle used by [`Self::long_press_at`].
    pub fn queue_long_press_at(&mut self, x: f32, y: f32, duration: Duration) {
        self.dispatch_long_press(x, y, duration);
    }

    fn dispatch_long_press(&mut self, x: f32, y: f32, duration: Duration) {
        self.runtime
            .push_input_event(driver::pointer_down_event(PointerKind::Mouse, x, y));
        let _ = self.pump_once();
        self.pump_for(duration);
        self.runtime
            .push_input_event(driver::pointer_up_event(PointerKind::Mouse, x, y));
        let _ = self.pump_held();
    }

    /// Dispatches a primary pointer-down event at viewport coordinates.
    pub fn pointer_down_at(&mut self, x: f32, y: f32) {
        self.queue_pointer_down_at(x, y);
        self.settle();
    }

    /// Dispatches a primary pointer-down event at viewport coordinates
    /// without the settle used by [`Self::pointer_down_at`]. The event is
    /// processed by the next pump, so work the press starts — a long press's
    /// motion, a drag preview — stays observable to [`Self::wait_for`] rather
    /// than being waited out.
    pub fn queue_pointer_down_at(&mut self, x: f32, y: f32) {
        self.runtime
            .push_input_event(driver::pointer_down_event(PointerKind::Mouse, x, y));
    }

    /// Right-clicks at viewport coordinates, opening a context menu if there is
    /// one there.
    pub fn secondary_click_at(&mut self, x: f32, y: f32) {
        self.queue_secondary_click(x, y);
        self.settle();
    }

    /// Right-clicks at viewport coordinates without the semantic settle used
    /// by [`Self::secondary_click_at`]. The event is processed by the next
    /// pump, so a menu's opening transient stays observable to
    /// [`OffscreenApp::pump_for`] and [`OffscreenApp::snapshot`].
    pub fn queue_secondary_click(&mut self, x: f32, y: f32) {
        for event in driver::secondary_click_events(x, y) {
            self.runtime.push_input_event(event);
        }
    }

    /// Dispatches a primary pointer-up event at viewport coordinates.
    pub fn pointer_up_at(&mut self, x: f32, y: f32) {
        self.queue_pointer_up_at(x, y);
        self.settle();
    }

    /// Dispatches a primary pointer-up event at viewport coordinates without
    /// the settle used by [`Self::pointer_up_at`]; the release is processed
    /// by the next pump.
    pub fn queue_pointer_up_at(&mut self, x: f32, y: f32) {
        self.runtime
            .push_input_event(driver::pointer_up_event(PointerKind::Mouse, x, y));
    }

    pub(crate) fn drag_from_to(&mut self, from_x: f32, from_y: f32, to_x: f32, to_y: f32) {
        self.drag_from_to_with(from_x, from_y, to_x, to_y, DragOptions::default());
    }

    /// Dispatches a drag between viewport coordinates with explicit step and
    /// timing control, then settles resulting updates.
    pub fn drag_from_to_with(
        &mut self,
        from_x: f32,
        from_y: f32,
        to_x: f32,
        to_y: f32,
        options: DragOptions,
    ) {
        self.dispatch_drag(from_x, from_y, to_x, to_y, options);
        self.settle();
    }

    /// Dispatches a drag between viewport coordinates without the semantic
    /// settle used by [`Self::drag_from_to_with`]. The events — and the
    /// per-step pumps when [`DragOptions::frame_per_step`] is set — are
    /// processed immediately; only the final settle is skipped, so a
    /// release-triggered transient stays observable to
    /// [`OffscreenApp::pump_for`] and [`OffscreenApp::snapshot`].
    pub fn queue_drag_from_to_with(
        &mut self,
        from_x: f32,
        from_y: f32,
        to_x: f32,
        to_y: f32,
        options: DragOptions,
    ) {
        self.dispatch_drag(from_x, from_y, to_x, to_y, options);
    }

    fn dispatch_drag(
        &mut self,
        from_x: f32,
        from_y: f32,
        to_x: f32,
        to_y: f32,
        options: DragOptions,
    ) {
        let steps = options.steps.max(1);
        self.runtime
            .push_input_event(driver::pointer_down_event(options.pointer, from_x, from_y));
        for step in 1..=steps {
            let t = f32::from(step) / f32::from(steps);
            let x = (to_x - from_x).mul_add(t, from_x);
            let y = (to_y - from_y).mul_add(t, from_y);
            self.runtime
                .push_input_event(driver::pointer_move_event(options.pointer, x, y));
            if options.frame_per_step {
                let _ = self.pump_step(VIRTUAL_FRAME);
            }
        }
        self.runtime
            .push_input_event(driver::pointer_up_event(options.pointer, to_x, to_y));
    }

    /// Supplies the touch-gesture parameters a real platform's window
    /// reports (Android's `ViewConfiguration` values through
    /// `PlatformWindow::touch_scroll_config`), enabling
    /// `PointerKind::Touch` drags to claim scroll views the way they do on
    /// device.
    pub fn set_touch_scroll_config(&mut self, config: hydrolysis::TouchScrollConfig) {
        self.runtime.set_touch_scroll_config(config);
    }

    /// Dispatches a wheel/trackpad scroll at viewport coordinates and settles
    /// resulting updates.
    pub fn scroll_at(&mut self, x: f32, y: f32, dx: f32, dy: f32, is_line_delta: bool) {
        self.queue_scroll_at(x, y, dx, dy, is_line_delta);
        self.settle();
    }

    /// Dispatches a wheel/trackpad scroll at viewport coordinates without the
    /// semantic settle used by [`Self::scroll_at`]. The event is processed by
    /// the next pump, so a scroll's glide transient stays observable to
    /// [`OffscreenApp::pump_for`] and [`OffscreenApp::snapshot`].
    pub fn queue_scroll_at(&mut self, x: f32, y: f32, dx: f32, dy: f32, is_line_delta: bool) {
        self.runtime
            .push_input_event(driver::scroll_event(x, y, dx, dy, is_line_delta));
    }

    /// Dispatches a magnification (pinch) gesture centered at viewport
    /// coordinates and settles resulting updates.
    pub fn magnify_at(&mut self, x: f32, y: f32, factor: f32) {
        self.queue_magnify_at(x, y, factor);
        self.settle();
    }

    /// Dispatches a magnification (pinch) gesture without the semantic settle
    /// used by [`Self::magnify_at`]. The events are processed by the next
    /// pump, so a zoom transient stays observable to
    /// [`OffscreenApp::pump_for`] and [`OffscreenApp::snapshot`].
    pub fn queue_magnify_at(&mut self, x: f32, y: f32, factor: f32) {
        for event in driver::magnification_events(x, y, factor) {
            self.runtime.push_input_event(event);
        }
    }

    /// Hovers an OS file drag carrying `paths` over the point, then settles
    /// resulting updates.
    ///
    /// This is the input path a real file drag takes: the platform reports
    /// the pointer position outside the event stream — winit suppresses
    /// cursor events while an external drag owns the pointer — and emits one
    /// `HoveredFile` per path. A drop destination accepting `Files` enters
    /// its hover state on the next pump.
    pub fn hover_files_at(
        &mut self,
        x: f32,
        y: f32,
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
    ) {
        self.queue_hover_files_at(x, y, paths);
        self.settle();
    }

    /// Queues the hover half of an OS file drag without the semantic settle
    /// used by [`Self::hover_files_at`]: the host's pointer answer moves to
    /// `x`,`y` and one [`InputEvent::FileHovered`](hydrolysis::InputEvent)
    /// goes out per path. Follow with [`Self::queue_drop_files_at`] to drop
    /// or [`Self::queue_cancel_files_hover`] to end the drag without one.
    pub fn queue_hover_files_at(
        &mut self,
        x: f32,
        y: f32,
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
    ) {
        self.runtime.set_pointer_position(Some((x, y)));
        for path in paths {
            self.runtime
                .push_input_event(driver::file_hovered_event(path.as_ref().to_path_buf()));
        }
    }

    /// Drops an OS file drag carrying `paths` at the point — hover, then
    /// drop — and settles resulting updates.
    ///
    /// The destination receives one `Files` payload holding every path;
    /// winit reports the drag one event per file, so one `FileHovered` per
    /// path goes out first, then one `FileDropped` per path.
    pub fn drop_files_at(
        &mut self,
        x: f32,
        y: f32,
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
    ) {
        self.queue_drop_files_at(x, y, paths);
        self.settle();
    }

    /// Queues a whole OS file drop without the semantic settle used by
    /// [`Self::drop_files_at`]. Delivery lands a drain later than the drop
    /// events — the runner waits out winit's missing drop-end marker before
    /// handing the payload to the destination — so it arrives on a
    /// subsequent pump, inside the next settle or
    /// [`OffscreenApp::pump_for`].
    pub fn queue_drop_files_at(
        &mut self,
        x: f32,
        y: f32,
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
    ) {
        let paths = paths
            .into_iter()
            .map(|path| path.as_ref().to_path_buf())
            .collect::<Vec<_>>();
        self.queue_hover_files_at(x, y, &paths);
        for path in paths {
            self.runtime
                .push_input_event(driver::file_dropped_event(path));
        }
    }

    /// Ends a hovering OS file drag without a drop — winit
    /// `HoveredFileCancelled` — then settles resulting updates.
    pub fn cancel_files_hover(&mut self) {
        self.queue_cancel_files_hover();
        self.settle();
    }

    /// Queues a file-drag cancellation without the semantic settle used by
    /// [`Self::cancel_files_hover`]. The event is processed by the next
    /// pump, so the destination's exit transient stays observable to
    /// [`OffscreenApp::pump_for`] and [`OffscreenApp::snapshot`].
    pub fn queue_cancel_files_hover(&mut self) {
        self.runtime
            .push_input_event(driver::file_hover_cancelled_event());
    }

    /// Pumps one complete offscreen frame at `at`, adopting the instant as the
    /// session's virtual clock so interleaved semantic pumps stay monotone,
    /// and reports the frame's timing and a process resource sample.
    ///
    /// Perf runs drive this directly; the produced tree update is applied so a
    /// mid-run semantic query reads the state the frame landed on.
    pub(crate) fn pump_frame_at(&mut self, at: Instant) -> FrameTiming {
        self.clock = Some(at);
        let _ = crate::executor::drain_parked_local_work();
        let started_at = Instant::now();
        let outcome = driver::pump(&mut self.runtime, at, false);
        let timing = FrameTiming::new(
            outcome.profile.total().max(started_at.elapsed()),
            outcome.rebuilt,
            outcome.profile,
            self.resources.sample(),
        );
        let _ = self.apply_pump_result(outcome);
        timing
    }
}

/// Outcome and timing statistics reported internally by wait helpers.
pub struct WaitStats {
    pub(crate) result: WaitResult,
    pub(crate) frames: usize,
    pub(crate) elapsed: Duration,
}

/// How a [`SemanticApp::wait_for`]-family wait is bounded.
///
/// A wall-clock deadline counts real elapsed time; use it for changes that
/// arrive from outside the runtime, where pumped frames only poll. A frame
/// count bounds the pumped frames the runtime may still spend; each pump
/// advances the virtual clock one [`VIRTUAL_FRAME`], so the bound counts the
/// in-runtime work the cascade still has to do instead of how fast the host
/// runs it.
enum WaitBound {
    /// The wall-clock instant after which the wait gives up.
    WallClock(Instant),
    /// Frame pumps still available to the wait.
    Frames(usize),
}

/// The fulfillment bookkeeping one `wait_for`-family wait carries between
/// evaluation passes.
struct WaitProgress {
    /// Each expectation's rank in the required order (`None` for inverted
    /// expectations, which never "fulfill" and so hold no position in it).
    order_ranks: Vec<Option<usize>>,
    /// Which non-inverted expectations have already landed.
    fulfilled: Vec<bool>,
    /// The order rank the next fulfillment must carry.
    next_order_rank: usize,
}

impl WaitProgress {
    fn new(expectations: &[Expectation]) -> Self {
        let mut rank = 0usize;
        let order_ranks = expectations
            .iter()
            .map(|expectation| {
                if expectation.inverted {
                    None
                } else {
                    let current = rank;
                    rank += 1;
                    Some(current)
                }
            })
            .collect();
        Self {
            order_ranks,
            fulfilled: vec![false; expectations.len()],
            next_order_rank: 0,
        }
    }

    /// Whether every non-inverted expectation has fulfilled.
    fn all_non_inverted(&self, expectations: &[Expectation]) -> bool {
        expectations
            .iter()
            .enumerate()
            .all(|(idx, expectation)| expectation.inverted || self.fulfilled[idx])
    }
}

/// What a wait reports when its bound runs out: `Completed` when every
/// non-inverted expectation landed — inverted ones fulfill by staying
/// unfulfilled for the whole wait — `TimedOut` otherwise.
const fn wait_bound_outcome(all_non_inverted: bool) -> WaitResult {
    if all_non_inverted {
        WaitResult::Completed
    } else {
        WaitResult::TimedOut
    }
}

/// Fails a rendered mount whose host has no painter Hydrolysis can render
/// with — no usable GPU, or a CPU engine that cannot start: a rendered test
/// cannot run without one.
#[cfg(feature = "harness")]
#[track_caller]
fn no_painter(error: PainterUnavailable) -> ! {
    panic!(
        "waterui-testing rendered mount: {:#}",
        waterui_core::Error::from(error)
    )
}
