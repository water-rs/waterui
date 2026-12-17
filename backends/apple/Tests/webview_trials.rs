//! The web view leaf's real-engine cases.
//!
//! Bridge admission is decided inside `WebKit` at navigation time, so only
//! a genuine `WKWebView` proves a non-admitted document never receives the
//! bridge — a mock of the handle's own bookkeeping would merely restate it.
//!
//! On macOS these run inside `native` (which already hosts `NSApplication`).
//! On iOS they run inside `native_app` so `WebKit`'s out-of-process
//! `WebContent` and `Networking` helpers receive foreground `RunningBoard`
//! assertions from a live `UIApplication` and visible `UIWindowScene` window,
//! and run serialized under the simulator app lock rather than being throttled
//! in a bare `simctl spawn` binary while `native_app` launches foreground apps
//! on the same simulator.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use libtest_mimic::Trial;
use waterui_apple::native_test_support::{block_on_main, pump_main_until};
use waterui_webview::{
    AnyWebViewHandle, BackendEvent, BridgeOrigins, JsReply, OriginPolicy, ScriptInjectionTime, Url,
    UserScript, WatcherGuard, WebViewConfig, WebViewController, WebViewEvent,
};

use super::mtm;

/// The bound every wait on the real engine gets: a navigation, an
/// evaluation, or a whole conformance scenario.
///
/// Each of these crosses `WebKit`'s web content, GPU and network
/// processes, and a view's first navigation launches them. On a freshly
/// created simulator — which CI provisions for every run — that launch
/// competes with the device's own first-boot work, so it takes seconds
/// rather than the few run-loop turns the main-queue drain bound
/// [`MAIN_QUEUE_DEADLINE`](waterui_apple::native_test_support::MAIN_QUEUE_DEADLINE)
/// gives one deferred piece of work. Every wait still ends on the
/// engine's own completion signal; this only bounds how long a stuck
/// engine is given.
const ENGINE_DEADLINE: f64 = 180.0;

#[cfg(target_os = "macos")]
fn controller() -> impl WebViewController {
    waterui_apple::native_test_support::webview::controller(mtm())
}

#[cfg(target_os = "ios")]
fn controller() -> waterui_apple::native_test_support::webview::HostedController {
    waterui_apple::native_test_support::webview::hosted_controller(mtm())
}

pub fn trials() -> Vec<Trial> {
    vec![
        Trial::test(
            "webview::a_non_admitted_document_gets_no_bridge_globals",
            || {
                a_non_admitted_document_gets_no_bridge_globals();
                Ok(())
            },
        ),
        Trial::test("webview::raw_evaluation_answers_json", || {
            raw_evaluation_answers_json();
            Ok(())
        }),
        Trial::test(
            "webview::mirrored_state_reaches_only_admitted_documents",
            || {
                mirrored_state_reaches_only_admitted_documents();
                Ok(())
            },
        ),
    ]
}

/// What a view reported about its loads: every event, in order, and how
/// many loads finished. The guard keeps the record subscribed.
struct Loads {
    finished: Rc<Cell<u32>>,
    events: Rc<RefCell<Vec<String>>>,
    _guard: WatcherGuard,
}

impl Loads {
    fn watch(handle: &AnyWebViewHandle) -> Self {
        let finished = Rc::new(Cell::new(0_u32));
        let events = Rc::new(RefCell::new(Vec::new()));
        let guard = handle.watch({
            let finished = Rc::clone(&finished);
            let events = Rc::clone(&events);
            move |event| {
                if matches!(event, BackendEvent::Event(WebViewEvent::Loaded)) {
                    finished.set(finished.get() + 1);
                }
                events.borrow_mut().push(format!("{event:?}"));
            }
        });
        Self {
            finished,
            events,
            _guard: guard,
        }
    }
}

/// Navigates to `destination` and waits for the engine to report the
/// load finished — delegate callbacks arrive on the main run loop,
/// which `pump_main_until` turns. A load that fails, or is cancelled by
/// a navigation policy, reports an error event; that ends the wait, and
/// the failure names every event the view reported.
fn navigate(handle: &AnyWebViewHandle, destination: &str, loads: &Loads) {
    let before = loads.finished.get();
    let reported = loads.events.borrow().len();
    let failed = || {
        loads.events.borrow()[reported..]
            .iter()
            .any(|event| event.contains("Error"))
    };
    let url: Url = destination
        .parse()
        .unwrap_or_else(|error| panic!("{destination} must parse: {error}"));
    handle.go_to(&url);
    let settled = pump_main_until(ENGINE_DEADLINE, || {
        loads.finished.get() > before || failed()
    });
    assert!(
        settled && !failed(),
        "the engine never finished loading {destination}; it reported {:?}",
        &loads.events.borrow()[reported..]
    );
}

/// The `typeof` of every global the bridge installs, evaluated in the
/// document currently loaded — `waterui`, the `__wateruiEval` wrapper
/// and the `__wateruiState` store from the document-start script, plus
/// the `__wateruiProbe` the case itself injects, riding the creation-time
/// scripts the mirrored-state seed is one of. The probe answers an
/// array, whose reply is its JSON encoding on every engine.
fn bridge_globals(handle: &AnyWebViewHandle) -> Vec<String> {
    let globals = block_on_main(
        ENGINE_DEADLINE,
        handle.run_javascript(
            "[typeof waterui, typeof __wateruiEval, typeof __wateruiState, typeof __wateruiProbe]",
        ),
    )
    .unwrap_or_else(|error| panic!("the globals probe must evaluate: {error}"));
    serde_json::from_str(&globals).unwrap_or_else(|error| {
        panic!("the globals probe answered {globals}, not a string array: {error}")
    })
}

/// A view created under `origins` with the probe script and a handler,
/// and the record of its loads.
fn probed_view<C: WebViewController>(
    controller: &C,
    origins: BridgeOrigins,
) -> (AnyWebViewHandle, Loads) {
    let initial: Url = "https://waterui.dev".parse().expect("parses");
    let webview = waterui_webview::open_webview_with(
        controller,
        WebViewConfig::default()
            .with_bridge_origins(OriginPolicy::new(origins, &initial))
            .with_scripts(vec![UserScript::new(
                "waterui:test-probe",
                "globalThis.__wateruiProbe = true;",
                ScriptInjectionTime::DocumentStart,
            )]),
    );
    let handle = webview.handle().clone();
    let loads = Loads::watch(&handle);

    handle.add_handler(
        "noop",
        Box::new(|_| -> waterui_webview::HandlerFuture {
            Box::pin(async { Ok(JsReply::Json(b"null".to_vec())) })
        }),
    );
    (handle, loads)
}

/// A document outside the admission policy must receive none of the
/// bridge: no `waterui` object, no `__wateruiEval`, no `__wateruiState`,
/// and none of the creation-time scripts the state seed is one of.
///
/// The first view is created under `BridgeOrigins::Any` so the globals
/// are expected present — without it, a build that simply never
/// installed anything would pass too. Both views load `data:` documents,
/// so the policy is the only difference between them. Neither is
/// `about:blank`: a fresh view's first `about:blank` navigation reuses
/// the initial empty document, which runs no document-start script.
fn a_non_admitted_document_gets_no_bridge_globals() {
    let controller = controller();
    let (admitting, loads) = probed_view(&controller, BridgeOrigins::Any);
    navigate(&admitting, "data:text/html,admitted", &loads);
    assert_eq!(
        bridge_globals(&admitting),
        ["object", "function", "object", "boolean"],
        "an admitted document must receive the whole bridge"
    );

    // The default policy — only the origin the view was opened at —
    // admits nothing a `data:` document could report, so the document
    // must be left with no bridge at all.
    let (refusing, loads) = probed_view(&controller, BridgeOrigins::Initial);
    navigate(&refusing, "data:text/plain,elsewhere", &loads);
    assert_eq!(
        bridge_globals(&refusing),
        ["undefined", "undefined", "undefined", "undefined"],
        "a document outside the admission policy must get no bridge globals"
    );
}

/// `run_javascript` answers the JSON encoding of the evaluated value —
/// a string quoted, a boolean `true`/`false`, `undefined` as `null` —
/// checked against a real `WKWebView` through the shared conformance
/// case, on a document that has loaded.
fn raw_evaluation_answers_json() {
    let controller = controller();
    let webview = waterui_webview::open_webview(&controller);
    let handle = webview.handle().clone();
    let loads = Loads::watch(&handle);
    navigate(&handle, "data:text/html,conformance", &loads);
    block_on_main(
        ENGINE_DEADLINE,
        waterui_webview::conformance::raw_evaluation_answers_json(async |script| {
            handle.run_javascript(script).await
        }),
    );
}

/// Mirrored state and bridge replies reach only the documents the
/// admission policy admits — the shared conformance case, run on two
/// real `WKWebView`s opened through the leaf's own controller.
///
/// The case's handler futures and mirrored-state flushes run on the
/// local executor, which on this backend lands on the main dispatch
/// queue; `block_on_main` keeps the run loop turning so they advance
/// while it drives the case's future.
fn mirrored_state_reaches_only_admitted_documents() {
    // The local executor is process-global: `initialize_process` installs
    // a monitored one when the GPU-surface fixtures or `native_app` run,
    // and this install is a no-op then; otherwise the plain main-queue
    // executor answers the same contract.
    let _ = executor_core::try_init_local_executor(
        native_executor::NativeMainExecutor::new()
            .expect("the native suite runs on the process's main thread"),
    );
    let controller = controller();
    block_on_main(
        ENGINE_DEADLINE,
        waterui_webview::conformance::mirrored_state_reaches_only_admitted_documents(&controller),
    );
}
