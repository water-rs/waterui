//! What only a real `WKWebView` can prove.
//!
//! These drive a genuine `WebKit` engine through the same handle
//! `MacSystemWebViewController::open` hands the renderer, load pages over a
//! local HTTP server, and assert on what crosses the bridge in both directions —
//! the macOS sibling of `waterui-browser-wpe`'s `real_engine` suite, asserting
//! the same contract over the same pages.
//!
//! They exist for the same reason that suite does: three total breaks of the
//! web view bridge shipped behind a fully green Rust suite (replies crossing as
//! base64, a frozen `waterui` object, integers past 2^53 losing their low
//! bits), and none of the three is visible to a test that stops at the Rust
//! side of the boundary.
//!
//! # Why `harness = false`
//!
//! `WKWebView` is `MainThreadOnly` and libtest runs every test on a worker
//! thread, so this target owns its `main` and hands its scenarios to
//! `libtest-mimic` pinned to one test thread, which runs every trial on the
//! calling thread — the real process main thread — where each pumps the main
//! `NSRunLoop` by hand. Under `cargo test` the scenarios run one after
//! another in this process; under nextest each runs as its own process.

use libtest_mimic::{Arguments, Trial};

fn main() {
    let mut arguments = Arguments::from_args();
    // With a single runner `libtest-mimic` executes every trial on `main`'s
    // thread, which is the point of this harness.
    arguments.test_threads = Some(1);
    libtest_mimic::run(&arguments, trials()).exit();
}

#[cfg(target_os = "macos")]
fn trials() -> Vec<Trial> {
    real::trials()
}

#[cfg(not(target_os = "macos"))]
const fn trials() -> Vec<Trial> {
    Vec::new()
}

#[cfg(target_os = "macos")]
mod real {
    use std::cell::{Cell, RefCell};
    use std::fs;
    use std::future::Future;
    use std::pin::pin;
    use std::rc::Rc;
    use std::task::{Context, Poll, Waker};
    use std::time::{Duration, Instant};

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use executor_core::LocalExecutor;
    use executor_core::async_executor::AsyncLocalExecutor;
    use hydrolysis::MacSystemWebViewController;
    use libtest_mimic::Trial;
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSRunLoop};
    use serde_json::Value;
    use tiny_http::{Header, Response, Server};
    use waterui_signal::MainThreadBound;
    use waterui_webview::{
        BackendEvent, BridgeOrigins, IntoJsReply, JsReply, Json, OriginPolicy, ScriptInjectionTime,
        ScriptMessageHandler, Url, UserScript, WatcherGuard, WebViewConfig, WebViewController as _,
        WebViewEvent, WebViewHandle,
    };

    /// How long one wait may take before a scenario gives up.
    ///
    /// Generous on purpose: `WebKit` spawns a web process and a network process
    /// before the first byte of the page is parsed, and CI runners are slower
    /// than they look.
    const TIMEOUT: Duration = Duration::from_secs(60);

    /// The bound the whole mirrored-state conformance scenario gets.
    ///
    /// The case walks several real navigations across two server origins —
    /// each a full load cycle through `WebKit`'s web and network processes —
    /// so its bound covers the scenario, not the single engine wait
    /// [`TIMEOUT`] gives.
    const CONFORMANCE_TIMEOUT: Duration = Duration::from_secs(180);

    /// `2^53 + 1`: the smallest integer a JavaScript number cannot hold.
    const UNREPRESENTABLE: u64 = 9_007_199_254_740_993;

    /// An integer a JavaScript number holds exactly, which must stay an
    /// ordinary number rather than being tagged along with the one above.
    const REPRESENTABLE: u64 = 42;

    // The pages belong to this backend's real-engine suite and exercise the
    // shared public webview bridge contract without reaching into another repo.
    const FIRST_HTML: &str = include_str!("pages/first.html");
    const SECOND_HTML: &str = include_str!("pages/second.html");
    const CHECKS_JS: &str = include_str!("pages/checks.js");
    const STATE_SEED_JS: &str = include_str!("pages/state_seed.js");

    /// The document the `file:` case loads. Inline and minimal, so nothing
    /// but the bridge is under test — and so no sibling file is needed for a
    /// page whose whole job is to be a local document.
    const LOCAL_HTML: &str = "<!doctype html><title>local</title>";

    /// The local executor the page's handler replies are spawned onto.
    ///
    /// The engine answers a `waterui.invoke` by spawning the handler's future
    /// with `executor_core::spawn_local` and evaluating the reply script when
    /// it resolves, so a run that never ticks a local executor would leave
    /// every call pending forever.
    #[derive(Clone, Debug)]
    struct TestExecutor(Rc<AsyncLocalExecutor<'static>>);

    impl LocalExecutor for TestExecutor {
        type Task<T: 'static> = <AsyncLocalExecutor<'static> as LocalExecutor>::Task<T>;

        fn spawn_local<Fut>(&self, future: Fut) -> Self::Task<Fut::Output>
        where
            Fut: Future + 'static,
        {
            self.0.spawn_local(future)
        }
    }

    /// One `WKWebView`, and the server its pages are loaded from.
    struct RealEngine<H: WebViewHandle> {
        server: Server,
        base: String,
        handle: H,
        executor: TestExecutor,
        events: Rc<RefCell<Vec<BackendEvent>>>,
        reports: Rc<RefCell<Vec<Value>>>,
        echoed: Rc<RefCell<Option<Value>>>,
        /// Dropping this unsubscribes, and every wait below is on an event.
        _events: WatcherGuard,
    }

    /// Wraps a synchronous answer in the asynchronous shape every handler has.
    fn handler(
        answer: impl Fn(&[u8]) -> Result<JsReply, String> + 'static,
    ) -> Box<ScriptMessageHandler> {
        Box::new(move |payload: &[u8]| {
            let reply = answer(payload);
            Box::pin(async move { reply })
        })
    }

    /// A hosted leaf mounts its content once when its node is built, keeps
    /// it across frames, and unmounts it the moment the node retires — while
    /// the window lives on, not when the runtime goes away.
    fn hosted_node_mounts_once_and_unmounts_when_retired() {
        use hydrolysis::{
            FontFamilyResolution, HostedContent, HostedObject, HostedOcclusion, HostedView,
            SemanticRuntime,
        };
        use nami::{Binding, Computed};
        use objc2::{MainThreadMarker, rc::Retained};
        use objc2_app_kit::NSView;
        use waterui_core::{AnyView, Dynamic, Environment, Native, handler::AnyViewBuilder};

        #[derive(Clone)]
        struct Probe {
            view: Retained<NSView>,
            mounts: Rc<Cell<usize>>,
            unmounts: Rc<Cell<usize>>,
            focus: Binding<bool>,
        }

        impl HostedContent for Probe {
            fn mount(&self, _occlusion: HostedOcclusion) -> HostedObject {
                self.mounts.set(self.mounts.get() + 1);
                cherenkov_gpu::interop::apple::HostedView::new(
                    self.view.clone(),
                    MainThreadMarker::new().expect("main thread"),
                )
            }

            fn unmount(&self) {
                self.unmounts.set(self.unmounts.get() + 1);
                self.view.removeFromSuperview();
            }

            fn focused(&self) -> Computed<bool> {
                self.focus.clone().into()
            }

            fn request_focus(&self) {
                self.focus.set(true);
            }
        }

        let mounts = Rc::new(Cell::new(0));
        let unmounts = Rc::new(Cell::new(0));
        let probe = Probe {
            view: NSView::new(MainThreadMarker::new().expect("main thread")),
            mounts: Rc::clone(&mounts),
            unmounts: Rc::clone(&unmounts),
            focus: Binding::bool(false),
        };
        let shown = Binding::bool(true);
        let watched = shown.clone();
        let mut runtime = SemanticRuntime::new(
            Environment::new(),
            AnyViewBuilder::<AnyView>::new(move || {
                let probe = probe.clone();
                AnyView::new(Dynamic::watch(watched.clone(), move |shown: bool| {
                    if shown {
                        AnyView::new(Native::new(HostedView::new(probe.clone())))
                    } else {
                        AnyView::new(())
                    }
                }))
            }),
            320,
            240,
            FontFamilyResolution::Strict,
        );
        for _ in 0..3 {
            runtime.pump();
        }
        assert_eq!(mounts.get(), 1, "frames reuse the mounted object");
        assert_eq!(unmounts.get(), 0, "a live node stays mounted");

        shown.set(false);
        runtime.pump();
        assert_eq!(unmounts.get(), 1, "retiring the node unmounts its content");
        assert_eq!(mounts.get(), 1, "retirement mounts nothing");

        shown.set(true);
        runtime.pump();
        assert_eq!(mounts.get(), 2, "a new node mounts the content again");
        drop(runtime);
        assert_eq!(unmounts.get(), 2, "closing the window retires the node");
    }

    /// Starts the server, opens one web view and wires the shared contract,
    /// under the default policy an opened view resolves to: the origin it was
    /// opened at, which is the local server. This is the policy under which
    /// the bridge admits the pages below and refuses everything else.
    fn start(executor: &TestExecutor) -> RealEngine<impl WebViewHandle + use<>> {
        start_with(executor, &|initial| {
            OriginPolicy::new(BridgeOrigins::Initial, initial)
        })
    }

    /// [`start`] under the admission policy `origins` resolves from the local
    /// server's address.
    fn start_with(
        executor: &TestExecutor,
        origins: &dyn Fn(&Url) -> OriginPolicy,
    ) -> RealEngine<impl WebViewHandle + use<>> {
        let server = Server::http("127.0.0.1:0").expect("bind the local page server");
        let address = server
            .server_addr()
            .to_ip()
            .expect("the local page server listens on a TCP port");
        let base = format!("http://{address}");
        let initial: Url = base
            .parse()
            .expect("the local page server address is a URL");

        // Exactly what the renderer gets: a genuine WKWebView behind the
        // shared handle contract, created with its admission rules and
        // scripts.
        let handle = MacSystemWebViewController
            .open(
                WebViewConfig::default()
                    .with_bridge_origins(origins(&initial))
                    .with_scripts(vec![UserScript::new(
                        "waterui:test-state-seed",
                        STATE_SEED_JS,
                        ScriptInjectionTime::DocumentStart,
                    )]),
            )
            .expect("the real-engine suite opens its view on the main thread");

        let events = Rc::new(RefCell::new(Vec::new()));
        let guard = handle.watch({
            let events = Rc::clone(&events);
            move |event| events.borrow_mut().push(event)
        });

        let reports = Rc::new(RefCell::new(Vec::new()));
        let echoed = Rc::new(RefCell::new(None));

        handle.add_handler(
            "greet",
            handler(|payload| {
                let request: Value =
                    serde_json::from_slice(payload).map_err(|error| error.to_string())?;
                let name = request
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| String::from("greet payload has no `name` string"))?;
                format!("Hi {name}").into_js_reply()
            }),
        );
        handle.add_handler(
            "largest-id",
            handler(|_| Json(UNREPRESENTABLE).into_js_reply()),
        );
        handle.add_handler("small-id", handler(|_| Json(REPRESENTABLE).into_js_reply()));
        handle.add_handler("echo-id", {
            let echoed = Rc::clone(&echoed);
            handler(move |payload| {
                let request: Value =
                    serde_json::from_slice(payload).map_err(|error| error.to_string())?;
                echoed.replace(Some(request));
                String::from_utf8(payload.to_vec())
                    .map_err(|error| error.to_string())?
                    .into_js_reply()
            })
        });
        handle.add_handler("report", {
            let reports = Rc::clone(&reports);
            handler(move |payload| {
                let record: Value =
                    serde_json::from_slice(payload).map_err(|error| error.to_string())?;
                reports.borrow_mut().push(record);
                ().into_js_reply()
            })
        });

        RealEngine {
            server,
            base,
            handle,
            executor: executor.clone(),
            events,
            reports,
            echoed,
            _events: guard,
        }
    }

    /// One turn of the main run loop.
    ///
    /// `WKWebView`'s delegate callbacks — and the main-queue work the
    /// executor's tasks can land on — only advance while the run loop is
    /// pumped, so every wait in the suite goes through here.
    fn pump_main_run_loop() {
        let deadline = NSDate::dateWithTimeIntervalSinceNow(0.02);
        // SAFETY: the main run loop is pumped from the main thread, which
        // `main` below is.
        unsafe {
            NSRunLoop::currentRunLoop().runMode_beforeDate(NSDefaultRunLoopMode, &deadline);
        }
    }

    impl<H: WebViewHandle> RealEngine<H> {
        /// Answers whatever the engine has asked for, without blocking on it.
        fn serve(&self) {
            while let Some(request) = self
                .server
                .try_recv()
                .expect("the local page server stopped accepting requests")
            {
                let served = match request.url() {
                    "/first" => Some((FIRST_HTML, "text/html; charset=utf-8")),
                    "/second" => Some((SECOND_HTML, "text/html; charset=utf-8")),
                    "/checks.js" => Some((CHECKS_JS, "text/javascript; charset=utf-8")),
                    // Engines ask for things nobody linked, a favicon above
                    // all. Saying so is the correct answer, not a failure.
                    _ => None,
                };
                let response = match served {
                    Some((body, content_type)) => {
                        let header =
                            Header::from_bytes(&b"Content-Type"[..], content_type.as_bytes())
                                .expect("a static content type is a valid header");
                        Response::from_string(body).with_header(header)
                    }
                    None => Response::from_string(String::new()).with_status_code(404),
                };
                request
                    .respond(response)
                    .expect("the engine closed the connection before its page arrived");
            }
        }

        /// One turn of everything this run drives: the page server, `WebKit`'s
        /// delegate callbacks on the main run loop, and the handler executor.
        fn step(&self) {
            self.serve();
            pump_main_run_loop();
            while self.executor.0.try_tick() {}
        }

        /// Spins until `ready` answers, failing loudly on a load error or a
        /// timeout.
        fn wait_for<T>(&self, what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
            let deadline = Instant::now() + TIMEOUT;
            loop {
                if let Some(value) = ready() {
                    return value;
                }
                self.assert_no_load_error();
                assert!(
                    Instant::now() < deadline,
                    "timed out after {TIMEOUT:?} waiting for {what}"
                );
                self.step();
            }
        }

        /// Drives one of the handle's futures to completion on this loop.
        fn block_on<F: Future>(&self, future: F) -> F::Output {
            let mut future = pin!(future);
            let mut context = Context::from_waker(Waker::noop());
            self.wait_for("an engine call to answer", || {
                match future.as_mut().poll(&mut context) {
                    Poll::Ready(value) => Some(value),
                    Poll::Pending => None,
                }
            })
        }

        fn assert_no_load_error(&self) {
            for event in self.events.borrow().iter() {
                assert!(
                    !matches!(event, BackendEvent::Event(WebViewEvent::Error(_))),
                    "the engine reported a load failure: {event:?}"
                );
            }
        }

        fn url(&self, path: &str) -> Url {
            format!("{}{path}", self.base)
                .parse()
                .expect("the local page server address is a URL")
        }

        fn loads(&self) -> usize {
            self.events
                .borrow()
                .iter()
                .filter(|event| matches!(event, BackendEvent::Event(WebViewEvent::Loaded)))
                .count()
        }

        /// Navigates and waits for the page to finish loading.
        fn navigate(&self, what: &str, act: impl FnOnce()) {
            let loads = self.loads();
            act();
            self.wait_for(what, || (self.loads() > loads).then_some(()));
        }

        /// Loads `path` and returns the record its script sent back.
        fn open(&self, path: &str) -> Value {
            let reported = self.reports.borrow().len();
            self.navigate(path, || self.handle.go_to(&self.url(path)));
            let record = self.wait_for(&format!("{path} to report over the bridge"), || {
                self.reports.borrow().get(reported).cloned()
            });
            if let Some(failure) = record.get("failure") {
                panic!("the page's checks raised {failure}");
            }
            record
        }

        /// What the engine says the current document's URL is.
        fn location(&self) -> String {
            let href = self
                .block_on(self.handle.run_javascript("location.href"))
                .expect("location.href evaluates");
            // The raw path answers JSON, so the URL arrives as a quoted string.
            serde_json::from_str(&href).unwrap_or_else(|error| {
                panic!("location.href answered {href}, not a string: {error}")
            })
        }

        /// The `typeof` of every global the document-start scripts install —
        /// `waterui`, the `__wateruiEval` wrapper and the `__wateruiState`
        /// store — evaluated in the document currently loaded. The probe goes
        /// through `evaluateJavaScript`, so the answer does not depend on the
        /// bridge it reports on.
        fn bridge_globals(&self) -> Vec<String> {
            let globals = self
                .block_on(self.handle.run_javascript(
                    "[typeof waterui, typeof __wateruiEval, typeof __wateruiState]",
                ))
                .expect("the bridge globals probe evaluates");
            serde_json::from_str(&globals).unwrap_or_else(|error| {
                panic!("the bridge globals probe answered {globals}, not a string array: {error}")
            })
        }

        /// A `greet` through the bridge.
        ///
        /// The page reaches the handler only when message authentication
        /// admits the origin the engine reports for its frame, so a reply
        /// proves the admission check and `allows_origin` agree — not merely
        /// that the scripts ran in a document whose messages are refused.
        fn greet(&self) -> String {
            self.block_on(
                self.handle
                    .call_async_javascript(r#"return waterui.invoke("greet", {name: "Lexo"});"#),
            )
            .expect("a bridge invoke settles")
            .to_string()
        }
    }

    /// Reads one field of the page's record, saying what was there when it is
    /// missing or the wrong shape.
    fn field<'a>(record: &'a Value, name: &str) -> &'a Value {
        record
            .get(name)
            .unwrap_or_else(|| panic!("the page recorded no `{name}`; it recorded {record}"))
    }

    fn text<'a>(record: &'a Value, name: &str) -> &'a str {
        field(record, name)
            .as_str()
            .unwrap_or_else(|| panic!("the page's `{name}` is not text; it recorded {record}"))
    }

    fn navigation_reaches_each_url_and_history_moves_both_ways(executor: &TestExecutor) {
        let engine = start(executor);

        let first = engine.open("/first");
        assert_eq!(text(&first, "page"), "first");
        assert_eq!(text(&first, "location"), engine.url("/first").as_str());
        assert_eq!(engine.location(), engine.url("/first").as_str());
        assert!(
            !engine.handle.can_go_back(),
            "the first document in a page's history has nothing behind it"
        );

        let second = engine.open("/second");
        assert_eq!(text(&second, "page"), "second");
        assert_eq!(engine.location(), engine.url("/second").as_str());
        assert!(engine.handle.can_go_back());
        assert!(!engine.handle.can_go_forward());

        engine.navigate("the engine to go back", || engine.handle.go_back());
        assert_eq!(engine.location(), engine.url("/first").as_str());
        assert!(engine.handle.can_go_forward());

        engine.navigate("the engine to go forward", || engine.handle.go_forward());
        assert_eq!(engine.location(), engine.url("/second").as_str());
        assert!(!engine.handle.can_go_forward());
    }

    /// The reply a handler returns has to arrive as the value it returned, not
    /// as the base64 of its JSON.
    fn a_handler_reply_reaches_the_page_as_its_value(executor: &TestExecutor) {
        let engine = start(executor);
        let record = engine.open("/first");

        assert_eq!(text(&record, "greetingType"), "string");
        assert_eq!(text(&record, "greeting"), "Hi Lexo");
        assert_ne!(
            text(&record, "greeting"),
            STANDARD.encode(br#""Hi Lexo""#),
            "the reply reached the page as the base64 of its JSON"
        );
    }

    /// `waterui.invoke`, `waterui.state` and `waterui.watch` have to exist in
    /// the page, and a seeded key has to read back.
    fn the_page_can_reach_the_whole_waterui_object(executor: &TestExecutor) {
        let engine = start(executor);
        let record = engine.open("/first");

        assert_eq!(text(&record, "invokeType"), "function");
        assert_eq!(text(&record, "stateType"), "object");
        assert_eq!(text(&record, "watchType"), "function");
        assert_eq!(text(&record, "stateTheme"), "dark");
        assert_eq!(
            text(&record, "watchResultType"),
            "function",
            "watching a key answers with the function that stops watching it"
        );
    }

    /// Integers past 2^53 have to survive the crossing in both directions.
    fn integers_beyond_two_to_the_fifty_third_cross_intact(executor: &TestExecutor) {
        let engine = start(executor);
        let record = engine.open("/first");

        // Rust to the page, through a handler reply and through mirrored state.
        assert_eq!(text(&record, "largeType"), "bigint");
        assert_eq!(text(&record, "largeText"), UNREPRESENTABLE.to_string());
        assert_eq!(text(&record, "stateBigType"), "bigint");
        assert_eq!(text(&record, "stateBigText"), UNREPRESENTABLE.to_string());

        // A value a double does hold stays an ordinary number.
        assert_eq!(text(&record, "smallType"), "number");
        assert_eq!(field(&record, "smallValue").as_u64(), Some(REPRESENTABLE));

        // The page back to Rust.
        let echoed = engine
            .echoed
            .borrow()
            .clone()
            .expect("the page called the echo handler");
        assert_eq!(
            echoed
                .pointer("/id/__wateruiBigInt")
                .and_then(Value::as_str),
            Some(UNREPRESENTABLE.to_string().as_str()),
            "the page's BigInt reached Rust as {echoed}"
        );
        assert_eq!(
            echoed.pointer("/small").and_then(Value::as_u64),
            Some(REPRESENTABLE)
        );
    }

    /// The typed evaluation entry point has to *await* the shared wrapper.
    ///
    /// `__wateruiEval` is `async`, so the value of the expression is a promise.
    /// An engine API that does not await one hands back the promise object
    /// instead of the JSON envelope it resolves to — which is how every
    /// `eval!`/`exec!` failed while mirrored state silently stopped reaching
    /// the page on every backend that evaluated without awaiting.
    fn typed_evaluation_awaits_the_wrapper(executor: &TestExecutor) {
        let engine = start(executor);
        engine.open("/first");

        let answer =
            engine
                .block_on(engine.handle.call_async_javascript(
                    "return globalThis.__wateruiEval(async () => 6 * 7, []);",
                ))
                .expect("the awaiting evaluation path answers");
        let envelope: Value = serde_json::from_str(&answer).unwrap_or_else(|error| {
            panic!("the wrapper's promise resolved to `{answer}`, not its JSON envelope: {error}")
        });
        assert_eq!(envelope.get("ok"), Some(&Value::Bool(true)), "{envelope}");
        assert_eq!(
            envelope.get("value").and_then(Value::as_u64),
            Some(42),
            "{envelope}"
        );
    }

    /// `run_javascript` answers the JSON encoding of the evaluated value, made
    /// by the page — the shared conformance case on a loaded document.
    fn raw_evaluation_answers_json(executor: &TestExecutor) {
        let engine = start(executor);
        engine.open("/first");
        engine.block_on(waterui_webview::conformance::raw_evaluation_answers_json(
            async |script| engine.handle.run_javascript(script).await,
        ));
    }

    /// Injecting under a key already in use replaces that script.
    ///
    /// A script whose content follows application state is kept current this
    /// way, and an engine that stacks copies instead runs every stale one
    /// ahead of the current one. Each probe script *appends* to an array, so a
    /// stacked pair is visible as two entries where a replaced one leaves
    /// exactly the latest.
    fn a_keyed_injection_replaces_its_predecessor(executor: &TestExecutor) {
        let engine = start(executor);

        let probe = |tag: &str| {
            format!("(globalThis.__wateruiProbe = globalThis.__wateruiProbe || []).push({tag:?});")
        };
        engine.handle.inject_script(
            "waterui:test-probe",
            &probe("stale"),
            ScriptInjectionTime::DocumentStart,
        );
        engine.open("/first");
        engine.handle.inject_script(
            "waterui:test-probe",
            &probe("current"),
            ScriptInjectionTime::DocumentStart,
        );
        engine.open("/second");

        let recorded = engine
            .block_on(engine.handle.run_javascript("globalThis.__wateruiProbe"))
            .expect("the probe array evaluates");
        let entries: Vec<String> = serde_json::from_str(&recorded)
            .unwrap_or_else(|error| panic!("the probe recorded `{recorded}`: {error}"));
        assert_eq!(
            entries,
            ["current"],
            "a keyed injection must replace its predecessor, not stack behind it"
        );
    }

    /// `BridgeOrigins::LocalFiles` exists for documents loaded from the
    /// filesystem: a `file:` URL parses to a local `Url`, which a web-only
    /// admission filter refuses before the policy can see it — while
    /// `allows_origin` already admits the `file://` origin the engine
    /// reports. The document must get the bridge, and a handler call must
    /// cross it, or the two checks disagree.
    fn a_local_file_document_receives_the_bridge(executor: &TestExecutor) {
        // A directory of this run's own: two runs of the suite at once must
        // not load, rewrite or remove each other's document.
        let directory =
            tempfile::tempdir().expect("a temporary directory for the local test document");
        let path = directory.path().join("local.html");
        fs::write(&path, LOCAL_HTML).expect("the local test document is writable");
        let url: Url = format!("file://{}", path.display())
            .parse()
            .expect("the test document's file URL parses");
        let engine = start_with(executor, &|_| {
            OriginPolicy::new(BridgeOrigins::LocalFiles, &url)
        });
        engine.navigate("the local file document to load", || {
            engine.handle.go_to(&url);
        });
        directory
            .close()
            .expect("the local test document's directory is removable");

        assert_eq!(
            engine.bridge_globals(),
            ["object", "function", "object"],
            "a file: document under BridgeOrigins::LocalFiles must receive the bridge"
        );
        assert_eq!(
            engine.greet(),
            "Hi Lexo",
            "message authentication must admit the file:// origin the document reports"
        );
    }

    /// `BridgeOrigins::Any` is documented as every origin — including
    /// documents with no origin to authenticate, which the same filter
    /// refused. A `data:` document rather than `about:blank`: a fresh view's
    /// first `about:blank` reuses the initial empty document, which runs no
    /// document-start script and would read as a refusal.
    fn an_any_policy_admits_an_opaque_document(executor: &TestExecutor) {
        let page: Url = "data:text/html,admitted"
            .parse()
            .expect("a data: document URL parses");
        let engine = start_with(executor, &|_| OriginPolicy::new(BridgeOrigins::Any, &page));
        engine.navigate("the data: document to load", || {
            engine.handle.go_to(&page);
        });

        assert_eq!(
            engine.bridge_globals(),
            ["object", "function", "object"],
            "a data: document under BridgeOrigins::Any must receive the bridge"
        );
        assert_eq!(
            engine.greet(),
            "Hi Lexo",
            "message authentication must admit the document under BridgeOrigins::Any"
        );
    }

    /// Mirrored state and bridge replies reach only the documents the
    /// admission policy admits — the shared conformance case on the system
    /// `WKWebView` controller this backend installs.
    ///
    /// The case serves its own pages from its own threads and drives two
    /// views through the controller, so this loop owes it only the main run
    /// loop (the same turn `RealEngine::step` takes) and the executor's
    /// ticks — bounded by [`CONFORMANCE_TIMEOUT`], which covers the whole
    /// multi-navigation scenario rather than one wait.
    fn mirrored_state_reaches_only_admitted_documents(executor: &TestExecutor) {
        let mut future = pin!(
            waterui_webview::conformance::mirrored_state_reaches_only_admitted_documents(
                &MacSystemWebViewController
            )
        );
        let mut context = Context::from_waker(Waker::noop());
        let deadline = Instant::now() + CONFORMANCE_TIMEOUT;
        loop {
            if future.as_mut().poll(&mut context) == Poll::Ready(()) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out after {CONFORMANCE_TIMEOUT:?} waiting for the mirrored-state admission conformance case"
            );
            pump_main_run_loop();
            while executor.0.try_tick() {}
        }
    }

    /// A mounted `WKWebView` records its page load in the capture
    /// `ContentLedger` and settles once the real local HTTP page finishes
    /// loading.
    fn capture_waits_for_real_webview_page_load(executor: &TestExecutor) {
        use hydrolysis::{FontFamilyResolution, SemanticRuntime};
        use waterui::ContentLedger;
        use waterui_core::{AnyView, Environment, handler::AnyViewBuilder};
        use waterui_webview::WebView;

        let server = Server::http("127.0.0.1:0").expect("bind local page server");
        let address = server
            .server_addr()
            .to_ip()
            .expect("local page server listens on a TCP port");
        let url: Url = format!("http://{address}/index.html")
            .parse()
            .expect("local server URL parses");

        let ledger = ContentLedger::new();
        let env = Environment::new().extending(ledger.clone());
        let mut runtime = SemanticRuntime::new(
            env,
            AnyViewBuilder::<AnyView>::new(move || AnyView::new(WebView::open(url.clone()))),
            320,
            240,
            FontFamilyResolution::Strict,
        );
        runtime.pump();
        assert_eq!(
            ledger.outstanding().len(),
            1,
            "mounting WebView must record an owed page load before WKWebView finishes"
        );
        assert_eq!(ledger.outstanding()[0].view(), "WebView");

        let mut settled = pin!(ledger.settled());
        let mut cx = Context::from_waker(Waker::noop());
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Ok(Some(request)) = server.try_recv() {
                let header =
                    Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..])
                        .expect("content-type header");
                let _ = request.respond(Response::from_string(LOCAL_HTML).with_header(header));
            }
            if let Poll::Ready(result) = settled.as_mut().poll(&mut cx) {
                result.expect("real WKWebView page load must settle cleanly");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out after {TIMEOUT:?} waiting for real WKWebView ContentLedger to settle"
            );
            pump_main_run_loop();
            while executor.0.try_tick() {}
        }
        assert_eq!(ledger.outstanding(), []);
        drop(runtime);
    }

    /// A real `WKWebView` load failure fails the capture `ContentLedger`
    /// naming `WebView`.
    fn capture_fails_naming_webview_on_real_load_error(executor: &TestExecutor) {
        use std::net::TcpListener;

        use hydrolysis::{FontFamilyResolution, SemanticRuntime};
        use waterui::ContentLedger;
        use waterui_core::{AnyView, Environment, handler::AnyViewBuilder};
        use waterui_webview::WebView;

        let listener = TcpListener::bind("127.0.0.1:0").expect("allocate unused port");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);
        let url: Url = format!("http://127.0.0.1:{port}/unreachable")
            .parse()
            .expect("unreachable URL parses");

        let ledger = ContentLedger::new();
        let env = Environment::new().extending(ledger.clone());
        let mut runtime = SemanticRuntime::new(
            env,
            AnyViewBuilder::<AnyView>::new(move || AnyView::new(WebView::open(url.clone()))),
            320,
            240,
            FontFamilyResolution::Strict,
        );
        runtime.pump();

        let mut settled = pin!(ledger.settled());
        let mut cx = Context::from_waker(Waker::noop());
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Poll::Ready(result) = settled.as_mut().poll(&mut cx) {
                let failure = result.expect_err("unreachable page must fail the ContentLedger");
                assert_eq!(failure.view(), "WebView");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out after {TIMEOUT:?} waiting for real WKWebView load error"
            );
            pump_main_run_loop();
            while executor.0.try_tick() {}
        }
        drop(runtime);
    }

    /// Unmounting a real `WKWebView` before its page loads releases its owed
    /// ledger entry cleanly without failing the capture.
    fn unmounting_real_webview_releases_owed_page_load(_executor: &TestExecutor) {
        use std::net::TcpListener;

        use hydrolysis::{FontFamilyResolution, SemanticRuntime};
        use nami::Binding;
        use waterui::ContentLedger;
        use waterui_core::{AnyView, Dynamic, Environment, handler::AnyViewBuilder};
        use waterui_webview::WebView;

        // Bind without accepting so the navigation stays pending until unmount.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stalling listener");
        let port = listener.local_addr().expect("local addr").port();
        let url: Url = format!("http://127.0.0.1:{port}/stalled")
            .parse()
            .expect("stalling URL parses");

        let ledger = ContentLedger::new();
        let env = Environment::new().extending(ledger.clone());
        let shown = Binding::bool(true);
        let watched = shown.clone();
        let mut runtime = SemanticRuntime::new(
            env,
            AnyViewBuilder::<AnyView>::new(move || {
                let url = url.clone();
                AnyView::new(Dynamic::watch(watched.clone(), move |shown: bool| {
                    if shown {
                        AnyView::new(WebView::open(url.clone()))
                    } else {
                        AnyView::new(())
                    }
                }))
            }),
            320,
            240,
            FontFamilyResolution::Strict,
        );
        runtime.pump();
        assert_eq!(ledger.outstanding().len(), 1);
        assert_eq!(ledger.outstanding()[0].view(), "WebView");

        shown.set(false);
        runtime.pump();
        assert_eq!(
            ledger.outstanding(),
            [],
            "unmounting WebView must release its owed page load"
        );
        let mut settled = pin!(ledger.settled());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(
            matches!(settled.as_mut().poll(&mut cx), Poll::Ready(Ok(()))),
            "releasing on unmount must settle cleanly without reporting failure"
        );
        drop((runtime, listener));
    }

    /// Creates a hidden offscreen `NSWindow` (never ordered front, never
    /// taking focus) for verifying `AppKit` `NSAccessibility` wiring.
    fn hidden_offscreen_window(
        width: f64,
        height: f64,
    ) -> objc2::rc::Retained<objc2_app_kit::NSWindow> {
        use objc2::{MainThreadMarker, MainThreadOnly as _};
        use objc2_app_kit::{NSApplication, NSBackingStoreType, NSWindow, NSWindowStyleMask};
        use objc2_foundation::{NSPoint, NSRect, NSSize};

        let mtm = MainThreadMarker::new().expect("main thread");
        let _app = NSApplication::sharedApplication(mtm);
        // SAFETY: allocates a hidden offscreen `NSWindow` on the main thread
        // without ever ordering it front or activating the application.
        unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                NSRect::new(
                    NSPoint::new(-10_000.0, -10_000.0),
                    NSSize::new(width, height),
                ),
                NSWindowStyleMask::Titled,
                NSBackingStoreType::Buffered,
                false,
            )
        }
    }

    fn accessibility_children_of(
        object: &objc2::runtime::AnyObject,
    ) -> Vec<objc2::rc::Retained<objc2::runtime::AnyObject>> {
        use objc2::msg_send;
        use objc2::rc::Retained;
        use objc2::runtime::AnyObject;
        use objc2_foundation::NSArray;

        // SAFETY: `accessibilityChildren` is a standard `NSAccessibility`
        // method on live main-thread `NSView` / `NSAccessibilityElement`
        // instances.
        let children: Option<Retained<NSArray<AnyObject>>> =
            unsafe { msg_send![object, accessibilityChildren] };
        children.map_or_else(Vec::new, |array| array.to_vec())
    }

    fn accessibility_children_in_nav_order_of(
        object: &objc2::runtime::AnyObject,
    ) -> Vec<objc2::rc::Retained<objc2::runtime::AnyObject>> {
        use objc2::msg_send;
        use objc2::rc::Retained;
        use objc2::runtime::AnyObject;
        use objc2_foundation::NSArray;

        // SAFETY: `accessibilityChildrenInNavigationOrder` is a standard
        // `NSAccessibility` method on live main-thread elements.
        let children: Option<Retained<NSArray<AnyObject>>> =
            unsafe { msg_send![object, accessibilityChildrenInNavigationOrder] };
        children.map_or_else(Vec::new, |array| array.to_vec())
    }

    fn accessibility_parent_of(
        object: &objc2::runtime::AnyObject,
    ) -> Option<objc2::rc::Retained<objc2::runtime::AnyObject>> {
        use objc2::msg_send;

        // SAFETY: `accessibilityParent` is a standard `NSAccessibility`
        // method on live main-thread elements.
        unsafe { msg_send![object, accessibilityParent] }
    }

    fn accessibility_role_of(object: &objc2::runtime::AnyObject) -> Option<String> {
        use objc2::msg_send;
        use objc2::rc::Retained;
        use objc2_foundation::NSString;

        // SAFETY: `accessibilityRole` is a standard `NSAccessibility` method
        // on live main-thread elements.
        let role: Option<Retained<NSString>> = unsafe { msg_send![object, accessibilityRole] };
        role.map(|role| role.to_string())
    }

    fn accessibility_title_of(object: &objc2::runtime::AnyObject) -> Option<String> {
        use objc2::msg_send;
        use objc2::rc::Retained;
        use objc2_foundation::NSString;

        // SAFETY: `accessibilityTitle` is a standard `NSAccessibility` method
        // on live main-thread elements.
        let title: Option<Retained<NSString>> = unsafe { msg_send![object, accessibilityTitle] };
        title.map(|title| title.to_string())
    }

    fn pump_single_hosted_webview<V: waterui_core::View + 'static>(
        wrap: impl Fn(hydrolysis::HostedView) -> V + 'static,
    ) -> accesskit::TreeUpdate {
        use hydrolysis::{FontFamilyResolution, HostedView, SemanticRuntime};
        use waterui_core::{AnyView, Environment, handler::AnyViewBuilder};

        let handle = MacSystemWebViewController
            .open(WebViewConfig::default())
            .expect("open WKWebView on main thread");
        let mut runtime = SemanticRuntime::new(
            Environment::new(),
            AnyViewBuilder::<AnyView>::new(move || {
                AnyView::new(wrap(HostedView::new(handle.clone())))
            }),
            320,
            240,
            FontFamilyResolution::Strict,
        );
        runtime
            .pump()
            .into_tree_update()
            .expect("hosted webview emits an accessibility tree")
    }

    /// A hosted `WKWebView` emits `Role::Group` (never `Role::Image`), honors
    /// `.a11y_role`, `.a11y_label`, `.a11y_id`, `.a11y_hidden`, and
    /// suppresses delegation under `.a11y_children(ExcludeDescendants)`.
    fn hosted_wkwebview_emits_group_role_and_honors_modifiers(_executor: &TestExecutor) {
        use accesskit::{Action, Role};
        use waterui::ViewExt as _;
        use waterui::accessibility::{AccessibilityChildren, AccessibilityRole};
        use waterui_core::Native;

        // 1. Default modifiers: Group role, focusable, carries delegation token.
        let default_tree = pump_single_hosted_webview(Native::new);
        let hosted_nodes: Vec<_> = default_tree
            .nodes
            .iter()
            .filter(|(_, node)| node.role() != Role::Window)
            .collect();
        assert_eq!(hosted_nodes.len(), 1);
        let (_, node) = hosted_nodes[0];
        assert_eq!(node.role(), Role::Group);
        assert_ne!(node.role(), Role::Image);
        assert!(node.supports_action(Action::Focus));
        assert!(
            node.html_id().is_some(),
            "macOS hosted WKWebView node must carry a delegation routing token"
        );

        // 2. Explicit role, label, and automation identifier stay intact.
        let configured_tree = pump_single_hosted_webview(|hosted| {
            Native::new(hosted)
                .a11y_role(AccessibilityRole::Main)
                .a11y_label("Docs Page")
                .a11y_id("docs-webview")
        });
        let (_, node) = configured_tree
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Main)
            .expect("explicit role override must win over default Group role");
        assert_eq!(node.label(), Some("Docs Page"));
        assert_eq!(node.author_id(), Some("docs-webview"));
        assert!(node.html_id().is_some());

        // 3. `ExcludeDescendants` suppresses child delegation while keeping the Group node.
        let excluded_tree = pump_single_hosted_webview(|hosted| {
            Native::new(hosted).a11y_children(AccessibilityChildren::ExcludeDescendants)
        });
        let (_, node) = excluded_tree
            .nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Group)
            .expect("excluded hosted webview still emits a Group node");
        assert!(
            node.html_id().is_none(),
            "ExcludeDescendants must not attach a hosted child delegation token"
        );

        // 4. `.a11y_hidden(true)` suppresses the hosted node altogether.
        let hidden_tree =
            pump_single_hosted_webview(|hosted| Native::new(hosted).a11y_hidden(true));
        assert!(
            hidden_tree
                .nodes
                .iter()
                .all(|(_, node)| node.role() == Role::Window),
            "a11y_hidden(true) must omit the hosted node"
        );
    }

    fn assign_hosted_sibling_bounds(update: &mut accesskit::TreeUpdate, scale: f64) {
        use accesskit::{Rect, Role};

        for (_, node) in &mut update.nodes {
            match (node.role(), node.label()) {
                (Role::Window, _) => {
                    node.set_bounds(Rect::new(0.0, 0.0, 320.0 * scale, 240.0 * scale));
                }
                (Role::Button, Some("Before")) => {
                    node.set_bounds(Rect::new(0.0, 0.0, 320.0 * scale, 40.0 * scale));
                }
                (Role::Group, Some("Embedded Page")) => {
                    node.set_bounds(Rect::new(0.0, 40.0 * scale, 320.0 * scale, 200.0 * scale));
                }
                (Role::Button, Some("After")) => {
                    node.set_bounds(Rect::new(0.0, 200.0 * scale, 320.0 * scale, 240.0 * scale));
                }
                _ => {}
            }
        }
    }

    fn load_inline_html(handle: &hydrolysis::MacSystemWebViewHandle, html: &str) {
        let server = Server::http("127.0.0.1:0").expect("bind local page server");
        let address = server
            .server_addr()
            .to_ip()
            .expect("local page server listens on TCP");
        let page_url: Url = format!("http://{address}/page")
            .parse()
            .expect("local server URL parses");
        let loaded = Rc::new(Cell::new(false));
        let _guard = handle.watch({
            let loaded = Rc::clone(&loaded);
            move |event| {
                if matches!(event, BackendEvent::Event(WebViewEvent::Loaded)) {
                    loaded.set(true);
                }
            }
        });
        handle.go_to(&page_url);
        let deadline = Instant::now() + TIMEOUT;
        while !loaded.get() {
            if let Ok(Some(request)) = server.try_recv() {
                let header =
                    Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..])
                        .expect("content-type header");
                let _ = request.respond(Response::from_string(html).with_header(header));
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for WKWebView accessibility test page to load"
            );
            pump_main_run_loop();
        }
    }

    fn assert_hosted_hit_test_delegates(
        window: &objc2_app_kit::NSWindow,
        content_view: &objc2_app_kit::NSView,
        before_node: &objc2::rc::Retained<objc2::runtime::AnyObject>,
        hosted_node: &objc2::rc::Retained<objc2::runtime::AnyObject>,
    ) {
        use objc2::msg_send;
        use objc2::rc::Retained;
        use objc2::runtime::AnyObject;
        use objc2_foundation::NSPoint;

        let before_screen = window.convertPointToScreen(
            content_view.convertPoint_toView(NSPoint::new(160.0, 220.0), None),
        );
        // SAFETY: `accessibilityHitTest:` takes screen coordinates on the main thread.
        let before_hit: Option<Retained<AnyObject>> =
            unsafe { msg_send![content_view, accessibilityHitTest: before_screen] };
        assert_eq!(
            Retained::as_ptr(&before_hit.expect("Before button hit")),
            Retained::as_ptr(before_node),
        );

        let web_screen = window.convertPointToScreen(
            content_view.convertPoint_toView(NSPoint::new(160.0, 120.0), None),
        );
        // SAFETY: `accessibilityHitTest:` takes screen coordinates on the main thread.
        let web_hit: Option<Retained<AnyObject>> =
            unsafe { msg_send![content_view, accessibilityHitTest: web_screen] };
        assert_ne!(
            Retained::as_ptr(&web_hit.expect("hosted WebView hit")),
            Retained::as_ptr(hosted_node),
        );
    }

    fn mount_hosted_siblings(
        handle: &hydrolysis::MacSystemWebViewHandle,
        label: &'static str,
    ) -> (hydrolysis::SemanticRuntime, accesskit::TreeUpdate) {
        use hydrolysis::{FontFamilyResolution, HostedView, SemanticRuntime};
        use waterui::ViewExt as _;
        use waterui::component::{button, vstack};
        use waterui_core::{AnyView, Environment, Native, handler::AnyViewBuilder};

        let runtime_handle = handle.clone();
        let mut runtime = SemanticRuntime::new(
            Environment::new(),
            AnyViewBuilder::<AnyView>::new(move || {
                let handle = runtime_handle.clone();
                AnyView::new(vstack((
                    button("Before").action(|| {}),
                    Native::new(HostedView::new(handle)).a11y_label(label),
                    button("After").action(|| {}),
                )))
            }),
            320,
            240,
            FontFamilyResolution::Strict,
        );
        let update = runtime
            .pump()
            .into_tree_update()
            .expect("mounted tree emits an accessibility update");
        (runtime, update)
    }

    /// Through `MacosSubclassingAdapter`, the AccessKit node for a hosted
    /// `WKWebView` delegates its children to the `WKWebView` (exposing `WebKit`'s
    /// remote accessibility subtree), wires `accessibilityParent` back to the
    /// AccessKit node so `VoiceOver` walks back out to Hydrolysis siblings, masks
    /// the internal routing token, delegates `accessibilityHitTest:`, and
    /// cleans up on unmount.
    fn hosted_wkwebview_accessibility_delegates_children_parent_and_hit_test(
        _executor: &TestExecutor,
    ) {
        use hydrolysis::{HostedContent as _, HostedView};
        use objc2::msg_send;
        use objc2::rc::Retained;
        use objc2_foundation::{NSPoint, NSRect, NSSize, NSString, ns_string};

        let handle = MacSystemWebViewController
            .open(WebViewConfig::default())
            .expect("open WKWebView on main thread");
        let (runtime, mut update) = mount_hosted_siblings(&handle, "Embedded Page");

        let window = hidden_offscreen_window(320.0, 240.0);
        let content_view = window.contentView().expect("NSWindow has a contentView");
        assign_hosted_sibling_bounds(&mut update, window.backingScaleFactor());

        let wk_web_view = handle
            .accessibility_element()
            .expect("MacSystemWebViewHandle exposes its WKWebView as accessibility_element");
        // SAFETY: `superview` is read on the main thread on the mounted `WKWebView`.
        let port = unsafe { wk_web_view.superview() }
            .expect("mounted WKWebView lives inside its WebPort superview");
        port.setFrame(NSRect::new(
            NSPoint::new(0.0, 40.0),
            NSSize::new(320.0, 160.0),
        ));
        content_view.addSubview(&port);

        let _adapter = HostedView::attach_macos_test_accessibility_adapter(&content_view, update);

        load_inline_html(
            &handle,
            "<!doctype html><html><body><h1>Page Heading</h1><a href=\"https://example.com\">Docs Link</a><input type=\"text\" aria-label=\"Search\"></body></html>",
        );

        let root_children = accessibility_children_of(&content_view);
        assert_eq!(root_children.len(), 1);
        let root_node = &root_children[0];
        let siblings = accessibility_children_of(root_node);
        assert_eq!(siblings.len(), 3);
        let (before_node, hosted_node, after_node) = (&siblings[0], &siblings[1], &siblings[2]);

        assert_eq!(
            accessibility_title_of(before_node).as_deref(),
            Some("Before")
        );
        assert_eq!(
            accessibility_title_of(hosted_node).as_deref(),
            Some("Embedded Page")
        );
        assert_eq!(accessibility_title_of(after_node).as_deref(), Some("After"));
        assert_eq!(
            accessibility_role_of(hosted_node).as_deref(),
            Some("AXGroup")
        );

        // SAFETY: `accessibilityAttributeValue:` is implemented on `AccessKitNode`.
        let leaked_dom_id: Option<Retained<NSString>> = unsafe {
            msg_send![&**hosted_node, accessibilityAttributeValue: ns_string!("AXDOMIdentifier")]
        };
        assert!(leaked_dom_id.is_none());

        let delegated_children = accessibility_children_of(hosted_node);
        assert_eq!(delegated_children.len(), 1);
        assert_eq!(
            Retained::as_ptr(&delegated_children[0]).cast::<u8>(),
            Retained::as_ptr(&wk_web_view).cast::<u8>(),
        );
        let delegated_nav_children = accessibility_children_in_nav_order_of(hosted_node);
        assert_eq!(delegated_nav_children.len(), 1);
        assert_eq!(
            Retained::as_ptr(&delegated_nav_children[0]).cast::<u8>(),
            Retained::as_ptr(&wk_web_view).cast::<u8>(),
        );

        let ax_deadline = Instant::now() + Duration::from_secs(10);
        let mut web_children = accessibility_children_of(&wk_web_view);
        while web_children.is_empty() && Instant::now() < ax_deadline {
            pump_main_run_loop();
            web_children = accessibility_children_of(&wk_web_view);
        }
        assert!(!web_children.is_empty());

        let web_parent = accessibility_parent_of(&wk_web_view).expect("WKWebView resolves parent");
        assert_eq!(Retained::as_ptr(&web_parent), Retained::as_ptr(hosted_node));
        let hosted_parent =
            accessibility_parent_of(hosted_node).expect("hosted node reports parent");
        assert_eq!(
            Retained::as_ptr(&hosted_parent),
            Retained::as_ptr(root_node)
        );

        assert_hosted_hit_test_delegates(&window, &content_view, before_node, hosted_node);

        drop(runtime);
        let parent_after_unmount = accessibility_parent_of(&wk_web_view);
        assert!(
            parent_after_unmount
                .as_ref()
                .is_none_or(|parent| Retained::as_ptr(parent) != Retained::as_ptr(hosted_node)),
        );
    }

    /// Even when an assistive technology enters a focused `WKWebView` directly
    /// and queries `accessibilityParent` before ever walking top-down through
    /// `AccessKitNode::accessibilityChildren`, `WebPort` resolves the hosted
    /// `AccessKitNode` bottom-up so `VoiceOver` still walks out to Hydrolysis
    /// siblings.
    fn hosted_wkwebview_resolves_parent_bottom_up_before_top_down_walk(_executor: &TestExecutor) {
        use hydrolysis::{FontFamilyResolution, HostedContent as _, HostedView, SemanticRuntime};
        use objc2::rc::Retained;
        use objc2_foundation::{NSPoint, NSRect, NSSize};
        use waterui::ViewExt as _;
        use waterui::component::{button, vstack};
        use waterui_core::{AnyView, Environment, Native, handler::AnyViewBuilder};

        let handle = MacSystemWebViewController
            .open(WebViewConfig::default())
            .expect("open WKWebView on main thread");
        let runtime_handle = handle.clone();
        let mut runtime = SemanticRuntime::new(
            Environment::new(),
            AnyViewBuilder::<AnyView>::new(move || {
                let handle = runtime_handle.clone();
                AnyView::new(vstack((
                    button("Before").action(|| {}),
                    Native::new(HostedView::new(handle)).a11y_label("Direct Focus Page"),
                    button("After").action(|| {}),
                )))
            }),
            320,
            240,
            FontFamilyResolution::Strict,
        );
        let update = runtime
            .pump()
            .into_tree_update()
            .expect("mounted tree emits an accessibility update");

        let window = hidden_offscreen_window(320.0, 240.0);
        let content_view = window.contentView().expect("NSWindow has a contentView");
        let wk_web_view = handle
            .accessibility_element()
            .expect("MacSystemWebViewHandle exposes its WKWebView");
        // SAFETY: `superview` is read on the main thread on the mounted `WKWebView`.
        let port = unsafe { wk_web_view.superview() }.expect("WKWebView lives inside WebPort");
        port.setFrame(NSRect::new(
            NSPoint::new(0.0, 40.0),
            NSSize::new(320.0, 160.0),
        ));
        content_view.addSubview(&port);

        let _adapter = HostedView::attach_macos_test_accessibility_adapter(&content_view, update);

        // Query `accessibilityParent` on `WKWebView` BEFORE any top-down walk.
        let resolved_parent = accessibility_parent_of(&wk_web_view)
            .expect("WKWebView must resolve its AccessKit parent bottom-up");
        assert_eq!(
            accessibility_role_of(&resolved_parent).as_deref(),
            Some("AXGroup")
        );
        assert_eq!(
            accessibility_title_of(&resolved_parent).as_deref(),
            Some("Direct Focus Page")
        );

        let root_node = accessibility_parent_of(&resolved_parent)
            .expect("resolved hosted node must link to the AccessKit root");
        let siblings = accessibility_children_of(&root_node);
        assert_eq!(siblings.len(), 3);
        assert_eq!(
            Retained::as_ptr(&siblings[1]),
            Retained::as_ptr(&resolved_parent)
        );
        assert_eq!(
            accessibility_title_of(&siblings[0]).as_deref(),
            Some("Before")
        );
        assert_eq!(
            accessibility_title_of(&siblings[2]).as_deref(),
            Some("After")
        );
        drop(runtime);
    }

    /// A scenario that drives the engine, named by its function.
    macro_rules! engine_scenario {
        ($scenario:ident) => {
            (stringify!($scenario), $scenario as fn(&TestExecutor))
        };
    }

    /// Every scenario, run on the thread that builds the list — `main`'s.
    ///
    /// The engine spawns handler replies onto the thread's local executor,
    /// which is installed once per process, so every engine scenario ticks
    /// that one executor; it stays bound to the main thread it was made on.
    pub fn trials() -> Vec<Trial> {
        let executor = TestExecutor(Rc::new(AsyncLocalExecutor::new()));
        executor_core::init_local_executor(executor.clone());

        let engine_scenarios = [
            engine_scenario!(navigation_reaches_each_url_and_history_moves_both_ways),
            engine_scenario!(a_handler_reply_reaches_the_page_as_its_value),
            engine_scenario!(the_page_can_reach_the_whole_waterui_object),
            engine_scenario!(integers_beyond_two_to_the_fifty_third_cross_intact),
            engine_scenario!(typed_evaluation_awaits_the_wrapper),
            engine_scenario!(raw_evaluation_answers_json),
            engine_scenario!(a_keyed_injection_replaces_its_predecessor),
            engine_scenario!(a_local_file_document_receives_the_bridge),
            engine_scenario!(an_any_policy_admits_an_opaque_document),
            engine_scenario!(mirrored_state_reaches_only_admitted_documents),
            engine_scenario!(capture_waits_for_real_webview_page_load),
            engine_scenario!(capture_fails_naming_webview_on_real_load_error),
            engine_scenario!(unmounting_real_webview_releases_owed_page_load),
            engine_scenario!(hosted_wkwebview_emits_group_role_and_honors_modifiers),
            engine_scenario!(hosted_wkwebview_accessibility_delegates_children_parent_and_hit_test),
            engine_scenario!(hosted_wkwebview_resolves_parent_bottom_up_before_top_down_walk),
        ];

        let hosted = Trial::test(
            stringify!(hosted_node_mounts_once_and_unmounts_when_retired),
            || {
                hosted_node_mounts_once_and_unmounts_when_retired();
                Ok(())
            },
        );
        std::iter::once(hosted)
            .chain(engine_scenarios.into_iter().map(|(name, scenario)| {
                let executor = MainThreadBound::new(executor.clone());
                Trial::test(name, move || {
                    scenario(&executor);
                    Ok(())
                })
            }))
            .collect()
    }
}
