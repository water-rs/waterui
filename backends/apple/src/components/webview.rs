//! The `webview` leaf: `Native<WebView>` rendered through the kit's typed
//! `WKWebView` controller, plus the late `WebViewController` environment
//! install the fallback's `installWebViewController` performed.
//!
//! Mirrors `WuiWebView`'s `WebViewWrapper` semantics exactly: the shared
//! bridge script rides a single `__wateruiSend` script-message transport,
//! handlers dispatch by name with replacement registration, bridge calls are
//! authenticated against the `OriginPolicy` in the main frame only, and the
//! transport, bridge and keyed scripts are rebuilt per main-frame
//! navigation and per server redirect so only an admitted document ever
//! receives them — `WKUserContentController` has no per-origin filter, so
//! the admission decision is the injection itself. `waterui://localhost`
//! is answered through the asset server, replies travel back through the
//! `WKScriptMessageHandlerWithReply` channel — bound to the document that
//! sent the message, so `WebKit` drops a reply whose sender navigated away —
//! and `emitWillNavigate` dedupes against the last navigation URL unless the
//! action repeats it (reload, back/forward, form submit). The measured
//! size is `WuiWebViewComponent.sizeThatFits`: the proposal's axes where
//! given, 320×480 otherwise; the leaf stretches both ways.

#[cfg(feature = "webview")]
use alloc::borrow::Cow;
#[cfg(feature = "webview")]
use alloc::boxed::Box;
#[cfg(feature = "webview")]
use alloc::collections::BTreeMap;
#[cfg(feature = "webview")]
use alloc::format;
#[cfg(feature = "webview")]
use alloc::rc::Rc;
#[cfg(feature = "webview")]
use alloc::string::{String, ToString};
#[cfg(feature = "webview")]
use alloc::sync::Arc;
#[cfg(feature = "webview")]
use alloc::vec::Vec;
#[cfg(feature = "webview")]
use core::cell::{Cell, OnceCell, RefCell};

#[cfg(target_os = "macos")]
use cocoa_ui::appkit::HostView;
#[cfg(target_os = "ios")]
use cocoa_ui::uikit::HostView;
#[cfg(feature = "webview")]
use cocoa_ui::{MainThreadMarker, web_kit};
#[cfg(feature = "webview")]
use nami::watcher::BoxWatcherGuard;
#[cfg(feature = "webview")]
use nami::{Computed, Signal};
#[cfg(feature = "webview")]
use objc2::rc::Retained;
#[cfg(feature = "webview")]
use waterui_capture::ContentLedger;
#[cfg(feature = "webview")]
use waterui_capture::content_ledger::OwedContent;
use waterui_core::layout::{
    LayoutError, ProposalSize, Rect, ResolvedExtent, Size, StretchAxis, SubView, ViewDimensions,
};
#[cfg(feature = "webview")]
use waterui_core::{Environment, Str};
#[cfg(feature = "webview")]
use waterui_webview::{
    ASSET_HOST, ASSET_ORIGIN, ASSET_SCHEME, BackendEvent, Cookie, DOCUMENT_START_SCRIPT,
    DocumentScripts, NavigationPolicy, NavigationRequest, OriginPolicy, ScriptInjectionTime,
    ScriptMessageHandler, Url, UserScript, WatcherGuard, WatcherSet, WebView, WebViewConfig,
    WebViewController, WebViewError, WebViewEvent, WebViewHandle, WebViewOpenError, assets, bridge,
};

use crate::contract::{NativeLeaf, RenderContext};

/// The page-visible global the bridge script calls — `bridge::SEND_FUNCTION`,
/// which is also the name the script-message transport registers under.
#[cfg(feature = "webview")]
const SEND_FUNCTION: &str = bridge::SEND_FUNCTION;

/// A navigation load failure reported to the capture [`ContentLedger`].
#[cfg(feature = "webview")]
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct WebViewLoadError(String);

/// The page load currently owed to a capture, paired with the `WKNavigation`
/// that owns it so a superseded load's cancellation cannot fail its successor.
#[cfg(feature = "webview")]
struct OwedNavigation {
    navigation: Option<Retained<web_kit::WKNavigation>>,
    owed: OwedContent,
}

#[cfg(feature = "webview")]
impl OwedNavigation {
    fn matches(&self, navigation: Option<&web_kit::WKNavigation>) -> bool {
        match (self.navigation.as_deref(), navigation) {
            (Some(tracked), Some(incoming)) => core::ptr::eq(tracked, incoming),
            _ => true,
        }
    }
}

/// What the handle and the kit's delegate closures share.
///
/// The kit closures capture `Weak`s into this — a callback that outlives its
/// web view has no state left to touch, which is exactly what upgrading
/// answers. `view` is a `OnceCell`: the controller is constructed with
/// closures that already point at this state, so it arrives last.
#[cfg(feature = "webview")]
struct Shared {
    /// The kit controller; set once the `Handlers` closing over this state
    /// exist, before any callback can fire.
    view: OnceCell<web_kit::WebViewController>,
    /// `BackendEvent` subscribers.
    watchers: WatcherSet<BackendEvent>,
    /// Page-callable handlers by name; registering a name twice replaces.
    handlers: RefCell<BTreeMap<String, Rc<ScriptMessageHandler>>>,
    /// Which documents may reach the bridge, fixed at creation; checked
    /// per message and per navigation.
    bridge_origins: OriginPolicy,
    /// The last emitted `WillNavigate` URL — `emitWillNavigate`'s dedupe.
    last_navigation: RefCell<Option<String>>,
    /// `WebViewWrapper.redirectsEnabled`.
    redirects_enabled: Cell<bool>,
    /// The policy deciding navigations the page initiates; `None` allows
    /// them all.
    navigation_policy: Option<NavigationPolicy>,
    /// Navigations the policy already answered: `go_to`, the history
    /// commands, `reload` and the in-place reroutes record the
    /// `WKNavigation` each one started, and every navigation the policy
    /// allows joins them — the policy never sees a load the application
    /// issued nor a redirect a decided navigation follows.
    answered: web_kit::AnsweredNavigations,
    /// The redirect signal and its guard, for `set_redirects_enabled`.
    redirects: RefCell<Option<(Computed<bool>, BoxWatcherGuard)>>,
    /// Whether the `__wateruiSend` script-message handler is registered —
    /// one handler serves every `WaterUI` handler name, so it goes in once.
    transport_registered: Cell<bool>,
    /// Whether the document being loaded is one the admission policy
    /// admits. `WKUserContentController` has no per-origin injection
    /// filter, so the filter is the injection itself: the scripts are
    /// rebuilt for every main-frame navigation and on every server
    /// redirect, and installed only when its destination is admitted.
    bridge_admitted: Cell<bool>,
    /// Keyed user scripts — the creation-time ones, then those injected
    /// later. Replacement rebuilds the whole list, and the order is kept so a
    /// replaced script runs where it always did. Transport and bridge are not
    /// keyed: every rebuild puts them first.
    scripts: RefCell<DocumentScripts>,
    /// The capture environment when mounted under a [`ContentLedger`];
    /// `None` outside a capture, so running apps record nothing.
    capture_env: Option<Environment>,
    /// The page load currently owed to the capture ledger, if any.
    owed: RefCell<Option<OwedNavigation>>,
}

#[cfg(feature = "webview")]
impl Shared {
    /// The kit controller.
    fn view(&self) -> &web_kit::WebViewController {
        self.view
            .get()
            .expect("the controller is installed before any callback can run")
    }

    /// `emitEvent` — every user-facing event wraps in `BackendEvent::Event`.
    fn emit(&self, event: WebViewEvent) {
        self.watchers.emit(&BackendEvent::Event(event));
    }

    /// `emitStateChanged` — the navigation-state event is not user-facing.
    fn emit_state_changed(&self) {
        self.watchers.emit(&BackendEvent::NavigationState {
            can_go_back: self.view().can_go_back(),
            can_go_forward: self.view().can_go_forward(),
        });
    }

    /// `emitWillNavigate`: empty URLs never emit, and a repeat of the last
    /// navigation only emits for the action kinds that legitimately reload
    /// the same URL.
    fn emit_will_navigate(&self, url: &str, allow_repeat: bool) {
        if url.is_empty() {
            return;
        }
        {
            let mut last = self.last_navigation.borrow_mut();
            if !allow_repeat && last.as_deref() == Some(url) {
                return;
            }
            *last = Some(url.to_string());
        }
        if let Some(url) = parse_url(url) {
            self.emit(WebViewEvent::WillNavigate { url });
        }
    }

    /// Emits a `Redirect` between two engine-reported URLs; one that does
    /// not parse drops the event.
    fn emit_redirect(&self, from: &str, to: &str) {
        if let (Some(from), Some(to)) = (parse_url(from), parse_url(to)) {
            self.emit(WebViewEvent::Redirect { from, to });
        }
    }

    /// Registers the single `__wateruiSend` script-message handler every
    /// bridge message rides.
    ///
    /// The registration is `WKScriptMessageHandlerWithReply`: the reply each
    /// message earns travels the channel `WebKit` binds to the sending
    /// document, so a document that navigated away mid-await cannot receive
    /// an answer meant for it — and cannot donate one to its successor. The
    /// handler itself is unconditional: what a non-admitted document never
    /// receives is `__wateruiSend`'s JavaScript shim, and a page that
    /// reaches the transport anyway is refused by `frame_may_use_bridge`.
    fn ensure_transport_registered(self: &Rc<Self>) {
        if self.transport_registered.replace(true) {
            return;
        }
        let shared = Rc::downgrade(self);
        self.view().add_script_message_handler(
            SEND_FUNCTION,
            Rc::new(move |message, reply| {
                let Some(shared) = shared.upgrade() else {
                    // `reply`'s `Drop` still answers the document, since
                    // `WebKit` requires the channel to be used once.
                    return;
                };
                shared.on_script_message(&message, reply);
            }),
        );
    }

    /// Whether a document at `url` may be given the bridge — the
    /// [`OriginPolicy`] decides, which is the same policy that authenticates
    /// bridge messages in `frame_may_use_bridge`.
    ///
    /// The URL is parsed with `FromStr`, not `Url::parse`: the policy's own
    /// `allows` handles `file:` documents and `BridgeOrigins::Any`, which
    /// `Url::parse`'s web-only filter would refuse before the policy could
    /// see them.
    fn admits(&self, url: &str) -> bool {
        url.parse::<Url>()
            .is_ok_and(|url| self.bridge_origins.allows(&url))
    }

    /// Re-decides whether the document at `url` gets the bridge and rebuilds
    /// the injected scripts to match.
    fn admit_document(&self, url: &str) {
        self.bridge_admitted.set(self.admits(url));
        self.rebuild_user_scripts();
    }

    /// Installs the scripts the document being loaded may run.
    ///
    /// `WKUserContentController` can only remove its scripts as a set, so a
    /// rebuild starts from empty — which is also what makes replacing a
    /// keyed script work. A document outside the policy gets no transport,
    /// no bridge and no keyed scripts — the application's scripts and the
    /// mirrored-state declarations among them.
    /// Transport goes first, since the shared bridge script calls the
    /// `__wateruiSend` it defines.
    fn rebuild_user_scripts(&self) {
        self.view().remove_all_user_scripts();
        if !self.bridge_admitted.get() {
            return;
        }
        self.view().add_user_script(
            bridge::WEBKIT_TRANSPORT,
            web_kit::InjectionTime::DocumentStart,
            true,
        );
        self.view().add_user_script(
            DOCUMENT_START_SCRIPT,
            web_kit::InjectionTime::DocumentStart,
            true,
        );
        for entry in self.scripts.borrow().iter() {
            self.view()
                .add_user_script(entry.source(), injection_time(entry.time()), true);
        }
    }

    /// `injectScript` — keyed replacement that preserves each key's original
    /// position, since `WKUserContentController` has no per-script removal.
    fn inject_script(&self, script: UserScript) {
        self.scripts.borrow_mut().inject(script);
        self.rebuild_user_scripts();
    }

    /// `frameMayUseBridge`: main frame only, origin authenticated by the
    /// engine and matched against the policy's rules.
    fn frame_may_use_bridge(&self, message: &web_kit::ScriptMessage) -> bool {
        if !message.frame_is_main {
            return false;
        }
        let candidate = origin_candidate(
            &message.frame_scheme,
            &message.frame_host,
            message.frame_port,
        );
        self.bridge_origins.allows_origin(&candidate)
    }

    /// `handleScriptMessage`: authenticate the frame, parse the envelope,
    /// dispatch by name; anything else is a rejected promise, not a panic —
    /// page script reaches this transport directly.
    ///
    /// Every path answers through `reply`: `WebKit` requires the reply
    /// channel to be used exactly once, which [`web_kit::ScriptReply`]
    /// enforces by construction.
    fn on_script_message(&self, message: &web_kit::ScriptMessage, reply: web_kit::ScriptReply) {
        if !self.frame_may_use_bridge(message) {
            tracing::warn!(
                "a document outside the bridge origin policy tried to call a WaterUI handler"
            );
            reply.reject("this document is not allowed to use the WaterUI bridge");
            return;
        }
        let Some(body) = message.body.as_deref() else {
            tracing::warn!("WaterUI bridge received a non-string message body");
            reply.reject("the WaterUI bridge takes a string message body");
            return;
        };
        let request = match bridge::Request::parse(body) {
            Ok(request) => request,
            Err(error) => {
                tracing::warn!(%error, "WaterUI bridge rejected a malformed envelope");
                reply.reject(&error.to_string());
                return;
            }
        };
        // Release the borrow before invoking: a handler may register or
        // remove handlers on the same view.
        let handler = self.handlers.borrow().get(request.name()).map(Rc::clone);
        let Some(handler) = handler else {
            tracing::warn!(
                handler = %request.name(),
                "page script called a WaterUI handler that is not registered"
            );
            reply.resolve(
                &bridge::Reply::failure(&format!("no WaterUI handler named `{}`", request.name()))
                    .to_json(),
            );
            return;
        };

        // Handlers are asynchronous; the page's promise settles when the
        // future completes. The reply needs no view: the channel answers the
        // document that asked, and `ScriptReply`'s `Drop` covers a view that
        // died mid-await.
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

/// The `WebViewHandle` a `WkWebViewHandle` hands out — the `WebViewWrapper`
/// FFI surface, implemented directly on the kit controller.
#[cfg(feature = "webview")]
pub struct WkWebViewHandle {
    shared: Rc<Shared>,
}

#[cfg(feature = "webview")]
impl core::fmt::Debug for WkWebViewHandle {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WkWebViewHandle").finish_non_exhaustive()
    }
}

#[cfg(feature = "webview")]
impl WkWebViewHandle {
    /// Creates a handle owning a fresh kit controller.
    ///
    /// `scheme` is the `waterui://localhost` interception to register while
    /// the `WKWebViewConfiguration` exists — it cannot be added later. The
    /// admission rules and the creation-time scripts are in place before the
    /// view loads anything.
    fn new(
        mtm: MainThreadMarker,
        scheme: Option<web_kit::SchemeHandler>,
        bridge_origins: OriginPolicy,
        scripts: DocumentScripts,
        navigation_policy: Option<NavigationPolicy>,
        capture_env: Option<Environment>,
    ) -> Self {
        let shared = Rc::new(Shared {
            view: OnceCell::new(),
            watchers: WatcherSet::new(),
            handlers: RefCell::new(BTreeMap::new()),
            bridge_origins,
            last_navigation: RefCell::new(None),
            // `WebViewWrapper`'s default: redirects allowed.
            redirects_enabled: Cell::new(true),
            navigation_policy,
            answered: web_kit::AnsweredNavigations::new(),
            redirects: RefCell::new(None),
            transport_registered: Cell::new(false),
            bridge_admitted: Cell::new(false),
            scripts: RefCell::new(scripts),
            capture_env,
            owed: RefCell::new(None),
        });
        let weak = Rc::downgrade(&shared);

        let handlers = web_kit::Handlers {
            reads_main_frame_navigation: shared.navigation_policy.is_some(),
            decide_action: Some(Box::new({
                let weak = weak.clone();
                move |_view, info| {
                    let Some(shared) = weak.upgrade() else {
                        return web_kit::Policy::Allow;
                    };
                    shared.decide_action(info)
                }
            })),
            decide_response: Some(Box::new({
                let weak = weak.clone();
                move |_view, info| {
                    let Some(shared) = weak.upgrade() else {
                        return web_kit::Policy::Allow;
                    };
                    shared.decide_response(info)
                }
            })),
            authentication: Some(Box::new({
                let weak = weak.clone();
                move |_view, challenge| {
                    let Some(shared) = weak.upgrade() else {
                        return web_kit::ChallengeDecision::PerformDefault;
                    };
                    shared.decide_authentication(challenge)
                }
            })),
            event: Some(Box::new(move |_view, event| {
                let Some(shared) = weak.upgrade() else {
                    return;
                };
                shared.on_event(event);
            })),
        };

        let controller = web_kit::WebViewController::new(mtm, handlers, scheme);
        shared
            .view
            .set(controller)
            .expect("a controller is installed exactly once");
        Self { shared }
    }

    /// The kit controller.
    pub(crate) fn controller(&self) -> &web_kit::WebViewController {
        self.shared.view()
    }
}

/// `decidePolicyForNavigationAction`.
#[cfg(feature = "webview")]
impl Shared {
    /// Records that a navigation owes its page load to the capture ledger.
    ///
    /// Allocates the new token before dropping any prior one so replacing an
    /// in-flight navigation never lets the ledger's pending count hit zero in
    /// between.
    fn owe_navigation(
        &self,
        detail: impl Into<Cow<'static, str>>,
        navigation: Option<Retained<web_kit::WKNavigation>>,
    ) {
        let Some(env) = self.capture_env.as_ref() else {
            return;
        };
        let Some(owed) = ContentLedger::owe::<WebView>(env, detail) else {
            return;
        };
        let previous = self
            .owed
            .borrow_mut()
            .replace(OwedNavigation { navigation, owed });
        drop(previous);
    }

    /// Fails a navigation that could not even start (for example, when
    /// `WKWebView` rejected the request before creating a `WKNavigation`).
    fn fail_navigation_start(
        &self,
        detail: impl Into<Cow<'static, str>>,
        message: impl Into<String>,
    ) {
        let Some(env) = self.capture_env.as_ref() else {
            return;
        };
        let Some(owed) = ContentLedger::owe::<WebView>(env, detail) else {
            return;
        };
        let previous = self.owed.borrow_mut().take();
        drop(previous);
        owed.fail(WebViewLoadError(message.into()));
    }

    /// Tracks a provisional navigation started by the page or engine when no
    /// matching load is already owed.
    fn track_provisional_navigation(
        &self,
        url: &str,
        navigation: Option<Retained<web_kit::WKNavigation>>,
    ) {
        if self.capture_env.is_none() {
            return;
        }
        let already_tracked = self
            .owed
            .borrow()
            .as_ref()
            .is_some_and(|entry| entry.matches(navigation.as_deref()));
        if already_tracked {
            if let Some(navigation) = navigation
                && let Some(entry) = self.owed.borrow_mut().as_mut()
                && entry.navigation.is_none()
            {
                entry.navigation = Some(navigation);
            }
            return;
        }
        let detail: Cow<'static, str> = if url.is_empty() {
            Cow::Borrowed("navigation")
        } else {
            Cow::Owned(url.to_owned())
        };
        self.owe_navigation(detail, navigation);
    }

    /// Resolves the owed page load when its tracked navigation finishes.
    fn finish_navigation(&self, navigation: Option<&web_kit::WKNavigation>) {
        let matched = {
            let mut slot = self.owed.borrow_mut();
            if slot.as_ref().is_some_and(|entry| entry.matches(navigation)) {
                slot.take()
            } else {
                None
            }
        };
        if let Some(entry) = matched {
            entry.owed.fulfil();
        }
    }

    /// Fails the owed page load when its tracked navigation fails.
    fn fail_navigation(&self, navigation: Option<&web_kit::WKNavigation>, message: &str) {
        let matched = {
            let mut slot = self.owed.borrow_mut();
            if slot.as_ref().is_some_and(|entry| entry.matches(navigation)) {
                slot.take()
            } else {
                None
            }
        };
        if let Some(entry) = matched {
            entry.owed.fail(WebViewLoadError(message.to_owned()));
        }
    }

    /// Releases any currently owed navigation without failing (e.g. `stop`).
    fn clear_owed(&self) {
        let previous = self.owed.borrow_mut().take();
        drop(previous);
    }

    /// A load the application issued is recorded by the `WKNavigation` the
    /// call returned — the same object its action later reports as
    /// `mainFrameNavigation`, so the policy never sees it or the redirects
    /// it follows. `None` starts nothing: a `go_back` with no previous
    /// entry leaves none.
    ///
    /// Recorded only while a policy is installed: without one the action's
    /// navigation is never read and nothing asks whether it was answered.
    fn app_load(&self, navigation: Option<&web_kit::WKNavigation>) {
        if self.navigation_policy.is_none() {
            return;
        }
        if let Some(navigation) = navigation {
            self.answered.answer(navigation);
        }
    }

    /// The navigation policy's answer to a page-initiated navigation:
    /// whether the engine proceeds. `OpenExternally` has already been
    /// carried out by [`NavigationPolicy::allows`] when it answers `false`.
    /// An action naming no URL is allowed — nothing would navigate anyway; one
    /// naming a URL the policy cannot read is refused, as the policy cannot
    /// admit it.
    fn policy_allows(&self, url: Option<&str>, is_main_frame: bool, user_initiated: bool) -> bool {
        let (Some(policy), Some(url)) = (&self.navigation_policy, url) else {
            return true;
        };
        let Some(target) = parse_url(url) else {
            return false;
        };
        policy.allows(&NavigationRequest::new(
            target,
            self.view().url_string().and_then(|url| parse_url(&url)),
            is_main_frame,
            user_initiated,
        ))
    }

    /// `decidePolicyForNavigationAction`: a page-initiated action the policy
    /// refuses is cancelled; a window-open request has no target frame —
    /// emit, load it here, and cancel; a main-frame action emits
    /// `WillNavigate`; loads the application issued bypass the policy.
    fn decide_action(&self, info: &web_kit::ActionInfo) -> web_kit::Policy {
        let action_url = info.url_string();
        let url = action_url.clone().unwrap_or_default();
        let allow_repeat = matches!(
            info.navigation_type,
            web_kit::NavigationType::Reload
                | web_kit::NavigationType::BackForward
                | web_kit::NavigationType::FormSubmitted
                | web_kit::NavigationType::FormResubmitted
        );
        let answered = self.answered.is_answered(info.navigation.as_deref());
        let user_initiated = info.navigation_type == web_kit::NavigationType::LinkActivated;
        if !info.has_target_frame {
            // A targetless action lands in this view's main frame when it is
            // allowed — report it as one, before the in-place reroute.
            if !answered && !self.policy_allows(action_url.as_deref(), true, user_initiated) {
                return web_kit::Policy::Cancel;
            }
            self.emit_will_navigate(&url, allow_repeat);
            let navigation = self.view().load_request(&info.request);
            self.app_load(navigation.as_deref());
            if let Some(navigation) = navigation {
                let detail: Cow<'static, str> = if url.is_empty() {
                    Cow::Borrowed("navigation")
                } else {
                    Cow::Owned(url)
                };
                self.owe_navigation(detail, Some(navigation));
            }
            return web_kit::Policy::Cancel;
        }
        if !answered {
            if !self.policy_allows(action_url.as_deref(), info.target_is_main, user_initiated) {
                return web_kit::Policy::Cancel;
            }
            // An answer given is an answer kept: `WebKit` asks again for
            // every server redirect the navigation follows, and each of
            // those actions carries the same `mainFrameNavigation`.
            if let Some(navigation) = info.navigation.as_deref() {
                self.answered.answer(navigation);
            }
        }
        if info.target_is_main {
            // Document-start scripts have to be chosen before the load
            // begins, and this is the last callback that runs first. The
            // bridge and every keyed script — the mirrored-state seed among
            // them — are installed here or not at all: the seed declares
            // the current value of every exposed `Binding`, so handing it
            // to a page the policy does not admit would publish that state
            // to it. Sub-frame navigations are ignored: the scripts are
            // main-frame only, and letting an iframe decide would let it
            // revoke the main frame's bridge.
            self.admit_document(&url);
            self.emit_will_navigate(&url, allow_repeat);
        }
        web_kit::Policy::Allow
    }

    /// `decidePolicyForNavigationResponse`: a main-frame 3xx while redirects
    /// are disabled emits `Redirect`, stops the load, and cancels.
    fn decide_response(&self, info: &web_kit::ResponseInfo) -> web_kit::Policy {
        if !info.is_main_frame {
            return web_kit::Policy::Allow;
        }
        let Some(status) = info.status_code else {
            return web_kit::Policy::Allow;
        };
        if !(300..400).contains(&status) {
            return web_kit::Policy::Allow;
        }
        if self.redirects_enabled.get() {
            return web_kit::Policy::Allow;
        }
        let to = info
            .redirect_location
            .as_deref()
            .map_or_else(String::new, |location| {
                web_kit::resolve_redirect(&info.url, location)
            });
        self.emit_redirect(&info.url, &to);
        self.view().stop_loading();
        web_kit::Policy::Cancel
    }

    /// `didReceiveAuthenticationChallenge`: a server-trust challenge that
    /// verifies takes the credential; one that does not emits an `Ssl`
    /// error and cancels. Everything else falls to default handling.
    fn decide_authentication(
        &self,
        challenge: &web_kit::ChallengeInfo,
    ) -> web_kit::ChallengeDecision {
        if challenge.method == "NSURLAuthenticationMethodServerTrust"
            && let Some(trust) = challenge.server_trust.as_ref()
        {
            match web_kit::evaluate_server_trust(trust) {
                Ok(()) => return web_kit::ChallengeDecision::UseCredential,
                Err(message) => {
                    if let Some(url) = parse_url(&challenge.current_url) {
                        self.emit(WebViewEvent::Error(WebViewError::Ssl {
                            url,
                            message: Str::from(message),
                        }));
                    }
                    return web_kit::ChallengeDecision::Cancel;
                }
            }
        }
        web_kit::ChallengeDecision::PerformDefault
    }

    /// The notification events the delegate emits.
    fn on_event(&self, event: web_kit::Event) {
        match event {
            web_kit::Event::StartedProvisional(navigation) => {
                let url = self.view().url_string().unwrap_or_default();
                self.track_provisional_navigation(&url, navigation);
                self.emit_will_navigate(&url, false);
                self.emit(WebViewEvent::Loading { progress: 0.0 });
                self.emit_state_changed();
            }
            web_kit::Event::ServerRedirect => {
                let to = self.view().url_string().unwrap_or_default();
                let from = self.last_navigation.borrow().clone().unwrap_or_default();
                if !self.redirects_enabled.get() {
                    self.emit_redirect(&from, &to);
                    self.view().stop_loading();
                    return;
                }
                // `WebKit` asks `decidePolicyForNavigationAction` again for
                // every server redirect, so the document's admission was
                // already re-decided there — only the events remain here.
                self.emit_will_navigate(&to, true);
            }
            web_kit::Event::Finished(navigation) => {
                self.finish_navigation(navigation.as_deref());
                self.emit(WebViewEvent::Loaded);
                self.emit_state_changed();
            }
            web_kit::Event::Failed {
                navigation,
                message,
            }
            | web_kit::Event::ProvisionalFailed {
                navigation,
                message,
            } => {
                self.fail_navigation(navigation.as_deref(), &message);
                self.emit(WebViewEvent::Error(WebViewError::LoadFailed(Str::from(
                    message,
                ))));
            }
            web_kit::Event::Progress(progress) => {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "progress is a 0–1 ratio; f32 holds it exactly"
                )]
                self.emit(WebViewEvent::Loading {
                    progress: progress as f32,
                });
            }
            web_kit::Event::TitleChanged(title) => {
                self.watchers
                    .emit(&BackendEvent::TitleChanged(Str::from(title)));
            }
            web_kit::Event::UrlChanged(url) => {
                if let Some(url) = parse_url(&url) {
                    self.watchers.emit(&BackendEvent::UrlChanged(url));
                }
                self.emit_state_changed();
            }
            web_kit::Event::OpenRequest(request) => {
                // The in-place reroute of an action `decide_action` already
                // answered — the policy is not consulted twice.
                let navigation = self.view().load_request(&request);
                self.app_load(navigation.as_deref());
                if let Some(navigation) = navigation {
                    let detail = self
                        .view()
                        .url_string()
                        .filter(|url| !url.is_empty())
                        .map_or(Cow::Borrowed("navigation"), Cow::Owned);
                    self.owe_navigation(detail, Some(navigation));
                }
            }
        }
    }
}

#[cfg(feature = "webview")]
impl WebViewHandle for WkWebViewHandle {
    fn go_back(&self) {
        let navigation = self.controller().go_back();
        self.shared.app_load(navigation.as_deref());
        if let Some(navigation) = navigation {
            let detail = self
                .controller()
                .url_string()
                .filter(|url| !url.is_empty())
                .map_or(Cow::Borrowed("history back"), Cow::Owned);
            self.shared.owe_navigation(detail, Some(navigation));
        }
    }

    fn go_forward(&self) {
        let navigation = self.controller().go_forward();
        self.shared.app_load(navigation.as_deref());
        if let Some(navigation) = navigation {
            let detail = self
                .controller()
                .url_string()
                .filter(|url| !url.is_empty())
                .map_or(Cow::Borrowed("history forward"), Cow::Owned);
            self.shared.owe_navigation(detail, Some(navigation));
        }
    }

    fn go_to(&self, url: &Url) {
        let navigation = self.controller().load_url(url.as_str());
        self.shared.app_load(navigation.as_deref());
        if let Some(navigation) = navigation {
            self.shared
                .owe_navigation(url.as_str().to_owned(), Some(navigation));
        } else {
            self.shared.fail_navigation_start(
                url.as_str().to_owned(),
                format!("WKWebView could not start navigation to {}", url.as_str()),
            );
        }
    }

    fn stop(&self) {
        self.shared.clear_owed();
        self.controller().stop_loading();
    }

    fn refresh(&self) {
        let navigation = self.controller().reload();
        self.shared.app_load(navigation.as_deref());
        if let Some(navigation) = navigation {
            let detail = self
                .controller()
                .url_string()
                .filter(|url| !url.is_empty())
                .map_or(Cow::Borrowed("reload"), Cow::Owned);
            self.shared.owe_navigation(detail, Some(navigation));
        }
    }

    fn set_user_agent(&self, user_agent: &str) {
        let trimmed = user_agent.trim();
        self.controller()
            .set_custom_user_agent((!trimmed.is_empty()).then_some(trimmed));
    }

    fn can_go_back(&self) -> bool {
        self.controller().can_go_back()
    }

    fn can_go_forward(&self) -> bool {
        self.controller().can_go_forward()
    }

    fn inject_script(&self, key: &str, script: &str, time: ScriptInjectionTime) {
        self.shared
            .inject_script(UserScript::new(key.to_string(), script.to_string(), time));
    }

    fn add_handler(&self, name: &str, handler: Box<ScriptMessageHandler>) {
        self.shared
            .handlers
            .borrow_mut()
            .insert(name.to_string(), Rc::from(handler));
        self.shared.ensure_transport_registered();
    }

    fn remove_handler(&self, name: &str) {
        self.shared.handlers.borrow_mut().remove(name);
    }

    fn set_cookie(&self, cookie: Cookie<'static>) {
        let header = cookie.to_string();
        if let Err(error) = self.controller().set_cookie_header(&header) {
            tracing::error!(
                "WebView received an invalid Set-Cookie value: {error}; the cookie is not set"
            );
        }
    }

    fn set_redirects_enabled(&self, enabled: impl Signal<Output = bool>) {
        let enabled = Computed::new(enabled);
        self.shared.redirects_enabled.set(enabled.snapshot());
        let shared = Rc::clone(&self.shared);
        let guard = enabled.watch(move |context| {
            shared.redirects_enabled.set(context.into_value());
        });
        self.shared.redirects.replace(Some((enabled, guard)));
    }

    fn watch(&self, watcher: impl Fn(BackendEvent) + 'static) -> WatcherGuard {
        self.shared.watchers.insert(watcher)
    }

    #[expect(
        clippy::future_not_send,
        reason = "WebKit and WaterUI view state are confined to the UI thread"
    )]
    async fn get_cookies(&self) -> Result<Vec<Cookie<'static>>, waterui_core::Error> {
        let (sender, receiver) = async_channel::bounded(1);
        self.controller().all_cookies(move |records| {
            let cookies = records
                .into_iter()
                .map(cookie_record::into_cookie)
                .collect::<Result<Vec<_>, _>>();
            let _ = sender.try_send(cookies);
        });
        receiver.recv().await.map_err(|error| {
            waterui_core::Error::msg(format!(
                "the WKWebView cookie query ended without an answer: {error}"
            ))
        })?
    }

    #[expect(
        clippy::future_not_send,
        reason = "WebKit and WaterUI view state are confined to the UI thread"
    )]
    async fn run_javascript(&self, script: &str) -> Result<Str, Str> {
        let (sender, receiver) = async_channel::bounded(1);
        self.controller().evaluate_javascript(
            &waterui_webview::raw_evaluation(script),
            move |result| {
                let _ = sender.try_send(result.map(Str::from).map_err(Str::from));
            },
        );
        receiver.recv().await.unwrap_or_else(|error| {
            Err(Str::from(format!(
                "WebView JavaScript channel closed: {error}"
            )))
        })
    }

    #[expect(
        clippy::future_not_send,
        reason = "WebKit and WaterUI view state are confined to the UI thread"
    )]
    async fn call_async_javascript(&self, body: &str) -> Result<Str, Str> {
        let (sender, receiver) = async_channel::bounded(1);
        self.controller()
            .call_async_javascript(body, move |result| {
                let _ = sender.try_send(result.map(Str::from).map_err(Str::from));
            });
        receiver.recv().await.unwrap_or_else(|error| {
            Err(Str::from(format!(
                "WebView JavaScript channel closed: {error}"
            )))
        })
    }
}

/// A `CookieRecord` as a `cookie::Cookie` — the same conversion WPE writes,
/// with unknown `SameSite` values dropped like it does.
#[cfg(feature = "webview")]
mod cookie_record {
    use super::{Cookie, web_kit};

    /// Converts the kit's cookie record into the cookie type the handle
    /// contract answers with.
    ///
    /// # Errors
    ///
    /// Fails when `record.expires` names no representable date; the error
    /// names the cookie and the raw value.
    pub(super) fn into_cookie(
        record: web_kit::CookieRecord,
    ) -> Result<Cookie<'static>, waterui_core::Error> {
        let name = record.name;
        let mut builder = Cookie::build((name.clone(), record.value))
            .domain(record.domain)
            .path(record.path)
            .secure(record.secure)
            .http_only(record.http_only);
        if let Some(same_site) = record.same_site {
            match same_site.as_str() {
                "Strict" => builder = builder.same_site(cookie::SameSite::Strict),
                "Lax" => builder = builder.same_site(cookie::SameSite::Lax),
                "None" => builder = builder.same_site(cookie::SameSite::None),
                other => {
                    tracing::warn!(
                        same_site = other,
                        "ignoring an unknown cookie SameSite value"
                    );
                }
            }
        }
        if let Some(seconds) = record.expires {
            builder = builder.expires(waterui_webview::cookie_expiry(&name, seconds)?);
        }
        Ok(builder.build())
    }
}

/// The Apple platform [`WebViewController`] backed by `WKWebView`.
#[cfg(feature = "webview")]
#[derive(Debug, Clone, Copy, Default)]
pub struct AppleWebViewController;

#[cfg(feature = "webview")]
impl AppleWebViewController {
    fn open_in_env(
        config: WebViewConfig,
        env: Option<&Environment>,
    ) -> Result<WkWebViewHandle, WebViewOpenError> {
        let mtm = MainThreadMarker::new().ok_or(WebViewOpenError::MainThreadRequired)?;
        // Interception can only be registered while the configuration is
        // being assembled, so the asset server arrives at creation.
        let scripts = DocumentScripts::new(&config);
        let (asset_server, bridge_origins, navigation_policy, ..) = config.into_parts();
        let scheme = asset_server.as_ref().map(asset_scheme);
        let capture_env = env
            .filter(|env| env.get::<ContentLedger>().is_some())
            .cloned();
        Ok(WkWebViewHandle::new(
            mtm,
            scheme,
            bridge_origins,
            scripts,
            navigation_policy,
            capture_env,
        ))
    }
}

#[cfg(feature = "webview")]
impl WebViewController for AppleWebViewController {
    type Handle = WkWebViewHandle;

    fn open(&self, config: WebViewConfig) -> Result<Self::Handle, WebViewOpenError> {
        Self::open_in_env(config, None)
    }

    fn asset_origin(&self) -> Option<Url> {
        Some(Url::new(ASSET_ORIGIN))
    }
}

/// Internal controller wrapper passing the mount's [`Environment`] into
/// `WkWebViewHandle` so initial navigation issued inside `WebViewOpen::open_with`
/// records its owed content in any installed [`ContentLedger`] immediately.
#[cfg(feature = "webview")]
struct CaptureWebViewController {
    capture_env: Option<Environment>,
}

#[cfg(feature = "webview")]
impl WebViewController for CaptureWebViewController {
    type Handle = WkWebViewHandle;

    fn open(&self, config: WebViewConfig) -> Result<Self::Handle, WebViewOpenError> {
        AppleWebViewController::open_in_env(config, self.capture_env.as_ref())
    }

    fn asset_origin(&self) -> Option<Url> {
        AppleWebViewController.asset_origin()
    }
}

/// The compile-time selected [`WebViewController`] for this feature set.
#[cfg(feature = "webview")]
pub type SelectedWebViewController = AppleWebViewController;

/// The compile-time selected [`WebViewController`] for macOS `webview-cef`.
#[cfg(all(not(feature = "webview"), target_os = "macos", feature = "webview-cef"))]
pub type SelectedWebViewController = waterui_browser_cef::CefController;

/// Fallback [`WebViewController`] when `waterui/webview` is unified without an
/// engine feature enabled on `waterui-apple`.
#[cfg(all(
    waterui_feature = "webview",
    not(any(feature = "webview", all(target_os = "macos", feature = "webview-cef")))
))]
pub type SelectedWebViewController = waterui_webview::UnavailableWebViewController;

/// Returns the compile-time selected [`SelectedWebViewController`].
#[cfg(feature = "webview")]
#[must_use]
pub const fn selected_controller() -> SelectedWebViewController {
    AppleWebViewController
}

/// Returns the compile-time selected [`SelectedWebViewController`].
#[cfg(all(not(feature = "webview"), target_os = "macos", feature = "webview-cef"))]
#[must_use]
pub fn selected_controller() -> SelectedWebViewController {
    waterui_browser_cef::webview_controller()
}

/// Returns the compile-time selected [`SelectedWebViewController`].
#[cfg(all(
    waterui_feature = "webview",
    not(any(feature = "webview", all(target_os = "macos", feature = "webview-cef")))
))]
#[must_use]
pub const fn selected_controller() -> SelectedWebViewController {
    waterui_webview::UnavailableWebViewController
}

/// The kit's spelling of an injection time.
#[cfg(feature = "webview")]
const fn injection_time(time: ScriptInjectionTime) -> web_kit::InjectionTime {
    match time {
        ScriptInjectionTime::DocumentStart => web_kit::InjectionTime::DocumentStart,
        ScriptInjectionTime::DocumentEnd => web_kit::InjectionTime::DocumentEnd,
    }
}

/// A URL the event payloads carry. A string the web engine reports that does
/// not parse is logged and answers `None`: the event it belongs to is dropped.
#[cfg(feature = "webview")]
fn parse_url(string: &str) -> Option<Url> {
    match string.parse() {
        Ok(url) => Some(url),
        Err(error) => {
            tracing::error!("the web view engine reported an unparseable URL {string:?}: {error}");
            None
        }
    }
}

/// The leaf's layout face: `WuiWebViewComponent.sizeThatFits` — the
/// proposal's axes where given, 320×480 otherwise, stretching both ways.
struct WebViewSubView;

impl core::fmt::Debug for WebViewSubView {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WebViewSubView").finish()
    }
}

impl SubView for WebViewSubView {
    fn resolve_extent(
        &self,
        bounds: Rect,
        proposal: ProposalSize,
    ) -> Result<ResolvedExtent, LayoutError> {
        ResolvedExtent::centred(bounds, self.measure(proposal).size)
    }

    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        ViewDimensions::new(Size::new(
            proposal.width.unwrap_or(320.0),
            proposal.height.unwrap_or(480.0),
        ))
    }

    fn stretch_axis(&self) -> StretchAxis {
        StretchAxis::Both
    }

    fn priority(&self) -> i32 {
        0
    }
}

fn realize_unavailable(ctx: &RenderContext<'_>) -> NativeLeaf {
    let host = HostView::new(ctx.mtm(), cocoa_ui::Rect::ZERO);
    NativeLeaf::new(&*host, WebViewSubView)
}

/// The `webview` realization: mounts the `WKWebView` opened from `open`, keeping
/// the `WebView` — and with it the event, navigation and signal subscriptions —
/// alive for the leaf's life.
#[cfg(feature = "webview")]
pub fn realize_web_view(open: waterui_webview::WebViewOpen, ctx: &RenderContext<'_>) -> NativeLeaf {
    let capture_env = ctx
        .env()
        .get::<ContentLedger>()
        .is_some()
        .then(|| ctx.env().clone());
    let controller = CaptureWebViewController { capture_env };
    let Some(opened) = open.open_with(&controller, ctx.env()) else {
        return realize_unavailable(ctx);
    };
    let mut leaf = NativeLeaf::new(&**opened.handle().controller().view(), WebViewSubView);
    // The component owns the subscriptions that drive `can_go_back`,
    // `can_go_forward` and the event signal; dropping it would leave a
    // live view whose reactive state had gone dead.
    leaf.keep(opened.into_webview());
    leaf
}

/// The `webview-cef` realization on macOS: renders the CEF page directly as GPU
/// content through `waterui-browser-cef`.
#[cfg(all(not(feature = "webview"), target_os = "macos", feature = "webview-cef"))]
pub fn realize_web_view(open: waterui_webview::WebViewOpen, ctx: &RenderContext<'_>) -> NativeLeaf {
    let Some(opened) = open.open_with(&selected_controller(), ctx.env()) else {
        return realize_unavailable(ctx);
    };
    ctx.render(waterui_browser_cef::webview(opened, ctx.env()))
}

/// Fallback realization when `waterui/webview` is active without an engine feature.
#[cfg(all(
    waterui_feature = "webview",
    not(any(feature = "webview", all(target_os = "macos", feature = "webview-cef")))
))]
pub fn realize_web_view(open: waterui_webview::WebViewOpen, ctx: &RenderContext<'_>) -> NativeLeaf {
    let _ = open.open_with(&selected_controller(), ctx.env());
    realize_unavailable(ctx)
}

/// The `SchemeHandler` an `asset_origin` view registers — `AssetSchemeHandler`,
/// routing through `assets::dispatch` so method enforcement and traversal
/// refusal are the shared implementation's.
#[cfg(feature = "webview")]
fn asset_scheme(server: &assets::AssetServer) -> web_kit::SchemeHandler {
    let server = Arc::clone(server);
    web_kit::SchemeHandler {
        scheme: String::from(ASSET_SCHEME),
        host: String::from(ASSET_HOST),
        respond: Arc::new(move |request: &web_kit::SchemeRequest| {
            let response = assets::dispatch(
                &server,
                &request.method,
                &request.path,
                request.query.as_deref().or(Some("")),
            );
            let (status, headers, body) = response.into_parts();
            web_kit::SchemeResponse {
                status,
                headers: headers
                    .iter()
                    .map(|(name, value)| (name.to_string(), value.to_string()))
                    .collect(),
                body,
            }
        }),
    }
}

/// The `scheme://host[:port]` candidate `frame_may_use_bridge` matches —
/// `WebViewWrapper.frameMayUseBridge`'s formatting: the port only when the
/// engine reports a non-default one.
#[cfg(feature = "webview")]
fn origin_candidate(scheme: &str, host: &str, port: i64) -> String {
    if port == 0 {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}:{port}")
    }
}

#[cfg(all(test, feature = "webview"))]
mod tests {
    use super::*;

    #[test]
    fn origin_candidate_formats_port_only_when_explicit() {
        assert_eq!(
            origin_candidate("https", "example.com", 0),
            "https://example.com"
        );
        assert_eq!(
            origin_candidate("https", "example.com", 8443),
            "https://example.com:8443"
        );
    }

    #[test]
    fn origin_policy_matches_candidates() {
        use waterui_webview::BridgeOrigins;
        let initial: Url = "http://localhost:3000/app".parse().expect("parses");
        let policy = OriginPolicy::new(BridgeOrigins::Initial, &initial);

        // `frame_may_use_bridge` formats what the engine reports; the policy
        // matches the port-bearing origin, not a port-stripped one.
        assert!(policy.allows_origin(&origin_candidate("http", "localhost", 3000)));
        assert!(!policy.allows_origin(&origin_candidate("http", "localhost", 0)));
        assert!(!policy.allows_origin(&origin_candidate("https", "localhost", 3000)));
    }

    #[test]
    fn cookie_record_roundtrips_attributes() {
        let record = web_kit::CookieRecord {
            name: String::from("session"),
            value: String::from("abc"),
            domain: String::from("example.com"),
            path: String::from("/"),
            expires: Some(4_102_444_800.0),
            secure: true,
            http_only: true,
            same_site: Some(String::from("Strict")),
        };
        let cookie = cookie_record::into_cookie(record).expect("the expiry is representable");
        let header = cookie.to_string();
        assert!(header.contains("session=abc"));
        assert!(header.contains("Domain=example.com"));
        assert!(header.contains("Path=/"));
        assert!(header.contains("Secure"));
        assert!(header.contains("HttpOnly"));
        assert!(header.contains("SameSite=Strict"));
        assert!(header.contains("Expires="));
    }

    #[test]
    fn cookie_record_ignores_unknown_same_site() {
        let record = web_kit::CookieRecord {
            name: String::from("a"),
            value: String::from("b"),
            domain: String::from("example.com"),
            path: String::from("/"),
            expires: None,
            secure: false,
            http_only: false,
            same_site: Some(String::from("Unrecognized")),
        };
        assert!(
            !cookie_record::into_cookie(record)
                .expect("no expiry is a session cookie")
                .to_string()
                .contains("SameSite")
        );
    }

    #[test]
    fn bridge_envelope_parse_and_reply() {
        // The transport contract: a JSON envelope parses into id/name/payload,
        // and a reply serializes into the JSON the reply channel hands the page.
        let request =
            bridge::Request::parse(r#"{"id":7,"name":"alert","payload":{"message":"hi"}}"#)
                .expect("a well-formed envelope parses");
        assert_eq!(request.id(), 7);
        assert_eq!(request.name(), "alert");

        let json = bridge::Reply::failure("boom").to_json();
        assert!(json.contains("boom"));
    }
}
