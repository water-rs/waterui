use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use waterui::component::list::List;
use waterui::prelude::*;

use crate::{Role, ui};

#[derive(Clone, Debug, PartialEq, Eq, Identifiable, Project)]
struct Todo {
    #[id]
    id: u64,
    title: Str,
    done: bool,
}

#[test]
fn list_for_each_bindings_mutates_element_in_place_without_row_rebuilds() {
    let mut todos = BindingList::from(vec![
        Todo {
            id: 1,
            title: Str::from("Buy milk"),
            done: false,
        },
        Todo {
            id: 2,
            title: Str::from("Ship 0.6.0"),
            done: false,
        },
        Todo {
            id: 3,
            title: Str::from("Write tests"),
            done: true,
        },
    ]);
    let row_builds = Rc::new(Cell::new(0usize));

    let mut app = ui().mount({
        let todos = todos.clone();
        let row_builds = Rc::clone(&row_builds);
        move || {
            let count = todos.len_signal();
            vstack((
                text!("{count} todos"),
                List::for_each(todos.bindings(), {
                    let row_builds = Rc::clone(&row_builds);
                    move |todo: Binding<Todo>| {
                        row_builds.set(row_builds.get() + 1);
                        let t = todo.project();
                        let title = t.title;
                        let done = t.done;
                        toggle(text!("{title}"), &done)
                    }
                }),
            ))
        }
    });

    app.query().label("3 todos").assert_exists();
    app.query()
        .role(Role::SWITCH)
        .label("Ship 0.6.0")
        .assert_exists();
    let initial_builds = row_builds.get();
    assert_eq!(initial_builds, 3);

    // Toggling a row updates its projected `done` field in `BindingList` without
    // rebuilding any row view.
    app.query().role(Role::SWITCH).label("Ship 0.6.0").tap();
    assert!(todos.get(1).expect("row 1 exists").done);
    assert_eq!(
        row_builds.get(),
        initial_builds,
        "toggling a projected field must not rebuild List::for_each rows"
    );

    // Mutating `title` through the per-element binding updates the label in place
    // with zero row rebuilds.
    let second = todos.bindings().get(1).expect("binding 1 exists");
    second.project().title.set(Str::from("Ship 0.6.0 today"));
    assert!(
        app.query()
            .role(Role::SWITCH)
            .label("Ship 0.6.0 today")
            .wait_for_existence(Duration::from_secs(2))
    );
    assert_eq!(
        row_builds.get(),
        initial_builds,
        "mutating a projected title must not rebuild List::for_each rows"
    );

    // Structural edits (`move_item`, `position` + `remove`) still update the list
    // and its `len_signal()`.
    todos.move_item(0, 2);
    assert_eq!(todos.id(2), Some(1));
    assert_eq!(todos.position(&2), Some(0));

    let index = todos.position(&3).expect("id 3 present");
    let _ = todos.remove(index);
    assert!(
        app.query()
            .label("2 todos")
            .wait_for_existence(Duration::from_secs(2))
    );
}
