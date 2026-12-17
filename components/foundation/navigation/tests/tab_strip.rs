//! Semantic and offscreen Hydrolysis tests for the standalone [`TabStrip`]
//! control (water-rs/waterui#1358).

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use nami::collection::BindingList;
use nami::id::SelfId;
use nami::{Signal as _, SignalExt as _};
use waterui::Binding;
use waterui::component::button;
use waterui::layout::stack::vstack;
use waterui::text::Text;
use waterui::views::ForEach;
use waterui_navigation::{TabMove, TabStrip, TabStripItem};
use waterui_testing::{Role, TestStyle, UiBuilder};

#[derive(Clone, Debug, PartialEq, Eq)]
struct DocTab {
    id: u32,
    title: &'static str,
    pinned: bool,
}

impl waterui::Identifiable for DocTab {
    type Id = u32;

    fn id(&self) -> Self::Id {
        self.id
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn semantic_tab_strip_selection_close_pinned_and_actions() {
    let active = Binding::container(1u32);
    let docs = BindingList::from(vec![
        DocTab {
            id: 1,
            title: "main.rs",
            pinned: true,
        },
        DocTab {
            id: 2,
            title: "lib.rs",
            pinned: false,
        },
        DocTab {
            id: 3,
            title: "README.md",
            pinned: false,
        },
    ]);
    let next_id = Rc::new(RefCell::new(4u32));
    let pinned_flag = Binding::container(true);
    let menu_clicks = Rc::new(RefCell::new(0usize));

    let active_for_view = active.clone();
    let docs_for_view = docs;
    let pinned_for_view = pinned_flag.clone();
    let menu_clicks_for_view = Rc::clone(&menu_clicks);
    let next_id_for_view = next_id;

    let mut app = UiBuilder::new().mount(move || {
        let docs_close = docs_for_view.clone();
        let active_close = active_for_view.clone();
        let docs_add = docs_for_view.clone();
        let active_add = active_for_view.clone();
        let next_id = Rc::clone(&next_id_for_view);
        let menu_clicks = Rc::clone(&menu_clicks_for_view);
        let pinned = pinned_for_view.clone();

        vstack((
            TabStrip::new(
                &active_for_view,
                ForEach::new(docs_for_view.clone(), move |doc: DocTab| {
                    let item = TabStripItem::new(doc.title);
                    if doc.pinned {
                        item.closable(pinned.clone().map(|is_pinned| !is_pinned))
                    } else {
                        item
                    }
                }),
            )
            .leading(button("Menu").action(move || {
                *menu_clicks.borrow_mut() += 1;
            }))
            .trailing(button("+").action(move || {
                let mut guard = next_id.borrow_mut();
                let id = *guard;
                *guard += 1;
                docs_add.clone().push(DocTab {
                    id,
                    title: "new.rs",
                    pinned: false,
                });
                active_add.set(id);
            }))
            .on_close(move |id| {
                let mut snap: Vec<DocTab> = docs_close.iter().collect();
                if let Some(pos) = snap.iter().position(|d| d.id == id) {
                    let _ = docs_close.clone().remove(pos);
                    snap.remove(pos);
                    if active_close.snapshot() == id
                        && let Some(fallback) = snap.get(pos.min(snap.len().saturating_sub(1)))
                    {
                        active_close.set(fallback.id);
                    }
                }
            }),
            // Content switching stays completely owned by the application.
            Text::new("Workspace Body"),
        ))
    });

    assert!(app.query().role(Role::TAB_LIST).exists());
    assert!(app.query().role(Role::TAB).label("main.rs").exists());
    assert!(app.query().role(Role::TAB).label("lib.rs").exists());
    assert!(app.query().role(Role::TAB).label("README.md").exists());

    // Pinned tab has no close button; unpinned tabs do.
    assert!(
        !app.query()
            .role(Role::BUTTON)
            .label("Close main.rs")
            .exists()
    );
    assert!(
        app.query()
            .role(Role::BUTTON)
            .label("Close lib.rs")
            .exists()
    );
    assert!(
        app.query()
            .role(Role::BUTTON)
            .label("Close README.md")
            .exists()
    );

    // Selecting a tab updates the caller-owned selection binding.
    app.query().role(Role::TAB).label("lib.rs").tap();
    assert_eq!(active.snapshot(), 2);

    // Leading action button works.
    app.query().role(Role::BUTTON).label("Menu").tap();
    assert_eq!(*menu_clicks.borrow(), 1);

    // Trailing "+" button appends a tab and selects it reactively.
    app.query().role(Role::BUTTON).label("+").tap();
    assert_eq!(active.snapshot(), 4);
    assert!(app.query().role(Role::TAB).label("new.rs").exists());

    // Closing a tab invokes `on_close` and updates the strip reactively.
    app.query().role(Role::BUTTON).label("Close lib.rs").tap();
    assert!(!app.query().role(Role::TAB).label("lib.rs").exists());

    // Unpinning `main.rs` reactively exposes its close button.
    pinned_flag.set(false);
    app.pump_for(Duration::from_millis(16));
    assert!(
        app.query()
            .role(Role::BUTTON)
            .label("Close main.rs")
            .exists()
    );
}

#[test]
fn offscreen_tab_strip_height_is_compact_and_supports_drag_reorder() {
    let active = Binding::container(0u32);
    let ids = BindingList::from(vec![
        SelfId::new(0u32),
        SelfId::new(1u32),
        SelfId::new(2u32),
    ]);
    let recorded_moves: Rc<RefCell<Vec<TabMove<u32>>>> = Rc::new(RefCell::new(Vec::new()));

    let active_view = active;
    let ids_view = ids.clone();
    let moves_view = Rc::clone(&recorded_moves);

    let mut app = UiBuilder::new()
        .viewport(480, 240)
        .theme(TestStyle::new())
        .mount_offscreen(move || {
            let ids_move = ids_view.clone();
            let moves = Rc::clone(&moves_view);
            vstack((
                TabStrip::new(
                    &active_view,
                    ForEach::new(ids_view.clone(), |id: SelfId<u32>| {
                        let title = match *id {
                            0 => "First Tab",
                            1 => "Second Tab",
                            _ => "Third Tab",
                        };
                        TabStripItem::new(title)
                    }),
                )
                .trailing(button("+").action(|| {}))
                .on_move(move |movement| {
                    moves.borrow_mut().push(movement);
                    let mut list = ids_move.clone();
                    let item = list.remove(movement.from());
                    list.insert(movement.to(), item);
                }),
                Text::new("Editor"),
            ))
        });

    // Standalone TabStrip must NOT consume the full 240pt viewport height.
    let strip_bounds = app.query().role(Role::TAB_LIST).single().bounds();
    assert!(
        strip_bounds.height() < 80.0,
        "standalone TabStrip should stay compact vertically, got height {}",
        strip_bounds.height()
    );

    // Drag the first tab past the third tab to reorder it to the end.
    let first_center = app
        .query()
        .role(Role::TAB)
        .label("First Tab")
        .single()
        .center();
    let third_bounds = app
        .query()
        .role(Role::TAB)
        .label("Third Tab")
        .single()
        .bounds();

    let dx = (third_bounds.x() + third_bounds.width() - first_center.0) + 12.0;
    app.query()
        .role(Role::TAB)
        .label("First Tab")
        .drag_by(dx, 0.0);

    let recorded = recorded_moves.borrow();
    assert_eq!(recorded.len(), 1, "expected one TabMove callback");
    assert_eq!(recorded[0], TabMove::new(0, 2, 0, 2));
    let order: Vec<u32> = ids.iter().map(|s| *s).collect();
    assert_eq!(order, vec![1, 2, 0]);
}

#[test]
fn offscreen_tab_strip_overflow_keeps_trailing_action_pinned_and_scrolls() {
    let active = Binding::container(0u32);
    let ids = BindingList::from((0u32..10).map(SelfId::new).collect::<Vec<_>>());

    let active_view = active;
    let ids_view = ids;

    let mut app = UiBuilder::new()
        .viewport(320, 120)
        .theme(TestStyle::new())
        .mount_offscreen(move || {
            TabStrip::new(
                &active_view,
                ForEach::new(ids_view.clone(), |id: SelfId<u32>| {
                    TabStripItem::new(format!("Document {}", *id))
                }),
            )
            .leading(button("L").action(|| {}))
            .trailing(button("+").action(|| {}))
        });

    let leading_bounds = app.query().role(Role::BUTTON).label("L").single().bounds();
    let trailing_bounds = app.query().role(Role::BUTTON).label("+").single().bounds();
    let track_bounds = app.query().role(Role::TAB_LIST).single().bounds();
    let track_center = app.query().role(Role::TAB_LIST).single().center();

    // Leading and trailing actions stay pinned outside the scrollable tab track.
    assert!(leading_bounds.x() + leading_bounds.width() <= track_bounds.x() + 1.0);
    assert!(trailing_bounds.x() >= track_bounds.x() + track_bounds.width() - 1.0);
    assert!(trailing_bounds.x() + trailing_bounds.width() <= 320.0);

    // Scrolling the track shifts tab 0's position left while trailing stays pinned.
    let doc0_before = app
        .query()
        .role(Role::TAB)
        .label("Document 0")
        .single()
        .bounds();
    app.scroll_at(track_center.0, track_center.1, -120.0, 0.0, false);
    let trailing_after = app.query().role(Role::BUTTON).label("+").single().bounds();
    assert!((trailing_after.x() - trailing_bounds.x()).abs() < 0.5);

    let doc0_after = app
        .query()
        .role(Role::TAB)
        .label("Document 0")
        .single()
        .bounds();
    assert!(
        doc0_after.x() < doc0_before.x(),
        "scrolling overflow strip should move Document 0 left: before={} after={}",
        doc0_before.x(),
        doc0_after.x()
    );
}
