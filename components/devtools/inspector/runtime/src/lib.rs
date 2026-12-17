//! Runtime endpoint that streams diagnostics to the Inspector app.
//!
//! # Nothing is produced unobserved
//!
//! The endpoint is subscription-driven. Every producer — the task probe, the
//! rendering backend, the reactive-graph bridge, the log layer — asks whether
//! anyone wants its channel before it spends anything. With no inspector
//! attached the cost is one relaxed atomic load per would-be event.
//!
//! # Wiring
//!
//! A backend takes the pieces it can feed and ignores the rest:
//!
//! ```rust
//! let Some(inspector) = waterui_inspector_runtime::maybe_init_from_env("my-backend") else {
//!     return;
//! };
//! let probe = inspector.task_probe();             // main-thread occupancy
//! let frames = inspector.frame_recorder();        // per-frame timings
//! let trees = inspector.tree_recorder();          // accessibility tree
//! let layer = inspector.tracing_layer();          // tracing records
//! # #[cfg(feature = "signals")]
//! let _scope = inspector.observe_signals();       // reactive graph, main thread
//! ```

use std::fmt::Write as _;
use std::io;
use std::net::TcpListener;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use waterui_core::Environment;
use waterui_inspector_protocol::discovery::Advertisement;
use waterui_inspector_protocol::{ChannelSet, TargetInfo};

mod hub;
mod logs;
mod recorder;
mod server;
/// The reactive-graph bridge only exists when `nami` is built with graph
/// observability; without it there is no observer trait to implement.
#[cfg(feature = "signals")]
mod signals;
mod tasks;

use hub::EventHub;
/// The wire protocol this endpoint speaks.
///
/// Re-exported because the public API is stated in its terms — inspecting an
/// element names a [`protocol::NodeId`] — and a caller cannot depend on the
/// protocol crate just to say which node it means.
pub use waterui_inspector_protocol as protocol;

pub use logs::{
    FIELD_NODE_ID, FIELD_SIGNAL_ID, FIELD_TASK_NAME, InspectorLayer, node_span, signal_span,
    task_span,
};
pub use recorder::{FrameRecorder, TreeRecorder};
pub use tasks::TaskProbe;

/// How long a connecting peer has to complete the handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

const DEFAULT_HOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const DEFAULT_PORT: u16 = 0;
const DEFAULT_TASK_WINDOW_MS: u64 = 100;
const DEFAULT_STALL_RATIO: f64 = 0.90;

/// Where the endpoint is listening and the token required to talk to it.
#[derive(Clone)]
#[non_exhaustive]
pub struct InspectorEndpointInfo {
    /// Bound socket address.
    addr: SocketAddr,
    /// One-time token clients must present.
    token: String,
}

impl InspectorEndpointInfo {
    /// Bound socket address.
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// One-time token clients must present.
    #[must_use]
    pub const fn token(&self) -> &str {
        self.token.as_str()
    }
}

// The token is a credential: it travels in the advertisement and the
// `Hello`, never into diagnostics.
impl std::fmt::Debug for InspectorEndpointInfo {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InspectorEndpointInfo")
            .field("addr", &self.addr)
            .field("token", &"[redacted]")
            .finish()
    }
}

/// Runtime endpoint configuration.
#[derive(Clone)]
#[non_exhaustive]
pub struct InspectorServerConfig {
    /// Address to bind.
    host: IpAddr,
    /// Port to bind; `0` picks an ephemeral one.
    port: u16,
    /// One-time connection token.
    token: String,
    /// How often task occupancy is aggregated and published.
    task_window: Duration,
    /// Fraction of the frame budget above which a poll is reported as a stall.
    stall_ratio: f64,
    /// Name reported to the inspector.
    app_name: String,
    /// What opens an inspector when one is asked for and none is attached.
    launcher: AnyInspectorLauncher,
}

impl InspectorServerConfig {
    /// Replaces what opens an inspector when one is asked for and none is
    /// attached; [`WaterCliLauncher`] unless set.
    pub fn set_launcher(&mut self, launcher: impl InspectorLauncher) {
        self.launcher = AnyInspectorLauncher::new(launcher);
    }

    /// Address to bind.
    #[must_use]
    pub const fn host(&self) -> &IpAddr {
        &self.host
    }

    /// Port to bind; `0` picks an ephemeral one.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// One-time connection token.
    #[must_use]
    pub const fn token(&self) -> &str {
        self.token.as_str()
    }

    /// How often task occupancy is aggregated and published.
    #[must_use]
    pub const fn task_window(&self) -> Duration {
        self.task_window
    }

    /// Fraction of the frame budget above which a poll is reported as a stall.
    #[must_use]
    pub const fn stall_ratio(&self) -> f64 {
        self.stall_ratio
    }

    /// Name reported to the inspector.
    #[must_use]
    pub const fn app_name(&self) -> &str {
        self.app_name.as_str()
    }
}

// The token is a credential: the config carries it to the endpoint,
// never into diagnostics.
impl std::fmt::Debug for InspectorServerConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InspectorServerConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("token", &"[redacted]")
            .field("task_window", &self.task_window)
            .field("stall_ratio", &self.stall_ratio)
            .field("app_name", &self.app_name)
            .finish_non_exhaustive()
    }
}

/// Opens an inspector on an endpoint nobody is attached to.
///
/// [`InspectorRuntime::inspect_node`] and [`InspectorRuntime::open`] call it
/// when no inspector is attached, once the endpoint is listening. A node asked
/// for waits at the endpoint for the first inspector that attaches, so a
/// launcher only has to get one there. [`WaterCliLauncher`] is the default; a
/// configuration chooses another with [`InspectorServerConfig::set_launcher`].
pub trait InspectorLauncher: Send + Sync + 'static {
    /// Opens an inspector that attaches to `endpoint`.
    ///
    /// `project` is the directory of the project the application was built
    /// from, when whoever started the application said where it is: `water
    /// run` sets `WATERUI_PROJECT_DIR`.
    fn launch(&self, endpoint: &InspectorEndpointInfo, project: Option<&Path>);
}

/// The object-safe form of [`InspectorLauncher`] the configuration stores.
trait InspectorLauncherImpl: Send + Sync {
    fn launch_erased(&self, endpoint: &InspectorEndpointInfo, project: Option<&Path>);
}

impl<T: InspectorLauncher> InspectorLauncherImpl for T {
    fn launch_erased(&self, endpoint: &InspectorEndpointInfo, project: Option<&Path>) {
        self.launch(endpoint, project);
    }
}

/// A launcher of any type, shared by every copy of a configuration.
///
/// The default is held without an allocation, so a configuration built by the
/// `const` [`InspectorServerConfig::new`] carries it.
#[derive(Clone)]
struct AnyInspectorLauncher(Option<Arc<dyn InspectorLauncherImpl>>);

impl AnyInspectorLauncher {
    /// [`WaterCliLauncher`].
    const WATER_CLI: Self = Self(None);

    fn new(launcher: impl InspectorLauncher) -> Self {
        Self(Some(Arc::new(launcher)))
    }

    fn launch(&self, endpoint: &InspectorEndpointInfo, project: Option<&Path>) {
        match &self.0 {
            Some(launcher) => launcher.launch_erased(endpoint, project),
            None => WaterCliLauncher.launch(endpoint, project),
        }
    }
}

/// Opens the inspector by running `water inspector` against the endpoint.
///
/// The CLI owns knowing how to build and run the inspector application for
/// this platform, so this asks for it rather than reimplementing any of that.
/// `WATERUI_CLI` names the binary; otherwise it is searched for on `PATH` and
/// in the usual install locations, because an application launched from the
/// Finder does not inherit the shell's `PATH`. Its output is captured and a
/// failure reported through `tracing`, because a launched application's
/// streams do not reach whoever started it.
///
/// On a phone or a simulator there is nothing to launch — the inspector runs
/// on the developer's computer — so the endpoint is reported instead.
#[derive(Debug, Clone, Copy, Default)]
pub struct WaterCliLauncher;

impl InspectorLauncher for WaterCliLauncher {
    fn launch(&self, endpoint: &InspectorEndpointInfo, project: Option<&Path>) {
        if cfg!(any(target_os = "android", target_os = "ios")) {
            tracing::info!(
                target: "waterui::inspector",
                inspector_addr = %endpoint.addr,
                "Inspect requested; the credentials are in the app's private advertisement — attach from your computer with `water inspector`"
            );
            return;
        }

        let Some(cli) = water_cli_path() else {
            tracing::warn!(
                target: "waterui::inspector",
                inspector_addr = %endpoint.addr,
                "Could not find the `water` CLI; attach with `WATERUI_INSPECTOR_TOKEN=<token> water inspector --target <addr>`, or point WATERUI_CLI at the binary"
            );
            return;
        };

        let mut command = std::process::Command::new(&cli);
        command
            .arg("inspector")
            .arg("--target")
            .arg(endpoint.addr.to_string())
            // The credential travels in the child's environment: the CLI
            // accepts no `--token`, because argv is readable by every
            // process on the machine.
            .env("WATERUI_INSPECTOR_TOKEN", &endpoint.token);

        // The CLI builds the inspector against the project it is inspecting, and
        // reads that project from its working directory. A launched application
        // has none worth the name — a macOS app gets `/` — so the project it was
        // told about is passed straight through.
        if let Some(project) = project {
            command.arg("--path").arg(project);
        }

        let addr = endpoint.addr;
        let token = endpoint.token.clone();

        // A launched application's streams do not reach whoever started it, so
        // anything the CLI says about a failure is lost unless it is captured
        // here and reported through the log the developer is already reading.
        command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        match command.spawn() {
            Ok(child) => {
                tracing::info!(
                    target: "waterui::inspector",
                    inspector_addr = %addr,
                    "Launching the inspector"
                );
                // The inspector is built before it can be shown, which takes long
                // enough that a gesture looks ignored while it happens, and it can
                // fail. Dropping the handle would leave both invisible — and leave
                // the child unreaped — so its exit is waited for and reported.
                let waited = thread::Builder::new()
                    .name(String::from("waterui-inspector-launch"))
                    .spawn(move || match child.wait_with_output() {
                        Ok(output) if output.status.success() => tracing::info!(
                            target: "waterui::inspector",
                            inspector_addr = %addr,
                            "The inspector exited"
                        ),
                        Ok(output) => tracing::error!(
                            target: "waterui::inspector",
                            status = %output.status,
                            inspector_addr = %addr,
                            stderr = %redacted_child_output(&output.stderr, &token).trim_end().to_owned(),
                            stdout = %redacted_child_output(&output.stdout, &token).trim_end().to_owned(),
                            "`water inspector` failed"
                        ),
                        Err(error) => tracing::error!(
                            target: "waterui::inspector",
                            error = %error,
                            inspector_addr = %addr,
                            "Lost track of the inspector process"
                        ),
                    });
                if let Err(error) = waited {
                    tracing::warn!(
                        target: "waterui::inspector",
                        error = %error,
                        "Could not watch the inspector process; it is still starting"
                    );
                }
            }
            Err(error) => tracing::warn!(
                target: "waterui::inspector",
                error = %error,
                inspector_addr = %addr,
                "Could not launch `water inspector`; attach manually"
            ),
        }
    }
}

impl InspectorServerConfig {
    /// A configuration binding `host`:`port` (`0` picks an ephemeral port),
    /// accepting `token`, aggregating task occupancy every `task_window`,
    /// reporting polls above `stall_ratio` of the frame budget as stalls, and
    /// advertising itself as `app_name`.
    #[must_use]
    pub const fn new(
        host: IpAddr,
        port: u16,
        token: String,
        task_window: Duration,
        stall_ratio: f64,
        app_name: String,
    ) -> Self {
        Self {
            host,
            port,
            token,
            task_window,
            stall_ratio,
            app_name,
            launcher: AnyInspectorLauncher::WATER_CLI,
        }
    }

    /// Builds a configuration from the environment, if inspection is enabled.
    ///
    /// Inspection is enabled by `WATERUI_INSPECTOR_TOKEN`. Optional settings:
    /// `WATERUI_INSPECTOR_HOST`, `WATERUI_INSPECTOR_PORT`,
    /// `WATERUI_INSPECTOR_TASK_WINDOW_MS`, `WATERUI_INSPECTOR_STALL_RATIO`.
    ///
    /// # Errors
    ///
    /// Returns an error when a variable is present but unparseable. A malformed
    /// setting is a mistake worth reporting rather than quietly ignoring.
    pub fn from_env() -> Result<Option<Self>, String> {
        let Some(token) = std::env::var("WATERUI_INSPECTOR_TOKEN")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        else {
            return Ok(None);
        };

        Ok(Some(Self {
            host: parse_env("WATERUI_INSPECTOR_HOST")?.unwrap_or(DEFAULT_HOST),
            port: parse_env("WATERUI_INSPECTOR_PORT")?.unwrap_or(DEFAULT_PORT),
            token,
            task_window: Duration::from_millis(
                parse_env("WATERUI_INSPECTOR_TASK_WINDOW_MS")?.unwrap_or(DEFAULT_TASK_WINDOW_MS),
            ),
            stall_ratio: parse_env("WATERUI_INSPECTOR_STALL_RATIO")?.unwrap_or(DEFAULT_STALL_RATIO),
            app_name: advertised_application_name(),
            launcher: AnyInspectorLauncher::WATER_CLI,
        }))
    }

    /// The configuration a debug build inspects itself with.
    ///
    /// Returns `None` in a release build: inspection there stays opt-in through
    /// [`Self::from_env`].
    ///
    /// A debug build only *prepares* this; nothing is bound or advertised until
    /// the user asks for the inspector. See [`InspectorRuntime`].
    ///
    /// The token is generated per process, so an endpoint is never open to
    /// whoever happens to reach the port. Where the endpoint listens depends on
    /// who needs to reach it: a desktop application is inspected from the same
    /// machine and binds loopback, while a phone or a simulator is inspected
    /// from the developer's computer and has to be reachable from it.
    #[must_use]
    pub fn for_debug_build() -> Option<Self> {
        if !cfg!(debug_assertions) {
            return None;
        }
        Some(Self {
            host: debug_host(),
            port: DEFAULT_PORT,
            token: generate_token(),
            task_window: Duration::from_millis(DEFAULT_TASK_WINDOW_MS),
            stall_ratio: DEFAULT_STALL_RATIO,
            app_name: advertised_application_name(),
            launcher: AnyInspectorLauncher::WATER_CLI,
        })
    }
}

/// The name this application is listed under when it advertises itself.
///
/// The launcher is what knows it; a build started by other means has nothing to
/// give, and is said to be unnamed rather than being given a name that would
/// look like every other application's in the list.
fn advertised_application_name() -> String {
    let name = std::env::var("WATERUI_APP_NAME").unwrap_or_default();
    if name.is_empty() {
        String::from("Unnamed WaterUI application")
    } else {
        name
    }
}

/// Where a debug build listens.
///
/// A mobile target is inspected from a computer, so it has to accept a
/// connection that did not come from itself; everything else is inspected from
/// the machine it runs on.
const fn debug_host() -> IpAddr {
    if cfg!(any(target_os = "android", target_os = "ios")) {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        DEFAULT_HOST
    }
}

/// What the launched CLI's captured output looks like in a diagnostic:
/// the same bytes with the session token scrubbed, because a tool that
/// reports the credential it was handed would otherwise print it.
fn redacted_child_output(output: &[u8], token: &str) -> String {
    String::from_utf8_lossy(output).replace(token, "[redacted]")
}

/// A token for one process, from the system's random source.
fn generate_token() -> String {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).expect("the operating system must provide inspector token entropy");
    let mut token = String::with_capacity(32);
    for byte in bytes {
        write!(token, "{byte:02x}").expect("writing to a String cannot fail");
    }
    token
}

fn parse_env<T>(name: &str) -> Result<Option<T>, String>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    match std::env::var(name) {
        Ok(raw) => raw
            .parse::<T>()
            .map(Some)
            .map_err(|error| format!("Invalid {name} `{raw}`: {error}")),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(format!("Invalid {name} environment value: {error}")),
    }
}

/// An inspector endpoint and the producers that feed it.
///
/// The producers — the event hub and the task probe — exist from the moment the
/// runtime does, so the recorders a backend holds are live handles either way.
/// The socket is not: it is bound the first time somebody asks for the
/// inspector, because an application nobody is inspecting should not be holding
/// a port open and advertising itself for having been launched.
pub struct InspectorRuntime {
    hub: Arc<EventHub>,
    task_probe: Arc<tasks::TaskProbe>,
    launcher: AnyInspectorLauncher,
    listening: std::sync::OnceLock<ListeningEndpoint>,
    pending: std::sync::Mutex<Option<PendingEndpoint>>,
}

/// What a bound endpoint owns once it is listening.
struct ListeningEndpoint {
    endpoint: InspectorEndpointInfo,
    advertisement: Advertisement,
}

/// Everything needed to bind, held until somebody asks.
struct PendingEndpoint {
    config: InspectorServerConfig,
    backend: &'static str,
    receiver: async_channel::Receiver<hub::Dispatch>,
}

impl Drop for InspectorRuntime {
    fn drop(&mut self) {
        // A file naming an endpoint that no longer exists sends the next reader
        // to a closed port. Nothing was published if the socket was never bound.
        let Some(listening) = self.listening.get() else {
            return;
        };
        if let Err(error) = listening.advertisement.withdraw() {
            tracing::warn!(
                target: "waterui::inspector",
                error = %error,
                "Could not withdraw the inspector advertisement"
            );
        }
    }
}

impl std::fmt::Debug for InspectorRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InspectorRuntime")
            .field("endpoint", &self.bound_endpoint())
            .finish_non_exhaustive()
    }
}

impl InspectorRuntime {
    /// Where this endpoint is listening, if it has been asked to.
    #[must_use]
    pub fn bound_endpoint(&self) -> Option<&InspectorEndpointInfo> {
        self.listening.get().map(|listening| &listening.endpoint)
    }

    /// Where this endpoint is listening, binding the socket if it is not yet.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the socket cannot be bound or a thread cannot
    /// be spawned.
    pub fn endpoint(&self) -> io::Result<&InspectorEndpointInfo> {
        self.ensure_listening().map(|listening| &listening.endpoint)
    }

    /// The probe that reports main-thread occupancy.
    #[must_use]
    pub fn task_probe(&self) -> Arc<TaskProbe> {
        Arc::clone(&self.task_probe)
    }

    /// Reveals `node` in an inspector, opening one if none is attached.
    ///
    /// This is what "inspect this element" does. When an inspector is already
    /// attached it simply jumps to the node; otherwise one is launched and the
    /// node waits for it, so the element the user pointed at is what they see
    /// when the window appears.
    ///
    /// The configuration's [`InspectorLauncher`] does the launching. On a
    /// phone or a simulator the default one has nothing to launch — the
    /// inspector runs on the developer's computer — so it reports the endpoint
    /// instead and the node is revealed whenever that inspector attaches.
    pub fn inspect_node(&self, node: waterui_inspector_protocol::NodeId) {
        self.hub.select_node(node);
        if self.hub.has_clients() {
            tracing::debug!(
                target: "waterui::inspector",
                node = node.0,
                "Revealing a node in the attached inspector"
            );
            return;
        }
        self.launch_inspector();
    }

    /// Opens an inspector on this application, if one is not already attached.
    ///
    /// Reveals nothing in particular; [`Self::inspect_node`] is what an
    /// "inspect this element" gesture wants.
    pub fn open(&self) {
        if self.hub.has_clients() {
            tracing::debug!(
                target: "waterui::inspector",
                "An inspector is already attached; nothing to open"
            );
            return;
        }
        self.launch_inspector();
    }

    /// Starts an inspector pointed at this endpoint, through the configured
    /// [`InspectorLauncher`].
    ///
    /// This is where the socket is bound: being asked for the inspector is the
    /// only reason to open one.
    fn launch_inspector(&self) {
        let endpoint = match self.endpoint() {
            Ok(endpoint) => endpoint,
            Err(error) => {
                tracing::warn!(
                    target: "waterui::inspector",
                    error = %error,
                    "Could not open an inspector endpoint"
                );
                return;
            }
        };

        // `water run` tells a launched application where its project is,
        // because the application's own working directory says nothing about it.
        let project = std::env::var_os("WATERUI_PROJECT_DIR").map(PathBuf::from);
        self.launcher.launch(endpoint, project.as_deref());
    }

    /// A handle the rendering backend uses to report frame timings.
    #[must_use]
    pub fn frame_recorder(&self) -> FrameRecorder {
        FrameRecorder::new(Arc::clone(&self.hub))
    }

    /// A handle the rendering backend uses to report accessibility trees.
    #[must_use]
    pub fn tree_recorder(&self) -> TreeRecorder {
        TreeRecorder::new(Arc::clone(&self.hub))
    }

    /// A `tracing` layer that forwards records to the inspector.
    #[must_use]
    pub fn tracing_layer(&self) -> InspectorLayer {
        InspectorLayer::new(Arc::clone(&self.hub))
    }

    /// The accessibility node an attached inspector has asked to highlight
    /// inside the running application, if any.
    #[must_use]
    pub fn highlighted_node(&self) -> Option<waterui_inspector_protocol::NodeId> {
        self.hub.highlighted_node()
    }

    /// Sets or clears the highlighted node directly, notifying any registered
    /// backend overlay listeners.
    pub fn set_highlighted_node(&self, node: Option<waterui_inspector_protocol::NodeId>) {
        self.hub.set_highlighted_node(node);
    }

    /// Registers a listener invoked whenever an inspector highlights a node
    /// or clears the highlight.
    pub fn on_highlight(
        &self,
        callback: impl Fn(Option<waterui_inspector_protocol::NodeId>) + Send + Sync + 'static,
    ) {
        self.hub.on_highlight(callback);
    }

    /// Observes the reactive graph for as long as the returned scope lives.
    ///
    /// Must be called on the thread that owns the UI: the reactive graph is
    /// thread-confined, and so is its observer.
    #[cfg(feature = "signals")]
    #[must_use = "observation lasts only as long as the returned scope is held; dropping it immediately stops it"]
    pub fn observe_signals(&self) -> nami::observe::ObserverScope {
        use std::rc::Rc;
        nami::observe::ObserverScope::install(Rc::new(signals::SignalBridge::new(Arc::clone(
            &self.hub,
        ))))
    }
}

/// Publishes the inspector's recorders through the environment.
///
/// Frame timings and accessibility trees are backend knowledge, so a backend has
/// to be able to reach the recorders. The environment is the context every
/// backend already receives, which makes it the right carrier — no process-wide
/// state, and a backend running without an inspector simply finds nothing.
///
/// Passing `None` is the normal case for an app that was not launched for
/// inspection, and does nothing.
pub fn install(environment: &mut Environment, inspector: Option<InspectorRuntime>) {
    let Some(inspector) = inspector else {
        return;
    };
    environment.insert(inspector.frame_recorder());
    environment.insert(inspector.tree_recorder());
    environment.insert(inspector);
}

/// Where the `water` CLI is, if it can be found.
///
/// An application launched from the Finder or a simulator does not inherit the
/// shell's `PATH`, so the CLI is usually invisible to it even when the
/// developer can run `water` in their terminal — it lives in Cargo's bin
/// directory, which only a shell profile adds. Searching the usual install
/// locations is what makes "inspect this element" work from a double-clicked
/// application rather than only from one started in a terminal.
///
/// `WATERUI_CLI` overrides the search.
fn water_cli_path() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("WATERUI_CLI") {
        let explicit = PathBuf::from(explicit);
        return explicit.is_file().then_some(explicit);
    }

    let mut candidates: Vec<PathBuf> = Vec::new();

    // The inherited PATH first: a developer who put the CLI somewhere of their
    // own has already said where it is.
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|entry| entry.join("water")));
    }

    // Then where installers actually put it.
    if let Some(cargo_home) = std::env::var_os("CARGO_HOME") {
        candidates.push(PathBuf::from(cargo_home).join("bin").join("water"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        candidates.push(home.join(".cargo").join("bin").join("water"));
        candidates.push(home.join(".local").join("bin").join("water"));
    }
    candidates.push(PathBuf::from("/opt/homebrew/bin/water"));
    candidates.push(PathBuf::from("/usr/local/bin/water"));

    candidates.into_iter().find(|candidate| candidate.is_file())
}

/// Which channels this build can actually produce.
///
/// Advertised in the handshake so an inspector can grey out what it will never
/// receive instead of waiting forever for it.
fn available_channels() -> ChannelSet {
    let mut available =
        ChannelSet::FRAMES | ChannelSet::TREE | ChannelSet::TASKS | ChannelSet::LOGS;
    if cfg!(feature = "signals") {
        available |= ChannelSet::SIGNALS;
    }
    available
}

/// Prepares inspection, listening only when the environment asks for it.
///
/// Two ways in, and they differ in *when the socket opens*:
///
/// - The environment names an endpoint — how `water inspector` launches an
///   application it means to attach to — and it starts listening immediately,
///   because something is already waiting to connect.
/// - A debug build otherwise gets a runtime that is ready but silent. Nothing is
///   bound and nothing is advertised until the user asks for the inspector, at
///   which point [`InspectorRuntime::open`] opens the port. An application
///   nobody is inspecting has no business holding one open, and "Inspect
///   Element" is still offered because the runtime is there to offer it.
///
/// A release build inspects only when the environment says so.
#[must_use]
pub fn maybe_init_from_env(backend: &'static str) -> Option<InspectorRuntime> {
    let (config, listen_now) = match InspectorServerConfig::from_env() {
        Ok(Some(config)) => (config, true),
        Ok(None) => (InspectorServerConfig::for_debug_build()?, false),
        Err(error) => {
            tracing::warn!(
                target: "waterui::inspector",
                error = %error,
                "Invalid inspector configuration; inspection disabled"
            );
            return None;
        }
    };

    if !listen_now {
        return Some(prepare_with_config(config, backend));
    }

    match init_with_config(config, backend) {
        Ok(runtime) => Some(runtime),
        Err(error) => {
            tracing::warn!(
                target: "waterui::inspector",
                error = %error,
                "Failed to start the inspector endpoint"
            );
            None
        }
    }
}

/// Starts the endpoint.
///
/// # Errors
///
/// Returns an I/O error when the socket cannot be bound or a thread cannot be
/// spawned.
pub fn init_with_config(
    config: InspectorServerConfig,
    backend: &'static str,
) -> io::Result<InspectorRuntime> {
    let runtime = InspectorRuntime::prepared(config, backend);
    runtime.ensure_listening()?;
    Ok(runtime)
}

/// Builds a runtime whose socket is not bound yet.
///
/// # Errors
///
/// Never fails: nothing is bound here.
#[must_use]
pub fn prepare_with_config(
    config: InspectorServerConfig,
    backend: &'static str,
) -> InspectorRuntime {
    InspectorRuntime::prepared(config, backend)
}

impl InspectorRuntime {
    fn prepared(config: InspectorServerConfig, backend: &'static str) -> Self {
        let (hub, receiver) = EventHub::new();
        let task_probe = Arc::new(tasks::TaskProbe::new(
            Arc::clone(&hub),
            config.task_window,
            config.stall_ratio,
        ));
        Self {
            hub,
            task_probe,
            launcher: config.launcher.clone(),
            listening: std::sync::OnceLock::new(),
            pending: std::sync::Mutex::new(Some(PendingEndpoint {
                config,
                backend,
                receiver,
            })),
        }
    }

    /// Binds the socket and starts serving, if that has not happened yet.
    fn ensure_listening(&self) -> io::Result<&ListeningEndpoint> {
        if let Some(listening) = self.listening.get() {
            return Ok(listening);
        }

        let pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(PendingEndpoint {
            config,
            backend,
            receiver,
        }) = pending
        else {
            // Another caller bound it between the check and the lock.
            return self.listening.get().ok_or_else(|| {
                io::Error::other("the inspector endpoint failed to bind on another thread")
            });
        };

        let listener = TcpListener::bind(SocketAddr::new(config.host, config.port))?;
        listener.set_nonblocking(false)?;
        let addr = listener.local_addr()?;

        let available = available_channels();
        let target = TargetInfo {
            pid: std::process::id(),
            name: config.app_name.clone(),
            backend: backend.to_string(),
        };

        spawn("waterui-inspector-dispatch", {
            let hub = Arc::clone(&self.hub);
            let target = target.clone();
            move || server::dispatch_loop(&hub, &receiver, &target, available)
        })?;

        // Publishing is what lets a tool attach without being told a port. A
        // failure here costs discovery, not inspection, so it is reported and
        // the endpoint keeps running.
        let advertisement = Advertisement {
            pid: target.pid,
            app_name: target.name.clone(),
            backend: target.backend,
            addr,
            token: config.token.clone(),
        };
        match advertisement.publish() {
            Ok(path) => tracing::info!(
                target: "waterui::inspector",
                path = %path.display(),
                "Inspector endpoint advertised"
            ),
            Err(error) => tracing::warn!(
                target: "waterui::inspector",
                error = %error,
                "Could not advertise the inspector endpoint; attach by address instead"
            ),
        }

        spawn("waterui-inspector-accept", {
            let hub = Arc::clone(&self.hub);
            let token = config.token.clone();
            move || server::accept_loop(&listener, &hub, token.as_str(), available)
        })?;

        tracing::info!(
            target: "waterui::inspector",
            inspector_addr = %addr,
            "Inspector endpoint listening"
        );

        Ok(self.listening.get_or_init(|| ListeningEndpoint {
            endpoint: InspectorEndpointInfo {
                addr,
                token: config.token,
            },
            advertisement,
        }))
    }
}

fn spawn(name: &str, body: impl FnOnce() + Send + 'static) -> io::Result<()> {
    thread::Builder::new()
        .name(name.to_string())
        .spawn(body)
        .map(drop)
        .map_err(|error| io::Error::other(format!("failed to spawn {name} thread: {error}")))
}

#[cfg(test)]
mod tests {
    /// The config's token is a credential: `Debug` keeps every setting
    /// that diagnoses a misconfigured endpoint and never the secret.
    #[test]
    fn the_server_config_debug_never_shows_the_token() {
        let config = super::InspectorServerConfig {
            host: super::DEFAULT_HOST,
            port: super::DEFAULT_PORT,
            token: "s3cret-runtime-token".into(),
            task_window: std::time::Duration::from_millis(super::DEFAULT_TASK_WINDOW_MS),
            stall_ratio: super::DEFAULT_STALL_RATIO,
            app_name: "CredentialDebugTest".into(),
            launcher: super::AnyInspectorLauncher::WATER_CLI,
        };
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("s3cret-runtime-token"), "{rendered}");
        assert!(rendered.contains("CredentialDebugTest"), "{rendered}");
        assert!(rendered.contains("task_window"), "{rendered}");
        assert!(rendered.contains("stall_ratio"), "{rendered}");
    }

    /// The advertised endpoint's token is a credential: `Debug` names
    /// where to dial, never the secret that guards it — which the
    /// runtime's own `Debug` inherits through its nested endpoint.
    #[test]
    fn the_endpoint_debug_never_shows_the_token() {
        let endpoint = super::InspectorEndpointInfo {
            addr: "127.0.0.1:23106".parse().expect("a valid address"),
            token: "s3cret-runtime-token".into(),
        };
        let rendered = format!("{endpoint:?}");
        assert!(!rendered.contains("s3cret-runtime-token"), "{rendered}");
        assert!(rendered.contains("23106"), "{rendered}");
    }

    /// A child that echoes its own arguments prints the token it was
    /// called with — the scrub removes every occurrence and keeps the
    /// rest of the output.
    #[test]
    fn child_output_is_scrubbed_of_the_token() {
        let output = super::redacted_child_output(
            b"warning: retrying s3cret-runtime-token\ntoken s3cret-runtime-token refused",
            "s3cret-runtime-token",
        );
        assert!(!output.contains("s3cret-runtime-token"), "{output}");
        assert!(output.contains("warning: retrying"), "{output}");
        assert!(output.contains("refused"), "{output}");
        assert_eq!(
            super::redacted_child_output(b"", "s3cret-runtime-token"),
            ""
        );
    }

    /// A generated token is a 128-bit credential rendered as lowercase
    /// hex: 32 characters, each an ASCII hex digit.
    #[test]
    fn generated_tokens_are_128_bit_lowercase_hex() {
        let token = super::generate_token();
        assert_eq!(token.len(), 32, "{token}");
        assert!(
            token
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()),
            "{token}"
        );
    }
}
