//! Browser event loop: the page surface, RAF scheduling, DOM input listeners.

// Compiles only into wasm32 + `web`: the fetch/frame futures hold `Rc`,
// `Closure` and JS-object handles that are `!Send` by design on the
// single-threaded target, and every one is driven by `spawn_local`.
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    future::Future,
    rc::Rc,
    time::Duration,
};

use accesskit::ActionRequest as AccessibilityActionRequest;
use async_task::spawn_unchecked as spawn_local_task;
use executor_core::{
    LocalExecutor,
    async_task::{AsyncTask, Runnable},
    try_init_local_executor,
};
use js_sys::Uint8Array;
use nami::Signal;
use serde::Deserialize;
use wasm_bindgen::{JsCast, closure::Closure};
use wasm_bindgen_futures::JsFuture;
use waterui_backend_core::app::{App, AppMenuBar, AppPhase, Phase, PhaseHandle, Windows};
use waterui_backend_core::window::WindowState;
use waterui_core::{Environment, Retain, contract_violation};
use waterui_structural_transition::ReduceMotion;
use web_sys::Response;

use crate::text::fonts::WebFonts;

use crate::platform::web_appearance::SystemAppearance;
use crate::platform::web_locale::SystemLocale;
use crate::platform::{BrowserWindow, PlatformWindow};
#[cfg(feature = "menu")]
use crate::renderer::HydrolysisTextContextMenuMode;
use crate::renderer::MenuShortcutRegistry;
use crate::renderer::{FontFamilyResolution, HydrolysisRenderer, Next};
use crate::runner::web_accessibility::WebAccessibilityBridge;
use crate::runner::web_deadline::{WebWakePlan, plan_web_wake};
use crate::runner::window::{
    FrameMode, RootWindow, RootWindows, self_pace_interval, split_open_and_watch_dormant,
};
use crate::runner::{
    RenderDiagnosticsConfig, RuntimeWindow, WindowFrame, advance_runtime, handle_input_events,
    render_window,
};
use crate::text::ParleyEngine;
use crate::time::Instant;

/// Yields to the browser event loop via `setTimeout(..., 0)` so one-time
/// first-frame startup phases execute in separate macrotasks instead of
/// combining into a single >50 ms long task.
#[expect(
    clippy::future_not_send,
    reason = "the future runs on the browser main thread via spawn_local; wasm32 is single-threaded so !Send state never crosses a thread"
)]
pub async fn yield_browser_macrotask() {
    let Some(window) = web_sys::window() else {
        return;
    };
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        if window
            .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 0)
            .is_err()
        {
            let _ = resolve.call0(&wasm_bindgen::JsValue::UNDEFINED);
        }
    });
    let _ = JsFuture::from(promise).await;
}

const WEB_FONT_MANIFEST_PATH: &str = "fonts/waterui-fonts.json";

#[derive(Debug, Deserialize)]
struct WebFontManifest {
    default_family: String,
    fonts: Vec<WebFontManifestEntry>,
}

#[derive(Debug, Deserialize)]
struct WebFontManifestEntry {
    name: String,
    file_name: String,
}

impl WebFontManifestEntry {
    fn path(&self) -> String {
        format!("fonts/{}", self.file_name)
    }
}

#[expect(
    clippy::future_not_send,
    reason = "the future runs on the browser main thread via spawn_local; wasm32 is single-threaded so !Send state never crosses a thread"
)]
async fn fetch_response(path: &str) -> Result<Response, String> {
    let window = web_sys::window()
        .ok_or_else(|| "hydrolysis web font loader requires a browser window".to_owned())?;
    let response = JsFuture::from(window.fetch_with_str(path))
        .await
        .map_err(|error| format!("hydrolysis web font fetch failed for `{path}`: {error:?}"))?;
    let response: Response = response
        .dyn_into()
        .map_err(|_| format!("hydrolysis web font fetch returned non-Response for `{path}`"))?;
    if !response.ok() {
        return Err(format!(
            "hydrolysis web font fetch failed for `{path}` with HTTP status {}",
            response.status()
        ));
    }
    Ok(response)
}

#[expect(
    clippy::future_not_send,
    reason = "the future runs on the browser main thread via spawn_local; wasm32 is single-threaded so !Send state never crosses a thread"
)]
async fn fetch_bytes(path: &str) -> Result<Vec<u8>, String> {
    let response = fetch_response(path).await?;
    let buffer = response.array_buffer().map_err(|error| {
        format!("hydrolysis web font response array_buffer failed for `{path}`: {error:?}")
    })?;
    let array_buffer = JsFuture::from(buffer).await.map_err(|error| {
        format!("hydrolysis web font array_buffer await failed for `{path}`: {error:?}")
    })?;
    let bytes = Uint8Array::new(&array_buffer);
    let mut data = vec![0_u8; bytes.length() as usize];
    bytes.copy_to(&mut data);
    Ok(data)
}

#[expect(
    clippy::future_not_send,
    reason = "the future runs on the browser main thread via spawn_local; wasm32 is single-threaded so !Send state never crosses a thread"
)]
async fn fetch_text(path: &str) -> Result<String, String> {
    String::from_utf8(fetch_bytes(path).await?).map_err(|error| {
        format!("hydrolysis web font manifest `{path}` is not valid UTF-8: {error}")
    })
}

/// The fonts the page's first frame needs, fetched and registered, and the
/// manifest's other faces, which load after it.
///
/// A face is needed first when the visitor reads the script it draws — their
/// preferred languages, which the browser reports — or when it is the default
/// family or a face selected by name (see
/// [`loads_before_first_frame`](crate::text::fonts::loads_before_first_frame)).
/// Built once for the application: the runner installs the collection as the
/// shared [`FontCollection`](waterui_text::FontCollection) and seeds the window's renderer from it.
#[expect(
    clippy::future_not_send,
    reason = "the future runs on the browser main thread via spawn_local; wasm32 is single-threaded so !Send state never crosses a thread"
)]
///
/// # Errors
///
/// What went wrong when the manifest or a first-frame face cannot be
/// fetched or parsed.
async fn load_web_fonts() -> Result<(WebFonts, Vec<WebFontManifestEntry>), String> {
    let manifest_text = fetch_text(WEB_FONT_MANIFEST_PATH).await?;
    let manifest: WebFontManifest = serde_json::from_str(&manifest_text).map_err(|error| {
        format!("hydrolysis web font manifest parse failed for `{WEB_FONT_MANIFEST_PATH}`: {error}")
    })?;
    let languages = waterui_locale::regional::current_settings()
        .preferred_languages()
        .to_vec();
    let (first, deferred): (Vec<_>, Vec<_>) = manifest.fonts.into_iter().partition(|font| {
        crate::text::fonts::loads_before_first_frame(
            &font.name,
            &manifest.default_family,
            &languages,
        )
    });

    // Every font file is in flight at once; registration order follows the
    // manifest so the collection is the same as a serial load would build.
    let font_files = futures::future::join_all(
        first
            .iter()
            .map(|font| async move { fetch_bytes(&font.path()).await }),
    )
    .await
    .into_iter()
    .collect::<Result<Vec<_>, _>>()?;

    let fonts = WebFonts::new(
        &manifest.default_family,
        first
            .iter()
            .zip(font_files)
            .map(|(font, font_data)| (font.name.as_str(), font_data)),
    );
    Ok((fonts, deferred))
}

/// Fetches the faces the first frame did not wait for, all at once, and
/// registers each as it arrives: `arrived` tells the next frame to drop the
/// text shaped without it, and `wake` schedules that frame.
fn load_deferred_web_fonts(
    deferred: Vec<WebFontManifestEntry>,
    fonts: &Rc<RefCell<WebFonts>>,
    arrived: &Rc<Cell<bool>>,
    wake: &Rc<dyn Fn()>,
) {
    for font in deferred {
        let fonts = Rc::clone(fonts);
        let arrived = Rc::clone(arrived);
        let wake = Rc::clone(wake);
        wasm_bindgen_futures::spawn_local(async move {
            let font_data = match fetch_bytes(&font.path()).await {
                Ok(font_data) => font_data,
                Err(error) => {
                    tracing::error!("{error}; the face `{}` is not registered", font.name);
                    return;
                }
            };
            fonts.borrow_mut().register(&font.name, font_data);
            arrived.set(true);
            wake();
        });
    }
}

#[derive(Clone)]
struct BrowserMainThreadExecutor {
    runnable_queue: Rc<RefCell<VecDeque<Runnable>>>,
    schedule_frame: Rc<dyn Fn()>,
}

impl LocalExecutor for BrowserMainThreadExecutor {
    type Task<T: 'static> = AsyncTask<T>;

    fn spawn_local<Fut>(&self, fut: Fut) -> Self::Task<Fut::Output>
    where
        Fut: Future + 'static,
    {
        let runnable_queue = self.runnable_queue.clone();
        let schedule_frame = self.schedule_frame.clone();
        let (runnable, task) = unsafe {
            // SAFETY: the browser executor is single-threaded and every runnable is queued
            // and polled on the same main-thread event loop.
            spawn_local_task(fut, move |runnable: Runnable| {
                runnable_queue.borrow_mut().push_back(runnable);
                schedule_frame();
            })
        };
        runnable.schedule();
        AsyncTask::from(task)
    }
}

struct BrowserRunner {
    env: Environment,
    runtime: RuntimeWindow<BrowserWindow, crate::text::ParleyEngine>,
    runnable_queue: Rc<RefCell<VecDeque<Runnable>>>,
    accessibility_actions: Rc<RefCell<VecDeque<AccessibilityActionRequest>>>,
    /// `None` when the browser refused the mirror's root; the page then has
    /// no accessibility mirror.
    accessibility_bridge: Option<WebAccessibilityBridge>,
    /// Whether the page has been told its first frame is up, which ends the
    /// launch screen the page shows until then.
    first_frame_announced: bool,
    /// Set once the page's surface failed for good and the page reported
    /// it: the pump runs no further frame, whatever wakes it.
    stopped: bool,
    /// The page's fonts; the faces the first frame did not wait for register
    /// into it as they arrive.
    fonts: Rc<RefCell<WebFonts>>,
    /// The manifest faces the first frame did not wait for; their fetches
    /// start once it is presented.
    deferred_fonts: Vec<WebFontManifestEntry>,
    /// A face arrived since the last frame: the renderer drops the text it
    /// shaped without it before this frame lays out.
    fonts_arrived: Rc<Cell<bool>>,
    /// Schedules a frame — what an arriving face wakes the page with.
    wake: Rc<dyn Fn()>,
    /// Keeps state watchers on dormant `Closed` secondary windows alive so
    /// opening one at run time reports the unsupported secondary-window error.
    _dormant_window_watches: Vec<Retain>,
    /// Held for its lifetime: the media-query listener keeps writing the
    /// colour-scheme binding only while the runner holds the observation.
    _appearance: crate::platform::web_appearance::SystemAppearance,
    /// Held for its lifetime: the `languagechange` listener pushes browser
    /// locale changes into `waterui_locale::regional`.
    _system_locale: SystemLocale,
    /// Held for its lifetime: `visibilitychange`, `focus`, and `blur`
    /// listeners drive `AppPhase` and `App::on_phase_change`.
    _phase_observer: WebPhaseObserver,
    /// Earliest `Instant` for the next self-paced continuous
    /// frame when an active vote caps below 60Hz.
    next_paced_due: Option<Instant>,
    /// Earliest non-rAF wake deadline (focused caret blink, gesture/hold
    /// timeouts, live press releases, or `NextFrame::At` canvas deadlines).
    next_deadline: Option<Instant>,
}

struct WebPhaseListener {
    target: web_sys::EventTarget,
    event_name: &'static str,
    listener: Closure<dyn FnMut(web_sys::Event)>,
}

/// Observes `document` `visibilitychange` and `window` `focus`/`blur` events
/// to keep [`AppPhase`] current and run `on_phase_change` hooks on the browser
/// microtask queue (even when a hidden tab pauses `requestAnimationFrame`).
struct WebPhaseObserver {
    listeners: Vec<WebPhaseListener>,
}

impl WebPhaseObserver {
    fn current_phase(document: &web_sys::Document) -> AppPhase {
        if document.hidden() {
            AppPhase::Background
        } else if document.has_focus().unwrap_or(true) {
            AppPhase::Active
        } else {
            AppPhase::Inactive
        }
    }

    fn dispatch(handle: &PhaseHandle, next: AppPhase) {
        if let Some(work) = handle.transition_future(next) {
            // Spawn directly on the JS microtask/Promise queue rather than the
            // rAF-driven local executor: hidden tabs throttle or pause rAF, so
            // `AppPhase::Background` persistence hooks must not wait for a frame.
            wasm_bindgen_futures::spawn_local(work);
        }
    }

    fn observe(phase: Phase, env: &Environment) -> Self {
        let Some(window) = web_sys::window() else {
            let _ = phase.start(env);
            return Self {
                listeners: Vec::new(),
            };
        };
        let Some(document) = window.document() else {
            let _ = phase.start(env);
            return Self {
                listeners: Vec::new(),
            };
        };

        let initial = Self::current_phase(&document);
        let handle = phase.start_with(env, initial);
        let mut listeners = Vec::with_capacity(3);

        let visibility_listener =
            crate::platform::web_impl::add_event_listener(document.as_ref(), "visibilitychange", {
                let document = document.clone();
                let handle = handle.clone();
                move |_event| {
                    let next = Self::current_phase(&document);
                    Self::dispatch(&handle, next);
                }
            });
        listeners.push(WebPhaseListener {
            target: document.clone().into(),
            event_name: "visibilitychange",
            listener: visibility_listener,
        });

        let focus_listener =
            crate::platform::web_impl::add_event_listener(window.as_ref(), "focus", {
                let document = document.clone();
                let handle = handle.clone();
                move |_event| {
                    let next = if document.hidden() {
                        AppPhase::Background
                    } else {
                        AppPhase::Active
                    };
                    Self::dispatch(&handle, next);
                }
            });
        listeners.push(WebPhaseListener {
            target: window.clone().into(),
            event_name: "focus",
            listener: focus_listener,
        });

        let blur_listener =
            crate::platform::web_impl::add_event_listener(window.as_ref(), "blur", {
                move |_event| {
                    let next = if document.hidden() {
                        AppPhase::Background
                    } else {
                        AppPhase::Inactive
                    };
                    Self::dispatch(&handle, next);
                }
            });
        listeners.push(WebPhaseListener {
            target: window.into(),
            event_name: "blur",
            listener: blur_listener,
        });

        Self { listeners }
    }
}

impl Drop for WebPhaseObserver {
    fn drop(&mut self) {
        for entry in &self.listeners {
            let _ = entry.target.remove_event_listener_with_callback(
                entry.event_name,
                entry.listener.as_ref().unchecked_ref(),
            );
        }
    }
}

impl BrowserRunner {
    /// Runs the runnables queued when the drain begins, and no others.
    ///
    /// A task that yields (`yield_now`, a cooperative loop over a long job)
    /// re-queues itself while it runs. Running it again in the same drain
    /// would keep the browser's main thread until the whole job finished, so
    /// what a drain schedules waits for the next frame, which
    /// [`needs_next_frame`](Self::needs_next_frame) requests.
    fn drain_runnable_queue(runnable_queue: &RefCell<VecDeque<Runnable>>) -> bool {
        let queued = runnable_queue.borrow().len();
        for _ in 0..queued {
            // The pop borrow must end before `run`: running a task can
            // schedule more runnables, which pushes onto this same queue.
            let runnable = runnable_queue
                .borrow_mut()
                .pop_front()
                .expect("only the drain pops the browser runnable queue");
            runnable.run();
        }
        queued > 0
    }

    fn drain_local_executor_queue(&self) -> bool {
        Self::drain_runnable_queue(&self.runnable_queue)
    }

    /// Async because the engine render inside awaits the browser's GPU
    /// device; the caller drives it through `spawn_local` — wasm32 only ever
    /// runs this path.
    #[expect(
        clippy::future_not_send,
        reason = "the future runs on the browser main thread via spawn_local; wasm32 is single-threaded so !Send state never crosses a thread"
    )]
    async fn frame(&mut self) -> bool {
        if self.stopped {
            return false;
        }
        let _ = self.drain_local_executor_queue();
        if self.fonts_arrived.take() {
            self.runtime.renderer.fonts_changed();
        }
        // The page's occlusion report drives the pump state each frame — a
        // hidden page still drains events and executor work; only drawing
        // stops.
        self.runtime.sync_occlusion();
        // Same borrow discipline: handling an action may schedule work that
        // queues further accessibility requests.
        loop {
            let request = self.accessibility_actions.borrow_mut().pop_front();
            let Some(request) = request else { break };
            if self
                .runtime
                .renderer
                .handle_accessibility_action(request, &self.env)
            {
                self.runtime.request_refresh();
            }
        }
        let should_close = handle_input_events(&mut self.runtime, &self.env);
        if should_close || self.runtime.window.state().snapshot() == WindowState::Closed {
            return false;
        }
        let now = Instant::now();
        if !self.runtime.is_hidden() {
            self.runtime.renderer.set_frame_instant(now);
            self.runtime.renderer.tick_animation_frames();
        }
        let mut next_deadline = advance_runtime(&mut self.runtime, &self.env, now);
        // A hidden window produces no frame — a tick already posted when
        // the occluding listener landed must not present either — and a
        // wake that carried no armed work answers without one. Only armed
        // work on a visible window encodes a frame; continuous votes below
        // 60Hz self-pace across rAF callbacks while keeping reactive refreshes
        // immediate.
        let redraw_requested = self.runtime.renderer.take_redraw_request()
            || self.runtime.platform.take_redraw_request();
        let vote = self.runtime.effective_frame_rate_vote();
        let self_paced = self_pace_interval(vote, 60.0);
        let should_render = if self.runtime.is_hidden() {
            false
        } else if matches!(self.runtime.mode, FrameMode::Refresh) || redraw_requested {
            true
        } else {
            (self.runtime.mode.is_pending() || matches!(self.runtime.engine_next, Next::At { .. }))
                && (self_paced.is_none()
                    || self
                        .next_paced_due
                        .is_none_or(|due| Instant::now() + Duration::from_micros(500) >= due))
        };
        if should_render {
            let frame = render_window(&mut self.runtime, &self.env, &mut || {
                Self::drain_runnable_queue(&self.runnable_queue)
            })
            .await;
            if let WindowFrame::Failed(error) = frame {
                // The page's surface cannot render again: the page shows
                // why in place of the app, and the pump stops.
                let error = waterui_core::Error::from(error);
                tracing::error!("hydrolysis web runner: {error:#}; the app stops rendering");
                crate::platform::report_fatal_error(&format!("{error:#}"));
                self.stopped = true;
                self.next_deadline = None;
                return false;
            }
            let next_vote = self.runtime.effective_frame_rate_vote();
            self.next_paced_due =
                self_pace_interval(next_vote, 60.0).map(|interval| Instant::now() + interval);
            if frame.presented() && !self.first_frame_announced {
                self.first_frame_announced = true;
                self.runtime.platform.announce_first_frame();
                load_deferred_web_fonts(
                    core::mem::take(&mut self.deferred_fonts),
                    &self.fonts,
                    &self.fonts_arrived,
                    &self.wake,
                );
            }
            // A rendered frame commits fresh scene/caret/gesture deadlines and
            // may retire old ones, so refresh from post-render state.
            next_deadline = self.runtime.renderer.next_wake_deadline();
        } else if self.runtime.is_hidden() || self_paced.is_none() {
            self.next_paced_due = None;
        }
        self.next_deadline = if self.runtime.is_hidden() {
            None
        } else {
            next_deadline
        };
        if let Some(update) = self.runtime.renderer.take_accessibility_tree_update()
            && let Some(bridge) = self.accessibility_bridge.as_mut()
        {
            bridge.update(update);
        }
        true
    }

    fn needs_next_frame(&self) -> bool {
        // A hidden page schedules nothing: the armed mode and queued
        // redraws survive for the restore frame, but no rAF is posted
        // into a parked pump.
        !self.runtime.is_hidden()
            && (self.runtime.platform.has_redraw_request()
                || self.runtime.renderer.wants_animation_frame()
                || self.runtime.renderer.has_pending_frame_request()
                || self.runtime.mode.is_pending()
                || matches!(self.runtime.engine_next, Next::At { .. })
                || !self.runnable_queue.borrow().is_empty())
    }

    const fn next_wake_deadline(&self) -> Option<Instant> {
        if self.runtime.is_hidden() {
            None
        } else {
            self.next_deadline
        }
    }
}

/// The `requestAnimationFrame` closure, which has to stay alive on the Rust
/// side for as long as the browser may call back into it.
type AnimationFrameCallback = Closure<dyn FnMut(f64)>;

/// The `setTimeout` wake closure for non-rAF deadlines, kept alive once like
/// [`AnimationFrameCallback`] so cancelling a timer never drops an active
/// callback on the JS stack.
type DeadlineTimerCallback = Closure<dyn FnMut()>;

/// Holds the frame scheduler, which cannot be built until the runner it
/// schedules exists, so the slot is filled once construction has finished.
type ScheduleFrameSlot = Rc<RefCell<Option<Rc<dyn Fn()>>>>;

struct BrowserRunnerHandle {
    runner: RefCell<BrowserRunner>,
    raf_pending: Cell<bool>,
    /// A frame suspended inside an engine `await`: another rAF arriving while
    /// it is pending cannot borrow the runner, so it takes a repeat ticket and
    /// the suspended frame's continuation schedules again.
    frame_in_flight: Cell<bool>,
    frame_again: Cell<bool>,
    raf_callback: RefCell<Option<AnimationFrameCallback>>,
    deadline_timer_handle: Cell<Option<i32>>,
    deadline_callback: RefCell<Option<DeadlineTimerCallback>>,
}

impl BrowserRunnerHandle {
    fn cancel_deadline_timer(&self) {
        if let Some(handle) = self.deadline_timer_handle.take()
            && let Some(browser_window) = web_sys::window()
        {
            browser_window.clear_timeout_with_handle(handle);
        }
    }

    fn schedule_deadline(&self, delay_ms: i32) {
        self.cancel_deadline_timer();
        let Some(browser_window) = web_sys::window() else {
            tracing::error!(
                "hydrolysis web runner: browser window unavailable for wake deadline; no timer is scheduled"
            );
            return;
        };
        let callback = self.deadline_callback.borrow();
        let Some(callback) = callback.as_ref() else {
            contract_violation!(
                "hydrolysis web runner: wake deadline callback not initialized; no timer is scheduled"
            );
            return;
        };
        match browser_window.set_timeout_with_callback_and_timeout_and_arguments_0(
            callback.as_ref().unchecked_ref(),
            delay_ms,
        ) {
            Ok(handle) => self.deadline_timer_handle.set(Some(handle)),
            Err(error) => tracing::error!(
                "hydrolysis web runner: failed to schedule wake deadline timer: {error:?}; no timer is scheduled"
            ),
        }
    }

    fn schedule_frame(self: &Rc<Self>) {
        self.cancel_deadline_timer();
        if self.raf_pending.replace(true) {
            return;
        }

        let Some(browser_window) = web_sys::window() else {
            tracing::error!(
                "hydrolysis web runner: browser window unavailable for animation frame; no frame is scheduled"
            );
            self.raf_pending.set(false);
            return;
        };
        let callback = self.raf_callback.borrow();
        let Some(callback) = callback.as_ref() else {
            contract_violation!(
                "hydrolysis web runner: animation frame callback not initialized; no frame is scheduled"
            );
            self.raf_pending.set(false);
            return;
        };
        if let Err(error) =
            browser_window.request_animation_frame(callback.as_ref().unchecked_ref())
        {
            tracing::error!(
                "hydrolysis web runner: failed to schedule animation frame: {error:?}; no frame is scheduled"
            );
            self.raf_pending.set(false);
        }
    }

    // The runner borrow spans the engine's await by design: `frame_in_flight`
    // bars the reentrant borrow a suspended frame would otherwise let a
    // second rAF take, so the RefMut-across-await is sound.
    #[allow(clippy::await_holding_refcell_ref)]
    fn frame(self: &Rc<Self>) {
        self.raf_pending.set(false);
        if self.frame_in_flight.replace(true) {
            self.frame_again.set(true);
            return;
        }
        let handle = self.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let should_continue = handle.runner.borrow_mut().frame().await;
            handle.frame_in_flight.set(false);
            if !should_continue {
                handle.cancel_deadline_timer();
                return;
            }
            let wake = if handle.frame_again.replace(false) {
                WebWakePlan::ImmediateRaf
            } else {
                let runner = handle.runner.borrow();
                plan_web_wake(
                    runner.runtime.is_hidden(),
                    runner.needs_next_frame(),
                    runner.next_wake_deadline(),
                    Instant::now(),
                )
            };
            match wake {
                WebWakePlan::ImmediateRaf => handle.schedule_frame(),
                WebWakePlan::TimeoutMs(delay_ms) => handle.schedule_deadline(delay_ms),
                WebWakePlan::Idle => handle.cancel_deadline_timer(),
            }
        });
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "the runner wires every browser subsystem once at startup; the length is the enumeration, not logic"
)]
pub fn run<W: Windows, M: AppMenuBar>(
    app: impl FnOnce(Environment) -> App<W, M>,
    caller_env: &Environment,
    style: impl crate::Style,
) {
    let schedule_frame_ref: ScheduleFrameSlot = Rc::new(RefCell::new(None));
    let browser_schedule = {
        let schedule_frame_ref = schedule_frame_ref.clone();
        Rc::new(move || {
            // Setup observers — the IntersectionObserver's initial
            // delivery, `visibilitychange`, a queued runnable — can
            // request a frame before the runner installs the
            // scheduler below. The `handle.schedule_frame()` after
            // installation starts the pump unconditionally, so an
            // early request needs no reply.
            if let Some(schedule) = schedule_frame_ref.borrow().as_ref().cloned() {
                schedule();
            }
        }) as Rc<dyn Fn()>
    };
    // `visibilitychange` and the IntersectionObserver cannot report
    // through the frame loop: a hidden tab's rAF callback never fires,
    // so the pump would never learn it became hidden. This wake pulls
    // the occlusion report into the pump synchronously — logging the
    // transition and suppressing wake requests while hidden — then
    // posts the frame that presents the restore.
    let occlusion_wake_ref: ScheduleFrameSlot = Rc::new(RefCell::new(None));
    let browser_occlusion_wake = {
        let occlusion_wake_ref = occlusion_wake_ref.clone();
        Rc::new(move || {
            if let Some(wake) = occlusion_wake_ref.borrow().as_ref().cloned() {
                wake();
            }
        }) as Rc<dyn Fn()>
    };
    let runnable_queue = Rc::new(RefCell::new(VecDeque::new()));
    let local_executor = BrowserMainThreadExecutor {
        runnable_queue: runnable_queue.clone(),
        schedule_frame: browser_schedule.clone(),
    };
    // Nothing probes the browser executor: the inspector endpoint is a TCP
    // server the page cannot host, so no probe exists to hand it. The
    // browser's rAF rate is not queryable up front, so the executor budgets
    // at the headless rate.
    let _ = try_init_local_executor(
        waterui_backend_core::task::monitored_local_executor_with_probes(
            local_executor,
            waterui_backend_core::task::RefreshRate::HEADLESS,
            None,
        ),
    );

    let mut host_env = Environment::new();
    #[cfg(any(test, hydrolysis_platform_services))]
    super::install_platform_services(&mut host_env);
    // Every runner seeds the chord table so mounted menus resolve
    // shortcuts through the same path (water-rs/hydrolysis#247).
    let _ = host_env.get_or_insert_with::<crate::renderer::WindowIdentities, _>(
        crate::renderer::WindowIdentities::default,
    );
    let _ = host_env.get_or_insert_with::<MenuShortcutRegistry<crate::text::ParleyEngine>, _>(
        MenuShortcutRegistry::default,
    );
    #[cfg(feature = "menu")]
    host_env.insert(HydrolysisTextContextMenuMode::Overlay);
    // The page's `prefers-color-scheme` media query is the host's
    // appearance: `matches` seeds the scheme so the first frame already
    // draws in it, and the query's `change` event writes each later
    // one. The runner holds the observation for its lifetime.
    let system_appearance = SystemAppearance::observe();
    let system_locale = SystemLocale::observe();
    host_env.insert(ReduceMotion::new(system_appearance.reduce_motion()));
    let env = crate::theme::assemble_app_environment(
        host_env,
        caller_env,
        Some(&style),
        system_appearance.scheme(),
    );
    let app = app(env);

    wasm_bindgen_futures::spawn_local(async move {
        // The page is the application's one window: it has no windowless
        // state to stay resident in, and closing the tab ends the application
        // whatever its policy says. The browser kills the page without
        // notice, so the termination hooks are never called and the machine
        // is never started.
        let (windows, mut parts) = app.into_parts().take_windows();
        let mut env = parts.take_env();
        let phase = parts.take_phase();
        #[cfg(feature = "menu")]
        let menu_bar = parts.into_menu_bar();
        let RootWindows {
            initial: windows,
            channels,
        } = RootWindows::<crate::text::ParleyEngine>::collect(windows, &env);
        let unsupported_opener: Rc<dyn Fn(RootWindow<crate::text::ParleyEngine>)> = Rc::new(|_| {
            contract_violation!(
                "hydrolysis web runner: secondary windows are unsupported — a browser \
                 page is the application's only window; the window is not shown"
            );
        });
        RootWindows::connect_channels(channels, &unsupported_opener);
        let (windows, dormant_window_watches) = split_open_and_watch_dormant(windows, || {
            contract_violation!(
                "hydrolysis web runner: secondary windows are unsupported — a browser \
                 page is the application's only window; the window is not shown"
            );
        });
        let window_count = windows.len();
        let Ok([window]) = <[RootWindow<crate::text::ParleyEngine>; 1]>::try_from(windows) else {
            let message = format!(
                "hydrolysis web runner requires exactly one window, got {window_count}: a browser \
                 page is the application's only window and has no windowless state"
            );
            contract_violation!("{message}; the page shows the error and the app does not start");
            crate::platform::report_fatal_error(&message);
            return;
        };

        let render_diagnostics_config = RenderDiagnosticsConfig::from_env();
        // A browser page cannot own the browser's menu bar, so the app menus
        // contribute their chords only — nothing renders.
        #[cfg(feature = "menu")]
        if M::HAS_DECLARED
            && let Some(menu_bar) = menu_bar.declared()
        {
            super::menu_bar::register_menu_bar::<crate::text::ParleyEngine>(menu_bar, &env);
        }
        let theme: Rc<dyn crate::theme::WidgetTheme> =
            crate::theme::resolve_runtime_style(&mut env, Rc::new(style));

        // The application's fonts are fetched while the GPU adapter and device
        // are requested; neither waits on the other. The window's renderer is
        // seeded from the collection, and a self-drawn component that typesets
        // text itself reads it out of the environment instead of building a
        // collection of its own.
        let (platform, fonts) = futures::join!(
            BrowserWindow::new(
                Rc::clone(&browser_schedule),
                Rc::clone(&browser_occlusion_wake),
            ),
            load_web_fonts()
        );
        // The same ending as a browser without WebGPU: the page shows why in
        // place of the app.
        let (fonts, deferred_fonts) = match fonts {
            Ok(loaded) => loaded,
            Err(error) => {
                tracing::error!("{error}; the app does not start");
                crate::platform::report_fatal_error(&error);
                return;
            }
        };
        // A browser without WebGPU cannot host the window. The page shows why
        // in place of the app, and the runner ends here rather than panicking:
        // a panic traps the wasm instance inside the executor's poll, which
        // leaves the executor wedged and panicking again on its next task.
        let mut platform = match platform {
            Ok(platform) => platform,
            Err(error) => {
                tracing::error!(
                    cause = %std::error::Error::source(&error)
                        .map_or_else(String::new, ToString::to_string),
                    "hydrolysis web runner: {error}"
                );
                crate::platform::report_fatal_error(&error.to_string());
                return;
            }
        };
        platform.apply_properties(&window);
        // The root content lays out inside the page's safe area while
        // backgrounds reach under the browser and system chrome around it.
        env.insert(crate::platform::WindowSafeArea(platform.safe_area()));
        fonts.collection().clone().install(&mut env);
        let mut renderer = HydrolysisRenderer::with_engine(
            theme,
            ParleyEngine::from_collection(fonts.collection(), FontFamilyResolution::Lenient),
        );
        renderer.set_window_id(
            env.get::<crate::renderer::WindowIdentities>()
                .expect("the web runner seeds WindowIdentities")
                .mint_window_id(),
        );
        renderer.set_window_closable(window.is_closable());
        super::install_core_window_openers(&mut renderer, unsupported_opener);
        let runtime =
            RuntimeWindow::new_painted(window, platform, renderer, render_diagnostics_config, &env);
        let phase_observer = WebPhaseObserver::observe(phase, &env);
        let accessibility_actions = Rc::new(RefCell::new(VecDeque::new()));
        let accessibility_bridge = WebAccessibilityBridge::new(
            Rc::clone(&accessibility_actions),
            Rc::clone(&browser_schedule),
        );
        let runner = BrowserRunner {
            env,
            runtime,
            runnable_queue,
            accessibility_actions,
            accessibility_bridge,
            first_frame_announced: false,
            stopped: false,
            fonts: Rc::new(RefCell::new(fonts)),
            deferred_fonts,
            fonts_arrived: Rc::new(Cell::new(false)),
            wake: browser_schedule,
            _dormant_window_watches: dormant_window_watches,
            _appearance: system_appearance,
            _system_locale: system_locale,
            _phase_observer: phase_observer,
            next_paced_due: None,
            next_deadline: None,
        };

        let handle = Rc::new(BrowserRunnerHandle {
            runner: RefCell::new(runner),
            raf_pending: Cell::new(false),
            frame_in_flight: Cell::new(false),
            frame_again: Cell::new(false),
            raf_callback: RefCell::new(None),
            deadline_timer_handle: Cell::new(None),
            deadline_callback: RefCell::new(None),
        });
        let callback_handle = handle.clone();
        let callback =
            Closure::wrap(Box::new(move |_ts: f64| callback_handle.frame()) as Box<dyn FnMut(f64)>);
        *handle.raf_callback.borrow_mut() = Some(callback);
        let deadline_handle = handle.clone();
        let deadline_callback = Closure::wrap(Box::new(move || {
            deadline_handle.deadline_timer_handle.set(None);
            deadline_handle.schedule_frame();
        }) as Box<dyn FnMut()>);
        *handle.deadline_callback.borrow_mut() = Some(deadline_callback);
        *schedule_frame_ref.borrow_mut() = Some({
            let handle = handle.clone();
            Rc::new(move || handle.schedule_frame())
        });
        *occlusion_wake_ref.borrow_mut() = Some({
            let handle = handle.clone();
            Rc::new(move || {
                // DOM listeners fire between frames, so the runner is
                // normally free; if a frame is mid-borrow the occlusion
                // report is read there anyway (`frame` syncs every tick).
                let hidden = if let Ok(mut runner) = handle.runner.try_borrow_mut() {
                    runner.runtime.sync_occlusion();
                    runner.runtime.is_hidden()
                } else {
                    false
                };
                // A hidden pump posts nothing: the armed work survives
                // for the restore frame the next wake schedules.
                if hidden {
                    handle.cancel_deadline_timer();
                } else {
                    handle.schedule_frame();
                }
            })
        });
        waterui_locale::start_system_locale_listener();
        handle.schedule_frame();
    });
}
