//! `.wmeta` directory record codec for a Network Extension packet tunnel
//! provider.
//!
//! A crate whose provider class is defined in Rust emits one
//! [`PACKET_TUNNEL_RECORD`] record. Its NUL-free payload is
//! `v1\n<class>\n<register>`: the Objective-C class `NEProvider` instantiates,
//! and the C symbol that registers that class with the Objective-C runtime.
//! The packager generates the extension's entry, which calls `register`
//! before the runtime looks the class up by name.

use alloc::format;
use alloc::string::String;
use core::fmt;

/// Name of the packet tunnel provider's `.wmeta` directory record.
pub const PACKET_TUNNEL_RECORD: &str = "waterui_meta_network_extension_packet_tunnel";

const PAYLOAD_VERSION: &str = "v1";

/// A packet tunnel provider declaration, borrowed from a record's payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketTunnelProvider<'a> {
    class: &'a str,
    register: &'a str,
}

impl<'a> PacketTunnelProvider<'a> {
    /// A provider whose Objective-C class `class` is registered by calling the
    /// C symbol `register`.
    #[must_use]
    pub const fn new(class: &'a str, register: &'a str) -> Self {
        Self { class, register }
    }

    /// The Objective-C class name.
    #[must_use]
    pub const fn class(&self) -> &'a str {
        self.class
    }

    /// The C symbol registering the class.
    #[must_use]
    pub const fn register(&self) -> &'a str {
        self.register
    }

    /// The record payload.
    #[must_use]
    pub fn encode(&self) -> String {
        format!("{PAYLOAD_VERSION}\n{}\n{}", self.class, self.register)
    }

    /// Decodes a record payload.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError`] when the payload is not UTF-8, carries another
    /// version, or lacks a non-empty identifier for either field.
    pub fn decode(payload: &'a [u8]) -> Result<Self, DecodeError> {
        let text = core::str::from_utf8(payload).map_err(|_| DecodeError::NotUtf8)?;
        let mut fields = text.split('\n');
        let version = fields.next().unwrap_or_default();
        if version != PAYLOAD_VERSION {
            return Err(DecodeError::Version);
        }
        let (Some(class), Some(register), None) = (fields.next(), fields.next(), fields.next())
        else {
            return Err(DecodeError::Shape);
        };
        if !is_identifier(class) || !is_identifier(register) {
            return Err(DecodeError::Shape);
        }
        Ok(Self { class, register })
    }
}

/// Whether `name` is a C identifier, which both an Objective-C class name and
/// a C symbol are.
fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// Why a packet tunnel provider payload does not decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecodeError {
    /// The payload is not UTF-8.
    NotUtf8,
    /// The payload names a version this codec does not read.
    Version,
    /// The payload is not `class` and `register` C identifiers.
    Shape,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotUtf8 => "the payload is not UTF-8",
            Self::Version => "the payload is not a v1 packet tunnel provider declaration",
            Self::Shape => {
                "the payload does not carry a class name and a registration symbol, both C identifiers"
            }
        })
    }
}

impl core::error::Error for DecodeError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_rejects_malformed_payloads() {
        let provider = PacketTunnelProvider::new("AcmeTunnel", "acme_register_tunnel");
        let payload = provider.encode();
        assert_eq!(
            PacketTunnelProvider::decode(payload.as_bytes()),
            Ok(provider)
        );
        for bad in [
            "v2\nAcmeTunnel\nacme_register_tunnel",
            "v1\nAcmeTunnel",
            "v1\nAcme Tunnel\nacme_register_tunnel",
            "v1\nAcmeTunnel\n9register",
            "v1\nAcmeTunnel\nacme_register_tunnel\nextra",
        ] {
            assert!(
                PacketTunnelProvider::decode(bad.as_bytes()).is_err(),
                "{bad}"
            );
        }
    }
}
