//! Snippets from `.claude/skills/waterui/references/navigation.md`, in file
//! order. Transcription conventions are documented in the crate README.

use waterui::app::{App, AppMenuBar, Windows};
use waterui::navigation::NavigationToolbarItems;
use waterui::navigation::TabMove;
use waterui::prelude::*;
use waterui::reactive::binding;
use waterui::window::PresentMode::DisplaySynchronized;
use waterui::window::PresentMode::Unsynchronized;
use waterui::window::WindowColorRange::HighDynamicRange;
use waterui::window::WindowColorRange::Standard;
use waterui::window::WindowColorRange::WideGamut;
use waterui::window::WindowColorSpace::Preferred;
use waterui::window::WindowColorSpace::Required;
use waterui_icons_material_icon as mdi;

/// Glue: the app's model navigation.md's snippets thread through their views.
/// `#[state]` marks it an extractor, which `send_draft`'s bare `mail: Mail`
/// parameter relies on.
#[state]
#[derive(Clone)]
pub struct Mail;

impl Mail {
    fn send_draft(&self) {}
    fn mark_read(&self, _id: u64) {}
}

/// Glue: the settings route navigation.md refers to.
#[derive(Clone, PartialEq, Eq)]
pub enum SettingsRoute {
    Appearance,
}

/// Glue: blocks 3, 4, 5 and 8 name `MailRoute` outside the module that declares
/// it, so they get an identical file-scope copy rather than a `pub` added to
/// the snippet's own `enum MailRoute { .. }` line.
#[derive(Clone, PartialEq, Eq)]
pub enum MailRoute {
    Message(u64),
    Compose,
}

// `NavigationStack::with_path` and `.destination(..)` both take a
// `NavigationView`, so these glue helpers apply a navigation title the way
// navigation.md's own "Bar chrome on a destination" section prescribes.
fn inbox_root(_mail: Mail) -> NavigationView<impl View> {
    vstack((text("inbox"), Divider)).navigation_title("Inbox")
}
fn message_detail(_mail: Mail, _id: u64) -> NavigationView<impl View> {
    vstack((text("message"), Divider)).navigation_title("Message")
}
fn compose_page(_mail: Mail) -> NavigationView<impl View> {
    vstack((text("compose"), Divider)).navigation_title("Compose")
}
fn message_list(_mail: Mail) -> impl View {
    vstack((text("a"), text("b")))
}
fn library_split() -> impl View {
    text("library")
}
fn settings_stack() -> impl View {
    text("settings")
}
fn search_stack() -> impl View {
    text("search")
}
fn now_playing_bar() -> impl View {
    text("now playing")
}

// ---------------------------------------------------------------------------
// navigation.md § "## Tabs" — rust block 1/16
// ---------------------------------------------------------------------------
// navigation.md writes `mdi::` qualified so the icon set stays visible.
#[allow(unknown_lints, qualified_waterui_path)]
pub fn navigation_block_01() -> impl View {
    use waterui::navigation::TabStyle;

    fn inbox_stack() -> impl View {
        text("inbox stack")
    }
    let unread_count = Binding::u32(3);

    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Pane {
        Inbox,
        Library,
        Settings,
        Search,
    }

    let pane = binding(Pane::Inbox);

    Tabs::new(
        &pane,
        (
            Tab::new(label("Inbox").icon(mdi::inbox()), inbox_stack)
                .tag(Pane::Inbox)
                .badge(unread_count.clone()),
            Tab::new(label("Library").icon(mdi::image_album()), library_split).tag(Pane::Library),
            Tab::new(label("Settings").icon(mdi::cog()), settings_stack).tag(Pane::Settings),
            Tab::new(label("Search").icon(mdi::magnify()), search_stack)
                .tag(Pane::Search)
                .role(TabRole::Search), // iOS: the trailing system search tab; elsewhere a regular tab
        ),
    )
    .style(TabStyle::Automatic)
    .minimize_behavior(TabBarMinimizeBehavior::OnScrollDown) // iOS 26 collapses the bar while scrolling; ignored elsewhere
    .bottom_accessory(now_playing_bar()) // iOS 26 glass bar above the tab bar (mini-player slot); not shown elsewhere
}

// ---------------------------------------------------------------------------
// navigation.md § "## Tabs" (prose): a tuple and a `vec![Tab..]` selected by
// a `Binding<usize>`, `.enabled(..)`, `Tab::new`, the other tab styles and the
// `TabBarMinimizeBehavior` variants. Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn navigation_tabs_prose() -> impl View {
    use waterui::navigation::TabStyle;

    let selected = Binding::usize(0);
    let _ = TabBarMinimizeBehavior::Automatic;
    let _ = TabBarMinimizeBehavior::Never;
    let _ = TabBarMinimizeBehavior::OnScrollUp;
    let _ = Tabs::new(
        &selected,
        vec![Tab::new("Raw", || NavigationView::new("Raw", text("raw")))],
    )
    .style(TabStyle::Sidebar);
    let _ = Tabs::new(
        &selected,
        vec![Tab::new(label("Library"), library_split).enabled(true)],
    )
    .style(TabStyle::TabBar);
    Tabs::new(
        &selected,
        (
            Tab::new(label("Library"), library_split),
            Tab::new(label("Settings"), settings_stack),
        ),
    )
}

// ---------------------------------------------------------------------------
// navigation.md § "### Standalone tab strip (`TabStrip`)"
// ---------------------------------------------------------------------------
pub fn navigation_block_tab_strip() -> impl View {
    use waterui::navigation::{TabMove, TabStrip, TabStripItem};
    use waterui::reactive::collection::BindingList;

    #[derive(Clone, Debug, PartialEq, Eq, Identifiable)]
    struct DocTab {
        #[id]
        id: u64,
        title: Str,
        pinned: bool,
    }

    let docs = BindingList::from(vec![
        DocTab {
            id: 1,
            title: Str::from("main.rs"),
            pinned: true,
        },
        DocTab {
            id: 2,
            title: Str::from("lib.rs"),
            pinned: false,
        },
    ]);
    let active = Binding::u64(1);

    let close_docs = docs.clone();
    let move_docs = docs.clone();
    let next_id = Binding::u64(3); // The two initial tabs use 1 and 2.

    TabStrip::new(
        &active,
        ForEach::new(docs.clone(), |doc: DocTab| {
            TabStripItem::new(doc.title).closable(!doc.pinned)
        }),
    )
    .on_close(move |id: u64| {
        if let Some(pos) = close_docs.position(&id) {
            let _ = close_docs.clone().remove(pos);
        }
    })
    .on_move(move |mv: TabMove<u64>| {
        move_docs.clone().move_item(mv.from(), mv.to());
    })
    .trailing(
        button("+")
            .borderless()
            .action(
                |State(mut docs): State<BindingList<DocTab>>,
                 State(next_id): State<Binding<u64>>| {
                    let id = next_id.snapshot();
                    next_id.add_assign(1);
                    docs.push(DocTab {
                        id,
                        title: Str::from("untitled.rs"),
                        pinned: false,
                    });
                },
            )
            .state(&docs)
            .state(&next_id),
    )
}

/// Glue: `TabMove`'s `id()` / `target()` accessors and the `.leading(..)` slot
/// appear only in navigation.md's prose, not in the fence the block above
/// transcribes — proven here instead.
pub fn navigation_tabstrip_prose(mv: TabMove<u64>) -> impl View + use<> {
    use waterui::navigation::{TabStrip, TabStripItem};
    use waterui::reactive::collection::BindingList;

    let _ = (mv.id(), mv.target());

    #[derive(Clone, Identifiable)]
    struct Row(#[id] u64);

    let docs = BindingList::from(Vec::<Row>::new());
    let active = Binding::u64(0);
    TabStrip::new(
        &active,
        ForEach::new(docs, |_row: Row| TabStripItem::new("t").closable(true)),
    )
    .leading(button("Tabs").borderless().action(|| {}))
}

// ---------------------------------------------------------------------------
// navigation.md § "## Navigation stacks and routes" — rust block 2/16
// ---------------------------------------------------------------------------
pub mod navigation_block_02 {
    use super::{Mail, compose_page, inbox_root, message_detail};
    use waterui::prelude::*;

    #[derive(Clone, PartialEq)]
    enum MailRoute {
        Message(u64),
        Compose,
    }

    fn inbox_stack(mail: Mail) -> impl View {
        NavigationStack::with_path(NavigationPath::<MailRoute>::new(), inbox_root(mail.clone()))
            .destination(move |route| match route {
                MailRoute::Message(id) => message_detail(mail.clone(), id).map_content(OneOf2::A),
                MailRoute::Compose => compose_page(mail.clone()).map_content(OneOf2::B),
            })
    }

    /// Glue: the snippet only ever matches on the route enum, so the gate
    /// constructs both variants here to prove they exist.
    pub fn use_it(mail: Mail) -> impl View {
        let _ = (MailRoute::Message(1), MailRoute::Compose);
        inbox_stack(mail)
    }
}

// ---------------------------------------------------------------------------
// navigation.md § "## Navigation stacks and routes" — rust block 3/16
// Listing: a declarative link, then an imperative handler closure.
// ---------------------------------------------------------------------------
pub fn navigation_block_03() {
    let _ = {
        NavigationLink::value("Appearance", SettingsRoute::Appearance) // a tappable row/tile
    };

    // …or imperatively, from any handler, via the Navigator extractor:
    let _ = { |navigator: Navigator<MailRoute>| navigator.push(MailRoute::Compose) };
}

// ---------------------------------------------------------------------------
// navigation.md § "## Navigation stacks and routes" (prose): both extractor
// spellings work, and a link's first argument is `impl IntoLabel`.
// Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn navigation_extractor_spellings_prose() {
    fn row_content(_m: Str) -> impl View {
        text("row")
    }
    let message = Str::from("body");
    let sender = Binding::container(Str::from("Ada"));
    let subject = Binding::container(Str::from("Hi"));

    let _ = |navigator: Navigator<MailRoute>| navigator.push(MailRoute::Compose);
    let _ = NavigationLink::value(
        Label::new(text!("{sender}, {subject}"), move || {
            row_content(message.clone())
        }),
        SettingsRoute::Appearance,
    );
}

// ---------------------------------------------------------------------------
// navigation.md § "## Navigation stacks and routes" (prose): the other
// `Navigator` and `NavigationPath` operations, and a route-free
// `NavigationLink::new` inside `NavigationStack::new`.
// Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn navigation_path_operations_prose(navigator: Navigator<MailRoute>) -> impl View {
    navigator.pop_n(2);
    navigator.clear();
    navigator.pop_to_root();
    navigator.replace([MailRoute::Compose, MailRoute::Message(1)]);

    let path = NavigationPath::from(vec![MailRoute::Compose]);
    path.push(MailRoute::Message(2));
    let _ = path.pop();
    path.pop_n(1);
    path.clear();
    path.replace([MailRoute::Compose]);
    let _ = (path.len(), path.is_empty(), path.snapshot());
    let _ = (path.len_signal(), path.is_empty_signal());
    path.truncate(0);

    NavigationStack::new(inbox_root(Mail)).page_transition(navigation_transition::automatic())
}

// ---------------------------------------------------------------------------
// navigation.md § "## Navigation stacks and routes" — rust block 4/17
// ---------------------------------------------------------------------------
pub fn navigation_block_path_signal() -> impl View {
    let path = NavigationPath::<MailRoute>::new();
    let back_path = path.clone();

    vstack((button("Back to root")
        .action(move || back_path.clear())
        .visible(path.is_empty_signal().not()),))
    .on_change(&path, |routes: Vec<MailRoute>| {
        let _depth = routes.len();
    })
}

pub fn navigation_route_free_link_prose() -> impl View {
    let _ = NavigationLink::new("Details", || message_detail(Mail, 1));
    NavigationStack::new(inbox_root(Mail))
}

// ---------------------------------------------------------------------------
// navigation.md § "## Navigation stacks and routes" — rust block 4/16
// ---------------------------------------------------------------------------
pub fn navigation_block_04() {
    use waterui::Url;

    let path = NavigationPath::<MailRoute>::new();
    let router = NavigationRouter::new(path.clone())
        .route(|url| (url.path() == "/compose").then(|| vec![MailRoute::Compose]));

    let opened = router.open(&Url::new("waterui://app/compose"));
    let _ = opened;
}

// ---------------------------------------------------------------------------
// navigation.md § "## Going back, and destination lifecycle" — rust block 5/16
// ---------------------------------------------------------------------------
pub fn send_draft(mail: Mail, dismiss: Dismiss) {
    mail.send_draft();
    dismiss.dismiss(); // pops the pushed destination (or closes an enclosing Sheet / AnchoredOverlay)
}

// ---------------------------------------------------------------------------
// navigation.md § "## Going back, and destination lifecycle" — rust block 6/16
// ---------------------------------------------------------------------------
pub fn navigation_block_06() -> impl View {
    // Glue: the page body before `.navigation_title(..)` makes it a `NavigationView`;
    // block 2's `message_detail` is the titled destination built from it.
    fn message_body(_mail: Mail, _id: u64) -> impl View {
        vstack((text("message"), Divider))
    }
    let mail = Mail;
    let id = 7_u64;
    let subject = Binding::container(Str::from("Re: hello"));

    message_body(mail.clone(), id)
        .navigation_title(text!("{subject}"))
        .on_navigation_appear({
            let mail = mail.clone();
            move || mail.mark_read(id)
        })
}

// ---------------------------------------------------------------------------
// navigation.md § "## Bar chrome on a destination" — rust block 7/16
// ---------------------------------------------------------------------------
pub fn navigation_block_07() -> NavigationView<impl View> {
    fn message_list_page(mail: Mail) -> NavigationView<impl View> {
        let query = Binding::container(Str::from(""));
        let can_leave = Binding::bool(true);
        let unread = Binding::i32(2);

        let searching = Binding::bool(false);

        message_list(mail)
            .navigation_title("Inbox") // or .navigation_title(text!("{subject}"))
            .large_title() // or .inline_title()
            .navigation_subtitle(text!("{unread} unread"))
            .searchable(&query)
            .search_prompt("Search mail") // a field inside the bar, not above the content
            .search_active(&searching) // two-way Binding<bool>
            .on_search_submit(|| {}) // fires when the user commits the query
            .navigation_pop_enabled(can_leave) // refuse a back gesture reactively
            .on_navigation_pop_attempted(|m: SnackbarManager| {
                m.show(Snackbar::new("Finish the draft first"));
            })
    }

    message_list_page(Mail)
}

// ---------------------------------------------------------------------------
// navigation.md § "## Bar chrome on a destination" (prose):
// `NavigationView::new(title, content)` and `.inline_title()`.
// Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn navigation_view_new_prose() {
    let _ = NavigationView::new("Inbox", vstack((text("a"), Divider)));
    let _ = vstack((text("a"), Divider))
        .navigation_title("Inbox")
        .inline_title();
    let _ = navigation("Inbox", vstack((text("a"), Divider)));
}

// ---------------------------------------------------------------------------
// navigation.md § "## Bar chrome on a destination" (prose): the rest of the
// destination's chrome. Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn navigation_bar_chrome_prose() -> NavigationView<impl View> {
    let visible = Binding::bool(true);

    message_list(Mail)
        .navigation_title("Inbox")
        .navigation_title_display_mode(NavigationTitleDisplayMode::Medium)
        .navigation_bar_visibility(visible)
        .navigation_bar_color(Srgb::from_hex("#000000"))
        .on_navigation_pop(|| ())
}

// ---------------------------------------------------------------------------
// navigation.md § "## Toolbars" — rust block 8/16
// A bare method fragment; applied to a navigation destination receiver.
// ---------------------------------------------------------------------------
// navigation.md writes `mdi::` qualified so the icon set stays visible.
#[allow(unknown_lints, qualified_waterui_path)]
pub fn navigation_block_08() -> NavigationView<impl View, impl NavigationToolbarItems> {
    use waterui::navigation::{
        NavigationToolbar, NavigationToolbarItem, NavigationToolbarPlacement,
    };

    fn toggle_editing() {}
    let edit_title = Binding::container(Str::from("Edit"));

    message_list(Mail)
        .navigation_title("Inbox")
        .navigation_toolbar(
            NavigationToolbar::default()
                .item(NavigationToolbarItem::new(
                    NavigationToolbarPlacement::TopBarLeading,
                    button(text!("{edit_title}"))
                        .style(ButtonStyle::Plain)
                        .action(toggle_editing),
                ))
                .item(NavigationToolbarItem::action(
                    NavigationToolbarPlacement::PrimaryAction,
                    label("Compose").icon(mdi::pencil()),
                    |navigator: Navigator<MailRoute>| navigator.push(MailRoute::Compose),
                )),
        )
}

// ---------------------------------------------------------------------------
// navigation.md § "## Toolbars" — rust block 9/17
// ---------------------------------------------------------------------------
// navigation.md writes `mdi::` qualified so the icon set stays visible.
#[allow(unknown_lints, qualified_waterui_path)]
pub fn navigation_block_toolbar_item_state() {
    use waterui::navigation::{NavigationToolbarItem, NavigationToolbarPlacement};

    let draft_empty = Binding::bool(true);
    let is_editing = Binding::bool(true);

    let _ = NavigationToolbarItem::action(
        NavigationToolbarPlacement::Confirmation,
        label("Send").icon(mdi::send()),
        send_draft,
    )
    .disabled(draft_empty)
    .visible(is_editing);
}

// ---------------------------------------------------------------------------
// navigation.md § "## Toolbars" (prose): `NavigationToolbar::new(vec![items…])`
// and the complete placement set. Not counted as a rust block.
// ---------------------------------------------------------------------------
pub fn navigation_toolbar_prose() {
    use waterui::navigation::{
        NavigationToolbar, NavigationToolbarItem, NavigationToolbarPlacement,
    };

    let _ = NavigationToolbar::new(vec![NavigationToolbarItem::new(
        NavigationToolbarPlacement::Principal,
        button("Item").action(|| ()),
    )]);

    let _ = NavigationToolbarItem::action(
        NavigationToolbarPlacement::SecondaryAction,
        label("Share"),
        || (),
    );
    let _ = NavigationToolbarPlacement::PrimaryAction;
    let _ = NavigationToolbarPlacement::SecondaryAction;
    let _ = NavigationToolbarPlacement::Confirmation;
    let _ = NavigationToolbarPlacement::Cancellation;
    let _ = NavigationToolbarPlacement::BottomBar;
    let _ = NavigationToolbarPlacement::Status;
    let _ = NavigationToolbarPlacement::TopBarLeading;
    let _ = NavigationToolbarPlacement::TopBarTrailing;
}

// ---------------------------------------------------------------------------
// navigation.md § "### Styling, icons, fullscreen hiding, and backend
// differences" — rust block (fullscreen toolbar visibility)
// ---------------------------------------------------------------------------
#[allow(unknown_lints, qualified_waterui_path)]
pub fn navigation_block_toolbar_fullscreen(
    window_state: &Binding<waterui::window::WindowState>,
) -> impl View + use<> {
    fn workspace_body() -> impl View {
        text("workspace")
    }
    fn open_settings() {}

    use waterui::window::WindowState;

    fn workspace(window_state: &Binding<WindowState>) -> impl View + use<> {
        let show_bar = window_state.equal_to(WindowState::Fullscreen).not();

        workspace_body()
            .navigation_title("Workspace")
            .navigation_bar_visibility(show_bar)
            .navigation_toolbar(
                NavigationToolbar::default().item(NavigationToolbarItem::action(
                    NavigationToolbarPlacement::PrimaryAction,
                    label("Settings").icon(mdi::cog()),
                    open_settings,
                )),
            )
    }

    workspace(window_state)
}

// ---------------------------------------------------------------------------
// navigation.md § "## Transitions" — rust block 9/16
// Method-fragment listing applied to a navigation destination receiver.
// ---------------------------------------------------------------------------
pub fn navigation_block_09() {
    use waterui::PropertyTransition;
    use waterui::navigation::navigation_transition;

    #[derive(Clone, Copy, Hash, PartialEq, Eq)]
    struct PhotoRoute(usize);

    let dest = message_list(Mail).navigation_title("Inbox");
    let _ = { dest.page_transition(navigation_transition::zoom(PhotoRoute(1))) };
    let dest = message_list(Mail).navigation_title("Inbox");
    let _ = { dest.page_transition(navigation_transition::fade()) };
    let dest = message_list(Mail).navigation_title("Inbox");
    let _ = { dest.page_transition(navigation_transition::none()) };
    let dest = message_list(Mail).navigation_title("Inbox");
    let _ = { dest.page_transition(PropertyTransition::opacity()) };
}

// ---------------------------------------------------------------------------
// navigation.md § "## Transitions" — rust block 10/16
// Listing: the two halves of a matched zoom.
// ---------------------------------------------------------------------------
pub fn navigation_block_10() {
    #[derive(Clone, Copy, Hash, PartialEq, Eq)]
    struct PhotoRoute(usize);

    let index = 3_usize;

    let tile = text("tile");
    let _ = { tile.navigation_transition_source(PhotoRoute(index)) };
    let hero = text("hero");
    let _ = { hero.navigation_transition_destination(PhotoRoute(index)) };
}

// ---------------------------------------------------------------------------
// navigation.md § "## Split views" — rust block 11/16
// ---------------------------------------------------------------------------
pub fn navigation_block_11() -> impl View {
    use waterui::navigation::{ColumnWidth, NavigationSplitStyle};

    #[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
    enum Album {
        #[default]
        Recents,
    }
    fn album_sidebar(_sel: &Binding<Option<Album>>) -> impl View + use<> {
        text("sidebar")
    }
    fn album_detail(_album: Album) -> NavigationView<impl View> {
        vstack((text("detail"), Divider)).navigation_title("Detail")
    }

    use waterui::navigation::NavigationSplitView;

    let selection: Binding<Option<Album>> = binding(Some(Album::default()));
    let sidebar_selection = selection.clone();

    NavigationSplitView::new(
        &selection,
        move || album_sidebar(&sidebar_selection),
        album_detail,
    )
    .sidebar_width(ColumnWidth::new(220.0, 280.0, 360.0)) // min, ideal, max
    .style(NavigationSplitStyle::ProminentDetail)
    .placeholder(|| text("No album selected"))
}

// ---------------------------------------------------------------------------
// navigation.md § "## Split views" (prose): `three_column`,
// `.column_visibility(..)` and the other split styles. Not counted as a rust
// block.
// ---------------------------------------------------------------------------
pub fn navigation_split_prose() -> impl View {
    use waterui::navigation::{
        NavigationSplitColumnVisibility, NavigationSplitStyle, NavigationSplitView,
    };

    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Section {
        Recents,
    }
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Item {
        First,
    }

    let sidebar_selection: Binding<Option<Section>> = binding(Some(Section::Recents));
    let content_selection: Binding<Option<Item>> = binding(Some(Item::First));

    let _ = NavigationSplitView::new(&sidebar_selection, text("sidebar"), |_: Section| {
        vstack((text("detail"), Divider)).navigation_title("Detail")
    })
    .style(NavigationSplitStyle::Automatic)
    .style(NavigationSplitStyle::Balanced);

    NavigationSplitView::three_column(
        &sidebar_selection,
        &content_selection,
        text("sidebar"),
        |_: Section| vstack((text("content"), Divider)).navigation_title("Content"),
        |_: Item| vstack((text("detail"), Divider)).navigation_title("Detail"),
    )
    .column_visibility(NavigationSplitColumnVisibility::DoubleColumn)
}

// ---------------------------------------------------------------------------
// navigation.md § "## Windows" — rust block 12/16
// ---------------------------------------------------------------------------
#[expect(
    clippy::redundant_closure,
    reason = "the snippet is transcribed verbatim from the skill; rewriting it to satisfy the lint would defeat this crate's purpose"
)]
#[allow(unknown_lints, qualified_waterui_path)]
pub fn navigation_block_12(env: Environment) -> App<impl Windows> {
    fn scene() -> impl View {
        text("scene")
    }
    fn compose() {}
    fn open_settings() {}
    let status = Binding::container(Str::from("ready"));

    use waterui::window::{Window, WindowStyle};

    let _: Option<WindowStyle> = None;

    fn window_toolbar(status: &Binding<Str>) -> impl View + use<> {
        let status = status.clone();
        hstack((
            button(label("Compose").icon(mdi::pencil()))
                .borderless()
                .action(compose),
            button(label("Settings").icon(mdi::cog()))
                .borderless()
                .action(open_settings),
            text!("{status}").caption(),
        ))
        .spacing(8.0)
    }

    App::new(env).window(
        Window::new("WaterUI Menu Examples", move || scene()).toolbar(window_toolbar(&status)),
    )
}

// ---------------------------------------------------------------------------
// navigation.md § "## Windows" (prose): the `Window` builder — `.style(..)`
// with a `WindowStyle` or a `Binding<WindowStyle>`, `handle().set_style(..)`,
// `.background(..)` with a `Binding<WindowBackground>`, `set_background(..)`
// with a colour and a material, `.background(..)` with a Color or a Material,
// the three `WindowBackground` variants, `.icon(..)` with a `WindowIcon` or a
// `Binding<Option<WindowIcon>>`, `set_icon(..)`, `.resizable(bool)`,
// `.min_size(..)` / `.max_size(..)` (one `impl IntoSignal<Size>` each),
// `.level(..)` / `.resize_increments(..)`, `.title(..)`, `.placement(..)`,
// `.activation(..)`, `.app_id(..)` / `.instance_name(..)`, `.closable(..)`,
// `.default_size(..)`, `.frame(..)`, `.attention(..)`, the `WindowState`
// variants, and `WindowHandle` controls & handler extraction. Not counted as a
// rust block.
// ---------------------------------------------------------------------------
pub fn navigation_window_builder_prose() {
    use waterui::background::Material;
    use waterui::window::{
        Activation, Monitor, MonitorSelector, UserAttention, Window, WindowBackground,
        WindowHandle, WindowIcon, WindowLevel, WindowState, WindowStyle,
    };

    let state = Binding::<WindowState>::default();

    let window = Window::new("W", || text("c"))
        .state(&state)
        .style(WindowStyle::Titled)
        .background(Color::transparent())
        .resizable(true)
        .min_size(Size::new(320.0, 240.0))
        .max_size(Size::new(1920.0, 1080.0))
        .level(WindowLevel::AlwaysOnTop)
        .resize_increments(Size::new(80.0, 24.0));
    let handle = window.handle();
    handle.maximize();
    handle.request_close();
    handle.request_attention(UserAttention::Informational);
    handle.cancel_attention();
    let _ = Window::new("W", || text("c"))
        .state(&state)
        .style(WindowStyle::Borderless)
        .background(Material::Regular);
    let style = binding(WindowStyle::Titled);
    let background = binding(WindowBackground::Opaque);
    let window = Window::new("W", || text("c"))
        .state(&state)
        .style(style.clone())
        .background(background.clone());
    window.handle().set_style(WindowStyle::Borderless);
    window
        .handle()
        .set_background(Color::srgb_hex("#000000").with_opacity(0.8));
    window.handle().set_background(Material::UltraThin);
    background.set(WindowBackground::Material(Material::Thin));
    background.set(WindowBackground::Color(Color::transparent()));
    let icon = WindowIcon::new(1, 1, vec![255_u8, 0, 0, 255]).expect("a one-pixel RGBA icon");
    let themed_icon = Binding::<Option<WindowIcon>>::default();
    let _ = Window::new("W", || text("c")).icon(icon.clone());
    let window = Window::new("W", || text("c")).icon(themed_icon.clone());
    window.handle().set_icon(icon);
    window.handle().set_icon(None);

    let attention = Binding::<Option<UserAttention>>::default();
    let window = Window::new("W", || {
        button("Max").action(|window: WindowHandle| window.maximize())
    })
    .title("Renamed")
    .default_size(Size::new(1024.0, 768.0))
    .closable(false)
    .attention(&attention)
    .icon(None::<WindowIcon>)
    .placement(MonitorSelector::Pointer, |monitor: &Monitor| {
        Rect::new(
            monitor.visible_frame().origin(),
            Size::new(monitor.visible_frame().width(), 320.0),
        )
    })
    .activation(Activation::OnClick)
    .app_id("cool.lexo.terminal")
    .instance_name("dropdown")
    .present_mode(DisplaySynchronized)
    .color_space(Preferred(WideGamut));
    let _ = (Unsynchronized, Required(Standard), HighDynamicRange);
    attention.set(Some(UserAttention::Critical));
    window.handle().focus();
    let _ = (
        MonitorSelector::Primary,
        MonitorSelector::Focused,
        Activation::OnShow,
        Activation::Never,
    );

    let _ = WindowStyle::FullSizeContentView;
    let _ = WindowState::Normal;
    let _ = WindowState::Closed;
    let _ = WindowState::Minimized;
    let _ = WindowState::Maximized;
    let _ = WindowState::Fullscreen;
}

// ---------------------------------------------------------------------------
// navigation.md § "## Windows" — rust block 13/16
// ---------------------------------------------------------------------------
pub fn navigation_block_13() -> impl View {
    use waterui::window::WindowState;

    let window_state = Binding::<WindowState>::default();

    button("Open Window")
        .action(|State(s): State<Binding<WindowState>>| s.set(WindowState::Normal))
        .state(&window_state)
}

// ---------------------------------------------------------------------------
// navigation.md § "## Windows" — rust block 14/16
// ---------------------------------------------------------------------------
pub fn navigation_block_14(env: Environment) -> App<impl Windows> {
    fn editor_content() -> impl View {
        text("editor")
    }

    use waterui::app::App;
    use waterui::window::CloseReply;
    use waterui::window::{Window, WindowState};

    #[state]
    #[derive(Clone)]
    struct Editor {
        unsaved: Binding<bool>,
        // While set, the editor shows a "Discard changes?" prompt whose Discard button
        // writes `WindowState::Closed` — a close that does not ask again.
        confirm_discard: Binding<bool>,
    }

    let editor = Editor {
        unsaved: Binding::bool(true),
        confirm_discard: Binding::bool(false),
    };
    let window_state = binding(WindowState::Normal);

    App::new(env).state(&editor).window(
        Window::new("Editor", editor_content)
            .state(&window_state)
            .on_close_request(|editor: Editor| async move {
                let ask = editor.unsaved.snapshot();
                editor.confirm_discard.set(ask);
                if ask {
                    CloseReply::Cancel
                } else {
                    CloseReply::Close
                }
            }),
    )
}

// ---------------------------------------------------------------------------
// navigation.md § "## Windows that open and close" — rust block 15/16
// ---------------------------------------------------------------------------
pub fn navigation_block_15(env: Environment) -> App<impl Windows> {
    fn inspector_content() -> impl View {
        text("inspector")
    }

    use waterui::app::{App, Windows};
    use waterui::window::{Window, WindowState, WindowStyle};

    fn app(env: Environment) -> App<impl Windows> {
        let inspector_state = Binding::<WindowState>::default(); // starts Closed
        let main_state = inspector_state.clone();
        App::new(env)
            .window(Window::new("Main", move || {
                button("Inspector")
                    .action(|State(s): State<Binding<WindowState>>| s.set(WindowState::Normal))
                    .state(&main_state)
            }))
            .window(
                Window::new("Inspector", inspector_content)
                    .state(&inspector_state)
                    .style(WindowStyle::Titled)
                    .resizable(true),
            )
    }

    app(env)
}

// ---------------------------------------------------------------------------
// navigation.md § "## Resident apps and windows on demand" — rust block 16/17
// ---------------------------------------------------------------------------
pub fn navigation_block_16(env: Environment) -> App<impl Windows, impl AppMenuBar> {
    fn scratch_content() -> impl View {
        text("scratch")
    }

    use waterui::app::{App, AppMenuBar, LastWindowPolicy, QuitReply, Windows};
    use waterui::window::{Window, WindowManager};

    fn app(env: Environment) -> App<impl Windows, impl AppMenuBar> {
        let (windows, channel) = WindowManager::new();
        App::new(env)
            .window(channel)
            .on_last_window_closed(LastWindowPolicy::StayResident)
            .on_quit_request(|| async { QuitReply::Quit })
            .on_terminate(|| async {})
            .menu_bar(Menu::new(
                "App",
                "New Window".action(move || {
                    Window::new("Scratch", scratch_content).show(&windows);
                }),
            ))
    }

    app(env)
}

// ---------------------------------------------------------------------------
// navigation.md § "## Resident apps and windows on demand" — quit confirmation
// ---------------------------------------------------------------------------
pub fn navigation_block_quit_confirm(env: Environment) -> App<impl Windows> {
    fn editor_content() -> impl View {
        text("editor")
    }

    use waterui::app::{App, Quit, QuitReply, Windows};
    use waterui::dialog::{Dialog, DialogAction};

    fn app(env: Environment) -> App<impl Windows> {
        #[state]
        #[derive(Clone)]
        struct Editor {
            unsaved: Binding<bool>,
            confirm_quit: Binding<bool>,
        }

        let editor = Editor {
            unsaved: Binding::bool(true),
            confirm_quit: Binding::bool(false),
        };
        let dialog_presented = editor.confirm_quit.clone();

        App::new(env)
            .state(&editor)
            .on_quit_request(|editor: Editor| async move {
                let ask = editor.unsaved.snapshot();
                editor.confirm_quit.set(ask);
                if ask {
                    QuitReply::Cancel
                } else {
                    QuitReply::Quit
                }
            })
            .window(Window::new("Editor", move || {
                editor_content().dialog(
                    Dialog::new(&dialog_presented, "Unsaved changes")
                        .action(DialogAction::cancel("Cancel", || {}))
                        .action(DialogAction::destructive("Quit Anyway", |q: Quit| {
                            q.terminate();
                        })),
                )
            }))
    }

    app(env)
}

// ---------------------------------------------------------------------------
// navigation.md § "## Resident apps and windows on demand" — rust block 17/17
// ---------------------------------------------------------------------------
pub fn navigation_block_17(env: Environment) -> App<impl Windows> {
    use waterui::app::{App, AppPhase, Windows};
    use waterui::env::use_env;
    use waterui::prelude::*;

    #[waterui::state]
    #[derive(Clone)]
    struct Store;

    impl Store {
        async fn save(&self) {}
    }

    fn app(env: Environment) -> App<impl Windows> {
        let store = Store;
        App::new(env)
            .state(&store)
            .on_phase_change(|phase: AppPhase, store: Store| async move {
                if phase == AppPhase::Background {
                    store.save().await;
                }
            })
            .window(Window::new("Editor", || {
                use_env(|State(phase): State<Computed<AppPhase>>| text!("{phase:?}"))
            }))
    }

    app(env)
}
