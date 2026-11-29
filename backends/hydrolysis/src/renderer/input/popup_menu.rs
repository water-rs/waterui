// glob import of the module vocabulary — the renderer internals are designed to be used wholesale
#[allow(clippy::wildcard_imports)]
use super::*;
#[cfg(feature = "menu")]
use crate::num_cast::f64_as_f32;
use crate::renderer::WindowId;
#[cfg(feature = "menu")]
use crate::text::TextEngine;
#[cfg(feature = "menu")]
use crate::theme::{MenuLayout, MenuLook, MenuPresentationMotion, MenuSpec, WidgetTheme};
use crate::time::Instant;
#[cfg(feature = "menu")]
use crate::widgets::controls::button::{ListRowChrome, MenuRowChrome, menu_row_font};
#[cfg(any(feature = "menu", feature = "color-picker"))]
use core::mem::take;
#[cfg(feature = "date-picker")]
use core::ops::RangeInclusive;
#[cfg(any(feature = "menu", feature = "color-picker"))]
use core::time::Duration;
#[cfg(any(feature = "menu", feature = "color-picker"))]
use nami::Signal;
#[cfg(feature = "date-picker")]
use waterui_backend_core::form::Calendar;
#[cfg(any(feature = "picker", feature = "color-picker", feature = "date-picker"))]
use waterui_controls::button;
#[cfg(any(feature = "menu", feature = "color-picker"))]
use waterui_controls::button::ButtonStyle;
#[cfg(feature = "menu")]
use waterui_controls::menu::Shortcut;
#[cfg(feature = "menu")]
use waterui_controls::theme::color::DisabledForeground;
#[cfg(feature = "date-picker")]
use waterui_controls::{Stepper, label::TitleLabel, stepper::stepper};
#[cfg(feature = "date-picker")]
use waterui_core::Computed;
#[cfg(any(feature = "menu", feature = "color-picker"))]
use waterui_core::Error;
#[cfg(any(feature = "menu", feature = "color-picker"))]
use waterui_core::extract::{ExtractionState, Extractor};
#[cfg(feature = "picker")]
use waterui_core::id::Id;
#[cfg(any(feature = "menu", feature = "color-picker"))]
use waterui_core::metadata::Metadata;
#[cfg(feature = "menu")]
use waterui_core::metadata::MetadataKey;
#[cfg(feature = "menu")]
use waterui_core::{OneOf2, OneOf3};
#[cfg(any(feature = "menu", feature = "color-picker"))]
use waterui_core::{SignalExt as _, contract_violation};
#[cfg(feature = "date-picker")]
use waterui_form::picker::date::{Date, DatePickerType, DateTime};
#[cfg(feature = "menu")]
use waterui_layout::alignment::Leading;
#[cfg(any(feature = "menu", feature = "color-picker"))]
use waterui_layout::{frame::Frame, padding::EdgeInsets};
#[cfg(feature = "menu")]
use waterui_layout::{
    spacer::spacer,
    stack::{hstack, vstack},
};
#[cfg(any(feature = "color-picker", feature = "date-picker"))]
use waterui_shape::CornerRadius;
#[cfg(feature = "menu")]
use waterui_text::{font::Font, text as text_view};

/// The theme's [`MenuLook`] for a menu laid out in `env`'s direction: the one
/// look every menu presentation — the picker popup, the text context menu
/// and the popup window of a menu button — measures and draws from.
#[cfg(feature = "menu")]
pub fn menu_look(theme: &Rc<dyn crate::theme::WidgetTheme>, env: &Environment) -> MenuLook {
    theme.menu(
        &MenuSpec::new(waterui_core::layout::layout_direction(env).snapshot()),
        env,
    )
}

/// Backend-private presentation service for transient popup windows.
///
/// Keeping popup presentation separate from application windows lets
/// the desktop runner mount menus without activating them while ordinary
/// application windows retain their normal focus behavior.
#[cfg(any(feature = "menu", feature = "color-picker"))]
pub struct PopupWindowManager<E: crate::text::TextEngine>(
    Rc<dyn Fn(crate::runner::window::RootWindow<E>)>,
);

#[cfg(any(feature = "menu", feature = "color-picker"))]
impl<E: crate::text::TextEngine> Clone for PopupWindowManager<E> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

#[cfg(any(feature = "menu", feature = "color-picker"))]
impl<E: crate::text::TextEngine> PopupWindowManager<E> {
    #[cfg(hydrolysis_winit)]
    pub(crate) fn new(show: impl Fn(crate::runner::window::RootWindow<E>) + 'static) -> Self {
        Self(Rc::new(show))
    }

    pub(crate) const fn from_opener(
        opener: Rc<dyn Fn(crate::runner::window::RootWindow<E>)>,
    ) -> Self {
        Self(opener)
    }

    /// Mounts `window` re-rooted in `env` — the environment of the view that
    /// opened the popup (water-rs/hydrolysis#140), so its `.state(&value)`
    /// and `.with(...)` overlays reach the item actions' extractors exactly
    /// as they do for inline views.
    pub(crate) fn show<C: ViewBuilder, T: waterui_backend_core::window::WindowToolbar>(
        &self,
        window: Window<C, T>,
        env: &Environment,
    ) {
        (self.0)(crate::runner::window::root_window(
            window_in_opening_environment(window, env),
            env,
        ));
    }
}

/// Rebuilds `window`'s content inside `env` wholesale: the retained tree the
/// runner captures for the popup then inherits the opening view's
/// environment — `.state(&value)`, themes, `.with(...)` values — instead of
/// the runtime's bare root. `Metadata<Environment>` replaces the environment
/// for the subtree it wraps, so values the popup itself pushes (`.with(...)`,
/// `.state(&...)` inside its own content) still layer on top. The popup's
/// frame origin becomes the subtree's `HydrolysisWindowOrigin`, the same
/// value the input dispatcher installs for a root window, so a nested popup
/// opened from this window anchors to it.
#[cfg(any(feature = "menu", feature = "color-picker"))]
pub fn window_in_opening_environment<C: ViewBuilder, T>(
    window: Window<C, T>,
    env: &Environment,
) -> Window<impl ViewBuilder<Output = Metadata<Environment, C::Output>>, T> {
    let frame = window.current_frame();
    let content_env = env.extending(HydrolysisWindowOrigin {
        x: frame.x(),
        y: frame.y(),
    });
    window.map_content(move |content| move || Metadata::new(content.build(), content_env.clone()))
}

#[cfg(feature = "menu")]
pub type ContextMenuPresenter<E> = fn(
    &mut HydrolysisRenderer<E>,
    Vec<PopupMenuNode>,
    Option<&ContextMenuTarget<E>>,
    LayoutPoint,
    &Environment,
    bool,
) -> bool;

#[cfg(feature = "menu")]
pub struct ContextMenuTarget<E: crate::text::TextEngine> {
    pub(crate) bounds: kurbo::Rect,
    /// The node cell that registered the target.
    pub(crate) owner: std::rc::Weak<crate::renderer::NodeCell<E>>,
    pub(crate) depth: usize,
    pub(crate) order: usize,
    pub(crate) items: nami::Computed<Vec<ResolvedMenuItem<HeldChild<E>>>>,
    /// The environment of the view that declared the menu — its popup opens
    /// inside it, so `.state(&value)` overlays reach the item actions.
    pub(crate) env: Environment,
    /// The accessory's dismiss-request counter: every change closes the open
    /// menu (water-rs/hydrolysis#200, water-rs/waterui#1245).
    pub(crate) dismiss_requests: nami::Computed<i32>,
    /// The view the owning node lends the open presentation to lift over the
    /// dimmed backdrop at `bounds`; `None` content means the source view stays
    /// lit through the backdrop's hole instead.
    pub(crate) preview: Rc<RefCell<Option<RetainedSubview<E>>>>,
    /// The interactive accessory the owning node lends the open presentation
    /// to anchor to the lifted preview. Returned to the slot on close.
    pub accessory: Rc<RefCell<Option<RetainedSubview<E>>>>,
    /// Popup presenter attached by `NativeBackend::context_menu`.
    pub(crate) present: ContextMenuPresenter<E>,
}

#[derive(Clone)]
#[cfg(feature = "menu")]
pub enum PopupMenuNode {
    Command {
        semantic_text: Text,
        styled_label: StyledStr,
        plain_label: String,
        action: SharedAction<()>,
        /// The live disabled signal — the row draws the snapshot it was built
        /// with; the window's shortcut table reads it at dispatch time so a
        /// command enabled while its menu is mounted fires again.
        disabled: nami::Computed<bool>,
        /// The command's keyboard chord: drawn as the row's trailing hint and
        /// registered on the window's shortcut table while the menu is open.
        shortcut: Option<Shortcut>,
        /// A secondary line under the label, drawn in the muted supporting
        /// text style; the row grows to fit it.
        subtitle: Option<Str>,
    },
    Divider,
    Menu {
        semantic_text: Text,
        styled_label: StyledStr,
        plain_label: String,
        items: Vec<Self>,
    },
}

#[cfg(any(feature = "menu", feature = "color-picker"))]
#[derive(Default)]
struct PopupMenuStateGroupInner {
    windows: Vec<Binding<WindowState>>,
    anchored: Vec<Binding<bool>>,
}

#[derive(Clone)]
#[cfg(any(feature = "menu", feature = "color-picker"))]
pub struct PopupMenuStateGroup(Rc<RefCell<PopupMenuStateGroupInner>>);

pub struct PopupMenuState<E: crate::text::TextEngine> {
    #[cfg(any(feature = "menu", feature = "color-picker"))]
    pub(crate) popup_opener: Option<PopupWindowManager<E>>,
    #[cfg(any(feature = "menu", feature = "color-picker"))]
    pub active_popup_menu_group: Option<PopupMenuStateGroup>,
    /// The drawn presentation around an open `.context_menu` popup — dimmed
    /// backdrop, lifted preview and anchored accessory. `None` when the active
    /// menu was not opened from a context-menu target or carries no preview.
    #[cfg(feature = "menu")]
    pub(crate) context_menu_presentation: Option<ContextMenuPresentation<E>>,
    /// Open/closed handles for the picker menus currently in the render tree, each
    /// owned by its picker node. This is only a registry for "dismiss every menu"
    /// (outside click) — it is Rc-pruned, never flush-order-indexed, so a dropped
    /// picker's handle falls out by strong count and the live ones are deduplicated.
    #[cfg(feature = "picker")]
    pub(crate) node_picker_menus: Vec<Rc<Cell<bool>>>,
    /// The anchored overlays this frame's flush registered — each anchor's live
    /// hit-space bounds, placement and handles. The post-flush
    /// `render_anchored_overlays` drains it.
    pub(crate) anchored_overlays: Vec<RegisteredAnchoredOverlay<E>>,
    /// The anchored overlays drawn this frame — bounds, dismissal mode and
    /// binding — for the pointer-down outside-interaction dismissal and the
    /// anchor-left-the-tree close.
    pub(crate) presented_anchored_overlays: Vec<PresentedAnchoredOverlay<E>>,
    /// Live presentation sample for an anchored menu currently recording its
    /// [`PopupMenuSurface`]; `None` outside an animated anchored presentation.
    #[cfg(feature = "menu")]
    pub(crate) active_menu_presentation: Option<ActiveMenuPresentation<E>>,
    /// The window's open `.sheet` presentations in presentation order.
    pub(crate) sheet_stack: SheetStack,
    /// The front sheet this frame's flush registered — its modal environment
    /// and retained layer slot. The post-flush `render_sheets` takes it.
    pub(crate) front_sheet: Option<RegisteredSheet<E>>,
    /// The window's open `.dialog` presentations in presentation order —
    /// which one is on screen, which wait, and which closed with their node.
    #[cfg(waterui_feature = "dialog")]
    pub(crate) dialog_stack: DialogStack,
    /// The front dialog this frame's flush registered — its modal
    /// environment and retained layer content. The post-flush
    /// `render_dialogs` takes it.
    #[cfg(waterui_feature = "dialog")]
    pub(crate) front_dialog: Option<RegisteredDialog<E>>,
}

#[derive(Clone)]
#[cfg(feature = "picker")]
pub struct PickerMenuEntry {
    pub label: String,
    pub(crate) tag: Id,
}

#[cfg(feature = "picker")]
pub struct PickerMenuRequest {
    pub entries: Vec<PickerMenuEntry>,
    pub(crate) selection: Binding<Id>,
    pub(crate) open: Rc<Cell<bool>>,
    pub(crate) origin: LayoutPoint,
    pub(crate) width: f64,
    pub(crate) row_height: f64,
    pub(crate) selected: Id,
    pub(crate) menu: MenuLook,
}

impl<E: crate::text::TextEngine> PopupMenuState<E> {
    /// Register a picker node's open handle for "dismiss every menu". Prunes handles
    /// of dropped pickers (the registry is then their only holder) and deduplicates,
    /// so a node re-registering its handle on every flush is idempotent.
    #[cfg(feature = "picker")]
    pub(crate) fn register_picker_menu(&mut self, open: &Rc<Cell<bool>>) {
        self.node_picker_menus
            .retain(|handle| Rc::strong_count(handle) > 1);
        if !self
            .node_picker_menus
            .iter()
            .any(|handle| Rc::ptr_eq(handle, open))
        {
            self.node_picker_menus.push(Rc::clone(open));
        }
    }

    /// Close every open picker menu (an outside click dismisses them all).
    #[cfg(feature = "picker")]
    pub(crate) fn close_all_picker_menus(&mut self) {
        self.node_picker_menus
            .retain(|handle| Rc::strong_count(handle) > 1);
        for handle in &self.node_picker_menus {
            handle.set(false);
        }
    }
}

#[cfg(any(feature = "menu", feature = "color-picker"))]
impl PopupMenuStateGroup {
    pub(crate) fn new() -> Self {
        Self(Rc::new(RefCell::new(PopupMenuStateGroupInner::default())))
    }

    #[cfg(feature = "menu")]
    pub(crate) fn for_anchored(open: Binding<bool>) -> Self {
        Self(Rc::new(RefCell::new(PopupMenuStateGroupInner {
            windows: Vec::new(),
            anchored: vec![open],
        })))
    }

    pub(crate) fn push(&self, state: Binding<WindowState>) {
        self.0.borrow_mut().windows.push(state);
    }

    pub(crate) fn truncate(&self, len: usize) {
        let mut inner = self.0.borrow_mut();
        for state in inner.windows.drain(len..) {
            state.set(WindowState::Closed);
        }
    }

    pub(crate) fn close_all(&self) {
        self.truncate(0);
        let anchored = take(&mut self.0.borrow_mut().anchored);
        for open in anchored {
            open.set(false);
        }
    }

    #[cfg(feature = "menu")]
    pub(crate) fn is_live(&self) -> bool {
        let inner = self.0.borrow();
        inner
            .windows
            .iter()
            .any(|state| state.snapshot() != WindowState::Closed)
            || inner.anchored.iter().any(Signal::snapshot)
    }

    #[cfg(any(feature = "text-field", feature = "secure-field"))]
    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

#[cfg(any(feature = "menu", feature = "color-picker"))]
impl Extractor for PopupMenuStateGroup {
    fn extract(env: &Environment) -> Result<Self, Error> {
        State::<Self>::extract(env).map(|State(group)| group)
    }

    fn extract_from_action(env: &Environment, state: &mut ExtractionState) -> Result<Self, Error> {
        State::<Self>::extract_from_action(env, state).map(|State(group)| group)
    }
}

/// `origin` shifted by the window's own origin, or `None` after a contract
/// violation when the runner seeded no [`HydrolysisWindowOrigin`]: the popup
/// then does not open.
#[cfg(any(feature = "menu", feature = "color-picker"))]
pub fn popup_window_origin(origin: LayoutPoint, env: &Environment) -> Option<LayoutPoint> {
    let Some(window_origin) = env.get::<HydrolysisWindowOrigin>().copied() else {
        contract_violation!(
            "hydrolysis popup windows require HydrolysisWindowOrigin in environment; the popup does not open"
        );
        return None;
    };
    Some(LayoutPoint::new(
        window_origin.x + origin.x,
        window_origin.y + origin.y,
    ))
}

#[cfg(any(feature = "menu", feature = "color-picker"))]
const fn popup_enter_animation() -> Animation {
    Animation::bezier(Duration::from_millis(120), 0.2, 0.0, 0.0, 1.0)
}

#[cfg(any(feature = "menu", feature = "color-picker"))]
fn animated_popup_panel<V: View>(
    content: V,
    group: PopupMenuStateGroup,
    #[cfg(feature = "menu")] motion: Option<&MenuPresentationMotion>,
) -> impl View + use<V> {
    let opacity = Binding::new(0.0_f32);
    #[cfg(feature = "menu")]
    let (initial_scale, enter_animation) = motion.map_or_else(
        || (0.96, popup_enter_animation()),
        |motion| {
            (
                f64_as_f32(motion.content_scale_from),
                motion.present.clone(),
            )
        },
    );
    #[cfg(not(feature = "menu"))]
    let (initial_scale, enter_animation) = (0.96, popup_enter_animation());
    let scale = Binding::<f32>::new(initial_scale);
    let content = Metadata::new(content, Opacity::new(opacity.with(enter_animation.clone())));
    let content = Metadata::new(content, Scale::uniform(scale.with(enter_animation)));
    let content = Metadata::new(
        content,
        waterui_interaction::event::LifeCycleHook::new(
            waterui_interaction::event::LifeCycle::Appear,
            move || {
                opacity.set(1.0);
                scale.set(1.0);
            },
        ),
    );
    waterui_core::env::With::new(content, State(group))
}

/// Marker on the wrapped menu rows: a `PopupWindowManager` menu's panel is
/// the theme's drawn context-menu surface — container colour, corner shape
/// and elevation — rather than a view-level fill, so it renders identically
/// to the drawn `.context_menu` presentation in dark and light
/// (water-rs/hydrolysis#200). The window leaves the panel's elevation
/// extent ([`popup_menu_panel_margin`]) of transparent room on every side
/// for its shadow.
#[cfg(feature = "menu")]
pub struct PopupMenuSurface {
    /// The rect of a picker popup's selected row in the panel's own space,
    /// over which the menu look draws its selected-row part; `None` for a
    /// menu with no selected row.
    pub selected_row: Option<kurbo::Rect>,
}
#[cfg(feature = "menu")]
impl MetadataKey for PopupMenuSurface {}

/// The transparent margin a `PopupWindowManager` menu window leaves around
/// its `width` by `height` panel, in logical points: how far the look's panel
/// elevation reaches at rest, the room its shadow draws into inside the
/// window's own surface instead of being cut at the window's edge. Zero for
/// a panel with no elevation.
#[cfg(feature = "menu")]
pub fn popup_menu_panel_margin(look: &MenuLook, width: f64, height: f64) -> f64 {
    f64::from(look.panel_extent(kurbo::Rect::new(0.0, 0.0, width, height)))
}

/// The frame of a menu window whose `width` by `height` panel sits at
/// `origin`: the panel inflated by `margin` on every side.
#[cfg(feature = "menu")]
fn popup_menu_window_frame(
    origin: LayoutPoint,
    width: f64,
    height: f64,
    margin: f64,
) -> LayoutRect {
    LayoutRect::new(
        LayoutPoint::new(
            origin.x - crate::num_cast::f64_as_f32(margin),
            origin.y - crate::num_cast::f64_as_f32(margin),
        ),
        LayoutSize::new(
            crate::num_cast::f64_as_f32(margin.mul_add(2.0, width)),
            crate::num_cast::f64_as_f32(margin.mul_add(2.0, height)),
        ),
    )
}

/// A divider row's height: the theme's separator line
/// (`md.comp.menu.divider.height`, 1 dp) inside the menu's vertical padding
/// (`md.comp.menu.container.top-space`/`bottom-space`, 8 dp each side).
#[cfg(feature = "menu")]
pub fn popup_menu_divider_height(metrics: MenuLayout) -> f64 {
    f64::from(metrics.vertical_padding).mul_add(2.0, f64::from(metrics.separator_thickness))
}

/// The horizontal gap between a row's label and its shortcut hint.
#[cfg(feature = "menu")]
const MENU_SHORTCUT_HINT_GAP: f64 = 12.0;

/// The text measurements [`popup_menu_size`] consumes: every row's intrinsic
/// label/supporting-line width (the widest wins), the supporting line's
/// intrinsic height, and the row's horizontal label inset — the theme's
/// menu-item inset, which every row's leading edge shares.
#[derive(Clone, Copy)]
#[cfg(feature = "menu")]
pub struct PopupMenuTextMetrics {
    /// The height a supporting (caption) line adds to a subtitled row.
    pub(crate) subtitle_height: f64,
    /// The widest label or supporting line across the menu, measured
    /// intrinsically — a row never wraps mid-word into a clipped column.
    pub(crate) max_row_text_width: f64,
    /// The widest shortcut hint across the menu, `0.0` when no command
    /// carries one — measured in the label-large supporting style.
    pub(crate) max_hint_width: f64,
    /// The horizontal inset between a row's edge and its label —
    /// `md.comp.menu.list-item.leading-space`/`trailing-space` (12 dp in M3).
    pub row_inset: f64,
}

#[cfg(feature = "menu")]
pub fn popup_menu_size(
    nodes: &[PopupMenuNode],
    metrics: MenuLayout,
    text: &PopupMenuTextMetrics,
) -> (f64, f64) {
    // `md.comp.menu.container.min-width`/`max-width` (112/280 dp).
    // Shortcut hints widen the menu so a row never overlaps its label.
    let hint_width = if text.max_hint_width > 0.0 {
        text.max_hint_width + MENU_SHORTCUT_HINT_GAP
    } else {
        0.0
    };
    let width = (text.row_inset.mul_add(2.0, text.max_row_text_width) + hint_width)
        .clamp(f64::from(metrics.min_width), f64::from(metrics.max_width));
    // `md.comp.menu.list-item.container.height` (48 dp) per row — a
    // subtitled row grows by its supporting line — plus the container's
    // `top-space`/`bottom-space`.
    let row_height = f64::from(metrics.row_height);
    let height = f64::from(metrics.vertical_padding).mul_add(
        2.0,
        nodes
            .iter()
            .map(|node| match node {
                PopupMenuNode::Command {
                    subtitle: Some(_), ..
                } => row_height + text.subtitle_height,
                PopupMenuNode::Divider => popup_menu_divider_height(metrics),
                _ => row_height,
            })
            .sum::<f64>()
            .max(row_height),
    );
    (width, height)
}

/// Typed visual label for a popup-menu command row: `SemanticLabel::new` keeps
/// `semantic_text` for accessibility while the custom content fills the row's
/// full inner width, aligning the label leading and pinning any trailing
/// shortcut hint to the trailing inset inside the same button hit/hover region.
#[expect(
    clippy::option_if_let_else,
    reason = "match mirrors the OneOf2 branches more clearly than map_or_else"
)]
#[cfg(feature = "menu")]
fn popup_menu_command_label(
    semantic_text: Text,
    styled_label: StyledStr,
    subtitle: Option<Str>,
    shortcut: Option<(Shortcut, bool, Rc<dyn WidgetTheme>)>,
) -> SemanticLabel<impl waterui_controls::label::LabelKind> {
    SemanticLabel::new(semantic_text, move || {
        let leading = match subtitle.clone() {
            Some(subtitle) => OneOf2::A(
                vstack((
                    Text::new(styled_label.clone()),
                    waterui_core::env::Installed::new(
                        text_view(subtitle).caption(),
                        waterui_controls::theme::ForegroundOverride::new(
                            waterui_controls::theme::color::MutedForeground,
                        ),
                    ),
                ))
                .alignment(HorizontalAlignment::Leading)
                .spacing(0.0),
            ),
            None => OneOf2::B(Text::new(styled_label.clone())),
        };
        match shortcut.clone() {
            Some((shortcut, disabled, theme)) => OneOf2::A(
                hstack((
                    leading,
                    spacer(),
                    ShortcutHint {
                        shortcut,
                        disabled,
                        theme,
                    },
                ))
                .spacing(0.0),
            ),
            None => OneOf2::B(
                Frame::new(leading)
                    .alignment(Leading)
                    .max_width(f32::INFINITY),
            ),
        }
    })
}

/// Typed visual label for a popup-menu submenu row.
#[cfg(feature = "menu")]
fn popup_menu_submenu_label(
    semantic_text: Text,
    styled_label: StyledStr,
) -> SemanticLabel<impl waterui_controls::label::LabelKind> {
    SemanticLabel::new(semantic_text, move || {
        Frame::new(Text::new(styled_label.clone()))
            .alignment(Leading)
            .max_width(f32::INFINITY)
    })
}

/// A menu command row: a borderless `Button` that closes the menu group and
/// runs the command on press. A `disabled` row draws its label in the
/// `DisabledForeground` token while its press stays inert (the action's early
/// return also gates it).
#[cfg(feature = "menu")]
fn popup_menu_command_row(
    semantic_text: Text,
    styled_label: StyledStr,
    subtitle: Option<Str>,
    shortcut: Option<(Shortcut, bool, Rc<dyn WidgetTheme>)>,
    action: SharedAction<()>,
    disabled: bool,
) -> impl View + use<> {
    let label = popup_menu_command_label(semantic_text, styled_label, subtitle, shortcut);
    let button = Button::new(label).style(ButtonStyle::Borderless).action(
        move |group: PopupMenuStateGroup, env: Environment| {
            if disabled {
                return;
            }
            group.close_all();
            call_action_discarding_result(&action, &env);
        },
    );
    if disabled {
        OneOf2::A(waterui_core::env::Installed::new(
            button,
            waterui_controls::theme::ForegroundOverride::new(Color::new(DisabledForeground)),
        ))
    } else {
        OneOf2::B(button)
    }
}

/// A row's trailing shortcut hint in the theme's menu-label treatment: the
/// borderless button look's label font the row's own label takes
/// ([`menu_row_font`]) — label-large in the Material mapping — over the
/// muted (on-surface-variant) colour, in the disabled colour with the row's
/// label when the command is disabled. The drawn row and
/// [`SemanticCore::popup_menu_text_metrics`] share it so the two cannot
/// drift (water-rs/hydrolysis#247).
#[cfg(feature = "menu")]
fn shortcut_hint_styled(shortcut: &Shortcut, disabled: bool, font: Option<Font>) -> StyledStr {
    let styled = StyledStr::plain(shortcut.to_string()).foreground({
        if disabled {
            Color::new(waterui_controls::theme::color::DisabledForeground)
        } else {
            Color::new(waterui_controls::theme::color::MutedForeground)
        }
    });
    match font {
        Some(font) => styled.font(font),
        None => styled,
    }
}

/// A shortcut hint styled in the environment it renders in, where the
/// theme's button look resolves.
#[cfg(feature = "menu")]
struct ShortcutHint {
    shortcut: Shortcut,
    disabled: bool,
    theme: Rc<dyn crate::theme::WidgetTheme>,
}

#[cfg(feature = "menu")]
impl View for ShortcutHint {
    fn body(self, env: &Environment) -> impl View {
        waterui_text::text(shortcut_hint_styled(
            &self.shortcut,
            self.disabled,
            menu_row_font(&self.theme, env),
        ))
    }
}

/// The menu's row content shared by the popup-window and the drawn
/// `.context_menu` presentation: one row per node — borderless commands,
/// dividers and submenu items — padded by the theme's vertical padding. The
/// chrome around it (the borderless window's rounded `Surface` background,
/// the drawn presentation's theme panel) is the caller's.
#[cfg(feature = "menu")]
pub struct PopupMenuContent<E: crate::text::TextEngine> {
    nodes: Vec<PopupMenuNode>,
    depth: usize,
    metrics: MenuLayout,
    text: PopupMenuTextMetrics,
    popup_origin: LayoutPoint,
    width: f64,
    theme: Rc<dyn crate::theme::WidgetTheme>,
    popup_opener: Option<PopupWindowManager<E>>,
}

/// Layout metrics and anchor placement passed to [`popup_menu_content`].
#[cfg(feature = "menu")]
#[derive(Clone, Copy)]
pub struct PopupMenuPlacement {
    pub depth: usize,
    pub metrics: MenuLayout,
    pub text: PopupMenuTextMetrics,
    pub popup_origin: LayoutPoint,
    pub width: f64,
}

#[cfg(feature = "menu")]
pub fn popup_menu_content<E: crate::text::TextEngine>(
    nodes: Vec<PopupMenuNode>,
    placement: PopupMenuPlacement,
    theme: &Rc<dyn crate::theme::WidgetTheme>,
    popup_opener: Option<PopupWindowManager<E>>,
) -> PopupMenuContent<E> {
    PopupMenuContent {
        nodes,
        depth: placement.depth,
        metrics: placement.metrics,
        text: placement.text,
        popup_origin: placement.popup_origin,
        width: placement.width,
        theme: Rc::clone(theme),
        popup_opener,
    }
}

#[cfg(feature = "menu")]
impl<E: crate::text::TextEngine> View for PopupMenuContent<E> {
    #[expect(
        clippy::too_many_lines,
        reason = "the function drives one continuous scenario through the renderer; splitting it would obscure the sequence"
    )]
    fn body(self, _env: &Environment) -> impl View {
        let Self {
            nodes,
            depth,
            metrics,
            text,
            popup_origin,
            width,
            theme,
            popup_opener,
        } = self;
        let mut rows = Vec::with_capacity(nodes.len());
        let mut row_top = f64::from(metrics.vertical_padding);
        let default_row_height = f64::from(metrics.row_height);
        for node in nodes {
            let row_height = match &node {
                PopupMenuNode::Command {
                    subtitle: Some(_), ..
                } => default_row_height + text.subtitle_height,
                PopupMenuNode::Divider => popup_menu_divider_height(metrics),
                _ => default_row_height,
            };
            match node {
                PopupMenuNode::Command {
                    semantic_text,
                    styled_label,
                    action,
                    disabled,
                    shortcut,
                    subtitle,
                    ..
                } => {
                    let disabled = disabled.snapshot();
                    let button = popup_menu_command_row(
                        semantic_text,
                        styled_label,
                        subtitle,
                        shortcut.map(|shortcut| (shortcut, disabled, Rc::clone(&theme))),
                        action,
                        disabled,
                    );
                    rows.push(OneOf3::A(
                        Frame::new(button)
                            .height(f64_as_f32(row_height))
                            .max_width(f32::INFINITY)
                            .alignment(Leading),
                    ));
                }
                PopupMenuNode::Divider => rows.push(waterui_core::OneOf3::B(
                    Frame::new(Divider)
                        .height(crate::num_cast::f64_as_f32(row_height))
                        .max_width(f32::INFINITY),
                )),
                PopupMenuNode::Menu {
                    semantic_text,
                    styled_label,
                    items,
                    ..
                } => {
                    let next_depth = depth + 1;
                    let child_origin = LayoutPoint::new(
                        popup_origin.x + crate::num_cast::f64_as_f32(width),
                        popup_origin.y + crate::num_cast::f64_as_f32(row_top),
                    );
                    let label = popup_menu_submenu_label(semantic_text, styled_label);
                    let button = Button::new(label).style(ButtonStyle::Borderless).action({
                        let theme = theme.clone();
                        let popup_opener = popup_opener.clone();
                        move |group: PopupMenuStateGroup, env: Environment| {
                            if items.is_empty() {
                                return;
                            }
                            let Some(manager) = popup_opener.clone() else {
                                contract_violation!(
                                    "hydrolysis popup menus require a runner popup-window opener; the popup does not open"
                                );
                                return;
                            };
                            group.truncate(next_depth);
                            let look = menu_look(&theme, &env);
                            let (window, child_state) = popup_menu_window::<E>(
                                items.clone(),
                                child_origin,
                                group.clone(),
                                next_depth,
                                &look,
                                text,
                                &theme,
                                manager.clone(),
                            );
                            group.push(child_state);
                            manager.show(window, &env);
                        }
                    });
                    // The button sizes to its label: a leading-aligned frame puts
                    // the content-width row at the menu's leading edge, so every
                    // row's label shares one leading x regardless of kind.
                    rows.push(waterui_core::OneOf3::C(
                        Frame::new(button)
                            .height(crate::num_cast::f64_as_f32(row_height))
                            .max_width(f32::INFINITY)
                            .alignment(waterui_layout::alignment::Leading),
                    ));
                }
            }
            row_top += row_height;
        }
        let menu_content: waterui_layout::stack::VStack<(Vec<_>,)> = rows.into_iter().collect();
        waterui_core::env::With::new(
            waterui_core::env::With::new(
                waterui_layout::padding::Padding::new(
                    EdgeInsets::symmetric(metrics.vertical_padding, 0.0),
                    menu_content
                        .alignment(HorizontalAlignment::Leading)
                        .spacing(0.0),
                ),
                // A menu row's label is body text that happens to be tappable,
                // not button chrome: it draws in the foreground colour, with the
                // destructive role's explicit error colour still winning.
                ListRowChrome,
            ),
            // A menu row is not a button: its inset is the theme's menu-item
            // inset (`md.comp.menu.list-item.leading-space`/`trailing-space`,
            // 12 dp in M3) and its state layer the foreground colour over a
            // square, containerless surface.
            MenuRowChrome,
        )
    }
}

/// Builds the in-window menu view for an anchored `Menu` presentation: the
/// shared [`popup_menu_content`] wrapped in [`PopupMenuSurface`] and sized to
/// its measured `(width, height)`, carrying `group` so command activation
/// closes the anchored menu (triggering its dismiss morph).
#[cfg(feature = "menu")]
pub fn anchored_popup_menu_view<E: TextEngine>(
    nodes: Vec<PopupMenuNode>,
    origin: LayoutPoint,
    group: PopupMenuStateGroup,
    look: &MenuLook,
    text: PopupMenuTextMetrics,
    theme: &Rc<dyn WidgetTheme>,
    popup_opener: Option<PopupWindowManager<E>>,
) -> impl View + use<E> {
    let (width, height) = popup_menu_size(&nodes, look.layout(), &text);
    waterui_core::env::With::new(
        Metadata::new(
            Frame::new(popup_menu_content::<E>(
                nodes,
                PopupMenuPlacement {
                    depth: 0,
                    metrics: look.layout(),
                    text,
                    popup_origin: origin,
                    width,
                },
                theme,
                popup_opener,
            ))
            .width(f64_as_f32(width))
            .height(f64_as_f32(height)),
            PopupMenuSurface { selected_row: None },
        ),
        State(group),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "popup menu windows carry the resolved node tree, anchor, group, depth, layout/text metrics, widget theme, and runner popup opener"
)]
#[cfg(feature = "menu")]
pub fn popup_menu_window<E: crate::text::TextEngine>(
    nodes: Vec<PopupMenuNode>,
    origin: LayoutPoint,
    group: PopupMenuStateGroup,
    depth: usize,
    look: &MenuLook,
    text: PopupMenuTextMetrics,
    theme: &Rc<dyn crate::theme::WidgetTheme>,
    popup_opener: PopupWindowManager<E>,
) -> (Window<impl ViewBuilder>, Binding<WindowState>) {
    let state = Binding::new(WindowState::Normal);
    let (width, height) = popup_menu_size(&nodes, look.layout(), &text);
    let margin = popup_menu_panel_margin(look, width, height);
    let group_for_content = group;
    let state_for_content = state.clone();
    let nodes_for_content = nodes;
    let theme = theme.clone();
    let look = look.clone();
    let popup_content = move || {
        animated_popup_panel(
            waterui_layout::padding::Padding::new(
                crate::num_cast::f64_as_f32(margin),
                Metadata::new(
                    popup_menu_content::<E>(
                        nodes_for_content.clone(),
                        PopupMenuPlacement {
                            depth,
                            metrics: look.layout(),
                            text,
                            popup_origin: origin,
                            width,
                        },
                        &theme,
                        Some(popup_opener.clone()),
                    ),
                    PopupMenuSurface { selected_row: None },
                ),
            ),
            group_for_content.clone(),
            look.get_presentation_motion(),
        )
    };
    let frame = Binding::new(popup_menu_window_frame(origin, width, height, margin));
    let popup = Window::new(TEXT_CONTEXT_MENU_WINDOW_TITLE, popup_content)
        .state(&state_for_content)
        .frame(&frame)
        .style(WindowStyle::Borderless)
        .closable(false)
        .resizable(false)
        .background(Color::transparent());
    (popup, state)
}

#[cfg(feature = "accessibility")]
#[cfg(feature = "menu")]
struct SemanticPopupMenuContent<E: crate::text::TextEngine> {
    nodes: Vec<PopupMenuNode>,
    group: PopupMenuStateGroup,
    depth: usize,
    popup_opener: PopupWindowManager<E>,
}

#[cfg(feature = "accessibility")]
#[cfg(feature = "menu")]
impl<E: crate::text::TextEngine> View for SemanticPopupMenuContent<E> {
    fn body(self, _env: &Environment) -> impl View {
        let Self {
            nodes,
            group,
            depth,
            popup_opener,
        } = self;
        let mut rows = Vec::with_capacity(nodes.len());
        for node in nodes {
            match node {
                PopupMenuNode::Command {
                    semantic_text,
                    styled_label,
                    action,
                    disabled,
                    subtitle,
                    ..
                } => {
                    let button = popup_menu_command_row(
                        semantic_text,
                        styled_label,
                        subtitle,
                        None,
                        action,
                        disabled.snapshot(),
                    );
                    rows.push(waterui_core::OneOf3::A(button));
                }
                PopupMenuNode::Divider => rows.push(waterui_core::OneOf3::B(Divider)),
                PopupMenuNode::Menu {
                    semantic_text,
                    styled_label,
                    items,
                    ..
                } => {
                    let next_depth = depth + 1;
                    let manager = popup_opener.clone();
                    let label = popup_menu_submenu_label(semantic_text, styled_label);
                    let button = Button::new(label).style(ButtonStyle::Borderless).action(
                        move |group: PopupMenuStateGroup, env: Environment| {
                            if items.is_empty() {
                                return;
                            }
                            group.truncate(next_depth);
                            let (window, child_state) = semantic_popup_menu_window::<E>(
                                items.clone(),
                                group.clone(),
                                next_depth,
                                manager.clone(),
                            );
                            group.push(child_state);
                            manager.show(window, &env);
                        },
                    );
                    rows.push(waterui_core::OneOf3::C(button));
                }
            }
        }
        let menu_content: waterui_layout::stack::VStack<(Vec<_>,)> = rows.into_iter().collect();
        waterui_core::env::With::new(
            menu_content
                .alignment(HorizontalAlignment::Leading)
                .spacing(0.0),
            State(group),
        )
    }
}

/// The semantic counterpart of [`popup_menu_window`]: the same rows —
/// borderless `Button` commands, dividers, and submenu items that open a
/// deeper window — without the metrics-dependent chrome. A semantic window
/// has no frame to size and no corner chrome to round, so none is built; the
/// emitted accessibility tree is identical to the rendered popup's.
#[cfg(feature = "accessibility")]
#[cfg(feature = "menu")]
pub fn semantic_popup_menu_window<E: crate::text::TextEngine>(
    nodes: Vec<PopupMenuNode>,
    group: PopupMenuStateGroup,
    depth: usize,
    popup_opener: PopupWindowManager<E>,
) -> (Window<impl ViewBuilder>, Binding<WindowState>) {
    let state = Binding::new(WindowState::Normal);
    let group_for_content = group;
    let state_for_content = state.clone();
    let nodes_for_content = nodes;
    let popup_content = move || SemanticPopupMenuContent::<E> {
        nodes: nodes_for_content.clone(),
        group: group_for_content.clone(),
        depth,
        popup_opener: popup_opener.clone(),
    };
    let popup = Window::new(TEXT_CONTEXT_MENU_WINDOW_TITLE, popup_content)
        .state(&state_for_content)
        .style(WindowStyle::Borderless)
        .closable(false)
        .resizable(false)
        .background(Color::transparent());
    (popup, state)
}

/// The semantic counterpart of [`picker_menu_window`]: the same selection
/// rows — borderless `Button`s that write the binding and close the menu —
/// without the frame sizing or panel chrome.
#[cfg(feature = "accessibility")]
#[cfg(feature = "picker")]
pub fn semantic_picker_menu_window(
    entries: Vec<PickerMenuEntry>,
    selection: Binding<Id>,
    open: Rc<Cell<bool>>,
    group: PopupMenuStateGroup,
) -> (Window<impl ViewBuilder>, Binding<WindowState>) {
    let state = Binding::new(WindowState::Normal);
    let group_for_content = group;
    let state_for_content = state.clone();
    let entries_for_content = entries;
    let popup_content = move || {
        let mut rows = Vec::with_capacity(entries_for_content.len());
        for entry in entries_for_content.clone() {
            let label = entry.label.clone();
            let target = entry.tag;
            let row_selection = selection.clone();
            let row_group = group_for_content.clone();
            let row_open = Rc::clone(&open);
            rows.push(
                button(label)
                    .style(ButtonStyle::Borderless)
                    .action(move || {
                        if row_selection.snapshot() != target {
                            row_selection.set(target);
                        }
                        row_open.set(false);
                        row_group.close_all();
                    }),
            );
        }
        let menu_content: waterui_layout::stack::VStack<(Vec<_>,)> = rows.into_iter().collect();
        waterui_core::env::With::new(
            menu_content
                .alignment(HorizontalAlignment::Leading)
                .spacing(0.0),
            State(group_for_content.clone()),
        )
    };
    let popup = Window::new("WaterUI Picker Menu", popup_content)
        .state(&state_for_content)
        .style(WindowStyle::Borderless)
        .closable(false)
        .resizable(false)
        .background(Color::transparent());
    (popup, state)
}

#[allow(
    clippy::too_many_arguments,
    reason = "fully specifies a popup-menu window layout; grouping into a struct would not improve clarity"
)]
#[cfg(feature = "picker")]
pub fn picker_menu_window(
    entries: Vec<PickerMenuEntry>,
    selection: Binding<Id>,
    open: Rc<Cell<bool>>,
    origin: LayoutPoint,
    width: f64,
    row_height: f64,
    selected: Id,
    group: PopupMenuStateGroup,
    look: &MenuLook,
) -> (Window<impl ViewBuilder>, Binding<WindowState>) {
    let state = Binding::new(WindowState::Normal);
    let layout = look.layout();
    let height = picker_menu_panel_height(layout, row_height, entries.len());
    let margin = popup_menu_panel_margin(look, width, height);
    let selected_row = look
        .has_selected_row()
        .then(|| {
            entries
                .iter()
                .position(|entry| entry.tag == selected)
                .map(|index| picker_menu_row_rect(layout, row_height, width, index))
        })
        .flatten();
    let state_for_content = state.clone();
    let group_for_content = group;
    let entries_for_content = entries;
    let presentation_motion = look.get_presentation_motion().cloned();
    let popup_content = move || {
        let mut rows = Vec::with_capacity(entries_for_content.len());
        for entry in entries_for_content.clone() {
            let label = entry.label.clone();
            let target = entry.tag;
            let row_selection = selection.clone();
            let row_group = group_for_content.clone();
            let row_open = Rc::clone(&open);
            rows.push(
                Frame::new(
                    button(label)
                        .style(ButtonStyle::Borderless)
                        .action(move || {
                            if row_selection.snapshot() != target {
                                row_selection.set(target);
                            }
                            row_open.set(false);
                            row_group.close_all();
                        }),
                )
                .width(crate::num_cast::f64_as_f32(width))
                .height(crate::num_cast::f64_as_f32(row_height)),
            );
        }
        let menu_content: waterui_layout::stack::VStack<(Vec<_>,)> = rows.into_iter().collect();
        let rows = waterui_core::env::With::new(
            waterui_core::env::With::new(
                waterui_layout::padding::Padding::new(
                    EdgeInsets::symmetric(layout.vertical_padding, 0.0),
                    menu_content
                        .alignment(HorizontalAlignment::Leading)
                        .spacing(0.0),
                ),
                ListRowChrome,
            ),
            MenuRowChrome,
        );
        let panel = waterui_layout::padding::Padding::new(
            crate::num_cast::f64_as_f32(margin),
            Metadata::new(rows, PopupMenuSurface { selected_row }),
        );
        animated_popup_panel(
            panel,
            group_for_content.clone(),
            presentation_motion.as_ref(),
        )
    };
    let frame = Binding::new(popup_menu_window_frame(origin, width, height, margin));
    let popup = Window::new("WaterUI Picker Menu", popup_content)
        .state(&state_for_content)
        .frame(&frame)
        .style(WindowStyle::Borderless)
        .closable(false)
        .resizable(false)
        .background(Color::transparent());
    (popup, state)
}

/// The height of a picker popup's panel: its rows of `row_height` inside the
/// menu's vertical padding. The window the popup opens and the accessibility
/// option rectangles are both derived from it.
#[cfg(feature = "picker")]
pub fn picker_menu_panel_height(layout: MenuLayout, row_height: f64, rows: usize) -> f64 {
    f64::from(layout.vertical_padding)
        .mul_add(2.0, row_height * crate::num_cast::usize_as_f64(rows))
}

/// The rect of row `index` of a picker popup's panel of `width`, in the
/// panel's own space.
#[cfg(feature = "picker")]
pub fn picker_menu_row_rect(
    layout: MenuLayout,
    row_height: f64,
    width: f64,
    index: usize,
) -> kurbo::Rect {
    let y0 = row_height.mul_add(
        crate::num_cast::usize_as_f64(index),
        f64::from(layout.vertical_padding),
    );
    kurbo::Rect::new(0.0, y0, width, y0 + row_height)
}

#[cfg(feature = "color-picker")]
fn color_picker_palette() -> [(&'static str, Color); 12] {
    [
        ("Red", Color::srgb(0xba, 0x1a, 0x1a)),
        ("Orange", Color::srgb(0xc2, 0x41, 0x0c)),
        ("Amber", Color::srgb(0x8a, 0x5a, 0x00)),
        ("Green", Color::srgb(0x2e, 0x7d, 0x32)),
        ("Teal", Color::srgb(0x00, 0x79, 0x6b)),
        ("Cyan", Color::srgb(0x00, 0x6d, 0x8f)),
        ("Blue", Color::srgb(0x0b, 0x57, 0xd0)),
        ("Indigo", Color::srgb(0x44, 0x38, 0xca)),
        ("Purple", Color::srgb(0x7b, 0x1f, 0xa2)),
        ("Pink", Color::srgb(0xa0, 0x18, 0x55)),
        ("Brown", Color::srgb(0x79, 0x55, 0x48)),
        ("Grey", Color::srgb(0x5f, 0x63, 0x68)),
    ]
}

/// The color-picker panel's rendered extent — swatch grid plus the optional
/// alpha/headroom rows. Placement is a rendered-frame concern; the semantic
/// window carries no origin.
#[cfg(feature = "color-picker")]
fn color_picker_size(support_alpha: bool, support_hdr: bool) -> (f64, f64) {
    let width = 280.0;
    let swatch = 40.0;
    let gap = 8.0;
    let rows = 3.0;
    let alpha_row_height = if support_alpha { 48.0 } else { 0.0 };
    let hdr_row_height = if support_hdr { 48.0 } else { 0.0 };
    let height = 2.0f64.mul_add(gap, f64::mul_add(rows, swatch, 16.0))
        + alpha_row_height
        + hdr_row_height
        + 16.0;
    (width, height)
}

/// The color-picker window itself: palette swatches plus the optional
/// alpha/headroom rows. Shared by the rendered popup path (which then sets a
/// frame) and the semantic activation path (which mounts the window with no
/// placement at all).
#[cfg(feature = "color-picker")]
fn color_picker_window_base(
    value: Binding<Color>,
    support_alpha: bool,
    support_hdr: bool,
    group: PopupMenuStateGroup,
    env: &Environment,
) -> (Window<impl ViewBuilder>, Binding<WindowState>) {
    let state = Binding::new(WindowState::Normal);
    let (width, _) = color_picker_size(support_alpha, support_hdr);
    let swatch = 40.0;
    let gap = 8.0;
    let group_for_content = group;
    let state_for_content = state.clone();
    let popup_env = env.clone();
    let popup_content = move || {
        let palette = color_picker_palette();
        let mut row_views = Vec::with_capacity(5);
        for row_index in 0..3 {
            let mut swatches = Vec::with_capacity(4);
            for column_index in 0..4 {
                let palette_index = row_index * 4 + column_index;
                let (label_key, color) = palette[palette_index].clone();
                let label = crate::localization::text(&popup_env, label_key);
                let selected = value.clone();
                let group = group_for_content.clone();
                let swatch_color = color.clone();
                swatches.push(
                    Frame::new(waterui_shape::background::IntoBackground::apply_background(
                        RoundedRectangle::new(CornerRadius::fraction(0.2)).fill(swatch_color),
                        waterui_core::env::Installed::new(
                            button(label)
                                .style(ButtonStyle::Borderless)
                                .action(move || {
                                    selected.set(color.clone());
                                    group.close_all();
                                }),
                            LabelDisplayMode::Hidden,
                        ),
                    ))
                    .width(crate::num_cast::f64_as_f32(swatch))
                    .height(crate::num_cast::f64_as_f32(swatch)),
                );
            }
            let row: waterui_layout::stack::HStack<(Vec<_>,)> = swatches.into_iter().collect();
            row_views.push(waterui_core::OneOf3::A(row.spacing(gap)));
        }

        if support_alpha {
            let selected = value.clone();
            let group = group_for_content.clone();
            row_views.push(waterui_core::OneOf3::B(
                Frame::new(
                    button(crate::localization::text(&popup_env, "opacity_50"))
                        .style(ButtonStyle::Borderless)
                        .action(move || {
                            let current = selected.snapshot();
                            selected.set(current.with_opacity(0.5));
                            group.close_all();
                        }),
                )
                .width(crate::num_cast::f64_as_f32(width - 32.0))
                .height(40.0),
            ));
        }

        if support_hdr {
            let selected = value.clone();
            let group = group_for_content.clone();
            row_views.push(waterui_core::OneOf3::C(
                Frame::new(
                    button(crate::localization::text(&popup_env, "hdr_headroom"))
                        .style(ButtonStyle::Borderless)
                        .action(move || {
                            let current = selected.snapshot();
                            selected.set(current.with_headroom(1.0));
                            group.close_all();
                        }),
                )
                .width(crate::num_cast::f64_as_f32(width - 32.0))
                .height(40.0),
            ));
        }

        let content: waterui_layout::stack::VStack<(Vec<_>,)> = row_views.into_iter().collect();
        let panel = waterui_shape::background::IntoBackground::apply_background(
            RoundedRectangle::new(CornerRadius::fraction(0.05))
                .fill(Color::new(Surface).with_opacity(0.96)),
            waterui_layout::padding::Padding::new(
                EdgeInsets::all(16.0),
                content.alignment(HorizontalAlignment::Leading).spacing(gap),
            ),
        );
        animated_popup_panel(
            panel,
            group_for_content.clone(),
            #[cfg(feature = "menu")]
            None,
        )
    };
    let popup = Window::new("WaterUI Color Picker", popup_content)
        .state(&state_for_content)
        .style(WindowStyle::Borderless)
        .closable(false)
        .resizable(false)
        .background(Color::transparent());
    (popup, state)
}

/// The rendered popup path: the shared color-picker window anchored at the
/// trigger's resolved origin. The semantic activation path mounts
/// [`color_picker_window_base`] directly and sets no frame.
#[cfg(feature = "color-picker")]
pub fn color_picker_window(
    value: Binding<Color>,
    support_alpha: bool,
    support_hdr: bool,
    origin: LayoutPoint,
    group: PopupMenuStateGroup,
    env: &Environment,
) -> (Window<impl ViewBuilder>, Binding<WindowState>) {
    let (popup, state) = color_picker_window_base(value, support_alpha, support_hdr, group, env);
    let (width, height) = color_picker_size(support_alpha, support_hdr);
    let frame = Binding::new(LayoutRect::new(
        origin,
        LayoutSize::new(
            crate::num_cast::f64_as_f32(width),
            crate::num_cast::f64_as_f32(height),
        ),
    ));
    (popup.frame(&frame), state)
}

#[cfg(feature = "date-picker")]
fn time_part_binding(
    value: &Binding<i32>,
    range: RangeInclusive<i32>,
    label: String,
) -> Stepper<TitleLabel, i32> {
    stepper(label, value)
        .range(range)
        .value_formatter(|part| format!("{part:02}"))
}

#[cfg(feature = "date-picker")]
fn apply_staged_date_time(
    value: &Binding<DateTime>,
    range: &RangeInclusive<DateTime>,
    date: Date,
    hour: i32,
    minute: i32,
    second: i32,
) {
    let hour = i8::try_from(hour).expect("date picker staged hour must fit i8");
    let minute = i8::try_from(minute).expect("date picker staged minute must fit i8");
    let second = i8::try_from(second).expect("date picker staged second must fit i8");
    let current = value.snapshot();
    let time = current.time();
    let next = date
        .at(hour, minute, second, time.subsec_nanosecond())
        .clamp(*range.start(), *range.end());
    value.set(next);
}

/// The date-picker panel's rendered extent from the picker's field
/// configuration — date calendar plus optional time rows. Placement is a
/// rendered-frame concern; the semantic window carries no origin.
#[cfg(feature = "date-picker")]
const fn date_picker_size(ty: DatePickerType) -> (f64, f64) {
    let uses_date = matches!(
        ty,
        DatePickerType::Date
            | DatePickerType::DateHourAndMinute
            | DatePickerType::DateHourMinuteAndSecond
    );
    let uses_time = !matches!(ty, DatePickerType::Date);
    let width = 360.0;
    let height = if uses_date && uses_time {
        520.0
    } else if uses_date {
        430.0
    } else {
        260.0
    };
    (width, height)
}

/// The date-picker window itself: calendar and time-stepper staging rows plus
/// the cancel/apply bar. Shared by the rendered popup path (which then sets a
/// frame) and the semantic activation path (which mounts the window with no
/// placement at all).
#[expect(
    clippy::too_many_lines,
    reason = "the function drives one continuous scenario through the renderer; splitting it would obscure the sequence"
)]
#[cfg(feature = "date-picker")]
fn date_picker_window_base(
    value: Binding<DateTime>,
    range: Computed<RangeInclusive<DateTime>>,
    ty: DatePickerType,
    group: PopupMenuStateGroup,
    env: &Environment,
) -> (Window<impl ViewBuilder>, Binding<WindowState>) {
    let state = Binding::new(WindowState::Normal);
    let initial_range = range.snapshot();
    let current = value
        .snapshot()
        .clamp(*initial_range.start(), *initial_range.end());
    let staged_date = Binding::new(current.date());
    let staged_visible_month = Binding::new(current.date());
    let current_time = current.time();
    let staged_hour = Binding::new(i32::from(current_time.hour()));
    let staged_minute = Binding::new(i32::from(current_time.minute()));
    let staged_second = Binding::new(i32::from(current_time.second()));
    let uses_date = matches!(
        ty,
        DatePickerType::Date
            | DatePickerType::DateHourAndMinute
            | DatePickerType::DateHourMinuteAndSecond
    );
    let uses_time = !matches!(ty, DatePickerType::Date);
    let uses_second = matches!(
        ty,
        DatePickerType::HourMinuteAndSecond | DatePickerType::DateHourMinuteAndSecond
    );
    let group_for_content = group;
    let state_for_content = state.clone();
    let popup_env = env.clone();
    let popup_content = move || {
        let mut sections = Vec::new();
        sections.push(waterui_core::OneOf4::A(
            text(crate::localization::text(&popup_env, "select_date")).headline(),
        ));
        if uses_date {
            let visible_month = staged_visible_month.clone();
            let date_range = range.map(|r| r.start().date()..=r.end().date()).computed();
            sections.push(waterui_core::OneOf4::B(
                Calendar::new(crate::localization::text(&popup_env, "date"), &staged_date)
                    .visible_month(&visible_month)
                    .range(date_range)
                    .hide_label(),
            ));
        }
        if uses_time {
            let mut time_controls = Vec::new();
            time_controls.push(time_part_binding(
                &staged_hour,
                0..=23,
                crate::localization::text(&popup_env, "hour"),
            ));
            time_controls.push(time_part_binding(
                &staged_minute,
                0..=59,
                crate::localization::text(&popup_env, "minute"),
            ));
            if uses_second {
                time_controls.push(time_part_binding(
                    &staged_second,
                    0..=59,
                    crate::localization::text(&popup_env, "second"),
                ));
            }
            let time_content: waterui_layout::stack::VStack<(Vec<_>,)> =
                time_controls.into_iter().collect();
            sections.push(waterui_core::OneOf4::C(time_content.spacing(8.0)));
        }
        let cancel_group = group_for_content.clone();
        let apply_group = group_for_content.clone();
        let apply_value = value.clone();
        let apply_range = range.clone();
        let apply_date = staged_date.clone();
        let apply_hour = staged_hour.clone();
        let apply_minute = staged_minute.clone();
        let apply_second = staged_second.clone();
        sections.push(waterui_core::OneOf4::D(
            hstack((
                spacer(),
                button(crate::localization::text(&popup_env, "cancel"))
                    .style(ButtonStyle::Borderless)
                    .action(move || {
                        cancel_group.close_all();
                    }),
                button(crate::localization::text(&popup_env, "ok"))
                    .style(ButtonStyle::Borderless)
                    .action(move || {
                        apply_staged_date_time(
                            &apply_value,
                            &apply_range.snapshot(),
                            apply_date.snapshot(),
                            apply_hour.snapshot(),
                            apply_minute.snapshot(),
                            if uses_second {
                                apply_second.snapshot()
                            } else {
                                0
                            },
                        );
                        apply_group.close_all();
                    }),
            ))
            .spacing(8.0),
        ));

        let content: waterui_layout::stack::VStack<(Vec<_>,)> = sections.into_iter().collect();
        let panel = waterui_shape::background::IntoBackground::apply_background(
            RoundedRectangle::new(CornerRadius::fraction(0.04))
                .fill(Color::new(Surface).with_opacity(0.96)),
            waterui_layout::padding::Padding::new(
                EdgeInsets::all(24.0),
                content
                    .alignment(HorizontalAlignment::Leading)
                    .spacing(16.0),
            ),
        );
        animated_popup_panel(
            panel,
            group_for_content.clone(),
            #[cfg(feature = "menu")]
            None,
        )
    };
    let popup = Window::new("WaterUI Date Picker", popup_content)
        .state(&state_for_content)
        .style(WindowStyle::Borderless)
        .closable(false)
        .resizable(false)
        .background(Color::transparent());
    (popup, state)
}

/// The rendered popup path: the shared date-picker window anchored at the
/// trigger's resolved origin. The semantic activation path mounts
/// [`date_picker_window_base`] directly and sets no frame.
#[cfg(feature = "date-picker")]
pub fn date_picker_window(
    value: Binding<DateTime>,
    range: Computed<RangeInclusive<DateTime>>,
    ty: DatePickerType,
    origin: LayoutPoint,
    group: PopupMenuStateGroup,
    env: &Environment,
) -> (Window<impl ViewBuilder>, Binding<WindowState>) {
    let (popup, state) = date_picker_window_base(value, range, ty, group, env);
    let (width, height) = date_picker_size(ty);
    let frame = Binding::new(LayoutRect::new(
        origin,
        LayoutSize::new(
            crate::num_cast::f64_as_f32(width),
            crate::num_cast::f64_as_f32(height),
        ),
    ));
    (popup.frame(&frame), state)
}

impl<E: crate::text::TextEngine> SemanticCore<E> {
    #[cfg(any(feature = "text-field", feature = "secure-field"))]
    pub(crate) const fn active_popup_menu_visible(&self) -> bool {
        self.popup_menu.active_popup_menu_group.is_some()
    }

    #[cfg(any(feature = "menu", feature = "color-picker"))]
    pub(crate) fn dismiss_active_popup_menu(&mut self) {
        // Dropping the presentation hands the preview and accessory back to
        // their owning node's slots, so a later open mounts them again.
        #[cfg(feature = "menu")]
        {
            self.popup_menu.context_menu_presentation = None;
        }
        if let Some(group) = self.popup_menu.active_popup_menu_group.take() {
            group.close_all();
        }
        #[cfg(feature = "picker")]
        self.popup_menu.close_all_picker_menus();
    }

    #[cfg(feature = "picker")]
    pub(crate) fn register_picker_menu(&mut self, open: &Rc<Cell<bool>>) {
        self.popup_menu.register_picker_menu(open);
    }

    /// Appends the debug build's "inspect this element" entry.
    ///
    /// A debug build offers it on a menu that already has items of its own,
    /// the way a browser's entry joins its own menus: it extends a menu, it
    /// never creates one — an empty `.context_menu` behaves the same in every
    /// build. A release build appends nothing.
    #[cfg(all(feature = "accessibility", hydrolysis_inspector))]
    #[cfg(feature = "menu")]
    pub(crate) fn append_inspect_element_item(
        &self,
        items: &mut Vec<PopupMenuNode>,
        point: kurbo::Point,
    ) {
        if !cfg!(debug_assertions) {
            return;
        }
        // Without a node there is nothing to reveal, and an entry that silently
        // does nothing is worse than no entry at all.
        let Some(node) = self.accessibility.node_at_point(point) else {
            return;
        };
        if !items.is_empty() {
            items.push(PopupMenuNode::Divider);
        }
        let plain_label = String::from("Inspect element");
        let styled_label = StyledStr::plain(plain_label.clone());
        items.push(PopupMenuNode::Command {
            semantic_text: Text::new(styled_label.clone()),
            styled_label,
            plain_label,
            action: waterui_core::handler::SharedAction::new(
                move |env: waterui_core::Environment| {
                    let Some(inspector) =
                        env.get::<waterui_backend_core::inspector::InspectorRuntime>()
                    else {
                        return;
                    };
                    inspector.inspect_node(waterui_inspector_protocol::NodeId(node.0));
                },
            ),
            disabled: nami::Computed::constant(false),
            shortcut: None,
            subtitle: None,
        });
    }

    /// Inspecting an element means naming it in the accessibility tree, so a
    /// build without that tree or without the inspector feature has nothing to send.
    #[cfg(any(not(feature = "accessibility"), not(hydrolysis_inspector)))]
    // always an empty stub where it compiles — const would lie about the real variant
    #[allow(clippy::missing_const_for_fn)]
    #[cfg(feature = "menu")]
    pub(crate) fn append_inspect_element_item(
        &self,
        _items: &mut Vec<PopupMenuNode>,
        _point: kurbo::Point,
    ) {
        // The signature keeps `&self` so the call sites do not branch on the
        // build shape: the real variant needs the tree this menu belongs to.
        let _ = self;
    }

    /// The topmost context-menu target that covers `point` and wholly
    /// contains `rect`. A `.context_menu` attached to the surface at the point
    /// — or to any ancestor covering it — registers bounds that enclose the
    /// surface's window rect (a directly wrapping menu's bounds *are* the
    /// surface's, both computed as `hit_transform * layout bounds`). A menu
    /// whose bounds only overlap the surface belongs to a sibling and does not
    /// claim its secondary press.
    #[cfg(feature = "menu")]
    pub(crate) fn topmost_context_menu_target_enclosing(
        &self,
        point: kurbo::Point,
        rect: kurbo::Rect,
    ) -> Option<ContextMenuTarget<E>> {
        self.hit_test
            .context_menu_targets
            .iter()
            .enumerate()
            .filter(|(_, target)| {
                target.bounds.contains(point)
                    && target.bounds.x0 <= rect.x0
                    && target.bounds.y0 <= rect.y0
                    && target.bounds.x1 >= rect.x1
                    && target.bounds.y1 >= rect.y1
            })
            .max_by(|(left_index, left), (right_index, right)| {
                Self::target_hit_priority(left.depth, left.order, *left_index).cmp(
                    &Self::target_hit_priority(right.depth, right.order, *right_index),
                )
            })
            .map(|(_, target)| target.clone())
    }

    #[cfg(feature = "menu")]
    pub(crate) fn topmost_context_menu_target_at_point(
        &self,
        point: kurbo::Point,
    ) -> Option<ContextMenuTarget<E>> {
        self.hit_test
            .context_menu_targets
            .iter()
            .enumerate()
            .filter(|(_, target)| target.bounds.contains(point))
            .max_by(|(left_index, left), (right_index, right)| {
                Self::target_hit_priority(left.depth, left.order, *left_index).cmp(
                    &Self::target_hit_priority(right.depth, right.order, *right_index),
                )
            })
            .map(|(_, target)| target.clone())
    }

    /// The measured height of a command's secondary line, drawn in the theme's
    /// supporting text style. Measured once per presented menu — every
    /// subtitled row grows by the same line height.
    #[cfg(feature = "menu")]
    pub(crate) fn popup_menu_subtitle_height(&mut self, env: &Environment) -> f64 {
        let styled = StyledStr::plain("Ag").font(waterui_text::font::Caption);
        f64::from(
            HydrolysisRenderer::measure_text_intrinsic_size(&mut self.state, styled, env).height,
        )
    }

    /// The text measurements a popup menu's size comes from: every row's
    /// intrinsic label/supporting-line width — the widest wins, so a subtitle
    /// never wraps mid-word into a clipped column — the supporting line's
    /// intrinsic height, and the row's horizontal label inset, the theme's
    /// menu-item inset every row's leading edge shares
    /// (`md.comp.menu.list-item.leading-space`/`trailing-space`).
    #[cfg(feature = "menu")]
    pub(crate) fn popup_menu_text_metrics(
        &mut self,
        nodes: &[PopupMenuNode],
        metrics: MenuLayout,
        env: &Environment,
        theme: &Rc<dyn crate::theme::WidgetTheme>,
    ) -> PopupMenuTextMetrics {
        let row_inset = f64::from(metrics.horizontal_padding);
        let mut max_row_text_width = 0.0_f64;
        let mut max_hint_width = 0.0_f64;
        for node in nodes {
            let mut consider = |state: &mut HydroState<E>, styled: StyledStr| {
                let size = HydrolysisRenderer::measure_text_intrinsic_size(state, styled, env);
                max_row_text_width = max_row_text_width.max(f64::from(size.width));
            };
            match node {
                PopupMenuNode::Command {
                    plain_label,
                    subtitle,
                    shortcut,
                    disabled,
                    ..
                } => {
                    consider(&mut self.state, StyledStr::plain(plain_label.clone()));
                    if let Some(subtitle) = subtitle {
                        consider(
                            &mut self.state,
                            StyledStr::plain(subtitle.clone()).font(waterui_text::font::Caption),
                        );
                    }
                    if let Some(shortcut) = shortcut {
                        // Colour does not change intrinsic width, so the
                        // enabled treatment measures the hint's true extent.
                        let size = HydrolysisRenderer::measure_text_intrinsic_size(
                            &mut self.state,
                            shortcut_hint_styled(
                                shortcut,
                                disabled.snapshot(),
                                menu_row_font(theme, env),
                            ),
                            env,
                        );
                        max_hint_width = max_hint_width.max(f64::from(size.width));
                    }
                }
                PopupMenuNode::Menu { plain_label, .. } => {
                    consider(&mut self.state, StyledStr::plain(plain_label.clone()));
                }
                PopupMenuNode::Divider => {}
            }
        }
        PopupMenuTextMetrics {
            subtitle_height: self.popup_menu_subtitle_height(env),
            max_row_text_width,
            max_hint_width,
            row_inset,
        }
    }

    #[cfg(any(feature = "menu", feature = "color-picker"))]
    pub(crate) fn set_popup_window_manager(&mut self, manager: PopupWindowManager<E>) {
        self.popup_menu.popup_opener = Some(manager);
    }

    #[cfg(feature = "menu")]
    pub(crate) fn popup_opener_clone(&self) -> Option<PopupWindowManager<E>> {
        self.popup_menu.popup_opener.clone()
    }

    #[cfg(feature = "menu")]
    pub(crate) fn set_active_popup_menu_group(&mut self, group: PopupMenuStateGroup) {
        self.popup_menu.active_popup_menu_group = Some(group);
    }

    #[cfg(feature = "menu")]
    pub(crate) fn register_anchored_overlay(&mut self, entry: RegisteredAnchoredOverlay<E>) {
        self.popup_menu.anchored_overlays.push(entry);
    }

    #[cfg(feature = "menu")]
    pub(crate) const fn current_frame_instant(&self) -> Instant {
        self.frame_instant
    }

    #[cfg(feature = "menu")]
    pub(crate) const fn owner_window_id(&self) -> WindowId {
        self.window_id
    }

    #[cfg(any(feature = "menu", feature = "color-picker"))]
    pub(crate) fn popup_window_manager(&self, opening: &str) -> Option<PopupWindowManager<E>> {
        let manager = self.popup_menu.popup_opener.clone();
        if manager.is_none() {
            contract_violation!(
                "hydrolysis {opening} require a runner popup-window opener; the popup does not open"
            );
        }
        manager
    }

    #[cfg(feature = "menu")]
    pub(crate) fn show_popup_menu_nodes(
        &mut self,
        nodes: Vec<PopupMenuNode>,
        origin: LayoutPoint,
        env: &Environment,
        theme: &Rc<dyn crate::theme::WidgetTheme>,
    ) -> bool {
        if nodes.is_empty() {
            return false;
        }
        // The menu's rows carry this window's identity, so a Close Window
        // row they fire targets its owner window, not the popup.
        let env = &env.extending(State(self.window_id));
        let Some(manager) = self.popup_window_manager("popup menus") else {
            return false;
        };
        let Some(popup_origin) = popup_window_origin(origin, env) else {
            return false;
        };
        self.dismiss_active_popup_menu();
        let look = menu_look(theme, env);
        let group = PopupMenuStateGroup::new();
        let text = self.popup_menu_text_metrics(&nodes, look.layout(), env, theme);
        let (window, state) = popup_menu_window::<E>(
            nodes,
            popup_origin,
            group.clone(),
            0,
            &look,
            text,
            theme,
            manager.clone(),
        );
        group.push(state);
        manager.show(window, env);
        self.popup_menu.active_popup_menu_group = Some(group);
        true
    }

    /// The semantic half of showing a popup menu: the same window the rendered
    /// runtime opens, minus the metrics-dependent chrome. It mounts through
    /// `PopupWindowManager` as a semantic window, so the items appear in the
    /// merged accessibility tree exactly as they do in the rendered runtime —
    /// the semantic runtime has no pointer to open it and no frame to place.
    #[cfg(feature = "accessibility")]
    #[cfg(feature = "menu")]
    pub(crate) fn activate_popup_menu_nodes(
        &mut self,
        nodes: Vec<PopupMenuNode>,
        env: &Environment,
    ) -> bool {
        if nodes.is_empty() {
            return false;
        }
        // The menu's rows carry this window's identity, so a Close Window
        // row they fire targets its owner window, not the popup.
        let env = &env.extending(State(self.window_id));
        let Some(manager) = self.popup_window_manager("popup menus") else {
            return false;
        };
        self.dismiss_active_popup_menu();
        let group = PopupMenuStateGroup::new();
        let (window, state) =
            semantic_popup_menu_window::<E>(nodes, group.clone(), 0, manager.clone());
        group.push(state);
        manager.show(window, env);
        self.popup_menu.active_popup_menu_group = Some(group);
        self.context_mark_layout();
        true
    }

    /// The semantic half of showing a picker menu: the same selection window
    /// the rendered runtime opens, without frame metrics.
    #[cfg(feature = "accessibility")]
    #[cfg(feature = "picker")]
    pub(crate) fn activate_picker_menu(
        &mut self,
        entries: Vec<PickerMenuEntry>,
        selection: Binding<Id>,
        open: &Rc<Cell<bool>>,
        env: &Environment,
    ) -> bool {
        if entries.is_empty() {
            return false;
        }
        let Some(manager) = self.popup_window_manager("picker menus") else {
            return false;
        };
        self.dismiss_active_popup_menu();
        open.set(true);
        let group = PopupMenuStateGroup::new();
        let (window, state) =
            semantic_picker_menu_window(entries, selection, Rc::clone(open), group.clone());
        group.push(state);
        manager.show(window, env);
        self.popup_menu.active_popup_menu_group = Some(group);
        self.context_mark_layout();
        true
    }

    #[cfg(feature = "picker")]
    pub(crate) fn show_picker_menu(
        &mut self,
        request: PickerMenuRequest,
        env: &Environment,
    ) -> bool {
        if request.entries.is_empty() {
            return false;
        }
        let Some(manager) = self.popup_window_manager("picker menus") else {
            return false;
        };
        let Some(popup_origin) = popup_window_origin(request.origin, env) else {
            return false;
        };
        self.dismiss_active_popup_menu();
        request.open.set(true);
        let group = PopupMenuStateGroup::new();
        let (window, state) = picker_menu_window(
            request.entries,
            request.selection,
            request.open,
            popup_origin,
            request.width,
            request.row_height,
            request.selected,
            group.clone(),
            &request.menu,
        );
        group.push(state);
        manager.show(window, env);
        self.popup_menu.active_popup_menu_group = Some(group);
        self.context_mark_layout();
        true
    }

    #[cfg(feature = "color-picker")]
    pub(crate) fn show_color_picker(
        &mut self,
        value: Binding<Color>,
        support_alpha: bool,
        support_hdr: bool,
        origin: LayoutPoint,
        env: &Environment,
    ) -> bool {
        let Some(manager) = self.popup_window_manager("color pickers") else {
            return false;
        };
        let Some(popup_origin) = popup_window_origin(origin, env) else {
            return false;
        };
        self.dismiss_active_popup_menu();
        let group = PopupMenuStateGroup::new();
        let (window, state) = color_picker_window(
            value,
            support_alpha,
            support_hdr,
            popup_origin,
            group.clone(),
            env,
        );
        group.push(state);
        manager.show(window, env);
        self.popup_menu.active_popup_menu_group = Some(group);
        true
    }

    #[cfg(feature = "date-picker")]
    pub(crate) fn show_date_picker(
        &mut self,
        value: Binding<DateTime>,
        range: Computed<RangeInclusive<DateTime>>,
        ty: DatePickerType,
        origin: LayoutPoint,
        env: &Environment,
    ) -> bool {
        let Some(manager) = self.popup_window_manager("date pickers") else {
            return false;
        };
        let Some(popup_origin) = popup_window_origin(origin, env) else {
            return false;
        };
        self.dismiss_active_popup_menu();
        let group = PopupMenuStateGroup::new();
        let (window, state) =
            date_picker_window(value, range, ty, popup_origin, group.clone(), env);
        group.push(state);
        manager.show(window, env);
        self.popup_menu.active_popup_menu_group = Some(group);
        true
    }

    /// The semantic half of showing a color picker: the same panel window the
    /// rendered runtime opens, mounted with no placement — a semantic popup
    /// has no frame to anchor and no pointer origin to anchor it to.
    #[cfg(feature = "accessibility")]
    #[cfg(feature = "color-picker")]
    pub(crate) fn activate_color_picker(
        &mut self,
        value: Binding<Color>,
        support_alpha: bool,
        support_hdr: bool,
        env: &Environment,
    ) -> bool {
        let Some(manager) = self.popup_window_manager("color pickers") else {
            return false;
        };
        self.dismiss_active_popup_menu();
        let group = PopupMenuStateGroup::new();
        let (window, state) =
            color_picker_window_base(value, support_alpha, support_hdr, group.clone(), env);
        group.push(state);
        manager.show(window, env);
        self.popup_menu.active_popup_menu_group = Some(group);
        self.context_mark_layout();
        true
    }

    /// The semantic half of showing a date picker: the same staging window
    /// the rendered runtime opens, mounted with no placement.
    #[cfg(feature = "accessibility")]
    #[cfg(feature = "date-picker")]
    pub(crate) fn activate_date_picker(
        &mut self,
        value: Binding<DateTime>,
        range: Computed<RangeInclusive<DateTime>>,
        ty: DatePickerType,
        env: &Environment,
    ) -> bool {
        let Some(manager) = self.popup_window_manager("date pickers") else {
            return false;
        };
        self.dismiss_active_popup_menu();
        let group = PopupMenuStateGroup::new();
        let (window, state) = date_picker_window_base(value, range, ty, group.clone(), env);
        group.push(state);
        manager.show(window, env);
        self.popup_menu.active_popup_menu_group = Some(group);
        self.context_mark_layout();
        true
    }

    #[cfg(feature = "menu")]
    pub(crate) fn register_context_menu_target(
        &mut self,
        bounds: kurbo::Rect,
        effect: &ContextMenuEffect<E>,
        env: &Environment,
    ) {
        self.register_context_menu_target_data(bounds, effect, self.render_depth, env);
    }

    #[cfg(feature = "menu")]
    pub(crate) fn register_context_menu_target_data(
        &mut self,
        bounds: kurbo::Rect,
        effect: &ContextMenuEffect<E>,
        depth: usize,
        env: &Environment,
    ) {
        self.register_retained(
            ContextMenuTarget {
                owner: std::rc::Weak::new(),
                bounds,
                depth,
                order: 0,
                items: effect.items.clone(),
                env: env.clone(),
                dismiss_requests: effect.dismiss_requests.clone(),
                preview: Rc::clone(&effect.preview),
                accessory: Rc::clone(&effect.accessory),
                present: effect.present,
            },
            bounds,
            |regs| &mut regs.context_menu_targets,
        );
    }
}

impl<E: crate::text::TextEngine> Default for PopupMenuState<E> {
    fn default() -> Self {
        Self {
            #[cfg(any(feature = "menu", feature = "color-picker"))]
            popup_opener: Option::default(),
            #[cfg(any(feature = "menu", feature = "color-picker"))]
            active_popup_menu_group: Option::default(),
            #[cfg(feature = "menu")]
            context_menu_presentation: Option::default(),
            #[cfg(feature = "picker")]
            node_picker_menus: Vec::default(),
            anchored_overlays: Vec::default(),
            presented_anchored_overlays: Vec::default(),
            #[cfg(feature = "menu")]
            active_menu_presentation: None,
            sheet_stack: SheetStack::default(),
            front_sheet: Option::default(),
            #[cfg(waterui_feature = "dialog")]
            dialog_stack: DialogStack::default(),
            #[cfg(waterui_feature = "dialog")]
            front_dialog: Option::default(),
        }
    }
}

#[cfg(feature = "menu")]
impl<E: crate::text::TextEngine> Clone for ContextMenuTarget<E> {
    fn clone(&self) -> Self {
        Self {
            bounds: self.bounds,
            owner: self.owner.clone(),
            depth: self.depth,
            order: self.order,
            items: self.items.clone(),
            env: self.env.clone(),
            dismiss_requests: self.dismiss_requests.clone(),
            preview: self.preview.clone(),
            accessory: self.accessory.clone(),
            present: self.present,
        }
    }
}

#[cfg(feature = "color-picker")]
use waterui_controls::label::LabelDisplayMode;
#[cfg(any(feature = "date-picker", feature = "color-picker"))]
use waterui_controls::theme::color::Surface;
#[cfg(any(feature = "date-picker", feature = "color-picker"))]
use waterui_shape::{RoundedRectangle, ShapeExt as _};
#[cfg(feature = "date-picker")]
use waterui_text::text;
