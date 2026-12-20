# Reactivity

## Contents

- Signal vocabulary
- Creating state
- Transforming signals
- Combining signals
- Reactive strings with `s!`
- Constants as signals
- Projecting struct fields
- Feeding signals to views
- Reading state in handlers
- Animation
- Reactive collections
- Conditionals
- `Dynamic` and `watch` — the escape hatch
- Async, tasks, and lifecycle

## Signal vocabulary

Three types cover everything:

- **`Binding<T>`** — mutable state you own. Read with `.snapshot()`, write with `.set()` /
  `.get_mut()`.
- **`Computed<T>`** — a derived, read-only value. Produced by `.computed()` on any signal.
- **`impl Signal<Output = T>`** — the trait both implement, plus every transform.
  Transforms return anonymous types (`Map<..>`, `Zip<..>`); you rarely name them.

APIs take the loosest thing that works, in three flavors:

| Parameter type | Accepts |
|---|---|
| `impl IntoSignal<T>` | a plain `T`, a `Binding<T>`, a `Computed<T>`, any signal of `T` |
| `impl IntoSignalF32` | any primitive number (`f32`, `f64`, integers) and signals of one |
| `&Binding<T>` | a binding specifically — the API writes back to it |

That third one is the tell for two-way controls: `toggle`, `slider`, `stepper`, `field`,
and `Picker` all take `&Binding<..>` because they mutate it.

## Creating state

```rust
use waterui::reactive::binding;

let count = Binding::i32(0);                    // typed constructors, primitives:
let ratio = Binding::f64(1.5);                  // bool f32 f64 i32 i64 isize u32 u64 usize
let flag  = Binding::bool(false);
let name  = Binding::container(Str::from("Ada"));  // any Clone type
let items = Binding::<Vec<Row>>::default();
let status = Binding::container("Waiting…");    // Binding<&'static str> — fine for status text

let sel: Binding<Option<Media>> = Binding::default();      // empty optional selection
let pane: Binding<Pane> = binding(Pane::Inbox);            // general form
let ws = Binding::<WindowState>::default();   // …or pin T with a turbofish
```

`Binding::new` does not exist. `binding(v)` is declared as `binding<T>(value: impl
Into<T>)`, so `T` cannot be inferred from the argument alone — it works when something
downstream pins the type: a `let` annotation, a turbofish, a struct field, a control such
as `toggle(.., &b)`, or a helper parameter typed `&Binding<i32>`. The typed
constructors `Binding::i32(0)` / `Binding::bool(false)` are the idiomatic spelling. A `#[form]` struct has the cleanest
form of all: `Settings::binding()` (from `FormBuilder`), which needs no annotation.

Writing:

```rust
count.set(5);
{
    let mut value = count.get_mut();    // guard: writes back on drop
    *value = (*value).clamp(0, 10);
}
items.with_mut(|values| values.sort_unstable());   // in-place mutation of a container
items.append(x);                // extend a container (`T: Extend<_>`: Vec, String, …)
count.add_assign(1);            // also sub_assign, mul_assign, div_assign, …
flag.toggle();                  // bool convenience
```

## Transforming signals

These are methods on any signal (from `SignalExt`, which the prelude re-exports). They
take `&self` and clone the source handle themselves — `count.not()` and
`hovered.select(..)` read naturally with no `.clone()` first. Clone only when a finished
signal is *moved* into two places (e.g. passed to `.scale_xy(x, y)` twice).

```rust
// core
.map(|v| v * 2)          .computed()        .cached()      .distinct()
.map_into::<U>()         .inspect(..)       .with(metadata)

// bool
.not()   .and(&other)   .or(&other)   .select(if_true, if_false)   .then_some(v)

// comparison -> Signal<bool>
.equal_to(5)   .gt(0)   .lt(9)   .ge(1)   .le(8)   .condition(|v| v.is_ascii())

// numeric
.negate()   .abs()   .sign()   .is_positive()   .is_negative()   .is_zero()

// Option<T>
.is_some()   .is_none()   .unwrap_or(d)   .unwrap_or_default()
.map_some(|v| ..)   .and_then_some(|v| ..)   .flatten()   .some_equal_to(v)

// Result<T, E>
.is_ok()   .is_err()   .ok()   .err()   .map_ok(..)   .map_err(..)

// strings — note the str_ prefix; plain .is_empty()/.contains() are NOT signal methods
.str_is_empty()   .str_len()   .str_contains("query")

// time
.debounce(Duration::from_millis(300))   .throttle(Duration::from_millis(16))
```

`.select(a, b)` needs both arms to be one concrete type — convert theme tokens or `Srgb`
values to `Color` first (`let on: Color = Accent.into();`).

`Binding<T>` additionally has binding-specific helpers that produce *writable* results:
`.range(0..=10)`, `.clamp(..)`, `.filter(..)`, `.bidirectional_select(a, b)`,
`.unwrap_or(d)`, `.reverse()`. The general two-way transform is an **associated
function**, not a method — `Binding::mapping(&source, getter, setter)` — and its setter
receives the *source binding* to write back through, not a `&mut` slot.

## Combining signals

```rust
use waterui::reactive::s;

let total = price.clone() * quantity.clone();
let ready = loaded.and(&authorized);
let label = s!("{count} {unit}");
```

`.zip` takes the other signal by reference; chain it for three or more. Chaining
left-associates, so the closure destructures **nested** pairs, not a flat tuple:

```rust
let config = a.zip(&b).zip(&c).zip(&d)
    .map(|(((a, b), c), d)| build_config(a, b, c, d))
    .computed();
```

Call `.computed()` at the end when you need a nameable `Computed<T>` to store in a struct.

## Reactive strings with `s!`

`s!` formats captured signals into a signal of `String` that recomputes when any of them
changes. It is nami's macro, reached as `waterui::reactive::s` (not in the prelude); the
placeholders capture signals by name like `format!`, or take positional and `name = expr`
arguments.

```rust
use waterui::reactive::s;

let count = Binding::i32(3);
let total = Binding::i32(10);
let progress = s!("{count} of {total}");   // Signal<Output = String>
```

Displayed text goes through `text!`, which feeds the translation catalog (i18n.md); `s!`
is for reactive strings that are not catalog content — keys, identifiers, log lines. It is
what replaces a hand-written `.map(|..| format!(..))` over zipped signals.

## Constants as signals

`impl IntoSignal<T>` accepts a plain `T`, and nami pre-declares the primitives,
`String`, `Duration`, `Vec<T>`, `BTreeMap`, and `BTreeSet` as constant signals. Two
pieces close the gaps:

```rust
use waterui::reactive::impl_constant;

impl_constant!(ChartMode);              // your own Clone type as a constant signal
let dates = Computed::constant(decorated_dates());   // a nameable, shareable constant Computed<T>
```

Without `impl_constant!`, passing a custom enum where `impl IntoSignal<T>` is expected
fails to compile; without `Computed::constant`, there is no way to *name* a constant one.

## Projecting struct fields

A `Binding<Struct>` whose type derives `Project` (which `#[form]` does automatically)
gives you a per-field binding through `.project()`. Each projected field is a real
two-way `Binding`, so a control bound to it writes back into the parent struct — and a
change to one field does not invalidate readers of the others.

```rust
#[form]
struct Settings { name: Str, volume: f64, dark: bool }   // text fields bind Str, not String

let settings = Settings::binding();

vstack((
    field("Name", &settings.project().name),
    slider("Volume", &settings.project().volume),
    toggle("Dark mode", &settings.project().dark),
    text!("Volume is {volume}", volume = settings.project().volume),
))
```

Use `#[derive(Project)]` directly when you want projection without form generation.
`waterui::Project`, `waterui::prelude::Project`, and `waterui::reactive::Project` all
refer to the same derive, and each projected field keeps the visibility of its source
field so private fields stay private outside their module or crate.

## Feeding signals to views

The whole point of the framework: hand the signal to the API, do not resolve it.

```rust
view.opacity(fade.clone())
view.visible(has_items.clone())
view.disabled(is_loading.clone())
view.scale(zoom.clone())
Photo::new(url).blur(radius.clone()).saturation(sat.clone())
text!("{status}")
```

`.clone()` on a `Binding` clones a handle, not the value — it is cheap and expected when
a signal is moved into a modifier and used again afterwards.

## Reading state in handlers

Inside an `.action()` handler you are outside the reactive graph, so `.snapshot()` is correct
there. What you must not do is `.snapshot()` while *building* a view.

```rust
button("Reset")
    .action(|State(form): State<Binding<Settings>>| form.set(Settings::default()))
    .state(&form)
```

Handler parameters are extractors. Besides `State<T>`:

- `Environment` — the whole environment.
- `Option<E>` — makes any extractor optional instead of failing.
- A `Clone` type the app owns, once marked `#[state]`, is itself an extractor — write the
  parameter bare (`state: Editor`) and it reads what `.state(&value)` / `App::state(&value)`
  injected.
- Context extractors supplied by components on the same channel, e.g. `Navigator<Route>`,
  `ListDelete<Id>`, `ListMove<Id>`, `SnackbarManager`, `WebViewProxy`.

Repeated parameters of one state type bind positionally: the first `.state()` call feeds
the first parameter of that type. A parameter that cannot be extracted means the handler
does not run and the failure is reported as a contract violation (a panic in a debug
build, a log line in release) — take `Option<E>` when absence is legitimate.

```rust
fn delete_row(ListDelete(id): ListDelete<u64>, mut state: Editor) {
    if let Some(index) = state.rows.position(&id) {
        let _ = state.rows.remove(index);
    }
}
```

A handler takes its extractors as parameters. Code that runs while a *view* is built
reads the same extractors through `waterui::env::use_env` (a tuple takes several). Its
closure runs once, when the view is built, so a value it extracts (a `SnackbarManager`, a
client) can shape the view or be moved into a callback that is not a WaterUI handler and
so cannot take parameters — a self-drawn view's input callback, a closure handed to
another component. A missing value is reported as for a handler, and the view renders
nothing. `ApiClient` below is a `#[state]`-marked type, so `use_env` hands it to the
closure bare — no `State(..)` wrapper.

```rust
use waterui::env::use_env;

use_env(|client: ApiClient| text(client.name()))
```

To accept a caller-supplied action in your *own* reusable view function, take the handler
generically and pass it through:

```rust
use waterui::Handler;

fn drawer_item<F, Args>(title: &'static str, action: F) -> impl View
where
    F: Handler<Args, ()> + 'static,
    Args: 'static,
{
    text(title).padding().on_tap(action)
}
```

## Animation

Animation is metadata attached to a *signal*, not a separate view type. Attach it, then
pass the animated signal wherever the plain one would go.

```rust
use core::time::Duration;

let scale = Binding::f32(1.0);
let animated = scale.with(Animation::snappy());

view.scale(animated)
```

Curves: `Animation::linear(d)`, `ease_in(d)`, `ease_out(d)`, `ease_in_out(d)`,
`smooth()`, `snappy()`, `bouncy()`, `spring_response(response, damping_ratio)`,
`spring(stiffness, damping)` (for physical specification), `bezier(d, x1, y1, x2, y2)`,
and `Animation::default()`
(the system default), modified with `.delay(d)`, `.speed(factor)`, and `.repeat(Repeat::Once | Count { count, autoreverse } | Forever { autoreverse })`. `.with(animation)` is the one attachment spelling to use.
`.animated()` is shorthand for `.with(Animation::default())`; it comes from `AnimationExt`,
which the prelude re-exports and `waterui::animation` also exports — one trait, one
meaning, whichever path you import it by.

A signal with no animation attached leaves the receiver to choose, and a control that
owns its motion may still animate the change. To make changes apply in the next frame,
attach `NoAnimation` (also from `waterui::animation`) the same way:
`opacity.with(NoAnimation)`. It wins over an animation attached anywhere else on the
same signal, so `opacity.animated().with(NoAnimation)` snaps too.

Because the animation rides on the signal, any signal can be animated — including derived
ones — and independently-animated signals compose:

```rust
let hover_scale = hovered.select(1.05_f32, 1.0).with(Animation::snappy());
let drop_bounce = bounce.with(Animation::bouncy());
let combined = hover_scale.clone() * drop_bounce.clone();           // still animated
```

## Reactive collections

`BindingList<T>` (in the prelude; `waterui::reactive::collection::BindingList`) is a reactive
sequence: mutating it emits a membership patch rather than a whole-collection invalidation.

```rust
use waterui::layout::scroll::scroll_horizontal;

let mut rows = BindingList::from(seed_vec);      // bulk-seed in one move — not a push loop
rows.push(Row { id: 9, title: "Last".into() });
rows.insert(0, Row { id: 0, title: "First".into() });   // positional splice, id-diffed
rows.move_item(0, 1);                // single move patch — no remove + insert pair
let _ = rows.position(&9);           // O(n) id lookup without snapshotting
let _ = rows.remove(0);              // #[must_use] — bind the removed value
let count = rows.len_signal();       // reactive length (CollectionExt in prelude); also is_empty_signal()
let snapshot = rows.snapshot();      // Vec<Row>, for read-only work
let _ = rows.replace(new_vec);       // wholesale swap, diffed by id: moves and changed rows

scroll(VStack::for_each(rows.clone(), row_view))
scroll_horizontal(HStack::for_each(rows.clone(), row_view))
// Pass `rows.bindings()` to receive a per-element two-way `Binding<Row>` (field writes do not rebuild rows).
```

`ForEach` implements `Views` (a collection of views), not `View`, so a container has to
consume it. `VStack::for_each` / `HStack::for_each` virtualize automatically when inside a
co-axial `ScrollView` (`scroll` / `scroll_horizontal` / `scroll_both`) and materialize
eagerly outside one (or when `.eager()` is called). They accept any `nami::collection::Collection`
— a `BindingList` of `Identifiable` items, or an array or static slice identified by index
(see components.md for per-row `.transition(PropertyTransition::opacity())` membership
animation).

Items must derive `Identifiable` (in the prelude) with an `#[id]` field that is stable across updates of the same logical row.
The mutators take `&mut self`; clones share one list, so a handler mutates its own clone.
`replace` additionally needs `PartialEq` items: a surviving id whose item compares
unequal is reported as an updated row.

A **derived** row set — filtered, sorted, or joined from other state — is wrapped in
`SignalCollection`, which adapts any `Signal<Output = Vec<T>>` of `Identifiable +
PartialEq` items into a diffable collection. This is the answer to "filter a list as the
user types"; without it the only road is `watch` over a `Vec`, which rule 4 forbids:

```rust
let visible = SignalCollection::new(
    messages.zip(&query).map(|(all, q)| {
        all.into_iter().filter(|m| m.subject.contains(q.as_str())).collect::<Vec<_>>()
    }),
);
List::for_each(visible, message_row)
```

A *fixed* set of items does not need any of this: an array (`[T; N]`), `&'static [T]`,
`Rc<[T]>` or `Box<[T]>` works directly with `List::for_each` and `ForEach::new`, and its
rows are identified by index. A `Vec<T>` is identified by its items' ids, so it needs
`Identifiable` items.

## Conditionals

```rust
use waterui::widget::condition::when;

// A plain bool: Option<impl View> is itself a View.
row.flagged.then(|| new_marker())

// A reactive bool: a *signal* of Option<View> is NOT a view — use when(..) or .visible(..).
new_marker().visible(is_new.clone())

// If / else.
when(logged_in.clone(), || dashboard()).otherwise(|| login_form())

// If / else-if / else.
when(state.equal_to(0), || loading())
    .or(state.equal_to(1), || ready())
    .or(state.equal_to(2), || failed())
    .otherwise(|| unknown())

// Negation works through the Not impl on Binding.
when(!is_loading.clone(), || content())
```

The payloads of `when`, `.or` and `.otherwise` are `Fn` builders, not `FnOnce`: each runs
again every time its branch becomes active. A `move` closure that moves a captured value
out of itself (or a field of a captured struct) stops being `Fn`, and the E0525/E0507
points at the `when` call, far from the capture. Bind the clone in the enclosing scope so
the closure captures a whole local, and borrow or clone inside the body:

```rust
let items = store.items.clone();

// `list_of` borrows the captured `items` on each invocation — still `Fn`;
// passing the binding itself would move it out of the closure — not `Fn`.
when(has_items.clone(), move || list_of(&items)).otherwise(|| empty_state())
```

A branch is built once when its condition becomes true, so a value read there with
`.snapshot()` stays frozen while the condition holds (rule 1): anything that must change
inside a branch goes in as a signal.

`when` reconstructs the branch that becomes active — state inside a branch does not
survive switching away and back. That is rule 5, and it is intended. When tearing a view
down is itself costly or lossy (a `ParticleSystem` restarts its simulation, a GPU view
re-uploads), prefer keeping every layer mounted and cross-fading their `.opacity`
signals instead of switching branches.

## `Dynamic` and `watch` — the escape hatch

`watch(signal, |value| view)` and `Dynamic` replace an entire subtree when the signal
fires. Everything inside is destroyed and rebuilt: focus, scroll position, and any state
owned below that point are lost, and on a large subtree it costs orders of magnitude more
than a precise update.

Before writing one, check all three replacements:

| Want | Use instead of `watch` |
|---|---|
| Text that changes | `text!("{value}")` |
| A property that changes | pass the signal to the modifier or component |
| A set of views that changes | `ForEach` / `List` / `SignalCollection` |

The associated-function spelling `Dynamic::watch(signal, closure)` is the same thing as
the free `watch(..)`; the closure takes the value by move and must return one uniform
type, so heterogeneous arms return the variants of one `OneOfN`:

```rust
Dynamic::watch(mode.clone(), |mode| match mode {
    ChartMode::Bar => OneOf2::A(bar_chart()),
    ChartMode::Line => OneOf2::B(line_chart()),
})
```

That usage is legitimate — the arms are genuinely different view types and this is
structural control flow, not a stand-in for a reactive property. The other legitimate
form is a handler-driven swap through `Dynamic::<V>::new()`:

```rust
let (handler, slot) = Dynamic::<Photo>::new();

button("Load")
    .action(
        |State(url): State<Binding<Str>>,
         State(blur): State<Binding<f64>>,
         h: DynamicHandler<Photo>| {
            let Ok(parsed) = url.snapshot().as_str().parse::<Url>() else { return };
            h.set(Photo::new(parsed));
        },
    )
    .state(&url)
    .state(&handler);

vstack((slot.blur(blur.clone()), /* … */))
```

`DynamicHandler<V>` is `#[state]`-marked, so `h: DynamicHandler<Photo>` reads the
`.state(&handler)` injection bare while the `Binding`s stay wrapped in `State<..>` (they are
foreign types). The handler names the view type it delivers, so the swap dispatches
statically; when the replacements differ in type, deliver the variants of one `OneOfN`.

Even there, keep the *reactive* properties reactive and outside the swap — the blur above
is applied to the slot with `.blur(blur.clone())`, not baked into each replacement, so the
slider keeps working without another swap.

## Async, tasks, and lifecycle

```rust
use waterui::event::LifeCycle;
use waterui::log::debug;

button("Fetch")
    .action_async(|State(out): State<Binding<Str>>| async move {
        out.set(fetch().await);
    })
    .pending(&fetching)
    .state(&result);

view.task(|| async { warm_cache().await }); // starts on appear, cancels on disappear; supports extractors
view.task_for(&query, |q: Str, State(out): State<Binding<Vec<Str>>>| async move {
    out.set(search(&q).await);
})
.state(&results); // restarts whenever key changes, cancelling the previous future first
view.on_appear(|| debug!("shown"));
view.on_disappear(|| ());
view.lifecycle(LifeCycle::Appear, || ());   // what on_appear/on_disappear call
view.retain(guard);                         // keep a `.watch(..)` guard alive as long as the view
view.on_change(&query, |new_value: Str| debug!(?new_value));
view.on_change(&query, |new_value: Str, State(history): State<Binding<Vec<Str>>>| {
    history.append(new_value);
})
.state(&history);
```

Lifecycle handlers are one-shot (`HandlerOnce`). `on_disappear` fires when the view leaves
the hierarchy, not when it is hidden — and leaving the hierarchy is not being destroyed. To
tie a resource to the view's real lifetime, `.retain(value)` it: the value drops when the
view is dropped.

`.on_change(&signal, f)` takes the signal by reference and an `EventHandler`: the new value
arrives first, **by value**, and any state extractors follow it, injected with
`.state(&binding)` on the view exactly as for `.action`. A binding the handler writes is
never captured with `let b = b.clone(); move |v| ..` — inject it and take it as
`State(b): State<Binding<T>>`, so the handler can be a named function.

Free-standing async work — from a synchronous handler, or a background loop driving a
binding — goes through `waterui::task`:

```rust
use waterui::task::{sleep, spawn_local};

spawn_local(async move {
    sleep(Duration::from_millis(200)).await;   // the async sleep — never std::thread::sleep
    bounce.set(1.0);
})
.detach();
```

Two rules there: `spawn_local` is the right spawn for UI work (the future may hold
non-`Send` state), and the returned handle **cancels the future when dropped** — a
fire-and-forget task must be `.detach()`ed or it silently dies on the spot. For a
cancellable stream (an LLM feed, a poller), keep a revision counter in a binding and have
the loop return when the revision moves on.

Futures run on the UI thread's local executor, so they may hold non-`Send` state — but
they must never block. Anything CPU-bound belongs on a worker (`waterui::task::spawn`),
with the result delivered back through a `Binding`. Clippy's `future_not_send` fires on
async helpers holding UI state; that is the sanctioned case for a narrowly scoped
`#[expect(clippy::future_not_send, reason = "UI-thread state")]` on the item.
