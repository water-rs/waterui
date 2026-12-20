//! Socket handling for the inspector endpoint.
//!
//! Three kinds of thread, each with a single job:
//!
//! - the **acceptor** authenticates new connections and hands them to the
//!   dispatcher;
//! - one **reader** per client turns inbound control messages into dispatches;
//! - the **dispatcher** owns every client and is the only thread that writes to
//!   an authenticated socket, so client state needs no lock.
//!
//! The dispatcher, not the acceptor, sends `Welcome`, and only once it counts
//! the client: an inspector that has been welcomed is attached, so asking to
//! inspect an element right after the handshake reveals it there instead of
//! launching a second inspector.

use std::io;
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;

use waterui_inspector_protocol::transport::{read_frame_blocking, write_frame_blocking};
use waterui_inspector_protocol::{
    Channel, ChannelSet, InspectorClientMessage, InspectorServerMessage, TargetInfo, protocol_info,
};

use super::hub::{ClientId, Dispatch, EventHub};

/// A connected inspector, owned exclusively by the dispatcher thread.
struct Client {
    id: ClientId,
    socket: TcpStream,
    channels: ChannelSet,
}

/// Runs the accept loop until the listener fails.
pub fn accept_loop(
    listener: &TcpListener,
    hub: &Arc<EventHub>,
    token: &str,
    available: ChannelSet,
) {
    for connection in listener.incoming() {
        let socket = match connection {
            Ok(socket) => socket,
            Err(error) => {
                tracing::warn!(
                    target: "waterui::inspector",
                    error = %error,
                    "Failed to accept inspector connection"
                );
                continue;
            }
        };

        let peer = socket.peer_addr().ok();
        match handshake(socket, token, available) {
            Ok((socket, channels)) => {
                tracing::debug!(
                    target: "waterui::inspector",
                    peer = ?peer,
                    channels = ?channels,
                    "Inspector connected"
                );
                spawn_client(hub, socket, channels);
            }
            Err(error) => {
                tracing::warn!(
                    target: "waterui::inspector",
                    peer = ?peer,
                    error = %error,
                    "Rejected inspector connection"
                );
            }
        }
    }
}

/// Authenticates a connection and negotiates its initial subscription.
///
/// The `Welcome` that completes the handshake is the dispatcher's to send.
fn handshake(
    mut socket: TcpStream,
    expected_token: &str,
    available: ChannelSet,
) -> io::Result<(TcpStream, ChannelSet)> {
    socket.set_nodelay(true)?;
    // A peer that connects and says nothing must not hold a thread forever.
    socket.set_read_timeout(Some(super::HANDSHAKE_TIMEOUT))?;

    let hello: InspectorClientMessage = read_frame_blocking(&mut socket)?;
    let InspectorClientMessage::Hello {
        token,
        protocol,
        channels,
    } = hello
    else {
        return Err(reject(
            &mut socket,
            io::ErrorKind::InvalidInput,
            "expected a Hello message",
        ));
    };

    if token != expected_token {
        return Err(reject(
            &mut socket,
            io::ErrorKind::PermissionDenied,
            "invalid inspector token",
        ));
    }

    if !protocol.is_compatible() {
        // Two builds of the protocol disagree about the wire format. Refusing
        // here produces one clear error instead of arbitrary decode failures
        // later.
        return Err(reject(
            &mut socket,
            io::ErrorKind::InvalidData,
            &format!(
                "inspector protocol mismatch: inspector is {}, target is {}",
                protocol.build_commit,
                protocol_info().build_commit
            ),
        ));
    }

    socket.set_read_timeout(None)?;

    Ok((socket, channels & available))
}

/// Tells the peer why it was rejected, then reports the same reason locally.
fn reject(socket: &mut TcpStream, kind: io::ErrorKind, message: &str) -> io::Error {
    let _ = write_frame_blocking(
        socket,
        &InspectorServerMessage::Error {
            message: message.to_string(),
        },
    );
    io::Error::new(kind, message.to_string())
}

/// Registers an authenticated client and starts reading its control messages.
fn spawn_client(hub: &Arc<EventHub>, socket: TcpStream, channels: ChannelSet) {
    let id = hub.next_client_id();
    let Ok(reader_socket) = socket.try_clone() else {
        tracing::warn!(
            target: "waterui::inspector",
            "Failed to clone inspector socket; dropping connection"
        );
        return;
    };

    hub.send_control(Dispatch::Connected {
        client: id,
        socket,
        channels,
    });

    let reader_hub = Arc::clone(hub);
    let spawned = thread::Builder::new()
        .name(format!("waterui-inspector-client-{}", id.0))
        .spawn(move || {
            read_control_messages(&reader_hub, id, reader_socket);
            reader_hub.send_control(Dispatch::Disconnected { client: id });
        });

    if let Err(error) = spawned {
        tracing::warn!(
            target: "waterui::inspector",
            error = %error,
            "Failed to spawn inspector reader thread"
        );
        hub.send_control(Dispatch::Disconnected { client: id });
    }
}

/// Turns inbound control messages into dispatches until the socket closes.
fn read_control_messages(hub: &EventHub, client: ClientId, mut socket: TcpStream) {
    loop {
        match read_frame_blocking::<_, InspectorClientMessage>(&mut socket) {
            Ok(InspectorClientMessage::Subscribe { channels }) => {
                hub.send_control(Dispatch::Subscribed { client, channels });
            }
            Ok(InspectorClientMessage::Highlight { node }) => {
                hub.set_highlighted_node(node);
            }
            Ok(InspectorClientMessage::Ping) => {
                hub.send_control(Dispatch::Ping { client });
            }
            Ok(InspectorClientMessage::Hello { .. }) => {
                tracing::warn!(
                    target: "waterui::inspector",
                    "Inspector sent a second Hello; ignoring"
                );
            }
            Err(error) => {
                tracing::debug!(
                    target: "waterui::inspector",
                    error = %error,
                    "Inspector disconnected"
                );
                return;
            }
        }
    }
}

/// Owns every client and performs all socket writes.
pub fn dispatch_loop(
    hub: &Arc<EventHub>,
    receiver: &async_channel::Receiver<Dispatch>,
    target: &TargetInfo,
    available: ChannelSet,
) {
    let welcome = InspectorServerMessage::Welcome {
        protocol: protocol_info(),
        target: target.clone(),
        available,
    };
    let mut clients: Vec<Client> = Vec::new();
    // A node asked for before any inspector was attached, sent to the first one
    // that arrives.
    let mut pending_select: Option<waterui_inspector_protocol::NodeId> = None;

    while let Ok(dispatch) = receiver.recv_blocking() {
        match dispatch {
            Dispatch::Event(envelope) => {
                let channel = envelope.event.channel();
                let message = InspectorServerMessage::Event { envelope };
                clients.retain_mut(|client| {
                    if !client.channels.contains(channel.as_set()) {
                        return true;
                    }
                    write_frame_blocking(&mut client.socket, &message).is_ok()
                });
                report_drops(hub, &mut clients, channel);
            }
            Dispatch::Connected {
                client,
                socket,
                channels,
            } => {
                let mut entry = Client {
                    id: client,
                    socket,
                    channels,
                };
                // Counted before it is welcomed, so the endpoint never tells
                // an inspector it is attached while still reporting nobody.
                hub.set_client_count(clients.len() + 1);
                if write_frame_blocking(&mut entry.socket, &welcome).is_ok() {
                    // Inspecting an element launches an inspector that is not
                    // connected yet, so the node it was asked to reveal waits
                    // here for it rather than being sent to nobody.
                    if let Some(node) = pending_select.take() {
                        let message = InspectorServerMessage::Select { node };
                        let _ = write_frame_blocking(&mut entry.socket, &message);
                    }
                    clients.push(entry);
                }
                update_subscription(hub, &clients, available);
            }
            Dispatch::Subscribed { client, channels } => {
                if let Some(entry) = clients.iter_mut().find(|entry| entry.id == client) {
                    entry.channels = channels & available;
                }
                update_subscription(hub, &clients, available);
            }
            Dispatch::Select { node } => {
                if clients.is_empty() {
                    pending_select = Some(node);
                } else {
                    let message = InspectorServerMessage::Select { node };
                    clients.retain_mut(|entry| {
                        write_frame_blocking(&mut entry.socket, &message).is_ok()
                    });
                }
            }
            Dispatch::Ping { client } => {
                clients.retain_mut(|entry| {
                    entry.id != client
                        || write_frame_blocking(&mut entry.socket, &InspectorServerMessage::Pong)
                            .is_ok()
                });
            }
            Dispatch::Disconnected { client } => {
                clients.retain(|entry| entry.id != client);
                update_subscription(hub, &clients, available);
            }
        }

        if clients.is_empty() {
            update_subscription(hub, &clients, available);
            hub.set_highlighted_node(None);
        }
    }
}

/// Tells subscribed clients how many events they missed on `channel`.
fn report_drops(hub: &Arc<EventHub>, clients: &mut Vec<Client>, channel: Channel) {
    let dropped = hub.take_dropped(channel);
    if dropped == 0 {
        return;
    }
    let message = InspectorServerMessage::Dropped {
        channel,
        events: dropped,
    };
    clients.retain_mut(|client| {
        if !client.channels.contains(channel.as_set()) {
            return true;
        }
        write_frame_blocking(&mut client.socket, &message).is_ok()
    });
}

/// Recomputes what any client wants, so producers can gate on one atomic.
fn update_subscription(hub: &EventHub, clients: &[Client], available: ChannelSet) {
    let union = clients
        .iter()
        .fold(ChannelSet::empty(), |set, client| set | client.channels);
    hub.set_subscribed(union & available);
    hub.set_client_count(clients.len());
}
