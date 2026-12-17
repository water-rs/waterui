//! The session thread: owns the `!Send` [`OffscreenApp`] and executes every
//! tool request as a [`Command`] delivered over a channel.

use std::future::Future;
use std::time::Duration;

use accesskit::{Action, ActionData, NodeId as AccessibilityNodeId};
use aither_core::llm::tool::ToolResult;
use async_channel::Sender;
use waterui_testing::{
    DragOptions, Expectation, KeyCode, NodeId, OffscreenApp, OffscreenSession, Role, Selector,
    SemanticApp, VIRTUAL_FRAME, WaitOptions, WaitResult,
};

use waterui_mcp_protocol::{
    ActAction, ActArgs, AdvanceArgs, DropFilesArgs, FindArgs, KeyArgs, PointerArgs, PointerKind,
    RestartArgs, ScreenshotArgs, ScrollUnit, SelectorArgs, SnapshotArgs, SnapshotFormat,
    ToolDispatch, TypeTextArgs, WaitArgs,
};

use crate::tree;

/// Where a finished command's [`ToolResult`] travels back to its tool handler.
type Reply = Sender<ToolResult>;

/// One unit of work for the session thread.
#[derive(Debug)]
pub enum Command {
    /// Render the accessibility tree.
    Snapshot {
        /// Text or JSON form.
        format: SnapshotFormat,
        /// Reply channel.
        reply: Reply,
    },
    /// Find nodes matching a selector.
    Find {
        /// Search criteria.
        args: FindArgs,
        /// Reply channel.
        reply: Reply,
    },
    /// Dispatch a semantic accessibility action.
    Act {
        /// Node, action, optional value.
        args: ActArgs,
        /// Reply channel.
        reply: Reply,
    },
    /// Dispatch a pointer event.
    Pointer {
        /// Kind, coordinates, deltas.
        args: PointerArgs,
        /// Reply channel.
        reply: Reply,
    },
    /// Dispatch a key press.
    Key {
        /// Key name or character plus modifiers.
        args: KeyArgs,
        /// Reply channel.
        reply: Reply,
    },
    /// Dispatch an OS file drop.
    DropFiles {
        /// Paths, point, optional node anchor.
        args: DropFilesArgs,
        /// Reply channel.
        reply: Reply,
    },
    /// Type text into the focused input.
    TypeText {
        /// Text to type.
        text: String,
        /// Settle after dispatching.
        settle: Option<bool>,
        /// Reply channel.
        reply: Reply,
    },
    /// Wait for expectations.
    Wait {
        /// Expectations and timeout — boxed, it dwarfs the other payloads.
        args: Box<WaitArgs>,
        /// Reply channel.
        reply: Reply,
    },
    /// Capture a PNG screenshot.
    Screenshot {
        /// Reply channel.
        reply: Reply,
    },
    /// Remount the app.
    Restart {
        /// Reply channel.
        reply: Reply,
    },
    /// Advance the virtual animation clock.
    Advance {
        /// Duration and capture flag.
        args: AdvanceArgs,
        /// Reply channel.
        reply: Reply,
    },
}

/// Cloneable handle a tool uses to reach the session thread.
///
/// Dropping every handle — which happens when the MCP server exits and its
/// tool registry drops — closes the channel and ends the session loop.
/// Commands are boxed: the variants' argument records differ widely in size.
#[derive(Clone, Debug)]
pub struct SessionHandle(Sender<Box<Command>>);

impl SessionHandle {
    pub const fn new(sender: Sender<Box<Command>>) -> Self {
        Self(sender)
    }

    /// Sends a command and awaits its result.
    ///
    /// # Errors
    ///
    /// Fails only when the session has ended: each reply channel is
    /// `bounded(1)`, so a live session can always answer.
    pub async fn request(
        &self,
        command: impl FnOnce(Reply) -> Command,
    ) -> aither_core::Result<ToolResult> {
        let (reply, rx) = async_channel::bounded(1);
        self.0
            .send(Box::new(command(reply)))
            .await
            .map_err(|_| aither_core::Error::msg("waterui-mcp session has ended"))?;
        rx.recv()
            .await
            .map_err(|_| aither_core::Error::msg("waterui-mcp session dropped a command"))
    }
}

impl ToolDispatch for SessionHandle {
    fn snapshot(&self, args: SnapshotArgs) -> impl Future<Output = ToolResult> + Send {
        let handle = self.clone();
        async move {
            handle
                .request(|reply| Command::Snapshot {
                    format: args.format(),
                    reply,
                })
                .await
                .unwrap_or_else(|error| ToolResult::error(error.to_string()))
        }
    }

    fn find(&self, args: FindArgs) -> impl Future<Output = ToolResult> + Send {
        let handle = self.clone();
        async move {
            handle
                .request(|reply| Command::Find { args, reply })
                .await
                .unwrap_or_else(|error| ToolResult::error(error.to_string()))
        }
    }

    fn act(&self, args: ActArgs) -> impl Future<Output = ToolResult> + Send {
        let handle = self.clone();
        async move {
            handle
                .request(|reply| Command::Act { args, reply })
                .await
                .unwrap_or_else(|error| ToolResult::error(error.to_string()))
        }
    }

    fn pointer(&self, args: PointerArgs) -> impl Future<Output = ToolResult> + Send {
        let handle = self.clone();
        async move {
            handle
                .request(|reply| Command::Pointer { args, reply })
                .await
                .unwrap_or_else(|error| ToolResult::error(error.to_string()))
        }
    }

    fn key(&self, args: KeyArgs) -> impl Future<Output = ToolResult> + Send {
        let handle = self.clone();
        async move {
            handle
                .request(|reply| Command::Key { args, reply })
                .await
                .unwrap_or_else(|error| ToolResult::error(error.to_string()))
        }
    }

    fn drop_files(&self, args: DropFilesArgs) -> impl Future<Output = ToolResult> + Send {
        let handle = self.clone();
        async move {
            handle
                .request(|reply| Command::DropFiles { args, reply })
                .await
                .unwrap_or_else(|error| ToolResult::error(error.to_string()))
        }
    }

    fn type_text(&self, args: TypeTextArgs) -> impl Future<Output = ToolResult> + Send {
        let handle = self.clone();
        async move {
            let (text, settle) = args.into_parts();
            handle
                .request(|reply| Command::TypeText {
                    text,
                    settle,
                    reply,
                })
                .await
                .unwrap_or_else(|error| ToolResult::error(error.to_string()))
        }
    }

    fn wait(&self, args: WaitArgs) -> impl Future<Output = ToolResult> + Send {
        let handle = self.clone();
        async move {
            handle
                .request(|reply| Command::Wait {
                    args: Box::new(args),
                    reply,
                })
                .await
                .unwrap_or_else(|error| ToolResult::error(error.to_string()))
        }
    }

    fn screenshot(&self, _args: ScreenshotArgs) -> impl Future<Output = ToolResult> + Send {
        let handle = self.clone();
        async move {
            handle
                .request(|reply| Command::Screenshot { reply })
                .await
                .unwrap_or_else(|error| ToolResult::error(error.to_string()))
        }
    }

    fn restart(&self, _args: RestartArgs) -> impl Future<Output = ToolResult> + Send {
        let handle = self.clone();
        async move {
            handle
                .request(|reply| Command::Restart { reply })
                .await
                .unwrap_or_else(|error| ToolResult::error(error.to_string()))
        }
    }

    fn advance(&self, args: AdvanceArgs) -> impl Future<Output = ToolResult> + Send {
        let handle = self.clone();
        async move {
            handle
                .request(|reply| Command::Advance { args, reply })
                .await
                .unwrap_or_else(|error| ToolResult::error(error.to_string()))
        }
    }
}

/// Roles [`Selector::role`] can take, mapped from the `snake_case` names the
/// tree prints. AccessKit offers no name parsing, and its `Role` enum has no
/// stable variant list, so the searchable names are exactly the roles
/// waterui-testing exposes.
const NAMED_ROLES: &[Role] = &[
    Role::BUTTON,
    Role::LABEL,
    Role::TEXT_INPUT,
    Role::PASSWORD_INPUT,
    Role::CHECKBOX,
    Role::SWITCH,
    Role::SLIDER,
    Role::IMAGE,
    Role::SCROLL_VIEW,
    Role::LIST,
    Role::LIST_ITEM,
    Role::TAB,
    Role::TAB_LIST,
    Role::COMBOBOX,
    Role::OPTION,
    Role::MULTILINE_TEXT_INPUT,
    Role::LINK,
    Role::HEADER,
    Role::FOOTER,
    Role::PROGRESS_INDICATOR,
    Role::SPIN_BUTTON,
    Role::RADIO_BUTTON,
    Role::MENU,
    Role::MENU_BAR,
    Role::MENU_ITEM,
    Role::MENU_ITEM_CHECKBOX,
    Role::MENU_ITEM_RADIO,
    Role::TAB_PANEL,
    Role::TABLE,
    Role::CELL,
    Role::COLUMN_HEADER,
    Role::GROUP,
    Role::WINDOW,
    Role::MAIN,
    Role::NAVIGATION,
    Role::SEARCH,
    Role::ARTICLE,
    Role::SECTION,
];

/// Resolves a `snake_case` role name to a [`Role`].
///
/// # Errors
///
/// Returns a message naming the unknown role and listing the searchable ones.
fn resolve_role(name: &str) -> Result<Role, String> {
    NAMED_ROLES
        .iter()
        .copied()
        .find(|role| tree::role_name(*role) == name)
        .ok_or_else(|| {
            let known = NAMED_ROLES
                .iter()
                .map(|role| tree::role_name(*role))
                .collect::<Vec<_>>()
                .join(", ");
            format!("unknown role `{name}`; known roles: {known}")
        })
}

/// Builds the [`Selector`] `find` and `wait`'s expectations take.
///
/// Scope anchors (`within`/`children_of`) resolve against the current tree,
/// which is why the app is borrowed mutably.
///
/// # Errors
///
/// Returns a message when `role` is not a searchable name, when both scope
/// anchors are set, or when a scope anchor does not resolve.
fn selector_from<R: OffscreenSession>(
    app: &mut SemanticApp<R>,
    args: &SelectorArgs,
) -> Result<Selector, String> {
    if args.within().is_some() && args.children_of().is_some() {
        return Err("`within` and `children_of` are mutually exclusive".to_owned());
    }
    let mut selector = Selector::new();
    if let Some(role) = &args.role() {
        selector = selector.role(resolve_role(role)?);
    }
    if let Some(label) = args.label() {
        selector = selector.label(label.to_owned());
    }
    if let Some(label_contains) = args.label_contains() {
        selector = selector.label_contains(label_contains.to_owned());
    }
    if let Some(identifier) = args.identifier() {
        selector = selector.identifier(identifier.to_owned());
    }
    if let Some(value) = args.value() {
        selector = selector.value(value.to_owned());
    }
    if let Some(value_contains) = args.value_contains() {
        selector = selector.value_contains(value_contains.to_owned());
    }
    if let Some(enabled) = args.enabled() {
        selector = selector.enabled(enabled);
    }
    if let Some(selected) = args.selected() {
        selector = selector.selected(selected);
    }
    if let Some(checked) = args.checked() {
        selector = selector.checked(checked);
    }
    if args.mixed().unwrap_or(false) {
        selector = selector.mixed();
    }
    if let Some(expanded) = args.expanded() {
        selector = selector.expanded(expanded);
    }
    if let Some(busy) = args.busy() {
        selector = selector.busy(busy);
    }
    if let Some(hidden) = args.hidden() {
        selector = selector.hidden(hidden);
    }
    let mut scope = |id: u64| -> Result<waterui_testing::ElementRef<R>, String> {
        app.element(NodeId::from(AccessibilityNodeId(id)))
            .ok_or_else(|| format!("scope anchor node #{id} is not in the current tree"))
    };
    if let Some(id) = args.within() {
        selector = selector.within(scope(id)?);
    }
    if let Some(id) = args.children_of() {
        selector = selector.children_of(scope(id)?);
    }
    Ok(selector)
}

/// Numeric-valued roles whose `set_value` data travels as
/// [`ActionData::NumericValue`].
const NUMERIC_ROLES: &[Role] = &[Role::SLIDER, Role::SPIN_BUTTON, Role::PROGRESS_INDICATOR];

/// Owns the mounted app on the session thread and executes [`Command`]s
/// against it. Every mutating command settles and answers with the fresh tree,
/// so agents never need a follow-up `snapshot`.
pub struct Session<'a> {
    app: OffscreenApp,
    mount: Box<dyn FnMut() -> OffscreenApp + 'a>,
}

impl<'a> Session<'a> {
    /// Mounts the app once on this thread.
    pub fn new(mount: impl FnMut() -> OffscreenApp + 'a) -> Self {
        let mut mount = mount;
        Self {
            app: mount(),
            mount: Box::new(mount),
        }
    }

    /// Executes one command and replies on its channel. A dropped receiver —
    /// the tool future was cancelled — simply discards the result.
    pub fn execute(&mut self, command: Box<Command>) {
        tracing::debug!(?command, "waterui-mcp executing command");
        match *command {
            Command::Snapshot { format, reply } => {
                let _ = reply.try_send(self.snapshot(format));
            }
            Command::Find { args, reply } => {
                let _ = reply.try_send(self.find(&args));
            }
            Command::Act { args, reply } => {
                let _ = reply.try_send(self.act(&args));
            }
            Command::Pointer { args, reply } => {
                let _ = reply.try_send(self.pointer(&args));
            }
            Command::Key { args, reply } => {
                let _ = reply.try_send(self.key(&args));
            }
            Command::DropFiles { args, reply } => {
                let _ = reply.try_send(self.drop_files(&args));
            }
            Command::TypeText {
                text,
                settle,
                reply,
            } => {
                self.app.queue_text_input(text);
                let _ = reply.try_send(self.finish_input(settle));
            }
            Command::Wait { args, reply } => {
                let _ = reply.try_send(self.wait(&args));
            }
            Command::Screenshot { reply } => {
                let _ = reply.try_send(self.screenshot());
            }
            Command::Restart { reply } => {
                self.app = (self.mount)();
                let _ = reply.try_send(self.tree_text());
            }
            Command::Advance { args, reply } => {
                let _ = reply.try_send(self.advance(&args));
            }
        }
    }

    fn tree_text(&self) -> ToolResult {
        ToolResult::text(tree::render_text(&self.app))
    }

    fn snapshot(&self, format: SnapshotFormat) -> ToolResult {
        match format {
            SnapshotFormat::Text => self.tree_text(),
            SnapshotFormat::Json => match tree::render_json(&self.app) {
                Ok(json) => ToolResult::text(json),
                Err(error) => ToolResult::error(format!("failed to serialize tree: {error}")),
            },
        }
    }

    fn find(&mut self, args: &FindArgs) -> ToolResult {
        let selector = match selector_from(&mut self.app, args.criteria()) {
            Ok(selector) => selector,
            Err(error) => return ToolResult::error(error),
        };
        let elements = self.app.resolve_elements(&selector);
        let focus = self.app.tree().focus();
        let lines = elements
            .iter()
            .map(|element| tree::node_line(element.node(), element.id() == focus))
            .collect::<Vec<_>>();
        if lines.is_empty() {
            ToolResult::error("no nodes matched")
        } else {
            ToolResult::text(lines.join("\n"))
        }
    }

    fn act(&mut self, args: &ActArgs) -> ToolResult {
        if matches!(args.action(), ActAction::ClearFocus) {
            self.app.queue_clear_ui_focus();
            return self.finish_input(args.settle());
        }
        let Some(node) = args.node() else {
            return ToolResult::error(format!("act `{}` requires `node`", args.action().as_str()));
        };
        let node_id = NodeId::from(AccessibilityNodeId(node));
        let revision = self.app.tree().revision();
        let Some(node_snapshot) = self.app.tree().node(node_id).cloned() else {
            return ToolResult::error(format!("unknown node #{node} at revision {revision}"));
        };
        let handled = match act_request(args, &node_snapshot) {
            Ok(ActDispatch::Scroll(scroll)) => {
                if !scroll.is_supported(&node_snapshot) {
                    return unsupported_action_error(
                        &node_snapshot,
                        self.app.tree().focus() == node_id,
                        args.action().as_str(),
                    );
                }
                scroll.queue(&mut self.app, node_id)
            }
            Ok(ActDispatch::Accessibility(action, data)) => {
                if !node_snapshot.actions().contains(&action) {
                    return unsupported_action_error(
                        &node_snapshot,
                        self.app.tree().focus() == node_id,
                        args.action().as_str(),
                    );
                }
                self.app.queue_action(node_id, action, data)
            }
            Err(error) => return ToolResult::error(error),
        };
        if !handled {
            return ToolResult::error(format!(
                "the runtime did not handle `{}` on node #{node}",
                args.action().as_str(),
            ));
        }
        self.finish_input(args.settle())
    }

    /// Resolves the point an input tool dispatches at: viewport `x`/`y`
    /// verbatim, or a point inside the anchor node's interaction owner
    /// projected through its clip chain and the window when `node` is
    /// set — the point a pointer can actually reach, never a spot inside
    /// the clipped region where the event would land on whatever lies
    /// beneath the clip. `tool` names the caller in errors.
    fn pointer_point(
        &mut self,
        tool: &str,
        node: Option<u64>,
        x: f32,
        y: f32,
    ) -> Result<(f32, f32), ToolResult> {
        let Some(id) = node else {
            return Ok((x, y));
        };
        let node_id = NodeId::from(AccessibilityNodeId(id));
        let Some(element) = self.app.element(node_id) else {
            return Err(ToolResult::error(format!(
                "anchor node #{id} is not in the current tree"
            )));
        };
        let line = tree::node_line(element.node(), self.app.tree().focus() == node_id);
        self.app
            .activation_point(node_id, x, y)
            .map_err(|error| ToolResult::error(format!("{tool} cannot reach {line}: {error}")))
    }

    fn pointer(&mut self, args: &PointerArgs) -> ToolResult {
        let tool = format!(
            "pointer {}",
            tree::snake_case(&format!("{:?}", args.kind()))
        );
        let (x, y) = match self.pointer_point(&tool, args.node(), args.x(), args.y()) {
            Ok(point) => point,
            Err(result) => return result,
        };
        match args.kind() {
            PointerKind::Tap => {
                self.app.queue_pointer_down(x, y);
                self.app.queue_pointer_up(x, y);
            }
            PointerKind::Down => self.app.queue_pointer_down(x, y),
            PointerKind::Up => self.app.queue_pointer_up(x, y),
            PointerKind::Move => self.app.queue_pointer_move(x, y),
            PointerKind::Hover => self.app.queue_hover_at(x, y),
            PointerKind::SecondaryClick => self.app.queue_secondary_click(x, y),
            PointerKind::Drag => {
                let (Some(to_x), Some(to_y)) = (args.to_x(), args.to_y()) else {
                    return ToolResult::error("`drag` requires `to_x` and `to_y`");
                };
                let anchor = args.to_node().or_else(|| args.node());
                let (to_x, to_y) = match self.pointer_point(&tool, anchor, to_x, to_y) {
                    Ok(point) => point,
                    Err(result) => return result,
                };
                let steps = args.steps().map_or_else(DragOptions::default, |steps| {
                    DragOptions::default().with_steps(steps)
                });
                self.app.queue_drag_from_to_with(x, y, to_x, to_y, steps);
            }
            PointerKind::Scroll => {
                self.app.queue_scroll_at(
                    x,
                    y,
                    args.dx().unwrap_or(0.0),
                    args.dy().unwrap_or(0.0),
                    matches!(args.unit(), Some(ScrollUnit::Line)),
                );
            }
            PointerKind::Magnify => {
                let Some(factor) = args.factor() else {
                    return ToolResult::error("`magnify` requires `factor`");
                };
                self.app.queue_magnify_at(x, y, factor);
            }
        }
        self.finish_input(args.settle())
    }

    fn drop_files(&mut self, args: &DropFilesArgs) -> ToolResult {
        if args.paths().is_empty() {
            return ToolResult::error("`drop_files` requires at least one path");
        }
        let (x, y) = match self.pointer_point("drop_files", args.node(), args.x(), args.y()) {
            Ok(point) => point,
            Err(result) => return result,
        };
        self.app.queue_drop_files_at(x, y, args.paths());
        self.finish_input(args.settle())
    }

    fn key(&mut self, args: &KeyArgs) -> ToolResult {
        let mut modifiers = waterui_testing::Modifiers::default();
        for name in args.modifiers() {
            match name.as_str() {
                "shift" => modifiers.shift = true,
                "ctrl" => modifiers.control = true,
                "alt" => modifiers.alt = true,
                "meta" => modifiers.super_key = true,
                other => {
                    return ToolResult::error(format!(
                        "unknown modifier `{other}`; expected shift, ctrl, alt, or meta"
                    ));
                }
            }
        }
        let mut chars = args.key().chars();
        let key = if let (Some(ch), None) = (chars.next(), chars.next()) {
            KeyCode::Character(ch.to_string())
        } else {
            KeyCode::Named(args.key().to_owned())
        };
        self.app.queue_key_press(key.clone(), modifiers);
        self.app.queue_key_release(key, modifiers);
        self.finish_input(args.settle())
    }

    /// Answers an input dispatch: `settle` (the default) pumps the runtime to
    /// quiescence and returns the fresh tree; `settle: false` leaves the
    /// queued input's transient observable to `advance` and `screenshot`.
    fn finish_input(&mut self, settle: Option<bool>) -> ToolResult {
        if settle.unwrap_or(true) {
            self.app.settle();
            self.tree_text()
        } else {
            ToolResult::text(
                "queued (not settled); use `advance` or `screenshot` to observe the transient",
            )
        }
    }

    fn advance(&mut self, args: &AdvanceArgs) -> ToolResult {
        let duration = args
            .duration_ms()
            .map_or(VIRTUAL_FRAME, Duration::from_millis);
        if args.screenshot().unwrap_or(false) {
            // The readback pump inside `snapshot` is the last frame of the
            // advance, so the image lands exactly `duration` past the previous
            // instant.
            self.app.pump_for(duration.saturating_sub(VIRTUAL_FRAME));
            return self.screenshot();
        }
        self.app.pump_for(duration);
        let status = if self.app.is_settled() {
            "settled"
        } else {
            "animating"
        };
        ToolResult::text(format!(
            "advanced {}ms; {status}\n\n{}",
            duration.as_millis(),
            tree::render_text(&self.app)
        ))
    }

    fn wait(&mut self, args: &WaitArgs) -> ToolResult {
        let mut expectations = Vec::new();
        if let Some(expect) = &args.exists() {
            match selector_from(&mut self.app, expect.selector()) {
                Ok(selector) => {
                    expectations.push(apply_inverted(
                        Expectation::exists(selector),
                        expect.inverted(),
                    ));
                }
                Err(error) => return ToolResult::error(error),
            }
        }
        if let Some(expect) = &args.not_exists() {
            match selector_from(&mut self.app, expect.selector()) {
                Ok(selector) => expectations.push(apply_inverted(
                    Expectation::not_exists(selector),
                    expect.inverted(),
                )),
                Err(error) => return ToolResult::error(error),
            }
        }
        if let Some(value_eq) = &args.value_eq() {
            match selector_from(&mut self.app, value_eq.selector()) {
                Ok(selector) => expectations.push(apply_inverted(
                    Expectation::value_eq(selector, value_eq.value().to_owned()),
                    value_eq.inverted(),
                )),
                Err(error) => return ToolResult::error(error),
            }
        }
        if let Some(expect) = &args.focus() {
            match selector_from(&mut self.app, expect.selector()) {
                Ok(selector) => expectations.push(apply_inverted(
                    Expectation::ui_focus(selector),
                    expect.inverted(),
                )),
                Err(error) => return ToolResult::error(error),
            }
        }
        if expectations.is_empty() {
            return ToolResult::error(
                "`wait` requires at least one of `exists`, `not_exists`, `value_eq`, or `focus`",
            );
        }
        let timeout = Duration::from_millis(args.timeout_ms().unwrap_or(5000));
        let options =
            WaitOptions::new(timeout).enforce_order(args.enforce_order().unwrap_or(false));
        let status = match self.app.wait_for(&expectations, options) {
            WaitResult::Completed => "fulfilled",
            WaitResult::TimedOut => "timed out",
            WaitResult::IncorrectOrder => "incorrect_order",
            WaitResult::InvertedFulfillment => "inverted_fulfillment",
        };
        ToolResult::text(format!("{status}\n\n{}", tree::render_text(&self.app)))
    }

    fn screenshot(&mut self) -> ToolResult {
        let mut snapshot = self.app.snapshot_with_popups();
        crate::png::flatten_alpha_over_white(snapshot.rgba8_mut());
        match crate::png::encode(&snapshot) {
            Ok(bytes) => ToolResult::image(bytes, "image/png"),
            Err(error) => ToolResult::error(format!("failed to encode screenshot: {error}")),
        }
    }
}

/// Applies a `wait` argument's `inverted` flag to a built expectation.
fn apply_inverted(
    expectation: waterui_testing::Expectation,
    inverted: Option<bool>,
) -> waterui_testing::Expectation {
    if inverted.unwrap_or(false) {
        expectation.inverted()
    } else {
        expectation
    }
}

fn unsupported_action_error(
    node_snapshot: &waterui_testing::NodeSnapshot,
    focused: bool,
    action_name: &str,
) -> ToolResult {
    let supported = node_snapshot
        .actions()
        .iter()
        .map(|action| tree::snake_case(&format!("{action:?}")))
        .collect::<Vec<_>>()
        .join(", ");
    ToolResult::error(format!(
        "node {} does not support `{action_name}`; supported actions: {supported}",
        tree::node_line(node_snapshot, focused),
    ))
}

#[derive(Clone, Copy)]
enum ScrollAct {
    Down,
    Up,
    Left,
    Right,
    IntoView,
}

impl ScrollAct {
    fn is_supported(self, node: &waterui_testing::NodeSnapshot) -> bool {
        match self {
            Self::Down => node.supports_scroll_down(),
            Self::Up => node.supports_scroll_up(),
            Self::Left => node.supports_scroll_left(),
            Self::Right => node.supports_scroll_right(),
            Self::IntoView => node.supports_scroll_into_view(),
        }
    }

    fn queue(self, app: &mut OffscreenApp, node_id: NodeId) -> bool {
        match self {
            Self::Down => app.queue_scroll_down(node_id),
            Self::Up => app.queue_scroll_up(node_id),
            Self::Left => app.queue_scroll_left(node_id),
            Self::Right => app.queue_scroll_right(node_id),
            Self::IntoView => app.queue_scroll_into_view(node_id),
        }
    }
}

enum ActDispatch {
    Scroll(ScrollAct),
    Accessibility(Action, Option<ActionData>),
}

/// Maps an `act` request onto either a `waterui-testing` scroll call or an
/// AccessKit action and its optional data.
///
/// # Errors
///
/// Returns a message for an unknown action name, a `set_value` /
/// `replace_text` call missing its `value`, or a `set_value` on a
/// numeric-role node whose `value` does not parse as `f64`.
fn act_request(
    args: &ActArgs,
    node: &waterui_testing::NodeSnapshot,
) -> Result<ActDispatch, String> {
    let value = || {
        args.value()
            .ok_or_else(|| format!("action `{}` requires `value`", args.action().as_str()))
    };
    match args.action() {
        ActAction::Click => Ok(ActDispatch::Accessibility(Action::Click, None)),
        ActAction::Focus => Ok(ActDispatch::Accessibility(Action::Focus, None)),
        ActAction::Increment => Ok(ActDispatch::Accessibility(Action::Increment, None)),
        ActAction::Decrement => Ok(ActDispatch::Accessibility(Action::Decrement, None)),
        ActAction::Expand => Ok(ActDispatch::Accessibility(Action::Expand, None)),
        ActAction::Collapse => Ok(ActDispatch::Accessibility(Action::Collapse, None)),
        ActAction::ScrollForward => Ok(ActDispatch::Scroll(ScrollAct::Down)),
        ActAction::ScrollBackward => Ok(ActDispatch::Scroll(ScrollAct::Up)),
        ActAction::ScrollLeft => Ok(ActDispatch::Scroll(ScrollAct::Left)),
        ActAction::ScrollRight => Ok(ActDispatch::Scroll(ScrollAct::Right)),
        ActAction::ScrollIntoView => Ok(ActDispatch::Scroll(ScrollAct::IntoView)),
        ActAction::ClearFocus => {
            unreachable!("clear_focus is dispatched before node resolution")
        }
        ActAction::ReplaceText => Ok(ActDispatch::Accessibility(
            Action::ReplaceSelectedText,
            Some(ActionData::Value(value()?.into())),
        )),
        ActAction::SetValue => {
            let value = value()?;
            let data = if NUMERIC_ROLES.iter().any(|role| *role == node.role()) {
                ActionData::NumericValue(value.parse::<f64>().map_err(|_| {
                    format!(
                        "`set_value` on a {} needs a numeric value, got `{value}`",
                        tree::role_name(node.role())
                    )
                })?)
            } else {
                ActionData::Value(value.into())
            };
            Ok(ActDispatch::Accessibility(Action::SetValue, Some(data)))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use async_channel::Receiver;
    use waterui::Binding;
    use waterui::Signal as _;
    use waterui::Url;
    use waterui::ViewExt as _;
    use waterui::component::text;
    use waterui::drag_drop::Files;

    use super::*;

    fn dropped_paths() -> Vec<PathBuf> {
        vec![
            PathBuf::from("/tmp/report.pdf"),
            PathBuf::from("/tmp/photo.png"),
        ]
    }

    /// A session whose app is one viewport-sized drop destination recording
    /// the paths each delivered `Files` payload carries — the evidence a
    /// `drop_files` command reached the view.
    fn drop_files_session() -> (Session<'static>, Binding<Vec<PathBuf>>) {
        let received = Binding::container(Vec::<PathBuf>::new());
        let recordings = received.clone();
        let session = Session::new(move || {
            let recordings = recordings.clone();
            let mut app = waterui_testing::ui()
                .theme(hydrolysis_m3::Material3::defaults())
                .viewport(360, 240)
                .mount_offscreen(move || {
                    let recordings = recordings.clone();
                    text("Drop files here")
                        .width(360.0)
                        .height(240.0)
                        .drop_destination(move |files: Files| {
                            recordings.with_mut(|paths| {
                                paths.extend(files.urls().iter().filter_map(Url::to_file_path));
                            });
                        })
                });
            app.settle();
            app
        });
        (session, received)
    }

    fn run_command(
        session: &mut Session<'_>,
        command: impl FnOnce(Reply) -> Command,
    ) -> ToolResult {
        let (reply, rx): (Reply, Receiver<ToolResult>) = async_channel::bounded(1);
        session.execute(Box::new(command(reply)));
        rx.try_recv().expect("the command replies")
    }

    fn snapshot_text(session: &mut Session<'_>) -> String {
        let result = run_command(session, |reply| Command::Snapshot {
            format: SnapshotFormat::Text,
            reply,
        });
        assert!(!result.is_error(), "{:?}", result.error_message());
        result.as_text().expect("a text snapshot").to_owned()
    }

    /// The node id the `#<id> ...` tree line carrying `label` reports.
    fn node_id_of(tree: &str, label: &str) -> u64 {
        let line = tree
            .lines()
            .find(|line| line.contains(label))
            .unwrap_or_else(|| panic!("no `{label}` in tree:\n{tree}"));
        line.split_whitespace()
            .find_map(|token| token.strip_prefix('#'))
            .unwrap_or_else(|| panic!("no node id in `{line}`"))
            .parse()
            .expect("a numeric node id")
    }

    #[test]
    fn drop_files_at_a_point_delivers_every_path() {
        let (mut session, received) = drop_files_session();
        let result = run_command(&mut session, |reply| Command::DropFiles {
            args: DropFilesArgs::new(dropped_paths(), 180.0, 120.0),
            reply,
        });
        assert!(!result.is_error(), "{:?}", result.error_message());
        assert_eq!(received.snapshot(), dropped_paths());
    }

    #[test]
    fn drop_files_anchored_to_a_node_delivers() {
        let (mut session, received) = drop_files_session();
        let node = node_id_of(&snapshot_text(&mut session), "Drop files here");
        let result = run_command(&mut session, |reply| Command::DropFiles {
            args: DropFilesArgs::new(dropped_paths(), 0.5, 0.5)
                .with_node(node)
                .with_settle(true),
            reply,
        });
        assert!(!result.is_error(), "{:?}", result.error_message());
        assert_eq!(received.snapshot(), dropped_paths());
    }

    #[test]
    fn drop_files_rejects_an_empty_path_list() {
        let (mut session, _) = drop_files_session();
        let result = run_command(&mut session, |reply| Command::DropFiles {
            args: DropFilesArgs::new(Vec::new(), 10.0, 10.0),
            reply,
        });
        assert!(result.is_error());
        assert!(
            result
                .error_message()
                .is_some_and(|message| message.contains("at least one path"))
        );
    }
}
