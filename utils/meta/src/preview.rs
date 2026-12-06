//! `.wmeta` directory record codec for `#[preview]` functions.
//!
//! Each `#[preview]` function emits one `waterui_meta_preview_*` record into
//! `.wmeta` (`__DATA,__wmeta` on Apple debug builds) whose NUL-free payload
//! encodes `(symbol, name, module_path, file!(), line!(), frame_size, component,
//! variant)`; `component` names a `waterui::catalog` entry and is empty for an
//! example outside the catalog, `variant` is empty when unnamed.
//! Both the macro emitter (at const-evaluation time) and the `water` CLI share
//! this codec.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

/// Name prefix for `#[preview]` exported C entry points.
pub const PREVIEW_EXPORT_PREFIX: &str = "waterui_preview_";

/// Name prefix for `#[preview]` `.wmeta` directory records.
pub const PREVIEW_META_PREFIX: &str = "waterui_meta_preview_";

const PAYLOAD_VERSION: &str = "v2";
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// The fields of one `#[preview]` record, borrowed so the macro can build
/// them in const context.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreviewFields<'a> {
    symbol: &'a str,
    name: &'a str,
    module_path: &'a str,
    file: &'a str,
    line: u32,
    frame_size: Option<(f32, f32)>,
    component: &'a str,
    variant: &'a str,
}

impl<'a> PreviewFields<'a> {
    /// Fields for a preview with no frame size outside the catalog.
    #[must_use]
    pub const fn new(
        symbol: &'a str,
        name: &'a str,
        module_path: &'a str,
        file: &'a str,
        line: u32,
    ) -> Self {
        Self {
            symbol,
            name,
            module_path,
            file,
            line,
            frame_size: None,
            component: "",
            variant: "",
        }
    }

    /// Sets the default preview frame size.
    #[must_use]
    pub const fn frame_size(mut self, frame_size: Option<(f32, f32)>) -> Self {
        self.frame_size = frame_size;
        self
    }

    /// Names the `waterui::catalog` entry this preview exercises and its case;
    /// an empty `component` marks an example outside the catalog, an empty
    /// `variant` an unnamed case.
    #[must_use]
    pub const fn catalog(mut self, component: &'a str, variant: &'a str) -> Self {
        self.component = component;
        self.variant = variant;
        self
    }
}

impl From<PreviewFields<'_>> for PreviewMeta {
    fn from(fields: PreviewFields<'_>) -> Self {
        Self {
            symbol: fields.symbol.to_string(),
            name: fields.name.to_string(),
            module_path: fields.module_path.to_string(),
            file: fields.file.to_string(),
            line: fields.line,
            frame_size: fields.frame_size,
            component: fields.component.to_string(),
            variant: fields.variant.to_string(),
        }
    }
}

/// Metadata describing one `#[preview]` function, carried through the
/// `.wmeta` metadata directory section of the compiled artifact.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct PreviewMeta {
    symbol: String,
    name: String,
    module_path: String,
    file: String,
    line: u32,
    frame_size: Option<(f32, f32)>,
    component: String,
    variant: String,
}

impl PreviewMeta {
    /// Exported C entry symbol name (e.g. `waterui_preview_my_crate::views::card`).
    #[must_use]
    pub fn symbol(&self) -> &str {
        &self.symbol
    }

    /// Preview function name (e.g. `card`).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Rust `module_path!()` where `#[preview]` was expanded (e.g. `my_crate::views`).
    #[must_use]
    pub fn module_path(&self) -> &str {
        &self.module_path
    }

    /// Source file reported by `file!()`.
    #[must_use]
    pub fn file(&self) -> &str {
        &self.file
    }

    /// 1-based source line reported by `line!()`.
    #[must_use]
    pub const fn line(&self) -> u32 {
        self.line
    }

    /// Optional explicit logical `(width, height)` frame size declared on
    /// `#[preview(width = ..., height = ...)]`.
    #[must_use]
    pub const fn frame_size(&self) -> Option<(f32, f32)> {
        self.frame_size
    }

    /// The `waterui::catalog` entry this preview exercises, or `None` for an
    /// example outside the catalog.
    #[must_use]
    pub fn component(&self) -> Option<&str> {
        (!self.component.is_empty()).then_some(self.component.as_str())
    }

    /// The case name within its component, or `None` when unnamed.
    #[must_use]
    pub fn variant(&self) -> Option<&str> {
        (!self.variant.is_empty()).then_some(self.variant.as_str())
    }

    /// Crate identifier segment of [`module_path`](Self::module_path) (the
    /// leading component before `::`, or the whole module path at crate root).
    #[must_use]
    pub fn crate_name(&self) -> &str {
        self.module_path
            .split("::")
            .next()
            .unwrap_or(&self.module_path)
    }

    /// Crate-relative Rust path to this preview function (e.g. `views::card`,
    /// or `card` for a function at the crate root).
    #[must_use]
    pub fn crate_relative_path(&self) -> String {
        match self.module_path.split_once("::") {
            Some((_, rest)) if !rest.is_empty() => format!("{rest}::{}", self.name),
            _ => self.name.clone(),
        }
    }

    /// Fully qualified Rust path including crate name (e.g. `my_crate::views::card`).
    #[must_use]
    pub fn full_path(&self) -> String {
        format!("{}::{}", self.module_path, self.name)
    }

    /// Decodes a `.wmeta` preview record payload produced by [`preview_payload`].
    ///
    /// # Errors
    /// Returns [`PreviewMetaError`] when the payload is not valid UTF-8, uses
    /// an unsupported format version, is missing required fields, or contains
    /// malformed numeric values.
    pub fn from_payload(payload: &[u8]) -> Result<Self, PreviewMetaError> {
        let text = core::str::from_utf8(payload).map_err(|_| PreviewMetaError::InvalidUtf8)?;
        let (version, rest) = text
            .split_once('\n')
            .ok_or(PreviewMetaError::MissingField("version"))?;
        if version != PAYLOAD_VERSION {
            return Err(PreviewMetaError::UnsupportedVersion(version.to_string()));
        }
        let (symbol, rest) = rest
            .split_once('\n')
            .ok_or(PreviewMetaError::MissingField("symbol"))?;
        if symbol.is_empty() {
            return Err(PreviewMetaError::EmptyField("symbol"));
        }
        let (name, rest) = rest
            .split_once('\n')
            .ok_or(PreviewMetaError::MissingField("name"))?;
        if name.is_empty() {
            return Err(PreviewMetaError::EmptyField("name"));
        }
        let (module_path, rest) = rest
            .split_once('\n')
            .ok_or(PreviewMetaError::MissingField("module_path"))?;
        if module_path.is_empty() {
            return Err(PreviewMetaError::EmptyField("module_path"));
        }
        let (line_str, rest) = rest
            .split_once('\n')
            .ok_or(PreviewMetaError::MissingField("line"))?;
        let line = line_str
            .parse::<u32>()
            .map_err(|_| PreviewMetaError::InvalidLine(line_str.to_string()))?;
        let (frame_str, rest) = rest
            .split_once('\n')
            .ok_or(PreviewMetaError::MissingField("frame_size"))?;
        let (component, rest) = rest
            .split_once('\n')
            .ok_or(PreviewMetaError::MissingField("component"))?;
        let (variant, file) = rest
            .split_once('\n')
            .ok_or(PreviewMetaError::MissingField("variant"))?;
        let frame_size = if frame_str.is_empty() {
            None
        } else {
            Some(parse_frame_size(frame_str)?)
        };
        Ok(Self {
            symbol: symbol.to_string(),
            name: name.to_string(),
            module_path: module_path.to_string(),
            file: file.to_string(),
            line,
            frame_size,
            component: component.to_string(),
            variant: variant.to_string(),
        })
    }

    /// Encodes this record into the same payload bytes [`preview_payload`]
    /// builds at compile time.
    ///
    /// # Panics
    /// Panics if any field violates the record invariants (empty required
    /// field, NUL byte, newline in header fields, or non-positive/non-finite
    /// frame size).
    #[must_use]
    pub fn to_payload(&self) -> Vec<u8> {
        let len = preview_payload_len(
            PreviewFields::new(
                &self.symbol,
                &self.name,
                &self.module_path,
                &self.file,
                self.line,
            )
            .frame_size(self.frame_size)
            .catalog(&self.component, &self.variant),
        );
        let mut out = Vec::with_capacity(len);
        out.extend_from_slice(PAYLOAD_VERSION.as_bytes());
        out.push(b'\n');
        out.extend_from_slice(self.symbol.as_bytes());
        out.push(b'\n');
        out.extend_from_slice(self.name.as_bytes());
        out.push(b'\n');
        out.extend_from_slice(self.module_path.as_bytes());
        out.push(b'\n');
        out.extend_from_slice(format!("{}", self.line).as_bytes());
        out.push(b'\n');
        if let Some((width, height)) = self.frame_size {
            out.extend_from_slice(
                format!("{:08x}x{:08x}", width.to_bits(), height.to_bits()).as_bytes(),
            );
        }
        out.push(b'\n');
        out.extend_from_slice(self.component.as_bytes());
        out.push(b'\n');
        out.extend_from_slice(self.variant.as_bytes());
        out.push(b'\n');
        out.extend_from_slice(self.file.as_bytes());
        debug_assert_eq!(out.len(), len);
        out
    }
}

/// Errors produced when decoding a `waterui_meta_preview_*` `.wmeta` payload.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PreviewMetaError {
    /// Payload bytes are not valid UTF-8.
    InvalidUtf8,
    /// Payload format version tag is unknown.
    UnsupportedVersion(String),
    /// A required delimiter-separated field was absent.
    MissingField(&'static str),
    /// A required field was present but empty.
    EmptyField(&'static str),
    /// The line field did not parse as a `u32`.
    InvalidLine(String),
    /// The frame-size field was malformed or carried non-positive/non-finite floats.
    InvalidFrameSize(String),
}

impl fmt::Display for PreviewMetaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUtf8 => f.write_str("preview metadata payload is not valid UTF-8"),
            Self::UnsupportedVersion(version) => {
                write!(
                    f,
                    "unsupported preview metadata payload version `{version}`"
                )
            }
            Self::MissingField(field) => {
                write!(f, "preview metadata payload is missing `{field}`")
            }
            Self::EmptyField(field) => {
                write!(f, "preview metadata payload has empty `{field}`")
            }
            Self::InvalidLine(value) => {
                write!(f, "preview metadata payload has invalid line `{value}`")
            }
            Self::InvalidFrameSize(value) => {
                write!(
                    f,
                    "preview metadata payload has invalid frame size `{value}`"
                )
            }
        }
    }
}

impl core::error::Error for PreviewMetaError {}

fn parse_frame_size(encoded: &str) -> Result<(f32, f32), PreviewMetaError> {
    let Some((width_hex, height_hex)) = encoded.split_once('x') else {
        return Err(PreviewMetaError::InvalidFrameSize(encoded.to_string()));
    };
    if width_hex.len() != 8 || height_hex.len() != 8 {
        return Err(PreviewMetaError::InvalidFrameSize(encoded.to_string()));
    }
    let width_bits = u32::from_str_radix(width_hex, 16)
        .map_err(|_| PreviewMetaError::InvalidFrameSize(encoded.to_string()))?;
    let height_bits = u32::from_str_radix(height_hex, 16)
        .map_err(|_| PreviewMetaError::InvalidFrameSize(encoded.to_string()))?;
    if !is_positive_finite_bits(width_bits) || !is_positive_finite_bits(height_bits) {
        return Err(PreviewMetaError::InvalidFrameSize(encoded.to_string()));
    }
    Ok((f32::from_bits(width_bits), f32::from_bits(height_bits)))
}

const fn is_positive_finite_bits(bits: u32) -> bool {
    let sign = bits & 0x8000_0000;
    let exponent = bits & 0x7f80_0000;
    let magnitude = bits & 0x7fff_ffff;
    sign == 0 && magnitude != 0 && exponent != 0x7f80_0000
}

const fn decimal_len(mut value: u32) -> usize {
    if value == 0 {
        return 1;
    }
    let mut len = 0;
    while value > 0 {
        value /= 10;
        len += 1;
    }
    len
}

const fn assert_header_field(bytes: &[u8]) {
    assert!(!bytes.is_empty(), "preview metadata field cannot be empty");
    assert_optional_header_field(bytes);
}

const fn assert_optional_header_field(bytes: &[u8]) {
    let mut i = 0;
    while i < bytes.len() {
        assert!(
            bytes[i] != 0,
            "preview metadata field cannot contain a NUL byte"
        );
        assert!(
            bytes[i] != b'\n',
            "preview metadata header field cannot contain a newline"
        );
        i += 1;
    }
}

const fn assert_no_nul(bytes: &[u8]) {
    let mut i = 0;
    while i < bytes.len() {
        assert!(
            bytes[i] != 0,
            "preview metadata file field cannot contain a NUL byte"
        );
        i += 1;
    }
}

const fn validate_frame_size(frame_size: Option<(f32, f32)>) -> usize {
    match frame_size {
        None => 0,
        Some((width, height)) => {
            assert!(
                is_positive_finite_bits(width.to_bits()),
                "preview frame width must be positive and finite"
            );
            assert!(
                is_positive_finite_bits(height.to_bits()),
                "preview frame height must be positive and finite"
            );
            17
        }
    }
}

/// Computes the exact byte length of the `.wmeta` preview payload built by
/// [`preview_payload`] in const context.
///
/// # Panics
/// Fails const evaluation when a required field is empty, contains invalid
/// control bytes, or a provided frame dimension is not positive and finite.
#[must_use]
pub const fn preview_payload_len(fields: PreviewFields<'_>) -> usize {
    let PreviewFields {
        symbol,
        name,
        module_path,
        file,
        line,
        frame_size,
        component,
        variant,
    } = fields;
    assert_header_field(symbol.as_bytes());
    assert_header_field(name.as_bytes());
    assert_header_field(module_path.as_bytes());
    assert_no_nul(file.as_bytes());
    assert_optional_header_field(component.as_bytes());
    assert_optional_header_field(variant.as_bytes());
    let frame_len = validate_frame_size(frame_size);
    PAYLOAD_VERSION.len()
        + 1
        + symbol.len()
        + 1
        + name.len()
        + 1
        + module_path.len()
        + 1
        + decimal_len(line)
        + 1
        + frame_len
        + 1
        + component.len()
        + 1
        + variant.len()
        + 1
        + file.len()
}

const fn write_bytes<const N: usize>(out: &mut [u8; N], mut offset: usize, src: &[u8]) -> usize {
    let mut i = 0;
    while i < src.len() {
        out[offset] = src[i];
        offset += 1;
        i += 1;
    }
    offset
}

const fn write_decimal<const N: usize>(out: &mut [u8; N], offset: usize, mut value: u32) -> usize {
    let len = decimal_len(value);
    let mut pos = offset + len;
    loop {
        pos -= 1;
        out[pos] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    offset + len
}

const fn write_hex_u32<const N: usize>(out: &mut [u8; N], mut offset: usize, value: u32) -> usize {
    let mut i = 0u32;
    while i < 8 {
        let shift = (7 - i) * 4;
        let nibble = ((value >> shift) & 0x0f) as usize;
        out[offset] = HEX_DIGITS[nibble];
        offset += 1;
        i += 1;
    }
    offset
}

/// Encodes one `#[preview]` record payload in const context for emission into
/// `.wmeta` via [`crate::dir_entry`].
///
/// # Panics
/// Fails const evaluation when `N` does not equal [`preview_payload_len`] or
/// any field fails validation.
#[must_use]
pub const fn preview_payload<const N: usize>(fields: PreviewFields<'_>) -> [u8; N] {
    let expected = preview_payload_len(fields);
    let PreviewFields {
        symbol,
        name,
        module_path,
        file,
        line,
        frame_size,
        component,
        variant,
    } = fields;
    assert!(
        N == expected,
        "preview payload buffer length must equal `preview_payload_len`"
    );
    let mut out = [0u8; N];
    let mut offset = 0;
    offset = write_bytes(&mut out, offset, PAYLOAD_VERSION.as_bytes());
    out[offset] = b'\n';
    offset += 1;
    offset = write_bytes(&mut out, offset, symbol.as_bytes());
    out[offset] = b'\n';
    offset += 1;
    offset = write_bytes(&mut out, offset, name.as_bytes());
    out[offset] = b'\n';
    offset += 1;
    offset = write_bytes(&mut out, offset, module_path.as_bytes());
    out[offset] = b'\n';
    offset += 1;
    offset = write_decimal(&mut out, offset, line);
    out[offset] = b'\n';
    offset += 1;
    if let Some((width, height)) = frame_size {
        offset = write_hex_u32(&mut out, offset, width.to_bits());
        out[offset] = b'x';
        offset += 1;
        offset = write_hex_u32(&mut out, offset, height.to_bits());
    }
    out[offset] = b'\n';
    offset += 1;
    offset = write_bytes(&mut out, offset, component.as_bytes());
    out[offset] = b'\n';
    offset += 1;
    offset = write_bytes(&mut out, offset, variant.as_bytes());
    out[offset] = b'\n';
    offset += 1;
    offset = write_bytes(&mut out, offset, file.as_bytes());
    assert!(offset == N, "preview payload wrote exact byte length");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{dir_entry, dir_records};

    #[test]
    fn const_payload_round_trips_without_frame_size() {
        const SYMBOL: &str = "waterui_preview_my_app::views::card";
        const NAME: &str = "card";
        const MOD_PATH: &str = "my_app::views";
        const FILE: &str = "src/views/card.rs";
        const LINE: u32 = 42;
        const PAYLOAD_LEN: usize =
            preview_payload_len(PreviewFields::new(SYMBOL, NAME, MOD_PATH, FILE, LINE));
        const PAYLOAD: [u8; PAYLOAD_LEN] =
            preview_payload::<PAYLOAD_LEN>(PreviewFields::new(SYMBOL, NAME, MOD_PATH, FILE, LINE));
        const REC_NAME: &[u8] = b"waterui_meta_preview_my_app::views::card";
        const ENTRY_LEN: usize = REC_NAME.len() + PAYLOAD_LEN + 2;
        const ENTRY: [u8; ENTRY_LEN] = dir_entry::<ENTRY_LEN>(REC_NAME, &PAYLOAD);

        let record = dir_records(&ENTRY).next().expect("directory record");
        assert_eq!(record.name, REC_NAME);
        let decoded = PreviewMeta::from_payload(record.payload).expect("preview payload decodes");
        assert_eq!(decoded.symbol(), SYMBOL);
        assert_eq!(decoded.name(), NAME);
        assert_eq!(decoded.module_path(), MOD_PATH);
        assert_eq!(decoded.file(), FILE);
        assert_eq!(decoded.line(), LINE);
        assert_eq!(decoded.frame_size(), None);
        assert_eq!(decoded.crate_name(), "my_app");
        assert_eq!(decoded.crate_relative_path(), "views::card");
        assert_eq!(decoded.full_path(), "my_app::views::card");
        assert_eq!(decoded.to_payload(), PAYLOAD);
    }

    #[test]
    fn const_payload_round_trips_with_frame_size_and_root_module() {
        const SYMBOL: &str = "waterui_preview_demo::home";
        const NAME: &str = "home";
        const MOD_PATH: &str = "demo";
        const FILE: &str = r"C:\work\my app\src\lib.rs";
        const LINE: u32 = 0;
        const FRAME: Option<(f32, f32)> = Some((320.5, 240.25));
        const PAYLOAD_LEN: usize = preview_payload_len(
            PreviewFields::new(SYMBOL, NAME, MOD_PATH, FILE, LINE)
                .frame_size(FRAME)
                .catalog("button", "bordered"),
        );
        const PAYLOAD: [u8; PAYLOAD_LEN] = preview_payload::<PAYLOAD_LEN>(
            PreviewFields::new(SYMBOL, NAME, MOD_PATH, FILE, LINE)
                .frame_size(FRAME)
                .catalog("button", "bordered"),
        );

        let decoded = PreviewMeta::from_payload(&PAYLOAD).expect("preview payload decodes");
        assert_eq!(decoded.symbol(), SYMBOL);
        assert_eq!(decoded.name(), NAME);
        assert_eq!(decoded.module_path(), MOD_PATH);
        assert_eq!(decoded.file(), FILE);
        assert_eq!(decoded.line(), 0);
        assert_eq!(decoded.frame_size(), FRAME);
        assert_eq!(decoded.component(), Some("button"));
        assert_eq!(decoded.variant(), Some("bordered"));
        assert_eq!(decoded.crate_name(), "demo");
        assert_eq!(decoded.crate_relative_path(), "home");
        assert_eq!(decoded.to_payload(), PAYLOAD);
    }

    #[test]
    fn rejects_malformed_payloads() {
        assert_eq!(
            PreviewMeta::from_payload(&[0xff]),
            Err(PreviewMetaError::InvalidUtf8)
        );
        assert!(matches!(
            PreviewMeta::from_payload(b"v1\na\nb\nc\n1\n\n\n\nf"),
            Err(PreviewMetaError::UnsupportedVersion(_))
        ));
        assert_eq!(
            PreviewMeta::from_payload(b"v2\n\nb\nc\n1\n\n\n\nf"),
            Err(PreviewMetaError::EmptyField("symbol"))
        );
        assert!(matches!(
            PreviewMeta::from_payload(b"v2\na\nb\nc\nnotnum\n\n\n\nf"),
            Err(PreviewMetaError::InvalidLine(_))
        ));
        assert!(matches!(
            PreviewMeta::from_payload(b"v2\na\nb\nc\n1\n00000000x43700000\n\n\nf"),
            Err(PreviewMetaError::InvalidFrameSize(_))
        ));
        assert!(matches!(
            PreviewMeta::from_payload(b"v2\na\nb\nc\n1\n7f800000x43700000\n\n\nf"),
            Err(PreviewMetaError::InvalidFrameSize(_))
        ));
    }
}
