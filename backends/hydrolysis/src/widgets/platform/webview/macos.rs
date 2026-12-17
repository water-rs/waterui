//! The macOS `WKWebView` bridge.
//!
//! # Safety
//!
//! Nearly every `unsafe` here is an Objective-C message send, and they all rest on
//! the same two facts, so the per-site comments state only what is specific to
//! each.
//!
//! * **Receivers are owned and live.** Every object messaged is held in a
//!   `Retained<_>` by this wrapper, or handed to a delegate callback by `WebKit`
//!   itself, which keeps it alive for the duration of that call.
//! * **Everything runs on the main thread.** `WKWebView` and its collaborators are
//!   `MainThreadOnly`; the wrapper is built with a `MainThreadMarker` and `WebKit`
//!   dispatches its delegate callbacks on the main thread.
//!
//! What those two facts do not cover — a raw `msg_send!` whose signature is
//! asserted by hand, or a nullable pointer `WebKit` hands back — is spelled out at
//! the site.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::{NonNull, null_mut};
use std::rc::Rc;

use crate::num_cast::f64_as_f32;
use block2::RcBlock;
use futures::channel::oneshot;
use nami::Signal;
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_foundation::{
    NSArray, NSData, NSDictionary, NSError, NSHTTPCookie, NSHTTPURLResponse, NSInteger,
    NSKeyValueObservingOptions, NSObject, NSObjectNSKeyValueObserverRegistration, NSRect, NSString,
    NSURL, NSURLErrorAppTransportSecurityRequiresSecureConnection, NSURLErrorCancelled,
    NSURLErrorCannotConnectToHost, NSURLErrorCannotFindHost, NSURLErrorClientCertificateRejected,
    NSURLErrorClientCertificateRequired, NSURLErrorDNSLookupFailed, NSURLErrorDomain,
    NSURLErrorNetworkConnectionLost, NSURLErrorNotConnectedToInternet,
    NSURLErrorSecureConnectionFailed, NSURLErrorServerCertificateHasBadDate,
    NSURLErrorServerCertificateHasUnknownRoot, NSURLErrorServerCertificateNotYetValid,
    NSURLErrorServerCertificateUntrusted, NSURLErrorTimedOut, NSURLRequest,
};
use objc2_web_kit::{
    WKContentWorld, WKNavigation, WKNavigationAction, WKNavigationActionPolicy,
    WKNavigationDelegate, WKScriptMessage, WKScriptMessageHandlerWithReply, WKSecurityOrigin,
    WKURLSchemeHandler, WKURLSchemeTask, WKUserContentController, WKUserScript,
    WKUserScriptInjectionTime, WKWebView, WKWebViewConfiguration,
};
use waterui_backend_core::webview::{
    ASSET_ORIGIN, ASSET_SCHEME, AssetResponse, AssetServer, BackendEvent, Cookie, DocumentScripts,
    NavigationPolicy, NavigationRequest, OriginPolicy, ScriptInjectionTime, Url, UserScript,
    WatcherGuard, WatcherSet, WebViewConfig, WebViewController, WebViewError, WebViewEvent,
    WebViewHandle, WebViewOpenError,
    assets::{asset_target, dispatch},
    bridge,
};
use waterui_core::{Computed, Str, contract_violation};

/// The reply channel `WebKit` hands a `WKScriptMessageHandlerWithReply`
/// callback.
///
/// `WebKit` requires the reply handler block to be invoked exactly once, so the
/// copied block lives here and the consuming [`Self::resolve`]/[`Self::reject`]
/// are the only answers; `Drop` answers with an error for a handler future
/// that was dropped because its web view went away. The channel is bound to
/// the document that sent the message, so `WebKit` itself drops the reply when
/// that document has already navigated away.
struct ScriptReply {
    /// Taken by the one answer, so a second cannot happen.
    block: Option<RcBlock<dyn Fn(*mut AnyObject, *mut NSString)>>,
}

impl ScriptReply {
    /// Copies the reply handler `WebKit` passed the callback, so it can be held
    /// across an `await`.
    fn new(reply_handler: &block2::DynBlock<dyn Fn(*mut AnyObject, *mut NSString)>) -> Self {
        Self {
            block: Some(reply_handler.copy()),
        }
    }

    /// Delivers `json` — a serialized [`bridge::Reply`] — as the value the
    /// page's `postMessage` promise resolves with.
    fn resolve(mut self, json: &str) {
        if let Some(block) = self.block.take() {
            Self::answer(&block, Some(&NSString::from_str(json)), None);
        }
    }

    /// Rejects the page's `postMessage` promise with `message`.
    fn reject(mut self, message: &str) {
        if let Some(block) = self.block.take() {
            Self::answer(&block, None, Some(&NSString::from_str(message)));
        }
    }

    /// Invokes the block; the borrows are enough because `WebKit` reads both
    /// arguments synchronously.
    fn answer(
        block: &RcBlock<dyn Fn(*mut AnyObject, *mut NSString)>,
        reply: Option<&NSString>,
        error: Option<&NSString>,
    ) {
        let reply = reply.map_or(std::ptr::null_mut(), |text| {
            std::ptr::from_ref(text).cast_mut().cast::<AnyObject>()
        });
        let error = error.map_or(std::ptr::null_mut(), |text| {
            std::ptr::from_ref(text).cast_mut()
        });
        block.call((reply, error));
    }
}

impl Drop for ScriptReply {
    fn drop(&mut self) {
        // WebKit requires the reply handler to run once, so a dropped handler
        // future still owes the document an answer.
        if let Some(block) = self.block.take() {
            Self::answer(
                &block,
                None,
                Some(&NSString::from_str(
                    "the WaterUI web view was closed before the handler answered",
                )),
            );
        }
    }
}

type JavaScriptHandler = Rc<waterui_backend_core::webview::ScriptMessageHandler>;

#[path = "macos_hosted.rs"]
mod hosted;

/// `NSURLErrorDomain` codes that mean the TLS handshake or a certificate was
/// the problem, so the failure is reported as [`WebViewError::Ssl`] rather than
/// being flattened into a generic load failure.
const TLS_ERROR_CODES: [NSInteger; 8] = [
    NSURLErrorSecureConnectionFailed,
    NSURLErrorServerCertificateHasBadDate,
    NSURLErrorServerCertificateUntrusted,
    NSURLErrorServerCertificateHasUnknownRoot,
    NSURLErrorServerCertificateNotYetValid,
    NSURLErrorClientCertificateRejected,
    NSURLErrorClientCertificateRequired,
    NSURLErrorAppTransportSecurityRequiresSecureConnection,
];

/// `NSURLErrorDomain` codes that mean the request never reached the server, so
/// the failure is reported as [`WebViewError::Network`].
const TRANSPORT_ERROR_CODES: [NSInteger; 6] = [
    NSURLErrorTimedOut,
    NSURLErrorCannotFindHost,
    NSURLErrorCannotConnectToHost,
    NSURLErrorNetworkConnectionLost,
    NSURLErrorDNSLookupFailed,
    NSURLErrorNotConnectedToInternet,
];

/// The `WKNavigation`s whose policy question is already answered.
#[derive(Debug, Default)]
struct AnsweredNavigations {
    navigations: RefCell<Vec<Weak<WKNavigation>>>,
}

impl AnsweredNavigations {
    fn new() -> Self {
        Self::default()
    }

    fn answer(&self, navigation: &WKNavigation) {
        let mut navigations = self.navigations.borrow_mut();
        navigations.retain(|weak| weak.load().is_some());
        navigations.push(Weak::new(navigation));
    }

    fn is_answered(&self, navigation: Option<&WKNavigation>) -> bool {
        let Some(navigation) = navigation else {
            return false;
        };
        let mut answered = false;
        self.navigations.borrow_mut().retain(|weak| {
            weak.load().is_some_and(|live| {
                answered |= std::ptr::eq(Retained::as_ptr(&live), navigation);
                true
            })
        });
        answered
    }
}

struct SharedState {
    watchers: WatcherSet<BackendEvent>,
    redirects_enabled: RefCell<Computed<bool>>,
    handlers: RefCell<HashMap<String, JavaScriptHandler>>,
    /// The creation-time scripts, then those injected later, in the order the
    /// page runs them — which is part of what was asked for.
    scripts: RefCell<DocumentScripts>,
    last_navigation_url: RefCell<Option<String>>,
    /// Which documents may reach the bridge, fixed at creation; checked on
    /// every message and every navigation.
    bridge_origins: OriginPolicy,
    /// Whether the document being loaded is one the policy admits.
    ///
    /// `WKUserContentController` has no per-origin injection filter, so the
    /// filter is the injection itself: the scripts are rebuilt for every main
    /// frame navigation and installed only when its destination is admitted.
    bridge_admitted: Cell<bool>,
    transport_registered: Cell<bool>,
    /// The policy deciding navigations the page initiates; `None` allows
    /// them all.
    navigation_policy: Option<NavigationPolicy>,
    /// Navigations the policy already answered: `go_to`, the history
    /// commands and `reload` record the `WKNavigation` each one started,
    /// and every navigation the policy allows joins them — the policy
    /// never sees a load the application issued nor a redirect a decided
    /// navigation follows.
    answered: AnsweredNavigations,
}

impl SharedState {
    /// The state of a view created with `bridge_origins` and `scripts`.
    fn new(
        bridge_origins: OriginPolicy,
        scripts: DocumentScripts,
        navigation_policy: Option<NavigationPolicy>,
    ) -> Self {
        Self {
            watchers: WatcherSet::new(),
            redirects_enabled: RefCell::new(Computed::new(true)),
            handlers: RefCell::new(HashMap::new()),
            scripts: RefCell::new(scripts),
            last_navigation_url: RefCell::new(None),
            bridge_origins,
            bridge_admitted: Cell::new(false),
            transport_registered: Cell::new(false),
            navigation_policy,
            answered: AnsweredNavigations::new(),
        }
    }

    /// A load the application issued is recorded by the `WKNavigation` the
    /// call returned — the same object its action later reports as
    /// `mainFrameNavigation`, so the policy never sees it or the redirects
    /// it follows. `None` starts nothing: a `goBack` with no previous
    /// entry leaves none.
    ///
    /// Recorded only while a policy is installed: without one nothing asks
    /// whether an action was answered.
    fn note_app_load(&self, navigation: Option<&WKNavigation>) {
        if self.navigation_policy.is_none() {
            return;
        }
        if let Some(navigation) = navigation {
            self.answered.answer(navigation);
        }
    }

    fn emit(&self, event: impl Into<BackendEvent>) {
        self.watchers.emit(&event.into());
    }

    /// Whether a document at `url` may be given the bridge.
    ///
    /// The URL is parsed with `FromStr`, not [`Url::parse`]: the policy's own
    /// `allows` handles `file:` documents and `BridgeOrigins::Any`, which
    /// `Url::parse`'s web-only filter would refuse before the policy could see
    /// them.
    fn admits(&self, url: Option<&str>) -> bool {
        url.and_then(|url| url.parse::<Url>().ok())
            .is_some_and(|url| self.bridge_origins.allows(&url))
    }

    /// Re-decides whether the document at `url` gets the bridge, and rebuilds
    /// the injected scripts to match.
    fn admit_document(&self, url: Option<&str>, controller: &WKUserContentController) {
        self.bridge_admitted.set(self.admits(url));
        install_user_scripts(controller, self);
    }

    /// Emits the failure of a navigation, or nothing when it was cancelled.
    ///
    /// A cancellation is not a failure: `stop()` and starting a second
    /// navigation while the first is in flight both report `NSURLErrorCancelled`
    /// here, and reporting those as load errors made every replaced navigation
    /// look broken.
    fn emit_navigation_error(&self, error: &NSError) {
        let is_url_error = {
            // SAFETY: reading an Objective-C string constant the framework owns.
            let domain = unsafe { NSURLErrorDomain };
            *error.domain() == *domain
        };
        let code = error.code();
        if is_url_error && code == NSURLErrorCancelled {
            return;
        }
        let message = Str::from(error.localizedDescription().to_string());
        let error = if !is_url_error {
            WebViewError::LoadFailed(message)
        } else if TLS_ERROR_CODES.contains(&code) {
            // The URL that failed is the one the navigation started at;
            // `WKWebView::URL` still points at the document being replaced.
            let url = Self::parse_url(
                self.last_navigation_url
                    .borrow()
                    .as_deref()
                    .unwrap_or_default(),
            );
            match url {
                Some(url) => WebViewError::Ssl { url, message },
                None => WebViewError::LoadFailed(message),
            }
        } else if TRANSPORT_ERROR_CODES.contains(&code) {
            WebViewError::Network(message)
        } else {
            WebViewError::LoadFailed(message)
        };
        self.emit(WebViewEvent::Error(error));
    }

    fn emit_navigation_state(&self, web_view: &WKWebView) {
        self.emit(BackendEvent::NavigationState {
            // SAFETY: main-thread message send to an object this wrapper retains;
            // see the module safety note.
            can_go_back: unsafe { web_view.canGoBack() },
            // SAFETY: main-thread message send to an object this wrapper retains;
            // see the module safety note.
            can_go_forward: unsafe { web_view.canGoForward() },
        });
    }

    fn current_url(web_view: &WKWebView) -> Option<String> {
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note.
        unsafe {
            web_view
                .URL()
                .and_then(|url| url.absoluteString())
                .map(|url| url.to_string())
        }
    }

    /// Converts a URL `WebKit` reported into the event payload type.
    ///
    /// Parsed through `FromStr` rather than [`Url::parse`], which keeps only web
    /// URLs: a web view legitimately navigates to `about:blank`, and that is not
    /// an error. An absolute string `WKWebView` emits that does not parse at all
    /// is a contract violation by `WebKit`, reported; the caller then drops
    /// whatever the URL was for (`None`) instead of manufacturing a bogus
    /// `Url` and handing it to the application.
    fn parse_url(raw: &str) -> Option<Url> {
        raw.parse()
            .inspect_err(|error| {
                contract_violation!(
                    "WebKit emitted an invalid URL {raw:?}: {error}; the URL's event is dropped"
                );
            })
            .ok()
    }
}

struct WebViewDelegateIvars {
    shared: Rc<SharedState>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "WuiHydrolysisWebViewDelegate"]
    #[thread_kind = MainThreadOnly]
    #[ivars = WebViewDelegateIvars]
    struct WebViewDelegate;

    unsafe impl NSObjectProtocol for WebViewDelegate {}

    unsafe impl WKNavigationDelegate for WebViewDelegate {
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        #[allow(non_snake_case)]
        unsafe fn webView_decidePolicyForNavigationAction_decisionHandler(
            &self,
            web_view: &WKWebView,
            navigation_action: &WKNavigationAction,
            decision_handler: &block2::DynBlock<dyn Fn(WKNavigationActionPolicy)>,
        ) {
            // Document-start scripts have to be chosen before the load begins,
            // and this is the last callback that runs first. The bridge, its
            // evaluation wrapper and the mirrored-state seed are all injected
            // here or not at all: the seed contains the current value of every
            // exposed `Binding`, so handing it to a page the policy does not
            // admit would publish that state to it.
            //
            // Sub-frame navigations are ignored: the scripts are main-frame
            // only, and letting an iframe decide would let it revoke the
            // main frame's bridge.
            // SAFETY: main-thread message sends to objects WebKit retains for
            // this call; see the module safety note.
            let target_frame = unsafe { navigation_action.targetFrame() };
            // SAFETY: main-thread message send to an object WebKit retains for
            // this call; see the module safety note.
            let targets_main_frame = target_frame
                .as_ref()
                .is_some_and(|frame| unsafe { frame.isMainFrame() });
            // A targetless action — `window.open` — would be a main-frame
            // navigation where a backend reroutes it, so the policy is told
            // it is one.
            let is_main_frame = target_frame.as_ref().is_none_or(|frame| unsafe {
                // SAFETY: same as above.
                frame.isMainFrame()
            });
            let shared = &self.ivars().shared;
            // The policy is the only reader of `mainFrameNavigation`, so the
            // property is read only while one is installed. The type gate on
            // `WebViewOpen::navigation_policy` restricts that to deployment
            // targets of Apple OS 27 or newer, where the property is public.
            if let Some(policy) = shared.navigation_policy.as_ref() {
                // SAFETY: `navigation_action` is a live `WKNavigationAction`;
                // `mainFrameNavigation` is a read-only property
                // `objc2-web-kit` does not bind, public API since
                // macOS/iOS 27 and reachable here only through an installed
                // policy.
                let navigation: Option<Retained<WKNavigation>> =
                    unsafe { msg_send![navigation_action, mainFrameNavigation] };
                if !shared.answered.is_answered(navigation.as_deref()) {
                    // SAFETY: main-thread message sends to objects WebKit retains
                    // for this call; see the module safety note.
                    let url = unsafe {
                        navigation_action
                            .request()
                            .URL()
                            .and_then(|url| url.absoluteString())
                    }
                    .map(|url| url.to_string());
                    // SAFETY: main-thread message send to an object WebKit retains
                    // for this call; see the module safety note.
                    let user_initiated = unsafe {
                        navigation_action.navigationType()
                            == objc2_web_kit::WKNavigationType::LinkActivated
                    };
                    if let Some(url) = url.as_deref() {
                        let Some(parsed) = SharedState::parse_url(url) else {
                            decision_handler.call((WKNavigationActionPolicy::Cancel,));
                            return;
                        };
                        let request = NavigationRequest::new(
                            parsed,
                            SharedState::current_url(web_view)
                                .and_then(|url| SharedState::parse_url(&url)),
                            is_main_frame,
                            user_initiated,
                        );
                        if !policy.allows(&request) {
                            decision_handler.call((WKNavigationActionPolicy::Cancel,));
                            return;
                        }
                    }
                    // An answer given is an answer kept: `WebKit` asks again
                    // for every server redirect the navigation follows, and
                    // each of those actions carries the same
                    // `mainFrameNavigation`.
                    if let Some(navigation) = navigation.as_deref() {
                        shared.answered.answer(navigation);
                    }
                }
            }
            if targets_main_frame {
                // SAFETY: main-thread message sends to objects WebKit retains
                // for this call; see the module safety note.
                let url = unsafe {
                    navigation_action
                        .request()
                        .URL()
                        .and_then(|url| url.absoluteString())
                }
                .map(|url| url.to_string());
                // SAFETY: main-thread message send to the web view WebKit hands
                // this callback; see the module safety note.
                let controller = unsafe { web_view.configuration().userContentController() };
                self.ivars()
                    .shared
                    .admit_document(url.as_deref(), &controller);
            }
            decision_handler.call((WKNavigationActionPolicy::Allow,));
        }

        #[unsafe(method(webView:didStartProvisionalNavigation:))]
        #[allow(non_snake_case)]
        unsafe fn webView_didStartProvisionalNavigation(
            &self,
            web_view: &WKWebView,
            _navigation: Option<&WKNavigation>,
        ) {
            if let Some(url) = SharedState::current_url(web_view) {
                self.ivars()
                    .shared
                    .last_navigation_url
                    .replace(Some(url.clone()));
                if let Some(url) = SharedState::parse_url(&url) {
                    self.ivars().shared.emit(WebViewEvent::WillNavigate { url });
                }
            }
            self.ivars()
                .shared
                .emit(WebViewEvent::Loading { progress: 0.0 });
            self.ivars().shared.emit_navigation_state(web_view);
        }

        #[unsafe(method(webView:didReceiveServerRedirectForProvisionalNavigation:))]
        #[allow(non_snake_case)]
        unsafe fn webView_didReceiveServerRedirectForProvisionalNavigation(
            &self,
            web_view: &WKWebView,
            _navigation: Option<&WKNavigation>,
        ) {
            let Some(to) = SharedState::current_url(web_view) else {
                return;
            };
            let from = self
                .ivars()
                .shared
                .last_navigation_url
                .borrow()
                .clone()
                .unwrap_or_else(|| to.clone());
            let from_url = SharedState::parse_url(&from);
            let to_url = SharedState::parse_url(&to);
            if let (Some(from), Some(to)) = (from_url, to_url.clone()) {
                self.ivars()
                    .shared
                    .emit(WebViewEvent::Redirect { from, to });
            }
            if self.ivars().shared.redirects_enabled.borrow().snapshot() {
                self.ivars().shared.last_navigation_url.replace(Some(to));
                if let Some(url) = to_url {
                    self.ivars().shared.emit(WebViewEvent::WillNavigate { url });
                }
            } else {
                // SAFETY: main-thread message send to an object this wrapper
                // retains; see the module safety note.
                unsafe {
                    web_view.stopLoading();
                }
            }
        }

        #[unsafe(method(webView:didCommitNavigation:))]
        #[allow(non_snake_case)]
        unsafe fn webView_didCommitNavigation(
            &self,
            web_view: &WKWebView,
            _navigation: Option<&WKNavigation>,
        ) {
            self.ivars().shared.emit(WebViewEvent::Loading {
                // SAFETY: main-thread message send to an object this wrapper
                // retains; see the module safety note.
                progress: crate::num_cast::f64_as_f32(unsafe { web_view.estimatedProgress() }),
            });
        }

        #[unsafe(method(webView:didFinishNavigation:))]
        #[allow(non_snake_case)]
        unsafe fn webView_didFinishNavigation(
            &self,
            web_view: &WKWebView,
            _navigation: Option<&WKNavigation>,
        ) {
            // SAFETY: main-thread message sends to an object WebKit retains for
            // this callback; see the module safety note.
            let title = unsafe { web_view.title() }
                .map_or_else(Str::new, |title| Str::from(title.to_string()));
            self.ivars().shared.emit(BackendEvent::TitleChanged(title));
            if let Some(url) =
                SharedState::current_url(web_view).and_then(|raw| SharedState::parse_url(&raw))
            {
                self.ivars().shared.emit(BackendEvent::UrlChanged(url));
            }
            self.ivars()
                .shared
                .emit(WebViewEvent::Loading { progress: 1.0 });
            self.ivars().shared.emit(WebViewEvent::Loaded);
            self.ivars().shared.emit_navigation_state(web_view);
        }

        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        #[allow(non_snake_case)]
        unsafe fn webView_didFailProvisionalNavigation_withError(
            &self,
            _web_view: &WKWebView,
            _navigation: Option<&WKNavigation>,
            error: &NSError,
        ) {
            self.ivars().shared.emit_navigation_error(error);
        }

        #[unsafe(method(webView:didFailNavigation:withError:))]
        #[allow(non_snake_case)]
        unsafe fn webView_didFailNavigation_withError(
            &self,
            _web_view: &WKWebView,
            _navigation: Option<&WKNavigation>,
            error: &NSError,
        ) {
            self.ivars().shared.emit_navigation_error(error);
        }
    }

    unsafe impl WKScriptMessageHandlerWithReply for WebViewDelegate {
        #[unsafe(method(userContentController:didReceiveScriptMessage:replyHandler:))]
        #[allow(non_snake_case)]
        unsafe fn userContentController_didReceiveScriptMessage_replyHandler(
            &self,
            _user_content_controller: &WKUserContentController,
            message: &WKScriptMessage,
            reply_handler: &block2::DynBlock<dyn Fn(*mut AnyObject, *mut NSString)>,
        ) {
            let reply = ScriptReply::new(reply_handler);
            // SAFETY: main-thread message send to an object this wrapper retains;
            // see the module safety note.
            let body = unsafe { message.body() };
            // Page script reaches this transport directly, so nothing here is fatal.
            let Some(body) = body.downcast_ref::<NSString>() else {
                tracing::warn!("WaterUI bridge received a non-string message body");
                reply.reject("the WaterUI bridge takes a string message body");
                return;
            };
            // WebKit reports the frame each message came from, so the origin is
            // authenticated by the engine rather than claimed by the page.
            let allowed = {
                let policy = &self.ivars().shared.bridge_origins;
                // SAFETY: main-thread message send to an object WebKit retains for
                // this call; see the module safety note.
                let frame = unsafe { message.frameInfo() };
                // SAFETY: main-thread message sends to objects WebKit retains for
                // this call; see the module safety note.
                let is_main_frame = unsafe { frame.isMainFrame() };
                // SAFETY: main-thread message send to an object WebKit retains for
                // this call; see the module safety note.
                let origin = unsafe { frame.securityOrigin() };
                // SAFETY: main-thread message sends to an object WebKit retains
                // for this call; see the module safety note.
                let origin = unsafe { security_origin_string(&origin) };
                is_main_frame && policy.allows_origin(&origin)
            };
            if !allowed {
                tracing::warn!(
                    "a document outside the bridge origin policy tried to call a WaterUI handler"
                );
                reply.reject("this document is not allowed to use the WaterUI bridge");
                return;
            }

            let request = match bridge::Request::parse(&body.to_string()) {
                Ok(request) => request,
                Err(error) => {
                    tracing::warn!(%error, "page script sent a malformed WaterUI bridge request");
                    reply.reject(&error.to_string());
                    return;
                }
            };
            // Release the borrow before invoking: a handler may register or remove
            // handlers on the same web view.
            let handler = self
                .ivars()
                .shared
                .handlers
                .borrow()
                .get(request.name())
                .map(Rc::clone);
            let Some(handler) = handler else {
                tracing::warn!(
                    handler = %request.name(),
                    "page script called a WaterUI handler that is not registered"
                );
                reply.resolve(
                    &bridge::Reply::failure(&format!(
                        "no WaterUI handler named `{}`",
                        request.name()
                    ))
                    .to_json(),
                );
                return;
            };

            // Handlers are asynchronous, so the promise settles when the future
            // completes rather than when this callback returns. The reply needs
            // no web view: the channel answers the document that asked, and
            // `ScriptReply`'s `Drop` covers a view that died mid-await.
            let future = handler(request.payload());
            executor_core::spawn_local(async move {
                let answer = match future.await {
                    Ok(answer) => bridge::Reply::from(answer),
                    Err(message) => bridge::Reply::Failure(message),
                };
                reply.resolve(&answer.to_json());
            })
            .detach();
        }
    }
);

/// The `scheme://host[:port]` string [`OriginPolicy::allows_origin`] matches.
///
/// `WKSecurityOrigin` reports a scheme's default port as `0`; every other port
/// belongs to the origin. Dropping it refused every call from a development
/// server on `http://localhost:3000`, and admitted `https://app.example:8443`
/// for a policy that named only `https://app.example`.
///
/// # Safety
///
/// `origin` must be a live `WKSecurityOrigin` messaged on the main thread.
unsafe fn security_origin_string(origin: &WKSecurityOrigin) -> String {
    // SAFETY: the caller guarantees a live receiver on the main thread.
    let (protocol, host, port) = unsafe {
        (
            origin.protocol().to_string(),
            origin.host().to_string(),
            origin.port(),
        )
    };
    if port == 0 {
        format!("{protocol}://{host}")
    } else {
        format!("{protocol}://{host}:{port}")
    }
}

fn add_user_script(controller: &WKUserContentController, source: &str, time: ScriptInjectionTime) {
    let source = NSString::from_str(source);
    let injection_time = match time {
        ScriptInjectionTime::DocumentStart => WKUserScriptInjectionTime::AtDocumentStart,
        ScriptInjectionTime::DocumentEnd => WKUserScriptInjectionTime::AtDocumentEnd,
    };
    let Some(mtm) = MainThreadMarker::new() else {
        contract_violation!(
            "Hydrolysis WKWebView scripts must be installed on the macOS main thread; the script is not installed"
        );
        return;
    };
    // SAFETY: main-thread message send to an object this wrapper retains; see
    // the module safety note. The `forMainFrameOnly` argument is `true`: the
    // bridge is documented as reaching the main frame only, and the message
    // handler refuses sub-frame calls, so injecting into sub-frames would only
    // publish the mirrored state to documents that cannot use it.
    let script = unsafe {
        WKUserScript::initWithSource_injectionTime_forMainFrameOnly(
            WKUserScript::alloc(mtm),
            &source,
            injection_time,
            true,
        )
    };
    // SAFETY: main-thread message send to an object this wrapper retains; see
    // the module safety note.
    unsafe {
        controller.addUserScript(&script);
    }
}

/// Installs the document-start scripts for the document currently being loaded.
///
/// Everything is rebuilt from scratch, because `WKUserContentController` can
/// only remove all of its user scripts at once — which is also what makes
/// replacing a keyed script work.
fn install_user_scripts(controller: &WKUserContentController, shared: &SharedState) {
    // SAFETY: main-thread message send to an object this wrapper retains; see
    // the module safety note.
    unsafe {
        controller.removeAllUserScripts();
    }
    if !shared.bridge_admitted.get() {
        // A document outside the policy gets no bridge, no evaluation wrapper
        // and no mirrored-state seed. The seed is the reason this is not merely
        // tidy: it declares the current value of every exposed `Binding`, so
        // injecting it into whatever the view navigated to would hand that page
        // the app's state.
        return;
    }
    // Transport first: the shared script calls `__wateruiSend`, so the adapter
    // has to be defined before it. Handlers no longer need a script each --
    // the page reaches all of them through `waterui.invoke`.
    add_user_script(
        controller,
        bridge::WEBKIT_TRANSPORT,
        ScriptInjectionTime::DocumentStart,
    );
    add_user_script(
        controller,
        waterui_backend_core::webview::DOCUMENT_START_SCRIPT,
        ScriptInjectionTime::DocumentStart,
    );
    for script in shared.scripts.borrow().iter() {
        add_user_script(controller, script.source(), script.time());
    }
}

/// The string an evaluation produced.
///
/// Both evaluation paths run scripts that encode their answer in the page —
/// the raw path through `waterui_backend_core::webview::raw_evaluation`, the awaited one
/// through the shared wrapper's envelope — so `WebKit` hands back a string,
/// returned as it is. Anything else, `nil` for `undefined` included, means the
/// script broke that contract and is reported rather than re-encoded here.
fn javascript_string(value: *mut AnyObject) -> Result<Str, Str> {
    // SAFETY: WebKit passes a nullable result to the completion block; `as_ref`
    // is the null check.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return Err(Str::from_static(
            "the script evaluated to `undefined`, not the string it must answer",
        ));
    };
    value.downcast_ref::<NSString>().map_or_else(
        || {
            Err(Str::from(format!(
                "the script evaluated to a `{}`, not the string it must answer",
                value.class().name().to_string_lossy()
            )))
        },
        |string| Ok(Str::from(string.to_string())),
    )
}

impl WebViewDelegate {
    fn new(mtm: MainThreadMarker, shared: Rc<SharedState>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(WebViewDelegateIvars { shared });
        // SAFETY: `msg_send!` to `super.init` is the designated superclass
        // initializer for a `define_class!` type, and the `->
        // Retained<Self>` signature is the one objc2 expects here.
        unsafe { msg_send![super(this), init] }
    }
}

struct AssetSchemeHandlerIvars {
    server: AssetServer,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "WuiHydrolysisAssetSchemeHandler"]
    #[thread_kind = MainThreadOnly]
    #[ivars = AssetSchemeHandlerIvars]
    struct AssetSchemeHandler;

    unsafe impl NSObjectProtocol for AssetSchemeHandler {}

    unsafe impl WKURLSchemeHandler for AssetSchemeHandler {
        #[unsafe(method(webView:startURLSchemeTask:))]
        #[allow(non_snake_case)]
        unsafe fn webView_startURLSchemeTask(
            &self,
            _web_view: &WKWebView,
            task: &ProtocolObject<dyn WKURLSchemeTask>,
        ) {
            // SAFETY: main-thread message sends to the request object WebKit
            // retains for the duration of this task; see the module safety note.
            let request = unsafe { task.request() };
            let (method, url) = (
                request.HTTPMethod().map(|method| method.to_string()),
                request
                    .URL()
                    .and_then(|url| url.absoluteString())
                    .map(|url| url.to_string()),
            );
            // A `waterui:` URL that does not name the asset origin is a 404 —
            // it must never resolve against a tree it did not ask for.
            let response = url
                .as_deref()
                .and_then(|url| asset_target(url, ASSET_ORIGIN))
                .map_or_else(AssetResponse::not_found, |(path, query)| {
                    dispatch(
                        &self.ivars().server,
                        method.as_deref().unwrap_or("GET"),
                        path,
                        query,
                    )
                });
            answer_scheme_task(task, url.as_deref(), response);
        }

        #[unsafe(method(webView:stopURLSchemeTask:))]
        #[allow(non_snake_case)]
        unsafe fn webView_stopURLSchemeTask(
            &self,
            _web_view: &WKWebView,
            _task: &ProtocolObject<dyn WKURLSchemeTask>,
        ) {
            // Every task is answered synchronously inside `startURLSchemeTask`,
            // so by the time WebKit stops one it has already finished; there is
            // no in-flight answer to discard.
        }
    }
);

impl AssetSchemeHandler {
    fn new(mtm: MainThreadMarker, server: AssetServer) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(AssetSchemeHandlerIvars { server });
        // SAFETY: `msg_send!` to `super.init` is the designated superclass
        // initializer for a `define_class!` type, and the `->
        // Retained<Self>` signature is the one objc2 expects here.
        unsafe { msg_send![super(this), init] }
    }
}

/// Answers a started scheme task with `response` and finishes it.
///
/// `request_url` is the URL `WebKit` started the task for; an
/// `NSHTTPURLResponse` has to be constructed against *some* URL, and the
/// request's own is the only honest choice.
fn answer_scheme_task(
    task: &ProtocolObject<dyn WKURLSchemeTask>,
    request_url: Option<&str>,
    response: AssetResponse,
) {
    let url = request_url
        .and_then(|url| NSURL::URLWithString(&NSString::from_str(url)))
        .expect("WebKit only starts scheme tasks for URLs it could parse");
    let (status, response_headers, body) = response.into_parts();
    let names: Vec<Retained<NSString>> = response_headers
        .iter()
        .map(|(name, _)| NSString::from_str(name))
        .collect();
    let values: Vec<Retained<NSString>> = response_headers
        .iter()
        .map(|(_, value)| NSString::from_str(value))
        .collect();
    let headers = NSDictionary::from_slices(
        &names.iter().map(|name| &**name).collect::<Vec<_>>(),
        &values.iter().map(|value| &**value).collect::<Vec<_>>(),
    );
    let ns_response = NSHTTPURLResponse::initWithURL_statusCode_HTTPVersion_headerFields(
        NSHTTPURLResponse::alloc(),
        &url,
        NSInteger::try_from(status).expect("HTTP status fits NSInteger"),
        Some(&NSString::from_str("HTTP/1.1")),
        Some(&headers),
    )
    .expect("NSHTTPURLResponse accepts any status code and header dictionary");
    // SAFETY: the task is live — WebKit only stops it after this answer
    // completes, and `stopURLSchemeTask` makes no further callbacks.
    unsafe {
        task.didReceiveResponse(&ns_response);
        if !body.is_empty() {
            task.didReceiveData(&NSData::from_vec(body));
        }
        task.didFinish();
    }
}

const OBSERVED_WEBVIEW_KEYS: [&str; 3] = ["estimatedProgress", "title", "URL"];

struct StateObserverIvars {
    shared: Rc<SharedState>,
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "HydrolysisWebViewStateObserver"]
    #[ivars = StateObserverIvars]
    struct WebViewStateObserver;

    unsafe impl NSObjectProtocol for WebViewStateObserver {}

    impl WebViewStateObserver {
        // SAFETY: overrides `NSObject`'s `observeValueForKeyPath:ofObject:change:context:`.
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn observe_value_for_key_path(
            &self,
            key_path: Option<&NSString>,
            object: Option<&AnyObject>,
            _change: Option<&NSDictionary>,
            _context: *mut c_void,
        ) {
            let Some(key_path) = key_path else {
                return;
            };
            let Some(web_view) = object.and_then(AnyObject::downcast_ref::<WKWebView>) else {
                return;
            };
            let shared = &self.ivars().shared;
            match key_path.to_string().as_str() {
                "estimatedProgress" => {
                    // SAFETY: main-thread message send to the observed `WKWebView`.
                    let progress = f64_as_f32(unsafe { web_view.estimatedProgress() });
                    shared.emit(WebViewEvent::Loading { progress });
                }
                "title" => {
                    // SAFETY: main-thread message send to the observed `WKWebView`.
                    let title = unsafe { web_view.title() }
                        .map_or_else(Str::new, |title| Str::from(title.to_string()));
                    shared.emit(BackendEvent::TitleChanged(title));
                }
                "URL" => {
                    if let Some(url) = SharedState::current_url(web_view)
                        .and_then(|raw| SharedState::parse_url(&raw))
                    {
                        shared.emit(BackendEvent::UrlChanged(url));
                    }
                    shared.emit_navigation_state(web_view);
                }
                _ => {}
            }
        }
    }
);

impl WebViewStateObserver {
    fn new(mtm: MainThreadMarker, shared: Rc<SharedState>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(StateObserverIvars { shared });
        // SAFETY: `this` is a freshly allocated `NSObject` subclass.
        unsafe { msg_send![super(this), init] }
    }
}

struct StateObserverToken {
    web_view: Retained<WKWebView>,
    observer: Retained<WebViewStateObserver>,
}

impl StateObserverToken {
    fn register(
        mtm: MainThreadMarker,
        web_view: &Retained<WKWebView>,
        shared: Rc<SharedState>,
    ) -> Self {
        let observer = WebViewStateObserver::new(mtm, shared);
        for key in OBSERVED_WEBVIEW_KEYS {
            // SAFETY: `observer` implements `observeValueForKeyPath:ofObject:change:context:`;
            // `Drop` removes every registration while both objects stay retained.
            unsafe {
                web_view.addObserver_forKeyPath_options_context(
                    &observer,
                    &NSString::from_str(key),
                    NSKeyValueObservingOptions::New,
                    null_mut(),
                );
            }
        }
        Self {
            web_view: web_view.clone(),
            observer,
        }
    }
}

impl Drop for StateObserverToken {
    fn drop(&mut self) {
        for key in OBSERVED_WEBVIEW_KEYS {
            // SAFETY: paired with `addObserver_forKeyPath_options_context` in `register`.
            unsafe {
                self.web_view
                    .removeObserver_forKeyPath(&self.observer, &NSString::from_str(key));
            }
        }
    }
}

struct MacSystemWebViewInner {
    port: RefCell<Option<Retained<hosted::WebPort>>>,
    focused: nami::Binding<bool>,
    _state_observer: StateObserverToken,
    web_view: Retained<WKWebView>,
    delegate: Retained<WebViewDelegate>,
    shared: Rc<SharedState>,
}

/// A main-thread `WKWebView` handle owned by a Hydrolysis `WebView` node.
#[derive(Clone)]
pub struct MacSystemWebViewHandle {
    inner: Rc<MacSystemWebViewInner>,
}

impl core::fmt::Debug for MacSystemWebViewHandle {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("MacSystemWebViewHandle")
            .finish_non_exhaustive()
    }
}

impl crate::HostedContent for MacSystemWebViewHandle {
    fn mount(&self, occlusion: crate::HostedOcclusion) -> crate::HostedObject {
        let mut port = self.inner.port.borrow_mut();
        if let Some(previous) = port.take() {
            contract_violation!(
                "WKWebView is already mounted in another node; the new mount takes the web view over"
            );
            previous.set_accessibility_parent(None);
            previous.stop_observing();
            previous.removeFromSuperview();
        }
        let view =
            hosted::WebPort::new(&self.inner.web_view, self.inner.focused.clone(), occlusion);
        let object = cherenkov_gpu::interop::apple::HostedView::new(
            Retained::into_super(view.clone()),
            view.mtm(),
        );
        *port = Some(view);
        object
    }

    fn unmount(&self) {
        let Some(port) = self.inner.port.borrow_mut().take() else {
            contract_violation!("WKWebView unmounted without a mount; there is nothing to unmount");
            return;
        };
        // A page leaving with the window's focus hands it back to the content
        // view, whose first-responder status Hydrolysis's own focus rides on.
        if self.inner.focused.snapshot()
            && let Some(window) = port.window()
        {
            window.makeFirstResponder(window.contentView().as_deref().map(|view| &**view));
        }
        port.set_accessibility_parent(None);
        port.stop_observing();
        self.inner.web_view.removeFromSuperview();
        port.removeFromSuperview();
    }

    fn focused(&self) -> Computed<bool> {
        self.inner.focused.clone().into()
    }

    fn request_focus(&self) {
        let port = self.inner.port.borrow();
        let Some(port) = port.as_ref() else {
            contract_violation!(
                "cannot focus an unmounted WKWebView; the focus request is ignored"
            );
            return;
        };
        port.request_focus();
    }

    fn accessibility_element(&self) -> Option<Retained<objc2_app_kit::NSView>> {
        Some(Retained::into_super(self.inner.web_view.clone()))
    }

    fn set_accessibility_parent(&self, parent: Option<&AnyObject>) {
        if let Some(port) = self.inner.port.borrow().as_ref() {
            port.set_accessibility_parent(parent);
        }
    }
}

impl MacSystemWebViewHandle {
    fn new(config: WebViewConfig) -> Result<Self, WebViewOpenError> {
        let mtm = MainThreadMarker::new().ok_or(WebViewOpenError::MainThreadRequired)?;
        let scripts = DocumentScripts::new(&config);
        let (asset_server, bridge_origins, navigation_policy, ..) = config.into_parts();
        let shared = Rc::new(SharedState::new(bridge_origins, scripts, navigation_policy));
        let delegate = WebViewDelegate::new(mtm, Rc::clone(&shared));
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note.
        let configuration = unsafe { WKWebViewConfiguration::new(mtm) };
        // The bundled-asset origin exists only when the view was opened with a
        // server to answer it; the configuration retains the handler it is
        // registered under.
        if let Some(server) = asset_server {
            let handler = AssetSchemeHandler::new(mtm, server);
            // SAFETY: main-thread message send to an object this wrapper
            // retains; see the module safety note.
            unsafe {
                configuration.setURLSchemeHandler_forURLScheme(
                    Some(ProtocolObject::from_ref(&*handler)),
                    &NSString::from_str(ASSET_SCHEME),
                );
            }
        }
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note.
        let web_view = unsafe {
            WKWebView::initWithFrame_configuration(
                WKWebView::alloc(mtm),
                NSRect::ZERO,
                &configuration,
            )
        };
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note.
        unsafe {
            web_view.setNavigationDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        }
        let state_observer = StateObserverToken::register(mtm, &web_view, Rc::clone(&shared));
        let handle = Self {
            inner: Rc::new(MacSystemWebViewInner {
                port: RefCell::new(None),
                focused: nami::Binding::bool(false),
                _state_observer: state_observer,
                web_view,
                delegate,
                shared,
            }),
        };
        handle.rebuild_user_scripts();
        Ok(handle)
    }

    fn user_content_controller(&self) -> Retained<WKUserContentController> {
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note.
        unsafe { self.inner.web_view.configuration().userContentController() }
    }

    /// Registers the single `WebKit` message handler the bridge transports over.
    ///
    /// One handler serves every `WaterUI` handler name, so this runs once rather
    /// than per registration. The registration is the reply-capable
    /// `WKScriptMessageHandlerWithReply` kind: `WebKit` binds each answer to the
    /// document that sent the message and drops it when that document is gone,
    /// so a reply can never land in a successor document the policy never
    /// admitted.
    fn ensure_transport_registered(&self) {
        if self.inner.shared.transport_registered.replace(true) {
            return;
        }
        let controller = self.user_content_controller();
        let name = NSString::from_str(bridge::SEND_FUNCTION);
        let Some(mtm) = MainThreadMarker::new() else {
            contract_violation!(
                "Hydrolysis WKWebView handlers must be registered on the macOS main thread; the handler is not registered"
            );
            self.inner.shared.transport_registered.set(false);
            return;
        };
        // SAFETY: `mtm` is the main-thread marker `pageWorld` requires.
        let world = unsafe { WKContentWorld::pageWorld(mtm) };
        // SAFETY: main-thread message sends to live objects this wrapper
        // retains; see the module safety note.
        unsafe {
            controller.addScriptMessageHandlerWithReply_contentWorld_name(
                ProtocolObject::from_ref(&*self.inner.delegate),
                &world,
                &name,
            );
        }
        self.rebuild_user_scripts();
    }

    fn rebuild_user_scripts(&self) {
        install_user_scripts(&self.user_content_controller(), &self.inner.shared);
    }

    /// The native form of `cookie`. A cookie the web view cannot take — set
    /// before navigation without a `Domain`, or not a valid `Set-Cookie` value —
    /// is a contract violation by the app, reported; it is then not set (`None`).
    fn native_cookie(
        cookie: &Cookie<'static>,
        web_view: &WKWebView,
    ) -> Option<Retained<NSHTTPCookie>> {
        let value = cookie.to_string();
        let source_url = if let Some(url) = SharedState::current_url(web_view) {
            url
        } else {
            let Some(domain) = cookie.domain() else {
                contract_violation!(
                    "A cookie set before navigation requires a Domain attribute; the cookie is not set"
                );
                return None;
            };
            let domain = domain.trim_start_matches('.');
            let scheme = if cookie.secure() == Some(true) {
                "https"
            } else {
                "http"
            };
            format!("{scheme}://{domain}/")
        };
        let Some(source_url) = NSURL::URLWithString(&NSString::from_str(&source_url)) else {
            contract_violation!(
                "Hydrolysis WKWebView cookie source URL {source_url:?} must be valid; the cookie is not set"
            );
            return None;
        };
        let header_name = NSString::from_str("Set-Cookie");
        let header_value = NSString::from_str(&value);
        let headers = NSDictionary::from_slices(&[&*header_name], &[&*header_value]);
        let cookies = NSHTTPCookie::cookiesWithResponseHeaderFields_forURL(&headers, &source_url);
        if cookies.count() != 1 {
            contract_violation!(
                "Hydrolysis WKWebView received an invalid Set-Cookie value: {value}; the cookie is not set"
            );
            return None;
        }
        Some(cookies.objectAtIndex(0))
    }

    fn cookie_from_native(cookie: &NSHTTPCookie) -> Result<Cookie<'static>, waterui_core::Error> {
        let name = cookie.name().to_string();
        let mut builder = Cookie::build((name.clone(), cookie.value().to_string()))
            .domain(cookie.domain().to_string())
            .path(cookie.path().to_string())
            .secure(cookie.isSecure())
            .http_only(cookie.isHTTPOnly());
        if let Some(expires) = cookie.expiresDate() {
            // `expiresDate` is an `NSDate`: `NSTimeInterval` seconds since 1970.
            // A cookie with no `expiresDate` is a session cookie and keeps the
            // expiry unset; one whose interval names no representable date
            // fails the whole query rather than silently dropping the expiry.
            let seconds = expires.timeIntervalSince1970();
            builder = builder.expires(waterui_backend_core::webview::cookie_expiry(
                &name, seconds,
            )?);
        }
        Ok(builder.build())
    }
}

impl WebViewHandle for MacSystemWebViewHandle {
    fn go_back(&self) {
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note.
        let navigation = unsafe { self.inner.web_view.goBack() };
        self.inner.shared.note_app_load(navigation.as_deref());
    }

    fn go_forward(&self) {
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note.
        let navigation = unsafe { self.inner.web_view.goForward() };
        self.inner.shared.note_app_load(navigation.as_deref());
    }

    fn go_to(&self, url: &Url) {
        let Some(url) = NSURL::URLWithString(&NSString::from_str(url.as_str())) else {
            contract_violation!("WKWebView rejected the URL: {url}; the navigation is not started");
            return;
        };
        let request = NSURLRequest::requestWithURL(&url);
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note.
        let navigation = unsafe { self.inner.web_view.loadRequest(&request) };
        self.inner.shared.note_app_load(navigation.as_deref());
    }

    fn inject_script(&self, key: &str, script: &str, time: ScriptInjectionTime) {
        self.inner
            .shared
            .scripts
            .borrow_mut()
            .inject(UserScript::new(key.to_owned(), script.to_owned(), time));
        self.rebuild_user_scripts();
    }

    fn add_handler(
        &self,
        name: &str,
        handler: Box<waterui_backend_core::webview::ScriptMessageHandler>,
    ) {
        if name.is_empty() {
            contract_violation!(
                "Hydrolysis WKWebView handler name must not be empty; the handler is not registered"
            );
            return;
        }
        // Registering the same name twice replaces the handler, matching every
        // other backend.
        self.inner
            .shared
            .handlers
            .borrow_mut()
            .insert(name.to_owned(), Rc::from(handler));
        self.ensure_transport_registered();
    }

    fn remove_handler(&self, name: &str) {
        // Removing a name that was never registered is a no-op, matching every
        // other backend.
        self.inner.shared.handlers.borrow_mut().remove(name);
    }

    fn stop(&self) {
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note.
        unsafe {
            self.inner.web_view.stopLoading();
        }
    }

    fn refresh(&self) {
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note.
        let navigation = unsafe { self.inner.web_view.reload() };
        self.inner.shared.note_app_load(navigation.as_deref());
    }

    fn set_user_agent(&self, user_agent: &str) {
        let user_agent = (!user_agent.trim().is_empty()).then(|| NSString::from_str(user_agent));
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note.
        unsafe {
            self.inner
                .web_view
                .setCustomUserAgent(user_agent.as_deref());
        }
    }

    fn set_redirects_enabled(&self, enabled: impl Signal<Output = bool>) {
        self.inner
            .shared
            .redirects_enabled
            .replace(Computed::new(enabled));
    }

    fn watch(&self, watcher: impl Fn(BackendEvent) + 'static) -> WatcherGuard {
        self.inner.shared.watchers.insert(watcher)
    }

    fn can_go_back(&self) -> bool {
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note.
        unsafe { self.inner.web_view.canGoBack() }
    }

    fn can_go_forward(&self) -> bool {
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note.
        unsafe { self.inner.web_view.canGoForward() }
    }

    fn set_cookie(&self, cookie: Cookie<'static>) {
        let Some(cookie) = Self::native_cookie(&cookie, &self.inner.web_view) else {
            return;
        };
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note.
        let store = unsafe {
            self.inner
                .web_view
                .configuration()
                .websiteDataStore()
                .httpCookieStore()
        };
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note.
        unsafe {
            store.setCookie_completionHandler(&cookie, None);
        }
    }

    #[expect(
        clippy::future_not_send,
        reason = "the cookie query runs on the macOS main thread: the future holds the `MainThreadOnly` cookie store and the non-`Send` completion block until WebKit answers"
    )]
    async fn get_cookies(&self) -> Result<Vec<Cookie<'static>>, waterui_core::Error> {
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note.
        let store = unsafe {
            self.inner
                .web_view
                .configuration()
                .websiteDataStore()
                .httpCookieStore()
        };
        let (sender, receiver) = oneshot::channel();
        let sender = RefCell::new(Some(sender));
        let completion = RcBlock::new(move |cookies: NonNull<NSArray<NSHTTPCookie>>| {
            // SAFETY: WebKit hands the completion block a non-null cookie array that
            // lives for the duration of the call.
            let cookies = unsafe { cookies.as_ref() };
            let values = (0..cookies.count())
                .map(|index| {
                    let cookie = cookies.objectAtIndex(index);
                    Self::cookie_from_native(&cookie)
                })
                .collect::<Result<Vec<_>, _>>();
            let Some(sender) = sender.borrow_mut().take() else {
                contract_violation!(
                    "Hydrolysis WKWebView cookie callback invoked twice; the second answer is dropped"
                );
                return;
            };
            let _ = sender.send(values);
        });
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note.
        unsafe {
            store.getAllCookies(&completion);
        }
        receiver.await.unwrap_or_else(|_| {
            Err(waterui_core::Error::msg(
                "Hydrolysis WKWebView cookie query was cancelled",
            ))
        })
    }

    #[expect(
        clippy::future_not_send,
        reason = "the evaluation runs on the macOS main thread: the future holds the `MainThreadOnly` web view's non-`Send` completion block until WebKit answers"
    )]
    async fn run_javascript(&self, script: &str) -> Result<Str, Str> {
        let (sender, receiver) = oneshot::channel();
        let completion = Self::javascript_completion(sender);
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note.
        unsafe {
            self.inner.web_view.evaluateJavaScript_completionHandler(
                &NSString::from_str(&waterui_backend_core::webview::raw_evaluation(script)),
                Some(&completion),
            );
        }
        receiver
            .await
            .unwrap_or_else(|_| Err(evaluation_cancelled()))
    }

    #[expect(
        clippy::future_not_send,
        reason = "the evaluation runs on the macOS main thread: the future holds the `MainThreadMarker` and the non-`Send` completion block until WebKit answers"
    )]
    async fn call_async_javascript(&self, body: &str) -> Result<Str, Str> {
        let Some(mtm) = MainThreadMarker::new() else {
            contract_violation!(
                "Hydrolysis WKWebView JavaScript must be evaluated on the macOS main thread; the evaluation fails"
            );
            return Err(Str::from(
                "WKWebView JavaScript must be evaluated on the macOS main thread",
            ));
        };
        let (sender, receiver) = oneshot::channel();
        let completion = Self::javascript_completion(sender);
        // `callAsyncJavaScript` runs the body as an async function and settles
        // once the promise it returns resolves. `evaluateJavaScript` does not
        // await, so it answered the shared wrapper's promise object with
        // `WKErrorJavaScriptResultTypeUnsupported`, which is what made every
        // `eval`/`exec` fail on this backend.
        //
        // The page world is where the injected scripts live, so it is where
        // `__wateruiEval` is defined.
        // SAFETY: main-thread message send to an object this wrapper retains; see
        // the module safety note. `arguments` is nil because the wrapper carries
        // its own, and a nil frame means the main frame.
        unsafe {
            self.inner
                .web_view
                .callAsyncJavaScript_arguments_inFrame_inContentWorld_completionHandler(
                    &NSString::from_str(body),
                    None,
                    None,
                    &WKContentWorld::pageWorld(mtm),
                    Some(&completion),
                );
        }
        receiver
            .await
            .unwrap_or_else(|_| Err(evaluation_cancelled()))
    }
}

/// The answer to an evaluation whose completion block `WebKit` dropped without
/// calling: logged, and an evaluation error for the caller.
fn evaluation_cancelled() -> Str {
    tracing::error!("Hydrolysis WKWebView JavaScript evaluation was cancelled");
    Str::from("WKWebView JavaScript evaluation was cancelled")
}

impl MacSystemWebViewHandle {
    /// The completion block both evaluation paths hand `WebKit`.
    fn javascript_completion(
        sender: oneshot::Sender<Result<Str, Str>>,
    ) -> RcBlock<dyn Fn(*mut AnyObject, *mut NSError)> {
        let sender = RefCell::new(Some(sender));
        RcBlock::new(move |value: *mut AnyObject, error: *mut NSError| {
            // SAFETY: WebKit passes a nullable `NSError` to the completion block;
            // `as_ref` is the null check.
            let result = unsafe { error.as_ref() }.map_or_else(
                || javascript_string(value),
                |error| Err(Str::from(error.localizedDescription().to_string())),
            );
            let Some(sender) = sender.borrow_mut().take() else {
                contract_violation!(
                    "Hydrolysis WKWebView JavaScript callback invoked twice; the second answer is dropped"
                );
                return;
            };
            let _ = sender.send(result);
        })
    }
}

/// The controller behind this backend's system web views.
///
/// Public so the real-engine test suite can drive the exact handle
/// [`Self::open`] hands the renderer — a genuine `WKWebView`, not a double —
/// through the shared `WebViewHandle` contract.
#[derive(Debug, Clone, Copy, Default)]
pub struct MacSystemWebViewController;

impl WebViewController for MacSystemWebViewController {
    type Handle = MacSystemWebViewHandle;

    fn open(&self, config: WebViewConfig) -> Result<Self::Handle, WebViewOpenError> {
        MacSystemWebViewHandle::new(config)
    }

    fn asset_origin(&self) -> Option<Url> {
        Some(
            ASSET_ORIGIN
                .parse()
                .expect("the bundled asset origin is a fixed constant"),
        )
    }
}
