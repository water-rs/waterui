//! `tracing` records, bridged to the `logs` channel.
//!
//! The inspector shows the same records `water run --logs debug` prints, so a
//! developer does not have to choose between watching a terminal and watching
//! the app.
//!
//! # Semantic-id convention
//!
//! To correlate log lines with the inspector's **View tree**, **Signals**, and
//! **Tasks** panes, emit structured fields (either directly on an event or on
//! an enclosing span) using the canonical keys:
//!
//! - [`FIELD_NODE_ID`] (`"node"`): accessibility [`NodeId`] (e.g. `node = 42`
//!   or [`node_span`])
//! - [`FIELD_SIGNAL_ID`] (`"signal"`): reactive [`SignalId`] (e.g. `signal = 7`
//!   or [`signal_span`])
//! - [`FIELD_TASK_NAME`] (`"task"`): task type or name (e.g.
//!   `task = "FramePump"` or [`task_span`])
//!
//! [`InspectorLayer`] propagates enclosing span fields onto every event emitted
//! within that span, with inner spans and event fields overriding outer values
//! for the same key.

use std::fmt;
use std::sync::Arc;

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Span, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;
use waterui_inspector_protocol::{Channel, InspectorEvent, LogLevel, LogRecord, NodeId, SignalId};

use super::hub::EventHub;

/// Canonical structured-log field key correlating a log record to a [`NodeId`]
/// in the inspector's View tree pane.
pub const FIELD_NODE_ID: &str = "node";

/// Canonical structured-log field key correlating a log record to a
/// [`SignalId`] in the inspector's Signals pane.
pub const FIELD_SIGNAL_ID: &str = "signal";

/// Canonical structured-log field key correlating a log record to a task in
/// the inspector's Tasks pane.
pub const FIELD_TASK_NAME: &str = "task";

/// Creates a `tracing` span tagged with the canonical [`FIELD_NODE_ID`] field
/// so every event logged inside its scope carries `node=<id>`.
#[must_use]
pub fn node_span(node: NodeId) -> Span {
    tracing::trace_span!("waterui.node", node = node.0)
}

/// Creates a `tracing` span tagged with the canonical [`FIELD_SIGNAL_ID`]
/// field so every event logged inside its scope carries `signal=<id>`.
#[must_use]
pub fn signal_span(signal: SignalId) -> Span {
    tracing::trace_span!("waterui.signal", signal = signal.0)
}

/// Creates a `tracing` span tagged with the canonical [`FIELD_TASK_NAME`]
/// field so every event logged inside its scope carries `task=<name>`.
#[must_use]
pub fn task_span(task: &str) -> Span {
    tracing::trace_span!("waterui.task", task = task)
}

/// Structured fields captured on a live `tracing` span so nested events
/// inherit semantic-id context (`node`, `signal`, `task`, and any custom keys).
#[derive(Default)]
struct SpanFields(Vec<(String, String)>);

impl SpanFields {
    fn merge(&mut self, fields: Vec<(String, String)>) {
        for (key, value) in fields {
            if let Some(existing) = self.0.iter_mut().find(|(k, _)| k == &key) {
                existing.1 = value;
            } else {
                self.0.push((key, value));
            }
        }
    }
}

/// A `tracing` layer that forwards records (including enclosing span fields)
/// to a connected inspector.
#[derive(Debug)]
pub struct InspectorLayer {
    hub: Arc<EventHub>,
}

impl InspectorLayer {
    /// Creates a layer publishing to `hub`.
    pub const fn new(hub: Arc<EventHub>) -> Self {
        Self { hub }
    }
}

impl<S> Layer<S> for InspectorLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, context: Context<'_, S>) {
        let mut visitor = RecordVisitor::default();
        attrs.record(&mut visitor);
        if visitor.fields.is_empty() {
            return;
        }
        if let Some(span) = context.span(id) {
            let mut extensions = span.extensions_mut();
            let mut stored = SpanFields::default();
            stored.merge(visitor.fields);
            extensions.insert(stored);
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, context: Context<'_, S>) {
        let mut visitor = RecordVisitor::default();
        values.record(&mut visitor);
        if visitor.fields.is_empty() {
            return;
        }
        if let Some(span) = context.span(id) {
            let mut extensions = span.extensions_mut();
            if let Some(stored) = extensions.get_mut::<SpanFields>() {
                stored.merge(visitor.fields);
            } else {
                let mut stored = SpanFields::default();
                stored.merge(visitor.fields);
                extensions.insert(stored);
            }
        }
    }

    fn on_event(&self, event: &Event<'_>, context: Context<'_, S>) {
        if !self.hub.wants(Channel::Logs) {
            return;
        }

        let metadata = event.metadata();
        let mut visitor = RecordVisitor::default();
        event.record(&mut visitor);

        let mut merged = SpanFields::default();
        if let Some(scope) = context.event_scope(event) {
            for span in scope.from_root() {
                if let Some(stored) = span.extensions().get::<SpanFields>() {
                    merged.merge(stored.0.clone());
                }
            }
        }
        merged.merge(visitor.fields);

        self.hub.publish(InspectorEvent::Log(LogRecord {
            level: level_of(*metadata.level()),
            target: metadata.target().to_string(),
            message: visitor.message.unwrap_or_default(),
            file: metadata.file().map(ToString::to_string),
            line: metadata.line(),
            fields: merged.0,
        }));
    }
}

/// Splits a record's `message` field from its structured fields.
#[derive(Default)]
struct RecordVisitor {
    message: Option<String>,
    fields: Vec<(String, String)>,
}

impl RecordVisitor {
    fn record(&mut self, field: &Field, value: String) {
        if field.name() == "message" {
            self.message = Some(value);
        } else {
            self.fields.push((field.name().to_string(), value));
        }
    }
}

impl Visit for RecordVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.record(field, format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.record(field, value.to_string());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record(field, value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.record(field, value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.record(field, value.to_string());
    }
}

const fn level_of(level: Level) -> LogLevel {
    match level {
        Level::TRACE => LogLevel::Trace,
        Level::DEBUG => LogLevel::Debug,
        Level::INFO => LogLevel::Info,
        Level::WARN => LogLevel::Warn,
        Level::ERROR => LogLevel::Error,
    }
}

#[cfg(test)]
mod tests {
    use tracing_subscriber::layer::SubscriberExt as _;
    use waterui_inspector_protocol::{ChannelSet, InspectorEvent, NodeId, SignalId};

    use super::{
        FIELD_NODE_ID, FIELD_SIGNAL_ID, FIELD_TASK_NAME, InspectorLayer, node_span, signal_span,
        task_span,
    };
    use crate::hub::{Dispatch, EventHub};

    fn captured_logs(f: impl FnOnce()) -> Vec<waterui_inspector_protocol::LogRecord> {
        let (hub, rx) = EventHub::new();
        hub.set_subscribed(ChannelSet::LOGS);

        let subscriber = tracing_subscriber::registry().with(InspectorLayer::new(hub));
        tracing::subscriber::with_default(subscriber, f);

        let mut records = Vec::new();
        while let Ok(dispatch) = rx.try_recv() {
            if let Dispatch::Event(envelope) = dispatch
                && let InspectorEvent::Log(record) = envelope.event
            {
                records.push(record);
            }
        }
        records
    }

    #[test]
    fn semantic_id_spans_propagate_node_signal_and_task_fields() {
        let records = captured_logs(|| {
            let _node = node_span(NodeId(42)).entered();
            let _signal = signal_span(SignalId(7)).entered();
            let _task = task_span("FramePump").entered();
            tracing::info!(phase = "layout", "settled");
        });

        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.message, "settled");
        assert!(
            record
                .fields
                .contains(&(FIELD_NODE_ID.to_owned(), "42".to_owned()))
        );
        assert!(
            record
                .fields
                .contains(&(FIELD_SIGNAL_ID.to_owned(), "7".to_owned()))
        );
        assert!(
            record
                .fields
                .contains(&(FIELD_TASK_NAME.to_owned(), "FramePump".to_owned()))
        );
        assert!(
            record
                .fields
                .contains(&("phase".to_owned(), "layout".to_owned()))
        );
    }

    #[test]
    fn inner_span_and_event_fields_override_outer_span_values() {
        let records = captured_logs(|| {
            let _outer = node_span(NodeId(1)).entered();
            let _inner = node_span(NodeId(2)).entered();
            tracing::warn!(node = 3_u64, "override");
        });

        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0].fields,
            vec![(FIELD_NODE_ID.to_owned(), "3".to_owned())]
        );
    }

    #[test]
    fn recorded_span_fields_reach_subsequent_events() {
        let records = captured_logs(|| {
            let span = tracing::trace_span!("dynamic", node = tracing::field::Empty);
            let _guard = span.enter();
            span.record(FIELD_NODE_ID, 99_u64);
            tracing::debug!("after record");
        });

        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0].fields,
            vec![(FIELD_NODE_ID.to_owned(), "99".to_owned())]
        );
    }
}
