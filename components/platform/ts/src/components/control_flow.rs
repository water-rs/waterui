//! `<Show>` and `<Suspense>`: one branch presented at a time.
//!
//! A branch is a JavaScript render callback's `{ handle, dispose }`: the view
//! it built, and the teardown for the reactive scope it built it under. The
//! host owns *when* a branch is presented and disposes it exactly once when it
//! stops being, which [`Branch`]'s own `Drop` guarantees — a branch that is
//! replaced is disposed by the assignment that replaced it.
//!
//! [`Branch::render`] is also where a render callback's *exports* get an
//! owner. A callback reaches back into the host while it builds — a nested
//! `<Show>` materializes its `when`, a control registers a callback, a
//! `<For>` materializes its list — and every one of those lands in whatever
//! mount scope is open. The scope open around a render callback is therefore
//! the branch's own: opened before the call, closed into a [`ScopeOwner`] the
//! branch holds, released when the branch is replaced or dropped. Without it a
//! `<Show>` inside a churning row would leave one cell, one JavaScript memo
//! and one dedup entry in the mount's scope per departed row, for the life of
//! the mount.

use core::cell::RefCell;
use core::future::poll_fn;
use core::task::{Poll, Waker};
use std::rc::Rc;

use nami::{Computed, Signal as _};
use waterui_controls::suspense::Suspense;
use waterui_core::{AnyView, Dynamic, Metadata, Retain};
use waterui_ts::engine::{JsError, JsFunction, JsValue};

use waterui_ts::ViewSlot;
use waterui_ts::{Bridge, ScopeOwner, WeakBridge};

/// One realized branch: the view it produced, its teardown, and what it
/// exported while building.
pub struct Branch {
    dispose: Option<JsFunction>,
    bridge: WeakBridge,
    /// Everything the render callback exported into JavaScript while it ran.
    ///
    /// The branch owns it rather than the mount, because a branch is exactly
    /// as long-lived as the subtree it built: replacing it releases the
    /// subtree's signals with the subtree.
    #[expect(
        dead_code,
        reason = "the scope is held, not read: what the callback exported lives exactly as long \
                  as the branch it built"
    )]
    exports: ScopeOwner,
}

impl core::fmt::Debug for Branch {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Branch").finish_non_exhaustive()
    }
}

impl Branch {
    /// Calls a render callback and takes the view out of the branch it
    /// returned.
    ///
    /// The callback runs under a scope of the branch's own, so whatever it
    /// exports while building belongs to the subtree it builds.
    ///
    /// # Errors
    ///
    /// Returns [`JsError`] when the callback throws, or when what it returned
    /// is not the `{ handle, dispose }` the contract requires.
    pub fn render(
        bridge: &Bridge,
        render: &JsFunction,
        arguments: &[JsValue],
    ) -> Result<(AnyView, Self), JsError> {
        let scope = bridge.open_scope();
        let branch = bridge.call(render, arguments)?;
        let exports = scope.close();
        let entries = branch.as_object().ok_or_else(|| {
            JsError::conversion(format!(
                "a control-flow render callback returned {}, not a {{ handle, dispose }} branch",
                waterui_ts::kind_of(&branch)
            ))
        })?;
        let entry = |name: &str| {
            entries
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value)
        };
        let handle = entry("handle").ok_or_else(|| {
            JsError::conversion("a branch carries the view it built under `handle`")
        })?;
        let view = ViewSlot::from_js_value(handle)?.take()?;
        let dispose = match entry("dispose") {
            Some(JsValue::Function(dispose)) => Some(dispose.clone()),
            None | Some(JsValue::Undefined | JsValue::Null) => None,
            Some(other) => {
                return Err(JsError::conversion(format!(
                    "a branch's `dispose` is {}, not the teardown the contract requires",
                    waterui_ts::kind_of(other)
                )));
            }
        };
        Ok((
            view,
            Self {
                dispose,
                bridge: bridge.downgrade(),
                exports,
            },
        ))
    }
}

impl Drop for Branch {
    /// Tears the branch's reactive scope down, once.
    fn drop(&mut self) {
        let (Some(dispose), Some(bridge)) = (self.dispose.take(), self.bridge.upgrade()) else {
            return;
        };
        if let Err(error) = bridge.call(&dispose, &[]) {
            tracing::error!(%error, "disposing a control-flow branch threw");
        }
    }
}

/// `<Show>`: presents the children while `when` reads true, the fallback
/// otherwise.
///
/// The branch is built once per activation. The library reduces the author's
/// `when` to a truth value and hands a function child its own accessor, so a
/// value that changes while staying truthy never reaches this side.
///
/// # Errors
///
/// Returns [`JsError`] when `when` cannot be materialized or the first branch
/// cannot be rendered.
pub fn show(
    bridge: &Bridge,
    when: &JsValue,
    render: &JsFunction,
    fallback: Option<&JsFunction>,
) -> Result<AnyView, JsError> {
    let presented: Computed<bool> = bridge.materialize_computed(when)?;

    let current: Rc<RefCell<Option<Branch>>> = Rc::new(RefCell::new(None));
    let build = {
        let bridge = bridge.clone();
        let render = render.clone();
        let fallback = fallback.cloned();
        let current = Rc::clone(&current);
        move |presented: bool| -> Result<AnyView, JsError> {
            let rendered = if presented {
                Some(Branch::render(&bridge, &render, &[])?)
            } else {
                fallback
                    .as_ref()
                    .map(|fallback| Branch::render(&bridge, fallback, &[]))
                    .transpose()?
            };
            let Some((view, branch)) = rendered else {
                // Nothing to present on this side: the outgoing branch is
                // disposed by the assignment, and the slot renders nothing.
                *current.borrow_mut() = None;
                return Ok(AnyView::new(()));
            };
            *current.borrow_mut() = Some(branch);
            Ok(view)
        }
    };

    let (handler, dynamic) = Dynamic::new();
    handler.set(build(presented.snapshot())?);
    let guard = presented.watch(move |context| match build(context.into_value()) {
        Ok(view) => handler.set(view),
        Err(error) => waterui_core::contract_violation!(
            "a <Show> branch could not be rendered, so it keeps its last view: {error}"
        ),
    });
    // `presented` is retained beside its guard: a watch registration does not
    // keep it alive, and it owns the JavaScript subscription that drives it.
    Ok(AnyView::new(Metadata::new(
        dynamic,
        Retain::new((guard, current, presented)),
    )))
}

/// `<Suspense>`: presents the fallback until nothing the children read is
/// pending, then the children.
///
/// The children are built first, because building them is what reads the
/// resources that make the boundary pending. When none is, they are the view.
/// Otherwise they wait inside `WaterUI`'s own [`Suspense`], which presents the
/// loading view, holds a capture until the content is in, and drops both
/// branches if the boundary is unmounted while it waits. With no fallback the
/// loading view is the one [`Suspense`] defaults to.
///
/// # Errors
///
/// Returns [`JsError`] when `pending` cannot be materialized or a branch
/// cannot be rendered.
pub fn suspense(
    bridge: &Bridge,
    pending: &JsValue,
    render: &JsFunction,
    fallback: Option<&JsFunction>,
) -> Result<AnyView, JsError> {
    let content = owned_branch(bridge, render)?;
    let pending: Computed<bool> = bridge.materialize_computed(pending)?;
    if !pending.snapshot() {
        return Ok(content);
    }
    let fallback = fallback
        .map(|fallback| owned_branch(bridge, fallback))
        .transpose()?;
    let suspended = Suspense::new(async move {
        settled(&pending).await;
        content
    });
    Ok(match fallback {
        Some(fallback) => AnyView::new(suspended.loading(fallback)),
        None => AnyView::new(suspended),
    })
}

/// Renders a branch as a view that disposes it when the view is dropped.
fn owned_branch(bridge: &Bridge, render: &JsFunction) -> Result<AnyView, JsError> {
    let (view, branch) = Branch::render(bridge, render, &[])?;
    Ok(AnyView::new(Metadata::new(view, Retain::new(branch))))
}

/// Resolves once `pending` reads `false`.
#[expect(
    clippy::future_not_send,
    reason = "polled by the main-thread executor, where the bridge and its signals live"
)]
async fn settled(pending: &Computed<bool>) {
    let waker: Rc<RefCell<Option<Waker>>> = Rc::default();
    let _guard = pending.watch({
        let waker = Rc::clone(&waker);
        move |_| {
            let woken = waker.borrow_mut().take();
            if let Some(woken) = woken {
                woken.wake();
            }
        }
    });
    poll_fn(|context| {
        if pending.snapshot() {
            *waker.borrow_mut() = Some(context.waker().clone());
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
}
