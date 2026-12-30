//! The host table: JSX resolved against the catalog, into real `WaterUI`
//! views.
//!
//! [`Components`] is the [`HostTable`] a `TsRuntime` is built with. Every
//! method here is the Rust half of one entry in HOST.md, and every component
//! it can create is one entry in [`CATALOG`](crate::catalog::CATALOG) — the
//! same table `installHost` hands JavaScript its modifier names from, and the
//! same table `water components --json` prints. A tag with no entry is an
//! error naming it, because a component that does not exist cannot be made to
//! exist by guessing.
//!
//! Nothing here reads a value out of a signal. A configuration attribute is
//! materialized as the `Binding<T>` or `Computed<T>` the constructor takes,
//! inside the host call and never before, so an attribute the tree does not
//! use creates nothing on the Rust side.

mod children;
mod collection;
mod control_flow;
mod modifiers;

use core::cell::RefCell;
use core::num::NonZeroUsize;

use nami::collection::BindingList;
use nami::{Computed, Signal as _, SignalExt as _};
use suiteki::Str;
use waterui_controls::label::{ErasedLabel, Label, TitleLabel};
use waterui_controls::{Button, Slider, Stepper, TextField, Toggle};
use waterui_core::handler::AnyViewBuilder;
use waterui_core::id::SelfId;
use waterui_core::layout::{Alignment, HorizontalAlignment, VerticalAlignment};
use waterui_core::views::ForEach;
use waterui_core::{AnyView, Environment, Error, View};
use waterui_form::picker::{Picker, PickerItem};
use waterui_form::secure::{SecureField, SecureFormField};
use waterui_layout::Spacer;
use waterui_layout::scroll::{Axis, ScrollView};
use waterui_layout::stack::{HStack, HStackLayout, VStack, VStackLayout, ZStack};
use waterui_navigation::tab::{Tab, Tabs};
use waterui_navigation::{NavigationLink, NavigationStack, NavigationView};

use waterui_controls::Divider;
use waterui_controls::avatar::Avatar;
use waterui_controls::badge::Badge;
use waterui_controls::card::Card;
use waterui_controls::disclosure::Disclosure;
use waterui_controls::link::Link;
use waterui_controls::progress::Progress;
use waterui_controls::table::{Table, TableColumn};
use waterui_core::handler::ViewBuilder as _;
#[cfg(feature = "image")]
use waterui_media::Photo;
use waterui_text::font::{Font, FontWeight};
use waterui_text::{IntoText as _, Text};
use waterui_ts::engine::{JsError, JsFunction, JsValue};
use waterui_ts::{Bridge, FromJs, HostTable, JsViewBuilder};

#[cfg(feature = "image")]
use crate::catalog::ImageAttributes;
use crate::catalog::{
    AvatarAttributes, BadgeAttributes, ButtonAttributes, CardAttributes, ColumnAttributes,
    DisclosureAttributes, HStackAttributes, LabelAttributes, LinkAttributes, ListAttributes,
    NavigationLinkAttributes, NavigationStackAttributes, PickerAttributes, PickerOption,
    ProgressAttributes, ProgressStyleValue, ScrollAxis, ScrollViewAttributes, SectionAttributes,
    SecureFieldAttributes, SliderAttributes, SpacerAttributes, StepperAttributes, TabAttributes,
    TableAttributes, TabsAttributes, TextAttributes, TextContent, TextFieldAttributes,
    ToggleAttributes, VStackAttributes, ZStackAttributes, attribute_names, component_named,
    component_names, modifier_names,
};
use collection::{ScriptSection, Spliced};

/// `WaterUI`'s component vocabulary, as the TypeScript runtime's host table.
///
/// One value, no state: what a JSX element becomes is decided entirely by the
/// catalog and the values the element carried.
#[derive(Debug, Clone, Copy, Default)]
pub struct Components;

impl HostTable for Components {
    fn modifiers(&self) -> Vec<suiteki::Str> {
        modifier_names()
    }

    fn create(
        &self,
        bridge: &Bridge,
        component: &str,
        config: &[(String, JsValue)],
        children: &[JsValue],
    ) -> Result<AnyView, Error> {
        let Some(entry) = component_named(component) else {
            return Err(Error::new(JsError::conversion(format!(
                "<{component}> is not a WaterUI component. The catalog declares: {}",
                component_names().join(", ")
            ))));
        };
        // Modifier attributes never reach here — the runtime routes them to
        // `modify` — so what is left is exactly the configuration, and a name
        // the entry does not declare is a typo that would otherwise render and
        // do nothing.
        waterui_ts::support::reject_unknown(config, component, &attribute_names(entry))?;
        Ok(build(bridge, component, config, children)?)
    }

    fn modify(
        &self,
        bridge: &Bridge,
        view: AnyView,
        name: &str,
        value: &JsValue,
    ) -> Result<AnyView, Error> {
        Ok(modifiers::apply(bridge, view, name, value)?)
    }

    fn text(&self, bridge: &Bridge, content: &JsValue) -> Result<AnyView, Error> {
        let content: Computed<TextContent> = bridge.materialize_computed(content)?;
        Ok(AnyView::new(Text::new(TextContent::flatten_computed(
            &content,
        ))))
    }

    fn show(
        &self,
        bridge: &Bridge,
        when: &JsValue,
        render: &JsFunction,
        fallback: Option<&JsFunction>,
    ) -> Result<AnyView, Error> {
        Ok(control_flow::show(bridge, when, render, fallback)?)
    }

    fn each(
        &self,
        bridge: &Bridge,
        items: &JsValue,
        render: &JsFunction,
        by: Option<&JsFunction>,
    ) -> Result<AnyView, Error> {
        Ok(collection::each(bridge, items, render, by)?)
    }

    fn suspense(
        &self,
        bridge: &Bridge,
        pending: &JsValue,
        render: &JsFunction,
        fallback: Option<&JsFunction>,
    ) -> Result<AnyView, Error> {
        Ok(control_flow::suspense(bridge, pending, render, fallback)?)
    }
}

/// One element, built from its configuration and its children.
///
/// The dispatch is split by family only to keep each arm readable; the catalog
/// is what decides whether a name exists at all.
fn build(
    bridge: &Bridge,
    component: &str,
    config: &[(String, JsValue)],
    children: &[JsValue],
) -> Result<AnyView, JsError> {
    let config = JsValue::Object(config.to_vec());
    if let Some(view) = containers(bridge, component, &config, children)? {
        return Ok(view);
    }
    if let Some(view) = leaves(bridge, component, &config, children)? {
        return Ok(view);
    }
    if let Some(view) = collections(bridge, component, &config, children)? {
        return Ok(view);
    }
    if let Some(view) = navigation(bridge, component, &config, children)? {
        return Ok(view);
    }
    controls(bridge, component, &config, children)
}

/// The gap a stack leaves when the element named none.
///
/// It is read from the layout's own `Default` rather than written here, so the
/// TypeScript stack and the Rust one cannot drift apart when the framework
/// changes its mind about the number.
fn default_vertical_spacing() -> Computed<f32> {
    VStackLayout::default().spacing
}

/// The same, for a horizontal stack.
fn default_horizontal_spacing() -> Computed<f32> {
    HStackLayout::default().spacing
}

/// The components whose children are content views.
fn containers(
    bridge: &Bridge,
    component: &str,
    config: &JsValue,
    children: &[JsValue],
) -> Result<Option<AnyView>, JsError> {
    Ok(Some(match component {
        "VStack" => {
            let attributes = VStackAttributes::from_js(config, bridge)?;
            let (spacing, alignment) = attributes.into_parts();
            let alignment = HorizontalAlignment::from(alignment.unwrap_or_default());
            let spacing = spacing.unwrap_or_else(default_vertical_spacing);
            match collection::splice(children::content(bridge, children)?) {
                Spliced::Lazy(items) => collection::into_vstack(&items, alignment, Some(spacing)),
                Spliced::Fixed(views) => AnyView::new(VStack::new(alignment, spacing, views)),
            }
        }
        "HStack" => {
            let attributes = HStackAttributes::from_js(config, bridge)?;
            let (spacing, alignment) = attributes.into_parts();
            let alignment = VerticalAlignment::from(alignment.unwrap_or_default());
            let spacing = spacing.unwrap_or_else(default_horizontal_spacing);
            match collection::splice(children::content(bridge, children)?) {
                Spliced::Lazy(items) => collection::into_hstack(&items, alignment, Some(spacing)),
                Spliced::Fixed(views) => AnyView::new(HStack::new(alignment, spacing, views)),
            }
        }
        "ZStack" => {
            let attributes = ZStackAttributes::from_js(config, bridge)?;
            let alignment = Alignment::from(attributes.alignment().unwrap_or_default());
            match collection::splice(children::content(bridge, children)?) {
                Spliced::Lazy(items) => collection::into_zstack(&items, alignment),
                Spliced::Fixed(views) => AnyView::new(ZStack::new(alignment, views)),
            }
        }
        "ScrollView" => {
            let attributes = ScrollViewAttributes::from_js(config, bridge)?;
            let content = VStack::new(
                HorizontalAlignment::Center,
                default_vertical_spacing(),
                children::content(bridge, children)?,
            );
            let axis = match attributes.axis().unwrap_or_default() {
                ScrollAxis::Vertical => Axis::Vertical,
                ScrollAxis::Horizontal => Axis::Horizontal,
                ScrollAxis::Both => Axis::All,
            };
            AnyView::new(ScrollView::new(axis, content))
        }
        "Card" => {
            let attributes = CardAttributes::from_js(config, bridge)?;
            let content = VStack::new(
                HorizontalAlignment::Leading,
                default_vertical_spacing(),
                children::content(bridge, children)?,
            );
            let (title, subtitle) = attributes.into_parts();
            let mut card = Card::new(content);
            if let Some(title) = title {
                card = card.title(title);
            }
            if let Some(subtitle) = subtitle {
                card = card.subtitle(subtitle);
            }
            AnyView::new(card)
        }
        _ => return Ok(None),
    }))
}

/// The components that carry no views: gaps, rules, text and pictures.
fn leaves(
    bridge: &Bridge,
    component: &str,
    config: &JsValue,
    children: &[JsValue],
) -> Result<Option<AnyView>, JsError> {
    Ok(Some(match component {
        "Spacer" => {
            let attributes = SpacerAttributes::from_js(config, bridge)?;
            children::none(component, children)?;
            AnyView::new(Spacer::new(attributes.min_length().unwrap_or_default()))
        }
        "Divider" => {
            children::none(component, children)?;
            AnyView::new(Divider)
        }
        "Text" => {
            let (font, weight, line_limit) = TextAttributes::from_js(config, bridge)?.into_parts();
            let content = children::text(bridge, children)?;
            let mut text = content.unwrap_or_else(|| Text::verbatim(""));
            if let Some(font) = font {
                text = text.font(font.map(Font::from).computed());
            }
            if let Some(weight) = weight {
                text = text.weight(weight.map(FontWeight::from).computed());
            }
            if let Some(line_limit) = line_limit {
                if line_limit.snapshot() == Some(0) {
                    return Err(JsError::conversion(
                        "<Text lineLimit> must be a positive integer (at least 1) or null",
                    ));
                }
                text = text.line_limit(
                    line_limit
                        .map(|limit| {
                            limit
                                .and_then(|count| usize::try_from(count).ok())
                                .and_then(NonZeroUsize::new)
                        })
                        .computed(),
                );
            }
            AnyView::new(text)
        }
        "Label" => {
            let attributes = LabelAttributes::from_js(config, bridge)?;
            let label = children::label(bridge, component, None, children)?;
            AnyView::new(match attributes.into_icon() {
                Some(icon) => label.icon(Rebuilt(icon)).erase(),
                None => label,
            })
        }
        "Badge" => {
            let attributes = BadgeAttributes::from_js(config, bridge)?;
            children::none(component, children)?;
            let (value, content) = attributes.into_parts();
            AnyView::new(Badge::new(value, Rebuilt(content)))
        }
        "Avatar" => {
            let attributes = AvatarAttributes::from_js(config, bridge)?;
            children::none(component, children)?;
            #[cfg(feature = "image")]
            let (name, image) = attributes.into_parts();
            #[cfg(not(feature = "image"))]
            let name = attributes.into_name();
            let avatar = Avatar::new(Text::computed(name), || ());
            #[cfg(feature = "image")]
            let avatar = match image {
                Some(source) => avatar.image(source.map(|url| url.0).computed()),
                None => avatar,
            };
            AnyView::new(avatar)
        }
        #[cfg(feature = "image")]
        "Image" => {
            let attributes = ImageAttributes::from_js(config, bridge)?;
            children::none(component, children)?;
            let photo = Photo::new(attributes.src().map(|url| url.0).computed());
            AnyView::new(if attributes.resizable().unwrap_or(false) {
                photo.resizable()
            } else {
                photo
            })
        }
        _ => return Ok(None),
    }))
}

/// The components built out of their children rather than wrapping them:
/// lists, tables and trees.
fn collections(
    bridge: &Bridge,
    component: &str,
    config: &JsValue,
    children: &[JsValue],
) -> Result<Option<AnyView>, JsError> {
    Ok(Some(match component {
        "List" => {
            let attributes = ListAttributes::from_js(config, bridge)?;
            // A list rebuilds a row whenever it realizes it again — after a
            // scroll recycles it, after an edit — and a view that crossed from
            // JavaScript is realized once. `<For>` is what can answer that: its
            // rows are rendered by calling back into the module, as often as
            // the list asks. So a list's content is either a `<For>` or one or
            // more `<Section>`s carrying `<For>` rows.
            let content = children::content(bridge, children)?;
            if content.iter().any(AnyView::is::<Carried<ScriptSection>>) {
                let sections = content
                    .into_iter()
                    .map(|child| Carried::<ScriptSection>::take_from(child, "Section", "List"))
                    .collect::<Result<Vec<_>, _>>()?;
                collection::into_sectioned_list(sections, attributes)?
            } else {
                match collection::splice(content) {
                    Spliced::Lazy(items) => collection::into_list(&items, attributes),
                    Spliced::Fixed(_) => {
                        return Err(JsError::conversion(
                            "<List> takes <For> or <Section> children. A list realizes a row again \
                             whenever it needs it — after a scroll recycles it, after an edit — and a \
                             view written straight into the list can be realized only once, so the \
                             rows come from <For each={…}>, which renders each one on demand",
                        ));
                    }
                }
            }
        }
        "Section" => {
            let attributes = SectionAttributes::from_js(config, bridge)?;
            let section =
                collection::into_section(attributes, children::content(bridge, children)?)?;
            AnyView::new(Carried::new(section))
        }
        "Table" => {
            TableAttributes::from_js(config, bridge)?;
            let carried = children::content(bridge, children)?
                .into_iter()
                .map(|child| Carried::<(Text, Vec<Text>)>::take_from(child, "Column", "Table"))
                .collect::<Result<Vec<_>, _>>()?;
            let row_count = carried
                .iter()
                .map(|(_, cells)| cells.len())
                .max()
                .unwrap_or(0);
            let rows: Vec<SelfId<usize>> = (0..row_count).map(SelfId::new).collect();
            let columns: Vec<TableColumn<SelfId<usize>, _, Text>> = carried
                .into_iter()
                .map(|(label, cells)| {
                    let cells = std::rc::Rc::new(cells);
                    TableColumn::new(label, move |row: &SelfId<usize>| {
                        cells
                            .get((*row).into_inner())
                            .cloned()
                            .unwrap_or_else(|| Text::verbatim(""))
                    })
                })
                .collect();
            AnyView::new(Table::new(rows, columns))
        }
        "Column" => {
            let attributes = ColumnAttributes::from_js(config, bridge)?;
            children::none(component, &[])?;
            AnyView::new(Carried::new((
                attributes.into_label().into_text(),
                children::texts(bridge, children)?,
            )))
        }
        _ => return Ok(None),
    }))
}

/// The navigation containers, whose destinations are builders rather than
/// views.
fn navigation(
    bridge: &Bridge,
    component: &str,
    config: &JsValue,
    children: &[JsValue],
) -> Result<Option<AnyView>, JsError> {
    Ok(Some(match component {
        "NavigationStack" => {
            let attributes = NavigationStackAttributes::from_js(config, bridge)?;
            let root = VStack::new(
                HorizontalAlignment::Center,
                default_vertical_spacing(),
                children::content(bridge, children)?,
            );
            AnyView::new(NavigationStack::new(NavigationView::new(
                title_of(attributes.into_title()),
                root,
            )))
        }
        "NavigationLink" => {
            let attributes = NavigationLinkAttributes::from_js(config, bridge)?;
            let label = children::label(bridge, component, None, children)?;
            let (destination, title) = attributes.into_parts();
            let title = title_of(title);
            AnyView::new(NavigationLink::new(label, move || {
                NavigationView::new(title.clone(), destination.build())
            }))
        }
        "Tabs" => {
            let attributes = TabsAttributes::from_js(config, bridge)?;
            let pairs = children::content(bridge, children)?
                .into_iter()
                .map(|child| Carried::<(Str, ScriptTab)>::take_from(child, "Tab", "Tabs"))
                .collect::<Result<Vec<_>, _>>()?;
            let tabs: std::collections::BTreeMap<Str, ScriptTab> = pairs.iter().cloned().collect();
            let ids = pairs
                .into_iter()
                .map(|(value, _)| SelfId::new(value))
                .collect::<Vec<_>>();
            AnyView::new(Tabs::new(
                attributes.value(),
                ForEach::new(BindingList::from(ids), move |id: SelfId<Str>| {
                    tabs.get(&id.into_inner())
                        .expect("the ids are built from the keys of this same `tabs` map, so every id has its tab")
                        .clone()
                }),
            ))
        }
        "Tab" => {
            let attributes = TabAttributes::from_js(config, bridge)?;
            let label = children::label(bridge, component, None, children)?;
            let (value, content, title) = attributes.into_parts();
            let title = title_of(title);
            AnyView::new(Carried::new((
                value,
                Tab::new(
                    label,
                    AnyViewBuilder::new(move || {
                        NavigationView::new(title.clone(), content.build())
                    }),
                ),
            )))
        }
        _ => return Ok(None),
    }))
}

/// A tab a script declares: its root is built by a closure the script's
/// attributes chose at run time, so every scripted tab shares one builder
/// type.
type ScriptTab = Tab<AnyViewBuilder<NavigationView<AnyView>>, ErasedLabel>;

/// A navigation title, which every destination carries whether or not the
/// element named one.
fn title_of(title: Option<crate::catalog::TextContent>) -> Text {
    title.map_or_else(|| Text::verbatim(""), Text::new)
}

/// The controls, every one of which takes a label at construction.
fn slider(bridge: &Bridge, config: &JsValue, children: &[JsValue]) -> Result<AnyView, JsError> {
    let (value, range, step, label) = SliderAttributes::from_js(config, bridge)?.into_parts();
    let label = children::label(bridge, "Slider", label, children)?;
    let mut slider = Slider::new(label, &value);
    if let Some(range) = range {
        let [start, end] = range.snapshot();
        if !start.is_finite() || !end.is_finite() || start > end {
            return Err(JsError::conversion(
                "<Slider range> expects `[min, max]` with finite numbers and `min <= max`",
            ));
        }
        slider = slider.range(range.map(|[start, end]| start..=end).computed());
    }
    if let Some(step) = step {
        let initial = step.snapshot();
        if !initial.is_finite() || initial <= 0.0 {
            return Err(JsError::conversion(
                "<Slider step> must be a finite number greater than 0",
            ));
        }
        slider = slider.step(step);
    }
    Ok(AnyView::new(slider))
}

/// Builds a `<Stepper>` control from validated range and step attributes.
fn stepper(bridge: &Bridge, config: &JsValue, children: &[JsValue]) -> Result<AnyView, JsError> {
    let (value, range, step, label) = StepperAttributes::from_js(config, bridge)?.into_parts();
    let label = children::label(bridge, "Stepper", label, children)?;
    let mut stepper = Stepper::new(label, &value);
    if let Some(range) = range {
        let [start, end] = range.snapshot();
        if start > end {
            return Err(JsError::conversion(
                "<Stepper range> expects `[min, max]` with `min <= max`",
            ));
        }
        stepper = stepper.range(range.map(|[start, end]| start..=end).computed());
    }
    if let Some(step) = step {
        stepper = stepper.step(step);
    }
    Ok(AnyView::new(stepper))
}

/// The controls, every one of which takes a label at construction.
fn controls(
    bridge: &Bridge,
    component: &str,
    config: &JsValue,
    children: &[JsValue],
) -> Result<AnyView, JsError> {
    match component {
        "Button" => {
            let (on_tap, label) = ButtonAttributes::from_js(config, bridge)?.into_parts();
            let label = children::label(bridge, component, label, children)?;
            Ok(AnyView::new(
                Button::new(label).action(move || on_tap.call(())),
            ))
        }
        "Toggle" => {
            let (value, mixed, label) = ToggleAttributes::from_js(config, bridge)?.into_parts();
            let label = children::label(bridge, component, label, children)?;
            let toggle = Toggle::new(label, &value);
            Ok(AnyView::new(match mixed {
                Some(mixed) => toggle.mixed(mixed),
                None => toggle,
            }))
        }
        "Slider" => slider(bridge, config, children),
        "Stepper" => stepper(bridge, config, children),
        "TextField" => {
            let (value, prompt, label) = TextFieldAttributes::from_js(config, bridge)?.into_parts();
            let label = children::label(bridge, component, label, children)?;
            let field = TextField::new(label, &value);
            Ok(AnyView::new(match prompt {
                Some(prompt) => field.prompt(Text::new(TextContent::flatten_computed(&prompt))),
                None => field,
            }))
        }
        "SecureField" => {
            let (value, prompt, label) =
                SecureFieldAttributes::from_js(config, bridge)?.into_parts();
            let label = children::label(bridge, component, label, children)?;
            let secure_value = <Str as SecureFormField>::into_secure_binding(&value);
            let field = SecureField::new(label, &secure_value);
            Ok(AnyView::new(match prompt {
                Some(prompt) => field.prompt(Text::new(TextContent::flatten_computed(&prompt))),
                None => field,
            }))
        }
        "Picker" => {
            let mut attributes = PickerAttributes::from_js(config, bridge)?;
            let label = children::label(bridge, component, attributes.take_label(), children)?;
            let picker = Picker::new(label, options(attributes.options()), attributes.value());
            let picker = match attributes.style() {
                Some(style) => picker.style(style.into()),
                None => picker,
            };
            Ok(AnyView::new(picker))
        }
        "Progress" => {
            let attributes = ProgressAttributes::from_js(config, bridge)?;
            let label = children::label_or_none(bridge, children)?;
            progress_of(attributes, label)
        }
        "Link" => {
            let attributes = LinkAttributes::from_js(config, bridge)?;
            let label = children::label(bridge, component, None, children)?;
            Ok(AnyView::new(Link::new(
                label,
                attributes.into_url().map(|url| url.0).computed(),
            )))
        }
        "Disclosure" => {
            let attributes = DisclosureAttributes::from_js(config, bridge)?;
            let label = children::label(bridge, component, None, children)?;
            let (content, expanded) = attributes.into_parts();
            let disclosure = Disclosure::new(label, content);
            Ok(AnyView::new(match expanded {
                Some(expanded) => disclosure.expanded(&expanded),
                None => disclosure,
            }))
        }
        // `create` checked the catalog before dispatching, so a name reaching
        // here is one the catalog declares and this match does not build.
        other => Err(JsError::new(
            "Error",
            format!(
                "<{other}> is in the component catalog but the host table does not build it, \
                 which is a bug in waterui-ts rather than in the view that named it"
            ),
        )),
    }
}

/// A `<Progress>`, determinate or not, with whatever style it asked for.
///
/// A total is a separate Rust type — `ProgressWithTotal` — because a progress
/// counted out of something is a different thing from one counted from zero to
/// one, and the two carry different styles: `loading` is indeterminate, so it
/// has no meaning beside a total and the pair is refused rather than silently
/// dropping one of them.
fn progress_of(
    attributes: ProgressAttributes,
    label: Option<Label<TitleLabel>>,
) -> Result<AnyView, JsError> {
    let (value, total, style) = attributes.into_parts();
    let style = style.unwrap_or_default();
    let Some(value) = value else {
        let progress = Progress::infinity();
        return Ok(match label {
            Some(label) => AnyView::new(progress.label(label)),
            None => AnyView::new(progress),
        });
    };
    if let Some(total) = total {
        let progress = Progress::new(value).total(total);
        let progress = match style {
            ProgressStyleValue::Linear => progress.linear(),
            ProgressStyleValue::Circular => progress.circular(),
            ProgressStyleValue::Loading => {
                return Err(JsError::conversion(
                    "<Progress style=\"loading\"> is indeterminate, so it cannot also carry a \
                     `total`: drop the total, or name the style the bar should take",
                ));
            }
        };
        return Ok(match label {
            Some(label) => AnyView::new(progress.label(label)),
            None => AnyView::new(progress),
        });
    }
    let progress = Progress::new(value);
    let progress = match style {
        ProgressStyleValue::Linear => progress.linear(),
        ProgressStyleValue::Circular => progress.circular(),
        ProgressStyleValue::Loading => progress.loading(),
    };
    Ok(match label {
        Some(label) => AnyView::new(progress.label(label)),
        None => AnyView::new(progress),
    })
}

/// A JavaScript builder used where the framework takes a view it may build
/// again.
///
/// `Badge` keeps an `AnyViewBuilder` and builds its content whenever it needs
/// it, so the content it is handed must be `Clone` and must produce a fresh
/// subtree per build. That is exactly a [`JsViewBuilder`], and this is the
/// view it presents as.
#[derive(Clone)]
struct Rebuilt(JsViewBuilder);

impl core::fmt::Debug for Rebuilt {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Rebuilt").finish_non_exhaustive()
    }
}

impl View for Rebuilt {
    fn body(self, _env: &Environment) -> impl View {
        self.0.build()
    }
}

/// A value one component builds for its parent to take.
///
/// `<Column>` and `<Tab>` are not views: they are the pieces `Table` and
/// `Tabs` are assembled from. They still cross as handles, because every child
/// does, so each carries its value in a slot the parent empties.
struct Carried<T: 'static>(RefCell<Option<T>>);

impl<T: 'static> Carried<T> {
    /// Puts `value` in a fresh carrier.
    const fn new(value: T) -> Self {
        Self(RefCell::new(Some(value)))
    }

    /// Takes the value a child carried, or says which parent it belongs under.
    fn take_from(child: AnyView, element: &str, parent: &str) -> Result<T, JsError> {
        let carried = child.downcast::<Self>().map_err(|view| {
            JsError::conversion(format!(
                "<{parent}> takes <{element}> children, found {}",
                view.name()
            ))
        })?;
        carried.0.borrow_mut().take().ok_or_else(|| {
            JsError::conversion(format!("this <{element}> is already part of a <{parent}>"))
        })
    }
}

impl<T: 'static> View for Carried<T> {
    /// # Contract
    ///
    /// A carrier is taken by its parent, never realized. Reaching here with
    /// the value still in it means the element was written somewhere its
    /// parent cannot see it: a debug build panics, and a release build logs
    /// the error and renders nothing.
    fn body(self, _env: &Environment) -> impl View {
        if self.0.borrow().is_some() {
            waterui_core::contract_violation!(
                "this element is a piece of the component that contains it, and was written outside \
                 one: a <Column> belongs in a <Table>, a <Section> in a <List>, and a <Tab> in a <Tabs>; it renders nothing"
            );
        }
        // A carrier its parent already emptied renders nothing, which is what
        // it always was: the value went to the parent, and nothing is left to
        // draw at the position the child occupied.
    }
}

/// The options of a `<Picker>`, as the tagged views it selects between.
///
/// The selection crosses as the option's own value, a string: the C ABI
/// carries `Id`s rather than an application's type, and `Picker::new` is
/// generic exactly so that erasure stays below the authoring layer. Here the
/// authored type *is* the string, and `Mapping` still does the erasure.
fn options(options: &Computed<Vec<PickerOption>>) -> Computed<Vec<PickerItem<Str>>> {
    options
        .map(|options| {
            options
                .into_iter()
                .map(|option| {
                    let (value, label) = option.into_parts();
                    PickerItem::new(value, Text::new(label))
                })
                .collect()
        })
        .computed()
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroUsize;

    use nami::Signal as _;
    use waterui_controls::label::{ErasedLabel, Label};
    use waterui_controls::list::ListConfig;
    use waterui_controls::{Slider, Stepper};
    use waterui_core::{AnyView, Environment, Metadata, Retain, View};
    use waterui_form::secure::SecureField;
    use waterui_text::text::Text;
    use waterui_ts::engine::{JsRuntime as _, JsValue};
    use waterui_ts::{HostTable as _, TsRuntime};

    use super::{Carried, Components};

    const RUNTIME_FIXTURE: &str = include_str!("../../tests/fixtures/runtime.js");

    fn runtime_with_fixture() -> TsRuntime {
        let runtime = TsRuntime::new(Environment::new(), Components).expect("runtime constructs");
        runtime.load(RUNTIME_FIXTURE).expect("fixture bundle loads");
        runtime
    }

    fn eval_entries(runtime: &TsRuntime, expr: &str, name: &str) -> Vec<(String, JsValue)> {
        match runtime
            .bridge()
            .engine()
            .eval(expr, name)
            .expect("eval config object")
        {
            JsValue::Object(entries) => entries,
            other => panic!("expected config object in `{name}`, got {other:?}"),
        }
    }

    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "written outside"))]
    fn a_carrier_nobody_took_renders_nothing() {
        let body = Carried::new(1_u32).body(&Environment::new());
        assert!(AnyView::new(body).is::<()>());
    }

    #[test]
    fn text_applies_typography_and_rejects_zero_line_limit() {
        let runtime = runtime_with_fixture();
        let bridge = runtime.bridge();

        let config = eval_entries(
            &runtime,
            "({ font: 'headline', weight: 'semiBold', lineLimit: 2 })",
            "text_typography",
        );
        let built = Components
            .create(
                bridge,
                "Text",
                &config,
                &[JsValue::String(String::from("Hello"))],
            )
            .expect("Text builds with typography");
        let text_view = built.downcast::<Text>().expect("builds Text");
        let text_config = text_view.resolve(&Environment::new());
        assert_eq!(text_config.line_limit().snapshot(), NonZeroUsize::new(2));

        let bad_config = eval_entries(&runtime, "({ lineLimit: 0 })", "text_bad_limit");
        let error = Components
            .create(
                bridge,
                "Text",
                &bad_config,
                &[JsValue::String(String::from("Hello"))],
            )
            .expect_err("lineLimit: 0 must be refused");
        assert!(
            error.to_string().contains("lineLimit"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn label_accepts_optional_icon_builder() {
        let runtime = runtime_with_fixture();
        let bridge = runtime.bridge();
        let _scope = bridge.open_scope();

        let plain = Components
            .create(
                bridge,
                "Label",
                &[],
                &[JsValue::String(String::from("Settings"))],
            )
            .expect("plain Label builds")
            .downcast::<Label<ErasedLabel>>()
            .expect("builds Label<ErasedLabel>");
        assert!(!plain.has_icon());

        let config = eval_entries(
            &runtime,
            "({ icon: () => globalThis.__waterui_host.create('Text', {}, ['*']) })",
            "label_icon",
        );
        let with_icon = Components
            .create(
                bridge,
                "Label",
                &config,
                &[JsValue::String(String::from("Settings"))],
            )
            .expect("Label with icon builds")
            .downcast::<Label<ErasedLabel>>()
            .expect("builds Label<ErasedLabel>");
        assert!(with_icon.has_icon());
    }

    #[test]
    fn slider_and_stepper_accept_and_validate_range_and_step() {
        let runtime = runtime_with_fixture();
        let bridge = runtime.bridge();
        let _scope = bridge.open_scope();

        let slider_cfg = eval_entries(
            &runtime,
            "globalThis.__slider = globalThis.__waterui_runtime.createSignal(25); \
             ({ value: globalThis.__slider, range: [0, 100], step: 5 })",
            "slider_valid",
        );
        let slider_view = Components
            .create(
                bridge,
                "Slider",
                &slider_cfg,
                &[JsValue::String(String::from("Volume"))],
            )
            .expect("Slider with range and step builds");
        assert!(slider_view.is::<Slider<ErasedLabel, (), ()>>());

        let bad_slider_range = eval_entries(
            &runtime,
            "({ value: globalThis.__slider, range: [10, 0] })",
            "slider_bad_range",
        );
        assert!(
            Components
                .create(
                    bridge,
                    "Slider",
                    &bad_slider_range,
                    &[JsValue::String(String::from("Volume"))],
                )
                .is_err()
        );

        let bad_slider_step = eval_entries(
            &runtime,
            "({ value: globalThis.__slider, step: 0 })",
            "slider_bad_step",
        );
        assert!(
            Components
                .create(
                    bridge,
                    "Slider",
                    &bad_slider_step,
                    &[JsValue::String(String::from("Volume"))],
                )
                .is_err()
        );

        let stepper_cfg = eval_entries(
            &runtime,
            "globalThis.__stepper = globalThis.__waterui_runtime.createSignal(3); \
             ({ value: globalThis.__stepper, range: [1, 10], step: 2 })",
            "stepper_valid",
        );
        let stepper_view = Components
            .create(
                bridge,
                "Stepper",
                &stepper_cfg,
                &[JsValue::String(String::from("Guests"))],
            )
            .expect("Stepper with range and step builds");
        assert!(stepper_view.is::<Stepper<ErasedLabel, i32>>());

        let bad_stepper_range = eval_entries(
            &runtime,
            "({ value: globalThis.__stepper, range: [10, 1] })",
            "stepper_bad_range",
        );
        assert!(
            Components
                .create(
                    bridge,
                    "Stepper",
                    &bad_stepper_range,
                    &[JsValue::String(String::from("Guests"))],
                )
                .is_err()
        );
    }

    #[test]
    fn secure_field_builds_and_refuses_missing_label() {
        let runtime = runtime_with_fixture();
        let bridge = runtime.bridge();
        let _scope = bridge.open_scope();

        let cfg = eval_entries(
            &runtime,
            "globalThis.__secret = globalThis.__waterui_runtime.createSignal('hunter2'); \
             ({ value: globalThis.__secret, prompt: 'Enter password' })",
            "secure_field_valid",
        );
        let built = Components
            .create(
                bridge,
                "SecureField",
                &cfg,
                &[JsValue::String(String::from("Password"))],
            )
            .expect("SecureField builds");
        assert!(built.is::<SecureField<ErasedLabel>>());

        assert!(
            Components.create(bridge, "SecureField", &cfg, &[]).is_err(),
            "SecureField without a label must be refused"
        );
    }

    #[test]
    fn sectioned_list_builds_sections_and_rejects_invalid_children_or_list_handlers() {
        let runtime = runtime_with_fixture();
        let bridge = runtime.bridge();
        let _scope = bridge.open_scope();

        let section_handle = bridge
            .engine()
            .eval(
                "globalThis.__expanded = globalThis.__waterui_runtime.createSignal(true); \
                 const list = globalThis.__waterui_host.each( \
                     ['One', 'Two'], \
                     (item) => ({ handle: globalThis.__waterui_host.create('Text', {}, [item]), dispose: () => {} }), \
                     undefined \
                 ); \
                 globalThis.__waterui_host.create( \
                     'Section', \
                     { title: 'Group', footer: 'Done', expanded: globalThis.__expanded }, \
                     [list] \
                 )",
                "section_build",
            )
            .expect("eval Section");

        let list_view = Components
            .create(bridge, "List", &[], &[section_handle])
            .expect("List with Section builds");
        let meta = list_view
            .downcast::<Metadata<Retain, super::collection::SectionedList>>()
            .expect("sectioned list retains <For> subscriptions");
        let list = meta.content;
        let config: ListConfig<_> = list.config();
        let section = config.sections().section(0).expect("section 0 exists");
        assert!(section.label().is_some());
        assert!(section.footer().is_some());
        assert!(section.expanded().is_some());

        // A static view inside <Section> is refused.
        let static_text = bridge
            .engine()
            .eval(
                "globalThis.__waterui_host.create('Text', {}, ['Inline'])",
                "section_static_text",
            )
            .expect("Text handle builds");
        assert!(
            Components
                .create(bridge, "Section", &[], &[static_text])
                .is_err()
        );

        // List-level onDelete is refused on sectioned lists.
        let bad_list = eval_entries(&runtime, "({ onDelete: () => {} })", "list_section_delete");
        let section_handle_2 = bridge
            .engine()
            .eval(
                "globalThis.__waterui_host.create('Section', { title: 'Empty' }, [])",
                "section_empty",
            )
            .expect("empty Section builds");
        assert!(
            Components
                .create(bridge, "List", &bad_list, &[section_handle_2])
                .is_err()
        );
    }
}
