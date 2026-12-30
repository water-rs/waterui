//! Visible view scopes for window refresh-rate votes and animation callbacks.

use alloc::rc::Rc;
use core::cell::RefCell;
use core::fmt::{Debug, Formatter, Result as FmtResult};

use crate::presentation_time::PresentationTime;
use cocoa_ui::display_link::FrameClock;
use cocoa_ui::visibility::{VisibilityWatch, presentable};
use cocoa_ui::{PlatformView, Rect, Retained, view};
use nami::{Computed, Signal};
use waterui_animation::animation::{FrameRate, FrameRateVote};
use waterui_backend_core::animation_frame::OnAnimationFrame;
use waterui_core::Metadata;
use waterui_core::layout::{
    LayoutError, ProposalSize, Rect as LayoutRect, ResolvedExtent, StretchAxis, SubView,
    ViewDimensions,
};

use crate::contract::{Held, Mounted, NativeLeaf, RenderContext};
use crate::frame_rate::WindowFrameRateVotes;
use crate::primary_content;
use crate::proposal;

#[cfg(target_os = "macos")]
use cocoa_ui::appkit::HostView;
#[cfg(target_os = "ios")]
use cocoa_ui::uikit::HostView;

struct FrameScope<T, F> {
    signal: Computed<T>,
    child: Mounted,
    view: Retained<PlatformView>,
    update: F,
    visibility_watch: RefCell<Option<VisibilityWatch>>,
}

impl<T, F> Debug for FrameScope<T, F> {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("FrameScope").finish_non_exhaustive()
    }
}

impl<T: Copy + 'static, F: Fn(&PlatformView, T, bool)> FrameScope<T, F> {
    fn sync(&self) {
        (self.update)(&self.view, self.signal.snapshot(), false);
    }
}

struct FrameScopeSubView<T, F> {
    state: Rc<FrameScope<T, F>>,
}

impl<T, F> Debug for FrameScopeSubView<T, F> {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("FrameScopeSubView").finish_non_exhaustive()
    }
}

impl<T: 'static, F: 'static> SubView for FrameScopeSubView<T, F> {
    fn resolve_extent(
        &self,
        bounds: LayoutRect,
        proposal: ProposalSize,
    ) -> Result<ResolvedExtent, LayoutError> {
        self.state.child.layout().resolve_extent(bounds, proposal)
    }

    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        self.state.child.layout().measure(proposal)
    }

    fn stretch_axis(&self) -> StretchAxis {
        self.state.child.layout().stretch_axis()
    }

    fn priority(&self) -> i32 {
        self.state.child.layout().priority()
    }

    fn is_empty(&self) -> bool {
        self.state.child.layout().is_empty()
    }
}

/// Realizes `Metadata<FrameRateVote>` as a transparent wrapper that contributes
/// its vote to the enclosing window while mounted and visible.
pub fn realize_frame_rate_metadata(
    metadata: Metadata<FrameRateVote, Held>,
    ctx: &RenderContext<'_>,
) -> NativeLeaf {
    let registration = ctx
        .env()
        .get::<WindowFrameRateVotes>()
        .map(WindowFrameRateVotes::register);
    let signal = metadata.value.signal().clone();
    realize_scope(metadata.content, ctx, signal, move |view, vote, _| {
        if let Some(registration) = &registration {
            registration.set(vote.filter(|_| presentable(view)));
        }
    })
}

/// Observes the window clock without waiting for a drawable or invalidating the child.
pub fn realize_animation_frame(
    metadata: Metadata<OnAnimationFrame, Held>,
    ctx: &RenderContext<'_>,
) -> NativeLeaf {
    let env = ctx.env().clone();
    #[cfg(feature = "gpu_surface")]
    let anchor = PresentationTime::get(&env);
    #[cfg(not(feature = "gpu_surface"))]
    let anchor = PresentationTime::new();
    let signal = metadata.value.active().clone();
    let hook = Rc::new(metadata.value);
    let clock: Rc<FrameClock> = Rc::new_cyclic(|weak: &alloc::rc::Weak<FrameClock>| {
        let weak = weak.clone();
        let hook = Rc::clone(&hook);
        FrameClock::new(ctx.mtm(), move || {
            if let Some(clock) = weak.upgrade()
                && let Some(target) = clock.current_target_timestamp()
            {
                let at = anchor.instant_at(target);
                hook.tick(at, Some(at), &env);
            }
        })
    });
    let listener = ctx.env().get::<WindowFrameRateVotes>().map(|votes| {
        let clock = Rc::clone(&clock);
        let window = votes.clone();
        let update = move || clock.set_frame_rate(window.combined().unwrap_or(FrameRate::FAST));
        update();
        votes.subscribe(update)
    });
    let mut leaf = realize_scope(
        metadata.content,
        ctx,
        signal,
        move |view, active, reattach| {
            if active && presentable(view) {
                if reattach || !clock.is_running() {
                    clock.start(view);
                }
            } else {
                clock.stop();
                hook.suspend();
            }
        },
    );
    leaf.keep(listener);
    leaf
}

fn realize_scope<T: Copy + 'static>(
    content: Held,
    ctx: &RenderContext<'_>,
    signal: Computed<T>,
    update: impl Fn(&PlatformView, T, bool) + 'static,
) -> NativeLeaf {
    let mtm = ctx.mtm();
    let host = HostView::new(mtm, Rect::ZERO);
    let host_view: &PlatformView = &host;

    let mounted = ctx.realize(content).mount(host_view);
    primary_content::forward(&host, mounted.view());
    view::set_translates_autoresizing(mounted.view(), true);

    let state = Rc::new(FrameScope {
        child: mounted,
        view: view::retain_base(host_view),
        signal,
        update,
        visibility_watch: RefCell::new(None),
    });

    let watch = VisibilityWatch::new(
        host_view,
        Rc::new({
            let state = Rc::downgrade(&state);
            move || {
                if let Some(state) = state.upgrade() {
                    state.sync();
                }
            }
        }),
    );
    *state.visibility_watch.borrow_mut() = Some(watch);
    state.sync();

    host.set_layout_handler({
        let state = Rc::downgrade(&state);
        move |host| {
            let Some(state) = state.upgrade() else {
                return;
            };
            let bounds = view::bounds(host);
            view::set_frame(state.child.view(), bounds);
            if let Some(watch) = state.visibility_watch.borrow().as_ref() {
                watch.refresh(host);
            }
            state.sync();
        }
    });
    host.set_window_handler({
        let state = Rc::downgrade(&state);
        move |host| {
            if let Some(state) = state.upgrade() {
                if let Some(watch) = state.visibility_watch.borrow().as_ref() {
                    watch.refresh(host);
                }
                (state.update)(&state.view, state.signal.snapshot(), true);
            }
        }
    });

    let sink_guard = proposal::register_sink(host_view, {
        let state = Rc::clone(&state);
        move |selected| {
            proposal::deliver(state.child.view(), selected);
        }
    });

    let mut leaf = NativeLeaf::new(
        host_view,
        FrameScopeSubView {
            state: Rc::clone(&state),
        },
    );
    leaf.keep(sink_guard);
    leaf.watch(&state.signal, {
        let state = Rc::downgrade(&state);
        move |change| {
            if let Some(state) = state.upgrade() {
                (state.update)(&state.view, *change.value(), false);
            }
        }
    });
    leaf.keep(state);
    leaf
}
