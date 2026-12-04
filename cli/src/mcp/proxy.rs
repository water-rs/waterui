//! The child-process side of `water mcp`: builds the managed Hydrolysis
//! backend in `waterui-mcp-mode`, spawns it, and forwards `tools/call`
//! requests to it over the child's own MCP stdio link.
//!
//! The proxy is the [`ToolDispatch`] the fronting `McpServer` registers its
//! tools against. It answers `initialize`/`tools/list` through the
//! static protocol crate immediately — while the child is still building —
//! and parks `tools/call` on a readiness cell until the child is up.

use std::collections::VecDeque;
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use aither_core::llm::tool::ToolResult;
use aither_mcp::protocol::{
    CallToolParams, CallToolResult, Content, InitializeParams, JsonRpcNotification, JsonRpcRequest,
    JsonRpcResponse,
};
use aither_mcp::transport::{StreamTransport, Transport};
use async_channel::{Receiver, Sender};
use async_lock::{Mutex, OnceCell};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use eyre::{Context as _, Result, bail, eyre};
use futures_lite::io::{AsyncRead, AsyncReadExt as _, BufReader};
use serde::Serialize;
use smol::Task;
use smol::process::{Child, ChildStderr};
use tracing::{debug, error, info};
use waterui_mcp_protocol::{
    ActArgs, AdvanceArgs, DropFilesArgs, FindArgs, KeyArgs, PointerArgs, RestartArgs,
    ScreenshotArgs, SnapshotArgs, ToolDispatch, TypeTextArgs, WaitArgs,
};
use waterui_preview_protocol::hydrolysis::{MCP_RUN_CONFIG_ENV, McpRunConfig};

use crate::build::BuildOptions;
use crate::hydrolysis::backend::{self, HydrolysisBackend};
use crate::hydrolysis::platform::{
    build_hydrolysis_with_envs_and_features, stage_hydrolysis_shared_runtime,
};
use crate::mcp::{host_platform, write_run_config};
use crate::platform::TargetBackend;
use crate::preview::hydrolysis::{HydrolysisPreviewTheme, stage_hydrolysis_resources};

/// The Cargo feature that builds the generated backend as an MCP child.
const HYDROLYSIS_MCP_FEATURE: &str = "waterui-mcp-mode";

/// Maximum bytes of child stderr retained in memory so long-running sessions
/// stay bounded while still preserving a full panic message and backtrace.
const MAX_STDERR_TAIL_BYTES: usize = 64 * 1024;

/// How long to wait for an exiting child to become waitable after its MCP
/// stdout pipe closes (stdout EOF can race slightly ahead of process exit).
const CHILD_EXIT_WAIT_TIMEOUT: Duration = Duration::from_secs(1);

/// How long to wait for the stderr pump task to observe EOF after the child
/// exits before snapshotting whatever tail bytes have been read so far.
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// Everything one build of the child needs, cloned into the build task.
#[derive(Debug, Clone)]
struct ChildConfig {
    host: crate::toolchain::Host,
    /// `WaterUI` project directory.
    project_path: PathBuf,
    /// Viewport width in logical pixels.
    width: u32,
    /// Viewport height in logical pixels.
    height: u32,
    /// Display scale factor.
    scale_factor: f64,
    /// `sccache` binary for compilation caching, when available.
    sccache_path: Option<PathBuf>,
}

/// One `tools/call` handed to the child driver task.
#[derive(Debug)]
struct ChildCall {
    /// Tool name as the client called it.
    name: &'static str,
    /// JSON-serialized tool arguments.
    arguments: serde_json::Value,
    /// Where the mapped [`ToolResult`] travels back to the tool handler.
    reply: Sender<ToolResult>,
}

/// The child's MCP link: line-delimited JSON-RPC over its stdin/stdout.
type ChildTransport =
    StreamTransport<BufReader<smol::process::ChildStdout>, smol::process::ChildStdin>;

/// Mutable session state, only ever held across short sections.
#[derive(Debug)]
struct ProxyInner {
    /// Resolves to the live child's call channel, or the build error.
    /// Replaced with a fresh cell at the start of every rebuild.
    ready: Arc<OnceCell<Result<Sender<ChildCall>, String>>>,
    /// The task that builds the child and then drives its call channel.
    /// Cancelling it drops the [`Child`] (kill-on-drop) mid-build or mid-call.
    task: Option<Task<()>>,
}

/// The `water mcp` front: owns the child lifecycle and forwards tool calls.
#[derive(Debug)]
pub struct ChildProxy {
    config: ChildConfig,
    inner: Mutex<ProxyInner>,
    /// Serializes rebuilds; `restart` takes it so two restarts cannot race.
    rebuild_lock: Mutex<()>,
}

impl ChildProxy {
    /// A proxy for the project at `project_path`; the child is not built until
    /// [`Self::rebuild`] runs.
    #[must_use]
    pub fn new(
        host: crate::toolchain::Host,
        project_path: PathBuf,
        width: u32,
        height: u32,
        scale_factor: f64,
        sccache_path: Option<PathBuf>,
    ) -> Self {
        Self {
            config: ChildConfig {
                host,
                project_path,
                width,
                height,
                scale_factor,
                sccache_path,
            },
            inner: Mutex::new(ProxyInner {
                ready: Arc::new(OnceCell::new()),
                task: None,
            }),
            rebuild_lock: Mutex::new(()),
        }
    }

    /// Kills the current child if any, then spawns the task that rebuilds and
    /// re-drives it. Returns as soon as the build task is scheduled — callers
    /// gate on the readiness cell, not on this function.
    pub async fn rebuild(&self) {
        let _serialized = self.rebuild_lock.lock().await;
        let (cell, calls, rx) = self.swap_ready_cell().await;
        let task = smol::spawn(build_and_drive(self.config.clone(), cell, calls, rx));
        self.inner.lock().await.task = Some(task);
    }

    /// Cancels the current build/child task and swaps in a fresh readiness
    /// cell, returning it with the channel the new task drives.
    ///
    /// The outgoing cell is resolved with a restart error when it is still
    /// unset: a caller parked on it would otherwise wait forever, because the
    /// cancelled task can no longer publish a result.
    async fn swap_ready_cell(
        &self,
    ) -> (
        Arc<OnceCell<Result<Sender<ChildCall>, String>>>,
        Sender<ChildCall>,
        Receiver<ChildCall>,
    ) {
        let mut inner = self.inner.lock().await;
        if let Some(task) = inner.task.take() {
            task.cancel().await;
        }
        let _ = inner
            .ready
            .set(Err(
                "water mcp: the app was restarted while it was still building; retry the call"
                    .to_owned(),
            ))
            .await;
        let cell = Arc::new(OnceCell::new());
        inner.ready = cell.clone();
        drop(inner);
        let (calls, rx) = async_channel::unbounded();
        (cell, calls, rx)
    }

    /// Waits for the current readiness cell and clones the live call channel.
    async fn child_calls(&self) -> Result<Sender<ChildCall>, ToolResult> {
        let cell = self.inner.lock().await.ready.clone();
        match cell.wait().await {
            Ok(calls) => Ok(calls.clone()),
            Err(message) => Err(ToolResult::error(message.clone())),
        }
    }

    /// Forwards one tool call to the child.
    async fn forward_call(&self, name: &'static str, args: impl Serialize) -> ToolResult {
        let arguments = match serde_json::to_value(args) {
            Ok(arguments) => arguments,
            Err(error) => {
                return ToolResult::error(format!(
                    "water mcp: failed to serialize `{name}` arguments: {error}"
                ));
            }
        };
        let calls = match self.child_calls().await {
            Ok(calls) => calls,
            Err(result) => return result,
        };
        let (reply, replies) = async_channel::bounded(1);
        if calls
            .send(ChildCall {
                name,
                arguments,
                reply,
            })
            .await
            .is_err()
        {
            return ToolResult::error("water mcp: the app process exited before the call");
        }
        replies
            .recv()
            .await
            .unwrap_or_else(|_| ToolResult::error("water mcp: the app process dropped the call"))
    }

    /// Kills the child and any in-flight build. Called when the MCP session
    /// ends or the process is shutting down.
    pub async fn shutdown(&self) {
        let _serialized = self.rebuild_lock.lock().await;
        let task = self.inner.lock().await.task.take();
        if let Some(task) = task {
            task.cancel().await;
        }
    }
}

impl ToolDispatch for ChildProxy {
    fn snapshot(&self, args: SnapshotArgs) -> impl Future<Output = ToolResult> + Send {
        self.forward_call("snapshot", args)
    }

    fn find(&self, args: FindArgs) -> impl Future<Output = ToolResult> + Send {
        self.forward_call("find", args)
    }

    fn act(&self, args: ActArgs) -> impl Future<Output = ToolResult> + Send {
        self.forward_call("act", args)
    }

    fn pointer(&self, args: PointerArgs) -> impl Future<Output = ToolResult> + Send {
        self.forward_call("pointer", args)
    }

    fn key(&self, args: KeyArgs) -> impl Future<Output = ToolResult> + Send {
        self.forward_call("key", args)
    }

    fn drop_files(&self, args: DropFilesArgs) -> impl Future<Output = ToolResult> + Send {
        self.forward_call("drop_files", args)
    }

    fn type_text(&self, args: TypeTextArgs) -> impl Future<Output = ToolResult> + Send {
        self.forward_call("type_text", args)
    }

    fn wait(&self, args: WaitArgs) -> impl Future<Output = ToolResult> + Send {
        self.forward_call("wait", args)
    }

    fn screenshot(&self, args: ScreenshotArgs) -> impl Future<Output = ToolResult> + Send {
        self.forward_call("screenshot", args)
    }

    /// `restart` is intercepted rather than forwarded: the child is killed,
    /// rebuilt from the current sources — picking up edits — respawned, and
    /// the fresh tree comes back through the new child's `snapshot`.
    async fn restart(&self, _args: RestartArgs) -> ToolResult {
        self.rebuild().await;
        self.forward_call("snapshot", SnapshotArgs::default()).await
    }

    fn advance(&self, args: AdvanceArgs) -> impl Future<Output = ToolResult> + Send {
        self.forward_call("advance", args)
    }
}

/// The spawned task's whole lifetime: build, spawn, handshake, publish the
/// call channel, then drive calls until every sender is gone (session
/// shutdown) or the task is cancelled (restart / teardown).
async fn build_and_drive(
    config: ChildConfig,
    cell: Arc<OnceCell<Result<Sender<ChildCall>, String>>>,
    calls: Sender<ChildCall>,
    rx: Receiver<ChildCall>,
) {
    match build_and_spawn(&config).await {
        Ok(spawned) => {
            info!("water mcp: app is up, forwarding tool calls");
            cell.set(Ok(calls))
                .await
                .expect("a fresh readiness cell is unset");
            drive_child(spawned, rx).await;
        }
        Err(build_error) => {
            error!(%build_error, "water mcp: failed to launch the app");
            cell.set(Err(format!("{build_error:#}")))
                .await
                .expect("a fresh readiness cell is unset");
        }
    }
}

/// A spawned MCP app binary ready to serve `tools/call` requests.
struct SpawnedChild {
    transport: ChildTransport,
    child: Child,
    stderr: StderrCapture,
}

/// Bounded ring buffer of trailing bytes from the child's stderr.
#[derive(Debug, Default)]
struct StderrTail {
    bytes: VecDeque<u8>,
    truncated: bool,
}

impl StderrTail {
    fn push(&mut self, chunk: &[u8]) {
        if chunk.len() >= MAX_STDERR_TAIL_BYTES {
            self.bytes.clear();
            self.bytes
                .extend(&chunk[chunk.len() - MAX_STDERR_TAIL_BYTES..]);
            self.truncated = true;
            return;
        }
        let new_len = self.bytes.len() + chunk.len();
        if let Some(excess) = new_len.checked_sub(MAX_STDERR_TAIL_BYTES)
            && excess > 0
        {
            self.bytes.drain(..excess);
            self.truncated = true;
        }
        self.bytes.extend(chunk);
    }

    fn snapshot(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.bytes.len());
        let (first, second) = self.bytes.as_slices();
        out.extend_from_slice(first);
        out.extend_from_slice(second);
        // When older bytes were dropped, advance to the first complete line
        // boundary so error output never starts mid-character or mid-line.
        if self.truncated
            && let Some(newline) = out.iter().position(|&byte| byte == b'\n')
            && newline + 1 < out.len()
        {
            out.drain(..=newline);
        }
        out
    }
}

/// Background stderr tee: forwards every chunk to parent stderr while retaining
/// a bounded tail for startup and crash diagnostics.
struct StderrCapture {
    tail: Arc<Mutex<StderrTail>>,
    eof: Arc<OnceCell<()>>,
    _task: Task<()>,
}

impl StderrCapture {
    fn spawn(stderr: ChildStderr) -> Self {
        Self::spawn_with_forwarder(stderr, |chunk| {
            smol::unblock(move || {
                let mut parent = std::io::stderr();
                let _ = parent.write_all(&chunk);
                let _ = parent.flush();
            })
        })
    }

    fn spawn_with_forwarder<R, F, Fut>(mut reader: R, mut forward: F) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        F: FnMut(Vec<u8>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send,
    {
        let tail = Arc::new(Mutex::new(StderrTail::default()));
        let eof = Arc::new(OnceCell::new());
        let task_tail = Arc::clone(&tail);
        let task_eof = Arc::clone(&eof);
        let task = smol::spawn(async move {
            let mut chunk = [0_u8; 8192];
            loop {
                match reader.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        let bytes = chunk[..read].to_vec();
                        task_tail.lock().await.push(&bytes);
                        forward(bytes).await;
                    }
                }
            }
            let _ = task_eof.set(()).await;
        });
        Self {
            tail,
            eof,
            _task: task,
        }
    }

    /// Waits up to `timeout` for the stderr reader task to reach EOF, then
    /// returns the retained stderr tail.
    async fn drain_tail(&self, timeout: Duration) -> Vec<u8> {
        let wait_eof = async {
            let () = self.eof.wait().await;
        };
        let expiry = async {
            smol::Timer::after(timeout).await;
        };
        smol::future::or(wait_eof, expiry).await;
        self.tail.lock().await.snapshot()
    }

    /// Returns whatever stderr tail bytes have been captured so far without
    /// waiting for EOF.
    async fn snapshot_tail(&self) -> Vec<u8> {
        self.tail.lock().await.snapshot()
    }
}

/// Waits briefly for a child process to finish exiting after its MCP pipe
/// fails, returning its exit status if it exited within `timeout`.
async fn wait_child_exit(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    if let Ok(Some(status)) = child.try_status() {
        return Some(status);
    }
    let wait = async { child.status().await.ok() };
    let expiry = async {
        smol::Timer::after(timeout).await;
        None
    };
    smol::future::or(wait, expiry).await
}

/// Formats a child handshake or transport failure with the child's exit status
/// (when it exited) and any captured stderr tail.
fn format_child_failure(
    summary: &str,
    exit_status: Option<ExitStatus>,
    stderr_tail: &[u8],
) -> String {
    let mut message = exit_status.map_or_else(
        || summary.to_owned(),
        |status| format!("{summary} (child exited with {status})"),
    );
    let stderr_report = crate::utils::format_failure_stream("stderr", stderr_tail);
    if !stderr_report.is_empty() {
        message.push_str(&stderr_report);
    }
    message
}

/// Builds the generated backend in MCP mode, spawns the binary with its run
/// config, and performs the MCP handshake.
async fn build_and_spawn(config: &ChildConfig) -> Result<SpawnedChild> {
    let platform = host_platform();
    let project = backend::open_ready(&config.host, &config.project_path).await?;

    let mut build_options = BuildOptions::default_development(TargetBackend::Hydrolysis);
    if let Some(sccache_path) = &config.sccache_path {
        build_options = build_options.with_sccache(sccache_path.clone());
    }
    let built = build_hydrolysis_with_envs_and_features(
        &project,
        platform,
        build_options,
        &[],
        &[HYDROLYSIS_MCP_FEATURE],
        true,
    )
    .await?;
    let assets_root = stage_hydrolysis_resources(
        &project,
        platform,
        HydrolysisPreviewTheme::Material3,
        &built.app_symbols().await?,
        &built.features,
    )
    .await?;
    stage_hydrolysis_shared_runtime(&project, &built, platform).await?;
    let binary_path = built.executable()?;

    let run_config = McpRunConfig::new(config.width, config.height, config.scale_factor);
    let config_path = write_run_config(&project, &run_config).await?;
    let backend_path = project.backend_path::<HydrolysisBackend>();

    // `WATERUI_ASSETS_ROOT` points the child's `ResourceContext` at the staged
    // assets: the binary runs out of the shared Cargo profile directory, so
    // the exe-relative `resources/waterui_assets` probe cannot find the tree
    // staging wrote under the managed backend (water-rs/waterui#1884).
    let mut command = project.host().command(binary_path)?;
    command
        .current_dir(&backend_path)
        .env(MCP_RUN_CONFIG_ENV, &config_path)
        .env("WATERUI_ASSETS_ROOT", &assets_root)
        .env("WATERUI_PROJECT_DIR", project.root())
        .env("WATERUI_APP_NAME", project.manifest().package().name());
    spawn_and_handshake(command, binary_path).await
}

/// Spawns `command` with piped stdio, tees its stderr to parent stderr while
/// retaining a bounded tail, and performs the MCP `initialize` handshake.
async fn spawn_and_handshake(
    mut command: smol::process::Command,
    binary_path: &Path,
) -> Result<SpawnedChild> {
    // stdout is the MCP link — never inherit it; stderr is piped through a
    // tee task so app logs still stream to parent stderr while retaining a
    // bounded tail for startup and crash diagnostics.
    command
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().wrap_err_with(|| {
        format!(
            "failed to spawn the MCP app binary {}",
            binary_path.display()
        )
    })?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| eyre!("app binary spawned without a piped stdout"))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| eyre!("app binary spawned without a piped stdin"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| eyre!("app binary spawned without a piped stderr"))?;
    let stderr = StderrCapture::spawn(stderr);
    let mut transport = StreamTransport::new(BufReader::new(stdout), stdin);

    if let Err(handshake_error) = handshake(&mut transport).await {
        // Close stdin/stdout so an exiting or stdin-blocked child finishes
        // cleanly before we check its exit status.
        drop(transport);
        let exit_status = wait_child_exit(&mut child, CHILD_EXIT_WAIT_TIMEOUT).await;
        let stderr_tail = if exit_status.is_some() {
            stderr.drain_tail(STDERR_DRAIN_TIMEOUT).await
        } else {
            let tail = stderr.snapshot_tail().await;
            let _ = child.kill();
            let _ = child.status().await;
            tail
        };
        return Err(eyre!(format_child_failure(
            &format!("{handshake_error:#}"),
            exit_status,
            &stderr_tail,
        )));
    }

    Ok(SpawnedChild {
        transport,
        child,
        stderr,
    })
}

/// The child handshake: `initialize` then `notifications/initialized`, the
/// same exchange the front just performed with its own client.
async fn handshake(transport: &mut ChildTransport) -> Result<()> {
    let response = transport
        .request(JsonRpcRequest::with_params(
            0_i64,
            "initialize",
            InitializeParams::default(),
        ))
        .await
        .wrap_err("the app binary did not answer `initialize`")?;
    if response.error.is_some() || response.result.is_none() {
        bail!("the app binary refused `initialize`: {response:?}");
    }
    transport
        .notify(JsonRpcNotification::new("notifications/initialized"))
        .await
        .wrap_err("failed to send `notifications/initialized` to the app")?;
    Ok(())
}

/// Reads `tools/call` requests off the channel, forwards each to the child,
/// and replies with the mapped [`ToolResult`]. When the channel closes — every
/// sender dropped on session shutdown — the child is killed and reaped.
async fn drive_child(spawned: SpawnedChild, calls: Receiver<ChildCall>) {
    let SpawnedChild {
        mut transport,
        mut child,
        stderr,
    } = spawned;
    let mut exited_status: Option<ExitStatus> = None;

    while let Ok(call) = calls.recv().await {
        let request = JsonRpcRequest::with_params(
            0_i64,
            "tools/call",
            CallToolParams {
                name: call.name.to_owned(),
                arguments: call.arguments,
                meta: None,
            },
        );
        let result = match transport.request(request).await {
            Ok(response) => map_tool_call_response(response),
            Err(error) => {
                if exited_status.is_none() {
                    exited_status = wait_child_exit(&mut child, CHILD_EXIT_WAIT_TIMEOUT).await;
                }
                let stderr_tail = if exited_status.is_some() {
                    stderr.drain_tail(STDERR_DRAIN_TIMEOUT).await
                } else {
                    stderr.snapshot_tail().await
                };
                ToolResult::error(format_child_failure(
                    &format!("water mcp: app transport failed: {error}"),
                    exited_status,
                    &stderr_tail,
                ))
            }
        };
        debug!(tool = call.name, "forwarded tools/call to the app");
        // A caller cancelled during shutdown leaves no receiver — the result
        // is simply dropped.
        let _ = call.reply.try_send(result);
    }
    // Kill rather than wait on stdin EOF: the app should already be exiting,
    // but a wedged app must not outlive the session.
    if exited_status.is_none() {
        let _ = child.kill();
        let _ = child.status().await;
    }
}

/// Maps a child `tools/call` JSON-RPC response to a [`ToolResult`].
fn map_tool_call_response(response: JsonRpcResponse) -> ToolResult {
    if let Some(error) = response.error {
        return ToolResult::error(format!(
            "water mcp: the app reported error {}: {}",
            error.code, error.message
        ));
    }
    let Some(result) = response.result else {
        return ToolResult::error("water mcp: the app returned an empty `tools/call` response");
    };
    match serde_json::from_value::<CallToolResult>(result) {
        Ok(result) => map_call_tool_result(&result),
        Err(error) => {
            ToolResult::error(format!("water mcp: malformed `tools/call` result: {error}"))
        }
    }
}

/// Maps one MCP [`CallToolResult`] onto the in-process [`ToolResult`] the
/// fronting server's tool returns.
fn map_call_tool_result(result: &CallToolResult) -> ToolResult {
    if result.is_error {
        let message = result
            .content
            .iter()
            .filter_map(|content| match content {
                Content::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        return ToolResult::error(if message.is_empty() {
            "water mcp: the app reported a tool error".to_owned()
        } else {
            message
        });
    }
    match result.content.as_slice() {
        [Content::Text(text)] => ToolResult::text(text.text.clone()),
        [Content::Image(image)] => match BASE64.decode(&image.data) {
            Ok(bytes) => ToolResult::image(bytes, &image.mime_type),
            Err(error) => ToolResult::error(format!(
                "water mcp: the app returned malformed base64 image data: {error}"
            )),
        },
        content => {
            let kinds = content
                .iter()
                .map(|content| match content {
                    Content::Text(_) => "text",
                    Content::Image(_) => "image",
                    Content::Resource(_) => "resource",
                })
                .collect::<Vec<_>>()
                .join(", ");
            ToolResult::error(format!(
                "water mcp: the app returned unsupported tool content [{kinds}]"
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use super::{
        ChildCall, ChildProxy, MAX_STDERR_TAIL_BYTES, StderrCapture, drive_child,
        map_call_tool_result, map_tool_call_response, spawn_and_handshake,
    };
    use aither_mcp::protocol::{
        CallToolResult, Content, ImageContent, JsonRpcResponse, RequestId, TextContent,
    };
    use async_lock::Mutex;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use futures_lite::io::Cursor;

    use crate::toolchain::testing::TestMachine;

    /// Stages a tiny fake child binary inside `machine` without invoking any
    /// external commands on `PATH`.
    fn write_fake_child(
        machine: &TestMachine,
        name: &str,
        unix_body: &str,
        windows_body: &str,
    ) -> PathBuf {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let _ = windows_body;
            let script = machine.file(format!("bin/{name}"), unix_body);
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("mark fake MCP child executable");
            script
        }
        #[cfg(windows)]
        {
            let _ = unix_body;
            machine.file(format!("bin/{name}.cmd"), windows_body)
        }
    }

    fn text_result(text: &str) -> CallToolResult {
        CallToolResult {
            content: vec![Content::Text(TextContent {
                text: text.to_owned(),
                annotations: None,
            })],
            is_error: false,
        }
    }

    fn json_response(result: CallToolResult) -> JsonRpcResponse {
        JsonRpcResponse {
            jsonrpc: "2.0".to_owned(),
            id: RequestId::Number(0),
            result: Some(serde_json::to_value(result).expect("result serializes")),
            error: None,
        }
    }

    #[test]
    fn text_content_maps_to_text_result() {
        let mapped = map_tool_call_response(json_response(text_result("the tree")));
        assert_eq!(mapped.as_text(), Some("the tree"));
        assert!(mapped.error_message().is_none());
    }

    #[test]
    fn error_flag_maps_to_error_result() {
        let mut result = text_result("no nodes matched");
        result.is_error = true;
        let mapped = map_tool_call_response(json_response(result));
        assert_eq!(mapped.error_message(), Some("no nodes matched"));
    }

    #[test]
    fn image_content_maps_to_image_result() {
        let pixels = [0x89, b'P', b'N', b'G', 1, 2, 3];
        let result = CallToolResult {
            content: vec![Content::Image(ImageContent {
                data: BASE64.encode(pixels),
                mime_type: "image/png".to_owned(),
                annotations: None,
            })],
            is_error: false,
        };
        let mapped = map_tool_call_response(json_response(result));
        assert_eq!(mapped.content(), Some(pixels.as_slice()));
        assert_eq!(
            mapped.mime().map(|mime| mime.essence_str().to_owned()),
            Some("image/png".to_owned())
        );
    }

    #[test]
    fn malformed_base64_image_is_an_error() {
        let result = CallToolResult {
            content: vec![Content::Image(ImageContent {
                data: "not base64!!!".to_owned(),
                mime_type: "image/png".to_owned(),
                annotations: None,
            })],
            is_error: false,
        };
        let mapped = map_call_tool_result(&result);
        assert!(
            mapped
                .error_message()
                .is_some_and(|message| message.contains("base64"))
        );
    }

    #[test]
    fn rebuild_resolves_waiters_on_the_previous_readiness_cell() {
        smol::block_on(async {
            let proxy = ChildProxy::new(
                crate::toolchain::Host::current(),
                PathBuf::from("/definitely/not/a/project"),
                390,
                844,
                2.0,
                None,
            );
            // A caller that arrived before the restart is parked on this cell.
            let parked = proxy.inner.lock().await.ready.clone();
            proxy.rebuild().await;
            let result = parked.wait().await;
            assert!(
                matches!(result, Err(message) if message.contains("restarted")),
                "a caller parked during the build should get a restart error, got {result:?}"
            );
            proxy.shutdown().await;
        });
    }

    #[test]
    fn multi_item_content_is_an_error() {
        let result = CallToolResult {
            content: vec![
                Content::Text(TextContent {
                    text: "one".to_owned(),
                    annotations: None,
                }),
                Content::Text(TextContent {
                    text: "two".to_owned(),
                    annotations: None,
                }),
            ],
            is_error: false,
        };
        let mapped = map_call_tool_result(&result);
        assert!(
            mapped
                .error_message()
                .is_some_and(|message| message.contains("text, text"))
        );
    }

    #[test]
    fn spawn_and_handshake_reports_exit_status_and_panic_stderr() {
        smol::block_on(async {
            let machine = TestMachine::new();
            let script = write_fake_child(
                &machine,
                "panicking-mcp-app",
                "#!/bin/sh\n\
                 printf \"thread 'main' panicked at backends/hydrolysis/src/lib.rs:42:5:\\nno suitable GPU adapter found\\n\" >&2\n\
                 exit 101\n",
                "@echo off\r\n\
                 echo thread 'main' panicked at backends/hydrolysis/src/lib.rs:42:5: 1>&2\r\n\
                 echo no suitable GPU adapter found 1>&2\r\n\
                 exit /b 101\r\n",
            );
            let host = machine.host::<&str, &str>([]);
            let command = host.command(&script).expect("build fake child command");

            let Err(error) = spawn_and_handshake(command, &script).await else {
                panic!("panicking child must fail handshake");
            };
            let message = format!("{error:#}");

            assert!(
                message.contains("did not answer `initialize`"),
                "expected initialize failure context, got:\n{message}"
            );
            assert!(
                message.contains("101"),
                "expected child exit status in error, got:\n{message}"
            );
            assert!(
                message.contains("no suitable GPU adapter found"),
                "expected panic message in stderr tail, got:\n{message}"
            );
        });
    }

    #[test]
    fn drive_child_reports_mid_session_crash_exit_status_and_stderr() {
        smol::block_on(async {
            let machine = TestMachine::new();
            let script = write_fake_child(
                &machine,
                "crashing-mcp-app",
                "#!/bin/sh\n\
                 IFS= read -r _init\n\
                 printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"serverInfo\":{\"name\":\"fake\",\"version\":\"0.1.0\"}}}\\n'\n\
                 IFS= read -r _initialized\n\
                 IFS= read -r _call\n\
                 printf \"thread 'main' panicked at app/src/lib.rs:17:9:\\nmid-session panic\\n\" >&2\n\
                 exit 101\n",
                "@echo off\r\n\
                 set /p _init=\r\n\
                 echo {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"serverInfo\":{\"name\":\"fake\",\"version\":\"0.1.0\"}}}\r\n\
                 set /p _initialized=\r\n\
                 set /p _call=\r\n\
                 echo thread 'main' panicked at app/src/lib.rs:17:9: 1>&2\r\n\
                 echo mid-session panic 1>&2\r\n\
                 exit /b 101\r\n",
            );
            let host = machine.host::<&str, &str>([]);
            let command = host.command(&script).expect("build fake child command");

            let spawned = spawn_and_handshake(command, &script)
                .await
                .expect("handshake succeeds before mid-session crash");
            let (calls_tx, calls_rx) = async_channel::unbounded();
            let driver = smol::spawn(drive_child(spawned, calls_rx));

            let (reply_tx, reply_rx) = async_channel::bounded(1);
            calls_tx
                .send(ChildCall {
                    name: "snapshot",
                    arguments: serde_json::json!({}),
                    reply: reply_tx,
                })
                .await
                .expect("send tool call");
            let result = reply_rx.recv().await.expect("receive tool call error");
            drop(calls_tx);
            driver.await;

            let message = result
                .error_message()
                .expect("mid-session crash must produce a tool error");
            assert!(
                message.contains("101"),
                "expected child exit status in tool error, got:\n{message}"
            );
            assert!(
                message.contains("mid-session panic"),
                "expected panic stderr in tool error, got:\n{message}"
            );
        });
    }

    #[test]
    fn stderr_capture_forwards_all_bytes_and_bounds_retained_tail() {
        smol::block_on(async {
            use std::fmt::Write as _;

            let mut payload = String::new();
            for index in 0..2000 {
                writeln!(
                    payload,
                    "line {index:04}: diagnostic output padding to exceed cap"
                )
                .expect("writing to String cannot fail");
            }
            payload.push_str("thread 'main' panicked: final failure line\n");
            assert!(
                payload.len() > MAX_STDERR_TAIL_BYTES,
                "fixture payload must exceed tail cap"
            );

            let forwarded = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&forwarded);
            let capture = StderrCapture::spawn_with_forwarder(
                Cursor::new(payload.as_bytes().to_vec()),
                move |chunk| {
                    let sink = Arc::clone(&sink);
                    async move {
                        sink.lock().await.extend_from_slice(&chunk);
                    }
                },
            );

            let tail = capture.drain_tail(Duration::from_secs(2)).await;
            let forwarded_bytes = forwarded.lock().await.clone();
            assert_eq!(
                forwarded_bytes,
                payload.as_bytes(),
                "live stderr forwarding must pass through every byte unmodified"
            );
            assert!(
                tail.len() <= MAX_STDERR_TAIL_BYTES,
                "retained stderr tail must stay bounded at {MAX_STDERR_TAIL_BYTES} bytes, got {}",
                tail.len()
            );
            let tail_text =
                String::from_utf8(tail).expect("bounded tail keeps UTF-8 line boundaries");
            assert!(
                tail_text.starts_with("line "),
                "truncated tail should start on a clean line boundary, got: {:?}",
                tail_text.lines().next()
            );
            assert!(
                !tail_text.contains("line 0000:"),
                "oldest lines should be evicted from the bounded tail"
            );
            assert!(
                tail_text.contains("thread 'main' panicked: final failure line"),
                "final panic line must be retained in the tail"
            );
        });
    }
}
