//! Event fan-out.
//!
//! Producers never take a lock and never touch the client list. They publish
//! into one bounded channel; a single dispatcher thread owns every connected
//! client and does the fan-out. That keeps the hot path — a reactive-graph
//! notification, which can fire thousands of times per second — down to an
//! atomic load, a sequence bump, and a `try_send`.
//!
//! When the channel is full the event is dropped and counted. A target that
//! outruns its socket must say so; a counter that silently means "events that
//! happened to fit" is wrong exactly when the system is interesting.

use std::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use waterui_inspector_protocol::{
    Channel, ChannelSet, InspectorEvent, InspectorEventEnvelope, NodeId,
};

/// Capacity of the publish channel, in events.
///
/// Deep enough to absorb a burst between dispatcher wake-ups, shallow enough
/// that a wedged client is noticed rather than silently buffering forever.
const PUBLISH_CAPACITY: usize = 8192;

/// What the dispatcher thread consumes.
#[derive(Debug)]
pub enum Dispatch {
    /// An event to fan out to subscribed clients.
    Event(InspectorEventEnvelope),
    /// An authenticated client, handed over by the acceptor.
    Connected {
        /// Identifier the dispatcher will track it by.
        client: ClientId,
        /// The write half the dispatcher takes exclusive ownership of.
        socket: std::net::TcpStream,
        /// Channels negotiated during the handshake.
        channels: ChannelSet,
    },
    /// A client changed which channels it wants.
    Subscribed {
        /// Client whose subscription changed.
        client: ClientId,
        /// The channels it now wants.
        channels: ChannelSet,
    },
    /// The user asked to inspect a node; every attached inspector is told.
    Select {
        /// The node to reveal.
        node: waterui_inspector_protocol::NodeId,
    },
    /// A client asked whether the target is alive.
    Ping {
        /// Client to answer.
        client: ClientId,
    },
    /// A client's socket went away.
    Disconnected {
        /// Client to retire.
        client: ClientId,
    },
}

/// Identifies one connected inspector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClientId(pub u64);

/// Callback notified when an inspector changes the highlighted node.
type HighlightCallback = Arc<dyn Fn(Option<NodeId>) + Send + Sync>;

/// Shared publishing endpoint held by every producer.
pub struct EventHub {
    seq: AtomicU64,
    next_client: AtomicU64,
    /// Union of every connected client's subscription.
    ///
    /// Producers read this to decide whether to do any work at all, so it must
    /// be a plain atomic load rather than anything that could block.
    subscribed: AtomicU16,
    dropped: [AtomicU64; Channel::ALL.len()],
    /// How many inspectors are attached.
    ///
    /// Read to decide whether asking to inspect an element should also launch
    /// an inspector, so it must not block either.
    clients: AtomicUsize,
    /// Node currently highlighted inside the running app, if any.
    highlighted: Mutex<Option<NodeId>>,
    /// Backend listeners notified whenever [`Self::highlighted`] changes.
    highlight_callbacks: Mutex<Vec<HighlightCallback>>,
    sender: async_channel::Sender<Dispatch>,
}

impl std::fmt::Debug for EventHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventHub")
            .field("clients", &self.clients.load(Ordering::Relaxed))
            .field("highlighted", &self.highlighted_node())
            .finish_non_exhaustive()
    }
}

impl EventHub {
    /// Creates a hub and the receiver its dispatcher thread will drain.
    pub fn new() -> (Arc<Self>, async_channel::Receiver<Dispatch>) {
        let (sender, receiver) = async_channel::bounded(PUBLISH_CAPACITY);
        let hub = Arc::new(Self {
            seq: AtomicU64::new(0),
            next_client: AtomicU64::new(0),
            subscribed: AtomicU16::new(ChannelSet::empty().bits()),
            dropped: [const { AtomicU64::new(0) }; Channel::ALL.len()],
            clients: AtomicUsize::new(0),
            highlighted: Mutex::new(None),
            highlight_callbacks: Mutex::new(Vec::new()),
            sender,
        });
        (hub, receiver)
    }

    /// Whether any connected inspector wants events on `channel`.
    ///
    /// Producers must consult this *before* measuring anything. Producing an
    /// event nobody subscribed to is the defect this whole design exists to
    /// avoid.
    #[must_use]
    pub fn wants(&self, channel: Channel) -> bool {
        let subscribed = ChannelSet::from_bits_truncate(self.subscribed.load(Ordering::Relaxed));
        subscribed.contains(channel.as_set())
    }

    /// Publishes an event, dropping and counting it if the channel is full.
    pub fn publish(&self, event: InspectorEvent) {
        let channel = event.channel();
        if !self.wants(channel) {
            return;
        }

        let envelope = InspectorEventEnvelope {
            seq: self.seq.fetch_add(1, Ordering::Relaxed),
            timestamp_unix_ms: unix_millis(),
            event,
        };

        if self.sender.try_send(Dispatch::Event(envelope)).is_err() {
            self.record_drop(channel);
        }
    }

    /// Counts one event lost on `channel`.
    pub fn record_drop(&self, channel: Channel) {
        self.dropped[channel as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// Takes the number of events dropped on `channel` since the last call.
    pub fn take_dropped(&self, channel: Channel) -> u64 {
        self.dropped[channel as usize].swap(0, Ordering::Relaxed)
    }

    /// Whether any inspector is attached.
    #[must_use]
    pub fn has_clients(&self) -> bool {
        self.clients.load(Ordering::Relaxed) > 0
    }

    /// Updates the count of attached inspector clients.
    pub fn set_client_count(&self, count: usize) {
        self.clients.store(count, Ordering::Relaxed);
    }

    /// Asks every attached inspector to reveal `node`.
    ///
    /// Does nothing when none is attached: inspecting an element is a request
    /// to an inspector, not something the application does by itself.
    pub fn select_node(&self, node: waterui_inspector_protocol::NodeId) {
        self.send_control(Dispatch::Select { node });
    }

    /// Publishes a control message from a client's reader thread.
    ///
    /// Control messages are rare, so losing one would be a correctness bug
    /// rather than backpressure; this blocks instead of dropping.
    pub fn send_control(&self, dispatch: Dispatch) {
        // A closed channel means the dispatcher is gone and the process is
        // shutting down; there is nothing useful to do about it here.
        let _ = self.sender.send_blocking(dispatch);
    }

    /// Allocates the next client identifier.
    pub fn next_client_id(&self) -> ClientId {
        ClientId(self.next_client.fetch_add(1, Ordering::Relaxed))
    }

    /// Replaces the union of client subscriptions.
    pub fn set_subscribed(&self, channels: ChannelSet) {
        self.subscribed.store(channels.bits(), Ordering::Relaxed);
    }

    /// The node currently highlighted inside the running application, if any.
    #[must_use]
    pub fn highlighted_node(&self) -> Option<NodeId> {
        *self
            .highlighted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Updates the highlighted node and notifies all registered backend
    /// listeners when the value changes.
    pub fn set_highlighted_node(&self, node: Option<NodeId>) {
        {
            let mut slot = self
                .highlighted
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *slot == node {
                return;
            }
            *slot = node;
        }
        let callbacks = self
            .highlight_callbacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for callback in callbacks {
            callback(node);
        }
    }

    /// Registers a callback invoked whenever an attached inspector changes the
    /// highlighted node (or clears it on disconnect).
    pub fn on_highlight(&self, callback: impl Fn(Option<NodeId>) + Send + Sync + 'static) {
        self.highlight_callbacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Arc::new(callback));
    }
}

/// Milliseconds since the Unix epoch.
///
/// # Contract
///
/// A system clock before the Unix epoch breaks the contract of the host: a
/// debug build panics, and a release build logs the error and stamps 0.
fn unix_millis() -> u64 {
    millis_since_epoch(SystemTime::now())
}

/// The milliseconds `time` is after the Unix epoch.
fn millis_since_epoch(time: SystemTime) -> u64 {
    let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or_else(|error| {
        waterui_core::contract_violation!(
            "system clock is before the UNIX epoch ({error}), so the timestamp is 0"
        );
        Duration::ZERO
    });
    since_epoch.as_millis().try_into().expect(
        "a u64 of milliseconds since the UNIX epoch lasts for hundreds of millions of years",
    )
}

#[cfg(test)]
mod tests {
    use super::{Dispatch, EventHub, millis_since_epoch};
    use std::time::{Duration, UNIX_EPOCH};
    use waterui_inspector_protocol::{Channel, ChannelSet, FrameKind, FrameSample, InspectorEvent};

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "system clock is before the UNIX epoch")
    )]
    fn a_clock_before_the_epoch_stamps_zero() {
        assert_eq!(millis_since_epoch(UNIX_EPOCH - Duration::from_secs(1)), 0);
    }

    fn frame() -> InspectorEvent {
        InspectorEvent::Frame(FrameSample {
            kind: FrameKind::Refresh,
            layout_us: 1,
            encode_us: 1,
            present_us: 1,
            total_us: 3,
            budget_us: 8333,
            refresh_hz: 120.0,
            layers: 1,
            clip_depth: 1,
            view_costs: Vec::new(),
        })
    }

    /// With nobody subscribed, publishing must not even enqueue. This is the
    /// property that keeps an idle inspector free.
    #[test]
    fn unsubscribed_channels_produce_nothing() {
        let (hub, receiver) = EventHub::new();
        assert!(!hub.wants(Channel::Frames));
        hub.publish(frame());
        assert_eq!(receiver.len(), 0);
    }

    #[test]
    fn subscribed_channels_are_enqueued_in_sequence() {
        let (hub, receiver) = EventHub::new();
        hub.set_subscribed(ChannelSet::FRAMES);

        hub.publish(frame());
        hub.publish(frame());

        let seqs: Vec<u64> = (0..2)
            .map(
                |_| match receiver.try_recv().expect("event should be queued") {
                    Dispatch::Event(envelope) => envelope.seq,
                    _ => panic!("expected an event"),
                },
            )
            .collect();
        assert_eq!(seqs, vec![0, 1]);
    }

    /// Overflow must be counted, not silently swallowed.
    #[test]
    fn overflow_is_counted_per_channel() {
        let (hub, receiver) = EventHub::new();
        hub.set_subscribed(ChannelSet::all());

        for _ in 0..super::PUBLISH_CAPACITY + 10 {
            hub.publish(frame());
        }

        assert_eq!(hub.take_dropped(Channel::Frames), 10);
        // Draining the counter must not double-report.
        assert_eq!(hub.take_dropped(Channel::Frames), 0);
        assert_eq!(hub.take_dropped(Channel::Signals), 0);
        assert_eq!(receiver.len(), super::PUBLISH_CAPACITY);
    }
}
