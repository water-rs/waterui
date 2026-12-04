//! Capture [`ContentLedger`] wiring for Hydrolysis `WebView` realizations.
//!
//! Every Hydrolysis engine (`WKWebView`, `<iframe>`, Android `WebView`, CEF,
//! WPE) opens its view through [`WebViewOpen::open_with`]. Attaching the
//! capture watcher through [`WebViewOpen::on_event`] before opening guarantees
//! that fast or synchronous `WillNavigate`, `Loaded`, and `Error` events are
//! never missed, while retaining [`WebViewLoadGuard`] on the mounted render
//! node ensures unmounting releases any pending entry even when a
//! [`WebViewProxy`](waterui_backend_core::webview::WebViewProxy) still holds a
//! clone of the handle.

use std::cell::RefCell;
use std::rc::Rc;

use waterui_backend_core::webview::{
    OpenedWebView, WebView, WebViewController, WebViewEvent, WebViewOpen,
};
use waterui_capture::ContentLedger;
use waterui_capture::content_ledger::OwedContent;
use waterui_core::Environment;

/// Why a web view page load failed, as reported to a capture.
///
/// [`WebViewError`](waterui_backend_core::webview::WebViewError) holds a
/// non-`Send` [`Str`](waterui_core::Str), so the rendered message is owned as
/// a `String` for [`OwedContent::fail`].
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct WebViewLoadError(String);

/// Keeps a mounted [`WebView`]'s owed page load alive for the lifetime of its
/// render node.
///
/// Dropping this guard releases any unresolved [`OwedContent`] cleanly without
/// reporting a load failure.
pub struct WebViewLoadGuard {
    _owed: Rc<RefCell<Option<OwedContent>>>,
}

impl std::fmt::Debug for WebViewLoadGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebViewLoadGuard").finish_non_exhaustive()
    }
}

/// Opens `open` with `controller`, recording its page load in `env`'s
/// [`ContentLedger`] when a capture is active.
///
/// Outside a capture no ledger is installed in `env`, so no watcher is attached
/// and the returned guard is `None`.
pub fn open_webview_with_ledger<C: WebViewController>(
    open: WebViewOpen,
    controller: &C,
    env: &Environment,
) -> Option<(OpenedWebView<C::Handle>, Option<WebViewLoadGuard>)> {
    let Some(initial) = ContentLedger::owe::<WebView>(env, "page load") else {
        return open.open_with(controller, env).map(|opened| (opened, None));
    };

    let slot: Rc<RefCell<Option<OwedContent>>> = Rc::new(RefCell::new(Some(initial)));
    let weak = Rc::downgrade(&slot);
    let ledger_env = env.clone();
    let open = open.on_event(move |event| match event {
        WebViewEvent::WillNavigate { url } => {
            if let Some(slot) = weak.upgrade() {
                // Record the URL-labelled entry before dropping the earlier one
                // so the ledger's pending count never dips to zero mid-load.
                let replacement =
                    ContentLedger::owe::<WebView>(&ledger_env, url.as_str().to_owned());
                *slot.borrow_mut() = replacement;
            }
        }
        WebViewEvent::Loaded => {
            if let Some(slot) = weak.upgrade()
                && let Some(owed) = slot.borrow_mut().take()
            {
                owed.fulfil();
            }
        }
        WebViewEvent::Error(error) => {
            if let Some(slot) = weak.upgrade()
                && let Some(owed) = slot.borrow_mut().take()
            {
                owed.fail(WebViewLoadError(error.to_string()));
            }
        }
        _ => {}
    });

    let Some(opened) = open.open_with(controller, env) else {
        if let Some(owed) = slot.borrow_mut().take() {
            owed.fail(WebViewLoadError(String::from(
                "web view engine failed to open",
            )));
        }
        return None;
    };

    Some((opened, Some(WebViewLoadGuard { _owed: slot })))
}

#[cfg(test)]
pub mod test_support {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use waterui_backend_core::webview::{
        BackendEvent, Url, WatcherGuard, WatcherSet, WebView, WebViewConfig, WebViewController,
        WebViewEvent, WebViewHandle, WebViewOpenError,
    };
    use waterui_core::{Environment, Metadata, Retain, Str, View};

    use super::open_webview_with_ledger;

    type GoToHook = Rc<dyn Fn(&MockWebViewHandle, &Url)>;

    #[derive(Clone, Default)]
    pub struct MockWebViewHandle {
        watchers: WatcherSet<BackendEvent>,
        watcher_count: Rc<Cell<usize>>,
        navigated: Rc<RefCell<Vec<Url>>>,
        on_go_to: Option<GoToHook>,
    }

    impl std::fmt::Debug for MockWebViewHandle {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MockWebViewHandle").finish_non_exhaustive()
        }
    }

    impl MockWebViewHandle {
        pub fn with_on_go_to(on_go_to: impl Fn(&Self, &Url) + 'static) -> Self {
            Self {
                on_go_to: Some(Rc::new(on_go_to)),
                ..Self::default()
            }
        }

        pub fn watcher_count(&self) -> usize {
            self.watcher_count.get()
        }

        pub fn emit(&self, event: WebViewEvent) {
            self.watchers.emit(&BackendEvent::Event(event));
        }
    }

    impl WebViewHandle for MockWebViewHandle {
        fn go_to(&self, url: &Url) {
            self.navigated.borrow_mut().push(url.clone());
            self.emit(WebViewEvent::WillNavigate { url: url.clone() });
            if let Some(hook) = self.on_go_to.as_ref() {
                hook(self, url);
            }
        }

        fn watch(&self, watcher: impl Fn(BackendEvent) + 'static) -> WatcherGuard {
            self.watcher_count.set(self.watcher_count.get() + 1);
            self.watchers.insert(watcher)
        }

        #[cfg(not(target_arch = "wasm32"))]
        fn go_back(&self) {}
        #[cfg(not(target_arch = "wasm32"))]
        fn go_forward(&self) {}
        #[cfg(not(target_arch = "wasm32"))]
        fn can_go_back(&self) -> bool {
            false
        }
        #[cfg(not(target_arch = "wasm32"))]
        fn can_go_forward(&self) -> bool {
            false
        }
        #[cfg(not(target_arch = "wasm32"))]
        fn refresh(&self) {}
        #[cfg(not(target_arch = "wasm32"))]
        fn stop(&self) {}
        #[cfg(not(target_arch = "wasm32"))]
        fn set_redirects_enabled(&self, _enabled: impl waterui_core::Signal<Output = bool>) {}
        #[cfg(not(target_arch = "wasm32"))]
        fn set_user_agent(&self, _user_agent: &str) {}
        #[cfg(not(target_arch = "wasm32"))]
        fn inject_script(
            &self,
            _key: &str,
            _script: &str,
            _time: waterui_backend_core::webview::ScriptInjectionTime,
        ) {
        }
        #[cfg(not(target_arch = "wasm32"))]
        fn add_handler(
            &self,
            _name: &str,
            _handler: Box<waterui_backend_core::webview::ScriptMessageHandler>,
        ) {
        }
        #[cfg(not(target_arch = "wasm32"))]
        fn remove_handler(&self, _name: &str) {}
        #[cfg(not(target_arch = "wasm32"))]
        #[expect(
            clippy::future_not_send,
            reason = "WebViewHandle futures return non-Send Str on the UI thread"
        )]
        fn run_javascript(
            &self,
            _script: &str,
        ) -> impl core::future::Future<Output = Result<Str, Str>> {
            core::future::ready(Ok(Str::new()))
        }
        #[cfg(not(target_arch = "wasm32"))]
        #[expect(
            clippy::future_not_send,
            reason = "WebViewHandle futures return non-Send Str on the UI thread"
        )]
        fn call_async_javascript(
            &self,
            _script: &str,
        ) -> impl core::future::Future<Output = Result<Str, Str>> {
            core::future::ready(Ok(Str::new()))
        }
        #[cfg(not(target_arch = "wasm32"))]
        fn set_cookie(&self, _cookie: waterui_backend_core::webview::Cookie<'static>) {}
        #[cfg(not(target_arch = "wasm32"))]
        fn get_cookies(
            &self,
        ) -> impl core::future::Future<
            Output = Result<
                Vec<waterui_backend_core::webview::Cookie<'static>>,
                waterui_core::Error,
            >,
        > {
            core::future::ready(Ok(Vec::new()))
        }
    }

    pub struct MockController {
        handle: MockWebViewHandle,
        fail_open: bool,
    }

    impl MockController {
        pub fn succeeding() -> (Self, MockWebViewHandle) {
            let handle = MockWebViewHandle::default();
            (Self::with_handle(handle.clone()), handle)
        }

        pub const fn with_handle(handle: MockWebViewHandle) -> Self {
            Self {
                handle,
                fail_open: false,
            }
        }

        pub fn failing() -> Self {
            Self {
                handle: MockWebViewHandle::default(),
                fail_open: true,
            }
        }
    }

    impl WebViewController for MockController {
        type Handle = MockWebViewHandle;

        fn open(&self, _config: WebViewConfig) -> Result<Self::Handle, WebViewOpenError> {
            if self.fail_open {
                Err(WebViewOpenError::Engine(String::from("engine unavailable")))
            } else {
                Ok(self.handle.clone())
            }
        }

        #[cfg(not(target_arch = "wasm32"))]
        fn asset_origin(&self) -> Option<Url> {
            None
        }
    }

    /// Mounts a [`WebView::open`] through [`open_webview_with_ledger`] inside
    /// a [`HydrolysisOffscreenRenderer`](crate::HydrolysisOffscreenRenderer)
    /// capture.
    pub struct MockWebViewLeaf {
        pub url: &'static str,
        pub controller: MockController,
    }

    impl View for MockWebViewLeaf {
        fn body(self, env: &Environment) -> impl View {
            let url: Url = self.url.parse().expect("valid test URL");
            let opened = open_webview_with_ledger(WebView::open(url), &self.controller, env);
            Metadata::new((), Retain::new(opened))
        }
    }
}

#[cfg(test)]
mod tests {
    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};
    use std::time::Duration;

    use waterui_backend_core::webview::{Url, WebView, WebViewError, WebViewEvent};
    use waterui_capture::ContentLedger;
    use waterui_capture::content_ledger::ContentError;
    use waterui_core::{Environment, Str};

    use super::open_webview_with_ledger;
    use super::test_support::MockController;

    fn poll_ready<F: Future>(future: F) -> F::Output {
        let mut future = pin!(future);
        let mut cx = Context::from_waker(Waker::noop());
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("expected future to resolve immediately"),
        }
    }

    #[test]
    fn outside_capture_no_guard_or_watcher_is_attached() {
        let (controller, handle) = MockController::succeeding();
        let url: Url = "https://example.test/page".parse().expect("valid URL");
        let (opened, guard) =
            open_webview_with_ledger(WebView::open(url), &controller, &Environment::new())
                .expect("mock controller opens");
        assert!(guard.is_none(), "no ledger in env means no load guard");
        // Only WebView's own internal state watcher should be registered.
        assert_eq!(handle.watcher_count(), 1);
        drop(opened);
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "the web engine could not open a web view")
    )]
    fn webview_open_failure_fails_capture_naming_webview() {
        let controller = MockController::failing();
        let ledger = ContentLedger::new();
        let env = Environment::new().extending(ledger.clone());
        let url: Url = "https://example.test/unavailable"
            .parse()
            .expect("valid URL");
        assert!(open_webview_with_ledger(WebView::open(url), &controller, &env).is_none());

        let result = poll_ready(ledger.wait(
            Duration::from_secs(1),
            core::future::pending(),
            || core::future::ready(()),
        ));
        let Err(ContentError::Failed(failure)) = result else {
            panic!("engine open failure must fail the ledger: {result:?}");
        };
        assert_eq!(failure.view(), "WebView");
        assert_eq!(failure.detail(), "page load");
    }

    #[test]
    fn unmounting_before_load_releases_owed_entry_even_with_proxy_alive() {
        let (controller, handle) = MockController::succeeding();
        let ledger = ContentLedger::new();
        let env = Environment::new().extending(ledger.clone());
        let url: Url = "https://example.test/unmounted".parse().expect("valid URL");
        let (opened, guard) = open_webview_with_ledger(WebView::open(url), &controller, &env)
            .expect("mock controller opens");
        let proxy = opened.webview().proxy();

        assert_eq!(ledger.outstanding().len(), 1);
        assert_eq!(ledger.outstanding()[0].view(), "WebView");
        assert_eq!(
            ledger.outstanding()[0].detail(),
            "https://example.test/unmounted"
        );

        // Dropping the mounted node's guard releases the owed entry even if a
        // WebViewProxy or handle clone outlives the mounted view.
        drop(guard);
        assert!(
            ledger.outstanding().is_empty(),
            "dropping the mount guard must release the owed entry"
        );
        let result = poll_ready(ledger.wait(
            Duration::from_secs(1),
            core::future::pending(),
            || core::future::ready(()),
        ));
        assert!(
            result.is_ok(),
            "unmounting before load settles must release cleanly without failure: {result:?}"
        );

        // Late events after unmount must be no-ops.
        handle.emit(WebViewEvent::Error(WebViewError::LoadFailed(
            Str::from_static("late error"),
        )));
        let after_late = poll_ready(ledger.wait(
            Duration::from_secs(1),
            core::future::pending(),
            || core::future::ready(()),
        ));
        assert!(after_late.is_ok());
        drop((opened, proxy));
    }
}
