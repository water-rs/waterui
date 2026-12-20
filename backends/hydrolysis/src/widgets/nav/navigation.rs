use crate::num_cast::f64_as_f32;
#[cfg(feature = "accessibility")]
use crate::renderer::AccessibilityActionTarget;
use crate::renderer::HeldChild;
use crate::renderer::ROOT_NAVIGATION_IDENTITY;
use crate::renderer::SafeAreaLayout;
use crate::renderer::SnapshotDefaults;
use crate::renderer::bounded_proposal;
use crate::renderer::chrome::{ChromeContent, LiveChromeParts};
use crate::renderer::live_bar::{BarFrames, LiveBarParts};
use crate::renderer::navigation_state::{
    NavigationPage, NavigationTransitionState, PageMotion, PagePairTransition, PageTransition,
};
use crate::renderer::{
    AnchoredPresentations, Edge, HydroState, HydrolysisRenderer, RegisteredAnchoredOverlay,
    RenderContext, RetainedSubview, WidgetRenderContext, navigation_back_button_rect,
    navigation_base_bar_height, navigation_look, split_compact_threshold, transition_transform,
};
use crate::text::TextEngine;
use crate::theme::{NavigationBarLook, NavigationMetrics, NavigationSpec, WidgetTheme};
#[cfg(feature = "accessibility")]
use accesskit::{
    Action as AccessibilityAction, Node as AccessibilityNode, Role as AccessibilityNodeRole,
};
use cherenkov_record::{Paint, WorkingColor};
use nami::{Binding, Computed, Signal};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use waterui_backend_core::navigation::split::NavigationSplitDetailBuilder;
use waterui_backend_core::navigation::{
    AnyNavigationTransition, Bar, NavigationDestinationState, NavigationSearch,
    NavigationSplitLayout, NavigationStackLayout, NavigationTitleDisplayMode,
    NavigationToolbarPlacement, NavigationTransitionDirection, ResolvedNavigationView,
    RetainedNavigationTransition, SlotBuilder,
};
use waterui_controls::anchored_overlay::{AnchorEdge, AnchorPlacement, Dismissal, EdgeAlignment};
use waterui_controls::label::LabelDisplayMode;
use waterui_controls::text_field::TextField;
use waterui_controls::theme::color::{Background, Surface};
use waterui_controls::theme::install_font_signal;
use waterui_core::contract_violation;
use waterui_core::extract::State;
use waterui_core::id::Id;
use waterui_core::layout::{LayoutDirection, ProposalSize, Size as LayoutSize, ViewDimensions};
use waterui_core::{Environment, Metadata, Native};
use waterui_graphics::color::Color;
use waterui_interaction::focus::Focused;
use waterui_interaction::interaction::{Disabled, InteractionState};
use waterui_layout::layout_direction;
use waterui_structural_transition::{ReduceMotion, TransitionProperties};
use waterui_text::font::Body;

#[derive(Clone, Copy)]
pub struct NavigationLeadingReserve(pub(crate) f64);

fn navigation_leading_reserve(env: &Environment) -> f64 {
    env.get::<NavigationLeadingReserve>()
        .map_or(0.0, |reserve| reserve.0)
}

/// Environment for an inline navigation bar title, overriding `Body` when the
/// look sets `title_font`.
fn navigation_title_env(
    env: &Environment,
    look: &NavigationBarLook,
    display_mode: NavigationTitleDisplayMode,
) -> Environment {
    if matches!(display_mode, NavigationTitleDisplayMode::Large) {
        return env.clone();
    }
    let Some(font) = look.get_title_font() else {
        return env.clone();
    };
    let mut scoped = env.clone();
    install_font_signal::<Body>(&mut scoped, font.resolve(env));
    scoped
}

fn back_button_title_reserve(metrics: &crate::theme::NavigationMetrics) -> f64 {
    f64::from(metrics.back_button_size) + f64::from(metrics.title_leading_inset)
}

/// What a navigation chrome keeps of one back button across renders: its
/// live chrome, and the reported-state binding the chrome keeps current.
struct BackButton {
    parts: Option<LiveChromeParts>,
    report: nami::Binding<InteractionState>,
}

impl BackButton {
    fn new() -> Self {
        Self {
            parts: None,
            report: nami::Binding::container(InteractionState::empty()),
        }
    }

    /// The button's live chrome of `look` on `rect`, moved to the state its
    /// interaction `key` reported.
    fn ensure<E: crate::text::TextEngine>(
        &mut self,
        renderer: &HydrolysisRenderer<E>,
        look: &NavigationBarLook,
        rect: kurbo::Rect,
        key: &crate::renderer::InteractionKey,
        env: &Environment,
    ) -> &LiveChromeParts {
        let flags = renderer.reported_interaction_state(key);
        LiveChromeParts::ensure(
            &mut self.parts,
            look.back(),
            &ChromeContent::default(),
            rect,
            flags,
            env,
            &self.report,
        )
    }
}

/// Binds the interaction target of the back button of `look` on `rect`, the
/// chrome's live operands following it. Returns the touch target and the
/// press slot its tap registers on.
fn bind_back_button<E: crate::text::TextEngine>(
    renderer: &mut HydrolysisRenderer<E>,
    look: &NavigationBarLook,
    rect: kurbo::Rect,
    key: crate::renderer::InteractionKey,
    env: &Environment,
    parts: Option<&LiveChromeParts>,
) -> (kurbo::Rect, crate::renderer::PressSlot) {
    let target = look.back().target(rect);
    let (_, press_slot, handles) =
        renderer.bind_live_chrome_target(key, target, env, false, look.back());
    if let Some(parts) = parts {
        handles.attach_live(Rc::clone(parts.chrome()));
    }
    (target, press_slot)
}

/// Lists the back button `parts` in `ctx`: the chrome's surface and icon
/// beneath its interaction layers.
fn push_back_button<E: crate::text::TextEngine>(
    renderer: &mut HydrolysisRenderer<E>,
    ctx: RenderContext,
    parts: &LiveChromeParts,
) {
    parts.push_below(renderer, ctx);
    parts.push_above(renderer, ctx);
}

/// Distance from the bar's leading edge to the start of the leading toolbar
/// group. A pushed page's back button owns the leading edge, so the group
/// starts past the button plus the inter-item gap; on a root page it starts at
/// the bar inset (water-rs/waterui#1939 — without the offset a pushed
/// `Cancellation` item paints under the button).
fn navigation_leading_items_inset(leading_reserve: f64, metrics: &NavigationMetrics) -> f64 {
    if leading_reserve > 0.0 {
        f64::from(metrics.back_button_leading_inset)
            + f64::from(metrics.back_button_size)
            + f64::from(metrics.item_spacing)
    } else {
        f64::from(metrics.horizontal_inset)
    }
}

/// Horizontal `(x0, x1)` span of the bar's leading toolbar group, mirrored in
/// RTL so leading items sit beside the right-side back button.
fn navigation_leading_items_span(
    bar_x0: f64,
    bar_x1: f64,
    leading_width: f64,
    leading_reserve: f64,
    metrics: &NavigationMetrics,
    direction: LayoutDirection,
) -> (f64, f64) {
    let inset = navigation_leading_items_inset(leading_reserve, metrics);
    if direction.is_right_to_left() {
        let x1 = (bar_x1 - inset).max(bar_x0);
        ((x1 - leading_width).max(bar_x0), x1)
    } else {
        let x0 = (bar_x0 + inset).min(bar_x1);
        (x0, (x0 + leading_width).min(bar_x1))
    }
}

/// Horizontal `(x0, x1)` span of the bar's trailing toolbar group, mirrored in
/// RTL so trailing items sit on the left edge.
fn navigation_trailing_items_span(
    bar_x0: f64,
    bar_x1: f64,
    trailing_width: f64,
    metrics: &NavigationMetrics,
    direction: LayoutDirection,
) -> (f64, f64) {
    let horizontal_inset = f64::from(metrics.horizontal_inset);
    if direction.is_right_to_left() {
        let x0 = (bar_x0 + horizontal_inset).min(bar_x1);
        (x0, (x0 + trailing_width).min(bar_x1))
    } else {
        let x1 = (bar_x1 - horizontal_inset).max(bar_x0);
        ((x1 - trailing_width).max(bar_x0), x1)
    }
}

/// Horizontal `(x0, x1)` span of the bar title for measured leading/trailing
/// group widths and the pushed page's back-button reserve — the single rule
/// the visual flush and accessibility emission share so their title rects
/// agree in both LTR and RTL.
fn navigation_title_horizontal_span(
    bar_x0: f64,
    bar_x1: f64,
    leading_width: f64,
    trailing_width: f64,
    leading_reserve: f64,
    metrics: &NavigationMetrics,
    direction: LayoutDirection,
) -> (f64, f64) {
    let horizontal_inset = f64::from(metrics.horizontal_inset);
    let item_spacing = f64::from(metrics.item_spacing);
    let leading_offset = if leading_width > 0.0 {
        navigation_leading_items_inset(leading_reserve, metrics) + leading_width + item_spacing
    } else if leading_reserve > 0.0 {
        horizontal_inset + leading_reserve + item_spacing
    } else {
        f64::from(metrics.title_leading_inset)
    };
    let trailing_offset = if trailing_width > 0.0 {
        horizontal_inset + trailing_width + item_spacing
    } else {
        f64::from(metrics.title_trailing_inset)
    };
    if direction.is_right_to_left() {
        (
            (bar_x0 + trailing_offset).min(bar_x1),
            (bar_x1 - leading_offset).max(bar_x0),
        )
    } else {
        (
            (bar_x0 + leading_offset).min(bar_x1),
            (bar_x1 - trailing_offset).max(bar_x0),
        )
    }
}

/// The environment a page is presented under: `base`, plus the stack's
/// back-button reserve and `State(Dismiss)` for any pushed destination.
/// The reserve is a property of the page, not of the stack's current depth —
/// a pushed page always shows the back chrome, the root never does — so a
/// departing or landing page's cached scene is validated and re-recorded
/// against *its* env, not the current top's (water-rs/hydrolysis#325).
fn presented_page_env<E: crate::text::TextEngine>(
    renderer: &mut crate::renderer::SemanticCore<E>,
    slot_key: &crate::renderer::NavigationKey,
    base: &Environment,
    identity: u64,
    theme: Option<&Rc<dyn crate::theme::WidgetTheme>>,
) -> Environment {
    if identity == ROOT_NAVIGATION_IDENTITY {
        return base.clone();
    }
    let reserve = theme.map(|theme| {
        let metrics = navigation_look(theme, base).metrics();
        back_button_title_reserve(&metrics)
    });
    let slot = renderer
        .navigation
        .slots
        .get_mut(slot_key)
        .expect("Hydrolysis navigation slot missing");
    if let Some(entry) = slot
        .entries
        .borrow_mut()
        .iter_mut()
        .find(|entry| entry.identity == identity)
    {
        return entry.page_env(base, reserve);
    }
    if let Some(entry) = slot
        .pending_removed
        .borrow_mut()
        .iter_mut()
        .find(|entry| entry.identity == identity)
    {
        return entry.page_env(base, reserve);
    }
    for event in slot.events.borrow_mut().iter_mut() {
        if let Some(entry) = event
            .removed
            .iter_mut()
            .find(|entry| entry.identity == identity)
        {
            return entry.page_env(base, reserve);
        }
    }
    panic!("Hydrolysis navigation entry identity {identity} is not retained");
}

struct SearchSuggestionsOverlay<E: crate::text::TextEngine> {
    builder: SlotBuilder<HeldChild<E>>,
    presentations: Rc<RefCell<AnchoredPresentations<E>>>,
    marker: Rc<()>,
    placed_edge: Binding<AnchorEdge>,
}

/// One retained toolbar item together with its optional reactive visibility.
struct ToolbarItemEntry<E: crate::text::TextEngine> {
    subview: RetainedSubview<E>,
    visible: Option<Computed<bool>>,
}

impl<E: crate::text::TextEngine> ToolbarItemEntry<E> {
    fn is_visible_measure(&self, hydro: &mut HydroState<E>) -> bool {
        self.visible
            .as_ref()
            .is_none_or(|visible| hydro.measure_signal(visible))
    }

    fn is_visible_render(&self, renderer: &mut HydrolysisRenderer<E>) -> bool {
        self.visible
            .as_ref()
            .is_none_or(|visible| renderer.read_signal(visible))
    }

    #[cfg(feature = "accessibility")]
    fn is_visible_semantic(&self, renderer: &mut crate::renderer::SemanticCore<E>) -> bool {
        self.visible
            .as_ref()
            .is_none_or(|visible| renderer.read_signal(visible))
    }
}

/// The retained render state of a `NavigationView`. The bar's semantic title,
/// subtitle, toolbar items and screen content are move-only `AnyView`s, so the persistent
/// `Widget` node holds each as a [`RetainedSubview`] built once and re-flushed at
/// its rect every frame (so reactive descendants inside them stay live). The bar's
/// reactive appearance signals (`color`/`hidden`) are kept and read through
/// `read_signal`; the static `display_mode` and the `search` model (cloneable, used
/// to build a fresh `TextField` each frame) are kept by value.
pub struct NavigationViewRenderState<E: crate::text::TextEngine> {
    title: RetainedSubview<E>,
    subtitle: RetainedSubview<E>,
    principal: Vec<ToolbarItemEntry<E>>,
    leading: Vec<ToolbarItemEntry<E>>,
    trailing: Vec<ToolbarItemEntry<E>>,
    bottom: Vec<ToolbarItemEntry<E>>,
    content: RetainedSubview<E>,
    search: Option<NavigationSearch>,
    /// The search field as a retained node sub-view (the `TextField`'s reactive text
    /// binding stays live through the node's own re-flush). `Some` exactly when
    /// `search` is present.
    search_field: Option<RetainedSubview<E>>,
    /// Active state driving [`Focused`] and search suggestions presentation.
    search_active: Option<Binding<bool>>,
    /// Optional anchored suggestions overlay shown while search is active.
    search_suggestions: Option<SearchSuggestionsOverlay<E>>,
    color: Computed<WorkingColor>,
    hidden: Computed<bool>,
    display_mode: NavigationTitleDisplayMode,
    /// The look the theme gave for the chrome's spec, held while the spec
    /// stays the same.
    look: Option<(NavigationSpec, NavigationBarLook)>,
    /// The top bar's and the bottom bar's parts recorded from the look.
    top_bar: Option<LiveBarParts>,
    bottom_bar: Option<LiveBarParts>,
}

/// The look for the chrome's spec in `env`: the one in `held` when the spec
/// is unchanged, otherwise requested again, which drops the parts recorded
/// from the old one.
fn held_navigation_look(
    held: &mut Option<(NavigationSpec, NavigationBarLook)>,
    theme: &Rc<dyn WidgetTheme>,
    env: &Environment,
) -> (NavigationBarLook, bool) {
    let spec = NavigationSpec::new(layout_direction(env).snapshot());
    let requested = !held.as_ref().is_some_and(|(held, _)| *held == spec);
    if requested {
        *held = Some((spec, theme.navigation_bar(&spec, env)));
    }
    let (_, look) = held.as_ref().expect("the look was just ensured");
    (look.clone(), requested)
}

/// The environment a bar item builds, measures and renders under: `env`
/// with labels defaulting to icon-only, as the platform bars present them.
/// An explicit `LabelDisplayMode` keeps precedence; the title stays the
/// button's accessible name.
pub fn toolbar_item_env(env: &Environment) -> Environment {
    if env
        .get::<LabelDisplayMode>()
        .is_none_or(|mode| matches!(mode, LabelDisplayMode::Automatic))
    {
        env.extending(LabelDisplayMode::IconOnly)
    } else {
        env.clone()
    }
}

pub fn scoped_toolbar_item_env(env: &Environment) -> Environment {
    let mut scoped = toolbar_item_env(env);
    scoped.insert(SnapshotDefaults(toolbar_item_env));
    scoped
}

impl<E: crate::text::TextEngine> NavigationViewRenderState<E> {
    pub(crate) fn from_view(
        navigation: ResolvedNavigationView<HeldChild<E>>,
        env: &Environment,
    ) -> Self {
        let (content, view) = navigation.split_content();
        let bar = view.into_bar();
        let Bar {
            title,
            subtitle,
            mut toolbar,
            search,
            color,
            hidden,
            display_mode,
        } = bar;
        let color = color.as_ref().map_or_else(
            || Color::new(Surface).resolve(env),
            |color| color.expect_resolved().clone(),
        );
        let mut principal = Vec::new();
        let mut leading = Vec::new();
        let mut trailing = Vec::new();
        let mut bottom = Vec::new();
        for item in toolbar.take_items() {
            let (placement, content, _, _, disabled, visible, item_env) = item.into_parts();
            let mut scoped = scoped_toolbar_item_env(item_env.as_ref().unwrap_or(env));
            if let Some(disabled) = disabled {
                Disabled::install(&mut scoped, disabled);
            }
            let retained = ToolbarItemEntry {
                subview: RetainedSubview::held_in(content, scoped),
                visible,
            };
            match placement {
                NavigationToolbarPlacement::Principal => principal.push(retained),
                NavigationToolbarPlacement::Cancellation
                | NavigationToolbarPlacement::TopBarLeading => leading.push(retained),
                NavigationToolbarPlacement::BottomBar | NavigationToolbarPlacement::Status => {
                    bottom.push(retained);
                }
                NavigationToolbarPlacement::PrimaryAction
                | NavigationToolbarPlacement::SecondaryAction
                | NavigationToolbarPlacement::Confirmation
                | NavigationToolbarPlacement::TopBarTrailing => trailing.push(retained),
            }
        }
        let search_suggestions = toolbar.take_search_suggestions();
        let (search_field, search_active, search_suggestions) = search.as_ref().map_or_else(
            || (None, None, None),
            |search| {
                // A search field shows only its placeholder, so the prompt doubles
                // as the accessible name and the visible label is suppressed.
                let prompt = search.prompt().cloned().unwrap_or_else(|| {
                    waterui_text::Text::localized_or("waterui.navigation.search", "Search")
                });
                let mut field = TextField::new(prompt.clone(), search.text())
                    .hide_label()
                    .prompt(prompt);
                if let Some(on_submit) = search.on_submit().cloned() {
                    field = field.on_submit(move |env: Environment| {
                        let _ = on_submit.call(&env);
                    });
                }
                let active = search
                    .active()
                    .cloned()
                    .or_else(|| search_suggestions.is_some().then(|| Binding::bool(false)));
                let field = match active.as_ref() {
                    Some(active) => {
                        RetainedSubview::new(Metadata::new(field, Focused(active.clone())))
                    }
                    None => RetainedSubview::new(field),
                };
                let suggestions = search_suggestions.map(|builder| SearchSuggestionsOverlay {
                    builder,
                    presentations: Rc::new(RefCell::new(AnchoredPresentations::default())),
                    marker: Rc::new(()),
                    placed_edge: Binding::container(AnchorEdge::Bottom),
                });
                (Some(field), active, suggestions)
            },
        );
        Self {
            title: RetainedSubview::new(title),
            subtitle: RetainedSubview::new(subtitle),
            principal,
            leading,
            trailing,
            bottom,
            content: RetainedSubview::held(content),
            search,
            search_field,
            search_active,
            search_suggestions,
            color,
            hidden,
            display_mode,
            look: None,
            top_bar: None,
            bottom_bar: None,
        }
    }

    /// The navigation look for `env`, requested again — and the bars' parts
    /// dropped — when its spec changed.
    fn navigation_look(
        &mut self,
        theme: &Rc<dyn WidgetTheme>,
        env: &Environment,
    ) -> NavigationBarLook {
        let (look, requested) = held_navigation_look(&mut self.look, theme, env);
        if requested {
            self.top_bar = None;
            self.bottom_bar = None;
        }
        look
    }

    /// Whether the bar's subtitle slot draws anything: an unbound slot is
    /// `()`, which realizes as an empty node.
    fn subtitle_present(&self) -> bool {
        self.subtitle.node().is_some_and(|node| !node.is_empty())
    }

    /// Eagerly build the bar/content sub-views (the measure path has no renderer to
    /// build on).
    pub(crate) fn prebuild(
        &mut self,
        renderer: &mut crate::renderer::SemanticCore<E>,
        env: &Environment,
    ) {
        self.title.ensure_built(renderer, env);
        self.subtitle.ensure_built(renderer, env);
        for item in self
            .principal
            .iter_mut()
            .chain(&mut self.leading)
            .chain(&mut self.trailing)
            .chain(&mut self.bottom)
        {
            item.subview.ensure_built(renderer, env);
        }
        if let Some(search_field) = &mut self.search_field {
            search_field.ensure_built(renderer, env);
        }
        self.content.ensure_built(renderer, env);
    }

    /// Prepares prebuilt bar and content sub-views for measurement so controls
    /// whose labels build during `prepare` (such as icon toolbar buttons) are
    /// ready before measure or accessibility runs.
    pub(crate) fn prepare(&mut self, renderer: &mut HydrolysisRenderer<E>, _env: &Environment) {
        self.title.prepare_for_measure(renderer);
        self.subtitle.prepare_for_measure(renderer);
        for item in self
            .principal
            .iter_mut()
            .chain(&mut self.leading)
            .chain(&mut self.trailing)
            .chain(&mut self.bottom)
        {
            item.subview.prepare_for_measure(renderer);
        }
        if let Some(search_field) = &mut self.search_field {
            search_field.prepare_for_measure(renderer);
        }
        self.content.prepare_for_measure(renderer);
    }

    /// The built screen content: the root a navigation stack claims its
    /// page transition from.
    pub(crate) const fn content_node(&self) -> &crate::renderer::RenderNode<E> {
        self.content
            .node()
            .expect("Hydrolysis navigation view content is prebuilt with the view")
    }

    /// Consume the bar/content sub-views' layout-dirty marks: their measured
    /// sizes feed the navigation view's, so an enclosing retained sub-view
    /// must see them (water-rs/waterui#1957).
    pub(crate) fn take_layout_dirty(&mut self) -> bool {
        let mut dirty = self.title.take_layout_dirty_if_built()
            | self.subtitle.take_layout_dirty_if_built()
            | self.content.take_layout_dirty_if_built();
        for item in self
            .principal
            .iter_mut()
            .chain(&mut self.leading)
            .chain(&mut self.trailing)
            .chain(&mut self.bottom)
        {
            dirty |= item.subview.take_layout_dirty_if_built();
        }
        if let Some(search_field) = &mut self.search_field {
            dirty |= search_field.take_layout_dirty_if_built();
        }
        dirty
    }
}

/// Emits a navigation view's bar/title/subtitle accessibility nodes. Shared by
/// the dispatch path and the retained `Widget`-node path. The title and
/// subtitle views are owned by [`RetainedSubview`]s in `state`, which keeps the
/// spoken label each resolved at build time (`default_a11y_label`); both emit
/// as manual children of the bar node — the title a `Header`, the subtitle a
/// `Label` — because their draws are suppressed chrome, not sub-view emissions.
#[expect(
    clippy::too_many_lines,
    reason = "the function drives one continuous scenario through the renderer; splitting it would obscure the sequence"
)]
pub fn navigation_view_accessibility<E: crate::text::TextEngine>(
    renderer: &mut crate::renderer::SemanticCore<E>,
    ctx: Option<RenderContext>,
    theme: Option<&Rc<dyn crate::theme::WidgetTheme>>,
    hidden: &Computed<bool>,
    display_mode: NavigationTitleDisplayMode,
    state: &NavigationViewRenderState<E>,
    env: &Environment,
) {
    #[cfg(feature = "accessibility")]
    {
        if renderer.read_signal(hidden) {
            return;
        }
        let default_title_label = state.title.accessibility_label(renderer);
        let default_subtitle_label = if state.subtitle_present() {
            state.subtitle.accessibility_label(renderer)
        } else {
            None
        };
        // Bar/title geometry exists only in the rendered runtime; the semantic
        // emission walk has no bounds and no theme to take metrics from.
        let (bar_bounds, title_bounds, subtitle_bounds) =
            ctx.as_ref()
                .zip(theme)
                .map_or((None, None, None), |(ctx, theme)| {
                    let look = navigation_look(theme, env);
                    let metrics = look.metrics();
                    let title_env = navigation_title_env(env, &look, display_mode);
                    let bar_height = navigation_base_bar_height(display_mode, metrics);
                    let bar_rect = kurbo::Rect::new(
                        ctx.bounds().x0,
                        ctx.bounds().y0,
                        ctx.bounds().x1,
                        (ctx.bounds().y0 + bar_height).min(ctx.bounds().y1),
                    );
                    let title_height = f64::from(
                        if matches!(display_mode, NavigationTitleDisplayMode::Large) {
                            metrics.large_title_height
                        } else {
                            metrics.inline_title_height
                        },
                    );
                    let title_y0 = if matches!(display_mode, NavigationTitleDisplayMode::Large) {
                        bar_rect.y1 - f64::from(metrics.large_title_bottom_inset) - title_height
                    } else {
                        (bar_height - title_height).mul_add(0.5, bar_rect.y0)
                    };
                    // The same leading-slot rule the flush uses, so the
                    // title node's bounds match the rendered title —
                    // including the leading group's width and the pushed
                    // page's back-button offset (water-rs/waterui#1939).
                    let leading_width = f64::from(
                        measure_retained_toolbar_group(
                            &state.leading,
                            renderer.state_mut(),
                            env,
                            theme,
                            &metrics,
                        )
                        .width,
                    );
                    let trailing_width = f64::from(
                        measure_retained_toolbar_group(
                            &state.trailing,
                            renderer.state_mut(),
                            env,
                            theme,
                            &metrics,
                        )
                        .width,
                    );
                    let direction = layout_direction(env).snapshot();
                    let (title_left, title_right) = navigation_title_horizontal_span(
                        bar_rect.x0,
                        bar_rect.x1,
                        leading_width,
                        trailing_width,
                        navigation_leading_reserve(env),
                        &metrics,
                        direction,
                    );
                    let title_rect = kurbo::Rect::new(
                        title_left,
                        title_y0,
                        title_right,
                        title_y0 + title_height,
                    );
                    let title_bounds = (title_rect.width() > 0.0 && title_rect.height() > 0.0)
                        .then_some(title_rect);
                    // The subtitle sits under the title inside `title_rect`,
                    // positioned by the same split the suppressed flush draws at.
                    let subtitle_bounds = if state.subtitle_present() {
                        let title_size =
                            state
                                .title
                                .measure_built(renderer.state_mut(), &title_env, theme);
                        let subtitle_size =
                            state
                                .subtitle
                                .measure_built(renderer.state_mut(), env, theme);
                        let (_, subtitle_rect) =
                            title_and_subtitle_rects(title_rect, title_size, subtitle_size);
                        (subtitle_rect.width() > 0.0 && subtitle_rect.height() > 0.0)
                            .then_some(subtitle_rect)
                    } else {
                        None
                    };
                    (Some(bar_rect), title_bounds, subtitle_bounds)
                });
        let mut bar_node = AccessibilityNode::new(
            crate::renderer::SemanticCore::<E>::resolve_accessibility_role(
                env,
                AccessibilityNodeRole::Navigation,
            ),
        );
        let bar_label = renderer.resolve_accessibility_label(env, None);
        if let Some(label) = bar_label {
            bar_node.set_label(label);
        }
        if let Some(value) = renderer.resolve_accessibility_value(env, None) {
            bar_node.set_value(value);
        }
        let mut title_node = AccessibilityNode::new(
            crate::renderer::SemanticCore::<E>::resolve_accessibility_role(
                env,
                AccessibilityNodeRole::Header,
            ),
        );
        let title_label = renderer.resolve_accessibility_label(env, default_title_label);
        if let Some(label) = title_label {
            title_node.set_label(label);
        }
        let title_node_id = match title_bounds {
            Some(title_bounds) => {
                renderer.register_accessibility_child_node(title_node, title_bounds, env, None)
            }
            None => renderer.register_accessibility_child_node_semantic(title_node, env, None),
        };
        if let Some(title_node_id) = title_node_id {
            bar_node.push_child(title_node_id);
        }
        if state.subtitle_present() {
            let mut subtitle_node = AccessibilityNode::new(
                crate::renderer::SemanticCore::<E>::resolve_accessibility_role(
                    env,
                    AccessibilityNodeRole::Label,
                ),
            );
            let subtitle_label = renderer.resolve_accessibility_label(env, default_subtitle_label);
            if let Some(label) = subtitle_label {
                subtitle_node.set_label(label);
            }
            let subtitle_node_id = match subtitle_bounds {
                Some(subtitle_bounds) => renderer.register_accessibility_child_node(
                    subtitle_node,
                    subtitle_bounds,
                    env,
                    None,
                ),
                None => {
                    renderer.register_accessibility_child_node_semantic(subtitle_node, env, None)
                }
            };
            if let Some(subtitle_node_id) = subtitle_node_id {
                bar_node.push_child(subtitle_node_id);
            }
        }
        match bar_bounds {
            Some(bar_bounds) => {
                let _ = renderer.register_accessibility_node(bar_node, bar_bounds, env, None);
            }
            None => {
                let _ = renderer.register_accessibility_node_semantic(bar_node, env, None);
            }
        }
    }
    #[cfg(not(feature = "accessibility"))]
    {
        let _ = (renderer, ctx, theme, hidden, display_mode, state, env);
    }
}

/// Measures a retained navigation view leaf from its [`NavigationViewRenderState`].
/// Fills both axes when a concrete proposal is supplied (matching the dispatch-path
/// `dimensions`), otherwise falls back to the intrinsic size computed from the
/// prebuilt bar/content sub-views (mirroring `measure_navigation_view_intrinsic`).
pub fn measure_navigation_view_node<E: crate::text::TextEngine>(
    state: &NavigationViewRenderState<E>,
    proposal: ProposalSize,
    hydro: &mut HydroState<E>,
    env: &Environment,
    theme: &Rc<dyn crate::theme::WidgetTheme>,
) -> ViewDimensions {
    if let (Some(width), Some(height)) = (proposal.width, proposal.height) {
        return ViewDimensions::new(LayoutSize::new(width, height));
    }
    let bar_hidden = hydro.measure_signal(&state.hidden);
    let look = navigation_look(theme, env);
    let metrics = look.metrics();
    let bar_height = if bar_hidden {
        0.0
    } else {
        let base = navigation_base_bar_height(state.display_mode, metrics);
        let search_extra = if state.search.is_some() {
            f64::from(metrics.search_vertical_inset).mul_add(2.0, f64::from(metrics.search_height))
        } else {
            0.0
        };
        base + search_extra
    };
    let has_visible_principal = state
        .principal
        .iter()
        .any(|item| item.is_visible_measure(hydro));
    let title_size = if bar_height > 0.0 && !has_visible_principal {
        let title_env = navigation_title_env(env, &look, state.display_mode);
        let title = state.title.measure_built(hydro, &title_env, theme);
        let subtitle = if state.subtitle_present() {
            state.subtitle.measure_built(hydro, env, theme)
        } else {
            LayoutSize::zero()
        };
        LayoutSize::new(
            title.width.max(subtitle.width),
            title.height + subtitle.height,
        )
    } else if bar_height > 0.0 {
        measure_retained_toolbar_group(&state.principal, hydro, env, theme, &metrics)
    } else {
        LayoutSize::zero()
    };
    let leading_size = measure_retained_toolbar_group(&state.leading, hydro, env, theme, &metrics);
    let trailing_size =
        measure_retained_toolbar_group(&state.trailing, hydro, env, theme, &metrics);
    let bottom_size = measure_retained_toolbar_group(&state.bottom, hydro, env, theme, &metrics);
    // Measure the retained field itself: a throwaway TextField would allocate on
    // every measure and shape its text in a cache the rendered field never sees.
    let search_size = state
        .search_field
        .as_ref()
        .map_or_else(LayoutSize::zero, |field| {
            field.measure_built(hydro, env, theme)
        });
    let content_size = state.content.measure_built(hydro, env, theme);
    let horizontal_inset = f64::from(metrics.horizontal_inset);
    let width = f64::from(content_size.width)
        .max(f64::from(metrics.item_spacing).mul_add(
            2.0,
            horizontal_inset.mul_add(
                2.0,
                f64::from(leading_size.width)
                    + f64::from(title_size.width)
                    + f64::from(trailing_size.width),
            ),
        ))
        .max(horizontal_inset.mul_add(2.0, f64::from(search_size.width)))
        .max(horizontal_inset.mul_add(2.0, f64::from(bottom_size.width)));
    let has_visible_bottom = state
        .bottom
        .iter()
        .any(|item| item.is_visible_measure(hydro));
    let bottom_height = if has_visible_bottom {
        f64::from(metrics.inline_bar_height)
    } else {
        0.0
    };
    let height = f64::from(content_size.height) + bar_height + bottom_height;
    ViewDimensions::new(LayoutSize::new(
        crate::num_cast::f64_as_f32(width),
        crate::num_cast::f64_as_f32(height),
    ))
}

fn measure_retained_toolbar_group<E: crate::text::TextEngine>(
    group: &[ToolbarItemEntry<E>],
    hydro: &mut HydroState<E>,
    env: &Environment,
    theme: &Rc<dyn crate::theme::WidgetTheme>,
    metrics: &crate::theme::NavigationMetrics,
) -> LayoutSize {
    let mut width = 0.0_f64;
    let mut height = 0.0_f64;
    let mut visible_count = 0_usize;
    for item in group {
        if !item.is_visible_measure(hydro) {
            continue;
        }
        let size = item.subview.measure_built(hydro, env, theme);
        if visible_count > 0 {
            width += f64::from(metrics.item_spacing);
        }
        visible_count += 1;
        width += f64::from(size.width);
        height = height.max(f64::from(size.height));
    }
    LayoutSize::new(
        crate::num_cast::f64_as_f32(width),
        crate::num_cast::f64_as_f32(height),
    )
}

/// Renders a retained navigation view leaf every flush: emits the bar/title a11y
/// (unless hidden) then the bar chrome + content, reading the bar's live signals.
pub fn render_navigation_view_node<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<NavigationViewRenderState<E>>>,
    env: &Environment,
) {
    let hidden = ctx.renderer_mut().is_accessibility_hidden(env);
    if !hidden {
        let render_ctx = ctx.render_context();
        let (hidden_signal, display_mode) = {
            let state = state.borrow();
            (state.hidden.clone(), state.display_mode)
        };
        let theme = ctx.theme();
        navigation_view_accessibility(
            ctx.renderer_mut(),
            Some(render_ctx),
            Some(&theme),
            &hidden_signal,
            display_mode,
            &state.borrow(),
            env,
        );
    }
    render_navigation_view_parts(ctx, state, env);
}

#[expect(
    clippy::similar_names,
    reason = "the names follow the fixture domain vocabulary; renaming would obscure rather than clarify"
)]
#[expect(
    clippy::too_many_lines,
    reason = "the function drives one continuous scenario through the renderer; splitting it would obscure the sequence"
)]
pub fn render_navigation_view_parts<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<NavigationViewRenderState<E>>>,
    env: &Environment,
) {
    let (hidden_signal, color_signal, display_mode, search) = {
        let state = state.borrow();
        (
            state.hidden.clone(),
            state.color.clone(),
            state.display_mode,
            state.search.clone(),
        )
    };
    let has_bottom = state
        .borrow()
        .bottom
        .iter()
        .any(|item| item.is_visible_render(ctx.renderer_mut()));
    let theme = ctx.theme();
    let look = state.borrow_mut().navigation_look(&theme, env);
    let metrics = look.metrics();
    let top_bar_height = if ctx.renderer_mut().read_signal(&hidden_signal) {
        0.0
    } else {
        let base = navigation_base_bar_height(display_mode, metrics);
        let search_extra = if search.is_some() {
            f64::from(metrics.search_vertical_inset).mul_add(2.0, f64::from(metrics.search_height))
        } else {
            0.0
        };
        base + search_extra
    };
    // The span clamp in `Edge::split_band` covers a band that outgrows
    // bounds — the extent is not clamped to `bounds.height()` here (a bar
    // the keyboard covers past `bounds` still keeps its height).
    let bottom_bar_height = if has_bottom {
        f64::from(metrics.inline_bar_height)
    } else {
        0.0
    };

    // §7.1's multi-edge chrome split — one derivation for both bars:
    // each bar docks to its edge clear of the container region only, so
    // the keyboard covers it instead of lifting it, while the hosted
    // content keeps the laid-out frame minus both bands — clear of both
    // regions — with each bar's edge docked on its band's inner edge.
    let chrome = ctx.chrome_splits([
        (Edge::Top, top_bar_height),
        (Edge::Bottom, bottom_bar_height),
    ]);
    let [top, bottom] = &chrome.bars;
    let (bar_rect, bottom_rect) = (top.band, bottom.band);

    if top_bar_height > 0.0 {
        let base_bar_height = navigation_base_bar_height(display_mode, metrics);
        let bar_color = ctx.renderer_mut().read_signal(&color_signal);
        // §7.1 "Chrome": the bar's surface extends through the regions of
        // the edges a top bar can touch — top, leading, trailing — to the
        // window edge; the separator stays at the bar's inner edge and
        // everything else keeps `bar_rect`.
        let bar_surface = top.surface(Edge::Top);
        let separator = kurbo::Rect::new(
            bar_surface.x0,
            (bar_rect.y1 - 1.0).max(bar_rect.y0),
            bar_surface.x1,
            bar_rect.y1,
        );
        let render_ctx = ctx.render_context();
        let parts = LiveBarParts::ensure(
            &mut state.borrow_mut().top_bar,
            &look,
            BarFrames {
                surface: bar_surface,
                separator: Some(separator),
            },
            bar_color,
        )
        .clone();
        parts.push(ctx.renderer_mut(), render_ctx);

        let (leading_size, trailing_size) = {
            let mut state = state.borrow_mut();
            let leading = measure_toolbar_group_intrinsic(
                &mut state.leading,
                ctx.renderer_mut(),
                env,
                &metrics,
            );
            let trailing = measure_toolbar_group_intrinsic(
                &mut state.trailing,
                ctx.renderer_mut(),
                env,
                &metrics,
            );
            (leading, trailing)
        };
        let leading_width = f64::from(leading_size.width);
        let trailing_width = f64::from(trailing_size.width);
        let leading_reserve = navigation_leading_reserve(env);
        let direction = layout_direction(env).snapshot();
        let (leading_x0, leading_x1) = navigation_leading_items_span(
            bar_rect.x0,
            bar_rect.x1,
            leading_width,
            leading_reserve,
            &metrics,
            direction,
        );
        let leading_rect = kurbo::Rect::new(
            leading_x0,
            bar_rect.y0,
            leading_x1,
            (bar_rect.y0 + base_bar_height).min(bar_rect.y1),
        );
        let (trailing_x0, trailing_x1) = navigation_trailing_items_span(
            bar_rect.x0,
            bar_rect.x1,
            trailing_width,
            &metrics,
            direction,
        );
        let trailing_rect = kurbo::Rect::new(
            trailing_x0,
            bar_rect.y0,
            trailing_x1,
            (bar_rect.y0 + base_bar_height).min(bar_rect.y1),
        );
        {
            let mut state = state.borrow_mut();
            flush_toolbar_group(
                ctx,
                &mut state.leading,
                env,
                leading_rect,
                ToolbarAlignment::Leading,
                top,
                f64::from(metrics.item_spacing),
            );
            flush_toolbar_group(
                ctx,
                &mut state.trailing,
                env,
                trailing_rect,
                ToolbarAlignment::Trailing,
                top,
                f64::from(metrics.item_spacing),
            );
        }

        let title_height = f64::from(
            if matches!(display_mode, NavigationTitleDisplayMode::Large) {
                metrics.large_title_height
            } else {
                metrics.inline_title_height
            },
        );
        let title_y0 = if matches!(display_mode, NavigationTitleDisplayMode::Large) {
            bar_rect.y0 + base_bar_height
                - f64::from(metrics.large_title_bottom_inset)
                - title_height
        } else {
            (base_bar_height - title_height).mul_add(0.5, bar_rect.y0)
        };
        let (title_x0, title_x1) = navigation_title_horizontal_span(
            bar_rect.x0,
            bar_rect.x1,
            leading_width,
            trailing_width,
            leading_reserve,
            &metrics,
            direction,
        );
        let title_rect = kurbo::Rect::new(title_x0, title_y0, title_x1, title_y0 + title_height);
        if title_rect.width() > 0.0 && title_rect.height() > 0.0 {
            let mut state = state.borrow_mut();
            let has_visible_principal = state
                .principal
                .iter()
                .any(|item| item.is_visible_render(ctx.renderer_mut()));
            if has_visible_principal {
                flush_toolbar_group(
                    ctx,
                    &mut state.principal,
                    env,
                    title_rect,
                    ToolbarAlignment::Center,
                    top,
                    f64::from(metrics.item_spacing),
                );
            } else {
                // The bar title's and subtitle's a11y are emitted by
                // `navigation_view_accessibility`, so suppress the sub-views'
                // own a11y (matching the dispatch path's
                // `dispatch_in_rect_without_accessibility`). Principal items are
                // not title chrome — they flush unsuppressed so their own nodes
                // (buttons, menus) emit like the other toolbar groups.
                #[cfg(feature = "accessibility")]
                ctx.renderer_mut().push_accessibility_suppression();
                let title_env = navigation_title_env(env, &look, display_mode);
                flush_title_and_subtitle(ctx, &mut state, env, &title_env, title_rect, top);
                #[cfg(feature = "accessibility")]
                ctx.renderer_mut().pop_accessibility_suppression();
            }
        }

        if search.is_some() {
            let horizontal_inset = f64::from(metrics.horizontal_inset);
            let search_vertical_inset = f64::from(metrics.search_vertical_inset);
            let search_height = f64::from(metrics.search_height);
            let search_rect = kurbo::Rect::new(
                bar_rect.x0 + horizontal_inset,
                bar_rect.y0 + base_bar_height + search_vertical_inset,
                bar_rect.x1 - horizontal_inset,
                (bar_rect.y0 + base_bar_height + search_vertical_inset + search_height)
                    .min(bar_rect.y1 - search_vertical_inset),
            );
            if search_rect.width() > 0.0 && search_rect.height() > 0.0 {
                let render_ctx = ctx.render_context();
                let field_area = top.area_for(search_rect);
                if let Some(field) = state.borrow_mut().search_field.as_mut() {
                    field.place(
                        ctx.renderer_mut(),
                        render_ctx,
                        env,
                        ProposalSize::UNSPECIFIED,
                        search_rect,
                        field_area,
                    );
                }
                let overlay = {
                    let state_ref = state.borrow();
                    state_ref.search_suggestions.as_ref().and_then(|sug| {
                        state_ref.search_active.as_ref().map(|active| {
                            (
                                active.clone(),
                                sug.builder.clone(),
                                Rc::clone(&sug.presentations),
                                Rc::clone(&sug.marker),
                                sug.placed_edge.clone(),
                            )
                        })
                    })
                };
                if let Some((active, builder, presentations, marker, placed_edge)) = overlay {
                    let anchor = ctx.renderer_mut().resolve_window_rect(search_rect);
                    let presented = ctx.renderer_mut().read_signal(&active);
                    ctx.renderer_mut()
                        .register_anchored_overlay(RegisteredAnchoredOverlay {
                            anchor,
                            placement: AnchorPlacement::default()
                                .edge(AnchorEdge::Bottom)
                                .alignment(EdgeAlignment::Start)
                                .gap(4.0),
                            dismissal: Dismissal::Manual,
                            presented,
                            is_presented: active,
                            placed_edge,
                            env: env.clone(),
                            builder: Rc::new(move || builder.build()),
                            presentations,
                            marker,
                            cover_trigger: false,
                        });
                }
            }
        }
    }

    let content_rect = chrome.content;
    if content_rect.width() > 0.0 && content_rect.height() > 0.0 {
        let render_ctx = ctx.render_context();
        // §7.1: navigation content is chrome-hosted — it inherits the
        // widget's boundaries, so a scroll surface inside still extends
        // and clears on the edges the bars leave reachable, and an
        // `.ignore_safe_area` inside still releases there; each bar's
        // edge docks on its band's inner edge.
        state.borrow_mut().content.place(
            ctx.renderer_mut(),
            render_ctx,
            env,
            bounded_proposal(content_rect),
            content_rect,
            chrome.content_area,
        );
    }

    if bottom_bar_height > 0.0 {
        let bar_color = ctx.renderer_mut().read_signal(&color_signal);
        // §7.1 "Chrome": the bottom bar's surface extends through the
        // regions of the edges a bottom bar can touch — bottom, leading,
        // trailing — to the window edge.
        let bottom_surface = bottom.surface(Edge::Bottom);
        let render_ctx = ctx.render_context();
        let parts = LiveBarParts::ensure(
            &mut state.borrow_mut().bottom_bar,
            &look,
            BarFrames {
                surface: bottom_surface,
                separator: None,
            },
            bar_color,
        )
        .clone();
        parts.push(ctx.renderer_mut(), render_ctx);
        flush_toolbar_group(
            ctx,
            &mut state.borrow_mut().bottom,
            env,
            bottom_rect,
            ToolbarAlignment::Center,
            bottom,
            f64::from(metrics.item_spacing),
        );
    }
}

#[derive(Clone, Copy)]
enum ToolbarAlignment {
    Leading,
    Center,
    Trailing,
}

fn measure_toolbar_group_intrinsic<E: crate::text::TextEngine>(
    group: &mut [ToolbarItemEntry<E>],
    renderer: &mut HydrolysisRenderer<E>,
    env: &Environment,
    metrics: &crate::theme::NavigationMetrics,
) -> LayoutSize {
    let mut width = 0.0_f64;
    let mut height = 0.0_f64;
    let mut visible_count = 0_usize;
    for item in group.iter_mut() {
        if !item.is_visible_render(renderer) {
            continue;
        }
        let size = item.subview.measure_intrinsic(renderer, env);
        if visible_count > 0 {
            width += f64::from(metrics.item_spacing);
        }
        visible_count += 1;
        width += f64::from(size.width);
        height = height.max(f64::from(size.height));
    }
    LayoutSize::new(
        crate::num_cast::f64_as_f32(width),
        crate::num_cast::f64_as_f32(height),
    )
}

fn flush_toolbar_group<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    group: &mut [ToolbarItemEntry<E>],
    env: &Environment,
    bounds: kurbo::Rect,
    alignment: ToolbarAlignment,
    bar: &crate::renderer::ChromeBar,
    item_spacing: f64,
) {
    if group.is_empty() || bounds.width() <= 0.0 || bounds.height() <= 0.0 {
        return;
    }
    let visible_items: Vec<(usize, LayoutSize)> = group
        .iter_mut()
        .enumerate()
        .filter_map(|(index, item)| {
            if !item.is_visible_render(ctx.renderer_mut()) {
                return None;
            }
            let size = item.subview.measure_intrinsic(ctx.renderer_mut(), env);
            Some((index, size))
        })
        .collect();
    if visible_items.is_empty() {
        return;
    }
    let total_width = item_spacing.mul_add(
        crate::num_cast::usize_as_f64(visible_items.len().saturating_sub(1)),
        visible_items
            .iter()
            .map(|(_, size)| f64::from(size.width))
            .sum::<f64>(),
    );
    let rtl = layout_direction(env).snapshot().is_right_to_left();
    if rtl {
        let mut cursor_x1 = match alignment {
            ToolbarAlignment::Leading => bounds.x1,
            ToolbarAlignment::Center => (bounds.width() - total_width).mul_add(-0.5, bounds.x1),
            ToolbarAlignment::Trailing => bounds.x0 + total_width,
        }
        .min(bounds.x1);
        for (index, size) in visible_items {
            let item = &mut group[index];
            let width = f64::from(size.width).min((cursor_x1 - bounds.x0).max(0.0));
            let height = f64::from(size.height).min(bounds.height());
            let y = (bounds.height() - height).mul_add(0.5, bounds.y0);
            let x0 = cursor_x1 - width;
            let rect = kurbo::Rect::new(x0, y, cursor_x1, y + height);
            if rect.width() > 0.0 && rect.height() > 0.0 {
                let render_ctx = ctx.render_context();
                let item_area = bar.area_for(rect);
                item.subview.place(
                    ctx.renderer_mut(),
                    render_ctx,
                    env,
                    ProposalSize::UNSPECIFIED,
                    rect,
                    item_area,
                );
            }
            cursor_x1 -= width + item_spacing;
        }
    } else {
        let mut x = match alignment {
            ToolbarAlignment::Leading => bounds.x0,
            ToolbarAlignment::Center => (bounds.width() - total_width).mul_add(0.5, bounds.x0),
            ToolbarAlignment::Trailing => bounds.x1 - total_width,
        }
        .max(bounds.x0);
        for (index, size) in visible_items {
            let item = &mut group[index];
            let width = f64::from(size.width).min((bounds.x1 - x).max(0.0));
            let height = f64::from(size.height).min(bounds.height());
            let y = (bounds.height() - height).mul_add(0.5, bounds.y0);
            let rect = kurbo::Rect::new(x, y, x + width, y + height);
            if rect.width() > 0.0 && rect.height() > 0.0 {
                let render_ctx = ctx.render_context();
                let item_area = bar.area_for(rect);
                item.subview.place(
                    ctx.renderer_mut(),
                    render_ctx,
                    env,
                    ProposalSize::UNSPECIFIED,
                    rect,
                    item_area,
                );
            }
            x += width + item_spacing;
        }
    }
}

/// Stack the title on the subtitle inside `bounds`, the pair centred as a
/// group — the same split `flush_title_and_subtitle` draws at, so the a11y
/// node's bounds match the painted text.
fn title_and_subtitle_rects(
    bounds: kurbo::Rect,
    title_size: LayoutSize,
    subtitle_size: LayoutSize,
) -> (kurbo::Rect, kurbo::Rect) {
    let total_height =
        (f64::from(title_size.height) + f64::from(subtitle_size.height)).min(bounds.height());
    let mut y = (bounds.height() - total_height).mul_add(0.5, bounds.y0);
    let title_height = f64::from(title_size.height).min((bounds.y1 - y).max(0.0));
    let title_rect = kurbo::Rect::new(bounds.x0, y, bounds.x1, y + title_height);
    y += title_height;
    let subtitle_height = f64::from(subtitle_size.height).min((bounds.y1 - y).max(0.0));
    let subtitle_rect = kurbo::Rect::new(bounds.x0, y, bounds.x1, y + subtitle_height);
    (title_rect, subtitle_rect)
}

fn flush_title_and_subtitle<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &mut NavigationViewRenderState<E>,
    env: &Environment,
    title_env: &Environment,
    bounds: kurbo::Rect,
    bar: &crate::renderer::ChromeBar,
) {
    let title_size = state.title.measure_intrinsic(ctx.renderer_mut(), title_env);
    let subtitle_size = if state.subtitle_present() {
        state.subtitle.measure_intrinsic(ctx.renderer_mut(), env)
    } else {
        LayoutSize::zero()
    };
    let (title_rect, subtitle_rect) = title_and_subtitle_rects(bounds, title_size, subtitle_size);
    if title_rect.height() > 0.0 {
        let render_ctx = ctx.render_context();
        let title_area = bar.area_for(title_rect);
        state.title.place(
            ctx.renderer_mut(),
            render_ctx,
            title_env,
            ProposalSize::UNSPECIFIED,
            title_rect,
            title_area,
        );
    }
    if state.subtitle_present() && subtitle_rect.height() > 0.0 {
        let render_ctx = ctx.render_context();
        let subtitle_area = bar.area_for(subtitle_rect);
        state.subtitle.place(
            ctx.renderer_mut(),
            render_ctx,
            env,
            ProposalSize::UNSPECIFIED,
            subtitle_rect,
            subtitle_area,
        );
    }
}

/// Retained adaptive split state for both two- and three-column configurations.
pub struct NavigationSplitRenderState<E: crate::text::TextEngine> {
    primary_selection: nami::Binding<Option<Id>>,
    content_builder: Option<NavigationSplitDetailBuilder<HeldChild<E>>>,
    secondary_selection: Option<nami::Binding<Option<Id>>>,
    detail_builder: NavigationSplitDetailBuilder<HeldChild<E>>,
    visibility: Computed<waterui_backend_core::navigation::NavigationSplitColumnVisibility>,
    column_width: waterui_backend_core::navigation::ColumnWidth,
    style: waterui_backend_core::navigation::NavigationSplitStyle,
    primary: RetainedSubview<E>,
    placeholder: RetainedSubview<E>,
    content: Option<(Id, bool, RetainedSubview<E>)>,
    detail: Option<(Id, bool, RetainedSubview<E>)>,
    /// The look the theme gave for the chrome's spec, held while the spec
    /// stays the same.
    look: Option<(NavigationSpec, NavigationBarLook)>,
    /// The collapsed split's back button.
    back: BackButton,
}

impl<E: crate::text::TextEngine> NavigationSplitRenderState<E> {
    /// The navigation look for `env`, requested again — and the back
    /// button's parts dropped — when its spec changed.
    fn navigation_look(
        &mut self,
        theme: &Rc<dyn WidgetTheme>,
        env: &Environment,
    ) -> NavigationBarLook {
        let (look, requested) = held_navigation_look(&mut self.look, theme, env);
        if requested {
            self.back.parts = None;
        }
        look
    }

    pub(crate) fn from_layout(split: NavigationSplitLayout<HeldChild<E>>) -> Self {
        let (
            primary,
            placeholder,
            primary_selection,
            content_builder,
            secondary_selection,
            detail_builder,
            visibility,
            column_width,
            style,
        ) = split.into_parts();
        Self {
            primary_selection,
            content_builder,
            secondary_selection,
            detail_builder,
            visibility,
            column_width,
            style,
            primary: RetainedSubview::held(primary.build()),
            placeholder: RetainedSubview::held(placeholder.build()),
            content: None,
            detail: None,
            look: None,
            back: BackButton::new(),
        }
    }

    fn sidebar_env(env: &Environment) -> Environment {
        #[cfg(feature = "list")]
        {
            let mut sidebar_env = env.clone();
            sidebar_env.remove::<waterui_controls::list::ListStyle>();
            waterui_controls::list::ListStyle::install_default(
                waterui_controls::list::ListStyle::Sidebar,
                &mut sidebar_env,
            );
            sidebar_env
        }
        #[cfg(not(feature = "list"))]
        env.clone()
    }

    pub(crate) fn prebuild(
        &mut self,
        renderer: &mut crate::renderer::SemanticCore<E>,
        env: &Environment,
    ) {
        let sidebar_env = Self::sidebar_env(env);
        self.primary.ensure_built(renderer, &sidebar_env);
        self.placeholder.ensure_built(renderer, env);
    }

    /// Materialize the content/detail columns the live selection demands before
    /// any measure pass reads them, and prepare every retained column subtree
    /// so nested widgets that materialize during `prepare` are built before
    /// measurement. Building belongs to a selection change — a probe only ever
    /// reads what is retained — so this runs in the layout-time prepare pass,
    /// and keeps whichever compact variant the column last built.
    pub(crate) fn prepare_columns(
        &mut self,
        renderer: &mut HydrolysisRenderer<E>,
        env: &Environment,
    ) {
        self.prebuild(renderer, env);
        let primary_selection = self.primary_selection.snapshot();
        if let Some(selected) = primary_selection.filter(|_| self.content_builder.is_some()) {
            let compact = self
                .content
                .as_ref()
                .is_some_and(|(_, compact, _)| *compact);
            self.ensure_content(selected, compact, renderer, env);
        }
        let detail_selection = self
            .secondary_selection
            .as_ref()
            .map_or(primary_selection, Signal::snapshot);
        if let Some(selected) = detail_selection {
            let compact = self.detail.as_ref().is_some_and(|(_, compact, _)| *compact);
            self.ensure_detail(selected, compact, renderer, env);
        }
        self.primary.prepare_for_measure(renderer);
        self.placeholder.prepare_for_measure(renderer);
        if let Some((_, _, content)) = &mut self.content {
            content.prepare_for_measure(renderer);
        }
        if let Some((_, _, detail)) = &mut self.detail {
            detail.prepare_for_measure(renderer);
        }
    }

    fn ensure_content(
        &mut self,
        id: Id,
        compact: bool,
        renderer: &mut crate::renderer::SemanticCore<E>,
        env: &Environment,
    ) {
        let needs_rebuild = self
            .content
            .as_ref()
            .is_none_or(|(cached_id, cached_compact, _)| {
                *cached_id != id || *cached_compact != compact
            });
        if needs_rebuild {
            let builder = self
                .content_builder
                .as_ref()
                .expect("three-column split must provide a content builder");
            let mut subview = RetainedSubview::new(Native::new(builder.build(id)));
            subview.ensure_built(renderer, env);
            self.content = Some((id, compact, subview));
        }
    }

    fn ensure_detail(
        &mut self,
        id: Id,
        compact: bool,
        renderer: &mut crate::renderer::SemanticCore<E>,
        env: &Environment,
    ) {
        let needs_rebuild = self
            .detail
            .as_ref()
            .is_none_or(|(cached_id, cached_compact, _)| {
                *cached_id != id || *cached_compact != compact
            });
        if needs_rebuild {
            let mut subview = RetainedSubview::new(Native::new(self.detail_builder.build(id)));
            subview.ensure_built(renderer, env);
            self.detail = Some((id, compact, subview));
        }
    }

    const fn is_three_column(&self) -> bool {
        self.content_builder.is_some()
    }

    /// Consume the column sub-views' layout-dirty marks: their measured
    /// sizes feed the split's, so an enclosing retained sub-view must see
    /// them (water-rs/waterui#1957).
    pub(crate) fn take_layout_dirty(&mut self) -> bool {
        let mut dirty = self.primary.take_layout_dirty_if_built()
            | self.placeholder.take_layout_dirty_if_built();
        if let Some((_, _, subview)) = self.content.as_mut() {
            dirty |= subview.take_layout_dirty_if_built();
        }
        if let Some((_, _, subview)) = self.detail.as_mut() {
            dirty |= subview.take_layout_dirty_if_built();
        }
        dirty
    }
}

/// The column plan a navigation split resolves under a proposal, mirroring
/// [`render_navigation_split_parts`]: whether the pane is compact, whether a
/// three-column split shows all columns, the resolved fixed-column width, and
/// the proposal each column's rect hands its content — the fixed width for the
/// leading columns, the pane remainder for the detail, and always the full
/// proposal height (waterui `docs/layout-spec.md` §7: a column's rect is the
/// proposal for its content).
struct SplitMeasurePlan {
    compact: bool,
    show_all: bool,
    three_column: bool,
    column_proposal: ProposalSize,
    detail_proposal: ProposalSize,
}

fn split_measure_plan(
    three_column: bool,
    column_width: waterui_backend_core::navigation::ColumnWidth,
    style: waterui_backend_core::navigation::NavigationSplitStyle,
    visibility: waterui_backend_core::navigation::NavigationSplitColumnVisibility,
    proposal: ProposalSize,
) -> SplitMeasurePlan {
    let desired_column_width = resolved_split_column_width(column_width, style);
    let proposal_width = proposal.width.map(f64::from);

    let compact = split_collapses(
        three_column,
        desired_column_width,
        visibility,
        proposal_width,
    );
    let show_all = split_shows_all_columns(
        three_column,
        desired_column_width,
        visibility,
        proposal_width,
    );
    let column_count = if three_column && show_all { 3.0 } else { 2.0 };
    let column_width = desired_column_width
        .clamp(f64::from(column_width.min()), f64::from(column_width.max()))
        .min(proposal_width.unwrap_or(f64::MAX) / column_count);
    let fixed_columns = column_count - 1.0;
    SplitMeasurePlan {
        compact,
        show_all,
        three_column,
        column_proposal: ProposalSize::new(
            Some(crate::num_cast::f64_as_f32(column_width)),
            proposal.height,
        ),
        detail_proposal: ProposalSize::new(
            proposal_width.map(|width| {
                crate::num_cast::f64_as_f32(
                    f64::mul_add(column_width, -fixed_columns, width).max(0.0),
                )
            }),
            proposal.height,
        ),
    }
}

/// The retained column a selection occupies — its mounted view when built,
/// the placeholder otherwise (the placeholder also answers for an absent
/// selection).
fn retained_split_column<'a, E: crate::text::TextEngine>(
    selected: Option<Id>,
    column: Option<&'a (Id, bool, RetainedSubview<E>)>,
    placeholder: &'a RetainedSubview<E>,
) -> &'a RetainedSubview<E> {
    if selected.is_some() {
        column.map_or(placeholder, |(_, _, view)| view)
    } else {
        placeholder
    }
}

pub fn measure_navigation_split_node<E: crate::text::TextEngine>(
    split: &NavigationSplitRenderState<E>,
    proposal: ProposalSize,
    state: &mut HydroState<E>,
    env: &Environment,
    theme: &Rc<dyn crate::theme::WidgetTheme>,
) -> ViewDimensions {
    let primary_selection = state.measure_signal(&split.primary_selection);
    let detail_selection = split
        .secondary_selection
        .as_ref()
        .map_or(primary_selection, |selection| {
            state.measure_signal(selection)
        });
    let plan = split_measure_plan(
        split.is_three_column(),
        split.column_width,
        split.style,
        state.measure_signal(&split.visibility),
        proposal,
    );

    // A probe reads the retained, mounted column — `builder.build(selected)`
    // belongs to the selection change, not to measurement — against the
    // proposal the column's rect hands it.
    if plan.compact {
        let (column, column_env) = if plan.three_column {
            if detail_selection.is_some() {
                (
                    retained_split_column(
                        detail_selection,
                        split.detail.as_ref(),
                        &split.placeholder,
                    ),
                    None,
                )
            } else if primary_selection.is_some() {
                (
                    retained_split_column(
                        primary_selection,
                        split.content.as_ref(),
                        &split.placeholder,
                    ),
                    None,
                )
            } else {
                (
                    &split.primary,
                    Some(NavigationSplitRenderState::<E>::sidebar_env(env)),
                )
            }
        } else {
            (
                retained_split_column(detail_selection, split.detail.as_ref(), &split.placeholder),
                None,
            )
        };
        let measure_env = column_env.as_ref().unwrap_or(env);
        return ViewDimensions::new(column.measure_built_with_proposal(
            state,
            measure_env,
            theme,
            proposal,
        ));
    }

    let mut width = 0.0_f64;
    let mut height = 0.0_f64;
    if !plan.three_column || plan.show_all {
        let sidebar_env = NavigationSplitRenderState::<E>::sidebar_env(env);
        let size = split.primary.measure_built_with_proposal(
            state,
            &sidebar_env,
            theme,
            plan.column_proposal,
        );
        width += f64::from(size.width);
        height = height.max(f64::from(size.height));
    }
    if plan.three_column {
        let size = retained_split_column(
            primary_selection,
            split.content.as_ref(),
            &split.placeholder,
        )
        .measure_built_with_proposal(state, env, theme, plan.column_proposal);
        width += f64::from(size.width);
        height = height.max(f64::from(size.height));
    }
    let size = retained_split_column(detail_selection, split.detail.as_ref(), &split.placeholder)
        .measure_built_with_proposal(state, env, theme, plan.detail_proposal);
    width += f64::from(size.width);
    height = height.max(f64::from(size.height));

    ViewDimensions::new(LayoutSize::new(
        proposal
            .width
            .unwrap_or_else(|| crate::num_cast::f64_as_f32(width)),
        proposal
            .height
            .unwrap_or_else(|| crate::num_cast::f64_as_f32(height)),
    ))
}

pub fn render_navigation_split_node<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<NavigationSplitRenderState<E>>>,
    env: &Environment,
) {
    render_navigation_split_parts(ctx, state, env);
}

pub fn render_navigation_split_parts<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<NavigationSplitRenderState<E>>>,
    env: &Environment,
) {
    let bounds = ctx.bounds;
    let (
        primary_selection,
        secondary_selection,
        visibility_signal,
        column_width,
        style,
        three_column,
    ) = {
        let state = state.borrow();
        (
            state.primary_selection.clone(),
            state.secondary_selection.clone(),
            state.visibility.clone(),
            state.column_width,
            state.style,
            state.is_three_column(),
        )
    };
    let primary = ctx.renderer_mut().read_signal(&primary_selection);
    let secondary = secondary_selection
        .as_ref()
        .and_then(|selection| ctx.renderer_mut().read_signal(selection));
    let visibility = ctx.renderer_mut().read_signal(&visibility_signal);
    let desired_column_width = resolved_split_column_width(column_width, style);

    if split_collapses(
        three_column,
        desired_column_width,
        visibility,
        Some(bounds.width()),
    ) {
        render_compact_split(
            ctx,
            state,
            env,
            &CompactSplitSelection {
                primary,
                secondary,
                primary_binding: primary_selection,
                secondary_binding: secondary_selection,
                three_column,
            },
        );
        return;
    }

    let show_all = split_shows_all_columns(
        three_column,
        desired_column_width,
        visibility,
        Some(bounds.width()),
    );
    let column_count = if three_column && show_all { 3.0 } else { 2.0 };
    let column_width = desired_column_width
        .clamp(f64::from(column_width.min()), f64::from(column_width.max()))
        .min(bounds.width() / column_count);

    let (primary_rect, content_rect, detail_rect) = if three_column && show_all {
        let primary_rect =
            kurbo::Rect::new(bounds.x0, bounds.y0, bounds.x0 + column_width, bounds.y1);
        let content_rect = kurbo::Rect::new(
            primary_rect.x1,
            bounds.y0,
            primary_rect.x1 + column_width,
            bounds.y1,
        );
        let detail_rect = kurbo::Rect::new(content_rect.x1, bounds.y0, bounds.x1, bounds.y1);
        (Some(primary_rect), Some(content_rect), detail_rect)
    } else if three_column {
        let content_rect =
            kurbo::Rect::new(bounds.x0, bounds.y0, bounds.x0 + column_width, bounds.y1);
        let detail_rect = kurbo::Rect::new(content_rect.x1, bounds.y0, bounds.x1, bounds.y1);
        (None, Some(content_rect), detail_rect)
    } else {
        let primary_rect =
            kurbo::Rect::new(bounds.x0, bounds.y0, bounds.x0 + column_width, bounds.y1);
        let detail_rect = kurbo::Rect::new(primary_rect.x1, bounds.y0, bounds.x1, bounds.y1);
        (Some(primary_rect), None, detail_rect)
    };

    if let Some(primary_rect) = primary_rect {
        let render_ctx = ctx.render_context();
        // A split column is chrome-hosted content, like navigation content:
        // it inherits the widget's boundaries edge by edge.
        let primary_area = ctx.content_area_for(primary_rect);
        let sidebar_env = NavigationSplitRenderState::<E>::sidebar_env(env);
        state.borrow_mut().primary.place(
            ctx.renderer_mut(),
            render_ctx,
            &sidebar_env,
            bounded_proposal(primary_rect),
            primary_rect,
            primary_area,
        );
    }
    if let Some(content_rect) = content_rect {
        render_split_content(ctx, state, env, primary, false, content_rect);
    }
    let detail_selection = if three_column { secondary } else { primary };
    render_split_detail(ctx, state, env, detail_selection, false, detail_rect);
}

fn resolved_split_column_width(
    width: waterui_backend_core::navigation::ColumnWidth,
    style: waterui_backend_core::navigation::NavigationSplitStyle,
) -> f64 {
    match style {
        waterui_backend_core::navigation::NavigationSplitStyle::Automatic
        | waterui_backend_core::navigation::NavigationSplitStyle::Balanced => {
            f64::from(width.ideal())
        }
        waterui_backend_core::navigation::NavigationSplitStyle::ProminentDetail => {
            f64::from(width.min())
        }
        _ => {
            contract_violation!(
                "hydrolysis NavigationSplitStyle variant {style:?} is not implemented; falling back to Balanced width"
            );
            f64::from(width.ideal())
        }
    }
}

struct CompactSplitSelection {
    primary: Option<Id>,
    secondary: Option<Id>,
    primary_binding: nami::Binding<Option<Id>>,
    secondary_binding: Option<nami::Binding<Option<Id>>>,
    three_column: bool,
}

/// Whether a split `width` points wide collapses to its single front pane —
/// the decision the measure, render and semantic paths share. `DetailOnly`
/// collapses at any width; an unbounded width (`None`) never collapses on
/// its own.
fn split_collapses(
    three_column: bool,
    desired_column_width: f64,
    visibility: waterui_backend_core::navigation::NavigationSplitColumnVisibility,
    width: Option<f64>,
) -> bool {
    matches!(
        visibility,
        waterui_backend_core::navigation::NavigationSplitColumnVisibility::DetailOnly
    ) || width.is_some_and(|width| {
        width < split_compact_threshold(desired_column_width * if three_column { 2.0 } else { 1.0 })
    })
}

/// Whether an expanded split `width` points wide shows its sidebar beside
/// the content and detail — always for a two-column split; for a
/// three-column split when its visibility asks for every column, or leaves
/// it automatic and the width fits two fixed columns.
fn split_shows_all_columns(
    three_column: bool,
    desired_column_width: f64,
    visibility: waterui_backend_core::navigation::NavigationSplitColumnVisibility,
    width: Option<f64>,
) -> bool {
    use waterui_backend_core::navigation::NavigationSplitColumnVisibility as Visibility;
    !three_column
        || matches!(visibility, Visibility::All)
        || (matches!(visibility, Visibility::Automatic)
            && width
                .is_none_or(|width| width >= split_compact_threshold(desired_column_width * 2.0)))
}

/// The pane a collapsed navigation split puts in front — the collapsed
/// mode's single visible column, decided the same way by the rendered and
/// the semantic emit paths.
enum CompactSplitFront {
    /// Only the sidebar shows; there is nothing to navigate back to.
    Sidebar,
    /// The middle column for the selected sidebar item — three-column
    /// splits only.
    Content(Id),
    /// The trailing detail column for the selected item.
    Detail(Id),
}

/// Resolves which pane a collapsed split presents and, when a pane is in
/// front, the selection binding its back button clears to reveal the pane
/// beneath it — the decision `render_compact_split` and the semantic emit
/// share so both presentation paths show the same column.
fn compact_split_front(
    selection: &CompactSplitSelection,
) -> (CompactSplitFront, Option<nami::Binding<Option<Id>>>) {
    match (
        selection.three_column,
        selection.primary,
        selection.secondary,
    ) {
        (true, _, Some(selected)) => (
            CompactSplitFront::Detail(selected),
            selection.secondary_binding.clone(),
        ),
        (true, Some(selected), None) => (
            CompactSplitFront::Content(selected),
            Some(selection.primary_binding.clone()),
        ),
        (false, Some(selected), _) => (
            CompactSplitFront::Detail(selected),
            Some(selection.primary_binding.clone()),
        ),
        (_, None, _) => (CompactSplitFront::Sidebar, None),
    }
}

/// The navigation back affordance's node — a Button-role node labeled
/// "Back" with the Focus/Click actions every actionable control carries —
/// shared by a navigation stack's back button and a collapsed split's.
#[cfg(feature = "accessibility")]
fn back_button_accessibility_node<E: crate::text::TextEngine>(
    env: &Environment,
) -> AccessibilityNode {
    let mut node = AccessibilityNode::new(
        crate::renderer::SemanticCore::<E>::resolve_accessibility_role(
            env,
            AccessibilityNodeRole::Button,
        ),
    );
    node.set_label(crate::localization::text(env, "back"));
    node.add_action(AccessibilityAction::Focus);
    node.add_action(AccessibilityAction::Click);
    node
}

/// The `Activate` target behind a collapsed split's back node: clearing the
/// front pane's selection binding is what presents the pane beneath it —
/// the same navigation the pointer target performs, so `Click` needs no
/// bounds.
#[cfg(feature = "accessibility")]
fn split_back_action_target<E: crate::text::TextEngine>(
    selection: nami::Binding<Option<Id>>,
) -> AccessibilityActionTarget<E> {
    AccessibilityActionTarget::Activate {
        action: Rc::new(RefCell::new(
            move |_renderer: &mut crate::renderer::SemanticCore<E>, _env: &Environment| {
                selection.set(None);
                true
            },
        )),
    }
}

fn render_compact_split<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<NavigationSplitRenderState<E>>>,
    env: &Environment,
    selection: &CompactSplitSelection,
) {
    let bounds = ctx.bounds;
    let look = {
        let theme = ctx.theme();
        state.borrow_mut().navigation_look(&theme, env)
    };
    let metrics = look.metrics();
    let mut compact_env = env.clone();
    compact_env.insert(NavigationLeadingReserve(back_button_title_reserve(
        &metrics,
    )));
    let (front, back_selection) = compact_split_front(selection);
    let back_rect = navigation_back_button_rect(bounds, metrics, layout_direction(env).snapshot());
    #[cfg(feature = "accessibility")]
    if let Some(back_binding) = back_selection.clone() {
        // The back node precedes the front pane's nodes in the tree, the
        // same order the navigation stack emits its back button in.
        let _ = ctx.renderer_mut().register_accessibility_node(
            back_button_accessibility_node::<E>(env),
            back_rect,
            env,
            Some(split_back_action_target(back_binding)),
        );
    }
    match front {
        CompactSplitFront::Detail(selected) => {
            render_split_detail(ctx, state, &compact_env, Some(selected), true, bounds);
        }
        CompactSplitFront::Content(selected) => {
            render_split_content(ctx, state, &compact_env, Some(selected), true, bounds);
        }
        CompactSplitFront::Sidebar => {
            let render_ctx = ctx.render_context();
            let pane_area = ctx.content_area_for(bounds);
            let sidebar_env = NavigationSplitRenderState::<E>::sidebar_env(env);
            state.borrow_mut().primary.place(
                ctx.renderer_mut(),
                render_ctx,
                &sidebar_env,
                bounded_proposal(bounds),
                bounds,
                pane_area,
            );
        }
    }

    if let Some(selection) = back_selection {
        let key = crate::renderer::InteractionKey::for_rc(state, 0);
        let parts = state
            .borrow_mut()
            .back
            .ensure(ctx.renderer_mut(), &look, back_rect, &key, env)
            .clone();
        let (target, press_slot) =
            bind_back_button(ctx.renderer_mut(), &look, back_rect, key, env, Some(&parts));
        let render_ctx = ctx.render_context();
        push_back_button(ctx.renderer_mut(), render_ctx, &parts);
        ctx.renderer_mut().register_interactive_pointer_target(
            target,
            press_slot,
            move |_renderer, _point, _| {
                selection.set(None);
                true
            },
        );
    }
}

fn render_split_content<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<NavigationSplitRenderState<E>>>,
    env: &Environment,
    selected: Option<Id>,
    compact: bool,
    bounds: kurbo::Rect,
) {
    if let Some(selected) = selected {
        let mut state = state.borrow_mut();
        state.ensure_content(selected, compact, ctx.renderer_mut(), env);
        let render_ctx = ctx.render_context();
        let pane_area = ctx.content_area_for(bounds);
        state
            .content
            .as_mut()
            .expect("selected split content must be retained")
            .2
            .place(
                ctx.renderer_mut(),
                render_ctx,
                env,
                bounded_proposal(bounds),
                bounds,
                pane_area,
            );
    } else {
        let render_ctx = ctx.render_context();
        let pane_area = ctx.content_area_for(bounds);
        state.borrow_mut().placeholder.place(
            ctx.renderer_mut(),
            render_ctx,
            env,
            bounded_proposal(bounds),
            bounds,
            pane_area,
        );
    }
}

fn render_split_detail<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<NavigationSplitRenderState<E>>>,
    env: &Environment,
    selected: Option<Id>,
    compact: bool,
    bounds: kurbo::Rect,
) {
    if let Some(selected) = selected {
        let mut state = state.borrow_mut();
        state.ensure_detail(selected, compact, ctx.renderer_mut(), env);
        let render_ctx = ctx.render_context();
        let pane_area = ctx.content_area_for(bounds);
        state
            .detail
            .as_mut()
            .expect("selected split detail must be retained")
            .2
            .place(
                ctx.renderer_mut(),
                render_ctx,
                env,
                bounded_proposal(bounds),
                bounds,
                pane_area,
            );
    } else {
        let render_ctx = ctx.render_context();
        let pane_area = ctx.content_area_for(bounds);
        state.borrow_mut().placeholder.place(
            ctx.renderer_mut(),
            render_ctx,
            env,
            bounded_proposal(bounds),
            bounds,
            pane_area,
        );
    }
}

/// The retained render state of a `NavigationStack`. Both the root and every pushed
/// destination own a persistent render node, so inactive pages retain local widget
/// state and a transition never reconstructs its source or destination subtree.
pub struct NavigationStackRenderState<E: crate::text::TextEngine> {
    unresolved_root: Option<NavigationStackLayout<HeldChild<E>>>,
    root: Option<crate::renderer::navigation_state::StackPage<E>>,
    background: Option<Computed<WorkingColor>>,
    transition_style: AnyNavigationTransition,
    /// The look the theme gave for the chrome's spec, held while the spec
    /// stays the same.
    look: Option<(NavigationSpec, NavigationBarLook)>,
    /// The back button of each pushed page, by page identity.
    back_buttons: BTreeMap<u64, BackButton>,
}

impl<E: crate::text::TextEngine> NavigationStackRenderState<E> {
    pub(crate) fn from_stack(stack: NavigationStackLayout<HeldChild<E>>) -> Self {
        let transition_style = stack.transition_style().clone();
        Self {
            unresolved_root: Some(stack),
            root: None,
            background: None,
            transition_style,
            look: None,
            back_buttons: BTreeMap::new(),
        }
    }

    /// The navigation look for `env`, requested again — and the back
    /// buttons' parts dropped — when its spec changed.
    fn navigation_look(
        &mut self,
        theme: &Rc<dyn WidgetTheme>,
        env: &Environment,
    ) -> NavigationBarLook {
        let (look, requested) = held_navigation_look(&mut self.look, theme, env);
        if requested {
            self.back_buttons.clear();
        }
        look
    }

    fn resolve_root(&mut self, env: &Environment) -> Option<NavigationDestinationState> {
        let unresolved_root = self.unresolved_root.take()?;
        let mut root = unresolved_root.resolve(env);
        let state = root.take_state();
        // The root is never pushed, so it has no arrival to style.
        let _ = root.take_transition();
        self.background = Some(Color::new(Background).resolve(env));
        self.root = Some(crate::renderer::navigation_state::StackPage::new(
            waterui_core::Native::new(root),
        ));
        Some(state)
    }

    const fn root_mut(&mut self) -> &mut crate::renderer::navigation_state::StackPage<E> {
        self.root
            .as_mut()
            .expect("Hydrolysis navigation root must be resolved before rendering")
    }

    fn background(&self) -> Computed<WorkingColor> {
        self.background
            .clone()
            .expect("Hydrolysis navigation background must be resolved before rendering")
    }

    /// Consume the root page's layout-dirty marks: its measured size feeds
    /// the stack's, so an enclosing retained sub-view must see them
    /// (water-rs/waterui#1957). Pushed pages' marks are consumed by their
    /// own record pass — the stack's slot places them at its full size
    /// either way.
    pub(crate) fn take_layout_dirty(&mut self) -> bool {
        self.root
            .as_mut()
            .is_some_and(crate::renderer::navigation_state::StackPage::take_layout_dirty_if_built)
    }
}

/// The transition the moving page's root declares, building the page first —
/// a pushed page has not recorded yet. A destination declares its arrival
/// The content-root `.transition(...)` of a moving page when the destination
/// did not declare an explicit `NavigationView::page_transition(...)`.
///
/// When `entry.transition` is set, the explicit page transition owns the
/// push/pop motion and any `.transition(...)` on the page content stays out of
/// its way without aborting.
fn moving_page_transition<E: crate::text::TextEngine>(
    renderer: &mut HydrolysisRenderer<E>,
    state: &Rc<RefCell<NavigationStackRenderState<E>>>,
    slot_key: &crate::renderer::NavigationKey,
    stack_env: &Environment,
    identity: u64,
    theme: &Rc<dyn crate::theme::WidgetTheme>,
) -> Option<waterui_structural_transition::TransitionSpec> {
    let env = presented_page_env(renderer, slot_key, stack_env, identity, Some(theme));
    if identity == ROOT_NAVIGATION_IDENTITY {
        let mut state = state.borrow_mut();
        let root = state.root_mut();
        root.ensure_built(renderer, &env);
        return root.transition().cloned();
    }
    let (entries, pending_removed) = {
        let slot = renderer
            .navigation
            .slots
            .get(slot_key)
            .expect("Hydrolysis navigation slot missing during a transition");
        (Rc::clone(&slot.entries), Rc::clone(&slot.pending_removed))
    };
    let mut entries = entries.borrow_mut();
    let mut pending_removed = pending_removed.borrow_mut();
    let entry = entries
        .iter_mut()
        .chain(pending_removed.iter_mut())
        .find(|entry| entry.identity == identity)
        .unwrap_or_else(|| {
            panic!("Hydrolysis navigation entry identity {identity} is not retained")
        });
    if entry.transition.is_some() {
        return None;
    }
    entry.content.ensure_built(renderer, &env);
    entry.content.transition().cloned()
}

/// What the destination `identity` asked to arrive with
/// (`NavigationView::transition`), looked up among the stack's entries and,
/// on a pop, the departing entries held until their teardown runs — the only
/// place a popped destination's declaration survives.
fn declared_navigation_transition<E: crate::text::TextEngine>(
    slot: &crate::renderer::navigation_state::NavigationSlot<E>,
    identity: u64,
) -> Option<AnyNavigationTransition> {
    let declared = |entries: &crate::renderer::navigation_state::NavigationEntries<E>| {
        entries
            .borrow()
            .iter()
            .find(|entry| entry.identity == identity)
            .and_then(|entry| entry.transition.clone())
    };
    declared(&slot.entries).or_else(|| declared(&slot.pending_removed))
}

fn navigation_entry_identity<E: crate::text::TextEngine>(
    entries: &crate::renderer::navigation_state::NavigationEntries<E>,
    index: usize,
) -> u64 {
    entries
        .borrow()
        .get(index)
        .unwrap_or_else(|| panic!("Hydrolysis navigation entry {index} is missing"))
        .identity
}

/// How the stack presents one page this frame.
struct PagePresentation<'a, E: crate::text::TextEngine> {
    /// The page scope's layer transform in the stack's record space.
    layer: kurbo::Affine,
    alpha: f32,
    clip: Option<kurbo::Rect>,
    /// The space `clip` is given in.
    clip_space: kurbo::Affine,
    /// Whether the page takes input: only the active page does.
    hit: bool,
    /// The matched elements a transition lists outside this page.
    matched: Vec<(bool, Id)>,
    /// The page's own transition while it moves under its root declaration:
    /// `layer`, `alpha` and `clip` already carry its sampled transform and
    /// opacity; the page records through its blur.
    transition: Option<&'a crate::renderer::TransitionPaint<'a, E>>,
}

/// Records one page into its `("page", identity)` scope: its background,
/// the page's retained root, and the back chevron on top of a pushed page.
#[expect(
    clippy::too_many_arguments,
    reason = "the call carries the page record's inputs; the safe-area context is the §7.1 addition that tips the count"
)]
fn record_navigation_page<E: crate::text::TextEngine>(
    renderer: &mut HydrolysisRenderer<E>,
    state: &Rc<RefCell<NavigationStackRenderState<E>>>,
    slot_key: &crate::renderer::NavigationKey,
    identity: u64,
    env: &Environment,
    size: LayoutSize,
    safe_area: Option<SafeAreaLayout>,
    presented: PagePresentation<'_, E>,
) -> crate::renderer::navigation_state::NavigationRecordedPage<E> {
    let bounds = kurbo::Rect::new(0.0, 0.0, f64::from(size.width), f64::from(size.height));
    let background = state.borrow().background();
    let background = Paint::Solid(renderer.read_signal(&background));
    let clip = presented.clip.map(crate::renderer::ScopeClip::Rect);
    renderer.open_scope_with(
        crate::renderer::mount::ScopeKey {
            role: "page",
            item: identity,
        },
        presented.layer,
        presented.alpha,
        clip.as_ref(),
        presented.clip_space,
        crate::renderer::mount::ScopeDelta::RECORD_SPACE,
        presented.hit,
    );
    #[cfg(feature = "accessibility")]
    if !presented.hit {
        renderer.push_accessibility_suppression();
    }
    renderer.begin_navigation_page(presented.matched);
    let page_ctx = RenderContext::new(renderer.program().origin(), bounds);
    let record = |renderer: &mut HydrolysisRenderer<E>, page_ctx: RenderContext| {
        record_page_body(
            renderer, state, slot_key, identity, env, size, safe_area, background, page_ctx,
        );
    };
    match presented.transition {
        Some(paint) => crate::renderer::record_blurred(renderer, page_ctx, paint, record),
        None => record(renderer, page_ctx),
    }
    let page = renderer.finish_navigation_page();
    #[cfg(feature = "accessibility")]
    if !presented.hit {
        renderer.pop_accessibility_suppression();
    }
    renderer.close_scope();
    page
}

/// Records a page's background, its retained root and — on a pushed page —
/// the back chevron, at `page_ctx`.
#[expect(
    clippy::too_many_arguments,
    reason = "the page body records with the same inputs as its page scope"
)]
fn record_page_body<E: crate::text::TextEngine>(
    renderer: &mut HydrolysisRenderer<E>,
    state: &Rc<RefCell<NavigationStackRenderState<E>>>,
    slot_key: &crate::renderer::NavigationKey,
    identity: u64,
    env: &Environment,
    size: LayoutSize,
    safe_area: Option<SafeAreaLayout>,
    background: Paint,
    page_ctx: RenderContext,
) {
    let origin = page_ctx.local();
    let bounds = page_ctx.bounds();
    renderer
        .scene_mut()
        .fill_paint(peniko::Fill::NonZero, origin, background, &bounds);
    if identity == 0 {
        state
            .borrow_mut()
            .root_mut()
            .record_built_page(renderer, env, size, safe_area);
    } else {
        let (entries, pending_removed) = {
            let slot = renderer
                .navigation
                .slots
                .get(slot_key)
                .expect("Hydrolysis navigation slot missing during page record");
            (Rc::clone(&slot.entries), Rc::clone(&slot.pending_removed))
        };
        let mut entries = entries.borrow_mut();
        let mut pending_removed = pending_removed.borrow_mut();
        // A pop's departing entry has already moved to `pending_removed`; it
        // stays retained there until the transaction completes, so it is
        // still a valid page.
        let entry = entries
            .iter_mut()
            .chain(pending_removed.iter_mut())
            .find(|entry| entry.identity == identity)
            .unwrap_or_else(|| {
                panic!("Hydrolysis navigation entry identity {identity} is not retained")
            });
        entry
            .content
            .record_built_page(renderer, env, size, safe_area);
        drop((entries, pending_removed));
        let theme = renderer.theme();
        let look = state.borrow_mut().navigation_look(&theme, env);
        let parts = page_back_button(
            renderer,
            state,
            identity,
            &look,
            navigation_back_button_rect(bounds, look.metrics(), layout_direction(env).snapshot()),
            env,
        );
        push_back_button(renderer, page_ctx, &parts);
    }
}

/// The back button parts of the pushed page `identity`, ensured on `rect`.
/// Each page keeps its own chrome, since one live object is listed in one
/// page scope; all pages share one interaction key, as only the active page
/// takes input.
fn page_back_button<E: crate::text::TextEngine>(
    renderer: &HydrolysisRenderer<E>,
    state: &Rc<RefCell<NavigationStackRenderState<E>>>,
    identity: u64,
    look: &NavigationBarLook,
    rect: kurbo::Rect,
    env: &Environment,
) -> LiveChromeParts {
    let key = crate::renderer::InteractionKey::for_rc(state, 0);
    state
        .borrow_mut()
        .back_buttons
        .entry(identity)
        .or_insert_with(BackButton::new)
        .ensure(renderer, look, rect, &key, env)
        .clone()
}

/// The stack inputs every page record of one frame shares.
struct PageRecorder<'a, E: crate::text::TextEngine> {
    state: &'a Rc<RefCell<NavigationStackRenderState<E>>>,
    slot_key: &'a crate::renderer::NavigationKey,
    size: LayoutSize,
}

impl<E: crate::text::TextEngine> PageRecorder<'_, E> {
    fn record(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        identity: u64,
        env: &Environment,
        safe_area: Option<SafeAreaLayout>,
        presented: PagePresentation<'_, E>,
    ) -> crate::renderer::navigation_state::NavigationRecordedPage<E> {
        record_navigation_page(
            renderer,
            self.state,
            self.slot_key,
            identity,
            env,
            self.size,
            safe_area,
            presented,
        )
    }
}

/// One matched-geometry transition frame.
struct MatchedFrame {
    id: Id,
    direction: NavigationTransitionDirection,
    progress: f64,
    /// The stack's record space.
    transform: kurbo::Affine,
    paint_bounds: kurbo::Rect,
    active_identity: u64,
}

/// Presents a matched-geometry frame: both pages fade in their page scopes
/// and the element travels between them in its `matched-from`/`matched-to`
/// scopes.
fn present_matched_transition<E: crate::text::TextEngine>(
    renderer: &mut HydrolysisRenderer<E>,
    pages: &PageRecorder<'_, E>,
    page_area: Option<SafeAreaLayout>,
    [(from_identity, from_env), (to_identity, to_env)]: [(u64, &Environment); 2],
    MatchedFrame {
        id,
        direction,
        progress,
        transform,
        paint_bounds,
        active_identity,
    }: MatchedFrame,
) {
    use crate::renderer::interpolate_rect;
    let (from_source, to_source) = match direction {
        NavigationTransitionDirection::Push => (true, false),
        NavigationTransitionDirection::Pop => (false, true),
    };
    let incoming = crate::num_cast::f64_as_f32(progress);
    let fade = |alpha: f32, identity: u64, source: bool| PagePresentation {
        layer: transform,
        alpha,
        clip: Some(paint_bounds),
        clip_space: transform,
        hit: identity == active_identity,
        matched: vec![(source, id)],
        transition: None,
    };
    let from_page = pages.record(
        renderer,
        from_identity,
        from_env,
        page_area.clone(),
        fade(1.0 - incoming, from_identity, from_source),
    );
    let to_page = pages.record(
        renderer,
        to_identity,
        to_env,
        page_area,
        fade(incoming, to_identity, to_source),
    );
    let Some(from_element) = from_page.element(from_source, id) else {
        contract_violation!(
            "navigation zoom source {id:?} is not present in the outgoing page; the pages cross-fade without the zoom"
        );
        return;
    };
    let Some(to_element) = to_page.element(to_source, id) else {
        contract_violation!(
            "navigation zoom destination {id:?} is not present in the incoming page; the pages cross-fade without the zoom"
        );
        return;
    };
    if !(from_element.bounds.width() > 0.0
        && from_element.bounds.height() > 0.0
        && to_element.bounds.width() > 0.0
        && to_element.bounds.height() > 0.0)
    {
        contract_violation!(
            "navigation zoom geometry must have a positive size; the pages cross-fade without the zoom"
        );
        return;
    }
    let target = interpolate_rect(from_element.bounds, to_element.bounds, progress);
    let item = matched_scope_item(id);
    present_matched_element(
        renderer,
        crate::renderer::mount::ScopeKey {
            role: "matched-from",
            item,
        },
        transform,
        from_element,
        target,
        1.0 - incoming,
    );
    present_matched_element(
        renderer,
        crate::renderer::mount::ScopeKey {
            role: "matched-to",
            item,
        },
        transform,
        to_element,
        target,
        incoming,
    );
}

/// Lists a matched element in its own scope (§D.2): the element keeps its
/// structural placement for hit testing while its paint parent moves to the
/// scope, which flies it from its page frame onto `target`.
fn present_matched_element<E: crate::text::TextEngine>(
    renderer: &mut HydrolysisRenderer<E>,
    key: crate::renderer::mount::ScopeKey,
    transform: kurbo::Affine,
    element: &crate::renderer::navigation_state::NavigationMatchedElement<E>,
    target: kurbo::Rect,
    alpha: f32,
) {
    let local = crate::renderer::matched_element_transform(element.bounds, target);
    renderer.open_scope_with(
        key,
        transform * local * element.to_page * element.frame.inverse(),
        alpha,
        Some(&crate::renderer::ScopeClip::Rect(target)),
        transform,
        crate::renderer::mount::ScopeDelta::RECORD_SPACE,
        false,
    );
    let placement = renderer.current_placement();
    element
        .cell
        .placement()
        .set_paint_parent(Some(Rc::clone(&placement)));
    *element.cell.retained().anchor.borrow_mut() = Some(placement);
    renderer.program().push_node(Rc::clone(&element.cell));
    renderer.close_scope();
}

fn matched_scope_item(id: Id) -> u64 {
    use core::hash::{Hash, Hasher};
    let mut hasher = rustc_hash::FxHasher::default();
    id.hash(&mut hasher);
    hasher.finish()
}

type NavigationPresentationFrame<E> = (
    AnyNavigationTransition,
    NavigationTransitionDirection,
    f64,
    NavigationPage,
    NavigationPage,
    Option<Rc<RefCell<dyn PageMotion<E>>>>,
    Option<Rc<RefCell<PagePairTransition<E>>>>,
);

/// One frame of a navigation transition a page root's own declaration
/// drives.
struct PageTransitionFrame {
    transform: kurbo::Affine,
    bounds: kurbo::Rect,
    paint_bounds: kurbo::Rect,
    active_identity: u64,
}

/// Records a transition the moving page's root declares (layout-spec.md
/// §4.5): the stationary page stays put beneath, and the moving page draws
/// above it under its own declaration — inserted on push, removed on pop.
fn present_page_transition<E: crate::text::TextEngine>(
    renderer: &mut HydrolysisRenderer<E>,
    pages: &PageRecorder<'_, E>,
    page_area: Option<SafeAreaLayout>,
    [from, to]: [(u64, &Environment); 2],
    page: &dyn crate::renderer::navigation_state::PageMotion<E>,
    PageTransitionFrame {
        transform,
        bounds,
        paint_bounds,
        active_identity,
    }: PageTransitionFrame,
) {
    let (moving, stationary) = if page.identity() == to.0 {
        (to, from)
    } else {
        (from, to)
    };
    pages.record(
        renderer,
        stationary.0,
        stationary.1,
        page_area.clone(),
        PagePresentation {
            layer: transform,
            alpha: 1.0,
            clip: Some(paint_bounds),
            clip_space: transform,
            hit: stationary.0 == active_identity,
            matched: Vec::new(),
            transition: None,
        },
    );
    let owner = renderer
        .navigation
        .slots
        .get(pages.slot_key)
        .expect("Hydrolysis navigation slot missing during page record")
        .target
        .borrow()
        .upgrade()
        .expect("Hydrolysis navigation slot is bound to its stack's cell");
    let hit = moving.0 == active_identity;
    let paint = page.paint(pages.size, hit, &owner);
    let local = crate::renderer::transition_transform(&paint.properties, bounds);
    pages.record(
        renderer,
        moving.0,
        moving.1,
        page_area,
        PagePresentation {
            layer: transform * local,
            alpha: paint.properties.opacity,
            clip: Some(local.transform_rect_bbox(paint_bounds)),
            clip_space: transform,
            hit,
            matched: Vec::new(),
            transition: Some(&paint),
        },
    );
}

/// Records a pair of core transitions (outgoing removal, incoming insertion)
/// driving both pages of a navigation step with their own `TransitionSpec`
/// timing.
fn present_pair_transition<E: TextEngine>(
    renderer: &mut HydrolysisRenderer<E>,
    pages: &PageRecorder<'_, E>,
    page_area: Option<&SafeAreaLayout>,
    direction: NavigationTransitionDirection,
    [from, to]: [(u64, &Environment); 2],
    pair: &PagePairTransition<E>,
    PageTransitionFrame {
        transform,
        bounds,
        paint_bounds,
        active_identity,
    }: PageTransitionFrame,
) {
    let owner = renderer
        .navigation
        .slots
        .get(pages.slot_key)
        .expect("Hydrolysis navigation slot missing during pair record")
        .target
        .borrow()
        .upgrade()
        .expect("Hydrolysis navigation slot is bound to its stack's cell");
    let paint_size = LayoutSize::new(
        f64_as_f32(paint_bounds.width()),
        f64_as_f32(paint_bounds.height()),
    );
    let from_hit = from.0 == active_identity;
    let to_hit = to.0 == active_identity;
    let outgoing = pair.paint_outgoing(paint_size, from_hit, &owner);
    let incoming = pair.paint_incoming(paint_size, to_hit, &owner);
    let order = match direction {
        NavigationTransitionDirection::Push => {
            [(from, from_hit, &outgoing), (to, to_hit, &incoming)]
        }
        NavigationTransitionDirection::Pop => {
            [(to, to_hit, &incoming), (from, from_hit, &outgoing)]
        }
    };
    for ((identity, env), hit, paint) in order {
        let local = transition_transform(&paint.properties, bounds);
        pages.record(
            renderer,
            identity,
            env,
            page_area.cloned(),
            PagePresentation {
                layer: transform * local,
                alpha: paint.properties.opacity,
                clip: Some(local.transform_rect_bbox(paint_bounds)),
                clip_space: transform,
                hit,
                matched: Vec::new(),
                transition: Some(paint),
            },
        );
    }
}

/// Records two navigation pages under sampled core [`TransitionProperties`]
/// (platform-default motion or an interactive pop scrub).
fn present_properties_transition<E: TextEngine>(
    renderer: &mut HydrolysisRenderer<E>,
    pages: &PageRecorder<'_, E>,
    page_area: Option<&SafeAreaLayout>,
    direction: NavigationTransitionDirection,
    [from, to]: [(u64, &Environment); 2],
    [outgoing, incoming]: [TransitionProperties; 2],
    PageTransitionFrame {
        transform,
        bounds,
        paint_bounds,
        active_identity,
    }: PageTransitionFrame,
) {
    let outgoing = (from.0, from.1, outgoing);
    let incoming = (to.0, to.1, incoming);
    let order = match direction {
        NavigationTransitionDirection::Push => [outgoing, incoming],
        NavigationTransitionDirection::Pop => [incoming, outgoing],
    };
    for (identity, env, properties) in order {
        let local = transition_transform(&properties, bounds);
        pages.record(
            renderer,
            identity,
            env,
            page_area.cloned(),
            PagePresentation {
                layer: transform * local,
                alpha: properties.opacity,
                clip: Some(local.transform_rect_bbox(paint_bounds)),
                clip_space: transform,
                hit: identity == active_identity,
                matched: Vec::new(),
                transition: None,
            },
        );
    }
}

/// Records the pages the stack shows this frame, each in its page scope:
/// the active page alone, or a transition's two pages under their layers.
#[expect(
    clippy::too_many_arguments,
    reason = "the call carries the stack's per-frame presentation inputs"
)]
fn present_navigation_pages<E: TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<NavigationStackRenderState<E>>>,
    slot_key: &crate::renderer::NavigationKey,
    stack_env: &Environment,
    active_identity: u64,
    size: LayoutSize,
    page_area: Option<SafeAreaLayout>,
    motion: crate::theme::NavigationMotion,
    presentation: Option<NavigationPresentationFrame<E>>,
) {
    use crate::renderer::{NavigationPresentation, navigation_presentation};
    let transform = ctx.local;
    let bounds = ctx.bounds;
    // The transition's page clips and the stack's backdrop fill cover the
    // same reach — `chrome_paint_bounds` — so an extended bar surface is
    // never clipped mid-animation. `bounds` stays the scale-centre reference.
    let paint_bounds = ctx.chrome_paint_bounds();
    let theme = ctx.theme();
    let renderer = ctx.renderer_mut();
    let pages = PageRecorder {
        state,
        slot_key,
        size,
    };
    let Some((style, direction, progress, from, to, page, pair)) = presentation else {
        let env = presented_page_env(renderer, slot_key, stack_env, active_identity, Some(&theme));
        pages.record(
            renderer,
            active_identity,
            &env,
            page_area,
            PagePresentation {
                layer: transform,
                alpha: 1.0,
                clip: None,
                clip_space: transform,
                hit: true,
                matched: Vec::new(),
                transition: None,
            },
        );
        return;
    };
    let from_env = presented_page_env(renderer, slot_key, stack_env, from.identity, Some(&theme));
    let to_env = presented_page_env(renderer, slot_key, stack_env, to.identity, Some(&theme));
    let frame = PageTransitionFrame {
        transform,
        bounds,
        paint_bounds,
        active_identity,
    };
    if let Some(page) = page {
        present_page_transition(
            renderer,
            &pages,
            page_area,
            [(from.identity, &from_env), (to.identity, &to_env)],
            &*page.borrow(),
            frame,
        );
        return;
    }
    if let Some(pair) = pair {
        present_pair_transition(
            renderer,
            &pages,
            page_area.as_ref(),
            direction,
            [(from.identity, &from_env), (to.identity, &to_env)],
            &pair.borrow(),
            frame,
        );
        return;
    }
    let dir = layout_direction(stack_env).snapshot();
    let reduce_motion = ReduceMotion::is_reduced(stack_env);
    match navigation_presentation(
        &style,
        motion,
        direction,
        progress,
        paint_bounds.size(),
        dir,
        reduce_motion,
    ) {
        NavigationPresentation::Matched(id) => present_matched_transition(
            renderer,
            &pages,
            page_area,
            [(from.identity, &from_env), (to.identity, &to_env)],
            MatchedFrame {
                id,
                direction,
                progress,
                transform,
                paint_bounds,
                active_identity,
            },
        ),
        NavigationPresentation::Properties { outgoing, incoming } => present_properties_transition(
            renderer,
            &pages,
            page_area.as_ref(),
            direction,
            [(from.identity, &from_env), (to.identity, &to_env)],
            [outgoing, incoming],
            frame,
        ),
    }
}

/// Binds the navigation stack by retained semantic identity and emits the
/// back-button accessibility node when the stack is non-empty. The rendered
/// `Widget`-node path passes its [`RenderContext`]; the semantic emission walk
/// passes `None` — the back button's `Click` pops the stack directly, so it
/// needs no bounds.
pub fn navigation_stack_accessibility<E: crate::text::TextEngine>(
    renderer: &mut crate::renderer::SemanticCore<E>,
    ctx: Option<RenderContext>,
    theme: Option<&Rc<dyn crate::theme::WidgetTheme>>,
    state: &Rc<RefCell<NavigationStackRenderState<E>>>,
    env: &Environment,
) {
    let slot_key = crate::renderer::NavigationKey::for_rc(state);
    let entries = renderer.bind_navigation_entries(&slot_key);
    let depth = entries.borrow().len();
    #[cfg(feature = "accessibility")]
    {
        if depth == 0 {
            return;
        }
        let back_node = back_button_accessibility_node::<E>(env);
        // Direct semantic activation: pop through the slot's controller, the
        // same path the pointer target takes, so `Click` works with no bounds.
        let action_target = renderer
            .navigation
            .slots
            .get(&slot_key)
            .map(|slot| slot.controller.clone())
            .map(|controller| {
                let back_slot_key = slot_key;
                AccessibilityActionTarget::Activate {
                    action: Rc::new(RefCell::new(
                        move |renderer: &mut crate::renderer::SemanticCore<E>,
                              env: &Environment| {
                            // A denied pop is a handled activation whose
                            // outcome is "attempt reported, destination
                            // stays" — `attempt_pop` already fired
                            // `pop_attempted`. `request_pop` runs only when
                            // the destination allows it.
                            if renderer.attempt_navigation_pop(&back_slot_key, env) {
                                controller.request_pop(1);
                            }
                            true
                        },
                    )),
                }
            });
        match ctx {
            Some(ctx) => {
                let Some(theme) = theme else {
                    contract_violation!(
                        "rendered navigation stack accessibility passes the theme; the back button exposes no accessibility node"
                    );
                    return;
                };
                let metrics = navigation_look(theme, env).metrics();
                let back_bounds = navigation_back_button_rect(
                    ctx.bounds(),
                    metrics,
                    layout_direction(env).snapshot(),
                );
                let _ = renderer.register_accessibility_node(
                    back_node,
                    back_bounds,
                    env,
                    action_target,
                );
            }
            None => {
                let _ =
                    renderer.register_accessibility_node_semantic(back_node, env, action_target);
            }
        }
    }
    #[cfg(not(feature = "accessibility"))]
    {
        let _ = (renderer, ctx, theme, depth, env);
    }
}

/// Measures a navigation stack leaf (zero intrinsic, matching the dispatch path).
pub fn measure_navigation_stack_node<E: crate::text::TextEngine>(
    _state: &NavigationStackRenderState<E>,
    _proposal: ProposalSize,
    _hydro: &mut HydroState<E>,
    _env: &Environment,
    _theme: &Rc<dyn crate::theme::WidgetTheme>,
) -> ViewDimensions {
    ViewDimensions::new(LayoutSize::zero())
}

/// Renders a retained navigation stack leaf every flush. Stack accessibility is not
/// render-driven and additionally binds the navigation entries the render consumes,
/// so this node always runs `navigation_stack_accessibility` first (mirroring the
/// dispatch wrapper's `accessibility`-then-`render` order); when the stack is
/// accessibility-hidden it runs that step inside a suppression scope so the entries
/// are still bound while the a11y nodes are suppressed.
pub fn render_navigation_stack_node<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<NavigationStackRenderState<E>>>,
    env: &Environment,
) {
    #[cfg(feature = "accessibility")]
    let hidden = ctx.renderer_mut().is_accessibility_hidden(env);
    #[cfg(feature = "accessibility")]
    if hidden {
        ctx.renderer_mut().push_accessibility_suppression();
    }
    {
        let theme = ctx.theme();
        let render_ctx = ctx.render_context();
        navigation_stack_accessibility(
            ctx.renderer_mut(),
            Some(render_ctx),
            Some(&theme),
            state,
            env,
        );
    }
    #[cfg(feature = "accessibility")]
    if hidden {
        ctx.renderer_mut().pop_accessibility_suppression();
    }
    render_navigation_stack_parts(ctx, state, env);
}

#[expect(
    clippy::too_many_lines,
    reason = "the function drives one continuous scenario through the renderer; splitting it would obscure the sequence"
)]
pub fn render_navigation_stack_parts<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<NavigationStackRenderState<E>>>,
    env: &Environment,
) {
    let transition_style = state.borrow().transition_style.clone();
    let theme = ctx.theme();
    let look = state.borrow_mut().navigation_look(&theme, env);
    let transition_motion = look.motion();
    let metrics = look.metrics();
    let slot_key = crate::renderer::NavigationKey::for_rc(state);
    let entries = ctx.renderer_mut().bind_navigation_entries(&slot_key);

    let mut stack_env = env.clone();
    let controller = ctx
        .renderer_mut()
        .navigation
        .slots
        .get(&slot_key)
        .expect("hydrolysis navigation slot missing")
        .controller
        .clone();
    if let Some(retained_env) = controller.retained_environment() {
        // The retained environment was captured when the stack's subtree was
        // built; the keys it scoped there (the `State<Navigator>` the path
        // wiring installs, anything the caller scoped the stack under) must
        // keep precedence — an enclosing context must not be able to shadow
        // the stack's own navigator. The live render environment carries
        // whatever the current flush injects — the compact split's
        // `NavigationLeadingReserve` is one — so it supplies the keys the
        // retained scope lacks. Replaying the retained overlays on top of the
        // live environment gives exactly that precedence, for every depth
        // and for path-backed and plain stacks alike.
        stack_env = retained_env.layered_on(env);
    }
    stack_env.insert(State(controller));

    if let Some(root_state) = state.borrow_mut().resolve_root(&stack_env) {
        ctx.renderer_mut()
            .install_navigation_root_state(&slot_key, root_state);
    }

    let depth = entries.borrow().len();
    let active_identity = if depth == 0 {
        0
    } else {
        navigation_entry_identity(&entries, depth - 1)
    };
    let local_env = presented_page_env(
        ctx.renderer_mut(),
        &slot_key,
        &stack_env,
        active_identity,
        Some(&theme),
    );

    // Pages are recorded in their own local space and replayed at the stack's
    // transform; the hit targets and accessibility bounds a page registers
    // while it records are live, so they anchor at the stack's placement —
    // the inactive ones under their unhittable scope, which gates them out.
    let page_size = LayoutSize::new(
        crate::num_cast::f64_as_f32(ctx.bounds.width()),
        crate::num_cast::f64_as_f32(ctx.bounds.height()),
    );
    // A captured page is chrome-hosted content: it inherits the stack's
    // boundaries, so a scroll surface inside a page extends to the window
    // edge on the edges it touches and `.ignore_safe_area` inside releases
    // there.
    let page_area = ctx.content_area_for(ctx.bounds);
    let background = state.borrow().background();
    let background = Paint::Solid(ctx.renderer_mut().read_signal(&background));
    let transform = ctx.local;
    // §7.1 "Chrome": the stack's backdrop paints what the pages paint —
    // `chrome_paint_bounds`, the same reach the transition page clips
    // cover — so a bar surface extended to the window edge never lands on
    // the window background.
    let paint_bounds = ctx.chrome_paint_bounds();
    ctx.renderer_mut().scene_mut().fill_paint(
        peniko::Fill::NonZero,
        transform,
        background,
        &paint_bounds,
    );

    let navigation_change =
        ctx.renderer_mut()
            .apply_navigation_events(&slot_key, active_identity, &local_env);

    ctx.renderer_mut()
        .activate_navigation_root_if_needed(&slot_key, &local_env);

    let active_page = crate::renderer::navigation_state::NavigationPage {
        identity: active_identity,
    };

    let now = ctx.renderer_mut().frame_instant();
    // The moving page — arriving on a push, leaving on a pop — owns the
    // motion. A declaration on its root replaces the stack style for this
    // transaction (layout-spec.md §4.5); the page is built first, because a
    // pushed page has not recorded yet.
    let page_transition = navigation_change.and_then(|(previous_identity, previous_depth)| {
        let moving = if depth >= previous_depth {
            active_identity
        } else {
            previous_identity
        };
        let theme = ctx.theme();
        moving_page_transition(
            ctx.renderer_mut(),
            state,
            &slot_key,
            &stack_env,
            moving,
            &theme,
        )
        .map(|spec| (moving, spec))
    });
    let (transition_frame, complete_transaction) = {
        let slot = ctx
            .renderer_mut()
            .navigation
            .slots
            .get_mut(&slot_key)
            .expect("hydrolysis navigation slot missing");
        if let Some((previous_identity, previous_depth)) = navigation_change {
            let skip_transition = slot.skip_next_pop_transition && depth < previous_depth;
            slot.skip_next_pop_transition = false;
            let direction = if depth >= previous_depth {
                NavigationTransitionDirection::Push
            } else {
                NavigationTransitionDirection::Pop
            };
            let moving_identity = if direction == NavigationTransitionDirection::Push {
                active_identity
            } else {
                previous_identity
            };
            let style = declared_navigation_transition(slot, moving_identity)
                .unwrap_or_else(|| transition_style.clone());
            if skip_transition
                || (style.retained() == RetainedNavigationTransition::None
                    && page_transition.is_none())
            {
                slot.transition = None;
            } else {
                let from_page = NavigationPage {
                    identity: previous_identity,
                };
                let style_uses_pair = style.retained() == RetainedNavigationTransition::Transitions;
                let pair_specs = (page_transition.is_none() && style_uses_pair)
                    .then(|| style.transitions(direction));
                let transition = NavigationTransitionState::new(
                    style,
                    direction,
                    from_page,
                    active_page.clone(),
                    now,
                    transition_motion.transition_duration,
                );
                slot.transition = Some(if let Some((moving, spec)) = &page_transition {
                    transition.with_page(PageTransition::start(
                        *moving, spec, direction, &local_env, now,
                    ))
                } else if let Some(specs) = &pair_specs {
                    transition.with_pair(PagePairTransition::start(specs, &local_env, now))
                } else {
                    transition
                });
            }
            slot.last_depth = depth;
        } else {
            if let Some(page) = slot
                .transition
                .as_ref()
                .and_then(|transition| transition.page.as_ref())
            {
                page.borrow_mut().advance(now);
            }
            if let Some(pair) = slot
                .transition
                .as_ref()
                .and_then(|transition| transition.pair.as_ref())
            {
                pair.borrow_mut().advance(now);
            }
            if slot
                .transition
                .as_ref()
                .is_some_and(|transition| !transition.is_active(now))
            {
                slot.transition = None;
            }
        }
        let frame = slot.transition.as_ref().map(|transition| {
            (
                transition.style.clone(),
                transition.direction,
                transition.eased_progress(now, transition_motion),
                transition.from_page.clone(),
                transition.to_page.clone(),
                transition.page.clone().map(|page| {
                    page as Rc<RefCell<dyn crate::renderer::navigation_state::PageMotion<E>>>
                }),
                transition.pair.clone(),
            )
        });
        slot.last_page = Some(active_page.clone());
        let complete = slot.transition.is_none() && slot.pending_transaction_id.is_some();
        (frame, complete)
    };

    if complete_transaction {
        ctx.renderer_mut()
            .complete_navigation_transaction(&slot_key, &local_env);
    }

    // An interactive pop drives what the departing page declares, in the
    // same precedence a programmatic pop resolves: its root's transition,
    // then its navigation transition, then the stack style — the gesture
    // supplies the progress in place of the clock.
    let departing = ctx
        .renderer_mut()
        .navigation
        .slots
        .get(&slot_key)
        .expect("Hydrolysis navigation slot missing")
        .interactive_pop
        .as_ref()
        .map(|interactive| interactive.from_page.identity);
    let departing_page_transition = departing.and_then(|identity| {
        let theme = ctx.theme();
        moving_page_transition(
            ctx.renderer_mut(),
            state,
            &slot_key,
            &stack_env,
            identity,
            &theme,
        )
    });
    let interactive_frame = {
        let slot = ctx
            .renderer_mut()
            .navigation
            .slots
            .get_mut(&slot_key)
            .expect("Hydrolysis navigation slot missing");
        let declared =
            departing.and_then(|identity| declared_navigation_transition(slot, identity));
        slot.interactive_pop.as_mut().map(|interactive| {
            let (progress, completed, cancelled) = interactive.sample(now, transition_motion);
            let page = departing_page_transition.as_ref().map(|spec| {
                interactive.page_motion(spec, &local_env, now)
                    as Rc<RefCell<dyn crate::renderer::navigation_state::PageMotion<E>>>
            });
            (
                (completed, cancelled),
                (
                    declared.unwrap_or_else(|| transition_style.clone()),
                    NavigationTransitionDirection::Pop,
                    progress,
                    interactive.from_page.clone(),
                    interactive.to_page.clone(),
                    page,
                    None,
                ),
            )
        })
    };

    let (interactive_end, interactive_presentation) = interactive_frame.unzip();
    let presentation = interactive_presentation.or(transition_frame);
    present_navigation_pages(
        ctx,
        state,
        &slot_key,
        &stack_env,
        active_identity,
        page_size,
        page_area,
        transition_motion,
        presentation,
    );
    {
        let retained: std::collections::BTreeSet<u64> = {
            let renderer = ctx.renderer_mut();
            let slot = renderer
                .navigation
                .slots
                .get(&slot_key)
                .expect("Hydrolysis navigation slot missing");
            let entries = slot.entries.borrow();
            let pending_removed = slot.pending_removed.borrow();
            entries
                .iter()
                .chain(pending_removed.iter())
                .map(|entry| entry.identity)
                .collect()
        };
        state
            .borrow_mut()
            .back_buttons
            .retain(|identity, _| retained.contains(identity));
    }
    if let Some((completed, cancelled)) = interactive_end {
        if completed || cancelled {
            let slot = ctx
                .renderer_mut()
                .navigation
                .slots
                .get_mut(&slot_key)
                .expect("Hydrolysis navigation slot missing");
            slot.interactive_pop = None;
            if completed {
                slot.skip_next_pop_transition = true;
            }
        }
        if completed {
            let controller = ctx
                .renderer_mut()
                .navigation
                .slots
                .get(&slot_key)
                .expect("Hydrolysis navigation slot missing")
                .controller
                .clone();
            controller.request_pop(1);
        }
    }

    if depth == 0 {
        return;
    }

    let previous_identity = if depth == 1 {
        0
    } else {
        navigation_entry_identity(&entries, depth - 2)
    };
    let previous_page = crate::renderer::navigation_state::NavigationPage {
        identity: previous_identity,
    };

    let direction = layout_direction(env).snapshot();
    let back_button_size = f64::from(metrics.back_button_size);
    let edge_rect = if direction.is_right_to_left() {
        kurbo::Rect::new(
            (ctx.bounds.x1 - back_button_size).max(ctx.bounds.x0),
            ctx.bounds.y0,
            ctx.bounds.x1,
            ctx.bounds.y1,
        )
    } else {
        kurbo::Rect::new(
            ctx.bounds.x0,
            ctx.bounds.y0,
            (ctx.bounds.x0 + back_button_size).min(ctx.bounds.x1),
            ctx.bounds.y1,
        )
    };
    // The edge-gesture point lands in window space and `edge_rect` is
    // node-local: resolve the inverse through the region's live placement
    // at invoke time — a mid-transition re-record leaves the recorded
    // transform stale.
    let placement = ctx.renderer_mut().current_placement();
    let active_page_for_gesture = active_page;
    let previous_page_for_gesture = previous_page;
    let navigation_width = ctx.bounds.width();
    let drag_slot_key = slot_key.clone();
    let back_from_page = active_page_for_gesture.clone();
    let back_to_page = previous_page_for_gesture.clone();
    let controller = ctx
        .renderer_mut()
        .navigation
        .slots
        .get(&slot_key)
        .expect("Hydrolysis navigation slot missing")
        .controller
        .clone();
    ctx.renderer_mut()
        .register_pointer_drag_target(edge_rect, move |renderer, point, pop_env| {
            let point = placement.resolved_transform(true).inverse() * point;
            let Some(starting) = renderer
                .navigation
                .slots
                .get(&drag_slot_key)
                .map(|slot| slot.interactive_pop.is_none())
            else {
                contract_violation!(
                    "Hydrolysis navigation slot missing during an edge drag; the drag is ignored"
                );
                return false;
            };
            if starting {
                if !renderer.attempt_navigation_pop(&drag_slot_key, pop_env) {
                    return false;
                }
                let Some(slot) = renderer.navigation.slots.get_mut(&drag_slot_key) else {
                    contract_violation!(
                        "Hydrolysis navigation slot missing during an edge drag; the drag is ignored"
                    );
                    return false;
                };
                slot.transition = None;
                slot.interactive_pop = Some(
                    crate::renderer::navigation_state::NavigationInteractivePop::new(
                        point.x,
                        navigation_width,
                        direction,
                        active_page_for_gesture.clone(),
                        previous_page_for_gesture.clone(),
                    ),
                );
                return true;
            }
            let Some(interactive) = renderer
                .navigation
                .slots
                .get_mut(&drag_slot_key)
                .and_then(|slot| slot.interactive_pop.as_mut())
            else {
                contract_violation!(
                    "Hydrolysis interactive pop must exist while dragging; the drag is ignored"
                );
                return false;
            };
            interactive.update(point.x)
        });
    ctx.renderer_mut().register_back_target(
        crate::renderer::navigation_state::NavigationBackTarget {
            owner: std::rc::Weak::new(),
            slot_key: slot_key.clone(),
            width: navigation_width,
            from_page: back_from_page,
            to_page: back_to_page,
            controller: controller.clone(),
        },
    );

    let back_button_rect = navigation_back_button_rect(ctx.bounds, metrics, direction);
    // The page's own record built the chrome in its page space; the hit
    // target lies in this node's space.
    let back_parts = state
        .borrow()
        .back_buttons
        .get(&active_identity)
        .and_then(|button| button.parts.clone());
    let (back_hit_rect, back_press_slot) = bind_back_button(
        ctx.renderer_mut(),
        &look,
        back_button_rect,
        crate::renderer::InteractionKey::for_rc(state, 0),
        env,
        back_parts.as_ref(),
    );
    let back_slot_key = slot_key;
    ctx.renderer_mut().register_interactive_pointer_target(
        back_hit_rect,
        back_press_slot,
        move |renderer, _point, pop_env| {
            if !renderer.attempt_navigation_pop(&back_slot_key, pop_env) {
                return false;
            }
            controller.request_pop(1);
            true
        },
    );
}

/// Emits a retained navigation view's accessibility nodes for the semantic
/// walk: the bar, title, and subtitle nodes `navigation_view_accessibility`
/// registers, then the sub-views that flush unsuppressed in the rendered path —
/// toolbar items, the search field, and the screen content. The title and
/// subtitle sub-views flush under suppression (their semantics live on the
/// bar's own nodes), so they emit nothing here.
#[cfg(feature = "accessibility")]
#[cfg(hydrolysis_cherenkov)]
pub fn emit_navigation_view_accessibility<E: crate::text::TextEngine>(
    renderer: &mut crate::renderer::SemanticCore<E>,
    state: &Rc<RefCell<NavigationViewRenderState<E>>>,
    env: &Environment,
) {
    if renderer.is_accessibility_hidden(env) {
        return;
    }
    let mut state = state.borrow_mut();
    let (hidden_signal, display_mode) = (state.hidden.clone(), state.display_mode);
    navigation_view_accessibility(
        renderer,
        None,
        None,
        &hidden_signal,
        display_mode,
        &state,
        env,
    );
    for item in &mut state.leading {
        if item.is_visible_semantic(renderer) {
            item.subview.emit_accessibility(renderer, env);
        }
    }
    for item in &mut state.principal {
        if item.is_visible_semantic(renderer) {
            item.subview.emit_accessibility(renderer, env);
        }
    }
    for item in &mut state.trailing {
        if item.is_visible_semantic(renderer) {
            item.subview.emit_accessibility(renderer, env);
        }
    }
    for item in &mut state.bottom {
        if item.is_visible_semantic(renderer) {
            item.subview.emit_accessibility(renderer, env);
        }
    }
    if let Some(field) = state.search_field.as_mut() {
        field.emit_accessibility(renderer, env);
    }
    state.content.emit_accessibility(renderer, env);
}

/// Emits a retained navigation split's accessibility nodes for the semantic
/// walk — the panes the platform presents, and only those. Expanded, the
/// sidebar (unless a three-column split hides it), the selected content, and
/// the selected detail or placeholder emit. Collapsed, only the frontmost pane emits, with the back button that
/// presents the pane beneath it — the shape `render_compact_split` produces
/// by placing a single pane. A pane that is never emitted stays unplaced, so
/// its subtree retires and never reaches the accessibility tree, exactly as
/// in the rendered path.
#[cfg(feature = "accessibility")]
#[cfg(hydrolysis_cherenkov)]
pub fn emit_navigation_split_accessibility<E: crate::text::TextEngine>(
    renderer: &mut crate::renderer::SemanticCore<E>,
    state: &Rc<RefCell<NavigationSplitRenderState<E>>>,
    env: &Environment,
) {
    if renderer.is_accessibility_hidden(env) {
        return;
    }
    let (selection, compact, show_all) = {
        let state = state.borrow();
        let three_column = state.is_three_column();
        let visibility = renderer.read_signal(&state.visibility);
        let primary_selection = renderer.read_signal(&state.primary_selection);
        let secondary_binding = state.secondary_selection.clone();
        let secondary_selection = secondary_binding
            .as_ref()
            .and_then(|binding| renderer.read_signal(binding));
        // The rendered path resolves the mode from the split's laid-out
        // width; the semantic walk has no layout, so the declared window
        // frame stands in — a root split reads identically either way.
        let desired_column_width = resolved_split_column_width(state.column_width, state.style);
        let width = Some(renderer.window_frame().width());
        (
            CompactSplitSelection {
                primary: primary_selection,
                secondary: secondary_selection,
                primary_binding: state.primary_selection.clone(),
                secondary_binding,
                three_column,
            },
            split_collapses(three_column, desired_column_width, visibility, width),
            split_shows_all_columns(three_column, desired_column_width, visibility, width),
        )
    };
    let mut state = state.borrow_mut();
    if compact {
        let (front, back_binding) = compact_split_front(&selection);
        // The back node precedes the front pane's nodes in the tree, the
        // same order the rendered path registers it in.
        if let Some(back_binding) = back_binding {
            let _ = renderer.register_accessibility_node_semantic(
                back_button_accessibility_node::<E>(env),
                env,
                Some(split_back_action_target(back_binding)),
            );
        }
        match front {
            CompactSplitFront::Detail(selected) => {
                state.ensure_detail(selected, true, renderer, env);
                state
                    .detail
                    .as_mut()
                    .expect("selected split detail must be retained")
                    .2
                    .emit_accessibility(renderer, env);
            }
            CompactSplitFront::Content(selected) => {
                state.ensure_content(selected, true, renderer, env);
                state
                    .content
                    .as_mut()
                    .expect("selected split content must be retained")
                    .2
                    .emit_accessibility(renderer, env);
            }
            CompactSplitFront::Sidebar => {
                state.primary.emit_accessibility(renderer, env);
            }
        }
        return;
    }
    // A three-column split that does not show every column hides its
    // sidebar, exactly as the rendered path leaves it unplaced.
    if show_all {
        state.primary.emit_accessibility(renderer, env);
    }
    // The middle column exists only on a three-column split; a two-column
    // split's primary selection drives the detail column, exactly as the
    // rendered path routes it.
    if state.is_three_column()
        && let Some(selected) = selection.primary
    {
        state.ensure_content(selected, false, renderer, env);
        state
            .content
            .as_mut()
            .expect("selected split content must be retained")
            .2
            .emit_accessibility(renderer, env);
    }
    let detail_selection = if state.is_three_column() {
        selection.secondary
    } else {
        selection.primary
    };
    if let Some(selected) = detail_selection {
        state.ensure_detail(selected, false, renderer, env);
        state
            .detail
            .as_mut()
            .expect("selected split detail must be retained")
            .2
            .emit_accessibility(renderer, env);
    } else {
        state.placeholder.emit_accessibility(renderer, env);
    }
}

/// Emits a retained navigation stack's accessibility nodes for the semantic
/// walk: the back button `navigation_stack_accessibility` registers (which
/// also binds the slot's entries), then the active page's subtree — the root
/// when the stack is empty, the topmost pushed destination otherwise.
/// Transition scenes are presentation and emit nothing.
#[cfg(feature = "accessibility")]
#[cfg(hydrolysis_cherenkov)]
pub fn emit_navigation_stack_accessibility<E: crate::text::TextEngine>(
    renderer: &mut crate::renderer::SemanticCore<E>,
    state: &Rc<RefCell<NavigationStackRenderState<E>>>,
    env: &Environment,
) {
    let hidden = renderer.is_accessibility_hidden(env);
    if hidden {
        renderer.push_accessibility_suppression();
    }
    navigation_stack_accessibility(renderer, None, None, state, env);
    let slot_key = crate::renderer::NavigationKey::for_rc(state);
    let entries = renderer.bind_navigation_entries(&slot_key);
    let mut local_env = env.clone();
    let controller = renderer
        .navigation
        .slots
        .get(&slot_key)
        .expect("hydrolysis navigation slot missing")
        .controller
        .clone();
    if let Some(retained_env) = controller.retained_environment() {
        // Same merge as the render path: stack-scoped keys keep precedence,
        // keys injected for this walk (e.g. `NavigationLeadingReserve`) fill
        // the gaps.
        local_env = retained_env.layered_on(&local_env);
    }
    local_env.insert(State(controller));
    if let Some(root_state) = state.borrow_mut().resolve_root(&local_env) {
        renderer.install_navigation_root_state(&slot_key, root_state);
    }
    let depth = entries.borrow().len();
    let active_identity = if depth == 0 {
        ROOT_NAVIGATION_IDENTITY
    } else {
        navigation_entry_identity(&entries, depth - 1)
    };
    let page_env = presented_page_env(renderer, &slot_key, &local_env, active_identity, None);
    renderer.apply_navigation_events(&slot_key, active_identity, &page_env);
    renderer.activate_navigation_root_if_needed(&slot_key, &page_env);
    // A semantic emit completes the transaction in place — there is no
    // scene transition to await, so `popped`/`appeared` and the controller
    // acknowledgement fire with the emit that shows the result.
    renderer.complete_navigation_transaction(&slot_key, &page_env);
    if depth == 0 {
        state
            .borrow_mut()
            .root_mut()
            .emit_accessibility(renderer, &page_env);
    } else {
        let mut entries = entries.borrow_mut();
        let entry = entries
            .iter_mut()
            .find(|entry| entry.identity == active_identity)
            .unwrap_or_else(|| {
                panic!("Hydrolysis navigation entry identity {active_identity} is not retained")
            });
        entry.content.emit_accessibility(renderer, &page_env);
    }
    if hidden {
        renderer.pop_accessibility_suppression();
    }
}
#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::resolved_split_column_width;
    use crate::HeadlessRuntime;
    use crate::renderer::tests::{MinimalTestTheme, test_environment};
    use kurbo::Point;
    use nami::Binding;
    use waterui_backend_core::navigation::{
        ColumnWidth, NavigationPath, NavigationSplitStyle, NavigationSplitView, NavigationStack,
        NavigationView,
    };
    use waterui_core::handler::AnyViewBuilder;
    use waterui_text::text;

    /// The sidebar's width is a policy of the split style, not of the column
    /// constraints alone: a detail-first layout squeezes the sidebar to its
    /// minimum so the detail column gets the remaining space, while the
    /// balanced styles honour the author's ideal.
    #[test]
    fn prominent_detail_squeezes_the_sidebar_to_its_minimum() {
        let width = ColumnWidth::new(180.0, 260.0, 400.0);

        approx::assert_relative_eq!(
            resolved_split_column_width(width, NavigationSplitStyle::ProminentDetail),
            180.0
        );
        for balanced in [
            NavigationSplitStyle::Automatic,
            NavigationSplitStyle::Balanced,
        ] {
            approx::assert_relative_eq!(resolved_split_column_width(width, balanced), 260.0);
        }
    }

    /// Column constraints that leave no room to choose must resolve the same way
    /// under every style, so a fixed-width sidebar cannot drift between them.
    #[test]
    fn a_fixed_width_sidebar_resolves_identically_under_every_style() {
        let fixed = ColumnWidth::new(240.0, 240.0, 240.0);

        for style in [
            NavigationSplitStyle::Automatic,
            NavigationSplitStyle::Balanced,
            NavigationSplitStyle::ProminentDetail,
        ] {
            approx::assert_relative_eq!(resolved_split_column_width(fixed, style), 240.0);
        }
    }

    /// `NavigationLeadingReserve` is the leftmost x the bar title may paint at
    /// while the back chevron is up: `back_button_size + title_leading_inset`.
    const LEADING_RESERVE: f64 = 40.0 + 16.0;

    /// The minimum painted x of every glyph in the frame — the position the
    /// renderer actually put the ink at, not the layout the a11y tree reports.
    fn painted_text_leading_edge(runtime: &HeadlessRuntime) -> f64 {
        let renderer = runtime.renderer();
        let mut leftmost = f64::INFINITY;
        for recording in std::iter::once(&renderer.painted_scene()) {
            for (transform, glyphs) in recording.glyph_runs() {
                for glyph in glyphs {
                    let point = transform * Point::new(f64::from(glyph.x), f64::from(glyph.y));
                    leftmost = leftmost.min(point.x);
                }
            }
        }
        leftmost
    }

    fn pump_until_settled(runtime: &mut HeadlessRuntime) {
        for _ in 0..64 {
            let _ = runtime.pump_at(true, Instant::now());
            if runtime.is_settled() {
                break;
            }
        }
    }

    /// A compact split draws its own chevron over the pushed pane and injects
    /// `NavigationLeadingReserve` so the pushed page's title paints after it.
    /// A path-backed sidebar `NavigationStack` snapshots its environment into
    /// `retain_environment` before the split injects that key, and
    /// `render_navigation_stack_parts` then installs the snapshot wholesale —
    /// dropping the reserve (water-rs/hydrolysis#325). The painted title must
    /// start at or after the reserve, matching where layout and accessibility
    /// already put it.
    #[test]
    fn compact_split_pushed_title_paints_after_the_leading_reserve() {
        // The detail pane is built at prepare time under the split's ambient
        // environment — before the compact style injects the reserve — so a
        // selection made after the first frame exercises exactly the stale-env
        // path watergram hits when a chat opens.
        let selection = Binding::container(Some(1_i64));
        let path = NavigationPath::<i64>::new();
        path.push(9);
        let sel = selection.clone();
        let mut runtime = HeadlessRuntime::new_for_tests(
            test_environment(),
            AnyViewBuilder::new(move || {
                let path = path.clone();
                waterui_core::AnyView::new(NavigationSplitView::new(
                    &sel,
                    move || {
                        NavigationStack::with_path(
                            path.clone(),
                            NavigationView::new("Chats", text("")),
                        )
                        .destination(|route: i64| {
                            NavigationView::new(format!("Chat {route}"), text(""))
                        })
                    },
                    |id: i64| NavigationView::new(format!("Chat {id}"), text("")),
                ))
            }),
            600,
            800,
            MinimalTestTheme::default(),
        );
        pump_until_settled(&mut runtime);
        selection.set(Some(7));
        pump_until_settled(&mut runtime);

        let leading_edge = painted_text_leading_edge(&runtime);
        assert!(
            leading_edge.is_finite() && leading_edge >= LEADING_RESERVE,
            "pushed title paints under the back chevron at {leading_edge} \
             (reserve is {LEADING_RESERVE})"
        );
    }

    /// A pop's departing entry has already moved to `pending_removed` when
    /// its cached scene is validated, and that scene was recorded under the
    /// departing page's own env — a pushed page's reserve — not the new
    /// top's. Popping to root must replay it, not invalidate the cache and
    /// panic re-recording a page `entries` no longer lists
    /// (water-rs/hydrolysis#325).
    #[test]
    fn pop_to_root_replays_the_departing_scene() {
        let path = NavigationPath::<i64>::new();
        let builder_path = path.clone();
        let mut runtime = HeadlessRuntime::new_for_tests(
            test_environment(),
            AnyViewBuilder::new(move || {
                let path = builder_path.clone();
                waterui_core::AnyView::new(
                    NavigationStack::with_path(path, NavigationView::new("Root", text("")))
                        .destination(|route: i64| {
                            NavigationView::new(format!("Page {route}"), text(""))
                        }),
                )
            }),
            600,
            800,
            MinimalTestTheme::default(),
        );
        pump_until_settled(&mut runtime);
        path.push(7);
        pump_until_settled(&mut runtime);
        path.push(8);
        pump_until_settled(&mut runtime);

        // Pop through depth 1, then to root. The first pop proves the
        // transition replays the departing scene; the second exercises the
        // reserve gate under the root's reserve-less env.
        let _ = path.pop();
        let _ = runtime.pump_at(true, Instant::now());
        assert!(
            runtime
                .renderer()
                .navigation
                .slots
                .values()
                .any(|slot| slot.transition.is_some()),
            "pop must install a transition replaying the departing scene"
        );
        pump_until_settled(&mut runtime);
        let _ = path.pop();
        // Drive the frame clock forward past the transition duration instead
        // of waiting on real time.
        let mut instant = Instant::now();
        for _ in 0..64 {
            instant += Duration::from_millis(500);
            let _ = runtime.pump_at(true, instant);
            if runtime.is_settled() {
                break;
            }
        }
        assert!(runtime.is_settled());
    }
}
