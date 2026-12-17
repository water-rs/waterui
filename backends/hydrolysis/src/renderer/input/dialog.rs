//! Modal dialog layer: `.dialog(...)` (water-rs/waterui#1210).
//!
//! A dialog is window-modal while its `is_presented` binding reads `true`.
//! Every `.dialog` node reports its presentation to the window's
//! [`DialogStack`] each pass — the rendered flush and the semantic walk
//! alike — and the stack answers which one is on screen: one dialog per
//! window, in presentation order. A dialog presented while another is up
//! waits behind it and comes up when the one in front closes, whatever the
//! two nodes' order in the tree. A node that stops reporting left the tree,
//! and its dialog closes with it through the binding.
//!
//! After the tree flushes, [`HydrolysisRenderer::render_dialogs`] draws the
//! front registration full-window — the `Dialog`'s modal layer: the `Scrim`
//! backdrop plus the composed card — into the modal layer above everything
//! else the window drew.
//!
//! Input and focus containment come from the environment the registration
//! carries: [`dialog_modal_environment`] extends the node's environment with
//! [`ModalInteraction`], so every interactive target the card registers is
//! modal-flagged, the modal shield gates pointer and keyboard input to them,
//! and Escape dispatches the modal's escape action — the dialog's cancel
//! path, shared with the system back mapping in `handle_back_navigation`.
//! Return runs the primary action of the dialog on screen whatever control
//! holds focus, as Space activates the focused one (`handle_keyboard_key_down`
//! reads [`DialogStack::front`]).
//! The same environment carries [`DialogLayerScope`], which turns the card's
//! `Dialog` accessibility node into a modal `AlertDialog`; the published tree
//! then holds that node alone under the window, so the content beneath is
//! inert for assistive technology.

use std::cell::RefCell;
use std::rc::Rc;

use crate::theme::{DialogActionsLayout, DialogLook, ModalInteraction};
use crate::widgets::controls::button::FillSlotChrome;
use nami::{Computed, SignalExt as _};
use waterui_accessibility::{AccessibilityHidden, AccessibilityLabel, AccessibilityRole};
use waterui_controls::dialog::{Dialog, DialogAction};
use waterui_controls::{ButtonRole, ButtonStyle, Label, button};
use waterui_core::env::with;
use waterui_core::handler::shared_action;
use waterui_core::plugin::Plugin;
use waterui_core::{Environment, Metadata, OneOf2, Str, View};
use waterui_graphics::color::Color;
use waterui_interaction::gesture::{GestureObserver, TapGesture};
use waterui_layout::background::BackgroundView;
use waterui_layout::container::FixedContainer;
use waterui_layout::frame::Frame;
use waterui_layout::padding::{EdgeInsets, Padding};
use waterui_layout::stack::{HorizontalAlignment, hstack, vstack, zstack};
use waterui_layout::{
    Alignment, Layout, LayoutError, PlacementInput, Point, ProposalSize, Rect, Size, StretchAxis,
    SubView, SubviewPlacement, UnitPoint,
};
use waterui_shape::background::IntoBackground as _;
use waterui_shape::style::Shadow;
use waterui_shape::{RoundedRectangle, ShapeExt as _};
use waterui_text::font::FontWeight;
use waterui_text::text::text;

// glob import of the module vocabulary — the renderer internals are designed to be used wholesale
#[allow(clippy::wildcard_imports)]
use super::*;

/// Marks the environment a presented dialog's modal layer renders in.
///
/// Backend-internal: the accessibility container that carries the card's
/// `Dialog` role reads it to publish the node as a modal `AlertDialog`.
#[derive(Debug, Clone, Copy)]
pub struct DialogLayerScope;

impl Plugin for DialogLayerScope {}

/// One open dialog in the window's presentation order.
struct StackedDialog {
    /// The reporting node's identity.
    marker: Rc<()>,
    /// The dialog — its presentation binding is written `false` when the
    /// node leaves the tree while the dialog is open, and its primary action
    /// answers Return while it is on screen.
    dialog: Dialog,
    /// Whether the node reported during the current pass.
    reported: bool,
}

/// The window's open dialogs in presentation order. The first entry is the
/// dialog on screen; every later one waits for the entries before it to
/// close.
#[derive(Default)]
pub struct DialogStack {
    entries: Vec<StackedDialog>,
    /// The dialog on screen when the last pass closed.
    shown: Option<Rc<()>>,
    /// The keyboard focus the window held when the first dialog came up —
    /// where focus returns once the last one closes.
    return_focus: Option<InteractionKey>,
}

/// What a closed pass asks of keyboard focus.
pub enum DialogFocus {
    /// The dialog on screen is unchanged: focus stays where it is.
    Keep,
    /// A dialog came on screen: focus moves into it.
    Enter,
    /// The last dialog closed: focus returns to where it was before the
    /// first one came up, or stays put when nothing held it then.
    Return(Option<InteractionKey>),
}

impl DialogStack {
    /// Opens a whole-tree pass: drops the dialogs the application or an
    /// answered action closed since the last pass, so the next one in line
    /// is in front before any node reports.
    pub(crate) fn begin_pass(&mut self) {
        self.entries
            .retain(|entry| entry.dialog.is_presented().snapshot());
        for entry in &mut self.entries {
            entry.reported = false;
        }
    }

    /// A `.dialog` node's report for this pass: whether its dialog is
    /// presented, and the window's keyboard focus at the time. Returns
    /// whether this node's dialog is the one on screen.
    pub(crate) fn report(
        &mut self,
        marker: &Rc<()>,
        dialog: &Dialog,
        presented: bool,
        focus: Option<InteractionKey>,
    ) -> bool {
        let position = self
            .entries
            .iter()
            .position(|entry| Rc::ptr_eq(&entry.marker, marker));
        match (presented, position) {
            (false, Some(index)) => {
                self.entries.remove(index);
                false
            }
            (false, None) => false,
            (true, Some(index)) => {
                self.entries[index].reported = true;
                index == 0
            }
            (true, None) => {
                if self.shown.is_none() && self.entries.is_empty() {
                    self.return_focus = focus;
                }
                self.entries.push(StackedDialog {
                    marker: Rc::clone(marker),
                    dialog: dialog.clone(),
                    reported: true,
                });
                self.entries.len() == 1
            }
        }
    }

    /// The dialog on screen, while it is still presented — `None` once an
    /// answer closed it, before the next pass brings the next one in line
    /// forward.
    pub(crate) fn front(&self) -> Option<&Dialog> {
        let shown = self.shown.as_ref()?;
        self.entries
            .iter()
            .find(|entry| Rc::ptr_eq(&entry.marker, shown))
            .map(|entry| &entry.dialog)
            .filter(|dialog| dialog.is_presented().snapshot())
    }

    /// Closes a whole-tree pass: an open dialog whose node did not report
    /// left the tree, and the presentation closes with the subtree that
    /// carried it. Returns what the change of the dialog on screen asks of
    /// keyboard focus.
    pub(crate) fn finish_pass(&mut self) -> DialogFocus {
        self.entries.retain(|entry| {
            if !entry.reported {
                entry.dialog.is_presented().set(false);
            }
            entry.reported
        });
        let front = self.entries.first().map(|entry| Rc::clone(&entry.marker));
        let changed = match (&front, &self.shown) {
            (Some(front), Some(shown)) => !Rc::ptr_eq(front, shown),
            (None, None) => false,
            _ => true,
        };
        let focus = match (changed, &front) {
            (false, _) => DialogFocus::Keep,
            (true, Some(_)) => DialogFocus::Enter,
            (true, None) => DialogFocus::Return(self.return_focus.take()),
        };
        self.shown = front;
        focus
    }
}

/// What a `.dialog(...)` node's flush registered for the post-flush pass:
/// the environment the card presents in — extended with the modal scope —
/// and the retained layer content. Only the dialog the [`DialogStack`] puts
/// in front registers.
pub struct RegisteredDialog<E: crate::text::TextEngine> {
    /// The environment the card is built and flushed in: the node's
    /// environment plus the `ModalInteraction` scope that makes the layer
    /// modal — its targets modal-flagged, Escape routed to the cancel path.
    pub(crate) env: Environment,
    /// Factory created at the `NativeBackend::dialog` dispatch point so
    /// [`dialog_modal_layer`] stays unreachable in apps that never use `.dialog`.
    pub(crate) build_layer: Rc<dyn Fn(DialogLook) -> RetainedSubview<E>>,
    /// The retained layer content — the dialog's scrim-plus-card body —
    /// shared with the effect so it survives across frames.
    pub(crate) content: Rc<RefCell<Option<RetainedSubview<E>>>>,
}

/// Resolves `(style, label_color, semibold)` for a dialog action button under `look`.
fn resolve_action_presentation(
    role: Option<ButtonRole>,
    emphasized: bool,
    look: &DialogLook,
) -> (ButtonStyle, Color, bool) {
    if emphasized {
        let semibold = matches!(
            look.primary_action_style,
            ButtonStyle::BorderedProminent | ButtonStyle::GlassProminent
        );
        return (
            look.primary_action_style,
            look.primary_action_color.clone(),
            semibold,
        );
    }
    match role {
        Some(ButtonRole::Destructive) => (
            look.destructive_action_style,
            look.destructive_action_color.clone(),
            false,
        ),
        _ => (
            look.default_action_style,
            look.default_action_color.clone(),
            false,
        ),
    }
}

/// One dialog action as a card button styled with `look`.
fn action_button(
    action: DialogAction,
    dialog: &Dialog,
    emphasized: bool,
    look: &DialogLook,
) -> impl View + use<> {
    let title = action.title().clone();
    let role = action.role();
    let (style, color, semibold) = resolve_action_presentation(role, emphasized, look);
    let label_title = title.clone();
    let weight = if semibold {
        FontWeight::SemiBold
    } else {
        look.action_label_weight
    };
    let label = Label::new(text(title), move || {
        let view = text(label_title.clone()).color(color.clone());
        if weight == FontWeight::Normal {
            view
        } else {
            view.weight(weight)
        }
    });
    let dialog = dialog.clone();
    let btn = button(label)
        .style(style)
        .action(move |env: Environment| dialog.run_action(&action, &env));
    match role {
        Some(role) => btn.role(role),
        None => btn,
    }
}

/// Equal-width action button layout: places up to `max_horizontal` actions
/// side-by-side at equal slot width spanning the full card width, and stacks
/// more actions vertically at full card width.
#[derive(Debug, Clone, Copy)]
struct EqualActionSlots {
    spacing: f32,
    max_horizontal: usize,
    button_min_height: f32,
}

fn count_as_f32(count: usize) -> f32 {
    f32::from(u16::try_from(count).unwrap_or(u16::MAX))
}

impl Layout for EqualActionSlots {
    fn size_that_fits(&self, proposal: ProposalSize, children: &[&dyn SubView]) -> Size {
        if children.is_empty() {
            return Size::zero();
        }
        let count_f32 = count_as_f32(children.len());
        let total_gap = self.spacing * (count_f32 - 1.0);
        if children.len() <= self.max_horizontal {
            if let Some(width) = proposal.width
                && width.is_finite()
                && width > 0.0
            {
                let slot_width = ((width - total_gap) / count_f32).max(0.0);
                let height = children
                    .iter()
                    .map(|child| {
                        child
                            .measure(ProposalSize::new(Some(slot_width), None))
                            .size
                            .height
                    })
                    .fold(self.button_min_height, f32::max);
                return Size::new(width, height);
            }
            let (max_w, max_h) =
                children
                    .iter()
                    .fold((0.0_f32, self.button_min_height), |(w, h), child| {
                        let measured = child.measure(ProposalSize::UNSPECIFIED).size;
                        (w.max(measured.width), h.max(measured.height))
                    });
            return Size::new(max_w.mul_add(count_f32, total_gap), max_h);
        }

        if let Some(width) = proposal.width
            && width.is_finite()
            && width > 0.0
        {
            let total_height: f32 = children
                .iter()
                .map(|child| {
                    child
                        .measure(ProposalSize::new(Some(width), None))
                        .size
                        .height
                        .max(self.button_min_height)
                })
                .sum();
            return Size::new(width, total_height + total_gap);
        }
        let (max_w, total_h) = children.iter().fold((0.0_f32, 0.0_f32), |(w, h), child| {
            let measured = child.measure(ProposalSize::UNSPECIFIED).size;
            (
                w.max(measured.width),
                h + measured.height.max(self.button_min_height),
            )
        });
        Size::new(max_w, total_h + total_gap)
    }

    fn resolve_extent(
        &self,
        input: PlacementInput,
        _children: &[&dyn SubView],
    ) -> Result<Rect, LayoutError> {
        Ok(input.bounds.align(input.extent()?, UnitPoint::TOP_LEADING))
    }

    fn place(
        &self,
        bounds: Rect,
        _proposal: ProposalSize,
        children: &[&dyn SubView],
    ) -> Vec<SubviewPlacement> {
        if children.is_empty() {
            return Vec::new();
        }
        let count_f32 = count_as_f32(children.len());
        let total_gap = self.spacing * (count_f32 - 1.0);
        if children.len() <= self.max_horizontal {
            let slot_width = ((bounds.width() - total_gap) / count_f32).max(0.0);
            let height = bounds.height().max(self.button_min_height);
            let slot_proposal = ProposalSize::new(Some(slot_width), Some(height));
            return (0..children.len())
                .map(|index| {
                    let index_f32 = count_as_f32(index);
                    let x = index_f32.mul_add(slot_width + self.spacing, bounds.x());
                    SubviewPlacement::new(
                        Rect::new(Point::new(x, bounds.y()), Size::new(slot_width, height)),
                        slot_proposal,
                    )
                })
                .collect();
        }

        let width = bounds.width().max(0.0);
        let mut cursor_y = bounds.y();
        let mut placements = Vec::with_capacity(children.len());
        for child in children {
            let height = child
                .measure(ProposalSize::new(Some(width), None))
                .size
                .height
                .max(self.button_min_height);
            placements.push(SubviewPlacement::new(
                Rect::new(Point::new(bounds.x(), cursor_y), Size::new(width, height)),
                ProposalSize::new(Some(width), Some(height)),
            ));
            cursor_y += height + self.spacing;
        }
        placements
    }

    fn stretch_axis(&self, _children: &[StretchAxis]) -> StretchAxis {
        StretchAxis::Horizontal
    }
}

/// The alert card the Hydrolysis modal layer draws using the active
/// [`DialogLook`] from [`WidgetTheme::dialog`], carrying the `Dialog`
/// accessibility role and labelled by the title.
struct DialogCard {
    dialog: Dialog,
    look: DialogLook,
}

impl View for DialogCard {
    fn body(self, env: &Environment) -> impl View {
        let Self { dialog, look } = self;
        // Resolving first is what lets the label read a localized title: an
        // unresolved environment-dependent `Text` has no content signal.
        let spoken = dialog
            .title()
            .resolve(env)
            .content()
            .map(|title| title.to_plain())
            .computed();
        dialog_card(&dialog, spoken, &look)
    }
}

fn dialog_actions_area(dialog: &Dialog, look: &DialogLook) -> impl View + use<> {
    let actions = dialog.resolved_actions();
    let has_destructive = actions
        .iter()
        .any(|action| action.role() == Some(ButtonRole::Destructive));
    let stacked_equal_slots = matches!(
        look.actions_layout,
        DialogActionsLayout::EqualSlots { max_horizontal, .. } if actions.len() > max_horizontal
    );
    let promote_cancel =
        has_destructive && look.emphasize_cancel_with_destructive && !stacked_equal_slots;
    let mut seen_default = false;
    let buttons: Vec<_> = actions
        .into_iter()
        .map(|action| {
            let emphasized = if promote_cancel {
                action.role() == Some(ButtonRole::Cancel)
            } else if stacked_equal_slots && has_destructive {
                false
            } else {
                let primary = action.role().is_none() && !seen_default;
                seen_default |= action.role().is_none();
                primary
            };
            action_button(action, dialog, emphasized, look)
        })
        .collect();
    match look.actions_layout {
        DialogActionsLayout::EqualSlots {
            max_horizontal,
            button_min_height,
        } => OneOf2::B(Padding::new(
            EdgeInsets::new(look.actions_top_padding, 0.0, 0.0, 0.0),
            with(
                FixedContainer::new(
                    EqualActionSlots {
                        spacing: look.actions_spacing,
                        max_horizontal,
                        button_min_height,
                    },
                    buttons,
                ),
                FillSlotChrome,
            ),
        )),
        DialogActionsLayout::Row { alignment } => OneOf2::A(
            Frame::new(Padding::new(
                EdgeInsets::new(look.actions_top_padding, 0.0, 0.0, 0.0),
                hstack(buttons).spacing(look.actions_spacing),
            ))
            .max_width(f32::INFINITY)
            .alignment(alignment),
        ),
        _ => OneOf2::A(
            Frame::new(Padding::new(
                EdgeInsets::new(look.actions_top_padding, 0.0, 0.0, 0.0),
                hstack(buttons).spacing(look.actions_spacing),
            ))
            .max_width(f32::INFINITY)
            .alignment(Alignment::Trailing),
        ),
    }
}

fn dialog_card(dialog: &Dialog, label: Computed<Str>, look: &DialogLook) -> impl View + use<> {
    let header_insets = EdgeInsets::symmetric(0.0, look.header_horizontal_inset);
    let header = if let Some(message) = dialog.message_text() {
        let headline = text(dialog.title().clone())
            .font(look.title_font.clone())
            .color(look.title_color.clone());
        let body = text(message.clone())
            .font(look.message_font.clone())
            .color(look.message_color.clone());
        OneOf2::A(Padding::new(
            header_insets,
            vstack((headline, body))
                .alignment(HorizontalAlignment::Leading)
                .spacing(look.content_spacing),
        ))
    } else {
        let title_font = look
            .title_only_font
            .clone()
            .unwrap_or_else(|| look.title_font.clone());
        let headline = text(dialog.title().clone())
            .font(title_font)
            .color(look.title_color.clone());
        let aligned = if look.center_title_only {
            OneOf2::A(
                Frame::new(headline)
                    .max_width(f32::INFINITY)
                    .alignment(Alignment::Center),
            )
        } else {
            OneOf2::B(headline)
        };
        OneOf2::B(Padding::new(header_insets, aligned))
    };
    let contents = vstack((header, dialog_actions_area(dialog, look)))
        .alignment(HorizontalAlignment::Leading)
        .spacing(look.content_spacing);

    let shape = RoundedRectangle::new(look.corner_radius);
    let padded_contents = Padding::new(look.content_padding.clone(), contents);
    let surfaced = if let Some(glass) = &look.background_glass {
        OneOf2::A(glass.clone().apply_background(padded_contents))
    } else {
        OneOf2::B(BackgroundView::new(
            padded_contents,
            shape.fill(look.container_color.clone()),
        ))
    };
    let card = if look.shadow_radius > 0.0 || look.ambient_shadow_radius > 0.0 {
        let key_shadow = Shadow::splat(look.shadow_radius)
            .color(look.shadow_color.clone())
            .offset(0.0, look.shadow_offset_y)
            .silhouette(shape);
        let ambient_shadow = Shadow::splat(look.ambient_shadow_radius)
            .color(look.ambient_shadow_color.clone())
            .offset(0.0, look.ambient_shadow_offset_y)
            .silhouette(shape);
        OneOf2::A(Metadata::new(
            Metadata::new(surfaced, ambient_shadow),
            key_shadow,
        ))
    } else {
        OneOf2::B(surfaced)
    };
    Frame::new(Metadata::new(
        Metadata::new(card, AccessibilityLabel::new(label)),
        AccessibilityRole::Dialog,
    ))
    .min_width(look.min_width)
    .max_width(look.max_width)
}

/// Builds Hydrolysis's self-drawn modal layer for `dialog` styled with `look`:
/// a full-window `Scrim` backdrop — tapping it runs the cancel path — with the
/// alert card centered above it inside `look.viewport_padding`.
pub fn dialog_modal_layer(dialog: &Dialog, look: DialogLook) -> impl View + use<> {
    let scrim_dialog = dialog.clone();
    let scrim_color = look.scrim_color.clone();
    let viewport_padding = look.viewport_padding.clone();
    zstack((
        // The scrim is a pointer target only: the card's own cancel
        // action and Escape carry dismissal for assistive technology, so
        // the backdrop must not become a focusable element ahead of them.
        Metadata::new(
            Metadata::new(
                scrim_color,
                GestureObserver::without_event(TapGesture::new(), move |env: Environment| {
                    scrim_dialog.run_cancel(&env);
                }),
            ),
            AccessibilityHidden::new(true),
        ),
        Padding::new(
            viewport_padding,
            DialogCard {
                dialog: dialog.clone(),
                look,
            },
        ),
    ))
}

/// The environment a dialog's layer content presents in: the declaring
/// node's environment plus the `ModalInteraction` scope whose escape action
/// is the dialog's cancel path — Escape, the system back gesture and the
/// scrim tap all reach `Dialog::run_cancel`, which is a no-op when the
/// dialog declared no `Cancel` action — and the [`DialogLayerScope`] marker.
pub fn dialog_modal_environment(env: &Environment, dialog: &Dialog) -> Environment {
    let escape = {
        let dialog = dialog.clone();
        shared_action(move |env: Environment| dialog.run_cancel(&env))
    };
    env.extending(ModalInteraction::new(true, escape))
        .extending(DialogLayerScope)
}

impl<E: crate::text::TextEngine> HydrolysisRenderer<E> {
    /// Draws the front `.dialog(...)` registration into the modal layer.
    /// Registered by that node's flush; drawn after the tree flush returns,
    /// so nothing the window flushed can stack above the scrim. The layer
    /// content is full-window — the scrim backdrop plus the centered card —
    /// so it measures and places at the window bounds directly.
    ///
    /// # Panics
    ///
    /// Panics when a material-group scope is still open on entry — the tree
    /// flush must have left the scope stack empty before this pass runs.
    pub(crate) fn render_dialogs(
        &mut self,
        transform: kurbo::Affine,
        safe_area: &crate::renderer::SafeAreaLayout,
    ) {
        assert!(
            self.material_group_scopes.is_empty(),
            "hydrolysis renderer: the dialog pass must start with an empty \
             material-scope stack — the tree flush leaves no scope open"
        );
        let Some(front) = self.popup_menu.front_dialog.take() else {
            return;
        };
        let window = self.window_bounds;
        let proposal = bounded_proposal(window);
        let theme = self.theme();
        let mut slot = front.content.borrow_mut();
        let content = slot.get_or_insert_with(|| (front.build_layer)(theme.dialog(&front.env)));
        let _ = content.patch_and_measure(self, &front.env, proposal);
        self.register_modal_scope(&front.env);
        self.register_hit_test_occluder(window);
        content.place_detached(
            self,
            RenderContext::new(transform, window),
            &front.env,
            proposal,
            window,
            Some(safe_area.with_frame(window)),
        );
    }
}

#[cfg(test)]
mod tests {
    use nami::Binding;
    use waterui_controls::dialog::Dialog;
    use waterui_core::{AnyView, Environment, Native, View};
    use waterui_layout::{ProposalSize, container::FixedContainer};

    use super::DialogCard;
    use crate::theme::DialogLook;

    #[test]
    fn dialog_look_overrides_card_widths() {
        let dialog = Dialog::new(&Binding::bool(true), "Confirm");
        let env = Environment::new();
        let default_view = DialogCard {
            dialog: dialog.clone(),
            look: DialogLook::default(),
        }
        .body(&env)
        .body(&env)
        .body(&env);
        let default_native = AnyView::new(default_view)
            .downcast::<Native<FixedContainer<Vec<AnyView>>>>()
            .expect("DialogCard expands to Native<FixedContainer>");
        let default_container = default_native.into_inner();
        let (default_layout, _) = default_container.as_parts();
        let default_min = default_layout
            .size_that_fits(ProposalSize::new(100.0, 200.0), &[])
            .width;
        assert!((default_min - DialogLook::default().min_width).abs() < f32::EPSILON);

        let custom_look = DialogLook {
            min_width: 340.0,
            max_width: 620.0,
            ..DialogLook::default()
        };
        let custom_view = DialogCard {
            dialog,
            look: custom_look,
        }
        .body(&env)
        .body(&env)
        .body(&env);
        let custom_native = AnyView::new(custom_view)
            .downcast::<Native<FixedContainer<Vec<AnyView>>>>()
            .expect("DialogCard expands to Native<FixedContainer>");
        let custom_container = custom_native.into_inner();
        let (custom_layout, _) = custom_container.as_parts();
        let custom_min = custom_layout
            .size_that_fits(ProposalSize::new(100.0, 200.0), &[])
            .width;
        assert!((custom_min - 340.0).abs() < f32::EPSILON);
    }

    #[test]
    fn equal_action_slots_splits_pair_horizontally_and_stacks_three_vertically() {
        use waterui_layout::{
            Layout as _, LayoutError, Point, Rect, ResolvedExtent, Size, StretchAxis, SubView,
            ViewDimensions,
        };

        struct FixedSubView(Size);
        impl SubView for FixedSubView {
            fn measure(&self, _proposal: ProposalSize) -> ViewDimensions {
                ViewDimensions::new(self.0)
            }
            fn resolve_extent(
                &self,
                bounds: Rect,
                proposal: ProposalSize,
            ) -> Result<ResolvedExtent, LayoutError> {
                ResolvedExtent::centred(bounds, self.measure(proposal).size)
            }
            fn stretch_axis(&self) -> StretchAxis {
                StretchAxis::None
            }
            fn priority(&self) -> i32 {
                0
            }
        }

        let layout = super::EqualActionSlots {
            spacing: 10.0,
            max_horizontal: 2,
            button_min_height: 44.0,
        };
        let a = FixedSubView(Size::new(60.0, 32.0));
        let b = FixedSubView(Size::new(70.0, 32.0));
        let c = FixedSubView(Size::new(80.0, 32.0));

        let pair: [&dyn SubView; 2] = [&a, &b];
        let pair_size = layout.size_that_fits(ProposalSize::new(Some(270.0), None), &pair);
        assert!((pair_size.width - 270.0).abs() < f32::EPSILON);
        assert!((pair_size.height - 44.0).abs() < f32::EPSILON);
        let pair_rects = layout.place(
            Rect::new(Point::zero(), pair_size),
            ProposalSize::new(Some(270.0), None),
            &pair,
        );
        assert_eq!(pair_rects.len(), 2);
        assert!((pair_rects[0].frame.width() - 130.0).abs() < f32::EPSILON);
        assert!((pair_rects[1].frame.x() - 140.0).abs() < f32::EPSILON);
        assert!((pair_rects[1].frame.width() - 130.0).abs() < f32::EPSILON);

        let triple: [&dyn SubView; 3] = [&a, &b, &c];
        let triple_size = layout.size_that_fits(ProposalSize::new(Some(270.0), None), &triple);
        assert!((triple_size.width - 270.0).abs() < f32::EPSILON);
        assert!((triple_size.height - 44.0f32.mul_add(3.0, 20.0)).abs() < f32::EPSILON);
        let triple_rects = layout.place(
            Rect::new(Point::zero(), triple_size),
            ProposalSize::new(Some(270.0), None),
            &triple,
        );
        assert_eq!(triple_rects.len(), 3);
        assert!((triple_rects[0].frame.width() - 270.0).abs() < f32::EPSILON);
        assert!((triple_rects[1].frame.y() - 54.0).abs() < f32::EPSILON);
        assert!((triple_rects[2].frame.y() - 108.0).abs() < f32::EPSILON);
    }

    #[test]
    fn resolve_action_presentation_maps_styles_and_semibold_emphasis() {
        use waterui_controls::{ButtonRole, ButtonStyle};

        let look = DialogLook {
            primary_action_style: ButtonStyle::BorderedProminent,
            destructive_action_style: ButtonStyle::Bordered,
            default_action_style: ButtonStyle::Bordered,
            emphasize_cancel_with_destructive: true,
            ..DialogLook::default()
        };

        let (style, _, semibold) =
            super::resolve_action_presentation(Some(ButtonRole::Cancel), true, &look);
        assert_eq!(style, ButtonStyle::BorderedProminent);
        assert!(semibold);

        let (style, _, semibold) =
            super::resolve_action_presentation(Some(ButtonRole::Destructive), false, &look);
        assert_eq!(style, ButtonStyle::Bordered);
        assert!(!semibold);

        let (style, _, semibold) =
            super::resolve_action_presentation(Some(ButtonRole::Cancel), false, &look);
        assert_eq!(style, ButtonStyle::Bordered);
        assert!(!semibold);
    }
}
