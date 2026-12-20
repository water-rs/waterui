//! Snippets from `.claude/skills/waterui/references/components.md`, in file
//! order. Transcription conventions are documented in the crate README.

extern crate alloc;

use waterui::app::{App, AppMenuBar, Windows};
use waterui::prelude::*;

use waterui_icons_lucide as lucide;
use waterui_icons_material_icon as mdi;

/// Glue: the record type components.md's collection snippets refer to.
#[derive(Clone, Identifiable)]
pub struct Record {
    #[id]
    pub id: u64,
    pub title: Str,
}

// ---------------------------------------------------------------------------
// components.md § "## Layout containers" — rust block 1/39
// Listing: three container constructors.
// ---------------------------------------------------------------------------
pub fn components_block_01() {
    let (a, b, c) = (text("a"), text("b"), text("c"));
    let _ = {
        hstack((a, b, c)) // horizontal
    };
    let (a, b, c) = (text("a"), text("b"), text("c"));
    let _ = {
        vstack((a, b, c)) // vertical
    };
    let (back, front) = (text("back"), text("front"));
    let _ = {
        zstack((back, front)) // depth, later children on top
    };
}

// ---------------------------------------------------------------------------
// components.md § "## Layout containers" — rust block 2/39
// Method-fragment listing applied to a stack receiver.
// ---------------------------------------------------------------------------
pub fn components_block_02() {
    let stack = vstack((text("a"), text("b")));
    let _ = { stack.spacing(8.0) };
    let stack = vstack((text("a"), text("b")));
    let _ = {
        stack.leading() // or .alignment(Leading); hstack aligns vertically: .top() / .centered() / .bottom()
    };
    let stack = vstack((text("a"), text("b")));
    let _ = { stack.padding() };
    let stack = vstack((text("a"), text("b")));
    let _ = { stack.padding_with(16.0) };
    let stack = vstack((text("a"), text("b")));
    let _ = { stack.padding_with(EdgeInsets::vertical(10.0).with_horizontal(16.0)) };
    let stack = vstack((text("a"), text("b")));
    let _ = { stack.padding_on(waterui::layout::EdgeSet::TOP, 8.0) };
    let stack = vstack((text("a"), text("b")));
    let _ = {
        stack.padding_on(
            waterui::layout::EdgeSet::LEADING | waterui::layout::EdgeSet::TOP,
            12.0,
        )
    };
}

// ---------------------------------------------------------------------------
// components.md § "## Layout containers" — rust block 3/39
// ---------------------------------------------------------------------------
pub fn components_block_03() {
    struct Tab;
    impl Tab {
        fn label(&self) -> &'static str {
            "tab"
        }
    }
    // Glue: a helper whose branches differ, unified by a `OneOfN`.
    fn photo_tile(i: usize) -> impl View {
        if i.is_multiple_of(2) {
            OneOf2::A(text!("tile {i}"))
        } else {
            OneOf2::B(Divider)
        }
    }
    let tabs = [Tab, Tab];

    let row: HStack<_> = tabs
        .iter()
        .map(|t| button(t.label()).action(|| {}))
        .collect();
    let tiles: VStack<_> = (0..6).map(photo_tile).collect(); // photo_tile: fn(usize) -> impl View

    let _ = (row, tiles);
}

// ---------------------------------------------------------------------------
// components.md § "## Layout containers" — rust block 4/39
// Listing: four spacing/separator forms.
// ---------------------------------------------------------------------------
pub fn components_block_04() {
    let _ = {
        spacer() // flexible, absorbs leftover space
    };
    let _ = {
        spacer_min(12.0) // flexible with a floor
    };
    let _ = {
        spacer().height(16.0) // fixed vertical gap; .width(12.0) for horizontal
    };
    let _ = {
        Divider // a separator line (a unit struct, no call)
    };
    // The `.width(12.0)` alternative named in the trailing comment.
    let _ = spacer().width(12.0);
}

// ---------------------------------------------------------------------------
// components.md § "## Layout containers" — rust block 5/39
// Frame-modifier listing applied to fresh receivers.
// ---------------------------------------------------------------------------
pub fn components_block_05() {
    let (w, h) = (100.0_f32, 40.0_f32);

    let view = Divider;
    let _ = { view.size(w, h) };
    let view = Divider;
    let _ = { view.width(w) };
    let view = Divider;
    let _ = { view.height(h) };

    let view = Divider;
    let _ = { view.min_size(w, h) };
    let view = Divider;
    let _ = { view.max_size(w, h) };

    let view = Divider;
    let _ = {
        view.min_width(w) // single-axis floors
    };
    let view = Divider;
    let _ = { view.min_height(h) };

    let view = Divider;
    let _ = {
        view.max_width(w) // single-axis caps
    };
    let view = Divider;
    let _ = { view.max_height(h) };

    let view = Divider;
    let _ = {
        view.max_width(f32::INFINITY) // idiom: stretch to full container width
    };

    // Prose: every sizing shortcut on a view takes signals, and `.alignment(...)` takes tokens.
    let height_signal = Binding::f32(80.0);
    let _ = Divider.height(height_signal.clone());
    let _ = Divider.width(120.0).max_height(height_signal);
    let _ = Divider.alignment(TopLeading);

    // Prose (not counted): views also take `.ideal_width(w)` / `.ideal_height(h)`.
    let _ = Divider.ideal_width(w);
    let _ = Divider.ideal_height(h);
}

// ---------------------------------------------------------------------------
// components.md § "## Layout containers" — rust block 6/39
// Listing: two sizing modifiers applied to fresh receivers.
// ---------------------------------------------------------------------------
pub fn components_block_06() {
    let view = Divider;
    let _ = {
        view.aspect_ratio(16.0 / 9.0) // width : height; defaults to ContentMode::Fit
    };
    let view = Divider;
    let _ = {
        view.aspect_ratio(1.0).content_mode(ContentMode::Fill) // returns AspectRatio; Fill covers the offer
    };
    let view = Divider;
    let _ = {
        view.layout_priority(1) // a stack compresses its lowest-priority children first
    };

    // components.md § "## Layout containers" — report_size adaptive layout snippet.
    fn two_column() -> impl View {
        hstack((text("Left"), text("Right")))
    }
    fn one_column() -> impl View {
        vstack((text("Top"), text("Bottom")))
    }
    let size = Binding::container(Size::zero());
    let adaptive = when(size.map(|s| s.width > 600.0), two_column)
        .otherwise(one_column)
        .max_width(f32::INFINITY)
        .report_size(&size);
    let _ = adaptive;
}

// ---------------------------------------------------------------------------
// components.md § "## Layout containers" (prose): alignment guides. Not
// counted as a rust block.
// ---------------------------------------------------------------------------
pub fn components_alignment_guide_prose() {
    let _ =
        text("x").horizontal_alignment_guide(HorizontalAlignment::Leading, |d| d.size.width / 2.0);
    let _ = text("x").vertical_alignment_guide(VerticalAlignment::Center, |d| {
        d.vertical(VerticalAlignment::Bottom)
    });
    let _ = text("x").horizontal_alignment_guide(HorizontalAlignment::Leading, |d| {
        d.horizontal(HorizontalAlignment::Trailing)
    });
}

// ---------------------------------------------------------------------------
// components.md § "## Layout containers" (prose): visual transforms. Not
// counted as a rust block.
// ---------------------------------------------------------------------------
pub fn components_transforms_prose() {
    // `Anchor` comes from the prelude, as the prose says.
    let _ = text("x").scale(1.5);
    let _ = text("x").scale_xy(1.5, 1.0);
    let _ = text("x").rotation(Angle::degrees(45.0));
    let _ = text("x").scale_from(0.5, Anchor::TOP_LEFT);
    let _ = text("x").scale_xy_from(0.5, 1.0, Anchor::TOP_LEFT);
    let _ = text("x").rotation_from(Angle::degrees(45.0), Anchor::TOP_LEFT);
    let _ = [
        Anchor::CENTER,
        Anchor::TOP_RIGHT,
        Anchor::BOTTOM_LEFT,
        Anchor::BOTTOM_RIGHT,
        Anchor::new(0.25, 0.75),
    ];
}

// ---------------------------------------------------------------------------
// components.md § "## Layout containers" — rust block 7/39
// ---------------------------------------------------------------------------
pub fn components_block_07() {
    let (a, b, c) = (text("a"), text("b"), text("c"));
    let (d, e) = (text("d"), text("e"));
    let items: BindingList<Record> = BindingList::new();

    let _ = {
        grid(
            3,
            (
                grid_row((a, b, c)),
                grid_row((d, e)), // short rows are fine
            ),
        )
        .spacing(10.0)
    };

    let _ = {
        scroll(
            Grid::for_each(2, items, |item| text(item.title))
                .horizontal_spacing(8.0)
                .vertical_spacing(12.0),
        )
    };
}

// ---------------------------------------------------------------------------
// components.md § "## Absolute placement and overlays" — rust block 8/39
// ---------------------------------------------------------------------------
pub fn components_block_08() -> impl View {
    fn map_view() -> impl View {
        text("map")
    }
    fn status_panel() -> impl View {
        text("status")
    }
    fn controls() -> impl View {
        text("controls")
    }
    fn dot() -> impl View {
        text("dot")
    }

    absolute((
        map_view().pin(PinConstraints::all(0.0)), // stretch to fill
        status_panel()
            .size(220.0, 64.0)
            .position_in(UnitPoint::TOP_LEADING)
            .anchor(UnitPoint::TOP_LEADING)
            .offset(16.0, 16.0), // offsets — these are signal slots
        controls()
            .position_in(UnitPoint::BOTTOM_TRAILING)
            .anchor(UnitPoint::BOTTOM_TRAILING),
        dot().pin(
            PinConstraints::new()
                .trailing(12.0)
                .bottom(12.0)
                .width(28.0)
                .height(28.0),
        ),
    ))
}

// ---------------------------------------------------------------------------
// components.md § "## Absolute placement and overlays" — rust block 9/39
// ---------------------------------------------------------------------------
pub fn components_block_09() -> impl View {
    let player = text("player");
    let buffering_indicator = text("buffering");

    overlay(player, buffering_indicator).height(360.0)
}

// ---------------------------------------------------------------------------
// components.md § "## Anchored overlays (popovers, tooltips)" — rust block 10/39
// ---------------------------------------------------------------------------
#[allow(
    clippy::redundant_closure,
    reason = "the snippet is transcribed verbatim from the skill; rewriting it to satisfy the lint would defeat this crate's purpose"
)]
pub fn components_block_10() -> impl View {
    fn popover_body() -> impl View {
        text("popover")
    }

    use waterui::metadata::anchored_overlay::{
        AnchorEdge, AnchoredOverlay, Clamp, Dismissal, EdgeAlignment,
    };

    let open = binding(false);
    let placed = binding(AnchorEdge::Top);
    button("Options")
        .action({
            let open = open.clone();
            move || open.toggle()
        })
        .anchored_overlay(
            AnchoredOverlay::new(&open, move || popover_body()) // a fresh view per presentation
                .edge(AnchorEdge::Top) // Top / Bottom / Leading / Trailing
                .alignment(EdgeAlignment::Center) // Start / Center / End along the edge
                .gap(4.0) // points away from the anchor
                .flip(true) // flip to the opposite edge on overflow
                .clamp(Clamp::Window { margin: 2.0 }) // stay inside the window
                .dismissal(Dismissal::OutsideInteraction) // or Manual — only the binding closes it
                .placed_edge(&placed), // the edge actually used, after any flip
        )
        .tooltip("More options")
}

// ---------------------------------------------------------------------------
// components.md § "## Scrolling" — rust block 11/39
// Listing: three scroll constructors.
// ---------------------------------------------------------------------------
pub fn components_block_11() {
    let content = text("content");
    let _ = {
        scroll(content) // vertical
    };
    let content = text("content");
    let _ = { scroll_horizontal(content) };
    let content = text("content");
    let _ = { scroll_both(content) };
}

// ---------------------------------------------------------------------------
// components.md § "## Scrolling" — rust block 12/39
// ---------------------------------------------------------------------------
pub fn components_block_12() {
    use core::time::Duration;
    use waterui::layout::scroll::ScrollController;

    fn row_view(r: Record) -> impl View {
        text(r.title)
    }
    let records = vec![Record {
        id: 1,
        title: Str::from("One"),
    }];
    let content = text("content");

    let rows = ScrollController::<u64>::new(0);
    let list = List::for_each(records.clone(), row_view).scroll_controller(&rows);
    rows.scroll_to(50_000); // jump by item id — does not materialize rows 0..50_000
    rows.animate_to(50_000, Animation::default()); // glide with the platform's smooth scroll
    let at_end = rows.position().map(|p| p.is_some_and(|p| p.at_end()));

    let by_id = ScrollController::<u64>::new(0);
    let feed = scroll(VStack::for_each(records, row_view)).scroll_controller(&by_id);
    by_id.animate_to(50_000, Animation::default());

    let offset = ScrollController::<Point>::new(Point::zero());
    let reported = Binding::container(Point::zero());
    let view = scroll(content)
        .scroll_controller(&offset)
        .report_offset(&reported);
    let lifted = reported.map(|o| o.y > 0.0); // e.g. lift a top bar once content passes under it
    offset.scroll_to(Point::new(0.0, 2_400.0));
    offset.animate_to(
        Point::new(0.0, 2_400.0),
        Animation::ease_in_out(Duration::from_millis(400)),
    );

    let _ = (list, feed, view, at_end, lifted);
}

// ---------------------------------------------------------------------------
// components.md § "### Paging (`Pager`)"
// ---------------------------------------------------------------------------
pub fn components_pager_block() {
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Step {
        Welcome,
        Sync,
        Done,
    }

    let records = BindingList::from(vec![Record {
        id: 1,
        title: Str::from("One"),
    }]);

    let step = binding(Step::Welcome);
    let _onboarding = Pager::new(
        &step,
        (
            text("Welcome").tag(Step::Welcome),
            text("Sync").tag(Step::Sync),
            text("Done").tag(Step::Done),
        ),
    );

    let selected_card = binding(1_u64);
    let _carousel =
        Pager::for_each(&selected_card, records, |r| text(r.title)).hide_page_indicator();
}

// ---------------------------------------------------------------------------
// components.md § "## Controls" — rust block 13/39
// Listing: three label-display-mode forms.
// ---------------------------------------------------------------------------
// components.md writes `lucide::` qualified so the icon set stays visible.
#[allow(unknown_lints, qualified_waterui_path)]
pub fn components_block_13() {
    fn toolbar_row() -> impl View {
        hstack((
            button(label("Locate").icon(lucide::locate_fixed())).action(|| {}),
            Divider,
        ))
    }
    let level = Binding::f64(1.0);

    let _ = {
        // exists on every labeled control
        slider("Sensitivity", &level).range(0.5..=3.0).hide_label()
    };
    let _ = {
        button(label("Locate").icon(lucide::locate_fixed()))
            .label_style(LabelDisplayMode::IconOnly)
            .action(|| {})
    };
    let _ = {
        toolbar_row().install(LabelDisplayMode::IconOnly) // scope a mode to a whole subtree
    };
}

// ---------------------------------------------------------------------------
// components.md § "## Controls" — rust block 14/39
// A chain on `button(..)`, then independent control constructors.
// ---------------------------------------------------------------------------
pub fn components_block_14() {
    fn handler() {}
    let value = Binding::i32(0);
    let edit_label = Binding::container(Str::from("Edit"));
    let enabled = Binding::bool(true);
    let level = Binding::f64(0.5);
    let count = Binding::i32(1);
    let address = Binding::container(Str::from(""));
    let query = Binding::container(Str::from(""));
    let name = Binding::container(Str::from(""));
    let notes = Binding::container(Str::from(""));
    let code = Binding::container(Str::from(""));
    let note = Binding::container(Str::from(""));
    let saving = Binding::bool(false);
    let fraction = 0.5_f64;

    let _ = {
        button("Save") // Button<NoAction>
            .action(handler) // -> Button<impl FnMut(&Environment)>
            .action_async(|| async {}) // [ellipsis filled] single-flight: disables interaction & reports busy until completion or drop
            .pending(&saving) // mirrors in-flight state into &Binding<bool>; composes before or after .action_async
            .keyboard_shortcut(Shortcut::new('s').command()) // fires while mounted & enabled; preserved in From<Button> for Command
            .style(ButtonStyle::Plain) // Automatic | Plain | Link | Borderless | Bordered | BorderedProminent
            // | Glass | GlassProminent (Liquid Glass capsules on Apple;
            //   bordered / bordered-prominent elsewhere)
            .size(ControlSize::Large) // ExtraSmall..=ExtraLarge; buttons default to Small
            .state(&value) // inject handler state (repeatable)
    };

    let _ = {
        // a text! satisfies IntoLabel: reactive button titles need no watch
        button(text!("{edit_label}")).action(|| {})
    };

    let _ = {
        // Scope a ControlSize to every control in a subtree; explicit .size(..) overrides it:
        hstack((
            button("Apply").action(|| {}),
            toggle("Auto", &enabled),
            stepper("Count", &count),
            field("Tag", &address),
            button("Primary").size(ControlSize::Large).action(|| {}),
        ))
        .control_size(ControlSize::Small)
    };

    let _ = {
        toggle("Wi-Fi", &enabled) // &Binding<bool>
    };
    let _ = {
        // Automatic | Switch | Checkbox; .switch() / .checkbox()
        Toggle::new("Wi-Fi", &enabled).style(ToggleStyle::Switch)
    };
    let _ = {
        let all = Binding::bool(false);
        let some_selected = Binding::bool(true);
        // impl IntoSignal<bool>; dash indicator + mixed a11y, tap sets true
        toggle("Select all", &all).checkbox().mixed(some_selected)
    };
    let _ = {
        slider("Volume", &level).range(0.0..=1.0) // &Binding<T: SliderValue>; range/step accept signals
    };
    let _ = {
        // sliders default ExtraSmall;
        // value_formatter shows the formatted value above the thumb while dragging
        slider("Volume", &level)
            .size(ControlSize::Large)
            .value_formatter(|v| Str::from(format!("{v:.0}")))
    };
    let _ = {
        slider("Volume", &level)
            .step(0.1)
            .min_value_label("Quiet")
            .max_value_label("Loud")
    };
    let _ = {
        stepper("Quantity", &count) // &Binding<T: StepperValue>
    };
    let _ = {
        // range and step accept signals
        stepper("Items", &count).range(0..=100).step(5)
    };
    let _ = {
        stepper("Items", &count).value_formatter(|n| format!("{n} items")) // inline value text; T: Into<StyledStr>
    };
    let _ = {
        field("Email", &address) // &Binding<Str>
    };
    let _ = {
        // Return in a line-limited field runs it
        field("Search", &query).on_submit(handler)
    };
    let _ = {
        field("Search", &query).plain() // borderless, chromeless field (or .style(TextFieldStyle::Plain))
    };
    let _ = {
        // placeholder ≠ label
        TextField::new("Username", &name).prompt("Enter your username")
    };
    let _ = {
        // multi-line: Return inserts a line break
        TextField::new("Notes", &notes).unlimited_lines()
    };
    use waterui::component::text_field::{Capitalization, ContentType, KeyboardType, SubmitLabel}; // NOT in the prelude
    let _ = {
        // .content_type declares what the field means, for autofill — it is
        // what makes Apple offer the received SMS code, and implies keyboard,
        // capitalization and autocorrection defaults unless overridden
        TextField::new("Verification code", &code)
            .keyboard(KeyboardType::Number)
            .content_type(ContentType::OneTimeCode)
    };
    let price = Binding::container(Str::from(""));
    let _ = {
        field("Name", &name)
            .autocapitalization(Capitalization::Words)
            .autocorrect(false)
            .submit_label(SubmitLabel::Next)
    };
    let _ = { field("Price", &price).keyboard(KeyboardType::Decimal) };
    let _ = {
        // .selection_menu adds commands to the selected-text menu; a command
        // takes the field's live selection as a handler parameter
        TextField::new("Note", &note).selection_menu(("Bold".action(|selection: TextSelection| {
            let marked = format!("**{}**", selection.selected_text());
            selection.replace(&marked);
        }),))
    };
    let _ = {
        progress(fraction) // impl IntoSignal<f64>
    };
    let _ = {
        progress(fraction).label("Downloading") // its label is a modifier — the one exception
    };
    let _ = {
        progress(fraction).style(ProgressStyle::Circular) // or Linear / Loading (shorthands: .circular(), .linear())
    };
    let _ = { progress(fraction).circular() };
    let _ = {
        loading() // indeterminate progress
    };
    let _ = {
        link("Docs", "https://waterui.dev") // a Link-style button that opens the URL
    };
}

// ---------------------------------------------------------------------------
// components.md § "## Controls" (prose): the `Button` style shorthands, which
// "work before or after `.action(..)`", the `LabelDisplayMode` variants, the
// `TextField` line limit and styled binding, and `ToggleStyle` shorthands.
// Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn components_button_style_shorthands() {
    use waterui::text::styled::StyledStr;

    let _ = button("a").plain().action(|| ());
    let _ = button("a").link().action(|| ());
    let _ = button("a").borderless().action(|| ());
    let _ = button("a").bordered().action(|| ());
    let _ = button("a").bordered_prominent().action(|| ());
    let _ = button("a").action(|| ()).bordered_prominent();

    let _ = LabelDisplayMode::Automatic;
    let _ = LabelDisplayMode::TitleAndIcon;
    let _ = LabelDisplayMode::TitleOnly;
    let _ = LabelDisplayMode::IconOnly;
    let _ = LabelDisplayMode::Hidden;

    let enabled = Binding::bool(true);
    let _ = Toggle::new("a", &enabled).switch();
    let _ = Toggle::new("a", &enabled).checkbox();

    let text_value = Binding::container(Str::from(""));
    let styled_value = Binding::container(StyledStr::default());
    let _ = TextField::new("a", &text_value).line_limit(3);
    let _ = TextField::new("a", &text_value).unlimited_lines();
    let _ = TextField::new("a", &text_value).plain();
    let _ = TextField::new("a", &text_value).style(TextFieldStyle::Plain);
    let _ = TextField::new("a", &text_value).text_field_style(TextFieldStyle::Plain);
    let _ = TextField::new("a", &styled_value);
}

// ---------------------------------------------------------------------------
// components.md § "### Custom button and toggle styles"
// ---------------------------------------------------------------------------
pub fn components_custom_control_styles() {
    let enabled = Binding::bool(true);

    use waterui::gesture::TapGesture;
    use waterui::theme::color::{Accent, Error, SurfaceVariant};

    struct PillButtonStyle;

    impl CustomButtonStyle for PillButtonStyle {
        fn make_body<L: View>(
            &self,
            configuration: ButtonStyleConfiguration<L>,
        ) -> impl View + use<L> {
            let base = if configuration.role() == Some(ButtonRole::Destructive) {
                Color::new(Error)
            } else {
                Color::new(SurfaceVariant)
            };
            let bg = configuration.is_pressed().select(Color::new(Accent), base);
            configuration
                .into_label()
                .padding_with(EdgeInsets::vertical(8.0).with_horizontal(16.0))
                .background(bg)
                .clip(Capsule)
        }
    }

    struct DoubleTapButtonStyle;

    impl PrimitiveButtonStyle for DoubleTapButtonStyle {
        fn make_body<L: View>(
            &self,
            configuration: PrimitiveButtonStyleConfiguration<L>,
        ) -> impl View + use<L> {
            use core::num::NonZeroU32;
            use waterui::gesture::TapEvent;
            let trigger = configuration.trigger().clone();
            configuration
                .into_label()
                .padding_with(EdgeInsets::vertical(8.0).with_horizontal(16.0))
                .gesture(
                    TapGesture::repeat(NonZeroU32::new(2).unwrap()),
                    move |_: TapEvent| trigger.trigger(),
                )
        }
    }

    struct PillToggleStyle;

    impl CustomToggleStyle for PillToggleStyle {
        fn make_body<L: View>(
            &self,
            configuration: ToggleStyleConfiguration<L>,
        ) -> impl View + use<L> {
            let (label, is_on, _, _, _) = configuration.into_parts();
            hstack((
                label,
                spacer(),
                ().size(44.0, 26.0)
                    .background(is_on.select(Color::new(Accent), Color::new(SurfaceVariant)))
                    .clip(Capsule),
            ))
        }
    }

    let styled = button("Delete")
        .role(ButtonRole::Destructive)
        .style(PillButtonStyle)
        .action(|| {});

    let scoped = vstack((
        button("Save").action(|| {}),
        button("Reset").style(DoubleTapButtonStyle).action(|| {}),
        toggle("Wi-Fi", &enabled),
    ))
    .button_style(PillButtonStyle)
    .toggle_style(PillToggleStyle);

    let _ = (styled, scoped);
}

// ---------------------------------------------------------------------------
// components.md § "## Controls" — rust block 15/39
// ---------------------------------------------------------------------------
// components.md writes `mdi::` qualified so the icon set stays visible.
#[allow(unknown_lints, qualified_waterui_path)]
pub fn components_block_15() {
    fn message_row(_message: Str) -> impl View {
        text("row")
    }
    let message = Str::from("body");
    let sender = Binding::container(Str::from("Ada"));
    let subject = Binding::container(Str::from("Hello"));

    use waterui::component::label::label; // also in the prelude
    use waterui_icons_material_icon as mdi; // icons come from an icon-set crate (styling.md)

    let _ = { label("Compose").icon(mdi::pencil()) };
    let _ = {
        // icon after the text; .leading() is the default side
        label("Delete").icon(mdi::delete()).trailing()
    };
    let _ = {
        label("Mode")
            .icon(mdi::tune())
            .display_mode(LabelDisplayMode::TitleAndIcon)
    };

    // General form: semantic text + arbitrary content, ONE node for assistive tech.
    // The content is a builder closure — it may run again, so clone what it captures.
    let _ = {
        Label::new(text!("{sender}, {subject}"), move || {
            message_row(message.clone())
        })
    };

    // `.leading()` — the default side, named in the trailing comment.
    let _ = label("Compose").icon(mdi::pencil()).leading();
}

// ---------------------------------------------------------------------------
// components.md § "## Menus, commands, context menus" — rust block 16/39
// ---------------------------------------------------------------------------
pub fn components_block_16() -> impl View {
    fn nested_handler() {}
    let selected = Binding::container(String::new());

    Menu::new(
        "Choose an Option",
        (
            "Option A"
                .action(|State(sel): State<Binding<String>>| sel.set("A".into()))
                .state(&selected),
            Divider, // becomes a separator inside a menu
            Menu::new("More", ("Nested".action(nested_handler),)),
        ),
    )
}

// ---------------------------------------------------------------------------
// components.md § "## Menus, commands, context menus" — rust block 17/39
// Listing: the `Command` builder chain and `Shortcut`, one expression each.
// ---------------------------------------------------------------------------
pub fn components_block_17() {
    fn copy_handler() {}
    fn delete_handler() {}
    let clipboard = Binding::container(Str::from(""));
    let nothing_selected = Binding::bool(true);
    let checked = Binding::bool(false);

    let _ = {
        "Copy"
            .action(copy_handler)
            .state(&clipboard) // handler state, per command
            .disabled(nothing_selected) // signal of bool
            .selected(checked) // signal of bool: a checked / toggled row
            .subtitle("Copy the selection") // secondary line under the label
            .shortcut(Shortcut::new('c').command())
    };
    let _ = {
        "Delete".action(delete_handler).destructive() // red in every menu; == .role(ButtonRole::Destructive)
    };
    let _ = {
        "Delete"
            .action(delete_handler)
            .shortcut(Shortcut::new(ShortcutNamedKey::Delete))
    };
    let _ = {
        Shortcut::new('s').command().shift() // ⇧⌘S; also .option() and .control()
    };

    // The alternatives named in the trailing comments.
    let _ = "Delete"
        .action(delete_handler)
        .role(ButtonRole::Destructive);
    let _ = Shortcut::new('s').command().option();
    let _ = Shortcut::new('s').command().control();
}

// ---------------------------------------------------------------------------
// components.md § "## Menus, commands, context menus" — rust block 18/39
// `save` and `content` stand for the caller's own handler and root view.
// ---------------------------------------------------------------------------
#[allow(
    clippy::redundant_closure,
    reason = "the snippet is transcribed verbatim from the skill; rewriting it to satisfy the lint would defeat this crate's purpose"
)]
pub fn components_block_18(env: Environment) -> App<impl Windows, impl AppMenuBar> {
    fn content() -> impl View {
        text("demo")
    }
    fn save() {}

    use waterui::app::App;

    App::new(env)
        .window(Window::new("", move || content()))
        .menu_bar(Menu::new(
            "File",
            (
                "Save".action(save).shortcut(Shortcut::new('s').command()),
                Divider,
                MenuItem::CloseWindow,
                MenuItem::Quit,
            ),
        ))
}

// ---------------------------------------------------------------------------
// components.md § "## Menus, commands, context menus" — rust block 19/39
// ---------------------------------------------------------------------------
pub fn components_block_19() -> impl View {
    fn copy_handler() {}
    fn paste_handler() {}
    let clipboard = Binding::container(Str::from(""));

    text("Long press me").padding().context_menu((
        "Copy".action(copy_handler).state(&clipboard),
        Divider,
        "Paste".action(paste_handler).state(&clipboard),
    ))
}

// ---------------------------------------------------------------------------
// components.md § "## Menus, commands, context menus" — rust block 20/39
// ---------------------------------------------------------------------------
pub fn components_block_20() -> impl View {
    text("Hello").context_menu(
        ContextMenu::new((
            "Reply".action(|| {}),
            "Delete".command().action(|| {}).destructive(),
        ))
        .accessory(button("Like").action(|dismiss: DismissContextMenu| dismiss.dismiss())),
    )
}

// ---------------------------------------------------------------------------
// components.md § "## Text" — rust block 21/39
// Listing: three text constructors.
// ---------------------------------------------------------------------------
pub fn components_block_21() {
    let value = Binding::i32(1);
    let count = Binding::i32(2);

    let _ = { text("Static string") };
    let _ = { text!("Reactive {value}") };
    let _ = { text!("{n} items", n = count.clone()) };
}

// ---------------------------------------------------------------------------
// components.md § "## Text" — rust block 22/39
// Method-name listing; each is applied to its own `Text` receiver.
// ---------------------------------------------------------------------------
pub fn components_block_22() {
    let color = Color::srgb_hex("#3B82F6");

    let _ = { text("t").title() };
    let _ = { text("t").headline() };
    let _ = { text("t").subheadline() };
    let _ = { text("t").body() };
    let _ = { text("t").caption() };
    let _ = { text("t").footnote() };

    let _ = { text("t").font_size(18.0) };
    let _ = { text("t").bold(true) };
    let _ = { text("t").italic(true) };
    let _ = { text("t").font(font::Caption) };
    let _ = { text("t").foreground(color) };

    let color = Color::srgb_hex("#3B82F6");
    let _ = { text("t").weight(font::FontWeight::SemiBold) };
    let _ = { text("t").monospaced(true) };
    let _ = { text("t").underline(true) };
    let _ = { text("t").strikethrough(true) };
    let _ = { text("t").color(color) };

    // The other font slots and subtree `ViewExt::font` named in the prose.
    let _ = text("t").font(font::Title);
    let _ = text("t").font(font::Headline);
    let _ = text("t").font(font::Subheadline);
    let _ = text("t").font(font::Body);
    let _ = text("t").font(font::Footnote);
    let _ = vstack((text("a"), text("b"))).font(font::Caption);

    // `.line_limit(impl IntoNonZeroUsizeSignal)` named in the prose.
    use core::num::NonZeroUsize;
    let expanded = Binding::bool(false);
    let _ = text("t").line_limit(1);
    let _ = text("t").line_limit(NonZeroUsize::new(2));
    let _ = text("t").line_limit(expanded.select(None, NonZeroUsize::new(2)));
    let _ = text("t").unlimited_lines();

    // Prose (not counted): `.text_align(HorizontalAlignment::Center)` and
    // `.background_color(color)`.
    let _ = text("t").text_align(HorizontalAlignment::Center);
    let _ = text("t").background_color(Color::srgb_hex("#3B82F6"));

    // Prose (not counted): `Text::selectable`, `ViewExt::text_selectable`, and `TextSelectable`.
    let selectable = Binding::bool(true);
    let _ = text("err_42").selectable(true);
    let _ = text("err_42").selectable(selectable.clone());
    let _ = vstack((text("err_42"), text("skip").selectable(false))).text_selectable(true);
    let _ = vstack((text("err_42"),)).text_selectable(selectable);
    let _ = TextSelectable::new(true);

    // Prose (not counted): `StyledStr` strikethrough and tappable span.
    use waterui::text::StyledStr;
    fn open(_page: &'static str) {}
    let _ = StyledStr::plain("Struck").strikethrough(true);
    let _ = text(StyledStr::plain("Terms").on_tap("terms", |page: &'static str| open(page)));
}

// ---------------------------------------------------------------------------
// components.md § "## Text" — rust block 23/39
// ---------------------------------------------------------------------------
pub fn components_block_23() -> impl View {
    let family: Binding<Option<Str>> = Binding::container(None); // e.g. a user setting
    text("~/src").font(font::Font::from(font::Body).family(family.clone()))
}

// ---------------------------------------------------------------------------
// components.md § "## Text" — rust block 24/39
// Listing: `Code` constructors. `token` and `fence_text` stand for runtime
// data; `copied` for the caller's own state.
// ---------------------------------------------------------------------------
pub fn components_block_24(token: &'static str, fence_text: &'static str) {
    let copied = Binding::bool(false);
    let source = Binding::container(Str::from("fn main() {}"));

    use waterui::prelude::highlight::Language;
    use waterui::widget::{Code, code};

    let _ = {
        code(Language::Rust, "fn main() {}") // typed language, static text
    };
    let _ = {
        code(Language::Rust, source) // reactive Binding<Str> / Computed<Str>
    };
    let _ = {
        code("rust", "fn main() {}") // recognized token -> Rust header
    };
    let _ = {
        code(token, fence_text) // any token: unknown renders as plaintext with `token` header
            .on_copied({
                let copied = copied.clone();
                move |_| copied.set(true)
            })
    };

    let _: Option<Code> = None;
}

// ---------------------------------------------------------------------------
// components.md § "## Text" — rust block 25/39
// ---------------------------------------------------------------------------
pub fn components_block_25() {
    let runtime_str = "# Heading";

    use waterui::widget::{RichText, rich_text};

    let _ = {
        // compile-time: expands to RichText::from_markdown(include_str!(..))
        include_markdown!("guide.md")
    };
    let _ = {
        RichText::from_markdown(runtime_str) // runtime markdown -> RichText
    };

    let _ = rich_text(Vec::new());
}

// ---------------------------------------------------------------------------
// components.md § "## Text" — rust block 26/39
//
// `FlowMarkdownConfig` is itself a constant signal, so the config goes in
// bare — no `Computed::constant` wrapper.
// ---------------------------------------------------------------------------
pub fn components_block_26() -> impl View {
    use core::time::Duration;

    let markdown = Binding::container(Str::from("# Streaming"));

    use waterui::prelude::flow_markdown::FlowMarkdownConfig;

    let config = FlowMarkdownConfig::default()
        .stream(FlowStreamMode::AppendOnly) // source only ever grows: the LLM fast path
        .preset(FlowAnimationPreset::AssistantDefault) // | Minimal | None
        .token_fade_in(Some(Animation::ease_out(Duration::from_millis(180))));
    flow_markdown(markdown.clone()).configuration(config)
}

// ---------------------------------------------------------------------------
// components.md § "## Text" (prose): the per-element override, the
// `FlowElementKind` / `FlowAnimationPreset` / `FlowAnimationPolicy` variants,
// `max_pending_bytes` and `table_policy`.
// Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn components_flow_overrides_prose() {
    use core::time::Duration;
    use waterui::prelude::flow_markdown::FlowMarkdownConfig;

    let _ = FlowMarkdownConfig::default().override_animation(
        FlowElementKind::Text,
        FlowAnimationPolicy::Typewriter {
            cps: 40,
            batch_ms: 24,
            fade_in: None,
        },
    );
    let _ = FlowMarkdownConfig::default().override_animation(
        FlowElementKind::Heading,
        FlowAnimationPolicy::Fade(Animation::ease_out(Duration::from_millis(180))),
    );
    let _ = FlowMarkdownConfig::default()
        .override_animation(FlowElementKind::Link, FlowAnimationPolicy::None);
    let _ = FlowMarkdownConfig::default()
        .max_pending_bytes(64 * 1024)
        .table_policy(FlowTablePolicy::NoAnimationReadablePending);

    let _ = FlowElementKind::ListItem;
    let _ = FlowElementKind::Quote;
    let _ = FlowElementKind::CodeBlock;
    let _ = FlowElementKind::Table;
    let _ = FlowElementKind::Image;
    let _ = FlowElementKind::Hr;
    let _ = FlowAnimationPreset::Minimal;
    let _ = FlowAnimationPreset::None;
}

// ---------------------------------------------------------------------------
// components.md § "## Lists and collections" — rust block 27/39
// Item declarations, then a listing of container forms.
// ---------------------------------------------------------------------------
pub mod components_block_27 {
    use waterui::layout::scroll::ScrollController;
    use waterui::prelude::*;

    #[state]
    #[derive(Clone)]
    pub struct AppState {
        pub rows: BindingList<Record>,
    }

    use waterui::component::list::{ListDelete, ListMove}; // NOT in the prelude
    use waterui::id::SelfId;
    use waterui::layout::scroll::scroll_horizontal;
    use waterui::views::ForEach;

    #[derive(Clone, Identifiable)]
    pub struct Record {
        #[id]
        id: u64,
        title: Str,
    }

    #[derive(Clone, Identifiable, Project)]
    pub struct Todo {
        #[id]
        id: u64,
        title: Str,
        done: bool,
    }

    fn record_card(r: Record) -> Text {
        text(r.title)
    }

    pub fn body() {
        let records = BindingList::<Record>::new();
        let todos = BindingList::<Todo>::new();
        let is_editing = Binding::bool(false);
        let controller = ScrollController::<u64>::new(0);

        // `ForEach` is a `Views` collection, not a `View`: a container consumes it.
        let _ = { scroll(VStack::for_each(records.clone(), |r| text(r.title))) };
        let _ = {
            // record_card: fn(Record) -> impl View
            scroll_horizontal(HStack::for_each(records.clone(), record_card))
        };

        let _ = {
            List::for_each(records.clone(), |r| text(r.title))
                .editing(is_editing.clone()) // impl IntoSignal<bool>
                .on_delete(|ListDelete(id): ListDelete<u64>, mut s: AppState| {
                    if let Some(i) = s.rows.position(&id) {
                        let _ = s.rows.remove(i);
                    }
                })
                .on_move(|ListMove(m): ListMove<u64>, mut s: AppState| {
                    s.rows.move_item(m.from(), m.to());
                })
                .scroll_controller(&controller)
        };

        // Each mailbox name is its own ID.
        let mailboxes = vec![SelfId::new("Inbox"), SelfId::new("Archive")];
        let selected: Binding<Option<&'static str>> = Binding::container(Some("Inbox"));
        let _ = List::for_each(mailboxes, |name: SelfId<&'static str>| text(*name))
            .selection(&selected);

        let _ = List::for_each(todos.bindings(), |todo: Binding<Todo>| {
            let t = todo.project();
            toggle(text!("{title}", title = t.title), &t.done)
        });

        // Prose: spaced / eager stacks and `List::new` over pre-built rows.
        let _ = scroll(VStack::for_each(records.clone(), record_card).spacing(8.0));
        let _ = scroll_horizontal(HStack::for_each(records.clone(), record_card).spacing(8.0));
        let _ = scroll(VStack::for_each(records.clone(), record_card).eager());
        let _ = List::new(ForEach::new(records, |r: Record| text(r.title)));
    }
}

// ---------------------------------------------------------------------------
// components.md § "## Lists and collections" — rust block 28/39
// ---------------------------------------------------------------------------
pub fn components_block_28() {
    use core::time::Duration;

    let rows = BindingList::<Record>::new();

    use waterui::PropertyTransition; // NOT in the prelude
    use waterui::layout::stack::VStack;

    // `Record` from above; `Row` is the list row type
    let row_view = |record: Record| {
        text(record.title)
            .transition(PropertyTransition::opacity())
            .animation(Animation::ease_in_out(Duration::from_millis(250)))
    };
    let drawer = VStack::for_each(rows.clone(), row_view).spacing(4.0);

    let _ = drawer;
}

// ---------------------------------------------------------------------------
// components.md § "## Lists and collections" — rust block 29/39
// ---------------------------------------------------------------------------
pub fn components_block_29() -> impl View {
    use waterui::component::list::row;

    List::content((
        Section::new("Recent")
            .footer("Sub-pages push onto this tab's own stack.")
            .content((
                || text("Today"),
                row("Streak", "14 days"), // Row is valid content directly
                detail_row("Last entry", "Yesterday"),
            )),
        || text("Footer"),
    ))
}

// ---------------------------------------------------------------------------
// components.md § "## Lists and collections" (prose): a `ForEach` section and
// the `Row` modifiers. Not counted as a rust block. Glue: `today` stands for
// the prose's reactive collection.
// ---------------------------------------------------------------------------
pub fn components_reactive_section_prose(today: BindingList<Record>) -> impl View {
    use waterui::component::list::row;
    use waterui::views::ForEach;

    let _ = row("a", "b")
        .value_color(Color::srgb_hex("#3B82F6"))
        .detail()
        .inline()
        .deletable(true);

    List::content(
        Section::new("Today").content(ForEach::new(today, |item: Record| text(item.title))),
    )
}

// ---------------------------------------------------------------------------
// components.md § "## Lists and collections" (prose): the list row modifiers
// and `list_min_row_height`. Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn components_list_item_prose(records: BindingList<Record>) {
    use waterui::component::list::row;
    use waterui::layout::padding::EdgeInsets;
    use waterui::views::ForEach;

    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Mailbox {
        Inbox,
        Archive,
    }

    let signal = Binding::bool(true);
    let selection = Binding::container(None::<Mailbox>);
    let multi = Binding::container(alloc::collections::BTreeSet::<Mailbox>::new());
    let record_selection = Binding::container(None::<u64>);

    let _ = text("a").list_row_deletable(signal.clone());
    let _ = text("a").list_row_insets(EdgeInsets::all(4.0));
    let _ = text("a")
        .swipe_actions(
            SwipeEdge::Leading,
            swipe_action("Pin", || {}).tint(Color::srgb(245, 158, 11)),
        )
        .swipe_actions(
            SwipeEdge::Trailing,
            SwipeActions::new([
                swipe_action("Archive", || {}).enabled(signal.clone()),
                swipe_action("Delete", || {}).destructive(),
            ])
            .allows_full_swipe(false),
        );
    let _ = row("Inbox", "12").swipe_actions(SwipeEdge::Trailing, swipe_action("Mute", || {}));
    let _ = text("a").list_min_row_height(0.0);
    let _ = List::for_each(records.clone(), |r: Record| text(r.title))
        .style(ListStyle::Plain)
        .selection(&record_selection);
    let _ = vstack((
        List::for_each(records.clone(), |r: Record| text(r.title)),
        List::content((|| text("Row"),)).style(ListStyle::Sidebar),
    ))
    .list_style(ListStyle::InsetGrouped);
    let _ = List::content((
        (|| text("Inbox")).tag(Mailbox::Inbox),
        row("Archive", "12").tag(Mailbox::Archive),
    ))
    .selection(&selection);
    let _ = List::content((
        row("Archive", "12").tag(Mailbox::Archive),
        row("Storage", "3 GB"), // untagged: not selectable
    ))
    .multi_selection(&multi);
    let records_open = Binding::bool(true);
    let _ = List::content(
        Section::new("Records")
            .expanded(&records_open)
            .content(ForEach::new(records, |r: Record| text(r.title))),
    )
    .selection(&record_selection);
    // A row under `.disabled(true)` is inert to selection; there is no
    // per-item selectable flag — selection follows the content's disabled state.
    let _ = text("a").disabled(true);
}

// ---------------------------------------------------------------------------
// components.md § "## Forms and pickers" — rust block 30/39
// ---------------------------------------------------------------------------
pub mod components_block_30 {
    use waterui::prelude::*;

    #[form]
    struct Settings {
        #[form(label = "Display Name", prompt = "Enter your name")]
        display_name: Str,
        #[form(secure, prompt = "API token")]
        api_token: Str,
        #[form(range = 0.0..=1.0, step = 0.05)]
        volume: f64,
        notifications: bool,
        #[form(skip)]
        revision: u64,
    }

    pub fn body() {
        let settings = Settings::binding(); // Binding<Settings>, no annotation needed
        let _ = {
            form(&settings) // whole generated form
        };
        let _ = {
            // or drive one field yourself
            field("Name", &settings.project().display_name)
        };
    }
}

// ---------------------------------------------------------------------------
// components.md § "## Forms and pickers" — rust block 31/39
// ---------------------------------------------------------------------------
pub fn components_block_31() -> impl View {
    let name = Binding::container(Str::from(""));

    use waterui::form::valid::{Plain, Required, ValidatableView};

    ValidatableView::new(field("Name", &name), Plain(Required))
}

// ---------------------------------------------------------------------------
// components.md § "## Forms and pickers" (prose): `SecureField` and `.and(..)`.
// Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn components_form_validation_prose() {
    use waterui::form::secure::{ContentType, Secure, SubmitLabel};
    use waterui::form::valid::{Required, Validator};

    let password = Binding::container(Secure::default());
    let _ = secure("Password", &password)
        .prompt("At least 12 characters")
        .content_type(ContentType::NewPassword)
        .submit_label(SubmitLabel::Done)
        .on_submit(|| {});
    // `Required` validates several text types, so `.and` names the one it combines over.
    let _ = Validator::<Str>::and(Required, Required);
    let _ = <Required as Validator<Str>>::validate;
}

// ---------------------------------------------------------------------------
// components.md § "## Forms and pickers" — rust block 32/39
// ---------------------------------------------------------------------------
pub mod components_block_32 {
    use waterui::prelude::*;
    use waterui::reactive::binding;

    #[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
    pub enum Fruit {
        Apple,
        Pear,
    }

    // Options are views carrying their value via .tag(..). The tag type is T: Ord + Clone.
    // PickerItem<T> is the nameable item type — an array of them works without collect().
    fn sizes() -> [PickerItem<&'static str>; 3] {
        [
            text("Small").tag("S"),
            text("Medium").tag("M"),
            text("Large").tag("L"),
        ]
    }

    pub fn body() {
        let choice: Binding<&'static str> = binding("S");
        let options = sizes();
        let _ = Fruit::Apple;

        let _ = {
            picker("Size", sizes(), &choice) // ergonomic constructor
        };
        let _ = {
            Picker::new(text!("Sort by"), options, &choice) // labels may be localized text!
                .style(PickerStyle::Menu) // Automatic | Menu | Radio | Segmented | Wheel
                .hide_label()
        };

        // The remaining style variants, shorthands, and ambient `picker_style`.
        let _ = PickerStyle::Automatic;
        let _ = PickerStyle::Radio;
        let _ = PickerStyle::Segmented;
        let _ = PickerStyle::Wheel;
        let _ = Picker::new("Size", sizes(), &choice).menu();
        let _ = Picker::new("Size", sizes(), &choice).radio();
        let _ = Picker::new("Size", sizes(), &choice).segmented();
        let _ = Picker::new("Size", sizes(), &choice).wheel();
        let _ = vstack((picker("Size", sizes(), &choice),)).picker_style(PickerStyle::Menu);

        // Keep the other picker imports live so they are proven to resolve.
        use waterui::component::label::TitleLabel;
        let _: Option<ColorPicker<TitleLabel>> = None;
        let _: Option<DateTimePickerComponents> = None;
        let _: Option<FilePicker<TitleLabel>> = None;
        let _ = (
            core::marker::PhantomData::<DatePicker<TitleLabel>>,
            core::marker::PhantomData::<MultiDatePicker<TitleLabel>>,
            core::marker::PhantomData::<Calendar<TitleLabel>>,
        );
    }
}

// ---------------------------------------------------------------------------
// components.md § "## Forms and pickers" — rust block 33/39
// ---------------------------------------------------------------------------
pub fn components_block_33() {
    use alloc::collections::BTreeSet;
    use waterui::color::Srgb;
    use waterui::form::picker::date::{Date, DateTime, Time};
    use waterui::media::Url;
    use waterui::reactive::binding;

    let date = binding(Date::constant(2026, 3, 20));
    let time: Binding<Time> = binding(Time::constant(8, 30, 0, 0));
    let dt: Binding<DateTime> = binding(Date::constant(2026, 3, 20).at(8, 30, 0, 0));
    let (min, max) = (Date::constant(2026, 1, 1), Date::constant(2026, 12, 31));
    let (start, end) = (min, max);
    let visible_month = binding(Date::constant(2026, 3, 1));
    let marked_days: Binding<BTreeSet<Date>> = binding(BTreeSet::<Date>::new());
    let date_set: Binding<BTreeSet<Date>> = binding(BTreeSet::<Date>::new());
    let color: Binding<Color> = binding(Color::from(Srgb::from_hex("#4A84F6")));
    let urls: Binding<Vec<Url>> = binding(Vec::<Url>::new());

    let _ = {
        DatePicker::new("Date", &date) // generic over T: DatePickable (Date, Time, DateTime)
            .range(min..=max) // RangeInclusive<T> of the bound type; clamps immediately
    };
    let _ = DatePicker::new("Alarm", &time).seconds();
    let _ =
        DatePicker::new("Due", &dt).components(DateTimePickerComponents::DateHourMinuteAndSecond);

    let _ = {
        Calendar::new("Trip Date", &date) // month owned by config; `.visible_month(&shown)` optional
            .range(start..=end)
            .decorated(marked_days.clone()) // impl IntoSignal<BTreeSet<Date>> — passive dots
    };

    let _ = {
        // Binding<BTreeSet<Date>>; `.visible_month(&shown)` optional
        MultiDatePicker::new("Available", &date_set).visible_month(&visible_month)
    };

    let _ = {
        ColorPicker::new("Accent", &color).with_alpha().with_hdr() // Binding<Color>
    };
    let _ = {
        // Binding<Vec<Url>>; `.import()` copies into app storage
        FilePicker::new("Select Files", &urls).max_count(5)
    };

    let _ = DateTimePickerComponents::Date;
    let _ = DateTimePickerComponents::HourAndMinute;
    let _ = DateTimePickerComponents::HourMinuteAndSecond;
    let _ = DateTimePickerComponents::DateHourAndMinute;
    let _ = FilePicker::new("Import Files", &urls).import();
}

// ---------------------------------------------------------------------------
// components.md § "## Forms and pickers" (prose): the two seeding idioms.
// Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn components_picker_seeding_prose() {
    use alloc::collections::BTreeSet;
    use waterui::color::Srgb;
    use waterui::form::picker::date::Date;
    use waterui::reactive::binding;

    let _: Binding<Color> = binding(Color::from(Srgb::from_hex("#4A84F6")));
    let _: Binding<BTreeSet<Date>> = binding(BTreeSet::<Date>::new());
}

// ---------------------------------------------------------------------------
// components.md § "## Overlays: snackbars, cards, suspense, full screen" — rust block 34/39
// ---------------------------------------------------------------------------
#[expect(
    clippy::redundant_closure,
    unused_must_use,
    reason = "the snippet is transcribed verbatim from the skill; rewriting it to satisfy the lint would defeat this crate's purpose"
)]
// Verbatim: components.md writes `mdi::` qualified so the icon set stays visible.
#[allow(unknown_lints, qualified_waterui_path)]
pub fn components_block_34() {
    fn restore() {}

    use core::time::Duration;
    use waterui::snackbar::{Snackbar, SnackbarManager, SnackbarPosition};

    button("Save").action(|m: SnackbarManager| {
        m.show(
            Snackbar::new("Item moved to trash")
                .action("Undo", || restore())
                .position(SnackbarPosition::BottomCenter) // BottomCenter | TopCenter | BottomLeading | BottomTrailing
                .closeable()
                .duration(Duration::from_secs(5)), // default 3 s; Duration::ZERO = until dismissed
        );
    });
}

// ---------------------------------------------------------------------------
// components.md § "## Overlays: snackbars, cards, suspense" (prose): the other snackbar placements,
// `.icon`, `.state`, `.on_dismiss`, and `SnackbarManager::dismiss`. Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn components_snackbar_prose() {
    use waterui::snackbar::{Snackbar, SnackbarDismissReason, SnackbarManager, SnackbarPosition};

    let value = Binding::i32(0);

    let _ = SnackbarPosition::TopCenter;
    let _ = SnackbarPosition::BottomLeading;
    let _ = SnackbarPosition::BottomTrailing;
    let _ = Snackbar::new("x")
        .icon(mdi::delete)
        .state(&value)
        .on_dismiss(|reason: SnackbarDismissReason| {
            let _ = reason;
        });
    let _ = Snackbar::new("padded").icon(|| mdi::delete().padding());
    let _ = text("host").snackbar_host();
    let _ = text("host").snackbar_host_with_icons::<mdi::Icon>();
    let _ = SnackbarManager::host(|m| {
        m.show(Snackbar::new("x").icon(mdi::delete));
        text("host")
    });
    let _ = button("x").action(|m: SnackbarManager<mdi::Icon>| {
        m.show(Snackbar::new("x").icon(mdi::delete));
    });
    let _ = button("x").action(|manager: SnackbarManager| manager.dismiss());
}

// ---------------------------------------------------------------------------
// components.md § "## Overlays: snackbars, cards, suspense" — rust block 35/39
// ---------------------------------------------------------------------------
pub fn components_block_35() -> impl View {
    use waterui::env::use_env;
    use waterui::snackbar::{Snackbar, SnackbarManager};

    use_env(|manager: SnackbarManager| {
        text("Copied?").on_tap(move || manager.show(Snackbar::new("Copied")))
    })
}

// ---------------------------------------------------------------------------
// components.md § "## Overlays: snackbars, cards, suspense, full screen" — rust block 36/39
// Listing: four overlay/composition helpers.
// ---------------------------------------------------------------------------
#[expect(
    clippy::redundant_closure,
    reason = "the snippet is transcribed verbatim from the skill; rewriting it to satisfy the lint would defeat this crate's purpose"
)]
pub fn components_block_36() {
    async fn load() -> Text {
        text("loaded")
    }
    fn body() -> impl View {
        text("body")
    }

    let content = text("content");
    let header = text("header");
    let view = Divider;

    use waterui::widget::disclosure; // not in the prelude

    let _ = {
        // Card; .style(CardStyle::Outlined) | Elevated | Filled
        card(content).title("Summary").subtitle("This week")
    };
    let _ = {
        // takes a future, not a closure; .loading(view) overrides the spinner
        suspense(async { load().await })
    };
    let _ = {
        // Disclosure::new(header, ..).expanded(&open) controls it
        disclosure(header, || body())
    };
    let _ = {
        view.floating() // backend-realized elevated floating surface
    };
}

// ---------------------------------------------------------------------------
// components.md § "## Overlays: snackbars, cards, suspense, full screen" (prose): `CardStyle`, `Suspense::loading` and
// `Disclosure::expanded`. Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn components_overlay_extras_prose() {
    use waterui::widget::Disclosure;

    let open = Binding::bool(false);

    let _ = card(text("c")).style(CardStyle::Outlined);
    let _ = card(text("c")).style(CardStyle::Elevated);
    let _ = card(text("c")).style(CardStyle::Filled);
    let _ = suspense(async { text("x") }).loading(text("loading"));
    let _ = Disclosure::new(text("h"), || text("b")).expanded(&open);
}

// ---------------------------------------------------------------------------
// components.md § "## Overlays: snackbars, cards, suspense, full screen"
// (prose): `.secure()` and the error-view types. Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn components_secure_and_error_prose() -> impl View {
    use std::io;
    use waterui::error::{ErrorView, ResultExt, error_view};

    let _ = Divider.secure();

    let _ = ErrorView::new(io::Error::other("failed"));
    let _ = ErrorView::from(io::Error::other("failed"));
    let _ = error_view(io::Error::other("failed")).builder(|e| text(e.to_string()));
    let _ = ErrorView::with_builder(io::Error::other("failed"), |e| text(e.to_string()));
    let loaded: Result<Str, io::Error> = Ok(Str::from("data"));
    let _: Result<Str, Text> = loaded.error_view(|e| text(e.to_string()));

    // A body may return `Result<impl View, ErrorView<_>>`.
    let body: Result<_, ErrorView<io::Error>> = Ok(text("ok"));
    body
}

// ---------------------------------------------------------------------------
// components.md § "## Badges, avatars, tables, focus" — rust block 37/39
// Listing: three independent widgets. `photo_url` and `Field` are glue.
// ---------------------------------------------------------------------------
pub fn components_block_37(photo_url: waterui::Url) {
    #[derive(Clone, PartialEq, Eq)]
    enum Field {
        Email,
    }
    let email = Binding::container(Str::from(""));
    let focus = Binding::container(None::<Field>);

    let _ = {
        text("Inbox").badge(3_u32) // 0 hides; BadgeValue::{Hidden, Dot, Count(u32), Text(Text)}; badge::Badge::new(v, view).color(..)
    };
    let _ = {
        avatar("Grace Hopper") // initials when there is no image; the name is always spoken
            .image(photo_url) // a signal of Url: the fallback shows until it decodes
            .shape(RoundedRectangle::new(16.0))
            .side(64.0)
            .ring(Color::accent(), 2.0)
    };
    let _ = {
        field("Email", &email).focused(&focus, Field::Email) // focused while `focus` holds Some(Field::Email)
    };
}

// ---------------------------------------------------------------------------
// components.md § "## Badges, avatars, tables, focus" (prose): the
// general `Avatar` constructor. Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn components_avatar_prose() {
    use waterui::widget::Avatar;

    let _ = Avatar::new("Katherine Johnson", || text("KJ").bold(true));

    // Prose (not counted): `.dynamic_range(DynamicRange::High)`.
    let _ = avatar("Grace Hopper").dynamic_range(DynamicRange::High);
}

// ---------------------------------------------------------------------------
// components.md § "## Badges, avatars, tables, focus" (prose): row-major
// `Table` with sortable columns, selection, and view cells. Not counted as a
// rust block.
// ---------------------------------------------------------------------------
pub fn components_table_prose() {
    #[derive(Clone)]
    struct Person {
        id: u64,
        name: String,
    }
    impl Identifiable for Person {
        type Id = u64;
        fn id(&self) -> Self::Id {
            self.id
        }
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Sort {
        Name,
    }

    let people = BindingList::from(vec![Person {
        id: 1,
        name: "Ada".into(),
    }]);
    let sel = Binding::container(Some(1_u64));
    let order = Binding::container(Some(TableSort::new(Sort::Name, SortDirection::Ascending)));

    let _ = Table::new(
        people.clone(),
        (
            TableColumn::new("Name", |p: &Person| text(p.name.clone())).sortable(Sort::Name),
            TableColumn::new("Avatar", |p: &Person| avatar(p.name.clone())),
        ),
    )
    .selection(&sel)
    .sort_order(&order);

    let _ = table(people, (col("Name", |p: &Person| text(p.name.clone())),));
}

// ---------------------------------------------------------------------------
// components.md § "## Accessibility modifiers" — rust block 38/39
// Method-fragment listing applied to fresh receivers.
// ---------------------------------------------------------------------------
pub fn components_block_38() {
    let active = Binding::bool(true);
    let archive = || {};
    let increment = || {};
    let decrement = || {};

    use waterui::accessibility::{
        AccessibilityAnnouncer, AccessibilityRole, AccessibilityState, LiveRegion,
    };

    let view = Divider;
    let _ = {
        view.a11y_label("Delete message") // override the derived label
    };
    let view = Divider;
    let _ = {
        view.a11y_hint("Opens the thread") // supplemental outcome hint (IntoText)
    };
    let view = Divider;
    let _ = {
        view.a11y_id("inbox.row.3") // stable automation id — reaches XCUITest and Android
    };
    let view = Divider;
    let _ = { view.a11y_role(AccessibilityRole::Button) };
    let view = Divider;
    let _ = { view.a11y_live(LiveRegion::Polite) };
    let view = Divider;
    let _ = {
        view.a11y_hidden(true) // or a reactive boolean signal
    };
    let view = Divider;
    let _ = { view.a11y_state(active.map(|a| AccessibilityState::new().selected(a))) };
    let view = Divider;
    let _ = {
        view.a11y_action("Archive", archive) // chainable named actions in declaration order
    };
    let view = Divider;
    let _ = {
        view.a11y_adjustable(increment, decrement) // VoiceOver / TalkBack increment & decrement
    };
    let _ = button("Upload").action(|a: AccessibilityAnnouncer| a.announce("Upload complete"));
    let _ = (AccessibilityRole::Status, AccessibilityRole::Alert);
}

// ---------------------------------------------------------------------------
// components.md § "## Accessibility modifiers" (prose): the constant state,
// children and geometry modifiers. Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn components_a11y_explicit_prose() {
    use waterui::accessibility::{
        AccessibilityChildren, AccessibilityGeometry, AccessibilityState,
    };

    let _ = Divider.a11y_state(AccessibilityState::new().selected(true));
    let _ = Divider.a11y_state(AccessibilityState::new().invalid(Some("Value is required.")));
    let _ = Divider.a11y_state(AccessibilityState::new().invalid(None::<&str>));
    let _ = Divider.a11y_children(AccessibilityChildren::ExcludeDescendants);
    let _ = Divider.a11y_children(AccessibilityChildren::Combine);
    let _ = Divider.a11y_children(AccessibilityChildren::Automatic);
    let _ = Divider.a11y_geometry(AccessibilityGeometry::Allocation);
    let _ = Divider.a11y_geometry(AccessibilityGeometry::Region(Rect::new(
        Point::zero(),
        Size::new(24.0, 24.0),
    )));
    let _ = AccessibilityGeometry::Response;
}

// ---------------------------------------------------------------------------
// components.md § "## Dialogs (alerts, confirmations)" — rust block 39/39
// `trash_photo` is the doc's stand-in for the caller's own handler.
// ---------------------------------------------------------------------------
pub fn components_block_39() {
    fn trash_photo() {}

    use waterui::dialog::{Dialog, DialogAction};

    let presented = binding(false);
    let _ = button("Delete")
        .action({
            let presented = presented.clone();
            move || presented.set(true)
        })
        .dialog(
            Dialog::new(&presented, "Delete photo?") // title takes impl IntoText
                .message("This cannot be undone.") // optional, also IntoText
                .action(DialogAction::cancel("Cancel", || {}))
                .action(DialogAction::destructive("Delete", |_: Environment| {
                    trash_photo()
                })),
        );
}

// ---------------------------------------------------------------------------
// Block 40 — `Sheet` modal presentation
// ---------------------------------------------------------------------------
pub fn components_block_40() {
    use waterui::sheet::{Sheet, SheetDetent};

    let open = binding(false);
    let _ = button("Filters")
        .action({
            let open = open.clone();
            move || open.set(true)
        })
        .sheet(
            Sheet::new(&open, || {
                vstack((
                    text("Filter options"),
                    button("Done").action(|dismiss: Dismiss| dismiss.dismiss()),
                ))
            })
            .detents([SheetDetent::Medium, SheetDetent::Large])
            .label("Filter options")
            .on_dismiss(|| {}),
        );
}

// ---------------------------------------------------------------------------
// Block — `ResizableSplit` draggable split container
// ---------------------------------------------------------------------------
pub fn components_resizable_split_block() {
    let split = binding(0.35_f32);
    let _ = ResizableSplit::horizontal(
        &split,
        (
            SplitPane::new(text("Sidebar")).min_size(160.0),
            SplitPane::new(text("Editor")).min_size(240.0),
        ),
    )
    .divider_style(SplitDividerStyle::Thin);
}
