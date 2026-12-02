//! End-to-end semantic tests for navigation components.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use waterui::ViewExt as _;
use waterui::component::button;
use waterui::layout::stack::vstack;
use waterui::reactive::{Signal as _, SignalExt as _};
use waterui::sheet::Sheet;
use waterui::text::{Text, text};
use waterui::{Binding, Dismiss, OneOf2, View};
use waterui_navigation::tab::{Tab, Tabs};
use waterui_navigation::{
    NavigationLink, NavigationPath, NavigationSplitView, NavigationStack, NavigationView,
};
use waterui_testing::{Role, SemanticApp, UiBuilder};

#[derive(Clone, Debug, PartialEq, Eq)]
enum TestRoute {
    First,
    Second,
}

fn tabs_view() -> impl View {
    let selection = Binding::container(0usize);

    Tabs::new(
        &selection,
        (
            Tab::new("Home Tab", || {
                NavigationView::new("Home", Text::new("home content"))
            }),
            Tab::new("Settings Tab", || {
                NavigationView::new("Settings", Text::new("settings content"))
            }),
        ),
    )
}

fn stack_view() -> impl View {
    NavigationStack::new(NavigationView::new(
        "Root",
        vstack((NavigationLink::new("Open Detail", || {
            NavigationView::new("Detail", Text::new("detail content"))
        }),)),
    ))
}

fn path_stack_nested_value_link_view() -> impl View {
    path_stack_nested_value_link_view_with_path(NavigationPath::new())
}

fn path_stack_nested_value_link_view_with_path(path: NavigationPath<TestRoute>) -> impl View {
    NavigationStack::with_path(
        path,
        NavigationView::new(
            "Root",
            vstack((NavigationLink::value("Open First", TestRoute::First),)),
        ),
    )
    .destination(|route| match route {
        TestRoute::First => NavigationView::new(
            "First",
            OneOf2::A(vstack((NavigationLink::value(
                "Open Second",
                TestRoute::Second,
            ),))),
        ),
        TestRoute::Second => NavigationView::new("Second", OneOf2::B(Text::new("second content"))),
    })
}

/// A path-backed stack whose root and first destination both also offer a
/// destination-building link, so both link kinds share one stack.
fn mixed_link_view_with_path(path: NavigationPath<TestRoute>) -> impl View {
    NavigationStack::with_path(
        path,
        NavigationView::new(
            "Root",
            vstack((
                NavigationLink::value("Open Value", TestRoute::First),
                NavigationLink::new("Open Builder", || {
                    NavigationView::new("Builder", Text::new("builder content"))
                }),
            )),
        ),
    )
    .destination(|route| match route {
        TestRoute::First => NavigationView::new(
            "First",
            OneOf2::A(vstack((
                Text::new("first content"),
                NavigationLink::new("Open Nested Builder", || {
                    NavigationView::new("Nested Builder", Text::new("nested builder content"))
                }),
            ))),
        ),
        TestRoute::Second => NavigationView::new("Second", OneOf2::B(Text::new("second content"))),
    })
    .page_transition(waterui_navigation::navigation_transition::none())
}

fn path_root_lifecycle_view(appeared: Rc<Cell<u32>>, disappeared: Rc<Cell<u32>>) -> impl View {
    NavigationStack::with_path(
        NavigationPath::<TestRoute>::new(),
        NavigationView::new(
            "Path Root",
            NavigationLink::value("Open Path Detail", TestRoute::First),
        )
        .on_navigation_appear(move || appeared.set(appeared.get() + 1))
        .on_navigation_disappear(move || disappeared.set(disappeared.get() + 1)),
    )
    .destination(|route| match route {
        TestRoute::First => NavigationView::new("Path Detail", Text::new("path detail content")),
        TestRoute::Second => unreachable!("this test never pushes the second route"),
    })
    .page_transition(waterui_navigation::navigation_transition::none())
}

fn restored_path_lifecycle_view(
    path: NavigationPath<TestRoute>,
    root_appeared: Rc<Cell<u32>>,
    destination_appeared: Rc<Cell<u32>>,
    destination_disappeared: Rc<Cell<u32>>,
    destination_popped: Rc<Cell<u32>>,
) -> impl View {
    NavigationStack::with_path(
        path,
        NavigationView::new("Restored Root", Text::new("restored root content"))
            .on_navigation_appear(move || root_appeared.set(root_appeared.get() + 1)),
    )
    .destination(move |route| {
        let appeared = Rc::clone(&destination_appeared);
        let disappeared = Rc::clone(&destination_disappeared);
        let popped = Rc::clone(&destination_popped);
        let (title, content) = match route {
            TestRoute::First => ("Restored First", "restored first content"),
            TestRoute::Second => ("Restored Second", "restored second content"),
        };
        NavigationView::new(title, Text::new(content))
            .on_navigation_appear(move || appeared.set(appeared.get() + 1))
            .on_navigation_disappear(move || disappeared.set(disappeared.get() + 1))
            .on_navigation_pop(move || popped.set(popped.get() + 1))
    })
    .page_transition(waterui_navigation::navigation_transition::none())
}

fn denied_pop_view(attempts: Rc<Cell<u32>>) -> impl View {
    NavigationStack::new(NavigationView::new(
        "Root",
        NavigationLink::new("Open Locked", move || {
            let attempts = Rc::clone(&attempts);
            NavigationView::new("Locked", Text::new("locked content"))
                .navigation_pop_enabled(false)
                .on_navigation_pop_attempted(move || attempts.set(attempts.get() + 1))
        }),
    ))
    .page_transition(waterui_navigation::navigation_transition::none())
}

fn lifecycle_view(
    appeared: Rc<Cell<u32>>,
    disappeared: Rc<Cell<u32>>,
    popped: Rc<Cell<u32>>,
) -> impl View {
    NavigationStack::new(NavigationView::new(
        "Root",
        NavigationLink::new("Open Lifecycle", move || {
            let appeared = Rc::clone(&appeared);
            let disappeared = Rc::clone(&disappeared);
            let popped = Rc::clone(&popped);
            NavigationView::new("Lifecycle", Text::new("lifecycle content"))
                .on_navigation_appear(move || appeared.set(appeared.get() + 1))
                .on_navigation_disappear(move || disappeared.set(disappeared.get() + 1))
                .on_navigation_pop(move || popped.set(popped.get() + 1))
        }),
    ))
    .page_transition(waterui_navigation::navigation_transition::none())
}

fn split_view() -> impl View {
    let selection = Binding::container(None::<i32>);

    NavigationSplitView::new(
        &selection,
        {
            let selection = selection.clone();
            move || {
                vstack((waterui::component::button("Select Detail")
                    .action(
                        |waterui::State(selection): waterui::State<Binding<Option<i32>>>| {
                            selection.set(Some(7));
                        },
                    )
                    .state(&selection),))
            }
        },
        |value| NavigationView::new("Detail", Text::new(format!("detail:{value}"))),
    )
    .placeholder(|| Text::new("placeholder content"))
}

/// Each tab owns a navigation stack, the composition an app uses for
/// tab-scoped push navigation: pushing inside one tab must leave the other
/// tab's stack where the user left it.
fn tabs_with_stacks_view() -> impl View {
    let selection = Binding::container(0usize);

    Tabs::new(
        &selection,
        (
            Tab::new("Home Tab", || {
                NavigationStack::new(NavigationView::new(
                    "Home Root",
                    NavigationLink::new("Open Home Detail", || {
                        NavigationView::new("Home Detail", Text::new("home detail content"))
                    }),
                ))
            }),
            Tab::new("Settings Tab", || {
                NavigationStack::new(NavigationView::new(
                    "Settings Root",
                    Text::new("settings root content"),
                ))
            }),
        ),
    )
}

#[waterui::test(tabs_with_stacks_view)]
fn tab_scoped_stack_pushes_without_disturbing_other_tabs(app: &mut SemanticApp) {
    app.query()
        .role(Role::BUTTON)
        .label("Open Home Detail")
        .tap();
    app.query()
        .role(Role::LABEL)
        .label("home detail content")
        .assert_exists();

    app.query().role(Role::TAB).label("Settings Tab").tap();
    app.query()
        .role(Role::LABEL)
        .label("settings root content")
        .assert_exists();
    app.query()
        .role(Role::LABEL)
        .label("home detail content")
        .assert_not_exists();

    app.query().role(Role::TAB).label("Home Tab").tap();
    app.query()
        .role(Role::LABEL)
        .label("home detail content")
        .assert_exists();
}

#[waterui::test(tabs_view)]
fn tabs_tap_switches_selection_and_content(app: &mut SemanticApp) {
    app.query().role(Role::TAB_LIST).assert_exists();
    app.query()
        .role(Role::TAB)
        .label("Home Tab")
        .assert_exists();
    app.query()
        .role(Role::TAB)
        .label("Settings Tab")
        .assert_exists();
    app.query()
        .role(Role::LABEL)
        .label("home content")
        .assert_exists();
    app.query().role(Role::TAB).label("Settings Tab").tap();
    app.query()
        .role(Role::TAB)
        .label("Settings Tab")
        .selected(true)
        .assert_exists_within(Duration::from_millis(200));
    app.query()
        .role(Role::LABEL)
        .label("settings content")
        .assert_exists();
}

#[waterui::test(stack_view)]
fn navigation_link_push_and_back_pop_update_content(app: &mut SemanticApp) {
    app.query()
        .role(Role::BUTTON)
        .label("Open Detail")
        .assert_exists();
    app.query().role(Role::BUTTON).label("Open Detail").tap();
    app.query().role(Role::BUTTON).label("Back").assert_exists();
    app.query()
        .role(Role::LABEL)
        .label("detail content")
        .assert_exists();
    app.query().role(Role::BUTTON).label("Back").tap();
    app.query()
        .role(Role::BUTTON)
        .label("Open Detail")
        .assert_exists_within(Duration::from_millis(200));
}

#[waterui::test(path_stack_nested_value_link_view)]
fn path_stack_keeps_value_links_active_inside_destination(app: &mut SemanticApp) {
    app.query().role(Role::BUTTON).label("Open First").tap();
    app.query()
        .role(Role::BUTTON)
        .label("Open Second")
        .assert_exists();
    app.query().role(Role::BUTTON).label("Open Second").tap();
    app.query()
        .role(Role::LABEL)
        .label("second content")
        .assert_exists_within(Duration::from_millis(200));
}

#[waterui::test()]
fn native_back_updates_the_explicit_navigation_path(ui: UiBuilder) {
    let path = NavigationPath::<TestRoute>::new();
    let mounted_path = path.clone();
    let mut app =
        ui.mount(move || path_stack_nested_value_link_view_with_path(mounted_path.clone()));

    app.query().role(Role::BUTTON).label("Open First").tap();
    app.query().role(Role::BUTTON).label("Open Second").tap();
    assert_eq!(path.snapshot(), vec![TestRoute::First, TestRoute::Second]);

    app.query().role(Role::BUTTON).label("Back").tap();
    assert_eq!(path.snapshot(), vec![TestRoute::First]);
    app.query()
        .role(Role::BUTTON)
        .label("Open Second")
        .assert_exists();
}

/// A destination-building link inside a path-backed stack owns its own entry:
/// it must push and pop without ever consuming a route.
#[waterui::test()]
fn a_builder_link_in_a_path_stack_pops_without_touching_the_path(ui: UiBuilder) {
    let path = NavigationPath::<TestRoute>::new();
    let mounted_path = path.clone();
    let mut app = ui.mount(move || mixed_link_view_with_path(mounted_path.clone()));

    app.query().role(Role::BUTTON).label("Open Builder").tap();
    app.query()
        .role(Role::LABEL)
        .label("builder content")
        .assert_exists();
    assert!(
        path.snapshot().is_empty(),
        "a builder link must not write a route"
    );

    app.query().role(Role::BUTTON).label("Back").tap();
    app.query()
        .role(Role::BUTTON)
        .label("Open Builder")
        .assert_exists_within(Duration::from_millis(200));
    assert_eq!(path.snapshot(), []);
}

/// With a builder entry stacked on top of a route, Back must unwind them in
/// order: the builder entry first, then the route underneath it.
#[waterui::test()]
fn a_builder_link_above_a_route_unwinds_in_order(ui: UiBuilder) {
    let path = NavigationPath::<TestRoute>::new();
    let mounted_path = path.clone();
    let mut app = ui.mount(move || mixed_link_view_with_path(mounted_path.clone()));

    app.query().role(Role::BUTTON).label("Open Value").tap();
    assert_eq!(path.snapshot(), vec![TestRoute::First]);
    app.query()
        .role(Role::BUTTON)
        .label("Open Nested Builder")
        .tap();
    app.query()
        .role(Role::LABEL)
        .label("nested builder content")
        .assert_exists();
    assert_eq!(
        path.snapshot(),
        vec![TestRoute::First],
        "the builder entry sits above the route without changing it"
    );

    app.query().role(Role::BUTTON).label("Back").tap();
    app.query()
        .role(Role::BUTTON)
        .label("Open Nested Builder")
        .assert_exists_within(Duration::from_millis(200));
    assert_eq!(
        path.snapshot(),
        vec![TestRoute::First],
        "popping the builder entry must not consume the route"
    );

    app.query().role(Role::BUTTON).label("Back").tap();
    app.query()
        .role(Role::BUTTON)
        .label("Open Value")
        .assert_exists_within(Duration::from_millis(200));
    assert_eq!(path.snapshot(), []);
}

#[waterui::test()]
fn explicit_path_root_keeps_native_chrome_and_lifecycle(ui: UiBuilder) {
    let appeared = Rc::new(Cell::new(0));
    let disappeared = Rc::new(Cell::new(0));
    let mounted_appeared = Rc::clone(&appeared);
    let mounted_disappeared = Rc::clone(&disappeared);
    let mut app = ui.mount(move || {
        path_root_lifecycle_view(
            Rc::clone(&mounted_appeared),
            Rc::clone(&mounted_disappeared),
        )
    });

    app.query().label("Path Root").assert_exists();
    assert_eq!(appeared.get(), 1);
    assert_eq!(disappeared.get(), 0);

    app.query()
        .role(Role::BUTTON)
        .label("Open Path Detail")
        .tap();
    assert_eq!(appeared.get(), 1);
    assert_eq!(disappeared.get(), 1);
    app.query()
        .role(Role::LABEL)
        .label("path detail content")
        .assert_exists();

    app.query().role(Role::BUTTON).label("Back").tap();
    assert_eq!(appeared.get(), 2);
    assert_eq!(disappeared.get(), 1);
    app.query().label("Path Root").assert_exists();
}

#[waterui::test()]
fn restored_path_and_atomic_multi_pop_have_exact_lifecycle(ui: UiBuilder) {
    let path = NavigationPath::from_iter([TestRoute::First, TestRoute::Second]);
    let mounted_path = path.clone();
    let root_appeared = Rc::new(Cell::new(0));
    let destination_appeared = Rc::new(Cell::new(0));
    let destination_disappeared = Rc::new(Cell::new(0));
    let destination_popped = Rc::new(Cell::new(0));
    let mounted_root_appeared = Rc::clone(&root_appeared);
    let mounted_destination_appeared = Rc::clone(&destination_appeared);
    let mounted_destination_disappeared = Rc::clone(&destination_disappeared);
    let mounted_destination_popped = Rc::clone(&destination_popped);
    let mut app = ui.mount(move || {
        restored_path_lifecycle_view(
            mounted_path.clone(),
            Rc::clone(&mounted_root_appeared),
            Rc::clone(&mounted_destination_appeared),
            Rc::clone(&mounted_destination_disappeared),
            Rc::clone(&mounted_destination_popped),
        )
    });

    app.query()
        .role(Role::LABEL)
        .label("restored second content")
        .assert_exists();
    assert_eq!(root_appeared.get(), 0);
    assert_eq!(destination_appeared.get(), 1);
    assert_eq!(destination_disappeared.get(), 0);
    assert_eq!(destination_popped.get(), 0);

    path.clear();
    app.query()
        .role(Role::LABEL)
        .label("restored root content")
        .assert_exists_within(Duration::from_millis(200));
    assert_eq!(root_appeared.get(), 1);
    assert_eq!(destination_appeared.get(), 1);
    assert_eq!(destination_disappeared.get(), 1);
    assert_eq!(destination_popped.get(), 2);
}

#[waterui::test()]
fn denied_pop_reports_attempt_and_keeps_destination_active(ui: UiBuilder) {
    let attempts = Rc::new(Cell::new(0));
    let mounted_attempts = Rc::clone(&attempts);
    let mut app = ui.mount(move || denied_pop_view(Rc::clone(&mounted_attempts)));

    app.query().role(Role::BUTTON).label("Open Locked").tap();
    app.query().role(Role::BUTTON).label("Back").tap();

    assert_eq!(attempts.get(), 1);
    app.query()
        .role(Role::LABEL)
        .label("locked content")
        .assert_exists();
}

#[waterui::test()]
fn destination_lifecycle_distinguishes_disappear_from_completed_pop(ui: UiBuilder) {
    let appeared = Rc::new(Cell::new(0));
    let disappeared = Rc::new(Cell::new(0));
    let popped = Rc::new(Cell::new(0));
    let mounted_appeared = Rc::clone(&appeared);
    let mounted_disappeared = Rc::clone(&disappeared);
    let mounted_popped = Rc::clone(&popped);
    let mut app = ui.mount(move || {
        lifecycle_view(
            Rc::clone(&mounted_appeared),
            Rc::clone(&mounted_disappeared),
            Rc::clone(&mounted_popped),
        )
    });

    app.query().role(Role::BUTTON).label("Open Lifecycle").tap();
    assert_eq!(appeared.get(), 1);
    assert_eq!(disappeared.get(), 0);
    assert_eq!(popped.get(), 0);

    app.query().role(Role::BUTTON).label("Back").tap();
    assert_eq!(disappeared.get(), 1);
    assert_eq!(popped.get(), 1);
}

#[waterui::test(split_view, viewport = (1000, 844))]
fn split_view_selection_switches_placeholder_to_detail(app: &mut SemanticApp) {
    app.query()
        .role(Role::BUTTON)
        .label("Select Detail")
        .assert_exists();
    app.query()
        .role(Role::LABEL)
        .label("placeholder content")
        .assert_exists();
    app.query().role(Role::BUTTON).label("Select Detail").tap();
    app.query()
        .role(Role::LABEL)
        .label("detail:7")
        .assert_exists_within(Duration::from_millis(200));
}

#[waterui::test()]
fn path_signal_drives_on_change_and_derived_visibility(ui: UiBuilder) {
    let path = NavigationPath::<TestRoute>::new();
    let observed = Rc::new(RefCell::new(Vec::<Vec<TestRoute>>::new()));
    let mounted_path = path.clone();
    let mounted_observed = Rc::clone(&observed);

    let mut app = ui.mount(move || {
        let clear_path = mounted_path.clone();
        let observed_sink = Rc::clone(&mounted_observed);
        let root_view = vstack((
            NavigationLink::value("Open First", TestRoute::First),
            button("Back to root")
                .action(move || clear_path.clear())
                .visible(mounted_path.is_empty_signal().map(|empty| !empty)),
        ))
        .on_change(&mounted_path, move |routes: Vec<TestRoute>| {
            observed_sink.borrow_mut().push(routes);
        });

        NavigationStack::with_path(mounted_path.clone(), NavigationView::new("Root", root_view))
            .destination(|route| match route {
                TestRoute::First => NavigationView::new("First", text("first content")),
                TestRoute::Second => NavigationView::new("Second", text("second content")),
            })
    });

    app.query()
        .role(Role::BUTTON)
        .label("Back to root")
        .assert_not_exists();

    path.push(TestRoute::First);
    app.query()
        .role(Role::LABEL)
        .label("first content")
        .assert_exists_within(Duration::from_millis(200));

    assert_eq!(*observed.borrow(), vec![vec![TestRoute::First]]);

    path.pop();
    app.query()
        .role(Role::BUTTON)
        .label("Open First")
        .assert_exists_within(Duration::from_millis(200));

    assert_eq!(*observed.borrow(), vec![vec![TestRoute::First], vec![]]);
}

#[waterui::test()]
fn dismiss_is_absent_on_root_and_pops_pushed_closure_link_page(ui: UiBuilder) {
    let root_had_dismiss = Rc::new(Cell::new(None::<bool>));
    let root_probe = Rc::clone(&root_had_dismiss);
    let mut app = ui.mount(move || {
        let root_probe = Rc::clone(&root_probe);
        NavigationStack::new(NavigationView::new(
            "Root",
            vstack((
                button("Probe Root").action(move |dismiss: Option<Dismiss>| {
                    root_probe.set(Some(dismiss.is_some()));
                }),
                NavigationLink::new("Open Detail", || {
                    NavigationView::new(
                        "Detail",
                        vstack((button("Dismiss Detail").action(|dismiss: Dismiss| {
                            dismiss.dismiss();
                        }),)),
                    )
                }),
            )),
        ))
    });

    app.query().role(Role::BUTTON).label("Probe Root").tap();
    assert_eq!(root_had_dismiss.get(), Some(false));

    app.query().role(Role::BUTTON).label("Open Detail").tap();
    app.query()
        .role(Role::BUTTON)
        .label("Dismiss Detail")
        .assert_exists_within(Duration::from_millis(200));

    app.query().role(Role::BUTTON).label("Dismiss Detail").tap();
    app.query()
        .role(Role::BUTTON)
        .label("Open Detail")
        .assert_exists_within(Duration::from_millis(200));
}

#[waterui::test()]
fn dismiss_pops_path_driven_pushed_page_and_updates_path(ui: UiBuilder) {
    let path = NavigationPath::<TestRoute>::new();
    let observed_path = path.clone();
    let mut app = ui.mount(move || {
        NavigationStack::with_path(
            path.clone(),
            NavigationView::new(
                "Root",
                vstack((NavigationLink::value("Open First", TestRoute::First),)),
            ),
        )
        .destination(|route| match route {
            TestRoute::First => NavigationView::new(
                "First",
                OneOf2::A(vstack((
                    NavigationLink::value("Open Second", TestRoute::Second),
                    button("Dismiss First").action(|dismiss: Dismiss| dismiss.dismiss()),
                ))),
            ),
            TestRoute::Second => NavigationView::new(
                "Second",
                OneOf2::B(button("Dismiss Second").action(|dismiss: Dismiss| dismiss.dismiss())),
            ),
        })
    });

    app.query().role(Role::BUTTON).label("Open First").tap();
    app.query()
        .role(Role::BUTTON)
        .label("Open Second")
        .assert_exists_within(Duration::from_millis(200));

    app.query().role(Role::BUTTON).label("Open Second").tap();
    app.query()
        .role(Role::BUTTON)
        .label("Dismiss Second")
        .assert_exists_within(Duration::from_millis(200));
    assert_eq!(observed_path.len(), 2);

    app.query().role(Role::BUTTON).label("Dismiss Second").tap();
    app.query()
        .role(Role::BUTTON)
        .label("Dismiss First")
        .assert_exists_within(Duration::from_millis(200));
    assert_eq!(observed_path.len(), 1);

    app.query().role(Role::BUTTON).label("Dismiss First").tap();
    app.query()
        .role(Role::BUTTON)
        .label("Open First")
        .assert_exists_within(Duration::from_millis(200));
    assert!(observed_path.is_empty());
}

#[waterui::test()]
fn dismiss_closes_sheet_inside_pushed_navigation_page_before_popping(ui: UiBuilder) {
    let sheet_open = Binding::bool(false);
    let sheet_for_ui = sheet_open.clone();

    let mut app = ui.mount(move || {
        let sheet_for_page = sheet_for_ui.clone();
        NavigationStack::new(NavigationView::new(
            "Stack Root",
            NavigationLink::new("Push Detail", move || {
                let sheet_for_sheet = sheet_for_page.clone();
                let sheet_trigger = sheet_for_page.clone();
                NavigationView::new(
                    "Detail",
                    vstack((
                        button("Open Sheet").action(move || sheet_trigger.set(true)),
                        button("Pop Detail").action(|dismiss: Dismiss| dismiss.dismiss()),
                    ))
                    .sheet(Sheet::new(&sheet_for_sheet, || {
                        button("Close Sheet").action(|dismiss: Dismiss| dismiss.dismiss())
                    })),
                )
            }),
        ))
    });

    app.query().role(Role::BUTTON).label("Push Detail").tap();
    app.query()
        .role(Role::BUTTON)
        .label("Open Sheet")
        .assert_exists_within(Duration::from_millis(200));

    app.query().role(Role::BUTTON).label("Open Sheet").tap();
    app.query()
        .role(Role::BUTTON)
        .label("Close Sheet")
        .assert_exists_within(Duration::from_millis(200));
    assert!(sheet_open.snapshot());

    // Dismiss inside the sheet closes only the sheet, leaving the pushed page on top.
    app.query().role(Role::BUTTON).label("Close Sheet").tap();
    app.query()
        .role(Role::BUTTON)
        .label("Pop Detail")
        .assert_exists_within(Duration::from_millis(200));
    assert!(!sheet_open.snapshot());

    // Dismiss on the pushed page pops back to the stack root.
    app.query().role(Role::BUTTON).label("Pop Detail").tap();
    app.query()
        .role(Role::BUTTON)
        .label("Push Detail")
        .assert_exists_within(Duration::from_millis(200));
}

#[waterui::test()]
fn dismiss_inside_navigation_stack_nested_in_sheet_pops_before_closing_sheet(ui: UiBuilder) {
    let outer_sheet = Binding::bool(false);
    let outer_for_ui = outer_sheet.clone();

    let mut app = ui.mount(move || {
        let outer = outer_for_ui.clone();
        let outer_button = outer_for_ui.clone();
        vstack((button("Present Outer Sheet").action(move || outer_button.set(true)),)).sheet(
            Sheet::new(&outer, move || {
                NavigationStack::new(NavigationView::new(
                    "Sheet Root",
                    vstack((
                        button("Dismiss From Root").action(|dismiss: Dismiss| dismiss.dismiss()),
                        NavigationLink::new("Push Inside Sheet", || {
                            NavigationView::new(
                                "Pushed Inside Sheet",
                                button("Pop Pushed Page")
                                    .action(|dismiss: Dismiss| dismiss.dismiss()),
                            )
                        }),
                    )),
                ))
            }),
        )
    });

    app.query()
        .role(Role::BUTTON)
        .label("Present Outer Sheet")
        .tap();
    app.query()
        .role(Role::BUTTON)
        .label("Push Inside Sheet")
        .assert_exists_within(Duration::from_millis(200));

    app.query()
        .role(Role::BUTTON)
        .label("Push Inside Sheet")
        .tap();
    app.query()
        .role(Role::BUTTON)
        .label("Pop Pushed Page")
        .assert_exists_within(Duration::from_millis(200));
    assert!(outer_sheet.snapshot());

    // Dismiss on the pushed page pops the stack back to root without closing the sheet.
    app.query()
        .role(Role::BUTTON)
        .label("Pop Pushed Page")
        .tap();
    app.query()
        .role(Role::BUTTON)
        .label("Dismiss From Root")
        .assert_exists_within(Duration::from_millis(200));
    assert!(outer_sheet.snapshot());

    // Dismiss on the stack's root page inherits the enclosing sheet's Dismiss and closes it.
    app.query()
        .role(Role::BUTTON)
        .label("Dismiss From Root")
        .tap();
    app.query()
        .role(Role::BUTTON)
        .label("Present Outer Sheet")
        .assert_exists_within(Duration::from_millis(200));
    assert!(!outer_sheet.snapshot());
}
