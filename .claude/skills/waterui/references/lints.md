# WaterUI lints

Clippy checks Rust. The WaterUI lints also check how a value reaches a view, a handler or a test. For example, `fade.snapshot()` is a perfectly valid number but freezes the opacity at the first read. Pass the signal instead.

## Setup

Install the Dylint tools and the nightly required by [this lint revision](https://github.com/water-rs/lints/blob/cf9c841a50169a984ec127e0cf8cf23c1b4d4469/rust-toolchain.toml). The nightly runs the lint library; it need not replace your project's default toolchain.

```sh
cargo install --locked cargo-dylint dylint-link
rustup toolchain install nightly-2026-10-30 --component rustc-dev --component llvm-tools-preview
```

In the workspace root `Cargo.toml`, add this entry to the library list. If the table already exists, keep its other entries.

```toml
[workspace.metadata.dylint]
libraries = [{ git = "https://github.com/water-rs/lints", rev = "cf9c841a50169a984ec127e0cf8cf23c1b4d4469" }]
```

Run from the workspace root. `--all` loads all configured libraries; it does not turn on opt-in groups. `--fail-on-no-libraries` catches an empty configuration.

```sh
cargo dylint --all --fail-on-no-libraries -- --all-targets
```

On a clean tree, use `cargo dylint --all --fail-on-no-libraries --fix -- --all-targets` to apply machine-applicable suggestions. Review the diff and rerun the check. To include the opt-in diagnostics, prefix the check with `DYLINT_RUSTFLAGS='-W waterui_pedantic -W waterui_a11y'` in a POSIX shell. When changing the library revision, check its `rust-toolchain.toml` too.

## Correctness (`waterui_correctness`, deny)

Compiled examples: [Waiting](testing.md#waiting), [Tasks](reactivity.md#async-tasks-and-lifecycle), [State](reactivity.md#creating-state).

- `discarded_wait_result`: A timeout cannot fail a test if the result is dropped. Use `assert!(query.wait_for_existence(timeout))`.
- `signal_get_in_view`: Passing a snapshot instead of a signal freezes a reactive property. Use `view.opacity(fade.clone())`.
- `spawn_local_in_app`: The local executor is not installed while `app` builds. Start work on mount with `view.task(|| async { warm_cache().await })`.
- `task_handle_dropped`: Dropping the handle cancels the task. Keep it, or call `handle.detach()` for independent work.
- `thread_sleep_in_test`: Sleeping does not advance animation time. Use `app.pump_for(duration)` on an offscreen app or assert a query condition.
- `thread_sleep_in_ui`: A blocking sleep stalls the UI. Use `sleep(duration).await` from `waterui::task` in an async handler.

## Suspicious (`waterui_suspicious`, warn)

Compiled examples: [State](reactivity.md#creating-state), [Lists](components.md#lists-and-collections), [Localization](i18n.md), [Controls](components.md), [Handlers](interaction.md).

- `blocking_in_ui_context`: Blocking I/O or locks stall the executor. Await an async operation such as `fetch().await` rather than blocking a handler.
- `clone_refcell_field`: A bare cell is copied even when sibling state is shared. Use `Rc<RefCell<T>>` for shared, non-visual data.
- `collection_item_snapshot`: An ordinary field read cannot notify a retained row. Pass the row's signal, as in `text!("{title}", title = t.title)`.
- `format_in_text`: Formatting first loses the translation key. Use `text!("Hello, {name}")`.
- `list_in_scroll`: The outer scroll view offers unbounded space. Let `List::for_each(records, row_view)` scroll itself.
- `non_reactive_ui_state`: Mutating a cell does not notify the UI. Use `Binding::bool(false)` for a flag a view observes.
- `on_tap_on_control`: A second tap gesture competes with control activation. Use `button("Save").action(save)`.
- `opacity_as_visibility`: Transparent controls can still receive input. Use `view.visible(shown)` when hiding a control.
- `plural_bypass`: Formatting the count skips plural rules. Use `text!("I have {#count} passport stamp", count = stamp_count)` with catalog forms.
- `positional_state_ambiguity`: Two equal-typed extractors bind by position. Group the fields in one `#[state]` type and inject `.state(&editor)`.
- `s_macro_in_text`: `s!` produces a verbatim string. Use `text!("Count: {count}")` for UI copy.
- `spacer_in_zstack`: A spacer has no stack axis to expand along. Position the overlay with `.alignment(TopLeading)`.
- `state_created_in_rebuilt_scope`: State constructed inside a branch resets each time. Create it outside and borrow it in `when(loaded, move || summary(&items))`.
- `unwrap_in_signal_map`: An absent value can panic on a later update. Derive a fallback with `opt.unwrap_or(0)`.
- `verbatim_text_literal`: An owned string skips lookup. Pass the literal directly: `text("Welcome Desk")`.
- `watch_for_reactive_value`: Rebuilding a subtree just to set a property loses local state. Use `view.opacity(fade.clone())`.
- `watch_ignores_value`: Rebuilding without reading the input repeats the same work. Use `view.on_change(&query, handler)` for a side effect.
- `watch_over_collection`: Rebuilding every row discards collection edits. Use `VStack::for_each(rows, row_view)`.

## Style (`waterui_style`, warn)

Compiled examples: [State](reactivity.md#creating-state), [Styling](styling.md), [Lists](components.md#lists-and-collections), [Controls](components.md), [Handlers](interaction.md), [Localization](i18n.md).

- `binding_parameter_by_value`: A helper that borrows a handle should take `&Binding<T>`.
- `computed_parameter`: Accept constants and signals with `impl IntoSignal<T>` instead of requiring a `Computed<T>`.
- `default_binding_constructor`: Avoid constructing an empty value just to bind it. Use `Binding::<Vec<Row>>::default()`.
- `handler_captures_binding`: Inject `.state(&open)` and take `State(open): State<Binding<bool>>` rather than capturing a clone.
- `if_else_view`: Instead of branching on a snapshot, use `when(logged_in, dashboard).otherwise(login)`.
- `literal_color_components`: Give a literal color a readable spelling: `Srgb::from_hex("#3B82F6")`.
- `manual_binding_mutation`: Use the named edit instead of a one-operation closure: `items.append(x)`.
- `manual_color_erasure`: When the modifier accepts a color space value, pass it directly: `.foreground(Srgb::from_hex("#007AFF"))`.
- `manual_computed`: For a stored read-only signal, use `source.computed()` instead of a conversion constructor.
- `manual_edge_insets`: Let the padding modifier convert its input: `.padding_with(12.0)`.
- `manual_identifiable`: Instead of returning a field by hand, derive `Identifiable` and mark the field `#[id]`.
- `manual_list_mutation`: Send a collection edit rather than replacing a snapshot: `rows.move_item(0, 1)`.
- `manual_muted_foreground`: Use `.muted()` for the muted foreground token.
- `manual_signal_combinator`: Use the named operation instead of mapping a boolean by hand: `enabled.not()`.
- `manual_signal_zip_op`: For a binary operation, use `loaded.and(&authorized)` instead of zipping and mapping.
- `manual_string_signal`: For non-UI strings, use `s!("{count} {unit}")` from `waterui::reactive::s` instead of mapping through `format!`.
- `manual_text_map`: Format signals directly in text positions: `text!("{status}")`.
- `needless_anyview`: Keep a concrete result behind `-> impl View` where no erasure is required.
- `needless_computed`: Skip erasure when the consumer accepts the derived signal directly: `.visible(path.is_empty_signal().not())`.
- `needless_list_snapshot`: Read `rows.len()` instead of copying all the rows to count them.
- `needless_signal_cast`: An `IntoSignalF32` parameter accepts compatible numeric signals directly: `.opacity(fade)`.
- `needless_signal_clone`: Borrowing combinators do not need a cloned receiver: `count.is_zero()`.
- `needless_state_wrapper`: Take an existing extractor directly, for example `navigator: Navigator<MailRoute>`.
- `qualified_alignment`: Prefer the container's alignment method, such as `stack.leading()`.
- `qualified_waterui_path`: Import the symbol and use its short name: `use waterui::log::info;` then `info!("saved")`.
- `redundant_anyview`: An `AnyView` is already erased. Return `view` unchanged.
- `set_with_own_get`: Avoid reading back the same binding in its setter. Use `count.add_assign(1)`.
- `typed_binding_constructor`: Name the primitive once: `Binding::i32(0)`.

## Pedantic (`waterui_pedantic`, opt-in)

Compiled examples: [Localization](i18n.md), [Lists](components.md#lists-and-collections), [Styling](styling.md), [State](reactivity.md#creating-state).

- `fixed_children_in_vec`: Use a tuple for a fixed set of children: `vstack((a, b))`.
- `hardcoded_theme_value`: Let the theme choose the appearance: `text("Title").headline()`.
- `localized_concat`: Keep the whole phrase translatable: `text!("Hello, {name}")`.
- `long_text_key`: Use a short catalog key for long copy: `text!("$about_blurb")`.
- `missing_translation`: Add the key to each locale's catalog, for example `"Welcome Desk" = "Willkommensschalter"` in `i18n/de.toml`.
- `on_change_derives_binding`: Avoid synchronizing a second binding. Derive the value, for example `price.clone() * quantity.clone()`.
- `orphan_translation`: Remove unused catalog keys or reference the intended key with `text!("$about_blurb")`.
- `push_loop_seed`: Seed the whole collection at once with `BindingList::from(records)`.
- `state_created_in_row_builder`: Row-local bindings can reset on reuse. Keep editable state in the model with `todos.bindings()`.

## Accessibility (`waterui_a11y`, opt-in)

Compiled examples: [Controls](components.md), [Handlers](interaction.md).

- `empty_label_literal`: Keep a real label even when only an icon is shown: `button("Delete")`.
- `image_without_label`: Give an informative image `.a11y_label("Profile photo")` or mark decoration `.a11y_hidden(true)`.
- `tappable_without_role`: A bare tap does not describe a control. Prefer `button("Save").action(save)` or supply both role and label.
