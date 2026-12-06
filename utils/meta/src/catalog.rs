//! Component catalog keys.
//!
//! `waterui-backend-core` generates one [`ComponentKey`] per entry of the
//! `NativeBackend` realization list; preview records and the `water` CLI
//! name catalog components through them.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

/// The section of the realization list an entry belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ComponentKind {
    /// A leaf the backend realizes from its payload alone.
    Native,
    /// A component that realizes child content.
    Parent,
    /// A metadata key wrapping content.
    Metadata,
    /// A metadata key carrying a second view beside its content.
    ParentMetadata,
}

/// One catalog entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ComponentKey {
    name: &'static str,
    kind: ComponentKind,
    renders: bool,
    enabled: bool,
}

impl ComponentKey {
    /// Creates a catalog key.
    #[must_use]
    pub const fn new(
        name: &'static str,
        kind: ComponentKind,
        renders: bool,
        enabled: bool,
    ) -> Self {
        Self {
            name,
            kind,
            renders,
            enabled,
        }
    }

    /// The entry's name in the realization list, e.g. `button`.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// The list section the entry belongs to.
    #[must_use]
    pub const fn kind(&self) -> ComponentKind {
        self.kind
    }

    /// Whether the entry changes pixels, and so counts toward rendered
    /// coverage.
    #[must_use]
    pub const fn renders(&self) -> bool {
        self.renders
    }

    /// Whether the feature behind the entry was enabled for this build.
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.enabled
    }
}

/// Name of the `.wmeta` record carrying a build's component catalog,
/// emitted once by a crate that declares catalog cases.
pub const CATALOG_META_NAME: &str = "waterui_meta_catalog";

const CATALOG_PAYLOAD_VERSION: &[u8] = b"v1";

const fn kind_tag(kind: ComponentKind) -> &'static [u8] {
    match kind {
        ComponentKind::Native => b"native",
        ComponentKind::Parent => b"parent",
        ComponentKind::Metadata => b"metadata",
        ComponentKind::ParentMetadata => b"parent_metadata",
    }
}

/// Computes the byte length of [`catalog_payload`] for `keys` in const
/// context.
#[must_use]
pub const fn catalog_payload_len(keys: &[ComponentKey]) -> usize {
    let mut len = CATALOG_PAYLOAD_VERSION.len();
    let mut i = 0;
    while i < keys.len() {
        // "\n" + name + "\t" + kind + "\t" + renders + "\t" + enabled
        len += 1 + keys[i].name.len() + 1 + kind_tag(keys[i].kind).len() + 4;
        i += 1;
    }
    len
}

const fn write<const N: usize>(out: &mut [u8; N], mut offset: usize, src: &[u8]) -> usize {
    let mut i = 0;
    while i < src.len() {
        out[offset] = src[i];
        offset += 1;
        i += 1;
    }
    offset
}

const fn flag(value: bool) -> &'static [u8] {
    if value { b"1" } else { b"0" }
}

/// Encodes `keys` as a catalog record payload in const context: a version
/// line, then one `name\tkind\trenders\tenabled` line per key.
///
/// # Panics
/// Fails const evaluation when `N` does not equal [`catalog_payload_len`].
#[must_use]
pub const fn catalog_payload<const N: usize>(keys: &[ComponentKey]) -> [u8; N] {
    assert!(
        N == catalog_payload_len(keys),
        "catalog payload buffer length must equal `catalog_payload_len`"
    );
    let mut out = [0u8; N];
    let mut offset = write(&mut out, 0, CATALOG_PAYLOAD_VERSION);
    let mut i = 0;
    while i < keys.len() {
        let key = keys[i];
        offset = write(&mut out, offset, b"\n");
        offset = write(&mut out, offset, key.name.as_bytes());
        offset = write(&mut out, offset, b"\t");
        offset = write(&mut out, offset, kind_tag(key.kind));
        offset = write(&mut out, offset, b"\t");
        offset = write(&mut out, offset, flag(key.renders));
        offset = write(&mut out, offset, b"\t");
        offset = write(&mut out, offset, flag(key.enabled));
        i += 1;
    }
    assert!(offset == N, "catalog payload wrote its exact length");
    out
}

/// One catalog entry decoded from a catalog record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEntry {
    name: String,
    kind: ComponentKind,
    renders: bool,
    enabled: bool,
}

impl CatalogEntry {
    /// The entry's name in the realization list.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The list section the entry belongs to.
    #[must_use]
    pub const fn kind(&self) -> ComponentKind {
        self.kind
    }

    /// Whether the entry counts toward rendered coverage.
    #[must_use]
    pub const fn renders(&self) -> bool {
        self.renders
    }

    /// Whether the entry's feature was enabled for the build.
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.enabled
    }
}

/// Why a catalog record payload failed to decode.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CatalogMetaError {
    /// The payload is not UTF-8.
    InvalidUtf8,
    /// The payload's version line is not one this decoder reads.
    UnsupportedVersion(String),
    /// An entry line does not have the `name\tkind\trenders\tenabled` shape.
    MalformedEntry(String),
}

impl fmt::Display for CatalogMetaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUtf8 => f.write_str("catalog record payload is not UTF-8"),
            Self::UnsupportedVersion(version) => {
                write!(f, "unsupported catalog record version `{version}`")
            }
            Self::MalformedEntry(line) => write!(f, "malformed catalog record entry `{line}`"),
        }
    }
}

impl core::error::Error for CatalogMetaError {}

/// Decodes a catalog record payload produced by [`catalog_payload`].
///
/// # Errors
/// Returns [`CatalogMetaError`] when the payload is not UTF-8, carries an
/// unsupported version, or contains a malformed entry line.
pub fn decode_catalog(payload: &[u8]) -> Result<Vec<CatalogEntry>, CatalogMetaError> {
    let text = core::str::from_utf8(payload).map_err(|_| CatalogMetaError::InvalidUtf8)?;
    let mut lines = text.split('\n');
    let version = lines.next().unwrap_or_default();
    if version.as_bytes() != CATALOG_PAYLOAD_VERSION {
        return Err(CatalogMetaError::UnsupportedVersion(version.to_string()));
    }
    lines
        .map(|line| {
            let malformed = || CatalogMetaError::MalformedEntry(line.to_string());
            let mut fields = line.split('\t');
            let (Some(name), Some(kind), Some(renders), Some(enabled), None) = (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
            ) else {
                return Err(malformed());
            };
            let kind = match kind {
                "native" => ComponentKind::Native,
                "parent" => ComponentKind::Parent,
                "metadata" => ComponentKind::Metadata,
                "parent_metadata" => ComponentKind::ParentMetadata,
                _ => return Err(malformed()),
            };
            let parse_flag = |value: &str| match value {
                "1" => Ok(true),
                "0" => Ok(false),
                _ => Err(malformed()),
            };
            if name.is_empty() {
                return Err(malformed());
            }
            Ok(CatalogEntry {
                name: name.to_string(),
                kind,
                renders: parse_flag(renders)?,
                enabled: parse_flag(enabled)?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEYS: &[ComponentKey] = &[
        ComponentKey::new("button", ComponentKind::Parent, true, true),
        ComponentKey::new("accessibility_hint", ComponentKind::Metadata, false, true),
        ComponentKey::new("map", ComponentKind::Native, true, false),
    ];

    #[test]
    fn catalog_payload_round_trips() {
        const LEN: usize = catalog_payload_len(KEYS);
        const PAYLOAD: [u8; LEN] = catalog_payload::<LEN>(KEYS);
        let entries = decode_catalog(&PAYLOAD).expect("catalog payload decodes");
        assert_eq!(entries.len(), KEYS.len());
        for (entry, key) in entries.iter().zip(KEYS) {
            assert_eq!(entry.name(), key.name());
            assert_eq!(entry.kind(), key.kind());
            assert_eq!(entry.renders(), key.renders());
            assert_eq!(entry.enabled(), key.enabled());
        }
    }

    #[test]
    fn catalog_decode_rejects_malformed_payloads() {
        assert_eq!(
            decode_catalog(b"v0\nbutton\tparent\t1\t1"),
            Err(CatalogMetaError::UnsupportedVersion("v0".to_string()))
        );
        assert!(matches!(
            decode_catalog(b"v1\nbutton\twidget\t1\t1"),
            Err(CatalogMetaError::MalformedEntry(_))
        ));
        assert!(matches!(
            decode_catalog(b"v1\nbutton\tparent\t1"),
            Err(CatalogMetaError::MalformedEntry(_))
        ));
    }
}
