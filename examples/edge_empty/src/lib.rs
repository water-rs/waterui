//! Edge Empty Example - empty containers across stack, scroll, list, and overlays.
//!
//! Exercises empty `vstack`, `hstack`, `zstack`, `scroll`, `VStack::for_each`,
//! `HStack::for_each`, `List::for_each`, and empty `.overlay(())` / `.background(())`
//! so layout, accessibility, and rendering never crash or corrupt sibling geometry.

use waterui::app::{App, Windows};
use waterui::layout::stack::{HStack, VStack};
use waterui::prelude::*;
use waterui::preview;

#[derive(Clone, Copy, Identifiable)]
struct EmptyItem {
    #[id]
    id: u64,
}

/// Empty `vstack` and `hstack` placed between visible siblings.
fn empty_stacks() -> impl View {
    vstack((
        text("Empty stacks").subheadline().muted(),
        hstack((text("[before]"), vstack(()), text("[after]"))).spacing(8.0),
        vstack((text("above"), hstack(()), text("below")))
            .leading()
            .spacing(6.0),
    ))
    .leading()
    .spacing(8.0)
}

/// Explicitly sized empty `zstack` and `scroll` frames.
fn empty_framed_containers() -> impl View {
    vstack((
        text("Empty ZStack & ScrollView").subheadline().muted(),
        hstack((
            zstack(())
                .size(80.0, 28.0)
                .background(Color::srgb_hex("#E2E8F0")),
            scroll(())
                .size(140.0, 28.0)
                .background(Color::srgb_hex("#F1F5F9")),
            text("framed").caption().muted(),
        ))
        .spacing(10.0),
    ))
    .leading()
    .spacing(8.0)
}

/// Empty `ForEach` collections in eager `VStack` and `HStack` containers.
fn empty_for_each() -> impl View {
    let empty_v: Vec<EmptyItem> = Vec::new();
    let empty_h: Vec<EmptyItem> = Vec::new();
    vstack((
        text("Empty ForEach stacks").subheadline().muted(),
        VStack::for_each(empty_v, |item| {
            let id = item.id;
            text(text!("{id}"))
        }),
        HStack::for_each(empty_h, |item| {
            let id = item.id;
            text(text!("{id}"))
        }),
        text("siblings remain intact").caption().muted(),
    ))
    .leading()
    .spacing(6.0)
}

/// Empty overlay and background modifiers around a real view.
fn empty_modifiers() -> impl View {
    vstack((
        text("Empty overlay & background").subheadline().muted(),
        text("annotated")
            .padding_with(EdgeInsets::all(8.0))
            .background(Color::srgb_hex("#DBEAFE"))
            .overlay(())
            .background(()),
    ))
    .leading()
    .spacing(8.0)
}

/// Empty lazy `List` inside a fixed-height container.
fn empty_lazy_list() -> impl View {
    let empty_rows = BindingList::from(Vec::<EmptyItem>::new());
    vstack((
        text("Empty lazy List").subheadline().muted(),
        List::for_each(empty_rows, |item| {
            let id = item.id;
            text(text!("{id}"))
        })
        .height(96.0)
        .background(Color::srgb_hex("#F8FAFC")),
    ))
    .leading()
    .spacing(8.0)
}

/// The edge-empty demo: empty containers, lists, overlays, and stacks.
#[preview]
pub fn demo() -> impl View {
    scroll(
        vstack((
            text("Edge Empty").title(),
            text("Empty containers, lists, overlays, and stacks")
                .subheadline()
                .muted(),
            Divider,
            empty_stacks(),
            Divider,
            empty_framed_containers(),
            Divider,
            empty_for_each(),
            Divider,
            empty_modifiers(),
            Divider,
            empty_lazy_list(),
            spacer().min_height(16.0),
        ))
        .leading()
        .padding_with(EdgeInsets::all(16.0)),
    )
}

/// Builds the edge-empty example app.
pub fn app(env: Environment) -> App<impl Windows> {
    App::new(env).window(Window::new("", demo))
}
